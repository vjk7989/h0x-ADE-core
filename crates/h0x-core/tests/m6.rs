#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;
use serde_json::{Value, json};
use std::time::Duration;

fn session() -> Session {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_QUIET_MS".into(), "300".into()));
    s.env.push(("H0X_CORE_STARTED_MS".into(), "1000".into()));
    s
}

/// `r <report>` sends OSC 7501, `w <name>` waits for a file in the session root.
fn run(s: &Session, extra: &[&str], body: &str) -> String {
    let script = script(s, body);
    let mut args = vec!["run", "--bg"];
    args.extend_from_slice(extra);
    args.extend(["sh", "-c", script.as_str()]);
    s.json(&args)["address"].as_str().unwrap().to_string()
}

/// `h0x-core` as if typed inside terminal `t` (its H0X_TERMINAL_ID).
fn hc_in(s: &Session, t: &str, args: &[&str]) -> Value {
    let out = s.cmd().env("H0X_TERMINAL_ID", t).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn a_parent_note_waits_for_a_draft_and_survives_a_dialog_while_waiting() {
    let mut s = session();
    s.env.push(("H0X_CORE_DRAFT_MS".into(), "3000".into()));
    let p = run(
        &s,
        &[],
        "stty -echo; r state=idle; (w busy; r state=blocked; w free; r state=idle) & while read -r l; do echo \"parent-got:$l\"; done",
    );
    wait_until("parent ready", || get(&s, &p)["reported"] == true);
    let mut person = common::framed::Viewer::attach(&s, &p, 80, 24, json!({}));
    person.typed(b"my draft");
    let kid = run(&s, &["--parent", &p], "r state=working; w news; r state=blocked; sleep 100");
    touch(&s, "news");
    wait_until("child blocked", || get(&s, &kid)["status"]["state"] == "blocked");
    std::thread::sleep(Duration::from_millis(700));
    assert!(!text(&s, &p).contains("parent-got:"), "note submitted the draft");
    touch(&s, "busy");
    wait_until("parent dialog", || get(&s, &p)["status"]["state"] == "blocked");
    person.typed(b"\r");
    std::thread::sleep(Duration::from_millis(400));
    assert!(!text(&s, &p).contains("<h0x>"), "note answered the dialog");
    touch(&s, "free");
    wait_until("note after the dialog", || text(&s, &p).contains(&format!("parent-got:<h0x>{kid} is blocked")));
    let got = text(&s, &p);
    assert!(got.contains("parent-got:my draft"), "{got}");
    assert_eq!(got.matches("is blocked").count(), 1, "{got}");
}

#[test]
fn a_terminal_is_nobodys_caller_in_another_session() {
    let s = session();
    let other = |args: &[&str]| s.cmd().env("H0X_CORE_SESSION", "other").args(args).output().unwrap();
    let stranger = String::from_utf8(other(&["run", "--bg", "sleep", "100"]).stdout).unwrap();
    assert!(stranger.contains("\"t1\""), "the other session has its own t1: {stranger}");
    let bin = s.bin.display().to_string();
    let p = run(
        &s,
        &[],
        &format!(
            "{bin} run --bg --name same sleep 100; H0X_CORE_SESSION=other {bin} run --bg --name across sleep 100; sleep 100"
        ),
    );
    assert_eq!(p, "t1");
    wait_until("both started", || {
        other(&["get", "across"]).status.success() && s.core(&["get", "same"]).status.success()
    });
    assert_eq!(get(&s, "same")["parent"], "t1");
    let across: Value = serde_json::from_slice(&other(&["get", "across"]).stdout).unwrap();
    assert!(across["parent"].is_null(), "not the other session's t1: {across}");
    other(&["server", "stop"]);
}

#[test]
fn the_parent_comes_from_the_caller_or_flags() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let kid = hc_in(&s, &p, &["run", "--bg", "sleep", "100"]);
    assert_eq!(kid["parent"], p.as_str());
    let orphan = hc_in(&s, &p, &["run", "--bg", "--no-parent", "sleep", "100"]);
    assert!(orphan["parent"].is_null());
    let adopted = s.json(&["run", "--bg", "--parent", &p, "sleep", "100"]);
    assert_eq!(adopted["parent"], p.as_str());
    let (_, err) = s.err(&["run", "--bg", "--parent", "t99", "true"]);
    assert_eq!(err["error"]["kind"], "not_found");
    assert!(get(&s, &p)["parent"].is_null(), "started from outside any terminal");
}

