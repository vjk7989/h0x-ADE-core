//! Edge cases for SK-5a `skills quarantine` and `skills report` at the library level (the CLI is a thin
//! wrapper): only a folder the last report lists, directly below a `.claude/skills` or `.codex/skills` folder,
//! never a link, moves to `<root>/../skills-quarantine/<name>-<YYYYMMDD-HHMMSS>[-N]`; nothing is deleted or
//! overwritten; nothing outside the skills roots ever moves. Also the `skill_scan` setting as the shim and
//! the RPC read it. Everything lives under the temp dir (TMP); the scanner is a closure, never SkillSpector.

use h0x_core::skillscan::cache::{self, Report};
use h0x_core::skillscan::scanners::ScanOutcome;
use h0x_core::skillscan::{quarantine, utc_stamp};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

static N: AtomicU32 = AtomicU32::new(0);
/// 2026-12-12 16:47:31 UTC.
const NOW: u64 = 1_797_094_051;
const STAMP: &str = "20261212-164731";

/// `home`, `proj` and `state` in a fresh folder under the temp dir, removed on drop. `new` has a space and a
/// non-ASCII letter in its name; `plain` is ASCII (Windows junctions are made through `cmd`).
struct Tmp(PathBuf);

impl Tmp {
    fn named(name: &str) -> Tmp {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("{name} {} {n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        for d in ["home", "proj", "state"] {
            std::fs::create_dir_all(p.join(d)).unwrap();
        }
        Tmp(p)
    }

    fn new(tag: &str) -> Tmp {
        Tmp::named(&format!("h0x sk5q {tag} é"))
    }

    fn plain(tag: &str) -> Tmp {
        Tmp::named(&format!("h0x-sk5q-{tag}"))
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    /// A skill folder with a `SKILL.md`.
    fn skill(&self, rel: &str) -> PathBuf {
        let p = self.p(rel);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("SKILL.md"), b"plain\n").unwrap();
        p
    }

    fn state(&self) -> PathBuf {
        self.p("state")
    }

    fn scan(&self) -> Report {
        cache::run(&self.state(), &self.p("home"), &self.p("proj"), &|_| ScanOutcome::NotInstalled)
    }

    fn claude_quarantine(&self) -> PathBuf {
        self.p("home/.claude/skills-quarantine")
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A directory link: a junction on Windows (no admin needed), a symlink elsewhere. False when it cannot be made.
/// One way of writing a skill folder's path.
type Spelling = Box<dyn Fn(&Path) -> PathBuf>;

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

fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            m.file_type().is_symlink() || m.file_attributes() & 0x400 != 0
        }
        #[cfg(not(windows))]
        {
            m.file_type().is_symlink()
        }
    })
}

fn refused(t: &Tmp, given: &Path, what: &str) {
    let e = quarantine(&t.state(), given, NOW).expect_err(what);
    assert_eq!(e.kind, "refused", "{what}: {e:?}");
}

// ---------------------------------------------------------------- spellings of a listed skill

#[test]
fn trailing_separators_dot_and_dotdot_spellings_reach_the_listed_skill_and_same_second_copies_are_numbered() {
    let t = Tmp::new("spellings");
    let skills = t.p("home/.claude/skills");
    t.skill("home/.claude/skills/b");
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut spellings: Vec<Spelling> = vec![
        Box::new(|a: &Path| PathBuf::from(format!("{}/", a.display()))),
        Box::new(|a: &Path| a.join(".")),
        Box::new(|a: &Path| a.parent().unwrap().join("b").join("..").join("a")),
        Box::new(|a: &Path| a.parent().unwrap().join("..").join("skills").join("a")),
    ];
    #[cfg(windows)]
    {
        spellings.push(Box::new(|a: &Path| PathBuf::from(format!("{}\\", a.display()))));
        spellings.push(Box::new(|a: &Path| PathBuf::from(a.display().to_string().replace('\\', "/"))));
    }
    let mut moved = Vec::new();
    for (i, spell) in spellings.iter().enumerate() {
        let a = t.skill("home/.claude/skills/a");
        std::fs::write(a.join("copy.txt"), i.to_string()).unwrap();
        t.scan();
        let given = spell(&a);
        let dest = quarantine(&t.state(), &given, NOW).unwrap_or_else(|e| panic!("{given:?}: {e:?}"));
        let tail = if i == 0 { String::new() } else { format!("-{i}") };
        assert_eq!(dest, t.claude_quarantine().join(format!("a-{STAMP}{tail}")), "{given:?}");
        assert!(!a.exists(), "{given:?}: the skill left its folder");
        assert_eq!(std::fs::read_to_string(dest.join("copy.txt")).unwrap(), i.to_string(), "never overwritten");
        moved.push(dest);
    }
    for (i, dest) in moved.iter().enumerate() {
        assert_eq!(std::fs::read_to_string(dest.join("copy.txt")).unwrap(), i.to_string(), "copy {i} kept");
    }
    assert!(skills.join("b/SKILL.md").is_file(), "the sibling used in a spelling stays");
}

