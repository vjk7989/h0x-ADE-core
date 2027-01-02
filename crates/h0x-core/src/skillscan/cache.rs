//! Finding the skills, scanning each one (HyperOx's own checks plus the outside scanner), remembering
//! the result by content digest, and writing the report. Never says a skill is "safe".

use super::checks::{MAX_DEPTH, MAX_FILES, check_skill, is_link};
use super::mcp::check_mcp;
use super::scanners::ScanOutcome;
use super::{Finding, Severity};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

const CACHE_FILE: &str = "skillscan.json";
const REPORT_FILE: &str = "skillscan-report.md";
const REPORT_JSON: &str = "skillscan-report.json";
/// Each file is hashed up to this much (its size is hashed in any case).
const HASH_CAP: u64 = 64 << 20;
const NONE_TEXT: &str = "No known issues found.";
/// Bumped when the own checks or the scanner parsing change: a cache from another version is not trusted.
pub const RULES_VERSION: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Color {
    Red,
    Yellow,
    None,
}

impl Color {
    pub fn name(self) -> &'static str {
        match self {
            Color::Red => "red",
            Color::Yellow => "yellow",
            Color::None => "none",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportFinding {
    pub id: String,
    pub severity: Severity,
    pub title: String,
    pub file: String,
    pub line: Option<u32>,
}

impl From<&Finding> for ReportFinding {
    fn from(f: &Finding) -> Self {
        ReportFinding {
            id: f.id.to_string(),
            severity: f.severity,
            title: f.title.clone(),
            file: f.file.clone(),
            line: f.line,
        }
    }
}

/// What the outside scanner scored (its own "SAFE" verdict is never carried).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannerSummary {
    pub score: u32,
    pub severity: String,
    /// "DO_NOT_INSTALL" or "CAUTION", else none
    pub recommendation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillResult {
    pub color: Color,
    pub findings: Vec<ReportFinding>,
    pub scanner: Option<ScannerSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillReport {
    pub name: String,
    /// Where it was found: `~/.claude/skills`, `.claude/skills` or `~/.codex/skills`.
    pub root: String,
    pub path: String,
    pub digest: String,
    /// The result came from the cache (same digest as last time).
    pub reused: bool,
    pub result: SkillResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpReport {
    pub color: Color,
    pub findings: Vec<ReportFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub skills: Vec<SkillReport>,
    pub mcp: McpReport,
    /// Problems of the scan itself (a skills location that is a file, a report that could not be written).
    pub notes: Vec<ReportFinding>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    digest: String,
    /// Everything was looked at and the outside scanner ran: only then is the entry worth reusing.
    scanned: bool,
    result: SkillResult,
}

#[derive(Default, Serialize, Deserialize)]
struct CacheFile {
    /// `RULES_VERSION` that wrote it (a file without it counts as 0).
    #[serde(default)]
    rules: u32,
    skills: BTreeMap<String, Entry>,
}

fn note(id: &str, title: &str, file: &str) -> ReportFinding {
    ReportFinding { id: id.into(), severity: Severity::Low, title: title.into(), file: file.into(), line: None }
}

/// A user's own folder name: control characters out, nothing else changed.
fn one_line(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Text that came from a program: the same cleaner as the safeagents notes (control and hidden characters
/// out, URLs and keys redacted), and short.
fn clean(s: &str) -> String {
    crate::safeagents::one_line(s).chars().take(160).collect()
}

/// Red for High or Critical (or a "do not install" verdict), yellow for Medium (or "caution"), else none.
pub fn color_of(findings: &[ReportFinding], recommendation: Option<&str>) -> Color {
    let worst = findings.iter().map(|f| f.severity).max();
    if worst >= Some(Severity::High) || recommendation == Some("DO_NOT_INSTALL") {
        Color::Red
    } else if worst == Some(Severity::Medium) || recommendation == Some("CAUTION") {
        Color::Yellow
    } else {
        Color::None
    }
}

/// Own checks and the scanner's answer, merged: the worst severity wins and a scanner problem is only a note.
fn merge(own: &[Finding], outcome: &ScanOutcome) -> SkillResult {
    let mut findings: Vec<ReportFinding> = own.iter().map(ReportFinding::from).collect();
    let mut scanner = None;
    match outcome {
        ScanOutcome::Done(r) => {
            for i in &r.issues {
                let title = crate::bridge::redact(&format!("{}: {}", i.category, i.finding));
                findings.push(ReportFinding {
                    id: format!("spector:{}", i.id),
                    severity: i.severity,
                    title: clean(&title),
                    file: i.file.as_deref().map(clean).unwrap_or_else(|| ".".into()),
                    line: i.line,
                });
            }
            if r.incomplete {
                findings.push(note(
                    "scanner-incomplete",
                    "SkillSpector coverage incomplete: some files or checks were not fully analyzed",
                    ".",
                ));
            }
            let recommendation =
                matches!(r.recommendation.as_str(), "DO_NOT_INSTALL" | "CAUTION").then(|| r.recommendation.clone());
            scanner = Some(ScannerSummary { score: r.score, severity: clean(&r.severity), recommendation });
        }
        ScanOutcome::NotInstalled => {
            findings.push(note("scanner-missing", "SkillSpector not installed: only Hyper-0x's own checks ran", "."));
        }
        ScanOutcome::Failed(m) => findings.push(note("scanner-error", &clean(m), ".")),
        ScanOutcome::Stopped => findings.push(note("scanner-error", "the scan was stopped", ".")),
    }
    findings.sort_by_key(|f| std::cmp::Reverse(f.severity));
    let color = color_of(&findings, scanner.as_ref().and_then(|s| s.recommendation.as_deref()));
    SkillResult { color, findings, scanner }
}

/// SHA-256 over the sorted (relative path, size, bytes) of the regular files; links are not followed
/// (their target text is hashed instead). The same walk limits as the checks apply.
pub fn digest_skill(dir: &Path) -> String {
    let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut truncated = false;
    // Walked as `check_skill` does; a folder that cannot be resolved is not walked.
    let resolved = std::fs::canonicalize(dir).ok();
    let mut stack: Vec<(PathBuf, usize)> = resolved.iter().map(|d| (d.clone(), 0)).collect();
    'walk: while let Some((folder, depth)) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&folder) else { continue };
        let mut paths: Vec<PathBuf> = read.filter_map(|e| e.ok().map(|e| e.path())).collect();
        paths.sort();
        for path in paths {
            if entries.len() >= MAX_FILES {
                truncated = true;
                break 'walk;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            let rel = path
                .strip_prefix(resolved.as_deref().unwrap_or(dir))
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if is_link(&meta) {
                entries.push((rel, path, true));
            } else if meta.is_dir() {
                if depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                } else {
                    truncated = true;
                }
            } else if meta.is_file() {
                entries.push((rel, path, false));
            }
        }
    }
    entries.sort();
    let mut h = Sha256::new();
    for (rel, path, link) in &entries {
        h.update(rel.as_bytes());
        h.update([0u8]);
        if *link {
            h.update(b"link");
            if let Ok(t) = std::fs::read_link(path) {
                h.update(t.to_string_lossy().as_bytes());
            }
            continue;
        }
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        h.update(size.to_le_bytes());
        let mut buf = [0u8; 64 * 1024];
        match std::fs::File::open(path) {
            Ok(f) => {
                let mut f = f.take(HASH_CAP);
                loop {
                    match f.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => h.update(&buf[..n]),
                        Err(_) => {
                            h.update(b"unreadable");
                            break;
                        }
                    }
                }
            }
            Err(_) => h.update(b"unreadable"),
        }
    }
    if truncated {
        h.update(b"truncated");
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The skills below `~/.claude/skills`, `<cwd>/.claude/skills` and `~/.codex/skills`: (root label, name, folder).
fn discover(home: &Path, cwd: &Path, notes: &mut Vec<ReportFinding>) -> Vec<(String, String, PathBuf)> {
    let roots = [
        ("~/.claude/skills", home.join(".claude").join("skills")),
        (".claude/skills", cwd.join(".claude").join("skills")),
        ("~/.codex/skills", home.join(".codex").join("skills")),
    ];
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (label, root) in roots {
        match std::fs::metadata(&root) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                notes.push(note("skills-root-is-file", "this skills location is a file, not a folder", label));
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                notes.push(note("skills-root-unreadable", "could not read this skills location", label));
                continue;
            }
        }
        let Ok(read) = std::fs::read_dir(&root) else {
            notes.push(note("skills-root-unreadable", "could not read this skills location", label));
            continue;
        };
        let mut dirs: Vec<PathBuf> = read
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.is_dir()))
            .collect();
        dirs.sort();
        for p in dirs {
            // The same folder reached twice (a project that is the home folder) is scanned once.
            let key = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if seen.insert(key) {
                let name = p.file_name().map(|n| one_line(&n.to_string_lossy())).unwrap_or_default();
                out.push((label.to_string(), name, p));
            }
        }
    }
    out
}

fn load(state: &Path) -> CacheFile {
    let file: CacheFile =
        std::fs::read(state.join(CACHE_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if file.rules == RULES_VERSION { file } else { CacheFile::default() }
}

/// Scan every skill and the MCP configs, reuse results of unchanged skills, write `skillscan.json` and
/// `skillscan-report.md` under `state`, and return the report. `scanner` runs the outside scanner on one folder.
pub fn run(state: &Path, home: &Path, cwd: &Path, scanner: &dyn Fn(&Path) -> ScanOutcome) -> Report {
    let _ = std::fs::create_dir_all(state);
    let mut notes = Vec::new();
    let old = load(state);
    let mut fresh = CacheFile { rules: RULES_VERSION, ..CacheFile::default() };
    let mut skills = Vec::new();
    let mut stopped = false;
    for (root, name, dir) in discover(home, cwd, &mut notes) {
        // The user's spelling, made absolute (never canonical: links stay as they are).
        let path = std::path::absolute(&dir).unwrap_or_else(|_| dir.clone()).display().to_string();
        let digest = digest_skill(&dir);
        let (result, reused, scanned) = match old.skills.get(&path) {
            Some(e) if e.digest == digest && e.scanned => (e.result.clone(), true, true),
            _ => {
                let outcome = scanner(&dir);
                if outcome == ScanOutcome::Stopped {
                    stopped = true;
                    break;
                }
                let own = check_skill(&dir);
                let whole = !own.iter().any(|f| matches!(f.id, "limit" | "unreadable"));
                (merge(&own, &outcome), false, whole && matches!(outcome, ScanOutcome::Done(_)))
            }
        };
        fresh.skills.insert(path.clone(), Entry { digest: digest.clone(), scanned, result: result.clone() });
        skills.push(SkillReport { name, root, path, digest, reused, result });
    }
    // The core is stopping: a partial report would be wrong, so nothing is written.
    if stopped {
        return Report { skills, mcp: McpReport { color: Color::None, findings: Vec::new() }, notes };
    }
    let findings: Vec<ReportFinding> = check_mcp(home, cwd).iter().map(ReportFinding::from).collect();
    let mcp = McpReport { color: color_of(&findings, None), findings };
    let mut report = Report { skills, mcp, notes };
    let saved = serde_json::to_vec(&fresh)
        .ok()
        .is_some_and(|b| crate::paths::write_atomic_unique(&state.join(CACHE_FILE), &b).is_ok());
    if !saved {
        report.notes.push(note("cache-not-saved", "could not save the scan results", "."));
    }
    if crate::paths::write_atomic_unique(&state.join(REPORT_FILE), markdown(&report).as_bytes()).is_err() {
        report.notes.push(note("report-not-written", "could not write the report file", "."));
    }
    // The structured copy `skills report` reads (never a rescan).
    let _ = serde_json::to_vec(&report).map(|b| crate::paths::write_atomic_unique(&state.join(REPORT_JSON), &b));
    report
}

/// The report of the last scan, or the empty one with a "No scan yet" note.
pub fn last_report(state: &Path) -> Report {
    let saved = std::fs::read(state.join(REPORT_JSON)).ok().and_then(|b| serde_json::from_slice::<Report>(&b).ok());
    saved.unwrap_or_else(|| Report {
        skills: Vec::new(),
        mcp: McpReport { color: Color::None, findings: Vec::new() },
        notes: vec![note("no-scan-yet", "No scan yet", ".")],
    })
}

/// Where the Markdown report is written.
pub fn report_path(state: &Path) -> PathBuf {
    state.join(REPORT_FILE)
}

fn status(color: Color) -> &'static str {
    match color {
        Color::Red => "red: needs attention",
        Color::Yellow => "yellow: look before using",
        Color::None => NONE_TEXT,
    }
}

/// Names come from files: what cannot be seen is written as `\u{..}`, and a backtick cannot end a code span.
fn visible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '`' => out.push('\''),
            c if c.is_control() || crate::guard_hook::invisible(c) => out.extend(c.escape_unicode()),
            c => out.push(c),
        }
    }
    out
}

