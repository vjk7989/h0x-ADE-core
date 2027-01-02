mod agents;
mod calls;
mod check;
mod clean;
mod codex;
mod decisions;
mod digest;
mod kept;
mod launch;
mod mcp;
mod plugins;
mod project;
mod report;
mod skills;
mod tools;

use super::decisions::Verdict;
use super::{Item, Places, find, place_of};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::sync::atomic::{AtomicU32, Ordering};

static N: AtomicU32 = AtomicU32::new(0);

/// A fresh folder with a `home` and a `proj` in it, removed on drop.
struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Tmp {
        // A test never looks into the Codex folder of this computer.
        static OWN: Once = Once::new();
        OWN.call_once(|| {
            if std::env::var_os("CODEX_HOME").is_some() {
                // SAFETY: once, before any test of this module looks at the environment.
                unsafe { std::env::remove_var("CODEX_HOME") };
            }
        });
        let n = N.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("h0x ext é {} {n}", std::process::id()));
        for dir in ["home", "proj"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Tmp(root)
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    fn put(&self, rel: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let path = self.at(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        path
    }

    fn places(&self) -> Places {
        Places { home: self.at("home"), cwd: self.at("proj"), ..Places::default() }
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// False where this account may not make links (Windows).
#[cfg(unix)]
fn link(target: &Path, at: &Path) -> bool {
    std::os::unix::fs::symlink(target, at).unwrap();
    true
}

#[cfg(windows)]
fn link(target: &Path, at: &Path) -> bool {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let folder = at.parent().unwrap().join(target).is_dir();
    let made = if folder { symlink_dir(target, at) } else { symlink_file(target, at) };
    made.is_ok()
}

/// Puts on hold what is not allowed of all that a start in `places` finds. Folders above the temporary one may hold
/// servers of their own: those are left alone.
fn hold_found(t: &Tmp, places: &Places, now: u64) -> Vec<Item> {
    let mut items = find(places).items;
    items.retain(|item| item.place.starts_with(&place_of(&t.0)));
    let digests: Vec<_> = items.iter().map(|item| super::digest::of(&item.source)).collect();
    let loaded = super::decisions::load(&t.at("state"));
    let on_hold = |(item, digest)| match super::decisions::verdict(&loaded, item, digest) {
        Verdict::Held(reason) => Some((item, digest, reason)),
        _ => None,
    };
    let held: Vec<_> = items.iter().zip(&digests).filter_map(on_hold).collect();
    super::decisions::hold(&t.at("state"), &held, &[], now).unwrap();
    items
}

/// Where a skill called `same` can be; of these Claude Code 2.1.358 loads only the first.
const SPOTS: [&str; 4] = [
    "home/.claude/skills/same/SKILL.md",
    "proj/.claude/skills/same/SKILL.md",
    "home/.claude/commands/same.md",
    "proj/.claude/commands/same.md",
];

fn spot_key(t: &Tmp, spot: &str) -> String {
    format!("skill|{}|same", place_of(&t.at(spot.trim_end_matches("/SKILL.md"))))
}

/// Writes the skill at `spot` and allows it. What else is there and not allowed goes on hold.
fn allow_spot(t: &Tmp, spot: &str) {
    t.put(spot, "x");
    hold_found(t, &t.places(), 100);
    let state = t.at("state");
    let super::decisions::Loaded::Ready(store) = super::decisions::load(&state) else { panic!("no decisions") };
    let key = spot_key(t, spot);
    let digest = store.entries[&key].held.as_ref().unwrap().digest.clone().unwrap();
    super::decisions::allow(&state, &[(key, digest)], 150).unwrap();
}

/// Each two spots, the one that comes first before the other.
fn spot_pairs() -> Vec<(&'static str, &'static str)> {
    (0..4).flat_map(|first| (first + 1..4).map(move |later| (SPOTS[first], SPOTS[later]))).collect()
}

/// A command that is looked through for far longer than a test waits: each open `${` is followed to
/// the end of the text. It ends with the test's process.
fn slow_command(times: usize) -> String {
    "${CLAUDE_PROJECT_DIR:-".repeat(times)
}

fn names(items: &[Item]) -> Vec<&str> {
    items.iter().map(|item| item.name.as_str()).collect()
}

fn named<'a>(items: &'a [Item], name: &str) -> &'a Item {
    items.iter().find(|item| item.name == name).unwrap_or_else(|| panic!("no {name} in {items:?}"))
}

#[test]
fn places_survive_the_trip_to_the_hook() {
    let t = Tmp::new();
    let mut places = t.places();
    places.config_dir = Some(t.at("conf"));
    places.plugin_root = Some(t.at("plugs"));
    places.add_dirs = vec![PathBuf::from("../more")];
    places.plugin_dirs = vec![t.at("p.zip")];
    places.mcp_configs = vec![r#"{"mcpServers": {}}"#.into(), r"C:\x y\servers.json".into()];
    let text = serde_json::to_string(&places).unwrap();
    assert_eq!(serde_json::from_str::<Places>(&text).unwrap(), places);

    let least = serde_json::json!({ "home": t.at("home"), "cwd": t.at("proj") }).to_string();
    assert_eq!(serde_json::from_str::<Places>(&least).unwrap(), t.places());
}

#[test]
fn a_folder_has_one_spelling_however_it_is_reached() {
    let t = Tmp::new();
    let real = t.at("home");
    let place = place_of(&real);
    assert!(!place.contains('\\') && !place.starts_with("//?/"), "{place}");
    assert!(place.ends_with("/home"), "{place}");
    assert_eq!(place_of(&t.at("proj/../home")), place);
    assert_eq!(place_of(&std::fs::canonicalize(&real).unwrap()), place);
    if cfg!(windows) {
        assert_eq!(place_of(Path::new(&real.to_string_lossy().replace('\\', "/"))), place);
        assert_eq!(place_of(Path::new(&real.to_string_lossy().to_uppercase())), place);
    }
    if link(&real, &t.at("other")) {
        assert_eq!(place_of(&t.at("other")), place);
    }
    assert!(place_of(&t.at("gone")).ends_with("/gone"));
}
