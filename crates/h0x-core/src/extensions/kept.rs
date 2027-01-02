//! The blocker's switch and decisions as the app left them. A change of either that is looser and
//! did not come through the app is put back. A core holds this only after `watch` or `switch`.

use super::decisions::{self, Entry, Held, Reason, Store};
use super::{Agent, Kind, launch, place_of};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const KEY: &str = "extension_hold";
const NAMES: usize = 20;
const CORES: usize = 8;
const CONNECT: Duration = Duration::from_millis(100);
const ASK: Duration = Duration::from_millis(200);

/// What was changed outside the app and not answered yet.
#[derive(Serialize, JsonSchema, Clone, PartialEq, Debug)]
pub struct Changed {
    /// The blocker was switched off.
    pub off: bool,
    /// Names of the items that were put back, at most 20.
    pub items: Vec<String>,
    /// How many more there are.
    pub more: usize,
    /// Unix seconds.
    pub time: u64,
}

#[derive(Serialize, JsonSchema)]
pub struct Current {
    /// The blocker is on.
    pub on: bool,
    /// The app switched it off on this core.
    pub switched_off: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct Watched {
    /// Names what is kept now.
    pub seen: String,
    /// What is kept, to be given back to the next core; left out when `seen` is the caller's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<Value>,
    /// What was changed outside the app and waits for an answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<Changed>,
}

#[derive(Default)]
struct Kept {
    /// The list and its bytes on disk.
    list: Option<(Store, Vec<u8>)>,
    on: Option<bool>,
    switched_off: bool,
    /// With every name; `changed` cuts them.
    changed: Option<Changed>,
    /// Held while the switch is looked at: a core that is asked back answers from memory.
    looking: Arc<Mutex<()>>,
}

/// `Watched::last`: only what is compared, and what an entry is made of.
#[derive(Serialize, Deserialize)]
struct Last {
    core: String,
    state: String,
    on: Option<bool>,
    entries: Option<BTreeMap<String, Compared>>,
}

#[derive(Serialize, Deserialize)]
struct Compared {
    kind: Kind,
    name: String,
    place: String,
    project: bool,
    #[serde(default, skip_serializing_if = "Agent::is_claude")]
    agent: Agent,
    allowed: Option<String>,
    blocked: bool,
    reviewed: bool,
    tools: Option<BTreeSet<String>>,
    /// The allowed contents, when they are on hold as risky.
    flagged: Option<String>,
}

static MEMORY: Mutex<BTreeMap<PathBuf, Kept>> = Mutex::new(BTreeMap::new());

fn memory() -> MutexGuard<'static, BTreeMap<PathBuf, Kept>> {
    MEMORY.lock().unwrap_or_else(|p| p.into_inner())
}

fn with<T>(state: &Path, f: impl FnOnce(&mut Kept) -> T) -> Option<T> {
    memory().get_mut(state).map(f)
}

pub fn armed(state: &Path) -> bool {
    with(state, |_| ()).is_some()
}

pub fn changed(state: &Path) -> Option<Changed> {
    let mut changed = with(state, |kept| kept.changed.clone()).flatten()?;
    changed.more = changed.items.len().saturating_sub(NAMES);
    changed.items.truncate(NAMES);
    Some(changed)
}

pub fn on(state: &Path, config: &Path) -> bool {
    launch::on(config) || with(state, |kept| kept.on == Some(true)) == Some(true)
}

/// The list that was just saved under the lock.
pub(super) fn keep(state: &Path, store: Store, bytes: Vec<u8>) {
    with(state, |kept| kept.list = Some((store, bytes)));
}

