//! `file.read`, `file.write`, `file.edit`: an agent's hands on files on the
//! machine that has them, whatever harness it runs in.

use crate::api::{Edit, FileAt, FileEditParams, FileReadParams, FileReadResult, FileResult, FileWriteParams};
use crate::rpc::RpcError;
use std::path::{Path, PathBuf};

/// Raw bytes one read gives or one write takes (inline in one message).
pub const MAX_BYTES: usize = 8 << 20;
/// Files read whole for read and edit.
const MAX_FILE: u64 = 64 << 20;

pub fn read(p: FileReadParams, from_afar: bool) -> Result<FileReadResult, RpcError> {
    let path = resolve(&p.at, from_afar);
    let text = text_of(&path)?;
    lines(&text, p.offset.unwrap_or(1), p.limit.unwrap_or(usize::MAX), MAX_BYTES)
}

pub fn write(p: FileWriteParams, from_afar: bool) -> Result<FileResult, RpcError> {
    let bytes = crate::put::decode(&p.data).ok_or_else(|| RpcError::invalid_params("data is not base64"))?;
    if bytes.len() > MAX_BYTES {
        return Err(RpcError::invalid_params(format!("at most {} MB per write", MAX_BYTES >> 20)));
    }
    let path = resolve(&p.at, from_afar);
    swap_in(&path, &bytes)
}

pub fn edit(p: FileEditParams, from_afar: bool) -> Result<FileResult, RpcError> {
    let path = resolve(&p.at, from_afar);
    let edited = apply(&text_of(&path)?, &p.edits)?;
    swap_in(&path, edited.as_bytes())
}

/// Relative paths start at `cwd`, as exec's programs do.
fn resolve(at: &FileAt, from_afar: bool) -> PathBuf {
    Path::new(&crate::exec::folder(at.cwd.as_deref(), from_afar)).join(&at.path)
}

fn io(path: &Path, e: std::io::Error) -> RpcError {
    match e.kind() {
        std::io::ErrorKind::NotFound => {
            RpcError::new("not_found", format!("no file {}", path.display()), "check the path, or h0x-core exec ls")
        }
        _ => RpcError::new("io", format!("{}: {e}", path.display()), ""),
    }
}

/// A regular file's text: a pipe or device could block or never end.
fn text_of(path: &Path) -> Result<String, RpcError> {
    use std::io::Read;
    // Checked before opening: opening a pipe already waits for a writer.
    if !std::fs::metadata(path).map_err(|e| io(path, e))?.is_file() {
        return Err(RpcError::invalid_params(format!("{} is not a regular file", path.display())));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| io(path, e))?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io(path, e))?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(RpcError::invalid_params(format!("{} is over {} MB", path.display(), MAX_FILE >> 20)));
    }
    String::from_utf8(bytes).map_err(|_| {
        RpcError::new("not_text", format!("{} is not UTF-8 text", path.display()), "for bytes: h0x-core exec cat")
    })
}

/// Lines `first..` of `text`, at most `limit` of them and `max` bytes as
/// JSON (whole lines; a control character takes six), so a reply always
/// fits in a frame.
fn lines(text: &str, first: usize, limit: usize, max: usize) -> Result<FileReadResult, RpcError> {
    let total = text.split_inclusive('\n').count();
    if first == 0 || (first > total && first > 1) {
        return Err(RpcError::invalid_params(format!("offset {first}: the file has {total} lines")));
    }
    let json_len =
        |line: &str| line.len() + 5 * line.bytes().filter(|b| *b < 0x20 || *b == b'"' || *b == b'\\').count();
    let (mut out, mut size) = (String::new(), 0);
    for line in text.split_inclusive('\n').skip(first - 1).take(limit) {
        size += json_len(line);
        if size > max {
            break;
        }
        out.push_str(line);
    }
    let given = out.split_inclusive('\n').count();
    if given == 0 && limit > 0 && first <= total {
        return Err(RpcError::invalid_params(format!("line {first} is over {} MB", max >> 20)));
    }
    Ok(FileReadResult { text: out, first, last: first + given - 1, lines: total })
}

/// All edits, each found exactly once in `text` as it is, or none.
fn apply(text: &str, edits: &[Edit]) -> Result<String, RpcError> {
    if edits.is_empty() {
        return Err(RpcError::invalid_params("no edits"));
    }
    let which = |i: usize| if edits.len() == 1 { "the old text".to_string() } else { format!("edit {}", i + 1) };
    let failed = |message: String, hint: &str| RpcError::new("edit_failed", message, hint);
    let mut spans = Vec::new();
    for (i, e) in edits.iter().enumerate() {
        if e.old.is_empty() {
            return Err(RpcError::invalid_params(format!("{}: old is empty", which(i))));
        }
        match found(text, &e.old) {
            (_, 0) => return Err(failed(format!("{} is not in the file", which(i)), "read it again: exact text")),
            (at, 1) => spans.push((at, at + e.old.len(), i)),
            (_, n) => return Err(failed(format!("{} is in the file {n} times", which(i)), "add lines around it")),
        }
    }
    spans.sort();
    if let Some(w) = spans.windows(2).find(|w| w[1].0 < w[0].1) {
        return Err(failed(format!("edits {} and {} overlap", w[0].2 + 1, w[1].2 + 1), "make them one edit"));
    }
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (start, end, i) in spans {
        out.push_str(&text[done..start]);
        out.push_str(&edits[i].new);
        done = end;
    }
    out.push_str(&text[done..]);
    Ok(out)
}

