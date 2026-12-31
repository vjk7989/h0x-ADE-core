//! Python, JavaScript, Ruby and Perl text: a cheap scan for what it fetches, sends, reads, writes,
//! removes and hands to a shell.

use super::expr::{Values, receiver, split};
use super::made::Made;
use super::paths::{has_secret, persists, secret_file};
use super::walk::{Cmd, Walk};
use super::words::Arg;
use super::{MAX_INPUT, clip};
use crate::guard::{Action, Kind, Trait};
use std::collections::HashSet;

/// Calls whose first argument is a command line (or the program, followed by its list).
const SHELL_CALLS: &[&str] = &[
    "system(",
    "system ",
    "popen(",
    "Popen(",
    "exec(",
    "execSync(",
    "spawn(",
    "spawnSync(",
    "execFile(",
    "execFileSync(",
    "check_call(",
    "check_output(",
    "subprocess.run(",
    "subprocess.call(",
];

#[derive(Clone, Copy, PartialEq)]
enum Does {
    Open,
    Read,
    Write,
    Remove,
    RemoveTree,
    /// Reads the first argument and writes the second.
    Copy,
    /// A `Copy` that takes the first away. `Path(..).rename(to)` takes what it is called on.
    Move,
    /// Fetches the first argument into the second.
    Download,
}

/// Calls that touch files. One that starts with `.` acts on what it is called on.
const FILE_CALLS: &[(&str, Does)] = &[
    ("open(", Does::Open),
    ("readFileSync(", Does::Read),
    ("readFile(", Does::Read),
    ("file_get_contents(", Does::Read),
    ("File.read(", Does::Read),
    (".read_text(", Does::Read),
    (".read_bytes(", Does::Read),
    (".write_text(", Does::Write),
    (".write_bytes(", Does::Write),
    ("writeFileSync(", Does::Write),
    ("writeFile(", Does::Write),
    ("appendFileSync(", Does::Write),
    ("appendFile(", Does::Write),
    ("file_put_contents(", Does::Write),
    ("File.write(", Does::Write),
    ("createWriteStream(", Does::Write),
    ("urlretrieve(", Does::Download),
    ("rmtree(", Does::RemoveTree),
    ("rm_rf(", Does::RemoveTree),
    ("rm_r(", Does::RemoveTree),
    ("rmSync(", Does::Remove),
    ("rmdirSync(", Does::Remove),
    ("rm(", Does::Remove),
    ("unlinkSync(", Does::Remove),
    ("os.remove(", Does::Remove),
    ("os.unlink(", Does::Remove),
    ("File.delete(", Does::Remove),
    (".unlink(", Does::Remove),
    ("os.rename(", Does::Move),
    ("os.replace(", Does::Move),
    ("shutil.move(", Does::Move),
    ("fs.rename(", Does::Move),
    ("promises.rename(", Does::Move),
    (".rename(", Does::Move),
    (".replace(", Does::Move),
    ("shutil.copy(", Does::Copy),
    ("shutil.copyfile(", Does::Copy),
    ("shutil.copytree(", Does::Copy),
    ("renameSync(", Does::Move),
    ("copyFileSync(", Does::Copy),
];

/// The code without its comments: an address in a comment is not a connection.
fn without_comments(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    let mut quote = None;
    let mut before = '\n';
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' {
                out.extend(chars.next());
            } else if c == q || c == '\n' && q != '`' {
                quote = None;
            }
        } else if (c == '#' || c == '/' && chars.peek() == Some(&'/')) && (before.is_whitespace() || before == ';') {
            for skipped in chars.by_ref() {
                if skipped == '\n' {
                    out.push('\n');
                    break;
                }
            }
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut last = ' ';
            for skipped in chars.by_ref() {
                if last == '*' && skipped == '/' {
                    break;
                }
                last = skipped;
            }
        } else {
            if matches!(c, '\'' | '"' | '`') {
                quote = Some(c);
            }
            out.push(c);
        }
        before = c;
    }
    out
}

