//! Windows: named pipes, ConPTY, job objects, the console API.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::{PSID, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::IO::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::*;
use windows_sys::core::BOOL;

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(Some(0)).collect()
}

fn check(ok: BOOL) -> io::Result<()> {
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// A job holding `child` and whatever it starts from here on, for `end_job`.
pub fn job_of(child: &std::process::Child) -> io::Result<OwnedHandle> {
    let job = unsafe { CreateJobObjectW(null(), null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(job as RawHandle) };
    check(unsafe { AssignProcessToJobObject(job.as_raw_handle() as HANDLE, child.as_raw_handle() as HANDLE) })?;
    Ok(job)
}

/// End every process of a job from `job_of`.
pub fn end_job(job: &OwnedHandle) {
    unsafe { TerminateJobObject(job.as_raw_handle() as HANDLE, 1) };
}

fn event() -> io::Result<OwnedHandle> {
    let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
    if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(unsafe { OwnedHandle::from_raw_handle(handle) }) }
}

// --- Connections: named pipes in overlapped mode ---------------------------
//
// Synchronous I/O on one pipe is serialized by Windows: a read waiting in one
// thread would hold up every write from another. Overlapped handles let both
// run at once; each call still blocks its own thread until done.

struct Pipe {
    handle: OwnedHandle,
    /// Set by `shutdown`, never reset: reads on this end return 0 from then on.
    read_stopped: OwnedHandle,
}

/// One manual-reset event per thread, reused by every overlapped op on it.
/// Safe because `Pipe::io` never returns while its op is still pending, so a
/// thread has at most one op using the event at a time.
struct ThreadEvent(std::cell::Cell<HANDLE>);

impl Drop for ThreadEvent {
    fn drop(&mut self) {
        if !self.0.get().is_null() {
            unsafe { CloseHandle(self.0.get()) };
        }
    }
}

thread_local! {
    static THREAD_EVENT: ThreadEvent = const { ThreadEvent(std::cell::Cell::new(null_mut())) };
}

impl Pipe {
    fn new(handle: HANDLE) -> io::Result<Self> {
        let handle = unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) };
        Ok(Self { handle, read_stopped: event()? })
    }

    fn raw(&self) -> HANDLE {
        self.handle.as_raw_handle() as HANDLE
    }

    /// One overlapped operation, waited for.
    fn io(&self, reading: bool, op: impl FnOnce(HANDLE, *mut OVERLAPPED) -> BOOL) -> io::Result<usize> {
        unsafe {
            let stopped = self.read_stopped.as_raw_handle() as HANDLE;
            if reading && WaitForSingleObject(stopped, 0) == WAIT_OBJECT_0 {
                return Ok(0);
            }
            // During thread-local teardown the cache is gone: use a one-op event.
            let mut _one_op = None;
            let cached = THREAD_EVENT.try_with(|e| {
                if e.0.get().is_null() {
                    e.0.set(CreateEventW(null(), 1, 0, null()));
                }
                e.0.get()
            });
            let event = match cached {
                Ok(event) => event,
                Err(_) => {
                    let event = CreateEventW(null(), 1, 0, null());
                    if !event.is_null() {
                        _one_op = Some(OwnedHandle::from_raw_handle(event as RawHandle));
                    }
                    event
                }
            };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            // Reset before the op: even one that completes at once signals it.
            if ResetEvent(event) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut ov: OVERLAPPED = zeroed();
            ov.hEvent = event;
            if op(self.raw(), &mut ov) == 0 {
                let err = GetLastError();
                if err != ERROR_IO_PENDING {
                    return match err {
                        ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED => Ok(0),
                        _ => Err(io::Error::from_raw_os_error(err as i32)),
                    };
                }
                if reading {
                    // Shutdown can happen before ReadFile even starts. Check its persistent
                    // signal while the read is pending and drain before dropping its buffer.
                    let wait = WaitForMultipleObjects(2, [stopped, ov.hEvent].as_ptr(), 0, INFINITE);
                    if wait != WAIT_OBJECT_0 + 1 {
                        let result = if wait == WAIT_OBJECT_0 { Ok(0) } else { Err(io::Error::last_os_error()) };
                        CancelIoEx(self.raw(), &ov);
                        GetOverlappedResult(self.raw(), &ov, &mut 0, 1);
                        return result;
                    }
                }
            }
            let mut n = 0u32;
            if GetOverlappedResult(self.raw(), &ov, &mut n, 1) == 0 {
                return match GetLastError() {
                    ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED | ERROR_OPERATION_ABORTED => Ok(0),
                    err => Err(io::Error::from_raw_os_error(err as i32)),
                };
            }
            Ok(n as usize)
        }
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.io(true, |h, ov| unsafe {
            ReadFile(h, buf.as_mut_ptr(), buf.len().min(u32::MAX as usize) as u32, null_mut(), ov)
        })
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let n = self.io(false, |h, ov| unsafe {
            WriteFile(h, buf.as_ptr(), buf.len().min(u32::MAX as usize) as u32, null_mut(), ov)
        })?;
        if n == 0 && !buf.is_empty() {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        Ok(n)
    }
}

/// A connection to a core or a holder (blocking, safe to read and write from
/// different threads at once).
#[derive(Clone)]
pub struct Stream(Arc<Pipe>);

impl Stream {
    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(self.clone())
    }

    /// Pipes can't close one direction: either way ends the connection, and
    /// wakes any read waiting on it.
    pub fn shutdown(&self, _: std::net::Shutdown) -> io::Result<()> {
        unsafe {
            check(SetEvent(self.0.read_stopped.as_raw_handle()))?;
            CancelIoEx(self.0.raw(), null());
            DisconnectNamedPipe(self.0.raw());
        }
        Ok(())
    }

    pub fn set_read_timeout(&self, _: Option<std::time::Duration>) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Read for &Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for &Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A core of this version listens on a salted name; one still running from
/// before the salt (an update in progress) on the older. Both are checked to
/// be served by this account. The older name is only ever a bonus: anyone can
/// squat it, so any failure there (another account, busy) means "no older core"
/// and the salted name's own NotFound stands (a new core is started on it).
pub fn connect(path: &Path) -> io::Result<Stream> {
    connect_by(path, Instant::now() + Duration::from_secs(5))
}

/// `connect`, waiting for a busy pipe no later than `until`: one try is always made.
pub fn connect_by(path: &Path, until: Instant) -> io::Result<Stream> {
    match connect_one(path, until) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            unsalted(path).and_then(|older| connect_one(&older, until).ok()).ok_or(e)
        }
        found => found,
    }
}

fn connect_one(path: &Path, until: Instant) -> io::Result<Stream> {
    let name = wide(path.as_os_str());
    loop {
        let h = unsafe {
            // Identification only: whoever serves this name can't act as us
            // (a fake core can't borrow an elevated h0x-core's rights).
            let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
            CreateFileW(name.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null(), OPEN_EXISTING, flags, null_mut())
        };
        if h != INVALID_HANDLE_VALUE {
            let pipe = Pipe::new(h)?;
            served_by_this_account(&pipe, path)?;
            return Ok(Stream(Arc::new(pipe)));
        }
        // Every instance busy: one frees up as soon as the server accepts.
        if unsafe { GetLastError() } != ERROR_PIPE_BUSY {
            return Err(io::Error::last_os_error());
        }
        if Instant::now() >= until {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        unsafe { WaitNamedPipeW(name.as_ptr(), 100) };
    }
}

/// Anyone may create a pipe name before our core does: only talk to one this
/// account made. Administrators: what a core before 0.1.36 has when elevated,
/// which only an administrator can give a pipe.
fn served_by_this_account(pipe: &Pipe, path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Security::Authorization::SE_KERNEL_OBJECT;
    let security = Security::of(pipe.raw(), SE_KERNEL_OBJECT)?;
    let me = unsafe { token_user(GetCurrentProcess())? };
    if !is_ours(security.owner, user_sid(&me)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is served by another account; h0x-core won't use it", path.display()),
        ));
    }
    Ok(())
}

/// This account, or the Administrators group of this computer.
fn is_ours(sid: PSID, me: PSID) -> bool {
    use windows_sys::Win32::Security::{EqualSid, IsWellKnownSid, WinBuiltinAdministratorsSid};
    unsafe { EqualSid(sid, me) != 0 || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0 }
}

/// An open object's owner and access list.
struct Security {
    owner: PSID,
    dacl: *mut windows_sys::Win32::Security::ACL,
    descriptor: *mut c_void,
}

impl Security {
    fn of(handle: HANDLE, kind: windows_sys::Win32::Security::Authorization::SE_OBJECT_TYPE) -> io::Result<Security> {
        use windows_sys::Win32::Security::Authorization::GetSecurityInfo;
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};
        let mut s = Security { owner: null_mut(), dacl: null_mut(), descriptor: null_mut() };
        let wanted = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let failed = unsafe {
            GetSecurityInfo(handle, kind, wanted, &mut s.owner, null_mut(), &mut s.dacl, null_mut(), &mut s.descriptor)
        };
        match failed {
            0 => Ok(s),
            code => Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
}

impl Drop for Security {
    fn drop(&mut self) {
        unsafe { LocalFree(self.descriptor.cast()) };
    }
}

/// Whether `dir` is a real folder that this account, SYSTEM or Administrators
/// own, and no other account can change.
pub fn only_ours(dir: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Security::Authorization::SE_FILE_OBJECT;
    use windows_sys::Win32::Security::*;
    const ALLOW: u8 = 0;
    const DENY: u8 = 1;
    const CHANGES: u32 = FILE_ADD_FILE
        | FILE_ADD_SUBDIRECTORY
        | FILE_DELETE_CHILD
        | DELETE
        | WRITE_DAC
        | WRITE_OWNER
        | GENERIC_WRITE
        | GENERIC_ALL;
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let open = std::fs::OpenOptions::new().access_mode(READ_CONTROL).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir);
    let Ok(security) = open.and_then(|f| Security::of(f.as_raw_handle() as HANDLE, SE_FILE_OBJECT)) else {
        return false;
    };
    let Ok(me) = (unsafe { token_user(GetCurrentProcess()) }) else { return false };
    let trusted = |sid: PSID| unsafe {
        is_ours(sid, user_sid(&me))
            || IsWellKnownSid(sid, WinLocalSystemSid) != 0
            || IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0
    };
    // No list at all lets everyone in.
    if !trusted(security.owner) || security.dacl.is_null() {
        return false;
    }
    (0..u32::from(unsafe { (*security.dacl).AceCount })).all(|i| unsafe {
        let mut ace = null_mut();
        if GetAce(security.dacl, i, &mut ace) == 0 {
            return false;
        }
        let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
        let header = (*ace).Header;
        header.AceType == DENY
            || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
            || header.AceType == ALLOW && ((*ace).Mask & CHANGES == 0 || trusted((&raw mut (*ace).SidStart).cast()))
    })
}

/// Makes `dir` for this account (with SYSTEM and Administrators) alone; one
/// already there must be so.
pub fn make_own_dir(dir: &Path) -> io::Result<()> {
    use windows_sys::Win32::Security::Authorization::*;
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let sid = sid_text()?;
    let sddl = wide(format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{sid})").as_ref());
    let name = wide(dir.as_os_str());
    unsafe {
        let mut sd = null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        ))?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let made = check(CreateDirectoryW(name.as_ptr(), &sa));
        LocalFree(sd.cast());
        match made {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    if only_ours(dir) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "other accounts own or can change it"))
    }
}

fn sid_text() -> io::Result<String> {
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    unsafe {
        let mut sid = null_mut();
        check(ConvertSidToStringSidW(user_sid(&token_user(GetCurrentProcess())?), &mut sid))?;
        let text =
            String::from_utf16_lossy(std::slice::from_raw_parts(sid, (0..).take_while(|&i| *sid.add(i) != 0).count()));
        LocalFree(sid.cast());
        Ok(text)
    }
}

/// The TOKEN_USER of `process` (in usizes: the SID inside needs alignment).
unsafe fn token_user(process: HANDLE) -> io::Result<Vec<usize>> {
    use windows_sys::Win32::Security::*;
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(process, TOKEN_QUERY, &mut token))?;
        let token = OwnedHandle::from_raw_handle(token as RawHandle);
        let mut n = 0u32;
        GetTokenInformation(token.as_raw_handle() as HANDLE, TokenUser, null_mut(), 0, &mut n);
        let mut user = vec![0usize; (n as usize).div_ceil(size_of::<usize>())];
        check(GetTokenInformation(token.as_raw_handle() as HANDLE, TokenUser, user.as_mut_ptr().cast(), n, &mut n))?;
        Ok(user)
    }
}

