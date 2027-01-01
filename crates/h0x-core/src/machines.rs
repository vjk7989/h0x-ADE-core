//! Other machines: their profiles, and the pipe to the core on each.

use crate::addr::check_name;
use crate::rpc::RpcError;
use crate::wire::MAX_PAYLOAD;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

#[derive(Serialize, Deserialize, JsonSchema, Clone)]
pub struct Machine {
    /// What this core calls it: `rohan` in `rohan/t7`.
    pub name: String,
    /// How it is reached: an ssh target, or (`via`) a command.
    pub target: String,
    /// `target` is a command that runs a shell line there, given as its last
    /// argument, like ssh (a provider's own CLI, ssh with its options).
    #[serde(default)]
    pub via: bool,
    /// Short-lived (a sandbox for a task): clients may show it apart from the
    /// machines that stay. h0x-core treats it like any other.
    #[serde(default)]
    pub temporary: bool,
    /// The h0x-core session there (null: its default).
    pub session: Option<String>,
    /// The other core's permanent id.
    pub id: String,
    /// What that core calls itself (its hostname).
    pub host: String,
    /// Its h0x-core version when last seen.
    pub version: String,
    /// The fingerprint of the key it encrypts with, once learnt: from then on it is only reached with that key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_key: Option<String>,
}

impl Machine {
    pub fn reach(&self) -> Reach<'_> {
        Reach { target: &self.target, via: self.via }
    }
}

/// How h0x-core gets there: `ssh <target> <line>`, or `<target> <line>` (`via`).
#[derive(Clone, Copy)]
pub struct Reach<'a> {
    pub target: &'a str,
    pub via: bool,
}

impl Reach<'_> {
    /// Says how to add it again, for hints.
    fn add(&self) -> String {
        match self.via {
            true => format!("h0x-core machine add --via '{}' --name <name>", self.target.replace('\'', r"'\''")),
            false => format!("h0x-core machine add {}", self.target),
        }
    }

    /// The command that runs `line` there.
    fn command(&self, paths: &crate::paths::Paths, extra: &[&str], line: &str) -> std::process::Command {
        if self.via {
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c").arg(format!("{} \"$1\"", self.target)).arg("sh").arg(line);
            return cmd;
        }
        let mut cmd = ssh(paths, self.target, extra);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // A pipe from the detached core must not open a console of its own.
            cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        if fake_ssh().is_none() {
            cmd.args(["-T", "--"]);
        }
        cmd.arg(self.target).arg(line);
        cmd
    }
}

/// No machine by that name: the error lists the ones there are.
pub fn unknown(machines: &[Machine], name: &str) -> crate::rpc::RpcError {
    let names: Vec<&str> = machines.iter().map(|m| m.name.as_str()).collect();
    let hint = if names.is_empty() {
        "no machines yet: h0x-core machine add <ssh-target>".into()
    } else {
        format!("machines: {}", names.join(", "))
    };
    crate::rpc::RpcError::new("machine_unknown", format!("unknown machine {name:?}"), hint)
}

pub fn save(state: &Path, machines: &[Machine]) -> Result<(), RpcError> {
    let bytes = serde_json::to_vec_pretty(machines).expect("machines serialize");
    crate::paths::write_atomic(&state.join("machines.json"), &bytes).map_err(|e| {
        let _ = writeln!(io::stderr(), "core: cannot save machines: {e}");
        RpcError::new(
            "unavailable",
            format!("cannot save machines: {e}"),
            format!("free some disk space or check that you may write to {}, then try again", state.display()),
        )
    })
}

/// `can@rohan:2222`, as people write a port, in the form ssh takes it
/// (`ssh://can@rohan:2222`): ssh reads a plain `rohan:2222` as a host name.
pub fn ssh_target(target: String) -> String {
    let host = target.rsplit_once('@').map_or(target.as_str(), |(_, host)| host);
    // `[::1]:22`: the brackets stay in the URL; a bare IPv6 address has no port to move.
    if !target.starts_with("ssh://")
        && let Some((h, port)) = host.rsplit_once("]:")
        && h.starts_with('[')
        && h.len() > 1
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        return format!("ssh://{target}");
    }
    match host.split_once(':') {
        Some((h, port))
            if !target.starts_with("ssh://")
                && !h.is_empty()
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            format!("ssh://{target}")
        }
        _ => target,
    }
}

/// A free name from the target's host: `can@rohan.lan` -> `rohan`; IPs stay whole.
pub fn default_name(target: &str, taken: impl Fn(&str) -> bool) -> Option<String> {
    let t = target.strip_prefix("ssh://").unwrap_or(target);
    let host = t.rsplit_once('@').map_or(t, |(_, host)| host);
    let host = host.split(':').next()?.to_ascii_lowercase();
    let ip = host.split('.').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    let mut name = if ip { host } else { host.split('.').next()?.to_string() };
    if name.len() > 32 {
        name = name.chars().take(32).collect::<String>().trim_end_matches('-').into();
    }
    if !crate::terminals::id_shaped(&name) {
        check_name(&name).ok()?;
    }
    let base = name.clone();
    let mut number = 1;
    while crate::terminals::id_shaped(&name) || taken(&name) {
        number += 1;
        let suffix = format!("-{number}");
        name = format!("{}{}", base[..base.len().min(32 - suffix.len())].trim_end_matches('-'), suffix);
    }
    Some(name)
}

/// An ssh target goes to ssh as one argument: never an option, never two
/// words. A command (`via`) is a shell line here, on one line.
pub fn check_target(to: Reach) -> Result<(), RpcError> {
    let target = to.target;
    if to.via {
        if cfg!(windows) || target.trim().is_empty() || target.chars().any(char::is_control) {
            return Err(RpcError::invalid_params(format!("bad command {target:?}: one line, run by sh here")));
        }
        return Ok(());
    }
    let host = target.strip_prefix("ssh://").unwrap_or(target);
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    if !target.starts_with("ssh://")
        && host
            .split_once(':')
            .is_some_and(|(h, port)| !h.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(RpcError::invalid_params(format!("bad ssh target {target:?}: write a port as ssh://{target}")));
    }
    if target.is_empty()
        || target.starts_with('-')
        || host.starts_with('-')
        || target.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(RpcError::invalid_params(format!("bad ssh target {target:?}")));
    }
    Ok(())
}

/// One login per target, shared: a person logs in once in a terminal (codes,
/// passwords), and the core's connections ride that login. Short, private path.
#[cfg(unix)]
fn control_path(paths: &crate::paths::Paths, target: &str) -> std::path::PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    target.hash(&mut h);
    paths.socket.parent().expect("socket has a dir").join(format!("ssh-{:012x}", h.finish() & 0xffff_ffff_ffff))
}

/// `$H0X_CORE_SSH`, a stand-in for ssh: debug and test builds only.
#[cfg(any(debug_assertions, test))]
fn fake_ssh() -> Option<std::ffi::OsString> {
    std::env::var_os("H0X_CORE_SSH")
}

#[cfg(not(any(debug_assertions, test)))]
fn fake_ssh() -> Option<std::ffi::OsString> {
    None
}

/// `ssh` riding the shared login when there is one, with `extra` options; or
/// `$H0X_CORE_SSH` in its place (tests), which takes only the target and the remote
/// command. Only `login` creates the shared login: one made by the line (or
/// an install) would end with it, and take every connection riding it along
/// (an update restarting h0x-core there ended its own upload that way).
fn ssh(paths: &crate::paths::Paths, target: &str, extra: &[&str]) -> std::process::Command {
    if let Some(fake) = fake_ssh() {
        return std::process::Command::new(fake);
    }
    let mut ssh = std::process::Command::new("ssh");
    #[cfg(unix)]
    {
        let master = if extra.iter().any(|o| o.starts_with("ControlPersist")) { "auto" } else { "no" };
        ssh.arg("-S").arg(control_path(paths, target)).args(["-o", &format!("ControlMaster={master}")]);
    }
    #[cfg(windows)]
    let _ = target; // Windows OpenSSH has no ControlMaster support.
    for option in extra {
        ssh.args(["-o", option]);
    }
    if extra.contains(&"BatchMode=yes")
        && let Some(config) = batch_config(paths)
    {
        ssh.arg("-F").arg(config);
    }
    ssh
}

/// A jump host's ssh takes none of our `-o` options, only `-F`: this is how `BatchMode` reaches it.
/// The usual files still apply, after it. None (no `-F`) when the path has a space: ssh hands it
/// to the jump host's ssh unquoted.
fn batch_config(paths: &crate::paths::Paths) -> Option<std::path::PathBuf> {
    #[cfg(unix)]
    let (dir, system) = (paths.socket.parent()?, "/etc/ssh/ssh_config".to_string());
    #[cfg(windows)]
    let (dir, system) = (
        paths.state.as_path(),
        format!("{}/ssh/ssh_config", std::env::var("ProgramData").unwrap_or_else(|_| "C:/ProgramData".into())),
    );
    let path = dir.join("ssh_batch_config");
    if path.to_string_lossy().contains(char::is_whitespace) {
        return None;
    }
    let text = format!("BatchMode yes\nInclude ~/.ssh/config\nInclude \"{system}\"\n");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        let _ = crate::paths::write_atomic_unique(&path, text.as_bytes());
    }
    path.is_file().then_some(path)
}

