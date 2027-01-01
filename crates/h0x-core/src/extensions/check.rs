//! The hold at the moment of use: is the skill or MCP server being called still one the person
//! allowed? No environment variable is read here.

use super::decisions::{self, Loaded, Reason, Verdict};
use super::{
    Agent, Found, Item, Kind, Names, Places, Source, UNSEEN, agents, digest, launch, mcp, plugins, project, skills,
};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_NAME: usize = 60;
/// Servers Claude Code brings itself: no file names them.
const BROUGHT: &[&str] = &["mcp__ide__", "mcp__claude-in-chrome__", "mcp__computer-use__", "mcp__claude_ai_"];

/// `deny` or `ask`, and why; None passes.
type Answer = Option<(&'static str, String)>;

/// None is an event that can't be read.
pub fn check(places: &Places, state: &Path, event: &Value) -> Option<Answer> {
    let name = match event["hook_event_name"].as_str()? {
        "UserPromptExpansion" => event["command_name"].as_str()?,
        "PreToolUse" => match event["tool_name"].as_str()? {
            "Skill" => event["tool_input"]["skill"].as_str()?,
            "SlashCommand" => event["tool_input"]["command"].as_str()?.split_whitespace().next()?,
            // A type without a file is one of Claude Code's own, and passes.
            "Agent" | "Task" => {
                let name = event["tool_input"]["subagent_type"].as_str().unwrap_or_default();
                return Some(agent(places, state, name, event["cwd"].as_str(), true).map(deny));
            }
            tool if tool.starts_with("mcp__") => return Some(server(places, state, tool, true).map(deny)),
            _ => return Some(None),
        },
        // There only for a session that runs as an agent; a resumed one runs it despite the deny rule.
        "UserPromptSubmit" => {
            let Some(name) = event["agent_type"].as_str() else { return Some(None) };
            return Some(agent(places, state, name, event["cwd"].as_str(), false).map(|why| {
                let why = why.strip_suffix(" Don't work around this.").unwrap_or(&why);
                deny(format!("Hyper-0x: not sent, because this session runs as an agent that may not run. {why}"))
            }));
        }
        // Of a project's settings only; the guard drops the other sources.
        "ConfigChange" => return Some(settings(places, state).map(deny)),
        _ => return Some(None),
    };
    let name = name.strip_prefix('/').unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    // An MCP server's prompt is a command too.
    Some(if name.starts_with("mcp__") {
        server(places, state, name, false).map(deny)
    } else {
        // The person typed this one: there is nobody else to ask.
        skill(places, state, name, event["cwd"].as_str())
            .filter(|(answer, _)| *answer == "deny" || event["hook_event_name"] != "UserPromptExpansion")
    })
}

fn deny(reason: String) -> (&'static str, String) {
    ("deny", reason)
}

/// A change of the project's settings: kept out when what it would start is not allowed.
fn settings(places: &Places, state: &Path) -> Option<String> {
    let mut found = Found::default();
    project::find(places, &mut found);
    found.items.retain(|item| item.agent() != Agent::Codex);
    mcp::settle(&mut found.items, Instant::now() + launch::LOOK_LIMIT);
    judge(state, &decisions::load(state), &found.items)
}

fn skill(places: &Places, state: &Path, name: &str, cwd: Option<&str>) -> Answer {
    let moved = cwd
        .map(PathBuf::from)
        .filter(|cwd| cwd.is_absolute() && *cwd != places.cwd)
        .map(|cwd| Places { cwd, ..places.clone() });
    let mut found = Found::default();
    for places in std::iter::once(places).chain(&moved) {
        skills::find(places, &mut found);
        plugins::find(places, &mut found);
    }
    let mut keys = HashSet::new();
    found.items.retain(|item| keys.insert(item.key()));
    let plugin = name.split_once(':').map(|(plugin, _)| plugin);
    let mut items = found.items;
    items.retain(|item| {
        item.names.skills.iter().any(|n| n == name)
            || plugin.is_some_and(|p| item.names.plugins.iter().any(|id| plugin_of(id) == p))
    });
    if items.is_empty() {
        for places in std::iter::once(places).chain(&moved) {
            match skills::nested(places, name) {
                Ok(more) => items.extend(more),
                // Most likely one of Claude's own, in a folder too large to look through.
                Err(_) => {
                    return Some((
                        "ask",
                        format!("Hyper-0x couldn't look through every folder for the skill \"{}\".", shown(name)),
                    ));
                }
            }
        }
    }
    let loaded = decisions::load(state);
    // One that Claude Code never loads under this name does not decide.
    if items.len() > 1 {
        let allowed: Vec<Item> = items
            .iter()
            .filter(|item| decisions::verdict(&loaded, item, &digest::of(&item.source)) == Verdict::Allowed)
            .cloned()
            .collect();
        let allowed: Vec<&Item> = allowed.iter().collect();
        items.retain(|item| !skills::hidden_names(places, item, &allowed).iter().any(|n| n == name));
    }
    judge(state, &loaded, &items).map(deny)
}

/// An agent about to start or to be asked. With a file whose name can't be read, any name may be that one.
fn agent(places: &Places, state: &Path, name: &str, cwd: Option<&str>, subagent: bool) -> Option<String> {
    let moved = cwd
        .map(PathBuf::from)
        .filter(|cwd| cwd.is_absolute() && *cwd != places.cwd)
        .map(|cwd| Places { cwd, ..places.clone() });
    let mut found = Found::default();
    for places in std::iter::once(places).chain(&moved) {
        agents::find(places, &mut found);
    }
    // Not for a session's own agent: nobody could get past that.
    if subagent && found.notes.iter().any(|note| note.starts_with(agents::UNSEARCHED)) {
        return Some("Hyper-0x couldn't look at every agent file, so no subagent may start.".to_owned());
    }
    // Claude Code finds a subagent whatever the capitals.
    let wanted = name.to_lowercase();
    let mut keys = HashSet::new();
    found.items.retain(|item| {
        (item.name.to_lowercase() == wanted || item.names.agents.iter().any(|rule| rule == agents::ALL))
            && keys.insert(item.key())
    });
    judge(state, &decisions::load(state), &found.items)
}

/// `tool` is `mcp__<server>__<tool>`. Both parts can hold `__`, so the found names are compared
/// with its start. `call` is false for a server's prompt, which no tool list covers.
fn server(places: &Places, state: &Path, tool: &str, call: bool) -> Option<String> {
    let deadline = Instant::now() + launch::LOOK_LIMIT;
    let mut found = Found::default();
    mcp::find(places, &mut found);
    plugins::find(places, &mut found);
    // A plugin in a skills folder can bring servers too.
    if tool.starts_with("mcp__plugin_") {
        skills::find(places, &mut found);
    }
    let mut items = found.items;
    items.retain(|item| match item.kind {
        Kind::Mcp => tool.starts_with(&format!("mcp__{}__", spelled(&item.name))),
        _ => item.names.plugins.iter().any(|id| tool.starts_with(&format!("mcp__plugin_{}_", spelled(plugin_of(id))))),
    });
    // Only this server's files are waited for: a dead share holds up no other tool.
    mcp::settle(&mut items, deadline);
    let judged = |items: &[Item]| {
        let loaded = decisions::load(state);
        judge(state, &loaded, items).or_else(|| call.then(|| unlisted(state, &loaded, items, tool)).flatten())
    };
    if !items.is_empty() {
        return judged(&items);
    }
    let rest = tool.strip_prefix("mcp__").unwrap_or(tool);
    let name = rest.split_once("__").map_or(rest, |(server, _)| server);
    if found.servers_unknown {
        return Some(held("MCP server", name, Reason::Unchecked, false));
    }
    if BROUGHT.iter().any(|head| tool.starts_with(head)) {
        return None;
    }
    // Judged by its name, so that the person can allow it.
    let unseen = Item {
        kind: Kind::Mcp,
        name: name.to_owned(),
        place: UNSEEN.to_owned(),
        project: false,
        names: Names::default(),
        source: Source::Text { text: format!("unseen:{name}"), files: Vec::new() },
    };
    judged(&[unseen])
}

/// An allowed server with a tool list only gets calls of the tools on it. Plugins have no list.
fn unlisted(state: &Path, loaded: &Loaded, items: &[Item], tool: &str) -> Option<String> {
    // `judge` lets nothing pass without a list that was read.
    let Loaded::Ready(store) = loaded else { return None };
    let mut names = HashSet::new();
    let mut limited = Vec::new();
    for item in items.iter().filter(|item| item.kind == Kind::Mcp) {
        let name = tool.strip_prefix(&format!("mcp__{}__", spelled(&item.name))).unwrap_or_default();
        names.insert(name);
        let key = item.key();
        if let Some(list) = store.entries.get(&key).and_then(|entry| entry.tools.as_ref()) {
            limited.push((key, item, list));
        }
    }
    // Two servers can fit one call, each leaving another tool's name.
    let name = names.iter().next().copied().filter(|_| names.len() == 1);
    limited.retain(|(_, _, list)| name.is_none_or(|name| !list.contains(name)));
    let server = shown(&limited.first()?.1.name);
    let keys: Vec<String> = limited.into_iter().map(|(key, ..)| key).collect();
    // Denied whether or not it could be recorded.
    let _ = decisions::stop_tool(state, &keys, name, now());
    let what = match name {
        Some(name) => format!("The tool \"{}\" of the MCP server \"{server}\" is", shown(name)),
        None => format!("Hyper-0x can't tell which tool of the MCP server \"{server}\" this is, so it is"),
    };
    Some(format!(
        "{what} not on the list of allowed tools. Only the user can allow it, in Hyper-0x Settings, 0x Modes. \
         Don't work around this."
    ))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

/// The first item that may not run decides, and only that one is recorded: the hook has little time.
fn judge(state: &Path, loaded: &Loaded, items: &[Item]) -> Option<String> {
    for item in items {
        let digest = digest::of(&item.source);
        let kind = match item.kind {
            Kind::Skill => "skill",
            Kind::Plugin => "plugin",
            Kind::Mcp => "MCP server",
            Kind::Agent => "agent",
            Kind::Project => "project settings",
        };
        match decisions::verdict(loaded, item, &digest) {
            Verdict::Allowed => {}
            Verdict::Blocked => {
                return Some(format!(
                    "The user blocked the {kind} \"{}\" in Hyper-0x. Don't work around this.",
                    shown(&item.name)
                ));
            }
            Verdict::Held(reason) => {
                // Nothing is known about it, so nothing is put on hold.
                if matches!(&digest, Err(why) if why == digest::LATE) {
                    return Some(format!(
                        "Hyper-0x couldn't check the {kind} \"{}\" in time: its program or folder didn't answer. \
                         Don't work around this.",
                        shown(&item.name)
                    ));
                }
                // Denied whether or not the use could be recorded. Before the first run there is no list,
                // and one with only this item would look like a finished one.
                if !matches!(loaded, Loaded::Missing) {
                    let _ = decisions::stop(state, item, &digest, reason, now());
                }
                return Some(held(kind, &item.name, reason, item.place == UNSEEN));
            }
        }
    }
    None
}

fn held(kind: &str, name: &str, reason: Reason, unseen: bool) -> String {
    let why = match reason {
        Reason::New if unseen => "it is new and Hyper-0x can't find where it comes from",
        Reason::New => "it is new",
        Reason::Changed => "its contents changed",
        Reason::Flagged => "it looks dangerous",
        Reason::Unchecked => "it couldn't be checked",
        Reason::Tool => "that tool is not allowed",
    };
    format!(
        "The {kind} \"{}\" is on hold because {why}. Only the user can allow it, in Hyper-0x Settings, 0x Modes. \
         Don't work around this.",
        shown(name)
    )
}

/// A name from disk or from the event, safe to show.
fn shown(name: &str) -> String {
    name.chars().filter(|c| !c.is_control() && !crate::guard_hook::invisible(*c)).take(MAX_NAME).collect()
}

fn plugin_of(id: &str) -> &str {
    id.rsplit_once('@').map_or(id, |(plugin, _)| plugin)
}

/// A name as Claude Code writes it in a tool's name.
fn spelled(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}