/// Puts back what is looser in the list file than what is kept. The caller holds the list's lock.
pub(super) fn restore(state: &Path) -> Result<(), String> {
    if !armed(state) {
        return Ok(());
    }
    let path = state.join(decisions::FILE);
    let bytes = decisions::bytes(&path)?;
    let same = |kept: &mut Kept| kept.list.as_ref().is_some_and(|(_, seen)| bytes.as_ref() == Some(seen));
    if with(state, same) == Some(true) {
        return Ok(());
    }
    let list = with(state, |kept| kept.list.as_ref().map(|(store, _)| store.clone())).flatten();
    let Some(ours) = list else {
        // The first list there is gets taken as it is.
        if let Some(bytes) = bytes
            && let Ok(store) = decisions::parse(&path, &bytes)
        {
            keep(state, store, bytes);
        }
        return Ok(());
    };
    let (mut store, names, write) = match bytes.as_deref().map(|bytes| decisions::parse(&path, bytes)) {
        Some(Err(why)) if why.ends_with(decisions::NEWER) => return Ok(()),
        Some(Ok(mut theirs)) => {
            let names = put_back(&mut theirs, &ours);
            let write = !names.is_empty();
            (theirs, names, write)
        }
        None | Some(Err(_)) => (ours, Vec::new(), true),
    };
    let bytes = if write {
        let bytes = decisions::save(&path, &mut store)?;
        with(state, |kept| note(kept, false, names));
        bytes
    } else {
        bytes.unwrap_or_default()
    };
    keep(state, store, bytes);
    Ok(())
}

fn put_back(file: &mut Store, ours: &Store) -> Vec<String> {
    let keys: BTreeSet<String> = ours.entries.keys().chain(file.entries.keys()).cloned().collect();
    let mut names = Vec::new();
    for key in keys {
        let kept = ours.entries.get(&key);
        let theirs = file.entries.get(&key);
        // Only the app's decisions write `before`, and Undo brings it back.
        let undo = theirs.is_some_and(|f| f.before.is_some() && f.before != kept.and_then(|k| k.before.clone()));
        if !undo && !looser(kept.map(compared).as_ref(), theirs) {
            continue;
        }
        match kept {
            Some(entry) => {
                names.push(entry.name.clone());
                file.entries.insert(key, entry.clone());
            }
            None => names.extend(take_out(file, &key)),
        }
    }
    names
}

/// For an entry that was allowed and is not known as that.
fn take_out(file: &mut Store, key: &str) -> Option<String> {
    let entry = file.entries.get_mut(key)?;
    let name = entry.name.clone();
    if entry.blocked {
        entry.allowed = None;
        entry.files.clear();
        entry.before = None;
    } else {
        file.entries.remove(key);
    }
    Some(name)
}

/// Makes `file` no looser than what the core before this one kept; nothing in `last` allows.
fn tighten(file: &mut Store, last: &BTreeMap<String, Compared>) -> Vec<String> {
    let keys: BTreeSet<String> = last.keys().chain(file.entries.keys()).cloned().collect();
    let mut names = Vec::new();
    for key in keys {
        let kept = last.get(&key);
        if !looser(kept, file.entries.get(&key)) {
            continue;
        }
        let Some(kept) = kept else {
            names.extend(take_out(file, &key));
            continue;
        };
        names.push(kept.name.clone());
        let entry = file.entries.entry(key).or_insert_with(|| entry_of(kept));
        entry.blocked |= kept.blocked;
        if entry.allowed != kept.allowed {
            let files = std::mem::take(&mut entry.files);
            // Shown as on hold at once, not only after the next start.
            if let Some(digest) = entry.allowed.take()
                && entry.held.is_none()
            {
                entry.held = Some(hold(digest, files, Reason::New));
            }
        }
        entry.reviewed &= kept.reviewed;
        if let Some(tools) = &kept.tools {
            let theirs = entry.tools.take();
            entry.tools = Some(theirs.map_or_else(|| tools.clone(), |theirs| &theirs & tools));
        }
        if entry.held.is_none() || lost_flag(kept, entry) {
            entry.held = risky(kept);
        }
        entry.before = None;
    }
    names
}

fn compared(entry: &Entry) -> Compared {
    Compared {
        kind: entry.kind,
        name: entry.name.clone(),
        place: entry.place.clone(),
        project: entry.project,
        agent: entry.agent,
        allowed: entry.allowed.clone(),
        blocked: entry.blocked,
        reviewed: entry.reviewed,
        tools: entry.tools.clone(),
        flagged: flagged(entry).cloned(),
    }
}

/// The allowed contents, when they are on hold as risky.
fn flagged(entry: &Entry) -> Option<&String> {
    let held = entry.held.as_ref().filter(|h| h.reason == Reason::Flagged && h.digest == entry.allowed);
    held.and_then(|h| h.digest.as_ref())
}

