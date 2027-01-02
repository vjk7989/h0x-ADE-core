//! Plugins Claude Code would load: installed, synced from the account, or named with `--plugin-dir`.

use super::{Found, Item, Kind, Names, Places, Source, place_of, project_folders};
use serde_json::Value;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

const MANIFEST_BYTES: u64 = 1 << 20;
const LIST_BYTES: u64 = 8 << 20;

pub fn find(places: &Places, found: &mut Found) {
    let root = places.plugin_root.clone().unwrap_or_else(|| places.claude().join("plugins"));
    installed(places, &root, found);
    synced(&root.join("synced"), 1, found);
    for dir in &places.plugin_dirs {
        given(&places.cwd.join(dir), found);
    }
}

/// What is in `dir`, by name. A folder that is not there is empty; any other failure is noted.
pub(super) fn list(dir: &Path, notes: &mut Vec<String>) -> Vec<PathBuf> {
    let read = std::fs::read_dir(dir)
        .and_then(|entries| entries.map(|entry| entry.map(|entry| entry.path())).collect::<std::io::Result<Vec<_>>>());
    match read {
        Ok(mut paths) => {
            paths.sort();
            paths
        }
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Vec::new(),
        Err(e) => {
            notes.push(format!("The folder {} could not be read: {e}.", dir.display()));
            Vec::new()
        }
    }
}

/// At most `limit` bytes from the start of a file.
pub(super) fn read_start(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    // A pipe or device would keep the reader waiting.
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("not a file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A file that can't be looked at counts as there, so that its item is not passed over.
pub(super) fn is_there(path: &Path) -> bool {
    !matches!(path.try_exists(), Ok(false))
}

pub(super) fn has_manifest(folder: &Path) -> bool {
    is_there(&folder.join(".claude-plugin/plugin.json"))
}

pub(super) fn file_name(path: &Path) -> String {
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => place_of(path).rsplit('/').next().unwrap_or_default().to_owned(),
    }
}

/// The manifest's `name`; the folder's name when the manifest gives none.
pub(super) fn plugin_name(folder: &Path) -> String {
    let manifest = folder.join(".claude-plugin/plugin.json");
    read_start(&manifest, MANIFEST_BYTES + 1)
        .ok()
        .filter(|bytes| bytes.len() as u64 <= MANIFEST_BYTES)
        .and_then(|bytes| json(&bytes))
        .and_then(|value| value.get("name")?.as_str().map(str::to_owned))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| file_name(folder))
}

fn json(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()
}

fn add(found: &mut Found, id: String, source: Source) {
    let path = match &source {
        Source::Folder(path) | Source::File(path) => path,
        Source::Text { .. } | Source::Waiting(_) | Source::Unread(_) => return,
    };
    let place = place_of(path);
    match found.items.iter_mut().find(|item| item.kind == Kind::Plugin && item.place == place) {
        Some(item) => {
            if !item.names.plugins.contains(&id) {
                item.names.plugins.push(id);
            }
        }
        None => found.items.push(Item {
            kind: Kind::Plugin,
            name: id.clone(),
            place,
            project: false,
            names: Names { plugins: vec![id], ..Names::default() },
            source,
        }),
    }
}

fn installed(places: &Places, root: &Path, found: &mut Found) {
    let file = root.join("installed_plugins.json");
    let bytes = match read_start(&file, LIST_BYTES) {
        Ok(bytes) => Some(bytes),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => return,
        Err(_) => None,
    };
    let list = bytes.and_then(|bytes| json(&bytes));
    let mut understood = false;
    if let Some(plugins) = list.as_ref().and_then(|v| v.get("plugins")).and_then(Value::as_object) {
        understood = true;
        let projects: Vec<String> = project_folders(places).iter().map(|d| place_of(d)).collect();
        for (id, entries) in plugins {
            let entries = entries.as_array().map_or(std::slice::from_ref(entries), Vec::as_slice);
            for entry in entries {
                let Some(path) = entry.get("installPath").and_then(Value::as_str) else {
                    understood = false;
                    continue;
                };
                let other_project = entry
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .is_some_and(|p| !projects.contains(&place_of(Path::new(p))));
                let path = root.join(path);
                if !other_project && is_there(&path) {
                    add(found, id.clone(), Source::Folder(path));
                }
            }
        }
    }
    if !understood {
        found.notes.push(format!("The list of installed plugins, {}, could not be read.", file.display()));
        cached(&root.join("cache"), found);
    }
}

/// Every `cache/<market>/<plugin>/<version>`, for when the list does not say what is installed.
fn cached(cache: &Path, found: &mut Found) {
    for market in list(cache, &mut found.notes) {
        for plugin in list(&market, &mut found.notes).into_iter().filter(|p| p.is_dir()) {
            let id = format!("{}@{}", file_name(&plugin), file_name(&market));
            for version in list(&plugin, &mut found.notes).into_iter().filter(|p| p.is_dir()) {
                add(found, id.clone(), Source::Folder(version));
            }
        }
    }
}

fn synced(dir: &Path, depth: usize, found: &mut Found) {
    for folder in list(dir, &mut found.notes).into_iter().filter(|p| p.is_dir()) {
        if has_manifest(&folder) {
            let id = format!("{}@synced", plugin_name(&folder));
            add(found, id, Source::Folder(folder));
        } else if depth < 3 {
            synced(&folder, depth + 1, found);
        }
    }
}

fn given(path: &Path, found: &mut Found) {
    if path.is_file() {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        add(found, format!("{stem}@inline"), Source::File(path.to_path_buf()));
        return;
    }
    let whole = has_manifest(path)
        || ["skills", "commands", "agents", "hooks"].iter().any(|d| path.join(d).is_dir())
        || is_there(&path.join(".mcp.json"));
    let folders = if whole {
        vec![path.to_path_buf()]
    } else {
        let children = list(path, &mut found.notes).into_iter();
        children.filter(|p| p.is_dir() && has_manifest(p)).collect()
    };
    for folder in folders {
        let id = format!("{}@inline", plugin_name(&folder));
        add(found, id, Source::Folder(folder));
    }
}
