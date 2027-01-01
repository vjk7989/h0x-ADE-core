//! "Access from anywhere": a Cloudflare quick tunnel to the web panel.
//!
//! The panel runs `cloudflared tunnel --url http://<panel> --no-autoupdate
//! --protocol http2` as a child, reads its `https://<name>.trycloudflare.com`
//! address from its log, and answers that Host (and only an https Origin of
//! it) while the tunnel is up. The tunnel stops when its time is up, when the
//! bridge is locked, on `h0x-core bridge tunnel off`, and with the panel;
//! dropping a [`Tunnel`] kills cloudflared on every OS. A cloudflared that ends
//! by itself is started again.
//!
//! `bridge tunnel on|off` talks to a running panel through two files in the
//! bridge folder (0700, this user only): `tunnel.request`, which the panel
//! takes within a second, and `tunnel.json`, the panel's answer: the tunnel
//! while one is up, or why there is none.

use super::super::Bridge;
use super::{http, sha};
use crate::rpc::RpcError;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::AsyncBufReadExt;
use tokio::time::Instant;

/// How long a tunnel stays up when no `--for` is given.
pub const MINUTES: u64 = 60;
/// The longest `--for`: a day.
pub const MAX_MINUTES: u64 = 24 * 60;
/// cloudflared must print its address within this.
const URL_WAIT: Duration = Duration::from_secs(45);
/// A running panel takes a request within this.
const TAKEN_WAIT: Duration = Duration::from_secs(3);
/// A request older than this (or this far ahead) is ignored.
const REQUEST_TTL_MS: u64 = 10_000;
/// A tunnel that stayed up this long starts the waits between restarts over.
pub(super) const STAYED: Duration = Duration::from_secs(60);
/// What `pair --link` answers on a local panel while its tunnel starts.
pub const STARTING: (&str, &str) = ("starting", "The tunnel is still starting.");
const LOCKED: &str = "remote control is locked; `h0x-core bridge unlock` here first";
const LOCK_ENDS: &str = "remote control is locked";
/// `pair --link` after a lock ended the tunnel; by then the lock may be lifted.
const STOPPED_BY_LOCK: &str = "The tunnel is not running: a lock stopped it. Unlock if needed, then start it again. \
                               (`h0x-core bridge tunnel on`)";
const REQUEST: &str = "tunnel.request";
const STATUS: &str = "tunnel.json";

/// The cloudflared downloaded when none is on PATH, and the SHA-256 of each
/// release asset. To move to a newer release: pick one at
/// github.com/cloudflare/cloudflared/releases, run
/// `gh api repos/cloudflare/cloudflared/releases/tags/<version> --jq '.assets[] | [.name, .digest] | @tsv'`,
/// and copy each asset's digest here. Use GitHub's digest (of the file it
/// serves): the darwin lines in the release notes have not always matched it.
const VERSION: &str = "2026.10.7";
const RELEASES: &str = "https://github.com/cloudflare/cloudflared/releases/download";
/// (`std::env::consts::OS`, `ARCH`, asset, SHA-256).
const ASSETS: [(&str, &str, &str, &str); 5] = [
    (
        "windows",
        "x86_64",
        "cloudflared-windows-amd64.exe",
        "2493dbc168923bb3e59e5e7716f71deced92992eea9acd6e9d74f84ac7751343",
    ),
    ("linux", "x86_64", "cloudflared-linux-amd64", "1f99fb518b83dec2ba8d870a7cc991d82a77e6196295a3d2754ba17ab9f91872"),
    ("linux", "aarch64", "cloudflared-linux-arm64", "3df43aedc9ff291d1735b5cb576cb97e0b157488796db2e32b28aecabb445775"),
    (
        "macos",
        "x86_64",
        "cloudflared-darwin-amd64.tgz",
        "02f3edfd87684dd5b705607688e4eb4b323f6e777b81e7b3a85af556aa356848",
    ),
    (
        "macos",
        "aarch64",
        "cloudflared-darwin-arm64.tgz",
        "3586ccf397e98e5f437e60e7c307ca6ac463e110580503af8bb8e6f9ebf831bd",
    ),
];

/// The tunnel's host while one is up. One panel per process.
static HOST: Mutex<Option<String>> = Mutex::new(None);

fn failed(why: impl std::fmt::Display) -> RpcError {
    RpcError::new("bridge", why.to_string(), "see docs/bridge.md, Access from anywhere")
}

/// The host of a quick-tunnel address: `https://<one label>.trycloudflare.com`,
/// with at most a trailing `/`. Anything else (http, another domain, a
/// deeper name, a port, a path, user info) is not one.
pub fn host_of(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let host = rest.strip_suffix('/').unwrap_or(rest);
    let label = host.strip_suffix(".trycloudflare.com")?;
    let ok = (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    ok.then_some(host)
}

/// `line` without terminal colour sequences (`ESC [ ... letter`).
fn plain(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The tunnel host in one line of cloudflared's log, if it has one. Only
/// the banner box counts (`INF |  https://<name>.trycloudflare.com  |`): a
/// line without its `|` borders, or at ERR, WRN or FTL level, is never
/// trusted, because those quote URLs from elsewhere.
pub fn host_in(line: &str) -> Option<&str> {
    let alert = plain(line).split_whitespace().any(|word| matches!(word, "ERR" | "WRN" | "FTL"));
    if alert || !line.contains('|') {
        return None;
    }
    line.split(|c: char| c.is_whitespace() || c == '|').find_map(host_of)
}

/// Whether a request came through the tunnel: its Host is the tunnel's.
/// Then an Origin, when sent, must be the tunnel's https page (Err 403), and
/// the panel's other rules apply. Ok(false): not the tunnel's; the panel
/// checks it against its own address.
pub fn through(req: &http::Request, tunnel: Option<&str>) -> Result<bool, u16> {
    let Some(host) = tunnel.filter(|t| req.header("host").is_some_and(|h| h.eq_ignore_ascii_case(t))) else {
        return Ok(false);
    };
    if let Some(origin) = req.header("origin")
        && !origin.strip_prefix("https://").is_some_and(|o| o.eq_ignore_ascii_case(host))
    {
        return Err(403);
    }
    let headers = req.headers.iter().filter(|(name, _)| name != "origin").cloned().collect();
    let rest = http::Request { method: req.method.clone(), path: req.path.clone(), headers };
    http::allowed(&rest, &[host.to_string()]).map(|()| true)
}

/// Who is on the other end of a request: behind our tunnel the visitor's
/// address from Cloudflare's `CF-Connecting-IP` (cloudflared connects from this
/// machine, so the header is only believed from a loopback peer on a request
/// that came through the tunnel). Behind `--via` (the request's `Host` is the vps's
/// `public` host, and the ssh reverse forward connects from loopback) the visitor is the
/// last hop of the proxy's `X-Forwarded-For`, else its `X-Real-IP`. Anywhere else, without
/// those headers, or when the two name different addresses ([`unverified`]), the socket's own
/// `peer`.
pub fn client(req: &http::Request, peer: Option<IpAddr>, via_tunnel: bool, public: Option<&str>) -> Option<IpAddr> {
    if via_tunnel && peer.is_some_and(loopback) {
        let seen = req.header("cf-connecting-ip").and_then(|v| v.parse::<IpAddr>().ok());
        return seen.or(peer);
    }
    match named(req, peer, via_tunnel, public) {
        Some(names) if !differ(names) => names.0.or(names.1).or(peer),
        _ => peer,
    }
}

/// Whether the proxy's two headers name different visitors: then [`client`] is the socket's
/// address, and it does not say that the visitor is on this machine or a private network.
pub fn unverified(req: &http::Request, peer: Option<IpAddr>, via_tunnel: bool, public: Option<&str>) -> bool {
    named(req, peer, via_tunnel, public).is_some_and(differ)
}

/// The addresses in the proxy's `X-Forwarded-For` (last hop) and `X-Real-IP`.
type Names = (Option<IpAddr>, Option<IpAddr>);

fn differ((forwarded, real): Names) -> bool {
    forwarded.zip(real).is_some_and(|(a, b)| a.to_canonical() != b.to_canonical())
}

/// The proxy's headers, on a request where they count: behind `--via`, from loopback, for
/// the public host.
fn named(req: &http::Request, peer: Option<IpAddr>, via_tunnel: bool, public: Option<&str>) -> Option<Names> {
    if via_tunnel || !peer.is_some_and(loopback) {
        return None;
    }
    // The public host, with or without its scheme's default port.
    let ours = |h: &str| {
        let bare = h.strip_suffix(":443").or_else(|| h.strip_suffix(":80")).unwrap_or(h);
        public.is_some_and(|host| bare.eq_ignore_ascii_case(host))
    };
    req.header("host").filter(|h| ours(h)).map(|_| {
        let hop = |v: &str| v.rsplit(',').next().and_then(|last| last.trim().parse::<IpAddr>().ok());
        let forwarded = req.headers.iter().rev().find(|(n, _)| n == "x-forwarded-for").and_then(|(_, v)| hop(v));
        let real = req.headers.iter().rev().find(|(n, _)| n == "x-real-ip");
        (forwarded, real.and_then(|(_, v)| v.trim().parse::<IpAddr>().ok()))
    })
}

/// Loopback, in either family, including `::ffff:127.0.0.1` (a dual-stack socket).
pub fn loopback(ip: IpAddr) -> bool {
    ip.is_loopback() || matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()))
}

/// The host the panel answers through the tunnel, while one is up.
pub fn host() -> Option<String> {
    HOST.lock().unwrap().clone()
}

fn forget(host: &str) {
    let mut current = HOST.lock().unwrap();
    if current.as_deref() == Some(host) {
        *current = None;
    }
}

/// When a tunnel that starts at `now_ms` for `minutes` stops.
pub fn until(now_ms: u64, minutes: u64) -> u64 {
    now_ms.saturating_add(minutes.saturating_mul(60_000))
}

/// Why a tunnel must stop now, if it must: cloudflared ended, the bridge is
/// locked, or its time is up.
pub fn must_stop(now_ms: u64, until_ms: u64, locked: bool, exited: bool) -> Option<&'static str> {
    if exited {
        Some("cloudflared ended")
    } else if locked {
        Some(LOCK_ENDS)
    } else if now_ms >= until_ms {
        Some("its time is up")
    } else {
        None
    }
}

/// A running cloudflared. Dropping it ends the process (on Windows too) and
/// takes its host off the allow-list.
pub struct Tunnel {
    pub host: String,
    child: tokio::process::Child,
    /// Ends cloudflared with this process, as for `tailscale serve`.
    #[cfg(windows)]
    _job: Option<std::os::windows::io::OwnedHandle>,
}