#[test]
fn children_end_with_their_parent_unless_they_asked_to_outlive_it() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let goes = s.json(&["run", "--bg", "--parent", &p, "sleep", "100"])["address"].as_str().unwrap().to_string();
    let stays = s.json(&["run", "--bg", "--parent", &p, "--outlive-parent", "sleep", "100"])["address"]
        .as_str()
        .unwrap()
        .to_string();
    s.json(&["kill", &p]);
    wait_until("child ends", || get(&s, &goes)["state"] == "finished");
    assert_eq!(get(&s, &stays)["state"], "live");
}

#[test]
fn only_a_blocked_errored_or_exited_child_is_a_note() {
    let s = session();
    let p = run(&s, &[], "stty -echo; r state=idle; while read -r l; do echo \"parent-got:$l\"; done");
    let kid = run(
        &s,
        &["--parent", &p, "--name", "reviewer"],
        "r state=working; w a; r state=done; w b; r state=blocked:kind=permission; w e; r state=working; r state=error:msg=Ym9vbQ==; w c; exit 3",
    );
    touch(&s, "a");
    wait_until("done", || get(&s, &kid)["status"]["state"] == "done");
    std::thread::sleep(Duration::from_millis(800));
    assert!(!text(&s, &p).contains("<h0x>"), "a finished turn is the child's to report");
    touch(&s, "b");
    wait_until("blocked note", || {
        text(&s, &p).contains(&format!(
            "parent-got:<h0x>{kid} reviewer is blocked (permission). See: h0x-core read {kid}</h0x>"
        ))
    });
    touch(&s, "e");
    wait_until("error note", || {
        text(&s, &p)
            .contains(&format!("parent-got:<h0x>{kid} reviewer hit an error: boom. See: h0x-core read {kid}</h0x>"))
    });
    touch(&s, "c");
    wait_until("exit note", || {
        text(&s, &p)
            .contains(&format!("parent-got:<h0x>{kid} reviewer exited (exit 3). Read: h0x-core read {kid}</h0x>"))
    });
    assert_eq!(text(&s, &p).matches("is blocked").count(), 1, "each piece of news once");
}

#[test]
fn a_plain_programs_end_is_a_note_with_its_last_lines_unless_the_parent_saw_it() {
    let s = session();
    let p = run(&s, &[], "stty -echo; r state=idle; while read -r l; do echo \"parent-got:$l\"; done");
    // Plain: never reports a status. 25 lines, blanks between: the last 20 that say something.
    let ok = run(&s, &["--parent", &p, "--name", "build"], "w a; for i in $(seq 25); do echo line$i; echo; done");
    let silent = run(&s, &["--parent", &p], "w b; exit 4");
    touch(&s, "a");
    wait_until("success note", || {
        text(&s, &p).contains(&format!("parent-got:<h0x>{ok} build exited (exit 0). Last lines:"))
            && text(&s, &p).contains(&format!("parent-got:Read: h0x-core read {ok}</h0x>"))
    });
    let got: Vec<String> = text(&s, &p).lines().map(String::from).collect();
    let line = |n: u32| got.contains(&format!("parent-got:line{n}"));
    assert!(line(6) && line(25) && !line(5), "{got:?}");
    assert!(!got.contains(&"parent-got:".to_string()), "no blank lines: {got:?}");

    touch(&s, "b");
    wait_until("failure note, nothing to show", || {
        text(&s, &p).contains(&format!("parent-got:<h0x>{silent} exited (exit 4). Read: h0x-core read {silent}</h0x>"))
    });
    // A program it waited for is no note: it has the result already.
    hc_in(&s, &p, &["--json", "run", "sh", "-c", "echo waited-for"]);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!text(&s, &p).contains("parent-got:waited-for"), "{}", text(&s, &p));
}

#[test]
fn notes_reach_a_working_parent_but_never_a_blocked_one() {
    let s = session();
    // Echo stays on while it is blocked, so anything typed early shows at once.
    let p = run(
        &s,
        &[],
        "r state=blocked; w free; r state=working; stty -echo; while read -r l; do echo \"parent-got:$l\"; done",
    );
    let a = run(&s, &["--parent", &p], "r state=working; w a; exit 0");
    let b = run(&s, &["--parent", &p], "r state=working; w b; r state=blocked:kind=permission; sleep 100");
    touch(&s, "a");
    touch(&s, "b");
    std::thread::sleep(Duration::from_millis(800));
    assert!(!text(&s, &p).contains("<h0x>"), "never typed into a blocked parent");
    touch(&s, "free");
    wait_until("both notes, while it works", || {
        let t = text(&s, &p);
        t.contains(&format!("<h0x>{a} exited (exit 0)")) && t.contains(&format!("<h0x>{b} is blocked (permission)"))
    });
}

