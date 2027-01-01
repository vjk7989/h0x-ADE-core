//! `machine.exec`: one program without a terminal, and exactly what it wrote.
//! Nothing it started outlives it: its own process group (a job on Windows)
//! and scope token, swept whenever it ends. The token is kept in the state dir
//! until swept, so a core that crashed mid-exec sweeps it at its next start.

use crate::api::{ExecParams, ExecResult};
use crate::rpc::RpcError;
use crate::runtime::Core;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

pub const MAX_STDOUT: usize = 8 << 20;
pub const MAX_STDERR: usize = 1 << 20;
pub const MAX_STDIN: usize = 8 << 20;
pub const DEFAULT_TIMEOUT: f64 = 60.0;
const MAX_TIMEOUT: f64 = 600.0;
const MAX_RUNNING: usize = 16;
/// How long output may still come after everything was ended (a process that
/// escaped the sweep may hold a pipe).
const DRAIN: Duration = Duration::from_secs(2);

static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// One of the `MAX_RUNNING` places, given back on drop: held until
/// everything the exec started was ended, so a stopping core waits for that.
struct Slot;

impl Slot {
    /// Cleanup counts as running too, past the limit.
    fn cleanup() -> Slot {
        RUNNING.fetch_add(1, Ordering::SeqCst);
        Slot
    }

