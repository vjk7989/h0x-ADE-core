//! Programs that start another program, and the option reading they share with the handlers.

use super::Shell;
use super::walk::{Input, program_name};
use super::words::Arg;

/// Options and the rest. `short` lists the one-letter options that take a value, `long` the others.
pub(super) struct Opts {
    pub flags: Vec<(String, Option<Arg>)>,
    pub rest: Vec<Arg>,
}

impl Opts {
    pub(super) fn new(args: &[Arg], short: &str, long: &[&str]) -> Opts {
        let mut opts = Opts { flags: Vec::new(), rest: Vec::new() };
        let mut args = args.iter();
        let mut done = false;
        while let Some(arg) = args.next() {
            let text = arg.text.as_str();
            if done || !text.starts_with('-') || text.len() < 2 {
                opts.rest.push(arg.clone());
            } else if text == "--" {
                done = true;
            } else if text.starts_with("--") {
                match text.split_once('=') {
                    Some((name, _)) => opts.flags.push((name.to_string(), Some(arg.tail(name.len() + 1)))),
                    None => {
                        let value = if long.contains(&text) { args.next().cloned() } else { None };
                        opts.flags.push((text.to_string(), value));
                    }
                }
            } else {
                for (at, c) in text.char_indices().skip(1) {
                    if short.contains(c) {
                        let from = at + c.len_utf8();
                        let value = if from == text.len() { args.next().cloned() } else { Some(arg.tail(from)) };
                        opts.flags.push((format!("-{c}"), value));
                        break;
                    }
                    opts.flags.push((format!("-{c}"), None));
                }
            }
        }
        opts
    }

    pub(super) fn has(&self, names: &[&str]) -> bool {
        self.flags.iter().any(|(n, _)| names.contains(&n.as_str()))
    }

    pub(super) fn values<'a>(&'a self, names: &'a [&str]) -> impl Iterator<Item = &'a Arg> {
        self.flags.iter().filter(|(n, _)| names.contains(&n.as_str())).filter_map(|(_, v)| v.as_ref())
    }
}

/// Where the verb of `tool [global options] verb ..` is. `values` are the global options that take
/// a value; cargo's `+toolchain` is skipped.
pub(super) fn verb_at(args: &[Arg], values: &[&str]) -> Option<usize> {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        let text = arg.text.as_str();
        if values.contains(&text) {
            at += 2;
        } else if text.starts_with('-') || text.starts_with('+') {
            at += 1;
        } else {
            return Some(at);
        }
    }
    None
}

/// Is `text` the long option `name`, possibly shortened (`--recurs`, `--har`)?
pub(super) fn long(text: &str, name: &str) -> bool {
    text.len() >= 4 && name.starts_with(text)
}

/// Is `text` the PowerShell parameter `name`, possibly shortened (`-Me`, `-OutF`)?
pub(super) fn param(text: &str, name: &str) -> bool {
    text.len() >= 3 && text.len() <= name.len() && name[..text.len()].eq_ignore_ascii_case(text)
}

struct Wrapper {
    name: &'static str,
    /// Short options that take a value.
    short: &'static str,
    /// Long options that take a value.
    values: &'static [&'static str],
    /// Long options that don't.
    flags: &'static [&'static str],
    /// Plain words before the program.
    words: usize,
}

const fn wrapper(name: &'static str, short: &'static str) -> Wrapper {
    Wrapper { name, short, values: &[], flags: &[], words: 0 }
}

const WRAPPERS: &[Wrapper] = &[
    Wrapper {
        values: &[
            "--user",
            "--group",
            "--prompt",
            "--close-from",
            "--host",
            "--role",
            "--type",
            "--chdir",
            "--other-user",
        ],
        flags: &["--preserve-env", "--login", "--shell", "--non-interactive", "--set-home", "--stdin", "--background"],
        ..wrapper("sudo", "ugpChrtDRTU")
    },
    wrapper("doas", "uaC"),
    Wrapper {
        values: &["--unset", "--chdir", "--split-string"],
        flags: &["--ignore-environment", "--null", "--debug"],
        ..wrapper("env", "uCS")
    },
    Wrapper { values: &["--adjustment"], ..wrapper("nice", "n") },
    Wrapper {
        values: &["--signal", "--kill-after"],
        flags: &["--preserve-status", "--foreground", "--verbose"],
        words: 1,
        ..wrapper("timeout", "sk")
    },
    Wrapper {
        values: &["--max-args", "--max-procs", "--delimiter", "--arg-file", "--max-lines", "--max-chars"],
        flags: &["--null", "--no-run-if-empty", "--verbose", "--interactive", "--exit", "--open-tty", "--replace"],
        ..wrapper("xargs", "IndPLsEa")
    },
    Wrapper { values: &["--input", "--output", "--error"], ..wrapper("stdbuf", "ioe") },
    Wrapper { values: &["--class", "--classdata", "--pid"], ..wrapper("ionice", "cnp") },
    Wrapper { values: &["--output", "--format"], flags: &["--portability", "--verbose"], ..wrapper("time", "of") },
    Wrapper { flags: &["--fork", "--wait", "--ctty"], ..wrapper("setsid", "") },
    wrapper("nohup", ""),
    wrapper("command", ""),
    wrapper("builtin", ""),
    wrapper("exec", "a"),
    wrapper("busybox", ""),
    wrapper("toybox", ""),
];