#[test]
fn only_news_the_parent_has_not_seen_becomes_a_note() {
    let s = session();
    let p = run(
        &s,
        &[],
        "stty -echo; r state=blocked; w free; r state=idle; while read -r l; do echo \"parent-got:$l\"; done",
    );
    let read_it = run(&s, &["--parent", &p], "r state=working; w a; r state=blocked; sleep 100");
    let waited = run(&s, &["--parent", &p], "r state=working; w b; r state=blocked; sleep 100");
    let quiet = run(&s, &["--parent", &p, "--no-notify"], "r state=working; w c; r state=blocked; sleep 100");
    touch(&s, "a");
    wait_until("blocked", || get(&s, &read_it)["status"]["state"] == "blocked");
    hc_in(&s, &p, &["--json", "read", &read_it]); // the parent looked: no note needed

    let waiting = {
        let mut cmd = s.cmd();
        cmd.env("H0X_TERMINAL_ID", &p).args(["wait", &waited, "--timeout", "10"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(300));
    touch(&s, "b");
    let out = waiting.join().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("\"blocked\""));
    touch(&s, "c");
    wait_until("quiet child blocked", || get(&s, &quiet)["status"]["state"] == "blocked");

    touch(&s, "free");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!text(&s, &p).contains("<h0x>"), "nothing new to tell: {}", text(&s, &p));
}

#[test]
fn wait_for_any_child_also_wakes_when_someone_messages_you() {
    let s = session();
    let p = run(&s, &[], "r state=working; w idle; r state=idle; sleep 100");
    let kid = run(&s, &["--parent", &p, "--name", "helper"], "r state=working; sleep 100");
    wait_until("working", || get(&s, &kid)["status"]["state"] == "working" && get(&s, &p)["reported"] == true);

    let any = wait_children(&s, &p, "any");
    std::thread::sleep(Duration::from_millis(300));
    hc_in(&s, &kid, &["send", &p, "found it"]);
    let r = any.join().unwrap();
    assert_eq!(
        (r["reason"].as_str(), r["from"].as_str()),
        (Some("message"), Some(kid.as_str())),
        "an address to reply to: {r}"
    );
    assert_eq!(r["children"], json!([]), "always present");

    // Typed while the parent was busy between two waits: the next wait hears it at once.
    hc_in(&s, &kid, &["send", &p, "and this"]);
    assert_eq!(hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "5"])["reason"], "message");
    assert_eq!(
        hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "0.5"])["reason"],
        "timeout",
        "each message wakes one wait"
    );

    // Typed into an idle parent it starts a turn there: nothing left pending.
    touch(&s, "idle");
    wait_until("idle", || get(&s, &p)["status"]["state"] == "idle");
    hc_in(&s, &kid, &["send", &p, "hello"]);
    assert_eq!(hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "0.5"])["reason"], "timeout");
}

#[test]
fn every_wait_wakes_when_someone_messages_the_waiter() {
    let s = session();
    let p = run(&s, &[], "r state=working; sleep 100");
    let kid = run(&s, &["--parent", &p], "r state=working; sleep 100");
    wait_until("working", || get(&s, &kid)["status"]["state"] == "working" && get(&s, &p)["reported"] == true);

    // The child keeps working but reports in: the parent can't read it until its wait ends.
    let one = {
        let mut cmd = s.cmd();
        cmd.env("H0X_TERMINAL_ID", &p).args(["wait", &kid, "--timeout", "10"]);
        std::thread::spawn(move || serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap())
    };
    std::thread::sleep(Duration::from_millis(300));
    hc_in(&s, &kid, &["send", &p, "picked option a, continuing"]);
    let r = one.join().unwrap();
    assert_eq!((r["reason"].as_str(), r["from"].as_str()), (Some("message"), Some(kid.as_str())), "{r}");
    assert_eq!((r["ended"].as_bool(), r["status"].as_str()), (Some(false), Some("working")), "it still runs: {r}");

    let all = wait_children(&s, &p, "all");
    std::thread::sleep(Duration::from_millis(300));
    hc_in(&s, &kid, &["send", &p, "still going"]);
    let r = all.join().unwrap();
    assert_eq!((r["reason"].as_str(), r["from"].as_str()), (Some("message"), Some(kid.as_str())), "{r}");
    assert_eq!(r["children"][0]["reason"], "running", "{r}");
}

