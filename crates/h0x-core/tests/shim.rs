//! `claude` typed by hand (SC-SHIM): the core's program started under the name `claude` finds the
//! real one further down PATH (skipping shim folders, so no loop), adds HyperOx's `--settings` only
//! when its core vouches for the terminal and the person gave none, and passes everything else and
//! the exit code through. A fake `claude` prints its arguments, one `[..]` each (a `.cmd` on Windows
//! prints its 1st and 3rd).
#![cfg_attr(not(any(unix, windows)), allow(dead_code, unused_imports))]
#[cfg(unix)]
mod common;
#[cfg(windows)]
mod inside;

use h0x_core::shim::{MARKER, claude_settings};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_h0x-core");
const SEP: &str = if cfg!(windows) { ";" } else { ":" };

/// A person who made their choice about Claude's full-screen view: nothing is added to their
/// `--settings`, and no home of this machine is read for it.
const CHOSEN: (&str, &str) = ("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN", "1");

/// One test's folders: `shim` (marker, the program as `claude`), `bait` (marker, a `claude` that
/// must never run) and `real` (where the fake goes; a space in its name on Windows).
struct Rig {
    root: PathBuf,
    shim: PathBuf,
    real: PathBuf,
}

impl Rig {
    fn new(name: &str) -> Rig {
        let base = if cfg!(unix) { PathBuf::from("/var/tmp") } else { PathBuf::from(env!("CARGO_TARGET_TMPDIR")) };
        // Unique per rig: tests share a process, and a rig starts by clearing its folder.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = base.join(format!("h0x-shim-{}-{n}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (shim_dir, bait, real) = (root.join("shim"), root.join("bait"), root.join("real dir"));
        for dir in [&shim_dir, &bait, &real] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for dir in [&shim_dir, &bait] {
            std::fs::write(dir.join(MARKER), "").unwrap();
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(BIN, shim_dir.join("claude")).unwrap();
            write_fake(&bait.join("claude"), "#!/bin/sh\necho BAIT\n");
        }
        #[cfg(windows)]
        {
            std::fs::copy(BIN, shim_dir.join("claude.exe")).unwrap();
            write_fake(&bait.join("claude.cmd"), "@echo off\r\necho BAIT\r\n");
        }
        let shim = shim_dir.join(if cfg!(windows) { "claude.exe" } else { "claude" });
        Rig { root, shim, real }
    }

    /// The fake `claude` that prints its arguments and exits with $FAKE_EXIT.
    fn fake(&self) {
        #[cfg(unix)]
        write_fake(
            &self.real.join("claude"),
            "#!/bin/sh\nfor a; do printf '[%s]\\n' \"$a\"; done\nexit ${FAKE_EXIT:-0}\n",
        );
        #[cfg(windows)]
        write_fake(&self.real.join("claude.cmd"), "@echo off\r\necho [%~1][%~3]\r\nexit /b %FAKE_EXIT%\r\n");
    }

    /// PATH: shim folder, bait, real, then the ordinary PATH.
    fn path(&self) -> String {
        let dir = |d: &str| self.root.join(d).display().to_string();
        [dir("shim"), dir("bait"), self.real.display().to_string(), std::env::var("PATH").unwrap_or_default()].join(SEP)
    }

    /// The shim run directly, outside any terminal.
    fn run(&self, path: &str, exit: &str, args: &[&str]) -> Output {
        Command::new(&self.shim)
            .args(args)
            .env("PATH", path)
            .env("FAKE_EXIT", exit)
            .env_remove("H0X_TERMINAL_ID")
            .env_remove("H0X_TERMINAL_SOCKET")
            .env_remove("H0X_SCOPE")
            .env_remove("H0X_TOKEN_SAVER")
            .output()
            .unwrap()
    }

    /// The shim run inside a terminal of a core of its own (so the core vouches).
    fn vouched(&self, exit: &str, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let path = self.path();
        let mut env = vec![("PATH", path.as_str()), ("FAKE_EXIT", exit), CHOSEN];
        env.extend_from_slice(extra);
        #[cfg(unix)]
        {
            let s = common::Session::new();
            common::in_terminal_as(&s, self.shim.to_str().unwrap(), args, b"", None, &env)
        }
        #[cfg(windows)]
        {
            let s = inside::Session::new();
            inside::in_terminal_as(&|a| s.cmd(a), &s.root.join("it"), &self.shim, args, b"", None, &env)
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn write_fake(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

fn lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim_end().to_owned()).collect()
}

/// What a top-level Codex without `developer_instructions` of its own gets, then `rest` in brackets.
#[cfg(unix)]
fn hinted(rest: &[&str]) -> Vec<String> {
    hinted_by(h0x_core::session_hook::SESSIONS_HINT, rest)
}

/// `hinted`, with the text for a top-level session or a child's.
#[cfg(unix)]
fn hinted_by(hint: &str, rest: &[&str]) -> Vec<String> {
    let hint = serde_json::json!(hint);
    let pair = ["[-c]".to_owned(), format!("[developer_instructions={hint}]")];
    pair.into_iter().chain(rest.iter().map(|a| format!("[{a}]"))).collect()
}

/// Arguments with a space, an empty word, `=`, a quote and a flag-like word.
#[cfg(unix)]
const ARGS: [&str; 5] = ["a b", "", "--model=x", "q\"uote", "-p"];
#[cfg(windows)]
const ARGS: [&str; 3] = ["a b", "x", "y z"];

#[test]
fn outside_a_terminal_the_arguments_pass_through_byte_identical() {
    let rig = Rig::new("plain");
    rig.fake();
    let out = rig.run(&rig.path(), "0", &ARGS);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    #[cfg(unix)]
    assert_eq!(lines(&out), ["[a b]", "[]", "[--model=x]", "[q\"uote]", "[-p]"]);
    #[cfg(windows)]
    assert_eq!(lines(&out), ["[a b][y z]"], "a .cmd target, in a folder with a space");
}

#[test]
fn a_shim_folder_is_never_the_real_program_and_a_missing_one_exits_127() {
    let rig = Rig::new("none");
    let only_shims = format!("{}{SEP}{}", rig.root.join("shim").display(), rig.root.join("bait").display());
    let out = rig.run(&only_shims, "0", &["x"]);
    assert_eq!(out.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&out.stderr).contains("claude not found on PATH"));
    assert!(out.stdout.is_empty(), "the bait must not run");
}

#[test]
fn the_exit_code_passes_through() {
    let rig = Rig::new("code");
    rig.fake();
    assert_eq!(rig.run(&rig.path(), "42", &["x"]).status.code(), Some(42));
    assert_eq!(rig.run(&rig.path(), "0", &["x"]).status.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn inside_a_terminal_the_settings_are_added_once_and_the_persons_own_win() {
    let rig = Rig::new("vouched");
    rig.fake();
    let out = rig.vouched("0", &["hello", "-p"], &[]);
    let got = lines(&out);
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(got[0], "[--settings]");
    assert_eq!(got[1], format!("[{}]", claude_settings(true)), "Token Saver on by default");
    assert_eq!(got[2..], ["[hello]", "[-p]"]);
    let off = lines(&rig.vouched("0", &["x"], &[("H0X_TOKEN_SAVER", "0")]));
    assert_eq!(off[1], format!("[{}]", claude_settings(false)));
    let on = lines(&rig.vouched("0", &["x"], &[("H0X_TOKEN_SAVER", "1")]));
    assert_eq!(on[1], format!("[{}]", claude_settings(true)));
    for own in [["--settings", "mine.json", "x"], ["--settings=mine.json", "x", "y"]] {
        assert_eq!(lines(&rig.vouched("0", &own, &[])).len(), 3, "untouched: {own:?}");
    }
    let own = lines(&rig.vouched("3", &["--settings", "mine.json"], &[]));
    assert_eq!(own, ["[--settings]", "[mine.json]"]);
}

#[cfg(windows)]
#[test]
fn inside_a_terminal_the_settings_go_first_unless_the_person_gave_some() {
    let rig = Rig::new("vouched");
    rig.fake();
    // The .cmd prints its 1st and 3rd word: ours come first, so the 3rd is the person's 1st.
    assert_eq!(lines(&rig.vouched("0", &["a", "b"], &[])), ["[--settings][a]"]);
    assert_eq!(lines(&rig.vouched("0", &["--settings", "mine.json", "y"], &[])), ["[--settings][y]"]);
    assert_eq!(rig.vouched("9", &["a"], &[]).status.code(), Some(9));
}

#[cfg(windows)]
#[test]
fn an_exe_target_in_a_folder_with_a_space_runs_with_its_arguments_and_code() {
    let rig = Rig::new("exe");
    let cmd = Path::new(&std::env::var("SystemRoot").unwrap()).join("System32").join("cmd.exe");
    std::fs::copy(cmd, rig.real.join("claude.exe")).unwrap();
    let out = rig.run(&rig.path(), "0", &["/c", "echo", "hello world"]);
    // cmd's echo prints the quotes it was given: the words arrived as one argument.
    assert_eq!(lines(&out), ["\"hello world\""]);
    assert_eq!(rig.run(&rig.path(), "0", &["/c", "exit", "5"]).status.code(), Some(5));
}

/// The core's own folder: made at start with its marker, first on PATH for terminals only (never
/// for `exec` children), and pointed at the running program again after a change.
#[cfg(unix)]
#[test]
fn the_core_keeps_a_shim_folder_that_only_its_terminals_have_on_path() {
    let s = common::Session::new();
    assert!(s.core(&["server", "start"]).status.success());
    let bin = s.root.join("state/h0x-core/test/bin");
    assert!(bin.join(MARKER).is_file());
    let link = bin.join("claude");
    let target = |p: &Path| std::fs::canonicalize(p).unwrap();
    assert_eq!(target(&link), target(Path::new(BIN)));
    assert_eq!(
        std::fs::metadata(&bin).map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777).unwrap(),
        0o700
    );

    let path = common::in_terminal_as(&s, "/bin/sh", &["-c", "echo $PATH"], b"", None, &[]);
    let path = String::from_utf8_lossy(&path.stdout).into_owned();
    assert!(path.starts_with(&format!("{}:", bin.display())), "{path}");

    let exec = String::from_utf8_lossy(&s.core(&["exec", "echo $PATH"]).stdout).into_owned();
    assert!(!exec.contains(&bin.display().to_string()), "{exec}");

    // A stale link is replaced when the core starts again.
    s.core(&["server", "stop"]);
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("/bin/false", &link).unwrap();
    assert!(s.core(&["server", "start"]).status.success());
    assert_eq!(target(&link), target(Path::new(BIN)));
}

// --- edge cases (SC-SHIM test writer) -------------------------------------------------------

/// PATH with empty, relative and repeated entries, and both shim folders listed twice.
#[test]
fn empty_relative_repeated_entries_and_doubled_shim_folders_still_find_the_real_one() {
    let rig = Rig::new("messy");
    rig.fake();
    let dir = |d: &str| rig.root.join(d).display().to_string();
    let real = rig.real.display().to_string();
    let path = ["", &dir("shim"), &dir("shim"), "no-such-relative-dir", &dir("bait"), "", &dir("bait"), &real, &real]
        .join(SEP);
    let out = rig.run(&path, "0", &["a", "b", "c"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    #[cfg(unix)]
    assert_eq!(lines(&out), ["[a]", "[b]", "[c]"]);
    #[cfg(windows)]
    assert_eq!(lines(&out), ["[a][c]"]);
}

/// A `claude` in an unmarked folder that is this very program must not start it again and again.
#[test]
fn a_claude_that_is_the_shim_itself_is_not_run_again() {
    let rig = Rig::new("self");
    let other = rig.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(BIN, other.join("claude")).unwrap();
    #[cfg(windows)]
    std::fs::copy(BIN, other.join("claude.exe")).unwrap();
    let path = format!("{}{SEP}{}", rig.root.join("shim").display(), other.display());
    let mut cmd = Command::new(&rig.shim);
    cmd.arg("x")
        .env("PATH", path)
        .env_remove("H0X_TERMINAL_ID")
        .env_remove("H0X_TERMINAL_SOCKET")
        .env_remove("H0X_SCOPE")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let code = bounded(cmd);
    assert_eq!(code, Some(127), "the shim found itself: it must stop with 127, not loop");
}

/// Runs `cmd` for at most 20 s; None when it had to be ended. Unix: an exec loop keeps the pid.
#[cfg(unix)]
fn bounded(mut cmd: Command) -> Option<i32> {
    let mut child = cmd.spawn().unwrap();
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if std::time::Instant::now() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Windows: each level would start a child and wait, a chain without end. The child is started
/// suspended inside a job that allows 6 processes and ends them all when dropped.
#[cfg(windows)]
fn bounded(mut cmd: Command) -> Option<i32> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::*;
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    let mut child = cmd.spawn().unwrap();
    let job = unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        assert!(!job.is_null());
        let job = OwnedHandle::from_raw_handle(job as RawHandle);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = 6;
        let set = SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        assert!(set != 0, "{}", std::io::Error::last_os_error());
        let joined = AssignProcessToJobObject(job.as_raw_handle() as HANDLE, child.as_raw_handle() as HANDLE);
        if joined == 0 {
            let _ = child.kill();
            panic!("cannot contain the child: {}", std::io::Error::last_os_error());
        }
        // Resume its threads (std keeps the main thread's handle to itself).
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        assert!(snapshot != INVALID_HANDLE_VALUE);
        let snapshot = OwnedHandle::from_raw_handle(snapshot as RawHandle);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot.as_raw_handle() as HANDLE, &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == child.id() {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    ResumeThread(thread);
                    CloseHandle(thread);
                }
            }
            more = Thread32Next(snapshot.as_raw_handle() as HANDLE, &mut entry);
        }
        job
    };
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let code = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        if std::time::Instant::now() > limit {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    unsafe { TerminateJobObject(job.as_raw_handle() as HANDLE, 1) };
    drop(job);
    code
}

/// The fake that prints its arguments and $H0X_SCOPE (last, as `SCOPE=`).
#[cfg(unix)]
fn fake_with_scope(rig: &Rig) {
    write_fake(
        &rig.real.join("claude"),
        "#!/bin/sh\nfor a; do printf '[%s]\\n' \"$a\"; done\nprintf 'SCOPE=%s\\n' \"$H0X_SCOPE\"\n",
    );
}

/// Only "0" turns the gate off; "", "1", "false" and " 0" leave it on. The scope token never
/// rides in argv.
#[cfg(unix)]
#[test]
fn only_token_saver_zero_drops_the_gate_and_the_scope_stays_out_of_argv() {
    let rig = Rig::new("saver");
    fake_with_scope(&rig);
    for (value, on) in [("", true), ("0", false), ("1", true), ("false", true), (" 0", true)] {
        let got = lines(&rig.vouched("0", &["x"], &[("H0X_TOKEN_SAVER", value)]));
        assert_eq!(got.len(), 4, "{value:?}: {got:?}");
        assert_eq!(got[0], "[--settings]", "{value:?}");
        assert_eq!(got[1], format!("[{}]", claude_settings(on)), "H0X_TOKEN_SAVER={value:?}");
        assert_eq!(got[2], "[x]");
        let scope = got[3].strip_prefix("SCOPE=").unwrap();
        assert!(!scope.is_empty(), "inside a terminal the scope is set");
        assert!(got[..3].iter().all(|a| !a.contains(scope) && !a.contains("H0X_SCOPE")), "{got:?}");
    }
}

/// Windows: a fake `claude.cmd` that saves its raw arguments (`%*`) to `argv.txt` beside it, so
/// the test reads them back the way a C runtime program (node behind the real claude.cmd) would.
#[cfg(windows)]
fn fake_argv(rig: &Rig) {
    write_fake(
        &rig.real.join("claude.cmd"),
        "@echo off\r\n>\"%~dp0argv.txt\" echo(%*\r\n>\"%~dp0scope.txt\" echo(%H0X_SCOPE%\r\nexit /b %FAKE_EXIT%\r\n",
    );
}

/// The words of a command line by the C runtime's rules (2008+: `""` inside quotes is one `"`).
#[cfg(windows)]
fn c_runtime_words(line: &str) -> Vec<String> {
    let c: Vec<char> = line.chars().collect();
    let (mut out, mut cur, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            '\\' => {
                let mut n = 0;
                while i < c.len() && c[i] == '\\' {
                    n += 1;
                    i += 1;
                }
                if c.get(i) == Some(&'"') {
                    cur.push_str(&"\\".repeat(n / 2));
                    if n % 2 == 1 {
                        cur.push('"');
                        i += 1;
                    }
                } else {
                    cur.push_str(&"\\".repeat(n));
                }
                any = true;
                continue;
            }
            '"' if quoted && c.get(i + 1) == Some(&'"') => {
                cur.push('"');
                i += 1;
            }
            '"' => {
                quoted = !quoted;
                any = true;
            }
            ' ' | '\t' if !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            ch => {
                cur.push(ch);
                any = true;
            }
        }
        i += 1;
    }
    if any {
        out.push(cur);
    }
    out
}

#[cfg(windows)]
fn saved_argv(rig: &Rig) -> Vec<String> {
    let text = std::fs::read_to_string(rig.real.join("argv.txt")).unwrap();
    c_runtime_words(text.trim_end_matches(['\r', '\n']))
}

/// cmd's special characters reach a `.cmd` target intact (std quotes them for cmd), or std refuses
/// the line and the shim says so with exit 1. Each word goes alone so one refusal hides nothing.
#[cfg(windows)]
#[test]
fn on_windows_cmd_special_characters_reach_a_cmd_claude_intact() {
    let rig = Rig::new("special");
    fake_argv(&rig);
    let words = [
        "a b",
        "q\"uote",
        "\"",
        "50%",
        "%PATH%",
        "%FAKE_EXIT%",
        "x^y",
        "^",
        "a&b",
        "a & echo pwned",
        "bang!",
        "!PATH!",
        "a|b",
        "<in>",
        "(paren)",
        "trail\\",
        "",
        "--model=x",
    ];
    for word in words {
        let _ = std::fs::remove_file(rig.real.join("argv.txt"));
        let out = rig.run(&rig.path(), "0", &[word]);
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.code() == Some(1) && err.contains("claude:") {
            assert!(!rig.real.join("argv.txt").exists(), "{word:?}: refused, yet the fake ran");
            continue;
        }
        assert!(out.status.success(), "{word:?}: {err}");
        assert!(!lines(&out).iter().any(|l| l.contains("pwned")), "{word:?}: cmd ran part of an argument");
        assert_eq!(saved_argv(&rig), [word], "{word:?}");
    }
    // All at once, in order.
    let out = rig.run(&rig.path(), "0", &words);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(saved_argv(&rig), words);
}

/// A line break can't be passed to a batch file safely: std refuses, the shim exits 1 and says why.
#[cfg(windows)]
#[test]
fn on_windows_an_argument_std_refuses_for_a_cmd_claude_exits_1_with_a_message() {
    let rig = Rig::new("refused");
    fake_argv(&rig);
    for word in ["two\nlines", "cr\rhere"] {
        let out = rig.run(&rig.path(), "0", &["ok", word]);
        assert_eq!(out.status.code(), Some(1), "{word:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("claude:") && err.to_ascii_lowercase().contains("claude.cmd"), "{err}");
        assert!(!rig.real.join("argv.txt").exists(), "the fake must not run");
    }
}

/// Windows: the exact words a vouched `claude.cmd` gets, for each H0X_TOKEN_SAVER value ("" unsets
/// in the cmd harness, so it reads as on). The scope token never rides in argv.
#[cfg(windows)]
#[test]
fn on_windows_only_token_saver_zero_drops_the_gate_and_the_scope_stays_out_of_argv() {
    let rig = Rig::new("saver");
    fake_argv(&rig);
    for (value, on) in [("", true), ("0", false), ("1", true), ("false", true)] {
        let out = rig.vouched("0", &["x", "a b"], &[("H0X_TOKEN_SAVER", value)]);
        assert!(out.status.success(), "{value:?}: {}", String::from_utf8_lossy(&out.stderr));
        let got = saved_argv(&rig);
        assert_eq!(got, ["--settings".to_owned(), claude_settings(on), "x".into(), "a b".into()], "{value:?}");
        let scope = std::fs::read_to_string(rig.real.join("scope.txt")).unwrap().trim().to_owned();
        assert!(!scope.is_empty() && !scope.contains("H0X_SCOPE"), "inside a terminal the scope is set");
        assert!(got.iter().all(|a| !a.contains(&scope) && !a.contains("H0X_SCOPE")), "{got:?}");
    }
}

/// Windows: the core makes `<state>\bin` with the marker and `claude.exe` (the same bytes as the
/// core), its terminals find that `claude` first, `exec` children don't, and a changed
/// `claude.exe` is linked to the core again at the next start.
#[cfg(windows)]
#[test]
fn on_windows_the_core_keeps_a_shim_folder_that_only_its_terminals_have_on_path() {
    let s = inside::Session::new();
    let start = s.cmd(&["server", "start"]).output().unwrap();
    assert!(start.status.success(), "{}", String::from_utf8_lossy(&start.stderr));
    let bin = s.root.join("state").join("h0x-core").join(&s.name).join("bin");
    assert!(bin.join(MARKER).is_file());
    let shim = bin.join("claude.exe");
    let core = std::fs::read(BIN).unwrap();
    assert!(std::fs::read(&shim).unwrap() == core, "claude.exe is the core");

    // `where claude` lists PATH matches in order: the shim folder's comes first.
    let where_exe = Path::new(&std::env::var("SystemRoot").unwrap()).join("System32").join("where.exe");
    let found = inside::in_terminal_as(&|a| s.cmd(a), &s.root.join("it"), &where_exe, &["claude"], b"", None, &[]);
    let first = lines(&found).into_iter().next().unwrap_or_default();
    // Compare as paths: the test root may be spelled with `/` (from CARGO_TARGET_DIR), `where` prints `\`.
    let norm = |p: &str| p.replace('/', "\\").to_ascii_lowercase();
    assert_eq!(norm(&first), norm(&shim.display().to_string()), "first claude on a terminal's PATH");

    let exec = s.cmd(&["exec", "where claude"]).output().unwrap();
    let exec = norm(&String::from_utf8_lossy(&exec.stdout));
    assert!(!exec.contains(&norm(&bin.display().to_string())), "exec children don't get it: {exec}");

    // Another claude.exe (never written through: it is a hardlink of the core) is replaced.
    assert!(s.cmd(&["server", "stop"]).output().unwrap().status.success());
    std::fs::remove_file(&shim).unwrap();
    std::fs::write(&shim, b"a stale shim").unwrap();
    assert!(s.cmd(&["server", "start"]).output().unwrap().status.success());
    assert!(std::fs::read(&shim).unwrap() == core, "linked to the core again");
    assert!(std::fs::read(BIN).unwrap() == core, "the core itself untouched");
}

// Ctrl+C (Windows) is not tested here. The shim installs a handler, not SetConsoleCtrlHandler(NULL),
// so the child's inherited "ignore Ctrl+C" flag stays clear; reading that flag needs the child's
// PEB, and a real Ctrl+C needs a console shared with the test runner, which would stop the whole
// test process. Manual check: run `claude` in a HyperOx terminal and press Ctrl+C.

#[test]
fn a_nested_launch_runs_and_a_runaway_chain_is_refused() {
    let rig = Rig::new("depth");
    rig.fake();
    let at = |depth: &str| {
        Command::new(&rig.shim)
            .arg("x")
            .env("PATH", rig.path())
            .env("FAKE_EXIT", "0")
            .env("H0X_SHIM_DEPTH", depth)
            .env_remove("H0X_TERMINAL_ID")
            .env_remove("H0X_SCOPE")
            .output()
            .unwrap()
    };
    for ok in ["1", "7", "junk"] {
        assert!(at(ok).status.success(), "depth {ok}");
    }
    let refused = at("8");
    assert_eq!(refused.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("resolves back to Hyper-0x"));
}

/// The shim as the terminal's very first program asks the core before the program's pid may be
/// recorded: it is still vouched.
#[cfg(unix)]
#[test]
fn the_first_program_of_a_terminal_is_vouched_at_once() {
    let rig = Rig::new("first");
    rig.fake();
    let mut s = common::Session::new();
    s.env.push(("PATH".into(), rig.path()));
    let t = common::run(&s, &[rig.shim.to_str().unwrap(), "x"]);
    common::wait_until("the settings reach the fake claude", || common::text(&s, &t).contains("[--settings]"));
}

/// `codex` typed inside a terminal: the notify hook goes first as one `-c`, and only when the person
/// has no `notify` of their own in `$CODEX_HOME/config.toml` or on the command line; outside a
/// terminal nothing is added. `CODEX_HOME` is a scratch folder, never `~/.codex`.
#[cfg(unix)]
#[test]
fn codex_edge_inside_a_terminal_the_notify_hook_is_added_only_without_the_persons_own() {
    let rig = Rig::new("codex-notify");
    let codex = rig.root.join("shim").join("codex");
    std::os::unix::fs::symlink(BIN, &codex).unwrap();
    write_fake(&rig.root.join("bait").join("codex"), "#!/bin/sh\necho BAIT\n");
    write_fake(&rig.real.join("codex"), "#!/bin/sh\nfor a; do printf '[%s]\n' \"$a\"; done\nexit ${FAKE_EXIT:-0}\n");
    let home = rig.root.join("codex home");
    std::fs::create_dir_all(&home).unwrap();
    let config = home.join("config.toml");
    let path = rig.path();
    let s = common::Session::new();
    let inside = |args: &[&str]| {
        let env = [("PATH", path.as_str()), ("CODEX_HOME", home.to_str().unwrap()), ("FAKE_EXIT", "0")];
        let out = common::in_terminal_as(&s, codex.to_str().unwrap(), args, b"", None, &env);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        lines(&out)
    };

    let got = inside(&["exec", "hi there"]);
    assert_eq!(got.len(), 6, "{got:?}");
    assert_eq!(got[0], "[-c]");
    let value = got[1].strip_prefix('[').and_then(|v| v.strip_suffix(']')).unwrap();
    let table: toml::Table = value.parse().unwrap_or_else(|e| panic!("{value}: {e}"));
    let notify = table["notify"].as_array().unwrap();
    assert_eq!(notify.len(), 5, "{notify:?}");
    assert!(notify[0].as_str().is_some_and(|exe| !exe.is_empty()), "{notify:?}");
    assert_eq!(notify[1..], ["hook", "session", "--agent", "codex"].map(toml::Value::from));
    assert_eq!(got[2..], hinted(&["exec", "hi there"]));
    assert!(!config.exists(), "the config is only read, never written");

    // A commented-out notify is not theirs.
    std::fs::write(&config, "# notify = [\"/usr/bin/mine\"]\n").unwrap();
    assert_eq!(inside(&["x"]).len(), 5);
    // Theirs, as a key or a table: passed through untouched, and the file is unchanged.
    for own in ["notify = [\"/usr/bin/mine\"]\n", "[notify]\nprogram = \"mine\"\n"] {
        std::fs::write(&config, own).unwrap();
        assert_eq!(inside(&["x"]), hinted(&["x"]), "{own:?}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), own);
    }
    // A config that does not parse: theirs may be in it, so nothing is added.
    std::fs::write(&config, "notify = [").unwrap();
    assert_eq!(inside(&["x"]), ["[x]"]);
    std::fs::remove_file(&config).unwrap();
    let owns: [&[&str]; 3] = [&["-c", "notify=[]", "x"], &["--config", "notify=[]"], &["--config=notify=[]"]];
    for own in owns {
        assert_eq!(inside(own), hinted(own), "{own:?}");
    }

    // Outside a terminal: unchanged, even with no config at all.
    let out = Command::new(&codex)
        .args(["exec", "hi"])
        .env("PATH", &path)
        .env("CODEX_HOME", &home)
        .env_remove("H0X_TERMINAL_ID")
        .env_remove("H0X_TERMINAL_SOCKET")
        .env_remove("H0X_SCOPE")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(lines(&out), ["[exec]", "[hi]"]);
}

/// With no real `codex` on PATH the shim names codex, not claude, and exits 127.
#[test]
fn codex_edge_a_missing_real_codex_exits_127_naming_codex() {
    let rig = Rig::new("codex-none");
    #[cfg(unix)]
    let codex = {
        let codex = rig.root.join("shim").join("codex");
        std::os::unix::fs::symlink(BIN, &codex).unwrap();
        codex
    };
    #[cfg(windows)]
    let codex = {
        let codex = rig.root.join("shim").join("codex.exe");
        std::fs::copy(BIN, &codex).unwrap();
        codex
    };
    let only_shims = format!("{}{SEP}{}", rig.root.join("shim").display(), rig.root.join("bait").display());
    let out = Command::new(&codex)
        .arg("x")
        .env("PATH", &only_shims)
        .env_remove("H0X_TERMINAL_ID")
        .env_remove("H0X_TERMINAL_SOCKET")
        .env_remove("H0X_SCOPE")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("codex not found on PATH"), "{err}");
    assert!(out.stdout.is_empty());
}

// ---- the agent security guard (SA-3): Unix, against a fake `safeagents` in the session's HOME ----

/// A minimal `safeagents`: `ls`, `start URL ADDR [opts]` (serves HTTP on the port) and `stop ID`.
/// An upstream naming `fail` makes `start` fail with `safeagents: boom`.
#[cfg(unix)]
const FAKE_SAFEAGENTS: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys, time
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
DB, LOG = os.path.join(ROOT, "fake-proxies.json"), os.path.join(ROOT, "fake-calls.log")
def load():
    try:
        return json.load(open(DB))
    except Exception:
        return []
def save(p):
    open(DB + ".tmp", "w").write(json.dumps(p))
    os.replace(DB + ".tmp", DB)
a = sys.argv[1:]
if a[0] != "serve":
    open(LOG, "a").write(" ".join(a) + "\n")
if a[0] == "serve":
    import socket
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", int(a[1])))
    s.listen(16)
    while True:
        c, _ = s.accept()
        try:
            c.recv(4096)
            c.sendall(b"HTTP/1.0 200 OK\r\n\r\n")
        except OSError:
            pass
        c.close()
elif a[0] == "ls":
    p = load()
    if not p:
        print("no proxies running")
    for x in p:
        print(f"{x['id']}   pid {x['pid']}   {x['listen']} -> {x['upstream']}  started 2026-12-12 22:17:49  {x['opts']}")
elif a[0] == "start":
    up, addr, opts = a[1], a[2], " ".join(a[3:])
    if "fail" in up:
        print("safeagents: boom")
        sys.exit(1)
    p = load()
    i = 1 + max([x["id"] for x in p] + [0])
    child = subprocess.Popen([sys.executable, os.path.abspath(__file__), "serve", addr.rsplit(":", 1)[1]],
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                             start_new_session=True)
    time.sleep(0.2)
    p.append({"id": i, "pid": child.pid, "listen": "http://" + addr, "upstream": up, "opts": opts})
    save(p)
    print(f"{i}  http://{addr} -> {up}  (log: {ROOT}/{i}.log)")
elif a[0] == "stop":
    i = int(a[1])
    p = load()
    for x in p:
        if x["id"] == i:
            try:
                os.kill(x["pid"], 9)
            except OSError:
                pass
    save([x for x in p if x["id"] != i])
    print(f"stopped {i}")
"#;

/// A session whose core has the fake `safeagents` installed and `safe_agents = <mode>` set.
#[cfg(unix)]
fn guarded_session(mode: Option<&str>) -> common::Session {
    let s = common::Session::new();
    let bin = s.root.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    write_fake(&bin.join("safeagents"), FAKE_SAFEAGENTS);
    if let Some(mode) = mode {
        let dir = s.root.join("config/h0x-core");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), format!("safe_agents = \"{mode}\"\n")).unwrap();
    }
    s
}

