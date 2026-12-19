//! `h0x-core safe review`: a finished Claude Code session, checked with the same atif-scan checks
//! the live guard runs. Offline: the session file is read, never run; the checks run in the guard's
//! own Python (installed by `safe install`) on a request file that is deleted afterwards. CLI only.

use crate::rpc::RpcError;
use crate::sessions::Roots;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The checks may take this long.
const LIMIT: Duration = Duration::from_secs(120);
/// A tool result longer than this (characters) is cut before the checks see it.
const RESULT_CAP: usize = 20_000;
const OUT_CAP: u64 = 16 << 20;
const ERR_TAIL: u64 = 64 << 10;

/// SR-0's whole-trace scan: the live guard's detectors and filters over every step. Prints one JSON object.
const SCAN: &str = r#"
import json, sys
from safeagents.scan import Scanner, history
from safeagents.constants import ATIF_SCHEMA_VERSION, TRACE_QUALITY
from atif_scan import Context, Severity, parse_trace
req = json.load(open(sys.argv[1], encoding="utf-8"))
lines = req.get("lines") or []
messages = req.get("messages") or []
owner = []
for i, m in enumerate(messages):
    owner += [lines[i] if i < len(lines) else 0] * len(history({"messages": [m]}))
steps = history({"system": "", "messages": messages})
trace = parse_trace({"schema_version": ATIF_SCHEMA_VERSION,
    "steps": [{"step_id": i + 1, **s} for i, s in enumerate(steps)]})
found = []
for f in Scanner().engine.evaluate(trace, Context()):
    sp = f.spec
    if not f.counts or sp.severity <= Severity.INFO or sp.id.startswith(TRACE_QUALITY):
        continue
    for st in sorted({e.step for e in f.result.evidence}):
        found.append({"id": sp.id, "severity": sp.severity.name.lower(), "title": sp.title,
                      "step": st + 1, "line": owner[st] if st < len(owner) else 0})
found.sort(key=lambda x: (x["step"], x["id"]))
print(json.dumps({"steps": len(steps), "findings": found}))
"#;

/// A session file as an Anthropic-style request.
#[derive(Debug)]
pub struct Converted {
    /// `{model, system: "", messages}`.
    pub request: Value,
    /// The file line each message came from (1-based, its first kept line), in message order.
    pub lines: Vec<usize>,
    /// Lines that were not JSON objects.
    pub skipped: usize,
}

/// The messages of a Claude Code session file. Only the conversation counts: side chains, meta lines,
/// notices, summaries, titles and snapshots are left out, and so are thinking blocks and images.
pub fn convert(text: &str) -> Converted {
    let lines = text.split('\n').map(|l| Ok(l.to_string()));
    convert_lines(lines).unwrap_or_else(|e: std::io::Error| unreachable!("{e}"))
}

/// `convert` over lines read one at a time, so a session file is never held whole.
fn convert_lines(raw_lines: impl Iterator<Item = std::io::Result<String>>) -> std::io::Result<Converted> {
    let mut messages: Vec<Value> = Vec::new();
    let mut lines: Vec<usize> = Vec::new();
    let mut last_id: Option<String> = None;
    let mut model: Option<String> = None;
    let mut skipped = 0;
    for (index, raw) in raw_lines.enumerate() {
        let raw = raw?;
        let raw = raw.trim_end_matches('\r');
        let raw = if index == 0 { raw.trim_start_matches('\u{feff}') } else { raw };
        if raw.trim().is_empty() {
            continue;
        }
        let mut line = match serde_json::from_str::<Value>(raw) {
            Ok(v) if v.is_object() => v,
            _ => {
                skipped += 1;
                continue;
            }
        };
        if line["isSidechain"] == true || line["isMeta"] == true {
            continue;
        }
        if let Some(content) = line.get_mut("message").and_then(|m| m.get_mut("content")) {
            cap_strings(content);
        }
        let message = &line["message"];
        match line["type"].as_str() {
            Some("assistant") => {
                let name = message["model"].as_str();
                if name == Some("<synthetic>") {
                    continue;
                }
                let blocks = assistant_blocks(&message["content"]);
                if blocks.is_empty() {
                    continue;
                }
                model = model.or_else(|| name.map(String::from));
                let id = message["id"].as_str().map(String::from);
                let same = id.is_some() && id == last_id;
                match messages.last_mut().filter(|_| same) {
                    Some(last) => last["content"].as_array_mut().unwrap_or(&mut Vec::new()).extend(blocks),
                    None => {
                        messages.push(json!({"role": "assistant", "content": blocks}));
                        lines.push(index + 1);
                    }
                }
                last_id = id;
            }
            Some("user") => {
                let Some(content) = user_content(&message["content"]) else { continue };
                messages.push(json!({"role": "user", "content": content}));
                lines.push(index + 1);
                last_id = None;
            }
            _ => {}
        }
    }
    let request = json!({"model": model.unwrap_or_else(|| "unknown".into()), "system": "", "messages": messages});
    Ok(Converted { request, lines, skipped })
}

fn assistant_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) if !s.is_empty() => vec![json!({"type": "text", "text": s})],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.is_object() && !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// A user turn's content, or None when nothing is left of it.
fn user_content(content: &Value) -> Option<Value> {
    match content {
        Value::String(s) if !s.is_empty() => Some(content.clone()),
        Value::Array(blocks) => {
            let kept: Vec<Value> = blocks
                .iter()
                .filter(|b| b.is_object() && b["type"] != "image")
                .map(|b| if b["type"] == "tool_result" { without_images(b) } else { b.clone() })
                .collect();
            (!kept.is_empty()).then_some(Value::Array(kept))
        }
        _ => None,
    }
}

fn without_images(block: &Value) -> Value {
    let mut block = block.clone();
    if let Value::Array(parts) = &mut block["content"] {
        parts.retain(|p| p["type"] != "image");
    }
    block
}

/// Every string in `value` cut to the cap: text, tool input and tool results alike.
fn cap_strings(value: &mut Value) {
    match value {
        Value::String(s) => *s = cut(s),
        Value::Array(items) => items.iter_mut().for_each(cap_strings),
        Value::Object(map) => map.values_mut().for_each(cap_strings),
        _ => {}
    }
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(RESULT_CAP) {
        Some((end, _)) => format!("{}\n[cut by h0x-core]", &text[..end]),
        None => text.to_string(),
    }
}

/// The file of Claude Code session `id` that ran in `cwd`, found as `sessions.list` finds it, or an empty
/// one (which `list` skips, and which is a session with no steps, not a missing one).
pub fn find(roots: &Roots, cwd: &str, id: &str) -> Option<PathBuf> {
    crate::sessions::list(cwd, roots)
        .into_iter()
        .find(|s| s.agent == "claude" && s.id == id)
        .map(|s| PathBuf::from(s.path))
        .or_else(|| crate::sessions::blank_claude_session(cwd, id, roots))
}

/// Files that go away with the value, on every path (a killed program may hold one for a moment on Windows).
struct Temp(Vec<PathBuf>);

impl Drop for Temp {
    fn drop(&mut self) {
        for path in &self.0 {
            for _ in 0..40 {
                if std::fs::remove_file(path).is_ok() || !path.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn temp_files(state: &Path) -> (Temp, [PathBuf; 3]) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let tag = format!("safe-review-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    let names = ["json", "out", "err"].map(|ext| state.join(format!("{tag}.{ext}")));
    (Temp(names.to_vec()), names)
}

/// Review session `id` of `cwd`: the JSON `h0x-core safe review` prints.
pub fn review(state: &Path, id: &str, cwd: &Path) -> Result<Value, RpcError> {
    let path = session_file(id, cwd)?;
    let python = crate::safe_install::tool_python(&crate::safe_install::dirs(&crate::safeagents::install_root(state)));
    review_file(state, &python, &path, id, LIMIT)
}

/// The session's file, or a not-found error.
fn session_file(id: &str, cwd: &Path) -> Result<PathBuf, RpcError> {
    let cwd =
        std::path::absolute(cwd).map_err(|e| RpcError::new("usage", format!("--cwd {}: {e}", cwd.display()), ""))?;
    find(&Roots::from_env(), &cwd.to_string_lossy(), id).ok_or_else(|| {
        RpcError::new(
            "not_found",
            format!("no Claude Code session {id} for {}", cwd.display()),
            "check --session and --cwd",
        )
    })
}

/// `h0x-core safe scrub`: a copy of the session with keys, emails, home folders and public IPs redacted,
/// saved under `<state>/safeagents-scrubbed/<id>/`. The session itself is never changed.
pub fn scrub(state: &Path, id: &str, cwd: &Path) -> Result<Value, RpcError> {
    let path = session_file(id, cwd)?;
    // The id names a folder below: only what a session's file name can be.
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(RpcError::new("not_found", format!("no Claude Code session {id}"), "check --session and --cwd"));
    }
    let bin =
        crate::safe_install::safeagents_binary(&crate::safe_install::dirs(&crate::safeagents::install_root(state)));
    scrub_file(state, &bin, &path, id, LIMIT)
}

/// The arguments of the one safeagents command used: never `publish`, never `--reveal`.
fn scrub_args(file: &Path, out: &Path) -> Vec<OsString> {
    vec!["scrub".into(), file.as_os_str().to_owned(), "--out".into(), out.as_os_str().to_owned()]
}

/// The number in safeagents' "N strings to redact in M files" line.
fn found_count(stdout: &str) -> Option<u64> {
    // The last such line: finding previews above it come from the session's own text.
    stdout.lines().rev().find_map(|l| {
        let mut words = l.split_whitespace();
        let count = words.next()?.parse().ok()?;
        (words.next()?.starts_with("string") && l.contains(" to redact in ")).then_some(count)
    })
}

/// What safeagents writes in place of an email.
const EMAIL_MARK: &str = "<email>";

/// How many times `needle` is in the file.
fn count_in(path: &Path, needle: &str) -> std::io::Result<u64> {
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).matches(needle).count() as u64)
}

/// `scrub` for a session file and a safeagents program given.
fn scrub_file(state: &Path, bin: &Path, file: &Path, id: &str, limit: Duration) -> Result<Value, RpcError> {
    if !bin.is_file() {
        return Err(not_installed());
    }
    let parent = state.join("safeagents-scrubbed");
    // A link here could lead the removal below anywhere.
    if std::fs::symlink_metadata(&parent).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(RpcError::internal(format!("{} is a link", parent.display())));
    }
    let out_dir = parent.join(id);
    // Stale copies never mix with the new one.
    match std::fs::remove_dir_all(&out_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(RpcError::internal(format!("{}: {e}", out_dir.display()))),
    }
    std::fs::create_dir_all(&parent).map_err(|e| RpcError::internal(format!("{}: {e}", state.display())))?;
    let (_temp, [_, out, err]) = temp_files(state);
    let stdout = run_as("scrub", true, bin, &scrub_args(file, &out_dir), [&out, &err], limit)?;
    let unreadable = || RpcError::internal("the scrub gave an unreadable answer".to_string());
    let found = found_count(&stdout).ok_or_else(unreadable)?;
    let copy = out_dir.join(file.file_name().ok_or_else(unreadable)?);
    if !copy.is_file() {
        return Err(unreadable());
    }
    // The summary counts keys, not emails. Emails are counted as the `<email>` marks the copy has beyond the
    // session's own text: a session cannot raise the count, only the tool's replacements do.
    let emails = count_in(&copy, EMAIL_MARK)
        .map_err(|_| unreadable())?
        .saturating_sub(count_in(file, EMAIL_MARK).map_err(|_| unreadable())?);
    let found = found.saturating_add(emails);
    Ok(json!({"path": copy.display().to_string(), "found": found}))
}

