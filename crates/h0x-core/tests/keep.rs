#![cfg(unix)]
mod common;
use common::*;

#[test]
fn kept_terminals_close_only_on_exit_or_kill() {
    let s = Session::new();
    let t = run(&s, &["--keep", "sh", "-c", "exit 3"]);
    wait_until("exit", || get(&s, &t)["state"] == "finished");
    assert_eq!(get(&s, &t)["reason"], "exited");
    let t = run(&s, &["sleep", "100"]);
    assert_eq!(s.json(&["keep", &t])["keep"], true);
    assert_eq!(s.json(&["keep", &t, "--off"])["keep"], false);
    s.json(&["keep", &t]);
    assert_eq!(s.json(&["kill", &t])["reason"], "killed");
    let shell = run(&s, &["--keep"]);
    assert_eq!(get(&s, &shell)["keep"], true);
    assert!(get(&s, &shell)["pid"].is_number());
    s.json(&["kill", &shell]);
}

#[test]
fn lost_kept_terminal_restarts_in_place_in_its_last_folder() {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_FOREGROUND_MS".into(), "30".into()));
    s.env.push(("TERM".into(), "vt100".into()));
    s.env.push(("TERM_PROGRAM".into(), "keep-test".into()));
    s.env.push(("COLORTERM".into(), "".into()));
    s.env.push(("TERM_PROGRAM_VERSION".into(), "1".into()));
    s.env.push(("H0X_CORE_KEEP_TEST".into(), "preserved".into()));
    let dir = s.root.join("last");
    std::fs::create_dir(&dir).unwrap();
    let canonical_dir = std::fs::canonicalize(&dir).unwrap();
    let t = run(&s, &["--keep", "--name", "kept", "sh", "-c", &format!("cd {}; exec sleep 100", dir.display())]);
    wait_until("folder observed", || get(&s, &t)["foreground"]["cwd"] == canonical_dir.display().to_string());
    let mut events = s.connect();
    assert!(events.call(1, "events.subscribe", serde_json::json!({"terminal": t}))["result"].is_object());
    let mut viewer = framed::Viewer::attach(&s, &t, 91, 29, serde_json::json!({}));
    let old = get(&s, &t)["pid"].as_i64().unwrap();
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    unsafe {
        libc::kill(holder as i32, libc::SIGKILL);
    }
    wait_until("replacement shell", || {
        let r = get(&s, &t);
        r["state"] == "live" && r["pid"].as_i64().is_some_and(|p| p != old)
    });
    viewer.until("loss closes the stream", |v| v.closed.is_some());
    assert_eq!(viewer.closed.as_ref().unwrap()["reason"], "holder_lost");
    let event = next_event(&mut events, |e| e["params"]["type"] == "restarted");
    assert_eq!(event["params"]["data"]["address"], t);
    let r = get(&s, &t);
    assert_eq!(r["cwd"], canonical_dir.display().to_string());
    assert_eq!(r["name"], "kept");
    assert_eq!(r["identity"], "ghostty");
    assert_eq!((r["cols"].as_u64(), r["rows"].as_u64()), (Some(91), Some(29)));
    let mut viewer = framed::Viewer::attach(&s, &t, 91, 29, serde_json::json!({}));
    s.json(&[
        "send",
        &t,
        "printf 'kept-env:%s:%s:%s:%s:%s\\n' \"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"${TERM_PROGRAM_VERSION-}\" \"$H0X_CORE_KEEP_TEST\"",
    ]);
    viewer.shows("kept-env:xterm-256color:truecolor:ghostty::preserved");
    assert_eq!(s.json(&["ls"])["terminals"].as_array().unwrap().len(), 1);
    assert!(!pid_alive(old));
}