/// Logs in from this terminal, so ssh can ask for a password or a code. The
/// login stays up for the core's connections (10 minutes once unused). A
/// command (`via`) logs in its own way: nothing to do.
pub fn login(paths: &crate::paths::Paths, to: Reach) -> Result<(), RpcError> {
    check_target(to)?;
    let target = to.target;
    if to.via || cfg!(windows) {
        return Ok(());
    }
    paths.create_dirs().map_err(|e| RpcError::internal(e.to_string()))?;
    let mut cmd = ssh(paths, target, &["BatchMode=no", "ControlPersist=600"]);
    cmd.env_remove("SSH_ASKPASS").env("SSH_ASKPASS_REQUIRE", "never");
    if fake_ssh().is_none() {
        cmd.arg("--");
    }
    cmd.arg(target).arg("exit");
    match cmd.status() {
        // 255 is ssh's own failure. Any other code comes from the shell there, whose startup
        // files can set it: the login worked, and what the core there answers decides the rest.
        Ok(s) if s.code().is_some_and(|code| code != 255) => Ok(()),
        Ok(_) => Err(RpcError::new("needs_login", format!("logging in to {target} failed"), "ssh said why, above")),
        Err(e) => Err(unreachable(to, &format!("cannot run ssh: {e}"))),
    }
}

/// Ends the shared login to `target`, if one is up (a forgotten machine).
pub fn logout(paths: &crate::paths::Paths, to: Reach) {
    let target = to.target;
    if cfg!(unix) && fake_ssh().is_none() && !to.via {
        let mut cmd = ssh(paths, target, &[]);
        cmd.args(["-O", "exit", "--", target])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _ = cmd.status();
    }
}

/// Targets found to be Windows, so redials go straight.
static WINDOWS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn is_windows(target: &str) -> bool {
    WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|t| t == target)
}

/// Where install.ps1 puts h0x-core, from the home folder an ssh session starts in.
/// Not PATH: sessions riding a shared login keep the PATH from before an
/// install. `.\` reads the same in cmd and PowerShell.
const WINDOWS_HC: &str = r".\AppData\Local\Programs\h0x-core\h0x-core.exe";

/// The pipe to the core there: `h0x-core connect`, found on PATH, else in
/// ~/.local/bin. On Windows, whose shell may be cmd or PowerShell, one line
/// both read alike; the installer put h0x-core on PATH. Never prompts: a login a
/// person must type fails fast.
fn pipe(paths: &crate::paths::Paths, to: Reach, session: Option<&str>, windows: bool) -> tokio::process::Command {
    let remote = if windows {
        let session = session.map(|s| format!(" --session {s}")).unwrap_or_default();
        format!(
            "cmd /d /c \"if exist {WINDOWS_HC} ({WINDOWS_HC} connect{session}) else (echo {NOT_HERE} 1>&2 & exit /b 127)\""
        )
    } else {
        let session = session.map(|s| format!("H0X_CORE_SESSION={s} ")).unwrap_or_default();
        format!(
            "sh -c 'p=$(command -v h0x-core) || p=$HOME/.local/bin/h0x-core; [ -x \"$p\" ] || {{ echo \"{NOT_HERE}\" >&2; exit 127; }}; {session}exec \"$p\" connect'"
        )
    };
    // `LogLevel` rather than `-v`: a jump host's ssh takes our `-v` but not our `-o`.
    let options =
        ["BatchMode=yes", "ConnectTimeout=10", "ServerAliveInterval=15", "ServerAliveCountMax=4", "LogLevel=DEBUG1"];
    let mut cmd = tokio::process::Command::from(to.command(paths, &options, &remote));
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    cmd
}

/// What the pipe's line says when there is no h0x-core there.
const NOT_HERE: &str = "h0x-core is not installed here";

fn unreachable(to: Reach, why: &str) -> RpcError {
    let target = to.target;
    let hint = match to.via {
        true => format!("check that `{target} echo ok` prints ok without asking anything"),
        false => format!("check that `ssh {target}` logs in without a password prompt (keys or an agent)"),
    };
    RpcError::new("unreachable", format!("cannot reach {target}: {why}"), hint)
}

/// ssh refused us a login only a person can give (code, password, key).
fn wants_login(err: &str) -> bool {
    // Too many keys offered (sshd's MaxAuthTries) fails auth the same way; retrying fast gets banned.
    err.contains("Too many authentication failures")
        || err.contains("Permission denied")
            && ["publickey", "keyboard-interactive", "password"].iter().any(|k| err.contains(k))
}

type ToThere = Box<dyn AsyncWrite + Send + Unpin>;
type ReadThere = Box<dyn AsyncRead + Send + Unpin>;
type FromThere = BufReader<ReadThere>;

/// How the lines start that ssh adds at `LogLevel=DEBUG1`.
const SSH_ADDS: [&[u8]; 9] = [
    b"debug1:",
    b"Authenticated to ",
    b"Authenticated using ",
    b"Authenticated with partial success",
    b"Learned new hostkey: ",
    b"Deprecating obsolete hostkey: ",
    b"Transferred: sent ",
    b"Bytes per second: sent ",
    b"OpenSSH_",
];

/// The stderr of the pipe, read from the start: left unread it would fill up and stall ssh.
pub struct Stderr {
    said: Arc<Mutex<Said>>,
    /// Ends the read when dropped: something may hold the pipe open for good.
    reading: tokio::task::JoinSet<()>,
}

#[derive(Default)]
struct Said {
    /// Our own ssh, at `LogLevel=DEBUG1`.
    ssh: bool,
    text: Vec<u8>,
    /// Where the unfinished line starts in `text`.
    line: usize,
    kex: Option<String>,
    /// `kex` at the last login: what follows it may come from elsewhere.
    login: Option<Option<String>>,
    /// Nothing more is kept.
    done: bool,
}

impl Said {
    fn hear(&mut self, bytes: &[u8]) {
        if self.done {
            return;
        }
        let mut from = self.text.len();
        self.text.extend_from_slice(bytes);
        while let Some(at) = self.text[from..].iter().position(|b| *b == b'\n') {
            let end = from + at + 1;
            let line = &self.text[self.line..end];
            if self.ssh
                && let Some(name) = line.strip_prefix(b"debug1: kex: algorithm: ")
            {
                self.kex = kex_name(name);
            }
            if self.ssh && line.starts_with(b"Authenticated to ") {
                self.login = Some(self.kex.clone());
            }
            // The other side's last line may have no end: ssh's next message then follows on it.
            let glued = line.windows(8).position(|w| self.ssh && w == b"debug1: ").filter(|at| *at > 0);
            if self.added(line) {
                self.text.drain(self.line..end);
                from = self.line;
            } else if let Some(at) = glued {
                self.text.drain(self.line + at..end - 1);
                self.line += at + 1;
                from = self.line;
            } else {
                self.line = end;
                from = end;
            }
        }
        self.text.truncate(MAX_PAYLOAD);
        self.line = self.line.min(MAX_PAYLOAD);
    }

    fn added(&self, line: &[u8]) -> bool {
        self.ssh && SSH_ADDS.iter().any(|start| line.starts_with(start))
    }
}

fn kex_name(rest: &[u8]) -> Option<String> {
    let name = std::str::from_utf8(rest).ok()?.trim_end_matches(['\r', '\n']);
    let fits =
        (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b));
    fits.then(|| name.into())
}

impl Stderr {
    pub fn read(mut pipe: tokio::process::ChildStderr, ssh: bool) -> Stderr {
        let said = Arc::new(Mutex::new(Said { ssh, ..Said::default() }));
        let heard = said.clone();
        let mut reading = tokio::task::JoinSet::new();
        reading.spawn(async move {
            let mut bytes = [0; 4096];
            while let Ok(n @ 1..) = pipe.read(&mut bytes).await {
                heard.lock().unwrap_or_else(|p| p.into_inner()).hear(&bytes[..n]);
            }
        });
        Stderr { said, reading }
    }

    /// What was said so far, without ssh's added lines.
    fn text(&self) -> String {
        let said = self.said.lock().unwrap_or_else(|p| p.into_inner());
        let whole = if said.added(&said.text[said.line..]) { said.line } else { said.text.len() };
        String::from_utf8_lossy(&said.text[..whole]).into_owned()
    }

    /// The key exchange of ssh's last login, or the last one named before any login.
    fn kex(&self) -> Option<String> {
        let said = self.said.lock().unwrap_or_else(|p| p.into_inner());
        said.login.clone().unwrap_or_else(|| said.kex.clone())
    }

    /// Drops the text; the pipe is still read.
    fn forget(&self) {
        let mut said = self.said.lock().unwrap_or_else(|p| p.into_inner());
        (said.text, said.line, said.done) = (Vec::new(), 0, true);
    }
}

/// An open pipe to the core there, past its hello.
pub struct Dialed {
    pub child: tokio::process::Child,
    pub stdin: ToThere,
    /// Framed from here on (when dialed framed); may hold bytes already read.
    pub stdout: FromThere,
    pub stderr: Stderr,
    pub hello: Value,
    /// The other side's fingerprint when our encryption layer is on.
    pub key: Option<String>,
    /// The key exchange ssh itself used, when it said.
    pub ssh_kex: Option<String>,
}

/// The key a computer had before, and what we call that computer.
#[derive(Clone, Copy)]
pub struct Pinned<'a> {
    pub name: &'a str,
    pub key: &'a str,
}

/// Dials, says hello and hangs up: the other core's hello and key, or why not.
pub async fn hello(
    paths: &crate::paths::Paths,
    to: Reach<'_>,
    session: Option<&str>,
) -> Result<(Value, Option<String>), RpcError> {
    let dialed = dial(paths, to, session, json!({}), None).await?;
    Ok((dialed.hello, dialed.key))
}

