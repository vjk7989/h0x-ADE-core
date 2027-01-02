//! Linux and macOS: Unix sockets, PTYs, process groups, termios.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

// --- Connections -----------------------------------------------------------

/// A connection to a core or a holder (blocking).
pub type Stream = std::os::unix::net::UnixStream;
pub type Listener = std::os::unix::net::UnixListener;

/// Replacing a binary needs write and search permission on its folder, not
/// write permission on the binary itself.
pub fn can_replace(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(dir) = path.parent().and_then(|p| std::ffi::CString::new(p.as_os_str().as_bytes()).ok()) else {
        return false;
    };
    unsafe { libc::access(dir.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

pub fn connect(path: &Path) -> io::Result<Stream> {
    // A socket in another user's directory could be anyone's.
    if let Some(dir) = path.parent() {
        dir_plan(dir, dir_owner(dir)?, unsafe { libc::getuid() })?;
    }
    Stream::connect(path)
}

pub fn may_autostart(_explicit: bool) -> Result<(), crate::rpc::RpcError> {
    Ok(())
}

pub fn status_may_start_core() -> bool {
    true
}

pub fn connect_error(_error: &io::Error, _existing_only: bool) -> Option<crate::rpc::RpcError> {
    None
}

pub fn merge_env(
    env: &mut std::collections::BTreeMap<String, String>,
    extra: std::collections::BTreeMap<String, String>,
) {
    env.extend(extra);
}

pub fn listen(path: &Path) -> io::Result<Listener> {
    let listener = Listener::bind(path)?;
    owner_only(path, 0o600)?;
    Ok(listener)
}

/// Only this user may read and write `path` (or enter it, for a directory).
fn owner_only(path: &Path, mode: u32) -> io::Result<()> {
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
}

pub type AsyncRead = tokio::net::unix::OwnedReadHalf;
pub type AsyncWrite = tokio::net::unix::OwnedWriteHalf;

/// Read EOF can be a caller's SHUT_WR: probe the reply side without sending bytes.
pub async fn reply_closed(read: &AsyncRead) {
    loop {
        let result = unsafe {
            libc::send(read.as_ref().as_raw_fd(), std::ptr::null(), 0, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
        };
        if result < 0
            && matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EPIPE | libc::ECONNRESET | libc::ENOTCONN)
            )
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// The core's socket for clients.
pub struct AsyncListener(tokio::net::UnixListener);

impl AsyncListener {
    /// Bind before the runtime runs (the core binds, then adopts, then serves).
    pub fn bind(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
        let _ = std::fs::remove_file(path);
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        owner_only(path, 0o600)?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    }

    pub fn serve(bound: std::os::unix::net::UnixListener) -> io::Result<AsyncListener> {
        Ok(AsyncListener(tokio::net::UnixListener::from_std(bound)?))
    }

    /// The next caller, and the process id the OS says is on the other end (None when it cannot tell).
    pub async fn accept(&mut self) -> io::Result<(AsyncRead, AsyncWrite, Option<u32>)> {
        let (stream, _) = self.0.accept().await?;
        let peer = stream.peer_cred().ok().and_then(|c| c.pid()).and_then(|p| u32::try_from(p).ok());
        let (read, write) = stream.into_split();
        Ok((read, write, peer))
    }
}

pub fn remove_endpoint(path: &Path) {
    let _ = std::fs::remove_file(path);
}

// --- Files -----------------------------------------------------------------

/// Default homes for state and config (XDG_STATE_HOME / XDG_CONFIG_HOME win).
pub fn data_dirs() -> (PathBuf, PathBuf) {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
    (home.join(".local/state"), home.join(".config"))
}

/// Where sockets go, and the prefix of their names: the user's runtime dir,
/// else beside the state.
/// The longest Unix socket path (macOS 103 bytes, Linux 107; one is the NUL).
pub const MAX_SOCKET_PATH: usize = {
    let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_path.len() - 1
};

pub fn endpoints(state: &Path) -> (PathBuf, String) {
    let run = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        // Logins without XDG_RUNTIME_DIR (some ssh setups) must still find the core.
        .or_else(|| Some(PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }))).filter(|p| p.is_dir()));
    (run.map_or_else(|| state.to_path_buf(), |run| run.join("h0x-core")), String::new())
}

/// A Unix connect never waits on a busy peer.
pub fn connect_by(path: &Path, _until: std::time::Instant) -> io::Result<Stream> {
    connect(path)
}

/// Sockets have no salt: no older names, and nobody else can take one.
pub fn older_names(_state: &Path, _name: &str) -> Vec<String> {
    Vec::new()
}

pub fn leave_taken_name(_state: &Path, _socket: &Path) -> io::Result<()> {
    Ok(())
}

/// Tool folders sit under this user's state here.
pub fn only_ours(_dir: &Path) -> bool {
    true
}

pub fn make_own_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Pipe names are Windows' only; sockets sit in the user's own directory.
pub fn ensure_pipe_salt(_state: &Path) -> io::Result<()> {
    Ok(())
}

/// A directory only this user can enter: made 0700, or one of ours put back
/// to 0700. One owned by another user is refused, never used.
pub fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let me = unsafe { libc::getuid() };
    if dir_plan(path, dir_owner(path)?, me)? == DirPlan::Create {
        if let Some(parent) = path.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            // Someone made it first: check whose it is.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            made => return made,
        }
    }
    dir_plan(path, dir_owner(path)?, me)?;
    owner_only(path, 0o700)
}

