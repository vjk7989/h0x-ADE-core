//! Servers that were allowed with only chosen tools.

use super::launch::{allow, first_run};
use super::{Tmp, hold_found, named};
use crate::extensions::calls::{self, ExtensionShown, ExtensionToolsParams};
use crate::extensions::check::check;
use crate::extensions::decisions::{self, Action, Entry, Loaded, Reason, Store};
use crate::extensions::report::{self, ExtensionReportParams};
use crate::extensions::{Item, Kind, Names, Places, Source, digest};
use serde_json::{Value, json};
use std::fs;

const LIST: &str = "state/extensions.json";

/// Writes the personal servers; each only has a command.
fn servers(t: &Tmp, command: &str, names: &[&str]) {
    let all: serde_json::Map<String, Value> =
        names.iter().map(|name| ((*name).to_owned(), json!({ "command": command }))).collect();
    t.put("home/.claude.json", json!({ "mcpServers": all }).to_string());
}

fn shown(t: &Tmp, key: &str, tools_only: bool) -> ExtensionShown {
    let digest = entry(t, key).held.and_then(|held| held.digest).unwrap_or_default();
    ExtensionShown { key: key.to_owned(), digest, tools_only }
}

/// Holds what is new and allows the server `name` with these tools; its key.
fn limited(t: &Tmp, name: &str, tools: &[&str]) -> String {
    let key = named(&hold_found(t, &t.places(), 100), name).key();
    calls::allow(&t.at("state"), vec![shown(t, &key, true)]).unwrap();
    assert!(entry(t, &key).tools.is_some_and(|list| list.is_empty()), "a list starts empty");
    set(t, &key, tools).unwrap();
    key
}

fn set(t: &Tmp, key: &str, tools: &[&str]) -> Result<(), String> {
    let tools = Some(tools.iter().map(|tool| (*tool).to_owned()).collect());
    calls::set_tools(&t.at("state"), &ExtensionToolsParams { key: key.to_owned(), tools })
}

fn open(t: &Tmp, key: &str) -> Result<(), String> {
    calls::set_tools(&t.at("state"), &ExtensionToolsParams { key: key.to_owned(), tools: None })
}

fn store(t: &Tmp) -> Store {
    match decisions::load(&t.at("state")) {
        Loaded::Ready(store) => store,
        other => panic!("{other:?}"),
    }
}

fn entry(t: &Tmp, key: &str) -> Entry {
    store(t).entries[key].clone()
}

fn tools(t: &Tmp, key: &str) -> Option<Vec<String>> {
    entry(t, key).tools.map(|list| list.into_iter().collect())
}

fn version(t: &Tmp) -> Value {
    serde_json::from_slice::<Value>(&fs::read(t.at(LIST)).unwrap()).unwrap()["version"].take()
}

/// Why this call is denied; none when it passes.
fn call(t: &Tmp, name: &str) -> Option<String> {
    let event = json!({"hook_event_name": "PreToolUse", "tool_name": name, "tool_input": {}});
    let (answer, reason) = check(&t.places(), &t.at("state"), &event).unwrap()?;
    assert_eq!(answer, "deny");
    Some(reason)
}

/// Denied because of the tool, with a reason that names it and its server.
fn unlisted(t: &Tmp, name: &str, tool: &str, server: &str) {
    let reason = call(t, name).unwrap_or_else(|| panic!("{name} passed"));
    let named = format!("The tool \"{tool}\" of the MCP server \"{server}\" is not on the list");
    assert!(reason.starts_with(&named), "{name}: {reason}");
}

