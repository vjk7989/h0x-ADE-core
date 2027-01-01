#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::Viewer;
use common::*;
use serde_json::{Value, json};

/// A local core with `rohan` added (reconnects within 200 ms in tests).
fn with_rohan() -> (Session, Session) {
    with_rohan_env(&[])
}

fn with_rohan_env(env: &[(&str, &str)]) -> (Session, Session) {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.push(("H0X_CORE_RECONNECT_MS".into(), "200".into()));
    s.env.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    s.json(&["machine", "add", "rohan"]);
    (rohan, s)
}

/// A direct connection process whose PID lets a test cut the transport itself.
fn recording_ssh(local: &Session, remote: &Session) -> (String, std::path::PathBuf) {
    let ssh = local.root.join("record-ssh");
    let line_pid = local.root.join("line-pid");
    let r = remote.root.display();
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\necho $$ > {}\nexec env -i HOME={r} PATH=/usr/bin:/bin H0X_CORE_SESSION=test \\
         XDG_RUNTIME_DIR={r}/run XDG_STATE_HOME={r}/state XDG_CONFIG_HOME={r}/config {BIN} connect\n",
            line_pid.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (ssh.display().to_string(), line_pid)
}

#[test]
fn remote_sends_outlive_a_draft_but_not_a_lost_or_frozen_line() {
    use std::time::{Duration, Instant};
    let mut rohan = Session::new();
    rohan.env.extend(
        [("H0X_CORE_QUIET_MS", "0"), ("H0X_CORE_DRAFT_MS", "1600"), ("H0X_CORE_HEARTBEAT_MS", "100")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let pid = rohan.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, &rohan);
    s.env.push(("H0X_CORE_SSH".into(), ssh));
    s.env.extend(
        [("H0X_CORE_RECONNECT_MS", "200"), ("H0X_CORE_HEARTBEAT_MS", "100")].map(|(k, v)| (k.into(), v.into())),
    );
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 0.5\n").unwrap();
    s.json(&["machine", "add", "rohan"]);
    let t = run(&rohan, &["sh", "-c", BYTES]);
    let mut person = Viewer::attach(&rohan, &t, 80, 24, json!({}));
    let remote = format!("rohan/{t}");
    person.typed(b"draft");
    let start = Instant::now();
    s.json(&["send", &remote, "x"]);
    assert!(start.elapsed() >= Duration::from_millis(1500), "did not wait for the draft");
    person.typed(b"draft");
    let mut caller = s.cmd().args(["send", &remote, "^cancelled"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(caller.try_wait().unwrap().is_none());
    caller.kill().unwrap();
    caller.wait().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    person.typed(b"\r");
    std::thread::sleep(Duration::from_millis(400));
    assert!(!text(&rohan, &t).contains("5e"), "killed forward caller still typed");

    for failure in ["removed", "killed", "frozen"] {
        person.typed(b"draft");
        let sender = {
            let mut cmd = s.cmd();
            cmd.args(["send", &remote, "y"]);
            std::thread::spawn(move || cmd.output().unwrap())
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!sender.is_finished());
        let start = Instant::now();
        match failure {
            "frozen" => {
                unsafe { libc::kill(pid, libc::SIGSTOP) };
            }
            "killed" => {
                let line: i32 = std::fs::read_to_string(&line_pid).unwrap().trim().parse().unwrap();
                assert_eq!(unsafe { libc::kill(line, libc::SIGKILL) }, 0);
            }
            _ => {
                s.json(&["machine", "rm", "rohan"]);
            }
        }
        let result = sender.join().unwrap();
        if failure == "frozen" {
            unsafe { libc::kill(pid, libc::SIGCONT) };
        }
        assert!(!result.status.success());
        let err = String::from_utf8_lossy(&result.stderr);
        assert!(err.contains("lost the line"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3), "hung on a dead line: {:?}", start.elapsed());
        eprintln!("{failure}: caller failed after {:?}: {err}", start.elapsed());
        if failure == "removed" {
            s.json(&["machine", "add", "rohan"]);
        }
        wait_until("reconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
        std::thread::sleep(Duration::from_millis(100));
        person.typed(b"\r");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!text(&rohan, &t).contains("79"), "{failure}: abandoned send typed y");
    }
}

#[test]
fn a_reverse_send_waits_for_a_draft_but_bounds_a_stuck_peer() {
    use std::time::{Duration, Instant};
    let mut rohan = Session::new();
    rohan.env.extend(
        [
            ("H0X_CORE_DRAFT_MS", "1200"),
            ("H0X_CORE_QUIET_MS", "0"),
            ("H0X_CORE_STARTED_MS", "0"),
            ("H0X_CORE_HEARTBEAT_MS", "100"),
        ]
        .map(|(k, v)| (k.into(), v.into())),
    );
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, &rohan);
    s.env.push(("H0X_CORE_SSH".into(), ssh));
    s.env.extend(
        [("H0X_CORE_DRAFT_MS", "2500"), ("H0X_CORE_QUIET_MS", "0"), ("H0X_CORE_STARTED_MS", "0")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let config = rohan.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 0.5\n").unwrap();
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);
    let (parent, _) = parent_with_child_on_rohan(&s, &script(&rohan, "r state=working; sleep 100"));
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    let mut person = Viewer::attach(&s, &parent, 80, 24, json!({}));
    person.typed(b"draft");
    let start = Instant::now();
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("H0X_TERMINAL_ID", "t1").args(["send", &parent_there, "reverse"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(1100));
    assert!(!sender.is_finished());
    person.typed(b"\r");
    let out = sender.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(start.elapsed() >= Duration::from_millis(1100));
    person.typed(b"draft before disconnect");
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("H0X_TERMINAL_ID", "t1").args(["send", &parent_there, "disconnected"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(200));
    let start = Instant::now();
    let line: i32 = std::fs::read_to_string(line_pid).unwrap().trim().parse().unwrap();
    assert_eq!(unsafe { libc::kill(line, libc::SIGKILL) }, 0);
    let out = sender.join().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("lost the line"));
    assert!(start.elapsed() < Duration::from_secs(2));
    eprintln!("reverse disconnected: caller failed after {:?}", start.elapsed());
    wait_until("reconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    person.typed(b"another draft");
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("H0X_TERMINAL_ID", "t1").args(["send", &parent_there, "held"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(200));
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let start = Instant::now();
    let out = sender.join().unwrap();
    unsafe { libc::kill(pid, libc::SIGCONT) };
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("didn't answer within"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(3), "stuck peer held the send: {:?}", start.elapsed());
    eprintln!("reverse frozen: caller failed after {:?}: {err}", start.elapsed());
    std::thread::sleep(Duration::from_millis(100));
    person.typed(b"\r");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!text(&s, &parent).contains("held"), "timed-out reverse send was typed");
}

#[test]
fn a_frozen_machine_never_freezes_hc() {
    // rohan answers heartbeats every 200 ms; here, 2 s is all a machine gets.
    let mut rohan = Session::new();
    rohan.env.push(("H0X_CORE_HEARTBEAT_MS".into(), "200".into()));
    let pid = rohan.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.extend(
        [("H0X_CORE_RECONNECT_MS", "200"), ("H0X_CORE_HEARTBEAT_MS", "200")].map(|(k, v)| (k.into(), v.into())),
    );
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 2\n").unwrap();
    s.json(&["machine", "add", "rohan"]);
    let state = |s: &Session| s.json(&["machine", "ls"])["machines"][0]["state"].clone();
    wait_until("connected", || state(&s) == "connected");

    unsafe { libc::kill(pid, libc::SIGSTOP) }; // alive, connected, answering nothing
    let started = std::time::Instant::now();
    // Not a wait: that one rides out the lost line until its own timeout.
    let (_, err) = s.err(&["run", "--bg", "--on", "rohan", "true"]);
    let took = started.elapsed();
    let thawed = || unsafe { libc::kill(pid, libc::SIGCONT) };
    if took > std::time::Duration::from_secs(6) {
        thawed();
        panic!("a call to a frozen machine took {took:?}: {err}");
    }
    assert_eq!(err["error"]["kind"], "unavailable", "{err}");
    let quiet = std::time::Instant::now();
    while state(&s) == "connected" && quiet.elapsed() < std::time::Duration::from_secs(8) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let after = state(&s);
    // Redialing a frozen machine doesn't hold calls past their deadline either.
    let started = std::time::Instant::now();
    let (_, err) = s.err(&["run", "--bg", "--on", "rohan", "true"]);
    let took = started.elapsed();
    thawed();
    assert_ne!(after, "connected", "a silent line is given up");
    assert!(took < std::time::Duration::from_secs(6), "a call while it redials took {took:?}: {err}");
    wait_until("back once it answers again", || state(&s) == "connected");
}

#[test]
fn a_big_answer_on_a_slow_link_is_not_mistaken_for_a_frozen_machine() {
    let mut rohan = Session::new();
    rohan.env.push(("H0X_CORE_HEARTBEAT_MS".into(), "200".into()));
    let mut s = Session::new();
    let (var, fake) = fake_ssh(&s, &[("rohan", &rohan)]);
    // Everything rohan sends comes at ~320 KB/s; 0.7 s of silence is all a machine gets.
    let slow = s.root.join("slow-ssh");
    let throttle = "import sys, time\nwhile b := sys.stdin.buffer.read1(32768):\n    sys.stdout.buffer.write(b); sys.stdout.buffer.flush(); time.sleep(0.1)";
    std::fs::write(&slow, format!("#!/bin/sh\n{fake} \"$@\" | python3 -c '{throttle}'\n")).unwrap();
    std::fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push((var, slow.display().to_string()));
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 0.5\n").unwrap();
    s.env.push(("H0X_CORE_HEARTBEAT_MS".into(), "200".into()));
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);

    std::thread::sleep(std::time::Duration::from_secs(1)); // idle, heartbeats keep it up
    let r = s.json(&["exec", "--on", "rohan", "head", "-c", "750000", "/dev/zero"]);
    assert_eq!(r["stdout"].as_str().unwrap().len(), 1_000_000, "took ~3 s to arrive, still flowing");
}

fn addresses(list: &Value) -> Vec<String> {
    list["terminals"].as_array().unwrap().iter().map(|t| t["address"].as_str().unwrap().to_string()).collect()
}

#[test]
fn two_machines_that_added_each_other_list_at_once() {
    let (mut rohan, mut s) = (Session::new(), Session::new()); // s stops first: it would dial rohan back up
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    rohan.env.push(fake_ssh(&rohan, &[("desk", &s)]));
    // Each core started with its own way to the other.
    let (here, there) = (run(&s, &["sleep", "100"]), run(&rohan, &["sleep", "100"]));
    s.json(&["machine", "add", "rohan"]);
    rohan.json(&["machine", "add", "desk"]);
    let wants = [[format!("rohan/{there}"), here.clone()], [format!("desk/{here}"), there]];
    for (s, want) in [&s, &rohan].into_iter().zip(wants) {
        let started = std::time::Instant::now();
        let list = s.json(&["ls"]);
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "took {:?}", started.elapsed());
        let mut got = addresses(&list);
        got.sort();
        assert_eq!(got, want, "each lists its own and the other's, nothing relayed back");
    }
    rohan.json(&["machine", "rm", "desk"]); // else it dials a stopped desk back up
}

#[test]
fn two_machines_that_added_each_other_never_echo_events_back() {
    let (mut rohan, mut s) = (Session::new(), Session::new()); // s stops first: it would dial rohan back up
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    rohan.env.push(fake_ssh(&rohan, &[("desk", &s)]));
    run(&s, &["sleep", "100"]);
    run(&rohan, &["sleep", "100"]);
    s.json(&["machine", "add", "rohan"]);
    rohan.json(&["machine", "add", "desk"]);
    wait_until("both connected", || {
        [&s, &rohan].iter().all(|s| s.json(&["machine", "ls"])["machines"][0]["state"] == "connected")
    });
    let mut c = s.connect();
    c.call(1, "events.subscribe", json!({}));
    // A plain subscription only receives events; make changes on a separate connection.
    s.connect().call(2, "doc.set", json!({"name": "app", "value": 1, "version": 0}));
    // Two sleeping terminals and one document change: a handful of events, not a storm.
    c.reader.get_ref().set_read_timeout(Some(std::time::Duration::from_millis(100))).unwrap();
    let (started, mut events) = (std::time::Instant::now(), 0);
    while started.elapsed() < std::time::Duration::from_secs(2) {
        let mut line = String::new();
        events += usize::from(std::io::BufRead::read_line(&mut c.reader, &mut line).is_ok_and(|n| n > 0));
    }
    assert!(events < 20, "{events} events in 2 s");
    rohan.json(&["machine", "rm", "desk"]); // else it dials a stopped desk back up
}

#[test]
fn terminals_on_another_machine_work_like_local_ones() {
    let (rohan, s) = with_rohan_env(&[("H0X_CORE_TEST_SSH_DELAY", "0.4")]); // a login as slow as a real one
    let local = run(&s, &["sh", "-c", "sleep 100"]);
    let t = run(&s, &["--on", "rohan", "--name", "echo", "sh", "-c", "pwd; while read l; do echo got-$l; done"]);
    assert_eq!(t, "rohan/t1");
    assert_eq!(addresses(&rohan.json(&["ls"])), ["t1"], "on rohan it is its own");
    assert_eq!(addresses(&s.json(&["ls"])), [local.as_str(), "rohan/t1"]);

    wait_until("its output", || text(&s, &t).contains(&rohan.root.display().to_string()));
    s.json(&["send", "rohan/echo", "hello"]);
    wait_until("the reply", || text(&s, "rohan/echo").contains("got-hello"));
    assert_eq!(get(&s, &t)["name"], "echo");

    let done = run(&s, &["--on", "rohan", "sh", "-c", "sleep 0.3; exit 3"]);
    let w = s.json(&["wait", &done]);
    assert_eq!((w["terminal"].as_str(), w["exit_code"].as_i64()), (Some(done.as_str()), Some(3)), "{w}");
    // A restart there closes the line; a call right then waits for the redial.
    rohan.core(&["server", "restart"]);
    assert!(text(&s, &t).contains("got-hello"), "no 'unreachable' in between");
    assert_eq!(s.json(&["kill", &t])["state"], "finished");
    s.json(&["rm", &t]);
    assert_eq!(s.err(&["--json", "read", "nope/t1"]).1["error"]["kind"], "machine_unknown");
}

/// A local agent (it reports status; what is typed into it shows on its
/// screen) that starts `child` on rohan; returns both addresses.
fn parent_with_child_on_rohan(s: &Session, child: &str) -> (String, String) {
    let parent = run(s, &["sh", "-c", &script(s, "r state=idle; cat")]);
    wait_until("the parent reports", || get(s, &parent)["reported"] == true);
    let out = s
        .cmd()
        .env("H0X_TERMINAL_ID", &parent)
        .args(["--json", "run", "--bg", "--on", "rohan", "sh", "-c", child])
        .output()
        .unwrap();
    let started: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(started["parent"], parent.as_str(), "{started}");
    (parent, started["address"].as_str().unwrap().into())
}

#[test]
fn a_first_foreground_remote_child_can_reach_only_its_parent() {
    let (rohan, s) = with_rohan();
    let parent = run(&s, &["sleep", "100"]);
    let unrelated = run(&s, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    let probe = format!("{BIN} --json get {core_id}/{parent}");
    let out = s
        .cmd()
        .env("H0X_TERMINAL_ID", &parent)
        .args(["--json", "run", "--on", "rohan", "--no-notify", "sh", "-c", &probe])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["wait"]["exit_code"], 0, "{result}");
    assert!(result["output"].as_str().unwrap().contains("\"state\":\"live\""), "{result}");
    let (_, denied) = rohan.err(&["--json", "get", &format!("{core_id}/{unrelated}")]);
    assert_eq!(denied["error"]["kind"], "denied", "{denied}");
}

#[test]
fn failed_or_detached_remote_runs_do_not_grant_access_to_the_caller() {
    let (rohan, s) = with_rohan();
    let remote_parent = run(&rohan, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    for args in [
        vec!["--no-parent", "true"],
        vec!["--parent", &remote_parent, "true"],
        vec!["missing-program-for-callback-test"],
    ] {
        let parent = run(&s, &["sleep", "100"]);
        let out = s
            .cmd()
            .env("H0X_TERMINAL_ID", &parent)
            .args(["--json", "run", "--on", "rohan", "--no-notify"])
            .args(&args)
            .output()
            .unwrap();
        if args.len() == 1 {
            assert!(!out.status.success());
            let error: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(error["error"]["kind"], "spawn_failed", "{error}");
        } else {
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let result: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                result["parent"],
                if args[0] == "--parent" { json!(format!("rohan/{remote_parent}")) } else { Value::Null },
                "{result}"
            );
        }
        let (_, denied) = rohan.err(&["--json", "get", &format!("{core_id}/{parent}")]);
        assert_eq!(denied["error"]["kind"], "denied", "{denied}");
    }
}

#[test]
fn a_failed_remote_launch_preserves_a_concurrent_and_then_established_grant() {
    let (rohan, s) = with_rohan();
    let parent = run(&s, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    let address = format!("{core_id}/{parent}");
    let probe = script(&rohan, &format!("w release; {BIN} --json get {address}"));
    let mut command = s.cmd();
    command.env("H0X_TERMINAL_ID", &parent).args(["--json", "run", "--on", "rohan", "--no-notify", "sh", "-c", &probe]);
    let foreground = std::thread::spawn(move || command.output().unwrap());
    wait_until("remote child started", || !addresses(&rohan.json(&["ls"])).is_empty());
    for pending in [true, false] {
        let failed = s
            .cmd()
            .env("H0X_TERMINAL_ID", &parent)
            .args(["--json", "run", "--on", "rohan", "missing-program-for-callback-test"])
            .output()
            .unwrap();
        assert!(!failed.status.success());
        assert_eq!(rohan.json(&["get", &address])["state"], "live");
        if pending {
            touch(&rohan, "release");
            wait_until("foreground run completes", || foreground.is_finished());
        }
    }
    let out = foreground.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["wait"]["exit_code"], 0, "{result}");
}

#[test]
fn a_child_on_another_machine_reports_back_to_its_parent() {
    let (rohan, s) = with_rohan_env(&[("H0X_CORE_QUIET_MS", "0")]);
    let (parent, child) = parent_with_child_on_rohan(&s, &script(&s, "r state=working; w go; exit 3"));
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    assert!(parent_there.ends_with(&format!("/{parent}")), "{parent_there}");

    let said = rohan.cmd().env("H0X_TERMINAL_ID", "t1").args(["send", &parent_there, "hi-parent"]).output().unwrap();
    assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stderr));
    wait_until("the child's message", || text(&s, &parent).contains(&format!("<h0x from=\"{child}\">hi-parent</h0x>")));

    let other = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    let prefix = parent_there.split('/').next().unwrap();
    let (_, refused) = rohan.err(&["--json", "send", &format!("{prefix}/{other}"), "x"]);
    assert_eq!(refused["error"]["kind"], "denied", "only its parents: {refused}");

    touch(&s, "go");
    wait_until("the exit note", || {
        let machine = child.split('/').next().unwrap();
        text(&s, &parent)
            .contains(&format!("<h0x from=\"{machine}\">{child} exited (exit 3). Read: h0x-core read {child}</h0x>"))
    });
}

#[test]
fn a_send_from_a_plain_shell_on_another_machine_stays_tagged_as_from_afar() {
    let (_rohan, s) = with_rohan();
    let agent = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("the agent reports", || get(&s, &agent)["reported"] == true);
    s.json(&["send", &agent, "hello-plain"]);
    wait_until("the text", || text(&s, &agent).contains("hello-plain"));
    // Deviates from upstream (untagged) on purpose: remote text must never look local.
    let seen = text(&s, &agent);
    assert!(
        seen.contains("<h0x from=\"") && seen.contains("/ppid:"),
        "a shell there is still a machine's sender: {seen}"
    );
}

#[test]
fn a_remote_templates_readiness_wait_leaves_its_child_able_to_report_back() {
    let mut rohan = Session::new();
    rohan.env.extend(
        [
            ("H0X_CORE_READY_MS", "1500"),
            ("H0X_CORE_STARTED_MS", "100"),
            ("H0X_CORE_QUIET_MS", "0"),
            ("H0X_CORE_HEARTBEAT_MS", "100"),
        ]
        .map(|(k, v)| (k.into(), v.into())),
    );
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.extend(
        [("H0X_CORE_READY_MS", "1500"), ("H0X_CORE_QUIET_MS", "0"), ("H0X_CORE_HEARTBEAT_MS", "100")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 0.5\n").unwrap();
    let templates = rohan.root.join("config/h0x-core/templates");
    std::fs::create_dir_all(&templates).unwrap();
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("parent reported", || get(&s, &parent)["reported"] == true);

    for (name, command, sent) in [
        ("mute", "stty -echo; cat", false),
        ("slow", "stty -echo; sleep 1; printf \"\\033]7501;state=idle\\033\\\\\"; cat", true),
    ] {
        std::fs::write(templates.join(format!("{name}.md")), format!("---\ncommand: sh -c '{command}'\n---\nhello\n"))
            .unwrap();
        let out = s
            .cmd()
            .env("H0X_TERMINAL_ID", &parent)
            .args(["--json", "run", "--bg", "--on", "rohan", name, "task"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let started: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(started["first_message"]["sent"], sent, "{started}");
        if !sent {
            assert!(started["first_message"]["reason"].as_str().unwrap().contains("never reported"), "{started}");
        }
        let child = started["address"].as_str().unwrap();
        let local = child.strip_prefix("rohan/").unwrap();
        let parent_there = get(&rohan, local)["parent"].as_str().unwrap().to_string();
        let said = rohan.cmd().env("H0X_TERMINAL_ID", local).args(["send", &parent_there, name]).output().unwrap();
        assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stderr));
        wait_until("child reports back", || text(&s, &parent).contains(&format!("<h0x from=\"{child}\">{name}</h0x>")));
    }
}

#[test]
fn waiting_on_children_counts_the_ones_on_other_machines() {
    let (_rohan, s) = with_rohan();
    let (parent, child) = parent_with_child_on_rohan(&s, &script(&s, "r state=working; w go; r state=idle; sleep 100"));
    let wait = |mode: &str, timeout: &str| {
        let out = s
            .cmd()
            .env("H0X_TERMINAL_ID", &parent)
            .args(["--json", "wait", "--children", mode, "--timeout", timeout])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
    };
    let still = wait("all", "0.5");
    assert_eq!((&still["ended"], &still["children"][0]["terminal"]), (&json!(false), &json!(child)), "{still}");

    touch(&s, "go");
    let any = wait("any", "10");
    assert_eq!(
        (&any["ended"], &any["terminal"], &any["children"][0]["terminal"]),
        (&json!(true), &json!(parent), &json!(child)),
        "{any}"
    );
    let all = wait("all", "10");
    assert_eq!((&all["ended"], &all["children"][0]["status"]), (&json!(true), &json!("idle")), "{all}");
}

#[test]
fn any_waits_for_a_busy_child_on_another_machine_until_news_or_a_message() {
    let (_rohan, s) = with_rohan();
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=working; cat")]);
    wait_until("the parent works", || get(&s, &parent)["status"]["state"] == "working");
    let inside = |args: &[&str]| {
        let out = s.cmd().env("H0X_TERMINAL_ID", &parent).arg("--json").args(args).output().unwrap();
        serde_json::from_slice::<Value>(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
    };
    let [first, second] = ["go-1", "go-2"].map(|go| {
        let body = script(&s, &format!("r state=working; w {go}; r state=done; sleep 100"));
        let child = inside(&["run", "--bg", "--on", "rohan", "sh", "-c", &body]);
        child["address"].as_str().unwrap().to_string()
    });
    for child in [&first, &second] {
        wait_until("the child works", || get(&s, child)["status"]["state"] == "working");
    }
    let any = |timeout: &str| inside(&["wait", "--children", "any", "--timeout", timeout]);

    let r = any("0.5");
    assert_eq!((&r["ended"], &r["reason"]), (&json!(false), &json!("timeout")), "{r}");
    // The message ends the wait here; the one on rohan must stop too, or it takes the news below.
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| any("20"));
        std::thread::sleep(std::time::Duration::from_millis(300));
        s.json(&["send", &parent, "look here"]);
        assert_eq!(waiting.join().unwrap()["reason"], "message");
    });
    for (go, child) in [("go-1", &first), ("go-2", &second)] {
        touch(&s, go);
        wait_until("the child is done", || get(&s, child)["status"]["state"] == "done");
        let r = any("10");
        let told: Vec<&Value> = r["children"].as_array().unwrap().iter().map(|c| &c["terminal"]).collect();
        assert_eq!((&r["reason"], json!(told)), (&json!("children"), json!([child])), "each once: {r}");
    }
    let r = any("10");
    assert_eq!((&r["ended"], &r["reason"], &r["children"]), (&json!(true), &json!("children"), &json!([])), "{r}");
}

#[test]
fn a_child_ends_with_its_parent_on_another_machine_too() {
    let (rohan, s) = with_rohan();
    // `--rm`: the parent is forgotten at once, but its children there still hear.
    let parent = run(&s, &["--rm", "sh", "-c", &script(&s, "r state=idle; w go")]);
    let out = s
        .cmd()
        .env("H0X_TERMINAL_ID", &parent)
        .args(["run", "--bg", "--on", "rohan", "sleep", "100"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    touch(&s, "go");
    wait_until("the child there ended", || get(&rohan, "t1")["state"] == "finished");
}

#[test]
fn a_note_made_while_the_line_is_down_arrives_when_it_is_back() {
    let (rohan, s) = with_rohan_env(&[("H0X_CORE_QUIET_MS", "0")]);
    let (parent, child) = parent_with_child_on_rohan(&s, &script(&s, "r state=working; w go; exit 4"));
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.core(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    touch(&s, "go");
    wait_until("it exited there", || get(&rohan, "t1")["state"] == "finished");
    rohan.core(&["server", "restart"]); // the note is kept across a restart there too
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("the exit note", || text(&s, &parent).contains(&format!("{child} exited (exit 4)")));
}

/// The next event's params for which `pick` holds.
fn next_params(conn: &mut Conn, pick: impl Fn(&Value) -> bool) -> Value {
    next_event(conn, |m| m["method"] == "event" && pick(&m["params"]))["params"].clone()
}

#[test]
fn events_cover_terminals_on_other_machines() {
    let (_rohan, s) = with_rohan();
    let mut all = s.connect();
    all.call(1, "events.subscribe", json!({}));
    let t = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "r state=working; w go; r state=idle; sleep 100")]);
    let created = next_params(&mut all, |e| e["type"] == "created" && e["terminal"] == t.as_str());
    assert_eq!(created["data"]["address"], t.as_str(), "its record speaks as seen from here: {created}");

    touch(&s, "go");
    let idle = next_params(&mut all, |e| {
        e["type"] == "status" && e["terminal"] == t.as_str() && e["data"]["status"]["state"] == "idle"
    });
    assert!(idle["seq"].as_u64().unwrap() > created["seq"].as_u64().unwrap(), "one ordered stream");

    let mut one = s.connect();
    let snap = one.call(1, "events.subscribe", json!({"terminal": t}));
    let terminals = snap["result"]["terminals"].as_array().unwrap().clone();
    assert_eq!((terminals.len(), &terminals[0]["status"]["state"]), (1, &json!("idle")), "{snap}");
    s.json(&["kill", &t]);
    next_params(&mut one, |e| e["type"] == "finished" && e["terminal"] == t.as_str());
}

#[test]
fn the_picker_starts_a_shell_on_another_machine() {
    let (rohan, s) = with_rohan();
    std::fs::write(rohan.root.join(".zshrc"), "").unwrap(); // a login zsh there skips its first-run setup
    let outer = run(&s, &[&s.bin.display().to_string()]);
    let mut v = Viewer::attach(&s, &outer, 100, 30, json!({}));
    v.shows("new on rohan");
    v.typed(b"on rohan\r");
    wait_until("a shell there", || addresses(&s.json(&["ls"])).contains(&"rohan/t1".to_string()));
    v.typed(b"echo hi-from-$H0X_TERMINAL_ID\r");
    v.shows("hi-from-t1"); // rohan's t1: here it would be t2
}

#[test]
fn a_shell_or_a_shell_line_there_uses_that_machines_own_shell() {
    let mut rohan = Session::new();
    let shell = rohan.root.join("rohans-shell");
    std::fs::write(&shell, "#!/bin/sh\necho rohans own shell\nexec sleep 100\n").unwrap();
    std::fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    rohan.env.push(("SHELL".into(), shell.display().to_string()));
    rohan.json(&["server", "start"]);
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    let mut conn = s.connect();

    let t = conn.call(1, "terminal.run", json!({"on": "rohan"}))["result"]["address"].as_str().unwrap().to_string();
    wait_until("its shell", || text(&s, &t).contains("rohans own shell"));
    let mut own = vec![shell.display().to_string()];
    if cfg!(target_os = "macos") {
        own.push("-l".into()); // macOS starts its own shells as login shells
    }
    assert_eq!(get(&s, &t)["argv"], json!(own));

    let line = "echo $((6 * 7))";
    let r = conn.call(2, "terminal.run", json!({"on": "rohan", "line": line, "wait": true}))["result"].clone();
    assert!(r["output"].as_str().unwrap().contains("42"), "{r}");
    assert_eq!(r["argv"], json!(["sh", "-c", line]));
    let both = conn.call(3, "terminal.run", json!({"argv": ["true"], "line": "true"}));
    assert_eq!(both["error"]["data"]["kind"], "invalid_params", "{both}");
}

#[test]
fn attaching_to_a_terminal_on_another_machine() {
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; read l; echo got-$l; read l"]);
    let size = |s: &Session, t: &str| (get(s, t)["cols"].as_u64(), get(s, t)["rows"].as_u64());
    let headless = size(&rohan, "t1");

    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.shows("ready");
    assert_eq!(size(&rohan, "t1"), (Some(100), Some(30)), "the viewer's size reaches the program there");
    v.typed(b"hi\r");
    v.shows("got-hi");
    drop(v);
    wait_until("rohan's viewer gone", || size(&rohan, "t1") == headless);

    let mut v = Viewer::attach(&s, &t, 80, 24, json!({}));
    v.typed(b"bye\r");
    v.until("the end", |v| v.closed.is_some());
}

#[test]
fn remote_observer_receives_grid_and_paint_including_after_reconnect() {
    use h0x_core::wire;
    use std::time::Duration;
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo retained; exec sleep 100"]);
    wait_until("retained", || text(&rohan, "t1").contains("retained"));
    let _leader = Viewer::attach(&rohan, "t1", 80, 24, json!({}));
    let mut observer = Viewer::attach(&s, &t, 40, 10, json!({"observe": true, "resize_notifications": true}));
    let mut check = |cols: u16, rows: u16| {
        let mut frames: Vec<_> = observer.conn.stash.drain(..).collect();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let mut screen = ghostty_vt::Terminal::new(cols, rows, 1 << 20);
        let mut sized = false;
        loop {
            for (ch, kind, payload) in frames.drain(..) {
                if ch != observer.channel {
                    continue;
                }
                if kind == wire::RESIZE {
                    assert_eq!(payload, [cols.to_le_bytes(), rows.to_le_bytes()].concat());
                    sized = true;
                } else if kind == wire::DATA && sized {
                    screen.write(&payload);
                }
            }
            if sized && screen.plain_text().contains("retained") {
                break;
            }
            assert!(std::time::Instant::now() < until, "missing remote grid or paint");
            if let Some(frame) = observer.conn.read(Duration::from_millis(100)) {
                frames.push(frame);
            }
        }
    };
    check(80, 24);
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.json(&["server", "restart"]);
    wait_until("remote disconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    let mut leader = Viewer::attach(&rohan, "t1", 90, 30, json!({}));
    std::fs::remove_file(s.root.join("down")).unwrap();
    check(90, 30);
    leader.conn.send(leader.channel, wire::RESIZE, &[100, 0, 40, 0]);
    check(100, 40);
}

#[test]
fn a_viewer_there_keeps_up_past_one_window_of_output() {
    let (_rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "read l; seq 1 100000; echo all-done; sleep 100"]);
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.typed(b"go\r");
    v.shows("all-done");
    assert!(v.received > h0x_core::wire::WINDOW, "more than a stream starts with");
}

#[test]
fn a_viewer_rides_out_a_dropped_line_without_reattaching() {
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; while read l; do echo got-$l; done"]);
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.shows("ready");
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.core(&["server", "restart"]); // the line drops; the program keeps running there
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    v.shows("lost"); // the viewer hears it, and stays open
    assert!(v.closed.is_none(), "the stream stays open while the line is down");
    std::fs::remove_file(s.root.join("down")).unwrap();
    // A live machine line does not mean this viewer has been reattached yet.
    // Probe until input reaches the program through this viewer's stream.
    wait_until("the viewer's input back", || {
        v.typed(b"probe\r");
        text(&rohan, "t1").contains("got-probe")
    });
    v.typed(b"after\r");
    v.shows("got-after"); // same viewer, typing and output both ways again
}

#[test]
fn returning_viewers_keep_the_last_active_viewers_size() {
    let (rohan, s) = with_rohan();
    let mark = rohan.root.join("mark");
    let body = format!("while :; do cat {} 2>/dev/null; sleep 0.05; done", mark.display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &body]);
    let mut viewers: Vec<_> = (0..8).map(|_| Viewer::attach(&s, &t, 200, 120, json!({}))).collect();
    let size = || (get(&rohan, "t1")["cols"].as_u64().unwrap(), get(&rohan, "t1")["rows"].as_u64().unwrap());
    let active = &mut viewers[0];
    active.conn.send(active.channel, h0x_core::wire::RESIZE, &[109, 0, 33, 0]);
    wait_until("the visible viewer leads", || size() == (109, 33));

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.core(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::write(&mark, "MARK-restored\n").unwrap();
    for viewer in &mut viewers {
        viewer.shows("MARK-restored");
    }
    assert_eq!(size(), (109, 33), "a hidden viewer must not take the size on recovery");
}

#[test]
fn a_viewer_back_after_a_dropped_line_does_not_take_the_size() {
    let (rohan, s) = with_rohan();
    let mark = rohan.root.join("mark");
    let shows_mark = format!("while :; do cat {} 2>/dev/null; sleep 0.05; done", mark.display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &shows_mark]);
    let size = |t: &str| (get(&rohan, t)["cols"].as_u64().unwrap(), get(&rohan, t)["rows"].as_u64().unwrap());
    let mut away = Viewer::attach(&s, &t, 100, 30, json!({}));
    away.conn.send(away.channel, h0x_core::wire::RESIZE, &[120, 0, 40, 0]);
    wait_until("its latest size there", || size("t1") == (120, 40));

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.core(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    let here = Viewer::attach(&rohan, "t1", 80, 24, json!({}));
    assert_eq!(size("t1"), (80, 24));
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::write(&mark, "MARK-back\n").unwrap();
    away.shows("MARK-back"); // reattached there
    assert_eq!(size("t1"), (80, 24), "coming back is not activity");

    drop(here);
    wait_until("the one left leads, at its latest size", || size("t1") == (120, 40));
}

#[test]
fn a_run_or_wait_there_rides_out_a_dropped_line() {
    let (rohan, s) = with_rohan();
    let state = |s: &Session| s.json(&["machine", "ls"])["machines"][0]["state"].clone();
    let drop_line = || {
        std::fs::write(s.root.join("down"), "").unwrap();
        rohan.core(&["server", "restart"]);
        wait_until("rohan unreachable", || state(&s) == "unreachable");
        std::fs::remove_file(s.root.join("down")).unwrap();
    };
    // A waited run: the line drops while it runs; it still ends with its output and code.
    let body = script(&s, "echo started; w go; echo finished-fine; exit 3");
    let waited = {
        let mut cmd = s.cmd();
        cmd.args(["run", "--on", "rohan", "--timeout", "30", "sh", "-c", &body]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    wait_until("started there", || rohan.json(&["ls"])["terminals"].as_array().is_some_and(|t| !t.is_empty()));
    drop_line();
    touch(&s, "go");
    let out = waited.join().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("finished-fine"), "{text} / {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(3), "its own exit code");

    // A wait on a terminal there, the same.
    let t = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "w go2; exit 0")]);
    let waiting = {
        let mut cmd = s.cmd();
        cmd.args(["wait", &t, "--timeout", "30"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    drop_line();
    touch(&s, "go2");
    let out = waiting.join().unwrap();
    let r: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    assert_eq!(r["reason"], "exit", "{r} / {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_machine_that_drops_off_is_shown_not_waited_on_and_comes_back() {
    let (rohan, s) = with_rohan();
    run(&s, &["--on", "rohan", "sh", "-c", "sleep 100"]);
    assert_eq!(s.json(&["machine", "ls"])["machines"][0]["state"], "connected");

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.core(&["server", "restart"]); // drops the line; the terminal keeps running there
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    let list = s.json(&["ls"]);
    assert_eq!(list["machines"][0]["state"], "unreachable", "{list}");
    assert!(addresses(&list).is_empty());
    assert_eq!(s.err(&["--json", "read", "rohan/t1"]).1["error"]["kind"], "unavailable");

    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    assert_eq!(addresses(&s.json(&["ls"])), ["rohan/t1"]);
}

#[test]
fn the_limit_on_levels_holds_for_a_run_on_another_machine() {
    let (rohan, s) = with_rohan();
    let mut chain = vec![run(&s, &["sleep", "100"])];
    for level in 0..3 {
        chain.push(run(&s, &["--parent", &chain[level], "sleep", "100"]));
    }
    let from = |t: &str| {
        s.cmd().env("H0X_TERMINAL_ID", t).args(["run", "--bg", "--on", "rohan", "sleep", "100"]).output().unwrap()
    };
    let refused = from(&chain[3]);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success() && said.contains("3 levels below"), "{said}");
    assert_eq!(rohan.json(&["ls"])["terminals"], json!([]), "nothing started there");
    let started = from(&chain[2]);
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    assert_eq!(get(&rohan, "t1")["state"], "live");
}

#[test]
fn a_waited_rm_run_on_another_machine_brings_its_output_back_and_leaves_nothing_there() {
    let (rohan, s) = with_rohan();
    let out = s.core(&["run", "--on", "rohan", "--rm", "sh", "-c", "echo from afar; exit 6"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(6), "{said}");
    assert!(said.starts_with("from afar"), "{said}");
    assert_eq!(rohan.json(&["ls", "--all"])["terminals"], json!([]));
}

#[test]
fn a_send_back_reaches_only_a_reporting_agent_never_the_shell_it_ran_in() {
    let (rohan, s) =
        with_rohan_env(&[("H0X_CORE_QUIET_MS", "0"), ("H0X_CORE_FOREGROUND_MS", "50"), ("H0X_CORE_STARTED_MS", "300")]);
    let body = "r state=idle; while read -r l; do echo \"got:$l\"; case $l in *leave*) exit;; esac; done";
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, body)));
    let parent = run(&s, &["sh", "-m"]);
    let out = s
        .cmd()
        .env("H0X_TERMINAL_ID", &parent)
        .args(["--json", "run", "--bg", "--on", "rohan", "sleep", "100"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    let shell_in_front = || get(&s, &parent)["foreground"]["pid"] == get(&s, &parent)["pid"];
    let creates = |name: &str| format!("touch {}", s.root.join(name).display());
    let send_back = |text: &str, args: &[&str]| {
        let mut cmd = rohan.cmd();
        cmd.env("H0X_TERMINAL_ID", "t1").args(["--json", "send"]).args(args).args([parent_there.as_str(), text]);
        let out = cmd.output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let refused_at_the_shell = |marker: &str| {
        for args in [&[][..], &["--force"]] {
            let (sent, error) = send_back(&creates(marker), args);
            assert!(!sent && error.contains("at_shell"), "{args:?}: {error}");
        }
        let mut api = rohan.connect();
        for caller in [Value::Null, json!(""), json!("t1"), json!("rohan/t1"), json!(parent_there)] {
            let params = json!({"terminal": parent_there, "text": creates(marker), "caller": caller, "force": true});
            let reply = api.call(1, "terminal.send", params);
            assert_eq!(reply["error"]["data"]["kind"], "at_shell", "{caller}: {reply}");
        }
        // The shell runs its lines in order: this one after anything typed before it.
        let after = format!("after-{marker}");
        s.json(&["send", &parent, &creates(&after)]);
        wait_until("a line sent here", || s.root.join(&after).exists());
        assert!(!s.root.join(marker).exists(), "{}", text(&s, &parent));
    };

    wait_until("the shell in front", shell_in_front);
    refused_at_the_shell("never-an-agent");

    s.json(&["send", &parent, &agent]);
    wait_until("the agent in front", || get(&s, &parent)["reported"] == true && !shell_in_front());
    let (sent, error) = send_back("hello", &[]);
    assert!(sent, "{error}");
    wait_until("the agent reads it", || text(&s, &parent).contains("got:<h0x from=\"rohan/t1\">hello</h0x>"));
    s.json(&["send", &parent, "leave"]);
    wait_until("the shell in front again", shell_in_front);
    refused_at_the_shell("agent-ended");
}

#[test]
fn a_person_on_a_computer_that_dialed_in_still_types_into_a_plain_shell_there() {
    let (rohan, s) = with_rohan();
    let shell = run(&s, &["--on", "rohan", "sh", "-m"]);
    let here = run(&s, &["sleep", "100"]);
    wait_until("its prompt", || !text(&s, &shell).trim().is_empty());
    let creates = |name: &str| format!("touch {}", rohan.root.join(name).display());
    s.json(&["send", &shell, &creates("by-a-person")]);
    wait_until("the person's line", || rohan.root.join("by-a-person").exists());
    let out =
        s.cmd().env("H0X_TERMINAL_ID", &here).args(["send", &shell, &creates("from-a-terminal")]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    wait_until("the terminal's line", || rohan.root.join("from-a-terminal").exists());
}

/// Passes what two cores say over `ssh`. The file `line` says how: `trickle`, one byte after the other both ways;
/// `drip`, five bytes a second from there; `cut`, half of what comes from there once something was asked, then nothing.
const LINE: &str = r#"
import os, subprocess, sys, threading, time
how_file = sys.argv[1]
def how():
    try:
        with open(how_file) as f:
            return f.read()
    except OSError:
        return ""
there = subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
asked = threading.Event()
def passes(source, to, back):
    try:
        while data := source.read1(65536):
            while data:
                now = how()
                if now == "cut" and back and asked.is_set():
                    os.remove(how_file)
                    to.write(data[:len(data) // 2])
                    to.flush()
                    os._exit(1)
                if now == "cut" and not back:
                    asked.set()
                pause = 0.0005 if now == "trickle" else 0.2 if now == "drip" and back else 0
                part = data[:1] if pause else data
                to.write(part)
                to.flush()
                data = data[len(part):]
                time.sleep(pause)
        to.close()
    except OSError:
        pass
threading.Thread(target=passes, args=(sys.stdin.buffer, there.stdin, False), daemon=True).start()
passes(there.stdout, sys.stdout.buffer, True)
os._exit(0)
"#;

/// A core with `rohan` added over `LINE`, the file that says how it passes, and a terminal there that writes
/// each line it gets to `<rohan>/typed`. A computer gets `timeout` seconds to answer.
fn over_a_line(timeout: u32) -> (Session, Session, std::path::PathBuf, String) {
    let rohan = Session::new();
    let mut s = Session::new();
    let (var, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let (relay, how) = (s.root.join("line.py"), s.root.join("line"));
    std::fs::write(&relay, LINE).unwrap();
    let ssh = executable(&s, &format!("#!/bin/sh\nexec python3 {} {} {ssh} \"$@\"\n", relay.display(), how.display()));
    s.env.extend([(var, ssh), ("H0X_CORE_RECONNECT_MS".into(), "100".into())]);
    // A send's limit counts the time a draft may take.
    s.env.extend(["H0X_CORE_DRAFT_MS", "H0X_CORE_QUIET_MS"].map(|k| (k.into(), "500".into())));
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, format!("machine_timeout = {timeout}\n")).unwrap();
    s.json(&["machine", "add", "rohan"]);
    let body = format!("while read -r l; do echo \"$l\" >> {}; done", rohan.root.join("typed").display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &body]);
    wait_until("connected", || line_state(&s) == "connected");
    (rohan, s, how, t)
}

fn line_state(s: &Session) -> Value {
    s.json(&["machine", "ls"])["machines"][0]["state"].clone()
}

/// The lines of a file on `rohan`.
fn lines_there(rohan: &Session, file: &str) -> Vec<String> {
    std::fs::read_to_string(rohan.root.join(file)).unwrap_or_default().lines().map(String::from).collect()
}

/// A program that notes its start as `name` in `<rohan>/started`, then does `more`.
fn notes_its_start(rohan: &Session, name: &str, more: &str) -> String {
    format!("echo {name} >> {}; {more}", rohan.root.join("started").display())
}

#[test]
fn a_line_that_trickles_byte_by_byte_answers_every_call_and_does_each_once() {
    let (rohan, s, how, t) = over_a_line(8);
    std::fs::write(&how, "trickle").unwrap();
    let body = notes_its_start(&rohan, "slowly", "sleep 100");
    let started = s.json(&["run", "--bg", "--on", "rohan", "sh", "-c", &body]);
    assert_eq!(started["state"], "live", "{started}");
    s.json(&["send", &t, "one line"]);
    wait_until("it is typed there", || !lines_there(&rohan, "typed").is_empty());
    assert!(text(&s, &t).contains("one line"));
    assert_eq!(line_state(&s), "connected", "slow is not lost");
    std::fs::remove_file(&how).unwrap();
    s.json(&["send", &t, "the next line"]);
    wait_until("the next is typed", || lines_there(&rohan, "typed").len() > 1);
    assert_eq!(lines_there(&rohan, "typed"), ["one line", "the next line"]);
    assert_eq!(lines_there(&rohan, "started"), ["slowly"]);
    assert_eq!(rohan.json(&["ls", "--all"])["terminals"].as_array().unwrap().len(), 2);
}

#[test]
fn a_line_cut_in_the_middle_of_an_answer_ends_the_call_comes_back_and_does_nothing_twice() {
    let (rohan, s, how, t) = over_a_line(8);
    let started = notes_its_start(&rohan, "started", "sleep 100");
    let waited = notes_its_start(&rohan, "waited", "sleep 0.3; exit 3");
    for (args, rides_it_out) in [
        (vec!["--json", "run", "--bg", "--on", "rohan", "sh", "-c", &started], false),
        (vec!["--json", "send", &t, "typed"], false),
        (vec!["run", "--on", "rohan", "sh", "-c", &waited], true),
    ] {
        std::fs::write(&how, "cut").unwrap();
        let start = std::time::Instant::now();
        let out = s.core(&args);
        assert!(start.elapsed() < std::time::Duration::from_secs(6), "{args:?} took {:?}", start.elapsed());
        assert!(!how.exists(), "the line was not cut during {args:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        if rides_it_out {
            assert_eq!(out.status.code(), Some(3), "{error}");
        } else {
            assert!(out.status.success() || error.contains("lost the line"), "{args:?}: {error}");
        }
        wait_until("the line is back", || line_state(&s) == "connected");
    }
    s.json(&["send", &t, "afterwards"]);
    wait_until("a line over the new one", || lines_there(&rohan, "typed").iter().any(|l| l == "afterwards"));
    assert_eq!(lines_there(&rohan, "typed"), ["typed", "afterwards"]);
    assert_eq!(lines_there(&rohan, "started"), ["started", "waited"]);
    let list = s.json(&["ls", "--all"]);
    assert_eq!(addresses(&list), ["rohan/t1", "rohan/t2", "rohan/t3"], "{list}");
}

#[test]
fn a_question_over_a_line_that_only_drips_ends_within_its_limit_and_the_line_recovers() {
    let (_rohan, s, how, t) = over_a_line(1);
    let here = run(&s, &["sleep", "100"]);
    std::fs::write(&how, "drip").unwrap();
    let start = std::time::Instant::now();
    let (_, error) = s.err(&["--json", "get", &t]);
    assert_eq!(error["error"]["kind"], "unavailable", "{error}");
    let list = s.json(&["ls"]);
    assert!(start.elapsed() < std::time::Duration::from_secs(5), "took {:?}", start.elapsed());
    assert_eq!(addresses(&list), [here.as_str()], "its own are listed all the same");
    std::fs::remove_file(&how).unwrap();
    wait_until("it answers again", || s.core(&["get", &t]).status.success());
    assert_eq!(line_state(&s), "connected");
}

#[test]
fn a_send_over_a_line_that_only_drips_ends_within_a_limit_and_is_never_typed_twice() {
    let (rohan, s, how, t) = over_a_line(1);
    std::fs::write(&how, "drip").unwrap();
    let sender = {
        let mut cmd = s.cmd();
        cmd.args(["--json", "send", &t, "typed"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    let start = std::time::Instant::now();
    while !sender.is_finished() && start.elapsed() < std::time::Duration::from_secs(8) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let ended = sender.is_finished();
    std::fs::remove_file(&how).unwrap();
    let out = sender.join().unwrap();
    s.json(&["send", &t, "afterwards"]);
    wait_until("the next is typed", || lines_there(&rohan, "typed").iter().any(|l| l == "afterwards"));
    assert_eq!(lines_there(&rohan, "typed"), ["typed", "afterwards"]);
    assert!(ended, "nobody types there and a computer gets 1 s, yet the send waits on: {out:?}");
}

/// What a value holds, without the values. What is in front is seen a moment after a start: left out.
fn shape(v: &Value) -> Value {
    match v {
        Value::Object(fields) => {
            fields.iter().filter(|(k, _)| *k != "foreground").map(|(k, v)| (k.clone(), shape(v))).collect()
        }
        Value::Array(items) => items.iter().map(shape).collect(),
        Value::String(_) => json!("text"),
        Value::Number(_) => json!("number"),
        Value::Bool(_) => json!("yes or no"),
        Value::Null => json!("nothing"),
    }
}

#[test]
fn every_action_has_the_same_result_and_the_same_errors_here_and_on_a_connected_computer() {
    const ID: &str = "123e4567-e89b-42d3-a456-426614174000";
    let mut rohan = Session::new();
    let mut s = Session::new();
    for m in [&mut rohan, &mut s] {
        let bin = m.root.join("fakebin");
        std::fs::create_dir(&bin).unwrap();
        let claude = executable(m, "#!/bin/sh\ntrap 'exit 0' INT\nwhile :; do sleep 0.05; done\n");
        std::fs::rename(claude, bin.join("claude")).unwrap();
        m.env.push(("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())));
        m.env.push(("SHELL".into(), "/bin/sh".into()));
        m.env.push(("H0X_CORE_FOREGROUND_MS".into(), "30".into()));
    }
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);
    let (mut conn, mut own) = (s.connect(), rohan.connect());
    let mut both = |method: &str, params: Value| -> Value {
        let here = conn.call(1, method, params.clone());
        let mut params_there = params.clone();
        let there = if method == "terminal.sleep" {
            own.call(1, method, params_there) // a computer's terminals are only put to sleep by itself
        } else {
            match params["terminal"].as_str() {
                Some(t) => params_there["terminal"] = json!(format!("rohan/{t}")),
                None => params_there["on"] = json!("rohan"),
            }
            conn.call(1, method, params_there)
        };
        let outcome = |r: &Value| match r["error"]["data"]["kind"].as_str() {
            Some(kind) => json!({"refused": kind}),
            None => shape(&r["result"]),
        };
        assert_eq!(outcome(&there), outcome(&here), "{method} {params}\nhere: {here}\nthere: {there}");
        here
    };
    let on = |t: &str| json!({"terminal": t});
    let keys = |t: &str, key: &str| json!({"terminal": t, "keys": [key]});
    let send = |t: &str, text: &str| json!({"terminal": t, "text": text});
    let label = |t: &str| json!({"terminal": t, "labels": {"a": "1"}});
    let refused = |r: Value, kind: &str| assert_eq!(r["error"]["data"]["kind"], kind, "{r}");

    let r = both("terminal.run", json!({"argv": ["/bin/sh", "-i"], "keep": true, "name": "box"}));
    assert_eq!(r["result"]["address"], "t1", "{r}");
    refused(both("terminal.run", json!({"argv": ["/nonexistent/program"]})), "spawn_failed");
    refused(both("terminal.run", json!({"argv": "not a list"})), "invalid_params");
    refused(both("terminal.run", json!({"argv": ["sleep", "100"], "name": "box"})), "name_taken");
    both("terminal.read", json!({"terminal": "t1", "lines": 10}));
    both("terminal.label", label("t1"));
    refused(both("terminal.label", json!({"terminal": "t1", "labels": 5})), "invalid_params");
    both("terminal.send", send("t1", "echo here"));
    both("terminal.keys", keys("t1", "enter"));
    refused(both("terminal.keys", keys("t1", "no-such-key")), "invalid_params");
    refused(both("terminal.restart_agent", on("t1")), "no_agent");

    for t in ["t1", "rohan/t1"] {
        let mut viewer = Viewer::attach(&s, t, 91, 29, json!({}));
        let size = |cols: u64, rows: u64| {
            wait_until("its size", || {
                let r = get(&s, t);
                (r["cols"].as_u64(), r["rows"].as_u64()) == (Some(cols), Some(rows))
            })
        };
        size(91, 29);
        viewer.conn.send(viewer.channel, h0x_core::wire::RESIZE, &[90, 0, 20, 0]);
        size(90, 20);
    }

    let recorded = |m: &Session| {
        let raw = std::fs::read_to_string(m.root.join("state/h0x-core/test/terminals.json")).unwrap_or_default();
        serde_json::from_str::<Value>(&raw).unwrap_or_default()["terminals"]["1"]["agent"]["id"] == ID
    };
    for m in [&s, &rohan] {
        m.json(&["send", "t1", &format!("{} --session-id {ID}", m.root.join("fakebin/claude").display())]);
        wait_until("the agent is recorded", || recorded(m));
    }
    let r = both("terminal.restart_agent", on("t1"));
    assert_eq!(r["result"], json!({"agent": "claude", "session": ID}), "{r}");
    wait_until("both run again", || recorded(&s) && recorded(&rohan));
    let r = both("terminal.sleep", json!({"terminals": ["t1"]}));
    assert_eq!(r["result"], json!({"slept": ["t1"], "left": []}), "{r}");
    refused(both("terminal.send", send("t1", "echo no")), "asleep");
    refused(both("terminal.keys", keys("t1", "enter")), "asleep");
    both("terminal.restart_agent", on("t1"));
    both("terminal.read", on("t1"));
    assert!(both("terminal.wake", on("t1"))["result"]["pid"].is_number());
    both("terminal.wake", on("t1"));
    assert!(both("terminal.rm", on("t1"))["error"].is_object(), "it still runs");
    assert_eq!(both("terminal.kill", on("t1"))["result"]["state"], "finished");
    both("terminal.kill", on("t1"));
    both("terminal.label", label("t1"));
    for (method, params) in [
        ("terminal.send", send("t1", "echo no")),
        ("terminal.keys", keys("t1", "enter")),
        ("terminal.wake", on("t1")),
        ("terminal.restart_agent", on("t1")),
    ] {
        assert!(both(method, params)["error"].is_object(), "{method} on one that has finished");
    }
    both("terminal.rm", on("t1"));
    for (method, params) in [
        ("terminal.get", on("t1")),
        ("terminal.read", on("t1")),
        ("terminal.send", send("t1", "echo no")),
        ("terminal.keys", keys("t1", "enter")),
        ("terminal.label", label("t1")),
        ("terminal.wake", on("t1")),
        ("terminal.restart_agent", on("t1")),
        ("terminal.kill", on("t1")),
        ("terminal.rm", on("t1")),
    ] {
        refused(both(method, params), "not_found");
    }
}
