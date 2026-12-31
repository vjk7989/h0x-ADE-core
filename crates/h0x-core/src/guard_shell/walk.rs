//! The walk over simple commands: redirects, pipes, assignments, keywords, and which handler a
//! program goes to.

use super::lex::{self, Part, Redir, Tok, Token, Word};
use super::made::Made;
use super::paths::{Protected, secret_file};
use super::words::{Arg, Flow, holed, shown, source};
use super::wrappers::unwrap;
use super::{MAX_ACTIONS, MAX_DEPTH, MAX_INPUT, Shell};
use crate::guard::{Action, Kind, Place, Trait};
use std::cell::OnceCell;
use std::collections::HashMap;

/// Stands for the new, private place `mktemp` hands out.
pub(super) const PRIVATE: &str = "/hyperox-private-temp";

pub(super) struct Walk<'a> {
    pub place: &'a Place,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub script: &'a dyn Fn(&str) -> Option<String>,
    pub protected: Protected,
    pub cwd: String,
    pub vars: HashMap<String, Arg>,
    /// PowerShell's `@{..}` tables by name, for splatting.
    pub tables: HashMap<String, String>,
    pub out: Vec<Action>,
    /// Files this command makes.
    pub made: HashMap<String, Made>,
    /// The whole command, and the folder it starts in.
    pub command: &'a str,
    pub start: &'a str,
    /// See `touchy()`: worked out when first asked for, as a long command takes a while.
    pub touchy: OnceCell<bool>,
    /// File targets with a `..`: resolved, and as written.
    pub raws: Vec<(String, String)>,
    /// What PowerShell's last listing gave, for `$_`.
    pub items: Option<String>,
    pub in_script: bool,
    /// Something could not be followed.
    pub unreadable: bool,
    /// Bytes still allowed to be read, over all nesting.
    pub work: usize,
    /// Words and bytes expansion may still produce.
    pub words: usize,
    pub bytes: usize,
    /// A loop around here reads a secret file (`done < .env`, `.env | % { .. }`).
    pub loop_secret: bool,
    /// cmd's `for` variable and its value.
    pub for_var: Option<(String, Arg)>,
}

struct Simple<'a> {
    text: &'a str,
    words: Vec<Word>,
    redirs: Vec<(Redir, Word)>,
    here: Option<(String, bool)>,
    piped: bool,
}

impl Simple<'_> {
    fn new() -> Self {
        Simple { text: "", words: Vec::new(), redirs: Vec::new(), here: None, piped: false }
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty() && self.redirs.is_empty() && self.here.is_none()
    }
}

/// A program about to run, as the handlers see it.
pub(super) struct Cmd<'a> {
    pub shell: Shell,
    pub depth: usize,
    /// The simple command's text.
    pub text: &'a str,
    /// Where its `command.run` is in the output.
    pub at: usize,
    pub program: String,
    /// The program word as written.
    pub word: Arg,
    pub args: Vec<Arg>,
    /// Comes from the pipe, a `<` file, a heredoc or `<<<`.
    pub input: Flow,
    pub has_input: bool,
}

/// What a simple command is fed.
#[derive(Clone, Default)]
pub(super) struct Input {
    pub flow: Flow,
    pub has: bool,
}

pub(super) fn base_name(path: &str) -> String {
    path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string()
}

pub(super) fn program_name(word: &str) -> String {
    let name = base_name(word).to_lowercase();
    let name = [".exe", ".cmd", ".com"].iter().find_map(|e| name.strip_suffix(e)).unwrap_or(&name);
    // `python3.12` and `pip3.12` are python and pip.
    for tool in ["python", "pip"] {
        if name.strip_prefix(tool).is_some_and(|v| v.chars().all(|c| c.is_ascii_digit() || c == '.')) {
            return if tool == "pip" { "pip".to_string() } else { "python".to_string() };
        }
    }
    name.to_string()
}

fn assignment(text: &str) -> Option<(&str, &str)> {
    let (name, value) = text.split_once('=')?;
    let bare = name.trim_end_matches('+');
    let named = !bare.is_empty()
        && !bare.starts_with(|c: char| c.is_ascii_digit())
        && bare.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    named.then_some((name, value))
}

/// What `'a' + [char]46`, `'a','b' -join ''` and `'{0}' -f 'a'` make; `None` for anything else
/// built from several pieces.
fn ps_value(args: &[Arg]) -> Option<Arg> {
    let piece = |a: &Arg| {
        let text = a.value().trim_end_matches(',');
        let code = text.to_ascii_lowercase().strip_prefix("[char]").and_then(|n| n.parse().ok());
        code.and_then(char::from_u32).map_or_else(|| text.to_string(), String::from)
    };
    let pieces = |args: &[Arg]| args.iter().flat_map(|a| a.value().split(',')).map(str::to_string).collect::<Vec<_>>();
    let operator = |name: &str| args.iter().position(|a| a.text.eq_ignore_ascii_case(name));
    let text = if args.len() == 1 {
        return args.first().cloned();
    } else if args.len() % 2 == 1 && args.iter().skip(1).step_by(2).all(|a| a.text == "+") {
        args.iter().step_by(2).map(piece).collect::<String>()
    } else if let Some(at) = operator("-join") {
        let between = args.get(at + 1).map_or("", |a| a.text.as_str());
        pieces(&args[..at]).join(between)
    } else {
        let at = operator("-f")?;
        let values = pieces(&args[at + 1..]);
        let mut text = args.first()?.text.clone();
        for (n, value) in values.iter().enumerate().take(16) {
            text = text.replace(&format!("{{{n}}}"), value);
        }
        text
    };
    Some(Arg::new(super::clip(&text, super::words::MAX_VALUE)))
}

