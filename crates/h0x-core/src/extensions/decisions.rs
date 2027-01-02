//! What the person allowed, blocked and has on hold, kept in `<state>/extensions.json`.

use super::digest::{self, Digest};
use super::{Agent, Item, Kind, UNSEEN, kept, project};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

pub const FILE: &str = "extensions.json";
const LOCK_FILE: &str = "extensions.lock";
const LOCK_WAIT: Duration = Duration::from_secs(2);
const VERSION: u32 = 1;
/// A file with tool lists: a core that doesn't know them must not read it, or it would allow every tool.
const LIMITS: u32 = 2;
/// A file with a project's settings in it.
const PROJECTS: u32 = 3;
pub(super) const NEWER: &str = "this list was written by a newer Hyper-0x";
const MAX_ASKED: usize = 50;
const MAX_TOOLS: usize = 500;
const MAX_TOOL_NAME: usize = 128;
pub(super) const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FILES: usize = 200;
const MAX_CHANGED: usize = 20;
const MAX_LOG: usize = 200;
const TOO_BIG: &str = "Too big to read in full. If you allow it, only names, sizes and dates are compared.";
const BY_NAME: &str = "Hyper-0x can't see what this server runs; allowing goes by its name only.";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Store {
    pub version: u32,
    pub blocks: u64,
    /// By `Item::key`.
    pub entries: BTreeMap<String, Entry>,
    /// One line for each of the last 200 `blocks`, the oldest first.
    pub log: Vec<Line>,
}

/// Names and places only: never a command, a value or a finding's text.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Line {
    pub time: u64,
    pub kind: Kind,
    pub name: String,
    pub place: String,
    pub reason: Reason,
    pub action: Action,
    /// The fingerprint of the held contents, if one was taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// Put on hold.
    Held,
    /// A use was stopped.
    Stopped,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Entry {
    pub kind: Kind,
    pub name: String,
    pub place: String,
    pub project: bool,
    /// The fingerprint of the allowed contents.
    pub allowed: Option<String>,
    /// The files of the allowed contents; empty when there are over 200.
    pub files: BTreeMap<String, String>,
    pub blocked: bool,
    pub reviewed: bool,
    pub held: Option<Held>,
    pub before: Option<Before>,
    /// Unix seconds.
    pub decided: u64,
    /// The only tools an MCP server may be asked to use; none means all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<BTreeSet<String>>,
    /// Tools that were stopped and not decided, the newest last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asked: Vec<String>,
    /// Which agent loads it.
    #[serde(default, skip_serializing_if = "Agent::is_claude")]
    pub agent: Agent,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Held {
    pub digest: Option<String>,
    /// The files of these contents; empty when there are over 200.
    pub files: BTreeMap<String, String>,
    pub reason: Reason,
    pub detail: String,
    pub changed: Vec<String>,
    pub time: u64,
    pub stops: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    New,
    Changed,
    Flagged,
    Unchecked,
    /// Only in the log: a tool that is not on the server's list.
    Tool,
}

/// An entry as it was before the last decision.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Before {
    pub allowed: Option<String>,
    pub files: BTreeMap<String, String>,
    pub blocked: bool,
    pub reviewed: bool,
    pub held: Option<Held>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asked: Vec<String>,
}

#[derive(PartialEq, Debug)]
pub enum Loaded {
    Missing,
    Broken(String),
    Ready(Store),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    Allowed,
    Blocked,
    Held(Reason),
}

/// What the first run found. Items that came with a project folder are not counted.
#[derive(Serialize, Default, PartialEq, Debug)]
pub struct Summary {
    pub skills: usize,
    pub plugins: usize,
    pub servers: usize,
    pub on: usize,
    pub held: usize,
}

pub fn load(state: &Path) -> Loaded {
    match read(&state.join(FILE)) {
        Ok(Some(store)) => Loaded::Ready(store),
        Ok(None) => Loaded::Missing,
        Err(why) => Loaded::Broken(why),
    }
}

