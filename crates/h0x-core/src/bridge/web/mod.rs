//! `h0x-core bridge web`: a local web panel. It serves a small page and a
//! WebSocket API at `/ws` on 127.0.0.1, or with `--lan` on this machine's
//! private LAN address. A device pairs once with a one-time link (shown as a
//! QR code) and gets a session token, stored here only as its SHA-256; every
//! later connection authenticates with it first. Commands go through the
//! bridge like any other transport: allow-list, lock, rate limit, redaction
//! and audit.
//!
//! Messages are JSON `{name, data}` both ways (see docs/bridge.md), but never in
//! the clear: the first frame is the client hello, the answer is the server
//! hello, and every later frame is one sealed message (ADR-064, `e2e`).

pub mod e2e;
mod http;
mod sha;
mod tailscale;
pub mod tunnel;
pub mod vps;

use super::{Bridge, Command, Key, Kind, Notice, Reply, Sender};
use crate::paths::Paths;
use crate::rpc::RpcError;
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The port when none is given.
pub const PORT: u16 = 8377;
/// A request head must arrive this fast.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// One write must be taken this fast, or the connection is closed.
const WRITE: Duration = Duration::from_secs(30);
/// A WebSocket that says nothing (not even a ping) for this long is closed.
const IDLE: Duration = Duration::from_secs(60);
/// A WebSocket must pair or authenticate within this.
const AUTH: Duration = Duration::from_secs(30);
/// How often the server says it is alive.
const HEARTBEAT: Duration = Duration::from_secs(20);
/// After this many failed `auth`s from one address it is refused for [`AUTH_BLOCK_MS`].
const AUTH_STRIKES: u32 = 5;
const AUTH_BLOCK_MS: u64 = 60_000;
/// The same for wrong pairing codes: [`AUTH_STRIKES`] from one source, then [`PAIR_BLOCK_MS`].
const PAIR_BLOCK_MS: u64 = 10 * 60_000;
/// After this many wrong `login`s from one address it is locked for [`LOGIN_LOCK_MS`]; each
/// further lock doubles, up to [`LOGIN_LOCK_MAX_MS`].
const LOGIN_STRIKES: u32 = 5;
/// A user name is locked the same way after this many wrong `login`s from all addresses
/// together within [`LOGIN_NAME_WINDOW_MS`]: more than one address gets to send in that time.
const LOGIN_NAME_STRIKES: u32 = 20;
const LOGIN_NAME_WINDOW_MS: u64 = 60 * 60_000;
const LOGIN_LOCK_MS: u64 = 15 * 60_000;
const LOGIN_LOCK_MAX_MS: u64 = 24 * 60 * 60_000;
/// Sources remembered at once; the map never grows past this.
const MAX_SOURCES: usize = 4096;
/// A web session lives this long from pairing; then the device pairs again.
const SESSION_MS: u64 = 30 * 24 * 60 * 60_000;
/// Connections served at once; more are refused with 503.
const MAX_CONNECTIONS: usize = 64;
/// Connections one source may hold before it has authenticated; more are refused with 503.
const MAX_UNAUTHENTICATED_PER_SOURCE: usize = 8;
/// How long to wait after a failed `accept`, so a persistent error cannot spin.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// How long a taken port is tried: a panel that is being replaced may still hold it.
const PORT_WAIT: Duration = Duration::from_secs(5);
/// After closing, how long to keep reading so unread data cannot turn the
/// close into a reset (RFC 6455 7.1.1).
const LINGER: Duration = Duration::from_secs(1);

const PAGE: &str = include_str!("page.html");
const SCRIPT: &str = include_str!("app.js");
const STYLE: &str = include_str!("style.css");
/// The pure-JS crypto for pages without `crypto.subtle`; app.js fetches it only then.
const NOBLE: &str = include_str!("noble.js");
const PQ: &str = include_str!("pq.js");

/// The address `--lan` binds: the private IPv4 address this machine reaches
/// the network from (home, office, or a private overlay like Tailscale's
/// 100.64.0.0/10). Never a public, loopback or link-local one.
pub fn lan_address(found: Option<IpAddr>) -> Result<Ipv4Addr, String> {
    match found {
        Some(IpAddr::V4(ip)) if ip.is_private() || (ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64) => Ok(ip),
        Some(ip) => Err(format!("{ip} is not a private LAN address; --lan only binds a home or office network")),
        None => Err("no network found; join a Wi-Fi or LAN first".into()),
    }
}

/// The address `--tailscale` binds: the one the OS routes Tailscale's service IP
/// (100.100.100.100) from, only if it is in Tailscale's 100.64.0.0/10 range.
pub fn tailscale_address(found: Option<IpAddr>) -> Result<Ipv4Addr, String> {
    match found {
        Some(IpAddr::V4(ip)) if ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64 => Ok(ip),
        _ => Err("Tailscale isn't connected on this computer; start Tailscale or choose Same Wi-Fi".into()),
    }
}

/// The address this machine would reach `target` from. A UDP "connect"
/// sends nothing; it only picks the route.
fn outbound_ip(target: &str) -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect(target).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// The Host values this listener answers to: its own address only.
fn hosts(ip: Ipv4Addr, port: u16) -> Vec<String> {
    let mut hosts = vec![format!("{ip}:{port}")];
    if ip.is_loopback() {
        hosts.push(format!("localhost:{port}"));
    }
    hosts
}

