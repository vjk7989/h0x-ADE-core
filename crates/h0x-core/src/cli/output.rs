//! How results look to a person: rows, tables, one-line summaries.

use super::*;

/// The program's own status word, else live or how it ended, and its dot.
pub(crate) fn status(t: &Value) -> (String, &'static str) {
    const HOLLOW: &str = "\x1b[2m\u{25cb}\x1b[22m";
    if t["state"] != "live" {
        let word = match (t["exit_code"].as_i64(), t["signal"].as_i64()) {
            (Some(code), _) => format!("exit {code}"),
            (_, Some(sig)) => format!("signal {sig}"),
            _ => "ended".into(),
        };
        return (word, HOLLOW);
    }
    let Some(word) = t["status"]["state"].as_str() else { return ("running".into(), HOLLOW) };
    let dot = match word {
        "working" => "\x1b[33m\u{25cf}\x1b[39m",
        "blocked" | "error" => "\x1b[31m\u{25cf}\x1b[39m",
        "done" => "\x1b[32m\u{25cf}\x1b[39m",
        _ => "\u{25cf}",
    };
    (word.into(), dot)
}

/// Who runs in a terminal: the app it reports, else its program's name
/// (without its folder, `/` or Windows `\`).
pub(crate) fn agent(t: &Value) -> String {
    let program = t["argv"][0].as_str().unwrap_or_default();
    let name = program.rsplit(['/', '\\']).next().unwrap_or_default();
    t["status"]["app"].as_str().unwrap_or_else(|| name.strip_suffix(".exe").unwrap_or(name)).into()
}

/// The current folder, falling back to where the terminal started.
pub(crate) fn cwd(t: &Value) -> Option<&str> {
    t["foreground"]["cwd"].as_str().or_else(|| t["cwd"].as_str())
}

/// The last folder of a terminal's current cwd, `~` for home.
pub(super) fn folder(t: &Value) -> String {
    let cwd = cwd(t).unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() && cwd.trim_end_matches('/') == home.trim_end_matches('/') {
        return "~".into();
    }
    cwd.trim_end_matches('/').rsplit('/').next().filter(|f| !f.is_empty()).unwrap_or(cwd).into()
}

/// The picker's orders, Tab cycles them: last status change first (a program
/// that never reported counts from its start), what needs you first, by name.
pub(super) fn orders(terminals: &[Value]) -> Vec<(&'static str, Vec<Value>)> {
    fn recent(t: &Value) -> std::cmp::Reverse<u64> {
        std::cmp::Reverse(t["status_ms"].as_u64().or(t["created_ms"].as_u64()).unwrap_or(0))
    }
    fn need(t: &Value) -> u8 {
        match status(t).0.as_str() {
            "blocked" | "error" => 0,
            "working" => 1,
            // Done stays done after you looked (h0x-core can't tell): no more urgent than idle.
            "done" | "idle" => 2,
            _ => 3,
        }
    }
    fn label(t: &Value) -> String {
        let name = t["name"].as_str().filter(|n| !n.is_empty()).map(String::from);
        name.or_else(|| place(t)).unwrap_or_else(|| folder(t)).to_lowercase()
    }
    let by = |order: fn(&Value, &Value) -> std::cmp::Ordering| {
        let mut sorted = terminals.to_vec();
        sorted.sort_by(order);
        sorted
    };
    vec![
        ("recent", by(|a, b| recent(a).cmp(&recent(b)))),
        ("status", by(|a, b| need(a).cmp(&need(b)).then(recent(a).cmp(&recent(b))))),
        ("name", by(|a, b| label(a).cmp(&label(b)))),
    ]
}

/// The `where` label: where a viewer put it, in words ("h0x-core / review").
pub(super) fn place(t: &Value) -> Option<String> {
    t["labels"]["where"].as_str().filter(|w| !w.is_empty()).map(Into::into)
}