pub fn blocked(loaded: &Loaded, item: &Item) -> bool {
    matches!(loaded, Loaded::Ready(store) if store.entries.get(&item.key()).is_some_and(|e| e.blocked))
}

pub fn verdict(loaded: &Loaded, item: &Item, digest: &Result<Digest, String>) -> Verdict {
    let entry = match loaded {
        Loaded::Ready(store) => store.entries.get(&item.key()),
        Loaded::Missing => None,
        Loaded::Broken(_) => return Verdict::Held(Reason::Unchecked),
    };
    if blocked(loaded, item) {
        return Verdict::Blocked;
    }
    let Ok(digest) = digest else {
        return Verdict::Held(Reason::Unchecked);
    };
    // Another folder of the same repository may have decided about these contents.
    if let Loaded::Ready(store) = loaded
        && let Some((verdict, _)) = project::sibling(store, item.kind, &item.place, &digest.value)
    {
        return verdict;
    }
    let Some(entry) = entry else {
        return Verdict::Held(if digest.is_partial() { Reason::Unchecked } else { Reason::New });
    };
    let now = Some(&digest.value);
    let same = entry.allowed.as_ref() == now;
    if entry.held.as_ref().is_some_and(|h| h.reason == Reason::Flagged && (same || h.digest.as_ref() == now)) {
        Verdict::Held(Reason::Flagged)
    } else if same {
        Verdict::Allowed
    } else if digest.is_partial() {
        Verdict::Held(Reason::Unchecked)
    } else if entry.allowed.is_some() {
        Verdict::Held(Reason::Changed)
    } else {
        Verdict::Held(Reason::New)
    }
}

/// What another folder of its repository decided about the contents a project's entry records, and
/// which folder that is.
pub(super) fn elsewhere<'a>(store: &'a Store, entry: &Entry) -> Option<(Verdict, &'a str)> {
    let digest = match &entry.held {
        Some(held) => held.digest.as_deref(),
        None => entry.allowed.as_deref(),
    };
    project::sibling(store, entry.kind, &entry.place, digest?)
}

/// Records what is held, and ends the hold of items (`back`) that have their allowed contents again.
/// Returns the keys of the versions that were not held before.
pub fn hold(
    state: &Path,
    items: &[(&Item, &Result<Digest, String>, Reason)],
    back: &[String],
    now: u64,
) -> Result<Vec<String>, String> {
    change(state, |store| {
        for key in back {
            if let Some(entry) = store.entries.get_mut(key).filter(|e| !e.blocked) {
                entry.held = None;
            }
        }
        let mut new = Vec::new();
        for (item, digest, reason) in items {
            if record(store, item, digest, *reason, None, now) {
                count(store, &item.key(), Action::Held, now);
                new.push(item.key());
            }
        }
        Ok(new)
    })
}

/// `follow_in` for the items of a start.
pub fn follow(state: &Path, items: &[(&Item, &Result<Digest, String>)], now: u64) -> Result<(), String> {
    change(state, |store| {
        for (item, digest) in items {
            follow_in(store, item, digest, now);
        }
        Ok(())
    })
}

/// Records these contents of a project, which another folder has decided about, as on hold: the list
/// looks that decision up by them. Nothing is counted, and no permission is copied.
fn follow_in(store: &mut Store, item: &Item, digest: &Result<Digest, String>, now: u64) {
    let Some(entry) = store.entries.get_mut(&item.key()).filter(|e| !e.blocked) else { return };
    let now_is = digest.as_ref().ok().map(|d| &d.value);
    if now_is.is_some() && entry.allowed.as_ref() == now_is {
        // Its own allowed contents are back, so a hold on others ends.
        if entry.held.as_ref().is_some_and(|h| h.digest.as_ref() != now_is) {
            entry.held = None;
        }
        return;
    }
    let reason = if entry.allowed.is_some() { Reason::Changed } else { Reason::New };
    record(store, item, digest, reason, None, now);
}

