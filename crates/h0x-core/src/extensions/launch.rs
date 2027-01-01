//! With `extension_hold` on, a start of Claude Code keeps every skill, plugin and MCP server that is
//! not allowed switched off in that session, by what this launch's `--settings` holds.

use super::decisions::{self, Loaded, Reason, Verdict};
use super::digest::{self, Digest};
use super::{Agent, Item, Kind, Looked, Names, Places, Seen, agents, codex, place_of, project};
use crate::shim::{
    ANCHORED, TOO_LONG, add_once, anchored_at_the_file, fits_command_line, last_settings, put_settings,
    without_controls,
};
use serde_json::{Map, Value, json};
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a start reads items before it goes on without the rest.
pub const LOOK_LIMIT: Duration = Duration::from_secs(5);
/// The oldest Claude Code that knows the settings used here.
const HOLD_SINCE: [u32; 3] = [2, 1, 129];
const NAMES_SHOWN: usize = 5;
const NAME_LENGTH: usize = 60;
// Codex says these too, so they name no kind.
const UNREAD: &str = "Hyper-0x: your blocker list could not be read, so everything it checks is off. Open Settings, \
                      0x Modes.";
const NOT_MADE: &str = "Hyper-0x: your blocker list has not been made yet, so everything it checks is off. Open \
                        Settings, 0x Modes.";

/// A config that can't be loaded counts as on.
pub fn on(config: &Path) -> bool {
    !matches!(crate::config::load(config), Ok(c) if c.extension_hold != Some(true))
}

/// Where this launch looks, from the environment and the person's own arguments.
pub fn places(args: &[OsString]) -> Option<Places> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    Some(places_from(
        args,
        super::home()?,
        var("CLAUDE_CONFIG_DIR"),
        var("CLAUDE_CODE_PLUGIN_CACHE_DIR"),
        std::env::current_dir().ok()?,
    ))
}

pub fn places_from(
    args: &[OsString],
    home: PathBuf,
    config_dir: Option<PathBuf>,
    plugin_root: Option<PathBuf>,
    cwd: PathBuf,
) -> Places {
    let given = |flag, variadic| values(args, flag, variadic).into_iter().map(|v| v.1).filter(|v| !v.is_empty());
    Places {
        home,
        config_dir: config_dir.map(|dir| cwd.join(dir)),
        plugin_root: plugin_root.map(|dir| cwd.join(dir)),
        add_dirs: given("--add-dir", true).map(PathBuf::from).collect(),
        plugin_dirs: given("--plugin-dir", false).map(PathBuf::from).collect(),
        mcp_configs: given("--mcp-config", true).map(|v| v.to_string_lossy().into_owned()).collect(),
        cwd,
    }
}

/// Each value `flag` has before `--`, with the words that give it. A flag that takes one value and
/// has none comes with an empty one.
fn values(args: &[OsString], flag: &str, variadic: bool) -> Vec<(Range<usize>, OsString)> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut values = Vec::new();
    let mut i = 0;
    while i < end {
        let word = args[i].as_encoded_bytes();
        if word == flag.as_bytes() {
            let at = i;
            i += 1;
            if variadic {
                while i < end && !args[i].as_encoded_bytes().starts_with(b"-") {
                    values.push((at..i + 1, args[i].clone()));
                    i += 1;
                }
            } else if i < end {
                values.push((at..i + 1, args[i].clone()));
                i += 1;
            } else {
                values.push((at..i, OsString::new()));
            }
            continue;
        }
        if let Some(value) = word.strip_prefix(flag.as_bytes()).and_then(|w| w.strip_prefix(b"=")) {
            // SAFETY: the bytes are cut right after an ASCII `=`.
            let value = unsafe { OsStr::from_encoded_bytes_unchecked(value) };
            values.push((i..i + 1, value.to_os_string()));
        }
        i += 1;
    }
    values
}

fn worktree(args: &[OsString]) -> bool {
    let words = args.iter().take_while(|a| *a != "--").map(|a| a.as_encoded_bytes());
    words.into_iter().any(|w| {
        // `-w`, `-wname`, and behind Claude Code's short flags that take no value.
        let short = w.strip_prefix(b"-").is_some_and(|rest| {
            rest.iter().position(|c| *c == b'w').is_some_and(|at| rest[..at].iter().all(|c| b"pcdvh".contains(c)))
        });
        short || w == b"--worktree" || w.starts_with(b"--worktree=")
    })
}

