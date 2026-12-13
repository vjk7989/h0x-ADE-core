#![cfg(unix)] // the fake safeagents is a Python script with a shebang

//! `safe.ensure` end to end against a fake `safeagents` (a Python script in the session's
//! `~/.local/bin`): it answers `ls`, `start` and `stop` like the real one (SA-0 fixtures) and
//! serves plain HTTP on the port it is given. The caller runs inside a HyperOx terminal.
mod common;

use common::*;
use serde_json::{Value, json};
use std::time::Duration;

/// `safeagents ls|start|stop`, plus `serve PORT ok|mute` for the proxy process itself.
/// Upstreams naming `fail`, `busy-once`, `busy-always` or `mute` misbehave on purpose.
const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, socket, subprocess, sys, time
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DB = os.path.join(ROOT, "fake-proxies.json")
LOG = os.path.join(ROOT, "fake-calls.log")
def load():
    try:
        return json.load(open(DB))
    except Exception:
        return []
def save(p):
    open(DB + ".tmp", "w").write(json.dumps(p))
    os.replace(DB + ".tmp", DB)
args = sys.argv[1:]
if args[0] != "serve":
    open(LOG, "a").write(" ".join(args) + "\n")
if args[0] == "serve":
    port, mute = int(args[1]), args[2] == "mute"
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", port))
    s.listen(16)
    held = []
    while True:
        c, _ = s.accept()
        if mute:
            held.append(c)
            continue
        try:
            c.recv(4096)
            c.sendall(b"HTTP/1.0 200 OK\r\n\r\n")
        except OSError:
            pass
        c.close()
elif args[0] == "ls":
    p = load()
    if not p:
        print("no proxies running")
    for x in p:
        print(f"{x['id']}   pid {x['pid']}   {x['listen']} -> {x['upstream']}  started 2026-12-12 22:17:49  {x['opts']}")
elif args[0] == "start":
    upstream, addr, opts = args[1], args[2], " ".join(args[3:])
    if "fail" in upstream:
        print("safeagents: boom")
        sys.exit(1)
    once = os.path.join(ROOT, "busy-once-done")
    if "busy-always" in upstream or ("busy-once" in upstream and not os.path.exists(once)):
        open(once, "w").close()
        print(f"safeagents: {addr} is already in use")
        sys.exit(1)
    p = load()
    ids = {x["id"] for x in p}
    i = 1
    while i in ids:
        i += 1
    mode = "mute" if "mute" in upstream else "ok"
    child = subprocess.Popen([sys.executable, os.path.abspath(__file__), "serve", addr.rsplit(":", 1)[1], mode],
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                             start_new_session=True)
    time.sleep(0.2)
    p.append({"id": i, "pid": child.pid, "listen": "http://" + addr, "upstream": upstream, "opts": opts})
    save(p)
    print(f"{i}  http://{addr} -> {upstream}  (log: {ROOT}/{i}.log)")
elif args[0] == "stop":
    i = int(args[1])
    p = load()
    hit = [x for x in p if x["id"] == i]
    if not hit:
        print(f"safeagents: no proxy {i} is running")
        sys.exit(1)
    try:
        os.kill(hit[0]["pid"], 9)
    except OSError:
        pass
    save([x for x in p if x["id"] != i])
    print(f"stopped {i}  {hit[0]['listen']} -> {hit[0]['upstream']}")
"#;

/// Runs the steps (`[name, upstream]`) from inside a terminal; `pair*` sends two ensures at
/// once, `wrong-scope` and `unknown-terminal` use a near-miss secret or terminal.
const ENSURE_PY: &str = r#"
import json, os, socket, sys, threading, time
def call(params):
    s = socket.socket(socket.AF_UNIX)
    s.connect(os.environ["H0X_TERMINAL_SOCKET"])
    s.sendall((json.dumps({"jsonrpc": "2.0", "id": 1, "method": "safe.ensure", "params": params}) + "\n").encode())
    line = s.makefile().readline()
    s.close()
    return json.loads(line)
t, k = os.environ["H0X_TERMINAL_ID"], os.environ["H0X_SCOPE"]
def ensure(up, **kw):
    return call(dict({"terminal": t, "scope": k, "upstream": up}, **kw))
