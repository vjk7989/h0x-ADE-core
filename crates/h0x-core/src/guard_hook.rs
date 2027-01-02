//! `h0x-core guard claude`: the hook Claude Code calls before every action. It reads one JSON event
//! on stdin and says nothing (allowed), `ask` or `deny`. When it can't check, it denies. It never
//! prints `allow`, which would skip Claude's own permission prompt. It needs no core and uses no
//! network. With `--places` it also holds skills and MCP servers the person has not allowed, and
//! writes only the record of what it held.

use crate::extensions::{Launch, check as extensions, decisions};
use crate::guard::{self, Action, Effect, Kind, Origin, Place, RuleSet, Trait};
use crate::guard_shell::{self, Shell};
use crate::paths::Paths;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// The most hook input read; larger is bad input.
const MAX_INPUT: u64 = 16 * 1024 * 1024;
const MAX_SCRIPT: u64 = 256 * 1024;
const MAX_RULES: u64 = 1024 * 1024;
/// The longest target shown in a reason, in characters.
const MAX_TARGET: usize = 120;
/// The longest path of an add-on tool that is looked up on disk; longer ones are judged as text.
const MAX_PATH: usize = 4096;
/// No system opens a path longer than this (32767 UTF-16 units on Windows).
const LONGEST_PATH: usize = 128 * 1024;
/// The most links followed for one path; a longer row is not understood.
const MAX_LINKS: usize = 40;
/// The most texts of one add-on call that are looked up on disk; the rest are judged as text.
const MAX_LOOKUPS: usize = 256;
/// The most relative texts of one add-on call that are tried as a file name.
const MAX_NAMES: usize = 4096;
/// The usual name of the remote-control bridge's folder.
const BRIDGE: &str = ".config/h0x-core/bridge";
/// Places under the home folder that hold keys, besides `KEY_FILES`: a search of a folder above one
/// would show them.
const KEY_PLACES: &[&str] = &[
    ".ssh",
    ".aws",
    ".azure",
    ".kube",
    ".npmrc",
    ".config/gcloud",
    BRIDGE,
    "AppData/Roaming/gcloud",
    "AppData/Roaming/GitHub CLI",
    "AppData/Roaming/h0x-core/bridge",
    "Library/Application Support/h0x-core/bridge",
];

const FAILED: &str = "Hyper-0x couldn't check this action, so it was blocked. You can turn the checker off in \
                      Settings, or with guard = \"off\" in config.toml.";
/// Claude's own tools that change nothing outside the session.
const QUIET: &[&str] = &[
    "Agent",
    "AskUserQuestion",
    "BashOutput",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillBash",
    "KillShell",
    "SendMessage",
    "Skill",
    "SlashCommand",
    "StructuredOutput",
    "SubagentHandback",
    "Task",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskOutput",
    "TaskStop",
    "TaskUpdate",
    "TodoWrite",
    "ToolSearch",
];

#[derive(PartialEq)]
pub(crate) enum Mode {
    Off,
    Watch,
    On,
}

/// `ask` or `deny` and why; None allows.
type Verdict = Option<(&'static str, String)>;

/// `args` is what follows `guard claude`: nothing, or `--places <json>`.
pub fn run(args: &[Option<&str>]) -> i32 {
    std::panic::set_hook(Box::new(|_| {})); // a hook never talks to the agent: stay quiet
    // A value that is missing or not text is denied like any other that can't be read.
    let places = (!args.is_empty()).then(|| args.get(1).copied().flatten().unwrap_or(""));
    let mut event = "PreToolUse";
    let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| answer(places, &mut event)));
    let Some((decision, reason)) = verdict.unwrap_or_else(|_| Some(("deny", FAILED.into()))) else { return 0 };
    let out = if matches!(event, "UserPromptExpansion" | "UserPromptSubmit" | "ConfigChange") {
        json!({"decision": "block", "reason": reason})
    } else {
        json!({"hookSpecificOutput": {
            "hookEventName": event,
            "permissionDecision": decision,
            "permissionDecisionReason": reason,
        }})
    };
    let mut stdout = std::io::stdout().lock();
    if null_output() || writeln!(stdout, "{out}").and_then(|()| stdout.flush()).is_err() {
        let _ = writeln!(std::io::stderr(), "{reason}");
        return 2;
    }
    0
}

