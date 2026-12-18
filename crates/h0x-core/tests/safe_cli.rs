//! `h0x-core safe status|calls|install` as the app runs them (SA-4c), on every OS: an isolated
//! home, state and session in a temp folder whose name has spaces and non-ASCII. Nothing is
//! downloaded: `install` only runs while a live process holds the lock, so it is refused.
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_h0x-core");

struct Home {
    root: PathBuf,
}

impl Home {
    fn new(tag: &str) -> Home {
        let root = std::env::temp_dir().join(format!("h0x safe-cli {tag} ü-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["home", "state", "config", "run", "tmp", "ade", "appdata"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Home { root }
    }

    /// The core's state folder for session "test".
    fn state(&self) -> PathBuf {
        let state = self.root.join("state").join("h0x-core").join("test");
        std::fs::create_dir_all(&state).unwrap();
        state
    }

    fn journal(&self) -> PathBuf {
        let dir = self.root.join("home").join(".safeagents");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("hyperox-calls.jsonl")
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.env_clear();
        for keep in ["PATH", "SystemRoot", "windir", "PATHEXT"] {
            if let Some(v) = std::env::var_os(keep) {
                cmd.env(keep, v);
            }
        }
        let home = self.root.join("home");
        let tmp = self.root.join("tmp");
        // A short socket path: macOS allows 103 bytes and a temp folder name can use them all.
        #[cfg(unix)]
        {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            cmd.env("H0X_CORE_SOCKET", format!("/tmp/h0x-sc-{}-{n}.sock", std::process::id()));
        }
        cmd.env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("H0X_CORE_SESSION", "test")
            .env("HC_SESSION", "test")
            .env("H0X_ADE_HOME", self.root.join("ade"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_RUNTIME_DIR", self.root.join("run"))
            .env("APPDATA", self.root.join("appdata"))
            .env("LOCALAPPDATA", self.root.join("appdata"))
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .env("TMPDIR", &tmp)
            .env("NO_COLOR", "1")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// Succeeds and prints exactly one line of JSON on stdout.
    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        let stdout = String::from_utf8(out.stdout).expect("stdout is UTF-8");
        assert!(out.status.success(), "{args:?}: {}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
        assert_eq!(stdout.trim_end().lines().count(), 1, "{args:?}: one line: {stdout:?}");
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{args:?}: not JSON ({e}): {stdout:?}"))
    }

    /// Fails with nothing on stdout; returns the exit code and stderr.
    fn fails(&self, args: &[&str]) -> (i32, String) {
        let out = self.run(args);
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
        assert!(out.stdout.is_empty(), "{args:?}: stdout must stay empty: {:?}", String::from_utf8_lossy(&out.stdout));
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

/// The last non-empty stderr line as the JSON error the app reads.
fn json_error(stderr: &str) -> Value {
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    serde_json::from_str(last).unwrap_or_else(|e| panic!("not a JSON error ({e}): {stderr:?}"))
}

#[test]
fn status_prints_the_contract_shape_on_a_fresh_machine() {
    let h = Home::new("status");
    let v = h.json(&["safe", "status", "--json"]);
    assert_eq!(keys(&v), ["installed", "last_error", "needs", "path", "proxies", "targets", "uv"]);
    assert_eq!(v["installed"] == true, v["path"].is_string(), "{v}");
    assert_eq!(keys(&v["needs"]), ["disk_mb", "total_download_mb", "uv_mb"]);
    assert_eq!(v["proxies"], serde_json::json!([]));
    assert!(v["last_error"].is_null());
    assert!(v["targets"].as_array().unwrap().iter().all(Value::is_string));
}

#[test]
fn status_without_json_is_still_json_when_piped() {
    let h = Home::new("status-piped");
    let v = h.json(&["safe", "status"]);
    assert!(v["installed"].is_boolean(), "the app reads stdout through a pipe: {v}");
}

#[test]
fn status_lists_running_proxies_and_the_last_error_from_files() {
    let h = Home::new("status-files");
    let state = h.state();
    std::fs::write(
        state.join("safeagents.json"),
        r#"[{"id":1,"port":5001,"upstream":"https://api.anthropic.com","mode":"block","pids":[5]},
            {"id":2,"port":5002,"upstream":"http://gw","mode":"off","pids":[6]},
            {"id":3,"port":5003,"upstream":"http://gw","mode":"log","pids":[7]}]"#,
    )
    .unwrap();
    std::fs::write(state.join("safeagents-last-error.txt"), "safeagents: boom").unwrap();
    let v = h.json(&["safe", "status", "--json"]);
    assert_eq!(
        v["proxies"],
        serde_json::json!([
            {"port": 5001, "upstream": "https://api.anthropic.com", "mode": "block"},
            {"port": 5003, "upstream": "http://gw", "mode": "log"},
        ])
    );
    assert_eq!(v["last_error"], "safeagents: boom");
    // a corrupt state file never breaks the JSON
    std::fs::write(state.join("safeagents.json"), [0xff, b'[', 0x00]).unwrap();
    assert_eq!(h.json(&["safe", "status", "--json"])["proxies"], serde_json::json!([]));
}

#[test]
fn status_stdout_never_carries_a_secret_from_the_last_error_file() {
    let h = Home::new("status-secret");
    let state = h.state();
    std::fs::write(
        state.join("safeagents-last-error.txt"),
        "boom https://bob:hunter2@gw.example/v1?token=tok123 sk-ant-api03-AbCdEfGhIjKlMnOpQrSt \u{1b}[2J",
    )
    .unwrap();
    let out = h.run(&["safe", "status", "--json"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for secret in ["hunter2", "tok123", "sk-ant-api03-AbCdEfGhIjKlMnOpQrSt"] {
        assert!(!stdout.contains(secret), "{secret} reached stdout: {stdout}");
    }
}

fn journal_lines(n: usize) -> String {
    (0..n)
        .map(|i| {
            let arguments = serde_json::json!({"command": format!("echo {i}")}).to_string();
            serde_json::json!({"time": 1000.0 + i as f64, "verdict": "blocked", "tool": "Bash",
                "arguments": arguments, "reason": "r", "task": "TASK-SECRET"})
            .to_string()
                + "\n"
        })
        .collect()
}

#[test]
fn calls_of_a_missing_journal_are_an_empty_list() {
    let h = Home::new("calls-missing");
    assert_eq!(
        h.json(&["safe", "calls", "--json"]),
        serde_json::json!({"calls": [], "counts": {"block": 0, "flag": 0, "warn": 0}})
    );
    assert_eq!(
        h.json(&["safe", "calls", "--json", "--limit", "200"]),
        serde_json::json!({"calls": [], "counts": {"block": 0, "flag": 0, "warn": 0}})
    );
}

#[test]
fn calls_limit_defaults_to_50_and_is_clamped_to_1_through_200() {
    let h = Home::new("calls-limit");
    std::fs::write(h.journal(), journal_lines(250)).unwrap();
    let n = |extra: &[&str]| {
        let v = h.json(&[&["safe", "calls", "--json"][..], extra].concat());
        assert_eq!(keys(&v), ["calls", "counts"]);
        v["calls"].as_array().unwrap().len()
    };
    assert_eq!(n(&[]), 50);
    assert_eq!(n(&["--limit", "0"]), 1);
    assert_eq!(n(&["--limit", "1"]), 1);
    assert_eq!(n(&["--limit", "200"]), 200);
    assert_eq!(n(&["--limit", "201"]), 200);
    assert_eq!(n(&["--limit", "99999"]), 200);
    assert_eq!(n(&["--limit=7"]), 7);
    let v = h.json(&["safe", "calls", "--json", "--limit", "1"]);
    let c = &v["calls"][0];
    assert_eq!(keys(c), ["agent", "command", "finding", "subject", "terminal", "time_ms", "tool", "verdict"]);
    assert_eq!((c["time_ms"].as_u64(), c["command"].as_str()), (Some(1_249_000), Some("echo 249")), "newest first");
    assert!(c["terminal"].is_null());
    assert_eq!(c["agent"], "Claude Code");
    assert_eq!(c["verdict"], "block");
    assert!(!v.to_string().contains("TASK-SECRET"));
    // without --json, piped: still JSON
    assert_eq!(h.json(&["safe", "calls", "--limit", "3"])["calls"].as_array().unwrap().len(), 3);
}

#[test]
fn calls_with_a_bad_limit_fail_as_usage_with_nothing_on_stdout() {
    let h = Home::new("calls-bad");
    for bad in ["abc", "-1", "", "1.5", "18446744073709551616", "0x10"] {
        let (code, stderr) = h.fails(&["safe", "calls", "--json", "--limit", bad]);
        assert_eq!(code, 2, "{bad:?}: {stderr}");
        assert_eq!(json_error(&stderr)["error"]["kind"], "usage", "{bad:?}");
    }
    let (code, _) = h.fails(&["safe", "calls", "--json", "--limit"]);
    assert_eq!(code, 2, "a missing value");
}

#[test]
fn safe_without_or_with_an_unknown_action_is_a_usage_error() {
    let h = Home::new("usage");
    for args in [&["safe"][..], &["safe", "--json"], &["safe", "stop"], &["safe", "status", "extra"]] {
        let (code, stderr) = h.fails(args);
        assert_eq!(code, 2, "{args:?}: {stderr}");
        assert!(!stderr.trim().is_empty(), "{args:?}: says why");
    }
}

#[test]
fn a_second_install_is_refused_while_a_live_process_holds_the_lock() {
    let h = Home::new("install-lock");
    let lock = h.state().join("safeagents-install.lock");
    let me = std::process::id().to_string(); // this test process: alive, and the lock is fresh
    std::fs::write(&lock, &me).unwrap();
    let (code, stderr) = h.fails(&["safe", "install"]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("an install is already running"), "{stderr}");
    let (code, stderr) = h.fails(&["safe", "install", "--json"]);
    assert_eq!(code, 1);
    assert_eq!(json_error(&stderr)["error"]["kind"], "refused");
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), me, "the holder's lock is left alone");
}

/// A Claude Code session that ran in `cwd`, where Claude keeps it in the isolated home.
fn claude_session(h: &Home, cwd: &std::path::Path, id: &str) -> PathBuf {
    let cwd = cwd.to_string_lossy();
    let folder: String = cwd
        .chars()
        .flat_map(|c| (0..c.len_utf16()).map(move |_| if c.is_ascii_alphanumeric() { c } else { '-' }))
        .collect();
    let dir = h.root.join("home").join(".claude").join("projects").join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{id}.jsonl"));
    let line =
        serde_json::json!({"type": "user", "cwd": cwd, "sessionId": id, "message": {"role": "user", "content": "hi"}});
    std::fs::write(&file, format!("{line}\n")).unwrap();
    file
}

const SESSION: &str = "11111111-2222-3333-4444-555555555555";

#[test]
fn scrub_errors_are_json_with_or_without_json_and_change_nothing() {
    let h = Home::new("scrub");
    let cwd = h.root.join("work proj ü");
    std::fs::create_dir_all(&cwd).unwrap();
    let session = claude_session(&h, &cwd, SESSION);
    let before = std::fs::read(&session).unwrap();
    let cwd = cwd.to_str().unwrap();
    for json in [&["--json"][..], &[]] {
        let args = |id: &'static str| [&["safe", "scrub", "--session", id, "--cwd", cwd][..], json].concat();
        // Found, but safeagents is not installed.
        let (code, stderr) = h.fails(&args(SESSION));
        assert_eq!(code, 5, "{stderr}");
        assert_eq!(json_error(&stderr)["error"]["kind"], "unavailable", "{json:?}: {stderr}");
        for id in ["99999999-2222-3333-4444-555555555555", "../x", r"..\x", "", "CON"] {
            let (code, stderr) = h.fails(&args(id));
            assert_eq!(code, 3, "{id:?}: {stderr}");
            assert_eq!(json_error(&stderr)["error"]["kind"], "not_found", "{id:?}: {stderr}");
        }
    }
    assert_eq!(std::fs::read(&session).unwrap(), before, "the session is not changed");
    assert!(!h.state().join("safeagents-scrubbed").exists());
}

/// Unix only: a stand-in safeagents needs to be a program named `safeagents`, which a script can be there.
#[cfg(unix)]
#[test]
fn scrub_prints_the_same_path_and_count_with_or_without_json_when_piped() {
    use std::os::unix::fs::PermissionsExt;
    let h = Home::new("scrub-ok");
    let cwd = h.root.join("work proj ü");
    std::fs::create_dir_all(&cwd).unwrap();
    let session = claude_session(&h, &cwd, SESSION);
    let bin = h.state().join("safeagents").join("toolbin").join("safeagents");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(
        &bin,
        "#!/bin/sh\nmkdir -p \"$4\"; cp \"$2\" \"$4\"; echo '3 strings to redact in 1 files'; exit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cwd = cwd.to_str().unwrap();
    let asked = h.json(&["safe", "scrub", "--session", SESSION, "--cwd", cwd, "--json"]);
    let piped = h.json(&["safe", "scrub", "--session", SESSION, "--cwd", cwd]);
    assert_eq!(asked, piped, "a pipe gets the JSON the app reads");
    assert_eq!(keys(&asked), ["found", "path"]);
    assert_eq!(asked["found"], 3);
    let copy = h.state().join("safeagents-scrubbed").join(SESSION).join(format!("{SESSION}.jsonl"));
    assert_eq!(asked["path"], copy.display().to_string());
    assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&session).unwrap());
}

#[test]
fn the_docs_and_the_short_help_list_safe() {
    let help = include_str!("../src/help.txt");
    assert!(help.contains("safe status|install|calls"));
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let docs = std::fs::read_to_string(root.join("docs/commands.md")).unwrap().replace("\r\n", "\n");
    for heading in
        ["## h0x-core safe\n", "## h0x-core safe status\n", "## h0x-core safe install\n", "## h0x-core safe calls\n"]
    {
        assert!(docs.contains(heading), "{heading:?}");
    }
    assert!(docs.contains("--limit <LIMIT>  How many (1 to 200) [default: 50]"));
}
