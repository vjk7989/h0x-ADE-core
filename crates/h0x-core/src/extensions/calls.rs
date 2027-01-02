//! What the `extensions.*` methods do with the decisions.

use super::decisions::{self, Action, Entry, Loaded, Reason, Verdict};
use super::plugins::{self, is_there, read_start};
use super::{Found, Item, Kind, Places, Source, codex, digest, kept, launch, mcp, place_of, project};
use crate::skillscan::Finding;
use crate::skillscan::cache::{Color, Report, ReportFinding, color_of, last_report};
use crate::skillscan::checks::{check_one, check_skill, pipes_remote_script};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

const LIST_BYTES: u64 = 8 << 20;
const RECENT: usize = 20;
const WHY_CHARS: usize = 200;

#[derive(Serialize, JsonSchema)]
pub struct ExtensionList {
    /// New and changed items are kept off (`extension_hold`, or a config.toml that can't be read).
    pub on: bool,
    /// What was changed outside the app; it was put back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<kept::Changed>,
    /// `ok`, `missing` (never started) or `broken`.
    pub state: String,
    pub error: Option<String>,
    pub blocks: Option<u64>,
    /// Whose starts are checked.
    pub agents: Vec<&'static str>,
    pub allowed: ExtensionCounts,
    /// Allowed items nobody has looked at.
    pub unreviewed: usize,
    /// On hold, newest first.
    pub held: Vec<ExtensionItem>,
    /// Blocked by the person.
    pub blocked: Vec<ExtensionItem>,
    /// Allowed MCP servers that may only be asked for the tools on their list.
    pub limited: Vec<ExtensionLimited>,
    /// The last blocks, newest first.
    pub log: Vec<ExtensionLine>,
    /// The last decisions that can be undone, newest first.
    pub recent: Vec<ExtensionDecision>,
}

#[derive(Serialize, JsonSchema, Default)]
pub struct ExtensionCounts {
    pub skills: usize,
    pub plugins: usize,
    pub servers: usize,
    #[serde(default, skip_serializing_if = "none")]
    pub agents: usize,
    #[serde(default, skip_serializing_if = "none")]
    pub projects: usize,
}

