//! Lines to other machines: the core keeps one framed connection open to each
//! machine it added, and calls naming `machine/…` go over it. The other way,
//! a core that dialed in (a peer) may have parents of terminals here: they
//! hear from them over the same line, or later from an outbox kept here.

use crate::machines::Machine;
use crate::rpc::RpcError;
use crate::runtime::{Core, State, now_ms};
use crate::wire::{self, Conn};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Semaphore, mpsc, oneshot};

/// A viewer here that a stream there goes to: its connection and channel.
type Sink = (Arc<Conn>, u32);
/// A pending reply, its stream sink and whether resize support is required.
type Waiting = (oneshot::Sender<Value>, Option<(Sink, bool)>);

// Per added machine, each far above what real use reaches.
const MAX_MIRRORED_TERMINALS: usize = 10_000;
const MAX_MIRROR_BYTES: usize = 4 * wire::MAX_PAYLOAD;
const MAX_CALLS_PER_MACHINE: usize = 256;

mod viewers;
#[cfg(test)]
use viewers::automatic_input;
pub(crate) use viewers::refuse_ring;
use viewers::{RESIZE_LOST, negotiate_resize, reattach};
pub use viewers::{Relayed, attach, conn_gone, relay_in};

#[cfg(test)]
mod tests;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// One open line: calls go out on channel 0, replies come back by id;
/// attach streams there are relayed to viewers here.
pub struct Line {
    frames: mpsc::UnboundedSender<Vec<u8>>,
    pending: Mutex<HashMap<u64, Waiting>>,
    /// Stream channel there -> the viewer here.
    streams: Mutex<HashMap<u32, Sink>>,
    next: AtomicU64,
    /// The events subscription that keeps this machine's mirror: its call id,
    /// then its channel, and a line of events not yet whole.
    mirror: Mutex<(u64, Option<u32>, Vec<u8>)>,
    /// The mirror's size when last measured, plus the event bytes since.
    mirrored: AtomicUsize,
    /// What the core there said it can do (its `hello`).
    features: Vec<String>,
    closed: AtomicBool,
    /// Our encryption layer is on, not only ssh.
    encrypted: AtomicBool,
    /// The key exchange ssh itself used.
    ssh_kex: OnceLock<String>,
}

impl Line {
    fn new(frames: mpsc::UnboundedSender<Vec<u8>>, hello: &Value) -> Arc<Line> {
        let features = hello["features"].as_array().into_iter().flatten();
        Arc::new(Line {
            features: features.filter_map(|f| f.as_str().map(String::from)).collect(),
            frames,
            closed: AtomicBool::new(false),
            encrypted: AtomicBool::new(false),
            ssh_kex: OnceLock::new(),
            pending: Mutex::default(),
            streams: Mutex::default(),
            next: AtomicU64::new(2),
            mirror: Mutex::default(),
            mirrored: AtomicUsize::new(0),
        })
    }

    fn close(&self) {
        let mut pending = lock(&self.pending);
        self.closed.store(true, Ordering::Relaxed);
        pending.clear();
    }

    /// A reply to one of our calls: to whoever waits for it.
    fn take_reply(&self, mut reply: Value) {
        let Some((waiter, sink)) = reply["id"].as_u64().and_then(|id| lock(&self.pending).remove(&id)) else { return };
        if let (Some((sink, require_resize)), Some(there)) = (sink, reply["result"]["channel"].as_u64()) {
            if require_resize && reply["result"]["resize_notifications"] != true {
                let _ = self.frames.send(wire::encode(there as u32, wire::CLOSE, b""));
                reply = crate::rpc::response(
                    reply["id"].clone(),
                    Err(RpcError::new("unavailable", RESIZE_LOST, "attach again")),
                );
            } else {
                lock(&self.streams).insert(there as u32, sink);
            }
        }
        let _ = waiter.send(reply);
    }

    fn message(&self, message: &Value) {
        let _ = self.frames.send(wire::encode(0, wire::DATA, message.to_string().as_bytes()));
    }

    /// A call bounded by its deadline and the line's health.
    pub async fn call(
        &self,
        machine: &str,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> Result<Value, RpcError> {
        self.call_into(machine, method, params, None, deadline).await
    }

    /// A call whose reply may open a stream (`channel`): it goes to `sink`
    /// from its first byte.
    async fn call_into(
        &self,
        machine: &str,
        method: &str,
        params: Value,
        sink: Option<(Sink, bool)>,
        deadline: Duration,
    ) -> Result<Value, RpcError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // Given up on with its caller: what only types or waits there.
        let ends_with_caller = method == "terminal.send" || waits(method, &params);
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        // Too big for one frame would end the whole line: refuse just this call.
        if req.len() > wire::MAX_PAYLOAD {
            return Err(RpcError::invalid_params(format!(
                "too big to send to {machine} ({} MB at most)",
                wire::MAX_PAYLOAD >> 20
            )));
        }
        let lost = || {
            RpcError::new(
                "unavailable",
                format!("lost the line to {machine} during the call"),
                "it may have happened there; check, then retry",
            )
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = lock(&self.pending);
            if self.closed.load(Ordering::Relaxed) {
                return Err(lost());
            }
            pending.insert(id, (tx, sink));
        }
        let _asked = Asked { line: self, id };
        self.frames.send(wire::encode(0, wire::DATA, req.as_bytes())).map_err(|_| lost())?;
        let reply = tokio::select! {
            reply = tokio::time::timeout(deadline, rx) => reply.map_err(|_| {
                RpcError::new(
                    "unavailable",
                    format!("{machine} didn't answer within {} s", deadline.as_secs()),
                    if method == "terminal.send" {
                        "it may still have been typed; check with h0x-core read before retrying"
                    } else {
                        "it may be busy or stuck; h0x-core machine ls shows its line"
                    },
                )
            })?,
            err = crate::server::send_cancelled(), if ends_with_caller => return Err(err),
        };
        let reply = reply.map_err(|_| lost())?;
        match reply.get("error") {
            Some(e) => Err(RpcError::from_json(e)),
            None => Ok(reply["result"].clone()),
        }
    }
}

/// A call on its way: given up on (its deadline passed, or its caller went
/// away) before the reply came, the other side hears so and can stop it. A
/// call no longer pending was answered, or its line is gone.
struct Asked<'a> {
    line: &'a Line,
    id: u64,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        if lock(&self.line.pending).remove(&self.id).is_some() {
            self.line.message(&json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": self.id}}));
        }
    }
}

pub enum LineState {
    Connecting,
    Connected(Arc<Line>),
    NeedsLogin {
        since_ms: u64,
    },
    /// Its h0x-core speaks another protocol generation.
    NeedsUpdate {
        since_ms: u64,
    },
    Unreachable {
        since_ms: u64,
        why: String,
    },
}

/// A machine as `machine ls` and `ls` show it: its profile and its line now.
#[derive(Serialize, JsonSchema, Clone)]
pub struct MachineView {
    #[serde(flatten)]
    pub machine: Machine,
    /// connecting, connected, needs_login or unreachable.
    pub state: String,
    /// Since when it is not connected (ms since the epoch).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// While connected: `quantum-safe` (our encryption layer is on) or `ssh` (only ssh: an older core there).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption: Option<String>,
    /// While connected: the key exchange ssh itself used, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_kex: Option<String>,
}

