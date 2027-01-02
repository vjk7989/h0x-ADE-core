use super::Tmp;
use crate::extensions::decisions::{
    Action, Entry, FILE, Loaded, Reason, Store, Summary, Verdict, allow, block, flag, hold, load, start, start_with,
    stop, undo, verdict,
};
use crate::extensions::digest::{self, Digest};
use crate::extensions::{Item, Kind, Names, Places, Source, look};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

type Contents = Result<Digest, String>;

pub(super) fn item(kind: Kind, name: &str) -> Item {
    Item {
        kind,
        name: name.to_owned(),
        place: format!("C:/nowhere/é {name}"),
        project: false,
        names: Names::default(),
        source: Source::Folder(PathBuf::from("nowhere")),
    }
}

pub(super) fn skill(name: &str) -> Item {
    item(Kind::Skill, name)
}

fn contents(files: &[(&str, &str)]) -> Contents {
    let files: BTreeMap<String, String> = files.iter().map(|(n, h)| (n.to_string(), h.to_string())).collect();
    Ok(Digest { value: format!("{files:?}"), files })
}

pub(super) fn version(text: &str) -> Contents {
    contents(&[("SKILL.md", text)])
}

/// Of an item that is too big to read.
fn sizes(text: &str) -> Contents {
    Ok(Digest { value: format!("sizes:{text}"), files: BTreeMap::new() })
}

fn unread() -> Contents {
    Err("It couldn't be read.".to_owned())
}

/// What the app shows, and hands back to `allow`.
fn shown(item: &Item, contents: &Contents) -> (String, String) {
    (item.key(), contents.as_ref().ok().unwrap().value.clone())
}

pub(super) fn ready(state: &Path) -> Store {
    match load(state) {
        Loaded::Ready(store) => store,
        other => panic!("{other:?}"),
    }
}

fn entry(state: &Path, item: &Item) -> Entry {
    ready(state).entries[&item.key()].clone()
}

pub(super) fn now(state: &Path, item: &Item, contents: &Contents) -> Verdict {
    verdict(&load(state), item, contents)
}

pub(super) fn saved(state: &Path) -> Vec<u8> {
    fs::read(state.join(FILE)).unwrap()
}

#[test]
fn without_a_file_everything_is_new_and_nothing_is_written() {
    let t = Tmp::new();
    let state = t.at("state");
    assert_eq!(load(&state), Loaded::Missing);
    assert_eq!(now(&state, &skill("a"), &version("1")), Verdict::Held(Reason::New));
    assert_eq!(now(&state, &skill("a"), &unread()), Verdict::Held(Reason::Unchecked));
    let key = skill("a").key();
    for refused in [allow(&state, &[(key.clone(), "1".into())], 1), block(&state, &key, 1), undo(&state, &key, 1)] {
        assert!(refused.unwrap_err().contains(&key));
    }
    assert_eq!(load(&state), Loaded::Missing);
}

#[test]
fn the_first_run_allows_what_is_there_except_red_and_unread_items() {
    let t = Tmp::new();
    let state = t.at("state");
    let mut brought = skill("brought");
    brought.project = true;
    let items = [
        (skill("ok"), version("1"), None),
        (item(Kind::Plugin, "red"), version("1"), Some("looks red".to_owned())),
        (item(Kind::Mcp, "unread"), unread(), None),
        (brought, version("1"), None),
    ];
    let summary = start(&state, &items, 7).unwrap();
    assert_eq!(summary, Summary { skills: 1, plugins: 1, servers: 1, on: 1, held: 2 });
    let verdicts: Vec<Verdict> = items.iter().map(|(item, contents, _)| now(&state, item, contents)).collect();
    assert_eq!(
        verdicts,
        [
            Verdict::Allowed,
            Verdict::Held(Reason::Flagged),
            Verdict::Held(Reason::Unchecked),
            Verdict::Held(Reason::New)
        ]
    );
    let ok = entry(&state, &items[0].0);
    assert!(!ok.reviewed && ok.held.is_none() && ok.decided == 7);
    let red = entry(&state, &items[1].0).held.unwrap();
    assert_eq!((red.reason, red.detail.as_str(), red.time), (Reason::Flagged, "looks red", 7));
    assert_eq!(entry(&state, &items[2].0).held.unwrap().digest, None);
    assert!(!ready(&state).entries.contains_key(&items[3].0.key()));
    assert_eq!(start(&t.at("empty"), &[], 1).unwrap(), Summary::default());
}

#[test]
fn a_second_start_keeps_decisions_and_holds_what_changed() {
    let t = Tmp::new();
    let state = t.at("state");
    let why = || Some("looks red".to_owned());
    let first = [
        (skill("looked at"), version("1"), why()),
        (skill("changed"), version("1"), None),
        (skill("off"), version("1"), None),
        (skill("same"), version("1"), None),
    ];
    start(&state, &first, 1).unwrap();
    allow(&state, &[shown(&first[0].0, &first[0].1)], 2).unwrap();
    block(&state, &first[2].0.key(), 2).unwrap();

    let second = [
        (skill("looked at"), version("1"), why()),
        (skill("changed"), version("2"), None),
        (skill("off"), version("2"), None),
        (skill("same"), version("1"), None),
        (skill("later"), version("1"), None),
    ];
    let summary = start(&state, &second, 3).unwrap();
    assert_eq!(summary, Summary { skills: 5, on: 2, held: 3, ..Summary::default() });
    let verdicts: Vec<Verdict> = second.iter().map(|(item, contents, _)| now(&state, item, contents)).collect();
    assert_eq!(
        verdicts,
        [
            Verdict::Allowed,
            Verdict::Held(Reason::Changed),
            Verdict::Blocked,
            Verdict::Allowed,
            Verdict::Held(Reason::New)
        ]
    );
    let held = entry(&state, &second[1].0).held.unwrap();
    assert_eq!((held.reason, held.changed.as_slice()), (Reason::Changed, &["SKILL.md".to_owned()][..]));
}

