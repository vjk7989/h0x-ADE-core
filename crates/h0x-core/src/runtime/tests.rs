use super::*;
use serde_json::json;

#[tokio::test(start_paused = true)]
async fn keys_pressed_during_a_paste_follow_its_submit() {
    use crate::viewers::{AttachRequest, Display};
    use std::future::{Future, poll_fn};
    use std::task::Poll;

    let (core, root) = test_core();
    let (writer, frames) = mpsc::channel();
    let (bye, _) = mpsc::channel();
    let id = {
        let mut st = core.lock();
        let id =
            st.reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        st.screens.insert(id, Screen::new(80, 24, 1 << 20));
        st.holders.push(Link { writer, pid: 0, instance: "fake".into(), current: true, bye, bye_rx: None });
        id
    };
    let person = Arc::new(crate::wire::Conn::default());
    let channel = core
        .attach(
            &person,
            id,
            AttachRequest {
                observe: false,
                resize_notifications: false,
                history: 0,
                size: (80, 24),
                display: Display::default(),
                resumed: false,
                caller: None,
            },
        )
        .unwrap();
    // Ignore attach's resize frames. From here the fake holder sees only input.
    while frames.try_recv().is_ok() {}
    {
        let sending = core.send(id, "abc", false, None);
        tokio::pin!(sending);
        poll_fn(|cx| {
            assert!(sending.as_mut().poll(cx).is_pending(), "the paste must pause before submit");
            Poll::Ready(())
        })
        .await;
        assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"abc"));
        assert!(frames.try_recv().is_err());
        core.viewer_input(&person, channel, b"Z", false);
        assert!(frames.try_recv().is_err(), "the person's keys must stay held");
        tokio::time::advance(crate::input::PASTE_GAP).await;
        sending.await.unwrap();
        assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\r"));
        assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"Z"));
    }
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn server_exit_flushes_even_when_background_tasks_still_own_core() {
    let (mut core, root) = test_core();
    core.flush_saved().await.unwrap();
    let (release, blocked) = mpsc::channel();
    Arc::get_mut(&mut core).unwrap().registry_writer = RegistryWriter::start(move |_| {
        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(())
    })
    .unwrap();
    let background_owner = core.clone();
    core.save(&core.lock());
    let finish = crate::server::finish(&core);
    tokio::pin!(finish);
    let waited = tokio::time::timeout(Duration::from_millis(10), &mut finish).await.is_err();
    release.send(()).unwrap();
    if waited {
        finish.await.unwrap();
    }
    drop(background_owner);
    remove_root(&root);
    assert!(waited, "serve returned before its queued snapshot finished");
}

#[tokio::test]
async fn server_stop_succeeds_even_when_the_registry_flush_times_out() {
    let (mut core, root) = test_core();
    core.flush_saved().await.unwrap();
    let (release, blocked) = mpsc::channel();
    let mut first = true;
    Arc::get_mut(&mut core).unwrap().registry_writer = RegistryWriter::start(move |_| {
        if first {
            first = false;
            blocked.recv_timeout(Duration::from_secs(15)).unwrap();
        }
        Ok(())
    })
    .unwrap();
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let started = Instant::now();
    let stop = crate::api::dispatch(&call, "server.stop", json!({})).await;
    release.send(()).unwrap();
    core.flush_saved().await.unwrap();
    drop(core);
    remove_root(&root);
    assert!(started.elapsed() >= Duration::from_secs(10), "stuck disks must still time out");
    assert_eq!(stop.unwrap()["stopped"], true);
}

#[tokio::test]
async fn a_wait_leaves_nothing_registered_however_it_ends() {
    let (core, root) = test_core();
    let spec = || crate::wait::WaitSpec { output: Some("never".into()), timeout: Duration::ZERO, after_turn: None };
    let new = || crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
    let (done, quiet) = {
        let mut st = core.lock();
        let done = st.reg.create(new(), now_ms()).unwrap();
        st.reg.finish(done, Some(0), None, "exited", now_ms());
        (done, st.reg.create(new(), now_ms()).unwrap())
    };
    // Neither sends anything afterwards that would clear a stale registration.
    assert_eq!(core.wait(done, spec(), None).await.reason, "exit");
    assert_eq!(core.wait(quiet, spec(), None).await.reason, "timeout");
    let left = {
        let st = core.lock();
        (st.events.subs.len(), st.output_watch.values().map(Vec::len).sum::<usize>())
    };
    drop(core);
    remove_root(&root);
    assert_eq!(left, (0, 0), "(event subscriptions, output watchers) left behind");
}

/// (event subscriptions, output watchers) the core holds right now.
fn waits_registered(core: &Core) -> (usize, usize) {
    let st = core.lock();
    (st.events.subs.len(), st.output_watch.values().map(Vec::len).sum::<usize>())
}

#[tokio::test]
async fn a_cancelled_wait_leaves_the_others_and_a_matched_one_leaves_nothing() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    let spec = |needle: &str| crate::wait::WaitSpec {
        output: Some(needle.into()),
        timeout: Duration::from_secs(60),
        after_turn: None,
    };
    // A client that goes away mid-wait drops the future.
    let mut cancelled = Box::pin(core.wait(id, spec("never"), None));
    assert!(tokio::time::timeout(Duration::from_millis(20), &mut cancelled).await.is_err());
    assert_eq!(waits_registered(&core), (1, 1), "the wait registered before it was cut");
    let mut matching = Box::pin(core.wait(id, spec("준비"), None));
    assert!(tokio::time::timeout(Duration::from_millis(20), &mut matching).await.is_err());
    assert_eq!(waits_registered(&core), (2, 2));
    drop(cancelled);
    let after_cancel = waits_registered(&core);
    // The needle arrives cut inside its first character, as a pipe may deliver it.
    let watcher = core.lock().output_watch[&id][0].clone();
    let word = "준비".as_bytes();
    watcher.send(word[..2].to_vec()).unwrap();
    watcher.send(word[2..].to_vec()).unwrap();
    let matched = tokio::time::timeout(Duration::from_secs(5), matching).await;
    drop(watcher);
    let left = waits_registered(&core);
    drop(core);
    remove_root(&root);
    assert_eq!(after_cancel, (1, 1), "a cancelled wait takes only its own registrations");
    assert_eq!(matched.expect("the cut needle matched").reason, "output");
    assert_eq!(left, (0, 0), "(event subscriptions, output watchers) left behind");
}

#[tokio::test]
async fn waits_that_end_at_once_leave_nothing_registered() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    core.lock().reg.terminals.get_mut(&id).unwrap().turn = 1;
    let spec = |output: Option<&str>, after_turn| crate::wait::WaitSpec {
        output: output.map(String::from),
        timeout: Duration::ZERO,
        after_turn,
    };
    let mut seen = Vec::new();
    // No such terminal: the error path.
    seen.push((core.wait(9999, spec(Some("x"), None), None).await.reason, waits_registered(&core)));
    // Its turn already ended.
    seen.push((core.wait(id, spec(Some("x"), Some(0)), None).await.reason, waits_registered(&core)));
    // A plain wait (no output watch) that times out at once.
    seen.push((core.wait(id, spec(None, None), None).await.reason, waits_registered(&core)));
    // An empty needle: any output matches.
    seen.push((core.wait(id, spec(Some(""), None), None).await.reason, waits_registered(&core)));
    drop(core);
    remove_root(&root);
    let reasons: Vec<_> = seen.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(reasons, ["exit", "status", "timeout", "timeout"]);
    assert!(seen.iter().all(|(_, left)| *left == (0, 0)), "{seen:?}");
}

#[tokio::test]
async fn a_working_program_that_exits_mid_wait_ends_it_with_exit_and_leaves_nothing() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    let idle = new_terminal(&core);
    {
        let mut st = core.lock();
        core.report_status(&mut st, id, &[root_report("working")]);
        core.report_status(&mut st, idle, &[root_report("working")]);
    }
    let plain = || crate::wait::WaitSpec { output: None, timeout: Duration::from_secs(60), after_turn: None };
    let mut exiting = Box::pin(core.wait(id, plain(), None));
    let mut stopping = Box::pin(core.wait(idle, plain(), None));
    assert!(tokio::time::timeout(Duration::from_millis(20), &mut exiting).await.is_err(), "still working");
    assert!(tokio::time::timeout(Duration::from_millis(20), &mut stopping).await.is_err(), "still working");
    assert_eq!(waits_registered(&core), (2, 0));
    {
        let mut st = core.lock();
        // A finish clears the status first, then says how the program ended.
        core.record_finish(&mut st, id, Exit { code: Some(4), signal: None }, "exited");
        core.report_status(&mut st, idle, &[root_report("idle")]);
    }
    let exited = tokio::time::timeout(Duration::from_secs(5), exiting).await;
    let stopped = tokio::time::timeout(Duration::from_secs(5), stopping).await;
    let left = waits_registered(&core);
    drop(core);
    remove_root(&root);
    let exited = exited.expect("the exit ended the wait");
    assert_eq!((exited.reason.as_str(), exited.exit_code), ("exit", Some(4)));
    let stopped = stopped.expect("idle ended the wait");
    assert_eq!(
        (stopped.reason.as_str(), stopped.status.as_deref()),
        ("status", Some("idle")),
        "a live stop is unchanged"
    );
    assert_eq!(left, (0, 0), "(event subscriptions, output watchers) left behind");
}

#[tokio::test]
async fn unsubscribing_a_waiter_twice_or_one_never_subscribed_is_harmless() {
    use crate::events::{Filter, Sink};
    let (core, root) = test_core();
    let (gone, _gone_rx) = tokio::sync::mpsc::unbounded_channel();
    let (kept, _kept_rx) = tokio::sync::mpsc::unbounded_channel();
    let (never, _never_rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
    let conn = Arc::new(crate::wire::Conn::default());
    let counts = {
        let mut st = core.lock();
        // Nothing subscribed at all.
        core.unsubscribe_waiter(&mut st, &never);
        let empty = st.events.subs.len();
        core.subscribe(&mut st, Filter::default(), Sink::Waiter(gone.clone()));
        core.subscribe(&mut st, Filter::default(), Sink::Waiter(kept));
        core.subscribe(&mut st, Filter::default(), Sink::Framed { conn: conn.clone(), channel: 1 });
        core.unsubscribe_waiter(&mut st, &gone);
        let once = st.events.subs.len();
        core.unsubscribe_waiter(&mut st, &gone);
        core.unsubscribe_waiter(&mut st, &never);
        (empty, once, st.events.subs.len(), core.subscribed(&st, &conn, 1))
    };
    drop(core);
    remove_root(&root);
    assert_eq!(counts, (0, 2, 2, true), "(empty, after one, after repeats, framed kept)");
}

fn test_core() -> (Arc<Core>, PathBuf) {
    let root = std::env::temp_dir().join(format!("h0x-core-persistence-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    (core, root)
}

#[tokio::test]
async fn label_and_kill_reply_with_the_record_observed_before_flushing() {
    for method in ["terminal.kill", "terminal.label"] {
        let (mut core, root) = test_core();
        core.flush_saved().await.unwrap();
        let (release, blocked) = mpsc::channel();
        Arc::get_mut(&mut core).unwrap().registry_writer = RegistryWriter::start(move |_| {
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        })
        .unwrap();
        let id = {
            let mut st = core.lock();
            let id = st
                .reg
                .create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, now_ms())
                .unwrap();
            st.reg.finish(id, Some(0), None, "exited", now_ms());
            core.save(&st);
            id
        };
        let reply = {
            let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
            let request =
                crate::api::dispatch(&call, method, json!({"terminal": crate::terminals::address(id), "labels": {}}));
            tokio::pin!(request);
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut request).await.is_err());
            core.lock().reg.terminals.get_mut(&id).unwrap().turn = 1;
            // Label queued a second snapshot; kill reused the existing one.
            release.send(()).unwrap();
            let _ = release.send(());
            request.await.unwrap()
        };
        let captured = reply["turn"].clone();
        drop(core);
        remove_root(&root);
        assert_eq!(captured, 0, "{method} returned a turn observed after its barrier: {reply}");
    }
}

