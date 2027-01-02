//! `terminal.sleep` and `terminal.wake` against real holders and shells.
#![cfg(unix)] // Windows: tests/windows.rs
mod common;
use common::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const A: &str = "123e4567-e89b-42d3-a456-426614174000";
const B: &str = "223e4567-e89b-42d3-a456-426614174000";
const C: &str = "323e4567-e89b-42d3-a456-426614174000";
const D: &str = "423e4567-e89b-42d3-a456-426614174000";

fn session() -> Session {
    let mut s = Session::new();
    s.env.push(("SHELL".into(), "/bin/sh".into()));
    s.env.push(("H0X_CORE_FOREGROUND_MS".into(), "30".into()));
    s
}

fn ask(s: &Session, method: &str, params: Value) -> Value {
    s.connect().call(1, method, params)
}

fn sleep(s: &Session, ts: &[&str]) {
    let r = ask(s, "terminal.sleep", json!({"terminals": ts}));
    assert_eq!(r["result"], json!({"slept": ts, "left": []}), "{r}");
}

fn wake(s: &Session, t: &str) -> Value {
    let r = ask(s, "terminal.wake", json!({"terminal": t}));
    assert!(r["result"]["pid"].is_number() && r["result"].get("asleep").is_none(), "{r}");
    r["result"].clone()
}

fn assert_asleep(s: &Session, t: &str) {
    let r = get(s, t);
    let facts = (r["state"].as_str(), r["asleep"].as_bool(), r["reason"].as_str(), r["pid"].is_null());
    assert_eq!(facts, (Some("live"), Some(true), Some("asleep"), true), "{r}");
    assert!(r["foreground"].is_null() && r["finished_ms"].is_null(), "{r}");
}

fn pid(s: &Session, t: &str) -> i64 {
    get(s, t)["pid"].as_i64().unwrap_or(0)
}

fn signal(pid: i64, signal: i32) {
    assert!(pid > 1);
    unsafe { libc::kill(pid as i32, signal) };
}

fn holder(s: &Session) -> i64 {
    s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap()
}

/// The saved record of terminal `t`.
fn saved(s: &Session, t: &str) -> Value {
    let raw = std::fs::read_to_string(s.root.join("state/h0x-core/test/terminals.json")).unwrap_or_default();
    serde_json::from_str::<Value>(&raw).unwrap_or_default()["terminals"][&t[1..]].clone()
}

