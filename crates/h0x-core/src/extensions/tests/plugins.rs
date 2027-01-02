use super::{Tmp, named, names};
use crate::extensions::{Found, Places, Source, digest, place_of, plugins};
use serde_json::json;
use std::path::PathBuf;

const LIST: &str = "home/.claude/plugins/installed_plugins.json";

fn find(places: &Places) -> Found {
    let mut found = Found::default();
    plugins::find(places, &mut found);
    found
}

#[test]
fn no_plugins_no_items_and_no_notes() {
    let t = Tmp::new();
    let mut places = t.places();
    places.plugin_dirs = vec![t.at("gone")];
    for list in [None, Some(r#"{"plugins": {}}"#), Some(r#"{"plugins": {"a@m": []}}"#)] {
        if let Some(list) = list {
            t.put(LIST, list);
        }
        let none = find(&places);
        assert!(none.items.is_empty() && none.notes.is_empty(), "{none:?}");
    }
}

#[test]
fn installed_plugins_are_one_item_per_folder() {
    let t = Tmp::new();
    t.put("store/one/skills/x/SKILL.md", "x");
    t.put("store/two/hooks/hooks.json", "{}");
    let (one, two) = (t.at("store/one"), t.at("store/two"));
    let list = json!({ "version": 2, "plugins": {
        "a@m": [
            { "scope": "user", "installPath": one },
            { "scope": "project", "installPath": one, "projectPath": t.at("proj") }
        ],
        "b@m": [{ "scope": "user", "installPath": two }],
        "c@m": { "installPath": two },
        "gone@m": [{ "scope": "user", "installPath": t.at("store/gone") }],
        "other@m": [{ "scope": "local", "installPath": t.at("home"), "projectPath": t.at("elsewhere") }]
    }});
    t.put(LIST, format!("\u{feff}{list}"));
    let found = find(&t.places());
    assert!(found.notes.is_empty(), "{:?}", found.notes);
    assert_eq!(names(&found.items), ["a@m", "b@m"]);
    assert_eq!(found.items[0].names.plugins, ["a@m"]);
    assert_eq!(found.items[1].names.plugins, ["b@m", "c@m"]);
    assert_eq!(found.items[0].place, place_of(&one));
    assert!(found.items.iter().all(|i| !i.project && i.names.skills.is_empty()));
}

#[test]
fn any_file_of_a_plugin_is_part_of_its_fingerprint() {
    let t = Tmp::new();
    t.put("store/one/.claude-plugin/plugin.json", "{}");
    t.put("store/one/hooks/hooks.json", "{}");
    t.put(LIST, json!({ "plugins": { "a@m": [{ "installPath": t.at("store/one") }] } }).to_string());
    let look = || digest::of(&find(&t.places()).items[0].source).unwrap();
    let before = look();
    assert_eq!(look().value, before.value);
    t.put("store/one/hooks/hooks.json", "{ }");
    assert_eq!(digest::changed(&before.files, &look().files), ["hooks/hooks.json"]);
}

#[test]
fn an_unreadable_list_is_noted_and_the_cache_is_used() {
    let t = Tmp::new();
    t.put("home/.claude/plugins/cache/market/tool/1.0.0/skills/x/SKILL.md", "x");
    t.put("home/.claude/plugins/cache/market/notes.txt", "x");
    for list in ["", "{ broken", "[]", "{}", r#"{"plugins": []}"#, r#"{"plugins": {"a@m": [{"scope": "user"}]}}"#] {
        t.put(LIST, list);
        let found = find(&t.places());
        assert_eq!(names(&found.items), ["tool@market"], "{list}");
        assert_eq!(found.items[0].place, place_of(&t.at("home/.claude/plugins/cache/market/tool/1.0.0")));
        assert_eq!(found.notes.len(), 1, "{list}: {:?}", found.notes);
        assert!(found.notes[0].contains("installed_plugins.json"));
    }
}

#[test]
fn plugins_follow_the_config_folder_and_their_own_root() {
    let t = Tmp::new();
    for (root, name) in [("home/.claude/plugins", "home"), ("conf/plugins", "conf"), ("root", "root")] {
        t.put(&format!("{root}/synced/{name}/.claude-plugin/plugin.json"), "{}");
    }
    let mut places = t.places();
    assert_eq!(names(&find(&places).items), ["home@synced"]);
    places.config_dir = Some(t.at("conf"));
    assert_eq!(names(&find(&places).items), ["conf@synced"]);
    places.plugin_root = Some(t.at("root"));
    assert_eq!(names(&find(&places).items), ["root@synced"]);
}

#[test]
fn synced_plugins_are_found_below_account_folders() {
    let t = Tmp::new();
    let synced = "home/.claude/plugins/synced";
    t.put(&format!("{synced}/org/acc/dir/.claude-plugin/plugin.json"), r#"{"name": "real"}"#);
    t.put(&format!("{synced}/index.json"), "{}");
    let found = find(&t.places());
    assert_eq!(names(&found.items), ["real@synced"]);
    assert_eq!(found.items[0].place, place_of(&t.at(&format!("{synced}/org/acc/dir"))));
}

#[test]
fn a_given_plugin_may_be_a_folder_many_folders_or_a_zip() {
    let t = Tmp::new();
    t.put("one/.claude-plugin/plugin.json", "\u{feff}{\"name\": \"first\"}");
    t.put("many/a/.claude-plugin/plugin.json", r#"{"name": ""}"#);
    t.put("many/b/.claude-plugin/plugin.json", r#"{"name": 5}"#);
    t.put("many/plain/README.md", "x");
    t.put("bare/skills/x/SKILL.md", "x");
    t.put("server/.mcp.json", "{}");
    let zip = t.put("packed v1.zip", "PK");
    let mut places = t.places();
    places.plugin_dirs = ["one", "many", "bare", "server", "packed v1.zip"].map(|p| t.at(p)).to_vec();
    places.plugin_dirs.push(PathBuf::from("../one"));
    let found = find(&places);
    assert_eq!(
        names(&found.items),
        ["first@inline", "a@inline", "b@inline", "bare@inline", "server@inline", "packed v1@inline"]
    );
    assert!(found.notes.is_empty());
    let packed = named(&found.items, "packed v1@inline");
    assert_eq!(packed.source, Source::File(zip.clone()));
    let before = digest::of(&packed.source).unwrap().value;
    std::fs::write(zip, "PK2").unwrap();
    assert_ne!(digest::of(&packed.source).unwrap().value, before);
}