fn user_sid(token_user: &[usize]) -> windows_sys::Win32::Security::PSID {
    unsafe { (*token_user.as_ptr().cast::<windows_sys::Win32::Security::TOKEN_USER>()).User.Sid }
}

/// Who may open our pipes: this account and SYSTEM (the default also lets
/// everyone read). The owner is this account, so a client can tell (the
/// default names Administrators when elevated). The
/// integrity label keeps lower processes out: an unelevated program can't
/// drive an elevated h0x-core.
fn pipe_security() -> io::Result<*const SECURITY_ATTRIBUTES> {
    use windows_sys::Win32::Security::Authorization::*;
    use windows_sys::Win32::Security::*;
    static MADE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    if let Some(sa) = MADE.get() {
        return Ok(*sa as *const SECURITY_ATTRIBUTES);
    }
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token))?;
        let token = OwnedHandle::from_raw_handle(token as RawHandle);
        let sid_text = sid_text()?;
        let mut elevation: TOKEN_ELEVATION = zeroed();
        let mut n = 0u32;
        check(GetTokenInformation(
            token.as_raw_handle() as HANDLE,
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        ))?;
        let level = if elevation.TokenIsElevated != 0 { "HI" } else { "ME" };
        let sddl = wide(format!("O:{sid_text}D:P(A;;GA;;;SY)(A;;GA;;;{sid_text})S:(ML;;NRNW;;;{level})").as_ref());
        let mut sd = null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        ))?;
        // Made once, kept for the life of the process.
        let sa = Box::leak(Box::new(SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        }));
        Ok(*MADE.get_or_init(|| sa as *const _ as usize) as *const SECURITY_ATTRIBUTES)
    }
}

fn new_instance(name: &[u16], first: bool) -> io::Result<Pipe> {
    let flags = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let h = unsafe {
        CreateNamedPipeW(name.as_ptr(), flags, mode, PIPE_UNLIMITED_INSTANCES, 65536, 65536, 0, pipe_security()?)
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Pipe::new(h)
}

/// A pipe name others connect to (blocking accepts: the holder).
pub struct Listener {
    name: Vec<u16>,
    next: std::sync::Mutex<Option<Pipe>>,
}

pub fn may_autostart(explicit: bool) -> Result<(), crate::rpc::RpcError> {
    if explicit { Ok(()) } else { super::windows_session::check_autostart() }
}

pub fn status_may_start_core() -> bool {
    false
}

pub fn connect_error(error: &io::Error, existing_only: bool) -> Option<crate::rpc::RpcError> {
    if error.kind() == io::ErrorKind::PermissionDenied {
        Some(crate::rpc::RpcError::new(
            "unavailable",
            format!("the Windows core exists but this process cannot access its pipe: {error}"),
            "if it was started elevated or over SSH, stop it with 'h0x-core server stop' in an elevated terminal on that Windows machine, then open Hyper-0x or run 'h0x-core server start' in a normal desktop terminal",
        ))
    } else if existing_only {
        Some(crate::rpc::RpcError::new(
            "unavailable",
            format!("the Windows core is not reachable: {error}"),
            "open Hyper-0x on that Windows machine, or run 'h0x-core server start' there",
        ))
    } else {
        None
    }
}

pub fn merge_env(env: &mut BTreeMap<String, String>, extra: BTreeMap<String, String>) {
    env.retain(|key, _| !extra.keys().any(|other| key.eq_ignore_ascii_case(other)));
    env.extend(extra);
}

pub fn listen(path: &Path) -> io::Result<Listener> {
    let name = wide(path.as_os_str());
    let first = new_instance(&name, true)?;
    Ok(Listener { name, next: std::sync::Mutex::new(Some(first)) })
}

impl Listener {
    pub fn incoming(&self) -> impl Iterator<Item = io::Result<Stream>> + '_ {
        std::iter::from_fn(move || Some(self.accept()))
    }

    fn accept(&self) -> io::Result<Stream> {
        let pipe = match self.next.lock().unwrap_or_else(|p| p.into_inner()).take() {
            Some(pipe) => pipe,
            None => new_instance(&self.name, false)?,
        };
        let connected = pipe.io(false, |h, ov| unsafe { ConnectNamedPipe(h, ov) });
        match connected {
            Ok(_) => {}
            // A client that came before we waited is connected already.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => {}
            Err(e) => return Err(e),
        }
        *self.next.lock().unwrap_or_else(|p| p.into_inner()) = Some(new_instance(&self.name, false)?);
        Ok(Stream(Arc::new(pipe)))
    }
}

pub type AsyncRead = tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeServer>;
pub type AsyncWrite = tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeServer>;

// Duplex named pipes cannot half-close: read EOF means the client disconnected.
pub async fn reply_closed(_read: &AsyncRead) {}

/// The core's pipe for clients.
pub struct AsyncListener {
    name: PathBuf,
    next: tokio::net::windows::named_pipe::NamedPipeServer,
}

impl AsyncListener {
    /// Pipes are made inside the runtime; this only names it.
    pub fn bind(path: &Path) -> io::Result<PathBuf> {
        Ok(path.to_path_buf())
    }

    pub fn serve(name: PathBuf) -> io::Result<AsyncListener> {
        let next = Self::create(&name, true)?;
        Ok(AsyncListener { name, next })
    }

    fn create(name: &Path, first: bool) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        let mut options = tokio::net::windows::named_pipe::ServerOptions::new();
        options.first_pipe_instance(first).reject_remote_clients(true);
        unsafe { options.create_with_security_attributes_raw(name, pipe_security()? as *mut c_void) }
    }

    /// The next caller, and the process id the OS says is on the other end (None when it cannot tell).
    pub async fn accept(&mut self) -> io::Result<(AsyncRead, AsyncWrite, Option<u32>)> {
        self.next.connect().await?;
        let connected = std::mem::replace(&mut self.next, Self::create(&self.name, false)?);
        let mut pid = 0u32;
        let known = unsafe { GetNamedPipeClientProcessId(connected.as_raw_handle() as HANDLE, &mut pid) } != 0;
        let (read, write) = tokio::io::split(connected);
        Ok((read, write, (known && pid != 0).then_some(pid)))
    }
}

/// Pipe names vanish with their last handle.
pub fn remove_endpoint(_: &Path) {}

// --- Files -----------------------------------------------------------------

/// Default homes for state and config (XDG_STATE_HOME / XDG_CONFIG_HOME win).
pub fn data_dirs() -> (PathBuf, PathBuf) {
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| r"C:\".into());
    let local = std::env::var_os("LOCALAPPDATA").map_or_else(|| profile.join(r"AppData\Local"), PathBuf::from);
    let roaming = std::env::var_os("APPDATA").map_or_else(|| profile.join(r"AppData\Roaming"), PathBuf::from);
    (local, roaming)
}

/// Pipes live in their own namespace; names carry the user so two users'
/// cores never meet.
/// Pipe names: up to 256 characters.
pub const MAX_SOCKET_PATH: usize = 256;

/// Anyone can create a pipe under a guessable name first. The name therefore
/// carries a random salt kept beside the sessions' state (this user's folder;
/// the same for all sessions), which the server makes and clients only read.
fn salt_file(state: &Path) -> Option<PathBuf> {
    state.parent().map(|dir| dir.join("pipe-salt"))
}

fn valid_salt(s: &str) -> bool {
    s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn read_pipe_salt(state: &Path) -> Option<String> {
    let salt = std::fs::read_to_string(salt_file(state)?).ok()?.trim().to_string();
    valid_salt(&salt).then_some(salt)
}

/// Cores starting together take turns on this, so they end on one salt.
struct SaltLock(OwnedHandle);

impl SaltLock {
    fn take(file: &Path) -> io::Result<SaltLock> {
        // FNV-1a of the path: a short name for a mutex.
        let hash = file
            .as_os_str()
            .to_string_lossy()
            .to_lowercase()
            .bytes()
            .fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3));
        let name = wide(std::ffi::OsStr::new(&format!("Local\\h0x-core-pipe-salt-{hash:016x}")));
        unsafe {
            let handle = CreateMutexW(null(), 0, name.as_ptr());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let lock = SaltLock(OwnedHandle::from_raw_handle(handle as RawHandle));
            match WaitForSingleObject(handle, 10_000) {
                // An owner that died holding it leaves it to us too.
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(lock),
                _ => Err(io::Error::new(io::ErrorKind::TimedOut, "another core is making the pipe salt")),
            }
        }
    }
}

impl Drop for SaltLock {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0.as_raw_handle() as HANDLE) };
    }
}

/// Server side: make the salt once; a missing or damaged one is replaced.
/// Under a lock shared by every core of this user, a new salt is written to a
/// file of its own and renamed into place, so readers never see half of one
/// and the first core's stands.
pub fn ensure_pipe_salt(state: &Path) -> io::Result<()> {
    let Some(file) = salt_file(state).filter(|_| read_pipe_salt(state).is_none()) else {
        return Ok(());
    };
    let dir = file.parent().unwrap_or(state);
    std::fs::create_dir_all(dir)?;
    let _lock = SaltLock::take(&file)?;
    if read_pipe_salt(state).is_some() {
        return Ok(());
    }
    write_salt(state, &file)
}