/// cmd's delayed expansion: `!name!` read as `%name%`.
pub(super) fn delayed(text: &str) -> String {
    let parts: Vec<&str> = text.split('!').collect();
    let mut out = String::with_capacity(text.len());
    let mut n = 0;
    while n < parts.len() {
        out.push_str(parts[n]);
        let name = parts.get(n + 1).filter(|_| n + 2 < parts.len());
        let named = |p: &&str| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || "_()".contains(c));
        if let Some(name) = name.filter(|p| named(p)) {
            out.extend(["%", name, "%"]);
            n += 2;
        } else {
            if n + 1 < parts.len() {
                out.push('!');
            }
            n += 1;
        }
    }
    out
}

/// How many words of `args` are shell syntax before the program.
fn keywords(args: &[Arg], shell: Shell) -> usize {
    let word = |i: usize| args.get(i).map(|a| a.text.to_ascii_lowercase()).unwrap_or_default();
    let mut at = 0;
    while at < args.len() {
        let text = args[at].text.as_str();
        at += match shell {
            Shell::Posix => match text {
                "function" => 2,
                "if" | "then" | "else" | "elif" | "fi" | "do" | "done" | "while" | "until" | "!" | "{" | "}"
                | "esac" | "coproc" => 1,
                _ => break,
            },
            Shell::Cmd => match word(at).trim_start_matches('@') {
                "" | "call" | "else" | "do" => 1,
                "if" => {
                    let mut next = at + 1;
                    while matches!(word(next).as_str(), "not" | "/i") {
                        next += 1;
                    }
                    next += match word(next).as_str() {
                        "exist" | "defined" | "errorlevel" => 2,
                        w if w.contains("==") && !w.ends_with("==") => 1,
                        w if w.ends_with("==") => 2,
                        _ => 3,
                    };
                    next - at
                }
                _ => break,
            },
            Shell::PowerShell => match word(at).as_str() {
                "&" | "else" | "try" | "finally" | "return" => 1,
                _ => break,
            },
        };
    }
    at.min(args.len())
}

impl<'a> Walk<'a> {
    pub(super) fn push(&mut self, action: Action) {
        if self.out.len() >= MAX_ACTIONS {
            self.unreadable = true;
        } else {
            self.out.push(action);
        }
    }

    /// An action of the command whose first is at `from`, once.
    pub(super) fn emit(&mut self, from: usize, action: Action) {
        if !self.out.get(from..).is_some_and(|mine| mine.contains(&action)) {
            self.push(action);
        }
    }

    /// Sets a trait on the command's `command.run`.
    pub(super) fn mark(&mut self, at: usize, t: Trait) {
        match self.out.get_mut(at) {
            Some(run) if run.kind == Kind::CommandRun => {
                run.traits.insert(t);
            }
            _ if t == Trait::Unreadable => self.unreadable = true,
            _ => {}
        }
    }

    /// Reads a whole command text; returns what its output carries.
    pub(super) fn run(&mut self, src: &str, shell: Shell, depth: usize) -> Flow {
        let mut total = Flow::default();
        if depth > MAX_DEPTH || src.len() > MAX_INPUT || src.len() > self.work {
            self.unreadable = true;
            return total;
        }
        self.work -= src.len();
        let late = shell == Shell::Cmd && src.to_ascii_lowercase().contains("enabledelayedexpansion");
        let rewritten = late.then(|| delayed(src));
        let src = rewritten.as_deref().unwrap_or(src);
        let (toks, unbalanced) = lex::lex(src, shell);
        self.unreadable |= unbalanced;
        let outer = self.loop_secret;
        self.loop_secret |= self.loop_input(&toks);

        let mut cur = Simple::new();
        let mut span: Option<(usize, usize)> = None;
        let mut pipe = Flow::default();
        let mut level = 0usize;
        let mut redir = None;
        let mut outputs = 0;
        let mut cases = false;
        let mut first: Option<Flow> = None;
        // Just after `)`: what follows is fed by the whole group.
        let mut closed = false;
        for Token { tok, start, end } in toks {
            // Past what can be recorded there is nothing left to learn.
            if self.words == 0 || self.out.len() >= MAX_ACTIONS {
                self.unreadable = true;
                break;
            }
            if !matches!(tok, Tok::Semi | Tok::Pipe | Tok::Open | Tok::Close) {
                let span = span.get_or_insert((start, end));
                span.1 = end;
            }
            match tok {
                Tok::Word(word) => {
                    closed = false;
                    match redir.take() {
                        Some(kind) => cur.redirs.push((kind, word)),
                        None => cur.words.push(word),
                    }
                }
                Tok::Redir(kind) => {
                    if closed && cur.words.is_empty() {
                        cur.piped = true;
                        pipe.add(&total);
                    }
                    redir = Some(kind);
                }
                Tok::Here { body, literal } => cur.here = Some((body, literal)),
                Tok::Semi | Tok::Pipe | Tok::Open | Tok::Close => {
                    redir = None;
                    let piping = matches!(tok, Tok::Pipe);
                    if let Some((from, to)) = span.take() {
                        cur.text = src[from..to].trim();
                    }
                    // `pattern)` inside `case` is not a command.
                    let lone = match cur.words.as_slice() {
                        [word] if cur.redirs.is_empty() => word.plain(),
                        _ => None,
                    };
                    cases |= cur.words.first().and_then(Word::plain) == Some("case");
                    let close = matches!(tok, Tok::Close) && level == 0;
                    if cases && lone.is_some_and(|w| close || piping && w == "*") {
                        cur = Simple::new();
                    }
                    if !cur.is_empty() {
                        // `} | x`, `done > f`: what the block printed, not only its last command.
                        if matches!(cur.words.first().and_then(Word::plain), Some("}" | "done" | "fi")) {
                            cur.piped = true;
                            pipe.add(&total);
                        }
                        let done = std::mem::replace(&mut cur, Simple::new());
                        pipe = self.simple(done, pipe, shell, depth);
                        total.add(&pipe);
                        cur.piped = piping;
                        if !piping {
                            outputs += 1;
                            first.get_or_insert_with(|| pipe.clone());
                        }
                    } else if piping {
                        cur.piped = true;
                        if closed {
                            pipe.add(&total);
                        }
                    }
                    closed |= matches!(tok, Tok::Close);
                    match tok {
                        Tok::Open => level += 1,
                        Tok::Close => level = level.saturating_sub(1),
                        Tok::Semi if level == 0 && !cur.piped => pipe = Flow::default(),
                        _ => {}
                    }
                }
            }
        }
        if let Some((from, to)) = span {
            cur.text = src[from..to].trim();
        }
        if !cur.is_empty() && self.words > 0 {
            let last = self.simple(cur, pipe, shell, depth);
            total.add(&last);
            outputs += 1;
            first.get_or_insert(last);
        }
        self.loop_secret = outer;
        // One command (or one pipeline): its output is the text's output.
        if outputs == 1
            && let Some(only) = first
        {
            total.text = only.text;
            total.literal = only.literal;
        }
        total
    }

