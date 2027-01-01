//! The hold at the moment of use: is the skill or MCP server being called still one the person
//! allowed? No environment variable is read here.

use super::decisions::{self, Loaded, Reason, Verdict};
use super::{Found, Item, Kind, Names, Places, Source, UNSEEN, digest, mcp, plugins, skills};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
            tool if tool.starts_with("mcp__") => return Some(server(places, state, tool).map(deny)),
            _ => return Some(None),
        },
        _ => return Some(None),
    };
    let name = name.strip_prefix('/').unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    // An MCP server's prompt is a command too.
    Some(if name.starts_with("mcp__") {
        server(places, state, name).map(deny)
    } else {
        // The person typed this one: there is nobody else to ask.
        skill(places, state, name, event["cwd"].as_str())
            .filter(|(answer, _)| *answer == "deny" || event["hook_event_name"] != "UserPromptExpansion")
    })
}

fn deny(reason: String) -> (&'static str, String) {
    ("deny", reason)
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
    judge(state, &items).map(deny)
}

/// `tool` is `mcp__<server>__<tool>`. Both parts can hold `__`, so the found names are compared
/// with its start.
fn server(places: &Places, state: &Path, tool: &str) -> Option<String> {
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
    if !items.is_empty() {
        return judge(state, &items);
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
    judge(state, &[unseen])
}

/// The first item that may not run decides, and only that one is recorded: the hook has little time.
fn judge(state: &Path, items: &[Item]) -> Option<String> {
    let loaded = decisions::load(state);
    for item in items {
        let digest = digest::of(&item.source);
        let kind = match item.kind {
            Kind::Skill => "skill",
            Kind::Plugin => "plugin",
            Kind::Mcp => "MCP server",
        };
        match decisions::verdict(&loaded, item, &digest) {
            Verdict::Allowed => {}
            Verdict::Blocked => {
                return Some(format!(
                    "The user blocked the {kind} \"{}\" in Hyper-0x. Don't work around this.",
                    shown(&item.name)
                ));
            }
            Verdict::Held(reason) => {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
                // Denied whether or not the use could be recorded. Before the first run there is no list,
                // and one with only this item would look like a finished one.
                if !matches!(loaded, Loaded::Missing) {
                    let _ = decisions::stop(state, item, &digest, reason, now);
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
