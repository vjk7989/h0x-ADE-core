//! Which agent made a call the guard judged. The journal does not say, so the core tells from the
//! sessions: a call goes to the one terminal bound to a guarded agent (`safeagents.rs`) that either is
//! the only one, or whose Claude session shows the same call. No match is "unknown", never a guess.
//!
//! The answers are kept in `<state>/safeagents-who.jsonl`; `h0x-core safe calls` joins them on time and tool.
//!
//! The journal holds the arguments in plain text: once read, its lines have their secrets
//! overwritten in place (`mask`).

use crate::safe_journal::Entry;
use crate::terminals::Terminal;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const WHO_FILE: &str = "safeagents-who.jsonl";
/// The answers file is cut to its newest half when it passes this.
const KEEP_BYTES: u64 = 2 << 20;
/// How much of the end of a session file is looked at.
const SESSION_TAIL: u64 = 256 << 10;
/// The most journal bytes taken in one go; a line longer than this is skipped, and not masked.
const CHUNK: usize = 4 << 20;
/// A call nobody could be named for is tried again for this long.
const RETRY_MS: u64 = 60_000;
/// How far a session line's time may be from the journal's.
const WINDOW_MS: u64 = 120_000;
const EVERY: Duration = Duration::from_secs(5);
const GUARD_LABEL: &str = "h0x.guard";

/// One answer: this call (time and tool) came from this terminal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Who {
    pub time_ms: u64,
    pub tool: String,
    pub terminal: String,
    pub name: String,
}

/// A live terminal with a guarded agent in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Cand {
    pub terminal: String,
    pub name: String,
    pub folder: String,
    /// Its Claude session id, from the `h0x.session` label.
    pub session: Option<String>,
}

pub struct Found {
    pub who: Who,
    pub blocked: bool,
}

/// The journal read from where it was last read: only new bytes, nothing when its size is the same.
struct Follow {
    offset: u64,
}

impl Follow {
    fn changed(&self, journal: &Path) -> bool {
        std::fs::metadata(journal).is_ok_and(|m| m.len() != self.offset)
    }

    /// The complete new lines that are calls. A shorter file starts again from 0; a half line waits.
    fn read_new(&mut self, journal: &Path) -> Vec<Entry> {
        let Ok(mut file) = std::fs::File::open(journal) else { return Vec::new() };
        let Ok(len) = file.metadata().map(|m| m.len()) else { return Vec::new() };
        if len < self.offset {
            self.offset = 0;
        }
        let mut buf = Vec::new();
        if file.seek(SeekFrom::Start(self.offset)).is_err() || file.take(CHUNK as u64).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
            if buf.len() == CHUNK {
                self.offset += CHUNK as u64; // one huge line: skipped
            }
            return Vec::new();
        };
        self.offset += end as u64 + 1;
        String::from_utf8_lossy(&buf[..end]).lines().filter_map(crate::safe_journal::entry).collect()
    }
}

/// Overwrite the secrets in the journal's complete lines from `from`, a line start, up to `to`, and
/// return where the next pass starts. The file keeps its length and only changed bytes are written,
/// so the guard may append all the while. `Err` is that place when the file could not be read or
/// written: nothing from there on is done, try again. Never a word about it.
///
/// Not masked: a line of `CHUNK` bytes or more, and a journal that is a link or not a plain file.
/// A key block without its END line masks the rest of the string it is in.
fn mask(journal: &Path, from: u64, to: u64) -> Result<u64, u64> {
    // A shorter file starts again from 0.
    let mut done = if to < from { 0 } else { from };
    if !std::fs::symlink_metadata(journal).is_ok_and(|m| m.is_file()) {
        return Ok(done);
    }
    let mut file = std::fs::File::open(journal).map_err(|_| done)?;
    // Not after a line break: the file was replaced, so from the start again.
    if done > 0 {
        let mut before = [0u8];
        if file.seek(SeekFrom::Start(done - 1)).is_err() || file.read_exact(&mut before).is_err() || before != *b"\n" {
            done = 0;
        }
    }
    file.seek(SeekFrom::Start(done)).map_err(|_| done)?;
    let mut reader = std::io::BufReader::new(file);
    let mut writer = None;
    let (mut at, mut line, mut huge) = (done, Vec::new(), false);
    loop {
        line.clear();
        let most = to.saturating_sub(at).min(CHUNK as u64);
        let n = (&mut reader).take(most).read_until(b'\n', &mut line).map_err(|_| done)?;
        let start = at;
        at += n as u64;
        if !line.ends_with(b"\n") {
            if n < CHUNK {
                break; // the end, or a half line: it waits
            }
            huge = true;
            continue;
        }
        if !std::mem::take(&mut huge) {
            let new = crate::safe_journal::mask_line(&line);
            let mut i = 0;
            while i < line.len() {
                let run = line[i..].iter().zip(&new[i..]).take_while(|(a, b)| a != b).count();
                if run > 0 {
                    if writer.is_none() {
                        writer = std::fs::OpenOptions::new().write(true).open(journal).ok();
                    }
                    let w = writer.as_mut().ok_or(start)?;
                    // Cut down since it was read: writing here would grow it again.
                    if !w.metadata().is_ok_and(|m| m.len() < at) {
                        w.seek(SeekFrom::Start(start + i as u64))
                            .and_then(|_| w.write_all(&new[i..i + run]))
                            .map_err(|_| start)?;
                    }
                }
                i += run.max(1);
            }
        }
        done = at;
    }
    Ok(done)
}

pub struct Watch {
    follow: Follow,
    /// The journal is masked up to this line start.
    masked: u64,
    /// How far `follow` had read at the last mask: nothing new, no pass.
    mask_seen: u64,
    /// The last pass could not read or write: it runs again once the file opens for writing.
    mask_failed: bool,
    /// Calls not placed yet, with when they were first seen.
    pending: Vec<(Entry, u64)>,
    /// Calls placed through a session's notices, to place no more than the session shows.
    placed: Vec<Placed>,
}

struct Placed {
    terminal: String,
    tool: String,
    blocked: bool,
    time_ms: u64,
    at_ms: u64,
}

impl Watch {
    /// Starts at the end of the journal: calls from before are nobody's to name now.
    /// The first `tick` masks those earlier lines.
    pub fn at_end(journal: &Path) -> Watch {
        Watch {
            follow: Follow { offset: std::fs::metadata(journal).map_or(0, |m| m.len()) },
            masked: 0,
            mask_seen: 0,
            mask_failed: false,
            pending: Vec::new(),
            placed: Vec::new(),
        }
    }

    /// One look. `cands` and `tail` are asked for only when there is a call to place.
    pub fn tick(
        &mut self,
        journal: &Path,
        now_ms: u64,
        cands: &dyn Fn() -> Vec<Cand>,
        tail: &dyn Fn(&Cand) -> Option<String>,
    ) -> Vec<Found> {
        if self.follow.changed(journal) {
            let seen = self.follow.read_new(journal);
            self.pending.extend(seen.into_iter().map(|e| (e, now_ms)));
        }
        // After the read: the calls in `pending` still hold what the session shows.
        // After a failure, the open alone tells whether to try again: nothing is read while it fails.
        let writable = || std::fs::OpenOptions::new().write(true).open(journal).is_ok();
        if self.follow.offset != self.mask_seen || (self.mask_failed && writable()) {
            self.mask_seen = self.follow.offset;
            let pass = mask(journal, self.masked, self.mask_seen);
            self.mask_failed = pass.is_err();
            self.masked = pass.unwrap_or_else(|kept| kept);
        }
        if self.pending.is_empty() {
            return Vec::new();
        }
        let cands = cands();
        let cache: std::cell::RefCell<std::collections::HashMap<String, Option<String>>> = Default::default();
        let tail = |c: &Cand| cache.borrow_mut().entry(c.terminal.clone()).or_insert_with(|| tail(c)).clone();
        // The old placements are of no use once their window is over.
        self.placed.retain(|p| now_ms.saturating_sub(p.at_ms) < 2 * WINDOW_MS + RETRY_MS);
        let placed = &mut self.placed;
        let mut found = Vec::new();
        self.pending.retain(|(e, first)| {
            let chosen = pick(e, &cands, &tail).filter(|c| {
                // Told apart by a session: it may not name more calls than it shows.
                cands.len() <= 1 || {
                    let shown = tail(c).map_or(0, |t| notices(&t, e));
                    let used = placed
                        .iter()
                        .filter(|p| {
                            p.terminal == c.terminal
                                && p.tool == e.tool
                                && p.blocked == e.blocked
                                && p.time_ms.abs_diff(e.time_ms) <= WINDOW_MS
                        })
                        .count();
                    used < shown
                }
            });
            match chosen {
                Some(c) => {
                    if cands.len() > 1 {
                        placed.push(Placed {
                            terminal: c.terminal.clone(),
                            tool: e.tool.clone(),
                            blocked: e.blocked,
                            time_ms: e.time_ms,
                            at_ms: now_ms,
                        });
                    }
                    let who = Who {
                        time_ms: e.time_ms,
                        tool: e.shown.clone(),
                        terminal: c.terminal.clone(),
                        name: c.name.clone(),
                    };
                    found.push(Found { who, blocked: e.blocked });
                    false
                }
                None => now_ms.saturating_sub(*first) < RETRY_MS,
            }
        });
        found
    }
}

