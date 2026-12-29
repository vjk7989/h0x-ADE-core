#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::{Framed, Viewer};
use common::*;
use h0x_core::wire;
use serde_json::{Value, json};
use std::io::BufRead;
use std::time::Duration;

fn wait_status(s: &Session, t: &str, state: &str) -> Value {
    let mut last = Value::Null;
    wait_until(&format!("{t} {state}"), || {
        last = get(s, t);
        last["status"]["state"] == state
    });
    last
}

#[test]
fn status_words_and_turns_are_kept_exactly_and_reset_on_exit() {
    let s = Session::new();
    let body = "r state=idle; w a; r state=working:app=fake:progress=40; w b; r state=done:msg=QWxsIGRvbmU=; w c; r state=working; w d; exit 3";
    let t = run(&s, &["sh", "-c", &script(&s, body)]);
    let rec = wait_status(&s, &t, "idle");
    assert_eq!((rec["turn"].as_u64(), rec["reported"].as_bool()), (Some(0), Some(true)));

    touch(&s, "a");
    let rec = wait_status(&s, &t, "working");
    assert_eq!((rec["status"]["app"].as_str(), rec["status"]["progress"].as_u64()), (Some("fake"), Some(40)));
    touch(&s, "b");
    let rec = wait_status(&s, &t, "done");
    assert_eq!((rec["status"]["msg"].as_str(), rec["turn"].as_u64()), (Some("All done"), Some(1)));
    assert!(rec["status"].get("app").is_none(), "a report replaces its record completely");

    touch(&s, "c");
    wait_status(&s, &t, "working");
    touch(&s, "d");
    wait_until("exit", || get(&s, &t)["state"] == "finished");
    let rec = get(&s, &t);
    assert!(rec["status"].is_null(), "exit resets status: {rec}");
    assert_eq!((rec["turn"].as_u64(), rec["exit_code"].as_i64()), (Some(2), Some(3)));
}

#[test]
fn events_arrive_in_order_after_a_snapshot() {
    let s = Session::new();
    let before = run(&s, &["sleep", "100"]);
    let mut conn = {
        s.json(&["server", "start"]);
        s.connect()
    };
    let sub = conn.call(1, "events.subscribe", json!({}));
    assert_eq!(sub["result"]["terminals"][0]["address"], before.as_str());
    let mut seq = sub["result"]["seq"].as_u64().unwrap();

    let t = run(&s, &["sh", "-c", &script(&s, "w a; r state=working; w b; r state=done; w c")]);
    s.json(&["label", &t, "role=x"]);
    touch(&s, "a");
    wait_status(&s, &t, "working");
    touch(&s, "b");
    wait_status(&s, &t, "done");
    touch(&s, "c");
    wait_until("finished", || get(&s, &t)["state"] == "finished");
    s.json(&["rm", &t]);

    let mut seen = Vec::new();
    while seen.last().map(String::as_str) != Some("removed") {
        // Foreground facts come about twice a second, for every terminal: tested on their own.
        let e = next_event(&mut conn, |m| m["method"] == "event" && m["params"]["type"] != "foreground");
        let p = &e["params"];
        assert_eq!(p["terminal"], t.as_str());
        assert!(p["seq"].as_u64().unwrap() > seq, "seq goes up");
        seq = p["seq"].as_u64().unwrap();
        seen.push(p["type"].as_str().unwrap().to_string());
    }
    // Exit resets only working, blocked and idle: this program ended on done, so no status event.
    assert_eq!(seen, ["created", "labels", "status", "status", "turn", "finished", "removed"]);
}

#[test]
fn filters_pick_terminals_by_address_or_label() {
    let s = Session::new();
    let a = run(&s, &["--label", "team=red", "sh", "-c", &script(&s, "w a; r state=working; sleep 100")]);
    let b = run(&s, &["sh", "-c", &script(&s, "w b; r state=working; sleep 100")]);
    s.json(&["server", "start"]);
    let mut by_addr = s.connect();
    by_addr.call(1, "events.subscribe", json!({"terminal": b}));
    let mut by_label = s.connect();
    let sub = by_label.call(1, "events.subscribe", json!({"labels": {"team": "red"}}));
    assert_eq!(sub["result"]["terminals"].as_array().unwrap().len(), 1);

    touch(&s, "a");
    touch(&s, "b");
    let e = next_event(&mut by_addr, |m| m["method"] == "event");
    assert_eq!(e["params"]["terminal"], b.as_str());
    let e = next_event(&mut by_label, |m| m["method"] == "event");
    assert_eq!(e["params"]["terminal"], a.as_str());

    let bad = s.connect().call(1, "events.subscribe", json!({"terminal": "t99"}));
    assert_eq!(bad["error"]["data"]["kind"], "not_found");
}

