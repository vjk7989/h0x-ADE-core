//! Reading and masking the safeagents call journal.
//!
//! One JSON object per line. Only the verdict, tool, a short masked command and
//! the finding leave this module as calls: never `task` or the raw `arguments`.
//! `mask_line` takes the secrets out of a line of the file itself.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, Read, Seek, SeekFrom};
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
    pub subject: Subject,
}

/// What a call touched, derived from the tool and its arguments only.
#[derive(Debug, PartialEq, Serialize)]
pub struct Subject {
    /// `mcp`, `skill`, `program`, `package`, `host` or `tool`.
    pub kind: &'static str,
    pub name: String,
}

/// Verdict totals over a whole journal.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Counts {
    pub block: u64,
    pub flag: u64,
    pub warn: u64,
}

#[derive(Deserialize)]
struct Line {
    time: Option<f64>,
    verdict: Option<String>,
    tool: Option<String>,
    arguments: Option<serde_json::Value>,
    reason: Option<String>,
    /// Read leniently: any other shape than a list of objects only loses the finding.
    signals: Option<serde_json::Value>,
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
    let finding = match l.reason.filter(|r| !r.is_empty()) {
        Some(reason) => reason,
        None => first_signal(l.signals.as_ref()),
    };
    let tool = l.tool.unwrap_or_default();
    let args = arguments_object(l.arguments.as_ref());
    let subject = subject(&tool, &args);
    Some(Call {
        time_ms: (l.time.filter(|t| *t >= 0.0)? * 1000.0) as u64,
        terminal: None,
        tool: clean(&tool),
        command: short(&clean(&command(l.arguments))),
        verdict,
        finding: clean(&finding),
        subject,
    })
}

/// One journal line as the attribution reads it: when, which tool, the call's arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub time_ms: u64,
    /// The tool as the agent named it.
    pub tool: String,
    /// The tool as `Call::tool` shows it: the key the two are joined on.
    pub shown: String,
    pub blocked: bool,
    pub input: serde_json::Value,
}

/// A journal line that is a call with a verdict worth showing (the same lines `read_tail` shows).
pub fn entry(line: &str) -> Option<Entry> {
    let l: Line = serde_json::from_str(line).ok()?;
    let blocked = match l.verdict.as_deref()? {
        "blocked" => true,
        "flagged" | "suspicious" => false,
        _ => return None,
    };
    let tool = l.tool.unwrap_or_default();
    Some(Entry {
        time_ms: (l.time.filter(|t| *t >= 0.0)? * 1000.0) as u64,
        shown: clean(&tool),
        input: arguments_object(l.arguments.as_ref()),
        blocked,
        tool,
    })
}

/// Verdict totals over the whole file, streamed line by line. Missing file: all 0.
pub fn count(path: &Path) -> Counts {
    #[derive(Deserialize)]
    struct V {
        verdict: Option<String>,
    }
    let mut counts = Counts::default();
    let Ok(file) = std::fs::File::open(path) else { return counts };
    let mut reader = std::io::BufReader::new(file);
    let mut line = Vec::new();
    while matches!(reader.read_until(b'\n', &mut line), Ok(n) if n > 0) {
        if let Ok(V { verdict: Some(v) }) = serde_json::from_slice(&line) {
            match v.as_str() {
                "blocked" => counts.block += 1,
                "flagged" => counts.flag += 1,
                "suspicious" => counts.warn += 1,
                _ => {}
            }
        }
        line.clear();
    }
    counts
}

/// How many strings holding JSON objects, one inside another, are looked into.
const MAX_DEPTH: usize = 4;

/// Where in the line one byte of a decoded text was written: all of its character or escape.
type Span = (usize, usize);

/// `line` with its secrets overwritten by `*`, byte for byte as long. A line of JSON is read value by
/// value, so only strings change (whole escapes, so they stay valid) and numbers under a secret name
/// (digits to `1`); never a key, nor the call's own `id`, `time`, `verdict` and `tool`.
/// A line that is not JSON gets `redact`'s cuts as it stands, unless that would make it JSON.
/// A line that is not UTF-8 comes back as it is.
pub(crate) fn mask_line(line: &[u8]) -> Vec<u8> {
    let mut out = line.to_vec();
    let Ok(text) = std::str::from_utf8(line) else { return out };
    let at: Vec<Span> = (0..line.len()).map(|i| (i, i + 1)).collect();
    if is_json(text) {
        mask_json(text, &at, 0, &mut out);
    } else {
        mask_cuts(text, &at, &mut out);
        if std::str::from_utf8(&out).is_ok_and(is_json) {
            return line.to_vec();
        }
    }
    out
}

fn is_json(text: &str) -> bool {
    serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok()
}

/// Mask the values of `doc`, which is valid JSON and `depth` strings deep in the line.
fn mask_json(doc: &str, at: &[Span], depth: usize, out: &mut [u8]) {
    let b = doc.as_bytes();
    // For each open object or list, of the value at hand: is its name secret, is it to be kept.
    let mut open: Vec<(bool, bool)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let (secret, kept) = open.last().copied().unwrap_or_default();
        match b[i] {
            b'{' => open.push((false, false)),
            // What is in a list goes by the list's name.
            b'[' => open.push((secret, kept)),
            b'}' | b']' => {
                open.pop();
            }
            b'"' => {
                let mut end = i + 1;
                while b[end] != b'"' {
                    end += if b[end] == b'\\' { 2 } else { 1 };
                }
                let is_key = b[end + 1..].iter().find(|c| !c.is_ascii_whitespace()) == Some(&b':');
                if is_key || !kept {
                    let (text, spans) = decode(&doc[i + 1..end], &at[i + 1..end]);
                    if is_key {
                        let own = depth == 0 && open.len() == 1;
                        let kept = own && matches!(text.as_str(), "id" | "time" | "verdict" | "tool");
                        if let Some(slot) = open.last_mut() {
                            *slot = (names_secret(&text), kept);
                        }
                    } else if secret {
                        cover(&spans, out);
                    } else if depth < MAX_DEPTH && text.trim_start().starts_with('{') && is_json(&text) {
                        mask_json(&text, &spans, depth + 1, out);
                    } else {
                        mask_text(&text, &spans, out);
                    }
                }
                i = end;
            }
            b'-' | b'0'..=b'9' => {
                let end = i + b[i..].iter().take_while(|c| b"+-.eE0123456789".contains(c)).count();
                let ones: String = doc[i..end].chars().map(|c| if c.is_ascii_digit() { '1' } else { c }).collect();
                if secret && !kept && serde_json::from_str::<serde_json::Number>(&ones).is_ok() {
                    for (_, &(from, to)) in b[i..end].iter().zip(&at[i..end]).filter(|(c, _)| c.is_ascii_digit()) {
                        out[from..to].fill(b'1');
                    }
                }
                i = end - 1;
            }
            _ => {}
        }
        i += 1;
    }
}

/// Whether `redact` cuts the value of a pair with this key.
fn names_secret(key: &str) -> bool {
    let pair = format!("\"{key}\": \"x\"");
    crate::bridge::cuts(&pair).iter().any(|&(_, end)| end == pair.len() - 1)
}

