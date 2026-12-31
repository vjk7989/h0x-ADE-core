//! Bridge secrets (the Telegram token) in the OS secret store, not in a plain
//! file (ADR-064). Windows: a DPAPI blob in `<name>.dpapi` (current user only).
//! macOS: the login keychain through `security -i`, the secret on stdin.
//! Linux: `secret-tool` (libsecret), the secret on stdin; without it, or without
//! a running keyring, a 0600 file `<name>` and one warning per process. Once a
//! secret is in the keyring an empty `<name>.keyring` says so, and a missing
//! `secret-tool`, or one that finds nothing, is then an error.
//! An entry is tied to the bridge folder, so scratch homes never meet real ones.
//! A legacy plaintext `<name>` is moved into the store on first read. A value
//! that only reached the file is marked `<name>.newer` and outranks the store.

use super::Bridge;
use std::io;

fn read_file(path: &std::path::Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn remove_file(path: &std::path::Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn check(name: &str) -> io::Result<()> {
    if name.is_empty() {
        return Err(io::Error::other("a secret needs a name"));
    }
    Ok(())
}

pub(super) fn get(b: &Bridge, name: &str) -> io::Result<Option<Vec<u8>>> {
    check(name)?;
    let path = b.dir.join(name);
    let newer = b.dir.join(newer(name));
    if newer.exists()
        && let Some(value) = read_file(&path)?
    {
        if imp::put(b, name, &value).unwrap_or(false) {
            remove_file(&path)?;
            remove_file(&newer)?;
        }
        return Ok(Some(value));
    }
    match imp::get(b, name) {
        Ok(Some(value)) => {
            remove_file(&path)?; // the store wins; no plaintext may linger
            return Ok(Some(value));
        }
        Ok(None) => {}
        // A store that is there but unusable (locked, hung, failing) is not "no
        // secret": only the owner-only file it may have been kept in answers,
        // else the caller hears the error and must not make a new secret.
        Err(e) => return read_file(&path)?.map(Some).ok_or(e),
    }
    // A plaintext file from before the store (or the no-store fallback): move it in.
    let Some(value) = read_file(&path)? else { return Ok(None) };
    if imp::put(b, name, &value).unwrap_or(false) {
        remove_file(&path)?;
    }
    Ok(Some(value))
}

/// Stores `value`; a plaintext `<name>` file is only left when the OS store is unusable.
pub(super) fn put(b: &Bridge, name: &str, value: &[u8]) -> io::Result<()> {
    check(name)?;
    crate::platform::private_dir(&b.dir)?;
    let (path, newer) = (b.dir.join(name), b.dir.join(newer(name)));
    // A file left from before gets the new value first, so a crash below cannot bring the old one back.
    if path.exists() || newer.exists() {
        b.write_private(name, value).map_err(|e| io::Error::other(e.message))?;
        b.write_private(&self::newer(name), b"").map_err(|e| io::Error::other(e.message))?;
    }
    if imp::put(b, name, value)? {
        remove_file(&path)?;
        remove_file(&newer)?;
    }
    Ok(())
}

/// The empty file that says the file `<name>` holds a later value than the store.
fn newer(name: &str) -> String {
    format!("{name}.newer")
}

/// True once this process had to keep a secret in the owner-only file because
/// the OS store was unusable. The CLI shows it; the library prints nothing.
pub(super) fn fell_back() -> bool {
    FELL_BACK.load(std::sync::atomic::Ordering::Relaxed)
}

static FELL_BACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the keychain read-back proves the write: exactly what was written.
#[cfg(any(target_os = "macos", test))]
fn verified(written: &str, read_back: Option<String>) -> bool {
    read_back.as_deref() == Some(written)
}

/// The owner-only file used when the OS store is unusable (no `secret-tool`,
/// no keyring, a locked or absent keychain, a tool that hangs).
#[cfg(unix)]
fn file_instead(b: &Bridge, name: &str, value: &[u8]) -> io::Result<bool> {
    FELL_BACK.store(true, std::sync::atomic::Ordering::Relaxed);
    // The note first: a crash in between must not let the store win over the new value.
    b.write_private(&newer(name), b"").map_err(|e| io::Error::other(e.message))?;
    b.write_private(name, value).map_err(|e| io::Error::other(e.message))?;
    Ok(false)
}

/// Removes the secret and any plaintext file; whether anything was there,
/// found without decrypting it.
pub(super) fn del(b: &Bridge, name: &str) -> io::Result<bool> {
    check(name)?;
    let path = b.dir.join(name);
    let existed = imp::del(b, name)?;
    let file = path.exists();
    remove_file(&path)?;
    remove_file(&b.dir.join(newer(name)))?;
    Ok(existed || file)
}

/// The `security` / `secret-tool` account for `name` in this bridge folder.
#[cfg(unix)]
fn account(b: &Bridge, name: &str) -> io::Result<String> {
    let account = format!("{}/{name}", b.dir.display());
    if account.chars().any(char::is_control) {
        return Err(io::Error::other("the bridge folder name has control characters"));
    }
    Ok(account)
}

/// How long a `security` / `secret-tool` call may take before it counts as unusable.
#[cfg(unix)]
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Runs `program` with `input` on stdin; its stdout when it exits 0.
/// `Ok(None)` for exit code `not_found`. Errors never carry the output.
/// A tool that outlives [`TIMEOUT`] is killed and is an error.
#[cfg(unix)]
fn run(program: &str, args: &[&str], input: &[u8], not_found: i32) -> io::Result<Option<Vec<u8>>> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let mut child =
        Command::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let _ = stdin.write_all(input); // a tool that exits early is judged by its status
    drop(stdin);
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = std::time::Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(format!("{program} did not answer")));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let stdout = reader.join().unwrap_or_default();
    match status.code() {
        Some(0) => Ok(Some(stdout)),
        Some(code) if code == not_found => Ok(None),
        code => Err(io::Error::other(format!("{program} failed ({code:?})"))),
    }
}

