//! Simple path expressions in Python, JavaScript, Ruby and PHP: literals, joins, the home folder,
//! environment variables and names assigned once. Anything else is unknown.

use std::cell::Cell;
use std::collections::HashMap;

const MAX_LEN: usize = 4096;

pub(super) struct Values<'a> {
    home: &'a str,
    env: &'a dyn Fn(&str) -> Option<String>,
    /// `None`: assigned more than once.
    names: HashMap<&'a str, Option<&'a str>>,
    steps: Cell<usize>,
}

fn name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// `text` cut at each `sep` that is outside quotes and brackets.
pub(super) fn split(text: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut from = 0;
    for (at, c) in text.char_indices() {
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
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if c == sep && depth == 0 => {
                parts.push(text[from..at].trim());
                from = at + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(text[from..].trim());
    parts
}

/// The expression a method is called on, given the text before its `.`.
pub(super) fn receiver(before: &str) -> &str {
    let mut start = before.len();
    let mut depth = 0usize;
    let mut chars = before.char_indices().rev().take(512);
    while let Some((at, c)) = chars.next() {
        match c {
            '\'' | '"' => {
                for (_, inner) in chars.by_ref() {
                    if inner == c {
                        break;
                    }
                }
                if depth == 0 {
                    break;
                }
            }
            ')' | ']' => depth += 1,
            '(' | '[' if depth > 0 => depth -= 1,
            _ if depth > 0 || name_char(c) || c == '.' => {}
            _ => break,
        }
        start = at;
    }
    &before[start..]
}

impl<'a> Values<'a> {
    pub(super) fn new(code: &'a str, home: &'a str, env: &'a dyn Fn(&str) -> Option<String>) -> Values<'a> {
        let mut names: HashMap<&str, Option<&str>> = HashMap::new();
        for line in code.split(['\n', ';']) {
            let line = line.trim();
            let line = ["const ", "let ", "var "].iter().find_map(|k| line.strip_prefix(k)).unwrap_or(line);
            let Some((name, value)) = line.split_once('=') else { continue };
            let name = name.trim();
            if name.is_empty() || !name.chars().all(name_char) || value.starts_with('=') {
                continue;
            }
            names.entry(name).and_modify(|v| *v = None).or_insert(Some(value.trim()));
        }
        Values { home, env, names, steps: Cell::new(2000) }
    }

    pub(super) fn value(&self, expression: &str) -> Option<String> {
        self.eval(expression, 0)
    }

    fn eval(&self, expression: &str, depth: usize) -> Option<String> {
        let mut e = expression.trim();
        self.steps.set(self.steps.get().checked_sub(1)?);
        if depth > 8 || e.is_empty() || e.len() > MAX_LEN {
            return None;
        }
        for tail in [".expanduser()", ".resolve()", ".absolute()", ".strip()", "!"] {
            e = e.strip_suffix(tail).unwrap_or(e);
        }
        for (sep, glue) in [('+', ""), ('/', "/")] {
            let parts = split(e, sep);
            if parts.len() > 1 {
                return self.joined(&parts, glue, depth);
            }
        }
        if let Some(inner) = e.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
            return self.eval(inner, depth + 1);
        }
        if let Some(text) = self.literal(e, depth) {
            return text;
        }
        const HOMES: &[&str] = &[
            "Path.home()",
            "pathlib.Path.home()",
            "os.homedir()",
            "homedir()",
            "require('os').homedir()",
            "require(\"os\").homedir()",
            "require('node:os').homedir()",
            "Dir.home",
            "Dir.home()",
        ];
        if HOMES.contains(&e) {
            return Some(self.home.to_string());
        }
        if e == "sys.executable" {
            return Some("python".to_string());
        }
        let keyed = ["os.environ[", "os.environ.get(", "os.getenv(", "process.env[", "ENV[", "ENV.fetch(", "getenv("];
        if let Some(rest) = keyed.iter().find_map(|p| e.strip_prefix(p)) {
            let first = split(rest.strip_suffix([']', ')'])?, ',')[0];
            return self.variable(&self.eval(first, depth + 1)?);
        }
        if let Some(name) = e.strip_prefix("process.env.") {
            return self.variable(name);
        }
        const CALLS: &[&str] = &[
            "os.path.join(",
            "path.join(",
            "require('path').join(",
            "File.join(",
            "os.path.expanduser(",
            "os.path.abspath(",
            "os.path.realpath(",
            "path.resolve(",
            "File.expand_path(",
            "Path(",
            "pathlib.Path(",
            "str(",
        ];
        if let Some(rest) = CALLS.iter().find_map(|p| e.strip_prefix(p)) {
            return self.joined(&split(rest.strip_suffix(')')?, ','), "/", depth);
        }
        self.eval((*self.names.get(e)?)?, depth + 1)
    }

    fn joined(&self, parts: &[&str], glue: &str, depth: usize) -> Option<String> {
        let mut out = String::new();
        for (n, part) in parts.iter().enumerate() {
            let value = self.eval(part, depth + 1)?;
            // A later part that starts at the root replaces what came before.
            if n > 0 && !glue.is_empty() && value.starts_with(['/', '~']) {
                out.clear();
            } else if n > 0 {
                out.push_str(glue);
            }
            out.push_str(&value);
            if out.len() > MAX_LEN {
                return None;
            }
        }
        Some(out)
    }

    fn variable(&self, name: &str) -> Option<String> {
        match name {
            "HOME" | "USERPROFILE" => Some(self.home.to_string()),
            _ => (self.env)(name),
        }
    }

    /// `Some(value)` when `e` is one quoted string; the value is `None` when a filled-in part of
    /// it is unknown.
    fn literal(&self, e: &str, depth: usize) -> Option<Option<String>> {
        let prefix = e.find(['\'', '"', '`']).filter(|at| *at <= 2)?;
        if !e[..prefix].chars().all(|c| "rbfRBF".contains(c)) {
            return None;
        }
        let quote = &e[prefix..prefix + 1];
        let body = e[prefix + 1..].strip_suffix(quote)?;
        if body.contains(quote) {
            return None;
        }
        let open = if quote == "`" {
            "${"
        } else if e[..prefix].contains(['f', 'F']) {
            "{"
        } else if quote == "\"" {
            "#{"
        } else {
            return Some(Some(body.to_string()));
        };
        let mut out = String::new();
        let mut rest = body;
        while let Some(at) = rest.find(open) {
            out.push_str(&rest[..at]);
            let after = &rest[at + open.len()..];
            let Some(end) = after.find('}') else { return Some(None) };
            let Some(value) = self.eval(&after[..end], depth + 1) else { return Some(None) };
            out.push_str(&value);
            if out.len() > MAX_LEN {
                return Some(None);
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Some(Some(out))
    }
}
