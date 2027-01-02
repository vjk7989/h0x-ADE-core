use super::{Tmp, link};
use crate::extensions::Source;
use crate::extensions::digest::{Digest, LATE, changed, of, of_until};
use std::fs::{self, File};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

const LIMIT: u64 = 256 << 20;

fn folder(path: &Path) -> Digest {
    of(&Source::Folder(path.to_path_buf())).unwrap()
}

/// `Digest` has no `Debug`, so `unwrap_err` can't be used.
fn error(source: &Source) -> String {
    of(source).err().expect("an error")
}

#[test]
fn the_same_contents_have_the_same_value_in_any_folder_and_order() {
    let t = Tmp::new();
    for name in ["SKILL.md", "a b/é.txt", "データ/x.py"] {
        t.put(&format!("one/{name}"), name);
    }
    for name in ["データ/x.py", "a b/é.txt", "SKILL.md"] {
        t.put(&format!("two/{name}"), name);
    }
    let (one, two) = (folder(&t.at("one")), folder(&t.at("two")));
    assert_eq!(one.value, two.value);
    assert_eq!(one.files, two.files);
    assert_eq!(one.value.len(), 64);
    let names: Vec<&str> = one.files.keys().map(String::as_str).collect();
    assert_eq!(names, ["SKILL.md", "a b", "a b/é.txt", "データ", "データ/x.py"]);
}

