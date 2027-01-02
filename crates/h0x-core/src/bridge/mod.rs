//! Remote control: chat accounts paired with this machine drive its terminals.
//! Transport-agnostic: a transport (Telegram, a relay) turns messages into a
//! [`Command`] from a [`Sender`] and shows the [`Reply`]; this module decides
//! who may do what, and remembers it. See docs/bridge.md for the threat model.
//!
//! Everything lives in `<config dir>/h0x-core/bridge/` (a private folder):
//! `state.json` (paired accounts, the pending codes, the lock; 0600) and
//! `audit.jsonl` (append-only, 0600). Limits are `[bridge]` in config.toml.

mod command;
mod login;
mod notice;
mod redact;
mod secret;
pub mod telegram;
pub mod web;

pub use command::{Command, Key, Reply, Sender, Session};
pub use login::{LoginSetup, LoginStatus};
pub use notice::{Kind, Notice, Notices, watch};
pub(crate) use redact::cuts;
pub use redact::{RedactParams, RedactResult, redact, redact_rpc};

use crate::config::BridgeConfig;
use crate::rpc::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// Who can pair today.
pub const TRANSPORTS: &[&str] = &["telegram", "web"];
/// How long a pairing code lives: a web link (shown as a QR code) 5 minutes, a chat code 10.
fn code_ms(transport: &str) -> u64 {
    if transport == "web" { 5 * 60_000 } else { 10 * 60_000 }
}
const WRONG_CODES: u32 = 5;
const BLOCK_MS: u64 = 10 * 60_000;
/// Wrong chat codes, from all accounts together, that throw the live code away.
const CODE_GUESSES: u32 = 50;
/// Chat accounts whose wrong codes are remembered at once.
const ACCOUNTS: usize = 256;
/// How long to wait for another process to finish writing the state.
const STATE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// audit.jsonl moves to audit.jsonl.1 (replacing the older one) once it holds this many bytes.
const AUDIT_MAX: u64 = 1 << 20;
/// Failed or unauthenticated attempts get this many verbatim audit lines a minute; the
/// rest become one summary line, so rotating sources cannot flush real entries out of the log.
const FAILURE_LINES: u32 = 5;
const FAILURE_WINDOW_MS: u64 = 60_000;
/// Distinct sources remembered for the summary line.
const FAILURE_SOURCES: usize = 1024;
/// No 0/O or 1/I: read off a screen and typed on a phone. 32 letters: no modulo bias.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// The file in the bridge folder that the Telegram bot keeps locked while it runs.
const TELEGRAM_LOCK: &str = "bridge-telegram.lock";

/// Locks `file` for as long as it stays open, retrying past someone who is looking at this moment.
fn hold(file: std::fs::File) -> Option<std::fs::File> {
    for _ in 0..40 {
        if crate::platform::try_lock(&file) {
            return Some(file);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    None
}

/// Whether a web panel or the Telegram bot of this config runs: each holds a lock the system
/// drops when its process ends, so a file left behind counts for nothing.
pub(crate) fn remote_running(config: &std::path::Path) -> bool {
    let Some(entries) = config.parent().and_then(|dir| std::fs::read_dir(dir.join("bridge")).ok()) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        (name == TELEGRAM_LOCK || name.starts_with("bridge-web-") && name.ends_with(".lock"))
            && std::fs::OpenOptions::new()
                .write(true)
                .open(entry.path())
                .is_ok_and(|file| !crate::platform::try_lock(&file))
    })
}

/// Most spaces kept.
pub const SPACES_MAX: usize = 1000;

/// One of the app's saved spaces: a name and its folder.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Space {
    pub name: String,
    pub folder: String,
}

/// A Unix, drive or UNC path (this machine's rules don't matter: a space may be on any).
fn absolute(path: &str) -> bool {
    let b = path.as_bytes();
    path.starts_with('/')
        || path.starts_with(r"\\")
        || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\'))
}

/// A chat account allowed to control this machine.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Identity {
    pub id: u32,
    pub transport: String,
    pub user_id: String,
    pub label: String,
    pub paired_at_ms: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    #[serde(default)]
    identities: Vec<Identity>,
    #[serde(default)]
    last_id: u32,
    /// The live chat code.
    #[serde(default)]
    pending: Option<Pending>,
    /// The live web code, apart so that neither ends the other.
    #[serde(default)]
    pending_web: Option<Pending>,
    /// Wrong chat codes since the live code was made.
    #[serde(default)]
    failures: u32,
    /// Chat accounts (`transport:user`): wrong codes in a row, and refused until (ms).
    #[serde(default)]
    strikes: BTreeMap<String, (u32, u64)>,
    #[serde(default)]
    locked: bool,
    /// Times locked: a confirmation given before a lock is void after it,
    /// whichever process locked (ADR-061 addendum).
    #[serde(default)]
    locks: u64,
    /// Times everyone was unpaired or the login changed: a sign-in begun before is void.
    #[serde(default)]
    revokes: u64,
    /// Web devices: their user id and the SHA-256 of their session token.
    #[serde(default)]
    sessions: BTreeMap<String, String>,
    /// Web devices: their user id and the device public key (base64url) they paired with;
    /// a session is only good from that key (ADR-064). Older sessions have none and are refused.
    #[serde(default)]
    devices: BTreeMap<String, String>,
    /// Web devices: their user id and when the session was made (ms). A session
    /// without one (from before sessions expired) counts as made when first seen.
    #[serde(default)]
    session_times: BTreeMap<String, u64>,
    /// Web devices whose last connection used the quantum-safe key exchange.
    #[serde(default)]
    quantum_safe: BTreeSet<String>,
    /// The web panel login (its hash and TOTP seed are in the secret store).
    #[serde(default)]
    login: Option<login::LoginState>,
}

/// A live pairing code.
#[derive(Serialize, Deserialize)]
struct Pending {
    code: String,
    transport: String,
    expires_ms: u64,
}

impl State {
    fn slot(&mut self, transport: &str) -> &mut Option<Pending> {
        if transport == "web" { &mut self.pending_web } else { &mut self.pending }
    }
}

pub struct Bridge {
    dir: PathBuf,
    pub config: BridgeConfig,
    /// Command times in the last minute, per sender.
    recent: HashMap<String, VecDeque<u64>>,
    /// Destructive commands waiting for `confirm`, by token.
    tokens: HashMap<String, command::Waiting>,
    /// The failed attempts of the current minute, for [`Bridge::audit_failed`].
    failures: Mutex<Failures>,
}

/// One minute of failed attempts: when it began, how many lines were written, and what was held back.
#[derive(Default)]
struct Failures {
    since: u64,
    written: u32,
    held_back: u32,
    sources: HashSet<String>,
}