#[test]
fn only_the_tools_on_the_list_pass_and_the_server_stays_allowed() {
    let t = Tmp::new();
    servers(&t, "a", &["helper", "free"]);
    let key = limited(&t, "helper", &[]);
    allow(&t, "free");
    let before = store(&t);
    unlisted(&t, "mcp__helper__read", "read", "helper");
    unlisted(&t, "mcp__helper__write", "write", "helper");
    unlisted(&t, "mcp__helper__read", "read", "helper");
    assert_eq!(call(&t, "mcp__free__read"), None, "another server");
    assert_eq!(entry(&t, &key).asked, ["write", "read"], "once each, the newest last");

    set(&t, &key, &["read"]).unwrap();
    assert_eq!(call(&t, "mcp__helper__read"), None);
    unlisted(&t, "mcp__helper__write", "write", "helper");
    let now = store(&t);
    assert!(now.entries[&key].held.is_none() && now.entries[&key].allowed.is_some());
    assert_eq!((now.blocks, now.log.len()), (before.blocks + 4, before.log.len() + 4));
    let last = now.log.last().unwrap();
    assert_eq!((last.reason, last.action, last.name.as_str()), (Reason::Tool, Action::Stopped, "helper"));
    assert_eq!(last.digest, now.entries[&key].allowed);

    let list = serde_json::to_value(calls::list(&t.at("state"), &t.at("config.toml"))).unwrap();
    assert_eq!((&list["held"], &list["log"][0]["reason"]), (&json!([]), &json!("tool")));
    let row = json!({"key": key, "name": "helper", "place": now.entries[&key].place, "project": false,
        "tools": ["read"], "agent": "Claude Code", "asked": ["write"], "digest": now.entries[&key].allowed});
    assert_eq!(list["limited"], json!([row]));
    // A server's prompt is typed by the person: no list covers it.
    let typed = json!({"hook_event_name": "UserPromptExpansion", "command_name": "mcp__helper__write"});
    assert_eq!(check(&t.places(), &t.at("state"), &typed), Some(None));
}

#[test]
fn underscores_in_names_do_not_open_a_list() {
    let t = Tmp::new();
    servers(&t, "a", &["a__b", "_x_", "k\u{eb}"]);
    let key = limited(&t, "a__b", &["run", "c__d"]);
    limited(&t, "_x_", &["_y"]);
    limited(&t, "k\u{eb}", &["run"]);
    for name in ["mcp__a__b__run", "mcp__a__b__c__d", "mcp___x____y", "mcp__k___run"] {
        assert_eq!(call(&t, name), None, "{name}");
    }
    unlisted(&t, "mcp__a__b__c", "c", "a__b");
    unlisted(&t, "mcp__a__b___run", "_run", "a__b");
    unlisted(&t, "mcp___x___y", "y", "_x_");
    assert_eq!(entry(&t, &key).asked, ["c", "_run"]);
}

/// Claude Code writes both names the same way, so each list counts for both.
#[test]
fn of_two_servers_spelled_alike_each_list_has_to_hold_the_tool() {
    let t = Tmp::new();
    servers(&t, "a", &["my db", "my_db", "my.db"]);
    let one = limited(&t, "my db", &["read"]);
    let two = limited(&t, "my_db", &["read", "write"]);
    allow(&t, "my.db");
    assert_eq!(call(&t, "mcp__my_db__read"), None);
    unlisted(&t, "mcp__my_db__write", "write", "my db");
    assert_eq!((entry(&t, &one).asked, entry(&t, &two).asked), (vec!["write".to_owned()], Vec::new()));
}

/// `mcp__a__b__run` is `b__run` of `a` or `run` of `a__b`: nobody can tell.
#[test]
fn a_call_that_fits_two_servers_is_stopped_and_asks_for_no_tool() {
    let t = Tmp::new();
    servers(&t, "a", &["a", "a__b"]);
    let one = limited(&t, "a", &["run"]);
    let two = limited(&t, "a__b", &["run"]);
    let blocks = store(&t).blocks;
    let reason = call(&t, "mcp__a__b__run").unwrap();
    assert!(reason.contains("can't tell which tool") && reason.contains("not on the list"), "{reason}");
    assert!(entry(&t, &one).asked.is_empty() && entry(&t, &two).asked.is_empty());
    assert_eq!(store(&t).blocks, blocks + 1);
    assert_eq!(call(&t, "mcp__a__run"), None);
    // Without a list on either one it passes as before.
    open(&t, &one).unwrap();
    open(&t, &two).unwrap();
    assert_eq!(call(&t, "mcp__a__b__run"), None);
}

#[test]
fn odd_tool_names_are_stopped_and_only_plain_ones_are_remembered() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = limited(&t, "helper", &["read", "r.e-a_d"]);
    assert_eq!(call(&t, "mcp__helper__r.e-a_d"), None);
    let long = "n".repeat(128);
    let longer = format!("{long}n");
    for (tool, seen) in [
        ("", ""),
        ("READ", "READ"),
        ("re ad", "re ad"),
        ("re\u{e9}d", "re\u{e9}d"),
        ("../read", "../read"),
        ("read\u{200b}", "read"),
        ("read\n", "read"),
        (longer.as_str(), &long[..60]),
        (long.as_str(), &long[..60]),
    ] {
        unlisted(&t, &format!("mcp__helper__{tool}"), seen, "helper");
    }
    assert_eq!(entry(&t, &key).asked, ["READ".to_owned(), long]);
}

