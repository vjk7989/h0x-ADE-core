use super::*;
use crate::events::{Filter, Sink};
use crate::paths::Paths;
use std::sync::atomic::AtomicBool;

#[tokio::test]
async fn a_send_on_an_already_closed_line_fails_without_waiting() {
    for writer_gone in [false, true] {
        let (frames, mut rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({}));
        if writer_gone {
            rx.close();
        } else {
            line.close(); // The writer may not have finished shutting down yet.
        }
        let sent = tokio::time::timeout(
            Duration::from_millis(200),
            line.call("away", "terminal.send", json!({"terminal": "t1", "text": "hi"}), Duration::from_secs(30)),
        )
        .await
        .expect("a closed transport must not hold a send");
        assert!(sent.unwrap_err().message.contains("lost the line"));
        assert!(lock(&line.pending).is_empty());
    }
}

#[tokio::test]
async fn a_held_remote_send_stops_when_its_caller_cancels_and_tells_the_machine() {
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        flag.store(true, Ordering::Relaxed);
    });
    // A forwarded send has no deadline of its own: only the line or its caller ends it.
    let sent = tokio::time::timeout(
        Duration::from_secs(2),
        crate::server::SEND_CANCELLED.scope(
            cancelled,
            line.call("away", "terminal.send", json!({"terminal": "t1", "text": "hi"}), Duration::MAX),
        ),
    )
    .await
    .expect("a cancelled send must not wait for its deadline");
    assert_eq!(sent.unwrap_err().kind, "cancelled");
    assert!(lock(&line.pending).is_empty());
    let mut told = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        told.push(String::from_utf8_lossy(&frame).into_owned());
    }
    assert!(told.iter().any(|f| f.contains("$/cancelRequest")), "{told:?}");

    // Other calls ignore the cancelled flag and keep their deadline.
    let flag = Arc::new(AtomicBool::new(true));
    let keys = crate::server::SEND_CANCELLED
        .scope(flag, line.call("away", "terminal.keys", json!({"terminal": "t1"}), Duration::from_millis(100)))
        .await;
    assert!(keys.unwrap_err().message.contains("didn't answer"));
    // An unanswered send outside any caller scope times out with a read-first hint.
    let sent = line.call("away", "terminal.send", json!({"terminal": "t1"}), Duration::from_millis(100)).await;
    assert!(sent.unwrap_err().hint.contains("h0x-core read"));
}

#[test]
fn automatic_input_requires_support_at_every_hop() {
    for features in [json!([]), json!(["automatic_input"])] {
        let (frames, _rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({"features": features}));
        for reply in [json!({}), json!({"automatic_input": false}), json!({"automatic_input": true})] {
            assert_eq!(
                automatic_input(&line, &reply),
                !features.as_array().unwrap().is_empty() && reply["automatic_input"] == true
            );
        }
    }
}

