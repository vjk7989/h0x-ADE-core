//! Viewers: raw attach streams on framed connections. First paint, live
//! bytes (minus answered queries), input, and who sets the size.

use crate::holder_proto as proto;
use crate::relay::Relay;
use crate::rpc::RpcError;
use crate::runtime::{Core, State};
use crate::wire::Conn;
use ghostty_vt::Rgb;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The most often a terminal's coalescable status update (same word) is told.
const STATUS_EVERY: Duration = Duration::from_millis(100);

#[cfg(test)]
mod tests;

/// What a viewer's own terminal looks like, reported by the client.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Default, Debug, PartialEq)]
pub struct Display {
    /// Default foreground as `#rrggbb`.
    pub fg: Option<String>,
    /// Default background as `#rrggbb`.
    pub bg: Option<String>,
    /// Cursor color as `#rrggbb`.
    pub cursor: Option<String>,
    /// Cell size in pixels: `[width, height]`.
    pub cell: Option<[u32; 2]>,
}

pub struct Viewer {
    pub conn: Arc<Conn>,
    pub channel: u32,
    pub observe: bool,
    resize_notifications: bool,
    repaint_pending: bool,
    history: usize,
    /// Output it never got was dropped: its next repaint brings the history.
    lost: bool,
    size: (u16, u16),
    /// None: not active since it came back after a dropped line.
    active_at: Option<Instant>,
    display: Display,
    /// An unfinished sequence exceeded continuation tracking; skip its tail.
    pub(crate) recovering: bool,
    /// The terminal it is shown in, if it runs in one.
    pub(crate) caller: Option<String>,
}

impl Display {
    /// Answer the program's color and cell-size queries with these facts.
    pub(crate) fn apply(&self, screen: &mut ghostty_vt::Terminal) {
        screen.set_display(rgb(&self.fg), rgb(&self.bg), rgb(&self.cursor), self.cell.map(|[w, h]| (w, h)));
    }
}

