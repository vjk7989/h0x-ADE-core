//! `claude` and `codex` typed by hand inside a HyperOx terminal (ADR-129). Each core keeps a
//! private folder (`Paths::bin_dir`, marked by `.h0x-shim`) with both names pointing at this
//! program and puts it first on PATH for its own terminals only; `h0x-core` there is this core too,
//! whatever else PATH holds (it hands over to `H0X_CORE_EXE`). Started as one of the two, the
//! program finds the real one further down PATH and runs it. When the core vouches for the terminal,
//! Claude gets HyperOx's hooks as `--settings`, merged into the person's own when they gave one, and
//! Codex a `notify` program unless they have their own, and, in a terminal without a parent, how to
//! open more sessions as `developer_instructions` unless they have their own (Claude is told by its
//! session hook). With `extension_hold` on, Codex gets `-c` flags that switch off what is not allowed
//! (`extensions::codex`). Claude's `--settings` of ours also gets Pavii Memory's hooks when the terminal's
//! environment asks for them. With the `guard` setting on or watch,
//! Claude's `--settings` also gets the security guard's hook; the first Claude launch after that
//! setting was switched off says so once. With `extension_hold` on, Claude starts with what is not
//! allowed switched off (`extensions::launch`). Claude's `--settings` also asks for its full-screen
//! view when the person made no choice about it. Anywhere else it runs the agent unchanged.

use crate::extensions::{Launch, Places, codex, launch as holding};
use crate::paths::Paths;
use serde_json::{Map, Value, json};
use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

/// A folder holding this file is a shim folder: the lookup of the real program skips it.
pub const MARKER: &str = ".h0x-shim";

/// Claude Code's `--settings` JSON for a HyperOx launch. Core sets `H0X_CORE_EXE` in every
/// terminal; Claude runs each hook through a shell, so it is read at run time, never from argv.
/// Always the SessionStart hooks (the session id changes on `/clear` and resume); with
/// `token_saver`, also the PostToolUse hook.
pub fn claude_settings(token_saver: bool) -> String {
    json!({ "hooks": session_hooks(token_saver) }).to_string()
}

/// Add Pavii Memory's four hooks to our own inline `--settings`, `args[1]`, unless Windows would
/// then refuse the line: they are what goes. Like ours they name their folder by variable, so the
/// shell quotes nothing of the path and it never rides in argv. Run after `add_hooks`, which so
/// places the guard as it does without them; a file it put there means the line was full already.
fn add_memory(args: &mut [OsString], real: &Path) {
    let Some(mut settings) = args[1].to_str().and_then(|a| serde_json::from_str::<Value>(a).ok()) else { return };
    for (event, phase) in [
        ("SessionStart", "sessionstart"),
        ("UserPromptSubmit", "prompt"),
        ("Stop", "stop"),
        ("SessionEnd", "sessionend"),
    ] {
        // Claude keeps these for its whole run: they end quietly once memory is removed.
        let command = format!("f=\"$H0X_PAVII_MEMORY_DIR/src/hook.mjs\"; [ ! -f \"$f\" ] || node \"$f\" {phase}");
        let entry = json!({"hooks": [{"type": "command", "command": command, "timeout": 30}]});
        match settings["hooks"][event].as_array_mut() {
            Some(list) => list.push(entry),
            None => settings["hooks"][event] = json!([entry]),
        }
    }
    let without = std::mem::replace(&mut args[1], settings.to_string().into());
    if cfg!(windows) && !fits_command_line(real, args) {
        args[1] = without;
    }
}

/// Whether `H0X_PAVII_MEMORY` is `1` and `H0X_PAVII_MEMORY_DIR` holds the hook. A relative folder
/// does not count: each hook would look for it under the folder Claude then works in.
fn pavii_memory() -> bool {
    std::env::var_os("H0X_PAVII_MEMORY").is_some_and(|v| v == "1")
        && std::env::var_os("H0X_PAVII_MEMORY_DIR")
            .map(PathBuf::from)
            .is_some_and(|dir| dir.is_absolute() && dir.join("src").join("hook.mjs").is_file())
}

/// The `hooks` object of `claude_settings`.
fn session_hooks(token_saver: bool) -> Value {
    let mut hooks = json!({"SessionStart": [
        {"matcher": "clear", "hooks": [{"type": "command", "command": "\"$H0X_CORE_EXE\" handoff"}]},
        {"hooks": [{"type": "command", "command": "\"$H0X_CORE_EXE\" hook session --agent claude", "timeout": 10}]}
    ]});
    if token_saver {
        hooks["PostToolUse"] = json!([{"matcher": "^(Bash|Read|Grep)$", "hooks": [{"type": "command", "command": "\"$H0X_CORE_EXE\" gate", "timeout": 20}]}]);
    }
    hooks
}

/// Whether the person already gave `--settings` (before any `--`): ours are then merged into theirs.
pub fn has_settings<S: AsRef<OsStr>>(args: &[S]) -> bool {
    args.iter()
        .map(|a| a.as_ref().as_encoded_bytes())
        .take_while(|a| *a != b"--")
        .any(|a| a == b"--settings" || a.starts_with(b"--settings="))
}

/// The programs this one stands in for.
const SHIMS: [&str; 2] = ["claude", "codex"];

fn is_named(argv0: &OsStr, name: &str) -> bool {
    Path::new(argv0).file_stem().is_some_and(|s| if cfg!(windows) { s.eq_ignore_ascii_case(name) } else { s == name })
}

/// Whether this process was started as `claude` (its folder's shim link).
pub fn is_claude(argv0: &OsStr) -> bool {
    is_named(argv0, "claude")
}

/// The core's own name: in a shim folder it hands over to the core that made the terminal.
const CORE: &str = "h0x-core";

/// The program this process was started as, when it is one of the shims.
pub fn program(argv0: &OsStr) -> Option<&'static str> {
    SHIMS
        .into_iter()
        .find(|name| is_named(argv0, name))
        .or_else(|| (is_named(argv0, CORE) && core_behind().is_some()).then_some(CORE))
}

/// Whether `exe` lies in a shim folder.
pub(crate) fn shimmed(exe: &Path) -> bool {
    exe.parent().is_some_and(|d| d.join(MARKER).exists())
}

/// The core to hand over to, when this process is the `h0x-core` of a shim folder: the program in
/// `H0X_CORE_EXE`, outside any shim folder. (Linux resolves the link itself: nothing to hand over.)
fn core_behind() -> Option<PathBuf> {
    if !std::env::current_exe().is_ok_and(|me| shimmed(&me)) {
        return None;
    }
    std::env::var_os("H0X_CORE_EXE").map(PathBuf::from).filter(|core| core.is_file() && !shimmed(core))
}

/// Codex `-c` flags that make it run `h0x-core hook session --agent codex '<event>'` after each
/// turn, so the thread id reaches the terminal's label. None when the person has their own
/// `notify` (in `config.toml` of `codex_home`, or on the command line) or when the config cannot
/// be read: theirs is never replaced or shadowed.
fn codex_notify(args: &[OsString], codex_home: Option<&Path>, exe: Option<&OsStr>) -> Vec<OsString> {
    let (Some(home), Some(exe)) = (codex_home, exe.and_then(OsStr::to_str)) else { return Vec::new() };
    if sets(args, "notify") || !lacks(&home.join("config.toml"), "notify") {
        return Vec::new();
    }
    let command = json!([exe, "hook", "session", "--agent", "codex"]);
    vec![OsString::from("-c"), format!("notify={command}").into()]
}

/// The values given to the option `short` / `long` before any `--`, in every spelling.
pub(crate) fn option_values(args: &[OsString], short: &str, long: &str) -> Vec<String> {
    let mut words = args.iter().map(|a| a.to_string_lossy()).take_while(|a| a != "--");
    let mut values = Vec::new();
    while let Some(word) = words.next() {
        if word == short || word == long {
            values.extend(words.next().map(|v| v.into_owned()));
        } else if let Some(v) = word.strip_prefix(long).and_then(|v| v.strip_prefix('=')) {
            values.push(v.to_owned());
        } else if let Some(v) = word.strip_prefix(short) {
            values.push(v.strip_prefix('=').unwrap_or(v).to_owned());
        }
    }
    values
}

/// Where the hold's flags go: before the first `-c` / `--config` of the deepest subcommand that has
/// one, before any `--`; without one, the front.
fn hold_position(args: &[OsString]) -> usize {
    // One missing here makes its value look like a subcommand: ours then go later, still held.
    const TAKE_A_VALUE: &[&str] = &[
        "-c",
        "--config",
        "-m",
        "--model",
        "-p",
        "--profile",
        "-C",
        "--cd",
        "-s",
        "--sandbox",
        "-a",
        "--ask-for-approval",
        "-i",
        "--image",
        "-o",
        "--output-last-message",
        "--add-dir",
        "--enable",
        "--disable",
        "--color",
        "--output-schema",
        "--local-provider",
    ];
    let mut words = args.iter().map(|a| a.to_string_lossy()).take_while(|a| a != "--").enumerate();
    let (mut at, mut found) = (0, false);
    while let Some((i, word)) = words.next() {
        // Any other word may name a subcommand.
        if !word.starts_with('-') {
            found = false;
            continue;
        }
        if !found && (word.starts_with("-c") || word == "--config" || word.starts_with("--config=")) {
            (at, found) = (i, true);
        }
        if TAKE_A_VALUE.contains(&&*word) {
            words.next();
        }
    }
    at
}

/// Whether a `-c` / `--config` of the command line sets `key`, or a part of it (`key.name=`), also
/// for a profile (`profiles.<name>.key=`).
fn sets(args: &[OsString], key: &str) -> bool {
    option_values(args, "-c", "--config").iter().any(|v| {
        let path = v.split('=').next().unwrap_or_default();
        let mut parts = path.split('.').map(|p| p.trim().trim_matches(['"', '\'']));
        match parts.next() {
            Some("profiles") => parts.skip(1).any(|p| p == key),
            first => first == Some(key),
        }
    })
}

/// Whether the Codex config file at `path` surely does not set `key`: it isn't there, or it parses
/// without it, also in its `[profiles.*]` tables (older Codex).
fn lacks(path: &Path, key: &str) -> bool {
    let has = |t: &toml::Table| {
        let profiles = t.get("profiles").and_then(toml::Value::as_table);
        t.contains_key(key)
            || profiles.is_some_and(|p| p.values().any(|v| v.as_table().is_some_and(|v| v.contains_key(key))))
    };
    match std::fs::read_to_string(path) {
        Ok(text) => text.parse::<toml::Table>().is_ok_and(|t| !has(&t)),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Codex `-c developer_instructions=…` holding `hint`. Theirs is never replaced, and `-c` would
/// replace it wherever it stands: None on the command line, in the `system` config, in `config.toml`
/// or a `--profile` file of `codex_home`, or in a `.codex/config.toml` at or above a folder Codex may
/// work in (`cwd`, `--cd`); and none when one of those cannot be read.
fn codex_hint(
    args: &[OsString],
    codex_home: Option<&Path>,
    system: &Path,
    cwd: Option<&Path>,
    hint: &str,
) -> Vec<OsString> {
    const KEY: &str = "developer_instructions";
    let (Some(home), Some(cwd)) = (codex_home, cwd) else { return Vec::new() };
    let profiles = option_values(args, "-p", "--profile").into_iter().map(|p| home.join(format!("{p}.config.toml")));
    // Codex resolves a `--cd` folder before it looks above it: walk the typed path and the real one.
    let mut folders = vec![cwd.to_path_buf()];
    for dir in option_values(args, "-C", "--cd") {
        let typed = cwd.join(dir);
        match typed.canonicalize() {
            Ok(real) => folders.push(real),
            // Nothing there: Codex cannot work in it, so no file hides behind a link.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Vec::new(),
        }
        folders.push(typed);
    }
    let projects = folders.iter().flat_map(|f| f.ancestors()).map(|d| d.join(".codex").join("config.toml"));
    let mut files = [system.to_path_buf(), home.join("config.toml")].into_iter().chain(profiles).chain(projects);
    if sets(args, KEY) || !files.all(|f| lacks(&f, KEY)) {
        return Vec::new();
    }
    vec![OsString::from("-c"), format!("{KEY}={}", json!(hint)).into()]
}

/// Codex's machine-wide config file.
pub(crate) fn system_codex_config() -> PathBuf {
    if cfg!(windows) {
        let data = std::env::var_os("ProgramData").unwrap_or_else(|| "C:/ProgramData".into());
        PathBuf::from(data).join("OpenAI").join("Codex").join("config.toml")
    } else {
        PathBuf::from("/etc/codex/config.toml")
    }
}

/// The sessions hint for a Codex started in this terminal, as Claude's session hook gives it: None
/// when the core does not say in time, or `H0X_SESSIONS_HINT` is `0`.
fn hint_here() -> Option<&'static str> {
    let terminal = std::env::var("H0X_TERMINAL_ID").ok()?;
    let params = json!({"terminal": terminal});
    let record = crate::client::ask_local("terminal.get", params, HINT_LIMIT, HINT_LIMIT).ok()?;
    crate::session_hook::sessions_hint(&record)
}

/// How long a Codex launch may wait to learn whether its terminal has a parent.
const HINT_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);

/// How many shims run above this one (set for the child only; Claude's own children inherit it, so
/// nested launches are legitimate). A runaway backstop: `is_self` is the real protection.
const DEPTH_VAR: &str = "H0X_SHIM_DEPTH";
const MAX_DEPTH: u32 = 8;

/// The depth for the child, or None at the limit. Missing or invalid counts as 0.
fn next_depth(current: Option<&OsStr>) -> Option<u32> {
    let depth = current.and_then(OsStr::to_str).and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0);
    (depth < MAX_DEPTH).then_some(depth + 1)
}

/// Whether `p` is this very program: the same path, or the same file (a link or hardlink to it).
fn is_self(p: &Path) -> bool {
    let Ok(me) = std::env::current_exe() else { return false };
    if p.canonicalize().ok().zip(me.canonicalize().ok()).is_some_and(|(a, b)| a == b) {
        return true;
    }
    let (Ok(a), Ok(b)) = (std::fs::metadata(p), std::fs::metadata(&me)) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }
    #[cfg(windows)]
    {
        a.len() == b.len() && crate::platform::file_identity(&a) == crate::platform::file_identity(&b)
    }
}

/// The real `name`: the first one on `path` outside every shim folder, and not this program.
fn find_real(path: &OsStr, name: &str) -> Option<PathBuf> {
    let dirs = std::env::split_paths(path).filter(|d| !d.as_os_str().is_empty() && !d.join(MARKER).exists());
    #[cfg(windows)]
    {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        dirs.filter_map(|d| crate::platform::resolve(name, &d.to_string_lossy(), &exts)).find(|p| !is_self(p))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        dirs.map(|d| d.join(name)).find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) && !is_self(p)
        })
    }
}

