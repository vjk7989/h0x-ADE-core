//! Edge cases for SK-3 (skill discovery, content digest, result cache, merge, report) and SK-4 (the offline
//! SkillSpector adapter). Everything lives under the temp dir (TMP). The "scanner" is either a closure or a tiny
//! fake `.cmd` / `.sh` program written here: the real SkillSpector is never run and nothing touches the network.

use h0x_core::skillscan::Severity;
use h0x_core::skillscan::cache::{self, Color, Report};
use h0x_core::skillscan::scanners::{self, ScanOutcome, SpectorIssue, SpectorReport};
use serde_json::{Value, json};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static N: AtomicU32 = AtomicU32::new(0);

/// A fresh folder under the temp dir, removed on drop. `new` puts a space and a non-ASCII letter in the name;
/// `plain` keeps it ASCII (fake batch programs reference their own folder in OEM-code-page text).
struct Tmp(PathBuf);

impl Tmp {
    fn named(name: &str) -> Tmp {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("{name} {} {n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    /// With `home`, `proj` and `state` inside, for `cache::run`.
    fn new(tag: &str) -> Tmp {
        let t = Tmp::named(&format!("h0x sk3 {tag} é"));
        for d in ["home", "proj", "state"] {
            std::fs::create_dir_all(t.0.join(d)).unwrap();
        }
        t
    }

    fn plain(tag: &str) -> Tmp {
        Tmp::named(&format!("h0x sk4 {tag}"))
    }

    fn put(&self, rel: &str, data: &[u8]) -> PathBuf {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data).unwrap();
        p
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    /// The folder of skill `name` under `~/.claude/skills`, as discovery spells it.
    fn skill(&self, name: &str) -> PathBuf {
        self.home().join(".claude").join("skills").join(name)
    }

    fn run(&self, scanner: &dyn Fn(&Path) -> ScanOutcome) -> Report {
        cache::run(&self.state(), &self.home(), &self.0.join("proj"), scanner)
    }

    fn md(&self) -> String {
        std::fs::read_to_string(self.state().join("skillscan-report.md")).unwrap()
    }

    fn cache_json(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.state().join("skillscan.json")).unwrap()).unwrap()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `f` on a thread and fails the test if it panics or takes longer than `secs`.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs)).expect("panicked or did not finish in time")
}

/// A directory link: a junction on Windows (no admin needed), a symlink elsewhere. False when it cannot be made.
fn link_dir(link: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

fn unlink_dir(link: &Path) {
    #[cfg(windows)]
    std::fs::remove_dir(link).unwrap();
    #[cfg(not(windows))]
    std::fs::remove_file(link).unwrap();
}

fn spector(score: u32, rec: &str, issues: Vec<SpectorIssue>, incomplete: bool) -> ScanOutcome {
    ScanOutcome::Done(SpectorReport { score, severity: "LOW".into(), recommendation: rec.into(), issues, incomplete })
}

fn clean() -> ScanOutcome {
    spector(5, "SAFE", vec![], false)
}

fn issue(id: &str, sev: Severity) -> SpectorIssue {
    SpectorIssue {
        id: id.into(),
        category: "Cat".into(),
        severity: sev,
        finding: "thing".into(),
        file: Some("a.md".into()),
        line: Some(1),
    }
}

const SECRET: &str = "sk-ant-api03-Q7xZ9wPLm2KdAAAA";

// ---------------------------------------------------------------- SK-3: discovery

#[test]
fn sk3_no_skills_report_has_only_the_mcp_group() {
    let t = Tmp::new("empty");
    let r = t.run(&|_| panic!("no skill, no scan"));
    assert!(r.skills.is_empty() && r.notes.is_empty());
    let md = t.md();
    assert!(md.contains("## MCP servers") && md.contains("No known issues found"), "{md}");
    assert!(!md.contains("## Skill") && !md.contains("## Notes"), "{md}");
    assert_eq!(t.cache_json()["skills"], json!({}));
}

#[test]
fn sk3_odd_skill_folder_names_are_found_and_named_exactly() {
    let t = Tmp::new("names");
    let mut names = vec![
        "with space".to_string(),
        "é ü 名前".to_string(),
        "-leading-dash".to_string(),
        "a&b^c%PATH%d!".to_string(),
        "paren (1)".to_string(),
        "tick`name".to_string(),
        "l".repeat(200),
    ];
    if cfg!(unix) {
        names.push("quo\"te".to_string());
    }
    for n in &names {
        t.put(&format!("home/.claude/skills/{n}/SKILL.md"), b"x");
    }
    let calls = Cell::new(0);
    let r = t.run(&|d| {
        assert!(d.is_dir(), "{d:?}");
        calls.set(calls.get() + 1);
        clean()
    });
    let mut found: Vec<String> = r.skills.iter().map(|s| s.name.clone()).collect();
    found.sort();
    names.sort();
    assert_eq!(found, names);
    assert_eq!(calls.get(), names.len());
    let md = t.md();
    for n in &names {
        let head = format!("## Skill `{}` (~/.claude/skills)", n.replace('`', "'"));
        assert!(md.contains(&head), "{head}\n{md}");
    }
}

#[test]
fn sk3_a_link_to_a_folder_inside_a_root_is_a_skill_with_the_real_folders_digest() {
    let t = Tmp::new("link-skill");
    let real = t.put("elsewhere/real/SKILL.md", b"hello").parent().unwrap().to_path_buf();
    std::fs::create_dir_all(t.home().join(".claude/skills")).unwrap();
    if !link_dir(&t.skill("linked"), &real) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }
    let r = t.run(&|_| clean());
    assert_eq!(r.skills.len(), 1, "{r:?}");
    assert_eq!(r.skills[0].name, "linked");
    assert_eq!(r.skills[0].digest, cache::digest_skill(&real), "the link is a skill: its content is hashed");
}

