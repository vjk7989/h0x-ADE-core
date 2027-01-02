//! The fingerprint of one item: equal only for equal contents.

use super::{Source, mcp};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

const MAX_ENTRIES: usize = 10_000;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
/// The limits of the weaker fingerprint, which reads no contents.
const MAX_SEEN: usize = 200_000;
const MAX_SEEN_DEPTH: usize = 256;
const PARTIAL: &str = "sizes:";
pub const LATE: &str = "It was not read in time.";

pub struct Digest {
    pub value: String,
    /// Path with `/` separators to the sha256 hex of that entry.
    pub files: BTreeMap<String, String>,
}

impl Digest {
    /// Of names, sizes and dates only: the item is over a limit.
    pub fn is_partial(&self) -> bool {
        self.value.starts_with(PARTIAL)
    }
}

pub fn of(source: &Source) -> Result<Digest, String> {
    of_until(source, None)
}

/// `of`, given up with `LATE` at `deadline`.
pub fn of_until(source: &Source, deadline: Option<Instant>) -> Result<Digest, String> {
    walked(source, deadline, false)
}

/// `of_until` for what a server runs from.
pub fn of_server(source: &Source, deadline: Instant) -> Result<Digest, String> {
    walked(source, Some(deadline), true)
}

fn walked(source: &Source, deadline: Option<Instant>, server: bool) -> Result<Digest, String> {
    let mut sizes = Walk { sizes: true, deadline, server, ..Walk::default() };
    let end = match sizes.source(source) {
        Ok(()) if !sizes.over => {
            let mut walk = Walk { deadline, server, ..Walk::default() };
            match walk.source(source) {
                Ok(()) => return Ok(walk.digest(source)),
                end => end,
            }
        }
        seen => seen,
    };
    match end {
        Ok(()) | Err(Halt::Over) => Ok(sizes.digest(source)),
        Err(Halt::Late) => Err(LATE.to_owned()),
        Err(Halt::Bad(why)) => Err(why),
    }
}

pub fn changed(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) -> Vec<String> {
    let mut names: Vec<String> = old
        .iter()
        .filter(|(name, hash)| new.get(*name) != Some(*hash))
        .map(|(name, _)| name.clone())
        .chain(new.keys().filter(|name| !old.contains_key(*name)).cloned())
        .collect();
    names.sort();
    names
}

/// Why a walk ended early.
enum Halt {
    Over,
    Late,
    Bad(String),
}

impl From<String> for Halt {
    fn from(why: String) -> Halt {
        Halt::Bad(why)
    }
}

#[derive(Default)]
struct Walk {
    /// Read no contents: names, kinds, sizes, dates and link texts.
    sizes: bool,
    deadline: Option<Instant>,
    files: BTreeMap<String, String>,
    entries: usize,
    bytes: u64,
    /// Too big for the contents to be read.
    over: bool,
    /// A server's folder: the databases and logs in it change with every run.
    server: bool,
    /// The folders being walked, resolved: a link back into one of them is not walked again.
    open: Vec<PathBuf>,
}

impl Walk {
    fn source(&mut self, source: &Source) -> Result<(), Halt> {
        match source {
            Source::Folder(root) => {
                let meta = fs::symlink_metadata(root).map_err(|_| unread(root))?;
                if !fs::metadata(root).map_err(|_| unread(root))?.is_dir() {
                    return Err(Halt::Bad(format!("{} is not a folder.", root.display())));
                }
                if meta.is_symlink() {
                    let mut entry = Sha256::new();
                    link_text(root, &mut entry)?;
                    self.files.insert(".".to_owned(), hex(entry));
                }
                self.children(root, "", 1)?;
            }
            Source::File(path) => {
                if !fs::metadata(path).map_err(|_| unread(path))?.is_file() {
                    return Err(Halt::Bad(format!("{} is not a file.", path.display())));
                }
                let name = name_of(path.file_name().map_or(path.as_path(), Path::new))?;
                self.entry(path, name, 0)?;
            }
            Source::Waiting(_) => return Err(Halt::Late),
            Source::Unread(why) => return Err(Halt::Bad(why.clone())),
            Source::Text { files, .. } => {
                self.server = true;
                for path in files {
                    let mut name = name_of(path)?;
                    if cfg!(windows) {
                        name = name.replace('\\', "/");
                    }
                    match fs::symlink_metadata(path) {
                        Err(error) if is_missing(&error) => {
                            let mut entry = Sha256::new();
                            entry.update(b"missing");
                            self.files.insert(name, hex(entry));
                        }
                        _ => self.entry(path, name, 0)?,
                    }
                }
            }
        }
        Ok(())
    }

    fn digest(self, source: &Source) -> Digest {
        let mut value = Sha256::new();
        match source {
            // A waiting or unread one never gets here.
            Source::Folder(_) | Source::Waiting(_) | Source::Unread(_) => value.update(b"folder"),
            Source::File(_) => value.update(b"file"),
            Source::Text { text, .. } => {
                value.update(b"text");
                framed(&mut value, text.as_bytes());
            }
        }
        for (name, hash) in &self.files {
            framed(&mut value, name.as_bytes());
            framed(&mut value, hash.as_bytes());
        }
        if self.sizes {
            value.update((self.entries as u64).to_le_bytes());
            return Digest { value: format!("{PARTIAL}{}", hex(value)), files: BTreeMap::new() };
        }
        Digest { value: hex(value), files: self.files }
    }