#[tokio::test]
async fn automatic_input_survives_relays_but_not_a_capability_downgrade() {
    for (feature, confirmed) in [(false, true), (true, false), (true, true)] {
        let root = crate::platform::test_scratch().join(format!(
            "h0x-core-automatic-relay-{}-{}",
            std::process::id(),
            crate::platform::random_hex()
        ));
        let paths = Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
        let machine = Machine {
            name: "away".into(),
            target: "away".into(),
            via: false,
            temporary: false,
            session: None,
            id: "remote".into(),
            host: "away".into(),
            version: "test".into(),
            line_key: None,
        };
        let conn = Arc::new(Conn::default());
        conn.with(|out| out.open(7));
        let (old_frames, mut old_rx) = mpsc::unbounded_channel();
        core.lock().relayed.insert(
            (conn_key(&conn), 7),
            Relayed {
                active_at: std::time::Instant::now(),
                automatic_input: true,
                line: Line::new(old_frames, &json!({"features": ["automatic_input"]})),
                there: 9,
                conn: conn.clone(),
                machine: machine.id.clone(),
                terminal: "t1".into(),
                params: json!({"terminal": "t1"}),
                size_pending: false,
            },
        );
        assert!(relay_in(&core, &conn, 7, wire::AUTOMATIC_INPUT, b"\x1b"));
        let frame = old_rx.recv().await.unwrap();
        assert_eq!(frame, wire::encode(9, wire::AUTOMATIC_INPUT, b"\x1b"));
        let (frames, mut rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({"features": if feature { vec!["automatic_input"] } else { vec![] }}));
        let task = tokio::spawn(reattach(core.clone(), machine, line.clone()));
        let request = rx.recv().await.unwrap();
        let request: Value = serde_json::from_slice(&request[wire::HEADER..]).unwrap();
        line.take_reply(json!({"id": request["id"], "result": {"channel": 10, "automatic_input": confirmed}}));
        task.await.unwrap();
        if feature && confirmed {
            assert!(core.lock().relayed.contains_key(&(conn_key(&conn), 7)));
            assert!(relay_in(&core, &conn, 7, wire::AUTOMATIC_INPUT, b"[48;24;80t"));
            assert_eq!(rx.recv().await.unwrap(), wire::encode(10, wire::AUTOMATIC_INPUT, b"[48;24;80t"));
        } else {
            assert!(!core.lock().relayed.contains_key(&(conn_key(&conn), 7)));
            assert!(!lock(&line.streams).contains_key(&10));
            assert_eq!(rx.recv().await.unwrap(), wire::encode(10, wire::CLOSE, b""));
            let close = conn.outbox().next_frame().unwrap();
            assert_eq!(close[4], wire::CLOSE);
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn reattach_applies_missed_sizes_without_replaying_delivered_activity() {
    let root = crate::platform::test_scratch().join(format!("h0x-core-reattach-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap();
    let conn = Arc::new(Conn::default());
    let (old_frames, _old_rx) = mpsc::unbounded_channel();
    let old = Line::new(old_frames, &json!({}));
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let now = std::time::Instant::now();
    for (ch, active_at, target, via) in
        [(7, now - Duration::from_secs(1), "t1", &old), (8, now, "t1", &old), (9, now, "t2", &line)]
    {
        core.lock().relayed.insert(
            (conn_key(&conn), ch),
            Relayed {
                active_at,
                automatic_input: false,
                line: via.clone(),
                there: ch,
                conn: conn.clone(),
                machine: machine.id.clone(),
                terminal: target.into(),
                params: json!({"terminal": target, "cols": 80, "rows": 24}),
                size_pending: false,
            },
        );
    }
    let task = tokio::spawn(reattach(core.clone(), machine, line.clone()));
    let frame = rx.recv().await.unwrap();
    let first: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
    let size = [132, 0, 45, 0];
    assert!(relay_in(&core, &conn, 7, wire::RESIZE, &size));
    line.take_reply(json!({"id": first["id"], "result": {"channel": 17}}));
    assert_eq!(rx.recv().await.unwrap(), wire::encode(17, wire::RESIZE, &size));
    let frame = rx.recv().await.unwrap();
    let second: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
    let missed = [90, 0, 30, 0];
    assert!(relay_in(&core, &conn, 8, wire::RESIZE, &missed));
    assert!(relay_in(&core, &conn, 7, wire::FOCUS, &[1]));
    assert!(relay_in(&core, &conn, 9, wire::RESIZE, &size));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::FOCUS, &[1]));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(9, wire::RESIZE, &size));
    line.take_reply(json!({"id": second["id"], "result": {"channel": 18}}));
    task.await.unwrap();
    assert!(rx.try_recv().is_err(), "a newer viewer is already in control and B was never disconnected");
    {
        let st = core.lock();
        assert_eq!(st.relayed[&(conn_key(&conn), 7)].params["cols"], 132);
        assert_eq!(st.relayed[&(conn_key(&conn), 8)].params["cols"], 90);
    }
    assert!(relay_in(&core, &conn, 8, wire::FOCUS, &[1]));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(18, wire::RESIZE, &missed));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(18, wire::FOCUS, &[1]));
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn reconnect_rejects_downgrade_before_mapping_fallback_data() {
    for stalled in [false, true] {
        // The immediate relay is capable, but its deeper path has downgraded.
        let (frames, mut rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({"features": ["resize_notifications"]}));
        let conn = Arc::new(Conn::default());
        conn.with(|out| {
            out.open(7);
            if stalled {
                out.data(7, &vec![120; wire::WINDOW]);
                while out.next_frame().is_some() {}
            }
        });
        let calling = line.clone();
        let sink = conn.clone();
        let task = tokio::spawn(async move {
            calling
                .call_into(
                    "relay",
                    "terminal.attach",
                    json!({"observe": true, "resumed": true, "resize_notifications": true}),
                    Some(((sink, 7), true)),
                    Duration::from_secs(1),
                )
                .await
        });
        let request = rx.recv().await.unwrap();
        let request: Value = serde_json::from_slice(&request[wire::HEADER..]).unwrap();
        line.take_reply(json!({"id": request["id"], "result": {"channel": 9, "resize_notifications": false}}));
        // Model buffered DATA consumed before the awakened caller can run.
        if let Some((sink, here)) = lock(&line.streams).get(&9) {
            sink.with(|out| {
                out.data(*here, b"unsupported fallback paint");
            });
        }
        assert!(task.await.unwrap().is_err(), "downgraded reattach must be rejected");
        conn.with(|out| {
            assert_eq!(out.queued(7), 0, "rejected fallback DATA must not enter the downstream queue");
            out.close(7, b"");
            let frame = out.next_frame().expect("CLOSE must not wait for credit");
            assert_eq!(wire::decode_header(frame[..wire::HEADER].try_into().unwrap()).unwrap().1, wire::CLOSE);
            assert!(out.next_frame().is_none());
        });
        assert!(!lock(&line.streams).contains_key(&9), "rejected stream must never be mapped");
    }
}

#[tokio::test]
async fn failed_reattach_drains_pending_data_before_close() {
    let root = crate::platform::test_scratch().join(format!(
        "h0x-core-reattach-drain-{}-{}",
        std::process::id(),
        crate::platform::random_hex()
    ));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine = Machine {
        name: "away".into(),
        target: "away".into(),
        via: false,
        temporary: false,
        session: None,
        id: "remote".into(),
        host: "away".into(),
        version: "test".into(),
        line_key: None,
    };
    let conn = Arc::new(Conn::default());
    conn.with(|out| {
        out.open(7);
        assert!(out.data(7, &vec![b'x'; wire::WINDOW]));
        while out.next_frame().is_some() {}
        assert!(out.data(7, b"last output before the line dropped"));
        assert!(out.next_frame().is_none(), "pending output must wait for credit");
    });
    let (old_frames, old_rx) = mpsc::unbounded_channel();
    let old_line = Line::new(old_frames, &json!({}));
    core.lock().relayed.insert(
        (conn_key(&conn), 7),
        Relayed {
            active_at: std::time::Instant::now(),
            automatic_input: true,
            line: old_line,
            there: 9,
            conn: conn.clone(),
            machine: machine.id.clone(),
            terminal: "t1".into(),
            params: json!({"terminal": "t1"}),
            size_pending: false,
        },
    );
    drop(old_rx); // The viewer survives its old line.
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let task = tokio::spawn(reattach(core.clone(), machine, line.clone()));
    let request = rx.recv().await.unwrap();
    let request: Value = serde_json::from_slice(&request[wire::HEADER..]).unwrap();
    assert_eq!(request["method"], "terminal.attach");
    line.take_reply(crate::rpc::response(
        request["id"].clone(),
        Err(RpcError::new("finished", "terminal finished", "")),
    ));
    task.await.unwrap();
    assert!(core.lock().relayed.is_empty());
    conn.with(|out| {
        out.credit(7, wire::WINDOW);
        let data = out.next_frame().expect("queued output before CLOSE");
        assert_eq!(wire::decode_header(data[..wire::HEADER].try_into().unwrap()).unwrap().1, wire::DATA);
        assert_eq!(&data[wire::HEADER..], b"last output before the line dropped");
        let close = out.next_frame().expect("CLOSE after queued output");
        assert_eq!(wire::decode_header(close[..wire::HEADER].try_into().unwrap()).unwrap().1, wire::CLOSE);
        assert!(out.next_frame().is_none());
    });
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn remote_misses_and_renames_keep_subscribers_on_the_current_machine() {
    let root = crate::platform::test_scratch().join(format!(
        "h0x-core-doc-missed-{}-{}",
        std::process::id(),
        crate::platform::random_hex()
    ));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine = Machine {
        name: "rohan".into(),
        target: "rohan".into(),
        via: false,
        temporary: false,
        session: None,
        id: "remote".into(),
        host: "rohan".into(),
        version: "test".into(),
        line_key: None,
    };
    let (tx, mut rx) = mpsc::channel(4);
    let (filtered_tx, mut filtered_rx) = mpsc::channel(4);
    {
        let mut st = core.lock();
        st.events.seq = 7;
        st.machines.push(machine.clone());
        core.subscribe(&mut st, Filter::default(), Sink::Plain { tx, behind: Arc::new(AtomicBool::new(false)) });
        core.subscribe(
            &mut st,
            Filter { terminal: Some("t1".into()), ..Default::default() },
            Sink::Plain { tx: filtered_tx, behind: Arc::new(AtomicBool::new(false)) },
        );
    }
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    mirror_events(&core, &machine, &line, b"{\"method\":\"missed\",\"params\":{\"seq\":9999,\"terminals\":[]}}\n");
    let msg: Value = serde_json::from_str(&rx.try_recv().expect("local missed notification")).unwrap();
    assert_eq!(msg["method"], "missed");
    assert_eq!(msg["params"]["seq"], 7);
    assert!(filtered_rx.try_recv().is_err());
    mirror_replace(&core, &machine, vec![json!({"address":"t1", "state":"live", "status":{"state":"working"}})]);
    rx.try_recv().unwrap();
    let conn = Arc::new(Conn::default());
    conn.with(|out| {
        out.open(1);
        assert!(out.data_lines(1, &vec![b'\n'; wire::MAX_PENDING]));
    });
    {
        let mut st = core.lock();
        core.subscribe(
            &mut st,
            Filter { terminal: Some("renamed/t1".into()), ..Default::default() },
            Sink::Framed { conn: conn.clone(), channel: 1 },
        );
        st.machines[0].name = "renamed".into();
        rename_mirror(&core, &mut st, &machine.id, "rohan", "renamed");
    }
    let mut bytes = Vec::new();
    conn.with(|out| {
        while let Some(frame) = out.next_frame() {
            bytes.extend_from_slice(&frame[wire::HEADER..]);
        }
    });
    let missed = bytes
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find(|line| line["method"] == "missed")
        .expect("backpressure snapshot");
    assert_eq!(missed["params"]["terminals"][0]["address"], "renamed/t1");
    let removed: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    let created: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(removed["params"]["terminal"], "rohan/t1");
    assert_eq!(removed["params"]["type"], "removed");
    assert_eq!(created["params"]["terminal"], "renamed/t1");
    assert_eq!(created["params"]["data"]["status"]["state"], "working");
    mirror_events(&core, &machine, &line, b"{\"method\":\"event\",\"params\":{\"type\":\"status\",\"terminal\":\"t1\",\"data\":{\"status\":{\"state\":\"blocked\"}}}}\n");
    let status: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(status["params"]["terminal"], "renamed/t1");
    assert_eq!(core.lock().mirrors[&machine.id]["renamed/t1"]["status"]["state"], "blocked");
    core.lock().machines.clear();
    mirror_event(&core, &machine, json!({"type": "doc", "data": {"name": "app", "version": 1}}));
    assert!(rx.try_recv().is_err(), "removed machines must not emit doc events");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

/// A core here (`here`) that has added `rohan`, with terminals t1 and t2.
fn here_with_rohan(tag: &str) -> (Arc<Core>, std::path::PathBuf, Machine) {
    let root = crate::platform::test_scratch().join(format!(
        "h0x-core-{tag}-{}-{}",
        std::process::id(),
        crate::platform::random_hex()
    ));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine = Machine {
        name: "rohan".into(),
        target: "rohan".into(),
        via: false,
        temporary: false,
        session: None,
        id: "remote".into(),
        host: "rohan".into(),
        version: "test".into(),
        line_key: None,
    };
    {
        let mut st = core.lock();
        st.machines.push(machine.clone());
        for _ in 0..2 {
            let new = crate::terminals::NewTerminal { argv: vec!["x".into()], ..Default::default() };
            st.reg.create(new, 0).unwrap();
        }
    }
    (core, root, machine)
}

#[tokio::test]
async fn a_machine_gets_a_say_only_over_the_terminal_that_called_it() {
    let (core, root, machine) = here_with_rohan("run-grant");
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({"features": ["shell"]}));
    core.lock().lines.insert(machine.id.clone(), LineState::Connected(line.clone()));
    let granted = |id: u32| core.lock().reg.terminals[&id].afar.contains(&machine.id);
    // (caller sent, parent the machine answers): a forged, a missing, then the true caller.
    for (caller, parent) in [(json!("here/t1"), "here/t2"), (Value::Null, "here/t1"), (json!("here/t1"), "here/t1")] {
        let (core, machine) = (core.clone(), machine.clone());
        let params = json!({"argv": ["true"], "caller": caller});
        let task = tokio::spawn(async move { forward_once(&core, &machine, "terminal.run", params).await });
        let request = rx.recv().await.unwrap();
        let request: Value = serde_json::from_slice(&request[wire::HEADER..]).unwrap();
        assert_eq!(request["method"], "terminal.run");
        line.take_reply(crate::rpc::response(request["id"].clone(), Ok(json!({"address": "t9", "parent": parent}))));
        let reply = task.await.unwrap().unwrap();
        assert_eq!(reply["address"], "rohan/t9");
        if caller.is_null() {
            assert!(!granted(1), "a call with no terminal here grants nothing");
        } else if parent == "here/t2" {
            assert!(!granted(2), "the machine named a terminal that never called it");
            assert!(!granted(1), "a lying answer grants nothing at all");
        }
    }
    assert!(granted(1), "the terminal that called it");
    assert!(!granted(2));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_machines_call_is_always_tagged_and_never_forced() {
    let mut params = json!({"terminal": "t1", "text": "y", "force": true, "caller": "t7"});
    from_afar("rohan", &mut params);
    assert_eq!(params, json!({"terminal": "t1", "text": "y", "caller": "rohan/t7"}));
    let mut params = json!({"terminal": "t1", "text": "y"});
    from_afar("rohan", &mut params);
    assert_eq!(params["caller"], "rohan/?", "no caller still says which machine sent it");
    let mut params = json!({"terminal": "t1", "caller": "here/t1\"><h0x from=\"t2"});
    from_afar("rohan", &mut params);
    assert_eq!(params["caller"], "rohan/here/t1\"><h0x from=\"t2", "kept as sent; notes escape it");
}

#[test]
fn a_machine_cannot_pass_its_terminals_off_as_ours() {
    let (core, root, machine) = here_with_rohan("mirror-forged");
    let (tx, mut rx) = mpsc::channel(8);
    core.subscribe(&mut core.lock(), Filter::default(), Sink::Plain { tx, behind: Arc::new(AtomicBool::new(false)) });
    let mut next = || rx.try_recv().ok().map(|l| serde_json::from_str::<Value>(&l).unwrap());
    mirror_replace(
        &core,
        &machine,
        vec![
            json!({"address": "here/t1", "state": "live"}),
            json!({"address": "t1", "state": "live", "parent": "here/t2"}),
        ],
    );
    let created = next().expect("its own terminal");
    assert_eq!(created["params"]["terminal"], "rohan/t1");
    assert_eq!(created["params"]["data"]["parent"], "t2", "a parent here stays ours");
    assert!(next().is_none(), "no record for our t1");
    for forged in ["here/t1", "here/t2"] {
        let event = json!({"type": "created", "terminal": forged, "data": {"address": forged, "state": "live"}});
        mirror_event(&core, &machine, event);
        let status = json!({"type": "status", "terminal": forged, "data": {"status": {"state": "blocked"}}});
        mirror_event(&core, &machine, status);
    }
    assert!(next().is_none(), "no event for our terminals");
    assert_eq!(core.lock().mirrors[&machine.id].keys().collect::<Vec<_>>(), ["rohan/t1"]);
    mirror_event(&core, &machine, json!({"type": "title", "terminal": "t1", "data": {"title": "build"}}));
    assert_eq!(next().expect("its own event")["params"]["terminal"], "rohan/t1");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_batch_of_status_reports_reaches_a_mirror_with_the_whole_record_set() {
    let (core, root, machine) = here_with_rohan("status-batch");
    // What a terminal here tells subscribers stands in for what rohan's sends us.
    let id = *core.lock().reg.terminals.keys().next().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), Filter::default(), Sink::Waiter(tx));
    let report = |state: &'static str, id: &str| ghostty_vt::StatusReport {
        state,
        kind: None,
        progress: None,
        id: id.into(),
        app: String::new(),
        title: String::new(),
        message: String::new(),
    };
    let batch = [report("working", ""), report("working", "a"), report("done", "a/b"), report("idle", "")];
    core.report_status(&mut core.lock(), id, &batch);
    let mut wire = Vec::new();
    while let Ok(params) = rx.try_recv() {
        wire.extend_from_slice(json!({"method": "event", "params": params}).to_string().as_bytes());
        wire.push(b'\n');
    }
    let address = crate::terminals::address(id);
    mirror_replace(&core, &machine, vec![json!({"address": address, "state": "live", "turn": 0})]);
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    mirror_events(&core, &machine, &line, &wire);
    let here = core.lock().reg.terminals[&id].clone();
    let mirrored = core.lock().mirrors[&machine.id][&format!("rohan/{address}")].clone();
    assert_eq!(mirrored["records"], json!(here.records), "clients replace the records with the event's");
    assert_eq!(mirrored["records"].as_object().map(|r| r.len()), Some(2));
    assert_eq!((mirrored["status"]["state"].as_str(), mirrored["turn"].as_u64()), (Some("idle"), Some(1)));
    assert_eq!(mirrored["reported"], true);
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_mirror_takes_each_report_whole_and_changes_nothing_else() {
    // From a core too old to have sent one: no such field yet.
    let mut record = json!({"address": "rohan/t2", "state": "live", "turn": 4});
    for (text, turn) in [("first", 3), ("second", 4)] {
        let report = json!({"text": text, "ms": 7, "turn": turn});
        apply(&mut record, "report", &json!({"last_report": report}));
        assert_eq!(record, json!({"address": "rohan/t2", "state": "live", "turn": 4, "last_report": report}));
    }
}

#[test]
fn the_line_lost_notice_shows_even_if_the_line_dropped_mid_sequence() {
    let mut screen = ghostty_vt::Terminal::new(80, 24, 0);
    screen.write(b"\x1b_Gm=1;AAAA");
    screen.write(lost_notice("rohan").as_bytes());
    assert!(screen.plain_text().contains("[line to rohan lost"));
}

#[tokio::test]
async fn provisional_grants_survive_only_successful_or_ambiguous_launches() {
    let root = crate::platform::test_scratch().join(format!("h0x-core-run-grants-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap();
    let failed = || Err(RpcError::new("spawn_failed", "bad program", ""));
    for (first, second, retained) in [
        (Some(failed()), Some(failed()), false),
        (Some(failed()), Some(Ok(json!({}))), true),
        (Some(Ok(json!({}))), Some(failed()), true),
        (Some(failed()), None, true), // The forwarding future was cancelled.
        (Some(failed()), Some(Err(RpcError::new("unavailable", "lost the line", ""))), true),
        (Some(failed()), Some(Err(RpcError::new("spawn_failed", "the holder did not answer", ""))), true),
        (Some(failed()), Some(Err(RpcError::new("internal", "cannot save terminals", ""))), true),
    ] {
        let parent = core
            .lock()
            .reg
            .create(crate::terminals::NewTerminal { argv: vec!["true".into()], ..Default::default() }, 0)
            .unwrap();
        let params = json!({"caller": format!("here/{}", crate::terminals::address(parent))});
        let a = RunGrant::start(&core, &machine, "terminal.run", &params).unwrap();
        let b = RunGrant::start(&core, &machine, "terminal.run", &params).unwrap();
        a.answered(&first.unwrap());
        assert!(core.lock().reg.terminals[&parent].afar.contains("away"), "another run still needs the grant");
        match second {
            Some(result) => b.answered(&result),
            None => drop(b),
        }
        assert_eq!(core.lock().reg.terminals[&parent].afar.contains("away"), retained);
        if retained {
            assert!(RunGrant::start(&core, &machine, "terminal.run", &params).is_none());
            assert!(core.lock().reg.terminals[&parent].afar.contains("away"));
        }
        assert!(core.lock().afar_runs.is_empty());
    }
    core.flush_saved().await.unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

fn grant_core(name: &str) -> (Arc<Core>, Machine, std::path::PathBuf) {
    let root = crate::platform::test_scratch().join(format!("h0x-core-{name}-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap();
    (core, machine, root)
}

#[tokio::test]
async fn only_a_run_this_core_asked_for_gets_a_grant() {
    let (core, machine, root) = grant_core("run-grant-none");
    let parent = core
        .lock()
        .reg
        .create(crate::terminals::NewTerminal { argv: vec!["true".into()], ..Default::default() }, 0)
        .unwrap();
    let caller = format!("here/{}", crate::terminals::address(parent));
    for (method, params) in [
        ("terminal.send", json!({"caller": caller})),
        ("terminal.run", json!({"caller": caller, "no_parent": true})),
        ("terminal.run", json!({"caller": caller, "parent": "t9"})),
        ("terminal.run", json!({})),
        ("terminal.run", json!({"caller": null})),
        ("terminal.run", json!({"caller": crate::terminals::address(parent)})),
        ("terminal.run", json!({"caller": format!("elsewhere/{}", crate::terminals::address(parent))})),
        ("terminal.run", json!({"caller": "here/ppid:12"})),
        ("terminal.run", json!({"caller": "here/t9999"})),
    ] {
        assert!(RunGrant::start(&core, &machine, method, &params).is_none(), "{method} {params}");
        assert!(core.lock().afar_runs.is_empty(), "{method} {params}");
        assert!(core.lock().reg.terminals[&parent].afar.is_empty(), "{method} {params}");
    }
    // `no_parent: false` is no opt-out.
    let grant = RunGrant::start(&core, &machine, "terminal.run", &json!({"caller": caller, "no_parent": false}));
    assert!(grant.is_some());
    drop(grant);
    core.flush_saved().await.unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_single_run_that_proves_nothing_started_removes_its_grant() {
    let (core, machine, root) = grant_core("run-grant-one");
    let err = |kind: &str, message: &str| Err(RpcError::new(kind, message, ""));
    for (result, retained) in [
        (Ok(json!({})), true),
        (err("invalid_params", "bad"), false),
        (err("name_taken", "x"), false),
        (err("machine_unknown", "x"), false),
        (err("unknown_method", "x"), false),
        (err("unavailable", "the core is stopping"), false),
        (err("unavailable", "no holder: cannot start"), false),
        (err("unavailable", "this core has used every terminal id"), false),
        (err("unavailable", "registry persistence timed out; the operation may already have completed"), true),
        (err("unavailable", "the core is stopping soon"), true),
        (err("spawn_failed", "the holder did not answer"), true),
        (err("needs_update", "older"), true),
        (err("timeout", "x"), true),
    ] {
        let parent = core
            .lock()
            .reg
            .create(crate::terminals::NewTerminal { argv: vec!["true".into()], ..Default::default() }, 0)
            .unwrap();
        let params = json!({"caller": format!("here/{}", crate::terminals::address(parent))});
        let grant = RunGrant::start(&core, &machine, "terminal.run", &params).unwrap();
        assert!(core.lock().reg.terminals[&parent].afar.contains("away"), "granted before the reply");
        let label = format!("{result:?}");
        grant.answered(&result);
        assert_eq!(core.lock().reg.terminals[&parent].afar.contains("away"), retained, "{label}");
        assert!(core.lock().afar_runs.is_empty(), "{label}");
    }
    core.flush_saved().await.unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_failed_run_never_revokes_a_grant_that_was_already_permanent() {
    let (core, machine, root) = grant_core("run-grant-kept");
    let parent = core
        .lock()
        .reg
        .create(crate::terminals::NewTerminal { argv: vec!["true".into()], ..Default::default() }, 0)
        .unwrap();
    core.lock().reg.terminals.get_mut(&parent).unwrap().afar.insert("away".into());
    let params = json!({"caller": format!("here/{}", crate::terminals::address(parent))});
    assert!(RunGrant::start(&core, &machine, "terminal.run", &params).is_none(), "nothing provisional to track");
    assert!(core.lock().reg.terminals[&parent].afar.contains("away"));
    // The parent removed while its run was in flight: dropping the grant is harmless.
    let other = core
        .lock()
        .reg
        .create(crate::terminals::NewTerminal { argv: vec!["true".into()], ..Default::default() }, 0)
        .unwrap();
    let params = json!({"caller": format!("here/{}", crate::terminals::address(other))});
    let grant = RunGrant::start(&core, &machine, "terminal.run", &params).unwrap();
    core.lock().reg.terminals.remove(&other);
    grant.answered(&Err(RpcError::new("invalid_params", "bad", "")));
    assert!(core.lock().afar_runs.is_empty());
    core.flush_saved().await.unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_returning_viewer_sends_its_missed_size_once_on_its_first_activity() {
    let (core, machine, root) = grant_core("size-pending");
    let conn = Arc::new(Conn::default());
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let insert = |observe: bool| {
        core.lock().relayed.insert(
            (conn_key(&conn), 7),
            Relayed {
                active_at: std::time::Instant::now(),
                automatic_input: false,
                line: line.clone(),
                there: 17,
                conn: conn.clone(),
                machine: machine.id.clone(),
                terminal: "t1".into(),
                params: json!({"terminal": "t1", "cols": 90, "rows": 30, "observe": observe}),
                size_pending: true,
            },
        );
    };
    let size = wire::encode(17, wire::RESIZE, &[90, 0, 30, 0]);
    insert(false);
    // Not activity: a focus loss, an empty focus, or a malformed resize.
    for (kind, payload) in [(wire::FOCUS, &[0u8][..]), (wire::FOCUS, &[][..]), (wire::RESIZE, &[1, 0, 2][..])] {
        assert!(relay_in(&core, &conn, 7, kind, payload));
        assert_eq!(rx.try_recv().unwrap(), wire::encode(17, kind, payload), "only the frame itself");
        assert!(rx.try_recv().is_err());
    }
    assert!(core.lock().relayed[&(conn_key(&conn), 7)].size_pending);
    assert!(relay_in(&core, &conn, 7, wire::DATA, b"x"));
    assert_eq!(rx.try_recv().unwrap(), size, "the missed size first");
    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::DATA, b"x"));
    assert!(relay_in(&core, &conn, 7, wire::DATA, b"y"));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::DATA, b"y"), "sent once only");
    assert!(rx.try_recv().is_err());

    // A resize of its own replaces the missed one.
    insert(false);
    let own = [100, 0, 40, 0];
    assert!(relay_in(&core, &conn, 7, wire::RESIZE, &own));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::RESIZE, &own));
    assert!(relay_in(&core, &conn, 7, wire::DATA, b"z"));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::DATA, b"z"));
    assert!(rx.try_recv().is_err());

    // An observer's typing is no claim on the size.
    insert(true);
    let before = core.lock().relayed[&(conn_key(&conn), 7)].active_at;
    assert!(relay_in(&core, &conn, 7, wire::FOCUS, &[1]));
    assert_eq!(rx.try_recv().unwrap(), wire::encode(17, wire::FOCUS, &[1]));
    assert!(rx.try_recv().is_err());
    assert_eq!(core.lock().relayed[&(conn_key(&conn), 7)].active_at, before);

    assert!(!relay_in(&core, &conn, 8, wire::DATA, b"x"), "not relayed");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_line_lost_notice_survives_any_cut_sequence_and_odd_names() {
    for cut in [&b"\x1b"[..], b"\x1b[", b"\x1b[38;2;1", b"\x1b]0;title", b"\x1bP1$r", b"\x1b_Gm=1;"] {
        let mut screen = ghostty_vt::Terminal::new(80, 24, 0);
        screen.write(cut);
        screen.write(lost_notice("rohan").as_bytes());
        assert!(screen.plain_text().contains("[line to rohan lost; reconnecting...]"), "{cut:?}");
    }
    assert!(lost_notice("").starts_with('\x18'));
    assert!(lost_notice("my-box.lan").contains("[line to my-box.lan lost"));
}

#[test]
fn login_retries_back_off_to_ten_minutes_and_stay_there() {
    let secs = |attempt| login_backoff(attempt).as_secs();
    assert_eq!((secs(0), secs(1), secs(2)), (120, 300, 600));
    assert_eq!((secs(3), secs(1000), secs(u32::MAX)), (600, 600, 600));
}

#[tokio::test]
async fn worktree_calls_go_to_the_machine_named_by_on_without_it() {
    let root = crate::platform::test_scratch().join(format!("h0x-core-wt-route-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away-id", "host": "away", "version": "test"
    }))
    .unwrap();
    core.lock().machines.push(machine);
    for method in ["worktree.list", "worktree.create", "worktree.remove", "worktree.merge"] {
        let params = json!({"folder": "srv", "path": r"C:\w\x é", "branch": "feat/x", "on": "away"});
        let Some((To::Machine(m), sent)) = route(&core, method, &params).unwrap() else {
            panic!("{method} is not routed to the machine")
        };
        assert_eq!(m.name, "away", "{method}");
        // Sent as it is, `on` dropped: relative and Windows paths are the machine's to read.
        assert_eq!(sent, json!({"folder": "srv", "path": r"C:\w\x é", "branch": "feat/x"}), "{method}");
        // By id, too; no `on` or this core's own name: here.
        assert!(route(&core, method, &json!({"folder": "/r", "on": "away-id"})).unwrap().is_some(), "{method}");
        assert!(route(&core, method, &json!({"folder": "/r"})).unwrap().is_none(), "{method}");
        assert!(route(&core, method, &json!({"folder": "/r", "on": "here"})).unwrap().is_none(), "{method}");
        let Err(e) = route(&core, method, &json!({"folder": "/r", "on": "nope"})) else { panic!("{method}") };
        assert_eq!(e.kind, "machine_unknown", "{method}");
    }
    // A verb that is not in the list is never sent anywhere.
    assert!(route(&core, "worktree.prune", &json!({"on": "nope"})).unwrap().is_none());
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn restart_agent_goes_to_the_machine_its_terminal_address_names() {
    let root =
        crate::platform::test_scratch().join(format!("h0x-core-restart-route-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away-id", "host": "away", "version": "test"
    }))
    .unwrap();
    core.lock().machines.push(machine);
    let method = "terminal.restart_agent";
    for by in ["away/t3", "away-id/t3"] {
        let Some((To::Machine(m), sent)) = route(&core, method, &json!({"terminal": by})).unwrap() else {
            panic!("{by} is not routed to the machine")
        };
        assert_eq!(m.name, "away", "{by}");
        assert_eq!(sent, json!({"terminal": "t3"}), "{by}: the address as it is seen there");
    }
    // A plain address, or this core's own name, stays here.
    assert!(route(&core, method, &json!({"terminal": "t3"})).unwrap().is_none());
    assert!(route(&core, method, &json!({"terminal": "here/t3"})).unwrap().is_none());
    let Err(e) = route(&core, method, &json!({"terminal": "nope/t3"})) else { panic!("an unknown machine") };
    assert_eq!(e.kind, "machine_unknown");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

/// A core that calls the machine `away` over the returned line, and one terminal whose child is there.
fn core_with_a_child_away() -> (Arc<Core>, std::path::PathBuf, u32, Arc<Line>, mpsc::UnboundedReceiver<Vec<u8>>) {
    let root = crate::platform::test_scratch().join(format!("h0x-core-away-{}", crate::platform::random_hex()));
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "here".into(), name: "here".into() }).unwrap();
    let machine: Machine = serde_json::from_value(json!({
        "name": "away", "target": "away", "id": "away", "host": "away", "version": "test"
    }))
    .unwrap();
    let (frames, rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let parent = {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
        let parent = st.reg.create(new, 0).unwrap();
        st.reg.terminals.get_mut(&parent).unwrap().afar.insert("away".into());
        st.machines.push(machine);
        st.lines.insert("away".into(), LineState::Connected(line.clone()));
        parent
    };
    (core, root, parent, line, rx)
}

#[tokio::test]
async fn any_child_waits_for_the_machine_that_has_not_answered_and_for_a_message() {
    let (core, root, parent, line, mut rx) = core_with_a_child_away();
    let me = crate::terminals::address(parent);
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let say = |id: u32, state: &'static str| {
        let report = ghostty_vt::StatusReport {
            state,
            kind: None,
            progress: None,
            id: String::new(),
            app: String::new(),
            title: String::new(),
            message: String::new(),
        };
        core.report_status(&mut core.lock(), id, &[report]);
        core.changed.notify_waiters();
    };
    // "news here" is last: the child it adds here stays.
    for end in ["message", "news", "nothing", "timeout", "error", "error, message", "news here"] {
        let here = (end == "news here").then(|| {
            let new = crate::terminals::NewTerminal {
                argv: vec!["sh".into()],
                parent: Some(me.clone()),
                ..Default::default()
            };
            let id = core.lock().reg.create(new, 0).unwrap();
            say(id, "working");
            id
        });
        let params = json!({"children": "any", "caller": me, "timeout": if end == "error" { 1 } else { 30 }});
        let mut asked = Box::pin(crate::api::dispatch(&call, "terminal.wait", params));
        // Nothing to tell here: only the machine can hold it up.
        let early = tokio::time::timeout(Duration::from_millis(50), &mut asked).await;
        assert!(early.is_err(), "{end}: did not wait for the machine");
        let request: Value = serde_json::from_slice(&rx.recv().await.unwrap()[wire::HEADER..]).unwrap();
        assert_eq!((&request["method"], &request["params"]["children"]), (&json!("terminal.wait"), &json!("any")));
        if end.starts_with("error") {
            let error = json!({"code": -32603, "message": "broken", "data": {"kind": "internal", "hint": ""}});
            line.take_reply(json!({"id": request["id"], "error": error}));
            let early = tokio::time::timeout(Duration::from_millis(50), &mut asked).await;
            assert!(early.is_err(), "{end}: its child may still work");
        }
        if end.ends_with("message") {
            core.lock().messages.insert(parent, Some("t9".into()));
            core.changed.notify_waiters();
        } else if let Some(kid) = here {
            say(kid, "done");
        } else if end != "error" {
            let result = |ended: bool, reason: &str, children: Vec<Value>| {
                json!({"terminal": format!("here/{me}"), "ended": ended, "reason": reason, "status": null, "turn": 0,
                       "exit_code": null, "signal": null, "children": children})
            };
            let mut child = result(end == "news", if end == "news" { "status" } else { "running" }, vec![]);
            child["terminal"] = json!("t3");
            let reply = match end {
                "news" => result(true, "children", vec![child]),
                "nothing" => result(true, "children", vec![]),
                _ => result(false, "timeout", vec![child]),
            };
            line.take_reply(json!({"id": request["id"], "result": reply}));
        }
        let r = tokio::time::timeout(Duration::from_secs(5), asked).await.expect(end).unwrap();
        let (reason, kids) = match end {
            "message" | "error, message" => ("message", json!([])),
            "error" => ("timeout", json!([])),
            "news here" => ("children", json!([crate::terminals::address(here.unwrap())])),
            "nothing" => ("children", json!([])),
            "news" => ("children", json!(["away/t3"])),
            _ => ("timeout", json!(["away/t3"])),
        };
        let listed: Vec<&Value> = r["children"].as_array().unwrap().iter().map(|c| &c["terminal"]).collect();
        assert_eq!((&r["reason"], json!(listed)), (&json!(reason), kids), "{end}: {r}");
        assert_eq!(r["terminal"], me.as_str(), "{end}: {r}");
        assert_eq!(r["ended"], !["timeout", "error"].contains(&end), "{end}: {r}");
        assert_eq!(r["from"].as_str(), end.ends_with("message").then_some("t9"), "{end}: {r}");
        if ["message", "news here"].contains(&end) {
            let told = String::from_utf8_lossy(&rx.recv().await.unwrap()[wire::HEADER..]).into_owned();
            assert!(told.contains("$/cancelRequest"), "{end}: the wait there is stopped: {told}");
        }
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_calls_deadline_there_is_one_the_clock_can_hold_whatever_the_settings_say() {
    let (core, root, ..) = core_with_a_child_away();
    for value in ["1e100", "1e19", "nan", "inf", "0.0", "-1.0"] {
        std::fs::write(&core.paths.config, format!("machine_timeout = {value}\nwait_timeout = {value}\n")).unwrap();
        for params in [json!({}), json!({"timeout": 1e19}), json!({"timeout": 1e300}), json!({"timeout": -1})] {
            let deadline = deadline_for(&core, "terminal.wait", &params);
            let most = Duration::from_secs(30 + 86_400);
            assert!((Duration::from_secs(30)..=most).contains(&deadline), "{value} {params}: {deadline:?}");
        }
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

/// Without a timeout the machine waits for its own setting: too short a deadline here cuts that off.
#[tokio::test]
async fn a_wait_there_gets_the_default_time_when_the_configured_one_is_no_time_at_all() {
    let (core, root, ..) = core_with_a_child_away();
    let got = ["nan", "-1.0", "0.0"].map(|value| {
        std::fs::write(&core.paths.config, format!("wait_timeout = {value}\n")).unwrap();
        (value, deadline_for(&core, "terminal.wait", &json!({"terminal": "t1"})).as_secs())
    });
    drop(core);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(got, [("nan", 30 + 180), ("-1.0", 30 + 180), ("0.0", 30)]);
}

/// A new terminal here that `rohan` may call back, with `argv` in front and the state it reported,
/// if any; what is typed into it arrives on the returned channel.
fn reachable_from_rohan(
    core: &Core,
    state: Option<&'static str>,
    argv: &[&str],
) -> (u32, std::sync::mpsc::Receiver<Vec<u8>>) {
    let mut st = core.lock();
    let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
    let id = st.reg.create(new, 0).unwrap();
    st.screens.insert(id, ghostty_vt::Terminal::new(80, 24, 1 << 16));
    let (link, typed) = crate::runtime::Link::fake(&format!("fake-{id}"));
    st.holders.push(link);
    let t = st.reg.terminals.get_mut(&id).unwrap();
    t.holder = Some(format!("fake-{id}"));
    t.afar.insert("remote".into());
    t.foreground = front(argv);
    if let Some(state) = state {
        core.report_status(&mut st, id, &[state_report(state)]);
    }
    (id, typed)
}

fn front(argv: &[&str]) -> Option<crate::foreground::Foreground> {
    // The OS names a login shell (`-zsh`) without its dash.
    let name = argv.first()?.rsplit(['/', '\\']).next()?.trim_start_matches('-').to_string();
    let argv = argv.iter().map(|a| a.to_string()).collect();
    Some(crate::foreground::Foreground { pid: 20, name, argv, cwd: "/".into() })
}

fn state_report(state: &'static str) -> ghostty_vt::StatusReport {
    ghostty_vt::StatusReport {
        state,
        kind: None,
        progress: None,
        id: String::new(),
        app: String::new(),
        title: String::new(),
        message: String::new(),
    }
}

/// `method` called by `machine` over the line this core dialed; its reply.
async fn call_back(core: &Arc<Core>, machine: &Machine, method: &str, params: Value) -> Value {
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    from_machine(core.clone(), machine.clone(), line, call).await;
    serde_json::from_slice(&rx.try_recv().expect("a reply")[wire::HEADER..]).unwrap()
}

/// The agent takes the message up once Enter arrives; returns everything typed.
async fn takes_it_up(core: &Core, id: u32, typed: &std::sync::mpsc::Receiver<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let enter = crate::holder_proto::frame(crate::holder_proto::INPUT, id, b"\r");
    let start = std::time::Instant::now();
    while frames.last() != Some(&enter) {
        assert!(start.elapsed() < Duration::from_secs(10), "typed so far: {frames:?}");
        frames.extend(typed.try_recv());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    core.report_status(&mut core.lock(), id, &[state_report("working")]);
    frames
}

fn typed_and_sent(id: u32, text: &str) -> Vec<Vec<u8>> {
    [text.as_bytes(), b"\r"].map(|b| crate::holder_proto::frame(crate::holder_proto::INPUT, id, b)).to_vec()
}

#[tokio::test]
async fn a_send_from_a_dialed_machine_never_reaches_a_command_line() {
    let (core, root, machine) = here_with_rohan("send-back-shell");
    for (state, argv) in [
        (None, &["-zsh"][..]),
        (None, &["vim"]), // no shell, but no agent either
        (None, &[]),      // what is in front is not known
        (Some("idle"), &["-zsh"]),
        (Some("working"), &["/usr/bin/bash", "-li"]),
        (Some("blocked"), &["sh", "-m"]),
        (Some("idle"), &[r"C:\Program Files\PowerShell\7\pwsh.exe", "-NoLogo"]),
        (Some("idle"), &[r"C:\Windows\System32\cmd.exe"]),
    ] {
        let (id, typed) = reachable_from_rohan(&core, state, argv);
        let address = crate::terminals::address(id);
        core.lock().reg.terminals.get_mut(&1).unwrap().parent = Some(address.clone());
        for extra in [
            json!({}),
            json!({"force": true}),
            json!({"caller": null, "force": true}),
            json!({"caller": "", "force": true}),
            json!({"caller": "t1", "force": true}), // also the name of a child here
            json!({"caller": "t3"}),
            json!({"caller": "here/t1", "force": true}),
            json!({"caller": "remote/t3", "force": true}),
            json!({"caller": "rohan/t3", "force": true}),
            json!({"caller": 7, "force": true}),
            json!({"only_if": state.unwrap_or("idle"), "force": true}),
        ] {
            for terminal in [address.clone(), format!("here/{address}")] {
                let mut params = json!({"terminal": terminal, "text": "echo x"});
                params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                let reply = call_back(&core, &machine, "terminal.send", params).await;
                assert_eq!(reply["error"]["data"]["kind"], "at_shell", "{state:?} {argv:?} {extra}: {reply}");
            }
        }
        assert!(typed.try_recv().is_err(), "{state:?} {argv:?}: something was typed");
        assert!(core.lock().reg.terminals[&1].last_report.is_none(), "not a report of the child here");
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_send_from_a_dialed_machine_reaches_a_reporting_agent_tagged() {
    let (core, root, machine) = here_with_rohan("send-back-agent");
    for (state, argv, caller, from) in [
        ("idle", &["claude"][..], json!("t7"), "rohan/t7"),
        ("working", &[r"C:\Tools\codex.exe", "resume"], json!("t7"), "rohan/t7"),
        ("idle", &["sh", "-c", "claude; true"], Value::Null, "rohan/?"), // an agent's own launcher
        ("done", &["node", "/x/bin/codex.js"], json!("ppid:12"), "rohan/ppid:12"),
    ] {
        let (id, typed) = reachable_from_rohan(&core, Some(state), argv);
        let params = json!({"terminal": crate::terminals::address(id), "text": "hi", "caller": caller});
        let (reply, frames) =
            tokio::join!(call_back(&core, &machine, "terminal.send", params), takes_it_up(&core, id, &typed));
        assert_eq!(reply["result"]["started"], true, "{state} {argv:?}: {reply}");
        assert_eq!(frames, typed_and_sent(id, &format!("<h0x from=\"{from}\">hi</h0x>")), "{state} {argv:?}");
    }
    let (id, typed) = reachable_from_rohan(&core, Some("blocked"), &["claude"]);
    for force in [false, true] {
        let params = json!({"terminal": crate::terminals::address(id), "text": "y", "caller": "t7", "force": force});
        let reply = call_back(&core, &machine, "terminal.send", params).await;
        assert_eq!(reply["error"]["data"]["kind"], "blocked", "force {force}: {reply}");
    }
    assert!(typed.try_recv().is_err(), "nothing answers the dialog");
    // With notes off, the text as it is.
    std::fs::write(&core.paths.config, "notes = false\n").unwrap();
    let (id, typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    let params = json!({"terminal": crate::terminals::address(id), "text": "hi", "caller": "t7"});
    let reply = call_back(&core, &machine, "terminal.send", params).await;
    assert!(reply["error"].is_null(), "{reply}");
    assert_eq!(typed.try_iter().collect::<Vec<_>>(), typed_and_sent(id, "hi"));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

/// Starts a send from rohan while a person's draft is in `id`, lets `meanwhile` happen, then sends the draft.
async fn send_back_during_a_draft(core: &Arc<Core>, machine: &Machine, id: u32, meanwhile: impl FnOnce()) -> Value {
    core.lock().gates.entry(id).or_default().viewer(b"half a line", true);
    let params = json!({"terminal": crate::terminals::address(id), "text": "hi", "caller": "t7"});
    let sending = call_back(core, machine, "terminal.send", params);
    tokio::pin!(sending);
    let waits = tokio::time::timeout(Duration::from_millis(50), &mut sending).await.is_err();
    assert!(waits, "it waits for the draft");
    meanwhile();
    core.lock().gates.get_mut(&id).unwrap().viewer(b"\r", true);
    sending.await
}

#[tokio::test]
async fn an_agent_that_ends_while_a_send_from_a_dialed_machine_waits_counts_as_ended() {
    let (core, root, machine) = here_with_rohan("send-back-ended");
    let (id, typed) = reachable_from_rohan(&core, Some("idle"), &["claude"]);
    let ends = || core.lock().reg.terminals.get_mut(&id).unwrap().foreground = front(&["-zsh"]);
    let reply = send_back_during_a_draft(&core, &machine, id, ends).await;
    assert_eq!(reply["error"]["data"]["kind"], "at_shell", "{reply}");
    assert!(typed.try_recv().is_err(), "nothing was typed");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_agent_that_starts_while_a_send_from_a_dialed_machine_waits_gets_it_tagged() {
    let (core, root, machine) = here_with_rohan("send-back-started");
    let (id, typed) = reachable_from_rohan(&core, None, &["-zsh"]);
    let starts = || {
        let mut st = core.lock();
        st.reg.terminals.get_mut(&id).unwrap().foreground = front(&["claude"]);
        core.report_status(&mut st, id, &[state_report("working")]);
    };
    let reply = send_back_during_a_draft(&core, &machine, id, starts).await;
    assert!(reply["error"].is_null(), "{reply}");
    let frames: Vec<_> = typed.try_iter().collect();
    assert_eq!(frames, typed_and_sent(id, "<h0x from=\"rohan/t7\">hi</h0x>"));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_plain_shell_still_takes_other_sends_and_answers_a_dialed_machines_questions() {
    let (core, root, machine) = here_with_rohan("send-back-others");
    let (id, typed) = reachable_from_rohan(&core, None, &["-zsh"]);
    let address = crate::terminals::address(id);
    // Asked here, or by a person on a machine that dialed in.
    for caller in [Value::Null, json!("t2"), json!("desk/ppid:12"), json!("desk/t3")] {
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let params = json!({"terminal": address, "text": "ls", "caller": caller});
        crate::api::dispatch(&call, "terminal.send", params).await.unwrap_or_else(|e| panic!("{caller}: {}", e.kind));
        assert_eq!(typed.try_iter().collect::<Vec<_>>(), typed_and_sent(id, "ls"), "{caller}");
    }
    for method in ["terminal.get", "terminal.read", "terminal.wait"] {
        let mut params = json!({"terminal": address});
        if method == "terminal.wait" {
            params["timeout"] = json!(0.05);
        }
        let reply = call_back(&core, &machine, method, params).await;
        assert!(reply["result"].is_object(), "{method}: {reply}");
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

/// `here_with_rohan`, with an id apart from its name, and a third machine `other` (id `third`).
fn here_with_rohan_and_other(tag: &str) -> (Arc<Core>, std::path::PathBuf, Machine) {
    let (mut core, root, machine) = here_with_rohan(tag);
    Arc::get_mut(&mut core).unwrap().info.id = "our-id".into();
    let other = Machine { name: "other".into(), id: "third".into(), ..machine.clone() };
    core.lock().machines.push(other);
    (core, root, machine)
}

/// Every way a machine may write one of its answers' addresses, and what it is here.
const ANSWERED: &[(&str, &str)] = &[
    ("t5", "rohan/t5"),
    ("our-id/t5", "rohan/t5"),
    ("here/t5", "rohan/t5"),
    ("desk/t5", "rohan/t5"), // what it calls us
    ("remote/t5", "rohan/t5"),
    ("rohan/t5", "rohan/t5"),
    ("third/t5", "rohan/t5"),
    ("other/t5", "rohan/t5"),
    ("nobody/t5", "rohan/t5"),
    ("our-id/other/t5", "rohan/t5"),
    ("rohan//here/t5", "rohan/t5"),
    ("/t5", "rohan/t5"),
    ("", "rohan/"),
    ("here/", "rohan/"),
    ("/", "rohan/"),
];

#[test]
fn the_terminals_in_a_machines_answer_are_always_its_own() {
    let (core, root, _) = here_with_rohan_and_other("answers");
    for key in ["address", "terminal", "removed"] {
        for (sent, seen) in ANSWERED {
            let answer =
                |a: &str| json!({key: a, "terminals": [{key: a, "wait": {key: a}}, [{key: a}]], "text": a, "name": a});
            let mut expected = answer(seen);
            (expected["text"], expected["name"]) = ((*sent).into(), (*sent).into());
            assert_eq!(localize(&core, "rohan", &["desk"], answer(sent)), expected, "{key} {sent:?}");
        }
        for value in [Value::Null, json!(5), json!(true), json!([]), json!({})] {
            assert_eq!(localize(&core, "rohan", &["desk"], json!({key: value})), json!({key: value}), "{key}");
        }
        assert_eq!(
            localize(&core, "rohan", &["desk"], json!({key: {"address": "here/t1"}})),
            json!({key: {"address": "rohan/t1"}}),
            "{key}"
        );
    }
    for value in [Value::Null, json!("here/t1"), json!([])] {
        assert_eq!(localize(&core, "rohan", &[], value.clone()), value, "an answer without keys");
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_parent_or_sender_in_a_machines_answer_keeps_its_own_machine() {
    let (core, root, _) = here_with_rohan_and_other("answered-parents");
    for key in ["parent", "from"] {
        for (sent, seen) in [
            ("our-id/t1", "t1"),
            ("here/t1", "t1"),
            ("desk/t1", "t1"),
            ("t1", "rohan/t1"),
            ("third/t1", "other/t1"),
            ("other/t1", "other/t1"),
            ("nobody/t1", "nobody/t1"),
        ] {
            let answer = json!({"terminals": [{"address": "t9", key: sent}]});
            let expected = json!({"terminals": [{"address": "rohan/t9", key: seen}]});
            assert_eq!(localize(&core, "rohan", &["desk"], answer), expected, "{key} {sent}");
        }
        assert_eq!(localize(&core, "rohan", &[], json!({key: null})), json!({key: null}));
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_machines_lists_and_events_change_only_its_own_terminals() {
    let (core, root, machine) = here_with_rohan_and_other("mirror-own");
    let other = core.lock().machines[1].clone();
    mirror_replace(&core, &machine, vec![json!({"address": "t1", "state": "live"})]);
    mirror_replace(&core, &other, vec![json!({"address": "t1", "state": "live", "title": "theirs"})]);
    let (tx, mut rx) = mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), Filter::default(), Sink::Waiter(tx));
    let before = json!(core.lock().reg.terminals);
    let theirs_before = core.lock().mirrors["third"].clone();
    for name in ["rohan", "renamed"] {
        if name == "renamed" {
            let mut st = core.lock();
            st.machines[0].name = name.into();
            rename_mirror(&core, &mut st, &machine.id, "rohan", name);
            drop(st);
            while rx.try_recv().is_ok() {}
        }
        let own = format!("{name}/t1");
        for foreign in ["our-id/t1", "here/t1", "third/t1", "other/t1", "nobody/t1", "here//t1", "/t1", ""] {
            for (kind, data) in [
                ("created", json!({"address": foreign, "state": "live"})),
                ("restarted", json!({"address": "t1", "state": "live"})),
                ("status", json!({"status": {"state": "blocked"}})),
                ("title", json!({"title": "x"})),
                ("finished", json!({"exit_code": 0})),
                ("removed", json!({})),
            ] {
                mirror_event(&core, &machine, json!({"type": kind, "terminal": foreign, "data": data}));
                assert!(rx.try_recv().is_err(), "{name}: {kind} for {foreign:?} was passed on");
            }
        }
        for unnamed in [Value::Null, json!(1), json!(["t1"]), json!({"address": "t1"})] {
            mirror_event(&core, &machine, json!({"type": "removed", "terminal": unnamed, "data": {}}));
            assert!(rx.try_recv().is_err(), "{name}: {unnamed}");
        }
        let foreign = ["our-id/t1", "here/t2", "third/t1", "other/t1", "a/b/t1", ""].map(|a| json!({"address": a}));
        let list = [json!({"address": "t1", "state": "live"}), json!({}), json!({"address": 1}), Value::Null];
        mirror_replace(&core, &machine, foreign.into_iter().chain(list).collect());
        while let Ok(event) = rx.try_recv() {
            assert_eq!(event["terminal"], own, "{event}");
        }
        assert_eq!(core.lock().mirrors[&machine.id].keys().collect::<Vec<_>>(), [&own]);

        // Its own, also when the record inside gives another address.
        mirror_event(&core, &machine, json!({"type": "created", "terminal": "t2", "data": {"address": "here/t2"}}));
        let created = rx.try_recv().expect("its own terminal");
        assert_eq!(
            (&created["terminal"], &created["data"]["address"]),
            (&json!(format!("{name}/t2")), &json!(format!("{name}/t2")))
        );
        mirror_event(&core, &machine, json!({"type": "title", "terminal": "t1", "data": {"title": name}}));
        assert_eq!(rx.try_recv().expect("its own event")["terminal"], own);
        assert_eq!(core.lock().mirrors[&machine.id][&own]["title"], name);
        mirror_event(&core, &machine, json!({"type": "removed", "terminal": "t2", "data": {}}));
        assert_eq!(rx.try_recv().expect("its own removal")["terminal"], format!("{name}/t2"));
    }
    assert_eq!(json!(core.lock().reg.terminals), before, "ours are as they were");
    assert_eq!(core.lock().mirrors["third"], theirs_before, "a third computer's are as they were");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_new_terminals_event_without_a_record_is_ignored() {
    let (core, root, machine) = here_with_rohan("mirror-no-record");
    mirror_replace(&core, &machine, vec![json!({"address": "t1", "state": "live", "title": "kept"})]);
    let (tx, mut rx) = mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), Filter::default(), Sink::Waiter(tx));
    let before = core.lock().mirrors[&machine.id].clone();
    let event = |kind: &str, terminal: &str, data: Value| {
        mirror_event(&core, &machine, json!({"type": kind, "terminal": terminal, "data": data}));
    };
    for kind in ["created", "restarted"] {
        for data in [json!("t2"), json!(""), json!(["t2"]), json!([]), json!(2), Value::Null] {
            event(kind, "t1", data.clone()); // known already: its record stays
            event(kind, "t2", data.clone());
            event("status", "t2", json!({"status": {"state": "blocked"}}));
            event("finished", "t2", json!({"exit_code": 0}));
            event("foreground", "t2", json!({"name": "sh"}));
            assert!(rx.try_recv().is_err(), "{kind} with {data} was passed on");
            assert_eq!(core.lock().mirrors[&machine.id], before, "{kind} with {data}");
        }
        event(kind, "t2", json!({"address": "t2", "state": "live"}));
        event("status", "t2", json!({"status": {"state": "blocked"}}));
        for passed_on in [kind, "status"] {
            let got = rx.try_recv().expect("a correct event");
            assert_eq!((&got["type"], &got["terminal"]), (&json!(passed_on), &json!("rohan/t2")));
        }
        assert_eq!(core.lock().mirrors[&machine.id]["rohan/t2"]["status"]["state"], "blocked");
        event("removed", "t2", json!({}));
        rx.try_recv().expect("its removal");
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

/// What the phone and Telegram do: ask for the terminal, then act on the address answered.
#[tokio::test]
async fn acting_on_the_address_a_machine_answered_stays_on_that_machine() {
    let (core, root, machine) = here_with_rohan_and_other("answer-then-act");
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    {
        let mut st = core.lock();
        st.lines.insert(machine.id.clone(), LineState::Connected(line.clone()));
        let peer = Peer { name: "desk".into(), calls_me: "mine".into(), outbox: Vec::new() };
        st.peers.insert("desk-id".into(), peer);
        st.peer_lines.insert("desk-id".into(), (1, line.clone()));
    }
    for answered in ["t2", "t5", "our-id/t1", "here/t1", "mine/t1", "third/t1", "other/t1", "here/other/t1", ""] {
        for name in ["rohan", "desk"] {
            let asked = json!({"terminal": format!("{name}/t2")});
            let (to, params) = route(&core, "terminal.get", &asked).unwrap().expect("another machine's");
            let answer = async {
                let request: Value = serde_json::from_slice(&rx.recv().await.unwrap()[wire::HEADER..]).unwrap();
                assert_eq!(request["params"]["terminal"], "t2");
                line.take_reply(crate::rpc::response(request["id"].clone(), Ok(json!({"address": answered}))));
            };
            let (got, ()) = tokio::join!(forward_to(&core, &to, "terminal.get", params), answer);
            let act = json!({"terminal": got.unwrap()["address"], "text": "y"});
            let to = match route(&core, "terminal.send", &act).unwrap() {
                Some((To::Machine(m), _)) => m.name,
                Some((To::Peer { name, .. }, _)) => name,
                None => "this core".into(),
            };
            assert_eq!(to, name, "{name} answered {answered:?}: {act}");
        }
    }
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(unix)]
use std::os::fd::OwnedFd as Owned;
#[cfg(windows)]
use std::os::windows::io::OwnedHandle as Owned;

/// The other end of an open line to `machine`, which `hold` serves here.
struct There {
    say: tokio::process::ChildStdin,
    heard: tokio::process::ChildStdout,
    task: tokio::task::JoinHandle<()>,
}

impl There {
    /// Connected, its events subscription answered with channel 5 and no terminals.
    async fn new(core: &Arc<Core>, machine: &Machine) -> There {
        let reading = |r: io::PipeReader| {
            tokio::process::ChildStdout::from_std(std::process::ChildStdout::from(Owned::from(r))).unwrap()
        };
        let writing = |w: io::PipeWriter| {
            tokio::process::ChildStdin::from_std(std::process::ChildStdin::from(Owned::from(w))).unwrap()
        };
        let (out, say) = io::pipe().unwrap();
        let (heard, stdin) = io::pipe().unwrap();
        let (err, _) = io::pipe().unwrap();
        let null = std::process::Stdio::null;
        let child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg("--help")
            .stdin(null())
            .stdout(null())
            .stderr(null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let dialed = crate::machines::Dialed {
            child,
            stdin: Box::new(writing(stdin)),
            stdout: tokio::io::BufReader::new(Box::new(reading(out))),
            stderr: crate::machines::Stderr::read(
                tokio::process::ChildStderr::from_std(std::process::ChildStderr::from(Owned::from(err))).unwrap(),
                false,
            ),
            hello: json!({}),
            key: None,
            ssh_kex: None,
        };
        let (c, m) = (core.clone(), machine.clone());
        let task = tokio::spawn(async move { hold(&c, &m, dialed).await });
        core.lock().line_tasks.insert(machine.id.clone(), task.abort_handle());
        let mut there = There { say: writing(say), heard: reading(heard), task };
        let subscribe = there.message().await;
        assert_eq!(subscribe["method"], "events.subscribe");
        there.tell(json!({"id": subscribe["id"], "result": {"channel": 5, "terminals": []}})).await;
        there
    }

    async fn frame(&mut self) -> (u32, u8, Vec<u8>) {
        let read = tokio::time::timeout(Duration::from_secs(10), wire::read_frame(&mut self.heard));
        read.await.expect("a frame in time").unwrap().expect("an open line")
    }

    async fn message(&mut self) -> Value {
        let (channel, kind, payload) = self.frame().await;
        assert_eq!((channel, kind), (0, wire::DATA));
        serde_json::from_slice(&payload).unwrap()
    }

    async fn tell(&mut self, message: Value) {
        self.say.write_all(&wire::encode(0, wire::DATA, message.to_string().as_bytes())).await.unwrap();
    }

    /// Asks `terminal.get` and returns the reply: everything told before it has been read here.
    async fn get(&mut self, id: u64, terminal: &str) -> Value {
        self.tell(json!({"id": id, "method": "terminal.get", "params": {"terminal": terminal}})).await;
        let reply = self.message().await;
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }
}

/// `method` asked here, as a client does.
async fn asked(core: &Arc<Core>, method: &str, params: Value) -> Result<Value, RpcError> {
    crate::api::dispatch(&crate::api::Call { core, conn: None, plain: None, peer: None }, method, params).await
}

fn event_line(kind: &str, terminal: &str, data: Value) -> Vec<u8> {
    let event = json!({"method": "event", "params": {"type": kind, "terminal": terminal, "data": data}});
    format!("{event}\n").into_bytes()
}

fn note_from(id: u32, sender: &str, text: &str) -> Value {
    let note = format!("<h0x from=\"{sender}\">{text}</h0x>");
    json!({"method": "notes", "params": {"parent": crate::terminals::address(id), "text": note}})
}

fn waiting_notes(core: &Core, id: u32) -> Vec<String> {
    core.lock().reg.afar_notes.get(&id).cloned().unwrap_or_default()
}

#[tokio::test]
async fn a_line_closes_when_an_unfinished_event_passes_the_limit_and_not_before() {
    let (core, root, machine) = here_with_rohan("endless-event");
    let mut there = There::new(&core, &machine).await;
    let mut first = event_line("created", "t1", json!({"address": "t1", "state": "live"}));
    first.push(b'x');
    // The whole line and its first byte, then the rest: exactly at the limit.
    for part in [first, vec![b'x'; wire::MAX_PAYLOAD - 1]] {
        there.say.write_all(&wire::encode(5, wire::DATA, &part)).await.unwrap();
        let credit = (part.len() as u32).to_le_bytes().to_vec();
        assert_eq!(there.frame().await, (5, wire::CREDIT, credit), "still taken");
    }
    assert!(!there.task.is_finished());
    assert!(core.lock().mirrors[&machine.id].contains_key("rohan/t1"), "the whole line was applied");
    there.say.write_all(&wire::encode(5, wire::DATA, b"x")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), &mut there.task).await.expect("the line closes").unwrap();
    assert!(!matches!(core.lock().lines[&machine.id], LineState::Connected(_)));
    drop((core, there));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_big_snapshot_cut_into_parts_arrives_whole() {
    let (core, root, machine) = here_with_rohan("big-snapshot");
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let title = "x".repeat(5 << 20);
    let terminals: Vec<Value> = (1..=3).map(|n| json!({"address": format!("t{n}"), "title": title})).collect();
    let missed = format!("{}\n", json!({"method": "missed", "params": {"terminals": terminals}}));
    assert!(missed.len() > 3 * wire::MAX_PENDING && missed.len() < wire::MAX_PAYLOAD);
    for part in missed.as_bytes().chunks(4 << 20) {
        assert!(mirror_events(&core, &machine, &line, part));
    }
    let st = core.lock();
    let kept = &st.mirrors[&machine.id];
    assert_eq!(kept.keys().collect::<Vec<_>>(), ["rohan/t1", "rohan/t2", "rohan/t3"]);
    assert!(kept.values().all(|t| t["title"] == title.as_str()));
    assert!(lock(&line.mirror).2.is_empty());
    drop(st);
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_mirror_keeps_ten_thousand_terminals_and_changes_only_those() {
    let (core, root, machine) = here_with_rohan("mirror-full");
    let listed = |n: usize| json!({"address": format!("t{n}"), "state": "live"});
    // One of another machine's in front takes no place.
    let list = std::iter::once(json!({"address": "third/t1"})).chain((1..=MAX_MIRRORED_TERMINALS + 1).map(listed));
    mirror_replace(&core, &machine, list.collect());
    let (tx, mut rx) = mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), Filter::default(), Sink::Waiter(tx));
    let event = |kind: &str, terminal: &str, data: Value| {
        mirror_event(&core, &machine, json!({"type": kind, "terminal": terminal, "data": data}));
    };
    let has = |address: &str| core.lock().mirrors[&machine.id].contains_key(address);
    let count = || core.lock().mirrors[&machine.id].len();
    assert_eq!(count(), MAX_MIRRORED_TERMINALS);
    assert!(has("rohan/t1") && has("rohan/t10000") && !has("rohan/t10001"));
    for kind in ["created", "restarted", "status", "removed"] {
        event(kind, "t10001", listed(10_001));
        assert!(rx.try_recv().is_err(), "{kind} of one that is not kept");
    }
    // Known ones go on as before.
    event("restarted", "t10000", json!({"address": "t10000", "state": "live", "title": "again"}));
    event("status", "t1", json!({"status": {"state": "blocked"}}));
    for terminal in ["rohan/t10000", "rohan/t1"] {
        assert_eq!(rx.try_recv().unwrap()["terminal"], terminal);
    }
    assert_eq!(count(), MAX_MIRRORED_TERMINALS);
    {
        let mut st = core.lock();
        st.machines[0].name = "renamed".into();
        rename_mirror(&core, &mut st, &machine.id, "rohan", "renamed");
        let kept = &st.mirrors[&machine.id];
        assert_eq!(kept.len(), MAX_MIRRORED_TERMINALS);
        assert!(kept.iter().all(|(address, t)| address.starts_with("renamed/") && t["address"] == address.as_str()));
        assert_eq!(kept["renamed/t10000"]["title"], "again");
        assert_eq!(kept["renamed/t1"]["status"]["state"], "blocked");
    }
    event("created", "t10001", listed(10_001));
    assert!(!has("renamed/t10001"));
    event("removed", "t7", json!({}));
    event("created", "t10001", listed(10_001));
    assert!(has("renamed/t10001") && !has("renamed/t7"));
    assert_eq!(count(), MAX_MIRRORED_TERMINALS);
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_line_closes_when_its_terminal_records_are_too_big_together() {
    let (core, root, machine) = here_with_rohan("mirror-bytes");
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let hold_records = |numbers: std::ops::RangeInclusive<usize>| {
        let mut st = core.lock();
        let kept = st.mirrors.entry(machine.id.clone()).or_default();
        for n in numbers {
            kept.insert(format!("rohan/t{n}"), json!({"address": format!("rohan/t{n}"), "title": "x".repeat(4 << 20)}));
        }
    };
    let title = || mirror_events(&core, &machine, &line, &event_line("title", "t1", json!({"title": "new"})));
    let most = MAX_MIRROR_BYTES / (4 << 20);
    hold_records(1..=most);
    assert!(title(), "measured only once this much has come in");
    line.mirrored.store(MAX_MIRROR_BYTES, Ordering::Relaxed);
    assert!(title(), "t1 is small now: they fit");
    assert!(line.mirrored.load(Ordering::Relaxed) < MAX_MIRROR_BYTES, "measured");
    hold_records(most + 1..=most + 1);
    line.mirrored.store(MAX_MIRROR_BYTES, Ordering::Relaxed);
    assert!(!title(), "one more is too much");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_machine_has_256_calls_open_at_most_and_its_line_goes_on() {
    let (core, root, machine) = here_with_rohan("open-calls");
    let (id, _typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    let address = crate::terminals::address(id);
    let mut there = There::new(&core, &machine).await;
    let wait =
        |call: u64| json!({"id": call, "method": "terminal.wait", "params": {"terminal": address, "timeout": 60}});
    for call in 1..MAX_CALLS_PER_MACHINE as u64 {
        there.tell(wait(call)).await;
    }
    // One place left: each finished call gives it back.
    for call in 1000..1010 {
        assert_eq!(there.get(call, &address).await["result"]["address"], address.as_str());
    }
    there.tell(wait(256)).await;
    for call in 2000..2003 {
        assert_eq!(there.get(call, &address).await["error"]["data"]["kind"], "unavailable");
    }
    // Without an id there is nothing to answer; notes are no calls.
    there.tell(json!({"method": "terminal.get", "params": {"terminal": address}})).await;
    for n in 0..150 {
        there.tell(note_from(id, "t7", &format!("n{n}"))).await;
    }
    assert_eq!(there.get(2003, &address).await["error"]["data"]["kind"], "unavailable");
    let notes: Vec<String> = (0..150).map(|n| format!("<h0x from=\"rohan/t7\">n{n}</h0x>")).collect();
    assert_eq!(waiting_notes(&core, id), notes);
    // A cancelled call gives its place back too.
    there.tell(json!({"method": "$/cancelRequest", "params": {"id": 256}})).await;
    let cancelled = there.message().await;
    assert_eq!((&cancelled["id"], &cancelled["error"]["data"]["kind"]), (&json!(256), &json!("cancelled")));
    assert_eq!(there.get(3000, &address).await["result"]["address"], address.as_str());
    // All of them end at once: every place is free again.
    core.report_status(&mut core.lock(), id, &[state_report("idle")]);
    let mut ended: Vec<u64> = Vec::new();
    while ended.len() < 255 {
        let reply = there.message().await;
        assert_eq!(reply["result"]["reason"], "status", "{reply}");
        ended.push(reply["id"].as_u64().unwrap());
    }
    ended.sort_unstable();
    assert_eq!(ended, (1..=255).collect::<Vec<_>>());
    assert_eq!(there.get(3001, &address).await["result"]["address"], address.as_str());
    there.task.abort();
    drop((core, there));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn notes_of_two_machines_share_one_limit_and_none_wait_with_notes_off() {
    let (core, root, machine) = here_with_rohan("notes-limit");
    let second = Machine { name: "rohan2".into(), id: "remote2".into(), ..machine.clone() };
    let (id, _typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    {
        let mut st = core.lock();
        st.machines.push(second.clone());
        st.reg.terminals.get_mut(&id).unwrap().afar.insert(second.id.clone());
    }
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let note =
        |m: &Machine, text: String| from_machine(core.clone(), m.clone(), line.clone(), note_from(id, "t7", &text));
    for n in 0..100 {
        note(&machine, format!("a{n}")).await;
    }
    for n in 0..150 {
        note(&second, format!("b{n}")).await;
    }
    // The oldest go, whoever sent them.
    let first = (50..100).map(|n| format!("<h0x from=\"rohan/t7\">a{n}</h0x>"));
    let then = (0..150).map(|n| format!("<h0x from=\"rohan2/t7\">b{n}</h0x>"));
    assert_eq!(waiting_notes(&core, id), first.chain(then).collect::<Vec<_>>());
    core.lock().reg.afar_notes.clear();
    std::fs::write(&core.paths.config, "notes = false\n").unwrap();
    note(&machine, "off".into()).await;
    assert!(core.lock().reg.afar_notes.is_empty());
    std::fs::write(&core.paths.config, "notes = true\n").unwrap();
    note(&machine, "on".into()).await;
    assert_eq!(waiting_notes(&core, id), ["<h0x from=\"rohan/t7\">on</h0x>"]);
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn removing_a_machine_ends_what_it_may_do_here_and_leaves_the_others() {
    let (core, root, machine) = here_with_rohan("removed");
    let second = Machine { name: "rohan2".into(), id: "remote2".into(), ..machine.clone() };
    let (id, _typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    let address = crate::terminals::address(id);
    {
        let mut st = core.lock();
        st.machines.push(second.clone());
        st.reg.terminals.get_mut(&id).unwrap().afar.insert(second.id.clone());
        orphaned_afar(&core, &mut st, id); // neither is connected: it waits for both
        assert_eq!(st.machine_outbox.len(), 2);
    }
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let note =
        |m: &Machine, sender: &str| from_machine(core.clone(), m.clone(), line.clone(), note_from(id, sender, "hi"));
    note(&machine, "t7").await;
    note(&second, "rohan").await; // its own terminal, whatever it is called
    note(&second, "t7").await;
    let own = json!({"method": "notes", "params": {"parent": address, "text": "<h0x>plain</h0x>"}});
    from_machine(core.clone(), machine.clone(), line.clone(), own).await;
    assert_eq!(waiting_notes(&core, id).len(), 4);

    asked(&core, "machine.rm", json!({"machine": "rohan"})).await.unwrap();
    let theirs = ["<h0x from=\"rohan2/rohan\">hi</h0x>", "<h0x from=\"rohan2/t7\">hi</h0x>"];
    assert_eq!(waiting_notes(&core, id), theirs);
    assert_eq!(core.lock().machine_outbox.keys().collect::<Vec<_>>(), ["remote2"]);
    for method in CALLS_BACK {
        let reply = call_back(&core, &machine, method, json!({"terminal": address, "text": "x"})).await;
        assert_eq!(reply["error"]["data"]["kind"], "denied", "{method}: {reply}");
    }
    note(&machine, "t7").await;
    assert_eq!(waiting_notes(&core, id), theirs, "no new note either");
    assert!(call_back(&core, &second, "terminal.get", json!({"terminal": address})).await["result"].is_object());

    // The same after a restart, and when it is added again.
    core.flush_saved().await.unwrap();
    let again = Core::start(
        Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        },
        crate::api::CoreInfo { id: "here".into(), name: "here".into() },
    )
    .unwrap();
    {
        let mut st = again.lock();
        assert_eq!(st.machines.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["rohan2"]);
        assert_eq!(st.reg.terminals[&id].afar.iter().collect::<Vec<_>>(), ["remote2"]);
        st.machines.push(machine.clone());
    }
    let get = json!({"terminal": address});
    assert_eq!(call_back(&again, &machine, "terminal.get", get.clone()).await["error"]["data"]["kind"], "denied");
    let caller = json!({"caller": format!("here/{address}")});
    RunGrant::start(&again, &machine, "terminal.run", &caller).unwrap().answered(&Ok(json!({})));
    assert!(call_back(&again, &machine, "terminal.get", get).await["result"].is_object(), "a new run, a new say");
    again.flush_saved().await.unwrap();
    drop((core, again));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn removing_a_renamed_machine_takes_its_waiting_notes_and_calls_along() {
    let (core, root, machine) = here_with_rohan("renamed-removed");
    core.lock().machines[0].via = true; // no shared login to end
    let (id, typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    let address = crate::terminals::address(id);
    let mut there = There::new(&core, &machine).await;
    there.tell(note_from(id, "t7", "before")).await;
    there.get(1, &address).await;
    asked(&core, "machine.rename", json!({"machine": "rohan", "new_name": "renamed"})).await.unwrap();
    assert_eq!(waiting_notes(&core, id), ["<h0x from=\"renamed/t7\">before</h0x>"]);
    // The line stayed up through the rename.
    there.tell(note_from(id, "t7", "after")).await;
    core.lock().gates.entry(id).or_default().viewer(b"half a line", true);
    there.tell(json!({"id": 2, "method": "terminal.send", "params": {"terminal": address, "text": "late"}})).await;
    there.get(3, &address).await;
    assert_eq!(waiting_notes(&core, id).len(), 2);

    asked(&core, "machine.rm", json!({"machine": "renamed"})).await.unwrap();
    let left = waiting_notes(&core, id);
    // The person's draft ends: the send that waited for it is over, one from here goes in.
    core.lock().gates.get_mut(&id).unwrap().viewer(b"\r", true);
    asked(&core, "terminal.send", json!({"terminal": address, "text": "ours"})).await.unwrap();
    assert_eq!(typed.try_iter().collect::<Vec<_>>(), typed_and_sent(id, "ours"));
    assert_eq!(left, Vec::<String>::new(), "waiting notes of a removed machine");
    drop((core, there));
    let _ = std::fs::remove_dir_all(root);
}

/// A note from rohan that is on its way to be typed, but waits for a person's draft.
async fn note_held_by_a_draft(core: &Arc<Core>, id: u32) {
    core.lock().gates.entry(id).or_default().viewer(b"half a line", true);
    core.lock().reg.afar_notes.insert(id, vec!["<h0x from=\"rohan/t7\">0</h0x>".into()]);
    let jobs = core.jobs_rx.lock().unwrap().take().unwrap();
    tokio::spawn(core.clone().run_jobs(jobs));
    core.jobs.send(crate::notes::Job::Notes(id)).ok().unwrap();
    let start = std::time::Instant::now();
    // It stays in the queue until it is typed; the attempt holds the turn to send.
    while core.lock().sends.get(&id).is_none_or(|turn| turn.try_lock().is_ok()) {
        assert!(start.elapsed() < Duration::from_secs(10), "the note is taken up");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_note_held_by_a_draft_is_not_typed_once_its_machine_is_removed() {
    let (core, root, _) = here_with_rohan("removed-draft");
    core.lock().machines[0].via = true;
    let (id, typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    note_held_by_a_draft(&core, id).await;
    asked(&core, "machine.rm", json!({"machine": "rohan"})).await.unwrap();
    core.lock().gates.get_mut(&id).unwrap().viewer(b"\r", true);
    let ours = json!({"terminal": crate::terminals::address(id), "text": "ours"});
    asked(&core, "terminal.send", ours).await.unwrap();
    assert_eq!(typed.try_iter().collect::<Vec<_>>(), typed_and_sent(id, "ours"));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_note_put_back_after_a_draft_stays_within_the_limit() {
    let (core, root, machine) = here_with_rohan("put-back");
    let (id, typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    note_held_by_a_draft(&core, id).await;
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    for n in 1..=200 {
        from_machine(core.clone(), machine.clone(), line.clone(), note_from(id, "t7", &n.to_string())).await;
    }
    assert_eq!(waiting_notes(&core, id).len(), 200);
    // The parent blocks before the draft ends: the note goes back in front.
    core.report_status(&mut core.lock(), id, &[state_report("blocked")]);
    core.lock().gates.get_mut(&id).unwrap().viewer(b"\r", true);
    let turn = core.lock().sends[&id].clone();
    drop(tokio::time::timeout(Duration::from_secs(10), turn.lock()).await.expect("the attempt ends"));
    let notes = waiting_notes(&core, id);
    assert!(typed.try_recv().is_err(), "nothing was typed");
    assert_eq!(notes.last().unwrap(), "<h0x from=\"rohan/t7\">200</h0x>");
    assert_eq!(notes.len(), 200);
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_subscriber_that_falls_behind_gets_a_whole_snapshot_whatever_its_size() {
    let (core, root, machine) = here_with_rohan("big-missed");
    let title = "x".repeat(1 << 20);
    let list = (1..=5).map(|n| json!({"address": format!("t{n}"), "state": "live", "title": title}));
    mirror_replace(&core, &machine, list.collect());
    let conn = Arc::new(Conn::default());
    conn.with(|out| {
        out.open(1);
        out.credit(1, usize::MAX / 2);
    });
    core.subscribe(&mut core.lock(), Filter::default(), Sink::Framed { conn: conn.clone(), channel: 1 });
    let event = || mirror_event(&core, &machine, json!({"type": "turn", "terminal": "t1", "data": {"turn": 1}}));
    // What the subscriber reads: `at_least` bytes, or all there is.
    let read = |at_least: usize| {
        let mut bytes = Vec::new();
        conn.with(|out| {
            while bytes.len() < at_least
                && let Some(frame) = out.next_frame()
            {
                bytes.extend_from_slice(&frame[wire::HEADER..]);
            }
        });
        bytes
    };
    let messages = |bytes: &[u8]| -> Vec<Value> {
        let lines = bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty());
        lines.map(|l| serde_json::from_slice(l).expect("a whole line")).collect()
    };
    let seq = || core.lock().events.seq;
    let fall_behind = || conn.with(|out| assert!(out.data_lines(1, &vec![b'\n'; wire::MAX_PENDING])));
    for documents in [false, true] {
        fall_behind();
        if documents {
            core.documents_missed(&mut core.lock());
        } else {
            (0..3).for_each(|_| event());
        }
        let got = messages(&read(usize::MAX));
        assert_eq!(got.len(), 1, "one snapshot, with what happened meanwhile in it");
        assert_eq!((&got[0]["method"], &got[0]["params"]["seq"]), (&json!("missed"), &json!(seq())));
        let titles = got[0]["params"]["terminals"].as_array().unwrap().iter().filter(|t| t["title"] == title.as_str());
        assert_eq!(titles.count(), 5);
        event();
        let next = messages(&read(usize::MAX));
        assert_eq!((next.len(), &next[0]["method"]), (1, &json!("event")));
        assert_eq!(next[0]["params"]["seq"], seq());
    }
    // More happens while the snapshot is half read: it still ends whole, and the last one is current.
    fall_behind();
    event();
    let mut bytes = read(1 << 19);
    (0..3).for_each(|_| event());
    bytes.extend(read(usize::MAX));
    let got = messages(&bytes);
    assert!(got.len() == 2 && got.iter().all(|m| m["method"] == "missed"), "{} messages", got.len());
    assert_eq!(got[1]["params"]["seq"], seq());
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_dialed_machine_waits_only_on_the_terminal_never_on_its_children() {
    let (core, root, machine) = here_with_rohan("wait-children");
    let (id, _typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    let address = crate::terminals::address(id);
    {
        let mut st = core.lock();
        st.reg.terminals.get_mut(&1).unwrap().parent = Some(address.clone());
        st.reg.finish(1, Some(7), None, "exited", 1);
    }
    for children in [json!("all"), json!("any"), json!("bogus"), json!(["all"]), Value::Null] {
        let params = json!({"terminal": address, "children": children, "timeout": 0.05});
        let result = call_back(&core, &machine, "terminal.wait", params).await["result"].take();
        assert_eq!((&result["terminal"], &result["reason"]), (&json!(address), &json!("timeout")), "{children}");
        assert_eq!(result["children"], json!([]), "{children}");
    }
    core.lock().reg.terminals.get_mut(&id).unwrap().afar.clear();
    let params = json!({"terminal": address, "children": "all", "timeout": 5});
    let result = asked(&core, "terminal.wait", params).await.unwrap();
    assert_eq!(result["reason"], "children", "{result}");
    assert_eq!((&result["children"][0]["terminal"], &result["children"][0]["exit_code"]), (&json!("t1"), &json!(7)));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

/// Only one direction of a line may break: what can't be sent any more ends it.
/// (A test on Windows cannot close only the reading end: a read under way keeps it open.)
#[cfg(unix)]
#[tokio::test]
async fn a_line_that_can_only_be_heard_is_given_up_with_the_calls_on_it() {
    let (core, root, machine) = here_with_rohan("half-line");
    let mut there = There::new(&core, &machine).await;
    let line = match &core.lock().lines[&machine.id] {
        LineState::Connected(line) => line.clone(),
        _ => panic!("connected"),
    };
    // Nobody reads there any more, but its end still talks.
    let (gone, _) = io::pipe().unwrap();
    there.heard = tokio::process::ChildStdout::from_std(std::process::ChildStdout::from(Owned::from(gone))).unwrap();
    let call = line.call("rohan", "terminal.get", json!({"terminal": "t1"}), Duration::from_secs(60));
    let failed = tokio::time::timeout(Duration::from_secs(10), call).await.expect("not at its deadline").unwrap_err();
    assert!(line_lost(&failed), "{}", failed.message);
    tokio::time::timeout(Duration::from_secs(10), &mut there.task).await.expect("the line closes").unwrap();
    assert!(!matches!(core.lock().lines[&machine.id], LineState::Connected(_)), "it is dialed again");
    drop((core, there));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_machine_that_dialed_in_twice_is_known_on_both_lines() {
    let (core, root, _) = here_with_rohan("two-lines");
    let hello = json!({"core": {"id": "their-id", "name": "desk"}});
    let [old, new, plain] = [(); 3].map(|()| Arc::new(Conn::default()));
    peer_joined(&core, &old, &hello);
    peer_joined(&core, &new, &hello);
    let caller = |conn| from_peer(&core, Some(conn), json!({"caller": "their-id/t3"}))["caller"].take();
    let known = || [&old, &new, &plain].map(|conn| (is_peer(conn), caller(conn)));
    let both = [(true, json!("desk/t3")), (true, json!("desk/t3")), (false, json!("their-id/t3"))];
    assert_eq!(known(), both);
    peer_left(&core, &new);
    assert_eq!(known(), both, "what is still on its way over the old one is no person's here");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_run_there_is_given_up_with_its_caller_only_when_it_waits() {
    let (frames, mut rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    for wait in [true, false] {
        let left = Arc::new(AtomicBool::new(true));
        let params = json!({"argv": ["x"], "wait": wait});
        let call = line.call("away", "terminal.run", params, Duration::from_millis(500));
        let failed = crate::server::SEND_CANCELLED.scope(left, call).await.unwrap_err();
        assert_eq!(failed.kind, if wait { "cancelled" } else { "unavailable" });
        let told = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(told.len(), 2, "the call, and that nobody waits for it");
    }
}

/// 200 notes are being typed when more arrive: those push typed ones out of the queue.
#[tokio::test]
async fn notes_that_arrive_while_a_full_queue_is_typed_follow_once() {
    let (core, root, machine) = here_with_rohan("full-queue");
    let (id, typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let note = |text: String| from_machine(core.clone(), machine.clone(), line.clone(), note_from(id, "t7", &text));
    let block = |text: String| format!("<h0x from=\"rohan/t7\">{text}</h0x>");
    for n in 0..200 {
        note(n.to_string()).await;
    }
    let jobs = core.jobs_rx.lock().unwrap().take().unwrap();
    tokio::spawn(core.clone().run_jobs(jobs));
    let mut got = Vec::new();
    let start = std::time::Instant::now();
    let mut added = false;
    while got.len() < 4 {
        assert!(start.elapsed() < Duration::from_secs(10), "{} writes", got.len());
        got.extend(typed.try_recv());
        if got.len() == 1 && !added {
            added = true;
            // Between the paste and its Enter. One says what a typed one said.
            for text in ["199", "a", "b"] {
                note(text.into()).await;
            }
            assert_eq!(waiting_notes(&core, id).len(), 200);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let text = |notes: Vec<String>| notes.into_iter().map(block).collect::<Vec<_>>().join("\n");
    let all = [text((0..200).map(|n| n.to_string()).collect()), text(vec!["199".into(), "a".into(), "b".into()])];
    assert_eq!(got, all.iter().flat_map(|text| typed_and_sent(id, text)).collect::<Vec<_>>());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(waiting_notes(&core, id).is_empty() && typed.try_recv().is_err());
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn only_the_machine_that_does_not_answer_loses_its_working_statuses() {
    let (core, root, machine) = here_with_rohan("silent-one");
    let other = Machine { name: "other".into(), id: "third".into(), ..machine.clone() };
    core.lock().machines.push(other.clone());
    let terminal = |address: &str, state: &str, word: &str| {
        let status = json!({"state": word, "app": "", "title": "", "msg": ""});
        json!({"address": address, "state": state, "status": status, "records": {"a": status}, "reported": true})
    };
    let list = || {
        vec![
            terminal("t1", "live", "working"),
            terminal("t2", "live", "blocked"),
            terminal("t3", "finished", "working"),
        ]
    };
    mirror_replace(&core, &machine, list());
    mirror_replace(&core, &other, list());
    let words = |id: &str| -> Vec<Value> {
        core.lock().mirrors[id]
            .values()
            .map(|t| json!([t["status"]["state"], t["records"].as_object().unwrap().len()]))
            .collect()
    };
    let before = json!([["working", 1], ["blocked", 1], ["working", 1]]);
    let conn = Arc::new(Conn::default());
    conn.with(|out| out.open(1));
    core.subscribe(&mut core.lock(), Filter::default(), Sink::Framed { conn: conn.clone(), channel: 1 });
    let told = || {
        let mut bytes = Vec::new();
        while let Some(frame) = conn.outbox().next_frame() {
            bytes.extend_from_slice(&frame[wire::HEADER..]);
        }
        let lines = String::from_utf8(bytes).unwrap();
        lines
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["params"]["terminal"].take())
            .collect::<Vec<_>>()
    };
    for (round, events) in [(0, vec![json!("rohan/t1")]), (1, vec![])] {
        forget_working(&core, &mut core.lock(), &machine.id);
        assert_eq!(json!(words(&machine.id)), json!([[null, 0], ["blocked", 1], ["working", 1]]));
        assert_eq!(json!(words(&other.id)), before, "it still answers");
        assert_eq!(told(), events, "dialed in vain {round} times before");
    }
    forget_working(&core, &mut core.lock(), "nobody");
    mirror_replace(&core, &machine, list());
    assert_eq!(json!(words(&machine.id)), before, "back as it says");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

/// A core that dialed in once as `desk` and is away now.
fn desk_is_away(core: &Core) {
    let desk = Peer { name: "desk".into(), calls_me: "mine".into(), outbox: Vec::new() };
    core.lock().peers.insert("their-id".into(), desk);
}

#[tokio::test]
async fn notes_that_cannot_be_saved_for_a_core_that_is_away_are_told_until_they_can() {
    let (core, root, _) = here_with_rohan("peers-unsaved");
    desk_is_away(&core);
    std::fs::create_dir(root.join("peers.json")).unwrap();
    let tell = || tell_peer(&core, &mut core.lock(), "desk/t3", &["news".into()]);
    tell();
    assert_eq!(core.lock().peers["their-id"].outbox.len(), 1, "it still goes out if the core stays up");
    let list = asked(&core, "machine.list", json!({})).await.unwrap();
    assert!(list["save_error"].is_string(), "{list}");
    std::fs::remove_dir(root.join("peers.json")).unwrap();
    tell();
    let list = asked(&core, "machine.list", json!({})).await.unwrap();
    assert!(list.get("save_error").is_none(), "{list}");
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn notes_for_a_core_that_is_away_keep_the_newest_and_say_what_was_dropped() {
    let big = "x".repeat(100_000);
    // As many as wait for one parent here: 200, and 1 MB together.
    for (count, text, drops) in [(200, "", false), (300, "", true), (30, big.as_str(), true)] {
        let (core, root, _) = here_with_rohan("peer-outbox");
        desk_is_away(&core);
        for n in 1..=count {
            tell_peer(&core, &mut core.lock(), "desk/t3", &[format!("note {n} {text}")]);
        }
        let waiting = core.lock().peers["their-id"].outbox.clone();
        let all = serde_json::to_string(&waiting).unwrap();
        assert!(waiting.len() <= 201 && all.len() < 2 << 20, "{count}: {} waiting, {} bytes", waiting.len(), all.len());
        assert!(all.contains(&format!("note {count} ")), "{count}: the newest stays");
        assert_eq!(all.contains("dropped"), drops, "{count}");
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn an_agent_is_told_how_many_waiting_notes_were_dropped() {
    for (sent, dropped) in [(200, None), (205, Some("5"))] {
        let (core, root, machine) = here_with_rohan("notes-dropped");
        let (id, typed) = reachable_from_rohan(&core, Some("working"), &["claude"]);
        let (frames, _rx) = mpsc::unbounded_channel();
        let line = Line::new(frames, &json!({}));
        for _ in 0..sent {
            from_machine(core.clone(), machine.clone(), line.clone(), note_from(id, "t7", "news")).await;
        }
        let jobs = core.jobs_rx.lock().unwrap().take().unwrap();
        tokio::spawn(core.clone().run_jobs(jobs));
        let frames = takes_it_up(&core, id, &typed).await;
        let text = String::from_utf8_lossy(&frames[0][wire::HEADER..]).into_owned();
        let said = text.lines().find(|l| l.contains("dropped"));
        match dropped {
            Some(count) => assert!(said.is_some_and(|l| l.contains(count)), "{sent} sent: {said:?}"),
            None => assert_eq!(said, None, "exactly at the limit"),
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn a_mirror_takes_the_time_of_a_status_and_keeps_its_own_when_an_older_core_sends_none() {
    let (core, root, machine) = here_with_rohan("status-time");
    let id = *core.lock().reg.terminals.keys().next().unwrap();
    let address = crate::terminals::address(id);
    mirror_replace(&core, &machine, vec![json!({"address": address, "state": "live", "turn": 0, "status_ms": 5})]);
    let (frames, _rx) = mpsc::unbounded_channel();
    let line = Line::new(frames, &json!({}));
    let mirrored = || core.lock().mirrors[&machine.id][&format!("rohan/{address}")]["status_ms"].clone();
    let older = json!({"status": null, "records": {}, "reported": true});
    mirror_events(&core, &machine, &line, &event_line("status", &address, older));
    assert_eq!(mirrored(), 5, "an older core there");

    let (tx, mut rx) = mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), Filter::default(), Sink::Waiter(tx));
    core.report_status(&mut core.lock(), id, &[state_report("working")]);
    // All of them first: what the mirror changes is told here too.
    let told: Vec<Value> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    for params in told {
        let event = format!("{}\n", json!({"method": "event", "params": params}));
        mirror_events(&core, &machine, &line, event.as_bytes());
    }
    let here = core.lock().reg.terminals[&id].status_ms;
    assert_eq!(mirrored(), json!(here));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}