/// Mask what `redact` cuts in a plain text, as it stands and as a program that takes its escapes
/// would read it (`printf 'a\nsk-...'`).
fn mask_text(text: &str, at: &[Span], out: &mut [u8]) {
    mask_cuts(text, at, out);
    if text.contains('\\') {
        let (read, spans) = decode(text, at);
        mask_cuts(&read, &spans, out);
    }
}

fn mask_cuts(text: &str, at: &[Span], out: &mut [u8]) {
    for (from, to) in crate::bridge::cuts(text) {
        cover(&at[from..to], out);
    }
}

fn cover(spans: &[Span], out: &mut [u8]) {
    for &(from, to) in spans {
        out[from..to].fill(b'*');
    }
}

/// The text a JSON string's content stands for, and for each of its bytes where the line has it.
/// A backslash that starts no JSON escape stands for itself.
fn decode(raw: &str, at: &[Span]) -> (String, Vec<Span>) {
    let (mut text, mut spans) = (String::with_capacity(raw.len()), Vec::with_capacity(raw.len()));
    let mut i = 0;
    while let Some(first) = raw[i..].chars().next() {
        let (c, len) =
            if first == '\\' { escape(&raw.as_bytes()[i..]) } else { None }.unwrap_or((first, first.len_utf8()));
        text.push(c);
        spans.resize(text.len(), (at[i].0, at[i + len - 1].1));
        i += len;
    }
    (text, spans)
}

/// The character of the escape `b` starts with, and its length; a surrogate pair is one.
fn escape(b: &[u8]) -> Option<(char, usize)> {
    let c = match *b.get(1)? {
        c @ (b'"' | b'\\' | b'/') => char::from(c),
        b'b' => '\u{8}',
        b'f' => '\u{c}',
        b'n' => '\n',
        b'r' => '\r',
        b't' => '\t',
        b'u' => {
            let hex = |from: usize| {
                let digits = b.get(from..from + 4).filter(|d| d.iter().all(u8::is_ascii_hexdigit))?;
                u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
            };
            let unit = hex(2)?;
            let low = hex(8).filter(|low| {
                (0xd800..0xdc00).contains(&unit) && b[6..].starts_with(b"\\u") && (0xdc00..0xe000).contains(low)
            });
            return Some(match low {
                Some(low) => (char::from_u32(0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00))?, 12),
                None => (char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER), 6),
            });
        }
        _ => return None,
    };
    Some((c, 2))
}

const NAME_CHARS: usize = 64;

/// The arguments as a JSON object; a string that is not JSON is `{"command": <it>}`.
fn arguments_object(arguments: Option<&serde_json::Value>) -> serde_json::Value {
    use serde_json::Value;
    match arguments {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(v @ Value::Object(_)) => v,
            _ => serde_json::json!({ "command": s }),
        },
        Some(v @ Value::Object(_)) => v.clone(),
        _ => Value::Null,
    }
}

fn subject(tool: &str, args: &serde_json::Value) -> Subject {
    let text = |k: &str| args.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
    let (kind, name) = if let Some(server) =
        tool.strip_prefix("mcp__").and_then(|r| r.split("__").next()).filter(|s| !s.is_empty())
    {
        ("mcp", server.to_string())
    } else if let Some(skill) =
        Some(tool).filter(|t| t.eq_ignore_ascii_case("skill")).and_then(|_| text("skill").or_else(|| text("command")))
    {
        ("skill", skill.to_string())
    } else if let Some((kind, name)) = Some(tool)
        .filter(|t| t.eq_ignore_ascii_case("bash") || t.eq_ignore_ascii_case("powershell"))
        .and_then(|_| text("command"))
        .and_then(shell_subject)
    {
        (kind, name)
    } else if let Some(host) = text("url").and_then(host_of) {
        ("host", host)
    } else {
        ("tool", tool.to_string())
    };
    Subject { kind, name: clean(&name).chars().take(NAME_CHARS).collect() }
}

/// `package` for an installer command, else `program`; None for an empty command.
fn shell_subject(command: &str) -> Option<(&'static str, String)> {
    let tokens = shell_tokens(command);
    let mut tokens = tokens.iter().map(String::as_str);
    let mut first = None;
    let (mut wrapper, mut sudo, mut skip_value) = (false, false, false);
    for t in tokens.by_ref() {
        let lower = t.to_ascii_lowercase();
        let is_assign = t.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | ':'))
        });
        if t == ";" {
            (wrapper, sudo, skip_value) = (false, false, false);
        } else if std::mem::take(&mut skip_value) {
            // the value of a sudo flag
        } else if is_assign || matches!(lower.as_str(), "sudo" | "env" | "time") {
            wrapper = true;
            sudo |= lower == "sudo";
        } else if wrapper && t.starts_with('-') {
            skip_value = sudo && matches!(t, "-u" | "-g" | "-C" | "-h" | "-p" | "-U");
        } else if first.is_none() && matches!(t, "&" | ".") {
            // a PowerShell call operator
        } else {
            first = Some(t);
            break;
        }
    }
    let first = first.filter(|t| !t.contains('='))?;
    let program = base_name(first);
    let rest: Vec<&str> = tokens.collect();
    let lower = program.to_ascii_lowercase();
    let (args, pip): (&[&str], bool) = match (lower.as_str(), rest.as_slice()) {
        ("npx" | "uvx", r) => (r, false),
        ("pip" | "pip3", ["install", r @ ..]) => (r, true),
        ("gem" | "go" | "cargo", ["install", r @ ..]) => (r, false),
        ("npm" | "pnpm" | "yarn", ["add" | "i" | "install", r @ ..]) => (r, false),
        ("uv", ["pip", "install", r @ ..]) => (r, true),
        ("uv", ["add", r @ ..]) => (r, false),
        _ => return Some(("program", program)),
    };
    let mut args = args.iter();
    while let Some(a) = args.next() {
        if pip
            && matches!(
                *a,
                "-r" | "--requirement"
                    | "-c"
                    | "--constraint"
                    | "-i"
                    | "--index-url"
                    | "--extra-index-url"
                    | "-f"
                    | "--find-links"
            )
        {
            args.next();
        } else if !a.starts_with('-') && !a.is_empty() {
            return Some(("package", (*a).to_string()));
        }
    }
    Some(("program", program))
}

/// Split on whitespace outside quotes; a `"…"` or `'…'` span (also inside a token) stays whole and its
/// quotes go. A `;` outside quotes is a token of its own. At most 64 tokens.
fn shell_tokens(command: &str) -> Vec<String> {
    let (mut tokens, mut cur) = (Vec::new(), String::new());
    let (mut quote, mut open) = (None, false);
    for c in command.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => (quote, open) = (Some(c), true),
            (None, c) if c.is_whitespace() || c == ';' => {
                if open || !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                    open = false;
                }
                if c == ';' {
                    tokens.push(";".into());
                }
            }
            (None, c) => cur.push(c),
        }
        if tokens.len() >= 64 {
            return tokens;
        }
    }
    if open || !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// The last path part (either separator) without a `.exe`, case kept.