#[test]
fn a_start_counts_an_item_as_on_when_it_has_its_allowed_contents_again() {
    let t = Tmp::new();
    let state = t.at("state");
    let items = [(skill("a"), version("1"), None)];
    start(&state, &items, 1).unwrap();
    hold(&state, &[(&items[0].0, &version("2"), Reason::Changed)], &[], 2).unwrap();
    let summary = start(&state, &items, 3).unwrap();
    assert_eq!(now(&state, &items[0].0, &items[0].1), Verdict::Allowed);
    assert_eq!((summary.on, summary.held), (1, 0));
}

#[test]
fn allow_takes_over_exactly_what_was_shown() {
    let t = Tmp::new();
    let state = t.at("state");
    // Its folder does not exist: a read from disk would fail.
    let a = skill("a");
    let one = contents(&[("SKILL.md", "1"), ("run.sh", "1")]);
    hold(&state, &[(&a, &one, Reason::New)], &[], 1).unwrap();
    allow(&state, &[shown(&a, &one)], 2).unwrap();
    let allowed = entry(&state, &a);
    assert_eq!(allowed.files, one.as_ref().ok().unwrap().files);
    assert!(allowed.reviewed && allowed.held.is_none() && allowed.decided == 2);
    assert_eq!(now(&state, &a, &one), Verdict::Allowed);
    assert_eq!(now(&state, &a, &unread()), Verdict::Held(Reason::Unchecked));

    let two = contents(&[("SKILL.md", "1"), ("run.sh", "2"), ("new", "1")]);
    assert_eq!(now(&state, &a, &two), Verdict::Held(Reason::Changed));
    hold(&state, &[(&a, &two, Reason::Changed)], &[], 3).unwrap();
    assert_eq!(entry(&state, &a).held.unwrap().changed, ["new", "run.sh"]);
}

#[test]
fn allow_refuses_other_contents_than_those_on_hold_and_writes_nothing() {
    let t = Tmp::new();
    let state = t.at("state");
    let (a, b, c) = (skill("a"), skill("b"), skill("c"));
    let (one, two) = (version("1"), version("2"));
    hold(&state, &[(&a, &one, Reason::New), (&b, &one, Reason::New), (&c, &unread(), Reason::Unchecked)], &[], 1)
        .unwrap();
    hold(&state, &[(&a, &two, Reason::New)], &[], 2).unwrap();
    let before = saved(&state);
    for refused in [
        vec![shown(&a, &one)],
        vec![(a.key(), String::new())],
        vec![(c.key(), String::new())],
        vec![shown(&b, &one), shown(&a, &one)],
        vec![shown(&b, &one), ("skill|x|gone".to_owned(), "1".to_owned())],
    ] {
        assert!(allow(&state, &refused, 3).is_err(), "{refused:?}");
        assert_eq!(saved(&state), before, "{refused:?}");
    }
    allow(&state, &[shown(&b, &one), shown(&a, &two)], 4).unwrap();
    assert_eq!(now(&state, &a, &two), Verdict::Allowed);
    assert_eq!(now(&state, &a, &one), Verdict::Held(Reason::Changed));
}

#[test]
fn a_blocked_item_stays_off_whatever_its_contents() {
    let t = Tmp::new();
    let state = t.at("state");
    let a = skill("a");
    start(&state, &[(skill("a"), version("1"), None)], 1).unwrap();
    block(&state, &a.key(), 2).unwrap();
    for contents in [version("1"), version("2"), unread()] {
        assert_eq!(now(&state, &a, &contents), Verdict::Blocked);
    }
    hold(&state, &[(&a, &version("2"), Reason::Changed)], &[a.key()], 3).unwrap();
    assert_eq!(now(&state, &a, &version("2")), Verdict::Blocked);
    allow(&state, &[shown(&a, &version("2"))], 4).unwrap();
    assert_eq!(now(&state, &a, &version("2")), Verdict::Allowed);
}

#[test]
fn undo_restores_the_entry_as_it_was() {
    let t = Tmp::new();
    let state = t.at("state");
    let (a, one, two) = (skill("a"), version("1"), version("2"));
    let as_it_was = || Entry { before: None, decided: 0, ..entry(&state, &a) };
    let back = |what: &str, decide: &dyn Fn()| {
        let before = as_it_was();
        decide();
        assert_ne!(as_it_was(), before, "{what}");
        undo(&state, &a.key(), 9).unwrap();
        assert_eq!(as_it_was(), before, "{what}");
        assert!(undo(&state, &a.key(), 9).is_err(), "{what}");
    };
    hold(&state, &[(&a, &one, Reason::New)], &[], 1).unwrap();
    stop(&state, &a, &one, Reason::New, 2).unwrap();
    back("allow a new one", &|| allow(&state, &[shown(&a, &one)], 3).unwrap());
    back("block a new one", &|| block(&state, &a.key(), 3).unwrap());
    allow(&state, &[shown(&a, &one)], 4).unwrap();
    back("block an allowed one", &|| block(&state, &a.key(), 5).unwrap());
    hold(&state, &[(&a, &two, Reason::Changed)], &[], 6).unwrap();
    back("allow a changed one", &|| allow(&state, &[shown(&a, &two)], 7).unwrap());
    block(&state, &a.key(), 8).unwrap();
    back("allow a blocked one", &|| allow(&state, &[shown(&a, &two)], 8).unwrap());
}