#[test]
fn kept_terminal_survives_core_crash_and_recovers_if_its_holder_is_also_lost() {
    let s = Session::new();
    let t = run(&s, &["--keep", "sleep", "100"]);
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, r#"shell = ["/bin/sh", "-c", "echo configured-restore; exec /bin/sh"]"#).unwrap();
    let old = get(&s, &t)["pid"].as_i64().unwrap();
    let status = s.json(&["server", "status"]);
    unsafe {
        libc::kill(status["pid"].as_i64().unwrap() as i32, libc::SIGKILL);
    }
    wait_until("core gone", || !s.connect_ok());
    assert_eq!(get(&s, &t)["pid"], old, "surviving holder is adopted, not replaced");
    let status = s.json(&["server", "status"]);
    unsafe {
        libc::kill(status["pid"].as_i64().unwrap() as i32, libc::SIGKILL);
        libc::kill(status["holder"]["pid"].as_i64().unwrap() as i32, libc::SIGKILL);
    }
    wait_until("core gone again", || !s.connect_ok());
    wait_until("replacement on start", || get(&s, &t)["pid"].as_i64().is_some_and(|p| p != old));
    assert_eq!(get(&s, &t)["state"], "live");
    wait_until("configured restored shell", || text(&s, &t).contains("configured-restore"));
    assert!(!pid_alive(old));
}

#[test]
fn failed_shell_restart_stays_live_and_retries() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Session::new();
    let shell = s.root.join("shell");
    s.env.push(("SHELL".into(), shell.display().to_string()));
    let t = run(&s, &["--keep", "--rm", "sleep", "100"]);
    s.json(&["server", "stop"]);
    let r = get(&s, &t);
    assert_eq!(r["state"], "live");
    assert!(r["finished_ms"].is_null());
    std::fs::write(&shell, "#!/bin/sh\nexec /bin/sh\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Failed attempts back off for 1.5, 3, then 6 seconds: already longer than wait_until allows.
    wait_until_for("retry succeeds", std::time::Duration::from_secs(30), || get(&s, &t)["pid"].is_number());
    assert_eq!(s.json(&["ls"])["terminals"].as_array().unwrap().len(), 1);
    let r = get(&s, &t);
    assert!(r["reason"].is_null());
    s.err(&["kill", &t]); // --rm removes it before kill can return its record.
    assert_eq!(s.err(&["get", &t]).1["error"]["kind"], "not_found");
}

#[test]
fn recovery_saves_only_client_overrides_and_refreshes_the_core_environment() {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_KEEP_BASE".into(), "old-secret".into()));
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    let started = conn.call(
        1,
        "terminal.run",
        serde_json::json!({
            "argv": ["sleep", "100"], "keep": true,
            "env": {"H0X_CORE_KEEP_OVERRIDE": "saved", "TERM": "vt100"}
        }),
    );
    let t = started["result"]["address"].as_str().unwrap();
    let state = std::fs::read_to_string(s.root.join("state/h0x-core/test/terminals.json")).unwrap();
    assert!(!state.contains("H0X_CORE_KEEP_BASE") && !state.contains("old-secret"), "{state}");
    let state: serde_json::Value = serde_json::from_str(&state).unwrap();
    assert_eq!(
        state["terminals"]["1"]["restart_env"],
        serde_json::json!({"H0X_CORE_KEEP_OVERRIDE": "saved", "TERM": "vt100"})
    );
    s.json(&["server", "stop"]);
    s.env.retain(|(k, _)| k != "H0X_CORE_KEEP_BASE");
    s.env.push(("H0X_CORE_KEEP_BASE".into(), "fresh".into()));
    wait_until("recovery with fresh environment", || get(&s, t)["pid"].is_number());
    s.json(&["send", t, "printf 'recovery:%s:%s:%s\\n' \"$H0X_CORE_KEEP_BASE\" \"$H0X_CORE_KEEP_OVERRIDE\" \"$TERM\""]);
    wait_until("fresh base and saved overrides", || text(&s, t).contains("recovery:fresh:saved:vt100"));
}

