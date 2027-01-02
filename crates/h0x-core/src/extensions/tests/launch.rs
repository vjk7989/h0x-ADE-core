use super::{SPOTS, Tmp, allow_spot, spot_key, spot_pairs};
use crate::extensions::calls;
use crate::extensions::decisions::{self, Loaded, Reason, Verdict};
use crate::extensions::{Item, Kind, Looked, Names, Places, Seen, Source, digest, find, launch, look, place_of};
use crate::shim::{ANCHORED, TOO_LONG};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub(super) const NEW_ENOUGH: Option<[u32; 3]> = Some([2, 1, 358]);

/// Folders above the temporary one may hold servers of their own: those are not this test's.
fn ours(t: &Tmp, item: &Item) -> bool {
    item.place == "--mcp-config" || item.place.starts_with(&place_of(&t.0))
}

/// The first run over what is there now, as the app asks for it.
pub(super) fn first_run(t: &Tmp, places: &Places) {
    let items: Vec<_> = find(places)
        .items
        .into_iter()
        .filter(|item| ours(t, item))
        .map(|item| {
            let digest = digest::of(&item.source);
            (item, digest, None)
        })
        .collect();
    decisions::start(&t.at("state"), &items, 100).unwrap();
}

/// Allows what is on hold under `name`.
pub(super) fn allow(t: &Tmp, name: &str) {
    let Loaded::Ready(store) = decisions::load(&t.at("state")) else { panic!("no decisions") };
    let (key, entry) = store.entries.iter().find(|(_, e)| e.name == name && e.held.is_some()).unwrap();
    let digest = entry.held.as_ref().unwrap().digest.clone().unwrap();
    decisions::allow(&t.at("state"), &[(key.clone(), digest)], 150).unwrap();
}

fn seen(t: &Tmp, places: &Places) -> Seen {
    seen_within(t, places, None)
}

fn seen_within(t: &Tmp, places: &Places, limit: Option<Duration>) -> Seen {
    let mut seen = look(places, &t.at("state"), limit);
    seen.items.retain(|looked| ours(t, &looked.item));
    seen
}