/// Rust opens a closed stdout as the null device, so writing to it would seem to work. Claude Code
/// always gives a pipe.
#[cfg(unix)]
fn null_output() -> bool {
    use std::os::fd::AsFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let Ok(output) = std::io::stdout().as_fd().try_clone_to_owned() else { return true };
    let (Ok(output), Ok(null)) = (std::fs::File::from(output).metadata(), std::fs::metadata("/dev/null")) else {
        return false;
    };
    output.file_type().is_char_device() && output.rdev() == null.rdev()
}

#[cfg(not(unix))]
fn null_output() -> bool {
    false
}

/// Reads the event and decides. `event` gets the event's name once it is known.
fn answer(places: Option<&str>, event: &mut &'static str) -> Verdict {
    let failed = || Some(("deny", FAILED.to_owned()));
    let mut raw = Vec::new();
    let mut stdin = std::io::stdin().lock();
    let read = (&mut stdin).take(MAX_INPUT + 1).read_to_end(&mut raw);
    let _ = std::io::copy(&mut stdin, &mut std::io::sink()); // the writer must never see a broken pipe
    let input =
        (read.is_ok() && raw.len() as u64 <= MAX_INPUT).then(|| serde_json::from_slice::<Value>(&raw).ok()).flatten();
    let name = input.as_ref().and_then(|v| match v["hook_event_name"].as_str()? {
        "PreToolUse" => Some("PreToolUse"),
        "PreSkillShellCommand" => Some("PreSkillShellCommand"),
        "UserPromptExpansion" if places.is_some() => Some("UserPromptExpansion"),
        "UserPromptSubmit" if places.is_some() => Some("UserPromptSubmit"),
        "ConfigChange" if places.is_some() => Some("ConfigChange"),
        _ => None,
    });
    // Before anything can fail: the answer has the shape of its event.
    *event = name.unwrap_or(*event);
    // An ordinary session's prompt is never held up, whatever can't be read.
    if name == Some("UserPromptSubmit") && input.as_ref().is_some_and(|v| !v["agent_type"].is_string()) {
        return None;
    }
    // Only a project's settings are looked at; a change that does not say what it is of is kept out.
    if let (Some("ConfigChange"), Some(input)) = (name, &input) {
        match input["source"].as_str() {
            Some("project_settings" | "local_settings") => {}
            Some("user_settings" | "policy_settings" | "skills") => return None,
            _ => return failed(),
        }
    }
    // With nowhere to look for the setting, it can't be read.
    if !config_findable() {
        return failed();
    }
    let Ok(mut paths) = Paths::from_env_for(false) else { return failed() };
    let launch = match places.map(serde_json::from_str::<Launch>) {
        Some(Ok(launch)) => {
            (paths.config, paths.state) = (launch.config.clone(), launch.state.clone());
            Some(launch)
        }
        Some(Err(_)) => return failed(),
        None => None,
    };
    let mode = mode(&paths.config);
    // The launch asked for the hold: only a config that loads and says otherwise takes it away.
    let hold =
        launch.filter(|_| !crate::config::load(&paths.config).is_ok_and(|config| config.extension_hold != Some(true)));
    if mode == Mode::Off && hold.is_none() {
        return None;
    }
    let guard_alone_watches = mode == Mode::Watch && hold.is_none();
    let (Some(name), Some(input)) = (name, &input) else {
        return if guard_alone_watches { None } else { failed() };
    };
    if let Some(launch) = &hold {
        match extensions::check(&launch.places, &launch.state, input) {
            Some(None) => {}
            Some(denied) => return denied,
            None => return failed(),
        }
    }
    // The guard's rules are about tools.
    if matches!(name, "UserPromptExpansion" | "UserPromptSubmit" | "ConfigChange") {
        return None;
    }
    // With the guard off or watching, the hold still needs the protected files left alone.
    let verdict = check(input, &paths, mode != Mode::On && hold.is_some()).unwrap_or_else(failed);
    if guard_alone_watches { None } else { verdict }
}

/// Does anything say where `config.toml` would be?
fn config_findable() -> bool {
    let names: &[&str] =
        if cfg!(windows) { &["XDG_CONFIG_HOME", "APPDATA", "USERPROFILE"] } else { &["XDG_CONFIG_HOME", "HOME"] };
    names.iter().any(|name| variable(name).is_some_and(|value| absolute(&value)))
}

/// The `guard` setting. No setting is off; a config that can't be read, or any other value, is on.
pub(crate) fn mode(config: &Path) -> Mode {
    let Ok(config) = crate::config::load(config) else { return Mode::On };
    match config.guard {
        None => Mode::Off,
        Some(value) => match value.as_str() {
            Some("off") => Mode::Off,
            Some("watch") => Mode::Watch,
            _ => Mode::On,
        },
    }
}