#[test]
fn signal_death_is_lost_only_when_kept() {
    let s = Session::new();
    let t = run(&s, &["--keep", "sleep", "100"]);
    let old = get(&s, &t)["pid"].as_i64().unwrap();
    let mut events = s.connect();
    events.call(1, "events.subscribe", serde_json::json!({"terminal": t}));
    unsafe {
        libc::kill(old as i32, libc::SIGTERM);
    }
    let event = next_event(&mut events, |e| e["params"]["type"] == "lost");
    assert_eq!(event["params"]["data"]["reason"], "signaled");
    assert_pending_input(&s, &t);
    wait_until("fresh shell after signal", || get(&s, &t)["pid"].as_i64().is_some_and(|p| p != old));
    let t = run(&s, &["sleep", "100"]);
    unsafe {
        libc::kill(get(&s, &t)["pid"].as_i64().unwrap() as i32, libc::SIGTERM);
    }
    wait_until("non-kept signal stays final", || get(&s, &t)["state"] == "finished");
    assert_eq!(get(&s, &t)["reason"], "exited");
}

struct PausedHolder(i32);
impl Drop for PausedHolder {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.0, libc::SIGCONT);
        }
    }
}

fn paused_replacement() -> (Session, String, PausedHolder) {
    let mut s = Session::new();
    s.env.push(("SHELL".into(), s.root.join("missing-shell").display().to_string()));
    let t = run(&s, &["--keep", "sleep", "100"]);
    s.json(&["server", "stop"]);
    get(&s, &t); // Startup's first replacement fails; pause its holder before the retry.
    let mut holder = 0;
    wait_until("replacement holder", || {
        holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap_or(0) as i32;
        holder != 0
    });
    unsafe {
        libc::kill(holder, libc::SIGSTOP);
    }
    let holder = PausedHolder(holder);
    // The claim comes after two failed tries' backoff (1.5 s + 3 s) and a 1 s tick:
    // about 5 s here, past wait_until's 10 s on a slow runner.
    let claimed = || {
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(s.root.join("state/h0x-core/test/terminals.json")).unwrap()).unwrap();
        state["terminals"]["1"]["holder"].is_string()
    };
    let start = std::time::Instant::now();
    while !claimed() {
        assert!(start.elapsed() < std::time::Duration::from_secs(30), "timed out waiting for replacement claimed");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    (s, t, holder)
}

fn assert_pending_input(s: &Session, t: &str) {
    let mut conn = framed::Framed::open(s);
    for (method, extra) in [
        ("terminal.send", serde_json::json!({"text": "hello"})),
        ("terminal.keys", serde_json::json!({"keys": ["enter"]})),
        ("terminal.interrupt", serde_json::json!({})),
        ("terminal.attach", serde_json::json!({"cols": 80, "rows": 24})),
    ] {
        let mut p = extra;
        p["terminal"] = t.into();
        let reply = conn.call(method, p);
        assert_eq!(reply["error"]["data"]["kind"], "unavailable", "{method}: {reply}");
        assert!(reply["error"]["message"].as_str().unwrap().contains("lost, waiting for its new shell"));
    }
}

#[test]
fn pending_programs_refuse_input_and_attach_and_can_be_killed() {
    let (s, t, holder) = paused_replacement();
    assert_pending_input(&s, &t);
    // The queued replacement can actually spawn after cancellation; it must not revive the record.
    use std::os::unix::fs::PermissionsExt;
    let shell = s.root.join("missing-shell");
    std::fs::write(&shell, "#!/bin/sh\nexec /bin/sh\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    let r = s.json(&["kill", &t]);
    unsafe {
        libc::kill(holder.0, libc::SIGCONT);
    }
    assert_eq!(r["state"], "finished");
    assert_eq!(r["reason"], "killed");
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(get(&s, &t)["reason"], "killed");
}

#[test]
fn disabling_keep_during_a_failed_spawn_finishes_the_record() {
    let (s, t, holder) = paused_replacement();
    s.json(&["keep", &t, "--off"]);
    unsafe {
        libc::kill(holder.0, libc::SIGCONT);
    }
    wait_until("failed spawn closes after keep off", || get(&s, &t)["state"] == "finished");
}

#[test]
fn kill_intent_wins_over_holder_loss() {
    use std::process::Stdio;
    let s = Session::new();
    let t = run(&s, &["--keep", "sleep", "100"]);
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap() as i32;
    unsafe {
        libc::kill(holder, libc::SIGSTOP);
    }
    let kill = s.cmd().args(["--json", "kill", &t]).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    unsafe {
        libc::kill(holder, libc::SIGKILL);
    }
    let out = kill.wait_with_output().unwrap();
    assert!(out.status.success());
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["state"], "finished");
    assert_eq!(r["reason"], "killed");
}