/// A fake `claude` that prints its arguments and, last, `BASE=<ANTHROPIC_BASE_URL or unset>`.
#[cfg(unix)]
fn fake_with_base(rig: &Rig) {
    write_fake(
        &rig.real.join("claude"),
        "#!/bin/sh\nfor a; do printf '[%s]\\n' \"$a\"; done\nprintf 'BASE=%s\\n' \"${ANTHROPIC_BASE_URL-unset}\"\n",
    );
}

#[cfg(unix)]
fn in_session(rig: &Rig, s: &common::Session, program: &Path, args: &[&str], extra: &[(&str, &str)]) -> Output {
    let path = rig.path();
    let mut env = vec![("PATH", path.as_str()), ("FAKE_EXIT", "0"), CHOSEN];
    env.extend_from_slice(extra);
    common::in_terminal_as(s, program.to_str().unwrap(), args, b"", None, &env)
}

#[cfg(unix)]
fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim_end().to_string()
}

#[cfg(unix)]
fn base_of(out: &Output) -> String {
    lines(out).last().and_then(|l| l.strip_prefix("BASE=")).unwrap_or_else(|| panic!("{:?}", lines(out))).to_string()
}

#[cfg(unix)]
fn safeagents_calls(s: &common::Session) -> Vec<String> {
    std::fs::read_to_string(s.root.join("fake-calls.log")).unwrap_or_default().lines().map(String::from).collect()
}

#[cfg(unix)]
#[test]
fn a_guarded_claude_gets_the_proxy_address_in_its_environment_only() {
    let rig = Rig::new("guard-url");
    fake_with_base(&rig);
    for mode in ["log", "block"] {
        let s = guarded_session(Some(mode));
        let out = in_session(&rig, &s, &rig.shim, &["hello"], &[]);
        assert_eq!(stderr_of(&out), "", "{mode}");
        let got = lines(&out);
        let base = base_of(&out);
        assert!(base.starts_with("http://127.0.0.1:") && !base.ends_with("8787"), "{mode}: {base}");
        // argv is the existing one: --settings, the Token Saver JSON, the person's word; no address anywhere
        assert_eq!(got[..3], ["[--settings]".to_string(), format!("[{}]", claude_settings(true)), "[hello]".into()]);
        assert!(!got[..3].iter().any(|a| a.contains("127.0.0.1")), "{got:?}");
        let starts: Vec<String> = safeagents_calls(&s).into_iter().filter(|l| l.starts_with("start ")).collect();
        assert_eq!(starts.len(), 1, "{starts:?}");
        assert!(starts[0].starts_with("start https://api.anthropic.com 127.0.0.1:"), "{starts:?}");
        assert_eq!(starts[0].contains("--log-only"), mode == "log", "{starts:?}");
        // a second claude of the same session reuses the guard
        assert_eq!(base_of(&in_session(&rig, &s, &rig.shim, &["x"], &[])), base);
        assert_eq!(safeagents_calls(&s).iter().filter(|l| l.starts_with("start ")).count(), 1);
        // our own proxy as the upstream (a nested launch): used as it is, nothing asked, nothing started
        let nested = in_session(&rig, &s, &rig.shim, &["x"], &[("ANTHROPIC_BASE_URL", base.as_str())]);
        assert_eq!((base_of(&nested), stderr_of(&nested)), (base.clone(), String::new()));
        assert_eq!(safeagents_calls(&s).iter().filter(|l| l.starts_with("start ")).count(), 1);
    }
}

#[cfg(unix)]
#[test]
fn token_saver_choices_are_unchanged_by_the_guard() {
    let rig = Rig::new("guard-saver");
    fake_with_base(&rig);
    let s = guarded_session(Some("block"));
    for (value, on) in [("0", false), ("1", true)] {
        let out = in_session(&rig, &s, &rig.shim, &["x"], &[("H0X_TOKEN_SAVER", value)]);
        assert_eq!(lines(&out)[1], format!("[{}]", claude_settings(on)), "H0X_TOKEN_SAVER={value}");
        assert!(base_of(&out).starts_with("http://127.0.0.1:"));
    }
    // the person's own --settings stays, and the guard still applies
    let out = in_session(&rig, &s, &rig.shim, &["--settings", "mine.json"], &[]);
    assert_eq!(lines(&out)[..2], ["[--settings]", "[mine.json]"]);
    assert!(base_of(&out).starts_with("http://127.0.0.1:"));
}

#[cfg(unix)]
#[test]
fn a_guard_that_cannot_start_or_is_skipped_says_so_and_claude_runs_unchanged() {
    let rig = Rig::new("guard-notes");
    fake_with_base(&rig);
    let s = guarded_session(Some("block"));
    // cannot start
    let out = in_session(&rig, &s, &rig.shim, &["x"], &[("ANTHROPIC_BASE_URL", "http://127.0.0.1:9/fail")]);
    assert_eq!(
        stderr_of(&out),
        "Hyper-0x Safe agents: the guard could not start (safeagents: boom). This Claude Code session is NOT checked."
    );
    assert_eq!(base_of(&out), "http://127.0.0.1:9/fail", "the person's own address is untouched");
    assert_eq!(lines(&out)[0], "[--settings]");
    // skipped: a cloud provider
    let out = in_session(&rig, &s, &rig.shim, &["x"], &[("CLAUDE_CODE_USE_BEDROCK", "1")]);
    assert_eq!(stderr_of(&out), "Hyper-0x Safe agents: not checking this session (CLAUDE_CODE_USE_BEDROCK is set).");
    assert_eq!(base_of(&out), "unset");
    // skipped: Claude's own settings set the address
    let claude_dir = s.root.join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(claude_dir.join("settings.json"), r#"{"env":{"ANTHROPIC_BASE_URL":"http://gw.example"}}"#).unwrap();
    let out = in_session(&rig, &s, &rig.shim, &["x"], &[]);
    let line = stderr_of(&out);
    assert!(
        line.starts_with("Hyper-0x Safe agents: not checking this session (")
            && line.ends_with("settings.json sets ANTHROPIC_BASE_URL)."),
        "{line}"
    );
    assert_eq!(base_of(&out), "unset");
}

#[cfg(unix)]
#[test]
fn with_the_setting_off_or_misspelled_nothing_is_asked_added_or_printed() {
    let rig = Rig::new("guard-off");
    fake_with_base(&rig);
    for mode in [None, Some("off"), Some("LOG"), Some("")] {
        let s = guarded_session(mode);
        let out = in_session(&rig, &s, &rig.shim, &["x"], &[("CLAUDE_CODE_USE_BEDROCK", "1")]);
        assert_eq!((stderr_of(&out), base_of(&out)), (String::new(), "unset".to_string()), "{mode:?}");
        assert_eq!(lines(&out)[0], "[--settings]", "Token Saver settings as before");
        assert_eq!(safeagents_calls(&s), Vec::<String>::new(), "{mode:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_plain_terminal_and_other_agents_are_never_guarded() {
    let rig = Rig::new("guard-plain");
    fake_with_base(&rig);
    let s = guarded_session(Some("block"));
    // claude outside any terminal: no call, no env, no output, even with the setting on
    let out = Command::new(&rig.shim)
        .args(["x"])
        .env("PATH", rig.path())
        .env("HOME", &s.root)
        .env("XDG_CONFIG_HOME", s.root.join("config"))
        .env("H0X_CORE_SESSION", "test")
        .env_remove("H0X_TERMINAL_ID")
        .env_remove("H0X_TERMINAL_SOCKET")
        .env_remove("H0X_SCOPE")
        .output()
        .unwrap();
    assert_eq!((stderr_of(&out), base_of(&out)), (String::new(), "unset".to_string()));
    assert_eq!(lines(&out)[0], "[x]", "no settings outside a terminal");
    // a terminal whose secret is wrong is not vouched: nothing
    let out = in_session(&rig, &s, &rig.shim, &["x"], &[("H0X_SCOPE", "wrong")]);
    assert_eq!((stderr_of(&out), base_of(&out)), (String::new(), "unset".to_string()));
    // codex inside a guarded terminal (gemini has no shim)
    {
        let name = "codex";
        let link = rig.root.join("shim").join(name);
        std::os::unix::fs::symlink(BIN, &link).unwrap();
        write_fake(
            &rig.real.join(name),
            "#!/bin/sh\nfor a; do printf '[%s]\\n' \"$a\"; done\nprintf 'BASE=%s\\n' \"${ANTHROPIC_BASE_URL-unset}\"\n",
        );
        let out = in_session(&rig, &s, &link, &["x"], &[("CODEX_HOME", rig.root.to_str().unwrap())]);
        assert_eq!((stderr_of(&out), base_of(&out)), (String::new(), "unset".to_string()), "{name}");
    }
    assert_eq!(safeagents_calls(&s), Vec::<String>::new(), "no guard was started for any of them");
}

#[cfg(unix)]
#[test]
fn a_persons_gateway_becomes_the_guards_upstream_and_an_empty_address_counts_as_unset() {
    let rig = Rig::new("guard-gateway");
    fake_with_base(&rig);
    let s = guarded_session(Some("block"));
    let starts = |s: &common::Session| -> Vec<String> {
        safeagents_calls(s).into_iter().filter(|l| l.starts_with("start ")).collect()
    };
    // their own gateway (with a trailing slash): the guard sits in front of it, claude gets the guard
    let out = in_session(&rig, &s, &rig.shim, &["x"], &[("ANTHROPIC_BASE_URL", "http://gw.example:8443/")]);
    let base = base_of(&out);
    assert_eq!(stderr_of(&out), "", "nothing printed, the guard address least of all");
    assert!(base.starts_with("http://127.0.0.1:") && !base.contains("gw.example"), "{base}");
    assert!(!lines(&out).iter().any(|l| l.contains("127.0.0.1") && !l.starts_with("BASE=")), "argv unchanged");
    assert_eq!(starts(&s).len(), 1);
    assert!(starts(&s)[0].starts_with("start http://gw.example:8443 127.0.0.1:"), "{:?}", starts(&s));
    // "" and blanks are no address: the default upstream, never a Skip note
    for empty in ["", "   "] {
        let out = in_session(&rig, &s, &rig.shim, &["x"], &[("ANTHROPIC_BASE_URL", empty)]);
        assert_eq!(stderr_of(&out), "", "{empty:?}");
        let got = base_of(&out);
        assert!(got.starts_with("http://127.0.0.1:") && got != base, "{empty:?}: {got}");
    }
    let to_default = starts(&s).into_iter().filter(|l| l.starts_with("start https://api.anthropic.com ")).count();
    assert_eq!(to_default, 1, "one guard for the default upstream, reused: {:?}", starts(&s));
    // our own guard's address with a trailing slash is still ours: reused, nothing started, nothing printed
    let with_slash = format!("{base}/");
    let out = in_session(&rig, &s, &rig.shim, &["x"], &[("ANTHROPIC_BASE_URL", with_slash.as_str())]);
    assert_eq!((stderr_of(&out), base_of(&out).trim_end_matches('/').to_string()), (String::new(), base));
    assert_eq!(starts(&s).len(), 2, "{:?}", starts(&s));
}

#[cfg(unix)]
#[test]
fn two_claudes_started_at_once_in_one_terminal_share_one_guard() {
    let rig = Rig::new("guard-twice");
    fake_with_base(&rig);
    let s = guarded_session(Some("log"));
    let shim = rig.shim.to_str().unwrap();
    let out = in_session(&rig, &s, Path::new("/bin/sh"), &["-c", "\"$0\" a & \"$0\" b; wait", shim], &[]);
    assert_eq!(stderr_of(&out), "");
    let bases: Vec<String> =
        lines(&out).into_iter().filter_map(|l| l.strip_prefix("BASE=").map(String::from)).collect();
    assert_eq!(bases.len(), 2, "{:?}", lines(&out));
    assert!(bases[0].starts_with("http://127.0.0.1:") && bases[0] == bases[1], "{bases:?}");
    let starts: Vec<String> = safeagents_calls(&s).into_iter().filter(|l| l.starts_with("start ")).collect();
    assert_eq!(starts.len(), 1, "{starts:?}");
}

// ---------------------------------------------------------------- SK-5b: skills.scan on a vouched start

impl Rig {
    /// A `codex` shim beside the `claude` one, and a fake `codex` that exits 0.
    fn with_codex(&self) -> PathBuf {
        let shim_dir = self.root.join("shim");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(BIN, shim_dir.join("codex")).unwrap();
            write_fake(&self.real.join("codex"), "#!/bin/sh\nexit 0\n");
        }
        #[cfg(windows)]
        {
            std::fs::copy(BIN, shim_dir.join("codex.exe")).unwrap();
            write_fake(&self.real.join("codex.cmd"), "@echo off\r\nexit /b 0\r\n");
        }
        shim_dir.join(if cfg!(windows) { "codex.exe" } else { "codex" })
    }
}

/// Runs `program` (a shim) in a terminal of a fresh core whose config.toml holds `config`; true when the
/// core's background scan wrote its report within `wait_ms`.
fn scan_fired(rig: &Rig, program: &Path, config: Option<&str>, wait_ms: u64) -> (Output, bool) {
    let path = rig.path();
    let env = [("PATH", path.as_str()), ("FAKE_EXIT", "0")];
    let (out, report) = {
        #[cfg(unix)]
        {
            let s = common::Session::new();
            write_config(&s.root.join("config/h0x-core"), config);
            let out = common::in_terminal_as(&s, program.to_str().unwrap(), &["x"], b"", None, &env);
            let report = s.root.join("state/h0x-core/test/skillscan-report.json");
            (out, wait_for(&report, wait_ms))
        }
        #[cfg(windows)]
        {
            let s = inside::Session::new();
            write_config(&s.root.join("config").join("h0x-core"), config);
            let out = inside::in_terminal_as(&|a| s.cmd(a), &s.root.join("it"), program, &["x"], b"", None, &env);
            let report = s.root.join("state").join("h0x-core").join(&s.name).join("skillscan-report.json");
            (out, wait_for(&report, wait_ms))
        }
    };
    (out, report)
}

fn write_config(dir: &Path, config: Option<&str>) {
    if let Some(text) = config {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("config.toml"), text).unwrap();
    }
}

fn wait_for(file: &Path, ms: u64) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        if file.is_file() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    file.is_file()
}