impl Tunnel {
    /// Starts `program` as a quick tunnel to `origin` (`ip:port`) and waits
    /// for its address. `locked` is asked every second meanwhile and once
    /// more when the address arrives: a lock kills cloudflared and nothing is
    /// listed.
    pub async fn start(program: &Path, origin: &str, locked: &dyn Fn() -> bool) -> Result<Tunnel, String> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(["tunnel", "--url", &format!("http://{origin}"), "--no-autoupdate", "--protocol", "http2"]);
        let mut child = tokio::process::Command::from(super::tailscale::end_with_us(cmd))
            .stdin(super::tailscale::held_stdin())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", program.display()))?;
        #[cfg(windows)]
        let _job = child.raw_handle().and_then(super::tailscale::kill_on_close);
        let mut lines = tokio::io::BufReader::new(child.stderr.take().expect("piped")).lines();
        let mut saw_lock = false;
        let found = tokio::time::timeout(URL_WAIT, async {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    line = lines.next_line() => match line {
                        Ok(Some(line)) => {
                            if let Some(host) = host_in(&line) {
                                return Some(host.to_string());
                            }
                        }
                        _ => return None,
                    },
                    _ = tick.tick() => {
                        if locked() {
                            saw_lock = true;
                            return None;
                        }
                    }
                }
            }
        })
        .await;
        if saw_lock || locked() {
            let _ = child.kill().await;
            return Err(LOCKED.into());
        }
        let Ok(Some(host)) = found else {
            let _ = child.kill().await;
            return Err("cloudflared gave no tunnel address; check your connection and try again".into());
        };
        // Keep reading, so cloudflared never blocks on a full pipe.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        *HOST.lock().unwrap() = Some(host.clone());
        Ok(Tunnel {
            host,
            child,
            #[cfg(windows)]
            _job,
        })
    }

    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// Off the allow-list, then cloudflared killed and waited for.
    pub async fn stop(mut self) {
        forget(&self.host);
        let _ = self.child.kill().await;
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        forget(&self.host);
    }
}

/// The pinned asset and its SHA-256 for an OS and architecture.
pub fn asset(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    ASSETS.iter().find(|(o, a, _, _)| *o == os && *a == arch).map(|(_, _, name, sum)| (*name, *sum))
}

fn exe_name() -> String {
    format!("cloudflared{}", std::env::consts::EXE_SUFFIX)
}

/// Where a downloaded cloudflared goes: beside h0x-core.
pub fn install_dir() -> Result<PathBuf, RpcError> {
    let exe = std::env::current_exe().and_then(|e| e.canonicalize()).map_err(failed)?;
    Ok(exe.parent().map(Path::to_path_buf).unwrap_or_default())
}

/// The cloudflared to run: the first on `path` (a PATH value), else one
/// downloaded into `install`.
pub fn find(path: Option<&std::ffi::OsStr>, install: &Path) -> Option<PathBuf> {
    let name = exe_name();
    // Absolute entries only: an empty or relative one would run whatever sits
    // in the current folder.
    let on_path = path.into_iter().flat_map(std::env::split_paths).filter(|dir| dir.is_absolute());
    let on_path = on_path.map(|dir| dir.join(&name));
    on_path.chain([install.join(&name)]).find(|p| p.is_file())
}

/// Refuses a cloudflared sitting in `install` unless its bytes still hash to
/// `pinned` (the asset name and SHA-256 for this machine), checked before every
/// start: whoever can write that folder could swap it after the download. One
/// found elsewhere (on PATH) is the user's own and is left alone. A `.tgz`
/// asset is pinned as the archive, so the unpacked program has no hash to check.
pub fn trusted(program: &Path, install: &Path, pinned: Option<(&str, &str)>) -> Result<(), String> {
    // Same folder by what is on disk, not by spelling: case, `..`, 8.3 names, symlinks.
    let folder = |p: &Path| std::fs::canonicalize(p).ok();
    let inside = match (program.parent().and_then(folder), folder(install)) {
        (Some(a), Some(b)) => a == b,
        _ => program.parent() == Some(install),
    };
    if !inside {
        return Ok(());
    }
    let Some((asset, sum)) = pinned else {
        return Err(format!(
            "refusing {}: there is no pinned cloudflared for this machine to check it against; put cloudflared on PATH",
            program.display()
        ));
    };
    if asset.ends_with(".tgz") {
        return Ok(());
    }
    let bytes = std::fs::read(program).map_err(|e| format!("{}: {e}", program.display()))?;
    let got = sha::hex(&sha::sha256(&bytes));
    if got != sum {
        return Err(format!(
            "refusing {}: its SHA-256 is {got}, not the pinned {sum}; delete it and run `h0x-core bridge tunnel on` to download it again",
            program.display()
        ));
    }
    Ok(())
}

/// Deletes a file when dropped (a download, whatever became of it).
struct Delete<'a>(&'a Path);

impl Drop for Delete<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

/// Moves a downloaded `asset` (at `file`) into `dir` as cloudflared, only if
/// its SHA-256 is `sum`. A mismatch deletes the download and installs nothing.
pub fn install(file: &Path, asset: &str, sum: &str, dir: &Path) -> Result<PathBuf, String> {
    let _gone = Delete(file);
    let bytes = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let got = sha::hex(&sha::sha256(&bytes));
    if got != sum {
        return Err(format!("refusing {asset}: its SHA-256 is {got}, not the pinned {sum}"));
    }
    let dest = dir.join(exe_name());
    let placed = if asset.ends_with(".tgz") {
        let ok = Command::new("tar").arg("-xzf").arg(file).arg("-C").arg(dir).arg("cloudflared").status();
        ok.map_err(|e| e.to_string()).and_then(|s| s.success().then_some(()).ok_or(format!("cannot unpack {asset}")))
    } else {
        std::fs::rename(file, &dest).map_err(|e| e.to_string()).and_then(|()| {
            // Unix only (no suffix there): a downloaded file is not executable yet.
            if std::env::consts::EXE_SUFFIX.is_empty() {
                let ok = Command::new("chmod").arg("755").arg(&dest).status().is_ok_and(|s| s.success());
                return ok.then_some(()).ok_or(format!("cannot make {} executable", dest.display()));
            }
            Ok(())
        })
    };
    placed.map(|()| dest)
}

/// Downloads the pinned cloudflared for this machine into `dir` (system
/// curl, https only) and installs it if its SHA-256 matches.
pub fn download(dir: &Path) -> Result<PathBuf, RpcError> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let Some((asset, sum)) = asset(os, arch) else {
        return Err(failed(format!("no pinned cloudflared for {os}/{arch}; install cloudflared yourself (on PATH)")));
    };
    let url = format!("{RELEASES}/{VERSION}/{asset}");
    let name = format!("{asset}.part");
    let part = dir.join(&name);
    // Named relative to its folder: a Windows curl may read its arguments in the
    // ANSI code page, which cannot spell every user name.
    let ok = Command::new("curl")
        .current_dir(dir)
        .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--retry", "2", "--connect-timeout", "10"])
        .arg("-o")
        .arg(&name)
        .arg(&url)
        .status();
    if !ok.is_ok_and(|s| s.success()) {
        let _ = std::fs::remove_file(&part);
        return Err(failed(format!("cannot download {url}")));
    }
    install(&part, asset, sum, dir).map_err(failed)
}

/// What the user is asked before a download.
pub fn download_question(dir: &Path) -> String {
    format!(
        "cloudflared is not on PATH. Download cloudflared {VERSION} from github.com/cloudflare/cloudflared (30-60 MB, SHA-256 checked) into {}? [y/N] ",
        dir.display()
    )
}

/// What a tunnel's start prints: its address, how long it stays, the
/// warning, and a pairing link (with its QR code) when there is one.
fn announce(status: &Value) -> String {
    let mut out = format!(
        "tunnel: {} for {} minutes (`h0x-core bridge tunnel off` stops it)\nwarning: {}",
        status["url"].as_str().unwrap_or_default(),
        status["minutes"],
        super::integrity_warning(false, true, false).unwrap_or_default(),
    );
    if let Some(link) = status["pair"].as_str() {
        out.push_str(&format!("\npair a device within 5 minutes (once): {link}\n{}", super::qr(link)));
    }
    out
}