/// Dials and says hello, with `hello` added to its params (`framed`, who we are).
pub async fn dial(
    paths: &crate::paths::Paths,
    to: Reach<'_>,
    session: Option<&str>,
    hello: Value,
    pinned: Option<Pinned<'_>>,
) -> Result<Dialed, RpcError> {
    let mut probe_windows = false;
    match dial_once(paths, to, session, hello.clone(), pinned, is_windows(to.target), &mut probe_windows).await {
        Err(e) if probe_windows => match dial_once(paths, to, session, hello, pinned, true, &mut probe_windows).await {
            Err(_) if !is_windows(to.target) => Err(e),
            result => result,
        },
        other => other,
    }
}

async fn dial_once(
    paths: &crate::paths::Paths,
    to: Reach<'_>,
    session: Option<&str>,
    hello: Value,
    pinned: Option<Pinned<'_>>,
    windows: bool,
    probe_windows: &mut bool,
) -> Result<Dialed, RpcError> {
    let target = to.target;
    let mut child =
        pipe(paths, to, session, windows).spawn().map_err(|e| unreachable(to, &format!("cannot run it: {e}")))?;
    let (stdin, stdout, stderr) =
        (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let mut stderr = Stderr::read(stderr, !to.via);
    let mut params = json!({"generation": crate::api::GENERATION});
    params.as_object_mut().unwrap().extend(hello.as_object().cloned().unwrap_or_default());
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": params});
    let opening =
        open(to, session, windows, pinned, req, Box::new(stdin), BufReader::new(Box::new(stdout) as ReadThere));
    let opened = match tokio::time::timeout(Duration::from_secs(20), opening).await {
        Err(_) => return Err(unreachable(to, "no answer within 20 s")),
        Ok(opened) => opened?,
    };
    let (reply, stdin, lines, key) = match opened {
        Some(opened) => opened,
        None => {
            // Bounded: something it started may hold stderr open, and a dial
            // that never ends leaves the machine "connecting" for good.
            let status = tokio::time::timeout(Duration::from_secs(5), async {
                stderr.reading.join_next().await;
                child.wait().await.ok().and_then(|s| s.code())
            })
            .await
            .ok()
            .flatten();
            let err = stderr.text();
            if !windows {
                // Windows may find Git's sh but fail in its shim or mangle
                // the script's quoting. Only our marker proves the script ran.
                *probe_windows = status != Some(255) && !err.contains(NOT_HERE) && !wants_login(&err);
            }
            let missing_windows = windows && err.contains(NOT_HERE);
            if missing_windows && !is_windows(target) {
                WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).push(target.to_string());
            }
            // Some connection wrappers collapse all remote failures to exit code 1.
            if status == Some(127) || err.contains(NOT_HERE) {
                return Err(RpcError::new(
                    "h0x_core_missing",
                    format!("h0x-core is not installed on {target}"),
                    format!("in a terminal, `{}` offers to copy this h0x-core there", to.add()),
                ));
            }
            if wants_login(&err) {
                if cfg!(windows) && !to.via {
                    return Err(RpcError::new(
                        "needs_login",
                        format!("SSH authentication to {target} failed"),
                        format!("check that `ssh {target}` logs in without a password prompt (keys or an agent)"),
                    ));
                }
                return Err(RpcError::new(
                    "needs_login",
                    format!("{target} wants a login typed by a person (a password or a code)"),
                    format!("run `{}` in a terminal", to.add()),
                ));
            }
            let why = err.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("the connection closed");
            return Err(unreachable(to, &shown(why.trim())));
        }
    };
    match reply.get("error") {
        Some(e) if e["data"]["kind"] == "unsupported_generation" => Err(RpcError::new(
            "incompatible",
            format!("h0x-core on {target} speaks another protocol generation"),
            format!("in a terminal, `{}` offers to update it", to.add()),
        )),
        Some(e) => {
            let e = RpcError::from_json(e);
            Err(RpcError { message: shown(&e.message), hint: shown(&e.hint), ..e })
        }
        None => {
            let mut hello = reply["result"].clone();
            for field in ["/version", "/core/name"] {
                if let Some(v) = hello.pointer_mut(field)
                    && let Some(text) = v.as_str()
                {
                    *v = shown(text).into();
                }
            }
            let ssh_kex = stderr.kex();
            stderr.forget();
            Ok(Dialed { child, stdin, stdout: lines, stderr, hello, key, ssh_kex })
        }
    }
}

/// The reply to hello, the pipe it came through, and the key proven by it.
type Opened = (Value, ToThere, FromThere, Option<String>);

/// Opens our encryption layer where the other core has it, and says hello. None: the pipe closed.
async fn open(
    to: Reach<'_>,
    session: Option<&str>,
    windows: bool,
    pinned: Option<Pinned<'_>>,
    hello: Value,
    mut stdin: ToThere,
    mut lines: FromThere,
) -> Result<Option<Opened>, RpcError> {
    let target = to.target;
    let (secure, dialing) = crate::line::dial();
    let _ = stdin.write_all(secure.as_bytes()).await;
    let Some(answer) = answer_to(&mut lines, 0, to).await? else { return Ok(None) };
    if windows && !is_windows(target) {
        WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).push(target.to_string());
    }
    let not_set_up = || {
        RpcError::new(
            "secure_failed",
            format!("{target} did not set up the encryption"),
            "update h0x-core on both computers",
        )
    };
    let (mut stdin, mut lines, key) = match answer["result"]["hello"].as_str() {
        Some(theirs) => {
            let (key, channel) =
                dialing.finish(theirs, pinned.map(|p| p.key)).map_err(|refused| match (refused, pinned) {
                    (crate::line::Refused::OtherKey, Some(pinned)) => other_key(to, session, pinned.name),
                    _ => not_set_up(),
                })?;
            let (reader, writer) = crate::line::spawn(channel, lines, stdin);
            (Box::new(writer) as ToThere, BufReader::new(Box::new(reader) as ReadThere), Some(key))
        }
        // An older core, without the layer.
        None if answer["error"]["data"]["kind"] == "unknown_method" => {
            if let Some(Pinned { name, .. }) = pinned {
                return Err(RpcError::new(
                    "encryption_missing",
                    format!("{name} runs an older h0x-core without the encryption used before"),
                    format!(
                        "update h0x-core there: `h0x-core machine update {name}`; if it is not older, someone may be in between"
                    ),
                ));
            }
            (stdin, lines, None)
        }
        None => {
            return Err(match answer.get("error") {
                Some(e) => {
                    let e = RpcError::from_json(e);
                    RpcError::new("secure_failed", format!("{target}: {}", shown(&e.message)), shown(&e.hint))
                }
                None => not_set_up(),
            });
        }
    };
    let _ = stdin.write_all(format!("{hello}\n").as_bytes()).await;
    match answer_to(&mut lines, 1, to).await? {
        Some(reply) => Ok(Some((reply, stdin, lines, key))),
        None if key.is_some() => Err(RpcError::new(
            "unreachable",
            format!("cannot reach {target}: the encrypted connection could not be opened"),
            "try again; if it stays, update h0x-core on both computers",
        )),
        None => Ok(None),
    }
}

/// The first line that is the reply to call `id`, past any banner a login prints; None at the end.
async fn answer_to(lines: &mut FromThere, id: u64, to: Reach<'_>) -> Result<Option<Value>, RpcError> {
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut *lines).take(MAX_PAYLOAD as u64).read_until(b'\n', &mut line).await {
            Ok(n @ 1..) if n == MAX_PAYLOAD && !line.ends_with(b"\n") => {
                return Err(unreachable(to, "its greeting has a line too long to read"));
            }
            Ok(1..) => match serde_json::from_slice::<Value>(&line) {
                Ok(reply) if reply["id"] == id => return Ok(Some(reply)),
                _ => continue,
            },
            _ => return Ok(None),
        }
    }
}

fn other_key(to: Reach, session: Option<&str>, name: &str) -> RpcError {
    let mut add = format!("{} --name {name}", to.add().trim_end_matches(" --name <name>"));
    if let Some(session) = session {
        add.push_str(&format!(" --session {session}"));
    }
    RpcError::new(
        "other_key",
        format!("{name} has another key than before, so it was not connected"),
        format!(
            "if h0x-core was reinstalled there: `h0x-core machine rm {name}`, then `{add}`; otherwise someone may be in between"
        ),
    )
}

/// `uname -sm` as this binary names platforms: `linux x86_64`, `macos aarch64`.
fn platform(uname: &str) -> String {
    let mut words = uname.split_whitespace();
    let os = match words.next() {
        Some("Linux") => "linux",
        Some("Darwin") => "macos",
        Some(os) if os.starts_with("MINGW") || os.starts_with("MSYS") => "windows",
        other => other.unwrap_or("?"),
    };
    let arch = match words.next() {
        Some("arm64" | "aarch64") => "aarch64",
        Some("x86_64" | "amd64") => "x86_64",
        other => other.unwrap_or("?"),
    };
    format!("{os} {arch}")
}

/// Runs `command` there as its login shell takes it (riding the shared
/// login), feeding it `input`: the last line it printed.
fn run_there(paths: &crate::paths::Paths, to: Reach, command: &str, input: &[u8]) -> Result<String, RpcError> {
    let out = run_raw(paths, to, command, input)?;
    match out.status.success() {
        true => Ok(last_line(&out.stdout)),
        false => Err(RpcError::new(
            "install_failed",
            format!("on {}: {}", to.target, last_line(&out.stderr)),
            "nothing was changed there",
        )),
    }
}