/// One row per terminal, children under their parent: a status dot, the
/// address, then name, agent, template and where (else folder) lined up, and
/// the status. With `header`, a dim title row goes first (for `h0x-core ls`; the
/// picker's rows speak for themselves).
pub(super) fn items(terminals: &[Value], header: bool) -> Vec<picker::Item> {
    const TITLES: [&str; 4] = ["NAME", "AGENT", "TEMPLATE", "WHERE"];
    // Records may come from another computer; only the color codes added here may reach the screen.
    let terminals: Vec<Value> = terminals.iter().map(cleaned).collect();
    let cells: Vec<[String; 4]> = terminals
        .iter()
        .map(|t| {
            let place = place(t).unwrap_or_else(|| folder(t));
            [
                t["name"].as_str().unwrap_or_default().into(),
                agent(t),
                t["template"].as_str().unwrap_or_default().into(),
                place,
            ]
        })
        .collect();
    let widths: Vec<usize> = (0..4)
        .map(|c| match cells.iter().map(|row| row[c].chars().count()).max().unwrap_or(0) {
            0 => 0,
            w if header => w.max(TITLES[c].len()),
            w => w,
        })
        .collect();
    // Template and folder are context: dimmed.
    let line = |row: &[String], dim: [bool; 4], last: &str| {
        let mut rest = String::new();
        for (c, cell) in row.iter().enumerate().filter(|(c, _)| widths[*c] > 0) {
            let pad = " ".repeat(widths[c] - cell.chars().count());
            let (on, off) = if dim[c] { ("\x1b[2m", "\x1b[22m") } else { ("", "") };
            rest.push_str(&format!("{on}{cell}{off}{pad}  "));
        }
        rest + &format!("\x1b[2m{last}\x1b[22m")
    };
    // Only built with a header: the widths fit the titles only then.
    let title = (header && !terminals.is_empty()).then(|| picker::Item {
        value: String::new(),
        mark: " ".into(),
        head: String::new(),
        rest: line(&TITLES.map(String::from), [true; 4], "STATUS"),
        short: String::new(),
        tail: "\x1b[2mSTATUS\x1b[22m".into(),
        parent: None,
    });
    let rows = terminals.iter().zip(cells).map(|(t, row)| {
        let (word, dot) = status(t);
        let place = place(t).unwrap_or_else(|| format!("{} \u{b7} {}", row[1], row[3]));
        let short =
            [row[0].as_str(), &place].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" \u{b7} ");
        picker::Item {
            value: t["address"].as_str().unwrap_or_default().into(),
            mark: dot.into(),
            head: t["address"].as_str().unwrap_or("?").into(),
            rest: line(&row, [false, false, true, false], &word),
            short,
            tail: format!("\x1b[2m{word}\x1b[22m"),
            parent: t["parent"].as_str().map(Into::into),
        }
    });
    title.into_iter().chain(rows).collect()
}

/// `v` with every string, keys too, fit to print on one line.
pub(super) fn cleaned(v: &Value) -> Value {
    match v {
        Value::String(s) => crate::status::one_line(s).into(),
        Value::Array(a) => a.iter().map(cleaned).collect(),
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (crate::status::one_line(k), cleaned(v))).collect()),
        v => v.clone(),
    }
}

/// The facts an agent acts on; `h0x-core get` has the full record.
pub(super) fn short(t: &Value) -> Value {
    let keep = ["address", "name", "template", "parent", "state", "turn", "exit_code", "signal", "reason", "cwd"];
    let mut out: serde_json::Map<String, Value> =
        keep.iter().filter_map(|k| t.get(*k).filter(|v| !v.is_null()).map(|v| (k.to_string(), v.clone()))).collect();
    if let Some(word) = t["status"]["state"].as_str() {
        out.insert("status".into(), word.into());
    }
    // What and where, as a person's ls shows them: agents find each other this way.
    out.insert("agent".into(), agent(t).into());
    if let Some(place) = place(t) {
        out.insert("where".into(), place.into());
    }
    Value::Object(out)
}