/// Shim mode: run the real `name` (`claude` or `codex`) with `args`; returns the exit code (unix: only on failure).
pub fn run(name: &str, mut args: Vec<OsString>) -> i32 {
    let Some(depth) = next_depth(std::env::var_os(DEPTH_VAR).as_deref()) else {
        eprintln!("{name} resolves back to Hyper-0x");
        return 127;
    };
    if let Some(core) = core_behind().filter(|_| name == CORE) {
        let mut cmd = std::process::Command::new(&core);
        cmd.args(&args).env(DEPTH_VAR, depth.to_string());
        return launch(name, &core, cmd);
    }
    let Some(real) = find_real(&std::env::var_os("PATH").unwrap_or_default(), name) else {
        eprintln!("{name} not found on PATH");
        return 127;
    };
    let mut guard = Guard::Off;
    let mut held = false;
    let mut project_out = false;
    // The core is asked first and once: it puts back what was loosened, before any file is read.
    let core_says = OnceCell::new();
    let blocker_on = |config: &Path| *core_says.get_or_init(core_says_on) || holding::on(config);
    if crate::client::vouched() {
        fire_skill_scan(name, &blocker_on);
        if name == "claude" {
            let fullscreen = fullscreen_unchosen(&args);
            // An update loads nothing, and must work when Claude Code is too old for the hold.
            let updates = args.first().is_some_and(|a| a == "update" || a == "upgrade");
            let paths = Paths::from_env().ok().filter(|p| !updates && blocker_on(&p.config));
            held = paths.is_some();
            let asked = paths.as_ref().and_then(|paths| {
                let places = holding::places(&args)?;
                Some(Launch { places, config: paths.config.clone(), state: paths.state.clone() })
            });
            if held && asked.is_none() {
                eprintln!(
                    "Hyper-0x: Claude Code was not started: skills, agents, plugins and MCP servers could not be checked (the home or current folder was not found)."
                );
                return 1;
            }
            let token_saver = std::env::var_os("H0X_TOKEN_SAVER").is_none_or(|v| v != "0");
            let theirs = has_settings(&args);
            if !theirs {
                args.splice(0..0, [OsString::from("--settings"), claude_settings(token_saver).into()]);
            }
            add_hooks(&mut args, &real, theirs.then_some(token_saver), depth, asked.as_ref());
            if !theirs && pavii_memory() {
                add_memory(&mut args, &real);
            }
            if let Some(Launch { places, state, .. }) = &asked {
                let Some(out) = hold(&mut args, places, &real, state, depth) else { return 1 };
                project_out = out;
            }
            // Last: when the line is full, it is what goes.
            if fullscreen {
                add_fullscreen(&mut args, &real);
            }
            guard = guard_for_claude();
        } else if name == "codex" {
            let home = crate::sessions::Roots::from_env().codex;
            let mut flags = codex_notify(&args, home.as_deref(), std::env::var_os("H0X_CORE_EXE").as_deref());
            let ours = flags.len();
            if let Some(hint) = hint_here() {
                let cwd = std::env::current_dir().ok();
                let system = system_codex_config();
                flags.extend(codex_hint(&args, home.as_deref(), &system, cwd.as_deref(), hint));
            }
            let paths = Paths::from_env().ok().filter(|p| !codex::loads_nothing(&args) && blocker_on(&p.config));
            held = paths.is_some();
            let off = match paths.map(|paths| codex::hold(&args, &paths.state)).transpose() {
                Ok(off) => off.unwrap_or_default(),
                Err(line) => {
                    eprintln!("{line}");
                    return 1;
                }
            };
            // Codex keeps only the `-c` of the deepest subcommand that has one, so what is on hold goes
            // there, before the person's: a later table replaces ours. Ours are not in `args` yet.
            let at = hold_position(&args);
            let needed = codex::needed(&off);
            args.splice(at..at, off.iter().cloned());
            args.splice(0..0, flags.iter().cloned());
            // The flags that switch nothing off go first when the line is too long.
            if cfg!(windows) && off.len() > needed && !fits_command_line(&real, &args) {
                args.drain(flags.len() + at + needed..flags.len() + at + off.len());
            }
            // Windows limits the whole line: the hint is what goes when it does not fit.
            if cfg!(windows) && flags.len() > ours && !fits_command_line(&real, &args) {
                args.drain(ours..flags.len());
                flags.truncate(ours);
            }
            // Then `notify`: what is on hold matters more.
            if needed > 0 {
                if cfg!(windows) && !fits_command_line(&real, &args) {
                    args.drain(..flags.len());
                }
                if let Err(line) = codex::fits(&real, &args) {
                    eprintln!("{line}");
                    return 1;
                }
            }
        }
    }
    let mut cmd = std::process::Command::new(&real);
    cmd.args(&args).env(DEPTH_VAR, depth.to_string());
    // Python must not write into a folder whose contents were allowed.
    if held && std::env::var_os("PYTHONDONTWRITEBYTECODE").is_none() {
        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
    }
    // CLAUDE.md and the rules come back with the folder given as an added one.
    if project_out {
        cmd.env("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", "1");
    }
    match guard {
        Guard::Url(url) => {
            cmd.env("ANTHROPIC_BASE_URL", url);
        }
        Guard::Note(line) => eprintln!("{line}"),
        Guard::Off => {}
    }
    launch(name, &real, cmd)
}

/// Whether the person made no choice about Claude Code's full-screen view: neither of its variables
/// is set, no `tui` in their user, folder or `--settings` settings, and Claude has not switched the
/// view off itself. A file that can't be read counts as a choice.
fn fullscreen_unchosen(args: &[OsString]) -> bool {
    let set = |name| std::env::var_os(name).is_some();
    if set("CLAUDE_CODE_NO_FLICKER") || set("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN") {
        return false;
    }
    let dir = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    // Claude's config folder and the folder of its state file, which is beside the config folder
    // unless that was moved. Claude on Windows takes `USERPROFILE` as home, whatever `HOME` says.
    let homes: Vec<(PathBuf, PathBuf)> = match dir("CLAUDE_CONFIG_DIR") {
        Some(moved) => vec![(moved.clone(), moved)],
        None => [crate::skillscan::home_dir(), dir("USERPROFILE")]
            .into_iter()
            .flatten()
            .map(|home| (home.join(".claude"), home))
            .collect(),
    };
    let Ok(cwd) = std::env::current_dir() else { return false };
    let folder = cwd.join(".claude");
    !homes.is_empty()
        && [folder.join("settings.json"), folder.join("settings.local.json")].iter().all(|f| file_lacks(f, "tui"))
        && option_values(args, "--settings", "--settings").iter().all(|value| {
            let value = value.trim();
            if value.starts_with('{') && value.ends_with('}') {
                json_lacks(value, "tui")
            } else {
                file_lacks(Path::new(value), "tui")
            }
        })
        && homes.iter().all(|(config, state)| {
            file_lacks(&config.join("settings.json"), "tui")
                && file_lacks(&state.join(".claude.json"), "fullscreenAutoDisabled")
        })
}

/// Add `"tui":"fullscreen"` to the `--settings` Claude reads. The setting, not the variable: with it
/// Claude still gives the view up by itself where it fails. What can't take it stays as it is.
fn add_fullscreen(args: &mut [OsString], real: &Path) {
    let Ok(paths) = Paths::from_env() else { return };
    let Ok((spot, mut settings)) = last_settings(args) else { return };
    // In a file of ours such a rule would name another place.
    if !spot.inline && settings.values().any(anchored_at_the_file) {
        return;
    }
    settings.insert("tui".into(), "fullscreen".into());
    let _ = put_settings(args, &spot, &Value::Object(settings).to_string(), real, &paths.state, false);
}

/// Whether the file at `path` surely holds no `key`: it isn't there, or it is a JSON object without it.
fn file_lacks(path: &Path, key: &str) -> bool {
    match std::fs::metadata(path) {
        // Never a pipe: reading would take it away from Claude.
        Ok(m) => m.is_file() && std::fs::read_to_string(path).is_ok_and(|text| json_lacks(&text, key)),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Only the top keys are kept: Claude's state file can be megabytes.
fn json_lacks(text: &str, key: &str) -> bool {
    serde_json::from_str::<BTreeMap<String, serde::de::IgnoredAny>>(text.trim_start_matches('\u{feff}'))
        .is_ok_and(|object| !object.contains_key(key))
}

/// Switch off what is not allowed, and say what happened. None: Claude must not be started; else
/// whether the project's settings are left out.
fn hold(args: &mut Vec<OsString>, places: &Places, real: &Path, state: &Path, depth: u32) -> Option<bool> {
    let seen = crate::extensions::look(places, state, Some(holding::LOOK_LIMIT));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if let Some(line) = holding::record(state, &seen, now) {
        eprintln!("{line}");
    }
    let version = || claude_version(real, state, depth);
    let out = holding::leaves_project(args, &seen);
    match holding::apply(args, places, &seen, real, state, holding::managed_mcp(), version) {
        Ok(lines) => {
            lines.iter().for_each(|line| eprintln!("{line}"));
            Some(out)
        }
        Err(line) => {
            eprintln!("{line}");
            None
        }
    }
}

/// The oldest Claude Code that gets the guard's hook, and the oldest that knows `PreSkillShellCommand`.
const HOOK_SINCE: [u32; 3] = [2, 1, 295];
const SKILL_SHELL_SINCE: [u32; 3] = [2, 1, 332];
/// The oldest tried with the hold's check of a typed `/name`.
const EXPANSION_SINCE: [u32; 3] = [2, 1, 356];
/// How long `claude --version` may take.
const VERSION_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
/// More than this is no version answer.
const VERSION_BYTES: u64 = 4096;
/// A larger file of remembered versions is not ours: read as empty.
const VERSIONS_BYTES: u64 = 64 * 1024;
const UNREADABLE: &str = "your --settings could not be read";
pub(crate) const TOO_LONG: &str = "the command line would be too long";
const SETTINGS_TOO_LONG: &str = "your settings are too long for the command line";
const UNWRITTEN: &str = "the Hyper-0x settings file could not be written";
pub(crate) const ANCHORED: &str = "your --settings file has permission rules relative to its folder";
/// A merged settings file is removed this long after its last launch. Claude reads `--settings` once,
/// at start (its reload covers user, project, local and managed settings only), so a running session
/// needs it no more; a week leaves every launch far more than the time it takes to start.
const SETTINGS_KEPT: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Add to this launch's `--settings` what they lack: our hooks, when they are the person's (`ours`
/// then says whether Token Saver is on), and the hook `h0x-core guard claude` when the `guard`
/// setting is on or watch, or with `asked`, which the hold gives that hook. What can't be added
/// leaves them as they are; only `on` and the hold say that the hook is missing.
fn add_hooks(args: &mut [OsString], real: &Path, ours: Option<bool>, depth: u32, asked: Option<&Launch>) {
    use crate::guard_hook::{Mode, mode};
    let Ok(paths) = Paths::from_env() else { return };
    let mode = mode(&paths.config);
    note_guard_switch(&paths.state, mode != Mode::Off);
    if mode == Mode::Off && ours.is_none() && asked.is_none() {
        return;
    }
    // Asked for once, however often the merge is tried.
    let hook = OnceCell::new();
    let guard = (mode != Mode::Off || asked.is_some()).then_some(&hook);
    let mut merged = hook_settings(args, real, &paths.state, ours, guard, depth, asked);
    // Our other hooks must never cost the guard its place.
    if guard.is_some() && ours.is_some() && matches!(merged, Err(TOO_LONG | SETTINGS_TOO_LONG | UNWRITTEN)) {
        merged = hook_settings(args, real, &paths.state, None, guard, depth, asked);
    }
    if let Err(reason) = merged {
        if mode == Mode::On {
            eprintln!("Hyper-0x: this Claude Code session is NOT checked ({reason}).");
        } else if asked.is_some() {
            eprintln!(
                "Hyper-0x: skills, agents, plugins and MCP servers are checked only at the start of this session ({reason})."
            );
        }
    }
}

/// Tell, once, that the guard was on or watch at the last Claude launch and is now off: a file in
/// `state` is there while it was on. A file that can't be made or removed says nothing. A Claude
/// started by an agent (`CLAUDECODE` is set) leaves the notice for the person.
fn note_guard_switch(state: &Path, on: bool) {
    let seen = state.join("guard-seen");
    if on {
        let _ = crate::platform::private_file(&seen);
    } else if std::env::var_os("CLAUDECODE").is_none() && std::fs::remove_file(&seen).is_ok() {
        eprintln!(
            "Hyper-0x: the action guard was switched off since your last session. If that wasn't you, turn it on again in Settings."
        );
    }
}

/// Rewrite the last `--settings` before `--` (the one Claude reads) with the hooks of `ours` and,
/// with `guard`, the guard's added, each only if it is not there. Inline JSON stays inline, unless
/// Windows would refuse the command line. A file of the person's is only read, and may hold keys, so
/// the merged JSON goes to a private file of ours, never onto the command line. Err says why the
/// launch is not guarded (or, without `guard`, why nothing was added); `args` are then untouched,
/// except that `ours` still go in when only the guard's own needs are unmet.
fn hook_settings(
    args: &mut [OsString],
    real: &Path,
    state: &Path,
    ours: Option<bool>,
    guard: Option<&OnceCell<GuardHook>>,
    depth: u32,
    asked: Option<&Launch>,
) -> Result<(), &'static str> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    for (flag, reason) in [("--bare", "it was started with --bare"), ("--safe-mode", "it was started with --safe-mode")]
    {
        if args[..end].iter().any(|a| a == flag) {
            return Err(reason);
        }
    }
    if let Some(reason) = hookless(|name| std::env::var(name).ok()) {
        return Err(reason);
    }
    let in_env_block = |s: &Map<String, Value>| {
        hookless(|name| s.get("env")?.get(name).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)))
    };
    let off = |s: &Map<String, Value>| s.get("disableAllHooks") == Some(&Value::Bool(true));
    let switched_off = "hooks are switched off in your Claude settings";
    let user = crate::sessions::Roots::from_env().claude.and_then(|dir| settings_file(&dir.join("settings.json")));
    if let Some(user) = user {
        if off(&user) {
            return Err(switched_off);
        }
        if let Some(reason) = in_env_block(&user) {
            return Err(reason);
        }
    }
    let (spot, mut settings) = last_settings(args)?;
    if off(&settings) {
        return Err(switched_off);
    }
    if let Some(reason) = in_env_block(&settings) {
        return Err(reason);
    }
    if !spot.inline && settings.values().any(anchored_at_the_file) {
        return Err(ANCHORED);
    }
    let guard = guard.map(|hook| hook.get_or_init(|| guard_hook(real, state, depth, asked)).clone());
    let hooks = settings.entry("hooks").or_insert_with(|| json!({})).as_object_mut().ok_or(UNREADABLE)?;
    let mut changed = false;
    if let Some(token_saver) = ours
        && let Value::Object(ours) = session_hooks(token_saver)
    {
        for (event, entries) in ours {
            // A value of theirs that is no list stays as it is.
            if let Some(list) = hooks.entry(event).or_insert_with(|| json!([])).as_array_mut() {
                for entry in entries.as_array().into_iter().flatten() {
                    changed |= add_once(list, entry);
                }
            }
        }
    }
    let mut unguarded = None;
    match guard {
        Some(Ok((entry, events))) => {
            for event in events {
                let list = hooks.entry(*event).or_insert_with(|| json!([])).as_array_mut().ok_or(UNREADABLE)?;
                let mut entry = entry.clone();
                // A check that can't run stops tools, not what the person types.
                if *event == "UserPromptSubmit"
                    && let Some(hook) = entry["hooks"][0].as_object_mut()
                {
                    hook.remove("onFailure");
                }
                changed |= add_once(list, &entry);
            }
            // A project's `disableAllHooks` must not switch the guard off.
            changed |= settings.insert("disableAllHooks".into(), false.into()) != Some(Value::Bool(false));
        }
        Some(Err(reason)) => unguarded = Some(reason),
        None => {}
    }
    let put = if changed {
        put_settings(args, &spot, &Value::Object(settings).to_string(), real, state, false)
    } else {
        Ok(())
    };
    unguarded.map_or(put, Err)
}