#[test]
fn blocking_twice_leaves_a_way_back() {
    let t = Tmp::new();
    let state = t.at("state");
    let a = skill("a");
    start(&state, &[(skill("a"), version("1"), None)], 1).unwrap();
    block(&state, &a.key(), 2).unwrap();
    block(&state, &a.key(), 3).unwrap();
    while undo(&state, &a.key(), 4).is_ok() {}
    assert_eq!(now(&state, &a, &version("1")), Verdict::Allowed);
}

#[test]
fn a_hold_ends_when_the_allowed_contents_are_back() {
    let t = Tmp::new();
    let state = t.at("state");
    let (a, one, two) = (skill("a"), version("1"), version("2"));
    start(&state, &[(skill("a"), version("1"), None)], 1).unwrap();
    assert_eq!(hold(&state, &[(&a, &two, Reason::Changed)], &[], 2).unwrap(), [a.key()]);
    let none = hold(&state, &[], &[a.key(), "skill|x|gone".to_owned()], 3).unwrap();
    assert!(none.is_empty());
    assert!(entry(&state, &a).held.is_none());
    assert_eq!(now(&state, &a, &one), Verdict::Allowed);
    assert_eq!(ready(&state).entries.len(), 1);
}

#[test]
fn a_later_scan_holds_only_items_nobody_looked_at() {
    let t = Tmp::new();
    let state = t.at("state");
    let names = ["plain", "looked at", "off", "moved on"];
    start(&state, &names.map(|n| (skill(n), version("1"), None)), 1).unwrap();
    block(&state, &skill("looked at").key(), 2).unwrap();
    hold(&state, &[(&skill("looked at"), &version("1"), Reason::New)], &[], 2).unwrap();
    allow(&state, &[shown(&skill("looked at"), &version("1"))], 2).unwrap();
    block(&state, &skill("off").key(), 2).unwrap();
    let mut found: Vec<(String, String, String)> = names
        .map(|n| shown(&skill(n), &version(if n == "moved on" { "0" } else { "1" })))
        .map(|(key, digest)| (key, digest, "looks red".to_owned()))
        .to_vec();
    found.push(("skill|x|gone".to_owned(), "1".to_owned(), "looks red".to_owned()));
    flag(&state, &found, 3).unwrap();
    let verdicts = names.map(|n| now(&state, &skill(n), &version("1")));
    assert_eq!(verdicts, [Verdict::Held(Reason::Flagged), Verdict::Allowed, Verdict::Blocked, Verdict::Allowed]);
    assert_eq!(entry(&state, &skill("plain")).held.unwrap().detail, "looks red");
    allow(&state, &[shown(&skill("plain"), &version("1"))], 4).unwrap();
    flag(&state, &found, 5).unwrap();
    assert_eq!(now(&state, &skill("plain"), &version("1")), Verdict::Allowed);
}

#[test]
fn every_block_has_one_line_in_the_log() {
    let t = Tmp::new();
    let state = t.at("state");
    let (b, c, d) = (skill("b"), skill("c"), skill("d"));
    let one = version("1");
    let lines = |count: usize| {
        let store = ready(&state);
        assert_eq!((store.blocks, store.log.len()), (count as u64, count));
        let last = store.log.last().unwrap();
        (last.name.clone(), last.reason, last.action)
    };
    start(&state, &[(skill("a"), version("1"), Some("looks red".to_owned())), (skill("b"), version("1"), None)], 1)
        .unwrap();
    assert_eq!(lines(1), ("a".to_owned(), Reason::Flagged, Action::Held));
    let scan = [(b.key(), shown(&b, &one).1, "looks red".to_owned())];
    flag(&state, &scan, 2).unwrap();
    assert_eq!(lines(2), ("b".to_owned(), Reason::Flagged, Action::Held));
    flag(&state, &scan, 3).unwrap();
    lines(2);

    hold(&state, &[(&c, &one, Reason::New), (&c, &one, Reason::New)], &[], 4).unwrap();
    assert_eq!(lines(3), ("c".to_owned(), Reason::New, Action::Held));
    assert!(hold(&state, &[(&c, &one, Reason::New)], &[], 5).unwrap().is_empty());
    lines(3);
    hold(&state, &[(&c, &version("2"), Reason::New)], &[], 6).unwrap();
    lines(4);
    for (time, count) in [(7, 5), (8, 6)] {
        stop(&state, &c, &version("2"), Reason::New, time).unwrap();
        assert_eq!(lines(count), ("c".to_owned(), Reason::New, Action::Stopped));
    }
    assert_eq!(entry(&state, &c).held.unwrap().stops, 2);

    // A use stopped before any start saw the item is one block, not two.
    stop(&state, &d, &unread(), Reason::Unchecked, 9).unwrap();
    assert_eq!(lines(7), ("d".to_owned(), Reason::Unchecked, Action::Stopped));
    assert!(hold(&state, &[(&d, &unread(), Reason::Unchecked)], &[], 10).unwrap().is_empty());

    allow(&state, &[shown(&b, &one)], 11).unwrap();
    block(&state, &b.key(), 12).unwrap();
    undo(&state, &b.key(), 13).unwrap();
    lines(7);
    let times: Vec<u64> = ready(&state).log.iter().map(|line| line.time).collect();
    assert_eq!(times, [1, 2, 4, 6, 7, 8, 9]);
    let first = ready(&state).log.remove(0);
    assert_eq!((first.kind, first.place), (Kind::Skill, skill("a").place));
}

