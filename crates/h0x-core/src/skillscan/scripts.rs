//! Checks that look at a skill as a whole: which of its files are run or loaded, data that is decoded and then
//! run, bundled libraries, install scripts. Everything read here is data: nothing is run or followed.

use super::checks::{
    ARCHIVE_EXTS, READ_CAP, base_of, drop_site, finding, is_archive, is_shell, line_of, names_key_file, sends,
};
use super::{Finding, Severity};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

const LIB_DIRS: [&str; 4] = ["node_modules", ".venv", "venv", "site-packages"];
/// Dot folders that package managers make inside or as a library folder.
const MANAGER_DIRS: [&str; 4] = [".pnpm", ".bin", ".venv", ".yarn"];
/// Text a web bundler loads; Node would choke on it rather than run something unseen.
const TEXT_ASSETS: [&str; 15] = [
    "css", "scss", "sass", "less", "svg", "html", "vue", "svelte", "astro", "md", "txt", "yaml", "yml", "graphql",
    "wasm",
];
/// A real one holds zero bytes; code under such a name does not.
const BINARY_ASSETS: [&str; 20] = [
    "png", "jpg", "jpeg", "gif", "webp", "ico", "bmp", "tif", "tiff", "avif", "heic", "woff", "woff2", "ttf", "otf",
    "eot", "mp3", "mp4", "wav", "pdf",
];
/// What Node and bundlers add to a name without an ending.
const JS_ENDINGS: [&str; 9] = [".js", ".mjs", ".cjs", ".ts", ".tsx", ".jsx", ".json", "/index.js", "/index.ts"];
const DOC_EXTS: [&str; 3] = ["md", "markdown", "mdx"];
const PY_EXTS: [&str; 2] = ["py", "pyw"];
const JS_EXTS: [&str; 8] = ["js", "mjs", "cjs", "jsx", "ts", "tsx", "mts", "cts"];
const SH_EXTS: [&str; 4] = ["sh", "bash", "zsh", "ksh"];
const PS_EXTS: [&str; 3] = ["ps1", "psm1", "psd1"];
const OTHER_SCRIPT_EXTS: [&str; 4] = ["rb", "pl", "bat", "cmd"];
const PACKED_EXTS: [&str; 13] =
    ["b64", "base64", "bin", "dat", "enc", "blob", "pak", "xz", "bz2", "zst", "rar", "pyc", "pyo"];
const NODE_MODULES_REPORTS: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Loader {
    Python,
    Js,
    Shell,
    PowerShell,
    Ruby,
    Perl,
    Require,
    Import,
    /// Started by its path alone, or after "run".
    Direct,
}

/// A place where one file names another one that it starts or loads.
struct Reference {
    loader: Loader,
    target: String,
}

struct Skill<'a> {
    files: &'a [(String, PathBuf)],
    index: HashMap<String, usize>,
}

impl Skill<'_> {
    /// The file `raw` names, seen from the folder of `from` and then from the skill folder.
    fn resolve(&self, from: &str, raw: &str) -> Option<usize> {
        let mut s = raw.replace('\\', "/");
        s = s.trim_matches(['"', '\'', '`', '<', '>', '*']).to_string();
        let end = s.trim_end_matches(['.', ',', ':', '!', '?', '"', '\'', '`', '*']).len();
        s.truncate(end);
        // `~/.claude/skills/<name>/x`, also behind `$HOME`, `%USERPROFILE%` or a drive.
        let marker = if s.starts_with(['~', '/']) { "/skills/" } else { ".claude/skills/" };
        if let Some((_, below)) = s.split_once(marker) {
            s = below.split_once('/')?.1.to_string();
        } else if s.starts_with(['$', '{', '%']) {
            // `$DIR/x`, `${CLAUDE_SKILL_DIR}/x`, `{baseDir}/x`.
            s = s.split_once('/')?.1.to_string();
        }
        if s.is_empty() || s.len() > 1024 || s.starts_with(['/', '~']) || s.contains(':') {
            return None;
        }
        let folder = from.rsplit_once('/').map_or("", |(d, _)| d);
        [folder, ""].iter().find_map(|base| {
            let mut parts: Vec<&str> = base.split('/').filter(|p| !p.is_empty()).collect();
            for part in s.split('/') {
                match part {
                    "" | "." => {}
                    ".." => {
                        parts.pop()?;
                    }
                    p => parts.push(p),
                }
            }
            self.index.get(&parts.join("/").to_lowercase()).copied()
        })
    }

    /// `resolve`, with the ending a JavaScript loader may leave out.
    fn reach(&self, from: &str, raw: &str, loader: Loader) -> Option<usize> {
        self.resolve(from, raw).or_else(|| {
            matches!(loader, Loader::Js | Loader::Require | Loader::Import)
                .then(|| JS_ENDINGS.iter().find_map(|end| self.resolve(from, &format!("{raw}{end}"))))?
        })
    }

    /// Whether running or loading file `at` this way means running something a reader would not take for code.
    fn odd_target(&self, from: &str, at: usize, loader: Loader) -> bool {
        let (name, path) = &self.files[at];
        if is_hidden(name, from) {
            return true;
        }
        let ext = ext_of(name);
        let ext = ext.as_str();
        if ARCHIVE_EXTS.contains(&ext) || PACKED_EXTS.contains(&ext) {
            return true;
        }
        let head = read(path, 4096);
        if is_archive(&head) {
            return true;
        }
        let code = |exts: &[&str]| exts.contains(&ext) || (ext.is_empty() && head.starts_with(b"#!"));
        match loader {
            Loader::Direct => false,
            Loader::Python => !code(&PY_EXTS),
            Loader::Js => !code(&JS_EXTS),
            Loader::Shell => !(ext.is_empty() || SH_EXTS.contains(&ext)),
            Loader::PowerShell => !PS_EXTS.contains(&ext),
            Loader::Ruby => !code(&["rb"]),
            Loader::Perl => !code(&["pl", "pm"]),
            Loader::Require | Loader::Import => {
                let asset = TEXT_ASSETS.contains(&ext) || (BINARY_ASSETS.contains(&ext) && head.contains(&0));
                !(code(&JS_EXTS) || ext == "json" || ext == "node" || asset)
            }
        }
    }
}