#[test]
fn a_turn_that_already_reported_to_the_parent_is_not_news_again() {
    let s = session();
    let p = run(&s, &[], "r state=working; sleep 100");
    let talker = run(&s, &["--parent", &p], "r state=working; w a; r state=done; sleep 100");
    let silent = run(&s, &["--parent", &p], "r state=working; w b; r state=done; sleep 100");
    wait_until("working", || get(&s, &silent)["status"]["state"] == "working" && get(&s, &p)["reported"] == true);

    hc_in(&s, &talker, &["send", &p, "my report"]);
    assert_eq!(hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "5"])["reason"], "message");
    touch(&s, "a");
    wait_until("talker done", || get(&s, &talker)["status"]["state"] == "done");
    let r = hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "0.5"]);
    assert_eq!(r["reason"], "timeout", "its report already said it: {r}");

    touch(&s, "b");
    let r = hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "5"]);
    assert_eq!(ended(&r), [silent], "a silent turn end is still news");
}

#[test]
fn messages_between_agents_say_who_sent_them() {
    let s = session();
    let echo = "stty -echo; r state=idle; while read -r l; do echo \"got:$l\"; done";
    let sender = run(&s, &["--name", "boss"], echo);
    let agent = run(&s, &[], echo);
    let shell = run(&s, &[], "stty -echo; while read -r l; do echo \"got:$l\"; done");
    wait_until("reported", || get(&s, &sender)["reported"] == true && get(&s, &agent)["reported"] == true);

    hc_in(&s, &sender, &["send", &agent, "review it"]);
    wait_until("tagged", || text(&s, &agent).contains(&format!("got:<h0x from=\"{sender} boss\">review it</h0x>")));
    s.json(&["send", &agent, "from a person"]);
    let line = |t: &str, want: &str| text(&s, t).lines().any(|l| l.trim_end() == want);
    wait_until("a person's send is untouched", || line(&agent, "got:from a person"));
    hc_in(&s, &sender, &["send", &shell, "ls"]);
    wait_until("a shell gets the command as is", || line(&shell, "got:ls"));
}

#[test]
fn notes_off_means_plain_messages_too() {
    // `notes = false`: nothing h0x-core adds on its own, tags included.
    let s = session();
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "notes = false\n").unwrap();
    let echo = "stty -echo; r state=idle; while read -r l; do echo \"got:$l\"; done";
    let sender = run(&s, &["--name", "boss"], echo);
    let agent = run(&s, &[], echo);
    wait_until("reported", || get(&s, &sender)["reported"] == true && get(&s, &agent)["reported"] == true);
    hc_in(&s, &sender, &["send", &agent, "review it"]);
    wait_until("arrived", || text(&s, &agent).contains("review it"));
    assert!(text(&s, &agent).lines().any(|l| l.trim_end() == "got:review it"), "{}", text(&s, &agent));
    // A child of an agent gets stuck: no note either.
    let kid = run(&s, &["--parent", &sender], "r state=working; w a; r state=blocked; sleep 100");
    touch(&s, "a");
    wait_until("blocked", || get(&s, &kid)["status"]["state"] == "blocked");
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!text(&s, &sender).contains("<h0x>"), "{}", text(&s, &sender));
}

#[test]
fn no_notes_into_programs_that_are_not_agents() {
    let s = session();
    let p = run(&s, &[], "stty -echo; while read -r l; do echo \"parent-got:$l\"; done");
    let kid = run(&s, &["--parent", &p], "r state=working; w a; r state=blocked; sleep 100");
    touch(&s, "a");
    wait_until("blocked", || get(&s, &kid)["status"]["state"] == "blocked");
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!text(&s, &p).contains("<h0x>"));
}

/// `h0x-core wait --children <mode>` inside `p`, in the background.
fn wait_children(s: &Session, p: &str, mode: &str) -> std::thread::JoinHandle<Value> {
    let mut cmd = s.cmd();
    cmd.env("H0X_TERMINAL_ID", p).args(["wait", "--children", mode, "--timeout", "10"]);
    std::thread::spawn(move || serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap())
}

fn ended(r: &Value) -> Vec<String> {
    let kids = r["children"].as_array().unwrap().iter();
    kids.filter(|c| c["ended"] == true).map(|c| c["terminal"].as_str().unwrap().to_string()).collect()
}