pub fn view(st: &State, m: &Machine) -> MachineView {
    let encryption = match st.lines.get(&m.id) {
        Some(LineState::Connected(line)) if line.encrypted.load(Ordering::Relaxed) => Some("quantum-safe".into()),
        Some(LineState::Connected(_)) => Some("ssh".into()),
        _ => None,
    };
    let (state, since_ms, why) = match st.lines.get(&m.id) {
        None | Some(LineState::Connecting) => ("connecting", None, None),
        Some(LineState::Connected(_)) => ("connected", None, None),
        Some(LineState::NeedsLogin { since_ms }) => ("needs_login", Some(*since_ms), None),
        Some(LineState::NeedsUpdate { since_ms }) => ("needs_update", Some(*since_ms), None),
        Some(LineState::Unreachable { since_ms, why }) => ("unreachable", Some(*since_ms), Some(why.clone())),
    };
    let ssh_kex = match st.lines.get(&m.id) {
        Some(LineState::Connected(line)) => line.ssh_kex.get().cloned(),
        _ => None,
    };
    MachineView { machine: m.clone(), state: state.into(), since_ms, why, encryption, ssh_kex }
}

fn reconnect_max() -> Duration {
    Duration::from_millis(std::env::var("H0X_CORE_RECONNECT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(30_000))
}

/// Keeps the line to every added machine up.
pub fn start_all(core: &Arc<Core>) {
    let ids: Vec<String> = core.lock().machines.iter().map(|m| m.id.clone()).collect();
    for id in ids {
        keep_up(core, id);
    }
}

/// Dials the machine, holds the line, and dials again after a drop (backing
/// off to 30 s, or more slowly when a login is needed) until it is removed.
pub fn keep_up(core: &Arc<Core>, id: String) {
    let mut st = core.lock();
    st.lines.insert(id.clone(), LineState::Connecting);
    let task = tokio::spawn(supervise(core.clone(), id.clone()));
    if let Some(old) = st.line_tasks.insert(id, task.abort_handle()) {
        old.abort();
    }
}

pub fn forget(core: &Core, st: &mut State, gone: &Machine) {
    let id = gone.id.as_str();
    // Its say over terminals here, and what waits to go to it or be typed from it, end with it.
    let mut revoked = false;
    for t in st.reg.terminals.values_mut() {
        revoked |= t.afar.remove(id);
    }
    if revoked {
        core.save(st);
    }
    st.machine_outbox.remove(id);
    st.reg.afar_notes.retain(|_, notes| {
        notes.retain(|note| crate::notes::after_machine(note, &gone.name).is_none());
        !notes.is_empty()
    });
    st.reg.afar_dropped.retain(|id, _| st.reg.afar_notes.contains_key(id));
    for (address, record) in st.mirrors.remove(id).unwrap_or_default() {
        core.deliver(st, "removed", &address, json!({}), &record, Some(&record));
    }
    if let Some(LineState::Connected(line)) = st.lines.remove(id) {
        line.close();
    }
    if let Some(task) = st.line_tasks.remove(id) {
        task.abort();
    }
    // Viewers waiting for it won't get it back.
    let waiting: Vec<(usize, u32)> = st.relayed.iter().filter(|(_, r)| r.machine == id).map(|(k, _)| *k).collect();
    for key in waiting {
        if let Some(r) = st.relayed.remove(&key) {
            r.conn.with(|out| out.finish(key.1, b""));
        }
    }
}

/// How long to wait before dialing again after the `attempt`th (from 0) failed login:
/// 2 minutes, then 5, then 10 for good.
fn login_backoff(attempt: u32) -> Duration {
    Duration::from_secs(match attempt {
        0 => 120,
        1 => 300,
        _ => 600,
    })
}

async fn supervise(core: Arc<Core>, id: String) {
    let mut backoff = Duration::from_millis(250);
    let mut login_failures = 0u32;
    loop {
        let Some(m) = core.lock().machines.iter().find(|m| m.id == id).cloned() else { return };
        let down = |st: &mut State, why: String| {
            let since_ms = match st.lines.get(&id) {
                Some(
                    LineState::Unreachable { since_ms, .. }
                    | LineState::NeedsLogin { since_ms }
                    | LineState::NeedsUpdate { since_ms },
                ) => *since_ms,
                _ => now_ms(),
            };
            let state = match why.as_str() {
                "needs_login" => LineState::NeedsLogin { since_ms },
                "needs_update" => LineState::NeedsUpdate { since_ms },
                _ => LineState::Unreachable { since_ms, why },
            };
            st.lines.insert(id.clone(), state);
            forget_working(&core, st, &id);
            core.changed.notify_waiters();
        };
        let hello = json!({"framed": true, "core": core.info, "calls_you": m.name, "features": crate::api::FEATURES});
        let pinned = m.line_key.as_deref().map(|key| crate::machines::Pinned { name: &m.name, key });
        match crate::machines::dial(&core.paths, m.reach(), m.session.as_deref(), hello, pinned).await {
            Ok(d) if d.hello["core"]["id"] != m.id.as_str() => {
                let id: String = crate::status::one_line(&d.hello["core"]["id"].to_string()).chars().take(80).collect();
                down(&mut core.lock(), format!("a different core answers there ({id})"));
            }
            Ok(d) => {
                backoff = Duration::from_millis(250);
                login_failures = 0;
                // It may have been updated since it was added, or before we learnt keys.
                let version = d.hello["version"].as_str().filter(|v| *v != m.version);
                let key = d.key.as_ref().filter(|_| m.line_key.is_none());
                if version.is_some() || key.is_some() {
                    let mut st = core.lock();
                    // A dial whose task was replaced (removed, added anew) teaches no key.
                    let current = st.line_tasks.get(&id).map(|task| task.id()) == tokio::task::try_id();
                    let mut machines = st.machines.clone();
                    if let Some(saved) = machines.iter_mut().find(|x| x.id == id) {
                        if let Some(v) = version {
                            saved.version = v.into();
                        }
                        if current && let Some(key) = key {
                            saved.line_key = Some(key.clone());
                        }
                    }
                    // Kept only once saved, so that after a failed save the next dial learns it again.
                    if crate::machines::save(&core.paths.state, &machines).is_ok() {
                        st.machines = machines;
                    }
                }
                hold(&core, &m, d).await;
                // Dial again at once: most drops are a restart there. Calls meanwhile
                // wait for that dial instead of failing; only a failed one is "down".
                core.lock().lines.insert(id.clone(), LineState::Connecting);
                core.changed.notify_waiters();
                continue;
            }
            Err(e) if e.kind == "needs_login" => {
                down(&mut core.lock(), "needs_login".into());
                // Slow enough that a failing key doesn't get the person banned (fail2ban, CrowdSec),
                // but an ssh-agent unlocked later still reconnects on its own.
                let wait = login_backoff(login_failures);
                login_failures = login_failures.saturating_add(1);
                tokio::time::sleep(wait).await;
                continue;
            }
            Err(e) if e.kind == "incompatible" => down(&mut core.lock(), "needs_update".into()),
            // Only this text is shown for the computer, so the way back goes with it.
            Err(e) if matches!(e.kind.as_str(), "other_key" | "encryption_missing" | "secure_failed") => {
                down(&mut core.lock(), format!("{}; {}", e.message, e.hint))
            }
            Err(e) => down(&mut core.lock(), e.message),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(reconnect_max());
    }
}

/// Nobody can tell whether agents on a machine that is out of reach still work: they have no
/// status until it is back and lists its terminals.
fn forget_working(core: &Core, st: &mut State, id: &str) {
    let mirror = st.mirrors.get_mut(id).into_iter().flatten();
    let changed: Vec<(String, Value, Value)> = mirror
        .filter(|(_, r)| r["state"] == "live" && r["status"]["state"] == "working")
        .map(|(address, record)| {
            let was = record.clone();
            (record["status"], record["records"]) = (Value::Null, json!({}));
            (address.clone(), record.clone(), was)
        })
        .collect();
    for (address, record, was) in changed {
        let data = json!({"status": null, "records": {}, "reported": record["reported"]});
        core.deliver(st, "status", &address, data, &record, Some(&was));
    }
}

/// Serves one open line until it closes.
async fn hold(core: &Arc<Core>, m: &Machine, mut d: crate::machines::Dialed) {
    let (frames, mut out) = mpsc::unbounded_channel::<Vec<u8>>();
    let line = Line::new(frames, &d.hello);
    line.encrypted.store(d.key.is_some(), Ordering::Relaxed);
    if let Some(kex) = d.ssh_kex.take() {
        let _ = line.ssh_kex.set(kex);
    }
    {
        let mut st = core.lock();
        st.lines.insert(m.id.clone(), LineState::Connected(line.clone()));
        for message in st.machine_outbox.remove(&m.id).unwrap_or_default() {
            line.message(&message);
        }
    }
    core.changed.notify_waiters();
    tokio::spawn(reattach(core.clone(), m.clone(), line.clone()));
    // Everything that happens there, to keep its mirror here and tell subscribers.
    let id = line.next.fetch_add(1, Ordering::Relaxed);
    lock(&line.mirror).0 = id;
    line.message(&json!({"jsonrpc": "2.0", "id": id, "method": "events.subscribe", "params": {}}));
    let mut stdin = d.stdin;
    let mut writer = tokio::spawn(async move {
        while let Some(frame) = out.recv().await {
            if stdin.write_all(&frame).await.is_err() {
                return;
            }
        }
    });
    // It sends heartbeats: a machine silent this long is stuck, not quiet.
    let silence = crate::config::load(&core.paths.config).unwrap_or_default().machine_timeout()
        + crate::server::heartbeat_every();
    // Silence is no bytes at all: a big frame on a slow link keeps flowing.
    let heard = wire::Heard::default();
    let mut stdout = heard.watch(&mut d.stdout);
    // Dropped with this task (the machine removed), it cancels its sends and waits.
    let mut sends = crate::server::Sends::default();
    let calls = Arc::new(Semaphore::new(MAX_CALLS_PER_MACHINE));
    let mut refused = false;
    loop {
        let (channel, kind, payload) = tokio::select! {
            frame = wire::read_frame(&mut stdout) => match frame {
                Ok(Some(frame)) => frame,
                _ => break,
            },
            // Nothing can be sent any more: the line is lost though it may still be heard.
            _ = &mut writer => break,
            () = heard.silent_for(silence) => {
                let _ = writeln!(io::stderr(), "core: {} sent nothing for {} s: line given up", m.name, silence.as_secs());
                break;
            }
        };
        match (channel, kind) {
            (0, wire::DATA) => {
                let Ok(message) = serde_json::from_slice::<Value>(&payload) else { continue };
                let mirror_call = lock(&line.mirror).0;
                match message["method"].as_str() {
                    None if message["id"] == mirror_call => {
                        lock(&line.mirror).1 = message["result"]["channel"].as_u64().map(|c| c as u32);
                        mirror_replace(core, m, message["result"]["terminals"].as_array().cloned().unwrap_or_default());
                        if message["result"]["channel"].is_u64() {
                            // Docs are not in terminal snapshots: readers must refetch after a gap.
                            core.documents_missed(&mut core.lock());
                        }
                    }
                    None => line.take_reply(message),
                    Some("$/cancelRequest") => sends.cancel(Some(&message["params"]["id"].to_string())),
                    // Never waits: done here, so a burst of notes is no burst of calls.
                    Some("notes") => from_machine(core.clone(), m.clone(), line.clone(), message).await,
                    Some(_) => {
                        let Ok(permit) = calls.clone().try_acquire_owned() else {
                            if !std::mem::replace(&mut refused, true) {
                                let _ = writeln!(
                                    io::stderr(),
                                    "core: {} has too many calls open: more are refused",
                                    m.name
                                );
                            }
                            if let Some(id) = message.get("id") {
                                let busy =
                                    RpcError::new("unavailable", "too many calls open at once", "try again later");
                                line.message(&crate::rpc::response(id.clone(), Err(busy)));
                            }
                            continue;
                        };
                        let cancelled = sends.track(&message);
                        let call = from_machine(core.clone(), m.clone(), line.clone(), message);
                        drop(tokio::spawn(crate::server::SEND_CANCELLED.scope(cancelled, async move {
                            call.await;
                            drop(permit);
                        })));
                    }
                }
            }
            (0, _) => {}
            (there, wire::DATA) if lock(&line.mirror).1 == Some(there) => {
                if !mirror_events(core, m, &line, &payload) {
                    break;
                }
                let _ = line.frames.send(wire::encode(there, wire::CREDIT, &(payload.len() as u32).to_le_bytes()));
            }
            (there, wire::DATA) => {
                if let Some((conn, here)) = lock(&line.streams).get(&there) {
                    conn.with(|out| {
                        out.data(*here, &payload);
                    });
                }
            }
            (there, wire::RESIZE) if payload.len() == 4 => {
                if let Some((conn, here)) = lock(&line.streams).get(&there) {
                    conn.with(|out| out.ordered_resize(*here, &payload));
                }
            }
            (there, wire::CLOSE) => {
                if let Some((conn, here)) = lock(&line.streams).remove(&there) {
                    core.lock().relayed.remove(&(conn_key(&conn), here));
                    conn.with(|out| out.finish(here, &payload));
                }
            }
            _ => {}
        }
    }
    writer.abort();
    // No longer the line to use, before anyone waiting hears it is lost (a
    // retry must not pick this dead line up again).
    {
        let mut st = core.lock();
        if matches!(st.lines.get(&m.id), Some(LineState::Connected(l)) if Arc::ptr_eq(l, &line)) {
            st.lines.insert(m.id.clone(), LineState::Connecting);
        }
    }
    // Calls still waiting on it fail now ("lost the line"), not at their deadline.
    line.close();
    // Viewers here hear that the line is gone and stay open; the programs keep
    // running there, and the viewers get them back with the line.
    let notice = lost_notice(&m.name);
    for (_, (conn, here)) in lock(&line.streams).drain() {
        conn.with(|out| {
            out.data(here, notice.as_bytes());
        });
    }
    // Killed, not waited for: a Mac core once never heard the old ssh had
    // died and stayed "connecting" for good. It is reaped in the background.
    let _ = d.child.start_kill();
}

/// CAN first: the line may have dropped mid-sequence, which would swallow this.
fn lost_notice(machine: &str) -> String {
    format!("\x18\r\n[line to {machine} lost; reconnecting...]\r\n")
}

/// A machine's terminals now (after a connect, or after it says we missed
/// some): subscribers here hear what appeared, changed or went.
fn mirror_replace(core: &Core, m: &Machine, terminals: Vec<Value>) {
    let mut st = core.lock();
    let Some(name) = st.machines.iter().find(|current| current.id == m.id).map(|m| m.name.clone()) else { return };
    if terminals.len() > MAX_MIRRORED_TERMINALS {
        let _ = writeln!(io::stderr(), "core: {name} lists too many terminals: only {MAX_MIRRORED_TERMINALS} shown");
    }
    let fresh: std::collections::BTreeMap<String, Value> = terminals
        .into_iter()
        .filter(|t| theirs(&t["address"]))
        .take(MAX_MIRRORED_TERMINALS)
        .map(|t| localize_in(core, &st, &name, &[], t))
        .map(|t| (t["address"].as_str().unwrap_or_default().to_string(), t))
        .collect();
    let old = st.mirrors.remove(&m.id).unwrap_or_default();
    for (address, record) in old.iter().filter(|(a, _)| !fresh.contains_key(*a)) {
        core.deliver(&mut st, "removed", address, json!({}), record, Some(record));
    }
    for (address, record) in fresh.iter().filter(|(a, r)| old.get(*a) != Some(*r)) {
        core.deliver(&mut st, "created", address, record.clone(), record, None);
    }
    st.mirrors.insert(m.id.clone(), fresh);
}

pub fn rename_mirror(core: &Core, st: &mut State, id: &str, old: &str, new: &str) {
    // Queued notes carry its name, which is how removing it finds them.
    for note in st.reg.afar_notes.values_mut().flatten() {
        if let Some(rest) = crate::notes::after_machine(note, old) {
            *note = format!("<h0x from=\"{new}{rest}");
        }
    }
    let Some(records) = st.mirrors.remove(id) else { return };
    let mut renamed = std::collections::BTreeMap::new();
    for record in records.values() {
        let mut record = record.clone();
        map_addresses(&mut record, &|_, s| match s.split_once('/') {
            Some((prefix, rest)) if prefix == old => format!("{new}/{rest}"),
            _ => s.to_owned(),
        });
        let address = record["address"].as_str().unwrap_or_default().to_owned();
        renamed.insert(address, record);
    }
    st.mirrors.insert(id.to_owned(), renamed.clone());
    for (address, record) in records {
        core.deliver(st, "removed", &address, json!({}), &record, Some(&record));
    }
    for (address, record) in renamed {
        core.deliver(st, "created", &address, record.clone(), &record, None);
    }
}

/// A mirrored terminal must be the sender's own, which it names bare: any
/// prefix would pass its records and events off as another core's.
fn theirs(address: &Value) -> bool {
    address.as_str().is_some_and(|a| !a.is_empty() && !a.contains('/'))
}

/// Event lines from a machine: applied to its mirror, passed on as seen from here.
/// False: the machine sent more than is kept for one, and the line must close.
fn mirror_events(core: &Core, m: &Machine, line: &Line, payload: &[u8]) -> bool {
    let (lines, bytes): (Vec<Vec<u8>>, usize) = {
        let mut mirror = lock(&line.mirror);
        mirror.2.extend_from_slice(payload);
        let whole = mirror.2.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
        let done: Vec<u8> = mirror.2.drain(..whole).collect();
        if mirror.2.len() > wire::MAX_PAYLOAD {
            let _ = writeln!(io::stderr(), "core: {} sent an event too long to keep: line closed", m.name);
            return false;
        }
        (done.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(<[u8]>::to_vec).collect(), done.len())
    };
    for l in lines {
        let Ok(msg) = serde_json::from_slice::<Value>(&l) else { continue };
        match msg["method"].as_str() {
            Some("event") => mirror_event(core, m, msg["params"].clone()),
            Some("missed") => {
                mirror_replace(core, m, msg["params"]["terminals"].as_array().cloned().unwrap_or_default());
                core.documents_missed(&mut core.lock());
            }
            _ => {}
        }
    }
    // Measured only now and then: serializing the mirror costs.
    if line.mirrored.fetch_add(bytes, Ordering::Relaxed) + bytes > MAX_MIRROR_BYTES {
        let kept = core.lock().mirrors.get(&m.id).map_or(0, |r| r.values().map(|v| v.to_string().len()).sum());
        line.mirrored.store(kept, Ordering::Relaxed);
        if kept > MAX_MIRROR_BYTES {
            let _ = writeln!(io::stderr(), "core: {}'s terminal records are too big to keep: line closed", m.name);
            return false;
        }
    }
    true
}

fn mirror_event(core: &Core, m: &Machine, p: Value) {
    let mut st = core.lock();
    let Some(name) = st.machines.iter().find(|current| current.id == m.id).map(|m| m.name.clone()) else { return };
    let own = theirs(&p["terminal"]); // as sent, before it takes the sender's name
    let p = localize_in(core, &st, &name, &[], p);
    let (kind, address, data) =
        (p["type"].as_str().unwrap_or_default(), p["terminal"].as_str().unwrap_or_default(), p["data"].clone());
    if kind == "doc" {
        // Only this machine, not docs it in turn watches on a third core.
        if p.get("machine").is_none() {
            core.doc_event(&mut st, data, Some(&name));
        }
        return;
    }
    if !own || (matches!(kind, "created" | "restarted") && !data.is_object()) {
        return;
    }
    let mirror = st.mirrors.entry(m.id.clone()).or_default();
    let (record, was) = match kind {
        "created" | "restarted" => {
            let full = mirror.len() >= MAX_MIRRORED_TERMINALS;
            if full && !mirror.contains_key(address) {
                return;
            }
            mirror.insert(address.into(), data.clone());
            if !full && mirror.len() == MAX_MIRRORED_TERMINALS {
                let _ = writeln!(io::stderr(), "core: {name} has many terminals: further new ones are not shown");
            }
            (data.clone(), None)
        }
        "removed" => match mirror.remove(address) {
            Some(record) => (record.clone(), Some(record)),
            None => return,
        },
        _ => {
            let Some(record) = mirror.get_mut(address) else { return };
            let was = record.clone();
            apply(record, kind, &data);
            (record.clone(), Some(was))
        }
    };
    core.deliver(&mut st, kind, address, data, &record, was.as_ref());
}

/// An event's change, applied to a terminal record (see schema/README.md).
fn apply(record: &mut Value, kind: &str, data: &Value) {
    let set = |record: &mut Value, keys: &[&str]| keys.iter().for_each(|k| record[*k] = data[*k].clone());
    match kind {
        "finished" | "lost" => {
            record["state"] = if kind == "lost" { "live" } else { "finished" }.into();
            if kind == "lost" {
                record["pid"] = Value::Null;
            }
            set(record, &["reason", "exit_code", "signal", "finished_ms"]);
            record.as_object_mut().map(|r| (r.remove("foreground"), r.remove("asleep")));
        }
        "asleep" => {
            set(record, &["asleep"]);
            if data["asleep"] == true {
                record["pid"] = Value::Null;
                record["reason"] = "asleep".into();
                record.as_object_mut().map(|r| r.remove("foreground"));
            }
        }
        "status" => {
            set(record, &["status", "records", "reported"]);
            // An older core sends no time: the one kept here stays.
            if let Some(ms) = data.get("status_ms") {
                record["status_ms"] = ms.clone();
            }
        }
        "turn" => set(record, &["turn"]),
        "title" => set(record, &["title"]),
        "labels" => set(record, &["labels"]),
        "report" => set(record, &["last_report"]),
        "keep" => set(record, &["keep"]),
        "size" => set(record, &["cols", "rows"]),
        "foreground" => record["foreground"] = data.clone(),
        _ => {}
    }
}

/// What a machine may ask of terminals here that are parents of its own.
const CALLS_BACK: &[&str] = &["terminal.send", "terminal.get", "terminal.read", "terminal.wait"];

/// A machine's call as it reaches a terminal here: always tagged with who sent
/// it (`rohan/t7`, `rohan/?`), and never typed past an approval dialog.
fn from_afar(machine: &str, params: &mut Value) {
    let caller = format!("{machine}/{}", params["caller"].as_str().unwrap_or("?"));
    params["caller"] = caller.into();
    if let Some(p) = params.as_object_mut() {
        p.remove("force");
        // Would wait on every child of the terminal here, not only the caller's own.
        p.remove("children");
    }
}

/// What `m` is called by now: its line stays open through a rename.
fn name_now(st: &State, m: &Machine) -> String {
    st.machines.iter().find(|now| now.id == m.id).unwrap_or(m).name.clone()
}

/// A call or a note from a machine we dialed. It reaches only terminals here
/// that started work there: adding a machine gives it no say over the rest.
async fn from_machine(core: Arc<Core>, m: Machine, line: Arc<Line>, message: Value) {
    let method = message["method"].as_str().unwrap_or_default();
    let mut params = message["params"].clone();
    let key = if method == "notes" { "parent" } else { "terminal" };
    let parent = params[key].as_str().and_then(|t| {
        let st = core.lock();
        let id = st.reg.resolve(crate::addr::local(t, &core.info.id, &core.info.name).ok()?).ok()?;
        st.reg.terminals.get(&id).filter(|t| t.afar.contains(&m.id)).map(|_| id)
    });
    if method == "notes" {
        if let (Some(id), Some(text)) = (parent, params["text"].as_str())
            && core.notes_on()
        {
            let mut st = core.lock();
            // Looked at again under this lock: the machine may just have been removed.
            if st.reg.terminals.get(&id).is_some_and(|t| t.afar.contains(&m.id)) {
                let notes = crate::notes::afar_notes(&name_now(&st, &m), text);
                let dropped = crate::notes::queue_afar(st.reg.afar_notes.entry(id).or_default(), notes);
                if dropped > 0 {
                    *st.reg.afar_dropped.entry(id).or_default() += dropped;
                }
                core.save(&st);
                let _ = core.jobs.send(crate::notes::Job::Notes(id));
            }
        }
        return;
    }
    let result = match parent.filter(|_| CALLS_BACK.contains(&method)) {
        None => Err(RpcError::new(
            "denied",
            format!("{} may only reach the terminals here that started its own", m.name),
            "",
        )),
        Some(id) => {
            params["terminal"] = crate::terminals::address(id).into();
            from_afar(&name_now(&core.lock(), &m), &mut params);
            let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
            match method {
                "terminal.send" => crate::api::send_back(&call, params).await,
                _ => crate::api::dispatch(&call, method, params).await,
            }
        }
    };
    if let Some(id) = message.get("id") {
        line.message(&crate::rpc::response(id.clone(), result));
    }
}

/// A core that dialed in, as this core remembers it (kept across restarts).
#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
pub struct Peer {
    /// What it calls itself: its terminals are `name/t3` here.
    pub name: String,
    /// What it calls this core: terminals here are `calls_me/t7` there.
    pub calls_me: String,
    /// What it must hear and couldn't yet (notes for its terminals), oldest first.
    #[serde(default)]
    pub outbox: Vec<Value>,
}

fn save_peers(core: &Core, st: &State) -> io::Result<()> {
    let bytes = serde_json::to_vec(&st.peers).expect("peers serialize");
    let saved = crate::paths::write_atomic(&core.paths.state.join("peers.json"), &bytes);
    st.peers_unsaved.store(saved.is_err(), Ordering::Relaxed);
    if let Err(e) = &saved {
        let _ = writeln!(io::stderr(), "core: cannot save peers: {e}");
    }
    saved
}

/// Why `peers.json` still can't be saved: a failed save is tried again here.
pub fn peers_save_error(core: &Core, st: &State) -> Option<String> {
    if !st.peers_unsaved.load(Ordering::Relaxed) {
        return None;
    }
    let e = save_peers(core, st).err()?;
    Some(format!("Notes for other computers can't be saved: {}", crate::paths::advice(&e)))
}

/// A core dialed in on `conn`: calls to it go out on the same connection,
/// and whatever waited in its outbox goes now.
pub fn peer_joined(core: &Arc<Core>, conn: &Arc<Conn>, hello: &Value) {
    let (Some(id), Some(name)) = (hello["core"]["id"].as_str(), hello["core"]["name"].as_str()) else { return };
    let (frames, mut out) = mpsc::unbounded_channel::<Vec<u8>>();
    let line = Line::new(frames, hello);
    let _ = conn.peer.set(id.into());
    let c = conn.clone();
    tokio::spawn(async move {
        while let Some(frame) = out.recv().await {
            c.with(|o| o.control(frame));
        }
    });
    let mut st = core.lock();
    // Its name must mean it alone here; else it goes by its id.
    let name = crate::addr::clean_name(name);
    let taken = name == core.info.name
        || st.machines.iter().any(|m| m.name == name)
        || st.peers.iter().any(|(other, p)| other != id && p.name == name);
    let peer = st.peers.entry(id.into()).or_default();
    peer.name = if taken { id.into() } else { name };
    peer.calls_me = hello["calls_you"].as_str().unwrap_or(&core.info.name).into();
    for message in std::mem::take(&mut peer.outbox) {
        line.message(&message);
    }
    if let Some((_, old)) = st.peer_lines.insert(id.into(), (conn_key(conn), line)) {
        old.close();
    }
    let _ = save_peers(core, &st); // `save_error` tells
}

/// A call from a peer: its callers (`<its id>/t3`) as this core calls them.
pub fn from_peer(core: &Core, conn: Option<&Arc<Conn>>, mut params: Value) -> Value {
    let Some(id) = conn.and_then(|c| c.peer.get()) else { return params };
    let st = core.lock();
    if let Some((_, line)) = st.peer_lines.get(id) {
        negotiate_resize(line, &mut params);
    }
    if let (Some(rest), Some(peer)) =
        (params["caller"].as_str().and_then(|c| c.strip_prefix(&format!("{id}/"))), st.peers.get(id))
    {
        params["caller"] = format!("{}/{rest}", peer.name).into();
    }
    params
}

/// Whether `conn` is a core that dialed in.
pub fn is_peer(conn: &Conn) -> bool {
    conn.peer.get().is_some()
}

pub fn peer_left(core: &Core, conn: &Arc<Conn>) {
    let key = conn_key(conn);
    core.lock().peer_lines.retain(|_, (k, line)| {
        if *k == key {
            line.close();
        }
        *k != key
    });
}

/// A reply from a peer to one of our calls. False: not a peer's connection.
pub fn reply_in(core: &Core, conn: &Arc<Conn>, reply: Value) -> bool {
    let key = conn_key(conn);
    let line = core.lock().peer_lines.values().find(|(k, _)| *k == key).map(|(_, l)| l.clone());
    line.map(|l| l.take_reply(reply)).is_some()
}

/// Adds to a peer's outbox: over the limits of waiting notes the oldest go, and one
/// more message for their parent says how many (`dropped`).
fn keep_for_peer(outbox: &mut Vec<Value>, message: Value) {
    let text = |m: &Value| m["params"]["text"].as_str().unwrap_or_default().to_owned();
    let (mut told, mut waiting): (Vec<Value>, Vec<Value>) =
        std::mem::take(outbox).into_iter().partition(|m| m["params"]["dropped"].is_u64());
    waiting.push(message);
    for gone in crate::notes::drop_oldest(&mut waiting, |m| text(m).len()) {
        let parent = &gone["params"]["parent"];
        let before = told.iter().position(|m| m["params"]["parent"] == *parent).map(|at| told.remove(at));
        let count = before.map_or(0, |m| m["params"]["dropped"].as_u64().unwrap_or_default())
            + crate::notes::afar_notes("", &text(&gone)).len() as u64;
        let said = format!("{count} older waiting notes were dropped: there were too many");
        let params = json!({"parent": parent, "text": said, "dropped": count});
        told.push(json!({"jsonrpc": "2.0", "method": "notes", "params": params}));
    }
    // Last, so the limits there do not take them first.
    *outbox = waiting;
    outbox.append(&mut told);
}

/// Notes for a parent on a peer: over its line now, else kept until it is back.
pub fn tell_peer(core: &Core, st: &mut State, parent: &str, notes: &[String]) {
    let Some((prefix, local)) = parent.split_once('/') else { return };
    let Some(id) = st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix).map(|(id, _)| id.clone()) else {
        return;
    };
    let message = json!({"jsonrpc": "2.0", "method": "notes", "params": {"parent": local, "text": notes.join("\n")}});
    match st.peer_lines.get(&id) {
        Some((_, line)) => line.message(&message),
        None => {
            keep_for_peer(&mut st.peers.get_mut(&id).expect("found").outbox, message);
            let _ = save_peers(core, st); // `save_error` tells
        }
    }
}

/// A parent here finished: machines it started work on end its children that
/// asked to die with it (once the line is back, if it is down).
pub fn orphaned_afar(core: &Core, st: &mut State, parent: u32) {
    let afar = st.reg.terminals.get(&parent).map(|t| t.afar.clone()).unwrap_or_default();
    let message = json!({"jsonrpc": "2.0", "method": "$/orphaned", "params": {"parent": format!("{}/{}", core.info.id, crate::terminals::address(parent))}});
    for id in afar {
        match st.lines.get(&id) {
            Some(LineState::Connected(line)) => line.message(&message),
            _ => st.machine_outbox.entry(id).or_default().push(message.clone()),
        }
    }
}

/// From a peer: its terminal `parent` finished. Children here that asked to
/// die with it end.
pub async fn orphaned(core: &Arc<Core>, conn: Option<&Arc<Conn>>, params: &Value) -> Result<Value, RpcError> {
    let from_peer = conn.is_some_and(|c| core.lock().peer_lines.values().any(|(k, _)| *k == conn_key(c)));
    let Some(address) = params["parent"].as_str().filter(|_| from_peer).and_then(|p| peer_address(core, p)) else {
        return Err(RpcError::new("denied", "only a core that dialed in says its terminals finished", ""));
    };
    let kids: Vec<u32> = {
        let mut st = core.lock();
        let kids: Vec<u32> = st
            .reg
            .terminals
            .values()
            .filter(|t| t.is_live() && t.die_with_parent && t.parent.as_deref() == Some(address.as_str()))
            .map(|t| t.id())
            .collect();
        st.killing.extend(&kids);
        kids
    };
    core.kill(&kids).await;
    Ok(json!({}))
}

/// An address on a core that dialed in, as parents from there are kept here
/// (`<its name>/t3`); `None` for anything else.
pub fn peer_address(core: &Core, address: &str) -> Option<String> {
    let (prefix, rest) = address.split_once('/')?;
    let st = core.lock();
    if prefix == core.info.id
        || prefix == core.info.name
        || st.machines.iter().any(|m| m.name == prefix || m.id == prefix)
    {
        return None;
    }
    st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix).map(|(_, p)| format!("{}/{rest}", p.name))
}

/// How terminals here are called on the peer `parent` lives on (`rohan`).
pub fn called_there(st: &State, parent: &str) -> Option<String> {
    let prefix = parent.split_once('/')?.0;
    st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix).map(|(_, p)| p.calls_me.clone())
}

