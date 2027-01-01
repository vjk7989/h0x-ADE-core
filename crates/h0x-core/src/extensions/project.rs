//! The parts of a project's own settings that start something, for Claude Code and Codex: one item for
//! each start folder. Its fingerprint is of those parts and of the project files their commands name.

use super::decisions::{Entry, Reason, Store, Verdict};
use super::plugins::read_start;
use super::{Found, Item, Kind, Names, Places, Source, codex, digest, mcp, place_of, skills};
use crate::bridge::redact;
use crate::shim::{anchored_at_the_file, without_controls};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_BYTES: u64 = 4 << 20;
const MAX_LINES: usize = 20;
const LINE_CHARS: usize = 200;

/// Adds the item of the start folder `places.cwd`, if its settings start something.
pub(super) fn find(places: &Places, found: &mut Found) {
    found.items.extend(item(places));
}

/// For the first check: every project Claude Code or Codex knows.
pub(super) fn known(places: &Places, found: &mut Found) {
    let mut folders = BTreeSet::new();
    let claude = read(&places.claude_json()).ok().flatten().and_then(|bytes| json_object(&bytes));
    if let Some(projects) = claude.as_ref().and_then(|c| c.get("projects")).and_then(Value::as_object) {
        folders.extend(projects.keys().cloned());
    }
    let own = codex_config(places);
    if let Some(projects) = own.as_ref().and_then(|t| t.get("projects")).and_then(toml::Value::as_table) {
        folders.extend(projects.keys().cloned());
    }
    for folder in folders {
        find(&Places { cwd: folder.into(), ..places.clone() }, found);
    }
}

fn codex_home(places: &Places) -> PathBuf {
    let set = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty());
    set.map_or_else(|| places.home.join(".codex"), |dir| places.cwd.join(dir))
}

fn codex_config(places: &Places) -> Option<toml::Table> {
    let bytes = read(&codex_home(places).join("config.toml")).ok().flatten()?;
    String::from_utf8(bytes).ok()?.parse().ok()
}

/// The start folder, unless it is the home folder: what is there is the person's own.
fn start_folder(places: &Places) -> Option<PathBuf> {
    let start = codex::plain(&places.cwd);
    (place_of(&start) != place_of(&places.home)).then_some(start)
}

/// The main checkout of the repository `folder` is in.
fn repo_root(folder: &Path) -> Option<PathBuf> {
    let top = folder.ancestors().find(|dir| dir.join(".git").exists())?;
    Some(skills::main_root(top).unwrap_or_else(|| top.to_path_buf()))
}

/// Claude Code's settings files of a start in `start`, each with the name it has in the item.
fn claude_files(places: &Places, start: &Path) -> Vec<(String, PathBuf)> {
    let mut files: Vec<(&str, PathBuf)> =
        ["settings.json", "settings.local.json"].map(|name| (name, start.join(".claude").join(name))).into();
    // The main checkout's local settings count in a subfolder and in a linked worktree too.
    if let Some(root) = repo_root(start).filter(|root| place_of(root) != place_of(start)) {
        files.push(("settings.local.json", root.join(".claude").join("settings.local.json")));
    }
    let own = place_of(&places.claude());
    files.retain(|(_, path)| path.parent().is_some_and(|dir| place_of(dir) != own));
    files.into_iter().map(|(name, path)| (format!(".claude/{name}"), path)).collect()
}

fn codex_files(places: &Places, start: &Path) -> Vec<(String, PathBuf)> {
    let own = place_of(&codex_home(places));
    let folders = codex::project_folders(start, codex_config(places).as_ref());
    let mut files = Vec::new();
    for dir in &folders {
        if place_of(&dir.join(".codex")) == own {
            continue;
        }
        let below = folders.first().and_then(|top| dir.strip_prefix(top).ok()).unwrap_or(dir);
        for name in ["config.toml", "hooks.json"] {
            let label = below.join(".codex").join(name).to_string_lossy().replace('\\', "/");
            files.push((label, dir.join(".codex").join(name)));
        }
    }
    files
}

