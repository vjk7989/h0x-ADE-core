//! Terminal records: ids, names, labels, lifecycle facts and retention.
//! Pure state, no IO; the core persists `Registry` as JSON.

use crate::rpc::RpcError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const RETAIN_MS: u64 = 24 * 60 * 60 * 1000;
pub const MAX_FINISHED: usize = 500;
pub const KEEP_RETRY_MS: u64 = 1500;
const REPORT_CHARS: usize = 300;

#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct Terminal {
    /// `t7`: this terminal forever on this core.
    pub address: String,
    pub name: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub argv: Vec<String>,
    pub cwd: String,
    /// Replace a lost program with this machine’s shell, in place. Exit with a code and kill remain final.
    #[serde(default)]
    pub keep: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cwd: Option<String>,
    /// Only caller overrides, never the inherited core environment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub restart_env: BTreeMap<String, String>,
    #[serde(default)]
    pub restart_after_ms: u64,
    #[serde(default)]
    pub restart_delay_ms: u64,
    #[serde(default)]
    pub program_started_ms: Option<u64>,
    /// "live" or "finished".
    pub state: String,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// Why its program ended or is pending (`spawn_pending` means its initial
    /// spawn timed out, but the holder may still be starting it):
    /// exited, killed, server_stop, host_shutdown (Windows
    /// is ending the session, including logout), signaled (a kept program
    /// died by signal without an exit code), holder_lost (its holder
    /// died), stopped_by_restart (nothing ran it any more after a restart),
    /// asleep.
    pub reason: Option<String>,
    pub created_ms: u64,
    pub finished_ms: Option<u64>,
    /// "exact", or "inexact" after a core crash (older history may be missing).
    pub screen: String,
    pub cols: u16,
    pub rows: u16,
    /// Which terminal the program believes it runs in (TERM_PROGRAM and
    /// version), fixed at start; XTVERSION answers with it.
    #[serde(default)]
    pub identity: String,
    /// The program's own word for what it's doing (OSC 7501 root record);
    /// null if it never said, or it exited while working, blocked or idle.
    #[serde(default)]
    pub status: Option<crate::status::Status>,
    /// When that word last changed, ms since the epoch; null if it never said.
    #[serde(default)]
    pub status_ms: Option<u64>,
    /// Other 7501 records by id (programs reporting on several things).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub records: BTreeMap<String, crate::status::Status>,
    /// Ids of `records`, least recently updated first (private; empty after a reload).
    #[serde(skip)]
    pub record_order: crate::status::RecordOrder,
    /// When the last coalescable status event went out (private).
    #[serde(skip)]
    pub status_sent: Option<std::time::Instant>,
    /// A coalescable status update is waiting for its timer (private).
    #[serde(skip)]
    pub status_owed: bool,
    /// Goes up each time the status leaves `working`.
    #[serde(default)]
    pub turn: u64,
    /// A sent launch task still awaiting its first completed turn (private).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_task_turn: Option<u64>,
    /// Whether the program ever sent a 7501 report.
    #[serde(default)]
    pub reported: bool,
    #[serde(default)]
    pub title: String,
    /// The terminal that started it (`t3`), set once at start.
    #[serde(default)]
    pub parent: Option<String>,
    /// Its parent gets notes about it (see `--no-notify`).
    #[serde(default)]
    pub notify: bool,
    #[serde(default)]
    pub die_with_parent: bool,
    /// Removed right after it exits (once a waiting parent has the exit code).
    #[serde(default)]
    pub rm: bool,
    /// Put to sleep: live with no program until `terminal.wake`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asleep: bool,
    /// Notable events so far: turns that ended, blocks, the exit.
    #[serde(default)]
    pub news: u64,
    /// How many of those its parent has seen (read, get, wait, send, keys, kill).
    #[serde(default)]
    pub seen: u64,
    /// How many of those a note already told its parent about.
    #[serde(default)]
    pub noted: u64,
    /// It messaged its parent during this turn: the turn's end tells nothing new.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub told_parent: bool,
    /// What it last sent to its parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report: Option<Report>,
    /// Lines it printed, at least: more than its history holds means some
    /// were dropped, so a read reaching back that far is not complete.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub printed: u64,
    /// It used the full screen, whose history the app keeps to itself: once
    /// it has exited, nobody can scroll it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_screen: bool,
    /// The program asked for win32-input-mode (ConPTY does, at start): a new
    /// viewer must hear it too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub win32_input: bool,
    /// The `H0X_SCOPE` token everything it started carries, to end them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default)]
    pub seen_ms: Option<u64>,
    /// The template that started it.
    #[serde(default)]
    pub template: Option<String>,
    /// A template first message that was not sent; retained for later inspection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_message: Option<crate::templates::FirstMessage>,
    /// The holder (its instance) that runs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// Template overrides: the key that submits a message, the stop key, the pause
    /// between paste and submit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paste_gap_ms: Option<u64>,
    /// What runs in it right now and where (null once it has finished).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<crate::foreground::Foreground>,
    /// Machines (core ids) it started work on: they may call back to it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub afar: std::collections::BTreeSet<String>,
    /// The agent in front now, for auto-resume after a loss (private).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentRun>,
    /// What was in front just after the last status report (private).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reporter: Option<i32>,
}