fn write_salt(state: &Path, file: &Path) -> io::Result<()> {
    let dir = file.parent().unwrap_or(state);
    let tmp = dir.join(format!("pipe-salt.{}.tmp", crate::platform::random_hex()));
    std::fs::write(&tmp, crate::platform::random_hex())?;
    std::fs::rename(&tmp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Salts left behind: holders started under one still listen there.
fn old_salts(state: &Path) -> Option<PathBuf> {
    salt_file(state).map(|f| f.with_extension("old"))
}

/// `name` as holders from before a salt change have it.
pub fn older_names(state: &Path, name: &str) -> Vec<String> {
    // Damage costs only the lines it is on: the other salts may still be in use.
    let bytes = old_salts(state).and_then(|f| std::fs::read(f).ok()).unwrap_or_default();
    let old = String::from_utf8_lossy(&bytes);
    let Some(salt) = read_pipe_salt(state) else { return Vec::new() };
    old.lines().filter(|s| valid_salt(s) && name.contains(&salt)).map(|s| name.replace(&salt, s)).collect()
}

/// For a core holding its session's lock: a pipe already under its name is not
/// this session's core, so a new salt moves off it. Not while another session's
/// core runs: it is found by the salt they share.
pub fn leave_taken_name(state: &Path, socket: &Path) -> io::Result<()> {
    let taken = |e: io::Error| matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::TimedOut);
    let salted = unsalted(socket).is_some();
    if !salted || !connect_one(socket, Instant::now() + Duration::from_secs(1)).err().is_some_and(taken) {
        return Ok(());
    }
    let (Some(salt), Some(file), Some(old), Some(sessions)) =
        (read_pipe_salt(state), salt_file(state), old_salts(state), state.parent())
    else {
        return Ok(());
    };
    let _lock = SaltLock::take(&file)?;
    let runs = |session: std::fs::DirEntry| {
        let lock = std::fs::OpenOptions::new().write(true).open(session.path().join("core.lock"));
        session.path() != state && lock.is_ok_and(|f| !try_lock(&f))
    };
    if read_pipe_salt(state).as_ref() != Some(&salt) || std::fs::read_dir(sessions)?.flatten().any(runs) {
        return Ok(());
    }
    let mut kept = std::fs::OpenOptions::new().create(true).append(true).open(old)?;
    // On a line of its own, whatever the list ends in.
    writeln!(kept, "\n{salt}")?;
    write_salt(state, &file)
}

/// The name an older core (without the salt) listens on, for a salted one.
fn unsalted(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let (user, rest) = name.strip_prefix("h0x-core-")?.split_once('-')?;
    let (salt, rest) = rest.split_once('-')?;
    valid_salt(salt).then(|| path.with_file_name(format!("h0x-core-{user}-{rest}")))
}

/// Without a salt yet (no core of this version has run), the older name.
pub fn endpoints(state: &Path) -> (PathBuf, String) {
    let user: String =
        std::env::var("USERNAME").unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let salt = read_pipe_salt(state).map(|s| format!("{s}-")).unwrap_or_default();
    (PathBuf::from(r"\\.\pipe\"), format!("h0x-core-{user}-{salt}"))
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    if path.as_os_str().to_string_lossy().starts_with(r"\\.\pipe") {
        return Ok(());
    }
    std::fs::create_dir_all(path)
}

/// A new file with the user state directory's inherited permissions.
pub fn private_file(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().write(true).create_new(true).open(path)
}

pub fn try_lock(file: &File) -> bool {
    unsafe {
        let mut ov: OVERLAPPED = zeroed();
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        ) != 0
    }
}

/// Gives `new`, about to replace `old`, its access list, before it has any content.
pub fn keep_access(old: &Path, new: &File) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Security::*;
    let old = std::fs::OpenOptions::new().access_mode(READ_CONTROL).open(old)?;
    let old = old.as_raw_handle() as HANDLE;
    let mut n = 0u32;
    unsafe {
        GetKernelObjectSecurity(old, DACL_SECURITY_INFORMATION, null_mut(), 0, &mut n);
        let mut sd = vec![0usize; (n as usize).div_ceil(size_of::<usize>())];
        check(GetKernelObjectSecurity(old, DACL_SECURITY_INFORMATION, sd.as_mut_ptr().cast(), n, &mut n))?;
        let new = new.as_raw_handle() as HANDLE;
        match check(SetKernelObjectSecurity(new, DACL_SECURITY_INFORMATION, sd.as_mut_ptr().cast())) {
            // A file system without access lists.
            Err(e) if matches!(e.raw_os_error(), Some(1 | 50)) => Ok(()),
            set => set,
        }
    }
}

pub fn can_replace(_: &Path) -> bool {
    true
}

pub fn make_executable(_: &Path) -> io::Result<()> {
    Ok(())
}

/// The files of a release, as they sit beside h0x-core.exe.
const RELEASE: [&str; 4] =
    ["h0x-core.exe", r"conpty\conpty.dll", r"conpty\x64\OpenConsole.exe", r"h0x-core-tools\h0x-wt.exe"];

/// Puts the release whose h0x-core.exe is `from` where `dest`'s folder
/// is. Windows won't overwrite a running file but will rename one: every
/// file is staged and checked first, then each old one is moved aside and
/// the new one moved in; any failure moves everything back. Moved-aside
/// files go on the next update.
pub fn swap_in(from: &Path, dest: &Path, works: impl Fn(&Path) -> bool) -> io::Result<()> {
    let dir = dest.parent().ok_or_else(|| io::Error::other("no folder"))?;
    let src = from.parent().ok_or_else(|| io::Error::other("no folder"))?;
    let _lock = retry(|| {
        std::os::windows::fs::OpenOptionsExt::share_mode(
            std::fs::OpenOptions::new().create(true).truncate(false).write(true),
            0,
        )
        .open(dir.join(".update.lock"))
    })?;
    for leftover in [dir.to_path_buf(), dir.join("conpty"), dir.join(r"conpty\x64"), dir.join("h0x-core-tools")]
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
    {
        // Only what an update named: <release file>.<old|new|failed>-<pid>-<32 hex>.
        let name = leftover.file_name().to_string_lossy().to_ascii_lowercase();
        let tagged = |rest: &str| {
            rest.split_once('-').is_some_and(|(pid, hex)| {
                !pid.is_empty()
                    && pid.bytes().all(|b| b.is_ascii_digit())
                    && hex.len() == 32
                    && hex.bytes().all(|b| b.is_ascii_hexdigit())
            })
        };
        let ours = ["h0x-core.exe", "conpty.dll", "openconsole.exe", "h0x-wt.exe"]
            .iter()
            .flat_map(|f| ["old", "new", "failed"].map(|w| format!("{f}.{w}-")))
            .any(|prefix| name.strip_prefix(&prefix).is_some_and(tagged));
        if ours {
            let _ = std::fs::remove_file(leftover.path()); // still in use: next time
        }
    }
    let tag = format!("{}-{}", std::process::id(), crate::platform::random_hex());
    let aside = |p: &Path, what: &str| PathBuf::from(format!("{}.{what}-{tag}", p.display()));

    // (staged, final) pairs, all staged before anything moves. No staged file: the release has no
    // h0x-wt, so the installed one is moved away.
    let mut staged: Vec<(Option<PathBuf>, PathBuf)> = Vec::new();
    let regular = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file());
    let stage = |done: &mut Vec<(Option<PathBuf>, PathBuf)>| -> io::Result<()> {
        for rel in RELEASE {
            let (from, to) = (src.join(rel), dir.join(rel));
            if !regular(&from) {
                if rel == RELEASE[3] && std::fs::symlink_metadata(&to).is_ok() {
                    done.push((None, to));
                }
                continue; // a bare exe (an app's own build): its ConPTY stays
            }
            std::fs::create_dir_all(to.parent().unwrap())?;
            std::fs::copy(&from, aside(&to, "new"))?;
            done.push((Some(aside(&to, "new")), to));
        }
        Ok(())
    };
    let result = (|| {
        stage(&mut staged)?;
        if !staged.first().and_then(|(s, _)| s.as_deref()).is_some_and(works) {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        Ok(())
    })();
    let cleanup = |staged: &[(Option<PathBuf>, PathBuf)]| {
        staged.iter().filter_map(|(s, _)| s.as_ref()).for_each(|s| drop(std::fs::remove_file(s)))
    };
    if let Err(e) = result {
        cleanup(&staged);
        return Err(e);
    }

    // (final, moved-aside old) for each file swapped so far.
    let mut swapped: Vec<(PathBuf, Option<PathBuf>, bool)> = Vec::new();
    for (new, to) in &staged {
        let old = std::fs::symlink_metadata(to).is_ok().then(|| aside(to, "old"));
        let step = old.as_ref().map_or(Ok(()), |old| retry(|| std::fs::rename(to, old))).and_then(|_| {
            new.as_ref().map_or(Ok(()), |new| retry(|| std::fs::rename(new, to))).inspect_err(|_| {
                if let Some(old) = &old {
                    let _ = retry(|| std::fs::rename(old, to));
                }
            })
        });
        if let Err(e) = step {
            // Back as it was, with the same patience as going forward (a
            // scanner may be reading the file we just moved in). What can't
            // go back is said, and its old copy kept out of cleanup's reach.
            let mut stuck = Vec::new();
            for (to, old, placed) in swapped.iter().rev() {
                let moved = if *placed { retry(|| std::fs::rename(to, aside(to, "failed"))) } else { Ok(()) };
                if let Some(old) = old
                    && (moved.is_err() || retry(|| std::fs::rename(old, to)).is_err())
                {
                    let keep = aside(to, "keep");
                    let _ = std::fs::rename(old, &keep);
                    stuck.push(format!("{} (the previous one is {})", to.display(), keep.display()));
                }
            }
            cleanup(&staged);
            if !stuck.is_empty() {
                return Err(io::Error::other(format!("{e}; and could not put back {}", stuck.join(", "))));
            }
            return Err(e);
        }
        swapped.push((to.clone(), old, new.is_some()));
    }
    Ok(())
}

/// A file someone briefly holds (a scanner, an indexer): tried for 5 s.
fn retry<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let start = std::time::Instant::now();
    loop {
        match op() {
            // Access denied, sharing violation.
            Err(e)
                if matches!(e.raw_os_error(), Some(5 | 32)) && start.elapsed() < std::time::Duration::from_secs(5) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

pub fn file_identity(m: &std::fs::Metadata) -> String {
    use std::os::windows::fs::MetadataExt;
    format!("{}:{}:{}", m.creation_time(), m.last_write_time(), m.file_size())
}

// --- Processes -------------------------------------------------------------

/// Starts `cmd` with no console (no new process group: that would turn off
/// Ctrl+C for every program the holder starts), out of the job of
/// the terminal it was started from (ending that terminal won't end it),
/// stdin/stdout to NUL and stderr to `log`. It inherits only those two
/// handles: std's spawn hands down every inheritable one, and a pipe of an
/// ssh session living on in the daemon keeps that session from ending.
pub fn spawn_detached(cmd: Command, log: File) -> io::Result<()> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    for (k, v) in cmd.get_envs() {
        let k = k.to_string_lossy().into_owned();
        match v {
            Some(v) => env.insert(k, v.to_string_lossy().into_owned()),
            None => env.remove(&k),
        };
    }
    let parts: Vec<String> =
        std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| quote(&a.to_string_lossy())).collect();
    let mut line = wide(parts.join(" ").as_ref());
    let mut block = env_block(&env)?;
    let nul = std::fs::OpenOptions::new().read(true).write(true).open("NUL")?;
    unsafe {
        let handles = [nul.as_raw_handle() as HANDLE, log.as_raw_handle() as HANDLE];
        for h in handles {
            check(SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT))?;
        }
        let mut n = 0usize;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut n);
        let mut attrs = vec![0u8; n];
        let list = attrs.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        check(InitializeProcThreadAttributeList(list, 1, 0, &mut n))?;
        let set = UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            size_of_val(&handles),
            null_mut(),
            null(),
        );
        let mut si: STARTUPINFOEXW = zeroed();
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        si.lpAttributeList = list;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = handles[0];
        si.StartupInfo.hStdOutput = handles[0];
        si.StartupInfo.hStdError = handles[1];
        let mut pi: PROCESS_INFORMATION = zeroed();
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | DETACHED_PROCESS;
        let mut start = |flags| {
            CreateProcessW(
                null(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                flags,
                block.as_mut_ptr().cast(),
                null(),
                &si.StartupInfo,
                &mut pi,
            ) != 0
        };
        let mut started = set != 0 && start(flags | CREATE_BREAKAWAY_FROM_JOB);
        // A job that won't let us leave. Under ssh, one that kills on close
        // ends every terminal at logout: refuse. Elsewhere
        // (cargo, some launchers) stay in it and live as long as it does.
        if !started && set != 0 && GetLastError() == ERROR_ACCESS_DENIED {
            if std::env::var_os("SSH_CONNECTION").is_some() && job_kills_on_close() {
                DeleteProcThreadAttributeList(list);
                return Err(io::Error::other(
                    "this ssh session ends everything it started when you log out, and won't let h0x-core leave: start h0x-core once outside ssh (h0x-core server start in a local terminal), then ssh in",
                ));
            }
            started = start(flags);
        }
        let err = io::Error::last_os_error();
        DeleteProcThreadAttributeList(list);
        if !started {
            return Err(err);
        }
        CloseHandle(pi.hThread);
        // A process Windows could not give memory to dies at once: report its code.
        let mut code = 0u32;
        let died = WaitForSingleObject(pi.hProcess, 250) == WAIT_OBJECT_0
            && GetExitCodeProcess(pi.hProcess, &mut code) != 0
            && super::start_failed(Some(code as i32));
        CloseHandle(pi.hProcess);
        if died {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
    }
    Ok(())
}

/// Whether the job we run in (if any) ends its processes when it closes.
fn job_kills_on_close() -> bool {
    unsafe {
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        let ok = QueryInformationJobObject(
            null_mut(),
            JobObjectExtendedLimitInformation,
            (&raw mut limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        );
        ok != 0 && limits.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0
    }
}

pub fn parent_pid() -> u32 {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    unsafe {
        let me = GetCurrentProcessId();
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return 0;
        }
        let snap = OwnedHandle::from_raw_handle(snap as RawHandle);
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap.as_raw_handle() as HANDLE, &mut entry);
        while ok != 0 {
            if entry.th32ProcessID == me {
                return entry.th32ParentProcessID;
            }
            ok = Process32NextW(snap.as_raw_handle() as HANDLE, &mut entry);
        }
        0
    }
}

/// Whether a process with this pid is still running.
pub fn pid_alive(pid: u32) -> bool {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let handle = OwnedHandle::from_raw_handle(handle as RawHandle);
        let mut code = 0u32;
        GetExitCodeProcess(handle.as_raw_handle() as HANDLE, &mut code) != 0 && code == STILL_ACTIVE as u32
    }
}