fn base_name(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.len().checked_sub(4).filter(|i| name.is_char_boundary(*i)) {
        Some(i) if name[i..].eq_ignore_ascii_case(".exe") => name[..i].to_string(),
        _ => name.to_string(),
    }
}

/// The host of a URL: no scheme, userinfo, port, path, query or fragment.
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = if host.starts_with('[') {
        host.split_once(']').map_or(host, |(h, _)| &host[..=h.len()])
    } else {
        host.split(':').next()?
    };
    (!host.is_empty()).then(|| host.to_string())
}

/// `title (severity)` of the first signal, when it is an object with a string title.
fn first_signal(signals: Option<&serde_json::Value>) -> String {
    let Some(signal) = signals.and_then(|v| v.as_array()).and_then(|a| a.first()) else { return String::new() };
    let text = |k: &str| signal.get(k).and_then(|v| v.as_str());
    match (text("title"), text("severity")) {
        (Some(t), Some(sev)) => format!("{t} ({sev})"),
        (Some(t), None) => t.to_string(),
        _ => String::new(),
    }
}

/// What shows of a call's arguments: the first present string of these keys, never
/// another one (a `content` would show file contents).
const SHOWN_KEYS: [&str; 6] = ["command", "file_path", "path", "url", "pattern", "query"];

/// `arguments` is a JSON string holding an object: one of `SHOWN_KEYS`, else
/// nothing; a string that is not JSON is the command as it is.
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
    SHOWN_KEYS.iter().find_map(|k| object.get(k).and_then(Value::as_str)).unwrap_or_default().to_string()
}