    fn on_time(&self) -> Result<(), Halt> {
        match self.deadline {
            Some(deadline) if Instant::now() >= deadline => Err(Halt::Late),
            _ => Ok(()),
        }
    }

    fn entry(&mut self, path: &Path, name: String, depth: usize) -> Result<(), Halt> {
        self.on_time()?;
        self.entries += 1;
        self.over |= self.entries > MAX_ENTRIES || depth > MAX_DEPTH;
        if self.over && !self.sizes {
            return Err(Halt::Over);
        }
        if self.entries > MAX_SEEN {
            return Err(Halt::Bad(format!("It has more than {MAX_SEEN} files.")));
        }
        // Deeper would run out of stack.
        if depth > MAX_SEEN_DEPTH {
            return Err(Halt::Bad(format!("It has folders more than {MAX_SEEN_DEPTH} levels deep.")));
        }
        let mut meta = fs::symlink_metadata(path).map_err(|_| unread(path))?;
        let mut hash = Sha256::new();
        if meta.is_symlink() {
            link_text(path, &mut hash)?;
            meta = match fs::metadata(path) {
                Ok(target) => target,
                Err(error) if is_missing(&error) || is_loop(&error) => {
                    self.files.insert(name, hex(hash));
                    return Ok(());
                }
                Err(_) => return Err(Halt::Bad(unread(path))),
            };
        }
        if meta.is_file() {
            if self.sizes {
                self.bytes = self.bytes.saturating_add(meta.len());
                self.over |= self.bytes > MAX_BYTES;
                size_and_date(path, &meta, &mut hash)?;
            } else {
                self.file(path, &mut hash)?;
            }
            self.files.insert(name, hex(hash));
        } else if meta.is_dir() {
            hash.update(b"dir");
            let prefix = format!("{name}/");
            self.files.insert(name, hex(hash));
            self.children(path, &prefix, depth + 1)?;
        } else {
            return Err(Halt::Bad(format!("{} is not a file or a folder.", path.display())));
        }
        Ok(())
    }

    fn children(&mut self, folder: &Path, prefix: &str, depth: usize) -> Result<(), Halt> {
        let real = fs::canonicalize(folder).map_err(|_| unread(folder))?;
        if self.open.contains(&real) {
            return Ok(());
        }
        self.open.push(real);
        let mut found = Vec::new();
        for child in fs::read_dir(folder).map_err(|_| unread(folder))? {
            self.on_time()?;
            found.push(child.map_err(|_| unread(folder))?.file_name());
        }
        for file_name in found {
            let path = folder.join(&file_name);
            let name = name_of(Path::new(&file_name))?;
            if name == ".DS_Store" && is_finder_file(&path) {
                continue;
            }
            if self.server && mcp::records(&name) && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            self.entry(&path, format!("{prefix}{name}"), depth)?;
        }
        self.open.pop();
        Ok(())
    }

    fn file(&mut self, path: &Path, hash: &mut Sha256) -> Result<(), Halt> {
        let mut file = File::open(path).map_err(|_| unread(path))?;
        let meta: Metadata = file.metadata().map_err(|_| unread(path))?;
        let length = meta.len();
        self.bytes = self.bytes.saturating_add(length);
        if self.bytes > MAX_BYTES {
            return Err(Halt::Over);
        }
        hash.update(b"file");
        hash.update(length.to_le_bytes());
        let mut buffer = [0; 16 * 1024];
        let mut read = 0;
        // One read past the length is enough to see that a file grew.
        while read <= length {
            self.on_time()?;
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    hash.update(&buffer[..n]);
                    read += n as u64;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(Halt::Bad(unread(path))),
            }
        }
        if read != length {
            return Err(Halt::Bad(format!("{} changed while it was read.", path.display())));
        }
        Ok(())
    }
}

fn size_and_date(path: &Path, meta: &Metadata, hash: &mut Sha256) -> Result<(), String> {
    let time = meta.modified().map_err(|_| unread(path))?;
    let (sign, span) = match time.duration_since(UNIX_EPOCH) {
        Ok(span) => (b'+', span),
        Err(before) => (b'-', before.duration()),
    };
    hash.update(b"file");
    hash.update(meta.len().to_le_bytes());
    hash.update([sign]);
    hash.update(span.as_nanos().to_le_bytes());
    Ok(())
}

fn link_text(path: &Path, hash: &mut Sha256) -> Result<(), String> {
    let target = fs::read_link(path).map_err(|_| unread(path))?;
    hash.update(b"link");
    framed(hash, target.as_os_str().as_encoded_bytes());
    Ok(())
}

fn framed(hash: &mut Sha256, data: &[u8]) {
    hash.update((data.len() as u64).to_le_bytes());
    hash.update(data);
}

fn hex(hash: Sha256) -> String {
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Two names that are not text could otherwise end up as one.
fn name_of(path: &Path) -> Result<String, String> {
    path.to_str().map(str::to_owned).ok_or_else(|| format!("{} has a name that is not text.", path.display()))
}

fn unread(path: &Path) -> String {
    format!("{} couldn't be read.", path.display())
}

fn is_missing(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn is_loop(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    let code = libc::ELOOP;
    #[cfg(windows)]
    let code = windows_sys::Win32::Foundation::ERROR_CANT_RESOLVE_FILENAME as i32;
    error.raw_os_error() == Some(code)
}

fn is_finder_file(path: &Path) -> bool {
    let mut start = [0; 8];
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
        && File::open(path).and_then(|mut file| file.read_exact(&mut start)).is_ok()
        && start == *b"\0\0\0\x01Bud1"
}