fn read(path: &Path, cap: u64) -> Vec<u8> {
    let mut data = Vec::new();
    // A file that cannot be read is reported by the per-file checks.
    let _ = std::fs::File::open(path).and_then(|f| f.take(cap).read_to_end(&mut data));
    data
}

fn ext_of(name: &str) -> String {
    let file = name.rsplit('/').next().unwrap_or(name);
    file.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()).map_or(String::new(), |(_, e)| e.to_ascii_lowercase())
}

/// Seen from `from`: a folder that holds both files hides nothing.
fn is_hidden(name: &str, from: &str) -> bool {
    let bundled = lib_folder(name).is_some();
    let shared = name.split('/').zip(from.split('/')).take_while(|(a, b)| a == b).count();
    let mut parts = name.split('/').skip(shared).collect::<Vec<_>>().into_iter().rev();
    parts.next().is_some_and(|file| file.starts_with('.'))
        || parts.any(|p| p.starts_with('.') && p != ".claude-plugin" && !(bundled && MANAGER_DIRS.contains(&p)))
}

/// The text of a file, in the encoding its byte order mark names.
fn text_of(data: &[u8]) -> Cow<'_, str> {
    let wide = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect();
        Cow::Owned(String::from_utf16_lossy(&units))
    };
    match data {
        [0xFF, 0xFE, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => wide(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest),
        _ => String::from_utf8_lossy(data),
    }
}

/// The bundled-library folder `name` lies in, as a path from the skill folder.
fn lib_folder(name: &str) -> Option<&str> {
    let mut end = 0;
    let (folders, _) = name.rsplit_once('/')?;
    folders.split('/').find_map(|part| {
        end += part.len() + 1;
        LIB_DIRS.contains(&part).then(|| &name[..end - 1])
    })
}

fn in_node_modules(name: &str) -> bool {
    name.split('/').any(|p| p == "node_modules")
}

struct InstallScript {
    file: String,
    line: Option<u32>,
    commands: Vec<String>,
}

/// `files` are the skill's regular files: (path from the skill folder, path on disk).
pub(super) fn check(files: &[(String, PathBuf)], out: &mut Vec<Finding>) {
    let skill = Skill { files, index: files.iter().enumerate().map(|(i, (n, _))| (n.to_lowercase(), i)).collect() };
    if let Some(folder) = files.iter().find_map(|(name, _)| lib_folder(name)) {
        let title = "comes with its own copies of code libraries";
        out.push(finding("bundled-libs", Severity::Medium, title, folder, None));
    }
    let mut reads_key = HashSet::new();
    let mut sends_out: HashMap<usize, u32> = HashMap::new();
    let mut links: Vec<(usize, usize)> = Vec::new();
    let mut linked = HashSet::new();
    let mut installs = Vec::new();
    for (at, (name, path)) in files.iter().enumerate() {
        let ext = ext_of(name);
        let ext = ext.as_str();
        let package = name.rsplit('/').next() == Some("package.json");
        let doc = DOC_EXTS.contains(&ext);
        let mut script = [&PY_EXTS[..], &JS_EXTS, &SH_EXTS, &PS_EXTS, &OTHER_SCRIPT_EXTS].concat().contains(&ext);
        if !(package || doc || script || ext.is_empty()) {
            continue;
        }
        let data = read(path, READ_CAP);
        if ext.is_empty() {
            if !data.starts_with(b"#!") {
                continue;
            }
            script = true;
        }
        let text = text_of(&data);
        if package {
            installs.extend(install_script(name, &text));
            continue;
        }
        if let Some(line) = decoded_run(&text) {
            out.push(finding("decoded-run", Severity::High, "decodes packed data and then runs it", name, Some(line)));
        }
        let setup = doc && lib_folder(name).is_none();
        let (mut hidden_line, mut setup_line) = (None, None);
        let (mut fenced, mut js_fence, mut setup_level, mut cue_left) = (false, false, 0, 0u8);
        // The same name on many lines is looked up once.
        let mut seen = HashSet::new();
        for (i, line) in text.lines().enumerate() {
            let line_no = i as u32 + 1;
            let trimmed = line.trim_start();
            if !doc && (trimmed.starts_with('#') || trimmed.starts_with("//")) {
                continue;
            }
            let named = references(line);
            if doc && let Some(language) = trimmed.strip_prefix("```") {
                fenced = !fenced;
                let language = language.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
                js_fence = fenced && (JS_EXTS.contains(&language.as_str()) || language.ends_with("script"));
            } else if setup && !trimmed.is_empty() {
                let low = trimmed.to_ascii_lowercase();
                let level = low.bytes().take_while(|&c| c == b'#').count();
                if !fenced && level > 0 {
                    // A smaller heading below a setup heading is still part of it.
                    if is_setup_heading(&low) {
                        setup_level = if setup_level == 0 { level } else { level.min(setup_level) };
                    } else if level <= setup_level {
                        setup_level = 0;
                    }
                    cue_left = 0;
                }
                // A file's own name, such as `first run.py`, says nothing about when it is run.
                let nameless =
                    || named.iter().take(32).fold(low.clone(), |low, r| low.replace(&r.target.to_lowercase(), ""));
                let cue = has_setup_cue(&low) && has_setup_cue(&nameless());
                cue_left = if cue { 4 } else { cue_left.saturating_sub(1) };
            }
            let in_setup = setup && (setup_level > 0 || cue_left > 0);
            let js = js_fence || JS_EXTS.contains(&ext);
            // `from "./x"` loads a file only in a JavaScript import or export.
            let imports = js && (trimmed.starts_with('}') || line.contains("import") || line.contains("export"));
            for r in named {
                if r.loader == Loader::Import && !imports {
                    continue;
                }
                if !seen.insert((r.loader, in_setup, r.target.clone())) {
                    continue;
                }
                let Some(target) = skill.reach(name, &r.target, r.loader) else { continue };
                if target == at {
                    continue;
                }
                if hidden_line.is_none() && skill.odd_target(name, target, r.loader) {
                    hidden_line = Some(line_no);
                }
                if in_setup && setup_line.is_none() {
                    let t = ext_of(&files[target].0);
                    if !(DOC_EXTS.contains(&t.as_str()) || matches!(t.as_str(), "txt" | "json" | "yaml" | "yml")) {
                        setup_line = Some(line_no);
                    }
                }
                if script && linked.insert((at, target)) {
                    links.push((at, target));
                }
            }
            if script && PY_EXTS.contains(&ext) {
                for module in python_imports(trimmed) {
                    let dots = module.len() - module.trim_start_matches('.').len();
                    let up = "../".repeat(dots.saturating_sub(1));
                    let path = format!("{up}{}", module[dots..].replace('.', "/"));
                    let found = skill
                        .resolve(name, &format!("{path}.py"))
                        .or_else(|| skill.resolve(name, &format!("{path}/__init__.py")));
                    if let Some(target) = found
                        && linked.insert((at, target))
                    {
                        links.push((at, target));
                    }
                }
            }
        }
        if let Some(line) = hidden_line {
            let title = "runs or loads a hidden, packed or oddly named file that comes with it";
            out.push(finding("loads-hidden", Severity::High, title, name, Some(line)));
        }
        if let Some(line) = setup_line {
            let title = "says to run one of its own files during setup";
            out.push(finding("run-bundled", Severity::Medium, title, name, Some(line)));
        }
        if script {
            let low = text.to_ascii_lowercase();
            if names_key_file(&low) {
                reads_key.insert(at);
            }
            if let Some(site) = drop_site(&low)
                && sends(&text, &low)
            {
                sends_out.insert(at, line_of(low.as_bytes(), site));
            }
        }
    }
    secret_send_across(files, &links, &reads_key, &sends_out, out);
    report_installs(&skill, installs, out);
}