/// The shell in `t` takes a line and runs it: what `line` printed.
fn answers(s: &Session, t: &str, line: &str) -> String {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let out = s.root.join(format!("answer-{}", N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    s.json(&["send", t, &format!("({line}) > {0}.part; mv {0}.part {0}", out.display())]);
    wait_until(&format!("{t} runs {line:?}"), || out.exists());
    std::fs::read_to_string(out).unwrap().trim_end().to_string()
}

/// Stand-ins for agents in a folder that is first on PATH. Each logs its arguments to
/// `runs.log` and what is typed into it to `typed.log`, until ctrl+c or its terminal ends it.
fn with_agents() -> Session {
    let mut s = session();
    let bin = s.root.join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = |name: &str| s.root.join(name).display().to_string();
    for name in ["claude", "codex"] {
        let body = format!("#!/bin/sh\necho \"{name} $@\" >> {}\ncat >> {}\n", log("runs.log"), log("typed.log"));
        std::fs::write(bin.join(name), body).unwrap();
        std::fs::set_permissions(bin.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    s.env.push(("PATH".into(), format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())));
    s
}

fn agent(s: &Session, name: &str) -> String {
    s.root.join("fake-bin").join(name).display().to_string()
}

fn lines(s: &Session, log: &str) -> Vec<String> {
    std::fs::read_to_string(s.root.join(log)).unwrap_or_default().lines().map(str::to_string).collect()
}

fn runs(s: &Session) -> Vec<String> {
    lines(s, "runs.log")
}

/// Types `line` (an agent by its full path) into `t` and waits until it is recorded there.
fn starts(s: &Session, t: &str, line: &str) {
    let before = runs(s).len();
    s.json(&["send", t, line]);
    wait_until("the agent is recorded", || runs(s).len() > before && saved(s, t)["agent"]["agent"].is_string());
}

/// Longer than a new shell's prompt takes to settle (0.8 s) and get its resume line.
fn time_for_a_line() {
    std::thread::sleep(Duration::from_millis(2500));
}

fn folder(s: &Session, name: &str) -> PathBuf {
    std::fs::create_dir_all(s.root.join(name)).unwrap();
    std::fs::canonicalize(s.root.join(name)).unwrap()
}

fn moves_to(s: &Session, t: &str, dir: &Path) {
    s.json(&["send", t, &format!("cd '{}'", dir.display())]);
    wait_until("the folder is seen", || get(s, t)["foreground"]["cwd"] == dir.display().to_string());
}

/// A stopped holder, let go again when dropped.
struct Paused(i64);
impl Drop for Paused {
    fn drop(&mut self) {
        signal(self.0, libc::SIGCONT);
    }
}

fn pause_holder(s: &Session) -> Paused {
    let pid = holder(s);
    signal(pid, libc::SIGSTOP);
    Paused(pid)
}

/// `wake` in the background until its shell is asked for; the reply comes from the thread.
fn waking(s: &Session, t: &str) -> std::thread::JoinHandle<Value> {
    let (mut conn, params) = (s.connect(), json!({"terminal": t}));
    let reply = std::thread::spawn(move || conn.call(1, "terminal.wake", params));
    wait_until("the wake asks for its shell", || saved(s, t)["holder"].is_string());
    reply
}

#[test]
fn sleep_ends_the_program_tree_and_wake_gives_a_working_shell_in_the_last_folder() {
    let s = session();
    let dir = folder(&s, "last one");
    let t = run(&s, &["--name", "kept"]);
    moves_to(&s, &t, &dir);
    // Deaf to the hangup, one in a session of its own. Python: macOS hides the environment of its own
    // programs, so the core cannot tell that a left-over `sleep` is its (tests/ghosts.rs).
    let deaf = "import os, signal, time; signal.signal(signal.SIGHUP, signal.SIG_IGN)";
    let start = s.root.join("children.sh");
    let child = |more: &str| format!("python3 -c '{deaf}; {more}time.sleep(300)' >/dev/null 2>&1 &\necho $!\n");
    std::fs::write(&start, child("") + &child("os.setsid(); ")).unwrap();
    let children = answers(&s, &t, &format!("sh {}", start.display()));
    let mut programs: Vec<i64> = children.lines().map(|p| p.parse().unwrap()).collect();
    programs.push(pid(&s, &t));
    assert!(programs.len() == 3 && programs.iter().all(|p| pid_alive(*p)), "{programs:?}");
    let mut viewer = framed::Viewer::attach(&s, &t, 91, 29, json!({}));
    s.json(&["send", &t, "echo last-screen"]);
    viewer.shows("last-screen");
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"terminal": t}));

    sleep(&s, &[&t]);
    assert_asleep(&s, &t);
    viewer.until("the stream ends", |v| v.closed.is_some());
    assert_eq!(viewer.closed.as_ref().unwrap()["reason"], "asleep");
    let asleep = next_event(&mut events, |e| e["params"]["type"] == "asleep");
    assert_eq!(asleep["params"]["data"], json!({"asleep": true}));
    wait_until("the program and its children end", || !programs.iter().any(|p| pid_alive(*p)));
    assert!(text(&s, &t).contains("last-screen"));
    assert_eq!(s.json(&["ls"])["terminals"].as_array().unwrap().len(), 1);

    let r = wake(&s, &t);
    assert_eq!((r["cwd"].as_str(), r["name"].as_str()), (dir.to_str(), Some("kept")), "{r}");
    assert_eq!((r["cols"].as_u64(), r["rows"].as_u64(), r["reason"].is_null()), (Some(91), Some(29), true), "{r}");
    let mut order = Vec::new();
    next_event(&mut events, |e| {
        let kind = e["params"]["type"].as_str().unwrap_or_default().to_string();
        assert!(kind != "asleep" || e["params"]["data"] == json!({"asleep": false}), "{e}");
        order.push(kind);
        order.last().unwrap() == "asleep"
    });
    order.retain(|k| k == "restarted" || k == "asleep");
    assert_eq!(order, ["restarted", "asleep"]);
    assert_eq!(answers(&s, &t, "pwd -P"), dir.display().to_string());
    framed::Viewer::attach(&s, &t, 91, 29, json!({})).shows("$");
}

#[test]
fn a_lost_terminal_recovers_while_a_sleeping_one_stays_asleep() {
    let s = session();
    let dir = folder(&s, "sleeper");
    let sleeper = run(&s, &["--keep"]);
    moves_to(&s, &sleeper, &dir);
    let lost = run(&s, &["--keep"]);
    let old = pid(&s, &lost);
    sleep(&s, &[&sleeper]);
    signal(holder(&s), libc::SIGKILL);
    wait_until("the lost one has a new shell", || ![0, old].contains(&pid(&s, &lost)));
    assert_asleep(&s, &sleeper);
    assert_eq!(answers(&s, &lost, "echo recovered"), "recovered");

    // The core and its holder die together.
    let old = pid(&s, &lost);
    let status = s.json(&["server", "status"]);
    signal(status["pid"].as_i64().unwrap(), libc::SIGKILL);
    signal(status["holder"]["pid"].as_i64().unwrap(), libc::SIGKILL);
    wait_until("the core is gone", || !s.connect_ok());
    wait_until("recovered at start", || ![0, old].contains(&pid(&s, &lost)));
    assert_asleep(&s, &sleeper);
    wake(&s, &sleeper);
    assert_eq!(answers(&s, &sleeper, "pwd -P"), dir.display().to_string());
}