    fn take() -> Result<Slot, RpcError> {
        if RUNNING.fetch_add(1, Ordering::SeqCst) >= MAX_RUNNING {
            RUNNING.fetch_sub(1, Ordering::SeqCst);
            return Err(RpcError::new(
                "unavailable",
                format!("{MAX_RUNNING} execs are running already"),
                "try again when one is done",
            ));
        }
        Ok(Slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Seconds to run, checked before anything starts.
pub fn timeout(secs: Option<f64>) -> Result<Duration, RpcError> {
    match secs.unwrap_or(DEFAULT_TIMEOUT) {
        s if s > 0.0 && s <= MAX_TIMEOUT => Ok(Duration::from_secs_f64(s)),
        s => Err(RpcError::invalid_params(format!("timeout must be more than 0 and at most {MAX_TIMEOUT} s, not {s}"))),
    }
}

/// What runs: `argv` as given, or `line` in this machine's shell.
fn program(p: &ExecParams) -> Result<Vec<String>, RpcError> {
    match (&p.line, p.argv.is_empty()) {
        (Some(line), true) => Ok(crate::platform::shell_line(line)),
        (None, false) => Ok(p.argv.clone()),
        _ => Err(RpcError::invalid_params("give either argv or line")),
    }
}

/// The core's environment without h0x-core's own marks, plus `extra`, plus its
/// token; `PWD` is its folder as the caller named it (as for terminals).
fn env(
    base: BTreeMap<String, String>,
    extra: BTreeMap<String, String>,
    token: &str,
    cwd: &str,
) -> BTreeMap<String, String> {
    let hc_own = ["H0X_TERMINAL_ID", "H0X_CORE_EXE", crate::sweep::VAR, crate::sweep::RUNTIME];
    let mut env: BTreeMap<String, String> = base
        .into_iter()
        .filter(|(k, _)| !crate::api::IDENTITY_VARS.contains(&k.as_str()) && !hc_own.contains(&k.as_str()))
        .collect();
    if let Some(lang) = crate::locale::for_programs(&env) {
        env.insert("LANG".into(), lang);
    }
    env.insert("PWD".into(), cwd.into());
    env.extend(extra);
    env.insert(crate::sweep::VAR.into(), token.into());
    if let Some(exe) = crate::client::own_exe() {
        env.insert("H0X_CORE_EXE".into(), exe.to_string_lossy().into_owned());
    }
    env
}

fn tokens_dir(state: &Path) -> PathBuf {
    state.join("execs")
}

/// At start: sweep what execs of a crashed core left running.
pub fn sweep_leftovers(state: &Path) {
    let dir = tokens_dir(state);
    let files: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    if files.is_empty() {
        return;
    }
    let slot = Slot::cleanup();
    std::thread::spawn(move || {
        let _slot = slot;
        let tokens: Vec<String> = files.iter().filter_map(|f| Some(f.file_name()?.to_str()?.to_string())).collect();
        crate::sweep::sweep(&tokens);
        files.iter().for_each(|f| drop(std::fs::remove_file(f)));
    });
}

/// The folder the core was started in, kept for terminals that name none: the core
/// itself leaves it (see `server::serve`) so it never blocks renaming that folder.
pub const LAUNCH_DIR_VAR: &str = "H0X_CORE_LAUNCH_DIR";

/// The launch folder: the one a restarting core handed over if it still exists, else `current`.
pub fn pick_launch_dir(
    handed: Option<std::path::PathBuf>,
    current: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    handed.filter(|d| d.is_dir()).or(current)
}

/// A sleeping disk or a slow share needs seconds to answer; a dead one never does.
const FOLDER_WAIT: Duration = Duration::from_secs(8);

/// What `look` finds in the file system, or `None` when that takes longer than `FOLDER_WAIT`.
/// On its own thread, so a dead network drive holds up neither the core nor its exit.
pub async fn look<T: Send + 'static>(look: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || tx.send(look()));
    tokio::time::timeout(FOLDER_WAIT, rx).await.ok()?.ok()
}

/// `folder`, once the folder answers (that it is missing is an answer too).
pub async fn answering_folder(cwd: Option<String>, from_afar: bool) -> Result<String, RpcError> {
    let named = cwd.clone().unwrap_or_else(|| "core was started in".into());
    let found = look(move || {
        let cwd = folder(cwd.as_deref(), from_afar);
        let _ = std::fs::metadata(&cwd);
        cwd
    });
    found.await.ok_or_else(|| {
        RpcError::new(
            "spawn_failed",
            format!("the folder {named} did not answer within {} s", FOLDER_WAIT.as_secs()),
            "check that its drive or network share is connected, then try again",
        )
    })
}

pub static LAUNCH_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// The folder `cwd` names: from this machine's home for a caller from afar,
/// else from the core's folder; that start when none is given.
/// Use HOME, not the core's cwd: the underlying home directory may have been replaced.
pub fn folder(cwd: Option<&str>, from_afar: bool) -> String {
    if let Some(cwd) = cwd.filter(|c| Path::new(c).is_absolute()) {
        return cwd.into();
    }
    let start = match (from_afar, std::env::var("HOME")) {
        (true, Ok(home)) => home,
        // A launch folder that is gone ends at "/", never at the core's own (state) cwd.
        _ => match LAUNCH_DIR.get() {
            Some(dir) if dir.is_dir() => dir.display().to_string(),
            Some(_) => "/".into(),
            None => std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_else(|_| "/".into()),
        },
    };
    match cwd {
        Some(cwd) => Path::new(&start).join(cwd).display().to_string(),
        None => start,
    }
}

/// Runs it to the end (exit, timeout, or the core stopping) and returns what it wrote.
pub async fn run(core: &Arc<Core>, p: ExecParams, from_afar: bool) -> Result<ExecResult, RpcError> {
    let argv = program(&p)?;
    let limit = timeout(p.timeout)?;
    let input = match &p.input {
        Some(data) => Some(
            crate::put::decode(data)
                .filter(|b| b.len() <= MAX_STDIN)
                .ok_or_else(|| RpcError::invalid_params("input: base64, at most 8 MB raw"))?,
        ),
        None => None,
    };
    crate::api::not_stopping(&core.lock())?;
    let slot = Slot::take()?;
    let cwd = answering_folder(p.cwd.clone(), from_afar).await?;
    let token = crate::sweep::token();
    let dir = tokens_dir(&core.paths.state);
    let file = dir.join(&token);
    std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(&file, b""))
        .map_err(|e| RpcError::internal(format!("cannot note the exec: {e}")))?;
    let mut cmd = tokio::process::Command::new(&argv[0]);
    #[cfg(windows)]
    if crate::platform::is_shell_line(&argv) {
        cmd.args(&argv[1..4]).raw_arg(format!("\"{}\"", argv[4]));
    } else {
        cmd.args(&argv[1..]);
    }
    #[cfg(unix)]
    cmd.args(&argv[1..]);
    cmd.current_dir(&cwd)
        .env_clear()
        .envs(env(crate::platform::program_env().await, crate::api::labels(&p.env), &token, &cwd))
        .stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    crate::platform::exec_group(&mut cmd);
    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            let what = if std::path::Path::new(&cwd).is_dir() { argv[0].clone() } else { format!("folder {cwd}") };
            return Err(RpcError::new("spawn_failed", format!("cannot start {what}: {e}"), ""));
        }
    };
    // Never run uncontained.
    let group = match crate::platform::ExecGroup::new(&child) {
        Ok(group) => group,
        Err(e) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            let _ = std::fs::remove_file(&file);
            return Err(RpcError::new("spawn_failed", format!("cannot contain {}: {e}", argv[0]), ""));
        }
    };
    let (out, err) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let stdin = child.stdin.take();
    let mut tree = Tree { child: Some(child), group, token, file, slot: Some(slot) };
    let (ended, ended_rx) = watch::channel(false);
    let main = async {
        let stop = stopping(core);
        // Not reaped yet: its group stays its own until everything is ended.
        let timed_out = tokio::select! {
            () = crate::platform::exited(tree.child()) => false,
            _ = tokio::time::sleep(limit) => true,
            _ = stop => true,
        };
        tree.end().await;
        let _ = ended.send(true);
        (tree.child().wait().await.ok(), timed_out)
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let ((status, timed_out), cut_out, cut_err, ()) = tokio::join!(
        main,
        capture(out, &mut stdout, MAX_STDOUT, ended_rx.clone()),
        capture(err, &mut stderr, MAX_STDERR, ended_rx.clone()),
        feed(stdin, input.unwrap_or_default(), ended_rx)
    );
    if core.lock().stopping {
        return Err(RpcError::new("unavailable", "the core stopped during the exec", ""));
    }
    Ok(ExecResult {
        code: status.and_then(|s| s.code()),
        signal: status.as_ref().and_then(crate::platform::exit_signal),
        stdout: crate::put::encode(&stdout),
        stderr: crate::put::encode(&stderr),
        truncated: cut_out || cut_err,
        timed_out,
        ms: started.elapsed().as_millis() as u64,
    })
}

