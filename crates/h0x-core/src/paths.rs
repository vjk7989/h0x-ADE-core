//! Where a core lives (socket, holder socket, state, config) and how its
//! state files are read and written.

use crate::rpc::RpcError;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Where one core keeps its socket and state. `H0X_CORE_SESSION` names an isolated core.
pub struct Paths {
    pub socket: PathBuf,
    pub holder_socket: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Paths, RpcError> {
        Paths::from_env_for(true)
    }

    /// `from_env`; with `needs_core` false the socket paths are not checked for length: a command
    /// that never talks to the core (`safe status`) works wherever its state folder is.
    pub fn from_env_for(needs_core: bool) -> Result<Paths, RpcError> {
        let session = session(std::env::var("H0X_CORE_SESSION").ok())?;
        let xdg = |var: &str, fallback: PathBuf| {
            std::env::var_os(var).filter(|v| !v.is_empty()).map_or(fallback, PathBuf::from)
        };
        let (state_home, config_home) = crate::platform::data_dirs();
        let state = xdg("XDG_STATE_HOME", state_home).join("h0x-core").join(&session);
        let config = xdg("XDG_CONFIG_HOME", config_home).join("h0x-core").join("config.toml");
        // H0X_CORE_SOCKET, else `socket` in config, else the runtime dir. The holder sits beside it.
        let chosen = std::env::var_os("H0X_CORE_SOCKET")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| crate::config::load(&config).ok()?.socket.map(PathBuf::from));
        let (socket, holder_socket) = match chosen {
            Some(socket) => (socket.clone(), socket.with_extension("holder.sock")),
            None => {
                let socket = Paths::default_socket(&state);
                let holder = socket.with_extension("holder.sock");
                (socket, holder)
            }
        };
        // Holders listen on `<holder_socket minus .sock>.<id>.sock`: the longest path.
        let longest = holder_socket.as_os_str().len() + 1 + HOLDER_ID;
        let max = crate::platform::MAX_SOCKET_PATH;
        if needs_core && socket.as_os_str().len().max(longest) > max {
            return Err(RpcError::new(
                "usage",
                format!(
                    "the socket path for session {session:?} is too long here ({longest} bytes; this system allows {max})"
                ),
                "use a shorter H0X_CORE_SESSION (or socket in the config)",
            ));
        }
        Ok(Paths { socket, holder_socket, config, state })
    }

    /// The socket of the session whose state folder is `state`, when nothing names another.
    pub fn default_socket(state: &Path) -> PathBuf {
        // Where sockets go (Windows: the named pipe namespace), and their name prefix.
        let (run, prefix) = crate::platform::endpoints(state);
        run.join(format!("{prefix}{}.sock", state.file_name().unwrap_or_default().to_string_lossy()))
    }

    /// This core's shim folder (`shim::ensure` fills it); only its own terminals get it on PATH.
    pub fn bin_dir(&self) -> PathBuf {
        self.state.join("bin")
    }

    pub fn create_dirs(&self) -> std::io::Result<()> {
        use crate::platform::private_dir;
        private_dir(&self.state)?;
        private_dir(self.socket.parent().expect("socket has a parent"))?;
        private_dir(self.holder_socket.parent().expect("socket has a parent"))
    }
}

const READ_TRIES: u32 = 5;
const READ_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// A state file, or the empty default only when it doesn't exist yet: an
/// unreadable or broken one is an error, never silently replaced. Broken
/// content is `InvalidData`; a failed read (a locked file) is tried again briefly.
pub fn read_state<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    let at = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let mut tries = 1;
    let read = loop {
        match std::fs::read(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound && tries < READ_TRIES => {
                tries += 1;
                std::thread::sleep(READ_WAIT);
            }
            read => break read,
        }
    };
    match read {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, at(&e))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(io::Error::new(e.kind(), at(&e))),
    }
}

/// Files `read_or_put_aside` moved since this process started: (file, kept as).
static KEPT: std::sync::Mutex<Vec<(PathBuf, PathBuf)>> = std::sync::Mutex::new(Vec::new());

/// Where the last broken content of `path` was put, if it was since this process started.
pub(crate) fn kept_aside(path: &Path) -> Option<PathBuf> {
    let all = KEPT.lock().unwrap_or_else(|p| p.into_inner());
    all.iter().rfind(|(file, _)| file == path).map(|(_, kept)| kept.clone())
}

/// `read_state`, but broken content is put aside and the default returned. Any other error leaves the file alone.
pub(crate) fn read_or_put_aside<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match read_state(path) {
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            let kept = put_aside(path)?;
            let _ = writeln!(io::stderr(), "core: broken file kept as {}, starting empty: {e}", kept.display());
            KEPT.lock().unwrap_or_else(|p| p.into_inner()).push((path.to_path_buf(), kept));
            Ok(T::default())
        }
        read => read,
    }
}

