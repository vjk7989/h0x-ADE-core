//! Claude Code: `<config>/projects/<folder, every character but ASCII letters
//! and digits as '-'>/<session id>.jsonl`. Lines carry the `cwd`; titles are
//! lines appended again and again, so the latest is near the end.

use super::*;

/// Claude cuts longer folder names here and adds `-<hash of the whole path>`.
const MAX_NAME: usize = 200;
/// Read from each end of a session file.
const ENDS: u64 = 64 * 1024;
/// Title lines by preference: renamed by the person, named by Claude, older summaries, the last prompt.
const TITLES: [(&str, &str); 4] =
    [("custom-title", "customTitle"), ("ai-title", "aiTitle"), ("summary", "summary"), ("last-prompt", "lastPrompt")];

pub(super) const BOOL_FLAGS: &[&str] = &[];
pub(super) const VALUE_FLAGS: &[&str] = &[];
pub(super) const FLAGS_BEFORE_RESUME: bool = true;

pub(super) fn root(env: Env) -> Option<PathBuf> {
    or_home(env, "CLAUDE_CONFIG_DIR", &[".claude"])
}

pub(super) fn list(root: &Path, want: &str) -> Vec<SessionInfo> {
    list_as("claude", root, want)
}

/// The sessions of `agent`, which keeps its store as Claude does (qodercli): only Claude's titles are read.
pub(super) fn list_as(agent: &'static str, root: &Path, want: &str) -> Vec<SessionInfo> {
    let projects = root.join("projects");
    let name = encode(want);
    let windows = windows(want);
    dirs(&projects)
        .filter(|dir| dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| named(n, &name, windows)))
        .flat_map(|dir| files(&dir, "jsonl"))
        .filter_map(|path| read(agent, &path, want))
        .collect()
}

/// The folder as Claude names its project directory (per UTF-16 unit, as in JavaScript).
fn encode(folder: &str) -> String {
    let mut name = String::new();
    for c in folder.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else {
            (0..c.len_utf16()).for_each(|_| name.push('-'));
        }
    }
    name
}

/// Whether a project directory is the folder's, by name. Windows folders match in any case.
fn named(dir: &str, name: &str, windows: bool) -> bool {
    let same = |a: &str, b: &str| if windows { a.eq_ignore_ascii_case(b) } else { a == b };
    if name.len() <= MAX_NAME {
        return same(dir, name);
    }
    dir.as_bytes().get(MAX_NAME) == Some(&b'-') && dir.get(..MAX_NAME).is_some_and(|cut| same(cut, &name[..MAX_NAME]))
}

/// The file of session `id` of the folder `want`, if it exists as a plain file (a link is not one, as in
/// `list`). An id that is not plain letters, digits, `-` and `_`, or that is an older subagent's side chain
/// (`agent-*`), is none: it never reaches a path.
fn session_path(root: &Path, want: &str, id: &str) -> Option<PathBuf> {
    if id.is_empty()
        || id.starts_with("agent-")
        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let (name, windows) = (encode(want), windows(want));
    dirs(&root.join("projects"))
        .filter(|dir| dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| named(n, &name, windows)))
        .map(|dir| dir.join(format!("{id}.jsonl")))
        .find(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
}

/// The file of session `id` of the folder `want` when it holds nothing but whitespace (after a BOM, as the
/// review reads it): `list` skips such a file, so it is none there. Read in small chunks, up to the first
/// character that is not whitespace. Known limit: `/w/a b` and `/w/a-b` share a project folder, and a blank
/// file has no `cwd` to tell them apart, so it is found from both.
pub(super) fn blank_session(root: &Path, want: &str, id: &str) -> Option<PathBuf> {
    let path = session_path(root, want, id)?;
    let (mut file, _) = open(&path)?;
    let mut buf = [0u8; 8192];
    let (mut held, mut start) = (0, true);
    loop {
        let n = file.read(&mut buf[held..]).ok()?;
        let end = held + n;
        let (valid, rest) = match std::str::from_utf8(&buf[..end]) {
            Ok(text) => (text, 0),
            // A character cut by the end of the chunk waits for the next one; any other bad byte is not text.
            Err(e) if e.error_len().is_none() && n > 0 => {
                (std::str::from_utf8(&buf[..e.valid_up_to()]).ok()?, end - e.valid_up_to())
            }
            Err(_) => return None,
        };
        let seen = !valid.is_empty();
        let valid = if start { valid.strip_prefix('\u{feff}').unwrap_or(valid) } else { valid };
        if !valid.trim().is_empty() {
            return None;
        }
        start &= !seen;
        if n == 0 {
            return Some(path);
        }
        let from = end - rest;
        buf.copy_within(from..end, 0);
        held = rest;
    }
}

/// The last `max` bytes (whole lines) of session `id` of the folder `want`, if it exists.
pub(super) fn session_tail(root: &Path, want: &str, id: &str, max: u64) -> Option<String> {
    let path = session_path(root, want, id)?;
    let (mut file, meta) = open(&path)?;
    Some(String::from_utf8_lossy(&tail(&path, &mut file, meta.len(), max)?).into_owned())
}

fn read(agent: &'static str, path: &Path, want: &str) -> Option<SessionInfo> {
    let id = path.file_stem()?.to_str()?;
    // An older subagent's side chain, not a session.
    if id.starts_with("agent-") {
        return None;
    }
    let (mut file, meta) = open(path)?;
    let mut lines = json_lines(&head(path, &mut file, ENDS)?);
    if meta.len() > ENDS {
        lines.extend(json_lines(&tail(path, &mut file, meta.len(), ENDS)?));
    }
    if lines.is_empty() {
        skipped(path, "no JSON lines");
        return None;
    }
    // Names collide (`a-b`, `a_b`): the folder it ran in decides.
    if lines.iter().find_map(|l| l["cwd"].as_str()).is_some_and(|cwd| normal(cwd) != want) {
        return None;
    }
    let title = (agent == "claude")
        .then(|| {
            TITLES.iter().find_map(|(kind, key)| {
                lines.iter().rev().filter(|l| l["type"] == *kind).find_map(|l| l[*key].as_str().and_then(title))
            })
        })
        .flatten();
    Some(SessionInfo {
        agent: agent.into(),
        id: id.into(),
        title,
        last_used: modified_ms(&meta),
        path: path.display().to_string(),
    })
}