pub(super) fn words(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

pub(super) fn apply(
    t: &Tmp,
    places: &Places,
    args: &mut Vec<OsString>,
    managed: bool,
    version: Option<[u32; 3]>,
) -> Result<Vec<String>, String> {
    launch::apply(args, places, &seen(t, places), Path::new("claude"), &t.at("state"), managed, || version)
}

pub(super) fn record(t: &Tmp, places: &Places, now: u64) -> Option<String> {
    launch::record(&t.at("state"), &seen(t, places), now)
}

pub(super) fn inline(word: &OsString) -> Value {
    serde_json::from_str(word.to_str().unwrap()).unwrap()
}

/// What the private settings file that `word` names holds.
fn in_file(t: &Tmp, word: &OsString) -> Value {
    let file = Path::new(word);
    assert_eq!(file.parent().unwrap(), t.at("state").join("claude-settings"), "{word:?}");
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

fn skill(t: &Tmp, name: &str) -> PathBuf {
    t.put(&format!("home/.claude/skills/{name}/SKILL.md"), "x")
}

fn plugin(t: &Tmp) {
    t.put("home/plugin/skills/tidy/SKILL.md", "x");
    let list = json!({"version": 2, "plugins": {"tidy@market": [{"installPath": t.at("home/plugin")}]}});
    t.put("home/.claude/plugins/installed_plugins.json", list.to_string());
}

fn servers(t: &Tmp, rel: &str, names: &[&str]) {
    let servers: serde_json::Map<String, Value> =
        names.iter().map(|name| ((*name).to_owned(), json!({"command": "helper"}))).collect();
    t.put(rel, json!({ "mcpServers": servers }).to_string());
}

#[test]
fn the_hold_is_on_for_true_and_for_a_config_that_cannot_be_read() {
    let t = Tmp::new();
    assert!(!launch::on(&t.at("config.toml")), "no config");
    for (text, on) in [
        ("", false),
        ("extension_hold = false\n", false),
        ("extension_hold = \"true\"\n", false),
        ("extension_hold = 1\n", false),
        ("extension_hold = true\n", true),
        ("extension_hold = true\r\nskill_scan = false\r\n", true),
        ("extension_hold = tr", true),
        ("extension_hold = false\nextension_hold = false\n", true),
    ] {
        assert_eq!(launch::on(&t.put("config.toml", text)), on, "{text:?}");
    }
    assert!(launch::on(&t.put("config.toml", b"guard = \"\xff\"\n")), "not text");
    std::fs::remove_file(t.at("config.toml")).unwrap();
    std::fs::create_dir(t.at("config.toml")).unwrap();
    assert!(launch::on(&t.at("config.toml")), "a folder");
}

#[test]
fn the_persons_arguments_say_where_else_to_look() {
    let cwd = if cfg!(windows) { PathBuf::from(r"C:\my work") } else { PathBuf::from("/my work") };
    let home = cwd.join("home");
    let args = words(&[
        "--add-dir",
        "a",
        "b c",
        "",
        "--model",
        "m",
        "--add-dir=d",
        "--add-dir",
        "--plugin-dir",
        "p.zip",
        "prompt",
        "--plugin-dir=r",
        "--plugin-dir=",
        "--add-directory",
        "no",
        "--mcp-config",
        "x.json",
        "{\"mcpServers\":{}}",
        "--",
        "--add-dir",
        "after",
    ]);
    let places = launch::places_from(&args, home.clone(), Some("conf".into()), None, cwd.clone());
    let wanted = Places {
        home: home.clone(),
        config_dir: Some(cwd.join("conf")),
        plugin_root: None,
        cwd: cwd.clone(),
        add_dirs: vec!["a".into(), "b c".into(), "d".into()],
        plugin_dirs: vec!["p.zip".into(), "r".into()],
        mcp_configs: vec!["x.json".into(), "{\"mcpServers\":{}}".into()],
    };
    assert_eq!(places, wanted);

    let full = cwd.join("elsewhere");
    let places = launch::places_from(&words(&["--plugin-dir"]), home.clone(), None, Some(full.clone()), cwd.clone());
    assert_eq!(places, Places { home, cwd, plugin_root: Some(full), ..Places::default() });
}

#[test]
fn with_nothing_on_hold_the_arguments_stay_and_no_version_is_asked() {
    let t = Tmp::new();
    skill(&t, "notes");
    plugin(&t);
    servers(&t, "home/.claude.json", &["helper"]);
    first_run(&t, &t.places());
    // Not even settings that can't be read matter.
    for list in [&["hi"][..], &[], &["--settings", "gone.json", "--", "--settings"]] {
        let mut args = words(list);
        let seen = seen(&t, &t.places());
        let version = || -> Option<[u32; 3]> { panic!("the version was asked for") };
        let said =
            launch::apply(&mut args, &t.places(), &seen, Path::new("claude"), &t.at("state"), false, version).unwrap();
        assert!(said.is_empty() && args == words(list), "{said:?} {args:?}");
    }
    assert_eq!(record(&t, &t.places(), 200), None);
}

#[test]
fn what_is_on_hold_is_switched_off_over_the_persons_own_settings() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    skill(&t, "one");
    plugin(&t);
    servers(&t, "proj/.mcp.json", &["helper"]);
    let theirs = json!({
        "model": "m",
        "skillOverrides": {"one": "on", "mine": "off"},
        "enabledPlugins": {"tidy@market": true, "other@market": true},
        "deniedMcpServers": [{"serverName": "theirs"}],
        "hooks": {"Stop": []},
    });
    let wanted = json!({
        "model": "m",
        "skillOverrides": {"one": "off", "mine": "off"},
        "enabledPlugins": {"tidy@market": false, "other@market": true},
        "deniedMcpServers": [{"serverName": "theirs"}, {"serverName": "helper"}],
        "hooks": {"Stop": []},
    });
    let mut args = words(&["--settings", &theirs.to_string(), "hi"]);
    for start in ["first", "nested"] {
        assert_eq!(apply(&t, &t.places(), &mut args, false, NEW_ENOUGH), Ok(Vec::new()), "{start}");
        assert_eq!((args.len(), &args[2]), (3, &OsString::from("hi")), "{start}");
        assert_eq!(inline(&args[1]), wanted, "{start}");
    }

    // Settings of a shape Claude would not take are no way out; the last ones count.
    let odd = json!({"skillOverrides": [], "enabledPlugins": 7, "deniedMcpServers": "x"}).to_string();
    let mut args = words(&["--settings={}", &format!("--settings={odd}"), "--", "--settings={}"]);
    apply(&t, &t.places(), &mut args, false, NEW_ENOUGH).unwrap();
    assert_eq!([&args[0], &args[2], &args[3]], ["--settings={}", "--", "--settings={}"]);
    let wanted = json!({
        "skillOverrides": {"one": "off"},
        "enabledPlugins": {"tidy@market": false},
        "deniedMcpServers": [{"serverName": "helper"}],
    });
    let given = args[1].to_str().unwrap().strip_prefix("--settings=").unwrap();
    assert_eq!(serde_json::from_str::<Value>(given).unwrap(), wanted);
}

#[test]
fn a_blocked_item_is_switched_off_like_one_on_hold() {
    let t = Tmp::new();
    skill(&t, "one");
    skill(&t, "two");
    first_run(&t, &t.places());
    let key = format!("skill|{}|one", place_of(&t.at("home/.claude/skills/one")));
    decisions::block(&t.at("state"), &key, 110).unwrap();
    let off = launch::off(&seen(&t, &t.places()));
    assert_eq!(off, Names { skills: vec!["one".into()], ..Names::default() });
}

#[test]
fn a_settings_file_of_the_person_is_copied_and_never_changed() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    skill(&t, "one");
    let text = "\u{feff}{\"model\":\"m\",\"env\":{\"TOKEN\":\"private\"}}\r\n";
    let file = t.put("proj/my settings.json", text);
    let mut args = words(&["--settings", file.to_str().unwrap(), "hi"]);
    apply(&t, &t.places(), &mut args, false, NEW_ENOUGH).unwrap();
    let wanted = json!({"model": "m", "env": {"TOKEN": "private"}, "skillOverrides": {"one": "off"}});
    assert_eq!(in_file(&t, &args[1]), wanted);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
}