/// What a child sent to its parent, to show: known secret shapes redacted (a
/// pattern list, not a guarantee), no escape sequences, one line, at most 300
/// characters.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct Report {
    pub text: String,
    /// When it was sent, ms since the epoch.
    pub ms: u64,
    /// The sender's `turn` when it was sent.
    #[serde(default)]
    pub turn: u64,
}

impl Report {
    /// `sent` as kept; `None` if nothing readable is left.
    pub fn new(sent: &str, ms: u64) -> Option<Self> {
        // Whatever can't be seen goes before redaction (inside a key it would
        // hide it), the cut after it (half a key would not be recognized).
        let spaced = sent.replace("\r\n", "\n").replace(['\r', '\u{2028}', '\u{2029}'], "\n").replace('\t', " ");
        let seen: Vec<String> = crate::wait::strip(spaced.as_bytes()).lines().map(crate::status::plain).collect();
        let mut kept = String::new();
        for c in seen.join("\n").chars() {
            // Emoji and Persian words keep their joiners and selectors; a key,
            // which is ASCII, cannot hide one.
            let joiner = matches!(c, '\u{200C}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}');
            let unseen = matches!(c, '\u{AD}' | '\u{E0000}'..='\u{E007F}');
            if !(unseen || joiner && kept.ends_with(|last: char| last.is_ascii())) {
                kept.push(c);
            }
        }
        let clean = crate::bridge::redact(&kept);
        let line = clean.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
        // Again on the one line: a name and its value may have been on two.
        let line = crate::bridge::redact(&line);
        let text = line.chars().take(REPORT_CHARS).collect::<String>().trim_end().to_string();
        (!text.is_empty()).then_some(Self { text, ms, turn: 0 })
    }
}

/// An agent program seen in front of a terminal: never a prompt, only what a resume keeps.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct AgentRun {
    pub agent: String,
    /// Its session id, when its command line named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub flags: Vec<String>,
    pub started_ms: u64,
}

impl Terminal {
    pub fn id(&self) -> u32 {
        parse_id(&self.address).expect("addresses are t<number>")
    }
    pub fn is_live(&self) -> bool {
        self.state == "live"
    }

    /// The program's pid when this terminal is live and `scope` is its secret (compared in constant time).
    pub fn vouched_pid(&self, scope: &str) -> Option<u32> {
        let secret = self.scope.as_deref()?;
        (self.is_live() && !scope.is_empty() && same_secret(secret, scope))
            .then_some(self.pid)
            .flatten()
            .filter(|pid| *pid > 1)
    }

    /// Live, `scope` is its secret, and the program's pid is not recorded yet (it was just started).
    pub fn awaiting_pid(&self, scope: &str) -> bool {
        self.scope.as_deref().is_some_and(|s| !scope.is_empty() && same_secret(s, scope))
            && self.is_live()
            && self.pid.is_none()
            && self.reason.as_deref().is_none_or(|r| r == "spawn_pending")
    }

    /// Its first program has not started yet.
    pub(crate) fn starting(&self) -> bool {
        self.holder.is_some() && self.pid.is_none() && self.reason.as_deref().is_none_or(|r| r == "spawn_pending")
    }

    pub(crate) fn program_lost(&self) -> bool {
        self.is_live() && self.pid.is_none() && self.reason.as_deref().is_some_and(|r| r != "spawn_pending")
    }

    pub fn check_program(&self) -> Result<(), RpcError> {
        if self.asleep {
            return Err(RpcError::new(
                "asleep",
                format!("{} is asleep", self.address),
                format!("wake it first (terminal.wake); h0x-core read {} shows its last screen", self.address),
            ));
        }
        if self.is_live() && self.pid.is_none() && self.reason.is_some() {
            return Err(RpcError::new(
                "unavailable",
                format!("{} is lost, waiting for its new shell", self.address),
                "retry after the restarted event",
            ));
        }
        Ok(())
    }
}