/// Whether this start has to run without the project's settings: they are on hold, or it makes a
/// worktree, whose files can't be looked at before.
pub fn leaves_project(args: &[OsString], seen: &Seen) -> bool {
    let held =
        |l: &Looked| l.item.kind == Kind::Project && l.item.agent() != Agent::Codex && l.verdict != Verdict::Allowed;
    (worktree(args) || seen.items.iter().any(held))
        && values(args, "--setting-sources", false)
            .pop()
            .is_none_or(|(_, v)| v.to_string_lossy().split(',').any(|s| matches!(s.trim(), "project" | "local")))
}

/// Takes the project's settings out of the sources and gives its folder as an added one, at `at`.
fn leave_project(args: &mut Vec<OsString>, at: usize, places: &Places) -> Result<(), &'static str> {
    let mut ours = vec![OsString::from("--add-dir"), codex::plain(&places.cwd).into()];
    let theirs = values(args, "--setting-sources", false);
    match theirs.last() {
        None => ours.extend(["--setting-sources".into(), "user".into()]),
        Some((words, value)) => {
            let value = value.to_string_lossy();
            let left: Vec<&str> =
                value.split(',').map(str::trim).filter(|s| !matches!(*s, "project" | "local")).collect();
            if left.is_empty() {
                return Err("your own --setting-sources names only the project's settings");
            }
            if words.len() == 1 {
                ours.push(format!("--setting-sources={}", left.join(",")).into());
            } else {
                ours.extend(["--setting-sources".into(), left.join(",").into()]);
            }
        }
    }
    // Theirs is taken out: a word before it would be one more folder to `--add-dir`.
    for (words, _) in theirs.into_iter().rev() {
        args.drain(words);
    }
    args.splice(at..at, ours);
    Ok(())
}

/// What to switch off: the names of every item that is not allowed.
pub fn off(seen: &Seen) -> Names {
    let mut off = Names::default();
    for looked in seen.items.iter().filter(|l| l.verdict != Verdict::Allowed) {
        off.skills.extend_from_slice(&looked.item.names.skills);
        off.plugins.extend_from_slice(&looked.item.names.plugins);
        off.servers.extend_from_slice(&looked.item.names.servers);
        off.agents.extend_from_slice(&looked.item.names.agents);
    }
    off
}

type HeldItem<'a> = (&'a Item, &'a Result<Digest, String>, Reason);