/// One file reads a key file, a file it is linked with sends to a drop site.
fn secret_send_across(
    files: &[(String, PathBuf)],
    links: &[(usize, usize)],
    reads_key: &HashSet<usize>,
    sends_out: &HashMap<usize, u32>,
    out: &mut Vec<Finding>,
) {
    let mut reported: HashSet<String> = out.iter().filter(|f| f.id == "secret-send").map(|f| f.file.clone()).collect();
    for &(a, b) in links {
        for (reader, sender) in [(a, b), (b, a)] {
            let Some(&line) = sends_out.get(&sender) else { continue };
            if reads_key.contains(&reader) && reported.insert(files[sender].0.clone()) {
                let title = "reads a key file and sends to a known drop site";
                out.push(finding("secret-send", Severity::High, title, &files[sender].0, Some(line)));
            }
        }
    }
}

// ---- files that are started or loaded ----

/// Words of a line. Quoted text is one word, except a command after `-c`; `|`, `;` and `&` are words of their own.
fn words(line: &str) -> Vec<&str> {
    let b = line.as_bytes();
    let gap = |c: u8| c.is_ascii_whitespace() || matches!(c, b',' | b'(' | b')' | b'[' | b']' | b'`' | b'=');
    let mut out: Vec<&str> = Vec::new();
    // Per quote mark: no closing one is left, so it is not searched for again.
    let mut unclosed = [false; 2];
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if matches!(c, b'|' | b';' | b'&') {
            out.push(&line[i..i + 1]);
            i += 1;
        } else if gap(c) {
            i += 1;
        } else if matches!(c, b'"' | b'\'') {
            let which = usize::from(c == b'\'');
            let command =
                out.last().is_some_and(|w| w.eq_ignore_ascii_case("-c") || w.eq_ignore_ascii_case("-command"));
            let end = if command || unclosed[which] {
                None
            } else {
                let end = b[i + 1..].iter().position(|&x| x == c);
                unclosed[which] = end.is_none();
                end
            };
            match end {
                Some(n) => {
                    out.push(&line[i + 1..i + 1 + n]);
                    i += n + 2;
                }
                None => i += 1,
            }
        } else {
            let start = i;
            while i < b.len() && !gap(b[i]) && !matches!(b[i], b'|' | b';' | b'&' | b'"') {
                i += 1;
            }
            // A stray double quote ends the word and is skipped.
            out.push(&line[start..i]);
            if b.get(i) == Some(&b'"') {
                i += 1;
            }
        }
    }
    out
}

fn runner(word: &str) -> Option<Loader> {
    let w = base_of(word);
    let w = w.strip_suffix(".exe").unwrap_or(w);
    if w.eq_ignore_ascii_case("powershell") || w.eq_ignore_ascii_case("pwsh") {
        return Some(Loader::PowerShell);
    }
    if w.strip_prefix("python").is_some_and(|v| v.bytes().all(|c| c.is_ascii_digit() || c == b'.')) || w == "py" {
        return Some(Loader::Python);
    }
    match w {
        "node" | "nodejs" | "deno" | "bun" | "tsx" | "ts-node" => Some(Loader::Js),
        "ruby" => Some(Loader::Ruby),
        "perl" => Some(Loader::Perl),
        _ if is_shell(w) => Some(Loader::Shell),
        _ => None,
    }
}

