//! Edge cases for `h0x-core skills scan|report|quarantine|install` (SK-5a) as a program: JSON when piped, odd
//! saved reports, a missing state folder, `--cwd` spellings, relative quarantine paths, and `install` with a fake
//! `uv` already in place (never a real download, never the real SkillSpector). An isolated home, state, config
//! and session in a temp folder (TMP) whose name has a space and a non-ASCII letter.
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_h0x-core");

struct Home {
    root: PathBuf,
}

impl Home {
    fn new(tag: &str) -> Home {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("h0x sk5 cli {tag} ü-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["home", "proj", "state", "config", "run", "tmp", "ade", "appdata"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Home { root }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn state(&self) -> PathBuf {
        let state = self.p("state").join("h0x-core").join("test");
        std::fs::create_dir_all(&state).unwrap();
        state
    }

    fn skill(&self, rel: &str) -> PathBuf {
        let dir = self.p(rel);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "plain instructions\n").unwrap();
        dir
    }

    fn config(&self, text: &str) {
        let dir = self.p("config").join("h0x-core");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), text).unwrap();
    }

    /// The program in `cwd`, with `extra` environment on top of the isolated one.
    fn run_in(&self, cwd: &Path, args: &[&str], extra: &[(&str, OsString)]) -> Output {
        let mut cmd = Command::new(BIN);
        cmd.env_clear();
        for keep in ["PATH", "SystemRoot", "windir", "PATHEXT"] {
            if let Some(v) = std::env::var_os(keep) {
                cmd.env(keep, v);
            }
        }
        let home = self.p("home");
        let tmp = self.p("tmp");
        cmd.env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("H0X_CORE_SESSION", "test")
            .env("HC_SESSION", "test")
            .env("H0X_ADE_HOME", self.p("ade"))
            .env("XDG_STATE_HOME", self.p("state"))
            .env("XDG_CONFIG_HOME", self.p("config"))
            .env("XDG_RUNTIME_DIR", self.p("run"))
            .env("APPDATA", self.p("appdata"))
            .env("LOCALAPPDATA", self.p("appdata"))
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .env("TMPDIR", &tmp)
            .env("NO_COLOR", "1");
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.current_dir(cwd).args(args).stdin(Stdio::null()).output().unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.p("proj"), args, &[])
    }

    /// One line of JSON on stdout and success.
    fn json_of(out: Output, args: &[&str]) -> Value {
        let stdout = String::from_utf8(out.stdout).expect("stdout is UTF-8");
        assert!(out.status.success(), "{args:?}: {}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
        assert_eq!(stdout.trim_end().lines().count(), 1, "{args:?}: one line: {stdout:?}");
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{args:?}: not JSON ({e}): {stdout:?}"))
    }

    fn json(&self, args: &[&str]) -> Value {
        Home::json_of(self.run(args), args)
    }

    fn fails_of(out: Output, args: &[&str]) -> String {
        assert!(!out.status.success(), "{args:?} unexpectedly succeeded: {}", String::from_utf8_lossy(&out.stdout));
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(out.stdout.is_empty(), "{args:?}: stdout must stay empty");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap_or_else(|| panic!("not an object: {v}")).keys().cloned().collect();
    k.sort();
    k
}

fn names(v: &Value) -> Vec<String> {
    let mut n: Vec<String> =
        v["skills"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_string()).collect();
    n.sort();
    n
}

fn no_scan_yet(v: &Value) -> bool {
    v["skills"] == serde_json::json!([])
        && v["notes"].as_array().is_some_and(|n| n.iter().any(|n| n["title"] == "No scan yet"))
}

// ---------------------------------------------------------------- JSON when piped

#[test]
fn piped_output_is_json_without_the_flag() {
    let h = Home::new("piped");
    h.skill("home/.claude/skills/a");
    for args in [&["skills", "report"][..], &["skills", "scan"]] {
        let v = h.json(args);
        assert_eq!(keys(&v), ["mcp", "notes", "report_path", "skills"], "{args:?}: {v}");
    }
    let v = h.json(&["skills", "report"]);
    assert_eq!(names(&v), ["a"], "the report after the scan: {v}");
}

// ---------------------------------------------------------------- report

#[test]
fn report_with_a_corrupt_odd_or_future_saved_file_still_prints_a_report() {
    let h = Home::new("odd-report");
    let file = h.state().join("skillscan-report.json");
    for bad in [&b"{broken"[..], b"", b"null", b"[1,2]", b"{\"skills\":[{\"name\":1}]}", b"\xff\xfe\x00"] {
        std::fs::write(&file, bad).unwrap();
        let v = h.json(&["skills", "report", "--json"]);
        assert!(no_scan_yet(&v), "{:?}: {v}", String::from_utf8_lossy(bad));
    }
    // A later version's file: extra fields are fine, the skills it lists are shown.
    h.skill("home/.claude/skills/a");
    let scanned = h.json(&["skills", "scan", "--json"]);
    let mut future = scanned.clone();
    future["version"] = 7.into();
    future["skills"][0]["added_later"] = true.into();
    std::fs::write(&file, serde_json::to_vec(&future).unwrap()).unwrap();
    assert_eq!(h.json(&["skills", "report", "--json"]), scanned);
    // A folder where the file should be.
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir_all(&file).unwrap();
    assert!(no_scan_yet(&h.json(&["skills", "report", "--json"])));
}

#[test]
fn report_with_no_state_folder_at_all_is_the_empty_report() {
    let h = Home::new("no-state");
    let missing = h.p("missing state").join("deeper");
    let out = h.run_in(&h.p("proj"), &["skills", "report", "--json"], &[("XDG_STATE_HOME", missing.into())]);
    let v = Home::json_of(out, &["skills", "report"]);
    assert_eq!(keys(&v), ["mcp", "notes", "report_path", "skills"]);
    assert_eq!(v["mcp"]["color"], "none");
    assert!(no_scan_yet(&v), "{v}");
}

// ---------------------------------------------------------------- scan

#[test]
fn scan_works_with_skill_scan_off_and_a_cwd_with_no_claude_lists_only_home_skills() {
    let h = Home::new("off");
    h.config("skill_scan = false\n");
    h.skill("home/.claude/skills/h");
    let bare = h.p("bare project");
    std::fs::create_dir_all(&bare).unwrap();
    let v = Home::json_of(h.run_in(&bare, &["skills", "scan", "--json"], &[]), &["skills", "scan"]);
    assert_eq!(names(&v), ["h"], "{v}");
    let v = h.json(&["skills", "scan", "--json", "--cwd", bare.to_str().unwrap()]);
    assert_eq!(names(&v), ["h"], "{v}");
    assert!(h.state().join("skillscan-report.json").is_file(), "saved even with the setting off");
}

#[test]
fn scan_with_a_relative_cwd_uses_that_project_and_saves_absolute_paths() {
    let h = Home::new("relcwd");
    h.skill("proj/sub/.claude/skills/x");
    let v = h.json(&["skills", "scan", "--json", "--cwd", "sub"]);
    assert_eq!(names(&v), ["x"], "{v}");
    for s in v["skills"].as_array().unwrap() {
        let path = s["path"].as_str().unwrap();
        assert!(Path::new(path).is_absolute(), "a saved skill path is absolute (quarantine runs elsewhere): {path}");
    }
}

#[test]
fn a_relative_scan_never_lets_quarantine_move_a_same_named_folder_in_another_project() {
    // `skills scan --cwd sub` from proj, then `skills quarantine` of other/sub/... from `other`: the folder in
    // `other` was never scanned and must stay.
    let h = Home::new("decoy");
    let listed = h.skill("proj/sub/.claude/skills/x");
    let decoy = h.skill("other/sub/.claude/skills/x");
    h.json(&["skills", "scan", "--json", "--cwd", "sub"]);
    let args = ["skills", "quarantine", "--json", decoy.to_str().unwrap()];
    let out = h.run_in(&h.p("other"), &args, &[]);
    Home::fails_of(out, &args);
    assert!(decoy.join("SKILL.md").is_file(), "the unscanned folder moved");
    assert!(!h.p("other/sub/.claude/skills-quarantine").exists());
    assert!(listed.join("SKILL.md").is_file());
}

#[test]
fn scan_with_a_cwd_that_is_a_file_or_missing_never_lists_a_project_skill() {
    let h = Home::new("badcwd");
    h.skill("home/.claude/skills/h");
    h.skill("proj/.claude/skills/here");
    let file = h.p("proj/file.txt");
    std::fs::write(&file, "x").unwrap();
    for cwd in [file.clone(), h.p("proj/nope"), h.p("proj/file.txt/.claude")] {
        let args = ["skills", "scan", "--json", "--cwd", cwd.to_str().unwrap()];
        let out = h.run(&args);
        if out.status.success() {
            let v = Home::json_of(out, &args);
            assert_eq!(names(&v), ["h"], "{cwd:?}: only the home skills, never the process's own folder: {v}");
        } else {
            // A usage error (exit 2), as for the RPC's bad folder: nothing on stdout, the JSON error on stderr.
            assert_eq!(out.status.code(), Some(2), "{cwd:?}: {}", String::from_utf8_lossy(&out.stderr));
            assert!(out.stdout.is_empty(), "{cwd:?}: stdout must stay empty");
            assert!(String::from_utf8_lossy(&out.stderr).contains("not an existing folder"), "{cwd:?}");
        }
    }
    assert!(file.is_file() && !h.p("proj/nope").exists(), "a scan creates nothing in the project");
}

// ---------------------------------------------------------------- quarantine

#[test]
fn quarantine_by_a_relative_path_and_a_leading_dash_name() {
    let h = Home::new("relq");
    let dash = h.skill("home/.claude/skills/-dash é");
    let plain = h.skill("home/.claude/skills/plain");
    h.json(&["skills", "scan", "--json"]);
    let root = h.p("home/.claude/skills");
    let args = ["skills", "quarantine", "--json", "--", "-dash é"];
    let v = Home::json_of(h.run_in(&root, &args, &[]), &args);
    let moved = PathBuf::from(v["quarantined"].as_str().unwrap());
    assert_eq!(moved.parent().unwrap(), h.p("home/.claude/skills-quarantine"), "{v}");
    assert!(moved.file_name().unwrap().to_string_lossy().starts_with("-dash é-"), "{v}");
    assert!(!dash.exists() && moved.join("SKILL.md").is_file());
    // ./plain/ from the skills folder.
    let args = ["skills", "quarantine", "--json", "./plain/"];
    let v = Home::json_of(h.run_in(&root, &args, &[]), &args);
    assert!(!plain.exists() && PathBuf::from(v["quarantined"].as_str().unwrap()).join("SKILL.md").is_file());
}

#[test]
fn quarantine_refusals_exit_1_with_empty_stdout_and_create_nothing() {
    let h = Home::new("refuse");
    let a = h.skill("home/.claude/skills/a");
    let a_str = a.to_str().unwrap();
    // Before any scan.
    let args = ["skills", "quarantine", a_str];
    let stderr = Home::fails_of(h.run(&args), &args);
    assert!(!stderr.trim().is_empty());
    h.json(&["skills", "scan", "--json"]);
    let root_slash = format!("{}/", h.p("home/.claude/skills").display());
    let up = format!("{a_str}/..");
    let nested = h.skill("home/.claude/skills/a/inner");
    for given in [root_slash.as_str(), up.as_str(), nested.to_str().unwrap(), "."] {
        let args = ["skills", "quarantine", given];
        Home::fails_of(h.run(&args), &args);
    }
    assert!(a.join("SKILL.md").is_file() && nested.is_dir());
    assert!(!h.p("home/.claude/skills-quarantine").exists());
}

#[cfg(windows)]
#[test]
fn windows_quarantine_with_another_case_and_a_trailing_backslash_moves_the_real_folder() {
    let h = Home::new("wincase");
    let foo = h.skill("home/.claude/skills/Foo");
    h.json(&["skills", "scan", "--json"]);
    let given = format!("{}\\.CLAUDE\\SKILLS\\foo\\", h.p("home").display());
    let args = ["skills", "quarantine", "--json", given.as_str()];
    let v = h.json(&args);
    let moved = PathBuf::from(v["quarantined"].as_str().unwrap());
    assert!(!foo.exists() && moved.join("SKILL.md").is_file(), "{v}");
    assert!(moved.file_name().unwrap().to_string_lossy().starts_with("Foo-"), "the real name: {v}");
}

// ---------------------------------------------------------------- install (fake uv: no download, no SkillSpector)

/// A fake `uv` where `skills install` looks for one (the safeagents install root), logging its arguments and
/// `UV_*` folders to `uv-calls`, then exiting with `code`.
#[cfg(unix)]
fn fake_uv(h: &Home, code: u8) -> (PathBuf, PathBuf) {
    let root = h.state().join("safeagents");
    let uv = root.join("uv").join("uv");
    std::fs::create_dir_all(uv.parent().unwrap()).unwrap();
    let calls = h.p("uv-calls");
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
    std::fs::write(
        &uv,
        format!(
            "#!/bin/sh\n{{ printf '%s\\n' \"$*\"; printf '%s\\n' \"$UV_TOOL_DIR\" \"$UV_TOOL_BIN_DIR\" \"$UV_CACHE_DIR\"; }} >> {}\nexit {code}\n",
            q(&calls)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&uv, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (root, calls)
}

#[cfg(unix)]
#[test]
fn install_with_uv_already_there_runs_the_pinned_line_under_the_safeagents_root_and_empties_the_cache() {
    let h = Home::new("install");
    let (root, calls) = fake_uv(&h, 0);
    let cache = root.join("cache");
    std::fs::create_dir_all(cache.join("wheels")).unwrap();
    std::fs::write(cache.join("wheels/w.whl"), b"x").unwrap();
    let v = h.json(&["skills", "install", "--json"]);
    assert_eq!(v, serde_json::json!({"installed": true}));
    let log = std::fs::read_to_string(&calls).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 4, "uv ran once, nothing was downloaded first: {log}");
    assert_eq!(lines[0], "tool install --python 3.13 --exclude-newer 2026-12-13 skillspector==2.13.8");
    for (line, dir) in lines[1..].iter().zip(["tool", "toolbin", "cache"]) {
        assert_eq!(Path::new(line), root.join(dir), "the same root as safeagents");
    }
    assert!(!cache.exists(), "the uv cache is deleted after the install");
    assert!(!h.state().join("safeagents-install.lock").exists(), "the shared lock is released");
    assert!(h.state().join("logs/skillspector-install.log").is_file());
}

#[cfg(unix)]
#[test]
fn a_failing_install_exits_1_names_its_log_and_releases_the_lock() {
    let h = Home::new("install-fail");
    let (_, calls) = fake_uv(&h, 3);
    let args = ["skills", "install", "--json"];
    let stderr = Home::fails_of(h.run(&args), &args);
    assert!(stderr.contains("skillspector-install.log"), "{stderr}");
    assert!(calls.is_file(), "uv ran");
    assert!(!h.state().join("safeagents-install.lock").exists(), "the shared lock is released");
}