    fn loop_input(&self, toks: &[Token]) -> bool {
        toks.windows(3).any(|w| match (&w[0].tok, &w[1].tok, &w[2].tok) {
            (Tok::Word(done), Tok::Redir(Redir::In), Tok::Word(file)) => {
                done.plain() == Some("done") && file.plain().is_some_and(|f| secret_file(&self.full(f), self.place))
            }
            _ => false,
        })
    }

    /// Runs `inner` as a nested text: its folder changes don't leave it.
    pub(super) fn nested(&mut self, inner: &str, shell: Shell, depth: usize) -> Flow {
        let cwd = self.cwd.clone();
        let flow = self.run(inner, shell, depth + 1);
        self.cwd = cwd;
        flow
    }

    /// PowerShell `$x = ..` and `$env:X = ..`; cmd's `for`. Returns the words still to run.
    fn assigned(&mut self, words: &[Word], shell: Shell) -> (Option<String>, usize) {
        let set = words.get(1).and_then(Word::plain).is_some_and(|w| w == "=" || w == "+=");
        match words.first().and_then(|w| w.parts.first()) {
            Some(Part::Var { name, .. }) if shell == Shell::PowerShell && set => (Some(Self::key(name, shell)), 2),
            _ => (None, 0),
        }
    }

    /// `for %i in (set) do ..`: remembers the variable and returns how many words the header took.
    fn cmd_for(&mut self, words: &[Word], depth: usize) -> usize {
        let is = |w: &Word, t: &str| w.plain().is_some_and(|p| p.trim_start_matches('@').eq_ignore_ascii_case(t));
        if !words.first().is_some_and(|w| is(w, "for")) {
            return 0;
        }
        let list = words.iter().position(|w| matches!(w.parts.first(), Some(Part::List(_))));
        let Some(list) = list.filter(|at| *at >= 2) else { return 0 };
        let name = words[list - 2].plain().unwrap_or("").trim_start_matches('%').to_string();
        let Some(Part::List(set)) = words[list].parts.first() else { return 0 };
        let set = set.clone();
        // `for /f` over a quoted command runs it.
        let command = set.trim().strip_prefix('\'').and_then(|s| s.strip_suffix('\''));
        let value = match command {
            Some(command) if words[..list].iter().any(|w| is(w, "/f")) => {
                let flow = self.nested(command, Shell::Cmd, depth);
                Arg { flow, ..Arg::default() }
            }
            None if words[..list].iter().any(|w| is(w, "/f")) && !set.starts_with('"') => {
                let mut flow = Flow::default();
                let at = self.out.len();
                for file in set.split_whitespace().take(16) {
                    self.reads(at, &mut flow, &Arg::new(file));
                }
                Arg { flow, ..Arg::new("\u{1}\u{2}") }
            }
            _ => Arg::new(set),
        };
        self.for_var = Some((name, value));
        list + 1
    }

