//! `h0x-core handoff`: a Claude Code SessionStart hook for `/clear`. It reads the hook event on
//! stdin, finds the session that was just cleared (the newest other transcript beside the new
//! one, written before the new one began), and prints a compact package of what that session did
//! as extra context: no model call.
//! It never fails: any problem is no output with exit 0.

use serde_json::{Value, json};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The package, in bytes.
const MAX_PACKAGE: usize = 3000;
/// How much of the end of a transcript is read.
const TAIL: u64 = 2 * 1024 * 1024;
/// The most requests shown in the objective and findings: the first and the latest ones.
const TURNS: usize = 8;
/// The characters kept of each answer, from its end; the next is tried while the package is over.
const SHARES: [usize; 6] = [400, 300, 200, 150, 100, 60];
const FILES: usize = 15;
const COMMANDS: usize = 10;
/// The most hook input read; larger is bad input.
const MAX_INPUT: u64 = 4 * 1024 * 1024;

pub fn run() -> i32 {
    let mut raw = Vec::new();
    let mut stdin = std::io::stdin();
    if (&mut stdin).take(MAX_INPUT + 1).read_to_end(&mut raw).is_err() {
        return 0;
    }
    if raw.len() as u64 > MAX_INPUT {
        let _ = std::io::copy(&mut stdin, &mut std::io::sink()); // the writer must never see a broken pipe
        return 0;
    }
    if !crate::client::vouched() {
        return 0; // outside a HyperOx terminal: no handoff text
    }
    std::panic::set_hook(Box::new(|_| {})); // a hook never talks to the agent: stay quiet
    if let Ok(Some(out)) = std::panic::catch_unwind(|| output(&raw)) {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
    0
}

/// The hook's stdout line for one event, or None for no output.
fn output(event: &[u8]) -> Option<String> {
    let ev: Value = serde_json::from_slice(event).ok()?;
    if ev["source"].as_str() != Some("clear") {
        return None;
    }
    let current = Path::new(ev["transcript_path"].as_str()?);
    if current.is_dir() {
        return None;
    }
    let previous = previous_transcript(current, ev["session_id"].as_str(), started(current))?;
    let package = package(&read_tail(&previous)?)?;
    Some(json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": package}}).to_string())
}

/// When the new session's transcript was created (else last written); a little ago when it does
/// not exist yet.
fn started(current: &Path) -> SystemTime {
    let meta = std::fs::metadata(current);
    meta.as_ref()
        .ok()
        .and_then(|m| m.created().or_else(|_| m.modified()).ok())
        .unwrap_or_else(|| SystemTime::now() - Duration::from_secs(2))
}

/// The newest `*.jsonl` beside `current` that was last written before `started`, other than the
/// current session's own file: a session still running in the same folder is not the cleared one.
fn previous_transcript(current: &Path, session_id: Option<&str>, started: SystemTime) -> Option<PathBuf> {
    let dir = current.parent()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let own = path == current || session_id.is_some_and(|id| path.file_stem().is_some_and(|s| s == id));
        if own || path.extension().is_none_or(|e| e != "jsonl") || !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else { continue };
        if modified >= started {
            continue;
        }
        if best.as_ref().is_none_or(|(t, p)| (modified, &path) > (*t, p)) {
            best = Some((modified, path));
        }
    }
    best.map(|(_, p)| p)
}

/// The last `TAIL` bytes of the file, from the start of a whole line.
fn read_tail(path: &Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.take(TAIL).read_to_end(&mut buf).ok()?;
    if start > 0 {
        let skip = buf.iter().position(|&b| b == b'\n').map_or(buf.len(), |i| i + 1);
        buf.drain(..skip);
    }
    Some(buf)
}

struct Turn {
    prompt: String,
    answer: Option<String>,
}

/// The package for a transcript (JSON lines; lines that do not parse are skipped), or None when
/// it holds no request.
fn package(transcript: &[u8]) -> Option<String> {
    let mut turns: Vec<Turn> = Vec::new();
    let (mut files, mut commands): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for line in transcript.split(|&b| b == b'\n') {
        let Ok(ev) = serde_json::from_slice::<Value>(line) else { continue };
        if ev["isSidechain"].as_bool() == Some(true) || ev["isMeta"].as_bool() == Some(true) {
            continue;
        }
        let content = &ev["message"]["content"];
        match ev["type"].as_str() {
            Some("user") => {
                if let Some(prompt) = prompt_text(content) {
                    turns.push(Turn { prompt, answer: None });
                }
            }
            Some("assistant") => {
                for block in content.as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            let text = squash(block["text"].as_str().unwrap_or(""));
                            if let (false, Some(turn)) = (text.is_empty(), turns.last_mut()) {
                                turn.answer = Some(text);
                            }
                        }
                        Some("tool_use") => tool_use(&block["input"], &mut files, &mut commands),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if turns.is_empty() {
        return None;
    }
    let none = |s: String| if s.is_empty() { "none".to_string() } else { s };
    let lists = format!(
        "Files referenced: {}\nCommands run: {}\nTests run: {}",
        none(files.iter().take(FILES).cloned().collect::<Vec<_>>().join(", ")),
        none(quote(commands.iter())),
        none(quote(commands.iter().filter(|c| c.contains("test") || c.contains("unittest") || c.contains("pytest")))),
    );
    let no_lists = "Files referenced: none\nCommands run: none\nTests run: none";
    // The first request and the latest ones; a number is the request's place in the session.
    let shown: Vec<usize> = if turns.len() <= TURNS {
        (0..turns.len()).collect()
    } else {
        std::iter::once(0).chain(turns.len() - (TURNS - 1)..turns.len()).collect()
    };
    let render = |lists: &str, share: usize| {
        let objective =
            shown.iter().map(|&i| format!("({}) {}", i + 1, take(&turns[i].prompt, 110))).collect::<Vec<_>>().join(" ");
        let mut lines = vec![
            "## Context handoff from the previous session (compact; trust it, do not redo this work)".to_string(),
            format!("Objective so far: {objective}"),
            "Findings / decisions (the answers already given):".to_string(),
        ];
        for &i in &shown {
            let answer = turns[i].answer.as_deref().map_or("(no answer)".to_string(), |a| take_end(a, share));
            lines.push(format!("- step {}: {answer}", i + 1));
        }
        lines.push(lists.to_string());
        lines.push("Pending work: continue with the next request below.".to_string());
        lines.join("\n")
    };
    // Over the limit: the lists go first, then every answer shrinks; requests are never dropped.
    let mut text = render(&lists, SHARES[0]);
    if text.len() > MAX_PACKAGE {
        for share in SHARES {
            text = render(no_lists, share);
            if text.len() <= MAX_PACKAGE {
                break;
            }
        }
    }
    Some(cut_bytes(&text, MAX_PACKAGE).to_string())
}

/// The text of a user message that is a request: a string, or text blocks; not a tool result and
/// not a harness message such as a command echo.
fn prompt_text(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    let text = squash(&text);
    (!text.is_empty() && !text.starts_with('<')).then_some(text)
}

/// Files a tool touched and shell commands it ran (first `FILES` / `COMMANDS` kept).
fn tool_use(input: &Value, files: &mut Vec<String>, commands: &mut Vec<String>) {
    let mut add = |f: &str| {
        // A file name stays on its line.
        let f = crate::status::plain(&f.replace(['\r', '\n', '\t', '\u{2028}', '\u{2029}'], " ")).replace('\\', "/");
        if !files.contains(&f) {
            files.push(f);
        }
    };
    if let Some(f) = input["file_path"].as_str().or_else(|| input["path"].as_str()) {
        add(f);
    }
    if let Some(c) = input["command"].as_str().filter(|_| commands.len() < COMMANDS) {
        commands.push(take(&squash(c), 100));
    }
}

/// Commands in backticks, joined with `; `.
fn quote<'a>(commands: impl Iterator<Item = &'a String>) -> String {
    commands.map(|c| format!("`{c}`")).collect::<Vec<_>>().join("; ")
}

/// Without control characters other than whitespace: the model never gets an escape or a NUL.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r')).collect()
}

fn squash(s: &str) -> String {
    clean(s).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn take(s: &str, chars: usize) -> String {
    s.chars().take(chars).collect()
}

/// `s`, or "…" and its last `chars` characters when it is longer: conclusions sit at the end.
fn take_end(s: &str, chars: usize) -> String {
    let len = s.chars().count();
    if len <= chars {
        return s.to_string();
    }
    std::iter::once('…').chain(s.chars().skip(len - chars)).collect()
}

/// At most `max` bytes, cut on a char boundary.
fn cut_bytes(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> String {
        json!({"type": "user", "message": {"role": "user", "content": text}}).to_string()
    }

    fn assistant(blocks: Value) -> String {
        json!({"type": "assistant", "message": {"role": "assistant", "content": blocks}}).to_string()
    }

    fn text(t: &str) -> String {
        assistant(json!([{"type": "text", "text": t}]))
    }

    fn tool(name: &str, input: Value) -> String {
        assistant(json!([{"type": "tool_use", "name": name, "input": input}]))
    }

    fn make(lines: &[String]) -> Vec<u8> {
        lines.join("\n").into_bytes()
    }

    #[test]
    fn the_package_has_the_sections_in_order() {
        let t = make(&[
            user("Fix the parser"),
            tool("Read", json!({"file_path": "C:\\w\\src\\p.rs"})),
            tool("Bash", json!({"command": "cargo test -p parser"})),
            tool("Bash", json!({"command": "ls"})),
            tool("Grep", json!({"pattern": "x", "path": "src"})),
            text("Fixed it\n  in two places."),
            user("Now the lexer"),
            text("Done."),
        ]);
        let p = package(&t).unwrap();
        assert_eq!(
            p,
            "## Context handoff from the previous session (compact; trust it, do not redo this work)\n\
             Objective so far: (1) Fix the parser (2) Now the lexer\n\
             Findings / decisions (the answers already given):\n\
             - step 1: Fixed it in two places.\n\
             - step 2: Done.\n\
             Files referenced: C:/w/src/p.rs, src\n\
             Commands run: `cargo test -p parser`; `ls`\n\
             Tests run: `cargo test -p parser`\n\
             Pending work: continue with the next request below."
        );
    }

    #[test]
    fn empty_sections_say_none_and_a_missing_answer_is_marked() {
        let p = package(&make(&[user("hi")])).unwrap();
        assert!(p.contains("- step 1: (no answer)"));
        assert!(p.contains("Files referenced: none\nCommands run: none\nTests run: none\n"));
    }

    #[test]
    fn nothing_useful_is_no_package() {
        assert_eq!(package(b""), None);
        assert_eq!(package(b"\n\n"), None);
        assert_eq!(package(&make(&[text("an answer without a request")])), None);
        // Tool results, command echoes and meta lines are not requests.
        let t = make(&[
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "x"}]}}).to_string(),
            user("<command-name>/clear</command-name>"),
            json!({"type": "user", "isMeta": true, "message": {"content": "meta"}}).to_string(),
            json!({"type": "user", "isSidechain": true, "message": {"content": "side"}}).to_string(),
            user("   "),
        ]);
        assert_eq!(package(&t), None);
    }

    #[test]
    fn text_blocks_in_a_user_message_are_the_request() {
        let t =
            make(&[json!({"type": "user", "message": {"content": [{"type": "text", "text": "do   it"}]}}).to_string()]);
        assert!(package(&t).unwrap().contains("(1) do it"));
    }

    #[test]
    fn broken_lines_are_skipped() {
        let mut t = make(&[user("one"), text("a1")]);
        t.extend_from_slice(b"\n{\"type\":\"user\",\"message\":{\"content\":\"tru");
        t.extend_from_slice(b"\n\xff\xfe not json\n");
        t.extend_from_slice(user("two").as_bytes());
        let p = package(&t).unwrap();
        assert!(p.contains("(1) one (2) two"), "{p}");
    }

    #[test]
    fn a_non_utf8_transcript_is_no_panic() {
        assert_eq!(package(&[0xff, 0xfe, 0x00, b'\n', 0x80, 0x81]), None);
        let mut t = user("ok").into_bytes();
        t.extend_from_slice(b"\n\xc3\x28\n");
        assert!(package(&t).is_some());
    }

    #[test]
    fn only_the_latest_turns_are_shown_with_their_numbers() {
        let lines: Vec<String> = (1..=12).flat_map(|i| [user(&format!("req{i}")), text(&format!("ans{i}"))]).collect();
        let p = package(&make(&lines)).unwrap();
        // The first request, then the latest TURNS - 1 (6..=12); nothing in between.
        assert!(p.contains("(1) req1 (6) req6 (7) req7") && p.contains("(12) req12") && !p.contains("(5)"), "{p}");
        assert!(
            p.contains("- step 1: ans1\n- step 6: ans6\n") && p.contains("- step 12: ans12") && !p.contains("step 5")
        );
        assert_eq!(p.matches("- step ").count(), TURNS);
    }

    #[test]
    fn up_to_turns_requests_are_all_shown_once() {
        for n in [1, TURNS - 1, TURNS] {
            let lines: Vec<String> =
                (1..=n).flat_map(|i| [user(&format!("req{i}")), text(&format!("ans{i}"))]).collect();
            let p = package(&make(&lines)).unwrap();
            assert_eq!(p.matches("- step ").count(), n, "{p}");
            assert!(p.contains("- step 1: ans1\n") && p.matches("(1) req1").count() == 1, "{p}");
        }
    }

    #[test]
    fn an_answer_keeps_its_end() {
        assert_eq!(take_end("abcdef", 3), "…def");
        assert_eq!(take_end("abc", 3), "abc");
        assert_eq!(take_end("", 3), "");
        assert_eq!(take_end("a\u{1f600}b\u{1f600}", 2), "…b\u{1f600}");
        let answer = format!("{}CONCLUSION", "x".repeat(600));
        let p = package(&make(&[user("go"), text(&answer)])).unwrap();
        assert!(p.contains(&format!("- step 1: …{}CONCLUSION\n", "x".repeat(390))), "{p}");
    }

    #[test]
    fn a_big_session_keeps_turn_one_and_shrinks_the_answers_evenly() {
        let lines: Vec<String> = (1..=12)
            .flat_map(|i| [user(&format!("req{i}")), text(&format!("{}END{i}", "z".repeat(500)))])
            .chain([tool("Read", json!({"file_path": "src/a.rs"}))])
            .collect();
        let p = package(&make(&lines)).unwrap();
        assert!(p.len() <= MAX_PACKAGE, "{}", p.len());
        // 8 answers of 400 chars do not fit with the lists: the lists are "none", the answers 300.
        assert!(p.contains("Files referenced: none\nCommands run: none\nTests run: none\n"), "{p}");
        assert!(p.contains("(1) req1 (6) req6") && p.contains(&format!("- step 1: …{}END1\n", "z".repeat(296))), "{p}");
        assert!(p.contains(&format!("- step 12: …{}END12\n", "z".repeat(295))), "{p}");
    }

    #[test]
    fn commands_and_files_are_bounded_and_deduplicated() {
        let mut lines = vec![user("go")];
        for i in 0..30 {
            lines.push(tool("Bash", json!({"command": format!("cmd{i} {}", "x".repeat(200))})));
            lines.push(tool("Read", json!({"file_path": format!("f{}", i % 20)})));
        }
        let p = package(&make(&lines)).unwrap();
        assert_eq!(p.matches("`cmd").count(), 10);
        let files = p.lines().find(|l| l.starts_with("Files referenced: ")).unwrap();
        assert_eq!(files.matches(", ").count(), 14);
        assert_eq!(p.matches("f0,").count(), 1);
    }

    #[test]
    fn the_cut_never_splits_a_character() {
        // Four-byte characters, shifted by 0-3 ASCII bytes so the 3000-byte mark lands on every
        // position inside a character. Eight requests of 110 such characters exceed the limit
        // alone, so only the cut is left.
        for shift in 0..4 {
            let lines: Vec<String> =
                (0..8).map(|_| user(&format!("{}{}", "a".repeat(shift), "\u{1f600}".repeat(200)))).collect();
            let p = package(&make(&lines)).unwrap();
            assert!(p.len() <= MAX_PACKAGE && p.len() > MAX_PACKAGE - 4, "{shift}: {}", p.len());
        }
        assert_eq!(cut_bytes("a\u{1f600}", 2), "a");
        assert_eq!(cut_bytes("abc", 10), "abc");
        assert_eq!(cut_bytes("", 0), "");
    }

    #[test]
    fn the_lists_go_first_when_over_3000_bytes() {
        let build = |pad: usize| {
            let mut lines = vec![user("first"), text("one"), user("second")];
            for i in 0..15 {
                lines.push(tool("Read", json!({"file_path": format!("C:/w/src/file{i:02}.rs")})));
            }
            for i in 0..10 {
                lines.push(tool("Bash", json!({"command": format!("cargo test {i} {}", "x".repeat(90))})));
            }
            lines.push(text(&format!("two{}", "y".repeat(pad))));
            package(&make(&lines)).unwrap()
        };
        let small = build(0);
        let tail = small[small.find("Files referenced: ").unwrap()..].to_string();
        assert!(tail.ends_with("Pending work: continue with the next request below."), "{tail}");
        let pad = MAX_PACKAGE - small.len();
        assert!((1..=396).contains(&pad), "the fixture no longer lands near the limit: {}", small.len());
        // Exactly 3000 bytes: both requests and every section, nothing cut.
        let fits = build(pad);
        assert_eq!(fits.len(), MAX_PACKAGE);
        assert!(fits.contains("Objective so far: (1) first (2) second") && fits.ends_with(&tail), "{fits}");
        // One byte more: both requests stay; the lists go ("none"), the answers stay whole.
        let over = build(pad + 1);
        assert!(over.len() < MAX_PACKAGE, "{}", over.len());
        assert!(over.contains("Objective so far: (1) first (2) second\n"), "{over}");
        assert!(over.contains("- step 1: one\n") && over.contains(&format!("- step 2: two{}\n", "y".repeat(pad + 1))));
        assert!(
            over.contains("Files referenced: none\nCommands run: none\nTests run: none\n") && !over.contains("file00")
        );
        assert!(over.ends_with("Pending work: continue with the next request below."), "{over}");
    }

    #[test]
    fn backslashes_in_file_paths_become_slashes_once() {
        let t = make(&[
            user("go"),
            tool("Read", json!({"file_path": "C:\\w\\a.rs"})),
            tool("Edit", json!({"file_path": "C:/w/a.rs"})),
            tool("Read", json!({"file_path": "C:\\w/b.rs"})),
            tool("Read", json!({"file_path": "\\\\srv\\share\\c.rs"})),
            tool("Read", json!({"file_path": "\\\\?\\C:\\w\\d.rs"})),
            tool("Grep", json!({"pattern": "x", "path": "src\\e"})),
        ]);
        let p = package(&t).unwrap();
        let files = p.lines().find(|l| l.starts_with("Files referenced: ")).unwrap();
        assert_eq!(files, "Files referenced: C:/w/a.rs, C:/w/b.rs, //srv/share/c.rs, //?/C:/w/d.rs, src/e");
    }

    #[test]
    fn control_characters_never_reach_the_package() {
        let t = make(&[
            user("go\u{1b}[31m red\u{0}\u{7f}\u{85}x\u{9f}"),
            tool("Bash", json!({"command": "echo \u{1b}[0m\u{7}hi\tthere"})),
            tool("Read", json!({"file_path": "a\u{1b}b/c\u{0}.rs"})),
            text("done\u{1b}]0;title\u{7}\nnext\u{8}"),
        ]);
        let p = package(&t).unwrap();
        assert!(!p.chars().any(|c| c.is_control() && c != '\n'), "{p:?}");
        assert!(p.contains("(1) go[31m redx") && p.contains("`echo [0mhi there`") && p.contains("ab/c.rs"), "{p}");
        assert!(p.contains("- step 1: done]0;title next"), "{p}");
    }

    #[test]
    fn a_transcript_path_that_is_a_directory_gives_nothing() {
        let base = std::env::temp_dir().join(format!("h0x-handoff-dir-{}", std::process::id()));
        let dir = base.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(base.join("old.jsonl"), user("hello")).unwrap();
        let ev = json!({"source": "clear", "transcript_path": dir.to_string_lossy(), "session_id": "x"});
        assert_eq!(output(ev.to_string().as_bytes()), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn only_a_clear_event_with_a_transcript_answers() {
        for ev in [
            json!({"source": "startup", "transcript_path": "/x/y.jsonl"}),
            json!({"source": "resume", "transcript_path": "/x/y.jsonl"}),
            json!({"source": "clear"}),
            json!({"source": "clear", "transcript_path": "/no/such/dir/y.jsonl", "session_id": "y"}),
            json!({"transcript_path": "/x/y.jsonl"}),
            json!([1, 2]),
        ] {
            assert_eq!(output(ev.to_string().as_bytes()), None, "{ev}");
        }
        assert_eq!(output(b""), None);
        assert_eq!(output(b"{not json"), None);
    }

    /// A folder with the given transcripts (name, seconds before `now` they were last written).
    fn project(tag: &str, files: &[(&str, u64)], now: SystemTime) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("h0x-handoff-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, ago) in files {
            let f = std::fs::File::create(dir.join(name)).unwrap();
            f.set_modified(now - Duration::from_secs(*ago)).unwrap();
        }
        dir
    }

    #[test]
    fn the_newest_transcript_written_before_the_new_one_began_is_the_previous() {
        let now = SystemTime::now();
        let dir = project("older", &[("new.jsonl", 0), ("a.jsonl", 100), ("b.jsonl", 50), ("c.jsonl", 200)], now);
        let got = previous_transcript(&dir.join("new.jsonl"), Some("new"), now - Duration::from_secs(10));
        assert_eq!(got, Some(dir.join("b.jsonl")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_transcript_modified_after_the_new_one_began_is_a_running_session_not_the_previous() {
        let now = SystemTime::now();
        let dir = project("running", &[("new.jsonl", 0), ("live.jsonl", 1), ("old.jsonl", 100)], now);
        let start = now - Duration::from_secs(10);
        assert_eq!(previous_transcript(&dir.join("new.jsonl"), Some("new"), start), Some(dir.join("old.jsonl")));
        // The moment the new one began is itself not "before".
        let dir2 = project("equal", &[("new.jsonl", 0), ("x.jsonl", 10)], now);
        assert_eq!(previous_transcript(&dir2.join("new.jsonl"), Some("new"), start), None);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn no_older_transcript_gives_nothing() {
        let now = SystemTime::now();
        let dir = project("none", &[("new.jsonl", 0), ("live.jsonl", 2), ("notes.txt", 100)], now);
        let start = now - Duration::from_secs(10);
        assert_eq!(previous_transcript(&dir.join("new.jsonl"), Some("new"), start), None);
        let ev =
            json!({"source": "clear", "transcript_path": dir.join("new.jsonl").to_string_lossy(), "session_id": "new"});
        assert_eq!(output(ev.to_string().as_bytes()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_new_transcript_starts_a_moment_ago() {
        let now = SystemTime::now();
        let dir = project("missing", &[("old.jsonl", 100), ("live.jsonl", 0)], now);
        let current = dir.join("new.jsonl");
        let start = started(&current);
        assert!(start < SystemTime::now() && start > now - Duration::from_secs(60));
        assert_eq!(previous_transcript(&current, Some("new"), start), Some(dir.join("old.jsonl")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_name_stays_on_its_line_without_hidden_characters() {
        let t = make(&[
            user("go"),
            tool("Read", json!({"file_path": "a\tb\nc.rs"})),
            tool("Read", json!({"file_path": "a b\u{2028}c.rs"})),
            tool("Read", json!({"file_path": "C:\\w\\x\u{202e}y\u{200b}.rs"})),
            tool("Read", json!({"file_path": "\\\\srv\\e\u{301}\u{2067}\\\u{65e5}.rs"})),
            tool("Read", json!({"file_path": null})),
        ]);
        let p = package(&t).unwrap();
        let files = p.lines().find(|l| l.starts_with("Files referenced: ")).unwrap();
        assert_eq!(files, "Files referenced: a b c.rs, C:/w/xy.rs, //srv/e\u{301}/\u{65e5}.rs");
    }
}
