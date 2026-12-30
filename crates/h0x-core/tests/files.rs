//! file read, write, edit: an agent's hands on files, here or on a machine.

#![cfg(unix)]

mod common;

use common::*;
use std::os::unix::fs::PermissionsExt;

fn source() -> String {
    (1..=6000).map(|i| format!("fn f{i}() -> u32 {{\n    {i}\n}}\n")).collect()
}

#[test]
fn files_are_written_read_and_edited_here_and_on_a_machine() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    let src = source(); // ~150 KB: past one argument's limit
    let here = s.root.display().to_string();
    for (on, home) in [(&["--cwd", &here][..], &s), (&["--on", "rohan"][..], &rohan)] {
        let file = |args: &[&'static str]| [&["file"], &args[..1], on, &args[1..]].concat();
        let w = s.hc_input(&[&["--json"][..], &file(&["write", "src/lib.rs"])].concat(), src.as_bytes());
        assert!(w.status.success(), "{on:?}: {}", String::from_utf8_lossy(&w.stderr));
        let path = home.root.join("src/lib.rs");
        let w: serde_json::Value = serde_json::from_slice(&w.stdout).unwrap();
        assert_eq!((w["path"].as_str(), w["bytes"].as_u64()), (path.to_str(), Some(src.len() as u64)), "folder made");

        let read = s.core(&file(&["read", "src/lib.rs"]));
        assert!(read.stdout == src.as_bytes() && read.stderr.is_empty(), "{on:?}: all of it, as is");
        let part = s.core(&file(&["read", "src/lib.rs", "--offset", "4", "--limit", "3"]));
        assert_eq!(String::from_utf8_lossy(&part.stdout), "fn f2() -> u32 {\n    2\n}\n");
        assert_eq!(String::from_utf8_lossy(&part.stderr).trim(), "[h0x-core] lines 4-6 of 18000");

        const NEW_FN: &str = "fn added() -> u32 {\n    0\n}\n\nfn f5000() -> u32 {";
        s.json(&file(&[
            "edit",
            "src/lib.rs",
            "--old",
            "fn f5000() -> u32 {",
            "--new",
            NEW_FN,
            "--old",
            "    7\n",
            "--new",
            "    70\n",
        ]));
        let edited = src.replace("fn f5000() -> u32 {", NEW_FN).replace("    7\n", "    70\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited, "{on:?}");

        // All or none: the second edit is ambiguous, so the first isn't made either.
        let (code, e) =
            s.err(&file(&["edit", "src/lib.rs", "--old", "fn f1(", "--new", "fn g1(", "--old", "u32", "--new", "u64"]));
        assert_eq!((code, e["error"]["kind"].as_str()), (1, Some("edit_failed")), "{e}");
        assert!(e["error"]["message"].as_str().unwrap().contains("6001 times"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited, "untouched");
    }
}

#[test]
fn a_write_swaps_the_file_in_whole_and_keeps_what_it_was() {
    let s = Session::new();
    let dir = s.root.join("w");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("run.sh");
    std::fs::write(&script, "old").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
    std::os::unix::fs::symlink("run.sh", dir.join("link")).unwrap();
    let cwd = dir.display().to_string();

    assert!(s.hc_input(&["file", "write", "--cwd", &cwd, "link"], b"#!/bin/sh\n").status.success());
    assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\n", "through the link");
    assert!(dir.join("link").is_symlink(), "the link stays a link");
    assert_eq!(std::fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o750, "its mode kept");
    let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names.len(), 2, "no temp file left: {names:?}");
    std::os::unix::fs::symlink("later.sh", dir.join("dangling")).unwrap();
    assert!(s.hc_input(&["file", "write", "--cwd", &cwd, "dangling"], b"x").status.success());
    assert_eq!(std::fs::read_to_string(dir.join("later.sh")).unwrap(), "x", "made where the link points");
    assert!(dir.join("dangling").is_symlink());

    // A relative --cwd starts where h0x-core runs, not where the core does.
    let read = s.cmd().current_dir(&s.root).args(["file", "read", "--cwd", "w", "run.sh"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&read.stdout), "#!/bin/sh\n");

    assert_eq!(s.err(&["--json", "file", "read", "--cwd", &cwd, "nope"]).0, 3, "not_found");
    std::fs::write(dir.join("bin"), b"\xff\xfe").unwrap();
    assert_eq!(s.err(&["--json", "file", "read", "--cwd", &cwd, "bin"]).1["error"]["kind"], "not_text");
    // Never what could block or never end, never past the limits.
    assert!(std::process::Command::new("mkfifo").arg(dir.join("fifo")).status().unwrap().success());
    std::fs::File::create(dir.join("huge")).unwrap().set_len(65 << 20).unwrap();
    for name in ["fifo", "huge"] {
        assert_eq!(s.err(&["--json", "file", "read", "--cwd", &cwd, name]).1["error"]["kind"], "invalid_params");
    }
    let big = s.hc_input(&["--json", "file", "write", "--cwd", &cwd, "big"], &vec![b'x'; (8 << 20) + 1]);
    assert!(String::from_utf8_lossy(&big.stderr).contains("invalid_params"), "8 MB at most");
}

#[test]
fn an_empty_write_is_refused_unless_asked_for_here_and_on_a_machine() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    let here = s.root.display().to_string();
    for (on, home) in [(&["--cwd", &here][..], &s), (&["--on", "rohan"][..], &rohan)] {
        let write = |args: &[&str], input: &[u8]| s.hc_input(&[&["--json", "file", "write"], on, args].concat(), input);
        std::fs::write(home.root.join("kept"), "old").unwrap();
        for name in ["kept", "made/new"] {
            let out = write(&[name], b"");
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(2), "{on:?} {name}: {err}");
            assert!(err.contains("usage") && err.contains("--allow-empty"), "{on:?} {name}: {err}");
        }
        assert_eq!(std::fs::read_to_string(home.root.join("kept")).unwrap(), "old", "{on:?}: as it was");
        assert!(!home.root.join("made").exists(), "{on:?}: not even its folder");

        for (args, input) in [(&["kept"][..], &b"\n"[..]), (&["kept", "--allow-empty"][..], &b"x"[..])] {
            assert!(write(args, input).status.success(), "{on:?} {args:?}");
            assert_eq!(std::fs::read(home.root.join("kept")).unwrap(), input, "{on:?} {args:?}");
        }
        for name in ["kept", "made/new"] {
            let out = write(&["--allow-empty", name], b"");
            assert!(out.status.success(), "{on:?} {name}: {}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(std::fs::read(home.root.join(name)).unwrap(), b"", "{on:?} {name}");
        }
    }
    // The API takes what it is given.
    let to = s.root.join("api");
    std::fs::write(&to, "old").unwrap();
    let r = s.connect().call(1, "file.write", serde_json::json!({"path": to, "data": ""}));
    assert_eq!(r["result"]["bytes"], 0, "{r}");
    assert_eq!(std::fs::read(&to).unwrap(), b"");
}

/// Each of these takes 8 MB raw, which must fit in one message once encoded.
#[test]
fn a_write_a_put_and_an_exec_input_of_8_mb_all_arrive_whole() {
    let s = Session::new();
    let most = vec![0u8; 8 << 20];
    let to = s.root.join("written");
    let out = s.hc_input(&["--json", "file", "write", to.to_str().unwrap()], &most);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(std::fs::read(&to).unwrap() == most);

    let t = run(&s, &["sleep", "100"]);
    let put = s.json(&["put", &t, to.to_str().unwrap()]);
    assert!(std::fs::read(put["path"].as_str().unwrap()).unwrap() == most);

    let out = s.hc_input(&["exec", "-i", "wc", "-c"], &most);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), most.len().to_string());
}
