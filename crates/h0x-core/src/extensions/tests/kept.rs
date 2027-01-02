//! What a core keeps is known to the whole test program and never forgotten, so each case has a
//! state folder of its own. No core runs here.

use super::Tmp;
use super::decisions::{item, now, ready, saved, skill, version};
use crate::extensions::decisions::{
    self, FILE, Reason, Store, Verdict, add_agents, allow, allow_limited, block, flag, hold, set_tools, start, stop,
    stop_tool, undo,
};
use crate::extensions::kept::{self, Changed, look, switch, watch};
use crate::extensions::{Agent, Kind, calls, place_of};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const CORE: &str = "core-1";
const ON: &str = "extension_hold = true\n";

fn state(t: &Tmp) -> PathBuf {
    t.at("sessions/one")
}

fn config(t: &Tmp) -> PathBuf {
    t.at("config.toml")
}

fn key(name: &str) -> String {
    if name == "listed" { item(Kind::Mcp, name).key() } else { skill(name).key() }
}

fn digest(text: &str) -> String {
    version(text).ok().unwrap().value
}

/// One that is on, one blocked, one allowed but risky, one on hold, and a server with a tool list.
fn prepared() -> Tmp {
    let t = Tmp::new();
    t.put("config.toml", ON);
    let state = state(&t);
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    let items = [skill("on"), skill("off"), skill("risky")];
    start(&state, &items.map(|item| (item, version("1"), None)), 1).unwrap();
    block(&state, &key("off"), 2).unwrap();
    let listed = item(Kind::Mcp, "listed");
    hold(&state, &[(&listed, &version("1"), Reason::New)], &[], 2).unwrap();
    allow_limited(&state, &[(listed.key(), digest("1"))], &[listed.key()], 2).unwrap();
    set_tools(&state, &key("listed"), Some(&["list".to_owned(), "read".to_owned()]), 2).unwrap();
    flag(&state, &[(key("risky"), digest("1"), "looks red".to_owned())], 3).unwrap();
    hold(&state, &[(&skill("waits"), &version("1"), Reason::New)], &[], 4).unwrap();
    t
}

fn arm(t: &Tmp) -> Option<Value> {
    watch(&state(t), &config(t), CORE, None, None).unwrap().last
}

/// Writes the list as another program does.
fn outside(state: &Path, edit: impl FnOnce(&mut Value)) {
    let mut list = serde_json::from_slice(&saved(state)).unwrap();
    edit(&mut list);
    fs::write(state.join(FILE), serde_json::to_vec(&list).unwrap()).unwrap();
}

fn at<'a>(list: &'a mut Value, name: &str) -> &'a mut Value {
    &mut list["entries"][key(name)]
}

fn remove(list: &mut Value, name: &str) {
    list["entries"].as_object_mut().unwrap().remove(&key(name)).unwrap();
}

/// A copy of the one that is on, under a name nobody decided about.
fn add(list: &mut Value) {
    let mut copy = at(list, "on").clone();
    copy["name"] = "added".into();
    *at(list, "added") = copy;
}

type Row = (&'static str, &'static str, fn(&mut Value));

const LOOSER: [Row; 13] = [
    ("a block is lifted", "off", |list| at(list, "off")["blocked"] = false.into()),
    ("a blocked one is gone", "off", |list| remove(list, "off")),
    ("other contents are allowed", "on", |list| at(list, "on")["allowed"] = digest("2").into()),
    ("one on hold is allowed", "waits", |list| {
        at(list, "waits")["allowed"] = digest("1").into();
        at(list, "waits")["held"] = Value::Null;
    }),
    ("an unknown one is allowed", "added", add),
    ("marked as looked at", "on", |list| at(list, "on")["reviewed"] = true.into()),
    ("the tool list is gone", "listed", |list| {
        at(list, "listed").as_object_mut().unwrap().remove("tools").unwrap();
    }),
    ("one more tool", "listed", |list| at(list, "listed")["tools"] = json!(["list", "read", "write"])),
    ("another tool", "listed", |list| at(list, "listed")["tools"] = json!(["write"])),
    ("the hold of a risky one is gone", "risky", |list| at(list, "risky")["held"] = Value::Null),
    ("undo: other contents", "off", |list| at(list, "off")["before"]["allowed"] = digest("2").into()),
    ("undo: a record where there was none", "waits", |list| {
        let mut before = at(list, "off")["before"].clone();
        before["allowed"] = digest("1").into();
        at(list, "waits")["before"] = before;
    }),
    ("undo: not blocked before", "listed", |list| {
        let before = at(list, "off")["before"].clone();
        at(list, "listed")["before"] = before;
    }),
];