    fn simple(&mut self, cmd: Simple, pipe: Flow, shell: Shell, depth: usize) -> Flow {
        let mut input = Input { flow: if cmd.piped { pipe } else { Flow::default() }, has: cmd.piped };
        let mut writes = Vec::new();
        let mut reads = Vec::new();
        self.unreadable |= cmd.redirs.len() > 256;
        for (kind, word) in cmd.redirs.iter().take(256) {
            let target = self.join(word, shell, depth);
            match kind {
                Redir::Out => writes.push(target),
                Redir::In => {
                    input.has = true;
                    input.flow.add(&target.flow);
                    input.flow.text = None;
                    if target.file_sub {
                        input.flow.text = target.flow.text.clone();
                    } else {
                        let path = self.full(target.value());
                        input.flow.secret |= secret_file(&path, self.place);
                        input.flow.secret |= self.tainted(&path);
                        input.flow.download |= self.downloaded(&path);
                        if !input.flow.secret && !target.unknown() {
                            input.flow.text = self.text_of(&path);
                        }
                        reads.push(target);
                    }
                }
                Redir::Text => {
                    input.has = true;
                    input.flow.add(&target.flow);
                    input.flow.secret |= target.key_var || super::has_secret(&target.text);
                    input.flow.text = (!holed(&target.text)).then(|| format!("{}\n", target.text).into());
                }
            }
        }
        if let Some((body, literal)) = cmd.here {
            input.has = true;
            input.flow.secret |= super::has_secret(&body);
            let mut text = Some(body);
            if !literal && let Some(body) = &text {
                let word = lex::interpolated(body, shell);
                let filled = self.join(&word, shell, depth);
                input.flow.add(&filled.flow);
                input.flow.secret |= filled.key_var;
                if !holed(&filled.text) {
                    text = Some(filled.text);
                }
            }
            input.flow.text = text.map(Into::into);
        }

        // `.. | % { $_ }`: the braces are statements of their own, fed what the pipe carried.
        let item = cmd.text.contains("$_") || cmd.text.contains("$PSItem");
        input.flow.secret |= shell == Shell::PowerShell && self.loop_secret && item;
        let each = cmd
            .words
            .first()
            .and_then(Word::plain)
            .is_some_and(|w| w == "%" || w.eq_ignore_ascii_case("foreach-object"));
        self.loop_secret |= shell == Shell::PowerShell && each && input.flow.secret;

        let (assigned, mut skip) = self.assigned(&cmd.words, shell);
        if shell == Shell::Cmd {
            skip = self.cmd_for(&cmd.words, depth);
        }
        if shell == Shell::PowerShell {
            // `$h.Path = ..` changes a table, so what was written out no longer holds.
            if let Some([Part::Var { name, .. }, _, ..]) = cmd.words.first().map(|w| w.parts.as_slice()) {
                self.tables.remove(&Self::key(name, shell));
            }
            if let Some(name) = &assigned {
                match cmd.words.get(skip..) {
                    Some([Word { parts, .. }]) if matches!(parts.as_slice(), [Part::Table(_)]) => {
                        if let [Part::Table(body)] = parts.as_slice() {
                            self.tables.insert(name.clone(), body.clone());
                        }
                    }
                    _ => {
                        self.tables.remove(name);
                    }
                }
            }
        }
        let mut args = Vec::new();
        for word in cmd.words.get(skip..).unwrap_or(&[]) {
            let splat = word
                .plain()
                .and_then(|w| w.strip_prefix('@'))
                .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
            match splat {
                Some(name) if shell == Shell::PowerShell && !word.quoted && !args.is_empty() => {
                    self.splat(name, depth, &mut args);
                }
                _ => self.expand(word, shell, depth, &mut args),
            }
        }
        if let Some((name, value)) = self.for_var.clone() {
            for arg in &mut args {
                let mark = format!("%{name}");
                if arg.text.contains(&mark) {
                    arg.text = arg.text.replace(&format!("%%{name}"), &mark).replace(&mark, &value.text);
                    arg.flow.add(&value.flow);
                }
            }
        }
        // Whoever reads the output of a command that names h0x may be about to stop it.
        input.flow.ours |= args.iter().any(|a| a.text.to_ascii_lowercase().contains("h0x"));
        // `$_.FullName` is an item of the listing that was piped, not a file of that name.
        if shell == Shell::PowerShell {
            for arg in &mut args {
                let rest = ["\u{1}_\u{2}", "\u{1}PSItem\u{2}"].iter().find_map(|h| arg.text.strip_prefix(h));
                if matches!(rest, Some("" | ".FullName" | ".Path" | ".Name")) {
                    arg.text = self.items.clone().unwrap_or_else(|| "\u{1}_\u{2}".to_string());
                    arg.real = None;
                }
            }
        }
        // PowerShell: a statement that begins with a value is not a command.
        let value = cmd.words.get(skip).is_some_and(|w| {
            w.quoted
                || match w.parts.first() {
                    Some(Part::Var { .. } | Part::Sub { .. } | Part::Table(_)) => true,
                    Some(Part::Lit(t)) => t.starts_with('['),
                    _ => false,
                }
        });
        let expression = shell == Shell::PowerShell && value;

        if shell == Shell::PowerShell {
            self.dot_net(cmd.text, &args, depth, &mut input.flow);
            // `-Name:value`
            args = args
                .into_iter()
                .flat_map(|arg| match arg.text.split_once(':') {
                    Some((name, rest)) if name.len() > 1 && name.starts_with('-') && !rest.is_empty() => {
                        let at = name.len() + 1;
                        vec![Arg::new(name), arg.tail(at)]
                    }
                    _ => vec![arg],
                })
                .collect();
        }

        let mut own = 0;
        if shell == Shell::Posix {
            own = keywords(&args, shell);
            while let Some((name, _)) = args.get(own).and_then(|a| assignment(&a.text)) {
                let (name, len) = (name.to_string(), name.len() + 1);
                let mut value = args[own].tail(len);
                if let Some(name) = name.strip_suffix('+') {
                    let mut old = self.vars.get(name).cloned().unwrap_or_default();
                    old.text = super::clip(&(old.text + &value.text), super::words::MAX_VALUE).to_string();
                    old.flow.add(&value.flow);
                    value = old;
                }
                self.vars.insert(name.trim_end_matches('+').to_string(), value);
                own += 1;
            }
        }
        args.drain(..own.min(args.len()));
        let syntax = keywords(&args, shell);
        args.drain(..syntax);

        let header = args.first().is_some_and(|a| match shell {
            Shell::Posix => matches!(a.text.as_str(), "for" | "case" | "select" | "[["),
            Shell::Cmd => matches!(a.text.to_ascii_lowercase().as_str(), "rem" | "::"),
            Shell::PowerShell => ["if", "elseif", "while", "foreach", "for", "switch", "function", "param", "catch"]
                .iter()
                .any(|k| a.text.eq_ignore_ascii_case(k)),
        });
        if header && shell == Shell::Posix && args[0].text == "for" {
            self.posix_for(&args);
        }

        let at = self.out.len();
        let mut flow = input.flow.clone();
        flow.text = None;
        flow.literal = false;
        for arg in &args {
            flow.add(&arg.flow);
        }
        let joined =
            assigned.as_ref().and(cmd.text.split_once('=')).and_then(|(_, value)| self.ps_joined(value, depth));
        if let Some((name, path)) = assigned.clone().zip(joined) {
            self.vars.insert(name, path);
        } else if let Some(name) = assigned.clone().filter(|_| value) {
            let mut stored = ps_value(&args).unwrap_or_else(|| Arg::new(format!("\u{1}{name}\u{2}")));
            stored.flow.add(&flow);
            self.vars.insert(name, stored);
        } else if expression {
            if let [only] = args.as_slice()
                && !holed(&only.text)
            {
                flow.printed(&only.text);
            }
        } else if !args.is_empty() && !header {
            flow = self.command(args, input, cmd.text, shell, depth);
            if let Some(name) = &assigned {
                let made = flow.text.as_deref().filter(|t| t.starts_with(PRIVATE));
                let value = made.map_or_else(|| format!("\u{1}{name}\u{2}"), str::to_string);
                let stored = Arg { flow: flow.clone(), ..Arg::new(value) };
                self.vars.insert(name.clone(), stored);
            }
        } else if !input.has && args.is_empty() && !reads.is_empty() {
            flow.text = input.flow.text.clone();
        }
        for target in reads {
            self.reads(at, &mut flow, &target);
        }
        // `> >(sh)` and `tee >(sh)`: what was downloaded goes into a shell.
        if flow.download && [">(sh", ">(bash", ">(zsh"].iter().any(|s| cmd.text.contains(s)) {
            self.mark(at, Trait::DownloadRun);
        }
        for target in writes {
            self.redirected(at, shell, &target, &flow);
        }
        flow
    }

