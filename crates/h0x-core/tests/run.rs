//! `h0x-core run` works like a bash tool: it waits until the program is not
//! working (it exits, or says it is idle, done, blocked or error) and hands
//! back the output, the exit code as its own. A timeout leaves it running.

#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;

fn core(s: &Session, args: &[&str]) -> (i32, String) {
    let out = s.core(args);
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn initial_size_is_optional_and_applies_before_the_program_starts() {
    use serde_json::{Value, json};
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    for (id, size, expected) in [(1, Value::Null, "50 160"), (2, json!({"cols": 73, "rows": 19}), "19 73")] {
        let mut params = json!({"argv": ["sh", "-c", "stty size"], "wait": true});
        if !size.is_null() {
            params["size"] = size;
        }
        let reply = conn.call(id, "terminal.run", params);
        assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), expected, "{reply}");
    }
    for size in [json!({"cols": 0, "rows": 19}), json!({"cols": 73, "rows": 0}), json!({"cols": 73})] {
        let reply = conn.call(3, "terminal.run", json!({"argv": ["sh", "-c", "stty size"], "size": size}));
        assert_eq!(reply["error"]["data"]["kind"], "invalid_params", "{reply}");
    }
}

#[test]
fn initial_display_answers_the_programs_first_color_query() {
    use serde_json::json;
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    // Asks for the background at once, like a TUI at startup, before any viewer attaches.
    let probe = "stty raw -echo min 0 time 10; printf '\\033]11;?\\033\\\\'; r=$(dd bs=256 count=1 2>/dev/null); \
                 stty sane; printf '%s' \"$r\" | od -An -c | tr -d ' \\n'";
    let params = json!({"argv": ["sh", "-c", probe], "wait": true, "display": {"bg": "#fbfcfb"}});
    let reply = conn.call(1, "terminal.run", params);
    assert!(reply["result"]["output"].as_str().unwrap().contains("fbfb/fcfc/fbfb"), "{reply}");
}

#[test]
fn callers_use_the_cores_terminal_identity() {
    let mut s = Session::new();
    s.env.extend(
        [("TERM", "dumb"), ("COLORTERM", ""), ("TERM_PROGRAM", "agent"), ("TERM_PROGRAM_VERSION", "1")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let probe =
        r#"sh -c 'printf "identity=%s:%s:%s:%s\n" "$TERM" "$COLORTERM" "$TERM_PROGRAM" "${TERM_PROGRAM_VERSION-}"'"#;
    let (code, out) = core(&s, &["run", probe]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("identity=xterm-256color:truecolor:ghostty:"), "{out:?}");

    // The outer pane supplies a real PTY to the nested CLI.
    let command =
        format!("TERM=xterm-kitty COLORTERM=24bit TERM_PROGRAM=kitty TERM_PROGRAM_VERSION=0.40 {BIN} run {probe}");
    let (code, out) = core(&s, &["run", "sh", "-c", &command]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("identity=xterm-256color:truecolor:ghostty:"), "{out:?}");

    let reply = s.connect().call(
        1,
        "terminal.run",
        serde_json::json!({
            "argv": ["sh", "-c", "printf '%s:%s:%s:%s' \"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"$TERM_PROGRAM_VERSION\""],
            "env": {"TERM": "vt100", "COLORTERM": "24bit", "TERM_PROGRAM": "client", "TERM_PROGRAM_VERSION": "2"},
            "wait": true
        }),
    );
    assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), "vt100:24bit:client:2", "{reply}");
}