/// None when the event lacks something the check needs, or can't be followed.
fn check(input: &Value, paths: &Paths, protection_only: bool) -> Option<Verdict> {
    let tool = input["tool_name"].as_str().filter(|t| !t.is_empty())?;
    let args = input["tool_input"].as_object()?;
    let cwd = input["cwd"].as_str().filter(|c| absolute(c))?;
    let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).ok().filter(|h| absolute(h))?;
    let mut place = Place { project: String::new(), home: String::new() };
    place.home = home.replace('\\', "/");
    place.home = guard_shell::resolve(&place.home, "/", &place);
    let cwd = guard_shell::resolve(cwd, "/", &place);
    let project = std::env::var("CLAUDE_PROJECT_DIR").ok().filter(|p| absolute(p));
    place.project = project.map_or_else(|| cwd.clone(), |p| guard_shell::resolve(&p, "/", &place));

    // Every key and value once: an add-on call can hold the same text a hundred thousand times.
    let mut texts = Vec::new();
    args.iter().for_each(|(key, value)| {
        texts.push((key.as_str(), false));
        collect(value, &mut texts);
    });
    let mut seen = HashSet::new();
    texts.retain(|text| seen.insert(*text));
    let with_keys: Vec<&str> = texts.iter().map(|(t, _)| *t).filter(|t| guard_shell::has_secret(t)).collect();

    // Where the launch says our folders are, whatever the environment says now.
    let env = |name: &str| {
        let ours = match name {
            guard_shell::OUR_CONFIG => &paths.config,
            guard_shell::OUR_STATE => &paths.state,
            _ => return variable(name),
        };
        ours.parent()?.parent()?.to_str().map(str::to_owned)
    };
    let links = Links::new(&place, &paths.config, &paths.state, &env)?;
    let guarded = guard_shell::guards(&place, &env);
    let secret = !with_keys.is_empty();
    let call = Call { tool, args, texts: &texts, secret, cwd: &cwd, place: &place, guarded: &guarded, env: &env };
    let mut raws = Vec::new();
    let mut actions = actions(&call, &links, &mut raws)?;
    links.follow(&mut actions, &raws)?;

    // The keys themselves, so none is shown in any case of its letters.
    let keys: Vec<String> = with_keys
        .iter()
        .flat_map(|t| t.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')))
        .filter(|word| guard_shell::has_secret(word))
        .map(str::to_lowercase)
        .collect();
    Some(decide(&actions, &keys, &place, &paths.config, protection_only))
}

fn absolute(path: &str) -> bool {
    path.starts_with('/') || Path::new(path).is_absolute()
}

/// One tool call.
struct Call<'a> {
    tool: &'a str,
    args: &'a Map<String, Value>,
    /// Every key (false) and string value (true) of `args`, once.
    texts: &'a [(&'a str, bool)],
    /// Does any of them hold a key?
    secret: bool,
    cwd: &'a str,
    place: &'a Place,
    /// Is a resolved path one of the protected files?
    guarded: &'a dyn Fn(&str) -> bool,
    env: &'a dyn Fn(&str) -> Option<String>,
}