#[test]
fn a_vouched_claude_start_fires_the_skill_scan_and_still_runs_claude() {
    let rig = Rig::new("scan-claude");
    rig.fake();
    let (out, fired) = scan_fired(&rig, &rig.shim, Some("skill_scan = true\n"), 20_000);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(fired, "the core started a scan in the background");
    #[cfg(unix)]
    assert_eq!(lines(&out).last().map(String::as_str), Some("[x]"), "{:?}", lines(&out));
}

#[test]
fn a_vouched_codex_start_fires_the_skill_scan_too() {
    let rig = Rig::new("scan-codex");
    let codex = rig.with_codex();
    let (out, fired) = scan_fired(&rig, &codex, Some("skill_scan = true\n"), 20_000);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(fired, "codex starts the scan as well");
}

#[test]
fn without_a_real_true_the_launch_sends_nothing_and_nothing_is_scanned() {
    let rig = Rig::new("scan-off");
    rig.fake();
    for config in [None, Some("skill_scan = false\n"), Some("skill_scan = \"true\"\n"), Some("skill_scan = 1\n")] {
        let (out, fired) = scan_fired(&rig, &rig.shim, config, 2_500);
        assert!(out.status.success(), "{config:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(!fired, "{config:?}: no scan");
    }
}

// ---- GB-4: the security guard's hook (`guard`), Unix ----

/// A fake `claude` of version `$FAKE_VERSION` that notes each `--version` run in `asked`.
#[cfg(unix)]
fn fake_versioned(rig: &Rig) {
    write_fake(
        &rig.real.join("claude"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo x >> \"$0.asked\"; echo \"$FAKE_VERSION (Claude Code)\"; exit 0; fi\nfor a; do printf '[%s]\\n' \"$a\"; done\n",
    );
}

/// A session whose config holds `guard = <mode>`, the launch's words and its stderr.
#[cfg(unix)]
struct Hooked {
    rig: Rig,
    s: common::Session,
}

#[cfg(unix)]
impl Hooked {
    fn new(name: &str, mode: Option<&str>) -> Hooked {
        let rig = Rig::new(name);
        fake_versioned(&rig);
        let s = common::Session::new();
        let config = mode.map(|m| format!("guard = \"{m}\"\n"));
        write_config(&s.root.join("config/h0x-core"), config.as_deref());
        Hooked { rig, s }
    }

    fn run(&self, version: &str, args: &[&str]) -> (Vec<String>, String) {
        let path = self.rig.path();
        let user = self.s.root.join("claude-home");
        let config = ("CLAUDE_CONFIG_DIR", user.to_str().unwrap());
        let env = [("PATH", path.as_str()), ("FAKE_VERSION", version), config, CHOSEN];
        let out = common::in_terminal_as(&self.s, self.rig.shim.to_str().unwrap(), args, b"", None, &env);
        let err = String::from_utf8_lossy(&out.stderr).trim_end().to_owned();
        assert!(out.status.success(), "{err}");
        (lines(&out), err)
    }

    fn asked(&self) -> usize {
        std::fs::read_to_string(self.rig.real.join("claude.asked")).map_or(0, |t| t.lines().count())
    }
}

/// The JSON of a printed `[..]` word, after `prefix`.
#[cfg(unix)]
fn json_word(word: &str, prefix: &str) -> serde_json::Value {
    let word = word.strip_prefix('[').and_then(|w| w.strip_suffix(']')).unwrap();
    serde_json::from_str(word.strip_prefix(prefix).unwrap()).unwrap()
}

/// The settings file of ours that a printed `[..]` word names, after `prefix`.
#[cfg(unix)]
fn ours(h: &Hooked, word: &str, prefix: &str) -> PathBuf {
    let word = word.strip_prefix('[').and_then(|w| w.strip_suffix(']')).unwrap();
    let file = PathBuf::from(word.strip_prefix(prefix).unwrap());
    assert_eq!(file.parent().unwrap(), h.s.root.join("state/h0x-core/test/claude-settings"));
    file
}

#[cfg(unix)]
fn json_file(h: &Hooked, word: &str, prefix: &str) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(ours(h, word, prefix)).unwrap()).unwrap()
}

fn assert_guarded(settings: &serde_json::Value, events: &[&str]) {
    assert_eq!(settings["disableAllHooks"], false);
    for event in ["PreToolUse", "PreSkillShellCommand"] {
        if !events.contains(&event) {
            assert!(settings["hooks"].get(event).is_none(), "{event}: {settings}");
            continue;
        }
        let entry = settings["hooks"][event].as_array().unwrap().last().unwrap();
        assert_eq!(entry["matcher"], "*");
        let hook = &entry["hooks"][0];
        assert_eq!(hook["args"], serde_json::json!(["guard", "claude"]));
        assert_eq!((hook["type"].as_str(), hook["onFailure"].as_str()), (Some("command"), Some("block")));
        assert_eq!(hook["timeout"], 10);
        let core = Path::new(hook["command"].as_str().unwrap());
        assert!(core.is_absolute() && core.is_file(), "{core:?}");
        assert_eq!(core.file_stem().unwrap(), "h0x-core");
    }
}

const BOTH: [&str; 2] = ["PreToolUse", "PreSkillShellCommand"];

#[cfg(unix)]
#[test]
fn the_guard_hook_joins_our_settings_and_the_version_is_asked_once() {
    let h = Hooked::new("hook-ours", Some("on"));
    let (got, err) = h.run("2.1.358", &["x"]);
    assert_eq!(err, "");
    let mut settings = json_word(&got[1], "");
    assert_guarded(&settings, &BOTH);
    settings.as_object_mut().unwrap().remove("disableAllHooks");
    for event in BOTH {
        settings["hooks"].as_object_mut().unwrap().remove(event);
    }
    assert_eq!(settings, serde_json::from_str::<serde_json::Value>(&claude_settings(true)).unwrap());
    assert_eq!(got[2..], ["[x]"]);
    assert_eq!(h.run("2.1.358", &["y"]).0.len(), 3);
    assert_eq!(h.asked(), 1, "once per installed file");
}

#[cfg(unix)]
#[test]
fn the_guard_hook_joins_the_persons_own_settings_and_their_file_stays() {
    let h = Hooked::new("hook-theirs", Some("watch"));
    let theirs = r#"{"model":"m","hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[]}]}}"#;
    let file = h.rig.root.join("my settings.json");
    std::fs::write(&file, theirs).unwrap();
    let file = file.to_str().unwrap();
    let check = |settings: serde_json::Value| {
        assert_guarded(&settings, &BOTH);
        assert_eq!(settings["model"], "m");
        assert_eq!(settings["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(settings["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
        let mine: serde_json::Value = serde_json::from_str(&claude_settings(true)).unwrap();
        for event in ["SessionStart", "PostToolUse"] {
            assert_eq!(settings["hooks"][event], mine["hooks"][event], "our other hooks, once");
        }
    };
    // Inline stays inline; a file becomes a file of ours.
    for (value, inline) in [(theirs, true), (file, false)] {
        let read = |word: &str, prefix: &str| {
            if inline { json_word(word, prefix) } else { json_file(&h, word, prefix) }
        };
        let (got, err) = h.run("2.1.358", &["--settings", value, "x"]);
        assert_eq!((got.len(), err.as_str()), (3, ""), "{got:?}");
        assert_eq!(got[0], "[--settings]");
        check(read(&got[1], ""));
        let (got, _) = h.run("2.1.358", &[&format!("--settings={value}"), "x"]);
        check(read(&got[0], "--settings="));
        assert_eq!(got[1..], ["[x]"]);
    }
    // Only the last counts, and only before `--`.
    let (got, _) = h.run("2.1.358", &["--settings", "gone.json", "--settings", file, "--", "--settings", "z"]);
    assert_eq!(got[1], "[gone.json]");
    check(json_file(&h, &got[3], ""));
    assert_eq!(got[4..], ["[--]", "[--settings]", "[z]"]);
    assert_eq!(std::fs::read_to_string(file).unwrap(), theirs);
}

#[cfg(unix)]
#[test]
fn a_session_that_cannot_be_checked_says_why_only_in_mode_on_and_runs_as_before() {
    let note = |reason: &str| format!("Hyper-0x: this Claude Code session is NOT checked ({reason}).");
    for mode in ["on", "watch"] {
        let h = Hooked::new("hook-notes", Some(mode));
        let want = |reason: &str| if mode == "on" { note(reason) } else { String::new() };
        let ours = format!("[{}]", claude_settings(true));
        for flag in ["--bare", "--safe-mode"] {
            let (got, err) = h.run("2.1.358", &[flag]);
            assert_eq!(got[1], ours);
            assert_eq!(err, want(&format!("it was started with {flag}")));
        }
        let old = Hooked::new("hook-old", Some(mode));
        let (got, err) = old.run("2.1.294", &["x"]);
        assert_eq!(got, ["[--settings]", ours.as_str(), "[x]"]);
        assert_eq!(err, want("Claude Code is older than 2.1.295, please update"));
        for bad in ["gone.json", "[1]", "{not json}", r#"{"hooks":[]}"#] {
            let (got, err) = h.run("2.1.358", &["--settings", bad]);
            assert_eq!(got, ["[--settings]".to_owned(), format!("[{bad}]")]);
            assert_eq!(err, want("your --settings could not be read"), "{bad}");
        }
        let off = r#"{"disableAllHooks":true}"#;
        let (got, err) = h.run("2.1.358", &["--settings", off]);
        assert_eq!(got[1], format!("[{off}]"));
        assert_eq!(err, want("hooks are switched off in your Claude settings"));
        std::fs::create_dir_all(h.s.root.join("claude-home")).unwrap();
        std::fs::write(h.s.root.join("claude-home/settings.json"), off).unwrap();
        let (got, err) = h.run("2.1.358", &["x"]);
        assert_eq!(got[1], ours);
        assert_eq!(err, want("hooks are switched off in your Claude settings"));
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_version_says_so_and_an_older_skill_shell_has_one_event() {
    let h = Hooked::new("hook-version", Some("on"));
    let (got, err) = h.run("junk", &["x"]);
    assert_eq!(got[1], format!("[{}]", claude_settings(true)));
    assert_eq!(err, "Hyper-0x: this Claude Code session is NOT checked (the Claude Code version could not be read).");
    let (got, err) = h.run("2.1.331", &["x"]);
    assert_eq!(err, "");
    assert_guarded(&json_word(&got[1], ""), &["PreToolUse"]);
    assert_eq!(h.asked(), 2, "a failure is not remembered");
}

#[cfg(unix)]
#[test]
fn with_guard_off_or_unset_the_launch_is_as_before_and_the_version_is_not_asked() {
    for mode in [None, Some("off")] {
        let h = Hooked::new("hook-off", mode);
        let (got, err) = h.run("2.1.358", &["--bare"]);
        assert_eq!(got, ["[--settings]".to_owned(), format!("[{}]", claude_settings(true)), "[--bare]".into()]);
        assert_eq!(err, "");
        let merged = format!("[{}]", claude_settings(true));
        assert_eq!(h.run("2.1.358", &["--settings", "{}"]).0, ["[--settings]".to_owned(), merged]);
        assert_eq!(h.asked(), 0, "{mode:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_key_in_the_persons_settings_file_stays_off_the_command_line() {
    use std::os::unix::fs::PermissionsExt;
    let h = Hooked::new("hook-secret", Some("on"));
    let theirs = r#"{"env":{"ANTHROPIC_API_KEY":"sk-fake-1234567890"}}"#;
    let file = h.rig.root.join("keys.json");
    std::fs::write(&file, theirs).unwrap();
    let args = ["--settings", file.to_str().unwrap(), "x"];
    let (got, err) = h.run("2.1.358", &args);
    assert_eq!(err, "");
    assert!(got.iter().all(|a| !a.contains("sk-fake")), "{got:?}");
    let made = ours(&h, &got[1], "");
    let held = std::fs::read(&made).unwrap();
    assert_eq!(json_file(&h, &got[1], "")["env"]["ANTHROPIC_API_KEY"], "sk-fake-1234567890");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&made), mode(made.parent().unwrap())), (0o600, 0o700));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
    // A changed file, then a link to a file with the right contents: neither is trusted.
    std::fs::write(&made, "{}").unwrap();
    assert_eq!(h.run("2.1.358", &args).0, got);
    assert_eq!(std::fs::read(&made).unwrap(), held);
    let planted = h.rig.root.join("planted.json");
    std::fs::write(&planted, &held).unwrap();
    std::fs::remove_file(&made).unwrap();
    std::os::unix::fs::symlink(&planted, &made).unwrap();
    assert_eq!(h.run("2.1.358", &args).0, got);
    assert!(std::fs::symlink_metadata(&made).unwrap().is_file());
    assert_eq!(mode(&made), 0o600);
    // Files older than 7 days go; a newer one stays.
    let days = |n: u64| std::time::SystemTime::now() - std::time::Duration::from_secs(n * 86_400);
    let (old, new) = (made.with_file_name("old.json"), made.with_file_name("new.json"));
    for (path, age) in [(&old, 8), (&new, 6), (&made, 8)] {
        if path != &made {
            std::fs::write(path, "{}").unwrap();
        }
        std::fs::File::options().write(true).open(path).unwrap().set_modified(days(age)).unwrap();
    }
    assert_eq!(h.run("2.1.358", &args).0, got);
    assert_eq!((old.exists(), new.exists(), made.exists()), (false, true, true));
}

#[cfg(unix)]
#[test]
fn a_settings_file_that_cannot_be_moved_or_written_is_left_alone_with_a_note() {
    let h = Hooked::new("hook-unmoved", Some("on"));
    let file = h.rig.root.join("mine.json");
    let path = file.to_str().unwrap();
    let kept = |reason: &str| {
        let (got, err) = h.run("2.1.358", &["--settings", path]);
        assert_eq!(got, ["[--settings]".to_owned(), format!("[{path}]")]);
        assert_eq!(err, format!("Hyper-0x: this Claude Code session is NOT checked ({reason})."));
    };
    // `/x` is anchored at the file's own folder; `//x`, `~/x` and commands are not.
    std::fs::write(&file, r#"{"permissions":{"deny":["Read(/secrets/**)"]}}"#).unwrap();
    kept("your --settings file has permission rules relative to its folder");
    std::fs::write(&file, r#"{"permissions":{"deny":["Read(//etc/**)","Edit(~/x)","Bash(/bin/ls:*)"]}}"#).unwrap();
    assert_eq!(h.run("2.1.358", &["--settings", path]).1, "");
    // Our folder's place is taken by a file.
    let dir = h.s.root.join("state/h0x-core/test/claude-settings");
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(&dir, "").unwrap();
    kept("the Hyper-0x settings file could not be written");
}

// ---- GB-4 at its edges, Unix ----

const NOTE: &str = "Hyper-0x: this Claude Code session is NOT checked (";

#[cfg(unix)]
impl Hooked {
    /// `run` in the rig's folder with more environment, for a `claude` that knows its own version.
    fn run_with(&self, args: &[&str], extra: &[(&str, &str)]) -> (Vec<String>, String) {
        let path = self.rig.path();
        let user = self.s.root.join("claude-home");
        let config = ("CLAUDE_CONFIG_DIR", user.to_str().unwrap());
        let mut env = vec![("PATH", path.as_str()), ("FAKE_VERSION", "2.1.358"), config, CHOSEN];
        env.extend_from_slice(extra);
        let shim = self.rig.shim.to_str().unwrap();
        let out = common::in_terminal_as(&self.s, shim, args, b"", Some(&self.rig.root), &env);
        let err = String::from_utf8_lossy(&out.stderr).trim_end().to_owned();
        assert!(out.status.success(), "{err}");
        (lines(&out), err)
    }

    /// A `claude` whose answer to `--version` is the shell text `version`.
    fn fake_that_says(&self, version: &str) {
        let text = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo x >> \"$0.asked\"; {version}; exit; fi\nfor a; do printf '[%s]\\n' \"$a\"; done\n"
        );
        write_fake(&self.rig.real.join("claude"), &text);
    }

    fn state(&self) -> PathBuf {
        self.s.root.join("state/h0x-core/test")
    }
}

/// The launch went on with `args` as they were, and one plain line says it is not checked.
#[cfg(unix)]
fn assert_unchecked((got, err): (Vec<String>, String), args: &[&str]) {
    assert_eq!(got, args.iter().map(|a| format!("[{a}]")).collect::<Vec<_>>(), "{err}");
    assert!(err.starts_with(NOTE) && err.ends_with(").") && err.lines().count() == 1, "{err}");
}

/// The launch of `--settings {}` went on with our own hooks only, and one plain line says it is not
/// checked.
#[cfg(unix)]
fn assert_ours_only((got, err): (Vec<String>, String)) {
    assert_eq!(got, ["[--settings]".to_owned(), format!("[{}]", claude_settings(true))], "{err}");
    assert!(err.starts_with(NOTE) && err.ends_with(").") && err.lines().count() == 1, "{err}");
}

#[cfg(unix)]
#[test]
fn only_words_before_the_double_dash_are_settings_or_flags() {
    let h = Hooked::new("edge-dash", Some("on"));
    let (got, err) = h.run_with(&["-p", "--", "--settings", "{}", "--bare", "--settings=x"], &[]);
    assert_eq!((got[0].as_str(), err.as_str()), ("[--settings]", ""));
    assert_guarded(&json_word(&got[1], ""), &BOTH);
    assert_eq!(got[2..], ["[-p]", "[--]", "[--settings]", "[{}]", "[--bare]", "[--settings=x]"]);
    // The last of both forms wins; the ones before it stay as they are.
    let (got, err) = h.run_with(&["--settings={\"a\":1}", "--settings", "{\"b\":2}"], &[]);
    assert_eq!((got[0].as_str(), err.as_str()), ("[--settings={\"a\":1}]", ""));
    let last = json_word(&got[2], "");
    assert_guarded(&last, &BOTH);
    assert_eq!((last.get("a"), last["b"].as_u64()), (None, Some(2)));
    let (got, _) = h.run_with(&["--settings", "{\"b\":2}", "--settings={\"a\":1}"], &[]);
    assert_eq!(got[1], "[{\"b\":2}]");
    assert_guarded(&json_word(&got[2], "--settings="), &BOTH);
    // No value, an empty one, and a word after `--` that is no value.
    for args in [&["--settings"][..], &["--settings", ""], &["--settings="], &["--settings", "--", "{}"]] {
        assert_unchecked(h.run_with(args, &[]), args);
    }
}

#[cfg(unix)]
#[test]
fn all_of_the_persons_settings_file_is_kept_and_none_of_it_is_shown() {
    let h = Hooked::new("edge-kept", Some("on"));
    let theirs = serde_json::json!({
        "env": {"TOKEN": "hunter2-secret", "\u{4e2d}": "a \"quote\" and \\ and \u{1f469}"},
        "permissions": {"deny": ["Read(//etc/**)"], "defaultMode": "plan"},
        "disableAllHooks": false,
        "big": 9_007_199_254_740_993_u64, "small": 0.1, "none": null, "empty": {},
        "hooks": {
            "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "mine hunter2-secret"}]}],
            "PreSkillShellCommand": [{"hooks": []}],
            "Stop": [{"hooks": []}]
        }
    });
    let file = h.rig.root.join("mine.json");
    let bytes = format!("\u{feff}{theirs:#}\n");
    std::fs::write(&file, &bytes).unwrap();
    let (got, err) = h.run_with(&["--settings", "mine.json"], &[]); // a relative path
    assert_eq!(err, "");
    assert!(!got.concat().contains("hunter2"), "{got:?}");
    let mut merged = json_file(&h, &got[1], "");
    assert_guarded(&merged, &BOTH);
    for event in BOTH {
        merged["hooks"][event].as_array_mut().unwrap().pop();
    }
    for event in ["SessionStart", "PostToolUse"] {
        assert!(merged["hooks"].as_object_mut().unwrap().remove(event).is_some(), "{event}");
    }
    assert_eq!(merged, theirs);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), bytes);
    // Nor does the note tell what is in a file it cannot use.
    for bad in [
        "{\"env\":{\"TOKEN\":\"hunter2-secret\"}",
        "{\"env\":{\"TOKEN\":\"hunter2-secret\"},\"disableAllHooks\":true}",
        "{\"env\":{\"TOKEN\":\"hunter2-secret\"},\"permissions\":{\"allow\":[\"Edit(/hunter2-secret/**)\"]}}",
        "{\"env\":{\"TOKEN\":\"hunter2-secret\"},\"hooks\":[]}",
        "",
    ] {
        std::fs::write(&file, bad).unwrap();
        let (got, err) = h.run_with(&["--settings", "mine.json"], &[]);
        assert!(!err.contains("hunter2"), "{err}");
        assert_unchecked((got, err), &["--settings", "mine.json"]);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), bad);
    }
}