fn last_line(b: &[u8]) -> String {
    shown(String::from_utf8_lossy(b).lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default().trim())
}

/// Text from the other computer, fit to print here and not endless.
fn shown(text: &str) -> String {
    crate::status::one_line(text).chars().take(500).collect()
}

/// One command run there: long enough to copy h0x-core over a slow link.
const RUN_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Reads a pipe on its own thread, one byte past the limit at most.
fn collect(pipe: impl std::io::Read + Send + 'static) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::Read::take(pipe, MAX_PAYLOAD as u64 + 1), &mut kept);
        let _ = tx.send(kept);
    });
    rx
}

fn output(mut child: std::process::Child) -> Result<std::process::Output, &'static str> {
    let deadline = Instant::now() + RUN_LIMIT;
    let out = collect(child.stdout.take().expect("piped"));
    let err = collect(child.stderr.take().expect("piped"));
    let read = |pipe: std::sync::mpsc::Receiver<Vec<u8>>| match pipe
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        Ok(bytes) if bytes.len() > MAX_PAYLOAD => Err("it printed too much"),
        Ok(bytes) => Ok(bytes),
        Err(_) => Err("it did not finish in time"),
    };
    let result = read(out).and_then(|stdout| {
        let stderr = read(err)?;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(std::process::Output { status, stdout, stderr }),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                _ => return Err("it did not finish in time"),
            }
        }
    });
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn run_raw(
    paths: &crate::paths::Paths,
    to: Reach,
    command: &str,
    input: &[u8],
) -> Result<std::process::Output, RpcError> {
    use std::io::Write;
    let mut cmd = to.command(paths, &["BatchMode=yes", "ConnectTimeout=10"], command);
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| unreachable(to, &format!("cannot run it: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped");
    let input = input.to_vec();
    let feeder = std::thread::spawn(move || stdin.write_all(&input));
    let out = output(child).map_err(|why| unreachable(to, why))?;
    let _ = feeder.join();
    Ok(out)
}

/// Copies this very h0x-core to `target` (same OS and CPU only), swaps it in at
/// ~/.local/bin/h0x-core,
/// and restarts h0x-core there in `session`, so terminals there keep running.
/// Returns what the installed one says it is.
pub fn install(paths: &crate::paths::Paths, to: Reach, session: Option<&str>) -> Result<String, RpcError> {
    check_target(to)?;
    let target = to.target;
    if let Some(s) = session {
        check_name(s)?;
    }
    let here = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    let probe = run_raw(paths, to, "uname -sm", b"")?;
    let there = platform(&last_line(&probe.stdout));
    let windows = if probe.status.success() {
        there.starts_with("windows ")
    } else {
        let native = run_raw(paths, to, "cmd /d /c \"echo h0x-core-windows\"", b"")?;
        native.status.success() && last_line(&native.stdout) == "h0x-core-windows"
    };
    if windows {
        if to.via {
            return Err(RpcError::new(
                "install_failed",
                format!("{target} runs Windows"),
                "install h0x-core there yourself",
            ));
        }
        WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).push(target.to_string());
        return install_windows(paths, target, session);
    }
    if !probe.status.success() {
        return Err(RpcError::new(
            "install_failed",
            format!("on {target}: {}", last_line(&probe.stderr)),
            "nothing was changed there",
        ));
    }
    // Same OS and CPU: this very h0x-core. Else this version's released build for it.
    let exe = if there == here {
        std::env::current_exe()
            .and_then(std::fs::read)
            .map_err(|e| RpcError::internal(format!("cannot read this h0x-core: {e}")))?
    } else {
        let scratch = crate::releases::Scratch::new()?;
        let version = env!("CARGO_PKG_VERSION");
        let not_released = |_| {
            RpcError::new(
                "install_failed",
                format!("{target} is {there}, and h0x-core {version} has no release to download"),
                "install h0x-core there yourself",
            )
        };
        let m = crate::releases::manifest(Some(version), &scratch.0).map_err(not_released)?;
        let bin = crate::releases::download(&m, &there.replace(' ', "-"), &scratch.0)?;
        std::fs::read(bin).map_err(|e| RpcError::internal(e.to_string()))?
    };
    let n = exe.len();
    let session = session.map(|s| format!("H0X_CORE_SESSION={s} ")).unwrap_or_default();
    // Into a temp file beside the target, checked whole and running, then swapped.
    let script = format!(
        "set -e; d=$HOME/.local/bin; mkdir -p $d; rm -f $d/.h0x-core.new.*; t=$d/.h0x-core.new.$$; \
         head -c {n} > $t; [ $(($(wc -c < $t))) -eq {n} ] || {{ rm -f $t; echo \"the copy arrived incomplete\" >&2; exit 3; }}; \
         chmod 755 $t; $t --version > /dev/null || {{ rm -f $t; echo \"this h0x-core does not run there\" >&2; exit 4; }}; \
         mv -f $t $d/h0x-core; \
         {session}$d/h0x-core server restart > /dev/null; $d/h0x-core --version"
    );
    run_there(paths, to, &format!("sh -c '{script}'"), &exe)
}

