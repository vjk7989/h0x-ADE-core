//! Skills and old-style command files Claude Code would load.

use super::plugins::{file_name, has_manifest, is_there, list, plugin_name, read_start};
use super::{Found, Item, Kind, Names, Places, Source, place_of, project_folders};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const HEAD_BYTES: u64 = 64 << 10;
const COMMAND_DEPTH: usize = 16;
/// Links can make one folder appear over and over without ever closing a loop.
const COMMAND_FOLDERS: usize = 10_000;
const NESTED_FOLDERS: usize = 20_000;
const NESTED_TIME: Duration = Duration::from_secs(2);
const TOO_MANY: &str = "too many folders to look through";

pub fn find(places: &Places, found: &mut Found) {
    let personal = places.claude();
    let mut seen = vec![place_of(&personal)];
    scan(&personal, false, true, &mut found.items, &mut found.notes);

    let folders = project_folders(places);
    let mut claudes: Vec<PathBuf> = folders.iter().map(|d| d.join(".claude")).collect();
    claudes.extend(folders.last().and_then(|top| main_checkout(top, "skills")));
    claudes.extend(places.add_dirs.iter().map(|d| places.cwd.join(d).join(".claude")));
    for claude in claudes {
        let place = place_of(&claude);
        if !seen.contains(&place) {
            seen.push(place);
            scan(&claude, true, false, &mut found.items, &mut found.notes);
        }
    }
}

/// Of one name Claude Code loads only the first of: a personal skill folder, a project one, a
/// personal command file, a project one. Added, nested and plugin skills are outside this order.
fn rank(places: &Places, item: &Item) -> Option<u8> {
    let (path, below, first) = match &item.source {
        Source::Folder(path) => (path, "skills", 0),
        Source::File(path) => (path, "commands", 2),
        Source::Text { .. } | Source::Waiting(_) | Source::Unread(_) => return None,
    };
    if item.kind != Kind::Skill || !item.names.plugins.is_empty() {
        return None;
    }
    if path.starts_with(places.claude().join(below)) {
        return Some(first);
    }
    let project = project_folders(places).iter().any(|dir| path.starts_with(dir.join(".claude").join(below)));
    project.then_some(first + 1)
}

/// The names under which Claude Code never loads `item`, because an allowed one comes before it.
pub(super) fn hidden_names(places: &Places, item: &Item, allowed: &[&Item]) -> Vec<String> {
    let Some(own) = rank(places, item) else { return Vec::new() };
    let mut names = item.names.skills.clone();
    names.retain(|name| {
        allowed.iter().any(|other| {
            // Claude Code goes by the folder; the `name:` inside only adds a second way to call it.
            other.name == *name && rank(places, other).is_some_and(|rank| rank < own)
        })
    });
    names
}

