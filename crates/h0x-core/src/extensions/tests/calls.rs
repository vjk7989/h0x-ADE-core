use super::Tmp;
use super::launch::first_run;
use crate::extensions::calls::{self, ExtensionShown};
use crate::extensions::decisions::{self, Action, Loaded, Reason};
use crate::extensions::digest::{self, Digest};
use crate::extensions::{Item, Kind, Names, Source, UNSEEN, check, place_of};
use crate::skillscan::Severity;
use crate::skillscan::cache::{Color, McpReport, Report, ReportFinding, SkillReport, SkillResult};
use serde_json::{Value, json};
use std::path::Path;

fn server(name: &str) -> Item {
    Item {
        kind: Kind::Mcp,
        name: name.into(),
        place: "servers.json".into(),
        project: true,
        names: Names::default(),
        source: Source::Text { text: name.into(), files: Vec::new() },
    }
}

fn hold(t: &Tmp, item: &Item, now: u64) -> String {
    let digest: Result<Digest, String> = digest::of(&item.source);
    decisions::hold(&t.at("state"), &[(item, &digest, Reason::New)], &[], now).unwrap();
    digest.unwrap().value
}

/// As the app gets it.
fn list(t: &Tmp) -> Value {
    serde_json::to_value(calls::list(&t.at("state"), &t.at("config.toml"))).unwrap()
}

fn names(rows: &Value) -> Vec<&str> {
    rows.as_array().unwrap().iter().map(|row| row["name"].as_str().unwrap()).collect()
}

#[test]
fn a_missing_and_a_broken_list_are_told_apart_and_both_are_empty() {
    let t = Tmp::new();
    let empty = json!({"skills": 0, "plugins": 0, "servers": 0});
    let missing = list(&t);
    assert_eq!(
        (&missing["state"], &missing["on"], &missing["error"]),
        (&json!("missing"), &json!(false), &json!(null))
    );
    assert!(!t.at("state").exists(), "listing writes nothing");
    t.put("config.toml", "extension_hold = true\n");
    t.put("state/extensions.json", "{");
    let broken = list(&t);
    assert_eq!((&broken["state"], &broken["on"], &broken["blocks"]), (&json!("broken"), &json!(true), &json!(null)));
    assert!(broken["error"].as_str().unwrap().contains("extensions.json"), "{broken}");
    for list in [missing, broken] {
        assert_eq!((&list["allowed"], &list["unreviewed"]), (&empty, &json!(0)));
        for rows in ["held", "blocked", "log", "recent"] {
            assert_eq!(list[rows], json!([]), "{rows}");
        }
    }
}

#[test]
fn held_blocked_and_recent_items_are_in_their_own_lists_newest_first() {
    let t = Tmp::new();
    t.put("home/.claude/skills/mine/SKILL.md", "x");
    first_run(&t, &t.places());
    let digests: Vec<String> = [("a", 200), ("b", 300), ("c", 250)].map(|(n, now)| hold(&t, &server(n), now)).into();
    let state = t.at("state");
    let all = list(&t);
    assert_eq!(names(&all["held"]), ["b", "c", "a"]);
    assert_eq!(names(&all["log"]), ["c", "b", "a"], "as they were written");
    assert_eq!((&all["state"], &all["blocks"], &all["unreviewed"]), (&json!("ok"), &json!(3), &json!(1)));
    assert_eq!(all["allowed"], json!({"skills": 1, "plugins": 0, "servers": 0}));
    assert_eq!(all["recent"], json!([]), "the first run is no decision to undo");
    let key = server("a").key();
    let row = json!({"key": key, "kind": "mcp", "name": "a", "place": "servers.json", "project": true,
        "agent": "Claude Code", "digest": digests[0], "reason": "new", "detail": "", "changed": [], "time": 200, "stops": 0, "undo": false});
    assert_eq!(all["held"][2], row);
    let line = json!({"time": 250, "kind": "mcp", "name": "c", "place": "servers.json", "reason": "new",
        "action": "held", "digest": digests[2]});
    assert_eq!(all["log"][0], line);

    decisions::allow(&state, &[(key, digests[0].clone())], 400).unwrap();
    decisions::block(&state, &server("b").key(), 500).unwrap();
    let all = list(&t);
    assert_eq!(
        (names(&all["held"]), names(&all["blocked"]), names(&all["recent"])),
        (vec!["c"], vec!["b"], vec!["b", "a"])
    );
    assert_eq!(all["allowed"], json!({"skills": 1, "plugins": 0, "servers": 1}));
    let actions: Vec<_> = (0..2).map(|i| (&all["recent"][i]["action"], &all["recent"][i]["undo"])).collect();
    assert_eq!(actions, [(&json!("blocked"), &json!(true)), (&json!("allowed"), &json!(true))]);
}

#[test]
fn a_thousand_items_are_all_listed_and_only_twenty_decisions() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    let items: Vec<(Item, Result<Digest, String>)> = (0..1_000)
        .map(|n| server(&format!("s{n}")))
        .map(|item| {
            let digest = digest::of(&item.source);
            (item, digest)
        })
        .collect();
    let held: Vec<_> = items.iter().map(|(item, digest)| (item, digest, Reason::New)).collect();
    decisions::hold(&t.at("state"), &held, &[], 200).unwrap();
    assert_eq!(list(&t)["held"].as_array().unwrap().len(), 1_000);
    for (n, (item, digest)) in items.iter().take(21).enumerate() {
        let shown =
            ExtensionShown { key: item.key(), digest: digest.as_ref().unwrap().value.clone(), tools_only: false };
        calls::allow(&t.at("state"), vec![shown]).unwrap();
        assert_eq!(list(&t)["recent"].as_array().unwrap().len(), (n + 1).min(20));
    }
    let all = list(&t);
    assert_eq!((all["held"].as_array().unwrap().len(), &all["allowed"]["servers"]), (979, &json!(21)));
}