/// Windows there: this version's release zip and the installer go to its
/// home folder, and the installer runs from them (no download there). It
/// swaps an h0x-core already there the planned way, so its terminals keep running.
fn install_windows(paths: &crate::paths::Paths, target: &str, session: Option<&str>) -> Result<String, RpcError> {
    let scratch = crate::releases::Scratch::new()?;
    let version = env!("CARGO_PKG_VERSION");
    let m = crate::releases::manifest(Some(version), &scratch.0).map_err(|_| {
        RpcError::new(
            "install_failed",
            format!("{target} runs Windows, and h0x-core {version} has no release to download"),
            "install h0x-core there yourself",
        )
    })?;
    let zip = crate::releases::fetch(&m, "windows-x86_64", &scratch.0)?;
    // The release's signature goes along, under the asset's own name: the installer there checks it.
    let sig = crate::releases::fetch_signature(&m, "windows-x86_64", &zip)?;
    let script = scratch.0.join("h0x-core-install.ps1");
    std::fs::write(&script, include_str!("../../../distribution/install.ps1"))
        .map_err(|e| RpcError::internal(e.to_string()))?;
    let mut scp = std::process::Command::new("scp");
    scp.arg("-q");
    #[cfg(unix)]
    scp.arg("-o")
        .arg(format!("ControlPath={}", control_path(paths, target).display()))
        .args(["-o", "ControlMaster=no"]);
    scp.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
    if let Some(config) = batch_config(paths) {
        scp.arg("-F").arg(config);
    }
    scp.arg("--").arg(&zip).args(&sig).arg(&script).arg(format!("{target}:"));
    let to = Reach { target, via: false };
    let out = scp.output().map_err(|e| unreachable(to, &format!("cannot run scp: {e}")))?;
    if !out.status.success() {
        return Err(RpcError::new(
            "install_failed",
            format!("copying h0x-core to {target}: {}", String::from_utf8_lossy(&out.stderr).trim()),
            "nothing was changed there",
        ));
    }
    // No quotes or $ in it: cmd and PowerShell read it the same.
    let session = session.map(|s| format!(" {s}")).unwrap_or_default();
    let unsigned = if sig.is_none() { " -Unsigned" } else { "" };
    run_there(
        paths,
        to,
        &format!(
            "powershell -NoProfile -ExecutionPolicy Bypass -File h0x-core-install.ps1 h0x-core-windows-x86_64.zip{session}{unsigned}"
        ),
        b"",
    )?;
    run_there(paths, to, &format!("{WINDOWS_HC} --version"), b"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_comes_from_the_target_host() {
        let default_name = |target| super::default_name(target, |_| false);
        assert_eq!(default_name("rohan").as_deref(), Some("rohan"));
        assert_eq!(default_name("can@Rohan.lan").as_deref(), Some("rohan"));
        assert_eq!(default_name("ssh://can@rohan:2222").as_deref(), Some("rohan"));
        assert_eq!(ssh_target("can@10.0.0.7:4396".into()), "ssh://can@10.0.0.7:4396");
        assert_eq!(ssh_target("rohan:2222".into()), "ssh://rohan:2222");
        for unchanged in ["rohan", "can@rohan", "ssh://can@rohan:2222", "can@fe80::1", "[::1]:22x", "can@rohan:"] {
            assert_eq!(ssh_target(unchanged.into()), unchanged);
        }
        assert_eq!(default_name("root@10.0.0.7").as_deref(), Some("10.0.0.7"));
        assert_eq!(default_name("[::1]"), None);
        assert_eq!(default_name(&format!("{}-extra.example.com", "a".repeat(31))), Some("a".repeat(31)));
        assert_eq!(super::default_name("rohan", |name| name == "rohan"), Some("rohan-2".into()));
        let ssh = |target| Reach { target, via: false };
        assert!(check_target(ssh("-oProxyCommand=x")).is_err() && check_target(ssh("a b")).is_err());
        assert!(check_target(Reach { target: "fly ssh console -C", via: true }).is_ok() || cfg!(windows));
        assert_eq!(platform("Darwin arm64"), "macos aarch64");
        assert_eq!(platform("Linux x86_64"), "linux x86_64");
        assert_eq!(platform("MINGW64_NT-10.0 x86_64"), "windows x86_64");
        assert_eq!(platform("MSYS_NT-10.0 x86_64"), "windows x86_64");
    }

    #[test]
    fn id_shaped_hosts_get_a_free_name() {
        for host in ["t440s", "t14", &format!("t1{}", "b".repeat(30))] {
            let expected = format!("{}-2", &host[..host.len().min(30)]);
            assert_eq!(default_name(host, |_| false), Some(expected));
            assert_eq!(
                default_name(host, |name| name.ends_with("-2")),
                Some(format!("{}-3", &host[..host.len().min(30)]))
            );
        }
        assert_eq!(default_name("t14!", |_| false), None);
    }

    #[test]
    fn id_shaped_hosts_are_named_whatever_the_case_user_port_or_domain() {
        for target in ["T14", "can@t14", "ssh://can@t14:2222", "t14.lan", "t14.", "CAN@T14.LAN:22"] {
            assert_eq!(default_name(target, |_| false).as_deref(), Some("t14-2"), "{target}");
        }
        // Not id-shaped: kept as they are.
        for (target, name) in [("t0", "t0"), ("ta1", "ta1"), ("t", "t"), ("tl4", "tl4"), ("Rohan.", "rohan")] {
            assert_eq!(default_name(target, |_| false).as_deref(), Some(name), "{target}");
        }
        // The suffix never makes a 32-character name longer.
        for len in [31, 32, 33] {
            let host = format!("t1{}", "b".repeat(len - 2));
            let name = default_name(&host, |_| false).unwrap();
            assert!(name.len() <= 32 && name.ends_with("-2") && !crate::terminals::id_shaped(&name), "{len}: {name}");
        }
    }

    #[test]
    fn a_host_and_port_target_becomes_an_ssh_url_whatever_its_shape() {
        for (target, url) in [
            ("CAN@ROHAN:2222", "ssh://CAN@ROHAN:2222"),
            ("rohan.lan.:22", "ssh://rohan.lan.:22"),
            ("t14:22", "ssh://t14:22"),
            ("can@rohan:0", "ssh://can@rohan:0"),
            ("can@rohan:65535", "ssh://can@rohan:65535"),
            ("a@b@rohan:22", "ssh://a@b@rohan:22"),
        ] {
            assert_eq!(ssh_target(target.into()), url, "{target}");
        }
        for unchanged in
            ["", ":22", "rohan:22:33", "rohan:-22", "rohan: 22", "::1", "[::1]", "can@[fe80::1]", "ssh://rohan:22"]
        {
            assert_eq!(ssh_target(unchanged.into()), unchanged, "{unchanged}");
        }
    }

    #[test]
    fn a_bracketed_ipv6_host_and_port_becomes_an_ssh_url() {
        // ssh reads a port only from `ssh://`: `[::1]:22` as a plain target is a host name.
        for (target, url) in [("[::1]:22", "ssh://[::1]:22"), ("can@[fe80::1]:2222", "ssh://can@[fe80::1]:2222")] {
            assert_eq!(ssh_target(target.into()), url, "{target}");
        }
    }

    #[test]
    fn a_target_never_reaches_ssh_as_an_option() {
        let ssh = |target| Reach { target, via: false };
        for bad in ["", "-oProxyCommand=x", "can@-oProxyCommand=x", "ssh://-oProxyCommand=x", "ssh://can@-p22"] {
            assert!(check_target(ssh(bad)).is_err(), "{bad:?}");
        }
        for bad_port in ["can@rohan:2222", "rohan:22"] {
            let err = check_target(ssh(bad_port)).unwrap_err();
            assert!(err.message.contains(&format!("ssh://{bad_port}")), "{bad_port:?}: {}", err.message);
        }
        for ok in ["rohan", "can@rohan", "ssh://can@rohan:2222", "can-1@rohan-2", "can@fe80::1"] {
            assert!(check_target(ssh(ok)).is_ok(), "{ok:?}");
        }
        if fake_ssh().is_none() {
            let paths = crate::paths::Paths::from_env().unwrap();
            let cmd = ssh("rohan").command(&paths, &["BatchMode=yes"], "true");
            let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            assert_eq!(args[args.len() - 3..], ["--", "rohan", "true"], "{args:?}");
        }
    }

    #[test]
    fn a_windows_box_gets_one_line_cmd_and_powershell_read_alike() {
        let paths = crate::paths::Paths::from_env().unwrap();
        let cmd = pipe(&paths, Reach { target: "winbox", via: false }, Some("s1"), true);
        let line = cmd.as_std().get_args().last().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            line,
            format!(
                "cmd /d /c \"if exist {WINDOWS_HC} ({WINDOWS_HC} connect --session s1) else (echo {NOT_HERE} 1>&2 & exit /b 127)\""
            )
        );
    }

    // What ssh adds at `LogLevel=DEBUG1`.
    const BEFORE_LOGIN: &str = "OpenSSH_9.6p1, OpenSSL 3.2.1 30 Jan 2024\n\
        debug1: Reading configuration data C:\\Users\\me/.ssh/config\n\
        debug1: Connecting to 192.0.2.7 [192.0.2.7] port 22.\n\
        debug1: kex: algorithm: sntrup761x25519-sha512@openssh.com\n\
        debug1: kex: host key algorithm: ssh-ed25519\n\
        debug1: Authentications that can continue: publickey,password\n";
    const LOGIN: &str = "Authenticated to 192.0.2.7 ([192.0.2.7]:22) using \"publickey\".\n\
        debug1: channel 0: new session [client-session] (inactive timeout: 0)\n";
    const AT_THE_END: &str = "debug1: client_input_channel_req: channel 0 rtype exit-status reply 0\n\
        Transferred: sent 3532, received 4132 bytes, in 0.0 seconds\n\
        Bytes per second: sent 75917.8, received 88814.4\n\
        debug1: Exit status 1\n";

    const ADDED: &str = ", with what ssh adds";

    /// A failure: its name, what is written to stderr, the exit code; the error's kind, how its message ends,
    /// and whether the line for Windows is tried next.
    const FAILURES: &[(&str, &str, i32, &str, &str, bool)] = &[
        ("wrong password", "can@rohan: Permission denied (publickey,password).\r\n", 255, "needs_login", "", false),
        (
            "unknown host",
            "ssh: Could not resolve hostname rohan: Name or service not known\r\n",
            255,
            "unreachable",
            ": ssh: Could not resolve hostname rohan: Name or service not known",
            false,
        ),
        (
            "host key changed",
            "@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\r\nHost key verification failed.\r\n",
            255,
            "unreachable",
            ": Host key verification failed.",
            false,
        ),
        ("refused, no line end", "Connection refused", 255, "unreachable", ": Connection refused", false),
        ("not installed", "h0x-core is not installed here\n", 127, "h0x_core_missing", "", false),
        ("not installed, by the code alone", "", 127, "h0x_core_missing", "", true),
        ("not installed, by the text alone", "h0x-core is not installed here \r\n", 1, "h0x_core_missing", "", false),
        (
            "denied by the shell there",
            "sh: 1: exec: /home/can/h0x-core: Permission denied\n",
            126,
            "unreachable",
            ": sh: 1: exec: /home/can/h0x-core: Permission denied",
            true,
        ),
        (
            "a shell on Windows",
            "'C:\\tools\\new\\sh' is not recognized\r\n\r\n",
            1,
            "unreachable",
            r": 'C:\tools\new\sh' is not recognized",
            true,
        ),
        ("nothing said", "", 0, "unreachable", ": the connection closed", true),
        ("no line end there", "first\nno space left", 1, "unreachable", ": no space left", true),
    ];

    /// No test of its own: started in place of ssh by the tests below, it does what `STAND_IN` says.
    #[test]
    fn stand_in_for_ssh() {
        let Ok(does) = std::env::var("STAND_IN") else { return };
        let (mut out, mut err) = (io::stdout().lock(), io::stderr());
        let endless = |pipe: &mut dyn Write| while pipe.write_all(&[b'x'; 1 << 16]).is_ok() {};
        let mut code = 0;
        match does.as_str() {
            "endless output" => endless(&mut out),
            "endless errors" => endless(&mut err),
            "errors at the limit" => err.write_all(&vec![b'x'; MAX_PAYLOAD]).unwrap(),
            "errors over the limit" => err.write_all(&vec![b'x'; MAX_PAYLOAD + 1]).unwrap(),
            "output" => out.write_all(b"one\ntwo\n").unwrap(),
            "input" => {
                let read = io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
                writeln!(out, "{read}").unwrap();
            }
            "failure" => {
                err.write_all(b"first\nwhy\n").unwrap();
                code = 3;
            }
            "nothing" => {}
            "no answer" | "half an answer" => {
                if does == "half an answer" {
                    out.write_all(b"\n{\"id\":0,\"result\":{\"hel").unwrap();
                    // More than a pipe holds: this write ends only once the half answer has been read.
                    out.write_all(&vec![b'x'; 1 << 20]).unwrap();
                    out.flush().unwrap();
                    std::fs::write(half_read(), "").unwrap();
                }
                io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
            }
            "banner" => {
                out.write_all(b"\n\xff\xfe no text\n{\"id\":2}\n{\"id\"\n").unwrap();
                for n in 0..5000 {
                    writeln!(out, "Welcome, line {n}").unwrap();
                }
                // The longest line there may be.
                out.write_all(&vec![b'x'; MAX_PAYLOAD - 1]).unwrap();
                out.write_all(b"\n{\"id\":0,\"error\":{\"data\":{\"kind\":\"unknown_method\"}}}\n").unwrap();
                out.write_all(b"{\"id\":1,\"result\":{\"version\":\"9\"}}\n").unwrap();
            }
            "refusal" => {
                err.write_all(b"debug\nConnection refused\n").unwrap();
                code = 255;
            }
            "errors after its output ends" => {
                #[cfg(unix)]
                drop(unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(1) });
                #[cfg(windows)]
                {
                    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
                    drop(unsafe { OwnedHandle::from_raw_handle(out.as_raw_handle()) });
                }
                err.write_all(&vec![b'x'; MAX_PAYLOAD + 1000]).unwrap();
                code = 255;
            }
            "refusal and a pipe left open" => {
                #[cfg(windows)]
                {
                    use std::os::windows::io::AsRawHandle;
                    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
                    // Only its stderr is to stay open.
                    assert_ne!(unsafe { SetHandleInformation(out.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) }, 0);
                }
                err.write_all(BEFORE_LOGIN.as_bytes()).unwrap();
                err.write_all(b"Connection refused\n").unwrap();
                #[allow(clippy::zombie_processes)] // It has to outlive this process.
                std::process::Command::new(std::env::current_exe().unwrap())
                    .arg("stand_in_for_ssh")
                    .env("STAND_IN", "a pipe left open")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap();
                code = 255;
            }
            // Ends by itself once nobody reads it.
            "a pipe left open" => {
                while err.write_all(b"\n").is_ok() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            "many messages" => {
                let line = format!("debug1: {}\n", "x".repeat(1015));
                err.write_all(BEFORE_LOGIN.as_bytes()).unwrap();
                err.write_all(line.repeat(256).as_bytes()).unwrap();
                out.write_all(b"\n{\"id\":0,\"error\":{\"data\":{\"kind\":\"unknown_method\"}}}\n").unwrap();
                out.write_all(b"{\"id\":1,\"result\":{\"version\":\"9\"}}\n").unwrap();
                out.flush().unwrap();
                err.write_all(line.repeat(1024).as_bytes()).unwrap();
                out.write_all(b"still here\n").unwrap();
                out.flush().unwrap();
                io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
            }
            failure => {
                let (name, added) = failure.strip_suffix(ADDED).map_or((failure, false), |name| (name, true));
                let failure = FAILURES.iter().find(|f| f.0 == name).unwrap_or_else(|| panic!("{name}"));
                let (said, status) = (failure.1, failure.2);
                // 255 is ssh's own failure; with any other code it had logged in.
                let (before, after) = match (added, status) {
                    (false, _) => (String::new(), ""),
                    (true, 255) => (BEFORE_LOGIN.into(), ""),
                    (true, _) => ([BEFORE_LOGIN, LOGIN].concat(), AT_THE_END),
                };
                err.write_all([before.as_str(), said, after].concat().as_bytes()).unwrap();
                code = status;
            }
        }
        let _ = out.flush();
        std::process::exit(code);
    }

    /// Runs `test` again for each case, in a process of its own whose ssh is the stand-in; there it returns the case.
    fn stand_in_case(test: &str, cases: &[&str]) -> Option<String> {
        if let Ok(case) = std::env::var("STAND_IN") {
            return Some(case);
        }
        let exe = std::env::current_exe().unwrap();
        for case in cases {
            let ran = std::process::Command::new(&exe)
                .args(["--exact", &format!("machines::tests::{test}")])
                .env("STAND_IN", case)
                .env("H0X_CORE_SSH", &exe)
                .env("RUST_TEST_NOCAPTURE", "1")
                .env("RUST_TEST_THREADS", "2")
                .output()
                .unwrap();
            let (out, err) = (String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
            assert!(ran.status.success() && out.contains("1 passed"), "{case}: {out}{err}");
        }
        None
    }

    /// Made by the stand-in once its half an answer has been read.
    fn half_read() -> std::path::PathBuf {
        crate::platform::test_scratch().join("h0x-core-half-read")
    }

    const STAND_IN: Reach = Reach { target: "stand_in_for_ssh", via: false };

    fn no_paths() -> crate::paths::Paths {
        let root = crate::platform::test_scratch().join("h0x-core-no-paths");
        crate::paths::Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        }
    }

    #[tokio::test]
    async fn a_greeting_may_follow_a_long_banner_but_never_an_endless_line() {
        let cases = ["banner", "endless output", "refusal", "errors after its output ends"];
        let test = "a_greeting_may_follow_a_long_banner_but_never_an_endless_line";
        let Some(case) = stand_in_case(test, &cases) else { return };
        let dialed = dial(&no_paths(), STAND_IN, None, json!({}), None).await;
        if case == "banner" {
            let hello = dialed.unwrap_or_else(|e| panic!("{}", e.message)).hello;
            assert_eq!(hello, json!({"version": "9"}));
            return;
        }
        let e = dialed.err().expect("no greeting");
        assert_eq!(e.kind, "unreachable");
        assert!(e.message.len() < 1 << 16, "a reason of {} bytes, kept and shown for the machine", e.message.len());
        match case.as_str() {
            "endless output" => {
                assert!(e.message.ends_with("its greeting has a line too long to read"), "{}", e.message)
            }
            "refusal" => assert!(e.message.ends_with(": Connection refused"), "{}", e.message),
            _ => {}
        }
    }

    /// Dials the failure that `case` names, and checks what comes of it.
    async fn fails_as_listed(case: &str) {
        let name = case.strip_suffix(ADDED).unwrap_or(case);
        let (.., kind, end, probe) = *FAILURES.iter().find(|f| f.0 == name).unwrap();
        let mut probe_windows = false;
        let dialed = dial_once(&no_paths(), STAND_IN, None, json!({}), None, false, &mut probe_windows).await;
        let e = dialed.err().expect("a failure");
        assert_eq!((e.kind.as_str(), probe_windows), (kind, probe), "{case}: {}", e.message);
        assert!(e.message.ends_with(end), "{case}: {}", e.message);
        for added in ["debug1", "Bytes per second", "Transferred"] {
            assert!(!e.message.contains(added), "{case}: {}", e.message);
        }
    }

    #[tokio::test]
    async fn a_failed_dial_says_the_same_with_and_without_what_ssh_adds() {
        let names = FAILURES.iter().map(|f| f.0);
        let cases: Vec<String> = names.flat_map(|name| [name.to_string(), format!("{name}{ADDED}")]).collect();
        // The last one has a test of its own.
        let cases: Vec<&str> = cases[..cases.len() - 1].iter().map(String::as_str).collect();
        let test = "a_failed_dial_says_the_same_with_and_without_what_ssh_adds";
        let Some(case) = stand_in_case(test, &cases) else { return };
        fails_as_listed(&case).await;
    }

    #[tokio::test]
    async fn an_unfinished_line_from_there_is_the_reason_without_what_ssh_adds_to_it() {
        let test = "an_unfinished_line_from_there_is_the_reason_without_what_ssh_adds_to_it";
        let Some(case) = stand_in_case(test, &["no line end there, with what ssh adds"]) else { return };
        fails_as_listed(&case).await;
    }

    #[tokio::test]
    async fn a_failed_dial_ends_though_something_keeps_its_stderr_open() {
        let test = "a_failed_dial_ends_though_something_keeps_its_stderr_open";
        if stand_in_case(test, &["refusal and a pipe left open"]).is_none() {
            return;
        }
        let (paths, start) = (no_paths(), Instant::now());
        let dialed = dial_once(&paths, STAND_IN, None, json!({}), None, false, &mut false).await;
        let took = start.elapsed();
        assert!(took < Duration::from_secs(15), "took {took:?}");
        let e = dialed.err().expect("refused");
        assert_eq!(e.kind, "unreachable");
        assert!(e.message.ends_with(": Connection refused"), "{}", e.message);
    }

    #[tokio::test]
    async fn more_messages_than_a_pipe_holds_never_block_the_connection() {
        let test = "more_messages_than_a_pipe_holds_never_block_the_connection";
        if stand_in_case(test, &["many messages"]).is_none() {
            return;
        }
        let mut d =
            dial(&no_paths(), STAND_IN, None, json!({}), None).await.unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(d.ssh_kex.as_deref(), Some("sntrup761x25519-sha512@openssh.com"));
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(20), d.stdout.read_line(&mut line)).await;
        assert!(read.is_ok(), "blocked while connected");
        assert_eq!(line, "still here\n");
    }

    /// The key exchange and the text kept from these reads of stderr.
    fn heard(ssh: bool, reads: &[&[u8]]) -> (Option<String>, String) {
        let mut said = Said { ssh, ..Said::default() };
        for read in reads {
            said.hear(read);
        }
        let stderr = Stderr { said: Arc::new(Mutex::new(said)), reading: tokio::task::JoinSet::new() };
        (stderr.kex(), stderr.text())
    }

    #[test]
    fn the_last_key_exchange_is_found_however_the_messages_are_split() {
        let jump = "debug1: kex: algorithm: curve25519-sha256\nAuthenticated to jump using \"publickey\".\n";
        for name in ["sntrup761x25519-sha512@openssh.com", "mlkem768x25519-sha256"] {
            for end in ["\n", "\r\n"] {
                let all = [jump, BEFORE_LOGIN, LOGIN, "remote-err\n", AT_THE_END].concat();
                let all = all.replace("sntrup761x25519-sha512@openssh.com", name).replace('\n', end).into_bytes();
                let want = (Some(name.to_string()), format!("remote-err{end}"));
                for at in 0..=all.len() {
                    let (first, second) = all.split_at(at);
                    assert_eq!(heard(true, &[first, second]), want, "split at {at}");
                }
                assert_eq!(heard(true, &all.chunks(1).collect::<Vec<_>>()), want);
                // Not our own ssh: nothing is taken from it and nothing left out.
                assert_eq!(heard(false, &[&all]), (None, String::from_utf8(all).unwrap()));
            }
        }
        for (last, kept) in [("debug1: chan", ""), ("Bytes per second: sent 7", ""), ("why", "why"), ("", "")] {
            assert_eq!(heard(true, &[b"first\n", last.as_bytes()]).1, format!("first\n{kept}"));
        }
    }

    #[test]
    fn a_key_exchange_name_that_is_not_one_is_unknown() {
        let line = |name: &[u8]| [&b"debug1: kex: algorithm: "[..], name, b"\r\n"].concat();
        let known = line(b"curve25519-sha256");
        for name in ["a".to_string(), "x".repeat(64), "ecdh-sha2-nistp256".into(), "A_b.c@d-9".into()] {
            assert_eq!(heard(true, &[&known, &line(name.as_bytes())]), (Some(name), String::new()));
        }
        let long = "x".repeat(65);
        for name in ["", " ", "(no match)", "a b", "a/b", "caf\u{e9}", "\u{1b}[31mx", long.as_str()] {
            assert_eq!(heard(true, &[&known, &line(name.as_bytes())]), (None, String::new()), "{name:?}");
        }
        assert_eq!(heard(true, &[&known, &line(b"a\xff")]), (None, String::new()));
        assert_eq!(heard(true, &[]), (None, String::new()));
        assert_eq!(heard(true, &[b"debug1: kex: host key algorithm: ssh-ed25519\n"]), (None, String::new()));
        let inside = "it said debug1: kex: algorithm: a\n";
        assert_eq!(heard(true, &[inside.as_bytes()]), (None, "it said \n".into()));
        assert_eq!(heard(false, &[inside.as_bytes()]), (None, inside.into()));
    }

    #[test]
    fn a_key_exchange_named_after_the_last_login_does_not_count() {
        let later = b"debug1: kex: algorithm: mlkem768x25519-sha256\n";
        let known = Some("sntrup761x25519-sha512@openssh.com".to_string());
        assert_eq!(heard(true, &[BEFORE_LOGIN.as_bytes(), LOGIN.as_bytes(), later]).0, known);
        // Not known at the login: it stays so.
        assert_eq!(heard(true, &[LOGIN.as_bytes(), later]).0, None);
        // After a jump host's login the next one counts, once it is logged in too.
        let jump = b"debug1: kex: algorithm: curve25519-sha256\nAuthenticated to jump using \"publickey\".\n";
        assert_eq!(heard(true, &[jump, BEFORE_LOGIN.as_bytes(), LOGIN.as_bytes(), later]).0, known);
    }

    #[test]
    fn nothing_is_kept_once_the_messages_are_forgotten() {
        let mut said = Said { ssh: true, ..Said::default() };
        said.hear([BEFORE_LOGIN, LOGIN, "first\nunfin"].concat().as_bytes());
        let stderr = Stderr { said: Arc::new(Mutex::new(said)), reading: tokio::task::JoinSet::new() };
        assert_eq!(stderr.text(), "first\nunfin");
        stderr.forget();
        for later in ["", "ished\n", "more\nand mo", "re\n", AT_THE_END] {
            stderr.said.lock().unwrap().hear(later.as_bytes());
            assert_eq!(stderr.text(), "", "{later:?}");
            assert_eq!(stderr.said.lock().unwrap().text.capacity(), 0, "{later:?}");
        }
        assert_eq!(stderr.kex().as_deref(), Some("sntrup761x25519-sha512@openssh.com"));
    }

    #[test]
    fn no_more_than_the_limit_is_kept_of_what_is_said() {
        let mut said = Said { ssh: true, ..Said::default() };
        let chunk = format!("debug1: {}\n", "x".repeat((1 << 16) - 9));
        for _ in 0..=MAX_PAYLOAD / chunk.len() {
            said.hear(chunk.as_bytes());
            assert!(said.text.is_empty());
        }
        let chunk = [b'x'; 1 << 16];
        for _ in 0..=MAX_PAYLOAD / chunk.len() {
            said.hear(&chunk);
            assert!(said.text.len() <= MAX_PAYLOAD);
        }
        said.hear(b"\ndebug1: kex: algorithm: curve25519-sha256\nmore\n");
        assert_eq!((said.text.len(), said.kex.as_deref()), (MAX_PAYLOAD, Some("curve25519-sha256")));
        said.hear(b"debug1: kex: algorithm: mlkem768x25519-sha256\n");
        assert_eq!((said.text.len(), said.kex.as_deref()), (MAX_PAYLOAD, Some("mlkem768x25519-sha256")));
    }

    #[test]
    fn only_ssh_itself_is_asked_for_more_messages() {
        if fake_ssh().is_some() {
            return;
        }
        for windows in [false, true] {
            let args = |to| -> Vec<String> {
                let cmd = pipe(&no_paths(), to, None, windows);
                cmd.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect()
            };
            let ssh = args(ROHAN);
            let at = ssh.iter().position(|a| a == "LogLevel=DEBUG1").expect("asked");
            assert_eq!(ssh[at - 1], "-o", "{ssh:?}");
            assert_eq!(ssh[ssh.len() - 4..ssh.len() - 1], ["-T", "--", "rohan"], "{ssh:?}");
            let via = args(Reach { target: "box", via: true });
            assert!(!via.iter().any(|a| a.contains("LogLevel")), "{via:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_dial_ends_after_20_seconds_without_a_whole_answer_to_secure() {
        let test = "a_dial_ends_after_20_seconds_without_a_whole_answer_to_secure";
        let Some(case) = stand_in_case(test, &["no answer", "half an answer"]) else { return };
        let paths = no_paths();
        let _ = std::fs::remove_file(half_read());
        let late = async {
            let start = Instant::now();
            // Never idle meanwhile, so the paused clock stands still.
            while case == "half an answer" && !half_read().exists() {
                assert!(start.elapsed() < Duration::from_secs(60), "the half answer is not read");
                tokio::task::yield_now().await;
            }
            tokio::time::advance(Duration::from_secs(21)).await;
        };
        // The dial is polled first, so its limit runs before the clock is moved.
        let (dialed, ()) = tokio::join!(dial(&paths, STAND_IN, None, json!({}), None), late);
        let e = dialed.err().expect("no whole answer");
        assert_eq!(e.kind, "unreachable", "{case}");
        assert!(e.message.ends_with("no answer within 20 s"), "{case}: {}", e.message);
    }

    /// The reply to hello and the key learnt, or why not.
    type Outcome = Result<Option<(Value, Option<String>)>, RpcError>;

    /// Opens a line to a far side that sends what `there` makes of the hello in `secure`, then ends.
    /// Also gives all that was sent after the `secure` line.
    async fn opened(
        to: Reach<'_>,
        session: Option<&str>,
        pinned: Option<Pinned<'_>>,
        there: impl FnOnce(&str) -> Vec<u8>,
    ) -> (Outcome, String) {
        let (stdin, heard) = tokio::io::duplex(1 << 16);
        let (mut say, stdout) = tokio::io::duplex(1 << 16);
        let near = async move {
            let hello = json!({"id": 1, "method": "hello"});
            let stdout = BufReader::new(Box::new(stdout) as ReadThere);
            let opened = open(to, session, false, pinned, hello, Box::new(stdin), stdout).await;
            opened.map(|opened| opened.map(|(reply, _, _, key)| (reply, key)))
        };
        let far = async move {
            let mut heard = BufReader::new(heard);
            let mut first = String::new();
            heard.read_line(&mut first).await.unwrap();
            let request: Value = serde_json::from_str(&first).unwrap();
            assert_eq!(request["method"], "secure", "{first}");
            let answer = there(request["params"]["hello"].as_str().unwrap());
            say.write_all(&answer).await.unwrap();
            drop(say);
            let mut rest = Vec::new();
            heard.read_to_end(&mut rest).await.unwrap();
            String::from_utf8_lossy(&rest).into_owned()
        };
        tokio::join!(near, far)
    }

    /// What a core with the layer sends: its answer to `secure`, and its reply to hello in one record.
    fn with_layer(key: &crate::bridge::web::e2e::ServerKey, hello: &str) -> (Vec<u8>, Vec<u8>) {
        let (answer, mut channel) = crate::line::accept(hello, key).unwrap();
        let answer = format!("{}\n", json!({"id": 0, "result": {"hello": answer}}));
        let sealed = channel.send.seal(b"{\"id\":1,\"result\":{\"version\":\"9\"}}\n").unwrap();
        let record = [&(sealed.len() as u32).to_be_bytes()[..], &sealed].concat();
        (answer.into_bytes(), record)
    }

    const ROHAN: Reach = Reach { target: "rohan", via: false };

    #[tokio::test]
    async fn a_key_is_learnt_from_a_reply_sealed_with_it_and_never_after_a_changed_byte() {
        let key = crate::bridge::web::e2e::ServerKey::generate();
        let fp = key.fp();
        for pinned in [None, Some(Pinned { name: "box", key: &fp })] {
            let there = |hello: &str| {
                let (answer, record) = with_layer(&key, hello);
                [&b"Welcome to rohan!\n\n{\"id\":1}\n"[..], &answer, &record].concat()
            };
            let (got, sent) = opened(ROHAN, None, pinned, there).await;
            assert_eq!(got.unwrap(), Some((json!({"id": 1, "result": {"version": "9"}}), Some(fp.clone()))));
            assert!(!sent.contains("method"), "in plain: {sent}");
        }
        // Twenty places in the answer's hello, then twenty in the first record, its length included.
        for n in 0..40 {
            let there = |hello: &str| {
                let (answer, record) = with_layer(&key, hello);
                let start = br#"{"id":0,"result":{"hello":""#.len();
                assert_eq!(answer[start], b'{');
                let (from, len) = match n {
                    ..20 => (start, answer.len() - start - "\"}}\n".len()),
                    _ => (answer.len(), record.len()),
                };
                let mut sent = [answer, record].concat();
                sent[from + len * (n % 20) / 20] ^= 1;
                sent
            };
            let (got, sent) = opened(ROHAN, None, None, there).await;
            assert!(!sent.contains("method"), "{n}: in plain: {sent}");
            if n < 20 {
                assert!(!matches!(got, Ok(Some(_))), "{n}: opened");
            } else {
                let e = got.unwrap_err();
                assert_eq!(e.kind, "unreachable", "{n}");
                assert!(e.message.ends_with("the encrypted connection could not be opened"), "{n}: {}", e.message);
            }
        }
    }

    #[tokio::test]
    async fn a_stored_key_is_never_given_up_and_nothing_follows_a_refusal() {
        // Would open in plain if anything went on after a refused `secure`.
        let reply = "{\"id\":1,\"result\":{\"version\":\"9\"}}\n";
        let sends = |answer: &str| {
            let sent = format!("{answer}\n{reply}").into_bytes();
            move |_: &str| sent
        };
        let older = r#"{"id":0,"error":{"message":"unknown method","data":{"kind":"unknown_method"}}}"#;
        let (got, sent) = opened(ROHAN, None, None, sends(older)).await;
        assert_eq!(got.unwrap(), Some((json!({"id": 1, "result": {"version": "9"}}), None)));
        assert_eq!(sent, "{\"id\":1,\"method\":\"hello\"}\n");

        let stored = Some(Pinned { name: "box", key: "the key from before" });
        let (got, sent) = opened(ROHAN, None, stored, sends(older)).await;
        let e = got.unwrap_err();
        assert_eq!(e.kind, "encryption_missing");
        assert_eq!(e.message, "box runs an older h0x-core without the encryption used before");
        assert!(e.hint.contains("`h0x-core machine update box`"), "{}", e.hint);
        assert_eq!(sent, "");

        let port = Reach { target: "ssh://can@rohan:2222", via: false };
        let via = Reach { target: r"box.cmd 'C:\a b'", via: true };
        let key = crate::bridge::web::e2e::ServerKey::generate();
        for (to, session, add) in [
            (ROHAN, None, "h0x-core machine add rohan --name box"),
            (port, Some("dev"), "h0x-core machine add ssh://can@rohan:2222 --name box --session dev"),
            (via, Some("dev"), r"h0x-core machine add --via 'box.cmd '\''C:\a b'\''' --name box --session dev"),
        ] {
            let there = |hello: &str| {
                let (answer, record) = with_layer(&key, hello);
                [answer, record].concat()
            };
            let (got, sent) = opened(to, session, stored, there).await;
            let e = got.unwrap_err();
            assert_eq!(e.kind, "other_key");
            assert_eq!(e.message, "box has another key than before, so it was not connected");
            assert!(e.hint.contains(&format!("`h0x-core machine rm box`, then `{add}`")), "{}", e.hint);
            assert_eq!(sent, "");
        }

        for pinned in [None, stored] {
            let refused = r#"{"id":0,"error":{"message":"line.key is damaged","data":{"kind":"secure_failed","hint":"fix it there"}}}"#;
            let (got, sent) = opened(ROHAN, None, pinned, sends(refused)).await;
            let e = got.unwrap_err();
            assert_eq!((e.kind.as_str(), e.message.as_str()), ("secure_failed", "rohan: line.key is damaged"));
            assert_eq!((e.hint.as_str(), sent.as_str()), ("fix it there", ""));
            for answer in [
                r#"{"id":0}"#,
                r#"{"id":0,"result":null}"#,
                r#"{"id":0,"result":{"hello":null}}"#,
                r#"{"id":0,"result":{"hello":""}}"#,
                r#"{"id":0,"result":{"hello":"{}"}}"#,
                r#"{"id":0,"error":null}"#,
                r#"{"id":0,"error":{"code":-32601,"message":"no"}}"#,
            ] {
                let (got, sent) = opened(ROHAN, None, pinned, sends(answer)).await;
                assert_eq!(got.unwrap_err().kind, "secure_failed", "{answer}");
                assert_eq!(sent, "", "{answer}");
            }
            for ends in ["", "Welcome to rohan!\n", r#"{"id":0,"result":{"hel"#] {
                let (got, sent) = opened(ROHAN, None, pinned, |_| ends.into()).await;
                assert_eq!((got.unwrap(), sent.as_str()), (None, ""), "{ends}");
            }
        }
    }

    #[test]
    fn a_list_saved_before_keys_loads_and_one_with_a_key_is_read_by_an_older_core() {
        let before =
            r#"[{"name":"vps","target":"can@rohan","session":null,"id":"a1","host":"rohan","version":"0.1.36"}]"#;
        let mut machines: Vec<Machine> = serde_json::from_str(before).unwrap();
        assert_eq!(machines[0].line_key, None);
        assert!(!serde_json::to_string(&machines).unwrap().contains("line_key"));

        machines[0].line_key = Some("its key".into());
        let saved = serde_json::to_string(&machines).unwrap();
        let again: Vec<Machine> = serde_json::from_str(&saved).unwrap();
        assert_eq!(again[0].line_key.as_deref(), Some("its key"));
        /// `Machine` as released before the key.
        #[derive(Deserialize)]
        struct Older {
            name: String,
            target: String,
            #[serde(default)]
            via: bool,
            #[serde(default)]
            temporary: bool,
            session: Option<String>,
            id: String,
            host: String,
            version: String,
        }
        let older: Vec<Older> = serde_json::from_str(&saved).unwrap();
        let m = &older[0];
        assert_eq!([&m.name, &m.target, &m.id, &m.host, &m.version], ["vps", "can@rohan", "a1", "rohan", "0.1.36"]);
        assert_eq!((m.via, m.temporary, m.session.as_deref()), (false, false, None));
    }

    #[test]
    fn a_command_run_there_ends_when_it_prints_too_much_and_is_unchanged_otherwise() {
        let test = "a_command_run_there_ends_when_it_prints_too_much_and_is_unchanged_otherwise";
        let ends = ["endless output", "endless errors", "errors over the limit"];
        let cases = [&ends[..], &["errors at the limit", "output", "input", "failure", "nothing"]].concat();
        let Some(case) = stand_in_case(test, &cases) else { return };
        let input = if case == "input" { vec![b'i'; 3 << 20] } else { Vec::new() };
        let ran = run_raw(&no_paths(), STAND_IN, "a command", &input);
        if ends.contains(&case.as_str()) {
            let e = ran.expect_err("too much output");
            assert_eq!(e.kind, "unreachable");
            assert!(e.message.ends_with(": it printed too much"), "{}", e.message);
            return;
        }
        let ran = ran.unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(ran.status.code(), Some(if case == "failure" { 3 } else { 0 }));
        match case.as_str() {
            "errors at the limit" => assert_eq!(ran.stderr.len(), MAX_PAYLOAD),
            "failure" => assert_eq!(ran.stderr, b"first\nwhy\n"),
            _ => assert!(ran.stderr.is_empty()),
        }
        let last = run_there(&no_paths(), STAND_IN, "a command", &input);
        match case.as_str() {
            "output" => {
                assert!(ran.stdout.ends_with(b"one\ntwo\n"));
                assert_eq!(last.ok().unwrap(), "two");
            }
            "input" => assert_eq!(last.ok().unwrap(), input.len().to_string()),
            "failure" => assert_eq!(last.unwrap_err().message, "on stand_in_for_ssh: why"),
            _ => {}
        }
    }

    #[test]
    fn output_is_read_one_byte_past_the_limit_at_most() {
        use std::io::Read;
        for (printed, kept) in [(0, 0), (1, 1), (MAX_PAYLOAD, MAX_PAYLOAD), (MAX_PAYLOAD + 5, MAX_PAYLOAD + 1)] {
            assert_eq!(collect(io::repeat(b'x').take(printed as u64)).recv().unwrap().len(), kept);
        }
        assert_eq!(collect(io::repeat(b'x')).recv().unwrap().len(), MAX_PAYLOAD + 1);
    }

    #[test]
    fn text_from_the_other_computer_is_fit_to_print_and_at_most_500_characters() {
        assert_eq!(shown(""), "");
        assert_eq!(shown("a\tb\u{1b}[31m\u{202e}c\u{9b}\u{7}"), "a b[31mc");
        assert_eq!(shown(r"\\srv\share\new: C:\table"), r"\\srv\share\new: C:\table");
        for c in ["x", "\u{e9}", "\u{1f980}"] {
            assert_eq!(shown(&c.repeat(500)), c.repeat(500));
            assert_eq!(shown(&c.repeat(501)), c.repeat(500));
        }
        assert_eq!(shown(&format!("{}{}", "\u{200b}".repeat(600), "x".repeat(500))), "x".repeat(500));
    }

    #[test]
    fn the_last_line_is_the_last_one_with_text() {
        assert_eq!(last_line(b""), "");
        assert_eq!(last_line(b"\r\n \n"), "");
        assert_eq!(last_line(b"first\r\n h0x-core\t1.0 \x1b[0m\r\n\n"), "h0x-core 1.0 [0m");
        assert_eq!(last_line(b"ok \xff"), "ok \u{fffd}");
    }

    #[test]
    fn a_line_break_in_a_message_never_joins_two_words() {
        let text = shown("first line\nsecond line");
        assert!(text == "first line\nsecond line" || text == "first line second line", "{text:?}");
    }
}
