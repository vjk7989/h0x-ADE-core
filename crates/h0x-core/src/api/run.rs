//! `terminal.run`: start a program or template, and with `wait` see it through like a shell.

use super::*;

pub(super) async fn terminal_run(core: Ctx<'_>, mut p: RunParams) -> Result<RunResult, RpcError> {
    // A template is found only by template lookup, never by terminal name.
    let template = match p.argv.first() {
        Some(name) => crate::templates::load(&core.paths, name)?,
        None => None,
    };
    let first = template.as_ref().map(|t| crate::templates::first_message(t, &p.argv[1..].join(" ")));
    match (&template, p.line.take(), p.argv.is_empty()) {
        // A shell line (VAR=value prefixes, quotes, ~); sh replaces itself with a single command.
        (Some(t), None, _) => p.argv = vec!["sh".into(), "-c".into(), t.command.clone()],
        // The shell is this machine's: the caller may be on another kind.
        (None, Some(line), true) => p.argv = crate::platform::shell_line(&line),
        (None, None, true) => p.argv = crate::config::load(&core.paths.config)?.shell()?,
        (None, None, false) => {}
        _ => return Err(RpcError::invalid_params("give argv or line, not both")),
    }
    let quiet_ready = template.as_ref().is_some_and(|t| t.ready_when_quiet);
    let caller = p.caller.clone();
    let timeout = if p.wait { Some(wait_timeout(core, p.timeout)?) } else { None }; // checked before it starts
    if p.wait {
        no_pagers(&mut p.env);
    }
    let (started, hold) = start(core, p, template).await?;
    let id = started.id();
    let first_message = match first.filter(|text| !text.is_empty()) {
        // The program is started: its task is typed even if the caller leaves, only the wait ends.
        Some(text) => Some(
            crate::server::SEND_CANCELLED
                .scope(Default::default(), core.first_message(id, quiet_ready, &text, caller.as_deref()))
                .await,
        ),
        None => None,
    };
    if let Some(failed) = first_message.as_ref().filter(|f| !f.sent) {
        let mut st = core.lock();
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            t.first_message = Some(failed.clone());
            core.save(&st);
        }
    }
    let (wait, output) = match timeout {
        None => (None, None),
        Some(timeout) => {
            // A template's task: wait for the turn it started, not the idle before it.
            let after_turn = first_message.as_ref().and_then(|f| f.turn);
            let r = watched(core, caller.clone(), id, WaitSpec { output: None, timeout, after_turn }).await?;
            let full_screen = core.lock().screens.get(&id).is_some_and(|s| s.alt_screen());
            let read = ReadParams {
                terminal: crate::terminals::address(id),
                caller: None,
                lines: if full_screen { 0 } else { FINISHED_LINES },
            };
            let text = terminal_read(core, read).await.map(|r| r.text).unwrap_or_default();
            // A finished `--rm` terminal can't be read again: name no command.
            let gone = core.lock().reg.terminals.get(&id).is_some_and(|t| t.rm && !t.is_live());
            let text = if gone { cut(text, "") } else { tail(text, id) };
            (Some(r), Some(text))
        }
    };
    drop(hold); // read: a finished `--rm` terminal goes before the reply
    let _ = core.flush_observed().await; // it runs, saved or not; `save_error` tells
    Ok(RunResult { terminal: Public(started), first_message, wait, output })
}

/// A pager in a real terminal waits for a person: a run nobody types into would hang on it.
pub(crate) fn no_pagers(env: &mut std::collections::BTreeMap<String, String>) {
    for pager in ["PAGER", "GIT_PAGER", "GH_PAGER"] {
        env.entry(pager.into()).or_insert_with(|| "cat".into());
    }
}

/// Output a run hands back: at most `RUN_OUTPUT` bytes, whole lines from the
/// end (errors are at the end), saying where the rest is.
pub(crate) fn tail(text: String, id: u32) -> String {
    cut(text, &format!(": h0x-core read {} --lines {FINISHED_LINES}", crate::terminals::address(id)))
}

/// `tail` with `rest` naming where the rest is.
fn cut(text: String, rest: &str) -> String {
    const RUN_OUTPUT: usize = 50_000;
    if text.len() <= RUN_OUTPUT {
        return text;
    }
    let mut from = text.len() - RUN_OUTPUT;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let from = text[from..].find('\n').map_or(from, |at| from + at + 1);
    format!("[h0x-core] earlier output cut{rest}\n{}", &text[from..])
}

/// A stopping core starts nothing: whatever it started now would outlive the stop.
pub(crate) fn not_stopping(st: &crate::runtime::State) -> Result<(), RpcError> {
    match st.stopping {
        true => Err(RpcError::new("unavailable", "the core is stopping", "run it again once it has stopped")),
        false => Ok(()),
    }
}

/// Sessions start sessions down to this many levels below the one a person started.
const MAX_LEVELS: usize = 3;

/// Refuses a run asked from a terminal here that is already `MAX_LEVELS` parents down. A parent on
/// another machine counts as one level: its own chain is not known here.
pub(crate) fn check_levels(reg: &crate::terminals::Registry, caller: Option<&str>) -> Result<(), RpcError> {
    let here = |name: &str| reg.terminals.get(&crate::terminals::parse_id(name)?);
    let up = std::iter::successors(caller.and_then(here), |t| here(t.parent.as_deref()?));
    if up.take(MAX_LEVELS).filter(|t| t.parent.is_some()).count() < MAX_LEVELS {
        return Ok(());
    }
    Err(RpcError::invalid_params(format!(
        "not started: this session is already {MAX_LEVELS} levels below the one a person started"
    ))
    .with_hint("do the work here, or report back with h0x-core send and ask for it there"))
}

/// `AGENT 'TASK'` in the form each agent takes a first task. Only a name and one task: a word with a
/// space that is no option and no folder under `cwd` (OpenCode opens a folder given so).
fn first_task(argv: &mut Vec<String>, cwd: &str) {
    let [agent, task] = argv.as_slice() else { return };
    let flag = match agent.as_str() {
        "opencode" => "--prompt",
        "gemini" | "agy" => "-i",
        _ => return,
    };
    if is_task(task, cwd) {
        argv.insert(1, flag.into());
    }
}

/// Whether the word after an agent's name is its first task.
fn is_task(word: &str, cwd: &str) -> bool {
    let folder = std::path::Path::new(cwd).join(word).is_dir();
    !word.starts_with('-') && !word.trim().is_empty() && word.contains(char::is_whitespace) && !folder
}

/// Adds to the task of a plain `AGENT 'TASK'` how to report to `parent`: core tells a parent of a
/// child that is stuck or gone, not of one that is done. A task that says `h0x-core send` has its own.
fn ask_report(argv: &mut [String], cwd: &str, parent: &str) {
    let [agent, task] = argv else { return };
    let plain = matches!(agent.as_str(), "claude" | "codex" | "opencode" | "gemini" | "agy");
    if plain && is_task(task, cwd) && !task.contains("h0x-core send") {
        task.push_str(&format!(
            " When done or stuck, send one report with h0x-core send {parent} 'MESSAGE'. Its first line is DONE: or \
             BLOCKED: plus one sentence. Then short lines: files, commit or branch, checks run and results, what is \
             open or needed to go on. Put long text in a file and send its path."
        ));
    }
}

/// OpenCode's per-run config, merged with the person's own.
const OPENCODE_CONFIG: &str = "OPENCODE_CONFIG_CONTENT";
/// OpenCode 2's per-window `cli.json`: its one background service keeps the env of whoever started it.
const OPENCODE_CLI_CONFIG: &str = "OPENCODE_CLI_CONFIG_CONTENT";
/// The folder of the state folder that holds our OpenCode 2 plugin.
const OPENCODE_PLUGIN: &str = "opencode-sessions";

