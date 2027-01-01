use super::{Tmp, link, named, names};
use crate::extensions::{Found, Item, Places, Source, place_of, skills};
use std::path::PathBuf;

fn find(places: &Places) -> Found {
    let mut found = Found::default();
    skills::find(places, &mut found);
    found
}

fn sorted(items: &[Item]) -> Vec<&str> {
    let mut names = names(items);
    names.sort_unstable();
    names
}

#[test]
fn an_empty_setup_has_no_skills_and_no_notes() {
    let t = Tmp::new();
    let none = find(&t.places());
    assert!(none.items.is_empty() && none.notes.is_empty(), "{none:?}");

    t.put("home/.claude/skills", "a file");
    t.put("home/.claude/commands", "a file");
    t.put("proj/.claude/skills/notes/README.md", "no skill here");
    t.put("proj/.claude/skills/SKILL.md", "not in a folder");
    t.put("proj/.claude/commands/readme.txt", "x");
    let none = find(&t.places());
    assert!(none.items.is_empty() && none.notes.is_empty(), "{none:?}");
}

#[test]
fn skills_are_found_up_to_the_top_of_the_repository() {
    let t = Tmp::new();
    t.put("home/.claude/skills/own/SKILL.md", "x");
    for (folder, name) in [("w", "outside"), ("w/repo", "top"), ("w/repo/a", "middle"), ("w/repo/a/b", "here")] {
        t.put(&format!("{folder}/.claude/skills/{name}/SKILL.md"), "x");
    }
    let places = Places { cwd: t.at("w/repo/a/b"), ..t.places() };
    assert_eq!(sorted(&find(&places).items), ["here", "middle", "outside", "own", "top"]);
    std::fs::create_dir(t.at("w/repo/.git")).unwrap();
    let found = find(&places);
    assert_eq!(sorted(&found.items), ["here", "middle", "own", "top"]);
    let own = named(&found.items, "own");
    assert!(!own.project && found.items.iter().filter(|i| i.project).count() == 3);
    assert_eq!(own.place, place_of(&t.at("home/.claude/skills/own")));
    assert_eq!(own.names.skills, ["own"]);
    assert!(matches!(&own.source, Source::Folder(folder) if folder.is_dir()));
}

#[test]
fn added_folders_count_as_project_and_are_looked_at_once() {
    let t = Tmp::new();
    t.put("more/.claude/skills/extra/SKILL.md", "x");
    let mut places = t.places();
    places.add_dirs = vec![PathBuf::from("../more"), t.at("more"), t.at("gone")];
    let found = find(&places);
    assert_eq!(names(&found.items), ["extra"]);
    assert!(found.items[0].project && found.notes.is_empty());
}

#[test]
fn a_config_folder_takes_the_place_of_the_one_in_home() {
    let t = Tmp::new();
    t.put("home/.claude/skills/old/SKILL.md", "x");
    t.put("conf/skills/new/SKILL.md", "x");
    t.put("conf/commands/go.md", "x");
    let places = Places { config_dir: Some(t.at("conf")), ..t.places() };
    let found = find(&places);
    assert_eq!(sorted(&found.items), ["go", "new"]);
    assert!(found.items.iter().all(|i| !i.project));
}

#[test]
fn working_in_the_home_folder_finds_personal_skills_once() {
    let t = Tmp::new();
    t.put("home/.claude/skills/own/SKILL.md", "x");
    let found = find(&Places { cwd: t.at("home"), ..t.places() });
    assert_eq!(names(&found.items), ["own"]);
    assert!(!found.items[0].project);
}

#[test]
fn command_files_are_named_after_their_folders() {
    let t = Tmp::new();
    t.put("home/.claude/commands/deploy.md", "x");
    t.put("proj/.claude/commands/git/flow/Push.MD", "x");
    let found = find(&t.places());
    assert_eq!(sorted(&found.items), ["deploy", "git:flow:Push"]);
    let push = named(&found.items, "git:flow:Push");
    assert!(push.project && matches!(&push.source, Source::File(_)));
    assert_eq!(push.names.skills, ["git:flow:Push"]);
    assert_eq!(push.place, place_of(&t.at("proj/.claude/commands/git/flow/Push.MD")));
}

#[test]
fn a_worktree_without_skills_uses_those_of_the_main_checkout() {
    let t = Tmp::new();
    t.put("main/.claude/skills/shared/SKILL.md", "x");
    t.put("main/.git/worktrees/wt/commondir", "../..\n");
    let pointer = t.at("main/.git/worktrees/wt").to_string_lossy().replace('\\', "/");
    t.put("wt/.git", format!("gitdir: {pointer}\n"));
    std::fs::create_dir_all(t.at("wt/sub")).unwrap();
    let places = Places { cwd: t.at("wt/sub"), ..t.places() };
    let found = find(&places);
    assert_eq!(names(&found.items), ["shared"]);
    assert!(found.items[0].project);

    t.put("wt/.claude/skills/own/SKILL.md", "x");
    assert_eq!(names(&find(&places).items), ["own"]);

    std::fs::remove_dir_all(t.at("wt/.claude")).unwrap();
    for pointer in ["", "gitdir:", "gitdir: ../nowhere", "something else"] {
        t.put("wt/.git", pointer);
        assert!(find(&places).items.is_empty(), "{pointer}");
    }
}

