//! The RPC method `telemetry.stats`: what the agents in HyperOx terminals reported, read-only.
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};

fn scratch(name: &str) -> std::path::PathBuf {
    let base = if cfg!(unix) { "/var/tmp".into() } else { std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")) };
    let root = base.join(format!("h0x-tr-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// `h0x-core <args>` in an isolated home and session named `name`.
fn core_cmd(name: &str, args: &[&str]) -> Command {
    let root = scratch(name);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_h0x-core"));
    cmd.args(args)
        .env("H0X_CORE_SESSION", name)
        .env("H0X_CORE_SETTLE_MS", "0")
        .env("HOME", &root)
        .env("USERPROFILE", &root)
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("H0X_TERMINAL_ID")
        .env_remove("H0X_TERMINAL_SOCKET")
        .env_remove("H0X_CORE_SOCKET");
    cmd
}

struct Core(String);

impl Drop for Core {
    fn drop(&mut self) {
        let _ = core_cmd(&self.0, &["server", "stop"]).output();
        let _ = std::fs::remove_dir_all(scratch(&self.0));
    }
}

#[test]
fn a_fresh_core_has_no_rows() {
    let name = "ts-fresh";
    let _core = Core(name.into());
    let started = core_cmd(name, &["server", "start"]).output().unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "telemetry.stats", "params": {}}).to_string() + "\n";
    let mut child = core_cmd(name, &["connect"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(req.as_bytes()).unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line).unwrap();
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
    assert_eq!(reply["result"], json!({"rows": []}), "{reply}");
}

/// A saved totals file with identity and prompt keys mixed in, as a tampered or future file might have.
const SAVED: &str = r#"{"rows":[{"terminal":"t1","agent":"claude-code","model":"opus","session":"s1","email":"who@example.com","usage":{"requests":2,"cost_usd":0.5,"input_tokens":10,"output_tokens":4,"cache_read_tokens":0,"cache_creation_tokens":0,"prompt":"secret plan"}}],"organization.id":"org-9999","user.account_uuid":"acct-1234"}"#;

/// Starts session `name` with `config` and `SAVED` in its state folder, and returns the `telemetry.stats` reply.
fn stats_with_saved_file(name: &str, config: &str) -> (Value, String) {
    let root = scratch(name);
    let state = root.join("state").join("h0x-core").join(name);
    let config_dir = root.join("config").join("h0x-core");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(state.join("agent-usage.json"), SAVED).unwrap();
    std::fs::write(config_dir.join("config.toml"), config).unwrap();
    let started = core_cmd(name, &["server", "start"]).output().unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "telemetry.stats", "params": {}}).to_string() + "\n";
    let mut child = core_cmd(name, &["connect"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(req.as_bytes()).unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line).unwrap();
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
    let file = std::fs::read_to_string(state.join("agent-usage.json")).unwrap();
    (reply, file)
}

#[test]
fn with_telemetry_on_saved_totals_are_served_without_identity_keys() {
    let name = "ts-on";
    let _core = Core(name.into());
    let (reply, _) = stats_with_saved_file(name, "telemetry = true\n");
    let usage = json!({"requests": 2, "cost_usd": 0.5, "input_tokens": 10, "output_tokens": 4, "cache_read_tokens": 0, "cache_creation_tokens": 0});
    let row = json!({"terminal": "t1", "agent": "claude-code", "model": "opus", "session": "s1", "usage": usage});
    assert_eq!(reply["result"], json!({"rows": [row]}), "{reply}");
    let text = reply.to_string();
    for secret in ["example.com", "secret", "org-9999", "acct-1234", "email", "prompt"] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}

#[test]
fn with_telemetry_off_or_not_a_real_true_a_saved_file_is_neither_read_nor_touched() {
    for (name, config) in [("ts-off", "telemetry = false\n"), ("ts-str", "telemetry = \"true\"\n"), ("ts-none", "")] {
        let _core = Core(name.into());
        let (reply, file) = stats_with_saved_file(name, config);
        assert_eq!(reply["result"], json!({"rows": []}), "{config:?}: {reply}");
        assert_eq!(file, SAVED, "{config:?}");
    }
}

#[test]
fn the_schema_has_telemetry_stats_with_no_params_and_rows() {
    let schema = h0x_core::api::openrpc();
    let methods = schema["methods"].as_array().unwrap();
    let method = methods.iter().find(|m| m["name"] == "telemetry.stats").expect("telemetry.stats in the schema");
    assert_eq!(method["params"], json!([]));
    let reference = method["result"]["schema"]["$ref"].as_str().unwrap();
    let def = reference.strip_prefix("#/components/schemas/").unwrap();
    let props = schema["components"]["schemas"][def]["properties"].as_object().unwrap();
    assert_eq!(props.keys().collect::<Vec<_>>(), ["rows"]);
    assert_eq!(props["rows"]["type"], "array");
}