/// Gives an OpenCode started in this terminal the sessions hint: as a file of the state folder named
/// in `OPENCODE_CONFIG`, and as the text of our plugin named in `OPENCODE_CLI_CONFIG`. A value of the
/// person's own stays; `H0X_SESSIONS_HINT=0` sets none.
fn opencode_hint(env: &mut BTreeMap<String, String>, state: &std::path::Path, child: bool) {
    use crate::session_hook::{CHILD_SESSIONS_HINT, SESSIONS_HINT};
    use serde_json::{Map, Value};
    let files = [("sessions-hint.md", SESSIONS_HINT), ("sessions-hint-child.md", CHILD_SESSIONS_HINT)];
    let (name, text) = files[usize::from(child)];
    let off = env_key(env, "H0X_SESSIONS_HINT").is_some_and(|switch| env[&switch] == "0");
    let ours = |map: &Map<String, Value>| {
        let list = map.get("instructions").and_then(Value::as_array);
        let Some([Value::String(path)]) = list.map(Vec::as_slice) else { return false };
        let name = std::path::Path::new(path).file_name();
        files.iter().any(|(file, _)| name.is_some_and(|name| name == *file))
    };
    if drop_ours(env, OPENCODE_CONFIG, ours) && !off {
        let file = state.join(name);
        if write_if_new(&file, text) {
            let config = serde_json::json!({"instructions": [file.to_string_lossy()]});
            env.insert(OPENCODE_CONFIG.into(), config.to_string());
        }
    }
    let ours = |map: &Map<String, Value>| {
        let last = map.get("plugins").and_then(Value::as_array).and_then(|list| list.last());
        let package = last.and_then(|entry| entry.get("package")?.as_str());
        package.is_some_and(|path| std::path::Path::new(path).file_name().is_some_and(|n| n == OPENCODE_PLUGIN))
    };
    if drop_ours(env, OPENCODE_CLI_CONFIG, ours)
        && !off
        && let Some(config) = opencode_cli_config(env, state, text)
    {
        env.insert(OPENCODE_CLI_CONFIG.into(), config);
    }
}

/// The name under which `env` holds the variable `name`: Windows takes it in any case.
fn env_key(env: &BTreeMap<String, String>, name: &str) -> Option<String> {
    env.keys().find(|k| *k == name || (cfg!(windows) && k.eq_ignore_ascii_case(name))).cloned()
}

/// Removes our own value of `name`, from any core (one started inside another's terminal inherits
/// it). False when the person's own is there.
fn drop_ours(
    env: &mut BTreeMap<String, String>,
    name: &str,
    ours: impl Fn(&serde_json::Map<String, serde_json::Value>) -> bool,
) -> bool {
    let Some(key) = env_key(env, name) else { return true };
    let value = serde_json::from_str(&env[&key]);
    let ours = matches!(value, Ok(serde_json::Value::Object(map)) if map.len() == 1 && ours(&map));
    if ours {
        env.remove(&key);
    }
    ours
}

/// Whether `file` holds `text`, writing it if it does not.
fn write_if_new(file: &std::path::Path, text: &str) -> bool {
    std::fs::read_to_string(file).is_ok_and(|old| old == text)
        || crate::paths::write_atomic_unique(file, text.as_bytes()).is_ok()
}

/// A path as OpenCode takes a plugin's: with forward slashes on Windows too.
fn plugin_path(path: &std::path::Path) -> String {
    let path = path.to_string_lossy();
    if cfg!(windows) { path.replace(std::path::MAIN_SEPARATOR, "/") } else { path.into_owned() }
}

/// The value of `OPENCODE_CLI_CONFIG`: the person's plugins, then ours. OpenCode replaces the list of
/// their `cli.json` with this one, so `None` when theirs cannot be read, or ours cannot be written.
fn opencode_cli_config(env: &BTreeMap<String, String>, state: &std::path::Path, text: &str) -> Option<String> {
    let mut plugins = opencode_own_plugins(env)?;
    let folder = state.join(OPENCODE_PLUGIN);
    // Not `create_dir_all`: a state folder that is gone stays gone. A failure shows at the writes.
    let _ = std::fs::create_dir(&folder);
    let package = r#"{"name":"hyper-0x-sessions","version":"1.0.0","type":"module","exports":{"./tui":"./tui.js"}}"#;
    if !write_if_new(&folder.join("package.json"), package)
        || !write_if_new(&folder.join("tui.js"), include_str!("opencode_tui.js"))
    {
        return None;
    }
    // The entry stays on the session, which may later be opened outside our terminals.
    let text = format!("What follows applies only while the environment variable H0X_TERMINAL_ID is set. {text}");
    plugins.push(serde_json::json!({"package": plugin_path(&folder), "options": {"text": text}}));
    let config = serde_json::json!({"plugins": plugins}).to_string();
    // Windows takes no longer value of one variable.
    (config.len() < 32 << 10).then_some(config)
}

