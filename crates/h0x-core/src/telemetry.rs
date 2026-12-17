//! Agent usage telemetry: totals built from the OTLP/HTTP JSON logs an agent sends to HyperOx's own
//! receiver. Only `api_request` events count, and only the model, session, token counts and cost are
//! kept, keyed by terminal and agent. Identity (email, account, organization) and prompts are never read.

use crate::gate::write_unique;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const FILE: &str = "agent-usage.json";
/// Rows kept; past this the least recently updated one is dropped.
const MAX_ROWS: usize = 1000;

/// Summed usage of one key.
#[derive(Serialize, Deserialize, JsonSchema, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Usage {
    pub requests: u64,
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
}

/// Usage of one (terminal, agent, model, session).
#[derive(Serialize, Deserialize, JsonSchema, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct UsageRow {
    pub terminal: String,
    pub agent: String,
    pub model: String,
    pub session: String,
    pub usage: Usage,
}

/// Every row, least recently updated first.
#[derive(Serialize, Deserialize, JsonSchema, Default, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct AgentUsage {
    pub rows: Vec<UsageRow>,
}

static STATE: Mutex<AgentUsage> = Mutex::new(AgentUsage { rows: Vec::new() });
static PORT: OnceLock<u16> = OnceLock::new();

/// Whether `config.toml` at `config` turns telemetry on (only a real `true`).
pub fn telemetry_on(config: &Path) -> bool {
    crate::config::load(config).map(|c| c.telemetry == Some(true)).unwrap_or(false)
}

/// Remembers the port the receiver listens on (first call wins).
pub fn set_port(port: u16) {
    let _ = PORT.set(port);
}

/// The receiver's port, once it listens.
pub fn port() -> Option<u16> {
    PORT.get().copied()
}

/// A copy of the totals.
pub fn stats() -> AgentUsage {
    lock().clone()
}

/// Reads the totals saved in `state_dir` into the process state; a missing or broken file is empty.
pub fn load(state_dir: &Path) {
    *lock() = read(state_dir);
}

/// Writes the process totals to `state_dir`.
pub fn save(state_dir: &Path) {
    write(state_dir, &lock());
}

/// Adds the `api_request` records of an OTLP/HTTP JSON logs export to the process totals and returns
/// how many it counted. Malformed JSON is an error; a record it cannot read is skipped.
pub fn ingest_logs(body: &[u8]) -> Result<usize, String> {
    apply(&mut lock(), body)
}

fn lock() -> std::sync::MutexGuard<'static, AgentUsage> {
    STATE.lock().unwrap_or_else(|p| p.into_inner())
}