/// What one tool call does; None when a field it needs is missing or of the wrong type. `raws` gets
/// each path of a file tool both resolved and as written.
fn actions(call: &Call, links: &Links, raws: &mut Vec<(String, String)>) -> Option<Vec<Action>> {
    let &Call { tool, args, texts, secret, cwd, place, env, .. } = call;
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    let optional = |key: &str| match args.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(value) => value.as_str().map(Some),
    };
    let full = |path: &str| guard_shell::resolve(path, cwd, place);
    let mcp = tool.strip_prefix("mcp__");
    let mut found = Vec::new();
    if let Some(command) = text("command") {
        let shell = if tool == "PowerShell" { Shell::PowerShell } else { Shell::Posix };
        let (read, written) = guard_shell::read_with_raws(command, shell, cwd, place, env, &script);
        found = read;
        raws.extend(written);
        if hidden(command) {
            if found.is_empty() {
                found.push(Action::new(Kind::CommandRun));
            }
            found[0].traits.insert(Trait::Unreadable);
        }
        if matches!(tool, "Bash" | "PowerShell") {
            return Some(found);
        }
    }
    let mut path_of = |path: &str| {
        let resolved = full(path);
        raws.push((resolved.clone(), guard_shell::unresolved(path, cwd, place)));
        resolved
    };
    match tool {
        "Bash" | "PowerShell" => return None,
        "Read" | "NotebookRead" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let mut any = false;
            for field in ["file_path", "notebook_path"] {
                let Some(shown) = optional(field)? else { continue };
                any = true;
                let path = path_of(shown);
                let action = match tool {
                    "Read" | "NotebookRead" => file_read(path, place),
                    _ => written(&path, place, env),
                };
                found.push(disguised(action, shown));
            }
            if !any {
                return None;
            }
        }
        "Grep" | "Glob" => {
            let pattern = text("pattern")?;
            let path = optional("path")?;
            let names = if tool == "Glob" { Some(pattern) } else { optional("glob")? };
            let mut base = cwd.to_owned();
            if let Some(path) = path {
                base = path_of(path);
                found.push(disguised(file_read(base.clone(), place), path));
            }
            if tool == "Grep" {
                // A search shows what files hold, also when the folder it is given is a link.
                let from = guard_shell::unresolved(path.unwrap_or(cwd), cwd, place);
                let mut roots = links.names(&from, false)?;
                roots.push(base.clone());
                if roots.iter().any(|root| links.holds_keys(root)) {
                    let mut read = file_read(base.clone(), place);
                    read.traits.insert(Trait::Secret);
                    found.push(read);
                }
            }
            if let Some(names) = names {
                // The whole text, and each name in a list such as `{.env,*.toml}`.
                let parts = names.split(['{', '}', ',', ' ']).filter(|part| !part.is_empty() && *part != names);
                let mut seen = HashSet::new();
                for name in std::iter::once(names).chain(parts).filter(|name| seen.insert(*name)) {
                    // `.env*` names `.env` itself.
                    let name = name.strip_suffix(".env*").map_or_else(|| name.to_owned(), |head| format!("{head}.env"));
                    let target = guard_shell::resolve(&name, &base, place);
                    if guard_shell::secret_file(&target, place) {
                        found.push(file_read(target, place));
                    }
                }
            }
        }
        "WebFetch" => {
            let url = text("url")?;
            let mut fetch = net_get(url);
            if fetch.host.is_none() {
                fetch.traits.insert(Trait::Unreadable);
            }
            found.push(disguised(fetch, url));
        }
        "WebSearch" => found.push(tool_call(None, tool, guard_shell::has_secret(text("query")?))),
        _ if mcp.is_some() => {
            // A name of another shape is checked all the same, under what there is of it.
            let (server, name) = mcp?.split_once("__").unwrap_or(("", mcp?));
            let call_at = found.len();
            found.push(tool_call(Some(server), name, secret));
            let mut looks = Looks::default();
            for &(value, _) in texts.iter().filter(|(_, is_value)| *is_value) {
                let first = found.len();
                add_on_text(value, call, links, &mut looks, &mut found)?;
                if hidden(value)
                    && let Some(action) = found.get_mut(first)
                {
                    action.traits.insert(Trait::Unreadable);
                }
            }
            if looks.missed {
                found[call_at].traits.insert(Trait::Unreadable);
            }
        }
        _ if QUIET.contains(&tool) => {}
        _ => found.push(tool_call(None, tool, secret)),
    }
    Some(found)
}

/// `action`, marked when the text it is made from can disguise itself.
fn disguised(mut action: Action, text: &str) -> Action {
    if hidden(text) {
        action.traits.insert(Trait::Unreadable);
    }
    action
}