/// The uid owning the directory at `path`, or None when nothing is there.
fn dir_owner(path: &Path) -> io::Result<Option<u32>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => Ok(Some(m.uid())),
        Ok(_) => Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} is not a directory", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Debug, PartialEq)]
enum DirPlan {
    Create,
    Restrict,
}

/// What to do with a private directory owned by `owner` (None: missing), as user `me`.
fn dir_plan(path: &Path, owner: Option<u32>, me: u32) -> io::Result<DirPlan> {
    match owner {
        None => Ok(DirPlan::Create),
        Some(uid) if uid == me => Ok(DirPlan::Restrict),
        Some(uid) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user (uid {uid}, not {me}); h0x-core won't use it", path.display()),
        )),
    }
}

/// A new file only this user can read or write, even in an existing directory.
pub fn private_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// Takes the lock on `file` unless someone else holds it.
pub fn try_lock(file: &File) -> bool {
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Gives `new`, about to replace `old`, its group and owner as far as this account may.
pub fn keep_access(old: &Path, new: &File) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};
    let old = std::fs::metadata(old)?;
    let _ = fchown(new, None, Some(old.gid()));
    let _ = fchown(new, Some(old.uid()), None);
    Ok(())
}

pub fn make_executable(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
}

/// Same file, same build: device, inode, mtime, size.
pub fn file_identity(m: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("{}:{}:{}:{}", m.dev(), m.ino(), m.mtime(), m.size())
}

// --- Processes -------------------------------------------------------------

