#![cfg(unix)] // the caller is a Python script inside a terminal, talking to the terminal's Unix socket

//! Edge cases for `skills.scan` (SK-5a): `skill_scan = true` only as a top-level boolean, the cwd only absolute and
//! an existing folder (UNC spellings, `..`, a file, empty, absent), and one scan at a time: while a scan runs a
//! second request answers `started: false` at once, and a new one starts after it ends. The scanner is a fake
//! `skillspector` in `~/.local/bin` that sleeps 3 s (never the real SkillSpector, no network).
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
out_file, project, config, report = sys.argv[1:5]
t, k = os.environ["H0X_TERMINAL_ID"], os.environ["H0X_SCOPE"]
def at(cwd):
    return call({"terminal": t, "scope": k, "cwd": cwd})
def setting(text):
    open(config, "w").write(text)
out = {}
setting("[bridge]\nskill_scan = true\n")
out["in-a-section"] = at(project)
setting("skill_scan = true\nskill_scan = true\n")
out["duplicate-key"] = at(project)
setting("skill_scan = \"true\"\n")
out["a-string"] = at(project)
setting("skill_scan = true\n")
out["unc-backslash"] = at("\\\\server\\share\\dir")
out["unc-slash"] = at("//server/share/dir")
out["a-file"] = at(project + "/file.txt")
out["empty"] = at("")
out["dotdot-through-missing"] = at(project + "/nope/..")
out["absent"] = call({"terminal": t, "scope": k})
out["first"] = at(project + "/sub/..")
out["second"] = at(project)
end = time.time() + 20
while not os.path.exists(report) and time.time() < end:
    time.sleep(0.05)
third = None
while time.time() < end:
    r = at(project)
    if r.get("result", {}).get("started"):
        third = r
        break
    time.sleep(0.1)
out["third"] = third
open(out_file + ".tmp", "w").write(json.dumps(out))
os.rename(out_file + ".tmp", out_file)
time.sleep(100)
"#;

fn started(v: &Value, which: &str) -> Value {
    assert_eq!(v[which]["result"].as_object().map(|o| o.len()), Some(1), "{which}: {v}");
    v[which]["result"]["started"].clone()
}

#[test]
fn only_a_top_level_true_and_an_absolute_existing_folder_start_a_scan_and_only_one_runs_at_a_time() {
    let s = Session::new();
    // The fake scanner: one line per run, then 3 s of work.
    let calls = s.root.join("spector-calls");
    let bin = s.root.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("skillspector");
    std::fs::write(&fake, format!("#!/bin/sh\necho run >> '{}'\nsleep 3\necho '{{}}'\n", calls.display())).unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // One skill in the core's home, so a scan runs the fake.
    let skill = s.root.join(".claude/skills/a");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "plain\n").unwrap();
    let project = s.root.join("project");
    std::fs::create_dir_all(project.join("sub")).unwrap();
    std::fs::write(project.join("file.txt"), "x").unwrap();
    let config_dir = s.root.join("config/h0x-core");
    std::fs::create_dir_all(&config_dir).unwrap();
    let report = s.root.join("state/h0x-core/test/skillscan-report.json");

    s.cmd().args(["server", "start"]).output().unwrap();
    let py = s.root.join("call.py");
    std::fs::write(&py, CALL_PY).unwrap();
    let out = s.root.join("edges-out.json");
    let q = |p: &std::path::Path| format!("'{}'", p.display());
    let body = format!(
        "python3 {} {} {} {} {}; sleep 100",
        q(&py),
        q(&out),
        q(&project),
        q(&config_dir.join("config.toml")),
        q(&report)
    );
    run(&s, &["sh", "-c", &body]);
    wait_until_for("the skills.scan calls inside the terminal", Duration::from_secs(25), || out.exists());
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();

    for no in [
        "in-a-section",
        "duplicate-key",
        "a-string",
        "unc-backslash",
        "unc-slash",
        "a-file",
        "empty",
        "dotdot-through-missing",
    ] {
        assert_eq!(started(&v, no), json!(false), "{no}: {v}");
    }
    assert_ne!(v["absent"]["result"]["started"], json!(true), "no cwd never starts a scan: {v}");
    assert_eq!(started(&v, "first"), json!(true), "an absolute existing folder spelled with `..`: {v}");
    assert!(v["first"]["seconds"].as_f64().unwrap() < 1.0, "the answer does not wait for the 3 s scan: {v}");
    assert_eq!(started(&v, "second"), json!(false), "a scan is already running: {v}");
    assert!(v["second"]["seconds"].as_f64().unwrap() < 1.0, "a busy answer comes at once too: {v}");
    assert_eq!(started(&v, "third"), json!(true), "a new scan starts once the first ended: {v}");
    let runs = std::fs::read_to_string(&calls).unwrap_or_default();
    assert!(runs.lines().count() >= 1, "the first scan ran the scanner: {runs:?}");
}