fn rgb(hex: &Option<String>) -> Option<Rgb> {
    let hex = hex.as_deref()?.strip_prefix('#')?;
    let n = u32::from_str_radix(hex, 16).ok().filter(|_| hex.len() == 6)?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

pub struct AttachRequest {
    pub observe: bool,
    pub resize_notifications: bool,
    pub history: usize,
    pub size: (u16, u16),
    pub display: Display,
    pub resumed: bool,
    pub caller: Option<String>,
}

impl Core {
    /// Adds a viewer: queues the first paint, then every live byte follows in order.
    pub fn attach(&self, conn: &Arc<Conn>, id: u32, req: AttachRequest) -> Result<u32, RpcError> {
        let mut st = self.lock();
        if let Some(t) = st.reg.terminals.get(&id) {
            t.check_program()?;
        }
        crate::remote::refuse_ring(self, &st, &crate::terminals::address(id), req.caller.as_deref())?;
        if !st.screens.contains_key(&id) {
            return Err(RpcError::new(
                "finished",
                format!("{} has finished", crate::terminals::address(id)),
                format!("read what it left: h0x-core read {}", crate::terminals::address(id)),
            ));
        }
        let channel = conn.new_channel();
        let recovering = st.screens[&id].continuation().is_none();
        st.viewers.entry(id).or_default().push(Viewer {
            conn: conn.clone(),
            channel,
            observe: req.observe,
            resize_notifications: req.observe && req.resize_notifications,
            repaint_pending: false,
            history: req.history,
            lost: false,
            size: req.size,
            active_at: (!req.resumed).then(Instant::now),
            display: req.display,
            recovering,
            caller: req.caller,
        });
        if !req.observe {
            self.apply_size(&mut st, id);
        }
        let paint = first_paint(&st, id, req.history);
        st.viewers.get_mut(&id).unwrap().last_mut().unwrap().repaint_pending = false;
        conn.with(|out| {
            out.open_paused(channel);
            if req.observe && req.resize_notifications {
                let t = &st.reg.terminals[&id];
                let size = [t.cols.to_le_bytes(), t.rows.to_le_bytes()].concat();
                out.resize(channel, &size);
            }
            // Queued whatever its size: a refused history would leave the viewer empty.
            out.data_replacing(channel, &paint);
        });
        Ok(channel)
    }

    /// Program output: through the relay to the screen and every viewer,
    /// then whatever status or title it reported.
    pub fn output(&self, st: &mut State, id: u32, bytes: &[u8]) {
        st.last_output.insert(id, Instant::now());
        *st.output_seq.entry(id).or_default() += 1;
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            t.printed += bytes.iter().filter(|b| **b == b'\n').count() as u64;
        }
        // While a read scrolls the app, its frames are ours alone: viewers get one repaint after.
        let scrolling = st.stitching.contains(&id);
        let instance = st.reg.terminals.get(&id).and_then(|t| t.holder.clone());
        let State { screens, relays, viewers, holders, output_watch, .. } = st;
        let holder = holders.iter().find(|l| Some(&l.instance) == instance.as_ref());
        let Some(screen) = screens.get_mut(&id) else { return };
        let relay = relays.entry(id).or_default();
        let recovering = viewers.get(&id).into_iter().flatten().any(|v| v.recovering);
        let (out, recovered) =
            if recovering { relay.feed_to_ground(screen, bytes) } else { (relay.feed(screen, bytes), None) };
        let win32_input = relay.win32_input.take();
        if let Some(watchers) = output_watch.get_mut(&id).filter(|_| !scrolling) {
            watchers.retain(|w| w.send(out.clone()).is_ok());
        }
        if let Some(link) = holder {
            link.input(id, &Relay::take_responses(screen));
        }
        let reports = screen.take_status_reports();
        let title = screen.take_title_changed().then(|| screen.title());
        let full_screen = screen.alt_screen();
        // Before any repaint below, so it carries the mode this output just set.
        if let Some(on) = win32_input
            && let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.win32_input != on)
        {
            t.win32_input = on;
            self.save(st);
        }
        let recovered = recovered.map(|(at, paint)| {
            let mut paint = paint_state(st, id, paint);
            paint.extend_from_slice(&out[at..]);
            paint
        });
        let mut behind = Vec::new();
        for (index, v) in st.viewers.get_mut(&id).into_iter().flatten().enumerate().filter(|_| !scrolling) {
            if v.repaint_pending {
                continue;
            }
            let bytes = if v.recovering {
                let Some(paint) = &recovered else { continue };
                v.recovering = false;
                paint
            } else {
                &out
            };
            v.conn.with(|ob| {
                if !ob.data(v.channel, bytes) {
                    behind.push(index);
                }
            });
        }
        if !behind.is_empty() {
            let viewers = st.viewers.get_mut(&id).expect("viewers with queued output");
            for index in behind {
                viewers[index].lost = true;
                viewers[index].repaint_pending = true;
            }
            // Without credit it waits: nothing is serialized for a viewer that is not reading.
            self.paint_pending(st, id, |v| v.lost && v.conn.outbox().has_credit(v.channel));
        }
        if full_screen && let Some(t) = st.reg.terminals.get_mut(&id) {
            t.full_screen = true;
        }
        if !reports.is_empty() {
            self.report_status(st, id, &reports);
        }
        if let Some(title) = title {
            st.reg.terminals.get_mut(&id).expect("live terminal").title = title.clone();
            self.save_soon();
            self.emit(st, "title", id, serde_json::json!({"title": title}));
        }
    }

    /// Applies 7501 reports and tells subscribers, in order.
    /// A report that changes the word (and with it a turn, or news) is told at once, as
    /// it was at that moment: waits and notices follow these. A report that only
    /// changes a message, progress, title or a record is coalesced: at most one such
    /// event per terminal per `STATUS_EVERY`, the rest left to a timer, or told just
    /// before the next word change so the order holds.
    pub fn report_status(&self, st: &mut State, id: u32, reports: &[ghostty_vt::StatusReport]) {
        let mut word_changed = false;
        for r in reports {
            let t = st.reg.terminals.get_mut(&id).expect("live terminal");
            let was = t.status.as_ref().map(|s| s.state.clone());
            let may_change = r.state == "prompt" || (r.id.is_empty() && was.as_deref() != Some(r.state));
            if may_change {
                self.flush_status(st, id);
            }
            let t = st.reg.terminals.get_mut(&id).expect("live terminal");
            let change = crate::status::apply(t, r);
            let first_task_finished = Self::settle_first_task(t, &change);
            let moved = may_change && t.status.as_ref().map(|s| &s.state) != was.as_ref();
            if moved || change.turn_ended || change.stuck || first_task_finished {
                word_changed |= moved;
                t.status_owed = false;
                t.status_sent = Some(Instant::now());
                self.announce(st, id, change, first_task_finished);
            } else if change.status {
                self.coalesce_status(st, id);
            }
        }
        // A new word, and with it a turn or news, would be lost with the holder too (a
        // reboot): it is saved right away, unless many were saved lately. The rest waits.
        if word_changed {
            self.save_paced(st)
        } else if !reports.is_empty() {
            self.save_soon()
        }
    }

    /// Tells the status now if the last such event is old enough, else leaves it to `status_due`.
    fn coalesce_status(&self, st: &mut State, id: u32) {
        let t = st.reg.terminals.get_mut(&id).expect("live terminal");
        if t.status_sent.is_none_or(|at| at.elapsed() >= STATUS_EVERY) {
            t.status_sent = Some(Instant::now());
            t.status_owed = false;
            self.emit_status(st, id, true, false);
        } else if !std::mem::replace(&mut t.status_owed, true) {
            self.status_due.notify_one();
        }
    }

    /// Tells a status update that was left waiting for its timer.
    pub fn flush_status(&self, st: &mut State, id: u32) {
        let Some(t) = st.reg.terminals.get_mut(&id) else { return };
        if std::mem::take(&mut t.status_owed) {
            t.status_sent = Some(Instant::now());
            self.emit_status(st, id, true, false);
        }
    }

    /// Runs for the life of the core: tells the coalesced updates once their window is over.
    pub async fn flush_statuses_when_due(self: Arc<Self>) {
        loop {
            self.status_due.notified().await;
            tokio::time::sleep(STATUS_EVERY).await;
            let mut st = self.lock();
            let owed: Vec<u32> = st.reg.terminals.iter().filter(|(_, t)| t.status_owed).map(|(id, _)| *id).collect();
            for id in owed {
                self.flush_status(&mut st, id);
            }
        }
    }

    pub fn status_changed(&self, st: &mut State, id: u32, change: crate::status::Change) {
        self.flush_status(st, id);
        let t = st.reg.terminals.get_mut(&id).expect("reported terminal");
        let first_task_finished = Self::settle_first_task(t, &change);
        self.announce(st, id, change, first_task_finished);
    }

    /// Ends the launch task's first-turn wait if this change finished it.
    fn settle_first_task(t: &mut crate::terminals::Terminal, change: &crate::status::Change) -> bool {
        let finished = t.first_task_turn.is_some_and(|turn| {
            t.turn > turn
                || (change.root_report
                    && t.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "done" | "blocked" | "error")))
        });
        if finished {
            t.first_task_turn = None;
        }
        finished
    }

    fn announce(&self, st: &mut State, id: u32, change: crate::status::Change, first_task_finished: bool) {
        self.emit_status(st, id, change.status, change.turn_ended);
        if (change.turn_ended || change.stuck || first_task_finished) && st.reg.terminals[&id].is_live() {
            self.news(st, id);
        }
    }

    fn viewer<'a>(st: &'a mut State, conn: &Arc<Conn>, channel: u32) -> Option<(u32, &'a mut Viewer)> {
        st.viewers.iter_mut().find_map(|(id, vs)| {
            vs.iter_mut().find(|v| Arc::ptr_eq(&v.conn, conn) && v.channel == channel).map(|v| (*id, v))
        })
    }

    /// Typing, resizing or focusing makes a viewer the one whose size and colors count.
    fn touch(&self, st: &mut State, conn: &Arc<Conn>, channel: u32, f: impl FnOnce(&mut Viewer)) -> Option<u32> {
        let (id, v) = Self::viewer(st, conn, channel)?;
        f(v);
        if v.observe {
            return None;
        }
        v.active_at = Some(Instant::now());
        self.apply_size(st, id);
        Some(id)
    }

    pub fn viewer_input(&self, conn: &Arc<Conn>, channel: u32, bytes: &[u8], automatic: bool) {
        let mut st = self.lock();
        let id = if automatic {
            Self::viewer(&mut st, conn, channel).filter(|(_, v)| !v.observe).map(|(id, _)| id)
        } else {
            self.touch(&mut st, conn, channel, |_| {})
        };
        if let Some(id) = id {
            let now = st.gates.entry(id).or_default().viewer(bytes, !automatic);
            if let Some(link) = st.link(id) {
                link.input(id, &now);
            }
        }
    }

    pub fn viewer_resize(&self, conn: &Arc<Conn>, channel: u32, cols: u16, rows: u16) {
        let mut st = self.lock();
        self.touch(&mut st, conn, channel, |v| v.size = (cols, rows));
    }

    pub fn viewer_facts(&self, conn: &Arc<Conn>, channel: u32, display: Display) {
        let mut st = self.lock();
        let Some((id, v)) = Self::viewer(&mut st, conn, channel) else { return };
        v.display.fg = display.fg.or(v.display.fg.take());
        v.display.bg = display.bg.or(v.display.bg.take());
        v.display.cursor = display.cursor.or(v.display.cursor.take());
        v.display.cell = display.cell.or(v.display.cell);
        let display = st.viewers[&id]
            .iter()
            .filter(|v| !v.observe)
            .max_by_key(|v| v.active_at)
            .filter(|v| Arc::ptr_eq(&v.conn, conn) && v.channel == channel)
            .map(|v| v.display.clone());
        if let Some(display) = display {
            self.apply_display(&mut st, id, Some(&display));
        }
    }

    /// Focus changes count as activity, and reach programs that asked for them.
    pub fn viewer_focus(&self, conn: &Arc<Conn>, channel: u32, focused: bool) {
        let mut st = self.lock();
        let id = if focused {
            self.touch(&mut st, conn, channel, |_| {})
        } else {
            Self::viewer(&mut st, conn, channel).filter(|(_, v)| !v.observe).map(|(id, _)| id)
        };
        if let Some(id) = id
            && st.screens.get(&id).is_some_and(|s| s.dec_mode(1004))
            && let Some(link) = st.link(id)
        {
            link.input(id, if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    /// A viewer left (`channel` = None: the whole connection went away).
    pub fn detach(&self, conn: &Arc<Conn>, channel: Option<u32>) {
        let mut st = self.lock();
        self.unsubscribe(&mut st, conn, channel);
        let mut touched = Vec::new();
        for (id, vs) in st.viewers.iter_mut() {
            let mut typing_left = false;
            vs.retain(|v| {
                let leaves = Arc::ptr_eq(&v.conn, conn) && channel.is_none_or(|c| c == v.channel);
                typing_left |= leaves && !v.observe;
                !leaves
            });
            if typing_left {
                touched.push(*id);
            }
        }
        st.viewers.retain(|_, vs| !vs.is_empty());
        for id in touched {
            self.apply_size(&mut st, id);
        }
    }

    /// The most recently active typing viewer sets size and display facts;
    /// with none, both stay: no size change without a person.
    fn apply_size(&self, st: &mut State, id: u32) {
        let leader = st.viewers.get(&id).and_then(|vs| vs.iter().filter(|v| !v.observe).max_by_key(|v| v.active_at));
        let Some(((cols, rows), display)) = leader.map(|v| (v.size, v.display.clone())) else { return };
        if !st.screens.contains_key(&id) {
            return;
        }
        self.apply_display(st, id, Some(&display));
        let rec = st.reg.terminals.get_mut(&id).expect("live terminal");
        // One column can keep a program redrawing for ever (Windows).
        if (rec.cols, rec.rows) == (cols, rows) || cols < 2 || rows == 0 {
            return;
        }
        st.screens.get_mut(&id).expect("live screen").resize(cols, rows);
        rec.cols = cols;
        rec.rows = rows;
        if let Some(link) = st.link(id) {
            link.send(&proto::json_frame(proto::RESIZE, id, &proto::Size { cols, rows }));
        }
        let size = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
        for v in st.viewers.get_mut(&id).into_iter().flatten().filter(|v| v.resize_notifications) {
            v.repaint_pending = true;
            v.conn.with(|out| {
                v.lost |= out.queued(v.channel) > 0;
                out.resize(v.channel, &size);
            });
        }
        self.save_soon();
        self.emit(st, "size", id, serde_json::json!({"cols": cols, "rows": rows}));
    }

    /// Serialize only the latest grid, when a viewer has credit to receive it.
    pub fn prepare_repaints(&self, conn: &Arc<Conn>) {
        let mut st = self.lock();
        let ids: Vec<u32> = st.viewers.keys().copied().collect();
        for id in ids {
            self.queue_resize_paints(&mut st, id, Some(conn));
        }
    }

    /// Every viewer of terminal `id` gets its screen as it is now.
    pub(crate) fn repaint(&self, st: &mut State, id: u32) {
        st.viewers.get_mut(&id).into_iter().flatten().for_each(|v| v.repaint_pending = true);
        self.queue_resize_paints(st, id, None);
    }

    /// On exit there will be no later writer pass over this screen.
    pub(crate) fn queue_resize_paints(&self, st: &mut State, id: u32, conn: Option<&Arc<Conn>>) {
        self.paint_pending(st, id, |v| {
            conn.is_none_or(|conn| Arc::ptr_eq(&v.conn, conn) && conn.outbox().can_send(v.channel))
        });
    }

    fn paint_pending(&self, st: &mut State, id: u32, ready: impl Fn(&Viewer) -> bool) {
        let due: Vec<usize> = st
            .viewers
            .get(&id)
            .into_iter()
            .flatten()
            .enumerate()
            .filter(|(_, v)| v.repaint_pending && ready(v))
            .map(|(index, _)| index)
            .collect();
        if due.is_empty() {
            return;
        }
        let recovering = st.screens[&id].continuation().is_none();
        let mut screen = None;
        for index in due {
            let v = &st.viewers[&id][index];
            let (conn, channel, history, lost) = (v.conn.clone(), v.channel, v.history, v.lost);
            let mut dropped = lost;
            if !lost {
                let paint = screen.get_or_insert_with(|| first_paint(st, id, 0));
                conn.with(|out| dropped = !out.data(channel, paint));
            }
            if dropped {
                let paint = catch_up(st, id, history);
                conn.with(|out| out.data_replacing(channel, &paint));
            }
            let v = &mut st.viewers.get_mut(&id).expect("viewers being painted")[index];
            v.lost = false;
            v.repaint_pending = false;
            v.recovering = recovering;
        }
    }

    fn apply_display(&self, st: &mut State, id: u32, display: Option<&Display>) {
        let Some(screen) = st.screens.get_mut(&id) else { return };
        if let Some(d) = display {
            d.apply(screen);
        }
        // Display changes can notify an idle program, even without a resize or output.
        let replies = Relay::take_responses(screen);
        if let Some(link) = st.link(id) {
            link.input(id, &replies);
        }
    }
}

/// The first paint again, for a viewer whose output was dropped.
fn catch_up(st: &State, id: u32, history: usize) -> Vec<u8> {
    let mut paint = first_paint(st, id, history);
    if history > 0 {
        // Its old lines would show twice. Erase the screen first: that can itself scroll lines back.
        paint.splice(1..1, *b"\x1b[?1049l\x1b[H\x1b[2J\x1b[3J");
    }
    paint
}

/// The screen, then the latest 7501 report of every record and whether the
/// program wants win32 key events (both pass through to viewers, so a new one
/// must see them too; a viewer repainted after falling behind gets the mode
/// either way).
pub(crate) fn first_paint(st: &State, id: u32, history: usize) -> Vec<u8> {
    #[cfg(test)]
    tests::PAINTS.with(|n| n.set(n.get() + 1));
    let screen = &st.screens[&id];
    let mut paint = paint_state(st, id, screen.paint(history));
    if let Some(continuation) = screen.continuation() {
        paint.extend(continuation);
    }
    paint
}

fn paint_state(st: &State, id: u32, screen: Vec<u8>) -> Vec<u8> {
    // A backlog may have ended in any parser state, not at an escape boundary.
    let mut paint = vec![0x18];
    paint.extend(screen);
    let t = &st.reg.terminals[&id];
    paint.extend(if t.win32_input { b"\x1b[?9001h" } else { b"\x1b[?9001l" });
    let root = t.status.iter().map(|s| ("", s));
    for (rid, status) in root.chain(t.records.iter().map(|(k, s)| (k.as_str(), s))) {
        paint.extend(status.encode(rid).as_bytes());
    }
    paint
}