/// Waits until the core is stopping.
async fn stopping(core: &Core) {
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if core.lock().stopping {
            return;
        }
        changed.await;
    }
}

/// A stopping core waits (a while) for its execs to end their trees.
pub async fn wait_all() {
    let deadline = Instant::now() + Duration::from_secs(6);
    while RUNNING.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Reads a pipe to its end, keeping the first `max` bytes; returns whether
/// it dropped any. Gives up `DRAIN` after everything was ended.
async fn capture(
    mut pipe: impl AsyncRead + Unpin,
    keep: &mut Vec<u8>,
    max: usize,
    mut ended: watch::Receiver<bool>,
) -> bool {
    let mut buf = vec![0u8; 64 << 10];
    let mut cut = false;
    let give_up = async move {
        let _ = ended.wait_for(|e| *e).await;
        tokio::time::sleep(DRAIN).await;
    };
    tokio::pin!(give_up);
    loop {
        let n = tokio::select! {
            n = pipe.read(&mut buf) => n.unwrap_or(0),
            _ = &mut give_up => return cut,
        };
        if n == 0 {
            return cut;
        }
        let room = max - keep.len();
        keep.extend_from_slice(&buf[..n.min(room)]);
        cut |= n > room;
    }
}

/// Writes `input` to its stdin, then closes it; gives up once everything was
/// ended (or it stopped reading).
async fn feed(stdin: Option<tokio::process::ChildStdin>, input: Vec<u8>, mut ended: watch::Receiver<bool>) {
    let Some(mut stdin) = stdin else { return };
    tokio::select! {
        _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, &input) => {}
        _ = ended.wait_for(|e| *e) => {}
    }
}

/// Everything one exec started: its group or job, its token, and its slot
/// (none once its ending has started).
struct Tree {
    child: Option<tokio::process::Child>,
    group: crate::platform::ExecGroup,
    token: String,
    file: PathBuf,
    slot: Option<Slot>,
}

impl Tree {
    fn child(&mut self) -> &mut tokio::process::Child {
        self.child.as_mut().expect("its child until dropped")
    }

    /// Ends it all, once; the slot goes when that is done. `child`, when
    /// given, is reaped only after that (its group id stays its own).
    fn ender(&mut self, child: Option<tokio::process::Child>) -> Option<impl FnOnce() + Send + 'static> {
        let slot = self.slot.take()?;
        let (group, token, file) = (self.group.clone(), self.token.clone(), self.file.clone());
        Some(move || {
            group.end();
            crate::sweep::sweep(&[token]);
            group.kill();
            drop(child);
            let _ = std::fs::remove_file(file);
            drop(slot);
        })
    }

    async fn end(&mut self) {
        if let Some(ender) = self.ender(None) {
            let _ = tokio::task::spawn_blocking(ender).await;
        }
    }
}

