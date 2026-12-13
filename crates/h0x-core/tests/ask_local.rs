#![cfg(unix)] // the fake core is a Unix socket; Windows' named pipes are not faked here

//! `client::ask_local` (SA-3) against a fake core on a Unix socket named by
//! `H0X_TERMINAL_SOCKET`: one call, given up on after `connect` when nobody is there and after
//! `total` for the whole call, any failure a short reason and never a hang or a panic. Also
//! `client::vouched`, which now asks through it with 1 s for each limit.

use h0x_core::client::{ask_local, vouched};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The process environment is shared by every test here: one at a time.
static ENV: Mutex<()> = Mutex::new(());

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn folder() -> PathBuf {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = PathBuf::from(format!("/var/tmp/h0x-ask-local-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A core that takes one connection and does `answer` with it.
fn core(answer: fn(UnixStream)) -> PathBuf {
    let path = folder().join("core.sock");
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            answer(stream);
        }
    });
    path
}

/// The request line the caller sent.
fn request(stream: &UnixStream) -> Value {
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn reply(mut stream: &UnixStream, result: Value) {
    let line = json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
    stream.write_all(format!("{line}\n").as_bytes()).unwrap();
}

/// `ask_local("safe.ensure", ..)` with `socket` as the terminal's socket (unset when None).
fn ask(socket: Option<&Path>, connect: Duration, total: Duration) -> (Result<Value, String>, Duration) {
    let _env = ENV.lock().unwrap_or_else(|p| p.into_inner());
    match socket {
        Some(p) => unsafe { std::env::set_var("H0X_TERMINAL_SOCKET", p) },
        None => unsafe { std::env::remove_var("H0X_TERMINAL_SOCKET") },
    }
    let started = Instant::now();
    let got = ask_local("safe.ensure", json!({"upstream": "https://api.anthropic.com"}), connect, total);
    (got, started.elapsed())
}

#[test]
fn outside_a_terminal_it_fails_at_once() {
    let (got, took) = ask(None, Duration::from_secs(2), Duration::from_secs(40));
    assert_eq!(got, Err("not in a terminal".to_string()));
    assert!(took < ms(500), "{took:?}");
}

#[test]
fn an_absent_core_socket_is_given_up_on_within_the_connect_limit() {
    let gone = folder().join("no-core.sock");
    let (got, took) = ask(Some(&gone), Duration::from_secs(2), Duration::from_secs(40));
    let error = got.unwrap_err();
    assert!(error.starts_with("cannot reach the core"), "{error}");
    assert!(took < Duration::from_secs(3), "≤ 2 s + slack, took {took:?}");
}

#[test]
fn a_core_that_takes_the_call_and_never_answers_is_timed_out_at_the_total() {
    let socket = core(|stream| {
        let _ = request(&stream);
        std::thread::sleep(Duration::from_secs(10));
    });
    let (got, took) = ask(Some(&socket), ms(500), ms(1200));
    assert_eq!(got, Err("timed out".to_string()));
    assert!(took >= ms(1100) && took < ms(3000), "{took:?}");
}

#[test]
fn a_core_that_never_accepts_is_timed_out_too() {
    // Bound and listening but never accepting: the connection lands in the backlog.
    let path = folder().join("core.sock");
    let _listener = UnixListener::bind(&path).unwrap();
    let (got, took) = ask(Some(&path), ms(500), ms(1000));
    assert!(got.is_err(), "{got:?}");
    assert!(took < ms(3000), "{took:?}");
}

#[test]
fn an_answer_just_inside_the_total_is_taken() {
    let socket = core(|stream| {
        let _ = request(&stream);
        std::thread::sleep(ms(300));
        reply(&stream, json!({"url": "http://127.0.0.1:5001"}));
    });
    let (got, _) = ask(Some(&socket), ms(500), ms(3000));
    assert_eq!(got, Ok(json!({"url": "http://127.0.0.1:5001"})));
}

#[test]
fn the_call_carries_the_method_and_params_as_given() {
    let socket = core(|stream| {
        let req = request(&stream);
        let echo = json!({"method": req["method"], "params": req["params"]});
        reply(&stream, echo);
    });
    let (got, _) = ask(Some(&socket), ms(1000), ms(3000));
    assert_eq!(got, Ok(json!({"method": "safe.ensure", "params": {"upstream": "https://api.anthropic.com"}})));
}

#[test]
fn a_core_that_closes_mid_reply_or_without_one_is_an_error_not_a_hang() {
    let cases: [fn(UnixStream); 4] = [
        |mut stream| {
            let _ = request(&stream);
            let _ = stream.write_all(br#"{"jsonrpc":"2.0","id":1,"res"#);
        },
        |stream| {
            let _ = request(&stream);
        },
        |mut stream| {
            let _ = request(&stream);
            let _ = stream.write_all(b"\xff\xfe not json\n");
        },
        |mut stream| {
            let _ = request(&stream);
            let _ = stream.write_all(b"[1,2,3\n");
        },
    ];
    for (i, case) in cases.into_iter().enumerate() {
        let socket = core(case);
        let (got, took) = ask(Some(&socket), ms(1000), Duration::from_secs(10));
        let error = got.unwrap_err();
        assert!(!error.is_empty() && error != "timed out", "case {i}: {error}");
        assert!(took < Duration::from_secs(3), "case {i}: {took:?}");
    }
}

#[test]
fn a_core_error_comes_back_as_its_message() {
    let socket = core(|mut stream| {
        let _ = request(&stream);
        let line = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "no such method"}});
        let _ = stream.write_all(format!("{line}\n").as_bytes());
    });
    let (got, _) = ask(Some(&socket), ms(1000), ms(3000));
    assert_eq!(got, Err("no such method".to_string()));
}

/// `vouched()` with this terminal's id, scope and socket set.
fn vouched_with(socket: &Path) -> (bool, Duration) {
    let _env = ENV.lock().unwrap_or_else(|p| p.into_inner());
    unsafe {
        std::env::set_var("H0X_TERMINAL_SOCKET", socket);
        std::env::set_var("H0X_TERMINAL_ID", "t1");
        std::env::set_var("H0X_SCOPE", "secret");
    }
    let started = Instant::now();
    let got = vouched();
    (got, started.elapsed())
}

#[test]
fn vouched_is_true_only_for_ok_true_and_gives_up_after_a_second() {
    let yes = core(|stream| {
        let req = request(&stream);
        let ok = req["method"] == "terminal.vouch" && req["params"] == json!({"terminal": "t1", "scope": "secret"});
        reply(&stream, json!({"ok": ok}));
    });
    assert!(vouched_with(&yes).0);
    let fakes: [fn(UnixStream); 3] = [
        |stream| {
            let _ = request(&stream);
            reply(&stream, json!({"ok": "true"}));
        },
        |stream| {
            let _ = request(&stream);
            reply(&stream, json!(null));
        },
        |stream| {
            let _ = request(&stream);
            std::thread::sleep(Duration::from_secs(10));
        },
    ];
    for (i, fake) in fakes.into_iter().enumerate() {
        let (got, took) = vouched_with(&core(fake));
        assert!(!got, "case {i}");
        assert!(took < ms(2500), "case {i}: {took:?}");
    }
    let (got, took) = vouched_with(&folder().join("none.sock"));
    assert!(!got && took < ms(2500), "{took:?}");
}