#[test]
fn a_quick_command_returns_its_output_and_exit_code_and_leaves_no_note() {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_QUIET_MS".into(), "0".into()));
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    let out = s.cmd().env("H0X_TERMINAL_ID", &parent).args(["run", "sh", "-c", "echo hi; exit 3"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "the program's exit code");
    assert!(String::from_utf8_lossy(&out.stdout).contains("hi"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!text(&s, &parent).contains("<h0x>"), "it saw the exit itself: no note\n{}", text(&s, &parent));

    let (code, out) = core(&s, &["run", "echo a && echo b | tr b c"]);
    assert_eq!(code, 0);
    assert!(out.contains("a\nc"), "one quoted string is a shell line: {out:?}");
}

#[test]
fn pagers_never_hold_a_run_and_huge_output_keeps_its_tail() {
    let s = Session::new();
    let repo = s.root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let r = repo.display().to_string();
    let setup = format!(
        "cd {r} && git init -q && for i in $(seq 1 150); do git -c user.name=t -c user.email=t@t commit -q --allow-empty -m c$i; done"
    );
    assert!(std::process::Command::new("sh").args(["-c", &setup]).status().unwrap().success());
    // Longer than the 120-row screen: git would open less and wait.
    let (code, out) = core(&s, &["run", "--timeout", "10", "--cwd", &r, "git", "log", "--oneline"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(" c1\n") || out.trim_end().ends_with(" c1"), "all of it, no pager");

    let (code, out) = core(&s, &["run", "awk 'BEGIN{for(i=1;i<=1000;i++) printf \"%0180d\\n\", i}'"]);
    assert_eq!(code, 0);
    assert!(out.len() < 60_000, "capped: {} bytes", out.len());
    assert!(out.starts_with("[h0x-core] earlier output cut: h0x-core read t"), "{}", &out[..100]);
    assert!(out.trim_end().ends_with(&format!("{:0180}", 1000)), "the tail is kept");
}

#[test]
fn a_program_that_says_it_stopped_working_returns_and_a_slow_one_keeps_running() {
    let s = Session::new();
    let (code, out) = core(
        &s,
        &["run", "sh", "-c", &script(&s, "r state=working; echo busy; sleep 0.4; echo ready; r state=idle; cat")],
    );
    assert_eq!(code, 0);
    assert!(out.contains("ready") && out.contains("idle"), "back once idle, not at working: {out:?}");

    let (code, out) = core(&s, &["run", "--timeout", "0.5", "sh", "-c", "echo started; sleep 100"]);
    assert_eq!(code, 124, "timed out, like timeout(1)");
    assert!(out.contains("started") && out.contains("still running as t2"), "{out:?}");
    assert_eq!(get(&s, "t2")["state"], "live");

    let started = s.json(&["run", "--bg", "sleep", "100"]);
    assert_eq!((started["address"].as_str(), started["state"].as_str()), (Some("t3"), Some("live")), "--bg: at once");
    let full = s.json(&["run", "sh", "-c", "echo json"]);
    assert_eq!(
        (full["wait"]["exit_code"].as_i64(), full["output"].as_str().map(str::trim)),
        (Some(0), Some("json")),
        "{full}"
    );
}

/// The whole way to the program: its words and its config, for a person's session and a child's, then
/// in a core that was itself started inside the child's terminal.
#[test]
fn opencode_starts_with_its_task_and_the_text_for_its_place() {
    use h0x_core::session_hook::{CHILD_SESSIONS_HINT, SESSIONS_HINT};
    use std::os::unix::fs::PermissionsExt;
    let mut s = Session::new();
    let root = s.root.clone();
    let bin = root.join("fake-bin");
    std::fs::create_dir(&bin).unwrap();
    let fake = format!(
        "#!/bin/sh\nout={}/$H0X_TERMINAL_ID\nprintf '[%s]' \"$@\" > $out.args\n\
         printf %s \"${{OPENCODE_CONFIG_CONTENT-unset}}\" > $out.config\n: > $out.done\nsleep 100\n",
        root.display()
    );
    std::fs::write(bin.join("opencode"), fake).unwrap();
    std::fs::set_permissions(bin.join("opencode"), std::fs::Permissions::from_mode(0o755)).unwrap();
    s.env.push(("PATH".into(), format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())));
    let config = |t: &str| {
        wait_until("opencode", || root.join(format!("{t}.done")).exists());
        assert_eq!(std::fs::read_to_string(root.join(format!("{t}.args"))).unwrap(), "[--prompt][fix the typo]");
        std::fs::read_to_string(root.join(format!("{t}.config"))).unwrap()
    };
    let told = |t: &str| {
        let value: serde_json::Value = serde_json::from_str(&config(t)).unwrap();
        std::fs::read_to_string(value["instructions"][0].as_str().unwrap()).unwrap()
    };
    let top = run(&s, &["opencode", "fix the typo"]);
    let child = run(&s, &["--parent", &top, "opencode", "fix the typo"]);
    assert_eq!((told(&top).as_str(), told(&child).as_str()), (SESSIONS_HINT, CHILD_SESSIONS_HINT));
    let mode = std::fs::metadata(root.join("state/h0x-core/test")).unwrap().permissions().mode();
    assert_eq!(mode & 0o077, 0, "no other user reaches the files");

    for (env, want) in [
        (serde_json::json!({"OPENCODE_CONFIG_CONTENT": "{ \"theme\": \"é\" }"}), "{ \"theme\": \"é\" }"),
        (serde_json::json!({"H0X_SESSIONS_HINT": "0"}), "unset"),
    ] {
        let params = serde_json::json!({"argv": ["opencode", "fix the typo"], "env": env});
        let started = s.connect().call(1, "terminal.run", params);
        assert_eq!(config(started["result"]["address"].as_str().unwrap_or_else(|| panic!("{started}"))), want);
    }

    let inherited = config(&child);
    s.json(&["server", "stop"]);
    s.env.push(("OPENCODE_CONFIG_CONTENT".into(), inherited));
    let again = run(&s, &["opencode", "fix the typo"]);
    assert_eq!(told(&again), SESSIONS_HINT, "a person's session, whatever the core inherited");
}

#[test]
fn a_run_from_the_third_level_down_is_refused_and_starts_nothing() {
    let s = Session::new();
    let dir = s.root.join("config/h0x-core/templates");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("helper.md"), "---\ncommand: sleep 100\n---\n").unwrap();
    let from = |t: &str, args: &[&str]| {
        s.cmd().env("H0X_TERMINAL_ID", t).args(["--json", "run", "--bg"]).args(args).output().unwrap()
    };
    let mut last = run(&s, &["sleep", "100"]);
    for level in 1..=3 {
        let out = from(&last, &["sleep", "100"]);
        assert!(out.status.success(), "level {level}: {}", String::from_utf8_lossy(&out.stderr));
        let started: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(started["parent"], last.as_str(), "level {level}");
        last = started["address"].as_str().unwrap().to_owned();
    }
    for args in [&["sleep", "100"][..], &["helper"], &["--no-parent", "sleep", "100"], &["echo a; echo b"]] {
        let out = from(&last, args);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains("3 levels below"), "{args:?}: {said}");
    }
    assert_eq!(s.json(&["ls"])["terminals"].as_array().unwrap().len(), 4);
    assert_eq!(get(&s, &run(&s, &["sleep", "100"]))["state"], "live", "a person's shell still starts one");
}

