//! The one place words are expanded: variables, `${..}` forms, substitutions, braces, `~` and word
//! splitting. An unknown part stays in the text as a marked hole, so paths can drop it, hosts can
//! see it and nothing mistakes it for plain text.

use super::Shell;
use super::lex::{self, Part, Word};
use super::paths::{home_var, is_glob, secret_name};
use super::walk::Walk;
use std::rc::Rc;

const OPEN: char = '\u{1}';
const CLOSE: char = '\u{2}';
/// Longest value of one argument or variable after expansion.
pub(super) const MAX_VALUE: usize = 8 * 1024;
/// All expanded words of one command line, over all nesting.
pub(super) const MAX_WORDS: usize = 20_000;

pub(super) fn holed(text: &str) -> bool {
    text.contains(OPEN)
}

fn hole(name: &str) -> String {
    format!("{OPEN}{name}{CLOSE}")
}

/// `text` with each hole replaced by what `with` makes of its variable name.
fn replace_holes(text: &str, with: impl Fn(&str) -> String) -> String {
    if !holed(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(OPEN) {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let end = after.find(CLOSE);
        out.push_str(&with(&after[..end.unwrap_or(after.len())]));
        rest = end.map_or("", |e| &after[e + 1..]);
    }
    out.push_str(rest);
    out
}

/// Unknown parts become nothing, as the shell would have it for a path.
pub(super) fn filled(text: &str) -> String {
    replace_holes(text, |_| String::new())
}

/// Text as a person would write it: `$NAME`, `$()`.
pub(super) fn shown(text: &str) -> String {
    replace_holes(text, |name| if name.is_empty() { "$()".to_string() } else { format!("${name}") })
}

/// Text to be read again by `shell`: unknown variables written the way it reads them.
pub(super) fn source(text: &str, shell: Shell) -> String {
    replace_holes(text, |name| match shell {
        _ if name.is_empty() => "$_unknown".to_string(),
        Shell::Cmd => format!("%{name}%"),
        _ => format!("${{{name}}}"),
    })
}

/// What a command's output carries into a pipe or a substitution.
#[derive(Clone, Debug, Default)]
pub(super) struct Flow {
    pub secret: bool,
    pub download: bool,
    /// Text that was decoded (base64 and the like), so nobody has read it.
    pub decoded: bool,
    /// Names HyperOx's own process.
    pub ours: bool,
    /// The output itself, when it is known.
    pub text: Option<Rc<str>>,
    /// `text` is what `$(..)` would give.
    pub literal: bool,
    /// Paths it lists, for `xargs`.
    pub names: Vec<String>,
}

impl Flow {
    /// Adds what `other` carries; the text itself does not join.
    pub(super) fn add(&mut self, other: &Flow) {
        self.secret |= other.secret;
        self.download |= other.download;
        self.decoded |= other.decoded;
        self.ours |= other.ours;
        if self.names.len() < 32 {
            self.names.extend(other.names.iter().take(32).cloned());
        }
    }

    pub(super) fn printed(&mut self, text: &str) {
        self.text = Some(Rc::from(super::clip(text, super::MAX_INPUT)));
        self.literal = true;
    }
}

/// One argument after expansion.
#[derive(Clone, Debug, Default)]
pub(super) struct Arg {
    pub text: String,
    /// The same with values from the environment filled in: only for paths and hosts.
    pub real: Option<String>,
    pub flow: Flow,
    /// Holds a variable that is named like a key or password.
    pub key_var: bool,
    /// `<(..)`: a file holding a command's output.
    pub file_sub: bool,
}

impl Arg {
    pub(super) fn new(text: impl Into<String>) -> Arg {
        Arg { text: text.into(), ..Arg::default() }
    }

    /// The same argument with `from..` of its text.
    pub(super) fn tail(&self, from: usize) -> Arg {
        Arg {
            text: self.text.get(from..).unwrap_or("").to_string(),
            real: self.real.as_deref().map(|r| r.get(from..).unwrap_or(r).to_string()),
            ..self.clone()
        }
    }

    /// For paths and hosts.
    pub(super) fn value(&self) -> &str {
        self.real.as_deref().unwrap_or(&self.text)
    }

    pub(super) fn unknown(&self) -> bool {
        holed(self.value())
    }

    /// Nothing of it is known.
    pub(super) fn blank(&self) -> bool {
        holed(self.value()) && filled(self.value()).trim_matches(['/', '\\', '.', ' ']).is_empty()
    }

    /// Appends `other`, keeping the text and the real value in step.
    pub(super) fn push(&mut self, other: &Arg) {
        if self.text.len() + other.text.len() > MAX_VALUE {
            self.text.push_str(&hole(""));
            return;
        }
        if self.real.is_some() || other.real.is_some() {
            let real = self.real.get_or_insert_with(|| self.text.clone());
            real.push_str(super::clip(other.value(), MAX_VALUE));
        }
        self.text.push_str(&other.text);
        self.key_var |= other.key_var;
        self.flow.add(&other.flow);
    }

    pub(super) fn lit(&mut self, text: &str) {
        if let Some(real) = &mut self.real {
            real.push_str(text);
        }
        self.text.push_str(text);
    }
}

/// A member of a value that is a path: itself, its folder, or something unknown.
fn member_of(value: Arg, member: &str) -> Arg {
    let parent = |path: &str| path.rsplit_once(['/', '\\']).map(|(folder, _)| folder.to_string());
    match member.to_ascii_lowercase().as_str() {
        "source" | "path" | "definition" | "fullname" => return value,
        "directory" | "directoryname" => {
            if let Some(folder) = parent(&value.text) {
                let real = value.real.as_deref().and_then(parent);
                return Arg { text: folder, real, ..value };
            }
        }
        _ => {}
    }
    Arg { text: hole(""), real: None, ..value }
}

/// `{a,b}` and `{1..3}`, left to right, at most `left` words.
fn braces(text: &str, left: usize, into: &mut Vec<String>) -> bool {
    let b = text.as_bytes();
    let mut open = 0;
    let mut depth = 0;
    let mut commas = Vec::new();
    for (i, c) in b.iter().enumerate() {
        match c {
            b'{' => {
                if depth == 0 {
                    open = i;
                    commas.clear();
                }
                depth += 1;
            }
            b',' if depth == 1 => commas.push(i),
            b'}' if depth > 0 => {
                depth -= 1;
                if depth > 0 {
                    continue;
                }
                let inner = &text[open + 1..i];
                let choices: Vec<String> = if commas.is_empty() {
                    let range = inner.split_once("..").and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
                    let Some((a, b)): Option<(i64, i64)> = range else { continue };
                    if a.abs_diff(b) > 64 {
                        return false;
                    }
                    (a.min(b)..=a.max(b)).map(|n| n.to_string()).collect()
                } else {
                    let mut from = open + 1;
                    let ends = commas.iter().copied().chain([i]);
                    ends.map(|end| {
                        let choice = text[from..end].to_string();
                        from = end + 1;
                        choice
                    })
                    .collect()
                };
                for choice in choices {
                    let word = format!("{}{choice}{}", &text[..open], &text[i + 1..]);
                    if into.len() >= left || !braces(&word, left, into) {
                        return false;
                    }
                }
                return true;
            }
            _ => {}
        }
    }
    into.push(text.to_string());
    true
}

impl Walk<'_> {
    pub(super) fn key(name: &str, shell: Shell) -> String {
        if shell == Shell::Posix { name.to_string() } else { name.to_ascii_lowercase() }
    }

    fn lookup(&mut self, name: &str, shell: Shell) -> Arg {
        if let Some(value) = self.vars.get(&Self::key(name, shell)) {
            return value.clone();
        }
        let ps = shell == Shell::PowerShell;
        let home = &self.place.home;
        if name == "IFS" {
            return Arg::new(" ");
        }
        if name == "PWD" || ps && name.eq_ignore_ascii_case("pwd") {
            return Arg::new(self.cwd.clone());
        }
        if ps && name.eq_ignore_ascii_case("profile") {
            return Arg::new(format!("{home}/Documents/PowerShell/Microsoft.PowerShell_profile.ps1"));
        }
        if name.eq_ignore_ascii_case("home") || name.eq_ignore_ascii_case("userprofile") {
            return Arg::new(home.clone());
        }
        let known = (self.env)(name).filter(|v| !v.is_empty()).or_else(|| home_var(name, home));
        let mut arg = Arg::new(hole(name));
        arg.key_var = secret_name(name);
        arg.real = known.map(|v| super::clip(&v, MAX_VALUE).to_string());
        arg
    }

    fn param(&mut self, name: &str, op: &str, shell: Shell, depth: usize) -> Arg {
        if name.starts_with('#') {
            return Arg::new("0");
        }
        if name.starts_with('!') {
            return Arg::new(hole(""));
        }
        let value = self.lookup(name, shell);
        if op.is_empty() {
            return value;
        }
        let word = op.strip_prefix(':').unwrap_or(op);
        let unset = value.unknown();
        match word.chars().next() {
            Some('-' | '=') if unset => self.default_word(&word[1..], shell, depth),
            Some('+') if !unset => self.default_word(&word[1..], shell, depth),
            Some(c @ ('%' | '#')) => {
                let pattern = word.trim_start_matches(c);
                let mut value = value;
                if !is_glob(pattern) && !unset && value.real.is_none() {
                    let cut =
                        if c == '%' { value.text.strip_suffix(pattern) } else { value.text.strip_prefix(pattern) };
                    if let Some(cut) = cut {
                        value.text = cut.to_string();
                    }
                }
                value
            }
            _ => value,
        }
    }

    fn default_word(&mut self, text: &str, shell: Shell, depth: usize) -> Arg {
        if depth > super::MAX_DEPTH {
            self.unreadable = true;
            return Arg::new(hole(""));
        }
        let word = lex::interpolated(text, shell);
        self.join(&word, shell, depth + 1)
    }

    /// A word as one argument, without splitting or braces.
    pub(super) fn join(&mut self, word: &Word, shell: Shell, depth: usize) -> Arg {
        let mut arg = Arg::default();
        // What a member name already took from the next literal.
        let mut used = 0;
        for (at, part) in word.parts.iter().enumerate() {
            if arg.text.len() > super::MAX_INPUT {
                self.unreadable = true;
                break;
            }
            match part {
                Part::Lit(text) => {
                    let rest = text.get(std::mem::take(&mut used)..).unwrap_or("");
                    arg.lit(super::clip(rest, super::MAX_INPUT));
                }
                Part::Var { name, op } => {
                    let value = self.param(name, op, shell, depth);
                    self.charge(value.text.len());
                    arg.push(&value);
                }
                Part::Sub { text, file } => {
                    let mut value = self.substituted(text, *file, shell, depth);
                    // `(..).Source`: a member, not more of the name.
                    if shell == Shell::PowerShell
                        && !word.quoted
                        && let Some(Part::Lit(next)) = word.parts.get(at + 1)
                        && let Some(member) = next.strip_prefix('.')
                    {
                        let len = member.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(member.len());
                        if len > 0 {
                            value = member_of(value, &member[..len]);
                            used = len + 1;
                        }
                    }
                    if *file {
                        arg.file_sub = true;
                        arg.flow.text = value.flow.text.clone();
                    }
                    arg.push(&value);
                }
                Part::Table(body) => {
                    if depth >= super::MAX_DEPTH {
                        self.unreadable = true;
                        continue;
                    }
                    let inner = lex::lex(body, shell).0;
                    for token in inner {
                        if let lex::Tok::Word(word) = token.tok {
                            let value = self.join(&word, shell, depth + 1);
                            arg.flow.add(&value.flow);
                            arg.key_var |= value.key_var;
                        }
                    }
                    arg.lit(&hole(""));
                }
                Part::List(set) => arg.lit(set),
            }
        }
        arg
    }

    /// What `$(..)`, `(..)` or `<(..)` puts in the word.
    fn substituted(&mut self, text: &str, file: bool, shell: Shell, depth: usize) -> Arg {
        if shell == Shell::PowerShell
            && let Some(joined) = self.ps_joined(text, depth)
        {
            return joined;
        }
        let flow = self.nested(text, shell, depth);
        let mut arg = Arg::default();
        arg.flow.add(&flow);
        match flow.text.as_deref() {
            Some(out) if file => {
                arg.flow.text = Some(Rc::from(out));
                arg.lit(&hole(""));
            }
            Some(out) if flow.literal && out.len() <= MAX_VALUE => arg.lit(out.trim_end_matches('\n')),
            _ => arg.lit(&hole("")),
        }
        arg
    }

    /// `[IO.Path]::Combine(a, b)` or `Join-Path a b` as one path; `None` for any other text. A
    /// part that is not known stays in it as unknown.
    pub(super) fn ps_joined(&mut self, text: &str, depth: usize) -> Option<Arg> {
        let mut text = text.trim();
        if depth >= super::MAX_DEPTH || text.len() > MAX_VALUE {
            return None;
        }
        if let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
            text = inner.trim();
        }
        let lower = text.to_ascii_lowercase();
        let combine = ["[io.path]::combine(", "[system.io.path]::combine("]
            .iter()
            .find(|head| lower.starts_with(*head))
            .and_then(|head| text[head.len()..].strip_suffix(')'));
        let mut parts = Vec::new();
        if let Some(inside) = combine {
            for part in super::expr::split(inside, ',') {
                let value = self.ps_joined(part, depth + 1).unwrap_or_else(|| {
                    match lex::lex(part, Shell::PowerShell).0.as_slice() {
                        [lex::Token { tok: lex::Tok::Word(word), .. }] => self.join(word, Shell::PowerShell, depth + 1),
                        _ => Arg::new(hole("")),
                    }
                });
                parts.push(value);
            }
        } else if lower.starts_with("join-path ") {
            for token in lex::lex(text, Shell::PowerShell).0.into_iter().skip(1) {
                let lex::Tok::Word(word) = token.tok else { return None };
                if word.quoted || !word.plain().is_some_and(|w| w.starts_with('-')) {
                    parts.push(self.join(&word, Shell::PowerShell, depth + 1));
                }
            }
        }
        let mut parts = parts.into_iter();
        let mut path = parts.next()?;
        for part in parts {
            // `Combine` starts again at a part that is a whole path.
            let value = part.value();
            if combine.is_some() && (value.starts_with(['/', '\\']) || value.get(1..2) == Some(":")) {
                path = part;
                continue;
            }
            if !path.value().ends_with(['/', '\\']) {
                path.lit("/");
            }
            path.push(&part);
        }
        Some(path)
    }

    /// `@name`: the parameters in the table of that name; unknown when it was not written out.
    pub(super) fn splat(&mut self, name: &str, depth: usize, into: &mut Vec<Arg>) {
        let body = self.tables.get(&Self::key(name, Shell::PowerShell)).cloned();
        match body.and_then(|body| self.parameters(&body, depth)) {
            Some(args) if !args.is_empty() => into.extend(args),
            _ => into.push(Arg::new(hole(name))),
        }
    }

    /// The inside of `@{ Key = value; .. }` as `-Key value`.
    fn parameters(&mut self, body: &str, depth: usize) -> Option<Vec<Arg>> {
        let tokens = lex::lex(body, Shell::PowerShell).0;
        let mut args = Vec::new();
        for statement in tokens.split(|t| matches!(t.tok, lex::Tok::Semi)) {
            let words: Vec<&Word> = statement
                .iter()
                .filter_map(|t| match &t.tok {
                    lex::Tok::Word(word) => Some(word),
                    _ => None,
                })
                .collect();
            match words.as_slice() {
                [] if statement.is_empty() => {}
                [key, equals, value] if equals.plain() == Some("=") && words.len() == statement.len() => {
                    let key = Arg::new(format!("-{}", key.plain()?));
                    match value.parts.as_slice() {
                        [Part::Var { name, .. }] if name.eq_ignore_ascii_case("true") => args.push(key),
                        [Part::Var { name, .. }] if name.eq_ignore_ascii_case("false") => {}
                        _ => args.extend([key, self.join(value, Shell::PowerShell, depth + 1)]),
                    }
                }
                _ => return None,
            }
        }
        Some(args)
    }

    /// Takes `bytes` from what expansion may still produce.
    fn charge(&mut self, bytes: usize) {
        if bytes > self.bytes {
            self.unreadable = true;
            self.words = 0;
        }
        self.bytes = self.bytes.saturating_sub(bytes);
    }

    /// The arguments one word becomes.
    pub(super) fn expand(&mut self, word: &Word, shell: Shell, depth: usize, into: &mut Vec<Arg>) {
        if self.words == 0 {
            self.unreadable = true;
            return;
        }
        let mut arg = self.join(word, shell, depth);
        let posix = shell == Shell::Posix;
        let first_lit = match word.parts.first() {
            Some(Part::Lit(t)) => Some(t.as_str()),
            _ => None,
        };
        // `~user`
        if !word.quoted
            && let Some(name) = first_lit.and_then(|t| t.strip_prefix('~'))
        {
            let name = name.split(['/', '\\']).next().unwrap_or("");
            let home = self.place.home.clone();
            if !name.is_empty() {
                let folder = if home.rsplit('/').next() == Some(name) {
                    Some(home)
                } else {
                    (name == "root").then(|| "/root".to_string())
                };
                if let Some(folder) = folder {
                    arg.text = folder + &arg.text[name.len() + 1..];
                }
            }
        }
        let variable = word.parts.iter().any(|p| matches!(p, Part::Var { .. }));
        let split = shell != Shell::PowerShell
            && !word.quoted
            && variable
            && arg.real.is_none()
            && !(posix && first_lit.is_some_and(|t| t.contains('=')));
        let mut pieces = Vec::new();
        if posix && !word.quoted && arg.real.is_none() && arg.text.contains('{') && arg.text.contains([',', '.']) {
            let mut words = Vec::new();
            if arg.text.len() <= 1024 && braces(&arg.text, 256, &mut words) {
                if words.len() > 1 {
                    pieces = words;
                }
            } else {
                self.unreadable = true;
            }
        }
        if pieces.is_empty() && split {
            pieces = arg.text.split_whitespace().take(MAX_WORDS).map(str::to_string).collect();
            if pieces.is_empty() {
                return;
            }
        }
        if pieces.is_empty() {
            self.words = self.words.saturating_sub(1);
            into.push(arg);
            return;
        }
        for text in pieces {
            if self.words == 0 {
                self.unreadable = true;
                return;
            }
            self.words -= 1;
            self.charge(text.len());
            into.push(Arg { text, ..arg.clone() });
        }
    }
}
