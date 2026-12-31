//! `bridge pair --transport web --link` and the running panel's record, through the CLI.
//! Every run has its own H0X_CORE_SESSION, HOME and XDG dirs; the panel's notice feed
//! starts a core in that session, stopped again on drop.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_h0x-core");
const NO_PANEL: &str = "No phone panel is running. Start it with: h0x-core bridge web --lan | --tailscale | --tunnel";

struct Home {
    name: String,
    root: PathBuf,
    path_prefix: Option<PathBuf>,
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
        Home { name, root, path_prefix: None, served: Default::default() }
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
fn link_needs_the_web_transport_and_plain_pair_is_unchanged() {
    let home = Home::new();
    for args in [&["bridge", "pair", "--link"][..], &["bridge", "pair", "--transport", "telegram", "--link"]] {
        let (code, err) = home.err(args);
        assert_eq!(code, 6, "{args:?}: {err}");
        assert_eq!(
            (&err["error"]["kind"], &err["error"]["message"]),
            (&json!("invalid_params"), &json!("--link needs --transport web")),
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