/// Nothing of a removed terminal: not in the list, no saved screen, no folder for its files.
fn nothing_left(s: &Session, but: &[&str]) {
    let all = s.json(&["ls", "--all"]);
    let listed: Vec<&str> =
        all["terminals"].as_array().unwrap().iter().map(|t| t["address"].as_str().unwrap()).collect();
    assert_eq!(listed, but);
    for dir in ["screens", "files"] {
        let Ok(kept) = std::fs::read_dir(s.root.join("state/h0x-core/test").join(dir)) else { continue };
        let kept: Vec<_> = kept.map(|e| e.unwrap().file_name()).collect();
        assert!(kept.is_empty(), "{dir}: {kept:?}");
    }
}

#[test]
fn rm_changes_neither_the_output_nor_the_exit_code_and_leaves_nothing() {
    let (plain, rm) = (Session::new(), Session::new());
    let parent = run(&plain, &["sleep", "100"]);
    assert_eq!(run(&rm, &["sleep", "100"]), parent);
    // What h0x-core itself says may name the terminal, or where the rest of the output is.
    let shown = |(code, out): (i32, String)| {
        let own = |l: &&str| !l.starts_with("[h0x-core] earlier output cut");
        (code, out.lines().filter(own).map(str::to_owned).collect::<Vec<_>>())
    };
    for (body, code, last) in [
        ("true", 0, ""),
        ("echo one; echo two", 0, "two"),
        ("echo wrong >&2; exit 3", 3, "wrong"),
        ("no-such-command-h0x", 127, "not found"),
        ("echo cut; kill -9 $$", 137, "cut"),
        ("i=0; while [ $i -lt 3000 ]; do i=$((i+1)); echo line $i; done", 0, "line 3000"),
        ("awk 'BEGIN{for(i=1;i<=1000;i++) printf \"%0180d\\n\", i}'", 0, "0001000"),
    ] {
        for caller in [None, Some(&parent)] {
            let go = |s: &Session, extra: &[&str]| {
                let mut cmd = s.cmd();
                cmd.envs(caller.map(|p| ("H0X_TERMINAL_ID", p)));
                let out = cmd.arg("run").args(extra).args(["sh", "-c", body]).output().unwrap();
                shown((out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned()))
            };
            let (want, got) = (go(&plain, &[]), go(&rm, &["--rm"]));
            assert_eq!(got, want, "{body}, caller: {caller:?}");
            assert_eq!(got.0, code, "{body}");
            assert!(got.1.iter().any(|l| l.contains(last)), "{body}: {got:?}");
            nothing_left(&rm, &[&parent]);
        }
    }
    // A program that cannot be started at all, and a client that names no caller.
    let unknown = ["no-such-program-h0x", "x"];
    let failed = core(&rm, &[&["run", "--rm"][..], &unknown].concat());
    assert_eq!(failed.0, core(&plain, &[&["run"][..], &unknown].concat()).0);
    assert_ne!(failed.0, 0);
    let params = serde_json::json!({"argv": ["sh", "-c", "echo raw; exit 9"], "rm": true, "wait": true});
    let reply = rm.connect().call(1, "terminal.run", params);
    assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), "raw", "{reply}");
    assert_eq!(reply["result"]["wait"]["exit_code"], 9, "{reply}");
    // In the background nobody waits: gone as soon as it ends.
    let bg = rm.json(&["run", "--rm", "--bg", "true"])["address"].as_str().unwrap().to_owned();
    wait_until("the background one gone", || rm.core(&["get", &bg]).status.code() == Some(3));
    nothing_left(&rm, &[&parent]);
}