pub(super) fn raise_nofile_limit() -> io::Result<()> {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let target = nofile_soft_limit(limit.rlim_cur, limit.rlim_max);
    if target == limit.rlim_cur {
        return Ok(());
    }
    limit.rlim_cur = target;
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn nofile_soft_limit(soft: libc::rlim_t, hard: libc::rlim_t) -> libc::rlim_t {
    // Below Darwin's OPEN_MAX; requesting an unlimited soft limit fails there.
    soft.max(hard.min(8192))
}

#[cfg(test)]
mod nofile_tests {
    use super::*;

    #[test]
    fn nofile_target_respects_hard_limit_cap_and_existing_soft_limit() {
        assert_eq!(nofile_soft_limit(256, libc::RLIM_INFINITY), 8192);
        assert_eq!(nofile_soft_limit(256, 1024), 1024);
        assert_eq!(nofile_soft_limit(16384, 32768), 16384);
        assert_eq!(nofile_soft_limit(256, 256), 256);
    }
}

/// On macOS std's pipes get close-on-exec in a second step, so a process started meanwhile inherits them and their
/// reader waits for ever. Runs between fork and exec; marks rather than closes: std's exec-error pipe lives until exec.
#[cfg(target_os = "macos")]
fn cloexec_from_3() {
    unsafe {
        for fd in 3..libc::getdtablesize() {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

/// Starts `cmd` in its own session (ending the terminal it was started from
/// won't end it), stdin/stdout to /dev/null, stderr to `log`.
pub fn spawn_detached(mut cmd: Command, log: std::fs::File) -> io::Result<()> {
    use std::process::Stdio;
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            #[cfg(target_os = "macos")]
            cloexec_from_3();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // Reap it if it ever exits while we live (the holder outlives crashed cores).
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Puts the h0x-core at `from` where `dest` is: a copy beside it that `works`,
/// then renamed over it (InvalidData: the copy doesn't run). `h0x-core-tools/h0x-wt` beside `from` goes along (none beside it: the installed one is removed).
pub fn swap_in(from: &Path, dest: &Path, works: impl Fn(&Path) -> bool) -> io::Result<()> {
    let tmp = dest.with_file_name(format!(".h0x-core.new.{}", std::process::id()));
    let staged = std::fs::copy(from, &tmp).and_then(|_| make_executable(&tmp));
    if staged.is_err() || !works(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        staged?;
        return Err(io::ErrorKind::InvalidData.into());
    }
    // h0x-wt goes the way the release has it: a regular file replaces the installed one, none removes it.
    let tool = |base: &Path| base.parent().map(|d| d.join("h0x-core-tools").join("h0x-wt"));
    let new = tool(from).filter(|t| std::fs::symlink_metadata(t).is_ok_and(|m| m.file_type().is_file()));
    let to = tool(dest);
    if let (Some(new), Some(to)) = (&new, &to) {
        let staged = to.with_file_name(format!(".h0x-wt.new.{}", std::process::id()));
        let moved = std::fs::create_dir_all(to.parent().unwrap_or(to))
            .and_then(|_| std::fs::copy(new, &staged))
            .and_then(|_| make_executable(&staged))
            .and_then(|_| std::fs::rename(&staged, to));
        if let Err(e) = moved {
            let _ = std::fs::remove_file(&staged);
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    std::fs::rename(&tmp, dest)?;
    if let (None, Some(to)) = (&new, &to) {
        let _ = std::fs::remove_file(to); // none there: nothing to remove
    }
    Ok(())
}

pub fn parent_pid() -> u32 {
    std::os::unix::process::parent_id()
}

/// The parent of a process: Linux reads /proc, macOS asks proc_pidinfo, elsewhere unknown.
fn parent_of(pid: u32) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // "pid (name) S ppid ...": the name may hold spaces and parentheses, so start after the last ")".
        stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, std::ptr::addr_of_mut!(info).cast(), size)
        };
        (got == size).then_some(info.pbi_ppid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// The parent of `pid`, if it is the app. One that ended is no longer the parent.
pub fn app_parent(pid: u32) -> Option<u32> {
    let parent = parent_of(pid).filter(|&parent| parent > 1)?;
    is_app(&program_of(parent)?).then_some(parent)
}

/// The program file a process runs, whatever it calls itself.
fn program_of(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStringExt;
        let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = unsafe { libc::proc_pidpath(pid as libc::c_int, path.as_mut_ptr().cast(), path.len() as u32) };
        path.truncate(usize::try_from(len).ok().filter(|&len| len > 0)?);
        Some(std::ffi::OsString::from_vec(path).into())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// By file name: an update renames the whole install folder while the app runs.
fn is_app(program: &Path) -> bool {
    let Some(name) = program.file_name().and_then(|name| name.to_str()) else { return false };
    // Linux marks a program whose file was replaced or removed.
    let name = if cfg!(target_os = "linux") { name.strip_suffix(" (deleted)").unwrap_or(name) } else { name };
    let in_bundle = || program.parent().is_some_and(|folder| folder.ends_with("Contents/MacOS"));
    name == "h0x-ade" || cfg!(target_os = "macos") && name == "HyperOx" && in_bundle()
}

/// Terminals have no jobs here: `session_of` covers those left behind.
pub fn in_terminal_job(_: &[u32], _: &[u32]) -> bool {
    false
}

/// Whether a process with this pid is still running (one that is not ours counts too).
pub fn pid_alive(pid: u32) -> bool {
    let pid = pid as libc::pid_t;
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Whether `pid` is `root` or runs below it, looking up to 64 parents. Unknown parents: false.
pub fn descends_from(pid: u32, root: u32) -> bool {
    let mut at = pid;
    for _ in 0..=64 {
        if at == root {
            return true;
        }
        match parent_of(at) {
            Some(parent) if parent > 1 && parent != at => at = parent,
            _ => return false,
        }
    }
    false
}

/// The session `pid` belongs to: that of the terminal it came from, also when its parents are gone.
pub fn session_of(pid: u32) -> Option<u32> {
    u32::try_from(unsafe { libc::getsid(pid as libc::pid_t) }).ok()
}

pub fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    status.signal()
}

/// This machine's own shell, as a person here gets it.
pub fn own_shell() -> Vec<String> {
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
    if cfg!(target_os = "macos") { vec![shell, "-l".into()] } else { vec![shell] }
}

/// Drops displays whose local servers no longer accept connections.
pub fn drop_unreachable_displays(env: &mut std::collections::BTreeMap<String, String>) {
    if let Some(display) = env.get("DISPLAY").cloned()
        && !display_is_live(&display, Path::new("/tmp/.X11-unix"))
    {
        env.remove("DISPLAY");
        env.remove("XAUTHORITY");
    }
    if let Some(display) = env.get("WAYLAND_DISPLAY").cloned() {
        let runtime = env.get("XDG_RUNTIME_DIR").map(std::path::Path::new);
        if !wayland_is_live(&display, runtime) {
            env.remove("WAYLAND_DISPLAY");
        }
    }
}

/// Only probe local X transports. Host displays may use TCP or SSH forwarding
/// without any corresponding Unix socket.
fn display_is_live(display: &str, sockets: &Path) -> bool {
    let Some((host, rest)) = display.rsplit_once(':') else { return true };
    if !matches!(host, "" | "unix") {
        return true;
    }
    let number = rest.split('.').next().unwrap_or(rest);
    let Ok(number) = number.parse::<u32>() else { return true };
    let path = sockets.join(format!("X{number}"));
    if socket_is_live(&path, false) {
        return true;
    }
    #[cfg(target_os = "linux")]
    if socket_is_live(&path, true) {
        return true;
    }
    false
}

/// Whether the Wayland compositor accepts connections at its socket.
fn wayland_is_live(display: &str, runtime: Option<&Path>) -> bool {
    let path = if display.starts_with('/') {
        PathBuf::from(display)
    } else {
        match runtime {
            Some(runtime) => runtime.join(display),
            None => return true,
        }
    };
    socket_is_live(&path, false)
}

/// Only absence or a refused connection proves a server is gone. In
/// particular, a full listener backlog must not stall program startup.
fn socket_is_live(path: &Path, abstract_socket: bool) -> bool {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let name = path.as_os_str().as_bytes();
    let prefix = usize::from(abstract_socket);
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if name.len() + prefix >= address.sun_path.len() {
        return true;
    }
    address.sun_family = libc::AF_UNIX as _;
    for (dest, byte) in address.sun_path[prefix..].iter_mut().zip(name) {
        *dest = *byte as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + prefix + name.len() + usize::from(!abstract_socket))
            as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    let socket_type = libc::SOCK_STREAM;
    #[cfg(target_os = "linux")]
    let socket_type = socket_type | libc::SOCK_CLOEXEC;
    let fd = unsafe { libc::socket(libc::AF_UNIX, socket_type, 0) };
    if fd < 0 {
        return true;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    #[cfg(not(target_os = "linux"))]
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return true;
    }
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return true;
    }
    if unsafe { libc::connect(fd.as_raw_fd(), (&raw const address).cast(), length) } == 0 {
        return true;
    }
    !matches!(io::Error::last_os_error().raw_os_error(), Some(libc::ENOENT | libc::ECONNREFUSED))
}

/// A shell line as this machine runs one.
pub fn shell_line(line: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), line.into()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_is_known_by_its_program_file() {
        let mac = cfg!(target_os = "macos");
        for (program, app) in [
            ("/opt/x/h0x-ade", true),
            ("/opt/x/h0x-ade (deleted)", cfg!(target_os = "linux")),
            ("/A/Renamed.old/Contents/MacOS/HyperOx", mac),
            ("/A/Contents/MacOS/more/HyperOx", false),
            ("/A/HyperOx", false),
            ("/opt/h0x-ade/notes", false),
            ("/opt/x/H0X-ADE", false),
            ("/", false),
        ] {
            assert_eq!(is_app(Path::new(program)), app, "{program}");
        }
    }

    #[test]
    fn a_denied_group_kill_falls_back_to_the_leader_pid_and_only_then() {
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        let reply = |code: Option<i32>| {
            let calls = &calls;
            move |pid: i32, signal: i32| {
                calls.borrow_mut().push((pid, signal));
                code.map_or(Ok(()), |c| Err(io::Error::from_raw_os_error(c)))
            }
        };
        let pid_only = |pid: i32, signal: i32| {
            calls.borrow_mut().push((-pid, signal));
            Ok(())
        };
        // Allowed: the group alone.
        signal_group(42, libc::SIGKILL, reply(None), pid_only);
        assert_eq!(calls.take(), [(42, libc::SIGKILL)]);
        // Denied: the leader's pid follows (recorded negated).
        signal_group(42, libc::SIGKILL, reply(Some(libc::EPERM)), pid_only);
        assert_eq!(calls.take(), [(42, libc::SIGKILL), (-42, libc::SIGKILL)]);
        // Gone (ESRCH) is not a denial: no pid signal, the pid may be someone else's now.
        signal_group(42, libc::SIGKILL, reply(Some(libc::ESRCH)), pid_only);
        assert_eq!(calls.take(), [(42, libc::SIGKILL)]);
    }

    #[test]
    fn a_denied_leader_kill_after_a_denied_group_kill_is_tried_once_without_a_panic() {
        let calls = std::cell::RefCell::new(Vec::new());
        let denied = |pid: i32, signal: i32| {
            calls.borrow_mut().push((pid, signal));
            Err(io::Error::from_raw_os_error(libc::EPERM))
        };
        signal_group(42, libc::SIGTERM, denied, denied);
        assert_eq!(calls.take(), [(42, libc::SIGTERM), (42, libc::SIGTERM)], "group, then the leader, then nothing");
    }

    #[test]
    fn the_leader_fallback_never_signals_pid_0_1_or_a_negative_pid() {
        // kill(0) is the caller's own group, kill(1) is init, kill(-n) is a whole group, kill(-1) is everyone.
        for pgid in [0, 1, -1, -42, i32::MIN] {
            let pids = std::cell::RefCell::new(Vec::new());
            let denied = |_: i32, _: i32| Err(io::Error::from_raw_os_error(libc::EPERM));
            signal_group(pgid, libc::SIGKILL, denied, |pid: i32, _: i32| {
                pids.borrow_mut().push(pid);
                Ok(())
            });
            assert_eq!(pids.take(), [0; 0], "group {pgid} was denied: no single pid may be signalled");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_foreground_job_in_its_own_group_is_signalled_with_the_program() {
        let env = [("PATH".to_string(), "/usr/bin:/bin".to_string())].into();
        // `set -m` gives `sleep` its own group and puts it in the foreground; `; :` keeps sh from exec'ing it.
        let argv = ["/bin/sh", "-c", "set -m; sleep 100; :"].map(String::from);
        let (pty, mut child) = spawn_pty(&argv, &env, "/", 80, 24).unwrap();
        let program = child.id() as i32;
        let start = std::time::Instant::now();
        let job = loop {
            let fg = pty.foreground();
            if fg > 0 && fg != program {
                break fg;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "no foreground job (fg {fg})");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        pty.signal(child.id(), libc::SIGKILL);
        assert_eq!(wait(&mut child).unwrap(), (None, Some(libc::SIGKILL)));
        // Its parent is gone, so it may linger as a zombie until it is reaped: dead either way.
        let gone = || !std::fs::read_to_string(format!("/proc/{job}/stat")).is_ok_and(|s| !s.contains(") Z "));
        while !gone() {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the foreground job {job} outlived the kill");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("h0x-core-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_private_dir_is_made_restricted_or_refused() {
        let at = Path::new("/run/user/1000/h0x-core");
        assert_eq!(dir_plan(at, None, 1000).unwrap(), DirPlan::Create, "missing: made 0700");
        assert_eq!(dir_plan(at, Some(1000), 1000).unwrap(), DirPlan::Restrict, "ours: put back to 0700");
        let err = dir_plan(at, Some(0), 1000).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("/run/user/1000/h0x-core") && err.to_string().contains("uid 0"), "{err}");
    }

    #[test]
    fn sockets_and_their_dirs_are_for_this_user_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let root = dir("private");
        let made = root.join("a/b");
        private_dir(&made).unwrap();
        assert_eq!(mode(&made), 0o700);
        std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&made).unwrap();
        assert_eq!(mode(&made), 0o700, "an existing dir of ours is fixed");
        let socket = made.join("core.sock");
        let _listener = listen(&socket).unwrap();
        assert_eq!(mode(&socket), 0o600);
        connect(&socket).unwrap();
        std::fs::write(root.join("file"), b"").unwrap();
        assert!(private_dir(&root.join("file")).is_err(), "a file is not a dir");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn assert_socket_gone(mut live: impl FnMut() -> bool) {
        // Concurrent tests may fork with this listener open; CLOEXEC closes it at exec, not fork.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while live() {
            assert!(std::time::Instant::now() < deadline, "display socket stayed live after listener drop");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_display_whose_server_is_gone_is_not_handed_out() {
        let sockets = dir("x11");
        let listener = Listener::bind(sockets.join("X1")).unwrap();
        assert!(display_is_live(":1", &sockets));
        assert!(display_is_live(":1.0", &sockets));
        assert!(display_is_live("unix:1", &sockets));
        assert!(!display_is_live(":2", &sockets));
        assert!(display_is_live("otherhost:2", &sockets));
        assert!(display_is_live("localhost:2.0", &sockets));
        assert!(display_is_live("127.0.0.1:2", &sockets));
        drop(listener);
        assert_socket_gone(|| display_is_live(":1", &sockets));
        // macOS answers a connect to a regular file with an errno we treat as uncertain.
        #[cfg(target_os = "linux")]
        {
            std::fs::write(sockets.join("X2"), "").unwrap();
            assert!(!display_is_live(":2", &sockets));
        }
        std::fs::remove_dir_all(&sockets).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_abstract_x_socket_needs_no_filesystem_entry() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::ffi::OsStrExt;

        let sockets = dir("abstract-x11");
        let path = sockets.join("X1");
        let address = std::os::unix::net::SocketAddr::from_abstract_name(path.as_os_str().as_bytes()).unwrap();
        let listener = Listener::bind_addr(&address).unwrap();
        assert!(!path.exists());
        assert!(display_is_live(":1", &sockets));
        assert!(display_is_live("unix:1.0", &sockets));
        drop(listener);
        assert_socket_gone(|| display_is_live(":1", &sockets));
        std::fs::remove_dir_all(&sockets).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_listener_backlog_does_not_block_or_remove_a_display() {
        let runtime = dir("full-backlog");
        let path = runtime.join("wayland-0");
        let listener = Listener::bind(&path).unwrap();
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _queued = Stream::connect(&path).unwrap();
        assert!(socket_is_live(&path, false));
        assert!(wayland_is_live("wayland-0", Some(&runtime)));
        std::fs::remove_dir_all(&runtime).unwrap();
    }

    #[test]
    fn an_uncertain_socket_error_keeps_the_display() {
        let runtime = dir("uncertain-socket");
        std::fs::write(runtime.join("file"), "").unwrap();
        assert!(wayland_is_live("file/not-a-socket", Some(&runtime)));
        std::fs::remove_dir_all(&runtime).unwrap();
    }

    #[test]
    fn a_missing_cookie_does_not_remove_a_host_display() {
        let mut env = std::collections::BTreeMap::from([
            ("DISPLAY".into(), "localhost:10.0".into()),
            ("XAUTHORITY".into(), "/nonexistent/h0x-core-cookie".into()),
        ]);
        let before = env.clone();
        drop_unreachable_displays(&mut env);
        assert_eq!(env, before);
    }

    #[test]
    fn a_wayland_listener_inherited_at_fork_closes_in_the_child() {
        use std::os::fd::AsRawFd;
        let runtime = dir("forked-wayland");
        let path = runtime.join("wayland-0");
        let listener = Listener::bind(&path).unwrap();
        let (release, wait) = Stream::pair().unwrap();
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // Only async-signal-safe calls between fork and exit: other test threads existed at fork.
            unsafe {
                let mut byte = 0u8;
                libc::read(wait.as_raw_fd(), (&raw mut byte).cast(), 1);
                libc::close(listener.as_raw_fd());
                libc::_exit(0);
            }
        }
        drop(wait);
        drop(listener);
        let live = wayland_is_live("wayland-0", Some(&runtime));
        assert!(live, "fork keeps the listener open until the child closes it");
        io::Write::write_all(&mut &release, b"x").unwrap();
        assert_socket_gone(|| wayland_is_live("wayland-0", Some(&runtime)));
        assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
        std::fs::remove_dir_all(&runtime).unwrap();
    }

    #[test]
    fn a_wayland_socket_must_accept_connections() {
        let runtime = dir("wayland");
        let path = runtime.join("wayland-0");
        assert!(!wayland_is_live("wayland-0", Some(&runtime)));
        let listener = Listener::bind(&path).unwrap();
        assert!(wayland_is_live("wayland-0", Some(&runtime)));
        assert!(wayland_is_live(path.to_str().unwrap(), None));
        assert!(wayland_is_live(path.to_str().unwrap(), Some(Path::new("/nonexistent"))));
        assert!(wayland_is_live("wayland-0", None));
        drop(listener);
        assert_socket_gone(|| wayland_is_live("wayland-0", Some(&runtime)));
        #[cfg(target_os = "linux")]
        {
            std::fs::write(runtime.join("regular-file"), "").unwrap();
            assert!(!wayland_is_live("regular-file", Some(&runtime)));
        }
        std::fs::remove_dir_all(&runtime).unwrap();
    }

    /// Ends the process when the test is over, also after a failed assertion. Every program started
    /// below ends in a long sleep, so the pid is still its own by then.
    struct Ends(u32);

    impl Drop for Ends {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0 as i32, libc::SIGKILL) };
        }
    }

    /// The first `count` lines of a log, waiting for them.
    fn log_lines(log: &Path, count: usize) -> Vec<String> {
        let start = std::time::Instant::now();
        loop {
            let text = std::fs::read_to_string(log).unwrap();
            if text.matches('\n').count() >= count {
                return text.lines().take(count).map(String::from).collect();
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "the log has only {text:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Runs `script` with `spawn_detached`; its first log line is its pid.
    fn detached(script: &str, log: &Path) -> Ends {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &format!("echo $$ >&2; {script}")]);
        spawn_detached(cmd, File::create(log).unwrap()).unwrap();
        Ends(log_lines(log, 1)[0].parse().unwrap())
    }

    /// Runs `test` in a process of its own, where no other test can start a program that inherits
    /// its open pipes (or whose pipes its programs inherit).
    #[cfg(target_os = "macos")]
    fn in_own_process(name: &str, test: impl FnOnce()) {
        const OWN: &str = "H0X_TEST_OWN_PROCESS";
        // Not 0: that is also what a filter that matches no test gives.
        const PASSED: i32 = 42;
        if std::env::var_os(OWN).is_some() {
            test();
            std::process::exit(PASSED);
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("platform::unix::tests::{name}"), "--test-threads", "1"])
            .env(OWN, "1")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(PASSED), "{name} failed in its own process");
    }

    #[cfg(target_os = "macos")]
    fn at_end_of_file(pipe: &mut File, timeout_ms: i32) -> bool {
        let mut poll = libc::pollfd { fd: pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // Nobody writes to it, so an event is its end and the read does not block.
        let ready = unsafe { libc::poll(&raw mut poll, 1, timeout_ms) };
        ready == 1 && io::Read::read(pipe, &mut [0]).unwrap() == 0
    }

    /// Opens two pipes without close-on-exec, one with its write end at 200 or above, starts a
    /// program, and closes our write ends: both readers must see the end while the program lives.
    #[cfg(target_os = "macos")]
    fn assert_keeps_no_pipe(start: impl FnOnce() -> Ends) {
        let pipe = || {
            let mut ends = [0; 2];
            assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
            unsafe { (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1])) }
        };
        let (mut low_reader, low_writer) = pipe();
        let (mut high_reader, writer) = pipe();
        let high = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_DUPFD, 200) };
        assert!(high >= 200, "{}", io::Error::last_os_error());
        let high_writer = unsafe { File::from_raw_fd(high) };
        drop(writer);
        assert!(!at_end_of_file(&mut low_reader, 0) && !at_end_of_file(&mut high_reader, 0), "still open here");

        let program = start();
        drop(low_writer);
        drop(high_writer);
        assert!(at_end_of_file(&mut low_reader, 5000), "the program kept a pipe");
        assert!(at_end_of_file(&mut high_reader, 5000), "the program kept a pipe with a high number");
        // Unlike `pid_alive`, this does not count a program that ended and is not reaped yet.
        assert_eq!(parent_of(program.0), Some(std::process::id()), "the program must still live");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_detached_program_keeps_no_inherited_pipe() {
        in_own_process("a_detached_program_keeps_no_inherited_pipe", || {
            let dir = dir("detached-pipe");
            assert_keeps_no_pipe(|| detached("exec /bin/sleep 60", &dir.join("log")));
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_terminal_program_keeps_no_inherited_pipe() {
        in_own_process("a_terminal_program_keeps_no_inherited_pipe", || {
            let mut terminal = None;
            assert_keeps_no_pipe(|| {
                let argv = ["/bin/sleep", "60"].map(String::from);
                let (pty, child) = spawn_pty(&argv, &Default::default(), "/", 80, 24).unwrap();
                terminal = Some(pty);
                Ends(child.id())
            });
            // Not sooner: closing the terminal hangs the program up.
            drop(terminal);
        });
    }

    #[test]
    fn a_program_that_cannot_start_is_an_error_of_the_right_kind() {
        let dir = dir("no-program");
        for (program, kind) in
            [("/nonexistent/program", io::ErrorKind::NotFound), ("/", io::ErrorKind::PermissionDenied)]
        {
            let log = File::create(dir.join("log")).unwrap();
            let started = spawn_detached(Command::new(program), log);
            assert_eq!(started.map_err(|e| e.kind()), Err(kind), "spawn_detached {program}");
            let started = spawn_pty(&[program.into()], &Default::default(), "/", 80, 24);
            assert_eq!(started.map(drop).map_err(|e| e.kind()), Err(kind), "spawn_pty {program}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_detached_program_reads_nothing_and_writes_only_its_errors_to_the_log() {
        let dir = dir("detached-stdio");
        let log = dir.join("log");
        let _program = detached("cat; echo out; echo err >&2; exec /bin/sleep 60", &log);
        assert_eq!(log_lines(&log, 2)[1], "err");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_terminal_program_reads_and_writes_its_terminal() {
        let script = r#"[ -t 0 ] && [ -t 1 ] && [ -t 2 ] && read line && echo "got $line"; exec /bin/sleep 60"#;
        let argv = ["/bin/sh", "-c", script].map(String::from);
        let (pty, child) = spawn_pty(&argv, &Default::default(), "/", 80, 24).unwrap();
        let _program = Ends(child.id());
        pty.writer().unwrap().write_all(b"hi\n").unwrap();
        let mut reader = pty.reader().unwrap();
        let (send, output) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut text, mut buf) = (Vec::new(), [0; 256]);
            while !String::from_utf8_lossy(&text).contains("got hi") {
                match io::Read::read(&mut reader, &mut buf) {
                    Ok(n) if n > 0 => text.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let _ = send.send(String::from_utf8_lossy(&text).into_owned());
        });
        let text = output.recv_timeout(std::time::Duration::from_secs(10)).expect("no answer on the terminal");
        assert!(text.contains("got hi"), "{text:?}");
    }
}

/// Returns once the child exited, leaving it unreaped: until it is reaped
/// its pid, and so its group id, can't go to another process.
pub async fn exited(child: &mut tokio::process::Child) {
    let Some(pid) = child.id() else { return };
    let _ = tokio::task::spawn_blocking(move || {
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let done = unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0;
            if done || io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return;
            }
        }
    })
    .await;
}

/// An exec starts its own process group.
pub fn exec_group(cmd: &mut tokio::process::Command) {
    cmd.process_group(0);
}

/// An exec's process group: it and what it starts, unless they leave it.
#[derive(Clone)]
pub struct ExecGroup(i32);

impl ExecGroup {
    pub fn new(child: &tokio::process::Child) -> io::Result<ExecGroup> {
        Ok(ExecGroup(child.id().map_or(0, |pid| pid as i32)))
    }

    pub fn end(&self) {
        self.signal(libc::SIGTERM);
    }

    pub fn kill(&self) {
        self.signal(libc::SIGKILL);
    }

    fn signal(&self, signal: i32) {
        if self.0 > 0 {
            unsafe { libc::kill(-self.0, signal) };
        }
    }
}

pub fn random_bytes(bytes: &mut [u8]) {
    File::open("/dev/urandom").and_then(|mut f| io::Read::read_exact(&mut f, bytes)).expect("/dev/urandom readable");
}

/// Resolves when the process is asked to end (SIGTERM): a planned restart.
pub async fn termination() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut term) => drop(term.recv().await),
        Err(_) => std::future::pending().await,
    }
}

/// Seconds east of UTC on this computer at the Unix time `secs`.
pub fn utc_offset(secs: u64) -> i64 {
    let time = secs as _; // naming `libc::time_t` is deprecated on musl
    // SAFETY: `localtime_r` reads `time` and only writes `tm`, which may start as zeros.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&time, &mut tm).is_null() { 0 } else { tm.tm_gmtoff as i64 }
    }
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// This system's own id, new on a cloned disk: Linux's machine-id (made per
/// box at first boot), a Mac's hardware UUID. None when there is none or it
/// can't be read. One source only: a second one that disagrees, read when
/// the first fails once, would look like a copy and forget live terminals.
pub fn machine_id() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("ioreg").args(["-rd1", "-c", "IOPlatformExpertDevice"]).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let line = text.lines().find(|l| l.contains("\"IOPlatformUUID\""))?;
        line.rsplit('"').nth(1).map(String::from)
    }
    #[cfg(not(target_os = "macos"))]
    std::fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "uninitialized")
}