#[test]
fn a_sleeping_terminal_stays_asleep_across_a_restart_a_crash_and_a_stop_of_the_core() {
    let s = session();
    let t = run(&s, &[]);
    let old = pid(&s, &t);
    sleep(&s, &[&t]);
    s.json(&["server", "restart"]);
    assert_asleep(&s, &t);
    signal(s.json(&["server", "status"])["pid"].as_i64().unwrap(), libc::SIGKILL);
    wait_until("the core is gone", || !s.connect_ok());
    assert_asleep(&s, &t);
    s.json(&["server", "stop"]);
    assert_asleep(&s, &t);
    assert_eq!(saved(&s, &t)["asleep"], true);
    // The recovery tick comes every second.
    std::thread::sleep(Duration::from_millis(1500));
    assert_asleep(&s, &t);
    let r = wake(&s, &t);
    assert_ne!(r["pid"], old);
    assert_eq!(answers(&s, &t, "echo awake"), "awake");
}

#[test]
fn a_wake_types_each_agents_resume_line_exactly_once_even_after_the_core_stopped() {
    let s = with_agents();
    let ts: Vec<String> = (0..2).map(|_| run(&s, &[])).collect();
    // Claude's label is newer than its arguments; another agent's arguments come first.
    s.json(&["label", &ts[0], &format!("h0x.session=claude:{B}")]);
    s.json(&["label", &ts[1], &format!("h0x.session=codex:{D}")]);
    starts(&s, &ts[0], &format!("{} --session-id {A} 'a prompt'", agent(&s, "claude")));
    starts(&s, &ts[1], &format!("{} resume {C}", agent(&s, "codex")));
    let all = ask(&s, "terminal.sleep", json!({}));
    assert_eq!(all["result"], json!({"slept": ts, "left": []}), "{all}");
    s.json(&["server", "stop"]);
    for t in &ts {
        assert_asleep(&s, t);
        wake(&s, t);
    }
    wait_until("both resume", || runs(&s).len() >= 4);
    time_for_a_line();
    let runs = runs(&s);
    assert_eq!(runs.len(), 4, "{runs:?}");
    for (name, end) in [("claude", format!("--resume {B}")), ("codex", format!("resume {C}"))] {
        let resumed: Vec<_> = runs[2..].iter().filter(|r| r.starts_with(name)).collect();
        assert!(resumed.len() == 1 && resumed[0].ends_with(&end), "{runs:?}");
    }
    assert!(!runs[2..].iter().any(|r| r.contains("a prompt")), "{runs:?}");
    assert_eq!(lines(&s, "typed.log"), [""; 0]);
}

#[test]
fn a_wake_types_nothing_when_resume_is_off_the_folder_is_gone_or_the_agent_had_ended() {
    let s = with_agents();
    let ts: Vec<String> = (0..3).map(|_| run(&s, &[])).collect();
    let gone = folder(&s, "gone");
    s.json(&["label", &ts[0], "h0x.resume=off"]);
    moves_to(&s, &ts[1], &gone);
    for (t, id) in ts.iter().zip([A, B, C]) {
        starts(&s, t, &format!("{} --session-id {id}", agent(&s, "claude")));
    }
    s.json(&["keys", &ts[2], "ctrl+c"]);
    wait_until("the agent's end is recorded", || saved(&s, &ts[2])["agent"].is_null());
    ask(&s, "terminal.sleep", json!({}));
    std::fs::remove_dir(&gone).unwrap();
    for t in &ts {
        wake(&s, t);
    }
    time_for_a_line();
    let runs = runs(&s);
    assert_eq!(runs.len(), 3, "{runs:?}");
    for t in &ts {
        assert_eq!(answers(&s, t, "echo a-shell"), "a-shell");
    }
}

#[test]
fn one_session_is_resumed_in_one_terminal_only() {
    let s = with_agents();
    let ts: Vec<String> = (0..4).map(|_| run(&s, &[])).collect();
    // Two sleeping terminals share A; the third runs B and stays awake while the fourth sleeps.
    for (t, id) in ts.iter().zip([A, A, B, B]) {
        starts(&s, t, &format!("{} --session-id {id}", agent(&s, "claude")));
    }
    sleep(&s, &[&ts[0], &ts[1], &ts[3]]);
    for t in [&ts[1], &ts[0], &ts[3]] {
        wake(&s, t);
    }
    time_for_a_line();
    let runs = runs(&s);
    assert_eq!(runs.len(), 5, "{runs:?}");
    assert!(runs[4].ends_with(&format!("--resume {A}")), "{runs:?}");
    wait_until("the first one woken has it", || saved(&s, &ts[1])["agent"]["id"] == A);
    for t in [&ts[0], &ts[3]] {
        assert_eq!(answers(&s, t, "echo a-shell"), "a-shell");
    }
}