#[test]
fn an_rm_terminal_goes_in_the_end_however_its_run_was_left() {
    let s = Session::new();
    let file = s.root.join("file");
    std::fs::write(&file, "x").unwrap();
    s.json(&["server", "start"]);
    for left in ["read", "killed", "timed out", "restarted"] {
        let go = left.replace(' ', "-");
        let body = script(&s, &format!("w {go}; echo end; exit 4"));
        let mut cmd = s.cmd();
        cmd.args(["run", "--rm", "--timeout", if left == "timed out" { "1" } else { "20" }, "sh", "-c", &body]);
        cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        let mut caller = cmd.spawn().unwrap();
        let live = || s.json(&["ls"])["terminals"][0]["address"].as_str().map(str::to_owned);
        wait_until("it runs", || live().is_some());
        let t = live().unwrap();
        s.json(&["put", &t, file.to_str().unwrap()]);
        match left {
            "killed" => caller.kill().unwrap(),
            "restarted" => assert!(s.core(&["server", "restart"]).status.success()),
            "timed out" => assert_eq!(caller.wait().unwrap().code(), Some(124)),
            _ => {}
        }
        if left != "read" {
            caller.wait().unwrap();
            assert_eq!(live().as_ref(), Some(&t), "{left}: it still runs");
        }
        touch(&s, &go);
        if left == "read" {
            let out = caller.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(4));
            assert!(String::from_utf8_lossy(&out.stdout).starts_with("end"), "{out:?}");
        }
        wait_until(left, || s.core(&["get", &t]).status.code() == Some(3));
        nothing_left(&s, &[]);
    }
}

