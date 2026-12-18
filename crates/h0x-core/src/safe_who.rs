//! Which agent made a call the guard judged. The journal does not say, so the core tells from the
//! sessions: a call goes to the one terminal bound to a guarded agent (`safeagents.rs`) that either is
//! the only one, or whose Claude session shows the same call. No match is "unknown", never a guess.
//!
//! The answers are kept in `<state>/safeagents-who.jsonl`; `h0x-core safe calls` joins them on time and tool.

use crate::safe_journal::Entry;
use crate::terminals::Terminal;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const WHO_FILE: &str = "safeagents-who.jsonl";
/// The answers file is cut to its newest half when it passes this.
const KEEP_BYTES: u64 = 2 << 20;
/// How much of the end of a session file is looked at.
const SESSION_TAIL: u64 = 256 << 10;
/// The most journal bytes taken in one go; a line longer than this is skipped.
const CHUNK: usize = 4 << 20;
/// A call nobody could be named for is tried again for this long.
const RETRY_MS: u64 = 60_000;
/// How far a session line's time may be from the journal's.
const WINDOW_MS: u64 = 120_000;
const EVERY: Duration = Duration::from_secs(5);
const GUARD_LABEL: &str = "h0x.guard";

/// One answer: this call (time and tool) came from this terminal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Who {
    pub time_ms: u64,
    pub tool: String,
    pub terminal: String,
    pub name: String,
}

/// A live terminal with a guarded agent in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Cand {
    pub terminal: String,
    pub name: String,
    pub folder: String,
    /// Its Claude session id, from the `h0x.session` label.
    pub session: Option<String>,
}

pub struct Found {
    pub who: Who,
    pub blocked: bool,
}

/// The journal read from where it was last read: only new bytes, nothing when its size is the same.
struct Follow {
    offset: u64,
}

impl Follow {
    fn changed(&self, journal: &Path) -> bool {
        std::fs::metadata(journal).is_ok_and(|m| m.len() != self.offset)
    }

    /// The complete new lines that are calls. A shorter file starts again from 0; a half line waits.
    fn read_new(&mut self, journal: &Path) -> Vec<Entry> {
        let Ok(mut file) = std::fs::File::open(journal) else { return Vec::new() };
        let Ok(len) = file.metadata().map(|m| m.len()) else { return Vec::new() };
        if len < self.offset {
            self.offset = 0;
        }
        let mut buf = Vec::new();
        if file.seek(SeekFrom::Start(self.offset)).is_err() || file.take(CHUNK as u64).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
            if buf.len() == CHUNK {
                self.offset += CHUNK as u64; // one huge line: skipped
            }
            return Vec::new();
        };
        self.offset += end as u64 + 1;
        String::from_utf8_lossy(&buf[..end]).lines().filter_map(crate::safe_journal::entry).collect()
    }
}

pub struct Watch {
    follow: Follow,
    /// Calls not placed yet, with when they were first seen.
    pending: Vec<(Entry, u64)>,
}

impl Watch {
    /// Starts at the end of the journal: calls from before are nobody's to name now.
    pub fn at_end(journal: &Path) -> Watch {
        Watch { follow: Follow { offset: std::fs::metadata(journal).map_or(0, |m| m.len()) }, pending: Vec::new() }
    }

    /// One look. `cands` and `tail` are asked for only when there is a call to place.
    pub fn tick(
        &mut self,
        journal: &Path,
        now_ms: u64,
        cands: &dyn Fn() -> Vec<Cand>,
        tail: &dyn Fn(&Cand) -> Option<String>,
    ) -> Vec<Found> {
        if self.follow.changed(journal) {
            let seen = self.follow.read_new(journal);
            self.pending.extend(seen.into_iter().map(|e| (e, now_ms)));
        }
        if self.pending.is_empty() {
            return Vec::new();
        }
        let cands = cands();
        let mut found = Vec::new();
        self.pending.retain(|(e, first)| match pick(e, &cands, tail) {
            Some(c) => {
                let who = Who {
                    time_ms: e.time_ms,
                    tool: e.shown.clone(),
                    terminal: c.terminal.clone(),
                    name: c.name.clone(),
                };
                found.push(Found { who, blocked: e.blocked });
                false
            }
            None => now_ms.saturating_sub(*first) < RETRY_MS,
        });
        found
    }
}