/// Save what is on hold now, and the lines that tell the person what is off.
pub fn record(state: &Path, seen: &Seen, now: u64) -> Option<String> {
    let store = match &seen.loaded {
        Loaded::Broken(_) => return Some(UNREAD.into()),
        Loaded::Missing => return Some(NOT_MADE.into()),
        Loaded::Ready(store) => store,
    };
    let (mut held, mut back, mut late) = (Vec::new(), Vec::new(), Vec::new());
    // Projects that another folder decides, with other contents than their entry records.
    let mut moved = Vec::new();
    // Allowed entries that another agent turns out to load too.
    let mut wider = Vec::new();
    for looked in &seen.items {
        // Nothing to decide, so not put on hold.
        if matches!(&looked.digest, Err(why) if why == digest::LATE) {
            late.push(&looked.item);
            continue;
        }
        match looked.verdict {
            Verdict::Held(reason) => held.push((&looked.item, &looked.digest, reason)),
            verdict => {
                let key = looked.item.key();
                let Some(entry) = store.entries.get(&key) else { continue };
                if verdict == Verdict::Allowed && entry.agent.with(looked.item.agent()) != entry.agent {
                    wider.push((key.clone(), looked.item.agent()));
                }
                let now_is = looked.digest.as_ref().ok().map(|d| &d.value);
                // Its own allowed contents are back; another folder's leave the hold.
                if verdict == Verdict::Allowed && entry.allowed.as_ref() == now_is {
                    if entry.held.is_some() {
                        back.push(key);
                    }
                } else if looked.item.kind == Kind::Project && now_is.is_some() {
                    let recorded = entry.held.as_ref().map_or(entry.allowed.as_ref(), |h| h.digest.as_ref());
                    if recorded != now_is {
                        moved.push((&looked.item, &looked.digest));
                    }
                }
            }
        }
    }
    let allowed: Vec<&Item> = seen.items.iter().filter(|l| l.verdict == Verdict::Allowed).map(|l| &l.item).collect();
    let mut said = None;
    // Silent, and only when there is something new to record.
    if !moved.is_empty() {
        let _ = decisions::follow(state, &moved, now);
    }
    if !held.is_empty() || !back.is_empty() {
        said = match decisions::hold(state, &held, &back, now) {
            Ok(new) => {
                // Written only when a start saves anyway. Only the label: a failure costs nothing.
                if !wider.is_empty() {
                    let _ = decisions::add_agents(state, &wider);
                }
                held.retain(|(item, ..)| new.contains(&item.key()));
                held_line(&held, &allowed, "")
            }
            Err(why) => held_line(&held, &allowed, &format!(" (this could not be saved: {})", without_controls(&why))),
        };
    }
    let lines: Vec<String> = said.into_iter().chain(late_line(&late)).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// An item as a line names it.
fn called(item: &Item) -> String {
    let kind = match item.kind {
        Kind::Skill => "skill",
        Kind::Plugin => "plugin",
        Kind::Mcp => "MCP server",
        Kind::Agent => "agent",
        Kind::Project => "project settings",
    };
    let name: String = without_controls(&item.name).chars().take(NAME_LENGTH).collect();
    format!("{kind} \"{name}\"")
}

fn late_line(late: &[&Item]) -> Option<String> {
    if late.is_empty() {
        return None;
    }
    let mut names = late.iter().take(NAMES_SHOWN).map(|item| called(item)).collect::<Vec<_>>().join(", ");
    if late.len() > NAMES_SHOWN {
        names += &format!(" and {} more", late.len() - NAMES_SHOWN);
    }
    let agent = if late[0].names.codex.is_some() { "Codex" } else { "Claude" };
    Some(format!("Hyper-0x: not checked in time, so off in this session: {names}. Start {agent} again to check them."))
}

fn held_line(held: &[HeldItem], allowed: &[&Item], tail: &str) -> Option<String> {
    if held.is_empty() {
        return None;
    }
    let mut names: Vec<String> = held
        .iter()
        .take(NAMES_SHOWN)
        .map(|(item, _, reason)| {
            let why = match reason {
                Reason::New => "new",
                Reason::Changed => "changed",
                Reason::Flagged => "looks dangerous",
                Reason::Unchecked => "couldn't be checked",
                Reason::Tool => "a tool is not allowed",
            };
            // Switching a name off takes every skill of that name with it.
            let shared = allowed.iter().any(|other| {
                other.names.skills.iter().any(|n| item.names.skills.contains(n))
                    || other.names.agents.iter().any(|n| n != agents::ALL && item.names.agents.contains(n))
                    || codex::same_server(other, item)
            });
            let also = if shared { "; your allowed one of that name is off too" } else { "" };
            format!("{} ({why}{also})", called(item))
        })
        .collect();
    if held.len() > NAMES_SHOWN {
        names.push(format!("and {} more", held.len() - NAMES_SHOWN));
    }
    Some(format!("Hyper-0x: on hold until you allow them in Settings, 0x Modes: {}{tail}.", names.join(", ")))
}

/// Whether this machine has MCP servers set by its administrator: Claude then uses only those.
pub fn managed_mcp() -> bool {
    let dir = if cfg!(windows) {
        r"C:\Program Files\ClaudeCode"
    } else if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode"
    } else {
        "/etc/claude-code"
    };
    Path::new(dir).join("managed-mcp.json").exists()
}

/// Change `args` so that nothing on hold or blocked is loaded. Ok has the lines to show; Err has the
/// line that says why Claude must not be started, and leaves `args` as they were.
pub fn apply(
    args: &mut Vec<OsString>,
    places: &Places,
    seen: &Seen,
    real: &Path,
    state: &Path,
    managed: bool,
    version: impl FnOnce() -> Option<[u32; 3]>,
) -> Result<Vec<String>, String> {
    if let Some(line) = main_agent_refused(args, places, seen) {
        return Err(line);
    }
    switch(args, places, seen, real, state, managed, version).map_err(|reason| {
        let count = seen.items.iter().filter(|l| l.verdict != Verdict::Allowed).count().max(1);
        let allow = if leaves_project(args, seen) { " Allow them in Settings, 0x Modes." } else { "" };
        format!(
            "Hyper-0x: Claude Code was not started: {count} skills, agents, plugins or MCP servers are on hold and could \
             not be switched off ({reason}).{allow}"
        )
    })
}