#[test]
fn a_subscriber_that_falls_behind_gets_missed_and_a_snapshot() {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_HEARTBEAT_MS".into(), "100".into()));
    s.json(&["server", "start"]);
    let mut slow = s.connect();
    slow.call(1, "events.subscribe", json!({}));
    // Flood events: every word change is told (progress and message updates are coalesced).
    let flood = script(
        &s,
        "i=0; while [ $i -lt 3000 ]; do r state=working; r state=idle; i=$((i+1)); done; r state=done; sleep 100",
    );
    let t = run(&s, &["sh", "-c", &flood]);
    wait_status(&s, &t, "done");

    // It gets `missed` (only once its queue filled), and ends up with the true final state.
    let finished_here = |x: &Value| x["address"] == t.as_str() && x["status"]["state"] == "done";
    let mut missed_at = None;
    let done = next_event(&mut slow, |m| {
        if m["method"] == "missed" {
            missed_at.get_or_insert(m["params"]["seq"].as_u64().unwrap());
        }
        (m["method"] == "event" && m["params"]["data"]["status"]["state"] == "done")
            || (m["method"] == "missed" && m["params"]["terminals"].as_array().unwrap().iter().any(finished_here))
    });
    let missed_at = missed_at.expect("never told it missed events");
    assert!(missed_at > h0x_core::events::PLAIN_QUEUE as u64, "behind too early: {missed_at}");
    let beat = next_event(&mut slow, |m| m["method"] == "heartbeat");
    assert!(beat["params"]["seq"].as_u64().unwrap() >= done["params"]["seq"].as_u64().unwrap());
}

#[test]
fn hc_events_prints_the_snapshot_then_one_line_per_event() {
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut child = s.cmd().arg("events").stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let snapshot: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert!(snapshot["terminals"].as_array().unwrap().is_empty());
    let t = run(&s, &["true"]);
    let created: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(
        (created["params"]["type"].as_str(), created["params"]["terminal"].as_str()),
        (Some("created"), Some(t.as_str()))
    );
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn framed_subscribers_get_events_on_their_own_channel() {
    let s = Session::new();
    let mut f = Framed::open(&s);
    let sub = f.call("events.subscribe", json!({}));
    let channel = sub["result"]["channel"].as_u64().unwrap() as u32;
    let t = run(&s, &["true"]);
    let mut text = String::new();
    while !text.contains("\"finished\"") {
        let (ch, kind, payload) = f.read(Duration::from_secs(10)).expect("event frame");
        if ch == channel && kind == wire::DATA {
            text.push_str(&String::from_utf8_lossy(&payload));
        }
    }
    assert!(text.contains(&format!("\"terminal\":\"{t}\"")) && text.contains("\"created\""));
}

#[test]
fn a_new_viewer_sees_the_status_and_7501_questions_are_answered_once() {
    let s = Session::new();
    let probe = script(
        &s,
        "r state=working:app=fake:id=job:msg=aGk=; r state=blocked:kind=question; w a; \
         stty raw -echo min 0 time 2; printf '\\033]7501;?\\033\\\\'; x=$(dd bs=64 count=1 2>/dev/null); \
         stty sane; printf '%s' \"$x\" | od -An -c | tr -d ' \\n'; echo; echo END; sleep 100",
    );
    let t = run(&s, &["sh", "-c", &probe]);
    wait_status(&s, &t, "blocked");
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({}));
    touch(&s, "a");
    v.shows("END");
    let reports = v.screen.take_status_reports();
    assert!(
        reports.iter().any(|r| r.id.is_empty() && r.state == "blocked" && r.kind == Some("question")),
        "{reports:?}"
    );
    assert!(reports.iter().any(|r| r.id == "job" && r.app == "fake" && r.message == "hi"), "{reports:?}");
    assert_eq!(v.text().matches("]7501;?").count(), 1, "answered once: {}", v.text());
    assert!(!String::from_utf8_lossy(&v.raw).contains("\x1b]7501;?\x1b\\"), "query reached the viewer");
}