fn failed(e: impl std::fmt::Display) -> RpcError {
    RpcError::new("bridge", e.to_string(), "see `h0x-core bridge --help`")
}

impl Bridge {
    /// This user's bridge, with the limits from config.toml.
    pub fn open(paths: &crate::paths::Paths) -> Result<Bridge, RpcError> {
        let config = crate::config::load(&paths.config)?.bridge;
        Ok(Bridge::at(paths.config.parent().expect("config has a folder").join("bridge"), config))
    }

    pub fn at(dir: PathBuf, config: BridgeConfig) -> Bridge {
        Bridge { dir, config, recent: HashMap::new(), tokens: HashMap::new(), failures: Mutex::default() }
    }

    /// Marks the Telegram bot as running for as long as the file is kept.
    pub(crate) fn hold_telegram(&self) -> Option<std::fs::File> {
        crate::platform::private_dir(&self.dir).ok()?;
        let path = self.dir.join(TELEGRAM_LOCK);
        hold(std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()?)
    }

    /// What voids a sign-in in progress when it changes: a lock, unpairing everyone, a new login.
    fn epoch(&self) -> Result<(u64, u64), RpcError> {
        let st = self.load()?;
        Ok((st.locks, st.revokes))
    }

    /// The state, or empty when there is none. A file that isn't a JSON
    /// object of the right shape is an error, left untouched for `reset`.
    fn load(&self) -> Result<State, RpcError> {
        let path = self.dir.join("state.json");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(failed(format!("{}: {e}", path.display()))),
        };
        let parsed = match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) if value.is_object() => serde_json::from_value(value).map_err(|e| e.to_string()),
            Ok(_) => Err("not a JSON object".into()),
            Err(e) => Err(e.to_string()),
        };
        parsed.map_err(|e| {
            RpcError::new(
                "bridge",
                format!("the bridge state is corrupt ({e}); run `h0x-core bridge reset` on that machine"),
                "reset moves it aside and starts with no paired accounts",
            )
        })
    }

    /// Held around every load-change-save, so two processes can't undo each other.
    fn exclusive(&self) -> Result<std::fs::File, RpcError> {
        crate::platform::private_dir(&self.dir).map_err(failed)?;
        let path = self.dir.join("state.lock");
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).map_err(failed)?;
        let began = std::time::Instant::now();
        while !crate::platform::try_lock(&file) {
            if began.elapsed() >= STATE_WAIT {
                return Err(failed("the bridge state is busy; nothing was changed, try again"));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Ok(file)
    }

    /// Moves state.json aside as `state.json.bad-<now>` and starts empty: no
    /// paired accounts, no code, unlocked. Local only. Where it went, if anywhere.
    pub fn reset(&self, now: u64) -> Result<Option<PathBuf>, RpcError> {
        let _held = self.exclusive()?;
        let (path, aside) = (self.dir.join("state.json"), self.dir.join(format!("state.json.bad-{now}")));
        match std::fs::rename(&path, &aside) {
            Ok(()) => Ok(Some(aside)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(format!("{}: {e}", path.display()))),
        }
    }

    /// Replaces state.json with a new 0600 file.
    fn save(&self, st: &State) -> Result<(), RpcError> {
        self.write_private("state.json", &serde_json::to_vec_pretty(st).map_err(failed)?)
    }

    /// Replaces `name` in the bridge folder with a new 0600 file holding `bytes`.
    fn write_private(&self, name: &str, bytes: &[u8]) -> Result<(), RpcError> {
        let write = || -> std::io::Result<()> {
            crate::platform::private_dir(&self.dir)?;
            let tmp = self.dir.join(format!("{name}.tmp"));
            let _ = std::fs::remove_file(&tmp);
            let mut file = crate::platform::private_file(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            std::fs::rename(tmp, self.dir.join(name))
        };
        write().map_err(failed)
    }

    /// The secret `name` from the OS secret store (a legacy plaintext file is moved in).
    pub fn secret_get(&self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        secret::get(self, name)
    }

    /// Stores (replaces) the secret `name` in the OS secret store.
    pub fn secret_put(&self, name: &str, value: &[u8]) -> std::io::Result<()> {
        secret::put(self, name, value)
    }

    /// True when this process kept a secret in an owner-only file because the OS
    /// secret store was unusable.
    pub fn secrets_in_file() -> bool {
        secret::fell_back()
    }

    /// Removes the secret `name` (even a damaged one); whether there was one.
    pub fn secret_del(&self, name: &str) -> std::io::Result<bool> {
        secret::del(self, name)
    }

    /// A new single-use code for `transport`, valid 10 minutes; replaces its earlier one.
    pub fn pair(&self, transport: &str, now: u64) -> Result<(String, u64), RpcError> {
        if !TRANSPORTS.contains(&transport) {
            return Err(failed(format!("unknown transport {transport:?}; one of: {}", TRANSPORTS.join(", "))));
        }
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        if st.locked {
            return Err(RpcError::new("bridge", "remote control is locked", "run `h0x-core bridge unlock` first"));
        }
        if transport != "web" {
            st.failures = 0;
        }
        let code = code();
        let expires_ms = now + code_ms(transport);
        *st.slot(transport) = Some(Pending { code: code.clone(), transport: transport.into(), expires_ms });
        self.save(&st)?;
        Ok((code, expires_ms))
    }

    /// Pairs `user_id` on `transport` if `code` is the live one. Five wrong
    /// chat codes in a row refuse that account for 10 minutes. Wrong web codes
    /// count against the connection's source in the panel instead, so a web
    /// stranger can't block Telegram pairing (nor the other way round).
    pub fn pair_verify(
        &self,
        transport: &str,
        user_id: &str,
        label: &str,
        code: &str,
        now: u64,
    ) -> Result<Identity, RpcError> {
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        let result = verify(&mut st, transport, user_id, label, code, now);
        let outcome = match &result {
            Ok(_) => "paired".to_string(),
            Err(e) => format!("refused: {}", e.message),
        };
        // Logged before it counts: an attempt the log can't keep pairs no one.
        let entry =
            json!({"time_ms": now, "identity": format!("{transport}:{user_id}"), "command": "pair", "result": outcome});
        match &result {
            Ok(_) => self.audit(entry)?,
            Err(_) => self.audit_failed(entry)?,
        }
        self.save(&st)?;
        result
    }

    pub fn identities(&self) -> Result<Vec<Identity>, RpcError> {
        Ok(self.load()?.identities)
    }

    /// The paired accounts and the web users on the quantum-safe key exchange, from one read.
    pub fn identities_and_quantum_safe(&self) -> Result<(Vec<Identity>, BTreeSet<String>), RpcError> {
        let st = self.load()?;
        Ok((st.identities, st.quantum_safe))
    }

    /// Removes one paired account, or all of them (`None`): how many went.
    pub fn unpair(&self, id: Option<u32>) -> Result<usize, RpcError> {
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        if id.is_none() {
            st.revokes += 1;
        }
        let before = st.identities.len();
        st.identities.retain(|i| id.is_some_and(|id| i.id != id));
        // An unpaired device's session goes with it.
        let ids = &st.identities;
        st.sessions.retain(|user, _| ids.iter().any(|i| i.transport == "web" && &i.user_id == user));
        st.session_times.retain(|user, _| ids.iter().any(|i| i.transport == "web" && &i.user_id == user));
        st.devices.retain(|user, _| ids.iter().any(|i| i.transport == "web" && &i.user_id == user));
        st.quantum_safe.retain(|user| ids.iter().any(|i| i.transport == "web" && &i.user_id == user));
        let removed = before - st.identities.len();
        if let (Some(id), 0) = (id, removed) {
            return Err(RpcError::new("not_found", format!("no paired account {id}"), "see `h0x-core bridge ls`"));
        }
        self.save(&st)?;
        Ok(removed)
    }

    /// Stores the app's saved spaces (`[{"name":..,"folder":..}]`, at most
    /// 1000) in an owner-only file, replacing the last list: how many. Nothing
    /// is stored when any entry is invalid.
    pub fn set_spaces(&self, json: &[u8]) -> Result<usize, RpcError> {
        let invalid = |why: String| RpcError::invalid_params(format!("the spaces list is not valid: {why}"));
        let json = json.strip_prefix(b"\xef\xbb\xbf").unwrap_or(json);
        let spaces: Vec<Space> = serde_json::from_slice(json).map_err(|e| invalid(e.to_string()))?;
        if spaces.len() > SPACES_MAX {
            return Err(invalid(format!("{} entries, at most {SPACES_MAX}", spaces.len())));
        }
        for (n, s) in spaces.iter().enumerate() {
            let (name, folder) = (s.name.chars().count(), s.folder.chars().count());
            if name == 0 || name > 200 || s.name.chars().any(char::is_control) {
                return Err(invalid(format!("entry {n}: name must be 1 to 200 characters, no control characters")));
            }
            if folder > 4096 || s.folder.chars().any(char::is_control) || !absolute(&s.folder) {
                return Err(invalid(format!("entry {n}: folder must be an absolute path of at most 4096 characters")));
            }
        }
        self.write_private("spaces.json", &serde_json::to_vec(&spaces).map_err(failed)?)?;
        Ok(spaces.len())
    }

    /// Forgets the stored spaces: whether there were any.
    pub fn clear_spaces(&self) -> Result<bool, RpcError> {
        match std::fs::remove_file(self.dir.join("spaces.json")) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(failed(e)),
        }
    }

    /// The stored spaces; none when there is no usable file.
    pub fn spaces(&self) -> Vec<Space> {
        let read = std::fs::read(self.dir.join("spaces.json"));
        read.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn locked(&self) -> Result<bool, RpcError> {
        Ok(self.load()?.locked)
    }

    /// Lock refuses every remote command and pairing; only `bridge unlock`
    /// here lifts it (no [`Command`] unlocks).
    pub fn set_locked(&self, locked: bool) -> Result<(), RpcError> {
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        st.locked = locked;
        if locked {
            st.pending = None;
            st.pending_web = None;
            st.locks += 1;
        }
        self.save(&st)
    }

    /// How many times the bridge has been locked: what an earlier lock voids is compared by this.
    pub fn locks(&self) -> Result<u64, RpcError> {
        Ok(self.load()?.locks)
    }

    /// The last `n` audit entries, oldest first.
    pub fn log(&self, n: usize) -> Result<Vec<Value>, RpcError> {
        let text = match std::fs::read_to_string(self.dir.join("audit.jsonl")) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(failed(e)),
        };
        let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        Ok(lines[lines.len().saturating_sub(n)..].iter().map(|l| serde_json::from_str(l).unwrap_or_default()).collect())
    }

    /// The audit log, opened for one more line (created 0600).
    fn audit_file(&self) -> std::io::Result<std::fs::File> {
        crate::platform::private_dir(&self.dir)?;
        let path = self.dir.join("audit.jsonl");
        match crate::platform::private_file(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::OpenOptions::new().append(true).open(&path)
            }
            opened => opened,
        }
    }

    /// Moves a full audit log aside as audit.jsonl.1, so it cannot grow without end.
    fn rotate_audit(&self, max: u64) -> std::io::Result<()> {
        let path = self.dir.join("audit.jsonl");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() >= max) {
            let old = self.dir.join("audit.jsonl.1");
            match std::fs::remove_file(&old) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            std::fs::rename(&path, &old)?;
        }
        Ok(())
    }

    /// One audit line, verbatim. A summary of held-back failures that is due goes first.
    fn audit(&self, entry: Value) -> Result<(), RpcError> {
        let now = entry["time_ms"].as_u64().unwrap_or_default();
        self.settle(&mut self.failures.lock().unwrap(), now)?;
        self.append(entry)
    }

    /// An unauthenticated or failed attempt: the first [`FAILURE_LINES`] of each minute are
    /// written verbatim, the rest only counted, and one summary line follows the minute.
    pub(crate) fn audit_failed(&self, entry: Value) -> Result<(), RpcError> {
        let now = entry["time_ms"].as_u64().unwrap_or_default();
        let mut failures = self.failures.lock().unwrap();
        self.settle(&mut failures, now)?;
        if failures.written < FAILURE_LINES {
            failures.written += 1;
            drop(failures);
            return self.append(entry);
        }
        failures.held_back += 1;
        if failures.sources.len() < FAILURE_SOURCES {
            failures.sources.insert(entry["identity"].as_str().unwrap_or_default().to_string());
        }
        Ok(())
    }

    /// Once a minute is over: its summary line (if attempts were held back), then a fresh minute.
    fn settle(&self, failures: &mut Failures, now: u64) -> Result<(), RpcError> {
        if now.saturating_sub(failures.since) < FAILURE_WINDOW_MS {
            return Ok(());
        }
        let (held_back, sources) = (failures.held_back, failures.sources.len());
        if held_back > 0 {
            let more = if sources >= FAILURE_SOURCES { "+" } else { "" };
            let result = format!("{held_back} more failed attempts from {sources}{more} sources in the last minute");
            // A summary that can't be written stays counted, for the next write to try again.
            self.append(
                json!({"time_ms": now, "identity": "unauthenticated", "command": "failed-attempts", "result": result}),
            )?;
        }
        *failures = Failures { since: now, ..Failures::default() };
        Ok(())
    }

    fn append(&self, entry: Value) -> Result<(), RpcError> {
        self.rotate_audit(AUDIT_MAX).map_err(failed)?;
        let mut file = self.audit_file().map_err(failed)?;
        file.write_all(format!("{entry}\n").as_bytes()).map_err(failed)
    }
}