/// The one candidate this call came from: the only one there is, else the only one whose session shows it.
fn pick<'a>(e: &Entry, cands: &'a [Cand], tail: &dyn Fn(&Cand) -> Option<String>) -> Option<&'a Cand> {
    if let [only] = cands {
        return Some(only);
    }
    let mut hits = cands.iter().filter(|c| tail(c).is_some_and(|t| in_session(&t, e)));
    match (hits.next(), hits.next()) {
        (Some(one), None) => Some(one),
        _ => None,
    }
}

/// Whether the session text (JSON lines) shows this call close in time: the guard's "blocked" notice for a
/// block, the same tool call with the same input otherwise. A subagent's side chain is not looked at.
fn in_session(text: &str, e: &Entry) -> bool {
    let notice = format!("[safeagents] blocked call to `{}`", e.tool);
    text.lines().any(|line| {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return false };
        if v["isSidechain"] == true || v["type"] != "assistant" {
            return false;
        }
        let Some(at) = v["timestamp"].as_str().and_then(iso_ms) else { return false };
        if at.abs_diff(e.time_ms) > WINDOW_MS {
            return false;
        }
        v["message"]["content"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                if e.blocked {
                    item["type"] == "text" && item["text"].as_str().is_some_and(|t| t.contains(&notice))
                } else {
                    item["type"] == "tool_use"
                        && item["name"].as_str() == Some(e.tool.as_str())
                        && item["input"] == e.input
                }
            })
        })
    })
}

/// `2026-12-18T22:23:45.123Z` as milliseconds since 1970; anything else is none.
fn iso_ms(s: &str) -> Option<u64> {
    let (date, time) = s.strip_suffix('Z')?.split_once('T')?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.splitn(3, ':').map(|p| p.parse::<i64>().ok());
    let (h, mi, sec) = (t.next()??, t.next()??, t.next()??);
    if !(1..=12).contains(&m)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..61).contains(&sec)
    {
        return None;
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms: i64 = format!("{frac:0<3}")[..3].parse().ok()?;
    // Days from 1970-01-01 (civil calendar).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from((((days * 24 + h) * 60 + mi) * 60 + sec) * 1000 + ms).ok()
}

