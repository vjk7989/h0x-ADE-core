#![cfg(windows)]
//! Windows end to end: real cmd and PowerShell programs on ConPTY, through
//! the CLI. The core's logic is the same code everywhere and tested on Unix;
//! these cover what Windows does differently: pipes, ConPTY, job objects,
//! Ctrl+C, handle inheritance, the console attach runs in.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_h0x-core");
static LIVE: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());

struct Session {
    name: String,
    root: PathBuf,
}

impl Session {
    fn new() -> Session {
        static N: AtomicU32 = AtomicU32::new(0);
        static WATCHDOG: std::sync::Once = std::sync::Once::new();
        // Abort a hung test binary after the watchdog deadline.
        WATCHDOG.call_once(|| {
            std::thread::spawn(|| {
                let limit = std::env::var("H0X_CORE_TEST_WATCHDOG_S").ok().and_then(|s| s.parse().ok()).unwrap_or(120);
                std::thread::sleep(Duration::from_secs(limit));
                eprintln!("test binary still running after {limit} s: stopping its cores and aborting");
                // Each stop gets 10 s: the hang may be in stop itself.
                let live = LIVE.lock().unwrap_or_else(|p| p.into_inner()).clone();
                for (name, root) in live {
                    let Ok(mut stop) = cmd(&name, &root).args(["server", "stop"]).spawn() else { continue };
                    let start = std::time::Instant::now();
                    while stop.try_wait().ok().flatten().is_none() && start.elapsed() < Duration::from_secs(10) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    let _ = stop.kill();
                }
                std::process::abort();
            });
        });
        let name = format!("test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let root = std::env::temp_dir().join(format!("h0x-core-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        LIVE.lock().unwrap().push((name.clone(), root.clone()));
        Session { name, root }
    }

    /// The exit code and stdout. `output()` waits for stdout to close: a core
    /// the CLI started that kept the pipe would hang here.
    fn out(&self, args: &[&str]) -> (i32, String) {
        let out = cmd(&self.name, &self.root).args(args).output().unwrap();
        if !out.stderr.is_empty() {
            eprintln!("{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn json(&self, args: &[&str]) -> Value {
        let (_, text) = self.out(args);
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{args:?}: {e}: {text}"))
    }

    /// Starts a program in the background; its address.
    fn bg(&self, program: &[&str]) -> String {
        let args: Vec<&str> = ["run", "--bg"].iter().chain(program).copied().collect();
        self.json(&args)["address"].as_str().unwrap().to_string()
    }

    fn read(&self, t: &str) -> String {
        self.out(&["read", t]).1
    }

    fn shows(&self, t: &str, text: &str) {
        wait_until(&format!("{t} shows {text:?}"), || self.read(t).contains(text));
    }

    /// Keys one by one, like a person typing.
    fn typed(&self, t: &str, text: &str) {
        let keys: Vec<String> = text.chars().map(|c| if c == ' ' { "space".into() } else { c.to_string() }).collect();
        let mut args = vec!["keys", t];
        args.extend(keys.iter().map(String::as_str));
        args.push("Enter");
        self.out(&args);
    }

    fn file(&self, name: &str, body: &str) -> String {
        let path = self.root.join(name);
        std::fs::write(&path, body).unwrap();
        path.display().to_string()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = cmd(&self.name, &self.root).args(["server", "stop"]).output();
        LIVE.lock().unwrap().retain(|(n, _)| *n != self.name);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn cmd(session: &str, root: &Path) -> Command {
    cmd_at(Path::new(BIN), session, root)
}

fn cmd_at(exe: &Path, session: &str, root: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.current_dir(root)
        .env("H0X_CORE_SESSION", session)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("H0X_CORE_SETTLE_MS", "0")
        .env_remove("H0X_TERMINAL_ID")
        .env_remove("H0X_CORE_SOCKET")
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_TTY");
    cmd
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn alive(pid: u64) -> bool {
    let out = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
}

#[test]
fn sessions_select_distinct_pipes_even_with_the_same_state_home() {
    let a = Session::new();
    let b = Session::new();
    let status = |name: &str| {
        let out = cmd(name, &a.root).args(["server", "start"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let first = status(&a.name);
    let second = status(&b.name);
    let again = status(&a.name);
    // b's core runs under a's root: b's own cleanup would look in b's, so stop it here.
    let _ = cmd(&b.name, &a.root).args(["server", "stop"]).output();
    assert_ne!(first["pid"], second["pid"], "H0X_CORE_SESSION must select the pipe, not just state");
    assert_eq!(again["pid"], first["pid"]);
}

#[test]
fn two_cores_starting_at_once_over_a_damaged_salt_share_one_and_both_answer() {
    let a = Session::new();
    let b = Session::new();
    let salt_file = a.root.join("state").join("h0x-core").join("pipe-salt");
    std::fs::create_dir_all(salt_file.parent().unwrap()).unwrap();
    std::fs::write(&salt_file, "not a salt\r\n").unwrap();
    // Both cores share a's state home; b's own root stays empty.
    LIVE.lock().unwrap().push((b.name.clone(), a.root.clone()));
    let starts = [&a.name, &b.name].map(|name| {
        let piped = || std::process::Stdio::piped();
        cmd(name, &a.root).args(["server", "start"]).stdout(piped()).stderr(piped()).spawn().unwrap()
    });
    for start in starts {
        let out = start.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let salt = std::fs::read_to_string(&salt_file).unwrap();
    assert!(salt.trim().len() == 32 && salt.trim().chars().all(|c| c.is_ascii_hexdigit()), "{salt:?}");
    let status = |name: &str| {
        let out = cmd(name, &a.root).args(["server", "status"]).output().unwrap();
        assert!(out.status.success(), "{name}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["pid"].clone()
    };
    let (first, second) = (status(&a.name), status(&b.name));
    assert!(first.is_number() && second.is_number(), "{first} {second}");
    assert_ne!(first, second);
    let _ = cmd(&b.name, &a.root).args(["server", "stop"]).output();
}

#[test]
fn ssh_reaches_the_host_without_a_control_socket() {
    use std::net::TcpListener;
    use std::sync::{Arc, atomic::AtomicBool};

    let s = Session::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target = format!("ssh://127.0.0.1:{}", listener.local_addr().unwrap().port());
    listener.set_nonblocking(true).unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let stop = finished.clone();
    let server = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok(_) => return true,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
        false
    });
    let output = cmd(&s.name, &s.root).env_remove("H0X_CORE_SSH").args(["machine", "add", &target]).output().unwrap();
    finished.store(true, Ordering::Relaxed);
    assert!(server.join().unwrap(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn ssh_auth_failure_points_to_keys_instead_of_repeating_login() {
    let s = Session::new();
    let ssh =
        s.file("ssh-denied.cmd", "@echo off\r\necho Permission denied (publickey,password). 1>&2\r\nexit /b 255\r\n");
    let output = cmd(&s.name, &s.root).env("H0X_CORE_SSH", &ssh).args(["machine", "add", "example"]).output().unwrap();
    let error: Value = serde_json::from_slice(&output.stderr)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(error["error"]["kind"], "needs_login", "{error}");
    let hint = error["error"]["hint"].as_str().unwrap();
    assert!(hint.contains("keys or an agent") && !hint.contains("h0x-core machine add"), "{hint}");
}

#[test]
fn ssh_transport_has_no_console_and_keeps_its_pipes() {
    let s = Session::new();
    let probe = s.file(
        "ssh-console.ps1",
        r#"Add-Type 'using System; using System.Runtime.InteropServices; public static class ConsoleProbe {
            [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow(); }'
[IO.File]::WriteAllText((Join-Path $PSScriptRoot 'console-window.txt'), [ConsoleProbe]::GetConsoleWindow().ToInt64().ToString())
$request = [Console]::ReadLine() | ConvertFrom-Json
if ($request.method -ne 'secure') { exit 2 }
[Console]::WriteLine('{"id":0,"error":{"data":{"kind":"unknown_method"}}}')
$request = [Console]::ReadLine() | ConvertFrom-Json
if ($request.method -ne 'hello') { exit 2 }
[Console]::WriteLine('{"id":1,"error":{"code":-32000,"message":"ssh-probe","data":{"kind":"probe","hint":"done"}}}')
"#,
    );
    let ssh = s.file(
        "ssh-console.cmd",
        &format!("@echo off\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{probe}\"\r\n"),
    );
    let output = cmd(&s.name, &s.root).env("H0X_CORE_SSH", &ssh).args(["machine", "add", "example"]).output().unwrap();
    let error: Value = serde_json::from_slice(&output.stderr)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(error["error"]["kind"], "probe", "{error}");
    assert_eq!(std::fs::read_to_string(s.root.join("console-window.txt")).unwrap(), "0");
}

/// A release folder like the zip: h0x-core.exe + conpty, the exe marked
/// with `mark` at its end (a PE runs with bytes appended).
fn release(dir: &Path, mark: &str) -> PathBuf {
    let built = Path::new(BIN).parent().unwrap();
    for rel in [r"conpty\conpty.dll", r"conpty\x64\OpenConsole.exe"] {
        std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
        std::fs::copy(built.join(rel), dir.join(rel)).expect("run scripts\\fetch-conpty.ps1 first");
    }
    let mut exe = std::fs::read(BIN).unwrap();
    exe.extend_from_slice(mark.as_bytes());
    std::fs::write(dir.join("h0x-core.exe"), exe).unwrap();
    dir.join("h0x-core.exe")
}

fn marked(file: &Path, mark: &str) -> bool {
    std::fs::read(file).unwrap().ends_with(mark.as_bytes())
}

/// An installed h0x-core (no alias link: HyperOx ships none).
fn installed(s: &Session) -> PathBuf {
    release(&s.root.join("inst"), "old-build")
}

fn hc_at(s: &Session, exe: &Path, args: &[&str]) -> std::process::Output {
    cmd_at(exe, &s.name, &s.root).args(args).output().unwrap()
}

#[test]
fn update_swaps_the_whole_release_while_its_terminals_run() {
    let s = Session::new();
    let exe = installed(&s);
    let run = hc_at(&s, &exe, &["run", "--bg", "ping", "-n", "120", "127.0.0.1"]);
    let t = serde_json::from_slice::<Value>(&run.stdout).unwrap()["address"].as_str().unwrap().to_string();
    // Not h0x-core's, even when named like h0x-core's files: never cleaned up. An old
    // update's own leftover is.
    let theirs = [s.root.join(r"inst\settings.old-backup"), s.root.join(r"inst\h0x-core-link.exe.old-backup")];
    for f in &theirs {
        std::fs::write(f, "keep").unwrap();
    }
    let leftover = s.root.join(r"inst\h0x-core.exe.old-123-0123456789abcdef0123456789abcdef");
    std::fs::write(&leftover, "old").unwrap();
    let new = release(&s.root.join("new"), "new-build");
    let out = hc_at(&s, &exe, &["update", "--from", new.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(theirs.iter().all(|f| f.is_file()), "update deleted a file that isn't h0x-core's");
    assert!(!leftover.exists(), "an old update's leftover stays");
    assert!(marked(&exe, "new-build"), "h0x-core.exe swapped");
    assert_eq!(s.json(&["get", &t])["state"], "live", "its terminal kept running");
}

#[test]
fn an_update_that_cannot_finish_puts_everything_back() {
    let s = Session::new();
    let exe = installed(&s);
    let new = release(&s.root.join("new"), "new-build");
    // Something holds the last file without letting it move (a scanner).
    let held = std::os::windows::fs::OpenOptionsExt::share_mode(std::fs::OpenOptions::new().read(true), 0)
        .open(s.root.join(r"inst\conpty\x64\OpenConsole.exe"))
        .unwrap();
    let out = hc_at(&s, &exe, &["update", "--from", new.to_str().unwrap()]);
    drop(held);
    assert!(!out.status.success(), "the update should have failed");
    assert!(marked(&exe, "old-build"), "h0x-core.exe back");
    assert!(s.root.join(r"inst\conpty\conpty.dll").is_file());
    assert!(hc_at(&s, &exe, &["--version"]).status.success(), "h0x-core still runs");
}

#[test]
fn an_update_in_a_folder_with_spaces_keeps_the_previous_exe_and_records_last_good() {
    let s = Session::new();
    let exe = release(&s.root.join(r"Hyper Ox\my bin"), "old-build");
    let dir = exe.parent().unwrap().to_path_buf();
    assert!(!dir.join("last-good.json").exists());
    let new = release(&s.root.join("new build"), "new-build");
    let out = hc_at(&s, &exe, &["--json", "update", "--from", new.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["rolled_back"], false, "{r}");
    assert!(marked(&exe, "new-build"), "h0x-core.exe swapped");
    assert!(marked(&dir.join("previous/h0x-core.exe"), "old-build"), "the replaced exe is kept beside it");
    assert!(!dir.join("h0x-core.previous.exe").exists(), "it is kept in the previous folder, not as a file beside it");
    let good: Value = serde_json::from_slice(&std::fs::read(dir.join("last-good.json")).unwrap()).unwrap();
    assert_eq!(good, json!({"version": env!("CARGO_PKG_VERSION")}));
    assert!(r.get("warning").is_none(), "{r}");
    // The update is done even when that note can't be written.
    std::fs::remove_file(dir.join("last-good.json")).unwrap();
    std::fs::create_dir(dir.join("last-good.json")).unwrap();
    let out = hc_at(&s, &exe, &["--json", "update", "--from", new.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(r["warning"].as_str().unwrap().contains("last-good.json"), "{r}");
}

#[test]
fn an_update_downloads_and_installs_for_a_user_name_outside_the_ansi_code_page() {
    let s = Session::new();
    let user = s.root.join("\u{10d}\u{65e5} user");
    let temp = user.join("Temp");
    std::fs::create_dir_all(&temp).unwrap();
    let exe = release(&user.join("inst"), "old-build");
    release(&s.root.join("new"), "new-build");
    let zip = s.root.join("new.zip");
    let mut tar = Command::new("tar");
    tar.args(["-a", "--options", "zip:compression=store", "-cf"]).arg(&zip).arg("-C").arg(s.root.join("new"));
    assert!(tar.args(["h0x-core.exe", "conpty"]).status().unwrap().success());
    // The releases site is a folder with a plain name.
    let at = |p: &Path| format!("file:///{}", p.display().to_string().replace('\\', "/"));
    let sha = h0x_core::platform::sha256(&std::fs::read(&zip).unwrap()).unwrap();
    let list = json!({
        "version": "99.0.0",
        "generation": h0x_core::api::GENERATION,
        "targets": {(h0x_core::releases::this_target()): {"url": at(&zip), "sha256": sha}},
    });
    std::fs::create_dir_all(s.root.join("latest/download")).unwrap();
    std::fs::write(s.root.join("latest/download/latest.json"), list.to_string()).unwrap();
    let out = cmd_at(&exe, &s.name, &s.root)
        .env("H0X_CORE_RELEASES_URL", at(&s.root))
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .args(["--json", "update"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(marked(&exe, "new-build"), "h0x-core.exe swapped");
    let left = std::fs::read_dir(&temp).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned());
    let left: Vec<String> = left.filter(|name| name.starts_with("h0x-core-download-")).collect();
    assert!(left.is_empty(), "the download stays: {left:?}");
}

#[test]
fn a_terminal_gone_after_the_handoff_puts_the_previous_exe_back() {
    let s = Session::new();
    let exe = release(&s.root.join(r"Hyper Ox\my bin"), "old-build");
    let previous = exe.with_file_name("previous").join("h0x-core.exe");
    let run = hc_at(&s, &exe, &["run", "--bg", "ping", "-n", "120", "127.0.0.1"]);
    let t = serde_json::from_slice::<Value>(&run.stdout).unwrap()["address"].as_str().unwrap().to_string();
    // A scanner reads the last file for a while, so the swap waits there after keeping the
    // previous exe: time to remove the terminal before the new core is checked.
    let held = std::os::windows::fs::OpenOptionsExt::share_mode(std::fs::OpenOptions::new().read(true), 1)
        .open(exe.with_file_name(r"conpty\x64\OpenConsole.exe"))
        .unwrap();
    // Removed once the update has kept the previous exe: no longer there for the new one.
    let (name, root, at, addr) = (s.name.clone(), s.root.clone(), exe.clone(), t.clone());
    let remover = std::thread::spawn(move || {
        while !previous.exists() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        for _ in 0..500 {
            let _ = cmd_at(&at, &name, &root).args(["kill", &addr]).output();
            if cmd_at(&at, &name, &root).args(["rm", &addr]).output().is_ok_and(|o| o.status.success()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(held);
    });
    let new = release(&s.root.join("new build"), "new-build");
    let out = hc_at(&s, &exe, &["--json", "update", "--from", new.to_str().unwrap()]);
    remover.join().unwrap();
    assert!(!out.status.success(), "the update should have been rolled back: {}", String::from_utf8_lossy(&out.stdout));
    let e: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(e["rolled_back"], true, "{e}");
    assert!(e["error"].as_str().unwrap().ends_with(&format!("terminal {t} is gone")), "{e}");
    assert!(marked(&exe, "old-build"), "the previous h0x-core.exe is back");
    assert!(!exe.with_file_name("last-good.json").exists(), "a rollback writes no last good");
}

#[test]
fn attach_types_non_ascii_text_unchanged() {
    // The console attach runs in reads keys in its code page (437 here).
    let s = Session::new();
    let got = s.root.join("got.txt");
    let script = format!(
        "Write-Host ready; $l = [Console]::ReadLine(); [IO.File]::WriteAllText('{}', (($l.ToCharArray() | % {{ [int]$_ }}) -join ','))",
        got.display()
    );
    let inner = s.bg(&["powershell", "-NoProfile", "-Command", &script]);
    s.shows(&inner, "ready");
    let outer = s.bg(&[BIN, "attach", &inner]);
    s.shows(&outer, "ready");
    s.json(&["send", &outer, "é"]);
    assert_eq!(s.json(&["wait", &inner, "--timeout", "15"])["exit_code"], 0, "the line was read and written");
    assert_eq!(std::fs::read_to_string(&got).unwrap(), "233");
}

#[test]
fn a_cmd_shim_gets_its_arguments_literally() {
    // npm installs agents as .cmd files; a prompt is an argument.
    let s = Session::new();
    let shim = s.file("agent.cmd", "@echo off\r\nsetlocal EnableDelayedExpansion\r\nset \"a=%~1\"\r\nset \"b=%~2\"\r\nset \"c=%~3\"\r\necho 1=[!a!] 2=[!b!] 3=[!c!]\r\n");
    let (_, out) = s.out(&["run", "--timeout", "20", &shim, "fix a & echo INJECTED", "100%PATH%", "x y"]);
    assert!(out.contains("1=[fix a & echo INJECTED] 2=[100%PATH%] 3=[x y]"), "{out}");
    assert!(!out.lines().any(|l| l.trim() == "INJECTED"), "{out}");
}

#[test]
fn the_exe_needs_no_visual_cpp_runtime_installed() {
    // Imported DLL names sit in the exe as plain text.
    let exe = String::from_utf8_lossy(&std::fs::read(BIN).unwrap()).to_ascii_lowercase();
    for dll in ["vcruntime140", "msvcp140", "api-ms-win-crt-"] {
        assert!(!exe.contains(dll), "h0x-core.exe imports {dll}: a clean Windows can't run it");
    }
}

#[test]
fn only_this_account_may_open_the_cores_pipe() {
    let s = Session::new();
    s.out(&["server", "start"]);
    let user: String = std::env::var("USERNAME").unwrap().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let salt = std::fs::read_to_string(s.root.join("state").join("h0x-core").join("pipe-salt")).expect("the pipe salt");
    assert_eq!(salt.trim().len(), 32, "{salt:?}");
    let pipe = format!(r"\\.\pipe\h0x-core-{user}-{}-{}.sock", salt.trim(), s.name);
    // From Windows itself: Get-Acl sometimes answers for the pipe root instead.
    let sddl = unsafe {
        use windows_sys::Win32::Security::Authorization::*;
        use windows_sys::Win32::Security::*;
        let name: Vec<u16> = pipe.encode_utf16().chain(Some(0)).collect();
        use std::ptr::null_mut;
        let mut sd = null_mut();
        let err = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        );
        assert_eq!(err, 0, "reading {pipe}'s permissions");
        let mut text = null_mut();
        assert_ne!(
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut text,
                null_mut()
            ),
            0
        );
        String::from_utf16_lossy(std::slice::from_raw_parts(text, (0..).take_while(|&i| *text.add(i) != 0).count()))
    };
    // SYSTEM and exactly one account: this one (a SID, or an alias such as
    // LA when running as the built-in Administrator, as CI does).
    let account = sddl
        .strip_prefix("D:P(A;;FA;;;SY)(A;;FA;;;")
        .and_then(|r| r.strip_suffix(')'))
        .unwrap_or_else(|| panic!("{sddl}"));
    assert!(!account.contains('('), "more than one account: {sddl}");
    for group in ["WD", "AN", "BA", "BU", "AU", "IU"] {
        assert_ne!(account, group, "{group} has access: {sddl}");
    }
}

/// `h0x-core connect` fed by `stdin`, its output once it exits (or a failure after 20 s).
fn connect_once(s: &Session, stdin: std::process::Stdio, input: Option<&str>) -> String {
    let mut child =
        cmd(&s.name, &s.root).arg("connect").stdin(stdin).stdout(std::process::Stdio::piped()).spawn().unwrap();
    if let Some(input) = input {
        // Closed right after: `printf '%s\n' "$REQ" | h0x-core connect`.
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), input.as_bytes()).unwrap();
    }
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    let Ok(out) = rx.recv_timeout(Duration::from_secs(20)) else {
        let _ = Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).output();
        panic!("h0x-core connect did not exit after its input ended");
    };
    let out = out.unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn connect_answers_a_caller_that_is_done_sending() {
    let s = Session::new();
    s.json(&["server", "start"]);
    let get = |id: u32| json!({"jsonrpc": "2.0", "id": id, "method": "doc.get", "params": {"name": "probe"}});
    let file = s.root.join("request.json");
    std::fs::write(&file, format!("{}\n", get(1))).unwrap();
    for _ in 0..5 {
        for out in [
            connect_once(&s, std::process::Stdio::piped(), Some(&format!("{}\n", get(1)))),
            connect_once(&s, std::fs::File::open(&file).unwrap().into(), None),
        ] {
            let reply: Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out:?}"));
            assert_eq!(reply["id"], 1, "{out}");
            assert_eq!(reply["result"]["version"], 0, "{out}");
        }
        // Nothing owed at all: its input ends before it ever reads.
        assert_eq!(connect_once(&s, std::process::Stdio::null(), None), "");
    }
    // One reply per answered line: none for a notification or a blank line, even without a final newline.
    let notification = json!({"jsonrpc": "2.0", "method": "doc.get", "params": {"name": "probe"}});
    let input = format!("{}\n{notification}\n\nnot json\n{}", get(1), get(2));
    let out = connect_once(&s, std::process::Stdio::piped(), Some(&input));
    let ids: Vec<Value> = out.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].clone()).collect();
    assert_eq!(ids, [json!(1), Value::Null, json!(2)], "{out}");
    // A subscription or a framed hello still ends with its own reply, as on Unix.
    for last in [
        json!({"jsonrpc": "2.0", "id": 3, "method": "events.subscribe", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "hello", "params": {"framed": true}}),
    ] {
        let out = connect_once(&s, std::process::Stdio::piped(), Some(&format!("{last}\n")));
        let first = out.lines().next().unwrap_or_default();
        let reply: Value = serde_json::from_str(first).unwrap_or_else(|e| panic!("{e}: {out:?}"));
        assert_eq!(reply["id"], 3, "{out}");
    }
}

#[test]
fn status_does_not_start_a_core() {
    let s = Session::new();
    let out = cmd(&s.name, &s.root).args(["server", "status"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("h0x-core server start"));
    assert!(!s.root.join("state").exists(), "status created runtime state");
}

#[test]
fn new_terminals_refresh_windows_settings_without_losing_runtime_variables() {
    let s = Session::new();
    let out = cmd(&s.name, &s.root)
        .env("PATH", r"C:\Windows\System32;H0X_CORE_STALE_PATH")
        .env("H0X_CORE_PROCESS_ONLY", "preserved")
        .args(["server", "start"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (code, output) = s.out(&[
        "run",
        "--timeout",
        "20",
        "cmd",
        "/c",
        "echo %PATH% & echo %H0X_CORE_PROCESS_ONLY% & echo %H0X_CORE_SESSION%",
    ]);
    assert_eq!(code, 0, "{output}");
    assert!(!output.contains("H0X_CORE_STALE_PATH"), "{output}");
    assert!(output.contains("preserved"), "{output}");
    assert!(output.contains(&s.name), "{output}");
}

#[test]
fn a_terminal_gets_this_cores_exe_and_never_a_stale_one() {
    let s = Session::new();
    let out = cmd(&s.name, &s.root)
        .env("H0X_CORE_EXE", r"C:\stale dir\h0x-core.exe")
        .args(["server", "start"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (code, output) = s.out(&["run", "--timeout", "20", "cmd", "/c", "echo [%H0X_CORE_EXE%]"]);
    assert_eq!(code, 0, "{output}");
    let joined = output.replace(['\r', '\n'], "");
    let exe = joined.split('[').nth(1).and_then(|r| r.split(']').next()).unwrap_or_default();
    assert!(!exe.contains("stale"), "{output}");
    assert_eq!(Path::new(exe).canonicalize().ok(), Path::new(BIN).canonicalize().ok(), "{output}");
}

#[test]
fn an_ssh_client_uses_an_existing_core_instead_of_starting_another() {
    let s = Session::new();
    let first = s.json(&["server", "start"]);
    let out = cmd(&s.name, &s.root).env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22").args(["ls"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.json(&["server", "status"])["pid"], first["pid"]);
}

#[test]
fn implicit_ssh_start_reports_desktop_conflict_or_starts_headless() {
    let s = Session::new();
    let out = cmd(&s.name, &s.root).env("SSH_CLIENT", "10.0.0.1 50000 22").args(["ls"]).output().unwrap();
    if out.status.success() {
        assert!(s.json(&["server", "status"])["pid"].is_number());
    } else {
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert!(error["error"]["message"].as_str().unwrap().contains("desktop session"), "{error}");
        assert!(error["error"]["hint"].as_str().unwrap().contains("open Hyper-0x on that Windows machine"), "{error}");
        assert_ne!(s.out(&["server", "status"]).0, 0, "refused startup left a core");
    }
}

#[test]
fn explicit_start_is_allowed_even_from_an_ssh_client() {
    let s = Session::new();
    // SSH_CLIENT triggers startup policy without the distinct kill-on-close job guard.
    let out = cmd(&s.name, &s.root).env("SSH_CLIENT", "10.0.0.1 50000 22").args(["server", "start"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn registry_changes_after_start_are_seen_by_each_new_terminal() {
    struct Setting(String);
    impl Setting {
        fn set(&self, value: Option<&str>) {
            let script = match value {
                Some(value) => format!(
                    "$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); $k.SetValue('{}', '{}', [Microsoft.Win32.RegistryValueKind]::ExpandString); $k.Close()",
                    self.0, value
                ),
                None => format!(
                    "$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); $k.DeleteValue('{}', $false); $k.Close()",
                    self.0
                ),
            };
            assert!(Command::new("powershell").args(["-NoProfile", "-Command", &script]).status().unwrap().success());
        }
    }
    impl Drop for Setting {
        fn drop(&mut self) {
            self.set(None);
        }
    }
    let s = Session::new();
    let setting = Setting(format!("H0X_CORE_ENV_{}", s.name.replace('-', "_")));
    s.json(&["server", "start"]);
    for value in ["first", "second"] {
        setting.set(Some(&format!("%SystemRoot%\\{value}")));
        let (code, output) = s.out(&["run", "--timeout", "20", "cmd", "/c", &format!("echo %{}%", setting.0)]);
        assert_eq!(code, 0, "{output}");
        assert!(output.contains(&format!("{}\\{value}", std::env::var("SystemRoot").unwrap())), "{output}");
        assert!(!output.contains("%SystemRoot%"), "REG_EXPAND_SZ was not expanded: {output}");
    }
}

#[test]
fn a_core_that_would_die_at_ssh_logout_is_refused_not_started() {
    // Cargo's job kills on close and won't let h0x-core leave, like some ssh
    // sessions: there, logging out would end every terminal.
    let s = Session::new();
    let out = cmd(&s.name, &s.root).env("SSH_CONNECTION", "10.0.0.1 50000 10.0.0.2 22").args(["ls"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0));
    assert!(err.contains("log out") || err.contains("desktop session"), "{err}");
}

#[test]
fn run_waits_and_returns_the_output_and_exit_code() {
    let s = Session::new();
    let (code, out) = s.out(&["run", "--timeout", "20", "cmd", "/c", "echo hello & exit 3"]);
    assert!(out.contains("hello"), "{out}");
    assert_eq!(code, 3, "{out}");
}

#[test]
fn a_waited_rm_run_returns_the_output_and_exit_code_and_is_gone() {
    let s = Session::new();
    for (line, code, shown) in [("echo hello & exit 3", 3, "hello"), ("exit 0", 0, "")] {
        let plain = s.out(&["run", "--timeout", "20", "cmd", "/c", line]);
        let rm = s.out(&["run", "--rm", "--timeout", "20", "cmd", "/c", line]);
        assert_eq!((rm.0, plain.0), (code, code), "{rm:?} {plain:?}");
        assert!(rm.1.contains(shown) && plain.1.contains(shown), "{rm:?} {plain:?}");
    }
    let all = s.json(&["ls", "--all"]);
    assert_eq!(all["terminals"].as_array().unwrap().len(), 2, "only the two without --rm: {all}");
}

#[test]
fn exec_returns_exact_bytes_and_ends_what_it_started_at_its_timeout() {
    let s = Session::new();
    let out = cmd(&s.name, &s.root).args(["exec", "echo a\tb& exit 3"]).output().unwrap();
    assert_eq!((out.stdout.as_slice(), out.status.code()), (&b"a\tb\r\n"[..], Some(3)), "cmd's line, tab kept");

    let pid_file = s.root.join("exec-pid.txt");
    let child =
        s.file("exec.ps1", &format!("$PID | Out-File -Encoding ascii '{}'; Start-Sleep 60", pid_file.display()));
    let (code, _) = s.out(&["exec", "--timeout", "5", "cmd", "/c", &format!("powershell -NoProfile -File {child}")]);
    assert_eq!(code, 124);
    let pid: u64 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    wait_until("grandchild gone", || !alive(pid));
}

#[test]
fn a_shell_line_runs_in_cmd_quotes_and_all_and_no_program_is_powershell() {
    let s = Session::new();
    let (code, out) = s.out(&["run", "--timeout", "20", "echo \"hi  there\" & exit 3"]);
    assert!(out.contains("\"hi  there\""), "{out}");
    assert_eq!(code, 3, "{out}");
    let out = cmd(&s.name, &s.root).args(["exec", "echo \"a  b\""]).output().unwrap();
    assert_eq!(out.stdout, b"\"a  b\"\r\n");
    let out = cmd(&s.name, &s.root).args(["exec", r"echo %OS% a^^b C:\dir\"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Windows_NT a^b C:\\dir\\\r\n", "cmd's own rules");

    let mut conn = cmd(&s.name, &s.root)
        .arg("connect")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (mut input, output) = (conn.stdin.take().unwrap(), conn.stdout.take().unwrap());
    std::io::Write::write_all(
        &mut input,
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"terminal.run\",\"params\":{}}\n",
    )
    .unwrap();
    let mut reply = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(output), &mut reply).unwrap();
    drop(input);
    let _ = conn.wait();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    let shell = reply["result"]["argv"][0].as_str().unwrap_or_default().to_string();
    assert!(shell == "pwsh.exe" || shell == "powershell.exe", "{reply}");
}

#[test]
fn an_empty_file_write_is_refused_unless_asked_for() {
    let s = Session::new();
    let kept = s.file("kept file.txt", "old");
    let new = s.root.join("made").join("new.txt").display().to_string();
    // `out` pipes nothing in.
    for path in [&kept, &new] {
        assert_eq!(s.out(&["file", "write", path]).0, 2, "{path}");
    }
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "old");
    assert!(!s.root.join("made").exists());
    for path in [&kept, &new] {
        assert_eq!(s.out(&["file", "write", "--allow-empty", path]).0, 0, "{path}");
        assert_eq!(std::fs::read(path).unwrap(), b"", "{path}");
    }
}

#[test]
fn send_types_a_line_into_a_program_waiting_for_one() {
    let s = Session::new();
    let t = s.bg(&["powershell", "-NoProfile", "-Command", "$x = Read-Host 'name'; \"got-$x\""]);
    s.shows(&t, "name");
    s.json(&["send", &t, "bob"]);
    let end = s.json(&["wait", &t, "--timeout", "15"]);
    assert_eq!(end["reason"], "exit", "{end}");
    assert!(s.read(&t).contains("got-bob"));
}

#[test]
fn a_program_reporting_7501_has_a_status_and_send_wait_waits_for_its_turn() {
    let s = Session::new();
    let agent = s.file(
        "agent.ps1",
        r#"$e = [char]27
function report($s) { [Console]::Out.Write("$e]7501;$s$e\"); [Console]::Out.Flush() }
report "state=idle"
while ($true) {
  $line = [Console]::In.ReadLine()
  report "state=working"
  Start-Sleep 1
  [Console]::Out.WriteLine("answer to: $line")
  report "state=done"
}
"#,
    );
    let t = s.bg(&["powershell", "-NoProfile", "-File", &agent]);
    wait_until("idle", || s.json(&["get", &t])["status"]["state"] == "idle");
    let sent = s.json(&["send", &t, "hi", "--wait", "--timeout", "15"]);
    assert_eq!(sent["wait"]["status"], "done", "{sent}");
    assert_eq!(sent["wait"]["turn"], 1, "{sent}");
    assert!(s.read(&t).contains("answer to: hi"));
}

#[test]
fn keep_awake_holds_the_block_only_while_a_program_reports_working() {
    let s = Session::new();
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let go = s.root.join("go.txt");
    let agent = s.file(
        "agent.ps1",
        &format!(
            r#"$e = [char]27
function report($s) {{ [Console]::Out.Write("$e]7501;$s$e\"); [Console]::Out.Flush() }}
report "state=working"
while (-not (Test-Path '{}')) {{ Start-Sleep -Milliseconds 100 }}
report "state=done"
Start-Sleep 60
"#,
            go.display()
        ),
    );
    let awake = |s: &Session| s.json(&["server", "status"])["keep_awake"] == true;
    // Off by default: working holds nothing.
    let t = s.bg(&["powershell", "-NoProfile", "-File", &agent]);
    wait_until("working", || s.json(&["get", &t])["status"]["state"] == "working");
    std::thread::sleep(Duration::from_secs(3));
    assert!(!awake(&s), "the setting is off");
    std::fs::write(&config, "keep_awake = true").unwrap();
    wait_until("held", || awake(&s));
    std::fs::write(&config, "keep_awake = false").unwrap();
    wait_until("released with the setting", || !awake(&s));
    std::fs::write(&config, "keep_awake = true").unwrap();
    wait_until("held again", || awake(&s));
    std::fs::write(&go, "").unwrap();
    wait_until("released when done", || !awake(&s));
}

#[test]
fn keep_awake_holds_until_the_last_of_many_working_programs_is_done() {
    let s = Session::new();
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "keep_awake = true").unwrap();
    let agent = |name: &str| {
        let go = s.root.join(format!("{name}.go"));
        let script = s.file(
            &format!("{name}.ps1"),
            &format!(
                r#"$e = [char]27
function report($s) {{ [Console]::Out.Write("$e]7501;$s$e\"); [Console]::Out.Flush() }}
report "state=working"
while (-not (Test-Path '{}')) {{ Start-Sleep -Milliseconds 100 }}
report "state=done"
Start-Sleep 60
"#,
                go.display()
            ),
        );
        (s.bg(&["powershell", "-NoProfile", "-File", &script]), go)
    };
    let agents: Vec<(String, PathBuf)> = ["a", "b", "c"].into_iter().map(agent).collect();
    let state = |t: &str| s.json(&["get", t])["status"]["state"].clone();
    let awake = || s.json(&["server", "status"])["keep_awake"] == true;
    for (t, _) in &agents {
        wait_until("working", || state(t) == "working");
    }
    wait_until("held", awake);
    // Two of three finish: one working program is enough to keep holding.
    for (t, go) in &agents[..2] {
        std::fs::write(go, "").unwrap();
        wait_until("done", || state(t) == "done");
    }
    std::thread::sleep(Duration::from_secs(5));
    assert!(awake(), "the third program is still working");
    std::fs::write(&agents[2].1, "").unwrap();
    wait_until("released when the last is done", || !awake());
}

#[test]
fn kill_ends_what_the_program_started_too() {
    let s = Session::new();
    let pid_file = s.root.join("pid.txt");
    let child =
        s.file("child.ps1", &format!("$PID | Out-File -Encoding ascii '{}'; Start-Sleep 60", pid_file.display()));
    let t = s.bg(&["cmd", "/c", &format!("powershell -NoProfile -File {child}")]);
    wait_until("grandchild started", || std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty()));
    let pid: u64 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    assert!(alive(pid));
    s.json(&["kill", &t]);
    wait_until("grandchild gone", || !alive(pid));
}

#[test]
fn interrupt_is_ctrl_c_the_program_takes() {
    // Started from a context that ignores Ctrl+C (an ssh session, a detached
    // parent), a program must still get it.
    let s = Session::new();
    let t = s.bg(&["ping", "-t", "127.0.0.1"]);
    s.shows(&t, "Reply from");
    s.json(&["interrupt", &t, "--timeout", "5"]);
    wait_until("ping stopped", || s.json(&["get", &t])["state"] == "finished");
}

#[test]
fn planned_restarts_preserve_the_environment_for_new_terminals() {
    let s = Session::new();
    let exe = installed(&s);
    let started = cmd_at(&exe, &s.name, &s.root)
        .env_remove("NO_COLOR")
        .env_remove("H0X_CORE_UPDATER_ONLY")
        .env("H0X_CORE_SESSION_VALUE", "original")
        .args(["server", "start"])
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    let probe = s.file(
        "environment.ps1",
        r#"Write-Output "ENV:$env:NO_COLOR|$env:H0X_CORE_SESSION_VALUE|$env:H0X_CORE_UPDATER_ONLY""#,
    );
    let new = release(&s.root.join("new"), "new-build");
    for args in [vec!["server", "restart"], vec!["update", "--from", new.to_str().unwrap()]] {
        let before = s.json(&["server", "status"])["pid"].clone();
        let out = cmd_at(&exe, &s.name, &s.root)
            .env("NO_COLOR", "1")
            .env("H0X_CORE_SESSION_VALUE", "updater")
            .env("H0X_CORE_UPDATER_ONLY", "leaked")
            .args(&args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert_ne!(s.json(&["server", "status"])["pid"], before);
        let (code, out) = s.out(&["run", "--timeout", "15", "powershell", "-NoProfile", "-File", &probe]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("ENV:|original|"), "{args:?}: {out}");
        let (directory, prefix) = h0x_core::platform::endpoints(&s.root.join("state").join("h0x-core").join(&s.name));
        let stream = h0x_core::platform::connect(&directory.join(format!("{prefix}{}.sock", s.name))).unwrap();
        let terminal = h0x_core::client::call(
            &stream,
            "terminal.run",
            json!({
                "argv": ["powershell", "-NoProfile", "-File", probe],
                "env": {"NO_COLOR": "1", "H0X_CORE_SESSION_VALUE": "override"},
            }),
        )
        .unwrap();
        s.shows(terminal["address"].as_str().unwrap(), "ENV:1|override|");
    }
    s.json(&["server", "stop"]);
    let out = cmd_at(&exe, &s.name, &s.root)
        .env("NO_COLOR", "1")
        .env("H0X_CORE_SESSION_VALUE", "fresh")
        .args(["server", "start"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, out) = s.out(&["run", "--timeout", "15", "powershell", "-NoProfile", "-File", &probe]);
    assert!(out.contains("ENV:1|fresh|"), "a fresh start uses its caller's environment: {out}");
    let out = cmd_at(&exe, &s.name, &s.root).env_remove("NO_COLOR").args(["server", "restart"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, out) = s.out(&["run", "--timeout", "15", "powershell", "-NoProfile", "-File", &probe]);
    assert!(out.contains("ENV:1|fresh|"), "an intentional NO_COLOR survives restart: {out}");
}

#[test]
fn a_copied_disks_restart_environment_does_not_replace_the_new_machines() {
    let s = Session::new();
    let machine = h0x_core::platform::machine_id().expect("Windows machine ID");
    let state = s.root.join("state/h0x-core").join(&s.name);
    std::fs::create_dir_all(&state).unwrap();
    let snapshot = json!({
        "machine_id": format!("other-{machine}"),
        "boot_id": null,
        "written_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64,
        "vars": [(std::ffi::OsString::from("H0X_CORE_SESSION_VALUE"), std::ffi::OsString::from("copied-machine"))],
    });
    std::fs::write(state.join("restart-env.json"), serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let out =
        cmd(&s.name, &s.root).env("H0X_CORE_SESSION_VALUE", "new-machine").args(["server", "start"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (code, out) = s.out(&["run", "cmd", "/d", "/c", "echo %H0X_CORE_SESSION_VALUE%"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("new-machine"), "{out}");
}

#[test]
fn a_core_started_from_cmd_keeps_its_environment_across_restart() {
    use std::os::windows::process::CommandExt;
    let s = Session::new();
    let mut launcher = Command::new("cmd");
    launcher.current_dir(&s.root);
    for (key, value) in cmd(&s.name, &s.root).get_envs() {
        match value {
            Some(value) => {
                launcher.env(key, value);
            }
            None => {
                launcher.env_remove(key);
            }
        }
    }
    // cd records cmd.exe's hidden =C: working-directory entry for the drive.
    let script = format!("cd /d \"{}\" && \"{BIN}\" server start", s.root.display());
    let out =
        launcher.env("H0X_CORE_SESSION_VALUE", "saved-from-cmd").args(["/d", "/c"]).raw_arg(script).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out =
        cmd(&s.name, &s.root).env("H0X_CORE_SESSION_VALUE", "caller").args(["server", "restart"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (code, out) = s.out(&["run", "cmd", "/d", "/c", "echo %H0X_CORE_SESSION_VALUE%"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("saved-from-cmd"), "{out}");
}

#[test]
fn a_failed_environment_handoff_still_restarts_the_core() {
    let s = Session::new();
    let before = s.json(&["server", "start"])["pid"].clone();
    let blocked = s.root.join("state/h0x-core").join(&s.name).join("restart-env.json");
    std::fs::create_dir(&blocked).unwrap();
    let (code, _) = s.out(&["server", "restart"]);
    assert_eq!(code, 0);
    assert_ne!(s.json(&["server", "status"])["pid"], before);
    std::fs::remove_dir(blocked).unwrap();
}

#[test]
fn restart_and_a_core_crash_keep_terminals_and_stop_leaves_nothing() {
    let s = Session::new();
    let t = s.bg(&["ping", "-n", "120", "127.0.0.1"]);
    let program = s.json(&["get", &t])["pid"].as_u64().unwrap();
    let status = s.json(&["server", "status"]);
    let holder = status["holder"]["pid"].as_u64().unwrap();

    s.json(&["server", "restart"]);
    assert_eq!(s.json(&["get", &t])["state"], "live");

    let core = s.json(&["server", "status"])["pid"].as_u64().unwrap();
    Command::new("taskkill").args(["/F", "/PID", &core.to_string()]).output().unwrap();
    wait_until("core back", || !alive(core) && s.out(&["server", "status"]).0 == 0);
    let after = s.json(&["server", "status"]);
    assert_eq!(after["holder"]["pid"].as_u64(), Some(holder), "same holder: {after}");
    assert_eq!(s.json(&["get", &t])["state"], "live");

    let core = after["pid"].as_u64().unwrap();
    s.json(&["server", "stop"]);
    wait_until("nothing left", || ![program, holder, core].into_iter().any(alive));
}

#[test]
fn what_a_shell_runs_is_in_front_until_it_ends() {
    let s = Session::new();
    let t = s.bg(&["cmd.exe"]);
    let front = || s.json(&["get", &t])["foreground"]["name"].as_str().unwrap_or_default().to_lowercase();
    wait_until("the shell in front", || front() == "cmd.exe");
    s.out(&["send", &t, "ping -n 60 127.0.0.1"]);
    wait_until("ping in front", || front() == "ping.exe");
    let stop = s.json(&["interrupt", &t, "--timeout", "10"]);
    assert_eq!(stop["outcome"], "stopped", "the shell got the terminal back: {stop}");
    wait_until("the shell in front again", || front() == "cmd.exe");
}

#[test]
fn the_folder_a_shell_moves_to_is_seen_and_a_lost_kept_shell_returns_there() {
    let s = Session::new();
    let dir = s.root.join("moved here");
    std::fs::create_dir(&dir).unwrap();
    let dir = dir.display().to_string();
    // TEMP may use an 8.3 name; PowerShell expands it to the same folder's long name.
    let expected = std::fs::canonicalize(&dir).unwrap();
    let cwd =
        |t: &str| std::fs::canonicalize(s.json(&["get", t])["foreground"]["cwd"].as_str().unwrap_or_default()).ok();

    let cmd = s.bg(&["cmd.exe"]);
    s.out(&["send", &cmd, &format!("cd /d \"{dir}\"")]);
    wait_until("cmd's folder", || cwd(&cmd).as_ref() == Some(&expected));

    // PowerShell keeps its location to itself: h0x-core's own shell tells Windows.
    let shell = s.bg(&["--keep"]);
    s.out(&["send", &shell, &format!("Set-Location '{dir}'")]);
    wait_until("PowerShell's folder", || cwd(&shell).as_ref() == Some(&expected));

    let old = s.json(&["get", &shell])["pid"].as_u64().unwrap();
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_u64().unwrap();
    Command::new("taskkill").args(["/F", "/PID", &holder.to_string()]).output().unwrap();
    wait_until("replacement shell", || {
        let r = s.json(&["get", &shell]);
        r["state"] == "live" && r["pid"].as_u64().is_some_and(|p| p != old)
    });
    assert_eq!(std::fs::canonicalize(s.json(&["get", &shell])["cwd"].as_str().unwrap()).unwrap(), expected);
}

#[test]
fn programs_get_the_cores_answers_to_their_questions() {
    let conpty = Path::new(BIN).parent().unwrap().join(r"conpty\conpty.dll");
    assert!(
        conpty.is_file(),
        "Windows' own ConPTY swallows answers: run scripts\\fetch-conpty.ps1 -Dest {}",
        Path::new(BIN).parent().unwrap().display()
    );
    let s = Session::new();
    let query = s.file(
        "query.ps1",
        r#"$e = [char]27
[Console]::Out.Write("$e]7501;?$e\"); [Console]::Out.Flush()
Start-Sleep 2
$got = ""
while ([Console]::KeyAvailable) { $got += [Console]::ReadKey($true).KeyChar }
[Console]::Out.WriteLine("GOT:" + ($got -replace "$e", "ESC"))
"#,
    );
    let (_, out) = s.out(&["run", "--timeout", "20", "powershell", "-NoProfile", "-File", &query]);
    assert!(out.contains("GOT:ESC]7501;?:states="), "{out}");
}

#[test]
fn a_terminal_started_from_inside_a_terminal_has_it_as_parent() {
    let s = Session::new();
    let parent = s.bg(&["powershell", "-NoProfile"]);
    s.shows(&parent, "PS ");
    s.json(&["send", &parent, &format!("& '{BIN}' run --bg --name kid ping -n 30 127.0.0.1")]);
    wait_until("kid started", || s.out(&["get", "kid"]).0 == 0);
    assert_eq!(s.json(&["get", "kid"])["parent"], parent.as_str());
}

#[test]
fn attach_types_into_the_program_and_detaches_on_its_key() {
    // h0x-core attach runs in a ConPTY console of its own, like over ssh.
    let s = Session::new();
    let inner = s.bg(&["cmd"]);
    s.shows(&inner, ">");
    let outer = s.bg(&[BIN, "attach", &inner]);
    s.shows(&outer, ">");
    s.typed(&outer, "echo typed-through");
    wait_until("inner ran it", || s.read(&inner).lines().any(|l| l.trim() == "typed-through"));
    s.out(&["keys", &outer, "ctrl+\\"]);
    wait_until("attach ended", || s.json(&["get", &outer])["state"] == "finished");
    assert!(s.read(&outer).contains("detached"), "{}", s.read(&outer));
    let screen = s.read(&inner);
    assert!(!screen.contains("[6;") && !screen.contains("^["), "a reply reached the program: {screen}");
    assert_eq!(s.json(&["get", &inner])["state"], "live");
}

#[test]
fn configured_shell_uses_argv_and_is_read_live_for_new_and_recovered_terminals() {
    let s = Session::new();
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let exe = s.root.join("shell with spaces.exe");
    std::fs::copy(std::env::var("COMSPEC").unwrap(), &exe).unwrap();
    let set_shell = |marker: &str| {
        let argv = serde_json::json!([exe, "/d", "/k", format!("echo {marker}")]);
        std::fs::write(&config, format!("shell = {argv}\n")).unwrap();
    };
    s.json(&["server", "start"]);
    set_shell("configured-first");
    let t = s.bg(&["--keep"]);
    s.shows(&t, "configured-first");
    let explicit = s.bg(&["cmd.exe", "/d", "/k", "echo explicit-program"]);
    s.shows(&explicit, "explicit-program");
    assert!(!s.read(&explicit).contains("configured-first"));
    let old = s.json(&["get", &t])["pid"].as_u64().unwrap();
    set_shell("configured-recovery");
    s.json(&["server", "stop"]);
    wait_until("configured shell restored", || s.json(&["get", &t])["pid"].as_u64().is_some_and(|p| p != old));
    s.shows(&t, "configured-recovery");
    let pid = s.json(&["get", &t])["pid"].as_u64().unwrap();
    let holder = s.json(&["server", "status"])["holder"]["pid"].as_u64().unwrap();
    Command::new("taskkill").args(["/F", "/PID", &holder.to_string()]).output().unwrap();
    wait_until("configured keep replacement", || s.json(&["get", &t])["pid"].as_u64().is_some_and(|p| p != pid));
    s.shows(&t, "configured-recovery");
    for (value, kind) in [("[]", "config"), (r#"["h0x-core-missing-shell-24"]"#, "spawn_failed")] {
        std::fs::write(&config, format!("shell = {value}\n")).unwrap();
        let out = cmd(&s.name, &s.root).args(["run", "--bg"]).output().unwrap();
        assert!(!out.status.success());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"]["kind"], kind, "{err}");
    }
}

#[test]
fn a_running_core_sees_machines_added_and_removed_while_it_runs() {
    let rohan = Session::new();
    let s = Session::new();
    // A stand-in for ssh: runs the remote core's `connect` as that session.
    let ssh = s.file(
        "ssh-rohan.cmd",
        &format!(
            "@echo off\r\nset H0X_CORE_SESSION={}\r\nset XDG_STATE_HOME={}\r\nset XDG_CONFIG_HOME={}\r\n\"{BIN}\" connect\r\n",
            rohan.name,
            rohan.root.join("state").display(),
            rohan.root.join("config").display()
        ),
    );
    let run = |args: &[&str]| cmd(&s.name, &s.root).env("H0X_CORE_SSH", &ssh).args(args).output().unwrap();
    let names = || -> Vec<String> {
        let out = run(&["--json", "machine", "ls"]);
        let list: Value = serde_json::from_slice(&out.stdout).unwrap();
        list["machines"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap().to_string()).collect()
    };
    assert!(run(&["server", "start"]).status.success());
    let added = run(&["--json", "machine", "add", "rohan", "--name", "vps"]);
    assert!(added.status.success(), "{}", String::from_utf8_lossy(&added.stderr));
    assert_eq!(names(), ["vps"], "the running core lists what it just added");
    let again = run(&["--json", "machine", "add", "rohan", "--name", "vps"]);
    assert!(!again.status.success(), "a second add is refused");
    // `bridge web --via vps` reads the same registry from the state folder.
    let state = s.root.join("state").join("h0x-core").join(&s.name);
    let paths =
        h0x_core::paths::Paths { socket: PathBuf::new(), holder_socket: PathBuf::new(), config: PathBuf::new(), state };
    let found = h0x_core::bridge::web::vps::plan(&paths, "vps", "h0x.example.com", 8377);
    assert_eq!(found.unwrap().target, "rohan");
    let gone = run(&["--json", "machine", "rm", "vps"]);
    assert!(gone.status.success(), "{}", String::from_utf8_lossy(&gone.stderr));
    assert!(names().is_empty());
    let back = run(&["--json", "machine", "add", "rohan", "--name", "vps"]);
    assert!(back.status.success(), "{}", String::from_utf8_lossy(&back.stderr));
    assert_eq!(names(), ["vps"]);
}

#[test]
fn a_computer_is_encrypted_with_one_key_over_restarts_and_refused_with_another() {
    let rohan = Session::new();
    let s = Session::new();
    let ssh = s.file(
        "ssh-rohan.cmd",
        &format!(
            "@echo off\r\nset H0X_CORE_SESSION={}\r\nset XDG_STATE_HOME={}\r\nset XDG_CONFIG_HOME={}\r\n\"{BIN}\" connect\r\n",
            rohan.name,
            rohan.root.join("state").display(),
            rohan.root.join("config").display()
        ),
    );
    let started = cmd(&s.name, &s.root)
        .env("H0X_CORE_SSH", &ssh)
        .env("H0X_CORE_RECONNECT_MS", "200")
        .args(["server", "start"])
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    let machine = || s.json(&["--json", "machine", "ls"])["machines"][0].clone();
    let connected = || wait_until("connected", || machine()["encryption"] == "quantum-safe");
    let key = s.json(&["--json", "machine", "add", "rohan", "--name", "vps"])["line_key"].clone();
    assert!(key.is_string(), "{key}");
    connected();

    let t = s.bg(&["--on", "vps", "cmd"]);
    let pid = s.json(&["get", &t])["pid"].clone();
    let content = "sent over the line\r\n".repeat(5000);
    let file = s.file("sent é.txt", &content);
    let put = s.json(&["put", &t, &file]);
    assert_eq!(std::fs::read_to_string(put["path"].as_str().unwrap()).unwrap(), content);

    rohan.json(&["server", "restart"]);
    // The old line may still look open here: only the next one takes this.
    wait_until("typed there again", || s.out(&["send", &t, "set /a 1234*1000"]).0 == 0);
    s.shows(&t, "1234000");
    connected();
    assert_eq!((&s.json(&["get", &t])["pid"], &machine()["line_key"]), (&pid, &key), "the same program and key");

    std::fs::remove_file(rohan.root.join("state").join("h0x-core").join(&rohan.name).join("line.key")).unwrap();
    rohan.json(&["server", "restart"]);
    wait_until("refused", || machine()["why"].as_str().is_some_and(|why| why.contains("another key")));
    let m = machine();
    assert_eq!((&m["state"], &m["line_key"], m.get("encryption")), (&json!("unreachable"), &key, None), "{m}");
    let why = m["why"].as_str().unwrap();
    assert!(why.contains("`h0x-core machine rm vps`, then `h0x-core machine add rohan --name vps`"), "{why}");
    s.json(&["--json", "machine", "rm", "vps"]);
    let new_key = s.json(&["--json", "machine", "add", "rohan", "--name", "vps"])["line_key"].clone();
    assert!(new_key.is_string() && new_key != key, "{new_key}");
    connected();
}

/// `opencode` as npm installs it, a `.cmd` found by its bare name, gets the task and a config it can read.
#[test]
fn opencode_through_its_cmd_file_gets_the_task_and_the_sessions_text() {
    let s = Session::new();
    s.file(
        "opencode.cmd",
        "@echo off\r\n>\"%~dp0args\" echo %~1 [%~2]\r\n>\"%~dp0config\" set OPENCODE_CONFIG_CONTENT\r\n\
         >\"%~dp0done\" echo x\r\nping -n 60 127.0.0.1 >nul\r\n",
    );
    let path = format!("{};{}", s.root.display(), std::env::var("PATH").unwrap());
    // PATH in the request: the core takes its own from the registry.
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "terminal.run",
        "params": {"argv": ["opencode", "fix the typo"], "env": {"PATH": path}}});
    let out = connect_once(&s, std::process::Stdio::piped(), Some(&format!("{request}\n")));
    assert!(out.contains("\"result\""), "{out}");
    wait_until("opencode", || s.root.join("done").exists());
    let read = |name: &str| std::fs::read_to_string(s.root.join(name)).unwrap();
    assert_eq!(read("args").trim(), "--prompt [fix the typo]");
    let config = read("config");
    let config: Value = serde_json::from_str(config.trim().split_once('=').unwrap().1).unwrap();
    let file = PathBuf::from(config["instructions"][0].as_str().unwrap());
    assert!(file.is_absolute() && file.starts_with(&s.root), "{file:?}");
    assert_eq!(std::fs::read_to_string(file).unwrap(), h0x_core::session_hook::SESSIONS_HINT);
}

/// PowerShell as core starts it, with an agent that ends in it: a child's report is never run as a command.
/// A child started while the agent was there is asked for that report, through a `.cmd` file unharmed.
#[test]
fn a_childs_report_reaches_the_parents_agent_but_never_its_powershell_prompt() {
    let s = Session::new();
    let agent = s.file(
        "agent.ps1",
        r#"$e = [char]27
[Console]::Out.Write("$e]7501;state=idle$e\"); [Console]::Out.WriteLine("ready:$args"); [Console]::Out.Flush()
while ($true) {
  $line = [Console]::In.ReadLine()
  [Console]::Out.WriteLine("got:$line")
  if ($line -eq "leave") { exit }
}
"#,
    );
    s.file(
        "opencode.cmd",
        "@echo off\r\n>\"%~dp0args\" echo %~1 [%~2]\r\n>\"%~dp0done\" echo x\r\nping -n 180 127.0.0.1 >nul\r\n",
    );
    // Sends wait this long for a turn to start; this agent reports none.
    cmd(&s.name, &s.root).env("H0X_CORE_STARTED_MS", "1000").args(["server", "start"]).output().unwrap();
    let parent = s.bg(&["--keep"]);
    let shell_in_front = || {
        let t = s.json(&["get", &parent]);
        t["pid"].is_u64() && t["foreground"]["pid"] == t["pid"]
    };
    // `reported` stays from the agent before: `run` tells this one's own report.
    let agent_starts = |run: &str| {
        s.json(&["send", &parent, &format!("powershell -NoProfile -File '{agent}' {run}")]);
        wait_until("the agent in front", || {
            let t = s.json(&["get", &parent]);
            let argv = t["foreground"]["argv"].as_array().cloned().unwrap_or_default();
            t["reported"] == true && argv.iter().any(|a| a.as_str().is_some_and(|a| a.ends_with("agent.ps1")))
        });
        s.shows(&parent, &format!("ready:{run}"));
    };
    wait_until("the shell in front", shell_in_front);
    s.shows(&parent, "PS ");
    agent_starts("first");

    let path = format!("{};{}", s.root.display(), std::env::var("PATH").unwrap());
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "terminal.run",
        "params": {"argv": ["opencode", "fix the typo"], "env": {"PATH": path}, "caller": parent}});
    let out = connect_once(&s, std::process::Stdio::piped(), Some(&format!("{request}\n")));
    let reply: Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out}"));
    let child = reply["result"]["address"].as_str().unwrap_or_else(|| panic!("{out}")).to_string();
    wait_until("opencode", || s.root.join("done").exists());
    assert_eq!(
        std::fs::read_to_string(s.root.join("args")).unwrap().trim(),
        format!(
            "--prompt [fix the typo When done or stuck, send one report with h0x-core send {parent} 'MESSAGE'. \
             Its first line is DONE: or BLOCKED: plus one sentence. Then short lines: files, commit or branch, \
             checks run and results, what is open or needed to go on. Put long text in a file and send its path.]"
        )
    );

    let send = |text: &str, force: bool| {
        let mut send = cmd(&s.name, &s.root);
        send.env("H0X_TERMINAL_ID", &child).arg("send").args(force.then_some("--force")).args([parent.as_str(), text]);
        let out = send.output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let sent = send("hello", false);
    assert!(sent.0, "{}", sent.1);
    s.shows(&parent, "got:hello");
    s.json(&["send", &parent, "leave"]);
    wait_until("the shell in front again", shell_in_front);

    let creates = |name: &str| format!("New-Item '{}'", s.root.join(name).display());
    let (typed, error) = send(&creates("refused"), false);
    assert!(!typed && error.contains("at_shell"), "{error}");
    assert_eq!(s.json(&["get", &child])["last_report"]["text"], creates("refused"));
    // The shell runs its lines in order: this one after anything typed before it.
    let sent = send(&creates("forced"), true);
    assert!(sent.0, "{}", sent.1);
    wait_until("the forced line", || s.root.join("forced").exists());
    assert!(!s.root.join("refused").exists(), "{}", s.read(&parent));

    agent_starts("second");
    let sent = send("once more", false);
    assert!(sent.0, "{}", sent.1);
    s.shows(&parent, "got:once more");
}

#[test]
fn a_killed_wait_leaves_the_childs_news_for_the_next_wait_and_its_exit_for_a_note() {
    let s = Session::new();
    let agent = s.file(
        "parent.ps1",
        r#"$e = [char]27
[Console]::Out.Write("$e]7501;state=idle$e\"); [Console]::Out.Flush()
while ($true) { $line = [Console]::In.ReadLine(); [Console]::Out.WriteLine("got:$line") }
"#,
    );
    let child = s.file(
        "child.ps1",
        r#"$e = [char]27
function report($s) { [Console]::Out.Write("$e]7501;state=$s$e\"); [Console]::Out.Flush() }
function await($name) { while (!(Test-Path (Join-Path $PSScriptRoot $name))) { Start-Sleep -Milliseconds 20 } }
report working; await a; report done; await b; report working; await c; exit 5
"#,
    );
    let p = s.bg(&["powershell", "-NoProfile", "-File", &agent]);
    let kid = s.bg(&["--parent", &p, "powershell", "-NoProfile", "-File", &child]);
    let state = |word: &str| wait_until(word, || s.json(&["get", &kid])["status"]["state"] == word);
    let wait = |args: &[&str]| {
        let mut wait = cmd(&s.name, &s.root);
        wait.env("H0X_TERMINAL_ID", &p).arg("wait").args(args).args(["--timeout", "20"]);
        wait
    };
    // Nothing outside the core shows a wait, or that it noticed its caller is gone.
    let kill_a_wait = |args: &[&str]| {
        let mut wait = wait(args);
        let mut wait = wait.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(wait.try_wait().unwrap().is_none(), "{args:?}: it must still wait");
        wait.kill().unwrap();
        wait.wait().unwrap();
        std::thread::sleep(Duration::from_millis(500));
    };
    wait_until("the parent reports", || s.json(&["get", &p])["reported"] == true);
    state("working");
    kill_a_wait(&["--children", "any"]);
    s.file("a", "");
    state("done");
    let next: Value = serde_json::from_slice(&wait(&["--children", "any"]).output().unwrap().stdout).unwrap();
    let told: Vec<&Value> = next["children"].as_array().unwrap().iter().map(|c| &c["terminal"]).collect();
    assert_eq!(json!(told), json!([kid]), "{next}");

    s.file("b", "");
    state("working");
    kill_a_wait(&[&kid]);
    s.file("c", "");
    s.shows(&p, &format!("got:<h0x>{kid} exited (exit 5)"));
}

#[test]
fn an_update_by_force_alone_never_takes_an_older_release() {
    let s = Session::new();
    // In a folder of its own: never the build under test.
    let exe = s.root.join(r"my bin\h0x-core.exe");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::copy(BIN, &exe).unwrap();
    let list = json!({"version": "0.0.1", "generation": h0x_core::api::GENERATION, "targets": {}});
    std::fs::create_dir_all(s.root.join("latest/download")).unwrap();
    std::fs::write(s.root.join("latest/download/latest.json"), list.to_string()).unwrap();
    let site = format!("file:///{}", s.root.display().to_string().replace('\\', "/"));
    let update = |args: &[&str]| {
        let mut cmd = cmd_at(&exe, &s.name, &s.root);
        cmd.env("H0X_CORE_RELEASES_URL", &site).args(["--json", "update"]).args(args).output().unwrap()
    };
    let out = update(&["--force"]);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    let e: Value = serde_json::from_str(said.lines().last().unwrap_or("")).unwrap_or_else(|_| panic!("{said}"));
    assert_eq!(e["error"]["kind"], "refused", "{e}");
    assert!(e["error"]["message"].as_str().unwrap().contains("0.0.1, older than this"), "{e}");
    assert_eq!(std::fs::read_dir(exe.parent().unwrap()).unwrap().count(), 1, "nothing was swapped or left");
    let out = update(&[]);
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["updated"], false);
}

/// One API call; its whole reply.
fn ask(s: &Session, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let out = connect_once(s, std::process::Stdio::piped(), Some(&format!("{request}\n")));
    serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{method}: {e}: {out:?}"))
}

fn sleep(s: &Session, ts: &[&str]) {
    let r = ask(s, "terminal.sleep", json!({"terminals": ts}));
    assert_eq!(r["result"], json!({"slept": ts, "left": []}), "{r}");
}

fn wake(s: &Session, t: &str) -> u64 {
    let r = ask(s, "terminal.wake", json!({"terminal": t}));
    assert!(r["result"].get("asleep").is_none(), "{r}");
    r["result"]["pid"].as_u64().unwrap_or_else(|| panic!("{r}"))
}

fn assert_asleep(s: &Session, t: &str) {
    let r = s.json(&["get", t]);
    let facts = (r["state"].as_str(), r["asleep"].as_bool(), r["reason"].as_str(), r["pid"].is_null());
    assert_eq!(facts, (Some("live"), Some(true), Some("asleep"), true), "{r}");
}

/// The PowerShell in `t` takes a line and runs it: what `script` gave.
fn answers(s: &Session, t: &str, script: &str) -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let out = s.root.join(format!("answer-{}", N.fetch_add(1, Ordering::Relaxed)));
    s.json(&["send", t, &format!("[IO.File]::WriteAllText('{}', [string]({script}))", out.display())]);
    wait_until(&format!("{t} runs {script:?}"), || std::fs::read_to_string(&out).is_ok_and(|a| !a.is_empty()));
    std::fs::read_to_string(out).unwrap()
}

#[test]
fn sleep_ends_a_shell_and_its_child_and_wake_gives_one_in_the_last_folder() {
    let s = Session::new();
    let dir = s.root.join("it's last");
    std::fs::create_dir(&dir).unwrap();
    let expected = std::fs::canonicalize(&dir).unwrap();
    let t = s.bg(&["--keep"]);
    s.json(&["send", &t, &format!("Set-Location '{}'", dir.display().to_string().replace('\'', "''"))]);
    wait_until("the folder is seen", || {
        let cwd = s.json(&["get", &t])["foreground"]["cwd"].as_str().unwrap_or_default().to_string();
        std::fs::canonicalize(cwd).ok().as_ref() == Some(&expected)
    });
    let child: u64 =
        answers(&s, &t, "(Start-Process ping -ArgumentList '-n','120','127.0.0.1' -NoNewWindow -PassThru).Id")
            .parse()
            .unwrap();
    let shell = s.json(&["get", &t])["pid"].as_u64().unwrap();
    assert!(alive(child) && alive(shell));
    let viewer = s.bg(&[BIN, "attach", &t]);
    wait_until("the viewer shows it", || !s.read(&viewer).trim().is_empty());

    sleep(&s, &[&t]);
    assert_asleep(&s, &t);
    wait_until("the shell and its child end", || !alive(child) && !alive(shell));
    wait_until("the viewer ends", || s.json(&["get", &viewer])["state"] == "finished");
    assert!(s.read(&viewer).contains("asleep"), "{}", s.read(&viewer));

    let woke = wake(&s, &t);
    assert_ne!(woke, shell);
    assert_eq!(std::fs::canonicalize(answers(&s, &t, "$PWD.ProviderPath")).unwrap(), expected);
    assert_eq!(wake(&s, &t), woke, "an awake one is left as it is");
}

#[test]
fn a_sleeping_terminal_outlives_its_holder_and_core_while_a_lost_one_recovers() {
    let s = Session::new();
    let sleeper = s.bg(&["--keep"]);
    let lost = s.bg(&["--keep"]);
    let pid = |t: &str| s.json(&["get", t])["pid"].as_u64();
    let old = pid(&lost);
    sleep(&s, &[&sleeper]);
    let status = s.json(&["server", "status"]);
    for pid in [&status["pid"], &status["holder"]["pid"]] {
        Command::new("taskkill").args(["/F", "/PID", &pid.as_u64().unwrap().to_string()]).output().unwrap();
    }
    wait_until("the lost one has a new shell", || pid(&lost).is_some_and(|p| Some(p) != old));
    assert_asleep(&s, &sleeper);
    assert_eq!(answers(&s, &lost, "'recovered'"), "recovered");
    s.json(&["server", "stop"]);
    assert_asleep(&s, &sleeper);
    wake(&s, &sleeper);
    assert_eq!(answers(&s, &sleeper, "'awake'"), "awake");
}

#[test]
fn wakes_at_once_start_one_shell_and_a_sleep_right_after_ends_it() {
    let s = Session::new();
    let t = s.bg(&["cmd.exe"]);
    sleep(&s, &[&t]);
    let pids: Vec<u64> = std::thread::scope(|scope| {
        let wakes: Vec<_> = (0..3).map(|_| scope.spawn(|| wake(&s, &t))).collect();
        wakes.into_iter().map(|w| w.join().unwrap()).collect()
    });
    assert!(pids.iter().all(|p| *p == pids[0]), "{pids:?}");
    sleep(&s, &[&t]);
    assert_asleep(&s, &t);
    wait_until("its shell ends", || !alive(pids[0]));
    let sent = ask(&s, "terminal.send", json!({"terminal": t, "text": "echo hi"}));
    assert_eq!(sent["error"]["data"]["kind"], "asleep", "{sent}");
    assert_eq!(s.json(&["kill", &t])["reason"], "killed");
}

#[test]
fn sleeping_everything_leaves_a_bridge_running_until_it_is_named() {
    let s = Session::new();
    let bridge = s.bg(&["--label", "h0x-bridge=web", "cmd.exe"]);
    let near_miss = s.bg(&["--label", "h0x-bridge2=web", "cmd.exe"]);
    let pid = s.json(&["get", &bridge])["pid"].as_u64().unwrap();
    // The second time only the bridge is awake.
    for (params, slept) in [(json!({}), json!([near_miss])), (json!({"terminals": null}), json!([]))] {
        let r = ask(&s, "terminal.sleep", params);
        assert_eq!(r["result"], json!({"slept": slept, "left": []}), "{r}");
        let r = s.json(&["get", &bridge]);
        assert!(r["asleep"].is_null() && r["pid"] == pid && alive(pid), "{r}");
    }
    assert_asleep(&s, &near_miss);
    sleep(&s, &[&bridge]);
    assert_asleep(&s, &bridge);
}

/// The shell defines `claude` itself and loads no profile: a function wins over every
/// program of that name, so the typed resume line never reaches a real one.
#[test]
fn a_wake_types_the_resume_line_once_and_not_for_an_agent_that_had_ended() {
    const IDS: [&str; 2] = ["123e4567-e89b-42d3-a456-426614174000", "223e4567-e89b-42d3-a456-426614174000"];
    let s = Session::new();
    // cmd under the agent's name: what follows `rem` is only there to be read from its command line.
    std::fs::create_dir(s.root.join("agents")).unwrap();
    let agent = s.root.join(r"agents\claude.exe");
    std::fs::copy(std::env::var("COMSPEC").unwrap(), &agent).unwrap();
    let log = s.root.join("resumed.log");
    let define =
        format!("function claude {{ [IO.File]::AppendAllText('{}', ($args -join ' ') + '|') }}", log.display());
    let config = s.root.join("config/h0x-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let shell = json!(["powershell.exe", "-NoProfile", "-NoExit", "-Command", define]);
    std::fs::write(&config, format!("shell = {shell}\n")).unwrap();

    // A Claude store of its own that holds the conversation: one that was never saved starts fresh.
    let store = s.root.join("claude");
    std::fs::create_dir_all(store.join("projects/p")).unwrap();
    std::fs::write(store.join(format!("projects/p/{}.jsonl", IDS[0])), "{}\n").unwrap();
    let ts = [(); 2].map(|()| {
        let run = json!({"argv": [], "keep": true, "no_parent": true, "env": {"CLAUDE_CONFIG_DIR": store}});
        let started = ask(&s, "terminal.run", run);
        started["result"]["address"].as_str().unwrap_or_else(|| panic!("{started}")).to_string()
    });
    let recorded = |t: &str| {
        let file = s.root.join("state").join("h0x-core").join(&s.name).join("terminals.json");
        let raw = std::fs::read_to_string(file).unwrap_or_default();
        serde_json::from_str::<Value>(&raw).unwrap_or_default()["terminals"][&t[1..]]["agent"]["id"].clone()
    };
    for (t, id) in ts.iter().zip(IDS) {
        s.shows(t, "PS ");
        assert_eq!(answers(&s, t, "(Get-Command claude).CommandType"), "Function");
        s.json(&["send", t, &format!("& '{}' /d /k rem --session-id {id}", agent.display())]);
        wait_until("the agent is recorded", || recorded(t) == id);
    }
    s.json(&["send", &ts[1], "exit"]);
    wait_until("its end is recorded at the prompt", || recorded(&ts[1]).is_null());
    let all = ask(&s, "terminal.sleep", json!({}));
    assert_eq!(all["result"], json!({"slept": ts, "left": []}), "{all}");
    for t in &ts {
        wake(&s, t);
    }
    let resumed = || std::fs::read_to_string(&log).unwrap_or_default();
    wait_until("the resume line runs", || !resumed().is_empty());
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(resumed(), format!("--resume {}|", IDS[0]));
    assert_eq!(answers(&s, &ts[1], "'a-shell'"), "a-shell");
}

/// Another program took core's pipe name while core was gone: the next core moves to a new name
/// and finds what the holder from before still runs, also after one more restart.
#[test]
fn a_core_whose_name_is_taken_moves_off_it_and_finds_its_old_terminals() {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE};
    let s = Session::new();
    // The holder must not bring a core back by itself here.
    let out = cmd(&s.name, &s.root).env("H0X_CORE_HOLDER_GRACE_MS", "300000").args(["server", "start"]).output();
    let core: Value = serde_json::from_slice(&out.unwrap().stdout).unwrap();
    let t = s.bg(&["powershell.exe", "-NoProfile"]);
    s.shows(&t, "PS ");
    let program = s.json(&["get", &t])["pid"].clone();
    let state = s.root.join("state").join("h0x-core");
    let salt = || std::fs::read_to_string(state.join("pipe-salt")).unwrap();
    let before = salt();
    let pid = core["pid"].as_u64().unwrap();
    assert!(Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).output().unwrap().status.success());
    wait_until("the core is gone", || !alive(pid));

    let name = std::fs::read_to_string(state.join(&s.name).join("core.lock")).unwrap();
    assert!(name.contains(&s.name) && name.contains(before.trim()), "{name}");
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let taken = unsafe {
        CreateNamedPipeW(wide.as_ptr(), PIPE_ACCESS_DUPLEX, PIPE_TYPE_BYTE, 1, 512, 512, 0, std::ptr::null())
    };
    assert_ne!(taken as isize, -1);
    let _taken = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(taken as _) };
    let _busy = std::fs::OpenOptions::new().read(true).write(true).open(&name).unwrap();

    for restarted in [false, true] {
        s.json(&["server", if restarted { "restart" } else { "start" }]);
        assert_ne!(salt(), before);
        assert_eq!(std::fs::read_to_string(state.join("pipe-salt.old")).unwrap().trim(), before.trim());
        let found = s.json(&["get", &t]);
        assert_eq!((&found["state"], &found["pid"]), (&json!("live"), &program), "restarted: {restarted}: {found}");
        assert_eq!(answers(&s, &t, "'still here'"), "still here");
    }
}

#[test]
fn a_terminal_that_floods_never_keeps_a_quiet_one_beside_it_waiting() {
    use std::io::{BufRead, BufReader, Write};
    let s = Session::new();
    let quiet = s.bg(&["cmd", "/d", "/q", "/k", "prompt $g"]);
    let script = s.file("flood.cmd", "@echo off\r\nfor /l %%i in (1,0,2) do echo a line that never ends\r\n");
    let flood = s.bg(&["cmd", "/d", "/c", &script]);
    s.shows(&flood, "never ends");
    s.shows(&quiet, ">");
    std::thread::sleep(Duration::from_secs(1)); // the backlog has filled
    // One connection for all: starting the CLI takes longer than the answer.
    let piped = || std::process::Stdio::piped();
    let mut link = cmd(&s.name, &s.root).arg("connect").stdin(piped()).stdout(piped()).spawn().unwrap();
    let (mut requests, replies) = (link.stdin.take().unwrap(), BufReader::new(link.stdout.take().unwrap()));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || replies.lines().map_while(Result::ok).try_for_each(|line| tx.send(line)));
    let mut ask = |method: &str, params: Value| {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        writeln!(requests, "{request}").unwrap();
        let line = rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|e| panic!("{method}: no answer: {e}"));
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let slow = std::env::var_os("H0X_CORE_TEST_SLOW_RUNNER").is_some();
    let at_most = Duration::from_secs(if slow { 5 } else { 1 });
    for n in 0..6 {
        let start = Instant::now();
        let (digit, word) = (n.to_string(), format!("q{n}"));
        let typed = ["e", "c", "h", "o", "space", "q", &digit, "enter"];
        let sent = ask("terminal.keys", json!({"terminal": quiet, "keys": typed}));
        assert!(sent.get("error").is_none(), "{sent}");
        let read = json!({"terminal": quiet});
        // Once as typed, once as the program's answer.
        while ask("terminal.read", read.clone())["result"]["text"].as_str().unwrap().matches(&word).count() < 2 {
            assert!(start.elapsed() < Duration::from_secs(10), "{word} never came");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(start.elapsed() < at_most, "line {n} took {:?} beside a flood", start.elapsed());
    }
    assert_eq!(s.json(&["get", &flood])["state"], "live", "it floods to the end of the test");
    drop(requests);
    let _ = link.kill();
    let _ = link.wait();
}

// ---- RD-2: the end of a terminal asks its programs first ----

/// `<exe> <how> <dir>`: notes its pid in `<dir>/pid` once it is up, and `<dir>/closed` when it is asked
/// to close. `polite` then writes a lot and ends with 7, `deaf` stays, `loud` is deaf and never stops
/// writing, `parent` is polite and left a deaf program without this console behind (in `<dir>/child`).
const STAND_IN: &str = r#"
use std::{io::Write, os::windows::process::CommandExt, path::PathBuf, sync::OnceLock, time::Duration};
static ARGS: OnceLock<(String, PathBuf)> = OnceLock::new();
extern "system" {
    fn SetConsoleCtrlHandler(handler: unsafe extern "system" fn(u32) -> i32, add: i32) -> i32;
}
unsafe extern "system" fn asked(event: u32) -> i32 {
    if event != 2 {
        return 0;
    }
    let (how, dir) = ARGS.get().unwrap();
    std::fs::write(dir.join("closed"), "").unwrap();
    while how == "deaf" || how == "loud" {
        std::thread::sleep(Duration::from_secs(1));
    }
    let mut text: String = (0..2000).map(|n| format!("goodbye {n}\r\n")).collect();
    text += "LAST WORDS\r\n";
    std::io::stdout().write_all(text.as_bytes()).unwrap();
    std::process::exit(7)
}
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (how, dir) = (args[1].clone(), PathBuf::from(&args[2]));
    std::fs::create_dir_all(&dir).unwrap();
    ARGS.set((how.clone(), dir.clone())).unwrap();
    unsafe { SetConsoleCtrlHandler(asked, 1) };
    if how == "parent" {
        let child = dir.join("child");
        let exe = std::env::current_exe().unwrap();
        std::process::Command::new(exe).arg("deaf").arg(&child).creation_flags(8).spawn().unwrap();
        while !child.join("pid").exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    std::fs::write(dir.join("new"), std::process::id().to_string()).unwrap();
    std::fs::rename(dir.join("new"), dir.join("pid")).unwrap();
    while how == "loud" {
        let _ = std::io::stdout().write_all("loud and louder\r\n".repeat(500).as_bytes());
    }
    std::thread::sleep(Duration::from_secs(120));
}
"#;

/// A session whose core has a home of its own, and the stand-in above.
struct Ending {
    s: Session,
    exe: String,
}

impl Ending {
    fn new() -> Ending {
        let s = Session::new();
        let source = s.file("stand_in.rs", STAND_IN);
        let exe = s.root.join("stand in.exe");
        let built = Command::new("rustc").args(["--edition", "2021", "-o"]).arg(&exe).arg(source).output().unwrap();
        assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
        let started = cmd(&s.name, &s.root)
            .args(["server", "start"])
            .env("HOME", &s.root)
            .env("USERPROFILE", &s.root)
            .env("CLAUDE_CONFIG_DIR", s.root.join("claude-home"))
            .output()
            .unwrap();
        assert!(started.status.success(), "{started:?}");
        Ending { s, exe: exe.display().to_string() }
    }

    /// A terminal running the stand-in, up: its address and pid. Its notes are in `name`.
    fn start(&self, how: &str, name: &str) -> (String, u64) {
        let t = self.s.bg(&[&self.exe, how, self.s.root.join(name).to_str().unwrap()]);
        (t, self.pid(name))
    }

    fn pid(&self, name: &str) -> u64 {
        let file = self.s.root.join(name).join("pid");
        wait_until(&format!("{name} is up"), || file.exists());
        std::fs::read_to_string(file).unwrap().parse().unwrap()
    }

    fn asked(&self, name: &str) -> bool {
        self.s.root.join(name).join("closed").exists()
    }

    fn killing(&self, t: &str) -> std::process::Child {
        let mut kill = cmd(&self.s.name, &self.s.root);
        kill.args(["kill", t]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        kill.spawn().unwrap()
    }
}

/// Windows itself ends a program 5 s after it was asked: sooner was our doing.
const OURS: Duration = Duration::from_millis(4_500);

fn killed(kill: std::process::Child) {
    let out = kill.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let record: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((&record["state"], &record["reason"]), (&json!("finished"), &json!("killed")), "{record}");
}

#[test]
fn a_kill_asks_the_program_and_keeps_all_its_last_output() {
    let e = Ending::new();
    let (t, pid) = e.start("polite", "polite");
    killed(e.killing(&t));
    assert!(e.asked("polite") && !alive(pid));
    let text = e.s.out(&["read", &t, "--lines", "3000"]).1;
    assert!(text.contains("LAST WORDS"), "{text}");
    assert!(text.contains("goodbye 1000") && text.contains("goodbye 1999"), "{text}");
}

#[test]
fn programs_deaf_to_the_close_are_gone_in_time_while_other_terminals_answer() {
    let e = Ending::new();
    let other = e.s.bg(&["cmd", "/q"]);
    e.s.shows(&other, ">");
    let (deaf, deaf_pid) = e.start("deaf", "deaf");
    let (loud, loud_pid) = e.start("loud", "loud");
    let start = Instant::now();
    let mut kills = vec![e.killing(&deaf), e.killing(&loud)];
    wait_until("both are asked", || e.asked("deaf") && e.asked("loud"));
    e.s.json(&["send", &other, "echo still %OS% here"]);
    e.s.shows(&other, "still Windows_NT here");
    kills.drain(..).for_each(killed);
    let took = start.elapsed();
    assert!(took < OURS, "{took:?}");
    wait_until("both are gone", || !alive(deaf_pid) && !alive(loud_pid));
    assert_eq!(e.s.json(&["get", &other])["state"], "live");
}

#[test]
fn two_kills_at_once_and_a_kill_right_after_the_start_end_as_one() {
    let e = Ending::new();
    for how in ["polite", "deaf"] {
        let (t, pid) = e.start(how, how);
        let kills = [e.killing(&t), e.killing(&t)];
        kills.into_iter().for_each(killed);
        assert!(!alive(pid), "{how}");
    }
    for n in 0..3 {
        let t = e.s.bg(&[&e.exe, "deaf", e.s.root.join(format!("new-{n}")).to_str().unwrap()]);
        let pid = e.s.json(&["get", &t])["pid"].as_u64().unwrap();
        killed(e.killing(&t));
        assert!(!alive(pid), "{n}");
    }
}

/// The program goes when asked; what it left behind without the console hears nothing of it.
#[test]
fn what_a_program_that_ended_by_itself_left_behind_is_gone_too() {
    let e = Ending::new();
    let (t, pid) = e.start("parent", "parent");
    let child = e.pid("parent/child");
    killed(e.killing(&t));
    assert!(!alive(pid));
    wait_until("the one left behind is gone", || !alive(child));
    assert!(!e.asked("parent/child"));
}

#[test]
fn sleep_and_server_stop_ask_first_and_leave_nothing() {
    let e = Ending::new();
    let (polite, polite_pid) = e.start("polite", "polite");
    let (deaf, deaf_pid) = e.start("deaf", "deaf");
    sleep(&e.s, &[&polite, &deaf]);
    for t in [&polite, &deaf] {
        assert_asleep(&e.s, t);
    }
    assert!(e.asked("polite") && e.asked("deaf"));
    wait_until("both are gone", || !alive(polite_pid) && !alive(deaf_pid));
    let shell = wake(&e.s, &polite);
    assert_eq!(answers(&e.s, &polite, "'awake'"), "awake");

    let (_, last) = e.start("polite", "last");
    let (_, stubborn) = e.start("deaf", "stubborn");
    let (_, parent) = e.start("parent", "parent");
    let child = e.pid("parent/child");
    e.s.json(&["server", "stop"]);
    assert!(e.asked("last") && e.asked("stubborn") && e.asked("parent"));
    wait_until("nothing left", || ![shell, last, stubborn, parent, child].into_iter().any(alive));
}