impl Drop for Tree {
    /// Its caller went away: end it all without waiting here.
    fn drop(&mut self) {
        let child = self.child.take();
        if let Some(ender) = self.ender(child) {
            self.group.end();
            std::thread::spawn(ender);
        }
    }
}

#[cfg(test)]
mod launch_dir_tests {
    use super::pick_launch_dir;
    use std::path::PathBuf;

    #[test]
    fn a_handed_over_folder_wins_only_if_it_exists() {
        let here = std::env::temp_dir();
        let now = Some(PathBuf::from("current"));
        assert_eq!(pick_launch_dir(Some(here.clone()), now.clone()), Some(here));
        assert_eq!(pick_launch_dir(Some(PathBuf::from("/no/such/h0x/folder")), now.clone()), now);
        assert_eq!(pick_launch_dir(None, now.clone()), now);
    }

    #[test]
    fn a_handed_folder_with_spaces_and_unicode_is_kept_until_it_is_deleted() {
        let dir = std::env::temp_dir().join(format!("h0x launch ü 文 {}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = Some(PathBuf::from("current"));
        assert_eq!(pick_launch_dir(Some(dir.clone()), now.clone()), Some(dir.clone()));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(pick_launch_dir(Some(dir), now.clone()), now, "deleted after the note was written");
    }

    #[test]
    fn an_empty_or_non_folder_handover_falls_back_to_the_current_folder() {
        let now = Some(PathBuf::from("current"));
        assert_eq!(pick_launch_dir(Some(PathBuf::from("")), now.clone()), now, "empty value");
        let file = std::env::temp_dir().join(format!("h0x-launch-file-{}", crate::platform::random_hex()));
        std::fs::write(&file, b"").unwrap();
        assert_eq!(pick_launch_dir(Some(file.clone()), now.clone()), now, "a file, not a folder");
        std::fs::remove_file(&file).unwrap();
        assert_eq!(pick_launch_dir(None, None), None, "nothing handed, no current folder");
        assert_eq!(pick_launch_dir(Some(PathBuf::from("")), None), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_drive_root_or_backslash_folder_is_a_valid_handover() {
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let root = PathBuf::from(format!("{drive}\\"));
        assert_eq!(pick_launch_dir(Some(root.clone()), None), Some(root));
        let base = std::env::temp_dir().display().to_string();
        let dir = PathBuf::from(format!("{base}\\h0x back {}\\sub", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(pick_launch_dir(Some(dir.clone()), None), Some(dir.clone()));
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_terminal_without_a_folder_starts_in_the_launch_folder_and_a_relative_one_joins_it() {
        // Tests never move this process's cwd, so the launch folder is the cwd: other tests see no change.
        let launch = super::LAUNCH_DIR.get_or_init(|| std::env::current_dir().unwrap()).clone();
        assert_eq!(super::folder(None, false), launch.display().to_string());
        assert_eq!(super::folder(Some(""), false), launch.join("").display().to_string(), "empty cwd");
        let relative = "sub dir/ü 文";
        assert_eq!(super::folder(Some(relative), false), launch.join(relative).display().to_string());
        let absolute = if cfg!(windows) { r"C:\elsewhere" } else { "/elsewhere" };
        assert_eq!(super::folder(Some(absolute), false), absolute, "an absolute cwd ignores the launch folder");
    }

    #[tokio::test(start_paused = true)]
    async fn a_look_at_a_folder_that_never_answers_ends_after_its_limit() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let start = tokio::time::Instant::now();
        assert_eq!(super::look(move || blocked.recv().is_ok()).await, None);
        assert_eq!(start.elapsed().as_secs(), super::FOLDER_WAIT.as_secs());
        drop(release);
    }

    #[tokio::test]
    async fn a_look_at_a_slow_folder_holds_up_nothing_else() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let slow = tokio::spawn(super::look(move || blocked.recv().is_ok()));
        tokio::task::yield_now().await;
        let here = std::env::temp_dir();
        let other = tokio::time::timeout(std::time::Duration::from_secs(3), super::look(move || here.is_dir()));
        assert_eq!(other.await.expect("the other folder answers"), Some(true));
        assert!(!slow.is_finished());
        release.send(()).unwrap();
        let slow = tokio::time::timeout(std::time::Duration::from_secs(3), slow).await.unwrap();
        assert_eq!(slow.unwrap(), Some(true), "slow is not dead");
    }
}
