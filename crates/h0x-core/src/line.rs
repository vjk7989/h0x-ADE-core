//! Our own encryption between two computers, inside the ssh stream: the version 2
//! exchange of `bridge/web/e2e.rs` (quantum-safe key exchange), then only records.
//! A record is a 4-byte big-endian length, then that many sealed bytes: 1 byte to
//! 16 KiB of content and the 16-byte tag.

use crate::bridge::web::e2e::{self, Channel, ClientPending, Opener, Sealer, ServerKey};
use std::io::{self, Cursor, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::oneshot;

const MAX_CONTENT: usize = 16 * 1024;
const TAG: usize = 16;
/// Bytes per direction; a new dial brings new keys.
const KEY_BUDGET: u64 = 1 << 38;
/// Added to each record's content: keeps the count of small records far from any limit.
const RECORD_COST: u64 = 64;
const BUFFER: usize = 64 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// This computer's key, `line.key` in the state folder, made at the first use.
pub fn key(state_dir: &Path) -> io::Result<ServerKey> {
    let path = state_dir.join("line.key");
    if let Some(key) = stored(&path)? {
        return Ok(key);
    }
    let failed = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
    crate::platform::private_dir(state_dir).map_err(failed)?;
    // Held until return, so that processes starting at once end with one key.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_dir.join("line.key.lock"))
        .map_err(failed)?;
    let began = Instant::now();
    while !crate::platform::try_lock(&lock) {
        if began.elapsed() >= LOCK_WAIT {
            return Err(failed(io::Error::new(io::ErrorKind::TimedOut, "busy, try again")));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Some(key) = stored(&path)? {
        return Ok(key);
    }
    let key = ServerKey::generate();
    let tmp = state_dir.join("line.key.tmp");
    let write = || -> io::Result<()> {
        let _ = std::fs::remove_file(&tmp);
        let mut file = crate::platform::private_file(&tmp)?;
        file.write_all(e2e::b64(&key.to_bytes()).as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)
    };
    write().map_err(failed)?;
    Ok(key)
}

fn stored(path: &Path) -> io::Result<Option<ServerKey>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    };
    let secret = std::str::from_utf8(&bytes).ok().and_then(|text| e2e::unb64(text.trim()).ok());
    match secret.and_then(|secret| ServerKey::from_bytes(&secret).ok()) {
        Some(key) => Ok(Some(key)),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: the key file is damaged; delete it to make a new key, then add this computer again on the others",
                path.display()
            ),
        )),
    }
}

/// A dial that waits for the other side's hello.
pub struct Dialing(ClientPending);

/// The first line to send, newline included, and what reads the answer to it.
pub fn dial() -> (String, Dialing) {
    let pending = e2e::client_dial();
    let hello = serde_json::Value::from(String::from_utf8_lossy(pending.hello()));
    let line = format!(r#"{{"jsonrpc":"2.0","id":0,"method":"secure","params":{{"hello":{hello}}}}}"#) + "\n";
    (line, Dialing(pending))
}

/// Why the other side's hello was not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// It has another key than the pinned one.
    OtherKey,
    Invalid,
}

impl Dialing {
    /// Gives the other side's fingerprint and the channel. Without `pinned` any
    /// key is taken; nothing proves it before the first record has opened.
    pub fn finish(self, hello: &str, pinned: Option<&str>) -> Result<(String, Channel), Refused> {
        self.0.agree(hello.as_bytes(), pinned).map_err(|e| match e {
            e2e::OTHER_KEY => Refused::OtherKey,
            _ => Refused::Invalid,
        })
    }
}

/// The accepting side: the hello to answer with, and the channel.
pub fn accept(hello: &str, key: &ServerKey) -> io::Result<(String, Channel)> {
    let accepted = e2e::server_accept(hello.as_bytes(), key).map_err(invalid)?;
    if !accepted.quantum_safe {
        return Err(invalid("the hello has no quantum-safe key exchange"));
    }
    Ok((String::from_utf8_lossy(&accepted.server_hello).into_owned(), accepted.channel))
}

fn invalid(why: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn cut() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the encrypted stream ends inside a record")
}

fn spent() -> io::Error {
    io::Error::other("this line has carried all that one key may; dial again")
}