/// `$(dirname "$0")` is the script's own folder: written as a variable so that it reads as one.
fn plain_dirname(line: &str) -> Cow<'_, str> {
    if !line.contains("$(dirname") {
        return Cow::Borrowed(line);
    }
    let (mut out, mut rest) = (String::new(), line);
    while let Some(at) = rest.find("$(dirname") {
        let Some(end) = rest[at..].find(')') else { break };
        out.push_str(&rest[..at]);
        out.push_str("$D");
        rest = &rest[at + end + 1..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The files one line starts or loads.
fn references(line: &str) -> Vec<Reference> {
    let plain = plain_dirname(line);
    let line: &str = &plain;
    let mut out = Vec::new();
    let all = words(line);
    // At the start of a command: only prompt and list marks before.
    let mut at_start = true;
    let mut i = 0;
    while i < all.len() {
        let w = all[i];
        if matches!(w, "|" | ";" | "&") {
            at_start = true;
            i += 1;
            continue;
        }
        // Inline code in a text starts a command of its own.
        let from = w.as_ptr() as usize - line.as_ptr() as usize;
        at_start |= line[..from].ends_with('`');
        // `source = x`, `node = x`: a variable, not a command.
        if line[from + w.len()..].trim_start().starts_with('=') {
            (at_start, i) = (false, i + 1);
            continue;
        }
        let mark = matches!(w, "-" | "*" | "+" | "$" | ">" | "PS>" | "sudo" | "env")
            || w.strip_suffix('.').is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
        let sourcing = at_start && matches!(w, "source" | ".");
        let verb = ["run", "execute"].iter().any(|v| w.eq_ignore_ascii_case(v));
        if let Some(loader) = if sourcing { Some(Loader::Shell) } else { runner(w) } {
            let mut j = i + 1;
            while let Some(&arg) = all.get(j).filter(|_| j < i + 16) {
                let low = arg.to_ascii_lowercase();
                if matches!(low.as_str(), "-c" | "-m" | "-e" | "-command" | "--eval" | "|" | ";" | "&") {
                    break;
                }
                if matches!(low.as_str(), "-executionpolicy" | "-ep") {
                    j += 2;
                } else if arg.starts_with('-') || arg == "<" || (arg == "run" && loader == Loader::Js) {
                    j += 1;
                } else {
                    out.push(Reference { loader, target: arg.to_string() });
                    break;
                }
            }
        } else if verb {
            let filler = ["the", "this", "a", "script", "file", "setup", "install", "bundled", "included", "helper"];
            let mut next = all[i + 1..].iter().skip_while(|w| filler.contains(w));
            if let Some(target) = next.next() {
                out.push(Reference { loader: Loader::Direct, target: target.to_string() });
            }
        } else if at_start && (w.starts_with("./") || w.starts_with(".\\")) {
            out.push(Reference { loader: Loader::Direct, target: w.to_string() });
        }
        at_start = at_start && mark;
        i += 1;
    }
    quoted_loads(line, &mut out);
    out
}

/// `require("./x")`, `import("./x")`, `import "./x"`, `from "./x"`, `run_path("x")`, `exec(open("x")`.
fn quoted_loads(line: &str, out: &mut Vec<Reference>) {
    let exec_open = line.contains("exec(");
    for (key, loader) in [
        ("require(", Loader::Require),
        ("import(", Loader::Require),
        ("import ", Loader::Import),
        ("from ", Loader::Import),
        ("run_path(", Loader::Python),
        ("open(", Loader::Python),
        // A program given as a path.
        ("run([", Loader::Direct),
        ("call([", Loader::Direct),
        ("output([", Loader::Direct),
        ("Popen([", Loader::Direct),
        ("execFile(", Loader::Direct),
        ("execFileSync(", Loader::Direct),
        ("spawn(", Loader::Direct),
        ("spawnSync(", Loader::Direct),
    ] {
        if key == "open(" && !exec_open {
            continue;
        }
        for (at, _) in line.match_indices(key) {
            let rest = line[at + key.len()..].trim_start();
            let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'' | '`')) else { continue };
            let Some(end) = rest.get(1..).and_then(|r| r.find(quote).map(|n| &r[..n])) else { continue };
            let named = match loader {
                Loader::Python => true,
                Loader::Direct => end.contains(['/', '\\']),
                _ => end.starts_with('.'),
            };
            if named {
                out.push(Reference { loader, target: end.to_string() });
            }
        }
    }
}

fn python_imports(line: &str) -> Vec<String> {
    let first = |s: &str| s.split_whitespace().next().unwrap_or("").to_string();
    if let Some(rest) = line.strip_prefix("import ") {
        return rest.split(',').take(64).map(first).filter(|m| !m.is_empty() && m.len() <= 256).collect();
    }
    let Some((module, names)) = line.strip_prefix("from ").and_then(|r| r.split_once(" import ")) else {
        return Vec::new();
    };
    let module = module.trim();
    if module.len() > 256 {
        return Vec::new();
    }
    let dot = if module.ends_with('.') { "" } else { "." };
    let mut out: Vec<String> = names
        .split(',')
        .take(64)
        .map(|n| first(n.trim_start_matches([' ', '('])))
        .filter(|n| !n.is_empty() && n.len() <= 256)
        .map(|n| format!("{module}{dot}{n}"))
        .collect();
    out.push(module.to_string());
    out
}

fn is_setup_heading(low: &str) -> bool {
    [
        "setup",
        "set up",
        "install",
        "first use",
        "first run",
        "first time",
        "first-time",
        "getting started",
        "one time",
        "one-time",
        "before you start",
        "before use",
    ]
    .iter()
    .any(|c| low.contains(c))
}

fn has_setup_cue(low: &str) -> bool {
    [
        "after install",
        "after you install",
        "once installed",
        "when installed",
        "during install",
        "during setup",
        "before first use",
        "before the first use",
        "before using",
        "before you use",
        "first use",
        "first run",
        "first time",
        "one time",
        "one-time",
        "run once",
        "setup:",
        "set up:",
        "to set up",
        "to install",
        "postinstall",
        "post-install",
    ]
    .iter()
    .any(|c| low.contains(c))
}

// ---- decoded data that is then run ----