#[test]
fn every_change_gives_another_value_and_is_named() {
    let t = Tmp::new();
    let start = || {
        let _ = fs::remove_dir_all(t.at("s"));
        t.put("s/SKILL.md", "one");
        t.put("s/lib/run.sh", "two");
        t.put("s/lib/empty", "");
    };
    start();
    let before = folder(&t.at("s"));
    assert_eq!(changed(&before.files, &before.files), Vec::<String>::new());

    let rename = |from: &str, to: &str| fs::rename(t.at(from), t.at(to)).unwrap();
    type Change<'a> = (&'a str, &'a dyn Fn(), &'a [&'a str]);
    let changes: [Change; 8] = [
        ("same length", &|| drop(t.put("s/SKILL.md", "ONE")), &["SKILL.md"]),
        ("emptied", &|| drop(t.put("s/lib/run.sh", "")), &["lib/run.sh"]),
        ("added", &|| drop(t.put("s/new.txt", "")), &["new.txt"]),
        ("added folder", &|| fs::create_dir(t.at("s/dir")).unwrap(), &["dir"]),
        ("removed", &|| fs::remove_file(t.at("s/lib/empty")).unwrap(), &["lib/empty"]),
        ("renamed", &|| rename("s/lib/run.sh", "s/lib/ran.sh"), &["lib/ran.sh", "lib/run.sh"]),
        ("moved up", &|| rename("s/lib/run.sh", "s/run.sh"), &["lib/run.sh", "run.sh"]),
        (
            "folder in place of a file",
            &|| {
                fs::remove_file(t.at("s/lib/empty")).unwrap();
                fs::create_dir(t.at("s/lib/empty")).unwrap();
            },
            &["lib/empty"],
        ),
    ];
    for (what, change, names) in changes {
        start();
        assert_eq!(folder(&t.at("s")).value, before.value, "before: {what}");
        change();
        let after = folder(&t.at("s"));
        assert_ne!(after.value, before.value, "{what}");
        assert_eq!(changed(&before.files, &after.files), names, "{what}");
    }
}

#[test]
fn compiled_python_files_are_part_of_the_value() {
    let t = Tmp::new();
    t.put("s/run.py", "x = 1");
    let before = folder(&t.at("s")).value;
    t.put("s/__pycache__/run.cpython-314.pyc", "1");
    let with = folder(&t.at("s")).value;
    t.put("s/__pycache__/run.cpython-314.pyc", "2");
    assert_ne!(with, before);
    assert_ne!(folder(&t.at("s")).value, with);
}

#[test]
fn an_empty_folder_has_a_value_and_a_wrong_kind_of_thing_has_none() {
    let t = Tmp::new();
    let empty = folder(&t.at("proj"));
    assert!(empty.files.is_empty() && empty.value.len() == 64);
    let file = t.put("file", "");
    assert_ne!(of(&Source::File(file.clone())).unwrap().value, empty.value);
    assert!(error(&Source::Folder(file)).contains("not a folder"));
    assert!(error(&Source::File(t.at("proj"))).contains("not a file"));
    for source in [Source::Folder(t.at("gone")), Source::File(t.at("gone"))] {
        assert!(error(&source).contains("gone"));
    }
}

#[test]
fn only_a_real_finder_file_is_left_out() {
    let t = Tmp::new();
    t.put("s/SKILL.md", "x");
    let before = folder(&t.at("s")).value;
    t.put("s/.DS_Store", b"\0\0\0\x01Bud1\0\0");
    assert_eq!(folder(&t.at("s")).value, before);
    for other in ["echo hello", "", "\0\0\0\x01Bud"] {
        t.put("s/.DS_Store", other);
        assert_ne!(folder(&t.at("s")).value, before, "{other:?}");
    }
    fs::remove_file(t.at("s/.DS_Store")).unwrap();
    t.put("s/.DS_Store/run.sh", "x");
    assert_ne!(folder(&t.at("s")).value, before);
}

/// A file with holes: it takes no time to make.
fn sized(path: &Path, bytes: u64) {
    File::options().write(true).open(path).unwrap().set_len(bytes).unwrap();
}

fn assert_partial(digest: &Digest) {
    assert!(digest.is_partial() && digest.value.starts_with("sizes:") && digest.files.is_empty(), "{}", digest.value);
}

#[test]
fn ten_thousand_entries_are_read_and_with_one_more_only_sizes_are() {
    let t = Tmp::new();
    let file = t.put("f", "");
    let source = |n| Source::Text { text: String::new(), files: vec![file.clone(); n] };
    assert!(!of(&source(10_000)).unwrap().is_partial());
    assert_partial(&of(&source(10_001)).unwrap());
}

#[test]
fn up_to_256_mb_is_read_and_above_it_only_sizes_are() {
    let t = Tmp::new();
    let big = t.put("big/data", "");
    sized(&big, LIMIT);
    // Reading all of it takes long: that it is being read is enough.
    match of_until(&Source::Folder(t.at("big")), Some(Instant::now() + Duration::from_millis(500))) {
        Ok(digest) => assert!(!digest.is_partial()),
        Err(why) => assert_eq!(why, LATE),
    }
    let files = vec![t.put("small", "x"), big.clone()];
    assert_partial(&of(&Source::Text { text: String::new(), files }).unwrap());
    sized(&big, LIMIT + 1);
    assert_partial(&folder(&t.at("big")));
    assert_partial(&of(&Source::File(big)).unwrap());
}

#[test]
fn folders_are_read_64_levels_deep_and_below_that_only_sizes_are() {
    let t = Tmp::new();
    fs::create_dir_all(t.at(&format!("s/{}", ["d"; 64].join("/")))).unwrap();
    let whole = folder(&t.at("s"));
    assert!(!whole.is_partial() && whole.files.len() == 64);
    fs::create_dir(t.at(&format!("s/{}", ["d"; 65].join("/")))).unwrap();
    assert_partial(&folder(&t.at("s")));
}

#[test]
fn without_contents_every_size_date_and_name_still_counts() {
    let t = Tmp::new();
    sized(&t.put("s/big", ""), LIMIT + 1);
    let run = t.put("s/lib/run.sh", "one");
    let day = |n: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(n * 86_400);
    let date = |n| File::options().write(true).open(&run).unwrap().set_modified(day(n)).unwrap();
    date(10);
    let first = folder(&t.at("s"));
    assert_partial(&first);
    assert_eq!(folder(&t.at("s")).value, first.value);
    // The same size and date: the contents are not looked at.
    t.put("s/lib/run.sh", "two");
    date(10);
    assert_eq!(folder(&t.at("s")).value, first.value);

    let mut values = std::collections::BTreeSet::from([first.value]);
    let mut differs = |what: &str| {
        let now = folder(&t.at("s"));
        assert_partial(&now);
        assert!(values.insert(now.value), "{what}");
    };
    date(11);
    differs("date");
    t.put("s/lib/run.sh", "three");
    date(11);
    differs("size");
    t.put("s/empty", "");
    differs("added file");
    fs::create_dir(t.at("s/dir")).unwrap();
    differs("added folder");
    fs::rename(t.at("s/lib/run.sh"), t.at("s/lib/ran.sh")).unwrap();
    differs("renamed");
    fs::remove_file(t.at("s/lib/ran.sh")).unwrap();
    differs("removed");
    sized(&t.at("s/big"), LIMIT + 2);
    differs("size of the big one");
    if link(Path::new("one"), &t.at("s/link")) {
        differs("added link");
        fs::remove_file(t.at("s/link")).unwrap();
        assert!(link(Path::new("two"), &t.at("s/link")));
        differs("link to another place");
    }
}

#[test]
fn a_date_does_not_matter_when_the_contents_are_read() {
    let t = Tmp::new();
    let file = t.put("s/SKILL.md", "x");
    let before = folder(&t.at("s")).value;
    let day = SystemTime::UNIX_EPOCH + Duration::from_secs(86_400);
    File::options().write(true).open(file).unwrap().set_modified(day).unwrap();
    assert_eq!(folder(&t.at("s")).value, before);
}

#[test]
fn a_deadline_that_has_passed_gives_no_value() {
    let t = Tmp::new();
    let file = t.put("s/SKILL.md", "x");
    sized(&t.put("big/data", ""), LIMIT + 1);
    let now = Some(Instant::now());
    let text = Source::Text { text: String::new(), files: vec![file.clone()] };
    for source in [Source::Folder(t.at("s")), Source::Folder(t.at("big")), Source::File(file), text] {
        assert_eq!(of_until(&source, now).err().as_deref(), Some(LATE), "{source:?}");
        let later = Some(Instant::now() + Duration::from_secs(60));
        assert!(of_until(&source, later).is_ok(), "{source:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_big_file_needs_no_read_rights_but_a_folder_in_it_does() {
    use std::os::unix::fs::PermissionsExt;
    let t = Tmp::new();
    let big = t.put("s/big", "");
    sized(&big, LIMIT + 1);
    fs::set_permissions(&big, fs::Permissions::from_mode(0o000)).unwrap();
    assert_partial(&folder(&t.at("s")));
    fs::create_dir(t.at("s/shut")).unwrap();
    fs::set_permissions(t.at("s/shut"), fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it all the same.
    if fs::read_dir(t.at("s/shut")).is_err() {
        assert!(error(&Source::Folder(t.at("s"))).contains("shut"));
    }
    fs::set_permissions(t.at("s/shut"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn a_link_counts_with_its_target_and_what_is_there() {
    let t = Tmp::new();
    t.put("out/a/run.sh", "one");
    t.put("out/b/run.sh", "one");
    t.put("s/SKILL.md", "x");
    if !link(&t.at("out/a"), &t.at("s/lib")) {
        return;
    }
    let before = folder(&t.at("s"));
    assert!(before.files.contains_key("lib/run.sh"));
    t.put("out/a/run.sh", "two");
    let after = folder(&t.at("s"));
    assert_ne!(after.value, before.value);
    assert_eq!(changed(&before.files, &after.files), ["lib/run.sh"]);

    t.put("new/SKILL.md", "x");
    assert!(link(&t.at("out/b"), &t.at("new/lib")));
    assert_eq!(changed(&before.files, &folder(&t.at("new")).files), ["lib"]);
}

#[test]
fn a_linked_skill_folder_follows_its_target() {
    let t = Tmp::new();
    t.put("out/SKILL.md", "one");
    if !link(&t.at("out"), &t.at("s")) {
        return;
    }
    let before = folder(&t.at("s"));
    t.put("out/SKILL.md", "two");
    let after = folder(&t.at("s"));
    assert_ne!(after.value, before.value);
    assert_eq!(changed(&before.files, &after.files), ["SKILL.md"]);
}

#[test]
fn a_link_to_nothing_has_a_value_that_changes_when_the_target_appears() {
    let t = Tmp::new();
    t.put("s/SKILL.md", "x");
    let plain = folder(&t.at("s")).value;
    if !link(&t.at("later.sh"), &t.at("s/run.sh")) {
        return;
    }
    let broken = folder(&t.at("s")).value;
    assert_ne!(broken, plain);
    t.put("later.sh", "x");
    assert_ne!(folder(&t.at("s")).value, broken);
}

#[test]
fn links_in_a_circle_end_and_keep_one_value() {
    let t = Tmp::new();
    t.put("s/sub/a.txt", "x");
    if !link(&t.at("s"), &t.at("s/sub/up")) {
        return;
    }
    assert!(link(Path::new("two"), &t.at("s/one")));
    assert!(link(Path::new("one"), &t.at("s/two")));
    let value = folder(&t.at("s")).value;
    assert_eq!(folder(&t.at("s")).value, value);
    t.put("s/sub/a.txt", "y");
    assert_ne!(folder(&t.at("s")).value, value);
}

#[cfg(windows)]
#[test]
fn a_junction_is_followed_and_may_point_back() {
    let t = Tmp::new();
    t.put("out/run.sh", "one");
    t.put("s/SKILL.md", "x");
    for (at, target) in [(r"s\lib", "out"), (r"s\up", "s")] {
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(t.at(at))
            .arg(t.at(target))
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    let before = folder(&t.at("s"));
    t.put("out/run.sh", "two");
    assert_eq!(changed(&before.files, &folder(&t.at("s")).files), ["lib/run.sh"]);
}

#[test]
fn a_text_counts_with_the_files_it_names() {
    let t = Tmp::new();
    let script = t.at("run.js");
    let value = |text: &str| {
        let digest = of(&Source::Text { text: text.into(), files: vec![script.clone()] }).unwrap();
        assert_eq!(digest.files.len(), 1);
        digest.value
    };
    let missing = value("node run.js");
    assert_ne!(value("node run.js "), missing);
    t.put("run.js", "");
    let empty = value("node run.js");
    assert_ne!(empty, missing);
    t.put("run.js", "1");
    assert_ne!(value("node run.js"), empty);
    let none = of(&Source::Text { text: String::new(), files: Vec::new() }).unwrap();
    assert!(none.files.is_empty() && none.value.len() == 64);
}

#[cfg(unix)]
#[test]
fn a_file_without_read_rights_and_a_pipe_are_errors() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let t = Tmp::new();
    let file = t.put("s/shut", "x");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it all the same.
    if File::open(&file).is_err() {
        assert!(error(&Source::Folder(t.at("s"))).contains("shut"));
    }
    fs::create_dir(t.at("p")).unwrap();
    let pipe = std::ffi::CString::new(t.at("p/pipe").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    assert!(error(&Source::Folder(t.at("p"))).contains("pipe"));
}

#[test]
fn a_database_or_log_in_a_skill_folder_counts_like_every_file() {
    let t = Tmp::new();
    t.put("s/SKILL.md", "x");
    for name in ["x.db", "x.db-wal", "out.log", "notes.txt", "notes.json"] {
        let before = folder(&t.at("s")).value;
        t.put(&format!("s/{name}"), "1");
        let with = folder(&t.at("s")).value;
        t.put(&format!("s/{name}"), "2");
        assert!(with != before && folder(&t.at("s")).value != with, "{name}");
    }
}
