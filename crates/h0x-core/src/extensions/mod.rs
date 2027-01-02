//! Skills, plugins and MCP servers that Claude Code or Codex would load: finding them and telling
//! whether their contents are still the ones the person allowed. Reads files only; starts nothing.

pub mod agents;
pub mod calls;
pub mod check;
pub mod clean;
pub mod codex;
pub mod decisions;
pub mod digest;
pub mod kept;
pub mod launch;
pub mod mcp;
pub mod plugins;
mod project;
pub mod report;
pub mod skills;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const READERS: usize = 4;
/// The place of an MCP server that is used but that no file names.
pub const UNSEEN: &str = "not found in any file";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Skill,
    Plugin,
    Mcp,
    Agent,
    /// The parts of a project's settings that start something.
    Project,
}

/// Which agent loads an item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    #[default]
    Claude,
    Codex,
    Both,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
            Agent::Both => "Claude Code and Codex",
        }
    }

    pub fn is_claude(&self) -> bool {
        *self == Agent::Claude
    }

    pub fn with(self, other: Agent) -> Agent {
        if self == other { self } else { Agent::Both }
    }
}

/// Where one launch of Claude Code looks. The launcher fills it in and hands it to the hook.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Places {
    pub home: PathBuf,
    /// `CLAUDE_CONFIG_DIR`, if set; else Claude uses `<home>/.claude` and `<home>/.claude.json`.
    #[serde(default)]
    pub config_dir: Option<PathBuf>,
    /// `CLAUDE_CODE_PLUGIN_CACHE_DIR`, if set.
    #[serde(default)]
    pub plugin_root: Option<PathBuf>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub add_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub plugin_dirs: Vec<PathBuf>,
    /// Values of `--mcp-config`: each a file or JSON text.
    #[serde(default)]
    pub mcp_configs: Vec<String>,
}

/// What the launcher hands to the hook. The paths ride along because a project's settings can change
/// the environment of a hook, and with it where the core looks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Launch {
    pub places: Places,
    pub config: PathBuf,
    pub state: PathBuf,
}

impl Places {
    /// Claude's folder: skills, commands and plugins are below it.
    pub fn claude(&self) -> PathBuf {
        self.config_dir.clone().unwrap_or_else(|| self.home.join(".claude"))
    }

    /// The file with the personal MCP servers.
    pub fn claude_json(&self) -> PathBuf {
        self.config_dir.as_ref().unwrap_or(&self.home).join(".claude.json")
    }
}

/// What an item's fingerprint is made of.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Folder(PathBuf),
    File(PathBuf),
    /// Text (an MCP server's entry) and the files it names.
    Text {
        text: String,
        files: Vec<PathBuf>,
    },
    /// A server whose files are still being looked for.
    Waiting(mcp::Waiting),
    /// A project file that can't be used, and why.
    Unread(String),
}

/// The names by which Claude Code's settings switch an item off.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Names {
    /// Keys of `skillOverrides`.
    pub skills: Vec<String>,
    /// Keys of `enabledPlugins`.
    pub plugins: Vec<String>,
    /// Entries of `deniedMcpServers`.
    pub servers: Vec<serde_json::Value>,
    /// Rules of `permissions.deny`.
    pub agents: Vec<String>,
    /// There if Codex loads the item.
    pub codex: Option<codex::Loads>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    /// The folder or config file it was found in, as `place_of` spells it.
    pub place: String,
    /// It came with a project folder, not from the person's own setup.
    pub project: bool,
    pub names: Names,
    pub source: Source,
}

impl Item {
    /// The same item at the same place, whatever its contents.
    pub fn key(&self) -> String {
        key_of(self.kind, &self.place, &self.name)
    }

    pub fn agent(&self) -> Agent {
        match &self.names.codex {
            None => Agent::Claude,
            Some(codex) if codex.only => Agent::Codex,
            Some(_) => Agent::Both,
        }
    }
}

fn key_of(kind: Kind, place: &str, name: &str) -> String {
    let kind = match kind {
        Kind::Skill => "skill",
        Kind::Plugin => "plugin",
        Kind::Mcp => "mcp",
        Kind::Agent => "agent",
        Kind::Project => "project",
    };
    format!("{kind}|{place}|{name}")
}

/// Everything found, and what could not be read.
#[derive(Debug, Default)]
pub struct Found {
    pub items: Vec<Item>,
    /// One plain sentence each.
    pub notes: Vec<String>,
    /// A file with MCP servers could not be read: its servers are not in `items`.
    pub servers_unknown: bool,
}