pub fn conn_key(conn: &Arc<Conn>) -> usize {
    Arc::as_ptr(conn) as usize
}

/// Methods whose `terminal` names the terminal they act on.
const ON_A_TERMINAL: &[&str] = &[
    "terminal.attach",
    "terminal.get",
    "terminal.kill",
    "terminal.rm",
    "terminal.label",
    "terminal.keep",
    "terminal.read",
    "terminal.send",
    "terminal.keys",
    "terminal.interrupt",
    "terminal.restart_agent",
    "terminal.wake",
    "terminal.wait",
    "terminal.put",
];

/// Where a call goes when it isn't here.
pub enum To {
    /// A machine this core added.
    Machine(Machine),
    /// A core that dialed in: only to the parents of its terminals here.
    Peer { id: String, name: String },
}

/// What an address prefix names: this core (`None`), a machine, or a peer.
fn named(core: &Core, st: &State, prefix: &str) -> Result<Option<To>, RpcError> {
    if prefix == core.info.id || prefix == core.info.name {
        return Ok(None);
    }
    if let Some(m) = st.machines.iter().find(|m| m.name == prefix || m.id == prefix) {
        return Ok(Some(To::Machine(m.clone())));
    }
    match st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix) {
        Some((id, p)) => Ok(Some(To::Peer { id: id.clone(), name: p.name.clone() })),
        None => Err(crate::machines::unknown(&st.machines, prefix)),
    }
}

