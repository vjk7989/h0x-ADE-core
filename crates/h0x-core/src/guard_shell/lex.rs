//! The tokeniser for POSIX sh, cmd and PowerShell: words (still unexpanded) and operators.

use super::Shell;

#[derive(Debug)]
pub(super) enum Part {
    Lit(String),
    /// A variable; `op` is what follows the name inside `${..}`.
    Var {
        name: String,
        op: String,
    },
    /// The text of a command substitution (or a PowerShell parenthesis). `file` is `<(..)`.
    Sub {
        text: String,
        file: bool,
    },
    /// The inside of PowerShell's `@{..}`.
    Table(String),
    /// The set of cmd's `for .. in (..)`.
    List(String),
}

#[derive(Debug, Default)]
pub(super) struct Word {
    pub parts: Vec<Part>,
    /// Some of it was quoted or escaped.
    pub quoted: bool,
}

impl Word {
    /// The word as written, when it is plain text.
    pub(super) fn plain(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [Part::Lit(text)] => Some(text),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Redir {
    In,
    Out,
    /// `<<<`
    Text,
}

pub(super) enum Tok {
    Word(Word),
    /// `;` `&&` `||` `&` newline
    Semi,
    Pipe,
    Open,
    Close,
    Redir(Redir),
    Here {
        body: String,
        literal: bool,
    },
}

pub(super) struct Token {
    pub tok: Tok,
    pub start: usize,
    pub end: usize,
}

struct Lexer<'a> {
    s: &'a str,
    i: usize,
    shell: Shell,
    word: Word,
    lit: String,
    /// Where the word being read began.
    start: Option<usize>,
    toks: Vec<Token>,
    /// Heredocs waiting for their body: token index, end mark, `<<-`.
    heres: Vec<(usize, String, bool)>,
    /// Inside `[[ .. ]]`, where operators are words.
    testing: bool,
    unbalanced: bool,
    /// Arithmetic inside arithmetic, so far.
    sums: usize,
}

/// Index of the `close` that ends the group whose inside begins at `from`.
fn closing(s: &str, from: usize, shell: Shell, open: u8, close: u8) -> Option<usize> {
    let b = s.as_bytes();
    let escape = match shell {
        Shell::Posix => b'\\',
        Shell::Cmd => b'^',
        Shell::PowerShell => b'`',
    };
    // Whether the text around each open group was inside double quotes.
    let mut stack: Vec<bool> = Vec::new();
    let mut quoted = false;
    let mut heres: Vec<&str> = Vec::new();
    let mut i = from;
    while i < b.len() {
        let c = b[i];
        if c == escape {
            i += 2;
            continue;
        }
        match c {
            b'"' => quoted = !quoted,
            b'\'' if !quoted && shell != Shell::Cmd => i += 1 + s.get(i + 1..)?.find('\'')?,
            b'$' if quoted && b.get(i + 1) == Some(&b'(') && open == b'(' => {
                stack.push(true);
                quoted = false;
                i += 1;
            }
            c if c == open && !quoted => stack.push(false),
            c if c == close && !quoted => match stack.pop() {
                Some(was) => quoted = was,
                None => return Some(i),
            },
            b'<' if !quoted && shell == Shell::Posix && b.get(i + 1) == Some(&b'<') => {
                if b.get(i + 2) == Some(&b'<') {
                    i += 3;
                    continue;
                }
                let mark = s.get(i + 2..)?.trim_start_matches(['-', ' ', '\t', '\'', '"', '\\']);
                let end = mark.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(mark.len());
                if end > 0 {
                    heres.push(&mark[..end]);
                }
                i += 1;
            }
            b'\n' if !quoted && !heres.is_empty() => {
                let mut at = i + 1;
                for mark in heres.drain(..) {
                    while at < b.len() {
                        let line = s[at..].split('\n').next().unwrap_or("");
                        at += line.len() + 1;
                        if line.trim() == mark {
                            break;
                        }
                    }
                }
                i = at;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The tokens of `s`, and whether a quote or group was left open.
pub(super) fn lex(s: &str, shell: Shell) -> (Vec<Token>, bool) {
    let mut lexer = Lexer::new(s, shell);
    lexer.tokens();
    (lexer.toks, lexer.unbalanced)
}

/// A heredoc body or a default value: one word with its variables and substitutions.
pub(super) fn interpolated(s: &str, shell: Shell) -> Word {
    read_text(s, shell, 0)
}

fn read_text(s: &str, shell: Shell, sums: usize) -> Word {
    let mut lexer = Lexer::new(s, shell);
    lexer.sums = sums;
    lexer.begin();
    lexer.interpolated(None);
    if !lexer.lit.is_empty() {
        lexer.word.parts.push(Part::Lit(std::mem::take(&mut lexer.lit)));
    }
    lexer.word
}

impl<'a> Lexer<'a> {
    fn new(s: &'a str, shell: Shell) -> Self {
        Lexer {
            s,
            i: 0,
            shell,
            word: Word::default(),
            lit: String::new(),
            start: None,
            toks: Vec::new(),
            heres: Vec::new(),
            testing: false,
            unbalanced: false,
            sums: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.s[self.i..].chars().next()
    }

    fn next_is(&self, text: &str) -> bool {
        self.s[self.i..].starts_with(text)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.i += c.len_utf8();
        Some(c)
    }

    fn begin(&mut self) {
        self.start.get_or_insert(self.i);
    }

    fn take(&mut self) {
        self.begin();
        if let Some(c) = self.bump() {
            self.lit.push(c);
        }
    }

    fn part(&mut self, part: Part) {
        if !self.lit.is_empty() {
            self.word.parts.push(Part::Lit(std::mem::take(&mut self.lit)));
        }
        self.word.parts.push(part);
    }

    fn end_word(&mut self) {
        let Some(start) = self.start.take() else { return };
        if !self.lit.is_empty() {
            self.word.parts.push(Part::Lit(std::mem::take(&mut self.lit)));
        }
        let word = std::mem::take(&mut self.word);
        match word.plain() {
            Some("[[") if self.shell == Shell::Posix => self.testing = true,
            Some("]]") => self.testing = false,
            _ => {}
        }
        self.toks.push(Token { tok: Tok::Word(word), start, end: self.i });
    }

    /// An operator of `len` bytes.
    fn op(&mut self, tok: Tok, len: usize) {
        self.end_word();
        let start = self.i;
        self.i = (self.i + len).min(self.s.len());
        self.toks.push(Token { tok, start, end: self.i });
    }

    /// The text of the group that opens `skip` bytes ahead; moves past it.
    fn inside(&mut self, skip: usize, open: u8, close: u8) -> &'a str {
        self.begin();
        let s = self.s;
        let from = (self.i + skip).min(s.len());
        match closing(s, from, self.shell, open, close) {
            Some(end) => {
                self.i = end + 1;
                &s[from..end]
            }
            None => {
                self.unbalanced = true;
                self.i = s.len();
                &s[from..]
            }
        }
    }

    fn group(&mut self, skip: usize, file: bool) {
        let text = self.inside(skip, b'(', b')').to_string();
        self.part(Part::Sub { text, file });
    }

    fn name(&mut self) -> String {
        let rest = &self.s[self.i..];
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
        self.i += end;
        rest[..end].to_string()
    }

    fn var(&mut self, name: &str, op: &str) {
        self.part(Part::Var { name: name.to_string(), op: op.to_string() });
    }

    /// At a `$`.
    fn dollar(&mut self) {
        self.begin();
        if self.next_is("$((") {
            // Arithmetic: only the substitutions inside it matter.
            let open = self.unbalanced;
            let inside = self.inside(2, b'(', b')');
            self.lit.push('0');
            let nested = inside.contains("$(") || inside.contains('`');
            if nested && self.unbalanced == open && self.sums < 4 {
                let word = read_text(inside, self.shell, self.sums + 1);
                for part in word.parts {
                    if matches!(part, Part::Sub { .. }) {
                        self.part(part);
                    }
                }
            }
        } else if self.next_is("$(") {
            self.group(2, false);
        } else if self.next_is("${") {
            let inside = self.inside(2, b'{', b'}');
            let inside = inside.strip_prefix("env:").unwrap_or(inside);
            let skip = usize::from(inside.starts_with(['#', '!']));
            let end =
                inside[skip..].find(|c: char| !(c.is_alphanumeric() || c == '_')).map_or(inside.len(), |at| at + skip);
            self.var(&inside[..end], &inside[end..]);
        } else {
            self.bump();
            if self.shell == Shell::PowerShell
                && self.s[self.i..].get(..4).is_some_and(|h| h.eq_ignore_ascii_case("env:"))
            {
                self.i += 4;
            }
            let name = self.name();
            if !name.is_empty() {
                self.var(&name, "");
            } else if matches!(self.peek(), Some('@' | '*' | '#' | '?' | '$' | '!')) {
                let special: String = self.bump().into_iter().collect();
                self.var(&special, "");
            } else {
                self.lit.push('$');
            }
        }
    }

    /// A posix backtick substitution.
    fn backtick(&mut self) {
        self.begin();
        self.bump();
        let mut inner = String::new();
        loop {
            match self.bump() {
                Some('`') => break,
                Some('\\') => inner.extend(self.bump()),
                Some(c) => inner.push(c),
                None => {
                    self.unbalanced = true;
                    break;
                }
            }
        }
        self.part(Part::Sub { text: inner, file: false });
    }

    fn single_quoted(&mut self) {
        self.begin();
        self.word.quoted = true;
        self.bump();
        loop {
            match self.bump() {
                Some('\'') if self.shell == Shell::PowerShell && self.next_is("'") => {
                    self.bump();
                    self.lit.push('\'');
                }
                Some('\'') => return,
                Some(c) => self.lit.push(c),
                None => {
                    self.unbalanced = true;
                    return;
                }
            }
        }
    }

    /// bash's `$'..'`, with its escapes decoded.
    fn ansi_quoted(&mut self) {
        self.begin();
        self.word.quoted = true;
        self.i += 2;
        loop {
            match self.bump() {
                Some('\'') => return,
                Some('\\') => match escape(&self.s[self.i..]) {
                    Some((c, used)) => {
                        self.lit.push(c);
                        self.i += used;
                    }
                    None => self.lit.push('\\'),
                },
                Some(c) => self.lit.push(c),
                None => {
                    self.unbalanced = true;
                    return;
                }
            }
        }
    }

    /// Interpolated text up to the closing `"`, or to the end for a heredoc body (`end` None).
    fn interpolated(&mut self, end: Option<char>) {
        loop {
            let Some(c) = self.peek() else {
                self.unbalanced |= end.is_some();
                return;
            };
            match c {
                c if Some(c) == end => {
                    self.bump();
                    if self.shell == Shell::PowerShell && self.next_is("\"") {
                        self.bump();
                        self.lit.push('"');
                        continue;
                    }
                    return;
                }
                '\\' if self.shell == Shell::Posix => {
                    self.bump();
                    match self.bump() {
                        Some('\n') | None => {}
                        Some(c) => {
                            if !"$`\"\\".contains(c) {
                                self.lit.push('\\');
                            }
                            self.lit.push(c);
                        }
                    }
                }
                '`' if self.shell == Shell::PowerShell => {
                    self.bump();
                    let c = self.bump();
                    self.lit.extend(c);
                }
                '`' if self.shell == Shell::Posix => self.backtick(),
                '$' if self.shell != Shell::Cmd => self.dollar(),
                '%' if self.shell == Shell::Cmd => self.percent(),
                _ => {
                    self.bump();
                    self.lit.push(c);
                }
            }
        }
    }

    /// cmd's `%NAME%`.
    fn percent(&mut self) {
        self.begin();
        self.bump();
        let rest = &self.s[self.i..];
        let end = rest.find(|c: char| !(c.is_alphanumeric() || "_()".contains(c)));
        match end {
            Some(end) if end > 0 && rest[end..].starts_with('%') => {
                self.i += end + 1;
                self.var(&rest[..end], "");
            }
            _ => self.lit.push('%'),
        }
    }

    fn heredoc(&mut self) {
        let strip = self.next_is("<<-");
        self.op(Tok::Here { body: String::new(), literal: false }, if strip { 3 } else { 2 });
        let at = self.toks.len() - 1;
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
        let rest = &self.s[self.i..];
        let end = rest.find(|c: char| c.is_whitespace() || ";|&<>()".contains(c)).unwrap_or(rest.len());
        let raw = &rest[..end];
        self.i += end;
        if let Tok::Here { literal, .. } = &mut self.toks[at].tok {
            *literal = raw.contains(['\'', '"', '\\']);
        }
        self.heres.push((at, raw.replace(['\'', '"', '\\'], ""), strip));
    }

    fn heredoc_bodies(&mut self) {
        for (at, mark, strip) in std::mem::take(&mut self.heres) {
            let mut body = String::new();
            while self.i < self.s.len() {
                let line = self.s[self.i..].split('\n').next().unwrap_or("");
                self.i = (self.i + line.len() + 1).min(self.s.len());
                let line = line.trim_end_matches('\r');
                if (if strip { line.trim_start_matches('\t') } else { line }) == mark {
                    break;
                }
                body.push_str(line);
                body.push('\n');
            }
            if let Tok::Here { body: slot, .. } = &mut self.toks[at].tok {
                *slot = body;
            }
        }
    }

    /// PowerShell's `@'...'@` and `@"..."@`.
    fn here_string(&mut self) {
        self.begin();
        self.word.quoted = true;
        let close = if self.next_is("@'") { "\n'@" } else { "\n\"@" };
        let from = self.i + 2;
        let end = self.s[from..].find(close).map(|at| from + at);
        self.unbalanced |= end.is_none();
        self.lit.push_str(self.s[from..end.unwrap_or(self.s.len())].trim_start_matches(['\r', '\n']));
        self.i = end.map_or(self.s.len(), |e| e + close.len());
    }

    fn skip_line(&mut self) {
        self.i = self.s[self.i..].find('\n').map_or(self.s.len(), |at| self.i + at);
    }

    /// Is this `(` the set of a cmd `for`?
    fn for_set(&self) -> bool {
        let mut words = self.toks.iter().rev().map_while(|t| match &t.tok {
            Tok::Word(w) => Some(w.plain().unwrap_or("")),
            _ => None,
        });
        words.next().is_some_and(|w| w.eq_ignore_ascii_case("in"))
            && words.any(|w| w.trim_start_matches('@').eq_ignore_ascii_case("for"))
    }

    fn redirect(&mut self, c: char) {
        let posix = self.shell == Shell::Posix;
        // `2>`: the digit is not an argument.
        if self.start.is_some() && self.word.parts.is_empty() && self.lit.bytes().all(|b| b.is_ascii_digit()) {
            self.start = None;
            self.lit.clear();
        }
        let after = self.s[self.i + 1..].chars().next();
        if posix && self.next_is("<<<") {
            self.op(Tok::Redir(Redir::Text), 3);
        } else if posix && self.next_is("<<") {
            self.heredoc();
        } else if c == '<' && after == Some('>') {
            self.op(Tok::Redir(Redir::Out), 2);
        } else if c == '<' {
            self.op(Tok::Redir(Redir::In), 1);
        } else if after == Some('&') {
            let dup = self.s[self.i + 2..].chars().next().is_some_and(|c| c.is_ascii_digit() || c == '-');
            if dup {
                self.end_word();
                self.i += 2;
                while self.peek().is_some_and(|c| c.is_ascii_digit() || c == '-') {
                    self.bump();
                }
            } else {
                self.op(Tok::Redir(Redir::Out), 2);
            }
        } else {
            let len = if self.next_is(">>") || self.next_is(">|") { 2 } else { 1 };
            self.op(Tok::Redir(Redir::Out), len);
        }
    }

    fn tokens(&mut self) {
        let posix = self.shell == Shell::Posix;
        let cmd = self.shell == Shell::Cmd;
        let ps = self.shell == Shell::PowerShell;
        while let Some(c) = self.peek() {
            let fresh = self.start.is_none();
            match c {
                ' ' | '\t' | '\r' => {
                    self.end_word();
                    self.bump();
                }
                ',' if ps => {
                    self.end_word();
                    self.bump();
                }
                '\n' => {
                    self.op(Tok::Semi, 1);
                    self.heredoc_bodies();
                }
                '&' | '|' | '(' | ')' | '<' | '>' if self.testing => self.take(),
                '#' if fresh && !cmd => self.skip_line(),
                '<' if ps && self.next_is("<#") => {
                    self.i = self.s[self.i..].find("#>").map_or(self.s.len(), |at| self.i + at + 2);
                }
                ';' if !cmd => self.op(Tok::Semi, 1),
                '{' | '}' if ps => self.op(Tok::Semi, 1),
                '&' if self.next_is("&&") => self.op(Tok::Semi, 2),
                '&' if posix && self.next_is("&>") => {
                    let len = if self.next_is("&>>") { 3 } else { 2 };
                    self.op(Tok::Redir(Redir::Out), len);
                }
                // PowerShell's call operator.
                '&' if ps => {
                    self.take();
                    self.end_word();
                }
                '&' => self.op(Tok::Semi, 1),
                '|' if self.next_is("||") => self.op(Tok::Semi, 2),
                '|' => {
                    let len = if self.next_is("|&") { 2 } else { 1 };
                    self.op(Tok::Pipe, len);
                }
                '<' | '>' if posix && self.s[self.i + 1..].starts_with('(') => self.group(2, c == '<'),
                '<' | '>' => self.redirect(c),
                '(' if ps => self.group(1, false),
                '@' if ps && self.next_is("@(") => self.group(2, false),
                '@' if ps && self.next_is("@{") => {
                    let body = self.inside(2, b'{', b'}').to_string();
                    self.part(Part::Table(body));
                }
                '@' if ps && (self.next_is("@'") || self.next_is("@\"")) => self.here_string(),
                '(' if posix && fresh && self.next_is("((") => {
                    let _ = self.inside(1, b'(', b')');
                    self.start = None;
                }
                '(' if cmd && self.for_set() => {
                    let set = self.inside(1, b'(', b')').to_string();
                    self.part(Part::List(set));
                }
                '(' => self.op(Tok::Open, 1),
                ')' => self.op(Tok::Close, 1),
                '\'' if !cmd => self.single_quoted(),
                '"' => {
                    self.begin();
                    self.word.quoted = true;
                    self.bump();
                    self.interpolated(Some('"'));
                }
                '\\' if posix => {
                    let at = self.i;
                    self.bump();
                    if let Some(c) = self.bump()
                        && c != '\n'
                    {
                        self.start.get_or_insert(at);
                        self.word.quoted = true;
                        self.lit.push(c);
                    }
                }
                '^' | '`' if c == '^' && cmd || c == '`' && ps => {
                    self.bump();
                    if let Some(c) = self.bump()
                        && !matches!(c, '\r' | '\n')
                    {
                        self.begin();
                        self.lit.push(c);
                    }
                }
                '`' if posix => self.backtick(),
                '$' if posix && self.next_is("$'") => self.ansi_quoted(),
                // `$".."` is a plain double-quoted string.
                '$' if posix && self.next_is("$\"") => {
                    self.begin();
                    self.bump();
                }
                '$' if !cmd => self.dollar(),
                '%' if cmd => self.percent(),
                _ => self.take(),
            }
        }
        self.end_word();
        self.heredoc_bodies();
    }
}

/// The escape after a `\`: the character and how many bytes it took.
pub(super) fn escape(rest: &str) -> Option<(char, usize)> {
    let first = rest.chars().next()?;
    let digits = |from: usize, max: usize, radix: u32| {
        let text = rest.get(from..).unwrap_or("");
        let len = text.bytes().take(max).take_while(|b| (*b as char).is_digit(radix)).count();
        let value = u32::from_str_radix(&text[..len], radix).ok().and_then(char::from_u32);
        value.map(|c| (c, from + len))
    };
    match first {
        'n' => Some(('\n', 1)),
        't' => Some(('\t', 1)),
        'r' => Some(('\r', 1)),
        'a' => Some(('\x07', 1)),
        'b' => Some(('\x08', 1)),
        'e' | 'E' => Some(('\x1b', 1)),
        'f' => Some(('\x0c', 1)),
        'v' => Some(('\x0b', 1)),
        '\\' | '\'' | '"' => Some((first, 1)),
        'x' => digits(1, 2, 16),
        'u' => digits(1, 4, 16),
        'U' => digits(1, 8, 16),
        '0'..='7' => digits(0, 3, 8),
        _ => None,
    }
}
