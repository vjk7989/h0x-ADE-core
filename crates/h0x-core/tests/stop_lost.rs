//! `server stop` and `server restart` while a holder does not answer.
#![cfg(unix)]
mod common;

use common::{Session, run, wait_until};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PASS: u8 = 0;
const REFUSE: u8 = 1;
const SILENT: u8 = 2;
// Frames on the way to a holder (`holder_proto`).
const GOODBYE: u8 = 7;
const FOREGROUND: u8 = 8;

/// Stands in front of a real holder: new connections go through, end at once, or get no answer.
struct Door {
    /// The goodbye comes behind questions that core asks all the time; the answers find its end closed.
    late: Arc<AtomicBool>,
    mode: Arc<AtomicU8>,
    silent: Arc<AtomicUsize>,
    open: Arc<Mutex<Vec<UnixStream>>>,
    done: Arc<AtomicBool>,
    path: PathBuf,
    actual: PathBuf,
}

impl Door {
    fn new(s: &Session) -> Door {
        let dir = std::fs::read_dir(s.root.join("run/h0x-core")).unwrap();
        let path = dir.flatten().map(|e| e.path()).find(|p| p.to_string_lossy().contains(".holder.")).unwrap();
        let actual = s.root.join("actual.sock");
        std::fs::rename(&path, &actual).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        let door = Door {
            late: Default::default(),
            mode: Default::default(),
            silent: Default::default(),
            open: Default::default(),
            done: Default::default(),
            path,
            actual: actual.clone(),
        };
        let (mode, silent, open, done) = (door.mode.clone(), door.silent.clone(), door.open.clone(), door.done.clone());
        let late = door.late.clone();
        std::thread::spawn(move || {
            for core in listener.incoming().flatten() {
                if done.load(SeqCst) {
                    return;
                }
                match mode.load(SeqCst) {
                    REFUSE => continue,
                    SILENT => silent.fetch_add(1, SeqCst),
                    _ => {
                        let Ok(holder) = UnixStream::connect(&actual) else { continue };
                        let (mut from, mut to) = (holder.try_clone().unwrap(), core.try_clone().unwrap());
                        std::thread::spawn(move || {
                            let _ = io::copy(&mut from, &mut to);
                            let _ = to.shutdown(Shutdown::Both);
                        });
                        let (from, late) = (core.try_clone().unwrap(), late.clone());
                        std::thread::spawn(move || {
                            let _ = to_holder(from, holder, &late);
                        });
                        0
                    }
                };
                open.lock().unwrap().push(core);
            }
        });
        door
    }

    fn set(&self, mode: u8) {
        self.mode.store(mode, SeqCst);
    }

    fn cut(&self) {
        self.open.lock().unwrap().drain(..).for_each(|c| drop(c.shutdown(Shutdown::Both)));
    }
}

fn to_holder(mut core: UnixStream, mut holder: UnixStream, late: &AtomicBool) -> io::Result<()> {
    loop {
        let mut frame = vec![0; 9];
        if let Err(e) = core.read_exact(&mut frame) {
            let _ = holder.shutdown(Shutdown::Both);
            return Err(e);
        }
        let len = u32::from_le_bytes(frame[5..9].try_into().unwrap()) as usize;
        frame.resize(9 + len, 0);
        core.read_exact(&mut frame[9..])?;
        if frame[0] == GOODBYE && late.load(SeqCst) {
            let ask_t1 = [FOREGROUND, 1, 0, 0, 0, 0, 0, 0, 0];
            holder.write_all(&ask_t1.repeat(500))?;
            holder.write_all(&frame)?;
            return holder.shutdown(Shutdown::Both);
        }
        holder.write_all(&frame)?;
    }
}

