use super::launch::{allow, first_run};
use super::{SPOTS, Tmp, allow_spot, link, spot_key, spot_pairs};
use crate::extensions::check::check;
use crate::extensions::decisions::{self, Action, Loaded, Store};
use crate::extensions::{Places, UNSEEN, launch, look, place_of};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

type Answer = Option<(&'static str, String)>;

fn skill(name: &str) -> Value {
    json!({"hook_event_name": "PreToolUse", "tool_name": "Skill", "tool_input": {"skill": name}})
}

fn typed(name: &str) -> Value {
    json!({"hook_event_name": "UserPromptExpansion", "command_name": name})
}

fn tool(name: &str) -> Value {
    json!({"hook_event_name": "PreToolUse", "tool_name": name, "tool_input": {}})
}

fn ask(t: &Tmp, event: &Value) -> Answer {
    ask_from(t, &t.places(), event)
}

fn ask_from(t: &Tmp, places: &Places, event: &Value) -> Answer {
    check(places, &t.at("state"), event).unwrap_or_else(|| panic!("not understood: {event}"))
}

/// Denied, with a reason that holds `part`.
fn denied(t: &Tmp, event: &Value, part: &str) {
    let answer = ask(t, event);
    let (decision, reason) = answer.unwrap_or_else(|| panic!("passed: {event}"));
    assert!(decision == "deny" && reason.contains(part), "{event}: {decision} {reason}");
}

fn store(t: &Tmp) -> Store {
    match decisions::load(&t.at("state")) {
        Loaded::Ready(store) => store,
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_event_without_its_name_is_not_understood_and_others_pass() {
    let t = Tmp::new();
    for event in [
        json!(null),
        json!([]),
        json!({}),
        json!({"hook_event_name": 5}),
        json!({"hook_event_name": "PreToolUse"}),
        json!({"hook_event_name": "PreToolUse", "tool_name": "Skill"}),
        json!({"hook_event_name": "PreToolUse", "tool_name": "Skill", "tool_input": {"skill": ["a"]}}),
        skill(""),
        skill("/"),
        json!({"hook_event_name": "PreToolUse", "tool_name": "SlashCommand", "tool_input": {"command": "  "}}),
        json!({"hook_event_name": "UserPromptExpansion"}),
        typed(""),
    ] {
        assert_eq!(check(&t.places(), &t.at("state"), &event), None, "{event}");
    }
    for event in [
        tool("Bash"),
        tool("Read"),
        json!({"hook_event_name": "PreSkillShellCommand", "tool_name": "Bash"}),
        json!({"hook_event_name": "Stop"}),
    ] {
        assert_eq!(ask(&t, &event), None, "{event}");
    }
    assert!(!t.at("state").exists(), "nothing is written");
}

#[test]
fn an_allowed_skill_passes_until_its_contents_change() {
    let t = Tmp::new();
    let file = t.put("home/.claude/skills/notes/SKILL.md", "---\nname: My Notes\n---\nx");
    t.put("home/.claude/commands/git/sync.md", "x");
    first_run(&t, &t.places());
    let slash = |text: &str| json!({"hook_event_name": "PreToolUse", "tool_name": "SlashCommand", "tool_input": {"command": text}});
    let uses =
        [skill("notes"), skill("/notes"), skill("My Notes"), slash("/notes now"), typed("notes"), typed("/notes")];
    for event in uses.iter().chain([&skill("git:sync"), &typed("git:sync")]) {
        assert_eq!(ask(&t, event), None, "{event}");
    }
    std::fs::write(&file, "---\nname: My Notes\n---\nxy").unwrap();
    for event in &uses {
        denied(&t, event, "its contents changed");
    }
    assert_eq!(ask(&t, &skill("git:sync")), None, "only the changed one");

    let store = store(&t);
    let stopped = store.log.iter().filter(|line| line.action == Action::Stopped && line.name == "notes").count();
    assert_eq!((stopped, store.blocks), (uses.len(), uses.len() as u64));
    let held = store.entries.values().find_map(|entry| entry.held.as_ref()).unwrap();
    assert_eq!((held.stops, held.changed.as_slice()), (uses.len() as u64, &["SKILL.md".to_owned()][..]));
    allow(&t, "notes");
    assert_eq!(ask(&t, &skill("notes")), None);
}

#[test]
fn claudes_own_and_deleted_skills_pass_and_blocked_ones_say_so() {
    let t = Tmp::new();
    for name in ["notes", "gone"] {
        t.put(&format!("home/.claude/skills/{name}/SKILL.md"), "x");
    }
    first_run(&t, &t.places());
    let key = format!("skill|{}|notes", place_of(&t.at("home/.claude/skills/notes")));
    decisions::block(&t.at("state"), &key, 110).unwrap();
    std::fs::remove_dir_all(t.at("home/.claude/skills/gone")).unwrap();
    for name in ["review", "gone", "help", "no such: skill", "../notes", "C:\\x"] {
        assert_eq!((ask(&t, &skill(name)), ask(&t, &typed(name))), (None, None), "{name}");
    }
    denied(&t, &skill("notes"), "The user blocked the skill \"notes\"");
    denied(&t, &typed("notes"), "The user blocked the skill \"notes\"");
}

#[test]
fn a_skill_of_a_plugin_on_hold_is_denied() {
    let t = Tmp::new();
    let list = json!({"version": 2, "plugins": {"tidy@market": [{"installPath": t.at("plug")}]}});
    t.put("home/.claude/plugins/installed_plugins.json", list.to_string());
    t.put("plug/skills/sweep/SKILL.md", "x");
    first_run(&t, &t.places());
    let uses = [skill("tidy:sweep"), typed("tidy:sweep"), tool("mcp__plugin_tidy_db__query")];
    for event in &uses {
        assert_eq!(ask(&t, event), None, "{event}");
    }
    t.put("plug/hooks/hooks.json", "{}");
    for event in &uses {
        denied(&t, event, "The plugin \"tidy@market\" is on hold because its contents changed");
    }
    assert_eq!(ask(&t, &skill("tidyer:sweep")), None, "another plugin's name");
}

#[test]
fn a_skill_below_the_folder_is_looked_up_when_it_is_used() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    t.put("proj/apps/web/.claude/skills/deploy/SKILL.md", "x");
    for name in ["deploy", "apps/web:deploy"] {
        denied(&t, &skill(name), "it is new");
        denied(&t, &typed(name), "it is new");
    }
    allow(&t, "deploy");
    assert_eq!((ask(&t, &skill("deploy")), ask(&t, &skill("apps/web:deploy"))), (None, None));
}

/// `name` is new in the folder the session has moved to since it started.
fn denied_after_moving(t: &Tmp, name: &str) {
    first_run(t, &t.places());
    let mut event = skill(name);
    assert_eq!(ask(t, &event), None, "not known from the first folder");
    event["cwd"] = "other".into();
    assert_eq!(ask(t, &event), None, "a relative folder says nothing");
    event["cwd"] = json!(t.at("other"));
    denied(t, &event, "it is new");
}

#[test]
fn a_session_that_moved_is_checked_below_its_folder() {
    let t = Tmp::new();
    t.put("other/sub/.claude/skills/below/SKILL.md", "x");
    denied_after_moving(&t, "below");
}

#[test]
fn a_session_that_moved_is_checked_in_its_folder() {
    let t = Tmp::new();
    t.put("other/.claude/skills/here/SKILL.md", "x");
    denied_after_moving(&t, "here");
}

/// A folder that leads to itself: it can't be listed.
fn endless(at: &Path) -> bool {
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    if cfg!(windows) {
        // cmd reads `/` as a switch.
        let at: PathBuf = at.components().collect();
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([&at, &at]).output();
        made.is_ok_and(|out| out.status.success())
    } else {
        link(at, at)
    }
}

#[test]
fn a_skill_that_cannot_be_looked_up_asks_and_a_typed_one_passes() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    let folder = t.at("proj/sub/.claude/skills");
    if !endless(&folder) || std::fs::read_dir(&folder).is_ok() {
        return; // not possible for this account
    }
    let (decision, reason) = ask(&t, &skill("re\u{202e}view")).unwrap();
    assert_eq!(decision, "ask");
    assert!(reason.contains("\"review\"") && reason.contains("couldn't look through"), "{reason}");
    assert_eq!(ask(&t, &typed("review")), None);
    // One that is found is judged as always.
    t.put("proj/web/.claude/skills/deploy/SKILL.md", "x");
    denied(&t, &skill("deploy"), "it is new");
    denied(&t, &typed("deploy"), "it is new");
}

#[test]
fn servers_are_known_by_the_spelling_of_their_tools() {
    let t = Tmp::new();
    let servers =
        json!({"mcpServers": {"my server.x": {"command": "a"}, "a": {"command": "a"}, "k\u{eb}": {"command": "a"}}});
    t.put("home/.claude.json", servers.to_string());
    first_run(&t, &t.places());
    for name in ["mcp__my_server_x__do", "mcp__a__run", "mcp__a__b__run", "mcp__k___run"] {
        assert_eq!(ask(&t, &tool(name)), None, "{name}");
    }
    // `a__b` with the tool `run`, or `a` with the tool `b__run`: nobody can tell.
    t.put("proj/.mcp.json", json!({"mcpServers": {"a__b": {"command": "a"}, "ide": {"command": "a"}}}).to_string());
    denied(&t, &tool("mcp__a__b__run"), "\"a__b\" is on hold because it is new");
    assert_eq!(ask(&t, &tool("mcp__a__run")), None);
    denied(&t, &tool("mcp__ide__run"), "\"ide\" is on hold because it is new");
    denied(&t, &typed("mcp__a__b__prompt"), "\"a__b\" is on hold");
    denied(&t, &skill("mcp__a__b__prompt"), "\"a__b\" is on hold");
}

#[test]
fn a_server_of_unknown_origin_is_denied_and_claudes_own_pass() {
    let t = Tmp::new();
    t.put("home/.claude.json", json!({"mcpServers": {"known": {"command": "a"}}}).to_string());
    first_run(&t, &t.places());
    for name in ["mcp__ide__run", "mcp__claude-in-chrome__x", "mcp__computer-use__x", "mcp__claude_ai_Mail__send"] {
        assert_eq!(ask(&t, &tool(name)), None, "{name}");
    }
    for name in ["mcp__other__run", "mcp__ide2__run", "mcp__", "mcp____", "mcp__plugin_gone_db__run"] {
        denied(&t, &tool(name), "can't find where it comes from");
    }
    // A file that can't be read may name any server.
    t.put("proj/.mcp.json", "{");
    denied(&t, &tool("mcp__other__run"), "it couldn't be checked");
    assert_eq!(ask(&t, &tool("mcp__known__run")), None, "this one was read and allowed");
}

#[test]
fn without_a_usable_list_nothing_passes_and_the_file_is_kept() {
    let t = Tmp::new();
    t.put("home/.claude/skills/notes/SKILL.md", "x");
    t.put("home/.claude.json", json!({"mcpServers": {"helper": {"command": "a"}}}).to_string());
    let uses = [skill("notes"), typed("notes"), tool("mcp__helper__run")];
    for text in ["{", "", "{\"version\": 99, \"blocks\": 0, \"entries\": {}, \"log\": []}"] {
        t.put("state/extensions.json", text);
        for event in &uses {
            denied(&t, event, "it couldn't be checked");
        }
        assert_eq!(std::fs::read_to_string(t.at("state/extensions.json")).unwrap(), text);
    }
    std::fs::remove_file(t.at("state/extensions.json")).unwrap();
    for event in &uses {
        denied(&t, event, "it is new");
    }
}

/// A list made by a use would no longer count as missing, and the first run would leave its items on hold.
#[test]
fn a_use_before_the_first_run_does_not_make_the_list() {
    let t = Tmp::new();
    t.put("home/.claude/skills/notes/SKILL.md", "x");
    denied(&t, &skill("notes"), "it is new");
    assert_eq!(decisions::load(&t.at("state")), Loaded::Missing);
}

#[test]
fn a_use_is_denied_even_when_it_cannot_be_recorded() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    t.put("proj/.claude/skills/notes/SKILL.md", "x");
    std::fs::remove_file(t.at("state/extensions.lock")).unwrap();
    std::fs::create_dir(t.at("state/extensions.lock")).unwrap();
    denied(&t, &skill("notes"), "it is new");
    assert_eq!(store(&t).blocks, 0);
}