out = {"pid": os.getpid(), "terminal": t, "scope": k}
for name, up in json.load(open(sys.argv[2])):
    if name.startswith("pair"):
        got = [None, None]
        def one(i):
            got[i] = ensure(up)
        ts = [threading.Thread(target=one, args=(i,)) for i in range(2)]
        for x in ts:
            x.start()
        for x in ts:
            x.join()
        out[name] = got
    elif name == "wrong-scope":
        out[name] = ensure(up, scope=k[:-1])
    elif name == "unknown-terminal":
        out[name] = ensure(up, terminal="t999")
    else:
        out[name] = ensure(up)
open(sys.argv[1] + ".tmp", "w").write(json.dumps(out))
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
time.sleep(100)
"#;

fn fake_safeagents(s: &Session) {
    let bin = s.root.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = bin.join("safeagents");
    std::fs::write(&path, FAKE).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

fn guard(s: &Session, mode: &str) {
    let dir = s.root.join("config/h0x-core");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), format!("safe_agents = \"{mode}\"\n")).unwrap();
}

/// The steps' answers, from a Python caller inside a new terminal.
fn ensure_inside(s: &Session, name: &str, steps: Value) -> Value {
    let py = s.root.join("ensure.py");
    std::fs::write(&py, ENSURE_PY).unwrap();
    let plan = s.root.join(format!("{name}-steps.json"));
    std::fs::write(&plan, steps.to_string()).unwrap();
    let out = s.root.join(format!("{name}-out.json"));
    let body = format!("python3 '{}' '{}' '{}'; sleep 100", py.display(), out.display(), plan.display());
    run(s, &["sh", "-c", &body]);
    wait_until_for("the safe.ensure calls inside the terminal", Duration::from_secs(25), || out.exists());
    serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap()
}

/// What the fake was asked to do, one line per call (`ls`, `start URL ADDR ...`, `stop ID`).
fn calls(s: &Session) -> Vec<String> {
    std::fs::read_to_string(s.root.join("fake-calls.log")).unwrap_or_default().lines().map(String::from).collect()
}

fn starts_for(s: &Session, upstream: &str) -> Vec<String> {
    calls(s).into_iter().filter(|l| l.starts_with(&format!("start {upstream} "))).collect()
}

fn state_file(s: &Session) -> std::path::PathBuf {
    s.root.join("state/h0x-core/test/safeagents.json")
}

fn port_of(url: &str) -> u16 {
    url.rsplit(':').next().unwrap().trim_end_matches('/').parse().unwrap()
}

fn answers(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(500)).is_ok()
}

fn url_of(reply: &Value) -> String {
    let url = reply["result"]["url"].as_str().unwrap_or_else(|| panic!("no url: {reply}"));
    assert_eq!(reply["result"].as_object().unwrap().len(), 1, "exactly one of url/off/error: {reply}");
    url.to_string()
}

fn error_of(reply: &Value) -> String {
    assert_eq!(reply["result"].as_object().map(|o| o.len()), Some(1), "exactly one of url/off/error: {reply}");
    reply["result"]["error"].as_str().unwrap_or_else(|| panic!("no error: {reply}")).to_string()
}

fn is_off(reply: &Value) -> bool {
    reply["result"] == json!({"off": true})
}

const PAIR: &str = "http://127.0.0.1:9/pair";