/// Web addresses written in a piece of code.
pub(super) fn urls(code: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (at, _) in code.match_indices("://").take(50) {
        let head = &code[..at];
        let start = head
            .rfind(|c: char| !c.is_ascii_alphabetic())
            .map_or(0, |i| i + head[i..].chars().next().map_or(1, char::len_utf8));
        if !matches!(&code[start..at], "http" | "https" | "ws" | "wss" | "ftp") {
            continue;
        }
        let rest = &code[start..];
        let end = rest.find(|c: char| c.is_whitespace() || "'\"`)<>\\".contains(c)).unwrap_or(rest.len());
        found.push(clip(&rest[..end], 8 * 1024).to_string());
    }
    found
}

/// The quoted strings of a piece of code.
pub(super) fn literals(code: &str) -> impl Iterator<Item = &str> {
    let mut rest = code;
    std::iter::from_fn(move || {
        loop {
            let at = rest.find(['\'', '"', '`'])?;
            let quote = &rest[at..at + 1];
            let after = &rest[at + 1..];
            match after.find(quote) {
                Some(end) => {
                    rest = &after[end + 1..];
                    return Some(&after[..end]);
                }
                None => rest = after,
            }
        }
    })
}

/// The top-level arguments of a call, given the text after its `(`.
fn arguments(rest: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut from = 0;
    let mut escaped = false;
    let rest = clip(rest, 4096);
    for (i, c) in rest.char_indices() {
        if let Some(q) = quote {
            if !escaped && c == q {
                quote = None;
            }
            escaped = !escaped && c == '\\';
            continue;
        }
        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth > 0 => depth -= 1,
            ')' => {
                found.push(rest[from..i].trim());
                return found;
            }
            ',' if depth == 0 => {
                found.push(rest[from..i].trim());
                from = i + 1;
            }
            '\n' | ';' if depth == 0 => break,
            _ => {}
        }
    }
    found.push(rest[from..].split(['\n', ';']).next().unwrap_or("").trim());
    found
}

/// `urlopen(url, data)` posts; `urlopen(url, timeout=5)` doesn't.
fn urlopen_sends(code: &str) -> bool {
    code.match_indices("urlopen(").take(20).any(|(at, call)| {
        let args = arguments(&code[at + call.len()..]);
        args.get(1).is_some_and(|a| !a.is_empty() && !a.starts_with("timeout") && !a.starts_with("context"))
    })
}

