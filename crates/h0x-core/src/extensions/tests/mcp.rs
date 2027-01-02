use super::{Tmp, link, named, names};
use crate::extensions::{Found, Item, Kind, Names, Places, Source, calls, decisions, digest, launch, mcp, place_of};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// `.mcp.json` is looked for up to the drive's top: what lies above the test's folder is left out.
fn find(t: &Tmp, places: &Places) -> Found {
    let mut found = Found::default();
    mcp::find(places, &mut found);
    answered(&mut found);
    let top = place_of(&t.0);
    found.items.retain(|item| item.place == "--mcp-config" || item.place.starts_with(&top));
    found
}

/// Waits for the look-ups, much longer than they take.
fn answered(found: &mut Found) {
    mcp::settle(&mut found.items, Instant::now() + Duration::from_secs(20));
}

fn one(name: &str, entry: &Value) -> String {
    json!({ "mcpServers": { name: entry } }).to_string()
}

/// The fingerprint of `entry` as a server of the project.
fn value(t: &Tmp, entry: &Value) -> String {
    t.put("proj/.mcp.json", one("s", entry));
    digest::of(&named(&find(t, &t.places()).items, "s").source).unwrap().value
}

fn text(path: PathBuf) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn servers_are_found_in_every_place() {
    let t = Tmp::new();
    let entry = json!({ "command": "node" });
    let config = json!({
        "mcpServers": { "user": entry },
        "projects": {
            text(t.at("proj")): { "mcpServers": { "local": entry } },
            text(t.at("elsewhere")): { "mcpServers": { "other": entry } },
            text(t.at("proj/a/b")): { "mcpServers": { "below": entry } }
        }
    });
    t.put("home/.claude.json", config.to_string());
    for (path, name) in [(".mcp.json", "above"), ("proj/.mcp.json", "parent"), ("proj/a/.mcp.json", "here")] {
        t.put(path, one(name, &entry));
    }
    t.put("given.json", one("file", &entry));
    let places = Places {
        cwd: t.at("proj/a"),
        mcp_configs: vec!["../../given.json".into(), format!("  {}", one("typed", &entry))],
        ..t.places()
    };
    let found = find(&t, &places);
    let list: Vec<(&str, bool)> = found.items.iter().map(|i| (i.name.as_str(), i.project)).collect();
    assert_eq!(
        list,
        [
            ("user", false),
            ("local", false),
            ("here", true),
            ("parent", true),
            ("above", true),
            ("file", false),
            ("typed", false)
        ]
    );
    assert!(found.items.iter().all(|i| i.kind == Kind::Mcp));
    assert!(!found.servers_unknown);
    assert_eq!(named(&found.items, "parent").place, place_of(&t.at("proj/.mcp.json")));
    assert_eq!(named(&found.items, "typed").place, "--mcp-config");
}

#[test]
fn a_server_of_one_project_is_apart_from_a_personal_one_of_the_same_name() {
    let t = Tmp::new();
    let key = text(t.at("proj"));
    let server = json!({ "mcpServers": { "db": { "command": "node", "args": ["run.js"] } } });
    let mut config = server.clone();
    config["projects"] = json!({ &key: server, "/some/where/else": server });
    t.put("home/.claude.json", config.to_string());
    t.put("proj/run.js", "1");
    let found = find(&t, &t.places());
    assert_eq!(names(&found.items), ["db", "db"]);
    let file = place_of(&t.at("home/.claude.json"));
    let cwd = place_of(&t.at("proj"));
    assert_eq!(found.items[0].place, format!("{file} from {cwd}"));
    assert_eq!(found.items[1].place, format!("{file} [{key}] from {cwd}"));
    assert_ne!(found.items[0].key(), found.items[1].key());

    // The list of all projects shows the same item as a launch in that project.
    let mut all = Found::default();
    mcp::local(&t.places(), &mut all);
    answered(&mut all);
    assert_eq!(all.items.len(), 2);
    assert!(all.items.contains(&found.items[1]));
}

#[test]
fn the_config_folder_has_its_own_file_with_servers() {
    let t = Tmp::new();
    t.put("home/.claude.json", one("old", &json!({ "command": "a" })));
    t.put("conf/.claude.json", one("new", &json!({ "command": "a" })));
    let places = Places { config_dir: Some(t.at("conf")), ..t.places() };
    assert_eq!(names(&find(&t, &places).items), ["new"]);
}

#[cfg(windows)]
#[test]
fn a_project_is_recognised_in_every_windows_spelling() {
    let t = Tmp::new();
    let path = text(t.at("proj"));
    for key in [path.replace('/', "\\"), path.replace('\\', "/"), path.to_lowercase(), format!("{path}\\")] {
        let config = json!({ "projects": { &key: { "mcpServers": { "local": { "command": "a" } } } } });
        t.put("home/.claude.json", config.to_string());
        assert_eq!(names(&find(&t, &t.places()).items), ["local"], "{key}");
    }
}