/// Windows has no such sessions; a terminal's programs end with it.
pub fn session_of(_: u32) -> Option<u32> {
    None
}

/// Whether `pid` is `root` or runs below it, looking up to 64 parents in one process snapshot. Unknown parents: false.
pub fn descends_from(pid: u32, root: u32) -> bool {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    let mut parents = std::collections::HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let snap = OwnedHandle::from_raw_handle(snap as RawHandle);
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap.as_raw_handle() as HANDLE, &mut entry);
        while ok != 0 {
            parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            ok = Process32NextW(snap.as_raw_handle() as HANDLE, &mut entry);
        }
    }
    let mut at = pid;
    for _ in 0..=64 {
        if at == root {
            return true;
        }
        match parents.get(&at) {
            Some(&parent) if parent != 0 && parent != at => at = parent,
            _ => return false,
        }
    }
    false
}

pub fn exit_signal(_: &std::process::ExitStatus) -> Option<i32> {
    None
}

pub fn random_bytes(bytes: &mut [u8]) {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let status =
        unsafe { BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    assert_eq!(status, 0, "BCryptGenRandom failed");
}

/// SHA-256 as lowercase hex, by Windows (no sha256sum there).
pub fn sha256(bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
    let len = u32::try_from(bytes.len()).ok()?;
    let mut out = [0u8; 32];
    let status = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, bytes.as_ptr(), len, out.as_mut_ptr(), 32) };
    (status == 0).then(|| out.iter().map(|b| format!("{b:02x}")).collect())
}

/// No SIGTERM: planned restarts come through the API.
pub async fn termination() {
    std::future::pending::<()>().await
}

/// Seconds east of UTC on this computer at the Unix time `secs`.
pub fn utc_offset(secs: u64) -> i64 {
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
    };
    // FILETIME counts 100 ns steps from 1601.
    let ticks = secs.saturating_add(11_644_473_600).saturating_mul(10_000_000);
    let utc = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    // SAFETY: each call reads and writes only the values passed to it.
    unsafe {
        let (mut parts, mut there, mut local): (SYSTEMTIME, SYSTEMTIME, FILETIME) = (zeroed(), zeroed(), zeroed());
        if FileTimeToSystemTime(&utc, &mut parts) == 0
            || SystemTimeToTzSpecificLocalTime(null(), &parts, &mut there) == 0
            || SystemTimeToFileTime(&there, &mut local) == 0
        {
            return 0;
        }
        let local = u64::from(local.dwHighDateTime) << 32 | u64::from(local.dwLowDateTime);
        (local as i64 - ticks as i64) / 10_000_000
    }
}

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows".into()).to_lowercase()
}

/// This system's own id (MachineGuid, new on a sysprepped clone). None when unreadable.
pub fn machine_id() -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("reg")
        .args(["query", r"HKLM\SOFTWARE\Microsoft\Cryptography", "/v", "MachineGuid"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let line = text.lines().find(|l| l.contains("MachineGuid"))?;
    line.split_whitespace().last().map(String::from)
}

/// Windows has no SIGTERM handoff; a requested restart is bounded by its expiry.
pub fn boot_id() -> io::Result<Option<String>> {
    Ok(None)
}

// --- Terminals: ConPTY ----------------------------------------------------

type CreatePc = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> i32;
type ResizePc = unsafe extern "system" fn(HPCON, COORD) -> i32;
type ClosePc = unsafe extern "system" fn(HPCON);

struct ConPty {
    create: CreatePc,
    resize: ResizePc,
    close: ClosePc,
}

/// The ConPTY shipped beside h0x-core (`conpty\conpty.dll`): Windows' own drops
/// input escape sequences agents answer with. Windows' own if none is there.
/// A broken or incompatible one fails each start, never the process.
fn conpty() -> io::Result<&'static ConPty> {
    use windows_sys::Win32::System::LibraryLoader::*;
    static API: std::sync::OnceLock<Result<ConPty, String>> = std::sync::OnceLock::new();
    let api = API.get_or_init(|| {
        let bundled = std::env::current_exe()
            .ok()
            .and_then(|e| Some(e.parent()?.join(r"conpty\conpty.dll")))
            .filter(|p| p.is_file());
        let from = bundled.as_ref().map_or_else(|| "kernel32.dll".into(), |p| p.display().to_string());
        // SAFETY: the names are NUL-terminated wide strings that outlive the
        // calls; a loaded module stays loaded for the life of the process.
        let module = unsafe {
            match &bundled {
                Some(dll) => LoadLibraryW(wide(dll.as_os_str()).as_ptr()),
                None => GetModuleHandleW(wide("kernel32.dll".as_ref()).as_ptr()),
            }
        };
        if module.is_null() {
            return Err(format!("cannot load ConPTY from {from}: {}", io::Error::last_os_error()));
        }
        type Proc = unsafe extern "system" fn() -> isize;
        // SAFETY: `module` is loaded; each name is a C string literal.
        let get = |name: &std::ffi::CStr| {
            unsafe { GetProcAddress(module, name.as_ptr().cast()) }.ok_or_else(|| format!("{from} has no {name:?}"))
        };
        // SAFETY: these exports have exactly these signatures (consoleapi.h).
        unsafe {
            Ok(ConPty {
                create: std::mem::transmute::<Proc, CreatePc>(get(c"CreatePseudoConsole")?),
                resize: std::mem::transmute::<Proc, ResizePc>(get(c"ResizePseudoConsole")?),
                close: std::mem::transmute::<Proc, ClosePc>(get(c"ClosePseudoConsole")?),
            })
        }
    });
    api.as_ref().map_err(|e| io::Error::other(e.clone()))
}

/// Closes once: when its program ended (so the last output arrives and its
/// reader ends), or when the terminal is let go.
struct PseudoConsole(std::sync::Mutex<Option<usize>>);

impl PseudoConsole {
    fn close(&self) {
        // Not under the lock: Windows may hold the call until the output is read.
        let hpc = self.0.lock().unwrap_or_else(|p| p.into_inner()).take();
        // A console exists only if ConPTY loaded.
        if let Some(hpc) = hpc
            && let Ok(api) = conpty()
        {
            unsafe { (api.close)(hpc as HPCON) };
        }
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        self.close();
    }
}

/// A program on its own pseudo console, everything it starts in one job.
pub struct Pty {
    console: Arc<PseudoConsole>,
    input: File,
    output: File,
    job: OwnedHandle,
    pid: u32,
}

pub struct Process {
    pid: u32,
    handle: OwnedHandle,
    console: Arc<PseudoConsole>,
}

impl Process {
    pub fn id(&self) -> u32 {
        self.pid
    }
}

/// `program` as Windows starts it: found on PATH with PATHEXT, batch files
/// through cmd (npm installs agents as `.cmd` shims).
fn command_line(argv: &[String], env: &BTreeMap<String, String>) -> io::Result<Vec<u16>> {
    let program = argv.first().ok_or_else(|| io::Error::other("empty argv"))?;
    let path = env.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")).map(|(_, v)| v.clone()).unwrap_or_default();
    let exts = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATHEXT"))
        .map_or(".COM;.EXE;.BAT;.CMD".into(), |(_, v)| v.clone());
    let found = resolve(program, &path, &exts)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{program}: not found on PATH")))?;
    let ext = found.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if ext == "cmd" || ext == "bat" {
        return batch_line(&found, &argv[1..]).map(|l| wide(l.as_ref()));
    }
    if super::is_shell_line(argv) {
        return Ok(wide(format!("{} /d /s /c \"{}\"", quote(&found.display().to_string()), argv[4]).as_ref()));
    }
    let line: Vec<String> =
        std::iter::once(found.display().to_string()).chain(argv[1..].iter().cloned()).map(|a| quote(&a)).collect();
    Ok(wide(line.join(" ").as_ref()))
}

/// The system's own cmd.exe, by its full path.
fn system_cmd() -> io::Result<String> {
    let mut folder = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(folder.as_mut_ptr(), folder.len() as u32) } as usize;
    match folder.get(..len).filter(|f| !f.is_empty()) {
        Some(folder) => Ok(format!("{}\\cmd.exe", String::from_utf16_lossy(folder))),
        None => Err(io::Error::other("cannot find the Windows system folder")),
    }
}

/// A .cmd/.bat (how npm installs agents) runs through cmd, which reads
/// `& | < > ^ %` itself: each argument is quoted, `"` doubled and `%`
/// defused, so a prompt arrives as one literal argument (the scheme Rust's
/// std uses since BatBadBut). cmd can't carry a line break in an argument.
fn batch_line(script: &Path, args: &[String]) -> io::Result<String> {
    let mut line = format!("\"{}\" /e:ON /v:OFF /d /c \"\"{}\"", system_cmd()?, script.display());
    for arg in args {
        if arg.contains(['\r', '\n', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a batch file: it can't take an argument with a line break", script.display()),
            ));
        }
        let plain =
            |c: char| c.is_ascii_alphanumeric() || r"#$*+-./:?@\_".contains(c) || !c.is_ascii() && !c.is_control();
        let quoted = arg.is_empty() || arg.ends_with('\\') || !arg.chars().all(plain);
        line.push(' ');
        if quoted {
            line.push('"');
        }
        let mut slashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => slashes += 1,
                '"' => {
                    line.push_str(&"\\".repeat(slashes));
                    line.push('"'); // doubled
                    slashes = 0;
                }
                // `%cd:~,%` expands to nothing, so `%VAR%` can't pair up.
                '%' => {
                    line.push_str("%%cd:~,");
                    slashes = 0;
                }
                _ => slashes = 0,
            }
            line.push(c);
        }
        if quoted {
            line.push_str(&"\\".repeat(slashes));
            line.push('"');
        }
    }
    line.push('"');
    Ok(line)
}

pub(crate) fn resolve(program: &str, path: &str, exts: &str) -> Option<PathBuf> {
    let with_exts = |base: PathBuf| -> Option<PathBuf> {
        if base.extension().is_some() && base.is_file() {
            return Some(base);
        }
        exts.split(';')
            .filter(|e| !e.is_empty())
            .map(|e| PathBuf::from(format!("{}{e}", base.display())))
            .find(|p| p.is_file())
    };
    let p = Path::new(program);
    if p.components().count() > 1 || p.is_absolute() {
        return with_exts(p.to_path_buf());
    }
    std::env::split_paths(path).find_map(|dir| with_exts(dir.join(program)))
}

/// One argument as Windows' command line parsing reads it back.
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.into();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(slashes * 2 + 1));
                out.push('"');
                slashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(slashes));
                out.push(c);
                slashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}

fn env_block(env: &BTreeMap<String, String>) -> io::Result<Vec<u16>> {
    let mut block: Vec<u16> = Vec::new();
    for (k, v) in env {
        // A block can't hold these. A leading `=` is Windows' own (`=C:`).
        if k.is_empty() || k.contains('\0') || k.chars().skip(1).any(|c| c == '=') || v.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("environment variable {k:?}: no zero character, and no `=` in its name"),
            ));
        }
        block.extend(format!("{k}={v}").encode_utf16());
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// The name the core finds a terminal's job by, from its first program's id.
fn job_name(root: u32) -> Vec<u16> {
    wide(format!(r"Global\h0x-core-terminal-{root}").as_ref())
}

/// The job of a new terminal. Everything it starts goes with it: killed when the
/// job's last handle closes (us, or the holder dying). Breakaway lets h0x-core's
/// own core and holders, started from inside, outlive it.
fn terminal_job(root: u32, process: &OwnedHandle) -> io::Result<OwnedHandle> {
    unsafe {
        let name = job_name(root);
        let mut job = CreateJobObjectW(null(), name.as_ptr());
        // Still held from an earlier program with this id: never share it.
        if !job.is_null() && GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(job);
            job = CreateJobObjectW(null(), null());
        }
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(job as RawHandle);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        check(SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ))?;
        check(AssignProcessToJobObject(job.as_raw_handle() as HANDLE, process.as_raw_handle() as HANDLE))?;
        Ok(job)
    }
}