#[cfg(unix)]
#[test]
fn settings_that_come_through_a_pipe_are_left_for_claude() {
    let h = Hooked::new("edge-pipe", Some("on"));
    let pipe = h.rig.root.join("pipe");
    assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    for value in ["pipe", ".", "/dev/null"] {
        assert_unchecked(h.run_with(&["--settings", value], &[]), &["--settings", value]);
    }
}

#[cfg(unix)]
#[test]
fn inline_settings_too_long_to_pass_on_start_claude_with_one_line() {
    let h = Hooked::new("edge-long", Some("on"));
    let long = format!("{{\"a\":\"{}\"}}", "x".repeat(31_000));
    assert_unchecked(h.run_with(&["--settings", &long], &[]), &["--settings", &long]);
}

#[cfg(unix)]
#[test]
fn the_version_decides_at_its_exact_limits() {
    let h = Hooked::new("edge-version", Some("on"));
    let one: &[&str] = &["PreToolUse"];
    for (version, events) in [
        ("2.1.294", None),
        ("2.0.999", None),
        ("1.9.999", None),
        ("2.1.295", Some(one)),
        ("2.1.331", Some(one)),
        ("2.1.332", Some(&BOTH[..])),
        ("2.2.0", Some(&BOTH[..])),
        ("10.0.0", Some(&BOTH[..])),
        ("2.1", None),
        ("2.1.4294967296", None),
        ("-2.1.358", None),
        ("", None),
    ] {
        h.fake_that_says(&format!("echo '{version} (Claude Code)'"));
        let _ = std::fs::remove_file(h.state().join("claude-versions.json"));
        let run = h.run_with(&["--settings", "{}"], &[]);
        match events {
            None => assert_ours_only(run),
            Some(events) => {
                assert_eq!(run.1, "", "{version}");
                assert_guarded(&json_word(&run.0[1], ""), events);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn an_updated_claude_is_asked_again_and_a_broken_note_of_versions_is_ignored() {
    let h = Hooked::new("edge-updated", Some("on"));
    h.fake_that_says("echo 2.1.294");
    assert_ours_only(h.run_with(&["--settings", "{}"], &[]));
    h.fake_that_says("echo '2.1.358 (Claude Code)'");
    for broken in ["{", "[]", "{\"x\":1}", ""] {
        assert_guarded(&json_word(&h.run_with(&["--settings", "{}"], &[]).0[1], ""), &BOTH);
        std::fs::write(h.state().join("claude-versions.json"), broken).unwrap();
    }
    assert_eq!(h.run_with(&["--settings", "{}"], &[]).1, "");
    assert_eq!(h.asked(), 6);
}

#[cfg(unix)]
#[test]
fn a_version_question_that_hangs_ends_and_claude_starts() {
    let check = |mode: &str, note: bool| {
        let h = Hooked::new("edge-hang", Some(mode));
        h.fake_that_says("exec sleep 20");
        let start = std::time::Instant::now();
        let (got, err) = h.run_with(&["--settings", "{}"], &[]);
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
        assert_eq!(got, ["[--settings]".to_owned(), format!("[{}]", claude_settings(true))]);
        assert_eq!((err.starts_with(NOTE), err.is_empty()), (note, !note), "{err}");
    };
    // Side by side: each waits for the limit.
    std::thread::scope(|scope| {
        scope.spawn(|| check("on", true));
        scope.spawn(|| check("watch", false));
    });
}

/// Also: what it printed must not fill the state folder.
#[cfg(unix)]
#[test]
fn a_version_answer_that_goes_on_and_on_is_not_believed_or_kept() {
    let h = Hooked::new("edge-much", Some("on"));
    h.fake_that_says("echo '2.1.358 (Claude Code)'; head -c 20000000 /dev/zero | tr '\\0' x");
    let run = h.run_with(&["--settings", "{}"], &[]);
    let kept = std::fs::metadata(h.state().join("claude-versions.json")).map_or(0, |m| m.len());
    assert!(kept < 100_000, "the state folder now holds {kept} bytes of it");
    assert_ours_only(run);
}

#[cfg(unix)]
#[test]
fn without_the_checker_program_claude_starts_with_one_line() {
    for (mode, note) in [("on", true), ("watch", false)] {
        let h = Hooked::new("edge-core", Some(mode));
        let folder = h.rig.root.to_str().unwrap();
        for exe in ["", "/no/such/h0x-core", "h0x-core", "./h0x-core", folder] {
            let (got, err) = h.run_with(&["--settings", "{}"], &[("H0X_CORE_EXE", exe)]);
            assert_eq!(got, ["[--settings]".to_owned(), format!("[{}]", claude_settings(true))], "{exe:?}");
            assert_eq!((err.starts_with(NOTE), err.is_empty()), (note, !note), "{exe:?}: {err}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_state_folder_that_cannot_be_written_only_matters_for_a_settings_file() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, note) in [("on", true), ("watch", false)] {
        let h = Hooked::new("edge-state", Some(mode));
        std::fs::write(h.rig.root.join("mine.json"), "{}").unwrap();
        let closed = h.rig.root.join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o500)).unwrap();
        if std::fs::write(closed.join("x"), "").is_ok() {
            return; // root writes everywhere
        }
        let state = [("XDG_STATE_HOME", closed.to_str().unwrap())];
        let (got, err) = h.run_with(&["--settings", "mine.json"], &state);
        assert_eq!(got, ["[--settings]", "[mine.json]"]);
        assert_eq!((err.starts_with(NOTE), err.is_empty()), (note, !note), "{err}");
        let (got, err) = h.run_with(&["x"], &state);
        assert_eq!(err, "");
        assert_guarded(&json_word(&got[1], ""), &BOTH);
    }
}

#[cfg(unix)]
#[test]
fn links_and_folders_planted_in_the_settings_folder_are_not_followed_blindly() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let h = Hooked::new("edge-planted", Some("on"));
    std::fs::write(h.rig.root.join("mine.json"), "{\"model\":\"m\"}").unwrap();
    let args = ["--settings", "mine.json"];
    let good = h.run_with(&args, &[]);
    assert_eq!(good.1, "");
    let made = ours(&h, &good.0[1], "");
    let held = std::fs::read(&made).unwrap();
    // The file's place holds a link to one of the person's files: that one stays as it is.
    let victim = h.rig.root.join("victim");
    std::fs::write(&victim, "precious").unwrap();
    for target in [victim.clone(), h.rig.root.join("not there")] {
        std::fs::remove_file(&made).unwrap();
        symlink(&target, &made).unwrap();
        assert_eq!(h.run_with(&args, &[]), good);
        assert!(std::fs::symlink_metadata(&made).unwrap().is_file());
        assert_eq!(std::fs::read(&made).unwrap(), held);
    }
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
    assert!(!h.rig.root.join("not there").exists());
    // A folder in its place: the guard's hook joins alone, in a file with another name.
    std::fs::remove_file(&made).unwrap();
    std::fs::create_dir(&made).unwrap();
    let (got, err) = h.run_with(&args, &[]);
    assert_eq!((got[0].as_str(), err.as_str()), ("[--settings]", ""));
    let alone = ours(&h, &got[1], "");
    let settings = json_file(&h, &got[1], "");
    assert_guarded(&settings, &BOTH);
    assert_eq!((settings["model"].as_str(), settings["hooks"].get("SessionStart")), (Some("m"), None));
    assert!(alone != made && std::fs::read_dir(&made).unwrap().count() == 0);
    // A folder in that one's place too: nothing joins, and that is said.
    std::fs::remove_file(&alone).unwrap();
    std::fs::create_dir(&alone).unwrap();
    assert_unchecked(h.run_with(&args, &[]), &args);
    std::fs::remove_dir(&alone).unwrap();
    // The folder itself, open to all, is closed again.
    let dir = made.parent().unwrap();
    std::fs::remove_dir(&made).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(h.run_with(&args, &[]), good);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(dir), mode(&made)), (0o700, 0o600));
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1, "no temporary file is left");
    // The folder is a link to nothing, or to one of somebody else.
    std::fs::remove_dir_all(dir).unwrap();
    for target in [h.rig.root.join("not there"), PathBuf::from("/usr")] {
        symlink(target, dir).unwrap();
        assert_unchecked(h.run_with(&args, &[]), &args);
        std::fs::remove_file(dir).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn launches_at_the_same_moment_all_get_a_whole_settings_file() {
    let h = Hooked::new("edge-together", Some("on"));
    std::fs::write(h.rig.root.join("mine.json"), format!("{{\"model\":\"{}\"}}", "m".repeat(200_000))).unwrap();
    // The core is up before the race.
    assert_eq!(h.run_with(&["--settings", "{}"], &[]).1, "");
    let runs: Vec<_> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..4).map(|_| scope.spawn(|| h.run_with(&["--settings", "mine.json"], &[]))).collect();
        all.into_iter().map(|run| run.join().unwrap()).collect()
    });
    for (got, err) in &runs {
        assert_eq!((err.as_str(), got), ("", &runs[0].0));
        assert_guarded(&json_file(&h, &got[1], ""), &BOTH);
    }
    let dir = h.state().join("claude-settings");
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1, "one file, no temporary ones");
}

#[cfg(unix)]
#[test]
fn off_or_missing_changes_neither_arguments_nor_environment() {
    let h = Hooked::new("edge-off", None);
    write_fake(
        &h.rig.real.join("claude"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo x >> \"$0.asked\"; echo 2.1.358; exit; fi\necho \"$#\"; env | grep -v -e TERMINAL -e H0X_SCOPE | sort\n",
    );
    let config = h.s.root.join("config/h0x-core");
    let args = ["--settings", "{}"];
    let (before, err) = h.run_with(&args, &[]);
    assert_eq!((before[0].as_str(), err.as_str()), ("2", ""));
    assert!(before.contains(&"H0X_SHIM_DEPTH=1".to_owned()), "{before:?}");
    write_config(&config, Some("guard = \"off\"\n"));
    assert_eq!(h.run_with(&args, &[]), (before.clone(), String::new()));
    assert_eq!(h.asked(), 0);
    assert!(!h.state().join("claude-settings").exists() && !h.state().join("claude-versions.json").exists());
    // With it on, only the arguments differ.
    write_config(&config, Some("guard = \"on\"\n"));
    assert_eq!(h.run_with(&args, &[]), (before, String::new()));
    assert_eq!(h.asked(), 1);
}

#[cfg(unix)]
#[test]
fn a_terminal_the_core_does_not_know_gets_nothing_and_no_question() {
    let h = Hooked::new("edge-unvouched", Some("on"));
    for terminal in [None, Some("made-up")] {
        let mut cmd = h.s.program(&h.rig.shim);
        cmd.env("PATH", h.rig.path()).env("FAKE_VERSION", "2.1.358").args(["--settings", "{}", "x"]);
        cmd.env("H0X_CORE_EXE", BIN);
        if let Some(id) = terminal {
            cmd.env("H0X_TERMINAL_ID", id).env("H0X_SCOPE", id);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
        assert_eq!(lines(&out), ["[--settings]", "[{}]", "[x]"]);
    }
    assert_eq!(h.asked(), 0);
}

// ---- GB-4 fix round 1, Unix ----

#[cfg(unix)]
#[test]
fn simple_and_safe_mode_by_environment_or_settings_are_not_checked() {
    let h = Hooked::new("fix-env", Some("on"));
    let note = |name: &str| format!("{NOTE}{name} is set).");
    let plain = ["--settings", "{}"];
    for name in ["CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_SAFE_MODE"] {
        for value in ["1", "true", "YES", "On"] {
            let (got, err) = h.run_with(&plain, &[(name, value)]);
            assert_eq!((got, err), (vec!["[--settings]".to_owned(), "[{}]".into()], note(name)), "{value}");
        }
        for value in ["", "0", "false", "no"] {
            let (got, err) = h.run_with(&plain, &[(name, value)]);
            assert_eq!(err, "", "{name}={value}");
            assert_guarded(&json_word(&got[1], ""), &BOTH);
        }
        // the `env` block of their --settings, inline or a file
        let theirs = format!(r#"{{"env":{{"{name}":"1"}}}}"#);
        assert_eq!(h.run_with(&["--settings", &theirs], &[]).1, note(name));
        std::fs::write(h.rig.root.join("mine.json"), &theirs).unwrap();
        let (got, err) = h.run_with(&["--settings", "mine.json"], &[]);
        assert_eq!((got[1].as_str(), err), ("[mine.json]", note(name)));
        // and of the user settings file
        let user = h.s.root.join("claude-home");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("settings.json"), &theirs).unwrap();
        assert_eq!(h.run_with(&plain, &[]).1, note(name));
        std::fs::remove_file(user.join("settings.json")).unwrap();
    }
}

/// A wrapper (mise, volta) stays the same file while the Claude behind it is updated.
#[cfg(unix)]
#[test]
fn an_answer_that_is_too_old_is_asked_again() {
    let h = Hooked::new("fix-wrapper", Some("on"));
    assert_eq!(h.run("2.1.294", &["x"]).1, format!("{NOTE}Claude Code is older than 2.1.295, please update)."));
    for _ in 0..2 {
        let (got, err) = h.run("2.1.358", &["x"]);
        assert_eq!(err, "");
        assert_guarded(&json_word(&got[1], ""), &BOTH);
    }
    assert_eq!(h.asked(), 2, "the good answer is remembered");
}

// ---- GB-5: the hook through a real program, on every system (Windows: also through a `.cmd`) ----

/// A `claude` that answers `--version` with $FAKE_VERSION (`hang`: too late) and notes each time in
/// `asked`, and otherwise saves its words in `got`, both beside itself.
const FAKE_CLAUDE: &str = r#"
use std::io::Write;
fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let me = std::env::current_exe().unwrap();
    let beside = |name: &str| me.with_file_name(name);
    if words[0] != "--version" {
        let var = |name| std::env::var(name).ok();
        let vars = [var("CLAUDE_CODE_NO_FLICKER"), var("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN")];
        std::fs::write(beside("vars"), format!("{:?} {:?}", vars[0], vars[1])).unwrap();
        return std::fs::write(beside("got"), words.join("\0")).unwrap();
    }
    let mut asked = std::fs::OpenOptions::new().create(true).append(true).open(beside("asked")).unwrap();
    asked.write_all(b"x\n").unwrap();
    let version = std::env::var("FAKE_VERSION").unwrap();
    if version == "hang" {
        std::thread::sleep(std::time::Duration::from_secs(10));
    }
    println!("{version} (Claude Code)");
}
"#;

#[cfg(unix)]
type OwnSession = common::Session;
#[cfg(windows)]
type OwnSession = inside::Session;

/// A session with `guard = <mode>` and a compiled fake `claude`.
struct Native {
    s: OwnSession,
    rig: Rig,
}

/// The two ways Claude is installed: a program, or (npm on Windows) a `.cmd` that starts one.
fn installs() -> &'static [bool] {
    if cfg!(windows) { &[false, true] } else { &[false] }
}

impl Native {
    /// With `batch`, `claude` is a `.cmd` that hands its words to the program, as npm's does.
    fn new(name: &str, mode: Option<&str>, batch: bool) -> Native {
        let rig = Rig::new(name);
        let source = rig.root.join("fake.rs");
        std::fs::write(&source, FAKE_CLAUDE).unwrap();
        let exe = rig.real.join(if batch { "fake" } else { "claude" }).with_extension(std::env::consts::EXE_EXTENSION);
        let built = Command::new("rustc").args(["--edition", "2021", "-o"]).arg(&exe).arg(&source).output().unwrap();
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
        // The system may look a new program over at its first start: not during a timed question.
        assert!(Command::new(&exe).arg("first").status().unwrap().success());
        if batch {
            write_fake(&rig.real.join("claude.cmd"), "@\"%~dp0fake.exe\" %*\r\n");
        }
        let s = OwnSession::new();
        let config = mode.map(|m| format!("guard = \"{m}\"\n"));
        write_config(&s.root.join("config").join("h0x-core"), config.as_deref());
        Native { s, rig }
    }

    /// Home and settings folders of this session only, never the person's.
    fn home(&self) -> Vec<(String, String)> {
        let at = |name: &str| self.s.root.join(name).to_str().unwrap().to_owned();
        let root = self.s.root.to_str().unwrap();
        let mut env = vec![("HOME".to_owned(), root.to_owned()), ("USERPROFILE".to_owned(), root.to_owned())];
        for (name, folder) in [
            ("APPDATA", "roaming"),
            ("LOCALAPPDATA", "local"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_RUNTIME_DIR", "run"),
            ("CLAUDE_CONFIG_DIR", "claude-home"),
        ] {
            env.push((name.to_owned(), at(folder)));
        }
        env
    }

    /// The words `claude` got when the shim was started with `args` in a terminal, and the shim's stderr.
    fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> (Vec<String>, String) {
        let mut env = self.home();
        env.push((CHOSEN.0.into(), CHOSEN.1.into()));
        env.extend(extra.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())));
        self.start(&self.rig.root, args, env.into_iter().map(|(name, value)| (name, Some(value))).collect())
    }

    /// `run` in `folder` with just `env` changed (None removes a variable).
    fn start(&self, folder: &Path, args: &[&str], env: Vec<(String, Option<String>)>) -> (Vec<String>, String) {
        let got = self.rig.real.join("got");
        let _ = std::fs::remove_file(&got);
        let ours = [("PATH", self.rig.path()), ("FAKE_VERSION", "2.1.358".to_owned())];
        let mut all: Vec<_> = ours.map(|(name, value)| (name.to_owned(), Some(value))).into();
        all.extend(env);
        let ask = self.s.root.join("ask.json");
        let what = serde_json::json!({"program": &self.rig.shim, "args": args, "env": all, "cwd": folder});
        std::fs::write(&ask, what.to_string()).unwrap();

        let me = std::env::current_exe().unwrap();
        let only = ["starts_what_the_ask_file_says", "--exact", "--nocapture"];
        let vars = [("H0X_TEST_ASK", ask.to_str().unwrap())];
        let cwd = Some(self.rig.root.as_path());
        #[cfg(unix)]
        let out = common::in_terminal_as(&self.s, me.to_str().unwrap(), &only, b"", cwd, &vars);
        #[cfg(windows)]
        let out = {
            let dir = self.s.root.join("it");
            inside::in_terminal_as(
                &|a| {
                    let mut cmd = self.s.cmd(a);
                    cmd.envs(self.home());
                    cmd
                },
                &dir,
                &me,
                &only,
                b"",
                cwd,
                &vars,
            )
        };
        assert!(out.status.success(), "{out:?}");
        let said: serde_json::Value =
            serde_json::from_slice(&std::fs::read(ask.with_extension("said")).unwrap()).unwrap();
        let err = said["err"].as_str().unwrap().trim_end().to_owned();
        assert_eq!(said["code"], 0, "{err}");
        let got = std::fs::read_to_string(got).unwrap_or_else(|e| panic!("claude did not start ({e}): {err}"));
        (got.split('\0').map(str::to_owned).collect(), err)
    }

    fn asked(&self) -> usize {
        std::fs::read_to_string(self.rig.real.join("asked")).map_or(0, |t| t.lines().count())
    }

    fn state(&self) -> PathBuf {
        #[cfg(unix)]
        let name = "test";
        #[cfg(windows)]
        let name = &self.s.name;
        self.s.root.join("state").join("h0x-core").join(name)
    }

    /// The settings in the private file `word` names.
    fn private(&self, word: &str) -> serde_json::Value {
        let full = |path: &Path| path.canonicalize().unwrap();
        let file = Path::new(word);
        assert_eq!(full(file.parent().unwrap()), full(&self.state().join("claude-settings")), "{word}");
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
    }
}

/// No test by itself: a terminal runs it for `Native::run`, so the shim gets its words from us and
/// not through a shell.
#[test]
fn starts_what_the_ask_file_says() {
    let Some(file) = std::env::var_os("H0X_TEST_ASK").map(PathBuf::from) else { return };
    let ask: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let args: Vec<String> = serde_json::from_value(ask["args"].clone()).unwrap();
    let env: Vec<(String, Option<String>)> = serde_json::from_value(ask["env"].clone()).unwrap();
    let mut cmd = Command::new(ask["program"].as_str().unwrap());
    // Set when an agent runs the tests.
    cmd.args(args).current_dir(ask["cwd"].as_str().unwrap()).env_remove("CLAUDECODE");
    for (name, value) in env {
        match value {
            Some(value) => cmd.env(name, value),
            None => cmd.env_remove(name),
        };
    }
    let out = cmd.output().unwrap();
    let said = serde_json::json!({"code": out.status.code(), "err": String::from_utf8_lossy(&out.stderr)});
    std::fs::write(file.with_extension("said"), said.to_string()).unwrap();
}