#[test]
fn missing_files_and_odd_shapes_have_no_servers() {
    let t = Tmp::new();
    assert!(find(&t, &t.places()).items.is_empty());
    for config in [
        "{}",
        "[]",
        "null",
        r#"{"mcpServers": []}"#,
        r#"{"mcpServers": null, "projects": []}"#,
        r#"{"mcpServers": {"a": 5, "b": "node", "c": null}}"#,
    ] {
        t.put("proj/.mcp.json", config);
        t.put("home/.claude.json", config);
        let none = find(&t, &t.places());
        assert!(none.items.is_empty() && !none.servers_unknown, "{config}: {none:?}");
    }
}

#[test]
fn a_file_that_cannot_be_read_makes_the_servers_unknown_and_keeps_the_others() {
    let t = Tmp::new();
    t.put("home/.claude.json", format!("\u{feff}{}", one("user", &json!({ "command": "node" }))));
    let unknown = |what: &str| {
        let found = find(&t, &t.places());
        assert!(found.servers_unknown, "{what}");
        assert!(found.notes.iter().any(|n| n.contains(".mcp.json")), "{what}: {:?}", found.notes);
        assert_eq!(names(&found.items), ["user"], "{what}");
    };
    for broken in ["", "{", "{\"mcpServers\": {}} x", "\u{feff}"] {
        t.put("proj/.mcp.json", broken);
        unknown(broken);
    }
    std::fs::File::create(t.at("proj/.mcp.json")).unwrap().set_len((32 << 20) + 1).unwrap();
    unknown("huge");
    std::fs::remove_file(t.at("proj/.mcp.json")).unwrap();
    std::fs::create_dir(t.at("proj/.mcp.json")).unwrap();
    unknown("a folder");
    std::fs::remove_dir(t.at("proj/.mcp.json")).unwrap();

    let places = Places { mcp_configs: vec!["{broken".into()], ..t.places() };
    let found = find(&t, &places);
    assert!(found.servers_unknown && found.notes.iter().any(|n| n.contains("--mcp-config")));
}

#[test]
fn a_server_is_switched_off_by_name_or_else_by_what_it_runs() {
    let t = Tmp::new();
    let config = json!({ "mcpServers": {
        "plain": { "command": "node", "args": ["a b"] },
        " pad ": { "command": "node", "args": ["a b", "c"] },
        "": { "command": "solo" },
        "web ": { "url": "https://x.example/mcp" }
    }});
    t.put("proj/.mcp.json", config.to_string());
    let found = find(&t, &t.places());
    for (name, want) in [
        ("plain", json!({ "serverName": "plain" })),
        (" pad ", json!({ "serverCommand": ["node", "a b", "c"] })),
        ("", json!({ "serverCommand": ["solo"] })),
        ("web ", json!({ "serverUrl": "https://x.example/mcp" })),
    ] {
        assert_eq!(named(&found.items, name).names.servers, [want], "{name:?}");
    }
}

#[test]
fn values_count_only_for_variables_that_load_code() {
    let t = Tmp::new();
    let with = |name: &str, v: &str| value(&t, &json!({ "command": "node", "env": { name: v } }));
    for name in [
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "NODE_OPTIONS",
        "PYTHONPATH",
        "Path",
        "NPM_CONFIG_REGISTRY",
        "npm_config_registry",
        "PIP_INDEX_URL",
        "Pip_Extra_Index_Url",
        "UV_INDEX",
        "uv_default_index",
    ] {
        assert_ne!(with(name, "one"), with(name, "two"), "{name}");
        assert_eq!(with(name, "one"), with(name, "one"), "{name}");
    }
    for name in ["API_TOKEN", "PIPELINE", "UVX", "MY_UV_INDEX", "XNPM_CONFIG_REGISTRY"] {
        assert_eq!(with(name, "one"), with(name, "two"), "{name}");
    }
    assert_ne!(with("API_TOKEN", "one"), with("API_KEY", "one"));
}