#[test]
fn wait_for_all_children_means_every_one_of_them() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let idle = run(&s, &["--parent", &p], "r state=idle; sleep 100");
    let busy = run(&s, &["--parent", &p], "r state=working; w a; r state=done; sleep 100");
    let starting = run(&s, &["--parent", &p], "w b; r state=working; r state=done; sleep 100");
    wait_until("ready", || {
        get(&s, &busy)["status"]["state"] == "working" && get(&s, &idle)["status"]["state"] == "idle"
    });

    let all = wait_children(&s, &p, "all");
    std::thread::sleep(Duration::from_millis(300));
    touch(&s, "a");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!all.is_finished(), "a child that hasn't reported yet is still starting");
    touch(&s, "b");
    let r = all.join().unwrap();
    assert_eq!(r["ended"], true);
    assert_eq!(ended(&r), [idle, busy, starting], "an idle child counts as stopped");
}

#[test]
fn all_children_means_none_working_at_the_end_and_lists_the_finished_too() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let gone = run(&s, &["--parent", &p], "exit 7");
    let late = run(&s, &["--parent", &p], "r state=idle; w a; r state=working; w b; r state=done; sleep 100");
    let busy = run(&s, &["--parent", &p], "r state=working; w c; r state=done; sleep 100");
    wait_until("ready", || {
        get(&s, &late)["status"]["state"] == "idle" && get(&s, &busy)["status"]["state"] == "working"
    });
    wait_until("gone", || get(&s, &gone)["state"] == "finished");
    let all = wait_children(&s, &p, "all");
    std::thread::sleep(Duration::from_millis(300));
    touch(&s, "a"); // the idle one starts working while we wait
    wait_until("late working", || get(&s, &late)["status"]["state"] == "working");
    touch(&s, "c");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!all.is_finished(), "one is still working");
    touch(&s, "b");
    let r = all.join().unwrap();
    let gone_result = r["children"].as_array().unwrap().iter().find(|c| c["terminal"] == gone.as_str()).cloned();
    assert_eq!(gone_result.map(|c| c["exit_code"].clone()), Some(json!(7)), "{r}");
}

#[test]
fn any_child_returns_when_all_are_idle() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let idle = run(&s, &["--parent", &p, "--no-notify"], "r state=idle; sleep 100");
    let done = run(&s, &["--parent", &p, "--no-notify"], "r state=working; w a; r state=done; sleep 100");
    wait_until("idle", || get(&s, &idle)["status"]["state"] == "idle");
    touch(&s, "a");
    wait_until("done", || get(&s, &done)["status"]["state"] == "done");
    let wait = || hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "5"]);
    assert_eq!(ended(&wait()), [done], "unseen news comes first");
    let r = wait();
    assert_eq!((r["ended"].as_bool(), r["reason"].as_str()), (Some(true), Some("children")), "{r}");
    assert_eq!(r["children"], json!([]));
    let (_, err) = s.err(&["wait", "--children", "any", &p, "--output", "x"]);
    assert_eq!(err["error"]["kind"], "invalid_params", "not silently ignored");
}

#[test]
fn wait_for_any_child_returns_news_not_yet_seen() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let a = run(&s, &["--parent", &p], "r state=working; w a; r state=done; sleep 100");
    let b = run(&s, &["--parent", &p], "r state=working; w b; r state=done; sleep 100");
    wait_until("working", || get(&s, &b)["status"]["state"] == "working");
    touch(&s, "a");
    wait_until("a done", || get(&s, &a)["status"]["state"] == "done");

    let r = hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "10"]);
    assert_eq!(ended(&r), std::slice::from_ref(&a), "news from before the wait counts");
    let any = wait_children(&s, &p, "any");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!any.is_finished(), "a's news was seen");
    touch(&s, "b");
    assert_eq!(ended(&any.join().unwrap()), [b]);
}

#[test]
fn rm_children_go_once_a_waiting_parent_has_the_exit_code() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let gone = s.json(&["run", "--bg", "--rm", "true"])["address"].as_str().unwrap().to_string();
    wait_until("removed", || s.core(&["get", &gone]).status.code() == Some(3));

    let kid = run(&s, &["--parent", &p, "--rm"], "w a; exit 5");
    let waiting = {
        let mut cmd = s.cmd();
        cmd.env("H0X_TERMINAL_ID", &p).args(["wait", &kid, "--timeout", "10"]);
        std::thread::spawn(move || serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap())
    };
    std::thread::sleep(Duration::from_millis(300));
    touch(&s, "a");
    assert_eq!(waiting.join().unwrap()["exit_code"], 5);
    wait_until("removed after the wait", || s.core(&["get", &kid]).status.code() == Some(3));
}