/// The length of the sealed bytes that follow, checked before room is made for them.
fn length(head: [u8; 4]) -> io::Result<usize> {
    let len = u32::from_be_bytes(head) as usize;
    if len <= TAG || len > MAX_CONTENT + TAG {
        return Err(invalid("bad record length"));
    }
    Ok(len)
}

fn spend(left: &mut u64, content: usize) -> io::Result<()> {
    let rest = left.checked_sub(content as u64 + RECORD_COST);
    *left = rest.unwrap_or(0);
    rest.map(drop).ok_or_else(spent)
}

struct Seals {
    sealer: Sealer,
    left: u64,
}

impl Seals {
    /// `content` is 1 byte to `MAX_CONTENT`.
    fn record(&mut self, content: &[u8]) -> io::Result<Vec<u8>> {
        spend(&mut self.left, content.len())?;
        let sealed = self.sealer.seal(content).map_err(invalid)?;
        let mut record = (sealed.len() as u32).to_be_bytes().to_vec();
        record.extend_from_slice(&sealed);
        Ok(record)
    }
}

struct Opens {
    opener: Opener,
    left: u64,
}

impl Opens {
    fn content(&mut self, sealed: &[u8]) -> io::Result<Vec<u8>> {
        spend(&mut self.left, sealed.len() - TAG)?;
        self.opener.open(sealed).map_err(invalid)
    }
}

fn sides(channel: Channel, limit: u64) -> (Opens, Seals) {
    (Opens { opener: channel.recv, left: limit }, Seals { sealer: channel.send, left: limit })
}

/// The content of the records read from `R`. After an error it only errors.
pub struct Opening<R> {
    from: R,
    records: Opens,
    content: Cursor<Vec<u8>>,
    failed: bool,
}

/// Seals what is written into records on `W`, one record at most per `write`.
pub struct Sealing<W> {
    to: W,
    records: Seals,
}

/// Both directions for blocking threads, one reading and one writing.
pub fn blocking<R: Read, W: Write>(channel: Channel, from: R, to: W) -> (Opening<R>, Sealing<W>) {
    let (opens, seals) = sides(channel, KEY_BUDGET);
    let opening = Opening { from, records: opens, content: Cursor::default(), failed: false };
    (opening, Sealing { to, records: seals })
}

impl<R: Read> Opening<R> {
    /// The next record's content, or None at an end between two records.
    fn record(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut head = [0u8; 4];
        let mut got = 0;
        while got < head.len() {
            match self.from.read(&mut head[got..]) {
                Ok(0) if got == 0 => return Ok(None),
                Ok(0) => return Err(cut()),
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let mut sealed = vec![0; length(head)?];
        self.from.read_exact(&mut sealed)?;
        self.records.content(&sealed).map(Some)
    }
}

impl<R: Read> Read for Opening<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.failed {
            return Err(invalid("the encrypted stream already failed"));
        }
        if !buf.is_empty() && self.content.position() == self.content.get_ref().len() as u64 {
            match self.record() {
                Ok(Some(content)) => self.content = Cursor::new(content),
                Ok(None) => return Ok(0),
                Err(e) => {
                    self.failed = true;
                    return Err(e);
                }
            }
        }
        Read::read(&mut self.content, buf)
    }
}

impl<W: Write> Write for Sealing<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(MAX_CONTENT);
        if n > 0 {
            let record = self.records.record(&buf[..n])?;
            self.to.write_all(&record)?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

/// Both directions for tokio: the plain bytes opened from `from`, and where to
/// write plain bytes that go sealed into `to`. Dropping the reader ends both
/// directions; dropping the writer sends what it holds and then closes `to`.
/// A failed record shows as the end of the reader.
pub fn spawn<R, W>(channel: Channel, from: R, to: W) -> (DuplexStream, DuplexStream)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    spawn_limited(channel, from, to, KEY_BUDGET)
}