#[test]
fn a_blocked_item_that_is_used_is_one_line_each_time() {
    let t = Tmp::new();
    let state = t.at("state");
    let a = skill("a");
    start(&state, &[(skill("a"), version("1"), None)], 1).unwrap();
    block(&state, &a.key(), 2).unwrap();
    for count in 1..=2 {
        stop(&state, &a, &version("1"), Reason::New, 3).unwrap();
        let store = ready(&state);
        assert_eq!((store.blocks, store.log.len()), (count, count as usize));
    }
    assert_eq!(now(&state, &a, &version("1")), Verdict::Blocked);
}

#[test]
fn the_log_keeps_the_last_200_lines_while_the_count_goes_on() {
    let t = Tmp::new();
    let state = t.at("state");
    let one = version("1");
    let items: Vec<Item> = (0..201).map(|n| skill(&format!("n{n:03}"))).collect();
    let held: Vec<(&Item, &Contents, Reason)> = items.iter().map(|item| (item, &one, Reason::New)).collect();
    let ends = || {
        let store = ready(&state);
        let (first, last) = (store.log[0].name.clone(), store.log[store.log.len() - 1].name.clone());
        (store.blocks, store.log.len(), first, last)
    };
    hold(&state, &held[..200], &[], 1).unwrap();
    assert_eq!(ends(), (200, 200, "n000".into(), "n199".into()));
    hold(&state, &held[200..], &[], 2).unwrap();
    assert_eq!(ends(), (201, 200, "n001".into(), "n200".into()));
    stop(&state, &items[5], &one, Reason::New, 3).unwrap();
    assert_eq!(ends(), (202, 200, "n002".into(), "n005".into()));
    assert_eq!(ready(&state).entries.len(), 201);
}

#[test]
fn the_log_has_no_command_value_or_finding_text() {
    let t = Tmp::new();
    let state = t.at("state");
    let server = |name: &str| {
        let mut server = item(Kind::Mcp, name);
        server.names.servers = vec![json!({ "serverCommand": ["hidden-command"] })];
        server.source = Source::Text { text: "hidden-entry hidden-value".to_owned(), files: Vec::new() };
        server
    };
    let red = contents(&[("hidden-file", "1")]).map(|found| Digest { value: "1f".to_owned(), ..found });
    let first = [
        (server("red"), red, Some("hidden-finding".to_owned())),
        (server("unread"), Err("hidden-detail".to_owned()), None),
        (server("later"), version("1"), None),
    ];
    start(&state, &first, 1).unwrap();
    let (key, digest) = shown(&first[2].0, &first[2].1);
    flag(&state, &[(key, digest, "hidden-finding".to_owned())], 2).unwrap();
    for (item, contents, _) in &first {
        stop(&state, item, contents, Reason::New, 3).unwrap();
    }
    let log = ready(&state).log;
    assert_eq!(log.len(), 6);
    let text = serde_json::to_string(&log).unwrap();
    assert!(!text.contains("hidden"), "{text}");
    let Value::Object(line) = serde_json::to_value(&log[0]).unwrap() else { panic!("{text}") };
    assert_eq!(line.keys().collect::<Vec<_>>(), ["action", "digest", "kind", "name", "place", "reason", "time"]);
}

#[test]
fn a_long_file_list_is_not_kept_and_few_changed_names_are() {
    let t = Tmp::new();
    let names: Vec<String> = (0..201).map(|n| format!("f{n:03}")).collect();
    let all = |hash: &str, count: usize| {
        let files: Vec<(&str, &str)> = names[..count].iter().map(|name| (name.as_str(), hash)).collect();
        contents(&files)
    };
    for (name, count, kept, changed) in [("most", 200, 200, 20), ("over", 201, 0, 0)] {
        let item = skill(name);
        let state = t.at(name);
        start(&state, &[(skill(name), all("1", count), None)], 1).unwrap();
        assert_eq!(entry(&state, &item).files.len(), kept);
        assert_eq!(now(&state, &item, &all("1", count)), Verdict::Allowed);
        hold(&state, &[(&item, &all("2", count), Reason::Changed)], &[], 2).unwrap();
        let held = entry(&state, &item).held.unwrap();
        assert_eq!((held.files.len(), held.changed.len()), (kept, changed));
        allow(&state, &[shown(&item, &all("2", count))], 3).unwrap();
        assert_eq!(now(&state, &item, &all("2", count)), Verdict::Allowed);
    }
}

