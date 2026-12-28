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