#[test]
fn a_core_crash_does_not_count_old_turns_twice() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", &script(&s, "r state=working; w a; r state=done; sleep 100")]);
    wait_status(&s, &t, "working");
    touch(&s, "a");
    let done = wait_status(&s, &t, "done");
    assert_eq!(done["turn"], 1);
    assert!(done["status_ms"].as_u64().unwrap() >= done["created_ms"].as_u64().unwrap());
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    unsafe { libc::kill(core as i32, libc::SIGKILL) };
    wait_until("core gone", || !pid_alive(core));

    let rec = get(&s, &t);
    assert_eq!((rec["status"]["state"].as_str(), rec["turn"].as_u64()), (Some("done"), Some(1)));
    assert_eq!(rec["status_ms"], done["status_ms"], "nor move the time its status changed");
}

#[test]
fn what_a_child_sends_its_parent_is_its_last_report() {
    let s = Session::new();
    let parent = run(&s, &["sleep", "100"]);
    s.json(&["server", "start"]);
    let mut api = s.connect();
    let child = api.call(1, "terminal.run", json!({"argv": ["sleep", "100"], "caller": parent}))["result"]["address"]
        .as_str()
        .unwrap()
        .to_string();
    let grandchild =
        api.call(2, "terminal.run", json!({"argv": ["sleep", "100"], "caller": child}))["result"]["address"]
            .as_str()
            .unwrap()
            .to_string();
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"terminal": child}));

    // Not the user, not a child of the child, not text to someone else, nothing readable.
    for (to, caller, text) in [
        (&parent, None, "user"),
        (&parent, Some(&grandchild), "grandchild"),
        (&grandchild, Some(&child), "downwards"),
        (&parent, Some(&child), "\u{7}"),
    ] {
        let sent = api.call(3, "terminal.send", json!({"terminal": to, "text": text, "caller": caller}));
        assert!(sent["error"].is_null(), "{text}: {sent}");
    }
    assert!(get(&s, &child)["last_report"].is_null());

    for text in ["first", "password=hunter2zz\nsecond"] {
        api.call(4, "terminal.send", json!({"terminal": parent, "text": text, "caller": child}));
    }
    for want in ["first", "password=[redacted] second"] {
        let e = next_event(&mut events, |m| m["params"]["type"] == "report");
        assert_eq!(e["params"]["data"]["last_report"]["text"], want);
    }
    let kept = get(&s, &child)["last_report"].clone();
    assert_eq!(kept["text"], "password=[redacted] second");
    assert!(kept["ms"].as_u64().unwrap() > 0);

    s.json(&["server", "restart"]);
    assert_eq!(get(&s, &child)["last_report"], kept);
}

#[test]
fn a_report_tells_which_turn_it_was_sent_in() {
    let s = Session::new();
    let parent = run(&s, &["sleep", "100"]);
    s.json(&["server", "start"]);
    let mut api = s.connect();
    let body = script(&s, "r state=working; w a; r state=done; w b; r state=working; w c; r state=done; sleep 100");
    let child = api.call(1, "terminal.run", json!({"argv": ["sh", "-c", body], "caller": parent}))["result"]["address"]
        .as_str()
        .unwrap()
        .to_string();
    let turns = |rec: &Value| (rec["turn"].as_u64().unwrap(), rec["last_report"]["turn"].as_u64().unwrap());
    let mut send = |text: &str| {
        let sent = api.call(2, "terminal.send", json!({"terminal": parent, "text": text, "caller": child}));
        assert!(sent["error"].is_null(), "{sent}");
    };

    wait_status(&s, &child, "working");
    send("in the first turn");
    assert_eq!(turns(&get(&s, &child)), (0, 0));
    touch(&s, "a");
    assert_eq!(turns(&wait_status(&s, &child, "done")), (1, 0), "that turn was reported");
    touch(&s, "b");
    wait_status(&s, &child, "working");
    send("in the second turn");
    assert_eq!(turns(&get(&s, &child)), (1, 1));
    touch(&s, "c");
    assert_eq!(turns(&wait_status(&s, &child, "done")), (2, 1), "and so was this one");
}