pub(super) fn describe_wait(r: &Value) -> String {
    let r = &cleaned(r);
    let t = r["terminal"].as_str().unwrap_or("?");
    let mut lines: Vec<String> = r["children"].as_array().into_iter().flatten().map(describe_wait).collect();
    if r["reason"] == "message" || !r["from"].is_null() {
        lines.insert(0, format!("a message from {} (already in your input)", r["from"].as_str().unwrap_or("a person")));
        // A wait on one terminal, cut short: say where that one stands.
        if r["ended"] == false && lines.len() == 1 {
            let word = r["status"].as_str().unwrap_or("no status");
            lines.push(format!("{t} still running: {word}, turn {} (wait again to keep waiting)", r["turn"]));
        }
    }
    if r["reason"] == "children" && lines.is_empty() {
        return "no children are working".into();
    }
    if !lines.is_empty() {
        return lines.join("\n");
    }
    let word = r["status"].as_str().unwrap_or("no status");
    match r["reason"].as_str() {
        Some("exit") => format!("{t} exited (exit {}, turn {})", r["exit_code"], r["turn"]),
        Some("timeout") => format!("{t} still running: {word}, turn {} (wait again to keep waiting)", r["turn"]),
        Some("output") => format!("{t} printed it ({word}, turn {})", r["turn"]),
        Some("not_started") => format!("{t} hasn't started on it ({word}): h0x-core read {t}, then h0x-core wait {t}"),
        Some("running") => format!("{t} still running: {word}, turn {}", r["turn"]),
        _ => format!("{t} {word}, turn {}. Read: h0x-core read {t}", r["turn"]),
    }
}

pub(super) fn summary(t: &Value) -> String {
    match t["state"].as_str() {
        Some("live") => match t["status"]["state"].as_str() {
            Some(word) => format!("live, {word} (turn {})", t["turn"]),
            None => "live".into(),
        },
        _ => {
            let reason = t["reason"].as_str().unwrap_or("finished");
            match (t["exit_code"].as_i64(), t["signal"].as_i64()) {
                (Some(code), _) => format!("finished ({reason}, exit {code})"),
                (_, Some(sig)) => format!("finished ({reason}, signal {sig})"),
                _ => format!("finished ({reason})"),
            }
        }
    }
}

