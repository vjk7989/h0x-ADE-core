//! The MCP servers Claude Code would load. No environment variable is read here, so that the
//! launcher and the hook get the same answer.

use super::project;
use super::{Found, Item, Kind, Names, Places, Source, place_of, project_folders};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

const MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Variables that make a program load code; their values are part of the fingerprint, as are those
/// that say where packages come from.
const LOADS_CODE: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONHOME",
    "PERL5OPT",
    "PERL5LIB",
    "RUBYOPT",
    "RUBYLIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "BASH_ENV",
    "ENV",
    "GIT_SSH_COMMAND",
    "PATH",
];

/// A server's files, and the start folder if they depend on it.
type Answer = (Vec<PathBuf>, Option<String>);

#[derive(Debug, Default)]
struct Slot {
    answer: Mutex<Option<Answer>>,
    came: Condvar,
}

/// The look-ups that are not answered yet. Each question has one thread however often it is asked, so
/// a share that never answers holds no more than that one in a core that runs for weeks.
static ASKED: Mutex<BTreeMap<String, Arc<Slot>>> = Mutex::new(BTreeMap::new());

/// A question in `ASKED`; it leaves when its thread is done, panics or never starts.
struct Open(String);

impl Drop for Open {
    fn drop(&mut self) {
        ASKED.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.0);
    }
}

/// A look for a server's files, on a thread of its own: a call on a share that does not answer can't
/// be broken off.
#[derive(Debug, Clone, Default)]
pub struct Lookup {
    slot: Arc<Slot>,
    /// The start folder that the place names, where it is not the one the files were looked for from.
    pub(super) start: Option<String>,
}

impl PartialEq for Lookup {
    fn eq(&self, other: &Lookup) -> bool {
        Arc::ptr_eq(&self.slot, &other.slot)
    }
}

impl Lookup {
    pub(super) fn ask(home: &Path, cwd: &Path, entry: &Map<String, Value>) -> Lookup {
        Lookup::ask_each(home, cwd, vec![entry.clone()])
    }

    /// One look-up for the files of several entries, each on its own.
    pub(super) fn ask_each(home: &Path, cwd: &Path, entries: Vec<Map<String, Value>>) -> Lookup {
        // All that the answer depends on.
        let words: Vec<_> = entries.iter().map(|e| (e.get("command"), e.get("args"), e.get("headersHelper"))).collect();
        let question = format!("{:?}", (home, cwd, words));
        let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = asked.get(&question) {
            return Lookup { slot: Arc::clone(slot), start: None };
        }
        let slot = Arc::<Slot>::default();
        asked.insert(question.clone(), Arc::clone(&slot));
        // The guard below locks it, also when no thread starts.
        drop(asked);
        let open = Open(question);
        let places = Places { home: home.to_path_buf(), cwd: cwd.to_path_buf(), ..Places::default() };
        let told = Arc::clone(&slot);
        // Without a thread there is no answer, which is late.
        let _ = std::thread::Builder::new().spawn(move || {
            let (mut all, mut from_cwd) = (BTreeSet::new(), false);
            for entry in &entries {
                let (files, here) = files(&places, &places.cwd, entry);
                all.extend(files);
                from_cwd |= here;
            }
            let answer = (all.into_iter().collect(), from_cwd.then(|| place_of(&places.cwd)));
            drop(open);
            *told.answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(answer);
            told.came.notify_all();
        });
        Lookup { slot, start: None }
    }

    /// None if it has not come by `deadline`.
    fn wait(&self, deadline: Instant) -> Option<Answer> {
        let answer = self.slot.answer.lock().unwrap_or_else(PoisonError::into_inner);
        let left = deadline.saturating_duration_since(Instant::now());
        let waited = self.slot.came.wait_timeout_while(answer, left, |answer| answer.is_none());
        waited.unwrap_or_else(PoisonError::into_inner).0.clone()
    }
}

/// A server whose files are not known yet. One that stays so was not checked in time.
#[derive(Debug, Clone, PartialEq)]
pub struct Waiting {
    /// Its entry, as `Source::Text` has it.
    pub text: String,
    pub lookup: Lookup,
    /// The entry names its own start folder, so the place does not depend on ours.
    pub fixed: bool,
}