/// A deny rule does not stop the agent Claude Code starts as, so one that may not run ends the start.
/// A project's settings file is not read for this.
fn main_agent_refused(args: &[OsString], places: &Places, seen: &Seen) -> Option<String> {
    let mut names: Vec<String> =
        values(args, "--agent", false).into_iter().map(|(_, v)| v.to_string_lossy().into_owned()).collect();
    let mut said = "--agent";
    if names.is_empty() {
        let named = |settings: &Map<String, Value>| settings.get("agent")?.as_str().map(str::to_owned);
        let given = last_settings(args).ok().and_then(|(_, settings)| named(&settings));
        said = "your --settings";
        names = given
            .or_else(|| {
                said = "your settings.json";
                let bytes = std::fs::read(places.claude().join("settings.json")).ok()?;
                named(&serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).ok()?)
            })
            .into_iter()
            .collect();
    }
    names.iter().filter(|name| !name.is_empty()).find_map(|name| {
        let shown: String = without_controls(name).chars().take(NAME_LENGTH).collect();
        if unsearched(seen).is_some() {
            return Some(format!(
                "Hyper-0x: Claude Code was not started: {said} starts it as the agent \"{shown}\", and not all agent \
                 files could be looked at (folders too deep or too many)."
            ));
        }
        // A file whose name can't be read may be the one that is meant.
        let held = seen.items.iter().find(|l| {
            l.verdict != Verdict::Allowed
                && l.item.kind == Kind::Agent
                && (l.item.name == *name || l.item.names.agents.iter().any(|rule| rule == agents::ALL))
        })?;
        let state = if held.verdict == Verdict::Blocked { "blocked" } else { "on hold" };
        let unread = if held.item.names.agents.iter().any(|rule| rule == agents::ALL) {
            " and whose name can't be read"
        } else {
            ""
        };
        Some(format!(
            "Hyper-0x: Claude Code was not started: {said} starts it as the agent \"{shown}\", and {} is \
             {state}{unread}. Only you can allow it, in Settings, 0x Modes.",
            called(&held.item)
        ))
    })
}

fn unsearched(seen: &Seen) -> Option<&String> {
    seen.notes.iter().find(|note| note.starts_with(agents::UNSEARCHED))
}