#[test]
fn wakes_at_once_start_one_shell() {
    let s = session();
    let t = run(&s, &[]);
    let mut events = s.connect();
    sleep(&s, &[&t]);
    events.call(1, "events.subscribe", json!({"terminal": t}));
    let wakes: Vec<_> = (0..4)
        .map(|_| {
            let (mut conn, params) = (s.connect(), json!({"terminal": t}));
            std::thread::spawn(move || conn.call(1, "terminal.wake", params))
        })
        .collect();
    let pids: Vec<Value> = wakes.into_iter().map(|w| w.join().unwrap()["result"]["pid"].clone()).collect();
    assert!(pids[0].is_number() && pids.iter().all(|p| *p == pids[0]), "{pids:?}");
    assert_eq!(wake(&s, &t)["pid"], pids[0], "an awake one is left as it is");
    s.json(&["label", &t, "end=1"]);
    let mut restarted = 0;
    next_event(&mut events, |e| {
        restarted += (e["params"]["type"] == "restarted") as u32;
        e["params"]["type"] == "labels"
    });
    assert_eq!(restarted, 1);
}

/// Deaf to the hangup: ending it takes half a second.
fn deaf(s: &Session) -> String {
    let t = run(s, &["sh", "-c", "trap '' HUP; echo deaf; while :; do sleep 0.05; done"]);
    wait_until("it is deaf", || text(s, &t).contains("deaf"));
    t
}

fn sleeping(s: &Session, t: &str) -> std::thread::JoinHandle<Value> {
    let (mut conn, params) = (s.connect(), json!({"terminals": [t]}));
    std::thread::spawn(move || conn.call(1, "terminal.sleep", params))
}

#[test]
fn two_sleeps_at_once_both_answer_when_it_is_asleep() {
    let s = session();
    let t = deaf(&s);
    for r in [sleeping(&s, &t), sleeping(&s, &t)].map(|r| r.join().unwrap()) {
        assert_eq!(r["result"], json!({"slept": [t], "left": []}), "{r}");
    }
    assert_asleep(&s, &t);
}

#[test]
fn a_shell_woken_during_a_sleep_is_not_ended_by_that_sleep() {
    let s = session();
    let ts: Vec<String> = (0..6).map(|_| deaf(&s)).collect();
    let old: Vec<i64> = ts.iter().map(|t| pid(&s, t)).collect();
    let sleeps: Vec<_> = ts.iter().map(|t| sleeping(&s, t)).collect();
    std::thread::sleep(Duration::from_millis(100));
    let wakes: Vec<_> = ts
        .iter()
        .map(|t| {
            let (mut conn, params) = (s.connect(), json!({"terminal": t}));
            std::thread::spawn(move || conn.call(1, "terminal.wake", params))
        })
        .collect();
    let woken: Vec<Value> = wakes.into_iter().map(|w| w.join().unwrap()["result"]["pid"].clone()).collect();
    sleeps.into_iter().for_each(|r| drop(r.join().unwrap()));
    for ((t, old), new) in ts.iter().zip(old).zip(woken) {
        let r = get(&s, t);
        assert!(new.is_number() && new != old, "{t}: {new}");
        assert_eq!(r["pid"], new, "the sleep ended the new shell: {r}");
        assert!(!pid_alive(old));
        assert_eq!(answers(&s, t, "echo awake"), "awake");
    }
}

#[test]
fn a_sleep_during_a_wake_leaves_it_and_a_send_is_refused_until_it_is_awake() {
    let s = session();
    let t = run(&s, &[]);
    sleep(&s, &[&t]);
    let paused = pause_holder(&s);
    let reply = waking(&s, &t);
    let r = ask(&s, "terminal.sleep", json!({"terminals": [t]}));
    assert_eq!(r["result"]["slept"], json!([]), "{r}");
    assert_eq!(r["result"]["left"], json!([{"terminal": t, "why": "it is still starting"}]), "{r}");
    let sent = ask(&s, "terminal.send", json!({"terminal": t, "text": "echo early"}));
    assert_eq!(sent["error"]["data"]["kind"], "asleep", "{sent}");
    drop(paused);
    let woke = reply.join().unwrap();
    assert!(woke["result"]["pid"].is_number(), "{woke}");
    assert_eq!(woke["result"]["pid"], pid(&s, &t));
    assert_eq!(answers(&s, &t, "echo awake"), "awake");
}