/// What a string given to an add-on tool points at: a web address, or a secret or protected file.
fn add_on_text(value: &str, call: &Call, links: &Links, looks: &mut Looks, found: &mut Vec<Action>) -> Option<()> {
    let &Call { cwd, place, .. } = call;
    let value = value.trim();
    if value.is_empty() || value.contains(['\n', '\r']) {
        return Some(());
    }
    let starts = |head: &str| value.get(..head.len()).is_some_and(|h| h.eq_ignore_ascii_case(head));
    if starts("http://") || starts("https://") {
        let fetch = net_get(value);
        if fetch.host.is_some() {
            found.push(fetch);
        }
        return Some(());
    }
    let file;
    let value = if starts("file:") {
        file = file_address(&value[5..]);
        &file
    } else if value.contains("://") {
        return Some(());
    } else {
        value
    };
    let path = guard_shell::resolve(value, cwd, place);
    if path.len() > LONGEST_PATH {
        return Some(());
    }
    if guard_shell::secret_file(&path, place) {
        found.push(file_read(path.clone(), place));
    }
    // Every text is checked for a protected file; only the look through links is bounded.
    if (call.guarded)(&path) {
        let mut write = Action::new(Kind::FileWrite);
        write.path = Some(path.clone());
        write.traits.insert(Trait::GuardChange);
        found.push(write);
    }
    // A network share is not looked at: the check makes no network calls.
    if path.starts_with("//") {
        return Some(());
    }
    if path.len() > MAX_PATH {
        // Not walked, but Windows may open it, through a link too.
        looks.missed |= Path::new(&path).symlink_metadata().is_ok();
        return Some(());
    }
    let named = value.starts_with(['/', '~']) || Path::new(value).is_absolute();
    // An overlong spelling is not walked part by part.
    let from = if value.len() > MAX_PATH { path.clone() } else { guard_shell::unresolved(value, cwd, place) };
    if !named {
        looks.names += 1;
        if looks.names > MAX_NAMES {
            looks.missed = true;
            return Some(());
        }
        if Path::new(&from).symlink_metadata().is_err() {
            return Some(());
        }
    }
    if looks.disk == MAX_LOOKUPS {
        looks.missed = true;
        return Some(());
    }
    looks.disk += 1;
    let mut targets = links.spellings(&path, &from, false)?;
    targets.push(path);
    for target in targets {
        if guard_shell::secret_file(&target, place) {
            found.push(file_read(target.clone(), place));
        }
        let write = written(&target, place, call.env);
        if write.traits.contains(&Trait::GuardChange) {
            found.push(write);
        }
    }
    Some(())
}

/// The disk lookups one add-on call has used, and whether one was left out.
#[derive(Default)]
struct Looks {
    disk: usize,
    names: usize,
    missed: bool,
}

/// The path of a `file:` address, without its `file:`.
fn file_address(rest: &str) -> String {
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let rest = match rest.strip_prefix("//") {
        // `file:///x` and `file://localhost/x` are this machine; another name is a share.
        Some(after) if after.starts_with('/') => after,
        Some(after) if after.get(..10).is_some_and(|h| h.eq_ignore_ascii_case("localhost/")) => &after[9..],
        _ => rest,
    };
    let mut bytes = Vec::with_capacity(rest.len());
    let mut left = rest.as_bytes();
    while let [first, after @ ..] = left {
        let decoded = match (first, after) {
            (b'%', [a, b, ..]) => {
                (*a as char).to_digit(16).zip((*b as char).to_digit(16)).map(|(a, b)| (a * 16 + b) as u8)
            }
            _ => None,
        };
        bytes.push(decoded.unwrap_or(*first));
        left = if decoded.is_some() { &after[2..] } else { after };
    }
    let path = String::from_utf8_lossy(&bytes).into_owned();
    // `/C:/x` is the Windows path `C:/x`.
    match path.as_bytes() {
        [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => path[1..].to_owned(),
        _ => path,
    }
}

/// Every string in `value`: keys marked false, values true.
fn collect<'a>(value: &'a Value, into: &mut Vec<(&'a str, bool)>) {
    match value {
        Value::String(s) => into.push((s, true)),
        Value::Array(items) => items.iter().for_each(|item| collect(item, into)),
        Value::Object(object) => object.iter().for_each(|(key, item)| {
            into.push((key, false));
            collect(item, into);
        }),
        _ => {}
    }
}

fn file_read(path: String, place: &Place) -> Action {
    let mut action = Action::new(Kind::FileRead);
    if guard_shell::secret_file(&path, place) {
        action.traits.insert(Trait::Secret);
    }
    action.path = Some(path);
    action
}

/// A write of the resolved `path`, with the traits the shell reader gives a redirect to it.
fn written(path: &str, place: &Place, env: &dyn Fn(&str) -> Option<String>) -> Action {
    let redirect = format!("> '{}'", path.replace('\'', r"'\''"));
    let actions = guard_shell::read(&redirect, Shell::Posix, &place.project, place, env, &|_| None);
    actions.into_iter().find(|a| a.kind == Kind::FileWrite).unwrap_or_else(|| {
        let mut action = Action::new(Kind::FileWrite);
        action.path = Some(path.to_owned());
        action
    })
}

fn net_get(url: &str) -> Action {
    let mut action = Action::new(Kind::NetGet);
    action.host = guard_shell::host(url);
    if guard_shell::data_in_url(url) {
        action.traits.insert(Trait::DataInUrl);
    }
    if guard_shell::has_secret(url) {
        action.traits.insert(Trait::Secret);
    }
    action
}

fn tool_call(server: Option<&str>, tool: &str, secret: bool) -> Action {
    let mut action = Action::new(Kind::ToolCall);
    action.server = server.map(str::to_owned);
    action.tool = Some(tool.to_owned());
    if secret {
        action.traits.insert(Trait::Secret);
    }
    action
}

/// An environment variable of the agent (Windows ignores the case of its name).
fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// The text of a script about to run: a regular file that is not too big and not binary.
fn script(path: &str) -> Option<String> {
    // A network share is not opened: the check makes no network calls.
    if path.starts_with("//") {
        return None;
    }
    let bytes = small_file(Path::new(path), MAX_SCRIPT).ok()?;
    (!bytes.contains(&0)).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// A regular file of at most `max` bytes.
fn small_file(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    // Asked before opening: opening a pipe would wait for its writer.
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(std::io::Error::other("too big"));
    }
    Ok(bytes)
}

/// Where a path really leads: None when nothing is there to reach (a loop of links, or a network
/// share), an error when the row of links is too long to follow.
fn real(path: &str, place: &Place) -> Result<Option<String>, ()> {
    if path.starts_with("//") {
        return Ok(None);
    }
    // `done` holds no link; `todo` is what is left, the next part last.
    let mut done = PathBuf::new();
    let mut todo: Vec<OsString> = Vec::new();
    let mut next = PathBuf::from(path);
    let mut followed = HashSet::new();
    loop {
        for part in next.components().rev() {
            if !matches!(part, Component::Prefix(_) | Component::RootDir) {
                todo.push(part.as_os_str().to_owned());
            }
        }
        if next.has_root() {
            done = next.components().take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir)).collect();
        }
        let link = loop {
            let Some(part) = todo.pop() else { break None };
            if part == ".." {
                done.pop();
            } else if part != "." {
                let at = done.join(&part);
                match std::fs::read_link(&at) {
                    Ok(target) => break Some((at, target)),
                    Err(_) => done = at,
                }
            }
        };
        let Some((at, target)) = link else { break };
        // The same link with the same rest again is a loop: the system opens nothing there.
        if !followed.insert((at, todo.clone())) {
            return Ok(None);
        }
        if followed.len() > MAX_LINKS {
            return Err(());
        }
        let text = target.to_string_lossy().replace('\\', "/");
        if text.starts_with("//") && !text.starts_with("//?/") {
            return Ok(None);
        }
        next = target;
    }
    // The system's own spelling of what exists: letter case and Windows short names.
    let mut below = Vec::new();
    let mut at = done.as_path();
    let full = loop {
        if let Ok(mut full) = std::fs::canonicalize(at) {
            full.extend(below.iter().rev());
            break full;
        }
        match (at.parent(), at.file_name()) {
            (Some(up), Some(name)) => {
                below.push(name);
                at = up;
            }
            _ => break done.clone(),
        }
    };
    Ok(full.to_str().map(|full| guard_shell::resolve(full, "/", place)))
}