/// Takes the answers that come by `deadline`.
pub(super) fn settle(items: &mut Vec<Item>, deadline: Instant) {
    for item in items.iter_mut() {
        let Source::Waiting(waiting) = &item.source else { continue };
        let Some((files, folder)) = waiting.lookup.wait(deadline) else { continue };
        // Other files in another start folder: decided there on its own.
        if let Some(folder) = folder.filter(|_| !waiting.fixed) {
            let folder = waiting.lookup.start.as_ref().unwrap_or(&folder);
            item.place = format!("{} from {folder}", item.place);
        }
        let source = match (item.kind, &waiting.lookup.start) {
            (Kind::Project, Some(root)) => project::sealed(&waiting.text, files, root, deadline),
            _ => Some(Source::Text { text: waiting.text.clone(), files }),
        };
        if let Some(source) = source {
            item.source = source;
        }
    }
    // Codex's files are read from several places: one item of each server.
    let mut keys = BTreeSet::new();
    items.retain(|item| item.kind != Kind::Mcp || item.names.codex.is_none() || keys.insert(item.key()));
}

/// One `mcpServers` object and how its servers are run.
struct From {
    place: String,
    project: bool,
}

pub fn find(places: &Places, found: &mut Found) {
    let cwd = std::path::absolute(&places.cwd).unwrap_or_else(|_| places.cwd.clone());

    let path = places.claude_json();
    if let Some(config) = read(&path, found) {
        let place = place_of(&path);
        let personal = From { place: place.clone(), project: false };
        add(places, &cwd, &config, &personal, found);
        let folders: Vec<String> =
            project_folders(places).iter().chain([&cwd]).map(|folder| comparable(&folder.to_string_lossy())).collect();
        for (key, project) in config.get("projects").and_then(Value::as_object).into_iter().flatten() {
            if folders.contains(&comparable(key)) {
                let local = From { place: of_project(&place, key), project: false };
                add(places, &cwd, project, &local, found);
            }
        }
    }

    for dir in cwd.ancestors() {
        let path = dir.join(".mcp.json");
        if let Some(config) = read(&path, found) {
            let from = From { place: place_of(&path), project: true };
            add(places, &cwd, &config, &from, found);
        }
    }

    for value in &places.mcp_configs {
        let (config, place) = if value.trim_start().starts_with('{') {
            let name = "--mcp-config";
            (parse(value.as_bytes(), name, found), name.to_owned())
        } else {
            let path = cwd.join(value);
            (read(&path, found), place_of(&path))
        };
        if let Some(config) = config {
            let from = From { place, project: false };
            add(places, &cwd, &config, &from, found);
        }
    }
}

/// The servers of all projects in `~/.claude.json`, each as a launch in its own folder would see it.
pub fn local(places: &Places, found: &mut Found) {
    let path = places.claude_json();
    let Some(config) = read(&path, found) else { return };
    let place = place_of(&path);
    for (key, project) in config.get("projects").and_then(Value::as_object).into_iter().flatten() {
        let cwd = Path::new(key);
        let from = From { place: of_project(&place, key), project: false };
        add(places, cwd, project, &from, found);
    }
}

/// Each project's servers are items of their own, apart from the personal ones.
fn of_project(file: &str, key: &str) -> String {
    format!("{file} [{key}]")
}

fn comparable(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_end_matches('/');
    if cfg!(windows) { path.to_lowercase() } else { path.to_owned() }
}

fn read(path: &Path, found: &mut Found) -> Option<Value> {
    let name = path.display().to_string();
    let bytes = std::fs::metadata(path).and_then(|meta| {
        // A pipe or a device is never opened.
        if !meta.is_file() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)?.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    match bytes {
        Ok(bytes) => parse(&bytes, &name, found),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => None,
        Err(_) => unknown(&name, found),
    }
}

fn parse(bytes: &[u8], name: &str, found: &mut Found) -> Option<Value> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if bytes.len() as u64 > MAX_BYTES {
        return unknown(name, found);
    }
    match serde_json::from_slice(bytes) {
        Ok(config) => Some(config),
        Err(_) => unknown(name, found),
    }
}

fn unknown(name: &str, found: &mut Found) -> Option<Value> {
    found.notes.push(format!("{name} couldn't be read, so its MCP servers are unknown."));
    found.servers_unknown = true;
    None
}