/// After `t` and a first digit 1-9, ids count in these 30: no vowels (no
/// words), no `l` (reads as 1).
const SYMBOLS: &[u8; 30] = b"0123456789bcdfghjkmnpqrstvwxyz";

/// Counter `n` (from 1) as written: t1..t9, t10..t9z, t100..t9zz, ...
pub fn address(n: u32) -> String {
    let (mut rest, mut size, mut len) = (u64::from(n) - 1, 9u64, 0);
    while rest >= size {
        rest -= size;
        size *= 30;
        len += 1;
    }
    let mut tail = vec![0u8; len];
    for b in tail.iter_mut().rev() {
        *b = SYMBOLS[(rest % 30) as usize];
        rest /= 30;
    }
    format!("t{}{}", rest + 1, String::from_utf8(tail).expect("ascii"))
}

/// Shaped like an id, whether or not the number fits: names may not be.
pub fn id_shaped(local: &str) -> bool {
    let Some(rest) = local.strip_prefix('t') else { return false };
    rest.starts_with(|c: char| matches!(c, '1'..='9')) && rest.bytes().all(|b| SYMBOLS.contains(&b))
}

pub fn parse_id(local: &str) -> Option<u32> {
    if !id_shaped(local) {
        return None;
    }
    let mut symbols = local[1..].bytes().map(|b| SYMBOLS.iter().position(|&s| s == b).unwrap() as u64);
    let mut rest = symbols.next()? - 1;
    let (mut before, mut size) = (0u64, 9u64);
    for v in symbols {
        rest = rest.checked_mul(30)?.checked_add(v)?;
        before = before.checked_add(size)?;
        size = size.checked_mul(30)?;
    }
    u32::try_from(before.checked_add(rest)? + 1).ok()
}

#[derive(Serialize, Deserialize, Default)]
pub struct Registry {
    pub next_id: u32,
    /// The holder these terminals run under.
    pub holder: Option<String>,
    pub terminals: BTreeMap<u32, Terminal>,
    /// Notes from other machines for parents here, until typed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub afar_notes: BTreeMap<u32, Vec<String>>,
    /// How many of those went over the limits and are not yet told to the parent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub afar_dropped: BTreeMap<u32, usize>,
}

#[derive(Default)]
pub struct NewTerminal {
    pub template: Option<crate::templates::Template>,
    pub parent: Option<String>,
    pub notify: bool,
    pub die_with_parent: bool,
    pub rm: bool,
    pub keep: bool,
    pub name: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub argv: Vec<String>,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub identity: String,
}

impl Registry {
    /// Validates and records a new live terminal (pid set once the holder spawned it).
    pub fn create(&mut self, new: NewTerminal, now_ms: u64) -> Result<u32, RpcError> {
        if let Some(name) = &new.name {
            crate::addr::check_name(name)?;
            if self.live_named(name).is_some() {
                return Err(RpcError::new(
                    "name_taken",
                    format!("a live terminal is already named {name:?}"),
                    "pick another name, or kill the one holding it",
                ));
            }
        }
        for key in new.labels.keys() {
            check_label_key(key)?;
        }
        if new.argv.is_empty() {
            return Err(RpcError::invalid_params("nothing to run"));
        }
        let id = self.next_id.max(1);
        self.next_id = id.checked_add(1).ok_or_else(|| {
            RpcError::new("unavailable", "this core has used every terminal id", "wipe its state to start over")
        })?;
        self.terminals.insert(
            id,
            Terminal {
                address: address(id),
                name: new.name,
                labels: new.labels.into_iter().filter(|(_, v)| !v.is_empty()).collect(),
                argv: new.argv,
                cwd: new.cwd,
                keep: new.keep,
                last_cwd: None,
                restart_env: BTreeMap::new(),
                restart_after_ms: 0,
                restart_delay_ms: 0,
                program_started_ms: None,
                state: "live".into(),
                pid: None,
                exit_code: None,
                signal: None,
                reason: None,
                created_ms: now_ms,
                finished_ms: None,
                screen: "exact".into(),
                cols: new.cols,
                rows: new.rows,
                identity: new.identity,
                status: None,
                status_ms: None,
                records: BTreeMap::new(),
                record_order: Default::default(),
                status_sent: None,
                status_owed: false,
                turn: 0,
                first_task_turn: None,
                reported: false,
                title: String::new(),
                parent: new.parent,
                notify: new.notify,
                die_with_parent: new.die_with_parent,
                rm: new.rm,
                asleep: false,
                news: 0,
                seen: 0,
                noted: 0,
                told_parent: false,
                last_report: None,
                scope: None,
                printed: 0,
                full_screen: false,
                win32_input: false,
                seen_ms: None,
                submit: new.template.as_ref().and_then(|t| t.submit.clone()),
                stop: new.template.as_ref().and_then(|t| t.stop.clone()),
                paste_gap_ms: new.template.as_ref().and_then(|t| t.paste_gap_ms),
                foreground: None,
                afar: Default::default(),
                agent: None,
                reporter: None,
                template: new.template.map(|t| t.name),
                first_message: None,
                holder: None,
            },
        );
        Ok(id)
    }