/// The risky contents would count as allowed again.
fn lost_flag(kept: &Compared, file: &Entry) -> bool {
    kept.flagged.is_some() && file.allowed == kept.flagged && flagged(file).is_none()
}

fn looser(kept: Option<&Compared>, file: Option<&Entry>) -> bool {
    let (Some(kept), Some(file)) = (kept, file) else {
        return kept.is_some_and(|k| k.blocked) || file.is_some_and(|f| f.allowed.is_some());
    };
    kept.blocked && !file.blocked
        || file.allowed.is_some() && file.allowed != kept.allowed
        || file.reviewed && !kept.reviewed
        || (kept.tools.as_ref()).is_some_and(|kept| file.tools.as_ref().is_none_or(|theirs| !theirs.is_subset(kept)))
        || lost_flag(kept, file)
}

/// The entry without its permission.
fn entry_of(kept: &Compared) -> Entry {
    Entry {
        kind: kept.kind,
        name: kept.name.clone(),
        place: kept.place.clone(),
        project: kept.project,
        allowed: None,
        files: BTreeMap::new(),
        blocked: kept.blocked,
        reviewed: kept.reviewed,
        held: risky(kept),
        before: None,
        decided: 0,
        tools: kept.tools.clone(),
        asked: Vec::new(),
        agent: kept.agent,
    }
}

fn risky(kept: &Compared) -> Option<Held> {
    Some(hold(kept.flagged.clone()?, BTreeMap::new(), Reason::Flagged))
}

fn hold(digest: String, files: BTreeMap<String, String>, reason: Reason) -> Held {
    Held { digest: Some(digest), files, reason, detail: String::new(), changed: Vec::new(), time: now(), stops: 0 }
}

fn now() -> u64 {
    crate::runtime::now_ms() / 1000
}

fn note(kept: &mut Kept, off: bool, names: Vec<String>) {
    let changed = kept.changed.get_or_insert_with(|| Changed { off, items: Vec::new(), more: 0, time: now() });
    changed.off |= off;
    for name in names {
        if !changed.items.contains(&name) {
            changed.items.push(name);
        }
    }
}

/// Starts keeping: the files as they are, made no looser than `last` of the core that had this
/// state folder before.
fn arm(state: &Path, config: &Path, core: &str, last: Option<Value>) -> Result<(), String> {
    let _lock = decisions::lock(state)?;
    if armed(state) {
        return Ok(());
    }
    let path = state.join(decisions::FILE);
    let bytes = decisions::bytes(&path)?;
    let last = last
        .filter(|last| last.to_string().len() as u64 <= decisions::MAX_BYTES)
        .and_then(|last| serde_json::from_value::<Last>(last).ok())
        .filter(|last| last.core == core && last.state == place_of(state));
    let entries = last.as_ref().and_then(|last| last.entries.as_ref());
    let on = match crate::config::load(config) {
        _ if last.as_ref().is_some_and(|last| last.on == Some(true)) => Some(true),
        // A broken one counts as on, and says nothing about what the person chose.
        read => read.ok().map(|c| c.extension_hold == Some(true)),
    };
    let mut kept = Kept { on, ..Kept::default() };
    match bytes.as_deref().map(|bytes| decisions::parse(&path, bytes)) {
        Some(Err(why)) if why.ends_with(decisions::NEWER) => {}
        Some(Ok(mut store)) => {
            let names = entries.map(|last| tighten(&mut store, last)).unwrap_or_default();
            let bytes = if names.is_empty() {
                bytes.unwrap_or_default()
            } else {
                let saved = decisions::save(&path, &mut store)?;
                note(&mut kept, false, names);
                saved
            };
            kept.list = Some((store, bytes));
        }
        None | Some(Err(_)) => {
            if let Some(last) = entries {
                let mut store = decisions::empty();
                store.entries = last.iter().map(|(key, kept)| (key.clone(), entry_of(kept))).collect();
                let names = last.values().filter(|k| k.allowed.is_some()).map(|k| k.name.clone()).collect();
                let bytes = decisions::save(&path, &mut store)?;
                note(&mut kept, false, names);
                kept.list = Some((store, bytes));
            }
        }
    }
    memory().insert(state.to_path_buf(), kept);
    Ok(())
}

