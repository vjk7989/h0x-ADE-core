//! Core events turned into notices for a person away from the screen: it
//! needs you, it is done, it hit an error, it finished. At most one notice
//! per terminal per quiet period (default 10 s); a newer one replaces a
//! waiting one, and going back to work drops it.

use super::command::{label, prompt_hash};
use super::redact;
use crate::cli::output::{cwd, status};
use crate::paths::Paths;
use crate::rpc::RpcError;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// Most characters of each field; what it says may come from another machine.
const MAX_AGENT: usize = 64;
const MAX_FOLDER: usize = 200;
const MAX_EXCERPT: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Blocked on a person (a permission, a question).
    NeedsYou,
    /// A turn ended.
    Done,
    Error,
    /// Its program exited or was killed.
    Finished,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub terminal: String,
    pub agent: String,
    pub folder: String,
    pub kind: Kind,
    /// What it said about it (its status message or title, else how it
    /// ended), redacted, at most 200 characters.
    pub excerpt: String,
    /// [`Command::Approve`](super::Command::Approve)'s hash of the status message at this moment.
    pub prompt: String,
}

pub struct Notices {
    quiet_ms: u64,
    /// Every terminal's record as last heard, by address.
    records: HashMap<String, Value>,
    /// When each terminal's last notice went out.
    sent: HashMap<String, u64>,
    /// Notices held back by the quiet period (sorted: notices come out in a stable order).
    waiting: BTreeMap<String, Notice>,
}

impl Notices {
    /// `terminals`: the subscription's snapshot.
    pub fn new(quiet_ms: u64, terminals: &Value) -> Notices {
        let mut notices = Notices { quiet_ms, records: HashMap::new(), sent: HashMap::new(), waiting: BTreeMap::new() };
        notices.remember(terminals);
        notices
    }

    fn remember(&mut self, terminals: &Value) {
        for t in terminals.as_array().into_iter().flatten() {
            if let Some(address) = t["address"].as_str() {
                self.records.insert(address.into(), t.clone());
            }
        }
    }

    /// One line from `events.subscribe` (an event, a `missed` snapshot, a
    /// heartbeat): the notices due now.
    pub fn line(&mut self, message: &Value, now: u64) -> Vec<Notice> {
        let params = &message["params"];
        match message["method"].as_str() {
            Some("missed") => {
                for record in params["terminals"].as_array().into_iter().flatten() {
                    let Some(address) = record["address"].as_str() else { continue };
                    if let Some(notice) = self.record(address, record) {
                        self.waiting.insert(notice.terminal.clone(), notice);
                    }
                }
            }
            Some("event") => {
                if let Some(notice) = self.event(params) {
                    self.waiting.insert(notice.terminal.clone(), notice);
                }
            }
            _ => {}
        }
        let quiet = self.quiet_ms;
        let due: Vec<String> = self
            .waiting
            .keys()
            .filter(|t| self.sent.get(*t).is_none_or(|at| now.saturating_sub(*at) >= quiet))
            .cloned()
            .collect();
        due.into_iter()
            .filter_map(|t| {
                self.sent.insert(t.clone(), now);
                self.waiting.remove(&t)
            })
            .collect()
    }

    /// A whole record (`created`, `missed`): for a terminal already known, a
    /// change of its status counts as a `status` event. The first one is silent.
    fn record(&mut self, address: &str, record: &Value) -> Option<Notice> {
        let old = self.records.insert(address.into(), record.clone())?;
        let (was, now) = (&old["status"], &record["status"]);
        if was == now {
            return None;
        }
        // Blocked on something else is a new question.
        let anew = now["state"] == "blocked" && (&was["msg"], &was["kind"]) != (&now["msg"], &now["kind"]);
        self.records.get_mut(address)?["status"] = if anew { Value::Null } else { was.clone() };
        self.event(&json!({"type": "status", "terminal": address, "data": {"status": now}}))
    }