/// Every answer kept (the newest last); a missing or unreadable file is none.
fn load(state: &Path) -> Vec<Who> {
    let text = std::fs::read_to_string(state.join(WHO_FILE)).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Add answers; past 2 MB only the newest half stays.
pub fn record(state: &Path, found: &[Who]) {
    let file = state.join(WHO_FILE);
    let mut text = String::new();
    for w in found {
        if let Ok(line) = serde_json::to_string(w) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    let wrote = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if wrote.is_err() || std::fs::metadata(&file).map_or(0, |m| m.len()) <= KEEP_BYTES {
        return;
    }
    if let Ok(all) = std::fs::read(&file) {
        let from = all.len() / 2;
        let cut = all[from..].iter().position(|b| *b == b'\n').map_or(all.len(), |i| from + i + 1);
        let _ = crate::paths::write_atomic(&file, &all[cut..]);
    }
}

/// Fill the `terminal` and `agent` of the calls in `safe calls` output. A call two terminals both claim stays unknown.
pub fn fill(json: &mut serde_json::Value, state: &Path) {
    use std::collections::hash_map::Entry as Slot;
    let all = load(state);
    let mut by_call: std::collections::HashMap<(u64, &str), Option<&Who>> = Default::default();
    for w in &all {
        match by_call.entry((w.time_ms, w.tool.as_str())) {
            Slot::Vacant(v) => {
                v.insert(Some(w));
            }
            Slot::Occupied(mut o) => {
                if o.get().is_some_and(|p| p.terminal != w.terminal) {
                    *o.get_mut() = None;
                }
            }
        }
    }
    let Some(calls) = json["calls"].as_array_mut() else { return };
    for c in calls {
        let (Some(time), Some(tool)) = (c["time_ms"].as_u64(), c["tool"].as_str()) else { continue };
        if let Some(Some(w)) = by_call.get(&(time, tool)) {
            let (terminal, name) = (w.terminal.clone(), w.name.clone());
            c["terminal"] = terminal.into();
            c["agent"] = name.into();
        }
    }
}

fn agent_name(t: &Terminal) -> String {
    match t.agent.as_ref().map(|a| a.agent.as_str()) {
        None | Some("claude") => "Claude Code".into(),
        Some(other) => other.into(),
    }
}

/// The live terminals the guard's agents are bound to. A remote terminal is never bound, so never here.
fn candidates(core: &crate::runtime::Core, state: &Path) -> Vec<Cand> {
    let mut seen = std::collections::BTreeSet::new();
    let st = core.lock();
    crate::safeagents::bound_terminals(state)
        .into_iter()
        .filter(|(_, terminal)| seen.insert(terminal.clone()))
        .filter_map(|(_, terminal)| {
            let t = st.reg.terminals.get(&crate::terminals::parse_id(&terminal)?).filter(|t| t.is_live())?;
            Some(Cand {
                name: agent_name(t),
                folder: t.last_cwd.clone().unwrap_or_else(|| t.cwd.clone()),
                session: t.labels.get("h0x.session").and_then(|s| s.strip_prefix("claude:")).map(str::to_string),
                terminal,
            })
        })
        .collect()
}

/// Raise `h0x.guard` on each terminal by the blocked calls just placed there. It only rises.
fn flag_blocks(core: &crate::runtime::Core, found: &[Found]) -> bool {
    let mut raised: std::collections::BTreeMap<u32, u64> = Default::default();
    for f in found.iter().filter(|f| f.blocked) {
        if let Some(id) = crate::terminals::parse_id(&f.who.terminal) {
            *raised.entry(id).or_default() += 1;
        }
    }
    let mut st = core.lock();
    let mut any = false;
    for (id, n) in raised {
        let Some(t) = st.reg.terminals.get(&id) else { continue };
        let was = t.clone();
        let total = t.labels.get(GUARD_LABEL).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).saturating_add(n);
        let changes = [(GUARD_LABEL.to_string(), total.to_string())].into();
        if st.reg.label(id, &changes).is_ok() {
            let labels = serde_json::to_value(&st.reg.terminals[&id].labels).unwrap_or_default();
            core.emit_from(&mut st, "labels", id, serde_json::json!({"labels": labels}), Some(&was));
            any = true;
        }
    }
    if any {
        core.save(&st);
    }
    any
}

/// Every 5 s: place the calls the guard wrote since the last look. Costs a file size check when nothing happened.
pub async fn watch(core: Arc<crate::runtime::Core>) {
    let Some(journal) = crate::safeagents::journal_path() else { return };
    let state = core.paths.state.clone();
    let mut watch = Watch::at_end(&journal);
    loop {
        tokio::time::sleep(EVERY).await;
        let (c, s, j) = (core.clone(), state.clone(), journal.clone());
        let Ok((back, labelled)) = tokio::task::spawn_blocking(move || {
            let cands = || candidates(&c, &s);
            let tail = |cand: &Cand| crate::sessions::claude_tail(&cand.folder, cand.session.as_deref()?, SESSION_TAIL);
            let found = watch.tick(&j, crate::runtime::now_ms(), &cands, &tail);
            if !found.is_empty() {
                record(&s, &found.iter().map(|f| f.who.clone()).collect::<Vec<_>>());
            }
            let labelled = flag_blocks(&c, &found);
            (watch, labelled)
        })
        .await
        else {
            return;
        };
        watch = back;
        if labelled {
            let _ = core.flush_saved().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("h0x-safe-who-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn jline(t: f64, verdict: &str, tool: &str, cmd: &str) -> String {
        let args = serde_json::json!({ "command": cmd }).to_string();
        format!("{}\n", serde_json::json!({"id": 1, "time": t, "verdict": verdict, "tool": tool, "arguments": args}))
    }

    fn cand(terminal: &str) -> Cand {
        Cand {
            terminal: terminal.into(),
            name: "Claude Code".into(),
            folder: "/w".into(),
            session: Some(terminal.into()),
        }
    }

    fn entry(t: f64, verdict: &str, tool: &str, cmd: &str) -> Entry {
        crate::safe_journal::entry(jline(t, verdict, tool, cmd).trim()).unwrap()
    }

    /// A Claude session line at `iso` with one content item.
    fn session_line(iso: &str, item: serde_json::Value, extra: serde_json::Value) -> String {
        let mut v = serde_json::json!({"type": "assistant", "timestamp": iso, "message": {"content": [item]}});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        format!("{v}\n")
    }

    fn text(s: &str) -> serde_json::Value {
        serde_json::json!({"type": "text", "text": s})
    }

    fn tool_use(name: &str, cmd: &str) -> serde_json::Value {
        serde_json::json!({"type": "tool_use", "name": name, "input": {"command": cmd}})
    }

    #[test]
    fn iso_times_parse_to_epoch_milliseconds_and_nothing_else_does() {
        assert_eq!(iso_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(iso_ms("2026-12-18T22:23:45.123Z"), Some(1_797_632_625_123));
        assert_eq!(iso_ms("2026-12-18T22:23:45Z"), Some(1_797_632_625_000));
        assert_eq!(iso_ms("2026-12-18T22:23:45.5Z"), Some(1_797_632_625_500));
        assert_eq!(iso_ms("2024-02-29T00:00:00Z"), Some(1_709_164_800_000), "leap day");
        for bad in [
            "",
            "2026-12-18",
            "2026-12-18T22:23:45",
            "2026-13-18T00:00:00Z",
            "2026-12-18T24:00:00Z",
            "x-y-zT1:2:3Z",
            "1969-12-31T00:00:00Z",
            "2026-12-18T22:23:45.1xZ",
        ] {
            assert_eq!(iso_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_new_bytes_are_read_a_half_line_waits_and_a_shorter_file_starts_over() {
        let d = dir("follow");
        let j = d.join("j.jsonl");
        assert_eq!(Watch::at_end(&j).follow.offset, 0, "no journal yet");
        std::fs::write(&j, jline(1.0, "blocked", "Bash", "old")).unwrap();
        let mut w = Watch::at_end(&j);
        assert!(!w.follow.changed(&j), "same size: nothing to read");
        let none = |_: &Cand| None;
        let no_cands = || vec![cand("t1")];
        assert!(w.tick(&j, 0, &no_cands, &none).is_empty(), "calls from before are nobody's");
        let mut text = jline(2.0, "flagged", "Bash", "new");
        let half = text.split_off(10);
        std::fs::OpenOptions::new().append(true).open(&j).unwrap().write_all(text.as_bytes()).unwrap();
        assert!(w.tick(&j, 0, &no_cands, &none).is_empty(), "half a line waits");
        std::fs::OpenOptions::new().append(true).open(&j).unwrap().write_all(half.as_bytes()).unwrap();
        let got = w.tick(&j, 0, &no_cands, &none);
        assert_eq!((got.len(), got[0].who.time_ms, got[0].who.terminal.as_str()), (1, 2000, "t1"));
        // truncated: starts again from 0, and reads the new first line
        std::fs::write(&j, jline(3.0, "blocked", "Bash", "x")).unwrap();
        let got = w.tick(&j, 0, &no_cands, &none);
        assert_eq!((got.len(), got[0].who.time_ms, got[0].blocked), (1, 3000, true));
        // not a call, not JSON, a line of another verdict: skipped
        std::fs::OpenOptions::new()
            .append(true)
            .open(&j)
            .unwrap()
            .write_all(
                format!("garbage\n{}{}", jline(4.0, "allowed", "Bash", "y"), jline(5.0, "flagged", "Bash", "z"))
                    .as_bytes(),
            )
            .unwrap();
        let got = w.tick(&j, 0, &no_cands, &none);
        assert_eq!(got.iter().map(|f| f.who.time_ms).collect::<Vec<_>>(), [5000]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_huge_line_is_skipped_and_the_next_ones_are_read() {
        let d = dir("huge");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let big = format!("{{\"pad\":\"{}\"}}\n", "x".repeat(CHUNK + 10));
        std::fs::write(&j, format!("{big}{}", jline(7.0, "flagged", "Bash", "after"))).unwrap();
        let cands = || vec![cand("t1")];
        let none = |_: &Cand| None;
        let mut times = Vec::new();
        for _ in 0..4 {
            times.extend(w.tick(&j, 0, &cands, &none).iter().map(|f| f.who.time_ms));
        }
        assert_eq!(times, [7000]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn one_candidate_is_the_answer_two_need_their_session_to_show_the_call() {
        let e = entry(1_797_632_625.0, "blocked", "Bash", "curl x");
        let none = |_: &Cand| None;
        assert_eq!(pick(&e, &[cand("t1")], &none).map(|c| c.terminal.as_str()), Some("t1"));
        assert!(pick(&e, &[], &none).is_none(), "nobody bound");
        assert!(pick(&e, &[cand("t1"), cand("t2")], &none).is_none(), "no session text: unknown");
        let blocked = session_line(
            "2026-12-18T22:23:45.500Z",
            text("[safeagents] blocked call to `Bash`: x"),
            serde_json::json!({}),
        );
        let sessions = |c: &Cand| (c.terminal == "t2").then(|| blocked.clone());
        let two = [cand("t1"), cand("t2")];
        assert_eq!(pick(&e, &two, &sessions).map(|c| c.terminal.as_str()), Some("t2"));
        // both show it: the same tool at the same second in two agents
        let both = |_: &Cand| Some(blocked.clone());
        assert!(pick(&e, &two, &both).is_none());
        // a terminal without a session label can only be the single candidate
        let mut nolabel = cand("t3");
        nolabel.session = None;
        assert!(pick(&e, &[nolabel.clone(), cand("t1")], &sessions).is_none());
        assert_eq!(pick(&e, &[nolabel], &none).map(|c| c.terminal.as_str()), Some("t3"));
    }

    #[test]
    fn a_session_shows_a_call_only_by_the_same_tool_input_time_and_not_from_a_side_chain() {
        let block = entry(1_797_632_625.0, "blocked", "Bash", "a");
        let flag = entry(1_797_632_625.0, "flagged", "Bash", "ls -la");
        let at = "2026-12-18T22:23:45.500Z";
        let none = serde_json::json!({});
        let notice = text("so [safeagents] blocked call to `Bash` it said");
        assert!(in_session(&session_line(at, notice.clone(), none.clone()), &block));
        assert!(
            !in_session(&session_line(at, text("[safeagents] blocked call to `Read`"), none.clone()), &block),
            "other tool"
        );
        assert!(
            !in_session(&session_line(at, tool_use("Bash", "a"), none.clone()), &block),
            "a block needs the notice"
        );
        assert!(!in_session(&session_line(at, notice.clone(), serde_json::json!({"isSidechain": true})), &block));
        assert!(
            !in_session(&session_line("2026-12-18T22:30:00.000Z", notice.clone(), none.clone()), &block),
            "too far in time"
        );
        assert!(
            in_session(&session_line("2026-12-18T22:25:44.000Z", notice.clone(), none.clone()), &block),
            "inside the window"
        );
        let mut no_time =
            serde_json::from_str::<serde_json::Value>(session_line(at, notice, none.clone()).trim()).unwrap();
        no_time.as_object_mut().unwrap().remove("timestamp");
        assert!(!in_session(&no_time.to_string(), &block), "no time: not shown");
        assert!(in_session(&session_line(at, tool_use("Bash", "ls -la"), none.clone()), &flag));
        assert!(!in_session(&session_line(at, tool_use("Bash", "ls"), none.clone()), &flag), "other input");
        assert!(!in_session(&session_line(at, text("[safeagents] blocked call to `Bash`"), none.clone()), &flag));
        assert!(!in_session("not json\n\n{\"type\":\"user\"}\n", &flag));
        let mut user =
            serde_json::from_str::<serde_json::Value>(session_line(at, tool_use("Bash", "ls -la"), none).trim())
                .unwrap();
        user["type"] = "user".into();
        assert!(!in_session(&user.to_string(), &flag));
    }

    #[test]
    fn a_call_placed_late_is_retried_for_a_minute_then_dropped() {
        let d = dir("retry");
        let j = d.join("j.jsonl");
        std::fs::write(&j, "").unwrap();
        let mut w = Watch::at_end(&j);
        let line = session_line(
            "2026-12-18T22:23:45.500Z",
            text("[safeagents] blocked call to `Bash`"),
            serde_json::json!({}),
        );
        std::fs::write(&j, jline(1_797_632_625.0, "blocked", "Bash", "a")).unwrap();
        let two = || vec![cand("t1"), cand("t2")];
        let nothing = |_: &Cand| None;
        assert!(w.tick(&j, 1_000, &two, &nothing).is_empty());
        let late = |c: &Cand| (c.terminal == "t1").then(|| line.clone());
        assert!(w.tick(&j, 30_000, &two, &nothing).is_empty(), "still waiting");
        let got = w.tick(&j, 31_000, &two, &late);
        assert_eq!((got.len(), got[0].who.terminal.as_str()), (1, "t1"));
        assert!(w.tick(&j, 32_000, &two, &late).is_empty(), "placed once");
        // never placed: dropped after 60 s, and not tried again
        std::fs::OpenOptions::new()
            .append(true)
            .open(&j)
            .unwrap()
            .write_all(jline(1_797_632_700.0, "blocked", "Bash", "b").as_bytes())
            .unwrap();
        assert!(w.tick(&j, 100_000, &two, &nothing).is_empty());
        assert!(w.tick(&j, 161_000, &two, &nothing).is_empty());
        assert!(w.pending.is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn answers_are_kept_joined_on_time_and_tool_and_a_contested_call_stays_unknown() {
        let d = dir("fill");
        let who = |t: u64, tool: &str, term: &str| Who {
            time_ms: t,
            tool: tool.into(),
            terminal: term.into(),
            name: "Claude Code".into(),
        };
        record(
            &d,
            &[
                who(1000, "Bash", "t1"),
                who(2000, "Bash", "t2"),
                who(2000, "Bash", "t3"),
                who(3000, "Bash", "t4"),
                who(3000, "Bash", "t4"),
            ],
        );
        std::fs::OpenOptions::new().append(true).open(d.join(WHO_FILE)).unwrap().write_all(b"junk\n").unwrap();
        let call = |t: u64, tool: &str| serde_json::json!({"time_ms": t, "tool": tool, "terminal": null, "agent": "Claude Code"});
        let mut json = serde_json::json!({"calls": [call(1000, "Bash"), call(1000, "Read"), call(2000, "Bash"), call(3000, "Bash"), {"x": 1}], "counts": {}});
        fill(&mut json, &d);
        let terminals: Vec<_> = json["calls"].as_array().unwrap().iter().map(|c| c["terminal"].clone()).collect();
        assert_eq!(
            terminals,
            [
                serde_json::json!("t1"),
                serde_json::Value::Null,
                serde_json::Value::Null,
                serde_json::json!("t4"),
                serde_json::Value::Null
            ]
        );
        let mut empty = serde_json::json!({"calls": [call(1, "Bash")]});
        fill(&mut empty, &d.join("nothing here"));
        assert!(empty["calls"][0]["terminal"].is_null());
        let mut odd = serde_json::json!({"calls": 5});
        fill(&mut odd, &d);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_answers_file_is_cut_to_its_newest_half() {
        let d = dir("cap");
        let many: Vec<Who> = (0..30_000u64)
            .map(|i| Who { time_ms: i, tool: "Bash".into(), terminal: "t1".into(), name: "x".repeat(40) })
            .collect();
        record(&d, &many);
        let kept = load(&d);
        let size = std::fs::metadata(d.join(WHO_FILE)).unwrap().len();
        assert!(size <= KEEP_BYTES, "{size}");
        assert!(kept.len() > 5_000 && kept.len() < 30_000, "{}", kept.len());
        assert_eq!(kept.last().unwrap().time_ms, 29_999, "the newest stay");
        assert_eq!(kept[0].time_ms, 30_000 - kept.len() as u64, "a whole line each, no gap");
        let _ = std::fs::remove_dir_all(d);
    }
}