/// The folders and files the rules know by name, found where they really are, so that a file
/// reached by its real name is judged by the usual one too.
struct Links<'a> {
    place: &'a Place,
    env: &'a dyn Fn(&str) -> Option<String>,
    /// (real location, usual name), the deepest first.
    bases: Vec<(String, String)>,
}

impl<'a> Links<'a> {
    fn new(
        place: &'a Place,
        config: &Path,
        state: &Path,
        env: &'a dyn Fn(&str) -> Option<String>,
    ) -> Option<Links<'a>> {
        const UNDER_HOME: &[&str] = &[
            ".ssh",
            ".aws",
            ".azure",
            ".kube",
            ".docker",
            ".claude",
            ".claude.json",
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            ".config/gcloud",
            ".config/gh",
            ".config/h0x-core",
            ".config/h0x-ade",
            ".local/state/h0x-core",
            ".local/state/h0x-ade",
            "AppData/Roaming/h0x-core",
            "AppData/Roaming/h0x-ade",
            "AppData/Local/h0x-core",
            "AppData/Local/h0x-ade",
            "Library/Application Support/h0x-core",
            "Library/Application Support/h0x-ade",
        ];
        let mut names = vec![place.project.clone(), place.home.clone()];
        names.extend(UNDER_HOME.iter().map(|name| format!("{}/{name}", place.home)));
        // Folders moved by the environment, the config folder, and the files in the usual ones.
        let moved = variable("CLAUDE_CONFIG_DIR");
        names.extend(moved.iter().map(|dir| guard_shell::resolve(dir, &place.home, place)));
        let claude = moved.unwrap_or_else(|| format!("{}/.claude", place.home));
        names.push(guard_shell::resolve(&format!("{claude}/settings.json"), &place.home, place));
        let files = [
            config.to_owned(),
            config.with_file_name("guard-rules.json"),
            state.join(decisions::FILE),
            state.join("extensions.lock"),
        ];
        let folders = config.parent().into_iter().chain([state]);
        for path in files.iter().map(PathBuf::as_path).chain(folders) {
            names.extend(path.to_str().map(|f| guard_shell::resolve(f, &place.home, place)));
        }
        let mut bases = Vec::new();
        for name in names {
            // A row too long to follow leaves this name as it is; a path through it is denied.
            if let Ok(Some(found)) = real(&name, place) {
                bases.push((found, name));
            }
        }
        // The bridge's folder moved by the environment goes by its usual name.
        let bridge = config.parent().map(|dir| dir.join("bridge"));
        if let Some(bridge) = bridge.as_deref().and_then(Path::to_str)
            && !guard_shell::secret_file(bridge, place)
            && let Ok(Some(found)) = real(&guard_shell::resolve(bridge, &place.home, place), place)
        {
            bases.push((found, format!("{}/{BRIDGE}", place.home)));
        }
        bases.sort_by_key(|(real, _)| std::cmp::Reverse(real.len()));
        Some(Links { place, env, bases })
    }

    /// Is one of the places that hold keys, by its usual name or where it really is, the folder
    /// `root` or inside it?
    fn holds_keys(&self, root: &str) -> bool {
        let root = format!("{}/", root.trim_end_matches('/').to_lowercase());
        let usual = KEY_PLACES.iter().chain(guard_shell::KEY_FILES).map(|name| format!("{}/{name}", self.place.home));
        let moved = self.bases.iter().filter(|(_, name)| guard_shell::secret_file(name, self.place));
        usual.chain(moved.map(|(real, _)| real.clone())).any(|at| format!("{at}/").to_lowercase().starts_with(&root))
    }

    /// The other names of the file `from` leads to that the rules must see, besides `path`: the
    /// one by the deepest usual folder, and any that names something secret or protected. A delete
    /// removes a link, not its target, so only the folder is followed.
    fn spellings(&self, path: &str, from: &str, delete: bool) -> Option<Vec<String>> {
        let mut all = self.names(from, delete)?;
        let mut first = true;
        all.retain(|name| {
            let primary = std::mem::replace(&mut first, false);
            name != path
                && (primary
                    || guard_shell::secret_file(name, self.place)
                    || !written(name, self.place, self.env).traits.is_empty())
        });
        all.dedup();
        Some(all)
    }

    /// Every name of what `from` leads to: by each usual folder, the deepest first, then its own.
    fn names(&self, from: &str, delete: bool) -> Option<Vec<String>> {
        let target = match from.rsplit_once('/') {
            Some((folder, name)) if delete => {
                real(&format!("{folder}/"), self.place).ok()?.map(|f| format!("{}/{name}", f.trim_end_matches('/')))
            }
            _ => real(from, self.place).ok()?,
        };
        let Some(target) = target else { return Some(Vec::new()) };
        let usual = self.bases.iter().filter_map(|(real, name)| {
            let head = target.get(..real.len()).filter(|head| head.eq_ignore_ascii_case(real))?;
            let rest = &target[head.len()..];
            (rest.is_empty() || rest.starts_with('/')).then(|| format!("{name}{rest}"))
        });
        Some(usual.chain([target.clone()]).collect())
    }

    /// Adds, for each file that has another name, the same action under it. None when a row of
    /// links is too long.
    fn follow(&self, actions: &mut Vec<Action>, raws: &[(String, String)]) -> Option<()> {
        // The same thing twice is judged once.
        let mut unique: Vec<Action> = Vec::new();
        let mut seen = HashSet::new();
        for action in actions.drain(..) {
            if seen.insert(format!("{action:?}")) {
                unique.push(action);
            }
        }
        let mut more = Vec::new();
        for action in &unique {
            let (Kind::FileRead | Kind::FileWrite | Kind::FileDelete, Some(path)) = (action.kind, &action.path) else {
                continue;
            };
            let written_as = raws.iter().filter(|(resolved, _)| resolved == path).map(|(_, raw)| raw);
            for from in std::iter::once(path).chain(written_as) {
                for name in self.spellings(path, from, action.kind == Kind::FileDelete)? {
                    let mut other = action.clone();
                    match action.kind {
                        Kind::FileRead => other.traits.extend(file_read(name.clone(), self.place).traits),
                        Kind::FileWrite => other.traits.extend(written(&name, self.place, self.env).traits),
                        _ => {
                            let guarded = written(&name, self.place, self.env).traits.contains(&Trait::GuardChange);
                            other.traits.extend(guarded.then_some(Trait::GuardChange));
                        }
                    }
                    other.path = Some(name);
                    more.push(other);
                }
            }
        }
        *actions = unique;
        actions.append(&mut more);
        Some(())
    }
}

