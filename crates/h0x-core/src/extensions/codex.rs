//! The skills and MCP servers Codex would load, and the `-c` flags that switch them off for one start.

use super::plugins::read_start;
use super::{Found, Item, Kind, Names, Seen, Source, decisions, digest, launch, mcp, place_of, project, skills};
use crate::shim::{fits_command_line, option_values, system_codex_config, without_controls};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

const SKILL_DEPTH: usize = 6;
const SKILL_FOLDERS: usize = 20_000;
const SKILL_ENTRIES: usize = 100_000;
const CONFIG_BYTES: u64 = 4 << 20;
/// Linux limits one argument, not the whole line.
const ARGUMENT_BYTES: usize = 128 * 1024;
/// Codex passes no environment on to its servers, and Python would write its cache into folders
/// whose contents are compared.
const NO_CACHE: &str = "PYTHONDONTWRITEBYTECODE";
const CLASH: &str = "Two folders have one name on the list, because a folder has a \\ in its name; rename that one.";

/// An item Codex loads, and how it is switched off there.
#[derive(Debug, Clone, PartialEq)]
pub struct Loads {
    /// Claude Code does not load it.
    pub only: bool,
    pub off: Off,
    /// Why its contents are not to be read; it is then off.
    pub unread: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Off {
    /// The paths of its `SKILL.md`: more than one only when two folders came to one key.
    Skill(Vec<String>),
    /// `own` is the `command` or `url` of a project's server: Codex wants one for a project it does
    /// not trust.
    /// `python` is set for a server that starts Python: true when `NO_CACHE` is to be set for it,
    /// false when its entry says itself.
    Server { name: String, own: Option<(&'static str, String)>, python: Option<bool> },
    /// A project's settings: the folders Codex is told not to trust, as the system writes them.
    Project(Vec<String>),
}

/// Where one start of Codex looks.
struct Places {
    home: PathBuf,
    codex_home: PathBuf,
    cwd: PathBuf,
    /// Profile files to read.
    profiles: Vec<PathBuf>,
}

fn places(home: &Path, cwd: &Path, args: &[OsString]) -> Places {
    let set = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty());
    let moved = option_values(args, "-C", "--cd").pop().map_or_else(|| cwd.to_path_buf(), |dir| cwd.join(dir));
    let codex_home = set.map_or_else(|| home.join(".codex"), |dir| cwd.join(dir));
    let profile = option_values(args, "-p", "--profile").pop();
    Places {
        home: home.to_path_buf(),
        profiles: profile.map(|p| codex_home.join(format!("{p}.config.toml"))).into_iter().collect(),
        codex_home,
        cwd: plain(&moved),
    }
}

/// `real` as Codex can be given it: no `\\?\` on Windows.
pub(super) fn plain(path: &Path) -> PathBuf {
    if cfg!(windows) { PathBuf::from(place_of(path)) } else { real(path) }
}

/// Links resolved. Unlike `place_of` the name stays as it is: on unix `\` is part of it.
fn real(path: &Path) -> PathBuf {
    let real = std::fs::canonicalize(path).or_else(|_| std::path::absolute(path));
    real.unwrap_or_else(|_| path.to_path_buf())
}

/// A config file, if it is there. One that can't be used leaves the servers unknown.
fn config(path: &Path, found: &mut Found) -> Option<toml::Table> {
    let table = match read_start(path, CONFIG_BYTES + 1) {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return None,
        read => read
            .ok()
            .filter(|bytes| bytes.len() as u64 <= CONFIG_BYTES)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| text.strip_prefix('\u{feff}').unwrap_or(&text).parse::<toml::Table>().ok())
            .filter(|table| table.get("mcp_servers").is_none_or(toml::Value::is_table)),
    };
    if table.is_none() {
        let note = format!("{} couldn't be read, so its MCP servers are unknown.", path.display());
        if !found.notes.contains(&note) {
            found.notes.push(note);
        }
        found.servers_unknown = true;
    }
    table
}

/// From the project root down to `cwd`; without a root, `cwd` alone.
pub(super) fn project_folders(cwd: &Path, own: Option<&toml::Table>) -> Vec<PathBuf> {
    let markers: Vec<&str> = match own.and_then(|t| t.get("project_root_markers")).and_then(toml::Value::as_array) {
        Some(list) => list.iter().filter_map(toml::Value::as_str).collect(),
        None => vec![".git"],
    };
    let root = cwd.ancestors().find(|dir| markers.iter().any(|marker| dir.join(marker).exists())).unwrap_or(cwd);
    let mut folders: Vec<PathBuf> =
        cwd.ancestors().take_while(|dir| dir.starts_with(root)).map(Path::to_path_buf).collect();
    folders.reverse();
    folders
}

/// Adds what Codex would load there. An item that is in `found` already is marked, not added again.
/// Returns why not all of it could be looked at.
fn add(places: &Places, found: &mut Found) -> Option<String> {
    let deadline = Instant::now() + launch::LOOK_LIMIT;
    let system = system_codex_config();
    let home_config = places.codex_home.join("config.toml");
    let own = config(&home_config, found);
    let folders = project_folders(&places.cwd, own.as_ref());

    let mut files = vec![(system.clone(), false), (home_config, false)];
    files.extend(places.profiles.iter().map(|file| (file.clone(), false)));
    files.extend(folders.iter().map(|dir| (dir.join(".codex").join("config.toml"), true)));
    let mut seen = BTreeSet::new();
    // Before the folders are walked, so that the server look-ups run meanwhile.
    for (file, project) in files {
        if seen.insert(real(&file))
            && let Some(table) = config(&file, found)
        {
            servers(places, &file, project, &table, found);
        }
    }
    add_skills(places, &system, &folders, deadline, found)
}

fn add_skills(
    places: &Places,
    system: &Path,
    folders: &[PathBuf],
    deadline: Instant,
    found: &mut Found,
) -> Option<String> {
    let personal = places.codex_home.join("skills");
    let codex_own = real(&personal.join(".system"));
    let mut roots = vec![(personal, false), (places.home.join(".agents").join("skills"), false)];
    roots.extend(system.parent().map(|dir| (dir.join("skills"), false)));
    for dir in folders {
        roots.extend([".codex", ".agents"].map(|name| (dir.join(name).join("skills"), true)));
    }
    let mut seen = BTreeSet::new();
    for (root, project) in roots {
        if !seen.insert(real(&root)) {
            continue;
        }
        let files = match skill_files(&root, &codex_own, deadline) {
            Ok(files) => files,
            Err(why) => return Some(format!("{} {why}", root.display())),
        };
        for file in files {
            // Codex reads the path as text.
            let Some(path) = plain(&file).to_str().map(str::to_owned) else {
                return Some(format!("the skill at {} has a path Codex's settings can't hold", file.display()));
            };
            skill(&file, path, project, found);
        }
    }
    None
}

/// Every `SKILL.md` below `root`, links followed, each folder once. Err says which limit was passed.
fn skill_files(root: &Path, skip: &Path, deadline: Instant) -> Result<Vec<PathBuf>, &'static str> {
    let mut files = Vec::new();
    let mut seen = BTreeSet::from([real(root)]);
    let mut queue = VecDeque::from([(root.to_path_buf(), 0)]);
    let mut entries = 0;
    while let Some((dir, depth)) = queue.pop_front() {
        // Codex can't load from a folder that can't be listed.
        let Ok(list) = std::fs::read_dir(&dir) else { continue };
        for entry in list.flatten() {
            entries += 1;
            if entries > SKILL_ENTRIES || seen.len() > SKILL_FOLDERS {
                return Err("holds too many folders to check");
            }
            if Instant::now() > deadline {
                return Err("could not be checked in time");
            }
            let path = entry.path();
            if path.is_dir() {
                let folder = real(&path);
                if depth < SKILL_DEPTH && folder != skip && seen.insert(folder) {
                    queue.push_back((path, depth + 1));
                }
            } else if entry.file_name().as_os_str() == "SKILL.md" && path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn skill(file: &Path, path: String, project: bool, found: &mut Found) {
    let Some(folder) = file.parent() else { return };
    let place = place_of(folder);
    // The same folder as a Claude skill: one item, one decision.
    if let Some(item) = found.items.iter_mut().find(|i| i.kind == Kind::Skill && i.place == place) {
        let clash = matches!(&item.source, Source::Folder(other) if real(other) != real(folder));
        let unread = clash.then_some(CLASH);
        match &mut item.names.codex {
            None => item.names.codex = Some(Loads { only: false, off: Off::Skill(vec![path]), unread }),
            Some(loads) => {
                if let Off::Skill(paths) = &mut loads.off
                    && !paths.contains(&path)
                {
                    paths.push(path);
                    loads.unread = loads.unread.or(unread);
                }
            }
        }
        return;
    }
    let name = Path::new(&place).file_name().unwrap_or_default().to_string_lossy().into_owned();
    let codex = Some(Loads { only: true, off: Off::Skill(vec![path]), unread: None });
    let names = Names { codex, ..Names::default() };
    let source = Source::Folder(folder.to_path_buf());
    found.items.push(Item { kind: Kind::Skill, name, place, project, names, source });
}

fn servers(places: &Places, file: &Path, project: bool, table: &toml::Table, found: &mut Found) {
    let servers = table.get("mcp_servers").and_then(toml::Value::as_table);
    for (name, entry) in servers.into_iter().flatten() {
        let Ok(serde_json::Value::Object(mut entry)) = serde_json::to_value(entry) else { continue };
        // Only the names of headers are part of a fingerprint.
        if let Some(headers) = entry.remove("http_headers") {
            entry.insert("headers".into(), headers);
        }
        let own_cwd = entry.get("cwd").and_then(serde_json::Value::as_str);
        let cwd = own_cwd.map_or_else(|| places.cwd.clone(), |dir| places.cwd.join(dir));
        let fixed = own_cwd.is_some_and(|dir| Path::new(dir).is_absolute());
        let own = ["command", "url"]
            .into_iter()
            .find_map(|key| Some((key, entry.get(key)?.as_str()?.to_owned())))
            .filter(|_| project);
        let off = Off::Server { name: name.clone(), own, python: python(&entry) };
        let names = Names { codex: Some(Loads { only: true, off, unread: None }), ..Names::default() };
        let mut lookup = mcp::Lookup::ask(&places.home, &cwd, &entry);
        lookup.start = Some(place_of(&places.cwd));
        let source = Source::Waiting(mcp::Waiting { text: mcp::fingerprint_text(&entry), lookup, fixed });
        let place = place_of(file);
        found.items.push(Item { kind: Kind::Mcp, name: name.clone(), place, project, names, source });
    }
}

fn python(entry: &serde_json::Map<String, serde_json::Value>) -> Option<bool> {
    let sets = entry.get("env").is_some_and(|env| env.get(NO_CACHE).is_some())
        || entry.get("env_vars").and_then(serde_json::Value::as_array).is_some_and(|list| {
            list.iter().any(|var| var.as_str().or_else(|| var.get("name")?.as_str()) == Some(NO_CACHE))
        });
    // Said in any config file, with or without the command beside it.
    if sets {
        return Some(false);
    }
    let command = entry.get("command")?.as_str()?;
    let args = entry.get("args").and_then(serde_json::Value::as_array).into_iter().flatten();
    let mut words = std::iter::once(command).chain(args.filter_map(serde_json::Value::as_str));
    let starts = words.any(|word| {
        word.split_whitespace().any(|word| {
            let name = word.rsplit(['/', '\\']).next().unwrap_or(word).to_ascii_lowercase();
            let name = name.strip_suffix(".exe").unwrap_or(&name);
            let bare = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
            name.ends_with(".py") || matches!(bare, "python" | "uv" | "uvx" | "pip")
        })
    });
    starts.then_some(true)
}

/// `NO_CACHE` for each server that stays on. Only the person's own: for a project Codex doesn't
/// trust, the flag alone would make a server without a command, and Codex would not start.
fn no_cache(seen: &Seen) -> Vec<OsString> {
    let (mut wanted, mut not) = (BTreeSet::new(), BTreeSet::new());
    for looked in &seen.items {
        let Some(Loads { off: Off::Server { name, python, .. }, .. }) = &looked.item.names.codex else { continue };
        if looked.verdict != decisions::Verdict::Allowed || *python == Some(false) {
            not.insert(name);
        } else if *python == Some(true) && !looked.item.project {
            wanted.insert(name);
        }
    }
    // Codex cuts the key at every dot and reads no quotes.
    let plain =
        |name: &&&String| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    wanted
        .difference(&not)
        .filter(plain)
        .flat_map(|name| ["-c".into(), OsString::from(format!("mcp_servers.{name}.env{}", no_cache_value()))])
        .collect()
}

fn no_cache_value() -> String {
    format!(".{NO_CACHE}=\"1\"")
}

/// How many of `hold`'s flags switch something off; the rest may be left out.
pub fn needed(flags: &[OsString]) -> usize {
    let value = no_cache_value();
    2 * flags.chunks(2).take_while(|pair| !pair.last().is_some_and(|f| f.to_string_lossy().ends_with(&value))).count()
}

/// The item's contents now, unless they are not to be read.
pub(super) fn digest_of(item: &Item, deadline: Option<Instant>) -> Result<digest::Digest, String> {
    match item.names.codex.as_ref().and_then(|codex| codex.unread) {
        Some(why) => Err(why.to_owned()),
        None => digest::of_until(&item.source, deadline),
    }
}

/// For the first check and the list: the person's own places and every project Codex's config names.
pub(super) fn find_all(person: &super::Places, found: &mut Found) {
    let mut personal = places(&person.home, &person.home, &[]);
    // Every profile file, so that what is in one is not new at the next `-p`.
    let entries = std::fs::read_dir(&personal.codex_home).into_iter().flatten().flatten();
    personal.profiles = entries
        .map(|entry| entry.path())
        .filter(|path| path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".config.toml")))
        .collect();
    personal.profiles.sort();
    let known = config(&personal.codex_home.join("config.toml"), found);
    let projects = known.as_ref().and_then(|t| t.get("projects")).and_then(toml::Value::as_table);
    note_unread(&personal, found);
    for folder in projects.into_iter().flat_map(|t| t.keys()) {
        find_in(person, Path::new(folder), found);
    }
}

/// What Codex would load when started in `folder`.
pub(super) fn find_in(person: &super::Places, folder: &Path, found: &mut Found) {
    note_unread(&places(&person.home, folder, &[]), found);
}

fn note_unread(places: &Places, found: &mut Found) {
    if let Some(why) = add(places, found) {
        let note = format!("Not all of Codex's skills were looked at: {why}.");
        if !found.notes.contains(&note) {
            found.notes.push(note);
        }
    }
}

/// Whether both are Codex servers of one name: switching one off takes the other with it.
pub(super) fn same_server(a: &Item, b: &Item) -> bool {
    matches!((&a.names.codex, &b.names.codex),
        (Some(Loads { off: Off::Server { name: a, .. }, .. }), Some(Loads { off: Off::Server { name: b, .. }, .. }))
            if a == b)
}

/// Whether this command line only asks for something that loads no skill and no server.
pub fn loads_nothing(args: &[OsString]) -> bool {
    let words: Vec<_> = args.iter().map(|a| a.to_string_lossy()).take_while(|a| a != "--").collect();
    if words.iter().any(|w| matches!(&**w, "-h" | "--help" | "-V" | "--version")) {
        return true;
    }
    let mut words = words.iter().map(|w| &**w);
    while let Some(word) = words.next() {
        match word {
            "-c" | "--config" | "-p" | "--profile" | "-C" | "--cd" | "-m" | "--model" | "--enable" | "--disable" => {
                words.next();
            }
            "--search"
            | "--yolo"
            | "--dangerously-bypass-approvals-and-sandbox"
            | "--full-auto"
            | "--oss"
            | "--no-alt-screen" => {}
            _ if has_its_value(word) => {}
            _ => return matches!(word, "login" | "logout" | "update" | "completion" | "mcp" | "help"),
        }
    }
    false
}

/// A flag with its value in the same word: `--profile=x`, `-px`.
fn has_its_value(word: &str) -> bool {
    let long = ["--config=", "--profile=", "--cd=", "--model=", "--enable=", "--disable="];
    let short = ["-c", "-p", "-C", "-m"];
    long.iter().any(|flag| word.starts_with(flag))
        || short.iter().any(|flag| word.len() > flag.len() && word.starts_with(flag))
}

/// Look, save what is on hold and say so. Ok has the flags for this start; Err has the line that says
/// why Codex must not be started.
pub fn hold(args: &[OsString], state: &Path) -> Result<Vec<OsString>, String> {
    let refused = |why: String| format!("Hyper-0x: Codex was not started: {}.", without_controls(&why));
    let Some(claude) = launch::places(&[]) else {
        return Err(refused(
            "skills and MCP servers could not be checked (the home or current folder was not found)".into(),
        ));
    };
    let places = places(&claude.home, &claude.cwd, args);
    let deadline = Instant::now() + launch::LOOK_LIMIT;
    // Claude Code's skills first: a folder both load keeps the name, and so the decision, it has there.
    let mut found = Found::default();
    let there = super::Places { cwd: places.cwd.clone(), ..claude };
    skills::find(&there, &mut found);
    found.notes.clear();
    let unread = add(&places, &mut found);
    project::find(&there, &mut found);
    found.items.retain(|item| item.names.codex.is_some());
    mcp::settle(&mut found.items, deadline);
    let seen = super::judge(found, state, Some(launch::LOOK_LIMIT));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if let Some(line) = launch::record(state, &seen, now) {
        eprintln!("{line}");
    }
    if let Some(why) = unread {
        return Err(refused(why));
    }
    if seen.servers_unknown {
        return Err(refused(seen.notes.join(" ").trim_end_matches('.').to_owned()));
    }
    let mut flags = flags(args, &seen).map_err(refused)?;
    flags.extend(no_cache(&seen));
    if seen.items.iter().any(|l| l.item.kind == Kind::Project && l.verdict != decisions::Verdict::Allowed) {
        eprintln!(
            "Hyper-0x: this project's settings are on hold, so Codex starts without them. Allow them in Settings, \
             0x Modes."
        );
    }
    Ok(flags)
}

/// The `-c` flags that switch off what is not allowed. Err says why they would not hold.
fn flags(args: &[OsString], seen: &Seen) -> Result<Vec<OsString>, String> {
    let mut skills = BTreeSet::new();
    let mut servers: BTreeMap<&str, Option<&(&str, String)>> = BTreeMap::new();
    let mut projects = BTreeSet::new();
    let mut count = 0;
    for looked in seen.items.iter().filter(|l| l.verdict != decisions::Verdict::Allowed) {
        let Some(loads) = &looked.item.names.codex else { continue };
        count += 1;
        match &loads.off {
            Off::Skill(paths) => skills.extend(paths.iter().map(String::as_str)),
            Off::Server { name, own, .. } => {
                let slot = servers.entry(name).or_default();
                *slot = slot.or(own.as_ref());
            }
            Off::Project(folders) => projects.extend(folders.iter().map(String::as_str)),
        }
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let what = if projects.is_empty() { "skills or MCP servers" } else { "skills, MCP servers or project settings" };
    let cannot = |why: &str| format!("{count} {what} are on hold and could not be switched off ({why})");
    for value in option_values(args, "-c", "--config") {
        let path = value.split('=').next().unwrap_or_default();
        let mut parts = path.split('.').map(|p| p.trim().trim_matches(['"', '\'']));
        let mut key = parts.next();
        if key == Some("profiles") {
            key = parts.nth(1);
        }
        if key == Some("projects") && !projects.is_empty() {
            return Err(cannot("your own -c sets projects"));
        }
        if key == Some("skills") && !skills.is_empty() {
            return Err(cannot("your own -c sets skills"));
        }
        if key == Some("mcp_servers") && !servers.is_empty() {
            let Some(first) = parts.next() else { return Err(cannot("your own -c sets mcp_servers")) };
            // A name with dots reads as several parts.
            let rest = parts.fold(first.to_owned(), |all, part| format!("{all}.{part}"));
            let theirs = |name: &&str| {
                *name == first || rest.strip_prefix(*name).is_some_and(|r| r.is_empty() || r.starts_with('.'))
            };
            if servers.keys().any(theirs) {
                return Err(cannot("your own -c sets a server that is on hold"));
            }
        }
    }
    // A server the person's own config also names has its transport there; a second kind breaks it.
    let personal: BTreeSet<&str> = seen
        .items
        .iter()
        .filter(|l| !l.item.project)
        .filter_map(|l| match &l.item.names.codex {
            Some(Loads { off: Off::Server { name, .. }, .. }) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let mut flags = Vec::new();
    if !skills.is_empty() {
        let list: Vec<_> = skills.iter().map(|path| format!("{{path={},enabled=false}}", quoted(path))).collect();
        flags.extend(["-c".into(), OsString::from(format!("skills.config=[{}]", list.join(",")))]);
    }
    if !servers.is_empty() {
        let list: Vec<_> = servers
            .iter()
            .map(|(name, own)| {
                let own = own.filter(|_| !personal.contains(name));
                let own = own.map_or_else(String::new, |(key, value)| format!(",{key}={}", quoted(value)));
                format!("{}={{enabled=false{own}}}", quoted(name))
            })
            .collect();
        flags.extend(["-c".into(), OsString::from(format!("mcp_servers={{{}}}", list.join(",")))]);
    }
    if !projects.is_empty() {
        let list: Vec<_> =
            projects.iter().map(|folder| format!("{}={{trust_level=\"untrusted\"}}", quoted(folder))).collect();
        flags.extend(["-c".into(), OsString::from(format!("projects={{{}}}", list.join(",")))]);
    }
    if !cfg!(windows) && flags.iter().any(|flag| flag.len() >= ARGUMENT_BYTES) {
        return Err(cannot(crate::shim::TOO_LONG));
    }
    Ok(flags)
}

/// The line of Windows is limited: Err when `args`, our flags among them, are over it.
pub fn fits(real: &Path, args: &[OsString]) -> Result<(), String> {
    if cfg!(windows) && !fits_command_line(real, args) {
        return Err(format!(
            "Hyper-0x: Codex was not started: what is on hold could not be switched off ({}).",
            crate::shim::TOO_LONG
        ));
    }
    Ok(())
}

/// A TOML basic string: JSON's escapes are among TOML's, but JSON leaves DEL as it is.
fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string().replace('\u{7f}', "\\u007f")
}
