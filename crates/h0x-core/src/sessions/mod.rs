//! `session.list`: the agent sessions that ran in a folder, read from each
//! agent's own store. Read-only and headers only: session logs grow to many
//! MB. The stores are other programs' formats, so a file that does not parse
//! is left out, never an error. Only real folders and files inside a store
//! are read: links could lead out of it, and the asked folder is compared,
//! never joined into a path. `session.resume_argv` and `session.trash`
//! act on one session by its agent and id.

use crate::api::SessionInfo;
use std::fs::{DirEntry, File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

mod agy;
mod claude;
mod codex;
mod copilot;
mod cursor;
mod devin;
mod droid;
#[cfg(test)]
mod fixture;
mod gemini;
mod grok;
mod hermes;
mod kilo;
mod kimi;
mod letta;
mod mastracode;
mod omp;
mod opencode;
mod pi;
mod qodercli;
mod qwen;
mod resume;
#[cfg(test)]
mod tests;
mod trash;

pub use resume::argv as resume_argv;
pub(crate) use resume::{detect, resume_line};
pub use trash::trash;

/// Where each agent keeps its sessions, found as the agent finds it.
pub struct Roots {
    /// `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
    pub claude: Option<PathBuf>,
    /// `$CODEX_HOME`, else `~/.codex`.
    pub codex: Option<PathBuf>,
    /// `$XDG_DATA_HOME/opencode`, else `~/.local/share/opencode` (on every OS).
    pub opencode: Option<PathBuf>,
    /// `$XDG_DATA_HOME/Trash`, else `~/.local/share/Trash`: the freedesktop
    /// home trash `session.trash` uses on Linux and the BSDs.
    pub trash: Option<PathBuf>,
    /// The other agents of the resume table that have a store, each at its own root.
    others: Vec<(&'static str, PathBuf)>,
}

/// The agents `Roots` finds beside the three it names.
const OTHERS: [&str; 16] = [
    "copilot",
    "cursor",
    "devin",
    "droid",
    "hermes",
    "qodercli",
    "qwen",
    "grok",
    "kimi",
    "pi",
    "kilo",
    "omp",
    "mastracode",
    "agy",
    "letta",
    "gemini",
];

impl Roots {
    pub fn from_env() -> Roots {
        Roots::new(|name| std::env::var(name).ok())
    }

    pub fn new(env: impl Fn(&str) -> Option<String>) -> Roots {
        let env: Env = &env;
        Roots {
            claude: claude::root(env),
            codex: codex::root(env),
            opencode: opencode::root(env),
            trash: data_home(env).map(|d| d.join("Trash")),
            others: OTHERS.into_iter().filter_map(|name| Some((name, (agent(name)?.root)(env)?))).collect(),
        }
    }
}

/// Reads environment variables; empty values count as unset.
pub(super) type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

fn var(env: Env, name: &str) -> Option<PathBuf> {
    env(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// `$<name>`, else `<home>/<under>`.
fn or_home(env: Env, name: &str, under: &[&str]) -> Option<PathBuf> {
    var(env, name).or_else(|| {
        let home = var(env, "HOME").or_else(|| var(env, "USERPROFILE"))?;
        Some(under.iter().fold(home, |p, part| p.join(part)))
    })
}

/// `$XDG_DATA_HOME`, else `~/.local/share` (on every OS).
fn data_home(env: Env) -> Option<PathBuf> {
    or_home(env, "XDG_DATA_HOME", &[".local", "share"])
}

/// One agent's session finder and the flags kept when it is resumed.
pub(super) struct Agent {
    pub(super) root: fn(Env) -> Option<PathBuf>,
    pub(super) list: fn(&Path, &str) -> Vec<SessionInfo>,
    pub(super) lists: resume::FlagLists,
    /// Whether kept flags go before the resume words (`claude -x --resume id`).
    pub(super) flags_before_resume: bool,
}

/// The finder for every agent in the resume table.
pub(super) fn agent(name: &str) -> Option<Agent> {
    macro_rules! agent {
        ($m:ident) => {
            Agent {
                root: $m::root,
                list: $m::list,
                lists: resume::FlagLists { bool_flags: $m::BOOL_FLAGS, value_flags: $m::VALUE_FLAGS },
                flags_before_resume: $m::FLAGS_BEFORE_RESUME,
            }
        };
    }
    Some(match name {
        "claude" => agent!(claude),
        "codex" => agent!(codex),
        "opencode" => agent!(opencode),
        "copilot" => agent!(copilot),
        "cursor" => agent!(cursor),
        "devin" => agent!(devin),
        "droid" => agent!(droid),
        "hermes" => agent!(hermes),
        "qodercli" => agent!(qodercli),
        "qwen" => agent!(qwen),
        "grok" => agent!(grok),
        "kimi" => agent!(kimi),
        "pi" => agent!(pi),
        "kilo" => agent!(kilo),
        "omp" => agent!(omp),
        "mastracode" => agent!(mastracode),
        "agy" => agent!(agy),
        "letta" => agent!(letta),
        "gemini" => agent!(gemini),
        _ => return None,
    })
}

/// Every session that ran in `folder` (absolute), newest first.
pub fn list(folder: &str, roots: &Roots) -> Vec<SessionInfo> {
    let want = normal(folder);
    let mut all = Vec::new();
    if let Some(root) = &roots.claude {
        all.extend(claude::list(root, &want));
    }
    if let Some(root) = &roots.codex {
        all.extend(codex::list(root, &want));
    }
    if let Some(root) = &roots.opencode {
        all.extend(opencode::list(root, &want));
    }
    for (name, root) in &roots.others {
        if let Some(found) = agent(name) {
            all.extend((found.list)(root, &want));
        }
    }
    all.sort_by(|a, b| b.last_used.cmp(&a.last_used).then_with(|| (&a.agent, &a.id).cmp(&(&b.agent, &b.id))));
    all
}

/// Claude session `id` of `folder` when its file exists but is blank (empty or whitespace only), which `list` skips.
pub fn blank_claude_session(folder: &str, id: &str, roots: &Roots) -> Option<PathBuf> {
    claude::blank_session(roots.claude.as_ref()?, &normal(folder), id)
}

/// The newest session of `name` in `folder` used at or after `since_ms`, that `taken` does not refuse.
pub(crate) fn newest_since(name: &str, folder: &str, since_ms: u64, taken: &dyn Fn(&str) -> bool) -> Option<String> {
    let found = agent(name)?;
    let root = (found.root)(&|n| std::env::var(n).ok())?;
    let all = (found.list)(&root, &normal(folder));
    all.into_iter().filter(|s| s.last_used >= since_ms && !taken(&s.id)).max_by_key(|s| s.last_used).map(|s| s.id)
}

/// The end of Claude session `id` that ran in `folder`: its last `max` bytes, whole lines.
pub(crate) fn claude_tail(folder: &str, id: &str, max: u64) -> Option<String> {
    let root = claude::root(&|n| std::env::var(n).ok())?;
    claude::session_tail(&root, &normal(folder), id, max)
}

/// Whether a path is a Windows one: a drive letter or a `\\server` share.
fn windows(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || path.starts_with(r"\\")
}

/// A folder as compared: `\\?\` dropped, `.` and `..` resolved, no trailing
/// separator; Windows paths with `\` and lowercase, as Windows compares them.
pub fn normal(path: &str) -> String {
    let path = match path.strip_prefix(r"\\?\") {
        Some(rest) => rest.strip_prefix(r"UNC\").map_or_else(|| rest.to_string(), |share| format!(r"\\{share}")),
        None => path.to_string(),
    };
    let drive = windows(&path) && !path.starts_with(r"\\");
    let (path, sep) = if windows(&path) { (path.replace('/', r"\").to_lowercase(), '\\') } else { (path, '/') };
    let lead = &path[..path.len() - path.trim_start_matches(sep).len()];
    let mut parts: Vec<&str> = Vec::new();
    for part in path[lead.len()..].split(sep) {
        match part {
            "" | "." => {}
            // Never above the drive.
            ".." if parts.len() > usize::from(drive) => {
                parts.pop();
            }
            ".." => {}
            _ => parts.push(part),
        }
    }
    let mut out = format!("{lead}{}", parts.join(&sep.to_string()));
    if drive && parts.len() == 1 {
        out.push('\\');
    }
    out
}

/// A store file that is left out: said in debug builds, never an error.
fn skipped(path: &Path, why: impl std::fmt::Display) {
    if cfg!(debug_assertions) {
        eprintln!("core: sessions: skipped {}: {why}", path.display());
    }
}

/// What a store folder really holds: links and junctions are skipped.
fn entries(dir: &Path) -> impl Iterator<Item = (DirEntry, std::fs::FileType)> + use<> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| {
        let kind = e.file_type().ok()?;
        if kind.is_symlink() {
            skipped(&e.path(), "a link");
            return None;
        }
        Some((e, kind))
    })
}

fn dirs(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    entries(dir).filter(|(_, kind)| kind.is_dir()).map(|(e, _)| e.path())
}

fn files<'a>(dir: &Path, extension: &'a str) -> impl Iterator<Item = PathBuf> + use<'a> {
    entries(dir)
        .filter(|(_, kind)| kind.is_file())
        .map(|(e, _)| e.path())
        .filter(move |p| p.extension().is_some_and(|x| x == extension))
}

fn open(path: &Path) -> Option<(File, Metadata)> {
    match File::open(path).and_then(|f| f.metadata().map(|meta| (f, meta))) {
        Ok(opened) => Some(opened),
        Err(e) => {
            skipped(path, e);
            None
        }
    }
}

/// The first `max` bytes.
fn head(path: &Path, file: &mut File, max: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    match file.by_ref().take(max).read_to_end(&mut bytes) {
        Ok(_) => Some(bytes),
        Err(e) => {
            skipped(path, e);
            None
        }
    }
}

/// The last `max` bytes of a file `len` long, from the first whole line in them.
fn tail(path: &Path, file: &mut File, len: u64, max: u64) -> Option<Vec<u8>> {
    let start = len.saturating_sub(max);
    if let Err(e) = file.seek(SeekFrom::Start(start)) {
        skipped(path, e);
        return None;
    }
    let mut bytes = head(path, file, max)?;
    if start > 0 {
        let cut = bytes.iter().position(|&c| c == b'\n').map_or(bytes.len(), |i| i + 1);
        bytes.drain(..cut);
    }
    Some(bytes)
}

/// The lines that are whole JSON; a cut or broken line is left out.
fn json_lines(bytes: &[u8]) -> Vec<serde_json::Value> {
    bytes.split(|&c| c == b'\n').filter_map(|line| serde_json::from_slice(line).ok()).collect()
}

fn modified_ms(meta: &Metadata) -> u64 {
    let since = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    since.map_or(0, |d| d.as_millis() as u64)
}

/// A title fit for a list: its first line, at most 120 characters.
fn title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(line.chars().take(120).collect())
}