/// 8 characters from the OS's CSPRNG: pairing codes and confirmation tokens (40 bits).
fn code() -> String {
    let mut bytes = [0u8; 8];
    crate::platform::random_bytes(&mut bytes);
    bytes.iter().map(|b| ALPHABET[usize::from(b % 32)] as char).collect()
}

fn blocked(until_ms: u64, now: u64) -> Result<(), RpcError> {
    if now < until_ms {
        let minutes = (until_ms - now).div_ceil(60_000);
        return Err(RpcError::new(
            "bridge",
            format!("pairing is disabled for {minutes} more minute(s) after {WRONG_CODES} wrong codes"),
            "wait, then run `h0x-core bridge pair` again",
        ));
    }
    Ok(())
}

/// Same answer in the same time, wherever the first difference is.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn verify(
    st: &mut State,
    transport: &str,
    user_id: &str,
    label: &str,
    code: &str,
    now: u64,
) -> Result<Identity, RpcError> {
    if st.locked {
        return Err(RpcError::new("bridge", "remote control is locked", "unlock it on that machine"));
    }
    if user_id.is_empty() {
        return Err(failed("no user id"));
    }
    let account = format!("{transport}:{user_id}");
    if let Some((_, until)) = st.strikes.get(&account) {
        blocked(*until, now)?;
    }
    // Typed on a phone: any case, spaces and dashes are fine.
    let typed: String = code.chars().filter(|c| !matches!(c, ' ' | '-')).collect::<String>().to_ascii_uppercase();
    let slot = st.slot(transport);
    let live = slot.take().filter(|p| now < p.expires_ms);
    let good = live.as_ref().is_some_and(|p| p.transport == transport && same(typed.as_bytes(), p.code.as_bytes()));
    if !good {
        *slot = live;
        if transport != "web" {
            if !st.strikes.contains_key(&account) && st.strikes.len() >= ACCOUNTS {
                st.strikes.retain(|_, s| now < s.1);
            }
            if st.strikes.contains_key(&account) || st.strikes.len() < ACCOUNTS {
                let strike = st.strikes.entry(account).or_default();
                strike.0 += 1;
                if strike.0 >= WRONG_CODES {
                    *strike = (0, now + BLOCK_MS);
                }
            }
            st.failures += 1;
            if st.failures >= CODE_GUESSES {
                st.failures = 0;
                // Only chat's own code goes; a live web link is not the chat's to spoil.
                if st.pending.as_ref().is_some_and(|p| p.transport == transport) {
                    st.pending = None;
                }
            }
        }
        return Err(RpcError::new("bridge", "wrong or expired code", "run `h0x-core bridge pair` for a new one"));
    }
    st.strikes.remove(&account);
    st.identities.retain(|i| !(i.transport == transport && i.user_id == user_id));
    st.last_id += 1;
    let label = if label.is_empty() { user_id } else { label };
    let identity = Identity {
        id: st.last_id,
        transport: transport.into(),
        user_id: user_id.into(),
        label: label.into(),
        paired_at_ms: now,
    };
    st.identities.push(identity.clone());
    Ok(identity)
}