#[test]
fn the_fingerprint_follows_the_entry_but_not_its_header_values() {
    let t = Tmp::new();
    let web = |url: &str, name: &str, v: &str| value(&t, &json!({ "url": url, "headers": { name: v } }));
    assert_eq!(web("https://a.example", "X-Key", "1"), web("https://a.example", "X-Key", "2"));
    assert_ne!(web("https://a.example", "X-Key", "1"), web("https://a.example", "X-Other", "1"));
    assert_ne!(web("https://a.example", "X-Key", "1"), web("https://b.example", "X-Key", "1"));

    let entries = [
        json!({ "command": "node" }),
        json!({ "command": "deno" }),
        json!({ "command": "node", "args": ["a", "b"] }),
        json!({ "command": "node", "args": ["b", "a"] }),
        json!({ "command": "node", "args": ["a b"] }),
        json!({ "command": "node", "headersHelper": "get" }),
        json!({ "command": "node", "headersHelper": "got" }),
    ];
    let values: std::collections::BTreeSet<String> = entries.iter().map(|entry| value(&t, entry)).collect();
    assert_eq!(values.len(), entries.len());

    let typed = |text: &str| {
        let places = Places { mcp_configs: vec![text.into()], ..t.places() };
        digest::of(&named(&find(&t, &places).items, "typed").source).unwrap().value
    };
    assert_eq!(
        typed(r#"{"mcpServers": {"typed": {"command": "n", "args": [], "env": {"A": "1", "B": "2"}}}}"#),
        typed(r#"{"mcpServers":{"typed":{"env":{"B":"2","A":"1"},"args":[],"command":"n"}}}"#)
    );
}

#[test]
fn a_file_named_in_the_command_is_part_of_the_fingerprint() {
    let t = Tmp::new();
    let (run, tool, own) = ("proj/srv/run.js", "proj/my tools/run.js", "home/bin/run.js");
    let node = |arg: &str| json!({ "command": "node", "args": [arg] });
    let mut cases = vec![
        (node("srv/run.js"), run),
        (node("./srv/run.js"), run),
        (node("--require=srv/run.js"), run),
        (node("${CLAUDE_PROJECT_DIR}/srv/run.js"), run),
        (node("${CLAUDE_PROJECT_DIR:-.}/srv/run.js"), run),
        (node("${PWD}/srv/run.js"), run),
        (node(&text(t.at(run))), run),
        (node("top.js"), "proj/top.js"),
        (node("my tools/run.js"), tool),
        (json!({ "command": "node", "args": ["top.js", "srv/run.js"] }), run),
        (json!({ "command": "tool", "args": ["--script", "srv/run.js"] }), run),
        (json!({ "command": "npx", "args": ["-y", "tsx", "srv/run.js"] }), run),
        (json!({ "command": "sh", "args": ["steps.txt"] }), "proj/steps.txt"),
        (json!({ "command": "srv/run.js" }), run),
        (json!({ "command": "srv/run.js --fast" }), run),
        (json!({ "command": "node srv/run.js" }), run),
        (json!({ "command": "my tools/run.js" }), tool),
        (json!({ "command": "\"my tools/run.js\" --fast" }), tool),
        (json!({ "url": "https://x.example", "headersHelper": "srv/run.js" }), run),
        (node("~/bin/run.js"), own),
        (node("$HOME/bin/run.js"), own),
        (node("${HOME}/bin/run.js"), own),
        (node("%USERPROFILE%/bin/run.js"), own),
    ];
    if cfg!(windows) {
        cases.push((node(r"srv\run.js"), run));
        cases.push((node(r"%USERPROFILE%\bin\run.js"), own));
        cases.push((json!({ "command": r".\srv\run.js" }), run));
    }
    for (entry, file) in cases {
        t.put(file, "one");
        let before = value(&t, &entry);
        assert_eq!(value(&t, &entry), before, "{entry}");
        t.put(file, "two");
        assert_ne!(value(&t, &entry), before, "{entry}");
    }
}

#[test]
fn a_missing_script_is_noticed_when_it_appears() {
    let t = Tmp::new();
    let whole = text(t.at("later/whole.js"));
    for (arg, file) in [(whole.as_str(), "later/whole.js"), ("later.js", "proj/later.js")] {
        let entry = json!({ "command": "node", "args": [arg] });
        let before = value(&t, &entry);
        t.put(file, "x");
        assert_ne!(value(&t, &entry), before, "{arg}");
    }
}

/// Whether a change to `file` changes the fingerprint of `entry`.
fn follows(t: &Tmp, entry: &Value, file: &str) -> bool {
    t.put(file, "one");
    let before = value(t, entry);
    t.put(file, "two");
    value(t, entry) != before
}

#[test]
fn a_shell_line_is_read_word_by_word() {
    let t = Tmp::new();
    let (run, tool) = ("proj/srv/run.js", "proj/my tools/run.js");
    let whole = format!("node \"{}\"", text(t.at(run)));
    for (command, flag, line, file) in [
        ("sh", "-c", "node srv/run.js", run),
        ("bash", "-lc", "exec node srv/run.js --fast", run),
        ("sh", "-c", "npm run build && node srv/run.js", run),
        ("sh", "-c", "node 'my tools/run.js' && echo done", tool),
        ("cmd", "/c", whole.as_str(), run),
        ("cmd.exe", "/C", "\"node\" \"my tools/run.js\"", tool),
        ("pwsh", "-Command", "node srv/run.js", run),
        ("powershell", "-command", "node \"my tools/run.js\"", tool),
    ] {
        let entry = json!({ "command": command, "args": [flag, line] });
        assert!(follows(&t, &entry, file), "{entry}");
    }
    if cfg!(windows) {
        let entry = json!({ "command": "cmd", "args": ["/d", "/s", "/c", r"node srv\run.js"] });
        assert!(follows(&t, &entry, run), "{entry}");
    }
}

#[test]
fn a_script_is_found_in_the_folder_after_cd_and_before_a_semicolon() {
    let t = Tmp::new();
    let (run, tool) = ("proj/srv/run.js", "proj/my tools/run.js");
    let whole = format!("cd \"{}\" && node run.js", text(t.at("proj/my tools")));
    for (line, file) in [
        ("cd srv && node run.js", run),
        ("cd srv; node run.js;", run),
        ("cd 'my tools' && node ./run.js", tool),
        (whole.as_str(), tool),
        ("node srv/run.js;", run),
        ("echo one;node srv/run.js;echo two", run),
    ] {
        let entry = json!({ "command": "sh", "args": ["-c", line] });
        assert!(follows(&t, &entry, file), "{entry}");
    }
}

#[test]
fn a_script_is_found_after_cd_with_a_drive_switch() {
    let t = Tmp::new();
    let entry = json!({ "command": "cmd", "args": ["/c", "cd /d srv && node run.js"] });
    assert!(follows(&t, &entry, "proj/srv/run.js"));
}

#[test]
fn a_shell_line_inside_the_command_text_is_read_too() {
    let t = Tmp::new();
    for command in ["sh -c \"node srv/run.js\"", "cmd /c 'node srv/run.js'"] {
        assert!(follows(&t, &json!({ "command": command }), "proj/srv/run.js"), "{command}");
    }
}

#[test]
fn a_folder_that_a_server_runs_from_is_part_of_the_fingerprint() {
    let t = Tmp::new();
    for (command, args) in [
        ("node", vec!["srv"]),
        ("python3", vec!["-m", "srv"]),
        ("uv", vec!["--directory", "srv", "run", "server"]),
        ("uv", vec!["run", "--project=srv", "server"]),
        ("npm", vec!["--prefix", "srv", "start"]),
        ("cmd", vec!["/c", "node", "./srv"]),
        ("env", vec!["A=1", "node", "srv"]),
        ("tool", vec!["--cwd", "srv"]),
        ("tool", vec!["serve", "-C", "srv"]),
    ] {
        let entry = json!({ "command": command, "args": args });
        assert!(follows(&t, &entry, "proj/srv/lib/a.js"), "{entry}");
    }
}

#[test]
fn a_folder_with_a_space_after_a_folder_flag_is_one_word() {
    let t = Tmp::new();
    for flag in ["--directory", "-C"] {
        let entry = json!({ "command": "pnpm", "args": [flag, "my srv", "start"] });
        assert!(follows(&t, &entry, "proj/my srv/a.js"), "{entry}");
    }
}

/// The line as a server's whole `command`, and as what a shell runs.
fn both_ways(line: &str) -> [Value; 2] {
    [json!({ "command": line }), json!({ "command": "sh", "args": ["-c", line] })]
}

#[test]
fn a_file_that_a_command_line_runs_counts_whatever_its_ending() {
    let t = Tmp::new();
    let whole = format!("dash \"{}\"", text(t.at("proj/x.log")));
    let mut rows = vec![
        ("python server.txt", "server.txt"),
        ("python3.12 -u server.txt", "server.txt"),
        ("node run.dat", "run.dat"),
        ("bash setup.txt", "setup.txt"),
        ("./serve", "serve"),
        ("./my.tool --fast", "my.tool"),
        ("php8.2 x.log", "x.log"),
        ("dash x.log", "x.log"),
        ("timeout 5 bash x.log", "x.log"),
        ("env A=1 bash x.log", "x.log"),
        ("source x.log", "x.log"),
        (". ./x.log", "x.log"),
        ("bash < x.log", "x.log"),
        ("cat x.log | sh", "x.log"),
        ("cmd /c python x.log", "x.log"),
        ("ruby x.txt", "x.txt"),
        ("bash x.md", "x.md"),
        ("echo x >> x.sh; bash x.sh", "x.sh"),
        ("bash build.sh > x.log && sh x.log", "x.log"),
        ("tee x.sh | sh x.sh", "x.sh"),
        ("dash 'my notes/x.log'", "my notes/x.log"),
        ("cat \"my notes/x.log\" | bash", "my notes/x.log"),
        (whole.as_str(), "x.log"),
    ];
    if cfg!(windows) {
        rows.extend([(r"dash a\x.log", "a/x.log"), (r"DASH.EXE A\X.LOG", "a/x.log"), (r"python .\a\x.txt", "a/x.txt")]);
    }
    let mut entries: Vec<(Value, &str)> = Vec::new();
    for (line, file) in rows {
        entries.extend(both_ways(line).map(|entry| (entry, file)));
    }
    for (line, file) in
        [("cd a && bash x.log", "a/x.log"), (". ./x.log", "x.log"), ("bash <x.log", "x.log"), ("cat x.log|sh", "x.log")]
    {
        entries.push((json!({ "command": "sh", "args": ["-c", line] }), file));
        entries.push((json!({ "command": format!("sh -c \"{line}\"") }), file));
    }
    entries.extend([
        (json!({ "command": "dash", "args": ["my notes/x.log"] }), "my notes/x.log"),
        (json!({ "command": "timeout", "args": ["5", "bash", "x.log"] }), "x.log"),
        (json!({ "command": "python", "args": ["x.txt"] }), "x.txt"),
    ]);
    let missed: Vec<_> = entries.iter().filter(|(entry, file)| !follows(&t, entry, &format!("proj/{file}"))).collect();
    assert!(missed.is_empty(), "{missed:#?}");
}

#[test]
fn a_text_file_that_an_unlisted_program_plays_does_not_count() {
    let t = Tmp::new();
    for (line, file) in [("tool play x.txt", "x.txt"), ("tool play x.md", "x.md"), ("tool --file=x.txt", "x.txt")] {
        for entry in both_ways(line) {
            assert!(!follows(&t, &entry, &format!("proj/{file}")), "{entry}");
        }
    }
    // A script ending still does.
    for entry in both_ways("tool play x.sh") {
        assert!(follows(&t, &entry, "proj/x.sh"), "{entry}");
    }
}

#[test]
fn a_runner_with_a_subcommand_or_the_value_of_a_flag_first_still_runs_its_text_file() {
    let t = Tmp::new();
    let mut missed = Vec::new();
    for (line, file) in [
        ("uv run x.txt", "x.txt"),
        ("deno run x.md", "x.md"),
        ("bun run x.txt", "x.txt"),
        ("python -X dev x.txt", "x.txt"),
        ("java -cp lib x.txt", "x.txt"),
        ("bash -o pipefail x.txt", "x.txt"),
    ] {
        missed.extend(both_ways(line).into_iter().filter(|entry| !follows(&t, entry, &format!("proj/{file}"))));
    }
    assert!(missed.is_empty(), "{missed:#?}");
}

/// Whether the fingerprint differs between two contents of `file`.
fn differs(t: &Tmp, entry: &Value, file: &str, [one, two]: [&str; 2]) -> bool {
    t.put(file, one);
    let before = value(t, entry);
    t.put(file, two);
    value(t, entry) != before
}

#[test]
fn a_json_file_counts_from_the_moment_it_says_what_to_start() {
    let t = Tmp::new();
    let notes = [r#"{"notes": [1, {"text": "command"}]}"#, r#"{"notes": []}"#];
    let starts = [
        r#"{"command": "x"}"#,
        r#"{"a": [{"b": {"c": {"ARGS": []}}}]}"#,
        r#"{"preCommand": null}"#,
        r#"{"mcpServers": {}}"#,
        r#"[[{"hooks": 1}]]"#,
    ];
    for line in ["server --file notes.json", "npx server notes.json", "server --file=notes.json"] {
        for entry in both_ways(line) {
            let differs = |contents| differs(&t, &entry, "proj/notes.json", contents);
            assert!(!differs(notes), "{entry}");
            assert!(!differs(["", "[]"]), "{entry}: empty");
            // One value on each line, as memory servers write them.
            let lines = "{\"name\": \"a\"}\n{\"name\": \"b\"}\n";
            assert!(!differs(["{\"name\": \"a\"}", lines]), "{entry}: a line more");
            assert!(
                differs([lines, "{\"name\": \"a\"}\n{\"command\": \"x\"}"]),
                "{entry}: a line that starts something"
            );
            assert!(differs([lines, "{\"name\": \"a\"}\nx"]), "{entry}: a line that is no JSON");
            for text in starts {
                assert!(differs([notes[0], text]), "{entry}: {text}");
            }
            assert!(differs([r#"{"command": "x"}"#, r#"{"command": "y"}"#]), "{entry}");
            assert!(differs([notes[0], "{"]), "{entry}: not readable as JSON");
        }
    }
}

#[test]
fn a_json_file_that_is_a_config_or_is_loaded_counts_whatever_it_says() {
    let t = Tmp::new();
    for (line, file) in [
        ("server --file my-config.json", "my-config.json"),
        ("server Settings.JSON", "Settings.JSON"),
        ("server --file package.json", "package.json"),
        ("server --file manifest.json", "manifest.json"),
        ("server --config notes.json", "notes.json"),
        ("server --config=notes.json", "notes.json"),
        ("node -r ./notes.json server.js", "notes.json"),
        ("node notes.json", "notes.json"),
        ("cat notes.json | sh", "notes.json"),
    ] {
        for entry in both_ways(line) {
            assert!(differs(&t, &entry, &format!("proj/{file}"), ["[1]", "[2]"]), "{entry}");
        }
    }
}

#[test]
fn databases_and_logs_in_a_folder_a_server_runs_from_are_left_out_and_nothing_else_is() {
    let t = Tmp::new();
    for (command, args) in [("uv", ["--directory", "srv", "run", "s"]), ("tool", ["serve", "now", "-C", "srv"])] {
        let entry = json!({ "command": command, "args": args });
        for file in ["x.db", "deep/x.SQLITE3", "x.db-wal", "x.db-shm", "x.db-journal", "deep/out.log"] {
            let file = format!("proj/srv/{file}");
            assert!(!follows(&t, &entry, &file), "{entry}: {file}");
            std::fs::remove_file(t.at(&file)).unwrap();
        }
        // The last one is a folder that only has such a name.
        for file in ["a.js", "a.txt", "a.md", "a.csv", "a.json", "a.jsonl", "a.dbx", "lib.db/a.js"] {
            assert!(follows(&t, &entry, &format!("proj/srv/{file}")), "{entry}: {file}");
        }
    }
}

#[test]
fn a_file_that_a_server_only_works_on_changes_nothing() {
    let t = Tmp::new();
    for (line, file) in [
        ("npx server --db notes.db", "notes.db"),
        ("cmd /c server notes.db", "notes.db"),
        ("server --root . --db notes.db", "notes.db"),
        ("server --log x.log", "x.log"),
        ("cat x.log | grep .", "x.log"),
        ("python server.py --db notes.db", "notes.db"),
        ("env A=1 server all.csv", "all.csv"),
        ("node server.js --db notes.db > x.log", "x.log"),
        ("echo x > notes.txt", "notes.txt"),
        ("bash build.sh >> notes.txt", "notes.txt"),
        ("server --file notes.txt", "notes.txt"),
        ("npx server --memory notes.md", "notes.md"),
        ("python server.py notes.jsonl", "notes.jsonl"),
        ("server --file=notes.NDJSON", "notes.NDJSON"),
        ("server all.xlsx", "all.xlsx"),
        ("server one.docx", "one.docx"),
        ("server --out one.pdf", "one.pdf"),
    ] {
        for entry in both_ways(line) {
            assert!(!follows(&t, &entry, &format!("proj/{file}")), "{entry}");
        }
    }
}

#[test]
fn a_dot_or_a_word_like_a_runner_among_the_arguments_makes_no_data_count() {
    let t = Tmp::new();
    let mut counted = Vec::new();
    for (line, file) in [
        ("npx server . --db notes.db", "notes.db"),
        ("npx server . docs", "docs/a.txt"),
        ("server --lang python --db notes.db", "notes.db"),
    ] {
        counted.extend(both_ways(line).into_iter().filter(|entry| follows(&t, entry, &format!("proj/{file}"))));
    }
    assert!(counted.is_empty(), "{counted:#?}");
}

#[test]
fn an_odd_command_line_is_read_without_a_crash_or_a_wait() {
    let t = Tmp::new();
    let mut lines: Vec<String> =
        ["", " ", "<", "|", "||", "bash <", "bash <<", "cat x |", "x | |", "python", "env", "cd", ".", "sh -c", "'"]
            .map(str::to_owned)
            .into();
    for part in ["python a ", "| bash a ", "< a ", "cd a; ", "|", "<", "<é"] {
        lines.push(part.repeat(3_000));
    }
    for line in lines {
        for entry in both_ways(&line) {
            let began = Instant::now();
            let once = value(&t, &entry);
            let start: String = line.chars().take(20).collect();
            assert!(began.elapsed() < launch::LOOK_LIMIT, "{start}");
            assert_eq!(value(&t, &entry), once, "{start}");
        }
    }
}

#[test]
fn documents_and_databases_a_server_works_on_are_not_its_contents() {
    let t = Tmp::new();
    let docs = text(t.at("docs"));
    let base = text(t.at("docs/x.db"));
    let attached = format!("--db-path={base}");
    for (command, args) in [
        ("npx", vec!["-y", "@scope/server-filesystem@1.2.3", docs.as_str()]),
        ("npx", vec!["-y", "@scope/server-filesystem@1.2.3", "${PWD}/own", "./own", "own"]),
        ("files-server", vec![docs.as_str(), "own"]),
        ("files-server", vec!["--root", docs.as_str()]),
        ("uvx", vec!["server-sqlite==1.2.3", "--db-path", base.as_str()]),
        ("uvx", vec!["server-sqlite==1.2.3", attached.as_str()]),
        ("files-server", vec!["own/x.db", "own/x.db-wal", "own/all.csv", "own/out.log"]),
    ] {
        let _ = std::fs::remove_dir_all(t.at("docs"));
        let _ = std::fs::remove_dir_all(t.at("proj/own"));
        std::fs::create_dir(t.at("docs")).unwrap();
        std::fs::create_dir(t.at("proj/own")).unwrap();
        let entry = json!({ "command": command, "args": args });
        let before = value(&t, &entry);
        // Made by the first use, then changed by the next.
        for data in ["one", "two"] {
            for file in ["x.db", "x.db-wal", "note.MD", "all.csv", "out.log"] {
                t.put(&format!("docs/{file}"), data);
                t.put(&format!("proj/own/{file}"), data);
            }
            assert_eq!(value(&t, &entry), before, "{entry}");
        }
        let place = place_of(&t.at("proj/.mcp.json"));
        assert_eq!(named(&find(&t, &t.places()).items, "s").place, place, "{entry}");
    }
}

#[test]
fn a_documents_folder_may_come_and_go() {
    let t = Tmp::new();
    let docs = text(t.at("docs"));
    for (command, args) in [
        ("npx", vec!["-y", "@scope/server-filesystem@1.2.3", docs.as_str()]),
        ("files-server", vec!["--root", docs.as_str()]),
    ] {
        let entry = json!({ "command": command, "args": args });
        let before = value(&t, &entry);
        std::fs::create_dir(t.at("docs")).unwrap();
        assert_eq!(value(&t, &entry), before, "{entry}");
        std::fs::remove_dir(t.at("docs")).unwrap();
    }
}

#[test]
fn a_personal_server_is_the_same_in_every_project() {
    let t = Tmp::new();
    t.put("bin/run.js", "one");
    std::fs::create_dir(t.at("second")).unwrap();
    let script = text(t.at("bin/run.js"));
    t.put("home/.claude.json", one("s", &json!({ "command": "node", "args": [script] })));
    let from = |cwd: &str| {
        let item = find(&t, &Places { cwd: t.at(cwd), ..t.places() }).items.remove(0);
        (digest::of(&item.source).unwrap().value, item.place)
    };
    let before = from("proj");
    assert_eq!(before.1, place_of(&t.at("home/.claude.json")));
    assert_eq!(from("second"), before);
    t.put("bin/run.js", "two");
    assert_ne!(from("second"), before);
    assert_eq!(from("second"), from("proj"));
}

#[test]
fn two_start_folders_with_their_own_script_each_keep_their_decision() {
    let t = Tmp::new();
    t.put("proj/run.js", "one");
    t.put("proj/sub/run.js", "two");
    let args = ["run.js", "${PWD}/run.js", "${CLAUDE_PROJECT_DIR}/run.js", "${CLAUDE_PROJECT_DIR:-.}/run.js"];
    for (n, arg) in args.into_iter().enumerate() {
        t.put("proj/.mcp.json", one("s", &json!({ "command": "node", "args": [arg] })));
        let config = place_of(&t.at("proj/.mcp.json"));
        let state = t.at(&format!("state{n}"));
        let look = |cwd: &str| {
            let item = find(&t, &Places { cwd: t.at(cwd), ..t.places() }).items.remove(0);
            assert_eq!(item.place, format!("{config} from {}", place_of(&t.at(cwd))), "{arg}");
            let digest = digest::of(&item.source);
            (item, digest)
        };
        for cwd in ["proj", "proj/sub"] {
            let (item, digest) = look(cwd);
            decisions::hold(&state, &[(&item, &digest, decisions::Reason::New)], &[], 1).unwrap();
            decisions::allow(&state, &[(item.key(), digest.unwrap().value)], 2).unwrap();
        }
        for cwd in ["proj", "proj/sub", "proj"] {
            let (item, digest) = look(cwd);
            let verdict = decisions::verdict(&decisions::load(&state), &item, &digest);
            assert_eq!(verdict, decisions::Verdict::Allowed, "{arg} in {cwd}");
        }
    }
}

#[test]
fn no_value_of_a_variable_or_header_reaches_the_decisions() {
    let t = Tmp::new();
    let config = json!({ "mcpServers": {
        "run": { "command": "node", "env": { "API_TOKEN": "value-one", "NODE_OPTIONS": "value-two" } },
        "web": { "url": "https://x.example", "headers": { "Authorization": "value-three" } }
    }});
    t.put("home/.claude.json", config.to_string());
    t.put("proj/.mcp.json", config.to_string());
    let state = t.at("state");
    let items = find(&t, &t.places()).items;
    assert_eq!(items.len(), 4);
    let looked: Vec<_> = items
        .into_iter()
        .map(|item| {
            let digest = digest::of(&item.source);
            (item, digest, None)
        })
        .collect();
    decisions::start(&state, &looked, 1).unwrap();
    for (item, digest, _) in &looked {
        assert!(matches!(&item.source, Source::Text { .. }));
        decisions::stop(&state, item, digest, decisions::Reason::New, 2).unwrap();
    }
    let saved = std::fs::read_to_string(state.join(decisions::FILE)).unwrap();
    assert!(saved.contains("web") && !saved.contains("value-"), "{saved}");
}

#[test]
fn a_project_opened_through_a_link_keeps_the_decision_about_its_script() {
    let t = Tmp::new();
    std::fs::create_dir(t.at("far")).unwrap();
    if !link(&t.at("proj"), &t.at("far/linked")) {
        return;
    }
    let cases = [
        ("./server.js", "proj/server.js"),
        ("${CLAUDE_PROJECT_DIR}/server.js", "proj/server.js"),
        ("./srv/run.js", "proj/srv/run.js"),
        ("../x.js", "x.js"),
    ];
    for (n, (arg, script)) in cases.into_iter().enumerate() {
        t.put("proj/.mcp.json", one("s", &json!({ "command": "node", "args": [arg] })));
        for (first, second) in [("proj", "far/linked"), ("far/linked", "proj")] {
            t.put(script, "one");
            let state = t.at(&format!("state {n} {}", first.len()));
            let look = |cwd: &str| {
                let item = find(&t, &Places { cwd: t.at(cwd), ..t.places() }).items.remove(0);
                let digest = digest::of(&item.source);
                (item, digest)
            };
            let verdicts = || {
                [first, second, first].map(|cwd| {
                    let (item, digest) = look(cwd);
                    decisions::verdict(&decisions::load(&state), &item, &digest)
                })
            };
            let (item, digest) = look(first);
            decisions::hold(&state, &[(&item, &digest, decisions::Reason::New)], &[], 1).unwrap();
            decisions::allow(&state, &[(item.key(), digest.unwrap().value)], 2).unwrap();
            assert_eq!(verdicts(), [decisions::Verdict::Allowed; 3], "{arg}, first in {first}");
            t.put(script, "two");
            let held = decisions::Verdict::Held(decisions::Reason::Changed);
            assert_eq!(verdicts(), [held; 3], "{arg} changed, first in {first}");
        }
    }
}

// ---- Look-ups that take their time ----

/// A server whose files nobody is looking for, so the answer never comes.
fn unanswered(name: &str) -> Item {
    Item {
        kind: Kind::Mcp,
        name: name.into(),
        place: "servers.json".into(),
        project: false,
        names: Names::default(),
        source: Source::Waiting(mcp::Waiting { text: "x".into(), lookup: mcp::Lookup::default(), fixed: false }),
    }
}

#[test]
fn look_ups_without_an_answer_share_one_deadline_and_every_item_keeps_its_spot() {
    let t = Tmp::new();
    t.put("home/.claude.json", json!({"mcpServers": {"b": {"command": "x"}, "d": {"command": "x"}}}).to_string());
    let mut found = Found::default();
    mcp::find(&t.places(), &mut found);
    found.items.retain(|item| item.place.starts_with(&place_of(&t.0)));
    let mut items = found.items;
    for (at, name) in [(0, "a"), (2, "c"), (4, "e"), (5, "f"), (6, "g")] {
        items.insert(at, unanswered(name));
    }
    let limit = Duration::from_secs(1);
    let began = Instant::now();
    mcp::settle(&mut items, began + limit);
    assert!(began.elapsed() >= limit && began.elapsed() < limit * 3, "{:?}", began.elapsed());
    assert_eq!(names(&items), ["a", "b", "c", "d", "e", "f", "g"]);
    for item in &items {
        let late = digest::of(&item.source).err().is_some_and(|why| why == digest::LATE);
        assert_eq!(late, !["b", "d"].contains(&item.name.as_str()), "{}", item.name);
    }
    assert!(matches!(items[0].source, Source::Waiting(_)) && items[0].place == "servers.json");

    let began = Instant::now();
    mcp::settle(&mut items, began);
    assert!(began.elapsed() < limit, "the deadline is over");
}

#[test]
fn an_answered_look_up_has_the_fingerprint_and_place_it_always_had() {
    let t = Tmp::new();
    for folder in ["home", "home/tool", "proj", "bin"] {
        t.put(&format!("{folder}/run.js"), "1");
    }
    let real = |folder: &str| PathBuf::from(place_of(&t.at(folder))).join("run.js");
    let wanted = |entry: &Value, file: PathBuf| {
        let text = mcp::fingerprint_text(entry.as_object().unwrap());
        digest::of(&Source::Text { text, files: vec![file] }).unwrap().value
    };
    let full = text(t.at("bin/run.js"));
    let config = place_of(&t.put("home/.claude.json", "{}"));
    for (arg, file, place) in [
        ("run.js", real("proj"), format!("{config} from {}", place_of(&t.at("proj")))),
        (full.as_str(), t.at("bin/run.js"), config),
    ] {
        let entry = json!({"command": "node", "args": [arg], "env": {"A": "b"}});
        t.put("home/.claude.json", one("s", &entry));
        let item = find(&t, &t.places()).items.remove(0);
        assert_eq!((digest::of(&item.source).unwrap().value, item.place), (wanted(&entry, file), place), "{arg}");
    }

    // The start folder is the person's home here; `cwd` is the server's own.
    let config = place_of(&t.put("home/.codex/config.toml", ""));
    let from_home = format!("{config} from {}", place_of(&t.at("home")));
    for (cwd, file, place) in [
        (None, real("home"), from_home.clone()),
        (Some(text(t.at("proj"))), real("proj"), config),
        (Some("tool".to_owned()), real("home/tool"), from_home),
    ] {
        let mut entry = json!({"command": "node", "args": ["run.js"]});
        let mut toml = "[mcp_servers.s]\ncommand = \"node\"\nargs = [\"run.js\"]\n".to_owned();
        if let Some(cwd) = &cwd {
            entry["cwd"] = json!(cwd);
            toml += &format!("cwd = '{cwd}'\n");
        }
        t.put("home/.codex/config.toml", toml);
        let items = calls::find_all(&t.places()).items;
        let item = items.iter().find(|item| item.name == "s" && item.names.codex.is_some()).unwrap();
        let digest = digest::of(&item.source).unwrap().value;
        assert_eq!((digest, &item.place), (wanted(&entry, file), &place), "{cwd:?}");
    }
}

#[test]
fn a_question_that_is_still_open_is_not_asked_twice_and_an_answered_one_is_asked_anew() {
    let t = Tmp::new();
    let (home, cwd) = (t.at("home"), t.at("proj"));
    let ask = |cwd: &PathBuf, entry: &Value| mcp::Lookup::ask(&home, cwd, entry.as_object().unwrap());
    let slow = json!({"command": super::slow_command(20_000)});
    let first = ask(&cwd, &slow);
    assert_eq!(ask(&cwd, &slow), first);
    let named = json!({"command": slow["command"], "env": {"A": "b"}});
    assert_eq!(ask(&cwd, &named), first, "the answer does not depend on it");
    assert_ne!(ask(&home, &json!({"command": "x"})), first);

    let quick = json!({"command": "node", "args": ["run.js"]});
    let files = || {
        let lookup = ask(&cwd, &quick);
        let mut item = unanswered("s");
        item.source = Source::Waiting(mcp::Waiting { text: "x".into(), lookup, fixed: false });
        let mut items = vec![item];
        mcp::settle(&mut items, Instant::now() + Duration::from_secs(20));
        match items.remove(0).source {
            Source::Text { files, .. } => files.len(),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(files(), 0);
    t.put("proj/run.js", "1");
    assert_eq!(files(), 1, "the file is there now");
}