/// The `plugins` of the person's `cli.json`, relative paths made absolute. Empty without the file or
/// the list; `None` when they cannot be told (not plain JSON, not a list, too large).
fn opencode_own_plugins(env: &BTreeMap<String, String>) -> Option<Vec<serde_json::Value>> {
    use serde_json::Value;
    use std::io::Read;
    const MAX: u64 = 64 * 1024;
    let var = |name: &str| env_key(env, name).map(|k| env[&k].as_str()).filter(|v| !v.is_empty());
    // OpenCode's home, as its runtime finds it.
    let home = if cfg!(windows) { var("USERPROFILE").or_else(|| var("HOME")) } else { var("HOME") };
    let config = var("XDG_CONFIG_HOME").map(std::path::PathBuf::from);
    let Some(config) = config.or_else(|| Some(std::path::Path::new(home?).join(".config"))) else {
        return Some(Vec::new());
    };
    if !config.is_absolute() {
        return None; // It would be read against the folder OpenCode is started in.
    }
    let folder = config.join("opencode");
    let file = folder.join("cli.json");
    match std::fs::metadata(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Ok(meta) if meta.is_file() => {}
        _ => return None,
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&file).ok()?.take(MAX + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX {
        return None;
    }
    let mut theirs: serde_json::Map<String, Value> = serde_json::from_slice(&bytes).ok()?;
    let mut plugins = match theirs.remove("plugins") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(list)) => list,
        Some(_) => return None,
    };
    for entry in &mut plugins {
        let path = if entry.is_object() { entry.get_mut("package") } else { Some(entry) };
        if let Some(Value::String(path)) = path
            && (path.starts_with("./")
                || path.starts_with("../")
                || (cfg!(windows) && (path.starts_with(r".\") || path.starts_with(r"..\"))))
        {
            *path = plugin_path(&folder.join(path.as_str()));
        }
    }
    Some(plugins)
}

pub(super) async fn start(
    core: &Arc<Core>,
    mut p: RunParams,
    template: Option<crate::templates::Template>,
) -> Result<(Terminal, Option<Watching>), RpcError> {
    not_stopping(&core.lock())?;
    check_levels(&core.lock().reg, p.caller.as_deref())?;
    core.ensure_holder().await.map_err(|e| {
        RpcError::new(
            "unavailable",
            format!("no holder: {e}"),
            "run h0x-core server restart on this machine, then retry; see holder.log and core.log in the state directory",
        )
    })?;
    let settings = crate::config::load(&core.paths.config)?;
    let (cols, rows) = match p.size {
        Some(size) if size.cols > 0 && size.rows > 0 => (size.cols, size.rows),
        Some(_) => return Err(RpcError::invalid_params("size.cols and size.rows must be at least 1")),
        None => settings.headless()?,
    };
    // A caller on another machine has no folder here: home, then.
    let from_afar = p.caller.as_deref().is_some_and(|c| c.contains('/'));
    let cwd = crate::exec::answering_folder(p.cwd.clone(), from_afar).await?;
    let env = child_env(crate::platform::program_env().await, p.env.clone());
    let identity = format!(
        "{} {}",
        env.get("TERM_PROGRAM").map_or("", String::as_str),
        env.get("TERM_PROGRAM_VERSION").map_or("", String::as_str)
    )
    .trim()
    .to_string();
    // Set once, at start: an explicit parent, else the calling terminal.
    let parent = match (&p.parent, &p.caller) {
        (Some(parent), _) => Some(crate::terminals::address(resolve(core, parent)?)),
        // Started from a terminal on the machine that dialed in: `desktop/t3`.
        (None, Some(caller)) if !p.no_parent && from_afar => {
            caller.split_once('/').and_then(|(_, t)| crate::terminals::parse_id(t)).map(|_| caller.clone())
        }
        (None, Some(caller)) if !p.no_parent => crate::terminals::parse_id(caller)
            .filter(|id| core.lock().reg.terminals.contains_key(id))
            .map(crate::terminals::address),
        _ => None,
    };
    check_levels(&core.lock().reg, parent.as_deref())?; // `--parent` may name a deeper one than the caller
    let child = parent.is_some();
    // Only a parent here that has reported a status: a shell must get nothing typed into it. A
    // caller that waits gets the result anyway.
    if let Some(parent) = parent.as_deref()
        && !p.wait
        && core.notes_on()
        && crate::terminals::parse_id(parent)
            .is_some_and(|id| core.lock().reg.terminals.get(&id).is_some_and(|t| t.is_live() && t.reported))
    {
        ask_report(&mut p.argv, &cwd, parent);
    }
    first_task(&mut p.argv, &cwd);
    let (id, rx, hold) = {
        let mut st = core.lock();
        not_stopping(&st)?;
        let instance = st
            .current()
            .ok_or_else(|| {
                RpcError::new(
                    "unavailable",
                    "no holder: the holder disconnected before the terminal could start",
                    "retry; if it keeps failing, run h0x-core server restart on this machine and check holder.log",
                )
            })?
            .instance
            .clone();
        let new = NewTerminal {
            template,
            die_with_parent: parent.is_some() && !p.outlive_parent,
            parent,
            notify: !p.no_notify,
            rm: p.rm,
            keep: p.keep,
            name: p.name,
            labels: labels(&p.labels),
            argv: p.argv.clone(),
            cwd: cwd.clone(),
            cols,
            rows,
            identity: identity.clone(),
        };
        let id = st.reg.create(new, now_ms())?;
        // Held from here: a short program ends before the wait for it begins.
        let hold = p.wait.then(|| Watching::new(core, &mut st, p.caller.as_deref(), id));
        let mut screen = ghostty_vt::Terminal::new(cols, rows, settings.history_bytes());
        screen.set_xtversion(&identity);
        if let Some(display) = &p.display {
            display.apply(&mut screen);
        }
        st.screens.insert(id, screen);
        let (env, scope) = terminal_env(core, id, &cwd, env, child);
        st.reg.terminals.get_mut(&id).expect("just created").scope = Some(scope);
        let (tx, rx) = tokio::sync::oneshot::channel();
        st.pending.insert(id, tx);
        st.reg.terminals.get_mut(&id).expect("just created").restart_env = p.env;
        let mut argv = p.argv;
        if let Some(exe) = crate::client::own_exe() {
            this_core(&mut argv, &exe);
        }
        let spawn = proto::Spawn { argv, env, cwd, cols, rows };
        st.reg.terminals.get_mut(&id).expect("just created").holder = Some(instance);
        // Queue the snapshot before spawning; the next start kills any unrecorded spawn.
        core.save(&st);
        st.link(id).expect("assigned holder").send(&proto::json_frame(proto::SPAWN, id, &spawn));
        (id, rx, hold)
    };
    let spawn_ms = std::env::var("H0X_CORE_SPAWN_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
    let spawned = tokio::time::timeout(Duration::from_millis(spawn_ms), rx).await;
    let mut st = core.lock();
    match spawned {
        // As it was when it started: with --rm it may already be gone.
        Ok(Ok(Ok(started))) => Ok((started, hold)),
        other => {
            st.pending.remove(&id);
            let keep = st.reg.terminals.get(&id).is_some_and(|t| {
                t.keep && t.is_live() && (t.reason.is_some() || t.pid.is_some() || !matches!(&other, Ok(Ok(Err(_)))))
            });
            if keep {
                let t = st.reg.terminals.get_mut(&id).expect("kept live record");
                if t.pid.is_none() && t.reason.is_none() {
                    t.reason = Some("spawn_pending".into());
                    core.save(&st);
                }
            } else {
                st.screens.remove(&id);
                core.remove(&mut st, id);
            }
            let (error, hint) = match other {
                Ok(Ok(Err(e))) => (e, "check the program name and cwd"),
                _ => (
                    "the holder did not answer".into(),
                    "its program may be on a drive that does not answer; check that, then try again",
                ),
            };
            Err(RpcError::new("spawn_failed", error, hint))
        }
    }
}

/// Per-program runtime fields, shared by initial runs and replacement shells.
/// A terminal that runs `h0x-core` runs this core, not whichever one PATH finds first.
fn this_core(argv: &mut [String], exe: &std::path::Path) {
    let Some(first) = argv.first_mut() else { return };
    let named = if cfg!(windows) {
        first.eq_ignore_ascii_case("h0x-core") || first.eq_ignore_ascii_case("h0x-core.exe")
    } else {
        first == "h0x-core"
    };
    if named {
        *first = exe.to_string_lossy().into_owned();
    }
}

pub(crate) fn terminal_env(
    core: &Core,
    id: u32,
    cwd: &str,
    mut env: BTreeMap<String, String>,
    child: bool,
) -> (BTreeMap<String, String>, String) {
    let address = crate::terminals::address(id);
    claude_telemetry_env(&mut env, crate::telemetry::port(), &address);
    env.insert("H0X_TERMINAL_ID".into(), address);
    opencode_hint(&mut env, &core.paths.state, child);
    if let Some(exe) = crate::client::own_exe() {
        env.insert("H0X_CORE_EXE".into(), exe.to_string_lossy().into_owned()); // the Token Saver hook's command
    }
    env.insert("H0X_TERMINAL_SOCKET".into(), core.paths.socket.display().to_string());
    crate::shim::prepend_path(&mut env, &core.paths.bin_dir());
    let scope = crate::sweep::token();
    env.insert(crate::sweep::VAR.into(), scope.clone());
    // Preserve the requested spelling, including symlinks.
    env.insert("PWD".into(), cwd.into());
    (env, scope)
}

/// Points Claude Code's telemetry at the core's loopback listener, tagged with the terminal.
/// Keys the caller already set win; an existing `OTEL_RESOURCE_ATTRIBUTES` gets the tag appended.
fn claude_telemetry_env(env: &mut BTreeMap<String, String>, port: Option<u16>, terminal: &str) {
    let Some(port) = port else { return };
    let tag = format!("h0x.terminal={terminal}");
    match env.get_mut("OTEL_RESOURCE_ATTRIBUTES") {
        Some(attrs) if !attrs.is_empty() => {
            attrs.push(',');
            attrs.push_str(&tag);
        }
        _ => {
            env.insert("OTEL_RESOURCE_ATTRIBUTES".into(), tag);
        }
    }
    let endpoint = format!("http://127.0.0.1:{port}");
    for (key, value) in [
        ("CLAUDE_CODE_ENABLE_TELEMETRY", "1"),
        ("OTEL_LOGS_EXPORTER", "otlp"),
        ("OTEL_METRICS_EXPORTER", "none"),
        ("OTEL_TRACES_EXPORTER", "none"),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json"),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint.as_str()),
    ] {
        env.entry(key.into()).or_insert_with(|| value.into());
    }
    let set = |key: &str| env.get(key).is_some_and(|v| !v.is_empty());
    // The token goes only to our own receiver, after any headers already set.
    if env["OTEL_EXPORTER_OTLP_ENDPOINT"] != endpoint || set("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT") {
        return;
    }
    const COMMON: &str = "OTEL_EXPORTER_OTLP_HEADERS";
    const LOGS: &str = "OTEL_EXPORTER_OTLP_LOGS_HEADERS";
    // The logs' own headers override the common ones; another signal's endpoint must not get the token.
    let logs_only =
        set(LOGS) || set("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT") || set("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT");
    let mut headers = env.get(if set(LOGS) { LOGS } else { COMMON }).cloned().unwrap_or_default();
    if !headers.is_empty() {
        headers.push(',');
    }
    headers.push_str(&format!("x-h0x-token={}", crate::telemetry::token()));
    env.insert(if logs_only { LOGS } else { COMMON }.into(), headers);
}

/// The core's environment with its own terminal identity and explicit client overrides.
pub(crate) fn child_env(base: BTreeMap<String, String>, extra: BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = base
        .into_iter()
        .filter(|(k, _)| {
            // WT_*: the Windows Terminal the core was started in, not this terminal.
            !k.get(..3).is_some_and(|prefix| prefix.eq_ignore_ascii_case("WT_"))
                && !IDENTITY_VARS.contains(&k.as_str())
                && ![
                    "H0X_TERMINAL_ID",
                    "H0X_CORE_EXE",
                    crate::sweep::VAR,
                    crate::sweep::RUNTIME,
                    crate::exec::LAUNCH_DIR_VAR,
                    "H0X_PAVII_MEMORY",
                    "H0X_PAVII_MEMORY_DIR",
                ]
                .contains(&k.as_str())
        })
        .collect();
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("COLORTERM".into(), "truecolor".into());
    env.insert("TERM_PROGRAM".into(), "ghostty".into());
    crate::platform::merge_env(&mut env, extra);
    env.retain(|k, _| k != crate::exec::LAUNCH_DIR_VAR);
    if let Ok(session) = std::env::var("H0X_CORE_SESSION") {
        env.insert("H0X_CORE_SESSION".into(), session);
    }
    if let Some(lang) = crate::locale::for_programs(&env) {
        env.insert("LANG".into(), lang); // a core started from Finder has none
    }
    if env.get("TERM_PROGRAM").is_some_and(|p| p == "h0x") {
        env.insert("TERM_PROGRAM".into(), "ghostty".into());
        env.remove("TERM_PROGRAM_VERSION"); // the version belonged to whatever we replaced
    }
    env
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    #[test]
    fn claude_telemetry_is_added_only_when_the_listener_runs_and_never_overrides_the_caller() {
        let map = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>()
        };
        let mut off = map(&[("A", "1")]);
        super::claude_telemetry_env(&mut off, None, "t12");
        assert_eq!(off, map(&[("A", "1")]));

        let mut on = map(&[]);
        super::claude_telemetry_env(&mut on, Some(4318), "t12");
        assert_eq!(on["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
        assert_eq!(on["OTEL_LOGS_EXPORTER"], "otlp");
        assert_eq!(on["OTEL_METRICS_EXPORTER"], "none");
        assert_eq!(on["OTEL_TRACES_EXPORTER"], "none");
        assert_eq!(on["OTEL_EXPORTER_OTLP_PROTOCOL"], "http/json");
        assert_eq!(on["OTEL_EXPORTER_OTLP_ENDPOINT"], "http://127.0.0.1:4318");
        assert_eq!(on["OTEL_RESOURCE_ATTRIBUTES"], "h0x.terminal=t12");
        for k in ["OTEL_LOG_USER_PROMPTS", "OTEL_LOG_ASSISTANT_RESPONSES", "OTEL_LOG_TOOL_CONTENT"] {
            assert!(!on.contains_key(k), "{k} must stay off");
        }

        let mut own = map(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
            ("OTEL_LOGS_EXPORTER", "console"),
            ("OTEL_RESOURCE_ATTRIBUTES", "team=x"),
        ]);
        super::claude_telemetry_env(&mut own, Some(4318), "t3");
        assert_eq!(own["OTEL_EXPORTER_OTLP_ENDPOINT"], "http://collector:4318");
        assert_eq!(own["OTEL_LOGS_EXPORTER"], "console");
        assert_eq!(own["OTEL_RESOURCE_ATTRIBUTES"], "team=x,h0x.terminal=t3");

        let mut empty = map(&[("OTEL_RESOURCE_ATTRIBUTES", "")]);
        super::claude_telemetry_env(&mut empty, Some(1), "t1");
        assert_eq!(empty["OTEL_RESOURCE_ATTRIBUTES"], "h0x.terminal=t1");
    }

    #[test]
    fn claude_telemetry_keeps_a_callers_opt_out_and_appends_the_tag_last_to_odd_resource_attributes() {
        let map = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>()
        };
        let mut off = map(&[("CLAUDE_CODE_ENABLE_TELEMETRY", "0"), ("OTEL_LOG_USER_PROMPTS", "0")]);
        super::claude_telemetry_env(&mut off, Some(u16::MAX), "t1");
        assert_eq!(off["CLAUDE_CODE_ENABLE_TELEMETRY"], "0");
        assert_eq!(off["OTEL_LOG_USER_PROMPTS"], "0");
        assert_eq!(off["OTEL_EXPORTER_OTLP_ENDPOINT"], "http://127.0.0.1:65535");
        assert!(!off.contains_key("OTEL_LOG_ASSISTANT_RESPONSES"));

        for caller in ["team=x,", " team = x ", "  ", "h0x.terminal=evil", "team=x,,"] {
            let mut env = map(&[("OTEL_RESOURCE_ATTRIBUTES", caller)]);
            super::claude_telemetry_env(&mut env, Some(4318), "t9");
            let attrs = &env["OTEL_RESOURCE_ATTRIBUTES"];
            assert!(attrs.starts_with(caller), "{caller:?} -> {attrs:?}");
            assert!(attrs.ends_with(",h0x.terminal=t9"), "{caller:?} -> {attrs:?}");
            assert_eq!(attrs.matches("h0x.terminal=t9").count(), 1, "{attrs:?}");
        }
    }

    #[test]
    fn a_bare_h0x_core_is_this_core() {
        let exe = std::path::Path::new("/opt/this/h0x-core");
        let run = |a: &[&str]| {
            let mut v: Vec<String> = a.iter().map(|s| s.to_string()).collect();
            super::this_core(&mut v, exe);
            v
        };
        let own = exe.to_string_lossy().into_owned();
        assert_eq!(run(&["h0x-core", "bridge", "run"]), [own.as_str(), "bridge", "run"]);
        assert_eq!(run(&["h0x-core.exe"])[0], if cfg!(windows) { own.as_str() } else { "h0x-core.exe" });
        assert_eq!(run(&["H0X-CORE.EXE"])[0], if cfg!(windows) { own.as_str() } else { "H0X-CORE.EXE" });
        for other in ["./h0x-core", "/usr/bin/h0x-core", "h0x-core-x", "sh"] {
            assert_eq!(run(&[other])[0], other);
        }
        assert!(run(&[]).is_empty());
    }

    #[test]
    fn a_long_output_keeps_whole_lines_from_its_end_even_mid_character() {
        let text = "é".repeat(30_000) + "\nlast line";
        let cut = super::tail(text, 7);
        assert!(cut.starts_with("[h0x-core] earlier output cut: h0x-core read t7") && cut.ends_with("\nlast line"));
        assert_eq!(super::tail("short".into(), 7), "short");
    }

    #[test]
    fn a_child_never_inherits_the_cores_own_address_or_identity() {
        let base = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>()
        };
        let core = base(&[
            ("H0X_TERMINAL_ID", "t1"),
            ("H0X_CORE_EXE", "/old/h0x-core"),
            ("H0X_SCOPE", "1-abc"),
            ("H0X_RUNTIME", "1"),
            ("TERM_PROGRAM", "h0x"),
            ("TERM_PROGRAM_VERSION", "0.9.3"),
            ("PATH", "/usr/bin"),
        ]);
        let env = super::child_env(core.clone(), base(&[("TERM_PROGRAM", "WezTerm"), ("TERM_PROGRAM_VERSION", "1")]));
        for stale in ["H0X_TERMINAL_ID", "H0X_CORE_EXE", "H0X_SCOPE", "H0X_RUNTIME"] {
            assert!(!env.contains_key(stale), "{stale} leaked from the core");
        }
        assert_eq!(env["TERM_PROGRAM"], "WezTerm", "another terminal is left alone");
        assert_eq!(env["TERM_PROGRAM_VERSION"], "1");
        assert_eq!(env["PATH"], "/usr/bin");
        assert_eq!(env["TERM"], "xterm-256color");
        assert_eq!(env["COLORTERM"], "truecolor");

        let env = super::child_env(core, base(&[("TERM_PROGRAM", "h0x"), ("TERM_PROGRAM_VERSION", "0.9.3")]));
        assert_eq!(env["TERM_PROGRAM"], "ghostty", "the sentinel is rewritten");
        assert!(!env.contains_key("TERM_PROGRAM_VERSION"), "the version belonged to h0x");
        let env = super::child_env(base(&[]), base(&[]));
        assert_eq!(env["TERM_PROGRAM"], "ghostty", "no terminal at all");
    }

    #[test]
    fn the_core_sets_terminal_identity_and_only_an_explicit_client_value_overrides_it() {
        let map = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>()
        };
        // Whoever started the core never decides a child's identity.
        let core = map(&[
            ("TERM", "dumb"),
            ("COLORTERM", ""),
            ("TERM_PROGRAM", "iTerm.app"),
            ("TERM_PROGRAM_VERSION", "3.5"),
            ("PATH", "/usr/bin"),
        ]);
        let env = super::child_env(core.clone(), map(&[]));
        assert_eq!(env["TERM"], "xterm-256color");
        assert_eq!(env["COLORTERM"], "truecolor");
        assert_eq!(env["TERM_PROGRAM"], "ghostty");
        assert!(!env.contains_key("TERM_PROGRAM_VERSION"), "the core's launcher version is not ours");
        assert_eq!(env["PATH"], "/usr/bin");
        // One explicit value overrides only itself.
        let env = super::child_env(core.clone(), map(&[("TERM", "screen-256color")]));
        assert_eq!(env["TERM"], "screen-256color");
        assert_eq!(env["COLORTERM"], "truecolor");
        assert_eq!(env["TERM_PROGRAM"], "ghostty");
        assert!(!env.contains_key("TERM_PROGRAM_VERSION"));
        // An explicit empty value is still explicit.
        let env = super::child_env(core.clone(), map(&[("COLORTERM", "")]));
        assert_eq!(env["COLORTERM"], "");
        assert_eq!(env["TERM"], "xterm-256color");
        // The h0x sentinel is rewritten even when it is all the client sent.
        let env = super::child_env(core, map(&[("TERM_PROGRAM", "h0x")]));
        assert_eq!(env["TERM_PROGRAM"], "ghostty");
        assert!(!env.contains_key("TERM_PROGRAM_VERSION"));
    }

    #[test]
    fn a_terminal_never_inherits_the_launch_folder_handover() {
        let map = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>()
        };
        let var = crate::exec::LAUNCH_DIR_VAR;
        for value in ["/launch/start here", "", r"C:\Users\ü 文\start"] {
            let env = super::child_env(map(&[(var, value), ("PATH", "/usr/bin")]), map(&[]));
            assert!(!env.contains_key(var), "{value:?} leaked from the core");
            assert_eq!(env["PATH"], "/usr/bin");
        }
    }

    #[test]
    fn pavii_memory_comes_from_the_request_only() {
        let map = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>()
        };
        let (switch, dir) = ("H0X_PAVII_MEMORY", "H0X_PAVII_MEMORY_DIR");
        let core = map(&[(switch, "1"), (dir, "/old/memory"), ("PAVII_MEMORY_DB", "/db"), ("PAVII_MEMORY_DIR", "")]);
        let env = super::child_env(core.clone(), map(&[]));
        assert!(!env.contains_key(switch) && !env.contains_key(dir), "leaked from the core");
        assert_eq!((env["PAVII_MEMORY_DB"].as_str(), env["PAVII_MEMORY_DIR"].as_str()), ("/db", ""));
        // Each one by itself, an empty value too: what the request lacks is not filled in.
        for (name, other, value) in [(switch, dir, "1"), (switch, dir, ""), (dir, switch, r"C:\Users\ü 文\memory")] {
            let env = super::child_env(core.clone(), map(&[(name, value)]));
            assert_eq!(env[name], value);
            assert!(!env.contains_key(other), "{other} leaked from the core");
        }
        let env = super::child_env(core, map(&[(switch, "1"), (dir, "/new")]));
        assert_eq!((env[switch].as_str(), env[dir].as_str()), ("1", "/new"));
    }

    #[test]
    fn a_client_identity_key_overrides_in_the_platforms_own_case_rules() {
        let map = |pairs: &[(&str, &str)]| {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>()
        };
        let env = super::child_env(map(&[]), map(&[("term", "vt100")]));
        assert_eq!(env["term"], "vt100");
        // Windows keys ignore case: one TERM, the client's. Unix keys are distinct.
        assert_eq!(env.get("TERM").map(String::as_str), if cfg!(windows) { None } else { Some("xterm-256color") });
    }
    #[test]
    fn a_first_task_gets_its_flag_only_as_the_one_word_after_a_plain_agent_name() {
        let root = std::env::temp_dir().join(format!("h0x-core-first-task-{}", crate::platform::random_hex()));
        let folder = root.join("my app");
        std::fs::create_dir_all(&folder).unwrap();
        let cwd = root.to_str().unwrap();
        let after = |argv: &[&str]| {
            let mut argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            super::first_task(&mut argv, cwd);
            argv
        };
        let long = "fix it ".repeat(20_000);
        for task in [
            "fix the typo",
            "first\nsecond\r\nthird",
            "say \"hi\" & 'bye' %PATH% \\",
            "a\tb",
            "fix é 文",
            long.as_str(),
        ] {
            assert_eq!(after(&["opencode", task]), ["opencode", "--prompt", task]);
            assert_eq!(after(&["gemini", task]), ["gemini", "-i", task]);
            assert_eq!(after(&["agy", task]), ["agy", "-i", task]);
        }
        for argv in [
            &["claude", "fix the typo"][..],
            &["codex", "fix the typo"],
            &["sh", "fix the typo"],
            &["opencode"],
            &["opencode", ""],
            &["opencode", "serve"],
            &["opencode", "--prompt=fix the typo"],
            &["gemini", "-p fix the typo"],
            &["opencode", "--prompt", "fix the typo"],
            &["opencode", "fix the typo", "--model", "x"],
            &["opencode", "my app"],
            &["opencode", folder.to_str().unwrap()],
            // Only the bare name: these take what they are given.
            &["/usr/bin/opencode", "fix the typo"],
            &["opencode.cmd", "fix the typo"],
            &["gemini.exe", "fix the typo"],
            &["C:\\Tools\\opencode.exe", "fix the typo"],
            &[],
        ] {
            assert_eq!(after(argv), argv, "stays as given");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_session_three_levels_down_starts_none_and_a_circle_of_parents_ends() {
        let mut reg = crate::terminals::Registry::default();
        let mut start = |parent: Option<&str>| {
            let new = crate::terminals::NewTerminal {
                argv: vec!["sh".into()],
                parent: parent.map(Into::into),
                ..Default::default()
            };
            crate::terminals::address(reg.create(new, 1).unwrap())
        };
        let top = start(None);
        let one = start(Some(&top));
        let two = start(Some(&one));
        let three = start(Some(&two));
        let four = start(Some(&three)); // from before there was a limit
        let from_afar = start(Some("desktop/t9"));
        let below = start(Some(&from_afar));
        let deepest = start(Some(&below));
        let own = start(None);
        let (a, b) = (start(None), start(None));
        let id = |t: &str| crate::terminals::parse_id(t).unwrap();
        reg.terminals.get_mut(&id(&own)).unwrap().parent = Some(own.clone());
        reg.terminals.get_mut(&id(&a)).unwrap().parent = Some(b.clone());
        reg.terminals.get_mut(&id(&b)).unwrap().parent = Some(a.clone());
        reg.finish(id(&two), Some(0), None, "exited", 2); // ended, still in the chain

        // A person's shell (`ppid:…`), nobody, and names that are no terminal here have no level.
        for caller in [None, Some(""), Some("ppid:42"), Some("t999"), Some("desktop/t1"), Some("no such")] {
            assert!(super::check_levels(&reg, caller).is_ok(), "{caller:?}");
        }
        for caller in [&top, &one, &two, &from_afar, &below] {
            assert!(super::check_levels(&reg, Some(caller)).is_ok(), "{caller}");
        }
        for caller in [&three, &four, &deepest, &own, &a, &b] {
            let refused = super::check_levels(&reg, Some(caller)).unwrap_err().message;
            assert!(refused.contains("not started") && refused.contains("3 levels below"), "{caller}: {refused}");
        }
    }

    /// OpenCode reads the value as JSON and the file by the absolute path in it.
    #[test]
    fn opencode_gets_the_right_text_by_an_absolute_path_and_a_persons_own_value_stays() {
        use crate::session_hook::{CHILD_SESSIONS_HINT, SESSIONS_HINT};
        const KEY: &str = super::OPENCODE_CONFIG;
        let odd = if cfg!(windows) { "it's a é 文 {x} %y%" } else { "a \"q\" 'r' b\\c é 文 $x *" };
        let root = std::env::temp_dir().join(format!("h0x-core-opencode-{}", crate::platform::random_hex()));
        let state = root.join(odd);
        std::fs::create_dir_all(&state).unwrap();
        let after = |state: &std::path::Path, pairs: &[(&str, &str)], child: bool| {
            let mut env = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            super::opencode_hint(&mut env, state, child);
            env
        };
        let named = |value: &str| -> std::path::PathBuf {
            let config: serde_json::Value = serde_json::from_str(value).unwrap_or_else(|e| panic!("{e}: {value}"));
            assert_eq!((config.as_object().unwrap().len(), config["instructions"].as_array().unwrap().len()), (1, 1));
            config["instructions"][0].as_str().unwrap().into()
        };
        let mut ours = Vec::new();
        for (child, text) in [(false, SESSIONS_HINT), (true, CHILD_SESSIONS_HINT)] {
            let value = after(&state, &[("A", "1")], child)[KEY].clone();
            let file = named(&value);
            assert!(file.is_absolute() && file.parent() == Some(state.as_path()), "{file:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            for old in ["", "an older text"] {
                std::fs::write(&file, old).unwrap();
                assert_eq!(after(&state, &[], child)[KEY], value);
                assert_eq!(std::fs::read_to_string(&file).unwrap(), text, "written again over {old:?}");
            }
            ours.push(value);
        }
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 3, "one file each and the plugin's folder");

        // Ours, from a core started inside one of its terminals: this terminal's own kind counts.
        for from in ours.iter().map(String::as_str) {
            for (child, want) in [(false, &ours[0]), (true, &ours[1])] {
                assert_eq!(&after(&state, &[(KEY, from)], child)[KEY], want);
            }
            assert!(!after(&state, &[(KEY, from), ("H0X_SESSIONS_HINT", "0")], true).contains_key(KEY));
        }
        // The person's own, whatever it holds.
        for own in ["", " ", "{}", "not json", "{ \"instructions\": [\"C:\\\\mine.md\"] }\n", "{\"theme\":\"é\"}"] {
            for switch in ["0", "1"] {
                assert_eq!(after(&state, &[(KEY, own), ("H0X_SESSIONS_HINT", switch)], true)[KEY], own);
            }
        }
        for on in ["", "1", "00", "false"] {
            assert_eq!(after(&state, &[("H0X_SESSIONS_HINT", on)], false)[KEY], ours[0], "{on:?}");
        }
        assert!(!after(&state, &[("H0X_SESSIONS_HINT", "0")], false).contains_key(KEY));

        // No text to point at: no value, and the rest of the environment stays.
        let missing = root.join("missing");
        let file = root.join("a file");
        std::fs::write(&file, "x").unwrap();
        let taken = root.join("taken");
        std::fs::create_dir_all(taken.join("sessions-hint.md").join("in it")).unwrap();
        std::fs::write(taken.join("opencode-sessions"), "x").unwrap();
        for state in [&missing, &file, &taken] {
            let env = after(state, &[("A", "1")], false);
            assert_eq!((env.len(), env["A"].as_str()), (1, "1"), "{state:?}: {env:?}");
        }
        assert_eq!(std::fs::read_dir(&taken).unwrap().count(), 2, "no half-written file stays");
        // A folder that takes no writes, but holds the text already.
        #[cfg(unix)]
        {
            let mode = |m| std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
            mode(0o500);
            let kept = after(&state, &[], false);
            mode(0o700);
            assert_eq!(kept[KEY], ours[0]);
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    const CLI: &str = super::OPENCODE_CLI_CONFIG;

    /// The environment `pairs` after `opencode_hint`.
    fn opencode_env(state: &std::path::Path, pairs: &[(&str, &str)], child: bool) -> BTreeMap<String, String> {
        let mut env = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        super::opencode_hint(&mut env, state, child);
        env
    }

    /// A folder with odd letters: in it a state folder, and a home whose `cli.json` is returned.
    fn opencode_folders() -> [std::path::PathBuf; 4] {
        let odd = if cfg!(windows) { "it's a é 文 {x} %y%" } else { "a \"q\" 'r' b\\c é 文 $x *" };
        let root = std::env::temp_dir().join(format!("h0x-core-opencode-{}", crate::platform::random_hex()));
        let (state, home) = (root.join(odd).join("state"), root.join(odd).join("home"));
        let folder = home.join(".config").join("opencode");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        [root, state, home, folder.join("cli.json")]
    }

    /// The person's entries of a value, once the last one is checked to be ours for `child`.
    fn opencode_theirs(env: &BTreeMap<String, String>, state: &std::path::Path, child: bool) -> Vec<Value> {
        use crate::session_hook::{CHILD_SESSIONS_HINT, SESSIONS_HINT};
        let value = env.get(CLI).unwrap_or_else(|| panic!("not set: {env:?}"));
        let config: Value = serde_json::from_str(value).unwrap();
        assert_eq!(config.as_object().unwrap().len(), 1, "{value}");
        let mut plugins = config["plugins"].as_array().unwrap().clone();
        let ours = plugins.pop().unwrap();
        let folder = std::path::Path::new(ours["package"].as_str().unwrap());
        assert!(folder.is_absolute() && folder == state.join("opencode-sessions"), "{folder:?}");
        let text = ours["options"]["text"].as_str().unwrap();
        let before = text.strip_suffix(if child { CHILD_SESSIONS_HINT } else { SESSIONS_HINT });
        assert!(before.is_some_and(|before| before.contains("H0X_TERMINAL_ID")), "{child}: {text}");
        assert!(!plugins.iter().any(|entry| entry.to_string().contains("opencode-sessions")), "doubled: {value}");
        plugins
    }

    #[test]
    fn opencode_2_gets_the_right_text_by_a_plugin_after_the_persons_own() {
        let [root, state, home, cli] = opencode_folders();
        let home = home.to_str().unwrap();
        let folder = cli.parent().unwrap();

        // The plugin's files are whole, also over older ones.
        for child in [false, true] {
            assert_eq!(opencode_theirs(&opencode_env(&state, &[], child), &state, child), [Value::Null; 0]);
            let read = |name| std::fs::read_to_string(state.join("opencode-sessions").join(name)).unwrap();
            let package: Value = serde_json::from_str(&read("package.json")).unwrap();
            assert_eq!((&package["type"], &package["exports"]["./tui"]), (&json!("module"), &json!("./tui.js")));
            assert_eq!(read("tui.js"), include_str!("opencode_tui.js"));
            for name in ["package.json", "tui.js"] {
                std::fs::write(state.join("opencode-sessions").join(name), "older").unwrap();
            }
        }

        // Theirs keep their order and everything but a path that starts with `./` or `../`.
        let kept = [
            json!("a-package"),
            json!("@scope/a@1.2.3"),
            json!("-a-package"),
            json!("*"),
            json!("file:///a/./b"),
            json!("/abs/../plugin"),
            json!("C:\\abs\\plugin"),
            json!(".hidden"),
            json!(""),
            json!({"package": "a-package", "options": {"path": "./stays", "n": [1, null]}}),
            json!({"options": {"text": "no package"}}),
        ];
        let moved = [json!("./one é.js"), json!({"package": "../two", "options": {"at": "../stays"}}), json!("./")];
        // A backslash starts a relative path on Windows only.
        let backslash = cfg!(windows).then(|| json!(r".\three"));
        let list: Vec<&Value> = moved.iter().chain(&kept).chain(&backslash).chain(&moved[..1]).collect();
        std::fs::write(&cli, json!({"theme": "x", "plugins": list}).to_string()).unwrap();
        let theirs = opencode_theirs(&opencode_env(&state, &[("HOME", home)], true), &state, true);
        assert_eq!(theirs.len(), list.len());
        assert_eq!(theirs[3..3 + kept.len()], kept);
        assert_eq!(theirs[1]["options"], moved[1]["options"]);
        #[cfg(windows)]
        assert_eq!(std::path::Path::new(theirs[3 + kept.len()].as_str().unwrap()), folder.join("three"));
        for (got, want) in
            [(&theirs[0], "./one é.js"), (&theirs[1]["package"], "../two"), (theirs.last().unwrap(), "./one é.js")]
        {
            let got = std::path::Path::new(got.as_str().unwrap());
            assert!(got.is_absolute() && got == folder.join(want), "{got:?}");
        }

        // Where `cli.json` is looked for: only by the terminal's own environment.
        let mine = |pairs: &[(&str, &str)]| opencode_theirs(&opencode_env(&state, pairs, false), &state, false);
        let list = |name: &str| std::fs::write(&cli, json!({"plugins": [name]}).to_string()).unwrap();
        list("by home");
        let xdg = root.join("xdg");
        std::fs::create_dir_all(xdg.join("opencode")).unwrap();
        std::fs::write(xdg.join("opencode").join("cli.json"), r#"{"plugins":["by xdg"]}"#).unwrap();
        let xdg = xdg.to_str().unwrap();
        let nowhere = root.join("nowhere");
        let nowhere = nowhere.to_str().unwrap();
        assert_eq!(mine(&[("HOME", home)]), ["by home"]);
        assert_eq!(mine(&[("HOME", home), ("XDG_CONFIG_HOME", "")]), ["by home"]);
        assert_eq!(mine(&[("HOME", home), ("XDG_CONFIG_HOME", xdg)]), ["by xdg"]);
        assert_eq!(mine(&[("HOME", home), ("XDG_CONFIG_HOME", nowhere)]), [Value::Null; 0], "XDG's has no file");
        let other_case = if cfg!(windows) { "by xdg" } else { "by home" };
        assert_eq!(mine(&[("HOME", home), ("Xdg_Config_Home", xdg)]), [other_case]);
        #[cfg(windows)]
        assert_eq!(mine(&[("HOME", nowhere), ("UserProfile", home)]), ["by home"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn opencode_2_gets_nothing_when_the_persons_plugins_cannot_be_told() {
        let [root, state, home, cli] = opencode_folders();
        let home = home.to_str().unwrap();
        let after = |child| opencode_env(&state, &[("HOME", home)], child);
        let sized = |len: usize| r#"{"plugins":["theirs"]}"#.to_string() + &" ".repeat(len - 22);
        let none: [Value; 0] = [];

        for text in ["{}", r#"{"theme":"x"}"#, r#"{"plugins":null}"#, r#"{"plugins":[]}"#] {
            std::fs::write(&cli, text).unwrap();
            assert_eq!(opencode_theirs(&after(false), &state, false), none, "{text}");
        }
        std::fs::write(&cli, sized(64 * 1024)).unwrap();
        assert_eq!(opencode_theirs(&after(false), &state, false), ["theirs"], "exactly 64 KiB");

        let mut set = Vec::new();
        let mut refused = |what: &str| {
            let env = after(true);
            assert!(env.contains_key(super::OPENCODE_CONFIG), "the older variable does not depend on it: {what}");
            if env.contains_key(CLI) {
                set.push(what.to_string());
            }
        };
        let too_long = sized(64 * 1024 + 1);
        for text in [
            "",
            " \n",
            "{",
            "// mine\n{\"plugins\":[\"theirs\"]}",
            "{\"plugins\":[\"theirs\"], /* mine */}",
            "{\"plugins\":[\"theirs\",]}",
            "null",
            "[]",
            "[\"theirs\"]",
            "\"theirs\"",
            "1",
            r#"{"plugins":"theirs"}"#,
            r#"{"plugins":{"theirs":true}}"#,
            r#"{"plugins":false}"#,
            r#"{"plugins":0}"#,
            &too_long,
        ] {
            std::fs::write(&cli, text).unwrap();
            refused(text.trim_end());
        }
        std::fs::write(&cli, b"{\"plugins\":[\"\xff\"]}").unwrap();
        refused("not UTF-8");
        std::fs::remove_file(&cli).unwrap();
        std::fs::create_dir(&cli).unwrap();
        refused("a folder");
        assert!(set.is_empty(), "set in spite of cli.json being {set:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn opencode_2_keeps_a_persons_own_value_and_never_doubles_ours() {
        use super::OPENCODE_CONFIG;
        let [root, state, home, cli] = opencode_folders();
        let home = home.to_str().unwrap();
        std::fs::write(&cli, r#"{"plugins":["theirs"]}"#).unwrap();

        // Ours, of this core or another, of either kind, with whatever entries it carried.
        let package = if cfg!(windows) { "D:/other/opencode-sessions" } else { "/other/opencode-sessions" };
        let other = json!({"package": package, "options": {"text": "older"}});
        let inherited = [
            opencode_env(&state, &[("HOME", home)], false)[CLI].clone(),
            opencode_env(&state, &[("HOME", home)], true)[CLI].clone(),
            json!({"plugins": [other]}).to_string(),
            json!({"plugins": ["gone since", {"package": "x"}, other]}).to_string(),
        ];
        for from in &inherited {
            for child in [false, true] {
                let env = opencode_env(&state, &[("HOME", home), (CLI, from)], child);
                assert_eq!(opencode_theirs(&env, &state, child), ["theirs"], "{from}");
            }
            let off = [("HOME", home), (CLI, from.as_str()), ("H0X_SESSIONS_HINT", "0")];
            assert_eq!(opencode_env(&state, &off, true).len(), 2, "ours goes, and neither is set");
            // Not left behind either when it cannot be made anew.
            let env = opencode_env(&root.join("missing"), &[("HOME", home), (CLI, from)], false);
            assert_eq!(env.len(), 1, "{env:?}");
        }

        // The person's own, whatever it holds; the older variable is set all the same.
        let owns = [
            "".to_string(),
            " ".into(),
            "{}".into(),
            "not json".into(),
            "{ \"plugins\": [] }\n".into(),
            r#"{"plugins":["é"]}"#.into(),
            json!({"plugins": [package]}).to_string(),
            json!({"plugins": [other, "mine"]}).to_string(),
            json!({"plugins": [other], "theme": "mine"}).to_string(),
        ];
        for own in &owns {
            for (switch, older) in [("0", false), ("1", true)] {
                let env = opencode_env(&state, &[(CLI, own), ("H0X_SESSIONS_HINT", switch)], false);
                assert_eq!((&env[CLI], env.contains_key(OPENCODE_CONFIG)), (own, older), "{switch}");
            }
        }
        // And the other way round.
        let env = opencode_env(&state, &[("HOME", home), (OPENCODE_CONFIG, "mine")], false);
        assert_eq!(env[OPENCODE_CONFIG], "mine");
        assert_eq!(opencode_theirs(&env, &state, false), ["theirs"]);

        // Windows takes a name in any case, so a second spelling must not appear beside the first.
        let lower = CLI.to_lowercase();
        let env = opencode_env(&state, &[(&lower, "mine")], false);
        assert_eq!((env[&lower].as_str(), env.contains_key(CLI)), ("mine", !cfg!(windows)));
        let env = opencode_env(&state, &[(&lower, &inherited[0])], false);
        assert_eq!((env.contains_key(&lower), env.contains_key(CLI)), (!cfg!(windows), true));
        let env = opencode_env(&state, &[("h0x_sessions_hint", "0")], false);
        assert_eq!(env.contains_key(CLI), !cfg!(windows));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn opencode_2_gets_no_value_that_is_too_long_or_whose_plugin_is_not_written() {
        let [root, state, home, cli] = opencode_folders();
        let home = home.to_str().unwrap();
        let after = |len: usize| {
            std::fs::write(&cli, json!({"plugins": ["x".repeat(len)]}).to_string()).unwrap();
            opencode_env(&state, &[("HOME", home)], false)
        };
        let room = 32 * 1024 - after(0)[CLI].len();
        assert_eq!(after(room - 1)[CLI].len(), 32 * 1024 - 1);
        for len in [room, room + 1] {
            let env = after(len);
            assert_eq!((env.contains_key(CLI), env.contains_key(super::OPENCODE_CONFIG)), (false, true), "{len}");
        }

        // A file of the plugin cannot be written: a folder is in its place.
        for (name, files) in [("package.json", 1), ("tui.js", 2)] {
            let state = root.join(name);
            let folder = state.join("opencode-sessions");
            std::fs::create_dir_all(folder.join(name).join("in it")).unwrap();
            let env = opencode_env(&state, &[], false);
            assert_eq!((env.contains_key(CLI), env.contains_key(super::OPENCODE_CONFIG)), (false, true), "{name}");
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), files, "{name}: no half-written file stays");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_task_asks_once_for_a_report_and_only_as_the_one_word_after_a_plain_agent_name() {
        let root = std::env::temp_dir().join(format!("h0x-core-ask-report-{}", crate::platform::random_hex()));
        let folder = root.join("my app");
        std::fs::create_dir_all(&folder).unwrap();
        let cwd = root.to_str().unwrap();
        let after = |argv: &[&str], parent: &str| {
            let mut argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            super::ask_report(&mut argv, cwd, parent);
            argv
        };
        let added = " When done or stuck, send one report with h0x-core send t12 'MESSAGE'. Its first line is DONE: or \
                     BLOCKED: plus one sentence. Then short lines: files, commit or branch, checks run and results, \
                     what is open or needed to go on. Put long text in a file and send its path.";
        for task in
            ["fix the typo", "fix the typo\n", "first\r\nsecond\r\n", "a\tb", "fix é 文", "say \"hi\" & %PATH% \\"]
        {
            for (agent, flag) in [
                ("claude", None),
                ("codex", None),
                ("opencode", Some("--prompt")),
                ("gemini", Some("-i")),
                ("agy", Some("-i")),
            ] {
                let mut argv = after(&[agent, task], "t12");
                assert_eq!(argv, [agent.to_string(), format!("{task}{added}")]);
                let again: Vec<&str> = argv.iter().map(String::as_str).collect();
                assert_eq!(after(&again, "t12"), argv, "once");
                super::first_task(&mut argv, cwd);
                assert_eq!(argv.len(), 2 + flag.iter().len(), "{argv:?}");
                assert_eq!(argv[1], flag.map_or(format!("{task}{added}"), str::to_string));
                assert_eq!(argv.last().unwrap(), &format!("{task}{added}"));
            }
        }
        // It goes through a `.cmd` file's command line on Windows.
        let whole = &after(&["claude", "fix it"], "t12")[1];
        assert!(!whole.contains(['"', '<', '>', '&', '|', '^', '%', '!', '\r', '\n']), "{whole}");
        for argv in [
            &["claude", "fix it, then h0x-core send t3 'done'"][..],
            &["claude"],
            &["claude", ""],
            &["claude", " \n\t"],
            &["claude", "typo"],
            &["claude", "--resume"],
            &["claude", "-p fix the typo"],
            &["claude", "my app"],
            &["claude", folder.to_str().unwrap()],
            &["claude", "--resume", "fix the typo"],
            &["codex", "fix the typo", "--model"],
            &["opencode", "--prompt", "fix the typo"],
            &["sh", "fix the typo"],
            &["Claude", "fix the typo"],
            &["/usr/bin/claude", "fix the typo"],
            &["claude.cmd", "fix the typo"],
            &["C:\\Tools\\codex.exe", "fix the typo"],
            &[],
        ] {
            assert_eq!(after(argv, "t12"), argv, "stays as given");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_usage_token_goes_after_the_callers_headers_and_only_to_our_own_endpoint() {
        const HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
        const ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
        let token = crate::telemetry::token();
        let ours = format!("x-h0x-token={token}");
        let env = |endpoint: Option<&str>, headers: Option<&str>, port: Option<u16>| {
            let given = [(ENDPOINT, endpoint), (HEADERS, headers)];
            let mut env: BTreeMap<String, String> =
                given.iter().filter_map(|(k, v)| Some((k.to_string(), v.as_ref()?.to_string()))).collect();
            super::claude_telemetry_env(&mut env, port, "t1");
            env
        };
        for endpoint in [None, Some("http://127.0.0.1:4318")] {
            assert_eq!(env(endpoint, None, Some(4318))[HEADERS], ours);
            assert_eq!(env(endpoint, Some(""), Some(4318))[HEADERS], ours);
            for theirs in ["a=b", "a=b,c=d%20e", " a = b "] {
                assert_eq!(env(endpoint, Some(theirs), Some(4318))[HEADERS], format!("{theirs},{ours}"));
            }
        }
        for endpoint in [
            "",
            "http://collector:4318",
            "https://127.0.0.1:4318",
            "http://127.0.0.1:43181",
            "http://127.0.0.1:4318.example.com",
            "http://127.0.0.1:4318@example.com",
            "http://example.com/http://127.0.0.1:4318",
        ] {
            for theirs in [None, Some(""), Some("a=b")] {
                let env = env(Some(endpoint), theirs, Some(4318));
                assert_eq!(env[ENDPOINT], endpoint);
                assert_eq!(env.get(HEADERS).map(String::as_str), theirs, "{endpoint}");
                assert!(!env.values().any(|v| v.contains(token)), "{endpoint}: {env:?}");
            }
        }
        let off = env(None, Some("a=b"), None);
        assert_eq!(off, BTreeMap::from([(HEADERS.to_string(), "a=b".to_string())]));
    }

    /// OpenTelemetry sends a signal to its own endpoint, with the common headers, when one is set.
    #[test]
    fn the_usage_token_stays_away_from_an_endpoint_set_for_one_signal() {
        let token = crate::telemetry::token();
        let mut wrong = Vec::new();
        for signal in ["LOGS", "METRICS", "TRACES"] {
            let (endpoint, own) =
                (format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT"), format!("OTEL_EXPORTER_OTLP_{signal}_HEADERS"));
            let mut env = BTreeMap::from([
                (endpoint.clone(), "https://collector.example.com/v1".to_string()),
                (format!("OTEL_{signal}_EXPORTER"), "otlp".to_string()),
            ]);
            super::claude_telemetry_env(&mut env, Some(4318), "t1");
            assert_eq!(env[&endpoint], "https://collector.example.com/v1");
            for name in ["OTEL_EXPORTER_OTLP_HEADERS", own.as_str()] {
                if env.get(name).is_some_and(|headers| headers.contains(token)) {
                    wrong.push(format!("{endpoint} gets the token of {name}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