#[test]
fn settings_that_cannot_take_the_hold_stop_the_start_and_say_why() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    skill(&t, "one");
    let anchored = t.put("proj/rules.json", r#"{"permissions": {"deny": ["Read(/inner/**)"]}}"#);
    let broken = t.put("proj/broken.json", "{");
    for (list, version, why) in [
        (vec!["--settings", anchored.to_str().unwrap()], NEW_ENOUGH, ANCHORED),
        (vec!["--settings", broken.to_str().unwrap()], NEW_ENOUGH, "could not be read"),
        (vec!["--settings", "gone.json"], NEW_ENOUGH, "could not be read"),
        (vec!["--settings"], NEW_ENOUGH, "could not be read"),
        (vec!["--", "--settings", "{}"], NEW_ENOUGH, "could not be read"),
        (vec!["--settings", "{}"], Some([2, 1, 128]), "older than 2.1.129"),
        (vec!["--settings", "{}"], Some([1, 9, 999]), "older than 2.1.129"),
    ] {
        let mut args = words(&list);
        let why_not = apply(&t, &t.places(), &mut args, false, version).unwrap_err();
        assert!(why_not.contains(why) && why_not.contains("not started: 1 skills"), "{list:?}: {why_not}");
        assert_eq!(why_not.lines().count(), 1);
        assert_eq!(args, words(&list));
    }
    for version in [Some([2, 1, 129]), None] {
        let mut args = words(&["--settings", "{}"]);
        apply(&t, &t.places(), &mut args, false, version).unwrap();
        assert_eq!(inline(&args[1]), json!({"skillOverrides": {"one": "off"}}), "{version:?}");
    }
}