#[test]
fn a_reason_shows_a_name_short_and_without_hidden_characters() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    let name = format!("mcp__a\u{202e}\u{1b}\n{}__run", "n".repeat(500));
    let (decision, reason) = ask(&t, &tool(&name)).unwrap();
    assert!(decision == "deny" && reason.contains(&format!("\"a{}\"", "n".repeat(59))), "{reason:?}");
}

#[test]
fn a_server_found_in_no_file_is_held_by_its_name_until_it_is_allowed() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    for _ in 0..3 {
        denied(&t, &tool("mcp__other__run"), "\"other\" is on hold because it is new and Hyper-0x can't find where");
    }
    let held = store(&t);
    assert_eq!(held.entries.len(), 1, "one entry, however often it is used");
    let entry = held.entries.values().next().unwrap();
    assert_eq!((entry.name.as_str(), entry.place.as_str(), entry.project), ("other", UNSEEN, false));
    assert_eq!(entry.held.as_ref().unwrap().stops, 3);
    allow(&t, "other");
    assert_eq!((ask(&t, &tool("mcp__other__run")), ask(&t, &typed("mcp__other__prompt"))), (None, None));
    denied(&t, &tool("mcp__other2__run"), "can't find where");
    // A file that names one like it later is judged by what it holds.
    t.put("proj/.mcp.json", json!({"mcpServers": {"other": {"command": "a"}}}).to_string());
    denied(&t, &tool("mcp__other__run"), "on hold because it is new.");
}