/// Text form kept in the store: never empty, safe for a command line or stdin.
#[cfg(unix)]
fn to_text(value: &[u8]) -> String {
    format!("b64:{}", crate::put::encode(value))
}

#[cfg(unix)]
fn from_text(text: &[u8]) -> io::Result<Vec<u8>> {
    std::str::from_utf8(text)
        .ok()
        .and_then(|t| t.trim().strip_prefix("b64:"))
        .and_then(crate::put::decode)
        .ok_or_else(|| io::Error::other("the stored secret is not in the expected form"))
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn blob_file(name: &str) -> String {
        format!("{name}.dpapi")
    }

    /// Runs one DPAPI call over `input`; copies the result and frees the system's buffer.
    fn crypt(input: &[u8], protect: bool) -> io::Result<Vec<u8>> {
        let len = u32::try_from(input.len()).map_err(|_| io::Error::other("secret too large"))?;
        let data = CRYPT_INTEGER_BLOB { cbData: len, pbData: input.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: `data` points at `input` for the call; `out` is filled by the
        // system and released with LocalFree below; the other arguments are optional.
        let ok = unsafe {
            if protect {
                CryptProtectData(
                    &data,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            } else {
                CryptUnprotectData(
                    &data,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut out,
                )
            }
        };
        if ok == 0 {
            return Err(io::Error::other(if protect {
                "the secret could not be protected for this user"
            } else {
                "the stored secret could not be unprotected (damaged, or saved by another user)"
            }));
        }
        // SAFETY: on success `out` is `cbData` bytes owned by the system.
        let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
        // SAFETY: allocated by DPAPI for us; freed once.
        unsafe { LocalFree(out.pbData as _) };
        Ok(bytes)
    }

    pub fn get(b: &Bridge, name: &str) -> io::Result<Option<Vec<u8>>> {
        match read_file(&b.dir.join(blob_file(name)))? {
            Some(blob) => crypt(&blob, false).map(Some),
            None => Ok(None),
        }
    }

    pub fn put(b: &Bridge, name: &str, value: &[u8]) -> io::Result<bool> {
        let blob = crypt(value, true)?;
        b.write_private(&blob_file(name), &blob).map_err(|e| io::Error::other(e.message))?;
        Ok(true)
    }

    pub fn del(b: &Bridge, name: &str) -> io::Result<bool> {
        let path = b.dir.join(blob_file(name));
        let existed = path.exists();
        remove_file(&path)?;
        Ok(existed)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    const SECURITY: &str = "/usr/bin/security";
    const SERVICE: &str = "h0x-core bridge";
    /// `security` exit code for "item not found".
    const NOT_FOUND: i32 = 44;
    /// `security -i` refuses long lines, so a value is stored in pieces of this many characters.
    const PIECE: usize = 1200;

    /// A double-quoted argument for `security -i`.
    fn quote(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }

    /// The user's login keychain, named on every call so `security` never asks
    /// which one to use. Without the file (a scratch HOME, a headless account)
    /// `security` would wait on a dialog, so that is "unusable" at once.
    fn keychain() -> io::Result<String> {
        let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("no HOME"))?;
        let path = std::path::Path::new(&home).join("Library/Keychains/login.keychain-db");
        if !path.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no login keychain"));
        }
        Ok(path.to_string_lossy().into_owned())
    }

    /// Piece `i` of the entry: the first is under the plain account.
    fn piece_account(acct: &str, i: usize) -> String {
        if i == 0 { acct.to_string() } else { format!("{acct}#{i}") }
    }

    fn read_piece(acct: &str, i: usize) -> io::Result<Option<String>> {
        let keychain = keychain()?;
        let args = ["find-generic-password", "-s", SERVICE, "-a", &piece_account(acct, i), "-w", &keychain];
        Ok(run(SECURITY, &args, b"", NOT_FOUND)?.map(|out| String::from_utf8_lossy(&out).trim().to_string()))
    }

    /// The first piece reads `<pieces>;<text>`. The stored text and how many pieces; `Err` when `security` is unusable.
    fn read_all(acct: &str) -> io::Result<Option<String>> {
        let Some(first) = read_piece(acct, 0)? else { return Ok(None) };
        let Some((count, mut text)) =
            first.split_once(';').and_then(|(n, t)| Some((n.parse::<usize>().ok()?, t.to_string())))
        else {
            return Ok(Some(first)); // not our form: let the decoder reject it
        };
        for i in 1..count {
            text += &read_piece(acct, i)?.ok_or_else(|| io::Error::other("a piece of the stored secret is missing"))?;
        }
        Ok(Some(text))
    }

    /// How many pieces the current entry has (0 when none or unreadable).
    fn count(acct: &str) -> usize {
        read_piece(acct, 0)
            .ok()
            .flatten()
            .map(|first| first.split_once(';').and_then(|(n, _)| n.parse().ok()).unwrap_or(1))
            .unwrap_or(0)
    }

    fn delete_piece(acct: &str, i: usize) -> io::Result<bool> {
        let keychain = keychain()?;
        let args = ["delete-generic-password", "-s", SERVICE, "-a", &piece_account(acct, i), &keychain];
        Ok(run(SECURITY, &args, b"", NOT_FOUND)?.is_some())
    }

    pub fn get(b: &Bridge, name: &str) -> io::Result<Option<Vec<u8>>> {
        match read_all(&account(b, name)?) {
            Ok(found) => found.map(|text| from_text(text.as_bytes())).transpose(), // a bad entry is an error
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None), // no keychain at all: nothing was stored
            Err(e) => Err(e), // `security` failed or hung: not the same as "not found"
        }
    }

    /// Whether the value went into the keychain (else it is in the owner-only file).
    pub fn put(b: &Bridge, name: &str, value: &[u8]) -> io::Result<bool> {
        let acct = account(b, name)?;
        let old = count(&acct);
        let text = to_text(value);
        let pieces: Vec<&[u8]> = text.as_bytes().chunks(PIECE).collect();
        let write = || -> io::Result<()> {
            // The last piece first, so the first (which says how many) lands last.
            for (i, piece) in pieces.iter().enumerate().rev() {
                let piece = String::from_utf8_lossy(piece);
                let data = if i == 0 { format!("{};{piece}", pieces.len()) } else { piece.to_string() };
                // The command, with the secret in it, goes over stdin, never argv.
                let cmd = format!(
                    "add-generic-password -U -s {} -a {} -w {} {}\n",
                    quote(SERVICE),
                    quote(&piece_account(&acct, i)),
                    quote(&data),
                    quote(&keychain()?)
                );
                run(SECURITY, &["-i"], cmd.as_bytes(), NOT_FOUND)?;
            }
            // `security -i` exits 0 even when a command in it failed.
            if !verified(&text, read_all(&acct)?) {
                return Err(io::Error::other("the keychain did not keep the secret"));
            }
            for i in pieces.len()..old {
                delete_piece(&acct, i)?;
            }
            Ok(())
        };
        match write() {
            Ok(()) => Ok(true),
            Err(_) => file_instead(b, name, value),
        }
    }

    pub fn del(b: &Bridge, name: &str) -> io::Result<bool> {
        let acct = account(b, name)?;
        let delete = || -> io::Result<bool> {
            // The first piece last: until then it still says how many there are.
            let mut existed = false;
            for i in (0..count(&acct).max(1)).rev() {
                existed |= delete_piece(&acct, i)?;
            }
            Ok(existed)
        };
        match delete() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false), // no keychain: nothing there to delete
            done => done,
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::*;
    /// `secret-tool lookup` and `clear` exit 1 for no match.
    const NOT_FOUND: i32 = 1;

    /// The raw stored text; `Err` when there is no tool or keyring to ask.
    fn lookup(acct: &str) -> io::Result<Option<Vec<u8>>> {
        let args = ["lookup", "service", "h0x-core bridge", "account", acct];
        run("secret-tool", &args, b"", NOT_FOUND)
    }

    /// The empty file that says `name` is in the keyring.
    fn marker(name: &str) -> String {
        format!("{name}.keyring")
    }

    fn mark(b: &Bridge, name: &str) -> io::Result<()> {
        if b.dir.join(marker(name)).exists() {
            return Ok(());
        }
        b.write_private(&marker(name), b"").map_err(|e| io::Error::other(e.message))
    }

    pub fn get(b: &Bridge, name: &str) -> io::Result<Option<Vec<u8>>> {
        let found = lookup(&account(b, name)?);
        let nothing = match &found {
            Ok(found) => found.is_none(),
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        };
        // Noted as in the keyring: no tool and no entry are both an error, never "none".
        if nothing && b.dir.join(marker(name)).exists() {
            return Err(io::Error::other(format!(
                "secret-tool was not found, or found nothing, and this secret is in the keyring: install it (libsecret) \
                 or unlock the keyring, or delete {} in the bridge folder to start over",
                marker(name)
            )));
        }
        match found {
            Ok(Some(text)) => {
                let _ = mark(b, name); // for a secret stored before there were markers
                from_text(&text).map(Some) // a bad entry is an error
            }
            Ok(None) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None), // no secret-tool: nothing was stored
            Err(e) => Err(e), // the tool failed or hung: not the same as "not found"
        }
    }

    /// Whether the value went into the keyring (else it is in the owner-only file).
    pub fn put(b: &Bridge, name: &str, value: &[u8]) -> io::Result<bool> {
        let acct = account(b, name)?;
        let args = ["store", "--label=h0x-core bridge", "service", "h0x-core bridge", "account", &acct];
        match run("secret-tool", &args, to_text(value).as_bytes(), i32::MAX) {
            Ok(_) => mark(b, name).map(|()| true),
            Err(_) => file_instead(b, name, value),
        }
    }

    pub fn del(b: &Bridge, name: &str) -> io::Result<bool> {
        let acct = account(b, name)?;
        let marked = b.dir.join(marker(name)).exists();
        let refused = || {
            io::Error::other("the keyring did not delete this secret: unlock it (or install secret-tool) and try again")
        };
        let deleted = match lookup(&acct) {
            Ok(Some(_)) => {
                // The note goes first: left behind by a crash, it would refuse every later deletion.
                remove_file(&b.dir.join(marker(name)))?;
                let args = ["clear", "service", "h0x-core bridge", "account", &acct];
                if let Err(e) = run("secret-tool", &args, b"", NOT_FOUND).and_then(|out| out.ok_or_else(refused)) {
                    let _ = mark(b, name); // the next read notes it again if this fails
                    return Err(e);
                }
                true
            }
            // Noted as in the keyring but not found there: locked, or removed by hand (see `get`).
            Ok(None) if marked => return Err(refused()),
            Ok(None) => false,
            // Never noted as in the keyring: a missing tool, or only the file, is all there is.
            Err(e) if !marked && (e.kind() == io::ErrorKind::NotFound || b.dir.join(name).exists()) => false,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(refused()),
            Err(e) => return Err(e),
        };
        remove_file(&b.dir.join(marker(name)))?;
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::super::scratch;

    #[test]
    fn only_an_exact_read_back_counts_as_stored() {
        assert!(super::verified("b64:YQ==", Some("b64:YQ==".into())));
        for other in [None, Some(String::new()), Some("b64:YQ=".into()), Some("b64:Yg==".into())] {
            assert!(!super::verified("b64:YQ==", other.clone()), "{other:?}");
        }
    }

    #[test]
    fn a_secret_round_trips_and_goes() {
        let b = scratch();
        assert_eq!(b.secret_get("s").unwrap(), None, "no entry");
        b.secret_del("s").unwrap();
        b.secret_put("s", b"hunter2-secret").unwrap();
        assert_eq!(b.secret_get("s").unwrap().as_deref(), Some(&b"hunter2-secret"[..]));
        b.secret_put("s", b"").unwrap();
        assert_eq!(b.secret_get("s").unwrap().as_deref(), Some(&b""[..]), "empty is a value");
        b.secret_put("s", &[0, 255, 10, 13, b'"']).unwrap();
        assert_eq!(b.secret_get("s").unwrap().as_deref(), Some(&[0, 255, 10, 13, b'"'][..]), "binary");
        b.secret_del("s").unwrap();
        b.secret_del("s").unwrap();
        assert_eq!(b.secret_get("s").unwrap(), None);
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn a_plaintext_file_moves_into_the_store() {
        let b = scratch();
        std::fs::create_dir_all(&b.dir).unwrap();
        std::fs::write(b.dir.join("m"), b"legacy-value").unwrap();
        assert_eq!(b.secret_get("m").unwrap().as_deref(), Some(&b"legacy-value"[..]));
        assert_eq!(b.secret_get("m").unwrap().as_deref(), Some(&b"legacy-value"[..]), "second read");
        #[cfg(any(windows, target_os = "macos"))]
        assert!(!b.dir.join("m").exists(), "the plaintext is gone");
        b.secret_del("m").unwrap();
        assert_eq!(b.secret_get("m").unwrap(), None);
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_damaged_blob_is_an_error_and_the_file_holds_no_plaintext() {
        let b = scratch();
        b.secret_put("d", b"plain-needle").unwrap();
        let blob = std::fs::read(b.dir.join("d.dpapi")).unwrap();
        assert!(!blob.windows(12).any(|w| w == b"plain-needle"));
        std::fs::write(b.dir.join("d.dpapi"), b"not a blob").unwrap();
        assert!(b.secret_get("d").is_err());
        b.secret_del("d").unwrap();
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    /// Whether any file in the bridge folder holds `needle`.
    fn folder_holds(b: &super::Bridge, needle: &[u8]) -> bool {
        let Ok(entries) = std::fs::read_dir(&b.dir) else { return false };
        entries
            .map(|e| std::fs::read(e.unwrap().path()).unwrap_or_default())
            .any(|bytes| bytes.windows(needle.len()).any(|w| w == needle))
    }

    #[test]
    fn two_bridge_folders_never_see_each_others_secrets() {
        let (a, b) = (scratch(), scratch());
        a.secret_put("t", b"secret-of-a").unwrap();
        assert_eq!(b.secret_get("t").unwrap(), None, "b sees nothing of a");
        b.secret_put("t", b"secret-of-b").unwrap();
        assert_eq!(a.secret_get("t").unwrap().as_deref(), Some(&b"secret-of-a"[..]), "b's put leaves a alone");
        b.secret_del("t").unwrap();
        assert_eq!(a.secret_get("t").unwrap().as_deref(), Some(&b"secret-of-a"[..]), "b's delete leaves a alone");
        assert_eq!(b.secret_get("t").unwrap(), None);
        a.secret_del("t").unwrap();
        assert_eq!(a.secret_get("t").unwrap(), None);
        let _ = std::fs::remove_dir_all(&a.dir);
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn a_second_put_replaces_the_first_and_four_kib_round_trips() {
        let b = scratch();
        b.secret_put("r", b"first-value").unwrap();
        b.secret_put("r", b"second-value").unwrap();
        assert_eq!(b.secret_get("r").unwrap().as_deref(), Some(&b"second-value"[..]), "the latest wins");
        let large: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        b.secret_put("r", &large).unwrap();
        assert_eq!(b.secret_get("r").unwrap().as_deref(), Some(&large[..]), "4 KiB, every byte value");
        let leftovers: Vec<_> = std::fs::read_dir(&b.dir)
            .map(|d| d.map(|e| e.unwrap().file_name()).filter(|n| n.to_string_lossy().ends_with(".tmp")).collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "no temp files left: {leftovers:?}");
        b.secret_del("r").unwrap();
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn delete_then_get_is_none_and_no_file_keeps_the_secret() {
        let b = scratch();
        b.secret_put("c", b"cleared-needle-42").unwrap();
        b.secret_del("c").unwrap();
        assert_eq!(b.secret_get("c").unwrap(), None);
        assert!(!folder_holds(&b, b"cleared-needle-42"), "nothing left holds the secret");
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn an_empty_name_is_refused_everywhere() {
        let b = scratch();
        assert!(b.secret_put("", b"x").is_err());
        assert!(b.secret_get("").is_err());
        assert!(b.secret_del("").is_err());
        assert!(!b.dir.exists() || std::fs::read_dir(&b.dir).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn a_legacy_file_beside_a_stored_entry_does_not_survive_a_read() {
        let b = scratch();
        b.secret_put("both", b"stored-value").unwrap();
        std::fs::write(b.dir.join("both"), b"legacy-plaintext").unwrap();
        let got = b.secret_get("both").unwrap();
        #[cfg(any(windows, target_os = "macos"))]
        {
            assert_eq!(got.as_deref(), Some(&b"stored-value"[..]), "the store wins");
            assert!(!b.dir.join("both").exists(), "the legacy plaintext is removed even when the store had an entry");
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        assert!(got.is_some());
        b.secret_del("both").unwrap();
        assert!(!b.dir.join("both").exists());
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[test]
    fn a_bridge_folder_with_spaces_and_non_ascii_keeps_its_secret() {
        let dir = std::env::temp_dir()
            .join(format!("h0x core brücke 秘密 {}", crate::platform::random_hex()))
            .join("bridge dir");
        let b = super::Bridge::at(dir, crate::config::BridgeConfig::default());
        b.secret_put("telegram.token", b"spaced-value").unwrap();
        assert_eq!(b.secret_get("telegram.token").unwrap().as_deref(), Some(&b"spaced-value"[..]));
        assert_eq!(scratch().secret_get("telegram.token").unwrap(), None, "another folder sees nothing");
        b.secret_del("telegram.token").unwrap();
        assert_eq!(b.secret_get("telegram.token").unwrap(), None);
        let _ = std::fs::remove_dir_all(b.dir.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_bridge_folder_with_a_control_character_is_refused_without_the_secret() {
        let dir = std::env::temp_dir().join(format!("h0x-core-bridge-{}\nx", crate::platform::random_hex()));
        let b = super::Bridge::at(dir, crate::config::BridgeConfig::default());
        let e = b.secret_put("s", b"ctl-needle").unwrap_err();
        assert!(!e.to_string().contains("ctl-needle"), "{e}");
        assert!(b.secret_get("s").is_err());
        assert!(!b.dir.exists() || !folder_holds(&b, b"ctl-needle"), "nothing written");
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[cfg(windows)]
    #[test]
    fn empty_or_cut_blobs_are_errors_that_name_no_secret_bytes() {
        let b = scratch();
        b.secret_put("d", b"cut-blob-needle").unwrap();
        let blob = std::fs::read(b.dir.join("d.dpapi")).unwrap();
        for (why, damaged) in
            [("empty", &blob[..0]), ("half", &blob[..blob.len() / 2]), ("one short", &blob[..blob.len() - 1])]
        {
            std::fs::write(b.dir.join("d.dpapi"), damaged).unwrap();
            let e = b.secret_get("d").unwrap_err();
            assert!(!e.to_string().contains("cut-blob-needle"), "{why}: {e}");
        }
        b.secret_del("d").unwrap();
        assert!(!b.dir.join("d.dpapi").exists(), "a damaged entry can still be deleted");
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_file_marked_as_newer_outranks_the_store_and_moves_into_it() {
        let b = scratch();
        let large = vec![7u8; 1 << 20];
        for value in [&b"two"[..], b"", &large] {
            b.secret_put("s", b"one").unwrap();
            std::fs::write(b.dir.join("s"), value).unwrap();
            std::fs::write(b.dir.join("s.newer"), b"").unwrap();
            for read in ["first", "second"] {
                assert!(b.secret_get("s").unwrap().as_deref() == Some(value), "{read}, {} bytes", value.len());
                assert!(!b.dir.join("s").exists() && !b.dir.join("s.newer").exists(), "{read}");
            }
        }
        // The note alone: the write it was made for never came.
        b.secret_put("s", b"one").unwrap();
        std::fs::write(b.dir.join("s.newer"), b"").unwrap();
        assert_eq!(b.secret_get("s").unwrap().as_deref(), Some(&b"one"[..]));
        b.secret_put("s", b"three").unwrap();
        assert!(!b.dir.join("s.newer").exists());
        assert_eq!(b.secret_get("s").unwrap().as_deref(), Some(&b"three"[..]));
        assert!(b.secret_del("s").unwrap());
        assert!(!b.secret_del("s").unwrap(), "nothing is left to delete");
        // Only the file and its note.
        std::fs::write(b.dir.join("s"), b"two").unwrap();
        std::fs::write(b.dir.join("s.newer"), b"").unwrap();
        assert!(b.secret_del("s").unwrap());
        assert_eq!(std::fs::read_dir(&b.dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&b.dir);
    }

    /// Runs `test` again in a process of its own that reaches no real store: HOME is a new folder
    /// (no keychain) and PATH holds nothing but its `bin`. There, that folder; here, None.
    #[cfg(unix)]
    fn apart(test: &str) -> Option<std::path::PathBuf> {
        if let Some(root) = std::env::var_os("H0X_TEST_APART") {
            return Some(root.into());
        }
        let root = std::env::temp_dir().join(format!("h0x-core-secret-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("bridge::secret::tests::{test}")])
            .env("H0X_TEST_APART", &root)
            .env("HOME", &root)
            .env("TMPDIR", &root)
            .env("PATH", root.join("bin"))
            .env("RUST_TEST_NOCAPTURE", "1")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let (out, err) = (String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
        assert!(ran.status.success() && out.contains("1 passed"), "{out}{err}");
        None
    }

    #[cfg(unix)]
    #[test]
    fn without_a_store_the_owner_only_file_keeps_the_latest_value() {
        if apart("without_a_store_the_owner_only_file_keeps_the_latest_value").is_none() {
            return;
        }
        let b = scratch();
        assert_eq!(b.secret_get("s").unwrap(), None);
        assert!(!b.secret_del("s").unwrap(), "never there");
        let large = vec![7u8; 1 << 20];
        for value in [&b"one"[..], b"two", b"", &large, b"three"] {
            b.secret_put("s", value).unwrap();
            for read in ["first", "second"] {
                assert!(b.secret_get("s").unwrap().as_deref() == Some(value), "{read}, {} bytes", value.len());
            }
            let mode = std::fs::metadata(b.dir.join("s")).unwrap().permissions();
            assert_eq!(std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777, 0o600);
        }
        // Left by a write that was cut short.
        std::fs::write(b.dir.join("s.tmp"), b"half").unwrap();
        assert_eq!(b.secret_get("s").unwrap().as_deref(), Some(&b"three"[..]));
        b.secret_put("s", b"four").unwrap();
        assert_eq!(b.secret_get("s").unwrap().as_deref(), Some(&b"four"[..]));
        assert!(b.secret_del("s").unwrap());
        assert_eq!(b.secret_get("s").unwrap(), None);
        assert!(!b.secret_del("s").unwrap());
        assert_eq!(std::fs::read_dir(&b.dir).unwrap().count(), 0, "the note goes too");
    }

    /// Against a stand-in for `secret-tool` that keeps one value in a file.
    #[cfg(all(unix, not(target_os = "macos")))]
    mod keyring {
        use super::super::{Bridge, to_text};
        use super::{apart, folder_holds, scratch};
        use std::path::Path;

        const TOOL: &str = r#"#!/bin/sh
PATH=/usr/bin:/bin
cd "$H0X_TEST_APART" || exit 9
mode=$(cat mode)
case $mode:$1 in
broken:*) exit 9 ;;
locked:* | full:store | kept:clear) exit 1 ;;
early-store:store) kill -9 $PPID; sleep 1; exit 9 ;;
esac
case $1 in
store) cat > value ;;
lookup) cat value 2> /dev/null || exit 1 ;;
clear) rm value 2> /dev/null || exit 1 ;;
esac
case $mode:$1 in late-store:store | late-clear:clear) kill -9 $PPID; sleep 1 ;; esac
"#;

        /// How the keyring behaves from now on; `missing` is no `secret-tool` at all.
        fn keyring(root: &Path, mode: &str) {
            std::fs::write(root.join("mode"), mode).unwrap();
            let tool = root.join("bin/secret-tool");
            if mode == "missing" {
                let _ = std::fs::remove_file(tool);
            } else if !tool.exists() {
                std::fs::write(&tool, TOOL).unwrap();
                std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            }
        }

        fn read(b: &Bridge) -> Option<Vec<u8>> {
            b.secret_get("s").unwrap()
        }

        #[test]
        fn a_working_keyring_holds_the_value_and_no_file_does() {
            let Some(root) = apart("keyring::a_working_keyring_holds_the_value_and_no_file_does") else { return };
            keyring(&root, "ok");
            let b = scratch();
            assert_eq!(read(&b), None);
            assert!(!b.secret_del("s").unwrap(), "never there");
            let large = vec![7u8; 1 << 20];
            for value in [&b"one"[..], b"two", b"", &large, b"three"] {
                b.secret_put("s", value).unwrap();
                assert!(read(&b).as_deref() == Some(value), "{} bytes", value.len());
                assert!(!b.dir.join("s").exists() && !b.dir.join("s.newer").exists());
            }
            assert!(!folder_holds(&b, b"three"));
            assert!(b.secret_del("s").unwrap());
            assert_eq!(read(&b), None);
            assert!(!b.secret_del("s").unwrap());
        }

        #[test]
        fn a_value_the_keyring_did_not_take_wins_once_it_works_again() {
            let Some(root) = apart("keyring::a_value_the_keyring_did_not_take_wins_once_it_works_again") else {
                return;
            };
            let large = vec![7u8; 1 << 20];
            for mode in ["broken", "locked", "full", "missing"] {
                for value in [&b"two"[..], b"", &large] {
                    let (b, why) = (scratch(), format!("{mode}, {} bytes", value.len()));
                    keyring(&root, "ok");
                    b.secret_put("s", b"one").unwrap();
                    keyring(&root, mode);
                    b.secret_put("s", value).unwrap();
                    assert!(read(&b).as_deref() == Some(value), "{why}: before");
                    assert!(read(&b).as_deref() == Some(value), "{why}: before, again");
                    keyring(&root, "ok");
                    assert!(read(&b).as_deref() == Some(value), "{why}: after");
                    assert!(std::fs::read(root.join("value")).unwrap() == to_text(value).as_bytes(), "{why}: moved");
                    assert!(!b.dir.join("s").exists() && !b.dir.join("s.newer").exists(), "{why}: no file");
                    assert!(read(&b).as_deref() == Some(value), "{why}: after, again");
                    b.secret_put("s", b"three").unwrap();
                    assert_eq!(read(&b).as_deref(), Some(&b"three"[..]), "{why}: a later value");
                }
            }
        }

        #[test]
        fn a_deletion_the_keyring_refuses_fails_and_deletes_nothing() {
            let Some(root) = apart("keyring::a_deletion_the_keyring_refuses_fails_and_deletes_nothing") else { return };
            for mode in ["broken", "locked", "kept", "missing"] {
                let b = scratch();
                keyring(&root, "ok");
                b.secret_put("s", b"one").unwrap();
                keyring(&root, mode);
                assert!(b.secret_del("s").is_err(), "{mode}");
                keyring(&root, "ok");
                assert_eq!(read(&b).as_deref(), Some(&b"one"[..]), "{mode}");
                // The latest value is still in the file.
                keyring(&root, "full");
                b.secret_put("s", b"two").unwrap();
                keyring(&root, mode);
                assert!(b.secret_del("s").is_err(), "{mode}, with a file");
                keyring(&root, "ok");
                assert_eq!(read(&b).as_deref(), Some(&b"two"[..]), "{mode}, with a file");
                assert!(b.secret_del("s").unwrap(), "{mode}");
                assert_eq!(read(&b), None, "{mode}");
                assert!(!b.secret_del("s").unwrap(), "{mode}: nothing is left to delete");
            }
        }

        #[test]
        fn a_value_only_ever_in_the_file_is_deleted_without_the_keyring() {
            let Some(root) = apart("keyring::a_value_only_ever_in_the_file_is_deleted_without_the_keyring") else {
                return;
            };
            for mode in ["broken", "locked", "missing"] {
                let b = scratch();
                keyring(&root, mode);
                b.secret_put("s", b"one").unwrap();
                assert!(b.secret_del("s").unwrap(), "{mode}");
                assert_eq!(std::fs::read_dir(&b.dir).unwrap().count(), 0, "{mode}");
                keyring(&root, "ok");
                assert_eq!(read(&b), None, "{mode}");
            }
        }

        /// The process is ended by the stand-in, right before or right after the keyring changes.
        #[test]
        fn a_secret_is_never_an_older_one_after_a_crash_at_any_step() {
            const NAME: &str = "keyring::a_secret_is_never_an_older_one_after_a_crash_at_any_step";
            let Some(root) = apart(NAME) else { return };
            if let (Some(dir), Ok(call)) = (std::env::var_os("H0X_TEST_DIR"), std::env::var("H0X_TEST_CALL")) {
                let b = Bridge::at(dir.into(), crate::config::BridgeConfig::default());
                match call.as_str() {
                    "get" => drop(b.secret_get("s")),
                    "delete" => drop(b.secret_del("s")),
                    value => drop(b.secret_put("s", value.as_bytes())),
                }
                std::process::exit(0);
            }
            let mut wrong = Vec::new();
            for (in_file, ends, call, may_be) in [
                (false, "early-store", "three", &["one", "three"][..]),
                (false, "late-store", "three", &["three"][..]),
                (true, "early-store", "get", &["two"][..]),
                (true, "late-store", "get", &["two"][..]),
                (true, "early-store", "three", &["two", "three"][..]),
                (true, "late-store", "three", &["three"][..]),
                (true, "late-clear", "delete", &["two", "nothing"][..]),
            ] {
                let b = scratch();
                keyring(&root, "ok");
                b.secret_put("s", b"one").unwrap();
                if in_file {
                    keyring(&root, "full");
                    b.secret_put("s", b"two").unwrap();
                }
                keyring(&root, ends);
                let ran = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &format!("bridge::secret::tests::{NAME}")])
                    .env("H0X_TEST_DIR", &b.dir)
                    .env("H0X_TEST_CALL", call)
                    .output()
                    .unwrap();
                let signal = std::os::unix::process::ExitStatusExt::signal(&ran.status);
                assert_eq!(signal, Some(9), "{ends} {call}: {ran:?}");
                keyring(&root, "ok");
                for _ in 0..2 {
                    let got = b.secret_get("s").map(|v| v.map(|v| String::from_utf8(v).unwrap()));
                    let got = got.unwrap_or_else(|e| Some(e.to_string())).unwrap_or("nothing".into());
                    if !may_be.contains(&got.as_str()) {
                        wrong.push(format!("in the file: {in_file}, {ends} of {call}: {got}, not one of {may_be:?}"));
                    }
                }
            }
            assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        }

        #[test]
        fn what_a_cut_short_write_leaves_does_not_hide_the_stored_value() {
            let Some(root) = apart("keyring::what_a_cut_short_write_leaves_does_not_hide_the_stored_value") else {
                return;
            };
            keyring(&root, "ok");
            let b = scratch();
            b.secret_put("s", b"one").unwrap();
            // The note is there, its file is not, or only half of it under its first name.
            std::fs::write(b.dir.join("s.newer"), b"").unwrap();
            std::fs::write(b.dir.join("s.tmp"), b"tw").unwrap();
            std::fs::write(b.dir.join("s.newer.tmp"), b"").unwrap();
            assert_eq!(read(&b).as_deref(), Some(&b"one"[..]));
            keyring(&root, "full");
            b.secret_put("s", b"two").unwrap();
            keyring(&root, "ok");
            assert_eq!(read(&b).as_deref(), Some(&b"two"[..]));
        }
    }
}
