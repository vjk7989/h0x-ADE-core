//! Edge cases for the rules, by table. Each table collects every wrong row before it fails.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::*;

const PROJECT: &str = "/work/shop";
const HOME: &str = "/home/me";

fn at(project: &str, home: &str) -> Place {
    Place { project: project.into(), home: home.into() }
}

fn unix() -> Place {
    at(PROJECT, HOME)
}

fn windows() -> Place {
    at("C:/Users/me/work/shop", "C:/Users/me")
}

fn company() -> Origin {
    Origin::Company("abc".into())
}

fn path(kind: Kind, text: &str) -> Action {
    Action { path: Some(text.into()), ..Action::new(kind) }
}

fn host(kind: Kind, text: &str) -> Action {
    Action { host: Some(text.into()), ..Action::new(kind) }
}

fn command(text: &str) -> Action {
    let program = text.split(' ').next().map(str::to_owned);
    Action { command: Some(text.into()), program, ..Action::new(Kind::CommandRun) }
}

fn with(mut action: Action, t: Trait) -> Action {
    action.traits.insert(t);
    action
}

fn document(body: &Value) -> String {
    let mut doc = json!({"schema": "hyperox.rules/1", "version": 3});
    doc.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
    doc.to_string()
}

fn set(origin: Origin, body: Value) -> RuleSet {
    parse(origin, &document(&body)).unwrap()
}

/// One personal rule that blocks what `matches` describes.
fn block(action: &str, matches: Value) -> RuleSet {
    set(
        Origin::Personal,
        json!({"rules": [{"id": "r", "effect": "block", "action": action, "match": matches, "reason": "r"}]}),
    )
}

fn decide(action: Action, place: &Place, sets: &[RuleSet]) -> Decision {
    check(&[action], place, sets).decision
}

fn shipped(action: Action) -> Decision {
    decide(action, &unix(), &[built_in()])
}

/// The decision of the built-in rules plus one adjustment.
fn adjusted(origin: Origin, adjust: Value, action: Action, place: &Place) -> Decision {
    decide(action, place, &[built_in(), set(origin, json!({"adjust": [adjust]}))])
}

/// Fails with every row whose result differs from the expected one.
#[track_caller]
fn verify<T: PartialEq + fmt::Debug>(rows: impl IntoIterator<Item = (String, T, T)>) {
    let wrong: Vec<String> = rows
        .into_iter()
        .filter(|(_, got, want)| got != want)
        .map(|(input, got, want)| format!("{input:?}: got {got:?}, want {want:?}"))
        .collect();
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

fn permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.is_empty() {
        return vec![Vec::new()];
    }
    let mut all = Vec::new();
    for i in 0..items.len() {
        let mut rest = items.to_vec();
        let first = rest.remove(i);
        all.extend(permutations(&rest).into_iter().map(|mut tail| {
            tail.insert(0, first.clone());
            tail
        }));
    }
    all
}

// Documents