#[test]
fn too_many_items_for_the_line_go_into_a_private_file() {
    let t = Tmp::new();
    let name = |n: usize| format!("{n}-{}", "x".repeat(60));
    let looked = |n: usize| {
        let item = Item {
            kind: Kind::Skill,
            name: name(n),
            place: "p".into(),
            project: true,
            names: Names { skills: vec![name(n)], ..Names::default() },
            source: Source::File("gone".into()),
        };
        Looked { item, digest: Err("gone".into()), verdict: Verdict::Held(Reason::New) }
    };
    let many = Seen {
        items: (0..1_000).map(looked).collect(),
        loaded: Loaded::Missing,
        notes: vec![],
        servers_unknown: false,
    };
    let (places, state) = (t.places(), t.at("state"));
    std::fs::create_dir_all(&state).unwrap();
    let mut args = words(&["--settings", "{\"model\":\"m\"}", "hi"]);
    let said = launch::apply(&mut args, &places, &many, Path::new("claude"), &state, false, || NEW_ENOUGH);
    assert_eq!(said, Ok(Vec::new()));
    let settings = in_file(&t, &args[1]);
    assert_eq!(settings["model"], "m");
    assert_eq!(settings["skillOverrides"].as_object().unwrap().len(), 1_000);
    assert_eq!(settings["skillOverrides"][name(999)], "off");

    // A rule that names a folder by where the settings are can't move into a file of ours.
    let list = ["--settings", r#"{"permissions":{"deny":["Read(/inner/**)"]}}"#];
    let mut args = words(&list);
    let said = launch::apply(&mut args, &places, &many, Path::new("claude"), &state, false, || NEW_ENOUGH);
    let said = said.unwrap_err();
    assert!(said.contains(TOO_LONG) && said.contains("1000 skills"), "{said}");
    assert_eq!(args, words(&list));
}

#[test]
fn a_server_file_that_cannot_be_read_switches_all_servers_off() {
    let t = Tmp::new();
    skill(&t, "one");
    servers(&t, "home/.claude.json", &["helper"]);
    first_run(&t, &t.places());
    t.put("proj/.mcp.json", "{\"mcpServers\": {");
    const STRICT: &str = "--strict-mcp-config";
    for (list, wanted) in [
        (&["--settings", "{}", "hi"][..], &["--settings", "{}", STRICT, "hi"][..]),
        (&["hi", "--settings", "{}"][..], &[STRICT, "hi", "--settings", "{}"][..]),
        (&["--settings={}", "--", STRICT][..], &[STRICT, "--settings={}", "--", STRICT][..]),
        (&[][..], &[STRICT][..]),
    ] {
        let mut args = words(list);
        let said = apply(&t, &t.places(), &mut args, false, NEW_ENOUGH).unwrap();
        assert_eq!(args, words(wanted));
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("MCP servers are off in this session") && said[0].contains(".mcp.json"), "{said:?}");
    }
    // Given already, or the servers come from the administrator only: nothing to add.
    for (managed, list) in [(false, &["--settings", "{}", STRICT][..]), (true, &["--settings", "{}"][..])] {
        let mut args = words(list);
        assert_eq!(apply(&t, &t.places(), &mut args, managed, NEW_ENOUGH), Ok(Vec::new()), "{list:?}");
        assert_eq!(args, words(list));
    }
}