#[test]
fn an_rm_terminal_stays_until_its_last_waiter_has_the_exit_code() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let kid = run(&s, &["--parent", &p, "--rm"], "w a; exit 5");
    let wait = |caller: Option<&String>, timeout: &str| {
        let mut cmd = s.cmd();
        cmd.envs(caller.map(|c| ("H0X_TERMINAL_ID", c))).args(["wait", &kid, "--timeout", timeout]);
        std::thread::spawn(move || serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap())
    };
    // One gives up before it ends; the parent and a stranger see it through.
    assert_eq!(wait(None, "0.1").join().unwrap()["ended"], false);
    let waits = [wait(Some(&p), "10"), wait(None, "10"), wait(None, "10")];
    std::thread::sleep(Duration::from_millis(500));
    touch(&s, "a");
    for wait in waits {
        assert_eq!(wait.join().unwrap()["exit_code"], 5);
    }
    wait_until("gone after the last one", || s.core(&["get", &kid]).status.code() == Some(3));
}

#[test]
fn waiting_for_children_reports_each_rm_child_once_in_either_order() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let gone = |t: &str| wait_until("a reported child gone", || s.core(&["get", t]).status.code() == Some(3));
    let codes = |r: &Value| -> Vec<(String, i64)> {
        let kids = r["children"].as_array().unwrap().iter().filter(|c| c["reason"] == "exit");
        kids.map(|c| (c["terminal"].as_str().unwrap().into(), c["exit_code"].as_i64().unwrap())).collect()
    };
    for (n, second_first) in [false, true].into_iter().enumerate() {
        let kid = |go: &str, code: i64| {
            let t = run(&s, &["--parent", &p, "--rm"], &format!("w {go}-{n}; exit {code}"));
            (t, code)
        };
        let end = |go: &str| touch(&s, &format!("{go}-{n}"));
        let order = if second_first { ["b", "a"] } else { ["a", "b"] };

        // All of them: the one that ended first is kept until both are reported.
        let kids = [kid("a", 5), kid("b", 6)];
        let all = wait_children(&s, &p, "all");
        std::thread::sleep(Duration::from_millis(500));
        end(order[0]);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!all.is_finished(), "one still runs");
        end(order[1]);
        assert_eq!(codes(&all.join().unwrap()), kids);
        kids.iter().for_each(|(t, _)| gone(t));

        // Any of them: the first to end is reported and goes, the other one is next.
        let mut kids = [kid("c", 7), kid("d", 8)];
        let mut order = ["c", "d"];
        if second_first {
            kids.reverse();
            order.reverse();
        }
        for (go, kid) in order.iter().zip(&kids) {
            let any = wait_children(&s, &p, "any");
            std::thread::sleep(Duration::from_millis(500));
            end(go);
            assert_eq!(codes(&any.join().unwrap()), std::slice::from_ref(kid));
            gone(&kid.0);
        }
    }
}

/// The parent hears of it in the reply that timed out or in the next one.
#[test]
fn an_rm_child_that_ended_during_a_wait_that_timed_out_is_still_reported() {
    let s = session();
    let p = run(&s, &[], "sleep 100");
    let short = run(&s, &["--parent", &p, "--rm"], "w a; exit 5");
    let long = run(&s, &["--parent", &p, "--rm"], "w b; exit 6");
    let wait = |timeout: &str| {
        let mut cmd = s.cmd();
        cmd.env("H0X_TERMINAL_ID", &p).args(["wait", "--children", "all", "--timeout", timeout]);
        std::thread::spawn(move || serde_json::from_slice::<Value>(&cmd.output().unwrap().stdout).unwrap())
    };
    let first = wait("2");
    std::thread::sleep(Duration::from_millis(500));
    touch(&s, "a");
    let first = first.join().unwrap();
    assert_eq!(first["ended"], false, "{first}");
    let second = wait("10");
    std::thread::sleep(Duration::from_millis(500));
    touch(&s, "b");
    let second = second.join().unwrap();
    for (t, code) in [(&short, 5), (&long, 6)] {
        let mut told = [&first, &second].into_iter().flat_map(|r| r["children"].as_array().unwrap());
        assert!(told.any(|c| c["terminal"] == t.as_str() && c["exit_code"] == code), "{t}: {first} {second}");
        wait_until("gone once told", || s.core(&["get", t]).status.code() == Some(3));
    }
}