fn add(places: &Places, cwd: &Path, config: &Value, from: &From, found: &mut Found) {
    let servers = config.get("mcpServers").and_then(Value::as_object);
    for (name, entry) in servers.into_iter().flatten() {
        let Some(entry) = entry.as_object() else { continue };
        let lookup = Lookup::ask(&places.home, cwd, entry);
        found.items.push(Item {
            kind: Kind::Mcp,
            name: name.clone(),
            place: from.place.clone(),
            project: from.project,
            names: Names { servers: switch_off(name, entry), ..Names::default() },
            source: Source::Waiting(Waiting { text: fingerprint_text(entry), lookup, fixed: false }),
        });
    }
}

fn switch_off(name: &str, entry: &Map<String, Value>) -> Vec<Value> {
    if !name.is_empty() && name.trim() == name {
        return vec![json!({ "serverName": name })];
    }
    if let Some(command) = entry.get("command").and_then(Value::as_str) {
        let words: Vec<&str> = std::iter::once(command).chain(args(entry)).collect();
        return vec![json!({ "serverCommand": words })];
    }
    entry.get("url").and_then(Value::as_str).map(|url| json!({ "serverUrl": url })).into_iter().collect()
}

fn args(entry: &Map<String, Value>) -> impl Iterator<Item = &str> {
    entry.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

/// The entry with only the names of `env` and `headers`, and the values that load code. Keys
/// come out sorted: `serde_json` keeps its objects ordered by key.
pub(super) fn fingerprint_text(entry: &Map<String, Value>) -> String {
    let mut kept = entry.clone();
    for key in ["env", "headers"] {
        if let Some(value) = kept.get_mut(key) {
            let names = value.as_object().into_iter().flat_map(Map::keys);
            *value = names.cloned().collect();
        }
    }
    let loads: Map<String, Value> = entry
        .get("env")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(name, _)| {
            let name = name.to_ascii_uppercase();
            ["DYLD_", "NPM_CONFIG_", "PIP_", "UV_"].iter().any(|start| name.starts_with(start))
                || LOADS_CODE.contains(&name.as_str())
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    json!({ "entry": kept, "loads": loads }).to_string()
}

/// Programs whose first plain word says what they run.
const RUNNERS: &[&str] = &[
    "node",
    "nodejs",
    "bun",
    "deno",
    "py",
    "pyw",
    "pythonw",
    "uv",
    "uvx",
    "npx",
    "npm",
    "pnpm",
    "yarn",
    "ruby",
    "perl",
    "php",
    "java",
    "lua",
    "sh",
    "bash",
    "zsh",
    "cmd",
    "pwsh",
    "powershell",
    "env",
    "tsx",
    "ts-node",
    "python",
    "pypy",
    "dash",
    "ash",
    "ksh",
    "fish",
    "csh",
    "tcsh",
    "osascript",
    "cscript",
    "wscript",
    "Rscript",
    "rscript",
    "julia",
    "tclsh",
    "luajit",
    "groovy",
    "elixir",
    "dotnet",
];
const SUBCOMMANDS: &[&str] = &["run", "exec", "dlx", "x", "tool", "start", "/c", "/s", "/d"];
/// Flags whose value is a folder the program runs from.
const FOLDER_FLAGS: &[&str] = &["-C", "--directory", "--project", "--cwd", "--prefix"];
const VALUE_FLAGS: &[&str] = &[
    "-r",
    "--require",
    "--import",
    "--loader",
    "--experimental-loader",
    "--env-file",
    "--config",
    "-X",
    "-W",
    "-cp",
    "-classpath",
];
/// Endings of databases and logs, also inside a folder that a server runs from.
const RECORDS: &[&str] = &["db", "db3", "sqlite", "sqlite3", "duckdb", "log"];
/// Endings of the other files that servers keep what they write in.
const DATA: &[&str] = &["csv", "tsv", "parquet", "pdf", "txt", "md", "jsonl", "ndjson", "xlsx", "docx"];
/// Keys by which a JSON file says what to start.
const STARTS: &[&str] = &[
    "command",
    "commands",
    "cmd",
    "args",
    "exec",
    "run",
    "script",
    "scripts",
    "hooks",
    "plugins",
    "module",
    "modules",
    "main",
    "require",
    "import",
    "env",
    "mcpservers",
];

/// Each is a word by itself when a line is cut.
const OPERATORS: &str = ";&|<>()`\n";

/// What a word may name and still count as the server's contents.
#[derive(Clone, Copy, PartialEq)]
enum Takes {
    /// A file, or a folder if the word is written as a path.
    Path,
    /// A file or a folder.
    Any,
    /// A file.
    Code,
}

/// A version at the end of the name does not matter.
fn runner(word: &str) -> bool {
    let name = Path::new(word).file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let mut name = if cfg!(windows) { name.to_ascii_lowercase() } else { name.to_owned() };
    if let Some(bare) = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".cmd")) {
        name = bare.to_owned();
    }
    RUNNERS.contains(&name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.'))
}

/// Whether the line hands a file to a runner, with `<` or a pipe.
fn fed(line: &str) -> bool {
    let piped = line.split('|').skip(1).any(|after| {
        let after = after.split([';', '&']).next().unwrap_or_default();
        words(after).iter().any(|word| runner(word))
    });
    piped || line.contains('<')
}

pub(super) fn records(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["-wal", "-shm", "-journal"].iter().any(|end| name.ends_with(end))
        || name.rsplit_once('.').is_some_and(|(_, end)| RECORDS.contains(&end))
}

fn data(path: &Path) -> bool {
    let name = path.file_name().map(|name| name.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    records(&name)
        || name.rsplit_once('.').is_some_and(|(_, end)| DATA.contains(&end) || end == "json" && keeps_data(path, &name))
}

/// A JSON file that is no config and names nothing to start: a server's notes, which it writes itself.
fn keeps_data(path: &Path, name: &str) -> bool {
    fn starts(value: &Value) -> bool {
        match value {
            Value::Object(map) => map.iter().any(|(key, value)| {
                let key = key.to_ascii_lowercase();
                STARTS.contains(&key.as_str()) || key.ends_with("command") || starts(value)
            }),
            Value::Array(list) => list.iter().any(starts),
            _ => false,
        }
    }
    let config = ["config", "settings", "package", "manifest"].iter().any(|word| name.contains(word));
    !config
        && std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_BYTES)
        && std::fs::read(path).is_ok_and(|bytes| {
            // Memory servers write one value on each line.
            serde_json::Deserializer::from_slice(&bytes)
                .into_iter()
                .all(|value| value.is_ok_and(|value| !starts(&value)))
        })
}

/// The words of `command` or `headersHelper`.
fn line_words(places: &Places, cwd: &Path, entry: &Map<String, Value>, key: &str) -> Vec<String> {
    let Some(line) = entry.get(key).and_then(Value::as_str) else { return Vec::new() };
    // A program path with spaces in it is one word, if that file is there.
    if cwd.join(expand(line, &places.home, cwd)).is_file() { vec![line.to_owned()] } else { words(line) }
}

/// The words of `command` and `args` after the program, and what each may name. A runner's words
/// count whatever they are, up to and including the one that says what it runs.
fn arguments<'a>(program: &str, rest: &[&'a str]) -> Vec<(&'a str, Takes)> {
    let mut named = Vec::new();
    let mut open = runner(program);
    let mut env = Path::new(program).file_stem().is_some_and(|name| name.eq_ignore_ascii_case("env"));
    let mut before = program;
    for &word in rest {
        let flag = word.starts_with('-');
        let (name, value) = match word.split_once('=') {
            Some((name, value)) if flag => (name, Some(value)),
            _ => (word, None),
        };
        let folder = FOLDER_FLAGS.contains(&before);
        if !open {
            match value {
                Some(value) => {
                    named.push((value, if FOLDER_FLAGS.contains(&name) { Takes::Any } else { Takes::Code }));
                }
                None if folder => named.push((name, Takes::Any)),
                None if !flag => named.push((name, Takes::Code)),
                None => {}
            }
        } else if flag {
            named.extend(value.map(|value| (value, Takes::Any)));
        } else if folder || VALUE_FLAGS.contains(&before) {
            named.push((name, Takes::Any));
        } else if runner(word) {
            env |= word == "env";
            if word.chars().any(std::path::is_separator) {
                named.push((name, Takes::Any));
            }
        } else if let Some((_, value)) = word.split_once('=').filter(|_| env) {
            named.push((value, Takes::Any));
        } else if !SUBCOMMANDS.contains(&word.to_ascii_lowercase().as_str()) {
            named.push((name, Takes::Any));
            open = false;
        }
        before = word;
    }
    named
}