#[test]
fn a_plugin_from_a_file_or_an_address_is_left_out_until_it_is_allowed() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    let zip = t.put("proj/tidy.zip", "one");
    t.put("proj/folder/.claude-plugin/plugin.json", r#"{"name": "kept"}"#);
    let list =
        ["--settings", "{}", "--plugin-dir", "tidy.zip", "-p", "--plugin-dir=folder", "hi", "--", "--plugin-url"];
    let places = launch::places_from(&words(&list), t.at("home"), None, None, t.at("proj"));
    let mut args = words(&list);
    let said = apply(&t, &places, &mut args, false, NEW_ENOUGH).unwrap();
    assert!(said.len() == 1 && said[0].contains("\"tidy.zip\"") && !said[0].contains("folder"), "{said:?}");
    assert_eq!(inline(&args[1])["enabledPlugins"], json!({"tidy@inline": false, "kept@inline": false}));
    assert_eq!(args[2..], words(&["-p", "--plugin-dir=folder", "hi", "--", "--plugin-url"]));

    // An address can't be looked at, so it can't be allowed either.
    let url =
        ["--settings", "{}", "--plugin-url", "https://plugins.test/a", "--plugin-url=https://plugins.test/b", "hi"];
    let mut args = words(&url);
    let said = apply(&t, &t.places(), &mut args, false, NEW_ENOUGH).unwrap();
    assert!(said.len() == 1 && said[0].contains("2 from --plugin-url"), "{said:?}");
    assert_eq!(args, words(&["--settings", "{}", "hi"]));

    record(&t, &places, 200).unwrap();
    allow(&t, "tidy@inline");
    allow(&t, "kept@inline");
    let mut args = words(&list);
    assert_eq!(apply(&t, &places, &mut args, false, NEW_ENOUGH), Ok(Vec::new()));
    assert_eq!(args, words(&list));
    std::fs::write(&zip, "two").unwrap();
    assert_eq!(apply(&t, &places, &mut args, false, NEW_ENOUGH).unwrap().len(), 1, "the file changed");
}

#[test]
fn a_newly_held_item_is_named_once() {
    let t = Tmp::new();
    let notes = skill(&t, "notes");
    first_run(&t, &t.places());
    std::fs::write(&notes, "y").unwrap();
    servers(&t, "proj/.mcp.json", &["helper"]);
    let line = record(&t, &t.places(), 200).unwrap();
    for part in ["skill \"notes\" (changed)", "MCP server \"helper\" (new)", "Settings, 0x Modes"] {
        assert!(line.contains(part), "{line}");
    }
    assert_eq!(record(&t, &t.places(), 300), None, "an unchanged second start");
    std::fs::write(&notes, "z").unwrap();
    let line = record(&t, &t.places(), 400).unwrap();
    assert!(line.contains("notes") && !line.contains("helper"), "{line}");
    // With its allowed contents again, the hold ends without a word.
    std::fs::write(&notes, "x").unwrap();
    assert_eq!(record(&t, &t.places(), 500), None);
    let Loaded::Ready(store) = decisions::load(&t.at("state")) else { panic!() };
    assert!(store.entries.values().all(|entry| entry.name != "notes" || entry.held.is_none()));
}

#[test]
fn the_line_stays_short_and_plain_whatever_the_names_are() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    let long = "0".repeat(500);
    servers(&t, "proj/.mcp.json", &["a\u{1b}[2Jb\r\nc", "b", "c", "d", "e", "f", &long]);
    let line = record(&t, &t.places(), 200).unwrap();
    assert!(!line.contains(char::is_control) && !line.contains(&"0".repeat(61)), "{line:?}");
    assert!(line.contains("and 2 more"), "{line}");
}

#[test]
fn a_list_that_is_missing_or_broken_is_said_at_every_start() {
    let t = Tmp::new();
    for (text, part) in [(None, "has not been made yet"), (Some("{"), "could not be read"), (Some(""), "could not be")]
    {
        if let Some(text) = text {
            t.put("state/extensions.json", text);
        }
        for now in [200, 300] {
            let line = record(&t, &t.places(), now).unwrap();
            assert!(line.contains(part) && line.contains("off"), "{text:?}: {line}");
        }
        let kept = std::fs::read_to_string(t.at("state/extensions.json")).ok();
        assert_eq!(kept.as_deref(), text, "nothing is written");
    }
}

