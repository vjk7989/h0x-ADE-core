//! Static checks on agent skills and MCP configs. Pure Rust, no network, nothing is run.

pub mod cache;
pub mod checks;
pub mod mcp;
pub mod scanners;
mod scripts;

/// How bad a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

/// One thing a check found. `file` is relative to the scanned folder (`/` separators), `.` for the folder itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub id: &'static str,
    pub severity: Severity,
    pub title: String,
    pub file: String,
    pub line: Option<u32>,
}

use crate::rpc::RpcError;
use std::path::{Path, PathBuf};

/// The home folder as the environment spells it (`HOME`, else `USERPROFILE`).
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Scan every skill and the MCP configs for `cwd` now, with the installed SkillSpector (a missing one is a note),
/// and save the report under `state`.
pub fn scan_now(state: &Path, cwd: &Path) -> Result<cache::Report, RpcError> {
    scan_now_cancellable(state, cwd, &std::sync::atomic::AtomicBool::new(false))
}

/// `scan_now`, stopped early (the scanner killed, no report written) when `cancel` becomes true.
pub fn scan_now_cancellable(
    state: &Path,
    cwd: &Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<cache::Report, RpcError> {
    let home = home_dir().ok_or_else(|| RpcError::internal("no home folder".to_string()))?;
    // Saved paths must not depend on the folder a later command runs in.
    let cwd = std::path::absolute(cwd).map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(cache::run(state, &home, &cwd, &|dir| scanners::scan_skill_cancellable(state, dir, cancel)))
}

/// `YYYYMMDD-HHMMSS` in UTC.
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rest = secs % 86400;
    // Civil date from days since 1970-01-01.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}-{:02}{:02}{:02}", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// Move a skill folder from the last report out of the way, to `<its skills folder>/../skills-quarantine/<name>-<UTC time>`.
/// Only a folder the last report lists, directly below a `.claude/skills` or `.codex/skills` folder, that is not a link.
/// Nothing is ever deleted or overwritten. Returns the new path.
pub fn quarantine(state: &Path, given: &Path, now: u64) -> Result<PathBuf, RpcError> {
    let refuse = |why: &str| {
        RpcError::new("refused", why.to_string(), "run `h0x-core skills scan`, then quarantine a skill it lists")
    };
    let report = cache::last_report(state);
    let given = std::path::absolute(given).map_err(|_| refuse("that folder does not exist"))?;
    let want = std::fs::canonicalize(given).map_err(|_| refuse("that folder does not exist"))?;
    let listed = report
        .skills
        .iter()
        .filter_map(|s| std::path::absolute(&s.path).ok())
        .find(|p| std::fs::canonicalize(p).is_ok_and(|c| c == want))
        .ok_or_else(|| refuse("that folder is not a skill in the last report"))?;
    let meta = std::fs::symlink_metadata(&listed).map_err(|_| refuse("that folder does not exist"))?;
    if checks::is_link(&meta) || !meta.is_dir() {
        return Err(refuse("that skill is a link or not a folder: nothing was moved"));
    }
    let root = listed.parent().ok_or_else(|| refuse("that folder has no skills folder above it"))?;
    let root_name = root.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let grand =
        root.parent().and_then(|g| g.file_name()).map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let in_a_root = root_name == "skills" && (grand == ".claude" || grand == ".codex");
    if !in_a_root
        || std::fs::canonicalize(root).ok().map(|r| r.join(listed.file_name().unwrap_or_default())) != Some(want)
    {
        return Err(refuse("that folder is not directly below a skills folder"));
    }
    let quarantine = root.parent().unwrap_or(root).join("skills-quarantine");
    std::fs::create_dir_all(&quarantine)
        .map_err(|e| RpcError::internal(format!("cannot create {}: {e}", quarantine.display())))?;
    if !std::fs::symlink_metadata(&quarantine).is_ok_and(|m| m.is_dir() && !checks::is_link(&m)) {
        return Err(refuse("the quarantine folder is a link or not a folder: nothing was moved"));
    }
    let name = listed.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for n in 0..1000 {
        let tail = if n == 0 { String::new() } else { format!("-{n}") };
        let dest = quarantine.join(format!("{name}-{}{tail}", utc_stamp(now)));
        // A dangling link is a taken name too: never rename onto anything.
        if std::fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        return std::fs::rename(&listed, &dest)
            .map(|()| dest)
            .map_err(|e| RpcError::internal(format!("cannot move the skill: {e}")));
    }
    Err(RpcError::internal("no free name in the quarantine folder".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamps() {
        assert_eq!(utc_stamp(0), "19700101-000000");
        assert_eq!(utc_stamp(951_782_400 + 86_399), "20000229-235959");
        assert_eq!(utc_stamp(1_797_094_051), "20261212-164731");
        assert_eq!(utc_stamp(4_102_444_800), "21000101-000000");
    }

    use super::cache::{Report, run};
    use super::scanners::ScanOutcome;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            let p = std::env::temp_dir().join(format!(
                "h0x quarantine é {} {}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            for d in ["home", "proj", "state"] {
                std::fs::create_dir_all(p.join(d)).unwrap();
            }
            Tmp(p)
        }
        fn skill(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("SKILL.md"), b"x").unwrap();
            p
        }
        fn scan(&self) -> Report {
            run(&self.0.join("state"), &self.0.join("home"), &self.0.join("proj"), &|_| ScanOutcome::NotInstalled)
        }
        fn state(&self) -> PathBuf {
            self.0.join("state")
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn no_report_yet_is_the_empty_shape_with_a_note() {
        let t = Tmp::new();
        let r = cache::last_report(&t.state());
        assert!(r.skills.is_empty() && r.mcp.findings.is_empty());
        assert_eq!(r.notes.len(), 1);
        assert_eq!(r.notes[0].title, "No scan yet");
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v.as_object().unwrap().keys().cloned().collect::<Vec<_>>(), ["mcp", "notes", "skills"]);
    }

    #[test]
    fn the_last_report_is_what_the_scan_saved_and_a_broken_file_is_the_empty_one() {
        let t = Tmp::new();
        t.skill("home/.claude/skills/a");
        let scanned = t.scan();
        assert_eq!(cache::last_report(&t.state()), scanned);
        std::fs::write(t.state().join("skillscan-report.json"), b"{broken").unwrap();
        assert_eq!(cache::last_report(&t.state()).notes[0].title, "No scan yet");
    }

    #[test]
    fn a_listed_skill_moves_to_the_quarantine_folder_beside_its_skills_folder() {
        let t = Tmp::new();
        let a = t.skill("home/.claude/skills/a b é");
        t.skill("home/.claude/skills/keep");
        t.scan();
        let moved = quarantine(&t.state(), &a, 1_797_094_051).unwrap();
        assert_eq!(moved, t.0.join("home/.claude/skills-quarantine/a b é-20261212-164731"));
        assert!(!a.exists() && moved.join("SKILL.md").is_file());
        assert!(t.0.join("home/.claude/skills/keep/SKILL.md").is_file(), "nothing else moved");
    }

    #[test]
    fn project_and_codex_skills_work_and_a_taken_name_gets_a_number() {
        let t = Tmp::new();
        let p = t.skill("proj/.claude/skills/p");
        let c = t.skill("home/.codex/skills/c");
        t.scan();
        assert_eq!(
            quarantine(&t.state(), &p, 5).unwrap(),
            t.0.join("proj/.claude/skills-quarantine/p-19700101-000005")
        );
        let c1 = quarantine(&t.state(), &c, 5).unwrap();
        assert_eq!(c1, t.0.join("home/.codex/skills-quarantine/c-19700101-000005"));
        // The same skill again at the same second: the first copy is never overwritten.
        t.skill("home/.codex/skills/c");
        t.scan();
        let c2 = quarantine(&t.state(), &t.0.join("home/.codex/skills/c"), 5).unwrap();
        assert_eq!(c2, t.0.join("home/.codex/skills-quarantine/c-19700101-000005-1"));
        assert!(c1.join("SKILL.md").is_file() && c2.join("SKILL.md").is_file());
    }

    #[test]
    fn anything_else_is_refused_and_nothing_moves() {
        let t = Tmp::new();
        let a = t.skill("home/.claude/skills/a");
        let nested = t.skill("home/.claude/skills/a/inner");
        let unlisted = t.skill("home/elsewhere/x");
        t.scan();
        let late = t.skill("home/.claude/skills/late");
        for (what, path) in [
            ("a folder inside a skill", &nested),
            ("a folder that is not a skill", &unlisted),
            ("a skill added after the scan", &late),
            ("the skills folder", &t.0.join("home/.claude/skills")),
            ("a missing path", &t.0.join("home/.claude/skills/nope")),
            ("a file", &a.join("SKILL.md")),
        ] {
            let existed = path.exists();
            let e = quarantine(&t.state(), path, 1).unwrap_err();
            assert_eq!(e.kind, "refused", "{what}: {e:?}");
            assert_eq!(path.exists(), existed, "{what} was moved");
        }
        assert!(!t.0.join("home/.claude/skills-quarantine").exists(), "nothing was created");
        // No report at all.
        let t2 = Tmp::new();
        let b = t2.skill("home/.claude/skills/b");
        assert_eq!(quarantine(&t2.state(), &b, 1).unwrap_err().kind, "refused");
        assert!(b.exists());
    }

    #[test]
    fn a_skill_that_is_a_link_is_refused() {
        let t = Tmp::new();
        let real = t.skill("home/real");
        let link = t.0.join("home/.claude/skills/linked");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&real, &link).is_ok();
        #[cfg(windows)]
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .is_ok_and(|o| o.status.success());
        if !made {
            eprintln!("skipped: cannot make a link here");
            return;
        }
        let r = t.scan();
        assert_eq!(r.skills.len(), 1, "a linked skill folder is scanned");
        assert_eq!(quarantine(&t.state(), &link, 1).unwrap_err().kind, "refused");
        assert!(real.join("SKILL.md").is_file() && std::fs::symlink_metadata(&link).is_ok());
    }
}