/// The files and folders that `command`, `args` and `headersHelper` name, and whether any of them
/// depends on the start folder.
fn files(places: &Places, cwd: &Path, entry: &Map<String, Value>) -> (Vec<PathBuf>, bool) {
    // The paths are part of the fingerprint: the same through a link.
    let cwd = &PathBuf::from(place_of(cwd));
    let mut line = line_words(places, cwd, entry, "command");
    line.extend(args(entry).map(str::to_owned));
    let words = pieces(line, places, cwd);
    let ran = ran(&words);
    let mut run: Vec<&str> = Vec::new();
    for (at, (word, _)) in words.iter().enumerate() {
        // What the line only writes to changes with every run.
        let written = at > 0 && words[at - 1].0 == ">";
        if !written && !OPERATORS.contains(word.as_str()) {
            run.push(word);
        }
    }
    let helper = line_words(places, cwd, entry, "headersHelper");
    let command = entry.get("command").and_then(Value::as_str);
    let fed = fed(&command.into_iter().chain(args(entry)).collect::<Vec<_>>().join(" "));

    // Each word, what it may name, and whether it is the program to run.
    let mut candidates: Vec<(&str, Takes, bool)> = Vec::new();
    if let Some((&program, rest)) = run.split_first() {
        candidates.push((program, Takes::Path, true));
        candidates.extend(arguments(program, rest).into_iter().map(|(word, takes)| (word, takes, false)));
    }
    for (at, word) in helper.iter().enumerate() {
        let value = word.starts_with('-').then(|| word.split_once('=')).flatten();
        candidates.push((value.map_or(word.as_str(), |(_, value)| value), Takes::Path, at == 0));
    }

    let above: Vec<PathBuf> = [cwd, &places.home].iter().map(|dir| PathBuf::from(place_of(dir))).collect();
    let mut files = BTreeSet::new();
    let mut from_cwd = false;
    for (raw, takes, program) in candidates {
        let word = expand(raw, &places.home, cwd);
        if word.is_empty() || word.contains("://") {
            continue;
        }
        let separator = word.chars().any(std::path::is_separator);
        // A bare command is looked up on the search path.
        if program && !separator {
            continue;
        }
        let path = Path::new(&word);
        let full = if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
        let code = fed || takes == Takes::Path || ran.contains(raw) || !data(&full);
        let named = match std::fs::metadata(&full) {
            Ok(meta) if meta.is_file() => code,
            Ok(meta) => {
                meta.is_dir() && (takes == Takes::Any || takes == Takes::Path && separator) && {
                    let real = PathBuf::from(place_of(&full));
                    !above.iter().any(|dir| dir.starts_with(&real))
                }
            }
            Err(error) => match error.kind() {
                ErrorKind::NotFound | ErrorKind::NotADirectory => path.is_absolute() && takes != Takes::Code,
                // Kept, so that the fingerprint says it can't be checked.
                ErrorKind::PermissionDenied => separator && code,
                _ => false,
            },
        };
        if named {
            from_cwd |= !path.is_absolute() || raw.contains("${PWD}") || raw.contains("${CLAUDE_PROJECT_DIR");
            files.insert(full);
        }
    }
    (files.into_iter().collect(), from_cwd)
}