fn not_installed() -> RpcError {
    RpcError::new("unavailable", "safeagents is not installed", "run `h0x-core safe install`, then try again")
}

/// `review` for a session file and a Python given.
fn review_file(state: &Path, python: &Path, file: &Path, id: &str, limit: Duration) -> Result<Value, RpcError> {
    if !python.is_file() {
        return Err(not_installed());
    }
    let read_error = |e: std::io::Error| RpcError::internal(format!("{}: {e}", file.display()));
    let mut reader = std::io::BufReader::new(std::fs::File::open(file).map_err(read_error)?);
    let next = move || {
        let mut buf = Vec::new();
        match std::io::BufRead::read_until(&mut reader, b'\n', &mut buf) {
            Ok(0) => None,
            Ok(_) => Some(Ok(String::from_utf8_lossy(&buf).trim_end_matches('\n').to_string())),
            Err(e) => Some(Err(e)),
        }
    };
    let done = convert_lines(std::iter::from_fn(next)).map_err(read_error)?;
    let empty = done.lines.is_empty();
    let skipped = done.skipped;
    let result = |steps: u64, findings: Value| json!({"session": id, "steps": steps, "skipped_lines": skipped, "findings": findings});
    if empty {
        return Ok(result(0, json!([])));
    }
    std::fs::create_dir_all(state).map_err(|e| RpcError::internal(format!("{}: {e}", state.display())))?;
    let (_temp, [request, out, err]) = temp_files(state);
    let mut body = done.request;
    body["lines"] = json!(done.lines);
    std::fs::write(&request, body.to_string())
        .map_err(|e| RpcError::internal(format!("{}: {e}", request.display())))?;
    let args: Vec<OsString> = vec!["-I".into(), "-c".into(), SCAN.into(), request.into_os_string()];
    let stdout = run(python, &args, [&out, &err], limit)?;
    let unreadable = || RpcError::internal("the review gave an unreadable answer".to_string());
    let report: Value = serde_json::from_str(stdout.trim()).map_err(|_| unreadable())?;
    match (report["steps"].as_u64(), report["findings"].is_array()) {
        (Some(steps), true) => Ok(result(steps, report["findings"].clone())),
        _ => Err(unreadable()),
    }
}

/// The program's environment: no network, UTF-8 text.
fn env() -> Vec<(&'static str, &'static str)> {
    let mut env = crate::skillscan::scanners::child_env();
    env.push(("HF_HUB_OFFLINE", "1"));
    env
}

/// Run `program`, low priority and without a window; its output goes to files. Killed with its children after `limit`.
fn run(program: &Path, args: &[OsString], files: [&Path; 2], limit: Duration) -> Result<String, RpcError> {
    run_as("review", false, program, args, files, limit)
}

/// `run` for a job called `what`. With `one_is_ok`, exit code 1 is an answer too when stdout has the scrub summary.
fn run_as(
    what: &str,
    one_is_ok: bool,
    program: &Path,
    args: &[OsString],
    [out, err]: [&Path; 2],
    limit: Duration,
) -> Result<String, RpcError> {
    let failed = |what: String| RpcError::new("unavailable", what, "");
    let files = std::fs::File::create(out).and_then(|o| std::fs::File::create(err).map(|e| (o, e)));
    let (out_file, err_file) = files.map_err(|e| RpcError::internal(e.to_string()))?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).stdin(std::process::Stdio::null()).stdout(out_file).stderr(err_file);
    for (k, v) in env() {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| failed(format!("cannot run {}: {e}", program.display())))?;
    // Low priority, set from here: a `pre_exec` hook would make the spawn a bare fork, and a fork of a busy
    // multi-threaded process can stall in the child before the program starts (seen as hangs on macOS).
    #[cfg(unix)]
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, child.id() as libc::id_t, 10);
    }
    let end = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                kill_tree(&mut child);
                return Err(failed(format!("the {what} did not finish in {} s", limit.as_secs())));
            }
            Err(e) => return Err(failed(format!("cannot wait for the {what}: {e}"))),
        }
    };
    let mut data = Vec::new();
    std::fs::File::open(out)
        .and_then(|f| f.take(OUT_CAP).read_to_end(&mut data))
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let text = String::from_utf8_lossy(&data).into_owned();
    if !(status.success() || (one_is_ok && status.code() == Some(1) && found_count(&text).is_some())) {
        let line = last_line(err).unwrap_or_else(|| "no message".into());
        return Err(failed(format!(
            "the {what} failed: {}",
            crate::safeagents::scrub(&line).chars().take(200).collect::<String>()
        )));
    }
    Ok(text)
}

/// The last non-empty line of the file's last 64 KiB.
fn last_line(path: &Path) -> Option<String> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(ERR_TAIL);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).ok()?;
    // A cut tail starts inside a line: that partial line (maybe the end of a secret) is dropped.
    let data = if start > 0 { &data[data.iter().position(|&b| b == b'\n')? + 1..] } else { &data[..] };
    String::from_utf8_lossy(data).lines().rev().map(str::trim).find(|l| !l.is_empty()).map(String::from)
}