#[test]
fn the_guard_hook_reaches_claude_and_every_word_stays_as_typed() {
    let words = [
        "a b",
        "",
        "q\"uote",
        "{\"a\": \"b c\"}",
        "trail\\",
        "C:\\my dir\\",
        "a&b",
        "a & echo no",
        "50%",
        "%PATH%",
        "^|<>()!",
        "Zo\u{eb} \u{65e5}\u{672c} \u{1f469}",
        "-p",
    ];
    for &batch in installs() {
        let h = Native::new("native-words", Some("on"), batch);
        let (got, err) = h.run(&words, &[]);
        assert_eq!((got[0].as_str(), err.as_str()), ("--settings", ""), "batch: {batch}");
        let settings: serde_json::Value = serde_json::from_str(&got[1]).unwrap();
        assert_guarded(&settings, &BOTH);
        let core = Path::new(settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap());
        assert_eq!(core.canonicalize().unwrap(), Path::new(BIN).canonicalize().unwrap());
        assert!(settings["hooks"]["SessionStart"].is_array(), "our other hooks stay");
        assert_eq!(got[2..], words, "batch: {batch}");
        assert_eq!(h.asked(), 1, "batch: {batch}");
    }
}

#[test]
fn the_hook_in_the_received_settings_denies_a_key_and_lets_git_status_pass() {
    let h = Native::new("native-hook", Some("on"), false);
    let (got, err) = h.run(&["x"], &[]);
    assert_eq!(err, "");
    let settings: serde_json::Value = serde_json::from_str(&got[1]).unwrap();
    let project = h.s.root.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let key = h.s.root.join(".ssh").join("id_rsa");
    let deny = Some("deny");
    let rows = [
        ("Read", serde_json::json!({"file_path": key}), deny),
        ("Read", serde_json::json!({"file_path": "%USERPROFILE%\\.ssh\\id_rsa"}), deny),
        ("PowerShell", serde_json::json!({"command": "Get-Content $env:USERPROFILE\\.ssh\\id_rsa"}), deny),
        ("Bash", serde_json::json!({"command": "cat ~/.ssh/id_rsa"}), deny),
        ("Bash", serde_json::json!({"command": "git status"}), None),
        ("PowerShell", serde_json::json!({"command": "git status"}), None),
    ];
    for event in BOTH {
        // As Claude starts it: the program with its words, no shell.
        let hook = &settings["hooks"][event][0]["hooks"][0];
        let args: Vec<String> = serde_json::from_value(hook["args"].clone()).unwrap();
        for (tool, input, want) in &rows {
            let mut child = Command::new(hook["command"].as_str().unwrap())
                .args(&args)
                .envs(h.home())
                .current_dir(&project)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let call =
                serde_json::json!({"hook_event_name": event, "cwd": project, "tool_name": tool, "tool_input": input});
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), call.to_string().as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success() && out.stderr.is_empty(), "{call}: {out:?}");
            let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
            assert_eq!(answer["hookSpecificOutput"]["permissionDecision"].as_str(), *want, "{call}: {out:?}");
            assert_eq!(out.stdout.is_empty(), want.is_none(), "{call}: {out:?}");
        }
    }
}