/// The one candidate this call came from: the only one there is, else the only one whose session shows it.
fn pick<'a>(e: &Entry, cands: &'a [Cand], tail: &dyn Fn(&Cand) -> Option<String>) -> Option<&'a Cand> {
    if let [only] = cands {
        return Some(only);
    }
    let mut hits = cands.iter().filter(|c| tail(c).is_some_and(|t| in_session(&t, e)));
    match (hits.next(), hits.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    }
}

/// Whether the session text (JSON lines) shows this call.
fn in_session(text: &str, e: &Entry) -> bool {
    notices(text, e) > 0
}

/// How many times the session text shows this call close in time: the guard's "blocked" notice for a block,
/// the same tool call with the same input otherwise. A subagent's side chain is not looked at.
fn notices(text: &str, e: &Entry) -> usize {
    let notice = format!("[safeagents] blocked call to `{}`", e.tool);
    text.lines()
        .filter(|line| {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return false };
            if v["isSidechain"] == true || v["type"] != "assistant" {
                return false;
            }
            let Some(at) = v["timestamp"].as_str().and_then(iso_ms) else { return false };
            if at.abs_diff(e.time_ms) > WINDOW_MS {
                return false;
            }
            v["message"]["content"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    if e.blocked {
                        item["type"] == "text" && item["text"].as_str().is_some_and(|t| t.contains(&notice))
                    } else {
                        item["type"] == "tool_use"
                            && item["name"].as_str() == Some(e.tool.as_str())
                            && item["input"] == e.input
                    }
                })
            })
        })
        .count()
}