#[test]
fn waits_end_when_a_kept_program_is_lost() {
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    let reply = conn.call(
        1,
        "terminal.run",
        serde_json::json!({
            "argv": ["sh", "-c", "sleep 0.1; kill -9 $$"], "keep": true, "wait": true, "timeout": 1.0
        }),
    );
    assert_eq!(reply["result"]["wait"]["ended"], true, "{reply}");
    assert_eq!(reply["result"]["wait"]["reason"], "exit");
    assert_eq!(reply["result"]["wait"]["signal"], 9);
    let t = reply["result"]["address"].as_str().unwrap();
    let waited = s.json(&["wait", t, "--timeout", "1"]);
    assert_eq!(waited["ended"], true, "{waited}");
    assert_eq!(waited["reason"], "exit");
}

#[test]
fn a_kept_run_timeout_retains_the_claim_until_the_holder_answers() {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_SPAWN_MS".into(), "50".into()));
    run(&s, &["sleep", "100"]);
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap() as i32;
    unsafe {
        libc::kill(holder, libc::SIGSTOP);
    }
    let paused = PausedHolder(holder);
    s.err(&["run", "--bg", "--keep", "sleep", "100"]);
    assert_eq!(get(&s, "t2")["state"], "live");
    assert!(get(&s, "t2")["pid"].is_null());
    assert_eq!(get(&s, "t2")["reason"], "spawn_pending");
    assert_pending_input(&s, "t2");
    drop(paused);
    wait_until("late spawn is still addressable", || get(&s, "t2")["pid"].is_number());
    s.json(&["kill", "t2"]);
}

#[test]
fn children_waits_also_end_on_program_loss() {
    let s = Session::new();
    let parent = run(&s, &["sleep", "100"]);
    let child = run(&s, &["--keep", "--parent", &parent, "sleep", "100"]);
    let mut events = s.connect();
    events.call(1, "events.subscribe", serde_json::json!({"terminal": child}));
    unsafe {
        libc::kill(get(&s, &child)["pid"].as_i64().unwrap() as i32, libc::SIGTERM);
    }
    next_event(&mut events, |e| e["params"]["type"] == "lost");
    let mut conn = s.connect();
    for (id, mode) in [(1, "any"), (2, "all")] {
        let reply = conn.call(
            id,
            "terminal.wait",
            serde_json::json!({
                "terminal": parent, "caller": parent, "children": mode, "timeout": 0.1
            }),
        );
        let r = &reply["result"];
        assert_eq!(r["ended"], true, "{reply}");
        assert_eq!(r["children"][0]["reason"], "exit", "{reply}");
    }
}

#[test]
fn late_initial_spawn_failure_is_handled_after_timeout_even_after_keep_off() {
    for keep in [false, true] {
        let mut s = Session::new();
        s.env.push(("H0X_CORE_SPAWN_MS".into(), "50".into()));
        run(&s, &["sleep", "100"]);
        let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap() as i32;
        unsafe {
            libc::kill(holder, libc::SIGSTOP);
        }
        let paused = PausedHolder(holder);
        s.err(&["run", "--bg", "--keep", "nonexistent-keep-program"]);
        if !keep {
            s.json(&["keep", "t2", "--off"]);
        }
        drop(paused);
        wait_until("late failed spawn reconciled", || {
            let r = get(&s, "t2");
            if keep { r["pid"].is_number() } else { r["state"] == "finished" }
        });
        assert_eq!(get(&s, "t2")["keep"], keep);
    }
}

#[test]
fn ordinary_exit_stays_finished_across_a_core_restart_in_the_same_boot() {
    let s = Session::new();
    let t = run(&s, &["--keep", "sh", "-c", "exit 1"]);
    wait_until("ordinary exit", || get(&s, &t)["state"] == "finished");
    s.json(&["server", "stop"]);
    assert_eq!(get(&s, &t)["state"], "finished");
    assert_eq!(get(&s, &t)["exit_code"], 1);
}

