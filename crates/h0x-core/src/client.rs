//! Talking to the core from a short-lived process: connect, autostart, one call.

use crate::paths::Paths;
use crate::platform::{self, Stream};
use crate::rpc::RpcError;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::process::Command;
use std::time::{Duration, Instant};

static EXE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Remembers our binary's path at startup. After an update swaps the file,
/// asking the OS again would name the deleted old binary.
pub fn remember_exe() {
    if let Ok(exe) = std::env::current_exe() {
        // Started through a shim folder's link (macOS keeps the link's path): the real file is ours.
        let real = exe.canonicalize().ok().filter(|_| crate::shim::shimmed(&exe));
        let _ = EXE.set(real.unwrap_or(exe));
    }
    build_id();
}

/// This core's own executable, as remembered at startup.
pub(crate) fn own_exe() -> Option<std::path::PathBuf> {
    EXE.get().cloned().or_else(|| std::env::current_exe().ok())
}

/// The package manager this h0x-core came from, or "system package manager" as a
/// compatibility marker when its folder isn't writable. None for a replaceable install.
pub fn installed_by() -> Option<&'static str> {
    let exe = EXE.get().cloned().or_else(|| std::env::current_exe().ok())?;
    let path = exe.canonicalize().unwrap_or(exe);
    manager_of(&path.to_string_lossy()).or_else(|| (!platform::can_replace(&path)).then_some("system package manager"))
}

fn manager_of(path: &str) -> Option<&'static str> {
    [("/Cellar/", "homebrew"), ("/nix/store/", "nix"), ("/mise/installs/", "mise")]
        .into_iter()
        .find(|(mark, _)| path.contains(mark))
        .map(|(_, manager)| manager)
}

#[cfg(test)]
#[test]
fn the_package_manager_is_read_from_the_path() {
    assert_eq!(manager_of("/opt/homebrew/Cellar/h0x-core/0.2.0/bin/h0x-core"), Some("homebrew"));
    assert_eq!(manager_of("/nix/store/abc-h0x-core/bin/h0x-core"), Some("nix"));
    assert_eq!(manager_of("/home/me/.local/share/mise/installs/h0x-core/0.2.0/h0x-core"), Some("mise"));
    assert_eq!(manager_of("/home/me/.local/bin/h0x-core"), None);
}

/// Which build this process runs: the linker's build id, so a copy of the same
/// bytes is the same build (a lazy filesystem swaps in such a copy under a
/// running core). Elsewhere, or without one: same file, same build. Taken at
/// startup, so an update that swaps the file later doesn't change it.
pub fn build_id() -> String {
    static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BUILD
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            if let Some(id) = running_build_id() {
                return format!("elf:{id}");
            }
            let exe = EXE.get().cloned().or_else(|| std::env::current_exe().ok());
            exe.and_then(|e| std::fs::metadata(e).ok()).map(|m| platform::file_identity(&m)).unwrap_or_default()
        })
        .clone()
}

fn unavailable(message: String) -> RpcError {
    RpcError::new("unavailable", message, "check the core log in the state directory")
}

pub fn connect_existing(paths: &Paths) -> Option<Stream> {
    platform::connect(&paths.socket).ok()
}

/// Connects to this session's core, starting it if nobody is listening.
pub fn connect_or_start(paths: &Paths) -> Result<Stream, RpcError> {
    connect_starting(paths, false)
}

pub fn connect_or_start_explicit(paths: &Paths) -> Result<Stream, RpcError> {
    connect_starting(paths, true)
}