#[test]
fn a_hold_that_cannot_be_saved_is_still_told_and_still_holds() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    skill(&t, "one");
    let lock = t.at("state/extensions.lock");
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    for now in [200, 300] {
        let line = record(&t, &t.places(), now).unwrap();
        assert!(line.contains("\"one\" (new)") && line.contains("could not be saved"), "{line}");
    }
    let mut args = words(&["--settings", "{}"]);
    apply(&t, &t.places(), &mut args, false, NEW_ENOUGH).unwrap();
    assert_eq!(inline(&args[1]), json!({"skillOverrides": {"one": "off"}}));
}

#[test]
fn what_is_not_read_in_time_is_off_for_this_start_only() {
    let t = Tmp::new();
    for n in 0..7 {
        skill(&t, &format!("old-{n}"));
    }
    first_run(&t, &t.places());
    let key = format!("skill|{}|old-6", place_of(&t.at("home/.claude/skills/old-6")));
    decisions::block(&t.at("state"), &key, 110).unwrap();
    let list = std::fs::read(t.at("state/extensions.json")).unwrap();
    let late = seen_within(&t, &t.places(), Some(Duration::ZERO));
    for now in [200, 300] {
        let line = launch::record(&t.at("state"), &late, now).unwrap();
        assert!(line.contains("not checked in time, so off in this session") && line.contains("\"old-0\""), "{line}");
        assert!(line.contains("and 1 more"), "the blocked one is not counted: {line}");
        assert!(!line.contains("on hold"), "{line}");
    }
    assert_eq!(launch::off(&late).skills.len(), 7);
    assert!(std::fs::read(t.at("state/extensions.json")).unwrap() == list, "nothing is recorded");

    // With time enough there is no question about them.
    assert_eq!(record(&t, &t.places(), 400), None);
    assert_eq!(launch::off(&seen(&t, &t.places())).skills, ["old-6"]);
}

#[test]
fn a_new_item_that_is_late_is_put_on_hold_when_it_is_read() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    skill(&t, "fresh");
    let late = seen_within(&t, &t.places(), Some(Duration::ZERO));
    let line = launch::record(&t.at("state"), &late, 200).unwrap();
    assert!(line.contains("not checked in time") && !line.contains("(new)"), "{line}");
    let line = record(&t, &t.places(), 300).unwrap();
    assert!(line.contains("skill \"fresh\" (new)") && !line.contains("in time"), "{line}");
}

/// Whether the huge one is late depends on the machine; the small ones never are.
#[test]
fn a_huge_item_does_not_keep_small_ones_from_being_read() {
    let t = Tmp::new();
    for n in 0..30 {
        skill(&t, &format!("small-{n}"));
    }
    first_run(&t, &t.places());
    skill(&t, "a-huge");
    let huge = t.put("home/.claude/skills/a-huge/data.bin", "");
    std::fs::File::options().write(true).open(huge).unwrap().set_len(250 << 20).unwrap();
    let seen = seen_within(&t, &t.places(), Some(Duration::from_secs(5)));
    assert_eq!(seen.items.len(), 31);
    for looked in &seen.items {
        let huge = looked.item.name == "a-huge";
        assert_eq!(looked.verdict == Verdict::Allowed, !huge, "{}", looked.item.name);
    }
}