/// A skill Claude loaded later from a folder below `cwd`: `deploy` or `apps/web:deploy`.
pub fn nested(places: &Places, name: &str) -> Result<Vec<Item>, String> {
    let (prefix, wanted) = match name.split_once(':') {
        Some((prefix, rest)) => (Some(prefix), rest),
        None => (None, name),
    };
    if !wanted.split(':').all(is_plain) {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut notes = Vec::new();
    if let Some(prefix) = prefix {
        if !prefix.split(['/', '\\']).all(is_plain) {
            return Ok(Vec::new());
        }
        scan(&places.cwd.join(prefix).join(".claude"), true, false, &mut items, &mut notes);
        items.retain(|item: &Item| item.names.skills.iter().any(|n| n == wanted));
    }
    // Without a folder part, `a:b` can also be the command file `a/b.md` of any folder below.
    if items.is_empty() && prefix.is_none_or(|p| !p.contains(['/', '\\'])) {
        walk_below(&places.cwd, name, &mut items, &mut notes)?;
    }
    match notes.into_iter().next() {
        Some(note) if items.is_empty() => Err(note),
        _ => Ok(items),
    }
}

/// One folder or file name: no separators, drive letter, `.` or `..`.
fn is_plain(part: &str) -> bool {
    let mut parts = Path::new(part).components();
    !part.contains(['/', '\\', ':']) && matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

fn walk_below(cwd: &Path, wanted: &str, items: &mut Vec<Item>, notes: &mut Vec<String>) -> Result<(), String> {
    let started = Instant::now();
    let mut queue = vec![cwd.to_path_buf()];
    let mut folders = 0;
    while let Some(dir) = queue.pop() {
        // A folder Claude can't list holds nothing it could load.
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if started.elapsed() > NESTED_TIME {
                return Err(TOO_MANY.to_owned());
            }
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            let name = entry.file_name();
            let skipped = matches!(name.to_str(), Some(".git" | "node_modules" | "target" | ".claude"));
            if skipped || !(kind.is_dir() || path.is_dir()) {
                continue;
            }
            folders += 1;
            if folders > NESTED_FOLDERS {
                return Err(TOO_MANY.to_owned());
            }
            let mut here = Vec::new();
            scan(&path.join(".claude"), true, false, &mut here, notes);
            for item in here {
                if item.names.skills.iter().any(|n| n == wanted) {
                    add(items, item);
                }
            }
            // A linked folder's own skills count, but the walk does not go on through it.
            if !kind.is_symlink() {
                queue.push(path);
            }
        }
    }
    Ok(())
}

/// The `.claude` of the main checkout, when `top` is a linked worktree without `below` of its own.
pub(super) fn main_checkout(top: &Path, below: &str) -> Option<PathBuf> {
    if top.join(".claude").join(below).is_dir() {
        return None;
    }
    Some(main_root(top)?.join(".claude"))
}

/// The main checkout of the repository, when `top` is a linked worktree.
pub(super) fn main_root(top: &Path) -> Option<PathBuf> {
    let dot_git = top.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let pointer = String::from_utf8(read_start(&dot_git, HEAD_BYTES).ok()?).ok()?;
    let git_dir = top.join(pointer.strip_prefix("gitdir:")?.trim());
    let common = String::from_utf8(read_start(&git_dir.join("commondir"), HEAD_BYTES).ok()?).ok()?;
    let common = PathBuf::from(place_of(&git_dir.join(common.trim())));
    if common.file_name()? != ".git" {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

/// The skills and commands of one `.claude` folder.
fn scan(claude: &Path, project: bool, personal: bool, items: &mut Vec<Item>, notes: &mut Vec<String>) {
    for folder in list(&claude.join("skills"), notes) {
        if !folder.is_dir() {
            continue;
        }
        let name = file_name(&folder);
        if personal && name.eq_ignore_ascii_case("synced") {
            if !list(&folder, notes).is_empty() {
                notes.push("Skills from your Claude account are not checked.".to_owned());
            }
            continue;
        }
        let plugin = has_manifest(&folder);
        let skill = folder.join("SKILL.md");
        if !plugin && !is_there(&skill) {
            continue;
        }
        let mut names = Names { skills: vec![name.clone()], ..Names::default() };
        if let Some(other) = frontmatter_name(&skill).filter(|other| *other != name) {
            names.skills.push(other);
        }
        if plugin {
            names.plugins.push(format!("{}@skills-dir", plugin_name(&folder)));
        }
        add(
            items,
            Item { kind: Kind::Skill, name, place: place_of(&folder), project, names, source: Source::Folder(folder) },
        );
    }
    let mut above = Vec::new();
    let mut folders = 0;
    commands(&claude.join("commands"), "", project, &mut above, &mut folders, items, notes);
}

fn commands(
    dir: &Path,
    prefix: &str,
    project: bool,
    above: &mut Vec<String>,
    folders: &mut usize,
    items: &mut Vec<Item>,
    notes: &mut Vec<String>,
) {
    let place = place_of(dir);
    if above.len() > COMMAND_DEPTH || above.contains(&place) || *folders > COMMAND_FOLDERS {
        return;
    }
    *folders += 1;
    if *folders > COMMAND_FOLDERS {
        notes.push(format!("Not all commands were looked at: {TOO_MANY}, in {}.", dir.display()));
        return;
    }
    above.push(place);
    for path in list(dir, notes) {
        if path.is_dir() {
            let below = format!("{prefix}{}:", file_name(&path));
            commands(&path, &below, project, above, folders, items, notes);
            continue;
        }
        let markdown = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if !markdown || !path.is_file() {
            continue;
        }
        let name = format!("{prefix}{}", path.file_stem().unwrap_or_default().to_string_lossy());
        add(
            items,
            Item {
                kind: Kind::Skill,
                name: name.clone(),
                place: place_of(&path),
                project,
                names: Names { skills: vec![name], ..Names::default() },
                source: Source::File(path),
            },
        );
    }
    above.pop();
}

/// One item per place; every name it was reached by still switches it off.
fn add(items: &mut Vec<Item>, item: Item) {
    let same = |other: &&mut Item| other.kind == item.kind && other.place == item.place;
    let Some(known) = items.iter_mut().find(same) else {
        items.push(item);
        return;
    };
    for (names, more) in [(&mut known.names.skills, item.names.skills), (&mut known.names.plugins, item.names.plugins)]
    {
        for name in more {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
}

/// `name:` between the first two `---` lines.
fn frontmatter_name(skill: &Path) -> Option<String> {
    let bytes = read_start(skill, HEAD_BYTES).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.strip_prefix('\u{feff}').unwrap_or(&text).lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let mut name = None;
    for line in lines {
        if line.trim_end() == "---" {
            return name.filter(|n: &String| !n.is_empty());
        }
        if let Some(value) = line.strip_prefix("name:") {
            let value = value.trim();
            let quoted =
                value.chars().next().filter(|c| matches!(c, '"' | '\'')).and_then(|quote| value[1..].split_once(quote));
            name = Some(match quoted {
                Some((inside, _)) => inside.to_owned(),
                None if value.starts_with('#') => String::new(),
                None => value.split(" #").next().unwrap_or_default().trim_end().to_owned(),
            });
        }
    }
    None
}