#[cfg(test)]
pub(crate) fn scratch() -> Bridge {
    let dir = std::env::temp_dir().join(format!("h0x-core-bridge-{}", crate::platform::random_hex()));
    Bridge::at(dir, BridgeConfig::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 1_000_000;

    #[test]
    fn a_code_pairs_once_within_ten_minutes() {
        let b = scratch();
        let (code, expires) = b.pair("telegram", T).unwrap();
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|c| ALPHABET.contains(&c)), "{code}");
        assert_eq!(expires, T + 600_000);
        let typed = format!("{}-{}", &code[..4], code[4..].to_lowercase());
        let me = b.pair_verify("telegram", "42", "vijay", &typed, T + 1).unwrap();
        assert_eq!((me.id, me.user_id.as_str(), me.label.as_str()), (1, "42", "vijay"));
        let err = b.pair_verify("telegram", "43", "", &code, T + 2).unwrap_err();
        assert_eq!(err.message, "wrong or expired code", "single use");
        assert_eq!(b.identities().unwrap(), [me]);

        let (code, _) = b.pair("telegram", T).unwrap();
        assert!(b.pair_verify("telegram", "43", "", &code, T + 600_000).is_err(), "expired");
        let (code, _) = b.pair("telegram", T).unwrap();
        assert!(b.pair_verify("relay", "43", "", &code, T + 1).is_err(), "another transport's code");
        let again = b.pair_verify("telegram", "42", "", &code, T + 1).unwrap();
        assert_eq!((again.id, again.label.as_str()), (2, "42"), "re-pairing replaces, label defaults to the id");
        assert_eq!(b.identities().unwrap().len(), 1);
        assert!(b.pair("sms", T).is_err());
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn five_wrong_codes_refuse_that_account_for_ten_minutes() {
        let b = scratch();
        let (code, _) = b.pair("telegram", T).unwrap();
        for n in 1..=4 {
            assert!(b.pair_verify("telegram", "666", "", "AAAAAAAA", T + n).is_err());
        }
        assert!(b.pair_verify("telegram", "666", "", "", T + 5).is_err(), "the fifth, empty");
        let err = b.pair_verify("telegram", "666", "", &code, T + 6).unwrap_err();
        assert!(err.message.contains("disabled for 10 more minute"), "{}", err.message);
        assert!(b.pair_verify("telegram", "42", "", &code, T + 7).is_ok(), "another account still pairs");
        let later = T + 5 + 600_000;
        let (code, _) = b.pair("telegram", later).unwrap();
        assert!(b.pair_verify("telegram", "666", "", &code, later + 1).is_ok());
        let log = b.log(100).unwrap();
        assert_eq!(log.len(), 8, "every attempt is audited");
        assert_eq!(log[7]["result"], "paired");
        assert!(log.iter().all(|e| !e.to_string().contains(&code)), "codes never reach the log");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_code_holds_until_its_last_millisecond_and_near_misses_keep_it() {
        let b = scratch();
        let (code, expires) = b.pair("telegram", T).unwrap();
        let near = [String::new(), code[..7].to_string(), format!("{code}A"), format!("{code} 2")];
        for wrong in &near {
            assert!(b.pair_verify("telegram", "42", "", wrong, T + 1).is_err(), "{wrong:?}");
        }
        let err = b.pair_verify("telegram", "", "", &code, T + 1).unwrap_err();
        assert_eq!(err.message, "no user id", "not a wrong code: no fifth strike");
        let me = b.pair_verify("telegram", "42", "", &code.to_lowercase(), expires - 1).unwrap();
        assert_eq!(me.paired_at_ms, T + 599_999);
        // A good code clears the strikes: four more wrong ones don't block.
        let (code, _) = b.pair("telegram", T).unwrap();
        for n in 1..=4 {
            assert!(b.pair_verify("telegram", "43", "", "AAAAAAAA", T + n).is_err());
        }
        assert!(b.pair_verify("telegram", "43", "", &code, T + 5).is_ok());
        let log = b.log(100).unwrap();
        assert_eq!(log.len(), 11, "every attempt, the no-user one too");
        assert!(log.iter().all(|e| !e.to_string().contains(&near[1])), "typed codes never reach the log");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn the_block_lifts_at_exactly_ten_minutes() {
        let b = scratch();
        let (code, _) = b.pair("telegram", T).unwrap();
        for _ in 0..5 {
            assert!(b.pair_verify("telegram", "666", "", "AAAAAAAA", T).is_err());
        }
        let err = b.pair_verify("telegram", "666", "", &code, T + 599_999).unwrap_err();
        assert!(err.message.contains("disabled for 1 more minute"), "{}", err.message);
        let (code, _) = b.pair("telegram", T + 600_000).unwrap();
        assert!(b.pair_verify("telegram", "666", "", &code, T + 600_000).is_ok());
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn unpair_all_while_locked_keeps_the_lock() {
        let b = scratch();
        for user in ["1", "2"] {
            let (code, _) = b.pair("telegram", T).unwrap();
            b.pair_verify("telegram", user, "", &code, T).unwrap();
        }
        b.set_locked(true).unwrap();
        assert_eq!(b.unpair(None).unwrap(), 2);
        assert!(b.locked().unwrap(), "unpairing does not unlock");
        assert!(b.pair("telegram", T).is_err());
        b.set_locked(false).unwrap();
        assert!(b.identities().unwrap().is_empty());
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_corrupt_or_truncated_state_file_pairs_no_one() {
        let b = scratch();
        std::fs::create_dir_all(&b.dir).unwrap();
        for bad in [
            "",
            "{",
            r#"{"identities": ["#,
            "null",
            "\0\0\0\0",
            r#"{"identities": [{"id": 1}]}"#,
            r#"{"pending_web": "ABCDEFGH"}"#,
            r#"{"pending_web": {"code": "ABCDEFGH", "transport": "web"}}"#,
        ] {
            std::fs::write(b.dir.join("state.json"), bad).unwrap();
            assert!(b.identities().is_err(), "{bad:?}");
            assert!(b.locked().is_err(), "{bad:?}");
            assert!(b.pair("telegram", T).is_err(), "{bad:?}");
            assert!(b.pair_verify("telegram", "42", "", "ABCDEFGH", T).is_err(), "{bad:?}");
            assert_eq!(std::fs::read_to_string(b.dir.join("state.json")).unwrap(), bad, "left as it was");
        }
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn pairing_with_an_unwritable_audit_log_pairs_no_one() {
        let b = scratch();
        let (code, _) = b.pair("telegram", T).unwrap();
        std::fs::create_dir(b.dir.join("audit.jsonl")).unwrap();
        assert!(b.pair_verify("telegram", "42", "", &code, T).is_err());
        assert!(b.identities().unwrap().is_empty(), "an attempt the log can't keep must not pair");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn reset_moves_a_corrupt_state_aside_and_starts_empty() {
        let b = scratch();
        assert_eq!(b.reset(T).unwrap(), None, "nothing to move");
        std::fs::create_dir_all(&b.dir).unwrap();
        for (n, bad) in ["[]", "null", "42", "\"x\"", "{", r#"{"locked": "yes"}"#].into_iter().enumerate() {
            std::fs::write(b.dir.join("state.json"), bad).unwrap();
            let err = b.identities().unwrap_err();
            assert!(err.message.contains("run `h0x-core bridge reset`"), "{bad}: {}", err.message);
            let at = T + n as u64;
            let aside = b.reset(at).unwrap().unwrap();
            assert_eq!(aside, b.dir.join(format!("state.json.bad-{at}")));
            assert_eq!(std::fs::read_to_string(&aside).unwrap(), bad, "kept as it was");
            assert!(b.identities().unwrap().is_empty() && !b.locked().unwrap(), "{bad}");
        }
        let (code, _) = b.pair("telegram", T).unwrap();
        b.pair_verify("telegram", "42", "", &code, T).unwrap();
        b.reset(T + 100).unwrap();
        assert!(b.identities().unwrap().is_empty(), "a good state can be reset too");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn unpair_one_or_all() {
        let b = scratch();
        for user in ["1", "2", "3"] {
            let (code, _) = b.pair("telegram", T).unwrap();
            b.pair_verify("telegram", user, "", &code, T).unwrap();
        }
        assert_eq!(b.unpair(Some(2)).unwrap(), 1);
        assert_eq!(b.unpair(Some(2)).unwrap_err().kind, "not_found");
        let ids: Vec<u32> = b.identities().unwrap().iter().map(|i| i.id).collect();
        assert_eq!(ids, [1, 3]);
        assert_eq!(b.unpair(None).unwrap(), 2);
        assert_eq!(b.unpair(None).unwrap(), 0);
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_lock_stops_pairing_and_drops_the_code() {
        let b = scratch();
        assert!(!b.locked().unwrap(), "nothing on disk: unlocked");
        let (code, _) = b.pair("telegram", T).unwrap();
        b.set_locked(true).unwrap();
        assert!(b.pair("telegram", T).is_err());
        assert!(b.pair_verify("telegram", "42", "", &code, T).is_err());
        b.set_locked(false).unwrap();
        assert!(b.pair_verify("telegram", "42", "", &code, T).is_err(), "locking dropped the code");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn state_and_audit_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let b = scratch();
        let (code, _) = b.pair("telegram", T).unwrap();
        b.pair_verify("telegram", "42", "", &code, T).unwrap();
        let mode = |name: &str| std::fs::metadata(b.dir.join(name)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("state.json"), mode("audit.jsonl"), mode(".")), (0o600, 0o600, 0o700));
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_spaces_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let b = scratch();
        b.set_spaces(br#"[{"name":"a","folder":"/x"}]"#).unwrap();
        let mode = std::fs::metadata(b.dir.join("spaces.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn spaces_are_unset_until_stored_and_a_damaged_file_reads_as_none() {
        let b = scratch();
        assert!(b.spaces().is_empty());
        std::fs::create_dir_all(&b.dir).unwrap();
        std::fs::write(b.dir.join("spaces.json"), "{oops").unwrap();
        assert!(b.spaces().is_empty());
        assert_eq!(b.set_spaces(br#"[{"name":"a","folder":"/x"}]"#).unwrap(), 1);
        assert_eq!(b.spaces(), [Space { name: "a".into(), folder: "/x".into() }]);
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_store_that_cannot_be_written_keeps_the_old_spaces() {
        let b = scratch();
        b.set_spaces(br#"[{"name":"old","folder":"C:\\work"}]"#).unwrap();
        // The new list's temporary file can't be made: a folder with something in it is in its way.
        let blocked = b.dir.join("spaces.json.tmp");
        std::fs::create_dir_all(blocked.join("inside")).unwrap();
        assert!(b.set_spaces(br#"[{"name":"new","folder":"/new"}]"#).is_err());
        assert_eq!(b.spaces(), [Space { name: "old".into(), folder: r"C:\work".into() }]);
        std::fs::remove_dir_all(&blocked).unwrap();
        assert_eq!(b.set_spaces(br#"[{"name":"new","folder":"/new"}]"#).unwrap(), 1);
        assert_eq!(b.spaces()[0].name, "new");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_windows_style_config_folder_holds_the_bridge() {
        let root = std::env::temp_dir().join(format!("h0x-core-bridge-{}", crate::platform::random_hex()));
        let config = root.join(r"AppData\Roaming").join("h0x-core").join("config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[bridge]\nrate_limit = 3\nnotice_quiet = 2.5\n").unwrap();
        let paths = crate::paths::Paths {
            socket: root.join("s.sock"),
            holder_socket: root.join("h.sock"),
            state: root.join("state"),
            config: config.clone(),
        };
        let b = Bridge::open(&paths).unwrap();
        assert_eq!(b.dir, config.parent().unwrap().join("bridge"));
        assert_eq!((b.config.rate_limit(), b.config.notice_quiet_ms()), (3, 2500));
        b.pair("telegram", T).unwrap();
        assert!(b.dir.join("state.json").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod audit_and_pairing_tests {
    use super::*;

    const T: u64 = 1_000_000;

    fn fill_audit(b: &Bridge, bytes: u64) {
        std::fs::create_dir_all(&b.dir).unwrap();
        std::fs::write(b.dir.join("audit.jsonl"), vec![b'x'; usize::try_from(bytes).unwrap()]).unwrap();
    }

    #[test]
    fn the_audit_log_rotates_exactly_at_its_size_limit() {
        let b = scratch();
        fill_audit(&b, AUDIT_MAX - 1);
        b.audit(json!({"n": 1})).unwrap();
        assert!(!b.dir.join("audit.jsonl.1").exists(), "one byte under the limit: no rotation");
        let size = std::fs::metadata(b.dir.join("audit.jsonl")).unwrap().len();
        assert!(size >= AUDIT_MAX, "the entry was appended: {size}");

        b.audit(json!({"n": 2})).unwrap();
        let old = std::fs::metadata(b.dir.join("audit.jsonl.1")).unwrap().len();
        assert_eq!(old, size, "the full log moved aside whole");
        assert_eq!(b.log(10).unwrap(), [json!({"n": 2})], "a new log starts with the new entry");

        fill_audit(&b, AUDIT_MAX);
        b.audit(json!({"n": 3})).unwrap();
        let second = std::fs::read(b.dir.join("audit.jsonl.1")).unwrap();
        assert_eq!(second.len() as u64, AUDIT_MAX, "exactly at the limit rotates, replacing the older .1");
        assert_eq!(b.log(10).unwrap(), [json!({"n": 3})]);
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn wrong_web_codes_never_count_against_chat_pairing_and_chat_failures_never_block_web() {
        let b = scratch();
        b.pair("web", T).unwrap();
        for n in 0..10 {
            assert!(b.pair_verify("web", &format!("u{n}"), "", "AAAAAAAA", T + n).is_err());
        }
        let (chat, _) = b.pair("telegram", T + 20).unwrap();
        assert!(b.pair_verify("telegram", "42", "", &chat, T + 21).is_ok(), "no block from web guesses");

        let (web, _) = b.pair("web", T + 30).unwrap();
        for n in 0..5 {
            assert!(b.pair_verify("telegram", "666", "", "AAAAAAAA", T + 40 + n).is_err());
        }
        let err = b.pair_verify("telegram", "666", "", "AAAAAAAA", T + 50).unwrap_err();
        assert!(err.message.contains("disabled"), "that chat account is refused: {}", err.message);
        assert!(b.pair_verify("web", "u99", "", &web, T + 51).is_ok(), "web verify is not");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_full_audit_log_that_cannot_be_moved_aside_refuses_the_entry_and_keeps_the_log() {
        let b = scratch();
        fill_audit(&b, AUDIT_MAX);
        std::fs::create_dir(b.dir.join("audit.jsonl.1")).unwrap();
        assert!(b.audit(json!({"n": 1})).is_err(), "the old slot is not a file: an error, not a lost log");
        assert_eq!(std::fs::metadata(b.dir.join("audit.jsonl")).unwrap().len(), AUDIT_MAX, "the full log is untouched");
        assert!(b.dir.join("audit.jsonl.1").is_dir());
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_read_only_old_audit_log_never_costs_the_current_one() {
        let b = scratch();
        fill_audit(&b, AUDIT_MAX);
        let old = b.dir.join("audit.jsonl.1");
        std::fs::write(&old, b"older").unwrap();
        let mut perms = std::fs::metadata(&old).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&old, perms).unwrap();
        match b.audit(json!({"n": 1})) {
            Ok(()) => {
                assert_eq!(std::fs::metadata(&old).unwrap().len(), AUDIT_MAX, "the full log replaced the older one");
                assert_eq!(b.log(10).unwrap(), [json!({"n": 1})]);
            }
            Err(_) => {
                assert_eq!(std::fs::metadata(b.dir.join("audit.jsonl")).unwrap().len(), AUDIT_MAX, "nothing lost");
                assert_eq!(std::fs::read(&old).unwrap(), b"older");
            }
        }
        if let Ok(meta) = std::fs::metadata(&old) {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(&old, perms).unwrap();
        }
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    fn failure(now: u64, who: &str) -> Value {
        json!({"time_ms": now, "identity": who, "command": "auth", "result": "refused: wrong"})
    }

    #[test]
    fn five_failures_a_minute_are_verbatim_and_the_minute_ends_exactly_sixty_seconds_after_it_began() {
        let b = scratch();
        for n in 0..FAILURE_LINES {
            b.audit_failed(failure(T + u64::from(n), "web:203.0.113.1")).unwrap();
        }
        assert_eq!(b.log(100).unwrap().len(), 5, "the first five are lines");
        b.audit_failed(failure(T + FAILURE_WINDOW_MS - 1, "web:203.0.113.2")).unwrap();
        b.audit_failed(failure(T - 30_000, "web:203.0.113.2")).unwrap();
        assert_eq!(b.log(100).unwrap().len(), 5, "the last millisecond, and a clock gone back, are the same minute");
        b.audit_failed(failure(T + FAILURE_WINDOW_MS, "web:203.0.113.3")).unwrap();
        let log = b.log(100).unwrap();
        assert_eq!(log.len(), 7, "{log:?}");
        assert_eq!(
            log[5],
            json!({"time_ms": T + FAILURE_WINDOW_MS, "identity": "unauthenticated", "command": "failed-attempts",
                "result": "2 more failed attempts from 1 sources in the last minute"})
        );
        assert_eq!(log[6], failure(T + FAILURE_WINDOW_MS, "web:203.0.113.3"), "a new minute: verbatim again");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn exactly_five_failures_leave_no_summary_line() {
        let b = scratch();
        for n in 0..FAILURE_LINES {
            b.audit_failed(failure(T, &format!("web:203.0.113.{n}"))).unwrap();
        }
        b.audit(json!({"time_ms": T + 10 * FAILURE_WINDOW_MS, "identity": "web:me", "result": "ok"})).unwrap();
        let log = b.log(100).unwrap();
        assert_eq!(log.len(), 6, "{log:?}");
        assert!(log.iter().all(|e| e["command"] != "failed-attempts"), "nothing was held back: {log:?}");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_held_back_flood_is_summarised_at_the_next_write_however_late_and_successes_stay_verbatim() {
        let b = scratch();
        let (code, _) = b.pair("web", T).unwrap();
        for n in 0..40 {
            assert!(b.pair_verify("web", &format!("u{}", n % 3), "", "WRONGWRONG", T + n).is_err());
        }
        // A good code in the middle of the flood: its line is written, and the summary is not due yet.
        assert!(b.pair_verify("web", "me", "", &code, T + 100).is_ok());
        let log = b.log(100).unwrap();
        assert_eq!(log.len(), 6, "{log:?}");
        assert_eq!(log[5]["result"], "paired");
        assert_eq!(log[5]["identity"], "web:me");
        // Ten quiet minutes later the next failure brings the summary first, dated then.
        let late = T + 10 * FAILURE_WINDOW_MS;
        assert!(b.pair_verify("web", "u9", "", "WRONGWRONG", late).is_err());
        let log = b.log(100).unwrap();
        assert_eq!(log.len(), 8, "{log:?}");
        assert_eq!(log[6]["command"], "failed-attempts");
        assert_eq!(log[6]["time_ms"], late);
        assert_eq!(log[6]["result"], "35 more failed attempts from 3 sources in the last minute");
        assert_eq!((log[7]["identity"].as_str(), log[7]["command"].as_str()), (Some("web:u9"), Some("pair")));
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn the_summary_counts_sources_up_to_its_cap_and_marks_more_with_a_plus() {
        let summary = |distinct: usize, attempts: usize| {
            let b = scratch();
            for n in 0..FAILURE_LINES {
                b.audit_failed(failure(T, &format!("first:{n}"))).unwrap();
            }
            for n in 0..attempts {
                b.audit_failed(failure(T + 1, &format!("web:{}", n % distinct))).unwrap();
            }
            b.audit(json!({"time_ms": T + FAILURE_WINDOW_MS, "identity": "web:me", "result": "ok"})).unwrap();
            let log = b.log(2).unwrap();
            std::fs::remove_dir_all(&b.dir).unwrap();
            assert_eq!(log[1]["identity"], "web:me", "the success comes after its summary");
            log[0]["result"].as_str().unwrap().to_string()
        };
        assert_eq!(summary(1023, 1023), "1023 more failed attempts from 1023 sources in the last minute");
        assert_eq!(summary(5000, 5000), "5000 more failed attempts from 1024+ sources in the last minute");
        assert_eq!(summary(2, 3000), "3000 more failed attempts from 2 sources in the last minute");
    }
}

#[cfg(test)]
mod state_and_guess_tests {
    use super::*;

    const T: u64 = 1_000_000;

    #[test]
    fn a_writer_waits_for_the_one_before_it_and_keeps_its_change() {
        let b = scratch();
        let other = Bridge::at(b.dir.clone(), BridgeConfig::default());
        let held = b.exclusive().unwrap();
        let writer = std::thread::spawn(move || other.pair("telegram", T));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!writer.is_finished(), "it waits while the state is held");
        let mut st = b.load().unwrap();
        assert!(st.pending.is_none(), "and has written nothing yet");
        st.last_id = 7;
        b.save(&st).unwrap();
        drop(held);
        let (code, _) = writer.join().unwrap().unwrap();
        let me = b.pair_verify("telegram", "42", "", &code, T).unwrap();
        assert_eq!(me.id, 8, "the change made while it waited is still there");
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_killed_writer_leaves_no_lock_behind() {
        const DIR: &str = "H0X_TEST_HELD_STATE";
        if let Some(dir) = std::env::var_os(DIR) {
            let b = Bridge::at(dir.into(), BridgeConfig::default());
            let _held = b.exclusive().unwrap();
            std::fs::write(b.dir.join("ready"), b"").unwrap();
            std::thread::sleep(std::time::Duration::from_secs(60));
            return;
        }
        let b = scratch();
        let name = "bridge::state_and_guess_tests::a_killed_writer_leaves_no_lock_behind";
        let mut writer = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads", "1"])
            .env(DIR, &b.dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let began = std::time::Instant::now();
        while !b.dir.join("ready").exists() && began.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let probe = std::fs::OpenOptions::new().write(true).open(b.dir.join("state.lock"));
        let held = probe.as_ref().is_ok_and(|file| !crate::platform::try_lock(file));
        drop(probe);
        writer.kill().unwrap();
        writer.wait().unwrap();
        assert!(held, "the other process held the state");
        let began = std::time::Instant::now();
        b.pair("telegram", T).unwrap();
        assert!(began.elapsed().as_secs() < 3, "{:?}", began.elapsed());
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    /// `n` wrong codes at `now`, at most four from any one account.
    fn wrong(b: &Bridge, n: usize, now: u64) {
        for i in 0..n {
            let err = b.pair_verify("telegram", &format!("9{}", i / 4), "", "AAAAAAAA", now).unwrap_err();
            assert_eq!(err.message, "wrong or expired code", "no account of these is refused");
        }
    }

    #[test]
    fn the_fiftieth_wrong_code_ends_the_live_code_and_the_forty_ninth_does_not() {
        for (guesses, pairs) in [(49, true), (50, false)] {
            let b = scratch();
            let (code, _) = b.pair("telegram", T).unwrap();
            wrong(&b, guesses, T);
            assert_eq!(b.pair_verify("telegram", "42", "", &code, T).is_ok(), pairs, "after {guesses}");
            std::fs::remove_dir_all(&b.dir).unwrap();
        }
    }

    #[test]
    fn a_new_code_starts_at_zero_and_fifty_chat_guesses_leave_a_web_link_alone() {
        let b = scratch();
        b.pair("telegram", T).unwrap();
        wrong(&b, 49, T);
        let (code, _) = b.pair("telegram", T + 1).unwrap();
        // Other accounts than before, so none of them reaches its own limit.
        for i in 0..49 {
            assert!(b.pair_verify("telegram", &format!("8{}", i / 4), "", "", T + 1).is_err());
        }
        assert!(b.pair_verify("telegram", "42", "", &code, T + 1).is_ok(), "49 of its own, not 98");
        std::fs::remove_dir_all(&b.dir).unwrap();

        let b = scratch();
        let (link, _) = b.pair("web", T).unwrap();
        wrong(&b, 50, T);
        assert!(b.pair_verify("web", "u1", "", &link, T).is_ok());
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_full_table_of_accounts_neither_grows_nor_lets_a_guess_go_uncounted() {
        let b = scratch();
        let (code, _) = b.pair("telegram", T).unwrap();
        let mut st = b.load().unwrap();
        let until = T + BLOCK_MS;
        st.strikes = (0..ACCOUNTS).map(|n| (format!("telegram:full{n}"), (0, until))).collect();
        b.save(&st).unwrap();
        for _ in 0..CODE_GUESSES - 1 {
            assert!(b.pair_verify("telegram", "newcomer", "", "AAAAAAAA", T).is_err());
        }
        let st = b.load().unwrap();
        assert_eq!((st.strikes.len(), st.failures), (ACCOUNTS, CODE_GUESSES - 1), "bounded, and all were counted");
        let err = b.pair_verify("telegram", "full0", "", &code, until - 1).unwrap_err();
        assert!(err.message.contains("disabled for 1 more minute"), "still refused: {}", err.message);
        assert!(b.pair_verify("telegram", "newcomer", "", "AAAAAAAA", T).is_err());
        assert!(b.pair_verify("telegram", "42", "", &code, T).is_err(), "the fiftieth ended the code");

        // The moment those refusals end there is room again, for this account's own count.
        for n in 1..=WRONG_CODES {
            let err = b.pair_verify("telegram", "newcomer", "", "AAAAAAAA", until).unwrap_err();
            assert_eq!(err.message, "wrong or expired code", "try {n}");
        }
        let err = b.pair_verify("telegram", "newcomer", "", "AAAAAAAA", until).unwrap_err();
        assert!(err.message.contains("disabled for 10 more minute"), "{}", err.message);
        assert_eq!(b.load().unwrap().strikes.len(), 1);
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn a_chat_code_and_a_web_code_live_side_by_side_until_a_lock() {
        let b = scratch();
        let new = |transport: &str| b.pair(transport, T).unwrap().0;
        let pairs = |transport: &str, user: &str, code: &str| b.pair_verify(transport, user, "", code, T).is_ok();
        let (old_web, old_chat, web, chat) = (new("web"), new("telegram"), new("web"), new("telegram"));
        assert!(!pairs("telegram", "1", &old_chat) && !pairs("web", "a", &old_web), "a new one replaces its own kind");
        assert!(!pairs("telegram", "1", &web) && !pairs("web", "a", &chat), "neither opens the other's door");
        assert!(pairs("web", "a", &web) && pairs("telegram", "1", &chat));

        let (web, chat) = (new("web"), new("telegram"));
        wrong(&b, 50, T);
        assert!(!pairs("telegram", "2", &chat), "fifty wrong chat codes end the chat code");
        assert!(pairs("web", "b", &web), "and not the web code");

        let (web, chat) = (new("web"), new("telegram"));
        b.set_locked(true).unwrap();
        b.set_locked(false).unwrap();
        assert!(!pairs("telegram", "2", &chat) && !pairs("web", "c", &web), "a lock clears both");
        assert_eq!(b.identities().unwrap().len(), 3);
        std::fs::remove_dir_all(&b.dir).unwrap();
    }

    #[test]
    fn the_state_of_an_older_core_keeps_its_pairings_whichever_code_was_live() {
        for transport in ["telegram", "web"] {
            let b = scratch();
            std::fs::create_dir_all(&b.dir).unwrap();
            let me = json!({"id": 3, "transport": "telegram", "user_id": "42", "label": "vijay", "paired_at_ms": 5});
            let live = json!({"code": "ABCDEFGH", "transport": transport, "expires_ms": T + 1});
            let state = json!({"identities": [me], "last_id": 3, "pending": live});
            std::fs::write(b.dir.join("state.json"), state.to_string()).unwrap();
            assert_eq!(b.identities().unwrap()[0].user_id, "42", "{transport}");
            let paired = b.pair_verify("telegram", "7", "", "ABCDEFGH", T);
            assert_eq!(paired.is_ok(), transport == "telegram", "a web code never pairs a chat account");
            let (code, _) = b.pair(transport, T).unwrap();
            b.pair_verify(transport, "8", "", &code, T).unwrap();
            let users: Vec<String> = b.identities().unwrap().into_iter().map(|i| i.user_id).collect();
            assert_eq!((users[0].as_str(), users.last().unwrap().as_str()), ("42", "8"), "{transport}");
            std::fs::remove_dir_all(&b.dir).unwrap();
        }
    }

    #[test]
    fn a_state_file_from_before_accounts_were_counted_still_pairs() {
        let b = scratch();
        std::fs::create_dir_all(&b.dir).unwrap();
        std::fs::write(b.dir.join("state.json"), format!(r#"{{"failures": 4, "blocked_until_ms": {}}}"#, T * 2))
            .unwrap();
        let (code, _) = b.pair("telegram", T).unwrap();
        assert!(b.pair_verify("telegram", "42", "", &code, T).is_ok());
        std::fs::remove_dir_all(&b.dir).unwrap();
    }
}