#[cfg(unix)]
#[test]
fn a_blocked_registry_write_does_not_hold_the_core_lock() {
    use std::os::unix::ffi::OsStrExt;
    let root = PathBuf::from(format!("/var/tmp/h0x-core-save-lock-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !core.paths.state.join("terminals.json").exists() {
        assert!(Instant::now() < deadline, "startup registry was not written");
        std::thread::sleep(Duration::from_millis(1));
    }
    let tmp = core.paths.state.join("terminals.tmp");
    let name = std::ffi::CString::new(tmp.as_os_str().as_bytes()).unwrap();
    // Opening this temporary file for writing waits for a reader, like a stalled disk.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (saved, done) = mpsc::channel();
    let saving = core.clone();
    let worker = std::thread::spawn(move || {
        saving.save(&saving.lock());
        saved.send(()).unwrap();
    });
    let returned = done.recv_timeout(Duration::from_millis(250)).is_ok();
    let unlocked = core.state.try_lock().is_ok();
    // Always release the blocked write, even when checking the old synchronous implementation.
    let reader = std::fs::File::open(&tmp).unwrap();
    worker.join().unwrap();
    drop(core);
    drop(reader);
    remove_root(&root);
    assert!(returned && unlocked, "saving to a stalled disk must leave output and input free to take the core lock");
}

#[tokio::test]
async fn a_prepared_restart_survives_sigterm_and_rejects_stop() {
    let root = std::env::temp_dir().join(format!("h0x-core-restart-stop-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    crate::api::dispatch(&call, "server.restart", serde_json::json!({})).await.unwrap();
    crate::restart::on_sigterm(&core);
    assert!(core.paths.state.join("restart-env.json").exists(), "SIGTERM keeps the explicit restart's note");
    let error = crate::api::dispatch(&call, "server.stop", serde_json::json!({})).await.unwrap_err();
    assert_eq!(error.kind, "unavailable");
    assert!(!core.lock().stopping, "a prepared handoff keeps its holders");
    crate::restart::discard(&core.paths);
    core.restart.store(false, std::sync::atomic::Ordering::SeqCst);
    crate::api::dispatch(&call, "server.stop", serde_json::json!({})).await.unwrap();
    assert!(crate::restart::prepare(&core).is_err(), "a stop already in progress wins");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_second_restart_request_is_refused_and_keeps_the_first_note() {
    let (core, root) = test_core();
    let note = core.paths.state.join("restart-env.json");
    crate::restart::prepare(&core).unwrap();
    let first = std::fs::read(&note).unwrap();
    assert!(crate::restart::prepare(&core).is_err());
    assert_eq!(std::fs::read(&note).unwrap(), first, "the refused request neither rewrote nor removed it");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn sigterm_without_a_requested_restart_discards_a_stale_note() {
    let (core, root) = test_core();
    let note = core.paths.state.join("restart-env.json");
    let tmp = core.paths.state.join("restart-env.abandoned.tmp");
    std::fs::write(&note, b"{}").unwrap();
    std::fs::write(&tmp, b"{}").unwrap();
    crate::restart::on_sigterm(&core);
    assert!(!note.exists(), "SIGTERM is not a restart: nothing is handed on");
    assert!(!tmp.exists());
    assert!(crate::restart::prepare(&core).is_err(), "a restart cannot start after SIGTERM");
    assert!(!note.exists());
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn an_unsavable_note_still_restarts_and_leaves_no_temporary_behind() {
    let (core, root) = test_core();
    let note = core.paths.state.join("restart-env.json");
    std::fs::create_dir(&note).unwrap();
    crate::restart::prepare(&core).unwrap();
    assert!(core.restart.load(std::sync::atomic::Ordering::SeqCst), "the restart goes ahead");
    let left: Vec<_> = std::fs::read_dir(&core.paths.state)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    std::fs::remove_dir(&note).unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn host_shutdown_is_lost_without_overriding_explicit_actions() {
    for (killed, stopping, shutdown, expected) in [
        (false, false, false, "exited"),
        (false, false, true, "host_shutdown"),
        (false, true, false, "server_stop"),
        (false, true, true, "server_stop"),
        (true, false, false, "killed"),
        (true, false, true, "killed"),
        (true, true, false, "killed"),
        (true, true, true, "killed"),
    ] {
        assert_eq!(finish_reason(killed, stopping, shutdown), expected);
    }
}

#[cfg(unix)]
#[test]
fn a_new_holder_of_another_build_reports_both_identities() {
    let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-build-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let (stream, mut holder) = UnixStream::pair().unwrap();
    let fake = std::thread::spawn(move || {
        assert_eq!(proto::read(&mut holder).unwrap().unwrap().0, proto::HELLO);
        let welcome = proto::Welcome {
            version: proto::VERSION,
            instance: "other".into(),
            pid: 0,
            build: "other-build".into(),
            previous: "none".into(),
            terminals: vec![],
        };
        io::Write::write_all(&mut holder, &proto::json_frame(proto::WELCOME, 0, &welcome)).unwrap();
        assert_eq!(proto::read(&mut holder).unwrap().unwrap().0, proto::DRAIN);
    });
    let err = core.take_over(stream, true, &root.join("run/core.holder.x.sock"), HOLDER_WAIT).unwrap_err().to_string();
    assert!(err.contains("other-build"), "{err}");
    assert!(err.contains(&crate::client::build_id()), "{err}");
    assert!(core.lock().holders.is_empty());
    fake.join().unwrap();
    drop(core);
    remove_root(&root);
}

/// A frame no core can read: the reader of a link that gets it fails.
#[cfg(unix)]
const GARBAGE: [u8; 9] = [proto::OUTPUT, 1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff];

/// A core with one live terminal on a fake holder. Each connection's hello is
/// answered as told ("welcome", "garbage", or both), and the fake reports
/// what it saw: connection number, then "hello", "no hello" or "closed".
/// "old": of another build, "empty": its program has exited. With "close" its
/// side of the link ends when told to (`close_link`), with "gone" at once, and
/// then nobody can connect any more.
#[cfg(unix)]
fn on_fake_holder(root: &std::path::Path, answers: &[&str]) -> (Arc<Core>, u32, mpsc::Receiver<String>) {
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let id = {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
        let id = st.reg.create(new, now_ms()).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        id
    };
    let welcome = |answer: &str| {
        let exit = answer.contains("empty").then_some(Exit { code: Some(0), signal: None });
        let held = proto::HeldTerminal { id, pid: 0, cols: 80, rows: 24, exit, raw_offset: 0, saved_offset: 0 };
        let welcome = proto::Welcome {
            version: proto::VERSION,
            instance: "fake".into(),
            pid: 0,
            build: if answer.contains("old") { "old".into() } else { crate::client::build_id() },
            previous: "crash".into(),
            terminals: vec![held],
        };
        let mut frames = proto::json_frame(proto::WELCOME, 0, &welcome);
        frames.extend(proto::frame(proto::TAIL, id, b""));
        frames
    };
    let socket = root.join("run/core.holder.fake.sock");
    let listener = platform::listen(&socket).unwrap();
    let answers: Vec<(Vec<u8>, bool, bool)> = answers
        .iter()
        .map(|a| {
            let mut frames = if a.contains("welcome") { welcome(a) } else { vec![] };
            if a.contains("garbage") {
                frames.extend(GARBAGE);
            }
            (frames, a.contains("close"), a.contains("gone"))
        })
        .collect();
    let (heard, reports) = mpsc::channel();
    let endpoint = socket.clone();
    std::thread::spawn(move || {
        for (n, (stream, (answer, close, gone))) in listener.incoming().zip(answers).enumerate() {
            let (mut stream, heard, endpoint) = (stream.unwrap(), heard.clone(), endpoint.clone());
            std::thread::spawn(move || {
                let Ok(Some(_)) = proto::read(&mut stream) else {
                    return heard.send(format!("{n} no hello")).unwrap();
                };
                heard.send(format!("{n} hello")).unwrap();
                std::thread::sleep(Duration::from_millis(50)); // time for the test to act, well within RELINK_WAIT
                let _ = io::Write::write_all(&mut stream, &answer);
                if gone {
                    platform::remove_endpoint(&endpoint);
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                // The core's frames, until it closes.
                while let Ok(Some((kind, ..))) = proto::read(&mut stream) {
                    if close && kind == proto::INPUT {
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                    }
                }
                let _ = heard.send(format!("{n} closed"));
            });
        }
    });
    core.take_over(platform::connect(&socket).unwrap(), false, &socket, HOLDER_WAIT).unwrap();
    (core, id, reports)
}

#[cfg(unix)]
fn reported(reports: &mpsc::Receiver<String>, n: usize) -> Vec<String> {
    let mut seen: Vec<String> = (0..n).map_while(|_| reports.recv_timeout(Duration::from_secs(5)).ok()).collect();
    seen.sort();
    seen
}

/// Live and not ended by losing its holder: left for whoever adopts it next.
#[cfg(unix)]
fn still_live(core: &Core, id: u32) -> bool {
    core.lock().reg.terminals.get(&id).is_some_and(|t| t.is_live() && t.reason.is_none())
}

#[cfg(unix)]
#[test]
fn a_link_whose_reading_fails_reconnects_but_not_twice_in_a_row() {
    let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome garbage", "welcome garbage", ""]);
    assert_eq!(
        reported(&reports, 5),
        ["0 closed", "0 hello", "1 closed", "1 hello", "2 no hello"],
        "each failed link closes; the first failure reconnects, the second soon after does not"
    );
    assert!(core.lock().holders.is_empty());
    assert!(still_live(&core, id));
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[test]
fn a_reconnect_the_holder_never_answers_gives_up_and_frees_holder_start() {
    let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome garbage", ""]);
    assert_eq!(reported(&reports, 4), ["0 closed", "0 hello", "1 closed", "1 hello"]);
    let start = Instant::now();
    while core.holder_start.try_lock().is_err() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(core.holder_start.try_lock().is_ok(), "runs and stops can start holders again");
    assert!(still_live(&core, id));
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[test]
fn a_reconnect_whose_handshake_is_done_is_not_cut_however_slow_the_rest() {
    let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome garbage", "welcome"]);
    while reports.recv_timeout(Duration::from_secs(5)).unwrap() != "1 hello" {}
    // Adopting waits for this lock: slow, but after the welcome came in time.
    let st = core.lock();
    std::thread::sleep(RELINK_WAIT * 3);
    drop(st);
    let start = Instant::now();
    while core.lock().holders.is_empty() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(RELINK_WAIT * 2);
    assert_eq!(core.lock().holders.len(), 1, "the new link stays");
    assert!(reports.try_iter().all(|r| r != "1 closed"), "and is not cut");
    assert!(still_live(&core, id));
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[test]
fn a_reconnect_that_fails_leaves_the_holders_terminals_live() {
    let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome garbage", "garbage"]);
    assert_eq!(reported(&reports, 4), ["0 closed", "0 hello", "1 closed", "1 hello"]);
    assert!(core.lock().holders.is_empty());
    assert!(still_live(&core, id), "its holder still answers: nothing ends");
    drop(core);
    remove_root(&root);
}

/// Lets the fake holder close the link it has now (its answer says `close`).
#[cfg(unix)]
fn close_link(core: &Core) {
    let start = Instant::now();
    loop {
        if let Some(link) = core.lock().holders.first() {
            return link.input(1, b"close");
        }
        assert!(start.elapsed() < Duration::from_secs(5), "no holder to close the link of");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn a_link_that_only_closes_reconnects_once_and_never_ends_programs() {
    let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-relink-{}", platform::random_hex()));
    let (core, id, reports) = on_fake_holder(&root, &["welcome close", "welcome close", "", ""]);
    close_link(&core);
    assert_eq!(reported(&reports, 3), ["0 closed", "0 hello", "1 hello"]);
    close_link(&core); // the new link works, and closes soon after too
    assert_eq!(
        reported(&reports, 3),
        ["1 closed", "2 no hello", "3 no hello"],
        "no second takeover so soon, only a look whether the holder is still there"
    );
    assert!(core.lock().holders.is_empty());
    assert!(still_live(&core, id), "its holder still answers: nothing ends");
    assert!(core.lock().disconnected.contains_key("fake"), "a stop can still reach it");
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[test]
fn a_closed_link_to_a_holder_that_is_gone_loses_its_terminals() {
    // Gone at once, or still taking one connection on its way out.
    for answers in [&["welcome gone"][..], &["welcome close", "gone"]] {
        let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-relink-{}", platform::random_hex()));
        let (core, id, _reports) = on_fake_holder(&root, answers);
        if answers.len() == 2 {
            close_link(&core);
        }
        let start = Instant::now();
        while still_live(&core, id) && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let st = core.lock();
        let t = &st.reg.terminals[&id];
        assert_eq!((t.is_live(), t.reason.as_deref()), (false, Some("holder_lost")), "{answers:?}");
        assert!(st.holders.is_empty() && st.disconnected.is_empty(), "{answers:?}");
        drop(st);
        drop(core);
        remove_root(&root);
    }
}

#[cfg(unix)]
#[test]
fn a_draining_holder_is_taken_back_only_while_it_runs_something() {
    for (answers, back) in
        [(["old empty welcome close", "welcome"], false), (["old welcome close", "old welcome"], true)]
    {
        let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-relink-{}", platform::random_hex()));
        let (core, id, reports) = on_fake_holder(&root, &answers);
        close_link(&core);
        if back {
            assert_eq!(reported(&reports, 3), ["0 closed", "0 hello", "1 hello"]);
            assert!(still_live(&core, id));
        } else {
            assert_eq!(reported(&reports, 2), ["0 closed", "0 hello"]);
            assert!(reports.recv_timeout(Duration::from_millis(300)).is_err(), "nothing to go back for");
            assert!(core.lock().holders.is_empty());
            assert_eq!(core.lock().reg.terminals[&id].reason.as_deref(), Some("exited"));
        }
        drop(core);
        remove_root(&root);
    }
}

#[cfg(unix)]
#[test]
fn a_link_that_closes_while_stopping_or_restarting_is_not_taken_back() {
    for restart in [false, true] {
        let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-relink-{}", platform::random_hex()));
        let (core, _, reports) = on_fake_holder(&root, &["welcome close", "welcome"]);
        if restart {
            core.restart.store(true, std::sync::atomic::Ordering::SeqCst);
        } else {
            core.lock().stopping = true;
        }
        close_link(&core);
        assert_eq!(reported(&reports, 2), ["0 closed", "0 hello"]);
        assert!(reports.recv_timeout(Duration::from_millis(300)).is_err(), "restart: {restart}");
        assert!(core.lock().holders.is_empty());
        drop(core);
        remove_root(&root);
    }
}

#[test]
fn adopting_shows_each_output_once_whatever_the_saved_screen_and_offsets() {
    let (core, root) = test_core();
    let mut screen = Screen::new(80, 24, core.history_bytes());
    screen.write(b"one\r\n");
    let one = screen.snapshot().unwrap();
    let all = b"one\r\ntwo\r\n";
    // (how the last core left, its saved screen, raw and saved offset, tail, shown, exact)
    type Case<'a> = (&'a str, Option<&'a [u8]>, Option<(u64, u64)>, &'a [u8], &'a [&'a str], bool);
    let cases: [Case; 11] = [
        ("handover", Some(&one), Some((0, 5)), all, &["one", "two"], true),
        ("handover", Some(&one), Some((0, 5)), b"one\r\n", &["one"], true),
        // The tail starts inside what the screen holds, right behind it, or later.
        ("handover", Some(&one), Some((3, 5)), b"\r\ntwo\r\n", &["one", "two"], true),
        ("handover", Some(&one), Some((5, 5)), b"two\r\n", &["one", "two"], true),
        ("handover", Some(&one), Some((9, 5)), b"two\r\n", &["one", "two"], true),
        ("handover", Some(&one), Some((0, u64::MAX)), b"one\r\n", &["one"], true),
        // An older holder says no offsets and sends only what is new.
        ("handover", Some(&one), None, b"two\r\n", &["one", "two"], true),
        // No usable screen: the whole tail.
        ("handover", None, Some((0, 5)), all, &["one", "two"], false),
        ("handover", Some(b""), Some((0, 5)), all, &["one", "two"], false),
        ("handover", Some(&one[..one.len() / 2]), Some((0, 5)), all, &["one", "two"], false),
        // The screen saved at the handover before a crash is not used.
        ("crash", Some(&one), Some((0, 5)), all, &["one", "two"], false),
    ];
    for (n, (previous, saved, offsets, tail, shown, exact)) in cases.into_iter().enumerate() {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
        let id = st.reg.create(new, now_ms()).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        if let Some(bytes) = saved {
            std::fs::write(core.snapshot_path(id), bytes).unwrap();
        }
        let mut held = json!({"id": id, "pid": 1, "cols": 80, "rows": 24, "exit": null});
        if let Some((raw, saved)) = offsets {
            held["raw_offset"] = raw.into();
            held["saved_offset"] = saved.into();
        }
        let welcome = proto::Welcome {
            version: proto::VERSION,
            instance: "fake".into(),
            pid: 0,
            build: crate::client::build_id(),
            previous: previous.into(),
            terminals: vec![proto::parse(held.to_string().as_bytes()).unwrap()],
        };
        core.adopt(&mut st, &welcome, HashMap::from([(id, tail.to_vec())]));
        let text = core.screen_text(&st, id).unwrap();
        assert_eq!(text.split_whitespace().collect::<Vec<_>>(), shown, "case {n}");
        assert_eq!(st.reg.terminals[&id].screen, if exact { "exact" } else { "inexact" }, "case {n}");
    }
    drop(core);
    remove_root(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn waiting_for_holder_start_does_not_block_the_core_executor() {
    let root = PathBuf::from(format!("/var/tmp/h0x-core-holder-start-{}", platform::random_hex()));
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let (ready, entered) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let c = core.clone();
    let blocker = std::thread::spawn(move || {
        let _starting = c.holder_start.lock().unwrap();
        ready.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(1));
        // Prevent any real holder from starting, including if the regression stalls the executor.
        c.lock().stopping = true;
    });
    entered.recv().unwrap();
    let c = core.clone();
    let start = tokio::spawn(async move { c.ensure_holder().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let answered_while_starting = !core.lock().stopping;
    let _ = release.send(());
    blocker.join().unwrap();
    assert!(start.await.unwrap().is_err());
    drop(core);
    remove_root(&root);
    assert!(answered_while_starting, "holder startup blocked the core executor");
}

/// Holder threads can keep the core, and so its registry writer, alive a
/// moment after the test drops it: a last snapshot may still land.
fn remove_root(root: impl AsRef<std::path::Path>) {
    let start = Instant::now();
    loop {
        match std::fs::remove_dir_all(root.as_ref()) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) if start.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("removing {}: {e}", root.as_ref().display()),
        }
    }
}

#[tokio::test]
async fn a_flood_of_status_flips_costs_no_event_text_and_few_saves() {
    let (mut core, root) = test_core();
    core.flush_saved().await.unwrap();
    let writes = count_writes(&mut core);
    let report = |state: &'static str, id: &str, message: String| ghostty_vt::StatusReport {
        state,
        kind: None,
        progress: None,
        id: id.into(),
        app: String::new(),
        title: String::new(),
        message,
    };
    let id = {
        let mut st = core.lock();
        let id =
            st.reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0).unwrap();
        let big = "m".repeat(2048);
        let fill: Vec<_> = (0..300).map(|i| report("idle", &format!("r{i}"), big.clone())).collect();
        core.report_status(&mut st, id, &fill);
        id
    };
    core.save_if_dirty();
    core.flush_saved().await.unwrap();
    let (saved, seq) = (writes.load(std::sync::atomic::Ordering::SeqCst), core.lock().events.seq);
    let flips: Vec<_> =
        (0..4000).map(|i| report(if i % 2 == 0 { "working" } else { "idle" }, "", String::new())).collect();
    // The burst window is one that cannot end (an instant ahead of now has no time elapsed): a slow
    // runner cannot cross into a new second while the flips go in.
    *core.word_saves.lock().unwrap() = (Instant::now() + Duration::from_secs(3600), 0);
    let started = Instant::now();
    {
        let mut st = core.lock();
        core.report_status(&mut st, id, &flips);
        let t = &st.reg.terminals[&id];
        assert_eq!(t.records.len(), 255, "the cap holds");
        assert_eq!(t.turn, 2000, "every working to idle still counts a turn");
        // The same events as before: a status per word, a turn per ended turn (and the
        // update of the records that was still waiting for its timer, told first).
        assert_eq!(st.events.seq - seq, 1 + 4000 + 2000);
    }
    assert!(started.elapsed() < Duration::from_secs(5), "4000 flips took {:?}", started.elapsed());
    let written = || writes.load(std::sync::atomic::Ordering::SeqCst);
    assert!(written() <= saved + SAVE_BURST as usize, "saves are paced, not one per flip: {}", written() - saved);
    core.save_if_dirty();
    core.flush_saved().await.unwrap();
    let after = written();
    core.save_if_dirty();
    core.flush_saved().await.unwrap();
    assert_eq!(written(), after, "clean state is not saved again");
    assert!(after > saved && !core.dirty.load(std::sync::atomic::Ordering::SeqCst), "the final state was written");
    drop(core);
    remove_root(&root);
}

fn root_report(state: &'static str) -> ghostty_vt::StatusReport {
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

fn new_terminal(core: &Core) -> u32 {
    core.lock().reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0).unwrap()
}

/// Swaps the registry writer for one that only counts writes (flush the old one first).
fn count_writes(core: &mut Arc<Core>) -> Arc<std::sync::atomic::AtomicUsize> {
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = writes.clone();
    Arc::get_mut(core).unwrap().registry_writer = RegistryWriter::start(move |_| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    })
    .unwrap();
    writes
}

/// The terminal as the registry file on disk has it.
fn saved_terminal(root: &std::path::Path, id: u32) -> crate::terminals::Terminal {
    let bytes = std::fs::read(root.join("state").join("terminals.json")).unwrap();
    let mut reg: crate::terminals::Registry = serde_json::from_slice(&bytes).unwrap();
    reg.terminals.remove(&id).expect("saved")
}

#[tokio::test]
async fn new_words_are_saved_at_once_up_to_a_burst_a_second_and_then_paced() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut core, root) = test_core();
    core.flush_saved().await.unwrap();
    let writes = count_writes(&mut core);
    let id = new_terminal(&core);
    let seq = core.lock().events.seq;
    core.report_status(&mut core.lock(), id, &[]);
    core.flush_saved().await.unwrap();
    assert_eq!((core.lock().events.seq, writes.load(SeqCst)), (seq, 0), "an empty batch tells and saves nothing");

    // The burst window cannot end (an instant ahead of now has no time elapsed), so a slow runner
    // cannot cross into a new second. And each flip is flushed before the next: the registry writer
    // keeps only the newest of the saves queued behind a busy write, so without it the count of
    // writes would depend on how fast the writer thread wakes.
    *core.word_saves.lock().unwrap() = (Instant::now() + Duration::from_secs(3600), 0);
    for i in 0..10 {
        core.report_status(&mut core.lock(), id, &[root_report(if i % 2 == 0 { "working" } else { "idle" })]);
        core.flush_saved().await.unwrap();
    }
    assert_eq!(writes.load(SeqCst), SAVE_BURST as usize, "the first words of a second are saved at once");
    assert!(core.dirty.load(SeqCst) && core.save_urgent.load(SeqCst), "the rest is owed within SAVE_PACE");
    core.save_if_dirty();
    core.flush_saved().await.unwrap();
    assert_eq!(writes.load(SeqCst), SAVE_BURST as usize + 1);

    *core.word_saves.lock().unwrap() = (Instant::now() - Duration::from_secs(2), SAVE_BURST);
    core.report_status(&mut core.lock(), id, &[root_report("working")]);
    core.flush_saved().await.unwrap();
    assert_eq!(writes.load(SeqCst), SAVE_BURST as usize + 2, "a new second: saved at once again");
    assert!(!core.dirty.load(SeqCst));

    let progress = ghostty_vt::StatusReport { message: "half way".into(), ..root_report("working") };
    core.report_status(&mut core.lock(), id, &[progress]);
    core.flush_saved().await.unwrap();
    assert_eq!(writes.load(SeqCst), SAVE_BURST as usize + 2, "the same word with a new message waits for save_soon");
    assert!(core.dirty.load(SeqCst));
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn updates_to_the_same_word_are_told_once_a_window_and_in_order_with_word_changes() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), crate::events::Filter::default(), crate::events::Sink::Waiter(tx));
    let drain = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>| {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    };
    let said = |message: &str| ghostty_vt::StatusReport { message: message.into(), ..root_report("working") };
    core.report_status(&mut core.lock(), id, &[root_report("working")]);
    assert_eq!(drain(&mut rx).len(), 1, "a new word is told at once");
    // Inside a window that has just opened, updates wait.
    core.lock().reg.terminals.get_mut(&id).unwrap().status_sent = Some(Instant::now() + Duration::from_secs(3600));
    let updates: Vec<_> = (0..100).map(|i| said(&format!("step {i}"))).collect();
    core.report_status(&mut core.lock(), id, &updates);
    assert!(drain(&mut rx).is_empty(), "no event per report");
    assert!(core.lock().reg.terminals[&id].status_owed);
    // The next word change tells what was owed first, so the order holds.
    core.report_status(&mut core.lock(), id, &[said("last"), root_report("blocked")]);
    let events = drain(&mut rx);
    let words: Vec<_> = events
        .iter()
        .map(|e| {
            (e["type"].as_str().unwrap(), e["data"]["status"]["state"].as_str(), e["data"]["status"]["msg"].as_str())
        })
        .collect();
    assert_eq!(
        words,
        [("status", Some("working"), Some("last")), ("status", Some("blocked"), None), ("turn", None, None)]
    );
    assert_eq!(events[2]["data"]["state"], "blocked");
    assert!(!core.lock().reg.terminals[&id].status_owed);
    drop(core);
    remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn an_update_left_waiting_is_told_by_the_timer() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    tokio::spawn(core.clone().flush_statuses_when_due());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), crate::events::Filter::default(), crate::events::Sink::Waiter(tx));
    core.report_status(&mut core.lock(), id, &[root_report("working")]);
    assert!(rx.try_recv().is_ok());
    core.lock().reg.terminals.get_mut(&id).unwrap().status_sent = Some(Instant::now() + Duration::from_secs(3600));
    let said = ghostty_vt::StatusReport { message: "later".into(), ..root_report("working") };
    core.report_status(&mut core.lock(), id, &[said]);
    assert!(rx.try_recv().is_err(), "not at once");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let event = rx.try_recv().expect("told when the window is over");
    assert_eq!(event["data"]["status"]["msg"], "later");
    assert!(rx.try_recv().is_err(), "once");
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_graceful_stop_writes_what_save_soon_held_back() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    core.report_status(&mut core.lock(), id, &[root_report("working")]);
    let held = ghostty_vt::StatusReport { message: "held back".into(), ..root_report("working") };
    core.report_status(&mut core.lock(), id, &[held]);
    core.flush_saved().await.unwrap();
    assert_eq!(saved_terminal(&root, id).status.unwrap().msg, "", "a message alone waits for save_soon");
    crate::server::finish(&core).await.unwrap();
    assert_eq!(saved_terminal(&root, id).status.unwrap().msg, "held back", "a stop does not lose it");
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_new_word_is_on_disk_before_any_stop() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    core.report_status(&mut core.lock(), id, &[root_report("working"), root_report("blocked")]);
    // Killed here: no stop and no save_if_dirty, only what the writer already has.
    core.flush_saved().await.unwrap();
    let saved = saved_terminal(&root, id);
    assert_eq!((saved.status.unwrap().state.as_str(), saved.turn), ("blocked", 1));
    assert!(!core.dirty.load(std::sync::atomic::Ordering::SeqCst), "nothing left owed");
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn every_stuck_word_and_turn_end_in_a_chunk_is_told_in_order_as_it_was() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), crate::events::Filter::default(), crate::events::Sink::Waiter(tx));
    let mut told = |reports: &[ghostty_vt::StatusReport]| {
        core.report_status(&mut core.lock(), id, reports);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    };
    // Status events by word, turn events by turn number and the word it ended in.
    let kinds = |events: &[serde_json::Value]| -> Vec<(String, String)> {
        events
            .iter()
            .map(|e| match e["type"].as_str().unwrap() {
                "status" => ("status".into(), e["data"]["status"]["state"].as_str().unwrap().into()),
                _ => ("turn".into(), format!("{} {}", e["data"]["turn"], e["data"]["state"].as_str().unwrap())),
            })
            .collect()
    };
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
    told(&[root_report("working")]);
    core.lock().reg.terminals.get_mut(&id).unwrap().status_sent = Some(Instant::now() + Duration::from_secs(3600));
    let child = ghostty_vt::StatusReport { id: "sub".into(), ..root_report("working") };
    let events = told(&[child, root_report("error"), root_report("working")]);
    assert_eq!(
        kinds(&events),
        [pair("status", "working"), pair("status", "error"), pair("turn", "1 error"), pair("status", "working")]
    );
    for status in &events[..2] {
        assert_eq!(status["data"]["records"]["sub"]["state"], "working", "the whole record set, as before");
        assert_eq!(status["data"]["reported"], true);
    }

    let events =
        told(&[root_report("blocked"), root_report("working"), root_report("blocked"), root_report("working")]);
    assert_eq!(
        kinds(&events),
        [
            pair("status", "blocked"),
            pair("turn", "2 blocked"),
            pair("status", "working"),
            pair("status", "blocked"),
            pair("turn", "3 blocked"),
            pair("status", "working"),
        ],
        "each stuck word keeps its own event, with the state it had"
    );
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_wait_ends_on_a_turn_that_ended_and_restarted_in_one_chunk() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    core.report_status(&mut core.lock(), id, &[root_report("working")]);
    let spec = crate::wait::WaitSpec { output: None, timeout: Duration::from_secs(5), after_turn: None };
    let ended = {
        let waiting = core.wait(id, spec, None);
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err(), "still working");
        // An agent that finishes and picks up its next prompt before the core reads.
        core.report_status(&mut core.lock(), id, &[root_report("idle"), root_report("working")]);
        tokio::time::timeout(Duration::from_secs(2), waiting).await
    };
    let ended = ended.expect("the wait missed the turn's end");
    assert_eq!((ended.ended, ended.reason.as_str()), (true, "status"));
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_turn_that_ended_done_and_restarted_in_one_chunk_still_says_done() {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    core.report_status(&mut core.lock(), id, &[root_report("working")]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    core.subscribe(&mut core.lock(), crate::events::Filter::default(), crate::events::Sink::Waiter(tx));
    core.report_status(&mut core.lock(), id, &[root_report("done"), root_report("working")]);
    let mut turns = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if event["type"] == "turn" {
            turns.push(event["data"].clone());
        }
    }
    // The bridge tells the phone a turn finished from a turn event that says done or idle.
    assert!(turns.iter().any(|t| t["state"] == "done"), "the finished turn is told: {turns:?}");
    drop(core);
    remove_root(&root);
}

// `text.redact` as a client calls it: through `api::dispatch`, params as JSON.
// Tokens are split with `concat!` so no whole secret shape sits in the source.

/// The reply's `text` (the only key in the result), or the method's error.
async fn text_redact(params: serde_json::Value) -> Result<String, crate::rpc::RpcError> {
    let (core, root) = test_core();
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let reply = crate::api::dispatch(&call, "text.redact", params).await;
    drop(core);
    remove_root(&root);
    reply.map(|v| {
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["text"], "{v}");
        v["text"].as_str().unwrap().to_string()
    })
}

async fn redacted(text: &str) -> String {
    text_redact(json!({"text": text})).await.unwrap_or_else(|e| panic!("{}: {}", e.kind, e.message))
}

#[tokio::test]
async fn text_redact_rpc_hides_the_common_secret_shapes() {
    let cases = [
        (
            concat!(
                "use sk-ant-api03-",
                "Xq9vB2mN7pL4kR8tW1yZ3cF6hJ0dS5gA-_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789-AbCdEfAA now"
            ),
            "use [redacted] now",
        ),
        (
            concat!("OPENAI sk-proj-", "Ab12Cd34Ef56Gh78Ij90Kl12Mn34Op56Qr78St90Uv12Wx34Yz56_T3BlbkFJ."),
            "OPENAI [redacted].",
        ),
        (concat!("sk-", "aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789aBcDeFgHiJkL"), "[redacted]"),
        (
            concat!("git clone https://gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789@github.com/o/r"),
            "git clone https://[redacted]@github.com/o/r",
        ),
        (
            concat!("github", "_pat_11ABCDEFG0aBcDeFgHiJkLmN_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789aBcDeFgHiJkLmNoPq"),
            "[redacted]",
        ),
        (concat!("id AKIA", "IOSFODNN7EXAMPLE end"), "id [redacted] end"),
        (
            concat!("AWS_SECRET_ACCESS_KEY=", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
            "AWS_SECRET_ACCESS_KEY=[redacted]",
        ),
        (concat!("slack xo", "xb-2048123456789-2048123456789-AbCdEfGhIjKlMnOpQrStUvWx"), "slack [redacted]"),
        (
            "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA1x\nq2Zr+abc/def==\n-----END RSA PRIVATE KEY-----\nafter",
            "before\n[redacted]\nafter",
        ),
        ("password=correcthorsebattery", "password=[redacted]"),
        (
            concat!("Authorization: Bearer ", "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlMTIz"),
            "Authorization: Bearer [redacted]",
        ),
        (r#"api_key: "abcd1234efgh5678ijkl""#, r#"api_key: "[redacted]""#),
        // A prefixed token inside once-escaped JSON (a log line holding a JSON body).
        (
            concat!(r#"{"body":"{\"token\":\"gh"#, r#"p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789\"}"}"#),
            r#"{"body":"{\"token\":\"[redacted]\"}"}"#,
        ),
    ];
    for (text, want) in cases {
        assert_eq!(redacted(text).await, want, "{text}");
    }
}

#[tokio::test]
async fn text_redact_rpc_hides_a_bare_jwt() {
    let jwt = concat!(
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        ".eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
    );
    assert_eq!(redacted(&format!("session {jwt} expired")).await, "session [redacted] expired");
}

#[tokio::test]
async fn text_redact_rpc_hides_a_google_api_key() {
    let out = redacted(concat!("GOOGLE AI", "zaSyD-9tSrke72PouQMnMX-a7eZSW0jkFMBWY")).await;
    assert_eq!(out, "GOOGLE [redacted]");
}

#[tokio::test]
async fn text_redact_rpc_hides_a_stripe_live_key() {
    let out = redacted(concat!("stripe sk_", "live_4eC39HqLyjWDarjtT1zdp7dc")).await;
    assert_eq!(out, "stripe [redacted]");
}

#[tokio::test]
async fn text_redact_rpc_hides_the_secret_line_of_an_aws_credentials_file() {
    // ~/.aws/credentials writes `name = value`, with spaces around the `=`.
    let file = concat!(
        "[default]\naws_access_key_id = AKIA",
        "IOSFODNN7EXAMPLE\naws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n"
    );
    let out = redacted(file).await;
    assert_eq!(out, "[default]\naws_access_key_id = [redacted]\naws_secret_access_key = [redacted]\n");
}

#[tokio::test]
async fn text_redact_rpc_hides_all_of_a_password_with_symbols() {
    let out = redacted("password=Sup3r!Secret#99 then").await;
    assert!(!out.contains("Secret#99"), "{out}");
    assert_eq!(out, "password=[redacted] then");
}

#[tokio::test]
async fn text_redact_rpc_finds_a_key_name_inside_escaped_json() {
    // The name has no known prefix: only `api_key` says the value is a secret.
    let out = redacted(r#"{"body":"{\"api_key\":\"abcd1234efgh5678\"}"}"#).await;
    assert_eq!(out, r#"{"body":"{\"api_key\":\"[redacted]\"}"}"#);
}

#[tokio::test]
async fn text_redact_rpc_missing_null_or_empty_text_is_empty() {
    for params in [json!({}), serde_json::Value::Null, json!({"text": ""})] {
        assert_eq!(text_redact(params.clone()).await.map_err(|e| e.kind), Ok(String::new()), "{params}");
    }
}

#[tokio::test]
async fn text_redact_rpc_rejects_a_text_that_is_not_a_string_without_echoing_it() {
    let token = concat!("gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789");
    for params in [json!({"text": 42}), json!({"text": [token]}), json!({"text": {"inner": token}})] {
        let err = text_redact(params.clone()).await.unwrap_err();
        assert_eq!(err.kind, "invalid_params", "{params}");
        assert!(!err.message.contains(token) && !err.hint.contains(token), "{}", err.message);
    }
}

#[tokio::test]
async fn text_redact_rpc_redacts_a_secret_ending_exactly_at_64_kb_and_refuses_one_byte_more() {
    let max = 65_536;
    let token = concat!("gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789");
    let pad = "x".repeat(max - token.len() - 1);
    let text = format!("{pad} {token}");
    assert_eq!(text.len(), max);
    assert_eq!(redacted(&text).await, format!("{pad} [redacted]"));
    // One byte more: an error and no text at all, not even a redacted part.
    let err = text_redact(json!({"text": format!("x{text}")})).await.unwrap_err();
    assert_eq!((err.kind.as_str(), err.code), ("too_large", -32000));
    assert!(
        !err.message.contains(token) && !err.hint.contains(token) && !err.message.contains("xxxx"),
        "{}",
        err.message
    );
}

#[tokio::test]
async fn text_redact_rpc_redacts_a_key_split_across_a_line_break() {
    // A Bearer token on the next line is still the token.
    let out = redacted(concat!("Authorization: Bearer\r\n", "eyJhbGciOiJIUzI1NiJ9.e30.c2lnbmF0dXJl1")).await;
    assert_eq!(out, "Authorization: Bearer\r\n[redacted]");
    // A long key wrapped by a terminal: the part before the break goes, the break stays.
    let out = redacted(concat!("key sk-ant-api03-", "ABCDEFGHIJKLMNOPQRST\r\nUVWXYZ0123456789abcd end")).await;
    assert!(out.starts_with("key [redacted]\r\n"), "{out}");
    assert!(!out.contains("ABCDEFGHIJ"), "{out}");
}

#[tokio::test]
async fn text_redact_rpc_redacts_many_secrets_in_one_text() {
    let shapes = [
        concat!("sk-proj-", "aBcDeFgHiJkLmNoPqRsT"),
        concat!("gh", "p_aBcDeFgHiJkLmNoPqRsTuVwXyZ0123456789"),
        concat!("xo", "xb-2048123456789-AbCdEfGh"),
        concat!("AKIA", "IOSFODNN7EXAMPLE"),
    ];
    let text: String = (0..400).map(|i| format!("line {i}: {} ok\n", shapes[i % shapes.len()])).collect();
    let want: String = (0..400).map(|i| format!("line {i}: [redacted] ok\n")).collect();
    assert_eq!(redacted(&text).await, want);
}

#[tokio::test]
async fn text_redact_rpc_keeps_unicode_cjk_and_emoji_intact() {
    let token = concat!("sk-proj-", "aBcDeFgHiJkLmNoPqRsT");
    let text = format!("日本語 {token} 🔑 naïve café ✓ — 中文\n鍵{token}🔑 👩‍💻 ok");
    assert_eq!(redacted(&text).await, "日本語 [redacted] 🔑 naïve café ✓ — 中文\n鍵[redacted]🔑 👩‍💻 ok");
    let plain = "提示：请修复 bug 🐛 in état été — Ünïcödé ✓ 🇮🇳";
    assert_eq!(redacted(plain).await, plain);
}

#[tokio::test]
async fn text_redact_rpc_leaves_windows_paths_alone() {
    for path in [
        r"C:\Users\x\proj",
        r"C:\Users\x\proj\src\main.rs",
        r"cd C:\Program Files\HyperOx\bin && dir",
        r"\\server\share\team-project\build-output",
        r"\\?\C:\Users\x\AppData\Local\Temp\h0x-1234567890abcdef",
        r"C:\Users\x\.ssh\id_ed25519.pub",
        r#"{"cwd":"C:\\Users\\x\\proj"}"#,
    ] {
        assert_eq!(redacted(path).await, path);
    }
}

#[tokio::test]
async fn text_redact_rpc_handles_a_64_kb_line_without_spaces_quickly() {
    let blob = "QUJDRA".repeat(10_900);
    let text = format!("{blob}&token=abcdefgh12345678");
    assert!(text.len() <= 65_536);
    let started = Instant::now();
    assert_eq!(redacted(&text).await, format!("{blob}&token=[redacted]"));
    // Shapes that start a match at every byte but never finish one.
    for unit in ["-----BEGIN ", "Bearer\t", "key:", "sk-x"] {
        let text = unit.repeat(65_536 / unit.len());
        assert!(text_redact(json!({"text": text})).await.is_ok(), "{unit}");
    }
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

#[tokio::test]
async fn the_runtime_size_fallback_and_history_match_the_config_defaults() {
    let (core, root) = test_core();
    let defaults = crate::config::Config::default();
    let config = core.paths.config.clone();
    let mut seen = Vec::new();
    // Missing file, empty file, broken TOML, unusable headless: all give the defaults,
    // so the runtime fallback cannot drift from `Config::headless`.
    for text in [None, Some(""), Some("headless = "), Some("headless = \"wide\"\n"), Some("headless = \"0x0\"\n")] {
        if let Some(text) = text {
            std::fs::write(&config, text).unwrap();
        }
        seen.push((text, core.headless()));
    }
    let expected = defaults.headless().unwrap();
    assert_eq!(expected, (160, 50));
    for (text, size) in &seen {
        assert_eq!(*size, expected, "{text:?}");
    }
    std::fs::remove_file(&config).unwrap();
    assert_eq!(core.history_bytes(), defaults.history_bytes());
    assert_eq!(core.history_bytes(), (3.6 * 1024.0 * 1024.0) as usize);

    std::fs::write(&config, "headless = \"200x120\"\nhistory_mb = 0.0\n").unwrap();
    assert_eq!((core.headless(), core.history_bytes()), ((200, 120), 0), "explicit values still win");
    std::fs::write(&config, "headless = \"1x1\"\nhistory_mb = -4.0\n").unwrap();
    assert_eq!((core.headless(), core.history_bytes()), ((1, 1), 0));
    // A broken file drops every setting back to the defaults, not just the broken one.
    std::fs::write(&config, "headless = \"200x120\"\nhistory_mb = \n").unwrap();
    assert_eq!((core.headless(), core.history_bytes()), ((160, 50), defaults.history_bytes()));
    drop(core);
    remove_root(&root);
}

/// What a subscriber hears when a holder whose program reported `tail` while
/// unwatched is adopted after a crash or a failed read (not a handover).
fn status_events_on_crash_adoption(tail: &[u8]) -> Vec<serde_json::Value> {
    use crate::events::{Filter, Sink};
    use std::sync::atomic::AtomicBool;
    let (core, root) = test_core();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let id = {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() };
        let id = st.reg.create(new, now_ms()).unwrap();
        let t = st.reg.terminals.get_mut(&id).unwrap();
        t.holder = Some("fake".into());
        t.reported = true;
        t.status = Some(crate::status::Status {
            state: "working".into(),
            kind: None,
            progress: None,
            app: String::new(),
            title: String::new(),
            msg: String::new(),
        });
        core.subscribe(&mut st, Filter::default(), Sink::Plain { tx, behind: Arc::new(AtomicBool::new(false)) });
        id
    };
    let welcome = proto::Welcome {
        version: proto::VERSION,
        instance: "fake".into(),
        pid: 0,
        build: crate::client::build_id(),
        previous: "crash".into(),
        terminals: vec![proto::HeldTerminal {
            id,
            pid: 1,
            cols: 80,
            rows: 24,
            exit: None,
            raw_offset: 0,
            saved_offset: 0,
        }],
    };
    {
        let mut st = core.lock();
        core.adopt(&mut st, &welcome, HashMap::from([(id, tail.to_vec())]));
    }
    let mut events = Vec::new();
    while let Ok(line) = rx.try_recv() {
        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
        events.push(msg["params"].clone());
    }
    drop(core);
    remove_root(&root);
    events.into_iter().filter(|e| e["type"] == "status").collect()
}

#[test]
fn adopting_a_holder_announces_a_status_its_tail_changed() {
    let events = status_events_on_crash_adoption(b"\x1b]7501;state=working\x1b\\\x1b]7501;state=idle\x1b\\");
    assert_eq!(events.len(), 1, "one status event for the final word, not one per replayed report: {events:?}");
    assert_eq!(events[0]["data"]["status"]["state"], "idle");
}

#[test]
fn adopting_a_holder_whose_tail_repeats_the_status_announces_nothing() {
    let events = status_events_on_crash_adoption(b"\x1b]7501;state=working\x1b\\");
    assert!(events.is_empty(), "a replay of what subscribers already heard: {events:?}");
}

#[test]
fn adopting_a_holder_with_no_tail_or_only_plain_output_announces_nothing() {
    for tail in [&b""[..], b"plain output\r\n", b"\x1b]7501;state=wor"] {
        let events = status_events_on_crash_adoption(tail);
        assert!(events.is_empty(), "{tail:?}: nothing new for subscribers: {events:?}");
    }
}

/// A registry writer whose saves fail while `failing` is set, counting every attempt.
fn flaky_writer(core: &mut Arc<Core>) -> (Arc<std::sync::atomic::AtomicBool>, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    let failing = Arc::new(AtomicBool::new(true));
    let attempts = Arc::new(AtomicUsize::new(0));
    let (fail, count) = (failing.clone(), attempts.clone());
    Arc::get_mut(core).unwrap().registry_writer = RegistryWriter::start(move |_| {
        count.fetch_add(1, SeqCst);
        if fail.load(SeqCst) { Err(io::Error::other("No space left on device")) } else { Ok(()) }
    })
    .unwrap();
    (failing, attempts)
}

#[tokio::test]
async fn a_failing_save_is_unavailable_keeps_results_retries_and_clears_on_recovery() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut core, root) = test_core();
    core.flush_saved().await.unwrap();
    let (failing, attempts) = flaky_writer(&mut core);
    let id = {
        let mut st = core.lock();
        let id = st
            .reg
            .create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, now_ms())
            .unwrap();
        st.reg.finish(id, Some(0), None, "exited", now_ms());
        id
    };
    let address = crate::terminals::address(id);
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    // Repeated failures: each mutation reports the same error, and its result stays.
    for value in ["one", "two", "three"] {
        let labels = json!({"terminal": address, "labels": {"disk": value}});
        let err = crate::api::dispatch(&call, "terminal.label", labels).await.unwrap_err();
        assert_eq!(err.kind, "unavailable", "{}", err.message);
        for part in ["cannot save terminals", "No space left on device", "may already have completed"] {
            assert!(err.message.contains(part), "{part:?} missing: {}", err.message);
        }
        let got = crate::api::dispatch(&call, "terminal.get", json!({"terminal": address})).await;
        assert_eq!(got.unwrap()["labels"]["disk"], value, "an observed read is not failed by the disk");
        assert!(core.flush_saved().await.is_err(), "the failure is still pending after {value}");
        let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
        assert!(list["save_error"].as_str().unwrap().contains("No space left on device"), "{list}");
    }
    // Retried without another mutation.
    let seen = attempts.load(SeqCst);
    let deadline = Instant::now() + Duration::from_secs(10);
    while attempts.load(SeqCst) == seen {
        assert!(Instant::now() < deadline, "a failed save was never retried");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    failing.store(false, SeqCst);
    let deadline = Instant::now() + Duration::from_secs(15);
    while core.flush_saved().await.is_err() {
        assert!(Instant::now() < deadline, "a recovered disk never cleared the error");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let labels = json!({"terminal": address, "labels": {"disk": "restored"}});
    let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
    assert!(list.get("save_error").is_none(), "{list}");
    assert_eq!(crate::api::dispatch(&call, "terminal.label", labels).await.unwrap()["labels"]["disk"], "restored");
    core.flush_saved().await.unwrap();
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn damaged_documents_are_told_with_the_path_they_are_kept_at_and_good_ones_are_not() {
    for (text, damaged) in [(r#"{"app": {"value": 1, "version": 1}}"#, false), ("{broken", true)] {
        let (core, root) = test_core();
        drop(core);
        std::fs::write(root.join("state/docs.json"), text).unwrap();
        let paths = Paths {
            state: root.join("state"),
            config: root.join("config.toml"),
            socket: root.join("run/core.sock"),
            holder_socket: root.join("run/core.holder.sock"),
        };
        let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
        assert!(list.get("save_error").is_none(), "{list}");
        match list.get("set_aside") {
            Some(told) => {
                let kept = root.join("state").join("docs.json.bad");
                assert!(damaged && told.as_str().unwrap().ends_with(&kept.display().to_string()), "{list}");
                assert_eq!(std::fs::read_to_string(kept).unwrap(), text);
            }
            None => assert!(!damaged, "{list}"),
        }
        drop(core);
        remove_root(&root);
    }
}

#[tokio::test]
async fn unread_documents_are_neither_shown_empty_nor_replaced_until_they_can_be_read() {
    let (core, root) = test_core();
    drop(core);
    let docs = root.join("state/docs.json");
    std::fs::create_dir(&docs).unwrap();
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    let core = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let set = json!({"name": "app", "value": 1, "version": 0});
    for (method, params) in [("doc.get", json!({"name": "app"})), ("doc.set", set)] {
        assert_eq!(crate::api::dispatch(&call, method, params).await.unwrap_err().kind, "unavailable");
    }
    let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
    assert!(list["save_error"].as_str().unwrap().contains("can't be read"), "{list}");
    std::fs::remove_dir(&docs).unwrap();
    std::fs::write(&docs, r#"{"app": {"value": "kept", "version": 7}}"#).unwrap();
    let got = crate::api::dispatch(&call, "doc.get", json!({"name": "app"})).await.unwrap();
    assert_eq!(got, json!({"value": "kept", "version": 7}));
    let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
    assert_eq!(list, json!({"machines": []}));
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_machine_is_not_renamed_or_removed_when_that_cannot_be_saved() {
    let (core, root) = test_core();
    let machine =
        json!({"name": "box", "target": "me@box", "session": null, "id": "m1", "host": "box", "version": "1"});
    core.lock().machines.push(serde_json::from_value(machine).unwrap());
    std::fs::create_dir(root.join("state/machines.json")).unwrap();
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let rename = json!({"machine": "box", "new_name": "vps"});
    for (method, params) in [("machine.rename", rename), ("machine.rm", json!({"machine": "box"}))] {
        let err = crate::api::dispatch(&call, method, params).await.unwrap_err();
        assert_eq!((err.kind.as_str(), err.message.contains("cannot save machines")), ("unavailable", true));
        let names: Vec<_> = core.lock().machines.iter().map(|m| m.name.clone()).collect();
        assert_eq!(names, ["box"], "{method}");
    }
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn an_empty_registry_flushes_at_once_and_lists_machines_as_an_empty_array() {
    let (core, root) = test_core();
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), core.flush_saved()).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(5), core.flush_observed()).await.unwrap().unwrap();
    }
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    for params in [json!({}), json!({"all": true})] {
        let list = crate::api::dispatch(&call, "terminal.list", params).await.unwrap();
        assert_eq!(list.get("machines"), Some(&json!([])), "never missing: {list}");
        assert_eq!(list["terminals"], json!([]), "{list}");
    }
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn keep_off_finishes_only_a_terminal_without_a_holder() {
    for (holder, reason, state, finished_reason) in [
        (None, Some("holder_lost"), "finished", json!("holder_lost")),
        (None, Some("signaled"), "finished", json!("signaled")),
        (None, None, "finished", json!("holder_lost")),
        (Some("h1"), None, "live", json!(null)),
    ] {
        let (core, root) = test_core();
        let id = {
            let mut st = core.lock();
            let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() };
            let id = st.reg.create(new, now_ms()).unwrap();
            let t = st.reg.terminals.get_mut(&id).unwrap();
            t.holder = holder.map(Into::into);
            t.pid = holder.map(|_| 42);
            t.reason = reason.map(Into::into);
            id
        };
        let address = crate::terminals::address(id);
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let off = json!({"terminal": address, "keep": false});
        let r = crate::api::dispatch(&call, "terminal.keep", off).await.unwrap();
        assert_eq!(r["state"], state, "{holder:?} {reason:?}: {r}");
        assert_eq!(r["keep"], false, "{r}");
        if state == "finished" {
            assert_eq!(r["reason"], finished_reason, "{r}");
            assert_eq!(core.lock().reg.terminals[&id].state, "finished", "the reply is what the registry holds");
            // Finished: keeping it again is refused, not silently ignored.
            let on = json!({"terminal": address, "keep": true});
            assert_eq!(crate::api::dispatch(&call, "terminal.keep", on).await.unwrap_err().kind, "invalid_params");
        }
        core.flush_saved().await.unwrap();
        drop(core);
        remove_root(&root);
    }
}

#[tokio::test]
async fn a_late_first_spawn_failure_backs_off_when_kept_and_finishes_when_not() {
    for keep in [true, false] {
        let (core, root) = test_core();
        // Kept: the first failure, then the failed replacement.
        let delays: &[u64] = if keep { &[1500, 3000] } else { &[0] };
        {
            let mut st = core.lock();
            let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], keep, ..Default::default() };
            let id = st.reg.create(new, now_ms()).unwrap();
            st.reg.terminals.get_mut(&id).unwrap().reason = Some("spawn_pending".into());
            for &delay in delays {
                st.reg.terminals.get_mut(&id).unwrap().holder = Some("h1".into());
                let before = now_ms();
                core.spawn_failed(&mut st, id);
                let t = &st.reg.terminals[&id];
                assert_eq!((t.is_live(), t.reason.as_deref()), (keep, Some("holder_lost")));
                assert_eq!((t.holder.as_deref(), t.pid), (None, None), "keep={keep}");
                assert_eq!(t.finished_ms.is_none(), keep);
                assert_eq!(t.restart_delay_ms, delay, "keep={keep}");
                if keep {
                    assert!(t.restart_after_ms >= before + delay, "{} < {before} + {delay}", t.restart_after_ms);
                } else {
                    assert_eq!(t.restart_after_ms, 0);
                }
            }
        }
        core.flush_saved().await.unwrap();
        drop(core);
        remove_root(&root);
    }
}

#[test]
fn an_observer_never_sets_the_size_and_its_leaving_resizes_nothing() {
    use crate::viewers::AttachRequest;
    let (core, root) = test_core();
    let id = {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], cols: 73, rows: 19, ..Default::default() };
        let id = st.reg.create(new, 0).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().pid = Some(10);
        st.screens.insert(id, ghostty_vt::Terminal::new(73, 19, 1 << 20));
        id
    };
    let size = |core: &Core| {
        let st = core.lock();
        let t = &st.reg.terminals[&id];
        (t.cols, t.rows)
    };
    let request = |observe, size| AttachRequest {
        observe,
        resize_notifications: false,
        history: 0,
        size,
        display: Default::default(),
        resumed: false,
        caller: None,
    };
    let watcher = Arc::new(crate::wire::Conn::default());
    let watching = core.attach(&watcher, id, request(true, (40, 10))).unwrap();
    assert_eq!(size(&core), (73, 19), "watching alone keeps the starting size");
    let typist = Arc::new(crate::wire::Conn::default());
    let typing = core.attach(&typist, id, request(false, (100, 30))).unwrap();
    assert_eq!(size(&core), (100, 30), "a typing viewer sets it");
    let second = core.attach(&watcher, id, request(true, (1, 1))).unwrap();
    assert_eq!(size(&core), (100, 30), "a later observer does not take it over");
    core.detach(&watcher, Some(watching));
    assert_eq!(size(&core), (100, 30), "an observer leaving resizes nothing");
    core.detach(&typist, Some(typing));
    assert_eq!(size(&core), core.headless(), "the last typing viewer gone: headless, observers aside");
    core.detach(&watcher, Some(second));
    assert_eq!(size(&core), core.headless());
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_finished_rm_terminal_stays_for_its_waits_and_goes_with_the_last_even_a_cancelled_one() {
    let (core, root) = test_core();
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let wait = |t: &str| Box::pin(crate::api::dispatch(&call, "terminal.wait", json!({"terminal": t, "timeout": 60})));
    // A live `--rm` terminal with a screen and a file put beside it, and what of it is left.
    let start = || {
        let mut st = core.lock();
        let new = crate::terminals::NewTerminal { argv: vec!["sh".into()], rm: true, ..Default::default() };
        let id = st.reg.create(new, now_ms()).unwrap();
        let mut screen = Screen::new(80, 24, 1000);
        screen.write(b"its output");
        st.screens.insert(id, screen);
        crate::put::stage(&core.paths.state, id, "file", b"x").unwrap();
        (id, crate::terminals::address(id))
    };
    let left = |id: u32| {
        let listed = core.lock().reg.terminals.contains_key(&id);
        (listed, core.snapshot_path(id).exists(), crate::put::dir(&core.paths.state, id).exists())
    };
    let end = |id: u32| core.record_finish(&mut core.lock(), id, Exit { code: Some(5), signal: None }, "exited");
    let brief = Duration::from_millis(50);

    // Nobody waits: gone at once.
    let (id, _) = start();
    end(id);
    assert_eq!(left(id), (false, false, false));

    // A wait cancelled while it runs changes nothing; the other one still gets the exit code.
    let (id, t) = start();
    let (mut cancelled, mut kept) = (wait(&t), wait(&t));
    assert!(tokio::time::timeout(brief, &mut cancelled).await.is_err());
    assert!(tokio::time::timeout(brief, &mut kept).await.is_err());
    drop(cancelled);
    assert_eq!(left(id), (true, false, true), "still running");
    end(id);
    assert_eq!(left(id), (true, true, true), "kept to be read");
    assert_eq!(kept.await.unwrap()["exit_code"], 5);
    assert_eq!(left(id), (false, false, false));

    // The only wait is cancelled after the end, before it could answer.
    let (id, t) = start();
    let mut only = wait(&t);
    assert!(tokio::time::timeout(brief, &mut only).await.is_err());
    end(id);
    assert!(left(id).0);
    drop(only);
    assert_eq!(left(id), (false, false, false));
    let waiting = core.lock().waiting.len();
    drop(core);
    remove_root(&root);
    assert_eq!(waiting, 0);
}

fn on_fake_link(core: &Core) -> (u32, mpsc::Receiver<Vec<u8>>) {
    let (link, frames) = Link::fake("fake");
    let id = new_terminal(core);
    let mut st = core.lock();
    let t = st.reg.terminals.get_mut(&id).unwrap();
    (t.holder, t.pid, t.scope) = (Some("fake".into()), Some(7), Some("old".into()));
    st.holders.push(link);
    (id, frames)
}

#[tokio::test(start_paused = true)]
async fn a_kill_ends_only_the_program_it_was_asked_for() {
    use std::future::{Future, poll_fn};

    let (core, root) = test_core();
    let (id, frames) = on_fake_link(&core);
    {
        let ids = [id];
        let kill = core.kill(&ids);
        tokio::pin!(kill);
        poll_fn(|cx| {
            assert!(kill.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        // A wake got there before the kill looked again.
        core.lock().reg.terminals.get_mut(&id).unwrap().scope = Some("new".into());
        kill.await;
    }
    let hup = proto::json_frame(proto::SIGNAL, id, &proto::Signal { signal: platform::signal::HUP });
    assert_eq!(frames.try_iter().collect::<Vec<_>>(), [hup]);
    drop(core);
    remove_root(&root);
}

#[tokio::test(start_paused = true)]
async fn a_holder_that_never_answers_leaves_one_foreground_question_behind() {
    let (core, root) = test_core();
    let (id, _frames) = on_fake_link(&core);
    for _ in 0..3 {
        assert_eq!(core.foreground(id).await, -1);
    }
    assert_eq!(core.lock().foreground[&id].len(), 1);
    drop(core);
    remove_root(&root);
}

impl Link {
    /// A holder that only shows what it is sent.
    pub(crate) fn fake(instance: &str) -> (Link, mpsc::Receiver<Vec<u8>>) {
        let (writer, frames) = mpsc::channel();
        let (bye, _) = mpsc::channel();
        (Link { writer, pid: 0, instance: instance.into(), current: true, bye, bye_rx: None }, frames)
    }
}

/// A core whose folder has room for the short names of unix sockets.
fn scratch_core() -> (Arc<Core>, PathBuf) {
    let root = platform::test_scratch().join(format!("h0x-core-{}", &platform::random_hex()[..12]));
    (start_on(&root), root)
}

/// A holder at a new socket. It answers nothing, or (`answers`) the hello and the goodbye.
/// What each of its connections sent, by frame kind, arrives when that connection ends.
fn scripted_holder(root: &std::path::Path, instance: &str, answers: bool) -> (PathBuf, mpsc::Receiver<Vec<u8>>) {
    let pipe = format!("h0x-core-test-{}", platform::random_hex());
    let socket = if cfg!(windows) { PathBuf::from(r"\\.\pipe\").join(pipe) } else { root.join("run").join(instance) };
    let listener = platform::listen(&socket).unwrap();
    let (tell, seen) = mpsc::channel();
    let welcome = proto::Welcome {
        version: proto::VERSION,
        instance: instance.into(),
        pid: 0,
        build: crate::client::build_id(),
        previous: "crash".into(),
        terminals: vec![],
    };
    let welcome = proto::json_frame(proto::WELCOME, 0, &welcome);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, tell, welcome) = (stream.unwrap(), tell.clone(), welcome.clone());
            std::thread::spawn(move || {
                let mut kinds = Vec::new();
                while let Ok(Some((kind, _, payload))) = proto::read(&mut stream) {
                    kinds.push(kind);
                    if answers && kind == proto::HELLO {
                        let _ = io::Write::write_all(&mut stream, &welcome);
                    }
                    if kind == proto::GOODBYE {
                        assert_eq!(proto::parse::<Goodbye>(&payload).unwrap(), Goodbye::Shutdown);
                        if answers {
                            let _ = io::Write::write_all(&mut stream, &proto::frame(proto::BYE, 0, &[]));
                        }
                        break;
                    }
                }
                let _ = tell.send(kinds);
            });
        }
    });
    (socket, seen)
}

/// `socket` as a lost holder that is tried again after 50 ms.
fn lose_holder(core: &Arc<Core>, key: &str, socket: &std::path::Path) {
    {
        let mut st = core.lock();
        st.disconnected.insert(key.into(), socket.into());
        st.relink_pauses.insert(key.into(), (Instant::now(), Duration::from_millis(50)));
    }
    core.keep_trying(key.into(), socket.into());
}

#[tokio::test]
async fn a_stop_during_a_try_says_goodbye_to_every_holder_and_connects_to_none_afterwards() {
    let (core, root) = scratch_core();
    let (linked, linked_saw) = scripted_holder(&root, "linked", true);
    let (lost, lost_saw) = scripted_holder(&root, "lost", false);
    core.take_over(platform::connect(&linked).unwrap(), false, &linked, HOLDER_WAIT).unwrap();
    let id = new_terminal(&core);
    core.lock().reg.terminals.get_mut(&id).unwrap().holder = Some("lost".into());
    lose_holder(&core, "lost", &lost);
    // The first try got no answer and ended; the next one starts 100 ms later.
    assert_eq!(lost_saw.recv_timeout(Duration::from_secs(5)).unwrap(), [proto::HELLO]);
    std::thread::sleep(Duration::from_millis(150));
    core.shutdown().await.unwrap();
    let linked: Vec<_> = linked_saw.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(linked, [proto::HELLO, proto::GOODBYE]);
    let mut tries: Vec<_> = lost_saw.try_iter().collect();
    assert_eq!(tries.pop().as_deref(), Some(&[proto::HELLO, proto::GOODBYE][..]), "the last one ends it");
    assert!(tries.iter().all(|t| *t == [proto::HELLO]), "{tries:?}");
    assert_eq!(core.lock().reg.terminals[&id].reason.as_deref(), Some("server_stop"));
    assert!(lost_saw.recv_timeout(Duration::from_millis(900)).is_err(), "tried again after the stop");
    assert!(core.lock().disconnected.is_empty() && core.lock().holders.is_empty());
    drop(core);
    remove_root(&root);
}

#[test]
fn a_lost_holder_is_connected_to_only_while_core_neither_stops_nor_restarts() {
    for going in ["on", "to stop", "to restart"] {
        let (core, root) = scratch_core();
        let (lost, seen) = scripted_holder(&root, "lost", false);
        lose_holder(&core, "lost", &lost);
        core.lock().stopping = going == "to stop";
        core.restart.store(going == "to restart", std::sync::atomic::Ordering::SeqCst);
        assert_eq!(seen.recv_timeout(Duration::from_secs(1)).is_ok(), going == "on", "core goes {going}");
        core.lock().stopping = true;
        drop(core);
        remove_root(&root);
    }
}

fn start_on(root: &std::path::Path) -> Arc<Core> {
    let paths = Paths {
        state: root.join("state"),
        config: root.join("config.toml"),
        socket: root.join("run/core.sock"),
        holder_socket: root.join("run/core.holder.sock"),
    };
    paths.create_dirs().unwrap();
    Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() }).unwrap()
}

#[tokio::test]
async fn the_newest_damaged_documents_are_the_ones_told_and_the_older_copy_stays() {
    let (core, root) = test_core();
    drop(core);
    let state = root.join("state");
    for (text, kept) in [("{first", "docs.json.bad"), ("{second", "docs.json.bad-2")] {
        std::fs::write(state.join("docs.json"), text).unwrap();
        let core = start_on(&root);
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
        let told = list["set_aside"].as_str().unwrap();
        assert!(told.ends_with(&state.join(kept).display().to_string()), "{told}");
        assert_eq!(std::fs::read_to_string(state.join(kept)).unwrap(), text);
    }
    assert_eq!(std::fs::read_to_string(state.join("docs.json.bad")).unwrap(), "{first");
    remove_root(&root);
}

#[tokio::test]
async fn documents_that_cannot_be_written_keep_their_old_value_until_they_can() {
    let (core, root) = test_core();
    let blocked = root.join("state/docs.tmp");
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let set = |value: &str, version: u64| json!({"name": "app", "value": value, "version": version});
    let get = || crate::api::dispatch(&call, "doc.get", json!({"name": "app"}));
    crate::api::dispatch(&call, "doc.set", set("one", 0)).await.unwrap();
    std::fs::create_dir(&blocked).unwrap();
    for _ in 0..2 {
        let err = crate::api::dispatch(&call, "doc.set", set("two", 1)).await.unwrap_err();
        assert!(err.message.contains("cannot save document"), "{}", err.message);
        assert_eq!(get().await.unwrap(), json!({"value": "one", "version": 1}));
    }
    std::fs::remove_dir(&blocked).unwrap();
    assert_eq!(crate::api::dispatch(&call, "doc.set", set("three", 1)).await.unwrap()["version"], 2);
    drop(core);
    let core = start_on(&root);
    assert_eq!(serde_json::to_value(&core.lock().docs["app"]).unwrap(), json!({"value": "three", "version": 2}));
    drop(core);
    remove_root(&root);
}

/// Another program stands in the agent's place: the agent's old reports, read once more after a crash,
/// do not make it the agent; a report that is new after a restart does.
#[test]
fn only_a_new_report_makes_what_is_in_front_the_agent() {
    for (previous, takes_text) in [("crash", false), ("handover", true)] {
        let (core, root) = test_core();
        let id = new_terminal(&core);
        let front = |pid| {
            let argv = vec!["x".to_string()];
            Some(crate::foreground::Foreground { pid, name: "x".into(), argv, cwd: "/".into() })
        };
        let mut st = core.lock();
        let t = st.reg.terminals.get_mut(&id).unwrap();
        (t.holder, t.reported, t.reporter, t.foreground) = (Some("fake".into()), true, Some(7), front(8));
        std::fs::write(core.snapshot_path(id), Screen::new(80, 24, 1 << 20).snapshot().unwrap()).unwrap();
        let held = proto::HeldTerminal { id, pid: 1, cols: 80, rows: 24, exit: None, raw_offset: 0, saved_offset: 0 };
        let welcome = proto::Welcome {
            version: proto::VERSION,
            instance: "fake".into(),
            pid: 0,
            build: crate::client::build_id(),
            previous: previous.into(),
            terminals: vec![held],
        };
        core.adopt(&mut st, &welcome, HashMap::from([(id, b"\x1b]7501;state=idle\x1b\\".to_vec())]));
        core.foreground_is(&mut st, id, front(8));
        assert_eq!(!crate::foreground::agent_left(&st.reg.terminals[&id]), takes_text, "{previous}");
        drop(st);
        drop(core);
        remove_root(&root);
    }
}

const SESSION: &str = "123e4567-e89b-42d3-a456-426614174000";

/// A kept terminal without a program, asleep or lost, on a holder that only shows what it is
/// sent. `agent`: Codex ran there, in `SESSION`.
fn kept_without_a_shell(core: &Core, asleep: bool, agent: bool) -> (u32, mpsc::Receiver<Vec<u8>>) {
    let (link, frames) = Link::fake("fake");
    let id = new_terminal(core);
    let mut st = core.lock();
    st.holders.push(link);
    let t = st.reg.terminals.get_mut(&id).unwrap();
    (t.keep, t.asleep, t.reason) = (true, asleep, Some(if asleep { "asleep" } else { "holder_lost" }.into()));
    t.cwd = core.paths.state.display().to_string();
    t.agent = agent.then(|| crate::terminals::AgentRun {
        agent: "codex".into(),
        id: Some(SESSION.into()),
        flags: vec![],
        started_ms: 5,
    });
    (id, frames)
}

/// Answers the holder's part of a start, and the new shell prints its prompt.
async fn starts_its_shell(core: &Core, id: u32, frames: &mpsc::Receiver<Vec<u8>>) {
    let start = Instant::now();
    while !frames.try_iter().any(|f| f[0] == proto::SPAWN) {
        assert!(start.elapsed() < Duration::from_secs(5), "no shell was asked for");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut st = core.lock();
    core.spawn_result(&mut st, "fake", id, Ok(8));
    core.output(&mut st, id, b"$ ");
}

async fn woken(
    core: &Arc<Core>,
    id: u32,
    frames: &mpsc::Receiver<Vec<u8>>,
) -> Result<serde_json::Value, crate::rpc::RpcError> {
    let call = crate::api::Call { core, conn: None, plain: None, peer: None };
    let wake = crate::api::dispatch(&call, "terminal.wake", json!({"terminal": crate::terminals::address(id)}));
    tokio::join!(wake, starts_its_shell(core, id, frames)).0
}

/// Whether a person who looks at terminal `id`, its screen or its record, reads about the resume.
async fn told_of_the_resume(core: &Arc<Core>, id: u32) -> bool {
    let call = crate::api::Call { core, conn: None, plain: None, peer: None };
    for _ in 0..30 {
        let asked = json!({"terminal": crate::terminals::address(id)});
        let record = crate::api::dispatch(&call, "terminal.get", asked).await.unwrap();
        let screen = core.screen_text(&core.lock(), id).unwrap_or_default();
        if format!("{record}{screen}").to_lowercase().contains("resume") {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn a_woken_shell_is_reported_as_running_when_the_disk_is_full() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut core, root) = test_core();
    core.flush_saved().await.unwrap();
    let (failing, _) = flaky_writer(&mut core);
    let (id, frames) = kept_without_a_shell(&core, true, false);
    let woke = woken(&core, id, &frames).await;
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
    failing.store(false, SeqCst);
    assert!(list["save_error"].as_str().is_some_and(|why| why.contains("No space left on device")), "{list}");
    let woke = woke.unwrap_or_else(|e| panic!("its shell runs, yet: {}", e.message));
    assert_eq!((woke["pid"].as_u64(), woke.get("asleep")), (Some(8), None), "{woke}");
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_damaged_config_still_gives_kept_terminals_a_shell_and_is_told() {
    for asleep in [false, true] {
        let (core, root) = test_core();
        std::fs::write(root.join("config.toml"), "[broken").unwrap();
        let (id, frames) = kept_without_a_shell(&core, asleep, false);
        if asleep {
            woken(&core, id, &frames).await.unwrap();
        } else {
            tokio::join!(core.clone().recover_kept(true), starts_its_shell(&core, id, &frames));
        }
        assert_eq!(core.lock().reg.terminals[&id].pid, Some(8), "asleep: {asleep}");
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
        assert!(list.to_string().contains("config.toml"), "asleep: {asleep}: {list}");
        drop(core);
        remove_root(&root);
    }
}

#[tokio::test]
async fn a_session_about_to_be_resumed_is_on_disk_until_its_line_is_typed() {
    for asleep in [false, true] {
        let (core, root) = test_core();
        std::fs::write(root.join("config.toml"), "shell = ['/bin/sh']").unwrap();
        let (id, frames) = kept_without_a_shell(&core, asleep, true);
        if asleep {
            woken(&core, id, &frames).await.unwrap();
        } else {
            tokio::join!(core.clone().recover_kept(true), starts_its_shell(&core, id, &frames));
        }
        core.flush_saved().await.unwrap();
        let typed = frames.try_iter().any(|f| f[0] == proto::INPUT);
        let saved = std::fs::read_to_string(root.join("state/terminals.json")).unwrap();
        assert!(!typed, "the prompt takes longer to settle than this test needs");
        assert!(saved.contains(SESSION), "asleep: {asleep}: a stop now loses the session: {saved}");
        drop(core);
        remove_root(&root);
    }
}

#[tokio::test]
async fn a_shell_that_cannot_take_the_resume_line_says_so_only_when_there_was_an_agent() {
    for (shell, agent) in
        [(r"C:\Windows\System32\cmd.exe", true), ("/usr/bin/nu", true), ("xonsh", true), ("/usr/bin/nu", false)]
    {
        let (core, root) = test_core();
        std::fs::write(root.join("config.toml"), format!("shell = ['{shell}']")).unwrap();
        let (id, frames) = kept_without_a_shell(&core, true, agent);
        woken(&core, id, &frames).await.unwrap();
        assert_eq!(told_of_the_resume(&core, id).await, agent, "{shell}, an agent: {agent}");
        assert!(!frames.try_iter().any(|f| f[0] == proto::INPUT), "{shell}: nothing is typed");
        drop(core);
        remove_root(&root);
    }
}

#[tokio::test]
async fn a_resume_line_that_could_not_be_typed_is_told_in_its_terminal() {
    let (core, root) = test_core();
    std::fs::write(root.join("config.toml"), "shell = ['/bin/sh']").unwrap();
    let (id, frames) = kept_without_a_shell(&core, true, true);
    woken(&core, id, &frames).await.unwrap();
    // Its holder stops answering before the prompt has settled.
    core.lock().holders.clear();
    assert!(told_of_the_resume(&core, id).await, "the person sees a plain shell and no reason");
    drop(core);
    remove_root(&root);
}

/// A core with a terminal, a computer `v0` and a core that dialed in once and is away.
fn core_with_state() -> (Arc<Core>, PathBuf, u32) {
    let (core, root) = test_core();
    let id = new_terminal(&core);
    let machine = json!({"name": "v0", "target": "me@box", "session": null, "id": "m1", "host": "box", "version": "1"});
    let peer = json!({"name": "desk", "calls_me": "here"});
    let mut st = core.lock();
    st.machines.push(serde_json::from_value(machine).unwrap());
    st.peers.insert("p1".into(), serde_json::from_value(peer).unwrap());
    drop(st);
    (core, root, id)
}

/// The `n`th change of each saved file that a call makes, from 1: the file, the method, its parameters.
fn changes(id: u32, n: u32) -> [(&'static str, &'static str, serde_json::Value); 3] {
    let (before, now) = (format!("v{}", n - 1), format!("v{n}"));
    [
        (
            "terminals.json",
            "terminal.label",
            json!({"terminal": crate::terminals::address(id), "labels": {"saved": now}}),
        ),
        ("docs.json", "doc.set", json!({"name": "app", "value": now, "version": n - 1})),
        ("machines.json", "machine.rename", json!({"machine": before, "new_name": now})),
    ]
}

/// What the files hold after the `n`th change, as a core that starts on them has it.
fn assert_saved(core: &Core, id: u32, n: u32, notes: &[&str]) {
    let now = format!("v{n}");
    let st = core.lock();
    assert_eq!(st.reg.terminals[&id].labels["saved"], now);
    assert_eq!((&st.docs["app"].value, st.docs["app"].version), (&json!(now), u64::from(n)));
    assert_eq!(st.machines.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), [now.as_str()]);
    let waiting = serde_json::to_string(&st.peers["p1"].outbox).unwrap();
    assert!(st.peers["p1"].name == "desk" && notes.iter().all(|note| waiting.contains(note)), "{waiting}");
}

#[tokio::test]
async fn a_full_disk_leaves_every_saved_file_whole_is_told_and_the_next_save_heals_it() {
    let (core, root, id) = core_with_state();
    let state = root.join("state");
    let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
    let note = |text: &str| crate::remote::tell_peer(&core, &mut core.lock(), "desk/t3", &[text.into()]);
    for (_, method, params) in changes(id, 1) {
        crate::api::dispatch(&call, method, params).await.unwrap();
    }
    note("note-one");
    // Where each file is written first: a device that is always full, or a folder in its place.
    let block = |tmp: &std::path::Path| {
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink("/dev/full", tmp).unwrap();
        #[cfg(not(target_os = "linux"))]
        std::fs::create_dir(tmp).unwrap();
    };
    let free = |tmp: &std::path::Path| {
        if tmp.is_dir() { std::fs::remove_dir(tmp) } else { std::fs::remove_file(tmp) }.unwrap()
    };
    for (file, method, params) in changes(id, 2) {
        let (path, tmp) = (state.join(file), state.join(file).with_extension("tmp"));
        let before = std::fs::read(&path).unwrap();
        block(&tmp);
        let err = crate::api::dispatch(&call, method, params.clone()).await.unwrap_err();
        assert!(err.message.contains("cannot save"), "{file}: {}", err.message);
        if cfg!(target_os = "linux") {
            assert!(err.message.contains("No space left on device"), "{file}: {}", err.message);
        }
        assert_eq!(std::fs::read(&path).unwrap(), before, "{file} changed though its save failed");
        free(&tmp);
        let healed = crate::api::dispatch(&call, method, params).await;
        assert!(healed.is_ok(), "{file}: {}", healed.unwrap_err().message);
        assert_ne!(std::fs::read(&path).unwrap(), before, "{file}");
    }
    let (path, tmp) = (state.join("peers.json"), state.join("peers.tmp"));
    let before = std::fs::read(&path).unwrap();
    block(&tmp);
    note("note-two");
    assert_eq!(std::fs::read(&path).unwrap(), before, "peers.json changed though its save failed");
    free(&tmp);
    note("note-three");
    drop(core);
    let core = start_on(&root);
    assert_saved(&core, id, 2, &["note-one", "note-two", "note-three"]);
    drop(core);
    remove_root(&root);
}

#[tokio::test]
async fn a_core_ended_in_the_middle_of_a_save_starts_with_every_file_as_it_was_before() {
    let (core, root, id) = core_with_state();
    let state = root.join("state");
    for (_, method, params) in changes(id, 1) {
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        crate::api::dispatch(&call, method, params).await.unwrap();
    }
    crate::remote::tell_peer(&core, &mut core.lock(), "desk/t3", &["note-one".into()]);
    drop(core);
    for file in ["terminals.json", "docs.json", "machines.json", "peers.json"] {
        let whole = std::fs::read(state.join(file)).unwrap();
        std::fs::write(state.join(file).with_extension("tmp"), &whole[..whole.len() / 2]).unwrap();
    }
    let core = start_on(&root);
    assert_saved(&core, id, 1, &["note-one"]);
    for (file, method, params) in changes(id, 2) {
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let saved = crate::api::dispatch(&call, method, params).await;
        assert!(saved.is_ok(), "{file}: {}", saved.unwrap_err().message);
    }
    crate::remote::tell_peer(&core, &mut core.lock(), "desk/t3", &["note-two".into()]);
    drop(core);
    let core = start_on(&root);
    assert_saved(&core, id, 2, &["note-one", "note-two"]);
    drop(core);
    remove_root(&root);
}

/// Terminal records with only what the first versions wrote.
fn first_records() -> serde_json::Value {
    let record = |address: &str, state: &str, code: Option<i32>| {
        json!({
            "address": address, "name": null, "labels": {"from": "then"}, "argv": ["sh"], "cwd": "/", "state": state,
            "pid": null, "exit_code": code, "signal": null, "reason": null, "created_ms": 1,
            "finished_ms": code.map(|_| now_ms()), "screen": "exact", "cols": 80, "rows": 24
        })
    };
    json!({
        "next_id": 4, "holder": null,
        "terminals": {"1": record("t1", "live", None), "2": record("t2", "finished", Some(3)), "3": record("t3", "live", None)}
    })
}

#[tokio::test]
async fn files_of_an_older_and_of_a_newer_version_lose_nothing_at_a_start_and_at_the_next_save() {
    for newer in [false, true] {
        let (core, root) = test_core();
        drop(core);
        let mut terminals = first_records();
        let mut docs = json!({"app": {"value": {"tabs": [1, 2]}, "version": 7}});
        let mut machines = json!([{
            "name": "box", "target": "me@box", "session": null, "id": "m1", "host": "box", "version": "0.0.1"
        }]);
        let mut peers = json!({"p1": {"name": "desk", "calls_me": "here"}});
        if newer {
            let unknown = json!({"deep": [null, 1, "x"]});
            for object in [&mut terminals, &mut docs["app"], &mut machines[0], &mut peers["p1"]] {
                object["from_a_newer_version"] = unknown.clone();
            }
            let first = &mut terminals["terminals"]["1"];
            (first["keep"], first["asleep"], first["unknown"]) = (json!(true), json!(true), unknown.clone());
            (first["reason"], first["screen"]) = (json!("hibernated"), json!("rebuilt"));
            first["agent"] =
                json!({"agent": "newcomer", "id": "n-1", "flags": [], "started_ms": 5, "unknown": unknown});
            let third = &mut terminals["terminals"]["3"];
            third["state"] = json!("paused");
            third["status"] = json!({"state": "thinking", "kind": "unheard-of", "unknown": unknown});
        }
        let files = [("terminals", terminals), ("docs", docs), ("machines", machines), ("peers", peers)];
        for (name, content) in &files {
            std::fs::write(root.join("state").join(format!("{name}.json")), content.to_string()).unwrap();
        }
        for start in ["the first start", "the start after a save"] {
            let core = start_on(&root);
            let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
            let list = crate::api::dispatch(&call, "terminal.list", json!({"all": true})).await.unwrap();
            let told = format!("newer: {newer}, {start}: {list}");
            let all = list["terminals"].as_array().unwrap();
            let addresses: Vec<&str> = all.iter().map(|t| t["address"].as_str().unwrap()).collect();
            assert_eq!(addresses, ["t1", "t2", "t3"], "{told}");
            assert!(all.iter().all(|t| t["labels"]["from"] == "then"), "{told}");
            assert_eq!((&all[1]["state"], &all[1]["exit_code"]), (&json!("finished"), &json!(3)), "{told}");
            if newer {
                assert_eq!((&all[0]["asleep"], &all[0]["state"]), (&json!(true), &json!("live")), "{told}");
                assert_eq!(
                    (&all[2]["state"], &all[2]["status"]["state"]),
                    (&json!("paused"), &json!("thinking")),
                    "{told}"
                );
            }
            let doc = crate::api::dispatch(&call, "doc.get", json!({"name": "app"})).await.unwrap();
            assert_eq!(doc, json!({"value": {"tabs": [1, 2]}, "version": 7}), "{told}");
            let machines = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
            let box_ = &machines["machines"][0];
            assert_eq!((&box_["name"], &box_["target"]), (&json!("box"), &json!("me@box")), "{told}: {machines}");
            assert!(machines.get("save_error").is_none() && machines.get("set_aside").is_none(), "{told}: {machines}");
            let kept = format!("note at {start}");
            crate::remote::tell_peer(&core, &mut core.lock(), "desk/t3", std::slice::from_ref(&kept));
            assert!(
                serde_json::to_string(&core.lock().peers["p1"].outbox).unwrap().contains("note at the first start")
            );
            let label = json!({"terminal": "t2", "labels": {"saved": start}});
            crate::api::dispatch(&call, "terminal.label", label).await.unwrap();
            drop(core);
        }
        remove_root(&root);
    }
}

#[test]
fn a_file_this_version_cannot_read_stops_the_start_by_name_and_stays_as_it_is() {
    for (file, text) in [
        ("terminals.json", r#"{"next_id": "three", "holder": null, "terminals": {}}"#),
        ("terminals.json", r#"{"next_id": 3, "holder": null, "terminals": {"1": {"address": "t1"}}}"#),
        ("terminals.json", r#"{"next_id": 3, "#),
        ("terminals.json", ""),
        ("machines.json", r#"{"version": 2, "machines": []}"#),
        ("machines.json", r#"[{"name": "box"}]"#),
        ("peers.json", r#"[{"name": "desk"}]"#),
        ("peers.json", r#"{"p1": {"name": "desk"}}"#),
    ] {
        let (core, root, id) = core_with_state();
        core.save(&core.lock());
        drop(core);
        let state = root.join("state");
        let terminals = std::fs::read(state.join("terminals.json")).unwrap();
        std::fs::write(state.join(file), text).unwrap();
        let paths = Paths {
            state: state.clone(),
            config: root.join("config.toml"),
            socket: root.join("run/core.sock"),
            holder_socket: root.join("run/core.holder.sock"),
        };
        let started = Core::start(paths, CoreInfo { id: "test".into(), name: "test".into() });
        let error = started.err().unwrap_or_else(|| panic!("{file}: started over {text:?}")).to_string();
        assert!(error.contains(file), "{error}");
        assert_eq!(std::fs::read_to_string(state.join(file)).unwrap(), text, "{file}");
        if file != "terminals.json" {
            assert_eq!(std::fs::read(state.join("terminals.json")).unwrap(), terminals, "{file}");
            std::fs::remove_file(state.join(file)).unwrap();
            assert!(start_on(&root).lock().reg.terminals.contains_key(&id), "{file}: no terminal was lost");
        }
        remove_root(&root);
    }
}