/// `2026-12-18T22:23:45.123Z` as milliseconds since 1970; anything else is none.
fn iso_ms(s: &str) -> Option<u64> {
    let (date, time) = s.strip_suffix('Z')?.split_once('T')?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.splitn(3, ':').map(|p| p.parse::<i64>().ok());
    let (h, mi, sec) = (t.next()??, t.next()??, t.next()??);
    if !(1970..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..61).contains(&sec)
    {
        return None;
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms: i64 = format!("{frac:0<3}")[..3].parse().ok()?;
    // Days from 1970-01-01 (civil calendar).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from((((days * 24 + h) * 60 + mi) * 60 + sec) * 1000 + ms).ok()
}

/// Every answer kept (the newest last); a missing or unreadable file is none.
fn load(state: &Path) -> Vec<Who> {
    let bytes = std::fs::read(state.join(WHO_FILE)).unwrap_or_default();
    String::from_utf8_lossy(&bytes).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Add answers; past 2 MB only the newest half stays.
pub fn record(state: &Path, found: &[Who]) {
    let file = state.join(WHO_FILE);
    let mut text = String::new();
    for w in found {
        if let Ok(line) = serde_json::to_string(w) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    // A torn last line (a crash, another writer) must not swallow the first new one.
    let torn = std::fs::File::open(&file)
        .ok()
        .and_then(|mut f| {
            let len = f.metadata().ok()?.len().checked_sub(1)?;
            let mut last = [0u8];
            f.seek(SeekFrom::Start(len)).ok()?;
            f.read_exact(&mut last).ok()?;
            Some(last[0] != b'\n')
        })
        .unwrap_or(false);
    if torn {
        text.insert(0, '\n');
    }
    let wrote = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if wrote.is_err() || std::fs::metadata(&file).map_or(0, |m| m.len()) <= KEEP_BYTES {
        return;
    }
    if let Ok(all) = std::fs::read(&file) {
        let from = all.len() / 2;
        let cut = all[from..].iter().position(|b| *b == b'\n').map_or(all.len(), |i| from + i + 1);
        let _ = crate::paths::write_atomic(&file, &all[cut..]);
    }
}

/// Fill the `terminal` and `agent` of the calls in `safe calls` output. A call two terminals both claim stays unknown.
pub fn fill(json: &mut serde_json::Value, state: &Path) {
    use std::collections::hash_map::Entry as Slot;
    let all = load(state);
    let mut by_call: std::collections::HashMap<(u64, &str), Option<&Who>> = Default::default();
    for w in &all {
        match by_call.entry((w.time_ms, w.tool.as_str())) {
            Slot::Vacant(v) => {
                v.insert(Some(w));
            }
            Slot::Occupied(mut o) => {
                if o.get().is_some_and(|p| p.terminal != w.terminal) {
                    *o.get_mut() = None;
                }
            }
        }
    }
    let Some(calls) = json.get_mut("calls").and_then(serde_json::Value::as_array_mut) else { return };
    for c in calls {
        let (Some(time), Some(tool)) = (c["time_ms"].as_u64(), c["tool"].as_str()) else { continue };
        if let Some(Some(w)) = by_call.get(&(time, tool)) {
            let (terminal, name) = (w.terminal.clone(), w.name.clone());
            c["terminal"] = terminal.into();
            c["agent"] = name.into();
        }
    }
}

fn agent_name(t: &Terminal) -> String {
    match t.agent.as_ref().map(|a| a.agent.as_str()) {
        None | Some("claude") => "Claude Code".into(),
        Some(other) => other.into(),
    }
}

/// The live terminals the guard's agents are bound to. A remote terminal is never bound, so never here.
fn candidates(core: &crate::runtime::Core, state: &Path) -> Vec<Cand> {
    let mut seen = std::collections::BTreeSet::new();
    let st = core.lock();
    crate::safeagents::bound_terminals(state)
        .into_iter()
        .filter(|(_, terminal)| seen.insert(terminal.clone()))
        .filter_map(|(_, terminal)| {
            let t = st.reg.terminals.get(&crate::terminals::parse_id(&terminal)?).filter(|t| t.is_live())?;
            Some(Cand {
                name: agent_name(t),
                folder: t.last_cwd.clone().unwrap_or_else(|| t.cwd.clone()),
                session: t.labels.get("h0x.session").and_then(|s| s.strip_prefix("claude:")).map(str::to_string),
                terminal,
            })
        })
        .collect()
}

/// Raise `h0x.guard` on each terminal by the blocked calls just placed there. It only rises.
fn flag_blocks(core: &crate::runtime::Core, found: &[Found]) -> bool {
    let mut raised: std::collections::BTreeMap<u32, u64> = Default::default();
    for f in found.iter().filter(|f| f.blocked) {
        if let Some(id) = crate::terminals::parse_id(&f.who.terminal) {
            *raised.entry(id).or_default() += 1;
        }
    }
    let mut st = core.lock();
    let mut any = false;
    for (id, n) in raised {
        let Some(t) = st.reg.terminals.get(&id) else { continue };
        let was = t.clone();
        let total = t.labels.get(GUARD_LABEL).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).saturating_add(n);
        if t.labels.get(GUARD_LABEL).is_some_and(|v| *v == total.to_string()) {
            continue;
        }
        let changes = [(GUARD_LABEL.to_string(), total.to_string())].into();
        if st.reg.label(id, &changes).is_ok() {
            let labels = serde_json::to_value(&st.reg.terminals[&id].labels).unwrap_or_default();
            core.emit_from(&mut st, "labels", id, serde_json::json!({"labels": labels}), Some(&was));
            any = true;
        }
    }
    if any {
        core.save(&st);
    }
    any
}

/// Every 5 s: place the calls the guard wrote since the last look, and mask the lines read.
/// Costs a file size check when nothing happened.
pub async fn watch(core: Arc<crate::runtime::Core>) {
    let Some(journal) = crate::safeagents::journal_path() else { return };
    let state = core.paths.state.clone();
    let mut watch = Watch::at_end(&journal);
    let mut complained = false;
    loop {
        tokio::time::sleep(EVERY).await;
        let (c, s, j) = (core.clone(), state.clone(), journal.clone());
        let Ok((back, labelled)) = tokio::task::spawn_blocking(move || {
            let cands = || candidates(&c, &s);
            let tail = |cand: &Cand| crate::sessions::claude_tail(&cand.folder, cand.session.as_deref()?, SESSION_TAIL);
            let found = watch.tick(&j, crate::runtime::now_ms(), &cands, &tail);
            if !found.is_empty() {
                record(&s, &found.iter().map(|f| f.who.clone()).collect::<Vec<_>>());
            }
            let labelled = flag_blocks(&c, &found);
            (watch, labelled)
        })
        .await
        else {
            // A panic in the task loses its state: say so once and start again from the end of the journal.
            if !complained {
                eprintln!("core: the safeagents attribution stopped on an internal error and restarted");
                complained = true;
            }
            watch = Watch::at_end(&journal);
            continue;
        };
        watch = back;
        if labelled {
            let _ = core.flush_saved().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("h0x-safe-who-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn jline(t: f64, verdict: &str, tool: &str, cmd: &str) -> String {
        let args = serde_json::json!({ "command": cmd }).to_string();
        format!("{}\n", serde_json::json!({"id": 1, "time": t, "verdict": verdict, "tool": tool, "arguments": args}))
    }

    fn cand(terminal: &str) -> Cand {
        Cand {
            terminal: terminal.into(),
            name: "Claude Code".into(),
            folder: "/w".into(),
            session: Some(terminal.into()),
        }
    }

    fn entry(t: f64, verdict: &str, tool: &str, cmd: &str) -> Entry {
        crate::safe_journal::entry(jline(t, verdict, tool, cmd).trim()).unwrap()
    }

    /// A Claude session line at `iso` with one content item.
    fn session_line(iso: &str, item: serde_json::Value, extra: serde_json::Value) -> String {
        let mut v = serde_json::json!({"type": "assistant", "timestamp": iso, "message": {"content": [item]}});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        format!("{v}\n")
    }

    fn text(s: &str) -> serde_json::Value {
        serde_json::json!({"type": "text", "text": s})
    }

    fn tool_use(name: &str, cmd: &str) -> serde_json::Value {
        serde_json::json!({"type": "tool_use", "name": name, "input": {"command": cmd}})
    }

    #[test]
    fn iso_times_parse_to_epoch_milliseconds_and_nothing_else_does() {
        assert_eq!(iso_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_ms("2026-12-18T22:23:45.123Z"), Some(1_797_632_625_123));
        assert_eq!(iso_ms("2026-12-18T22:23:45Z"), Some(1_797_632_625_000));
        assert_eq!(iso_ms("2026-12-18T22:23:45.5Z"), Some(1_797_632_625_500));
        assert_eq!(iso_ms("2024-02-29T00:00:00Z"), Some(1_709_164_800_000), "leap day");
        for bad in [
            "",
            "2026-12-18",
            "2026-12-18T22:23:45",
            "2026-13-18T00:00:00Z",
            "2026-12-18T24:00:00Z",
            "x-y-zT1:2:3Z",
            "1969-12-31T00:00:00Z",
            "2026-12-18T22:23:45.1xZ",
        ] {
            assert_eq!(iso_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_new_bytes_are_read_a_half_line_waits_and_a_shorter_file_starts_over() {
        let d = dir("follow");
        let j = d.join("j.jsonl");
        assert_eq!(Watch::at_end(&j).follow.offset, 0, "no journal yet");
        std::fs::write(&j, jline(1.0, "blocked", "Bash", "old")).unwrap();
        let mut w = Watch::at_end(&j);
        assert!(!w.follow.changed(&j), "same size: nothing to read");
        let none = |_: &Cand| None;
        let no_cands = || vec![cand("t1")];
        assert!(w.tick(&j, 0, &no_cands, &none).is_empty(), "calls from before are nobody's");
        let mut text = jline(2.0, "flagged", "Bash", "new");
        let half = text.split_off(10);
        std::fs::OpenOptions::new().append(true).open(&j).unwrap().write_all(text.as_bytes()).unwrap();
        assert!(w.tick(&j, 0, &no_cands, &none).is_empty(), "half a line waits");
        std::fs::OpenOptions::new().append(true).open(&j).unwrap().write_all(half.as_bytes()).unwrap();
        let got = w.tick(&j, 0, &no_cands, &none);
        assert_eq!((got.len(), got[0].who.time_ms, got[0].who.terminal.as_str()), (1, 2000, "t1"));
        // truncated: starts again from 0, and reads the new first line
        std::fs::write(&j, jline(3.0, "blocked", "Bash", "x")).unwrap();
        let got = w.tick(&j, 0, &no_cands, &none);
        assert_eq!((got.len(), got[0].who.time_ms, got[0].blocked), (1, 3000, true));
        // not a call, not JSON, a line of another verdict: skipped
        std::fs::OpenOptions::new()
            .append(true)
            .open(&j)
            .unwrap()
            .write_all(
                format!("garbage\n{}{}", jline(4.0, "allowed", "Bash", "y"), jline(5.0, "flagged", "Bash", "z"))
                    .as_bytes(),
            )
            .unwrap();
        let got = w.tick(&j, 0, &no_cands, &none);
        assert_eq!(got.iter().map(|f| f.who.time_ms).collect::<Vec<_>>(), [5000]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_huge_line_is_skipped_and_the_next_ones_are_read() {
        let d = dir("huge");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let big = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(CHUNK + 10));
        std::fs::write(&j, format!("{big}{}", jline(7.0, "flagged", "Bash", "after"))).unwrap();
        let cands = || vec![cand("t1")];
        let none = |_: &Cand| None;
        let mut times = Vec::new();
        for _ in 0..4 {
            times.extend(w.tick(&j, 0, &cands, &none).iter().map(|f| f.who.time_ms));
        }
        assert_eq!(times, [7000]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn one_candidate_is_the_answer_two_need_their_session_to_show_the_call() {
        let e = entry(1_797_632_625.0, "blocked", "Bash", "curl x");
        let none = |_: &Cand| None;
        assert_eq!(pick(&e, &[cand("t1")], &none).map(|c| c.terminal.as_str()), Some("t1"));
        assert!(pick(&e, &[], &none).is_none(), "nobody bound");
        assert!(pick(&e, &[cand("t1"), cand("t2")], &none).is_none(), "no session text: unknown");
        let blocked = session_line(
            "2026-12-18T22:23:45.500Z",
            text("[safeagents] blocked call to `Bash`: x"),
            serde_json::json!({}),
        );
        let sessions = |c: &Cand| (c.terminal == "t2").then(|| blocked.clone());
        let two = [cand("t1"), cand("t2")];
        assert_eq!(pick(&e, &two, &sessions).map(|c| c.terminal.as_str()), Some("t2"));
        // both show it: the same tool at the same second in two agents
        let both = |_: &Cand| Some(blocked.clone());
        assert!(pick(&e, &two, &both).is_none());
        // a terminal without a session label can only be the single candidate
        let mut nolabel = cand("t3");
        nolabel.session = None;
        assert!(pick(&e, &[nolabel.clone(), cand("t1")], &sessions).is_none());
        assert_eq!(pick(&e, &[nolabel], &none).map(|c| c.terminal.as_str()), Some("t3"));
    }

    #[test]
    fn a_session_shows_a_call_only_by_the_same_tool_input_time_and_not_from_a_side_chain() {
        let block = entry(1_797_632_625.0, "blocked", "Bash", "a");
        let flag = entry(1_797_632_625.0, "flagged", "Bash", "ls -la");
        let at = "2026-12-18T22:23:45.500Z";
        let none = serde_json::json!({});
        let notice = text("so [safeagents] blocked call to `Bash` it said");
        assert!(in_session(&session_line(at, notice.clone(), none.clone()), &block));
        assert!(
            !in_session(&session_line(at, text("[safeagents] blocked call to `Read`"), none.clone()), &block),
            "other tool"
        );
        assert!(
            !in_session(&session_line(at, tool_use("Bash", "a"), none.clone()), &block),
            "a block needs the notice"
        );
        assert!(!in_session(&session_line(at, notice.clone(), serde_json::json!({"isSidechain": true})), &block));
        assert!(
            !in_session(&session_line("2026-12-18T22:30:00.000Z", notice.clone(), none.clone()), &block),
            "too far in time"
        );
        assert!(
            in_session(&session_line("2026-12-18T22:25:44.000Z", notice.clone(), none.clone()), &block),
            "inside the window"
        );
        let mut no_time =
            serde_json::from_str::<serde_json::Value>(session_line(at, notice, none.clone()).trim()).unwrap();
        no_time.as_object_mut().unwrap().remove("timestamp");
        assert!(!in_session(&no_time.to_string(), &block), "no time: not shown");
        assert!(in_session(&session_line(at, tool_use("Bash", "ls -la"), none.clone()), &flag));
        assert!(!in_session(&session_line(at, tool_use("Bash", "ls"), none.clone()), &flag), "other input");
        assert!(!in_session(&session_line(at, text("[safeagents] blocked call to `Bash`"), none.clone()), &flag));
        assert!(!in_session("not json\n\n{\"type\":\"user\"}\n", &flag));
        let mut user =
            serde_json::from_str::<serde_json::Value>(session_line(at, tool_use("Bash", "ls -la"), none).trim())
                .unwrap();
        user["type"] = "user".into();
        assert!(!in_session(&user.to_string(), &flag));
    }

    #[test]
    fn a_call_placed_late_is_retried_for_a_minute_then_dropped() {
        let d = dir("retry");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let line = session_line(
            "2026-12-18T22:23:45.500Z",
            text("[safeagents] blocked call to `Bash`"),
            serde_json::json!({}),
        );
        std::fs::write(&j, jline(1_797_632_625.0, "blocked", "Bash", "a")).unwrap();
        let two = || vec![cand("t1"), cand("t2")];
        let nothing = |_: &Cand| None;
        assert!(w.tick(&j, 1_000, &two, &nothing).is_empty());
        let late = |c: &Cand| (c.terminal == "t1").then(|| line.clone());
        assert!(w.tick(&j, 30_000, &two, &nothing).is_empty(), "still waiting");
        let got = w.tick(&j, 31_000, &two, &late);
        assert_eq!((got.len(), got[0].who.terminal.as_str()), (1, "t1"));
        assert!(w.tick(&j, 32_000, &two, &late).is_empty(), "placed once");
        // never placed: dropped after 60 s, and not tried again
        std::fs::OpenOptions::new()
            .append(true)
            .open(&j)
            .unwrap()
            .write_all(jline(1_797_632_700.0, "blocked", "Bash", "b").as_bytes())
            .unwrap();
        assert!(w.tick(&j, 100_000, &two, &nothing).is_empty());
        assert!(w.tick(&j, 161_000, &two, &nothing).is_empty());
        assert!(w.pending.is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn answers_are_kept_joined_on_time_and_tool_and_a_contested_call_stays_unknown() {
        let d = dir("fill");
        let who = |t: u64, tool: &str, term: &str| Who {
            time_ms: t,
            tool: tool.into(),
            terminal: term.into(),
            name: "Claude Code".into(),
        };
        record(
            &d,
            &[
                who(1000, "Bash", "t1"),
                who(2000, "Bash", "t2"),
                who(2000, "Bash", "t3"),
                who(3000, "Bash", "t4"),
                who(3000, "Bash", "t4"),
            ],
        );
        std::fs::OpenOptions::new().append(true).open(d.join(WHO_FILE)).unwrap().write_all(b"junk\n").unwrap();
        let call = |t: u64, tool: &str| serde_json::json!({"time_ms": t, "tool": tool, "terminal": null, "agent": "Claude Code"});
        let mut json = serde_json::json!({"calls": [call(1000, "Bash"), call(1000, "Read"), call(2000, "Bash"), call(3000, "Bash"), {"x": 1}], "counts": {}});
        fill(&mut json, &d);
        let terminals: Vec<_> = json["calls"].as_array().unwrap().iter().map(|c| c["terminal"].clone()).collect();
        assert_eq!(
            terminals,
            [
                serde_json::json!("t1"),
                serde_json::Value::Null,
                serde_json::Value::Null,
                serde_json::json!("t4"),
                serde_json::Value::Null
            ]
        );
        let mut empty = serde_json::json!({"calls": [call(1, "Bash")]});
        fill(&mut empty, &d.join("nothing here"));
        assert!(empty["calls"][0]["terminal"].is_null());
        let mut odd = serde_json::json!({"calls": 5});
        fill(&mut odd, &d);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_answers_file_is_cut_to_its_newest_half() {
        let d = dir("cap");
        let many: Vec<Who> = (0..30_000u64)
            .map(|i| Who { time_ms: i, tool: "Bash".into(), terminal: "t1".into(), name: "x".repeat(40) })
            .collect();
        record(&d, &many);
        let kept = load(&d);
        let size = std::fs::metadata(d.join(WHO_FILE)).unwrap().len();
        assert!(size <= KEEP_BYTES, "{size}");
        assert!(kept.len() > 5_000 && kept.len() < 30_000, "{}", kept.len());
        assert_eq!(kept.last().unwrap().time_ms, 29_999, "the newest stay");
        assert_eq!(kept[0].time_ms, 30_000 - kept.len() as u64, "a whole line each, no gap");
        let _ = std::fs::remove_dir_all(d);
    }

    fn append(journal: &Path, bytes: &[u8]) {
        std::fs::OpenOptions::new().create(true).append(true).open(journal).unwrap().write_all(bytes).unwrap();
    }

    fn who(time_ms: u64, terminal: &str) -> Who {
        Who { time_ms, tool: "Bash".into(), terminal: terminal.into(), name: "Claude Code".into() }
    }

    fn filled(json: &serde_json::Value) -> Vec<serde_json::Value> {
        json["calls"].as_array().unwrap().iter().map(|c| c["terminal"].clone()).collect()
    }

    /// A core of its own, with no terminals.
    fn test_core(tag: &str) -> (Arc<crate::runtime::Core>, PathBuf) {
        let root = dir(tag);
        let paths = crate::paths::Paths {
            state: root.join("state"),
            config: root.join("config.toml"),
            socket: root.join("run/core.sock"),
            holder_socket: root.join("run/core.holder.sock"),
        };
        paths.create_dirs().unwrap();
        let info = crate::api::CoreInfo { id: "test".into(), name: "test".into() };
        (crate::runtime::Core::start(paths, info).unwrap(), root)
    }

    /// A new terminal whose `h0x.guard` is `guard`.
    fn guarded(core: &crate::runtime::Core, guard: Option<&str>) -> u32 {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
        let id = st.reg.create(new, 0).unwrap();
        if let Some(v) = guard {
            st.reg.terminals.get_mut(&id).unwrap().labels.insert(GUARD_LABEL.into(), v.into());
        }
        id
    }

    fn guard_of(core: &crate::runtime::Core, id: u32) -> Option<String> {
        core.lock().reg.terminals.get(&id).and_then(|t| t.labels.get(GUARD_LABEL).cloned())
    }

    fn placed(terminal: &str, blocked: bool) -> Found {
        Found { who: who(1000, terminal), blocked }
    }

    async fn drop_core(core: Arc<crate::runtime::Core>, root: PathBuf) {
        let _ = core.flush_saved().await;
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_guard_label_counts_up_from_odd_values_without_a_panic_or_a_wrap() {
        let (core, root) = test_core("guard-odd");
        // (the label before, blocked calls placed, the label after)
        let cases = [
            (None, 1, "1"),
            (Some("abc"), 1, "1"), // pinned: a value that is no number starts again from 0
            (Some("+5"), 1, "6"),  // Rust's u64 parse takes a leading `+`
            (Some("007"), 1, "8"),
            (Some("-3"), 1, "1"),
            (Some(" 4"), 1, "1"),
            // saturates at u64::MAX
            (Some("18446744073709551614"), 3, "18446744073709551615"),
            // pinned: past u64::MAX is no number either
            (Some("18446744073709551616"), 1, "1"),
        ];
        let mut found = Vec::new();
        let mut ids = Vec::new();
        for (was, n, _) in cases {
            let id = guarded(&core, was);
            found.extend((0..n).map(|_| placed(&crate::terminals::address(id), true)));
            ids.push(id);
        }
        assert!(flag_blocks(&core, &found));
        for ((was, n, want), id) in cases.iter().zip(ids) {
            assert_eq!(guard_of(&core, id).as_deref(), Some(*want), "{was:?} + {n}");
        }
        drop_core(core, root).await;
    }

    #[tokio::test]
    async fn a_block_placed_on_a_terminal_that_ended_or_is_gone_labels_no_other_and_never_panics() {
        let (core, root) = test_core("guard-ended");
        let (ended, gone, other) = (guarded(&core, None), guarded(&core, None), guarded(&core, None));
        {
            let mut st = core.lock();
            st.reg.finish(ended, Some(0), None, "exited", 0);
            st.reg.terminals.remove(&gone);
        }
        let address = crate::terminals::address;
        let seq = || core.lock().events.seq;
        let before = seq();
        let nowhere = [placed(&address(gone), true), placed("not an id", true), placed("", true)];
        assert!(!flag_blocks(&core, &nowhere), "nothing left to label");
        assert_eq!(seq(), before, "no event for a terminal that is gone");
        assert!(!core.lock().reg.terminals.contains_key(&gone), "a gone terminal is not brought back");
        // pinned: the record of a terminal that finished after the match still gets the count
        assert!(flag_blocks(&core, &[placed(&address(ended), true), placed(&address(gone), true)]));
        assert_eq!(guard_of(&core, ended).as_deref(), Some("1"));
        assert_eq!(guard_of(&core, other), None);
        drop_core(core, root).await;
    }

    #[tokio::test]
    async fn the_guard_label_is_emitted_only_when_its_value_changes() {
        let (core, root) = test_core("guard-emit");
        let id = guarded(&core, None);
        let t = crate::terminals::address(id);
        let seq = || core.lock().events.seq;
        let before = seq();
        assert!(!flag_blocks(&core, &[]));
        assert!(!flag_blocks(&core, &[placed(&t, false), placed(&t, false)]), "flag and warn never set it");
        assert_eq!((seq(), guard_of(&core, id)), (before, None));
        assert!(flag_blocks(&core, &[placed(&t, true), placed(&t, true)]));
        assert_eq!((seq(), guard_of(&core, id).as_deref()), (before + 1, Some("2")), "one event for the batch");
        core.lock().reg.terminals.get_mut(&id).unwrap().labels.insert(GUARD_LABEL.into(), u64::MAX.to_string());
        let at_max = seq();
        let changed = flag_blocks(&core, &[placed(&t, true)]);
        assert_eq!(guard_of(&core, id), Some(u64::MAX.to_string()), "no wrap");
        assert_eq!((changed, seq()), (false, at_max), "at u64::MAX the value stays, so no labels event");
        drop_core(core, root).await;
    }

    #[test]
    fn journal_lines_missing_a_time_or_verdict_or_with_a_wrong_typed_time_are_skipped() {
        use crate::safe_journal::entry;
        let bad = [
            r#"{"verdict":"blocked","tool":"Bash"}"#,
            r#"{"time":1,"tool":"Bash"}"#,
            r#"{"time":"1797632625","verdict":"blocked","tool":"Bash"}"#,
            r#"{"time":null,"verdict":"blocked","tool":"Bash"}"#,
            r#"{"time":true,"verdict":"blocked","tool":"Bash"}"#,
            r#"{"time":[1],"verdict":"blocked","tool":"Bash"}"#,
            r#"{"time":-1,"verdict":"blocked","tool":"Bash"}"#,
            r#"{"time":1,"verdict":7,"tool":"Bash"}"#,
            r#"{"time":1,"verdict":"blocked","tool":7}"#,
            "{}",
            "[]",
            "null",
            "1",
            "\"blocked\"",
        ];
        for line in bad {
            assert_eq!(entry(line), None, "{line}");
        }
        // pinned: no tool is an empty one, as `safe calls` shows it, so the join key still agrees
        let toolless = entry(r#"{"time":1.5,"verdict":"suspicious"}"#).unwrap();
        assert_eq!(
            (toolless.time_ms, toolless.tool.as_str(), toolless.shown.as_str(), toolless.blocked),
            (1500, "", "", false)
        );
        let d = dir("bad-lines");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let all: String = bad.iter().map(|l| format!("{l}\n")).collect();
        append(&j, format!("{all}{}", jline(9.0, "blocked", "Bash", "ok")).as_bytes());
        let got = w.tick(&j, 0, &|| vec![cand("t1")], &|_: &Cand| None);
        assert_eq!(got.iter().map(|f| f.who.time_ms).collect::<Vec<_>>(), [9000]);
        assert!(w.pending.is_empty(), "a skipped line is not retried");
        assert_eq!(w.follow.offset, std::fs::metadata(&j).unwrap().len());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_multi_byte_character_cut_by_the_read_waits_and_arrives_whole() {
        let d = dir("utf8");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let cmd = "echo 준비 é";
        let before = jline(1.0, "allowed", "Bash", "ls");
        let line = jline(1_797_632_625.0, "flagged", "Bash", cmd);
        let cut = line.find('준').unwrap() + 1;
        let session = session_line("2026-12-18T22:23:45.500Z", tool_use("Bash", cmd), serde_json::json!({}));
        let two = || vec![cand("t1"), cand("t2")];
        let tail = |c: &Cand| (c.terminal == "t2").then(|| session.clone());
        append(&j, before.as_bytes());
        append(&j, &line.as_bytes()[..cut]);
        assert!(w.tick(&j, 0, &two, &tail).is_empty(), "half a character waits");
        assert_eq!(w.follow.offset, before.len() as u64, "read up to the last whole line");
        append(&j, &line.as_bytes()[cut..]);
        let got = w.tick(&j, 0, &two, &tail);
        assert_eq!(
            got.iter().map(|f| f.who.terminal.as_str()).collect::<Vec<_>>(),
            ["t2"],
            "the input matched as written"
        );
        assert_eq!(w.follow.offset, (before.len() + line.len()) as u64);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_rotated_journal_smaller_than_the_offset_is_read_from_its_start_and_a_larger_one_from_the_old_offset() {
        let d = dir("rotate");
        let j = d.join("j.jsonl");
        let old = format!("{}{}", jline(1.0, "blocked", "Bash", "old one"), jline(2.0, "blocked", "Bash", "old two"));
        std::fs::write(&j, &old).unwrap();
        let mut w = Watch::at_end(&j);
        let times = |w: &mut Watch| -> Vec<u64> {
            w.tick(&j, 0, &|| vec![cand("t1")], &|_: &Cand| None).iter().map(|f| f.who.time_ms).collect()
        };
        let smaller = jline(3.0, "blocked", "Bash", "new");
        assert!(smaller.len() < old.len());
        std::fs::write(&j, &smaller).unwrap();
        assert_eq!(times(&mut w), [3000], "smaller: read from the start");
        let offset = w.follow.offset as usize;
        // larger: its first line runs past the old offset
        let first = jline(4.0, "blocked", "Bash", &"x".repeat(offset * 2));
        let rest = format!("{}{}", jline(5.0, "blocked", "Bash", "five"), jline(6.0, "flagged", "Bash", "six"));
        std::fs::write(&j, format!("{first}{rest}")).unwrap();
        // pinned: a larger file is not known to be new; what lay before the old offset is missed and the cut line skipped
        assert_eq!(times(&mut w), [5000, 6000]);
        assert_eq!(w.follow.offset, (first.len() + rest.len()) as u64);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn an_idle_journal_asks_for_no_candidates_or_sessions() {
        let d = dir("idle");
        let j = d.join("j.jsonl");
        let never = || -> Vec<Cand> { panic!("candidates asked for with nothing to place") };
        let never_tail = |_: &Cand| -> Option<String> { panic!("a session read with nothing to place") };
        let mut w = Watch::at_end(&j);
        assert!(w.tick(&j, 0, &never, &never_tail).is_empty(), "no journal");
        std::fs::write(&j, jline(1.0, "allowed", "Bash", "ls")).unwrap();
        assert!(w.tick(&j, 0, &never, &never_tail).is_empty(), "only a call of no interest");
        assert!(w.tick(&j, 0, &never, &never_tail).is_empty(), "unchanged");
        std::fs::remove_file(&j).unwrap();
        assert!(w.tick(&j, 0, &never, &never_tail).is_empty(), "journal gone");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_same_blocked_tool_and_time_in_two_terminals_goes_to_the_one_whose_session_shows_the_notice() {
        let d = dir("twins");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let (at, none) = ("2026-12-18T22:23:45.500Z", serde_json::json!({}));
        // both tried the same call; t1 was told only of another tool's block
        let t1 = format!(
            "{}{}",
            session_line(at, tool_use("Bash", "rm -rf x"), none.clone()),
            session_line(at, text("[safeagents] blocked call to `Read`"), none.clone())
        );
        let t2 = format!(
            "{}{}",
            session_line(at, tool_use("Bash", "rm -rf x"), none.clone()),
            session_line(at, text("[safeagents] blocked call to `Bash`: rm"), none)
        );
        let tail = |c: &Cand| Some(if c.terminal == "t1" { t1.clone() } else { t2.clone() });
        append(&j, jline(1_797_632_625.0, "blocked", "Bash", "rm -rf x").as_bytes());
        let got = w.tick(&j, 0, &|| vec![cand("t1"), cand("t2")], &tail);
        assert_eq!(got.iter().map(|f| (f.who.terminal.as_str(), f.blocked)).collect::<Vec<_>>(), [("t2", true)]);
        record(&d, &got.iter().map(|f| f.who.clone()).collect::<Vec<_>>());
        let mut json =
            serde_json::json!({"calls": [{"time_ms": 1_797_632_625_000u64, "tool": "Bash", "terminal": null}]});
        fill(&mut json, &d);
        assert_eq!(filled(&json), [serde_json::json!("t2")]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_block_notice_the_user_typed_or_a_tool_returned_never_places_a_call() {
        use serde_json::json;
        let block = entry(1_797_632_625.0, "blocked", "Bash", "curl x");
        let flag = entry(1_797_632_625.0, "flagged", "Bash", "curl x");
        let at = "2026-12-18T22:23:45.500Z";
        let notice = "[safeagents] blocked call to `Bash`";
        let line = |v: serde_json::Value| format!("{v}\n");
        let user = |content: serde_json::Value| {
            line(json!({"type": "user", "timestamp": at, "message": {"role": "user", "content": content}}))
        };
        let spoofs = [
            // the user typed it
            user(json!(notice)),
            user(json!([{"type": "text", "text": notice}])),
            // a tool returned it
            user(json!([{"type": "tool_result", "tool_use_id": "x", "content": notice}])),
            line(json!({"type": "user", "timestamp": at, "toolUseResult": {"stdout": notice},
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "x",
                    "content": [{"type": "text", "text": notice}]}]}})),
            session_line(at, json!({"type": "tool_result", "content": [{"type": "text", "text": notice}]}), json!({})),
            // the assistant only ran it or thought it
            session_line(at, tool_use("Bash", &format!("echo '{notice}'")), json!({})),
            session_line(at, json!({"type": "thinking", "thinking": notice}), json!({})),
            // not a list of content items
            line(json!({"type": "assistant", "timestamp": at, "message": {"content": notice}})),
            line(json!({"type": "summary", "summary": notice, "timestamp": at})),
            line(json!({"type": "system", "content": notice, "timestamp": at})),
        ];
        for s in &spoofs {
            assert!(!in_session(s, &block), "{s}");
        }
        // a user line carrying the same tool call does not show a flagged one either
        assert!(!in_session(
            &user(json!([{"type": "tool_use", "name": "Bash", "input": {"command": "curl x"}}])),
            &flag
        ));
        let all = spoofs.concat();
        let real = session_line(at, text(notice), json!({}));
        assert!(!in_session(&all, &block));
        assert!(in_session(&real, &block), "control: the assistant's own notice");
        let two = [cand("t1"), cand("t2")];
        let tails = |c: &Cand| Some(if c.terminal == "t1" { all.clone() } else { real.clone() });
        assert_eq!(pick(&block, &two, &tails).map(|c| c.terminal.as_str()), Some("t2"), "spoofs do not contest it");
        let only_spoofs = |c: &Cand| (c.terminal == "t1").then(|| all.clone());
        assert!(pick(&block, &two, &only_spoofs).is_none(), "nor take it alone");
    }

    #[test]
    fn iso_times_with_a_zone_offset_or_odd_fractions_are_pinned() {
        let base = 1_797_632_625_000;
        assert_eq!(iso_ms("2026-12-18T22:23:45.123456Z"), Some(base + 123), "cut to milliseconds");
        assert_eq!(iso_ms("2026-12-18T22:23:45.9999Z"), Some(base + 999), "cut, not rounded");
        assert_eq!(iso_ms("2026-12-18T22:23:45.000001Z"), Some(base));
        assert_eq!(iso_ms("2026-12-18T22:23:45.1234567890123456789012345Z"), Some(base + 123));
        // pinned leniencies
        assert_eq!(iso_ms("2026-12-18T22:23:45.Z"), Some(base), "an empty fraction");
        assert_eq!(iso_ms("2026-02-31T00:00:00Z"), iso_ms("2026-03-03T00:00:00Z"), "a day past the month's end");
        assert_eq!(iso_ms("2026-12-31T23:59:60Z"), iso_ms("2027-01-01T00:00:00Z"), "a leap second");
        for bad in [
            "2026-12-19T03:53:45+05:30",
            "2026-12-19T03:53:45.123+05:30",
            "2026-12-18T22:23:45.123+00:00",
            "2026-12-18T14:23:45-08:00",
            "2026-12-18T22:23:45.123z",
            "2026-12-18 22:23:45Z",
            "1969-12-31T23:59:59.999Z",
            "0000-01-01T00:00:00Z",
            "-2026-12-18T00:00:00Z",
            "Z",
            "T",
            "TZ",
            "2026-12-18TZ",
            "2026-12-18T22:23Z",
            "2026-12-18T22:23:45:00Z",
            "2026-12-18T22:23:45.-1Z",
            "2026-12-18T22:23:45.1.2Z",
            "2026-00-10T00:00:00Z",
            "2026-12-00T00:00:00Z",
            "2026-12-18T22:60:00Z",
            "２０２６-12-18T22:23:45Z",
            "2026-12-18T22:23:45.１Z",
        ] {
            assert_eq!(iso_ms(bad), None, "{bad}");
        }
        let block = entry(1_797_632_625.0, "blocked", "Bash", "a");
        let notice = text("[safeagents] blocked call to `Bash`");
        let ist = session_line("2026-12-19T03:53:45.500+05:30", notice, serde_json::json!({}));
        assert!(!in_session(&ist, &block), "the same instant with an offset never shows the call");
    }

    #[test]
    fn an_absurd_year_in_a_session_time_is_none_not_a_panic() {
        assert_eq!(iso_ms("9223372036854775807-01-01T00:00:00Z"), None);
        let _ = iso_ms("300000000-01-01T00:00:00Z");
        let block = entry(1_797_632_625.0, "blocked", "Bash", "a");
        let notice = text("[safeagents] blocked call to `Bash`");
        let far = session_line("300000000-01-01T00:00:00Z", notice, serde_json::json!({}));
        assert!(!in_session(&far, &block));
    }

    #[test]
    fn the_answers_file_stays_whole_at_exactly_2_mib_and_is_cut_one_byte_past() {
        let d = dir("cap-edge");
        let file = d.join(WHO_FILE);
        // an answer whose line, with its newline, is `len` bytes
        let sized = |t: u64, len: usize| {
            let mut w = who(t, "t1");
            w.name = String::new();
            let bare = serde_json::to_string(&w).unwrap().len() + 1;
            w.name = "x".repeat(len - bare);
            w
        };
        let body: String =
            (0..2047u64).map(|i| format!("{}\n", serde_json::to_string(&sized(1000 + i, 1024)).unwrap())).collect();
        assert_eq!(body.len() as u64, KEEP_BYTES - 1024);
        std::fs::write(&file, &body).unwrap();
        record(&d, &[sized(9000, 1024)]);
        assert_eq!(std::fs::metadata(&file).unwrap().len(), KEEP_BYTES, "exactly 2 MiB stays whole");
        assert_eq!(load(&d).len(), 2048);
        std::fs::write(&file, &body).unwrap();
        record(&d, &[sized(9001, 1025)]);
        let size = std::fs::metadata(&file).unwrap().len();
        let kept = load(&d);
        assert!(size <= KEEP_BYTES / 2 + 1025, "{size}");
        assert_eq!(kept.last().unwrap().time_ms, 9001, "the newest stays");
        assert_eq!(kept[kept.len() - 2].time_ms, 1000 + 2046);
        assert!(kept[..kept.len() - 1].windows(2).all(|p| p[1].time_ms == p[0].time_ms + 1), "no gap");
        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), kept.len(), "whole lines only");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_line_of_bytes_that_are_not_text_in_the_answers_file_costs_only_itself() {
        let d = dir("not-text");
        let mut bytes = Vec::new();
        for part in [
            serde_json::to_vec(&who(1000, "t1")).unwrap(),
            b"\n\xff\xfe\x00 not text\n{\"time_ms\":\"x\"}\n".to_vec(),
            serde_json::to_vec(&who(2000, "t2")).unwrap(),
            b"\n".to_vec(),
        ] {
            bytes.extend(part);
        }
        std::fs::write(d.join(WHO_FILE), bytes).unwrap();
        let mut json =
            serde_json::json!({"calls": [{"time_ms": 1000, "tool": "Bash"}, {"time_ms": 2000, "tool": "Bash"}]});
        fill(&mut json, &d);
        assert_eq!(filled(&json), [serde_json::json!("t1"), serde_json::json!("t2")]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn an_answer_cut_off_mid_line_does_not_take_the_next_one_with_it() {
        let d = dir("torn");
        let mut bytes = serde_json::to_vec(&who(1000, "t1")).unwrap();
        bytes.extend(b"\n{\"time_ms\":2000,\"to");
        std::fs::write(d.join(WHO_FILE), bytes).unwrap();
        record(&d, &[who(3000, "t3")]);
        let mut json =
            serde_json::json!({"calls": [{"time_ms": 1000, "tool": "Bash"}, {"time_ms": 3000, "tool": "Bash"}]});
        fill(&mut json, &d);
        assert_eq!(filled(&json), [serde_json::json!("t1"), serde_json::json!("t3")]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn fill_leaves_output_without_a_list_of_calls_as_it_was() {
        use serde_json::json;
        let d = dir("fill-shapes");
        record(&d, &[who(1000, "t1")]);
        let mut mixed = json!({"calls": [1, "x", null, [], {"time_ms": 1000, "tool": "Bash"}]});
        fill(&mut mixed, &d);
        assert_eq!(
            mixed["calls"],
            json!([1, "x", null, [], {"time_ms": 1000, "tool": "Bash", "terminal": "t1", "agent": "Claude Code"}])
        );
        for shape in [
            json!({"calls": null}),
            json!({"calls": 5}),
            json!({"calls": "x"}),
            json!({"calls": {"time_ms": 1000, "tool": "Bash"}}),
            json!({"calls": []}),
            json!({"counts": {}}),
        ] {
            let mut out = shape.clone();
            fill(&mut out, &d);
            assert_eq!(out, shape);
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn one_notice_places_at_most_one_blocked_call() {
        let d = dir("once");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let notice = session_line(
            "2026-12-18T22:23:45.500Z",
            text("[safeagents] blocked call to `Bash`"),
            serde_json::json!({}),
        );
        let two = || vec![cand("t1"), cand("t2")];
        let t1_only = |c: &Cand| (c.terminal == "t1").then(|| notice.clone());
        // two identical journal lines, one notice
        let line = jline(1_797_632_625.0, "blocked", "Bash", "a");
        std::fs::write(&j, format!("{line}{line}")).unwrap();
        let got = w.tick(&j, 1_000, &two, &t1_only);
        assert_eq!(got.len(), 1, "one notice, one call");
        assert_eq!(got[0].who.terminal, "t1");
        assert_eq!(w.pending.len(), 1, "the other waits");
        assert!(w.tick(&j, 5_000, &two, &t1_only).is_empty());
        assert!(w.tick(&j, 62_000, &two, &t1_only).is_empty(), "and expires");
        assert!(w.pending.is_empty());
        // two notices place two
        let both = format!("{notice}{notice}");
        let t1_twice = |c: &Cand| (c.terminal == "t1").then(|| both.clone());
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        std::fs::write(&j, format!("{line}{line}{line}")).unwrap();
        let got = w.tick(&j, 1_000, &two, &t1_twice);
        assert_eq!(got.len(), 2);
        assert_eq!(w.pending.len(), 1);
        let _ = std::fs::remove_dir_all(d);
    }

    /// A fake key, built here so that no scanner takes it for a real one.
    fn secret() -> String {
        format!("sk-{}", "Zq9".repeat(8))
    }

    /// A call whose command holds the secret, and the same line as it should be once masked.
    fn secret_line(t: f64) -> (String, String) {
        let line = jline(t, "blocked", "Bash", &format!("echo {} | wc", secret()));
        let masked = line.replace(&secret(), &"*".repeat(secret().len()));
        (line, masked)
    }

    /// One look with a single terminal to choose: the times of the calls placed.
    fn look(w: &mut Watch, journal: &Path) -> Vec<u64> {
        w.tick(journal, 0, &|| vec![cand("t1")], &|_| None).iter().map(|f| f.who.time_ms).collect()
    }

    #[test]
    fn lines_from_before_the_start_are_masked_once_and_then_only_new_ones() {
        let d = dir("mask-start");
        let j = d.join("j.jsonl");
        let (old, old_masked) = secret_line(1.0);
        std::fs::write(&j, format!("{old}{old}")).unwrap();
        let mut w = Watch::at_end(&j);
        assert!(look(&mut w, &j).is_empty(), "nobody's calls");
        assert_eq!(std::fs::read_to_string(&j).unwrap(), format!("{old_masked}{old_masked}"));
        // Put the secret back without a change of length: a line that was done is not looked at again.
        std::fs::write(&j, format!("{old}{old}")).unwrap();
        let (new, new_masked) = secret_line(2.0);
        append(&j, new.as_bytes());
        assert_eq!(look(&mut w, &j), [2000]);
        assert_eq!(std::fs::read_to_string(&j).unwrap(), format!("{old}{old}{new_masked}"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn half_a_line_at_the_start_waits_and_is_masked_when_it_is_whole() {
        let d = dir("mask-half");
        let j = d.join("j.jsonl");
        let (line, masked) = secret_line(1.0);
        // Cut inside the secret, so the half already holds a part of it.
        let cut = line.find("sk-").unwrap() + 22;
        std::fs::write(&j, format!("{line}{}", &line[..cut])).unwrap();
        let mut w = Watch::at_end(&j);
        look(&mut w, &j);
        assert_eq!(std::fs::read_to_string(&j).unwrap(), format!("{masked}{}", &line[..cut]));
        append(&j, &line.as_bytes()[cut..line.len() - 1]);
        look(&mut w, &j);
        let whole = line.trim_end();
        assert_eq!(std::fs::read_to_string(&j).unwrap(), format!("{masked}{whole}"), "no line break yet");
        append(&j, b"\n");
        look(&mut w, &j);
        assert_eq!(std::fs::read_to_string(&j).unwrap(), format!("{masked}{masked}"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_journal_with_nothing_to_mask_is_not_written() {
        let d = dir("mask-none");
        let j = d.join("j.jsonl");
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let age = || std::fs::OpenOptions::new().write(true).open(&j).unwrap().set_modified(old).unwrap();
        let modified = || std::fs::metadata(&j).unwrap().modified().unwrap();
        let plain = format!("\n\r\ngarbage\n{}", jline(1.0, "blocked", "Bash", r"type C:\Users\me\key.txt"));
        std::fs::write(&j, &plain).unwrap();
        age();
        let mut w = Watch::at_end(&j);
        look(&mut w, &j);
        assert_eq!(modified(), old, "the lines from before");
        append(&j, plain.as_bytes());
        age();
        assert_eq!(look(&mut w, &j), [1000]);
        assert_eq!((modified(), std::fs::read_to_string(&j).unwrap()), (old, format!("{plain}{plain}")));
        // Masked already, by an earlier run of the core: not written again.
        let (line, masked) = secret_line(2.0);
        append(&j, line.as_bytes());
        look(&mut w, &j);
        age();
        look(&mut Watch::at_end(&j), &j);
        assert_eq!((modified(), std::fs::read_to_string(&j).unwrap()), (old, format!("{plain}{plain}{masked}")));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn lines_appended_while_masking_are_never_damaged_or_missed() {
        const LINES: u32 = 300;
        let d = dir("mask-race");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let line = |n: u32| match n % 3 {
            0 => (jline(f64::from(n), "blocked", "Bash", "ls -la"), jline(f64::from(n), "blocked", "Bash", "ls -la")),
            _ => secret_line(f64::from(n)),
        };
        let mut seen = Vec::new();
        std::thread::scope(|s| {
            let guard = s.spawn(|| {
                for n in 0..LINES {
                    let (text, _) = line(n);
                    // Now and then a line comes in two writes.
                    let (a, b) = text.as_bytes().split_at(if n % 7 == 0 { 60 } else { text.len() });
                    append(&j, a);
                    if !b.is_empty() {
                        append(&j, b);
                    }
                }
            });
            while !guard.is_finished() {
                seen.extend(look(&mut w, &j));
            }
        });
        seen.extend(look(&mut w, &j));
        let want: String = (0..LINES).map(|n| line(n).1).collect();
        let got = std::fs::read_to_string(&j).unwrap();
        assert_eq!(got.len(), want.len());
        for (n, (got, want)) in got.lines().zip(want.lines()).enumerate() {
            assert_eq!(got, want, "line {n}");
        }
        assert_eq!(seen, (0..LINES).map(|n| u64::from(n) * 1000).collect::<Vec<_>>(), "each call once, in order");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_line_over_the_read_limit_is_left_alone_and_the_next_is_masked() {
        let d = dir("mask-huge");
        let j = d.join("j.jsonl");
        let (line, masked) = secret_line(1.0);
        let huge = format!("{{\"pad\":\"{} {}\"}}\n", secret(), "x".repeat(CHUNK));
        std::fs::write(&j, "").unwrap();
        // There at the start, and then again as new lines.
        let mut w = Watch::at_end(&j);
        for round in 0..2 {
            append(&j, format!("{line}{huge}{line}").as_bytes());
            if round == 0 {
                w = Watch::at_end(&j);
            }
            for _ in 0..4 {
                look(&mut w, &j);
            }
            let text = std::fs::read_to_string(&j).unwrap();
            let want = format!("{masked}{huge}{masked}").repeat(round + 1);
            assert!(text == want, "round {round}: {} bytes, {} wanted", text.len(), want.len());
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_journal_that_is_missing_emptied_shortened_or_replaced_is_masked_again_from_its_start() {
        let d = dir("mask-replaced");
        let j = d.join("j.jsonl");
        let (line, masked) = secret_line(1.0);
        let read = || std::fs::read_to_string(&j).unwrap();
        let mut w = Watch::at_end(&j);
        assert!(look(&mut w, &j).is_empty(), "missing");
        std::fs::write(&j, line.repeat(3)).unwrap();
        assert_eq!(look(&mut w, &j), [1000; 3]);
        assert_eq!(read(), masked.repeat(3), "created");
        std::fs::write(&j, &line).unwrap();
        assert_eq!(look(&mut w, &j), [1000]);
        assert_eq!(read(), masked, "shortened");
        std::fs::write(&j, "").unwrap();
        assert!(look(&mut w, &j).is_empty());
        assert_eq!(read(), "", "emptied");
        append(&j, line.as_bytes());
        assert_eq!(look(&mut w, &j), [1000]);
        assert_eq!(read(), masked, "after it was empty");
        std::fs::remove_file(&j).unwrap();
        assert!(look(&mut w, &j).is_empty(), "gone");
        // Another file, longer than the old one, and no line starts where the old one ended.
        let first = jline(1.0, "blocked", "Bash", &format!("echo {} {}", secret(), "x".repeat(2 * line.len())));
        std::fs::write(&j, format!("{first}{line}")).unwrap();
        assert_eq!(look(&mut w, &j), [1000]);
        assert_eq!(read(), format!("{first}{line}").replace(&secret(), &"*".repeat(secret().len())), "replaced");
        assert_eq!(crate::safe_journal::count(&j).block, 2);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_read_only_journal_still_places_calls_and_is_masked_once_it_is_writable() {
        let d = dir("mask-read-only");
        let j = d.join("j.jsonl");
        let (line, masked) = secret_line(1.0);
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        append(&j, line.as_bytes());
        let before = std::fs::metadata(&j).unwrap().permissions();
        let mut read_only = before.clone();
        read_only.set_readonly(true);
        std::fs::set_permissions(&j, read_only).unwrap();
        // Root writes to a read-only file all the same: then there is no failure to look at.
        let refused = std::fs::OpenOptions::new().write(true).open(&j).is_err();
        assert_eq!(look(&mut w, &j), [1000]);
        assert!(look(&mut w, &j).is_empty(), "placed once");
        if refused {
            assert_eq!(std::fs::read_to_string(&j).unwrap(), line);
        }
        std::fs::set_permissions(&j, before).unwrap();
        assert!(look(&mut w, &j).is_empty(), "nothing new, but the old line is due");
        assert_eq!(std::fs::read_to_string(&j).unwrap(), masked);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_call_masked_in_the_file_is_still_placed_by_the_secret_its_session_shows() {
        let d = dir("mask-place");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let command = format!("echo {}", secret());
        append(&j, jline(1_797_632_625.0, "flagged", "Bash", &command).as_bytes());
        let two = || vec![cand("t1"), cand("t2")];
        assert!(w.tick(&j, 1_000, &two, &|_| None).is_empty(), "no session shows it yet");
        assert!(!std::fs::read_to_string(&j).unwrap().contains(&secret()));
        let shown = session_line("2026-12-18T22:23:45.500Z", tool_use("Bash", &command), serde_json::json!({}));
        let got = w.tick(&j, 6_000, &two, &|c| (c.terminal == "t2").then(|| shown.clone()));
        assert_eq!((got.len(), got[0].who.terminal.as_str()), (1, "t2"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_journal_that_is_a_link_or_a_folder_is_not_written() {
        let d = dir("mask-link");
        let folder = d.join("folder");
        std::fs::create_dir(&folder).unwrap();
        let mut w = Watch::at_end(&folder);
        assert!(look(&mut w, &folder).is_empty());
        assert_eq!(mask(&folder, 0, 100), Ok(0));
        let (line, _) = secret_line(1.0);
        let (target, link) = (d.join("target.jsonl"), d.join("j.jsonl"));
        std::fs::write(&target, "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // Windows allows links only to some users.
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            let _ = std::fs::remove_dir_all(d);
            return;
        }
        let mut w = Watch::at_end(&link);
        append(&link, line.as_bytes());
        assert_eq!(look(&mut w, &link), [1000], "read all the same");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), line);
        let _ = std::fs::remove_dir_all(d);
    }
}