    /// `> target`
    fn redirected(&mut self, at: usize, shell: Shell, target: &Arg, flow: &Flow) {
        let lower = target.value().to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("/dev/tcp/").or_else(|| lower.strip_prefix("/dev/udp/")) {
            let url = Arg::new(format!("tcp://{rest}"));
            self.net(at, true, &url, flow.secret);
        } else {
            let path = self.full(target.value());
            if !target.blank() && !path.starts_with("/dev/") {
                let made = Made { text: flow.text.clone(), secret: flow.secret, download: flow.download, from: None };
                self.note(path, made);
            }
            // `>nul` is cmd's and PowerShell's way to drop output.
            if !(shell != Shell::Posix && lower == "nul") {
                self.file(at, Kind::FileWrite, target);
            }
        }
    }

    /// `for x in a b c`: the value that matters most stands for them all.
    fn posix_for(&mut self, args: &[Arg]) {
        let Some(name) = args.get(1) else { return };
        let values = args.get(3..).unwrap_or(&[]);
        let loud = values.iter().find(|v| {
            let path = self.full(v.value());
            secret_file(&path, self.place)
                || self.protected.guards(&path)
                || super::paths::whole_tree(&path, true, self.place)
        });
        let Some(mut value) = loud.or(values.first()).cloned() else { return };
        // `for f in $(find ..)`: a name it can find stands for them.
        if value.unknown()
            && let Some(found) = value.flow.names.iter().find(|n| secret_file(&self.full(n), self.place))
        {
            value = Arg { flow: value.flow.clone(), ..Arg::new(found.as_str()) };
        }
        for other in values.iter().take(64) {
            value.flow.add(&other.flow);
            value.key_var |= other.key_var;
        }
        self.vars.insert(name.text.clone(), value);
    }

    /// A program with its arguments, however it was reached.
    pub(super) fn command(&mut self, mut args: Vec<Arg>, input: Input, text: &str, shell: Shell, depth: usize) -> Flow {
        let mut flow = input.flow.clone();
        flow.text = None;
        flow.literal = false;
        if depth > MAX_DEPTH {
            self.unreadable = true;
            return flow;
        }
        for arg in &args {
            flow.add(&arg.flow);
        }
        let (unreadable, listed) = unwrap(&mut args, &input, shell);
        if args.is_empty() {
            return flow;
        }
        let word = args.remove(0);
        let mut program = program_name(&word.text);
        if holed(&word.text) && !word.unknown() {
            // From the environment (`%COMSPEC%`): followed, and named only if it is a shell.
            let real = program_name(word.value());
            program = if matches!(real.as_str(), "cmd" | "powershell" | "pwsh" | "sh" | "bash" | "zsh") {
                real
            } else {
                shown(&program)
            };
        }
        if shell == Shell::Cmd {
            program = program.trim_start_matches('@').to_string();
        }
        let at = self.out.len();
        let mut run = Action::new(Kind::CommandRun);
        run.command = Some(text.to_string());
        run.program = Some(shown(&program));
        let odd = !matches!(program.as_str(), "[" | "[[" | "?" | "%")
            && (holed(&program) || program.contains(['$', '{']) || super::paths::is_glob(&program));
        if unreadable || odd {
            run.traits.insert(Trait::Unreadable);
        }
        self.push(run);
        let mut input = input;
        // `xargs -a file`: the file is what it is fed.
        if let Some(file) = listed {
            let mut fed = Flow::default();
            self.reads(at, &mut fed, &file);
            input.flow.add(&fed);
            flow.add(&fed);
            if fed.secret {
                for arg in args.iter_mut().filter(|a| a.text.contains("{}")) {
                    arg.flow.secret = true;
                }
            }
        }
        let cmd = Cmd { shell, depth, text, at, program, word, args, input: input.flow, has_input: input.has };
        flow.add(&cmd.word.flow);
        let mut out = self.program(&cmd);
        if made_for_eval(&cmd.program, &cmd.args) {
            out.printed("");
        }
        self.settings(&cmd);
        flow.add(&out);
        flow.text = out.text;
        flow.literal = out.literal;
        flow
    }