#[test]
fn a_file_that_cannot_be_used_allows_nothing_and_is_kept() {
    let t = Tmp::new();
    let a = skill("a");
    start(&t.at("good"), &[(skill("a"), version("1"), None)], 1).unwrap();
    let good = saved(&t.at("good"));
    let mut newer: Value = serde_json::from_slice(&good).unwrap();
    newer["version"] = json!(4);
    newer["extra"] = json!(true);
    let mut cut = good;
    cut.truncate(cut.len() - 1);
    let files = [
        ("empty", Vec::new()),
        ("cut", cut),
        ("list", b"[]".to_vec()),
        ("bare", br#"{"version": 1}"#.to_vec()),
        ("newer", newer.to_string().into_bytes()),
        ("huge", vec![b' '; (16 << 20) + 1]),
    ];
    for (name, bytes) in files {
        let path = t.put(&format!("{name}/{FILE}"), &bytes);
        let state = path.parent().unwrap();
        assert!(matches!(load(state), Loaded::Broken(why) if !why.is_empty()), "{name}");
        assert_eq!(now(state, &a, &version("1")), Verdict::Held(Reason::Unchecked), "{name}");
        let one = version("1");
        for refused in [
            hold(state, &[(&a, &one, Reason::New)], &[], 2).map(drop),
            stop(state, &a, &one, Reason::New, 2),
            allow(state, &[shown(&a, &one)], 2),
            block(state, &a.key(), 2),
            undo(state, &a.key(), 2),
            flag(state, &[], 2),
        ] {
            assert!(refused.is_err(), "{name}");
        }
        assert!(saved(state) == bytes, "{name}");

        // What a newer version wrote is never replaced: it holds decisions this one can't read.
        if name == "newer" {
            let refused = start(state, &[(skill("a"), version("1"), None)], 5).unwrap_err();
            assert!(refused.contains("newer"), "{refused}");
            assert!(saved(state) == bytes, "{name}");
            assert_eq!(now(state, &a, &version("1")), Verdict::Held(Reason::Unchecked), "{name}");
            assert_eq!(
                fs::read_dir(state)
                    .unwrap()
                    .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("broken"))
                    .count(),
                0
            );
            continue;
        }
        // A new list is made beside it, and what was decided in the lost one is not known any more.
        for time in [5, 6] {
            let summary = start(state, &[(skill("a"), version("1"), None)], time).unwrap();
            assert_eq!((summary.on, summary.held), (0, 1), "{name}");
            assert_eq!(now(state, &a, &version("1")), Verdict::Held(Reason::New), "{name}");
        }
        assert!(fs::read(state.join(format!("{FILE}.broken-5"))).unwrap() == bytes, "{name}");
    }
}

#[test]
fn a_second_broken_file_does_not_replace_the_first() {
    let t = Tmp::new();
    for text in ["one", "two"] {
        t.put(&format!("state/{FILE}"), text);
        start(&t.at("state"), &[], 5).unwrap();
    }
    let kept = |end: &str| fs::read_to_string(t.at(&format!("state/{FILE}.broken-5{end}"))).unwrap();
    assert_eq!((kept("").as_str(), kept("-2").as_str()), ("one", "two"));
}

#[test]
fn a_folder_in_place_of_the_file_or_a_file_in_place_of_the_folder_is_an_error() {
    let t = Tmp::new();
    let inside = t.put(&format!("state/{FILE}/inside"), "x");
    let state = t.at("state");
    assert!(matches!(load(&state), Loaded::Broken(_)));
    assert!(hold(&state, &[], &[], 1).is_err());
    assert!(inside.is_file());

    let state = t.put("plain", "x");
    assert!(start(&state, &[(skill("a"), version("1"), None)], 1).is_err());
    assert_eq!(fs::read_to_string(&state).unwrap(), "x");
}

#[test]
fn a_file_of_this_version_is_read_as_it_is() {
    let t = Tmp::new();
    let text = r#"{"version": 1, "blocks": 9, "entries": {"skill|C:/nowhere/é a|a": {
        "kind": "skill", "name": "a", "place": "C:/nowhere/é a", "project": false, "allowed": "old", "files": {},
        "blocked": false, "reviewed": true, "before": null, "decided": 3,
        "held": {"digest": "new", "files": {"run.sh": "1"}, "reason": "changed", "detail": "",
                 "changed": ["run.sh"], "time": 4, "stops": 2}}},
      "log": [{"time": 4, "kind": "skill", "name": "a", "place": "C:/nowhere/é a", "reason": "changed", "action": "held"},
              {"time": 5, "kind": "mcp", "name": "b", "place": "x", "reason": "unchecked", "action": "stopped"}]}"#;
    t.put(&format!("state/{FILE}"), text);
    let state = t.at("state");
    allow(&state, &[(skill("a").key(), "new".to_owned())], 6).unwrap();
    let mut want: Value = serde_json::from_str(text).unwrap();
    let entry = &mut want["entries"]["skill|C:/nowhere/é a|a"];
    let held = entry["held"].take();
    entry["before"] = json!({ "allowed": "old", "files": {}, "blocked": false, "reviewed": true, "held": held });
    entry["allowed"] = json!("new");
    entry["files"] = json!({ "run.sh": "1" });
    entry["decided"] = json!(6);
    assert_eq!(serde_json::from_slice::<Value>(&saved(&state)).unwrap(), want);
}

#[test]
fn two_writers_at_once_lose_nothing() {
    let t = Tmp::new();
    let state = t.at("state");
    std::thread::scope(|scope| {
        for writer in ["x", "y"] {
            let state = &state;
            scope.spawn(move || {
                for n in 0..12 {
                    let own = skill(&format!("{writer}{n}"));
                    hold(state, &[(&own, &version("1"), Reason::New)], &[], n).unwrap();
                    stop(state, &skill("both"), &version("1"), Reason::New, n).unwrap();
                }
            });
        }
    });
    let store = ready(&state);
    assert_eq!((store.entries.len(), store.blocks, store.log.len()), (25, 48, 48));
    assert_eq!(entry(&state, &skill("both")).held.unwrap().stops, 24);
    let left: Vec<_> = fs::read_dir(&state).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.iter().all(|name| !name.to_string_lossy().ends_with(".tmp")), "{left:?}");
}