#[test]
fn a_terminal_still_starting_is_left_awake() {
    let s = session();
    run(&s, &["sleep", "100"]);
    let paused = pause_holder(&s);
    let mut start = s.cmd().args(["run", "--bg", "sleep", "100"]).stdout(std::process::Stdio::null()).spawn().unwrap();
    wait_until("it is asked for", || saved(&s, "t2")["holder"].is_string());
    let r = ask(&s, "terminal.sleep", json!({"terminals": ["t2"]}));
    assert_eq!(r["result"], json!({"slept": [], "left": [{"terminal": "t2", "why": "it is still starting"}]}), "{r}");
    drop(paused);
    assert!(start.wait().unwrap().success());
    assert!(pid_alive(pid(&s, "t2")));
}

#[test]
fn sleeping_everything_leaves_bridges_running_until_named_or_unlabelled() {
    let s = session();
    let start = |label: &str| run(&s, &["--label", label, "sleep", "100"]);
    let bridges = ["h0x-bridge=web", "h0x-bridge=telegram"].map(start);
    let near_misses = ["h0x-bridge2=web", "role=h0x-bridge"].map(start);
    let pids = [pid(&s, &bridges[0]), pid(&s, &bridges[1])];
    // The second time only the bridges are awake.
    for (params, slept) in [(json!({}), json!(near_misses)), (json!({"terminals": null}), json!([]))] {
        let r = ask(&s, "terminal.sleep", params);
        assert_eq!(r["result"], json!({"slept": slept, "left": []}), "{r}");
        for (t, old) in bridges.iter().zip(pids) {
            let r = get(&s, t);
            assert!(r["asleep"].is_null() && r["pid"] == old && pid_alive(old), "{r}");
        }
    }
    near_misses.iter().for_each(|t| assert_asleep(&s, t));

    sleep(&s, &[&bridges[1]]);
    assert_asleep(&s, &bridges[1]);
    // An empty value removes the label.
    s.json(&["label", &bridges[0], "h0x-bridge="]);
    let r = ask(&s, "terminal.sleep", json!({}));
    assert_eq!(r["result"], json!({"slept": [bridges[0]], "left": []}), "{r}");
}

#[test]
fn a_failed_wake_stays_asleep_and_the_next_one_still_resumes() {
    let s = with_agents();
    let t = run(&s, &[]);
    starts(&s, &t, &format!("{} --session-id {A}", agent(&s, "claude")));
    sleep(&s, &[&t]);
    let failed = |r: Value| {
        assert_eq!(r["error"]["data"]["kind"], "spawn_failed", "{r}");
        assert_asleep(&s, &t);
        assert_eq!(saved(&s, &t)["agent"]["id"], A);
    };
    let paused = pause_holder(&s);
    let reply = waking(&s, &t);
    signal(paused.0, libc::SIGKILL);
    std::mem::forget(paused); // gone: nothing to let go
    failed(reply.join().unwrap());
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    for shell in ["shell = []\n", "shell = [\"/nonexistent/sh\"]\n"] {
        std::fs::write(&config, shell).unwrap();
        failed(ask(&s, "terminal.wake", json!({"terminal": t})));
    }
    std::fs::remove_file(&config).unwrap();
    wake(&s, &t);
    wait_until("it resumes", || runs(&s).len() >= 2);
    time_for_a_line();
    assert_eq!(runs(&s).len(), 2, "{:?}", runs(&s));
}

#[test]
fn a_sleep_right_after_a_wake_keeps_the_conversation() {
    let s = with_agents();
    let t = run(&s, &[]);
    starts(&s, &t, &format!("{} --session-id {A}", agent(&s, "claude")));
    sleep(&s, &[&t]);
    wake(&s, &t);
    sleep(&s, &[&t]);
    assert_eq!(saved(&s, &t)["agent"]["id"], A);
    time_for_a_line(); // the first wake's line has had its chance
    assert_eq!(runs(&s).len(), 1);
    wake(&s, &t);
    wait_until("it resumes", || runs(&s).len() >= 2);
    assert!(runs(&s)[1].ends_with(&format!("--resume {A}")), "{:?}", runs(&s));
}

#[test]
fn wake_sleep_and_wake_at_once_type_the_resume_line_once() {
    let s = with_agents();
    let t = run(&s, &[]);
    starts(&s, &t, &format!("{} --session-id {A}", agent(&s, "claude")));
    sleep(&s, &[&t]);
    wake(&s, &t);
    sleep(&s, &[&t]);
    wake(&s, &t);
    wait_until("it resumes", || runs(&s).len() >= 2);
    time_for_a_line();
    assert_eq!(runs(&s).len(), 2, "{:?}", runs(&s));
    assert_eq!(lines(&s, "typed.log"), [""; 0], "typed into the agent as a prompt");
}

