//! `bridge pair --link` (web and Telegram), the running panel's record and the Telegram
//! token's check, through the CLI.
//! Every run has its own H0X_CORE_SESSION, HOME and XDG dirs; the panel's notice feed
//! starts a core in that session, stopped again on drop.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_h0x-core");
const NO_PANEL: &str = "No phone panel is running. Start it with: h0x-core bridge web --lan | --tailscale | --tunnel";

struct Home {
    name: String,
    root: PathBuf,
    path_prefix: Option<PathBuf>,
    /// Where the Bot API is: nothing listens until a test sets it, and never the real one.
    telegram: String,
    /// A panel ran: its notice feed starts this session's core.
    served: std::cell::Cell<bool>,
}

impl Home {
    fn new() -> Home {
        static N: AtomicU32 = AtomicU32::new(0);
        let unique = format!("link-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        // Unix: a short root (macOS' temp dir is too long for a socket path) and a fixed
        // session name, like tests/common; the socket sits in this root's own run dir.
        // Windows: pipe names are machine-wide, so the session name is the unique part.
        #[cfg(unix)]
        let (name, root) = ("test".to_string(), PathBuf::from(format!("/var/tmp/h0x-core-{unique}")));
        #[cfg(not(unix))]
        let (name, root) = (unique.clone(), std::env::temp_dir().join(format!("h0x-core-{unique}")));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["run", "state", "config", "home"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Home { name, root, path_prefix: None, telegram: nobody(), served: Default::default() }
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.current_dir(&self.root)
            .env("H0X_CORE_SESSION", &self.name)
            .env("HOME", self.root.join("home"))
            .env("H0X_ADE_HOME", self.root.join("home"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("H0X_CORE_SETTLE_MS", "0")
            .env("H0X_CORE_TELEGRAM_URL", &self.telegram)
            .env_remove("H0X_TERMINAL_ID")
            .env_remove("H0X_CORE_SOCKET")
            .env_remove("SSH_CONNECTION")
            .env_remove("SSH_CLIENT")
            .env_remove("SSH_TTY")
            .stdin(Stdio::null());
        if let Some(prefix) = &self.path_prefix {
            let mut dirs = vec![prefix.clone()];
            dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
            cmd.env("PATH", std::env::join_paths(dirs).unwrap());
        }
        cmd
    }

    fn bridge_dir(&self) -> PathBuf {
        self.root.join("config/h0x-core/bridge")
    }

    fn record(&self) -> Option<Value> {
        let bytes = std::fs::read(self.bridge_dir().join("bridge-web.json")).ok()?;
        Some(serde_json::from_slice(&bytes).unwrap())
    }

    /// A command that must succeed: its JSON stdout.
    fn json(&self, args: &[&str]) -> Value {
        let out = self.cmd().arg("--json").args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}"))
    }

    /// A command that must fail: its exit code and JSON error.
    fn err(&self, args: &[&str]) -> (i32, Value) {
        let out = self.cmd().arg("--json").args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
        let err = serde_json::from_str(last).unwrap_or_else(|e| panic!("{args:?}: bad json error ({e}): {stderr}"));
        (out.status.code().unwrap_or(-1), err)
    }

    /// `bridge telegram token <args>` with `input` on stdin: whether it worked, and all it said.
    fn token(&self, args: &[&str], input: &str) -> (bool, String) {
        let mut cmd = self.cmd();
        cmd.args(["--json", "bridge", "telegram", "token"]).args(args).stdin(Stdio::piped());
        let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        // With --file it may be gone before it is fed.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let out = child.wait_with_output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.success(), said)
    }

    /// `bridge web --json <args>` in the background, and its first stdout line (None when
    /// it exited first, with its stderr).
    fn panel(&self, args: &[&str]) -> (Panel, Result<Value, String>) {
        self.served.set(true);
        let mut child = self
            .cmd()
            .args(["--json", "bridge", "web", "--port", "0"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let errors = std::thread::spawn(move || {
            let mut text = String::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                text.push_str(&line);
                text.push('\n');
            }
            text
        });
        let ready = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(line) => Ok(serde_json::from_str(&line).unwrap_or_else(|e| panic!("ready line ({e}): {line}"))),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(errors.join().unwrap_or_default())
            }
        };
        (Panel { child }, ready)
    }
}

impl Home {
    /// Stops the core a panel started, waiting out one still starting.
    fn stop_core(&self) {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let out = self.cmd().args(["--json", "server", "stop"]).output();
            let stopped = out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("\"stopped\":true"));
            if stopped || Instant::now() > until {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if self.served.get() {
            self.stop_core();
        } else {
            let _ = self.cmd().args(["server", "stop"]).output();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Panel {
    child: Child,
}

impl Panel {
    /// Ends the panel the way a user does: SIGTERM on unix; on Windows only a kill is
    /// possible from here, which skips every Drop.
    fn stop(&mut self) {
        #[cfg(unix)]
        {
            let pid = self.child.id().to_string();
            Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    while !ok() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn fp_of(link: &str) -> &str {
    link.rsplit_once("&fp=").unwrap().1
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap(), 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// A `cloudflared` first on PATH that exits at once without a URL: the tunnel never opens.
fn dead_cloudflared(home: &mut Home) {
    let dir = home.root.join("fakebin");
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("cloudflared");
        std::fs::write(&path, "#!/bin/sh\necho 'failed to reach Cloudflare' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(windows)]
    // This very binary: `cloudflared tunnel --url ...` is a usage error for it, so it exits at once.
    std::fs::copy(BIN, dir.join("cloudflared.exe")).unwrap();
    home.path_prefix = Some(dir);
}

fn assert_link_works(home: &Home, base: &str) -> Value {
    let out = home.json(&["bridge", "pair", "--transport", "web", "--link"]);
    let link = out["link"].as_str().unwrap();
    let code = out["code"].as_str().unwrap();
    assert!(link.starts_with(&format!("{}/#pair={code}&v=2&fp=", base.trim_end_matches('/'))), "{link} for {base}");
    assert!(!link.contains("//#"), "{link}");
    let app = out["app_link"].as_str().unwrap();
    assert_eq!(percent_decode(app.strip_prefix("hyperox://pair?link=").unwrap()), link);
    out
}

#[test]
fn a_telegram_link_needs_a_bot_token_and_plain_pair_is_unchanged() {
    let home = Home::new();
    for args in [&["bridge", "pair", "--link"][..], &["bridge", "pair", "--transport", "telegram", "--link"]] {
        let (code, err) = home.err(args);
        assert_eq!(code, 1, "{args:?}: {err}");
        assert_eq!(
            (&err["error"]["kind"], &err["error"]["message"]),
            (&json!("bridge"), &json!("no bot token")),
            "{args:?}"
        );
    }
    assert!(!home.bridge_dir().join("state.json").exists(), "a refused --link makes no code");
    for transport in ["telegram", "web"] {
        let out = home.json(&["bridge", "pair", "--transport", transport]);
        let mut keys: Vec<&str> = out.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["code", "expires_ms", "transport"], "{out}");
        assert_eq!(out["transport"], transport);
    }
}

#[test]
fn link_without_a_panel_is_a_bridge_error_naming_how_to_start_one() {
    let home = Home::new();
    let (code, err) = home.err(&["bridge", "pair", "--transport", "web", "--link"]);
    assert_eq!(code, 1, "{err}");
    assert_eq!((&err["error"]["kind"], &err["error"]["message"]), (&json!("bridge"), &json!(NO_PANEL)));
    // A record left behind by a panel that is gone: the same answer.
    std::fs::create_dir_all(home.bridge_dir()).unwrap();
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let stale =
        json!({"base": format!("http://{dead}"), "origin": dead.to_string(), "mode": "lan", "pid": 1, "started_ms": 1});
    std::fs::write(home.bridge_dir().join("bridge-web.json"), stale.to_string()).unwrap();
    let (_, err) = home.err(&["bridge", "pair", "--transport", "web", "--link"]);
    assert_eq!(err["error"]["message"], NO_PANEL);
    std::fs::write(home.bridge_dir().join("bridge-web.json"), "{not json").unwrap();
    let (_, err) = home.err(&["bridge", "pair", "--transport", "web", "--link"]);
    assert_eq!(err["error"]["message"], NO_PANEL);
}

#[test]
fn a_local_panel_records_itself_links_with_its_own_key_and_goes_away() {
    let home = Home::new();
    let (mut panel, ready) = home.panel(&[]);
    let ready = ready.unwrap_or_else(|stderr| panic!("the panel did not start: {stderr}"));
    for key in ["url", "pair", "tunnel", "via", "warning", "mode"] {
        assert!(ready.as_object().unwrap().contains_key(key), "{key}: {ready}");
    }
    assert_eq!(ready["mode"], "local", "{ready}");
    let url = ready["url"].as_str().unwrap();
    let record = home.record().expect("the serving panel wrote bridge-web.json");
    assert_eq!((&record["mode"], &record["pid"]), (&json!("local"), &json!(panel.child.id())), "{record}");
    assert_eq!(record["base"].as_str().unwrap(), url.trim_end_matches('/'));
    assert!(record["started_ms"].as_u64().is_some(), "{record}");

    let before = h0x_core::runtime::now_ms();
    let out = assert_link_works(&home, url);
    let after = h0x_core::runtime::now_ms();
    let expires = out["expires_ms"].as_u64().unwrap();
    assert!((before + 300_000..=after + 300_000).contains(&expires), "{expires}");
    assert_eq!(fp_of(out["link"].as_str().unwrap()), fp_of(ready["pair"].as_str().unwrap()), "the panel's own key");
    // Piped stdout is JSON; the human text and its QR are checked in src/bridge/web/tests.rs.

    panel.stop();
    #[cfg(unix)]
    wait_for("the record to go on exit", || home.record().is_none());
    let (_, err) = home.err(&["bridge", "pair", "--transport", "web", "--link"]);
    assert_eq!(err["error"]["message"], NO_PANEL, "a stopped panel is no panel, record or not");
}

/// Gap check: `--lan --tunnel` where the tunnel never opens. The LAN panel still serves,
/// so the record must say so (mode lan, its LAN base) and `--link` must work.
#[test]
fn a_lan_panel_whose_tunnel_never_opens_still_links() {
    let mut home = Home::new();
    dead_cloudflared(&mut home);
    let (_panel, ready) = home.panel(&["--lan", "--tunnel"]);
    let ready = match ready {
        Ok(ready) => ready,
        Err(stderr) if stderr.contains("private LAN address") || stderr.contains("no network found") => {
            eprintln!("skipped: no private LAN address here: {stderr}");
            return;
        }
        Err(stderr) => panic!("the panel did not start: {stderr}"),
    };
    assert_eq!((&ready["tunnel"], &ready["mode"]), (&Value::Null, &json!("lan")), "{ready}");
    let url = ready["url"].as_str().unwrap();
    wait_for("the panel to answer", || {
        std::net::TcpStream::connect(url.trim_start_matches("http://").trim_end_matches('/')).is_ok()
    });
    let record = home.record().expect("the LAN panel serves, so bridge-web.json must describe it");
    assert_eq!(record["mode"], "lan", "{record}");
    assert_eq!(record["base"].as_str().unwrap(), url.trim_end_matches('/'), "{record}");
    assert_link_works(&home, url);
}

#[test]
fn the_record_lives_under_a_config_home_with_spaces() {
    let mut home = Home::new();
    let spaced = home.root.join("My Config Dir");
    std::fs::create_dir_all(&spaced).unwrap();
    let old = std::mem::replace(&mut home.root, spaced.clone());
    for dir in ["run", "state", "config", "home"] {
        std::fs::create_dir_all(spaced.join(dir)).unwrap();
    }
    let (mut panel, ready) = home.panel(&[]);
    let ready = ready.unwrap_or_else(|stderr| panic!("the panel did not start: {stderr}"));
    assert!(Path::new(&home.bridge_dir()).join("bridge-web.json").is_file());
    assert_link_works(&home, ready["url"].as_str().unwrap());
    panel.stop();
    home.stop_core();
    home.served.set(false);
    home.root = old;
}

/// Stored without a check; Telegram accepts it.
const OLD: &str = "1001:SECRET-old-ABCDEFGHIJKL";
/// Telegram accepts this one too.
const NEW: &str = "1002:SECRET-new-ABCDEFGHIJKL";
const UNAUTHORIZED: &str = "2001:SECRET-revoked-ABCDEFGH";
const NOT_FOUND: &str = "2002:SECRET-unknown-ABCDEFGH";

/// An address of this machine where nothing listens.
fn nobody() -> String {
    format!("http://{}", std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap())
}

/// A loopback Bot API: `answer(path, n)` is the status and body of the n-th request (from 1)
/// for that path. Its URL, and the paths asked for.
fn bot_api(answer: impl Fn(&str, usize) -> (u16, String) + Send + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let path = first.split_whitespace().nth(1).unwrap_or_default().to_string();
            let mut length = 0;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let nth = {
                let mut log = log.lock().unwrap();
                log.push(path.clone());
                log.iter().filter(|p| **p == path).count()
            };
            let (status, body) = answer(&path, nth);
            let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(format!("{head}{body}").as_bytes());
        }
    });
    (url, seen)
}

/// Telegram's way to say no.
fn refusal(status: u16, description: &str) -> (u16, String) {
    (status, json!({"ok": false, "error_code": status, "description": description}).to_string())
}

fn accepted(result: Value) -> (u16, String) {
    (200, json!({"ok": true, "result": result}).to_string())
}

/// getMe for each token of these tests, by its bot id.
fn get_me(path: &str) -> (u16, String) {
    match path.strip_prefix("/bot").and_then(|p| p.split(':').next()) {
        Some("1001" | "1002") => accepted(json!({"is_bot": true, "username": "h0x_bot"})),
        Some("2001") => refusal(401, "Unauthorized"),
        Some("2002") => refusal(404, "Not Found"),
        Some("2003") => refusal(502, "Bad Gateway"),
        Some("2004") => refusal(429, "Too Many Requests: retry after 5"),
        _ => (502, "<html>502 Bad Gateway</html>".into()),
    }
}

#[test]
fn a_checked_token_replaces_the_stored_one_only_when_telegram_accepts_it() {
    let mut home = Home::new();
    let (url, seen) = bot_api(|path, _| get_me(path));
    home.telegram = url.clone();
    let (ok, said) = home.token(&[], OLD);
    assert!(ok, "{said}");
    assert_eq!(serde_json::from_str::<Value>(&said).unwrap(), json!({"telegram_token": "set"}));
    assert!(seen.lock().unwrap().is_empty(), "without --check nobody is asked");
    let ls = home.json(&["bridge", "ls"]);
    let in_file = home.bridge_dir().join("telegram.token").exists();
    assert_eq!((&ls["telegram_token"], &ls["telegram_token_in_file"]), (&json!("set"), &json!(in_file)));
    assert!(!(cfg!(windows) && in_file), "Windows always has its store");

    let refused = [
        (UNAUTHORIZED, "bad_token", true),
        (NOT_FOUND, "bad_token", true),
        ("2003:SECRET-gateway-ABCDEFGH", "unavailable", true),
        ("2004:SECRET-flooded-ABCDEFGH", "unavailable", true),
        ("2005:SECRET-not-json-ABCDEFGH", "unavailable", true),
        (NEW, "unavailable", false),
        ("2006:SECRET", "invalid_params", true),
        ("", "invalid_params", true),
    ];
    for (token, kind, reachable) in refused {
        home.telegram = if reachable { url.clone() } else { nobody() };
        seen.lock().unwrap().clear();
        let (ok, said) = home.token(&["--check"], token);
        assert!(!ok && said.contains(&format!(r#""kind":"{kind}""#)), "{token:?}: {said}");
        assert!(!said.contains("SECRET"), "{token:?}: {said}");
        let asked = usize::from(reachable && kind != "invalid_params");
        assert_eq!(seen.lock().unwrap().len(), asked, "{token:?}: asked once, and never about a wrong shape");
        // Whose link it is shows which token is stored.
        home.telegram = url.clone();
        home.json(&["bridge", "pair", "--link"]);
        assert_eq!(seen.lock().unwrap().last().unwrap(), &format!("/bot{OLD}/getMe"), "{token:?}: the old one stays");
    }

    let file = home.root.join("my tokens").join("bot token.txt");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, format!("{NEW}\r\n")).unwrap();
    let (ok, said) = home.token(&["--check", "--file", file.to_str().unwrap()], "");
    assert!(ok, "{said}");
    assert_eq!(serde_json::from_str::<Value>(&said).unwrap(), json!({"telegram_token": "set", "bot": "h0x_bot"}));
    home.json(&["bridge", "pair", "--link"]);
    assert_eq!(seen.lock().unwrap().last().unwrap(), &format!("/bot{NEW}/getMe"), "stored");
    assert!(home.token(&["--clear"], "").0);
    let ls = home.json(&["bridge", "ls"]);
    assert_eq!((&ls["telegram_token"], &ls["telegram_token_in_file"]), (&json!("unset"), &json!(false)));
}

#[test]
fn a_telegram_link_is_made_only_for_a_bot_that_answers_and_its_code_pairs_once() {
    use h0x_core::{bridge::Bridge, runtime::now_ms};
    let mut home = Home::new();
    let (url, _) = bot_api(|path, _| get_me(path));
    let bridge = Bridge::at(home.bridge_dir(), Default::default());
    let pairs = |user: &str, code: &str| bridge.pair_verify("telegram", user, "", code, now_ms()).is_ok();
    let earlier = home.json(&["bridge", "pair"]);
    for (token, at, exit, kind) in [
        (UNAUTHORIZED, url.clone(), 1, "bad_token"),
        (NOT_FOUND, url.clone(), 1, "bad_token"),
        (OLD, nobody(), 5, "unavailable"),
    ] {
        assert!(home.token(&[], token).0);
        home.telegram = at;
        let (code, err) = home.err(&["bridge", "pair", "--link"]);
        assert_eq!((code, &err["error"]["kind"]), (exit, &json!(kind)), "{token}: {err}");
        assert!(!err.to_string().contains("SECRET"), "{err}");
    }
    assert!(pairs("41", earlier["code"].as_str().unwrap()), "the earlier code was not replaced");

    home.telegram = url;
    let out = home.json(&["bridge", "pair", "--transport", "telegram", "--link"]);
    let mut keys: Vec<&str> = out.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["bot", "code", "expires_ms", "link", "qr", "transport"], "{out}");
    let link = out["link"].as_str().unwrap();
    let code = link.strip_prefix("https://t.me/h0x_bot?start=").unwrap();
    assert_eq!((&out["code"], &out["bot"], &out["transport"]), (&json!(code), &json!("h0x_bot"), &json!("telegram")));
    assert!(out["expires_ms"].as_u64().unwrap() > now_ms());
    assert_eq!(out["qr"], home.json(&["bridge", "qr", link]), "the QR code is of the link");
    assert!(pairs("42", code) && !pairs("43", code), "it pairs, once");
    assert!(home.token(&["--clear"], "").0);
}

#[test]
fn bridge_run_ends_on_a_refused_token_and_outlives_other_failures() {
    let mut home = Home::new();
    let log = home.root.join("run.log");
    // Its exit and what it said; into a file, so a core it started can't hold a pipe open.
    let run = |home: &Home| {
        let mut cmd = home.cmd();
        cmd.args(["--json", "bridge", "run"]).stdout(Stdio::null()).stderr(std::fs::File::create(&log).unwrap());
        let mut bot = Panel { child: cmd.spawn().unwrap() };
        let mut ended = None;
        wait_for("bridge run to end", || {
            ended = bot.child.try_wait().unwrap();
            ended.is_some()
        });
        let said = std::fs::read_to_string(&log).unwrap();
        assert!(!ended.unwrap().success() && said.contains(r#""kind":"bad_token""#), "{said}");
        assert!(!said.contains("SECRET"), "{said}");
        said
    };
    assert!(home.token(&[], NOT_FOUND).0);
    home.telegram = bot_api(|path, _| get_me(path)).0;
    let said = run(&home);
    assert!(!said.contains("trying again") && !said.contains("bridge: running"), "refused at the start: {said}");

    assert!(home.token(&[], OLD).0);
    home.served.set(true);
    let (url, seen) = bot_api(|path, nth| match (path.rsplit('/').next().unwrap_or_default(), nth) {
        ("getMe", 1) => (502, "<html>502 Bad Gateway</html>".into()),
        ("getMe", _) => get_me(path),
        ("getUpdates", 1) => refusal(502, "Bad Gateway"),
        ("getUpdates", 2) => refusal(429, "Too Many Requests: retry after 5"),
        ("getUpdates", 5) => refusal(409, "Conflict: terminated by other getUpdates request"),
        ("getUpdates", 7..) => refusal(401, "Unauthorized"),
        ("getUpdates", _) => accepted(json!([])),
        _ => accepted(json!(true)),
    });
    home.telegram = url;
    let said = run(&home);
    let polls = seen.lock().unwrap().iter().filter(|p| p.ends_with("/getUpdates")).count();
    assert_eq!(polls, 7, "{said}");
    assert_eq!(said.matches("trying again in").count(), 4, "{said}");
    assert_eq!(said.matches("bridge: connected again").count(), 2, "once after each run of failures: {said}");
    assert!(home.token(&["--clear"], "").0);
}

/// A stand-in cloudflared that follows the file `mode` beside it: `up` prints an address (another
/// one each run), `end` exits, else it is silent. It notes each start, and that it is alive.
const CLOUDFLARED: &str = r#"
use std::{fs, io::Write, time::Duration};
fn main() {
    let dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    let note = |name: &str| {
        let mut file = fs::OpenOptions::new().create(true).append(true).open(dir.join(name)).unwrap();
        file.write_all(b".").unwrap();
    };
    note("starts");
    let run = fs::read(dir.join("starts")).unwrap().len();
    let mut said = false;
    for _ in 0..1200 {
        note("alive");
        match fs::read_to_string(dir.join("mode")).unwrap_or_default().as_str() {
            "up" if !said => {
                eprintln!("INF |  https://fake-words-{run}.trycloudflare.com  |");
                said = true;
            }
            "end" => std::process::exit(1),
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
"#;

struct Cloudflared(PathBuf);

impl Cloudflared {
    /// First on PATH for everything `home` runs.
    fn new(home: &mut Home) -> Cloudflared {
        let dir = home.root.join("fakebin");
        std::fs::create_dir_all(&dir).unwrap();
        let source = home.root.join("cloudflared.rs");
        std::fs::write(&source, CLOUDFLARED).unwrap();
        let exe = dir.join(format!("cloudflared{}", std::env::consts::EXE_SUFFIX));
        let built = Command::new("rustc").args(["--edition", "2021", "-o"]).arg(&exe).arg(&source).output().unwrap();
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
        home.path_prefix = Some(dir.clone());
        Cloudflared(dir)
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.0.join("mode"), mode).unwrap();
    }

    fn count(&self, name: &str) -> usize {
        std::fs::read(self.0.join(name)).map_or(0, |b| b.len())
    }

    fn wait_gone(&self) {
        wait_for("cloudflared to be gone", || {
            let seen = self.count("alive");
            std::thread::sleep(Duration::from_millis(400));
            self.count("alive") == seen
        });
    }
}

/// `bridge web --json <args>` in the background, and its stdout lines as they come.
fn serve(home: &Home, args: &[&str]) -> (Panel, mpsc::Receiver<Value>) {
    home.served.set(true);
    let mut cmd = home.cmd();
    cmd.args(["--json", "bridge", "web", "--port", "0"]).args(args);
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            let _ = tx.send(serde_json::from_str(&line).unwrap_or(Value::String(line)));
        }
    });
    (Panel { child }, lines)
}

/// What `bridge pair --transport web --link` gives now: the address in its link, else kind and message.
fn link(home: &Home) -> Result<String, (String, String)> {
    let out = home.cmd().args(["--json", "bridge", "pair", "--transport", "web", "--link"]).output().unwrap();
    if out.status.success() {
        let out: Value = serde_json::from_slice(&out.stdout).unwrap();
        return Ok(out["link"].as_str().unwrap().split_once("/#pair=").unwrap().0.into());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let err: Value = serde_json::from_str(said.lines().last().unwrap()).unwrap();
    let text = |key: &str| err["error"][key].as_str().unwrap().to_string();
    Err((text("kind"), text("message")))
}

fn no_link(kind: &str, message: &str) -> Result<String, (String, String)> {
    Err((kind.into(), message.into()))
}

/// The tunnel failed, and why; it is tried again.
fn failing(link: &Result<String, (String, String)>) -> bool {
    let why = |m: &str| m.strip_prefix("The tunnel is not running: ")?.strip_suffix(". Trying again.").map(str::len);
    matches!(link, Err((kind, message)) if kind == "tunnel" && why(message).is_some_and(|len| len > 0))
}

/// After the unlock: a lock ended the tunnel or kept it from starting, and only a new start brings it back.
fn ended_by_a_lock(link: &Result<String, (String, String)>) -> bool {
    matches!(link, Err((kind, message)) if kind == "tunnel"
        && message.starts_with("The tunnel is not running: ")
        && message.contains("lock")
        && !message.contains("is locked")
        && !message.contains("rying")
        && message.to_lowercase().contains("start it"))
}

const READY: Duration = Duration::from_secs(30);

#[test]
fn a_panel_started_for_its_tunnel_links_locally_only_after_tunnel_off() {
    let mut home = Home::new();
    let cloud = Cloudflared::new(&mut home);
    let starting = no_link("starting", "The tunnel is still starting.");
    let (_panel, lines) = serve(&home, &["--tunnel"]);
    wait_for("cloudflared to start", || cloud.count("starts") == 1);
    assert_eq!(link(&home), starting, "the first start");
    assert!(lines.try_recv().is_err(), "nothing said before the tunnel has an answer");

    cloud.mode("up");
    let ready = lines.recv_timeout(READY).unwrap();
    let local = ready["url"].as_str().unwrap().trim_end_matches('/').to_string();
    let first = "https://fake-words-1.trycloudflare.com".to_string();
    assert_eq!((&ready["tunnel"], &ready["mode"]), (&json!(format!("{first}/")), &json!("tunnel")), "{ready}");
    assert!(ready["pair"].as_str().unwrap().starts_with(&format!("{first}/#pair=")), "{ready}");
    assert!(ready.get("tunnel_error").is_none(), "{ready}");
    assert_eq!(link(&home), Ok(first.clone()));

    // The core goes and comes back: not the tunnel's business.
    home.stop_core();
    assert_eq!((link(&home), cloud.count("starts")), (Ok(first), 1), "after a core restart");

    // cloudflared ends by itself, and so do the next two.
    cloud.mode("end");
    wait_for("the end to be noticed", || {
        let now = link(&home);
        now == starting || failing(&now)
    });
    wait_for("two more starts", || cloud.count("starts") >= 3);
    let mut last = starting;
    let told = within(5, || {
        last = link(&home);
        failing(&last)
    });
    assert!(told, "a failed restart of a tunnel that was up: {last:?}");
    cloud.mode("up");
    wait_for("another address", || link(&home).is_ok());
    let starts = cloud.count("starts");
    assert_eq!(link(&home), Ok(format!("https://fake-words-{starts}.trycloudflare.com")));

    home.json(&["bridge", "lock"]);
    cloud.wait_gone();
    let locked = link(&home).unwrap_err();
    assert!(locked.1.contains("locked"), "{locked:?}");
    home.json(&["bridge", "unlock"]);
    let mut stopped = link(&home);
    within(5, || {
        stopped = link(&home);
        ended_by_a_lock(&stopped)
    });
    assert!(ended_by_a_lock(&stopped), "{stopped:?}");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!((link(&home), cloud.count("starts")), (stopped, starts), "unlocking restarts nothing");

    let on = home.json(&["bridge", "tunnel", "on"]);
    let again = format!("https://fake-words-{}.trycloudflare.com", starts + 1);
    assert_eq!(on["url"], format!("{again}/"), "{on}");
    wait_for("the link through it", || link(&home) == Ok(again.clone()));
    home.json(&["bridge", "tunnel", "off"]);
    cloud.wait_gone();
    wait_for("the local link", || link(&home) == Ok(local.clone()));
    assert_eq!(cloud.count("starts"), starts + 1, "off is off");
    assert!(lines.try_recv().is_err(), "one ready line, whatever came after");
}

#[test]
fn a_plain_panel_links_locally_again_as_soon_as_its_tunnel_is_over() {
    let mut home = Home::new();
    let cloud = Cloudflared::new(&mut home);
    let (_panel, lines) = serve(&home, &[]);
    let ready = lines.recv_timeout(READY).unwrap();
    assert!(ready.get("tunnel_error").is_none() && ready["tunnel"].is_null(), "{ready}");
    let local = ready["url"].as_str().unwrap().trim_end_matches('/').to_string();
    assert_eq!(link(&home), Ok(local.clone()));
    // `bridge tunnel on` without its wait for the answer; the panel may still be dropping old requests.
    let request = home.bridge_dir().join("tunnel.request");
    wait_for("a start", || {
        if !request.exists() {
            let asked = json!({"minutes": 60, "at_ms": h0x_core::runtime::now_ms()});
            let whole = home.root.join("request");
            std::fs::write(&whole, asked.to_string()).unwrap();
            std::fs::rename(&whole, &request).unwrap();
        }
        cloud.count("starts") > 0
    });
    assert_eq!(link(&home), no_link("starting", "The tunnel is still starting."));

    cloud.mode("end");
    wait_for("the failure", || link(&home).is_err_and(|e| e.0 == "tunnel"));
    let (_, why) = link(&home).unwrap_err();
    assert!(why.starts_with("The tunnel is not running: ") && why.ends_with(". Trying again."), "{why}");
    cloud.mode("up");
    wait_for("the tunnel", || link(&home).is_ok_and(|base| base.starts_with("https://fake-words-")));

    home.json(&["bridge", "lock"]);
    cloud.wait_gone();
    home.json(&["bridge", "unlock"]);
    wait_for("the local link", || link(&home) == Ok(local.clone()));
    assert!(lines.try_recv().is_err(), "its one line was the first");
}

#[test]
fn a_lock_while_cloudflared_starts_ends_it_even_when_unlocked_right_after() {
    let mut home = Home::new();
    let cloud = Cloudflared::new(&mut home);
    let (_panel, lines) = serve(&home, &["--tunnel"]);
    wait_for("cloudflared to start", || cloud.count("starts") == 1);
    home.json(&["bridge", "lock"]);
    let ready = lines.recv_timeout(READY).unwrap();
    home.json(&["bridge", "unlock"]);
    let why = ready["tunnel_error"].as_str().unwrap();
    assert!(why.contains("locked") && !why.contains("trying"), "{ready}");
    cloud.wait_gone();
    std::thread::sleep(Duration::from_millis(1500));
    let stopped = link(&home);
    assert!(ended_by_a_lock(&stopped), "{stopped:?}");
    assert_eq!(cloud.count("starts"), 1, "unlocking restarts nothing");
    assert!(lines.try_recv().is_err(), "one ready line");
}

#[test]
fn a_tunnel_asked_for_while_locked_says_so_once_and_starts_only_when_asked_again() {
    let mut home = Home::new();
    let cloud = Cloudflared::new(&mut home);
    cloud.mode("up");
    home.json(&["bridge", "lock"]);
    let (_panel, lines) = serve(&home, &["--tunnel"]);
    let ready = lines.recv_timeout(READY).unwrap();
    let why = ready["tunnel_error"].as_str().unwrap();
    assert!(why.contains("locked") && !why.contains("trying"), "{ready}");
    assert_eq!((&ready["tunnel"], &ready["pair"], &ready["mode"]), (&Value::Null, &Value::Null, &json!("local")));
    home.json(&["bridge", "unlock"]);
    let refused = link(&home);
    assert!(ended_by_a_lock(&refused), "{refused:?}");
    assert_eq!(cloud.count("starts"), 0, "never started");
    home.json(&["bridge", "tunnel", "on"]);
    wait_for("the link through it", || link(&home) == Ok("https://fake-words-1.trycloudflare.com".into()));
    assert!(lines.try_recv().is_err(), "one ready line");
}

/// Waits at most `secs` seconds for `ok`; whether it came true.
fn within(secs: u64, mut ok: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while !ok() {
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// A stand-in core with one agent, `mac/t7`, at work. Each subscriber hears every status given to `says`.
#[derive(Clone)]
struct FakeCore {
    socket: PathBuf,
    /// State and message, oldest first.
    told: Arc<Mutex<Vec<(&'static str, &'static str)>>>,
}

impl FakeCore {
    fn new(home: &Home) -> FakeCore {
        let socket = if cfg!(windows) {
            PathBuf::from(format!(r"\\.\pipe\h0x-core-fake-{}", home.name))
        } else {
            home.root.join("run").join("c.sock")
        };
        let core = FakeCore { socket, told: Arc::new(Mutex::new(vec![("working", "")])) };
        let listener = h0x_core::platform::listen(&core.socket).unwrap();
        let served = core.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let core = served.clone();
                std::thread::spawn(move || core.answer(stream));
            }
        });
        core
    }

    fn says(&self, state: &'static str, msg: &'static str) {
        self.told.lock().unwrap().push((state, msg));
    }

    fn answer(&self, mut stream: h0x_core::platform::Stream) {
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        let asked: Value = serde_json::from_str(&line).unwrap_or_default();
        let (mut heard, last) = {
            let told = self.told.lock().unwrap();
            (told.len(), *told.last().unwrap())
        };
        let status = |(state, msg): (&str, &str)| json!({"state": state, "app": "claude-code", "msg": msg});
        let record = json!({"address": "mac/t7", "argv": ["claude"], "cwd": "/srv/api", "state": "live",
            "reported": true, "status": status(last)});
        let result = match asked["method"].as_str() {
            Some("terminal.get") => record,
            _ => json!({"terminals": [record]}),
        };
        let reply = json!({"jsonrpc": "2.0", "id": asked["id"], "result": result});
        let mut sent = stream.write_all(format!("{reply}\n").as_bytes()).is_ok();
        while sent && asked["method"] == "events.subscribe" {
            let next = self.told.lock().unwrap().get(heard).copied();
            let Some(next) = next else {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            heard += 1;
            let event = json!({"jsonrpc": "2.0", "method": "event", "params": {"type": "status", "terminal": "mac/t7",
                "seq": heard, "data": {"status": status(next), "records": {}, "reported": true}}});
            sent = stream.write_all(format!("{event}\n").as_bytes()).is_ok();
        }
        // Open until the other side has read it and leaves.
        let _ = stream.read(&mut [0]);
    }
}

/// What a Bot API says to a bot that only polls: nothing new, five times a second.
fn polled(path: &str) -> (u16, String) {
    match path.rsplit('/').next() {
        Some("getMe") => get_me(path),
        Some("getUpdates") => {
            std::thread::sleep(Duration::from_millis(200));
            accepted(json!([]))
        }
        _ => accepted(json!({"message_id": 7})),
    }
}

/// `bridge run` beside `core` with the token [`OLD`], once it polls and hears the events.
fn bot(home: &Home, core: &FakeCore, seen: &Mutex<Vec<String>>) -> Panel {
    assert!(home.token(&[], OLD).0);
    let mut cmd = home.cmd();
    cmd.args(["bridge", "run"]).env("H0X_CORE_SOCKET", &core.socket).stdout(Stdio::null()).stderr(Stdio::null());
    let bot = Panel { child: cmd.spawn().unwrap() };
    assert!(within(20, || asked(seen, "/getUpdates") > 0), "the bot polls");
    // Its subscription has no sign of its own.
    std::thread::sleep(Duration::from_millis(1000));
    bot
}

fn asked(seen: &Mutex<Vec<String>>, path: &str) -> usize {
    seen.lock().unwrap().iter().filter(|p| p.ends_with(path)).count()
}

fn pair_chats(home: &Home, users: &[&str]) {
    let bridge = h0x_core::bridge::Bridge::at(home.bridge_dir(), Default::default());
    for user in users {
        let now = h0x_core::runtime::now_ms();
        let (code, _) = bridge.pair("telegram", now).unwrap();
        bridge.pair_verify("telegram", user, "", &code, now).unwrap();
    }
}

#[test]
fn a_notice_telegram_did_not_take_reaches_each_chat_exactly_once() {
    let mut home = Home::new();
    let core = FakeCore::new(&home);
    pair_chats(&home, &["42", "43"]);
    // One chat's first two tries fail; the other chat's only one is taken.
    let (url, seen) = bot_api(|path, nth| match nth {
        1 | 3 if path.ends_with("/sendMessage") => refusal(502, "Bad Gateway"),
        _ => polled(path),
    });
    home.telegram = url;
    let _bot = bot(&home, &core, &seen);
    core.says("blocked", "Run the tests?");
    let sent = || asked(&seen, "/sendMessage");
    assert!(within(10, || sent() >= 4), "tried {} time(s): one chat never heard of it", sent());
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(sent(), 4, "once it is taken nobody hears it again");
    assert!(home.token(&["--clear"], "").0);
}

#[test]
fn a_notice_waiting_for_another_try_is_dropped_once_it_no_longer_counts() {
    for case in ["locked", "unpaired", "answered", "asked anew"] {
        let mut home = Home::new();
        std::fs::create_dir_all(home.root.join("config/h0x-core")).unwrap();
        std::fs::write(home.root.join("config/h0x-core/config.toml"), "[bridge]\nnotice_quiet = 0.0\n").unwrap();
        let core = FakeCore::new(&home);
        pair_chats(&home, &["42"]);
        let (said, dir) = (core.clone(), home.bridge_dir());
        let (url, seen) = bot_api(move |path, nth| {
            if nth != 1 || !path.ends_with("/sendMessage") {
                return polled(path);
            }
            let bridge = h0x_core::bridge::Bridge::at(dir.clone(), Default::default());
            match case {
                "locked" => bridge.set_locked(true).unwrap(),
                "unpaired" => _ = bridge.unpair(None).unwrap(),
                "answered" => said.says("working", ""),
                _ => {
                    said.says("working", "");
                    said.says("blocked", "And push it?");
                }
            }
            refusal(502, "Bad Gateway")
        });
        home.telegram = url;
        let _bot = bot(&home, &core, &seen);
        core.says("blocked", "Run the tests?");
        let sent = || asked(&seen, "/sendMessage");
        assert!(within(5, || sent() > 0), "{case}: the first try");
        // Past the first retries.
        std::thread::sleep(Duration::from_secs(4));
        assert_eq!(sent(), if case == "asked anew" { 2 } else { 1 }, "{case}: only the newest, if any");
        assert!(home.token(&["--clear"], "").0);
    }
}

#[test]
fn bridge_run_ends_when_its_token_is_removed() {
    let mut home = Home::new();
    let core = FakeCore::new(&home);
    let (url, seen) = bot_api(|path, _| polled(path));
    home.telegram = url;
    let mut bot = bot(&home, &core, &seen);
    assert!(home.token(&["--clear"], "").0);
    assert!(within(8, || bot.child.try_wait().unwrap().is_some()), "it still answers for a token that is gone");
}

#[test]
fn a_replaced_token_is_not_used_any_longer() {
    let mut home = Home::new();
    let core = FakeCore::new(&home);
    let (url, seen) = bot_api(|path, _| polled(path));
    home.telegram = url;
    let _bot = bot(&home, &core, &seen);
    assert!(home.token(&[], NEW).0);
    let old = format!("/bot{OLD}/getUpdates");
    let quiet = within(8, || {
        let before = asked(&seen, &old);
        std::thread::sleep(Duration::from_millis(1500));
        asked(&seen, &old) == before
    });
    assert!(quiet, "the old bot still polls");
    assert!(home.token(&["--clear"], "").0);
}

#[test]
fn a_token_that_cannot_be_read_for_a_while_does_not_end_the_bot() {
    let mut home = Home::new();
    let core = FakeCore::new(&home);
    let (url, seen) = bot_api(|path, _| polled(path));
    home.telegram = url;
    let mut bot = bot(&home, &core, &seen);
    let blocked = home.bridge_dir().join(if cfg!(windows) { "telegram.token.dpapi" } else { "telegram.token" });
    let kept = std::fs::read(&blocked).ok();
    if cfg!(windows) {
        std::fs::write(&blocked, "no such blob").unwrap();
    } else {
        // A folder in the file's place: reading it is an error, not "no token".
        let _ = std::fs::remove_file(&blocked);
        std::fs::create_dir(&blocked).unwrap();
    }
    let before = asked(&seen, "/getUpdates");
    assert!(within(8, || asked(&seen, "/getUpdates") >= before + 5), "it goes on polling");
    assert!(bot.child.try_wait().unwrap().is_none());
    if !cfg!(windows) {
        std::fs::remove_dir(&blocked).unwrap();
    }
    if let Some(kept) = kept {
        std::fs::write(&blocked, kept).unwrap();
    }
    assert!(home.token(&["--clear"], "").0);
}

#[test]
fn the_ready_line_and_tunnel_on_say_when_their_code_ends() {
    let five_minutes = |line: &Value, before: u64| {
        let ends = line["expires_ms"].as_u64().unwrap_or_else(|| panic!("no end time: {line}"));
        let after = h0x_core::runtime::now_ms();
        assert!((before + 300_000..=after + 300_000).contains(&ends), "{ends}: {line}");
    };
    let mut home = Home::new();
    let cloud = Cloudflared::new(&mut home);
    cloud.mode("up");
    for args in [&[][..], &["--tunnel"]] {
        let before = h0x_core::runtime::now_ms();
        let (_panel, lines) = serve(&home, args);
        let ready = lines.recv_timeout(READY).unwrap();
        assert!(ready["pair"].is_string(), "{args:?}: {ready}");
        five_minutes(&ready, before);
        if !args.is_empty() {
            let before = h0x_core::runtime::now_ms();
            five_minutes(&home.json(&["bridge", "tunnel", "on"]), before);
        }
    }
}

#[test]
fn a_ready_line_without_a_code_has_no_end_time() {
    let home = Home::new();
    home.json(&["bridge", "lock"]);
    let (_panel, lines) = serve(&home, &[]);
    let ready = lines.recv_timeout(READY).unwrap();
    assert!(ready["pair"].is_null() && ready["expires_ms"].is_null(), "{ready}");
}