#[test]
fn an_item_too_big_to_read_stays_allowed_until_a_size_or_date_changes() {
    let t = Tmp::new();
    first_run(&t, &t.places());
    skill(&t, "big");
    let path = t.put("home/.claude/skills/big/data.bin", "");
    let file = std::fs::File::options().write(true).open(path).unwrap();
    let dated = |seconds: u64| file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)).unwrap();
    let size = |more: u64| file.set_len((256 << 20) + more).unwrap();
    let held_then_allowed = |now: u64| {
        let line = record(&t, &t.places(), now).unwrap();
        assert!(line.contains("skill \"big\" (couldn't be checked)"), "{line}");
        allow(&t, "big");
        assert_eq!(record(&t, &t.places(), now + 1), None);
        assert_eq!(launch::off(&seen(&t, &t.places())), Names::default());
    };
    size(1);
    dated(1_000_000);
    held_then_allowed(200);
    dated(2_000_000);
    held_then_allowed(300);
    size(2);
    dated(2_000_000);
    held_then_allowed(400);
}

/// The skill names this start switches off, each once.
fn off_names(t: &Tmp, places: &Places) -> Vec<String> {
    let mut names = launch::off(&seen(t, places)).skills;
    names.sort();
    names.dedup();
    names
}

/// Switching a name off takes every skill of that name, the allowed one too.
#[test]
fn a_held_skill_switches_its_name_off_unless_an_allowed_one_comes_first() {
    for (first, later) in spot_pairs() {
        for (allowed, held, off) in [(first, later, false), (later, first, true)] {
            let t = Tmp::new();
            allow_spot(&t, allowed);
            t.put(held, "x");
            let case = format!("{allowed} allowed, {held} on hold");
            assert_eq!(off_names(&t, &t.places()), vec!["same"; usize::from(off)], "{case}");
            let mut args = words(&["--settings", "{}", "hi"]);
            apply(&t, &t.places(), &mut args, false, NEW_ENOUGH).unwrap();
            let wanted = if off { json!({"skillOverrides": {"same": "off"}}) } else { json!({}) };
            assert_eq!(inline(&args[1]), wanted, "{case}");

            // On hold and told in both cases.
            let said = record(&t, &t.places(), 200).unwrap();
            assert!(said.contains("skill \"same\" (new"), "{case}: {said}");
            assert_eq!(said.contains("your allowed one of that name is off too"), off, "{case}: {said}");
            let list = serde_json::to_value(calls::list(&t.at("state"), &t.at("config.toml"))).unwrap();
            let rows = list["held"].as_array().unwrap();
            assert_eq!(rows.len(), 1, "{case}");
            assert_eq!(rows[0]["key"], spot_key(&t, held), "{case}");
        }
    }
}

#[test]
fn an_earlier_skill_that_may_not_run_or_is_gone_hides_nothing() {
    for (first, later) in spot_pairs() {
        let t = Tmp::new();
        allow_spot(&t, first);
        t.put(later, "x");
        let off = || off_names(&t, &t.places());
        assert!(off().is_empty(), "{first} before {later}");
        decisions::block(&t.at("state"), &spot_key(&t, first), 160).unwrap();
        assert_eq!(off(), ["same"], "{first} blocked before {later}");
        decisions::undo(&t.at("state"), &spot_key(&t, first), 161).unwrap();
        assert!(off().is_empty(), "{first} no longer blocked");
        t.put(first, "changed");
        assert_eq!(off(), ["same"], "{first} changed before {later}");
        std::fs::remove_file(t.at(first)).unwrap();
        assert_eq!(off(), ["same"], "{first} gone before {later}");
        t.put(first, "x");
        assert!(off().is_empty(), "{first} as it was allowed");
    }
}

#[test]
fn a_blocked_skill_behind_an_allowed_one_leaves_the_name_on() {
    for (first, later) in spot_pairs() {
        let t = Tmp::new();
        allow_spot(&t, first);
        allow_spot(&t, later);
        decisions::block(&t.at("state"), &spot_key(&t, later), 160).unwrap();
        assert!(off_names(&t, &t.places()).is_empty(), "{first} before {later}");
        assert!(seen(&t, &t.places()).items.iter().any(|looked| looked.verdict == Verdict::Blocked));
    }
}