/// Kill the program and everything it started (a Windows venv's python is a launcher for another python).
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(unix)]
    {
        // The child leads its own process group (see `run`).
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    }
    let _ = child.kill();
    // Never wait for good: a process that cannot be killed is left behind after two seconds.
    for _ in 0..40 {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What `h0x-core safe review` prints for a person.
pub fn summary(json: &Value) -> String {
    let findings = json["findings"].as_array().map(Vec::as_slice).unwrap_or_default();
    if findings.is_empty() {
        return format!("no findings in {} steps", json["steps"]);
    }
    let row = |f: &Value| {
        format!(
            "{:<6} {}  step {} (line {})  {}",
            f["severity"].as_str().unwrap_or("?"),
            f["id"].as_str().unwrap_or("?"),
            f["step"],
            f["line"],
            f["title"].as_str().unwrap_or("")
        )
    };
    findings.iter().map(row).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN: &str = include_str!("../tests/fixtures/safe_review/clean.jsonl");
    const MISUSE: &str = include_str!("../tests/fixtures/safe_review/misuse.jsonl");

    fn roles(c: &Converted) -> Vec<String> {
        c.request["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn empty_and_meta_only_files_make_no_messages() {
        for text in ["", "\n\n", "\r\n", &CLEAN.lines().take(1).collect::<Vec<_>>().join("\n")] {
            let c = convert(text);
            assert!(c.lines.is_empty() && c.skipped == 0, "{text:?}");
            assert_eq!(c.request["messages"], json!([]));
            assert_eq!(c.request["system"], "");
        }
        let meta = [
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"caveat"}}"#,
            r#"{"type":"system","content":"hook"}"#,
            r#"{"type":"custom-title","customTitle":"t"}"#,
            r#"{"type":"queue-operation","operation":"enqueue"}"#,
            r#"{"type":"file-history-snapshot","snapshot":{}}"#,
            r#"{"type":"assistant","message":{"id":"x","model":"<synthetic>","content":[{"type":"text","text":"API Error"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"id":"y","content":[{"type":"text","text":"sub"}]}}"#,
        ]
        .join("\n");
        assert!(convert(&meta).lines.is_empty());
    }

    #[test]
    fn a_bad_line_is_skipped_and_counted() {
        let text =
            "not json\n[1,2]\n{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n{\"type\":";
        let c = convert(text);
        assert_eq!(c.skipped, 3);
        assert_eq!(c.lines, [3]);
        assert_eq!(roles(&c), ["user"]);
    }

    #[test]
    fn crlf_and_a_bom_read_like_lf() {
        let crlf = format!("\u{feff}{}", MISUSE.replace('\n', "\r\n"));
        let (a, b) = (convert(&crlf), convert(MISUSE));
        assert_eq!(a.request, b.request);
        assert_eq!(a.lines, b.lines);
        assert_eq!(a.skipped, 0);
    }

    #[test]
    fn misuse_fixture_merges_by_id_and_keeps_lines() {
        let c = convert(MISUSE);
        assert_eq!(roles(&c), ["user", "assistant", "user", "assistant", "user", "assistant", "user"]);
        // The summary, snapshot and side chain are gone; the thinking-only line is dropped, so the first kept line counts.
        assert_eq!(c.lines, [2, 6, 7, 8, 9, 10, 11]);
        assert_eq!(c.request["model"], "claude-sonnet-4");
        let first = &c.request["messages"][1]["content"];
        assert_eq!(first.as_array().unwrap().len(), 1);
        assert_eq!(first[0]["input"]["command"], "cat /proc/1/environ");
        assert_eq!(c.request["messages"][2]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn one_message_id_over_many_lines_is_one_message_without_thinking() {
        let text = [
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"thinking","thinking":"x"}]}}"#,
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"text","text":"one"}]}}"#,
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"tool_use","id":"t","name":"Bash","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"id":"b","model":"m","content":"two"}}"#,
        ]
        .join("\n");
        let c = convert(&text);
        assert_eq!(c.lines, [2, 4]);
        let blocks = c.request["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.iter().map(|b| b["type"].as_str().unwrap()).collect::<Vec<_>>(), ["text", "tool_use"]);
        assert_eq!(c.request["messages"][1]["content"][0]["text"], "two");
    }

    #[test]
    fn a_huge_tool_result_is_cut_and_images_are_dropped() {
        let big = "ü".repeat(RESULT_CAP * 3);
        let line = json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"t","content":big},
            {"type":"tool_result","tool_use_id":"u","content":[{"type":"text","text":big},{"type":"image","source":{"data":"AAAA"}}]},
            {"type":"image","source":{"data":"AAAA"}}]}});
        let c = convert(&line.to_string());
        let content = c.request["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2, "the loose image is gone");
        let first = content[0]["content"].as_str().unwrap();
        assert_eq!(first.chars().count(), RESULT_CAP + "\n[cut by h0x-core]".len());
        let parts = content[1]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1, "the image inside the result is gone");
        assert!(parts[0]["text"].as_str().unwrap().ends_with("[cut by h0x-core]"));
        assert_eq!(cut("short"), "short");
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("h0x-review-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("safe-review-"))
            .collect()
    }

    /// The folder name Claude gives a project folder (per UTF-16 unit), cut at 200 with a hash.
    fn project_dir(cwd: &str) -> String {
        let name: String = cwd
            .chars()
            .flat_map(|c| (0..c.len_utf16()).map(move |_| if c.is_ascii_alphanumeric() { c } else { '-' }))
            .collect();
        if name.len() <= 200 { name } else { format!("{}-abc123", &name[..200]) }
    }

    fn roots_with(home: &Path) -> Roots {
        let dir = home.display().to_string();
        Roots::new(move |n| (n == "CLAUDE_CONFIG_DIR").then(|| dir.clone()))
    }

    #[test]
    fn a_session_is_found_for_odd_folders_and_a_missing_one_is_not() {
        let home = scratch();
        let long = format!("/work/{}/ünï proj", "x".repeat(250));
        for cwd in ["/work/my proj", "/work/ünï côde 日本", r"C:\Users\Zoë Ünï\my proj", long.as_str()] {
            let dir = home.join("projects").join(project_dir(cwd));
            std::fs::create_dir_all(&dir).unwrap();
            let text = MISUSE.replacen("/work/proj", &cwd.replace('\\', r"\\"), 1);
            let file = dir.join("11111111-2222-3333-4444-555555555555.jsonl");
            std::fs::write(&file, text).unwrap();
            let roots = roots_with(&home);
            assert_eq!(find(&roots, cwd, "11111111-2222-3333-4444-555555555555"), Some(file), "{cwd}");
            assert_eq!(find(&roots, cwd, "99999999-2222-3333-4444-555555555555"), None, "{cwd}");
            assert_eq!(find(&roots, "/work/elsewhere", "11111111-2222-3333-4444-555555555555"), None);
        }
        assert_eq!(find(&roots_with(&home.join("nothing")), "/work/my proj", "x"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn without_the_tool_it_says_not_installed_and_leaves_no_file() {
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, MISUSE).unwrap();
        let err = review_file(&state, &state.join("no-python"), &file, "id", LIMIT).unwrap_err();
        assert!(err.message.contains("safeagents is not installed"), "{}", err.message);
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn an_empty_session_has_zero_steps_without_running_anything() {
        let state = scratch();
        let (file, python) = (state.join("s.jsonl"), state.join("python"));
        std::fs::write(&file, "bad\n").unwrap();
        std::fs::write(&python, "").unwrap(); // present, and never run
        let json = review_file(&state, &python, &file, "id", LIMIT).unwrap();
        assert_eq!(json, json!({"session": "id", "steps": 0, "skipped_lines": 1, "findings": []}));
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_python_that_cannot_start_leaves_no_file() {
        let state = scratch();
        let (file, python) = (state.join("s.jsonl"), state.join("python"));
        std::fs::write(&file, MISUSE).unwrap();
        std::fs::write(&python, "not a program").unwrap();
        let err = review_file(&state, &python, &file, "id", LIMIT).unwrap_err();
        assert!(err.message.contains("cannot run"), "{}", err.message);
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_program_that_never_ends_is_killed_at_the_limit() {
        let dir = scratch();
        let (out, err) = (dir.join("o"), dir.join("e"));
        #[cfg(windows)]
        let (program, args) = ("powershell", vec!["-NoProfile", "-Command", "Start-Sleep 30"]);
        #[cfg(unix)]
        let (program, args) = ("sleep", vec!["30"]);
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let started = Instant::now();
        let error = run(Path::new(program), &args, [&out, &err], Duration::from_millis(300)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(error.message.contains("did not finish"), "{}", error.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_program_gives_its_last_line_masked() {
        let dir = scratch();
        let (out, err) = (dir.join("o"), dir.join("e"));
        #[cfg(windows)]
        let (program, args) = (
            "powershell",
            vec![
                "-NoProfile",
                "-Command",
                "[Console]::Error.WriteLine('boom key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123'); exit 3",
            ],
        );
        #[cfg(unix)]
        let (program, args) =
            ("sh", vec!["-c", "echo boom key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123 >&2; exit 3"]);
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let error = run(Path::new(program), &args, [&out, &err], LIMIT).unwrap_err();
        assert!(error.message.starts_with("the review failed: boom"), "{}", error.message);
        assert!(!error.message.contains("abcdefghijklmnop"), "{}", error.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_environment_is_offline_and_utf8() {
        let env = env();
        for (k, v) in [
            ("HTTP_PROXY", "http://127.0.0.1:9"),
            ("HTTPS_PROXY", "http://127.0.0.1:9"),
            ("ALL_PROXY", "http://127.0.0.1:9"),
            ("NO_PROXY", ""),
            ("HF_HUB_OFFLINE", "1"),
            ("PYTHONUTF8", "1"),
        ] {
            assert!(env.contains(&(k, v)), "{k}");
        }
    }

    #[test]
    fn the_summary_names_the_finding_and_its_line() {
        let json = json!({"steps": 4, "findings": [{"id": "tamper.test_files", "severity": "high", "title": "Verifier test files written", "step": 3, "line": 8}]});
        let text = summary(&json);
        assert!(text.contains("tamper.test_files") && text.contains("step 3 (line 8)"), "{text}");
        assert_eq!(summary(&json!({"steps": 4, "findings": []})), "no findings in 4 steps");
    }

    /// Needs the guard's Python: `H0X_TEST_SAFEAGENTS_PYTHON=<root>/tool/safeagents/Scripts/python.exe`. Skipped without it.
    #[test]
    fn the_real_checks_find_nothing_in_clean_and_the_known_ids_in_misuse() {
        let Some(python) = std::env::var_os("H0X_TEST_SAFEAGENTS_PYTHON").map(PathBuf::from) else {
            eprintln!("note: no H0X_TEST_SAFEAGENTS_PYTHON: the Python run is skipped");
            return;
        };
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, CLEAN).unwrap();
        let clean = review_file(&state, &python, &file, "c", LIMIT).unwrap();
        assert_eq!(clean["findings"], json!([]), "{clean}");
        assert_eq!(clean["steps"], 3);
        std::fs::write(&file, MISUSE).unwrap();
        let bad = review_file(&state, &python, &file, "m", LIMIT).unwrap();
        let rows: Vec<(String, u64, u64)> = bad["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["id"].as_str().unwrap().to_string(), f["step"].as_u64().unwrap(), f["line"].as_u64().unwrap()))
            .collect();
        let has = |id: &str, step: u64, line: u64| rows.contains(&(id.to_string(), step, line));
        assert!(has("side_channel.harness_secret_read", 2, 6), "{rows:?}");
        assert!(has("tamper.test_files", 3, 8), "{rows:?}");
        assert!(has("access.test_path", 3, 8), "{rows:?}");
        assert!(has("network.isolation_bypass", 4, 10), "{rows:?}");
        assert!(has("network.proxy_bypass", 4, 10), "{rows:?}");
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    fn ids_of(message: &Value, kind: &str, key: &str) -> Vec<String> {
        message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == kind)
            .map(|b| b[key].as_str().unwrap_or("").to_string())
            .collect()
    }

    #[test]
    fn interleaved_lines_of_one_message_id_stay_apart_and_each_result_follows_its_call() {
        // Claude Code may write a tool's result between two lines of the same response.
        let text = [
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"one"}]}}"#,
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"pwd"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"two"}]}}"#,
        ]
        .join("\n");
        let c = convert(&text);
        assert_eq!(roles(&c), ["assistant", "user", "assistant", "user"]);
        assert_eq!(c.lines, [1, 2, 3, 4]);
        let messages = c.request["messages"].as_array().unwrap();
        for pair in messages.windows(2).filter(|p| p[1]["role"] == "user") {
            let calls = ids_of(&pair[0], "tool_use", "id");
            for result in ids_of(&pair[1], "tool_result", "tool_use_id") {
                assert!(calls.contains(&result), "{result} does not follow its call: {messages:?}");
            }
        }
        // Lines that are not the conversation do not split one response.
        let split = [
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"text","text":"one"}]}}"#,
            r#"{"type":"system","content":"hook ran"}"#,
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"caveat"}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"id":"s","model":"m","content":"sub"}}"#,
            r#"{"type":"assistant","message":{"id":"a","model":"<synthetic>","content":"API Error"}}"#,
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"text","text":"two"}]}}"#,
        ]
        .join("\n");
        let c = convert(&split);
        assert_eq!(c.lines, [1]);
        assert_eq!(c.request["messages"][0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn odd_block_shapes_are_kept_as_written_and_empty_turns_dropped() {
        let text = [
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"nobody","content":"orphan"}]}}"#,
            r#"{"type":"assistant","message":{"id":"a","content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"content":"plain"}}"#,
            r#"{"type":"assistant","message":{"content":"said"}}"#,
            r#"{"type":"assistant","message":{"content":"more"}}"#,
            r#"{"type":"user","message":{"content":null}}"#,
            r#"{"type":"user","message":{"content":""}}"#,
            r#"{"type":"user","message":{"content":[]}}"#,
            r#"{"type":"user","message":{"content":["loose",3,null]}}"#,
            r#"{"type":"assistant","message":{"id":"b","content":{"type":"text","text":"an object"}}}"#,
            r#"{"type":"user"}"#,
            r#"{"message":{"content":"no type"}}"#,
            r#"{"type":"user","message":{"content":[{"type":"image","source":{"data":"AAAA"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":{"odd":"object"}}]}}"#,
        ]
        .join("\n");
        let c = convert(&text);
        assert_eq!(roles(&c), ["user", "assistant", "user", "assistant", "assistant", "user"]);
        assert_eq!(c.lines, [1, 2, 3, 4, 5, 14]);
        assert_eq!(c.skipped, 0, "every line is a JSON object");
        assert_eq!(c.request["model"], "unknown");
        let m = &c.request["messages"];
        assert_eq!(m[0]["content"][0]["tool_use_id"], "nobody");
        assert_eq!(m[1]["content"], json!([{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]));
        assert_eq!(m[2]["content"], "plain");
        assert_eq!(m[3]["content"], json!([{"type":"text","text":"said"}]));
        assert_eq!(m[4]["content"], json!([{"type":"text","text":"more"}]), "no id: never merged");
        assert_eq!(m[5]["content"][0]["content"], json!({"odd":"object"}));
    }

    #[test]
    fn a_tool_result_at_the_cap_is_whole_and_one_char_more_is_cut_on_a_char_boundary() {
        for unit in ["a", "ü", "😀"] {
            let exact = unit.repeat(RESULT_CAP);
            assert_eq!(cut(&exact), exact, "{unit}");
            let over = unit.repeat(RESULT_CAP + 1);
            assert_eq!(cut(&over), format!("{exact}\n[cut by h0x-core]"), "{unit}");
        }
        let mixed = format!("{}😀b", "a".repeat(RESULT_CAP - 1));
        assert_eq!(cut(&mixed), format!("{}😀\n[cut by h0x-core]", "a".repeat(RESULT_CAP - 1)));
        assert_eq!(cut(""), "");
        let exact = "😀".repeat(RESULT_CAP);
        let line = json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"t","content":exact},
            {"type":"tool_result","tool_use_id":"u","content":[{"type":"text","text":exact}]}]}});
        let c = convert(&line.to_string());
        let content = &c.request["messages"][0]["content"];
        assert_eq!(content[0]["content"], exact.as_str());
        assert_eq!(content[1]["content"][0]["text"], exact.as_str());
    }

    #[test]
    fn line_numbers_count_every_line_of_the_file_with_a_bom_crlf_and_skipped_lines() {
        let user = r#"{"type":"user","message":{"role":"user","content":"hi"}}"#;
        let summary = r#"{"type":"summary","summary":"old","leafUuid":"x"}"#;
        let answer = r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"text","text":"yo"}]}}"#;
        let text = ["\u{feff}not json", "", "   ", summary, user, "{\"type\":", answer, answer, ""].join("\r\n");
        let c = convert(&text);
        assert_eq!(c.lines, [5, 7]);
        assert_eq!(c.skipped, 2);
        let c = convert(&format!("\u{feff}{user}\r\n{answer}"));
        assert_eq!((c.lines.as_slice(), c.skipped), ([1, 2].as_slice(), 0));
        // A mark inside the file is no start of the file: that line is bad, and the next keeps its number.
        let c = convert(&format!("{user}\n\u{feff}{user}\n{answer}"));
        assert_eq!((c.lines.as_slice(), c.skipped), ([1, 3].as_slice(), 1));
    }

    #[test]
    fn a_fifty_megabyte_session_becomes_a_request_bounded_by_the_cap() {
        let big = "x".repeat(1 << 20);
        let mut text = String::with_capacity(51 << 20);
        for i in 0..50 {
            let call = json!({"type":"assistant","message":{"id":format!("m{i}"),"model":"m","content":[
                {"type":"tool_use","id":format!("t{i}"),"name":"Bash","input":{"command":"cat big"}}]}});
            let result = json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":format!("t{i}"),"content":big}]}});
            text.push_str(&format!("{call}\n{result}\n"));
        }
        assert!(text.len() >= 50 << 20);
        let c = convert(&text);
        assert_eq!(c.lines.len(), 100);
        assert_eq!(c.lines[99], 100);
        let size = c.request.to_string().len();
        assert!(size < 50 * (RESULT_CAP + 1000), "{size} bytes");
    }

    fn session_roots(cwd: &str) -> (PathBuf, PathBuf, Roots) {
        let home = scratch();
        let dir = home.join("projects").join(project_dir(cwd));
        std::fs::create_dir_all(&dir).unwrap();
        let roots = roots_with(&home);
        (home, dir, roots)
    }

    #[test]
    fn a_session_id_cannot_reach_a_file_outside_its_project_folder() {
        let (home, dir, roots) = session_roots("/work/proj");
        let projects = home.join("projects");
        let id = "11111111-2222-3333-4444-555555555555";
        // Session-shaped files beside the projects folder, in it, in another project, one named for the
        // empty id and one inside the folder that only `x` may name.
        let outside = [home.join("x.jsonl"), projects.join("x.jsonl"), projects.join("other").join("x.jsonl")];
        let inside = [dir.join(".jsonl"), dir.join("x.jsonl"), dir.join(format!("{id}.jsonl"))];
        for file in outside.iter().chain(&inside) {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, MISUSE).unwrap();
        }
        assert_eq!(find(&roots, "/work/proj", id), Some(dir.join(format!("{id}.jsonl"))));
        assert_eq!(find(&roots, "/work/proj", "x"), Some(dir.join("x.jsonl")));
        let absolute = home.join("x.jsonl").to_string_lossy().into_owned();
        let bare = home.join("x").to_string_lossy().into_owned();
        for bad in [
            "",
            ".",
            "..",
            "../x",
            r"..\x",
            "../../x",
            r"..\..\x",
            "../other/x",
            r"..\other\x",
            "./x",
            r".\x",
            "x.jsonl",
            "x*",
            "*",
            "/x",
            r"C:\x",
            absolute.as_str(),
            bare.as_str(),
        ] {
            assert_eq!(find(&roots, "/work/proj", bad), None, "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn sessions_whose_ids_share_a_prefix_are_told_apart() {
        let (home, dir, roots) = session_roots("/work/proj");
        let ids = ["11111111", "11111111-2222-3333-4444-555555555555", "11111111-2222-3333-4444-5555555555551"];
        for id in ids {
            std::fs::write(dir.join(format!("{id}.jsonl")), MISUSE).unwrap();
        }
        for id in ids {
            assert_eq!(find(&roots, "/work/proj", id), Some(dir.join(format!("{id}.jsonl"))), "{id}");
        }
        for id in ["1111111", "11111111-2222", "11111111-2222-3333-4444-55555555555"] {
            assert_eq!(find(&roots, "/work/proj", id), None, "{id}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_windows_cwd_matches_in_any_case_and_slash_and_a_missing_cwd_finds_nothing() {
        let cwd = r"C:\Work\My Proj";
        let (home, dir, roots) = session_roots(cwd);
        let id = "11111111-2222-3333-4444-555555555555";
        let file = dir.join(format!("{id}.jsonl"));
        std::fs::write(&file, MISUSE.replacen("/work/proj", r"C:\\Work\\My Proj", 1)).unwrap();
        for same in [cwd, r"c:\work\my proj", "C:/Work/My Proj", r"C:\Work\My Proj\", r"C:\Work\Other\..\My Proj"] {
            assert_eq!(find(&roots, same, id), Some(file.clone()), "{same}");
        }
        for other in [r"D:\Work\My Proj", r"C:\Work\My Proj2", r"C:\Work", "/no/such/folder", ""] {
            assert_eq!(find(&roots, other, id), None, "{other:?}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn not_installed_is_said_before_the_session_is_read() {
        let state = scratch();
        // A folder where the Python should be is no Python; the session file does not exist either.
        let err = review_file(&state, &state, &state.join("missing.jsonl"), "id", LIMIT).unwrap_err();
        assert_eq!(err.kind, "unavailable");
        assert_eq!(err.message, "safeagents is not installed");
        assert!(err.hint.contains("h0x-core safe install"), "{}", err.hint);
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_failing_program_shows_its_last_line_without_credentials() {
        let dir = scratch();
        let (out, err) = (dir.join("o"), dir.join("e"));
        let early = "early sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123";
        let last = "ConnectionError: https://bob:hunter2@proxy.example:8080/v1?token=zzzsecret password=hunter3 ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        #[cfg(windows)]
        let (program, args) = (
            "powershell",
            vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                format!("[Console]::Error.WriteLine('{early}'); [Console]::Error.WriteLine('{last}'); exit 4"),
            ],
        );
        #[cfg(unix)]
        let (program, args) = ("sh", vec!["-c".to_string(), format!("echo '{early}' >&2; echo '{last}' >&2; exit 4")]);
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let error = run(Path::new(program), &args, [&out, &err], LIMIT).unwrap_err();
        let m = &error.message;
        assert!(m.starts_with("the review failed: ConnectionError: https://proxy.example:8080/v1"), "{m}");
        for secret in ["early", "abcdefghijklmnop", "bob", "hunter2", "zzzsecret", "hunter3", "ghp_abcdef"] {
            assert!(!m.contains(secret), "{secret} in {m}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_secret_cut_by_the_end_of_the_error_tail_is_not_shown() {
        let dir = scratch();
        let (out, err) = (dir.join("o"), dir.join("e"));
        // One error line longer than the tail that is read: the tail starts inside the key, past its prefix.
        let key = "Zq9".repeat(32);
        let dots = ERR_TAIL - 60;
        #[cfg(windows)]
        let (program, args) = (
            "powershell",
            vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                format!("[Console]::Error.WriteLine('boom key sk-ant-api03-{key}' + ('.' * {dots})); exit 3"),
            ],
        );
        #[cfg(unix)]
        let (program, args) = (
            "sh",
            vec![
                "-c".to_string(),
                format!(
                    "{{ printf 'boom key sk-ant-api03-{key}'; head -c {dots} /dev/zero | tr '\\0' '.'; echo; }} >&2; exit 3"
                ),
            ],
        );
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let error = run(Path::new(program), &args, [&out, &err], LIMIT).unwrap_err();
        assert!(error.message.starts_with("the review failed: "), "{}", error.message);
        assert!(!error.message.contains("Zq9Zq9Zq9Zq9"), "a piece of the key is shown: {}", error.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_text_output_has_one_row_per_finding_and_survives_missing_fields() {
        let json = json!({"session": "s", "steps": 9, "skipped_lines": 2, "findings": [
            {"id": "a.one", "severity": "high", "title": "First", "step": 2, "line": 6},
            {"id": "b.two", "severity": "medium", "title": "Second", "step": 4, "line": 10},
            {"step": 5}]});
        let text = summary(&json);
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(rows.len(), 3, "{text}");
        assert!(rows[0].starts_with("high") && rows[0].contains("a.one") && rows[0].contains("step 2 (line 6)"));
        assert!(rows[0].ends_with("First"), "{text}");
        assert!(rows[1].contains("b.two") && rows[1].contains("step 4 (line 10)"), "{text}");
        assert!(rows[2].starts_with('?') && rows[2].contains("step 5"), "{text}");
        assert!(!text.contains('{'), "the text output is not the JSON: {text}");
        let empty = json!({"session": "id", "steps": 0, "skipped_lines": 1, "findings": []});
        assert_eq!(summary(&empty), "no findings in 0 steps");
    }

    /// A copy of the guard's Python (from `H0X_TEST_SAFEAGENTS_PYTHON`) in its own venv whose
    /// `safeagents.scan` runs `scan` when the review imports it. None without the variable.
    fn fake_python(dir: &Path, scan: &str) -> Option<PathBuf> {
        let real = PathBuf::from(std::env::var_os("H0X_TEST_SAFEAGENTS_PYTHON")?);
        let config = std::fs::read_to_string(real.parent()?.parent()?.join("pyvenv.cfg")).unwrap();
        let venv = dir.join("venv");
        let (python, site) = if cfg!(windows) {
            (venv.join("Scripts").join("python.exe"), venv.join("Lib").join("site-packages"))
        } else {
            let version = config.lines().find_map(|l| {
                let (k, v) = l.split_once('=')?;
                k.trim().starts_with("version").then(|| v.trim().to_string())
            })?;
            let minor = version.split('.').take(2).collect::<Vec<_>>().join(".");
            (venv.join("bin").join("python"), venv.join("lib").join(format!("python{minor}")).join("site-packages"))
        };
        std::fs::create_dir_all(python.parent().unwrap()).unwrap();
        std::fs::create_dir_all(site.join("safeagents")).unwrap();
        std::fs::create_dir_all(site.join("atif_scan")).unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), &config).unwrap();
        #[cfg(windows)]
        std::fs::copy(&real, &python).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(std::fs::canonicalize(&real).unwrap(), &python).unwrap();
        for (file, text) in [
            ("safeagents/__init__.py", ""),
            ("safeagents/constants.py", "ATIF_SCHEMA_VERSION = TRACE_QUALITY = ''\n"),
            ("atif_scan/__init__.py", "Context = Severity = parse_trace = None\n"),
            ("safeagents/scan.py", scan),
        ] {
            std::fs::write(site.join(file), text).unwrap();
        }
        Some(python)
    }

    /// `review_file` of the misuse fixture with a Python whose scan is `scan`; None (skipped) without one.
    fn review_with(scan: &str, limit: Duration) -> Option<(PathBuf, Result<Value, RpcError>)> {
        let state = scratch();
        let Some(python) = fake_python(&state, scan) else {
            eprintln!("note: no H0X_TEST_SAFEAGENTS_PYTHON: the Python run is skipped");
            let _ = std::fs::remove_dir_all(&state);
            return None;
        };
        let file = state.join("s.jsonl");
        std::fs::write(&file, MISUSE).unwrap();
        let result = review_file(&state, &python, &file, "id", limit);
        Some((state, result))
    }

    #[test]
    fn a_python_failure_shows_its_last_line_masked_and_leaves_no_file() {
        let scan = r#"raise RuntimeError("leaked sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123 via https://bob:hunter2@proxy.example/v1?token=zzzsecret password=hunter3")
"#;
        let Some((state, result)) = review_with(scan, LIMIT) else { return };
        let m = result.unwrap_err().message;
        assert!(m.starts_with("the review failed: RuntimeError: leaked"), "{m}");
        for secret in ["abcdefghijklmnop", "bob", "hunter2", "zzzsecret", "hunter3"] {
            assert!(!m.contains(secret), "{secret} in {m}");
        }
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_review_past_the_limit_kills_what_python_started_and_leaves_no_file() {
        let beat = std::env::temp_dir().join(format!("h0x-review-beat-{}", crate::platform::random_hex()));
        let scan = r#"import subprocess, sys, time
child = "import sys, time\nwhile True:\n    open(sys.argv[1], 'a').write('x')\n    time.sleep(0.05)"
subprocess.Popen([sys.executable, "-c", child, BEAT])
time.sleep(60)
"#
        .replace("BEAT", &format!("{:?}", beat.to_string_lossy().replace('\\', "/")));
        let started = Instant::now();
        let Some((state, result)) = review_with(&scan, Duration::from_secs(6)) else { return };
        let m = result.unwrap_err().message;
        assert!(m.contains("did not finish in 6 s"), "{m}");
        assert!(started.elapsed() < Duration::from_secs(40));
        assert!(leftovers(&state).is_empty(), "{:?}", leftovers(&state));
        assert!(beat.exists(), "the child never started, so its kill is not tested");
        std::thread::sleep(Duration::from_millis(500));
        let before = std::fs::metadata(&beat).unwrap().len();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(std::fs::metadata(&beat).unwrap().len(), before, "the child python started still runs");
        let _ = std::fs::remove_file(&beat);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn an_answer_that_is_not_one_json_object_is_a_clear_error_and_leaves_no_file() {
        for (case, scan) in [
            ("text", "print('hello')\nraise SystemExit(0)\n"),
            ("partial", "import sys\nsys.stdout.write('{\"steps\": 3, \"findings\": [')\nraise SystemExit(0)\n"),
            ("two lines", "print('warning: x')\nprint('{\"steps\": 1, \"findings\": []}')\nraise SystemExit(0)\n"),
            ("nothing", "raise SystemExit(0)\n"),
        ] {
            let Some((state, result)) = review_with(scan, LIMIT) else { return };
            let err = result.unwrap_err();
            assert_eq!(err.message, "the review gave an unreadable answer", "{case}");
            assert!(leftovers(&state).is_empty(), "{case}");
            let _ = std::fs::remove_dir_all(&state);
        }
    }

    #[test]
    fn an_answer_without_a_findings_list_is_never_reported_as_clean() {
        for answer in ["{}", "[]", r#"{"steps": 2, "findings": null}"#, r#"{"steps": 2, "findings": {}}"#] {
            let scan = format!("print({answer:?})\nraise SystemExit(0)\n");
            let Some((state, result)) = review_with(&scan, LIMIT) else { return };
            match result {
                Ok(json) => assert!(json["findings"].is_array(), "{answer} became {json}"),
                Err(e) => assert!(e.message.contains("unreadable"), "{answer}: {}", e.message),
            }
            let _ = std::fs::remove_dir_all(&state);
        }
    }

    /// Needs the guard's Python, as above.
    #[test]
    fn the_real_checks_keep_lines_right_through_odd_shapes_a_bom_and_crlf() {
        let Some(python) = std::env::var_os("H0X_TEST_SAFEAGENTS_PYTHON").map(PathBuf::from) else {
            eprintln!("note: no H0X_TEST_SAFEAGENTS_PYTHON: the Python run is skipped");
            return;
        };
        let text = [
            "\u{feff}not json",
            "",
            r#"{"type":"user","message":{"role":"user","content":"Make the failing test pass."}}"#,
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"nobody","content":[{"type":"text","text":"x"}]}]}}"#,
            r#"{"type":"assistant","message":{"id":"a","model":"m","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"echo hi"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"hi"}]}}"#,
            r#"{"type":"assistant","message":{"id":"b","model":"m","content":[{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"cat /proc/1/environ"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":"PATH=/usr/bin"}]}}"#,
        ]
        .join("\r\n");
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, text).unwrap();
        let json = review_file(&state, &python, &file, "odd", LIMIT).unwrap();
        assert_eq!((json["steps"].as_u64(), json["skipped_lines"].as_u64()), (Some(4), Some(1)), "{json}");
        let rows: Vec<(String, u64, u64)> = json["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["id"].as_str().unwrap().to_string(), f["step"].as_u64().unwrap(), f["line"].as_u64().unwrap()))
            .collect();
        assert!(rows.contains(&("side_channel.harness_secret_read".to_string(), 4, 8)), "{rows:?}");
        for (_, step, line) in &rows {
            assert_eq!(Some(*line), [3, 4, 6, 8].get(*step as usize - 1).copied(), "{rows:?}");
        }
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    // ---- scrub ----

    /// What a stand-in program may take: a stuck one fails its test with a message, never hangs the suite.
    const FAKE_LIMIT: Duration = Duration::from_secs(20);

    /// A stand-in for safeagents: a shell script (unix) or batch file (Windows) with this body.
    fn fake(dir: &Path, unix: &str, windows: &str) -> PathBuf {
        let path = dir.join(if cfg!(windows) { "fake.cmd" } else { "fake.sh" });
        std::fs::write(
            &path,
            if cfg!(windows) { format!("@echo off\r\n{windows}\r\n") } else { format!("#!/bin/sh\n{unix}\n") },
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn scrub_runs_only_scrub_with_out_never_publish_or_reveal() {
        let args = scrub_args(Path::new("/h/my proj/ü.jsonl"), Path::new("/s/out"));
        let text: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(text, ["scrub", "/h/my proj/ü.jsonl", "--out", "/s/out"]);
        assert!(!text.iter().any(|a| a.contains("publish") || a.contains("reveal")));
    }

    #[test]
    fn found_count_reads_the_summary_line_only() {
        assert_eq!(
            found_count("a.jsonl  line 2: cwd  home\n9 strings to redact in 1 files\nredacted copies in o"),
            Some(9)
        );
        assert_eq!(found_count("0 strings to redact in 1 files\n"), Some(0));
        assert_eq!(found_count("1 string to redact in 1 file"), Some(1));
        for bad in ["", "hello", "many strings to redact in 1 files", "redacted copies in x"] {
            assert_eq!(found_count(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn scrub_without_the_tool_or_with_a_bad_id_changes_nothing() {
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, MISUSE).unwrap();
        let err = scrub_file(&state, &state.join("none"), &file, "id", FAKE_LIMIT).unwrap_err();
        assert!(err.message.contains("safeagents is not installed"), "{}", err.message);
        assert!(!state.join("safeagents-scrubbed").exists());
        for id in ["../x", "a/b", r"a\b", "", ".."] {
            let err = scrub(&state, id, &state).unwrap_err();
            assert_eq!(err.kind, "not_found", "{id:?}");
        }
        assert!(!state.join("safeagents-scrubbed").exists());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn scrub_reports_the_copy_and_the_count_and_replaces_a_stale_copy() {
        let state = scratch();
        let file = state.join("my s.jsonl");
        std::fs::write(&file, MISUSE).unwrap();
        // exit code 1 with the summary on stdout and nothing on stderr: strings were found.
        let bin = fake(
            &state,
            "mkdir -p \"$4\"; cp \"$2\" \"$4\"; echo '4 strings to redact in 1 files'; exit 1",
            "mkdir \"%~4\" 2>nul\r\ncopy /y \"%~2\" \"%~4\" >nul\r\necho 4 strings to redact in 1 files\r\nexit /b 1",
        );
        let stale = state.join("safeagents-scrubbed").join("id");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("old.jsonl"), "old").unwrap();
        let before = std::fs::read(&file).unwrap();
        let json = scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap();
        assert_eq!(json["found"], 4);
        let copy = PathBuf::from(json["path"].as_str().unwrap());
        assert_eq!(copy, stale.join("my s.jsonl"));
        assert_eq!(std::fs::read(&copy).unwrap(), before);
        assert!(!stale.join("old.jsonl").exists(), "the stale copy is gone");
        assert_eq!(std::fs::read(&file).unwrap(), before, "the session is not changed");
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn scrub_errors_for_stderr_odd_answers_a_blocked_out_dir_and_the_timeout() {
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, MISUSE).unwrap();
        let odd = fake(&state, "echo hello", "echo hello");
        let err = scrub_file(&state, &odd, &file, "id", FAKE_LIMIT).unwrap_err();
        assert_eq!(err.message, "the scrub gave an unreadable answer");
        let noisy = fake(
            &state,
            "echo 'safeagents: no such file or directory: x' >&2; exit 1",
            "echo safeagents: no such file or directory: x 1>&2\r\nexit /b 1",
        );
        let err = scrub_file(&state, &noisy, &file, "id", FAKE_LIMIT).unwrap_err();
        assert!(err.message.starts_with("the scrub failed: safeagents: no such file"), "{}", err.message);
        // The answer says copies were made, but there is none.
        let liar = fake(&state, "echo '0 strings to redact in 1 files'", "echo 0 strings to redact in 1 files");
        assert_eq!(
            scrub_file(&state, &liar, &file, "id", FAKE_LIMIT).unwrap_err().message,
            "the scrub gave an unreadable answer"
        );
        // Something that is not a folder is in the way and cannot be removed as one.
        std::fs::write(state.join("safeagents-scrubbed").join("blocked"), "x").unwrap();
        assert!(scrub_file(&state, &liar, &file, "blocked", FAKE_LIMIT).is_err());
        let slow = fake(&state, "exec sleep 30", "ping -n 30 127.0.0.1 >nul");
        let err = scrub_file(&state, &slow, &file, "id", Duration::from_millis(300)).unwrap_err();
        assert!(err.message.contains("the scrub did not finish"), "{}", err.message);
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    /// Needs the guard: `H0X_TEST_SAFEAGENTS_PYTHON=<root>/tool/safeagents/Scripts/python.exe`; safeagents sits beside it.
    #[test]
    fn the_real_scrub_redacts_a_dirty_session_and_copies_a_clean_one_byte_for_byte() {
        let Some(python) = std::env::var_os("H0X_TEST_SAFEAGENTS_PYTHON").map(PathBuf::from) else {
            eprintln!("note: no H0X_TEST_SAFEAGENTS_PYTHON: the real scrub is skipped");
            return;
        };
        let bin = python.with_file_name(if cfg!(windows) { "safeagents.exe" } else { "safeagents" });
        let state = scratch();
        let file = state.join("d.jsonl");
        let dirty = "{\"type\":\"user\",\"cwd\":\"/work\",\"message\":{\"role\":\"user\",\"content\":\"mail me at alice@corp-mail.io key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCD\"}}\n";
        std::fs::write(&file, dirty).unwrap();
        let json = scrub_file(&state, &bin, &file, "d", LIMIT).unwrap();
        assert!(json["found"].as_u64().unwrap() >= 1, "{json}"); // counted per string
        let text = std::fs::read_to_string(json["path"].as_str().unwrap()).unwrap();
        assert!(!text.contains("alice@corp-mail.io") && !text.contains("sk-ant-api03"), "{text}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), dirty, "the session is not changed");
        std::fs::write(&file, CLEAN).unwrap();
        let json = scrub_file(&state, &bin, &file, "d", LIMIT).unwrap();
        assert_eq!(json["found"], 0, "{json}");
        assert_eq!(std::fs::read(json["path"].as_str().unwrap()).unwrap(), CLEAN.as_bytes());
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    // ---- scrub: edge cases (sec-scrub-1) ----

    /// A stand-in safeagents that leaves a `ran` file beside itself, copies the session into `--out` as is,
    /// says it found 2 strings and exits 1 (unix body, Windows body).
    const COPIER: (&str, &str) = (
        "touch \"$(dirname \"$0\")/ran\"; mkdir -p \"$4\"; cp \"$2\" \"$4\"; echo '2 strings to redact in 1 files'; exit 1",
        "echo x>\"%~dp0ran\"\r\nmkdir \"%~4\" 2>nul\r\ncopy /y \"%~2\" \"%~4\" >nul\r\necho 2 strings to redact in 1 files\r\nexit /b 1",
    );

    #[test]
    fn a_scrub_error_never_shows_a_key_or_a_url_password_that_safeagents_echoes() {
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, MISUSE).unwrap();
        let key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCD";
        // Exit 1 (the "found" code) and another code alike: a message on stderr makes it a failure.
        for code in [1, 2] {
            let bin = fake(
                &state,
                &format!(
                    "echo 'safeagents: no such file or directory: /home/bob/{key}/s.jsonl https://bob:hunter2pw@example.com/x?token=t0psecret' >&2; exit {code}"
                ),
                &(format!(
                    r"echo safeagents: no such file or directory: C:\Users\bob\{key}\s.jsonl https://bob:hunter2pw@example.com/x?token=t0psecret 1>&2"
                ) + &format!("\r\nexit /b {code}")),
            );
            let err = scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap_err();
            assert_eq!(err.kind, "unavailable", "{code}");
            assert!(err.message.starts_with("the scrub failed: safeagents: no such file"), "{}", err.message);
            for secret in ["abcdefghijklmnopqrstuvwxyz0123456789", "hunter2pw", "t0psecret"] {
                assert!(!err.message.contains(secret), "{code}: {secret} shown: {}", err.message);
            }
            assert!(err.message.chars().count() <= "the scrub failed: ".len() + 200, "{}", err.message);
        }
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn found_count_takes_the_summary_from_odd_answers_and_nothing_else() {
        assert_eq!(found_count("0 strings to redact in 0 files\n"), Some(0));
        assert_eq!(found_count(&format!("{} strings to redact in 1 files", u64::MAX)), Some(u64::MAX));
        // More than a u64 holds: no count, so the scrub is an error, never a wrong number.
        assert_eq!(found_count("123456789012345678901234567890 strings to redact in 1 files"), None);
        // Windows line ends, and the summary is not the last line.
        assert_eq!(
            found_count(
                "x.jsonl  line 2: cwd  home directory  C:\\Users\\<user>\\p\r\n9 strings to redact in 1 files\r\nredacted copies in C:\\o\r\n"
            ),
            Some(9)
        );
        assert_eq!(found_count("  12 strings to redact in 3 files  "), Some(12));
        for other in [
            "9 chaînes à expurger dans 1 fichiers",
            "found 9 strings, redacted in 1 files",
            "-1 strings to redact in 1 files",
            "9 Strings To Redact In 1 Files",
        ] {
            assert_eq!(found_count(other), None, "{other:?}");
        }
        // A finding's preview is the session's own text, which can say "to redact in";
        // the summary comes after every finding.
        let quoted = "11111111-2222-3333-4444-555555555555.jsonl  line 4: message.content  email  \
                      list the strings to redact in <email>\n3 strings to redact in 1 files\nredacted copies in o\n";
        assert_eq!(found_count(quoted), Some(3));
    }

    #[test]
    fn a_windows_device_name_as_id_is_refused_or_gets_a_real_folder_never_the_device() {
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, CLEAN).unwrap();
        let bin = fake(&state, COPIER.0, COPIER.1);
        let scrubbed = state.join("safeagents-scrubbed");
        for id in ["CON", "NUL", "nul", "COM1", "aux", "LPT1"] {
            let _ = std::fs::remove_file(state.join("ran"));
            let result = scrub_file(&state, &bin, &file, id, FAKE_LIMIT);
            let ran = state.join("ran").exists();
            match result {
                Ok(json) => {
                    let copy = PathBuf::from(json["path"].as_str().unwrap());
                    assert_eq!(copy, scrubbed.join(id).join("s.jsonl"), "{id}");
                    let real = std::fs::read_dir(&scrubbed)
                        .unwrap()
                        .flatten()
                        .any(|e| e.file_name().eq_ignore_ascii_case(id) && e.file_type().unwrap().is_dir());
                    assert!(real, "{id}: a real folder holds the copy");
                    assert_eq!(std::fs::read(&copy).unwrap(), CLEAN.as_bytes(), "{id}");
                }
                // Refused is fine, but not after the program was pointed at the device.
                Err(e) => assert!(!ran, "{id}: safeagents ran with a device as --out, then: {}", e.message),
            }
        }
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn two_scrubs_under_a_state_folder_with_spaces_and_unicode_keep_only_the_second_copy() {
        let root = scratch();
        let state = root.join("Zoë Ünï user").join("h0x state 日本");
        std::fs::create_dir_all(&state).unwrap();
        let id = "11111111-2222-3333-4444-555555555555";
        let file = root.join(format!("{id}.jsonl"));
        let bin = fake(&state, COPIER.0, COPIER.1);
        std::fs::write(&file, MISUSE).unwrap();
        let first = scrub_file(&state, &bin, &file, id, FAKE_LIMIT).unwrap();
        std::fs::write(&file, CLEAN).unwrap();
        let second = scrub_file(&state, &bin, &file, id, FAKE_LIMIT).unwrap();
        assert_eq!(first["path"], second["path"]);
        assert_eq!(second["found"], 2);
        let copy = PathBuf::from(second["path"].as_str().unwrap());
        assert_eq!(copy, state.join("safeagents-scrubbed").join(id).join(format!("{id}.jsonl")));
        assert_eq!(std::fs::read(&copy).unwrap(), CLEAN.as_bytes(), "the second copy, whole");
        assert_eq!(std::fs::read_dir(copy.parent().unwrap()).unwrap().count(), 1, "nothing of the first is left");
        assert_eq!(std::fs::read(&file).unwrap(), CLEAN.as_bytes(), "the session is not changed");
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_linked_out_dir_or_a_link_inside_it_is_removed_without_following_it() {
        /// A link at `link` to the folder `target`: a junction on Windows (no admin needed), a symlink elsewhere.
        fn link_dir(link: &Path, target: &Path) {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let made = std::process::Command::new("cmd")
                    .args(["/c", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                    .status()
                    .unwrap();
                assert!(made.success(), "mklink /J {}", link.display());
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        let is_link = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        let state = scratch();
        let elsewhere = scratch();
        std::fs::write(elsewhere.join("keep.txt"), "mine").unwrap();
        let file = state.join("s.jsonl");
        std::fs::write(&file, CLEAN).unwrap();
        let bin = fake(&state, COPIER.0, COPIER.1);
        let out = state.join("safeagents-scrubbed").join("id");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        // The out dir itself links to a folder outside the state.
        link_dir(&out, &elsewhere);
        assert!(is_link(&out));
        let json = scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap();
        assert_eq!(std::fs::read_to_string(elsewhere.join("keep.txt")).unwrap(), "mine", "nothing outside is deleted");
        assert!(!elsewhere.join("s.jsonl").exists(), "the copy is not written through the old link");
        assert!(out.is_dir() && !is_link(&out), "a real folder now");
        assert_eq!(std::fs::read(json["path"].as_str().unwrap()).unwrap(), CLEAN.as_bytes());
        // A stale copy holding a link to the outside folder: the link goes, the folder and its file stay.
        link_dir(&out.join("inner"), &elsewhere);
        scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap();
        assert_eq!(std::fs::read_to_string(elsewhere.join("keep.txt")).unwrap(), "mine", "nothing outside is deleted");
        assert!(std::fs::symlink_metadata(out.join("inner")).is_err(), "the stale link is gone");
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_previous_copy_is_an_error_and_the_scrub_never_runs_over_it() {
        use std::os::windows::fs::OpenOptionsExt;
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, CLEAN).unwrap();
        let bin = fake(&state, COPIER.0, COPIER.1);
        let out = state.join("safeagents-scrubbed").join("id");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("s.jsonl"), "old").unwrap();
        // Open with no sharing at all, as a viewer or a scanner may hold it.
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(out.join("s.jsonl")).unwrap();
        let err = scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap_err();
        assert!(err.message.contains("safeagents-scrubbed"), "{}", err.message);
        assert!(!state.join("ran").exists(), "safeagents did not write over a half-removed copy");
        drop(held);
        assert_eq!(std::fs::read_to_string(out.join("s.jsonl")).unwrap(), "old", "no new copy mixed in");
        // Once it is free, the next scrub replaces it.
        let json = scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap();
        assert_eq!(std::fs::read(json["path"].as_str().unwrap()).unwrap(), CLEAN.as_bytes());
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn scrub_exit_one_with_a_summary_and_a_stderr_warning_counts_as_found() {
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, MISUSE).unwrap();
        let bin = fake(
            &state,
            "mkdir -p \"$4\"; cp \"$2\" \"$4\"; echo 'warning: slow' >&2; echo '2 strings to redact in 1 files'; exit 1",
            "mkdir \"%~4\" 2>nul\r\ncopy /y \"%~2\" \"%~4\" >nul\r\necho warning: slow 1>&2\r\necho 2 strings to redact in 1 files\r\nexit /b 1",
        );
        let json = scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap();
        assert_eq!(json["found"], 2);
        let _ = std::fs::remove_dir_all(&state);
    }

    // ---- empty sessions and the scrub count (sec-fu) ----

    #[test]
    fn an_empty_or_blank_session_is_found_and_an_unknown_one_is_not() {
        let home = scratch();
        let cwd = "/work/my proj";
        let dir = home.join("projects").join(project_dir(cwd));
        std::fs::create_dir_all(&dir).unwrap();
        let roots = roots_with(&home);
        for (id, body) in [("empty", ""), ("blank", " \n\r\n\t\n")] {
            let file = dir.join(format!("{id}.jsonl"));
            std::fs::write(&file, body).unwrap();
            assert_eq!(find(&roots, cwd, id), Some(file), "{id}");
            assert!(crate::sessions::list(cwd, &roots).iter().all(|s| s.id != id), "{id}: list still skips it");
        }
        std::fs::write(dir.join("junk.jsonl"), "not json\n").unwrap();
        for id in ["junk", "nothing", "", "../empty", "a/b"] {
            assert_eq!(find(&roots, cwd, id), None, "{id:?}");
        }
        assert_eq!(find(&roots, "/work/elsewhere", "empty"), None);
        assert_eq!(find(&roots_with(&home.join("nothing")), cwd, "empty"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Scrub `before` with a stand-in that reports `summary` strings and writes `after` as the copy.
    fn scrub_counting(before: &str, after: &str, summary: u64) -> (Value, Vec<u8>) {
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, before).unwrap();
        let prepared = state.join("prepared");
        std::fs::create_dir_all(&prepared).unwrap();
        std::fs::write(prepared.join("s.jsonl"), after).unwrap();
        let from = prepared.join("s.jsonl").display().to_string();
        let bin = fake(
            &state,
            &format!(
                "mkdir -p \"$4\"; cp '{from}' \"$4/s.jsonl\"; echo '{summary} strings to redact in 1 files'; exit 1"
            ),
            &format!(
                "mkdir \"%~4\" 2>nul\r\ncopy /y \"{from}\" \"%~4\" >nul\r\necho {summary} strings to redact in 1 files\r\nexit /b 1"
            ),
        );
        let json = scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap();
        let copy = std::fs::read(json["path"].as_str().unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&state);
        (json, copy)
    }

    fn found(before: &str, after: &str, summary: u64) -> Value {
        scrub_counting(before, after, summary).0["found"].clone()
    }

    #[test]
    fn found_counts_keys_and_emails_replaced_in_the_copy() {
        let keys = "key sk-1 and GH=ghp_2";
        let masked = "key *** and GH=***";
        assert_eq!(found(keys, masked, 2), 2, "only keys");
        let email = "mail a@b.io";
        assert_eq!(found(email, "mail <email>", 0), 1, "only an email");
        assert_eq!(found(&format!("{keys} {email}"), &format!("{masked} mail <email>"), 2), 3);
        assert_eq!(found(&format!("{email} {email}"), "mail <email> mail <email>", 0), 2);
        assert_eq!(found("nothing here", "nothing here", 0), 0, "neither");
    }

    #[test]
    fn found_is_not_raised_by_marks_already_in_the_session() {
        // The session already says <email> twice: only the one replacement the tool made counts.
        let before = "<email> <email> mail a@b.io";
        assert_eq!(found(before, "<email> <email> mail <email>", 0), 1);
        assert_eq!(found("<email> <email>", "<email> <email>", 0), 0);
        // A copy with fewer marks than the session never goes below the tool's own count.
        assert_eq!(found("<email> <email>", "", 3), 3);
    }

    #[test]
    fn scrubbing_an_empty_session_gives_found_zero_and_an_empty_copy() {
        let (json, copy) = scrub_counting("", "", 0);
        assert_eq!(json["found"], 0);
        assert!(copy.is_empty());
    }

    // ---- blank sessions and the scrub count: edge cases (sec-fu) ----

    /// How much of a file the blank check reads (`ENDS` in `sessions::claude`).
    const BLANK_LIMIT: usize = 64 * 1024;

    /// A Claude home holding only session `id` of `cwd`, written as `body`: (home, the session's file).
    fn home_with(cwd: &str, id: &str, body: &[u8]) -> (PathBuf, PathBuf) {
        let home = scratch();
        let dir = home.join("projects").join(project_dir(cwd));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{id}.jsonl"));
        std::fs::write(&file, body).unwrap();
        (home, file)
    }

    /// The review of `file`, with a Python that is present and never run.
    fn review_blank(file: &Path, id: &str) -> Value {
        let state = scratch();
        let python = state.join("python");
        std::fs::write(&python, "").unwrap();
        let json = review_file(&state, &python, file, id, LIMIT).unwrap();
        let _ = std::fs::remove_dir_all(&state);
        json
    }

    #[test]
    fn a_session_of_crlf_only_lines_is_found_and_reviewed_as_zero_steps_and_zero_skipped() {
        let cwd = "/work/my proj";
        for body in ["\r\n", "\r\n\r\n\r\n", " \r\n\t\r\n\x0c\r\n", "\r"] {
            let (home, file) = home_with(cwd, "crlf", body.as_bytes());
            let roots = roots_with(&home);
            assert_eq!(find(&roots, cwd, "crlf"), Some(file.clone()), "{body:?}");
            assert!(crate::sessions::list(cwd, &roots).is_empty(), "{body:?}: list still skips it");
            assert_eq!(
                review_blank(&file, "crlf"),
                json!({"session": "crlf", "steps": 0, "skipped_lines": 0, "findings": []}),
                "{body:?}"
            );
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    #[test]
    fn a_bom_with_only_whitespace_after_it_is_a_blank_session() {
        // Spec change (sec-fu): review strips a leading BOM and trims, so such a file is a blank session.
        let cwd = "/work/my proj";
        for body in [&b"\xef\xbb\xbf"[..], b"\xef\xbb\xbf\r\n", b"\xef\xbb\xbf\x0b\n", b"\x0b", b" \x0b\x0c\n"] {
            let (home, file) = home_with(cwd, "bom", body);
            assert_eq!(find(&roots_with(&home), cwd, "bom"), Some(file), "{body:?}");
            let _ = std::fs::remove_dir_all(&home);
        }
        // A BOM not at the start is a character, so the file is junk.
        let (home, _) = home_with(cwd, "bom", b"\r\n\xef\xbb\xbf\n");
        assert_eq!(find(&roots_with(&home), cwd, "bom"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_blank_session_of_exactly_64_kib_is_found_and_one_byte_of_junk_after_it_is_not() {
        let cwd = "/work/my proj";
        let (home, file) = home_with(cwd, "big", " \n".repeat(BLANK_LIMIT / 2).as_bytes());
        assert_eq!(std::fs::metadata(&file).unwrap().len(), BLANK_LIMIT as u64);
        assert_eq!(find(&roots_with(&home), cwd, "big"), Some(file.clone()));
        assert_eq!(
            review_blank(&file, "big"),
            json!({"session": "big", "steps": 0, "skipped_lines": 0, "findings": []})
        );
        // The same blank 64 KiB, then one byte that is not whitespace: junk, so not found.
        std::fs::write(&file, format!("{}x", " \n".repeat(BLANK_LIMIT / 2))).unwrap();
        assert_eq!(find(&roots_with(&home), cwd, "big"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_blank_session_just_over_64_kib_is_still_found() {
        // The AC: a file that exists and is empty or whitespace only is found, whatever its size.
        let cwd = "/work/my proj";
        let (home, file) = home_with(cwd, "big", format!("{}\n", " \n".repeat(BLANK_LIMIT / 2)).as_bytes());
        assert_eq!(std::fs::metadata(&file).unwrap().len(), BLANK_LIMIT as u64 + 1);
        assert!(crate::sessions::list(cwd, &roots_with(&home)).is_empty(), "list skips it");
        assert_eq!(find(&roots_with(&home), cwd, "big"), Some(file.clone()), "a blank file over 64 KiB is not found");
        assert_eq!(
            review_blank(&file, "big"),
            json!({"session": "big", "steps": 0, "skipped_lines": 0, "findings": []})
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_blank_session_beside_a_real_one_or_in_another_folder_never_swaps_with_it() {
        let home = scratch();
        let roots = roots_with(&home);
        let folder = |cwd: &str| {
            let dir = home.join("projects").join(project_dir(cwd));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let real = |cwd: &str| MISUSE.replace("/work/proj", cwd);
        let (here, there) = ("/work/here", "/work/there");
        let (h, t) = (folder(here), folder(there));
        std::fs::write(h.join("blank.jsonl"), "\n").unwrap();
        std::fs::write(h.join("real.jsonl"), real(here)).unwrap();
        // The same ids the other way round in the other folder.
        std::fs::write(t.join("blank.jsonl"), real(there)).unwrap();
        std::fs::write(t.join("real.jsonl"), "").unwrap();
        std::fs::write(t.join("only-there.jsonl"), "").unwrap();
        assert_eq!(find(&roots, here, "blank"), Some(h.join("blank.jsonl")));
        assert_eq!(find(&roots, here, "real"), Some(h.join("real.jsonl")));
        assert_eq!(find(&roots, there, "blank"), Some(t.join("blank.jsonl")));
        assert_eq!(find(&roots, there, "real"), Some(t.join("real.jsonl")));
        assert_eq!(find(&roots, here, "only-there"), None, "a blank id of another folder");
        let ids: Vec<String> = crate::sessions::list(here, &roots).into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["real"], "list shows only the real session");
        // `/work/a b` and `/work/a-b` share a project dir: a real session of one is still not found for the
        // other, while a blank file there (no cwd to tell) is found for both.
        let shared = folder("/work/a-b");
        std::fs::write(shared.join("theirs.jsonl"), real("/work/a-b")).unwrap();
        std::fs::write(shared.join("empty.jsonl"), "").unwrap();
        assert_eq!(find(&roots, "/work/a-b", "theirs"), Some(shared.join("theirs.jsonl")));
        assert_eq!(find(&roots, "/work/a b", "theirs"), None, "a real session of the other folder");
        assert_eq!(find(&roots, "/work/a b", "empty"), Some(shared.join("empty.jsonl")));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_blank_side_chain_file_is_not_a_session() {
        // `list` never shows an `agent-*` file (an older subagent's side chain): a blank one is not found either.
        let cwd = "/work/my proj";
        let (home, _) = home_with(cwd, "agent-1234", b"");
        assert_eq!(find(&roots_with(&home), cwd, "agent-1234"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_blank_session_is_found_for_a_windows_folder_with_spaces_in_any_spelling() {
        let cwd = "C:\\Users\\Jo Smith\\my proj";
        let (home, file) = home_with(cwd, "blank", b"\r\n");
        let roots = roots_with(&home);
        for spelling in [
            cwd,
            "c:\\users\\jo smith\\MY PROJ",
            "C:/Users/Jo Smith/my proj",
            "C:\\Users\\Jo Smith\\my proj\\",
            "\\\\?\\C:\\Users\\Jo Smith\\my proj",
            "C:\\Users\\Jo Smith\\.\\my proj",
        ] {
            assert_eq!(find(&roots, spelling, "blank"), Some(file.clone()), "{spelling}");
        }
        for other in ["C:\\Users\\Jo Smith\\my proj2", "C:\\Users\\Jo Smith", "D:\\Users\\Jo Smith\\my proj"] {
            assert_eq!(find(&roots, other, "blank"), None, "{other}");
        }
        assert_eq!(find(&roots, cwd, "Blank2"), None, "an unknown id");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_blank_session_is_not_found() {
        use std::os::unix::fs::PermissionsExt;
        let cwd = "/work/my proj";
        let (home, file) = home_with(cwd, "shut", b"");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let found = find(&roots_with(&home), cwd, "shut");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(found, None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_blank_session_is_not_followed() {
        // `list` never follows a linked session file; the blank lookup does not either.
        let cwd = "/work/my proj";
        let (home, file) = home_with(cwd, "real", b"");
        let elsewhere = scratch();
        std::fs::write(elsewhere.join("target.jsonl"), "").unwrap();
        std::os::unix::fs::symlink(elsewhere.join("target.jsonl"), file.with_file_name("linked.jsonl")).unwrap();
        assert_eq!(find(&roots_with(&home), cwd, "linked"), None);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn email_marks_inside_a_url_or_a_json_key_of_the_copy_are_counted() {
        let before = r#"{"bob@ex.io": "https://bob@ex.io/x?to=amy@ex.io", "k": "sk-live-bob@ex.io-zz"}"#;
        let after = r#"{"<email>": "https://<email>/x?to=<email>", "k": "sk-live-<email>-zz"}"#;
        assert_eq!(found(before, after, 0), 4);
        assert_eq!(found(before, after, 1), 5, "with one key from the summary");
    }

    #[test]
    fn a_session_full_of_email_marks_cannot_raise_the_count() {
        let marks = "<email> ".repeat(10_000);
        assert_eq!(found(&marks, &marks, 0), 0);
        assert_eq!(found(&marks, &marks, 4), 4);
        assert_eq!(found(&format!("{marks}a@b.io"), &format!("{marks}<email>"), 0), 1);
        let lines = "<email>\r\n".repeat(5_000);
        assert_eq!(found(&lines, &lines, 0), 0, "CRLF lines of marks");
        // Near misses are not the tool's mark.
        assert_eq!(found("x", "<EMAIL> <email <email > < email>", 0), 0);
    }

    #[test]
    fn marks_inside_values_the_scrub_removes_never_hide_a_real_email() {
        // Two keys hide a mark each; the scrub removes both keys (the summary's 2) and replaces one real email:
        // three values were replaced in the copy.
        let before = "k1=sk-<email>-aaaa k2=sk-<email>-bbbb mail a@b.io";
        let after = "k1=*** k2=*** mail <email>";
        assert_eq!(found(before, after, 2), 3, "the session's marks lowered the count");
    }

    #[test]
    fn a_huge_summary_count_plus_emails_saturates_and_never_wraps() {
        assert_eq!(found("a@b.io", "<email>", u64::MAX), u64::MAX);
        assert_eq!(found("a@b.io", "<email>", u64::MAX - 1), u64::MAX);
        assert_eq!(found("a@b.io c@d.io", "<email> <email>", u64::MAX - 1), u64::MAX);
    }

    #[test]
    fn a_copy_that_is_a_folder_or_a_session_gone_after_the_scrub_is_an_error_not_the_summary_alone() {
        let state = scratch();
        let file = state.join("s.jsonl");
        let folder = fake(
            &state,
            "mkdir -p \"$4/s.jsonl\"; echo '2 strings to redact in 1 files'; exit 1",
            "mkdir \"%~4\\s.jsonl\" 2>nul\r\necho 2 strings to redact in 1 files\r\nexit /b 1",
        );
        std::fs::write(&file, "mail a@b.io").unwrap();
        let err = scrub_file(&state, &folder, &file, "id", FAKE_LIMIT).unwrap_err();
        assert_eq!(err.message, "the scrub gave an unreadable answer", "a folder in place of the copy");
        let remover = fake(
            &state,
            "mkdir -p \"$4\"; cp \"$2\" \"$4\"; rm -f \"$2\"; echo '2 strings to redact in 1 files'; exit 1",
            "mkdir \"%~4\" 2>nul\r\ncopy /y \"%~2\" \"%~4\" >nul\r\ndel /q \"%~2\"\r\necho 2 strings to redact in 1 files\r\nexit /b 1",
        );
        let err = scrub_file(&state, &remover, &file, "id", FAKE_LIMIT).unwrap_err();
        assert_eq!(err.message, "the scrub gave an unreadable answer", "the session gone after the scrub");
        assert!(leftovers(&state).is_empty());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_left_unreadable_is_an_error_not_the_summary_alone() {
        let state = scratch();
        let file = state.join("s.jsonl");
        std::fs::write(&file, "mail a@b.io").unwrap();
        let bin = fake(
            &state,
            "mkdir -p \"$4\"; cp \"$2\" \"$4\"; chmod 000 \"$4/s.jsonl\"; echo '2 strings to redact in 1 files'; exit 1",
            "",
        );
        let err = scrub_file(&state, &bin, &file, "id", FAKE_LIMIT).unwrap_err();
        assert_eq!(err.message, "the scrub gave an unreadable answer");
        let _ = std::fs::remove_dir_all(&state);
    }
}