#[test]
fn a_skill_is_known_by_its_folder_and_by_its_own_name() {
    let t = Tmp::new();
    let cases: [(&str, &[&str]); 12] = [
        ("---\nname: other\n---\n", &["dir", "other"]),
        ("\u{feff}---\r\ndescription: x\r\nname: other\r\n---\r\n", &["dir", "other"]),
        ("---\nname: \"my other\"  # why\n---\n", &["dir", "my other"]),
        ("---\nname: 'other'\n---\n", &["dir", "other"]),
        ("---\nname: other # why\n---\n", &["dir", "other"]),
        ("---\nname: dir\n---\n", &["dir"]),
        ("---\nname:\n---\n", &["dir"]),
        ("---\nname: # nothing\n---\n", &["dir"]),
        ("---\n  name: inner\n---\n", &["dir"]),
        ("---\nname: no end\n", &["dir"]),
        ("name: outside\n", &["dir"]),
        ("", &["dir"]),
    ];
    for (text, want) in cases {
        t.put("proj/.claude/skills/dir/SKILL.md", text);
        assert_eq!(find(&t.places()).items[0].names.skills, want, "{text:?}");
    }
    t.put("proj/.claude/skills/dir/SKILL.md", b"\xff\xfe---\nname: other");
    assert_eq!(find(&t.places()).items[0].names.skills, ["dir"]);
}

#[test]
fn a_skill_folder_that_is_also_a_plugin_has_both_names() {
    let t = Tmp::new();
    t.put("proj/.claude/skills/one/SKILL.md", "x");
    t.put("proj/.claude/skills/one/.claude-plugin/plugin.json", r#"{"name": "tool"}"#);
    t.put("proj/.claude/skills/two/.claude-plugin/plugin.json", "{ broken");
    let found = find(&t.places());
    assert_eq!(sorted(&found.items), ["one", "two"]);
    assert_eq!(named(&found.items, "one").names.plugins, ["tool@skills-dir"]);
    assert_eq!(named(&found.items, "two").names.plugins, ["two@skills-dir"]);
}

#[test]
fn one_name_in_two_places_is_two_items() {
    let t = Tmp::new();
    t.put("home/.claude/skills/same/SKILL.md", "x");
    t.put("proj/.claude/skills/same/SKILL.md", "x");
    let found = find(&t.places());
    assert_eq!(names(&found.items), ["same", "same"]);
    assert_ne!(found.items[0].key(), found.items[1].key());
}

#[test]
fn a_linked_skill_folder_is_one_item_with_every_name() {
    let t = Tmp::new();
    t.put("shared/real/SKILL.md", "x");
    std::fs::create_dir_all(t.at("home/.claude/skills")).unwrap();
    std::fs::create_dir_all(t.at("proj/.claude/skills")).unwrap();
    if !link(&t.at("shared/real"), &t.at("home/.claude/skills/one")) {
        return;
    }
    assert!(link(&t.at("shared/real"), &t.at("proj/.claude/skills/two")));
    let found = find(&t.places());
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].names.skills, ["one", "two"]);
    assert_eq!(found.items[0].place, place_of(&t.at("shared/real")));
}

#[test]
fn skills_synced_from_the_account_are_named_in_one_note() {
    let t = Tmp::new();
    std::fs::create_dir_all(t.at("home/.claude/skills/synced")).unwrap();
    assert!(find(&t.places()).notes.is_empty());
    t.put("home/.claude/skills/synced/x/SKILL.md", "x");
    t.put("proj/.claude/skills/synced/SKILL.md", "x");
    let found = find(&t.places());
    assert_eq!(names(&found.items), ["synced"]);
    assert!(found.items[0].project);
    assert_eq!(found.notes.len(), 1);
}

#[test]
fn a_nested_skill_is_found_by_its_name() {
    let t = Tmp::new();
    t.put("proj/apps/web/.claude/skills/deploy/SKILL.md", "---\nname: ship\n---\n");
    t.put("proj/apps/api/.claude/skills/deploy/SKILL.md", "x");
    t.put("proj/apps/api/.claude/commands/db/reset.md", "x");
    t.put("proj/node_modules/p/.claude/skills/hidden/SKILL.md", "x");
    let places = t.places();
    let nested = |name: &str| skills::nested(&places, name).unwrap();
    assert_eq!(nested("deploy").len(), 2);
    assert_eq!(nested("ship")[0].place, place_of(&t.at("proj/apps/web/.claude/skills/deploy")));
    assert_eq!(nested("apps/web:deploy"), nested("ship"));
    assert_eq!(names(&nested("db:reset")), ["db:reset"]);
    assert_eq!(names(&nested("apps/api:db:reset")), ["db:reset"]);
    assert!(nested("deploy")[0].project);
    for none in ["", ":", "gone", "hidden", "..", "../proj:deploy", "apps/gone:deploy", "apps/web:../deploy", "/:x"] {
        assert!(nested(none).is_empty(), "{none}");
    }
}

#[test]
fn nested_looks_below_the_folder_only() {
    let t = Tmp::new();
    t.put("outside/.claude/skills/deploy/SKILL.md", "x");
    let whole = t.at("outside").to_string_lossy().into_owned();
    for name in ["deploy".to_owned(), "../outside:deploy".to_owned(), format!("{whole}:deploy")] {
        assert_eq!(skills::nested(&t.places(), &name), Ok(Vec::new()), "{name}");
    }
}