/// Each entry in `found` is loaded by that agent too.
pub fn add_agents(state: &Path, found: &[(String, Agent)]) -> Result<(), String> {
    change(state, |store| {
        for (key, agent) in found {
            if let Some(entry) = store.entries.get_mut(key) {
                entry.agent = entry.agent.with(*agent);
            }
        }
        Ok(())
    })
}

/// A use that was stopped.
pub fn stop(
    state: &Path,
    item: &Item,
    digest: &Result<Digest, String>,
    reason: Reason,
    now: u64,
) -> Result<(), String> {
    change(state, |store| {
        record(store, item, digest, reason, None, now);
        if let Some(held) = store.entries.get_mut(&item.key()).and_then(|e| e.held.as_mut()) {
            held.stops += 1;
        }
        count(store, &item.key(), Action::Stopped, now);
        Ok(())
    })
}

/// A call of a tool that is not on the list of the servers in `keys`: counted and remembered, and
/// nothing goes on hold. `tool` is none when its name can't be told.
pub fn stop_tool(state: &Path, keys: &[String], tool: Option<&str>, now: u64) -> Result<(), String> {
    change(state, |store| {
        let tool = tool.filter(|name| tool_name(name));
        for key in keys {
            let Some(entry) = store.entries.get_mut(key) else { continue };
            let Some(tool) = tool.filter(|name| entry.tools.as_ref().is_some_and(|list| !list.contains(*name))) else {
                continue;
            };
            entry.asked.retain(|name| name != tool);
            entry.asked.push(tool.to_owned());
            let extra = entry.asked.len().saturating_sub(MAX_ASKED);
            entry.asked.drain(..extra);
        }
        store.blocks += 1;
        if let Some(entry) = keys.first().and_then(|key| store.entries.get(key)) {
            let line = Line {
                time: now,
                kind: entry.kind,
                name: entry.name.clone(),
                place: entry.place.clone(),
                reason: Reason::Tool,
                action: Action::Stopped,
                digest: entry.allowed.clone(),
            };
            log(store, line);
        }
        Ok(())
    })
}

/// The whole tool list of an allowed server that has one; none allows all its tools again.
pub fn set_tools(state: &Path, key: &str, tools: Option<&[String]>, now: u64) -> Result<(), String> {
    if tools.is_some_and(|list| list.len() > MAX_TOOLS) {
        return Err(format!("a list can hold at most {MAX_TOOLS} tools"));
    }
    if tools.is_some_and(|list| !list.iter().all(|name| tool_name(name))) {
        return Err("a tool's name can only hold letters, digits, _ . and -, at most 128".to_owned());
    }
    change(state, |store| {
        let entry = store.entries.get_mut(key).ok_or_else(|| unknown(key))?;
        let allowed = entry.allowed.is_some() && !entry.blocked && entry.held.is_none();
        if entry.kind != Kind::Mcp || entry.tools.is_none() || !allowed {
            return Err(format!("\"{}\" is not an allowed server with a tool list", entry.name));
        }
        entry.before = Some(snapshot(entry));
        entry.tools = tools.map(|list| list.iter().cloned().collect());
        match &entry.tools {
            Some(list) => entry.asked.retain(|name| !list.contains(name)),
            None => entry.asked.clear(),
        }
        entry.reviewed = true;
        entry.decided = now;
        Ok(())
    })
}