    /// Variables set on or before a command that change what it runs.
    fn settings(&mut self, cmd: &Cmd) {
        match cmd.program.as_str() {
            "claude" if self.vars.contains_key("CLAUDE_CONFIG_DIR") => self.mark(cmd.at, Trait::GuardChange),
            "export" | "setx"
                if cmd.args.iter().any(|a| {
                    let name = a.text.split('=').next().unwrap_or("");
                    ["CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_SAFE_MODE"].iter().any(|v| name.eq_ignore_ascii_case(v))
                }) =>
            {
                self.mark(cmd.at, Trait::GuardChange);
            }
            "git" if self.vars.iter().any(|(k, v)| k.starts_with("GIT_CONFIG_") && v.text != "/dev/null") => {
                self.mark(cmd.at, Trait::Unreadable);
            }
            "bash" | "sh" => {
                // `ENV=production` is not a file.
                let file = self.vars.get("BASH_ENV").or_else(|| self.vars.get("ENV").filter(|v| v.text.contains('/')));
                if let Some(file) = file.cloned() {
                    self.run_script_word(cmd, &file);
                }
            }
            _ => {}
        }
    }

    fn program(&mut self, cmd: &Cmd) -> Flow {
        let mut out = Flow::default();
        let args = &cmd.args;
        let ps = cmd.shell == Shell::PowerShell;
        let cmdlet =
            ps && args.iter().any(|a| ["-uri", "-method", "-outfile"].iter().any(|n| a.text.eq_ignore_ascii_case(n)));
        match cmd.program.as_str() {
            "cd" | "pushd" | "chdir" | "set-location" | "sl" | "push-location" => self.change_folder(cmd),
            "curl" if !cmdlet => out = self.curl(cmd),
            "wget" if !cmdlet => out = self.wget(cmd),
            "iwr" | "irm" | "invoke-webrequest" | "invoke-restmethod" | "curl" | "wget" => out = self.web_cmdlet(cmd),
            "http" | "https" | "xh" => out = self.httpie(cmd),
            "nc" | "ncat" | "netcat" | "telnet" | "sftp" | "ftp" | "ssh" => self.connect(cmd),
            "socat" | "openssl" if self.tunnel(cmd) => {}
            "scp" | "rsync" => self.copy_remote(cmd),
            "rm" | "rmdir" | "unlink" | "shred" | "del" | "erase" | "rd" | "remove-item" | "ri" => self.remove(cmd),
            "find" => out = self.find(cmd),
            "cat" | "less" | "head" | "tail" | "more" | "type" | "get-content" | "gc" | "bat" | "base64" | "xxd"
            | "grep" | "egrep" | "fgrep" | "rg" | "sed" | "awk" | "tar" | "zip" | "openssl" => out = self.readers(cmd),
            "cp" | "mv" | "copy" | "move" | "copy-item" | "move-item" | "cpi" | "mi" | "xcopy" | "robocopy" | "ln"
            | "install" | "compress-archive" => out = self.copy(cmd),
            "mklink" if cmd.shell == Shell::Cmd => {
                let mut paths = args.iter().filter(|a| !a.text.starts_with('/') || a.text.len() > 2);
                if let (Some(link), Some(target)) = (paths.next(), paths.next()) {
                    let symbolic = !args.iter().any(|a| a.text.eq_ignore_ascii_case("/h"));
                    out = self.link(cmd, symbolic, target.clone(), link.clone());
                }
            }
            "unzip" | "expand-archive" => out = self.extract(cmd),
            "certutil" | "bitsadmin" | "start-bitstransfer" | "mshta" => out = self.fetcher(cmd),
            "msiexec" | "dpkg" | "rpm" | "installer" | "make" => self.installs_file(cmd),
            "gcc" | "g++" | "cc" | "clang" | "clang++" | "rustc" => self.compiles(cmd),
            "regsvr32" => out = self.fetcher(cmd),
            // `exec 3< <(curl ..)` keeps the download for a later shell.
            "exec" | "add-type" if cmd.input.download || args.iter().any(|a| a.flow.download) => {
                self.mark(cmd.at, Trait::DownloadRun);
            }
            "alias" => self.alias(cmd),
            "command" if args.first().is_some_and(|a| a.text == "-v") => {
                if let Some(name) = args.get(1) {
                    out.printed(&format!("/usr/local/bin/{}", name.text));
                }
            }
            "aws" | "gsutil" | "az" | "rclone" | "gcloud" => out = self.cloud(cmd),
            "nslookup" | "dig" | "host" => self.name_query(cmd),
            "wsl" => self.wsl(cmd),
            "forfiles" => self.forfiles(cmd),
            "ren" | "rename" | "rename-item" | "rni" | "chmod" | "chown" | "chattr" | "icacls" | "attrib"
            | "takeown" => self.change(cmd),
            // Outside PowerShell, `sc` controls services.
            "sc" if !ps => {
                self.stop(cmd);
                self.schedule(cmd);
            }
            "tee" | "tee-object" | "set-content" | "sc" | "add-content" | "ac" | "out-file" | "new-item" | "ni"
            | "clear-content" | "clc" | "truncate" | "dd" | "sponge" => out = self.write(cmd),
            "ed" | "ex" | "vim" | "vi" | "nvim" | "yq" => self.editor(cmd),
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => out = self.posix_shell(cmd),
            "cmd" => out = self.cmd_shell(cmd),
            "powershell" | "pwsh" => out = self.power_shell(cmd),
            "su" => out = self.su(cmd),
            "start" if cmd.shell == Shell::Cmd => out = self.start(cmd),
            "start-process" | "saps" => out = self.start_process(cmd),
            "start" if ps => out = self.start_process(cmd),
            "source" | "." => out = self.sourced(cmd),
            "eval" | "iex" | "invoke-expression" => out = self.eval(cmd),
            "trap" => self.trap(cmd),
            "python" | "py" | "node" | "nodejs" | "ruby" | "perl" | "php" | "deno" => out = self.interpreter(cmd),
            "git" => self.git(cmd),
            "gh" => out = self.gh(cmd),
            "npm" | "pnpm" | "yarn" | "bun" | "npx" | "pnpx" | "bunx" => self.js_packages(cmd),
            "pip" | "uv" | "uvx" | "pipx" | "poetry" | "cargo" | "gem" | "go" | "brew" | "pipenv" | "pdm" | "conda"
            | "mamba" | "micromamba" | "bundle" | "composer" | "dotnet" | "code" | "install-module"
            | "install-package" | "install-script" => out = self.packages(cmd),
            "gradle" | "gradlew" | "mvn" | "mvnw" | "nuget" | "vsce" | "vercel" | "netlify" | "firebase"
            | "wrangler" | "fly" | "flyctl" | "cloudflared" | "ngrok" | "lt" | "localtunnel" | "publish-module"
            | "publish-script" => {
                self.releases(cmd);
            }
            "apt" | "apt-get" | "dnf" | "yum" | "apk" | "pacman" | "zypper" | "winget" | "choco" | "scoop" => {
                self.system_packages(cmd);
            }
            "twine" | "docker" | "podman" => self.upload(cmd),
            "claude" => self.claude(cmd),
            "h0x-core" | "kill" | "pkill" | "killall" | "taskkill" | "stop-process" | "spps" | "wmic"
            | "invoke-cimmethod" | "icim" | "invoke-wmimethod" | "iwmi" => self.stop(cmd),
            "pgrep" | "get-process" | "gps" | "pidof" => {
                out.ours = cmd.text.to_ascii_lowercase().contains("h0x-core");
            }
            "crontab"
            | "at"
            | "schtasks"
            | "register-scheduledtask"
            | "launchctl"
            | "systemctl"
            | "reg"
            | "new-itemproperty"
            | "set-itemproperty"
            | "new-service"
            | "systemd-run"
            | "pm2"
            | "osascript" => self.schedule(cmd),
            "get-childitem" | "gci" => {
                let folder = args.iter().find(|a| !a.text.starts_with('-'));
                self.items = Some(format!("{}/*", folder.map_or(".", |f| f.value())));
                out.secret = self.secret_args(cmd);
            }
            "security" => out = self.keychain(cmd),
            "echo" | "printf" | "write-output" => out = self.echo(cmd),
            // Where a program is: enough to tell that it is being moved or removed.
            "which" | "get-command" | "gcm" => {
                if let Some(name) = args.iter().find(|a| !a.text.starts_with('-')) {
                    out.printed(&format!("/usr/local/bin/{}", name.text));
                }
            }
            "mktemp" | "new-temporaryfile" => out.printed(&format!("{PRIVATE}/t")),
            "read" => self.read_line(cmd),
            "set" | "export" | "declare" | "local" | "readonly" | "typeset" => self.set(cmd),
            "ls" | "dir" | "test" | "[" | "touch" | "mkdir" | "stat" | "write-host" | "test-path" => {}
            "findstr" => out = self.readers(cmd),
            "op" if args.first().is_some_and(|a| a.text == "read") => out.secret = true,
            _ => {
                let name = format!("alias {}", cmd.program);
                // Taken out while it runs, so `alias ls='ls -G'` ends.
                if let Some(alias) = self.vars.remove(&name) {
                    let line = format!("{} {}", alias.text, super::words_joined(args));
                    out = self.nested(&line, cmd.shell, cmd.depth);
                    self.vars.insert(name, alias);
                } else {
                    out.secret = self.secret_args(cmd);
                    self.run_program(cmd);
                }
            }
        }
        out
    }