/// Identity of this boot, not just the machine that owns the disk.
pub fn boot_id() -> io::Result<Option<String>> {
    #[cfg(target_os = "macos")]
    {
        let mut bytes = [0u8; 128];
        let mut size = bytes.len();
        if unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                bytes.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let value = std::str::from_utf8(&bytes[..size]).map_err(io::Error::other)?.trim_end_matches('\0').trim();
        if value.is_empty() {
            return Err(io::Error::other("boot identity is empty"));
        }
        Ok(Some(value.into()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let value = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let value = value.trim();
        if value.is_empty() {
            return Err(io::Error::other("boot identity is empty"));
        }
        Ok(Some(value.into()))
    }
}

// --- Terminals -------------------------------------------------------------

/// A program on its own terminal.
pub struct Pty {
    master: File,
}

pub type Process = Child;

/// Starts `argv` on a new terminal of `cols`x`rows`.
pub fn spawn_pty(
    argv: &[String],
    env: &std::collections::BTreeMap<String, String>,
    cwd: &str,
    cols: u16,
    rows: u16,
) -> io::Result<(Pty, Process)> {
    let program = argv.first().ok_or_else(|| io::Error::other("empty argv"))?;
    let (mut master, mut slave) = (0, 0);
    let mut size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut size) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    let mut cmd = Command::new(program);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(env)
        .current_dir(cwd)
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "macos")]
            cloexec_from_3();
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    Ok((Pty { master }, child))
}