fn tool_name(name: &str) -> bool {
    (1..=MAX_TOOL_NAME).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The first check, which allows what it finds, and each later one, which holds what is new. `items`
/// carry why an item looks red, if it does.
pub fn start(
    state: &Path,
    items: &[(Item, Result<Digest, String>, Option<String>)],
    now: u64,
) -> Result<Summary, String> {
    start_with(state, items, false, now)
}

/// `start`; with `hold_all`, the first check holds what it finds too.
pub fn start_with(
    state: &Path,
    items: &[(Item, Result<Digest, String>, Option<String>)],
    hold_all: bool,
    now: u64,
) -> Result<Summary, String> {
    let _lock = lock(state)?;
    kept::restore(state)?;
    let path = state.join(FILE);
    // Only where there was no list at all: one that can't be used is not a first check.
    let (mut store, first) = match read(&path) {
        Ok(Some(store)) => (store, false),
        Ok(None) => (empty(), true),
        // Setting it aside would forget what was blocked and listed.
        Err(why) if why.ends_with(NEWER) => return Err(why),
        Err(_) => {
            set_aside(&path, now)?;
            (empty(), false)
        }
    };
    let mut summary = Summary::default();
    let known = |item: &Item| !item.project || item.kind == Kind::Project;
    for (item, digest, red) in items.iter().filter(|(item, ..)| known(item)) {
        match item.kind {
            Kind::Skill => summary.skills += 1,
            Kind::Plugin => summary.plugins += 1,
            Kind::Mcp => summary.servers += 1,
            // Counted by the caller.
            Kind::Agent | Kind::Project => {}
        }
        let key = item.key();
        if let Some(entry) = store.entries.get_mut(&key) {
            entry.agent = entry.agent.with(item.agent());
        }
        // Its allowed contents are back. A blocked entry keeps its hold: it says what the block means.
        if let Some(entry) = store.entries.get_mut(&key)
            && !entry.blocked
            && let Ok(digest) = digest
            && entry.allowed.as_ref() == Some(&digest.value)
            && entry.held.as_ref().is_some_and(|h| h.digest.as_ref() != Some(&digest.value))
        {
            entry.held = None;
        }
        if store.entries.get(&key).is_some_and(|e| e.blocked) {
            summary.held += 1;
            continue;
        }
        // As `verdict` has it, or the list and the next start would not agree. The first check gives each
        // folder an entry of its own, which outlives the other folder.
        if !first
            && let Ok(read) = digest
            && let Some((verdict, _)) = project::sibling(&store, item.kind, &item.place, &read.value)
        {
            // A hold of its own stays, or is made: the list has only what the entry records.
            follow_in(&mut store, item, digest, now);
            if verdict == Verdict::Allowed {
                summary.on += 1;
            } else {
                summary.held += 1;
            }
            continue;
        }
        // The list judges a project by the recorded contents, so a check brings them up to date.
        let waits =
            |h: &Held| item.kind != Kind::Project || h.digest.as_ref() == digest.as_ref().ok().map(|d| &d.value);
        if store.entries.get(&key).is_some_and(|e| e.held.as_ref().is_some_and(waits)) {
            summary.held += 1;
            continue;
        }
        let known = store.entries.get(&key);
        let allowed = known.and_then(|e| e.allowed.clone());
        let same = allowed.is_some() && allowed.as_ref() == digest.as_ref().ok().map(|d| &d.value);
        // Looked at before, with these contents.
        let red = red.as_deref().filter(|_| !(same && known.is_some_and(|e| e.reviewed)));
        match (red, digest) {
            (None, Ok(_)) if same => summary.on += 1,
            (None, Ok(digest)) if first && !hold_all && !digest.is_partial() => {
                let entry = store.entries.entry(key).or_insert_with(|| fresh(item));
                entry.allowed = Some(digest.value.clone());
                entry.files = recorded(&digest.files);
                entry.decided = now;
                summary.on += 1;
            }
            _ => {
                let reason = match (red, digest) {
                    (Some(_), _) => Reason::Flagged,
                    (None, Ok(digest)) if !digest.is_partial() => {
                        if allowed.is_none() {
                            Reason::New
                        } else {
                            Reason::Changed
                        }
                    }
                    (None, _) => Reason::Unchecked,
                };
                if record(&mut store, item, digest, reason, red, now) {
                    count(&mut store, &key, Action::Held, now);
                }
                summary.held += 1;
            }
        }
    }
    let bytes = save(&path, &mut store)?;
    kept::keep(state, store, bytes);
    Ok(summary)
}

/// A later scan: `(key, digest, why)`. Reviewed entries are left alone.
pub fn flag(state: &Path, found: &[(String, String, String)], now: u64) -> Result<(), String> {
    change(state, |store| {
        for (key, digest, why) in found {
            let Some(entry) = store.entries.get_mut(key) else { continue };
            let flagged =
                entry.held.as_ref().is_some_and(|h| h.reason == Reason::Flagged && h.digest.as_ref() == Some(digest));
            if entry.blocked || entry.reviewed || entry.allowed.as_ref() != Some(digest) || flagged {
                continue;
            }
            entry.held = Some(Held {
                digest: Some(digest.clone()),
                files: entry.files.clone(),
                reason: Reason::Flagged,
                detail: why.clone(),
                changed: Vec::new(),
                time: now,
                stops: 0,
            });
            count(store, key, Action::Held, now);
        }
        Ok(())
    })
}

/// All or nothing: each item must still be held with exactly the fingerprint that was shown.
pub fn allow(state: &Path, items: &[(String, String)], now: u64) -> Result<(), String> {
    allow_limited(state, items, &[], now)
}

/// `allow`, where the servers in `tools_only` start with an empty tool list. A list that is there
/// already stays either way.
pub fn allow_limited(state: &Path, items: &[(String, String)], tools_only: &[String], now: u64) -> Result<(), String> {
    change(state, |store| {
        for (key, digest) in items {
            allow_in(store, key, digest, now)?;
        }
        for key in tools_only {
            let entry = store.entries.get_mut(key).ok_or_else(|| unknown(key))?;
            if entry.kind != Kind::Mcp {
                return Err(format!("\"{}\" is not an MCP server: it has no tools to list", entry.name));
            }
            // Nothing checks the calls of Codex against a list.
            if !entry.agent.is_claude() {
                return Err(format!("\"{}\" is used by Codex, which can't be limited to a tool list", entry.name));
            }
            entry.tools.get_or_insert_default();
        }
        Ok(())
    })
}

/// Allows a copy the app made and the person approved, in one write: it was never on hold by itself,
/// so nothing is counted or logged.
pub fn allow_copy(state: &Path, item: &Item, digest: &Result<Digest, String>, now: u64) -> Result<(), String> {
    let version = &digest.as_ref().map_err(Clone::clone)?.value;
    change(state, |store| {
        record(store, item, digest, Reason::New, None, now);
        allow_in(store, &item.key(), version, now)
    })
}

fn allow_in(store: &mut Store, key: &str, digest: &str, now: u64) -> Result<(), String> {
    // It would stay off: another folder's block counts here too.
    if let Some(entry) = store.entries.get(key).filter(|e| !e.blocked)
        && let Some((Verdict::Blocked, place)) = elsewhere(store, entry)
    {
        return Err(format!("This project is blocked in {place}. Allow it there."));
    }
    let Some(entry) = store.entries.get_mut(key) else {
        return Err(unknown(key));
    };
    let Some(held) = entry.held.clone().filter(|h| h.digest.as_deref() == Some(digest)) else {
        return Err(format!("\"{}\" is not on hold with these contents; look at it again", entry.name));
    };
    entry.before = Some(snapshot(entry));
    entry.allowed = held.digest;
    entry.files = held.files;
    entry.blocked = false;
    entry.reviewed = true;
    entry.held = None;
    entry.decided = now;
    Ok(())
}

pub fn block(state: &Path, key: &str, now: u64) -> Result<(), String> {
    change(state, |store| {
        let entry = store.entries.get_mut(key).ok_or_else(|| unknown(key))?;
        // A second Block must not replace what Undo goes back to.
        if entry.blocked {
            return Ok(());
        }
        entry.before = Some(snapshot(entry));
        entry.blocked = true;
        entry.reviewed = true;
        entry.decided = now;
        Ok(())
    })
}

pub fn undo(state: &Path, key: &str, now: u64) -> Result<(), String> {
    change(state, |store| {
        let entry = store.entries.get_mut(key).ok_or_else(|| unknown(key))?;
        let Some(before) = entry.before.take() else {
            return Err(format!("there is nothing to undo for \"{}\"", entry.name));
        };
        entry.allowed = before.allowed;
        entry.files = before.files;
        entry.blocked = before.blocked;
        entry.reviewed = before.reviewed;
        entry.held = before.held;
        entry.tools = before.tools;
        entry.asked = before.asked;
        entry.decided = now;
        Ok(())
    })
}

/// One more block, and its line in the log.
fn count(store: &mut Store, key: &str, action: Action, now: u64) {
    store.blocks += 1;
    let Some(entry) = store.entries.get(key) else { return };
    let Some(held) = &entry.held else { return };
    let (kind, name, place) = (entry.kind, entry.name.clone(), entry.place.clone());
    let digest = held.digest.clone();
    let line = Line { time: now, kind, name, place, reason: held.reason, action, digest };
    log(store, line);
}

fn log(store: &mut Store, line: Line) {
    store.log.push(line);
    let extra = store.log.len().saturating_sub(MAX_LOG);
    store.log.drain(..extra);
}

/// Puts the item on hold; false when this version already is.
fn record(
    store: &mut Store,
    item: &Item,
    digest: &Result<Digest, String>,
    reason: Reason,
    why: Option<&str>,
    now: u64,
) -> bool {
    let entry = store.entries.entry(item.key()).or_insert_with(|| fresh(item));
    entry.agent = entry.agent.with(item.agent());
    let version = digest.as_ref().ok().map(|d| &d.value);
    if entry
        .held
        .as_ref()
        .is_some_and(|h| h.digest.as_ref() == version && (version.is_some() || h.reason == Reason::Unchecked))
    {
        return false;
    }
    let changed = match digest {
        Ok(d) if !entry.files.is_empty() && !d.is_partial() => {
            digest::changed(&entry.files, &d.files).into_iter().take(MAX_CHANGED).collect()
        }
        _ => Vec::new(),
    };
    let note = match digest {
        Ok(d) if d.is_partial() => Some(TOO_BIG),
        Ok(_) => (item.place == UNSEEN).then_some(BY_NAME),
        Err(why) => Some(why.as_str()),
    };
    let mut detail = why.or(note).unwrap_or_default().to_owned();
    if item.kind == Kind::Project {
        let lines = project::lines(&item.source);
        detail = std::iter::once(detail).filter(|d| !d.is_empty()).chain(lines).collect::<Vec<_>>().join("\n");
    }
    let files = digest.as_ref().map(|d| recorded(&d.files)).unwrap_or_default();
    // The entry has room for one hold: contents that lose theirs as risky are no longer allowed.
    if entry.held.as_ref().is_some_and(|h| h.reason == Reason::Flagged && h.digest == entry.allowed) {
        entry.allowed = None;
    }
    entry.held = Some(Held { digest: version.cloned(), files, reason, detail, changed, time: now, stops: 0 });
    true
}

pub(super) fn empty() -> Store {
    Store { version: VERSION, blocks: 0, entries: BTreeMap::new(), log: Vec::new() }
}

fn fresh(item: &Item) -> Entry {
    Entry {
        kind: item.kind,
        name: item.name.clone(),
        place: item.place.clone(),
        project: item.project,
        allowed: None,
        files: BTreeMap::new(),
        blocked: false,
        reviewed: false,
        held: None,
        before: None,
        decided: 0,
        tools: None,
        asked: Vec::new(),
        agent: item.agent(),
    }
}

fn snapshot(entry: &Entry) -> Before {
    Before {
        allowed: entry.allowed.clone(),
        files: entry.files.clone(),
        blocked: entry.blocked,
        reviewed: entry.reviewed,
        held: entry.held.clone(),
        tools: entry.tools.clone(),
        asked: entry.asked.clone(),
    }
}

fn recorded(files: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    if files.len() > MAX_FILES { BTreeMap::new() } else { files.clone() }
}

fn unknown(key: &str) -> String {
    format!("\"{key}\" is not known")
}

/// `None` when there is no file; an error when there is one that can't be used.
fn read(path: &Path) -> Result<Option<Store>, String> {
    bytes(path)?.map(|bytes| parse(path, &bytes)).transpose()
}

/// The file as it is, cut off just over the limit.
pub(super) fn bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let failed = |why: String| format!("{}: {why}", path.display());
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failed(e.to_string())),
        Ok(_) => {}
    }
    // Checked before opening: opening a pipe would wait for a writer.
    if !fs::metadata(path).map_err(|e| failed(e.to_string()))?.is_file() {
        return Err(failed("not a file".into()));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| failed(e.to_string()))?;
    Ok(Some(bytes))
}

