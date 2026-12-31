//! What commands print for a person is fit to print; JSON and a program's own output are exact.
#![cfg(unix)] // the pseudo-terminal

mod common;

use common::Session;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::time::Duration;

const RAW: &str = "a\u{202e}b\tc\nd\r\u{1b}[31me\u{9b}\u{2067}f";
const SHOWN: &str = "ab c d [31mef";
const OUTPUT: &str = "\u{1b}[31mred\u{202e}\t\r\nlast \u{65e5}";

/// Answers every call with `reply`; a subscriber gets `events` a moment later.
fn serve(s: &Session, reply: &Value, events: &str) {
    let socket = s.socket();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let reply = format!("{}\n", json!({"jsonrpc": "2.0", "id": 1, "result": reply}));
    let events = events.to_string();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            let _ = stream.write_all(reply.as_bytes());
            if line.contains("\"events.subscribe\"") {
                std::thread::sleep(Duration::from_millis(300));
                let _ = stream.write_all(events.as_bytes());
            }
        }
    });
}

/// What a command prints on a terminal, line ends as the command wrote them.
fn on_a_terminal(s: &Session, args: &[&str]) -> String {
    // Not `pty.spawn`: on macOS it can wait for ever after the program ended.
    let spawn = "
import os, pty, select, sys
pid, fd = pty.fork()
if pid == 0:
    os.execvp(sys.argv[1], sys.argv[1:])
status = None
while True:
    if select.select([fd], [], [], 0.05)[0]:
        try:
            data = os.read(fd, 4096)
        except OSError:
            data = b''
        if data:
            sys.stdout.buffer.write(data)
            continue
        break
    if status is not None:
        break
    done, code = os.waitpid(pid, os.WNOHANG)
    status = code if done else None
if status is None:
    status = os.waitpid(pid, 0)[1]
sys.stdout.flush()
sys.exit(os.waitstatus_to_exitcode(status))
";
    let out = s
        .program("python3")
        .args(["-c", spawn, "sh", "-c", "exec \"$@\" </dev/null", "sh"])
        .arg(&s.bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n")
}

#[test]
fn every_command_prints_values_fit_to_print_and_json_exactly() {
    let s = Session::new();
    let reply = json!({
        "status": RAW, "turn": 1, "started": true, "key": RAW, "outcome": RAW, "address": RAW, "removed": RAW,
        "path": RAW, "bytes": 1, "argv": [RAW, RAW], "trashed": [RAW, RAW],
        "wait": {"terminal": RAW, "reason": "idle", "status": RAW, "turn": 1},
        "first_message": {"sent": false, "reason": RAW},
        "templates": [{"name": RAW, "description": RAW}, {"name": RAW, "error": RAW}],
        "sessions": [{"agent": RAW, "id": RAW, "title": RAW}],
    });
    serve(&s, &reply, "");
    let file = s.root.join("file");
    std::fs::write(&file, "x").unwrap();
    let file = file.to_str().unwrap();
    let v = SHOWN;
    let table: [(&[&str], String); 11] = [
        (
            &["send", "t1", "hi"],
            format!("sent at turn 1 ({v}); it started working\n{v} {v}, turn 1. Read: h0x-core read {v}"),
        ),
        (&["interrupt", "t1"], format!("sent {v}: {v}")),
        (&["rm", "t1"], format!("removed {v}")),
        (&["put", "t1", file], v.to_string()),
        (&["templates"], format!("{v:<16} {v}\n{v:<16} (broken: {v})")),
        (&["file", "write", "f", "--allow-empty"], format!("wrote {v} (1 bytes)")),
        (&["file", "edit", "f", "--old", "a", "--new", "b"], format!("edited {v}")),
        (&["session", "list"], format!("{v:<9} {v:<36} {v}")),
        (&["session", "resume", "claude", "id"], format!("{v} {v}")),
        (&["session", "trash", "claude", "id"], format!("moved to the trash:\n{v}\n{v}")),
        (&["run", "--bg", "true"], format!("{v} started; first message NOT sent: {v}")),
    ];
    for (args, want) in table {
        assert_eq!(on_a_terminal(&s, args), format!("{want}\n"), "{args:?}");
        let got = s.json(args);
        if args[0] == "run" {
            assert_eq!((&got["address"], &got["first_message"]), (&reply["address"], &reply["first_message"]));
        } else {
            assert_eq!(got, reply, "{args:?}");
        }
    }
}

#[test]
fn a_programs_own_output_is_passed_on_byte_for_byte() {
    let s = Session::new();
    let reply = json!({
        "address": RAW, "output": OUTPUT, "text": OUTPUT, "first_message": {"sent": false, "reason": RAW},
        "wait": {"reason": "exit", "exit_code": 0, "status": RAW}, "code": 0,
        // ESC [ 3 1 m, FF, 00, CR LF, and no line end after the last byte.
        "stdout": "G1szMW3/AA0KeA==", "stderr": "G1szMW3/",
    });
    serve(&s, &reply, "");
    let ran = s.core(&["run", "true"]);
    let want = format!("{OUTPUT}\n[h0x-core] first message NOT sent: {SHOWN}\n");
    assert_eq!((ran.status.code(), String::from_utf8(ran.stdout).unwrap()), (Some(0), want));
    assert_eq!(s.core(&["read", "t1"]).stdout, format!("{OUTPUT}\n").as_bytes());
    let exec = s.core(&["exec", "true"]);
    assert_eq!(exec.stdout, b"\x1b[31m\xff\0\r\nx");
    assert_eq!(exec.stderr, b"\x1b[31m\xff");
}

#[test]
fn the_note_after_a_run_is_fit_to_print() {
    let s = Session::new();
    serve(&s, &json!({"address": RAW, "output": "", "wait": {"reason": RAW, "status": RAW}}), "");
    let out = s.core(&["run", "true"]);
    let want = format!("[h0x-core] {SHOWN} is {SHOWN}: h0x-core send {SHOWN} <text>\n");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), want);

    let older = Session::new();
    serve(&older, &json!({"address": format!("{RAW}/t1")}), "");
    let out = older.core(&["run", "true"]);
    let want = format!(
        "[h0x-core] started as {SHOWN}/t1, not waited on: that h0x-core is older: h0x-core machine update {SHOWN}\n"
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap(), want);
}

#[test]
fn events_are_one_line_each_for_a_person_and_exact_in_json() {
    let s = Session::new();
    let event = |params: Value| json!({"jsonrpc": "2.0", "method": "event", "params": params});
    let events = [
        event(json!({"terminal": RAW, "type": RAW, "data": {RAW: [RAW, null]}})),
        event(json!({"type": "doc", "machine": RAW, "data": {"name": RAW, "version": 2}})),
        event(json!({"terminal": null, "type": null, "data": null})),
    ]
    .map(|e| format!("{e}\n"))
    .concat();
    let snapshot = json!({"terminals": []});
    serve(&s, &snapshot, &events);
    let v = SHOWN;
    let want = format!(
        "no live terminals\n{v:<6} {v:<10} {{\"{v}\":[\"{v}\",null]}}\n{v}/{v}  doc  version 2\n{:<6} {:<10} null\n",
        "?", "?"
    );
    assert_eq!(on_a_terminal(&s, &["events"]), want);
    let exact = String::from_utf8(s.core(&["--json", "events"]).stdout).unwrap();
    assert_eq!(exact, format!("{snapshot}\n{events}"));
}