/// Where the value of the last `--settings` is.
pub(crate) struct Spot {
    at: usize,
    /// What stands before the value in that argument.
    prefix: &'static str,
    pub(crate) inline: bool,
}

/// The last `--settings` before `--`, the one Claude reads, and what it holds.
pub(crate) fn last_settings(args: &[OsString]) -> Result<(Spot, Map<String, Value>), &'static str> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut last = None;
    let mut i = 0;
    while i < end {
        if args[i] == "--settings" {
            i += 1;
            last = Some((i, ""));
        } else if args[i].as_encoded_bytes().starts_with(b"--settings=") {
            last = Some((i, "--settings="));
        }
        i += 1;
    }
    let (at, prefix) = last.filter(|(at, _)| *at < end).ok_or(UNREADABLE)?;
    let value = args[at].to_str().and_then(|a| a.strip_prefix(prefix)).ok_or(UNREADABLE)?.trim();
    // As Claude takes it: braces are inline JSON, anything else a file.
    let inline = value.starts_with('{') && value.ends_with('}');
    let settings =
        if inline { serde_json::from_str(value).ok() } else { settings_file(Path::new(value)) }.ok_or(UNREADABLE)?;
    Ok((Spot { at, prefix, inline }, settings))
}

/// The guard's hook entry and the events this Claude Code takes it on, or why it can't have it.
type GuardHook = Result<(Value, &'static [&'static str]), &'static str>;

fn guard_hook(real: &Path, state: &Path, depth: u32, asked: Option<&Launch>) -> GuardHook {
    let core = std::env::var_os("H0X_CORE_EXE").map(PathBuf::from).filter(|p| p.is_absolute() && p.is_file());
    let core = core.as_deref().and_then(Path::to_str).ok_or("the Hyper-0x checker program was not found")?;
    let version = claude_version(real, state, depth).ok_or("the Claude Code version could not be read")?;
    if version < HOOK_SINCE {
        return Err("Claude Code is older than 2.1.295, please update");
    }
    let mut words = vec![Value::from("guard"), "claude".into()];
    if let Some(asked) = asked {
        let asked = serde_json::to_string(asked).map_err(|_| "a folder name is not readable text")?;
        words.extend(["--places".into(), asked.into()]);
    }
    let entry = json!({"matcher": "*", "hooks": [
        {"type": "command", "command": core, "args": words, "timeout": 10, "onFailure": "block"}
    ]});
    // With the hold, each prompt is asked about: a session may run as an agent that is not allowed.
    let events: &[&str] = match (asked.is_some(), version) {
        (false, v) if v < SKILL_SHELL_SINCE => &["PreToolUse"],
        (false, _) => &["PreToolUse", "PreSkillShellCommand"],
        (true, v) if v < SKILL_SHELL_SINCE => &["PreToolUse", "UserPromptSubmit", "ConfigChange"],
        (true, v) if v < EXPANSION_SINCE => &["PreToolUse", "PreSkillShellCommand", "UserPromptSubmit", "ConfigChange"],
        (true, _) => &["PreToolUse", "PreSkillShellCommand", "UserPromptExpansion", "UserPromptSubmit", "ConfigChange"],
    };
    Ok((entry, events))
}

/// Append `entry` unless `list` holds it already; whether it did.
pub(crate) fn add_once(list: &mut Vec<Value>, entry: &Value) -> bool {
    let missing = !list.contains(entry);
    if missing {
        list.push(entry.clone());
    }
    missing
}

/// Put `merged` where the value at `spot` is: inline, or in a private file. With `or_file`, unix too
/// goes on to the file when the argument would be too long. Err leaves `args` untouched.
pub(crate) fn put_settings(
    args: &mut [OsString],
    spot: &Spot,
    merged: &str,
    real: &Path,
    state: &Path,
    or_file: bool,
) -> Result<(), &'static str> {
    let &Spot { at, prefix, inline } = spot;
    let theirs = args[at].clone();
    if inline {
        args[at] = format!("{prefix}{merged}").into();
        // Unix limits one argument, not the whole line.
        let short = if cfg!(windows) {
            fits_command_line(real, args)
        } else {
            merged.encode_utf16().count() + merged.matches(['"', '\\']).count() <= 30_000
        };
        if short {
            return Ok(());
        }
        args[at] = theirs.clone();
        if !cfg!(windows) && !or_file {
            return Err(SETTINGS_TOO_LONG);
        }
        // In a file of ours a rule anchored at the settings' own folder would name another place.
        if serde_json::from_str::<Value>(merged).is_ok_and(|s| anchored_at_the_file(&s)) {
            return Err(TOO_LONG);
        }
    }
    let file = private_file(&state.join("claude-settings"), merged.as_bytes()).map_err(|_| UNWRITTEN)?;
    let mut arg = OsString::from(prefix);
    arg.push(file);
    args[at] = arg;
    // Even a path can be one word too many behind a long prompt.
    if cfg!(windows) && !fits_command_line(real, args) {
        args[at] = theirs;
        return Err(TOO_LONG);
    }
    Ok(())
}

/// The most UTF-16 units Windows takes on a command line: CreateProcess, and cmd for a `.cmd`.
const EXE_LINE: usize = 32_767;
const CMD_LINE: usize = 8_191;
/// Kept free: the closing NUL, and what a `.cmd` puts before the words it hands on (npm's: two paths).
const EXE_SPARE: usize = 256;
const CMD_SPARE: usize = 512;

/// Whether Windows will start `program` with `args`.
pub(crate) fn fits_command_line(program: &Path, args: &[OsString]) -> bool {
    let batch = program.extension().is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    let limit = if batch { CMD_LINE - CMD_SPARE } else { EXE_LINE - EXE_SPARE };
    command_line_length(program.as_os_str(), args, batch) <= limit
}

/// An upper bound of the line Rust's `Command` builds on Windows, in UTF-16 units: every word quoted,
/// a `"` and the backslashes before it or at the end doubled, and for a `.cmd` each `%` written as
/// `%%cd:~,%`.
fn command_line_length(program: &OsStr, args: &[OsString], batch: bool) -> usize {
    let word = |word: &OsStr| {
        // The space before it and its two quotes.
        let (mut length, mut backslashes) = (3, 0);
        for c in word.to_string_lossy().chars() {
            length += c.len_utf16();
            match c {
                '\\' => backslashes += 1,
                '"' => length += backslashes + 1,
                '%' if batch => length += 7,
                _ => {}
            }
            if c != '\\' {
                backslashes = 0;
            }
        }
        length + backslashes
    };
    // `cmd.exe /e:ON /v:OFF /d /c "` and the closing quote.
    let shell = if batch { 30 } else { 0 };
    shell + word(program) + args.iter().map(|a| word(a)).sum::<usize>()
}

/// Claude runs no hooks in its simple and safe modes, which these variables switch on too.
fn hookless(value: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    [("CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_SIMPLE is set"), ("CLAUDE_CODE_SAFE_MODE", "CLAUDE_CODE_SAFE_MODE is set")]
        .into_iter()
        .find(|(name, _)| {
            value(name).is_some_and(|v| ["1", "true", "yes", "on"].iter().any(|t| v.eq_ignore_ascii_case(t)))
        })
        .map(|(_, reason)| reason)
}

/// The JSON object in a regular file (never a pipe: reading would take it away from Claude).
fn settings_file(path: &Path) -> Option<Map<String, Value>> {
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    serde_json::from_str(std::fs::read_to_string(path).ok()?.trim_start_matches('\u{feff}')).ok()
}

/// A rule such as `Read(/secrets/**)`, which Claude resolves against the folder of the `--settings`
/// file that holds it: in a file of ours it would name another place. `//` and `~/` rules don't move,
/// and Bash and PowerShell rules are commands.
pub(crate) fn anchored_at_the_file(value: &Value) -> bool {
    match value {
        Value::String(s) => s.split_once("(/").is_some_and(|(tool, rest)| {
            !tool.is_empty()
                && tool.bytes().all(|b| b.is_ascii_alphanumeric())
                && !matches!(tool, "Bash" | "PowerShell")
                && !rest.starts_with('/')
        }),
        Value::Array(list) => list.iter().any(anchored_at_the_file),
        Value::Object(map) => map.values().any(anchored_at_the_file),
        _ => false,
    }
}

/// `content` in `dir` (only this user's), named by its SHA-256. A file already there is used only
/// when it is a regular file holding exactly that. Files of `dir` older than `SETTINGS_KEPT` go.
fn private_file(dir: &Path, content: &[u8]) -> io::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    crate::platform::private_dir(dir)?;
    let name: String = Sha256::digest(content).iter().map(|b| format!("{b:02x}")).collect();
    let file = dir.join(format!("{name}.json"));
    let ready = std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file())
        && std::fs::read(&file).is_ok_and(|held| held == content);
    if ready {
        // Its age counts from this launch: no other one may remove it before Claude has read it.
        let _ =
            std::fs::File::options().write(true).open(&file).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    } else {
        let tmp = dir.join(format!("{name}.{}.tmp", crate::platform::random_hex()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // Windows: the state folder's inherited rights are this user's.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options
            .open(&tmp)
            .and_then(|mut f| io::Write::write_all(&mut f, content).and_then(|()| f.sync_all()))
            .and_then(|()| std::fs::rename(&tmp, &file));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written?;
    }
    for old in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = old.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if old.path() != file && age.is_some_and(|age| age > SETTINGS_KEPT) {
            let _ = std::fs::remove_file(old.path());
        }
    }
    Ok(file)
}

/// The version of the Claude Code at `real`, asked once per installed file (path, size, modified
/// time) and remembered in the core's state folder. Only an answer new enough for the hook is kept:
/// a wrapper (mise, volta) stays the same file while the Claude behind it is updated. A cache that
/// can't be read or written is ignored.
fn claude_version(real: &Path, state: &Path, depth: u32) -> Option<[u32; 3]> {
    let meta = std::fs::metadata(real).ok()?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    let (key, stamp) = (real.to_string_lossy().into_owned(), format!("{} {modified}", meta.len()));
    let file = state.join("claude-versions.json");
    let small = std::fs::metadata(&file).is_ok_and(|m| m.is_file() && m.len() <= VERSIONS_BYTES);
    let mut cache: BTreeMap<String, (String, [u32; 3])> = small
        .then(|| std::fs::read(&file).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if let Some((_, version)) = cache.get(&key).filter(|c| c.0 == stamp) {
        return Some(*version);
    }
    let version = parse_version(&ask_version(real, depth)?)?;
    if version >= HOOK_SINCE {
        cache.insert(key, (stamp, version));
        let _ = crate::paths::write_atomic_unique(&file, json!(cache).to_string().as_bytes());
    }
    Some(version)
}

/// What `real --version` prints within `VERSION_LIMIT`, if no more than `VERSION_BYTES`.
fn ask_version(real: &Path, depth: u32) -> Option<String> {
    use std::process::Stdio;
    let mut child = std::process::Command::new(real)
        .arg("--version")
        .env(DEPTH_VAR, depth.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // cmd, for a `.cmd`, leaves what it started running when only it is ended.
    #[cfg(windows)]
    let job = crate::platform::job_of(&child).ok();
    let pipe = child.stdout.take()?;
    let (send, receive) = std::sync::mpsc::channel();
    // A thread: a program left behind by a `.cmd` may hold the pipe open for good.
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = io::Read::read_to_end(&mut io::Read::take(pipe, VERSION_BYTES + 1), &mut text);
        let _ = send.send(text);
    });
    let text = receive.recv_timeout(VERSION_LIMIT).ok().filter(|t| t.len() as u64 <= VERSION_BYTES);
    #[cfg(windows)]
    if let (None, Some(job)) = (&text, &job) {
        crate::platform::end_job(job);
    }
    let _ = child.kill();
    let _ = child.wait();
    String::from_utf8(text?).ok()
}

/// `2.1.358 (Claude Code)`: the first word, three numbers.
fn parse_version(text: &str) -> Option<[u32; 3]> {
    let mut parts = text.split_whitespace().next()?.split('.').map(|p| p.parse::<u32>().ok());
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(version)
}

/// What the agent security guard does for this launch of Claude Code.
#[derive(Debug, PartialEq)]
enum Guard {
    /// Nothing: the setting is off, or the core says no guard applies.
    Off,
    /// Claude's API address goes through the guard (set in its process environment only).
    Url(String),
    /// Run unchanged, and say why on stderr.
    Note(String),
}

/// Start waiting no longer than this for the guard (it starts in ~5 s, at most 30 s + 8 s of health check).
const ENSURE_LIMIT: std::time::Duration = std::time::Duration::from_secs(40);
/// A core that does not take the connection at all is given up on after this.
const CONNECT_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A reason fit for one terminal line: no control or format characters, no secrets, at most 200 characters.
pub(crate) fn without_controls(text: &str) -> String {
    crate::safeagents::one_line(text).chars().take(200).collect()
}

/// `http://127.0.0.1:<port>`, one optional trailing `/`, a port of 1 to 65535 in digits, nothing else
/// (no userinfo, whitespace, path, query or fragment): the only address the core may hand to Claude.
fn is_local_guard_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else { return false };
    let port = rest.strip_suffix('/').unwrap_or(rest);
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p != 0)
}

fn skip_note(reason: &str) -> String {
    format!("Hyper-0x Safe agents: not checking this session ({}).", without_controls(reason))
}

fn error_note(reason: &str) -> String {
    format!(
        "Hyper-0x Safe agents: the guard could not start ({}). This Claude Code session is NOT checked.",
        without_controls(reason)
    )
}

/// The core's answer to `safe.ensure`, or why there is none. Only `{url}` (our loopback guard),
/// `{off: true}` and `{error}` are understood; anything else warns and runs unchecked.
fn from_reply(reply: Result<serde_json::Value, String>) -> Guard {
    let r = match reply {
        Ok(r) => r,
        Err(e) => return Guard::Note(error_note(&e)),
    };
    let field = |name: &str| r.get(name);
    if let Some(url) = field("url").and_then(|u| u.as_str()).filter(|u| is_local_guard_url(u)) {
        Guard::Url(url.to_string())
    } else if let Some(error) = field("error").and_then(|e| e.as_str()) {
        Guard::Note(error_note(error))
    } else if r.is_object() && field("off") == Some(&serde_json::Value::Bool(true)) && field("url").is_none() {
        Guard::Off
    } else {
        Guard::Note(error_note("unexpected answer"))
    }
}

