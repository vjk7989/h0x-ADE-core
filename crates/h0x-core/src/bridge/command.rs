//! What a paired account can ask for, and how each request runs against the core.

use super::{Bridge, Identity, code, failed, redact};
use crate::cli::output::{cwd, status};
use crate::rpc::RpcError;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Write;

/// Most lines one read returns.
const MAX_LINES: usize = 200;
const CONFIRM_MS: u64 = 2 * 60_000;
const WINDOW_MS: u64 = 60_000;

/// Who sent a command: the transport, and the account's id there.
#[derive(Clone, Debug, PartialEq)]
pub struct Sender {
    pub transport: String,
    pub user_id: String,
}

impl Sender {
    fn key(&self) -> String {
        format!("{}:{}", self.transport, self.user_id)
    }
}

/// The keys a remote person can press.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Enter,
    Esc,
    CtrlC,
    Up,
    Down,
    Left,
    Right,
    Y,
    N,
}

impl Key {
    /// Its name for `terminal.keys`.
    pub fn name(self) -> &'static str {
        match self {
            Key::Enter => "enter",
            Key::Esc => "esc",
            Key::CtrlC => "ctrl+c",
            Key::Up => "up",
            Key::Down => "down",
            Key::Left => "left",
            Key::Right => "right",
            Key::Y => "y",
            Key::N => "n",
        }
    }

    /// A key a person typed (`enter`, `Esc`, `ctrl+c`, `up`, `y`...), else None.
    pub fn parse(word: &str) -> Option<Key> {
        let all = [Key::Enter, Key::Esc, Key::CtrlC, Key::Up, Key::Down, Key::Left, Key::Right, Key::Y, Key::N];
        let word = word.to_ascii_lowercase();
        let word = match word.as_str() {
            "return" => "enter",
            "escape" => "esc",
            "ctrl-c" | "^c" => "ctrl+c",
            other => other,
        };
        all.into_iter().find(|k| k.name() == word)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Live terminals: address, name, agent, folder, status.
    List,
    /// Live and finished terminals, as data for a frontend's buttons.
    Sessions,
    /// The last `lines` lines of a terminal (1-200), redacted.
    Read {
        terminal: String,
        lines: usize,
    },
    /// Paste text and press enter.
    Send {
        terminal: String,
        text: String,
    },
    Keys {
        terminal: String,
        keys: Vec<Key>,
    },
    /// Answer the prompt a terminal is blocked on: yes. `prompt_sha256` is the lowercase hex
    /// SHA-256 of the prompt text this core listed for it (`Session::msg`): when given and the
    /// prompt has changed since, nothing is pressed. A client that sends none gets the old
    /// behaviour: the keys go to whatever prompt is up when the command runs.
    Approve {
        terminal: String,
        prompt_sha256: Option<String>,
    },
    /// Answer it: no.
    Deny {
        terminal: String,
    },
    /// Press the stop key and report what happened.
    Interrupt {
        terminal: String,
    },
    /// Start an agent, template or shell command in a folder (a full path here).
    Run {
        folder: String,
        command: String,
    },
    Kill {
        terminal: String,
    },
    /// Refuse every remote command until `h0x-core bridge unlock` on this machine.
    Lock,
    /// Run what a `NeedsConfirm` reply described.
    Confirm {
        token: String,
    },
}

impl Command {
    fn terminal(&self) -> Option<&str> {
        match self {
            Command::Read { terminal, .. }
            | Command::Send { terminal, .. }
            | Command::Keys { terminal, .. }
            | Command::Approve { terminal, .. }
            | Command::Deny { terminal }
            | Command::Interrupt { terminal }
            | Command::Kill { terminal } => Some(terminal),
            Command::List | Command::Sessions | Command::Run { .. } | Command::Lock | Command::Confirm { .. } => None,
        }
    }

    /// What the audit log keeps: never a whole text, never a token.
    fn audit(&self) -> Value {
        let word = match self {
            Command::List => "list",
            Command::Sessions => "sessions",
            Command::Read { .. } => "read",
            Command::Send { .. } => "send",
            Command::Keys { .. } => "keys",
            Command::Approve { .. } => "approve",
            Command::Deny { .. } => "deny",
            Command::Interrupt { .. } => "interrupt",
            Command::Run { .. } => "run",
            Command::Kill { .. } => "kill",
            Command::Lock => "lock",
            Command::Confirm { .. } => "confirm",
        };
        let mut entry = json!({"command": word});
        if let Some(terminal) = self.terminal() {
            entry["terminal"] = brief(terminal).into();
        }
        match self {
            Command::Send { text, .. } | Command::Run { command: text, .. } => {
                entry["text"] = brief(text).into();
                entry["chars"] = text.chars().count().into();
            }
            _ => {}
        }
        match self {
            Command::Run { folder, .. } => entry["folder"] = brief(folder).into(),
            Command::Keys { keys, .. } => entry["keys"] = keys.iter().map(|k| k.name()).collect(),
            Command::Read { lines, .. } => entry["lines"] = (*lines).into(),
            _ => {}
        }
        entry
    }
}

/// One terminal as a frontend lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub address: String,
    pub name: String,
    pub agent: String,
    pub folder: String,
    pub status: String,
    pub live: bool,
    /// What a blocked program waits on (`permission`, `question`, ...), if it says.
    pub kind: Option<String>,
    /// The program's own status message (redacted).
    pub msg: String,
}

#[derive(Debug, PartialEq)]
pub enum Reply {
    /// It ran: what happened (redacted).
    Done(String),
    /// Every terminal, live and finished, and the computers that did not answer (redacted).
    Sessions(Vec<Session>, Vec<String>),
    /// Destructive: `Command::Confirm { token }` from the same account within
    /// 2 minutes runs `what`. Single use.
    NeedsConfirm {
        token: String,
        what: String,
    },
    /// This account isn't paired.
    NotPaired,
    /// Remote control is locked.
    Locked,
    RateLimited {
        retry_secs: u64,
    },
    /// The core refused it, or it made no sense (redacted).
    Failed(String),
}

impl Reply {
    fn word(&self) -> &'static str {
        match self {
            Reply::Done(_) | Reply::Sessions(..) => "done",
            Reply::NeedsConfirm { .. } => "needs_confirm",
            Reply::NotPaired => "not_paired",
            Reply::Locked => "locked",
            Reply::RateLimited { .. } => "rate_limited",
            Reply::Failed(_) => "failed",
        }
    }
}

/// One core call, decided: what it does in words.
pub(super) struct Planned {
    method: &'static str,
    params: Value,
    what: String,
    /// An approve or deny: its terminal is checked again when it runs, against
    /// the prompt and the program [`seen`] when it was asked.
    answer: Option<(String, String)>,
    /// The terminal was blocked when this was planned: it must still be when it runs.
    was_blocked: bool,
    /// A send or keys: the program in front when it was asked, checked again when it runs.
    front: Option<String>,
}

/// A destructive command waiting for its confirmation. It is void once the
/// account is unpaired or paired again (a new identity), or after any lock
/// (ADR-061 addendum).
pub(super) struct Waiting {
    identity: Identity,
    locks: u64,
    planned: Planned,
    expires_ms: u64,
}