/// Where `old` first starts in `text`, and how often it is there, overlapping
/// finds too (`aa` is twice in `aaa`).
fn found(text: &str, old: &str) -> (usize, usize) {
    let step = old.chars().next().map_or(1, char::len_utf8);
    let (mut first, mut n, mut from) = (0, 0, 0);
    while let Some(at) = text[from..].find(old) {
        if n == 0 {
            first = from + at;
        }
        n += 1;
        from += at + step;
    }
    (first, n)
}

/// The file a write lands in: through symlinks, even to a target not there yet.
fn through_links(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::read_link(&path) {
            Ok(to) => path = path.parent().map_or(to.clone(), |dir| dir.join(&to)),
            Err(_) => break,
        }
    }
    path
}

/// Writes beside the file and renames it in: a reader sees old or new, never
/// half. Through a symlink to its target; an existing file keeps its mode, owner and access list.
fn swap_in(path: &Path, bytes: &[u8]) -> Result<FileResult, RpcError> {
    let path = through_links(path);
    let dir = path.parent().ok_or_else(|| RpcError::invalid_params("a file, not a folder"))?;
    std::fs::create_dir_all(dir).map_err(|e| io(dir, e))?;
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.{}.h0x-core", crate::platform::random_hex()));
    let mode = std::fs::metadata(&path).ok().map(|m| m.permissions());
    let mut new = std::fs::OpenOptions::new();
    new.write(true).create_new(true);
    // Others never see the new content before it has the old file's mode.
    #[cfg(unix)]
    if mode.is_some() {
        std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
    }
    #[cfg(windows)]
    if mode.is_some() {
        use windows_sys::Win32::{Foundation::GENERIC_WRITE, Storage::FileSystem::WRITE_DAC};
        std::os::windows::fs::OpenOptionsExt::access_mode(&mut new, GENERIC_WRITE | WRITE_DAC);
    }
    let written = new
        .open(&tmp)
        .and_then(|mut f| {
            if mode.is_some() {
                crate::platform::keep_access(&path, &f)?;
            }
            std::io::Write::write_all(&mut f, bytes)
        })
        .and_then(|()| mode.map_or(Ok(()), |m| std::fs::set_permissions(&tmp, m)))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(io(&path, e));
    }
    Ok(FileResult { path: path.display().to_string(), bytes: bytes.len() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edits(pairs: &[(&str, &str)]) -> Vec<Edit> {
        pairs.iter().map(|(old, new)| Edit { old: old.to_string(), new: new.to_string() }).collect()
    }

    #[test]
    fn edits_each_match_once_in_the_original_and_never_overlap() {
        let text = "a b c\nd b e\n";
        assert_eq!(apply(text, &edits(&[("a", "A"), ("e\n", "E\n")])).unwrap(), "A b c\nd b E\n");
        assert_eq!(apply(text, &edits(&[("a", "b"), ("b c", "x")])).unwrap(), "b x\nd b e\n", "matched as it was");
        assert_eq!(apply("aaa", &edits(&[("aa", "X")])).unwrap_err().message, "the old text is in the file 2 times");
        let kind = |pairs: &[(&str, &str)]| {
            let e = apply(text, &edits(pairs)).unwrap_err();
            (e.kind, e.message)
        };
        assert_eq!(kind(&[("z", "")]), ("edit_failed".into(), "the old text is not in the file".into()));
        assert_eq!(kind(&[("a", "A"), (" b ", "")]), ("edit_failed".into(), "edit 2 is in the file 2 times".into()));
        assert_eq!(kind(&[("a b", ""), ("b c", "")]), ("edit_failed".into(), "edits 1 and 2 overlap".into()));
        assert_eq!(kind(&[("", "x")]).0, "invalid_params");
    }

    #[cfg(windows)]
    #[test]
    fn a_replaced_file_keeps_its_access_list() {
        let dir = std::env::temp_dir().join(format!("h0x-core-files-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("own.txt");
        std::fs::write(&path, "old").unwrap();
        let icacls = |args: &[&str]| {
            let out = std::process::Command::new("icacls").arg(&path).args(args).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let inherited = icacls(&[]);
        swap_in(&path, b"new").unwrap();
        assert_eq!(icacls(&[]), inherited);
        // Full control for the owner alone, nothing inherited.
        icacls(&["/inheritance:r", "/grant:r", "*S-1-3-4:F"]);
        let own = icacls(&[]);
        swap_in(&path, b"newer").unwrap();
        assert_eq!(icacls(&[]), own);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "newer");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reads_give_whole_lines_from_an_offset_within_a_byte_cap() {
        let r = lines("1\n2\n3\n4", 2, 2, 100).unwrap();
        assert_eq!((r.text.as_str(), r.first, r.last, r.lines), ("2\n3\n", 2, 3, 4));
        let r = lines("1\n2\n3\n4", 1, usize::MAX, 15).unwrap();
        assert_eq!((r.text.as_str(), r.last), ("1\n2\n", 2), "cut at a line");
        let r = lines("1\n\u{1}\n", 1, usize::MAX, 9).unwrap();
        assert_eq!(r.text, "1\n", "its JSON size counts: \\u0001\\n is 12 bytes");
        assert_eq!(lines("\u{1}\u{1}\n", 1, usize::MAX, 9).err().map(|e| e.kind), Some("invalid_params".into()));
        let r = lines("", 1, usize::MAX, 100).unwrap();
        assert_eq!((r.text.as_str(), r.first, r.last, r.lines), ("", 1, 0, 0));
        assert_eq!(lines("1\n", 3, 1, 100).err().map(|e| e.kind), Some("invalid_params".into()));
    }

    #[cfg(windows)]
    #[test]
    fn read_only_files_linked_targets_and_new_files_have_the_rights_they_should() {
        let dir = std::env::temp_dir().join(format!("h0x-core-files-{}", crate::platform::random_hex()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        // Its access list without the path in front of it.
        let rights = |path: &Path| {
            let out = std::process::Command::new("icacls").arg(path).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let shown = String::from_utf8_lossy(&out.stdout).replace(&path.display().to_string(), "");
            shown.split_whitespace().map(String::from).collect::<Vec<_>>()
        };
        let owner_only = |path: &Path| {
            let args = ["/inheritance:r", "/grant:r", "*S-1-3-4:F"];
            assert!(std::process::Command::new("icacls").arg(path).args(args).output().unwrap().status.success());
        };
        let read_only = |path: &Path| std::fs::metadata(path).unwrap().permissions().readonly();

        let fixed = real.join("fixed.txt");
        std::fs::write(&fixed, "old").unwrap();
        owner_only(&fixed);
        let mut attributes = std::fs::metadata(&fixed).unwrap().permissions();
        attributes.set_readonly(true);
        std::fs::set_permissions(&fixed, attributes).unwrap();
        let own = rights(&fixed);
        // Windows itself refuses to replace it.
        let holds = if swap_in(&fixed, b"new").is_ok() { "new" } else { "old" };
        assert_eq!((std::fs::read_to_string(&fixed).unwrap().as_str(), read_only(&fixed)), (holds, true));
        assert_eq!(rights(&fixed), own);

        // Windows allows file links only to some users; a junction to the folder goes for everyone.
        let (target, link, junction) = (real.join("target.txt"), dir.join("link.txt"), dir.join("junction"));
        std::fs::write(&target, "old").unwrap();
        owner_only(&target);
        let made =
            std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&junction).arg(&real).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        for through in [junction.join("target.txt")].into_iter().chain(linked.then(|| link.clone())) {
            let text = through.display().to_string();
            swap_in(&through, text.as_bytes()).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
            assert_eq!(rights(&target), own, "{text}");
        }
        assert!(!linked || link.is_symlink(), "the link stays a link");

        let (plain, new) = (real.join("plain.txt"), real.join("new.txt"));
        std::fs::write(&plain, "").unwrap();
        swap_in(&new, b"x").unwrap();
        assert_eq!(rights(&new), rights(&plain), "as the folder gives them");
        assert_eq!(std::fs::read_dir(&real).unwrap().count(), 4, "no temporary file left");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_keeps_its_mode_and_group_also_in_a_folder_that_sets_another() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
        let dir = std::env::temp_dir().join(format!("h0x-core-files-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut groups = [0; 64];
        let n = unsafe { libc::getgroups(64, groups.as_mut_ptr()) }.max(0) as usize;
        let own = unsafe { libc::getegid() };
        // With one group only, the folder's is the file's.
        let other = groups[..n].iter().copied().find(|g| *g != own && chown(&dir, None, Some(*g)).is_ok());
        let folder = other.unwrap_or(own);
        chown(&dir, None, Some(folder)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o2770)).unwrap();
        let file = dir.join("file");
        for mode in [0o444, 0o640, 0o600, 0o2755, 0o777] {
            let _ = std::fs::remove_file(&file);
            std::fs::write(&file, "old").unwrap();
            chown(&file, None, Some(own)).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            swap_in(&file, b"new").unwrap();
            let now = std::fs::metadata(&file).unwrap();
            assert_eq!((now.mode() & 0o7777, now.gid()), (mode, own), "{mode:o}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        }
        swap_in(&dir.join("new"), b"x").unwrap();
        assert_eq!(std::fs::metadata(dir.join("new")).unwrap().gid(), folder, "a new file is the folder's");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no temporary file left");
        let _ = std::fs::remove_dir_all(dir);
    }
}