#[test]
fn a_busy_file_is_an_error_after_a_short_wait() {
    let t = Tmp::new();
    let state = t.at("state");
    start(&state, &[(skill("a"), version("1"), None)], 1).unwrap();
    let before = saved(&state);
    let other = fs::File::options().write(true).open(state.join("extensions.lock")).unwrap();
    other.lock().unwrap();
    let began = std::time::Instant::now();
    assert!(block(&state, &skill("a").key(), 2).unwrap_err().contains("busy"));
    assert!(began.elapsed() < std::time::Duration::from_secs(8));
    assert_eq!(saved(&state), before);
    drop(other);
    block(&state, &skill("a").key(), 3).unwrap();
}

#[test]
fn a_launch_sees_a_skill_that_changed_since_it_was_allowed() {
    let t = Tmp::new();
    let state = t.at("state");
    t.put("home/.claude/skills/own/SKILL.md", "one");
    t.put("proj/.claude/skills/brought/SKILL.md", "one");
    let skills = |places: &Places| {
        let mut seen = look(places, &state, None).items;
        seen.retain(|looked| looked.item.kind == Kind::Skill);
        seen
    };
    let verdicts = |places: &Places| skills(places).iter().map(|looked| looked.verdict).collect::<Vec<_>>();
    let places = t.places();
    assert_eq!(verdicts(&places), [Verdict::Held(Reason::New); 2]);
    let items: Vec<_> = skills(&places).into_iter().map(|looked| (looked.item, looked.digest, None)).collect();
    start(&state, &items, 1).unwrap();
    assert_eq!(verdicts(&places), [Verdict::Allowed, Verdict::Held(Reason::New)]);

    t.put("home/.claude/skills/own/SKILL.md", "two");
    assert_eq!(verdicts(&places), [Verdict::Held(Reason::Changed), Verdict::Held(Reason::New)]);
    let seen = skills(&places);
    hold(&state, &[(&seen[0].item, &seen[0].digest, Reason::Changed)], &[], 2).unwrap();
    assert_eq!(entry(&state, &seen[0].item).held.unwrap().changed, ["SKILL.md"]);
    t.put("home/.claude/skills/own/SKILL.md", "one");
    assert_eq!(verdicts(&places)[0], Verdict::Allowed);
}

#[test]
fn an_item_too_big_to_read_is_off_until_allowed_and_again_after_a_change() {
    let t = Tmp::new();
    let state = t.at("state");
    for (kind, name) in [(Kind::Skill, "s"), (Kind::Plugin, "p"), (Kind::Mcp, "m")] {
        let big = item(kind, name);
        let (one, two) = (sizes("1"), sizes("2"));
        let unchecked = Verdict::Held(Reason::Unchecked);
        assert_eq!(now(&state, &big, &one), unchecked);
        let begin = |time| start(&state, &[(item(kind, name), sizes("1"), None)], time).unwrap();
        let first = begin(1);
        assert_eq!((first.on, first.held), (0, 1));
        assert_eq!(now(&state, &big, &one), unchecked);
        let held = entry(&state, &big).held.unwrap();
        assert_eq!((held.reason, held.digest.as_deref()), (Reason::Unchecked, Some("sizes:1")));
        assert!(!held.detail.is_empty());

        allow(&state, &[shown(&big, &one)], 2).unwrap();
        assert_eq!(now(&state, &big, &one), Verdict::Allowed);
        let again = begin(3);
        assert_eq!((again.on, again.held), (1, 0));
        assert_eq!(now(&state, &big, &two), unchecked);
        assert_eq!(hold(&state, &[(&big, &two, Reason::Unchecked)], &[], 4).unwrap(), [big.key()]);
        assert!(hold(&state, &[(&big, &two, Reason::Unchecked)], &[], 5).unwrap().is_empty());
        assert!(allow(&state, &[shown(&big, &one)], 6).is_err());

        allow(&state, &[shown(&big, &two)], 6).unwrap();
        undo(&state, &big.key(), 7).unwrap();
        assert_eq!((now(&state, &big, &one), now(&state, &big, &two)), (Verdict::Allowed, unchecked));
        block(&state, &big.key(), 8).unwrap();
        for contents in [&one, &two, &version("1")] {
            assert_eq!(now(&state, &big, contents), Verdict::Blocked);
        }
        undo(&state, &big.key(), 9).unwrap();
        assert_eq!(now(&state, &big, &one), Verdict::Allowed);
    }
}

#[test]
fn an_allowed_item_that_grows_too_big_or_shrinks_again_is_held() {
    let t = Tmp::new();
    let state = t.at("state");
    let a = skill("a");
    let small = || contents(&[("SKILL.md", "1"), ("run.sh", "1")]);
    let big = sizes("1");
    start(&state, &[(skill("a"), small(), None)], 1).unwrap();
    assert_eq!(now(&state, &a, &big), Verdict::Held(Reason::Unchecked));
    let second = start(&state, &[(skill("a"), sizes("1"), None)], 2).unwrap();
    assert_eq!((second.on, second.held), (0, 1));
    let held = entry(&state, &a).held.unwrap();
    assert_eq!((held.reason, held.changed), (Reason::Unchecked, Vec::new()));
    assert_eq!(now(&state, &a, &small()), Verdict::Allowed);

    allow(&state, &[shown(&a, &big)], 3).unwrap();
    assert_eq!(now(&state, &a, &big), Verdict::Allowed);
    assert_eq!(now(&state, &a, &small()), Verdict::Held(Reason::Changed));
    hold(&state, &[(&a, &small(), Reason::Changed)], &[], 4).unwrap();
    assert_eq!(entry(&state, &a).held.unwrap().changed, Vec::<String>::new());
    allow(&state, &[shown(&a, &small())], 5).unwrap();
    assert_eq!(now(&state, &a, &small()), Verdict::Allowed);
}