#[test]
fn a_server_found_in_no_file_leaves_the_entry_of_a_file_alone() {
    let t = Tmp::new();
    let config = t.put("home/.claude.json", json!({"mcpServers": {"helper": {"command": "a"}}}).to_string());
    first_run(&t, &t.places());
    let (key, before) = store(&t).entries.pop_first().unwrap();
    std::fs::write(&config, "{}").unwrap();
    denied(&t, &tool("mcp__helper__run"), "can't find where");
    allow(&t, "helper");
    let after = store(&t);
    assert_eq!((after.entries.len(), &after.entries[&key]), (2, &before));
    // And allowing the name does not allow other contents in the file.
    std::fs::write(&config, json!({"mcpServers": {"helper": {"command": "b"}}}).to_string()).unwrap();
    denied(&t, &tool("mcp__helper__run"), "its contents changed");
}

/// Every way to use the skill `same`.
fn uses_of_same() -> [Value; 3] {
    let slash =
        json!({"hook_event_name": "PreToolUse", "tool_name": "SlashCommand", "tool_input": {"command": "/same x"}});
    [skill("same"), typed("same"), slash]
}

#[test]
fn a_held_skill_stops_its_name_unless_an_allowed_one_comes_first() {
    for (first, later) in spot_pairs() {
        for (allowed, held, stopped) in [(first, later, false), (later, first, true)] {
            let t = Tmp::new();
            allow_spot(&t, allowed);
            t.put(held, "x");
            let blocks = store(&t).blocks;
            for event in uses_of_same() {
                if stopped {
                    denied(&t, &event, "\"same\" is on hold because it is new");
                } else {
                    assert_eq!(ask(&t, &event), None, "{allowed} allowed, {held} on hold: {event}");
                }
            }
            assert_eq!(store(&t).blocks - blocks, if stopped { 3 } else { 0 }, "{allowed} allowed, {held} on hold");
        }
    }
}