/// Where a call goes: here (`None`), or elsewhere with the params to send,
/// addresses as they are seen there.
pub fn route(core: &Core, method: &str, params: &Value) -> Result<Option<(To, Value)>, RpcError> {
    let st = core.lock();
    let mut params = params.clone();
    let to = if matches!(
        method,
        "terminal.run"
            | "machine.exec"
            | "file.read"
            | "file.write"
            | "file.edit"
            | "doc.get"
            | "doc.set"
            | "session.list"
            | "session.resume_argv"
            | "session.trash"
            | "worktree.list"
            | "worktree.create"
            | "worktree.remove"
            | "worktree.merge"
    ) {
        let Some(on) = params["on"].as_str().map(String::from) else { return Ok(None) };
        params.as_object_mut().map(|p| p.remove("on"));
        match named(core, &st, &on)? {
            Some(To::Peer { name, .. }) => return Err(crate::machines::unknown(&st.machines, &name)),
            to => to,
        }
    } else if ON_A_TERMINAL.contains(&method) && params["children"].is_null() {
        let Some((prefix, local)) =
            params["terminal"].as_str().and_then(|t| t.split_once('/')).map(|(a, b)| (a.to_string(), b.to_string()))
        else {
            return Ok(None);
        };
        let to = named(core, &st, &prefix)?;
        if let Some(To::Peer { name, .. }) = &to
            && !CALLS_BACK.contains(&method)
        {
            return Err(RpcError::new("denied", format!("{name} only takes send, read, get and wait from here"), ""));
        }
        params["terminal"] = local.into();
        to
    } else {
        None
    };
    let Some(to) = to else { return Ok(None) };
    // Our callers travel by our id (the machine names them; see `from_peer`);
    // a peer names callers from here itself.
    if let (To::Machine(_), Some(caller)) = (&to, params["caller"].as_str()) {
        if method == "terminal.run" {
            crate::api::check_levels(&st.reg, Some(caller))?; // the machine cannot see this chain
        }
        params["caller"] = format!("{}/{caller}", core.info.id).into();
    }
    Ok(Some((to, params)))
}