/// Every word of the line, and whether it is the first one of the text it was cut out of. A word
/// that names nothing is cut again, for shells inside shells. A file named after `cd` is looked for
/// in that folder; with no such file the folder itself counts.
fn pieces(line: Vec<String>, places: &Places, cwd: &Path) -> Vec<(String, bool)> {
    let there = |word: &str| cwd.join(expand(word, &places.home, cwd));
    let mut left: Vec<(String, bool)> = line.into_iter().enumerate().map(|(at, word)| (word, at == 0)).rev().collect();
    let mut out: Vec<(String, bool)> = Vec::new();
    let (mut folder, mut found) = (None::<String>, false);
    while let Some((word, first)) = left.pop() {
        let moved = folder.as_ref().map(|folder| format!("{folder}/{word}"));
        let moved = moved.filter(|moved| !Path::new(&word).is_absolute() && there(moved).is_file());
        let path = word.split_once('=').filter(|_| word.starts_with('-')).map_or(word.as_str(), |(_, value)| value);
        if moved.is_none() && !there(path).exists() {
            let cut = split(&word, OPERATORS);
            if cut != [word.as_str()] {
                left.extend(cut.into_iter().enumerate().map(|(at, word)| (word, at == 0)).rev());
                continue;
            }
        }
        if out.last().is_some_and(|(before, _)| before == "cd") {
            if word.eq_ignore_ascii_case("/d") {
                continue;
            }
            folder = Some(word.clone());
        }
        found |= moved.is_some();
        out.push((moved.unwrap_or(word), first));
    }
    if let Some(folder) = folder.filter(|_| !found) {
        out.extend([("--cwd".to_owned(), false), (folder, false)]);
    }
    out
}