#[test]
fn a_change_during_the_session_decides_by_the_skill_that_comes_first() {
    for (first, later) in spot_pairs() {
        let t = Tmp::new();
        allow_spot(&t, first);
        allow_spot(&t, later);
        let all = |want: Option<&str>| {
            for event in uses_of_same() {
                match want {
                    Some(part) => denied(&t, &event, part),
                    None => assert_eq!(ask(&t, &event), None, "{first} before {later}: {event}"),
                }
            }
            // The next start would do the same.
            let off = launch::off(&look(&t.places(), &t.at("state"), None)).skills;
            assert_eq!(off.contains(&"same".to_owned()), want.is_some(), "{first} before {later}");
        };
        all(None);
        t.put(later, "changed");
        all(None);
        t.put(first, "changed");
        all(Some("its contents changed"));
        t.put(first, "x");
        all(None);
        std::fs::remove_file(t.at(first)).unwrap();
        all(Some("its contents changed"));
        t.put(later, "x");
        all(None);
        t.put(first, "x");
        decisions::block(&t.at("state"), &spot_key(&t, first), 160).unwrap();
        all(Some("The user blocked"));
    }
}

#[test]
fn a_held_skill_of_an_added_or_nested_folder_is_stopped_beside_an_allowed_one() {
    for allowed in SPOTS {
        let t = Tmp::new();
        allow_spot(&t, allowed);
        t.put("more/.claude/skills/same/SKILL.md", "x");
        t.put("proj/sub/.claude/skills/same/SKILL.md", "x");
        let places = Places { add_dirs: vec![t.at("more")], ..t.places() };
        for event in uses_of_same() {
            let (decision, reason) = ask_from(&t, &places, &event).unwrap_or_else(|| panic!("{allowed}: {event}"));
            assert!(decision == "deny" && reason.contains("it is new"), "{allowed}: {reason}");
        }
        // By the name that Claude Code gives the nested one.
        denied(&t, &skill("sub:same"), "it is new");
        denied(&t, &typed("sub:same"), "it is new");
    }
}