#[test]
fn a_held_skill_of_an_added_folder_always_switches_its_name_off() {
    for allowed in SPOTS {
        for added in ["more/.claude/skills/same/SKILL.md", "more/.claude/commands/same.md"] {
            let t = Tmp::new();
            allow_spot(&t, allowed);
            t.put(added, "x");
            let places = Places { add_dirs: vec![t.at("more")], ..t.places() };
            assert_eq!(off_names(&t, &places), ["same"], "{allowed} allowed, {added} on hold");
            assert!(off_names(&t, &t.places()).is_empty(), "without the added folder");
        }
    }
}

#[test]
fn a_relative_program_allowed_in_one_project_asks_again_in_the_next() {
    for entry in [json!({"command": "node", "args": ["run.js"]}), json!({"command": "./run.js"})] {
        let t = Tmp::new();
        first_run(&t, &t.places());
        for folder in ["proj", "next"] {
            t.put(&format!("{folder}/run.js"), "same");
        }
        t.put("home/.claude.json", json!({"mcpServers": {"tool": entry}}).to_string());
        let start = |folder: &str| {
            let places = Places { cwd: t.at(folder), ..t.places() };
            let mut args = words(&["--settings", "{}"]);
            let said = record(&t, &places, 200).unwrap_or_default();
            apply(&t, &places, &mut args, false, NEW_ENOUGH).unwrap();
            (inline(&args[1])["deniedMcpServers"] != Value::Null, said)
        };
        assert!(start("proj").0, "{entry}");
        allow(&t, "tool");
        assert_eq!(start("proj"), (false, String::new()), "{entry}");
        // The folder may hold other files that the program loads.
        let (off, said) = start("next");
        assert!(off && said.contains("MCP server \"tool\" (new"), "{entry}: {said}");
        allow(&t, "tool");
        for folder in ["next", "proj"] {
            assert_eq!(start(folder), (false, String::new()), "{entry} in {folder}");
        }
    }
}

/// Something allowed of each kind, and a new server whose look-up does not end.
fn with_a_slow_server() -> (Tmp, Seen) {
    let t = Tmp::new();
    skill(&t, "notes");
    servers(&t, "home/.claude.json", &["quick"]);
    first_run(&t, &t.places());
    let slow =
        json!({"mcpServers": {"quick": {"command": "helper"}, "slow": {"command": super::slow_command(20_000)}}});
    t.put("home/.claude.json", slow.to_string());
    let seen = seen_within(&t, &t.places(), Some(Duration::from_millis(500)));
    (t, seen)
}

#[test]
fn a_server_that_is_not_found_in_time_is_off_for_this_start_and_not_put_on_hold() {
    let (t, seen) = with_a_slow_server();
    let state = t.at("state");
    let before = std::fs::read(state.join("extensions.json")).unwrap();
    let line = launch::record(&state, &seen, 200).unwrap();
    assert!(line.contains("not checked in time") && line.contains("MCP server \"slow\""), "{line}");
    assert!(line.contains("Start Claude again") && !line.contains("on hold"), "{line}");
    assert!(std::fs::read(state.join("extensions.json")).unwrap() == before, "it was written down");
    let mut args = words(&["--settings", "{}"]);
    launch::apply(&mut args, &t.places(), &seen, Path::new("claude"), &state, false, || NEW_ENOUGH).unwrap();
    let denied = inline(&args[1])["deniedMcpServers"].clone();
    assert!(denied.as_array().unwrap().contains(&json!({"serverName": "slow"})), "{denied}");
}

#[test]
fn a_server_that_is_not_found_in_time_switches_nothing_else_off() {
    let (_t, seen) = with_a_slow_server();
    let off: Vec<&str> =
        seen.items.iter().filter(|l| l.verdict != Verdict::Allowed).map(|l| l.item.name.as_str()).collect();
    assert_eq!(off, ["slow"]);
}