pub(super) fn parse(path: &Path, bytes: &[u8]) -> Result<Store, String> {
    let failed = |why: String| format!("{}: {why}", path.display());
    if bytes.len() as u64 > MAX_BYTES {
        return Err(failed("over 16 MB".into()));
    }
    // Looked at first: a newer file may hold things this one can't read.
    #[derive(Deserialize)]
    struct Head {
        version: u32,
    }
    if serde_json::from_slice::<Head>(bytes).is_ok_and(|head| head.version > PROJECTS) {
        return Err(failed(NEWER.into()));
    }
    let store: Store = serde_json::from_slice(bytes).map_err(|e| failed(e.to_string()))?;
    if !matches!(store.version, VERSION | LIMITS | PROJECTS) {
        return Err(failed(format!("version {} is not known here", store.version)));
    }
    Ok(store)
}

/// Held until the file is dropped.
pub(super) fn lock(state: &Path) -> Result<File, String> {
    let path = state.join(LOCK_FILE);
    let failed = |why: String| format!("{}: {why}", path.display());
    crate::platform::private_dir(state).map_err(|e| failed(e.to_string()))?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| failed(e.to_string()))?;
    let began = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if began.elapsed() < LOCK_WAIT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => return Err(failed("busy, try again".into())),
            Err(TryLockError::Error(e)) => return Err(failed(e.to_string())),
        }
    }
}