/// Renames a broken file to the first free of `<file>.bad`, `<file>.bad-2`, ...
pub(crate) fn put_aside(path: &Path) -> io::Result<PathBuf> {
    let named = |suffix: String| {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(suffix);
        path.with_file_name(name)
    };
    let mut to = named(".bad".into());
    let mut n = 1;
    while to.symlink_metadata().is_ok() {
        n += 1;
        to = named(format!(".bad-{n}"));
    }
    std::fs::rename(path, &to)?;
    Ok(to)
}

/// Why a state file can't be used, and what a person can do about it.
pub(crate) fn advice(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
            "the disk is full. Free some space; it is tried again by itself.".into()
        }
        _ => format!(
            "{e}. Check that the disk works, that you may write to the folder and that no other program \
             (a virus scan, a backup) holds the file; it is tried again by itself."
        ),
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::OpenOptions::new().write(true).open(&tmp)?.sync_all()?;
    std::fs::rename(tmp, path)
}

/// `write_atomic` under a name no other writer shares (`<file>.<pid>.<n>.tmp`), for files several processes or
/// threads may write at once (the skill scan's cache and report). The temporary is removed when the write fails.
pub(crate) fn write_atomic_unique(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{}.tmp", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let tmp = path.with_file_name(name);
    let written = std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::OpenOptions::new().write(true).open(&tmp)?.sync_all())
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Hex digits in a holder's socket name.
pub const HOLDER_ID: usize = 8;

/// The session name goes into folder and pipe names. Spaces around it are
/// dropped (cmd's `set X=a & ...` keeps the one before `&`); characters a
/// path can't hold are refused.
fn session(raw: Option<String>) -> Result<String, RpcError> {
    let name = raw.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default");
    if name == "." || name == ".." || name.chars().any(|c| c.is_control() || r#"/\:*?"<>|"#.contains(c)) {
        return Err(RpcError::new(
            "usage",
            format!("H0X_CORE_SESSION {name:?} can't be a folder name"),
            "use letters, digits, - _ .",
        ));
    }
    Ok(name.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_missing_state_file_starts_fresh() {
        let dir = std::env::temp_dir().join(format!("h0x-core-state-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("unreadable.json")).unwrap();
        assert_eq!(super::read_state::<Vec<u32>>(&dir.join("missing.json")).unwrap(), Vec::<u32>::new());
        let err = super::read_state::<Vec<u32>>(&dir.join("unreadable.json")).unwrap_err();
        assert!(err.to_string().contains("unreadable.json"), "{err}");
        super::write_atomic(&dir.join("broken.json"), b"[1,").unwrap();
        assert!(super::read_state::<Vec<u32>>(&dir.join("broken.json")).is_err());
        super::write_atomic(&dir.join("ok.json"), b"[1,2]").unwrap();
        assert_eq!(super::read_state::<Vec<u32>>(&dir.join("ok.json")).unwrap(), [1, 2]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_broken_content_is_put_aside_and_every_copy_is_kept() {
        let dir = std::env::temp_dir().join(format!("h0x-core-aside-test-{}", std::process::id()));
        let file = dir.join("docs.json");
        std::fs::create_dir_all(&file).unwrap();
        assert!(super::read_or_put_aside::<Vec<u32>>(&file).is_err(), "it can't be read");
        assert!(file.is_dir() && !dir.join("docs.json.bad").exists(), "left where it is");
        std::fs::remove_dir(&file).unwrap();
        for (text, kept) in [("[1,", "docs.json.bad"), ("{}", "docs.json.bad-2"), ("", "docs.json.bad-3")] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(super::read_or_put_aside::<Vec<u32>>(&file).unwrap(), Vec::<u32>::new());
            assert_eq!(std::fs::read_to_string(dir.join(kept)).unwrap(), text);
        }
        assert_eq!(std::fs::read_to_string(dir.join("docs.json.bad")).unwrap(), "[1,", "the first copy stays");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_session_name_is_trimmed_and_must_fit_in_a_path() {
        let s = |raw: Option<&str>| super::session(raw.map(Into::into)).ok();
        assert_eq!(s(Some("smoke ")).as_deref(), Some("smoke"), "cmd's set keeps the space");
        assert_eq!(s(None).as_deref(), Some("default"));
        assert_eq!(s(Some("  ")).as_deref(), Some("default"));
        assert_eq!(s(Some("MyTest")).as_deref(), Some("MyTest"), "names that worked keep working");
        for bad in ["a/b", r"a\b", "a:b", "..", "a\tb"] {
            assert_eq!(s(Some(bad)), None, "{bad:?}");
        }
    }
}