#[test]
fn the_last_fifty_asked_tools_are_kept() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = limited(&t, "helper", &[]);
    for n in 0..51 {
        unlisted(&t, &format!("mcp__helper__t{n}"), &format!("t{n}"), "helper");
    }
    let asked = entry(&t, &key).asked;
    assert_eq!((asked.len(), asked[0].as_str(), asked[49].as_str()), (50, "t1", "t50"));
    unlisted(&t, "mcp__helper__t1", "t1", "helper");
    let asked = entry(&t, &key).asked;
    assert_eq!((asked.len(), asked[0].as_str(), asked[49].as_str()), (50, "t2", "t1"));
}

#[test]
fn a_list_is_set_as_a_whole_or_not_at_all() {
    let t = Tmp::new();
    servers(&t, "a", &["helper", "free", "held", "blocked"]);
    let key = limited(&t, "helper", &["old"]);
    let blocked = limited(&t, "blocked", &["old"]);
    decisions::block(&t.at("state"), &blocked, 200).unwrap();
    allow(&t, "free");
    let key_of = |name: &str| store(&t).entries.iter().find(|(_, e)| e.name == name).unwrap().0.clone();

    set(&t, &key, &["b", "a", "b"]).unwrap();
    assert_eq!(tools(&t, &key), Some(vec!["a".into(), "b".into()]), "nothing of the old list, no duplicates");
    unlisted(&t, "mcp__helper__old", "old", "helper");
    let many: Vec<String> = (0..501).map(|n| format!("t{n}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    set(&t, &key, &many[..500]).unwrap();
    assert_eq!(tools(&t, &key).unwrap().len(), 500);

    let before = fs::read(t.at(LIST)).unwrap();
    let long = "n".repeat(129);
    for list in [&many[..], &["a"; 501], &["a", ""], &["a b"], &["a/b"], &["\u{e9}"], &["a\n"], &[long.as_str()]] {
        assert!(set(&t, &key, list).is_err(), "{:?}", &list[..1]);
    }
    for other in [key_of("free"), key_of("held"), blocked, "mcp|nowhere|x".into(), String::new()] {
        assert!(set(&t, &other, &["a"]).is_err() && open(&t, &other).is_err(), "{other}");
    }
    assert!(fs::read(t.at(LIST)).unwrap() == before);

    open(&t, &key).unwrap();
    assert!(entry(&t, &key).tools.is_none() && entry(&t, &key).asked.is_empty());
    assert_eq!(call(&t, "mcp__helper__anything"), None);
    assert!(set(&t, &key, &["a"]).is_err(), "it has no list any more");
}

#[test]
fn a_call_without_the_field_is_an_error_and_null_opens() {
    let read = |value: Value| serde_json::from_value::<ExtensionToolsParams>(value).map(|params| params.tools);
    assert_eq!(read(json!({"key": "k", "tools": null})).unwrap(), None);
    assert_eq!(read(json!({"key": "k", "tools": []})).unwrap(), Some(Vec::new()));
    for wrong in [json!({"key": "k"}), json!({"key": "k", "tools": "a"}), json!({"key": "k", "tools": [1]})] {
        assert!(read(wrong.clone()).is_err(), "{wrong}");
    }
}

#[test]
fn only_a_server_with_the_shown_contents_gets_a_list() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    t.put("home/.claude/skills/notes/SKILL.md", "x");
    let mut keys: Vec<String> = hold_found(&t, &t.places(), 100).iter().map(Item::key).collect();
    let plugin = Item {
        kind: Kind::Plugin,
        name: "tidy@market".into(),
        place: "plug".into(),
        project: false,
        names: Names::default(),
        source: Source::Text { text: "x".into(), files: Vec::new() },
    };
    decisions::hold(&t.at("state"), &[(&plugin, &digest::of(&plugin.source), Reason::New)], &[], 100).unwrap();
    keys.push(plugin.key());
    let helper = keys.iter().find(|key| key.starts_with("mcp|")).unwrap().clone();
    let before = fs::read(t.at(LIST)).unwrap();
    for key in keys.iter().filter(|key| **key != helper) {
        // All or nothing: the server beside it is not allowed either.
        let both = vec![shown(&t, &helper, true), shown(&t, key, true)];
        assert!(calls::allow(&t.at("state"), both).is_err(), "{key}");
    }
    let mut other = shown(&t, &helper, true);
    other.digest = "other".into();
    assert!(calls::allow(&t.at("state"), vec![other]).is_err());
    assert!(fs::read(t.at(LIST)).unwrap() == before);
}

#[test]
fn a_list_outlives_a_change_a_block_and_checking_again() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = limited(&t, "helper", &["read"]);
    unlisted(&t, "mcp__helper__write", "write", "helper");
    let same = |when: &str| {
        let entry = entry(&t, &key);
        assert_eq!((tools(&t, &key), entry.asked), (Some(vec!["read".into()]), vec!["write".to_owned()]), "{when}");
    };

    servers(&t, "b", &["helper"]);
    let reason = call(&t, "mcp__helper__read").unwrap();
    assert!(reason.contains("on hold because its contents changed"), "{reason}");
    same("on hold");
    allow(&t, "helper");
    same("allowed again");
    assert_eq!(call(&t, "mcp__helper__read"), None);
    unlisted(&t, "mcp__helper__write", "write", "helper");

    first_run(&t, &t.places());
    same("checked again");
    servers(&t, "c", &["helper"]);
    first_run(&t, &t.places());
    same("changed and checked again");
    allow(&t, "helper");

    decisions::block(&t.at("state"), &key, 300).unwrap();
    assert!(call(&t, "mcp__helper__read").unwrap().contains("The user blocked"));
    same("blocked");
    decisions::undo(&t.at("state"), &key, 301).unwrap();
    same("not blocked any more");
    unlisted(&t, "mcp__helper__write", "write", "helper");
}