#[test]
fn sleep_names_what_it_leaves_and_an_empty_list_sleeps_nothing() {
    let s = session();
    let t = run(&s, &["sleep", "100"]);
    let done = run(&s, &["true"]);
    wait_until("it has finished", || get(&s, &done)["state"] == "finished");
    let r = ask(&s, "terminal.sleep", json!({"terminals": []}));
    assert_eq!(r["result"], json!({"slept": [], "left": []}), "{r}");
    assert!(pid_alive(pid(&s, &t)));

    let named = ["t99", "", "machine/t1", done.as_str(), t.as_str(), t.as_str()];
    let r = ask(&s, "terminal.sleep", json!({"terminals": named}));
    let left = r["result"]["left"].as_array().unwrap_or_else(|| panic!("{r}"));
    let names: Vec<_> = left.iter().map(|l| l["terminal"].as_str().unwrap()).collect();
    assert_eq!((names.len(), names.contains(&"t99"), names.contains(&"machine/t1")), (4, true, true), "{r}");
    let why = |t: &str| left.iter().find(|l| l["terminal"] == t).unwrap()["why"].as_str().unwrap().to_string();
    assert!(why("machine/t1").contains("another computer") && why(&done).contains("finished"), "{r}");
    assert!(left.iter().all(|l| !l["why"].as_str().unwrap().is_empty()), "{r}");
    assert_asleep(&s, &t);
    assert!(ask(&s, "terminal.sleep", json!({"terminals": t}))["error"].is_object(), "not a list");
}

#[test]
fn a_sleeping_terminal_refuses_input_until_it_is_woken_killed_or_removed() {
    let s = session();
    let t = run(&s, &["--keep"]);
    let removed = run(&s, &["sleep", "100"]);
    let gone_at_end = run(&s, &["--rm", "sleep", "100"]);
    sleep(&s, &[&t, &removed, &gone_at_end]);
    let mut conn = framed::Framed::open(&s);
    for (method, extra) in [
        ("terminal.send", json!({"text": "hello"})),
        ("terminal.keys", json!({"keys": ["enter"]})),
        ("terminal.interrupt", json!({})),
        ("terminal.attach", json!({"cols": 80, "rows": 24})),
        ("terminal.put", json!({"name": "a.png", "data": "AAAA"})),
        ("terminal.restart_agent", json!({})),
    ] {
        let mut params = extra;
        params["terminal"] = t.clone().into();
        let reply = conn.call(method, params);
        assert_eq!(reply["error"]["data"]["kind"], "asleep", "{method}: {reply}");
        assert!(reply["error"]["data"]["hint"].as_str().unwrap().contains("terminal.wake"), "{method}: {reply}");
    }
    assert_eq!(s.json(&["keep", &t, "--off"])["keep"], false);
    assert_asleep(&s, &t);
    let kind = |t: &str| ask(&s, "terminal.wake", json!({"terminal": t}))["error"]["data"]["kind"].clone();
    let r = s.json(&["kill", &t]);
    assert_eq!(
        (r["state"].as_str(), r["reason"].as_str(), r["asleep"].is_null()),
        (Some("finished"), Some("killed"), true)
    );
    assert_eq!(kind(&t), "finished");
    s.json(&["rm", &removed]);
    assert_eq!(s.err(&["get", &removed]).1["error"]["kind"], "not_found");
    assert_eq!(kind(&removed), "not_found");
    s.json(&["rm", &gone_at_end]);
    assert_eq!(kind(&gone_at_end), "not_found");
}

#[test]
fn a_sleeping_parent_keeps_its_children_and_gets_their_news_once_an_agent_is_back() {
    let mut s = session();
    s.env.push(("H0X_CORE_QUIET_MS".into(), "0".into()));
    let reporter = executable(
        &s,
        "#!/bin/sh\nprintf '\\033]7501;state=idle\\033\\\\'\nwhile read -r l; do echo \"got:$l\"; done\n",
    );
    let parent = run(&s, &[&reporter]);
    wait_until("the parent reports", || get(&s, &parent)["reported"] == true);
    let ends = run(&s, &["--parent", &parent, "sh", "-c", &script(&s, "w go; exit 7")]);
    let stays = run(&s, &["--parent", &parent, "sleep", "100"]);
    let its_pid = pid(&s, &stays);
    sleep(&s, &[&parent]);
    assert!(pid_alive(its_pid));
    touch(&s, "go");
    wait_until("the child ends", || get(&s, &ends)["state"] == "finished");
    wake(&s, &parent);
    assert!(!text(&s, &parent).contains("exited"), "no note at a shell's prompt");
    s.json(&["send", &parent, &reporter]);
    wait_until("the note about the child", || text(&s, &parent).contains(&format!("got:<h0x>{ends} exited (exit 7)")));

    sleep(&s, &[&parent, &stays]);
    assert_asleep(&s, &stays);
    assert_eq!(get(&s, &stays)["parent"], parent);
    s.json(&["kill", &parent]);
    wait_until("a sleeping child ends with its parent", || get(&s, &stays)["state"] == "finished");
}