/// Returns once the machine's line is past dialing (or `machine_timeout` passed).
pub async fn dialed(core: &Core, id: &str) {
    let wait = crate::config::load(&core.paths.config).unwrap_or_default().machine_timeout();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if !matches!(core.lock().lines.get(id), Some(LineState::Connecting)) || tokio::time::Instant::now() >= deadline
        {
            return;
        }
        let _ = tokio::time::timeout_at(deadline, changed).await;
    }
}

/// The open line to `m` (waiting while it is first dialed), or why there is none.
async fn line(core: &Core, m: &Machine) -> Result<Arc<Line>, RpcError> {
    dialed(core, &m.id).await;
    let st = core.lock();
    match st.lines.get(&m.id) {
        Some(LineState::Connected(line)) => Ok(line.clone()),
        Some(LineState::NeedsLogin { .. }) => Err(RpcError::new(
            "unavailable",
            format!("{} needs a login typed by a person", m.name),
            if cfg!(windows) {
                format!("set up its SSH keys, then: h0x-core machine login {}", m.name)
            } else {
                format!("in a terminal: h0x-core machine login {}", m.name)
            },
        )),
        Some(LineState::NeedsUpdate { .. }) => Err(RpcError::new(
            "needs_update",
            format!("{}'s h0x-core speaks another protocol generation", m.name),
            format!("h0x-core machine update {}", m.name),
        )),
        Some(LineState::Unreachable { why, .. }) => Err(RpcError::new(
            "unavailable",
            format!("{} is unreachable: {why}", m.name),
            "h0x-core machine ls shows when it comes back",
        )),
        _ => Err(RpcError::new("unavailable", format!("still connecting to {}", m.name), "try again in a moment")),
    }
}