#[test]
fn stopped_kept_terminal_returns_at_next_start() {
    let s = Session::new();
    let t = run(&s, &["--keep", "sleep", "100"]);
    s.json(&["server", "stop"]);
    let r = get(&s, &t);
    assert_eq!(r["state"], "live");
    wait_until("shell after start", || get(&s, &t)["pid"].is_number());
}

#[test]
fn a_server_stop_and_the_next_start_count_as_one_loss() {
    let s = Session::new();
    let t = run(&s, &["--keep", "sleep", "100"]);
    s.json(&["server", "stop"]);
    let saved = || {
        let state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(s.root.join("state/h0x-core/test/terminals.json")).unwrap()).unwrap();
        state["terminals"]["1"].clone()
    };
    let stopped = saved();
    assert_eq!(stopped["reason"], "server_stop", "{stopped}");
    assert!(stopped["pid"].is_null(), "{stopped}");
    assert_eq!(stopped["restart_delay_ms"], 1500, "{stopped}");
    get(&s, &t); // Starts the next core.
    wait_until("new shell saved", || saved()["pid"].is_number());
    let restarted = saved();
    assert_eq!(restarted["restart_delay_ms"], 1500, "{restarted}");
    assert_eq!(restarted["restart_after_ms"], stopped["restart_after_ms"], "{restarted}");
}

#[test]
fn a_terminal_running_h0x_core_runs_this_core_even_without_it_on_path() {
    let mut s = Session::new();
    s.env.push(("PATH".into(), "/usr/bin:/bin".into()));
    let t = run(&s, &["--keep", "h0x-core", "--version"]);
    wait_until("version printed", || text(&s, &t).contains("h0x-core "));
    assert!(text(&s, &t).contains(&format!("h0x-core {}", env!("CARGO_PKG_VERSION"))));
    s.json(&["kill", &t]);
}

#[test]
fn keep_off_on_a_lost_terminal_reports_it_finished() {
    let s = Session::new();
    let t = run(&s, &["--keep", "sleep", "100"]);
    // A bad shell setting holds recovery, so the record stays lost without a holder.
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "shell = []").unwrap();
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    unsafe {
        libc::kill(holder as i32, libc::SIGKILL);
    }
    wait_until("lost", || get(&s, &t)["pid"].is_null());
    let r = s.json(&["keep", &t, "--off"]);
    assert_eq!(r["state"], "finished", "{r}");
    assert_eq!(r["reason"], "holder_lost");
}

const SESSION: &str = "123e4567-e89b-42d3-a456-426614174000";

/// A fake `codex` on PATH that logs its arguments and runs until `quit` appears.
fn fake_codex(s: &mut Session) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = s.root.join("fake-bin");
    std::fs::create_dir_all(&dir).unwrap();
    let log = s.root.join("codex.log");
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> {}\nwhile [ ! -e {} ]; do sleep 0.05; done\n",
        log.display(),
        s.root.join("quit").display()
    );
    std::fs::write(dir.join("codex"), script).unwrap();
    std::fs::set_permissions(dir.join("codex"), std::fs::Permissions::from_mode(0o755)).unwrap();
    s.env.push(("PATH".into(), format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default())));
    s.env.push(("SHELL".into(), "/bin/sh".into()));
    s.env.push(("H0X_CORE_FOREGROUND_MS".into(), "30".into()));
    log
}

fn runs(log: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(log).map(|l| l.lines().map(str::to_string).collect()).unwrap_or_default()
}

fn agent_recorded(s: &Session) -> bool {
    let raw = std::fs::read_to_string(s.root.join("state/h0x-core/test/terminals.json")).unwrap_or_default();
    let state: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
    state["terminals"]["1"]["agent"]["agent"] == "codex"
}