#[test]
fn a_turn_in_progress_ends_and_so_do_waits_for_it() {
    let s = session();
    let t = run(&s, &["sh", "-c", &script(&s, "r state=working; sleep 100")]);
    wait_until("it works", || get(&s, &t)["status"]["state"] == "working");
    let (mut one, mut all) = (s.connect(), s.connect());
    let (params, parent) = (json!({"terminal": t, "timeout": 5.0}), run(&s, &["sleep", "100"]));
    let kid = run(&s, &["--parent", &parent, "sleep", "100"]);
    let one = std::thread::spawn(move || one.call(1, "terminal.wait", params));
    let params = json!({"terminal": parent, "children": "all", "timeout": 5.0});
    let all = std::thread::spawn(move || all.call(1, "terminal.wait", params));
    std::thread::sleep(Duration::from_millis(300));
    sleep(&s, &[&t, &kid]);
    let r = get(&s, &t);
    assert!(r["status"].is_null() && r["turn"] == 1, "{r}");
    let all = all.join().unwrap();
    assert_eq!((&all["result"]["ended"], &all["result"]["reason"]), (&json!(true), &json!("children")), "{all}");
    // Waits follow the program, as on `lost` (schema/README.md).
    let one = one.join().unwrap();
    assert_eq!((&one["result"]["ended"], &one["result"]["reason"]), (&json!(true), &json!("exit")), "{one}");
}

/// `s` with `rohan` added, and a shell running there as `s` names it.
fn on_rohan() -> (Session, Session, String) {
    let rohan = session();
    let mut s = session();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    let t = run(&s, &["--on", "rohan", "sleep", "100"]);
    (rohan, s, t)
}

#[test]
fn a_terminal_on_another_machine_is_never_put_to_sleep_from_here_but_can_be_woken() {
    let (rohan, s, there) = on_rohan();
    let here = run(&s, &["sleep", "100"]);
    let r = ask(&s, "terminal.sleep", json!({"terminals": [there]}));
    assert_eq!(r["result"]["slept"], json!([]), "{r}");
    assert!(r["result"]["left"][0]["why"].as_str().unwrap().contains("another computer"), "{r}");
    let r = ask(&s, "terminal.sleep", json!({}));
    assert_eq!(r["result"], json!({"slept": [here], "left": []}), "{r}");
    assert!(pid_alive(pid(&rohan, "t1")));
    sleep(&rohan, &["t1"]);
    assert_asleep(&s, &there);
    let r = wake(&s, &there);
    assert_eq!(r["address"], there.as_str());
    assert!(pid_alive(pid(&rohan, "t1")));
}

#[test]
fn what_is_known_here_of_a_sleeping_terminal_there_matches_its_own_record() {
    let (rohan, s, there) = on_rohan();
    wait_until("its foreground is seen there", || get(&rohan, "t1")["foreground"]["pid"].is_number());
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"terminal": there}));
    sleep(&rohan, &["t1"]);
    next_event(&mut events, |e| e["params"]["type"] == "asleep");
    let snapshot = ask(&s, "events.subscribe", json!({"terminal": there}));
    let known = &snapshot["result"]["terminals"][0];
    let own = get(&rohan, "t1");
    for field in ["asleep", "state", "pid", "foreground"] {
        assert_eq!(known[field], own[field], "{field}: {known}");
    }
}

#[test]
fn restart_types_into_a_shell_that_stays_after_its_agent_and_refuses_one_that_exits() {
    let s = with_agents();
    let claude = agent(&s, "claude");
    let quits = format!(
        "#!/bin/sh\ntrap 'exit 0' INT\necho \"claude $@\" >> {}\nwhile :; do sleep 0.05; done\n",
        s.root.join("runs.log").display()
    );
    std::fs::write(&claude, quits).unwrap();
    let stays = run(&s, &["/bin/sh", "-ic", "\"$@\"; exec \"$0\" -i", "/bin/sh", &claude, "--session-id", A]);
    let exits = run(&s, &["/bin/sh", "-ic", &format!("{claude} --session-id {B}; exit")]);
    for t in [&stays, &exits] {
        wait_until("the agent is recorded", || saved(&s, t)["agent"]["agent"] == "claude");
    }
    wait_until("both run", || runs(&s).len() == 2);
    let old = pid(&s, &exits);
    let r = ask(&s, "terminal.restart_agent", json!({"terminal": exits}));
    assert_eq!(r["error"]["data"]["kind"], "cannot_resume", "{r}");
    assert_eq!(pid(&s, &exits), old);
    let r = ask(&s, "terminal.restart_agent", json!({"terminal": stays}));
    assert_eq!(r["result"], json!({"agent": "claude", "session": A}), "{r}");
    wait_until("it resumes in the same terminal", || runs(&s).len() == 3);
    assert!(runs(&s)[2].ends_with(&format!("--resume {A}")), "{:?}", runs(&s));
}

