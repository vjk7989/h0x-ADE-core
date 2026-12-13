#![cfg(unix)] // the caller is a Python script inside a terminal, talking to the terminal's Unix socket

//! `skills.scan` (SK-5a) from inside a HyperOx terminal: it starts a background scan only when the setting
//! is a real `true`, the caller is vouched (right terminal and secret) and the folder is an existing absolute
//! path; every other case answers `{"started": false}` and runs nothing. The answer comes at once.
mod common;

use common::*;
use serde_json::{Value, json};
use std::time::Duration;

const CALL_PY: &str = r#"
import json, os, socket, sys, time
def call(params):
    s = socket.socket(socket.AF_UNIX)
    s.connect(os.environ["H0X_TERMINAL_SOCKET"])
    t0 = time.time()
    s.sendall((json.dumps({"jsonrpc": "2.0", "id": 1, "method": "skills.scan", "params": params}) + "\n").encode())
    line = s.makefile().readline()
    s.close()
    r = json.loads(line)
    r["seconds"] = time.time() - t0
    return r
t, k = os.environ["H0X_TERMINAL_ID"], os.environ["H0X_SCOPE"]
cwd = sys.argv[3]
out = {
    "ok": call({"terminal": t, "scope": k, "cwd": cwd}),
    "wrong-scope": call({"terminal": t, "scope": k[:-1], "cwd": cwd}),
    "unknown-terminal": call({"terminal": "t999", "scope": k, "cwd": cwd}),
    "relative": call({"terminal": t, "scope": k, "cwd": "relative/dir"}),
    "missing": call({"terminal": t, "scope": k, "cwd": cwd + "/does-not-exist"}),
}
open(sys.argv[1] + ".tmp", "w").write(json.dumps(out))
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
time.sleep(100)
"#;

fn answers(s: &Session, name: &str, config: Option<&str>) -> Value {
    if let Some(text) = config {
        let dir = s.root.join("config/h0x-core");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), text).unwrap();
    }
    let py = s.root.join("call.py");
    std::fs::write(&py, CALL_PY).unwrap();
    let out = s.root.join(format!("{name}-out.json"));
    let project = s.root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let body = format!("python3 '{}' '{}' x '{}'; sleep 100", py.display(), out.display(), project.display());
    run(s, &["sh", "-c", &body]);
    wait_until_for("the skills.scan calls inside the terminal", Duration::from_secs(25), || out.exists());
    serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap()
}

fn started(v: &Value, which: &str) -> Value {
    assert_eq!(v[which]["result"].as_object().map(|o| o.len()), Some(1), "{which}: {v}");
    v[which]["result"]["started"].clone()
}

fn report(s: &Session) -> std::path::PathBuf {
    s.root.join("state/h0x-core/test/skillscan-report.json")
}

#[test]
fn with_the_setting_true_a_vouched_call_starts_one_background_scan_and_nothing_else_does() {
    let s = Session::new();
    s.cmd().args(["server", "start"]).output().unwrap();
    let v = answers(&s, "on", Some("skill_scan = true\n"));
    assert_eq!(started(&v, "ok"), json!(true), "{v}");
    for no in ["wrong-scope", "unknown-terminal", "relative", "missing"] {
        assert_eq!(started(&v, no), json!(false), "{no}: {v}");
    }
    assert!(v["ok"]["seconds"].as_f64().unwrap() < 2.0, "the answer comes at once: {v}");
    wait_until_for("the background scan's report", Duration::from_secs(25), || report(&s).exists());
}

#[test]
fn with_the_setting_off_or_not_a_bool_every_call_answers_false_and_no_scan_runs() {
    for config in [None, Some("skill_scan = false\n"), Some("skill_scan = \"true\"\n"), Some("skill_scan = 1\n")] {
        let s = Session::new();
        s.cmd().args(["server", "start"]).output().unwrap();
        let v = answers(&s, "off", config);
        for which in ["ok", "wrong-scope", "unknown-terminal", "relative", "missing"] {
            assert_eq!(started(&v, which), json!(false), "{config:?} {which}: {v}");
        }
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!report(&s).exists(), "{config:?}: nothing was scanned");
    }
}