/// Runs the fake codex in a kept shell, loses the holder, and returns how its runs are logged
/// once the replacement shell has had time to take a typed line.
fn lose_holder_with_codex(label_off: bool, exits_first: bool) -> Vec<String> {
    let mut s = Session::new();
    let log = fake_codex(&mut s);
    let t = run(&s, &["--keep"]);
    if label_off {
        s.json(&["label", &t, "h0x.resume=off"]);
    }
    s.json(&["send", &t, &format!("codex resume {SESSION} --not-kept 'a prompt'")]);
    wait_until("codex runs", || runs(&log).len() == 1 && agent_recorded(&s));
    if exits_first {
        std::fs::write(s.root.join("quit"), "").unwrap();
        wait_until("shell has it back", || !agent_recorded(&s));
    }
    let old = get(&s, &t)["pid"].as_i64().unwrap();
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    unsafe {
        libc::kill(holder as i32, libc::SIGKILL);
    }
    wait_until("replacement shell", || {
        let r = get(&s, &t);
        r["state"] == "live" && r["pid"].as_i64().is_some_and(|p| p != old)
    });
    // The line is typed once the new shell's prompt has been quiet for 0.8 s.
    std::thread::sleep(std::time::Duration::from_millis(3000));
    std::fs::write(s.root.join("quit"), "").unwrap();
    runs(&log)
}

/// What the fake codex logs for a resume: the shim's own `-c notify=<json>` pair (the core's program,
/// `hook session --agent codex`; a vouched terminal gets it when the person has no `notify`) and the sessions hint (a
/// terminal without a parent, and no `developer_instructions` of the person's), then exactly the resume words.
fn shimmed_resume() -> String {
    let notify = serde_json::json!([BIN, "hook", "session", "--agent", "codex"]);
    let hint = serde_json::json!(h0x_core::session_hook::SESSIONS_HINT);
    format!("-c notify={notify} -c developer_instructions={hint} resume {SESSION}")
}

#[test]
fn a_lost_agent_is_resumed_in_the_replacement_shell() {
    let runs = lose_holder_with_codex(false, false);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[1], shimmed_resume(), "only the resume words are typed, never the prompt");
}

#[test]
fn resume_off_leaves_a_plain_shell() {
    assert_eq!(lose_holder_with_codex(true, false).len(), 1);
}

#[test]
fn an_agent_that_exited_is_not_resumed() {
    assert_eq!(lose_holder_with_codex(false, true).len(), 1);
}

fn agents_recorded(s: &Session) -> usize {
    let raw = std::fs::read_to_string(s.root.join("state/h0x-core/test/terminals.json")).unwrap_or_default();
    let state: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
    state["terminals"].as_object().map_or(0, |ts| ts.values().filter(|t| t["agent"]["agent"] == "codex").count())
}