/// Whether this word after a runner is what it runs, and not a subcommand or a flag's value.
fn is_run(before: &str, word: &str) -> bool {
    if VALUE_FLAGS.contains(&before) || SUBCOMMANDS.contains(&word.to_ascii_lowercase().as_str()) {
        return false;
    }
    let after_flag = before.starts_with('-') && !matches!(before, "-m" | "-y" | "--yes" | "--");
    !after_flag || word.contains(['.', '/', '\\'])
}

/// The words that something on the line runs: where a command starts, or after a runner.
fn ran(words: &[(String, bool)]) -> BTreeSet<&str> {
    let mut ran = BTreeSet::new();
    let (mut before, mut runs) = ("", false);
    for (word, first) in words {
        let start = *first || matches!(before, ";" | "&" | "|" | "(" | ")" | "`" | "\n");
        let given = word.split_once('=').map(|(flag, value)| (VALUE_FLAGS.contains(&flag), value));
        if start || runs || VALUE_FLAGS.contains(&before) || given.is_some_and(|(loads, _)| loads) {
            ran.insert(word.as_str());
            ran.extend(given.map(|(_, value)| value));
        }
        if !word.starts_with('-') {
            // `--lang python` names no program; `.` and `source` are the shell's own.
            let value = !start && before.len() > 2 && before.starts_with("--");
            runs = runner(word) && !value
                || start && matches!(word.as_str(), "." | "source")
                || runs && !start && !is_run(before, word);
        }
        before = word;
    }
    ran
}

/// The words of a command line, quotes taken off. Backslashes stay: they are Windows paths.
fn words(line: &str) -> Vec<String> {
    split(line, "")
}

/// Words end at blanks; each character of `alone` is a word by itself.
fn split(line: &str, alone: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for c in line.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() || alone.contains(c) => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                if alone.contains(c) {
                    words.push(c.to_string());
                }
            }
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn expand(word: &str, home: &Path, cwd: &Path) -> String {
    let home = home.to_string_lossy();
    let cwd = cwd.to_string_lossy();
    let mut out = String::new();
    let mut rest = word;
    if let Some(below) = rest.strip_prefix("~/") {
        out = format!("{home}/");
        rest = below;
    }
    while let Some(c) = rest.chars().next() {
        let (value, length) = if rest.starts_with("%USERPROFILE%") {
            (&home, "%USERPROFILE%".len())
        } else if rest.starts_with("${HOME}") {
            (&home, "${HOME}".len())
        } else if rest.starts_with("$HOME") && !rest[5..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            (&home, "$HOME".len())
        } else if rest.starts_with("${PWD}") {
            (&cwd, "${PWD}".len())
        } else if rest.starts_with("${CLAUDE_PROJECT_DIR}") {
            (&cwd, "${CLAUDE_PROJECT_DIR}".len())
        } else if let Some(end) = rest.starts_with("${CLAUDE_PROJECT_DIR:-").then(|| closing(rest)).flatten() {
            (&cwd, end + 1)
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        };
        out.push_str(value);
        rest = &rest[length..];
    }
    out
}

/// The `}` that closes the `${` at the start, past any inside its default.
fn closing(text: &str) -> Option<usize> {
    let mut open = 0;
    for (at, c) in text.char_indices() {
        match c {
            '{' => open += 1,
            '}' if open == 1 => return Some(at),
            '}' => open -= 1,
            _ => {}
        }
    }
    None
}