/// Listens on `ip:port`, trying a taken one for [`PORT_WAIT`]. Never another port: a pairing belongs to it.
fn listen(bridge: &Bridge, ip: Ipv4Addr, port: u16) -> Result<(u16, std::net::TcpListener), RpcError> {
    let failed =
        |e: std::io::Error| RpcError::new("bridge", format!("{ip}:{port}: {e}"), "see docs/bridge.md, Web panel");
    let end = std::time::Instant::now() + PORT_WAIT;
    loop {
        match std::net::TcpListener::bind((ip, port)) {
            Ok(listener) => return Ok((listener.local_addr().map_err(failed)?.port(), listener)),
            // Windows says "denied" for a port another program holds alone.
            Err(e) if e.kind() == ErrorKind::AddrInUse || cfg!(windows) && e.kind() == ErrorKind::PermissionDenied => {
                if std::time::Instant::now() >= end {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(failed(e)),
        }
    }
    let ours = running_panel(bridge).is_some_and(|(_, saved, answers)| {
        answers && saved["origin"].as_str().is_some_and(|o| o.ends_with(&format!(":{port}")))
    });
    let message = if ours {
        format!("A phone panel is already running on port {port}.")
    } else {
        format!("Port {port} is used by another program. Close it, or choose another with --port.")
    };
    Err(RpcError::new("port", message, "see docs/bridge.md, Web panel"))
}

/// Medium error correction, the level every QR code here uses.
fn encode(text: &str) -> Option<qrcodegen::QrCode> {
    qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()
}

/// `text` as a QR code for a terminal: two rows per line, light modules
/// drawn (scanners read it on dark and light terminals alike), with a quiet zone.
pub fn qr(text: &str) -> String {
    let Some(code) = encode(text) else { return String::new() };
    let (quiet, size) = (2, code.size());
    let mut out = String::new();
    for y in (-quiet..size + quiet).step_by(2) {
        for x in -quiet..size + quiet {
            out.push(match (code.get_module(x, y), code.get_module(x, y + 1)) {
                (true, true) => ' ',
                (true, false) => '▄',
                (false, true) => '▀',
                (false, false) => '█',
            });
        }
        out.push('\n');
    }
    out
}

/// `text` as `{"size": N, "rows": ["0101...", ...]}`: N rows of N modules, 1 dark,
/// no quiet zone. Empty text, or more than a QR code holds, is refused.
pub fn qr_json(text: &str) -> Result<Value, RpcError> {
    if text.is_empty() {
        return Err(RpcError::invalid_params("no text to encode"));
    }
    let code = encode(text).ok_or_else(|| RpcError::invalid_params("that text is too long for a QR code"))?;
    let size = code.size();
    let rows: Vec<String> =
        (0..size).map(|y| (0..size).map(|x| if code.get_module(x, y) { '1' } else { '0' }).collect()).collect();
    Ok(json!({"size": size, "rows": rows}))
}

/// The one line `bridge web --json` prints once it is reachable. With a tunnel
/// the pairing link is the one through it.
/// `warning`: what [`integrity_warning`] says (null for a localhost-only panel).
pub fn ready_line(
    url: &str,
    pair: Option<&str>,
    tunnel: Option<&str>,
    via: Option<&str>,
    warning: Option<&str>,
    mode: &str,
) -> Value {
    json!({"url": url, "pair": pair, "tunnel": tunnel, "via": via, "warning": warning, "mode": mode})
}

/// What a device must know about the path that delivers the page (ADR-064): the
/// messages are encrypted, but whoever controls that path could change the page.
/// None when the panel is reachable from this machine only.
pub(crate) fn integrity_warning(lan: bool, cloudflare: bool, vps: bool) -> Option<String> {
    let paths: Vec<&str> = [(lan, "your Wi-Fi"), (cloudflare, "Cloudflare"), (vps, "your VPS")]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
    (!paths.is_empty()).then(|| {
        format!(
            "messages are end-to-end encrypted, but the page itself is delivered by {}, so an attacker who controls that path could change it",
            paths.join(", ")
        )
    })
}

/// Prints one line to stdout and flushes it, so a reader of the pipe or terminal sees it now.
fn emit(line: &Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    drop(writeln!(out, "{line}"));
    drop(out.flush());
}

impl Bridge {
    /// A web device that signed in with the login: its identity, session token (hashed) and device key.
    fn add_login_session(
        &self,
        label: String,
        user: &str,
        token: &str,
        (device, quantum_safe): (&[u8], bool),
        now: u64,
        epoch: (u64, u64),
    ) -> Result<super::Identity, RpcError> {
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        if st.locked {
            return Err(super::login::locked());
        }
        if (st.locks, st.revokes) != epoch {
            return Err(RpcError::new(
                "bridge",
                "remote control was locked or its login changed meanwhile",
                "sign in again",
            ));
        }
        st.last_id += 1;
        let identity =
            super::Identity { id: st.last_id, transport: "web".into(), user_id: user.into(), label, paired_at_ms: now };
        st.identities.push(identity.clone());
        st.sessions.insert(user.into(), sha::hex(&sha::sha256(token.as_bytes())));
        st.session_times.insert(user.into(), now);
        st.devices.insert(user.into(), e2e::b64(device));
        note_key_exchange(&mut st, user, quantum_safe);
        self.save(&st)?;
        Ok(identity)
    }

    /// Remembers a web device's session token, hashed, and the device key it paired with.
    fn add_session(
        &self,
        user: &str,
        token: &str,
        device: &[u8],
        quantum_safe: bool,
        now: u64,
    ) -> Result<(), RpcError> {
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        if st.locked {
            return Err(super::login::locked());
        }
        if !st.identities.iter().any(|i| i.transport == "web" && i.user_id == user) {
            return Err(RpcError::new("bridge", "this device was unpaired meanwhile", "pair it again"));
        }
        st.sessions.insert(user.into(), sha::hex(&sha::sha256(token.as_bytes())));
        st.session_times.insert(user.into(), now);
        st.devices.insert(user.into(), e2e::b64(device));
        note_key_exchange(&mut st, user, quantum_safe);
        self.save(&st)
    }

    /// The paired web device a session token belongs to, if any, and only
    /// when the connection's device key is the one it paired with (a session
    /// from before device keys has none, so it is refused). Every stored hash
    /// is compared, each in constant time. A session is good for [`SESSION_MS`]
    /// from the moment it was made: valid until the instant it turns 30 days old.
    /// One from before sessions expired is dated now, the first time it is seen.
    fn session_user(
        &self,
        token: &str,
        device: &[u8],
        quantum_safe: bool,
        now: u64,
    ) -> Result<Option<String>, RpcError> {
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        let hash = sha::hex(&sha::sha256(token.as_bytes()));
        let mut found = None;
        for (user, stored) in &st.sessions {
            if super::same(stored.as_bytes(), hash.as_bytes()) {
                found = Some(user.clone());
            }
        }
        let bound = |user: &String| st.devices.get(user).is_some_and(|d| *d == e2e::b64(device));
        let paired = |user: &String| st.identities.iter().any(|i| i.transport == "web" && &i.user_id == user);
        let Some(user) = found.filter(bound).filter(paired) else { return Ok(None) };
        let made = match st.session_times.get(&user) {
            Some(made) => *made,
            None => {
                st.session_times.insert(user.clone(), now);
                self.save(&st)?;
                now
            }
        };
        let live = now.saturating_sub(made) < SESSION_MS;
        if live && note_key_exchange(&mut st, &user, quantum_safe) {
            let _ = self.save(&st); // only shown in `bridge ls`: no reason to refuse a good session
        }
        Ok(live.then_some(user))
    }

    /// Whether `user`'s session still stands at `now`, for a socket that authenticated
    /// earlier: the device is still paired with a session, and the session is under
    /// [`SESSION_MS`] old. A session from before dates has none yet (the next `auth` dates it),
    /// and a state that cannot be read counts as alive.
    fn session_live(&self, user: &str, now: u64) -> bool {
        let Ok(st) = self.load() else { return true };
        let paired = st.identities.iter().any(|i| i.transport == "web" && i.user_id == user);
        paired
            && st.sessions.contains_key(user)
            && st.session_times.get(user).is_none_or(|made| now.saturating_sub(*made) < SESSION_MS)
    }
}

/// Records which key exchange `user` last connected with: whether that changed anything.
fn note_key_exchange(st: &mut super::State, user: &str, quantum_safe: bool) -> bool {
    if quantum_safe { st.quantum_safe.insert(user.into()) } else { st.quantum_safe.remove(user) }
}

/// The panel's long-term key S, kept in the secret store so the pairing
/// fingerprint survives restarts; made on first use. Never printed or logged.
fn server_key(bridge: &Bridge) -> Result<e2e::ServerKey, RpcError> {
    let failed = |e: String| RpcError::new("bridge", e, "see docs/bridge.md, Web panel");
    let stored = bridge.secret_get("web.key").map_err(|e| failed(format!("web.key: {e}")))?;
    if let Some(key) = stored.as_deref().and_then(|bytes| e2e::ServerKey::from_bytes(bytes).ok()) {
        return Ok(key);
    }
    if stored.is_some() {
        eprintln!("bridge: web.key was damaged; made a new one, so paired phones must pair again");
    }
    let key = e2e::ServerKey::generate();
    bridge.secret_put("web.key", &key.to_bytes()).map_err(|e| failed(format!("web.key: {e}")))?;
    Ok(key)
}

/// The link a device opens to pair: the one-time code and the fingerprint of
/// the panel's key, which the page pins before it says anything (ADR-064).
/// A phone that sees `v=2` never falls back to version 1.
fn pair_link(base: &str, code: &str, key: &e2e::ServerKey) -> String {
    format!("{}/#pair={code}&v=2&fp={}", base.trim_end_matches('/'), key.fp())
}

/// The file in the bridge folder that tells `bridge pair --link` where the running panel is.
const PANEL: &str = "bridge-web.json";

/// Records where the serving panel is reachable: its `base` (what [`pair_link`] uses) and
/// the `origin` (`ip:port`) it listens on. Never a code or a key.
/// `mode`: how it is reached: lan, tailscale, tunnel, vps (local: this machine only).
fn record_panel(bridge: &Bridge, base: &str, origin: &str, mode: &str) {
    record(bridge, base, origin, mode, None);
}

/// [`record_panel`], with the error (kind, message) `pair --link` gives while a tunnel should carry a local panel.
fn record(bridge: &Bridge, base: &str, origin: &str, mode: &str, no_link: Option<(&str, &str)>) {
    let now = crate::runtime::now_ms();
    // `format`: an older panel writes none, and it would not see (and may drop) today's web codes.
    let mut body = json!({"base": base, "origin": origin, "mode": mode, "pid": std::process::id(), "started_ms": now});
    body["format"] = json!(1);
    if let Some(no_link) = no_link {
        body["no_link"] = json!(no_link);
    }
    if let Err(e) = bridge.write_private(PANEL, body.to_string().as_bytes()) {
        eprintln!("bridge: could not record the panel address: {}", e.message);
    }
}

/// The file a panel on `origin` keeps locked while it runs.
fn panel_lock(bridge: &Bridge, origin: &str) -> Option<std::fs::File> {
    crate::platform::private_dir(&bridge.dir).ok()?;
    let path = bridge.dir.join(format!("bridge-web-{}.lock", origin.replace(':', "-")));
    std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()
}

/// Locks it, retrying past a `pair --link` that is looking at this moment.
fn hold_panel(bridge: &Bridge, origin: &str) -> Option<std::fs::File> {
    let file = panel_lock(bridge, origin)?;
    for _ in 0..40 {
        if crate::platform::try_lock(&file) {
            return Some(file);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    eprintln!("bridge: could not lock the panel record; `bridge pair --link` will not find this panel");
    None
}

/// The base and mode the panel recorded, live or not.
fn recorded(bridge: &Bridge) -> Option<(String, String)> {
    let saved: Value = serde_json::from_slice(&std::fs::read(bridge.dir.join(PANEL)).ok()?).ok()?;
    Some((saved["base"].as_str()?.into(), saved["mode"].as_str()?.into()))
}

/// A tunnel ended: the panel is reachable at `fallback` again, or at nothing a phone can use.
fn unrecord_tunnel(bridge: &Bridge, fallback: Option<&(String, String)>, origin: &str) {
    match fallback {
        Some((base, mode)) => record_panel(bridge, base, origin, mode),
        None => {
            let _ = std::fs::remove_file(bridge.dir.join(PANEL));
        }
    }
}

/// The recorded panel (its base, whole record, and whether its address answers), while it runs.
fn running_panel(bridge: &Bridge) -> Option<(String, Value, bool)> {
    let saved: Value = serde_json::from_slice(&std::fs::read(bridge.dir.join(PANEL)).ok()?).ok()?;
    let (base, origin) = (saved["base"].as_str()?, saved["origin"].as_str()?);
    let addr: std::net::SocketAddr = origin.parse().ok()?;
    // Nobody holds the lock: the panel is gone, whoever listens there now.
    if crate::platform::try_lock(&panel_lock(bridge, origin)?) {
        return None;
    }
    let answers = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok();
    Some((base.into(), saved, answers))
}

/// `pair --link`'s error while a tailnet panel's `tailscale serve` is down.
const SERVE_DOWN: (&str, &str) =
    ("tailscale", "The Tailscale link is not running: `tailscale serve` ended. Trying again.");

/// Puts [`SERVE_DOWN`] in a tailnet panel's record while serve is down, and takes it out again.
fn note_serve(bridge: &Bridge, up: bool) {
    let Ok(bytes) = std::fs::read(bridge.dir.join(PANEL)) else {
        return;
    };
    let Ok(mut saved) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let told = saved["no_link"][0] == SERVE_DOWN.0;
    // Another mode has its own address (a tunnel, a vps); otherwise the record may already be right.
    if saved["mode"] != "tailscale" || told != up {
        return;
    }
    saved["no_link"] = if up { Value::Null } else { json!(SERVE_DOWN) };
    if let Err(e) = bridge.write_private(PANEL, saved.to_string().as_bytes()) {
        eprintln!("bridge: could not record the panel address: {}", e.message);
    }
}

/// Looks at `serve` each second: a tunnel that ends writes the record anew.
async fn follow_serve(bridge: Bridge, serve: Option<&tailscale::Serve>) {
    let Some(serve) = serve else {
        return std::future::pending().await;
    };
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tick.tick().await;
        note_serve(&bridge, serve.up());
    }
}

/// Removes the panel record when the panel stops.
struct PanelRecord(std::path::PathBuf);

impl Drop for PanelRecord {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Text with everything but unreserved characters percent-encoded.
fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `bridge pair --transport web --link`: a new one-time code and the full link to the
/// running panel, with its QR code. Fails when no panel is serving.
pub fn pair_running(paths: &Paths, now: u64) -> Result<(Value, String), RpcError> {
    let bridge = Bridge::open(paths)?;
    let Some((base, saved, answers)) = running_panel(&bridge) else {
        return Err(RpcError::new(
            "bridge",
            "No phone panel is running. Start it with: h0x-core bridge web --lan | --tailscale | --tunnel",
            "see docs/bridge.md, Web panel",
        ));
    };
    if !answers {
        return Err(RpcError::new(
            "panel_moved",
            "This computer's address changed since the phone panel started. Restart the panel.",
            "see docs/bridge.md, Web panel",
        ));
    }
    if saved["format"].is_null() {
        return Err(RpcError::new(
            "old_panel",
            "The phone panel is still the old version. Stop it and start it again.",
            "see docs/bridge.md, Web panel",
        ));
    }
    // LAN, Tailscale and VPS addresses still work without the tunnel. While locked, `pair` says so itself.
    if let (Some(kind), Some(message)) = (saved["no_link"][0].as_str(), saved["no_link"][1].as_str())
        && (saved["mode"] == "local" || saved["mode"] == "tailscale" && kind == SERVE_DOWN.0)
        && !bridge.locked()?
    {
        return Err(RpcError::new(kind, message, "see docs/bridge.md, Access from anywhere"));
    }
    let key = server_key(&bridge)?;
    let (code, expires_ms) = bridge.pair("web", now)?;
    let link = pair_link(&base, &code, &key);
    let json = json!({
        "link": link,
        "app_link": format!("hyperox://pair?link={}", percent_encode(&link)),
        "code": code,
        "expires_ms": expires_ms,
        "qr": qr_json(&link)?,
    });
    Ok((
        json,
        format!(
            "{link}
{}works once, expires in 5 minutes",
            qr(&link)
        ),
    ))
}

/// A call into the core, from any thread.
type CoreCall = dyn Fn(&str, Value) -> Result<Value, RpcError> + Send + Sync;

/// Everything connections share.
pub(crate) struct Web {
    bridge: Mutex<Bridge>,
    core: Box<CoreCall>,
    hosts: Vec<String>,
    key: e2e::ServerKey,
    notices: tokio::sync::broadcast::Sender<Notice>,
    /// The vps's public host while `--via` is on: requests for it come through the reverse forward.
    public: Option<String>,
    /// `<name>:<port>` while `tailscale serve` fronts this panel with https; its requests come from loopback.
    serve: Option<String>,
    /// Connections each source holds before it authenticated.
    unauthenticated: Arc<Sources>,
    /// Failed `auth`s per source address.
    strikes: Strikes,
    /// Wrong pairing codes per source address, counted before the code is checked.
    pair_strikes: Strikes,
    /// Wrong `login`s per source address and per user name, counted apart.
    login_ips: Lockouts<IpAddr>,
    login_users: Lockouts<String, LOGIN_NAME_STRIKES, LOGIN_NAME_WINDOW_MS>,
}

/// Failures per source address: (strikes, refused until ms, last failure ms).
#[derive(Default)]
struct Strikes(Mutex<std::collections::HashMap<IpAddr, (u32, u64, u64)>>);

impl Strikes {
    /// Whether `source` is being refused at `now`. An unknown source is never.
    fn refused(&self, source: Option<IpAddr>, now: u64) -> bool {
        source.is_some_and(|ip| self.0.lock().unwrap().get(&ip).is_some_and(|s| now < s.1))
    }

    /// Whether `source` cannot be counted because the table is full of recent entries.
    fn full(&self, source: Option<IpAddr>, now: u64, block_ms: u64) -> bool {
        let Some(ip) = source else { return false };
        let mut map = self.0.lock().unwrap();
        if map.contains_key(&ip) || map.len() < MAX_SOURCES {
            return false;
        }
        map.retain(|_, s| now < s.1 || now.saturating_sub(s.2) < block_ms);
        map.len() >= MAX_SOURCES
    }

    /// One more failure; the [`AUTH_STRIKES`]th refuses the source for `block_ms`.
    fn add(&self, source: Option<IpAddr>, now: u64, block_ms: u64) {
        let Some(ip) = source else { return };
        let mut map = self.0.lock().unwrap();
        // Never past the cap: room is made only from entries that have ended; if
        // there is none, this newcomer goes untracked and nobody else's count is touched.
        if !map.contains_key(&ip) && map.len() >= MAX_SOURCES {
            map.retain(|_, s| now < s.1 || now.saturating_sub(s.2) < block_ms);
            if map.len() >= MAX_SOURCES {
                return;
            }
        }
        let strike = map.entry(ip).or_default();
        (strike.0, strike.2) = (strike.0 + 1, now);
        if strike.0 >= AUTH_STRIKES {
            (strike.0, strike.1) = (0, now + block_ms);
        }
    }

    fn clear(&self, source: Option<IpAddr>) {
        if let Some(ip) = source {
            self.0.lock().unwrap().remove(&ip);
        }
    }
}

/// Wrong logins per key. `STRIKES` failures within `WINDOW` ms of the first lock the key.
struct Lockouts<K, const STRIKES: u32 = LOGIN_STRIKES, const WINDOW: u64 = { u64::MAX }>(Mutex<Logins<K>>);

/// (failures counted, locks so far, locked until ms, first counted failure ms, last failure ms).
type Logins<K> = std::collections::HashMap<K, (u32, u32, u64, u64, u64)>;

impl<K, const STRIKES: u32, const WINDOW: u64> Default for Lockouts<K, STRIKES, WINDOW> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: std::hash::Hash + Eq, const STRIKES: u32, const WINDOW: u64> Lockouts<K, STRIKES, WINDOW> {
    /// How long `key` stays locked from `now`, if it is.
    fn left(&self, key: &K, now: u64) -> Option<u64> {
        Self::wait(&mut self.0.lock().unwrap(), key, now)
    }

    /// A new key is refused while the table is full: it could not be counted.
    fn wait(map: &mut Logins<K>, key: &K, now: u64) -> Option<u64> {
        if let Some(s) = map.get(key) {
            return s.2.checked_sub(now).filter(|left| *left > 0);
        }
        if map.len() >= MAX_SOURCES {
            let kept = WINDOW.min(LOGIN_LOCK_MAX_MS);
            map.retain(|_, s| now < s.2 || now.saturating_sub(s.4) < kept);
        }
        (map.len() >= MAX_SOURCES).then_some(LOGIN_LOCK_MS)
    }

    /// Counts a try as a failure before it is checked, under the lock that looks for a lock,
    /// so tries at the same moment cannot all pass; a success clears it. Err: locked, for so
    /// long. Ok: whether this try locked `key`.
    fn take(&self, key: K, now: u64) -> Result<bool, u64> {
        let mut map = self.0.lock().unwrap();
        if let Some(left) = Self::wait(&mut map, &key, now) {
            return Err(left);
        }
        let state = map.entry(key).or_default();
        if state.0 == 0 || now.saturating_sub(state.3) >= WINDOW {
            (state.0, state.3) = (0, now);
        }
        (state.0, state.4) = (state.0 + 1, now);
        if state.0 < STRIKES {
            return Ok(false);
        }
        state.1 += 1;
        let ms = (LOGIN_LOCK_MS << (state.1 - 1).min(16)).min(LOGIN_LOCK_MAX_MS);
        (state.0, state.2) = (0, now + ms);
        Ok(true)
    }

    /// One more failure; whether it just locked `key`.
    #[cfg(test)]
    fn add(&self, key: K, now: u64) -> bool {
        self.take(key, now) == Ok(true)
    }

    fn clear(&self, key: &K) {
        self.0.lock().unwrap().remove(key);
    }
}

/// Where a password login may be typed: this machine, a private network, or a tailnet (the
/// last is inside fc00::/7 and 100.64.0.0/10 below).
fn private_address(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    };
    tunnel::loopback(ip)
        || match ip {
            IpAddr::V4(v4) => {
                v4.is_private() || v4.is_link_local() || (v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64)
            }
            IpAddr::V6(v6) => v6.segments()[0] & 0xfe00 == 0xfc00 || v6.segments()[0] & 0xffc0 == 0xfe80,
        }
}

/// Connections not yet authenticated, per source address.
#[derive(Default)]
struct Sources(Mutex<std::collections::HashMap<IpAddr, usize>>);

/// One source's place among its unauthenticated connections; freed on drop.
struct Held {
    sources: Arc<Sources>,
    ip: IpAddr,
}

impl Sources {
    /// A place for `ip`, or None when it already holds [`MAX_UNAUTHENTICATED_PER_SOURCE`].
    fn take(self: &Arc<Self>, ip: IpAddr) -> Option<Held> {
        let mut map = self.0.lock().unwrap();
        let held = map.entry(ip).or_default();
        if *held >= MAX_UNAUTHENTICATED_PER_SOURCE {
            return None;
        }
        *held += 1;
        Some(Held { sources: self.clone(), ip })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut map = self.sources.0.lock().unwrap();
        if let Some(held) = map.get_mut(&self.ip) {
            *held -= 1;
            if *held == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

/// One connection's device once it paired or authenticated, the device key and key exchange
/// from its hello, whether it came through the Cloudflare tunnel, and its source address
/// (behind our tunnel the visitor's, from `CF-Connecting-IP`; else the socket's).
#[derive(Clone, Default)]
struct Conn {
    device: Option<Sender>,
    device_key: Option<[u8; 65]>,
    quantum_safe: bool,
    tunnel: bool,
    peer: Option<IpAddr>,
    /// The proxy's headers disagreed ([`tunnel::unverified`]): `peer` says nothing about
    /// where the visitor is.
    unverified: bool,
}

/// What to send back for one message, and whether to hang up after.
#[derive(Debug, Default, PartialEq)]
struct Step {
    out: Vec<Value>,
    close: bool,
}

fn message(name: &str, data: Value) -> Value {
    json!({"name": name, "data": data})
}

fn refuse(why: &str) -> Step {
    Step { out: vec![message("error", json!({"message": why}))], close: true }
}

/// A refusal carrying a machine-readable `code` (and `retry_ms` while locked).
fn refuse_code(code: &str, why: &str, retry_ms: Option<u64>) -> Step {
    let mut data = json!({"message": why, "code": code});
    if let Some(ms) = retry_ms {
        data["retry_ms"] = json!(ms);
    }
    Step { out: vec![message("error", data)], close: true }
}

/// A reply as the client sees it; `id` is the client's, echoed.
fn reply_json(id: &Value, reply: Reply) -> Value {
    let mut data = match reply {
        Reply::Done(text) => json!({"kind": "done", "text": text}),
        Reply::Sessions(all, away) => {
            let rows: Vec<Value> = all
                .into_iter()
                .map(|s| {
                    json!({"address": s.address, "name": s.name, "agent": s.agent, "folder": s.folder,
                           "status": s.status, "live": s.live, "kind": s.kind, "msg": s.msg})
                })
                .collect();
            let mut data = json!({"kind": "done", "sessions": rows});
            // Beside the rows, not in them: a client reads each row as a terminal.
            if !away.is_empty() {
                data["machines"] = away.into();
            }
            data
        }
        Reply::NeedsConfirm { token, what } => json!({"kind": "needs_confirm", "token": token, "what": what}),
        Reply::NotPaired => json!({"kind": "not_paired"}),
        Reply::Locked => json!({"kind": "locked"}),
        Reply::RateLimited { retry_secs } => json!({"kind": "rate_limited", "retry_secs": retry_secs}),
        Reply::Failed(message) => json!({"kind": "failed", "message": message}),
    };
    data["id"] = id.clone();
    data
}

/// A client's `command` data as a bridge command.
fn command(data: &Value) -> Result<Command, String> {
    let text = |key: &str| data[key].as_str().map(String::from).ok_or_else(|| format!("missing {key}"));
    let terminal = || text("terminal");
    Ok(match data["cmd"].as_str().unwrap_or_default() {
        "list" => Command::List,
        "sessions" => Command::Sessions,
        "read" => Command::Read {
            terminal: terminal()?,
            lines: data["lines"].as_u64().map_or(20, |n| usize::try_from(n).unwrap_or(usize::MAX)),
        },
        "send" => Command::Send { terminal: terminal()?, text: text("text")? },
        "keys" => {
            let names = data["keys"].as_array().ok_or("missing keys")?;
            let keys = names.iter().map(|k| k.as_str().and_then(Key::parse).ok_or(format!("unknown key {k}")));
            Command::Keys { terminal: terminal()?, keys: keys.collect::<Result<_, _>>()? }
        }
        "approve" => {
            let prompt_sha256 = match data.get("prompt_sha256") {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_str().ok_or("prompt_sha256 must be a string")?.to_string()),
            };
            Command::Approve { terminal: terminal()?, prompt_sha256 }
        }
        "deny" => Command::Deny { terminal: terminal()? },
        "interrupt" => Command::Interrupt { terminal: terminal()? },
        "kill" => Command::Kill { terminal: terminal()? },
        "run" => Command::Run { folder: text("folder")?, command: text("command")? },
        "lock" => Command::Lock,
        "confirm" => Command::Confirm { token: text("token")? },
        other => return Err(format!("unknown command {other:?}")),
    })
}

fn kind(kind: Kind) -> &'static str {
    match kind {
        Kind::NeedsYou => "needs_you",
        Kind::Done => "done",
        Kind::Error => "error",
        Kind::Finished => "finished",
    }
}

impl Web {
    fn execute(&self, from: &Sender, command: Command, now: u64) -> Reply {
        self.bridge.lock().unwrap().execute(&self.core, from, command, now)
    }

    /// The terminal list, right after a device comes in.
    fn snapshot(&self, conn: &Conn, from: &Sender, now: u64) -> Value {
        match self.execute(from, Command::List, now) {
            Reply::Done(text) => {
                message("snapshot", json!({"lines": text.lines().collect::<Vec<_>>(), "tunnel": conn.tunnel}))
            }
            other => message("reply", reply_json(&Value::Null, other)),
        }
    }

    /// One text message from a client.
    fn incoming(&self, conn: &mut Conn, text: &str, now: u64) -> Step {
        let Ok(msg) = serde_json::from_str::<Value>(text) else { return refuse("not JSON") };
        let (name, data) = (msg["name"].as_str().unwrap_or_default(), &msg["data"]);
        if name == "ping" {
            return Step { out: vec![message("pong", Value::Null)], close: false };
        }
        let Some(from) = conn.device.clone() else {
            return match name {
                "pair" => self.pair(conn, data, now),
                "auth" => self.auth(conn, data, now),
                "login" => self.login(conn, data, now),
                _ => refuse("pair or auth first"),
            };
        };
        match name {
            "command" => {
                let id = &data["id"];
                let reply = match command(data) {
                    Ok(command) => self.execute(&from, command, now),
                    Err(why) => Reply::Failed(why),
                };
                // Unpaired while connected: this was the last word.
                let close = reply == Reply::NotPaired;
                Step { out: vec![message("reply", reply_json(id, reply))], close }
            }
            "snapshot" => Step { out: vec![self.snapshot(conn, &from, now)], close: false },
            _ => Step {
                out: vec![message("error", json!({"message": format!("unknown message {name:?}")}))],
                close: false,
            },
        }
    }

    /// A one-time pairing token becomes a device and its session token.
    fn pair(&self, conn: &mut Conn, data: &Value, now: u64) -> Step {
        let token = data["token"].as_str().unwrap_or_default();
        // Nothing typed is a usage error, not a wrong guess.
        if token.chars().all(|c| matches!(c, ' ' | '-')) {
            return refuse("usage: pair needs the code from `h0x-core bridge pair`");
        }
        let Some(device_key) = conn.device_key else { return refuse("no device key") };
        let source = conn.peer;
        let label = data["label"].as_str().unwrap_or_default().replace(char::is_control, "");
        let label: String = label.trim().chars().take(40).collect();
        // Only a login stores the `login:` prefix; `login set`/`off` sign out by it.
        let mut label = label.as_str();
        while let Some(rest) = label.strip_prefix(super::login::LABEL) {
            label = rest;
        }
        let label = if label.is_empty() { "web device".to_string() } else { label.to_string() };
        let user = crate::platform::random_hex()[..16].to_string();
        // Held from the look at the count to the counting, so tries at once cannot all pass.
        let bridge = self.bridge.lock().unwrap();
        if self.pair_strikes.refused(source, now) || self.pair_strikes.full(source, now, PAIR_BLOCK_MS) {
            return refuse("too many wrong codes; try again later");
        }
        let me = match bridge.pair_verify("web", &user, &label, token, now) {
            Ok(me) => me,
            Err(e) => {
                self.pair_strikes.add(source, now, PAIR_BLOCK_MS);
                return refuse(&e.message);
            }
        };
        self.pair_strikes.clear(source);
        let mut secret = [0u8; 32];
        crate::platform::random_bytes(&mut secret);
        let session = sha::hex(&secret);
        if let Err(e) = bridge.add_session(&user, &session, &device_key, conn.quantum_safe, now) {
            return refuse(&e.message);
        }
        drop(bridge);
        let from = Sender { transport: "web".into(), user_id: user };
        conn.device = Some(from.clone());
        let paired = message("paired", json!({"session": session, "device": me.label, "id": me.id}));
        Step { out: vec![paired, self.snapshot(conn, &from, now)], close: false }
    }

    /// A user name, password and code become a device and its session token, as a pairing does.
    /// Refused where a password would cross an open network, and while the address or the user
    /// name is locked (checked before any password work). Every wrong try gives the same reply.
    fn login(&self, conn: &mut Conn, data: &Value, now: u64) -> Step {
        let Some(device_key) = conn.device_key else { return refuse("no device key") };
        let field = |name: &str| data[name].as_str().unwrap_or_default();
        let name = field("user");
        let who = conn.peer.map_or_else(|| "unknown".to_string(), |ip| ip.to_string());
        // What the log keeps of a typed name: no control characters, never the password or code.
        let shown: String = name.replace(char::is_control, "").chars().take(64).collect();
        // The lock key is cut so a flood of long names stays small; the check below sees the whole name.
        let key: String = name.chars().take(64).collect();
        let audit = |result: &str, failed: bool| {
            let entry = json!({"time_ms": now, "identity": format!("web:{who}"), "command": "login", "what": shown, "result": result});
            let bridge = self.bridge.lock().unwrap();
            let _ = if failed { bridge.audit_failed(entry) } else { bridge.audit(entry) };
        };
        let status = self.bridge.lock().unwrap().login_status();
        match status {
            Ok(s) if s.enabled => {}
            Ok(_) => return refuse_code("login_off", "browser login is off", None),
            Err(e) => return refuse(&e.message),
        };
        if !(conn.tunnel || !conn.unverified && conn.peer.is_some_and(private_address)) {
            audit("refused: not https or a private address", true);
            return refuse_code("login_insecure", "sign in over https or from your own network", None);
        }
        let locked_out = |left: u64| {
            audit("refused: locked", true);
            refuse_code("login_locked", "too many failed attempts; try again later", Some(left))
        };
        let locked = [conn.peer.and_then(|ip| self.login_ips.left(&ip, now)), self.login_users.left(&key, now)];
        if let Some(left) = locked.into_iter().flatten().max() {
            return locked_out(left);
        }
        // A locked bridge signs no one in, and must not spend a code finding out.
        // Both read before the password check: a lock, a reset or a new login after this voids it.
        let (epoch, bridge_locked) = {
            let bridge = self.bridge.lock().unwrap();
            (bridge.epoch(), bridge.locked())
        };
        let epoch = match epoch {
            Ok(epoch) => epoch,
            Err(e) => return refuse(&e.message),
        };
        match bridge_locked {
            Ok(false) => {}
            Ok(true) => return refuse("remote control is locked"),
            Err(e) => return refuse(&e.message),
        }
        let locked_ip = match conn.peer.map_or(Ok(false), |ip| self.login_ips.take(ip, now)) {
            Ok(locked) => locked,
            Err(left) => return locked_out(left),
        };
        let locked_user = match self.login_users.take(key.clone(), now) {
            Ok(locked) => locked,
            Err(left) => return locked_out(left),
        };
        let checked = self.bridge.lock().unwrap().login_check(name, field("password"), field("code"), now);
        match checked {
            Ok(true) => {}
            Ok(false) => {
                audit("refused: wrong login", true);
                if locked_ip {
                    audit("locked: address", false);
                }
                if locked_user {
                    audit("locked: user", false);
                }
                return refuse_code("login_failed", "wrong user name, password or code", None);
            }
            Err(e) => return refuse(&e.message),
        }
        if let Some(ip) = conn.peer {
            self.login_ips.clear(&ip);
        }
        self.login_users.clear(&key);
        let page_label = field("label").replace(char::is_control, "");
        let page_label: String = page_label.trim().chars().take(40).collect();
        let label = match page_label.as_str() {
            "" => format!("{}{shown}", super::login::LABEL),
            page => format!("{}{shown} · {page}", super::login::LABEL),
        };
        let user = crate::platform::random_hex()[..16].to_string();
        let mut secret = [0u8; 32];
        crate::platform::random_bytes(&mut secret);
        let session = sha::hex(&secret);
        let added = self.bridge.lock().unwrap().add_login_session(
            label,
            &user,
            &session,
            (&device_key, conn.quantum_safe),
            now,
            epoch,
        );
        let me = match added {
            Ok(me) => me,
            Err(e) => return refuse(&e.message),
        };
        audit("ok", false);
        let from = Sender { transport: "web".into(), user_id: user };
        conn.device = Some(from.clone());
        let paired = message("paired", json!({"session": session, "device": me.label, "id": me.id}));
        Step { out: vec![paired, self.snapshot(conn, &from, now)], close: false }
    }

    fn auth(&self, conn: &mut Conn, data: &Value, now: u64) -> Step {
        let Some(device_key) = conn.device_key else { return refuse("no device key") };
        let token = data["session"].as_str().unwrap_or_default();
        let peer = conn.peer;
        // The guard spans the look at the count and the counting; it must be gone before the
        // failure is logged.
        let bridge = self.bridge.lock().unwrap();
        if self.strikes.refused(peer, now) {
            return refuse("too many failed attempts; try again later");
        }
        let user = match bridge.session_user(token, &device_key, conn.quantum_safe, now) {
            Ok(Some(user)) => user,
            Ok(None) => {
                self.strikes.add(peer, now, AUTH_BLOCK_MS);
                drop(bridge);
                return self.auth_failed(peer, "unknown or revoked session; pair again", now);
            }
            Err(e) => return refuse(&e.message),
        };
        drop(bridge);
        self.strikes.clear(peer);
        let from = Sender { transport: "web".into(), user_id: user };
        conn.device = Some(from.clone());
        let hello = message("hello", json!({"tunnel": conn.tunnel}));
        Step { out: vec![hello, self.snapshot(conn, &from, now)], close: false }
    }

    /// A failed `auth`, already counted: logged (never the token). The connection closes.
    fn auth_failed(&self, peer: Option<IpAddr>, why: &str, now: u64) -> Step {
        let who = peer.map_or_else(|| "unknown".to_string(), |ip| ip.to_string());
        let entry = json!({"time_ms": now, "identity": format!("web:{who}"), "command": "auth", "result": format!("refused: {why}")});
        let _ = self.bridge.lock().unwrap().audit_failed(entry);
        refuse(why)
    }

    /// Whether the session behind an open socket is still inside [`SESSION_MS`]; an
    /// unreadable state counts as alive (the next `auth` decides).
    fn session_alive(&self, conn: &Conn, now: u64) -> bool {
        conn.device.as_ref().is_none_or(|from| self.bridge.lock().unwrap().session_live(&from.user_id, now))
    }

    /// A notice for this connection: only to a device that is still paired,
    /// and nothing while the bridge is locked.
    fn notice_for(&self, conn: &Conn, n: &Notice) -> Option<Value> {
        let from = conn.device.as_ref()?;
        let bridge = self.bridge.lock().unwrap();
        let paired = bridge.identities().ok()?.iter().any(|i| i.transport == "web" && i.user_id == from.user_id);
        if !paired || bridge.locked().unwrap_or(true) {
            return None;
        }
        let data = json!({"terminal": n.terminal, "agent": n.agent, "folder": n.folder, "kind": kind(n.kind), "excerpt": n.excerpt});
        Some(message("notice", data))
    }
}

/// Writes all of `bytes`; false when that fails or the client does not take them in [`WRITE`].
async fn write(wr: &mut (impl tokio::io::AsyncWrite + Unpin), bytes: &[u8]) -> bool {
    matches!(tokio::time::timeout(WRITE, wr.write_all(bytes)).await, Ok(Ok(())))
}

/// Reads a request head (through the blank line) into `buf`: where it ends.
async fn read_head(stream: &mut tokio::net::TcpStream, buf: &mut Vec<u8>) -> Result<usize, u16> {
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return if end > http::MAX_HEAD { Err(431) } else { Ok(end) };
        }
        if buf.len() > http::MAX_HEAD {
            return Err(431);
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err(400),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

async fn connection(mut stream: tokio::net::TcpStream, web: Arc<Web>) {
    let peer = stream.peer_addr().ok().map(|a| a.ip());
    // A source's connections that have not authenticated yet are capped. A loopback peer
    // is a proxy (the vps forward, cloudflared): its visitors are capped below, by address.
    let mut held = Vec::new();
    if let Some(ip) = peer.filter(|ip| !tunnel::loopback(*ip)) {
        match web.unauthenticated.take(ip) {
            Some(place) => held.push(place),
            None => {
                write(&mut stream, &http::error(503)).await;
                return;
            }
        }
    }
    let mut buf = Vec::new();
    let end = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut stream, &mut buf)).await {
        Ok(Ok(end)) => end,
        Ok(Err(status)) => {
            write(&mut stream, &http::error(status)).await;
            return;
        }
        Err(_) => {
            write(&mut stream, &http::error(408)).await;
            return;
        }
    };
    let tunnel = tunnel::host();
    let answer = http::parse(&buf[..end]).and_then(|mut req| match tunnel::through(&req, tunnel.as_deref())? {
        true => Ok((req, true)),
        false => {
            vps::https_origin_as_http(&mut req, &web.hosts);
            if let Some(host) = &web.serve {
                tailscale::origin_as_http(&mut req, host);
            }
            http::allowed(&req, &web.hosts).map(|()| (req, false))
        }
    });
    let (req, via_tunnel) = match answer {
        Ok(answer) => answer,
        Err(status) => {
            write(&mut stream, &http::error(status)).await;
            return;
        }
    };
    let page = |body: &str, kind: &str| http::response(200, kind, body.as_bytes());
    let out = match req.path.split(['?', '#']).next().unwrap_or_default() {
        "/" => page(PAGE, "text/html; charset=utf-8"),
        "/app.js" => page(SCRIPT, "text/javascript; charset=utf-8"),
        "/style.css" => page(STYLE, "text/css; charset=utf-8"),
        "/noble.js" => page(NOBLE, "text/javascript; charset=utf-8"),
        "/pq.js" => page(PQ, "text/javascript; charset=utf-8"),
        "/ws" => match http::upgrade(&req) {
            Ok(head) => {
                let public = web.public.as_deref().or(web.serve.as_deref().map(tailscale::bare));
                let client = tunnel::client(&req, peer, via_tunnel, public);
                let unverified = tunnel::unverified(&req, peer, via_tunnel, public);
                // Disagreeing headers leave the proxy's own address: capped like a visitor's.
                if let Some(ip) = client.filter(|ip| unverified || Some(*ip) != peer) {
                    match web.unauthenticated.take(ip) {
                        Some(place) => held.push(place),
                        None => {
                            write(&mut stream, &http::error(503)).await;
                            return;
                        }
                    }
                }
                if write(&mut stream, &head).await {
                    let from = Conn { tunnel: via_tunnel, peer: client, unverified, ..Conn::default() };
                    websocket(stream, buf.split_off(end + 4), web, from, held).await;
                }
                return;
            }
            Err(status) => http::error(status),
        },
        _ => http::error(404),
    };
    write(&mut stream, &out).await;
}

/// Seals `msg` as one binary frame. Before the handshake there is no channel
/// and nothing is sent: no byte ever goes out in the clear.
async fn send(wr: &mut tokio::net::tcp::OwnedWriteHalf, chan: &mut Option<e2e::Channel>, msg: &Value) -> bool {
    let Some(chan) = chan else { return true };
    let Ok(sealed) = chan.seal(msg.to_string().as_bytes()) else { return false };
    write(wr, &http::encode(2, &sealed)).await
}

/// A version 2 hello is about 1,875 bytes; this is generous and still small.
const MAX_HELLO: usize = 2560;

/// The close code for a frame the decoder refused.
fn close_code(why: &str) -> u16 {
    match why {
        "frame too big" => 1009,
        "text is not UTF-8" => 1007,
        _ => 1002,
    }
}

/// Closes as RFC 6455 7.1.1 says: the close frame, then our write side, then
/// read (and drop) what the client still sends until it ends or [`LINGER`]
/// passes. Dropping the socket with unread data would send a reset that can
/// erase the close frame.
async fn hang_up(mut rd: tokio::net::tcp::OwnedReadHalf, mut wr: tokio::net::tcp::OwnedWriteHalf, payload: &[u8]) {
    write(&mut wr, &http::encode(8, payload)).await;
    let _ = wr.shutdown().await;
    let mut sink = [0u8; 4096];
    let _ = tokio::time::timeout(LINGER, async { while matches!(rd.read(&mut sink).await, Ok(n) if n > 0) {} }).await;
}

async fn websocket(
    stream: tokio::net::TcpStream,
    mut buf: Vec<u8>,
    web: Arc<Web>,
    mut conn: Conn,
    mut held: Vec<Held>,
) {
    let (mut rd, mut wr) = stream.into_split();
    let mut chan: Option<e2e::Channel> = None;
    let mut notices = web.notices.subscribe();
    let mut beat = tokio::time::interval(HEARTBEAT);
    let (opened, mut last) = (tokio::time::Instant::now(), tokio::time::Instant::now());
    let mut chunk = vec![0u8; 8192];
    loop {
        // Every whole frame received so far.
        loop {
            let frame = match http::decode(&buf, http::MAX_FRAME) {
                Ok(Some((frame, used))) => {
                    buf.drain(..used);
                    frame
                }
                Ok(None) => break,
                Err(why) => return hang_up(rd, wr, &close_code(why).to_be_bytes()).await,
            };
            last = tokio::time::Instant::now();
            // Also here: a client that keeps sending must not outlast its time to come in.
            if conn.device.is_none() && opened.elapsed() >= AUTH {
                return hang_up(rd, wr, &1001u16.to_be_bytes()).await;
            }
            let text = match frame {
                // The first frame, and only the first, is the client hello.
                http::Frame::Text(hello) => {
                    let accepted = match chan {
                        None if hello.len() <= MAX_HELLO => e2e::server_accept(hello.as_bytes(), &web.key).ok(),
                        _ => None,
                    };
                    let Some(accepted) = accepted else { return hang_up(rd, wr, &1008u16.to_be_bytes()).await };
                    if !write(&mut wr, &http::encode(1, &accepted.server_hello)).await {
                        return;
                    }
                    conn.device_key = Some(accepted.device);
                    conn.quantum_safe = accepted.quantum_safe;
                    chan = Some(accepted.channel);
                    continue;
                }
                // Everything after it is one sealed message; any failure closes.
                http::Frame::Binary(sealed) => {
                    let plain = chan.as_mut().and_then(|c| c.open(&sealed).ok());
                    match plain.and_then(|p| String::from_utf8(p).ok()) {
                        Some(text) => text,
                        None => return hang_up(rd, wr, &1008u16.to_be_bytes()).await,
                    }
                }
                http::Frame::Ping(data) => {
                    if !write(&mut wr, &http::encode(10, &data)).await {
                        return;
                    }
                    continue;
                }
                http::Frame::Pong => continue,
                http::Frame::Close => return hang_up(rd, wr, &[]).await,
            };
            let (shared, now) = (web.clone(), crate::runtime::now_ms());
            let mut mine = conn.clone();
            let Ok((mine, step)) = tokio::task::spawn_blocking(move || {
                let step = shared.incoming(&mut mine, &text, now);
                (mine, step)
            })
            .await
            else {
                return;
            };
            conn = mine;
            // Once authenticated, the connection no longer counts against its source's share.
            if conn.device.is_some() {
                held.clear();
            }
            for msg in &step.out {
                if !send(&mut wr, &mut chan, msg).await {
                    return;
                }
            }
            if step.close {
                return hang_up(rd, wr, &1008u16.to_be_bytes()).await;
            }
        }
        let idle = last + IDLE;
        let due = if conn.device.is_none() { idle.min(opened + AUTH) } else { idle };
        tokio::select! {
            read = rd.read(&mut chunk) => match read {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            },
            notice = notices.recv() => match notice {
                Ok(n) => {
                    let (shared, mine) = (web.clone(), conn.clone());
                    let msg = tokio::task::spawn_blocking(move || shared.notice_for(&mine, &n)).await.ok().flatten();
                    if let Some(msg) = msg && !send(&mut wr, &mut chan, &msg).await {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            },
            _ = tokio::time::sleep_until(due) => return hang_up(rd, wr, &1001u16.to_be_bytes()).await,
            _ = beat.tick() => {
                // A session that turned 30 days old since `auth` ends here, not at the next reconnect.
                let (shared, mine, now) = (web.clone(), conn.clone(), crate::runtime::now_ms());
                if !tokio::task::spawn_blocking(move || shared.session_alive(&mine, now)).await.unwrap_or(true) {
                    return hang_up(rd, wr, &1008u16.to_be_bytes()).await;
                }
                if !send(&mut wr, &mut chan, &message("heartbeat", Value::Null)).await {
                    return;
                }
            }
        }
    }
}

async fn serve(listener: tokio::net::TcpListener, web: Arc<Web>) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        match listener.accept().await {
            Ok((stream, _)) => match slots.clone().try_acquire_owned() {
                Ok(slot) => {
                    let web = web.clone();
                    tokio::spawn(async move {
                        connection(stream, web).await;
                        drop(slot);
                    });
                }
                // Full: a short answer, best effort, and the socket is closed.
                Err(_) => drop(stream.try_write(&http::error(503))),
            },
            Err(_) => tokio::time::sleep(ACCEPT_BACKOFF).await,
        }
    }
}

/// `h0x-core bridge web`: serves until the process is stopped (or Ctrl+C,
/// which also ends a tunnel). `via`: reverse the port through your vps.
/// `tunnel`: open a Cloudflare tunnel at once, for that many minutes.
/// `json`: print one [`ready_line`] instead of the human lines, once reachable.
pub fn run(
    paths: &Paths,
    lan: bool,
    tailscale: bool,
    port: u16,
    via: Option<vps::Vps>,
    tunnel: Option<u64>,
    json: bool,
) -> Result<(), RpcError> {
    let failed = |e: String| RpcError::new("bridge", e, "see docs/bridge.md, Web panel");
    let cli = if tailscale { tailscale::system_cli() } else { None };
    let tailnet = if lan {
        lan_address(outbound_ip("192.0.2.1:9")).map_err(failed)?
    } else if tailscale {
        tailscale::address(cli.as_deref(), outbound_ip("100.100.100.100:9")).map_err(failed)?
    } else {
        Ipv4Addr::LOCALHOST
    };
    let bridge = Bridge::open(paths)?;
    let key = server_key(&bridge)?;
    // With the CLI and a MagicDNS name, the panel listens on loopback and `tailscale serve`
    // fronts it with https on the tailnet address. If serve does not come up: plain http there.
    // Dropping `proxy` (every way out of here) kills it.
    let mut proxy = None;
    let mut https_off = None;
    let mut ip = tailnet;
    let name = cli.as_deref().and_then(tailscale::machine_name);
    let (port, listener) = match (cli.as_deref(), name) {
        (Some(cli), Some(name)) => {
            let (port, backend) = listen(&bridge, Ipv4Addr::LOCALHOST, port)?;
            match tailscale::Serve::start(cli, tailnet, port, &name) {
                Ok(started) => {
                    proxy = Some(started);
                    ip = Ipv4Addr::LOCALHOST;
                    (port, backend)
                }
                Err(why) => {
                    drop(backend);
                    https_off = Some(why);
                    listen(&bridge, tailnet, port)?
                }
            }
        }
        _ => listen(&bridge, tailnet, port)?,
    };
    let public = via.as_ref().map(|v| v.public_host.as_str());
    let serve_host = proxy.as_ref().map(|s| s.host.clone());
    let mut hosts = vps::with_public(hosts(ip, port), public);
    hosts.extend(serve_host.clone());
    // Browsers write an https host on 443 without its port.
    hosts.extend(
        serve_host
            .as_deref()
            .map(tailscale::bare)
            .filter(|bare| Some(*bare) != serve_host.as_deref())
            .map(String::from),
    );
    let local = serve_host.as_ref().map_or_else(|| format!("http://{}", hosts[0]), |host| format!("https://{host}"));
    let base = public.map_or_else(|| local.clone(), |host| format!("https://{host}"));
    let mode = if via.is_some() {
        "vps"
    } else if lan {
        "lan"
    } else if tailscale {
        "tailscale"
    } else {
        "local"
    };
    // The base panel is recorded first, always: a tunnel overwrites it while it is up and `manage` puts it back.
    let _live = hold_panel(&bridge, &hosts[0]);
    record(&bridge, &base, &hosts[0], mode, tunnel.map(|_| tunnel::STARTING));
    let _record = PanelRecord(bridge.dir.join(PANEL));
    let mut pair = None;
    if !json {
        println!("web panel: {local}/");
    }
    if bridge.locked()? {
        if !json {
            println!("remote control is locked: no pairing until `h0x-core bridge unlock`");
        }
    } else if tunnel.is_some() {
        if !json {
            println!("starting a Cloudflare tunnel; its pairing link follows");
        }
    } else {
        let (code, expires_ms) = bridge.pair("web", crate::runtime::now_ms())?;
        let link = pair_link(&base, &code, &key);
        if !json {
            println!("pair a device within 5 minutes (once): {link}\n{}", qr(&link));
        }
        pair = Some((link, expires_ms));
    }
    let url = format!("{local}/");
    let warning = integrity_warning(lan, tunnel.is_some(), via.is_some()).or(https_off.clone());
    let ready = (json && tunnel.is_some()).then(|| (url.clone(), public.map(String::from), warning.clone(), mode));
    if json && tunnel.is_none() {
        let link = pair.as_ref().map(|(link, _)| link.as_str());
        let mut line = ready_line(&url, link, None, public, warning.as_deref(), mode);
        if let Some((_, expires_ms)) = pair {
            line["expires_ms"] = expires_ms.into();
        }
        emit(&line);
    }
    // A tunnel prints its own warning when it opens.
    if !json && let Some(why) = integrity_warning(lan, false, via.is_some()).or(https_off) {
        println!("warning: {why}");
    }
    let ssh = via.as_ref().map(|plan| {
        if !json {
            println!(
                "through your vps: reverse port 127.0.0.1:{} on the server; point your HTTPS proxy there",
                plan.remote_port
            );
        }
        let locked = vps::lock_check(Bridge::open(paths)?, |why| eprintln!("bridge: vps: {why}"));
        Ok(vps::Tunnel::ssh(plan, port, locked))
    });
    let ssh = ssh.transpose()?;
    let (notices, _) = tokio::sync::broadcast::channel(64);
    let feed = notices.clone();
    let quiet = bridge.config.notice_quiet_ms();
    std::thread::spawn(move || {
        let mut failures = 0;
        loop {
            let watched = Paths::from_env().and_then(|paths| super::watch(&paths, quiet, |n| drop(feed.send(n))));
            if let Err(e) = watched {
                eprintln!("bridge: notices: {}", e.message);
            }
            failures += 1;
            std::thread::sleep(super::telegram::backoff(failures));
        }
    });
    let core = |method: &str, params: Value| {
        let paths = Paths::from_env()?;
        let stream = crate::client::connect_or_start(&paths)?;
        crate::client::call(&stream, method, params).map_err(|e| crate::client::explain_closed(&paths, e))
    };
    let manager = tunnel::manage(Bridge::open(paths)?, hosts[0].clone(), tunnel, json, ready);
    let serve_watch = follow_serve(Bridge::open(paths)?, proxy.as_ref());
    let web = Arc::new(Web {
        bridge: Mutex::new(bridge),
        core: Box::new(core),
        hosts,
        key,
        notices,
        public: public.map(String::from),
        serve: serve_host,
        unauthenticated: Default::default(),
        strikes: Default::default(),
        pair_strikes: Default::default(),
        login_ips: Default::default(),
        login_users: Default::default(),
    });
    let runtime =
        tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| failed(e.to_string()))?;
    runtime
        .block_on(async {
            listener.set_nonblocking(true).map_err(|e| failed(e.to_string()))?;
            let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| failed(e.to_string()))?;
            tokio::select! {
                () = serve(listener, web) => {}
                () = manager => {}
                () = serve_watch => {}
                () = stopped() => {}
            }
            Ok(())
        })
        // The vps tunnel is stopped (ssh killed) as it drops here, on every way out;
        // `proxy` is killed as it drops at the end of this function.
        .inspect(|()| drop(ssh))
}

/// Ctrl-C, or on Unix a termination signal.
async fn stopped() {
    #[cfg(unix)]
    {
        let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    drop(tokio::signal::ctrl_c().await);
}

#[cfg(test)]
mod assets;
#[cfg(test)]
mod tests;

#[cfg(all(test, windows))]
mod store_tests {
    use super::*;

    #[test]
    fn an_unusable_secret_store_never_replaces_web_key() {
        let bridge = crate::bridge::scratch();
        let key = server_key(&bridge).unwrap();
        let blob = bridge.dir.join("web.key.dpapi");
        std::fs::write(&blob, b"not a DPAPI blob").unwrap();
        let err = server_key(&bridge).err().expect("a store that cannot be read is an error, not an absent key");
        assert!(err.message.contains("web.key"), "{}", err.message);
        assert!(bridge.secret_get("web.key").is_err(), "distinct from not found");
        assert_eq!(std::fs::read(&blob).unwrap(), b"not a DPAPI blob", "web.key was left alone");
        assert!(bridge.secret_del("web.key").unwrap());
        assert_ne!(server_key(&bridge).unwrap().fp(), key.fp(), "truly absent: a new one");
        let _ = bridge.secret_del("web.key");
        let _ = std::fs::remove_dir_all(&bridge.dir);
    }
}