fn spawn_limited<R, W>(channel: Channel, from: R, to: W, limit: u64) -> (DuplexStream, DuplexStream)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (opens, seals) = sides(channel, limit);
    let (reader, fed) = tokio::io::duplex(BUFFER);
    let (writer, drained) = tokio::io::duplex(BUFFER);
    let (stop, stopped) = oneshot::channel::<()>();
    let sending = tokio::spawn(async move {
        if send(drained, to, seals).await.is_err() {
            let _ = stop.send(());
        }
    })
    .abort_handle();
    tokio::spawn(async move {
        let (mut unused, mut fed) = tokio::io::split(fed);
        let mut nowhere = tokio::io::sink();
        tokio::select! {
            _ = receive(from, &mut fed, opens) => {}
            // Ends when the reader is dropped, even while `from` or `to` blocks.
            _ = tokio::io::copy(&mut unused, &mut nowhere) => {}
            // A clean end of sending drops `stop`, which disables this branch.
            Ok(()) = stopped => {}
        }
        sending.abort();
    });
    (reader, writer)
}

async fn receive(
    mut from: impl AsyncRead + Unpin,
    to: &mut (impl AsyncWrite + Unpin),
    mut records: Opens,
) -> io::Result<()> {
    loop {
        let mut head = [0u8; 4];
        let mut got = 0;
        while got < head.len() {
            match from.read(&mut head[got..]).await? {
                0 if got == 0 => return Ok(()),
                0 => return Err(cut()),
                n => got += n,
            }
        }
        let mut sealed = vec![0; length(head)?];
        from.read_exact(&mut sealed).await?;
        to.write_all(&records.content(&sealed)?).await?;
    }
}

