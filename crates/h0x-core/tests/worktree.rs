//! worktree.create -> list -> merge -> remove over RPC, against the real `h0x-wt`, through an
//! isolated core installed the way a release is (`h0x-core-tools/h0x-wt` beside `h0x-core`).
//! `H0X_WT_BIN` names the built tool; CI always sets it, and a missing one fails there.

#![cfg(unix)]

mod common;

use common::*;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

/// A session whose core sits in an install folder with the tool beside it; None when no tool is
/// given (a local run without one). In CI that is a failure, never a skip.
fn installed() -> Option<Session> {
    let Some(tool) = std::env::var_os("H0X_WT_BIN") else {
        assert!(std::env::var_os("CI").is_none(), "H0X_WT_BIN must name the built h0x-wt in CI");
        eprintln!("skipped: H0X_WT_BIN is not set");
        return None;
    };
    assert!(Path::new(&tool).is_file(), "H0X_WT_BIN is not a file: {tool:?}");
    let mut s = Session::new();
    let install = s.root.join("install dir");
    std::fs::create_dir_all(install.join("h0x-core-tools")).unwrap();
    // A copy, not a link: the core finds the tool beside its real path.
    std::fs::copy(BIN, install.join("h0x-core")).unwrap();
    std::fs::copy(&tool, install.join("h0x-core-tools/h0x-wt")).unwrap();
    s.bin = install.join("h0x-core");
    // No global or system git config; the commits get their identity from each repository.
    s.env.push(("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()));
    s.env.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
    Some(s)
}

fn git(s: &Session, dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).env("HOME", &s.root).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
    for (k, _) in std::env::vars() {
        if k.starts_with("GIT_") && !k.starts_with("GIT_CONFIG") {
            cmd.env_remove(k);
        }
    }
    let out = cmd.args(["-c", "commit.gpgsign=false"]).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(s: &Session, dir: &Path, file: &str, text: &str) {
    std::fs::write(dir.join(file), text).unwrap();
    git(s, dir, &["add", "."]);
    git(s, dir, &["commit", "-q", "-m", file]);
}

fn repo(s: &Session, name: &str) -> std::path::PathBuf {
    let dir = s.root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    git(s, &dir, &["init", "-q", "-b", "main"]);
    git(s, &dir, &["config", "user.name", "t"]);
    git(s, &dir, &["config", "user.email", "t@example.com"]);
    commit(s, &dir, "a.txt", "one\n");
    dir
}

fn ok(r: &Value) -> &Value {
    assert!(r.get("error").is_none(), "{r}");
    &r["result"]
}

fn kind(r: &Value) -> &str {
    r["error"]["data"]["kind"].as_str().unwrap_or("")
}

#[test]
fn create_list_merge_and_remove_through_the_core() {
    let Some(s) = installed() else { return };
    let main = repo(&s, "proj é");
    let folder = main.display().to_string();
    s.json(&["server", "status"]); // starts the core
    let mut c = s.connect();

    // create: a new branch under the home's worktrees folder.
    let r = c.call(1, "worktree.create", json!({"branch": "feat/x", "folder": folder}));
    let x = ok(&r).clone();
    let x_path = x["path"].as_str().unwrap().to_string();
    assert_eq!(x["new_branch"], true, "{r}");
    assert!(x_path.ends_with("/.h0x/worktrees/proj é/feat-x"), "{x_path}");
    // The branch already has a worktree.
    let r = c.call(2, "worktree.create", json!({"branch": "feat/x", "folder": folder}));
    assert_eq!(kind(&r), "checked_out", "{r}");

    // list: the main checkout first, then the new one.
    let r = c.call(3, "worktree.list", json!({"folder": folder}));
    let l = ok(&r);
    assert_eq!(l["default_branch"], "main", "{r}");
    let paths: Vec<&str> = l["worktrees"].as_array().unwrap().iter().map(|w| w["path"].as_str().unwrap()).collect();
    assert_eq!(l["worktrees"][0]["main"], true, "{r}");
    assert!(paths.contains(&x_path.as_str()), "{paths:?}");

    // dirty: remove is refused unless forced; the main checkout is never removed.
    commit(&s, Path::new(&x_path), "b.txt", "two\n");
    std::fs::write(Path::new(&x_path).join("scratch.txt"), "x").unwrap();
    git(&s, Path::new(&x_path), &["add", "scratch.txt"]);
    let r = c.call(4, "worktree.remove", json!({"path": x_path}));
    assert_eq!(kind(&r), "dirty", "{r}");
    assert!(Path::new(&x_path).is_dir());
    let r = c.call(5, "worktree.remove", json!({"path": folder, "force": true}));
    assert_eq!(kind(&r), "main_checkout", "{r}");
    assert!(main.join("a.txt").is_file());
    git(&s, Path::new(&x_path), &["reset", "-q", "scratch.txt"]);
    std::fs::remove_file(Path::new(&x_path).join("scratch.txt")).unwrap();

    // merge (squash): the work lands on main, the worktree and branch are gone.
    let r = c.call(6, "worktree.merge", json!({"path": x_path}));
    let m = ok(&r);
    assert_eq!((m["target"].as_str(), m["merged"].clone()), (Some("main"), json!(true)), "{r}");
    assert!(main.join("b.txt").is_file());
    assert!(!Path::new(&x_path).exists());
    assert!(!git(&s, &main, &["branch", "--list", "feat/x"]).contains("feat/x"));

    // remove: a clean worktree whose work is not in main keeps its branch.
    let r = c.call(7, "worktree.create", json!({"branch": "feat/y", "folder": folder}));
    let y_path = ok(&r)["path"].as_str().unwrap().to_string();
    commit(&s, Path::new(&y_path), "c.txt", "three\n");
    let r = c.call(8, "worktree.remove", json!({"path": y_path}));
    let removed = ok(&r);
    assert_eq!(removed["branch_deleted"], false, "{r}");
    assert!(!Path::new(&y_path).exists());
    assert!(git(&s, &main, &["branch", "--list", "feat/y"]).contains("feat/y"));
}

#[test]
fn checking_a_removal_answers_like_it_and_changes_nothing() {
    let Some(s) = installed() else { return };
    let main = repo(&s, "check");
    let folder = main.display().to_string();
    s.json(&["server", "status"]); // starts the core
    let mut c = s.connect();
    let r = c.call(1, "worktree.create", json!({"branch": "feat/k", "folder": folder}));
    let path = ok(&r)["path"].as_str().unwrap().to_string();
    let listing = |c: &mut Conn| ok(&c.call(2, "worktree.list", json!({"folder": folder}))).clone();

    std::fs::write(Path::new(&path).join("scratch.txt"), "x").unwrap();
    let before = listing(&mut c);
    let r = c.call(3, "worktree.remove", json!({"path": path, "check": true}));
    assert_eq!(kind(&r), "dirty", "{r}");
    let r = c.call(4, "worktree.remove", json!({"path": path, "check": true, "force": true}));
    assert_eq!(ok(&r)["branch_deleted"], false, "{r}");
    let r = c.call(5, "worktree.remove", json!({"path": folder, "check": true, "force": true}));
    assert_eq!(kind(&r), "main_checkout", "{r}");
    assert_eq!(listing(&mut c), before);
    assert_eq!(std::fs::read_to_string(Path::new(&path).join("scratch.txt")).unwrap(), "x");

    std::fs::remove_file(Path::new(&path).join("scratch.txt")).unwrap();
    let before = listing(&mut c);
    let r = c.call(6, "worktree.remove", json!({"path": path, "check": true}));
    ok(&r);
    assert_eq!(listing(&mut c), before);
    assert!(Path::new(&path).join("a.txt").is_file());
    assert!(git(&s, &main, &["branch", "--list", "feat/k"]).contains("feat/k"));
    ok(&c.call(7, "worktree.remove", json!({"path": path})));
    assert!(!Path::new(&path).exists());
}

#[test]
fn a_conflicting_merge_changes_nothing_and_names_the_files() {
    let Some(s) = installed() else { return };
    let main = repo(&s, "conflict");
    let folder = main.display().to_string();
    s.json(&["server", "status"]); // starts the core
    let mut c = s.connect();
    let r = c.call(1, "worktree.create", json!({"branch": "feat/c", "folder": folder}));
    let path = ok(&r)["path"].as_str().unwrap().to_string();
    commit(&s, Path::new(&path), "a.txt", "theirs\n");
    commit(&s, &main, "a.txt", "ours\n");
    let (main_tip, branch_tip) = (git(&s, &main, &["rev-parse", "main"]), git(&s, &main, &["rev-parse", "feat/c"]));

    let r = c.call(2, "worktree.merge", json!({"path": path}));
    assert_eq!(kind(&r), "conflict", "{r}");
    assert!(r["error"]["message"].as_str().unwrap().contains("a.txt"), "{r}");
    assert_eq!(git(&s, &main, &["rev-parse", "main"]), main_tip);
    assert_eq!(git(&s, &main, &["rev-parse", "feat/c"]), branch_tip);
    assert!(Path::new(&path).is_dir());
    assert_eq!(git(&s, Path::new(&path), &["status", "--porcelain"]), "");
}

// --- what the sessions hint and the manual promise (TEAM-2 test writer) ------------------------

/// `h0x-core worktree <args>` typed in `dir`: its answer, or the error.
fn worktree(s: &Session, dir: &Path, args: &[&str]) -> Result<Value, Value> {
    let out = s.cmd().current_dir(dir).arg("worktree").args(args).output().unwrap();
    let text = String::from_utf8(if out.status.success() { out.stdout } else { out.stderr }).unwrap();
    // The JSON error is the last line; warnings may come first. An answer may span lines.
    let json = if out.status.success() { text.as_str() } else { text.trim_end().lines().last().unwrap_or("") };
    let value: Value = serde_json::from_str(json).unwrap_or_else(|e| panic!("{args:?}: {e}: {text}"));
    if out.status.success() { Ok(value) } else { Err(value["error"].clone()) }
}

/// The folder `worktree create <branch>` in `dir` returned.
fn created(s: &Session, dir: &Path, branch: &str) -> std::path::PathBuf {
    let made = worktree(s, dir, &["create", branch]).unwrap_or_else(|e| panic!("{branch}: {e}"));
    made["path"].as_str().unwrap().into()
}

fn read(file: impl AsRef<Path>) -> String {
    std::fs::read_to_string(file.as_ref()).unwrap()
}

#[test]
fn of_two_sessions_that_change_the_same_line_the_first_is_merged_and_the_second_told() {
    let Some(s) = installed() else { return };
    let main = repo(&s, "two sessions");
    let (one, two) = (created(&s, &main, "one"), created(&s, &main, "two"));
    commit(&s, &one, "a.txt", "from one\n");
    commit(&s, &two, "a.txt", "from two\n");
    let merged = worktree(&s, &main, &["merge", one.to_str().unwrap()]).unwrap();
    assert_eq!((merged["merged"].as_bool(), one.exists()), (Some(true), false), "{merged}");
    let tip = git(&s, &main, &["rev-parse", "main"]);

    let refused = worktree(&s, &main, &["merge", two.to_str().unwrap()]).unwrap_err();
    assert_eq!(refused["kind"], "conflict", "{refused}");
    assert!(refused["message"].as_str().unwrap().contains("a.txt"), "{refused}");
    assert_eq!((git(&s, &main, &["rev-parse", "main"]), read(main.join("a.txt"))), (tip, "from one\n".into()));
    assert_eq!(read(two.join("a.txt")), "from two\n", "the second's work is still there");
    assert_eq!(git(&s, &main, &["status", "--porcelain"]), "");
}

#[test]
fn unsaved_work_is_never_removed_and_goes_along_in_a_merge() {
    let Some(s) = installed() else { return };
    let main = repo(&s, "unsaved");
    // New files only, and changes only.
    for (branch, file) in [("untracked", "new.txt"), ("changed", "a.txt")] {
        let folder = created(&s, &main, branch);
        std::fs::write(folder.join(file), "unsaved\n").unwrap();
        let list = worktree(&s, &main, &["list"]).unwrap();
        let listed = list["worktrees"].as_array().unwrap().iter().find(|w| w["branch"] == branch).unwrap();
        assert_eq!((&listed["dirty"], &listed["ahead"]), (&json!(true), &json!(0)), "{listed}");
        let refused = worktree(&s, &main, &["remove", folder.to_str().unwrap()]).unwrap_err();
        assert_eq!(refused["kind"], "dirty", "{branch}: {refused}");
        assert_eq!(read(folder.join(file)), "unsaved\n", "{branch}");

        let merged = worktree(&s, &main, &["merge", folder.to_str().unwrap()]).unwrap();
        assert_eq!(merged["merged"], true, "{branch}: {merged}");
        assert_eq!(read(main.join(file)), "unsaved\n", "{branch}");
        assert!(!folder.exists(), "{branch}");
    }
}

#[test]
fn a_merge_over_unsaved_changes_in_the_main_folder_changes_nothing() {
    let Some(s) = installed() else { return };
    let main = repo(&s, "main in use");
    let folder = created(&s, &main, "fix");
    commit(&s, &folder, "a.txt", "from the session\n");
    std::fs::write(main.join("a.txt"), "the person is typing\n").unwrap();
    let tip = git(&s, &main, &["rev-parse", "main"]);
    let refused = worktree(&s, &main, &["merge", folder.to_str().unwrap()]).unwrap_err();
    assert!(!refused["message"].as_str().unwrap().is_empty(), "{refused}");
    assert_eq!(read(main.join("a.txt")), "the person is typing\n");
    assert_eq!(git(&s, &main, &["rev-parse", "main"]), tip);
    assert_eq!(read(folder.join("a.txt")), "from the session\n");
}

/// Whatever the name: a clear error, or a folder of its own below `~/.h0x/worktrees`.
#[test]
fn an_odd_branch_name_never_gives_a_folder_elsewhere_or_a_shared_one() {
    let Some(s) = installed() else { return };
    let main = repo(&s, "names");
    let place = s.root.join(".h0x").join("worktrees");
    let mut folders = std::collections::BTreeSet::new();
    let long = "x".repeat(255);
    let good =
        ["feat/x", "feat-x", "Feat/X", "fix-\u{1f980}", "\u{5de5}\u{4f5c}", "a.b", "R&D", "$(id)", "100%", "it's"];
    for name in good.into_iter().chain([long.as_str()]) {
        match worktree(&s, &main, &["create", "--", name]) {
            Ok(made) => {
                let folder = std::fs::canonicalize(made["path"].as_str().unwrap()).unwrap();
                let place = std::fs::canonicalize(&place).unwrap();
                assert!(folder.starts_with(&place) && folder != place, "{name:?}: {folder:?}");
                assert!(folders.insert(folder.clone()), "{name:?} shares {folder:?}");
                assert_eq!(made["branch"], name, "{made}");
            }
            Err(e) => assert!(!e["message"].as_str().unwrap().is_empty(), "{name:?}: {e}"),
        }
    }
    assert!(folders.len() >= 4, "ordinary names work: {folders:?}");
    let before = git(&s, &main, &["worktree", "list"]);
    for name in [
        "",
        " ",
        "a b",
        "..",
        "../x",
        "a/../../x",
        "a..b",
        "-x",
        "--force",
        "/tmp/x",
        ".",
        "./x",
        ".hidden",
        "a/",
        "C:\\x",
        "~",
        "a\nb",
        "x.lock",
        "@",
        "HEAD~1",
    ] {
        let e = worktree(&s, &main, &["create", "--", name]).expect_err(name);
        assert_eq!(e["kind"], "invalid_params", "{name:?}: {e}");
        assert!(!e["message"].as_str().unwrap().is_empty(), "{name:?}: {e}");
    }
    // Typed without `--`, a leading dash is a usage error, not an option.
    let out = s.cmd().current_dir(&main).args(["worktree", "create", "-x"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(git(&s, &main, &["worktree", "list"]), before);
}

#[test]
fn an_existing_branch_is_checked_out_with_its_work_and_only_once() {
    let Some(s) = installed() else { return };
    let main = repo(&s, "existing");
    git(&s, &main, &["checkout", "-q", "-b", "old"]);
    commit(&s, &main, "old.txt", "kept\n");
    git(&s, &main, &["checkout", "-q", "main"]);
    let made = worktree(&s, &main, &["create", "old"]).unwrap();
    assert_eq!(made["new_branch"], false, "{made}");
    assert_eq!(read(Path::new(made["path"].as_str().unwrap()).join("old.txt")), "kept\n");
    for branch in ["old", "main"] {
        let again = worktree(&s, &main, &["create", branch]).unwrap_err();
        assert_eq!(again["kind"], "checked_out", "{branch}: {again}");
    }
}

#[test]
fn outside_a_repository_create_says_so_and_leaves_nothing() {
    let Some(s) = installed() else { return };
    let plain = s.root.join("plain folder");
    std::fs::create_dir_all(&plain).unwrap();
    let e = worktree(&s, &plain, &["create", "x"]).unwrap_err();
    assert_eq!(e["kind"], "not_git", "{e}");
    assert!(!s.root.join(".h0x").exists());
}

/// There is no branch to start from or to merge into: the hint's fallback (different files) is due.
#[test]
fn in_a_repository_without_commits_create_says_so_and_leaves_nothing() {
    let Some(s) = installed() else { return };
    let empty = s.root.join("no commits");
    std::fs::create_dir_all(&empty).unwrap();
    git(&s, &empty, &["init", "-q", "-b", "main"]);
    std::fs::write(empty.join("mine.txt"), "not committed yet\n").unwrap();
    let e = worktree(&s, &empty, &["create", "x"]).expect_err("a folder without the person's files");
    assert!(!e["message"].as_str().unwrap().is_empty(), "{e}");
    assert!(!s.root.join(".h0x/worktrees/no commits/x").exists());
    assert_eq!(git(&s, &empty, &["worktree", "list"]).lines().count(), 1);
}