#[test]
fn allowing_again_with_only_chosen_tools_keeps_the_list_that_is_there() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = limited(&t, "helper", &["read"]);
    servers(&t, "b", &["helper"]);
    hold_found(&t, &t.places(), 200);
    calls::allow(&t.at("state"), vec![shown(&t, &key, true)]).unwrap();
    assert_eq!(tools(&t, &key), Some(vec!["read".into()]));
}

#[test]
fn undo_brings_back_the_list_and_what_was_asked() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = limited(&t, "helper", &["a"]);
    unlisted(&t, "mcp__helper__b", "b", "helper");
    let undo = || decisions::undo(&t.at("state"), &key, 300);
    let was = entry(&t, &key);
    let changes: [&dyn Fn() -> Result<(), String>; 3] =
        [&|| set(&t, &key, &["a", "b"]), &|| set(&t, &key, &[]), &|| open(&t, &key)];
    for change in changes {
        change().unwrap();
        undo().unwrap();
        let now = entry(&t, &key);
        assert_eq!((&now.tools, &now.asked, &now.allowed), (&was.tools, &was.asked, &was.allowed));
        assert!(undo().is_err(), "once");
    }

    // The first yes taken back: on hold, and no list.
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = named(&hold_found(&t, &t.places(), 100), "helper").key();
    let was = entry(&t, &key).held;
    calls::allow(&t.at("state"), vec![shown(&t, &key, true)]).unwrap();
    decisions::undo(&t.at("state"), &key, 300).unwrap();
    let now = entry(&t, &key);
    assert!(now.tools.is_none() && now.held == was);
    assert!(call(&t, "mcp__helper__read").unwrap().contains("on hold because it is new"));
}

/// A core that doesn't know tool lists would read version 1 and allow every tool.
#[test]
fn the_file_says_version_2_only_while_it_has_a_list_or_such_a_line() {
    let t = Tmp::new();
    servers(&t, "a", &["helper", "other"]);
    let found = hold_found(&t, &t.places(), 100);
    let key = named(&found, "helper").key();
    allow(&t, "other");
    assert_eq!(version(&t), 1);
    calls::allow(&t.at("state"), vec![shown(&t, &key, true)]).unwrap();
    assert_eq!(version(&t), 2);
    decisions::undo(&t.at("state"), &key, 200).unwrap();
    assert_eq!(version(&t), 1, "the list is gone with the yes");

    calls::allow(&t.at("state"), vec![shown(&t, &key, true)]).unwrap();
    unlisted(&t, "mcp__helper__a", "a", "helper");
    open(&t, &key).unwrap();
    assert_eq!(version(&t), 2, "undo can bring the list back");
    decisions::block(&t.at("state"), &key, 300).unwrap();
    assert_eq!(version(&t), 2, "the log still has the line");
    let other = named(&found, "other");
    for n in 0..200 {
        decisions::stop(&t.at("state"), other, &digest::of(&other.source), Reason::New, 400 + n).unwrap();
    }
    assert_eq!(version(&t), 1);
}