/// Sends a call to `m` and returns the reply with addresses as this core sees them.
/// How long a call there may take: `machine_timeout`, plus the wait it asks
/// for when it waits (`wait`, a waited `run` or `send`), and template readiness.
fn deadline_for(core: &Core, method: &str, params: &Value) -> Duration {
    let config = crate::config::load(&core.paths.config).unwrap_or_default();
    if method == "machine.exec" {
        // Its own timeout, then the time to end everything it started.
        let secs = params["timeout"].as_f64().unwrap_or(crate::exec::DEFAULT_TIMEOUT).clamp(0.0, 600.0);
        return config.machine_timeout() + Duration::from_secs_f64(secs) + Duration::from_secs(5);
    }
    let waits =
        method == "terminal.wait" || (params["wait"] == true && matches!(method, "terminal.run" | "terminal.send"));
    let wait = match params["timeout"].as_f64() {
        Some(secs) => secs,
        None => config.wait_timeout.filter(|s| crate::config::span(*s).is_some()).unwrap_or(180.0),
    };
    // Only the remote core knows whether argv names one of its templates.
    let ready = if method == "terminal.run" { crate::templates::ready_timeout() } else { Duration::ZERO };
    config.machine_timeout()
        + ready
        + if waits {
            Duration::try_from_secs_f64(wait.clamp(0.0, 86_400.0)).unwrap_or_default()
        } else {
            Duration::ZERO
        }
}