#[test]
fn a_held_folder_that_is_gone_is_not_shown_and_a_server_is() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    let folder = t.at("home/.claude/skills/one");
    let item = Item {
        kind: Kind::Skill,
        name: "one".into(),
        place: place_of(&folder),
        source: Source::Folder(folder.clone()),
        ..server("one")
    };
    decisions::hold(&t.at("state"), &[(&item, &Err("gone".into()), Reason::Unchecked)], &[], 200).unwrap();
    hold(&t, &server("helper"), 200);
    assert_eq!(names(&list(&t)["held"]), ["helper"]);
    std::fs::create_dir_all(&folder).unwrap();
    let all = list(&t);
    let row = all["held"].as_array().unwrap().iter().find(|row| row["name"] == "one").unwrap();
    assert_eq!((&row["reason"], &row["digest"], &row["detail"]), (&json!("unchecked"), &json!(null), &json!("gone")));
}

#[test]
fn a_refused_decision_names_the_item_and_changes_nothing() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    let digest = hold(&t, &server("a"), 200);
    let state = t.at("state");
    let before = list(&t);
    let shown =
        |name: &str, digest: &str| ExtensionShown { key: server(name).key(), digest: digest.into(), tools_only: false };
    for items in [vec![shown("a", "")], vec![shown("a", &digest), shown("b", &digest)], vec![shown("", &digest)]] {
        assert!(calls::allow(&state, items).is_err());
    }
    assert!(calls::block(&state, "").unwrap_err().contains("not known"));
    assert!(calls::undo(&state, &server("a").key()).unwrap_err().contains("\"a\""));
    assert_eq!(list(&t), before);
    calls::allow(&state, vec![shown("a", &digest)]).unwrap();
    calls::undo(&state, &server("a").key()).unwrap();
    assert_eq!(list(&t), before, "undo gives back the same list");
}

fn report(path: &Path, color: Color) -> Report {
    let finding = ReportFinding {
        id: "x".into(),
        severity: Severity::High,
        title: "Looks odd".into(),
        file: "SKILL.md".into(),
        line: None,
    };
    let skill = SkillReport {
        name: "one".into(),
        root: "~/.claude/skills".into(),
        path: path.to_str().unwrap().into(),
        digest: String::new(),
        reused: false,
        result: SkillResult { color, findings: vec![finding], scanner: None },
    };
    Report { skills: vec![skill], mcp: McpReport { color: Color::None, findings: Vec::new() }, notes: Vec::new() }
}

#[test]
fn a_scan_puts_an_allowed_skill_on_hold_once_and_leaves_a_reviewed_one() {
    let t = Tmp::new();
    let folder = t.at("home/.claude/skills/one");
    let red = report(&folder, Color::Red);
    calls::flag(&t.at("state"), &red);
    assert!(!t.at("state").exists(), "a scan before the first run makes no list");

    t.put("home/.claude/skills/one/SKILL.md", "x");
    first_run(&t, &t.places());
    calls::flag(&t.at("state"), &report(&folder, Color::Yellow));
    calls::flag(&t.at("state"), &report(&t.at("home/.claude/skills/gone"), Color::Red));
    assert_eq!(list(&t)["held"], json!([]));
    calls::flag(&t.at("state"), &red);
    calls::flag(&t.at("state"), &red);
    let all = list(&t);
    let row = &all["held"][0];
    assert_eq!((&row["reason"], &row["detail"], &all["blocks"]), (&json!("flagged"), &json!("Looks odd"), &json!(1)));

    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let shown = ExtensionShown { key: text(&row["key"]), digest: text(&row["digest"]), tools_only: false };
    calls::allow(&t.at("state"), vec![shown]).unwrap();
    calls::flag(&t.at("state"), &red);
    assert_eq!(list(&t)["held"], json!([]), "the person has looked at these contents");
}

#[test]
fn a_scan_of_contents_that_changed_since_flags_nothing() {
    let t = Tmp::new();
    let file = t.put("home/.claude/skills/one/SKILL.md", "x");
    first_run(&t, &t.places());
    std::fs::write(file, "y").unwrap();
    calls::flag(&t.at("state"), &report(&t.at("home/.claude/skills/one"), Color::Red));
    let Loaded::Ready(store) = decisions::load(&t.at("state")) else { panic!() };
    assert!(store.entries.values().all(|entry| entry.held.is_none()));
    assert!(store.log.iter().all(|line| line.action != Action::Held));
}

#[test]
fn a_server_found_in_no_file_is_listed_and_can_be_allowed_and_undone() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    let event = json!({"hook_event_name": "PreToolUse", "tool_name": "mcp__other__run", "tool_input": {}});
    let passes = || check::check(&t.places(), &t.at("state"), &event).unwrap().is_none();
    assert!(!passes());
    let row = list(&t)["held"][0].clone();
    let wanted = json!(["mcp", "other", UNSEEN, "new"]);
    assert_eq!(json!([row["kind"], row["name"], row["place"], row["reason"]]), wanted);
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let key = text(&row["key"]);
    let shown = ExtensionShown { key: key.clone(), digest: text(&row["digest"]), tools_only: false };
    calls::allow(&t.at("state"), vec![shown]).unwrap();
    assert!(passes());
    calls::undo(&t.at("state"), &key).unwrap();
    assert!(!passes());
}