    fn event(&mut self, params: &Value) -> Option<Notice> {
        let address = params["terminal"].as_str()?.to_string();
        let data = &params["data"];
        let kind = params["type"].as_str()?;
        if kind == "created" {
            return self.record(&address, data);
        }
        if kind == "restarted" {
            self.records.insert(address, data.clone());
            return None;
        }
        if kind == "removed" {
            self.records.remove(&address);
            self.sent.remove(&address);
            self.waiting.remove(&address);
            return None;
        }
        let record = self.records.entry(address.clone()).or_insert_with(|| json!({"address": address}));
        let kind = match kind {
            "title" => {
                record["title"] = data["title"].clone();
                return None;
            }
            "foreground" => {
                record["foreground"] = data.clone();
                return None;
            }
            "status" => {
                let was = record["status"]["state"].clone();
                record["status"] = data["status"].clone();
                let state = data["status"]["state"].as_str();
                if state == Some("working") {
                    self.waiting.remove(&address);
                }
                match state {
                    _ if was == data["status"]["state"] => return None,
                    Some("blocked") => Kind::NeedsYou,
                    Some("error") => Kind::Error,
                    _ => return None,
                }
            }
            // A turn ending blocked or in error is told by its status.
            "turn" if matches!(data["state"].as_str(), Some("done" | "idle")) => Kind::Done,
            "finished" => {
                record["state"] = "finished".into();
                (record["exit_code"], record["signal"]) = (data["exit_code"].clone(), data["signal"].clone());
                Kind::Finished
            }
            _ => return None,
        };
        let said =
            [&record["status"]["msg"], &record["title"]].into_iter().filter_map(Value::as_str).find(|s| !s.is_empty());
        let prompt = prompt_hash(record["status"]["msg"].as_str().unwrap_or_default());
        let excerpt = match (kind, said) {
            (Kind::Finished, _) => match data["reason"].as_str() {
                Some(reason) if reason != "exited" => reason.into(),
                _ => status(record).0,
            },
            (_, said) => said.unwrap_or_default().into(),
        };
        Some(Notice {
            terminal: address,
            agent: short(&label(record), MAX_AGENT),
            folder: short(cwd(record).unwrap_or_default(), MAX_FOLDER),
            kind,
            excerpt: short(&excerpt, MAX_EXCERPT),
            prompt,
        })
    }
}

/// `text` redacted, then cut to at most `max` characters, the last one `…` if cut.
fn short(text: &str, max: usize) -> String {
    let mut text = redact(text);
    if text.chars().nth(max).is_some() {
        text = text.chars().take(max - 1).chain(['…']).collect();
    }
    text
}