#[test]
fn safe_ensure_starts_one_guard_per_upstream_and_mode_reuses_it_and_server_stop_ends_it() {
    let s = Session::new();
    fake_safeagents(&s);
    guard(&s, "block");
    let got = ensure_inside(
        &s,
        "block",
        json!([
            ["pair", PAIR],
            ["again", format!("{PAIR}/")],
            ["ftp", "ftp://127.0.0.1:9/x"],
            ["fail", "http://127.0.0.1:9/fail"],
            ["busy-once", "http://127.0.0.1:9/busy-once"],
            ["busy-always", "http://127.0.0.1:9/busy-always"],
            ["wrong-scope", "http://127.0.0.1:9/wrong"],
            ["unknown-terminal", "http://127.0.0.1:9/unknown"],
        ]),
    );
    let pid = got["pid"].as_u64().unwrap();

    // Two ensures at once for one key: one start, one URL, the pid recorded once.
    let (a, b) = (url_of(&got["pair"][0]), url_of(&got["pair"][1]));
    assert_eq!(a, b, "{got}");
    assert!(a.starts_with("http://127.0.0.1:"), "{a}");
    assert_ne!(port_of(&a), 8787);
    assert_eq!(starts_for(&s, PAIR).len(), 1, "{:?}", calls(&s));
    assert!(answers(port_of(&a)));
    // The same upstream with a trailing slash is the same guard.
    assert_eq!(url_of(&got["again"]), a);
    assert!(starts_for(&s, &format!("{PAIR}/")).is_empty(), "{:?}", calls(&s));

    // Each error kind, with its reason; nothing started for what is refused.
    assert_eq!(error_of(&got["ftp"]), "the upstream is not an http(s) URL");
    assert!(starts_for(&s, "ftp://127.0.0.1:9/x").is_empty());
    assert_eq!(error_of(&got["fail"]), "safeagents: boom");
    // "already in use" is retried once, on another free port
    let busy = url_of(&got["busy-once"]);
    assert_ne!(port_of(&busy), 8787);
    assert_eq!(starts_for(&s, "http://127.0.0.1:9/busy-once").len(), 2, "{:?}", calls(&s));
    let always = error_of(&got["busy-always"]);
    assert!(always.starts_with("safeagents: 127.0.0.1:") && always.ends_with(" is already in use"), "{always}");
    assert_eq!(starts_for(&s, "http://127.0.0.1:9/busy-always").len(), 2, "exactly one retry: {:?}", calls(&s));

    // Not vouched: off, nothing run for it.
    for name in ["wrong-scope", "unknown-terminal"] {
        assert!(is_off(&got[name]), "{name}: {}", got[name]);
    }
    assert!(starts_for(&s, "http://127.0.0.1:9/wrong").is_empty());
    assert!(starts_for(&s, "http://127.0.0.1:9/unknown").is_empty());
    // The right secret from outside the terminal's tree (this test process): off.
    let (t, scope) = (got["terminal"].as_str().unwrap(), got["scope"].as_str().unwrap());
    let reply = s.connect().call(1, "safe.ensure", json!({"terminal": t, "scope": scope, "upstream": PAIR}));
    assert!(is_off(&reply), "{reply}");

    // The state file: the pair's guard serves the caller once, the busy-once one too.
    let state: Value = serde_json::from_str(&std::fs::read_to_string(state_file(&s)).unwrap()).unwrap();
    let entries = state.as_array().unwrap();
    assert_eq!(entries.len(), 2, "{state}");
    let pair = entries.iter().find(|e| e["upstream"] == PAIR).unwrap_or_else(|| panic!("{state}"));
    assert_eq!(pair["pids"], json!([pid]), "{state}");
    assert_eq!(pair["mode"], "block");
    assert_eq!(pair["port"].as_u64(), Some(u64::from(port_of(&a))));

    // Log for the same upstream is another guard, started with --log-only.
    guard(&s, "log");
    let log = ensure_inside(&s, "log", json!([["log", PAIR]]));
    let l = url_of(&log["log"]);
    assert_ne!(l, a, "Log and Block share a guard");
    let starts = starts_for(&s, PAIR);
    assert_eq!(starts.len(), 2, "{starts:?}");
    assert!(starts[1].contains("--log-only") && !starts[0].contains("--log-only"), "{starts:?}");

    // server.stop ends every guard of ours and forgets them.
    let out = s.core(&["server", "stop"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!state_file(&s).exists(), "server.stop leaves the state file");
    for port in [port_of(&a), port_of(&busy), port_of(&l)] {
        wait_until("the guard to end", || !answers(port));
    }
}

#[test]
fn a_guard_that_never_answers_is_stopped_and_reported() {
    let s = Session::new();
    fake_safeagents(&s);
    guard(&s, "block");
    let got = ensure_inside(&s, "mute", json!([["mute", "http://127.0.0.1:9/mute"]]));
    assert_eq!(error_of(&got["mute"]), "the guard did not answer");
    let calls = calls(&s);
    let started = calls.iter().position(|l| l.starts_with("start http://127.0.0.1:9/mute ")).unwrap();
    assert!(calls[started..].iter().any(|l| l.starts_with("stop ")), "an unhealthy guard is left running: {calls:?}");
    assert!(!state_file(&s).exists(), "an unhealthy guard is recorded");
}

#[test]
fn with_the_setting_off_safe_ensure_is_off_and_runs_nothing() {
    let s = Session::new();
    fake_safeagents(&s);
    for mode in [None, Some("off"), Some("Block"), Some("")] {
        if let Some(mode) = mode {
            guard(&s, mode);
        }
        let got = ensure_inside(&s, &format!("off-{}", mode.unwrap_or("none")), json!([["plain", PAIR]]));
        assert!(is_off(&got["plain"]), "{mode:?}: {}", got["plain"]);
    }
    assert_eq!(calls(&s), Vec::<String>::new(), "safeagents was run with the setting off");
    assert!(!state_file(&s).exists());
}