#[test]
fn the_persons_settings_are_merged_and_a_files_contents_stay_off_the_command_line() {
    for &batch in installs() {
        let h = Native::new("native-theirs", Some("on"), batch);
        let inline = "{\"model\":\"m\",\"env\":{\"WHO\":\"Zo\u{eb} & \\\"co\\\" 50% C:\\\\x\"}}";
        let (got, err) = h.run(&["--settings", inline, "x y"], &[]);
        assert_eq!((got.len(), err.as_str()), (3, ""), "{got:?}");
        let settings: serde_json::Value = serde_json::from_str(&got[1]).unwrap();
        assert_guarded(&settings, &BOTH);
        assert_eq!((settings["model"].as_str(), got[2].as_str()), (Some("m"), "x y"));
        assert_eq!(settings["env"]["WHO"], "Zo\u{eb} & \"co\" 50% C:\\x");
        assert!(settings["hooks"]["SessionStart"].is_array(), "our other hooks too");

        // A full path (`C:\...`) with a space, and a byte order mark in the file.
        let file = h.rig.root.join("my settings.json");
        let theirs = "\u{feff}{\"model\":\"m\",\"env\":{\"TOKEN\":\"hunter2-secret\"}}\r\n";
        std::fs::write(&file, theirs).unwrap();
        let path = file.to_str().unwrap();
        assert!(file.is_absolute());
        let joined = format!("--settings={path}");
        for (args, at, prefix) in
            [(vec!["--settings", path, "x y"], 1, ""), (vec![joined.as_str(), "x y"], 0, "--settings=")]
        {
            let (got, err) = h.run(&args, &[]);
            assert_eq!((got.len(), err.as_str()), (args.len(), ""), "{got:?}");
            assert!(got.iter().all(|word| !word.contains("hunter2")), "{got:?}");
            let settings = h.private(got[at].strip_prefix(prefix).unwrap());
            assert_guarded(&settings, &BOTH);
            assert_eq!(settings["env"]["TOKEN"], "hunter2-secret");
            assert_eq!(got.last().unwrap(), "x y");
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
    }
}

/// cmd takes 8,191 characters: a `.cmd` Claude must still start when the hook no longer fits.
#[test]
fn on_windows_a_line_near_the_limit_of_cmd_arrives_whole_or_without_the_hook() {
    if !cfg!(windows) {
        return;
    }
    let h = Native::new("native-long", Some("on"), true);
    let settings = |count: usize| format!("{{\"a\":\"\\\"{}\\\" \\\\ 50%\"}}", "x".repeat(count));
    let (got, err) = h.run(&["--settings", &settings(6_000), "x y"], &[]);
    assert_eq!((got.len(), err.as_str()), (3, ""));
    let merged: serde_json::Value = serde_json::from_str(&got[1]).unwrap();
    assert_guarded(&merged, &BOTH);
    assert_eq!(merged["a"], format!("\"{}\" \\ 50%", "x".repeat(6_000)));
    // Too long for the line: they go to the private file, whole and with the hook.
    let (got, err) = h.run(&["--settings", &settings(7_600), "x y"], &[]);
    assert_eq!((got.len(), got[2].as_str(), err.as_str()), (3, "x y", ""));
    assert!(Path::new(&got[1]).starts_with(h.state().join("claude-settings")), "{}", got[1]);
    let merged: serde_json::Value = serde_json::from_slice(&std::fs::read(&got[1]).unwrap()).unwrap();
    assert_guarded(&merged, &BOTH);
    assert_eq!(merged["a"], format!("\"{}\" \\ 50%", "x".repeat(7_600)));
    // A prompt that leaves no room even for the file's path: Claude starts as before and says so.
    let prompt = "x".repeat(7_500);
    let (got, err) = h.run(&["--settings", "{}", &prompt], &[]);
    assert_eq!(got, ["--settings", "{}", &prompt]);
    assert_eq!(err, format!("{NOTE}the command line would be too long)."));
}

#[test]
fn a_claude_that_cannot_have_the_hook_still_starts_with_one_line() {
    let plain: &[&str] = &["--settings", "{}", "x y"];
    let bare: &[&str] = &["--settings", "{}", "--bare"];
    for &batch in installs() {
        let h = Native::new("native-notes", Some("on"), batch);
        for (args, name, value, reason) in [
            (plain, "FAKE_VERSION", "2.1.294", "Claude Code is older than 2.1.295, please update"),
            (plain, "FAKE_VERSION", "hang", "the Claude Code version could not be read"),
            (plain, "CLAUDE_CODE_SIMPLE", "1", "CLAUDE_CODE_SIMPLE is set"),
            (bare, "FAKE_VERSION", "2.1.358", "it was started with --bare"),
        ] {
            let (got, err) = h.run(args, &[(name, value)]);
            // Only the guard's own needs are unmet: our other hooks still join theirs.
            let ours = claude_settings(true);
            let merged = ["--settings", &ours, "x y"];
            let want: &[&str] = if name == "FAKE_VERSION" && args == plain { &merged } else { args };
            assert_eq!(got, want, "batch: {batch}, {reason}");
            assert_eq!(err, format!("{NOTE}{reason})."), "batch: {batch}");
        }
        assert_eq!(h.asked(), 2, "batch: {batch}");
    }
}

#[test]
fn without_the_guard_setting_a_claude_gets_the_words_of_before() {
    for &batch in installs() {
        for mode in [None, Some("off")] {
            let h = Native::new("native-off", mode, batch);
            let (got, err) = h.run(&["a b", "50% & \"c\""], &[]);
            assert_eq!(got, ["--settings", &claude_settings(true), "a b", "50% & \"c\""], "{mode:?}");
            assert_eq!(err, "");
            let (got, err) = h.run(&["--settings", "{}", "a b"], &[]);
            assert_eq!(got, ["--settings", &claude_settings(true), "a b"], "{mode:?}");
            assert_eq!(err, "");
            let args = ["--settings", "gone.json", "--bare"];
            assert_eq!(h.run(&args, &[]), (args.map(str::to_owned).to_vec(), String::new()), "{mode:?}");
            assert_eq!(h.asked(), 0, "{mode:?}");
            for made in ["claude-settings", "claude-versions.json"] {
                assert!(!h.state().join(made).exists(), "{mode:?}: {made}");
            }
        }
    }
}

// ---- RA-C2: our hooks join the person's own `--settings`, at the edges ----

#[test]
fn ours_join_once_after_theirs_on_the_same_events_and_only_with_token_saver_the_gate() {
    let theirs = serde_json::json!({
        "model": "Zo\u{eb} \u{65e5}\u{672c} \u{1f469}",
        "env": {"TOKEN": "hunter2-secret", "DIR": "C:\\my dir\\"},
        "hooks": {
            "SessionStart": [
                {"matcher": "startup", "hooks": [{"type": "command", "command": "first \"q\""}]},
                {"hooks": [{"type": "command", "command": "second"}]}
            ],
            "PostToolUse": [{"matcher": "Write", "hooks": [{"type": "command", "command": "third"}]}],
            "Stop": [{"hooks": []}]
        }
    });
    let text = theirs.to_string();
    for &batch in installs() {
        let h = Native::new("merge-off", None, batch);
        let folder = h.rig.root.join("Zo\u{eb} \u{65e5}\u{672c} dir");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("my settings.json");
        std::fs::write(&file, &text).unwrap();
        for (value, inline) in [(text.as_str(), true), (file.to_str().unwrap(), false)] {
            for (joined, saver) in [(false, "1"), (true, "0")] {
                let one = format!("--settings={value}");
                let (args, at, prefix) = if joined {
                    (vec![&*one, "x y"], 0, "--settings=")
                } else {
                    (vec!["--settings", value, "x y"], 1, "")
                };
                let env = [("H0X_TOKEN_SAVER", saver)];
                let (got, err) = h.run(&args, &env);
                assert_eq!((got.len(), got.last().unwrap().as_str(), err.as_str()), (args.len(), "x y", ""));
                let word = got[at].strip_prefix(prefix).unwrap();
                let settings = if inline {
                    serde_json::from_str(word).unwrap()
                } else {
                    assert!(!got.concat().contains("hunter2"), "{got:?}");
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        assert_eq!(std::fs::metadata(word).unwrap().permissions().mode() & 0o777, 0o600);
                    }
                    h.private(word)
                };
                // Nothing else changes: no `disableAllHooks` either.
                let mut want = theirs.clone();
                let mine: serde_json::Value = serde_json::from_str(&claude_settings(saver == "1")).unwrap();
                for (event, entries) in mine["hooks"].as_object().unwrap() {
                    let list = want["hooks"][event].as_array_mut().unwrap();
                    list.extend(entries.as_array().unwrap().iter().cloned());
                }
                assert_eq!(settings, want, "batch: {batch}, inline: {inline}, token saver: {saver}");
                // A nested launch hands these words on: they carry ours already.
                let again: Vec<&str> = got.iter().map(String::as_str).collect();
                assert_eq!(h.run(&again, &env), (got.clone(), String::new()), "batch: {batch}");
            }
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        assert_eq!(h.asked(), 0, "batch: {batch}");
    }
}

#[test]
fn empty_partial_and_odd_hooks_of_theirs_keep_what_they_hold() {
    let h = Native::new("merge-odd", None, false);
    let mine: serde_json::Value = serde_json::from_str(&claude_settings(true)).unwrap();
    let (start, gate) = (&mine["hooks"]["SessionStart"], &mine["hooks"]["PostToolUse"]);
    let partial = serde_json::json!({"hooks": {"SessionStart": [start[1]]}}).to_string();
    for (theirs, want) in [
        (r#"{"hooks":{}}"#, mine.clone()),
        (r#" {"hooks": {"SessionStart": []}} "#, mine.clone()),
        (r#"{"disableAllHooks":false}"#, serde_json::json!({"disableAllHooks": false, "hooks": mine["hooks"]})),
        // A value that is no list is theirs to keep.
        (r#"{"hooks":{"SessionStart":"x"}}"#, serde_json::json!({"hooks": {"SessionStart": "x", "PostToolUse": gate}})),
        // One of ours is there: only the other one is added.
        (&*partial, serde_json::json!({"hooks": {"SessionStart": [start[1], start[0]], "PostToolUse": gate}})),
    ] {
        let (got, err) = h.run(&["--settings", theirs], &[]);
        assert_eq!((got.len(), err.as_str()), (2, ""), "{theirs}");
        assert_eq!(serde_json::from_str::<serde_json::Value>(&got[1]).unwrap(), want, "{theirs}");
    }
    // Nothing to add: not even the spaces change.
    let complete = claude_settings(true).replacen('{', "{ ", 1);
    for theirs in [r#"{ "hooks": {"SessionStart": null, "PostToolUse": {"a": 1}} }"#, &complete] {
        assert_eq!(h.run(&["--settings", theirs], &[]), (vec!["--settings".into(), theirs.to_owned()], String::new()));
    }
    // Only the last one before `--` is Claude's.
    let args = ["--settings", "gone.json", "--settings={}", "--", "--settings", "{}"];
    let mut want = args.map(str::to_owned).to_vec();
    want[2] = format!("--settings={}", claude_settings(true));
    assert_eq!(h.run(&args, &[]), (want, String::new()));
    assert!(!h.state().join("claude-settings").exists(), "inline stays inline");
}

#[test]
fn settings_that_cannot_take_our_hooks_stay_as_given_and_only_the_guard_says_so() {
    let h = Native::new("merge-refused", None, false);
    let config = h.s.root.join("config").join("h0x-core");
    let user = h.s.root.join("claude-home");
    std::fs::create_dir_all(&user).unwrap();
    let anchored = r#"{"env":{"TOKEN":"hunter2-secret"},"permissions":{"deny":["Read(/secrets/**)"]}}"#;
    let off = r#"{"env":{"TOKEN":"hunter2-secret"},"disableAllHooks":true}"#;
    for (name, text) in [("anchored.json", anchored), ("off.json", off), ("broken.json", "{\"a\":"), ("empty.json", "")]
    {
        std::fs::write(h.rig.root.join(name), text).unwrap();
    }
    let rows: [&[&str]; 14] = [
        &["--settings"],
        &["--settings", "", "x"],
        &["--settings", "C:\\no such dir\\mine.json"],
        &["--settings=.", "x"],
        &["--settings", "[1]"],
        &["--settings", "{not json}"],
        &["--settings", r#"{"hooks":null}"#],
        &["--settings", off],
        &["--settings=off.json"],
        &["--settings", "anchored.json"],
        &["--settings", "broken.json"],
        &["--settings", "empty.json"],
        &["--settings", "{}", "--bare"],
        &["--safe-mode", "--settings={}"],
    ];
    for guard in ["off", "on"] {
        write_config(&config, Some(&format!("guard = \"{guard}\"\n")));
        let unchanged = |args: &[&str]| {
            let (got, err) = h.run(args, &[]);
            assert_eq!(got, args, "guard {guard}: {err}");
            if guard == "off" {
                assert_eq!(err, "", "{args:?}");
            } else {
                assert!(err.starts_with(NOTE) && err.lines().count() == 1, "{args:?}: {err}");
                assert!(!err.contains("hunter2"), "{err}");
            }
        };
        for args in rows {
            unchanged(args);
        }
        std::fs::write(user.join("settings.json"), r#"{"disableAllHooks":true}"#).unwrap();
        unchanged(&["--settings", "{}", "x"]);
        std::fs::remove_file(user.join("settings.json")).unwrap();
        // The place of our folder is taken: a merged file has nowhere to go.
        std::fs::write(h.rig.root.join("good.json"), "{}").unwrap();
        std::fs::create_dir_all(h.state()).unwrap();
        std::fs::write(h.state().join("claude-settings"), "").unwrap();
        unchanged(&["--settings", "good.json"]);
        std::fs::remove_file(h.state().join("claude-settings")).unwrap();
        if guard == "off" {
            assert_eq!(h.asked(), 0);
        }
    }
    // The guard's own event holds no list: it can't join, and nothing of ours does.
    let odd = ["--settings", r#"{"hooks":{"PreToolUse":"x"}}"#];
    let (got, err) = h.run(&odd, &[]);
    assert_eq!(got, odd);
    assert_eq!(err, format!("{NOTE}your --settings could not be read)."));
}

#[test]
fn a_nested_launch_that_carries_our_hooks_gains_only_the_guard_and_then_nothing() {
    let mine: serde_json::Value = serde_json::from_str(&claude_settings(true)).unwrap();
    for &batch in installs() {
        let h = Native::new("merge-nested", None, batch);
        std::fs::write(h.rig.root.join("mine.json"), r#"{"model":"m"}"#).unwrap();
        let config = h.s.root.join("config").join("h0x-core");
        let firsts = [(r#"{"model":"m"}"#, true), ("mine.json", false)].map(|(value, inline)| {
            let (first, err) = h.run(&["--settings", value, "x"], &[]);
            assert_eq!(err, "");
            (first, inline)
        });
        write_config(&config, Some("guard = \"on\"\n"));
        for (first, inline) in firsts {
            let words: Vec<&str> = first.iter().map(String::as_str).collect();
            let (second, err) = h.run(&words, &[]);
            assert_eq!((second.len(), err.as_str()), (3, ""), "{second:?}");
            let settings = if inline { serde_json::from_str(&second[1]).unwrap() } else { h.private(&second[1]) };
            assert_guarded(&settings, &BOTH);
            assert_eq!(settings["model"], "m");
            for event in ["SessionStart", "PostToolUse"] {
                assert_eq!(settings["hooks"][event], mine["hooks"][event], "batch: {batch}, once");
            }
            let words: Vec<&str> = second.iter().map(String::as_str).collect();
            assert_eq!(h.run(&words, &[]), (second.clone(), String::new()), "batch: {batch}");
        }
        assert_eq!(h.asked(), 1, "batch: {batch}");
    }
}

/// How many plain characters more leave room on the command line for `--settings <short>`, but not
/// for `--settings <long>`: the limit falls half way between them.
fn between(h: &Native, batch: bool, short: &serde_json::Value, long: &serde_json::Value) -> usize {
    let cost = |settings: &serde_json::Value| {
        let text = settings.to_string();
        text.encode_utf16().count() + text.matches(['"', '\\']).count()
    };
    let program = h.rig.real.join("claude.exe").to_str().unwrap().encode_utf16().count();
    let limit = match (cfg!(windows), batch) {
        (false, _) => 30_000,
        // Before the settings: the program, `--settings`, the quotes and spaces, and cmd's own words.
        (true, false) => 32_767 - 256 - program - 19,
        (true, true) => 8_191 - 512 - program - 49,
    };
    assert!(cost(long) > cost(short) + 200, "far enough apart to hit");
    limit - (cost(short) + cost(long)) / 2
}

/// `settings` without our SessionStart and PostToolUse hooks.
fn without_ours(settings: &serde_json::Value) -> serde_json::Value {
    let mut rest = settings.clone();
    for event in ["SessionStart", "PostToolUse"] {
        assert!(rest["hooks"].as_object_mut().unwrap().remove(event).is_some(), "{event}");
    }
    rest
}

#[test]
fn the_guard_keeps_its_place_when_ours_do_not_fit_beside_it() {
    // The rule keeps these settings out of a file of ours, so on Windows too they must fit the line.
    let theirs = |count: usize| {
        serde_json::json!({"a": "x".repeat(count), "permissions": {"deny": ["Read(/secrets/**)"]}}).to_string()
    };
    for &batch in installs() {
        let h = Native::new("merge-long", None, batch);
        let config = h.s.root.join("config").join("h0x-core");
        let merged = |guard: &str| -> serde_json::Value {
            write_config(&config, Some(&format!("guard = \"{guard}\"\n")));
            let (got, err) = h.run(&["--settings", &theirs(0)], &[]);
            assert_eq!(err, "", "batch: {batch}");
            serde_json::from_str(&got[1]).unwrap()
        };
        // Without the guard: no room for ours, so theirs stay as they are, silently.
        let both = merged("off");
        let long = theirs(between(&h, batch, &serde_json::from_str(&theirs(0)).unwrap(), &both));
        let words = ["--settings", long.as_str()];
        assert_eq!(h.run(&words, &[]), (words.map(str::to_owned).to_vec(), String::new()), "batch: {batch}");
        assert_eq!(h.asked(), 0);
        let both = merged("on");
        let mut want = without_ours(&both);
        let count = between(&h, batch, &want, &both);
        want["a"] = "x".repeat(count).into();
        for guard in ["on", "watch"] {
            write_config(&config, Some(&format!("guard = \"{guard}\"\n")));
            let (got, err) = h.run(&["--settings", &theirs(count)], &[]);
            assert_eq!(err, "", "batch: {batch}, guard {guard}");
            let settings: serde_json::Value = serde_json::from_str(&got[1]).unwrap();
            assert_guarded(&settings, &BOTH);
            assert!(settings == want, "batch: {batch}, guard {guard}: only the guard's hook joined");
        }
        // One step further there is no room for the guard either, and that is said.
        let long = theirs(count + 500);
        write_config(&config, Some("guard = \"on\"\n"));
        let (got, err) = h.run(&["--settings", &long], &[]);
        assert_eq!(got, ["--settings", &long]);
        assert!(err.starts_with(NOTE) && err.contains("too long"), "batch: {batch}: {err}");
    }
}

/// Windows moves settings too long for the line to a file of ours. Where that file cannot be written,
/// the guard's hook alone may still fit on the line.
#[cfg(windows)]
#[test]
fn on_windows_the_guard_stays_on_the_line_when_the_file_for_ours_cannot_be_written() {
    let theirs = |count: usize| serde_json::json!({"a": "x".repeat(count)}).to_string();
    for &batch in installs() {
        let h = Native::new("merge-long-shut", Some("on"), batch);
        let (got, err) = h.run(&["--settings", &theirs(0)], &[]);
        assert_eq!(err, "");
        let both: serde_json::Value = serde_json::from_str(&got[1]).unwrap();
        let count = between(&h, batch, &without_ours(&both), &both);
        // With the file, everything joins.
        let (got, err) = h.run(&["--settings", &theirs(count)], &[]);
        assert_eq!(err, "");
        let settings = h.private(&got[1]);
        assert_guarded(&settings, &BOTH);
        assert!(settings["hooks"]["SessionStart"].is_array());
        let folder = h.state().join("claude-settings");
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, "").unwrap();
        let (got, err) = h.run(&["--settings", &theirs(count)], &[]);
        assert_eq!(err, "", "batch: {batch}");
        assert_guarded(&serde_json::from_str(&got[1]).unwrap(), &BOTH);
    }
}

#[cfg(unix)]
#[test]
fn a_codex_with_a_settings_word_is_no_claude() {
    let mut h = Hooked::new("merge-codex", Some("on"));
    h.rig.shim = h.rig.with_codex();
    write_fake(&h.rig.real.join("codex"), "#!/bin/sh\nfor a; do printf '[%s]\\n' \"$a\"; done\n");
    let home = h.rig.root.join("codex-home");
    // `-c notify=[]`: their own notify, so nothing of ours is due.
    let (got, err) = h.run_with(&["-c", "notify=[]", "--settings", "{}"], &[("CODEX_HOME", home.to_str().unwrap())]);
    assert_eq!((got, err.as_str()), (hinted(&["-c", "notify=[]", "--settings", "{}"]), ""));
    assert_eq!(h.asked(), 0);
}

// ---- RA-C3: the guard was switched off since the last Claude ----

const SWITCHED_OFF: &str = "Hyper-0x: the action guard was switched off since your last session. If that wasn't you, turn it on again in Settings.";

#[test]
fn a_guard_that_was_switched_off_is_told_once_however_it_went_off() {
    let h = Native::new("switch-told", None, false);
    let config = h.s.root.join("config").join("h0x-core");
    let seen = h.state().join("guard-seen");
    let start = |args: &[&str]| {
        let (got, err) = h.run(args, &[]);
        assert_eq!(got.last().unwrap(), args.last().unwrap());
        err
    };
    let ours = claude_settings(true);
    let unguarded = |want: &str| {
        // The words are those of any launch without the guard.
        assert_eq!(
            h.run(&["a b", "-p"], &[]),
            (["--settings", &ours, "a b", "-p"].map(str::to_owned).to_vec(), want.into())
        );
        assert!(!seen.exists());
    };
    // A first run, or the first one after an update, with the guard off.
    unguarded("");
    write_config(&config, Some("guard = \"off\"\n"));
    unguarded("");
    for guard in ["on", "watch"] {
        for off in [Some("guard = \"off\"\n"), Some("skill_scan = false\n"), None] {
            write_config(&config, Some(&format!("guard = \"{guard}\"\n")));
            assert_eq!(start(&["x"]), "", "{guard}");
            assert_eq!(start(&["x"]), "", "{guard}, still");
            assert_eq!(std::fs::metadata(&seen).unwrap().len(), 0);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(&seen).unwrap().permissions().mode() & 0o777, 0o600);
            }
            match off {
                Some(text) => write_config(&config, Some(text)),
                None => std::fs::remove_file(config.join("config.toml")).unwrap(),
            }
            unguarded(SWITCHED_OFF);
            unguarded("");
        }
    }
    // A launch that could not be checked had the guard on all the same.
    write_config(&config, Some("guard = \"watch\"\n"));
    assert_eq!(start(&["--bare"]), "");
    write_config(&config, Some("guard = \"off\"\n"));
    // Told even when the person's settings leave nothing for us to add.
    let own = ["--settings", "gone.json"];
    assert_eq!(h.run(&own, &[]), (own.map(str::to_owned).to_vec(), SWITCHED_OFF.into()));
    assert_eq!(h.run(&own, &[]), (own.map(str::to_owned).to_vec(), String::new()));
}

#[test]
fn a_folder_in_the_markers_place_is_left_there_and_claude_starts_silently() {
    let h = Native::new("switch-folder", Some("on"), false);
    let config = h.s.root.join("config").join("h0x-core");
    let seen = h.state().join("guard-seen");
    std::fs::create_dir_all(&seen).unwrap();
    let (got, err) = h.run(&["x"], &[]);
    assert_eq!(err, "");
    assert_guarded(&serde_json::from_str(&got[1]).unwrap(), &BOTH);
    write_config(&config, Some("guard = \"off\"\n"));
    let want = ["--settings", &claude_settings(true), "x"].map(str::to_owned).to_vec();
    for _ in 0..2 {
        assert_eq!(h.run(&["x"], &[]), (want.clone(), String::new()));
    }
    assert!(seen.is_dir());
}

#[test]
fn a_claude_outside_a_vouched_terminal_neither_makes_nor_takes_the_marker() {
    let h = Native::new("switch-outside", Some("on"), false);
    let config = h.s.root.join("config").join("h0x-core");
    let seen = h.state().join("guard-seen");
    std::fs::create_dir_all(h.state()).unwrap();
    let start = |terminal: Option<&str>| {
        let mut cmd = Command::new(&h.rig.shim);
        cmd.envs(h.home()).env("H0X_CORE_SESSION", h.state().file_name().unwrap()).current_dir(&h.rig.root);
        cmd.env("PATH", h.rig.path()).env("FAKE_VERSION", "2.1.358").args(["a b", "-p"]);
        for name in ["H0X_TERMINAL_ID", "H0X_SCOPE", "H0X_TERMINAL_SOCKET"] {
            cmd.env_remove(name);
        }
        if let Some(id) = terminal {
            cmd.env("H0X_TERMINAL_ID", id).env("H0X_SCOPE", id);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{terminal:?}: {out:?}");
        assert_eq!(std::fs::read_to_string(h.rig.real.join("got")).unwrap(), "a b\0-p");
    };
    for terminal in [None, Some("made-up")] {
        write_config(&config, Some("guard = \"on\"\n"));
        start(terminal);
        assert!(!seen.exists(), "{terminal:?}: not made");
        std::fs::write(&seen, "").unwrap();
        write_config(&config, Some("guard = \"off\"\n"));
        start(terminal);
        assert!(seen.is_file(), "{terminal:?}: not taken");
        std::fs::remove_file(&seen).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_codex_leaves_the_marker_for_the_next_claude_whose_exit_code_stays() {
    let h = Hooked::new("switch-codex", Some("on"));
    let codex = h.rig.with_codex();
    let echo = "#!/bin/sh\nfor a; do printf '[%s]\\n' \"$a\"; done\nexit 3\n";
    write_fake(&h.rig.real.join("codex"), echo);
    let config = h.s.root.join("config/h0x-core");
    let seen = h.state().join("guard-seen");
    let home = h.rig.root.join("codex-home");
    let home = [("CODEX_HOME", home.to_str().unwrap())];
    // `-c notify=[]`: their own notify, so nothing of ours is due.
    let run_codex = || {
        let out = in_session(&h.rig, &h.s, &codex, &["-c", "notify=[]", "a b"], &home);
        assert_eq!((out.status.code(), stderr_of(&out)), (Some(3), String::new()));
        assert_eq!(lines(&out), hinted(&["-c", "notify=[]", "a b"]));
    };
    run_codex();
    assert!(!seen.exists(), "a codex says nothing about the guard");
    h.run_with(&["x"], &[]);
    write_config(&config, Some("guard = \"off\"\n"));
    run_codex();
    assert!(seen.is_file());
    write_fake(&h.rig.real.join("claude"), echo);
    for err in [SWITCHED_OFF, ""] {
        let out = in_session(&h.rig, &h.s, &h.rig.shim, &["a b"], &[]);
        assert_eq!((out.status.code(), stderr_of(&out).as_str()), (Some(3), err));
        assert_eq!(lines(&out), ["[--settings]".to_owned(), format!("[{}]", claude_settings(true)), "[a b]".into()]);
    }
}

#[cfg(unix)]
#[test]
fn a_state_folder_that_cannot_be_written_says_nothing_of_a_switch() {
    use std::os::unix::fs::PermissionsExt;
    let h = Hooked::new("switch-closed", Some("on"));
    let state = h.rig.root.join("closed");
    let folder = state.join("h0x-core/test");
    std::fs::create_dir_all(&folder).unwrap();
    let rights = |mode: u32| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    rights(0o500);
    if std::fs::write(folder.join("x"), "").is_ok() {
        return; // root writes everywhere
    }
    let env = [("XDG_STATE_HOME", state.to_str().unwrap())];
    let (got, err) = h.run_with(&["x"], &env);
    assert_eq!(err, "");
    assert_guarded(&json_word(&got[1], ""), &BOTH);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    // A marker that is there and can't be removed would be told at every launch.
    rights(0o700);
    std::fs::write(folder.join("guard-seen"), "").unwrap();
    rights(0o500);
    write_config(&h.s.root.join("config/h0x-core"), Some("guard = \"off\"\n"));
    let want = ["[--settings]".to_owned(), format!("[{}]", claude_settings(true)), "[x]".into()].to_vec();
    for _ in 0..2 {
        assert_eq!(h.run_with(&["x"], &env), (want.clone(), String::new()));
    }
    rights(0o700); // or the rig can't be cleared
}

// --- the sessions hint and the terminal's own h0x-core (TEAM-2 test writer) --------------------

/// A rig with a `codex` shim, a fake `codex` that prints its words, and a home for it.
#[cfg(unix)]
fn codex_rig(name: &str) -> (Rig, PathBuf, String) {
    let rig = Rig::new(name);
    let codex = rig.root.join("shim").join("codex");
    std::os::unix::fs::symlink(BIN, &codex).unwrap();
    rig.fake();
    std::fs::rename(rig.real.join("claude"), rig.real.join("codex")).unwrap();
    let home = rig.root.join("codex home");
    std::fs::create_dir_all(&home).unwrap();
    let home = home.to_str().unwrap().to_owned();
    (rig, codex, home)
}

/// A child gets our `notify` and the child's text; with a top-level terminal beside it as the control.
#[cfg(unix)]
#[test]
fn a_child_codex_is_told_the_childs_text() {
    let (rig, codex, home) = codex_rig("codex-child");
    let s = common::Session::new();
    let extra = [("CODEX_HOME", home.as_str())];
    let top = lines(&in_session(&rig, &s, &codex, &["hi"], &extra));
    assert_eq!(top[2..], hinted(&["hi"]), "{top:?}");

    let parent = common::run(&s, &["sleep", "100"]);
    let out = s.root.join("child.out");
    let body = format!(
        "export PATH='{}' CODEX_HOME='{home}'; '{}' hi > '{}'; : > '{}'; sleep 100",
        rig.path(),
        codex.display(),
        out.display(),
        s.root.join("child.done").display()
    );
    common::run(&s, &["--parent", &parent, "sh", "-c", &body]);
    common::wait_until("the child", || s.root.join("child.done").exists());
    let child: Vec<String> = std::fs::read_to_string(out).unwrap().lines().map(str::to_owned).collect();
    assert_eq!(child[0], "[-c]", "{child:?}");
    assert!(child[1].starts_with("[notify="), "{child:?}");
    assert_eq!(child[2..], hinted_by(h0x_core::session_hook::CHILD_SESSIONS_HINT, &["hi"]), "{child:?}");
}

/// `H0X_SESSIONS_HINT` as `terminal.run` sets it for a terminal: exactly `0` switches the hint off,
/// for both agents, also in a child, which has its own text. The Token Saver text follows only its own switch.
#[cfg(unix)]
#[test]
fn only_a_zero_switches_the_hint_off_and_the_token_saver_text_never_depends_on_it() {
    let (rig, codex, home) = codex_rig("hint-switch");
    // As Claude does: its words, then its SessionStart hook, whose output is what Claude is told.
    write_fake(
        &rig.real.join("claude"),
        "#!/bin/sh\nfor a; do printf '[%s]\\n' \"$a\"; done\n\
         echo '{\"session_id\":\"0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d\",\"source\":\"startup\"}' | \
         \"$H0X_CORE_EXE\" hook session --agent claude\n",
    );
    let s = common::Session::new();
    let parent = common::run(&s, &["sleep", "100"]);
    let mut n = 0;
    for value in [None, Some(""), Some("1"), Some("00"), Some("false"), Some("0")] {
        for child in [false, true] {
            n += 1;
            let what = format!("{value:?}, child: {child}");
            let out = |name: &str| s.root.join(format!("switch-{n}-{name}"));
            let body = format!(
                "export PATH='{}'; for i in 0 1; do H0X_TOKEN_SAVER=$i '{}' hi > '{}'$i; done; '{}' hi > '{}'; \
                 : > '{}'; sleep 100",
                rig.path(),
                rig.shim.display(),
                out("claude").display(),
                codex.display(),
                out("codex").display(),
                out("done").display()
            );
            let mut env = serde_json::json!({"CODEX_HOME": home, "CLAUDE_CONFIG_DIR": home});
            if let Some(value) = value {
                env["H0X_SESSIONS_HINT"] = value.into();
            }
            let params =
                serde_json::json!({"argv": ["sh", "-c", body], "env": env, "parent": child.then_some(&parent)});
            let started = s.connect().call(1, "terminal.run", params);
            assert!(started["error"].is_null(), "{what}: {started}");
            common::wait_until(&what, || out("done").exists());

            let hint = value != Some("0");
            let words = match child {
                true => h0x_core::session_hook::CHILD_SESSIONS_HINT,
                false => h0x_core::session_hook::SESSIONS_HINT,
            };
            let told = serde_json::json!({"hookSpecificOutput": {
                "hookEventName": "SessionStart", "additionalContext": words}});
            let read = |name: &str| -> Vec<String> {
                std::fs::read_to_string(out(name)).unwrap().lines().map(str::to_owned).collect()
            };
            for (name, saver) in [("claude0", false), ("claude1", true)] {
                // Nobody made a choice about the full-screen view here.
                let mut settings: serde_json::Value = serde_json::from_str(&claude_settings(saver)).unwrap();
                settings["tui"] = "fullscreen".into();
                let mut want = vec!["[--settings]".to_owned(), format!("[{settings}]"), "[hi]".to_owned()];
                want.extend(hint.then(|| told.to_string()));
                assert_eq!(read(name), want, "{what}, Token Saver: {saver}");
            }
            let got = read("codex");
            assert!(got[1].starts_with("[notify="), "{what}: {got:?}");
            assert_eq!(got[2..], if hint { hinted_by(words, &["hi"]) } else { vec!["[hi]".to_owned()] }, "{what}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_core_that_is_late_broken_or_gone_starts_codex_soon_and_without_the_hint() {
    let (rig, codex, home) = codex_rig("codex-core");
    let s = common::Session::new();
    let limit = std::time::Duration::from_secs(3);
    let start = |what: &str, env: &[(&str, String)]| {
        let mut cmd = s.program(&codex);
        cmd.args(["a b", "-p"]).env("PATH", rig.path()).env("CODEX_HOME", &home);
        cmd.envs(env.iter().map(|(k, v)| (*k, v.as_str())));
        let begun = std::time::Instant::now();
        let out = cmd.output().unwrap();
        assert!(begun.elapsed() < limit, "{what}: {:?}", begun.elapsed());
        assert_eq!((out.status.code(), stderr_of(&out).as_str()), (Some(0), ""), "{what}");
        lines(&out)
    };
    let answers = |name: &str, get: Option<(u64, String)>, vouch: Option<(u64, String)>| {
        let env = common::fake_core(&s.root.join(name), move |method| match method {
            "terminal.vouch" => vouch.clone(),
            "terminal.get" => get.clone(),
            other => panic!("asked {other}"),
        });
        start(name, &env)
    };
    let vouched = || Some((0, common::VOUCHED.to_owned()));
    let good = Some((0, format!("{}\n", common::TOP_LEVEL)));
    assert_eq!(answers("good", good.clone(), vouched()), hinted(&["a b", "-p"]), "the stand-in works");

    let bare = ["[a b]", "[-p]"];
    for (n, (what, get)) in common::no_answers().into_iter().enumerate() {
        assert_eq!(answers(&format!("bad-{n}"), get, vouched()), bare, "{what}");
    }
    assert_eq!(answers("mute", good, None), bare, "a core that never answers at all");
    let gone = s.root.join("gone").display().to_string();
    let env = [("H0X_TERMINAL_ID", "t1".into()), ("H0X_SCOPE", "secret".into()), ("H0X_TERMINAL_SOCKET", gone)];
    assert_eq!(start("gone", &env), bare, "a stopped core");
}

/// Everything below `dir`: when it was changed and what it holds.
fn snapshot(dir: &Path) -> std::collections::BTreeMap<PathBuf, (std::time::SystemTime, Vec<u8>)> {
    let mut all = std::collections::BTreeMap::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(path) = open.pop() {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let mut text = Vec::new();
        if meta.is_dir() {
            open.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        } else {
            text = std::fs::read(&path).unwrap();
        }
        all.insert(path, (meta.modified().unwrap(), text));
    }
    all
}

/// Both agents get the hint, and the person's own folders keep every file and date.
#[cfg(unix)]
#[test]
fn telling_claude_and_codex_writes_nothing_into_the_persons_folders() {
    let (rig, codex, _) = codex_rig("untouched");
    // As Claude does: its SessionStart hook is run, and what it prints is what Claude is told.
    write_fake(
        &rig.real.join("claude"),
        "#!/bin/sh\necho '{\"session_id\":\"0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d\",\"source\":\"startup\"}' | \
         \"$H0X_CORE_EXE\" hook session --agent claude\n",
    );
    let s = common::Session::new();
    let person = s.root.join("person");
    for (file, text) in [
        (".claude/settings.json", "{\"model\":\"opus\"}"),
        (".claude/CLAUDE.md", "mine\n"),
        (".claude/projects/p/s.jsonl", "{}\n"),
        (".claude.json", "{}"),
        (".codex/config.toml", "model = \"o3\"\n"),
        (".codex/AGENTS.md", "mine\n"),
        (".codex/hooks.json", "{}"),
        ("work/.codex/config.toml", "model = \"o3\"\n"),
        ("work/.claude/settings.json", "{}"),
        ("work/AGENTS.md", "mine\n"),
    ] {
        let file = person.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let before = snapshot(&person);
    // So that a rewrite of the same text shows in the date.
    std::thread::sleep(std::time::Duration::from_millis(20));

    let path = rig.path();
    let env = [("PATH", path.as_str()), ("HOME", person.to_str().unwrap()), ("FAKE_EXIT", "0")];
    let work = person.join("work");
    for (program, word) in [(&rig.shim, "additionalContext"), (&codex, "developer_instructions=")] {
        let out = common::in_terminal_as(&s, program.to_str().unwrap(), &["hi"], b"", Some(&work), &env);
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success() && said.contains(word) && said.contains("Hyper-0x: only when"), "{out:?}");
    }
    assert_eq!(snapshot(&person), before);
}

/// The rig's shim folder with the core's program in it as `h0x-core`, as the core makes it.
fn core_shim(rig: &Rig) -> PathBuf {
    let shim = rig.shim.with_file_name(format!("h0x-core{}", std::env::consts::EXE_SUFFIX));
    #[cfg(unix)]
    std::os::unix::fs::symlink(BIN, &shim).unwrap();
    #[cfg(windows)]
    std::fs::copy(BIN, &shim).unwrap();
    shim
}

/// `<shim folder>/h0x-core --version` with `H0X_CORE_EXE` as given: its exit code and output.
fn core_version(rig: &Rig, shim: &Path, exe: Option<&std::ffi::OsStr>) -> (Option<i32>, String) {
    let said = rig.root.join("said");
    let mut cmd = Command::new(shim);
    cmd.arg("--version").env("PATH", rig.path()).stdout(std::fs::File::create(&said).unwrap());
    cmd.env_remove("H0X_TERMINAL_ID").env_remove("H0X_CORE_EXE");
    if let Some(exe) = exe {
        cmd.env("H0X_CORE_EXE", exe);
    }
    (bounded(cmd), std::fs::read_to_string(said).unwrap())
}

#[test]
fn the_h0x_core_of_a_shim_folder_runs_itself_when_the_core_to_hand_over_to_is_no_good() {
    let rig = Rig::new("core-exe");
    let shim = core_shim(&rig);
    let own = (Some(0), String::from_utf8(Command::new(BIN).arg("--version").output().unwrap().stdout).unwrap());
    assert!(own.1.contains("h0x-core"), "{own:?}");
    assert_eq!(core_version(&rig, &shim, None), own, "unset");
    let other = rig.root.join("bait").join(shim.file_name().unwrap());
    std::fs::copy(BIN, &other).unwrap();
    for (what, exe) in [
        ("empty", PathBuf::new()),
        ("gone", rig.root.join("no such").join("h0x-core")),
        ("a folder", rig.real.clone()),
        ("this shim", shim.clone()),
        ("another core's shim", other),
        ("the core itself", PathBuf::from(BIN)),
    ] {
        assert_eq!(core_version(&rig, &shim, Some(exe.as_os_str())), own, "{what}");
    }
}

/// A program in `H0X_CORE_EXE` that starts `h0x-core` from PATH again must come to an end.
#[test]
fn a_core_to_hand_over_to_that_calls_h0x_core_again_does_not_run_for_ever() {
    let rig = Rig::new("core-loop");
    let shim = core_shim(&rig);
    let wrapper = rig.real.join(if cfg!(windows) { "wrapper.cmd" } else { "wrapper" });
    let text = if cfg!(windows) { "@h0x-core %*\r\n" } else { "#!/bin/sh\nexec h0x-core \"$@\"\n" };
    write_fake(&wrapper, text);
    assert!(core_version(&rig, &shim, Some(wrapper.as_os_str())).0.is_some(), "it went round and round");
}

/// Handing over keeps every word and the exit code. (Linux finds the real program behind the link
/// by itself, so nothing is handed over there.)
#[cfg(not(target_os = "linux"))]
#[test]
fn the_h0x_core_of_a_shim_folder_hands_its_words_to_the_core_of_the_terminal() {
    let rig = Rig::new("core-words");
    let shim = core_shim(&rig);
    rig.fake();
    let core = rig.real.join(if cfg!(windows) { "claude.cmd" } else { "claude" });
    let out = Command::new(shim).args(ARGS).env("H0X_CORE_EXE", core).env("FAKE_EXIT", "7").output().unwrap();
    assert_eq!(out.status.code(), Some(7), "{}", String::from_utf8_lossy(&out.stderr));
    #[cfg(unix)]
    assert_eq!(lines(&out), ARGS.map(|a| format!("[{a}]")));
    #[cfg(windows)]
    assert_eq!(lines(&out), ["[a b][y z]"]);
}

/// Whether PATH has no `h0x-core` or an old one first: a terminal finds its own core's, and the rest
/// of the person's PATH keeps its order.
#[cfg(unix)]
#[test]
fn a_terminal_finds_its_own_cores_h0x_core_and_the_persons_path_keeps_its_order() {
    let rig = Rig::new("core-path");
    let old = rig.root.join("old");
    std::fs::create_dir_all(&old).unwrap();
    write_fake(&old.join("h0x-core"), "#!/bin/sh\necho OLD\n");
    let own = String::from_utf8(Command::new(BIN).arg("--version").output().unwrap().stdout).unwrap();
    for person in ["/usr/bin:/bin".to_owned(), format!("{}:/usr/bin:/bin:/usr/sbin", old.display())] {
        let mut s = common::Session::new();
        s.env.push(("PATH".into(), person.clone()));
        let script = "h0x-core --version; h0x-core --skill | head -1; printf '%s\\n' \"$PATH\"";
        let out = common::in_terminal_as(&s, "/bin/sh", &["-c", script], b"", None, &[]);
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let said: Vec<&str> = said.lines().collect();
        assert_eq!(said[0], own.trim_end(), "{person}: {out:?}");
        assert!(!said[1].is_empty() && said[1] != "OLD", "{said:?}");
        let bin = s.root.join("state/h0x-core/test/bin");
        assert_eq!(said[2], format!("{}:{person}", bin.display()));
    }
}

/// A person whose `H0X_CORE_EXE` no longer names a program starts the stopped core through the shim:
/// the folder it refreshes is the one it was started from.
#[cfg(unix)]
#[test]
fn a_core_started_through_its_own_shim_folder_leaves_every_shim_working() {
    let mut s = common::Session::new();
    s.json(&["server", "status"]); // starts the core
    let bin = s.root.join("state/h0x-core/test/bin");
    assert!(s.core(&["server", "stop"]).status.success());
    s.bin = bin.join("h0x-core");
    let started = s.core(&["server", "status"]);
    s.bin = BIN.into();
    assert!(started.status.success(), "{}", stderr_of(&started));
    for name in ["h0x-core", "claude", "codex"] {
        let target = std::fs::canonicalize(bin.join(name));
        assert!(target.is_ok(), "{name}: {target:?}, links to {:?}", std::fs::read_link(bin.join(name)));
    }
}

/// A Codex that is a program, or (npm on Windows) a `.cmd`, in a folder with a space and `&`.
fn native_codex(name: &str, batch: bool) -> Native {
    let mut h = Native::new(name, None, batch);
    let suffix = std::env::consts::EXE_SUFFIX;
    if batch {
        std::fs::rename(h.rig.real.join("claude.cmd"), h.rig.real.join("codex.cmd")).unwrap();
    } else {
        let program = |name: &str| h.rig.real.join(format!("{name}{suffix}"));
        std::fs::rename(program("claude"), program("codex")).unwrap();
    }
    let real = h.rig.root.join("R&D tools");
    std::fs::rename(&h.rig.real, &real).unwrap();
    h.rig.real = real;
    let shim = h.rig.shim.with_file_name(format!("codex{suffix}"));
    std::fs::rename(&h.rig.shim, &shim).unwrap();
    h.rig.shim = shim;
    h
}

/// The hint arrives as one word next to the person's; where Windows limits the line (cmd: 8,191
/// characters, a program: 32,767) the hint is what goes, and Codex still starts.
#[test]
fn a_codex_gets_the_hint_as_one_word_and_a_very_long_line_drops_only_the_hint() {
    for &batch in installs() {
        let h = native_codex("native-codex", batch);
        let (home, data) = (h.s.root.join("codex-home"), h.s.root.join("data"));
        let extra = [("CODEX_HOME", home.to_str().unwrap()), ("ProgramData", data.to_str().unwrap())];
        let hint = format!("developer_instructions=\"{}\"", h0x_core::session_hook::SESSIONS_HINT);
        let theirs = ["--cd", "R&D files", "say \"hi\" & 100%"];

        let (got, err) = h.run(&theirs, &extra);
        assert_eq!((got.len(), err.as_str()), (7, ""), "{got:?}");
        assert!(got[0] == "-c" && got[1].starts_with("notify=[") && got[2] == "-c", "{got:?}");
        assert_eq!(got[3], hint);
        assert_eq!(got[4..], theirs);

        let (fits, too_long) = if batch { (5_000, 7_100) } else { (30_000, 32_000) };
        let (got, err) = h.run(&["exec", &"x".repeat(fits)], &extra);
        assert_eq!((got.len(), got[3].as_str(), got[5].len(), err.as_str()), (6, hint.as_str(), fits, ""));
        let (got, err) = h.run(&["exec", &"x".repeat(too_long)], &extra);
        let hinted = usize::from(!cfg!(windows)) * 2;
        assert_eq!((got.len(), err.as_str()), (4 + hinted, ""), "batch: {batch}");
        assert!(got[1].starts_with("notify=["), "ours that fits stays");
        assert_eq!((got[2 + hinted].as_str(), got[3 + hinted].len()), ("exec", too_long));
    }
}

/// npm puts a `codex` for Unix shells beside `codex.cmd`; PATHEXT may be short, in small letters, or unset.
#[cfg(windows)]
#[test]
fn on_windows_codex_is_found_by_pathext_and_never_as_the_file_without_an_ending() {
    let h = native_codex("codex-pathext", true);
    std::fs::write(h.rig.real.join("codex"), "#!/bin/sh\n").unwrap();
    let home = h.s.root.join("codex-home");
    let (home, data) = (home.to_str().unwrap(), h.s.root.join("data"));
    for exts in [".CMD", ".cmd", ".COM;.EXE;.BAT;.CMD", ";;.CMD;"] {
        let extra = [("CODEX_HOME", home), ("ProgramData", data.to_str().unwrap()), ("PATHEXT", exts)];
        let (got, err) = h.run(&["hi"], &extra);
        assert_eq!((got.len(), got[4].as_str(), err.as_str()), (5, "hi", ""), "{exts}: {got:?}");
    }
    let unset = |cmd: &mut Command| {
        cmd.arg("hi").env("PATH", h.rig.path()).env_remove("PATHEXT").env_remove("H0X_TERMINAL_ID");
        cmd.output().unwrap()
    };
    let out = unset(&mut Command::new(&h.rig.shim));
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// Windows: `h0x-core` in a terminal is the core's own, before an old one on the person's PATH, whose
/// order stays. A terminal's PATH comes from the registry, not from whoever started the core, so the
/// person's goes with the request, as a client's own settings do; the batch file only looks at it.
#[cfg(windows)]
#[test]
fn on_windows_a_terminal_finds_its_own_cores_h0x_core_before_an_old_one() {
    let rig = Rig::new("core-path");
    let old = rig.root.join("R&D old");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("h0x-core.exe"), "old").unwrap();
    let person = [old.display().to_string(), rig.real.display().to_string(), std::env::var("PATH").unwrap()].join(";");
    let s = inside::Session::new();
    let started = s.cmd(&["server", "start"]).output().unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));

    let script = s.root.join("look.cmd");
    let text = r#"@echo off
"%SystemRoot%\System32\where.exe" h0x-core > "%~dp0found"
path > "%~dp0path"
type nul > "%~dp0done"
"#;
    std::fs::write(&script, text.replace('\n', "\r\n")).unwrap();
    let state = s.root.join("state").join("h0x-core").join(&s.name);
    let (dir, prefix) = h0x_core::platform::endpoints(&state);
    let core = h0x_core::platform::connect(&dir.join(format!("{prefix}{}.sock", s.name))).unwrap();
    let run = serde_json::json!({"argv": ["cmd", "/d", "/c", &script], "cwd": &s.root, "env": {"PATH": person}});
    h0x_core::client::call(&core, "terminal.run", run).unwrap();
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !s.root.join("done").exists() {
        assert!(std::time::Instant::now() < limit, "the terminal never finished");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let norm = |p: &str| p.replace('/', "\\").to_ascii_lowercase();
    let said = |name: &str| norm(&String::from_utf8_lossy(&std::fs::read(s.root.join(name)).unwrap()));
    let bin = state.join("bin");
    let found = said("found");
    let found: Vec<&str> = found.lines().collect();
    let want = [bin.join("h0x-core.exe"), old.join("h0x-core.exe")].map(|p| norm(&p.display().to_string()));
    assert!(found.len() >= 2 && found[..2] == want, "{found:?}, not {want:?} first");
    let ordered = norm(&format!("path={};{};{}", bin.display(), old.display(), rig.real.display()));
    let path = said("path");
    assert!(path.starts_with(&ordered), "{path}, not {ordered}");
}

// ---- PM-1: Pavii Memory's hooks join our own `--settings` ----

/// A Pavii Memory folder (`src/hook.mjs`) called `name`.
fn memory_in(h: &Native, name: &str) -> String {
    let dir = h.rig.root.join(name);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src").join("hook.mjs"), "").unwrap();
    dir.to_str().unwrap().to_owned()
}

fn memory_on(dir: &str) -> [(&str, &str); 2] {
    [("H0X_PAVII_MEMORY", "1"), ("H0X_PAVII_MEMORY_DIR", dir)]
}

/// The inline settings `word` with memory's four hooks after what each event holds.
fn with_memory(word: &str) -> String {
    let mut settings: serde_json::Value = serde_json::from_str(word).unwrap();
    for (event, phase) in [
        ("SessionStart", "sessionstart"),
        ("UserPromptSubmit", "prompt"),
        ("Stop", "stop"),
        ("SessionEnd", "sessionend"),
    ] {
        let command = format!("f=\"$H0X_PAVII_MEMORY_DIR/src/hook.mjs\"; [ ! -f \"$f\" ] || node \"$f\" {phase}");
        let entry = serde_json::json!({"hooks": [{"type": "command", "command": command, "timeout": 30}]});
        let list = settings["hooks"].as_object_mut().unwrap().entry(event).or_insert_with(|| serde_json::json!([]));
        list.as_array_mut().unwrap().push(entry);
    }
    settings.to_string()
}

/// How long a one-word prompt of plain letters may be behind `--settings <word>` on Windows.
fn room(h: &Native, batch: bool, word: &str) -> usize {
    let program = h.rig.real.join("claude.exe").to_str().unwrap().encode_utf16().count();
    // A quote is escaped and the backslashes before it are doubled; three more for each of four words.
    let escapes = word.split('"').map(|part| 1 + part.len() - part.trim_end_matches('\\').len()).sum::<usize>() - 1;
    let limit = if batch { 8_191 - 512 - 30 } else { 32_767 - 256 };
    limit - program - "--settings".len() - word.encode_utf16().count() - escapes - 4 * 3
}

#[test]
fn memory_is_added_only_for_an_exact_1_and_an_absolute_folder_with_its_hook() {
    let h = Native::new("memory-asked", None, false);
    let good = memory_in(&h, "memory");
    let at = |name: &str| h.rig.root.join(name).to_str().unwrap().to_owned();
    std::fs::create_dir_all(at("empty/src")).unwrap();
    std::fs::create_dir_all(at("a folder/src/hook.mjs")).unwrap();
    std::fs::create_dir_all(at("beside")).unwrap();
    std::fs::write(at("beside/hook.mjs"), "").unwrap();
    let (gone, empty, folder, beside) = (at("gone"), at("empty"), at("a folder"), at("beside"));
    let file = at("memory/src/hook.mjs");
    // `\pavii\...`: there, on the current drive, but not absolute.
    let rooted = if cfg!(windows) { &good[2..] } else { "./memory" };

    let (off, err) = h.run(&["hi"], &[]);
    assert_eq!(
        (off.as_slice(), err.as_str()),
        (["--settings", &claude_settings(true), "hi"].map(String::from).as_slice(), "")
    );
    let mut cases: Vec<Vec<(&str, &str)>> = ["", "0", "true", "01", "1 ", " 1", "11"]
        .map(|value| vec![("H0X_PAVII_MEMORY", value), ("H0X_PAVII_MEMORY_DIR", &good)])
        .to_vec();
    cases.push(vec![("H0X_PAVII_MEMORY_DIR", &good)]);
    cases.push(vec![("H0X_PAVII_MEMORY", "1")]);
    // A relative one is there: the shim starts in the folder that holds it.
    for dir in ["", "memory", rooted, &gone, &empty, &folder, &beside, &file] {
        cases.push(memory_on(dir).to_vec());
    }
    for extra in cases {
        assert_eq!(h.run(&["hi"], &extra), (off.clone(), String::new()), "{extra:?}");
    }
    let (got, err) = h.run(&["hi"], &memory_on(&good));
    assert_eq!((got, err.as_str()), (vec!["--settings".into(), with_memory(&off[1]), "hi".into()], ""));
}

#[test]
fn a_memory_folder_of_any_name_is_named_by_variable_and_never_in_the_words() {
    let h = Native::new("memory-names", None, false);
    let want = ["--settings".to_owned(), with_memory(&claude_settings(true)), "hi".to_owned()];
    let mut names = vec!["my memory dir", "it's $HOME & 50% `x` (1);", "Zo\u{eb} \u{65e5}\u{672c} \u{1f469}"];
    if cfg!(unix) {
        names.push("q\"uo\\te\n*");
    }
    for name in names {
        let dir = memory_in(&h, name);
        for dir in [format!("{dir}/"), dir] {
            let (got, err) = h.run(&["hi"], &memory_on(&dir));
            assert_eq!((got.as_slice(), err.as_str()), (want.as_slice(), ""), "{dir}");
            assert!(!got.concat().contains(name), "{dir}");
        }
    }
}

#[test]
fn the_persons_own_settings_never_get_memorys_hooks() {
    for &batch in installs() {
        let h = Native::new("memory-theirs", None, batch);
        let dir = memory_in(&h, "memory");
        let file = h.rig.root.join("my settings.json");
        std::fs::write(&file, r#"{"model":"m","hooks":{"Stop":[{"hooks":[]}]}}"#).unwrap();
        let file = file.to_str().unwrap();
        let (joined_file, carried) = (format!("--settings={file}"), with_memory(&claude_settings(true)));
        for guard in ["off", "on"] {
            write_config(&h.s.root.join("config").join("h0x-core"), Some(&format!("guard = \"{guard}\"\n")));
            for args in [
                &["--settings", "{}", "hi"][..],
                &["--settings={}", "hi"],
                &["--settings", file, "hi"],
                &[&joined_file, "hi"],
                &["--settings", "gone.json", "hi"],
                &["--settings=", "hi"],
                &["hi", "--settings"],
                // A nested launch that hands ours on: not a second time.
                &["--settings", &carried, "hi"],
            ] {
                let off = h.run(args, &[]);
                // A file of ours is named by its contents, so the same name is the same settings.
                assert_eq!(h.run(args, &memory_on(&dir)), off, "batch: {batch}, guard {guard}: {args:?}");
                let before = args.concat().matches("hook.mjs").count();
                assert_eq!(off.0.concat().matches("hook.mjs").count(), before, "guard {guard}: {args:?}");
            }
        }
    }
}

#[test]
fn memory_comes_after_our_hooks_with_token_saver_on_and_off() {
    // Behind `--` a `--settings` is part of the prompt.
    let words = ["a b", "50% & \"c\"", "", "--", "--settings", "{}"];
    for &batch in installs() {
        let h = Native::new("memory-saver", None, batch);
        let dir = memory_in(&h, "memory");
        for saver in ["1", "0"] {
            let mut env = memory_on(&dir).to_vec();
            env.push(("H0X_TOKEN_SAVER", saver));
            let ours = claude_settings(saver == "1");
            for (extra, settings) in [(&env[2..], ours.clone()), (&env[..], with_memory(&ours))] {
                let (got, err) = h.run(&words, extra);
                assert_eq!((got[0].as_str(), &got[1], err.as_str()), ("--settings", &settings, ""), "batch: {batch}");
                assert_eq!(got[2..], words, "batch: {batch}, token saver {saver}");
            }
        }
    }
}

/// Windows limits the whole line: at the limit memory's hooks are on it, one letter over it they go.
#[test]
fn a_long_prompt_starts_claude_and_drops_memory_only_where_windows_would_refuse_the_line() {
    for &batch in installs() {
        let h = Native::new("memory-long", None, batch);
        let dir = memory_in(&h, "memory");
        for saver in ["1", "0"] {
            let mut env = memory_on(&dir).to_vec();
            env.push(("H0X_TOKEN_SAVER", saver));
            let ours = claude_settings(saver == "1");
            let both = with_memory(&ours);
            let full = room(&h, batch, &both);
            for (count, fits) in [(full, true), (full + 1, !cfg!(windows)), (room(&h, batch, &ours), !cfg!(windows))] {
                let prompt = "x".repeat(count);
                let (got, err) = h.run(&[&prompt], &env);
                assert_eq!(err, "", "batch: {batch}, {count}");
                assert_eq!((got.len(), got[2].len()), (3, count), "batch: {batch}");
                assert_eq!(&got[1], if fits { &both } else { &ours }, "batch: {batch}, {count} of {full}");
            }
        }
    }
}

#[test]
fn the_guard_keeps_its_place_and_form_beside_memory() {
    for &batch in installs() {
        for guard in ["on", "watch"] {
            let h = Native::new("memory-guard", Some(guard), batch);
            let dir = memory_in(&h, "memory");
            // The same launch without memory and with it: what the first one got, once compared.
            let same = |count: usize, version: &str| {
                let prompt = "x".repeat(count);
                let mut env = memory_on(&dir).to_vec();
                env.extend([("FAKE_VERSION", version), ("H0X_TOKEN_SAVER", "0")]);
                let (off, said) = h.run(&[&prompt], &env[2..]);
                let (on, err) = h.run(&[&prompt], &env);
                assert_eq!(err, said, "batch: {batch}, guard {guard}, {count}");
                assert_eq!((on.len(), on[2].len()), (3, count));
                let mut want = off[1].clone();
                if want.starts_with('{') {
                    let both = with_memory(&want);
                    if !cfg!(windows) || count <= room(&h, batch, &both) {
                        want = both;
                    }
                }
                assert_eq!(on[1], want, "batch: {batch}, guard {guard}, {count}");
                (off[1].clone(), said, on[1].contains("hook.mjs"))
            };
            let ours = claude_settings(false);
            let note = |reason: &str| if guard == "on" { format!("{NOTE}{reason}).") } else { String::new() };

            // Refused: too old a Claude (asked anew each time, so before the good answer is kept).
            let old = note("Claude Code is older than 2.1.295, please update");
            assert_eq!(same(1, "2.1.294"), (ours.clone(), old, true));
            // On the line, with room for all, and with room for the guard alone.
            let (inline, said, memory) = same(1, "2.1.358");
            assert_guarded(&serde_json::from_str(&inline).unwrap(), &BOTH);
            assert_eq!((said.as_str(), memory), ("", true));
            let full = room(&h, batch, &inline);
            assert_eq!(same(full, "2.1.358"), (inline.clone(), String::new(), !cfg!(windows)));
            // One letter more: in a file on Windows, which memory leaves alone.
            let (word, said, memory) = same(full + 1, "2.1.358");
            assert_eq!((said.as_str(), memory), ("", !cfg!(windows)));
            if !cfg!(windows) {
                assert_eq!(word, inline);
                continue;
            }
            assert_eq!(h.private(&word), serde_json::from_str::<serde_json::Value>(&inline).unwrap());
            // No room for the file's path either, then no such file: refused, and said.
            let (left, said, _) = same(room(&h, batch, &word) + 1, "2.1.358");
            assert_eq!((left, said), (ours.clone(), note("the command line would be too long")));
            let folder = h.state().join("claude-settings");
            std::fs::remove_dir_all(&folder).unwrap();
            std::fs::write(&folder, "").unwrap();
            let (left, said, _) = same(full + 1, "2.1.358");
            assert_eq!((left, said), (ours, note("the Hyper-0x settings file could not be written")));
        }
    }
}

#[test]
fn a_codex_gets_the_same_words_with_memory_on() {
    for &batch in installs() {
        let h = native_codex("memory-codex", batch);
        let dir = memory_in(&h, "memory");
        let (home, data) = (h.s.root.join("codex-home"), h.s.root.join("data"));
        let mut env = memory_on(&dir).to_vec();
        env.extend([("CODEX_HOME", home.to_str().unwrap()), ("ProgramData", data.to_str().unwrap())]);
        let long = "x".repeat(if batch { 7_100 } else { 32_000 });
        for args in [&[][..], &["say \"hi\" & 100%", ""], &["--settings", "{}"], &["exec", &long]] {
            let off = h.run(args, &env[2..]);
            assert!(off.0[1].starts_with("notify=["), "{:?}", off.0);
            assert_eq!(h.run(args, &env), off, "batch: {batch}");
        }
    }
}

/// Memory was removed while Claude runs: its hooks stay in the settings it started with.
#[cfg(unix)]
#[test]
fn memory_hooks_run_while_their_file_is_there_and_end_quietly_once_it_is_gone() {
    let h = Native::new("memory-removed", None, false);
    let dir = memory_in(&h, "my memory");
    let (got, _) = h.run(&["hi"], &memory_on(&dir));
    let settings: serde_json::Value = serde_json::from_str(&got[1]).unwrap();
    let commands: Vec<&str> = ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd"]
        .iter()
        .map(|event| {
            let hooks = settings["hooks"][event].as_array().unwrap();
            hooks.last().unwrap()["hooks"][0]["command"].as_str().unwrap()
        })
        .collect();
    let bin = h.rig.root.join("node bin");
    std::fs::create_dir_all(&bin).unwrap();
    let node = "#!/bin/sh\n[ -f \"$1\" ] || { echo \"Cannot find module '$1'\" >&2; exit 1; }\necho \"$2\"\n";
    write_fake(&bin.join("node"), node);
    let run_all = || -> Vec<(Option<i32>, String, String)> {
        let path = format!("{}:/usr/bin:/bin", bin.display());
        commands
            .iter()
            .map(|command| {
                let mut sh = Command::new("/bin/sh");
                sh.args(["-c", *command]).env_clear().env("PATH", &path).env("H0X_PAVII_MEMORY_DIR", &dir);
                let out = sh.output().unwrap();
                let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
                (out.status.code(), text(&out.stdout), text(&out.stderr))
            })
            .collect()
    };
    let phases = ["sessionstart", "prompt", "stop", "sessionend"];
    assert_eq!(run_all(), phases.map(|phase| (Some(0), phase.to_owned(), String::new())));
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(run_all(), phases.map(|_| (Some(0), String::new(), String::new())));
}

// ---- RD-1: Claude's full-screen view, asked for only where the person made no choice ----

const NO_FLICKER: &str = "CLAUDE_CODE_NO_FLICKER";

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

fn fullscreen(mut settings: serde_json::Value) -> serde_json::Value {
    settings["tui"] = "fullscreen".into();
    settings
}

fn put(file: &Path, text: impl AsRef<[u8]>) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

impl Native {
    /// `run` in `cwd` for a person whose environment says nothing about the view, but for `changes`
    /// (None removes a variable).
    fn undecided_in(&self, cwd: &Path, args: &[&str], changes: &[(&str, Option<&str>)]) -> (Vec<String>, String) {
        let mut env: Vec<(String, Option<String>)> = self.home().into_iter().map(|(n, v)| (n, Some(v))).collect();
        env.extend([CHOSEN.0, NO_FLICKER].map(|name| (name.to_owned(), None)));
        env.extend(changes.iter().map(|(name, value)| ((*name).to_owned(), value.map(str::to_owned))));
        self.start(cwd, args, env)
    }

    fn undecided(&self, args: &[&str], changes: &[(&str, Option<&str>)]) -> (Vec<String>, String) {
        self.undecided_in(&self.rig.root, args, changes)
    }

    /// The settings `word` stands for, on the line or in a file of ours.
    fn holds(&self, word: &str) -> serde_json::Value {
        let word = word.strip_prefix("--settings=").unwrap_or(word);
        if word.starts_with('{') { json(word) } else { self.private(word) }
    }

    /// Whether a plain start asks for the view. All else Claude gets must be as ever, and the two
    /// variables as the person has them.
    fn goes_fullscreen(&self, changes: &[(&str, Option<&str>)]) -> bool {
        let (got, err) = self.undecided(&["a b"], changes);
        assert_eq!((got.len(), got[0].as_str(), got[2].as_str(), err.as_str()), (3, "--settings", "a b", ""));
        let theirs = |name: &str| changes.iter().rev().find(|c| c.0 == name).and_then(|c| c.1);
        let want = format!("{:?} {:?}", theirs(NO_FLICKER), theirs(CHOSEN.0));
        assert_eq!(std::fs::read_to_string(self.rig.real.join("vars")).unwrap(), want);
        let (settings, ours) = (json(&got[1]), json(&claude_settings(true)));
        let asked = settings.get("tui").is_some();
        assert_eq!(settings, if asked { fullscreen(ours) } else { ours }, "{changes:?}");
        asked
    }

    fn user_settings(&self) -> PathBuf {
        self.s.root.join("claude-home").join("settings.json")
    }

    fn folder_settings(&self, name: &str) -> PathBuf {
        self.rig.root.join(".claude").join(name)
    }
}

#[test]
fn a_person_without_a_choice_gets_the_full_screen_view_beside_all_our_hooks() {
    for &batch in installs() {
        for guard in [None, Some("on"), Some("watch")] {
            let h = Native::new("screen-all", guard, batch);
            let dir = memory_in(&h, "memory");
            for saver in ["1", "0"] {
                let mut env = memory_on(&dir).to_vec();
                env.push(("H0X_TOKEN_SAVER", saver));
                let changes: Vec<_> = env.iter().map(|(name, value)| (*name, Some(*value))).collect();
                let words = ["a b", "50% & \"c\""];
                let (chosen, said) = h.run(&words, &env);
                let (got, err) = h.undecided(&words, &changes);
                let tag = format!("batch: {batch}, guard {guard:?}, saver {saver}");
                assert_eq!(
                    (got.len(), got[0].as_str(), &got[2..], err),
                    (4, "--settings", &chosen[2..], said),
                    "{tag}"
                );
                let settings = json(&got[1]);
                assert_eq!(settings, fullscreen(json(&chosen[1])), "{tag}");
                if guard.is_some() {
                    assert_guarded(&settings, &BOTH);
                }
                assert!(got[1].contains("hook.mjs") && settings["hooks"]["SessionStart"].is_array(), "{tag}");
                assert_eq!(settings["hooks"]["PostToolUse"].is_array(), saver == "1", "{tag}");
            }
        }
    }
}

#[test]
fn either_variable_is_a_choice_even_empty_or_0_and_ours_is_never_set() {
    let h = Native::new("screen-variable", None, false);
    assert!(h.goes_fullscreen(&[]));
    for name in [NO_FLICKER, CHOSEN.0] {
        for value in ["", "0", "1"] {
            assert!(!h.goes_fullscreen(&[(name, Some(value))]), "{name}={value}");
        }
    }
}

#[test]
fn a_tui_of_any_value_in_user_folder_or_local_settings_is_a_choice_but_not_a_nested_one() {
    let h = Native::new("screen-saved", None, false);
    let places = [h.user_settings(), h.folder_settings("settings.json"), h.folder_settings("settings.local.json")];
    for file in &places {
        for value in ["\"default\"", "\"fullscreen\"", "null", "5"] {
            put(file, format!("{{\"model\": \"m\", \"tui\": {value}}}"));
            assert!(!h.goes_fullscreen(&[]), "{}: {value}", file.display());
        }
        put(
            file,
            r#"{"env": {"tui": "default"}, "list": [{"tui": "default"}], "TUI": "default", "note": "\"tui\":1"}"#,
        );
    }
    assert!(h.goes_fullscreen(&[]), "no file has it as a key of its own");
}

#[test]
fn a_settings_or_state_file_that_cannot_be_read_counts_as_a_choice() {
    let h = Native::new("screen-broken", None, false);
    let state = h.s.root.join("claude-home").join(".claude.json");
    for file in [h.user_settings(), h.folder_settings("settings.json"), h.folder_settings("settings.local.json"), state]
    {
        for text in ["", "{\"model\": "] {
            put(&file, text);
            assert!(!h.goes_fullscreen(&[]), "{}: {text:?}", file.display());
        }
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(!h.goes_fullscreen(&[]), "a folder in the place of {}", file.display());
        std::fs::remove_dir(&file).unwrap();
        // Notepad's byte order mark is not broken.
        put(&file, "\u{feff}{}\r\n");
        assert!(h.goes_fullscreen(&[]), "{}", file.display());
    }
}

#[test]
fn a_view_claude_gave_up_by_itself_is_not_asked_for_again_however_long_its_state_file() {
    let h = Native::new("screen-given-up", None, false);
    let state = h.s.root.join("claude-home").join(".claude.json");
    let long = "x".repeat(8 << 20);
    let nested = r#""projects": {"C:\\p": {"fullscreenAutoDisabled": true}}"#;
    for (text, asked) in [
        (r#"{"fullscreenAutoDisabled": true}"#.to_owned(), false),
        (r#"{"fullscreenAutoDisabled": {"strikes": 2}}"#.to_owned(), false),
        (format!("{{{nested}, \"history\": \"{long}\"}}"), true),
        (format!("{{{nested}, \"history\": \"{long}\", \"fullscreenAutoDisabled\": true}}"), false),
    ] {
        put(&state, &text);
        assert_eq!(h.goes_fullscreen(&[]), asked, "{}", &text[..40.min(text.len())]);
    }
}

#[test]
fn the_choice_is_looked_for_where_claude_config_dir_says_and_at_home_without_it() {
    let h = Native::new("screen-config-dir", None, false);
    let moved = h.rig.root.join("Zo\u{eb} \u{65e5}\u{672c} dir");
    let at_home = [h.s.root.join(".claude").join("settings.json"), h.s.root.join(".claude.json")];
    let there = [moved.join("settings.json"), moved.join(".claude.json")];
    let set = [("CLAUDE_CONFIG_DIR", Some(moved.to_str().unwrap()))];
    let (unset, empty) = ([("CLAUDE_CONFIG_DIR", None)], [("CLAUDE_CONFIG_DIR", Some(""))]);
    let chosen = r#"{"tui": "default", "fullscreenAutoDisabled": true}"#;
    for file in &at_home {
        assert!(h.goes_fullscreen(&unset) && h.goes_fullscreen(&empty));
        put(file, chosen);
        assert!(!h.goes_fullscreen(&unset) && !h.goes_fullscreen(&empty), "{}", file.display());
        assert!(h.goes_fullscreen(&set), "{} is not the one Claude reads", file.display());
        std::fs::remove_file(file).unwrap();
    }
    for file in &there {
        put(file, chosen);
        assert!(!h.goes_fullscreen(&set), "{}", file.display());
        assert!(h.goes_fullscreen(&unset), "{} is not the one Claude reads", file.display());
        std::fs::remove_file(file).unwrap();
    }
}

/// Git Bash and others set `HOME`; Claude on Windows goes by `USERPROFILE`.
#[test]
fn a_choice_is_found_under_home_and_under_userprofile_when_they_differ() {
    let h = Native::new("screen-homes", None, false);
    let (home, profile) = (h.s.root.join("home a"), h.s.root.join("Zo\u{eb}"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let env = |at: Option<&'static str>| {
        [("CLAUDE_CONFIG_DIR", None), ("HOME", at), ("USERPROFILE", Some(profile.to_str().unwrap()))]
    };
    let apart =
        [("CLAUDE_CONFIG_DIR", None), ("HOME", home.to_str()), ("USERPROFILE", Some(profile.to_str().unwrap()))];
    assert!(h.goes_fullscreen(&apart) && h.goes_fullscreen(&env(None)));
    for dir in [&home, &profile] {
        for (file, text) in [
            (dir.join(".claude").join("settings.json"), r#"{"tui": "default"}"#),
            (dir.join(".claude.json"), r#"{"fullscreenAutoDisabled": true}"#),
        ] {
            put(&file, text);
            assert!(!h.goes_fullscreen(&apart), "{}", file.display());
            if dir == &profile {
                assert!(!h.goes_fullscreen(&env(None)) && !h.goes_fullscreen(&env(Some(""))), "{}", file.display());
            }
            std::fs::remove_file(&file).unwrap();
        }
    }
    let homeless = [("CLAUDE_CONFIG_DIR", None), ("HOME", None), ("USERPROFILE", None)];
    assert!(!h.goes_fullscreen(&homeless), "without a home nobody knows whether there was a choice");
}

#[test]
fn a_tui_in_the_persons_own_settings_wins_and_without_one_only_it_is_added() {
    for &batch in installs() {
        let h = Native::new("screen-theirs", None, batch);
        let base = "\"model\":\"Zo\u{eb} & 50% C:\\\\x\",\"permissions\":{\"allow\":[\"Bash(git *)\"]},\"env\":{\"tui\":\"1\"}";
        let file = h.rig.root.join("my Zo\u{eb} \u{65e5}\u{672c} settings.json");
        let path = file.to_str().unwrap();
        let joined_path = format!("--settings={path}");
        for tui in ["", ",\"tui\":\"default\"", ",\"tui\":null", ",\"tui\":5"] {
            let text = format!("{{{base}{tui}}}");
            std::fs::write(&file, &text).unwrap();
            let joined = format!("--settings={text}");
            let forms: [(&[&str], usize); 4] = [
                (&["--settings", &text, "x y"], 1),
                (&[&joined, "x y"], 0),
                (&["--settings", path, "x y"], 1),
                (&[&joined_path, "x y"], 0),
            ];
            for (args, at) in forms {
                let chosen = h.run(args, &[]);
                let (mut got, err) = h.undecided(args, &[]);
                let tag = format!("batch: {batch}, {args:?}");
                assert_eq!(err, "", "{tag}");
                if tui.is_empty() {
                    let settings = h.holds(&got[at]);
                    assert_eq!(settings, fullscreen(h.holds(&chosen.0[at])), "{tag}");
                    assert_eq!((&settings["env"]["tui"], settings["hooks"].is_object()), (&"1".into(), true), "{tag}");
                    assert_eq!(got[at].starts_with("--settings="), at == 0, "{tag}");
                    got[at] = chosen.0[at].clone();
                }
                assert_eq!(got, chosen.0, "{tag}");
            }
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text, "their file stays");
        }
    }
}

#[test]
fn of_several_settings_any_tui_counts_and_only_the_last_gets_ours() {
    let h = Native::new("screen-several", None, false);
    let (with, without) = (r#"{"tui":"default"}"#, r#"{"model":"m"}"#);
    let joined = format!("--settings={without}");
    for args in [["--settings", with, "--settings", without], ["--settings", without, "--settings", with]] {
        assert_eq!(h.undecided(&args, &[]), h.run(&args, &[]), "{args:?}");
    }
    let (got, err) = h.undecided(&["--settings", r#"{"model":"first"}"#, &joined], &[]);
    assert_eq!((got[1].as_str(), err.as_str()), (r#"{"model":"first"}"#, ""));
    let last = h.holds(&got[2]);
    assert_eq!((&last["tui"], &last["model"]), (&"fullscreen".into(), &"m".into()));

    // Behind `--` it is a prompt.
    let prompt = ["--", "--settings", with, CHOSEN.0];
    let (got, err) = h.undecided(&prompt, &[]);
    assert_eq!((got[0].as_str(), json(&got[1])), ("--settings", fullscreen(json(&claude_settings(true)))));
    assert_eq!((&got[2..], err.as_str()), (&prompt.map(str::to_owned)[..], ""));

    // A Claude started by a Claude with the words of the first: nothing twice.
    let word = got[1].clone();
    assert_eq!(h.undecided(&["--settings", &word, "x"], &[]).0, ["--settings", &word, "x"]);
}

#[test]
fn settings_of_theirs_that_cannot_be_read_or_moved_are_passed_on_as_given() {
    let h = Native::new("screen-unreadable", None, false);
    let root = h.rig.root.to_str().unwrap();
    let rules = h.rig.root.join("rules.json");
    std::fs::write(&rules, r#"{"permissions":{"deny":["Read(/secrets/**)"]}}"#).unwrap();
    let rows: [&[&str]; 8] = [
        &["--settings"],
        &["--settings", "--", "x"],
        &["--settings", "", "x"],
        &["--settings", "gone.json", "x"],
        &["--settings", "{\"model\":}", "x"],
        &["--settings", "[]", "x"],
        &["--settings", root, "x"],
        &["--settings", rules.to_str().unwrap(), "x"],
    ];
    for args in rows {
        let want = args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        assert_eq!(h.undecided(args, &[]), (want, String::new()), "{args:?}");
    }
}

#[test]
fn a_claude_the_core_does_not_vouch_for_is_not_asked_for_the_view() {
    let h = Native::new("screen-unvouched", None, false);
    for change in [
        ("H0X_TERMINAL_ID", None),
        ("H0X_TERMINAL_ID", Some("")),
        ("H0X_SCOPE", Some("another")),
        ("H0X_TERMINAL_SOCKET", None),
    ] {
        assert_eq!(h.undecided(&["a b"], &[change]), (vec!["a b".to_owned()], String::new()), "{change:?}");
        assert_eq!(std::fs::read_to_string(h.rig.real.join("vars")).unwrap(), "None None", "{change:?}");
    }
}

#[test]
fn a_codex_gets_the_same_words_whatever_was_chosen_for_claude() {
    for &batch in installs() {
        let h = native_codex("screen-codex", batch);
        let (home, data) = (h.s.root.join("codex-home"), h.s.root.join("data"));
        let env = [("CODEX_HOME", home.to_str().unwrap()), ("ProgramData", data.to_str().unwrap())];
        for args in [&["say \"hi\" & 100%"][..], &["--settings", "{}"]] {
            let (got, err) = h.undecided(args, &env.map(|(name, value)| (name, Some(value))));
            assert!(got[1].starts_with("notify=[") && !got.concat().contains("fullscreen"), "{got:?}");
            assert_eq!((got, err), h.run(args, &env), "batch: {batch}");
            assert_eq!(std::fs::read_to_string(h.rig.real.join("vars")).unwrap(), "None Some(\"1\")");
        }
    }
}

/// Windows limits the whole line. However long the prompt, Claude starts and keeps every hook it
/// has without the view; the view is there while it fits.
#[test]
fn on_a_full_line_the_view_is_what_goes_and_the_hooks_stay() {
    for &batch in installs() {
        for guard in [None, Some("on")] {
            let h = Native::new("screen-long", guard, batch);
            let dir = memory_in(&h, "memory");
            let env = memory_on(&dir);
            let changes = env.map(|(name, value)| (name, Some(value)));
            let same = |count: usize| {
                let prompt = "x".repeat(count);
                let (chosen, said) = h.run(&[&prompt], &env);
                let (got, err) = h.undecided(&[&prompt], &changes);
                let tag = format!("batch: {batch}, guard {guard:?}, {count}");
                assert_eq!((got.len(), got[2].len(), err), (3, count, said), "{tag}");
                let (mut settings, want) = (h.holds(&got[1]), h.holds(&chosen[1]));
                let tui = settings.as_object_mut().unwrap().remove("tui");
                assert_eq!(settings, want, "{tag}: the hooks stay");
                assert!(tui.as_ref().is_none_or(|t| t == "fullscreen"), "{tag}");
                (chosen[1].clone(), got[1].clone(), tui.is_some())
            };
            let (plain, _, asked) = same(1);
            assert!(asked && plain.contains("hook.mjs"));
            let full = room(&h, batch, &fullscreen(json(&plain)).to_string());
            let (_, word, asked) = same(full);
            assert!(asked && word.starts_with('{'), "batch: {batch}: at the limit it is on the line");
            same(full + 1);
            same(room(&h, batch, &plain));
            same(room(&h, batch, &plain) + 1);
            if !cfg!(windows) {
                continue;
            }
            // No file of ours can be written: only the view goes.
            let folder = h.state().join("claude-settings");
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::write(&folder, "").unwrap();
            let (chosen, word, asked) = same(full + 1);
            assert_eq!((word, asked), (chosen, false), "batch: {batch}, guard {guard:?}");
        }
    }
}

#[test]
fn a_folder_with_spaces_and_other_letters_is_looked_in_and_no_file_of_claudes_is_written() {
    let h = Native::new("screen-folder", None, false);
    let project = h.rig.root.join("R&D Zo\u{eb} \u{65e5}\u{672c} 50%");
    std::fs::create_dir_all(&project).unwrap();
    let asked = || {
        let (got, err) = h.undecided_in(&project, &["x"], &[]);
        assert_eq!((got.len(), err.as_str()), (3, ""), "{got:?}");
        json(&got[1]).get("tui").is_some()
    };
    assert!(asked());
    let claude_home = h.s.root.join("claude-home");
    for none in [&claude_home, &project.join(".claude"), &h.s.root.join(".claude"), &h.s.root.join(".claude.json")] {
        assert!(!none.exists(), "{} was made", none.display());
    }
    let local = project.join(".claude").join("settings.local.json");
    put(&h.user_settings(), "{ \"model\": \"m\" }\n");
    put(&claude_home.join(".claude.json"), "{\"numStartups\": 3}");
    put(&project.join(".claude").join("settings.json"), "{}");
    for (text, want) in [("\u{feff}{}", true), ("{\"tui\": \"default\"}", false)] {
        put(&local, text);
        let before = (snapshot(&claude_home), snapshot(&project));
        assert_eq!(asked(), want, "{text}");
        assert!((snapshot(&claude_home), snapshot(&project)) == before, "{text}: their files changed");
    }
}
