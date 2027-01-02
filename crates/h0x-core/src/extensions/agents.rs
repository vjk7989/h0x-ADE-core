//! Agent files Claude Code would load: `agents/**/*.md`, each known by the `name:` inside it.

use super::plugins::{file_name, list, read_start};
use super::skills::main_checkout;
use super::{Found, Item, Kind, Names, Places, Source, place_of, project_folders};
use std::path::{Path, PathBuf};

const HEAD_BYTES: u64 = 64 << 10;
const DEPTH: usize = 16;
/// Links can make one folder appear over and over without ever closing a loop.
const FOLDERS: usize = 10_000;
/// The deny rule that takes every subagent away, for a file whose name can't be read.
pub const ALL: &str = "Agent";
/// How the note starts that says a part of the agent folders was left out.
pub const UNSEARCHED: &str = "Not all agent files were looked at";

pub fn find(places: &Places, found: &mut Found) {
    let folders = project_folders(places);
    let mut claudes: Vec<PathBuf> = folders.iter().map(|d| d.join(".claude")).collect();
    claudes.extend(folders.last().and_then(|top| main_checkout(top, "agents")));
    claudes.extend(places.add_dirs.iter().map(|d| places.cwd.join(d).join(".claude")));
    let personal = std::iter::once((places.claude(), false));
    let mut seen = Vec::new();
    let mut walked = 0;
    for (claude, project) in personal.chain(claudes.into_iter().map(|claude| (claude, true))) {
        let place = place_of(&claude);
        if !seen.contains(&place) {
            seen.push(place);
            walk(&claude.join("agents"), project, &mut Vec::new(), &mut walked, found);
        }
    }
}

fn walk(dir: &Path, project: bool, above: &mut Vec<String>, walked: &mut usize, found: &mut Found) {
    let place = place_of(dir);
    if above.contains(&place) || *walked > FOLDERS {
        return;
    }
    *walked += 1;
    if above.len() > DEPTH || *walked > FOLDERS {
        if !found.notes.iter().any(|note| note.starts_with(UNSEARCHED)) {
            found.notes.push(format!(
                "{UNSEARCHED}: folders more than {DEPTH} deep, or more than {FOLDERS}, at {}.",
                dir.display()
            ));
        }
        return;
    }
    above.push(place);
    for path in list(dir, &mut found.notes) {
        if path.is_dir() {
            walk(&path, project, above, walked, found);
        } else if path.extension().is_some_and(|e| e == "md") && path.is_file() {
            add(path, project, found);
        }
    }
    above.pop();
}

fn add(path: PathBuf, project: bool, found: &mut Found) {
    let (name, rule) = match named(&path) {
        Named::Not => return,
        Named::As(name) => {
            let rule = format!("Agent({name})");
            (name, rule)
        }
        Named::Unreadable => {
            (path.file_stem().map_or_else(|| file_name(&path), |s| s.to_string_lossy().into_owned()), ALL.to_owned())
        }
    };
    let place = place_of(&path);
    if found.items.iter().any(|item| item.kind == Kind::Agent && item.place == place) {
        return;
    }
    let names = Names { agents: vec![rule], ..Names::default() };
    found.items.push(Item { kind: Kind::Agent, name, place, project, names, source: Source::File(path) });
}

enum Named {
    /// No name: Claude Code doesn't load the file.
    Not,
    As(String),
    /// There may be a name that is not written plainly enough to be sure of it.
    Unreadable,
}

fn named(path: &Path) -> Named {
    let Ok(mut bytes) = read_start(path, HEAD_BYTES + 1) else { return Named::Unreadable };
    let cut = bytes.len() as u64 > HEAD_BYTES;
    bytes.truncate(HEAD_BYTES as usize);
    parse(&String::from_utf8_lossy(&bytes), cut)
}

/// The `name:` of the frontmatter. `cut`: the file goes on after `text`.
fn parse(text: &str, cut: bool) -> Named {
    let mut lines = text.strip_prefix('\u{feff}').unwrap_or(text).lines();
    if lines.next().is_none_or(|first| first.trim_end() != "---") {
        return Named::Not;
    }
    let mut front = Vec::new();
    let mut closed = false;
    for line in lines {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        front.push(line);
    }
    // Claude Code doesn't load a file whose frontmatter never ends.
    if !closed {
        return if cut { Named::Unreadable } else { Named::Not };
    }
    let meant = |line: &&str| !line.trim().is_empty() && !line.trim_start().starts_with('#');
    let indented = |line: &str| line.starts_with([' ', '\t']);
    // An indented mapping is a mapping too.
    if front.iter().find(|l| meant(l)).is_some_and(|l| indented(l)) {
        return Named::Unreadable;
    }
    let mut name = None;
    for (at, line) in front.iter().enumerate().filter(|(_, line)| meant(line) && !indented(line)) {
        // A quoted or tagged key, a merge or a mapping in brackets can all say `name`.
        if line.starts_with(['"', '\'', '?', '{', '[', '&', '*', '!', '<']) {
            return Named::Unreadable;
        }
        let Some((key, value)) = line.split_once(':').filter(|(key, _)| key.trim_end() == "name") else {
            continue;
        };
        let goes_on = front[at + 1..].iter().find(|l| meant(l)).is_some_and(|l| indented(l));
        match plain(value.trim()) {
            Some(value) if key == "name" && name.is_none() && !goes_on => name = Some(value),
            _ => return Named::Unreadable,
        }
    }
    match name {
        Some(name) if !name.is_empty() => Named::As(name.to_owned()),
        _ => Named::Not,
    }
}

/// A value that reads the same to every YAML reader; none when that is not certain.
fn plain(value: &str) -> Option<&str> {
    if value.starts_with(['|', '>', '&', '*', '!', '{', '[']) || value.contains('\u{fffd}') {
        return None;
    }
    let Some(quote) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        let note = value.match_indices('#').find(|(at, _)| *at == 0 || value[..*at].ends_with([' ', '\t']));
        return Some(value[..note.map_or(value.len(), |(at, _)| at)].trim_end());
    };
    let (inside, rest) = value[1..].split_once(quote)?;
    // Escapes and doubled quotes change what is meant.
    let whole = rest.trim().is_empty() || rest.starts_with([' ', '\t']) && rest.trim_start().starts_with('#');
    (whole && !(quote == '"' && inside.contains('\\'))).then_some(inside)
}
