//! Atomic no-overwrite backup of a path blocking a `--clobber` move.
//!
//! Both `wt switch --clobber` and `wt step relocate --clobber` need to move a
//! stale or blocking path aside before they can take its place. They share this
//! helper so the two paths behave identically: the backup name and the atomic
//! no-overwrite rename are defined once.
//!
//! # Why an atomic rename
//!
//! The backup name is only second-resolution (`.bak.<YYYYmmdd-HHMMSS>`), so an
//! `exists()` check followed by a rename would race: another process could
//! create that path in the gap. `rename_no_replace` closes the gap — an atomic
//! no-overwrite rename (`renameat2(RENAME_NOREPLACE)` on Linux,
//! `renameatx_np(RENAME_EXCL)` on macOS, `MoveFileExW` on Windows) that fails
//! closed rather than overwriting an existing backup. `std::fs::rename` silently
//! replaces an existing file or empty directory and cannot be used here. A name
//! collision is not fatal: the move counts up (`…-2`, `…-3`, …) until it lands
//! on a free name.
//!
//! # Filesystems without the atomic rename
//!
//! NFS, overlayfs, FUSE and older kernels answer that they cannot do it. There
//! the move checks the name and then renames, still reporting
//! [`std::io::ErrorKind::AlreadyExists`] on a collision. The small race window
//! only applies on those filesystems, and is preferable to failing the command.

use std::io;
use std::path::{Path, PathBuf};

use h0x_wt::path::format_path_for_display;

/// Rename that never replaces what already has the new name.
#[cfg(unix)]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;

    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => check_then_rename(from, to),
        result => Ok(result?),
    }
}

/// For filesystems and kernels that cannot refuse and rename in one step.
#[cfg(unix)]
fn check_then_rename(from: &Path, to: &Path) -> io::Result<()> {
    // Not `exists`: a broken link has the name too.
    match to.symlink_metadata() {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => std::fs::rename(from, to),
        Err(err) => Err(err),
    }
}

/// Rename that never replaces what already has the new name.
#[cfg(windows)]
#[allow(unsafe_code)]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let wide = |path: &Path| {
        let units = path.as_os_str().encode_wide();
        units.chain([0]).collect::<Vec<u16>>()
    };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated UTF-16 strings that outlive the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Generate a backup path for the given path with a timestamp suffix.
///
/// For paths with extensions: `file.txt` → `file.txt.bak.TIMESTAMP`
/// For paths without extensions: `foo` → `foo.bak.TIMESTAMP`
///
/// Returns an error for unusual paths without a file name (e.g., `/` or `..`).
fn generate_backup_path(path: &Path, suffix: &str) -> anyhow::Result<PathBuf> {
    let file_name = path.file_name().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot generate backup path for {}",
            format_path_for_display(path)
        )
    })?;

    if path.extension().is_none() {
        // Path has no extension (e.g., /repo/feature)
        Ok(path.with_file_name(format!("{}.bak.{suffix}", file_name.to_string_lossy())))
    } else {
        // Path has an extension (e.g., /repo.feature or /file.txt)
        Ok(path.with_extension(format!(
            "{}.bak.{suffix}",
            path.extension()
                .map(|e| e.to_string_lossy().to_string())
                .unwrap_or_default()
        )))
    }
}

/// Move `blocking_path` aside to a `.bak.<base_suffix>` sibling.
///
/// If that name is already taken — a same-second clobber, or a path that raced
/// in after planning — it counts up (`…-2`, `…-3`, …) until it finds a free
/// name. Every attempt is a no-overwrite rename, so an existing backup is never
/// overwritten; the move just lands on the next free name. Returns the
/// path the blocking directory was moved to.
///
/// `base_suffix` is a parameter rather than computed internally so tests can
/// pass a fixed value; [`back_up_clobbered_path_now`] is the production entry
/// point that derives the timestamp.
fn back_up_clobbered_path(blocking_path: &Path, base_suffix: &str) -> anyhow::Result<PathBuf> {
    // Count up until a free name is found. This cannot spin forever: a
    // directory holds finitely many entries, so some `-N` is always unused.
    let mut n: u64 = 1;
    loop {
        // First attempt uses the bare suffix; later ones disambiguate with -N.
        let suffix = if n == 1 {
            base_suffix.to_string()
        } else {
            format!("{base_suffix}-{n}")
        };
        let candidate = generate_backup_path(blocking_path, &suffix)?;
        match rename_no_replace(blocking_path, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(err) => {
                return Err(anyhow::Error::new(err).context(format!(
                    "Failed to move {} to {}",
                    format_path_for_display(blocking_path),
                    format_path_for_display(&candidate),
                )));
            }
        }
    }
}