/// `protection_only`: of all rules, only the one about changing the protection itself.
fn decide(actions: &[Action], keys: &[String], place: &Place, config: &Path, protection_only: bool) -> Verdict {
    let mut sets = vec![guard::built_in()];
    let mut ignored = Vec::new();
    let own = if protection_only { Ok(None) } else { personal(config) };
    let broken = match own {
        Ok(set) => {
            ignored.extend(set.iter().flat_map(|s| &s.not_enforced).take(3).cloned());
            sets.extend(set);
            false
        }
        Err(()) => true,
    };
    // One action at a time, to know what each hit is about.
    let mut hits: Vec<_> = actions
        .iter()
        .flat_map(|action| {
            let answer = guard::check(std::slice::from_ref(action), place, &sets);
            answer.hits.into_iter().map(move |hit| (hit, action))
        })
        .filter(|(hit, _)| hit.effect >= Effect::Ask && (!protection_only || hit.id == "guard-change"))
        .collect();
    hits.sort_by_key(|(hit, _)| std::cmp::Reverse(hit.effect));
    let decision = if hits.first()?.0.effect == Effect::Block { "deny" } else { "ask" };
    let mut seen: Vec<&str> = Vec::new();
    let mut reasons = Vec::new();
    for (hit, action) in &hits {
        if seen.len() == 3 || seen.contains(&hit.reason.as_str()) {
            continue;
        }
        seen.push(&hit.reason);
        reasons.push(match target(action, keys) {
            Some(target) => format!("{} ({target}).", hit.reason.trim_end_matches('.')),
            None => hit.reason.clone(),
        });
    }
    if broken {
        reasons.push("Your own rules file could not be read.".into());
    }
    if !ignored.is_empty() {
        reasons.push(format!("Some of your own rules are not in force: {}.", ignored.join(", ")));
    }
    Some((decision, format!("Hyper-0x: {}", reasons.join(" "))))
}