/// One cleaner for everything shown: no control or format characters, no URL secrets, keys redacted.
fn clean(s: &str) -> String {
    crate::safeagents::one_line(s)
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
        assert_eq!(calls[2].command, "");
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

    /// A blocked entry padded with an unknown field to exactly `bytes` bytes, its newline included.
    fn padded(time: f64, command: &str, bytes: usize) -> String {
        let mk = |pad: &str| {
            format!(
                r#"{{"time":{time},"verdict":"blocked","tool":"Bash","arguments":"{{\"command\":\"{command}\"}}","pad":"{pad}"}}"#
            ) + "\n"
        };
        let line = mk("p".repeat(bytes - mk("").len()).as_str());
        assert_eq!(line.len(), bytes);
        line
    }

    #[test]
    fn crlf_lines_are_read() {
        let body = format!(
            "{}\r\n{}\r\n",
            entry(1.0, "flagged", "{\"command\":\"first\"}"),
            entry(2.0, "blocked", "{\"command\":\"second\"}")
        );
        let calls = read_tail(&temp("crlf", body.as_bytes()), 10);
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].command.as_str(), calls[0].verdict), ("second", "block"));
        assert_eq!((calls[1].command.as_str(), calls[1].verdict), ("first", "flag"));
        assert!(calls.iter().all(|c| !c.command.contains('\r') && !c.finding.contains('\r') && !c.tool.contains('\r')));
    }

    #[test]
    fn blank_and_whitespace_lines_are_skipped() {
        let body = format!("\n   \n\t\r\n{}\n\n", entry(3.0, "suspicious", "{\"command\":\"pwd\"}"));
        let calls = read_tail(&temp("blank", body.as_bytes()), 10);
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].command.as_str(), calls[0].verdict), ("pwd", "warn"));
    }

    #[test]
    fn a_folder_is_an_empty_journal() {
        let dir = temp("folder", b"").parent().unwrap().to_path_buf();
        assert!(read_tail(&dir, 10).is_empty());
    }

    #[test]
    fn a_newest_line_of_exactly_one_megabyte_is_kept() {
        let mb = 1usize << 20;
        // The whole file is the one line.
        let calls = read_tail(&temp("mb-alone", padded(1.0, "alone", mb).as_bytes()), 10);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "alone");
        // An older line before it: the cut falls right after the older line's newline.
        let body = entry(0.0, "flagged", "{\"command\":\"older\"}") + "\n" + &padded(9.0, "whole", mb);
        let calls = read_tail(&temp("mb-exact", body.as_bytes()), 10);
        assert_eq!(calls.len(), 1, "only the whole newest line fits in the megabyte");
        assert_eq!(calls[0].command, "whole");
        assert_eq!(calls[0].time_ms, 9_000);
    }

    #[test]
    fn a_line_one_byte_over_one_megabyte_is_dropped() {
        let mb = 1usize << 20;
        let body = entry(0.0, "flagged", "{\"command\":\"older\"}") + "\n" + &padded(9.0, "cut", mb + 1);
        assert!(read_tail(&temp("mb-over", body.as_bytes()), 10).is_empty());
        // One byte under: kept, the older line is cut and dropped.
        let body = entry(0.0, "flagged", "{\"command\":\"older\"}") + "\n" + &padded(9.0, "under", mb - 1);
        let calls = read_tail(&temp("mb-under", body.as_bytes()), 10);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].command, "under");
    }

    #[test]
    fn a_cut_inside_a_multibyte_char_drops_only_that_line() {
        let mb = 1usize << 20;
        let newer: String = (0..3).map(|i| entry(f64::from(i), "flagged", "{\"command\":\"kept\"}") + "\n").collect();
        // An old line of 3-byte chars; ASCII after it moves the cut until it lands inside a char.
        for tail_len in 0..3 {
            let body = format!("{}{}\n{newer}", "日".repeat(mb / 3), "a".repeat(tail_len));
            let cut = body.len() - mb;
            if body.as_bytes()[cut] & 0xC0 != 0x80 {
                continue;
            }
            let calls = read_tail(&temp("mbchar", body.as_bytes()), 10);
            assert_eq!(calls.len(), 3);
            assert!(calls.iter().all(|c| c.command == "kept" && !c.command.contains('\u{FFFD}')));
            return;
        }
        panic!("no cut landed inside a char");
    }

    #[test]
    fn time_as_int_float_string_missing() {
        let body = [
            r#"{"time":1700000000,"verdict":"flagged","tool":"int"}"#,
            r#"{"time":1700000000.25,"verdict":"flagged","tool":"float"}"#,
            r#"{"time":"1700000000","verdict":"flagged","tool":"string"}"#,
            r#"{"verdict":"flagged","tool":"missing"}"#,
            r#"{"time":null,"verdict":"flagged","tool":"null"}"#,
            r#"{"time":-1,"verdict":"flagged","tool":"negative"}"#,
        ]
        .join("\n");
        let calls = read_tail(&temp("time", body.as_bytes()), 10);
        let tools: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
        // A call without a usable time is skipped, never shown with a made-up time.
        assert_eq!(tools, ["float", "int"]);
        assert_eq!(calls[0].time_ms, 1_700_000_000_250);
        assert_eq!(calls[1].time_ms, 1_700_000_000_000);
    }

    #[test]
    fn newest_first_is_file_order() {
        // The journal is appended: the last line is the newest even with a smaller time.
        let body = [
            entry(5.0, "flagged", "{\"command\":\"earlier line\"}"),
            entry(1.0, "flagged", "{\"command\":\"later line\"}"),
        ]
        .join("\n");
        let calls = read_tail(&temp("order", body.as_bytes()), 10);
        assert_eq!(calls[0].command, "later line");
        assert_eq!(calls[1].command, "earlier line");
    }

    #[test]
    fn unknown_verdicts_are_skipped() {
        let body = [
            r#"{"time":1,"verdict":"Blocked","tool":"T"}"#,
            r#"{"time":1,"verdict":"BLOCKED","tool":"T"}"#,
            r#"{"time":1,"verdict":"passed","tool":"T"}"#,
            r#"{"time":1,"verdict":"","tool":"T"}"#,
            r#"{"time":1,"verdict":null,"tool":"T"}"#,
            r#"{"time":1,"verdict":3,"tool":"T"}"#,
            r#"{"time":1,"tool":"T"}"#,
            r#"{"time":1,"verdict":" blocked","tool":"T"}"#,
            r#"{"time":2,"verdict":"suspicious","tool":"ok"}"#,
        ]
        .join("\n");
        let calls = read_tail(&temp("verdicts", body.as_bytes()), 10);
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].tool.as_str(), calls[0].verdict), ("ok", "warn"));
    }

    #[test]
    fn signals_null_keeps_the_call() {
        let body = r#"{"time":1,"verdict":"blocked","tool":"A","reason":"why a","signals":null}"#;
        let calls = read_tail(&temp("sig-null", body.as_bytes()), 10);
        assert_eq!(calls.len(), 1, "a blocked call vanished because `signals` was null");
        assert_eq!(calls[0].finding, "why a");
    }

    #[test]
    fn signals_not_a_list_keeps_the_call() {
        let body = [
            r#"{"time":1,"verdict":"blocked","tool":"B","reason":"why b","signals":{"title":"t"}}"#,
            r#"{"time":2,"verdict":"blocked","tool":"C","reason":"why c","signals":"oops"}"#,
            r#"{"time":3,"verdict":"blocked","tool":"D","reason":"why d","signals":[1,"x"]}"#,
        ]
        .join("\n");
        let calls = read_tail(&temp("sig-shape", body.as_bytes()), 10);
        let findings: Vec<&str> = calls.iter().map(|c| c.finding.as_str()).collect();
        assert_eq!(findings, ["why d", "why c", "why b"], "blocked calls vanished because of their `signals` shape");
    }

    #[test]
    fn reason_empty_or_null_falls_back_to_the_first_signal() {
        let body = [
            r#"{"time":1,"verdict":"flagged","tool":"T","reason":"","signals":[{"id":"x","severity":"high","title":"Empty reason"}]}"#,
            r#"{"time":2,"verdict":"flagged","tool":"T","reason":null,"signals":[{"severity":"low","title":"Null reason"}]}"#,
            r#"{"time":3,"verdict":"flagged","tool":"T","signals":[{"title":"No severity"},{"title":"second","severity":"high"}]}"#,
            r#"{"time":4,"verdict":"flagged","tool":"T","reason":null,"signals":[]}"#,
            r#"{"time":5,"verdict":"flagged","tool":"T","signals":[{"severity":"high"}]}"#,
            r#"{"time":6,"verdict":"flagged","tool":"T","reason":"own reason","signals":[{"severity":"high","title":"ignored"}]}"#,
        ]
        .join("\n");
        let calls = read_tail(&temp("reason", body.as_bytes()), 10);
        let findings: Vec<&str> = calls.iter().map(|c| c.finding.as_str()).collect();
        assert_eq!(findings, ["own reason", "", "", "No severity", "Null reason (low)", "Empty reason (high)"]);
    }

    #[test]
    fn arguments_shapes_beyond_a_json_string() {
        let body = [
            r#"{"time":1,"verdict":"flagged","tool":"obj","arguments":{"command":"ls -la"}}"#,
            r#"{"time":2,"verdict":"flagged","tool":"arr","arguments":["rm","-rf","/"]}"#,
            r#"{"time":3,"verdict":"flagged","tool":"null","arguments":null}"#,
            r#"{"time":4,"verdict":"flagged","tool":"num","arguments":42}"#,
            r#"{"time":5,"verdict":"flagged","tool":"nocmd","arguments":"{\"command\":[\"ls\"],\"path\":\"/etc\"}"}"#,
            r#"{"time":6,"verdict":"flagged","tool":"strarr","arguments":"[\"a\",\"b\"]"}"#,
            r#"{"time":7,"verdict":"flagged","tool":"empty","arguments":""}"#,
            r#"{"time":8,"verdict":"flagged","tool":"missing"}"#,
            r#"{"time":9,"verdict":"flagged","tool":"emptyobj","arguments":"{}"}"#,
        ]
        .join("\n");
        let calls = read_tail(&temp("argshapes", body.as_bytes()), 20);
        let got: Vec<(&str, &str)> = calls.iter().map(|c| (c.tool.as_str(), c.command.as_str())).collect();
        assert_eq!(
            got,
            [
                ("emptyobj", ""),
                ("missing", ""),
                ("empty", ""),
                ("strarr", r#"["a","b"]"#),
                ("nocmd", "/etc"),
                ("num", ""),
                ("null", ""),
                ("arr", ""),
                ("obj", "ls -la"),
            ]
        );
    }

    #[test]
    fn only_listed_keys_show_never_file_contents() {
        // No `command`: a listed key shows, `content` never does; unknown keys only show nothing.
        let body = r#"{"time":1,"verdict":"flagged","tool":"Write","arguments":"{\"path\":\"/etc/hosts\",\"content\":\"127.0.0.1 x\"}"}"#;
        let calls = read_tail(&temp("firststr", body.as_bytes()), 1);
        assert_eq!(calls[0].command, "/etc/hosts");
        let body = r#"{"time":1,"verdict":"flagged","tool":"Write","arguments":"{\"content\":\"secret text\",\"zzz\":\"x\"}"}"#;
        assert_eq!(read_tail(&temp("firststr2", body.as_bytes()), 1)[0].command, "");
    }

    #[test]
    fn deeply_nested_arguments_do_not_panic() {
        let nest = |n: usize| format!("{}\"x\"{}", "{\"a\":".repeat(n), "}".repeat(n));
        let as_string = |n: usize| serde_json::to_string(&nest(n)).unwrap();
        let body = [
            format!(r#"{{"time":1,"verdict":"flagged","tool":"obj50","arguments":{}}}"#, nest(50)),
            format!(r#"{{"time":2,"verdict":"flagged","tool":"obj300","arguments":{}}}"#, nest(300)),
            format!(r#"{{"time":3,"verdict":"flagged","tool":"str300","arguments":{}}}"#, as_string(300)),
            format!(r#"{{"time":4,"verdict":"flagged","tool":"str50","arguments":{}}}"#, as_string(50)),
        ]
        .join("\n");
        let calls = read_tail(&temp("deep", body.as_bytes()), 10);
        let tools: Vec<&str> = calls.iter().map(|c| c.tool.as_str()).collect();
        // A line nested past serde_json's depth limit is bad JSON and skipped.
        assert_eq!(tools, ["str50", "str300", "obj50"]);
        assert_eq!(calls[0].command, "");
        assert_eq!(calls[2].command, "");
        // An arguments string too deep to parse is "not JSON": shown as it is, but still cut.
        assert!(calls[1].command.chars().count() <= COMMAND_CHARS + 1);
        assert!(calls[1].command.ends_with('…'));
    }

    #[test]
    fn a_secret_across_the_cut_never_shows_its_start() {
        let secrets = [
            "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcd",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "--password=hunter2hunter2",
        ];
        for secret in secrets {
            for at in [60, 70, 75, 78, 79, 80, 81] {
                let cmd = format!("{} {secret} tail", "x".repeat(at - 1));
                let args = serde_json::json!({ "command": cmd }).to_string();
                let calls = read_tail(&temp(&format!("cut{at}"), entry(1.0, "flagged", &args).as_bytes()), 1);
                let c = &calls[0].command;
                assert!(c.chars().count() <= COMMAND_CHARS + 1, "{c}");
                for start in ["sk-", "ghp_", "hunter2", "ABCDEF", "abcdefgh"] {
                    assert!(!c.contains(start), "secret start {start:?} leaked at {at}: {c}");
                }
            }
        }
    }

    #[test]
    fn secrets_in_the_finding_are_redacted() {
        let body = [
            r#"{"time":1,"verdict":"blocked","tool":"T","reason":"sent Authorization: Bearer abcdef1234567890SECRETTOKEN to host"}"#,
            r#"{"time":2,"verdict":"blocked","tool":"T","reason":null,"signals":[{"severity":"high","title":"leaked ghp_abcdefghijklmnopqrstuvwxyz0123456789"}]}"#,
            r#"{"time":3,"verdict":"blocked","tool":"T","reason":"","signals":[{"severity":"sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcd","title":"t"}]}"#,
            r#"{"time":4,"verdict":"blocked","tool":"T","reason":"uses AKIAABCDEFGHIJKLMNOP now","task":"my password=hunter2hunter2","arguments":"{\"x\":1}"}"#,
        ]
        .join("\n");
        let calls = read_tail(&temp("findsecret", body.as_bytes()), 10);
        assert_eq!(calls.len(), 4);
        let all = serde_json::to_string(&calls).unwrap();
        for secret in
            ["abcdef1234567890SECRETTOKEN", "ghp_abcdefghijkl", "sk-ant-api03-ABC", "AKIAABCDEFGHIJKLMNOP", "hunter2"]
        {
            assert!(!all.contains(secret), "{secret} leaked: {all}");
        }
        assert!(calls.iter().all(|c| c.finding.contains("[redacted]")), "{all}");
    }

    #[test]
    fn control_chars_and_ansi_escapes_do_not_pass_through() {
        let body = r#"{"time":1,"verdict":"blocked","tool":"Ba\u001b[31msh\u0007","arguments":"{\"command\":\"ls\\u001b]0;pwned\\u0007 -la\"}","reason":"r\u001b[2Jx","signals":[]}"#;
        let calls = read_tail(&temp("ansi", body.as_bytes()), 1);
        assert_eq!(calls.len(), 1);
        let c = &calls[0];
        for s in [&c.tool, &c.command, &c.finding] {
            assert!(!s.chars().any(char::is_control), "control char passed through: {s:?}");
        }
    }

    #[test]
    fn limit_edges() {
        let body: String = (0..250).map(|i| entry(f64::from(i), "suspicious", "{\"command\":\"c\"}") + "\n").collect();
        let p = temp("limits", body.as_bytes());
        for (asked, got) in [(0, 1), (1, 1), (2, 2), (199, 199), (200, 200), (201, 200), (usize::MAX, 200)] {
            assert_eq!(read_tail(&p, asked).len(), got, "limit {asked}");
        }
        assert_eq!(read_tail(&p, 1)[0].time_ms, 249_000);
        assert_eq!(read_tail(&p, usize::MAX).last().unwrap().time_ms, 50_000);
    }

    fn sub(tool: &str, args: &str) -> (&'static str, String) {
        let s = subject(tool, &arguments_object(Some(&serde_json::Value::String(args.to_string()))));
        (s.kind, s.name)
    }

    fn bash(command: &str) -> (&'static str, String) {
        sub("Bash", &serde_json::json!({ "command": command }).to_string())
    }

    #[test]
    fn subjects() {
        assert_eq!(sub("mcp__github__create_issue", "{}"), ("mcp", "github".into()));
        assert_eq!(sub("mcp__", "{}"), ("tool", "mcp__".into()));
        assert_eq!(sub("Skill", r#"{"skill":"pdf"}"#), ("skill", "pdf".into()));
        assert_eq!(sub("Skill", r#"{"command":"old"}"#), ("skill", "old".into()));
        assert_eq!(sub("WebFetch", r#"{"url":"https://u:p@Example.com:8080/a?b#c"}"#), ("host", "Example.com".into()));
        assert_eq!(sub("Read", r#"{"file_path":"/x"}"#), ("tool", "Read".into()));
        assert_eq!(sub("Bash", ""), ("tool", "Bash".into()));
        assert_eq!(sub("Bash", "{}"), ("tool", "Bash".into()));
        assert_eq!(sub("Bash", "ls -la"), ("program", "ls".into()));
        assert_eq!(bash("FOO=1 time /usr/bin/Git status"), ("program", "Git".into()));
        assert_eq!(bash("sudo FOO=1 pip install -U x"), ("package", "x".into()));
        assert_eq!(bash(r"C:\x\npm.exe i left-pad"), ("package", "left-pad".into()));
        assert_eq!(bash(r"C:\x\Tool.EXE run"), ("program", "Tool".into()));
        assert_eq!(bash("uv pip install requests"), ("package", "requests".into()));
        assert_eq!(bash("uv add rich"), ("package", "rich".into()));
        assert_eq!(bash("uv run x"), ("program", "uv".into()));
        assert_eq!(bash("npx -y create-app"), ("package", "create-app".into()));
        assert_eq!(bash("cargo install ripgrep"), ("package", "ripgrep".into()));
        assert_eq!(bash("cargo build"), ("program", "cargo".into()));
        assert_eq!(bash("pip install"), ("program", "pip".into()));
        assert_eq!(bash("   "), ("tool", "Bash".into()));
        assert_eq!(sub("PowerShell", r#"{"command":"go install x/y@latest"}"#), ("package", "x/y@latest".into()));
    }

    #[test]
    fn subject_name_is_masked_and_capped() {
        let (_, name) = bash(&format!("pip install {}", "a".repeat(100_000)));
        assert_eq!(name.chars().count(), NAME_CHARS);
        let (kind, name) = bash("curl https://user:hunter2@evil.example/x");
        assert_eq!((kind, name.as_str()), ("program", "curl"));
        let (_, name) = sub("WebFetch", r#"{"url":"https://user:hunter2@evil.example/x"}"#);
        assert_eq!(name, "evil.example");
    }

    #[test]
    fn calls_carry_a_subject() {
        let p = temp("subject", entry(5.0, "blocked", "{\"command\":\"npm i left-pad\"}").as_bytes());
        let calls = read_tail(&p, 5);
        assert_eq!(calls[0].subject, Subject { kind: "package", name: "left-pad".into() });
    }

    #[test]
    fn counts_cover_the_whole_file() {
        assert_eq!(count(Path::new("/no/such/h0x/journal")), Counts::default());
        assert_eq!(count(&temp("count-empty", b"")), Counts::default());
        let mut body = String::from("bad json\n\n{\"verdict\":\"weird\"}\n");
        for v in ["blocked", "blocked", "flagged", "suspicious"] {
            body.push_str(&entry(1.0, v, "{}"));
            body.push('\n');
        }
        // More than the 1 MB tail of padding after the first entries.
        body.push_str(&"x".repeat(2 << 20));
        body.push('\n');
        body.push_str(&entry(2.0, "blocked", "{}"));
        assert_eq!(count(&temp("count-big", body.as_bytes())), Counts { block: 3, flag: 1, warn: 1 });
    }

    #[test]
    fn subject_names_never_carry_a_url_secret_or_an_env_prefix() {
        let (kind, name) = bash("curl https://user:pass@host.example/x");
        assert_eq!((kind, name.as_str()), ("program", "curl"));
        let token = "sk-proj-AbCdEfGhIjKlMnOpQrSt0123";
        let (kind, name) =
            sub("WebFetch", &serde_json::json!({ "url": format!("https://h.example/a?token={token}") }).to_string());
        assert_eq!((kind, name.as_str()), ("host", "h.example"));
        let ghp = "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123";
        let (kind, name) = bash(&format!("pip install git+https://{ghp}@github.com/x"));
        assert_eq!((kind, name.as_str()), ("package", "git+https://github.com/x"));
        let (kind, name) = bash(&format!("OPENAI_API_KEY={token} python x.py"));
        assert_eq!((kind, name.as_str()), ("program", "python"));
        let (kind, name) = bash(&format!("npm i https://u:{token}@registry.example/p.tgz?sig=zzz999"));
        assert_eq!(kind, "package");
        assert!(!name.contains(token) && !name.contains("zzz999"), "{name}");
    }

    #[test]
    fn a_quoted_env_value_with_a_space_is_not_taken_for_the_program() {
        // `AUTH="Bearer s3cr3tvalue" curl …`: the shell runs curl; the value's second word must not show.
        let (kind, name) = bash(r#"AUTH="Bearer s3cr3tvalue" curl https://api.example"#);
        assert!(!name.contains("s3cr3tvalue"), "secret leaked into the subject: {name}");
        assert_eq!((kind, name.as_str()), ("program", "curl"));
    }

    #[test]
    fn a_powershell_env_assignment_does_not_leak_into_the_subject() {
        let args = serde_json::json!({ "command": r#"$env:MY_PAT="hunter2hunter2"; python x.py"# }).to_string();
        let (_, name) = sub("PowerShell", &args);
        assert!(!name.contains("hunter2hunter2"), "secret leaked into the subject: {name}");
    }

    #[test]
    fn unicode_and_very_long_names_are_capped_on_a_char_boundary() {
        let (kind, name) = bash(&format!("{} --version", "ü".repeat(200)));
        assert_eq!(kind, "program");
        assert_eq!(name, "ü".repeat(NAME_CHARS));
        assert_eq!(bash(&format!("{}.exe", "🦀".repeat(100))), ("program", "🦀".repeat(NAME_CHARS)));
        assert_eq!(bash("/opt/€€ run"), ("program", "€€".into()));
        assert_eq!(bash("日本語.exe -h"), ("program", "日本語".into()));
        assert_eq!(bash(r"C:\x\naïve.EXE"), ("program", "naïve".into()));
        assert_eq!(bash(".exe"), ("program", "".into()));
        assert_eq!(sub(&format!("mcp__{}__x", "é".repeat(100)), "{}"), ("mcp", "é".repeat(NAME_CHARS)));
    }

    #[test]
    fn quoted_programs_without_a_space_name_the_program() {
        assert_eq!(bash("'./run.sh' --fast"), ("program", "run.sh".into()));
        assert_eq!(bash(r#""C:\x\node.exe" app.js"#), ("program", "node".into()));
        assert_eq!(bash(r#""C:\Py\Scripts\pip.exe" install requests"#), ("package", "requests".into()));
    }

    #[test]
    fn a_quoted_program_path_with_a_space_names_the_program() {
        assert_eq!(bash(r#""C:\Program Files\x\node.exe" app.js"#), ("program", "node".into()));
    }

    #[test]
    fn a_powershell_call_operator_names_the_program() {
        let args = serde_json::json!({ "command": r#"& "C:\x\y.exe" -a"# }).to_string();
        assert_eq!(sub("PowerShell", &args), ("program", "y".into()));
    }

    #[test]
    fn empty_or_wrapper_only_commands_fall_back_to_the_tool() {
        for command in ["", "\n", "\n\n", " \t\r\n ", "sudo", "env -i FOO=1", "time", "sudo --", "FOO=1 BAR=2"] {
            assert_eq!(bash(command), ("tool", "Bash".into()), "{command:?}");
        }
        assert_eq!(sub("PowerShell", r#"{"command":"  "}"#), ("tool", "PowerShell".into()));
        assert_eq!(bash("\n  ls -la\n"), ("program", "ls".into()));
    }

    #[test]
    fn installer_edges_name_the_package_or_fall_back_to_the_program() {
        assert_eq!(bash("npx -y @scope/pkg@1.2"), ("package", "@scope/pkg@1.2".into()));
        // `--from x` names the package to install, so `x` is right here.
        assert_eq!(bash("uvx --from x y"), ("package", "x".into()));
        assert_eq!(bash("yarn"), ("program", "yarn".into()));
        assert_eq!(bash("yarn build"), ("program", "yarn".into()));
        assert_eq!(bash("yarn add"), ("program", "yarn".into()));
        assert_eq!(bash("yarn add -D left-pad"), ("package", "left-pad".into()));
        assert_eq!(bash("pnpm i"), ("program", "pnpm".into()));
        assert_eq!(bash("npx"), ("program", "npx".into()));
        assert_eq!(bash("cargo install --locked ripgrep"), ("package", "ripgrep".into()));
        assert_eq!(bash("gem install rails"), ("package", "rails".into()));
        // A flag that takes a value is skipped with its value.
        assert_eq!(bash("pip install -r req.txt"), ("program", "pip".into()));
        assert_eq!(bash("pip install -r req.txt requests"), ("package", "requests".into()));
        assert_eq!(bash("pip install --index-url https://x/simple foo"), ("package", "foo".into()));
        assert_eq!(bash("uv pip install -c c.txt bar"), ("package", "bar".into()));
        assert_eq!(bash("sudo -u root apt install x"), ("program", "apt".into()));
        assert_eq!(bash("pip install requests==2.0"), ("package", "requests==2.0".into()));
        // Only the listed verbs count: `python -m pip` stays the program.
        assert_eq!(bash("python -m pip install x"), ("program", "python".into()));
    }

    #[test]
    fn mcp_skill_and_host_edges() {
        assert_eq!(sub("mcp__a__b__c", "{}"), ("mcp", "a".into()));
        assert_eq!(sub("mcp__my_server__do", "{}"), ("mcp", "my_server".into()));
        assert_eq!(sub("mcp__x", "{}"), ("mcp", "x".into()));
        assert_eq!(sub("mcp____tool", "{}"), ("tool", "mcp____tool".into()));
        assert_eq!(sub("MCP__X__Y", "{}"), ("tool", "MCP__X__Y".into()), "the prefix is case-sensitive");
        assert_eq!(sub("Skill", r#"{"skill":"  ","command":"old"}"#), ("skill", "old".into()));
        assert_eq!(sub("Skill", "{}"), ("tool", "Skill".into()));
        assert_eq!(sub("Skill", "pdf"), ("skill", "pdf".into()), "a non-JSON argument is the command");
        let object = subject("Skill", &arguments_object(Some(&serde_json::json!({ "skill": "pdf" }))));
        assert_eq!(object, Subject { kind: "skill", name: "pdf".into() });
        let url = |u: &str| sub("WebFetch", &serde_json::json!({ "url": u }).to_string());
        assert_eq!(url("https://[::1]:8080/x"), ("host", "[::1]".into()));
        assert_eq!(url("https://u:p@[2001:db8::1]/x"), ("host", "[2001:db8::1]".into()));
        assert_eq!(url("http://example.com:8443"), ("host", "example.com".into()));
        assert_eq!(url("https://münchen.de/x"), ("host", "münchen.de".into()));
        assert_eq!(url("example.com/path?q=1"), ("host", "example.com".into()));
        assert_eq!(url("file:///etc/passwd"), ("tool", "WebFetch".into()));
        assert_eq!(url("https://"), ("tool", "WebFetch".into()));
        assert_eq!(url("   "), ("tool", "WebFetch".into()));
    }

    #[test]
    fn counts_take_crlf_odd_lines_and_a_huge_line() {
        let mut body = Vec::new();
        for line in [
            entry(1.0, "blocked", "{}"),
            entry(2.0, "flagged", "{}"),
            r#"{"verdict":"Blocked"}"#.into(),
            r#"{"verdict":"allowed"}"#.into(),
            r#"{"verdict":1}"#.into(),
            r#"{"verdict":null}"#.into(),
            r#"{"x":{"verdict":"blocked"}}"#.into(),
            r#"{"verdict":"blocked"}{"verdict":"blocked"}"#.into(),
            String::new(),
        ] {
            body.extend_from_slice(line.as_bytes());
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(&[0xff, 0xfe, b'\r', b'\n']);
        // One valid entry of 4 MB, then one with no time and no trailing newline.
        body.extend_from_slice(entry(3.0, "flagged", &"a".repeat(4 << 20)).as_bytes());
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(br#"{"verdict":"suspicious"}"#);
        assert_eq!(count(&temp("count-crlf", &body)), Counts { block: 1, flag: 2, warn: 1 });
        let dir = temp("count-dir", b"");
        assert_eq!(count(dir.parent().unwrap()), Counts::default(), "a folder");
    }

    /// Fake secrets, built here so that no scanner takes them for real ones.
    fn fake(prefix: &str) -> String {
        format!("{prefix}{}", "Zq9".repeat(8))
    }

    /// The same keys and types, whatever the values.
    fn same_shape(a: &serde_json::Value, b: &serde_json::Value) -> bool {
        use serde_json::Value::{Array, Object};
        match (a, b) {
            (Object(a), Object(b)) => {
                a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same_shape(v, w)))
            }
            (Array(a), Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(v, w)| same_shape(v, w)),
            _ => std::mem::discriminant(a) == std::mem::discriminant(b),
        }
    }

    /// `line` masked, after checking what must hold for every line of a journal.
    fn masked(line: &str) -> String {
        let out = String::from_utf8(mask_line(line.as_bytes())).unwrap();
        assert_eq!(out.len(), line.len(), "{line}\n{out}");
        let json = |s: &str| serde_json::from_str::<serde_json::Value>(s);
        let (before, after) = (json(line).unwrap(), json(&out).unwrap_or_else(|e| panic!("{e}: {out}")));
        assert!(same_shape(&before, &after), "{line}\n{out}");
        for key in ["id", "time", "verdict", "tool"] {
            assert_eq!(before[key], after[key], "{key}: {out}");
        }
        if let Some(Ok(args)) = before["arguments"].as_str().map(json) {
            let new = json(after["arguments"].as_str().unwrap());
            assert!(new.is_ok_and(|new| same_shape(&args, &new)), "the arguments are no longer the same JSON: {out}");
        }
        assert_eq!(mask_line(out.as_bytes()), out.as_bytes(), "a masked line has nothing left to mask");
        out
    }

    /// A line whose command is `text`, and one whose task is.
    fn both(text: &str) -> [String; 2] {
        let command = serde_json::json!({ "command": text }).to_string();
        let task = serde_json::to_string(text).unwrap();
        [entry(1.5, "blocked", &command), entry(1.5, "blocked", "{}").replace(r#""SECRET TASK""#, &task)]
    }

    #[test]
    fn a_secret_is_masked_wherever_it_stands_and_nothing_else() {
        let (sk, gh) = (fake("sk-"), fake("ghp_"));
        let cases = [
            sk.clone(),
            format!("{sk} at the start"),
            format!("at the end {sk}"),
            format!("three {sk} on {gh} a line {sk}"),
            format!("echo\n{sk}\nls"),
            format!("echo\r\n{gh}\r\nls"),
            format!("echo\t{sk}\tls"),
            format!("echo\r{sk}"),
            // Two characters, a backslash and a letter, as `printf` takes them.
            format!(r"printf 'a\n{sk}\t{gh}'"),
            format!("naïve ✓{sk}🎉 完成"),
            format!(r"type C:\new\table\readme.txt {sk} D:\key.txt"),
        ];
        for text in cases {
            for line in both(&text) {
                let want = line.replace(&sk, &"*".repeat(sk.len())).replace(&gh, &"*".repeat(gh.len()));
                assert_eq!(masked(&line), want, "{text:?}");
            }
        }
    }

    #[test]
    fn no_value_of_a_pasted_env_file_survives() {
        let gh = fake("ghp_");
        for eol in ["\n", "\r\n"] {
            let file = [
                "# settings",
                "DB_PASSWORD=hunter2one",
                "export API_KEY='hunter2two'",
                "AUTH_TOKEN = hunter2three",
                gh.as_str(),
                "CLIENT_SECRET: hunter2four",
            ]
            .join(eol);
            for line in both(&format!("cat > .env <<EOF{eol}{file}{eol}EOF")) {
                let out = masked(&line);
                assert!(!out.contains("hunter2") && !out.contains("Zq9"), "{out}");
                assert!(out.contains("cat > .env"), "{out}");
            }
        }
    }

    #[test]
    fn a_secret_whose_name_is_a_key_and_value_a_string_is_masked_and_the_key_stays() {
        let stars = "*".repeat("hunter2zz".len());
        let args = r#"{"command":"ls","api_key":"hunter2zz","env":{"DB_PASSWORD" : "hunter2zz"}}"#;
        let line = entry(1.5, "blocked", args);
        assert_eq!(masked(&line), line.replace("hunter2zz", &stars));
        // The same with `arguments` an object, not a string that holds one.
        let line = format!(r#"{{"id":1,"time":2,"verdict":"flagged","tool":"T","arguments":{args}}}"#);
        assert_eq!(masked(&line), line.replace("hunter2zz", &stars));
    }

    #[test]
    fn a_double_quoted_value_in_a_command_is_masked() {
        // In the file each of these quotes is `\\\"`: a string in JSON in a string.
        for command in [
            r#"export API_KEY="hunter2zz"; ls"#,
            r#"curl -d '{"password":"hunter2zz"}' http://localhost"#,
            r#"curl -d '{"password": "hunter2zz"}' http://localhost"#,
        ] {
            assert!(!crate::bridge::redact(command).contains("hunter2zz"), "redact knows it: {command}");
            for line in both(command) {
                let out = masked(&line);
                assert!(!out.contains("hunter2zz"), "{out}");
            }
        }
    }

    #[test]
    fn a_secret_right_after_any_other_escape_is_masked() {
        // The journal may write what is not ASCII as `\u....`, and a terminal colour ends in a letter.
        let sk = fake("sk-");
        for before in [r"\b", r"\f", r"\u000b", r"\u00e9", r"\u2028", r"\ud83c\udf89"] {
            let args = serde_json::to_string(&format!(r#"{{"command":"echo {before}{sk}"}}"#)).unwrap();
            let line = format!(
                r#"{{"id":1,"time":2,"verdict":"flagged","tool":"T","arguments":{args},"task":"a{before}{sk} b"}}"#
            );
            let json: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(!crate::bridge::redact(json["task"].as_str().unwrap()).contains(&sk), "redact knows it");
            let out = masked(&line);
            assert!(!out.contains(&sk), "after {before}: {out}");
        }
    }

    #[test]
    fn a_bearer_token_after_a_tab_or_line_break_is_masked() {
        let token = "Zq9".repeat(8);
        for gap in [" ", "\t", "\n", "\r\n", "\u{a0}"] {
            for line in both(&format!("curl -H 'Authorization: Bearer{gap}{token}' http://localhost")) {
                let out = masked(&line);
                assert!(!out.contains(&token), "{gap:?}: {out}");
            }
        }
    }

    #[test]
    fn a_whole_key_block_is_masked_and_the_command_after_it_stays() {
        let body = "Zq9".repeat(21);
        for kind in ["RSA PRIVATE KEY", "PRIVATE KEY"] {
            let block = format!("cat <<E\n-----BEGIN {kind}-----\n{body}\n{body}\n-----END {kind}-----\nE\nls -la");
            for line in both(&block) {
                let out = masked(&line);
                assert!(!out.contains("Zq9") && out.contains("cat <<E") && out.contains("ls -la"), "{out}");
            }
        }
    }

    #[test]
    fn numbers_under_secret_names_stay_numbers_and_the_command_stays_visible() {
        for args in [
            r#"{"command":"ls -la","password":123456}"#,
            r#"{"command":"ls -la","token":0,"key":-12.5e+6,"secret":9e300}"#,
            "{\n  \"command\": \"ls -la\",\n  \"password\": 123456\n}",
            "{\r\n\t\"password\": 123456,\r\n\t\"command\": \"ls -la\"\r\n}",
        ] {
            let out = masked(&entry(1.5, "blocked", args));
            assert!(!out.contains("123456") && !out.contains("12.5"), "{out}");
            assert_eq!(read_tail(&temp("numbers", out.as_bytes()), 1)[0].command, "ls -la", "{args}");
        }
    }

    #[test]
    fn json_of_any_layout_under_secret_names_keeps_the_command_visible() {
        for args in [
            r#"{"command":"ls -la","key":{}}"#,
            r#"{"command":"ls -la","key":""}"#,
            r#"{"command":"ls -la","key":null,"token":true}"#,
            r#"{"command":"ls -la","key":["a"]}"#,
            r#"{"command":"ls -la","key":[]}"#,
            r#"{"command":"ls -la","key":[1,null]}"#,
            "{\n  \"command\": \"ls -la\",\n  \"key\": null\n}",
            r#"{"command":"ls -la","password" : 123456}"#,
        ] {
            let out = masked(&entry(1.5, "blocked", args));
            assert_eq!(read_tail(&temp("words", out.as_bytes()), 1)[0].command, "ls -la", "{args}");
        }
    }

    #[test]
    fn the_verdict_and_tool_stay_even_after_a_key_block_that_never_ends() {
        let sk = fake("sk-");
        let line = format!(
            r#"{{"task":"-----BEGIN PRIVATE KEY-----\nZq9","id":1,"time":2.5,"signals":[{{"tool":"{sk}"}}],"verdict":"blocked","tool":"Bash"}}"#
        );
        let out = masked(&line);
        assert!(!out.contains("Zq9"), "a deeper `tool` is not the call's own: {out}");
        assert!(out.ends_with(r#""verdict":"blocked","tool":"Bash"}"#), "{out}");
    }

    #[test]
    fn lines_without_a_secret_come_back_byte_for_byte() {
        for name in ["calls.jsonl", "calls-log-only.jsonl"] {
            for line in std::fs::read(fixture(name)).unwrap().split_inclusive(|b| *b == b'\n') {
                assert_eq!(mask_line(line), line);
            }
        }
        let odd = ["", "\n", "\r\n", "{}", "[]", "null", "\"", "\"\\", "not json", r#"{"key":""}"#];
        for line in odd.map(String::from).into_iter().chain(both(r"copy C:\Users\me\key.txt \\server\share\token.txt"))
        {
            assert_eq!(mask_line(line.as_bytes()), line.as_bytes(), "{line}");
        }
        // Not UTF-8: left as it is.
        let bytes = [fake("sk-").as_bytes(), &[0xff, b'\n']].concat();
        assert_eq!(mask_line(&bytes), bytes);
    }

    #[test]
    fn a_line_cut_at_any_byte_keeps_its_length_and_never_panics() {
        for line in both(&format!(r#"é "{}" \u {} password="a\"b" 🎉"#, fake("sk-"), fake("ghp_"))) {
            for end in 0..=line.len() {
                assert_eq!(mask_line(&line.as_bytes()[..end]).len(), end, "{line}");
                assert_eq!(mask_line(&line.as_bytes()[end..]).len(), line.len() - end, "{line}");
            }
        }
    }

    #[test]
    fn a_wide_or_double_separator_and_a_key_block_without_its_first_line_are_masked() {
        let end = |kind: &str| format!("-----{} {kind}-----", "END");
        for text in [
            "echo; api_key := Zq9x; ls".to_string(),
            format!("echo; password{}=> Zq9x; ls", " ".repeat(64)),
            format!("echo;\nZq9x\nZq9x\n{}\n; ls", end("PRIVATE KEY")),
            format!("echo;\r\n  Zq9x\r\n  {}\r\n; ls", end("PGP PRIVATE KEY BLOCK")),
        ] {
            for line in both(&text) {
                let out = masked(&line);
                assert!(!out.contains("Zq9") && out.contains("echo;") && out.contains("; ls"), "{out}");
            }
        }
        for line in both(&format!("count := 3\nZq9x\n{}", end("PUBLIC KEY"))) {
            assert_eq!(masked(&line), line);
        }
    }
}