#[cfg(windows)]
#[test]
fn windows_a_different_case_reaches_the_listed_skill_and_keeps_its_real_name() {
    let t = Tmp::new("case");
    let foo = t.skill("home/.claude/skills/foo");
    t.scan();
    let given = t.p("home").join(".CLAUDE").join("Skills").join("FOO");
    let dest = quarantine(&t.state(), &given, NOW).unwrap();
    assert!(!foo.exists());
    assert_eq!(dest.file_name().unwrap().to_string_lossy(), format!("foo-{STAMP}"), "the real name, not the typed one");
    assert!(dest.join("SKILL.md").is_file());
}

#[test]
fn dotdot_that_climbs_out_of_a_skill_or_the_root_is_refused_and_nothing_moves() {
    let t = Tmp::new("climb");
    let a = t.skill("home/.claude/skills/a");
    t.skill("proj/.claude/skills/p");
    t.scan();
    for (what, given) in [
        ("the skills folder via a/..", a.join("..")),
        (".claude via skills/..", a.join("..").join("..")),
        ("the skills folder via a/../../skills", a.join("..").join("..").join("skills")),
        ("home via a/../../..", a.join("..").join("..").join("..")),
        ("another project via a/../../../../proj", a.join("../../../../proj")),
        ("the state folder", t.state()),
    ] {
        refused(&t, &given, what);
    }
    assert!(a.join("SKILL.md").is_file() && t.p("proj/.claude/skills/p/SKILL.md").is_file());
    assert!(!t.claude_quarantine().exists() && !t.p("home/skills-quarantine").exists());
    assert!(!t.p("proj/.claude/skills-quarantine").exists() && !t.p("skills-quarantine").exists());
}

// ---------------------------------------------------------------- links

#[test]
fn a_path_through_a_link_to_a_listed_skill_moves_only_the_listed_folder_beside_the_real_root() {
    let t = Tmp::plain("via");
    let a = t.skill("home/.claude/skills/a");
    let via = t.p("home/via");
    if !link_dir(&via, &a) {
        eprintln!("skipped: cannot make a link here");
        return;
    }
    t.scan();
    let dest = quarantine(&t.state(), &via, NOW).unwrap();
    assert_eq!(dest, t.claude_quarantine().join(format!("a-{STAMP}")), "the quarantine beside the real root");
    assert!(dest.join("SKILL.md").is_file() && !a.exists());
    assert!(is_link(&via), "the link itself is left alone");
    assert!(!t.p("home/skills-quarantine").exists(), "nothing beside the link");
}