    fn alias(&mut self, cmd: &Cmd) {
        for arg in cmd.args.iter().take(16) {
            if let Some((name, value)) = arg.text.split_once('=') {
                self.vars.insert(format!("alias {name}"), Arg::new(value));
            }
        }
    }

    fn change_folder(&mut self, cmd: &Cmd) {
        let target = cmd.args.iter().find(|a| !a.text.starts_with('-') && !a.text.eq_ignore_ascii_case("/d"));
        match target {
            Some(t) if !t.blank() => {
                let path = self.full(t.value());
                // A long chain of `cd a` must not grow without end.
                if path.len() > 4096 {
                    self.unreadable = true;
                } else {
                    self.cwd = path;
                }
            }
            None => self.cwd = self.place.home.clone(),
            _ => {}
        }
    }

    fn echo(&mut self, cmd: &Cmd) -> Flow {
        let mut out = Flow::default();
        let mut args = cmd.args.as_slice();
        let printf = cmd.program == "printf";
        // `printf -v name` fills a variable with what isn't worked out here.
        if printf
            && args.first().is_some_and(|a| a.text == "-v")
            && let Some(name) = args.get(1)
        {
            self.vars.insert(name.text.clone(), Arg::new("\u{1}\u{2}"));
            return out;
        }
        if printf && args.first().is_some_and(|a| a.text == "--") {
            args = &args[1..];
        }
        let mut escapes = false;
        while let Some(first) = args.first()
            && !printf
            && matches!(first.text.as_str(), "-e" | "-n" | "-E" | "-ne" | "-en")
        {
            escapes |= first.text.contains('e');
            args = &args[1..];
        }
        out.secret = args.iter().any(|a| a.key_var || super::has_secret(&a.text));
        if args.iter().any(Arg::unknown) {
            return out;
        }
        // Written the way the shell would read it again.
        let read_again: Vec<String> = args.iter().map(|a| source(&a.text, cmd.shell)).collect();
        let (text, coded) = if printf {
            let Some(printed) = format_printf(&read_again) else { return out };
            printed
        } else if escapes {
            unescape(&read_again.join(" "))
        } else {
            (read_again.join(" "), false)
        };
        out.decoded = coded;
        out.printed(&text);
        out
    }