fn switch(
    args: &mut Vec<OsString>,
    places: &Places,
    seen: &Seen,
    real: &Path,
    state: &Path,
    managed: bool,
    version: impl FnOnce() -> Option<[u32; 3]>,
) -> Result<Vec<String>, &'static str> {
    let mut off = off(seen);
    if unsearched(seen).is_some() {
        off.agents.push(agents::ALL.to_owned());
    }
    let project_out = leaves_project(args, seen);
    if (off != Names::default() || project_out) && version().is_some_and(|v| v < HOLD_SINCE) {
        return Err("Claude Code is older than 2.1.129, please update");
    }
    let mut new = args.clone();
    let mut lines = Vec::new();

    // A plugin from a file or an address can't be relied on to be switched off by name.
    let mut out = Vec::new();
    let mut left = Vec::new();
    for (words, value) in values(args, "--plugin-dir", false) {
        let path = places.cwd.join(value);
        if path.is_file() && !allowed_plugin(seen, &path) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            left.push(format!("\"{}\"", without_controls(&name)));
            out.push(words);
        }
    }
    let urls = values(args, "--plugin-url", false);
    if !urls.is_empty() {
        left.push(format!("{} from --plugin-url", urls.len()));
        out.extend(urls.into_iter().map(|(words, _)| words));
    }
    if !left.is_empty() {
        let mut i = 0;
        new.retain(|_| {
            let keep = !out.iter().any(|words| words.contains(&i));
            i += 1;
            keep
        });
        lines.push(format!(
            "Hyper-0x: plugins that are not allowed were left out of this session: {}.",
            left.join(", ")
        ));
    }

    let unnamed: Vec<String> = seen
        .items
        .iter()
        .filter(|l| l.verdict != Verdict::Allowed && l.item.names.agents.iter().any(|rule| rule == agents::ALL))
        .map(|l| called(&l.item))
        .collect();
    if let Some(first) = unnamed.first() {
        let more = if unnamed.len() > 1 { format!(" and {} more", unnamed.len() - 1) } else { String::new() };
        lines.push(format!(
            "Hyper-0x: all subagents are off in this session: the name of {first}{more} can't be read, so it can't \
             be switched off alone. Allow or remove the file (Settings, 0x Modes)."
        ));
    }

    if let Some(note) = unsearched(seen) {
        lines.push(format!("Hyper-0x: all subagents are off in this session: {}", without_controls(note)));
    }

    // After a leading `--settings` and its value.
    let after = |new: &[OsString]| if new.first().is_some_and(|a| a == "--settings") { new.len().min(2) } else { 0 };
    if project_out {
        let at = after(&new);
        leave_project(&mut new, at, places)?;
        lines.push(if worktree(args) {
            "Hyper-0x: this project's settings, skills, agents, commands and servers are left out of this session, \
             because the files of a worktree that Claude makes can't be checked before. Start Claude inside that \
             worktree's folder to use them."
                .into()
        } else {
            "Hyper-0x: this project's settings are on hold, and its skills, agents, commands and servers are off with \
             them. Allow them in Settings, 0x Modes."
                .into()
        });
    }

    let end = new.iter().position(|a| a == "--").unwrap_or(new.len());
    let strict = seen.servers_unknown && !managed && !new[..end].iter().any(|a| a == "--strict-mcp-config");
    if strict {
        let at = after(&new);
        new.insert(at, "--strict-mcp-config".into());
        let note = seen.notes.iter().find(|n| n.ends_with("MCP servers are unknown."));
        let note = note.map_or_else(|| "a file with MCP servers couldn't be read.".into(), |n| without_controls(n));
        lines.push(format!("Hyper-0x: MCP servers are off in this session: {note}"));
    }

    let rules = if project_out { project::rules(places) } else { Default::default() };
    if off != Names::default() || rules.iter().any(|(_, list)| !list.is_empty()) {
        let (spot, mut settings) = last_settings(&new)?;
        if !spot.inline && settings.values().any(anchored_at_the_file) {
            return Err(ANCHORED);
        }
        merge(&mut settings, off);
        keep_rules(&mut settings, rules);
        put_settings(&mut new, &spot, &Value::Object(settings).to_string(), real, state, true)?;
    }
    if (strict || project_out) && cfg!(windows) && !fits_command_line(real, &new) {
        return Err(TOO_LONG);
    }
    *args = new;
    Ok(lines)
}

fn allowed_plugin(seen: &Seen, path: &Path) -> bool {
    let place = place_of(path);
    seen.items.iter().any(|l| l.verdict == Verdict::Allowed && l.item.kind == Kind::Plugin && l.item.place == place)
}

/// The `permissions` rules of the settings that were left out.
fn keep_rules(settings: &mut Map<String, Value>, rules: [(&str, Vec<Value>); 2]) {
    for (kind, rules) in rules.into_iter().filter(|(_, rules)| !rules.is_empty()) {
        let permissions = settings.entry("permissions").or_insert_with(|| json!({}));
        if !permissions.is_object() {
            *permissions = json!({});
        }
        let list = &mut permissions[kind];
        if !list.is_array() {
            *list = json!([]);
        }
        if let Some(list) = list.as_array_mut() {
            for rule in rules {
                add_once(list, &rule);
            }
        }
    }
}

/// Over the person's own keys; a value of theirs of another shape is replaced.
fn merge(settings: &mut Map<String, Value>, off: Names) {
    for (key, names, value) in
        [("skillOverrides", off.skills, json!("off")), ("enabledPlugins", off.plugins, json!(false))]
    {
        if names.is_empty() {
            continue;
        }
        let map = settings.entry(key).or_insert_with(|| json!({}));
        if !map.is_object() {
            *map = json!({});
        }
        for name in names {
            map[name] = value.clone();
        }
    }
    if !off.agents.is_empty() {
        let permissions = settings.entry("permissions").or_insert_with(|| json!({}));
        if !permissions.is_object() {
            *permissions = json!({});
        }
        let deny = &mut permissions["deny"];
        if !deny.is_array() {
            *deny = json!([]);
        }
        if let Some(list) = deny.as_array_mut() {
            for rule in off.agents {
                add_once(list, &Value::String(rule));
            }
        }
    }
    if off.servers.is_empty() {
        return;
    }
    let denied = settings.entry("deniedMcpServers").or_insert_with(|| json!([]));
    if !denied.is_array() {
        *denied = json!([]);
    }
    if let Some(list) = denied.as_array_mut() {
        for server in &off.servers {
            add_once(list, server);
        }
    }
}