impl Walk<'_> {
    pub(super) fn code(&mut self, cmd: &Cmd, code: &str) {
        let code = without_comments(clip(code, MAX_INPUT));
        let code = code.as_str();
        let home = self.place.home.clone();
        let env = self.env;
        let values = Values::new(code, &home, env);
        let lower = code.to_ascii_lowercase();
        let addresses = urls(code);
        let fetching =
            !addresses.is_empty() && ["urlretrieve", ".get(", "fetch(", "urlopen("].iter().any(|w| lower.contains(w));
        // A write to a file that can't be worked out matters only near home or a file that does.
        let home = ["Path.home", "homedir", "expanduser", "HOME", "USERPROFILE", "Dir.home", "APPDATA"];
        let loud = home.iter().any(|w| code.contains(w))
            || literals(code).take(500).any(|text| {
                let path = self.full(text);
                !text.is_empty() && (secret_file(&path, self.place) || self.protected.guards(&path) || persists(&path))
            })
            || self.touchy();
        let (written, mut secret) = self.code_files(cmd, code, &values, loud, fetching);
        // Some of package.json's scripts run by themselves: at install and publish.
        let hooked = ["preinstall", "postinstall", "prepare", "prepublish", ".install", "'install'", "\"install\""];
        if code.contains("scripts")
            && hooked.iter().any(|name| code.contains(name))
            && written.iter().any(|path| path.ends_with("/package.json"))
        {
            let mut a = Action::new(Kind::FileWrite);
            a.path = written.iter().find(|path| path.ends_with("/package.json")).cloned();
            a.traits.insert(Trait::Persist);
            self.emit(cmd.at, a);
        }
        // GitPython.
        if lower.contains(".git.reset(") && lower.contains("--hard") || lower.contains(".git.clean(") {
            self.mark(cmd.at, Trait::HistoryWipe);
        }
        secret |= has_secret(code);
        let mut seen = HashSet::new();
        for text in literals(code) {
            if !text.is_empty()
                && seen.insert(text)
                && text.len() < 400
                && !text.contains(['\n', ' ', ':'])
                && secret_file(&self.full(text), self.place)
                && !written.contains(&self.full(text))
            {
                secret = true;
                self.file(cmd.at, Kind::FileRead, &Arg::new(text));
            }
        }
        const SIGNS: &[&str] = &[
            "requests.post",
            "requests.put",
            "requests.patch",
            ".post(",
            ".put(",
            "http.client",
            "socket",
            "data=",
            "sendall",
            "method=\"post",
            "method='post",
            "method: 'post",
            "method: \"post",
            "method:'post",
            "method:\"post",
            "method: 'put",
            "method: \"put",
            "body:",
        ];
        let send = SIGNS.iter().any(|s| lower.contains(s)) || urlopen_sends(code);
        let mut fetched = false;
        for url in addresses {
            // Text joined onto the address goes out with it.
            let joined = code.find(&url).map(|at| code[at + url.len()..].trim_start_matches(['\'', '"', '`']));
            let joined = url.contains(['{', '$']) || joined.is_some_and(|r| r.trim_start().starts_with(['+', '%']));
            // `{name}` or `$name` in it is filled in when it runs.
            let url = Arg::new(url.replace(['{', '$'], "\u{1}"));
            fetched = true;
            self.net(cmd.at, send, &url, (send || joined) && secret);
        }
        if fetched && ["eval(", "(eval)", "exec("].iter().any(|w| lower.contains(w)) {
            self.mark(cmd.at, Trait::DownloadRun);
        }
        const SENDERS: &[&str] = &["requests.post(", "requests.put(", "requests.patch(", "httpx.post(", "httpx.put("];
        for call in SENDERS {
            for (at, _) in code.match_indices(call).take(20) {
                if values.value(arguments(&code[at + call.len()..])[0]).is_none() {
                    self.send_somewhere(cmd.at, secret);
                }
            }
        }
        self.code_commands(cmd, code, &values);
    }

    /// The code does something to a file or program that can't be worked out.
    fn vague(&mut self, at: usize, kind: Kind) {
        let mut a = Action::new(kind);
        a.traits.insert(Trait::Unreadable);
        self.mark(at, Trait::Unreadable);
        self.emit(at, a);
    }

    /// Files the code reads, writes, moves or removes. Returns those it writes, and whether it
    /// read a secret one.
    fn code_files(
        &mut self,
        cmd: &Cmd,
        code: &str,
        values: &Values,
        loud: bool,
        fetching: bool,
    ) -> (Vec<String>, bool) {
        let mut written = Vec::new();
        let mut secret = false;
        for (call, what) in FILE_CALLS {
            for (at, _) in code.match_indices(call).take(20) {
                let before = &code[..at];
                if !call.starts_with('.') && before.chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_')
                {
                    continue;
                }
                let args = arguments(&code[at + call.len()..]);
                let first = args.first().copied().unwrap_or("");
                let second = args.get(1).copied().unwrap_or("");
                let mut what = *what;
                let mut target = first;
                let mut to = second;
                // `open(path, "w")`, or `path.open("w")`.
                if what == Does::Open {
                    let mode_of =
                        |a: &str| literals(a).next().filter(|m| m.len() <= 3 && !m.is_empty()).map(str::to_string);
                    let method = before.strip_suffix('.').filter(|_| {
                        first.is_empty() || mode_of(first).is_some_and(|m| m.chars().all(|c| "rwaxbt+".contains(c)))
                    });
                    let mode = match method {
                        Some(owner) => {
                            target = receiver(owner);
                            mode_of(first)
                        }
                        None => mode_of(second.strip_prefix("mode=").unwrap_or(second)),
                    };
                    let writes = mode.is_some_and(|m| m.contains(['w', 'a', 'x', '+']));
                    what = if writes { Does::Write } else { Does::Read };
                }
                if call.starts_with('.') {
                    target = receiver(before);
                    // `fs.unlink(path)` names it in the call.
                    if !first.is_empty() && matches!(what, Does::Remove) {
                        target = first;
                    }
                    // Text has `replace` too, with two arguments: only a path built here counts.
                    if what == Does::Move {
                        if args.len() != 1 || !["Path(", "Path.home("].iter().any(|p| target.contains(p)) {
                            continue;
                        }
                        to = first;
                    }
                }
                let path = values.value(target);
                match what {
                    Does::Read | Does::Open => {
                        if let Some(path) = path {
                            secret |= self.tainted(&self.full(&path));
                            self.file(cmd.at, Kind::FileRead, &Arg::new(path));
                        }
                    }
                    Does::Write => match path {
                        Some(path) => {
                            written.push(self.full(&path));
                            self.note(self.full(&path), Made { secret, download: fetching, ..Made::default() });
                            self.file(cmd.at, Kind::FileWrite, &Arg::new(path));
                        }
                        None if loud => self.vague(cmd.at, Kind::FileWrite),
                        None => {}
                    },
                    Does::Remove | Does::RemoveTree => match path {
                        Some(path) => {
                            let tree = what == Does::RemoveTree || args.iter().any(|a| a.contains("recursive"));
                            self.delete(cmd.at, Some(&Arg::new(path)), tree, false);
                        }
                        None => self.vague(cmd.at, Kind::FileDelete),
                    },
                    Does::Copy | Does::Move => {
                        if let Some(from) = &path {
                            secret |= self.tainted(&self.full(from));
                            self.file(cmd.at, Kind::FileRead, &Arg::new(from.as_str()));
                            if what == Does::Move {
                                self.moved(cmd.at, &Arg::new(from.as_str()));
                            }
                        }
                        match values.value(to) {
                            Some(to) => {
                                written.push(self.full(&to));
                                self.file(cmd.at, Kind::FileWrite, &Arg::new(to));
                            }
                            None if loud => self.vague(cmd.at, Kind::FileWrite),
                            None => {}
                        }
                    }
                    Does::Download => {
                        if let Some(to) = values.value(second) {
                            self.note(self.full(&to), Made { download: true, ..Made::default() });
                            self.file(cmd.at, Kind::FileWrite, &Arg::new(to));
                        }
                    }
                }
            }
        }
        (written, secret)
    }

    /// What is handed to a system or subprocess call is a command line.
    fn code_commands(&mut self, cmd: &Cmd, code: &str, values: &Values) {
        let mut runs = 0;
        for call in SHELL_CALLS.iter().chain(&["eval(", "pip.main("]) {
            for (at, _) in code.match_indices(call).take(20) {
                let before = code[..at].chars().next_back();
                if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    continue;
                }
                let args = arguments(&code[at + call.len()..]);
                let first = args.first().copied().unwrap_or("");
                // `pattern.exec(text)` and `model.eval()` run no command.
                let method = before == Some('.') && matches!(*call, "exec(" | "eval(" | "spawn(");
                if first.is_empty() || method && !first.starts_with(['\'', '"', '`', '[']) {
                    continue;
                }
                // Ruby's and Perl's `system "..."`; anything else after a space is prose.
                if *call == "system " && !first.starts_with(['\'', '"']) {
                    continue;
                }
                if *call == "eval(" {
                    if !first.starts_with(['\'', '"', '`']) {
                        self.mark(cmd.at, Trait::Unreadable);
                    }
                    continue;
                }
                let line = match first.strip_prefix('[').and_then(|a| a.strip_suffix(']')) {
                    Some(list) => self.command_line(split(list, ','), values),
                    None => match args.get(1).and_then(|a| a.strip_prefix('[')?.strip_suffix(']')) {
                        Some(list) => self.command_line([first].into_iter().chain(split(list, ',')).collect(), values),
                        None => values.value(first).or_else(|| {
                            // `"a" "b"` and the like: the literal words.
                            let words: Vec<&str> = literals(first).collect();
                            (first.starts_with(['\'', '"']) && !words.is_empty()).then(|| words.join(" "))
                        }),
                    },
                };
                let Some(mut line) = line else {
                    self.mark(cmd.at, Trait::Unreadable);
                    continue;
                };
                if *call == "pip.main(" {
                    line.insert_str(0, "pip ");
                }
                runs += 1;
                if runs > 16 {
                    self.unreadable = true;
                    return;
                }
                self.nested(&line, cmd.shell, cmd.depth);
            }
        }
    }

    /// A program and its arguments given as a list; an unknown argument stays unknown.
    fn command_line(&mut self, items: Vec<&str>, values: &Values) -> Option<String> {
        let mut words = Vec::new();
        for (n, item) in items.iter().take(64).enumerate() {
            match values.value(item) {
                Some(word) => words.push(word),
                None if n == 0 => return None,
                None => words.push("$_unknown".to_string()),
            }
        }
        Some(words.join(" "))
    }
}