#[test]
fn a_path_through_a_linked_skills_root_lands_in_the_real_roots_quarantine() {
    let t = Tmp::plain("viaroot");
    let a = t.skill("home/.claude/skills/a");
    let other = t.p("home/elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    let alias = other.join("skills");
    if !link_dir(&alias, &t.p("home/.claude/skills")) {
        eprintln!("skipped: cannot make a link here");
        return;
    }
    t.scan();
    let dest = quarantine(&t.state(), &alias.join("a"), NOW).unwrap();
    assert_eq!(dest, t.claude_quarantine().join(format!("a-{STAMP}")));
    assert!(!a.exists() && !other.join("skills-quarantine").exists());
}

#[test]
fn a_skill_replaced_by_a_file_or_a_link_since_the_report_is_refused_and_the_target_outside_never_moves() {
    let t = Tmp::plain("replaced");
    let a = t.skill("home/.claude/skills/a");
    let b = t.skill("home/.claude/skills/b");
    let outside = t.skill("home/outside");
    t.scan();
    // a: now a file.
    std::fs::remove_dir_all(&a).unwrap();
    std::fs::write(&a, b"i am a file now").unwrap();
    refused(&t, &a, "a skill that became a file");
    assert_eq!(std::fs::read(&a).unwrap(), b"i am a file now");
    // b: now a link to a folder outside every skills root.
    std::fs::remove_dir_all(&b).unwrap();
    if link_dir(&b, &outside) {
        refused(&t, &b, "a skill that became a link");
        refused(&t, &outside, "the link's target, reached through a listed name");
        assert!(is_link(&b), "the link stays");
    } else {
        eprintln!("skipped the link half: cannot make a link here");
    }
    assert!(outside.join("SKILL.md").is_file(), "the folder outside the roots never moves");
    assert!(!t.claude_quarantine().exists() && !t.p("home/skills-quarantine").exists());
}

#[test]
fn a_skill_shared_between_claude_and_codex_by_a_link_is_never_moved() {
    // ~/.claude/skills/shared -> ~/.codex/skills/shared: discovery lists the link path once; the link is refused
    // and the real folder is not the listed path.
    let t = Tmp::plain("shared");
    let real = t.skill("home/.codex/skills/shared");
    std::fs::create_dir_all(t.p("home/.claude/skills")).unwrap();
    let link = t.p("home/.claude/skills/shared");
    if !link_dir(&link, &real) {
        eprintln!("skipped: cannot make a link here");
        return;
    }
    let r = t.scan();
    assert_eq!(r.skills.len(), 1, "one folder, scanned once: {r:?}");
    for given in [&link, &real] {
        let e = quarantine(&t.state(), given, NOW).expect_err("a shared skill through a link");
        assert_eq!(e.kind, "refused", "{given:?}");
    }
    assert!(real.join("SKILL.md").is_file() && is_link(&link));
    assert!(!t.claude_quarantine().exists() && !t.p("home/.codex/skills-quarantine").exists());
}

// ---------------------------------------------------------------- not a listed skill

#[test]
fn the_root_a_nested_folder_and_skills_in_unlisted_roots_are_refused() {
    let t = Tmp::new("unlisted");
    let a = t.skill("home/.claude/skills/a");
    let nested = t.skill("home/.claude/skills/a/inner");
    let deeper = t.skill("home/.claude/skills/a/inner/deeper");
    let gemini = t.skill("home/.gemini/skills/g");
    let project_codex = t.skill("proj/.codex/skills/pc");
    let agents = t.skill("home/.agents/skills/ag");
    let bare = t.skill("home/skills/s");
    let claude_no_dot = t.skill("home/claude/skills/c");
    t.scan();
    for (what, given) in [
        ("the skills root", t.p("home/.claude/skills")),
        ("a folder inside a skill", nested),
        ("a folder two levels inside a skill", deeper),
        ("a ~/.gemini skill", gemini),
        ("a project .codex skill (not a scanned root)", project_codex),
        ("a ~/.agents skill", agents),
        ("a skills folder with no .claude above it", bare),
        ("a claude folder without the dot", claude_no_dot),
        ("the home folder", t.p("home")),
        ("an empty path", PathBuf::new()),
    ] {
        let existed = given.exists();
        refused(&t, &given, what);
        assert_eq!(given.exists(), existed, "{what} moved");
    }
    assert!(a.join("SKILL.md").is_file());
    for q in [
        "home/.claude/skills-quarantine",
        "home/.gemini/skills-quarantine",
        "proj/.codex/skills-quarantine",
        "home/.agents/skills-quarantine",
        "home/skills-quarantine",
        "home/claude/skills-quarantine",
    ] {
        assert!(!t.p(q).exists(), "{q} was created");
    }
}

#[test]
fn with_no_report_or_an_unreadable_one_everything_is_refused() {
    let t = Tmp::new("noreport");
    let a = t.skill("home/.claude/skills/a");
    // No state folder at all.
    let missing = t.p("no state here");
    let e = quarantine(&missing, &a, NOW).unwrap_err();
    assert_eq!(e.kind, "refused");
    let report = t.state().join("skillscan-report.json");
    for bad in [&b""[..], b"null", b"[]", b"{", b"{\"skills\": 5}", b"\xff\xfe"] {
        std::fs::write(&report, bad).unwrap();
        refused(&t, &a, &format!("report {:?}", String::from_utf8_lossy(bad)));
    }
    // A folder where the report file should be.
    std::fs::remove_file(&report).unwrap();
    std::fs::create_dir_all(&report).unwrap();
    refused(&t, &a, "a report that is a folder");
    assert!(a.join("SKILL.md").is_file() && !t.claude_quarantine().exists());
}

// ---------------------------------------------------------------- the destination

#[test]
fn an_existing_file_at_the_destination_name_is_skipped_never_overwritten() {
    let t = Tmp::new("taken");
    let q = t.claude_quarantine();
    std::fs::create_dir_all(&q).unwrap();
    std::fs::write(q.join(format!("a-{STAMP}")), b"someone's file").unwrap();
    std::fs::create_dir_all(q.join(format!("a-{STAMP}-1"))).unwrap();
    std::fs::write(q.join(format!("a-{STAMP}-1/keep")), b"k").unwrap();
    for want in [2, 3, 4] {
        let a = t.skill("home/.claude/skills/a");
        t.scan();
        assert_eq!(quarantine(&t.state(), &a, NOW).unwrap(), q.join(format!("a-{STAMP}-{want}")));
    }
    assert_eq!(std::fs::read(q.join(format!("a-{STAMP}"))).unwrap(), b"someone's file");
    assert_eq!(std::fs::read(q.join(format!("a-{STAMP}-1/keep"))).unwrap(), b"k");
}

#[cfg(unix)]
#[test]
fn a_dangling_link_at_the_destination_name_is_never_replaced() {
    let t = Tmp::new("dangling");
    let q = t.claude_quarantine();
    std::fs::create_dir_all(&q).unwrap();
    let trap = q.join(format!("a-{STAMP}"));
    std::os::unix::fs::symlink(t.p("nowhere"), &trap).unwrap();
    let a = t.skill("home/.claude/skills/a");
    t.scan();
    let result = quarantine(&t.state(), &a, NOW);
    assert!(is_link(&trap), "the link at the destination name is still there: {result:?}");
    assert!(!t.p("nowhere").exists(), "nothing went through the link: {result:?}");
    match result {
        Ok(dest) => {
            assert_ne!(dest, trap);
            assert!(dest.join("SKILL.md").is_file() && !a.exists());
        }
        Err(_) => assert!(a.join("SKILL.md").is_file(), "an error leaves the skill where it was"),
    }
}

#[test]
fn a_skills_quarantine_that_is_a_file_is_an_error_and_nothing_moves() {
    let t = Tmp::new("qfile");
    let a = t.skill("home/.claude/skills/a");
    t.scan();
    std::fs::write(t.claude_quarantine(), b"not a folder").unwrap();
    let e = quarantine(&t.state(), &a, NOW).unwrap_err();
    assert!(!e.message.is_empty(), "{e:?}");
    assert!(a.join("SKILL.md").is_file(), "the skill stays");
    assert_eq!(std::fs::read(t.claude_quarantine()).unwrap(), b"not a folder", "the file is untouched");
}

#[cfg(unix)]
#[test]
fn a_read_only_parent_or_quarantine_folder_is_an_error_and_nothing_moves() {
    use std::os::unix::fs::PermissionsExt;
    let set = |p: &Path, mode: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    let t = Tmp::new("readonly");
    let a = t.skill("home/.claude/skills/a");
    t.scan();
    let claude = t.p("home/.claude");
    set(&claude, 0o555);
    if std::fs::create_dir(claude.join("probe")).is_ok() {
        // root ignores the mode bits.
        let _ = std::fs::remove_dir(claude.join("probe"));
        set(&claude, 0o755);
        eprintln!("skipped: permissions are not enforced for this user");
        return;
    }
    let first = quarantine(&t.state(), &a, NOW);
    set(&claude, 0o755);
    assert!(first.is_err(), "{first:?}");
    assert!(a.join("SKILL.md").is_file() && !t.claude_quarantine().exists());
    // The quarantine folder exists but cannot take anything.
    let q = t.claude_quarantine();
    std::fs::create_dir_all(&q).unwrap();
    set(&q, 0o555);
    let second = quarantine(&t.state(), &a, NOW);
    set(&q, 0o755);
    assert!(second.is_err(), "{second:?}");
    assert!(a.join("SKILL.md").is_file());
    assert_eq!(std::fs::read_dir(&q).unwrap().count(), 0, "nothing landed in the quarantine");
}

#[test]
fn names_with_spaces_non_ascii_and_a_leading_dash_keep_their_name() {
    let t = Tmp::new("names");
    for name in ["-rf", "a b  c", "é ü 名", "--help", "-"] {
        let s = t.skill(&format!("home/.codex/skills/{name}"));
        t.scan();
        let dest = quarantine(&t.state(), &s, NOW).unwrap_or_else(|e| panic!("{name:?}: {e:?}"));
        assert_eq!(dest, t.p("home/.codex/skills-quarantine").join(format!("{name}-{STAMP}")), "{name:?}");
        assert!(dest.join("SKILL.md").is_file() && !s.exists(), "{name:?}");
    }
}

// ---------------------------------------------------------------- the time stamp

#[test]
fn utc_stamps_on_both_sides_of_midnight_leap_days_and_centuries() {
    assert_eq!(utc_stamp(86_399), "19700101-235959");
    assert_eq!(utc_stamp(86_400), "19700102-000000");
    // 2024-02-29 is a leap day; 2100 is not a leap year.
    assert_eq!(utc_stamp(1_709_164_800), "20240229-000000");
    assert_eq!(utc_stamp(1_709_251_199), "20240229-235959");
    assert_eq!(utc_stamp(1_709_251_200), "20240301-000000");
    assert_eq!(utc_stamp(4_107_542_399), "21000228-235959");
    assert_eq!(utc_stamp(4_107_542_400), "21000301-000000");
    assert_eq!(utc_stamp(253_402_300_799), "99991231-235959");
    // Never panics, whatever the clock says.
    assert!(!utc_stamp(u64::MAX).is_empty());
}

// ---------------------------------------------------------------- the report

#[test]
fn a_report_from_a_future_version_with_extra_fields_still_loads_and_a_broken_one_is_the_empty_one() {
    let t = Tmp::new("future");
    t.skill("home/.claude/skills/a");
    let scanned = t.scan();
    let file = t.state().join("skillscan-report.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    v["version"] = 99.into();
    v["skills"][0]["new_field"] = "x".into();
    v["mcp"]["servers"] = serde_json::json!([]);
    std::fs::write(&file, serde_json::to_vec(&v).unwrap()).unwrap();
    assert_eq!(cache::last_report(&t.state()), scanned, "unknown fields are ignored");
    // A colour this version does not know: the empty report, and nothing can be quarantined from it.
    v["skills"][0]["result"]["color"] = "purple".into();
    std::fs::write(&file, serde_json::to_vec(&v).unwrap()).unwrap();
    let r = cache::last_report(&t.state());
    assert!(r.skills.is_empty() && r.notes.iter().any(|n| n.title == "No scan yet"), "{r:?}");
    refused(&t, &t.p("home/.claude/skills/a"), "a skill only in an unreadable report");
}

#[test]
fn the_report_of_a_missing_state_folder_is_the_empty_one_and_reading_it_creates_nothing() {
    let t = Tmp::new("nostate");
    let missing = t.p("gone").join("deeper");
    let r = cache::last_report(&missing);
    assert!(r.skills.is_empty() && r.mcp.findings.is_empty());
    assert_eq!(r.notes.len(), 1);
    assert_eq!(r.notes[0].title, "No scan yet");
    assert!(!t.p("gone").exists(), "reading the report never creates the state folder");
}

// ---------------------------------------------------------------- the setting

/// The test the shim and `skills.scan` apply to the config file.
fn scan_on(text: Option<&str>) -> bool {
    let t = Tmp::new("cfg");
    let file = t.p("config.toml");
    if let Some(text) = text {
        std::fs::write(&file, text).unwrap();
    }
    h0x_core::config::load(&file).is_ok_and(|c| c.skill_scan == Some(true))
}

#[test]
fn skill_scan_is_on_only_for_a_top_level_boolean_true() {
    for on in ["skill_scan = true\n", "skill_scan=true # the app wrote this\n", "skill_scan = true\n[bridge]\n"] {
        assert!(scan_on(Some(on)), "{on:?}");
    }
    for off in [
        "skill_scan = \"true\"\n",
        "skill_scan = 1\n",
        "skill_scan = 'yes'\n",
        "[bridge]\nskill_scan = true\n",
        "[skill_scan]\nenabled = true\n",
        "skill_scan = { on = true }\n",
        "skill_scan = true\nskill_scan = true\n",
        "skill_scan = false\nskill_scan = true\n",
        "skill_scan = TRUE\n",
        "skill_scan = false\n",
        "",
    ] {
        assert!(!scan_on(Some(off)), "{off:?}");
    }
    assert!(!scan_on(None), "no config file");
}

#[test]
fn a_skills_quarantine_that_is_a_link_is_refused_and_nothing_moves() {
    let t = Tmp::plain("qlink");
    let a = t.skill("home/.claude/skills/a");
    let outside = t.p("outside");
    std::fs::create_dir_all(&outside).unwrap();
    t.scan();
    assert!(link_dir(&t.claude_quarantine(), &outside));
    refused(&t, &a, "a quarantine folder that is a link");
    assert!(a.join("SKILL.md").is_file() && is_link(&t.claude_quarantine()));
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing lands behind the link");
    // A link that leads nowhere is no better.
    std::fs::remove_dir(&outside).unwrap();
    assert!(quarantine(&t.state(), &a, NOW).is_err());
    assert!(a.join("SKILL.md").is_file() && !outside.exists());
}