/// The limit of one call there. A send also gets the time a draft may take:
/// no heartbeat ends it, and a stuck machine must not keep it for ever.
fn call_limit(core: &Core, method: &str, params: &Value) -> Duration {
    let draft = if method == "terminal.send" {
        crate::input::draft_timeout().max(crate::input::quiet())
            + crate::server::heartbeat_every().min(Duration::from_secs(5))
    } else {
        Duration::ZERO
    };
    deadline_for(core, method, params) + draft
}

fn waits(method: &str, params: &Value) -> bool {
    method == "terminal.wait" || (params["wait"] == true && matches!(method, "terminal.run" | "terminal.send"))
}

fn line_lost(e: &RpcError) -> bool {
    e.message.starts_with("lost the line")
}

/// A wait there outlives a dropped line: once the line is back it waits
/// again, until its own deadline. A run is found again by a label it was
/// started with; its output is read once it is done.
async fn forward_waiting(core: &Core, m: &Machine, method: &str, mut params: Value) -> Result<Value, RpcError> {
    let deadline = tokio::time::Instant::now() + deadline_for(core, method, &params);
    let mark = (method == "terminal.run").then(crate::platform::random_hex);
    if let Some(mark) = &mark {
        params["labels"]["h0x.run"] = mark.clone().into();
    }
    let first = match forward_once(core, m, method, params.clone()).await {
        Err(e) if line_lost(&e) => e,
        done => return done,
    };
    let caller = params["caller"].clone();
    let mut target = params["terminal"].as_str().map(String::from);
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(first);
        }
        dialed(core, &m.id).await;
        if line(core, m).await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        if target.is_none()
            && let Some(mark) = &mark
        {
            let found = forward_once(core, m, "terminal.list", json!({"all": true, "labels": {"h0x.run": mark}})).await;
            target = found.ok().and_then(|r| r["terminals"][0]["address"].as_str().map(String::from));
            if target.is_none() {
                return Err(first); // it never started there
            }
        }
        let Some(terminal) = target.clone() else { return Err(first) };
        let local = terminal.split_once('/').map_or(terminal.as_str(), |(_, t)| t).to_string();
        let left = deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs_f64();
        let wait = json!({"terminal": local, "timeout": left, "caller": caller});
        let r = match forward_once(core, m, "terminal.wait", wait).await {
            Err(e) if line_lost(&e) => continue,
            other => other?,
        };
        return Ok(match method {
            "terminal.run" => {
                let mut record = forward_once(core, m, "terminal.get", json!({"terminal": local})).await?;
                let read = json!({"terminal": local, "lines": crate::api::FINISHED_LINES});
                let text =
                    forward_once(core, m, "terminal.read", read).await.map(|r| r["text"].clone()).unwrap_or_default();
                let id = crate::terminals::parse_id(&local).unwrap_or_default();
                record["wait"] = r;
                record["output"] = crate::api::tail(text.as_str().unwrap_or_default().to_string(), id).into();
                record
            }
            "terminal.send" => json!({"status": r["status"], "turn": r["turn"], "wait": r}),
            _ => r,
        });
    }
}

pub async fn forward(core: &Core, m: &Machine, method: &str, params: Value) -> Result<Value, RpcError> {
    match waits(method, &params) {
        true => forward_waiting(core, m, method, params).await,
        false => forward_once(core, m, method, params).await,
    }
}