/// Err for a file that is there and can't be used.
fn read(path: &Path) -> Result<Option<Vec<u8>>, ()> {
    match read_start(path, MAX_BYTES + 1) {
        Ok(bytes) if bytes.len() as u64 <= MAX_BYTES => Ok(Some(bytes)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        _ => Err(()),
    }
}

fn json_object(bytes: &[u8]) -> Option<Map<String, Value>> {
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()
}

fn toml_object(bytes: &[u8]) -> Option<Map<String, Value>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let table = text.strip_prefix('\u{feff}').unwrap_or(text).parse::<toml::Table>().ok()?;
    serde_json::to_value(table).ok()?.as_object().cloned()
}

fn names_command(key: &str, value: &Value) -> bool {
    ["Helper", "Refresh", "Export", "Command"].iter().any(|end| key.ends_with(end)) || value.get("command").is_some()
}

/// Whether an `env` name changes what is started, or where it talks to.
fn changes_start(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["PATH", "BASH_ENV", "ENV", "SHELL", "EDITOR", "VISUAL", "PAGER"].contains(&name.as_str())
        || ["LD_", "DYLD_", "GIT_", "NODE_", "PYTHON", "CLAUDE_CODE_SHELL"].iter().any(|s| name.starts_with(s))
        || ["_COMMAND", "_OPTIONS", "_OPTS", "PROXY", "_BASE_URL", "_CERTS"].iter().any(|e| name.ends_with(e))
}

fn claude_parts(mut settings: Map<String, Value>) -> Map<String, Value> {
    if let Some(env) = settings.get_mut("env").and_then(Value::as_object_mut) {
        env.retain(|name, _| changes_start(name));
    }
    settings.retain(|key, value| match key.as_str() {
        "hooks" | "statusLine" | "subagentStatusLine" | "fileSuggestion" | "agent" => true,
        "env" => value.as_object().is_some_and(|env| !env.is_empty()),
        _ => names_command(key, value),
    });
    settings
}

fn codex_parts(mut config: Map<String, Value>) -> Map<String, Value> {
    config.retain(|key, value| {
        matches!(key.as_str(), "hooks" | "notify" | "mcp_servers" | "model_providers" | "shell_environment_policy")
            || names_command(key, value)
    });
    config
}

/// Every `command` in `value`, with its `args`.
fn commands_in(value: &Value, commands: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(command) = map.get("command").and_then(Value::as_str) {
                let args = map.get("args").and_then(Value::as_array).into_iter().flatten();
                let words: Vec<&str> = std::iter::once(command).chain(args.filter_map(Value::as_str)).collect();
                commands.push(words.join(" "));
            }
            map.values().for_each(|value| commands_in(value, commands));
        }
        Value::Array(list) => list.iter().for_each(|value| commands_in(value, commands)),
        _ => {}
    }
}

/// What one key of a file does, in plain lines; its commands are added to `commands`.
fn told(file: &str, key: &str, value: &Value, lines: &mut Vec<String>, commands: &mut Vec<String>) {
    let names = |value: &Value| {
        value.as_object().into_iter().flat_map(Map::keys).map(String::as_str).collect::<Vec<_>>().join(", ")
    };
    match key {
        // Names only, never values.
        "env" => lines.push(format!("{file}: env sets {}", names(value))),
        "agent" => lines.push(format!("{file}: agent starts as {}", value.as_str().unwrap_or("another agent"))),
        "shell_environment_policy" | "model_providers" => lines.push(format!("{file}: {key} sets {}", names(value))),
        "hooks" | "mcp_servers" if value.is_object() => {
            for (name, value) in value.as_object().into_iter().flatten() {
                run(file, &format!("{key} {name}"), value, lines, commands);
            }
        }
        _ => run(file, key, value, lines, commands),
    }
}