#[test]
fn without_time_to_read_nothing_is_allowed_and_blocked_items_are_not_read() {
    let t = Tmp::new();
    let state = t.at("state");
    t.put("home/.claude/skills/on/SKILL.md", "x");
    t.put("home/.claude/skills/off/SKILL.md", "x");
    let skills = |limit: Option<Duration>| {
        let mut seen = look(&t.places(), &state, limit).items;
        seen.retain(|looked| looked.item.kind == Kind::Skill);
        seen
    };
    let items: Vec<_> = skills(None).into_iter().map(|looked| (looked.item, looked.digest, None)).collect();
    start(&state, &items, 1).unwrap();
    let off = items.iter().find(|(item, ..)| item.name == "off").unwrap().0.key();
    block(&state, &off, 2).unwrap();
    let before = saved(&state);
    for limit in [Some(Duration::ZERO), None] {
        let seen = skills(limit);
        assert_eq!(seen.len(), 2);
        for looked in seen {
            let why = looked.digest.err();
            match (looked.item.name.as_str(), limit) {
                ("off", _) => {
                    assert_eq!(looked.verdict, Verdict::Blocked);
                    assert!(why.is_some_and(|why| why != digest::LATE), "{limit:?}");
                }
                (_, Some(_)) => {
                    assert_eq!(looked.verdict, Verdict::Held(Reason::Unchecked));
                    assert_eq!(why.as_deref(), Some(digest::LATE));
                }
                (_, None) => assert_eq!((looked.verdict, why), (Verdict::Allowed, None)),
            }
        }
    }
    assert!(saved(&state) == before);
}

#[test]
fn every_item_read_at_the_same_time_keeps_its_own_digest() {
    let t = Tmp::new();
    for n in 0..30 {
        t.put(&format!("home/.claude/skills/s{n}/SKILL.md"), format!("{n}"));
    }
    let mut seen = look(&t.places(), &t.at("state"), None).items;
    seen.retain(|looked| looked.item.kind == Kind::Skill);
    assert_eq!(seen.len(), 30);
    for looked in seen {
        assert_eq!(
            looked.digest.unwrap().value,
            digest::of(&looked.item.source).unwrap().value,
            "{}",
            looked.item.name
        );
    }
}

#[test]
fn after_a_first_check_that_found_nothing_all_that_comes_waits() {
    for hold_all in [false, true] {
        let t = Tmp::new();
        let state = t.at("state");
        assert_eq!(start_with(&state, &[], hold_all, 1).unwrap(), Summary::default());
        let mut brought = skill("brought");
        brought.project = true;
        let items = [
            (skill("new"), version("1"), None),
            (item(Kind::Plugin, "new"), version("1"), None),
            (item(Kind::Mcp, "new"), version("1"), None),
            (item(Kind::Agent, "new"), version("1"), None),
            (item(Kind::Project, "new"), version("1"), None),
            (skill("red"), version("1"), Some("looks red".to_owned())),
            (skill("unread"), unread(), None),
            (skill("too big"), sizes("1"), None),
            (brought, version("1"), None),
        ];
        let [new, red, unchecked] = [Reason::New, Reason::Flagged, Reason::Unchecked];
        let reasons = [new, new, new, new, new, red, unchecked, unchecked];
        for time in [2, 3] {
            let summary = start(&state, &items, time).unwrap();
            assert_eq!(summary, Summary { skills: 4, plugins: 1, servers: 1, on: 0, held: 8 });
            for ((item, contents, _), reason) in items.iter().zip(reasons) {
                let entry = entry(&state, item);
                assert_eq!(now(&state, item, contents), Verdict::Held(reason), "{}", item.key());
                assert_eq!((entry.allowed, entry.held.map(|h| (h.reason, h.time))), (None, Some((reason, 2))));
            }
            assert_eq!(ready(&state).entries.len(), 8, "what a project brought waits for its start");
        }

        // Taken off hold without a decision, it is still new.
        hold(&state, &[], &[items[0].0.key()], 4).unwrap();
        assert_eq!(start(&state, &items, 5).unwrap().held, 8);
        assert_eq!(now(&state, &items[0].0, &items[0].1), Verdict::Held(Reason::New));
    }
}

// ---- A start that holds everything new ----