/// The rules of `guard-rules.json` beside the config; None without the file.
fn personal(config: &Path) -> Result<Option<RuleSet>, ()> {
    let bytes = match small_file(&config.with_file_name("guard-rules.json"), MAX_RULES) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    let text = String::from_utf8(bytes).map_err(|_| ())?;
    // Some Windows editors start the file with a byte order mark.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    guard::parse(Origin::Personal, text).map(Some).map_err(|_| ())
}

/// The host, file or package a reason is about, safe to show. A known key is never shown: `keys`
/// are those of this call, lower-case, as a host is.
fn target(action: &Action, keys: &[String]) -> Option<String> {
    let text = action.host.as_ref().or(action.path.as_ref()).or(action.package.as_ref())?;
    let lower = text.to_lowercase();
    if guard_shell::has_secret(text) || keys.iter().any(|key| lower.contains(key)) {
        return None;
    }
    let mut shown = String::new();
    for c in text.chars() {
        let next = if c.is_control() || invisible(c) { format!("<U+{:04X}>", c as u32) } else { c.to_string() };
        if shown.chars().count() + next.len() > MAX_TARGET - 3 {
            shown.push_str("...");
            break;
        }
        shown.push_str(&next);
    }
    Some(shown)
}

/// Characters that show as nothing or reorder what is around them: format characters, line and
/// paragraph separators, fillers, tags and the further variation selectors, which can spell out a
/// text. Not the emoji joiner or U+FE00..U+FE0F.
pub(crate) fn invisible(c: char) -> bool {
    matches!(c, '\u{AD}' | '\u{600}'..='\u{605}' | '\u{61C}' | '\u{6DD}' | '\u{70F}' | '\u{890}'..='\u{891}'
        | '\u{8E2}' | '\u{115F}'..='\u{1160}' | '\u{17B4}'..='\u{17B5}' | '\u{180E}' | '\u{200B}'..='\u{200C}'
        | '\u{200E}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}'
        | '\u{3164}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}' | '\u{110CD}'
        | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}'
        | '\u{E0000}'..='\u{E007F}' | '\u{E0100}'..='\u{E01EF}')
}

/// Holds characters that can disguise what is shown.
fn hidden(text: &str) -> bool {
    text.chars().any(|c| invisible(c) || c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
}