    fn live_named(&self, name: &str) -> Option<&Terminal> {
        self.terminals.values().find(|t| t.is_live() && t.name.as_deref() == Some(name))
    }

    /// An id means that terminal forever; a name means whoever holds it now,
    /// else the most recent finished terminal that had it.
    pub fn resolve(&self, local: &str) -> Result<u32, RpcError> {
        let found = match parse_id(local) {
            Some(id) => self.terminals.get(&id),
            None => self
                .live_named(local)
                .or_else(|| self.terminals.values().rev().find(|t| t.name.as_deref() == Some(local))),
        };
        found
            .map(Terminal::id)
            .ok_or_else(|| RpcError::new("not_found", format!("no terminal {local:?}"), "see `h0x-core ls --all`"))
    }

    pub fn finish(&mut self, id: u32, code: Option<i32>, signal: Option<i32>, reason: &str, now_ms: u64) {
        if let Some(t) = self.terminals.get_mut(&id).filter(|t| t.is_live()) {
            let pending = t.keep
                && matches!(
                    reason,
                    "holder_lost" | "stopped_by_restart" | "server_stop" | "host_shutdown" | "signaled"
                );
            t.state = if pending { "live" } else { "finished" }.into();
            if let Some(f) = &t.foreground {
                t.last_cwd = Some(f.cwd.clone());
            }
            if pending {
                // A pending terminal stays live, so finish sees one loss again (server stop, next start).
                if t.holder.is_some() || t.pid.is_some() {
                    t.schedule_restart(now_ms);
                }
                t.pid = None;
                t.holder = None;
            }
            t.exit_code = code;
            t.signal = signal;
            t.reason = Some(reason.into());
            t.finished_ms = (!pending).then_some(now_ms);
            t.foreground = None;
        }
    }

    /// Applies `key=value` changes; an empty value removes the key.
    pub fn label(&mut self, id: u32, changes: &BTreeMap<String, String>) -> Result<(), RpcError> {
        for key in changes.keys() {
            check_label_key(key)?;
        }
        let t = self.terminals.get_mut(&id).expect("resolved id");
        for (k, v) in changes {
            if v.is_empty() {
                t.labels.remove(k);
            } else {
                t.labels.insert(k.clone(), v.clone());
            }
        }
        Ok(())
    }

    /// Finished terminals past retention, for the caller to remove.
    /// Kept a day after its live parent has seen the result (no live parent:
    /// a day after it finished); kept while a live parent hasn't seen it.
    /// At most MAX_FINISHED, oldest first, whatever the rest says.
    pub fn expired(&self, now_ms: u64) -> Vec<u32> {
        let parent_live = |t: &Terminal| {
            let id = t.parent.as_deref().and_then(parse_id);
            id.and_then(|id| self.terminals.get(&id)).is_some_and(Terminal::is_live)
        };
        let mut finished: Vec<(u64, u32, Option<u64>)> = self
            .terminals
            .values()
            .filter_map(|t| {
                let at = t.finished_ms?;
                let clock = match parent_live(t) {
                    true if t.seen < t.news => None,
                    true => Some(t.seen_ms.unwrap_or(at).max(at)),
                    false => Some(at),
                };
                Some((at, t.id(), clock))
            })
            .collect();
        finished.sort();
        let over = finished.len().saturating_sub(MAX_FINISHED);
        finished
            .iter()
            .enumerate()
            .filter(|(i, (_, _, clock))| *i < over || clock.is_some_and(|c| now_ms.saturating_sub(c) > retain_ms()))
            .map(|(_, (_, id, _))| *id)
            .collect()
    }
}

/// The core's own bookkeeping in the record: saved with it, never shown.
const PRIVATE: &[&str] = &[
    "first_task_turn",
    "news",
    "seen",
    "noted",
    "seen_ms",
    "told_parent",
    "scope",
    "holder",
    "printed",
    "full_screen",
    "win32_input",
    "afar",
    "last_cwd",
    "restart_env",
    "restart_after_ms",
    "restart_delay_ms",
    "program_started_ms",
    "agent",
    "reporter",
];