#[test]
fn a_note_waits_while_the_parents_shell_is_in_front_and_reaches_its_next_agent() {
    let mut s = session();
    s.env.push(("H0X_CORE_FOREGROUND_MS".into(), "50".into()));
    let body = "r state=idle; while read -r l; do echo \"parent-got:$l\"; [ \"$l\" = leave ] && exit; done";
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, body)));
    let p = common::run(&s, &["sh", "-m"]);
    let agent_starts = || {
        s.json(&["send", &p, &agent]);
        wait_until("the agent in front", || {
            let t = get(&s, &p);
            t["foreground"]["argv"].as_array().is_some_and(|argv| argv.contains(&json!(agent)))
        });
    };
    agent_starts();
    wait_until("its report", || get(&s, &p)["reported"] == true);
    s.json(&["send", &p, "leave"]);
    wait_until("the shell in front again", || get(&s, &p)["foreground"]["pid"] == get(&s, &p)["pid"]);

    let kid = run(&s, &["--parent", &p], "r state=working; w news; r state=blocked; sleep 100");
    touch(&s, "news");
    wait_until("child blocked", || get(&s, &kid)["status"]["state"] == "blocked");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!text(&s, &p).contains("<h0x>"), "typed at the shell: {}", text(&s, &p));
    agent_starts();
    wait_until("the note", || text(&s, &p).contains(&format!("parent-got:<h0x>{kid} is blocked")));
}

#[test]
fn a_killed_wait_leaves_the_childs_news_for_the_next_wait_and_its_exit_for_a_note() {
    let s = session();
    let p = run(&s, &[], "stty -echo; r state=idle; while read -r l; do echo \"parent-got:$l\"; done");
    let body = "r state=working; w a; r state=done; w b; r state=working; w c; exit 5";
    let kid = run(&s, &["--parent", &p], body);
    let state = |word: &str| wait_until(word, || get(&s, &kid)["status"]["state"] == word);
    // Nothing outside the core shows a wait, or that it noticed its caller is gone.
    let kill_a_wait = |args: &[&str]| {
        let mut wait = s.cmd();
        wait.env("H0X_TERMINAL_ID", &p).arg("wait").args(args).args(["--timeout", "20"]);
        let mut wait = wait.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(wait.try_wait().unwrap().is_none(), "{args:?}: it must still wait");
        wait.kill().unwrap();
        wait.wait().unwrap();
        std::thread::sleep(Duration::from_millis(500));
    };
    wait_until("the parent reports", || get(&s, &p)["reported"] == true);
    state("working");
    kill_a_wait(&["--children", "any"]);
    touch(&s, "a");
    state("done");
    let next = hc_in(&s, &p, &["wait", "--children", "any", "--timeout", "5"]);
    assert_eq!(ended(&next), std::slice::from_ref(&kid), "{next}");

    touch(&s, "b");
    state("working");
    kill_a_wait(&[&kid]);
    touch(&s, "c");
    wait_until("the exit note", || text(&s, &p).contains(&format!("parent-got:<h0x>{kid} exited (exit 5)")));
}

/// The agent is gone and `cat` runs in its terminal, also over a restart of core.
#[test]
fn a_note_waits_for_an_agent_while_another_program_runs_even_over_a_restart() {
    let mut s = session();
    s.env.push(("H0X_CORE_FOREGROUND_MS".into(), "50".into()));
    // While it works, a tool runs in it.
    let body = "r state=idle; while read -r l; do echo \"parent-got:$l\"; [ \"$l\" = leave ] && exit; \
                [ \"$l\" = work ] && { r state=working; touch working; (sleep 2); }; done";
    let agent = executable(&s, &format!("#!/bin/sh\ncd {}\n{}", s.root.display(), script(&s, body)));
    let p = common::run(&s, &["sh", "-m"]);
    let in_front = |what: &str| {
        s.json(&["send", &p, what]);
        let name = what.rsplit('/').next().unwrap();
        wait_until("it in front", || {
            let argv = get(&s, &p)["foreground"]["argv"].to_string();
            argv.contains(&format!("{name}\""))
        });
    };
    let kid_blocks = |name: &str| {
        let body = format!("r state=working; w {name}; r state=blocked; sleep 100");
        let kid = run(&s, &["--parent", &p], &body);
        touch(&s, name);
        wait_until("child blocked", || get(&s, &kid)["status"]["state"] == "blocked");
        format!("parent-got:<h0x>{kid} is blocked")
    };
    in_front(&agent);
    wait_until("its report", || get(&s, &p)["reported"] == true);
    std::thread::sleep(Duration::from_millis(200)); // seen in front after its report
    s.json(&["send", &p, "leave"]);
    wait_until("the shell in front again", || get(&s, &p)["foreground"]["pid"] == get(&s, &p)["pid"]);
    in_front("/bin/cat");

    let first = kid_blocks("one");
    let kid = get(&s, &first["parent-got:<h0x>".len()..first.find(" is").unwrap()]);
    let mut report = s.cmd();
    let report = report.env("H0X_TERMINAL_ID", kid["address"].as_str().unwrap()).args(["send", &p, "finished"]);
    let report = report.output().unwrap();
    assert!(String::from_utf8_lossy(&report.stderr).contains("at_shell"), "{report:?}");
    std::thread::sleep(Duration::from_millis(1500));
    s.json(&["server", "restart"]);
    std::thread::sleep(Duration::from_millis(1500));
    let shown = text(&s, &p);
    assert!(!shown.contains("<h0x>") && !shown.contains("finished"), "typed into cat: {shown}");

    s.json(&["keys", &p, "ctrl+d"]);
    wait_until("the shell in front again", || get(&s, &p)["foreground"]["pid"] == get(&s, &p)["pid"]);
    in_front(&agent);
    wait_until("the note", || text(&s, &p).contains(&first));
    std::thread::sleep(Duration::from_millis(200));
    s.core(&["send", &p, "work"]);
    wait_until("a tool runs", || s.root.join("working").exists());
    let second = kid_blocks("two");
    wait_until("a note to the working agent", || text(&s, &p).contains(&second));
    assert_eq!(text(&s, &p).matches(&first).count(), 1, "told once");
}