/// Subscribes to every terminal here and on connected machines and calls
/// `on` with each notice until the core goes away.
pub fn watch(paths: &Paths, quiet_ms: u64, mut on: impl FnMut(Notice)) -> Result<(), RpcError> {
    use std::io::BufRead;
    let stream = crate::client::connect_or_start(paths)?;
    let mut reader = std::io::BufReader::new(&stream);
    let snapshot = crate::client::call_buffered(&mut reader, "events.subscribe", json!({}))?;
    let mut notices = Notices::new(quiet_ms, &snapshot["terminals"]);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let message = serde_json::from_str(&line).unwrap_or_default();
        notices.line(&message, crate::runtime::now_ms()).into_iter().for_each(&mut on);
    }
    Err(crate::client::explain_closed(paths, RpcError::new("unavailable", "the core went away", "")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, terminal: &str, data: Value) -> Value {
        json!({"jsonrpc": "2.0", "method": "event", "params": {"type": kind, "terminal": terminal, "data": data, "seq": 1}})
    }

    fn status(state: &str, msg: &str) -> Value {
        json!({"status": {"state": state, "app": "claude-code", "msg": msg}, "records": {}, "reported": true})
    }

    fn heartbeat() -> Value {
        json!({"jsonrpc": "2.0", "method": "heartbeat", "params": {"seq": 1}})
    }

    fn kinds(notices: Vec<Notice>) -> Vec<(String, Kind)> {
        notices.into_iter().map(|n| (n.terminal, n.kind)).collect()
    }

    fn snapshot() -> Value {
        json!([{"address": "t1", "argv": ["/usr/bin/claude"], "cwd": r"C:\work\app", "state": "live", "status": null},
               {"address": "m/t2", "argv": ["codex"], "cwd": "/srv/api", "state": "live", "status": null}])
    }

    #[test]
    fn status_turn_and_finished_become_notices() {
        let mut n = Notices::new(10_000, &snapshot());
        assert!(n.line(&event("status", "t1", status("working", "")), 0).is_empty());
        let blocked =
            n.line(&event("status", "t1", status("blocked", "Allow Bash: rm -rf build? token=abcdef0123456789")), 1);
        assert_eq!(
            blocked,
            [Notice {
                terminal: "t1".into(),
                agent: "claude-code".into(),
                folder: r"C:\work\app".into(),
                kind: Kind::NeedsYou,
                excerpt: "Allow Bash: rm -rf build? token=[redacted]".into(),
                prompt: prompt_hash("Allow Bash: rm -rf build? token=abcdef0123456789"),
            }]
        );
        assert!(n.line(&event("status", "t1", status("blocked", "again")), 20_000).is_empty(), "no change");
        assert!(n.line(&event("turn", "t1", json!({"turn": 1, "state": "blocked"})), 20_001).is_empty());
        n.line(&event("status", "t1", status("working", "")), 20_002);
        n.line(&event("status", "t1", status("done", "")), 30_000);
        let done = n.line(&event("turn", "t1", json!({"turn": 2, "state": "done"})), 30_000);
        assert_eq!((done[0].kind, done[0].excerpt.as_str()), (Kind::Done, ""));
        let error = n.line(&event("status", "m/t2", status("error", "")), 30_000);
        assert_eq!(
            (error[0].terminal.as_str(), error[0].kind, error[0].folder.as_str()),
            ("m/t2", Kind::Error, "/srv/api")
        );
        let end = json!({"reason": "exited", "exit_code": 3, "signal": null});
        let finished = n.line(&event("finished", "m/t2", end), 50_000);
        assert_eq!((finished[0].kind, finished[0].excerpt.as_str()), (Kind::Finished, "exit 3"));
        let killed = n.line(&event("finished", "t1", json!({"reason": "killed"})), 50_000);
        assert_eq!(killed[0].excerpt, "killed");
    }

    #[test]
    fn one_notice_per_terminal_per_quiet_period() {
        let mut n = Notices::new(10_000, &snapshot());
        let blocked = || event("status", "t1", status("blocked", "?"));
        let working = || event("status", "t1", status("working", ""));
        assert_eq!(kinds(n.line(&blocked(), 0)), [("t1".into(), Kind::NeedsYou)]);
        // Flapping: answered and blocked again within the period is held back...
        n.line(&working(), 1_000);
        assert!(n.line(&blocked(), 2_000).is_empty());
        assert!(n.line(&heartbeat(), 9_999).is_empty());
        // ...and other terminals are not held up by it.
        assert_eq!(kinds(n.line(&event("status", "m/t2", status("error", "")), 9_999)), [("m/t2".into(), Kind::Error)]);
        assert_eq!(kinds(n.line(&heartbeat(), 10_000)), [("t1".into(), Kind::NeedsYou)], "sent once the period ends");
        // Back at work before the period ends: the held notice is dropped.
        n.line(&working(), 11_000);
        assert!(n.line(&blocked(), 12_000).is_empty());
        n.line(&working(), 13_000);
        assert!(n.line(&heartbeat(), 30_000).is_empty());
        // A newer notice replaces a held one.
        assert_eq!(kinds(n.line(&blocked(), 40_000)), [("t1".into(), Kind::NeedsYou)]);
        assert!(n.line(&event("status", "t1", status("error", "")), 41_000).is_empty());
        assert!(n.line(&event("finished", "t1", json!({"reason": "exited", "exit_code": 0})), 42_000).is_empty());
        assert_eq!(kinds(n.line(&heartbeat(), 50_000)), [("t1".into(), Kind::Finished)]);
        // Removed terminals are forgotten, held notices included.
        n.line(&event("status", "t1", status("blocked", "")), 51_000);
        n.line(&event("removed", "t1", json!({})), 52_000);
        assert!(n.line(&heartbeat(), 70_000).is_empty());
    }

    #[test]
    fn a_burst_of_flapping_statuses_sends_one_now_and_the_last_later() {
        let mut n = Notices::new(10_000, &snapshot());
        let mut out = Vec::new();
        for at in 0..100u64 {
            let state = if at % 2 == 0 { "blocked" } else { "error" };
            out.extend(kinds(n.line(&event("status", "t1", status(state, "")), at)));
        }
        assert_eq!(out, [("t1".into(), Kind::NeedsYou)]);
        assert!(n.line(&heartbeat(), 9_999).is_empty());
        assert_eq!(kinds(n.line(&heartbeat(), 10_000)), [("t1".into(), Kind::Error)], "only the latest");
        assert!(n.line(&heartbeat(), 60_000).is_empty());
    }

    #[test]
    fn finished_without_any_earlier_status() {
        let mut n = Notices::new(0, &snapshot());
        let ended = |data: Value, terminal: &str, n: &mut Notices| {
            let mut out = n.line(&event("finished", terminal, data), 0);
            assert_eq!(out.len(), 1, "{terminal}");
            out.remove(0)
        };
        let unknown = ended(json!({"reason": "exited", "exit_code": 0}), "t9", &mut n);
        assert_eq!(
            unknown,
            Notice {
                terminal: "t9".into(),
                agent: String::new(),
                folder: String::new(),
                kind: Kind::Finished,
                excerpt: "exit 0".into(),
                prompt: prompt_hash(""),
            }
        );
        assert_eq!(ended(json!({"reason": "exited", "signal": 9}), "t8", &mut n).excerpt, "signal 9");
        assert_eq!(ended(json!({}), "t7", &mut n).excerpt, "ended");
        let remote = ended(json!({"reason": "killed"}), "m/t2", &mut n);
        assert_eq!(
            (remote.agent.as_str(), remote.folder.as_str(), remote.excerpt.as_str()),
            ("codex", "/srv/api", "killed")
        );
        let windows = ended(json!({"reason": "exited", "exit_code": 1}), "t1", &mut n);
        assert_eq!((windows.folder.as_str(), windows.excerpt.as_str()), (r"C:\work\app", "exit 1"));
    }

    #[test]
    fn excerpts_are_redacted_before_they_are_cut() {
        let mut n = Notices::new(0, &snapshot());
        let msg = format!("{} sk-abcdefghijklmnopqrstuv", "x".repeat(190));
        let cut = n.line(&event("status", "t1", status("blocked", &msg)), 0).remove(0).excerpt;
        assert_eq!(cut, format!("{} [redacte…", "x".repeat(190)));
        let wide = n.line(&event("status", "m/t2", status("error", &"é".repeat(500))), 0).remove(0).excerpt;
        assert_eq!(wide.chars().count(), 200, "characters, not bytes");
    }

    #[test]
    fn new_and_unknown_terminals_and_odd_lines() {
        let mut n = Notices::new(0, &Value::Null);
        let record = json!({"address": "t5", "argv": ["/bin/zsh"], "cwd": "/tmp", "state": "live"});
        n.line(&event("created", "t5", record), 0);
        n.line(&event("title", "t5", json!({"title": "make test"})), 0);
        let done = n.line(&event("turn", "t5", json!({"turn": 1, "state": "idle"})), 0);
        assert_eq!(
            (done[0].agent.as_str(), done[0].folder.as_str(), done[0].excerpt.as_str()),
            ("zsh", "/tmp", "make test")
        );
        let stranger = n.line(&event("status", "t6", status("blocked", "")), 0);
        assert_eq!((stranger[0].agent.as_str(), stranger[0].folder.as_str()), ("", ""));
        for odd in [
            Value::Null,
            json!({"method": "event"}),
            json!({"method": "event", "params": {"type": "size", "terminal": "t5"}}),
        ] {
            assert!(n.line(&odd, 0).is_empty(), "{odd}");
        }
        let missed = json!({"method": "missed", "params": {"seq": 9, "terminals": [{"address": "t7", "argv": ["x"], "cwd": "/y"}]}});
        n.line(&missed, 0);
        assert_eq!(n.line(&event("status", "t7", status("error", "")), 0)[0].folder, "/y");
        let long = "x".repeat(500);
        assert_eq!(n.line(&event("status", "t5", status("blocked", &long)), 0)[0].excerpt.chars().count(), 200);
    }

    #[test]
    fn a_notice_names_the_program_in_front_when_it_happened() {
        let mut n = Notices::new(0, &snapshot());
        let front = |name: &str, cwd: &str| json!({"pid": 7, "name": name, "argv": [name], "cwd": cwd});
        // The snapshot has no foreground; events set it, switch it and clear it, here and on a machine.
        for (address, foreground, agent, folder) in [
            ("t1", None, "claude-code", r"C:\work\app"),
            ("t1", Some(front("claude.exe", r"C:\work\web")), "claude-code", r"C:\work\web"),
            ("t1", Some(front("ssh.exe", r"C:\Users\me")), "ssh", r"C:\Users\me"),
            ("t1", Some(json!({"name": "claude", "cwd": "/srv"})), "claude", "/srv"),
            // Cleared: back to what the terminal was started with.
            ("t1", Some(Value::Null), "claude-code", r"C:\work\app"),
            ("m/t2", Some(front("tmux", "/srv/api")), "tmux", "/srv/api"),
            // Unheard of before: known by its foreground only.
            ("t9", Some(front("wsl.exe", "/x")), "wsl", "/x"),
            ("t9", Some(Value::Null), "", ""),
        ] {
            let case = format!("{address} {foreground:?}");
            if let Some(data) = foreground {
                assert!(n.line(&event("foreground", address, data), 0).is_empty(), "{case}: no notice by itself");
            }
            n.line(&event("status", address, status("working", "")), 0);
            let said = n.line(&event("status", address, status("blocked", "?")), 0);
            assert_eq!(said.len(), 1, "{case}");
            assert_eq!((said[0].agent.as_str(), said[0].folder.as_str()), (agent, folder), "{case}");
        }
    }

    #[test]
    fn a_foreground_from_the_snapshot_names_the_program_too() {
        let ssh = json!({"name": "ssh", "argv": ["ssh", "build"], "cwd": "/srv"});
        let mut n = Notices::new(
            0,
            &json!([{"address": "t1", "argv": ["claude"], "cwd": "/work", "state": "live", "foreground": ssh}]),
        );
        let said = n.line(&event("status", "t1", status("blocked", "")), 0);
        assert_eq!((said[0].agent.as_str(), said[0].folder.as_str()), ("ssh", "/srv"));
    }

    #[test]
    fn each_field_is_cut_one_character_over_its_limit_and_never_at_it() {
        let notice = |agent: &str, folder: &str, msg: &str| {
            let record = json!([{"address": "m/t1", "argv": ["claude"], "cwd": folder, "state": "live"}]);
            let data = json!({"status": {"state": "blocked", "app": agent, "msg": msg}});
            Notices::new(0, &record).line(&event("status", "m/t1", data), 0).remove(0)
        };
        for wide in ["x", "é", "🎉", "\u{301}"] {
            let of = |n: usize| wide.repeat(n);
            let cut = |n: usize| format!("{}…", of(n - 1));
            let whole = notice(&of(64), &of(200), &of(200));
            assert_eq!((whole.agent, whole.folder, whole.excerpt), (of(64), of(200), of(200)), "{wide}");
            let over = notice(&of(65), &of(201), &of(201));
            assert_eq!((over.agent, over.folder, over.excerpt), (cut(64), cut(200), cut(200)), "{wide}");
        }
        let empty = notice("", "", "");
        assert_eq!((empty.agent.as_str(), empty.folder.as_str(), empty.excerpt.as_str()), ("claude", "", ""));
        let windows = notice("claude-code", &format!(r"C:\work\{}", "é".repeat(300)), "?");
        assert_eq!(windows.folder, format!(r"C:\work\{}…", "é".repeat(191)));
        // What counts is the length after the key is blanked, in every field.
        let key = format!("sk-{}", "Zq9".repeat(60));
        let folder = format!("/{} {key}", "d".repeat(188));
        let blanked = notice(&key, &folder, &format!("{} {key}", "m".repeat(189)));
        assert_eq!(blanked.agent, "[redacted]");
        assert_eq!(blanked.folder, folder.replace(&key, "[redacted]"));
        assert_eq!(blanked.excerpt, format!("{} [redacted]", "m".repeat(189)));
    }

    #[test]
    fn a_finish_reason_is_blanked_and_cut_and_the_address_never_changes() {
        let key = format!("sk-{}", "Zq9".repeat(8));
        let address = format!("{key}/{}", "t".repeat(300));
        let finished = |reason: &str| {
            let end = event("finished", &address, json!({"reason": reason}));
            let notice = Notices::new(0, &Value::Null).line(&end, 0).remove(0);
            assert_eq!((notice.terminal.as_str(), notice.kind), (address.as_str(), Kind::Finished));
            notice.excerpt
        };
        assert_eq!(finished(&format!("stopped by {key}")), "stopped by [redacted]");
        assert_eq!(finished(&"é".repeat(200)), "é".repeat(200));
        assert_eq!(finished(&"é".repeat(201)), format!("{}…", "é".repeat(199)));
        assert_eq!(finished(&format!("{} {key}", "x".repeat(195))), format!("{} [re…", "x".repeat(195)));
        assert_eq!(finished(""), "");
    }

    #[test]
    fn an_event_that_came_together_with_the_reply_becomes_a_notice() {
        let name = format!("h0x-core-test-{}", crate::platform::random_hex());
        let root = crate::platform::test_scratch().join(&name);
        let socket =
            if cfg!(windows) { std::path::Path::new(r"\\.\pipe\").join(&name) } else { root.join("core.sock") };
        let paths = Paths {
            socket,
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let listener = crate::platform::listen(&paths.socket).unwrap();
        std::thread::spawn(move || {
            let mut stream = listener.incoming().next().unwrap().unwrap();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(&stream), &mut String::new()).unwrap();
            let reply = json!({"jsonrpc": "2.0", "id": 1, "result": {"terminals": snapshot()}});
            let asks = event("status", "t1", status("blocked", "Allow?"));
            let fails = event("status", "m/t2", status("error", ""));
            std::io::Write::write_all(&mut stream, format!("{reply}\n{asks}\n{fails}\n").as_bytes()).unwrap();
            // Open until the other side has read it all and leaves.
            let _ = std::io::Read::read(&mut stream, &mut [0]);
        });
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::spawn(move || watch(&paths, 10_000, |notice| tell.send(notice).unwrap()));
        let next = || told.recv_timeout(std::time::Duration::from_secs(10)).expect("a notice");
        assert_eq!(kinds(vec![next(), next()]), [("t1".into(), Kind::NeedsYou), ("m/t2".into(), Kind::Error)]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A record of `address`, as `created` and `missed` carry it.
    fn whole(address: &str, state: Option<&str>, msg: &str) -> Value {
        let status = state.map_or(Value::Null, |s| json!({"state": s, "app": "claude-code", "msg": msg}));
        json!({"address": address, "argv": ["claude"], "cwd": "/srv/api", "state": "live", "status": status})
    }

    fn missed(terminals: Value) -> Value {
        json!({"jsonrpc": "2.0", "method": "missed", "params": {"seq": 9, "terminals": terminals}})
    }

    #[test]
    fn a_question_asked_while_the_line_was_down_becomes_one_notice_when_it_is_back() {
        for before in [Some("working"), Some("idle"), None] {
            for by_missed in [false, true] {
                let case = format!("{before:?}, missed {by_missed}");
                let back = |record: Value| {
                    if by_missed { missed(json!([record])) } else { event("created", "mac/t2", record) }
                };
                let mut n = Notices::new(0, &json!([whole("mac/t2", before, "")]));
                let told = n.line(&back(whole("mac/t2", Some("blocked"), "Run the tests?")), 0);
                assert_eq!(told.len(), 1, "{case}");
                assert_eq!((told[0].terminal.as_str(), told[0].kind), ("mac/t2", Kind::NeedsYou), "{case}");
                assert_eq!(
                    (told[0].excerpt.as_str(), told[0].folder.as_str()),
                    ("Run the tests?", "/srv/api"),
                    "{case}"
                );
                assert_eq!(told[0].prompt, prompt_hash("Run the tests?"), "{case}");
                // The line drops again and the question is still open.
                assert!(n.line(&back(whole("mac/t2", Some("blocked"), "Run the tests?")), 1).is_empty(), "{case}");
                assert!(
                    n.line(&event("status", "mac/t2", status("blocked", "Run the tests?")), 2).is_empty(),
                    "{case}"
                );
                assert!(n.line(&heartbeat(), 60_000).is_empty(), "{case}");
            }
        }
    }

    #[test]
    fn a_question_found_when_the_line_is_back_waits_for_the_quiet_period_and_goes_when_work_goes_on() {
        let mut n = Notices::new(10_000, &json!([whole("mac/t2", Some("working"), "")]));
        assert_eq!(n.line(&event("status", "mac/t2", status("blocked", "One?")), 0).len(), 1);
        n.line(&event("status", "mac/t2", status("working", "")), 1_000);
        let asks = || missed(json!([whole("mac/t2", Some("blocked"), "Two?")]));
        assert!(n.line(&asks(), 2_000).is_empty(), "held back");
        assert_eq!(kinds(n.line(&heartbeat(), 10_000)), [("mac/t2".into(), Kind::NeedsYou)]);
        n.line(&event("status", "mac/t2", status("working", "")), 11_000);
        assert!(n.line(&asks(), 12_000).is_empty(), "held back");
        // Answered during another gap.
        assert!(n.line(&missed(json!([whole("mac/t2", Some("working"), "")])), 13_000).is_empty());
        assert!(n.line(&heartbeat(), 60_000).is_empty(), "no longer asked");
    }

    #[test]
    fn terminals_first_heard_of_and_unchanged_records_make_no_notice() {
        let open = || {
            json!([whole("mac/t1", Some("blocked"), "?"), whole("mac/t2", Some("blocked"), "?"), whole("t3", None, "")])
        };
        // A computer's first connect, one record each or all together.
        for by_missed in [false, true] {
            let mut n = Notices::new(0, &Value::Null);
            if by_missed {
                assert!(n.line(&missed(open()), 0).is_empty());
            } else {
                for record in open().as_array().unwrap() {
                    let address = record["address"].as_str().unwrap();
                    assert!(n.line(&event("created", address, record.clone()), 0).is_empty(), "{address}");
                }
            }
            assert!(n.line(&missed(open()), 1).is_empty(), "nothing changed");
        }
        let mut n = Notices::new(0, &open());
        assert!(n.line(&missed(open()), 0).is_empty(), "already open in the snapshot");
        // A renamed computer: its terminals go and come under the new name.
        assert!(n.line(&event("removed", "mac/t1", json!({})), 1).is_empty());
        assert!(n.line(&event("created", "desk/t1", whole("desk/t1", Some("blocked"), "?")), 1).is_empty());
        for odd in [Value::Null, json!([]), json!("x"), json!([null, 5, {}, {"address": null}])] {
            assert!(n.line(&missed(odd.clone()), 2).is_empty(), "{odd}");
        }
    }
}