fn read(dir: &Path) -> AgentUsage {
    std::fs::read(dir.join(FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn write(dir: &Path, usage: &AgentUsage) {
    let _ = std::fs::create_dir_all(dir);
    let _ = write_unique(&dir.join(FILE), &serde_json::to_vec(usage).unwrap_or_default());
}

/// The value of attribute `key` in an OTLP attribute list.
fn attr<'a>(list: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    list?.as_array()?.iter().find(|a| a["key"] == key).map(|a| &a["value"])
}

fn text(v: Option<&Value>) -> String {
    v.and_then(|v| v["stringValue"].as_str()).unwrap_or_default().to_string()
}

/// A number of any OTLP flavour: int as a string or number, double, or a numeric string.
fn number(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    ["intValue", "doubleValue", "stringValue"].iter().find_map(|k| match &v[*k] {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })
}

fn count(v: Option<&Value>) -> u64 {
    // `as` saturates, and a negative or NaN value is 0.
    number(v).filter(|n| n.is_finite() && *n > 0.0).map_or(0, |n| n as u64)
}

fn apply(state: &mut AgentUsage, body: &[u8]) -> Result<usize, String> {
    let root: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let mut counted = 0;
    for resource in root["resourceLogs"].as_array().into_iter().flatten() {
        let res = resource["resource"].get("attributes");
        let terminal = text(attr(res, "h0x.terminal"));
        let agent = text(attr(res, "service.name"));
        let records = resource["scopeLogs"].as_array().into_iter().flatten();
        for rec in records.flat_map(|s| s["logRecords"].as_array().into_iter().flatten()) {
            let a = rec.get("attributes");
            if !matches!(text(attr(a, "event.name")).as_str(), "api_request" | "claude_code.api_request") {
                continue;
            }
            let cost = number(attr(a, "cost_usd")).filter(|c| c.is_finite() && *c > 0.0).unwrap_or(0.0);
            let add = Usage {
                requests: 1,
                cost_usd: cost,
                input_tokens: count(attr(a, "input_tokens")),
                output_tokens: count(attr(a, "output_tokens")),
                cache_read_tokens: count(attr(a, "cache_read_tokens")),
                cache_creation_tokens: count(attr(a, "cache_creation_tokens")),
            };
            let (model, session) = (text(attr(a, "model")), text(attr(a, "session.id")));
            book(state, UsageRow { terminal: terminal.clone(), agent: agent.clone(), model, session, usage: add });
            counted += 1;
        }
    }
    Ok(counted)
}

/// Adds `row` to its key's totals and makes that row the most recently updated.
fn book(state: &mut AgentUsage, row: UsageRow) {
    let same = |r: &UsageRow| {
        (&r.terminal, &r.agent, &r.model, &r.session) == (&row.terminal, &row.agent, &row.model, &row.session)
    };
    let mut kept = match state.rows.iter().position(same) {
        Some(i) => state.rows.remove(i),
        None => UsageRow { usage: Usage::default(), ..row.clone() },
    };
    let (u, add) = (&mut kept.usage, &row.usage);
    u.requests = u.requests.saturating_add(add.requests);
    u.cost_usd += add.cost_usd;
    u.input_tokens = u.input_tokens.saturating_add(add.input_tokens);
    u.output_tokens = u.output_tokens.saturating_add(add.output_tokens);
    u.cache_read_tokens = u.cache_read_tokens.saturating_add(add.cache_read_tokens);
    u.cache_creation_tokens = u.cache_creation_tokens.saturating_add(add.cache_creation_tokens);
    state.rows.push(kept);
    if state.rows.len() > MAX_ROWS {
        state.rows.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn s(k: &str, v: &str) -> Value {
        json!({"key": k, "value": {"stringValue": v}})
    }

    fn record(event: &str, extra: Vec<Value>) -> Value {
        let mut attributes = vec![s("event.name", event)];
        attributes.extend(extra);
        json!({"attributes": attributes})
    }

    fn api(model: &str, session: &str, cost: Value, tokens: u64) -> Value {
        record(
            "api_request",
            vec![
                s("model", model),
                s("session.id", session),
                json!({"key": "cost_usd", "value": cost}),
                json!({"key": "input_tokens", "value": {"intValue": tokens.to_string()}}),
                json!({"key": "output_tokens", "value": {"intValue": 7}}),
                json!({"key": "cache_read_tokens", "value": {"intValue": "5"}}),
                json!({"key": "cache_creation_tokens", "value": {"intValue": "3"}}),
                s("user.email", "who@example.com"),
            ],
        )
    }

    fn body(terminal: Option<&str>, records: Vec<Value>) -> Vec<u8> {
        let mut res = vec![s("service.name", "claude-code"), s("user.email", "who@example.com")];
        if let Some(t) = terminal {
            res.push(s("h0x.terminal", t));
        }
        let scope = json!({"logRecords": records});
        json!({"resourceLogs": [{"resource": {"attributes": res}, "scopeLogs": [scope]}]}).to_string().into_bytes()
    }

    fn dbl(c: f64) -> Value {
        json!({"doubleValue": c})
    }

    fn tmp() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("h0x-telemetry-{}", crate::platform::random_hex()))
    }

    #[test]
    fn one_request_is_counted_with_its_fields() {
        let mut st = AgentUsage::default();
        assert_eq!(apply(&mut st, &body(Some("t12"), vec![api("opus", "s1", dbl(0.25), 100)])), Ok(1));
        let row = &st.rows[0];
        assert_eq!((&*row.terminal, &*row.agent, &*row.model, &*row.session), ("t12", "claude-code", "opus", "s1"));
        let u = &row.usage;
        assert_eq!((u.requests, u.cost_usd), (1, 0.25));
        assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_creation_tokens), (100, 7, 5, 3));
    }

    #[test]
    fn two_requests_sum() {
        let mut st = AgentUsage::default();
        let b = body(
            Some("t1"),
            vec![api("opus", "s", dbl(0.5), 10), api("opus", "s", json!({"stringValue": "0.25"}), 20)],
        );
        assert_eq!(apply(&mut st, &b), Ok(2));
        assert_eq!(st.rows.len(), 1);
        let u = &st.rows[0].usage;
        assert_eq!((u.requests, u.cost_usd, u.input_tokens, u.output_tokens), (2, 0.75, 30, 14));
    }

    #[test]
    fn terminals_and_models_stay_apart() {
        let mut st = AgentUsage::default();
        apply(&mut st, &body(Some("t1"), vec![api("opus", "s", dbl(1.0), 1), api("haiku", "s", dbl(1.0), 1)])).unwrap();
        apply(&mut st, &body(Some("t2"), vec![api("opus", "s", dbl(1.0), 1)])).unwrap();
        assert_eq!(st.rows.len(), 3);
        assert!(st.rows.iter().all(|r| r.usage.requests == 1));
    }

    #[test]
    fn other_events_are_ignored() {
        let mut st = AgentUsage::default();
        let b =
            body(Some("t1"), vec![record("user_prompt", vec![s("prompt", "secret")]), record("tool_result", vec![])]);
        assert_eq!(apply(&mut st, &b), Ok(0));
        assert!(st.rows.is_empty());
        let b = body(Some("t1"), vec![json!({"attributes": []}), json!(5), record("claude_code.api_request", vec![])]);
        assert_eq!(apply(&mut st, &b), Ok(1));
    }

    #[test]
    fn bad_input() {
        let mut st = AgentUsage::default();
        assert!(apply(&mut st, b"{nope").is_err());
        assert!(apply(&mut st, b"").is_err());
        assert_eq!(apply(&mut st, b"{}"), Ok(0));
        assert_eq!(apply(&mut st, br#"{"resourceLogs": []}"#), Ok(0));
        assert_eq!(
            apply(&mut st, br#"{"resourceLogs": [7, {"scopeLogs": 3}, {"scopeLogs": [{"logRecords": "x"}]}]}"#),
            Ok(0)
        );
        assert!(st.rows.is_empty());
    }

    #[test]
    fn int_value_as_number_or_string() {
        let mut st = AgentUsage::default();
        let r = record(
            "api_request",
            vec![
                json!({"key": "input_tokens", "value": {"intValue": 12}}),
                json!({"key": "output_tokens", "value": {"intValue": "13"}}),
            ],
        );
        apply(&mut st, &body(Some("t"), vec![r])).unwrap();
        assert_eq!((st.rows[0].usage.input_tokens, st.rows[0].usage.output_tokens), (12, 13));
    }

    #[test]
    fn missing_terminal_is_empty() {
        let mut st = AgentUsage::default();
        apply(&mut st, &body(None, vec![api("m", "s", dbl(0.1), 1)])).unwrap();
        assert_eq!(st.rows[0].terminal, "");
    }

    #[test]
    fn bad_cost_is_ignored_but_the_request_counts() {
        let mut st = AgentUsage::default();
        let costs =
            [dbl(-1.0), json!({"stringValue": "NaN"}), json!({"stringValue": "abc"}), json!({"boolValue": true})];
        let records = costs.into_iter().map(|c| api("m", "s", c, 1)).collect();
        assert_eq!(apply(&mut st, &body(Some("t"), records)), Ok(4));
        assert_eq!((st.rows[0].usage.requests, st.rows[0].usage.cost_usd), (4, 0.0));
    }

    #[test]
    fn token_adds_saturate() {
        let mut st = AgentUsage::default();
        let big = json!({"intValue": u64::MAX.to_string()});
        let rec = || record("api_request", vec![json!({"key": "input_tokens", "value": big})]);
        apply(&mut st, &body(Some("t"), vec![rec(), rec()])).unwrap();
        assert_eq!(st.rows[0].usage.input_tokens, u64::MAX);
    }

    #[test]
    fn rows_are_capped_and_the_oldest_updated_goes() {
        let mut st = AgentUsage::default();
        let records = (0..MAX_ROWS).map(|i| api("m", &format!("s{i}"), dbl(0.0), 1)).collect();
        apply(&mut st, &body(Some("t"), records)).unwrap();
        apply(&mut st, &body(Some("t"), vec![api("m", "s0", dbl(0.0), 1)])).unwrap();
        apply(&mut st, &body(Some("t"), vec![api("m", "new", dbl(0.0), 1)])).unwrap();
        assert_eq!(st.rows.len(), MAX_ROWS);
        assert!(st.rows.iter().any(|r| r.session == "s0" && r.usage.requests == 2));
        assert!(st.rows.iter().all(|r| r.session != "s1"));
        assert_eq!(st.rows.last().unwrap().session, "new");
    }

    #[test]
    fn identity_is_never_stored() {
        let mut st = AgentUsage::default();
        apply(&mut st, &body(Some("t"), vec![api("m", "s", dbl(0.1), 1)])).unwrap();
        let json = serde_json::to_string(&st).unwrap();
        assert!(!json.contains("example.com") && !format!("{st:?}").contains("example.com"));
        let dir = tmp();
        write(&dir, &st);
        let file = std::fs::read_to_string(dir.join(FILE)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!file.contains("example.com") && !file.contains("who@"));
    }

    #[test]
    fn save_and_load_round_trip() {
        let mut st = AgentUsage::default();
        apply(&mut st, &body(Some("t"), vec![api("m", "s", dbl(0.5), 9)])).unwrap();
        let dir = tmp();
        write(&dir, &st);
        let back = read(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(back, st);
    }

    #[test]
    fn missing_or_broken_file_is_empty() {
        let dir = tmp();
        assert_eq!(read(&dir), AgentUsage::default());
        std::fs::create_dir_all(&dir).unwrap();
        for junk in [&b"not json"[..], b"[1,2]", b"{\"rows\": 5}", b""] {
            std::fs::write(dir.join(FILE), junk).unwrap();
            assert_eq!(read(&dir), AgentUsage::default());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn telemetry_is_off_unless_true() {
        let dir = tmp();
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");
        assert!(!telemetry_on(&cfg));
        for (text, on) in
            [("telemetry = true", true), ("telemetry = false", false), ("telemetry = \"true\"", false), ("", false)]
        {
            std::fs::write(&cfg, text).unwrap();
            assert_eq!(telemetry_on(&cfg), on, "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