/// Drops `sudo`, `env`, `timeout 5` and the like, leaving the program they start. `xargs` adds what
/// it reads; `env -S` splits its text. True when an option was not understood;
/// also the file `xargs -a` reads.
pub(super) fn unwrap(args: &mut Vec<Arg>, input: &Input, shell: Shell) -> (bool, Option<Arg>) {
    let mut listed = None;
    let mut unclear = false;
    let mut at = 0;
    let mut feeds = false;
    let mut split = None;
    let mut hops = 0;
    while let Some(arg) = args.get(at) {
        let name = program_name(&arg.text);
        let Some(wrapper) = WRAPPERS.iter().find(|w| w.name == name) else { break };
        // `command -v x` only asks where x is.
        if name == "command" && args.get(at + 1).is_some_and(|a| matches!(a.text.as_str(), "-v" | "-V")) {
            break;
        }
        let mut next = at + 1;
        while let Some(a) = args.get(next) {
            let text = a.text.as_str();
            if text == "--" {
                next += 1;
                break;
            }
            if text.starts_with("--") {
                let (option, joined) = match text.split_once('=') {
                    Some((option, _)) => (option, true),
                    None => (text, false),
                };
                let value = wrapper.values.iter().find(|v| long(option, v));
                unclear |= value.is_none() && !wrapper.flags.iter().any(|f| long(option, f));
                if value == Some(&"--arg-file") {
                    listed = if joined { Some(a.tail(option.len() + 1)) } else { args.get(next + 1).cloned() };
                }
                if value == Some(&"--split-string") {
                    split = if joined { Some(a.tail(option.len() + 1)) } else { args.get(next + 1).cloned() };
                }
                next += if value.is_some() && !joined { 2 } else { 1 };
            } else if text.len() > 1 && text.starts_with('-') {
                let takes = text.char_indices().skip(1).find(|(_, c)| wrapper.short.contains(*c));
                let apart = takes.is_some_and(|(i, c)| i + c.len_utf8() == text.len());
                if name == "xargs" && takes.is_some_and(|(_, c)| c == 'a') {
                    listed = if apart { args.get(next + 1).cloned() } else { Some(a.tail(2)) };
                }
                if name == "env" && takes.is_some_and(|(_, c)| c == 'S') {
                    split = if apart { args.get(next + 1).cloned() } else { Some(a.tail(2)) };
                }
                next += if apart { 2 } else { 1 };
            } else if name == "env" && text.contains('=') || name == "sudo" && text.contains('=') {
                next += 1;
            } else {
                break;
            }
        }
        next += wrapper.words;
        if let Some(line) = split.take() {
            let words = line.text.split_whitespace().take(256).map(Arg::new).collect::<Vec<_>>();
            let from = next.min(args.len());
            args.splice(from..from, words);
        }
        // A wrapper with nothing to start is the program itself (`env`, `sudo -v`).
        if next >= args.len() {
            break;
        }
        feeds |= name == "xargs";
        at = next;
        hops += 1;
        if hops > 8 {
            unclear = true;
            break;
        }
    }
    args.drain(..at);
    if feeds && input.has && shell == Shell::Posix {
        let mut fed: Vec<Arg> = input.flow.names.iter().map(Arg::new).collect();
        if fed.is_empty()
            && let Some(text) = &input.flow.text
        {
            fed = text.split_whitespace().take(64).map(Arg::new).collect();
        }
        if fed.is_empty() {
            let mut unknown = Arg::new("\u{1}\u{2}");
            unknown.flow.add(&input.flow);
            fed.push(unknown);
        }
        args.extend(fed);
    }
    (unclear, listed)
}