fn run(file: &str, what: &str, value: &Value, lines: &mut Vec<String>, commands: &mut Vec<String>) {
    let mut own = Vec::new();
    match value {
        Value::String(command) => own.push(command.clone()),
        // Codex's `notify` is a program and its arguments.
        Value::Array(words) if words.iter().all(Value::is_string) => {
            // A word with a blank in it stays one word for the shell.
            let quoted = words.iter().filter_map(Value::as_str).map(|word| match word.contains(char::is_whitespace) {
                true if word.contains('"') => format!("'{word}'"),
                true => format!(r#""{word}""#),
                false => word.to_owned(),
            });
            own.push(quoted.collect::<Vec<_>>().join(" "));
        }
        _ => commands_in(value, &mut own),
    }
    if own.is_empty() {
        lines.push(format!("{file}: {what} is set"));
    }
    lines.extend(own.iter().map(|command| format!("{file}: {what} runs {command}")));
    commands.append(&mut own);
}

fn item(places: &Places) -> Option<Item> {
    let start = start_folder(places)?;
    let mut parts: Vec<(String, Map<String, Value>)> = Vec::new();
    let mut damaged = None;
    let (mut claude, mut codex_has) = (false, false);
    let files = claude_files(places, &start).into_iter().map(|f| (f, false));
    let files = files.chain(codex_files(places, &start).into_iter().map(|f| (f, true)));
    for ((label, path), of_codex) in files {
        let object = match read(&path) {
            Ok(None) => continue,
            Ok(Some(bytes)) if of_codex && label.ends_with(".toml") => toml_object(&bytes).map(codex_parts),
            Ok(Some(bytes)) if of_codex => {
                json_object(&bytes).map(|all| all.into_iter().filter(|(_, v)| v != &json!({})).collect())
            }
            Ok(Some(bytes)) => json_object(&bytes).map(claude_parts),
            Err(()) => None,
        };
        let has = object.as_ref().is_none_or(|object| !object.is_empty());
        claude |= has && !of_codex;
        codex_has |= has && of_codex;
        match object {
            None => damaged = Some(path),
            Some(object) if !object.is_empty() => parts.push((label, object)),
            Some(_) => {}
        }
    }
    parts.dedup();
    if parts.is_empty() && damaged.is_none() {
        return None;
    }

    let (mut lines, mut commands) = (Vec::new(), Vec::new());
    for (file, object) in &parts {
        for (key, value) in object {
            told(file, key, value, &mut lines, &mut commands);
        }
    }
    let more = lines.len().saturating_sub(MAX_LINES);
    lines.truncate(MAX_LINES - usize::from(more > 0));
    // The app allows from its notice only what is shown in full, so a cut has to show.
    let cut = |line: String| match line.char_indices().nth(LINE_CHARS) {
        Some(_) => line.chars().take(LINE_CHARS - 1).chain(['\u{2026}']).collect(),
        None => line,
    };
    let mut lines: Vec<String> = lines.iter().map(|line| cut(redact(&without_controls(line)))).collect();
    if more > 0 {
        lines.push(format!("and {} more", more + 1));
    }

    let root = repo_root(&start);
    let native = |path: &Path| {
        let text = codex::plain(path).to_string_lossy().into_owned();
        if cfg!(windows) { text.replace('/', "\\") } else { text }
    };
    let mut folders = vec![native(&start)];
    folders.extend(root.as_deref().map(native).filter(|root| *root != folders[0]));
    let codex = codex_has.then_some(codex::Loads { only: !claude, off: codex::Off::Project(folders), unread: None });
    let names = Names { codex, ..Names::default() };

    let source = if let Some(path) = damaged {
        Source::Unread(format!("{} is damaged or can't be read.", path.display()))
    } else {
        let text = json!({"parts": parts, "lines": lines, "commands": commands}).to_string();
        if commands.is_empty() {
            Source::Text { text, files: Vec::new() }
        } else {
            // Each by itself: a `cd` in one does not move the next.
            let entries = commands.iter().map(|command| {
                let line = command.replace("${CLAUDE_PROJECT_DIR}", ".").replace("$CLAUDE_PROJECT_DIR", ".");
                Map::from_iter([("command".to_owned(), json!("sh")), ("args".to_owned(), json!(["-c", line]))])
            });
            let mut lookup = mcp::Lookup::ask_each(&places.home, &start, entries.collect());
            // Files of this folder, or of its repository, are part of the fingerprint.
            let top = start.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(&start);
            lookup.start = Some(place_of(top));
            Source::Waiting(mcp::Waiting { text, lookup, fixed: true })
        }
    };
    let name = start.file_name().unwrap_or_default().to_string_lossy().into_owned();
    Some(Item { kind: Kind::Project, name, place: place_of(&start), project: true, names, source })
}

/// The item's source once its files are known: their contents go into the text by their names below
/// `root`, so that another worktree with the same contents has the same fingerprint. None if late.
pub(super) fn sealed(text: &str, files: Vec<PathBuf>, root: &str, deadline: Instant) -> Option<Source> {
    let mut named = Map::new();
    for file in files {
        let place = place_of(&file);
        let Some(name) = place.strip_prefix(root).and_then(|rest| rest.strip_prefix('/')) else { continue };
        let source = if file.is_dir() { Source::Folder(file) } else { Source::File(file) };
        match digest::of_until(&source, Some(deadline)) {
            Ok(digest) => {
                named.insert(name.to_owned(), digest.value.into());
            }
            Err(why) if why == digest::LATE => return None,
            Err(why) => return Some(Source::Unread(format!("{name}: {why}"))),
        }
    }
    let mut all: Value = serde_json::from_str(text).unwrap_or_default();
    all["files"] = named.into();
    Some(Source::Text { text: all.to_string(), files: Vec::new() })
}

/// The plain lines of the item: what would start, and from which file.
pub(super) fn lines(source: &Source) -> Vec<String> {
    listed(source, "lines")
}

/// Every command of the item, as the files have it.
pub(super) fn commands(source: &Source) -> Vec<String> {
    listed(source, "commands")
}

fn listed(source: &Source, what: &str) -> Vec<String> {
    let text = match source {
        Source::Text { text, .. } | Source::Waiting(mcp::Waiting { text, .. }) => text,
        _ => return Vec::new(),
    };
    let all: Value = serde_json::from_str(text).unwrap_or_default();
    all[what].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// What another folder of the same repository decided about these contents: a worktree is not asked
/// about again, and what is blocked there is blocked here.
pub(super) fn sibling<'a>(store: &'a Store, kind: Kind, place: &str, digest: &str) -> Option<(Verdict, &'a str)> {
    if kind != Kind::Project {
        return None;
    }
    let repo = |place: &str| repo_root(Path::new(place)).map(|root| place_of(&root));
    let own = repo(place)?;
    let is = |version: Option<&String>| version.is_some_and(|v| v == digest);
    let held = |e: &Entry| e.held.as_ref().is_some_and(|h| is(h.digest.as_ref()));
    // The disk is asked last: a check does this for every project.
    let same: Vec<&Entry> = (store.entries.values())
        .filter(|e| e.kind == Kind::Project && e.place != place && (is(e.allowed.as_ref()) || held(e)))
        .filter(|e| repo(&e.place).as_ref() == Some(&own))
        .collect();
    if let Some(there) = same.iter().find(|e| e.blocked) {
        Some((Verdict::Blocked, &there.place))
    } else {
        let flagged = |e: &Entry| held(e) && e.held.as_ref().is_some_and(|h| h.reason == Reason::Flagged);
        let there = same.iter().find(|e| is(e.allowed.as_ref()) && !flagged(e))?;
        Some((Verdict::Allowed, &there.place))
    }
}

/// How a rule says "below `folder`" from anywhere.
fn from_top(folder: &Path) -> String {
    let mut top = place_of(folder).trim_start_matches('/').replacen(':', "", 1);
    // Claude Code writes a drive as `//c/`.
    if cfg!(windows)
        && let Some(drive) = top.get_mut(..1)
    {
        drive.make_ascii_lowercase();
    }
    format!("(//{top}/")
}

/// The project's own `deny` and `ask` rules, handed on while its settings are left out.
pub(super) fn rules(places: &Places) -> [(&'static str, Vec<Value>); 2] {
    let mut rules = [("deny", Vec::new()), ("ask", Vec::new())];
    let Some(start) = start_folder(places) else { return rules };
    for (_, path) in claude_files(places, &start) {
        let Some(settings) = read(&path).ok().flatten().and_then(|bytes| json_object(&bytes)) else { continue };
        // `(/x)` is below the project; in our settings it has to say where that is. With the main
        // checkout's file it is not known which of the two folders is meant, so both are said.
        let mut tops = vec![from_top(&start)];
        if let Some(of) = path.parent().and_then(Path::parent).filter(|of| place_of(of) != place_of(&start)) {
            tops.push(from_top(of));
        }
        for (kind, list) in &mut rules {
            let theirs = settings.get("permissions").and_then(|p| p.get(*kind)).and_then(Value::as_array);
            for rule in theirs.into_iter().flatten().filter_map(Value::as_str) {
                if anchored_at_the_file(&Value::from(rule)) {
                    list.extend(tops.iter().map(|top| Value::from(rule.replacen("(/", top, 1))));
                } else {
                    list.push(rule.into());
                }
            }
        }
    }
    rules
}