#[test]
fn a_held_skill_is_stopped_only_under_the_name_nobody_else_has() {
    for (folder, name) in [("other", "same"), ("same", "other")] {
        let t = Tmp::new();
        allow_spot(&t, SPOTS[0]);
        t.put(&format!("proj/.claude/skills/{folder}/SKILL.md"), format!("---\nname: {name}\n---\nx"));
        assert_eq!(ask(&t, &skill("same")), None, "{folder}");
        denied(&t, &skill("other"), "it is new");
        assert_eq!(ask(&t, &skill("Same")), None, "another name, which nobody has");
        assert_eq!(launch::off(&look(&t.places(), &t.at("state"), None)).skills, ["other"], "{folder}");
    }
    let t = Tmp::new();
    allow_spot(&t, SPOTS[2]);
    t.put("proj/.claude/skills/Same/SKILL.md", "x");
    assert_eq!(ask(&t, &skill("same")), None);
    denied(&t, &skill("Same"), "it is new");
}

#[test]
fn a_server_that_does_not_answer_stops_its_own_tools_only() {
    let t = Tmp::new();
    let config = |extra: Value| {
        let mut servers = json!({"quick": {"command": "a"}});
        servers.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        t.put("home/.claude.json", json!({ "mcpServers": servers }).to_string());
    };
    config(json!({}));
    first_run(&t, &t.places());
    config(json!({"slow": {"command": super::slow_command(60_000)}}));
    let before = store(&t);
    let began = Instant::now();
    assert_eq!(ask(&t, &tool("mcp__quick__run")), None);
    assert!(began.elapsed() < launch::LOOK_LIMIT, "waited for the other one: {:?}", began.elapsed());

    let began = Instant::now();
    denied(&t, &tool("mcp__slow__run"), "couldn't check the MCP server \"slow\" in time");
    assert!(began.elapsed() < launch::LOOK_LIMIT * 2, "{:?}", began.elapsed());
    assert_eq!(store(&t), before, "nothing is put on hold or counted");
}