async fn send(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin, mut records: Seals) -> io::Result<()> {
    let mut content = vec![0; MAX_CONTENT];
    loop {
        let n = from.read(&mut content).await?;
        if n == 0 {
            return to.shutdown().await;
        }
        to.write_all(&records.record(&content[..n])?).await?;
        to.flush().await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn state() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("h0x-core line é {}", crate::platform::random_hex()))
    }

    fn names(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap();
        let mut names: Vec<String> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn hello(line: &str) -> String {
        let line: Value = serde_json::from_str(line).unwrap();
        line["params"]["hello"].as_str().unwrap().into()
    }

    /// The dialing side and the accepting side.
    fn pair() -> (Channel, Channel) {
        let server = ServerKey::generate();
        let (line, dialing) = dial();
        let (answer, far) = accept(&hello(&line), &server).unwrap();
        let (_, near) = dialing.finish(&answer, Some(&server.fp())).unwrap();
        (near, far)
    }

    fn bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn sealed(records: Seals, contents: &[&[u8]]) -> Vec<u8> {
        let mut sealing = Sealing { to: Vec::new(), records };
        for content in contents {
            sealing.write_all(content).unwrap();
        }
        sealing.to
    }

    fn reading<R: Read>(records: Opens, from: R) -> Opening<R> {
        Opening { from, records, content: Cursor::default(), failed: false }
    }

    /// Cuts a wire at the stated lengths.
    fn split(mut wire: &[u8]) -> Vec<Vec<u8>> {
        let mut records = Vec::new();
        while let Some((head, _)) = wire.split_first_chunk::<4>() {
            let len = u32::from_be_bytes(*head) as usize;
            assert!((TAG + 1..=MAX_CONTENT + TAG).contains(&len), "{len}");
            let (record, rest) = wire.split_at(4 + len);
            records.push(record.to_vec());
            wire = rest;
        }
        assert!(wire.is_empty());
        records
    }

    #[test]
    fn the_key_is_made_once_and_kept_even_when_many_start_at_once() {
        let dir = state();
        let barrier = std::sync::Barrier::new(8);
        let start = || {
            barrier.wait();
            key(&dir).unwrap().to_bytes()
        };
        let keys: Vec<[u8; 32]> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8).map(|_| scope.spawn(start)).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        assert!(keys.iter().all(|other| *other == keys[0]), "one key for all");
        assert!(key(&dir).unwrap().to_bytes() == keys[0], "and later");
        let path = dir.join("line.key");
        assert!(std::fs::read_to_string(&path).unwrap() == e2e::b64(&keys[0]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // A start that was cut off left its temporary file.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(dir.join("line.key.tmp"), "cut").unwrap();
        assert!(key(&dir).unwrap().to_bytes() != keys[0], "a deleted key is replaced");
        assert_eq!(names(&dir), ["line.key", "line.key.lock"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_key_file_is_an_error_that_names_it_and_stays_as_it_is() {
        let dir = state();
        crate::platform::private_dir(&dir).unwrap();
        let path = dir.join("line.key");
        let good = e2e::b64(&ServerKey::generate().to_bytes());
        let damaged: [Vec<u8>; 12] = [
            Vec::new(),
            b"\n".to_vec(),
            good.as_bytes()[..20].to_vec(),
            good.as_bytes()[..42].to_vec(),
            format!("{good}A").into_bytes(),
            format!("{good}=").into_bytes(),
            vec![0xff, 0xfe, 0],
            vec![7; 32],
            e2e::b64(&[1; 31]).into_bytes(),
            e2e::b64(&[1; 33]).into_bytes(),
            e2e::b64(&[0; 32]).into_bytes(),
            e2e::b64(&[0xff; 32]).into_bytes(),
        ];
        for content in damaged {
            std::fs::write(&path, &content).unwrap();
            let error = key(&dir).err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let text = error.to_string();
            assert!(text.contains(&path.display().to_string()) && text.contains("delete it"), "{text}");
            assert_eq!(std::fs::read(&path).unwrap(), content);
            assert_eq!(names(&dir), ["line.key"]);
        }

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(key(&dir).err().unwrap().to_string().contains("line.key"), "unreadable is not absent");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_handshake_gives_the_key_seen_and_a_channel_both_ways() {
        let server = ServerKey::generate();
        for pinned in [None, Some(server.fp())] {
            let (line, dialing) = dial();
            assert!(!line.strip_suffix('\n').unwrap().contains(['\n', '\r']));
            let sent: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(sent["jsonrpc"], "2.0");
            assert_eq!(sent["id"], 0);
            assert_eq!(sent["method"], "secure");
            assert!(serde_json::from_str::<Value>(&hello(&line)).unwrap().is_object());

            let (answer, mut far) = accept(&hello(&line), &server).unwrap();
            let (seen, mut near) = dialing.finish(&answer, pinned.as_deref()).unwrap();
            assert_eq!(seen, server.fp());
            assert_eq!(far.open(&near.seal(b"there").unwrap()).unwrap(), b"there");
            assert_eq!(near.open(&far.seal(b"back").unwrap()).unwrap(), b"back");
        }
    }

    /// What the dialing side says to an answer changed on the way.
    fn refused(server: &ServerKey, change: impl Fn(&mut Value)) -> Option<Refused> {
        let (line, dialing) = dial();
        let (answer, _) = accept(&hello(&line), server).unwrap();
        let mut answer: Value = serde_json::from_str(&answer).unwrap();
        change(&mut answer);
        dialing.finish(&answer.to_string(), Some(&server.fp())).err()
    }

    #[test]
    fn another_key_is_told_apart_from_a_broken_answer() {
        let server = ServerKey::generate();
        let other = ServerKey::generate();
        for pinned in [other.fp(), String::new(), server.fp()[1..].to_string()] {
            let (line, dialing) = dial();
            let (answer, _) = accept(&hello(&line), &server).unwrap();
            assert_eq!(dialing.finish(&answer, Some(&pinned)).err(), Some(Refused::OtherKey), "{pinned:?}");
        }

        let with = |field: &str, value: &Value| refused(&server, |answer| answer[field] = value.clone());
        assert_eq!(with("v", &json!(1)), None, "unchanged");
        assert_eq!(with("s", &json!(e2e::b64(&other.public()))), Some(Refused::OtherKey));
        let off_curve = json!(e2e::b64(&[4; 65]));
        // A good length with a worthless X25519 part.
        let mut weak = [7u8; 1120];
        weak[1088..].fill(0);
        for (field, value) in [
            ("c", Value::Null),
            ("c", json!("")),
            ("c", json!("!!!!")),
            ("c", json!(7)),
            ("c", json!(e2e::b64(&[7; 1119]))),
            ("c", json!(e2e::b64(&[7; 1121]))),
            ("c", json!(e2e::b64(&weak))),
            ("v", json!(2)),
            ("s", json!("")),
            ("s", off_curve.clone()),
            ("e", off_curve),
            ("n", json!(e2e::b64(&[1; 31]))),
        ] {
            assert_eq!(with(field, &value), Some(Refused::Invalid), "{field}: {value}");
        }
        let without = refused(&server, |answer| {
            answer.as_object_mut().unwrap().remove("c");
        });
        assert_eq!(without, Some(Refused::Invalid));
        for answer in ["", "null", "{}", "[]", r#"{"v":1"#] {
            assert_eq!(dial().1.finish(answer, None).err(), Some(Refused::Invalid), "{answer}");
        }
    }

    #[test]
    fn a_hello_without_the_quantum_safe_part_or_with_a_bad_one_is_not_accepted() {
        let server = ServerKey::generate();
        let good: Value = serde_json::from_str(&hello(&dial().0)).unwrap();
        assert!(accept(&good.to_string(), &server).is_ok());
        let mut hellos: Vec<String> = ["", "null", "{}", "[]"].map(String::from).into();
        let mut without = good.clone();
        without.as_object_mut().unwrap().remove("k");
        hellos.push(without.to_string());
        for (field, value) in [
            ("k", Value::Null),
            ("k", json!("")),
            ("k", json!("!!!!")),
            ("k", json!(e2e::b64(&[1; 1215]))),
            ("v", json!(2)),
            ("d", json!("")),
            ("e", json!(e2e::b64(&[4; 65]))),
            ("n", json!(e2e::b64(&[1; 31]))),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            hellos.push(bad.to_string());
        }
        for bad in hellos {
            assert_eq!(accept(&bad, &server).err().unwrap().kind(), io::ErrorKind::InvalidData, "{bad}");
        }
    }

    #[test]
    fn no_other_line_and_not_the_sender_itself_opens_a_record() {
        let server = ServerKey::generate();
        let (first, second) = (dial(), dial());
        let hellos = [&first.0, &second.0].map(|line| serde_json::from_str::<Value>(&hello(line)).unwrap());
        for field in ["d", "e", "n", "k"] {
            assert_ne!(hellos[0][field], hellos[1][field], "{field}");
        }
        let (answer, mut far) = accept(&hello(&first.0), &server).unwrap();
        let (_, mut repeated) = accept(&hello(&first.0), &server).unwrap();
        let (_, mut other) = accept(&hello(&second.0), &server).unwrap();
        let (_, mut near) = first.1.finish(&answer, None).unwrap();
        let record = near.seal(b"x").unwrap();
        assert!(other.open(&record).is_err(), "another dial");
        assert!(repeated.open(&record).is_err(), "the same hello sent again");
        assert_eq!(far.open(&record).unwrap(), b"x");

        for side in [near, far] {
            let (opens, seals) = sides(side, KEY_BUDGET);
            let own = sealed(seals, &[b"mine"]);
            assert!(reading(opens, Cursor::new(own)).read(&mut [0; 8]).is_err(), "sent back to its sender");
        }
    }

    /// One byte at a time, interrupted before each.
    struct Trickle {
        from: Cursor<Vec<u8>>,
        pause: bool,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.pause = !self.pause;
            if self.pause {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(1);
            Read::read(&mut self.from, &mut buf[..n])
        }
    }

    #[test]
    fn blocking_streams_carry_every_size_in_records_of_the_stated_length() {
        for size in [0, 1, MAX_CONTENT, MAX_CONTENT + 1, 1 << 20] {
            for trickle in [false, true] {
                let (near, far) = pair();
                let (from, to) = if trickle { (far, near) } else { (near, far) };
                let content = bytes(size);
                let (_, mut sealing) = blocking(from, io::empty(), Vec::new());
                let mut rest = &content[..];
                loop {
                    let before = sealing.to.len();
                    let n = sealing.write(rest).unwrap();
                    assert_eq!(n, rest.len().min(MAX_CONTENT));
                    assert_eq!(sealing.to.len() - before, if n == 0 { 0 } else { 4 + n + TAG });
                    if n == 0 {
                        break;
                    }
                    rest = &rest[n..];
                }
                sealing.flush().unwrap();
                assert_eq!(split(&sealing.to).len(), size.div_ceil(MAX_CONTENT));

                let wire = Cursor::new(sealing.to);
                let inner: Box<dyn Read> =
                    if trickle { Box::new(Trickle { from: wire, pause: false }) } else { Box::new(wire) };
                let (mut opening, _) = blocking(to, inner, io::sink());
                assert_eq!(opening.read(&mut []).unwrap(), 0);
                let mut got = Vec::new();
                opening.read_to_end(&mut got).unwrap();
                assert!(got == content, "{size}");
                assert_eq!(opening.read(&mut [0; 8]).unwrap(), 0, "a plain end stays one");
            }
        }
    }

    /// Reads `wire`, which must fail; gives the opener back for the next try.
    fn fails(records: Opens, wire: Vec<u8>) -> (Opens, io::Error) {
        let mut opening = reading(records, Cursor::new(wire));
        let mut buf = [0u8; 64];
        let error = opening.read(&mut buf).unwrap_err();
        assert!(opening.read(&mut buf).is_err(), "only errors follow");
        assert_eq!(buf, [0; 64], "nothing of the record is given out");
        (opening.records, error)
    }

    #[test]
    fn a_changed_byte_or_an_end_inside_the_first_two_records_is_an_error() {
        let (near, far) = pair();
        let contents: [&[u8]; 2] = [b"first", b"second"];
        let wire = split(&sealed(sides(near, KEY_BUDGET).1, &contents));
        let (mut opens, _) = sides(far, KEY_BUDGET);
        for (record, content) in wire.iter().zip(contents) {
            for at in 0..record.len() {
                for bit in [1, 0x80] {
                    let mut bad = record.clone();
                    bad[at] ^= bit;
                    // A good record waits behind it.
                    bad.extend_from_slice(record);
                    opens = fails(opens, bad).0;
                }
            }
            for cut in 1..record.len() {
                let (records, error) = fails(opens, record[..cut].to_vec());
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{cut}");
                opens = records;
            }
            let mut opening = reading(opens, Cursor::new(record.clone()));
            let mut got = Vec::new();
            opening.read_to_end(&mut got).unwrap();
            assert_eq!(got, content, "the unchanged record opens");
            opens = opening.records;
        }
    }

    #[test]
    fn a_repeated_swapped_or_left_out_record_is_an_error() {
        let orders: [(&[usize], usize); 4] = [(&[0, 0, 1], 1), (&[1, 0, 2], 0), (&[0, 2, 1], 1), (&[2], 0)];
        for (order, good) in orders {
            let (near, far) = pair();
            let records = split(&sealed(sides(near, KEY_BUDGET).1, &[b"one", b"two", b"three"]));
            let wire: Vec<u8> = order.iter().flat_map(|&i| records[i].clone()).collect();
            let (mut opening, _) = blocking(far, Cursor::new(wire), io::sink());
            for _ in 0..good {
                let mut buf = [0u8; 8];
                let n = opening.read(&mut buf).unwrap();
                assert_eq!(&buf[..n], b"one");
            }
            let mut buf = [0u8; 8];
            for _ in 0..3 {
                assert!(opening.read(&mut buf).is_err(), "{order:?}");
            }
            assert_eq!(buf, [0; 8]);
        }
    }

    #[test]
    fn a_bad_length_is_refused_before_anything_more_is_read() {
        let (mut opens, _) = sides(pair().1, KEY_BUDGET);
        for len in [0, 1, 16, 16401, 1 << 24, u32::MAX] {
            let mut wire = len.to_be_bytes().to_vec();
            wire.extend_from_slice(&[0; 64]);
            let mut opening = reading(opens, Cursor::new(wire));
            assert_eq!(opening.read(&mut [0; 8]).unwrap_err().kind(), io::ErrorKind::InvalidData, "{len}");
            assert_eq!(opening.from.position(), 4, "{len}");
            opens = opening.records;
        }
    }

    #[test]
    fn a_blocking_direction_ends_after_its_last_allowed_record() {
        for swap in [false, true] {
            let (near, far) = pair();
            let (one, two) = if swap { (far, near) } else { (near, far) };
            let small = 1 + RECORD_COST;
            let (one_opens, one_seals) = sides(one, 3 * small);
            let (two_opens, two_seals) = sides(two, 4 * small);
            assert!(sides(pair().0, 3 * small).1.record(&[0; MAX_CONTENT]).is_err(), "a full one costs more");

            let mut sealing = Sealing { to: Vec::new(), records: one_seals };
            for i in 0..3 {
                sealing.write_all(&[i]).unwrap();
            }
            let wire = sealing.to.clone();
            for _ in 0..2 {
                assert!(sealing.write(b"x").is_err());
            }
            assert_eq!(sealing.to, wire, "nothing more on the wire");
            let mut got = Vec::new();
            reading(two_opens, Cursor::new(wire)).read_to_end(&mut got).unwrap();
            assert_eq!(got, [0, 1, 2]);

            let wire = sealed(two_seals, &[&[0], &[1], &[2], &[3]]);
            let mut opening = reading(one_opens, Cursor::new(wire));
            let mut got = Vec::new();
            assert!(opening.read_to_end(&mut got).is_err());
            assert_eq!(got, [0, 1, 2]);
            assert!(opening.read(&mut [0; 8]).is_err());
        }
    }

    /// The caller's ends of a spawned line and the far ends of its inner halves.
    struct Line {
        reader: DuplexStream,
        writer: DuplexStream,
        from: DuplexStream,
        to: DuplexStream,
    }

    fn line(channel: Channel, limit: u64, room: usize) -> Line {
        let (from, inner_from) = tokio::io::duplex(room);
        let (to, inner_to) = tokio::io::duplex(room);
        let (reader, writer) = spawn_limited(channel, inner_from, inner_to, limit);
        Line { reader, writer, from, to }
    }

    async fn soon(test: impl Future<Output = ()>) {
        tokio::time::timeout(Duration::from_secs(60), test).await.expect("the line hangs");
    }

    /// Waits until the task has dropped its half; gives what came before that.
    async fn gone(mut end: DuplexStream) -> Vec<u8> {
        let mut rest = Vec::new();
        end.read_to_end(&mut rest).await.unwrap();
        assert!(end.write_all(b"x").await.is_err(), "closed but still held");
        rest
    }

    async fn unwritable(mut writer: DuplexStream) {
        while writer.write_all(b"x").await.is_ok() {}
    }

    /// Waits until both tasks have ended; gives the unread plain and sealed bytes.
    async fn over(mut line: Line) -> (Vec<u8>, Vec<u8>) {
        let mut plain = Vec::new();
        line.reader.read_to_end(&mut plain).await.unwrap();
        gone(line.from).await;
        let wire = gone(line.to).await;
        unwritable(line.writer).await;
        (plain, wire)
    }

    #[tokio::test]
    async fn spawned_lines_carry_more_than_their_buffers_both_ways_at_once() {
        soon(async {
            let (near, far) = pair();
            let (near_to, far_from) = tokio::io::duplex(700);
            let (far_to, near_from) = tokio::io::duplex(700);
            let (mut near_reader, mut near_writer) = spawn(near, near_from, near_to);
            let (mut far_reader, mut far_writer) = spawn(far, far_from, far_to);
            let there = bytes(1 << 20);
            let back: Vec<u8> = there.iter().rev().copied().collect();
            let (mut got_there, mut got_back) = (vec![0; 1 << 20], vec![0; 1 << 20]);
            let (sent, answered, arrived, returned) = tokio::join!(
                near_writer.write_all(&there),
                far_writer.write_all(&back),
                far_reader.read_exact(&mut got_there),
                near_reader.read_exact(&mut got_back),
            );
            sent.unwrap();
            answered.unwrap();
            arrived.unwrap();
            returned.unwrap();
            assert!(got_there == there && got_back == back);

            drop((far_reader, far_writer));
            assert_eq!(near_reader.read_to_end(&mut got_back).await.unwrap(), 0);
            unwritable(near_writer).await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_close_or_a_bad_record_ends_the_line_after_the_good_content() {
        soon(async {
            for how in ["closed", "cut in the length", "cut in the body", "changed", "bad length"] {
                let (near, far) = pair();
                let mut records = split(&sealed(sides(far, KEY_BUDGET).1, &[b"good", b"next"]));
                let last = &mut records[1];
                match how {
                    "closed" => last.clear(),
                    "cut in the length" => last.truncate(3),
                    "cut in the body" => last.truncate(9),
                    "changed" => last[10] ^= 1,
                    _ => last[0] = 0xff,
                }
                let mut line = line(near, KEY_BUDGET, 1024);
                line.from.write_all(&records.concat()).await.unwrap();
                if how.starts_with('c') && how != "changed" {
                    line.from.shutdown().await.unwrap();
                }
                let (plain, wire) = over(line).await;
                assert_eq!(plain, b"good", "{how}");
                assert!(wire.is_empty(), "{how}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn dropping_the_reader_ends_both_tasks_wherever_they_wait() {
        soon(async {
            for waits_in in ["inner read", "inner write", "full reader"] {
                let (near, far) = pair();
                let Line { reader, mut writer, mut from, mut to } = line(near, KEY_BUDGET, 8);
                match waits_in {
                    "inner read" => tokio::task::yield_now().await,
                    "inner write" => {
                        writer.write_all(&bytes(40_000)).await.unwrap();
                        to.read_exact(&mut [0; 1]).await.unwrap();
                    }
                    _ => {
                        let flood = sealed(sides(far, KEY_BUDGET).1, &[&bytes(5 * MAX_CONTENT)]);
                        from.write_all(&flood).await.unwrap();
                    }
                }
                drop(reader);
                assert!(gone(from).await.is_empty(), "{waits_in}");
                assert!(gone(to).await.len() < 100, "{waits_in}");
                unwritable(writer).await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn an_unread_flood_leaves_the_other_direction_working_and_a_dropped_writer_only_ends_its_own() {
        soon(async {
            let (near, far) = pair();
            let (far_opens, far_seals) = sides(far, KEY_BUDGET);
            let flood = bytes(6 * MAX_CONTENT);
            let wire = sealed(far_seals, &[&flood]);
            let (first, last) = wire.split_at(5 * (4 + MAX_CONTENT + TAG));
            let Line { mut reader, mut writer, mut from, mut to } = line(near, KEY_BUDGET, 1000);
            // The fifth record does not fit the reader's buffer any more.
            from.write_all(first).await.unwrap();

            let content = bytes(1 << 20);
            let mut sent = Vec::new();
            let (written, read) = tokio::join!(
                async {
                    let written = writer.write_all(&content).await;
                    drop(writer);
                    written
                },
                to.read_to_end(&mut sent),
            );
            written.unwrap();
            read.unwrap();
            assert!(gone(to).await.is_empty());
            let mut got = Vec::new();
            reading(far_opens, Cursor::new(sent)).read_to_end(&mut got).unwrap();
            assert!(got == content, "all that the dropped writer held arrived");

            let mut got = vec![0; flood.len()];
            let (written, read) = tokio::join!(from.write_all(last), reader.read_exact(&mut got));
            written.unwrap();
            read.unwrap();
            assert!(got == flood, "reading goes on");
            drop(reader);
            gone(from).await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_failing_inner_write_ends_the_line() {
        soon(async {
            let Line { mut reader, mut writer, from, to } = line(pair().0, KEY_BUDGET, 1024);
            drop(to);
            writer.write_all(b"x").await.unwrap();
            assert_eq!(reader.read_to_end(&mut Vec::new()).await.unwrap(), 0);
            gone(from).await;
            unwritable(writer).await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_spawned_direction_ends_after_its_last_allowed_record() {
        soon(async {
            for swap in [false, true] {
                let sorted = |(near, far)| if swap { (far, near) } else { (near, far) };
                let (one, two): (Channel, Channel) = sorted(pair());
                let mut sending = line(one, 3 * (1 + RECORD_COST), 1024);
                let mut wire = Vec::new();
                for i in 0..3 {
                    sending.writer.write_all(&[i]).await.unwrap();
                    let mut record = [0; 4 + 1 + TAG];
                    sending.to.read_exact(&mut record).await.unwrap();
                    wire.extend_from_slice(&record);
                }
                sending.writer.write_all(b"x").await.unwrap();
                assert_eq!(over(sending).await, (Vec::new(), Vec::new()), "no fourth record");
                let mut got = Vec::new();
                reading(sides(two, KEY_BUDGET).0, Cursor::new(wire)).read_to_end(&mut got).unwrap();
                assert_eq!(got, [0, 1, 2]);

                let (one, two) = sorted(pair());
                let mut receiving = line(one, 3 * (1 + RECORD_COST), 1024);
                let wire = sealed(sides(two, KEY_BUDGET).1, &[&[0], &[1], &[2], &[3]]);
                receiving.from.write_all(&wire).await.unwrap();
                assert_eq!(over(receiving).await.0, [0, 1, 2]);
            }
        })
        .await;
    }
}
