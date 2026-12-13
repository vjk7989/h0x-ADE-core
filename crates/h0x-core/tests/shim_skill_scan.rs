#![cfg(unix)] // the fake core is a Unix socket served by this test

//! Edge cases for SK-5b: the `claude`/`codex` shim sends `skills.scan` to the terminal's core only when the core
//! vouches for the terminal and `skill_scan = true`, waits at most 200 ms for it, and never fails or delays the
//! launch. The "core" here is a fake socket that answers `terminal.vouch` and records every request; it can
//! hold `skills.scan` forever. Folders sit under a short `/tmp` path (macOS allows 103 bytes for a socket).

use h0x_core::shim::MARKER;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_h0x-core");

struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/h0xss{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["shim", "real", "cf/h0x-core", "st", "r", "h", "w o"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("shim").join(MARKER), "").unwrap();
        for name in ["claude", "codex", "gemini"] {
            std::os::unix::fs::symlink(BIN, root.join("shim").join(name)).unwrap();
            let fake = root.join("real").join(name);
            std::fs::write(&fake, "#!/bin/sh\necho ran\nexit 0\n").unwrap();
            std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        Rig { root }
    }

    fn config(&self, text: &str) {
        std::fs::write(self.root.join("cf/h0x-core/config.toml"), text).unwrap();
    }

    fn socket(&self) -> PathBuf {
        self.root.join("c.sock")
    }

    /// `program` from the shim folder, in `w o`; `terminal` adds the terminal's id, secret and socket.
    fn launch(&self, program: &str, terminal: Option<(&str, &str)>) -> (Output, Duration) {
        let path = format!(
            "{}:{}:{}",
            self.root.join("shim").display(),
            self.root.join("real").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::new(self.root.join("shim").join(program));
        cmd.env_clear()
            .env("PATH", path)
            .env("HOME", self.root.join("h"))
            .env("XDG_CONFIG_HOME", self.root.join("cf"))
            .env("XDG_STATE_HOME", self.root.join("st"))
            .env("XDG_RUNTIME_DIR", self.root.join("r"))
            .env("TMPDIR", self.root.join("r"))
            .env("H0X_CORE_SESSION", "t")
            .current_dir(self.root.join("w o"))
            .arg("x");
        if let Some((id, scope)) = terminal {
            cmd.env("H0X_TERMINAL_ID", id).env("H0X_SCOPE", scope).env("H0X_TERMINAL_SOCKET", self.socket());
        }
        let t0 = Instant::now();
        let out = cmd.output().unwrap();
        (out, t0.elapsed())
    }

    /// The fastest of three launches.
    fn fastest(&self, program: &str, terminal: Option<(&str, &str)>) -> Duration {
        (0..3)
            .map(|_| {
                let (out, took) = self.launch(program, terminal);
                assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
                took
            })
            .min()
            .unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Scan {
    Answer,
    Hold,
}

/// A fake core on `path`: `terminal.vouch` answers `{"ok": vouch}`; `skills.scan` is answered or held open
/// forever; anything else is held too. Every request is recorded.
fn fake_core(path: &Path, vouch: bool, scan: Scan) -> Arc<Mutex<Vec<Value>>> {
    let listener = UnixListener::bind(path).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { return };
            let log = log.clone();
            std::thread::spawn(move || {
                let mut line = String::new();
                if BufReader::new(&conn).read_line(&mut line).is_err() {
                    return;
                }
                let Ok(req) = serde_json::from_str::<Value>(&line) else { return };
                log.lock().unwrap().push(req.clone());
                let result = match req["method"].as_str() {
                    Some("terminal.vouch") => json!({"ok": vouch}),
                    Some("skills.scan") if scan == Scan::Answer => json!({"started": true}),
                    _ => {
                        std::thread::sleep(Duration::from_secs(60));
                        return;
                    }
                };
                let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                let _ = (&conn).write_all(format!("{reply}\n").as_bytes());
            });
        }
    });
    seen
}

fn methods(seen: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    seen.lock().unwrap().iter().map(|r| r["method"].as_str().unwrap_or_default().to_string()).collect()
}

fn scans(seen: &Arc<Mutex<Vec<Value>>>) -> Vec<Value> {
    seen.lock().unwrap().iter().filter(|r| r["method"] == "skills.scan").cloned().collect()
}

/// The recorded `skills.scan` requests once `want` of them arrived, or after 1 s.
fn wait_scans(seen: &Arc<Mutex<Vec<Value>>>, want: usize) -> Vec<Value> {
    let end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < end && scans(seen).len() < want {
        std::thread::sleep(Duration::from_millis(20));
    }
    scans(seen)
}