/// Puts back what was loosened outside the app. Nothing when this core keeps nothing.
pub fn look(state: &Path, config: &Path) {
    if !armed(state) {
        return;
    }
    // A busy list is looked at again next time.
    if let Ok(_lock) = decisions::lock(state) {
        let _ = restore(state);
    }
    look_at_switch(state, config);
}

fn look_at_switch(state: &Path, config: &Path) {
    let Some(looking) = with(state, |kept| kept.looking.clone()) else { return };
    let Ok(_one) = looking.try_lock() else { return };
    // None for a config that can't be read: it counts as on as it is.
    let file_on = || crate::config::load(config).ok().map(|c| c.extension_hold == Some(true));
    // Read under the memory's lock, so that it is not older than the app's last switch.
    let loosened = with(state, |kept| match file_on() {
        Some(true) => {
            kept.on = Some(true);
            kept.switched_off = false;
            false
        }
        Some(false) => {
            let was = kept.on == Some(true);
            if !was {
                kept.on = Some(false);
            }
            was
        }
        None => false,
    });
    if loosened != Some(true) {
        return;
    }
    let elsewhere = switched_off_elsewhere(state);
    let mut memory = memory();
    let Some(kept) = memory.get_mut(state) else { return };
    // The app may have switched while the others were asked.
    if kept.on != Some(true) || file_on() != Some(false) {
        return;
    }
    if elsewhere {
        kept.on = Some(false);
        kept.switched_off = true;
    } else {
        note(kept, true, Vec::new());
        // A failed write is tried again at the next look.
        let _ = crate::config::set_flag(config, KEY, Some(true));
    }
}

/// Several cores share config.toml: whether the app switched the blocker off on another one.
fn switched_off_elsewhere(state: &Path) -> bool {
    let sessions = state.parent().and_then(|dir| std::fs::read_dir(dir).ok());
    let mut left = CORES;
    for other in sessions.into_iter().flatten().flatten().map(|entry| entry.path()) {
        if left == 0 {
            break;
        }
        if other == state || !other.is_dir() {
            continue;
        }
        let socket = crate::paths::Paths::default_socket(&other);
        match crate::client::ask_at(socket, "extensions.current", json!({}), CONNECT, ASK) {
            Ok(reply) if reply["switched_off"] == true => return true,
            // No core there.
            Err(why) if why.starts_with(crate::client::UNREACHED) => {}
            _ => left -= 1,
        }
    }
    false
}

pub fn current(state: &Path, config: &Path) -> Current {
    look(state, config);
    let kept = with(state, |kept| (kept.on, kept.switched_off));
    let (on, switched_off) = kept.unwrap_or_default();
    Current { on: on.unwrap_or_else(|| launch::on(config)), switched_off }
}

/// The app's own change of the switch, which also answers what was changed outside.
pub fn switch(state: &Path, config: &Path, core: &str, on: bool) -> Result<(), String> {
    arm(state, config, core, None)?;
    let mut memory = memory();
    crate::config::set_flag(config, KEY, on.then_some(true))
        .map_err(|why| format!("config.toml could not be written: {why}"))?;
    if let Some(kept) = memory.get_mut(state) {
        kept.on = Some(on);
        kept.switched_off = !on;
        kept.changed = None;
    }
    Ok(())
}

pub fn watch(
    state: &Path,
    config: &Path,
    core: &str,
    last: Option<Value>,
    seen: Option<&str>,
) -> Result<Watched, String> {
    arm(state, config, core, last)?;
    look(state, config);
    let now = with(state, |kept| Last {
        core: core.to_owned(),
        state: place_of(state),
        on: kept.on,
        entries: kept
            .list
            .as_ref()
            .map(|(store, _)| store.entries.iter().map(|(key, entry)| (key.clone(), compared(entry))).collect()),
    });
    let now = now.map(|last| json!(last)).unwrap_or_default();
    let hash = Sha256::digest(now.to_string().as_bytes());
    let hash: String = hash.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    let last = (seen != Some(hash.as_str())).then_some(now);
    Ok(Watched { seen: hash, last, changed: changed(state) })
}