#[test]
fn auto_resume_edge_two_terminals_with_the_same_newest_session_resume_it_once() {
    let mut s = Session::new();
    let log = fake_codex(&mut s);
    let dir = s.root.join("work");
    std::fs::create_dir(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let ts: Vec<String> = (0..2).map(|_| run(&s, &["--keep"])).collect();
    for t in &ts {
        s.json(&["send", t, &format!("cd {} && codex", dir.display())]);
    }
    wait_until("both run codex without an id", || runs(&log).len() == 2 && agents_recorded(&s) == 2);
    // One codex session in that folder, used after both started: the newest for each.
    let meta = serde_json::json!({"timestamp": "2026-11-05T10:00:00.000Z", "type": "session_meta",
        "payload": {"id": SESSION, "cwd": dir.display().to_string()}});
    let rollout = s.root.join(".codex/sessions/2026/11/05");
    std::fs::create_dir_all(&rollout).unwrap();
    std::fs::write(rollout.join(format!("rollout-2026-11-05T10-00-00-{SESSION}.jsonl")), format!("{meta}\n")).unwrap();
    let old: Vec<i64> = ts.iter().map(|t| get(&s, t)["pid"].as_i64().unwrap()).collect();
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    unsafe {
        libc::kill(holder as i32, libc::SIGKILL);
    }
    wait_until("both replacement shells", || {
        ts.iter().zip(&old).all(|(t, old)| {
            let r = get(&s, t);
            r["state"] == "live" && r["pid"].as_i64().is_some_and(|p| p != *old)
        })
    });
    std::thread::sleep(std::time::Duration::from_millis(3000));
    std::fs::write(s.root.join("quit"), "").unwrap();
    let runs = runs(&log);
    let resumed = runs.iter().filter(|r| **r == shimmed_resume()).count();
    assert_eq!(resumed, 1, "one session is resumed in one terminal only: {runs:?}");
    assert_eq!(runs.len(), 3, "{runs:?}");
}

#[test]
fn a_restarted_terminal_keeps_the_sessions_text_for_its_place() {
    use h0x_core::session_hook::{CHILD_SESSIONS_HINT, SESSIONS_HINT};
    let mut s = Session::new();
    s.env.push(("SHELL".into(), "/bin/sh".into()));
    let top = run(&s, &["--keep", "sleep", "100"]);
    let child = run(&s, &["--keep", "--parent", &top, "--outlive-parent", "sleep", "100"]);
    let pid = |t: &str| get(&s, t)["pid"].as_i64();
    let old = [pid(&top), pid(&child)];
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
    unsafe {
        libc::kill(holder as i32, libc::SIGKILL);
    }
    for (t, old, text) in [(&top, old[0], SESSIONS_HINT), (&child, old[1], CHILD_SESSIONS_HINT)] {
        wait_until("replacement shell", || pid(t).is_some_and(|p| Some(p) != old));
        let out = s.root.join(format!("{t}.config"));
        let line = format!("printf %s \"$OPENCODE_CONFIG_CONTENT\" > {0}.part; mv {0}.part {0}", out.display());
        s.json(&["send", t, &line]);
        wait_until("its config", || out.exists());
        let config: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(config["instructions"][0].as_str().unwrap()).unwrap(), text, "{t}");
    }
}

/// The core, and what else `pids` names, ends with no chance to save or to say anything.
fn ends_hard(s: &Session, pids: &[&serde_json::Value]) {
    for pid in pids {
        unsafe { libc::kill(pid.as_i64().unwrap() as i32, libc::SIGKILL) };
    }
    wait_until("the core is gone", || !s.connect_ok());
}

#[test]
fn a_core_killed_while_it_saves_keeps_every_terminal_it_has_answered_for() {
    use std::io::Write;
    let mut s = Session::new();
    // The holder brings no core back before the files are as a cut save leaves them.
    s.env.push(("H0X_CORE_HOLDER_GRACE_MS".into(), "60000".into()));
    let live = [run(&s, &["--keep", "--name", "kept", "sleep", "100"]), run(&s, &["sleep", "100"])];
    let done = run(&s, &["sh", "-c", "exit 3"]);
    wait_until("it has finished", || get(&s, &done)["state"] == "finished");
    let pids = live.clone().map(|t| get(&s, &t)["pid"].clone());
    s.connect().call(1, "doc.set", serde_json::json!({"name": "app", "value": "kept", "version": 0}));
    let core = s.json(&["server", "status"])["pid"].clone();
    let state = s.root.join("state/h0x-core/test");
    let (file, tmp) = (state.join("terminals.json"), state.join("terminals.tmp"));
    let whole = std::fs::read(&file).unwrap();
    // Opening a fifo for writing waits for a reader: the save has begun and does not end.
    assert!(std::process::Command::new("mkfifo").arg(&tmp).status().unwrap().success());
    let mut conn = s.connect();
    let label = serde_json::json!({"terminal": live[0], "labels": {"late": "1"}});
    let request = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "terminal.label", "params": label});
    writeln!(conn.writer, "{request}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    ends_hard(&s, &[&core]);
    std::fs::remove_file(&tmp).unwrap();
    std::fs::write(&tmp, &whole[..whole.len() / 2]).unwrap();

    for (t, pid) in live.iter().zip(&pids) {
        let r = get(&s, t);
        assert_eq!((r["state"].as_str(), &r["pid"]), (Some("live"), pid), "{r}");
    }
    assert_eq!(get(&s, &done)["exit_code"], 3);
    assert_eq!(get(&s, "kept")["address"], live[0].as_str());
    let doc = s.connect().call(1, "doc.get", serde_json::json!({"name": "app"}));
    assert_eq!(doc["result"]["value"], "kept", "{doc}");
    s.json(&["label", &live[0], "after=1"]);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["terminals"]["1"]["labels"]["after"], "1", "{saved}");
}