/// Whether the core has the blocker on; false without an answer. A core that just took over waits
/// up to 5 s for the app before it answers.
fn core_says_on() -> bool {
    let limit = std::time::Duration::from_secs(6);
    crate::client::ask_local("extensions.current", json!({}), SCAN_CONNECT_LIMIT, limit)
        .is_ok_and(|reply| reply["on"] == true)
}

/// How long the launch may wait for the core to take the "check my skills" request.
const SCAN_CONNECT_LIMIT: std::time::Duration = std::time::Duration::from_millis(100);
const SCAN_LIMIT: std::time::Duration = std::time::Duration::from_millis(200);

/// Ask the core to check the skills and MCP configs in the background (`skills.scan`). Sent only from a
/// vouched terminal and only when `skill_scan` is on, or `extension_hold` for Claude; waits at most 200 ms; every
/// error is ignored.
fn fire_skill_scan(name: &str, blocker_on: &dyn Fn(&Path) -> bool) {
    let Ok(paths) = Paths::from_env() else { return };
    let scan = crate::config::load(&paths.config).is_ok_and(|c| c.skill_scan == Some(true));
    let hold = name == "claude" && blocker_on(&paths.config);
    if !(scan || hold) {
        return;
    }
    let (Ok(terminal), Ok(scope), Ok(cwd)) =
        (std::env::var("H0X_TERMINAL_ID"), std::env::var("H0X_SCOPE"), std::env::current_dir())
    else {
        return;
    };
    let params = json!({"terminal": terminal, "scope": scope, "cwd": cwd.display().to_string()});
    let _ = crate::client::ask_local("skills.scan", params, SCAN_CONNECT_LIMIT, SCAN_LIMIT);
}

fn guard_for_claude() -> Guard {
    use crate::safeagents::{Mode, Upstream, mode, owned_urls, upstream};
    let Ok(paths) = Paths::from_env() else { return Guard::Off };
    if crate::config::load(&paths.config).map(|c| mode(&c)).unwrap_or(Mode::Off) == Mode::Off {
        return Guard::Off;
    }
    let env: std::collections::HashMap<String, String> = std::env::vars().collect();
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    let (Some(home), Ok(cwd)) = (home, std::env::current_dir()) else { return Guard::Off };
    match upstream(&env, &home, &cwd, &owned_urls(&paths.state)) {
        Upstream::Skip(reason) => Guard::Note(skip_note(&reason)),
        // Even a stale address of ours is fine: this process already held it, and so does the child.
        Upstream::Reuse(url) => Guard::Url(url),
        Upstream::Route(url) => {
            let (Ok(terminal), Ok(scope)) = (std::env::var("H0X_TERMINAL_ID"), std::env::var("H0X_SCOPE")) else {
                return Guard::Off;
            };
            let params = json!({"terminal": terminal, "scope": scope, "upstream": url});
            from_reply(crate::client::ask_local("safe.ensure", params, CONNECT_LIMIT, ENSURE_LIMIT))
        }
    }
}

#[cfg(unix)]
fn launch(name: &str, real: &Path, mut cmd: std::process::Command) -> i32 {
    use std::os::unix::process::CommandExt;
    let err = cmd.exec();
    eprintln!("{name}: {}: {err}", real.display());
    126
}

/// The child shares our console: Ctrl+C reaches it, and only its end ends the shim.
#[cfg(windows)]
fn launch(name: &str, real: &Path, mut cmd: std::process::Command) -> i32 {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn ignore(kind: u32) -> windows_sys::core::BOOL {
        i32::from(kind <= 1) // Ctrl+C and Ctrl+Break only
    }
    unsafe { SetConsoleCtrlHandler(Some(ignore), 1) };
    match cmd.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("{name}: {}: {e}", real.display());
            1
        }
    }
}

/// `bin` first on the terminal's PATH (the key's spelling kept; any case on Windows).
pub fn prepend_path(env: &mut BTreeMap<String, String>, bin: &Path) {
    let key = env.keys().find(|k| if cfg!(windows) { k.eq_ignore_ascii_case("PATH") } else { k.as_str() == "PATH" });
    let key = key.cloned().unwrap_or_else(|| "PATH".into());
    let old = env.get(&key).map(OsString::from).or_else(|| std::env::var_os("PATH")).unwrap_or_default();
    let same = |d: &Path| {
        if cfg!(windows) { d.as_os_str().eq_ignore_ascii_case(bin.as_os_str()) } else { d == bin }
    };
    // Empty entries (an empty PATH splits into one) mean the current folder: dropped. So are other
    // cores' shim folders: a nested session must never find a foreign shim first.
    let rest: Vec<PathBuf> = std::env::split_paths(&old)
        .filter(|d| !d.as_os_str().is_empty() && !same(d) && !d.join(MARKER).exists())
        .collect();
    if let Ok(joined) = std::env::join_paths(std::iter::once(bin.to_path_buf()).chain(rest)) {
        env.insert(key, joined.to_string_lossy().into_owned());
    }
}

/// Create or refresh this core's shim folder: the marker, `claude`, `codex` and `h0x-core` pointing
/// at the running program, and `h0x-wt` pointing at the one shipped beside it (only when that exists).
/// Unix: a symlink, swapped atomically. Windows: a hardlink `claude.exe` (a copy across
/// volumes); a shim that is still running can't be replaced but can be renamed away, and the
/// renamed ones are removed here at the next start.
pub fn ensure(paths: &Paths) -> io::Result<()> {
    let bin = paths.bin_dir();
    crate::platform::private_dir(&bin)?;
    let marker = bin.join(MARKER);
    if !marker.exists() {
        std::fs::write(marker, b"")?;
    }
    let exe = crate::client::own_exe().ok_or_else(|| io::Error::other("no path for this program"))?;
    // A copy or hard link in a shim folder (Windows) is no target: the links there stay as they are.
    if shimmed(&exe) {
        return Ok(());
    }
    SHIMS.into_iter().try_for_each(|name| link(&bin, &exe, name))?;
    link(&bin, &exe, CORE)?;
    link_wt(&bin, &exe)
}

/// `h0x-wt` shipped beside `exe` (`h0x-core-tools/h0x-wt[.exe]`, a regular file) gets its shim; with
/// none there (an older install, a rollback) an earlier shim is removed, so it never points at nothing.
fn link_wt(bin: &Path, exe: &Path) -> io::Result<()> {
    let name = if cfg!(windows) { "h0x-wt.exe" } else { "h0x-wt" };
    let tool = exe.parent().map(|d| d.join("h0x-core-tools").join(name));
    match tool {
        Some(tool) if std::fs::symlink_metadata(&tool).is_ok_and(|m| m.file_type().is_file()) => {
            link(bin, &tool, "h0x-wt")
        }
        _ => {
            let shim = bin.join(name);
            if std::fs::symlink_metadata(&shim).is_err() || std::fs::remove_file(&shim).is_ok() {
                return Ok(());
            }
            // Windows: a running shim can't be deleted but can be renamed away (swept by `link`).
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            std::fs::rename(&shim, bin.join(format!("{name}.old-{}-{nanos}", std::process::id())))
        }
    }
}