/// Codex sleeps and is woken, `stop` ends the core before the resume line is typed: after the next
/// start it still resumes, once.
fn resumes_after(stop: impl FnOnce(&Session, &Value)) {
    let s = with_agents();
    let t = run(&s, &[]);
    starts(&s, &t, &format!("{} resume {C}", agent(&s, "codex")));
    sleep(&s, &[&t]);
    let status = s.json(&["server", "status"]);
    wake(&s, &t);
    stop(&s, &status);
    assert_eq!(runs(&s).len(), 1, "stopped too late for this test");
    get(&s, &t);
    // A prompt that says nothing new gets its line after 10 s.
    wait_until_for("it resumes", Duration::from_secs(13), || runs(&s).len() > 1);
    time_for_a_line();
    let runs = runs(&s);
    assert!(runs.len() == 2 && runs[1].ends_with(&format!("resume {C}")), "{runs:?}");
}

#[test]
fn a_crash_of_the_core_and_its_holder_before_the_resume_line_loses_no_session() {
    resumes_after(|s, status| {
        for pid in [&status["pid"], &status["holder"]["pid"]] {
            signal(pid.as_i64().unwrap(), libc::SIGKILL);
        }
        wait_until("the core is gone", || !s.connect_ok());
    });
}

#[test]
fn a_restart_of_the_core_before_the_resume_line_loses_no_session() {
    resumes_after(|s, _| drop(s.json(&["server", "restart"])));
}

#[test]
fn a_claude_that_never_saved_its_conversation_starts_fresh_and_a_saved_one_resumes() {
    let s = with_agents();
    let store = s.root.join(".claude/projects/-work");
    std::fs::create_dir_all(&store).unwrap();
    let said = json!({"type": "user", "cwd": "/work", "sessionId": B, "message": {"role": "user", "content": "hi"}});
    std::fs::write(store.join(format!("{B}.jsonl")), format!("{said}\n")).unwrap();
    let ts: Vec<String> = (0..2).map(|_| run(&s, &[])).collect();
    for (t, id) in ts.iter().zip([A, B]) {
        starts(&s, t, &format!("{} --session-id {id}", agent(&s, "claude")));
    }
    sleep(&s, &[&ts[0], &ts[1]]);
    for t in &ts {
        wake(&s, t);
    }
    wait_until("both are back", || runs(&s).len() >= 4);
    time_for_a_line();
    let runs = runs(&s);
    assert_eq!(runs.len(), 4, "{runs:?}");
    let resumed: Vec<_> = runs[2..].iter().filter(|r| r.contains("--resume")).collect();
    assert!(resumed.len() == 1 && resumed[0].ends_with(&format!("--resume {B}")), "{runs:?}");
}

#[test]
fn a_core_killed_while_it_starts_or_wakes_a_terminal_loses_none_at_the_next_start() {
    use std::io::Write;
    for wakes in [true, false] {
        let s = session();
        let first = run(&s, &["--keep"]);
        if wakes {
            sleep(&s, &[&first]);
        }
        let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
        let paused = pause_holder(&s);
        let (method, params, t) = match wakes {
            true => ("terminal.wake", json!({"terminal": first}), first.as_str()),
            false => ("terminal.run", json!({"argv": [], "keep": true}), "t2"),
        };
        let mut conn = s.connect();
        writeln!(conn.writer, "{}", json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).unwrap();
        wait_until("its shell is asked for", || saved(&s, t)["holder"].is_string());
        signal(core, libc::SIGKILL);
        wait_until("the core is gone", || !pid_alive(core));
        drop(paused);
        let mut r = Value::Null;
        wait_until("it runs, or still sleeps", || {
            r = get(&s, t);
            r["pid"].is_number() || (wakes && r["asleep"] == true)
        });
        assert_eq!(r["state"], "live", "{method}: {r}");
        if wakes {
            wake(&s, t);
        }
        assert_eq!(answers(&s, t, "echo alive"), "alive", "{method}");
        assert_eq!(answers(&s, &first, "echo alive"), "alive", "{method}");
        let count = s.json(&["ls", "--all"])["terminals"].as_array().unwrap().len();
        assert_eq!(count, if wakes { 1 } else { 2 }, "{method}");
    }
}