/// Reads, changes and writes under the lock. Nothing is written when either step fails.
fn change<T>(state: &Path, edit: impl FnOnce(&mut Store) -> Result<T, String>) -> Result<T, String> {
    let _lock = lock(state)?;
    kept::restore(state)?;
    let path = state.join(FILE);
    let mut store = read(&path)?.unwrap_or_else(empty);
    let out = edit(&mut store)?;
    let bytes = save(&path, &mut store)?;
    kept::keep(state, store, bytes);
    Ok(out)
}

/// Returns what was written.
pub(super) fn save(path: &Path, store: &mut Store) -> Result<Vec<u8>, String> {
    let failed = |why: String| format!("{}: {why}", path.display());
    let limits =
        store.entries.values().any(|e| e.tools.is_some() || e.before.as_ref().is_some_and(|b| b.tools.is_some()))
            || store.log.iter().any(|line| line.reason == Reason::Tool);
    // An older core can't read a project's entry, so it has to leave the file alone.
    let projects = store.entries.values().any(|e| e.kind == Kind::Project)
        || store.log.iter().any(|line| line.kind == Kind::Project);
    store.version = match (projects, limits) {
        (true, _) => PROJECTS,
        (false, true) => LIMITS,
        (false, false) => VERSION,
    };
    let bytes = serde_json::to_vec(store).map_err(|e| failed(e.to_string()))?;
    // A larger file would be read as broken.
    if bytes.len() as u64 > MAX_BYTES {
        return Err(failed("would be over 16 MB".into()));
    }
    crate::paths::write_atomic_unique(path, &bytes).map_err(|e| failed(e.to_string()))?;
    Ok(bytes)
}

/// Renames a file that can't be used, never over an earlier one.
fn set_aside(path: &Path, now: u64) -> Result<(), String> {
    let mut aside = path.with_file_name(format!("{FILE}.broken-{now}"));
    let mut n = 1;
    while fs::symlink_metadata(&aside).is_ok() {
        n += 1;
        aside = path.with_file_name(format!("{FILE}.broken-{now}-{n}"));
    }
    fs::rename(path, &aside).map_err(|e| format!("{}: {e}", path.display()))
}