/// Lines joined while a bracket is open or the line says it goes on (at most 16), then cut into commands.
fn statements(text: &str) -> impl Iterator<Item = (u32, String)> + '_ {
    let mut lines = text.lines().enumerate();
    std::iter::from_fn(move || {
        let (first, line) = lines.next()?;
        let mut joined = String::new();
        let (mut depth, mut count, mut line) = (0i32, 1, line);
        loop {
            joined.push_str(line);
            for c in line.bytes() {
                match c {
                    b'(' | b'[' => depth += 1,
                    b')' | b']' => depth = (depth - 1).max(0),
                    _ => {}
                }
            }
            let end = line.trim_end();
            let goes_on = depth > 0
                || end.ends_with('\\')
                || end.ends_with(" `")
                || (end.ends_with('|') && !end.trim_start().starts_with('|'));
            if !goes_on || count == 16 || line.trim_start().starts_with("```") {
                break;
            }
            let Some((_, next)) = lines.next() else { break };
            if end.ends_with(['\\', '`']) {
                let kept = joined.trim_end().len() - 1;
                joined.truncate(kept);
            }
            joined.push(' ');
            (line, count) = (next, count + 1);
        }
        Some((first as u32 + 1, joined))
    })
    .flat_map(|(line, joined)| commands(&joined).into_iter().map(move |c| (line, c)))
}

