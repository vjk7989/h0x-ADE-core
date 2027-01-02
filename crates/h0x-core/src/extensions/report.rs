//! The report of blocked items: one HTML file, made from the block log. Sends nothing.

use super::decisions::{self, Action, Line, Loaded, Reason, Store, Verdict};
use super::plugins::read_start;
use super::{Item, Kind, Places, Source, UNSEEN, calls, codex, digest, key_of, launch, mcp, project};
use crate::bridge::redact;
use crate::skillscan::checks::{check_one, check_skill, pipes_remote_script};
use crate::skillscan::utc_stamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

const MAX_ADDRESSES: usize = 100;
const MAX_FINDINGS: usize = 200;
const ADDRESS_CHARS: usize = 200;
/// Longer than any address worth showing.
const ADDRESS_READ: usize = 2_000;
const READ_CAP: u64 = 4 << 20;
const CONFIG_BYTES: u64 = 1 << 20;
const MAX_FILES: usize = 10_000;
const MAX_DEPTH: usize = 20;
const NOTICE: &str = "This is a record made by this app. It is not legal advice.";
const NOT_READ: &str = "Its contents have changed or are gone, so its files were not read for this report.";
const NO_FINGERPRINT: &str = "No fingerprint was logged, so its files were not read for this report.";
const TOO_BIG: &str = "It is too big to compare in full, so its files were not read for this report.";

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionReportParams {
    /// An existing folder, as a full path.
    pub folder: PathBuf,
    /// The app's version, for the report's header.
    #[arg(skip)]
    #[serde(default)]
    pub app_version: String,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionReportResult {
    pub path: String,
}

/// One file or link below a folder; `name` has `/` separators.
pub(super) struct Below {
    pub name: String,
    pub path: PathBuf,
    pub link: bool,
    pub size: u64,
}

/// Every file and link below `root`, by name. No link is followed.
pub(super) fn below(root: &Path) -> Result<Vec<Below>, String> {
    let unread = |path: &Path| format!("{} couldn't be read.", path.display());
    let root = std::fs::canonicalize(root).map_err(|_| unread(root))?;
    let mut found = Vec::new();
    let mut folders = vec![(root, String::new(), 0)];
    while let Some((folder, prefix, depth)) = folders.pop() {
        for child in std::fs::read_dir(&folder).map_err(|_| unread(&folder))? {
            let path = child.map_err(|_| unread(&folder))?.path();
            let meta = std::fs::symlink_metadata(&path).map_err(|_| unread(&path))?;
            let name = format!("{prefix}{}", path.file_name().unwrap_or_default().to_string_lossy());
            if meta.is_dir() {
                if depth >= MAX_DEPTH {
                    return Err("It has folders nested too deep.".to_owned());
                }
                folders.push((path, format!("{name}/"), depth + 1));
            } else if meta.is_file() || meta.is_symlink() {
                found.push(Below { name, path, link: meta.is_symlink(), size: meta.len() });
                if found.len() > MAX_FILES {
                    return Err("It has too many files.".to_owned());
                }
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// The items Claude Code or Codex would load now, from this person's setup and the project folders in `places`.
pub(super) fn find_again<'a>(
    person: &Places,
    places: impl Iterator<Item = &'a str>,
    projects: impl Iterator<Item = &'a str>,
) -> Vec<Item> {
    let mut folders: BTreeSet<&str> = places
        .filter_map(|place| {
            // `<file> from <folder>` is a server whose files depend on where it is started.
            place
                .split_once(".json from ")
                .or_else(|| place.split_once(".toml from "))
                .map(|(_, folder)| folder)
                .or_else(|| place.strip_suffix("/.mcp.json"))
                .or_else(|| place.strip_suffix("/.codex/config.toml"))
                .or_else(|| {
                    let below = ["/.claude/", "/.agents/skills/", "/.codex/skills/"];
                    // The innermost one: a worktree can be inside a `.claude` folder.
                    below
                        .iter()
                        .filter_map(|part| place.rsplit_once(part))
                        .map(|(folder, _)| folder)
                        .max_by_key(|f| f.len())
                })
        })
        .collect();
    // A project's settings are at their folder itself.
    folders.extend(projects);
    let mut found = calls::ask_all(person);
    for folder in folders {
        found.items.extend(super::ask(&Places { cwd: folder.into(), ..person.clone() }).items);
        codex::find_in(person, Path::new(folder), &mut found);
    }
    // One wait for all of them, however many projects there are.
    mcp::settle(&mut found.items, Instant::now() + launch::LOOK_LIMIT);
    found.items
}

pub fn write(state: &Path, places: &Places, params: &ExtensionReportParams) -> Result<ExtensionReportResult, String> {
    let folder = &params.folder;
    if !folder.is_absolute() {
        return Err("the folder must be given as a full path".to_owned());
    }
    if !folder.is_dir() {
        return Err(format!("there is no folder at {}", folder.display()));
    }
    let store = match decisions::load(state) {
        Loaded::Ready(store) => Some(store),
        Loaded::Missing => None,
        Loaded::Broken(why) => return Err(why),
    };
    let html = html(places, store.as_ref(), &params.app_version);
    let date = local(crate::runtime::now_ms() / 1000).0;
    for n in 1..1000 {
        let tail = if n == 1 { String::new() } else { format!("-{n}") };
        let path = folder.join(format!("hyper-0x-blocked-items-{date}{tail}.html"));
        if path.symlink_metadata().is_ok() {
            continue;
        }
        let mut file = match crate::platform::private_file(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if let Err(e) = file.write_all(html.as_bytes()).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(format!("{}: {e}", path.display()));
        }
        return Ok(ExtensionReportResult { path: path.display().to_string() });
    }
    Err("there are too many reports of today in that folder".to_owned())
}

/// Date, and time with the offset from UTC, as this computer tells them.
fn local(secs: u64) -> (String, String) {
    let offset = crate::platform::utc_offset(secs);
    let there = i64::try_from(secs).unwrap_or(0).saturating_add(offset).max(0) as u64;
    let s = utc_stamp(there);
    let sign = if offset < 0 { '-' } else { '+' };
    let (hours, minutes) = (offset.abs() / 3600, offset.abs() % 3600 / 60);
    (
        format!("{}-{}-{}", &s[..4], &s[4..6], &s[6..8]),
        format!("{}:{}:{} {sign}{hours:02}:{minutes:02}", &s[9..11], &s[11..13], &s[13..15]),
    )
}

fn when(secs: u64) -> String {
    let (date, time) = local(secs);
    format!("{date} {time}")
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Skill => "skill",
        Kind::Plugin => "plugin",
        Kind::Mcp => "MCP server",
        Kind::Agent => "agent",
        Kind::Project => "project settings",
    }
}

fn reason_name(reason: Reason) -> &'static str {
    match reason {
        Reason::New => "it was new",
        Reason::Changed => "its contents changed",
        Reason::Flagged => "a check marked it",
        Reason::Unchecked => "it could not be checked",
        Reason::Tool => "a tool was not on its list",
    }
}

/// How a finding can affect the person.
fn effect(id: &str) -> &'static str {
    match id {
        "remote-script" => {
            "It would fetch a script from the internet and run it here, so whoever controls that address decides \
             what runs."
        }
        "hidden-text" => "It contains text that does not show on screen, which the agent would still read.",
        "secret-send" => {
            "It would read a file that holds keys or passwords and send data to a service on the internet."
        }
        "loads-hidden" => {
            "It would run or load a file of its own that is hidden, packed or named to look like another."
        }
        "decoded-run" => "It would unpack data that cannot be read as it stands, and then run it.",
        "run-bundled" => "Its text tells the agent to run one of its own files while setting up.",
        "install-script" => "Installing its code libraries would run a script on this computer.",
        "bundled-libs" => "It brings its own copies of code libraries, which are more than a person would read.",
        "binary" => "It contains a program whose actions cannot be read; run, it could do what your account can do.",
        "pyc" | "java-class" => "It contains compiled code that cannot be read, so what it would do is not known.",
        "archive" => "It contains a packed file whose content was not checked.",
        "base64" => "It contains a long block of encoded data whose meaning does not show.",
        "padding" => "It contains a very long blank stretch that can push text out of view.",
        "link-escape" => "It contains a link out of its folder, so using it could reach files elsewhere.",
        "large-file" => "It contains a large file, and a very large file is only checked in part.",
        "unreadable" | "limit" | "reserved-name" => {
            "A part of it could not be checked, so what that part would do is not known."
        }
        _ => "It could change what the agent does, or what runs on this computer, in ways you did not expect.",
    }
}

/// Text from disk, fit for HTML: characters that hide or reorder text show as marks.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() || crate::guard_hook::invisible(c) => {
                out.push_str(&format!("<span class=\"mark\">U+{:04X}</span>", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// The home folder written as `~`.
fn tilde(text: &str, home: &Path) -> String {
    let mut text = text.to_owned();
    let spelled = [super::place_of(home), home.to_string_lossy().into_owned()];
    for home in spelled.iter().map(|h| h.trim_end_matches(['/', '\\'])).filter(|h| h.len() > 1) {
        let fold = |s: &str| if cfg!(windows) { s.to_ascii_lowercase() } else { s.to_owned() };
        let wanted = fold(home);
        let mut from = 0;
        while let Some(at) = fold(&text)[from..].find(&wanted).map(|at| at + from) {
            let end = at + home.len();
            // `/home/an` is not the start of `/home/anna`.
            if text[end..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-') {
                from = end;
            } else {
                text.replace_range(at..end, "~");
                from = at + 1;
            }
        }
    }
    text
}

/// Where the address at the start of `text` ends: at a mark around it, a comma or a bracket it did
/// not open.
fn end_of_address(text: &str) -> usize {
    let (mut round, mut square) = (0usize, 0usize);
    for (count, (at, c)) in text.char_indices().enumerate() {
        match c {
            '(' => round += 1,
            '[' => square += 1,
            ')' if round > 0 => round -= 1,
            ']' if square > 0 => square -= 1,
            ')' | ']' | ',' | '"' | '\'' | '<' | '>' | '`' | '|' | '{' | '}' | '\\' | '^' => return at,
            c if c.is_control() => return at,
            _ => {}
        }
        if count == ADDRESS_READ {
            return at;
        }
    }
    text.len()
}

/// The URL at the start of `piece` without user info, query and fragment. `piece` runs up to the
/// next white space or address. None when in doubt whether a password would show.
fn bare_url(piece: &str) -> Option<String> {
    let url = &piece[..end_of_address(piece)];
    let (scheme, rest) = url.split_once("://")?;
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    // An `@` further on can end a password that holds `/`, `,` or the like. Only a plain host name
    // can't be the start of one: `unpkg.com/@scope/name`.
    let after = &piece[scheme.len() + 3 + authority.len()..];
    if after.contains('@') && (authority.contains(['@', ':']) || !authority.contains('.')) {
        return None;
    }
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let port = host.rsplit_once(':').filter(|_| !host.ends_with(']'));
    if port.is_some_and(|(_, port)| !port.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    Some(format!("{}://{host}{path}", scheme.to_ascii_lowercase()))
}

fn capped(text: String) -> String {
    match text.char_indices().nth(ADDRESS_CHARS) {
        Some((at, _)) => format!("{}...", &text[..at]),
        None => text,
    }
}

/// Path segments that could be a key, as `…`.
fn without_keys(path: &str) -> String {
    let key = |part: &str| {
        let length = part.chars().count();
        let mixed = part.chars().any(char::is_alphabetic) && part.chars().any(|c| c.is_ascii_digit());
        length >= 32 || length >= 20 && mixed || redact(part) != part
    };
    path.split('/').map(|part| if key(part) { "\u{2026}" } else { part }).collect::<Vec<_>>().join("/")
}

/// A URL from `bare_url` with the keys in its path hidden.
fn hidden_keys(url: &str) -> String {
    let start = url.find("://").map_or(0, |at| at + 3);
    let path = start + url[start..].find('/').unwrap_or(url.len() - start);
    redact(&format!("{}{}", &url[..path], without_keys(&url[path..])))
}

/// The http and https addresses named in `text`.
fn addresses(text: &str, found: &mut BTreeSet<String>) {
    for chunk in text.split(char::is_whitespace) {
        let low = chunk.to_ascii_lowercase();
        let starts: Vec<usize> = low
            .match_indices("http")
            .map(|(at, _)| at)
            .filter(|&at| low[at..].starts_with("http://") || low[at..].starts_with("https://"))
            .collect();
        let ends = starts.iter().skip(1).copied().chain([chunk.len()]);
        for (&at, end) in starts.iter().zip(ends) {
            let Some(mut url) = bare_url(&chunk[at..end]) else { continue };
            // Punctuation of the sentence or markup around it.
            url.truncate(url.trim_end_matches(['.', ';', ':', '!', '*', '(', '[']).len());
            let host = url.split_once("://").map_or("", |(_, rest)| rest);
            if host.starts_with(|c: char| c.is_alphanumeric() || c == '[' || c == '$') {
                found.insert(capped(hidden_keys(&url)));
            }
        }
    }
}

/// A repository or homepage as a file names it, without user names or passwords.
fn source_of(text: &str) -> Option<String> {
    let text = text.trim();
    let bare = if text.contains("://") {
        hidden_keys(&bare_url(text)?)
    } else {
        let text = &text[..text.find(['?', '#']).unwrap_or(text.len())];
        redact(&without_keys(text.rsplit_once('@').map_or(text, |(_, rest)| rest)))
    };
    (!bare.is_empty()).then(|| capped(bare))
}

/// Where a folder says it comes from.
fn named_source(folder: &Path) -> Option<String> {
    let read = |name: &str| {
        let path = folder.join(name);
        if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
            return None;
        }
        read_start(&path, CONFIG_BYTES).ok()
    };
    for manifest in [".claude-plugin/plugin.json", "package.json"] {
        let Some(value) = read(manifest).and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else {
            continue;
        };
        let named = ["repository", "homepage"]
            .iter()
            .find_map(|key| value[*key].as_str().or_else(|| value[*key]["url"].as_str()).and_then(source_of));
        if named.is_some() {
            return named;
        }
    }
    let config = read(".git/config")?;
    let (mut remote, mut first) = (String::new(), None);
    for line in String::from_utf8_lossy(&config).lines().map(str::trim) {
        if line.starts_with('[') {
            remote = line.to_owned();
        } else if remote.starts_with("[remote ")
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "url"
            && let Some(url) = source_of(value)
        {
            if remote == "[remote \"origin\"]" {
                return Some(url);
            }
            first.get_or_insert(url);
        }
    }
    first
}

struct Found {
    id: &'static str,
    title: String,
    file: String,
    line: Option<u32>,
}

#[derive(Default)]
struct Contents {
    source: Option<String>,
    addresses: BTreeSet<String>,
    findings: Vec<Found>,
    notes: Vec<&'static str>,
}

fn read_addresses(path: &Path, size: u64, contents: &mut Contents) {
    const CUT: &str = "Of files over 4 MB, only the first 4 MB were read for addresses.";
    const UNREAD: &str = "Some files could not be read for addresses.";
    if size > READ_CAP && !contents.notes.contains(&CUT) {
        contents.notes.push(CUT);
    }
    match read_start(path, READ_CAP) {
        Ok(bytes) => addresses(&String::from_utf8_lossy(&bytes), &mut contents.addresses),
        Err(_) if !contents.notes.contains(&UNREAD) => contents.notes.push(UNREAD),
        Err(_) => {}
    }
}

fn read_folder(folder: &Path, contents: &mut Contents) {
    match below(folder) {
        Ok(files) => {
            for file in files.iter().filter(|f| !f.link) {
                read_addresses(&file.path, file.size, contents);
            }
        }
        Err(_) => contents.notes.push("Not all of its files could be read for addresses."),
    }
    contents.source = contents.source.take().or_else(|| named_source(folder));
}

fn read_source(kind: Kind, source: &Source) -> Contents {
    let mut contents = Contents::default();
    match source {
        Source::Waiting(_) | Source::Unread(_) => {}
        Source::Folder(folder) => {
            read_folder(folder, &mut contents);
            contents.findings = check_skill(folder)
                .into_iter()
                .map(|f| Found { id: f.id, title: f.title, file: f.file, line: f.line })
                .collect();
        }
        Source::File(path) => {
            read_addresses(path, path.metadata().map_or(0, |m| m.len()), &mut contents);
            if kind == Kind::Agent {
                contents.findings = check_one(path)
                    .into_iter()
                    .map(|f| Found { id: f.id, title: f.title, file: f.file, line: f.line })
                    .collect();
            } else if kind == Kind::Skill {
                contents.notes.push("Our check reads skill folders only; it was not run on this single file.");
            }
        }
        Source::Text { text, files } => {
            let value: Value = serde_json::from_str(text).unwrap_or_default();
            let entry = &value["entry"];
            // Only what is run or contacted: never `env` or `headers`.
            let args = entry["args"].as_array().into_iter().flatten();
            let words: Vec<&str> = std::iter::once(&entry["command"]).chain(args).filter_map(Value::as_str).collect();
            let commands = project::commands(source);
            let more = commands.iter().flat_map(|command| command.split_whitespace());
            for word in words.iter().copied().chain(entry["url"].as_str()).chain(more) {
                addresses(word, &mut contents.addresses);
            }
            let run = words.join(" ");
            if std::iter::once(&run).chain(&commands).any(|run| run.lines().any(pipes_remote_script)) {
                contents.findings.push(Found {
                    id: "remote-script",
                    title: "starts by downloading a script and running it".to_owned(),
                    file: "its configuration entry".to_owned(),
                    line: None,
                });
            }
            for path in files {
                if path.is_dir() {
                    read_folder(path, &mut contents);
                } else if path.is_file() {
                    read_addresses(path, path.metadata().map_or(0, |m| m.len()), &mut contents);
                }
            }
        }
    }
    contents
}

/// The item's files, read only while they are the ones the log line was about.
fn contents_of(
    kind: Kind,
    place: &str,
    name: &str,
    logged: Option<&str>,
    found: &[Item],
) -> Result<Contents, &'static str> {
    let logged = logged.ok_or(NO_FINGERPRINT)?;
    let key = key_of(kind, place, name);
    let direct = if place == UNSEEN {
        Some(Source::Text { text: format!("unseen:{name}"), files: Vec::new() })
    } else if matches!(kind, Kind::Mcp | Kind::Project) {
        None
    } else if Path::new(place).is_dir() {
        Some(Source::Folder(place.into()))
    } else {
        Some(Source::File(place.into()))
    };
    let same = |source: &Source| digest::of(source).is_ok_and(|d| d.value == logged);
    let source = found
        .iter()
        .filter(|item| item.key() == key)
        .map(|item| item.source.clone())
        .chain(direct)
        .find(same)
        .ok_or(NOT_READ)?;
    if digest::of(&source).is_ok_and(|d| d.is_partial()) {
        return Err(TOO_BIG);
    }
    let contents = read_source(kind, &source);
    // It may have changed while it was read.
    if same(&source) { Ok(contents) } else { Err(NOT_READ) }
}

fn row(out: &mut String, label: &str, value: &str) {
    out.push_str(&format!("<dt>{label}</dt><dd>{}</dd>\n", escape(value)));
}

/// A list of values already fit for HTML, cut after `most`.
fn list(out: &mut String, label: &str, values: impl ExactSizeIterator<Item = String>, most: usize) {
    let more = values.len().saturating_sub(most);
    out.push_str(&format!("<dt>{label}</dt><dd><ul>\n"));
    for value in values.take(most) {
        out.push_str(&format!("<li>{value}</li>\n"));
    }
    if more > 0 {
        out.push_str(&format!("<li>and {more} more</li>\n"));
    }
    out.push_str("</ul></dd>\n");
}

fn html(places: &Places, store: Option<&Store>, app_version: &str) -> String {
    let log: &[Line] = store.map_or(&[], |s| &s.log);
    let mut groups: BTreeMap<(Kind, &str, &str, Option<&str>), Vec<&Line>> = BTreeMap::new();
    for line in log {
        groups.entry((line.kind, &line.place, &line.name, line.digest.as_deref())).or_default().push(line);
    }
    let projects = log.iter().filter(|line| line.kind == Kind::Project).map(|line| line.place.as_str());
    let found = find_again(places, log.iter().map(|line| line.place.as_str()), projects);

    let mut out = String::from(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\n\
         <title>Hyper-0x: blocked items</title>\n<style>\n\
         body{color:#000;background:#fff;font:14px/1.4 sans-serif;max-width:52em;margin:2em auto;padding:0 1em;\
         overflow-wrap:anywhere}\n\
         section{border-top:1px solid #000;margin-top:1.5em}\ndt{font-weight:bold;margin-top:.5em}\n\
         dd{margin-left:1.5em}\nul{margin:0;padding-left:1.2em}\n.mark{border:1px solid #000;font:12px monospace}\n\
         @media print{body{max-width:none;margin:0;padding:0}h2{break-after:avoid}}\n\
         </style>\n</head>\n<body>\n<h1>Hyper-0x: blocked items</h1>\n<dl>\n",
    );
    let app: String = app_version.chars().take(64).collect();
    row(&mut out, "App version", if app.is_empty() { "not given" } else { &app });
    row(&mut out, "Core version", env!("CARGO_PKG_VERSION"));
    row(&mut out, "Computer", &crate::platform::hostname());
    let period = match (log.first(), log.last()) {
        (Some(first), Some(last)) => format!("{} to {}", when(first.time), when(last.time)),
        _ => "nothing is logged".to_owned(),
    };
    row(&mut out, "Period", &period);
    for (kind, label) in [
        (Kind::Skill, "Skills"),
        (Kind::Plugin, "Plugins"),
        (Kind::Mcp, "MCP servers"),
        (Kind::Agent, "Agents"),
        (Kind::Project, "Project settings"),
    ] {
        let items: BTreeSet<_> = groups.keys().filter(|k| k.0 == kind).map(|k| (k.1, k.2)).collect();
        let times = log.iter().filter(|line| line.kind == kind).count();
        row(&mut out, label, &format!("items: {}, log entries: {times}", items.len()));
    }
    let blocks = store.map_or(0, |s| s.blocks);
    row(&mut out, "Counted in all", &format!("{blocks} (the log keeps the last 200 entries)"));
    out.push_str(&format!("</dl>\n<p>{NOTICE}</p>\n"));

    for ((kind, place, name, logged), lines) in &groups {
        let entry = store.and_then(|s| s.entries.get(&key_of(*kind, place, name)));
        let shown = |text: &str| tilde(text, &places.home);
        out.push_str(&format!("<section>\n<h2>{}: {}</h2>\n<dl>\n", kind_name(*kind), escape(&redact(name))));
        list(
            &mut out,
            "Date and time",
            lines.iter().map(|line| {
                let action = match line.action {
                    Action::Held => "put on hold",
                    Action::Stopped => "a use was stopped",
                };
                format!("{}: {action} because {}", when(line.time), reason_name(line.reason))
            }),
            lines.len(),
        );
        row(&mut out, "Name", &redact(name));
        row(&mut out, "Kind", kind_name(*kind));
        row(&mut out, "Agent", entry.map(|e| e.agent).unwrap_or_default().name());
        let scope = match entry.map(|e| e.project) {
            Some(true) => "project",
            Some(false) => "personal",
            None => "unknown",
        };
        row(&mut out, "Project or personal", &format!("{scope}, {}", redact(&shown(place))));
        let contents = contents_of(*kind, place, name, *logged, &found);
        match &contents {
            Ok(contents) => {
                let source = contents.source.as_deref().map_or_else(|| "unknown".to_owned(), shown);
                row(&mut out, "Source", &source);
                let addresses = contents.addresses.iter().map(|a| escape(&shown(a)));
                if contents.addresses.is_empty() {
                    row(&mut out, "Addresses it contains", "none found");
                } else {
                    list(&mut out, "Addresses it contains", addresses, MAX_ADDRESSES);
                }
                if contents.findings.is_empty() {
                    row(&mut out, "What was found", "our check reported nothing");
                } else {
                    let findings = contents.findings.iter().map(|f| {
                        let line = f.line.map_or_else(String::new, |l| format!(", line {l}"));
                        escape(&format!("{}: {}{line}", redact(&f.title), redact(&shown(&f.file))))
                    });
                    list(&mut out, "What was found", findings, MAX_FINDINGS);
                }
                for note in &contents.notes {
                    row(&mut out, "Note", note);
                }
            }
            Err(why) => {
                row(&mut out, "Source", "unknown");
                row(&mut out, "What was found", why);
            }
        }
        let mut effects: Vec<&str> =
            contents.as_ref().map(|c| c.findings.iter().map(|f| effect(f.id)).collect()).unwrap_or_default();
        effects.sort_unstable();
        effects.dedup();
        if effects.is_empty() {
            effects.push(effect(""));
        }
        list(&mut out, "How it can affect you", effects.iter().map(|e| escape(e)), effects.len());

        let mut did = Vec::new();
        if lines.iter().any(|line| line.action == Action::Held) {
            did.push("put it on hold".to_owned());
        }
        let stops = lines.iter().filter(|line| line.action == Action::Stopped).count();
        if stops > 0 {
            did.push(format!("stopped a use {stops} time{}", if stops == 1 { "" } else { "s" }));
        }
        if let Some(entry) = entry {
            let on_hold = entry.held.as_ref().is_some_and(|h| h.digest.as_deref() == *logged);
            let there = store.and_then(|s| decisions::elsewhere(s, entry));
            if entry.blocked || matches!(there, Some((Verdict::Blocked, _))) {
                did.push("blocked it".to_owned());
            } else if lines.iter().any(|l| l.reason != Reason::Tool)
                && entry.reviewed
                && logged.is_some()
                && entry.allowed.as_deref() == *logged
                && !on_hold
            {
                did.push("allowed it later".to_owned());
            }
        }
        row(&mut out, "What the app did", &did.join("; "));
        row(&mut out, "Fingerprint", logged.unwrap_or("none was taken"));
        out.push_str("</dl>\n</section>\n");
    }
    out.push_str("</body>\n</html>\n");
    out
}