/// Whether one of `pids` is in the job of a terminal whose first program is in
/// `roots`, also when its parents are gone. An older holder's job has no name.
/// Anything unreadable: true.
pub fn in_terminal_job(pids: &[u32], roots: &[u32]) -> bool {
    const QUERY: u32 = 0x0004; // JOB_OBJECT_QUERY
    roots.iter().any(|&root| unsafe {
        let job = OpenJobObjectW(QUERY, 0, job_name(root).as_ptr());
        if job.is_null() {
            return GetLastError() != ERROR_FILE_NOT_FOUND;
        }
        let job = OwnedHandle::from_raw_handle(job as RawHandle);
        pids.iter().any(|&pid| {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return true;
            }
            let process = OwnedHandle::from_raw_handle(process as RawHandle);
            let mut inside = 0;
            let asked = IsProcessInJob(process.as_raw_handle() as HANDLE, job.as_raw_handle() as HANDLE, &mut inside);
            asked == 0 || inside != 0
        })
    })
}

/// The parent of `pid`, if it is alive and is the app.
pub fn app_parent(pid: u32) -> Option<u32> {
    super::windows_foreground::app_parent(pid)
}

pub fn spawn_pty(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: &str,
    cols: u16,
    rows: u16,
) -> io::Result<(Pty, Process)> {
    let mut cmd = command_line(argv, env)?;
    let mut block = env_block(env)?;
    let cwd = wide(cwd.as_ref());
    unsafe {
        // Ctrl+C ignored is inherited (an ssh session sets it): the program
        // inherits ours, so take Ctrl+C again.
        SetConsoleCtrlHandler(None, 0);
        let (mut in_r, mut in_w, mut out_r, mut out_w) = (null_mut(), null_mut(), null_mut(), null_mut());
        check(CreatePipe(&mut in_r, &mut in_w, null(), 0))?;
        check(CreatePipe(&mut out_r, &mut out_w, null(), 0))?;
        let (in_r, input, output, out_w) = (
            OwnedHandle::from_raw_handle(in_r as RawHandle),
            File::from_raw_handle(in_w as RawHandle),
            File::from_raw_handle(out_r as RawHandle),
            OwnedHandle::from_raw_handle(out_w as RawHandle),
        );
        let mut hpc: HPCON = 0;
        let hr = (conpty()?.create)(
            COORD { X: cols as i16, Y: rows as i16 },
            in_r.as_raw_handle() as HANDLE,
            out_w.as_raw_handle() as HANDLE,
            0,
            &mut hpc,
        );
        if hr != 0 {
            return Err(io::Error::other(format!("CreatePseudoConsole failed: {hr:#x}")));
        }
        let console = Arc::new(PseudoConsole(std::sync::Mutex::new(Some(hpc as usize))));

        let mut n = 0usize;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut n);
        let mut attrs = vec![0u8; n];
        let list = attrs.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        check(InitializeProcThreadAttributeList(list, 1, 0, &mut n))?;
        check(UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            hpc as *const c_void,
            size_of::<HPCON>(),
            null_mut(),
            null(),
        ))?;
        let mut si: STARTUPINFOEXW = zeroed();
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        si.lpAttributeList = list;
        // Otherwise it inherits the holder's own stdio and writes there, not
        // into the pseudo console.
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        let mut pi: PROCESS_INFORMATION = zeroed();
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;
        let started = CreateProcessW(
            null(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            flags,
            block.as_mut_ptr().cast(),
            cwd.as_ptr(),
            &si.StartupInfo,
            &mut pi,
        );
        DeleteProcThreadAttributeList(list);
        check(started)?;
        let handle = OwnedHandle::from_raw_handle(pi.hProcess as RawHandle);
        let thread = OwnedHandle::from_raw_handle(pi.hThread as RawHandle);
        // Unjobbed, it would outlive the core: end it, still suspended, instead.
        let job = match terminal_job(pi.dwProcessId, &handle) {
            Ok(job) => job,
            Err(e) => {
                TerminateProcess(handle.as_raw_handle() as HANDLE, 1);
                return Err(e);
            }
        };
        ResumeThread(thread.as_raw_handle() as HANDLE);
        // The console holds its own ends now.
        drop((in_r, out_w));
        let process = Process { pid: pi.dwProcessId, handle, console: console.clone() };
        Ok((Pty { console, input, output, job, pid: pi.dwProcessId }, process))
    }
}

impl Pty {
    pub fn reader(&self) -> io::Result<File> {
        self.output.try_clone()
    }

    pub fn writer(&self) -> io::Result<File> {
        self.input.try_clone()
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        if let Some(hpc) = *self.console.0.lock().unwrap_or_else(|p| p.into_inner())
            && let Ok(api) = conpty()
        {
            unsafe { (api.resize)(hpc as HPCON, COORD { X: cols as i16, Y: rows as i16 }) };
        }
    }

    /// No process groups on a pseudo console: a known shell's newest child,
    /// else the terminal's first process.
    pub fn foreground(&self) -> i32 {
        super::windows_foreground::in_front(self.job.as_raw_handle() as HANDLE, self.pid) as i32
    }

    /// Ctrl+C through the console for an interrupt, its close for a hangup;
    /// anything harder ends the whole job.
    pub fn signal(&self, pid: u32, signal: i32) {
        match signal {
            super::signal::INT => {
                let _ = (&self.input).write_all(b"\x03");
            }
            super::signal::HUP => self.hang_up(pid),
            _ => {
                unsafe { TerminateJobObject(self.job.as_raw_handle() as HANDLE, 1) };
            }
        }
    }

    /// Closing the console sends every program attached to it CTRL_CLOSE_EVENT.
    pub fn hang_up(&self, _pid: u32) {
        let console = self.console.clone();
        // The close may wait until the output is read, and the reader may wait for the caller.
        std::thread::spawn(move || console.close());
    }
}

/// Waits for it to end: (exit code, no signal on Windows). Then closes its
/// console, so its last output arrives and the reader ends.
pub fn wait(child: &mut Process) -> io::Result<(Option<i32>, Option<i32>)> {
    unsafe {
        WaitForSingleObject(child.handle.as_raw_handle() as HANDLE, INFINITE);
        let mut code = 0u32;
        check(GetExitCodeProcess(child.handle.as_raw_handle() as HANDLE, &mut code))?;
        child.console.close();
        Ok((Some(code as i32), None))
    }
}

// --- The console (attach, picker) --------------------------------------------

pub mod console {
    use super::*;

    static TERMINATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    unsafe extern "system" fn on_ctrl(_: u32) -> BOOL {
        TERMINATED.store(true, std::sync::atomic::Ordering::SeqCst);
        1
    }