fn slow_runner() -> bool {
    std::env::var_os("H0X_CORE_TEST_SLOW_RUNNER").is_some()
}

#[test]
fn a_vouched_claude_and_codex_send_one_scan_request_with_the_terminal_secret_and_cwd() {
    let rig = Rig::new();
    rig.config("skill_scan = true\n");
    let seen = fake_core(&rig.socket(), true, Scan::Answer);
    let cwd = std::fs::canonicalize(rig.root.join("w o")).unwrap();
    for (n, program) in ["claude", "codex"].into_iter().enumerate() {
        let (out, _) = rig.launch(program, Some(("t7", "s3cret")));
        assert!(out.status.success(), "{program}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ran", "{program} ran");
        let got = wait_scans(&seen, n + 1);
        assert_eq!(got.len(), n + 1, "{program}: one request per start: {:?}", methods(&seen));
        let p = &got[n]["params"];
        assert_eq!(p["terminal"], "t7", "{program}: {p}");
        assert_eq!(p["scope"], "s3cret", "{program}: {p}");
        assert_eq!(Path::new(p["cwd"].as_str().unwrap()), cwd, "{program}: {p}");
    }
}

#[test]
fn nothing_is_sent_when_the_setting_is_not_a_real_true_or_the_terminal_is_not_vouched() {
    for (config, vouch) in [
        ("skill_scan = false\n", true),
        ("skill_scan = \"true\"\n", true),
        ("[bridge]\nskill_scan = true\n", true),
        ("skill_scan = true\nskill_scan = true\n", true),
        ("", true),
        ("skill_scan = true\n", false),
    ] {
        let rig = Rig::new();
        rig.config(config);
        let seen = fake_core(&rig.socket(), vouch, Scan::Answer);
        let (out, _) = rig.launch("codex", Some(("t1", "k")));
        assert!(out.status.success(), "{config:?}: {}", String::from_utf8_lossy(&out.stderr));
        std::thread::sleep(Duration::from_millis(300));
        assert!(scans(&seen).is_empty(), "{config:?} vouch={vouch}: {:?}", methods(&seen));
    }
}

#[test]
fn a_plain_terminal_an_empty_secret_and_gemini_send_nothing() {
    let rig = Rig::new();
    rig.config("skill_scan = true\n");
    let seen = fake_core(&rig.socket(), true, Scan::Answer);
    // No terminal at all.
    let (out, _) = rig.launch("codex", None);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // A terminal id with an empty secret.
    let (out, _) = rig.launch("claude", Some(("t1", "")));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // gemini has no shim: the program under that name is plain h0x-core, which never asks for a scan.
    let _ = rig.launch("gemini", Some(("t1", "k")));
    std::thread::sleep(Duration::from_millis(300));
    assert!(scans(&seen).is_empty(), "{:?}", methods(&seen));
}

#[test]
fn a_core_that_takes_the_scan_and_never_answers_delays_the_launch_by_at_most_about_200_ms() {
    let rig = Rig::new();
    let seen = fake_core(&rig.socket(), true, Scan::Hold);
    rig.config("skill_scan = false\n");
    let without = rig.fastest("codex", Some(("t1", "k")));
    rig.config("skill_scan = true\n");
    let with = rig.fastest("codex", Some(("t1", "k")));
    assert_eq!(wait_scans(&seen, 3).len(), 3, "each start sent the request: {:?}", methods(&seen));
    if slow_runner() {
        eprintln!("timing skipped on a slow runner: {without:?} vs {with:?}");
        return;
    }
    assert!(
        with.saturating_sub(without) <= Duration::from_millis(300),
        "the held scan request delayed the launch by {:?} (without {without:?}, with {with:?})",
        with.saturating_sub(without)
    );
}

#[test]
fn an_absent_core_never_fails_or_delays_the_launch() {
    let rig = Rig::new();
    rig.config("skill_scan = true\n");
    // No socket at all.
    let plain = rig.fastest("codex", None);
    let absent = rig.fastest("codex", Some(("t1", "k")));
    if slow_runner() {
        eprintln!("timing skipped on a slow runner: {plain:?} vs {absent:?}");
        return;
    }
    assert!(
        absent.saturating_sub(plain) <= Duration::from_millis(200),
        "an absent core delayed the launch by {:?}",
        absent.saturating_sub(plain)
    );
}