#[test]
fn a_background_task_asks_for_a_report_only_to_a_live_session_here_that_reported() {
    use serde_json::{Value, json};
    use std::os::unix::fs::PermissionsExt;
    let mut s = Session::new();
    let root = s.root.clone();
    let bin = root.join("fake-bin");
    std::fs::create_dir(&bin).unwrap();
    let fake = format!(
        "#!/bin/sh\nout={}/$H0X_TERMINAL_ID\nprintf '[%s]' \"$@\" > $out\n: > $out.done\nsleep 100\n",
        root.display()
    );
    for agent in ["claude", "codex", "opencode", "gemini", "agy"] {
        std::fs::write(bin.join(agent), &fake).unwrap();
        std::fs::set_permissions(bin.join(agent), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    s.env.push(("PATH".into(), format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())));
    let templates = root.join("config/h0x-core/templates");
    std::fs::create_dir_all(&templates).unwrap();
    std::fs::write(templates.join("helper.md"), "---\ncommand: claude 'fix the typo'\n---\n").unwrap();

    let quiet = run(&s, &["sleep", "100"]);
    let ended = run(&s, &["sh", "-c", &script(&s, "r state=idle; w end")]);
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; sleep 100")]);
    wait_until("the parent reports", || get(&s, &parent)["reported"] == true);
    wait_until("the other one reports", || get(&s, &ended)["reported"] == true);
    touch(&s, "end");
    wait_until("the other one ends", || get(&s, &ended)["state"] == "finished");
    assert_eq!(get(&s, &ended)["reported"], true);

    let asked = format!(
        "fix the typo When done or stuck, send one report with h0x-core send {parent} 'MESSAGE'. Its first line is DONE: \
         or BLOCKED: plus one sentence. Then short lines: files, commit or branch, checks run and results, what is open \
         or needed to go on. Put long text in a file and send its path."
    );
    for (agent, flag) in
        [("claude", ""), ("codex", ""), ("opencode", "[--prompt]"), ("gemini", "[-i]"), ("agy", "[-i]")]
    {
        let t = run(&s, &["--parent", &parent, "--name", agent, agent, "fix the typo"]);
        wait_until(agent, || root.join(format!("{t}.done")).exists());
        // Core's own options for Claude and Codex come before the task.
        let got = std::fs::read_to_string(root.join(&t)).unwrap();
        assert!(got.ends_with(&format!("{flag}[{asked}]")), "{agent}: {got}");
        assert_eq!(got.matches("fix the typo").count(), 1, "{agent}: {got}");
        assert_eq!(got.matches("send one report").count(), 1, "{agent}: {got}");
        let argv =
            if flag.is_empty() { json!([agent, asked]) } else { json!([agent, &flag[1..flag.len() - 1], asked]) };
        assert_eq!(get(&s, &t)["argv"], argv);
    }

    let mut api = s.connect();
    let mut start = |params: Value| -> Value {
        let reply = api.call(1, "terminal.run", params);
        get(&s, reply["result"]["address"].as_str().unwrap_or_else(|| panic!("{reply}")))
    };
    let argv = json!(["claude", "fix the typo"]);
    let started = start(json!({"argv": argv, "caller": parent}));
    assert_eq!((&started["parent"], &started["argv"]), (&json!(parent), &json!(["claude", asked])));
    for params in [
        json!({"argv": argv}),
        json!({"argv": argv, "caller": "ppid:42"}),
        json!({"argv": argv, "caller": parent, "no_parent": true}),
        json!({"argv": argv, "caller": quiet}),
        json!({"argv": argv, "caller": ended}),
        json!({"argv": argv, "caller": format!("desktop/{parent}")}),
        json!({"argv": argv, "caller": parent, "wait": true, "timeout": 1}),
    ] {
        assert_eq!(start(params.clone())["argv"], argv, "{params}");
    }
    let from_template = get(&s, &run(&s, &["--parent", &parent, "helper"]));
    assert_eq!(from_template["argv"], json!(["sh", "-c", "claude 'fix the typo'"]));
    std::fs::write(root.join("config/h0x-core/config.toml"), "notes = false\n").unwrap();
    assert_eq!(start(json!({"argv": argv, "caller": parent}))["argv"], argv, "notes = false");
}

/// A lease on the program's file makes the system hold its start, as a dead network drive does.
#[cfg(target_os = "linux")]
#[test]
fn a_program_that_does_not_get_started_leaves_the_other_terminals_answering() {
    use std::os::fd::AsRawFd;
    let s = Session::new();
    let other = run(&s, &["cat"]);
    let slow = executable(&s, "#!/bin/sh\nexec sleep 100\n");
    let lease = std::fs::File::open(&slow).unwrap();
    // The system says with SIGIO that somebody wants the file, which would end this process.
    unsafe { libc::signal(libc::SIGIO, libc::SIG_IGN) };
    wait_until("the lease on the program", || unsafe {
        libc::fcntl(lease.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK) == 0
    });
    let mut start = s.cmd().args(["run", "--bg", &slow]).stdout(std::process::Stdio::null()).spawn().unwrap();
    wait_until("the start is asked for", || s.core(&["--json", "get", "t2"]).status.success());
    std::thread::sleep(std::time::Duration::from_millis(300));
    s.json(&["send", &other, "still-here"]);
    wait_until_for("the other one answers", std::time::Duration::from_secs(3), || {
        text(&s, &other).contains("still-here")
    });
    assert!(start.try_wait().unwrap().is_none(), "it was held all the time");
    drop(lease);
    assert!(start.wait().unwrap().success());
    assert_eq!(get(&s, "t2")["state"], "live");
}