impl Drop for Door {
    fn drop(&mut self) {
        self.done.store(true, SeqCst);
        let _ = UnixStream::connect(&self.path);
        self.cut();
        let _ = std::fs::rename(&self.actual, &self.path);
    }
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn pid(s: &Session, t: &str) -> i32 {
    s.json(&["get", t])["pid"].as_i64().unwrap() as i32
}

fn holder(s: &Session) -> Option<i32> {
    s.json(&["server", "status"])["holder"]["pid"].as_i64().map(|pid| pid as i32)
}

/// A session with `t1` running, whose holder is behind a door. A holder without a core starts one after 1 s.
fn behind_a_door() -> (Session, Door, i32, i32) {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_HOLDER_GRACE_MS".into(), "1000".into()));
    run(&s, &["sleep", "300"]);
    let (program, first) = (pid(&s, "t1"), holder(&s).unwrap());
    let door = Door::new(&s);
    s.json(&["server", "restart"]);
    assert_eq!(holder(&s), Some(first));
    (s, door, program, first)
}

/// The link breaks and the first reconnect fails: the holder is tried again in 5 s.
fn lose(s: &Session, door: &Door) {
    door.set(REFUSE);
    door.cut();
    wait_until("the holder is out of reach", || holder(s).is_none());
    assert_eq!(s.json(&["get", "t1"])["state"], "live");
}

fn stop_ends(s: &Session, pids: &[i32]) {
    s.json(&["server", "stop"]);
    wait_until("the programs and holders end", || !pids.iter().any(|pid| alive(*pid)));
    // Longer than a holder waits before it starts a core.
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!s.connect_ok(), "a core came back after the stop");
}

#[test]
fn a_stop_while_a_lost_holder_is_being_tried_again_ends_it_and_its_program() {
    let (s, door, program, first) = behind_a_door();
    lose(&s, &door);
    door.set(SILENT);
    wait_until("a try is under way", || door.silent.load(SeqCst) > 0);
    door.set(PASS);
    stop_ends(&s, &[program, first]);
}

#[test]
fn a_stop_right_after_a_reconnect_ends_everything() {
    let (s, door, program, first) = behind_a_door();
    lose(&s, &door);
    door.set(PASS);
    wait_until("the holder is back", || !door.open.lock().unwrap().is_empty());
    stop_ends(&s, &[program, first]);
}

#[test]
fn a_stop_ends_a_linked_and_a_lost_holder() {
    let (s, door, program, first) = behind_a_door();
    lose(&s, &door);
    let second = run(&s, &["sleep", "300"]);
    let (other, new) = (pid(&s, &second), holder(&s).expect("a new holder for the new terminal"));
    assert_ne!(new, first);
    door.set(PASS);
    stop_ends(&s, &[program, first, other, new]);
}

#[test]
fn a_restart_keeps_the_program_of_a_lost_holder_reachable() {
    let (s, door, program, first) = behind_a_door();
    lose(&s, &door);
    door.set(PASS);
    s.json(&["server", "restart"]);
    let t = s.json(&["get", "t1"]);
    assert_eq!((t["state"].as_str(), t["pid"].as_i64()), (Some("live"), Some(program.into())), "{t}");
    assert!(alive(program));
    stop_ends(&s, &[program, first]);
}

/// The holder stands still until the stop is over, and notices that core left before it reads the goodbye.
#[test]
fn a_goodbye_read_after_core_left_still_ends_the_holder() {
    let (s, door, program, first) = behind_a_door();
    door.late.store(true, SeqCst);
    let frozen = Frozen::new(first);
    s.json(&["server", "stop"]);
    drop(frozen);
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!([alive(program), alive(first), s.connect_ok()], [false; 3], "[program, holder, core] still running");
}

/// Continues a stopped process however the test ends.
struct Frozen(i32);

impl Frozen {
    fn new(pid: i32) -> Frozen {
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        Frozen(pid)
    }
}

impl Drop for Frozen {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGCONT) };
    }
}

#[test]
fn a_silent_holder_a_restarted_core_never_reached_ends_after_the_stop() {
    let mut s = Session::new();
    s.env.push(("H0X_CORE_HOLDER_GRACE_MS".into(), "1000".into()));
    run(&s, &["sleep", "300"]);
    let (program, first) = (pid(&s, "t1"), holder(&s).unwrap());
    let frozen = Frozen::new(first);
    s.json(&["server", "restart"]);
    assert_eq!(holder(&s), None, "it does not answer the new core");
    s.json(&["server", "stop"]);
    drop(frozen);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!([alive(program), alive(first), s.connect_ok()], [false; 3], "[program, holder, core] still running");
}