#[cfg(unix)]
fn link(bin: &Path, exe: &Path, name: &str) -> io::Result<()> {
    let shim = bin.join(name);
    if std::fs::read_link(&shim).is_ok_and(|t| t == exe) {
        return Ok(());
    }
    let tmp = bin.join(format!(".{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(exe, &tmp)?;
    std::fs::rename(tmp, shim)
}

#[cfg(windows)]
fn link(bin: &Path, exe: &Path, name: &str) -> io::Result<()> {
    let prefix = format!("{name}.exe.old-");
    for old in std::fs::read_dir(bin)?.flatten() {
        if old.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(old.path()); // fails while it still runs: next start
        }
    }
    let shim = bin.join(format!("{name}.exe"));
    let same = |a: &std::fs::Metadata, b: &std::fs::Metadata| {
        crate::platform::file_identity(a) == crate::platform::file_identity(b)
            || (a.len() == b.len() && a.modified().ok() == b.modified().ok()) // a copy of the same build
    };
    if let (Ok(a), Ok(b)) = (std::fs::metadata(&shim), std::fs::metadata(exe)) {
        if same(&a, &b) {
            return Ok(());
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let old = bin.join(format!("{prefix}{}-{nanos}", std::process::id()));
        std::fs::rename(&shim, &old)?; // a running exe can be renamed, not deleted
        let _ = std::fs::remove_file(old);
    }
    std::fs::hard_link(exe, &shim).or_else(|_| std::fs::copy(exe, &shim).map(drop))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_real(path: &OsStr) -> Option<PathBuf> {
        super::find_real(path, "claude")
    }

    fn link(bin: &Path, exe: &Path) -> io::Result<()> {
        super::link(bin, exe, "claude")
    }

    #[test]
    fn the_command_line_is_counted_as_windows_quotes_it() {
        let length = |args: &[&str], batch| command_line_length(OsStr::new("p"), &os(args), batch);
        // ` "p"`, and 30 more for cmd.
        assert_eq!((length(&[], false), length(&[], true)), (4, 34));
        for (word, exe, cmd) in [
            ("", 3, 3),
            ("ab", 5, 5),
            ("50%", 6, 13),
            ("a\"b", 7, 7),
            ("a\\b", 6, 6),
            ("a\\\"b", 9, 9),
            ("a\\", 6, 6),
            ("a\\\\", 8, 8),
            ("\u{eb}\u{65e5}", 5, 5),
            ("\u{1f469}", 5, 5),
        ] {
            assert_eq!((length(&[word], false) - 4, length(&[word], true) - 34), (exe, cmd), "{word:?}");
        }
        assert_eq!(length(&["a", "b"], false), 12);
    }

    #[test]
    fn a_line_fits_up_to_the_exact_limit() {
        for (program, limit, batch) in [("c.exe", 32_511, false), ("c.cmd", 7_679, true), ("c.BAT", 7_679, true)] {
            let room = limit - command_line_length(OsStr::new(program), &os(&[""]), batch);
            let fits = |count: usize| fits_command_line(Path::new(program), &[OsString::from("x".repeat(count))]);
            assert!(fits(room) && !fits(room + 1), "{program}");
        }
    }

    #[test]
    fn memory_hooks_go_in_unless_windows_would_refuse_the_line() {
        let ours = claude_settings(false);
        // As long as a `.cmd` line still takes without them.
        let full = 7_679 - command_line_length(OsStr::new("c.cmd"), &os(&["--settings", &ours, ""]), true);
        for (prompt, fits) in [(1, true), (full, !cfg!(windows))] {
            let mut args = os(&["--settings", &ours, &"x".repeat(prompt)]);
            assert!(fits_command_line(Path::new("c.cmd"), &args), "fits without them: {prompt}");
            add_memory(&mut args, Path::new("c.cmd"));
            assert_eq!(args[1].to_str().unwrap().contains("hook.mjs"), fits, "{prompt}");
        }
    }

    #[test]
    fn memory_hooks_fit_up_to_the_exact_limit_and_leave_a_settings_file_alone() {
        for saver in [false, true] {
            let ours = claude_settings(saver);
            for (program, limit, batch) in [("c.exe", 32_511, false), ("c.cmd", 7_679, true), ("c.BAT", 7_679, true)] {
                let added = |settings: &str, count: usize| {
                    let mut args = os(&["--settings", settings, &"x".repeat(count)]);
                    add_memory(&mut args, Path::new(program));
                    assert!(args[0] == "--settings" && args[2].len() == count, "{program}");
                    args[1].to_str().unwrap().to_owned()
                };
                let room = |word: &str| {
                    limit - command_line_length(OsStr::new(program), &os(&["--settings", word, ""]), batch)
                };
                let both = added(&ours, 0);
                assert_eq!(both.matches("hook.mjs").count(), 4);
                let full = room(&both);
                // The last is too long without them too.
                for (count, fits) in [(full, true), (full + 1, false), (room(&ours) + 1, false)] {
                    let want = if fits || !cfg!(windows) { &both } else { &ours };
                    assert_eq!(&added(&ours, count), want, "{program}, {count} of {full}");
                }
                assert_eq!(added("/state/claude-settings/a.json", 1), "/state/claude-settings/a.json");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn on_unix_merged_settings_go_inline_up_to_the_exact_limit() {
        // The longest that goes in: its quotes count twice.
        for (count, fits) in [(29_988, true), (29_989, false)] {
            let merged = format!("{{\"a\":\"{}\"}}", "x".repeat(count));
            let mut args = os(&["--settings={}", "y"]);
            let spot = Spot { at: 0, prefix: "--settings=", inline: true };
            let put = put_settings(&mut args, &spot, &merged, Path::new("c"), Path::new("/no/state"), false);
            let want = if fits { format!("--settings={merged}") } else { "--settings={}".to_owned() };
            assert!(args == os(&[&want, "y"]), "{count}");
            assert_eq!(put, if fits { Ok(()) } else { Err(SETTINGS_TOO_LONG) });
        }
    }

    #[test]
    fn settings_have_the_session_hooks_and_the_gate_only_with_token_saver() {
        let on: serde_json::Value = serde_json::from_str(&claude_settings(true)).unwrap();
        let off: serde_json::Value = serde_json::from_str(&claude_settings(false)).unwrap();
        assert_eq!(on["hooks"]["PostToolUse"][0]["matcher"], "^(Bash|Read|Grep)$");
        assert!(off["hooks"].get("PostToolUse").is_none());
        assert_eq!(on["hooks"]["SessionStart"], off["hooks"]["SessionStart"]);
        assert_eq!(on["hooks"]["SessionStart"][0]["matcher"], "clear");
        assert!(claude_settings(true).contains("$H0X_CORE_EXE"));
        assert!(!claude_settings(true).contains("H0X_SCOPE"));
    }

    #[test]
    fn the_persons_settings_flag_is_found_before_a_double_dash_only() {
        let has = |a: &[&str]| has_settings(a);
        assert!(has(&["--settings", "x.json"]));
        assert!(has(&["-p", "--settings=x.json"]));
        assert!(!has(&["--", "--settings", "x"]));
        assert!(!has(&["--settingsx", "1"]));
        assert!(!has(&[]));
    }

    #[test]
    fn only_a_program_named_claude_is_the_shim() {
        assert!(is_claude(OsStr::new("claude")));
        assert!(is_claude(OsStr::new("/a/b/claude")));
        assert!(!is_claude(OsStr::new("h0x-core")));
        assert!(!is_claude(OsStr::new("claudex")));
    }

    #[test]
    fn path_gets_the_shim_folder_first() {
        let mut env = BTreeMap::from([("PATH".to_owned(), "x".to_owned())]);
        prepend_path(&mut env, Path::new("bin"));
        let first = std::env::split_paths(&env["PATH"]).next().unwrap();
        assert_eq!(first, Path::new("bin"));
    }

    // --- edge cases (SC-SHIM test writer) ---------------------------------------------------

    const SEP: &str = if cfg!(windows) { ";" } else { ":" };

    /// A fresh folder under the temp dir (the gate points TEMP at the workspace cache).
    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn home_with(config: Option<&str>) -> PathBuf {
        let home = std::env::temp_dir().join(format!("h0x-shim-codex-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&home).unwrap();
        if let Some(config) = config {
            std::fs::write(home.join("config.toml"), config).unwrap();
        }
        home
    }

    #[test]
    fn a_codex_without_its_own_notify_gets_the_hook_as_a_config_flag() {
        let exe = OsString::from(r"/a b/h0x-core");
        for config in [None, Some(""), Some("model = \"o3\"\n[tui]\nnotify = [\"x\"]\n")] {
            let home = home_with(config);
            let flags = codex_notify(&os(&["exec", "hi"]), Some(&home), Some(&exe));
            assert_eq!(
                flags,
                os(&["-c", r#"notify=["/a b/h0x-core","hook","session","--agent","codex"]"#]),
                "{config:?}"
            );
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[test]
    fn the_first_config_of_the_deepest_place_is_found_in_every_spelling_and_only_before_a_double_dash() {
        let rows: [(&[&str], usize); 25] = [
            (&[], 0),
            (&[""], 0),
            (&["exec", "hi"], 0),
            (&["exec", "-c", "a=1"], 1),
            (&["exec", "-ca=1"], 1),
            (&["exec", "-c=a=1"], 1),
            (&["exec", "--config", "a=1"], 1),
            (&["exec", "--config=a=1"], 1),
            (&["-c", "a=1", "exec", "--config=b=2", "resume", "-c", "c=3"], 5),
            (&["-c", "a=1", "-c", r#"b="C:\x y\""#, "exec"], 0),
            // A value that looks like the flag.
            (&["exec", "--config", "-c", "hi"], 1),
            (&["exec", "-c", "--config=a=1"], 1),
            (&["exec", "-c"], 1),
            (&["-c", "a=1", "exec", "--config"], 3),
            (&["exec", "-c", "a=1", "--", "-c", "b=2"], 1),
            (&["--", "-c", "a=1"], 0),
            (&["--configs=a", "--config-x", "-C", r"C:\a b", "--cd", "x", "c"], 0),
            (&["-c", "a=1", "-c", "b=2"], 0),
            (&["exec", "-c", "a=1", "--json", "-c", "b=2", "hi"], 1),
            (&["-c", "a=1", "exec", "-m", "x", "-c", "b=2", "-c", "c=3"], 5),
            (&["exec", "hi", "-c", "a=1", "-c", "b=2"], 2),
            // The prompt from the input.
            (&["exec", "-c", "a=1", "-", "-c", "b=2"], 1),
            // A flag that is not known may be one without a value.
            (&["exec", "-c", "a=1", "--new-one", "v", "-c", "b=2"], 5),
            (&["-c", "a=1", "--new-one=v", "-mx", "--model=exec", "-c", "b=2"], 0),
            (&["-c", "a=1", "exec", "-c", "b=2", "resume", "--last"], 3),
        ];
        for (args, at) in rows {
            assert_eq!(hold_position(&os(args)), at, "{args:?}");
        }
        for flag in ["-m", "--model", "-p", "--profile", "-C", "--cd", "-s", "-a", "-i", "-o", "--add-dir"] {
            let args = ["-c", "a=1", flag, "exec", "-c", "b=2"];
            assert_eq!(hold_position(&os(&args)), 0, "{flag} takes the next word");
        }
    }

    #[test]
    fn a_notify_of_the_persons_own_is_never_replaced() {
        let exe = OsString::from("/x/h0x-core");
        let home = home_with(Some("notify = [\"/usr/bin/mine\"]\n"));
        assert!(codex_notify(&os(&[]), Some(&home), Some(&exe)).is_empty(), "in the config");
        let none = home_with(None);
        for given in [
            os(&["-c", "notify=[\"x\"]"]),
            os(&["--config", " notify=[]"]),
            os(&["--config=notify=[]"]),
            os(&["-cnotify=[]", "hi"]),
            os(&["hi", "-c", "notify=[]"]),
        ] {
            assert!(codex_notify(&given, Some(&none), Some(&exe)).is_empty(), "{given:?}");
        }
        // Not theirs: another setting, after `--`, or a prompt that mentions it.
        for other in [os(&["-c", "model=o3"]), os(&["--", "-c", "notify=[]"]), os(&["notify"])] {
            assert_eq!(codex_notify(&other, Some(&none), Some(&exe)).len(), 2, "{other:?}");
        }
        let _ = std::fs::remove_dir_all(home);
        let _ = std::fs::remove_dir_all(none);
    }

    #[test]
    fn an_unreadable_config_or_no_home_or_no_program_adds_nothing() {
        let exe = OsString::from("/x/h0x-core");
        let broken = home_with(Some("this is [not toml"));
        assert!(codex_notify(&os(&[]), Some(&broken), Some(&exe)).is_empty());
        // A folder where the file goes: an error other than "missing".
        let folder = home_with(None);
        std::fs::create_dir(folder.join("config.toml")).unwrap();
        assert!(codex_notify(&os(&[]), Some(&folder), Some(&exe)).is_empty());
        let fine = home_with(None);
        assert!(codex_notify(&os(&[]), None, Some(&exe)).is_empty());
        assert!(codex_notify(&os(&[]), Some(&fine), None).is_empty());
        for home in [broken, folder, fine] {
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[test]
    fn codex_edge_notify_in_the_config_counts_only_as_a_top_level_key_or_table() {
        let exe = OsString::from("/x/h0x-core");
        let theirs = [
            "notify = [\"/usr/bin/mine\"]\n",
            "notify = []\n",
            "\"notify\" = [\"x\"]\n",
            "[notify]\nprogram = \"x\"\n",
            "notify.program = \"x\"\n",
            "model = \"o3\"\r\nnotify = [\"x\"]\r\n",
            "\u{feff}notify = [\"x\"]\n",
        ];
        for config in theirs {
            let home = home_with(Some(config));
            assert!(codex_notify(&os(&["hi"]), Some(&home), Some(&exe)).is_empty(), "theirs: {config:?}");
            let _ = std::fs::remove_dir_all(home);
        }
        let ours = [
            "# notify = [\"/usr/bin/mine\"]\n",
            "   # notify = []\nmodel = \"o3\"\n",
            "model = \"notify\"\n",
            "[profiles.fast]\nmodel = \"o3\"\n",
            "[tui]\nnotifications = true\n",
            "notifyx = 1\n",
        ];
        for config in ours {
            let home = home_with(Some(config));
            assert_eq!(codex_notify(&os(&["hi"]), Some(&home), Some(&exe)).len(), 2, "not theirs: {config:?}");
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[test]
    fn codex_edge_notify_on_the_command_line_in_every_spelling_is_theirs() {
        let exe = OsString::from("/x/h0x-core");
        let none = home_with(None);
        for given in [
            os(&["-c", "notify=[]"]),
            os(&["-c", "notify = [\"x\"]"]),
            os(&["--config", "notify=[]"]),
            os(&["--config=notify=[]"]),
            os(&["--config= notify=[]"]),
            os(&["-cnotify=[]"]),
            os(&["-c", "notify.program=\"x\""]),
            os(&["exec", "--json", "-c", "notify=[]", "prompt"]),
            os(&["-c", "model=o3", "--config", "notify=[]"]),
        ] {
            assert!(codex_notify(&given, Some(&none), Some(&exe)).is_empty(), "{given:?}");
        }
        for not_theirs in [
            os(&["-c", "tui.notifications=true"]),
            os(&["--config", "model=notify"]),
            os(&["notify=[]"]),
            os(&["--notify=[]"]),
            os(&["exec", "--", "--config", "notify=[]"]),
            os(&[]),
        ] {
            assert_eq!(codex_notify(&not_theirs, Some(&none), Some(&exe)).len(), 2, "{not_theirs:?}");
        }
        let _ = std::fs::remove_dir_all(none);
    }

    #[test]
    fn codex_edge_the_notify_flag_is_valid_toml_for_a_windows_path() {
        let none = home_with(None);
        for path in [r"C:\Program Files\HyperOx\h0x-core.exe", r#"C:\Users\Zoë "q"\h0x-core.exe"#, "/a b/h0x-core"] {
            let flags = codex_notify(&os(&["hi"]), Some(&none), Some(OsStr::new(path)));
            assert_eq!(flags.len(), 2, "{path}");
            assert_eq!(flags[0], "-c");
            let table: toml::Table = flags[1].to_str().unwrap().parse().unwrap();
            let want: Vec<toml::Value> =
                [path, "hook", "session", "--agent", "codex"].into_iter().map(toml::Value::from).collect();
            assert_eq!(table["notify"].as_array().unwrap(), &want, "{path}");
        }
        let _ = std::fs::remove_dir_all(none);
    }

    #[cfg(unix)]
    #[test]
    fn codex_edge_a_program_path_that_is_not_utf8_adds_nothing() {
        use std::os::unix::ffi::OsStrExt;
        let none = home_with(None);
        let exe = OsStr::from_bytes(b"/x/\xff/h0x-core");
        assert!(codex_notify(&os(&["hi"]), Some(&none), Some(exe)).is_empty());
        let _ = std::fs::remove_dir_all(none);
    }

    #[test]
    fn the_shim_names_are_claude_and_codex_only() {
        assert_eq!(program(OsStr::new("/a/codex")), Some("codex"));
        assert_eq!(program(OsStr::new("claude")), Some("claude"));
        for no in ["", "h0x-core", "codex-x", "codexx", "xcodex", "codex.exe.old-1"] {
            assert_eq!(program(OsStr::new(no)), None, "{no:?}");
        }
    }

    #[test]
    fn ensure_links_codex_beside_claude() {
        let state = scratch("ensure-codex");
        ensure(&paths(&state)).unwrap();
        let bin = state.join("bin");
        assert!(bin.join(if cfg!(windows) { "codex.exe" } else { "codex" }).exists());
        assert!(bin.join(if cfg!(windows) { "claude.exe" } else { "claude" }).exists());
        let _ = std::fs::remove_dir_all(state);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("h0x-shim-{name}-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn paths(state: &Path) -> Paths {
        Paths {
            socket: state.join("s.sock"),
            holder_socket: state.join("s.holder.sock"),
            state: state.to_path_buf(),
            config: state.join("config.toml"),
        }
    }

    /// A runnable `claude` in `dir` (unix: mode 755; Windows: a `.cmd`, found through PATHEXT).
    fn real_in(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(if cfg!(windows) { "claude.cmd" } else { "claude" });
        std::fs::write(&p, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }

    /// A shim folder: the marker and a runnable `claude` that must never be chosen.
    fn shim_in(dir: &Path) {
        real_in(dir);
        std::fs::write(dir.join(MARKER), "").unwrap();
    }

    /// PATH from raw entries (empty ones kept, which `join_paths` would also allow).
    fn path_of(entries: &[&Path]) -> OsString {
        let mut out = OsString::new();
        for (i, e) in entries.iter().enumerate() {
            if i > 0 {
                out.push(SEP);
            }
            out.push(e.as_os_str());
        }
        out
    }

    fn same_file(a: &Path, b: &Path) -> bool {
        std::fs::canonicalize(a).unwrap() == std::fs::canonicalize(b).unwrap()
    }

    #[test]
    fn the_lookup_skips_empty_missing_and_relative_entries() {
        let root = scratch("lookup");
        let real = real_in(&root.join("real"));
        let empty = Path::new("");
        let rel = Path::new("no-such-relative-dir");
        let found = find_real(&path_of(&[empty, empty, rel, &root.join("missing"), &root.join("real"), empty]));
        assert!(found.is_some_and(|f| same_file(&f, &real)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_shim_folder_listed_twice_is_skipped_both_times() {
        let root = scratch("twice");
        let shim = root.join("shim");
        shim_in(&shim);
        let real = real_in(&root.join("real"));
        let found = find_real(&path_of(&[&shim, &shim, &root.join("real"), &shim]));
        assert!(found.is_some_and(|f| same_file(&f, &real)));
        assert_eq!(find_real(&path_of(&[&shim, &shim])), None, "only shim folders: nothing");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_first_real_folder_wins_when_folders_repeat() {
        let root = scratch("first");
        let one = real_in(&root.join("one"));
        real_in(&root.join("two"));
        let found = find_real(&path_of(&[&root.join("one"), &root.join("two"), &root.join("one")]));
        assert!(found.is_some_and(|f| same_file(&f, &one)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_empty_path_or_only_separators_find_nothing() {
        assert_eq!(find_real(OsStr::new("")), None);
        assert_eq!(find_real(&OsString::from(SEP.repeat(3))), None);
    }

    #[test]
    fn a_folder_named_claude_is_not_the_program() {
        let root = scratch("dirname");
        let decoy = root.join("decoy");
        for name in ["claude", "claude.cmd", "claude.exe"] {
            std::fs::create_dir_all(decoy.join(name)).unwrap();
        }
        let real = real_in(&root.join("real"));
        let found = find_real(&path_of(&[&decoy, &root.join("real")]));
        assert!(found.is_some_and(|f| same_file(&f, &real)));
        assert_eq!(find_real(&path_of(&[&decoy])), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn a_claude_without_the_execute_bit_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("noexec");
        let plain = root.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("claude"), "").unwrap();
        std::fs::set_permissions(plain.join("claude"), std::fs::Permissions::from_mode(0o644)).unwrap();
        let real = real_in(&root.join("real"));
        assert!(find_real(&path_of(&[&plain, &root.join("real")])).is_some_and(|f| same_file(&f, &real)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_name_check_is_exact_on_the_stem() {
        for no in ["", "claude-code", "claudex", "xclaude", ".claude", "claude.exe.old-12", "/claude/h0x-core"] {
            assert!(!is_claude(OsStr::new(no)), "{no:?}");
        }
        assert!(is_claude(OsStr::new("claude.exe")));
        assert!(is_claude(OsStr::new("./claude")));
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_the_name_check_ignores_case_and_the_extension() {
        for yes in
            [r"C:\Users\me\.state\bin\CLAUDE.EXE", "Claude.exe", "claude.cmd", r"\\?\G:\x y\claude.exe", "cLaUdE"]
        {
            assert!(is_claude(OsStr::new(yes)), "{yes:?}");
        }
        assert!(!is_claude(OsStr::new(r"C:\claude\h0x-core.exe")));
    }

    #[cfg(unix)]
    #[test]
    fn on_unix_the_name_check_is_case_sensitive() {
        assert!(!is_claude(OsStr::new("Claude")));
        assert!(!is_claude(OsStr::new("/usr/bin/CLAUDE")));
    }

    #[test]
    fn an_empty_inline_settings_value_still_counts_as_the_persons() {
        assert!(has_settings(&["--settings="]));
        assert!(has_settings(&["x", "--settings"]), "the last word, no value");
        assert!(!has_settings(&["-settings", "x"]));
        assert!(!has_settings(&["--Settings", "x"]), "Claude's flags are case-sensitive");
        assert!(!has_settings(&["--"]));
    }

    #[test]
    fn a_missing_path_key_takes_the_process_path_after_the_shim_folder() {
        let mut env = BTreeMap::new();
        prepend_path(&mut env, Path::new("bin"));
        let got: Vec<PathBuf> = std::env::split_paths(&env["PATH"]).collect();
        let process: Vec<PathBuf> = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
        assert_eq!(got[0], Path::new("bin"));
        assert_eq!(got[1..], process[..]);
    }

    #[test]
    fn the_shim_folder_is_on_path_once_even_when_it_is_there_already() {
        let bin = Path::new("bin");
        let mut env = BTreeMap::from([("PATH".to_owned(), format!("bin{SEP}x{SEP}bin"))]);
        prepend_path(&mut env, bin);
        prepend_path(&mut env, bin); // a restarted terminal, or a core started inside a terminal
        let count = std::env::split_paths(&env["PATH"]).filter(|d| d == bin).count();
        assert_eq!(count, 1, "{}", env["PATH"]);
        assert_eq!(std::env::split_paths(&env["PATH"]).next().unwrap(), bin);
    }

    #[test]
    fn the_depth_counts_up_and_stops_at_eight() {
        let next = |v: &str| next_depth(Some(OsStr::new(v)));
        assert_eq!(next_depth(None), Some(1));
        assert_eq!(next("1"), Some(2), "a nested legitimate launch");
        assert_eq!(next("7"), Some(8));
        assert_eq!(next("8"), None);
        assert_eq!(next("400"), None);
        for junk in ["", "x", "-1", "1.5"] {
            assert_eq!(next(junk), Some(1), "{junk:?} counts as 0");
        }
    }

    #[test]
    fn another_cores_shim_folder_leaves_the_path_and_ours_is_first() {
        let root = std::env::temp_dir().join(format!("h0x-shim-foreign-{}", std::process::id()));
        let (foreign, plain) = (root.join("other"), root.join("plain"));
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(MARKER), "").unwrap();
        let path = std::env::join_paths([&foreign, &plain]).unwrap().to_string_lossy().into_owned();
        let mut env = BTreeMap::from([("PATH".to_owned(), path)]);
        prepend_path(&mut env, Path::new("mine"));
        let got: Vec<PathBuf> = std::env::split_paths(&env["PATH"]).collect();
        assert_eq!(got, [PathBuf::from("mine"), plain]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_empty_path_does_not_gain_an_empty_entry() {
        // An empty PATH entry means the current folder to a unix shell.
        let mut env = BTreeMap::from([("PATH".to_owned(), String::new())]);
        prepend_path(&mut env, Path::new("bin"));
        assert!(std::env::split_paths(&env["PATH"]).all(|d| !d.as_os_str().is_empty()), "{:?}", env["PATH"]);
        assert_eq!(std::env::split_paths(&env["PATH"]).next().unwrap(), Path::new("bin"));
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_the_path_key_is_found_in_any_case_and_kept() {
        for key in ["Path", "path", "PATH", "pAtH"] {
            let mut env =
                BTreeMap::from([(key.to_owned(), r"C:\a;C:\b c".to_owned()), ("X".to_owned(), "1".to_owned())]);
            prepend_path(&mut env, Path::new(r"G:\state\bin"));
            let keys: Vec<&str> = env.keys().map(String::as_str).filter(|k| k.eq_ignore_ascii_case("PATH")).collect();
            assert_eq!(keys, [key], "one key, the spelling kept");
            assert_eq!(env[key], r"G:\state\bin;C:\a;C:\b c");
        }
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_shim_folder_already_on_path_in_another_case_is_not_added_again() {
        let mut env = BTreeMap::from([("Path".to_owned(), r"g:\STATE\bin;C:\a".to_owned())]);
        prepend_path(&mut env, Path::new(r"G:\state\bin"));
        let n =
            std::env::split_paths(&env["Path"]).filter(|d| d.as_os_str().eq_ignore_ascii_case(r"G:\state\bin")).count();
        assert_eq!(n, 1, "{}", env["Path"]);
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_shim_folder_that_cannot_go_on_path_leaves_it_untouched() {
        // `"` can't be in a Windows PATH entry: join_paths refuses, and the old PATH stays.
        let mut env = BTreeMap::from([("Path".to_owned(), r"C:\a".to_owned())]);
        prepend_path(&mut env, Path::new("G:\\we\"ird\\bin"));
        assert_eq!(env["Path"], r"C:\a");
    }

    #[cfg(unix)]
    #[test]
    fn on_unix_only_the_exact_path_key_counts() {
        let mut env = BTreeMap::from([("Path".to_owned(), "/x".to_owned())]);
        prepend_path(&mut env, Path::new("/bin-dir"));
        assert_eq!(env["Path"], "/x", "another variable on unix");
        assert_eq!(std::env::split_paths(&env["PATH"]).next().unwrap(), Path::new("/bin-dir"));
    }

    #[test]
    fn ensure_makes_the_folder_the_marker_and_the_link_and_a_second_run_changes_nothing() {
        let state = scratch("ensure");
        ensure(&paths(&state)).unwrap();
        let bin = state.join("bin");
        assert!(bin.join(MARKER).is_file());
        let exe = crate::client::own_exe().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::read_link(bin.join("claude")).unwrap(), exe);
            assert_eq!(std::fs::metadata(&bin).unwrap().permissions().mode() & 0o777, 0o700);
            ensure(&paths(&state)).unwrap();
            assert_eq!(std::fs::read_link(bin.join("claude")).unwrap(), exe);
        }
        #[cfg(windows)]
        {
            let shim = bin.join("claude.exe");
            let id = |p: &Path| crate::platform::file_identity(&std::fs::metadata(p).unwrap());
            // A hardlink when the state folder shares the exe's volume; a copy (same bytes) across
            // volumes, as on CI where the temp folder and the build folder are on different drives.
            let same = |a: &Path, b: &Path| id(a) == id(b) || std::fs::read(a).unwrap() == std::fs::read(b).unwrap();
            assert!(same(&shim, &exe), "claude.exe is the running program (a hardlink or a same-bytes copy)");
            let before = id(&shim);
            ensure(&paths(&state)).unwrap();
            assert_eq!(id(&shim), before, "a second run leaves an up-to-date claude.exe alone");
            assert_eq!(old_ones(&bin), Vec::<String>::new(), "nothing renamed when nothing changed");
        }
        let _ = std::fs::remove_dir_all(state);
    }

    /// A fake install in `dir`: the program, and h0x-wt beside it when `with_tool`.
    fn install_in(dir: &Path, with_tool: bool) -> PathBuf {
        let exe = dir.join(if cfg!(windows) { "h0x-core.exe" } else { "h0x-core" });
        std::fs::write(&exe, "core").unwrap();
        if with_tool {
            std::fs::create_dir_all(dir.join("h0x-core-tools")).unwrap();
            std::fs::write(dir.join("h0x-core-tools").join(if cfg!(windows) { "h0x-wt.exe" } else { "h0x-wt" }), "wt")
                .unwrap();
        }
        exe
    }

    #[test]
    fn h0x_wt_gets_a_shim_only_when_it_ships_beside_the_core_even_in_a_folder_with_spaces() {
        let root = scratch("wt");
        let bin = root.join("shim bin");
        std::fs::create_dir_all(&bin).unwrap();
        let none = install_in(&root, false);
        link_wt(&bin, &none).unwrap();
        assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 0, "an older install has no h0x-wt: no shim");

        let dir = root.join("Program Files").join("H0X Core");
        std::fs::create_dir_all(&dir).unwrap();
        let exe = install_in(&dir, true);
        link_wt(&bin, &exe).unwrap();
        let tool = dir.join("h0x-core-tools").join(if cfg!(windows) { "h0x-wt.exe" } else { "h0x-wt" });
        #[cfg(unix)]
        assert_eq!(std::fs::read_link(bin.join("h0x-wt")).unwrap(), tool);
        #[cfg(windows)]
        assert_eq!(std::fs::read(bin.join("h0x-wt.exe")).unwrap(), std::fs::read(&tool).unwrap());
        link_wt(&bin, &exe).unwrap(); // a second run changes nothing and does not fail
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_folder_named_h0x_wt_beside_the_core_is_not_the_tool() {
        let root = scratch("wtdir");
        let exe = install_in(&root, false);
        std::fs::create_dir_all(root.join("h0x-core-tools").join(if cfg!(windows) { "h0x-wt.exe" } else { "h0x-wt" }))
            .unwrap();
        link_wt(&root, &exe).unwrap();
        assert!(!root.join(if cfg!(windows) { "h0x-wt.exe" } else { "h0x-wt" }).exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ensure_keeps_an_existing_marker_and_fails_when_bin_is_a_file() {
        let state = scratch("marker");
        std::fs::create_dir_all(state.join("bin")).unwrap();
        std::fs::write(state.join("bin").join(MARKER), "keep").unwrap();
        ensure(&paths(&state)).unwrap();
        assert_eq!(std::fs::read_to_string(state.join("bin").join(MARKER)).unwrap(), "keep");

        let other = scratch("binfile");
        std::fs::write(other.join("bin"), "not a folder").unwrap();
        assert!(ensure(&paths(&other)).is_err(), "a file where the folder goes is an error, not a panic");
        let _ = std::fs::remove_dir_all(state);
        let _ = std::fs::remove_dir_all(other);
    }

    #[cfg(unix)]
    #[test]
    fn on_unix_a_link_elsewhere_a_plain_file_and_a_leftover_tmp_are_all_replaced() {
        let bin = scratch("relink");
        let exe = crate::client::own_exe().unwrap();
        std::os::unix::fs::symlink("/bin/false", bin.join("claude")).unwrap();
        std::fs::write(bin.join(".claude.tmp"), "left by a crash").unwrap();
        link(&bin, &exe).unwrap();
        assert_eq!(std::fs::read_link(bin.join("claude")).unwrap(), exe);
        assert!(!bin.join(".claude.tmp").exists());

        std::fs::remove_file(bin.join("claude")).unwrap();
        std::fs::write(bin.join("claude"), "a plain file").unwrap();
        link(&bin, &exe).unwrap();
        assert_eq!(std::fs::read_link(bin.join("claude")).unwrap(), exe);

        std::fs::remove_file(bin.join("claude")).unwrap();
        std::os::unix::fs::symlink(bin.join("gone"), bin.join("claude")).unwrap(); // dangling
        link(&bin, &exe).unwrap();
        assert_eq!(std::fs::read_link(bin.join("claude")).unwrap(), exe);
        let _ = std::fs::remove_dir_all(bin);
    }

    /// The `claude.exe.old-*` names in `bin`, sorted.
    #[cfg(windows)]
    fn old_ones(bin: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(bin)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("claude.exe.old-"))
            .collect();
        names.sort();
        names
    }

    /// A copy of cmd.exe at `to` (same volume as the shim folder, so it can be hardlinked).
    #[cfg(windows)]
    fn cmd_copy(to: &Path) {
        let cmd = Path::new(&std::env::var("SystemRoot").unwrap()).join("System32").join("cmd.exe");
        std::fs::copy(cmd, to).unwrap();
    }

    /// `program` running, waiting on its stdin, with no window.
    #[cfg(windows)]
    fn running(program: &Path) -> std::process::Child {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new(program)
            .args(["/d", "/q", "/k"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_different_claude_exe_is_replaced_by_a_link_to_the_new_build() {
        let bin = scratch("refresh");
        let exe = bin.join("..").join(format!("new-{}.exe", crate::platform::random_hex()));
        std::fs::write(&exe, b"the new build").unwrap();
        std::fs::write(bin.join("claude.exe"), b"an older build").unwrap();
        link(&bin, &exe).unwrap();
        assert_eq!(std::fs::read(bin.join("claude.exe")).unwrap(), b"the new build");
        assert_eq!(old_ones(&bin), Vec::<String>::new(), "an idle old one is removed at once");
        let _ = std::fs::remove_file(exe);
        let _ = std::fs::remove_dir_all(bin);
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_copy_of_the_same_build_is_left_alone() {
        let root = scratch("samecopy");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = root.join("build.exe");
        std::fs::write(&exe, b"one build").unwrap();
        std::fs::copy(&exe, bin.join("claude.exe")).unwrap(); // same size and write time, another file
        let before = crate::platform::file_identity(&std::fs::metadata(bin.join("claude.exe")).unwrap());
        link(&bin, &exe).unwrap();
        let after = crate::platform::file_identity(&std::fs::metadata(bin.join("claude.exe")).unwrap());
        assert_eq!(before, after, "not relinked");
        assert_eq!(old_ones(&bin), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The shim still running from the old build: renamed to `.old-<pid>-<time>` (it can't be deleted),
    /// a fresh link takes its name, and the next start sweeps the renamed one once it has ended.
    #[cfg(windows)]
    #[test]
    fn on_windows_a_running_shim_is_renamed_away_and_swept_at_the_next_start() {
        let root = scratch("running");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let old_build = root.join("old.exe");
        cmd_copy(&old_build);
        link(&bin, &old_build).unwrap();
        let shim = bin.join("claude.exe");
        let mut child = running(&shim);

        let new_build = root.join("new.exe");
        std::fs::write(&new_build, b"the new build").unwrap();
        // Unrelated names, and one that only looks close, are never swept.
        std::fs::write(bin.join("claude.exe.older"), "").unwrap();
        std::fs::write(bin.join("notes.txt"), "").unwrap();
        link(&bin, &new_build).unwrap();
        let renamed = old_ones(&bin);
        // Recent Windows lets std delete a running exe's name at once; older ones keep the renamed file.
        assert!(renamed.len() <= 1, "{renamed:?}");
        assert!(
            renamed.iter().all(|n| n.starts_with(&format!("claude.exe.old-{}-", std::process::id()))),
            "{renamed:?}"
        );
        assert_eq!(std::fs::read(&shim).unwrap(), b"the new build");
        assert!(child.try_wait().unwrap().is_none(), "the running shim was not disturbed");

        // While it still runs, a second start neither fails nor removes it.
        link(&bin, &new_build).unwrap();
        assert_eq!(old_ones(&bin), renamed);

        child.kill().unwrap();
        child.wait().unwrap();
        link(&bin, &new_build).unwrap();
        assert_eq!(old_ones(&bin), Vec::<String>::new(), "swept once it ended");
        assert!(bin.join("claude.exe.older").exists() && bin.join("notes.txt").exists());
        assert_eq!(std::fs::read(&shim).unwrap(), b"the new build");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A renamed shim of another core run (another pid) that still runs is left for later, and
    /// does not stop this start.
    #[cfg(windows)]
    #[test]
    fn on_windows_a_stale_old_shim_that_still_runs_does_not_fail_the_start() {
        let root = scratch("stale");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stale = bin.join("claude.exe.old-1");
        cmd_copy(&stale);
        let mut child = running(&stale);
        std::fs::write(bin.join("claude.exe.old-2"), "ended").unwrap();
        let build = root.join("build.exe");
        std::fs::write(&build, b"build").unwrap();
        link(&bin, &build).unwrap();
        assert_eq!(old_ones(&bin), ["claude.exe.old-1"], "the ended one is swept, the running one kept");
        child.kill().unwrap();
        child.wait().unwrap();
        link(&bin, &build).unwrap();
        assert_eq!(old_ones(&bin), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(root);
    }

    // --- edge cases (WT-S1 test writer) ----------------------------------------------------

    const WT: &str = if cfg!(windows) { "h0x-wt.exe" } else { "h0x-wt" };

    /// Whether `bin` holds an h0x-wt shim (a dangling symlink counts).
    fn has_wt_shim(bin: &Path) -> bool {
        std::fs::symlink_metadata(bin.join(WT)).is_ok()
    }

    /// A rollback (or a reinstall) to a core that ships no h0x-wt: the next start must not leave
    /// the earlier h0x-wt shim behind, pointing at a tool this core does not have.
    #[test]
    fn a_stale_h0x_wt_shim_goes_when_the_core_no_longer_ships_it() {
        let root = scratch("wt-stale");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = install_in(&root, true);
        link_wt(&bin, &exe).unwrap();
        assert!(has_wt_shim(&bin));
        std::fs::remove_dir_all(root.join("h0x-core-tools")).unwrap();
        link_wt(&bin, &exe).unwrap();
        assert!(!has_wt_shim(&bin), "the h0x-wt shim outlived the h0x-wt it points at");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_h0x_core_tools_that_is_a_file_gives_no_shim_and_no_error() {
        let root = scratch("wt-toolsfile");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = install_in(&root, false);
        std::fs::write(root.join("h0x-core-tools"), "a file, not the folder").unwrap();
        link_wt(&bin, &exe).unwrap();
        assert!(!has_wt_shim(&bin));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_program_with_no_parent_folder_gives_no_h0x_wt_shim() {
        let root = scratch("wt-noparent");
        link_wt(&root, Path::new(if cfg!(windows) { r"C:\" } else { "/" })).unwrap();
        assert!(!has_wt_shim(&root));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The shim is a link to the tool: a symlink in its place (to anything) is not trusted as the tool.
    #[cfg(unix)]
    #[test]
    fn an_h0x_wt_that_is_a_symlink_gets_no_shim() {
        let root = scratch("wt-symlink");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = install_in(&root, false);
        std::fs::write(root.join("elsewhere"), "not the tool").unwrap();
        std::fs::create_dir_all(root.join("h0x-core-tools")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("h0x-core-tools/h0x-wt")).unwrap();
        link_wt(&bin, &exe).unwrap();
        assert!(!has_wt_shim(&bin), "a symlinked h0x-wt got a shim");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn h0x_wt_gets_a_shim_in_a_unicode_install_folder_and_the_claude_shim_is_untouched() {
        let root = scratch("wt-unicode");
        let bin = root.join("shim \u{00fc}");
        std::fs::create_dir_all(&bin).unwrap();
        let dir = root.join("Programme \u{65e5}\u{672c} \u{00e9}");
        std::fs::create_dir_all(&dir).unwrap();
        let exe = install_in(&dir, true);
        link(&bin, &exe).unwrap();
        link_wt(&bin, &exe).unwrap();
        let tool = dir.join("h0x-core-tools").join(WT);
        #[cfg(unix)]
        {
            assert_eq!(std::fs::read_link(bin.join("h0x-wt")).unwrap(), tool);
            assert_eq!(std::fs::read_link(bin.join("claude")).unwrap(), exe);
            assert!(!bin.join(".h0x-wt.tmp").exists());
        }
        #[cfg(windows)]
        {
            assert_eq!(std::fs::read(bin.join("h0x-wt.exe")).unwrap(), std::fs::read(&tool).unwrap());
            assert_eq!(std::fs::read(bin.join("claude.exe")).unwrap(), std::fs::read(&exe).unwrap());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A plain terminal (not started by a HyperOx core) never gets the shim folder on PATH, so no
    /// h0x-wt there; a HyperOx terminal gets it first, and another core's shim folder is dropped.
    #[test]
    fn only_a_hyperox_terminal_gets_the_shim_folder_holding_h0x_wt() {
        let root = scratch("wt-plain");
        let state = root.join("state");
        let bin = paths(&state).bin_dir();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join(MARKER), "").unwrap();
        let exe = install_in(&root, true);
        link_wt(&bin, &exe).unwrap();
        assert!(bin.starts_with(&state), "the shim folder lives in the core's state, not on a common PATH");

        let foreign = root.join("other-core-bin");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(MARKER), "").unwrap();
        std::fs::write(foreign.join(WT), "another core's h0x-wt").unwrap();
        let plain = path_of(&[Path::new(if cfg!(windows) { r"C:\Windows" } else { "/usr/bin" }), &foreign]);
        let plain = plain.to_string_lossy().into_owned();
        assert!(std::env::split_paths(&plain).all(|d| d != bin), "a plain terminal's PATH has no shim folder");

        let mut env = BTreeMap::from([("PATH".to_string(), plain)]);
        prepend_path(&mut env, &bin);
        let dirs: Vec<PathBuf> = std::env::split_paths(&env["PATH"]).collect();
        assert_eq!(dirs[0], bin);
        assert!(has_wt_shim(&dirs[0]));
        assert!(!dirs.contains(&foreign), "another core's shim folder (and its h0x-wt) is dropped: {dirs:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The `h0x-wt.exe.old-*` names in `bin`, sorted.
    #[cfg(windows)]
    fn old_wt_ones(bin: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(bin)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("h0x-wt.exe.old-"))
            .collect();
        names.sort();
        names
    }

    /// As claude.exe: a running h0x-wt.exe shim is renamed away, a fresh link takes its name, and the
    /// renamed one is swept at the next start once it has ended. claude's leftovers are not h0x-wt's.
    #[cfg(windows)]
    #[test]
    fn on_windows_a_running_h0x_wt_shim_is_renamed_away_and_swept_and_claudes_are_left() {
        let root = scratch("wt-running");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let old_build = root.join("old-wt.exe");
        cmd_copy(&old_build);
        super::link(&bin, &old_build, "h0x-wt").unwrap();
        let shim = bin.join("h0x-wt.exe");
        let mut child = running(&shim);

        std::fs::write(bin.join("claude.exe.old-7-1"), "claude's leftover").unwrap();
        std::fs::create_dir_all(root.join("core")).unwrap();
        let exe = install_in(&root.join("core"), true);
        link_wt(&bin, &exe).unwrap();
        let renamed = old_wt_ones(&bin);
        assert!(renamed.len() <= 1, "{renamed:?}");
        assert!(
            renamed.iter().all(|n| n.starts_with(&format!("h0x-wt.exe.old-{}-", std::process::id()))),
            "{renamed:?}"
        );
        assert_eq!(std::fs::read(&shim).unwrap(), b"wt");
        assert!(child.try_wait().unwrap().is_none(), "the running h0x-wt was not disturbed");

        child.kill().unwrap();
        child.wait().unwrap();
        link_wt(&bin, &exe).unwrap();
        assert_eq!(old_wt_ones(&bin), Vec::<String>::new(), "swept once it ended");
        assert!(bin.join("claude.exe.old-7-1").exists(), "h0x-wt's start does not sweep claude's leftovers");
        let _ = std::fs::remove_dir_all(root);
    }

    /// An h0x-wt.exe shim of the same build (a copy: same size and write time) is left alone.
    #[cfg(windows)]
    #[test]
    fn on_windows_an_h0x_wt_shim_of_the_same_build_is_left_alone() {
        let root = scratch("wt-same");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = install_in(&root, true);
        let tool = root.join("h0x-core-tools/h0x-wt.exe");
        std::fs::copy(&tool, bin.join("h0x-wt.exe")).unwrap();
        let id = |p: &Path| crate::platform::file_identity(&std::fs::metadata(p).unwrap());
        let before = id(&bin.join("h0x-wt.exe"));
        link_wt(&bin, &exe).unwrap();
        assert_eq!(id(&bin.join("h0x-wt.exe")), before, "not relinked");
        assert_eq!(old_wt_ones(&bin), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_core_answers_become_a_url_nothing_or_one_line() {
        use serde_json::json;
        let url = "http://127.0.0.1:5001";
        assert_eq!(from_reply(Ok(json!({"url": url}))), Guard::Url(url.into()));
        assert_eq!(from_reply(Ok(json!({"off": true}))), Guard::Off);
        assert_eq!(from_reply(Ok(json!({}))), Guard::Note(error_note("unexpected answer")));
        assert_eq!(
            from_reply(Ok(json!({"error": "safeagents: boom"}))),
            Guard::Note(
                "Hyper-0x Safe agents: the guard could not start (safeagents: boom). This Claude Code session is NOT checked."
                    .into()
            )
        );
        assert_eq!(from_reply(Err("timed out".into())), Guard::Note(error_note("timed out")),);
        // an address that is not our loopback proxy is never put in the environment
        for bad in ["http://evil.example:1", "https://127.0.0.1:1", "", "http://127.0.0.1.evil:1"] {
            assert_eq!(from_reply(Ok(json!({"url": bad}))), Guard::Note(error_note("unexpected answer")), "{bad}");
        }
    }

    #[test]
    fn notes_are_one_line_without_control_characters() {
        assert_eq!(
            skip_note("CLAUDE_CODE_USE_BEDROCK is set"),
            "Hyper-0x Safe agents: not checking this session (CLAUDE_CODE_USE_BEDROCK is set)."
        );
        let note = error_note("a\r\nb\x1b[31mred\x07");
        assert_eq!(
            note,
            "Hyper-0x Safe agents: the guard could not start (ab[31mred). This Claude Code session is NOT checked."
        );
        assert!(without_controls(&"x".repeat(500)).len() <= 200);
    }

    // ---- SA-3 edges: what a core answer may put in Claude's environment, and the notes ----

    const CANNOT: &str = "Hyper-0x Safe agents: the guard could not start (";
    const NOT_CHECKED: &str = "). This Claude Code session is NOT checked.";

    /// Where a URL makes Node (WHATWG URL) connect: only `127.0.0.1` on a real port counts as our
    /// guard. Tabs and newlines are dropped by the parser and `\` is a path separator, so the
    /// authority ends at the first of `/ ? # \`, and must hold no userinfo (`@`) or whitespace.
    fn only_the_local_guard(url: &str) -> bool {
        let Some(rest) = url.strip_prefix("http://127.0.0.1:") else { return false };
        let port: String = rest.chars().take_while(|c| !matches!(c, '/' | '?' | '#' | '\\')).collect();
        !url.chars().any(|c| c.is_control() || c.is_whitespace())
            && !port.is_empty()
            && port.chars().all(|c| c.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p != 0)
    }

    fn reason_of(note: &str) -> &str {
        note.strip_prefix(CANNOT).and_then(|n| n.strip_suffix(NOT_CHECKED)).unwrap_or_else(|| panic!("{note:?}"))
    }

    #[test]
    fn a_crafted_core_url_never_points_claude_anywhere_but_the_local_guard() {
        use serde_json::json;
        // Each of these starts with `http://127.0.0.1:` yet Node connects to evil.example.
        for bad in [
            "http://127.0.0.1:1@evil.example/",
            "http://127.0.0.1:1@evil.example:443",
            "http://127.0.0.1:80:pw@evil.example",
            "http://127.0.0.1:1\t@evil.example",
            "http://127.0.0.1:1\n@evil.example",
            "http://127.0.0.1:1\r\n@evil.example",
            "http://127.0.0.1:1 @evil.example",
            "http://127.0.0.1.evil.com/",
            "https://127.0.0.1:1",
            "http://localhost:1",
            "http://[::1]:1",
            " http://127.0.0.1:1",
        ] {
            let got = from_reply(Ok(json!({"url": bad})));
            assert_eq!(got, Guard::Note(error_note("unexpected answer")), "{bad:?}");
        }
    }

    #[test]
    fn a_core_url_without_a_usable_port_is_an_unexpected_answer() {
        use serde_json::json;
        for bad in [
            "http://127.0.0.1:",
            "http://127.0.0.1:/",
            "http://127.0.0.1:0",
            "http://127.0.0.1:65536",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:abc",
            "http://127.0.0.1:1x",
            "http://127.0.0.1:-1",
        ] {
            let got = from_reply(Ok(json!({"url": bad})));
            assert_eq!(got, Guard::Note(error_note("unexpected answer")), "{bad:?}");
        }
    }

    #[test]
    fn a_good_core_url_is_passed_on_exactly_and_ports_1_and_65535_are_good() {
        use serde_json::json;
        for good in ["http://127.0.0.1:1", "http://127.0.0.1:65535", "http://127.0.0.1:5001"] {
            assert_eq!(from_reply(Ok(json!({"url": good}))), Guard::Url(good.into()), "{good}");
        }
        // with a path or query: whatever is accepted still reaches only the local guard
        for odd in ["http://127.0.0.1:5001/v1", "http://127.0.0.1:5001?x=1", "http://127.0.0.1:5001#f"] {
            if let Guard::Url(url) = from_reply(Ok(json!({"url": odd}))) {
                assert!(only_the_local_guard(&url), "{url:?}");
                assert_eq!(url, odd);
            }
        }
    }

    #[test]
    fn a_url_with_off_or_an_error_beside_it_is_still_only_ever_the_local_guard() {
        use serde_json::json;
        let url = "http://127.0.0.1:5001";
        assert_eq!(from_reply(Ok(json!({"url": url, "off": true}))), Guard::Url(url.into()));
        assert_eq!(from_reply(Ok(json!({"url": url, "error": "x"}))), Guard::Url(url.into()));
        // a bad url never wins over the error, and is never used
        let got = from_reply(Ok(json!({"url": "http://evil.example:1", "error": "safeagents: boom"})));
        assert!(matches!(&got, Guard::Note(n) if n.starts_with(CANNOT) && n.ends_with(NOT_CHECKED)), "{got:?}");
        assert_eq!(from_reply(Ok(json!({"off": true, "error": "x"}))), Guard::Note(error_note("x")));
    }

    #[test]
    fn an_answer_that_is_not_the_expected_object_warns_instead_of_running_silently_unchecked() {
        use serde_json::json;
        for odd in [
            json!(null),
            json!([]),
            json!([{"url": "http://127.0.0.1:5001"}]),
            json!(5),
            json!(true),
            json!("http://127.0.0.1:5001"),
            json!({"url": 5001}),
            json!({"url": ["http://127.0.0.1:5001"]}),
            json!({"error": 5}),
            json!({"error": {"message": "boom"}}),
        ] {
            assert_eq!(from_reply(Ok(odd.clone())), Guard::Note(error_note("unexpected answer")), "{odd}");
        }
    }

    #[test]
    fn an_empty_or_blank_error_still_warns() {
        use serde_json::json;
        for error in ["", "\x1b", "\r\n", "\u{0}"] {
            let got = from_reply(Ok(json!({"error": error})));
            assert!(matches!(&got, Guard::Note(n) if reason_of(n).is_empty()), "{error:?}: {got:?}");
        }
        let got = from_reply(Err(String::new()));
        assert!(matches!(&got, Guard::Note(n) if n.starts_with(CANNOT)), "{got:?}");
    }

    #[test]
    fn a_huge_hostile_error_becomes_one_short_clean_line() {
        let mut error = String::new();
        while error.len() < 10 * 1024 {
            error.push_str("\x1b[31mred\x1b[0m\r\nline\x07\u{9b}2J\u{7f}\u{0}\t");
        }
        let note = error_note(&error);
        assert!(!note.chars().any(char::is_control), "{note:?}");
        assert!(!note.contains('\n') && !note.contains('\r'));
        let reason = reason_of(&note);
        assert_eq!(reason.chars().count(), 200);
        assert!(reason.starts_with("[31mred[0mline2J[31mred"), "{reason:?}");
        // the same for the skip note
        let skip = skip_note(&error);
        assert!(!skip.chars().any(char::is_control) && skip.ends_with(")."), "{skip:?}");
        let reason = skip.strip_prefix("Hyper-0x Safe agents: not checking this session (").unwrap();
        assert_eq!(reason.strip_suffix(").").unwrap().chars().count(), 200);
    }

    #[test]
    fn the_200_character_cut_counts_characters_and_never_splits_one() {
        let cut = |s: &str| reason_of(&error_note(s)).to_string();
        let a199 = "a".repeat(199);
        assert_eq!(cut(&a199), a199, "199: unchanged");
        assert_eq!(cut(&format!("{a199}é")), format!("{a199}é"), "200 with a 2-byte last char: unchanged");
        assert_eq!(cut(&format!("{a199}é漢🦀")), format!("{a199}é"), "201+: the 200th char kept whole");
        assert_eq!(cut(&format!("{a199}🦀x")), format!("{a199}🦀"), "a 4-byte char at the cut");
        assert_eq!(cut(&"漢".repeat(200)), "漢".repeat(200));
        assert_eq!(cut(&"漢".repeat(201)), "漢".repeat(200));
        // removed control characters do not count towards the 200
        assert_eq!(cut(&format!("{}{}", "\x1b".repeat(50), "b".repeat(250))), "b".repeat(200));
    }

    #[test]
    fn a_skip_note_keeps_a_windows_path_with_spaces_as_it_is() {
        let reason = r"C:\Users\A B\.claude\settings.json sets ANTHROPIC_BASE_URL";
        assert_eq!(skip_note(reason), format!("Hyper-0x Safe agents: not checking this session ({reason})."));
    }

    #[test]
    fn the_guard_is_waited_for_40_s_in_all_and_2_s_for_the_connection() {
        assert_eq!(ENSURE_LIMIT, std::time::Duration::from_secs(40));
        assert_eq!(CONNECT_LIMIT, std::time::Duration::from_secs(2));
    }

    #[test]
    fn every_spelling_of_claude_routes_as_the_one_name_claude() {
        // `run` compares the name with "claude": `program` must give that exact name back.
        let yes: &[&str] = if cfg!(windows) {
            &["claude", "CLAUDE", "Claude.exe", r"C:\x y\CLAUDE.EXE"]
        } else {
            &["claude", "/x y/claude"]
        };
        for name in yes {
            assert_eq!(program(OsStr::new(name)), Some("claude"), "{name:?}");
        }
        for name in ["claude-code", "claude.exe.old", "xclaude"] {
            assert_ne!(program(OsStr::new(name)), Some("claude"), "{name:?}");
        }
    }

    #[test]
    fn format_characters_and_url_secrets_never_reach_a_note() {
        // bidi controls, zero-width characters and a BOM are dropped like control characters
        let note = error_note("a\u{202E}b\u{2066}c\u{2069}d\u{200B}e\u{FEFF}f\u{AD}g");
        assert_eq!(reason_of(&note), "abcdefg");
        let format = crate::safeagents::is_format;
        assert!(!format('a') && !format('é') && !format('漢') && !format('🦀'));
        // userinfo, query and fragment are cut from any URL; tokens are redacted
        let note = error_note("cannot reach https://user:pass@gw.example/v1?key=abc#frag now");
        assert_eq!(reason_of(&note), "cannot reach https://gw.example/v1 now");
        let note = skip_note("see http://a:b@h:1/x?token=1");
        assert_eq!(note, "Hyper-0x Safe agents: not checking this session (see http://h:1/x).");
        assert!(!error_note("password=hunter2 failed").contains("hunter2"));
    }

    #[test]
    fn the_scan_request_never_holds_the_launch_longer_than_200_ms() {
        assert!(SCAN_LIMIT <= std::time::Duration::from_millis(200));
        assert!(SCAN_CONNECT_LIMIT <= SCAN_LIMIT);
    }

    // --- the sessions hint for Codex (TEAM-2 test writer) -----------------------------------

    const KEY: &str = "developer_instructions";

    /// One Codex launch from `proj/sub`, all in scratch: its home, two projects, the machine-wide file.
    struct Launch {
        root: PathBuf,
    }

    impl Launch {
        fn new(name: &str) -> Launch {
            let root = scratch(name);
            for dir in ["home", "proj/.codex", "proj/sub/.codex", "other/.codex", "other/deep/er"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            Launch { root }
        }

        /// The flags for `args`, or None; anything but no flag or one pair is an error.
        fn flags(&self, args: &[&str]) -> Option<Vec<OsString>> {
            let at = |name: &str| self.root.join(name);
            let (home, cwd, hint) = (at("home"), at("proj/sub"), crate::session_hook::SESSIONS_HINT);
            let flags = codex_hint(&os(args), Some(&home), &at("system.toml"), Some(&cwd), hint);
            assert!(matches!(flags.len(), 0 | 2), "{flags:?}");
            (!flags.is_empty()).then_some(flags)
        }

        /// Whether the hint is added while `file` holds `text`.
        fn hinted_with(&self, file: &str, text: &[u8], args: &[&str]) -> bool {
            let file = self.root.join(file);
            std::fs::write(&file, text).unwrap();
            let added = self.flags(args).is_some();
            std::fs::remove_file(file).unwrap();
            added
        }
    }

    impl Drop for Launch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Every file Codex takes the setting from, with the words that make it look there.
    const PLACES: [(&str, &[&str]); 13] = [
        ("system.toml", &["hi"]),
        ("home/config.toml", &["hi"]),
        ("home/work.config.toml", &["-p", "work"]),
        ("home/work.config.toml", &["-pwork", "hi"]),
        ("home/work.config.toml", &["-p=work"]),
        ("home/work.config.toml", &["exec", "--profile", "work"]),
        ("home/work.config.toml", &["--profile=work"]),
        ("proj/sub/.codex/config.toml", &["hi"]),
        ("proj/.codex/config.toml", &["hi"]),
        ("other/.codex/config.toml", &["-C", "../../other/deep/er"]),
        ("other/.codex/config.toml", &["-C../../other"]),
        ("other/.codex/config.toml", &["--cd", "../../other/deep"]),
        ("other/.codex/config.toml", &["--cd=../../other/deep"]),
    ];

    #[test]
    fn a_codex_without_instructions_of_its_own_gets_the_hint_as_one_toml_value() {
        let l = Launch::new("hint");
        for args in [&[][..], &["exec", "hi"], &["-p", "none"], &["-c", "model=o3"], &["-c"]] {
            let flags = l.flags(args).unwrap_or_else(|| panic!("no hint for {args:?}"));
            assert_eq!(flags[0], "-c");
            let table: toml::Table = flags[1].to_str().unwrap().parse().unwrap();
            assert_eq!(table.len(), 1);
            assert_eq!(table[KEY].as_str(), Some(crate::session_hook::SESSIONS_HINT));
        }
    }

    #[test]
    fn instructions_on_the_command_line_are_theirs_in_every_spelling() {
        let l = Launch::new("hint-line");
        for args in [
            &["-c", "developer_instructions=mine"][..],
            &["-c", "developer_instructions = \"mine\""],
            &["-c", " developer_instructions=\"\""],
            &["-cdeveloper_instructions=mine", "hi"],
            &["-c=developer_instructions=mine"],
            &["--config", "developer_instructions=mine"],
            &["--config=developer_instructions=mine"],
            &["-c", "\"developer_instructions\"=mine"],
            &["exec", "--json", "-c", "developer_instructions=mine", "hi"],
            &["-c", "model=o3", "--config", "developer_instructions=mine"],
            &["resume", "--last", "--config=developer_instructions=mine", "--", "hi"],
        ] {
            assert_eq!(l.flags(args), None, "{args:?}");
        }
        for not_theirs in [
            &["--", "-c", "developer_instructions=mine"][..],
            &["developer_instructions=mine"],
            &["--config", "model=developer_instructions"],
        ] {
            assert!(l.flags(not_theirs).is_some(), "{not_theirs:?}");
        }
    }

    #[test]
    fn instructions_given_to_a_profile_on_the_command_line_are_theirs() {
        let l = Launch::new("hint-line-profile");
        for value in ["profiles.work.developer_instructions=mine", "profiles.\"my work\".developer_instructions=mine"] {
            assert_eq!(l.flags(&["-p", "work", "-c", value]), None, "{value}");
        }
    }

    #[test]
    fn instructions_in_any_file_codex_reads_are_theirs_and_look_alike_keys_are_not() {
        let l = Launch::new("hint-files");
        for (file, args) in PLACES {
            for own in [
                "developer_instructions = \"mine\"\n",
                "model = \"o3\"\r\ndeveloper_instructions = \"\"\"\r\nmine\r\n\"\"\"\r\n",
                "\"developer_instructions\" = \"\"\n",
                "[profiles.work]\ndeveloper_instructions = \"mine\"\n",
                "[profiles]\nwork = { developer_instructions = \"mine\" }\n",
            ] {
                assert!(!l.hinted_with(file, own.as_bytes(), args), "{file} {args:?}: {own:?}");
            }
            for other in [
                "",
                "# developer_instructions = \"mine\"\n",
                "developer_instructions_x = \"mine\"\n",
                "x_developer_instructions = \"mine\"\n",
                "model = \"developer_instructions\"\n",
                "[tui]\ndeveloper_instructions = \"mine\"\n",
                "[profiles.work]\ndeveloper_instructions_x = \"mine\"\n",
                "profiles = 7\n",
            ] {
                assert!(l.hinted_with(file, other.as_bytes(), args), "{file} {args:?}: {other:?}");
            }
        }
        for args in [&["-c", "developer_instructions_x=mine"][..], &["--config=developer_instructions_x=mine"]] {
            assert!(l.flags(args).is_some(), "{args:?}");
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_gives_no_hint_wherever_it_stands() {
        let l = Launch::new("hint-unreadable");
        for (file, args) in PLACES {
            for broken in [&b"this is [not toml"[..], b"model = ", b"\xff\xfe = 1\n"] {
                assert!(!l.hinted_with(file, broken, args), "{file} {args:?}: {broken:?}");
            }
            // A folder where the file goes: an error other than "missing".
            let path = l.root.join(file);
            std::fs::create_dir(&path).unwrap();
            assert_eq!(l.flags(args), None, "{file} {args:?}: a folder");
            std::fs::remove_dir(&path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&path, "model = \"o3\"\n").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
                // Root reads it all the same.
                if std::fs::read(&path).is_err() {
                    assert_eq!(l.flags(args), None, "{file} {args:?}: no permission");
                }
                std::fs::remove_file(&path).unwrap();
            }
            assert!(l.flags(args).is_some(), "{file} {args:?}: gone again");
        }
    }

    #[test]
    fn without_a_codex_home_or_a_current_folder_there_is_no_hint() {
        let l = Launch::new("hint-nowhere");
        let (home, system) = (l.root.join("home"), l.root.join("system.toml"));
        assert!(codex_hint(&[], None, &system, Some(&l.root), "x").is_empty());
        assert!(codex_hint(&[], Some(&home), &system, None, "x").is_empty());
        // A home that was never made is only missing.
        assert_eq!(codex_hint(&[], Some(&l.root.join("no home")), &system, Some(&l.root), "x").len(), 2);
    }

    /// Codex resolves the `--cd` folder before it looks for project files above it.
    #[cfg(unix)]
    #[test]
    fn a_project_reached_through_a_link_still_keeps_its_own_instructions() {
        let l = Launch::new("hint-link");
        std::os::unix::fs::symlink(l.root.join("other/deep/er"), l.root.join("proj/sub/link")).unwrap();
        assert!(!l.hinted_with("other/.codex/config.toml", b"developer_instructions = \"mine\"\n", &["--cd", "link"]));
    }

    #[test]
    fn a_file_lacks_a_key_only_when_it_is_gone_or_an_object_without_it() {
        let dir = std::env::temp_dir().join(format!("h0x-shim-lacks-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Zo\u{eb} settings.json");
        assert!(file_lacks(&file, "tui") && file_lacks(&dir.join("gone").join("s.json"), "tui"), "not there");
        assert!(!file_lacks(&dir, "tui"), "a folder");
        let rows: [(&[u8], bool); 19] = [
            (b"{}", true),
            (b" \r\n{ \"a\": 1 }\r\n", true),
            (b"\xef\xbb\xbf{}", true),
            (b"{\"TUI\": 1, \"tui \": 1, \"a\": {\"tui\": 1}}", true),
            (b"{\"a\": \"\\\"tui\\\": 1\"}", true),
            (b"{\"a\": 1, \"a\": 2}", true),
            (b"{\"tui\": \"default\"}", false),
            (b"{\"tui\": null}", false),
            (b"{\"t\\u0075i\": 1}", false),
            (b"\xef\xbb\xbf{\"tui\": 1}", false),
            (b"", false),
            (b"\xef\xbb\xbf", false),
            (b"  ", false),
            (b"{", false),
            (b"{} {}", false),
            (b"{\"a\": 1,}", false),
            (b"// note\n{}", false),
            (b"[\"a\"]", false),
            (b"{\"a\": \"\xff\"}", false),
        ];
        for (text, want) in rows {
            std::fs::write(&file, text).unwrap();
            assert_eq!(file_lacks(&file, "tui"), want, "{}", String::from_utf8_lossy(text));
        }
        // UTF-16, as PowerShell 5 writes it.
        let wide: Vec<u8> = "\u{feff}{}".encode_utf16().flat_map(u16::to_le_bytes).collect();
        std::fs::write(&file, wide).unwrap();
        assert!(!file_lacks(&file, "tui"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_last_settings_before_the_double_dash_are_the_ones_read() {
        let found = |args: &[&str]| last_settings(&os(args)).ok().map(|(s, map)| (s.at, s.prefix, s.inline, map.len()));
        assert_eq!(found(&["--settings", "{\"a\":1}"]), Some((1, "", true, 1)));
        assert_eq!(found(&["--settings={}", "--settings", " {\"a\":1,\"b\":2} "]), Some((2, "", true, 2)));
        assert_eq!(found(&["--settings", "{}", "--settings={\"a\":1}"]), Some((2, "--settings=", true, 1)));
        assert_eq!(found(&["--settings", "{}", "--", "--settings", "{\"a\":1}"]), Some((1, "", true, 0)));
        for args in [
            &[][..],
            &["x"],
            &["--settings"],
            &["--settings="],
            &["--settings", "--", "{}"],
            &["--", "--settings", "{}"],
            &["--settings", "{}", "--settings", "{broken}"],
            &["--settings", "[]"],
            &["--settings-file", "{}"],
        ] {
            assert_eq!(found(args), None, "{args:?}");
        }
    }
}