pub(super) fn command(t: &Value) -> String {
    let argv: Vec<&str> = t["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    argv.join(" ")
}

pub(super) fn table(r: &Value) -> String {
    let mut out = String::new();
    let cols = if std::io::stdout().is_terminal() { crate::attach::window_size().0 as usize } else { usize::MAX };
    for line in picker::table(&items(r["terminals"].as_array().map(Vec::as_slice).unwrap_or_default(), true), cols) {
        out.push_str(&line);
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("no live terminals\n");
    }
    for m in r["machines"].as_array().into_iter().flatten().filter(|m| m["state"] != "connected") {
        out.push_str(&format!("{}: {}\n", m["name"].as_str().unwrap_or("?"), line_state(m)));
    }
    match r["hidden_finished"].as_u64() {
        Some(n) if n > 0 => out.push_str(&format!("{n} finished hidden (--all)")),
        _ => {
            out.pop();
        }
    }
    out
}

/// How a machine's line is: "connected", "unreachable since 14:02 (why)", ...
pub(super) fn line_state(m: &Value) -> String {
    let since = m["since_ms"].as_u64().map(|ms| {
        let ago = crate::runtime::now_ms().saturating_sub(ms) / 1000;
        match ago {
            0..60 => format!(" for {ago}s"),
            60..3600 => format!(" for {}m", ago / 60),
            _ => format!(" for {}h", ago / 3600),
        }
    });
    let why = m["why"].as_str().map(|w| format!(" ({w})")).unwrap_or_default();
    match m["state"].as_str() {
        Some("needs_login") => {
            let keys = if cfg!(windows) { "set up its SSH keys, then " } else { "" };
            format!(
                "needs login{}: {keys}h0x-core machine login {}",
                since.unwrap_or_default(),
                m["name"].as_str().unwrap_or("?")
            )
        }
        Some("needs_update") => {
            format!("needs an h0x-core update: h0x-core machine update {}", m["name"].as_str().unwrap_or("?"))
        }
        Some("connected") if m["encryption"].is_string() => {
            let layer = if m["encryption"] == "quantum-safe" { "quantum-safe key exchange" } else { "ssh only" };
            let kex = match m["ssh_kex"].as_str() {
                Some(name) if name.starts_with("mlkem") || name.starts_with("sntrup") => {
                    format!("{name}, quantum-safe")
                }
                Some(name) => format!("{name}, standard"),
                None => "not known".into(),
            };
            format!("connected ({layer}; ssh: {kex})")
        }
        Some(state) => format!("{state}{}{why}", since.unwrap_or_default()),
        None => "?".into(),
    }
}

pub(super) fn describe(t: &Value) -> String {
    let t = &cleaned(t);
    let labels: Vec<String> = t["labels"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
        .collect();
    let mut description = format!(
        "{} {}\n  name: {}\n  parent: {}\n  command: {}\n  cwd: {}\n  pid: {}\n  labels: {}",
        t["address"].as_str().unwrap_or("?"),
        summary(t),
        t["name"].as_str().unwrap_or("-"),
        t["parent"].as_str().unwrap_or("-"),
        command(t),
        cwd(t).unwrap_or("-"),
        t["pid"],
        if labels.is_empty() { "-".into() } else { labels.join(" ") },
    );
    if let Some(first) = t.get("first_message").filter(|f| f["sent"] == false) {
        description.push_str(&format!("\n  first message NOT sent: {}", first["reason"].as_str().unwrap_or("?")));
    }
    description
}

/// An exec's output as the program wrote it, then its exit code as ours.
pub(super) fn exec_out(r: &Value) -> ! {
    use std::io::Write;
    let bytes = |key: &str| crate::put::decode(r[key].as_str().unwrap_or_default()).unwrap_or_default();
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    let _ = out.write_all(&bytes("stdout")).and_then(|_| out.flush());
    let _ = err.write_all(&bytes("stderr"));
    if r["truncated"] == true {
        let _ = writeln!(err, "[h0x-core] output cut: kept the first 8 MB of stdout, 1 MB of stderr");
    }
    let code = match (r["timed_out"].as_bool(), r["code"].as_i64(), r["signal"].as_i64()) {
        (Some(true), _, _) => {
            let _ = writeln!(err, "[h0x-core] timed out after {} ms: ended", r["ms"]);
            124
        }
        (_, Some(code), _) => code as i32,
        (_, _, Some(signal)) => 128 + signal as i32,
        _ => 1,
    };
    let _ = err.flush();
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_is_the_program_name_without_its_folder() {
        let agent = |program: &str| super::agent(&json!({"argv": [program]}));
        for (program, name) in [
            ("/usr/local/bin/claude", "claude"),
            (r"C:\Users\me\.local\bin\claude.exe", "claude"),
            (r"C:/tools\codex.exe", "codex"),
            ("opencode", "opencode"),
            ("", ""),
        ] {
            assert_eq!(agent(program), name, "{program}");
        }
        assert_eq!(super::agent(&json!({"argv": ["x"], "status": {"app": "claude-code"}})), "claude-code");
    }

    #[test]
    fn a_connected_computer_shows_both_parts_of_its_encryption() {
        let docs = include_str!("../../../../docs/machines.md");
        for (encryption, kex, documented, row) in [
            (
                "quantum-safe",
                Some("mlkem768x25519-sha256"),
                true,
                "quantum-safe key exchange; ssh: mlkem768x25519-sha256, quantum-safe",
            ),
            (
                "quantum-safe",
                Some("curve25519-sha256"),
                true,
                "quantum-safe key exchange; ssh: curve25519-sha256, standard",
            ),
            ("ssh", None, true, "ssh only; ssh: not known"),
            ("quantum-safe", None, false, "quantum-safe key exchange; ssh: not known"),
            (
                "ssh",
                Some("sntrup761x25519-sha512@openssh.com"),
                false,
                "ssh only; ssh: sntrup761x25519-sha512@openssh.com, quantum-safe",
            ),
            ("ssh", Some("ecdh-sha2-nistp256"), false, "ssh only; ssh: ecdh-sha2-nistp256, standard"),
        ] {
            let row = format!("connected ({row})");
            let shown = line_state(&json!({"state": "connected", "encryption": encryption, "ssh_kex": kex}));
            assert_eq!(shown, row);
            assert_eq!(docs.lines().any(|line| line == row), documented, "{row}");
        }
        // From a core that does not say.
        assert_eq!(line_state(&json!({"state": "connected"})), "connected");
        assert_eq!(line_state(&json!({"state": "connecting", "ssh_kex": null})), "connecting");
    }

    const RAW: &str = "a\u{202e}b\tc\nd\r\u{1b}[31me\u{9b}\u{2067}f";
    const SHOWN: &str = "ab c d [31mef";

    /// A terminal whose every text is `s`.
    fn record(s: &str) -> Value {
        json!({
            "address": s, "name": s, "template": s, "argv": [s, s], "cwd": format!("/w/{s}"), "state": "live",
            "status": {"state": s, "app": s}, "turn": 1, "pid": 7, "labels": {"where": s, (s): s},
            "first_message": {"sent": false, "reason": s},
        })
    }

    #[test]
    fn every_text_of_a_record_is_fit_to_print_in_ls_and_get() {
        let list = |s: &str| table(&json!({"terminals": [record(s)]}));
        assert_eq!(list(RAW), list(SHOWN));
        assert_eq!(list(RAW).lines().count(), 2, "the header and one row");
        assert_eq!(items(&[record(RAW)], false)[0].value, SHOWN);

        let mut ended = record(RAW);
        (ended["state"], ended["reason"], ended["parent"]) = ("finished".into(), RAW.into(), RAW.into());
        for t in [record(RAW), ended] {
            let text = describe(&t);
            assert_eq!(text.lines().count(), 8, "{text}");
            assert!(text.lines().all(|l| crate::status::plain(l) == l), "{text:?}");
            assert!(text.contains(&format!("  name: {SHOWN}\n")), "{text}");
        }
    }

    #[test]
    fn json_keeps_the_exact_values_of_a_record() {
        let t = record(RAW);
        let _ = (describe(&t), items(std::slice::from_ref(&t), true));
        assert_eq!(t, record(RAW));
        let row = short(&t);
        for key in ["address", "name", "template", "status", "agent", "where"] {
            assert_eq!(row[key], RAW, "{key}");
        }
    }

    #[test]
    fn every_outcome_of_a_wait_is_one_line_fit_to_print() {
        for reason in ["exit", "timeout", "output", "not_started", "running", "idle", RAW] {
            let one = |s: &str| json!({"terminal": s, "status": s, "reason": reason, "turn": 1, "exit_code": 0});
            assert_eq!(describe_wait(&one(RAW)), describe_wait(&one(SHOWN)), "{reason:?}");
            assert_eq!(describe_wait(&one(RAW)).lines().count(), 1, "{reason:?}");
            let all = json!({"reason": "children", "children": [one(RAW), one(RAW)]});
            assert_eq!(describe_wait(&all), [describe_wait(&one(SHOWN)), describe_wait(&one(SHOWN))].join("\n"));
        }
        let message = json!({"terminal": "t1", "reason": "message", "from": RAW});
        assert_eq!(describe_wait(&message), format!("a message from {SHOWN} (already in your input)"));
    }

    #[test]
    fn records_with_nothing_in_them_still_print() {
        assert_eq!(table(&json!({"terminals": []})), "no live terminals");
        assert_eq!(table(&Value::Null), "no live terminals");
        let nulls = json!({"address": null, "name": null, "argv": null, "labels": null, "status": null});
        for t in [Value::Null, json!({}), nulls, record("")] {
            assert_eq!(items(std::slice::from_ref(&t), true).len(), 2, "{t}");
            assert!(describe(&t).contains("\n  name: "), "{t}");
            assert!(!describe_wait(&t).is_empty(), "{t}");
        }
    }

    #[test]
    fn windows_folders_and_readable_text_are_shown_as_they_are() {
        for text in [
            r"C:\Users\me\new\table",
            r"\\srv\share\repo",
            r"\\?\C:\w",
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} e\u{301}",
            "\u{645}\u{6cc}\u{200c}\u{62e}\u{648} \u{5e9}\u{5dc}\u{5d5}\u{5dd}",
            "\u{65e5}\u{672c}\u{8a9e} \u{d55c}\u{ad6d}\u{c5b4}",
        ] {
            let t = json!({"address": "t1", "name": text, "argv": ["pi"], "cwd": text, "state": "live"});
            let got = describe(&t);
            assert!(got.contains(&format!("  name: {text}\n")) && got.contains(&format!("  cwd: {text}\n")), "{got}");
            assert!(items(&[t], false)[0].rest.contains(text), "{text}");
        }
    }
}