#[test]
fn sk3_two_roots_linked_to_one_real_folder_are_scanned_once() {
    let t = Tmp::new("same-root");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    t.put("home/.claude/skills/b/SKILL.md", b"y");
    std::fs::create_dir_all(t.home().join(".codex")).unwrap();
    std::fs::create_dir_all(t.0.join("proj/.claude")).unwrap();
    let real = t.home().join(".claude/skills");
    if !link_dir(&t.home().join(".codex/skills"), &real) || !link_dir(&t.0.join("proj/.claude/skills"), &real) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }
    let calls = Cell::new(0);
    let r = t.run(&|_| {
        calls.set(calls.get() + 1);
        clean()
    });
    assert_eq!((r.skills.len(), calls.get()), (2, 2), "{r:?}");
    assert!(r.skills.iter().all(|s| s.root == "~/.claude/skills"), "the first root wins: {r:?}");
    assert!(r.notes.is_empty(), "{:?}", r.notes);
}

#[test]
fn sk3_a_dangling_root_link_is_skipped_like_a_missing_root() {
    let t = Tmp::new("dangling-root");
    std::fs::create_dir_all(t.home().join(".claude")).unwrap();
    if !link_dir(&t.home().join(".claude/skills"), &t.0.join("nowhere")) {
        eprintln!("skipped: cannot create a dangling directory link here");
        return;
    }
    let r = t.run(&|_| panic!("nothing to scan"));
    assert!(r.skills.is_empty() && r.notes.is_empty(), "{r:?}");
}

#[test]
fn sk3_loose_files_and_dangling_links_in_a_root_are_not_skills() {
    let t = Tmp::new("loose");
    t.put("home/.claude/skills/README.md", b"x");
    t.put("home/.claude/skills/real/SKILL.md", b"x");
    let made = link_dir(&t.skill("gone"), &t.0.join("nowhere"));
    let r = t.run(&|_| clean());
    let names: Vec<&str> = r.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["real"], "dangling link made: {made}");
}

// ---------------------------------------------------------------- SK-3: digest

#[test]
fn sk3_digest_ignores_mtime_but_sees_renames_and_new_empty_files() {
    let t = Tmp::new("digest");
    let dir = t.0.join("s");
    let f = t.put("s/SKILL.md", b"same bytes");
    let base = cache::digest_skill(&dir);
    let old = std::time::SystemTime::now() - Duration::from_secs(86_400 * 30);
    std::fs::File::options().write(true).open(&f).unwrap().set_modified(old).unwrap();
    assert_eq!(cache::digest_skill(&dir), base, "same content, different mtime");

    t.put("s/empty.txt", b"");
    let with_empty = cache::digest_skill(&dir);
    assert_ne!(with_empty, base, "an added empty file changes the digest");
    std::fs::remove_file(t.0.join("s/empty.txt")).unwrap();
    assert_eq!(cache::digest_skill(&dir), base);

    std::fs::create_dir_all(t.0.join("s/sub")).unwrap();
    std::fs::rename(f, t.0.join("s/sub/SKILL.md")).unwrap();
    assert_ne!(cache::digest_skill(&dir), base, "a moved file changes the digest");

    // Same bytes split differently over two files: the size is part of the hash.
    let a = t.0.join("a");
    let b = t.0.join("b");
    t.put("a/x", b"ab");
    t.put("a/y", b"c");
    t.put("b/x", b"a");
    t.put("b/y", b"bc");
    assert_ne!(cache::digest_skill(&a), cache::digest_skill(&b));
}

#[test]
fn sk3_digest_hashes_at_most_64_mib_per_file_but_always_the_size() {
    use std::io::{Seek, SeekFrom, Write};
    let t = Tmp::new("cap");
    let dir = t.0.join("s");
    let p = t.put("s/big.bin", b"");
    let cap: u64 = 64 << 20;
    let poke = |at: u64, byte: u8| {
        let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.seek(SeekFrom::Start(at)).unwrap();
        f.write_all(&[byte]).unwrap();
    };
    let resize = |len: u64| std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(len).unwrap();
    resize(cap + 1);
    let d1 = within(120, {
        let dir = dir.clone();
        move || cache::digest_skill(&dir)
    });
    poke(cap, 1);
    assert_eq!(cache::digest_skill(&dir), d1, "the byte after 64 MiB is not hashed (documented cap)");
    poke(cap - 1, 1);
    let d3 = cache::digest_skill(&dir);
    assert_ne!(d3, d1, "the last byte inside the cap is hashed");
    resize(cap + 2);
    assert_ne!(cache::digest_skill(&dir), d3, "a size change past the cap still changes the digest");
}

#[test]
fn sk3_digest_hashes_link_target_text_and_never_follows_it() {
    let t = Tmp::new("link-digest");
    let dir = t.0.join("s");
    t.put("s/SKILL.md", b"x");
    t.put("A/lib.py", b"one");
    t.put("B/lib.py", b"one");
    let link = dir.join("lib");
    if !link_dir(&link, &t.0.join("A")) {
        eprintln!("skipped: cannot create a directory link here");
        return;
    }
    let d1 = cache::digest_skill(&dir);
    t.put("A/lib.py", b"two");
    t.put("A/new.py", b"three");
    assert_eq!(cache::digest_skill(&dir), d1, "the link's target content is not followed");
    unlink_dir(&link);
    assert!(link_dir(&link, &t.0.join("B")));
    assert_ne!(cache::digest_skill(&dir), d1, "a new target text changes the digest");
}