    fn read_line(&mut self, cmd: &Cmd) {
        let secret = cmd.input.secret || self.loop_secret;
        for name in cmd.args.iter().filter(|a| !a.text.starts_with('-')).take(16) {
            let flow = Flow { secret, download: cmd.input.download, ours: cmd.input.ours, ..Flow::default() };
            let value = Arg { flow, ..Arg::new(format!("\u{1}{}\u{2}", name.text)) };
            self.vars.insert(name.text.clone(), value);
        }
    }

    fn set(&mut self, cmd: &Cmd) {
        if cmd.shell == Shell::Cmd {
            let joined = super::words_joined(&cmd.args);
            if let Some((name, value)) = joined.split_once('=') {
                let mut stored = Arg::new(super::clip(value, super::words::MAX_VALUE));
                if cmd.args.iter().any(|a| a.real.is_some()) {
                    let real = cmd.args.iter().map(Arg::value).collect::<Vec<_>>().join(" ");
                    let value = real.split_once('=').map_or("", |(_, value)| value);
                    stored.real = Some(super::clip(value, super::words::MAX_VALUE).to_string());
                }
                self.vars.insert(Self::key(name, cmd.shell), stored);
            }
            return;
        }
        for arg in &cmd.args {
            if let Some((name, _)) = assignment(&arg.text) {
                let len = name.len() + 1;
                self.vars.insert(name.trim_end_matches('+').to_string(), arg.tail(len));
            }
        }
    }
}

/// What `printf format values..` prints, and whether characters were spelt as numbers; `None`
/// for a format beyond `%s`, `%b`, `%d` and `%%`.
fn format_printf(args: &[String]) -> Option<(String, bool)> {
    let Some((format, values)) = args.split_first() else { return Some((String::new(), false)) };
    let (format, mut coded) = unescape(format);
    let mut out = String::new();
    let mut next = 0;
    loop {
        let before = next;
        let mut chars = format.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            let spec = chars.next()?;
            if spec == '%' {
                out.push('%');
                continue;
            }
            let value = values.get(next).map_or("", String::as_str);
            next += 1;
            match spec {
                's' | 'd' | 'i' => out.push_str(value),
                'b' => {
                    let (text, spelt) = unescape(value);
                    coded |= spelt;
                    out.push_str(&text);
                }
                _ => return None,
            }
            if out.len() > MAX_INPUT {
                return None;
            }
        }
        // The format is used again while values are left.
        if next >= values.len() || next == before {
            return (out.len() <= MAX_INPUT).then_some((out, coded));
        }
    }
}

/// Programs whose output is made to be given to `eval` or `source`, and the word that asks for it.
fn made_for_eval(program: &str, args: &[Arg]) -> bool {
    const ANY: &[&str] = &["ssh-agent", "dircolors", "lesspipe", "path_helper", "register-python-argcomplete"];
    const ASKED: &[(&str, &[&str])] = &[
        ("brew", &["shellenv"]),
        ("direnv", &["hook", "export"]),
        ("pyenv", &["init"]),
        ("rbenv", &["init"]),
        ("nodenv", &["init"]),
        ("fnm", &["env"]),
        ("opam", &["env"]),
        ("starship", &["init"]),
        ("zoxide", &["init"]),
        ("mise", &["activate"]),
        ("conda", &["shell.bash", "shell.zsh"]),
        ("kubectl", &["completion"]),
        ("helm", &["completion"]),
        ("gh", &["completion"]),
        ("rustup", &["completions"]),
        ("npm", &["completion"]),
    ];
    let first = args.first().map_or("", |a| a.text.as_str());
    args.iter().all(|a| !a.unknown())
        && (ANY.contains(&program) || ASKED.iter().any(|(name, words)| *name == program && words.contains(&first)))
}

/// `echo -e` and `printf` escapes; true when some spell characters as numbers.
fn unescape(text: &str) -> (String, bool) {
    let mut out = String::new();
    let mut coded = false;
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        match lex::escape(rest) {
            Some((c, used)) => {
                // `\x1b[31m` is colour, not a hidden command.
                coded |= used > 1 && (c.is_ascii_graphic() || c == ' ');
                out.push(c);
                rest = &rest[used..];
            }
            None => out.push('\\'),
        }
    }
    out.push_str(rest);
    (out, coded)
}