#[test]
fn a_core_killed_while_it_starts_loses_no_terminal_at_the_next_start() {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_HOLDER_GRACE_MS".into(), "1500".into()));
    let kept = run(&s, &["--keep", "--name", "kept", "sleep", "100"]);
    let asleep = run(&s, &["--keep"]);
    let done = run(&s, &["sh", "-c", "exit 3"]);
    wait_until("it has finished", || get(&s, &done)["state"] == "finished");
    let slept = s.connect().call(1, "terminal.sleep", serde_json::json!({"terminals": [asleep]}));
    assert_eq!(slept["result"]["slept"], serde_json::json!([asleep]), "{slept}");
    s.connect().call(1, "doc.set", serde_json::json!({"name": "app", "value": "kept", "version": 0}));
    let status = s.json(&["server", "status"]);
    ends_hard(&s, &[&status["pid"], &status["holder"]["pid"]]);
    for ms in [0, 10, 40, 120, 300] {
        let quiet = std::process::Stdio::null;
        let mut core = s.cmd().arg("serve").stdin(quiet()).stdout(quiet()).stderr(quiet()).spawn().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(ms));
        core.kill().unwrap();
        core.wait().unwrap();
    }
    wait_until("the kept one has a shell", || get(&s, &kept)["pid"].is_number());
    assert_eq!(get(&s, "kept")["address"], kept.as_str());
    let r = get(&s, &asleep);
    assert_eq!(
        (r["state"].as_str(), r["asleep"].as_bool(), r["pid"].is_null()),
        (Some("live"), Some(true), true),
        "{r}"
    );
    assert_eq!(get(&s, &done)["exit_code"], 3);
    assert_eq!(s.json(&["ls", "--all"])["terminals"].as_array().unwrap().len(), 3);
    let doc = s.connect().call(1, "doc.get", serde_json::json!({"name": "app"}));
    assert_eq!(doc["result"]["value"], "kept", "{doc}");
    s.json(&["send", &kept, "echo it-is-$((40+2))"]);
    wait_until("its shell answers", || text(&s, &kept).contains("it-is-42"));
}

#[test]
fn a_restart_is_refused_while_terminals_cannot_be_saved_and_works_once_they_can() {
    let s = Session::new();
    let before = run(&s, &["sleep", "100"]);
    let core = s.json(&["server", "status"])["pid"].clone();
    let state = s.root.join("state/h0x-core/test");
    // A folder where the list is written first: that fails for every user, and only for this file.
    let blocked = state.join("terminals.tmp");
    std::fs::create_dir(&blocked).unwrap();
    // The file on disk does not know this one: a next core would end it.
    let unsaved = run(&s, &["sh", "-c", "while read -r l; do echo \"<$l>\"; done"]);
    let pids = [&before, &unsaved].map(|t| get(&s, t)["pid"].clone());
    let all_run = |when: &str| {
        for (t, pid) in [&before, &unsaved].into_iter().zip(&pids) {
            let r = get(&s, t);
            assert_eq!((r["state"].as_str(), &r["pid"]), (Some("live"), pid), "{when}: {r}");
        }
        s.json(&["send", &unsaved, when]);
        wait_until(when, || text(&s, &unsaved).contains(&format!("<{when}>")));
    };
    for when in ["refused once", "refused again"] {
        let (_, error) = s.err(&["--json", "server", "restart"]);
        assert_eq!(error["error"]["kind"], "unavailable", "{error}");
        let why = error.to_string().to_lowercase();
        assert!(why.contains("save") && why.contains("directory"), "it names the reason: {error}");
        assert_eq!(s.json(&["server", "status"])["pid"], core, "{when}: the same core");
        assert!(!state.join("restart-env.json").exists(), "{when}: nothing is handed over");
        all_run(when);
    }
    std::fs::remove_dir(&blocked).unwrap();
    assert_ne!(s.json(&["server", "restart"])["pid"], core, "a new core");
    all_run("restarted");
}