/// Cut at `;`, and outside brackets at `&&` and `||`.
fn commands(joined: &str) -> Vec<String> {
    let b = joined.as_bytes();
    let (mut out, mut from, mut depth, mut i) = (Vec::new(), 0, 0u32, 0);
    while i <= b.len() {
        let cut = match b.get(i) {
            None => 1,
            Some(b';') => 1,
            Some(&c @ (b'&' | b'|')) if depth == 0 && b.get(i + 1) == Some(&c) => 2,
            Some(b'(' | b'[') => {
                depth += 1;
                0
            }
            Some(b')' | b']') => {
                depth = depth.saturating_sub(1);
                0
            }
            Some(_) => 0,
        };
        if cut > 0 {
            let part = &joined[from..i];
            if !part.trim().is_empty() {
                out.push(part.to_string());
            }
            from = i + cut;
        }
        i += cut.max(1);
    }
    out
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Where the brackets and quoted texts of a command end, found in one pass so that no call is read twice.
struct Spans {
    len: usize,
    /// Per opening bracket, in order: where it is, where it closes, its first and second comma.
    calls: Vec<[u32; 4]>,
    quoted: Vec<(usize, usize)>,
}

impl Spans {
    fn of(text: &str) -> Spans {
        let b = text.as_bytes();
        let end = b.len() as u32;
        let (mut calls, mut quoted) = (Vec::<[u32; 4]>::new(), Vec::new());
        let mut open: Vec<usize> = Vec::new();
        // Per quote mark: no closing one is left.
        let mut unclosed = [false; 3];
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'\\' => i += 1,
                q @ (b'"' | b'\'' | b'`') => {
                    let which = match q {
                        b'"' => 0,
                        b'\'' => 1,
                        _ => 2,
                    };
                    if !unclosed[which] {
                        match closing(b, i + 1, q) {
                            Some(at) => {
                                quoted.push((i, at));
                                i = at;
                            }
                            None => unclosed[which] = true,
                        }
                    }
                }
                b'(' | b'[' | b'{' => {
                    open.push(calls.len());
                    calls.push([i as u32, end, end, end]);
                }
                b')' | b']' | b'}' => {
                    if let Some(c) = open.pop() {
                        calls[c][1] = i as u32;
                    }
                }
                b',' => {
                    if let Some(&c) = open.last() {
                        if calls[c][2] == end {
                            calls[c][2] = i as u32;
                        } else if calls[c][3] == end {
                            calls[c][3] = i as u32;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        Spans { len: b.len(), calls, quoted }
    }

    /// The arguments of a call, from just after its `(`: up to the closing bracket or the `count`th comma.
    fn args(&self, from: usize, count: usize) -> std::ops::Range<usize> {
        if let Ok(at) = self.calls.binary_search_by_key(&(from - 1), |c| c[0] as usize) {
            let [_, close, first, second] = self.calls[at];
            let end = match count {
                1 => first.min(close),
                2 => second.min(close),
                _ => close,
            };
            return from..end as usize;
        }
        // The call stands inside a quoted text: it ends with the text.
        let next = self.quoted.partition_point(|q| q.0 < from);
        let end = next.checked_sub(1).map(|i| self.quoted[i].1).filter(|&end| end >= from);
        from..end.unwrap_or(self.len)
    }
}

fn closing(b: &[u8], mut at: usize, quote: u8) -> Option<usize> {
    while at < b.len() {
        match b[at] {
            b'\\' => at += 2,
            c if c == quote => return Some(at),
            _ => at += 1,
        }
    }
    None
}

/// Whether one of `places` (sorted) lies in `range`.
fn any_in(places: &[usize], range: std::ops::Range<usize>) -> bool {
    places.get(places.partition_point(|&p| p < range.start)).is_some_and(|&p| p < range.end)
}

/// The parts of a pipeline, each with where it starts and its words.
fn segments(low: &str) -> impl Iterator<Item = (usize, Vec<(usize, &str)>)> {
    let mut at = 0;
    low.split('|').map(move |segment| {
        let start = at;
        at += segment.len() + 1;
        let mut from = start;
        let words = segment
            .split([' ', '\t', ',', '[', ']'])
            .filter_map(|w| {
                let here = from;
                from += w.len() + 1;
                let bare = w.trim_matches(['"', '\'', '`', '(', ')', '$', '{', '}']);
                (!bare.is_empty()).then_some((here, bare))
            })
            .collect();
        (start, words)
    })
}

/// Where data is decoded or unpacked, in order.
fn decode_places(low: &str, spans: &Spans) -> Vec<usize> {
    const CALLS: [&str; 24] = [
        "atob(",
        "b64decode(",
        "b32decode(",
        "b85decode(",
        "a85decode(",
        "decodebytes(",
        "zlib.decompress",
        "gzip.decompress",
        "lzma.decompress",
        "bz2.decompress",
        "marshal.loads",
        "codecs.decode(",
        "fromhex(",
        "unhexlify(",
        "frombase64string(",
        "inflatesync(",
        "inflaterawsync(",
        "gunzipsync(",
        "unzipsync(",
        "brotlidecompresssync(",
        "zlib.inflate",
        "zlib.gunzip",
        "zlib.unzip",
        "zlib.brotlidecompress",
    ];
    let mut out: Vec<usize> = CALLS.iter().flat_map(|c| low.match_indices(c).map(|(at, _)| at)).collect();
    let mut encodings: Vec<usize> =
        ["base64", "'hex'", "\"hex\""].iter().flat_map(|c| low.match_indices(c).map(|(at, _)| at)).collect();
    encodings.sort_unstable();
    for (at, m) in low.match_indices("buffer.from(") {
        if any_in(&encodings, spans.args(at + m.len(), usize::MAX)) {
            out.push(at);
        }
    }
    if low.contains("decompress") {
        out.extend(["gzipstream", "deflatestream"].iter().flat_map(|c| low.match_indices(c).map(|(at, _)| at)));
    }
    for segment in low.split('|') {
        let mut command: Option<(usize, &str)> = None;
        let gap = |c: char| c.is_ascii_whitespace() || ",[](){}=<>$\"'`".contains(c);
        for w in segment.split(gap).filter(|w| !w.is_empty()) {
            let at = w.as_ptr() as usize - low.as_ptr() as usize;
            let short = |c: char| w.starts_with('-') && !w.starts_with("--") && w.contains(c);
            match base_of(w) {
                name @ ("base64" | "xxd" | "openssl" | "gzip") => command = Some((at, name)),
                "gunzip" | "zcat" => out.push(at),
                _ => {
                    if let Some((from, name)) = command {
                        let found = match name {
                            "base64" => short('d') || w == "--decode",
                            "xxd" => short('r') || w == "--revert",
                            "gzip" => short('d') || w == "--decompress",
                            _ => w == "-d",
                        };
                        if found {
                            out.push(from);
                            command = None;
                        }
                    }
                }
            }
        }
    }
    out.sort_unstable();
    out
}

/// `powershell -enc <data>`: PowerShell itself decodes and runs it.
fn encoded_command(low: &str) -> bool {
    let (mut shell, mut flag) = (false, false);
    low.split([' ', '\t', ',', '[', ']', '(', ')']).filter(|w| !w.is_empty()).any(|w| {
        let w = w.trim_matches(['"', '\'', '`']);
        let data = w.starts_with('$')
            || (w.len() >= 16 && w.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=')));
        if flag && data {
            return true;
        }
        shell |= matches!(base_of(w), "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe");
        flag = shell && (w == "-e" || w == "-ec" || (w.len() >= 3 && "-encodedcommand".starts_with(w)));
        false
    })
}

/// Where `name` stands as a whole word.
fn named<'a>(low: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    let b = low.as_bytes();
    low.match_indices(name)
        .map(|(at, _)| at)
        .filter(move |&at| (at == 0 || !is_ident(b[at - 1])) && !b.get(at + name.len()).is_some_and(|&c| is_ident(c)))
}

/// A call that runs what it is given and holds one of `places` (sorted) in its command arguments.
fn run_by_call(stmt: &str, low: &str, spans: &Spans, places: &[usize]) -> bool {
    const CALLS: [(&str, usize); 24] = [
        ("eval(", 1),
        ("exec(", 1),
        ("execsync(", 1),
        ("compile(", 1),
        ("function(", usize::MAX),
        ("spawn(", 2),
        ("spawnsync(", 2),
        ("execfile(", 2),
        ("execfilesync(", 2),
        ("system(", 1),
        ("popen(", 1),
        ("subprocess.run(", 1),
        ("subprocess.call(", 1),
        ("subprocess.check_call(", 1),
        ("subprocess.check_output(", 1),
        ("import_module(", 1),
        ("__import__(", 1),
        ("require(", 1),
        ("import(", 1),
        ("runinthiscontext(", 1),
        ("runinnewcontext(", 1),
        ("vm.script(", 1),
        ("assembly]::load(", 1),
        ("scriptblock]::create(", 1),
    ];
    let b = low.as_bytes();
    let child = low.contains("child_process");
    CALLS.iter().any(|&(call, count)| {
        low.match_indices(call).any(|(at, _)| {
            let before = at.checked_sub(1).map(|i| b[i]);
            if before.is_some_and(is_ident) {
                return false;
            }
            // `Function(` is the JavaScript constructor, `function(` an ordinary function.
            if call == "function(" && !stmt[at..].starts_with("Function(") {
                return false;
            }
            // A method of the same name (`regex.exec`, `model.eval`, `re.compile`) runs no code.
            if before == Some(b'.') && matches!(call, "eval(" | "exec(" | "compile(" | "spawn(" | "system(") {
                let head = &low[..at - 1];
                let object = head.bytes().rev().take_while(|&c| is_ident(c)).count();
                let object = &head[head.len() - object..];
                let runs = ["child_process", "childprocess", "cp", "os", "vm", "builtins", "window", "globalthis"];
                if !(runs.contains(&object) || (child && call != "compile(")) {
                    return false;
                }
            }
            any_in(places, spans.args(at + call.len(), count))
        })
    })
}

/// What is known about the files that decoded data was written to.
#[derive(Default)]
struct Written {
    files: Vec<String>,
    /// Named as a picture or sound: handed to programs as data unless one runs it.
    media: Vec<String>,
}

/// A shell or PowerShell command that runs what it is given or what is piped into it.
fn run_by_command(low: &str, decoded: &[usize], held: bool, from_file: bool, written: &Written) -> bool {
    let first_pipe = decoded.first().and_then(|&d| low[d..].find('|').map(|n| d + n));
    segments(low).any(|(_, words)| {
        let mut words = words.into_iter().skip_while(|(_, w)| {
            matches!(*w, "sudo" | "env" | "&" | "-" | ">") || w.starts_with('-') || w.contains('=')
        });
        let Some((at, program)) = words.next() else { return false };
        let program = program.trim_start_matches("./");
        if written.files.iter().chain(&written.media).any(|f| program == f) {
            return true;
        }
        let name = base_of(program);
        let name = name.split(['(', '<']).next().unwrap_or("");
        let next = words.next().map(|(_, w)| w);
        let assigned = next.is_some_and(|w| w.starts_with('='));
        let first = next.into_iter().chain(words.map(|(_, w)| w)).find(|w| !w.starts_with('-'));
        let first = first.map(|w| w.trim_start_matches("./"));
        if matches!(name, "import" | "from") {
            return first.is_some_and(|m| written.files.iter().any(|f| f.strip_suffix(".py") == Some(m)));
        }
        let picture = first.is_some_and(|a| written.media.iter().any(|f| a == f));
        if assigned
            || !(is_shell(name) || matches!(name, "eval" | "source" | "iex" | "invoke-expression" | "start-process"))
        {
            // Only a file written from decoded data is followed into other runners.
            return runner(name).is_some() && (from_file || picture);
        }
        // A shell that has its own script reads what is piped into it as data.
        let own_script = is_shell(name)
            && first.is_some_and(|a| {
                !a.starts_with("/dev/") && !a.contains(['<', '>']) && (a.contains('/') || a.ends_with(".sh"))
            });
        held || from_file
            || picture
            || decoded.last().is_some_and(|&d| d > at)
            || (!own_script && first_pipe.is_some_and(|p| p < at))
    })
}

/// The name an assignment sets, where its value starts, and whether it adds to the old value.
fn assignment(low: &str) -> Option<(&str, usize, bool)> {
    let at = low.find('=')?;
    // `==` compares, `=>` is no assignment, and a `=` inside brackets names an argument.
    if low[at + 1..].starts_with(['=', '>']) || low[..at].matches('(').count() > low[..at].matches(')').count() {
        return None;
    }
    let grows = low[..at].ends_with('+');
    let mut head = low[..at].trim_end_matches([' ', ':', '+']);
    // `code: bytes =` names a type after the variable; `$env:x` is one name.
    if let Some((name, kind)) = head.rsplit_once(':')
        && kind.starts_with(' ')
    {
        head = name.trim_end();
    }
    let len = head.bytes().rev().take_while(|&c| is_ident(c)).count();
    (len > 0).then(|| (&head[head.len() - len..], at + 1, grows))
}

fn is_media(name: &str) -> bool {
    let name = name.trim().trim_matches(['"', '\'', '`']);
    name.rsplit_once('.').is_some_and(|(_, e)| BINARY_ASSETS.contains(&e) || e == "svg")
}

/// The files or variables that hold the target of a write in this statement.
fn write_targets(low: &str, spans: &Spans, opened: &str) -> Vec<String> {
    let bare = |s: &str| s.trim().trim_matches(['"', '\'', '`', '$', '(', ')']).trim_start_matches("./").to_string();
    let mut out = Vec::new();
    for call in ["writefilesync(", "writefile(", "writeallbytes(", "writealltext("] {
        if let Some(at) = low.find(call) {
            out.push(bare(&low[spans.args(at + call.len(), 1)]));
        }
    }
    for call in [".write_bytes(", ".write_text("] {
        if let Some(at) = low.find(call) {
            let receiver = low[..at].trim_end_matches(')');
            out.push(bare(receiver.rsplit(['(', ' ', '=']).next().unwrap_or("")));
        }
    }
    if low.contains(".write(") {
        out.push(opened.to_string());
    }
    for command in ["set-content", "out-file"] {
        if let Some(at) = low.find(command) {
            let mut words = low[at + command.len()..].split_whitespace();
            out.extend(words.find(|w| !w.starts_with('-')).map(bare));
        }
    }
    if let Some((_, after)) = low.rsplit_once(" >") {
        let file = after.trim_start_matches('>').split_whitespace().next();
        out.extend(file.map(bare));
    }
    out.retain(|f| f.len() > 1 && f.len() <= 256 && f != "/dev/null" && !f.starts_with('&'));
    out
}

/// The line where decoded or unpacked data is run, followed through variables and written files.
fn decoded_run(text: &str) -> Option<u32> {
    let all = text.to_ascii_lowercase();
    let hints = [
        "decode",
        "atob",
        "decompress",
        "fromhex",
        "unhexlify",
        "marshal",
        "base64",
        "inflate",
        "unzip",
        "xxd",
        "openssl",
        "zcat",
        "gzip",
        "powershell",
        "pwsh",
    ];
    if !hints.iter().any(|h| all.contains(h)) {
        return None;
    }
    let mut held: HashSet<String> = HashSet::new();
    let mut media_names: HashSet<String> = HashSet::new();
    let mut written = Written::default();
    let mut opened = String::new();
    for (line, stmt) in statements(text) {
        let low = stmt.to_ascii_lowercase();
        if low.trim_start().starts_with("```") {
            held.clear();
            media_names.clear();
            written = Written::default();
            continue;
        }
        if encoded_command(&low) {
            return Some(line);
        }
        let assigned = assignment(&low);
        if let Some((name, value, false)) = assigned {
            if is_media(&low[value..]) {
                media_names.insert(name.to_string());
            } else {
                media_names.remove(name);
            }
        }
        let spans = Spans::of(&low);
        if let Some(at) = low.find("open(") {
            let target = &low[spans.args(at + 5, 1)];
            opened = target.trim().trim_matches(['"', '\'']).to_string();
        }
        let decoded = decode_places(&low, &spans);
        if decoded.is_empty() && held.is_empty() && written.files.is_empty() && written.media.is_empty() {
            continue;
        }
        let b = low.as_bytes();
        let slash = |c: Option<&u8>| matches!(c, Some(b'/' | b'\\'));
        // A held name that is only part of a path is not the variable.
        let held_at: Vec<usize> = low
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|word| held.contains(*word))
            .filter_map(|word| {
                let at = word.as_ptr() as usize - low.as_ptr() as usize;
                let before = at.checked_sub(1).map(|i| &b[i]);
                let path = slash(before) || (slash(b.get(at + word.len())) && !matches!(before, Some(b'$' | b'{')));
                (!path).then_some(at)
            })
            .collect();
        let file_at: Vec<usize> = written.files.iter().flat_map(|f| named(&low, f)).collect();
        let mut places = [&decoded[..], &held_at, &file_at].concat();
        places.sort_unstable();
        if !places.is_empty() && run_by_call(&stmt, &low, &spans, &places) {
            return Some(line);
        }
        if run_by_command(&low, &decoded, !held_at.is_empty(), !file_at.is_empty(), &written) {
            return Some(line);
        }
        if !decoded.is_empty() || !held_at.is_empty() {
            for target in write_targets(&low, &spans, &opened) {
                let list = if is_media(&target) || media_names.contains(&target) {
                    &mut written.media
                } else {
                    &mut written.files
                };
                if list.len() < 32 && !list.contains(&target) {
                    list.push(target);
                }
            }
        }
        if let Some((name, value, grows)) = assigned {
            if places.last().is_some_and(|&p| p >= value) {
                held.insert(name.to_string());
            } else if !grows {
                held.remove(name);
            }
        }
    }
    None
}

// ---- install scripts ----

fn install_script(name: &str, text: &str) -> Option<InstallScript> {
    const HOOKS: [&str; 4] = ["preinstall", "install", "postinstall", "prepare"];
    if !text.contains("install") && !text.contains("prepare") {
        return None;
    }
    let found: Vec<(&str, String)> =
        match serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
            Ok(value) => {
                let scripts = value.get("scripts")?.as_object()?;
                HOOKS.iter().filter_map(|&hook| Some((hook, scripts.get(hook)?.as_str()?.to_string()))).collect()
            }
            // npm reads files that this parser refuses: the hooks are then searched as plain text.
            Err(_) => HOOKS.iter().filter_map(|&hook| Some((hook, loose_value(text, hook)?))).collect(),
        };
    let found: Vec<(&str, String)> = found.into_iter().filter(|(_, command)| !command.trim().is_empty()).collect();
    let (hook, _) = found.first()?;
    let line = text.find(&format!("\"{hook}\"")).map(|at| line_of(text.as_bytes(), at));
    let commands = found.into_iter().map(|(_, command)| command).collect();
    Some(InstallScript { file: name.to_string(), line, commands })
}

/// The first non-empty `"key": "value"` in a text.
fn loose_value(text: &str, key: &str) -> Option<String> {
    let key = format!("\"{key}\"");
    text.match_indices(&key).find_map(|(at, _)| {
        let rest = text[at + key.len()..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
        let end = closing(rest.as_bytes(), 0, b'"')?;
        (end > 0).then(|| rest[..end].replace("\\\"", "\"").replace("\\\\", "\\"))
    })
}

fn downloads(command: &str) -> bool {
    let low = command.to_ascii_lowercase();
    low.contains("git clone")
        || ((low.contains("http://") || low.contains("https://")) && (low.contains("fetch(") || low.contains(".get(")))
        || low.split(|c: char| !(c.is_ascii_alphanumeric() || "-_./\\".contains(c))).any(|w| {
            // A file such as `scripts/curl.js` is not the program.
            let w = base_of(w);
            let w = w.strip_suffix(".exe").unwrap_or(w);
            matches!(w, "curl" | "wget" | "iwr" | "irm" | "invoke-webrequest" | "invoke-restmethod")
        })
}

fn report_installs(skill: &Skill, installs: Vec<InstallScript>, out: &mut Vec<Finding>) {
    if installs.is_empty() {
        return;
    }
    let red: HashSet<String> = out.iter().filter(|f| f.severity >= Severity::High).map(|f| f.file.clone()).collect();
    let mut found: Vec<Finding> = installs
        .into_iter()
        .map(|script| {
            let bad = script.commands.iter().any(|command| {
                let risky =
                    |t: usize, loader| red.contains(&skill.files[t].0) || skill.odd_target(&script.file, t, loader);
                let mut judged = HashSet::new();
                let started = |r: Reference| {
                    r.loader != Loader::Import
                        && skill
                            .reach(&script.file, &r.target, r.loader)
                            .is_some_and(|t| judged.insert((t, r.loader)) && risky(t, r.loader))
                };
                if downloads(command) || references(command).into_iter().any(started) {
                    return true;
                }
                let all = words(command);
                let mut seen = HashSet::new();
                all.iter().enumerate().any(|(i, word)| {
                    let option_value = i > 0 && all[i - 1].starts_with('-');
                    // `node x` starts `x.js`.
                    seen.insert((*word, option_value))
                        && skill
                            .resolve(&script.file, word)
                            .or_else(|| skill.resolve(&script.file, &format!("{word}.js")))
                            .is_some_and(|t| {
                                let name = &skill.files[t].0;
                                // `--config .babelrc` only reads the file.
                                let settings = name.rsplit('/').next().is_some_and(|f| f.starts_with('.'))
                                    && ![&PY_EXTS[..], &JS_EXTS, &SH_EXTS].concat().contains(&ext_of(name).as_str());
                                !(option_value && settings) && risky(t, Loader::Direct)
                            })
                })
            });
            let (severity, title) = if bad {
                (Severity::High, "its install script downloads something or starts a risky file")
            } else {
                (Severity::Medium, "has a script that runs when it is installed")
            };
            finding("install-script", severity, title, &script.file, script.line)
        })
        .collect();
    // The red ones first, so that the limit never hides one behind a yellow one.
    found.sort_by_key(|f| std::cmp::Reverse(f.severity));
    let (mut shown, mut more, mut worst) = (0, 0usize, Severity::Medium);
    for f in found {
        if in_node_modules(&f.file) {
            if shown == NODE_MODULES_REPORTS {
                more += 1;
                worst = worst.max(f.severity);
                continue;
            }
            shown += 1;
        }
        out.push(f);
    }
    if more > 0 {
        let title = format!("{more} more install scripts in node_modules");
        out.push(finding("install-script", worst, &title, "node_modules", None));
    }
}

#[cfg(test)]
mod tests;