/// One spelling for a path, however it was reached: links resolved, no `\\?\`, `/` separators.
/// A path that is not there keeps its own spelling.
pub fn place_of(path: &std::path::Path) -> String {
    let real =
        std::fs::canonicalize(path).or_else(|_| std::path::absolute(path)).unwrap_or_else(|_| path.to_path_buf());
    let text = real.to_string_lossy().replace('\\', "/");
    match text.strip_prefix("//?/UNC/") {
        Some(share) => format!("//{share}"),
        None => text.strip_prefix("//?/").map(str::to_owned).unwrap_or(text),
    }
}

/// `dir` and the folders above it, up to the top of its repository; without one, up to the drive's
/// top but never the home folder or above it.
pub fn project_folders(places: &Places) -> Vec<PathBuf> {
    let cwd = std::path::absolute(&places.cwd).unwrap_or_else(|_| places.cwd.clone());
    let mut folders = Vec::new();
    for dir in cwd.ancestors() {
        if dir != cwd && places.home.starts_with(dir) {
            break;
        }
        folders.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            break;
        }
    }
    folders
}

/// One item, its contents now, and whether it may run.
pub struct Looked {
    pub item: Item,
    pub digest: Result<digest::Digest, String>,
    pub verdict: decisions::Verdict,
}

/// Everything one launch would load, compared with the decisions in `state`.
pub struct Seen {
    pub items: Vec<Looked>,
    pub loaded: decisions::Loaded,
    pub notes: Vec<String>,
    pub servers_unknown: bool,
}

pub fn find(places: &Places) -> Found {
    let mut found = ask(places);
    mcp::settle(&mut found.items, Instant::now() + launch::LOOK_LIMIT);
    found
}

/// `find`, without waiting for the server look-ups it starts.
fn ask(places: &Places) -> Found {
    // Servers first, so that their look-ups run while the folders are walked.
    let mut servers = Found::default();
    mcp::find(places, &mut servers);
    let mut found = Found::default();
    skills::find(places, &mut found);
    plugins::find(places, &mut found);
    found.items.append(&mut servers.items);
    found.notes.append(&mut servers.notes);
    found.servers_unknown |= servers.servers_unknown;
    agents::find(places, &mut found);
    project::find(places, &mut found);
    found
}

/// With a `limit`, what is not read by then has `digest::LATE` for its digest.
/// The home folder as Claude Code finds it.
fn home() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name).filter(|home| !home.is_empty()).map(PathBuf::from).or_else(crate::skillscan::home_dir)
}

pub fn look(places: &Places, state: &std::path::Path, limit: Option<Duration>) -> Seen {
    let deadline = Instant::now() + limit.unwrap_or(launch::LOOK_LIMIT);
    let mut found = ask(places);
    mcp::settle(&mut found.items, deadline);
    // Reading has a limit of its own: a server that does not answer must not make the rest late.
    let mut seen = judge(found, state, limit);
    let items = &mut seen.items;
    // A name that an allowed item takes first is not switched off for one that may not run.
    let allowed: Vec<&Item> =
        items.iter().filter(|l| l.verdict == decisions::Verdict::Allowed).map(|l| &l.item).collect();
    let hidden: Vec<Vec<String>> = items
        .iter()
        .map(|l| match l.verdict {
            decisions::Verdict::Allowed => Vec::new(),
            _ => skills::hidden_names(places, &l.item, &allowed),
        })
        .collect();
    for (looked, hidden) in items.iter_mut().zip(hidden) {
        looked.item.names.skills.retain(|name| !hidden.contains(name));
    }
    seen
}

/// Each item of `found` with its contents now and its verdict.
fn judge(found: Found, state: &std::path::Path, limit: Option<Duration>) -> Seen {
    let loaded = decisions::load(state);
    let deadline = limit.map(|limit| Instant::now() + limit);
    let next = AtomicUsize::new(0);
    // Each reader takes the next item, so one huge item holds up only its own reader.
    let read = || {
        let mut read = Vec::new();
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = found.items.get(at) else { break read };
            // Blocked whatever it holds.
            let digest =
                if decisions::blocked(&loaded, item) { Err(String::new()) } else { codex::digest_of(item, deadline) };
            read.push((at, digest));
        }
    };
    let mut digests: Vec<_> = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..READERS.min(found.items.len())).map(|_| scope.spawn(read)).collect();
        readers.into_iter().flat_map(|r| r.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
    });
    digests.sort_by_key(|(at, _)| *at);
    let items: Vec<Looked> = found
        .items
        .into_iter()
        .zip(digests)
        .map(|(item, (_, digest))| {
            let verdict = decisions::verdict(&loaded, &item, &digest);
            Looked { item, digest, verdict }
        })
        .collect();
    Seen { items, loaded, notes: found.notes, servers_unknown: found.servers_unknown }
}