/// A new grant is shared by concurrent runs until each launch has an outcome.
/// Cancellation or a lost reply may hide a started child, so retain by default.
struct RunGrant<'a> {
    core: &'a Core,
    key: (u32, String),
    keep: bool,
}

impl<'a> RunGrant<'a> {
    fn start(core: &'a Core, m: &Machine, method: &str, params: &Value) -> Option<Self> {
        // An explicit parent is resolved on the destination, not on this core.
        if method != "terminal.run" || params["no_parent"] == true || !params["parent"].is_null() {
            return None;
        }
        // The terminal here that asked (`route` sent it by our id): the only one
        // its child there may call back.
        let parent = params["caller"]
            .as_str()
            .and_then(|c| c.strip_prefix(&format!("{}/", core.info.id)))
            .and_then(crate::terminals::parse_id)?;
        let key = (parent, m.id.clone());
        let mut st = core.lock();
        let t = st.reg.terminals.get(&parent)?;
        if t.afar.contains(&m.id) && !st.afar_runs.contains_key(&key) {
            return None; // A previous launch already made this grant permanent.
        }
        st.afar_runs.entry(key.clone()).or_default().0 += 1;
        st.reg.terminals.get_mut(&parent)?.afar.insert(m.id.clone());
        core.save(&st);
        Some(Self { core, key, keep: true })
    }

    fn answered(mut self, result: &Result<Value, RpcError>) {
        match result {
            Err(e) => self.keep = !not_started(e),
            // The grant is ours, for the terminal that asked. A reply naming any other
            // parent (a lie, or a terminal that never called it) keeps nothing.
            Ok(reply) => {
                if let Some(parent) = reply["parent"].as_str() {
                    let ours =
                        parent.strip_prefix(&format!("{}/", self.core.info.id)).and_then(crate::terminals::parse_id);
                    self.keep = ours == Some(self.key.0);
                }
            }
        }
    }
}

impl Drop for RunGrant<'_> {
    fn drop(&mut self) {
        let mut st = self.core.lock();
        let Some((pending, keep)) = st.afar_runs.get_mut(&self.key) else { return };
        *keep |= self.keep;
        *pending -= 1;
        if *pending != 0 {
            return;
        }
        let keep = *keep;
        st.afar_runs.remove(&self.key);
        if !keep && let Some(t) = st.reg.terminals.get_mut(&self.key.0) {
            t.afar.remove(&self.key.1);
            self.core.save(&st);
        }
    }
}

/// Only errors that prove no child started permit revoking a new grant.
/// In particular, spawn timeouts and persistence errors can follow a real spawn.
fn not_started(e: &RpcError) -> bool {
    match e.kind.as_str() {
        "invalid_params" | "invalid_template" | "config" | "name_taken" | "not_found" | "machine_unknown"
        | "unknown_method" => true,
        "spawn_failed" => e.message != "the holder did not answer",
        "unavailable" => {
            e.message == "the core is stopping"
                || e.message.starts_with("no holder:")
                || e.message == "this core has used every terminal id"
        }
        _ => false,
    }
}

async fn forward_once(core: &Core, m: &Machine, method: &str, mut params: Value) -> Result<Value, RpcError> {
    if method == "terminal.run" {
        // An older core ends a child with its parent only when asked to.
        params["die_with_parent"] = json!(params["outlive_parent"] != true);
    }
    let deadline = call_limit(core, method, &params);
    let line = line(core, m).await?;
    // An older core would read no program as "nothing to run".
    let own_shell = params["argv"].as_array().is_none_or(Vec::is_empty) || params.get("line").is_some();
    if method == "terminal.run" && own_shell && !line.features.iter().any(|f| f == "shell") {
        return Err(RpcError::new(
            "needs_update",
            format!("{}'s h0x-core is older and can't pick its own shell", m.name),
            format!("h0x-core machine update {}", m.name),
        ));
    }
    // An older core would ignore `check` and remove.
    if method == "worktree.remove" && params["check"] == true && !line.features.iter().any(|f| f == "worktree_check") {
        return Err(RpcError::new(
            "needs_update",
            format!("{}'s h0x-core is older and can't check a removal", m.name),
            format!("h0x-core machine update {}", m.name),
        ));
    }
    let grant = RunGrant::start(core, m, method, &params);
    let result = line.call(&m.name, method, params, deadline).await;
    if let Some(grant) = grant {
        grant.answered(&result);
    }
    let reply = result.map_err(|e| match e.kind.as_str() {
        "unknown_method" => RpcError::new(
            "needs_update",
            format!("{}'s h0x-core is older and has no {method}", m.name),
            format!("h0x-core machine update {}", m.name),
        ),
        _ => e,
    })?;
    // Document contents are opaque: address-shaped keys belong to the client.
    Ok(if method.starts_with("doc.") { reply } else { localize(core, &m.name, &[], reply) })
}

pub async fn forward_to(core: &Core, to: &To, method: &str, params: Value) -> Result<Value, RpcError> {
    match to {
        To::Machine(m) => forward(core, m, method, params).await,
        To::Peer { id, name } => {
            let found = core.lock().peer_lines.get(id).map(|(_, l)| l.clone());
            let line = found
                .ok_or_else(|| RpcError::new("unavailable", format!("{name} is not connected"), "try again later"))?;
            let calls_me = core.lock().peers.get(id).map(|p| p.calls_me.clone()).unwrap_or_default();
            let deadline = call_limit(core, method, &params);
            let reply = line.call(name, method, params, deadline).await?;
            Ok(if method.starts_with("doc.") { reply } else { localize(core, name, &[calls_me.as_str()], reply) })
        }
    }
}

/// Addresses from the core called `name`: its `t7` is `name/t7` here; a `parent`
/// or `from` of ours (by our id, our name, or an `alias` it calls us) is bare again.
pub fn localize(core: &Core, name: &str, aliases: &[&str], v: Value) -> Value {
    localize_in(core, &core.lock(), name, aliases, v)
}

fn map_addresses(v: &mut Value, map: &dyn Fn(&str, &str) -> String) {
    match v {
        Value::Object(o) => {
            for (k, v) in o.iter_mut() {
                match v {
                    Value::String(s) if ["address", "parent", "terminal", "from", "removed"].contains(&k.as_str()) => {
                        *s = map(k, s)
                    }
                    _ => map_addresses(v, map),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|v| map_addresses(v, map)),
        _ => {}
    }
}

fn localize_in(core: &Core, st: &State, name: &str, aliases: &[&str], mut v: Value) -> Value {
    let map = |key: &str, s: &str| {
        // These name the sender's own terminals, whatever it wrote in front.
        if matches!(key, "address" | "terminal" | "removed") {
            return format!("{name}/{}", s.rsplit_once('/').map_or(s, |(_, t)| t));
        }
        match s.split_once('/') {
            None => format!("{name}/{s}"),
            Some((prefix, rest)) if prefix == core.info.id || prefix == core.info.name || aliases.contains(&prefix) => {
                rest.to_string()
            }
            Some((prefix, rest)) => match st.machines.iter().find(|m| m.id == prefix) {
                Some(m) => format!("{}/{rest}", m.name),
                None => s.to_string(),
            },
        }
    };
    map_addresses(&mut v, &map);
    v
}