/// The file name, without `.exe`, of what runs in the terminal now: its
/// foreground program, else the program it was started with.
fn program_name(t: &Value) -> &str {
    let program = [&t["foreground"]["name"], &t["foreground"]["argv"][0], &t["argv"][0]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    crate::foreground::short_name(program)
}

/// Whether what runs in the terminal now is a plain shell.
fn at_shell(t: &Value) -> bool {
    crate::foreground::is_shell(program_name(t))
}

/// The agent of the resume table in front, going by the foreground's
/// arguments, or with no foreground by those the terminal was started with.
fn known_agent(t: &Value) -> Option<String> {
    let argv = match &t["foreground"] {
        Value::Null => &t["argv"],
        front => &front["argv"],
    };
    let argv = Vec::<String>::deserialize(argv).ok()?;
    if let Some(run) = crate::sessions::detect(&argv, 0) {
        return Some(run.agent);
    }
    // Installed with npm on Windows, an agent is `node <package>/<script>`.
    let [program, script, ..] = argv.as_slice() else { return None };
    let program = program.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    if !["node", "node.exe", "nodejs", "bun"].contains(&program.as_str()) {
        return None;
    }
    let script = script.replace('\\', "/").to_ascii_lowercase();
    [("/node_modules/@anthropic-ai/claude-code/", "claude"), ("/node_modules/@google/gemini-cli/", "gemini")]
        .into_iter()
        .find(|(package, _)| script.contains(package))
        .map(|(_, agent)| agent.into())
}

/// What a remote person is told runs in the terminal: a known agent by the
/// name it reports, else by the one found; any other program by its own.
pub(super) fn label(t: &Value) -> String {
    match known_agent(t) {
        Some(found) => t["status"]["app"].as_str().filter(|app| !app.is_empty()).map_or(found, String::from),
        None => program_name(t).into(),
    }
}

/// The prompt and the program an approve or deny was asked about.
fn seen(t: &Value) -> (String, String) {
    (t["status"]["msg"].as_str().unwrap_or_default().into(), program_name(t).into())
}

/// A remote yes or no answers a blocked terminal only when it asks for a permission. A
/// question or a sign-in is the person's to answer in the terminal; a missing or unknown
/// kind counts as one of those. The key goes to the whole terminal, so a pending question
/// in any record, root or child, refuses it. (Not blocked: nothing here to refuse.)
fn answerable(t: &Value, address: &str) -> Result<(), RpcError> {
    let children = t["records"].as_object().into_iter().flat_map(|r| r.values());
    for status in std::iter::once(&t["status"]).chain(children) {
        if status["state"] != "blocked" {
            continue;
        }
        let asks = match status["kind"].as_str() {
            Some("permission") => continue,
            Some("question") => "a question",
            Some("auth") => "a sign-in",
            _ => "a request of unknown kind",
        };
        return Err(failed(format!("{address} is blocked on {asks}: answer it in the terminal, not from here")));
    }
    Ok(())
}

/// The hash `Command::Approve` takes for a status message: of the text as a client is shown it.
pub(super) fn prompt_hash(msg: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(redact(msg).as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Refuses an approve whose `expected` hash (lowercase hex SHA-256) is not that of the prompt
/// text the terminal shows now: the text a client was shown (`Session::msg`, redacted).
fn check_prompt(expected: &str, t: &Value, address: &str) -> Result<(), RpcError> {
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(RpcError::invalid_params("prompt_sha256 must be 64 lower-case hex digits"));
    }
    if prompt_hash(t["status"]["msg"].as_str().unwrap_or_default()) != expected {
        return Err(RpcError::new(
            "prompt_changed",
            format!("prompt_changed: the prompt in {address} is not the one you saw; nothing was pressed"),
            "list the sessions again",
        ));
    }
    Ok(())
}

/// A text for the log: redacted, then cut short.
fn brief(text: &str) -> String {
    let text = redact(text);
    match text.char_indices().nth(24) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

impl Bridge {
    /// Runs one command from `from` against the core `call` reaches: rate
    /// limit, then the allow-list, then the lock. Every command that gets
    /// past the rate limit is audited; none runs when the log can't be written.
    pub fn execute(
        &mut self,
        call: &impl Fn(&str, Value) -> Result<Value, RpcError>,
        from: &Sender,
        command: Command,
        now: u64,
    ) -> Reply {
        let key = from.key();
        if let Err(retry_secs) = self.admit(&key, now) {
            return Reply::RateLimited { retry_secs };
        }
        // A summary of held-back failures that is due goes before this command's line.
        if let Err(e) = self.settle(&mut self.failures.lock().unwrap(), now) {
            return Reply::Failed(format!("the audit log can't be written: {}", e.message));
        }
        let mut log = match self.rotate_audit(super::AUDIT_MAX).and_then(|()| self.audit_file()) {
            Ok(file) => file,
            Err(e) => return Reply::Failed(format!("the audit log can't be written: {e}")),
        };
        let (reply, what) = match self.load() {
            Err(e) => (Reply::Failed(e.message), None),
            Ok(st) => match st.identities.iter().find(|i| i.transport == from.transport && i.user_id == from.user_id) {
                None => (Reply::NotPaired, None),
                Some(_) if st.locked => (Reply::Locked, None),
                Some(me) => {
                    let me = me.clone();
                    self.run(call, &me, st.locks, &command, now)
                }
            },
        };
        let mut entry = command.audit();
        (entry["time_ms"], entry["identity"], entry["result"]) = (now.into(), key.into(), reply.word().into());
        if let Some(what) = what {
            entry["what"] = what.into();
        }
        if let Reply::Failed(message) = &reply {
            entry["error"] = message.as_str().into();
        }
        match log.write_all(format!("{entry}\n").as_bytes()) {
            Ok(()) => reply,
            Err(e) => Reply::Failed(format!("{} ran, but the audit log can't be written: {e}", reply.word())),
        }
    }

    /// Room for one more command from `key` this minute, else seconds until there is.
    fn admit(&mut self, key: &str, now: u64) -> Result<(), u64> {
        let times = self.recent.entry(key.into()).or_default();
        while times.front().is_some_and(|t| now.saturating_sub(*t) >= WINDOW_MS) {
            times.pop_front();
        }
        if times.len() >= self.config.rate_limit() as usize {
            return Err(times.front().map_or(60, |t| (t + WINDOW_MS - now).div_ceil(1000)));
        }
        times.push_back(now);
        Ok(())
    }

    /// The reply, and for the log what a confirmation asks for or runs.
    fn run(
        &mut self,
        call: &impl Fn(&str, Value) -> Result<Value, RpcError>,
        me: &Identity,
        locks: u64,
        command: &Command,
        now: u64,
    ) -> (Reply, Option<String>) {
        let done = |result: Result<String, RpcError>| match result {
            Ok(text) => Reply::Done(redact(&text)),
            Err(e) => Reply::Failed(redact(&e.message)),
        };
        match command {
            Command::Lock => {
                self.tokens.clear();
                let locked = self.set_locked(true).map(|()| {
                    "locked: remote commands are refused until `h0x-core bridge unlock` on that machine".into()
                });
                (done(locked), None)
            }
            Command::List => (done(list(call)), None),
            Command::Sessions => {
                let missing = std::cell::Cell::new(Vec::new());
                let noting = |method: &str, params: Value| call(method, params).inspect(|r| missing.set(away(r)));
                match sessions(&noting) {
                    Ok(all) => (Reply::Sessions(all, missing.take()), None),
                    Err(e) => (Reply::Failed(redact(&e.message)), None),
                }
            }
            Command::Read { terminal, lines } => (done(read(call, terminal, *lines)), None),
            Command::Confirm { token } => match self.take(me, locks, token, now) {
                Some(planned) => {
                    let what = redact(&planned.what);
                    let still = still_as_asked(call, &planned);
                    (done(still.and_then(|()| perform(call, planned))), Some(what))
                }
                None => {
                    (Reply::Failed("no such confirmation: used, expired (2 minutes), voided or not yours".into()), None)
                }
            },
            command => match plan(call, command) {
                Err(e) => (Reply::Failed(redact(&e.message)), None),
                Ok((planned, false)) => (done(perform(call, planned)), None),
                Ok((planned, true)) => {
                    let token = code();
                    let what = redact(&planned.what);
                    self.tokens.retain(|_, w| now < w.expires_ms);
                    let waiting = Waiting { identity: me.clone(), locks, planned, expires_ms: now + CONFIRM_MS };
                    self.tokens.insert(token.clone(), waiting);
                    (Reply::NeedsConfirm { token, what: what.clone() }, Some(what))
                }
            },
        }
    }

    /// The command `token` holds, once, for the identity it was given to,
    /// if no lock came in between.
    fn take(&mut self, me: &Identity, locks: u64, token: &str, now: u64) -> Option<Planned> {
        let token = token.trim().to_ascii_uppercase();
        if self.tokens.get(&token)?.identity != *me {
            return None;
        }
        let waiting = self.tokens.remove(&token)?;
        (now < waiting.expires_ms && waiting.locks == locks).then_some(waiting.planned)
    }
}

fn list(call: &impl Fn(&str, Value) -> Result<Value, RpcError>) -> Result<String, RpcError> {
    let r = call("terminal.list", json!({}))?;
    let mut rows: Vec<String> = r["terminals"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let name = t["name"].as_str().map(|n| format!(" {n}")).unwrap_or_default();
            let address = t["address"].as_str().unwrap_or("?");
            format!("{address}{name} · {} · {} · {}", label(t), cwd(t).unwrap_or("?"), status(t).0)
        })
        .collect();
    if rows.is_empty() {
        rows.push("no live terminals".into());
    }
    rows.extend(away(&r));
    Ok(rows.join("\n"))
}

/// The computers whose terminals a `terminal.list` answer lacks, as "name is offline".
pub(super) fn away(r: &Value) -> Vec<String> {
    let machines = r["machines"].as_array().into_iter().flatten();
    machines
        .filter_map(|m| {
            let how = match m["state"].as_str() {
                Some("connected") if m["why"] == "not answering" => "not answering",
                Some("connected") => return None,
                _ => "offline",
            };
            Some(redact(&format!("{} is {how}", m["name"].as_str()?)))
        })
        .collect()
}

fn sessions(call: &impl Fn(&str, Value) -> Result<Value, RpcError>) -> Result<Vec<Session>, RpcError> {
    let r = call("terminal.list", json!({"all": true}))?;
    let text = |t: &Value, key: &str| redact(t[key].as_str().unwrap_or_default());
    Ok(r["terminals"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| Session {
            address: text(t, "address"),
            name: text(t, "name"),
            agent: redact(&label(t)),
            folder: redact(cwd(t).unwrap_or_default()),
            status: redact(&status(t).0),
            live: t["state"] == "live",
            kind: (t["state"] == "live" && t["status"]["state"] == "blocked")
                .then(|| t["status"]["kind"].as_str().map(redact))
                .flatten(),
            msg: text(&t["status"], "msg"),
        })
        .collect())
}

fn read(
    call: &impl Fn(&str, Value) -> Result<Value, RpcError>,
    terminal: &str,
    lines: usize,
) -> Result<String, RpcError> {
    let lines = lines.clamp(1, MAX_LINES);
    let r = call("terminal.read", json!({"terminal": terminal, "lines": lines}))?;
    // Blanked before it is cut: a key block may start above the lines shown.
    let text = redact(r["text"].as_str().unwrap_or_default());
    let text: Vec<&str> = text.trim_end().lines().collect();
    Ok(text[text.len().saturating_sub(lines)..].join("\n"))
}

/// The terminal may have changed since the person was asked.
fn still_as_asked(call: &impl Fn(&str, Value) -> Result<Value, RpcError>, planned: &Planned) -> Result<(), RpcError> {
    if planned.answer.is_none() && planned.front.is_none() {
        return Ok(());
    }
    let address = planned.params["terminal"].as_str().unwrap_or_default();
    let t = call("terminal.get", json!({"terminal": address}))?;
    if let Some(front) = &planned.front {
        let now = program_name(&t);
        if now != front {
            return Err(failed(format!("{address} now runs {now}, not {front}; nothing was typed")));
        }
    }
    if let Some(asked) = &planned.answer {
        if planned.was_blocked && t["status"]["state"] != "blocked" {
            return Err(failed(format!("{address} is no longer waiting on you")));
        }
        answerable(&t, address)?;
        if seen(&t) != *asked {
            return Err(failed(format!("{address} changed since you were asked; nothing was pressed")));
        }
    }
    Ok(())
}

/// The core call a command makes, and whether a person must confirm it
/// first: kill and run always; text or keys too, unless a known agent that
/// reports status over OSC 7501 is in front.
fn plan(
    call: &impl Fn(&str, Value) -> Result<Value, RpcError>,
    command: &Command,
) -> Result<(Planned, bool), RpcError> {
    let planned =
        |method, params, what: String| Planned { method, params, what, answer: None, was_blocked: false, front: None };
    if let Command::Run { folder, command } = command {
        if command.trim().is_empty() {
            return Err(failed("nothing to run"));
        }
        if !std::path::Path::new(folder).is_absolute() {
            return Err(failed(format!("{folder:?} is not a full path on this machine")));
        }
        let argv = vec![command.clone()];
        let mut params = match crate::cli::shell_line(&argv) {
            Some(line) => json!({"line": line}),
            None => json!({"argv": argv}),
        };
        (params["cwd"], params["no_parent"]) = (folder.as_str().into(), true.into());
        return Ok((planned("terminal.run", params, format!("run `{command}` in {folder}")), true));
    }
    let terminal = command.terminal().expect("run, list, read, lock and confirm are handled before");
    let t = call("terminal.get", json!({"terminal": terminal}))?;
    let address = t["address"].as_str().unwrap_or(terminal).to_string();
    // Reports its status: a program answering its own dialogs, which decides
    // the keys. A plain shell can print the same report, so it never counts.
    let reports = t["reported"] == true && !at_shell(&t);
    // Only a known agent counts as reporting when deciding whether to ask.
    let known = reports && known_agent(&t).is_some();
    // A question also names the program in front and its folder.
    let place = match known {
        true => address.clone(),
        false => format!("{address} ({} in {})", program_name(&t), cwd(&t).unwrap_or("?")),
    };
    let press = |names: &[&str]| json!({"terminal": address, "keys": names});
    let typing = |planned| Planned { front: Some(program_name(&t).into()), ..planned };
    Ok(match command {
        Command::Send { text, .. } => {
            if text.is_empty() {
                return Err(failed("nothing to send"));
            }
            let what = format!("type {} characters into {place} and press enter", text.chars().count());
            (typing(planned("terminal.send", json!({"terminal": address, "text": text}), what)), !known)
        }
        Command::Keys { keys, .. } => {
            if keys.is_empty() {
                return Err(failed("no keys to press"));
            }
            let names: Vec<&str> = keys.iter().map(|k| k.name()).collect();
            let what = format!("press {} in {place}", names.join(" "));
            (typing(planned("terminal.keys", press(&names), what)), !known)
        }
        Command::Approve { .. } | Command::Deny { .. } => {
            let yes = matches!(command, Command::Approve { .. });
            if let Command::Approve { prompt_sha256: Some(expected), .. } = command {
                check_prompt(expected, &t, &address)?;
            }
            let state = t["status"]["state"].as_str().unwrap_or("no status");
            if reports && state != "blocked" {
                return Err(failed(format!("{address} is not waiting on you (it is {state})")));
            }
            // A status-reporting dialog: enter takes the highlighted first
            // choice (yes), esc cancels. Anything else: a y/n question.
            let names: &[&str] = match (reports, yes) {
                (true, true) => &["enter"],
                (true, false) => &["esc"],
                (false, true) => &["y", "enter"],
                (false, false) => &["n", "enter"],
            };
            answerable(&t, &address)?;
            let what = format!("{} in {place}: press {}", if yes { "approve" } else { "deny" }, names.join(" "));
            (
                Planned {
                    answer: Some(seen(&t)),
                    was_blocked: state == "blocked",
                    ..planned("terminal.keys", press(names), what)
                },
                !known,
            )
        }
        Command::Interrupt { .. } => {
            (planned("terminal.interrupt", json!({"terminal": address}), format!("interrupt {address}")), false)
        }
        Command::Kill { .. } => {
            let what = format!("kill {address} ({} in {})", label(&t), cwd(&t).unwrap_or("?"));
            (planned("terminal.kill", json!({"terminal": address}), what), true)
        }
        Command::List
        | Command::Sessions
        | Command::Read { .. }
        | Command::Run { .. }
        | Command::Lock
        | Command::Confirm { .. } => {
            unreachable!("handled before")
        }
    })
}

fn perform(call: &impl Fn(&str, Value) -> Result<Value, RpcError>, planned: Planned) -> Result<String, RpcError> {
    let r = call(planned.method, planned.params)?;
    Ok(match planned.method {
        "terminal.run" => format!("started {}", r["address"].as_str().unwrap_or("?")),
        "terminal.interrupt" => format!("{}: {}", planned.what, r["outcome"].as_str().unwrap_or("?")),
        _ => format!("done: {}", planned.what),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BridgeConfig;
    use std::cell::RefCell;

    const T: u64 = 5_000_000;

    /// A paired bridge (`telegram:42`) and a fake core: t1 a plain shell, t2
    /// an agent blocked on a question, t3 an agent at work.
    struct Fixture {
        bridge: Bridge,
        calls: RefCell<Vec<(String, Value)>>,
        /// The `kind` of what k1 (an agent) and k2 (a shell printing a report) are blocked on.
        kind: RefCell<Value>,
        /// What k3 (or box/k3, on another machine) is, as given; null: there is no such terminal.
        k3: RefCell<Value>,
    }

    fn me() -> Sender {
        Sender { transport: "telegram".into(), user_id: "42".into() }
    }

    fn fixture(config: BridgeConfig) -> Fixture {
        let mut bridge = crate::bridge::scratch();
        bridge.config = config;
        let (code, _) = bridge.pair("telegram", T).unwrap();
        bridge.pair_verify("telegram", "42", "me", &code, T).unwrap();
        Fixture {
            bridge,
            calls: RefCell::new(Vec::new()),
            kind: RefCell::new(Value::Null),
            k3: RefCell::new(Value::Null),
        }
    }

    impl Fixture {
        fn send(&mut self, command: Command, now: u64) -> Reply {
            self.send_as(&me(), command, now)
        }

        fn send_as(&mut self, from: &Sender, command: Command, now: u64) -> Reply {
            let (calls, kind, k3) = (&self.calls, &self.kind, &self.k3);
            let core = |method: &str, params: Value| -> Result<Value, RpcError> {
                calls.borrow_mut().push((method.into(), params.clone()));
                let t = params["terminal"].as_str().unwrap_or_default();
                let record = |address: &str, state: Option<&str>| {
                    let status = state.map_or(Value::Null, |state| json!({"state": state, "app": "claude-code"}));
                    // The terminal was started as a shell; a reporting one runs an agent now.
                    let front = if state.is_some() { "claude" } else { "bash" };
                    json!({"address": address, "state": "live", "argv": ["/bin/sh"], "cwd": "/work",
                           "foreground": {"name": front, "argv": [front], "cwd": "/work"},
                           "reported": state.is_some(), "status": status})
                };
                Ok(match (method, t) {
                    ("terminal.get", "t1") => record(t, None),
                    ("terminal.get", "t2") => {
                        let mut r = record(t, Some("blocked"));
                        r["status"]["kind"] = "permission".into();
                        r
                    }
                    ("terminal.get", "k1") => {
                        let mut r = record(t, Some("blocked"));
                        r["status"]["kind"] = kind.borrow().clone();
                        r
                    }
                    ("terminal.get", "k2") => {
                        json!({"address": t, "state": "live", "argv": ["pwsh.exe"], "cwd": "/work",
                               "foreground": {"name": "pwsh.exe", "argv": ["pwsh.exe"], "cwd": "/work"},
                               "reported": true, "status": {"state": "blocked", "kind": kind.borrow().clone()}})
                    }
                    ("terminal.get", "k3" | "box/k3") if !k3.borrow().is_null() => {
                        let mut r = k3.borrow().clone();
                        r["address"] = t.into();
                        r
                    }
                    ("terminal.get", "t3") => record(t, Some("working")),
                    // A shell printing a status report of its own: forged.
                    ("terminal.get", "t4") => {
                        json!({"address": t, "state": "live", "argv": ["pwsh.exe"], "cwd": "/work",
                               "foreground": {"name": "pwsh.exe", "argv": ["pwsh.exe"], "cwd": "/work"},
                               "reported": true, "status": {"state": "blocked", "kind": "permission", "app": "claude-code"}})
                    }
                    ("terminal.get", "t6") => {
                        json!({"address": t, "state": "live", "argv": ["C:\\Windows\\System32\\cmd.exe"], "cwd": "/work",
                               "reported": true, "status": {"state": "blocked", "kind": "permission"}})
                    }
                    ("terminal.get", _) => return Err(RpcError::new("not_found", format!("no terminal {t}"), "")),
                    ("terminal.list", _) => {
                        json!({"terminals": [record("t2", Some("blocked")), {"address": "t9", "name": "web",
                        "state": "live", "argv": ["/usr/bin/npm"], "cwd": r"C:\work\web", "reported": false}]})
                    }
                    ("terminal.read", _) => json!({"text": "one\ntwo\nexport API_KEY=abcdef0123456789\nfour\n\n\n"}),
                    ("terminal.run", _) => json!({"address": "t5"}),
                    ("terminal.interrupt", _) => json!({"outcome": "stopped", "key": "esc"}),
                    _ => json!({}),
                })
            };
            self.bridge.execute(&core, from, command, now)
        }

        /// The calls since the last look, minus lookups.
        fn acted(&self) -> Vec<(String, Value)> {
            self.calls.borrow_mut().drain(..).filter(|(m, _)| m != "terminal.get").collect()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.bridge.dir);
        }
    }

    fn token(reply: &Reply) -> String {
        match reply {
            Reply::NeedsConfirm { token, .. } => token.clone(),
            other => panic!("wanted a confirmation, got {other:?}"),
        }
    }

    #[test]
    fn only_paired_accounts_get_through() {
        let mut f = fixture(BridgeConfig::default());
        let stranger = Sender { transport: "telegram".into(), user_id: "666".into() };
        assert_eq!(f.send_as(&stranger, Command::List, T), Reply::NotPaired);
        let other_transport = Sender { transport: "relay".into(), user_id: "42".into() };
        assert_eq!(f.send_as(&other_transport, Command::List, T), Reply::NotPaired);
        assert!(f.acted().is_empty(), "the core never heard of them");
        assert!(matches!(f.send(Command::List, T), Reply::Done(_)));
        f.bridge.unpair(None).unwrap();
        assert_eq!(f.send(Command::List, T), Reply::NotPaired, "unpairing takes effect at once");
        let log = f.bridge.log(10).unwrap();
        let results: Vec<&str> = log.iter().filter_map(|e| e["result"].as_str()).collect();
        assert_eq!(results, ["paired", "not_paired", "not_paired", "done", "not_paired"]);
        assert_eq!(log[1]["identity"], "telegram:666");
    }

    #[test]
    fn thirty_commands_a_minute_per_account() {
        let mut f = fixture(BridgeConfig::default());
        for n in 0..30 {
            assert!(matches!(f.send(Command::List, T + n), Reply::Done(_)), "{n}");
        }
        assert_eq!(f.send(Command::List, T + 30), Reply::RateLimited { retry_secs: 60 });
        assert_eq!(f.send(Command::List, T + 59_500), Reply::RateLimited { retry_secs: 1 });
        let stranger = Sender { transport: "telegram".into(), user_id: "7".into() };
        assert_eq!(f.send_as(&stranger, Command::List, T + 30), Reply::NotPaired, "counted per account");
        assert!(matches!(f.send(Command::List, T + 60_000), Reply::Done(_)), "the oldest left the window");
        let mut zero = fixture(BridgeConfig { rate_limit: Some(0), ..Default::default() });
        assert_eq!(zero.send(Command::List, T), Reply::RateLimited { retry_secs: 60 });
    }

    #[test]
    fn the_window_slides_and_rate_limited_commands_leave_no_trace() {
        let mut f = fixture(BridgeConfig::default());
        for at in [T, T + 30_000] {
            for n in 0..15 {
                assert!(matches!(f.send(Command::List, at), Reply::Done(_)), "{at} {n}");
            }
        }
        assert_eq!(f.send(Command::List, T + 59_999), Reply::RateLimited { retry_secs: 1 });
        for n in 0..15 {
            assert!(matches!(f.send(Command::List, T + 60_000), Reply::Done(_)), "{n}");
        }
        assert_eq!(f.send(Command::List, T + 60_000), Reply::RateLimited { retry_secs: 30 });
        // Unpaired senders are counted too: a flood of them is cut off.
        let stranger = Sender { transport: "telegram".into(), user_id: "666".into() };
        for _ in 0..30 {
            assert_eq!(f.send_as(&stranger, Command::Kill { terminal: "t1".into() }, T), Reply::NotPaired);
        }
        assert_eq!(f.send_as(&stranger, Command::List, T), Reply::RateLimited { retry_secs: 60 });
        let log = f.bridge.log(1_000).unwrap();
        assert_eq!(log.len(), 1 + 45 + 30, "the pairing, my commands, the stranger's");
        assert!(log.iter().all(|e| e["result"] != "rate_limited"));
    }

    #[test]
    fn a_confirmation_holds_until_its_last_millisecond_and_only_while_paired() {
        let mut f = fixture(BridgeConfig::default());
        let kill = token(&f.send(Command::Kill { terminal: "t1".into() }, T));
        assert_eq!(kill.len(), 8);
        let blank = f.send(Command::Confirm { token: String::new() }, T);
        assert!(matches!(blank, Reply::Failed(_)), "{blank:?}");
        assert!(matches!(f.send(Command::Confirm { token: format!(" {kill} ") }, T + 119_999), Reply::Done(_)));
        assert_eq!(f.acted(), [("terminal.kill".to_string(), json!({"terminal": "t1"}))]);

        let kill = token(&f.send(Command::Kill { terminal: "t1".into() }, T));
        f.bridge.unpair(None).unwrap();
        assert_eq!(f.send(Command::Confirm { token: kill }, T + 1), Reply::NotPaired);
        assert!(f.acted().is_empty(), "unpairing voids what was waiting");
    }

    #[test]
    fn a_stranger_cannot_lock_and_a_lock_outlives_this_bridge() {
        let mut f = fixture(BridgeConfig::default());
        let stranger = Sender { transport: "telegram".into(), user_id: "666".into() };
        assert_eq!(f.send_as(&stranger, Command::Lock, T), Reply::NotPaired);
        assert!(!f.bridge.locked().unwrap());
        assert!(matches!(f.send(Command::Lock, T), Reply::Done(_)));
        assert_eq!(f.send(Command::Lock, T), Reply::Locked, "already locked");
        let mut again = Bridge::at(f.bridge.dir.clone(), BridgeConfig::default());
        let core = |_: &str, _: Value| -> Result<Value, RpcError> { panic!("a locked bridge called the core") };
        assert_eq!(again.execute(&core, &me(), Command::List, T), Reply::Locked, "a restart does not unlock");
    }

    #[test]
    fn a_corrupt_state_file_runs_nothing() {
        let mut f = fixture(BridgeConfig::default());
        for bad in ["", r#"{"identities": [{"id": 1, "transport": "telegram""#, "not json"] {
            std::fs::write(f.bridge.dir.join("state.json"), bad).unwrap();
            assert!(matches!(f.send(Command::List, T), Reply::Failed(_)), "{bad:?}");
            assert!(matches!(f.send(Command::Send { terminal: "t3".into(), text: "hi".into() }, T), Reply::Failed(_)));
        }
        assert!(f.calls.borrow().is_empty(), "the core never heard of it");
        assert_eq!(f.bridge.log(1).unwrap()[0]["result"], "failed", "still audited");
    }

    #[test]
    fn an_unwritable_audit_log_runs_nothing() {
        let mut f = fixture(BridgeConfig::default());
        let kill = token(&f.send(Command::Kill { terminal: "t1".into() }, T));
        f.calls.borrow_mut().clear();
        let audit = f.bridge.dir.join("audit.jsonl");
        std::fs::remove_file(&audit).unwrap();
        std::fs::create_dir(&audit).unwrap();
        let send = Command::Send { terminal: "t3".into(), text: "hi".into() };
        for command in [Command::List, send, Command::Confirm { token: kill.clone() }, Command::Lock] {
            let reply = f.send(command, T);
            assert!(matches!(&reply, Reply::Failed(m) if m.contains("audit log")), "{reply:?}");
        }
        assert!(f.calls.borrow().is_empty(), "nothing reached the core");
        assert!(!f.bridge.locked().unwrap(), "nor the lock");
        std::fs::remove_dir(&audit).unwrap();
        assert!(matches!(f.send(Command::Confirm { token: kill }, T), Reply::Done(_)), "the token was not spent");
    }

    #[test]
    fn run_folders_follow_this_machines_path_rules() {
        let mut f = fixture(BridgeConfig::default());
        let run = |folder: &str| Command::Run { folder: folder.into(), command: "claude".into() };
        let (full, relative): (&[&str], &[&str]) = if cfg!(windows) {
            (&[r"C:\x", "C:/x", r"\\server\share", r"\\server\share\app", r"\\?\C:\x"], &[r"\x", "/x", r".\x", "~"])
        } else {
            (&["/", "/x/../y"], &[r"C:\x", r"\\server\share", r"\x", "./x", "~/x"])
        };
        for folder in full {
            let reply = f.send(run(folder), T);
            let Reply::NeedsConfirm { what, .. } = &reply else { panic!("{folder:?}: {reply:?}") };
            assert_eq!(*what, format!("run `claude` in {folder}"));
        }
        for folder in relative {
            assert!(matches!(f.send(run(folder), T), Reply::Failed(_)), "{folder:?}");
        }
        assert_eq!(
            f.send(run("C:x"), T),
            Reply::Failed(r#""C:x" is not a full path on this machine"#.into()),
            "drive-relative is never full"
        );
        assert!(f.acted().is_empty());
    }

    #[test]
    fn the_log_cuts_text_after_redacting_it() {
        assert_eq!(brief(""), "");
        assert_eq!(brief(&"a".repeat(24)), "a".repeat(24));
        assert_eq!(brief(&"a".repeat(25)), format!("{}…", "a".repeat(24)));
        assert_eq!(brief(&"é".repeat(30)), format!("{}…", "é".repeat(24)));
        let secret = format!("{} sk-abcdefghijklmnopqrstu", "a".repeat(20));
        assert_eq!(brief(&secret), format!("{} [re…", "a".repeat(20)), "no prefix of the key");
    }

    #[test]
    fn destructive_commands_wait_for_a_single_use_confirmation() {
        let mut f = fixture(BridgeConfig::default());
        let asked = f.send(Command::Kill { terminal: "t2".into() }, T);
        let Reply::NeedsConfirm { what, .. } = &asked else { panic!("{asked:?}") };
        assert_eq!(what, "kill t2 (claude-code in /work)");
        assert!(f.acted().is_empty(), "nothing killed yet");
        let kill = token(&asked);

        let stranger = Sender { transport: "telegram".into(), user_id: "43".into() };
        let (code, _) = f.bridge.pair("telegram", T).unwrap();
        f.bridge.pair_verify("telegram", "43", "", &code, T).unwrap();
        assert!(matches!(f.send_as(&stranger, Command::Confirm { token: kill.clone() }, T), Reply::Failed(_)));
        assert!(matches!(f.send(Command::Confirm { token: "WRONG123".into() }, T), Reply::Failed(_)));
        let lower = kill.to_lowercase();
        assert_eq!(
            f.send(Command::Confirm { token: lower }, T + 1),
            Reply::Done("done: kill t2 (claude-code in /work)".into())
        );
        assert_eq!(f.acted(), [("terminal.kill".to_string(), json!({"terminal": "t2"}))]);
        assert!(matches!(f.send(Command::Confirm { token: kill }, T + 2), Reply::Failed(_)), "single use");
        assert!(f.acted().is_empty());

        let late = token(&f.send(Command::Kill { terminal: "t1".into() }, T));
        assert!(matches!(f.send(Command::Confirm { token: late }, T + 120_000), Reply::Failed(_)), "2 minutes");
        assert!(f.acted().is_empty());
        let unknown = f.send(Command::Kill { terminal: "t404".into() }, T);
        assert_eq!(unknown, Reply::Failed("no terminal t404".into()));
    }

    #[test]
    fn a_status_report_from_a_shell_still_needs_confirm() {
        let mut f = fixture(BridgeConfig::default());
        for t in ["t4", "t6"] {
            let send = f.send(Command::Send { terminal: t.into(), text: "ls".into() }, T);
            assert!(matches!(send, Reply::NeedsConfirm { .. }), "{t}");
            let approve = f.send(Command::Approve { terminal: t.into(), prompt_sha256: None }, T);
            assert!(matches!(approve, Reply::NeedsConfirm { .. }), "{t}");
            assert!(f.acted().is_empty(), "{t}");
            assert!(matches!(f.send(Command::Confirm { token: token(&approve) }, T), Reply::Done(_)));
            assert_eq!(f.acted()[0].1["keys"], json!(["y", "enter"]), "{t}");
        }
    }

    /// What a null kind (the report said none) or the given one makes of approve and deny.
    fn answer_with(f: &mut Fixture, from: &Sender, terminal: &str, kind: Value, yes: bool) -> Reply {
        *f.kind.borrow_mut() = kind;
        let terminal = terminal.to_string();
        f.send_as(
            from,
            if yes { Command::Approve { terminal, prompt_sha256: None } } else { Command::Deny { terminal } },
            T,
        )
    }

    #[test]
    fn only_a_permission_is_answered_from_a_remote_chat() {
        let mut f = fixture(BridgeConfig::default());
        let (code, _) = f.bridge.pair("web", T).unwrap();
        f.bridge.pair_verify("web", "7", "phone", &code, T).unwrap();
        let web = Sender { transport: "web".into(), user_id: "7".into() };
        for from in [me(), web] {
            for yes in [true, false] {
                let permission = answer_with(&mut f, &from, "k1", json!("permission"), yes);
                assert!(matches!(permission, Reply::Done(_)), "{from:?} {yes}: {permission:?}");
                assert_eq!(f.acted()[0].1["keys"], json!([if yes { "enter" } else { "esc" }]));
                for (kind, said) in [
                    (json!("question"), "a question"),
                    (json!("auth"), "a sign-in"),
                    (Value::Null, "a request of unknown kind"),
                    (json!("banana"), "a request of unknown kind"),
                    (json!("Permission"), "a request of unknown kind"),
                    (json!(""), "a request of unknown kind"),
                    (json!(7), "a request of unknown kind"),
                ] {
                    let reply = answer_with(&mut f, &from, "k1", kind.clone(), yes);
                    let Reply::Failed(message) = &reply else { panic!("{from:?} {yes} {kind}: {reply:?}") };
                    assert!(message.contains(said) && message.contains("in the terminal"), "{message}");
                    assert!(f.acted().is_empty(), "{kind}: no key was pressed");
                }
            }
        }
        let last = f.bridge.log(1).unwrap();
        assert_eq!(last[0]["result"], "failed", "a refusal is audited");
    }

    #[test]
    fn a_shell_printing_a_blocked_report_follows_kind_too_and_is_checked_again_at_the_confirmation() {
        let mut f = fixture(BridgeConfig::default());
        for yes in [true, false] {
            // A permission still needs the confirmation, then types y/n and enter.
            let ask = answer_with(&mut f, &me(), "k2", json!("permission"), yes);
            let confirm = Command::Confirm { token: token(&ask) };
            assert!(f.acted().is_empty());
            assert!(matches!(f.send(confirm, T), Reply::Done(_)));
            assert_eq!(f.acted()[0].1["keys"], json!([if yes { "y" } else { "n" }, "enter"]));
            // A question, an auth, no kind or an odd one: refused before any confirmation is offered.
            for kind in [json!("question"), json!("auth"), Value::Null, json!("banana")] {
                let reply = answer_with(&mut f, &me(), "k2", kind.clone(), yes);
                assert!(matches!(reply, Reply::Failed(_)), "{kind}: {reply:?}");
            }
            // The status changes while the confirmation waits: nothing is typed.
            let ask = answer_with(&mut f, &me(), "k2", json!("permission"), yes);
            *f.kind.borrow_mut() = json!("question");
            let reply = f.send(Command::Confirm { token: token(&ask) }, T);
            assert!(matches!(&reply, Reply::Failed(m) if m.contains("a question")), "{reply:?}");
            assert!(f.acted().is_empty(), "nothing typed after the kind changed");
        }
        // Not blocked at all (a shell with no report): unchanged, y/n after a confirmation.
        assert!(matches!(
            f.send(Command::Approve { terminal: "t1".into(), prompt_sha256: None }, T),
            Reply::NeedsConfirm { .. }
        ));
    }

    /// A terminal whose foreground program is `front` and whose root status is `status`.
    fn k3(front: &str, status: Value) -> Value {
        json!({"state": "live", "argv": [front], "cwd": "/work", "foreground": {"name": front, "argv": [front]},
               "reported": true, "status": status})
    }

    #[test]
    fn an_answer_to_a_program_that_is_not_a_known_agent_asks_first_and_names_it() {
        let mut f = fixture(BridgeConfig::default());
        *f.k3.borrow_mut() = k3("ssh.exe", json!({"state": "blocked", "kind": "permission", "app": "claude-code"}));
        let ask = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
        let Reply::NeedsConfirm { what, .. } = &ask else { panic!("{ask:?}") };
        assert_eq!(what, "approve in k3 (ssh in /work): press enter");
        assert!(f.acted().is_empty());
    }

    /// `k3` started as `argv`, with `foreground` in front, blocked on a permission it reports.
    fn blocked_k3(argv: Value, foreground: Value) -> Value {
        json!({"state": "live", "argv": argv, "cwd": "/work", "foreground": foreground, "reported": true,
               "status": {"state": "blocked", "kind": "permission", "app": "claude-code"}})
    }

    #[test]
    fn known_agents_are_answered_at_once_from_any_folder_extension_or_script() {
        let mut f = fixture(BridgeConfig::default());
        for (name, argv) in [
            ("claude.exe", json!(["C:\\Program Files\\Claude\\claude.exe", "--resume"])),
            ("claude.exe", json!(["\\\\server\\share\\tools\\claude.exe"])),
            ("codex.cmd", json!(["C:\\Users\\me\\AppData\\Roaming\\npm\\codex.cmd"])),
            ("node.exe", json!(["C:\\Program Files\\nodejs\\node.exe", "C:\\tools\\codex.js", "--model", "x"])),
            ("node", json!(["/usr/bin/node", "/usr/local/bin/gemini"])),
            // Started by a version, not by the agent's name: its arguments say who it is.
            ("2.1.0", json!(["claude"])),
        ] {
            *f.k3.borrow_mut() =
                blocked_k3(json!(["pwsh.exe"]), json!({"name": name, "argv": argv, "cwd": "C:\\work"}));
            for terminal in ["k3", "box/k3"] {
                let approve = f.send(Command::Approve { terminal: terminal.into(), prompt_sha256: None }, T);
                assert!(matches!(approve, Reply::Done(_)), "{argv}: {approve:?}");
                let deny = f.send(Command::Deny { terminal: terminal.into() }, T);
                assert!(matches!(deny, Reply::Done(_)), "{argv}: {deny:?}");
                let pressed = |keys: Value| ("terminal.keys".to_string(), json!({"terminal": terminal, "keys": keys}));
                assert_eq!(f.acted(), [pressed(json!(["enter"])), pressed(json!(["esc"]))], "{argv}");
            }
        }
    }

    #[test]
    fn a_program_that_is_no_known_agent_asks_for_every_action_and_is_named_as_it_is() {
        for (name, argv, shown) in [
            ("ssh", json!(["ssh", "build"]), "ssh"),
            ("ssh.exe", json!(["C:\\Windows\\System32\\OpenSSH\\ssh.exe", "build"]), "ssh"),
            ("WSL.EXE", json!(["C:\\Windows\\System32\\wsl.exe"]), "WSL"),
            ("tmux", json!(["tmux", "new", "claude"]), "tmux"),
            ("docker", json!(["docker", "run", "-it", "codex"]), "docker"),
            ("my-tool", json!(["/opt/claude/my-tool"]), "my-tool"),
            ("node", json!(["node", "/srv/build.js", "claude"]), "node"),
            ("node", json!(["node"]), "node"),
            ("node", json!(["node", "-e", "claude"]), "node"),
        ] {
            let mut f = fixture(BridgeConfig::default());
            *f.k3.borrow_mut() = blocked_k3(json!(["bash"]), json!({"name": name, "argv": argv, "cwd": "C:\\work"}));
            for terminal in ["k3", "box/k3"] {
                let t = || terminal.to_string();
                let place = format!("{terminal} ({shown} in C:\\work)");
                for (command, question) in [
                    (
                        Command::Approve { terminal: t(), prompt_sha256: None },
                        format!("approve in {place}: press enter"),
                    ),
                    (Command::Deny { terminal: t() }, format!("deny in {place}: press esc")),
                    (
                        Command::Send { terminal: t(), text: "é1".into() },
                        format!("type 2 characters into {place} and press enter"),
                    ),
                    (
                        Command::Keys { terminal: t(), keys: vec![Key::Y, Key::Enter] },
                        format!("press y enter in {place}"),
                    ),
                ] {
                    let ask = f.send(command, T);
                    let Reply::NeedsConfirm { what, .. } = &ask else { panic!("{argv}: {ask:?}") };
                    assert_eq!(*what, question, "{argv}");
                    assert!(f.acted().is_empty(), "{argv}: nothing pressed yet");
                }
            }
        }
    }

    #[test]
    fn a_confirmed_deny_to_an_unknown_reporting_program_presses_esc_exactly_once() {
        let mut f = fixture(BridgeConfig::default());
        *f.k3.borrow_mut() = k3("ssh", json!({"state": "blocked", "kind": "permission"}));
        let ask = f.send(Command::Deny { terminal: "k3".into() }, T);
        let confirm = || Command::Confirm { token: token(&ask) };
        assert_eq!(f.send(confirm(), T + 1), Reply::Done("done: deny in k3 (ssh in /work): press esc".into()));
        assert_eq!(f.acted(), [("terminal.keys".to_string(), json!({"terminal": "k3", "keys": ["esc"]}))]);
        let again = f.send(confirm(), T + 2);
        assert!(matches!(&again, Reply::Failed(m) if m.contains("no such confirmation")), "{again:?}");
        assert!(f.acted().is_empty(), "pressed once");
    }

    #[test]
    fn a_confirmation_presses_nothing_once_the_prompt_or_the_program_is_another() {
        let mut f = fixture(BridgeConfig::default());
        let asks =
            |program: &str, msg: &str| k3(program, json!({"state": "blocked", "kind": "permission", "msg": msg}));
        for then in [asks("ssh", "Run `rm`?"), asks("tmux", "Run `ls`?")] {
            *f.k3.borrow_mut() = asks("ssh", "Run `ls`?");
            let ask = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
            *f.k3.borrow_mut() = then;
            let reply = f.send(Command::Confirm { token: token(&ask) }, T);
            assert_eq!(reply, Reply::Failed("k3 changed since you were asked; nothing was pressed".into()));
            assert!(f.acted().is_empty());
        }
    }

    #[test]
    fn an_agent_installed_with_npm_is_known_by_its_package() {
        let mut f = fixture(BridgeConfig::default());
        let script = r"C:\Users\me\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js";
        let argv = json!([r"C:\Program Files\nodejs\node.exe", script]);
        *f.k3.borrow_mut() = blocked_k3(json!(["pwsh.exe"]), json!({"name": "node.exe", "argv": argv}));
        let approve = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
        assert!(matches!(approve, Reply::Done(_)), "{approve:?}");
    }

    #[test]
    fn a_confirmation_for_an_unknown_program_presses_nothing_once_the_prompt_changed() {
        let mut f = fixture(BridgeConfig::default());
        for yes in [true, false] {
            for (then, said) in [
                (json!({"state": "working"}), "no longer waiting"),
                (Value::Null, "no longer waiting"),
                (json!({"state": "blocked", "kind": "question"}), "a question"),
                (json!({"state": "blocked", "kind": "auth"}), "a sign-in"),
            ] {
                *f.k3.borrow_mut() = k3("ssh", json!({"state": "blocked", "kind": "permission"}));
                let ask = answer_with(&mut f, &me(), "k3", Value::Null, yes);
                let confirm = Command::Confirm { token: token(&ask) };
                *f.k3.borrow_mut() = k3("ssh", then.clone());
                let reply = f.send(confirm, T);
                assert!(matches!(&reply, Reply::Failed(m) if m.contains(said)), "{then}: {reply:?}");
                assert!(f.acted().is_empty(), "{then}: nothing pressed");
            }
        }
    }

    #[test]
    fn an_unknown_program_blocked_on_a_question_or_a_sign_in_is_refused_without_a_confirmation() {
        let mut f = fixture(BridgeConfig::default());
        for (kind, said) in [("question", "a question"), ("auth", "a sign-in"), ("", "a request of unknown kind")] {
            *f.k3.borrow_mut() = k3("ssh.exe", json!({"state": "blocked", "kind": kind, "app": "claude-code"}));
            for yes in [true, false] {
                let reply = answer_with(&mut f, &me(), "k3", Value::Null, yes);
                assert!(matches!(&reply, Reply::Failed(m) if m.contains(said)), "{kind:?} {yes}: {reply:?}");
                assert!(f.acted().is_empty());
            }
        }
    }

    #[test]
    fn the_program_in_front_decides_and_not_the_one_the_terminal_was_started_with() {
        let mut f = fixture(BridgeConfig::default());
        let claude = || json!(["C:\\tools\\claude.exe"]);
        // None: answered at once; else the program and folder the question names.
        for (started, foreground, asks) in [
            (claude(), json!({"name": "ssh.exe", "argv": ["ssh.exe", "build"], "cwd": "/srv"}), Some("ssh in /srv")),
            (json!(["ssh", "build"]), json!({"name": "claude", "argv": ["claude"], "cwd": "/srv"}), None),
            // Nothing known in front: the program it was started with.
            (claude(), Value::Null, None),
            (json!(["/usr/bin/ssh", "build"]), Value::Null, Some("ssh in /work")),
            (json!(["claude", 7]), Value::Null, Some("claude in /work")),
            // Something in front whose arguments can't be read is no known agent.
            (claude(), json!({"name": "claude"}), Some("claude in /work")),
            (claude(), json!({"name": "claude", "argv": null}), Some("claude in /work")),
            (claude(), json!({"name": "claude", "argv": []}), Some("claude in /work")),
            (claude(), json!({"name": "claude", "argv": ["claude", 7]}), Some("claude in /work")),
            (claude(), json!({"name": "claude", "argv": "claude"}), Some("claude in /work")),
            (claude(), json!({}), Some("claude in /work")),
        ] {
            let case = format!("{started} {foreground}");
            *f.k3.borrow_mut() = blocked_k3(started, foreground);
            let reply = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
            match (asks, &reply) {
                (None, Reply::Done(_)) => assert_eq!(f.acted()[0].1["keys"], json!(["enter"]), "{case}"),
                (Some(place), Reply::NeedsConfirm { what, .. }) => {
                    assert_eq!(*what, format!("approve in k3 ({place}): press enter"), "{case}");
                    assert!(f.acted().is_empty(), "{case}");
                }
                _ => panic!("{case}: {reply:?}"),
            }
        }
    }

    #[test]
    fn a_known_agent_that_reports_no_status_asks_and_gets_the_plain_keys() {
        let mut f = fixture(BridgeConfig::default());
        *f.k3.borrow_mut() = k3("claude", Value::Null);
        f.k3.borrow_mut()["reported"] = false.into();
        let ask = f.send(Command::Deny { terminal: "k3".into() }, T);
        let Reply::NeedsConfirm { what, .. } = &ask else { panic!("{ask:?}") };
        assert_eq!(what, "deny in k3 (claude in /work): press n enter");
        let send = f.send(Command::Send { terminal: "k3".into(), text: "ls".into() }, T);
        assert!(matches!(send, Reply::NeedsConfirm { .. }), "{send:?}");
        assert!(f.acted().is_empty());
    }

    #[test]
    fn lists_sessions_and_the_kill_question_name_the_program_unless_a_known_agent_is_in_front() {
        let mut f = fixture(BridgeConfig::default());
        for (front, shown) in [("ssh.exe", "ssh"), ("claude", "claude-code")] {
            let mut t = blocked_k3(json!(["claude"]), json!({"name": front, "argv": [front], "cwd": "/srv"}));
            *f.k3.borrow_mut() = t.clone();
            let ask = f.send(Command::Kill { terminal: "k3".into() }, T);
            let Reply::NeedsConfirm { what, .. } = &ask else { panic!("{ask:?}") };
            assert_eq!(*what, format!("kill k3 ({shown} in /srv)"));
            t["address"] = "m/t2".into();
            let core = |_: &str, _: Value| Ok(json!({"terminals": [t]}));
            assert_eq!(list(&core).unwrap(), format!("m/t2 · {shown} · /srv · blocked"));
            assert_eq!(sessions(&core).unwrap()[0].agent, shown);
        }
    }

    #[test]
    fn computers_that_did_not_answer_are_named_after_the_terminals_and_others_never() {
        let mut f = fixture(BridgeConfig::default());
        let terminal = json!({"address": "t9", "name": "web", "state": "live", "argv": ["/usr/bin/npm"],
                              "cwd": r"C:\work\web", "reported": false});
        let states = json!([
            {"name": "ok", "state": "connected"},
            {"name": "mac", "state": "connected", "why": "not answering"},
            {"name": "box", "state": "unreachable", "why": "ssh: Connection refused"},
            {"name": "pi", "state": "connecting"},
            {"name": "nas", "state": "needs_login", "since_ms": 5},
            {"name": "old", "state": "needs_update"},
            {"name": "next", "state": "a state of a newer core"},
        ]);
        let named = [
            "mac is not answering",
            "box is offline",
            "pi is offline",
            "nas is offline",
            "old is offline",
            "next is offline",
        ];
        let cases: [(Value, &[&str]); 8] = [
            (Value::Null, &[]),
            (json!([]), &[]),
            (json!("mac"), &[]),
            (json!([{"name": "ok", "state": "connected"}, {"name": "b", "state": "connected", "why": "x"}]), &[]),
            (json!([null, 5, {}, {"state": "unreachable"}, {"name": null, "state": "unreachable"}]), &[]),
            (states, &named),
            (json!([{"name": "büro-ü", "state": "unreachable"}]), &["büro-ü is offline"]),
            (json!([{"name": "sk-proj-abcdefghijklmnop1234", "state": "x"}]), &["[redacted] is offline"]),
        ];
        for (n, (machines, away)) in cases.into_iter().enumerate() {
            let core = |_: &str, params: Value| {
                // The bridge asks for finished ones too only for the sessions.
                let mut r = json!({"terminals": if params["all"] == true { json!([]) } else { json!([terminal]) }});
                if !machines.is_null() {
                    r["machines"] = machines.clone();
                }
                Ok(r)
            };
            let now = T + n as u64 * 60_000;
            let rows = [&["t9 web · npm · C:\\work\\web · running"][..], away].concat();
            let list = f.bridge.execute(&core, &me(), Command::List, now);
            assert_eq!(list, Reply::Done(rows.join("\n")), "{machines}");
            let away: Vec<String> = away.iter().map(|s| s.to_string()).collect();
            let sessions = f.bridge.execute(&core, &me(), Command::Sessions, now);
            assert_eq!(sessions, Reply::Sessions(Vec::new(), away), "{machines}");
        }
        let nothing =
            |_: &str, _: Value| Ok(json!({"terminals": [], "machines": [{"name": "mac", "state": "unreachable"}]}));
        assert_eq!(list(&nothing).unwrap(), "no live terminals\nmac is offline");
    }

    #[test]
    fn a_computer_whose_name_ends_like_a_secrets_keeps_its_state() {
        let mut f = fixture(BridgeConfig::default());
        for name in ["monkey", "my-token", "top.secret"] {
            let core =
                |_: &str, _: Value| Ok(json!({"terminals": [], "machines": [{"name": name, "state": "unreachable"}]}));
            let list = f.bridge.execute(&core, &me(), Command::List, T);
            assert_eq!(list, Reply::Done(format!("no live terminals\n{name} is offline")));
            let sessions = f.bridge.execute(&core, &me(), Command::Sessions, T);
            assert_eq!(sessions, Reply::Sessions(Vec::new(), vec![format!("{name} is offline")]));
        }
    }

    #[test]
    fn odd_program_names_are_cut_safely_and_go_out_redacted() {
        let mut f = fixture(BridgeConfig::default());
        for (name, shown) in [
            ("ghp_ABCDEFGHIJKLMNOPQRSTuvwx", "[redacted]"),
            ("日本", "日本"),
            ("aé.exe", "aé"),
            ("a <b> & c.EXE", "a <b> & c"),
            ("x", "x"),
        ] {
            let mut t = k3(name, json!({"state": "blocked", "kind": "permission"}));
            *f.k3.borrow_mut() = t.clone();
            let question = format!("approve in k3 ({shown} in /work): press enter");
            let ask = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
            let Reply::NeedsConfirm { what, .. } = &ask else { panic!("{ask:?}") };
            assert_eq!(*what, question);
            assert_eq!(f.bridge.log(1).unwrap()[0]["what"], question, "the log too");
            let done = f.send(Command::Confirm { token: token(&ask) }, T);
            assert_eq!(done, Reply::Done(format!("done: {question}")));
            t["address"] = "k3".into();
            let core = |_: &str, _: Value| Ok(json!({"terminals": [t]}));
            assert_eq!(sessions(&core).unwrap()[0].agent, shown);
        }
    }

    #[test]
    fn a_kind_that_differs_from_permission_only_by_spacing_or_case_is_not_one() {
        let mut f = fixture(BridgeConfig::default());
        for terminal in ["k1", "k2"] {
            for kind in [" permission", "permission ", "permission\n", "PERMISSION", "permissions", "perm"] {
                let reply = answer_with(&mut f, &me(), terminal, json!(kind), true);
                assert!(
                    matches!(&reply, Reply::Failed(m) if m.contains("a request of unknown kind")),
                    "{terminal} {kind:?}: {reply:?}"
                );
                assert!(f.acted().is_empty(), "{terminal} {kind:?}: nothing typed");
            }
        }
    }

    #[test]
    fn a_kind_on_a_status_that_is_not_blocked_neither_allows_nor_refuses_an_answer() {
        let mut f = fixture(BridgeConfig::default());
        // An agent at work or idle is not waiting on you, whatever kind its report carries.
        for (state, kind) in
            [("working", "permission"), ("idle", "question"), ("done", "auth"), ("Blocked", "permission")]
        {
            *f.k3.borrow_mut() = k3("claude", json!({"state": state, "kind": kind}));
            let reply = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
            assert!(
                matches!(&reply, Reply::Failed(m) if m.contains(&format!("not waiting on you (it is {state})"))),
                "{state} {kind}: {reply:?}"
            );
            assert!(f.acted().is_empty());
        }
        // A shell's report is not trusted either way: a stray kind on a working report keeps the y/n rule.
        *f.k3.borrow_mut() =
            k3(r"C:\Program Files\PowerShell\7\pwsh.exe", json!({"state": "working", "kind": "question"}));
        let ask = f.send(Command::Deny { terminal: "k3".into() }, T);
        assert!(f.acted().is_empty(), "asked first");
        assert!(matches!(f.send(Command::Confirm { token: token(&ask) }, T), Reply::Done(_)));
        assert_eq!(f.acted()[0].1["keys"], json!(["n", "enter"]));
    }

    #[test]
    fn approve_goes_by_the_root_status_and_not_a_child_record() {
        let mut f = fixture(BridgeConfig::default());
        let permission = json!({"state": "blocked", "kind": "permission"});
        // The root is at work; a child record asking a permission doesn't make it answerable.
        let mut t = k3("claude", json!({"state": "working"}));
        t["records"] = json!({"sub": permission});
        *f.k3.borrow_mut() = t;
        let reply = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
        assert!(matches!(&reply, Reply::Failed(m) if m.contains("it is working")), "{reply:?}");
        // The root asks a question; a child's permission doesn't turn it into one.
        let mut t = k3("claude", json!({"state": "blocked", "kind": "question"}));
        t["records"] = json!({"sub": permission, "sub/deeper": permission});
        *f.k3.borrow_mut() = t;
        let reply = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
        assert!(matches!(&reply, Reply::Failed(m) if m.contains("a question")), "{reply:?}");
        assert!(f.acted().is_empty());
    }

    #[test]
    fn a_blocked_child_question_refuses_the_key_even_under_a_root_permission() {
        let mut f = fixture(BridgeConfig::default());
        let mut t = k3("claude", json!({"state": "blocked", "kind": "permission"}));
        t["records"] = json!({"sub": {"state": "blocked", "kind": "question"}});
        *f.k3.borrow_mut() = t.clone();
        for command in
            [Command::Approve { terminal: "k3".into(), prompt_sha256: None }, Command::Deny { terminal: "k3".into() }]
        {
            let reply = f.send(command, T);
            assert!(matches!(&reply, Reply::Failed(m) if m.contains("a question")), "{reply:?}");
        }
        // A child permission, or a child at work, does not.
        t["records"] = json!({"a": {"state": "blocked", "kind": "permission"}, "b": {"state": "working"}});
        *f.k3.borrow_mut() = t;
        assert!(matches!(f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T), Reply::Done(_)));
        assert_eq!(f.acted().len(), 1, "only the allowed one pressed a key");
    }

    #[test]
    fn a_terminal_that_stopped_being_blocked_gets_nothing_at_the_confirmation() {
        let mut f = fixture(BridgeConfig::default());
        let blocked = json!({"state": "blocked", "kind": "permission"});
        let shell = "pwsh.exe";
        for (later, what) in [(json!({"state": "working"}), "working"), (Value::Null, "no status")] {
            *f.k3.borrow_mut() = k3(shell, blocked.clone());
            let ask = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
            *f.k3.borrow_mut() = k3(shell, later);
            let reply = f.send(Command::Confirm { token: token(&ask) }, T);
            assert!(matches!(&reply, Reply::Failed(m) if m.contains("no longer waiting")), "{what}: {reply:?}");
            assert!(f.acted().is_empty(), "{what}: nothing typed");
            assert_eq!(f.bridge.log(1).unwrap()[0]["result"], "failed", "the refusal is audited");
        }
        // A terminal that never reported keeps the old rule: ask, then type.
        let ask = f.send(Command::Approve { terminal: "t1".into(), prompt_sha256: None }, T);
        assert!(matches!(f.send(Command::Confirm { token: token(&ask) }, T), Reply::Done(_)));
    }

    fn sha_hex(text: &str) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn approve_with(f: &mut Fixture, hash: Option<&str>) -> Reply {
        f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: hash.map(String::from) }, T)
    }

    #[test]
    fn an_approve_with_the_hash_of_the_listed_prompt_presses_and_another_one_presses_nothing() {
        let mut f = fixture(BridgeConfig::default());
        let blocked = |msg: &str| k3("claude", json!({"state": "blocked", "kind": "permission", "msg": msg}));
        *f.k3.borrow_mut() = blocked("Run `ls`?");
        assert!(matches!(approve_with(&mut f, Some(&sha_hex("Run `ls`?"))), Reply::Done(_)));
        assert_eq!(f.acted()[0].1["keys"], json!(["enter"]));
        // The prompt was swapped after the client looked: refused, and no key is sent.
        *f.k3.borrow_mut() = blocked("Run `rm -rf ~`?");
        let reply = approve_with(&mut f, Some(&sha_hex("Run `ls`?")));
        assert!(matches!(&reply, Reply::Failed(m) if m.starts_with("prompt_changed")), "{reply:?}");
        assert!(f.acted().is_empty(), "nothing pressed");
        // No status message at all hashes the empty text, as the listing shows it.
        *f.k3.borrow_mut() = k3("claude", json!({"state": "blocked", "kind": "permission"}));
        assert!(matches!(approve_with(&mut f, Some(&sha_hex(""))), Reply::Done(_)));
        f.acted();
    }

    #[test]
    fn an_approve_without_a_hash_behaves_as_before() {
        let mut f = fixture(BridgeConfig::default());
        *f.k3.borrow_mut() = k3("claude", json!({"state": "blocked", "kind": "permission", "msg": "anything"}));
        assert!(matches!(approve_with(&mut f, None), Reply::Done(_)));
        assert_eq!(f.acted()[0].1["keys"], json!(["enter"]));
    }

    #[test]
    fn a_malformed_hash_is_refused_as_invalid_params_before_anything_is_pressed() {
        let mut f = fixture(BridgeConfig::default());
        *f.k3.borrow_mut() = k3("claude", json!({"state": "blocked", "kind": "permission", "msg": "m"}));
        let good = sha_hex("m");
        let upper = good.to_uppercase();
        let long = format!("{good}0");
        for bad in ["", "abc", upper.as_str(), long.as_str(), &good[..63], &format!("g{}", &good[1..])] {
            let reply = approve_with(&mut f, Some(bad));
            assert!(matches!(&reply, Reply::Failed(m) if m.contains("64 lower-case hex")), "{bad:?}: {reply:?}");
            assert!(f.acted().is_empty(), "{bad:?}: nothing pressed");
        }
        let t = json!({"status": {"msg": "m"}});
        assert_eq!(check_prompt("zz", &t, "k3").unwrap_err().kind, "invalid_params");
        assert_eq!(check_prompt(&sha_hex("x"), &t, "k3").unwrap_err().kind, "prompt_changed");
        assert!(check_prompt(&good, &t, "k3").is_ok());
    }

    #[test]
    fn with_several_terminals_blocked_each_answer_reads_only_its_own_kind() {
        let mut f = fixture(BridgeConfig::default());
        *f.k3.borrow_mut() = k3("codex", json!({"state": "blocked", "kind": "auth"}));
        *f.kind.borrow_mut() = json!("question");
        for (terminal, said) in [("k3", "a sign-in"), ("k1", "a question")] {
            let reply = f.send(Command::Approve { terminal: terminal.into(), prompt_sha256: None }, T);
            assert!(matches!(&reply, Reply::Failed(m) if m.contains(said) && m.starts_with(terminal)), "{reply:?}");
        }
        // t2 asks a permission: answered, and only t2 gets the key.
        assert!(matches!(f.send(Command::Approve { terminal: "t2".into(), prompt_sha256: None }, T), Reply::Done(_)));
        assert_eq!(f.acted(), [("terminal.keys".to_string(), json!({"terminal": "t2", "keys": ["enter"]}))]);
        // A permission on k1 now, k3 still signing in: k3's refusal is unchanged.
        *f.kind.borrow_mut() = json!("permission");
        assert!(matches!(f.send(Command::Deny { terminal: "k3".into() }, T), Reply::Failed(_)));
        assert!(matches!(f.send(Command::Deny { terminal: "k1".into() }, T), Reply::Done(_)));
        assert_eq!(f.acted(), [("terminal.keys".to_string(), json!({"terminal": "k1", "keys": ["esc"]}))]);
    }

    #[test]
    fn a_question_on_another_machine_is_refused_by_its_address() {
        let mut f = fixture(BridgeConfig::default());
        *f.k3.borrow_mut() = k3("claude", json!({"state": "blocked", "kind": "question"}));
        let reply = f.send(Command::Approve { terminal: "box/k3".into(), prompt_sha256: None }, T);
        assert!(matches!(&reply, Reply::Failed(m) if m.starts_with("box/k3 is blocked on a question")), "{reply:?}");
        assert!(f.acted().is_empty());
        *f.k3.borrow_mut() = k3("claude", json!({"state": "blocked", "kind": "permission"}));
        assert!(matches!(
            f.send(Command::Approve { terminal: "box/k3".into(), prompt_sha256: None }, T),
            Reply::Done(_)
        ));
        assert_eq!(f.acted()[0].1, json!({"terminal": "box/k3", "keys": ["enter"]}));
    }

    #[test]
    fn a_confirmation_types_nothing_once_the_prompt_turned_into_a_sign_in_or_the_terminal_is_gone() {
        let mut f = fixture(BridgeConfig::default());
        let shell = |status| k3("bash", status);
        for (then, said) in [
            (shell(json!({"state": "blocked", "kind": "auth"})), "a sign-in"),
            (shell(json!({"state": "blocked"})), "a request of unknown kind"),
            (Value::Null, "no terminal k3"),
        ] {
            *f.k3.borrow_mut() = shell(json!({"state": "blocked", "kind": "permission"}));
            let ask = f.send(Command::Approve { terminal: "k3".into(), prompt_sha256: None }, T);
            *f.k3.borrow_mut() = then;
            let reply = f.send(Command::Confirm { token: token(&ask) }, T + 1);
            assert!(matches!(&reply, Reply::Failed(m) if m.contains(said)), "{said}: {reply:?}");
            assert!(f.acted().is_empty(), "{said}: nothing typed");
            assert_eq!(f.bridge.log(1).unwrap()[0]["result"], "failed", "{said}: audited");
            // The token is spent: the same confirmation can't be retried into a later prompt.
            *f.k3.borrow_mut() = shell(json!({"state": "blocked", "kind": "permission"}));
            assert!(
                matches!(f.send(Command::Confirm { token: token(&ask) }, T + 2), Reply::Failed(m) if m.contains("no such confirmation"))
            );
        }
    }

    #[test]
    fn shell_names_are_recognised_by_program_not_path_or_case() {
        for p in ["bash", "/usr/bin/zsh", "C:\\Windows\\System32\\cmd.exe", "PowerShell.EXE", "nu"] {
            assert!(at_shell(&json!({"argv": [p]})), "{p}");
        }
        for p in ["claude", "/usr/bin/node", "bashful", ""] {
            assert!(!at_shell(&json!({"argv": [p]})), "{p}");
        }
        assert!(!at_shell(&json!({"argv": ["bash"], "foreground": {"name": "claude"}})));
        assert!(at_shell(&json!({"argv": ["claude"], "foreground": {"name": "fish"}})));
        assert!(!at_shell(&json!({})));
        // An empty name is a missing one.
        assert!(at_shell(&json!({"argv": ["zsh"], "foreground": {"name": ""}})));
        assert!(!at_shell(&json!({"argv": ["zsh"], "foreground": {"name": "", "argv": ["claude"]}})));
    }

    #[test]
    fn shell_detection_reads_program_paths_with_spaces_and_skips_look_alikes() {
        // Windows paths with spaces and arguments after the program; mixed separators and case.
        for argv in [
            json!(["C:\\Program Files\\PowerShell\\7\\pwsh.exe", "-NoLogo"]),
            json!(["C:/Program Files/Git/usr/bin/bash.EXE", "--login", "-i"]),
            json!(["\\\\server\\share\\tools\\CMD.exe", "/k"]),
        ] {
            assert!(at_shell(&json!({ "argv": argv })), "{argv}");
        }
        // Names that only start or end like a shell are programs of their own.
        for p in ["shellcheck", "C:\\tools\\shellcheck.exe", "/usr/bin/bash-language-server", "zsh.exe.bak", "pwsh."] {
            assert!(!at_shell(&json!({"argv": [p]})), "{p}");
        }
        // No program at all, or not a string: not a shell.
        for t in [json!({"argv": []}), json!({"argv": [null]}), json!({"argv": [7]}), json!({"foreground": {}})] {
            assert!(!at_shell(&t), "{t}");
        }
        // A foreground without a name falls back to its argv, then to the start argv.
        assert!(at_shell(&json!({"argv": ["claude"], "foreground": {"name": null, "argv": ["/bin/zsh", "-l"]}})));
        assert!(at_shell(&json!({"argv": ["pwsh.exe"], "foreground": {"argv": []}})));
        assert!(!at_shell(&json!({"argv": ["bash"], "foreground": {"argv": ["C:\\agents\\codex.exe"]}})));
    }

    #[test]
    fn agents_take_text_and_answers_directly_plain_shells_after_confirming() {
        let mut f = fixture(BridgeConfig::default());
        let send = |t: &str| Command::Send { terminal: t.into(), text: "fix the test".into() };
        assert!(matches!(f.send(send("t3"), T), Reply::Done(_)));
        assert_eq!(f.acted(), [("terminal.send".to_string(), json!({"terminal": "t3", "text": "fix the test"}))]);
        let shell = f.send(send("t1"), T);
        assert!(f.acted().is_empty());
        assert!(matches!(f.send(Command::Confirm { token: token(&shell) }, T), Reply::Done(_)));
        assert_eq!(f.acted()[0].0, "terminal.send");
        let keys = Command::Keys { terminal: "t1".into(), keys: vec![Key::CtrlC, Key::Up] };
        assert!(matches!(f.send(keys, T), Reply::NeedsConfirm { .. }));
        let empty = Command::Send { terminal: "t3".into(), text: String::new() };
        assert_eq!(f.send(empty, T), Reply::Failed("nothing to send".into()));
        assert_eq!(
            f.send(Command::Keys { terminal: "t3".into(), keys: vec![] }, T),
            Reply::Failed("no keys to press".into())
        );

        assert!(matches!(f.send(Command::Approve { terminal: "t2".into(), prompt_sha256: None }, T), Reply::Done(_)));
        assert!(matches!(f.send(Command::Deny { terminal: "t2".into() }, T), Reply::Done(_)));
        let pressed: Vec<Value> = f.acted().into_iter().map(|(_, p)| p["keys"].clone()).collect();
        assert_eq!(pressed, [json!(["enter"]), json!(["esc"])]);
        let busy = f.send(Command::Approve { terminal: "t3".into(), prompt_sha256: None }, T);
        assert_eq!(busy, Reply::Failed("t3 is not waiting on you (it is working)".into()));
        let plain = f.send(Command::Deny { terminal: "t1".into() }, T);
        assert!(matches!(f.send(Command::Confirm { token: token(&plain) }, T), Reply::Done(_)));
        assert_eq!(f.acted()[0].1["keys"], json!(["n", "enter"]));

        assert_eq!(
            f.send(Command::Interrupt { terminal: "t3".into() }, T),
            Reply::Done("interrupt t3: stopped".into())
        );
    }

    #[test]
    fn run_needs_a_full_path_and_a_confirmation() {
        let mut f = fixture(BridgeConfig::default());
        let here = if cfg!(windows) { r"C:\Users\me\app" } else { "/home/me/app" };
        let run = |folder: &str, command: &str| Command::Run { folder: folder.into(), command: command.into() };
        for (folder, command) in [("app", "claude"), (r"C:app", "claude"), ("", "claude"), (here, "  ")] {
            assert!(matches!(f.send(run(folder, command), T), Reply::Failed(_)), "{folder:?} {command:?}");
        }
        if cfg!(windows) {
            assert!(matches!(f.send(run(r"\\server\share\app", "claude"), T), Reply::NeedsConfirm { .. }), "UNC");
            assert!(matches!(f.send(run("/home/me", "claude"), T), Reply::Failed(_)), "no drive: not full here");
        }
        let agent = f.send(run(here, "claude"), T);
        assert_eq!(f.send(Command::Confirm { token: token(&agent) }, T), Reply::Done("started t5".into()));
        let line = f.send(run(here, "npm test && npm run lint"), T);
        f.send(Command::Confirm { token: token(&line) }, T);
        let params: Vec<Value> = f.acted().into_iter().map(|(_, p)| p).collect();
        assert_eq!(params[0], json!({"argv": ["claude"], "cwd": here, "no_parent": true}));
        assert_eq!(params[1], json!({"line": "npm test && npm run lint", "cwd": here, "no_parent": true}));
    }

    #[test]
    fn lists_and_reads_go_out_redacted() {
        let mut f = fixture(BridgeConfig::default());
        let Reply::Done(list) = f.send(Command::List, T) else { panic!() };
        assert_eq!(list, "t2 · claude-code · /work · blocked\nt9 web · npm · C:\\work\\web · running");
        let read = |lines| Command::Read { terminal: "t3".into(), lines };
        assert_eq!(f.send(read(2), T), Reply::Done("export API_KEY=[redacted]\nfour".into()));
        assert_eq!(f.send(read(0), T), Reply::Done("four".into()), "at least one line");
        assert_eq!(f.send(read(10_000), T), Reply::Done("one\ntwo\nexport API_KEY=[redacted]\nfour".into()));
        assert_eq!(f.acted()[3].1["lines"], 200, "capped");
    }

    #[test]
    fn a_remote_lock_holds_until_unlocked_here() {
        let mut f = fixture(BridgeConfig::default());
        let kill = token(&f.send(Command::Kill { terminal: "t1".into() }, T));
        assert!(matches!(f.send(Command::Lock, T), Reply::Done(_)));
        assert!(f.bridge.locked().unwrap());
        assert_eq!(f.send(Command::List, T), Reply::Locked);
        assert_eq!(f.send(Command::Confirm { token: kill.clone() }, T), Reply::Locked, "waiting commands too");
        assert!(f.acted().is_empty());
        f.bridge.set_locked(false).unwrap();
        // Spec change (ADR-061 addendum): a lock voids every waiting confirmation.
        assert!(matches!(f.send(Command::Confirm { token: kill }, T), Reply::Failed(_)), "void after unlock");
        assert!(f.acted().is_empty());
        assert!(matches!(f.send(Command::List, T), Reply::Done(_)), "unlocked");
    }

    #[test]
    fn a_local_lock_or_a_new_pairing_voids_waiting_confirmations() {
        let mut f = fixture(BridgeConfig::default());
        // Locked and unlocked by another process (the CLI): only the state file says so.
        let kill = token(&f.send(Command::Kill { terminal: "t1".into() }, T));
        let cli = Bridge::at(f.bridge.dir.clone(), BridgeConfig::default());
        cli.set_locked(true).unwrap();
        cli.set_locked(false).unwrap();
        assert!(matches!(f.send(Command::Confirm { token: kill }, T), Reply::Failed(_)));
        // Unpaired and paired again: a new identity, the old tokens are not its.
        let kill = token(&f.send(Command::Kill { terminal: "t1".into() }, T));
        f.bridge.unpair(None).unwrap();
        let (code, _) = f.bridge.pair("telegram", T).unwrap();
        f.bridge.pair_verify("telegram", "42", "me", &code, T).unwrap();
        assert!(matches!(f.send(Command::Confirm { token: kill }, T), Reply::Failed(_)));
        assert!(f.acted().is_empty(), "nothing was killed");
    }

    #[test]
    fn the_command_path_rotates_the_audit_log_at_its_size_limit() {
        let mut f = fixture(BridgeConfig::default());
        let path = f.bridge.dir.join("audit.jsonl");
        std::fs::write(&path, vec![b'x'; usize::try_from(super::super::AUDIT_MAX).unwrap()]).unwrap();
        f.send(Command::List, T);
        let old = std::fs::metadata(f.bridge.dir.join("audit.jsonl.1")).unwrap().len();
        assert_eq!(old, super::super::AUDIT_MAX, "the full log moved aside");
        assert_eq!(f.bridge.log(5).unwrap().len(), 1, "a fresh log with just the new entry");
        f.send(Command::List, T);
        assert!(std::fs::metadata(&path).unwrap().len() < super::super::AUDIT_MAX);
    }

    #[test]
    fn a_command_writes_the_pending_failure_summary_before_its_own_line() {
        let mut f = fixture(BridgeConfig::default());
        f.bridge.pair("web", T).unwrap();
        for n in 0..8 {
            assert!(f.bridge.pair_verify("web", "u1", "", "WRONGWRONG", T + n).is_err());
        }
        // Inside the minute the summary is not due: the command's line follows the failures.
        f.send(Command::List, T + 100);
        let log = f.bridge.log(100).unwrap();
        assert!(log.iter().all(|e| e["command"] != "failed-attempts"), "{log:?}");
        // A quiet ten minutes later the next command brings the summary first, dated then.
        let late = T + 600_000;
        f.send(Command::List, late);
        let log = f.bridge.log(100).unwrap();
        let [.., summary, own] = &log[..] else { panic!("{log:?}") };
        assert_eq!(summary["command"], "failed-attempts");
        assert_eq!(summary["time_ms"], late);
        assert_eq!(summary["result"], "3 more failed attempts from 1 sources in the last minute");
        assert_eq!((own["identity"].as_str(), own["command"].as_str()), (Some("telegram:42"), Some("list")));
    }

    #[test]
    fn a_command_with_no_summary_pending_writes_only_its_own_line_and_a_summary_is_written_once() {
        let mut f = fixture(BridgeConfig::default());
        // A minute and more since the bridge began, nothing held back: no summary line.
        f.send(Command::List, T + 600_000);
        assert_eq!(f.bridge.log(100).unwrap().len(), 2, "paired, then list");
        // Exactly as many failures as are written verbatim: nothing held back, so still none.
        f.bridge.pair("web", T + 600_000).unwrap();
        for n in 0..5 {
            assert!(f.bridge.pair_verify("web", "u1", "", "WRONGWRONG", T + 600_000 + n).is_err());
        }
        f.send(Command::List, T + 1_200_000);
        let log = f.bridge.log(100).unwrap();
        assert_eq!(log.len(), 8, "{log:?}");
        assert!(log.iter().all(|e| e["command"] != "failed-attempts"), "{log:?}");
        // One held back: one summary at the next command, and none at the one after.
        for n in 0..6 {
            assert!(f.bridge.pair_verify("web", "u1", "", "WRONGWRONG", T + 1_800_000 + n).is_err());
        }
        f.send(Command::List, T + 2_400_000);
        f.send(Command::List, T + 3_000_000);
        let log = f.bridge.log(100).unwrap();
        let summaries: Vec<_> = log.iter().filter(|e| e["command"] == "failed-attempts").collect();
        assert_eq!(summaries.len(), 1, "{log:?}");
        assert_eq!(summaries[0]["result"], "1 more failed attempts from 1 sources in the last minute");
    }

    #[test]
    fn a_summary_that_cannot_be_written_runs_nothing_and_is_written_later_not_lost() {
        let mut f = fixture(BridgeConfig::default());
        f.bridge.pair("web", T).unwrap();
        for n in 0..8 {
            assert!(f.bridge.pair_verify("web", "u1", "", "WRONGWRONG", T + n).is_err());
        }
        f.calls.borrow_mut().clear();
        let audit = f.bridge.dir.join("audit.jsonl");
        let kept = std::fs::read_to_string(&audit).unwrap();
        std::fs::remove_file(&audit).unwrap();
        std::fs::create_dir(&audit).unwrap();
        // The summary is due but can't be written: the approve is refused before it reaches the core.
        let reply = f.send(Command::Approve { terminal: "t2".into(), prompt_sha256: None }, T + 600_000);
        assert!(matches!(&reply, Reply::Failed(m) if m.contains("audit log")), "{reply:?}");
        assert!(f.calls.borrow().is_empty(), "nothing reached the core");
        // The log is back: the three held-back failures still reach it, before the next command's line.
        std::fs::remove_dir(&audit).unwrap();
        std::fs::write(&audit, kept).unwrap();
        assert!(matches!(f.send(Command::List, T + 600_001), Reply::Done(_)));
        let log = f.bridge.log(2).unwrap();
        assert_eq!(log[0]["command"], "failed-attempts", "the held-back failures were dropped: {log:?}");
        assert_eq!(log[0]["result"], "3 more failed attempts from 1 sources in the last minute");
        assert_eq!(log[1]["command"], "list");
    }

    #[test]
    fn the_command_path_leaves_a_log_one_byte_under_its_limit_in_place() {
        let mut f = fixture(BridgeConfig::default());
        let path = f.bridge.dir.join("audit.jsonl");
        let under = super::super::AUDIT_MAX - 1;
        std::fs::write(&path, vec![b'x'; usize::try_from(under).unwrap()]).unwrap();
        assert!(matches!(f.send(Command::List, T), Reply::Done(_)));
        assert!(!f.bridge.dir.join("audit.jsonl.1").exists(), "no rotation under the limit");
        assert!(std::fs::metadata(&path).unwrap().len() > under, "the entry was appended");
        f.send(Command::List, T);
        assert!(f.bridge.dir.join("audit.jsonl.1").exists(), "the next command rotates the now full log");
    }

    #[test]
    fn a_full_audit_log_that_cannot_rotate_fails_the_command_and_runs_nothing() {
        let mut f = fixture(BridgeConfig::default());
        let kill = token(&f.send(Command::Kill { terminal: "t1".into() }, T));
        f.calls.borrow_mut().clear();
        let path = f.bridge.dir.join("audit.jsonl");
        let max = super::super::AUDIT_MAX;
        std::fs::write(&path, vec![b'x'; usize::try_from(max).unwrap()]).unwrap();
        let old = f.bridge.dir.join("audit.jsonl.1");
        std::fs::create_dir(&old).unwrap();
        for command in [Command::List, Command::Confirm { token: kill.clone() }, Command::Lock] {
            let reply = f.send(command, T);
            assert!(matches!(&reply, Reply::Failed(m) if m.contains("audit log")), "{reply:?}");
        }
        assert!(f.calls.borrow().is_empty(), "nothing reached the core");
        assert!(!f.bridge.locked().unwrap(), "nor the lock");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), max, "the full log is untouched");
        std::fs::remove_dir(&old).unwrap();
        assert!(matches!(f.send(Command::Confirm { token: kill }, T), Reply::Done(_)), "the token was not spent");
        assert_eq!(std::fs::metadata(&old).unwrap().len(), max, "the log rotated once it could");
    }

    #[test]
    fn tokens_never_reach_the_log_but_the_confirmed_action_does() {
        let mut f = fixture(BridgeConfig::default());
        let kill = token(&f.send(Command::Kill { terminal: "t2".into() }, T));
        assert!(matches!(f.send(Command::Confirm { token: kill.clone() }, T), Reply::Done(_)));
        f.send(Command::Confirm { token: kill.clone() }, T);
        let text = std::fs::read_to_string(f.bridge.dir.join("audit.jsonl")).unwrap();
        assert!(!text.contains(&kill), "{text}");
        let log = f.bridge.log(3).unwrap();
        assert_eq!((&log[0]["command"], &log[0]["what"]), (&json!("kill"), &json!("kill t2 (claude-code in /work)")));
        assert_eq!(
            (&log[1]["command"], &log[1]["what"]),
            (&json!("confirm"), &json!("kill t2 (claude-code in /work)"))
        );
        assert_eq!((&log[2]["result"], log[2].get("what")), (&json!("failed"), None), "a spent token runs nothing");
    }

    #[test]
    fn folders_and_terminal_names_are_logged_like_text() {
        let mut f = fixture(BridgeConfig::default());
        let folder = "/srv/projects/a-very-long-folder/token=abcdef0123456789";
        f.send(Command::Run { folder: folder.into(), command: "claude".into() }, T);
        f.send(Command::Read { terminal: "sk-abcdefghijklmnopqrstuvwx".into(), lines: 1 }, T);
        let log = f.bridge.log(2).unwrap();
        assert_eq!(log[0]["folder"], "/srv/projects/a-very-lon…", "redacted, then cut");
        assert!(!log.iter().any(|e| e.to_string().contains("abcdef0123456789")));
        assert_eq!(log[1]["terminal"], "[redacted]");
    }

    #[test]
    fn the_audit_log_keeps_no_whole_text() {
        let mut f = fixture(BridgeConfig::default());
        let secret = "use sk-abcdefghijklmnopqrstuvwx then write a very long essay about it";
        f.send(Command::Send { terminal: "t3".into(), text: secret.into() }, T);
        f.send(Command::Keys { terminal: "t1".into(), keys: vec![Key::Y, Key::Enter] }, T);
        let log = f.bridge.log(2).unwrap();
        assert_eq!(log[0]["text"], "use [redacted] then writ…");
        assert_eq!(log[0]["chars"], secret.chars().count());
        assert_eq!(
            (&log[0]["terminal"], &log[0]["identity"], &log[0]["time_ms"]),
            (&json!("t3"), &json!("telegram:42"), &json!(T))
        );
        assert_eq!((&log[1]["keys"], &log[1]["result"]), (&json!(["y", "enter"]), &json!("needs_confirm")));
        assert!(log[1]["what"].as_str().unwrap().contains("press y enter in t1"));
        let text = std::fs::read_to_string(f.bridge.dir.join("audit.jsonl")).unwrap();
        assert!(!text.contains("sk-abc") && !text.contains("essay"));
    }

    /// What a read of `lines` lines sends out when the terminal holds `text`.
    fn shown(text: &str, lines: usize) -> String {
        let mut f = fixture(BridgeConfig::default());
        let core = |method: &str, _: Value| {
            assert_eq!(method, "terminal.read");
            Ok(json!({"text": text}))
        };
        match f.bridge.execute(&core, &me(), Command::Read { terminal: "t1".into(), lines }, T) {
            Reply::Done(out) => out,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_read_blanks_a_key_block_that_starts_above_the_lines_shown() {
        let (begin, end) = (format!("-----{} PRIVATE KEY-----", "BEGIN"), format!("-----{} PRIVATE KEY-----", "END"));
        let rows = |name: &str| (1..=6).map(|n| format!("{name} {n} ✓")).collect::<Vec<_>>();
        let (before, after, body) = (rows("before"), rows("after"), vec!["Q".repeat(64); 30]);
        let mark = || vec!["[redacted]".to_string()];
        for (parts, want) in [
            // Whole; no END line yet; its BEGIN line is not in the text at all.
            (
                vec![before.clone(), vec![begin.clone()], body.clone(), vec![end.clone()], after.clone()],
                [before.clone(), mark(), after.clone()].concat(),
            ),
            (vec![before.clone(), vec![begin], body.clone()], [before, mark()].concat()),
            (vec![body, vec![end], after.clone()], [mark(), after].concat()),
        ] {
            for eol in ["\n", "\r\n"] {
                for blank in ["", eol, &eol.repeat(5)] {
                    let text = parts.concat().join(eol) + blank;
                    for lines in 1..=want.len() + 1 {
                        let last = &want[want.len().saturating_sub(lines)..];
                        assert_eq!(shown(&text, lines), last.join("\n"), "{lines} lines, {eol:?}, {blank:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_read_of_an_empty_or_one_line_terminal_and_of_one_with_nothing_to_blank() {
        for empty in ["", "\n", "\r\n\r\n", "  \n\t\n"] {
            assert_eq!(shown(empty, 5), "", "{empty:?}");
        }
        for one in ["é $", "é $\n", "é $\r\n\r\n"] {
            assert_eq!(shown(one, 1), "é $", "{one:?}");
            assert_eq!(shown(one, 200), "é $", "{one:?}");
        }
        assert_eq!(shown("a\n\n  b\nc\n\n", 3), "\n  b\nc", "blank lines in between count");
        let many: Vec<String> = (0..300).map(|n| n.to_string()).collect();
        for (asked, given) in [(0, 1), (1, 1), (199, 199), (200, 200), (201, 200)] {
            assert_eq!(shown(&many.join("\n"), asked), many[300 - given..].join("\n"), "{asked}");
        }
    }

    #[test]
    fn a_confirmation_types_nothing_once_another_program_is_in_front() {
        let front = |program: &str| k3(program, Value::Null);
        for terminal in ["k3", "box/k3"] {
            for command in [
                Command::Send { terminal: terminal.into(), text: "make".into() },
                Command::Keys { terminal: terminal.into(), keys: vec![Key::Y, Key::Enter] },
            ] {
                let mut f = fixture(BridgeConfig::default());
                for (asked, then, said) in [
                    ("bash", front("ssh"), "now runs ssh, not bash; nothing was typed"),
                    ("pwsh.exe", front("cmd.exe"), "now runs cmd, not pwsh; nothing was typed"),
                    // A known agent takes text without asking, but the person was asked about the shell.
                    ("bash", front("claude"), "now runs claude, not bash; nothing was typed"),
                    ("ssh", front("bash"), "now runs bash, not ssh; nothing was typed"),
                ] {
                    *f.k3.borrow_mut() = front(asked);
                    let token = token(&f.send(command.clone(), T));
                    *f.k3.borrow_mut() = then;
                    let reply = f.send(Command::Confirm { token: token.clone() }, T + 1);
                    assert_eq!(reply, Reply::Failed(format!("{terminal} {said}")));
                    assert!(f.acted().is_empty(), "{said}");
                    // Back again: the confirmation is used up.
                    *f.k3.borrow_mut() = front(asked);
                    let again = f.send(Command::Confirm { token }, T + 2);
                    assert!(matches!(&again, Reply::Failed(m) if m.contains("no such confirmation")), "{again:?}");
                    assert!(f.acted().is_empty(), "{said}");
                }
                *f.k3.borrow_mut() = front("bash");
                let token = token(&f.send(command.clone(), T));
                *f.k3.borrow_mut() = Value::Null;
                let gone = f.send(Command::Confirm { token }, T + 1);
                assert_eq!(gone, Reply::Failed(format!("no terminal {terminal}")));
                assert!(f.acted().is_empty(), "gone");
            }
        }
    }

    #[test]
    fn a_confirmation_still_types_when_the_same_program_is_in_front() {
        let mut f = fixture(BridgeConfig::default());
        let started = |argv: Value, foreground: Value| json!({"state": "live", "argv": argv, "cwd": "/work", "foreground": foreground});
        let bash = json!({"name": "bash.exe", "argv": [r"C:\Program Files\Git\bin\bash.exe"], "cwd": r"C:\other"});
        for (command, method) in [
            (Command::Send { terminal: "k3".into(), text: "make".into() }, "terminal.send"),
            (Command::Keys { terminal: "k3".into(), keys: vec![Key::Up] }, "terminal.keys"),
        ] {
            // The folder, the prompt and how the program is written may differ; no foreground is what it started with.
            for then in [
                k3("bash", Value::Null),
                k3("bash", json!({"state": "blocked", "kind": "question", "msg": "?"})),
                started(json!(["pwsh.exe"]), bash.clone()),
                started(json!(["/bin/bash", "-l"]), Value::Null),
            ] {
                *f.k3.borrow_mut() = k3("bash", Value::Null);
                let token = token(&f.send(command.clone(), T));
                *f.k3.borrow_mut() = then.clone();
                let reply = f.send(Command::Confirm { token }, T + 1);
                assert!(matches!(reply, Reply::Done(_)), "{then}: {reply:?}");
                let acted: Vec<String> = f.acted().into_iter().map(|(method, _)| method).collect();
                assert_eq!(acted, [method], "{then}: once");
            }
        }
    }

    /// The same texts and hashes are in `web/app.test.mjs`.
    #[test]
    fn the_prompt_hash_is_the_one_the_page_computes() {
        for (text, hash) in [
            ("", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            ("Allow Bash: rm -rf build?", "0b88f98713d366818cd83aed29265cd5a9d0aed6a2dc234c29b950d64d45ed58"),
            (
                "\u{c4}rger \u{65e5}\u{672c} \u{1f600} \u{2013} ok?",
                "20c22abdc02bcf101767740432be37ee0fac0a6406137345ff1b41d362b17a49",
            ),
            ("one\r\ntwo\n\tthree\n", "d12e6d149aa8e02d786bc53cddaba2d0c336ef8de02151b82f6d410022dbc990"),
        ] {
            assert_eq!(prompt_hash(text), hash, "{text:?}");
        }
    }

    #[test]
    fn an_approve_answers_only_the_question_shown_blanked_very_long_or_absent() {
        let mut f = fixture(BridgeConfig::default());
        let long = "Allow this step of the plan?\n".repeat(4000);
        let blanked = "Allow Bash: deploy token=abcdef0123456789";
        for (shown, now) in [
            (long.clone(), format!("{long}And delete it?")),
            (redact(blanked), format!("{blanked} --force")),
            ("Run `ls`?".into(), String::new()),
            (String::new(), "Run `ls`?".into()),
        ] {
            let ask = |msg: &str| k3("claude", json!({"state": "blocked", "kind": "permission", "msg": msg}));
            let what: String = now.chars().rev().take(20).collect();
            *f.k3.borrow_mut() = ask(&now);
            let reply = approve_with(&mut f, Some(&sha_hex(&shown)));
            assert!(matches!(&reply, Reply::Failed(m) if m.starts_with("prompt_changed")), "{what}: {reply:?}");
            assert!(f.acted().is_empty(), "{what}: nothing pressed");
            *f.k3.borrow_mut() = ask(&shown);
            assert!(matches!(approve_with(&mut f, Some(&sha_hex(&shown))), Reply::Done(_)), "{what}: the one shown");
            assert_eq!(f.acted().len(), 1, "{what}");
        }
        // The hash is of the blanked text a client is shown, never of the secret behind it.
        *f.k3.borrow_mut() = k3("claude", json!({"state": "blocked", "kind": "permission", "msg": blanked}));
        assert_ne!(redact(blanked), blanked);
        assert!(matches!(approve_with(&mut f, Some(&sha_hex(blanked))), Reply::Failed(_)));
        assert!(f.acted().is_empty());
        assert!(matches!(approve_with(&mut f, Some(&sha_hex(&redact(blanked)))), Reply::Done(_)));
        // The question was answered at the machine: nothing waits any more.
        f.acted();
        *f.k3.borrow_mut() = k3("claude", json!({"state": "working"}));
        let reply = approve_with(&mut f, Some(&sha_hex("")));
        assert!(matches!(&reply, Reply::Failed(m) if m.contains("not waiting on you")), "{reply:?}");
        assert!(f.acted().is_empty());
    }
}