#[test]
fn a_report_stays_when_others_send_or_the_send_is_empty_or_refused() {
    let s = Session::new();
    let parent = run(&s, &["sh", "-c", &script(&s, "w a; r state=blocked:kind=permission; sleep 100")]);
    let stranger = run(&s, &["sleep", "100"]);
    s.json(&["server", "start"]);
    let mut api = s.connect();
    let child = api.call(1, "terminal.run", json!({"argv": ["sleep", "100"], "caller": parent}))["result"]["address"]
        .as_str()
        .unwrap()
        .to_string();
    let mut send = |to: &str, caller: &str, text: &str, only_if: Option<&str>| {
        let params = json!({"terminal": to, "text": text, "caller": caller, "if": only_if});
        api.call(2, "terminal.send", params)["error"]["data"]["kind"].as_str().map(String::from)
    };

    assert_eq!(send(&parent, &child, "kept", None), None);
    let kept = get(&s, &child)["last_report"].clone();
    assert_eq!(kept["text"], "kept");
    for (to, caller, text) in [
        (&parent, &child, "\u{200B}\n"), // nothing readable
        (&parent, &stranger, "stranger"),
        (&child, &stranger, "stranger"),
        (&child, &parent, "parent"),
        (&parent, &parent, "itself"),
    ] {
        assert_eq!(send(to, caller, text, None), None, "{text:?}");
    }
    assert_eq!(send(&parent, &child, "refused", Some("working")).as_deref(), Some("status_mismatch"));
    touch(&s, "a");
    wait_status(&s, &parent, "blocked");
    assert_eq!(send(&parent, &child, "refused", None).as_deref(), Some("blocked"));

    assert_eq!(get(&s, &child)["last_report"], kept);
    for t in [&parent, &stranger] {
        assert!(get(&s, t)["last_report"].is_null(), "{t}");
    }
}

#[test]
fn a_report_to_a_parent_whose_agent_ended_is_kept_and_not_typed_at_its_shell() {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_FOREGROUND_MS".into(), "50".into()));
    s.env.push(("H0X_CORE_STARTED_MS".into(), "300".into()));
    let body = "r state=idle; while read -r l; do echo \"got:$l\"; [ \"$l\" = leave ] && exit; done";
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, body)));
    let parent = run(&s, &["sh", "-m"]);
    let child = run(&s, &["--parent", &parent, "sleep", "100"]);
    let stranger = run(&s, &["sleep", "100"]);
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"terminal": child}));
    let mut api = s.connect();
    let mut send = |caller: &str, text: &str, force: bool| {
        let params = json!({"terminal": parent, "text": text, "caller": caller, "force": force});
        api.call(2, "terminal.send", params)["error"]["data"]["kind"].as_str().map(String::from)
    };
    let creates = |name: &str| format!("touch {}", s.root.join(name).display());
    let created = |name: &str| s.root.join(name).exists();
    let agent_starts = || {
        s.json(&["send", &parent, &agent]);
        wait_until("the agent in front", || {
            let t = get(&s, &parent);
            t["foreground"]["argv"].as_array().is_some_and(|argv| argv.contains(&json!(agent))) && t["reported"] == true
        });
    };

    // A shell that never had an agent: typed.
    wait_until("the shell in front", || get(&s, &parent)["foreground"]["pid"] == get(&s, &parent)["pid"]);
    assert_eq!(send(&child, &creates("before"), false), None);
    wait_until("the shell runs it", || created("before"));

    agent_starts();
    assert_eq!(send(&child, "hello", false), None);
    wait_until("the agent reads it", || text(&s, &parent).contains("got:hello"));
    assert_eq!(send(&child, "leave", false), None);
    wait_until("the shell in front again", || get(&s, &parent)["foreground"]["pid"] == get(&s, &parent)["pid"]);

    let refused = creates("refused");
    assert_eq!(send(&child, &refused, false).as_deref(), Some("at_shell"));
    next_event(&mut events, |m| {
        m["params"]["type"] == "report" && m["params"]["data"]["last_report"]["text"] == refused
    });
    assert_eq!(get(&s, &child)["last_report"]["text"], refused);
    // Someone who is not its child, and `force`: typed. The shell runs its lines in order.
    assert_eq!(send(&stranger, &creates("stranger"), false), None);
    wait_until("the stranger's line", || created("stranger"));
    assert_eq!(send(&child, &creates("forced"), true), None);
    wait_until("the forced line", || created("forced"));
    assert!(!created("refused"), "{}", text(&s, &parent));

    agent_starts();
    assert_eq!(send(&child, "once more", false), None);
    wait_until("the new agent reads it", || text(&s, &parent).contains("got:once more"));
}