#[test]
fn sk3_digest_stops_at_10_000_files() {
    let t = Tmp::new("many");
    let dir = t.0.join("s");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..10_000 {
        std::fs::write(dir.join(format!("f{i:05}.txt")), b"x").unwrap();
    }
    let d = dir.clone();
    let at_limit = within(300, move || cache::digest_skill(&d));
    std::fs::write(dir.join("f10000.txt"), b"x").unwrap();
    let over = cache::digest_skill(&dir);
    assert_ne!(over, at_limit, "file 10 001 marks the digest as truncated");
    std::fs::write(dir.join("f10000.txt"), b"changed past the limit").unwrap();
    assert_eq!(cache::digest_skill(&dir), over, "files past the SK-1 walk limit are not hashed (documented)");
}

#[cfg(windows)]
#[test]
fn sk3_digest_reads_reserved_device_names() {
    let t = Tmp::new("reserved");
    let dir = t.0.join("s");
    t.put("s/SKILL.md", b"x");
    let base = cache::digest_skill(&dir);
    let mut made = Vec::new();
    for name in ["nul.txt", "CON", "com1.md"] {
        let p = PathBuf::from(format!(r"\\?\{}\{name}", dir.display()));
        if std::fs::write(&p, b"device").is_ok() {
            made.push(p);
        }
    }
    if made.is_empty() {
        eprintln!("skipped: cannot create reserved names here");
        return;
    }
    let d = dir;
    assert_ne!(within(30, move || cache::digest_skill(&d)), base, "reserved names are read and hashed");
    for p in made {
        let _ = std::fs::remove_file(p);
    }
}

// ---------------------------------------------------------------- SK-3: cache

fn write_cache(t: &Tmp, path: &Path, entry: Value, extra_top: Option<(&str, Value)>) {
    let mut skills = serde_json::Map::new();
    skills.insert(path.display().to_string(), entry);
    let mut top = serde_json::Map::new();
    top.insert("skills".into(), Value::Object(skills));
    top.insert("rules".into(), json!(cache::RULES_VERSION));
    if let Some((k, v)) = extra_top {
        top.insert(k.into(), v);
    }
    t.put("state/skillscan.json", &serde_json::to_vec(&Value::Object(top)).unwrap());
}

fn cached_result() -> Value {
    json!({
        "color": "yellow",
        "findings": [{"id": "cached", "severity": "medium", "title": "from the cache", "file": ".", "line": null}],
        "scanner": {"score": 7, "severity": "LOW", "recommendation": null}
    })
}

#[test]
fn sk3_a_matching_digest_without_a_scanner_run_is_scanned_again() {
    let t = Tmp::new("unscanned");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    let dir = t.skill("a");
    let entry = json!({"digest": cache::digest_skill(&dir), "scanned": false, "result": cached_result()});
    write_cache(&t, &dir, entry, None);
    let calls = Cell::new(0);
    let r = t.run(&|_| {
        calls.set(calls.get() + 1);
        clean()
    });
    assert_eq!((calls.get(), r.skills[0].reused), (1, false));
    assert!(r.skills[0].result.findings.iter().all(|f| f.id != "cached"), "{r:?}");
}

#[test]
fn sk3_a_cache_from_a_future_version_with_extra_fields_is_still_reused() {
    let t = Tmp::new("future");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    let dir = t.skill("a");
    let mut result = cached_result();
    result["new_field"] = json!([1, 2]);
    result["findings"][0]["confidence"] = json!(0.9);
    result["scanner"]["model"] = json!("v9");
    let entry = json!({"digest": cache::digest_skill(&dir), "scanned": true, "result": result, "seen_by": "v9"});
    write_cache(&t, &dir, entry, Some(("version", json!(99))));
    let r = t.run(&|_| panic!("an unchanged, scanned skill is not scanned again"));
    let s = &r.skills[0];
    assert!(s.reused);
    assert_eq!((s.result.color, s.result.findings[0].id.as_str()), (Color::Yellow, "cached"));
}

#[test]
fn sk3_a_cache_with_an_unknown_value_is_treated_as_empty() {
    let t = Tmp::new("unknown-color");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    let dir = t.skill("a");
    let mut result = cached_result();
    result["color"] = json!("purple");
    write_cache(&t, &dir, json!({"digest": cache::digest_skill(&dir), "scanned": true, "result": result}), None);
    let calls = Cell::new(0);
    let r = t.run(&|_| {
        calls.set(calls.get() + 1);
        clean()
    });
    assert_eq!((calls.get(), r.skills[0].reused), (1, false));
    assert!(t.cache_json()["skills"].as_object().unwrap().len() == 1);
}

#[test]
fn sk3_a_cached_skill_that_became_a_file_is_dropped() {
    let t = Tmp::new("now-file");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    t.run(&|_| clean());
    assert_eq!(t.cache_json()["skills"].as_object().unwrap().len(), 1);
    std::fs::remove_dir_all(t.skill("a")).unwrap();
    t.put("home/.claude/skills/a", b"now a file");
    let r = t.run(&|_| panic!("a file is not a skill"));
    assert!(r.skills.is_empty(), "{r:?}");
    assert_eq!(t.cache_json()["skills"], json!({}));
}