fn connect_starting(paths: &Paths, explicit: bool) -> Result<Stream, RpcError> {
    match platform::connect(&paths.socket) {
        Ok(stream) => return Ok(stream),
        Err(e) => {
            // Another account holding the name looks like this too: with no core
            // of ours running, one is started and moves off it.
            if let Some(error) = platform::connect_error(&e, false)
                && core_runs(paths)
            {
                return Err(error);
            }
        }
    }
    if let Some(err) = listening_elsewhere(paths) {
        return Err(err);
    }
    platform::may_autostart(explicit)?;
    paths.create_dirs().map_err(|e| unavailable(format!("cannot start core: {e}")))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.state.join("core.lock"))
        .map_err(|e| unavailable(format!("cannot open core lock: {e}")))?;
    let waited = Instant::now();
    loop {
        if let Ok(stream) = platform::connect(&paths.socket) {
            return Ok(stream);
        }
        // A closing connection does not mean serve has released its lock yet.
        // Starting its replacement early would make that process exit immediately.
        if platform::try_lock(&lock) {
            break;
        }
        if waited.elapsed() > START_WAIT {
            return Err(unavailable(format!("core did not stop or start within {} s", START_WAIT.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(lock);
    let log = paths.state.join("core.log");
    let logged = std::fs::metadata(&log).map_or(0, |m| m.len());
    spawn_core(paths)?;
    // The new core makes the pipe salt as it starts: name its socket again each try.
    let start = Instant::now();
    loop {
        let socket = Paths::from_env().map_or_else(|_| paths.socket.clone(), |p| p.socket);
        if let Ok(stream) = platform::connect(&socket) {
            return Ok(stream);
        }
        if start.elapsed() > START_WAIT {
            return Err(unavailable(start_timeout(&log, logged)));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Why a core didn't answer, as far as its log tells: the last line written
/// after the log was `logged` bytes long.
fn start_timeout(log: &std::path::Path, logged: u64) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(log)?;
        let from = file.metadata()?.len().saturating_sub(4096).max(logged);
        file.seek(SeekFrom::Start(from))?;
        let mut new = Vec::new();
        file.take(4096).read_to_end(&mut new)?;
        Ok(new)
    };
    let new = read().unwrap_or_default();
    let line = String::from_utf8_lossy(&new)
        .lines()
        .rev()
        .filter(|l| !l.starts_with("note: run with `RUST_BACKTRACE=1`"))
        .map(|l| {
            // A detached core prints its error as JSON.
            let json = serde_json::from_str::<Value>(l).ok();
            let text = json.as_ref().and_then(|v| v["error"]["message"].as_str()).unwrap_or(l);
            text.chars().filter(|c| !c.is_control()).collect::<String>()
        })
        .find(|l| !l.trim().is_empty());
    // The end of a long line: that is where an error puts its reason.
    let why = line.map_or_else(String::new, |l| {
        let skip = l.chars().count().saturating_sub(300);
        format!(": {}", l.chars().skip(skip).collect::<String>().trim())
    });
    format!("core did not start within {} s{why} (log: {})", START_WAIT.as_secs(), log.display())
}

#[test]
fn a_start_timeout_names_the_reason_in_words() {
    let log = std::env::temp_dir().join(format!("h0x-core-start-log-{}", std::process::id()));
    for written in [
        "{\"error\":{\"hint\":\"\",\"kind\":\"internal\",\"message\":\"broken file\"}}\n",
        "thread 'main' panicked at src/x.rs:1:1:\nbroken file\nnote: run with `RUST_BACKTRACE=1` to see it\n",
    ] {
        std::fs::write(&log, format!("old\n{written}")).unwrap();
        let message = start_timeout(&log, 4);
        assert!(message.contains("15 s: broken file (log: "), "{message}");
    }
    std::fs::remove_file(&log).unwrap();
}

pub fn require_existing(paths: &Paths) -> Result<Stream, RpcError> {
    platform::connect(&paths.socket)
        .map_err(|e| platform::connect_error(&e, true).unwrap_or_else(|| unavailable(e.to_string())))
}

fn core_runs(paths: &Paths) -> bool {
    let lock = std::fs::OpenOptions::new().write(true).open(paths.state.join("core.lock"));
    lock.is_ok_and(|f| !platform::try_lock(&f))
}

/// This session's core runs, but on a socket this env doesn't point at.
fn listening_elsewhere(paths: &Paths) -> Option<RpcError> {
    let actual = std::path::PathBuf::from(std::fs::read_to_string(paths.state.join("core.lock")).ok()?);
    if actual == paths.socket || platform::connect(&actual).is_err() {
        return None;
    }
    Some(RpcError::new(
        "unavailable",
        format!("the core listens at {}, but this shell looks at {}", actual.display(), paths.socket.display()),
        "XDG_RUNTIME_DIR or H0X_CORE_SOCKET differs from where the core started; set H0X_CORE_SOCKET to the first path",
    ))
}

#[cfg(target_os = "linux")]
fn running_build_id() -> Option<String> {
    let mut head = Vec::new();
    std::fs::File::open("/proc/self/exe").ok()?.take(64 << 10).read_to_end(&mut head).ok()?;
    elf_build_id(&head)
}

/// The GNU build-id note of a 64-bit little-endian ELF, from its first bytes.
#[cfg(target_os = "linux")]
fn elf_build_id(elf: &[u8]) -> Option<String> {
    let int = |at: usize, len: usize| {
        let bytes = elf.get(at..at.checked_add(len)?)?;
        Some(bytes.iter().rev().fold(0usize, |n, &b| n << 8 | b as usize))
    };
    if elf.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (table, size) = (int(0x20, 8)?, int(0x36, 2)?);
    (0..int(0x38, 2)?).find_map(|i| {
        let header = table.checked_add(i.checked_mul(size)?)?;
        if int(header, 4)? != 4 {
            return None; // not PT_NOTE
        }
        let mut at = int(header + 8, 8)?;
        let end = at.checked_add(int(header + 0x20, 8)?)?;
        while at.checked_add(12)? <= end {
            let (name, desc, kind) = (int(at, 4)?, int(at + 4, 4)?, int(at + 8, 4)?);
            let desc_at = (at + 12).checked_add(name.next_multiple_of(4))?;
            if kind == 3 && elf.get(at + 12..at + 12 + name)? == b"GNU\0" {
                let id = elf.get(desc_at..desc_at.checked_add(desc)?)?;
                return Some(id.iter().map(|b| format!("{b:02x}")).collect());
            }
            at = desc_at.checked_add(desc.next_multiple_of(4))?;
        }
        None
    })
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn the_build_is_named_by_the_linkers_build_id() {
    let elf = std::fs::read("/proc/self/exe").unwrap();
    let id = elf_build_id(&elf).expect("the linker stamps a build id");
    assert_eq!(build_id(), format!("elf:{id}"));
    let note = elf.windows(16).position(|w| w[12..] == *b"GNU\0" && w[8..12] == [3, 0, 0, 0]).unwrap() + 16;
    assert_eq!(id.len() / 2, elf[note - 12] as usize);
    assert_eq!(&id[..2], format!("{:02x}", elf[note]));
    assert_eq!(elf_build_id(b"#!/bin/sh\n"), None);
}

pub fn spawn_core(paths: &Paths) -> Result<(), RpcError> {
    start_with_retries(|| spawn_detached(paths, &["serve"], "core.log"), std::thread::sleep).map_err(unavailable)
}

/// Waits before each retry of a start that Windows refused for lack of memory.
const START_BACKOFF: [Duration; 3] = [Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(2)];

/// Runs `start`; while it fails with a low-memory exit code, sleeps and tries again.
fn start_with_retries(
    mut start: impl FnMut() -> std::io::Result<()>,
    mut sleep: impl FnMut(Duration),
) -> Result<(), String> {
    let mut result = start();
    for wait in START_BACKOFF {
        if !matches!(&result, Err(e) if platform::start_failed(e.raw_os_error())) {
            break;
        }
        sleep(wait);
        result = start();
    }
    result.map_err(|e| {
        if let Some(code) = e.raw_os_error().filter(|&c| platform::start_failed(Some(c))) {
            format!(
                "cannot start core: Windows is low on memory (exit code 0x{:08X}); close programs or raise the page file",
                code as u32
            )
        } else {
            format!("cannot start core: {e}")
        }
    })
}

/// Starts `h0x-core <args>` on its own (Linux: as a user service), logging
/// to the state dir.
pub fn spawn_detached(paths: &Paths, args: &[&str], log: &str) -> std::io::Result<()> {
    paths.create_dirs()?;
    let log = paths.state.join(log);
    let exe = EXE.get().cloned().map_or_else(std::env::current_exe, Ok)?;
    let mut cmd = Command::new(exe);
    if args.first() == Some(&"serve") {
        platform::core_environment(&mut cmd, &paths.state);
    }
    // A core or holder started from inside a terminal is not that terminal's:
    // ending the terminal must not end them.
    cmd.args(args).env_remove(crate::sweep::VAR).env(crate::sweep::RUNTIME, "1");
    #[cfg(target_os = "linux")]
    if let Some(started) = platform::systemd::spawn(&cmd, &log) {
        return started;
    }
    if platform::spawn_core_job(&mut cmd, &log) {
        return Ok(());
    }
    let log = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
    platform::spawn_detached(cmd, log)
}

/// How long a starting core or holder may take to answer. A busy machine (or
/// one right after an update) can need well over 5 s; giving up early reports
/// a failure while the program is still coming up.
const START_WAIT: Duration = Duration::from_secs(15);

pub fn wait_for_socket(path: &std::path::Path, what: &str) -> Result<Stream, String> {
    let start = Instant::now();
    loop {
        if let Ok(stream) = platform::connect(path) {
            return Ok(stream);
        }
        if start.elapsed() > START_WAIT {
            return Err(format!("{what} did not start within {} s", START_WAIT.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

const CLOSED: &str = "the core closed the connection";

/// A call the core cut off: if a core answers again soon it was a restart
/// (an update, usually) and the command can simply run again.
pub fn explain_closed(paths: &Paths, err: RpcError) -> RpcError {
    if err.message != CLOSED {
        return err;
    }
    // A loaded machine can take seconds to bring the new core up (seen on CI
    // at over 3 s); only a core that really stopped waits this out.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if connect_existing(paths).is_some() {
            return RpcError::new(
                "unavailable",
                "the core restarted while this ran (an update?)",
                "run the command again; terminals kept running",
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    RpcError::new(
        "unavailable",
        "the core stopped while this ran",
        "run the command again to start it; see core.log in the state directory if it keeps stopping",
    )
}

/// One plain-mode call. Returns the result, the core's error, or `unavailable`.
pub fn call(stream: &Stream, method: &str, params: Value) -> Result<Value, RpcError> {
    call_buffered(&mut BufReader::new(stream), method, params)
}

/// `call` for a connection that is read on afterwards (events): what came with
/// the reply stays in `reader`.
pub fn call_buffered(reader: &mut BufReader<&Stream>, method: &str, params: Value) -> Result<Value, RpcError> {
    let mut stream: &Stream = reader.get_ref();
    let lost = |e: std::io::Error| unavailable(format!("lost the core: {e}"));
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    stream.write_all(format!("{req}\n").as_bytes()).map_err(lost)?;
    let mut line = String::new();
    reader.read_line(&mut line).map_err(lost)?;
    if line.is_empty() {
        return Err(unavailable(CLOSED.into()));
    }
    let reply: Value = serde_json::from_str(&line).map_err(|e| unavailable(e.to_string()))?;
    match reply.get("error") {
        Some(err) => Err(RpcError::from_json(err)),
        None => Ok(reply["result"].clone()),
    }
}

/// The h0x-core terminal we run in, if it belongs to the core we talk to: its id
/// means nothing to another session's core.
pub fn terminal_id() -> Option<String> {
    let own_core = std::env::var_os("H0X_TERMINAL_SOCKET")
        .is_none_or(|s| Paths::from_env().is_ok_and(|p| p.socket.as_os_str() == s));
    std::env::var("H0X_TERMINAL_ID").ok().filter(|_| own_core)
}

/// Whether this process runs inside a HyperOx terminal: its core vouches for `H0X_TERMINAL_ID` with
/// `H0X_SCOPE`, asked over the terminal's own socket. At most 1 s; any failure is false.
pub fn vouched() -> bool {
    let (Ok(terminal), Ok(scope)) = (std::env::var("H0X_TERMINAL_ID"), std::env::var("H0X_SCOPE")) else {
        return false;
    };
    if terminal.is_empty() || scope.is_empty() {
        return false;
    }
    let second = Duration::from_millis(1000);
    ask_local("terminal.vouch", json!({"terminal": terminal, "scope": scope}), second, second)
        .is_ok_and(|r| r["ok"] == true)
}

/// One call to this terminal's core over the terminal's own socket (`H0X_TERMINAL_SOCKET`). Gives
/// up after `connect` when nobody takes the connection, and after `total` for the whole call. The
/// error is a short reason.
pub fn ask_local(method: &str, params: Value, connect: Duration, total: Duration) -> Result<Value, String> {
    let Some(socket) = std::env::var_os("H0X_TERMINAL_SOCKET") else { return Err("not in a terminal".into()) };
    ask_at(socket.into(), method, params, connect, total)
}

/// How the reason starts when no core took the connection.
pub const UNREACHED: &str = "cannot reach the core";

/// `ask_local` of the core at `socket`.
pub fn ask_at(
    socket: std::path::PathBuf,
    method: &str,
    params: Value,
    connect: Duration,
    total: Duration,
) -> Result<Value, String> {
    enum Step {
        Connected,
        Done(Result<Value, String>),
    }
    let method = method.to_string();
    let started = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let stream = match platform::connect(&socket) {
            Ok(stream) => stream,
            Err(e) => {
                let _ = tx.send(Step::Done(Err(format!("cannot reach the core: {e}"))));
                return;
            }
        };
        let _ = tx.send(Step::Connected);
        let _ = tx.send(Step::Done(call(&stream, &method, params).map_err(|e| e.message)));
    });
    match rx.recv_timeout(connect) {
        Ok(Step::Connected) => {}
        Ok(Step::Done(reply)) => return reply,
        Err(_) => return Err(UNREACHED.into()),
    }
    match rx.recv_timeout(total.saturating_sub(started.elapsed())) {
        Ok(Step::Done(reply)) => reply,
        _ => Err("timed out".into()),
    }
}

#[cfg(test)]
mod start_retry_tests {
    use super::*;

    fn low_memory() -> std::io::Result<()> {
        Err(std::io::Error::from_raw_os_error(0xC000_012D_u32 as i32))
    }

    #[test]
    fn gives_up_after_four_tries_with_a_memory_message() {
        let (mut tries, mut waits) = (0, vec![]);
        let result = start_with_retries(
            || {
                tries += 1;
                low_memory()
            },
            |d| waits.push(d),
        );
        if cfg!(windows) {
            assert_eq!(tries, 4);
            assert_eq!(waits, START_BACKOFF);
            assert!(result.unwrap_err().contains("Windows is low on memory"));
        } else {
            assert_eq!(tries, 1);
            assert!(waits.is_empty());
            assert!(result.unwrap_err().starts_with("cannot start core: "));
        }
    }

    #[test]
    fn stops_on_the_first_success() {
        let mut tries = 0;
        let result = start_with_retries(
            || {
                tries += 1;
                if tries < 3 && cfg!(windows) { low_memory() } else { Ok(()) }
            },
            |_| {},
        );
        assert!(result.is_ok());
        assert_eq!(tries, if cfg!(windows) { 3 } else { 1 });
    }

    #[test]
    fn other_errors_are_not_retried() {
        let mut tries = 0;
        let result = start_with_retries(
            || {
                tries += 1;
                Err(std::io::Error::other("no such file"))
            },
            |_| panic!("no wait for an ordinary error"),
        );
        assert_eq!(tries, 1);
        assert_eq!(result.unwrap_err(), "cannot start core: no such file");
    }

    #[test]
    fn a_first_try_success_never_sleeps() {
        let mut tries = 0;
        let result = start_with_retries(
            || {
                tries += 1;
                Ok(())
            },
            |_| panic!("no wait after a success"),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(tries, 1);
    }

    #[test]
    fn an_os_error_that_is_not_a_start_failure_is_not_retried() {
        for code in [0xC000_012C_u32 as i32, 0xC000_0143_u32 as i32, 0xC000_0005_u32 as i32, 5, 2] {
            let mut tries = 0;
            let result = start_with_retries(
                || {
                    tries += 1;
                    Err(std::io::Error::from_raw_os_error(code))
                },
                |_| panic!("no wait for os error {code}"),
            );
            assert_eq!(tries, 1, "os error {code}");
            let expected = format!("cannot start core: {}", std::io::Error::from_raw_os_error(code));
            assert_eq!(result.unwrap_err(), expected);
        }
    }

    #[test]
    fn a_start_failure_then_another_error_stops_with_the_other_error() {
        let (mut tries, mut waits) = (0, vec![]);
        let result = start_with_retries(
            || {
                tries += 1;
                if tries == 1 { low_memory() } else { Err(std::io::Error::other("access denied")) }
            },
            |d| waits.push(d),
        );
        if cfg!(windows) {
            assert_eq!(tries, 2);
            assert_eq!(waits, [Duration::from_millis(500)]);
            assert_eq!(result.unwrap_err(), "cannot start core: access denied");
        } else {
            assert_eq!(tries, 1);
            assert!(waits.is_empty());
        }
    }

    #[test]
    fn a_dll_init_failure_waits_three_and_a_half_seconds_and_names_the_code() {
        let (mut tries, mut waits) = (0, vec![]);
        let result = start_with_retries(
            || {
                tries += 1;
                Err(std::io::Error::from_raw_os_error(0xC000_0142_u32 as i32))
            },
            |d| waits.push(d),
        );
        let message = result.unwrap_err();
        if cfg!(windows) {
            assert_eq!(tries, 4);
            assert_eq!(waits.iter().sum::<Duration>(), Duration::from_millis(3500));
            assert!(message.contains("Windows is low on memory"), "{message}");
            assert!(message.contains("exit code 0xC0000142"), "{message}");
        } else {
            assert_eq!(tries, 1);
            assert!(!message.contains("low on memory"), "{message}");
        }
    }

    #[test]
    fn success_on_the_fourth_try_is_accepted() {
        let (mut tries, mut waits) = (0, 0);
        let result = start_with_retries(
            || {
                tries += 1;
                if tries < 4 && cfg!(windows) { low_memory() } else { Ok(()) }
            },
            |_| waits += 1,
        );
        assert_eq!(result, Ok(()));
        assert_eq!((tries, waits), if cfg!(windows) { (4, 3) } else { (1, 0) });
    }
}

#[cfg(test)]
mod start_timeout_tests {
    use super::*;

    /// The message for a log that held `old` before the start and `new` after it.
    fn message(old: &[u8], new: &[u8]) -> String {
        let log = std::env::temp_dir().join(format!("h0x-core-start-timeout-{}.log", crate::platform::random_hex()));
        std::fs::write(&log, [old, new].concat()).unwrap();
        let message = start_timeout(&log, old.len() as u64);
        std::fs::remove_file(&log).unwrap();
        let end = format!(" (log: {})", log.display());
        message.strip_suffix(&end).unwrap_or_else(|| panic!("no log path: {message}")).to_string()
    }

    #[test]
    fn a_start_timeout_shows_only_the_last_line_this_start_wrote() {
        let long = "x".repeat(100_000);
        let long_unicode = "\u{fc}".repeat(5000);
        let long_json = format!(r#"{{"error":{{"message":"{}end"}}}}"#, "y".repeat(1000));
        for (new, why) in [
            ("", ""),
            ("\n \r\n\t\n", ""),
            ("first\nlast", ": last"),
            ("first\r\nlast\r\n\r\n", ": last"),
            ("\x1b[31mred\x1b[0m\x07\u{9b}\0\n", ": [31mred[0m"),
            (
                r#"{"error":{"message":"cannot open C:\\Users\\me\\core.db\u001b[0m"}}"#,
                r": cannot open C:\Users\me\core.db[0m",
            ),
            (r#"{"error":{"message":7}}"#, r#": {"error":{"message":7}}"#),
            (r#"{"error":null}"#, r#": {"error":null}"#),
            (r#"{"error":{"message":"cut"#, r#": {"error":{"message":"cut"#),
            ("[]", ": []"),
            ("7", ": 7"),
            (&format!("{long}end"), &format!(": {}end", &long[..297])),
            (&format!("{long_unicode}end\n"), &format!(": {}end", "\u{fc}".repeat(297))),
            (&long_json, &format!(": {}end", "y".repeat(297))),
        ] {
            for old in ["", "older reason\n"] {
                let shown = message(old.as_bytes(), new.as_bytes());
                assert_eq!(shown, format!("core did not start within 15 s{why}"), "{old:?}");
            }
        }
    }

    #[test]
    fn a_start_timeout_reads_a_log_that_is_not_utf_8() {
        assert_eq!(
            message(b"old\n", b"bad \xff\xfe byte\n"),
            "core did not start within 15 s: bad \u{fffd}\u{fffd} byte"
        );
        // The 4096 bytes it reads begin inside a character.
        let shown = message(b"", &[b"a".as_slice(), "\u{65e5}".repeat(2000).as_bytes(), b"\nreason"].concat());
        assert_eq!(shown, "core did not start within 15 s: reason");
    }

    #[test]
    fn a_start_timeout_without_a_readable_log_still_names_it() {
        let dir = std::env::temp_dir().join(format!("h0x-core-start-timeout-{}", crate::platform::random_hex()));
        std::fs::create_dir(&dir).unwrap();
        let shrunk = dir.join("shrunk.log");
        std::fs::write(&shrunk, "older reason\n").unwrap();
        for (log, logged) in
            [(dir.join("missing.log"), 0), (dir.join("missing.log"), 9), (dir.clone(), 0), (shrunk, 5000)]
        {
            let expected = format!("core did not start within 15 s (log: {})", log.display());
            assert_eq!(start_timeout(&log, logged), expected);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