/// Move `blocking_path` aside to a timestamped `.bak.<YYYYmmdd-HHMMSS>` sibling.
///
/// Wraps [`back_up_clobbered_path`] with the timestamp suffix computed at move
/// time, so the suffix reflects when the path is actually set aside. Returns the
/// path the blocking directory was moved to.
pub(crate) fn back_up_clobbered_path_now(blocking_path: &Path) -> anyhow::Result<PathBuf> {
    let timestamp_secs = h0x_wt::utils::epoch_now() as i64;
    let time = h0x_wt::datetime::utc_or_now(timestamp_secs);
    let base_suffix = format!(
        "{}{:02}{:02}-{:02}{:02}{:02}",
        time.year_text(),
        time.month,
        time.day,
        time.hour,
        time.minute,
        time.second
    );
    back_up_clobbered_path(blocking_path, &base_suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_backup_path_with_extension() {
        // Paths with extensions: file.txt -> file.txt.bak.TIMESTAMP
        let path = PathBuf::from("/tmp/repo.feature");
        let backup = generate_backup_path(&path, "20250101-000000").unwrap();
        assert_eq!(
            backup,
            PathBuf::from("/tmp/repo.feature.bak.20250101-000000")
        );

        let path = PathBuf::from("/tmp/file.txt");
        let backup = generate_backup_path(&path, "20250101-000000").unwrap();
        assert_eq!(backup, PathBuf::from("/tmp/file.txt.bak.20250101-000000"));
    }

    #[test]
    fn test_generate_backup_path_without_extension() {
        // Paths without extensions: foo -> foo.bak.TIMESTAMP
        let path = PathBuf::from("/tmp/repo/feature");
        let backup = generate_backup_path(&path, "20250101-000000").unwrap();
        assert_eq!(
            backup,
            PathBuf::from("/tmp/repo/feature.bak.20250101-000000")
        );

        let path = PathBuf::from("/tmp/mydir");
        let backup = generate_backup_path(&path, "20250101-000000").unwrap();
        assert_eq!(backup, PathBuf::from("/tmp/mydir.bak.20250101-000000"));
    }

    #[test]
    fn test_generate_backup_path_unusual_paths() {
        // Root path has no file name
        let path = PathBuf::from("/");
        assert!(generate_backup_path(&path, "20250101-000000").is_err());

        // Parent reference has no file name
        let path = PathBuf::from("..");
        assert!(generate_backup_path(&path, "20250101-000000").is_err());
    }

    #[test]
    fn test_back_up_clobbered_path_moves_to_fresh_suffix() {
        let temp = tempfile::tempdir().unwrap();
        let stale = temp.path().join("feature");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join("file"), "content").unwrap();

        let used = back_up_clobbered_path(&stale, "20250101-000000").unwrap();

        assert_eq!(used, temp.path().join("feature.bak.20250101-000000"));
        assert!(!stale.exists(), "stale path should be moved away");
        assert_eq!(
            std::fs::read_to_string(used.join("file")).unwrap(),
            "content"
        );
    }

    #[test]
    fn test_back_up_clobbered_path_falls_back_when_suffix_taken() {
        let temp = tempfile::tempdir().unwrap();
        let stale = temp.path().join("feature");
        std::fs::create_dir(&stale).unwrap();

        // The preferred backup name and its first -N variant are both taken.
        let taken = temp.path().join("feature.bak.20250101-000000");
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("keep"), "pre-existing").unwrap();
        std::fs::create_dir(temp.path().join("feature.bak.20250101-000000-2")).unwrap();

        let used = back_up_clobbered_path(&stale, "20250101-000000").unwrap();

        // Lands on -3; neither pre-existing backup is overwritten.
        assert_eq!(used, temp.path().join("feature.bak.20250101-000000-3"));
        assert!(!stale.exists());
        assert_eq!(
            std::fs::read_to_string(taken.join("keep")).unwrap(),
            "pre-existing"
        );
    }

    #[test]
    fn test_back_up_clobbered_path_errors_when_source_missing() {
        // A missing source fails the rename with a non-AlreadyExists error,
        // which surfaces (with the "Failed to move" context) rather than being
        // retried.
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("does-not-exist");
        let err = back_up_clobbered_path(&missing, "20250101-000000").unwrap_err();
        assert!(
            err.to_string().contains("Failed to move"),
            "expected wrapped error, got: {err}"
        );
    }

    #[test]
    fn test_back_up_clobbered_path_keeps_incrementing_past_many_collisions() {
        // There is no attempt cap: the move keeps counting up until a free
        // name is found, however many backups already exist.
        let temp = tempfile::tempdir().unwrap();
        let stale = temp.path().join("feature");
        std::fs::create_dir(&stale).unwrap();

        // Occupy the preferred name and the first 49 -N fallbacks (suffix "S").
        std::fs::create_dir(temp.path().join("feature.bak.S")).unwrap();
        for n in 2..=50 {
            std::fs::create_dir(temp.path().join(format!("feature.bak.S-{n}"))).unwrap();
        }

        let used = back_up_clobbered_path(&stale, "S").unwrap();

        assert_eq!(used, temp.path().join("feature.bak.S-51"));
        assert!(!stale.exists(), "stale path should be moved away");
    }

    #[test]
    fn test_back_up_clobbered_path_now_uses_timestamped_suffix() {
        let temp = tempfile::tempdir().unwrap();
        let stale = temp.path().join("feature");
        std::fs::create_dir(&stale).unwrap();

        let used = back_up_clobbered_path_now(&stale).unwrap();

        let name = used.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("feature.bak."),
            "expected timestamped backup name, got: {name}"
        );
        assert!(!stale.exists(), "stale path should be moved away");
    }

    #[test]
    fn back_up_never_writes_over_what_already_has_the_name() {
        for source_is_dir in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("feature");
            if source_is_dir {
                std::fs::create_dir(&source).unwrap();
                std::fs::write(source.join("inside"), "mine").unwrap();
            } else {
                std::fs::write(&source, "mine").unwrap();
            }
            std::fs::write(temp.path().join("feature.bak.S"), "file").unwrap();
            std::fs::create_dir(temp.path().join("feature.bak.S-2")).unwrap();
            std::fs::create_dir(temp.path().join("feature.bak.S-3")).unwrap();
            std::fs::write(temp.path().join("feature.bak.S-3").join("keep"), "full").unwrap();
            std::fs::write(temp.path().join("feature.bak.S-4"), "").unwrap();

            let used = back_up_clobbered_path(&source, "S").unwrap();

            assert_eq!(used, temp.path().join("feature.bak.S-5"));
            assert!(!source.exists());
            let moved = if source_is_dir {
                used.join("inside")
            } else {
                used
            };
            assert_eq!(std::fs::read_to_string(moved).unwrap(), "mine");
            let read = |name: &str| std::fs::read_to_string(temp.path().join(name)).unwrap();
            assert_eq!(read("feature.bak.S"), "file");
            assert_eq!(read("feature.bak.S-3/keep"), "full");
            assert_eq!(read("feature.bak.S-4"), "");
            assert!(temp.path().join("feature.bak.S-2").is_dir());
        }
    }

    #[test]
    fn back_up_counts_past_a_broken_link_and_moves_one_itself() {
        let temp = tempfile::tempdir().unwrap();
        let gone = temp.path().join("gone");
        let link = |name: &str| {
            let at = temp.path().join(name);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&gone, &at).unwrap();
            // A junction, unlike a symlink, needs no special rights.
            #[cfg(windows)]
            assert!(
                std::process::Command::new("cmd")
                    .args(["/c", "mklink", "/J"])
                    .args([&at, &gone])
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            assert!(!at.exists() && at.symlink_metadata().is_ok());
            at
        };
        let source = link("feature");
        let taken = link("feature.bak.S");

        let used = back_up_clobbered_path(&source, "S").unwrap();

        assert_eq!(used, temp.path().join("feature.bak.S-2"));
        assert!(source.symlink_metadata().is_err());
        for path in [taken, used] {
            assert!(std::fs::read_link(&path).unwrap().ends_with("gone"));
        }
    }

    #[test]
    fn back_up_handles_spaces_and_letters_beyond_ascii() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("my é 日本.txt");
        std::fs::write(&source, "mine").unwrap();

        let used = back_up_clobbered_path(&source, "S").unwrap();

        assert_eq!(used, temp.path().join("my é 日本.txt.bak.S"));
        assert_eq!(std::fs::read_to_string(used).unwrap(), "mine");
    }

    #[cfg(windows)]
    #[test]
    fn back_up_reports_a_file_in_use_and_leaves_it() {
        use std::os::windows::fs::OpenOptionsExt;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("feature");
        std::fs::write(&source, "mine").unwrap();
        let in_use = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&source)
            .unwrap();

        let err = back_up_clobbered_path(&source, "S").unwrap_err();
        drop(in_use);

        assert!(err.to_string().contains("Failed to move"), "{err}");
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "mine");
        assert!(!temp.path().join("feature.bak.S").exists());
    }

    #[test]
    fn back_up_name_holds_the_utc_time() {
        // `20250101-000000`, from the same clock as the ISO 8601 text.
        let now = || {
            let iso = h0x_wt::utils::now_iso8601();
            iso.replace(['-', ':', 'Z'], "").replace('T', "-")
        };
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("feature");
        std::fs::create_dir(&source).unwrap();

        let before = now();
        let used = back_up_clobbered_path_now(&source).unwrap();
        let after = now();

        let name = used.file_name().unwrap().to_string_lossy().into_owned();
        let stamp = name.strip_prefix("feature.bak.").unwrap();
        assert_eq!(stamp.len(), before.len());
        assert!(
            (before.as_str()..=after.as_str()).contains(&stamp),
            "{stamp}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn check_then_rename_takes_a_free_name_only() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("feature");
        std::fs::write(&source, "content").unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, "kept").unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(temp.path().join("nowhere"), &link).unwrap();

        for taken in [&file, &link] {
            let err = check_then_rename(&source, taken).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "kept");
        assert!(link.is_symlink());

        let free = temp.path().join("free");
        check_then_rename(&source, &free).unwrap();
        assert_eq!(std::fs::read_to_string(free).unwrap(), "content");
        assert!(!source.exists());
    }
}