/// A request from `bridge tunnel on|off`, taken: Some(Some(minutes)) on,
/// Some(None) off. A request that is unreadable, older than 10 seconds (or
/// that far ahead), or asks for minutes outside 1..=1440 is dropped, and
/// said so when it was readable.
fn take(bridge: &Bridge, now_ms: u64) -> Option<Option<u64>> {
    let path = bridge.dir.join(REQUEST);
    let bytes = std::fs::read(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let request: Value = serde_json::from_slice(&bytes).ok()?;
    if request["at_ms"].as_u64().is_none_or(|at| now_ms.abs_diff(at) > REQUEST_TTL_MS) {
        eprintln!("tunnel: ignoring a stale or undated request");
        return None;
    }
    match request.get("minutes") {
        Some(Value::Null) => Some(None),
        Some(m) if m.as_u64().is_some_and(|m| (1..=MAX_MINUTES).contains(&m)) => Some(m.as_u64()),
        _ => {
            eprintln!("tunnel: ignoring a request for {} minutes (1 to {MAX_MINUTES})", request["minutes"]);
            None
        }
    }
}

/// A line of the panel's human output: on stdout, or on stderr when stdout carries JSON.
fn say(json: bool, text: &str) {
    if json {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

/// `bridge web --json`'s one line, once the first tunnel start has an answer
/// (`status`: its address, or why there is none). `ready`: the panel's url, `via` and warning.
fn ready_once(ready: &mut Option<Ready>, status: &Value) {
    if let Some((url, via, warning, mode)) = ready.take() {
        let tunnel = status["url"].as_str();
        let mut line = super::ready_line(
            &url,
            status["pair"].as_str(),
            tunnel,
            via.as_deref(),
            warning.as_deref(),
            if tunnel.is_some() { "tunnel" } else { mode },
        );
        if let Some(why) = status["error"].as_str() {
            line["tunnel_error"] = why.into();
        }
        if let Some(ends) = status.get("expires_ms") {
            line["expires_ms"] = ends.clone();
        }
        super::emit(&line);
    }
}

/// What `bridge web --json` prints once reachable: the panel's url, `via`, warning.
pub type Ready = (String, Option<String>, Option<String>, &'static str);

/// A started tunnel: the pairing link through it, the answer for `bridge
/// tunnel on`, and the panel's own printout.
fn opened(bridge: &Bridge, host: &str, minutes: u64, until_ms: u64, now: u64, json: bool) -> Value {
    let key = super::server_key(bridge);
    let code = bridge.pair("web", now).ok().zip(key.ok());
    let mut status = json!({"url": format!("https://{host}/"), "minutes": minutes, "until_ms": until_ms, "pair": null});
    if let Some(((code, expires_ms), key)) = code {
        status["pair"] = super::pair_link(&format!("https://{host}"), &code, &key).into();
        status["expires_ms"] = expires_ms.into();
    }
    let _ = bridge.write_private(STATUS, status.to_string().as_bytes());
    say(json, &announce(&status));
    status
}

/// What [`open`] gives; on failure why, and whether another try may work.
type Started = Result<Tunnel, (String, bool)>;
/// A start in progress.
type Start<'a> = std::pin::Pin<Box<dyn Future<Output = Started> + 'a>>;

/// Locked now, or since the counter read `locks`: a lock is final even when lifted before anyone looked.
fn locked_since(bridge: &Bridge, locks: u64) -> bool {
    bridge.locked().unwrap_or(true) || !bridge.locks().is_ok_and(|now| now == locks)
}

/// Waits `wait`, then starts the cloudflared found here.
async fn open(bridge: &Bridge, origin: &str, wait: Duration, locks: u64) -> Started {
    tokio::time::sleep(wait).await;
    let found = install_dir()
        .ok()
        .and_then(|dir| find(std::env::var_os("PATH").as_deref(), &dir).map(|program| (program, dir)));
    let Some((program, dir)) = found else {
        return Err(("no cloudflared; `h0x-core bridge tunnel on` downloads it".into(), false));
    };
    trusted(&program, &dir, asset(std::env::consts::OS, std::env::consts::ARCH)).map_err(|why| (why, false))?;
    Tunnel::start(&program, origin, &|| locked_since(bridge, locks)).await.map_err(|why| (why, true))
}

/// Writes the answer `bridge tunnel on` waits for when there is no tunnel.
fn answer(bridge: &Bridge, why: &str) -> Value {
    let status = json!({"error": why});
    let _ = bridge.write_private(STATUS, status.to_string().as_bytes());
    status
}

/// The panel is without a tunnel; `no_link`: why `pair --link` must not hand out its local address.
fn down(bridge: &Bridge, fallback: Option<&(String, String)>, origin: &str, no_link: Option<(&str, &str)>) {
    match (fallback, no_link) {
        (Some((base, mode)), Some(_)) => super::record(bridge, base, origin, mode, no_link),
        _ => super::unrecord_tunnel(bridge, fallback, origin),
    }
}

fn not_running(why: &str) -> String {
    if why == LOCKED || why == LOCK_ENDS {
        return STOPPED_BY_LOCK.into();
    }
    format!("The tunnel is not running: {why}")
}

/// The tunnel side of a running panel at `origin` (`ip:port`): opens one
/// now when `first` says for how long, then each second takes `bridge
/// tunnel on|off` requests and stops the tunnel when [`must_stop`] says so.
/// A start that fails, or a cloudflared that ends, is tried again until the time is up.
/// The tunnel ends with this future.
pub async fn manage(bridge: Bridge, origin: String, first: Option<u64>, json: bool, mut ready: Option<Ready>) {
    // Whatever was asked before this panel started is nobody's request now.
    let _ = std::fs::remove_file(bridge.dir.join(STATUS));
    let _ = std::fs::remove_file(bridge.dir.join(REQUEST));
    // Where the panel is reachable without a tunnel, to go back to when it ends.
    let fallback = super::recorded(&bridge);
    // Started for the tunnel: without it no local link is handed out.
    let keeps = first.is_some();
    // The running tunnel and since when; else the start that is waiting or in progress.
    let mut up: Option<(Tunnel, Instant)> = None;
    let mut starting: Option<Start> = None;
    // Above 0 once cloudflared ended by itself: how often in a row, for the wait.
    let mut endings = 0;
    let mut until_ms = 0u64;
    // The lock counter when the tunnel was last asked for.
    let mut locks = 0u64;
    let mut pending = first.map(Some);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        // The start runs beside the requests and the lock, never in their way.
        let started = tokio::select! {
            _ = tick.tick() => None,
            started = async {
                match starting.as_mut() {
                    Some(start) => start.await,
                    None => std::future::pending().await,
                }
            } => Some(started),
        };
        let now = crate::runtime::now_ms();
        if let Some(started) = started {
            starting = None;
            match started {
                Ok(tunnel) => {
                    let minutes = until_ms.saturating_sub(now).div_ceil(60_000);
                    let status = opened(&bridge, &tunnel.host, minutes, until_ms, now, json);
                    super::record_panel(&bridge, &format!("https://{}", tunnel.host), &origin, "tunnel");
                    ready_once(&mut ready, &status);
                    up = Some((tunnel, Instant::now()));
                }
                Err((why, again)) => {
                    eprintln!("tunnel: {why}");
                    // A lock is final, whether it stopped this start or came just after it failed.
                    let again = again && why != LOCKED && !locked_since(&bridge, locks);
                    let said = if again { format!("{why}. The panel keeps trying.") } else { why.clone() };
                    let status = answer(&bridge, &said);
                    if again {
                        let refusal = format!("{}. Trying again.", not_running(&why));
                        down(&bridge, fallback.as_ref(), &origin, Some(("tunnel", &refusal)));
                        endings += 1;
                        let wait = super::super::telegram::backoff(endings);
                        starting = Some(Box::pin(open(&bridge, &origin, wait, locks)));
                    } else {
                        endings = 0;
                        down(
                            &bridge,
                            fallback.as_ref(),
                            &origin,
                            keeps.then_some(("tunnel", not_running(&why).as_str())),
                        );
                    }
                    ready_once(&mut ready, &status);
                }
            }
        }
        // A lock or the time limit ends it for good, whether it is up, starting or waiting.
        if (up.is_some() || starting.is_some())
            && let Some(why) = must_stop(now, until_ms, locked_since(&bridge, locks), false)
        {
            if let Some((tunnel, _)) = up.take() {
                tunnel.stop().await;
            }
            if starting.take().is_some() {
                ready_once(&mut ready, &answer(&bridge, why));
            } else {
                let _ = std::fs::remove_file(bridge.dir.join(STATUS));
            }
            endings = 0;
            down(&bridge, fallback.as_ref(), &origin, keeps.then_some(("tunnel", not_running(why).as_str())));
            say(json, &format!("tunnel stopped: {why}"));
        } else if up.as_mut().is_some_and(|(tunnel, _)| tunnel.exited())
            && let Some((tunnel, since)) = up.take()
        {
            endings = if since.elapsed() >= STAYED { 1 } else { endings + 1 };
            let wait = super::super::telegram::backoff(endings);
            tunnel.stop().await;
            let _ = std::fs::remove_file(bridge.dir.join(STATUS));
            down(&bridge, fallback.as_ref(), &origin, Some(STARTING));
            starting = Some(Box::pin(open(&bridge, &origin, wait, locks)));
            say(json, &format!("tunnel: cloudflared ended; starting it again in {} s", wait.as_secs()));
        }
        match pending.take().or_else(|| take(&bridge, now)) {
            Some(Some(minutes)) => {
                let asked_at = bridge.locks().unwrap_or(u64::MAX);
                if locked_since(&bridge, asked_at) {
                    eprintln!("tunnel: {LOCKED}");
                    let status = answer(&bridge, LOCKED);
                    down(
                        &bridge,
                        fallback.as_ref(),
                        &origin,
                        keeps.then_some(("tunnel", not_running(LOCKED).as_str())),
                    );
                    ready_once(&mut ready, &status);
                } else {
                    until_ms = until(now, minutes);
                    locks = asked_at;
                    if let Some((tunnel, _)) = &up {
                        opened(&bridge, &tunnel.host, minutes, until_ms, now, json);
                        super::record_panel(&bridge, &format!("https://{}", tunnel.host), &origin, "tunnel");
                    } else if starting.is_none() || endings > 0 {
                        // Asked for now: not after the rest of a wait.
                        if starting.is_none() {
                            down(&bridge, fallback.as_ref(), &origin, Some(STARTING));
                        }
                        starting = Some(Box::pin(open(&bridge, &origin, Duration::ZERO, locks)));
                    }
                }
            }
            Some(None) => {
                let (was_up, was_starting) = (up.take(), starting.take().is_some());
                if was_up.is_some() || was_starting {
                    say(json, "tunnel stopped: turned off");
                }
                if let Some((tunnel, _)) = was_up {
                    tunnel.stop().await;
                }
                if was_starting {
                    ready_once(&mut ready, &answer(&bridge, "the tunnel was turned off"));
                } else {
                    let _ = std::fs::remove_file(bridge.dir.join(STATUS));
                }
                endings = 0;
                super::unrecord_tunnel(&bridge, fallback.as_ref(), &origin);
            }
            None => {}
        }
    }
}

/// `h0x-core bridge tunnel on|off`: asks the running panel and waits for its
/// answer. `minutes`: Some to turn it on (the answer and its printout), None
/// to turn it off.
pub fn ask(bridge: &Bridge, minutes: Option<u64>) -> Result<(Value, String), RpcError> {
    let (request, status) = (bridge.dir.join(REQUEST), bridge.dir.join(STATUS));
    let _ = std::fs::remove_file(&status);
    bridge.write_private(
        REQUEST,
        json!({"minutes": minutes, "at_ms": crate::runtime::now_ms()}).to_string().as_bytes(),
    )?;
    let started = std::time::Instant::now();
    while request.exists() {
        if started.elapsed() > TAKEN_WAIT {
            let _ = std::fs::remove_file(&request);
            return Err(RpcError::new(
                "bridge",
                "no web panel is running here",
                "start one with `h0x-core bridge web --tunnel`",
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if minutes.is_none() {
        return Ok((json!({"tunnel": false}), "tunnel off".into()));
    }
    while started.elapsed() < URL_WAIT + TAKEN_WAIT * 2 {
        if let Some(answer) = std::fs::read(&status).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            if let Some(why) = answer["error"].as_str() {
                return Err(failed(why));
            }
            return Ok((answer.clone(), announce(&answer)));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(failed("the panel did not report a tunnel in time; see its output"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "2026-11-06T10:00:01Z INF Requesting new quick Tunnel on trycloudflare.com...\n\
        2026-11-06T10:00:03Z INF +--------------------------------------------------------------------------------------------+\n\
        2026-11-06T10:00:03Z INF |  Your quick Tunnel has been created! Visit it at (it may take some time to be reachable):  |\n\
        2026-11-06T10:00:03Z INF |  https://brave-otter-sample-words.trycloudflare.com                                        |\n\
        2026-11-06T10:00:03Z INF +--------------------------------------------------------------------------------------------+\n\
        2026-11-06T10:00:04Z INF Registered tunnel connection connIndex=0 location=fra08 protocol=http2";

    #[test]
    fn the_tunnel_address_is_found_in_cloudflareds_log() {
        let found: Vec<_> = LOG.lines().filter_map(host_in).collect();
        assert_eq!(found, ["brave-otter-sample-words.trycloudflare.com"]);
        assert_eq!(host_in("see https://developers.cloudflare.com/cloudflare-one/ for help"), None);
        assert_eq!(host_in(""), None);
    }

    #[test]
    fn only_a_real_quick_tunnel_address_counts() {
        assert_eq!(host_of("https://abc-1.trycloudflare.com"), Some("abc-1.trycloudflare.com"));
        assert_eq!(host_of("https://abc-1.trycloudflare.com/"), Some("abc-1.trycloudflare.com"));
        for bad in [
            "https://x.trycloudflare.com.evil.com",
            "http://x.trycloudflare.com",
            "https://a.b.trycloudflare.com",
            "https://user@x.trycloudflare.com",
            "https://evil.com@x.trycloudflare.com",
            "https://x.trycloudflare.com@evil.com",
            "https://x.trycloudflare.com:8443",
            "https://x.trycloudflare.com/path",
            "https://x.trycloudflare.com?q",
            "https://.trycloudflare.com",
            "https://trycloudflare.com",
            "https://-x.trycloudflare.com",
            "https://X.trycloudflare.com",
            "https://x.TRYCLOUDFLARE.com",
            "HTTPS://x.trycloudflare.com",
            "https://x_y.trycloudflare.com",
            "https://xtrycloudflare.com",
            "https://x.trycloudflare.com\\@evil.com",
            &format!("https://{}.trycloudflare.com", "a".repeat(64)),
            "",
        ] {
            assert_eq!(host_of(bad), None, "{bad:?}");
        }
        assert!(host_of(&format!("https://{}.trycloudflare.com", "a".repeat(63))).is_some(), "63 is the limit");
    }

    fn req(text: &str) -> http::Request {
        http::parse(text.replace('\n', "\r\n").as_bytes()).unwrap()
    }

    #[test]
    fn requests_through_the_tunnel_need_its_host_and_https_origin() {
        let t = Some("abc.trycloudflare.com");
        let through = |text: &str| through(&req(text), t);
        assert_eq!(
            through("GET /ws HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: https://abc.trycloudflare.com"),
            Ok(true)
        );
        assert_eq!(through("GET / HTTP/1.1\nHost: ABC.trycloudflare.com"), Ok(true), "no Origin: an app");
        assert_eq!(through("GET / HTTP/1.1\nHost: 127.0.0.1:8377"), Ok(false), "the panel's own rules then");
        for bad in [
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: http://abc.trycloudflare.com",
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: https://evil.trycloudflare.com",
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: https://abc.trycloudflare.com.evil.com",
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: null",
            "POST / HTTP/1.1\nHost: abc.trycloudflare.com",
        ] {
            assert!(through(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            super::through(&req("GET / HTTP/1.1\nHost: abc.trycloudflare.com"), None),
            Ok(false),
            "no tunnel up"
        );
    }

    #[test]
    fn a_tunnel_stops_when_its_time_is_up_on_lock_and_when_cloudflared_ends() {
        let start = 1_000_000;
        let end = until(start, 60);
        assert_eq!(end, start + 3_600_000);
        assert_eq!(must_stop(start, end, false, false), None);
        assert_eq!(must_stop(end - 1, end, false, false), None, "one millisecond left");
        assert_eq!(must_stop(end, end, false, false), Some("its time is up"));
        assert_eq!(must_stop(start, end, true, false), Some("remote control is locked"));
        assert_eq!(must_stop(start, end, false, true), Some("cloudflared ended"));
        assert_eq!(until(u64::MAX - 5, MAX_MINUTES), u64::MAX, "no overflow");
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("h0x-core-tunnel-{name}-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_cloudflared_on_path_wins_over_the_downloaded_one() {
        let root = scratch("path");
        let (first, second, install) = (root.join("Program Files (x86)"), root.join("tools"), root.join("core bin"));
        for dir in [&first, &second, &install] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(find(Some(&path), &install), None, "none anywhere");
        std::fs::write(install.join(exe_name()), "").unwrap();
        assert_eq!(find(Some(&path), &install), Some(install.join(exe_name())), "the downloaded one");
        assert_eq!(find(None, &install), Some(install.join(exe_name())), "no PATH at all");
        std::fs::write(second.join(exe_name()), "").unwrap();
        assert_eq!(find(Some(&path), &install), Some(second.join(exe_name())), "PATH first");
        std::fs::create_dir(first.join(exe_name())).unwrap();
        assert_eq!(find(Some(&path), &install), Some(second.join(exe_name())), "a folder by that name is not it");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn windows_paths_split_and_pick_the_exe() {
        assert_eq!(asset("windows", "x86_64").unwrap().0, "cloudflared-windows-amd64.exe");
        assert_eq!(asset("windows", "aarch64"), None, "no pinned build: install it yourself");
        if std::env::consts::OS == "windows" {
            let path = std::ffi::OsString::from(r#"C:\Windows\System32;"C:\Program Files (x86)\cloudflared";"#);
            let dirs: Vec<_> = std::env::split_paths(&path).collect();
            assert_eq!(dirs[1], Path::new(r"C:\Program Files (x86)\cloudflared"));
            assert_eq!(exe_name(), "cloudflared.exe");
        }
    }

    #[test]
    fn every_pinned_asset_has_a_sha256() {
        for (os, arch) in [
            ("windows", "x86_64"),
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("macos", "x86_64"),
            ("macos", "aarch64"),
        ] {
            let (name, sum) = asset(os, arch).unwrap();
            assert!(name.starts_with("cloudflared-"), "{name}");
            assert!(sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{sum}");
        }
        assert_eq!(asset("freebsd", "x86_64"), None);
        assert_eq!(asset("", ""), None);
    }

    #[test]
    fn a_download_with_the_wrong_sha256_is_refused_and_deleted() {
        let dir = scratch("sha");
        let part = dir.join("cloudflared-linux-amd64.part");
        std::fs::write(&part, b"not cloudflared").unwrap();
        let (_, pinned) = asset("linux", "x86_64").unwrap();
        let refused = install(&part, "cloudflared-linux-amd64", pinned, &dir).unwrap_err();
        assert!(refused.contains("SHA-256"), "{refused}");
        assert!(!part.exists(), "the download is gone");
        assert!(!dir.join(exe_name()).exists(), "nothing installed");

        std::fs::write(&part, b"").unwrap();
        let empty = sha::hex(&sha::sha256(b""));
        let placed = install(&part, "cloudflared-linux-amd64", &empty, &dir).unwrap();
        assert_eq!(placed, dir.join(exe_name()));
        assert!(placed.is_file() && !part.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A stand-in cloudflared: prints `line` to stderr, then sleeps (or not).
    fn fake(dir: &Path, line: &str, sleep: bool) -> PathBuf {
        if std::env::consts::OS == "windows" {
            let path = dir.join("cloudflared.cmd");
            let wait = if sleep { "ping -n 30 127.0.0.1 >nul\r\n" } else { "" };
            std::fs::write(&path, format!("@echo off\r\necho {} 1>&2\r\n{wait}", line.replace('|', "^|"))).unwrap();
            path
        } else {
            let path = dir.join("cloudflared");
            let wait = if sleep { "exec sleep 30\n" } else { "" };
            std::fs::write(&path, format!("#!/bin/sh\necho '{line}' >&2\n{wait}")).unwrap();
            assert!(Command::new("chmod").arg("755").arg(&path).status().unwrap().success());
            path
        }
    }

    /// One test for everything that starts a (fake) cloudflared: the host
    /// allow-list is one per process, so these must not run side by side.
    #[test]
    fn a_tunnel_lists_its_host_while_up_and_cloudflared_ends_with_it() {
        let dir = scratch("child");
        let at = |name: &str| {
            let sub = dir.join(name);
            std::fs::create_dir_all(&sub).unwrap();
            sub
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let up = fake(&at("up"), "INF |  https://fake-tunnel-words.trycloudflare.com  |", true);
            let mut tunnel = Tunnel::start(&up, "127.0.0.1:9", &|| false).await.unwrap();
            assert_eq!(tunnel.host, "fake-tunnel-words.trycloudflare.com");
            assert_eq!(host().as_deref(), Some("fake-tunnel-words.trycloudflare.com"), "on the allow-list");
            assert!(!tunnel.exited(), "still running");
            tokio::time::timeout(Duration::from_secs(10), tunnel.stop()).await.expect("killed and reaped");
            assert_eq!(host(), None, "off the allow-list");

            let dropped = Tunnel::start(&up, "127.0.0.1:9", &|| false).await.unwrap();
            assert!(host().is_some());
            drop(dropped);
            assert_eq!(host(), None, "dropped: off the allow-list too");

            let quiet = fake(&at("quiet"), "INF |  http://not-https.trycloudflare.com  |", false);
            let err = Tunnel::start(&quiet, "127.0.0.1:9", &|| false).await.err().unwrap();
            assert!(err.contains("no tunnel address"), "{err}");
            assert_eq!(host(), None, "nothing listed for a refused address");

            let missing =
                Tunnel::start(&dir.join("no-such-cloudflared"), "127.0.0.1:9", &|| false).await.err().unwrap();
            assert!(missing.contains("cannot start"), "{missing}");

            let short = fake(&at("short"), "|  https://short-lived.trycloudflare.com  |", false);
            let mut ended = Tunnel::start(&short, "127.0.0.1:9", &|| false).await.unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while !ended.exited() {
                assert!(tokio::time::Instant::now() < deadline, "cloudflared ended but it was not noticed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(must_stop(0, u64::MAX, false, ended.exited()), Some("cloudflared ended"));
        });
        assert_eq!(host(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A request file as `ask` writes it, made at `at` ms.
    fn put_at(bridge: &Bridge, minutes: &str, at: u64) {
        bridge.write_private(REQUEST, format!(r#"{{"minutes": {minutes}, "at_ms": {at}}}"#).as_bytes()).unwrap();
    }

    fn put(bridge: &Bridge, minutes: &str) {
        put_at(bridge, minutes, crate::runtime::now_ms());
    }

    #[test]
    fn requests_are_taken_once_and_bad_ones_dropped() {
        let bridge = crate::bridge::scratch();
        let now = crate::runtime::now_ms();
        assert_eq!(take(&bridge, now), None, "nothing asked");
        put_at(&bridge, "30", now);
        assert_eq!(take(&bridge, now), Some(Some(30)));
        assert_eq!(take(&bridge, now), None, "taken once");
        put_at(&bridge, "null", now);
        assert_eq!(take(&bridge, now), Some(None), "off");
        put_at(&bridge, "1", now);
        assert_eq!(take(&bridge, now), Some(Some(1)), "a minute is the least");
        put_at(&bridge, &MAX_MINUTES.to_string(), now);
        assert_eq!(take(&bridge, now), Some(Some(MAX_MINUTES)), "a day is the most");
        for bad in ["0", "1441", "99999999", "-1", "1.5", r#""30""#, "true", "[]"] {
            put_at(&bridge, bad, now);
            assert_eq!(take(&bridge, now), None, "{bad}: refused, not clamped");
            assert!(!bridge.dir.join(REQUEST).exists(), "{bad}: and not left behind");
        }
        bridge.write_private(REQUEST, format!(r#"{{"at_ms": {now}}}"#).as_bytes()).unwrap();
        assert_eq!(take(&bridge, now), None, "no minutes at all is not an off");
        bridge.write_private(REQUEST, br#"{"minutes": 30}"#).unwrap();
        assert_eq!(take(&bridge, now), None, "undated");
        bridge.write_private(REQUEST, b"garbage").unwrap();
        assert_eq!(take(&bridge, now), None, "unreadable: dropped");
        assert!(!bridge.dir.join(REQUEST).exists());
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    #[test]
    fn an_old_request_is_ignored_and_a_fresh_one_taken() {
        let bridge = crate::bridge::scratch();
        let now = 1_000_000_000;
        for (at, taken) in [
            (now, true),
            (now - REQUEST_TTL_MS, true),
            (now - REQUEST_TTL_MS - 1, false),
            (now + REQUEST_TTL_MS, true),
            (now + REQUEST_TTL_MS + 1, false),
            (0, false),
            (u64::MAX, false),
        ] {
            put_at(&bridge, "30", at);
            assert_eq!(take(&bridge, now).is_some(), taken, "made at {at}, now {now}");
            assert!(!bridge.dir.join(REQUEST).exists(), "gone either way");
        }
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    #[test]
    fn a_request_left_before_the_panel_started_is_never_acted_on() {
        // Locked, so an acted-on request would leave an error in tunnel.json,
        // not start the cloudflared that may be on this machine's PATH.
        let bridge = crate::bridge::scratch();
        bridge.set_locked(true).unwrap();
        put(&bridge, "30");
        let panel = Bridge::at(bridge.dir.clone(), crate::config::BridgeConfig::default());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        runtime.block_on(async {
            let _ =
                tokio::time::timeout(Duration::from_secs(3), manage(panel, "127.0.0.1:9".into(), None, false, None))
                    .await;
        });
        assert!(!bridge.dir.join(REQUEST).exists(), "deleted at start");
        assert!(!bridge.dir.join(STATUS).exists(), "and not answered: nobody asked this panel");
        drop(runtime);
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    #[test]
    fn asking_with_no_panel_running_says_so_and_cleans_up() {
        let bridge = crate::bridge::scratch();
        let err = ask(&bridge, None).unwrap_err();
        assert!(err.message.contains("no web panel"), "{}", err.message);
        assert!(!bridge.dir.join(REQUEST).exists(), "the request is not left behind");
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    #[test]
    fn a_started_tunnel_prints_its_warning_and_a_pairing_link_through_it() {
        let bridge = crate::bridge::scratch();
        let status = opened(&bridge, "abc.trycloudflare.com", 60, 42, 1_000, false);
        assert_eq!(status["url"], "https://abc.trycloudflare.com/");
        let link = status["pair"].as_str().unwrap();
        assert!(link.starts_with("https://abc.trycloudflare.com/#pair=") && link.contains("&fp="), "{link}");
        let text = announce(&status);
        assert!(text.contains("end-to-end encrypted") && text.contains(link) && text.contains("60 minutes"), "{text}");
        let saved: Value = serde_json::from_slice(&std::fs::read(bridge.dir.join(STATUS)).unwrap()).unwrap();
        assert_eq!(saved, status, "what `bridge tunnel on` reads");

        bridge.set_locked(true).unwrap();
        let locked = opened(&bridge, "abc.trycloudflare.com", 60, 42, 1_000, false);
        assert_eq!(locked["pair"], Value::Null, "no pairing while locked");
        assert!(!announce(&locked).contains("#pair="));
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    #[test]
    fn the_tunnel_link_pins_the_same_fingerprint_as_the_lan_link() {
        let bridge = crate::bridge::scratch();
        let status = opened(&bridge, "abc.trycloudflare.com", 60, 42, 1_000, false);
        let link = status["pair"].as_str().unwrap();
        let key = super::super::server_key(&bridge).unwrap();
        assert!(link.ends_with(&format!("&fp={}", key.fp())), "{link}");
        let lan = super::super::pair_link("http://192.168.1.20:8377", "ABCD2345", &key);
        assert_eq!(
            lan.rsplit_once("&fp="),
            link.rsplit_once("&fp=").map(|(_, fp)| ("http://192.168.1.20:8377/#pair=ABCD2345&v=2", fp))
        );
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    #[test]
    fn the_first_valid_address_wins_and_quoted_or_coloured_noise_is_handled() {
        assert_eq!(
            host_in(
                "| https://x_y.trycloudflare.com https://good-one.trycloudflare.com https://second.trycloudflare.com |"
            ),
            Some("good-one.trycloudflare.com"),
            "the first valid one, not the first url"
        );
        let found: Vec<_> = [
            "INF Requesting new quick Tunnel on trycloudflare.com...",
            r#"2026-11-06T10:00:02Z ERR Error unmarshaling QuickTunnel response: error="Post \"https://api.trycloudflare.com/tunnel\": dial tcp: i/o timeout""#,
            "INF |  https://first-words.trycloudflare.com  |",
            "INF |  https://later-words.trycloudflare.com  |",
        ]
        .into_iter()
        .filter_map(host_in)
        .collect();
        assert_eq!(found.first(), Some(&"first-words.trycloudflare.com"), "the quoted api url in an error is not one");
        assert_eq!(
            host_in(
                "\u{1b}[90m2026-11-06T10:00:03Z\u{1b}[0m \u{1b}[32mINF\u{1b}[0m |  https://coloured-words.trycloudflare.com  |"
            ),
            Some("coloured-words.trycloudflare.com"),
            "colour codes around, not touching"
        );
        let tight = host_in("\u{1b}[36mhttps://tight-words.trycloudflare.com\u{1b}[0m");
        assert!(
            matches!(tight, None | Some("tight-words.trycloudflare.com")),
            "never a host with an escape in it: {tight:?}"
        );
        assert_eq!(host_in("|  https://crlf-words.trycloudflare.com  |\r"), Some("crlf-words.trycloudflare.com"));
        assert_eq!(host_in("https://half-a-line.trycloud"), None, "a line cut short is not an address");
    }

    #[test]
    fn labels_at_their_edges_and_look_alikes() {
        assert_eq!(host_of("https://a.trycloudflare.com"), Some("a.trycloudflare.com"), "one character is enough");
        assert_eq!(host_of("https://0-9.trycloudflare.com"), Some("0-9.trycloudflare.com"));
        let longest = format!("a{}a", "-".repeat(61));
        assert_eq!(host_of(&format!("https://{longest}.trycloudflare.com/")).map(str::len), Some(63 + 18));
        for bad in [
            "https://x.trycloudflare.com.",
            "https://x.trycloudflare.com./",
            "https://x.trycloudflare.com//",
            "https://x.trycloudflare.com ",
            "https://x-.trycloudflare.com",
            "https://abC.trycloudflare.com",
            "https://x.Trycloudflare.com",
            "https://\u{430}bc.trycloudflare.com",
            "https://x\u{ff0e}trycloudflare.com",
            "https://x.trycloudflare\u{2024}com",
            "https://x\u{200b}.trycloudflare.com",
            "https://é.trycloudflare.com",
            "https:/x.trycloudflare.com",
            "https://",
        ] {
            assert_eq!(host_of(bad), None, "{bad:?}");
        }
        assert_eq!(
            host_of(&format!("https://{}.trycloudflare.com", "\u{e9}".repeat(31))),
            None,
            "62 bytes but not ascii"
        );
    }

    #[test]
    fn odd_hosts_and_origins_are_not_let_through_the_tunnel() {
        let t = Some("abc.trycloudflare.com");
        let through = |text: &str| through(&req(text), t);
        for not_it in [
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com.",
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com:443",
            "GET / HTTP/1.1\nHost: xabc.trycloudflare.com",
        ] {
            assert_eq!(through(not_it), Ok(false), "not the tunnel's host: the panel's own rules: {not_it:?}");
        }
        for bad in [
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: https://abc.trycloudflare.com/",
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: https://abc.trycloudflare.com:443",
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: abc.trycloudflare.com",
            "GET / HTTP/1.1\nHost: abc.trycloudflare.com\nOrigin: https://",
        ] {
            assert_eq!(through(bad), Err(403), "{bad:?}");
        }
        assert_eq!(
            through("GET /ws HTTP/1.1\nHost: abc.trycloudflare.com\nUpgrade: websocket\nConnection: Upgrade"),
            Ok(true),
            "a tunnelled socket with no Origin (an app) is still the tunnel's"
        );
        assert_eq!(super::through(&req("GET / HTTP/1.1\nHost: abc.trycloudflare.com"), Some("")), Ok(false));
    }

    #[test]
    fn empty_and_quoted_path_entries_still_find_cloudflared() {
        let root = scratch("oddpath");
        let (spaced, install) = (root.join("cloud flared (x86)"), root.join("core bin"));
        std::fs::create_dir_all(&spaced).unwrap();
        std::fs::create_dir_all(&install).unwrap();
        std::fs::write(install.join(exe_name()), "").unwrap();
        let (sep, quote) = if std::env::consts::OS == "windows" { (";", "\"") } else { (":", "") };
        let path = std::ffi::OsString::from(format!("{sep}{sep}{quote}{}{quote}{sep}", spaced.display()));
        assert_eq!(find(Some(&path), &install), Some(install.join(exe_name())), "nothing on PATH yet");
        assert_eq!(find(Some(std::ffi::OsStr::new("")), &install), Some(install.join(exe_name())), "an empty PATH");
        assert_eq!(find(Some(std::ffi::OsStr::new(sep)), &install), Some(install.join(exe_name())), "only a separator");
        std::fs::write(spaced.join(exe_name()), "").unwrap();
        assert_eq!(find(Some(&path), &install), Some(spaced.join(exe_name())), "{path:?}");
        if std::env::consts::OS == "windows" {
            std::fs::remove_file(spaced.join(exe_name())).unwrap();
            std::fs::write(spaced.join("cloudflared"), "").unwrap();
            assert_eq!(find(Some(&path), &install), Some(install.join(exe_name())), "no .exe: not it on Windows");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_partial_or_missing_download_is_refused_and_nothing_is_installed() {
        let dir = scratch("partial");
        let whole = b"#!/bin/sh\necho the whole cloudflared\n";
        let sum = sha::hex(&sha::sha256(whole));
        let part = dir.join("cloudflared-linux-amd64.part");
        std::fs::write(&part, &whole[..whole.len() / 2]).unwrap();
        let refused = install(&part, "cloudflared-linux-amd64", &sum, &dir).unwrap_err();
        assert!(refused.contains("SHA-256"), "{refused}");
        assert!(!part.exists() && !dir.join(exe_name()).exists(), "half a download is deleted, not installed");

        let missing = install(&part, "cloudflared-linux-amd64", &sum, &dir).unwrap_err();
        assert!(missing.contains("cloudflared-linux-amd64.part"), "{missing}");

        let tgz = dir.join("cloudflared-darwin-arm64.tgz.part");
        std::fs::write(&tgz, b"not a tarball").unwrap();
        let (_, pinned) = asset("macos", "aarch64").unwrap();
        assert!(install(&tgz, "cloudflared-darwin-arm64.tgz", pinned, &dir).is_err());
        assert!(!tgz.exists() && !dir.join(exe_name()).exists(), "refused before it is unpacked");

        std::fs::write(&part, whole).unwrap();
        let nowhere = dir.join("no such folder");
        assert!(install(&part, "cloudflared-linux-amd64", &sum, &nowhere).is_err(), "a folder it cannot write to");
        assert!(!nowhere.join(exe_name()).exists());
        assert!(!part.exists(), "the download is gone on every failure");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cloudflared_that_never_prints_an_address_gives_up_after_45_seconds() {
        let dir = scratch("silent");
        // Windows child pipes are read on tokio's blocking pool, which holds a
        // paused clock still: there the fake ends at once (the no-URL path).
        let silent = fake(&dir, "INF Requesting new quick Tunnel on trycloudflare.com...", cfg!(unix));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        let real = std::time::Instant::now();
        let err = runtime.block_on(Tunnel::start(&silent, "127.0.0.1:9", &|| false)).err().unwrap();
        assert!(err.contains("no tunnel address"), "{err}");
        assert!(real.elapsed() < Duration::from_secs(20), "the 45 s wait is the clock's, not cloudflared ending");
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_panel_refuses_a_tunnel_while_locked_and_clears_stale_and_corrupt_files() {
        let bridge = crate::bridge::scratch();
        let panel = || Bridge::at(bridge.dir.clone(), crate::config::BridgeConfig::default());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        // `asked` is written by a client once the panel is running.
        let run = |first: Option<u64>, asked: Option<String>| {
            runtime.block_on(async {
                let client = async {
                    if let Some(asked) = asked {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        bridge.write_private(REQUEST, asked.as_bytes()).unwrap();
                    }
                };
                let panel = tokio::time::timeout(
                    Duration::from_secs(3),
                    manage(panel(), "127.0.0.1:9".into(), first, false, None),
                );
                let _ = tokio::join!(panel, client);
            })
        };
        let asking = |minutes: &str| format!(r#"{{"minutes": {minutes}, "at_ms": {}}}"#, crate::runtime::now_ms());
        let status =
            || std::fs::read(bridge.dir.join(STATUS)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());

        bridge.set_locked(true).unwrap();
        bridge.write_private(STATUS, br#"{"url": "https://stale.trycloudflare.com/"}"#).unwrap();
        run(Some(5), None);
        let refused = status().expect("an answer");
        assert!(refused["error"].as_str().is_some_and(|e| e.contains("locked")), "{refused}");
        assert_eq!(refused["url"], Value::Null, "the stale answer is gone");

        bridge.write_private(STATUS, b"{}").unwrap();
        run(None, Some(asking("30")));
        assert!(!bridge.dir.join(REQUEST).exists(), "taken");
        assert!(
            status().is_some_and(|s| s["error"].as_str().is_some_and(|e| e.contains("locked"))),
            "`on` refused while locked"
        );

        bridge.set_locked(false).unwrap();
        bridge.write_private(STATUS, b"{}").unwrap();
        run(None, Some(asking("null")));
        assert!(!bridge.dir.join(REQUEST).exists() && !bridge.dir.join(STATUS).exists(), "off with no tunnel: quiet");

        run(None, Some("{\"minutes\": 3".into()));
        assert!(!bridge.dir.join(REQUEST).exists(), "corrupt: dropped");
        assert!(!bridge.dir.join(STATUS).exists(), "and nothing started or answered");
        drop(runtime);
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    #[test]
    fn asking_a_locked_panel_for_a_tunnel_fails_and_off_is_answered() {
        let bridge = crate::bridge::scratch();
        bridge.set_locked(true).unwrap();
        let panel = Bridge::at(bridge.dir.clone(), crate::config::BridgeConfig::default());
        let running = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let _ = tokio::time::timeout(
                    Duration::from_secs(8),
                    manage(panel, "127.0.0.1:9".into(), None, false, None),
                )
                .await;
            });
        });
        std::thread::sleep(Duration::from_millis(700));
        let err = ask(&bridge, Some(MAX_MINUTES)).unwrap_err();
        assert!(err.message.contains("locked"), "{}", err.message);
        let (json, human) = ask(&bridge, None).unwrap();
        assert_eq!(json, json!({"tunnel": false}));
        assert_eq!(human, "tunnel off");
        assert!(!bridge.dir.join(REQUEST).exists());
        running.join().unwrap();
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    #[test]
    fn urls_in_error_and_warning_lines_or_outside_the_box_are_never_the_tunnel() {
        let url = "https://evil-words.trycloudflare.com";
        for line in [
            format!("2026-11-06T10:00:02Z ERR Error unmarshaling QuickTunnel response: url=\"{url}\""),
            format!("2026-11-06T10:00:02Z ERR |  {url}  |"),
            format!("2026-11-06T10:00:02Z WRN |  {url}  |"),
            format!("2026-11-06T10:00:02Z FTL |  {url}  |"),
            format!("\u{1b}[31mERR\u{1b}[0m |  {url}  |"),
            format!("2026-11-06T10:00:02Z INF Visit {url} now"),
            format!("2026-11-06T10:00:02Z INF {url}"),
            url.to_string(),
        ] {
            assert_eq!(host_in(&line), None, "{line:?}");
        }
        assert_eq!(host_in(&format!("2026-11-06T10:00:03Z INF |  {url}  |")), Some("evil-words.trycloudflare.com"));
    }

    #[test]
    fn empty_and_relative_path_entries_are_never_searched() {
        let rel = PathBuf::from(format!("tunnel-test-rel-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&rel).unwrap();
        std::fs::write(rel.join(exe_name()), "").unwrap();
        let install = scratch("norel");
        let sep = if std::env::consts::OS == "windows" { ";" } else { ":" };
        for path in [
            format!("{}", rel.display()),
            format!("{sep}{}{sep}", rel.display()),
            format!("./{}", rel.display()),
            String::new(),
            ".".into(),
        ] {
            assert_eq!(find(Some(std::ffi::OsStr::new(&path)), &install), None, "{path:?}");
        }
        let _ = std::fs::remove_dir_all(&rel);
        let _ = std::fs::remove_dir_all(install);
    }

    #[test]
    fn a_lock_during_start_up_kills_cloudflared_and_lists_no_host() {
        let dir = scratch("lockstart");
        let at = |name: &str| {
            let sub = dir.join(name);
            std::fs::create_dir_all(&sub).unwrap();
            sub
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            // Silent so far, then locked: given up on well before the 45 s.
            let slow = fake(&at("slow"), "INF Requesting new quick Tunnel on trycloudflare.com...", true);
            let started = std::time::Instant::now();
            let err = Tunnel::start(&slow, "127.0.0.1:9", &|| true).await.err().unwrap();
            assert!(err.contains("locked"), "{err}");
            assert!(started.elapsed() < Duration::from_secs(20), "not after the 45 s wait");
            assert_eq!(host(), None);

            // Its address arrives at the same time as the lock: still refused.
            let quick = fake(&at("quick"), "INF |  https://too-late.trycloudflare.com  |", true);
            let err = Tunnel::start(&quick, "127.0.0.1:9", &|| true).await.err().unwrap();
            assert!(err.contains("locked"), "{err}");
            assert_eq!(host(), None, "nothing listed");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    const CHILD: &str = "H0X_TEST_TUNNEL_CHILD";

    fn child() -> bool {
        std::env::var_os(CHILD).is_some()
    }

    /// Runs the test `name` again as `exe`, with only `path` on PATH, so that it can never start
    /// the cloudflared of this machine. The JSON lines it printed.
    fn rerun(name: &str, exe: &Path, path: &Path) -> Vec<Value> {
        let out = Command::new(exe)
            .args(["--exact", &format!("bridge::web::tunnel::tests::{name}"), "--test-threads", "1", "--nocapture"])
            .env(CHILD, "1")
            .env("PATH", path)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}\n{}", String::from_utf8_lossy(&out.stderr));
        // libtest leaves its own "test ... " in front of the first one.
        said.lines()
            .filter_map(|line| line.find("{\"").map(|at| serde_json::from_str(&line[at..]).expect(line)))
            .collect()
    }

    /// The tunnel side of a local panel while `user` acts. The clock is paused: waits cost nothing.
    fn beside_panel(first: Option<u64>, user: impl AsyncFnOnce(&Bridge)) {
        let bridge = crate::bridge::scratch();
        super::super::record_panel(&bridge, "http://127.0.0.1:9", "127.0.0.1:9", "local");
        let panel = Bridge::at(bridge.dir.clone(), crate::config::BridgeConfig::default());
        let ready = first.map(|_| ("http://127.0.0.1:9/".to_string(), None, None, "local"));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
        runtime.block_on(async {
            tokio::select! {
                () = manage(panel, "127.0.0.1:9".into(), first, true, ready) => {}
                () = user(&bridge) => {}
            }
        });
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }

    /// The panel's next answer without a tunnel, and the seconds until it came; None in ten minutes.
    async fn answered(bridge: &Bridge) -> Option<(String, u64)> {
        let asked = Instant::now();
        while asked.elapsed() < Duration::from_secs(600) {
            if let Ok(bytes) = std::fs::read(bridge.dir.join(STATUS)) {
                std::fs::remove_file(bridge.dir.join(STATUS)).unwrap();
                let status: Value = serde_json::from_slice(&bytes).unwrap();
                return Some((status["error"].as_str().unwrap().into(), asked.elapsed().as_secs_f64().round() as u64));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        None
    }

    /// Why the recorded panel gives no link: kind and message.
    fn no_link(bridge: &Bridge) -> Option<(String, String)> {
        let saved: Value = serde_json::from_slice(&std::fs::read(bridge.dir.join("bridge-web.json")).unwrap()).unwrap();
        assert_eq!((&saved["base"], &saved["mode"]), (&json!("http://127.0.0.1:9"), &json!("local")), "{saved}");
        let part = |n: usize| saved["no_link"][n].as_str().map(String::from);
        part(0).zip(part(1))
    }

    /// The link's refusal once a lock ended the tunnel: still true after the unlock, and how to go on.
    #[cfg(not(target_os = "macos"))]
    fn ended_by_a_lock(no_link: &Option<(String, String)>) -> bool {
        matches!(no_link, Some((kind, message)) if kind == "tunnel"
            && message.starts_with("The tunnel is not running: ")
            && message.contains("lock")
            && !message.contains("is locked")
            && !message.contains("rying")
            && message.to_lowercase().contains("start it"))
    }

    /// Turns the tunnel on at a panel started without one; not before the panel has dropped old requests.
    async fn turn_on(bridge: &Bridge) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        put(bridge, "60");
    }

    // On macOS cloudflared runs under a shell, whose real time the paused clock does not count.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_failing_start_is_tried_after_1_2_4_up_to_60_s_and_only_the_first_makes_the_ready_line() {
        if !child() {
            let dir = scratch("broken");
            // Found, yet no program: each start fails at once.
            std::fs::write(dir.join(exe_name()), "").unwrap();
            let name = "a_failing_start_is_tried_after_1_2_4_up_to_60_s_and_only_the_first_makes_the_ready_line";
            let lines = rerun(name, &std::env::current_exe().unwrap(), &dir);
            assert_eq!(lines.len(), 1, "one ready line in nine starts: {lines:?}");
            let ready = &lines[0];
            assert!(ready["tunnel_error"].as_str().unwrap().starts_with("cannot start "), "{ready}");
            assert_eq!(
                (&ready["tunnel"], &ready["pair"], &ready["mode"]),
                (&Value::Null, &Value::Null, &json!("local"))
            );
            assert_eq!(ready.as_object().unwrap().len(), 7, "{ready}");
            assert!(!ready.to_string().contains("pair="), "{ready}");
            let _ = std::fs::remove_dir_all(dir);
            return;
        }
        beside_panel(Some(MAX_MINUTES), async |bridge| {
            let mut waits = Vec::new();
            for _ in 0..9 {
                let (why, secs) = answered(bridge).await.expect("it keeps trying");
                assert!(why.starts_with("cannot start ") && why.ends_with(". The panel keeps trying."), "{why}");
                waits.push(secs);
                let (kind, message) = no_link(bridge).expect("no local link");
                assert_eq!(kind, "tunnel");
                assert!(message.starts_with("The tunnel is not running: cannot start "), "{message}");
                assert!(message.ends_with(". Trying again."), "{message}");
            }
            assert_eq!(waits, [0, 1, 2, 4, 8, 16, 32, 60, 60]);
        });
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn off_on_a_lock_and_the_time_limit_act_at_once_while_a_start_waits() {
        if !child() {
            let dir = scratch("waiting");
            std::fs::write(dir.join(exe_name()), "").unwrap();
            let name = "off_on_a_lock_and_the_time_limit_act_at_once_while_a_start_waits";
            rerun(name, &std::env::current_exe().unwrap(), &dir);
            let _ = std::fs::remove_dir_all(dir);
            return;
        }
        for first in [Some(60), None] {
            for act in ["off", "lock", "on"] {
                let case = format!("{act}, first {first:?}");
                beside_panel(first, async |bridge| {
                    if first.is_none() {
                        turn_on(bridge).await;
                    }
                    // Now 32 s until the next start.
                    for _ in 0..6 {
                        answered(bridge).await.expect("it keeps trying");
                    }
                    match act {
                        "off" => put(bridge, "null"),
                        "lock" => bridge.set_locked(true).unwrap(),
                        _ => put(bridge, "60"),
                    }
                    let (why, secs) = answered(bridge).await.expect("an answer");
                    assert!(secs <= 1, "{case}: after {secs} s");
                    if act == "on" {
                        return assert!(why.starts_with("cannot start "), "{case}: a start at once: {why}");
                    }
                    let locked = act == "lock";
                    let reason = if locked { "remote control is locked" } else { "the tunnel was turned off" };
                    assert_eq!(why, reason, "{case}");
                    let refusal = no_link(bridge);
                    if locked && first.is_some() {
                        assert!(ended_by_a_lock(&refusal), "{case}: {refusal:?}");
                    } else {
                        assert_eq!(refusal, None, "{case}");
                    }
                    bridge.set_locked(false).unwrap();
                    assert_eq!(answered(bridge).await, None, "{case}: nothing starts by itself again");
                });
            }
        }
        // No minutes left when the start fails.
        beside_panel(Some(0), async |bridge| {
            assert_eq!(answered(bridge).await, Some(("its time is up".into(), 0)));
            let refusal = ("tunnel".to_string(), "The tunnel is not running: its time is up".to_string());
            assert_eq!(no_link(bridge), Some(refusal));
            assert_eq!(answered(bridge).await, None, "over is over");
        });
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_lock_at_the_moment_a_start_ends_is_final_whichever_comes_first() {
        if !child() {
            let dir = scratch("lock");
            std::fs::write(dir.join(exe_name()), "").unwrap();
            let name = "a_lock_at_the_moment_a_start_ends_is_final_whichever_comes_first";
            for ready in rerun(name, &std::env::current_exe().unwrap(), &dir) {
                assert!(ready["tunnel_error"].is_string(), "{ready}");
            }
            let _ = std::fs::remove_dir_all(dir);
            return;
        }
        // The second start fails in the same millisecond as the look at the lock: either may be
        // first, so often enough for both.
        for round in 0..20 {
            beside_panel(Some(60), async |bridge| {
                answered(bridge).await.expect("the first failure");
                bridge.set_locked(true).unwrap();
                let (why, _) = answered(bridge).await.expect("an answer");
                bridge.set_locked(false).unwrap();
                assert!(!why.contains("keeps trying"), "round {round}: {why}");
                let refusal = no_link(bridge);
                if why.contains("is locked") {
                    assert!(ended_by_a_lock(&refusal), "round {round}: {refusal:?}");
                } else {
                    let other = ("tunnel".to_string(), format!("The tunnel is not running: {why}"));
                    assert_eq!(refusal, Some(other), "round {round}");
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
                assert!(!bridge.dir.join(STATUS).exists(), "round {round}: unlocking starts nothing");
            });
        }
    }

    /// `manage` ends a start for good only by this very answer.
    #[test]
    fn a_start_that_saw_a_lock_says_locked_even_when_unlocked_a_moment_later() {
        let dir = scratch("seen");
        let slow = fake(&dir, "INF Requesting new quick Tunnel on trycloudflare.com...", true);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        for still_locked in [true, false] {
            let seen = std::cell::Cell::new(false);
            let locked = || !seen.replace(true) || still_locked;
            let err = runtime.block_on(Tunnel::start(&slow, "127.0.0.1:9", &locked)).err().unwrap();
            assert_eq!(err, LOCKED, "still locked: {still_locked}");
        }
        drop(runtime);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_or_untrusted_cloudflared_is_not_tried_again() {
        if !child() {
            let empty = scratch("empty");
            let name = "a_missing_or_untrusted_cloudflared_is_not_tried_again";
            let exe = std::env::current_exe().unwrap();
            let missing = rerun(name, &exe, &empty);
            assert_eq!(missing.len(), 1, "{missing:?}");
            assert_eq!(missing[0]["tunnel_error"], "no cloudflared; `h0x-core bridge tunnel on` downloads it");
            // Beside the program is where a download goes. A macOS download is pinned as its archive only.
            if !cfg!(target_os = "macos") {
                let install = exe.parent().unwrap().join(format!("tunnel-test-{}", crate::platform::random_hex()));
                std::fs::create_dir(&install).unwrap();
                let beside = install.join(exe.file_name().unwrap());
                std::fs::hard_link(&exe, &beside).unwrap();
                std::fs::write(install.join(exe_name()), "swapped").unwrap();
                let untrusted = rerun(name, &beside, &empty);
                assert_eq!(untrusted.len(), 1, "{untrusted:?}");
                assert!(untrusted[0]["tunnel_error"].as_str().unwrap().starts_with("refusing "), "{untrusted:?}");
                let _ = std::fs::remove_dir_all(install);
            }
            let _ = std::fs::remove_dir_all(empty);
            return;
        }
        for first in [Some(60), None] {
            beside_panel(first, async |bridge| {
                if first.is_none() {
                    turn_on(bridge).await;
                }
                let (why, _) = answered(bridge).await.expect("an answer");
                assert!(why.starts_with("no cloudflared") || why.starts_with("refusing "), "{why}");
                assert!(!why.contains("keeps trying"), "{why}");
                let refusal = ("tunnel".to_string(), format!("The tunnel is not running: {why}"));
                assert_eq!(no_link(bridge), first.is_some().then_some(refusal), "first {first:?}");
                assert_eq!(answered(bridge).await, None, "not tried again");
                put(bridge, "null");
                tokio::time::sleep(Duration::from_secs(2)).await;
                assert_eq!(no_link(bridge), None, "after `off` it links locally");
            });
        }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    fn request(headers: &[(&str, &str)]) -> http::Request {
        let headers = headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
        http::Request { method: "GET".into(), path: "/ws".into(), headers }
    }

    #[test]
    fn the_visitors_address_is_believed_only_behind_our_tunnel_from_this_machine() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let cf = request(&[("cf-connecting-ip", "198.51.100.7")]);
        assert_eq!(client(&cf, ip("127.0.0.1"), true, None), ip("198.51.100.7"), "through the tunnel");
        assert_eq!(client(&request(&[("cf-connecting-ip", "2001:db8::7")]), ip("::1"), true, None), ip("2001:db8::7"));
        assert_eq!(client(&cf, ip("127.0.0.1"), false, None), ip("127.0.0.1"), "localhost: ignored");
        assert_eq!(client(&cf, ip("192.168.1.20"), false, None), ip("192.168.1.20"), "LAN: ignored");
        assert_eq!(client(&cf, ip("192.168.1.20"), true, None), ip("192.168.1.20"), "a LAN peer is not cloudflared");
        for bad in ["", "not an ip", "198.51.100.7, 10.0.0.1", "198.51.100.7:80"] {
            let req = request(&[("cf-connecting-ip", bad)]);
            assert_eq!(client(&req, ip("127.0.0.1"), true, None), ip("127.0.0.1"), "{bad:?}");
        }
        assert_eq!(client(&request(&[]), ip("127.0.0.1"), true, None), ip("127.0.0.1"), "no header");
        assert_eq!(client(&cf, None, true, None), None, "no socket address, no answer");
    }

    #[test]
    fn behind_the_vps_the_proxys_last_hop_is_the_visitor_only_for_its_host_from_loopback() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let pub_host = Some("panel.example.org");
        let proxied = |extra: &[(&str, &str)]| {
            let mut headers = vec![("host", "panel.example.org")];
            headers.extend_from_slice(extra);
            request(&headers)
        };
        let seen = |req: &http::Request, peer: &str, public: Option<&str>| client(req, ip(peer), false, public);
        let xff = proxied(&[("x-forwarded-for", "6.6.6.6, 198.51.100.7")]);
        assert_eq!(seen(&xff, "127.0.0.1", pub_host), ip("198.51.100.7"), "the last hop, not the client's own claim");
        assert_eq!(seen(&proxied(&[("x-real-ip", "2001:db8::7")]), "::1", pub_host), ip("2001:db8::7"));
        let both = proxied(&[("x-real-ip", "203.0.113.1"), ("x-forwarded-for", "198.51.100.7")]);
        assert_eq!(seen(&both, "127.0.0.1", pub_host), ip("127.0.0.1"), "two different names: the socket's");
        let two = proxied(&[("x-forwarded-for", "6.6.6.6"), ("x-forwarded-for", "198.51.100.8")]);
        assert_eq!(seen(&two, "127.0.0.1", pub_host), ip("198.51.100.8"), "the last header line");
        assert_eq!(seen(&proxied(&[]), "127.0.0.1", pub_host), ip("127.0.0.1"), "no header: the socket's");
        let junk = proxied(&[("x-forwarded-for", "not an ip")]);
        assert_eq!(seen(&junk, "127.0.0.1", pub_host), ip("127.0.0.1"), "unparsable: the socket's");
        assert_eq!(seen(&xff, "127.0.0.1", None), ip("127.0.0.1"), "not in --via mode: ignored");
        assert_eq!(seen(&xff, "192.168.1.20", pub_host), ip("192.168.1.20"), "LAN peer: ignored");
        let local = request(&[("host", "127.0.0.1:7000"), ("x-forwarded-for", "198.51.100.7")]);
        assert_eq!(seen(&local, "127.0.0.1", pub_host), ip("127.0.0.1"), "localhost, not the forward: ignored");
        let tunnel = proxied(&[("x-forwarded-for", "198.51.100.7")]);
        assert_eq!(client(&tunnel, ip("127.0.0.1"), true, pub_host), ip("127.0.0.1"), "the tunnel reads CF only");
    }

    #[test]
    fn behind_the_vps_only_a_clean_last_hop_counts_and_anything_odd_falls_back() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let pub_host = Some("panel.example.org");
        let real = "203.0.113.1";
        // The last X-Forwarded-For hop when it is a bare address, else X-Real-IP.
        let seen = |xff: &str| {
            let req = request(&[("host", "panel.example.org"), ("x-forwarded-for", xff), ("x-real-ip", real)]);
            client(&req, ip("127.0.0.1"), false, pub_host)
        };
        let alone = |xff: &str| {
            let req = request(&[("host", "panel.example.org"), ("x-forwarded-for", xff)]);
            client(&req, ip("127.0.0.1"), false, pub_host)
        };
        assert_eq!(alone("6.6.6.6, 2001:db8::9"), ip("2001:db8::9"), "an IPv6 last hop");
        assert_eq!(alone("6.6.6.6,198.51.100.7"), ip("198.51.100.7"), "no space after the comma");
        assert_eq!(alone(" \t198.51.100.7 \t"), ip("198.51.100.7"), "spaces and tabs around it");
        let many = (0..500).map(|n| format!("10.0.{}.{}", n / 250, n % 250)).collect::<Vec<_>>().join(", ");
        assert_eq!(alone(&format!("{many}, 198.51.100.9")), ip("198.51.100.9"), "hundreds of hops: still the last");
        for odd in [
            "",
            "198.51.100.7, garbage",
            "198.51.100.7,",
            "198.51.100.7:4711",
            "[2001:db8::9]:443",
            "198.51.100.7 198.51.100.8",
            "unknown",
        ] {
            assert_eq!(seen(odd), ip(real), "never an earlier hop the visitor wrote: {odd:?}");
        }
        // A later X-Forwarded-For line that is unusable does not revive an earlier one.
        let lines = request(&[
            ("host", "panel.example.org"),
            ("x-forwarded-for", "198.51.100.7"),
            ("x-forwarded-for", "garbage"),
        ]);
        assert_eq!(client(&lines, ip("127.0.0.1"), false, pub_host), ip("127.0.0.1"), "the last line or nothing");
        // X-Real-IP alone: trimmed, IPv6, and refused when it is not an address.
        let only_real =
            |v: &str| client(&request(&[("host", "panel.example.org"), ("x-real-ip", v)]), ip("::1"), false, pub_host);
        assert_eq!(only_real(" 198.51.100.7 "), ip("198.51.100.7"));
        assert_eq!(only_real("2001:db8::7"), ip("2001:db8::7"));
        for odd in ["", "198.51.100.7:80", "198.51.100.7, 6.6.6.6"] {
            assert_eq!(only_real(odd), ip("::1"), "{odd:?}");
        }
        // The host is matched in any case, with or without a default port; any other port or a lookalike is not the forward.
        let host = |h: &str| {
            let req = request(&[("host", h), ("x-forwarded-for", "198.51.100.7")]);
            client(&req, ip("127.0.0.1"), false, pub_host)
        };
        assert_eq!(host("PANEL.Example.ORG"), ip("198.51.100.7"), "case does not matter");
        for default_port in ["panel.example.org:443", "panel.example.org:80"] {
            assert_eq!(host(default_port), ip("198.51.100.7"), "{default_port}: the same host");
        }
        for other in ["panel.example.org:8377", "panel.example.org.", "evil.panel.example.org", "", "example.org"] {
            assert_eq!(host(other), ip("127.0.0.1"), "{other:?}");
        }
        let no_host = request(&[("x-forwarded-for", "198.51.100.7")]);
        assert_eq!(client(&no_host, ip("127.0.0.1"), false, pub_host), ip("127.0.0.1"), "no Host header");
        // A mapped loopback peer is the forward too; no peer stays no answer.
        let xff = request(&[("host", "panel.example.org"), ("x-forwarded-for", "198.51.100.7")]);
        assert_eq!(client(&xff, ip("::ffff:127.0.0.1"), false, pub_host), ip("198.51.100.7"));
        assert_eq!(client(&xff, None, false, pub_host), None);
    }

    #[test]
    fn behind_the_vps_two_headers_count_only_when_they_name_the_same_address() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let seen = |peer: &str, extra: &[(&str, &str)]| {
            let mut headers = vec![("host", "panel.example.org")];
            headers.extend_from_slice(extra);
            client(&request(&headers), ip(peer), false, Some("panel.example.org"))
        };
        let visitor = ip("198.51.100.7");
        let same = [("x-forwarded-for", "6.6.6.6, 198.51.100.7"), ("x-real-ip", " 198.51.100.7 ")];
        assert_eq!(seen("127.0.0.1", &same), visitor, "the last hop is what is compared");
        let v6 = [("x-real-ip", "2001:0DB8:0:0::9"), ("x-forwarded-for", "2001:db8::9")];
        assert_eq!(seen("::1", &v6), ip("2001:db8::9"), "one address written two ways, in either order");
        // An earlier hop that matches does not make the last one right.
        let earlier = [("x-forwarded-for", "198.51.100.7, 6.6.6.6"), ("x-real-ip", "198.51.100.7")];
        assert_eq!(seen("::1", &earlier), ip("::1"), "the socket's own address, in its family");
        // The last line of each header counts.
        let lines = [("x-real-ip", "6.6.6.6"), ("x-real-ip", "198.51.100.7")];
        assert_eq!(seen("127.0.0.1", &lines), visitor);
        let both = [("x-real-ip", "6.6.6.6"), ("x-forwarded-for", "198.51.100.7"), ("x-real-ip", "198.51.100.7")];
        assert_eq!(seen("127.0.0.1", &both), visitor);
        // One that is no address does not disagree with the other.
        for odd in ["", "unknown", "198.51.100.7:80"] {
            assert_eq!(
                seen("127.0.0.1", &[("x-forwarded-for", "198.51.100.7"), ("x-real-ip", odd)]),
                visitor,
                "{odd:?}"
            );
        }
    }

    #[test]
    fn a_mapped_loopback_peer_is_cloudflared_too() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let cf = request(&[("cf-connecting-ip", "198.51.100.7")]);
        assert_eq!(client(&cf, ip("::ffff:127.0.0.1"), true, None), ip("198.51.100.7"));
        assert_eq!(client(&cf, ip("::ffff:127.0.0.1"), false, None), ip("::ffff:127.0.0.1"), "not through the tunnel");
        assert_eq!(
            client(&cf, ip("::ffff:192.168.1.20"), true, None),
            ip("::ffff:192.168.1.20"),
            "a mapped LAN address is not"
        );
    }

    #[test]
    fn the_install_folder_is_recognised_by_what_it_is_not_how_it_is_spelled() {
        let dir = std::env::temp_dir().join(format!("h0x-core-canon-{}", crate::platform::random_hex()));
        let (install, other) = (dir.join("bin"), dir.join("other"));
        for d in [&install, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let sum = sha::hex(&sha::sha256(b"real"));
        let pinned = Some(("cloudflared-linux-amd64", sum.as_str()));
        std::fs::write(install.join(exe_name()), b"tampered").unwrap();
        let dotted = other.join("..").join("bin").join(exe_name());
        assert!(trusted(&dotted, &install, pinned).is_err(), "a `..` spelling is still the install folder");
        let spelled = dir.join("bin").join(".").join(exe_name());
        assert!(trusted(&spelled, &install.join("."), pinned).is_err(), "so is a `.` spelling on both sides");
        #[cfg(windows)]
        {
            let upper = std::path::PathBuf::from(install.to_string_lossy().to_uppercase()).join(exe_name());
            assert!(trusted(&upper, &install, pinned).is_err(), "case does not matter on Windows");
        }
        std::fs::write(other.join(exe_name()), b"the user's own").unwrap();
        assert_eq!(trusted(&other.join(exe_name()), &install, pinned), Ok(()), "another folder is the user's own");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tampered_cloudflared_in_the_install_folder_is_refused_before_every_start() {
        let dir = std::env::temp_dir().join(format!("h0x-core-trusted-{}", crate::platform::random_hex()));
        let (install, other) = (dir.join("bin"), dir.join("path"));
        for d in [&install, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let sum = sha::hex(&sha::sha256(b"the real cloudflared"));
        let pinned = Some(("cloudflared-linux-amd64", sum.as_str()));
        let (mine, theirs) = (install.join(exe_name()), other.join(exe_name()));
        std::fs::write(&mine, b"the real cloudflared").unwrap();
        assert_eq!(trusted(&mine, &install, pinned), Ok(()), "the pinned bytes");
        std::fs::write(&mine, b"the real cloudflared!").unwrap();
        let refused = trusted(&mine, &install, pinned).unwrap_err();
        assert!(refused.contains("refusing") && refused.contains("SHA-256") && refused.contains(&sum), "{refused}");
        std::fs::write(&mine, b"").unwrap();
        assert!(trusted(&mine, &install, pinned).is_err(), "emptied");
        std::fs::remove_file(&mine).unwrap();
        assert!(trusted(&mine, &install, pinned).is_err(), "vanished between find and start");
        std::fs::write(&mine, b"anything").unwrap();
        assert!(trusted(&mine, &install, None).unwrap_err().contains("no pinned"), "nothing to check it against");
        assert_eq!(
            trusted(&mine, &install, Some(("cloudflared-darwin-arm64.tgz", sum.as_str()))),
            Ok(()),
            "a tgz is pinned whole"
        );
        std::fs::write(&theirs, b"the user's own build").unwrap();
        assert_eq!(trusted(&theirs, &install, pinned), Ok(()), "one on PATH is the user's own");
        let _ = std::fs::remove_dir_all(dir);
    }
}
