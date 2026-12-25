//! Shells and interpreters: the text they are about to run, wherever it comes from.

use super::walk::{Cmd, Input, Walk, delayed};
use super::words::{Arg, Flow, source};
use super::wrappers::param;
use super::{MAX_DEPTH, MAX_INPUT, Shell, words_joined};
use crate::guard::{Kind, Trait};

/// What a piece of text is written in.
#[derive(Clone, Copy)]
pub(super) enum Lang {
    Shell(Shell),
    /// Python, JavaScript, Ruby or Perl.
    Code,
}

fn is_stdin(text: &str) -> bool {
    matches!(text, "-" | "/dev/stdin" | "/dev/fd/0")
}

fn joined_source(args: &[Arg], shell: Shell) -> String {
    super::clip(&source(&words_joined(args), shell), MAX_INPUT).to_string()
}

impl Walk<'_> {
    /// Text to be run that is only partly known can't be read, whatever the rest says.
    fn partly(&mut self, cmd: &Cmd, code: &[Arg]) {
        if code.iter().any(Arg::unknown) {
            self.mark(cmd.at, Trait::Unreadable);
        }
    }

    /// What a shell or interpreter does with text it is fed.
    fn fed(&mut self, cmd: &Cmd, flow: &Flow) {
        if flow.download {
            self.mark(cmd.at, Trait::DownloadRun);
        }
        if flow.decoded {
            self.mark(cmd.at, Trait::Unreadable);
        }
    }

    fn run_text(&mut self, cmd: &Cmd, lang: Lang, text: &str) -> Flow {
        match lang {
            Lang::Shell(shell) => self.nested(text, shell, cmd.depth),
            Lang::Code => {
                self.code(cmd, text);
                Flow::default()
            }
        }
    }

    /// Text fed to a shell or interpreter: read it, or say that it can't be read.
    fn fed_text(&mut self, cmd: &Cmd, lang: Lang, flow: &Flow) -> Flow {
        self.fed(cmd, flow);
        match &flow.text {
            Some(text) => self.run_text(cmd, lang, text),
            None => {
                if !flow.download {
                    self.mark(cmd.at, Trait::Unreadable);
                }
                Flow::default()
            }
        }
    }

    fn read_stdin(&mut self, cmd: &Cmd, lang: Lang) -> Flow {
        if cmd.has_input { self.fed_text(cmd, lang, &cmd.input) } else { Flow::default() }
    }

    /// A script named on a command line.
    fn script_file(&mut self, cmd: &Cmd, file: &Arg, lang: Option<Lang>) -> Flow {
        if file.file_sub {
            return self.fed_text(cmd, lang.unwrap_or(Lang::Code), &file.flow);
        }
        if is_stdin(&file.text) {
            return self.read_stdin(cmd, lang.unwrap_or(Lang::Code));
        }
        self.fed(cmd, &file.flow);
        if file.blank() {
            self.mark(cmd.at, Trait::Unreadable);
        } else {
            self.run_file(cmd, file, lang);
        }
        Flow::default()
    }

    /// Reads a script that is about to run (one level) and adds what it does.
    fn run_file(&mut self, cmd: &Cmd, file: &Arg, lang: Option<Lang>) {
        if file.unknown() {
            return;
        }
        let path = self.full(file.value());
        let made = self.made.get(&path);
        let download = made.is_some_and(|m| m.download);
        // Only its text or the file it was copied from says what a made file holds.
        let lost = made.is_some_and(|m| m.text.is_none() && m.from.is_none());
        let made = made.is_some();
        if download {
            self.mark(cmd.at, Trait::DownloadRun);
        } else if lost {
            self.mark(cmd.at, Trait::Unreadable);
        }
        if self.in_script && !made {
            return;
        }
        let Some(text) = self.text_of(&path) else { return };
        if text.len() > MAX_INPUT {
            self.unreadable = true;
            return;
        }
        let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        let first = text.lines().next().unwrap_or("");
        let by_name = match ext.as_deref() {
            Some("sh" | "bash" | "zsh") => Some(Lang::Shell(Shell::Posix)),
            Some("ps1") => Some(Lang::Shell(Shell::PowerShell)),
            Some("cmd" | "bat") => Some(Lang::Shell(Shell::Cmd)),
            Some("py" | "js" | "mjs" | "cjs" | "ts" | "rb" | "php" | "pl") => Some(Lang::Code),
            _ if first.starts_with("#!") && first.ends_with("sh") => Some(Lang::Shell(Shell::Posix)),
            _ if first.starts_with("#!") => Some(Lang::Code),
            _ => None,
        };
        // A file the command wrote and then runs is a script of this shell.
        let own = made.then_some(Lang::Shell(cmd.shell));
        let Some(lang) = lang.or(by_name).or(own) else { return };
        let vars = self.vars.clone();
        let inside = std::mem::replace(&mut self.in_script, true);
        self.run_text(cmd, lang, &text);
        self.in_script = inside;
        self.vars = vars;
    }

    /// A program given by path: a script of the project, or something just downloaded.
    pub(super) fn run_program(&mut self, cmd: &Cmd) {
        let ext = cmd.program.rsplit_once('.').map(|(_, e)| e);
        let script_ext = matches!(ext, Some("sh" | "bash" | "zsh" | "ps1" | "bat" | "py" | "js" | "mjs"));
        let written = cmd.word.value();
        let path = self.full(written);
        // A bare name finds a program this command put on the path.
        let placed = format!("/bin/{written}");
        let made = self.made.contains_key(&path) || self.made.keys().any(|k| k.ends_with(&placed));
        if made && !written.contains(['/', '\\']) && !self.made.contains_key(&path) {
            if self.made.iter().any(|(k, m)| m.download && k.ends_with(&placed)) {
                self.mark(cmd.at, Trait::DownloadRun);
            }
        } else if made || written.contains(['/', '\\']) || script_ext || written.to_ascii_lowercase().ends_with(".cmd")
        {
            self.run_file(cmd, &cmd.word, None);
        }
    }

    pub(super) fn run_script_word(&mut self, cmd: &Cmd, file: &Arg) {
        self.run_file(cmd, file, None);
    }

    pub(super) fn posix_shell(&mut self, cmd: &Cmd) -> Flow {
        let posix = Lang::Shell(Shell::Posix);
        let mut args = cmd.args.iter().peekable();
        let mut inline = false;
        let mut from_stdin = false;
        let mut checking = false;
        while let Some(arg) = args.next_if(|a| a.text.len() > 1 && a.text.starts_with(['-', '+'])) {
            let text = arg.text.as_str();
            if text == "--" {
                break;
            }
            if text.starts_with("--") {
                if matches!(text, "--rcfile" | "--init-file") {
                    args.next();
                }
                continue;
            }
            // `-n` only checks the syntax.
            checking |= text.starts_with('-') && text.contains('n');
            inline |= text.contains('c');
            from_stdin |= text.contains('s');
            if text.ends_with(['o', 'O']) {
                args.next();
            }
        }
        if checking {
            return Flow::default();
        }
        match args.next() {
            Some(code) if inline => {
                self.fed(cmd, &code.flow);
                self.partly(cmd, std::slice::from_ref(code));
                if code.blank() {
                    return Flow::default();
                }
                self.nested(&joined_source(std::slice::from_ref(code), Shell::Posix), Shell::Posix, cmd.depth)
            }
            Some(file) if !from_stdin => self.script_file(cmd, file, Some(posix)),
            _ => self.read_stdin(cmd, posix),
        }
    }

    pub(super) fn cmd_shell(&mut self, cmd: &Cmd) -> Flow {
        let mut late = false;
        for (at, arg) in cmd.args.iter().enumerate() {
            let lower = arg.text.to_ascii_lowercase();
            // `/v:on` expands `!name!` too.
            late |= matches!(lower.trim_start_matches('/'), "v" | "v:on");
            let Some(switch) = ["//c", "//k", "/c", "/k"].iter().find(|s| lower.starts_with(*s)) else { continue };
            // `/c"..."`: the command starts in the same word.
            let first = arg.tail(switch.len());
            let mut code = Vec::new();
            if !first.text.is_empty() {
                code.push(first);
            }
            code.extend_from_slice(&cmd.args[at + 1..]);
            self.partly(cmd, &code);
            let mut text = joined_source(&code, Shell::Cmd);
            if late {
                text = delayed(&text);
            }
            return self.nested(&text, Shell::Cmd, cmd.depth);
        }
        self.read_stdin(cmd, Lang::Shell(Shell::Cmd))
    }

    pub(super) fn power_shell(&mut self, cmd: &Cmd) -> Flow {
        let ps = Lang::Shell(Shell::PowerShell);
        let mut args = cmd.args.iter().enumerate();
        while let Some((at, arg)) = args.next() {
            let lower = arg.text.to_ascii_lowercase();
            let option = lower
                .strip_prefix('-')
                .or_else(|| lower.strip_prefix('/').filter(|n| n.chars().all(|c| c.is_ascii_alphabetic())));
            let mut from = at;
            if let Some(name) = option.filter(|n| !n.is_empty()) {
                if name == "ec" || "encodedcommand".starts_with(name) {
                    self.mark(cmd.at, Trait::Unreadable);
                    return Flow::default();
                }
                if "file".starts_with(name) {
                    return match cmd.args.get(at + 1) {
                        Some(file) => self.script_file(cmd, file, Some(ps)),
                        None => Flow::default(),
                    };
                }
                if matches!(
                    name,
                    "executionpolicy" | "ep" | "ex" | "windowstyle" | "w" | "version" | "workingdirectory"
                ) {
                    args.next();
                    continue;
                }
                if !"command".starts_with(name) {
                    continue;
                }
                from = at + 1;
            }
            let code = &cmd.args[from.min(cmd.args.len())..];
            if code.first().is_none_or(|c| c.text == "-") {
                break;
            }
            for part in code {
                self.fed(cmd, &part.flow);
            }
            self.partly(cmd, code);
            if code.iter().all(Arg::blank) {
                return Flow::default();
            }
            return self.nested(&joined_source(code, Shell::PowerShell), Shell::PowerShell, cmd.depth);
        }
        self.read_stdin(cmd, ps)
    }

    pub(super) fn su(&mut self, cmd: &Cmd) -> Flow {
        let code = cmd.args.iter().position(|a| matches!(a.text.as_str(), "-c" | "--command"));
        match code.and_then(|at| cmd.args.get(at + 1)) {
            Some(code) => {
                self.partly(cmd, std::slice::from_ref(code));
                self.nested(&joined_source(std::slice::from_ref(code), Shell::Posix), Shell::Posix, cmd.depth)
            }
            None => self.read_stdin(cmd, Lang::Shell(Shell::Posix)),
        }
    }

    /// cmd's `start [/b] ["title"] program ..`.
    pub(super) fn start(&mut self, cmd: &Cmd) -> Flow {
        let mut args = cmd.args.as_slice();
        while let Some(first) = args.first()
            && (first.text.starts_with('/') || first.text.is_empty() || first.text.contains(' '))
        {
            let valued = first.text.eq_ignore_ascii_case("/d");
            args = args.get(1 + usize::from(valued)..).unwrap_or(&[]);
        }
        if args.is_empty() {
            return Flow::default();
        }
        self.command(args.to_vec(), Input::default(), cmd.text, Shell::Cmd, cmd.depth + 1)
    }

    pub(super) fn start_process(&mut self, cmd: &Cmd) -> Flow {
        let mut file = None;
        let mut list = Vec::new();
        let mut args = cmd.args.iter();
        let mut listing = false;
        while let Some(arg) = args.next() {
            let name = arg.text.to_ascii_lowercase();
            if name.starts_with('-') && !listing {
                if param(&name, "-filepath") {
                    file = args.next();
                } else if param(&name, "-argumentlist") || name == "-args" {
                    listing = true;
                } else if ["-workingdirectory", "-windowstyle", "-verb"].iter().any(|n| param(&name, n)) {
                    args.next();
                } else if !["-wait", "-nonewwindow", "-passthru"].iter().any(|n| param(&name, n)) {
                    self.mark(cmd.at, Trait::Unreadable);
                }
            } else if file.is_none() && !listing {
                file = Some(arg);
            } else {
                list.push(arg.clone());
                listing = true;
            }
        }
        let Some(file) = file else {
            self.mark(cmd.at, Trait::Unreadable);
            return Flow::default();
        };
        if file.unknown() || list.iter().any(Arg::unknown) {
            self.mark(cmd.at, Trait::Unreadable);
        }
        let mut line = vec![file.clone()];
        line.extend(list);
        // `& ` keeps a path held in a variable a command rather than a value.
        let line = format!("& {}", joined_source(&line, Shell::PowerShell));
        self.nested(&line, Shell::PowerShell, cmd.depth)
    }

    pub(super) fn sourced(&mut self, cmd: &Cmd) -> Flow {
        let posix = Lang::Shell(Shell::Posix);
        let Some(file) = cmd.args.first() else { return Flow::default() };
        let mut out = Flow::default();
        if !file.file_sub && !is_stdin(&file.text) {
            self.reads(cmd.at, &mut out, file);
        }
        self.script_file(cmd, file, Some(posix));
        out
    }

    pub(super) fn eval(&mut self, cmd: &Cmd) -> Flow {
        let shell = if cmd.program == "eval" { Shell::Posix } else { Shell::PowerShell };
        if cmd.args.is_empty() {
            if !cmd.has_input {
                self.mark(cmd.at, Trait::Unreadable);
            }
            return self.read_stdin(cmd, Lang::Shell(shell));
        }
        let mut flow = cmd.input.clone();
        for arg in &cmd.args {
            flow.add(&arg.flow);
        }
        self.fed(cmd, &flow);
        if cmd.args.iter().any(Arg::unknown) {
            if !flow.download {
                self.mark(cmd.at, Trait::Unreadable);
            }
            return Flow::default();
        }
        self.nested(&joined_source(&cmd.args, shell), shell, cmd.depth)
    }

    pub(super) fn trap(&mut self, cmd: &Cmd) {
        let mut args = cmd.args.iter().skip_while(|a| a.text.len() > 1 && a.text.starts_with('-'));
        let Some(code) = args.next().filter(|c| !matches!(c.text.as_str(), "" | "-")) else { return };
        if code.unknown() {
            self.mark(cmd.at, Trait::Unreadable);
        } else if args.next().is_some() {
            self.nested(&code.text, Shell::Posix, cmd.depth);
        }
    }

    pub(super) fn interpreter(&mut self, cmd: &Cmd) -> Flow {
        if cmd.program == "deno" {
            match cmd.args.first().map(|a| a.text.as_str()) {
                Some("add" | "install") => self.install(cmd, "deno", &cmd.args[1..]),
                _ if cmd.args.iter().any(|a| a.text.starts_with("http")) => {
                    for url in cmd.args.iter().filter(|a| a.text.starts_with("http")) {
                        self.net(cmd.at, false, url, false);
                    }
                    self.mark(cmd.at, Trait::DownloadRun);
                }
                _ => {}
            }
        }
        let python = matches!(cmd.program.as_str(), "python" | "py");
        let perl = matches!(cmd.program.as_str(), "perl" | "ruby");
        let mut in_place = false;
        let mut args = cmd.args.iter().enumerate();
        while let Some((at, arg)) = args.next() {
            let name = arg.text.as_str();
            if python && name == "-m" {
                self.module(cmd, at + 1);
                self.secret_args(cmd);
                return Flow::default();
            }
            let cluster = perl && name.len() > 1 && name.starts_with('-') && !name.starts_with("--");
            in_place |= cluster && name.contains('i');
            if matches!(name, "-c" | "-e" | "-p" | "--eval" | "--print") && !(perl && name == "-p")
                || cmd.program == "php" && name == "-r"
                || cluster && name.ends_with(['e', 'E'])
            {
                if let Some((_, code)) = args.next() {
                    self.fed(cmd, &code.flow);
                    if code.blank() {
                        self.mark(cmd.at, Trait::Unreadable);
                    } else {
                        self.code(cmd, &code.text);
                    }
                }
                if in_place {
                    for (_, file) in args {
                        if !file.text.starts_with('-') {
                            self.file(cmd.at, Kind::FileWrite, file);
                        }
                    }
                }
                self.secret_args(cmd);
                return Flow::default();
            }
            if (!name.starts_with('-') || name == "-") && !(cmd.program == "deno" && name == "run") {
                self.script_file(cmd, arg, Some(Lang::Code));
                self.secret_args(cmd);
                return Flow::default();
            }
        }
        // No script named: the code comes from stdin.
        self.secret_args(cmd);
        self.read_stdin(cmd, Lang::Code)
    }

    /// `python -m name ..`
    fn module(&mut self, cmd: &Cmd, at: usize) {
        let Some(name) = cmd.args.get(at) else { return };
        let rest = &cmd.args[at + 1..];
        match name.text.as_str() {
            "pip" => self.install_after(cmd, "pip", rest, "install"),
            "pipx" => self.install_after(cmd, "pipx", rest, "install"),
            "twine" if rest.iter().any(|a| a.text == "upload") => self.mark(cmd.at, Trait::Publish),
            _ => {}
        }
    }

    /// PowerShell's .NET calls: the ones that move files or data are followed, others that could
    /// are marked as unreadable.
    pub(super) fn dot_net(&mut self, text: &str, args: &[Arg], depth: usize, input: &mut Flow) {
        let lower = text.to_ascii_lowercase();
        let any = |words: &[&str]| words.iter().any(|w| lower.contains(w));
        let download = any(&[".downloadstring(", ".downloadfile(", ".downloaddata(", ".getstringasync("]);
        let send = any(&[".uploadstring(", ".uploadfile(", ".uploaddata(", ".uploadvalues(", ".postasync("]);
        let at = self.out.len();
        if depth > MAX_DEPTH {
            return;
        }
        if download || send {
            let mut secret = input.secret || args.iter().any(|a| a.flow.secret);
            for literal in super::code::literals(text).take(16) {
                if super::secret_file(literal, self.place) && !literal.contains("://") {
                    secret |= send;
                    self.file(at, Kind::FileRead, &Arg::new(literal));
                }
            }
            for url in super::code::urls(text) {
                self.net(at, send, &Arg::new(url), secret);
            }
            input.download |= download;
            return;
        }
        if any(&[".delete(", ".invoke(", ".invokescript(", ".kill(", ".start(", "[scriptblock]", "frombase64"]) {
            self.unreadable = true;
        }
        // A shortcut in the Startup folder runs at every logon.
        if lower.contains(".createshortcut(") {
            for literal in super::code::literals(text).take(4) {
                self.file(at, Kind::FileWrite, &Arg::new(literal));
            }
        }
        let Some((head, call)) = lower.split_once("]::") else { return };
        let class = head.rsplit('[').next().unwrap_or("").trim_start_matches("system.");
        let method: String = call.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        let mut literals = super::code::literals(text);
        let (mut first, mut second) = (literals.next().map(Arg::new), literals.next().map(Arg::new));
        // A path put together in place: the whole of it, not the first literal inside.
        let inside = text[text.len() - call.len()..].split_once('(').and_then(|(_, rest)| rest.rsplit_once(')'));
        if let Some((inside, _)) = inside {
            let parts = super::expr::split(inside, ',');
            let joined: Vec<Option<Arg>> = parts.iter().take(2).map(|part| self.ps_joined(part, depth)).collect();
            if joined.iter().any(Option::is_some) {
                let mut paths = parts
                    .iter()
                    .zip(joined)
                    .map(|(part, joined)| joined.or_else(|| super::code::literals(part).next().map(Arg::new)));
                (first, second) = (paths.next().flatten(), paths.next().flatten());
            }
        }
        match (class, method.as_str(), first) {
            ("environment", "setenvironmentvariable", Some(name))
                if ["CLAUDE_CONFIG_DIR", "CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_SAFE_MODE"]
                    .iter()
                    .any(|v| name.text.eq_ignore_ascii_case(v)) =>
            {
                let mut run = crate::guard::Action::new(Kind::CommandRun);
                run.command = Some(text.to_string());
                run.traits.insert(Trait::GuardChange);
                self.emit(at, run);
            }
            ("io.file" | "io.directory", m, Some(path)) if m.starts_with("read") || m.starts_with("open") => {
                self.reads(at, input, &path);
            }
            ("io.file", m, Some(path)) if m.starts_with("write") || m.starts_with("append") || m == "create" => {
                self.file(at, Kind::FileWrite, &path);
            }
            ("io.file" | "io.directory", "delete", Some(path)) => {
                self.delete(at, Some(&path), class == "io.directory" || lower.contains("$true"), false);
            }
            ("io.file" | "io.directory", "move" | "copy", Some(from)) => {
                self.reads(at, input, &from);
                if let Some(to) = second {
                    self.file(at, Kind::FileWrite, &to);
                }
            }
            ("io.path", _, _) | ("io.file" | "io.directory", "exists" | "createdirectory", _) => {}
            (class, _, _) => {
                let risky = ["io.", "net.", "diagnostics.process", "reflection.", "runtime.", "management."];
                let harmless = ["net.webutility", "runtime.interopservices.runtimeinformation"];
                self.unreadable |= risky.iter().any(|n| class.starts_with(n)) && !harmless.contains(&class);
            }
        }
    }
}