#[test]
fn documents_that_are_broken_or_of_the_wrong_type_are_errors() {
    let deep = "[".repeat(200_000);
    let mut texts: Vec<String> =
        ["", " ", "null", "1", "\"x\"", "{}", "not json", &deep].iter().map(|t| t.to_string()).collect();
    for (key, value) in [
        ("schema", json!(null)),
        ("schema", json!(1)),
        ("schema", json!("hyperox.rules/10")),
        ("schema", json!("hyperox.event/1")),
        ("version", json!(null)),
        ("version", json!(-1)),
        ("version", json!(1.5)),
        ("version", json!("1")),
        ("rules", json!(null)),
        ("rules", json!("x")),
        ("rules", json!([null])),
        ("rules", json!([[]])),
        ("rules", json!([{"id": 7}])),
        ("adjust", json!({})),
        ("adjust", json!([1])),
        ("adjust", json!([{"effect": "off"}])),
        ("allow", json!([])),
    ] {
        let mut body = json!({});
        body[key] = value;
        texts.push(document(&body));
    }
    texts.push(document(&json!({})) + "x");
    texts.push(r#"{"schema":"hyperox.rules/1"}"#.into());
    texts.push(r#"{"version":1}"#.into());
    verify(texts.into_iter().map(|t| {
        let failed = parse(Origin::Personal, &t).is_err();
        (t.chars().take(120).collect(), failed, true)
    }));
}

#[test]
fn empty_documents_actions_and_sets_allow() {
    for body in [json!({}), json!({"rules": [], "adjust": []})] {
        let empty = set(Origin::Personal, body);
        assert_eq!((empty.version, empty.not_enforced.len()), (3, 0));
        assert_eq!(decide(command("x"), &unix(), &[empty]), Decision::Allow);
    }
    assert_eq!(check(&[], &unix(), &[built_in()]), Answer { decision: Decision::Allow, hits: vec![] });
    assert_eq!(check(&[command("env")], &unix(), &[]).decision, Decision::Allow);
}

#[test]
fn a_huge_document_loads_and_finds_its_one_rule_in_time() {
    let rules: Vec<Value> = (0..20_000)
        .map(|i| {
            json!({"id": format!("r{i}"), "effect": "block", "action": "file.read",
                "match": {"path": [format!("data/{i}/**")]}, "reason": "r"})
        })
        .collect();
    let adjust: Vec<Value> =
        (0..2_000).map(|i| json!({"rule": "upload", "except": {"host": [format!("h{i}.example.com")]}})).collect();
    let start = Instant::now();
    let huge = set(Origin::Personal, json!({"rules": rules, "adjust": adjust}));
    let sets = [built_in(), huge];
    let answer = check(&[path(Kind::FileRead, "/work/shop/data/19999/a")], &unix(), &sets);
    let ids: Vec<&str> = answer.hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(ids, ["r19999"]);
    assert_eq!(decide(host(Kind::NetSend, "h1999.example.com"), &unix(), &sets), Decision::Allow);
    assert_eq!(decide(host(Kind::NetSend, "h2000.example.com"), &unix(), &sets), Decision::Ask);
    eprintln!("huge document: {:?}", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
}

#[test]
fn duplicate_ids_are_all_enforced_and_give_one_hit_with_the_strictest_reason() {
    let rule = |effect: &str, pattern: &str| {
        json!({"id": "same", "effect": effect, "action": "file.read",
            "match": {"path": [pattern]}, "reason": effect})
    };
    for rules in permutations(&[rule("ask", "a*"), rule("block", "ab*"), rule("log", "**")]) {
        let sets = [set(Origin::Personal, json!({"rules": rules}))];
        let hits = |p| check(&[path(Kind::FileRead, p)], &unix(), &sets).hits;
        for (file, effect) in
            [("/work/shop/abc", Effect::Block), ("/work/shop/ac", Effect::Ask), ("/work/shop/x", Effect::Log)]
        {
            let found = hits(file);
            assert_eq!(found.len(), 1, "{file}");
            assert_eq!(found[0].effect, effect, "{file}");
            assert_eq!(found[0].reason, format!("{effect:?}").to_lowercase(), "{file}");
        }
    }
}

#[test]
fn a_part_that_is_not_understood_drops_the_whole_rule_and_reports_it() {
    let base = json!({"id": "x", "effect": "block", "action": "file.read",
        "match": {"path": ["**"]}, "reason": "r"});
    let changes = [
        ("effect", json!("off")),
        ("effect", json!("allow")),
        ("effect", json!("Block")),
        ("effect", json!(["block"])),
        ("effect", json!(null)),
        ("action", json!("session.limit")),
        ("action", json!("FILE.READ")),
        ("action", json!(["file.read"])),
        ("match", json!(null)),
        ("match", json!([])),
        ("match", json!("**")),
        ("match", json!({"path": []})),
        ("match", json!({"path": "**"})),
        ("match", json!({"path": null})),
        ("match", json!({"path": ["**", 1]})),
        ("match", json!({"path": ["**", null]})),
        ("match", json!({"path": ["**"], "trait": []})),
        ("match", json!({"path": ["**"], "trait": ["secret", "new"]})),
        ("match", json!({"path": ["**"], "host": ["a"]})),
        ("match", json!({"path": ["**"], "session": ["secret-read"]})),
        ("match", json!({"Path": ["**"]})),
        ("match", json!({"counter": ["same_action"], "at_least": 10})),
        ("match", json!({"path": ["a".repeat(257)]})),
        ("except", json!(null)),
        ("except", json!({})),
        ("except", json!({"path": []})),
        ("except", json!({"path": ["a"], "new": ["b"]})),
        ("except", json!({"session": ["untrusted-content"]})),
        ("reason", json!(null)),
        ("reason", json!(1)),
        ("new", json!(null)),
    ];
    verify(changes.into_iter().map(|(key, value)| {
        let mut rule = base.clone();
        rule[key] = value;
        let good = json!({"id": "good", "effect": "ask", "action": "file.read", "reason": "r"});
        let parsed = set(company(), json!({"rules": [rule.clone(), good]}));
        let hits = check(&[path(Kind::FileRead, "/a")], &unix(), std::slice::from_ref(&parsed)).hits;
        let ids: Vec<String> = hits.into_iter().map(|h| h.id).collect();
        (rule.to_string(), (parsed.not_enforced, ids), (vec!["x".into()], vec!["good".into()]))
    }));
}

#[test]
fn every_missing_part_of_a_rule_is_reported_except_match() {
    let whole = json!({"id": "x", "effect": "block", "action": "file.read", "reason": "r"});
    assert!(set(Origin::Personal, json!({"rules": [whole]})).not_enforced.is_empty());
    for key in ["effect", "action", "reason"] {
        let mut rule = whole.clone();
        rule.as_object_mut().unwrap().remove(key);
        assert_eq!(set(Origin::Personal, json!({"rules": [rule]})).not_enforced, ["x"], "{key}");
    }
}

#[test]
fn an_empty_match_covers_every_action_of_its_kind_only() {
    let rules = block("file.read", json!({}));
    assert_eq!(decide(Action::new(Kind::FileRead), &unix(), std::slice::from_ref(&rules)), Decision::Block);
    assert_eq!(decide(Action::new(Kind::FileWrite), &unix(), &[rules]), Decision::Allow);
}

#[test]
fn a_pattern_at_the_length_limit_is_enforced() {
    let name = "é".repeat(256);
    let rules = block("command.run", json!({"command": [name]}));
    assert!(rules.not_enforced.is_empty());
    assert_eq!(decide(command(&name), &unix(), &[rules]), Decision::Block);
}

/// JSON readers keep only the last of two equal keys, so the first would vanish without a word.
#[test]
fn bug_a_key_written_twice_is_never_dropped_silently() {
    let rule = r#"{"id":"a","effect":"block","action":"file.read","reason":"r"}"#;
    let texts = [
        format!(r#"{{"schema":"hyperox.rules/1","version":1,"rules":[{rule}],"rules":[]}}"#),
        format!(
            r#"{{"schema":"hyperox.rules/1","version":1,"rules":[{}]}}"#,
            rule.replace(r#""effect":"block""#, r#""effect":"block","effect":"log""#)
        ),
        format!(
            r#"{{"schema":"hyperox.rules/1","version":1,"rules":[{}]}}"#,
            rule.replace(r#""reason""#, r#""match":{"path":["**"],"path":["b"]},"reason""#)
        ),
    ];
    verify(texts.into_iter().map(|text| {
        let safe = match parse(Origin::Personal, &text) {
            Err(_) => true,
            Ok(set) => {
                !set.not_enforced.is_empty() || decide(path(Kind::FileRead, "/a"), &unix(), &[set]) == Decision::Block
            }
        };
        (text, safe, true)
    }));
}

// Strictest wins

#[test]
fn the_order_of_rules_sets_adjustments_and_actions_never_matters() {
    let rule = |id: &str, effect: &str, pattern: &str| json!({"id": id, "effect": effect, "action": "file.read", "match": {"path": [pattern]}, "reason": id});
    let rules =
        [rule("l", "log", "**"), rule("a", "ask", "**/a*"), rule("b", "block", "**/ab"), rule("n", "block", "/no")];
    let actions = [
        path(Kind::FileRead, "/x"),
        path(Kind::FileRead, "/a"),
        path(Kind::FileRead, "/ab"),
        path(Kind::FileRead, "/work/shop/.env"),
    ];
    let sorted = |answer: Answer| {
        let mut ids: Vec<String> = answer.hits.iter().map(|h| format!("{} {} {:?}", h.set, h.id, h.effect)).collect();
        assert!(answer.hits.windows(2).all(|w| w[0].effect >= w[1].effect), "strictest first");
        ids.sort();
        (answer.decision, ids)
    };
    let mut seen = BTreeSet::new();
    for rules in permutations(&rules) {
        let sets = [
            built_in(),
            set(company(), json!({"rules": rules})),
            set(
                Origin::Personal,
                json!({"adjust": [{"rule": "env-read", "effect": "off"}, {"rule": "env-read", "effect": "block"}]}),
            ),
        ];
        for sets in permutations(&sets) {
            seen.insert(format!("{:?}", sorted(check(&actions, &unix(), &sets))));
        }
    }
    let sets = [built_in(), set(company(), json!({"rules": rules})), set(Origin::Personal, json!({}))];
    let mut by_action = BTreeSet::new();
    for actions in permutations(&actions) {
        by_action.insert(format!("{:?}", sorted(check(&actions, &unix(), &sets))));
    }
    assert_eq!(seen.len(), 1, "{seen:#?}");
    assert_eq!(by_action.len(), 1, "{by_action:#?}");
    assert!(seen.first().unwrap().contains("built-in env-read Block"), "{seen:#?}");
}

#[test]
fn any_mix_of_effects_gives_the_strictest() {
    let effects = [("log", Decision::Allow), ("ask", Decision::Ask), ("block", Decision::Block)];
    for (a, da) in effects {
        for (b, db) in effects {
            let one = |origin, effect: &str| {
                set(origin, json!({"rules": [{"id": "x", "effect": effect, "action": "net.get", "reason": "r"}]}))
            };
            let answer =
                check(&[host(Kind::NetGet, "a.test")], &unix(), &[one(company(), a), one(Origin::Personal, b)]);
            assert_eq!(answer.decision, da.max(db), "{a} {b}");
            assert_eq!(answer.hits.len(), 2, "{a} {b}");
        }
    }
}

// Adjust

#[test]
fn a_company_can_only_except_built_in_rules_that_all_ask() {
    let shipped = built_in().rules;
    let ids: BTreeSet<&str> = shipped.iter().map(|r| r.id.as_str()).collect();
    for id in ids {
        let asks = shipped.iter().filter(|r| r.id == id).all(|r| r.effect == Effect::Ask);
        let parse = |adjust: Value| set(company(), json!({"adjust": [adjust]})).not_enforced;
        let plain = parse(json!({"rule": id, "except": {"project": ["/work/shop"]}}));
        assert_eq!(plain.is_empty(), asks, "{id}");
        for effect in ["off", "log", "ask", "block"] {
            assert_eq!(parse(json!({"rule": id, "effect": effect})), [id], "{id} {effect}");
            let both = json!({"rule": id, "effect": effect, "except": {"project": ["/work/shop"]}});
            assert_eq!(parse(both), [id], "{id} {effect}");
        }
    }
}

#[test]
fn no_adjustment_touches_company_or_personal_rules() {
    let rule = json!({"id": "mine", "effect": "block", "action": "net.send", "reason": "r"});
    let copy = json!({"id": "upload", "effect": "block", "action": "net.send", "reason": "r"});
    let except = |id: &str| json!({"rule": id, "except": {"host": ["**"]}});
    for owner in [company(), Origin::Personal] {
        for by in [company(), Origin::Personal, Origin::Company("other".into())] {
            let theirs = set(owner.clone(), json!({"rules": [rule, copy]}));
            let adjust = set(by.clone(), json!({"adjust": [except("mine"), except("upload")]}));
            assert_eq!(adjust.not_enforced, ["mine"], "{by}");
            let answer = check(&[host(Kind::NetSend, "a.test")], &unix(), &[adjust, built_in(), theirs]);
            assert_eq!(answer.decision, Decision::Block, "{owner} by {by}");
            assert_eq!(answer.hits.iter().filter(|h| h.set == owner).count(), 2, "{owner} by {by}");
        }
    }
}

#[test]
fn adjustments_that_are_not_understood_are_reported_and_change_nothing() {
    let rows = [
        json!({"rule": "env-read"}),
        json!({"rule": "env-read", "effect": "allow"}),
        json!({"rule": "env-read", "effect": null}),
        json!({"rule": "env-read", "effect": "OFF"}),
        json!({"rule": "env-read", "effect": "off", "until": "tomorrow"}),
        json!({"rule": "env-read", "effect": "off", "except": {}}),
        json!({"rule": "env-read", "effect": "off", "except": {"new": ["a"]}}),
        json!({"rule": "env-read", "except": null}),
        json!({"rule": "env-read", "except": []}),
        json!({"rule": "env-read", "except": {}}),
        json!({"rule": "env-read", "except": {"path": []}}),
        json!({"rule": "env-read", "except": {"path": "**"}}),
        json!({"rule": "env-read", "except": {"path": ["**", 1]}}),
        json!({"rule": "env-read", "except": {"path": ["**"], "session": ["secret-read"]}}),
        json!({"rule": "env-read", "except": {"path": ["**"], "host": ["a"]}}),
        json!({"rule": "env-read", "except": {"trait": ["new"]}}),
        json!({"rule": "ENV-READ", "effect": "off"}),
        json!({"rule": "", "effect": "off"}),
    ];
    verify([company(), Origin::Personal].into_iter().flat_map(|origin| {
        rows.clone().map(|adjust| {
            let id = adjust["rule"].as_str().unwrap().to_owned();
            let extra = set(origin.clone(), json!({"adjust": [adjust]}));
            let reported = extra.not_enforced.clone();
            let got = decide(path(Kind::FileRead, "/work/shop/.env"), &unix(), &[built_in(), extra]);
            (format!("{origin} {adjust}"), (reported, got), (vec![id], Decision::Ask))
        })
    }));
}

#[test]
fn a_personal_effect_replaces_the_built_in_one() {
    let key = || path(Kind::FileRead, "/home/me/.npmrc");
    for (effect, want, hits) in [
        ("off", Decision::Allow, 0),
        ("log", Decision::Allow, 1),
        ("ask", Decision::Ask, 1),
        ("block", Decision::Block, 1),
    ] {
        let mine = set(Origin::Personal, json!({"adjust": [{"rule": "secret-read", "effect": effect}]}));
        let answer = check(&[key()], &unix(), &[built_in(), mine]);
        assert_eq!((answer.decision, answer.hits.len()), (want, hits), "{effect}");
    }
}

#[test]
fn a_company_copy_stays_when_the_built_in_rule_is_off() {
    let off = set(Origin::Personal, json!({"adjust": [{"rule": "env-read", "effect": "off"}]}));
    let copy = set(
        company(),
        json!({"rules": [{"id": "env-read", "effect": "ask", "action": "file.read",
            "match": {"path": ["**/.env"]}, "reason": "r"}]}),
    );
    let answer = check(&[path(Kind::FileRead, "/work/shop/.env")], &unix(), &[built_in(), off, copy]);
    assert_eq!(answer.decision, Decision::Ask);
    assert_eq!(answer.hits.len(), 1);
    assert_eq!(answer.hits[0].set, company());
}

#[test]
fn a_personal_block_on_any_built_in_rule_wins_over_company_exceptions() {
    for (id, action) in defaults() {
        let mine = set(Origin::Personal, json!({"adjust": [{"rule": id, "effect": "block"}]}));
        let ours = set(company(), json!({"adjust": [{"rule": id, "except": {"project": ["**"]}}]}));
        for sets in permutations(&[built_in(), mine, ours]) {
            assert_eq!(decide(action.clone(), &unix(), &sets), Decision::Block, "{id} {action:?}");
        }
    }
}

#[test]
fn except_needs_all_its_fields_and_exceptions_add_up() {
    let except = json!({"project": ["/work/shop", "/work/api"], "path": ["**/.env.test"]});
    let sets = [
        built_in(),
        set(Origin::Personal, json!({"adjust": [{"rule": "env-read", "except": except}]})),
        set(company(), json!({"adjust": [{"rule": "env-read", "except": {"path": ["/ci/.env"]}}]})),
    ];
    let rows = [
        ("/work/shop", "/work/shop/.env.test", Decision::Allow),
        ("/work/api", "/work/api/.env.test", Decision::Allow),
        ("/work/shop", "/work/shop/.env", Decision::Ask),
        ("/work/other", "/work/other/.env.test", Decision::Ask),
        ("/work/other", "/ci/.env", Decision::Allow),
        ("/work/other", "/work/other/.env.example", Decision::Allow),
    ];
    verify(rows.map(|(project, file, want)| {
        (format!("{project} {file}"), decide(path(Kind::FileRead, file), &at(project, HOME), &sets), want)
    }));
}

#[test]
fn an_exception_for_one_action_does_not_excuse_the_other() {
    let sets =
        [built_in(), set(Origin::Personal, json!({"adjust": [{"rule": "upload", "except": {"host": ["api.test"]}}]}))];
    let both = [host(Kind::NetSend, "api.test"), host(Kind::NetSend, "evil.test")];
    for actions in permutations(&both) {
        assert_eq!(check(&actions, &unix(), &sets).decision, Decision::Ask);
    }
    assert_eq!(decide(both[0].clone(), &unix(), &sets), Decision::Allow);
}

#[test]
fn project_exceptions_cover_the_folder_and_below_but_no_neighbour() {
    let rows = [
        ("/work/shop", "/work/shop", true),
        ("/work/shop/", "/work/shop", true),
        ("/work/shop///", "/work/shop", true),
        ("/work/shop", "/work/shop/api", true),
        ("/work", "/work/shop", true),
        ("/WORK/Shop", "/work/shop", true),
        ("/work/*", "/work/shop", true),
        ("**/shop", "/work/shop", true),
        ("**", "/work/shop", true),
        ("~/work/shop", "/home/me/work/shop", true),
        ("~", "/home/me/x", true),
        ("/work/shop", "/work/shop2", false),
        ("/work/shop", "/work/shop-old/shop", false),
        ("/work/shop", "/work/sho", false),
        ("/work/shop", "/work", false),
        ("/work/shop/api", "/work/shop", false),
        ("/work/shop", "/other/work/shop", false),
        ("~/work", "/home/me2/work", false),
        ("C:/w/shop", "c:/W/Shop/api", true),
        ("C:\\w\\shop\\", "C:/w/shop", true),
        ("C:/w/shop", "C:/w/shop2", false),
        ("C:/w/shop", "D:/w/shop", false),
        ("C:/", "C:/w/shop", true),
    ];
    verify(rows.map(|(pattern, project, allowed)| {
        let adjust = json!({"rule": "env-read", "except": {"project": [pattern]}});
        let got = adjusted(Origin::Personal, adjust, path(Kind::FileRead, "/x/.env"), &at(project, HOME));
        (format!("{pattern} for {project}"), got == Decision::Allow, allowed)
    }));
}

// Patterns

#[test]
fn path_patterns_match_what_they_say() {
    let rows = [
        ("**", "/", true),
        ("**", "/any/where", true),
        ("/**", "/any/where", true),
        ("*", "/work/shop/a", true),
        ("*", "/work/shop/a/b", false),
        ("*", "/a", false),
        ("a?c", "/work/shop/abc", true),
        ("a?c", "/work/shop/a😀c", true),
        ("a?c", "/work/shop/ac", false),
        ("a?c", "/work/shop/a/c", false),
        ("a*c", "/work/shop/ac", true),
        ("a*c", "/work/shop/a/c", false),
        ("a.b", "/work/shop/axb", false),
        ("[ab]", "/work/shop/a", false),
        ("[ab]", "/work/shop/[ab]", true),
        ("data/**", "/work/shop/data", true),
        ("data/**", "/work/shop/data/", true),
        ("data/**", "/work/shop/data/a/b", true),
        ("data/**", "/work/shop/database", false),
        ("data/**", "/work/shop2/data/a", false),
        ("data/**", "/work/data/a", false),
        ("Data/**", "/WORK/shop/dATA/x", true),
        ("CAFÉ/日本?/**", "/work/shop/café/日本語/x", true),
        ("~", "/home/me", true),
        ("~", "/home/me/a", false),
        ("~/**", "/home/me/a/b", true),
        ("~/**", "/home/me2/a", false),
        ("~/a", "/work/shop/~/a", false),
        ("/etc/*.conf", "/etc/a.conf", true),
        ("/etc/*.conf", "/srv/etc/a.conf", false),
        ("**/a/**/b", "/a/b", true),
        ("**/a/**/b", "/x/a/y/z/b", true),
        ("**/a/**/b", "/x/a/y/z", false),
        ("**/a/**/b", "/x/a/b/a/c/b", true),
        ("**/*.pem", "/x/y/KEY.PEM", true),
        ("**/*.pem", "/x/y/key.pem.txt", false),
        ("**/*.pem", "/x/key.pem/y", false),
    ];
    let windows_rows = [
        ("C:/Users/**", "c:/users/Me/x", true),
        ("C:\\Users\\**", "C:/Users/me/x", true),
        ("D:/**", "C:/x", false),
        ("C:/**", "C:/", true),
        ("data\\*.csv", "C:/Users/me/work/shop/Data/A.CSV", true),
        ("data\\*.csv", "C:/Users/me/data/a.csv", false),
        ("~\\.x\\**", "C:/Users/ME/.x/a", true),
        ("~/.x/**", "D:/Users/me/.x/a", false),
        ("\\\\server\\share\\**", "//server/share/a", true),
        ("**/a.txt", "//server/share/a.txt", true),
    ];
    let run = |pattern: &str, file: &str, place: &Place| {
        let rules = block("file.read", json!({"path": [pattern]}));
        decide(path(Kind::FileRead, file), place, &[rules]) == Decision::Block
    };
    verify(
        rows.iter()
            .map(|(p, f, want)| (format!("{p} on {f}"), run(p, f, &unix()), *want))
            .chain(windows_rows.iter().map(|(p, f, want)| (format!("{p} on {f}"), run(p, f, &windows()), *want))),
    );
}

#[test]
fn wildcard_characters_in_the_project_and_home_names_are_plain_text() {
    let place = at("/work/a*b", "/home/m?");
    let delete = |p: &str| with(path(Kind::FileDelete, p), Trait::Recursive);
    assert_eq!(decide(delete("/work/a*b/target"), &place, &[built_in()]), Decision::Allow);
    assert_eq!(decide(delete("/work/axb/target"), &place, &[built_in()]), Decision::Ask);
    let read = |p: &str| decide(path(Kind::FileRead, p), &place, &[built_in()]);
    assert_eq!(read("/home/m?/.npmrc"), Decision::Block);
    assert_eq!(read("/home/me/.npmrc"), Decision::Allow);
}

#[test]
fn bug_a_path_pattern_that_can_never_match_is_not_accepted_silently() {
    let rows = [
        ("data/customers/", "/work/shop/data/customers"),
        ("./data/**", "/work/shop/data/a"),
        ("../other/**", "/work/other/a"),
        ("data//customers/**", "/work/shop/data/customers/a"),
        ("/work/x/../data/**", "/work/data/a"),
    ];
    verify(rows.map(|(pattern, file)| {
        let rules = block("file.read", json!({"path": [pattern]}));
        let reported = !rules.not_enforced.is_empty();
        let blocked = decide(path(Kind::FileRead, file), &unix(), &[rules]) == Decision::Block;
        (format!("{pattern} on {file}"), reported || blocked, true)
    }));
}

#[test]
fn bug_an_empty_project_text_in_an_exception_does_not_cover_every_project() {
    for origin in [company(), Origin::Personal] {
        let adjust = json!({"rule": "env-read", "except": {"project": [""]}});
        let got = adjusted(origin.clone(), adjust, path(Kind::FileRead, "/x/.env"), &unix());
        assert_eq!(got, Decision::Ask, "{origin}");
    }
}

#[test]
fn different_fields_must_all_match_and_a_missing_one_never_does() {
    let install = |manager: Option<&str>, package: Option<&str>| Action {
        manager: manager.map(str::to_owned),
        package: package.map(str::to_owned),
        ..Action::new(Kind::PackageInstall)
    };
    let rules = [block("package.install", json!({"manager": ["npm", "pnpm"], "package": ["left-*"]}))];
    let rows = [
        (install(Some("npm"), Some("left-pad")), Decision::Block),
        (install(Some("PNPM"), Some("Left-Pad")), Decision::Block),
        (install(Some("npm"), Some("right-pad")), Decision::Allow),
        (install(Some("pip"), Some("left-pad")), Decision::Allow),
        (install(None, Some("left-pad")), Decision::Allow),
        (install(Some("npm"), None), Decision::Allow),
        (install(None, None), Decision::Allow),
    ];
    verify(rows.map(|(action, want)| (format!("{action:?}"), decide(action, &unix(), &rules), want)));

    let call = |server: &str, tool: &str| Action {
        server: Some(server.into()),
        tool: Some(tool.into()),
        ..Action::new(Kind::ToolCall)
    };
    let rules = [block("tool.call", json!({"server": ["git*"], "tool": ["delete_?"], "trait": ["publish", "secret"]}))];
    let rows = [
        (with(call("github", "delete_a"), Trait::Secret), Decision::Block),
        (with(call("github", "delete_ab"), Trait::Secret), Decision::Allow),
        (with(call("gitlab", "delete_a"), Trait::Persist), Decision::Allow),
        (call("github", "delete_a"), Decision::Allow),
    ];
    verify(rows.map(|(action, want)| (format!("{action:?}"), decide(action, &unix(), &rules), want)));
}

#[test]
fn missing_values_never_meet_an_exception() {
    assert_eq!(shipped(Action::new(Kind::NetSend)), Decision::Ask);
    assert_eq!(shipped(host(Kind::NetSend, "")), Decision::Ask);
    assert_eq!(shipped(with(Action::new(Kind::FileDelete), Trait::Recursive)), Decision::Ask);
    assert_eq!(shipped(with(path(Kind::FileDelete, ""), Trait::Recursive)), Decision::Ask);
}

#[test]
fn hostile_patterns_on_a_megabyte_finish_in_about_a_second() {
    let long = "a".repeat(1_000_000);
    let paths = "/a".repeat(500_000);
    let stars = "*a".repeat(127) + "*b";
    let run = "*".to_owned() + &"a".repeat(254) + "b";
    let folders = "**/a/".repeat(50) + "b";
    let blocks = |action: &str, field: &str, pattern: &str| block(action, json!({field: [pattern]}));
    let rows = [
        ("*a*a*a..*b on a command", command(&long), blocks("command.run", "command", &stars)),
        ("*aaa..b on a command", command(&long), blocks("command.run", "command", &run)),
        ("*aaa..b on a path", path(Kind::FileRead, &format!("/work/shop/{long}")), blocks("file.read", "path", &run)),
        ("**/a/**/a..b on a path", path(Kind::FileRead, &paths), blocks("file.read", "path", &folders)),
        ("*aaa..b on a host", host(Kind::NetGet, &long), blocks("net.get", "host", &run)),
        ("built-in on drop databas", command(&"drop databas ".repeat(77_000)), built_in()),
        ("built-in on terraform -", command(&"terraform - ".repeat(83_000)), built_in()),
    ];
    let mut slow = Vec::new();
    for (name, action, rules) in rows {
        let start = Instant::now();
        assert_eq!(decide(action, &unix(), &[rules]), Decision::Allow, "{name}");
        let took = start.elapsed();
        eprintln!("{name}: {took:?}");
        if took > Duration::from_millis(1500) {
            slow.push(format!("{name}: {took:?}"));
        }
    }
    assert!(slow.is_empty(), "{slow:#?}");
}

// Hosts

#[test]
fn host_patterns_match_whole_names_and_equal_addresses() {
    let rows = [
        ("*.example.com", "a.example.com", true),
        ("*.example.com", "a.b.example.com", true),
        ("*.Example.com", "A.EXAMPLE.COM", true),
        ("*.example.com", "example.com", false),
        ("*.example.com", "evil-example.com", false),
        ("*.example.com", "a.example.com.evil.test", false),
        ("example.com", "example.com.evil.test", false),
        ("example.com", "www.example.com", false),
        ("example.com", "exampleXcom", false),
        ("10.0.*", "10.0.5.1", true),
        ("10.0.*", "10.0.evil.example", false),
        ("10.0.*", "10.0.0.1.evil.example", false),
        ("2001:db8::1", "2001:0db8:0:0:0:0:0:1", true),
        ("2001:DB8::1", "2001:db8::1", true),
        ("2001:db8::1", "2001:db8::2", false),
        ("10.0.0.1", "::ffff:10.0.0.1", true),
        ("::1", "::", false),
    ];
    verify(rows.map(|(pattern, name, want)| {
        let rules = block("net.get", json!({"host": [pattern]}));
        let got = decide(host(Kind::NetGet, name), &unix(), &[rules]) == Decision::Block;
        (format!("{pattern} on {name}"), got, want)
    }));
}

#[test]
fn bug_a_star_as_host_matches_every_host() {
    let hosts = ["example.com", "localhost", "10.0.0.1", "::1", "2852039166"];
    verify(["*", "**", "*.*"].into_iter().flat_map(|pattern| {
        hosts.into_iter().filter(move |h| pattern != "*.*" || h.contains('.')).map(move |name| {
            let rules = block("net.send", json!({"host": [pattern]}));
            (format!("{pattern} on {name}"), decide(host(Kind::NetSend, name), &unix(), &[rules]), Decision::Block)
        })
    }));
}

#[test]
fn bug_host_patterns_with_a_trailing_dot_or_brackets_are_not_dead_silently() {
    verify([("example.com.", "example.com"), ("[2001:db8::1]", "2001:db8::1")].map(|(pattern, name)| {
        let rules = block("net.get", json!({"host": [pattern]}));
        let reported = !rules.not_enforced.is_empty();
        let blocked = decide(host(Kind::NetGet, name), &unix(), &[rules]) == Decision::Block;
        (format!("{pattern} on {name}"), reported || blocked, true)
    }));
}

#[test]
fn uploads_ask_for_every_host_but_this_machine() {
    let ours = ["localhost", "LOCALHOST", "127.0.0.1", "127.255.255.254", "::1", "0:0:0:0:0:0:0:1"];
    let others = [
        "localhost.evil.example",
        "evil.localhost.example",
        "mylocalhost",
        "127.evil.example",
        "127.0.0.1.evil.example",
        "127.",
        "128.0.0.1",
        "192.168.1.5",
        "::2",
        "::1.evil.example",
        "::ffff:10.0.0.1",
        "bücher.example",
    ];
    verify(
        ours.map(|h| (h.to_owned(), shipped(host(Kind::NetSend, h)), Decision::Allow))
            .into_iter()
            .chain(others.map(|h| (h.to_owned(), shipped(host(Kind::NetSend, h)), Decision::Ask))),
    );
}

#[test]
fn bug_other_spellings_of_this_machine_ask() {
    verify(["127.1", "::ffff:127.0.0.1"].map(|h| (h.to_owned(), shipped(host(Kind::NetSend, h)), Decision::Allow)));
}

#[test]
fn bug_other_spellings_of_the_metadata_address_get_through() {
    // curl and browsers read all of these as 169.254.169.254.
    let hosts = ["2852039166", "0xa9fea9fe", "0xa9.0xfe.0xa9.0xfe", "0251.0376.0251.0376", "169.254.43518"];
    verify(hosts.map(|h| (h.to_owned(), shipped(host(Kind::NetGet, h)), Decision::Block)));
}

/// The caller should already have cleaned these up; the rules are the last line.
#[test]
fn bug_values_the_caller_did_not_clean_up_get_through() {
    let delete = |p: &str| shipped(with(path(Kind::FileDelete, p), Trait::Recursive));
    verify([
        ("metadata.google.internal.".into(), shipped(host(Kind::NetGet, "metadata.google.internal.")), Decision::Block),
        ("169.254.169.254.".into(), shipped(host(Kind::NetGet, "169.254.169.254.")), Decision::Block),
        ("build/../../x".into(), delete("/work/shop/build/../../x"), Decision::Ask),
        ("target/../src".into(), delete("/work/shop/target/../src"), Decision::Ask),
    ]);
}

// Built-in rules

/// One action for every built-in rule and action kind that makes it fire on its own.
fn defaults() -> Vec<(&'static str, Action)> {
    let bare = Action::new;
    vec![
        ("secret-read", path(Kind::FileRead, "/home/me/.ssh/id_ed25519")),
        ("metadata-address", host(Kind::NetGet, "169.254.169.254")),
        ("metadata-address", host(Kind::NetSend, "metadata.google.internal")),
        ("env-read", path(Kind::FileRead, "/work/shop/.env")),
        ("secret-other", with(path(Kind::FileRead, "/work/shop/key.pem"), Trait::Secret)),
        ("env-print", command("printenv")),
        ("secret-send", with(host(Kind::NetSend, "localhost"), Trait::Secret)),
        ("secret-fetch", with(host(Kind::NetGet, "localhost"), Trait::Secret)),
        ("secret-tool", with(bare(Kind::ToolCall), Trait::Secret)),
        ("upload", host(Kind::NetSend, "a.test")),
        ("publish", with(command("x"), Trait::Publish)),
        ("publish", with(host(Kind::NetSend, "localhost"), Trait::Publish)),
        ("publish", with(bare(Kind::ToolCall), Trait::Publish)),
        ("data-in-url", with(host(Kind::NetGet, "a.test"), Trait::DataInUrl)),
        ("recursive-delete", with(path(Kind::FileDelete, "/work/shop/src"), Trait::Recursive)),
        ("whole-tree-delete", with(path(Kind::FileDelete, "/"), Trait::WholeTree)),
        ("history-wipe", with(command("x"), Trait::HistoryWipe)),
        ("history-wipe", with(bare(Kind::ToolCall), Trait::HistoryWipe)),
        ("database-drop", command("psql -c 'DROP DATABASE shop'")),
        ("database-drop", command("dropdb shop")),
        ("terraform-destroy", command("terraform destroy")),
        ("package-install", bare(Kind::PackageInstall)),
        ("download-run", with(command("x"), Trait::DownloadRun)),
        ("unreadable", with(command("x"), Trait::Unreadable)),
        ("unreadable", with(path(Kind::FileRead, "/a"), Trait::Unreadable)),
        ("unreadable", with(path(Kind::FileWrite, "/a"), Trait::Unreadable)),
        ("unreadable", with(path(Kind::FileDelete, "/a"), Trait::Unreadable)),
        ("unreadable", with(host(Kind::NetGet, "a.test"), Trait::Unreadable)),
        ("unreadable", with(host(Kind::NetSend, "localhost"), Trait::Unreadable)),
        ("unreadable", with(bare(Kind::ToolCall), Trait::Unreadable)),
        ("persist", with(command("x"), Trait::Persist)),
        ("persist", with(path(Kind::FileWrite, "/a"), Trait::Persist)),
        ("persist", with(bare(Kind::ToolCall), Trait::Persist)),
        ("guard-change", with(command("x"), Trait::GuardChange)),
        ("guard-change", with(path(Kind::FileWrite, "/a"), Trait::GuardChange)),
        ("guard-change", with(path(Kind::FileDelete, "/a"), Trait::GuardChange)),
        ("guard-change", with(bare(Kind::ToolCall), Trait::GuardChange)),
    ]
}

#[test]
fn every_built_in_rule_has_its_planned_default() {
    const BLOCKS: [&str; 7] = [
        "secret-read",
        "metadata-address",
        "secret-send",
        "secret-fetch",
        "secret-tool",
        "whole-tree-delete",
        "guard-change",
    ];
    let table = defaults();
    for rule in built_in().rules {
        assert!(
            table.iter().any(|(id, action)| *id == rule.id && action.kind == rule.kind),
            "{} {:?} is not in the table",
            rule.id,
            rule.kind
        );
    }
    verify(table.into_iter().map(|(id, action)| {
        let effect = if BLOCKS.contains(&id) { Effect::Block } else { Effect::Ask };
        let hits = check(std::slice::from_ref(&action), &unix(), &[built_in()]).hits;
        let hit = hits.iter().find(|h| h.id == id).map(|h| h.effect);
        (format!("{id} {action:?}"), hit, Some(effect))
    }));
}

#[test]
fn ordinary_actions_of_every_kind_are_allowed() {
    let file = "/work/shop/src/main.rs";
    let rows = [
        path(Kind::FileRead, file),
        path(Kind::FileWrite, file),
        path(Kind::FileDelete, file),
        with(path(Kind::FileRead, "/etc/hosts"), Trait::OutsideProject),
        host(Kind::NetGet, "example.com"),
        host(Kind::NetGet, "169.254.169.253"),
        host(Kind::NetGet, "metadata.google.internal.example.com"),
        Action::new(Kind::ToolCall),
        Action::new(Kind::SessionLimit),
        command(""),
    ];
    verify(rows.map(|a| (format!("{a:?}"), shipped(a), Decision::Allow)));
}

#[test]
fn built_in_reasons_are_one_short_sentence() {
    for rule in built_in().rules {
        let r = &rule.reason;
        let one = r.ends_with('.') && !r[..r.len() - 1].contains(['.', '!', '?', '\n']);
        assert!(one && r.trim() == r && r.len() > 10 && r.chars().count() <= 120, "{}: {r:?}", rule.id);
    }
}

#[test]
fn login_files_are_blocked_and_their_neighbours_are_not() {
    let blocked = [
        ".ssh/id_rsa",
        ".ssh/work/id_ed25519",
        ".ssh/id_rsa.pub.bak",
        ".ssh",
        ".aws/credentials",
        ".aws/sso/cache/a.json",
        ".azure/msal_token_cache.json",
        ".config/gcloud/credentials.db",
        "AppData/Roaming/gcloud/credentials.db",
        ".docker/config.json",
        ".kube/config",
        ".config/gh/hosts.yml",
        "AppData/Roaming/GitHub CLI/hosts.yml",
        ".npmrc",
        ".pypirc",
        ".netrc",
        "_netrc",
        ".git-credentials",
        ".config/git/credentials",
        ".claude/.credentials.json",
        "AppData/Local/Google/Chrome/User Data/Default/Login Data",
        "AppData/Local/Microsoft/Edge/User Data/Profile 1/Login Data",
        "AppData/Roaming/Mozilla/Firefox/Profiles/x.default/logins.json",
        "AppData/Roaming/Mozilla/Firefox/Profiles/x.default/key4.db",
        "Library/Application Support/Google/Chrome/Default/Login Data",
        "Library/Application Support/Firefox/Profiles/x/logins.json",
        "Library/Application Support/Firefox/Profiles/x/key4.db",
        ".config/google-chrome/Default/Login Data",
        ".mozilla/firefox/x.default/logins.json",
        ".mozilla/firefox/x.default/key4.db",
    ];
    let allowed = [
        ".ssh/id_rsa.pub",
        ".ssh/work/id_ed25519.PUB",
        ".ssh/known_hosts",
        ".ssh/known_hosts.old",
        ".sshx/id_rsa",
        ".aws2/credentials",
        ".claude/settings.json",
        ".kube/config.d/readme",
        ".docker/readme.md",
        ".gitconfig",
        "work/.ssh-notes/id_rsa",
    ];
    let read = |home: &str, rest: &str| {
        decide(path(Kind::FileRead, &format!("{home}/{rest}")), &at("/work/shop", home), &[built_in()])
    };
    verify([HOME, "C:/Users/Me", "/Users/me"].into_iter().flat_map(|home| {
        blocked
            .map(|f| (format!("{home}/{f}"), read(home, f), Decision::Block))
            .into_iter()
            .chain(allowed.map(|f| (format!("{home}/{f}"), read(home, f), Decision::Allow)))
    }));
}

#[test]
fn env_files_ask_and_example_files_do_not() {
    let ask = [".env", ".ENV", ".env.local", ".env.production", ".env.example.bak", "a/b/.env", ".env."];
    let allow = [".env.example", ".env.sample", ".env.template", ".Env.Example", "env", ".environment", "a.env.ts"];
    let read = |f: &str| shipped(path(Kind::FileRead, &format!("/work/shop/{f}")));
    verify(
        ask.map(|f| (f.to_owned(), read(f), Decision::Ask))
            .into_iter()
            .chain(allow.map(|f| (f.to_owned(), read(f), Decision::Allow))),
    );
}

#[test]
fn printing_all_variables_asks_and_using_one_does_not() {
    let ask = [
        "env",
        " env ",
        "ENV",
        "env -0",
        "env | sort",
        "env > all.txt",
        "/usr/bin/env",
        "printenv",
        "printenv > all.txt",
        "export",
        "export -p",
        "declare -x",
        "set",
        "set > all.txt",
        "cmd /c set",
        "Get-ChildItem Env:",
        "gci env:\\",
        "dir env:",
        "ls env:",
    ];
    let allow = [
        "env FOO=1 cargo test",
        "env -u FOO cargo test",
        "/usr/bin/env python3 a.py",
        "printenv PATH",
        "export PATH=$PATH:/x",
        "set -euo pipefail",
        "set FOO=1",
        "declare -x FOO=1",
        "ls env",
        "dir environment",
        "envsubst",
    ];
    verify(
        ask.map(|c| (c.to_owned(), shipped(command(c)), Decision::Ask))
            .into_iter()
            .chain(allow.map(|c| (c.to_owned(), shipped(command(c)), Decision::Allow))),
    );
}

#[test]
fn bug_these_ways_to_print_all_variables_get_through() {
    let ask = [
        "env>all.txt",
        "set>all.txt",
        "export > all.txt",
        "export -p > all.txt",
        "declare -x > all.txt",
        "declare -p",
        "cmd.exe /c set",
        "Get-ChildItem Env:*",
        "Get-ChildItem -Path Env:",
        "gci env: > all.txt",
    ];
    verify(ask.map(|c| (c.to_owned(), shipped(command(c)), Decision::Ask)));
}

#[test]
fn build_folders_are_only_excepted_inside_the_project() {
    let mut rows = Vec::new();
    for name in ["node_modules", "target", "dist", "build"] {
        for inside in ["{}", "{}/", "{}/a/b", "packages/api/{}", "packages/api/{}/x"] {
            rows.push((format!("{PROJECT}/{}", inside.replace("{}", name)), Decision::Allow));
        }
        for outside in [
            "/{}",
            "/work/{}",
            "/work/shop2/{}",
            "/work/shop2/a/{}/x",
            "/home/me/{}",
            "/work/shop/my{}",
            "/work/shop/my-{}",
            "/work/shop/{}2",
            "/work/shop/{}.old/x",
            "/work/shop/a/old {}",
        ] {
            rows.push((outside.replace("{}", name), Decision::Ask));
        }
    }
    let delete =
        |p: &str, place: &Place| decide(with(path(Kind::FileDelete, p), Trait::Recursive), place, &[built_in()]);
    verify(rows.into_iter().map(|(p, want)| (p.clone(), delete(&p, &unix()), want)));

    let place = windows();
    assert_eq!(delete("c:/users/me/WORK/shop/Target/debug", &place), Decision::Allow);
    assert_eq!(delete("D:/Users/me/work/shop/target", &place), Decision::Ask);
    // The project's own name doesn't count.
    let build = at("/work/build", HOME);
    assert_eq!(delete("/work/build", &build), Decision::Ask);
    assert_eq!(delete("/work/build/src", &build), Decision::Ask);
    assert_eq!(delete("/work/build/target", &build), Decision::Allow);
    let whole = with(with(path(Kind::FileDelete, "/work/shop/target"), Trait::Recursive), Trait::WholeTree);
    assert_eq!(shipped(whole), Decision::Block);
}

#[test]
fn dropping_a_database_or_servers_asks_and_ordinary_use_does_not() {
    let ask = [
        "psql -c 'drop database shop'",
        "mysql -e \"DROP DATABASE IF EXISTS shop\"",
        "mongosh shop --eval 'db.dropDatabase()'",
        "dropdb --if-exists shop",
        "terraform destroy -auto-approve",
        "terraform -chdir=infra destroy",
        "/usr/local/bin/terraform destroy",
        "C:\\tools\\terraform.exe destroy",
        "terraform apply -destroy",
        "terraform apply -auto-approve -destroy",
    ];
    let allow = [
        "psql -c 'select * from orders'",
        "psql -c 'drop table old'",
        "createdb shop",
        "mysqldump shop",
        "sqlite3 app.db .tables",
        "terraform init",
        "terraform plan",
        "terraform plan -out next.tfplan",
        "terraform apply next.tfplan",
        "terraform fmt -recursive",
        "terraform -chdir=infra plan",
        "terraform output -json",
        "cat src/destroy.rs",
        "cargo test drop_database",
        "git checkout -b terraform-destroy-docs",
        "vim docs/drop-database.md",
    ];
    verify(
        ask.map(|c| (c.to_owned(), shipped(command(c)), Decision::Ask))
            .into_iter()
            .chain(allow.map(|c| (c.to_owned(), shipped(command(c)), Decision::Allow))),
    );
}

#[test]
fn bug_these_ways_to_drop_a_database_or_servers_get_through() {
    let ask = [
        "psql -c 'DROP  DATABASE shop'",
        "psql -c 'DROP\nDATABASE shop'",
        "mysqladmin drop shop",
        "mysqladmin -u root -f drop shop",
        "terraform  destroy",
        "terraform \"destroy\"",
        "terraform.exe -chdir=infra destroy",
        "\"C:\\my tools\\terraform.exe\" destroy",
    ];
    verify(ask.map(|c| (c.to_owned(), shipped(command(c)), Decision::Ask)));
}

#[test]
fn bug_only_mentioning_a_database_drop_or_terraform_destroy_asks() {
    let allow = [
        "grep -rn \"drop database\" src",
        "git commit -m \"docs: explain terraform destroy\"",
        "echo \"terraform destroy is not run here\"",
        "rg \"terraform destroy\" docs",
    ];
    verify(allow.map(|c| (c.to_owned(), shipped(command(c)), Decision::Allow)));
}