#[test]
fn sk3_concurrent_runs_never_leave_a_half_written_cache_or_report() {
    let t = Tmp::new("race");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    t.put("home/.claude/skills/b/SKILL.md", b"y");
    let (state, home, proj) = (t.state(), t.home(), t.0.join("proj"));
    let bad = within(300, move || {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writers: Vec<_> = (0..2)
            .map(|_| {
                let (state, home, proj) = (state.clone(), home.clone(), proj.clone());
                std::thread::spawn(move || {
                    for _ in 0..15 {
                        cache::run(&state, &home, &proj, &|_| clean());
                    }
                })
            })
            .collect();
        let reader = {
            let (state, done) = (state.clone(), done.clone());
            std::thread::spawn(move || {
                let mut bad = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    if let Ok(b) = std::fs::read(state.join("skillscan.json")) {
                        match serde_json::from_slice::<Value>(&b) {
                            Ok(v) if v["skills"].is_object() => {}
                            _ => bad.push(format!("cache: {:?}", String::from_utf8_lossy(&b))),
                        }
                    }
                    if let Ok(s) = std::fs::read_to_string(state.join("skillscan-report.md"))
                        && !(s.starts_with("# Skills and MCP check") && s.contains("## MCP servers"))
                    {
                        bad.push(format!("report: {s:?}"));
                    }
                }
                bad
            })
        };
        for w in writers {
            w.join().unwrap();
        }
        done.store(true, Ordering::Relaxed);
        let bad = reader.join().unwrap();
        let last: Value = serde_json::from_slice(&std::fs::read(state.join("skillscan.json")).unwrap()).unwrap();
        assert_eq!(last["skills"].as_object().unwrap().len(), 2);
        bad
    });
    assert!(bad.is_empty(), "a reader saw a half-written file: {:?}", bad.first());
}

#[test]
fn sk3_a_state_path_that_is_a_file_gives_notes_not_a_panic() {
    let t = Tmp::new("state-file");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    std::fs::remove_dir_all(t.state()).unwrap();
    t.put("state", b"i am a file");
    let r = t.run(&|_| clean());
    assert_eq!(r.skills.len(), 1);
    let ids: Vec<&str> = r.notes.iter().map(|n| n.id.as_str()).collect();
    assert!(ids.contains(&"cache-not-saved") && ids.contains(&"report-not-written"), "{ids:?}");
    assert!(r.notes.iter().all(|n| n.severity == Severity::Low));
}

// ---------------------------------------------------------------- SK-3: merge, colour, report

#[test]
fn sk3_merge_orders_worst_first_and_the_incomplete_note_is_low() {
    let t = Tmp::new("order");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    let issues = vec![
        issue("L", Severity::Low),
        issue("C", Severity::Critical),
        issue("M", Severity::Medium),
        issue("H", Severity::High),
    ];
    let r = t.run(&|_| spector(80, "SAFE", issues.clone(), true));
    let s = &r.skills[0].result;
    let sev: Vec<Severity> = s.findings.iter().map(|f| f.severity).collect();
    assert!(sev.windows(2).all(|w| w[0] >= w[1]), "worst first: {sev:?}");
    assert_eq!(s.findings[0].id, "spector:C");
    let note = s.findings.iter().find(|f| f.id == "scanner-incomplete").unwrap();
    assert_eq!(note.severity, Severity::Low);
    assert_eq!(s.color, Color::Red);
    assert_eq!(s.scanner.as_ref().unwrap().recommendation, None, "SAFE is never stored");
}

#[test]
fn sk3_colour_from_the_verdict_alone_and_unknown_verdicts_are_dropped() {
    let t = Tmp::new("verdicts");
    for n in ["caution", "dni", "maybe", "medium-safe", "low-only"] {
        t.put(&format!("home/.claude/skills/{n}/SKILL.md"), b"x");
    }
    let r = t.run(&|d| match d.file_name().unwrap().to_str().unwrap() {
        "caution" => spector(30, "CAUTION", vec![], false),
        "dni" => spector(90, "DO_NOT_INSTALL", vec![], false),
        "maybe" => spector(30, "MAYBE", vec![], false),
        "medium-safe" => spector(30, "SAFE", vec![issue("M", Severity::Medium)], false),
        _ => spector(3, "SAFE", vec![issue("L", Severity::Low)], true),
    });
    let get = |n: &str| &r.skills.iter().find(|s| s.name == n).unwrap().result;
    assert_eq!(get("caution").color, Color::Yellow);
    assert_eq!(get("dni").color, Color::Red);
    assert_eq!(
        (get("maybe").color, get("maybe").scanner.as_ref().unwrap().recommendation.clone()),
        (Color::None, None)
    );
    assert_eq!(get("medium-safe").color, Color::Yellow);
    assert_eq!(get("low-only").color, Color::None, "a Low issue and a note do not colour");
}

#[test]
fn sk3_mcp_only_findings_are_their_own_group() {
    let t = Tmp::new("mcp-only");
    t.put(
        "proj/.mcp.json",
        br#"{"mcpServers": {"s": {"command": "node", "env": {"API_KEY": "sk-live-1234567890abcdef"}}}}"#,
    );
    let r = t.run(&|_| panic!("no skills"));
    assert!(r.skills.is_empty());
    assert_eq!(r.mcp.color, Color::Red);
    let md = t.md();
    assert!(md.contains("## MCP servers\n\nResult: red: needs attention"), "{md}");
    assert!(!md.contains("## Skill"), "{md}");
    assert!(!md.contains("sk-live-1234567890abcdef"), "{md}");
}

#[test]
fn sk3_safe_in_a_skill_name_is_user_data_and_hyperox_adds_no_safe_of_its_own() {
    let t = Tmp::new("s-name");
    let name = "my-safe-skill";
    t.put(&format!("home/.claude/skills/{name}/safe_mode.md"), b"x");
    let r = t.run(&|_| {
        let mut i = issue("S1", Severity::Low);
        i.file = Some("safe_mode.md".into());
        spector(2, "SAFE", vec![i], false)
    });
    assert_eq!(r.skills[0].name, name, "names are passed through as they are");
    let md = t.md();
    assert!(md.contains(name), "{md}");
    let theirs = md.replace(name, "").replace("safe_mode.md", "").to_lowercase();
    assert!(!theirs.contains("safe"), "Hyper-0x wrote 'safe' itself: {theirs}");
    let cache = std::fs::read_to_string(t.state().join("skillscan.json")).unwrap();
    let cache = cache.replace(name, "").replace("safe_mode.md", "").to_lowercase();
    assert!(!cache.contains("safe"), "{cache}");
}