#[test]
fn a_start_that_holds_all_puts_on_hold_what_nobody_decided_and_keeps_the_rest() {
    let t = Tmp::new();
    let state = t.at("state");
    let why = || Some("looks red".to_owned());
    let known = [
        (skill("as it was"), version("1"), None),
        (skill("changed"), version("1"), None),
        (skill("off"), version("1"), None),
        (skill("looked at"), version("1"), why()),
    ];
    start(&state, &known, 1).unwrap();
    allow(&state, &[shown(&known[3].0, &known[3].1)], 2).unwrap();
    block(&state, &known[2].0.key(), 2).unwrap();
    let mut brought = skill("brought");
    brought.project = true;
    let items = [
        (skill("as it was"), version("1"), None),
        (skill("changed"), version("2"), None),
        (skill("off"), version("1"), None),
        (skill("looked at"), version("1"), why()),
        (skill("new"), version("1"), None),
        (item(Kind::Mcp, "new server"), version("1"), None),
        (item(Kind::Agent, "new agent"), version("1"), None),
        (item(Kind::Plugin, "red"), version("1"), why()),
        (skill("unread"), unread(), None),
        (skill("too big"), sizes("1"), None),
        (brought, version("1"), None),
    ];
    let summary = start_with(&state, &items, true, 3).unwrap();
    assert_eq!(summary, Summary { skills: 7, plugins: 1, servers: 1, on: 2, held: 8 });
    let verdicts: Vec<Verdict> = items.iter().map(|(item, contents, _)| now(&state, item, contents)).collect();
    let held = Verdict::Held;
    assert_eq!(
        verdicts,
        [
            Verdict::Allowed,
            held(Reason::Changed),
            Verdict::Blocked,
            Verdict::Allowed,
            held(Reason::New),
            held(Reason::New),
            held(Reason::New),
            held(Reason::Flagged),
            held(Reason::Unchecked),
            held(Reason::Unchecked),
            held(Reason::New),
        ]
    );
    assert!(!ready(&state).entries.contains_key(&items[10].0.key()), "what a project brought waits for its start");
    for (at, reason) in [(4, Reason::New), (7, Reason::Flagged), (9, Reason::Unchecked)] {
        let entry = entry(&state, &items[at].0);
        assert_eq!((entry.allowed, entry.held.map(|h| (h.reason, h.time))), (None, Some((reason, 3))), "{at}");
    }

    // A second start of either kind decides nothing.
    let before = saved(&state);
    for hold_all in [false, true] {
        assert_eq!(start_with(&state, &items, hold_all, 4).unwrap(), summary, "{hold_all}");
        assert!(saved(&state) == before, "{hold_all}: the list changed");
    }

    let (new, other) = (&items[4], &items[5]);
    allow(&state, &[shown(&new.0, &new.1)], 5).unwrap();
    block(&state, &other.0.key(), 5).unwrap();
    for hold_all in [true, false] {
        let summary = start_with(&state, &items, hold_all, 6).unwrap();
        assert_eq!((summary.on, summary.held), (3, 7), "{hold_all}");
        assert_eq!(now(&state, &new.0, &new.1), Verdict::Allowed, "{hold_all}");
        assert_eq!(now(&state, &other.0, &other.1), Verdict::Blocked, "{hold_all}");
    }
    for (item, contents, _) in [new, other] {
        undo(&state, &item.key(), 7).unwrap();
        assert_eq!(now(&state, item, contents), Verdict::Held(Reason::New));
    }
    assert_eq!(
        start_with(&state, &items, false, 8).unwrap(),
        summary,
        "on hold, not new: a plain start allows nothing"
    );
}

#[test]
fn a_start_that_does_not_hold_all_is_the_start_of_before() {
    let t = Tmp::new();
    let items = [
        (skill("a"), version("1"), None),
        (item(Kind::Plugin, "red"), version("1"), Some("looks red".to_owned())),
        (item(Kind::Mcp, "unread"), unread(), None),
    ];
    let (plain, without) = (t.at("plain"), t.at("without"));
    for time in [1, 2] {
        assert_eq!(start_with(&without, &items, false, time).unwrap(), start(&plain, &items, time).unwrap());
        assert!(saved(&without) == saved(&plain));
    }
    assert_eq!(now(&without, &items[0].0, &items[0].1), Verdict::Allowed);
    for hold_all in [false, true] {
        let state = t.at(&format!("nothing {hold_all}"));
        assert_eq!(start_with(&state, &[], hold_all, 1).unwrap(), Summary::default());
        assert!(ready(&state).entries.is_empty());
    }
    // What was allowed by a plain start stays allowed.
    let on = start_with(&plain, &items, true, 3).unwrap();
    assert_eq!((on.on, on.held), (1, 2));
}

#[test]
fn a_start_that_cannot_write_says_so_and_leaves_the_list() {
    let t = Tmp::new();
    let state = t.at("state");
    start(&state, &[(skill("a"), version("1"), None)], 1).unwrap();
    block(&state, &skill("a").key(), 2).unwrap();
    let before = saved(&state);
    let more = [(skill("a"), version("1"), None), (skill("b"), version("1"), None)];
    fs::remove_file(state.join("extensions.lock")).unwrap();
    fs::create_dir(state.join("extensions.lock")).unwrap();
    for hold_all in [false, true] {
        let why = start_with(&state, &more, hold_all, 3).unwrap_err();
        assert!(why.contains("extensions.lock"), "{why}");
        assert!(saved(&state) == before, "{hold_all}");
    }
    assert_eq!(fs::read_dir(&state).unwrap().count(), 2, "nothing is left behind");
    fs::remove_dir(state.join("extensions.lock")).unwrap();
    assert_eq!(start_with(&state, &more, true, 4).unwrap().held, 2);
    assert_eq!(now(&state, &more[0].0, &more[0].1), Verdict::Blocked);

    let file = t.put("file", "x");
    assert!(start_with(&file, &more, true, 5).is_err());
    assert_eq!(fs::read_to_string(file).unwrap(), "x");
}
