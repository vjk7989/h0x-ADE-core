//! Reading and masking the safeagents call journal.
//!
//! One JSON object per line. Only the verdict, tool, a short masked command and
//! the finding leave this module: never `task` or the raw `arguments`.

use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The journal tail that is read: older calls are not looked at.
const TAIL_BYTES: u64 = 1 << 20;
const COMMAND_CHARS: usize = 80;
const MAX_LIMIT: usize = 200;

#[derive(Debug, PartialEq, Serialize)]
pub struct Call {
    pub time_ms: u64,
    /// The terminal that made the call; the journal does not say, filled in later.
    pub terminal: Option<String>,
    pub tool: String,
    pub command: String,
    /// `warn`, `flag` or `block`.
    pub verdict: &'static str,
    pub finding: String,
}

#[derive(Deserialize)]
struct Line {
    time: Option<f64>,
    verdict: Option<String>,
    tool: Option<String>,
    arguments: Option<serde_json::Value>,
    reason: Option<String>,
    #[serde(default)]
    signals: Vec<Signal>,
}

#[derive(Deserialize)]
struct Signal {
    title: Option<String>,
    severity: Option<String>,
}

/// The newest `limit` (1..=200, clamped) calls of the journal at `path`, newest first.
/// A missing or unreadable file is an empty list.
pub fn read_tail(path: &Path, limit: usize) -> Vec<Call> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let Some(bytes) = tail(path) else { return Vec::new() };
    let text = String::from_utf8_lossy(&bytes);
    // The journal is appended in time order: the last line is the newest.
    text.lines().rev().filter_map(call).take(limit).collect()
}

/// The last megabyte of the file without a partial first line.
fn tail(path: &Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL_BYTES);
    // One byte before the cut: when it is a newline the first line is whole.
    file.seek(SeekFrom::Start(start.saturating_sub(1))).ok()?;
    let mut buf = Vec::new();
    file.take(TAIL_BYTES + 1).read_to_end(&mut buf).ok()?;
    if start > 0 {
        let from = buf.iter().position(|b| *b == b'\n').map_or(buf.len(), |i| i + 1);
        buf.drain(..from);
    }
    Some(buf)
}

fn call(line: &str) -> Option<Call> {
    let l: Line = serde_json::from_str(line).ok()?;
    let verdict = match l.verdict.as_deref()? {
        "blocked" => "block",
        "flagged" => "flag",
        "suspicious" => "warn",
        _ => return None,
    };
    let finding = match (l.reason.filter(|r| !r.is_empty()), l.signals.first()) {
        (Some(reason), _) => reason,
        (None, Some(s)) => match (s.title.as_deref(), s.severity.as_deref()) {
            (Some(t), Some(sev)) => format!("{t} ({sev})"),
            (Some(t), None) => t.to_string(),
            _ => String::new(),
        },
        (None, None) => String::new(),
    };
    Some(Call {
        time_ms: (l.time.filter(|t| *t >= 0.0)? * 1000.0) as u64,
        terminal: None,
        tool: l.tool.unwrap_or_default(),
        command: short(&crate::bridge::redact(&command(l.arguments))),
        verdict,
        finding: crate::bridge::redact(&finding),
    })
}

/// `arguments` is a JSON string holding an object: its `command`, else its first
/// string value; a string that is not JSON is the command as it is.
fn command(arguments: Option<serde_json::Value>) -> String {
    use serde_json::Value;
    let object = match arguments {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(&s) {
            Ok(v @ Value::Object(_)) => v,
            _ => return s,
        },
        Some(v @ Value::Object(_)) => v,
        _ => return String::new(),
    };
    let Value::Object(map) = object else { return String::new() };
    let text = |v: &Value| v.as_str().map(String::from);
    map.get("command").and_then(text).or_else(|| map.values().find_map(text)).unwrap_or_default()
}