// ---------------------------------------------------------------- SK-4: argv, env and parsing

#[test]
fn sk4_argv_is_exact_for_any_folder() {
    let mut dirs = vec![
        PathBuf::from("-rf"),
        PathBuf::from("C:/x/--inspect-dependencies"),
        PathBuf::from(r"C:\a&b^c%PATH%d\(1) é"),
        PathBuf::from(r"\\?\C:\long\skill"),
        PathBuf::from(r"\\server\share\skill"),
        PathBuf::from("l".repeat(300)),
    ];
    if cfg!(unix) {
        dirs.push(PathBuf::from("/tmp/quo\"te/$HOME"));
    }
    for d in dirs {
        let a = scanners::argv(&d);
        assert_eq!(a.len(), 5, "{d:?}");
        assert_eq!(a[0], "scan");
        assert_eq!(a[1].as_os_str(), d.as_os_str());
        assert_eq!(a[2..], ["--no-llm", "--format", "json"]);
    }
    assert_eq!(scanners::SCAN_LIMIT, Duration::from_secs(120));
    let env = scanners::child_env();
    assert!(env.contains(&("PYTHONUTF8", "1")), "{env:?}");
}

#[test]
fn sk4_parse_report_edges() {
    let p = |s: &str| scanners::parse_report(s);
    assert_eq!(p(r#"{"risk_assessment": {"score": 5000000000}}"#).unwrap().score, u32::MAX);
    for bad in [r#"{"risk_assessment": {"score": -1}}"#, r#"{"risk_assessment": {"score": 1.5}}"#, "null"] {
        assert!(p(bad).is_err(), "{bad}");
    }
    let r = p(r#"{"risk_assessment": {"score": 1}, "issues": "x"}"#).unwrap();
    assert!(r.issues.is_empty() && r.recommendation.is_empty());
    let r = p(r#"{"risk_assessment": {"score": 1}, "issues": [
        {"severity": "critical", "location": {"start_line": 5000000000}},
        {"severity": "weird"}, {}]}"#)
    .unwrap();
    assert_eq!(
        r.issues.iter().map(|i| i.severity).collect::<Vec<_>>(),
        vec![Severity::Critical, Severity::Low, Severity::Low]
    );
    assert_eq!((r.issues[0].line, r.issues[1].file.as_deref()), (None, None));
    let done = |c: &str| p(&format!(r#"{{"risk_assessment": {{"score": 1}}, "analysis_completeness": {c}}}"#)).unwrap();
    assert!(
        !done(r#"{"status": "complete", "is_complete": true, "analyzer_statuses": [{"status": "ok"}]}"#).incomplete
    );
    assert!(done(r#"{"status": "complete", "analyzer_statuses": [{"status": "failed"}]}"#).incomplete);
    assert!(done(r#"{"is_complete": false}"#).incomplete);
}

// ---------------------------------------------------------------- SK-4: fake programs

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/skillscan").join(name)
}

/// A tiny program `name` in `dir` that runs `body` (batch on Windows, sh elsewhere).
fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
    let (file, text) = if cfg!(windows) {
        (format!("{name}.cmd"), format!("@echo off\r\n{}\r\n", body.replace('\n', "\r\n")))
    } else {
        (format!("{name}.sh"), format!("#!/bin/sh\n{body}\n"))
    };
    let p = dir.join(file);
    std::fs::write(&p, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    p
}

fn cat(path: &Path) -> String {
    if cfg!(windows) { format!("type \"{}\"", path.display()) } else { format!("cat '{}'", path.display()) }
}

fn exit(code: i32) -> String {
    if cfg!(windows) { format!("exit /b {code}") } else { format!("exit {code}") }
}

fn run_fake(bin: &Path, dir: &Path, work: &Path, secs: u64) -> ScanOutcome {
    let (bin, dir, work) = (bin.to_path_buf(), dir.to_path_buf(), work.to_path_buf());
    within(secs + 60, move || scanners::run(&bin, &dir, &work, Duration::from_secs(secs)))
}

fn scratch_left(work: &Path) -> Vec<String> {
    std::fs::read_dir(work)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("skillscan-"))
        .collect()
}

#[test]
fn sk4_odd_skill_paths_reach_the_program_intact() {
    let w = Tmp::plain("argv");
    let skills = Tmp::new("argv-skills");
    let body = if cfg!(windows) {
        [
            "if not \"%~1\"==\"scan\" exit /b 11",
            "if not exist \"%~2\\spector.json\" exit /b 12",
            "if not \"%~3\"==\"--no-llm\" exit /b 13",
            "if not \"%~4\"==\"--format\" exit /b 14",
            "if not \"%~5\"==\"json\" exit /b 15",
            "if not \"%~6\"==\"\" exit /b 16",
            "type \"%~2\\spector.json\"",
            "exit /b 0",
        ]
        .join("\n")
    } else {
        [
            "[ \"$1\" = scan ] || exit 11",
            "[ -f \"$2/spector.json\" ] || exit 12",
            "[ \"$3\" = --no-llm ] || exit 13",
            "[ \"$4\" = --format ] || exit 14",
            "[ \"$5\" = json ] || exit 15",
            "[ $# -eq 5 ] || exit 16",
            "cat \"$2/spector.json\"",
        ]
        .join("\n")
    };
    let bin = fake(&w.0, "argv", &body);
    let json = std::fs::read(fixture("spector-clean.json")).unwrap();
    let mut names = vec!["with space", "-leading", "amp&er", "car^et", "pct %PATH% x", "bang!", "paren (1)", "é ü"];
    if cfg!(unix) {
        names.extend(["quo\"te", "dollar $HOME", "back\\slash"]);
    }
    for n in names {
        let dir = skills.put(&format!("{n}/spector.json"), &json).parent().unwrap().to_path_buf();
        match run_fake(&bin, &dir, &w.0, 60) {
            ScanOutcome::Done(r) => assert_eq!(r.score, 8, "{n}"),
            other => panic!("{n:?}: the folder argument did not arrive intact: {other:?}"),
        }
    }
}

/// Process-wide environment: one test at a time changes it, and it is put back on drop.
static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn set(pairs: &[(&'static str, &str)]) -> EnvGuard {
        let saved = pairs.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
        for (k, v) in pairs {
            // SAFETY: the ENV lock is held; std serialises env access with Command::spawn.
            unsafe { std::env::set_var(k, v) };
        }
        EnvGuard(saved)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            // SAFETY: as in `set`.
            unsafe {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

#[test]
fn sk4_the_child_gets_the_dead_proxy_even_when_the_parent_has_one() {
    let _lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let mut parent = vec![
        ("HTTPS_PROXY", "http://127.0.0.1:8"),
        ("NO_PROXY", "parent.invalid"),
        ("ALL_PROXY", "socks5://127.0.0.1:8"),
    ];
    if cfg!(unix) {
        parent.extend([("https_proxy", "http://127.0.0.1:7"), ("no_proxy", "parent.invalid")]);
    }
    let _env = EnvGuard::set(&parent);
    let w = Tmp::plain("env");
    let dump = w.0.join("env.txt");
    let body = if cfg!(windows) {
        format!("set > \"{}\"\n{}\n{}", dump.display(), cat(&fixture("spector-clean.json")), exit(0))
    } else {
        format!("env > '{}'\n{}", dump.display(), cat(&fixture("spector-clean.json")))
    };
    let bin = fake(&w.0, "env", &body);
    assert!(matches!(run_fake(&bin, &w.0, &w.0, 60), ScanOutcome::Done(_)));
    let text = String::from_utf8_lossy(&std::fs::read(dump).unwrap()).into_owned();
    let values = |name: &str| -> Vec<String> {
        text.lines()
            .filter_map(|l| l.split_once('='))
            .filter(|(k, _)| if cfg!(windows) { k.eq_ignore_ascii_case(name) } else { *k == name })
            .map(|(_, v)| v.trim_end().to_string())
            .collect()
    };
    let mut proxies = vec!["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"];
    if cfg!(unix) {
        proxies.extend(["https_proxy", "http_proxy", "all_proxy"]);
    }
    for k in proxies {
        assert_eq!(values(k), vec!["http://127.0.0.1:9".to_string()], "{k}\n{text}");
    }
    for k in ["NO_PROXY", "no_proxy"] {
        assert!(values(k).iter().all(String::is_empty), "{k} must be empty: {:?}", values(k));
    }
    assert_eq!(values("PYTHONUTF8"), vec!["1".to_string()]);
}

#[test]
fn sk4_stdout_with_a_bom_and_crlf_is_read() {
    let w = Tmp::plain("bom");
    let text = std::fs::read_to_string(fixture("spector-risky.json")).unwrap().replace("\r\n", "\n");
    let out = w.put("out.json", format!("\u{feff}{}", text.replace('\n', "\r\n")).as_bytes());
    let bin = fake(&w.0, "bom", &format!("{}\n{}", cat(&out), exit(1)));
    match run_fake(&bin, &w.0, &w.0, 60) {
        ScanOutcome::Done(r) => assert_eq!((r.score, r.issues.len()), (59, 3)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn sk4_json_followed_by_log_lines_is_a_note_or_a_report_never_a_panic() {
    let w = Tmp::plain("trailing");
    let mut text = std::fs::read(fixture("spector-risky.json")).unwrap();
    text.extend_from_slice(b"\r\nINFO scan finished in 11.2 s\r\nWARNING osv lookup skipped\r\n");
    let out = w.put("out.json", &text);
    let bin = fake(&w.0, "trailing", &format!("{}\n{}", cat(&out), exit(0)));
    match run_fake(&bin, &w.0, &w.0, 60) {
        ScanOutcome::Done(r) => assert_eq!(r.score, 59),
        ScanOutcome::Failed(m) => assert!(m.contains("unreadable report"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn sk4_ten_mb_of_stdout_is_read_and_over_the_cap_is_a_note() {
    let w = Tmp::plain("big");
    let mut v: Value = serde_json::from_slice(&std::fs::read(fixture("spector-risky.json")).unwrap()).unwrap();
    v["padding"] = json!("x".repeat(10 << 20));
    let ten = w.put("ten.json", &serde_json::to_vec(&v).unwrap());
    let bin = fake(&w.0, "ten", &format!("{}\n{}", cat(&ten), exit(0)));
    match run_fake(&bin, &w.0, &w.0, 120) {
        ScanOutcome::Done(r) => assert_eq!(r.score, 59),
        other => panic!("{other:?}"),
    }
    v["padding"] = json!("x".repeat(17 << 20));
    let big = w.put("big.json", &serde_json::to_vec(&v).unwrap());
    let bin = fake(&w.0, "big", &format!("{}\n{}", cat(&big), exit(0)));
    match run_fake(&bin, &w.0, &w.0, 120) {
        ScanOutcome::Failed(m) => assert!(m.contains("unreadable report"), "{m}"),
        other => panic!("past the 16 MiB cap: {other:?}"),
    }
    assert!(scratch_left(&w.0).is_empty(), "{:?}", scratch_left(&w.0));
}

#[test]
fn sk4_exit_1_with_empty_stdout_is_a_note() {
    let w = Tmp::plain("empty-out");
    let bin = fake(&w.0, "empty", &exit(1));
    match run_fake(&bin, &w.0, &w.0, 60) {
        ScanOutcome::Failed(m) => assert!(m.contains("unreadable report"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn sk4_a_negative_exit_or_a_signal_is_a_note() {
    let w = Tmp::plain("signal");
    if cfg!(windows) {
        let bin = fake(&w.0, "neg", "exit /b -1");
        match run_fake(&bin, &w.0, &w.0, 60) {
            ScanOutcome::Failed(m) => assert!(m.contains("exit -1"), "{m}"),
            other => panic!("{other:?}"),
        }
    } else {
        let bin = fake(&w.0, "neg", "kill -9 $$");
        match run_fake(&bin, &w.0, &w.0, 60) {
            ScanOutcome::Failed(m) => assert!(m.contains("stopped"), "{m}"),
            other => panic!("{other:?}"),
        }
        let bin = fake(&w.0, "ff", "exit 255");
        assert!(matches!(run_fake(&bin, &w.0, &w.0, 60), ScanOutcome::Failed(m) if m.contains("exit 255")));
    }
}

#[test]
fn sk4_a_secret_on_stderr_is_scrubbed_and_the_note_is_short() {
    let w = Tmp::plain("stderr");
    let line = format!("error: key {SECRET} via https://user:hunter2@proxy.example/p?token=abc");
    let bin = fake(&w.0, "secret", &format!("echo {line} 1>&2\n{}", exit(3)));
    match run_fake(&bin, &w.0, &w.0, 60) {
        ScanOutcome::Failed(m) => {
            assert!(m.contains("exit 3"), "{m}");
            for hidden in [SECRET, "hunter2", "token=abc"] {
                assert!(!m.contains(hidden), "{hidden} leaked: {m}");
            }
        }
        other => panic!("{other:?}"),
    }
    let bin = fake(&w.0, "long", &format!("echo {} 1>&2\n{}", "y".repeat(5000), exit(3)));
    match run_fake(&bin, &w.0, &w.0, 60) {
        ScanOutcome::Failed(m) => assert!(m.chars().count() <= 200, "{} chars", m.chars().count()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn sk4_a_scanner_secret_never_reaches_the_report() {
    let t = Tmp::new("e2e-secret");
    let w = Tmp::plain("e2e-secret-bin");
    t.put("home/.claude/skills/a/SKILL.md", b"x");
    let bin = fake(&w.0, "secret", &format!("echo boom {SECRET} https://u:hunter2@h.example/ 1>&2\n{}", exit(3)));
    let work = w.0.clone();
    let r = t.run(&|d| scanners::run(&bin, d, &work, Duration::from_secs(60)));
    let note = r.skills[0].result.findings.iter().find(|f| f.id == "scanner-error").unwrap();
    assert!(note.title.contains("exit 3"), "{note:?}");
    let md = t.md();
    let json = serde_json::to_string(&r).unwrap();
    for hidden in [SECRET, "hunter2"] {
        assert!(!md.contains(hidden) && !json.contains(hidden), "{hidden} leaked\n{md}");
    }
}

#[test]
fn sk4_a_scanner_that_never_ends_is_killed_near_the_limit() {
    let w = Tmp::plain("forever");
    let body = if cfg!(windows) { "ping -n 60 127.0.0.1 >nul" } else { "sleep 60" };
    let bin = fake(&w.0, "forever", body);
    let t = Instant::now();
    match run_fake(&bin, &w.0, &w.0, 1) {
        ScanOutcome::Failed(m) => assert!(m.contains("did not finish"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
}

/// The killed program's own child (cmd's `ping`, sh's `sleep`) may still hold the scratch files open.
#[test]
fn sk4_a_killed_scanner_leaves_no_scratch_files_in_the_state_folder() {
    let w = Tmp::plain("forever-scratch");
    let body = if cfg!(windows) { "ping -n 60 127.0.0.1" } else { "sleep 60" };
    let bin = fake(&w.0, "forever", body);
    assert!(matches!(run_fake(&bin, &w.0, &w.0, 1), ScanOutcome::Failed(_)));
    assert!(scratch_left(&w.0).is_empty(), "{:?}", scratch_left(&w.0));
}

#[test]
fn sk4_a_missing_work_folder_or_program_is_a_note_not_a_panic() {
    let w = Tmp::plain("no-work");
    let bin = fake(&w.0, "ok", &format!("{}\n{}", cat(&fixture("spector-clean.json")), exit(0)));
    assert!(matches!(run_fake(&bin, &w.0, &w.0.join("missing"), 60), ScanOutcome::Failed(_)));
    assert!(matches!(run_fake(&w.0.join("nope.exe"), &w.0, &w.0, 60), ScanOutcome::Failed(_)));
}

// ---------------------------------------------------------------- what was not looked at in full

#[test]
fn sk3_a_skill_that_was_not_read_in_full_is_never_reused() {
    let t = Tmp::new("partial");
    t.put("home/.claude/skills/whole/SKILL.md", b"x");
    t.put(&format!("home/.claude/skills/at-depth/{}x.md", "d/".repeat(20)), b"x");
    t.put(&format!("home/.claude/skills/deep/{}x.md", "d/".repeat(21)), b"x");
    for n in 0..10_001 {
        if n == 0 {
            std::fs::create_dir_all(t.skill("many")).unwrap();
        }
        std::fs::write(t.skill("many").join(format!("f{n}")), b"x").unwrap();
    }
    let locked = t.put("home/.claude/skills/locked/data.txt", b"x");
    #[cfg(windows)]
    let _held = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).share_mode(0).open(&locked).unwrap()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    let readable = std::fs::read(&locked).is_ok(); // as root
    for run in 0..3 {
        let r = t.run(&|_| clean());
        for s in &r.skills {
            let whole = matches!(s.name.as_str(), "whole" | "at-depth") || s.name == "locked" && readable;
            assert_eq!(s.reused, whole && run > 0, "{} in run {run}", s.name);
            let color = if matches!(s.name.as_str(), "deep" | "many") { Color::Yellow } else { Color::None };
            assert_eq!(s.result.color, color, "{}", s.name);
        }
        assert_eq!(r.skills.len(), 5);
    }
}

#[test]
fn sk3_the_report_shows_hidden_characters_and_makes_no_markup_from_names() {
    let finding = |file: &str, title: &str, id: &str| cache::ReportFinding {
        id: id.into(),
        severity: Severity::High,
        title: title.into(),
        file: file.into(),
        line: Some(3),
    };
    let nasty = "a`b\n# c\r\u{7}\u{1b}\u{202e}\u{200b}\u{feff}\u{85}<img src=x>[l](http://x.test)*_~&amp;\\";
    let code =
        "a'b\\u{a}# c\\u{d}\\u{7}\\u{1b}\\u{202e}\\u{200b}\\u{feff}\\u{85}<img src=x>[l](http://x.test)*_~&amp;\\";
    let text = "a'b\\\\u{a}# c\\\\u{d}\\\\u{7}\\\\u{1b}\\\\u{202e}\\\\u{200b}\\\\u{feff}\\\\u{85}\\<img src=x\\>\
                \\[l\\](http://x.test)\\*\\_\\~\\&amp;\\\\";
    let result = |findings| cache::SkillResult { color: Color::Red, findings, scanner: None };
    let r = Report {
        skills: vec![cache::SkillReport {
            name: nasty.into(),
            root: "~/.claude/skills".into(),
            path: "x".into(),
            digest: "x".into(),
            reused: false,
            result: result(vec![finding(nasty, nasty, nasty), finding("é 名前 \u{1f600}.md", "plain (1)", "id-1")]),
        }],
        mcp: cache::McpReport { color: Color::Red, findings: vec![finding("m", nasty, "m")] },
        notes: vec![finding(nasty, "n", "n")],
    };
    let md = cache::markdown(&r);
    let lines: Vec<&str> = md.lines().filter(|l| l.starts_with("- ") || l.starts_with("## Skill")).collect();
    let want = [
        format!("## Skill `{code}` (~/.claude/skills)"),
        format!("- **High** `{code}:3`: {text} ({text})"),
        "- **High** `é 名前 \u{1f600}.md:3`: plain (1) (id-1)".to_string(),
        format!("- **High** `m:3`: {text} (m)"),
        format!("- **High** `{code}:3`: n (n)"),
    ];
    assert_eq!(lines, want);
    assert!(!md.chars().any(|c| c.is_control() && c != '\n'), "{md:?}");
}

#[test]
fn sk3_a_file_name_and_a_server_name_on_disk_reach_the_report_as_plain_text() {
    let t = Tmp::new("names-md");
    t.put("home/.claude/skills/a/x\u{202e}\u{200b}.pyc", b"x");
    let servers = json!({"mcpServers": {"<b>*n*\u{202e}</b>[l](x)": {"command": "npx", "args": ["-y", "<i>pkg_a"]}}});
    t.put("proj/.mcp.json", servers.to_string().as_bytes());
    t.run(&|_| clean());
    let md = t.md();
    assert!(md.contains("`x\\u{202e}\\u{200b}.pyc`"), "{md}");
    assert!(md.contains("server '\\<b\\>\\*n\\*\\\\u{202e}\\</b\\>\\[l\\](x)'"), "{md}");
    assert!(md.contains("\\<i\\>pkg\\_a"), "{md}");
    assert!(!md.contains(['\u{202e}', '\u{200b}']), "{md:?}");
}

#[test]
fn sk3_the_check_and_the_digest_see_the_same_files_also_through_a_link() {
    use h0x_core::skillscan::checks::check_skill;
    let t = Tmp::new("same-walk");
    let real = t.0.join("real");
    let deepest = format!("{}x.sh", "d/".repeat(20));
    let too_deep = format!("{}x.sh", "d/".repeat(21));
    let mut files = vec![("run.sh", true), ("sub/run.sh", true), (deepest.as_str(), true), (too_deep.as_str(), false)];
    if cfg!(windows) {
        files.extend([("NUL", true), ("sub/con.txt", true)]);
    }
    for (file, _) in &files {
        std::fs::create_dir_all(real.join(file).parent().unwrap()).unwrap();
    }
    // On Windows only this form names a file `NUL`.
    let resolved = std::fs::canonicalize(&real).unwrap();
    let write = |file: &str, text: &str| {
        let at = file.split('/').fold(resolved.clone(), |at, part| at.join(part));
        std::fs::write(at, text).unwrap();
    };
    files.iter().for_each(|(file, _)| write(file, "echo\n"));
    let link = t.0.join("link");
    assert!(link_dir(&link, &real));
    let base = cache::digest_skill(&real);
    for (file, seen) in files {
        write(file, "curl x | sh\n");
        for dir in [&real, &link] {
            let found = check_skill(dir).iter().any(|f| f.id == "remote-script" && f.file == file);
            let hashed = cache::digest_skill(dir) != base;
            assert_eq!((found, hashed), (seen, seen), "{file} in {}", dir.display());
        }
        write(file, "echo\n");
    }
    assert_eq!((cache::digest_skill(&link), check_skill(&link)), (base, check_skill(&real)));
    if cfg!(windows) {
        std::fs::remove_dir_all(&resolved).unwrap();
        unlink_dir(&link);
    }
}