fn asked(state: &Path) -> Option<(bool, Vec<String>, usize)> {
    kept::changed(state).map(|Changed { off, items, more, .. }| (off, items, more))
}

// ---- The list ----

#[test]
fn a_core_that_keeps_nothing_puts_nothing_back() {
    for (what, _, edit) in LOOSER {
        let t = prepared();
        let (state, config) = (state(&t), config(&t));
        outside(&state, edit);
        let list = saved(&state);
        look(&state, &config);
        hold(&state, &[], &[], 9).unwrap();
        let wanted: Store = serde_json::from_slice(&list).unwrap();
        assert_eq!(ready(&state).entries, wanted.entries, "{what}");

        fs::write(&config, "extension_hold = false\n").unwrap();
        let current = kept::current(&state, &config);
        assert_eq!((current.on, current.switched_off), (false, false));
        assert_eq!(fs::read_to_string(&config).unwrap(), "extension_hold = false\n");
        assert!(!kept::armed(&state) && kept::changed(&state).is_none(), "{what}");
    }
}

#[test]
fn a_looser_list_is_put_back_with_one_question_for_each_change() {
    for (what, name, edit) in LOOSER {
        let t = prepared();
        let (state, config) = (state(&t), config(&t));
        arm(&t);
        let before = ready(&state);
        let question = Some((false, vec![name.to_owned()], 0));
        for round in ["first", "the same again"] {
            outside(&state, edit);
            look(&state, &config);
            assert_eq!(ready(&state), before, "{what}: {round}");
            assert_eq!(asked(&state), question, "{what}: {round}");
            switch(&state, &config, CORE, true).unwrap();
            look(&state, &config);
            assert_eq!(asked(&state), None, "{what}: {round}: answered");
        }
        // No look in between: what comes next reads the list itself.
        outside(&state, edit);
        hold(&state, &[], &[], 9).unwrap();
        assert_eq!((ready(&state), asked(&state)), (before, question), "{what}: by the next change");
    }
}

#[test]
fn a_lost_or_damaged_list_is_put_back() {
    let big = vec![b' '; (16 << 20) + 1];
    let rows: [Option<&[u8]>; 6] = [None, Some(b""), Some(b"{"), Some(b"[]"), Some(b"\xff\xfe"), Some(&big)];
    for lost in rows {
        let t = prepared();
        let (state, config) = (state(&t), config(&t));
        arm(&t);
        let before = ready(&state);
        let what = lost.map(|bytes| &bytes[..bytes.len().min(9)]);
        match lost {
            Some(bytes) => fs::write(state.join(FILE), bytes).unwrap(),
            None => fs::remove_file(state.join(FILE)).unwrap(),
        }
        // A check after it is no first one, which would allow what it finds.
        let summary = start(&state, &[(skill("fresh"), version("1"), None)], 9).unwrap();
        assert_eq!((summary.on, summary.held), (0, 1), "{what:?}");
        look(&state, &config);
        let mut after = ready(&state);
        after.entries.remove(&key("fresh")).unwrap();
        assert_eq!(after.entries, before.entries, "{what:?}");
        assert!(asked(&state).is_some_and(|(off, ..)| !off), "{what:?}");
    }
}