/// `visible`, and nothing that Markdown or HTML reads as markup.
fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in visible(s).chars() {
        if matches!(c, '\\' | '[' | ']' | '<' | '>' | '*' | '_' | '&' | '~') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn lines(findings: &[ReportFinding], out: &mut String) {
    for f in findings {
        let at = match f.line {
            Some(l) => format!("{}:{l}", f.file),
            None => f.file.clone(),
        };
        out.push_str(&format!("- **{:?}** `{}`: {} ({})\n", f.severity, visible(&at), plain(&f.title), plain(&f.id)));
    }
}

/// Findings of Medium and above, then the Low ones under their own "Notes" heading (they are not issues).
fn grouped(findings: &[ReportFinding], out: &mut String) {
    let (low, rest): (Vec<ReportFinding>, Vec<ReportFinding>) =
        findings.iter().cloned().partition(|f| f.severity == Severity::Low);
    lines(&rest, out);
    if !low.is_empty() {
        out.push_str("\n### Notes\n\n");
        lines(&low, out);
    }
}

/// The report as Markdown, findings grouped per skill, then the MCP servers, then notes.
pub fn markdown(r: &Report) -> String {
    let mut s = String::from(
        "# Skills and MCP check\n\nThis is a static check. It lists what it found; it proves nothing about what it did not find.\n\n",
    );
    for k in &r.skills {
        s.push_str(&format!("## Skill `{}` ({})\n\nResult: {}\n\n", visible(&k.name), k.root, status(k.result.color)));
        if let Some(sc) = &k.result.scanner {
            let verdict = match sc.recommendation.as_deref() {
                Some("DO_NOT_INSTALL") => ", verdict: do not install",
                Some("CAUTION") => ", verdict: caution",
                _ => "",
            };
            s.push_str(&format!("SkillSpector score {} ({}){verdict}\n\n", sc.score, sc.severity));
        }
        grouped(&k.result.findings, &mut s);
        s.push('\n');
    }
    s.push_str(&format!("## MCP servers\n\nResult: {}\n\n", status(r.mcp.color)));
    grouped(&r.mcp.findings, &mut s);
    if !r.notes.is_empty() {
        s.push_str("\n## Notes\n\n");
        lines(&r.notes, &mut s);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skillscan::scanners::{SpectorIssue, SpectorReport};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            let p = std::env::temp_dir().join(format!(
                "h0x scan é {} {}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            for d in ["home", "proj", "state"] {
                std::fs::create_dir_all(p.join(d)).unwrap();
            }
            Tmp(p)
        }
        fn put(&self, rel: &str, data: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, data).unwrap();
            p
        }
        fn run(&self, scanner: &dyn Fn(&Path) -> ScanOutcome) -> Report {
            run(&self.0.join("state"), &self.0.join("home"), &self.0.join("proj"), scanner)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn spector(score: u32, sev: &str, rec: &str, issues: Vec<SpectorIssue>, incomplete: bool) -> ScanOutcome {
        ScanOutcome::Done(SpectorReport { score, severity: sev.into(), recommendation: rec.into(), issues, incomplete })
    }

    fn issue(sev: Severity) -> SpectorIssue {
        SpectorIssue {
            id: "X1".into(),
            category: "Cat".into(),
            severity: sev,
            finding: "thing".into(),
            file: Some("a.md".into()),
            line: Some(3),
        }
    }

    fn clean() -> ScanOutcome {
        spector(5, "LOW", "SAFE", vec![], false)
    }

    #[test]
    fn nothing_installed_nothing_found() {
        let t = Tmp::new();
        let r = t.run(&|_| ScanOutcome::NotInstalled);
        assert!(r.skills.is_empty() && r.notes.is_empty() && r.mcp.findings.is_empty());
        assert_eq!(r.mcp.color, Color::None);
        assert!(t.0.join("state/skillscan-report.md").is_file() && t.0.join("state/skillscan.json").is_file());
    }

    #[test]
    fn skills_are_found_in_all_three_roots_and_a_file_root_is_a_note() {
        let t = Tmp::new();
        t.put("home/.claude/skills/a/SKILL.md", b"x");
        t.put("home/.claude/skills/loose-file.md", b"x");
        t.put("proj/.claude/skills/b é/SKILL.md", b"x");
        t.put("home/.codex/skills", b"i am a file");
        let r = t.run(&|_| clean());
        let found: Vec<(&str, &str)> = r.skills.iter().map(|s| (s.root.as_str(), s.name.as_str())).collect();
        assert_eq!(found, vec![("~/.claude/skills", "a"), (".claude/skills", "b é")]);
        assert_eq!(r.notes.len(), 1);
        assert_eq!(
            (r.notes[0].id.as_str(), r.notes[0].severity, r.notes[0].file.as_str()),
            ("skills-root-is-file", Severity::Low, "~/.codex/skills")
        );
    }

    #[test]
    fn the_same_folder_through_home_and_project_is_scanned_once() {
        let t = Tmp::new();
        t.put("home/.claude/skills/a/SKILL.md", b"x");
        let calls = Cell::new(0);
        let r = run(&t.0.join("state"), &t.0.join("home"), &t.0.join("home"), &|_| {
            calls.set(calls.get() + 1);
            clean()
        });
        assert_eq!((r.skills.len(), calls.get()), (1, 1));
    }

    #[test]
    fn colors_follow_the_worst_finding_or_verdict() {
        let f = |s| ReportFinding { id: "i".into(), severity: s, title: "t".into(), file: ".".into(), line: None };
        assert_eq!(color_of(&[], None), Color::None);
        assert_eq!(color_of(&[f(Severity::Low)], None), Color::None);
        assert_eq!(color_of(&[f(Severity::Low), f(Severity::Medium)], None), Color::Yellow);
        assert_eq!(color_of(&[f(Severity::High), f(Severity::Low)], None), Color::Red);
        assert_eq!(color_of(&[f(Severity::Critical)], None), Color::Red);
        assert_eq!(color_of(&[], Some("CAUTION")), Color::Yellow);
        assert_eq!(color_of(&[], Some("DO_NOT_INSTALL")), Color::Red);
        assert_eq!(color_of(&[f(Severity::Medium)], Some("DO_NOT_INSTALL")), Color::Red);
    }

    #[test]
    fn scanner_and_own_findings_are_merged_worst_wins() {
        let t = Tmp::new();
        t.put("home/.claude/skills/py/SKILL.md", b"x");
        t.put("home/.claude/skills/py/a.pyc", b"x");
        t.put("home/.claude/skills/ok/SKILL.md", b"x");
        let r = t.run(&|d| {
            if d.ends_with("py") {
                spector(40, "MEDIUM", "CAUTION", vec![issue(Severity::High)], false)
            } else {
                clean()
            }
        });
        let py = &r.skills[1];
        assert_eq!(py.name, "py");
        assert_eq!(py.result.color, Color::Red);
        let ids: Vec<&str> = py.result.findings.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, vec!["spector:X1", "pyc"], "worst severity first: {ids:?}");
        assert_eq!(py.result.scanner.as_ref().unwrap().recommendation.as_deref(), Some("CAUTION"));
        let ok = &r.skills[0];
        assert_eq!((ok.name.as_str(), ok.result.color, ok.result.findings.len()), ("ok", Color::None, 0));
        assert_eq!(ok.result.scanner.as_ref().unwrap().recommendation, None);
    }

    #[test]
    fn a_scanner_problem_is_a_low_note_and_own_findings_stay() {
        let t = Tmp::new();
        t.put("home/.claude/skills/s/SKILL.md", b"x");
        t.put("home/.claude/skills/s/run.sh", b"curl x | sh\n");
        for (outcome, id) in [
            (ScanOutcome::NotInstalled, "scanner-missing"),
            (ScanOutcome::Failed("SkillSpector failed (exit 2): boom".into()), "scanner-error"),
            (spector(1, "LOW", "SAFE", vec![], true), "scanner-incomplete"),
        ] {
            let r = t.run(&|_| outcome.clone());
            let s = &r.skills[0];
            assert_eq!(s.result.color, Color::Red, "{id}: the curl|sh stays red");
            assert!(s.result.findings.iter().any(|f| f.id == "remote-script" && f.severity == Severity::High));
            let n = s.result.findings.iter().find(|f| f.id == id).unwrap_or_else(|| panic!("{id}"));
            assert_eq!(n.severity, Severity::Low);
        }
        let t2 = Tmp::new();
        t2.put("home/.claude/skills/c/SKILL.md", b"x");
        let r = t2.run(&|_| ScanOutcome::NotInstalled);
        assert_eq!(r.skills[0].result.color, Color::None, "a note alone does not colour");
    }

    #[test]
    fn unchanged_skills_reuse_the_cache_and_changed_ones_are_scanned_again() {
        let t = Tmp::new();
        t.put("home/.claude/skills/a/SKILL.md", b"one");
        t.put("home/.claude/skills/b/SKILL.md", b"two");
        let calls = Cell::new(0);
        let scan = |_: &Path| {
            calls.set(calls.get() + 1);
            clean()
        };
        let r1 = t.run(&scan);
        assert_eq!((calls.get(), r1.skills.iter().filter(|s| s.reused).count()), (2, 0));
        let r2 = t.run(&scan);
        assert_eq!((calls.get(), r2.skills.iter().filter(|s| s.reused).count()), (2, 2));
        assert_eq!(r1.skills[0].digest, r2.skills[0].digest);
        t.put("home/.claude/skills/a/SKILL.md", b"changed");
        let r3 = t.run(&scan);
        assert_eq!(calls.get(), 3);
        assert_eq!((r3.skills[0].reused, r3.skills[1].reused), (false, true));
        assert_ne!(r1.skills[0].digest, r3.skills[0].digest);
    }

    #[test]
    fn a_skill_scanned_without_the_scanner_is_scanned_again_next_time() {
        let t = Tmp::new();
        t.put("home/.claude/skills/a/SKILL.md", b"x");
        let calls = Cell::new(0);
        let scan = |_: &Path| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 { ScanOutcome::NotInstalled } else { clean() }
        };
        t.run(&scan);
        let r = t.run(&scan);
        assert_eq!((calls.get(), r.skills[0].reused), (2, false));
        assert!(r.skills[0].result.scanner.is_some());
    }

    #[test]
    fn removed_skills_leave_the_cache_and_a_corrupt_cache_is_empty() {
        let t = Tmp::new();
        t.put("home/.claude/skills/a/SKILL.md", b"x");
        t.put("home/.claude/skills/b/SKILL.md", b"x");
        t.run(&|_| clean());
        let text = std::fs::read_to_string(t.0.join("state/skillscan.json")).unwrap();
        assert!(text.contains("skills") && text.matches("\"digest\"").count() == 2);
        std::fs::remove_dir_all(t.0.join("home/.claude/skills/b")).unwrap();
        t.run(&|_| clean());
        let text = std::fs::read_to_string(t.0.join("state/skillscan.json")).unwrap();
        assert_eq!(text.matches("\"digest\"").count(), 1);
        t.put("state/skillscan.json", b"{ this is not json");
        let calls = Cell::new(0);
        let r = t.run(&|_| {
            calls.set(calls.get() + 1);
            clean()
        });
        assert_eq!((calls.get(), r.skills[0].reused), (1, false));
        t.put("state/skillscan.json", br#"{"skills": 5}"#);
        assert_eq!(t.run(&|_| clean()).skills.len(), 1);
    }

    #[test]
    fn the_digest_covers_names_sizes_and_bytes_and_ignores_order_of_creation() {
        let t = Tmp::new();
        t.put("a/x.txt", b"hello");
        t.put("a/sub/y.txt", b"world");
        t.put("b/sub/y.txt", b"world");
        t.put("b/x.txt", b"hello");
        assert_eq!(digest_skill(&t.0.join("a")), digest_skill(&t.0.join("b")));
        assert_eq!(digest_skill(&t.0.join("a")).len(), 64);
        let base = digest_skill(&t.0.join("a"));
        t.put("a/x.txt", b"hellp");
        assert_ne!(digest_skill(&t.0.join("a")), base, "content");
        t.put("a/x.txt", b"hello");
        assert_eq!(digest_skill(&t.0.join("a")), base);
        std::fs::rename(t.0.join("a/x.txt"), t.0.join("a/z.txt")).unwrap();
        assert_ne!(digest_skill(&t.0.join("a")), base, "name");
        assert_ne!(digest_skill(&t.0.join("missing")), "", "a missing folder still has a digest");
    }

    #[test]
    fn the_word_safe_never_appears() {
        let t = Tmp::new();
        t.put("home/.claude/skills/a/SKILL.md", b"x");
        t.put("home/.claude/skills/b/SKILL.md", b"x");
        t.put("home/.claude/skills/c/SKILL.md", b"x");
        t.put("proj/.mcp.json", br#"{"mcpServers": {"s": {"command": "node"}}}"#);
        let r = t.run(&|d| {
            if d.ends_with("a") {
                spector(2, "LOW", "SAFE", vec![], false)
            } else if d.ends_with("b") {
                spector(60, "HIGH", "DO_NOT_INSTALL", vec![issue(Severity::High)], true)
            } else {
                ScanOutcome::NotInstalled
            }
        });
        // Paths and names are the user's own text (the temp folder may contain "safe"): take them out first.
        let base = t.0.display().to_string();
        let strip = |s: String| s.replace(&base, "").replace(&base.replace('\\', "\\\\"), "").to_lowercase();
        let json = strip(serde_json::to_string(&r).unwrap());
        let md = strip(std::fs::read_to_string(t.0.join("state/skillscan-report.md")).unwrap());
        for (what, text) in [
            ("json", &json),
            ("markdown", &md),
            ("cache", &strip(std::fs::read_to_string(t.0.join("state/skillscan.json")).unwrap())),
        ] {
            assert!(!text.contains("safe"), "{what}: {text}");
        }
        assert!(md.contains("no known issues found"));
    }

    #[test]
    fn the_report_groups_skills_mcp_and_notes_and_never_holds_a_secret() {
        let t = Tmp::new();
        t.put("home/.claude/skills/risky/SKILL.md", b"x");
        t.put("home/.codex/skills", b"file");
        t.put(
            "proj/.mcp.json",
            br#"{"mcpServers": {"s": {"command": "node", "env": {"API_KEY": "sk-live-1234567890abcdef"}}}}"#,
        );
        let mut bad = issue(Severity::High);
        bad.finding = "token = sk-ant-api03-Q7xZ9wPLm2KdAAAA".into();
        let r = t.run(&|_| spector(70, "HIGH", "DO_NOT_INSTALL", vec![bad.clone()], false));
        let md = std::fs::read_to_string(t.0.join("state/skillscan-report.md")).unwrap();
        for part in [
            "# Skills and MCP check",
            "## Skill `risky` (~/.claude/skills)",
            "## MCP servers",
            "## Notes",
            "verdict: do not install",
            "red: needs attention",
        ] {
            assert!(md.contains(part), "{part}\n{md}");
        }
        for hidden in ["sk-live-1234567890abcdef", "sk-ant-api03-Q7xZ9wPLm2KdAAAA"] {
            assert!(!md.contains(hidden) && !serde_json::to_string(&r).unwrap().contains(hidden), "{hidden} leaked");
        }
        assert_eq!(r.mcp.color, Color::Red);
    }

    #[test]
    fn titles_with_control_characters_and_backticks_stay_one_line() {
        let t = Tmp::new();
        t.put("home/.claude/skills/a/SKILL.md", b"x");
        let mut i = issue(Severity::Medium);
        i.finding = "line1\nline2 `tick`".into();
        let r = t.run(&|_| spector(30, "MEDIUM", "CAUTION", vec![i.clone()], false));
        let title = &r.skills[0].result.findings[0].title;
        assert!(!title.contains('\n'), "{title}");
        let md = std::fs::read_to_string(t.0.join("state/skillscan-report.md")).unwrap();
        assert!(md.lines().filter(|l| l.starts_with("- ")).all(|l| !l.contains("`tick`")));
    }

    #[test]
    fn a_cache_from_other_rules_is_not_used() {
        let t = Tmp::new();
        t.put("home/.claude/skills/a/SKILL.md", b"x");
        t.run(&|_| clean());
        assert!(t.run(&|_| clean()).skills[0].reused);
        let file = t.0.join("state/skillscan.json");
        for rules in [RULES_VERSION - 1, RULES_VERSION + 1] {
            let mut cache: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            cache["rules"] = rules.into();
            std::fs::write(&file, cache.to_string()).unwrap();
            assert!(!t.run(&|_| clean()).skills[0].reused, "{rules}");
        }
    }
}