#[test]
fn a_damaged_or_newer_file_lets_no_tool_pass_and_stays() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = limited(&t, "helper", &["read"]);
    let good = fs::read_to_string(t.at(LIST)).unwrap();
    let newer = good.replacen("\"version\":2", "\"version\":3", 1);
    assert_ne!(newer, good);
    for text in [newer.as_str(), &good[..good.len() - 1], ""] {
        t.put(LIST, text);
        for tool in ["read", "write"] {
            let reason = call(&t, &format!("mcp__helper__{tool}")).unwrap();
            assert!(reason.contains("it couldn't be checked"), "{reason}");
        }
        assert!(set(&t, &key, &["a"]).is_err() && open(&t, &key).is_err());
        assert_eq!(fs::read_to_string(t.at(LIST)).unwrap(), text);
    }
    t.put(LIST, &good);
    assert_eq!(call(&t, "mcp__helper__read"), None);
}

#[test]
fn stops_at_the_same_moment_are_all_remembered() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = limited(&t, "helper", &[]);
    let before = store(&t);
    let begin = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for n in 0..8 {
            let (t, begin) = (&t, &begin);
            scope.spawn(move || {
                begin.wait();
                unlisted(t, &format!("mcp__helper__t{n}"), &format!("t{n}"), "helper");
            });
        }
    });
    let after = store(&t);
    let mut asked = after.entries[&key].asked.clone();
    asked.sort();
    assert_eq!(asked, (0..8).map(|n| format!("t{n}")).collect::<Vec<_>>());
    assert_eq!((after.blocks, after.log.len()), (before.blocks + 8, before.log.len() + 8));
}

#[test]
fn a_tool_is_stopped_even_when_that_cannot_be_recorded() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    let key = limited(&t, "helper", &["read"]);
    fs::remove_file(t.at("state/extensions.lock")).unwrap();
    fs::create_dir(t.at("state/extensions.lock")).unwrap();
    unlisted(&t, "mcp__helper__write", "write", "helper");
    assert_eq!(call(&t, "mcp__helper__read"), None);
    assert!(entry(&t, &key).asked.is_empty());
}

/// A plugin is allowed or not as a whole, its servers with it: no list can be made for them.
#[test]
fn a_server_of_an_allowed_plugin_may_use_all_its_tools() {
    let t = Tmp::new();
    let list = json!({"version": 2, "plugins": {"tidy@market": [{"installPath": t.at("plug")}]}});
    t.put("home/.claude/plugins/installed_plugins.json", list.to_string());
    t.put("plug/.mcp.json", json!({"mcpServers": {"db": {"command": "a"}}}).to_string());
    let key = named(&hold_found(&t, &t.places(), 100), "tidy@market").key();
    assert!(calls::allow(&t.at("state"), vec![shown(&t, &key, true)]).is_err());
    assert!(call(&t, "mcp__plugin_tidy_db__read").unwrap().contains("The plugin \"tidy@market\" is on hold"));
    allow(&t, "tidy@market");
    assert!(set(&t, &key, &["read"]).is_err());
    assert_eq!(call(&t, "mcp__plugin_tidy_db__write"), None);
}

#[test]
fn a_server_found_in_no_file_can_have_a_list() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    assert!(call(&t, "mcp__far__read").unwrap().contains("can't find where it comes from"));
    let key = store(&t).entries.into_keys().next().unwrap();
    calls::allow(&t.at("state"), vec![shown(&t, &key, true)]).unwrap();
    unlisted(&t, "mcp__far__read", "read", "far");
    set(&t, &key, &["read"]).unwrap();
    assert_eq!(call(&t, "mcp__far__read"), None);
    unlisted(&t, "mcp__far__write", "write", "far");
}

#[test]
fn the_report_tells_a_stopped_tool_from_a_hold() {
    let t = Tmp::new();
    servers(&t, "a", &["helper"]);
    limited(&t, "helper", &[]);
    unlisted(&t, "mcp__helper__write", "write", "helper");
    fs::create_dir(t.at("out")).unwrap();
    let params = ExtensionReportParams { folder: t.at("out"), app_version: String::new() };
    let places = Places { cwd: t.at("home"), ..t.places() };
    let html = fs::read_to_string(report::write(&t.at("state"), &places, &params).unwrap().path).unwrap();
    assert!(html.contains("a use was stopped because a tool was not on its list</li>"), "{html}");
    assert!(html.contains("put it on hold; stopped a use 1"), "{html}");
}