#[test]
fn a_stricter_list_stays_without_a_question_and_is_kept_from_then_on() {
    let rows: [Row; 5] = [
        ("blocked", "on", |list| at(list, "on")["blocked"] = true.into()),
        ("gone", "on", |list| remove(list, "on")),
        ("no longer allowed", "on", |list| at(list, "on")["allowed"] = Value::Null),
        ("not looked at", "off", |list| at(list, "off")["reviewed"] = false.into()),
        ("fewer tools", "listed", |list| at(list, "listed")["tools"] = json!(["read"])),
    ];
    for (what, name, edit) in rows {
        let t = prepared();
        let (state, config) = (state(&t), config(&t));
        arm(&t);
        let first = saved(&state);
        outside(&state, edit);
        let (bytes, strict) = (saved(&state), ready(&state));
        look(&state, &config);
        assert!(saved(&state) == bytes && asked(&state).is_none(), "{what}");

        fs::write(state.join(FILE), first).unwrap();
        look(&state, &config);
        assert_eq!(ready(&state), strict, "{what}");
        assert_eq!(asked(&state), Some((false, vec![name.to_owned()], 0)), "{what}");
    }
}

#[test]
fn what_launchers_write_stays_without_a_question() {
    type Write = (&'static str, fn(&mut Value));
    let rows: [Write; 5] = [
        ("a new hold", |list| {
            let mut copy = at(list, "waits").clone();
            copy["name"] = "late".into();
            *at(list, "late") = copy;
        }),
        ("an allowed one on hold", |list| {
            let held = at(list, "waits")["held"].clone();
            at(list, "on")["held"] = held;
        }),
        ("a count", |list| {
            at(list, "waits")["held"]["stops"] = 7.into();
            list["blocks"] = 99.into();
        }),
        ("a log line", |list| {
            let line = list["log"][0].clone();
            list["log"].as_array_mut().unwrap().push(line);
        }),
        ("a tool that was stopped", |list| at(list, "listed")["asked"] = json!(["write"])),
    ];
    for (what, edit) in rows {
        let t = prepared();
        let (state, config) = (state(&t), config(&t));
        arm(&t);
        outside(&state, edit);
        let bytes = saved(&state);
        look(&state, &config);
        assert!(saved(&state) == bytes && asked(&state).is_none(), "{what}");
        // Beside something looser it stays too.
        outside(&state, edit);
        let wanted = ready(&state);
        outside(&state, |list| at(list, "off")["blocked"] = false.into());
        look(&state, &config);
        assert_eq!(ready(&state), wanted, "{what}");
    }
}

#[test]
fn a_risky_one_keeps_its_hold_when_another_hold_replaces_it() {
    let t = prepared();
    let state = state(&t);
    arm(&t);
    outside(&state, |list| {
        let held = at(list, "waits")["held"].clone();
        at(list, "risky")["held"] = held;
        at(list, "risky")["held"]["digest"] = digest("2").into();
    });
    look(&state, &config(&t));
    assert_eq!(now(&state, &skill("risky"), &version("1")), Verdict::Held(Reason::Flagged));
}

#[test]
fn an_unknown_blocked_one_brings_no_undo_that_allows() {
    let t = prepared();
    let state = state(&t);
    arm(&t);
    outside(&state, |list| {
        add(list);
        let before = at(list, "off")["before"].clone();
        at(list, "added")["before"] = before;
        at(list, "added")["blocked"] = true.into();
    });
    look(&state, &config(&t));
    let _ = undo(&state, &key("added"), 9);
    assert_ne!(now(&state, &skill("added"), &version("1")), Verdict::Allowed);
}

#[test]
fn a_busy_lock_or_a_list_that_cannot_be_read_is_tried_again() {
    let t = prepared();
    let (state, config) = (state(&t), config(&t));
    arm(&t);
    let before = ready(&state);
    let loosen: fn(&mut Value) = |list| at(list, "off")["blocked"] = false.into();
    outside(&state, loosen);
    let bytes = saved(&state);
    let busy = decisions::lock(&state).unwrap();
    look(&state, &config);
    assert!(saved(&state) == bytes && asked(&state).is_none(), "busy");
    drop(busy);
    look(&state, &config);
    assert_eq!(ready(&state), before);
    switch(&state, &config, CORE, true).unwrap();

    fs::remove_file(state.join(FILE)).unwrap();
    fs::create_dir(state.join(FILE)).unwrap();
    look(&state, &config);
    assert!(state.join(FILE).is_dir() && asked(&state).is_none(), "not readable");
    fs::remove_dir(state.join(FILE)).unwrap();
    fs::write(state.join(FILE), bytes).unwrap();
    look(&state, &config);
    assert_eq!(ready(&state), before);
}

#[test]
fn a_list_of_a_newer_version_is_left_alone() {
    let newer = |list: &mut Value| {
        list["version"] = 99.into();
        at(list, "off")["blocked"] = false.into();
    };
    for armed_before in [true, false] {
        let t = prepared();
        let (state, config) = (state(&t), config(&t));
        let (first, before) = (saved(&state), ready(&state));
        if armed_before {
            arm(&t);
        }
        outside(&state, newer);
        let bytes = saved(&state);
        arm(&t);
        look(&state, &config);
        assert!(block(&state, &key("on"), 9).is_err());
        assert!(saved(&state) == bytes && asked(&state).is_none(), "{armed_before}");
        if armed_before {
            // What was kept before it still counts.
            fs::write(state.join(FILE), first).unwrap();
            outside(&state, |list| at(list, "off")["blocked"] = false.into());
            look(&state, &config);
            assert_eq!(ready(&state), before);
        }
    }
}

#[test]
fn what_the_app_decides_is_kept_and_never_a_question() {
    let t = prepared();
    let (state, config) = (state(&t), config(&t));
    arm(&t);
    let step = |what: &str, done: Result<(), String>| {
        done.unwrap_or_else(|why| panic!("{what}: {why}"));
        let bytes = saved(&state);
        look(&state, &config);
        assert!(saved(&state) == bytes && asked(&state).is_none(), "{what}");
    };
    let tools = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
    let (waits, listed) = (key("waits"), key("listed"));
    step("allow", allow(&state, &[(waits.clone(), digest("1"))], 10));
    step("undo it", undo(&state, &waits, 11));
    step("block", block(&state, &key("on"), 12));
    step("undo it", undo(&state, &key("on"), 13));
    step("lift a block", undo(&state, &key("off"), 14));
    step("allow a risky one", allow(&state, &[(key("risky"), digest("1"))], 15));
    step("more tools", set_tools(&state, &listed, Some(&tools(&["read", "write"])), 16));
    step("a stopped tool", stop_tool(&state, std::slice::from_ref(&listed), Some("drop"), 17));
    step("no tool list", set_tools(&state, &listed, None, 18));
    step("a stop", stop(&state, &skill("on"), &version("2"), Reason::Changed, 19));
    step("its agents", add_agents(&state, &[(waits, Agent::Codex)]));
    step("a second check", start(&state, &[(skill("late"), version("1"), None)], 20).map(drop));
    step("allow with an empty tool list", {
        let server = item(Kind::Mcp, "late server");
        let held = hold(&state, &[(&server, &version("1"), Reason::New)], &[], 21).map(drop);
        held.and_then(|()| allow_limited(&state, &[(server.key(), digest("1"))], &[server.key()], 22))
    });

    // Nothing there yet: the first check is still the first one.
    let t = Tmp::new();
    let state = t.at("sessions/one");
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    watch(&state, &config, CORE, None, None).unwrap();
    let summary = start(&state, &[(skill("on"), version("1"), None)], 1).unwrap();
    assert_eq!((summary.on, summary.held), (1, 0));
    look(&state, &config);
    assert_eq!((now(&state, &skill("on"), &version("1")), asked(&state)), (Verdict::Allowed, None));
}

// ---- The switch ----

#[test]
fn a_switch_turned_off_outside_is_on_again_with_one_question() {
    let big = "# one\r\n[a]\r\nextension_hold = false\r\n";
    for (text, wanted) in [
        (Some(""), ON.to_owned()),
        (None, ON.to_owned()),
        (Some("extension_hold = false\n"), ON.to_owned()),
        (Some("a = 1\nextension_hold = \"true\"\nb = 2"), "a = 1\nextension_hold = true\nb = 2".to_owned()),
        (Some(big), format!("extension_hold = true\r\n{big}")),
    ] {
        let t = prepared();
        let (state, config) = (state(&t), config(&t));
        arm(&t);
        let list = saved(&state);
        for round in ["first", "the same again"] {
            match text {
                Some(text) => fs::write(&config, text).unwrap(),
                None => fs::remove_file(&config).unwrap(),
            }
            assert!(calls::list(&state, &config).on, "{text:?}: before a look");
            let current = kept::current(&state, &config);
            assert_eq!((current.on, current.switched_off), (true, false), "{text:?}: {round}");
            assert_eq!(fs::read_to_string(&config).unwrap(), wanted, "{text:?}: {round}");
            look(&state, &config);
            assert_eq!(asked(&state), Some((true, vec![], 0)), "{text:?}: {round}");
            switch(&state, &config, CORE, true).unwrap();
            look(&state, &config);
            assert_eq!(asked(&state), None, "{text:?}: {round}: answered");
            assert_eq!(fs::read_to_string(&config).unwrap(), wanted, "{text:?}: {round}: answered");
        }
        assert!(saved(&state) == list);
    }
}

#[test]
fn the_apps_own_switching_is_never_a_question() {
    let t = prepared();
    let (state, config) = (state(&t), config(&t));
    arm(&t);
    let own = "model = 1\n";
    fs::write(&config, format!("{ON}{own}")).unwrap();
    for _ in 0..2 {
        switch(&state, &config, CORE, false).unwrap();
        for _ in 0..2 {
            let current = kept::current(&state, &config);
            assert_eq!((current.on, current.switched_off, asked(&state)), (false, true, None));
            assert_eq!(fs::read_to_string(&config).unwrap(), own);
        }
        switch(&state, &config, CORE, true).unwrap();
        let current = kept::current(&state, &config);
        assert_eq!((current.on, current.switched_off, asked(&state)), (true, false, None));
        assert_eq!(fs::read_to_string(&config).unwrap(), format!("{ON}{own}"));
    }
    // Off, and then on by hand: stricter, and kept from then on.
    switch(&state, &config, CORE, false).unwrap();
    fs::write(&config, ON).unwrap();
    look(&state, &config);
    assert_eq!(asked(&state), None);
    fs::write(&config, "").unwrap();
    assert!(kept::current(&state, &config).on);
    assert_eq!(asked(&state), Some((true, vec![], 0)));
}

#[test]
fn a_config_that_cannot_be_used_is_not_touched_and_counts_as_on() {
    for text in [&b"a = ["[..], b"extension_hold = false\nextension_hold = false\n", b"\xff\xfe"] {
        let t = prepared();
        let (state, config) = (state(&t), config(&t));
        arm(&t);
        fs::write(&config, text).unwrap();
        assert!(kept::current(&state, &config).on && kept::on(&state, &config), "{text:?}");
        assert!(fs::read(&config).unwrap() == text && asked(&state).is_none(), "{text:?}");
        assert!(switch(&state, &config, CORE, false).is_err(), "{text:?}");
        assert!(fs::read(&config).unwrap() == text && kept::current(&state, &config).on, "{text:?}");

        fs::write(&config, "extension_hold = false\n").unwrap();
        look(&state, &config);
        assert_eq!(fs::read_to_string(&config).unwrap(), ON, "{text:?}: readable again");
        assert_eq!(asked(&state), Some((true, vec![], 0)), "{text:?}");
    }
}

// ---- The question ----

#[test]
fn watch_and_the_list_show_the_same_question_and_what_is_kept_only_when_it_is_new() {
    let t = prepared();
    let (state, config) = (state(&t), config(&t));
    let first = watch(&state, &config, CORE, None, None).unwrap();
    assert!(first.last.is_some() && first.changed.is_none());
    let same = watch(&state, &config, CORE, None, Some(&first.seen)).unwrap();
    assert!(same.seen == first.seen && same.last.is_none() && same.changed.is_none());

    outside(&state, |list| at(list, "off")["blocked"] = false.into());
    fs::write(&config, "").unwrap();
    let asked = watch(&state, &config, CORE, None, Some(&first.seen)).unwrap();
    assert!(asked.last.is_none(), "what is kept is the same");
    let Changed { off, items, .. } = asked.changed.clone().unwrap();
    assert_eq!((off, items), (true, vec!["off".to_owned()]));
    assert_eq!(calls::list(&state, &config).changed, asked.changed);

    switch(&state, &config, CORE, true).unwrap();
    assert!(calls::list(&state, &config).changed.is_none());
    block(&state, &key("on"), 9).unwrap();
    let other = watch(&state, &config, CORE, None, Some(&first.seen)).unwrap();
    assert!(other.seen != first.seen && other.last.is_some() && other.changed.is_none());
}

#[test]
fn a_question_names_twenty_and_counts_the_rest_once() {
    let t = Tmp::new();
    let (state, config) = (state(&t), config(&t));
    fs::create_dir_all(state.parent().unwrap()).unwrap();
    let names: Vec<String> = (0..25).map(|n| format!("n{n:02}")).collect();
    start(&state, &names.iter().map(|name| (skill(name), version("1"), None)).collect::<Vec<_>>(), 1).unwrap();
    arm(&t);
    for round in ["first", "again, not answered yet"] {
        outside(&state, |list| names.iter().for_each(|name| at(list, name)["reviewed"] = true.into()));
        look(&state, &config);
        assert_eq!(asked(&state), Some((false, names[..20].to_vec(), 5)), "{round}");
    }
}

// ---- The next core ----

/// The state folder of a core that comes after the one of `t`, and what the app gives back to it.
fn next_core(t: &Tmp, name: &str) -> (PathBuf, Value) {
    let (mut last, next) = (arm(t).unwrap(), t.at("next").join(name));
    fs::create_dir_all(&next).unwrap();
    fs::copy(state(t).join(FILE), next.join(FILE)).unwrap();
    last["state"] = place_of(&next).into();
    (next, last)
}

#[test]
fn a_new_core_makes_the_list_no_looser_than_the_one_before_it_kept() {
    for (what, name, edit) in LOOSER {
        // The record for Undo is not handed over.
        if what.starts_with("undo") {
            continue;
        }
        let t = prepared();
        let config = config(&t);
        let (state, last) = next_core(&t, "one");
        let before = ready(&state);
        outside(&state, edit);
        let first = watch(&state, &config, CORE, Some(last.clone()), None).unwrap();
        assert_eq!(asked(&state), Some((false, vec![name.to_owned()], 0)), "{what}");
        let after = ready(&state);
        assert!(after.entries.contains_key(&key("off")), "{what}");
        for (key, entry) in &after.entries {
            let Some(old) = before.entries.get(key) else { panic!("{what}: {key}") };
            assert!(entry.allowed.is_none() || entry.allowed == old.allowed, "{what}: {key}");
            assert!(entry.blocked == old.blocked && entry.reviewed <= old.reviewed, "{what}: {key}");
            let kept = |old| entry.tools.as_ref().is_some_and(|new| new.is_subset(old));
            assert!(old.tools.as_ref().is_none_or(kept), "{what}: {key}");
        }
        assert_eq!(now(&state, &skill("risky"), &version("1")), Verdict::Held(Reason::Flagged), "{what}");

        let bytes = saved(&state);
        let second = watch(&state, &config, CORE, Some(last), Some(&first.seen)).unwrap();
        assert!(second.changed == first.changed && saved(&state) == bytes, "{what}: given back twice");
    }

    let t = prepared();
    let (state, last) = next_core(&t, "same");
    let bytes = saved(&state);
    let watched = watch(&state, &config(&t), CORE, Some(last), None).unwrap();
    assert!(watched.changed.is_none() && saved(&state) == bytes, "nothing changed");
}

#[test]
fn nothing_given_back_to_a_new_core_allows() {
    let t = prepared();
    for lost in [None, Some("{")] {
        let (state, last) = next_core(&t, &format!("lost {}", lost.is_some()));
        match lost {
            Some(text) => fs::write(state.join(FILE), text).unwrap(),
            None => fs::remove_file(state.join(FILE)).unwrap(),
        }
        watch(&state, &config(&t), CORE, Some(last), None).unwrap();
        let store = ready(&state);
        assert!(store.entries.values().all(|entry| entry.allowed.is_none()), "{lost:?}");
        assert!(store.entries[&key("off")].blocked && asked(&state).is_some(), "{lost:?}");
        assert!(matches!(now(&state, &skill("on"), &version("1")), Verdict::Held(_)), "{lost:?}");
        assert_eq!(store.entries[&key("listed")].tools.as_ref().map(|tools| tools.len()), Some(2), "{lost:?}");
    }
    let (state, mut last) = next_core(&t, "other contents");
    last["entries"][key("on")]["allowed"] = digest("2").into();
    last["entries"][key("waits")]["allowed"] = digest("1").into();
    watch(&state, &config(&t), CORE, Some(last), None).unwrap();
    for (name, text) in [("on", "1"), ("on", "2"), ("waits", "1")] {
        assert_ne!(now(&state, &skill(name), &version(text)), Verdict::Allowed, "{name} {text}");
    }
}

#[test]
fn what_is_not_this_cores_own_or_damaged_or_too_big_is_ignored() {
    let t = prepared();
    let (_, last) = next_core(&t, "0");
    let with = |key: &str, value: Value| {
        let mut last = last.clone();
        last[key] = value;
        last
    };
    let rows = [
        ("nothing", Value::Null),
        ("a number", json!(5)),
        ("empty", json!({})),
        ("of another core", with("core", "core-2".into())),
        ("of another folder", with("state", "C:/other/state".into())),
        ("damaged", with("entries", json!({"a": 1}))),
        ("too big", with("more", "x".repeat(16 << 20).into())),
    ];
    for (at_row, (what, mut last)) in rows.into_iter().enumerate() {
        let (state, _) = next_core(&t, &format!("{}", at_row + 1));
        if !matches!(what, "nothing" | "a number" | "empty" | "of another folder") {
            last["state"] = place_of(&state).into();
        }
        outside(&state, |list| at(list, "off")["blocked"] = false.into());
        let bytes = saved(&state);
        watch(&state, &config(&t), CORE, Some(last), None).unwrap();
        assert!(saved(&state) == bytes && asked(&state).is_none(), "{what}");
    }

    // A core that keeps already takes none.
    let (state, mut last) = next_core(&t, "armed");
    watch(&state, &config(&t), CORE, None, None).unwrap();
    let bytes = saved(&state);
    last["entries"][key("on")]["blocked"] = true.into();
    watch(&state, &config(&t), CORE, Some(last), None).unwrap();
    assert!(saved(&state) == bytes && asked(&state).is_none());
}

#[test]
fn a_new_core_gets_the_switch_back_only_when_it_was_on() {
    for (row, (was, text, wanted, question)) in [
        (json!(true), "", ON, true),
        (json!(true), ON, ON, false),
        (json!(true), "a = [", "a = [", false),
        (json!(false), ON, ON, false),
        (json!(false), "", "", false),
        (json!(null), "", "", false),
    ]
    .into_iter()
    .enumerate()
    {
        let t = prepared();
        let config = config(&t);
        let (state, mut last) = next_core(&t, "one");
        last["on"] = was;
        fs::write(&config, text).unwrap();
        watch(&state, &config, CORE, Some(last), None).unwrap();
        assert_eq!(fs::read_to_string(&config).unwrap(), wanted, "row {row}");
        assert_eq!(asked(&state), question.then(|| (true, vec![], 0)), "row {row}");
        assert_eq!(kept::on(&state, &config), !wanted.is_empty(), "row {row}");
    }
}