impl Pty {
    /// Its output, read until every program on it has gone.
    pub fn reader(&self) -> io::Result<File> {
        self.master.try_clone()
    }

    pub fn writer(&self) -> io::Result<File> {
        self.master.try_clone()
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
    }

    /// The process group in the foreground (a shell's job), or -1.
    pub fn foreground(&self) -> i32 {
        unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) }
    }

    /// The program's group, plus whatever group is in the foreground.
    pub fn signal(&self, pid: u32, signal: i32) {
        let send_group = |pgid: i32, signal: i32| {
            if unsafe { libc::killpg(pgid, signal) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        };
        let send_pid = |pid: i32, signal: i32| {
            if unsafe { libc::kill(pid, signal) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        };
        signal_group(pid as i32, signal, send_group, send_pid);
        let fg = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        if fg > 0 && fg != pid as i32 {
            signal_group(fg, signal, send_group, send_pid);
        }
    }

    /// Its program is gone: hang up what still holds the terminal.
    pub fn hang_up(&self, pid: u32) {
        unsafe { libc::killpg(pid as i32, libc::SIGHUP) };
    }
}

/// Signals a process group. Where that is denied (EPERM: a sandbox policy such as OpenShell's
/// seccomp filter can refuse `killpg` yet allow a signal to one pid), signals the leader alone:
/// the group id is the leader's pid, so the program at least still ends.
fn signal_group(
    pgid: i32,
    signal: i32,
    send_group: impl Fn(i32, i32) -> io::Result<()>,
    send_pid: impl Fn(i32, i32) -> io::Result<()>,
) {
    // Never 0 (our own group), 1 (init) or negative (a whole group, or everyone): as `ExecGroup::signal`.
    if pgid <= 1 {
        return;
    }
    if let Err(e) = send_group(pgid, signal)
        && e.raw_os_error() == Some(libc::EPERM)
    {
        let _ = send_pid(pgid, signal);
    }
}

/// Waits for it to end: (exit code, signal).
pub fn wait(child: &mut Process) -> io::Result<(Option<i32>, Option<i32>)> {
    loop {
        match child.wait() {
            Ok(status) => return Ok((status.code(), status.signal())),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

// --- The console (attach, picker) --------------------------------------------

pub mod console {
    use super::*;

    static TERMINATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    extern "C" fn on_signal(_: libc::c_int) {
        TERMINATED.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// A kill (TERM, HUP, INT) only sets a flag: the input loop sees it within one
    /// poll and leaves through the normal cleanup, so the terminal is given back.
    pub fn catch_termination() {
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
        }
    }

    pub fn terminated() -> bool {
        TERMINATED.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub struct RawMode(Option<libc::termios>);

    impl RawMode {
        pub fn enter() -> RawMode {
            let mut saved: libc::termios = unsafe { std::mem::zeroed() };
            if unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
                return RawMode(None);
            }
            let mut raw = saved;
            unsafe {
                libc::cfmakeraw(&mut raw);
                libc::tcsetattr(0, libc::TCSANOW, &raw);
            }
            RawMode(Some(saved))
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            if let Some(saved) = &self.0 {
                unsafe { libc::tcsetattr(0, libc::TCSANOW, saved) };
            }
        }
    }

    /// Unbuffered stdin/stdout: std's stdout holds bytes until a newline.
    pub fn stdin() -> std::mem::ManuallyDrop<File> {
        std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(0) })
    }

    pub fn stdout() -> std::mem::ManuallyDrop<File> {
        std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(1) })
    }

    pub fn out(bytes: &[u8]) {
        let _ = stdout().write_all(bytes);
    }

    pub fn window_size() -> (u16, u16) {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
            (ws.ws_col, ws.ws_row)
        } else {
            (80, 24)
        }
    }

    /// Waits up to `ms` for stdin; returns what arrived (empty: nothing yet,
    /// None: stdin is closed).
    pub fn read_stdin(ms: i32) -> Option<Vec<u8>> {
        let mut fds = [libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 }];
        if unsafe { libc::poll(fds.as_mut_ptr(), 1, ms) } <= 0 {
            return Some(Vec::new());
        }
        let mut buf = [0u8; 8192];
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        (n > 0).then(|| buf[..n as usize].to_vec())
    }
}