/// A terminal as clients see it (API results, events): its facts, without
/// the core's bookkeeping, which would only make it harder to keep stable.
#[derive(Clone)]
pub struct Public(pub Terminal);

impl Serialize for Public {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.0).map_err(serde::ser::Error::custom)?;
        if let Some(fields) = value.as_object_mut() {
            // The folder it wakes in.
            if let Some(cwd) = self.0.last_cwd.as_ref().filter(|_| self.0.asleep) {
                fields.insert("cwd".into(), cwd.as_str().into());
            }
            PRIVATE.iter().for_each(|k| drop(fields.remove(*k)));
        }
        value.serialize(s)
    }
}

impl JsonSchema for Public {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Terminal".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = Terminal::json_schema(generator);
        if let Some(props) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
            PRIVATE.iter().for_each(|k| drop(props.remove(*k)));
        }
        if let Some(required) = schema.get_mut("required").and_then(|r| r.as_array_mut()) {
            required.retain(|k| !k.as_str().is_some_and(|k| PRIVATE.contains(&k)));
        }
        schema
    }
}

/// `RETAIN_MS`, or `H0X_CORE_RETAIN_MS` (tests can't wait a day).
fn retain_ms() -> u64 {
    std::env::var("H0X_CORE_RETAIN_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(RETAIN_MS)
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Equal secrets, without stopping at the first difference.
fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    std::hint::black_box(diff) == 0
}

fn check_label_key(key: &str) -> Result<(), RpcError> {
    if key.is_empty() || key.contains('=') {
        return Err(RpcError::invalid_params(format!("bad label key {key:?}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(name: Option<&str>) -> NewTerminal {
        NewTerminal { name: name.map(Into::into), argv: vec!["true".into()], cwd: "/".into(), ..Default::default() }
    }

    #[test]
    fn a_sleeping_terminal_is_shown_in_the_folder_it_wakes_in() {
        let mut r = Registry::default();
        let new = NewTerminal { argv: vec!["x".into()], cwd: "/start".into(), ..Default::default() };
        let id = r.create(new, 0).unwrap();
        let t = r.terminals.get_mut(&id).unwrap();
        let shown = |t: &Terminal| serde_json::to_value(Public(t.clone())).unwrap();
        t.last_cwd = Some("/later".into());
        assert_eq!(shown(t)["cwd"], "/start");
        t.asleep = true;
        assert_eq!(shown(t)["cwd"], "/later");
        assert!(shown(t).get("last_cwd").is_none());
        t.last_cwd = None;
        assert_eq!(shown(t)["cwd"], "/start");
    }

    #[test]
    fn keep_preserves_losses_without_retention_or_rm_but_exit_and_kill_are_final() {
        for reason in
            ["holder_lost", "stopped_by_restart", "host_shutdown", "server_stop", "signaled", "exited", "killed"]
        {
            for keep in [false, true] {
                let mut r = Registry::default();
                let id = r.create(NewTerminal { keep, rm: true, ..new(None) }, 0).unwrap();
                r.finish(id, Some(3), None, reason, 5);
                let pending = keep && !matches!(reason, "exited" | "killed");
                assert_eq!(r.terminals[&id].is_live(), pending, "{reason}, keep={keep}");
                assert_eq!(r.expired(RETAIN_MS * 5).is_empty(), pending);
                assert_eq!(r.terminals[&id].finished_ms.is_none(), pending);
            }
        }
    }

    #[test]
    fn a_child_is_kept_until_its_live_parent_has_seen_it() {
        let mut r = Registry::default();
        let parent = r.create(new(None), 0).unwrap();
        let child = r.create(NewTerminal { parent: Some(address(parent)), ..new(None) }, 0).unwrap();
        r.finish(child, Some(0), None, "exited", 0);
        r.terminals.get_mut(&child).unwrap().news = 2;
        assert!(r.expired(RETAIN_MS * 5).is_empty(), "unseen by a live parent");
        let c = r.terminals.get_mut(&child).unwrap();
        c.seen = 2;
        c.seen_ms = Some(RETAIN_MS * 5);
        assert!(r.expired(RETAIN_MS * 5 + 10).is_empty(), "a day after it was seen");
        assert_eq!(r.expired(RETAIN_MS * 6 + 10), vec![child]);
        // Without a live parent, the day runs from the finish.
        r.terminals.get_mut(&child).unwrap().seen = 0;
        r.finish(parent, Some(0), None, "exited", 0);
        assert!(r.expired(RETAIN_MS + 10).contains(&child));
    }

    #[test]
    fn ids_are_never_reused_and_names_follow_their_live_holder() {
        let mut r = Registry::default();
        let a = r.create(new(Some("w")), 0).unwrap();
        assert_eq!(r.create(new(Some("w")), 0).unwrap_err().kind, "name_taken");
        r.finish(a, Some(0), None, "exited", 1);
        assert_eq!(r.resolve("w").unwrap(), a);
        let b = r.create(new(Some("w")), 2).unwrap();
        assert_eq!(r.resolve("w").unwrap(), b);
        r.terminals.remove(&b);
        assert_eq!(r.create(new(None), 3).unwrap(), b + 1);
        assert_eq!(r.resolve("t99").unwrap_err().kind, "not_found");
    }

    #[test]
    fn ids_count_with_a_digit_then_digits_and_consonants() {
        for (n, a) in
            [(1, "t1"), (9, "t9"), (10, "t10"), (19, "t19"), (20, "t1b"), (39, "t1z"), (40, "t20"), (279, "t9z")]
        {
            assert_eq!(address(n), a);
        }
        for (n, a) in [(280, "t100"), (8379, "t9zz"), (8380, "t1000"), (148377, "t65jk")] {
            assert_eq!(address(n), a);
            assert_eq!(parse_id(a), Some(n), "{a}");
        }
        assert_eq!(parse_id(&address(u32::MAX)), Some(u32::MAX));
        for not_id in ["t", "t0", "t01", "tb", "t1l", "t1a", "T1", "t1B", "x1", "tmp", "t3po"] {
            assert_eq!(parse_id(not_id), None, "{not_id}");
        }
        assert!(id_shaped("t9zzzzzzzzzz") && parse_id("t9zzzzzzzzzz").is_none(), "too big is still id-shaped");
        let mut r = Registry { next_id: u32::MAX - 1, ..Default::default() };
        r.create(new(None), 0).unwrap();
        assert_eq!(r.create(new(None), 0).unwrap_err().kind, "unavailable");
    }

    #[test]
    fn retention_keeps_a_day_and_at_most_500_finished() {
        let mut r = Registry::default();
        for i in 0..502u64 {
            let id = r.create(new(None), i).unwrap();
            r.finish(id, Some(0), None, "exited", i);
        }
        let live = r.create(new(None), 0).unwrap();
        assert_eq!(r.expired(1000), vec![1, 2]);
        // Over the cap, plus finished at 0..=99 now over a day old.
        let old = r.expired(RETAIN_MS + 100);
        assert_eq!(old.len(), 100);
        assert!(!old.contains(&live));
    }

    #[test]
    fn secrets_compare_equal_only_when_every_byte_matches() {
        assert!(same_secret("abc123", "abc123"));
        assert!(same_secret("", ""));
        assert!(!same_secret("abc123", "abc124"));
        assert!(!same_secret("abc123", "abc12"));
        assert!(!same_secret("abc", "abc\0"));
        assert!(!same_secret("abc123", ""));
    }

    #[test]
    fn a_terminal_vouches_only_live_with_its_own_secret() {
        let mut reg = Registry::default();
        let id = reg.create(new(None), 0).unwrap();
        let t = reg.terminals.get_mut(&id).unwrap();
        t.scope = Some("s3cret".into());
        t.pid = Some(42);
        assert_eq!(t.vouched_pid("s3cret"), Some(42));
        for wrong in ["", "S3CRET", "s3cre", "s3crets"] {
            assert_eq!(t.vouched_pid(wrong), None, "{wrong:?}");
        }
        t.pid = None;
        assert_eq!(t.vouched_pid("s3cret"), None, "no program yet");
        t.pid = Some(42);
        t.scope = None;
        assert_eq!(t.vouched_pid("s3cret"), None, "no secret stored");
        t.scope = Some(String::new());
        assert_eq!(t.vouched_pid(""), None, "an empty secret never vouches");
        t.scope = Some("s3cret".into());
        t.state = "exited".into();
        assert_eq!(t.vouched_pid("s3cret"), None, "closed");
    }

    #[test]
    fn a_just_started_terminal_awaits_its_pid_only_for_its_own_secret() {
        let mut reg = Registry::default();
        let id = reg.create(new(None), 0).unwrap();
        let t = reg.terminals.get_mut(&id).unwrap();
        t.scope = Some("s3cret".into());
        t.pid = None;
        assert!(t.awaiting_pid("s3cret"));
        assert!(!t.awaiting_pid("wrong") && !t.awaiting_pid(""));
        t.reason = Some("spawn_pending".into());
        assert!(t.awaiting_pid("s3cret"));
        t.reason = Some("lost".into());
        assert!(!t.awaiting_pid("s3cret"), "a lost program is not coming");
        t.reason = None;
        t.pid = Some(42);
        assert!(!t.awaiting_pid("s3cret"), "known already");
        t.pid = None;
        t.state = "exited".into();
        assert!(!t.awaiting_pid("s3cret"), "closed");
    }

    #[test]
    fn secrets_of_other_lengths_or_encodings_never_compare_equal() {
        // Only the raw comparison: an empty pair is equal here, so `vouched_pid` must refuse it.
        assert!(same_secret("", ""));
        assert!(!same_secret("", "a"));
        assert!(!same_secret("a", ""));
        assert!(!same_secret("\0", ""), "a NUL is not padding");
        assert!(!same_secret("", "\0"));
        assert!(!same_secret("abc\0\0", "abc"));
        assert!(same_secret("clé-日本-🔑", "clé-日本-🔑"));
        // Same text, other normalization: different bytes, so different secrets.
        assert!(!same_secret("caf\u{e9}", "cafe\u{301}"));
        assert!(!same_secret("🔑", "🔒"), "differs only in the last byte of a 4-byte char");
        assert!(!same_secret("ABC", "abc"));
        let long = "x".repeat(4096);
        assert!(same_secret(&long, &long.clone()));
        assert!(!same_secret(&long, &long[..4095]));
        assert!(!same_secret(&long, &format!("{long}x")));
        // A difference in the first byte and in the last byte both count.
        assert!(!same_secret(&format!("y{}", &long[1..]), &long));
        assert!(!same_secret(&format!("{}y", &long[..4095]), &long));
    }

    #[test]
    fn a_terminal_never_vouches_for_a_near_miss_of_its_secret() {
        let mut reg = Registry::default();
        let id = reg.create(new(None), 0).unwrap();
        let t = reg.terminals.get_mut(&id).unwrap();
        t.pid = Some(7);
        t.scope = Some("1-clé🔑".into());
        assert_eq!(t.vouched_pid("1-clé🔑"), Some(7), "unicode secrets work");
        for wrong in ["1-cle🔑", "1-clé", "1-clé🔑 ", " 1-clé🔑", "1-clé🔑\0", "1-CLÉ🔑", "1-cle\u{301}🔑"]
        {
            assert_eq!(t.vouched_pid(wrong), None, "{wrong:?}");
        }
        // An empty stored secret vouches for nothing, not even a non-empty guess.
        t.scope = Some(String::new());
        assert_eq!(t.vouched_pid("x"), None);
        // Any state other than live refuses, even with the right secret.
        t.scope = Some("k".into());
        for state in ["exited", "closed", "lost", ""] {
            t.state = state.into();
            assert_eq!(t.vouched_pid("k"), None, "{state:?}");
        }
        t.state = "live".into();
        assert_eq!(t.vouched_pid("k"), Some(7), "live again: vouches");
        // Pid 0 and 1 cannot be a terminal's program.
        for pid in [0, 1] {
            t.pid = Some(pid);
            assert_eq!(t.vouched_pid("k"), None, "pid {pid}");
        }
    }

    fn with_agent(id: Option<&str>) -> Registry {
        let mut reg = Registry::default();
        let t = reg.create(new(None), 0).unwrap();
        reg.terminals.get_mut(&t).unwrap().agent = Some(AgentRun {
            agent: "codex".into(),
            id: id.map(Into::into),
            flags: vec!["--model".into(), "o3".into()],
            started_ms: 42,
        });
        reg
    }

    #[test]
    fn agent_run_edge_survives_a_state_file_round_trip() {
        for id in [Some("123e4567-e89b-42d3-a456-426614174000"), None] {
            let reg = with_agent(id);
            let raw = serde_json::to_string(&reg).unwrap();
            let back: Registry = serde_json::from_str(&raw).unwrap();
            assert_eq!(back.terminals[&1].agent, reg.terminals[&1].agent, "{id:?}");
            assert_eq!(raw.contains("\"id\""), id.is_some(), "no id is left out: {raw}");
        }
        // Without an agent the field is not written at all.
        let mut reg = with_agent(None);
        reg.terminals.get_mut(&1).unwrap().agent = None;
        let raw = serde_json::to_string(&reg).unwrap();
        assert!(!raw.contains("\"agent\""), "{raw}");
        let back: Registry = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.terminals[&1].agent, None);
    }

    #[test]
    fn agent_run_edge_old_state_files_without_it_still_load() {
        let reg = with_agent(Some("123e4567-e89b-42d3-a456-426614174000"));
        let mut value = serde_json::to_value(&reg).unwrap();
        value["terminals"]["1"].as_object_mut().unwrap().remove("agent");
        let back: Registry = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(back.terminals[&1].agent, None);
        // A run written without its optional id loads with none; null is none too.
        value["terminals"]["1"]["agent"] = serde_json::json!({"agent": "codex", "flags": [], "started_ms": 1});
        let back: Registry = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(back.terminals[&1].agent.as_ref().unwrap().id, None);
        value["terminals"]["1"]["agent"] = serde_json::Value::Null;
        let back: Registry = serde_json::from_value(value).unwrap();
        assert_eq!(back.terminals[&1].agent, None);
    }

    #[test]
    fn agent_run_edge_is_private_in_api_output_and_its_schema() {
        let reg = with_agent(Some("123e4567-e89b-42d3-a456-426614174000"));
        let public = serde_json::to_value(Public(reg.terminals[&1].clone())).unwrap();
        assert!(public.get("agent").is_none(), "{public}");
        let text = public.to_string();
        assert!(!text.contains("123e4567") && !text.contains("started_ms") && !text.contains("o3"), "{text}");
        let schema = serde_json::to_value(schemars::schema_for!(Public)).unwrap();
        assert!(schema["properties"].get("agent").is_none());
    }

    #[test]
    fn a_report_is_kept_redacted_on_one_line_and_cut() {
        let text = |sent: &str| Report::new(sent, 7).map(|r| r.text);
        assert_eq!(text("done:\r\n\r\n  \x1b[31mall\x1b[0m\tgreen\x07\r"), Some("done: all green".into()));
        for empty in ["", " \r\n\t", "\x1b[2J\x07", "\u{200B}"] {
            assert_eq!(text(empty), None, "{empty:?}");
        }
        // A key is redacted even with something invisible inside it.
        for hidden in ["", "\x1b[0m", "\x1b(B", "\u{200B}", "\x00"] {
            let sent = format!("token=sk-abcdefgh{hidden}ijklmnopqrst ok");
            assert_eq!(text(&sent), Some("token=[redacted] ok".into()), "{hidden:?}");
        }
        // Redacted first, cut second: no half of a key is left at the end.
        let sent = format!("{} sk-abcdefghijklmnopqrst", "é".repeat(289));
        assert_eq!(text(&sent), Some(format!("{} [redacted]", "é".repeat(289))));
        assert_eq!(text(&"é".repeat(301)), Some("é".repeat(300)));
        assert_eq!(text(&format!("{} end", "é".repeat(299))), Some("é".repeat(299)), "no space left at the cut");
    }

    #[test]
    fn a_private_key_over_many_lines_is_redacted_whole_in_a_report() {
        for end in ["\n", "\r\n", "\r", "\u{2028}"] {
            let key = ["-----BEGIN OPENSSH PRIVATE KEY-----", "b3BlbnNzaA", "a2V5LXYxAA"].join(end);
            let sent = format!("before{end}{key}{end}-----END OPENSSH PRIVATE KEY-----{end}after");
            assert_eq!(Report::new(&sent, 7).unwrap().text, "before [redacted] after", "{end:?}");
            assert_eq!(Report::new(&key, 7).unwrap().text, "[redacted]", "without its end, {end:?}");
        }
    }

    #[test]
    fn nothing_unseen_inside_a_bare_key_keeps_it_from_being_redacted_in_a_report() {
        // No `token=` before it: only the key's own shape gives it away.
        let leaked: Vec<&str> =
            ["\x1b[0m", "\x1b\x1b[0m", "\u{9b}1;31m", "\u{200C}", "\u{200D}", "\u{AD}", "\u{FE0F}", "\u{E0041}"]
                .into_iter()
                .filter(|hidden| {
                    let sent = format!("key sk-abcdefgh{hidden}ijklmnopqrst ok");
                    Report::new(&sent, 7).unwrap().text != "key [redacted] ok"
                })
                .collect();
        assert!(leaked.is_empty(), "{leaked:?}");
    }

    #[test]
    fn a_report_survives_the_state_file_and_records_without_one_still_load() {
        let mut reg = Registry::default();
        let id = reg.create(new(None), 0).unwrap();
        let raw = serde_json::to_string(&reg).unwrap();
        assert!(!raw.contains("last_report"), "nothing sent, nothing written: {raw}");
        assert_eq!(serde_json::from_str::<Registry>(&raw).unwrap().terminals[&id].last_report, None);

        let report = Report { text: r"built C:\repo\out ✓".into(), ms: 7, turn: 3 };
        reg.terminals.get_mut(&id).unwrap().last_report = Some(report.clone());
        let raw = serde_json::to_string(&reg).unwrap();
        assert_eq!(serde_json::from_str::<Registry>(&raw).unwrap().terminals[&id].last_report, Some(report));
    }
}