    /// Ctrl+Break, closing the window, logoff: a flag the input loop sees, so
    /// the console is given back.
    pub fn catch_termination() {
        unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };
    }

    pub fn terminated() -> bool {
        TERMINATED.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn std(which: STD_HANDLE) -> HANDLE {
        unsafe { GetStdHandle(which) }
    }

    /// Keys as VT bytes in, VT sequences out, nothing cooked.
    pub struct RawMode(Option<(u32, u32, u32, u32)>);

    impl RawMode {
        pub fn enter() -> RawMode {
            unsafe {
                let (mut input, mut output) = (0u32, 0u32);
                if GetConsoleMode(std(STD_INPUT_HANDLE), &mut input) == 0
                    || GetConsoleMode(std(STD_OUTPUT_HANDLE), &mut output) == 0
                {
                    return RawMode(None);
                }
                let (cp_out, cp_in) = (GetConsoleOutputCP(), GetConsoleCP());
                let raw_in = (input & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                    | ENABLE_VIRTUAL_TERMINAL_INPUT;
                SetConsoleMode(std(STD_INPUT_HANDLE), raw_in);
                SetConsoleMode(
                    std(STD_OUTPUT_HANDLE),
                    output | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN,
                );
                // Both ways: keys are read as bytes in the input code page,
                // and the program's console takes UTF-8.
                SetConsoleOutputCP(65001);
                SetConsoleCP(65001);
                RawMode(Some((input, output, cp_out, cp_in)))
            }
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            if let Some((input, output, cp_out, cp_in)) = self.0 {
                unsafe {
                    SetConsoleMode(std(STD_INPUT_HANDLE), input);
                    SetConsoleMode(std(STD_OUTPUT_HANDLE), output);
                    SetConsoleOutputCP(cp_out);
                    SetConsoleCP(cp_in);
                }
            }
        }
    }

    pub fn stdin() -> std::mem::ManuallyDrop<File> {
        std::mem::ManuallyDrop::new(unsafe { File::from_raw_handle(std(STD_INPUT_HANDLE) as RawHandle) })
    }

    pub fn stdout() -> std::mem::ManuallyDrop<File> {
        std::mem::ManuallyDrop::new(unsafe { File::from_raw_handle(std(STD_OUTPUT_HANDLE) as RawHandle) })
    }

    pub fn out(bytes: &[u8]) {
        let _ = stdout().write_all(bytes);
    }

    pub fn window_size() -> (u16, u16) {
        unsafe {
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = zeroed();
            if GetConsoleScreenBufferInfo(std(STD_OUTPUT_HANDLE), &mut info) != 0 {
                let w = info.srWindow;
                return ((w.Right - w.Left + 1) as u16, (w.Bottom - w.Top + 1) as u16);
            }
        }
        (80, 24)
    }

    /// Waits up to `ms` for keys; returns what arrived (empty: nothing yet,
    /// None: input closed). Console events that aren't keys (focus, resize,
    /// mouse) wake the wait without bytes: those are taken off and skipped.
    pub fn read_stdin(ms: i32) -> Option<Vec<u8>> {
        unsafe {
            let h = std(STD_INPUT_HANDLE);
            if WaitForSingleObject(h, ms.max(0) as u32) != WAIT_OBJECT_0 {
                return Some(Vec::new());
            }
            let mut mode = 0u32;
            if GetConsoleMode(h, &mut mode) != 0 {
                let mut events: [INPUT_RECORD; 32] = zeroed();
                let mut n = 0u32;
                if PeekConsoleInputW(h, events.as_mut_ptr(), events.len() as u32, &mut n) == 0 {
                    return None;
                }
                // Shift, Ctrl, Alt, Win or a lock key alone type nothing, and
                // ReadFile would wait for a key that does. (Arrows count: VT
                // mode turns them into bytes as they are read.)
                let modifier = |vk: u16| matches!(vk, 0x10..=0x12 | 0x14 | 0x5B | 0x5C | 0x90 | 0x91 | 0xA0..=0xA5);
                let key = events[..n as usize].iter().any(|e| {
                    e.EventType == KEY_EVENT as u16
                        && e.Event.KeyEvent.bKeyDown != 0
                        && !modifier(e.Event.KeyEvent.wVirtualKeyCode)
                });
                if !key {
                    ReadConsoleInputW(h, events.as_mut_ptr(), n, &mut n);
                    return Some(Vec::new());
                }
            }
            let mut buf = [0u8; 8192];
            let mut got = 0u32;
            if ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, &mut got, null_mut()) == 0 || got == 0 {
                return None;
            }
            Some(buf[..got as usize].to_vec())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RELEASE, endpoints, ensure_pipe_salt, read_pipe_salt, unsalted};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    #[test]
    fn a_pipe_we_create_is_one_we_may_connect_to() {
        let name = format!(r"\\.\pipe\h0x-core-test-{}", crate::platform::random_hex());
        let _listener = super::listen(Path::new(&name)).unwrap();
        super::connect(Path::new(&name)).unwrap();
    }

    #[test]
    fn shutdown_wakes_reads_even_when_none_was_pending() {
        for read_first in [false, true] {
            let path = PathBuf::from(format!(r"\\.\pipe\h0x-core-test-{}", crate::platform::random_hex()));
            let listener = super::listen(&path).unwrap();
            let mut client = super::connect(&path).unwrap();
            let mut server = listener.accept().unwrap();
            if read_first {
                server.write_all(b"x").unwrap();
                let mut byte = [0];
                client.read_exact(&mut byte).unwrap();
                assert_eq!(&byte, b"x");
            }
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let (send, recv) = std::sync::mpsc::channel();
            std::thread::spawn(move || send.send(client.read(&mut [0])));
            assert_eq!(recv.recv_timeout(Duration::from_secs(2)).unwrap().unwrap(), 0);
        }
    }

    #[test]
    fn a_shut_down_end_stays_at_eof_for_pending_and_later_reads() {
        let path = PathBuf::from(format!(r"\\.\pipe\h0x-core-test-{}", crate::platform::random_hex()));
        let listener = super::listen(&path).unwrap();
        let client = super::connect(&path).unwrap();
        let mut server = listener.accept().unwrap();
        let reader = client.try_clone().unwrap();
        let (send, recv) = std::sync::mpsc::channel();
        let pending = std::thread::spawn(move || {
            let mut reader = reader;
            let mut buf = [0u8; 16];
            send.send(reader.read(&mut buf)).unwrap();
            reader
        });
        // The read is waiting when the end is shut down.
        std::thread::sleep(Duration::from_millis(100));
        client.shutdown(std::net::Shutdown::Both).unwrap();
        client.shutdown(std::net::Shutdown::Both).unwrap(); // twice is harmless
        assert_eq!(recv.recv_timeout(Duration::from_secs(2)).unwrap().unwrap(), 0);
        let mut reader = pending.join().unwrap();
        // Data the other side sends afterwards does not undo the end.
        let _ = server.write_all(b"late");
        for _ in 0..3 {
            assert_eq!(reader.read(&mut [0u8; 4]).unwrap(), 0, "EOF stays signalled");
        }
        let mut empty: [u8; 0] = [];
        assert_eq!(reader.read(&mut empty).unwrap(), 0);
    }

    #[test]
    fn a_release_ships_h0x_core_exe_and_no_hc_alias() {
        assert_eq!(RELEASE[0], "h0x-core.exe");
        assert!(RELEASE.iter().all(|f| !f.contains("hc.exe") && !f.contains("herdr")), "{RELEASE:?}");
        let root = std::env::temp_dir().join(format!("h0x-core-salt-{}", crate::platform::random_hex()));
        let state = root.join("h0x-core").join("session");
        // No salt yet (a client before any server): the older name, and nothing created.
        let (namespace, prefix) = endpoints(&state);
        assert_eq!(namespace, PathBuf::from(r"\\.\pipe\"));
        let user = prefix.strip_prefix("h0x-core-").and_then(|p| p.strip_suffix('-')).expect(&prefix);
        assert!(user.chars().all(|c| c.is_ascii_alphanumeric()), "{prefix:?}");
        assert!(!root.exists(), "a client made the salt");
        ensure_pipe_salt(&state).unwrap();
        let (_, prefix) = endpoints(&state);
        let (_, salt) =
            prefix.strip_prefix("h0x-core-").and_then(|p| p.strip_suffix('-')).unwrap().rsplit_once('-').unwrap();
        assert_eq!(salt.len(), 32, "{prefix:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_pipe_salt_is_made_once_read_back_and_replaced_when_damaged() {
        let root = std::env::temp_dir().join(format!("h0x-core-salt-{}", crate::platform::random_hex()));
        let state = root.join("h0x-core").join("session");
        let file = root.join("h0x-core").join("pipe-salt");
        assert_eq!(read_pipe_salt(&state), None);
        ensure_pipe_salt(&state).unwrap();
        let first = read_pipe_salt(&state).unwrap();
        ensure_pipe_salt(&state).unwrap();
        assert_eq!(read_pipe_salt(&state), Some(first), "a second call keeps the file");
        assert_eq!(endpoints(&state).1, endpoints(&state).1);
        for damaged in ["", "short", "zz".repeat(16).as_str(), "ab".repeat(17).as_str()] {
            std::fs::write(&file, damaged).unwrap();
            assert_eq!(read_pipe_salt(&state), None, "{damaged:?}");
            ensure_pipe_salt(&state).unwrap();
            let fresh = read_pipe_salt(&state).expect(damaged);
            assert_ne!(fresh, damaged);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_salted_name_falls_back_to_the_older_one_and_only_that() {
        let salt = "ab".repeat(16);
        let salted = PathBuf::from(format!(r"\\.\pipe\h0x-core-vijay-{salt}-default.sock"));
        assert_eq!(unsalted(&salted), Some(PathBuf::from(r"\\.\pipe\h0x-core-vijay-default.sock")));
        let holder = PathBuf::from(format!(r"\\.\pipe\h0x-core-vijay-{salt}-default.holder.sock"));
        assert_eq!(unsalted(&holder), Some(PathBuf::from(r"\\.\pipe\h0x-core-vijay-default.holder.sock")));
        assert_eq!(unsalted(Path::new(r"\\.\pipe\h0x-core-vijay-default.sock")), None);
        assert_eq!(unsalted(Path::new(r"\\.\pipe\other")), None);
        // A client of this version reaches a core that still listens on the older name.
        let tag = crate::platform::random_hex();
        let older = PathBuf::from(format!(r"\\.\pipe\h0x-core-fallback-{tag}.sock"));
        let wanted = PathBuf::from(format!(r"\\.\pipe\h0x-core-fallback-{salt}-{tag}.sock"));
        assert!(super::connect(&wanted).is_err(), "nothing listens yet");
        let _listener = super::listen(&older).unwrap();
        super::connect(&wanted).unwrap();
    }

    #[test]
    fn only_a_well_formed_salted_name_has_an_older_one() {
        let salt = "0123456789abcdef".repeat(2);
        // A user name with no letters left (USERNAME empty or all symbols).
        let empty_user = PathBuf::from(format!(r"\\.\pipe\h0x-core--{salt}-s.sock"));
        assert_eq!(unsalted(&empty_user), Some(PathBuf::from(r"\\.\pipe\h0x-core--s.sock")));
        // Session names may hold dashes of their own.
        let dashed = PathBuf::from(format!(r"\\.\pipe\h0x-core-vijay-{salt}-my-session-2.sock"));
        assert_eq!(unsalted(&dashed), Some(PathBuf::from(r"\\.\pipe\h0x-core-vijay-my-session-2.sock")));
        // One character short or long, or not hex: not a salt.
        for bad in [&salt[1..], &format!("{salt}0"), &"g".repeat(32)] {
            let name = PathBuf::from(format!(r"\\.\pipe\h0x-core-vijay-{bad}-s.sock"));
            assert_eq!(unsalted(&name), None, "{bad}");
        }
        assert_eq!(unsalted(Path::new("")), None);
        assert_eq!(unsalted(Path::new(r"\\.\pipe\")), None);
        assert_eq!(unsalted(Path::new(&format!(r"\\.\pipe\other-vijay-{salt}-s.sock"))), None);
    }

    #[test]
    fn a_salt_with_surrounding_whitespace_is_read_and_kept() {
        let root = std::env::temp_dir().join(format!("h0x-core-salt-{}", crate::platform::random_hex()));
        let state = root.join("h0x-core").join("session");
        let file = root.join("h0x-core").join("pipe-salt");
        std::fs::create_dir_all(&state).unwrap();
        let salt = "ABCDEF0123456789".repeat(2);
        std::fs::write(&file, format!("  {salt}\r\n")).unwrap();
        assert_eq!(read_pipe_salt(&state), Some(salt.clone()));
        ensure_pipe_salt(&state).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), format!("  {salt}\r\n"), "a valid salt was rewritten");
        assert!(endpoints(&state).1.ends_with(&format!("-{salt}-")), "{:?}", endpoints(&state).1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_state_without_a_parent_gets_no_salt_and_the_older_name() {
        let state = Path::new("");
        assert_eq!(read_pipe_salt(state), None);
        ensure_pipe_salt(state).unwrap();
        let (_, prefix) = endpoints(state);
        let user = prefix.strip_prefix("h0x-core-").and_then(|p| p.strip_suffix('-')).expect(&prefix);
        assert!(!user.contains('-'), "{prefix:?}");
    }

    #[test]
    fn a_salt_that_cannot_be_read_or_replaced_fails_the_server_and_leaves_clients_on_the_older_name() {
        let root = std::env::temp_dir().join(format!("h0x-core-salt-{}", crate::platform::random_hex()));
        let state = root.join("h0x-core").join("session");
        let file = root.join("h0x-core").join("pipe-salt");
        // A directory where the salt file belongs: unreadable, and remove_file can't take it.
        std::fs::create_dir_all(file.join("inside")).unwrap();
        assert_eq!(read_pipe_salt(&state), None);
        assert!(ensure_pipe_salt(&state).is_err(), "a server would listen on a name no client can find");
        assert!(file.join("inside").is_dir(), "the directory was removed");
        let (_, prefix) = endpoints(&state);
        let user = prefix.strip_prefix("h0x-core-").and_then(|p| p.strip_suffix('-')).expect(&prefix);
        assert!(!user.contains('-'), "{prefix:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cores_starting_at_once_all_end_on_one_salt() {
        let root = std::env::temp_dir().join(format!("h0x-core-salt-{}", crate::platform::random_hex()));
        for round in 0..20 {
            let state = root.join(round.to_string()).join("h0x-core").join("session");
            let file = state.parent().unwrap().join("pipe-salt");
            // Half the rounds race to replace a damaged salt, half to make the first one.
            if round % 2 == 1 {
                std::fs::create_dir_all(state.parent().unwrap()).unwrap();
                std::fs::write(&file, "damaged").unwrap();
            }
            let start = std::sync::Arc::new(std::sync::Barrier::new(8));
            let cores: Vec<_> = (0..8)
                .map(|_| {
                    let (start, state) = (start.clone(), state.clone());
                    std::thread::spawn(move || {
                        start.wait();
                        ensure_pipe_salt(&state).map(|()| read_pipe_salt(&state))
                    })
                })
                .collect();
            let seen: Vec<_> = cores.into_iter().map(|c| c.join().unwrap()).collect();
            let kept = read_pipe_salt(&state).unwrap_or_else(|| panic!("round {round}: no salt left"));
            for got in seen {
                let got = got.unwrap_or_else(|e| panic!("round {round}: a core failed to start: {e}"));
                assert_eq!(got.as_deref(), Some(kept.as_str()), "round {round}: a core named another pipe");
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_older_name_that_cannot_be_used_is_ignored_so_the_salted_core_can_start() {
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};
        let tag = crate::platform::random_hex();
        let salt = "ef".repeat(16);
        let older = PathBuf::from(format!(r"\\.\pipe\h0x-core-squat-{tag}.sock"));
        let wanted = PathBuf::from(format!(r"\\.\pipe\h0x-core-squat-{salt}-{tag}.sock"));
        // Someone holds the older name with its only instance taken: unusable.
        let name = super::wide(older.as_os_str());
        let h = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                512,
                512,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(h, windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE);
        let _squatter = unsafe {
            <std::os::windows::io::OwnedHandle as std::os::windows::io::FromRawHandle>::from_raw_handle(h as _)
        };
        let _taken = super::connect(&older).unwrap();
        let err = super::connect(&wanted).map(|_| ()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
        // A working older core is still found while an update is in progress.
        let other = PathBuf::from(format!(r"\\.\pipe\h0x-core-update-{tag}.sock"));
        let wanted = PathBuf::from(format!(r"\\.\pipe\h0x-core-update-{salt}-{tag}.sock"));
        let _listener = super::listen(&other).unwrap();
        super::connect(&wanted).unwrap();
    }

    #[test]
    fn with_neither_name_served_the_client_gets_not_found_so_it_starts_a_core() {
        let tag = crate::platform::random_hex();
        let salt = "0a".repeat(16);
        let wanted = PathBuf::from(format!(r"\\.\pipe\h0x-core-absent-{salt}-{tag}.sock"));
        let err = super::connect(&wanted).map(|_| ()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
        // A name without a salt has no older one to try: its own NotFound stands.
        let plain = PathBuf::from(format!(r"\\.\pipe\h0x-core-absent-{tag}.sock"));
        let err = super::connect(&plain).map(|_| ()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
    }

    #[test]
    fn a_salted_pipe_that_answers_with_an_error_is_not_swapped_for_the_older_name() {
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};
        let tag = crate::platform::random_hex();
        let salt = "cd".repeat(16);
        let older = PathBuf::from(format!(r"\\.\pipe\h0x-core-busy-{tag}.sock"));
        let wanted = PathBuf::from(format!(r"\\.\pipe\h0x-core-busy-{salt}-{tag}.sock"));
        let _older = super::listen(&older).unwrap();
        // The salted name exists with its only instance taken: busy, not missing.
        let name = super::wide(wanted.as_os_str());
        let h = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                512,
                512,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(h, windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE);
        let _server = unsafe {
            <std::os::windows::io::OwnedHandle as std::os::windows::io::FromRawHandle>::from_raw_handle(h as _)
        };
        let _taken = super::connect(&wanted).unwrap();
        let busy = super::connect(&wanted).map(|_| ()).unwrap_err();
        assert_eq!(busy.kind(), std::io::ErrorKind::TimedOut, "{busy}");
    }

    #[test]
    fn only_this_account_and_administrators_count_as_the_owner_of_a_pipe() {
        use windows_sys::Win32::Security::*;
        let sid = |kind| {
            let mut sid = vec![0u32; 17];
            let mut n = 68u32;
            assert_ne!(unsafe { CreateWellKnownSid(kind, std::ptr::null_mut(), sid.as_mut_ptr().cast(), &mut n) }, 0);
            sid
        };
        let me = unsafe { super::token_user(super::GetCurrentProcess()) }.unwrap();
        let me = super::user_sid(&me);
        assert!(super::is_ours(me, me));
        assert!(super::is_ours(sid(WinBuiltinAdministratorsSid).as_mut_ptr().cast(), me));
        for other in [WinWorldSid, WinLocalServiceSid, WinBuiltinUsersSid] {
            assert!(!super::is_ours(sid(other).as_mut_ptr().cast(), me), "{other}");
        }
    }

    /// A pipe under `path` with one instance, which a client has taken.
    fn busy_pipe(path: &Path) -> (super::OwnedHandle, super::Stream) {
        use std::os::windows::io::FromRawHandle;
        let name = super::wide(path.as_os_str());
        let h = unsafe {
            super::CreateNamedPipeW(
                name.as_ptr(),
                super::PIPE_ACCESS_DUPLEX,
                super::PIPE_TYPE_BYTE,
                1,
                512,
                512,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(h, super::INVALID_HANDLE_VALUE);
        let server = unsafe { super::OwnedHandle::from_raw_handle(h as _) };
        (server, super::connect(path).unwrap())
    }

    #[test]
    fn busy_pipes_share_one_wait() {
        let pipes: Vec<_> = (0..3)
            .map(|_| PathBuf::from(format!(r"\\.\pipe\h0x-core-held-{}.sock", crate::platform::random_hex())))
            .collect();
        let _held: Vec<_> = pipes.iter().map(|p| busy_pipe(p)).collect();
        let start = std::time::Instant::now();
        let until = start + std::time::Duration::from_millis(500);
        for pipe in &pipes {
            let e = super::connect_by(pipe, until).map(|_| ()).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(2), "{:?}", start.elapsed());
    }

    #[test]
    fn a_taken_salted_name_is_left_for_a_new_salt_unless_another_session_runs() {
        let root = std::env::temp_dir().join(format!("h0x-core-salt-{}", crate::platform::random_hex()));
        let state = root.join("h0x-core").join("default");
        let other = root.join("h0x-core").join("other");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        ensure_pipe_salt(&state).unwrap();
        let salt = read_pipe_salt(&state).unwrap();
        let socket = PathBuf::from(format!(r"\\.\pipe\h0x-core-t-{salt}-{}.sock", crate::platform::random_hex()));
        super::leave_taken_name(&state, &socket).unwrap();
        assert_eq!(read_pipe_salt(&state), Some(salt.clone()), "a free name keeps its salt");
        let _held = busy_pipe(&socket);
        let lock = std::fs::File::create(other.join("core.lock")).unwrap();
        assert!(super::try_lock(&lock));
        super::leave_taken_name(&state, &socket).unwrap();
        assert_eq!(read_pipe_salt(&state), Some(salt.clone()), "another session is found by this salt");
        drop(lock);
        super::leave_taken_name(&state, &socket).unwrap();
        let fresh = read_pipe_salt(&state).unwrap();
        assert_ne!(fresh, salt);
        assert_eq!(super::older_names(&state, &format!("a-{fresh}-b")), [format!("a-{salt}-b")]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_folder_of_our_own_is_refused_once_others_can_write_it() {
        let root = std::env::temp_dir().join(format!("h0x-core-own-{}", crate::platform::random_hex()));
        let dir = root.join("safeagents");
        super::make_own_dir(&dir).unwrap();
        assert!(super::only_ours(&dir));
        super::make_own_dir(&dir).unwrap();
        // Everyone, by SID: the name differs with the language.
        let granted = std::process::Command::new("icacls").arg(&dir).args(["/grant", "*S-1-1-0:(OI)(CI)M"]).output();
        assert!(granted.unwrap().status.success());
        assert!(!super::only_ours(&dir));
        assert_eq!(super::make_own_dir(&dir).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!super::only_ours(&root.join("absent")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn what_stands_in_the_place_of_our_own_folder_is_refused_and_left_as_it_is() {
        let root = std::env::temp_dir().join(format!("h0x-core-own-{}", crate::platform::random_hex()));
        let (ours, file, junction) = (root.join("ours"), root.join("file"), root.join("junction"));
        super::make_own_dir(&ours).unwrap();
        std::fs::write(&file, "kept").unwrap();
        // Even to a folder that is this account's alone.
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&junction).arg(&ours).output();
        assert!(made.unwrap().status.success());
        for taken in [&file, &junction] {
            assert!(!super::only_ours(taken), "{}", taken.display());
            let refused = super::make_own_dir(taken).unwrap_err();
            assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied, "{}", taken.display());
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "kept");
        std::fs::write(ours.join("tool.exe"), "x").unwrap();
        super::make_own_dir(&ours).unwrap();
        assert!(ours.join("tool.exe").exists(), "what an install left in it stays");
        let _ = std::fs::remove_dir(junction);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn names_from_before_a_salt_change_are_found_whatever_else_the_list_of_old_salts_holds() {
        let root = std::env::temp_dir().join(format!("h0x-core-salt-{}", crate::platform::random_hex()));
        let state = root.join("h0x-core").join("default");
        let old = root.join("h0x-core").join("pipe-salt.old");
        std::fs::create_dir_all(&state).unwrap();
        let salt = || read_pipe_salt(&state).unwrap();
        let older = |tag: &str| super::older_names(&state, &format!("a-{}-{tag}", salt()));
        assert!(super::older_names(&state, "a-b").is_empty(), "no salt at all");
        ensure_pipe_salt(&state).unwrap();
        assert!(older("none").is_empty(), "never changed");
        let mut found = Vec::new();
        for (n, damage) in [&b""[..], b"", b"\r\nshort\n\n", b"cut in the midd", b"\xff\xfe\n"].into_iter().enumerate()
        {
            let mut list = std::fs::read(&old).unwrap_or_default();
            list.extend_from_slice(damage);
            if !damage.is_empty() {
                std::fs::write(&old, list).unwrap();
            }
            let before = salt();
            let socket = PathBuf::from(format!(r"\\.\pipe\h0x-core-t-{before}-{}.sock", crate::platform::random_hex()));
            let _held = busy_pipe(&socket);
            super::leave_taken_name(&state, &socket).unwrap();
            assert_ne!(salt(), before);
            found.push(format!("a-{before}-x"));
            assert_eq!(older("x"), found, "change {n}, after {:?}", String::from_utf8_lossy(damage));
        }
        std::fs::remove_file(&old).unwrap();
        assert!(older("x").is_empty(), "a missing list is no list");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Pipes of others under our holders' names: core starts after one shared wait, and what they may run stays.
    #[test]
    fn busy_pipes_under_holder_names_hold_up_a_start_once_and_end_nothing() {
        use crate::runtime::Core;
        let tag = crate::platform::random_hex();
        let root = std::env::temp_dir().join(format!("h0x-core-held-{tag}"));
        let pipe = |end: &str| PathBuf::from(format!(r"\\.\pipe\h0x-core-held-{tag}{end}.sock"));
        let paths = || crate::paths::Paths {
            socket: pipe(""),
            holder_socket: pipe(".holder"),
            state: root.join("state"),
            config: root.join("config.toml"),
        };
        paths().create_dirs().unwrap();
        let mut reg = crate::terminals::Registry::default();
        let new = crate::terminals::NewTerminal { argv: vec!["x".into()], ..Default::default() };
        let id = reg.create(new, 0).unwrap();
        reg.terminals.get_mut(&id).unwrap().holder = Some("out of reach".into());
        std::fs::write(root.join("state").join("terminals.json"), serde_json::to_vec(&reg).unwrap()).unwrap();
        let _held: Vec<_> = (0..4).map(|n| busy_pipe(&pipe(&format!(".holder.0000000{n}")))).collect();
        let start = std::time::Instant::now();
        let info = crate::api::CoreInfo { id: "test".into(), name: "test".into() };
        let core = Core::start(paths(), info).unwrap();
        let took = start.elapsed();
        assert!(took < Duration::from_secs(4), "four pipes, one wait of 2 s: {took:?}");
        {
            let st = core.lock();
            assert_eq!(st.disconnected.len(), 4, "each is tried again");
            assert!(st.reg.terminals[&id].is_live());
            assert_eq!(st.reachable(id).unwrap_err().kind, "unavailable");
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The pipe io tests count handles and time reads: one at a time.
    static PIPE_IO: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A connected (server, client) pair on a fresh pipe name.
    fn pipe_pair() -> (super::Stream, super::Stream) {
        let name = format!(r"\\.\pipe\h0x-core-io-{}", crate::platform::random_hex());
        let listener = super::listen(Path::new(&name)).unwrap();
        let client = super::connect(Path::new(&name)).unwrap();
        let server = listener.incoming().next().unwrap().unwrap();
        (server, client)
    }

    #[test]
    fn a_read_blocked_on_a_pipe_returns_zero_once_the_pipe_is_shut_down() {
        let _serial = PIPE_IO.lock().unwrap_or_else(|p| p.into_inner());
        let (jobs, job) = std::sync::mpsc::channel::<(super::Stream, bool)>();
        let (done, results) = std::sync::mpsc::channel();
        // One reader thread for every round: its event is reused after each cancel.
        let reader = std::thread::spawn(move || {
            for (stream, write_first) in job {
                if write_first {
                    // Completes at once and signals the thread's event before the read.
                    let _ = (&stream).write_all(b"x");
                }
                let mut buf = [0u8; 64];
                if done.send((&stream).read(&mut buf).map_err(|e| e.to_string())).is_err() {
                    break;
                }
            }
        });
        for round in 0..1000 {
            let (server, client) = pipe_pair();
            jobs.send((server.clone(), round % 2 == 1)).unwrap();
            if round % 10 == 0 {
                // Nothing was written to the server: its read may not return yet.
                std::thread::sleep(Duration::from_millis(5));
                assert!(results.try_recv().is_err(), "round {round}: the read returned before shutdown");
            }
            std::thread::scope(|s| {
                if round % 3 == 0 {
                    // A write racing the shutdown on the same pipe: it may fail, never hang.
                    s.spawn(|| {
                        let _ = (&server).write_all(&[7u8; 512]);
                    });
                }
                server.shutdown(std::net::Shutdown::Both).unwrap();
            });
            let got = results
                .recv_timeout(Duration::from_secs(1))
                .unwrap_or_else(|e| panic!("round {round}: the blocked read did not wake: {e}"));
            assert_eq!(got, Ok(0), "round {round}");
            drop(client);
        }
        drop(jobs);
        reader.join().unwrap();
    }

    #[test]
    fn sequential_reads_and_writes_of_every_size_round_trip_byte_for_byte() {
        let _serial = PIPE_IO.lock().unwrap_or_else(|p| p.into_inner());
        let (server, client) = pipe_pair();
        let payload = |round: usize, len: usize| -> Vec<u8> { (0..len).map(|i| (i * 31 + round) as u8).collect() };
        // One thread, both ends, both ways: sizes that fit the 64 KiB pipe buffer.
        for round in 0..200 {
            for len in [1, 16 * 1024] {
                let sent = payload(round, len);
                let (mut from, mut to) = if round % 2 == 0 { (&client, &server) } else { (&server, &client) };
                from.write_all(&sent).unwrap();
                let mut got = vec![0u8; len];
                to.read_exact(&mut got).unwrap();
                assert!(got == sent, "round {round}, {len} bytes");
            }
        }
        // Past the pipe buffer (64 KiB + 1) the write waits for the reader on another thread.
        let sizes = [1, 16 * 1024, 64 * 1024 + 1];
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut w = &client;
                for round in 0..60 {
                    w.write_all(&payload(round, sizes[round % 3])).unwrap();
                }
                assert_eq!(w.write(&[]).unwrap(), 0, "an empty write writes nothing");
            });
            let mut r = &server;
            for round in 0..60 {
                let mut got = vec![0u8; sizes[round % 3]];
                r.read_exact(&mut got).unwrap();
                assert!(got == payload(round, sizes[round % 3]), "round {round}, {} bytes", sizes[round % 3]);
            }
        });
        drop(client);
        let mut rest = Vec::new();
        (&server).read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty(), "{} bytes after the last payload", rest.len());
    }

    #[test]
    fn two_threads_on_two_pipes_never_see_each_others_bytes() {
        let _serial = PIPE_IO.lock().unwrap_or_else(|p| p.into_inner());
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for tag in [0xA5u8, 0x5A] {
                let start = &start;
                s.spawn(move || {
                    let (server, client) = pipe_pair();
                    start.wait();
                    for round in 0..2000usize {
                        let len = 1 + (round * 977) % (16 * 1024);
                        let sent: Vec<u8> = (0..len).map(|i| tag ^ (i + round) as u8).collect();
                        let (mut from, mut to) = if round % 2 == 0 { (&client, &server) } else { (&server, &client) };
                        from.write_all(&sent).unwrap();
                        let mut got = vec![0u8; len];
                        to.read_exact(&mut got).unwrap();
                        assert!(got == sent, "thread {tag:#x}, round {round}, {len} bytes");
                    }
                });
            }
        });
    }

    #[test]
    fn pipe_io_leaks_no_handle_per_op_or_per_thread() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let _serial = PIPE_IO.lock().unwrap_or_else(|p| p.into_inner());
        let handles = || {
            let mut n = 0u32;
            assert_ne!(unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) }, 0);
            i64::from(n)
        };
        // Other tests run alongside: a small margin, and time for theirs to close.
        let settles_near = |start: i64, what: &str| {
            let mut now = handles();
            for _ in 0..50 {
                if now <= start + 32 {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
                now = handles();
            }
            panic!("{what}: {start} handles before, {now} after");
        };
        let start = handles();
        std::thread::spawn(|| {
            let (server, client) = pipe_pair();
            let mut buf = [0u8; 16];
            for _ in 0..5000 {
                (&client).write_all(b"0123456789abcdef").unwrap();
                (&server).read_exact(&mut buf).unwrap();
            }
        })
        .join()
        .unwrap();
        settles_near(start, "10,000 ops on one thread");
        let start = handles();
        for _ in 0..256 {
            std::thread::spawn(|| {
                let (server, client) = pipe_pair();
                (&client).write_all(b"x").unwrap();
                let mut buf = [0u8; 1];
                (&server).read_exact(&mut buf).unwrap();
            })
            .join()
            .unwrap();
        }
        settles_near(start, "256 threads that each did pipe io and exited");
    }

    #[test]
    fn an_accept_that_waits_for_its_client_and_one_whose_client_came_first_both_connect() {
        let _serial = PIPE_IO.lock().unwrap_or_else(|p| p.into_inner());
        let name = format!(r"\\.\pipe\h0x-core-accept-{}", crate::platform::random_hex());
        let listener = super::listen(Path::new(&name)).unwrap();
        let round_trip = |mut server: &super::Stream, mut client: &super::Stream| {
            let mut got = [0u8; 4];
            client.write_all(b"ping").unwrap();
            server.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"ping");
            server.write_all(b"pong").unwrap();
            client.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"pong");
        };
        // The server waits first: ConnectNamedPipe goes pending until the client comes.
        std::thread::scope(|s| {
            let accepted = s.spawn(|| listener.incoming().next().unwrap().unwrap());
            std::thread::sleep(Duration::from_millis(50));
            let client = super::connect(Path::new(&name)).unwrap();
            let server = accepted.join().unwrap();
            round_trip(&server, &client);
        });
        // The client comes first: the accept finds it connected already.
        let client = super::connect(Path::new(&name)).unwrap();
        let server = listener.incoming().next().unwrap().unwrap();
        round_trip(&server, &client);
    }

    #[test]
    fn spawn_detached_reports_only_a_child_that_dies_of_a_start_failure() {
        let run = |args: &[&str]| {
            let mut cmd = std::process::Command::new("cmd");
            cmd.args(args);
            let log = std::fs::OpenOptions::new().write(true).open("NUL").unwrap();
            super::spawn_detached(cmd, log)
        };
        for code in [0xC000_012D_u32 as i32, 0xC000_0142_u32 as i32] {
            let err = run(&["/c", "exit", &code.to_string()]).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(code));
        }
        // Any other exit code, or a child still running after the wait, is a start.
        for code in [0, 3, 0xC000_012C_u32 as i32, 0xC000_0005_u32 as i32] {
            run(&["/c", "exit", &code.to_string()]).unwrap();
        }
        run(&["/c", "ping", "-n", "2", "127.0.0.1"]).unwrap();
    }

    /// No test by itself: a terminal of the tests below runs it. It notes in `H0X_TEST_END` that it is
    /// up and that it was asked to close.
    #[test]
    fn a_program_that_is_asked_to_close() {
        use std::sync::OnceLock;
        static DIR: OnceLock<PathBuf> = OnceLock::new();
        static DEAF: OnceLock<bool> = OnceLock::new();
        unsafe extern "system" fn asked(event: u32) -> super::BOOL {
            if event != super::CTRL_CLOSE_EVENT {
                return 0;
            }
            let _ = std::fs::write(DIR.get().unwrap().join("closed"), "");
            if *DEAF.get().unwrap() {
                std::thread::sleep(Duration::from_secs(60));
            }
            println!("LAST WORDS");
            std::process::exit(7)
        }
        let Some(dir) = std::env::var_os("H0X_TEST_END").map(PathBuf::from) else { return };
        let loud = std::env::var_os("H0X_TEST_LOUD").is_some();
        DEAF.set(std::env::var_os("H0X_TEST_DEAF").is_some()).unwrap();
        DIR.set(dir.clone()).unwrap();
        unsafe { super::SetConsoleCtrlHandler(Some(asked), 1) };
        std::fs::write(dir.join("up"), "").unwrap();
        if loud {
            // More than any pipe holds: unread, it stops here.
            (0..40_000).for_each(|n| println!("line {n} of what nobody reads"));
        }
        std::thread::sleep(Duration::from_secs(60));
    }

    /// The program above on a pseudo console of its own.
    struct Asked {
        dir: PathBuf,
        pty: std::sync::Arc<super::Pty>,
        ended: std::sync::mpsc::Receiver<Option<i32>>,
    }

    impl Asked {
        fn start(how: &[&str]) -> Asked {
            let dir = std::env::temp_dir().join(format!("h0x-core-end-{}", crate::platform::random_hex()));
            std::fs::create_dir_all(&dir).unwrap();
            let at = dir.to_str().unwrap().to_owned();
            let mut env: std::collections::BTreeMap<String, String> = std::env::vars().collect();
            env.extend(["HOME", "USERPROFILE", "H0X_TEST_END"].map(|name| (name.to_owned(), at.clone())));
            env.extend(how.iter().map(|name| ((*name).to_owned(), "1".to_owned())));
            let me = std::env::current_exe().unwrap().to_str().unwrap().to_owned();
            let name = "platform::windows::tests::a_program_that_is_asked_to_close";
            let argv = [&me, name, "--exact", "--nocapture"].map(str::to_owned);
            let (pty, mut child) = super::spawn_pty(&argv, &env, &at, 80, 24).unwrap();
            let (send, ended) = std::sync::mpsc::channel();
            std::thread::spawn(move || send.send(super::wait(&mut child).unwrap().0));
            Asked { dir, pty: std::sync::Arc::new(pty), ended }
        }

        fn there(&self, note: &str) -> bool {
            let limit = std::time::Instant::now() + Duration::from_secs(20);
            while !self.dir.join(note).exists() && std::time::Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(10));
            }
            self.dir.join(note).exists()
        }

        /// All its output from now on, once the terminal is closed.
        fn output(&self) -> std::sync::mpsc::Receiver<String> {
            let (mut reader, (send, all)) = (self.pty.reader().unwrap(), std::sync::mpsc::channel());
            std::thread::spawn(move || {
                let (mut text, mut buf) = (Vec::new(), [0; 4096]);
                while let Ok(n @ 1..) = reader.read(&mut buf) {
                    text.extend_from_slice(&buf[..n]);
                }
                send.send(String::from_utf8_lossy(&text).into_owned())
            });
            all
        }

        fn end(&self) -> Option<i32> {
            self.ended.recv_timeout(Duration::from_secs(20)).expect("the program ended")
        }
    }

    impl Drop for Asked {
        fn drop(&mut self) {
            self.pty.signal(0, crate::platform::signal::KILL);
            let _ = self.ended.recv_timeout(Duration::from_secs(5));
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_hangup_asks_the_program_whose_last_words_and_exit_code_arrive() {
        for by_signal in [true, false] {
            let t = Asked::start(&[]);
            let output = t.output();
            assert!(t.there("up"));
            if by_signal {
                t.pty.signal(0, crate::platform::signal::HUP);
            } else {
                t.pty.hang_up(0);
            }
            assert_eq!(t.end(), Some(7), "its own exit code");
            assert!(t.there("closed"));
            let text = output.recv_timeout(Duration::from_secs(10)).expect("the reader ends");
            assert!(text.contains("LAST WORDS"), "signal: {by_signal}: {text:?}");
        }
    }

    #[test]
    fn terminate_and_kill_end_the_program_without_asking() {
        for signal in [crate::platform::signal::TERM, crate::platform::signal::KILL] {
            let t = Asked::start(&[]);
            let output = t.output();
            assert!(t.there("up"));
            t.pty.signal(0, signal);
            assert_eq!(t.end(), Some(1), "{signal}");
            assert!(!t.dir.join("closed").exists(), "{signal}");
            output.recv_timeout(Duration::from_secs(10)).expect("the reader ends");
        }
    }

    /// The holder hangs up under its one lock, which the reader of the output takes too.
    #[test]
    fn a_hangup_returns_at_once_while_nobody_reads_the_output() {
        let t = Asked::start(&["H0X_TEST_LOUD", "H0X_TEST_DEAF"]);
        assert!(t.there("up"));
        let (send, hung_up) = std::sync::mpsc::channel();
        let pty = t.pty.clone();
        std::thread::spawn(move || {
            pty.signal(0, crate::platform::signal::HUP);
            pty.resize(100, 30);
            pty.hang_up(0);
            send.send(())
        });
        hung_up.recv_timeout(Duration::from_secs(5)).expect("neither a hangup nor a size waits for the reader");
        assert!(t.ended.try_recv().is_err(), "a deaf program is still there");
        t.pty.signal(0, crate::platform::signal::KILL);
        let output = t.output();
        assert_eq!(t.end(), Some(1));
        output.recv_timeout(Duration::from_secs(10)).expect("the reader ends");
    }

    #[test]
    fn hangups_and_sizes_at_the_same_moment_end_the_program_once() {
        let t = Asked::start(&[]);
        let output = t.output();
        assert!(t.there("up"));
        let gate = std::sync::Barrier::new(6);
        std::thread::scope(|s| {
            for n in 0..6u16 {
                let (pty, gate) = (&t.pty, &gate);
                s.spawn(move || {
                    gate.wait();
                    for step in 0..50 {
                        if n < 3 { pty.resize(40 + step, 10 + n) } else { pty.hang_up(0) }
                    }
                });
            }
        });
        assert_eq!(t.end(), Some(7));
        t.pty.resize(80, 24);
        output.recv_timeout(Duration::from_secs(10)).expect("the reader ends");
    }

    #[test]
    fn a_program_hung_up_before_it_is_up_is_gone_after_the_escalation() {
        for _ in 0..5 {
            let t = Asked::start(&["H0X_TEST_DEAF"]);
            let output = t.output();
            t.pty.signal(0, crate::platform::signal::HUP);
            if t.ended.recv_timeout(Duration::from_millis(500)).is_err() {
                t.pty.signal(0, crate::platform::signal::TERM);
                t.end();
            }
            output.recv_timeout(Duration::from_secs(10)).expect("the reader ends");
        }
    }
}