#[test]
fn a_run_whose_caller_leaves_while_it_waits_goes_on_and_its_end_becomes_a_note() {
    let s = session();
    let p = run(&s, &[], "stty -echo; r state=idle; while read -r l; do echo \"parent-got:$l\"; done");
    wait_until("the parent reports", || get(&s, &p)["reported"] == true);
    let body = script(&s, "touch started; w go; exit 5");
    let mut waiting = s.cmd();
    waiting.current_dir(&s.root).env("H0X_TERMINAL_ID", &p).args(["run", "--timeout", "30", "sh", "-c", &body]);
    let mut waiting = waiting.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    wait_until("it started", || s.root.join("started").exists());
    waiting.kill().unwrap();
    waiting.wait().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let kid =
        s.json(&["ls"])["terminals"].as_array().unwrap().iter().find(|t| t["parent"] == p.as_str()).unwrap()["address"]
            .as_str()
            .unwrap()
            .to_string();
    assert_eq!(get(&s, &kid)["state"], "live");
    touch(&s, "go");
    wait_until("the exit note", || text(&s, &p).contains(&format!("parent-got:<h0x>{kid} exited (exit 5)")));
}

#[test]
fn events_that_came_together_with_the_reply_are_printed() {
    let s = Session::new();
    std::fs::create_dir_all(s.root.join("run/h0x-core")).unwrap();
    let event = json!({"jsonrpc": "2.0", "method": "event", "params": {"type": "turn", "terminal": "t1", "data": {}}});
    let reply = json!({"jsonrpc": "2.0", "id": 1, "result": {"terminals": []}});
    let both = format!("{reply}\n{event}\n");
    fake_core(&s.socket(), move |method| {
        Some((0, if method == "events.subscribe" { both.clone() } else { "{}\n".into() }))
    });
    let out = s.core(&["--json", "events"]);
    let printed = String::from_utf8(out.stdout).unwrap();
    let last = printed.lines().last().and_then(|l| serde_json::from_str::<Value>(l).ok());
    assert_eq!(last, Some(event), "{printed}");
}

#[test]
fn a_note_is_not_typed_into_a_pipe_whose_first_program_has_ended() {
    let mut s = session();
    s.env.push(("H0X_CORE_FOREGROUND_MS".into(), "50".into()));
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=idle; read -r l")));
    let p = common::run(&s, &["sh", "-m"]);
    s.json(&["send", &p, &agent]);
    wait_until("its report", || get(&s, &p)["reported"] == true);
    std::thread::sleep(Duration::from_millis(300)); // seen in front after its report
    s.json(&["send", &p, "leave"]);
    wait_until("the shell in front again", || get(&s, &p)["foreground"]["pid"] == get(&s, &p)["pid"]);
    s.json(&["send", &p, "true | sleep 60"]);
    wait_until("the pipe in front", || get(&s, &p)["foreground"]["pid"] != get(&s, &p)["pid"]);
    std::thread::sleep(Duration::from_millis(300));
    let kid = run(&s, &["--parent", &p], "r state=working; w news; r state=blocked; sleep 100");
    touch(&s, "news");
    wait_until("child blocked", || get(&s, &kid)["status"]["state"] == "blocked");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!text(&s, &p).contains("<h0x>"), "typed into it: {}", text(&s, &p));
}