fn none(count: &usize) -> bool {
    *count == 0
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionItem {
    pub key: String,
    /// `skill`, `plugin`, `mcp` or `agent`.
    #[schemars(with = "String")]
    pub kind: Kind,
    pub name: String,
    pub place: String,
    pub project: bool,
    /// `Claude Code`, `Codex` or `Claude Code and Codex`.
    pub agent: String,
    /// What `allow` takes; none when the item couldn't be checked or is not on hold.
    pub digest: Option<String>,
    /// `new`, `changed`, `flagged` or `unchecked`; none when it is not on hold.
    #[schemars(with = "Option<String>")]
    pub reason: Option<Reason>,
    pub detail: String,
    pub changed: Vec<String>,
    /// Unix seconds.
    pub time: u64,
    /// How often a use was stopped.
    pub stops: u64,
    pub undo: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionLimited {
    pub key: String,
    pub name: String,
    pub place: String,
    pub project: bool,
    /// `Claude Code`, `Codex` or `Claude Code and Codex`.
    pub agent: String,
    pub tools: Vec<String>,
    /// Tools that were stopped and not decided, the newest last.
    pub asked: Vec<String>,
    /// The allowed contents.
    pub digest: String,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionLine {
    /// Unix seconds.
    pub time: u64,
    /// `skill`, `plugin`, `mcp` or `agent`.
    #[schemars(with = "String")]
    pub kind: Kind,
    pub name: String,
    pub place: String,
    /// `new`, `changed`, `flagged`, `unchecked` or `tool` (a tool that is not on the server's list).
    #[schemars(with = "String")]
    pub reason: Reason,
    /// `held` (put on hold) or `stopped` (a use was stopped).
    #[schemars(with = "String")]
    pub action: Action,
    /// The fingerprint of the held contents, if one was taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionDecision {
    pub key: String,
    /// `skill`, `plugin`, `mcp` or `agent`.
    #[schemars(with = "String")]
    pub kind: Kind,
    pub name: String,
    pub place: String,
    /// `Claude Code`, `Codex` or `Claude Code and Codex`.
    pub agent: String,
    /// `allowed` or `blocked`.
    pub action: String,
    /// Unix seconds.
    pub time: u64,
    pub undo: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct ExtensionStartResult {
    pub skills: usize,
    pub plugins: usize,
    pub servers: usize,
    /// Agent files.
    #[serde(default, skip_serializing_if = "none")]
    pub agents: usize,
    /// Projects whose settings start something.
    #[serde(default, skip_serializing_if = "none")]
    pub projects: usize,
    pub on: usize,
    pub held: usize,
    /// What could not be read, one sentence each.
    pub notes: Vec<String>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionStartParams {
    /// On the first check, new items go on hold too, instead of being allowed as they are.
    #[arg(long)]
    #[serde(default)]
    pub hold_all: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct ExtensionAllowParams {
    pub items: Vec<ExtensionShown>,
}

/// An item with the fingerprint that was shown for it.
#[derive(Serialize, Deserialize, JsonSchema)]
pub struct ExtensionShown {
    pub key: String,
    pub digest: String,
    /// Only for an MCP server: allow it with an empty tool list.
    #[serde(default)]
    pub tools_only: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[schemars(extend("required" = ["key", "tools"]))]
pub struct ExtensionToolsParams {
    /// The server's `key`.
    pub key: String,
    /// The whole list; `null` allows all tools again. It has to be given.
    #[serde(deserialize_with = "Option::deserialize")]
    pub tools: Option<Vec<String>>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionKeyParams {
    /// The item's `key` from `extensions list --json`.
    pub key: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct ExtensionWatchParams {
    /// `last` of an earlier answer, as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Value>,
    /// `seen` of an earlier answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct ExtensionSwitchParams {
    pub on: bool,
}

pub fn list(state: &Path, config: &Path) -> ExtensionList {
    let mut list = ExtensionList {
        on: kept::on(state, config),
        changed: kept::changed(state),
        state: "ok".into(),
        error: None,
        blocks: Some(0),
        agents: vec!["Claude Code", "Codex"],
        allowed: ExtensionCounts::default(),
        unreviewed: 0,
        held: Vec::new(),
        blocked: Vec::new(),
        limited: Vec::new(),
        log: Vec::new(),
        recent: Vec::new(),
    };
    let mut store = match decisions::load(state) {
        Loaded::Ready(store) => store,
        Loaded::Missing => {
            list.state = "missing".into();
            return list;
        }
        Loaded::Broken(why) => {
            list.state = "broken".into();
            list.error = Some(why);
            list.blocks = None;
            return list;
        }
    };
    list.blocks = Some(store.blocks);
    list.log = std::mem::take(&mut store.log)
        .into_iter()
        .rev()
        .map(|line| ExtensionLine {
            time: line.time,
            kind: line.kind,
            name: line.name,
            place: line.place,
            reason: line.reason,
            action: line.action,
            digest: line.digest,
        })
        .collect();
    for (key, entry) in &store.entries {
        if entry.before.is_some() {
            list.recent.push(ExtensionDecision {
                key: key.clone(),
                kind: entry.kind,
                name: entry.name.clone(),
                place: entry.place.clone(),
                agent: entry.agent.name().into(),
                action: if entry.blocked { "blocked" } else { "allowed" }.into(),
                time: entry.decided,
                undo: true,
            });
        }
        let there = if entry.blocked { None } else { decisions::elsewhere(&store, entry) };
        if entry.blocked {
            list.blocked.push(row(key, entry, entry.decided));
        } else if let Some((Verdict::Blocked, place)) = there {
            let detail = format!("Blocked in {place}.");
            // Nothing of its own to undo.
            list.blocked.push(ExtensionItem { detail, undo: false, ..row(key, entry, entry.decided) });
        } else if entry.held.is_some() && matches!(there, Some((Verdict::Allowed, _))) {
            list.allowed.projects += 1;
        } else if let Some(held) = &entry.held {
            if (entry.kind == Kind::Mcp && !stood_in(&store.entries, entry))
                || (entry.kind != Kind::Mcp && is_there(Path::new(&entry.place)))
            {
                list.held.push(row(key, entry, held.time));
            }
        } else if let Some(digest) = &entry.allowed {
            match entry.kind {
                Kind::Skill => list.allowed.skills += 1,
                Kind::Plugin => list.allowed.plugins += 1,
                Kind::Mcp => list.allowed.servers += 1,
                Kind::Agent => list.allowed.agents += 1,
                Kind::Project => list.allowed.projects += 1,
            }
            list.unreviewed += usize::from(!entry.reviewed);
            if let Some(tools) = &entry.tools {
                list.limited.push(ExtensionLimited {
                    key: key.clone(),
                    name: entry.name.clone(),
                    place: entry.place.clone(),
                    project: entry.project,
                    agent: entry.agent.name().into(),
                    tools: tools.iter().cloned().collect(),
                    asked: entry.asked.clone(),
                    digest: digest.clone(),
                });
            }
        }
    }
    list.held.sort_by_key(|item| Reverse(item.time));
    list.blocked.sort_by_key(|item| Reverse(item.time));
    list.recent.sort_by_key(|decision| Reverse(decision.time));
    list.recent.truncate(RECENT);
    list
}

/// A server that was held before its files were known, by a place without `from <folder>`, and whose
/// entry with that folder is there now: nothing can be decided about the first one.
fn stood_in(entries: &BTreeMap<String, Entry>, late: &Entry) -> bool {
    let unknown = late.allowed.is_none()
        && late
            .held
            .as_ref()
            .is_some_and(|h| h.digest.is_none() && (h.detail == digest::LATE || h.reason == Reason::Flagged));
    let is_it = |other: &Entry| {
        other.kind == Kind::Mcp
            && other.name == late.name
            && other.place.strip_prefix(&late.place).is_some_and(|rest| rest.starts_with(" from "))
    };
    unknown && entries.values().any(is_it)
}

fn row(key: &str, entry: &Entry, time: u64) -> ExtensionItem {
    let held = entry.held.as_ref();
    ExtensionItem {
        key: key.to_owned(),
        kind: entry.kind,
        name: entry.name.clone(),
        place: entry.place.clone(),
        project: entry.project,
        agent: entry.agent.name().into(),
        digest: held.and_then(|h| h.digest.clone()),
        reason: held.map(|h| h.reason),
        detail: held.map(|h| h.detail.clone()).unwrap_or_default(),
        changed: held.map(|h| h.changed.clone()).unwrap_or_default(),
        time,
        stops: held.map_or(0, |h| h.stops),
        undo: entry.before.is_some(),
    }
}

/// The first run, and "check again": everything Claude Code or Codex would load for this person.
pub fn start(state: &Path) -> Result<ExtensionStartResult, String> {
    start_with(state, false)
}

pub fn start_with(state: &Path, hold_all: bool) -> Result<ExtensionStartResult, String> {
    let mut found = find_all(&personal_places()?);
    // Said here; `decisions::start_with` holds everything then.
    let lost = matches!(decisions::load(state), Loaded::Broken(_));
    if lost {
        found.notes.insert(0, "The earlier list couldn't be read, so everything is on hold until you allow it.".into());
    }
    let reported: HashMap<String, String> = last_report(state)
        .skills
        .iter()
        .filter(|skill| skill.result.color == Color::Red)
        .map(|skill| (place_of(Path::new(&skill.path)), why(&skill.result.findings)))
        .collect();
    let mut keys = HashSet::new();
    let items: Vec<_> = found
        .items
        .into_iter()
        .filter(|item| keys.insert(item.key()))
        .map(|item| {
            let digest = codex::digest_of(&item, None);
            let red = looks_red(&item, &reported);
            (item, digest, red)
        })
        .collect();
    let agents = items.iter().filter(|(item, ..)| item.kind == Kind::Agent && !item.project).count();
    let projects = items.iter().filter(|(item, ..)| item.kind == Kind::Project).count();
    let summary = decisions::start_with(state, &items, hold_all, now())?;
    Ok(ExtensionStartResult {
        skills: summary.skills,
        plugins: summary.plugins,
        servers: summary.servers,
        agents,
        projects,
        on: summary.on,
        held: summary.held,
        notes: found.notes,
    })
}

/// Where this person's own setup is.
pub fn personal_places() -> Result<Places, String> {
    let home = super::home().ok_or("no home folder")?;
    let set = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let (config_dir, plugin_root) = (set("CLAUDE_CONFIG_DIR"), set("CLAUDE_CODE_PLUGIN_CACHE_DIR"));
    Ok(launch::places_from(&[], home.clone(), config_dir, plugin_root, home))
}

/// Everything Claude Code or Codex would load for this person, the projects their files name included.
pub(super) fn find_all(places: &Places) -> Found {
    let mut found = ask_all(places);
    // One wait for all of them, however many projects there are.
    mcp::settle(&mut found.items, Instant::now() + launch::LOOK_LIMIT);
    found
}

/// `find_all`, without waiting for the server look-ups it starts.
pub(super) fn ask_all(places: &Places) -> Found {
    let mut found = super::ask(places);
    mcp::local(places, &mut found);
    project::known(places, &mut found);
    project_plugins(places, &mut found);
    codex::find_all(places, &mut found);
    found
}

/// Plugins installed for one project are only found from that project.
fn project_plugins(places: &Places, found: &mut Found) {
    let root = places.plugin_root.clone().unwrap_or_else(|| places.claude().join("plugins"));
    // `plugins::find` notes a list it can't read.
    let Ok(bytes) = read_start(&root.join("installed_plugins.json"), LIST_BYTES) else { return };
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let Ok(list) = serde_json::from_slice::<Value>(bytes) else { return };
    let folders: BTreeSet<&str> = list
        .get("plugins")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|plugins| plugins.values())
        .flat_map(|entries| entries.as_array().map_or(std::slice::from_ref(entries), Vec::as_slice))
        .filter_map(|entry| entry.get("projectPath")?.as_str())
        .collect();
    for folder in folders {
        plugins::find(&Places { cwd: folder.into(), ..places.clone() }, found);
    }
}

/// Why an item looks risky, by Hyper-0x's own checks and the last scan.
fn looks_red(item: &Item, reported: &HashMap<String, String>) -> Option<String> {
    match (item.kind, &item.source) {
        (Kind::Skill, Source::Folder(folder)) => red_skill(folder, reported),
        (Kind::Plugin, Source::Folder(folder)) => plugins::list(&folder.join("skills"), &mut Vec::new())
            .iter()
            .filter(|skill| skill.is_dir())
            .find_map(|skill| red_skill(skill, reported)),
        // Also one whose files were not found in time: its own words are known.
        (Kind::Mcp, Source::Text { text, .. } | Source::Waiting(mcp::Waiting { text, .. })) => {
            let value: Value = serde_json::from_str(text).ok()?;
            let entry = &value["entry"];
            let args = entry["args"].as_array().into_iter().flatten();
            let words: Vec<&str> = std::iter::once(&entry["command"]).chain(args).filter_map(Value::as_str).collect();
            let downloads = words.join(" ").lines().any(pipes_remote_script);
            downloads.then(|| "Starts by downloading a script and running it.".into())
        }
        (Kind::Agent, Source::File(path)) => red(check_one(path)),
        (Kind::Project, source) => {
            let downloads = project::commands(source).iter().any(|c| c.lines().any(pipes_remote_script));
            downloads.then(|| "Starts by downloading a script and running it.".into())
        }
        _ => None,
    }
}

fn red_skill(folder: &Path, reported: &HashMap<String, String>) -> Option<String> {
    red(check_skill(folder)).or_else(|| reported.get(&place_of(folder)).cloned())
}

/// Why, if the findings make it red.
fn red(found: Vec<Finding>) -> Option<String> {
    let mut findings: Vec<ReportFinding> = found.iter().map(ReportFinding::from).collect();
    findings.sort_by_key(|f| Reverse(f.severity));
    (color_of(&findings, None) == Color::Red).then(|| why(&findings))
}

/// `findings` come worst first.
fn why(findings: &[ReportFinding]) -> String {
    let title = findings.first().map_or("The check found it risky.", |f| f.title.as_str());
    title.chars().take(WHY_CHARS).collect()
}

/// Puts the allowed skills that a scan marked red, and nobody has looked at, on hold.
pub fn flag(state: &Path, report: &Report) {
    // Writing would create the list before the first run.
    let Loaded::Ready(store) = decisions::load(state) else { return };
    let mut red = Vec::new();
    for skill in report.skills.iter().filter(|skill| skill.result.color == Color::Red) {
        let folder = Path::new(&skill.path);
        let place = place_of(folder);
        let mut keys = store.entries.iter().filter(|(_, e)| e.kind == Kind::Skill && e.place == place).peekable();
        if keys.peek().is_none() {
            continue;
        }
        let Ok(digest) = digest::of(&Source::Folder(folder.to_path_buf())) else { continue };
        let why = why(&skill.result.findings);
        red.extend(keys.map(|(key, _)| (key.clone(), digest.value.clone(), why.clone())));
    }
    if !red.is_empty()
        && let Err(e) = decisions::flag(state, &red, now())
    {
        let _ = writeln!(std::io::stderr(), "core: cannot put a scanned skill on hold: {e}");
    }
}

pub fn allow(state: &Path, items: Vec<ExtensionShown>) -> Result<(), String> {
    let tools_only: Vec<String> = items.iter().filter(|item| item.tools_only).map(|item| item.key.clone()).collect();
    let items: Vec<_> = items.into_iter().map(|item| (item.key, item.digest)).collect();
    decisions::allow_limited(state, &items, &tools_only, now())
}

pub fn set_tools(state: &Path, params: &ExtensionToolsParams) -> Result<(), String> {
    decisions::set_tools(state, &params.key, params.tools.as_deref(), now())
}

pub fn block(state: &Path, key: &str) -> Result<(), String> {
    decisions::block(state, key, now())
}

pub fn undo(state: &Path, key: &str) -> Result<(), String> {
    decisions::undo(state, key, now())
}

fn now() -> u64 {
    crate::runtime::now_ms() / 1000
}