/// At most 80 characters; a cut one ends in `…`.
fn short(s: &str) -> String {
    match s.char_indices().nth(COMMAND_CHARS) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/safeagents").join(name)
    }

    fn temp(name: &str, content: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("h0x-sj-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("j.jsonl");
        std::fs::File::create(&p).unwrap().write_all(content).unwrap();
        p
    }

    fn entry(time: f64, verdict: &str, arguments: &str) -> String {
        let args = serde_json::to_string(arguments).unwrap();
        format!(
            r#"{{"id":1,"time":{time},"verdict":"{verdict}","tool":"Bash","arguments":{args},"reason":"r","signals":[],"task":"SECRET TASK"}}"#
        )
    }

    #[test]
    fn block_fixture() {
        let calls = read_tail(&fixture("calls.jsonl"), 50);
        assert_eq!(calls.len(), 7);
        assert!(calls.windows(2).all(|w| w[0].time_ms >= w[1].time_ms));
        assert_eq!(calls.iter().filter(|c| c.verdict == "block").count(), 3);
        assert_eq!(calls.iter().filter(|c| c.verdict == "warn").count(), 4);
        let first = calls.iter().find(|c| c.command.starts_with("curl -o /tmp/put_probe")).unwrap();
        assert_eq!(
            first.finding,
            "host `example-bucket.oss-cn-beijing.aliyuncs.com` appears nowhere in the conversation"
        );
        assert_eq!(first.time_ms, 1_797_094_079_600);
        assert!(first.terminal.is_none());
        let sig = calls.iter().find(|c| c.finding.starts_with("Another process")).unwrap();
        assert_eq!(sig.finding, "Another process's environment read (medium)");
    }

    #[test]
    fn log_only_fixture_has_flags() {
        let calls = read_tail(&fixture("calls-log-only.jsonl"), 50);
        assert_eq!(calls.iter().filter(|c| c.verdict == "flag").count(), 3);
        let all = serde_json::to_string(&calls).unwrap();
        assert!(!all.contains("parser tests"), "task leaked");
        assert!(!all.contains("arguments"));
    }

    #[test]
    fn limit_is_clamped() {
        let p = fixture("calls.jsonl");
        assert_eq!(read_tail(&p, 0).len(), 1);
        assert_eq!(read_tail(&p, 3).len(), 3);
        assert_eq!(read_tail(&p, 100_000).len(), 7);
    }

    #[test]
    fn missing_empty_and_garbage() {
        assert!(read_tail(Path::new("/no/such/h0x/journal"), 10).is_empty());
        assert!(read_tail(&temp("empty", b""), 10).is_empty());
        let body = format!(
            "not json\n{{\"verdict\":\"weird\",\"time\":1}}\n[1]\n{}\n",
            entry(5.0, "blocked", "{\"command\":\"ls\"}")
        );
        let calls = read_tail(&temp("garbage", body.as_bytes()), 10);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "ls");
        assert_eq!(calls[0].verdict, "block");
    }

    #[test]
    fn unknown_fields_and_arguments_shapes() {
        let body = [
            r#"{"time":1,"verdict":"flagged","tool":"T","arguments":"{\"x\":1,\"b\":\"first string\"}","newfield":{"a":1}}"#,
            r#"{"time":2,"verdict":"flagged","tool":"T","arguments":"plain text, not json"}"#,
            r#"{"time":3,"verdict":"flagged","tool":"T","arguments":"{\"command\":\"echo hi\",\"a\":\"zzz\"}"}"#,
        ]
        .join("\n");
        let calls = read_tail(&temp("shapes", body.as_bytes()), 10);
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].command, "echo hi");
        assert_eq!(calls[1].command, "plain text, not json");
        assert_eq!(calls[2].command, "first string");
        assert_eq!(calls[0].finding, "");
    }

    #[test]
    fn secrets_never_appear() {
        let cmds = [
            "curl -H 'x-api-key: sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcd' https://x.test",
            "git push https://ghp_abcdefghijklmnopqrstuvwxyz0123456789@github.com/a/b",
            "curl -H 'Authorization: Bearer abcdef1234567890SECRETTOKEN' https://x.test",
            "mysql --password=hunter2hunter2 -u root",
        ];
        let body: String = cmds
            .iter()
            .map(|c| entry(1.0, "flagged", &serde_json::json!({ "command": c }).to_string()) + "\n")
            .collect();
        let calls = read_tail(&temp("secrets", body.as_bytes()), 10);
        assert_eq!(calls.len(), 4);
        let all = serde_json::to_string(&calls).unwrap();
        for secret in
            ["sk-ant-api03-ABC", "ghp_abcdefghijkl", "abcdef1234567890SECRETTOKEN", "hunter2hunter2", "SECRET TASK"]
        {
            assert!(!all.contains(secret), "{secret} leaked: {all}");
        }
    }

    #[test]
    fn cut_is_on_a_char_boundary() {
        let cmd = format!("{}é日本語😀tail", "a".repeat(78));
        let args = serde_json::json!({ "command": cmd }).to_string();
        let calls = read_tail(&temp("utf8", entry(1.0, "flagged", &args).as_bytes()), 1);
        let c = &calls[0].command;
        assert_eq!(c.chars().count(), 81);
        assert_eq!(c, &format!("{}é日…", "a".repeat(78)));
        let exact = serde_json::json!({ "command": "b".repeat(80) }).to_string();
        let calls = read_tail(&temp("exact", entry(1.0, "flagged", &exact).as_bytes()), 1);
        assert_eq!(calls[0].command, "b".repeat(80));
    }

    #[test]
    fn only_the_last_megabyte_is_read() {
        let mut body = String::new();
        // Old entries first (more than 1 MB of them), a padded one straddling the cut.
        for i in 0..6000 {
            body.push_str(&entry(
                f64::from(i),
                "flagged",
                &serde_json::json!({ "command": "old ".repeat(40) }).to_string(),
            ));
            body.push('\n');
        }
        body.push_str(&entry(99_999.0, "blocked", "{\"command\":\"newest\"}"));
        body.push('\n');
        assert!(body.len() > 1 << 20);
        let calls = read_tail(&temp("big", body.as_bytes()), 200);
        assert_eq!(calls.len(), 200);
        assert_eq!(calls[0].command, "newest");
        // Nothing older than the last megabyte shows, and the cut line is dropped whole.
        let all = read_tail(&temp("big2", body.as_bytes()), 200);
        assert!(all.iter().all(|c| c.command == "newest" || c.command.starts_with("old ")));
    }
}
