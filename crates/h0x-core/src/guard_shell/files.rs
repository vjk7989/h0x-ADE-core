//! What programs do with files: read, write, delete, copy and change them.

use super::made::Made;
use super::paths::{drive, persists, resolve, secret_file, unresolved, whole_tree, within};
use super::walk::{Cmd, Input, PRIVATE, base_name, program_name};
use super::words::{Arg, Flow, filled, holed, shown};
use super::wrappers::{Opts, long, param};
use super::{MAX_ACTIONS, MAX_INPUT, Shell, clip, walk::Walk};
use crate::guard::{Action, Kind, Trait};
use std::collections::HashSet;

/// A word of cmd switches: `/s`, `/f/s/q`, `/a:h`.
fn cmd_switches(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('/') else { return false };
    rest.split('/').all(|switch| {
        let mut chars = switch.chars();
        chars.next().is_some() && matches!(chars.next(), None | Some(':'))
    })
}

/// `sed`'s `--in-place[=..]`, or an `i` among its short options before one that takes the rest.
fn edits_in_place(word: &str) -> bool {
    if word.starts_with("--") {
        return word == "--in-place" || word.starts_with("--in-place=");
    }
    word.strip_prefix('-').is_some_and(|flags| flags.chars().take_while(|c| !"efl".contains(*c)).any(|c| c == 'i'))
}

/// A symbolic link's relative target, which starts from the folder the link is in.
fn beside(file: &Arg, link: &str, into: bool) -> Arg {
    let value = file.value();
    let folder = if into {
        Some(link.trim_end_matches(['/', '\\']))
    } else {
        link.rsplit_once(['/', '\\']).map(|(folder, _)| folder)
    };
    match folder {
        Some(folder) if !file.unknown() && !value.starts_with(['/', '\\', '~']) && value.get(1..2) != Some(":") => {
            Arg { flow: file.flow.clone(), ..Arg::new(format!("{folder}/{value}")) }
        }
        _ => file.clone(),
    }
}

/// Is a whole part of the path unknown (`~/$dir/x`)? It must not simply drop out.
fn gap(target: &Arg) -> bool {
    let value = target.value();
    let late = |part: &str| part.len() > 2 && part.starts_with('!') && part.ends_with('!');
    value.split(['/', '\\']).any(|part| late(part) || holed(part) && filled(part).trim_matches('.').is_empty())
}

/// Places that stand for "nowhere" or the pipe.
fn no_file(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    matches!(lower.as_str(), "" | "-" | "/dev/null" | "/dev/stdin" | "/dev/stdout" | "/dev/stderr" | "$null")
        || target.contains("://")
}

impl Walk<'_> {
    pub(super) fn full(&self, path: &str) -> String {
        resolve(&filled(path), &self.cwd, self.place)
    }

    /// Does the command name a file that matters? Then an edit of an unknown file is not waved by.
    pub(super) fn touchy(&self) -> bool {
        *self.touchy.get_or_init(|| {
            let mut seen = HashSet::new();
            let words = clip(self.command, MAX_INPUT).split(|c: char| c.is_whitespace() || "'\"=;|&<>()".contains(c));
            words.filter(|word| !word.is_empty() && seen.insert(*word)).any(|word| {
                let path = resolve(&filled(word), self.start, self.place);
                secret_file(&path, self.place) || self.protected.guards(&path) || persists(&path)
            })
        })
    }

    /// Keeps a target's `..` for whoever follows links.
    fn raw(&mut self, path: &str, target: &Arg) {
        let written = filled(target.value());
        if written.contains("..") && self.raws.len() < MAX_ACTIONS {
            self.raws.push((path.to_string(), unresolved(&written, &self.cwd, self.place)));
        }
    }

    /// A file action of the command whose first action is at `at`.
    pub(super) fn file(&mut self, at: usize, kind: Kind, target: &Arg) {
        if self.out.len() >= MAX_ACTIONS {
            self.unreadable = true;
            return;
        }
        if no_file(target.value()) {
            return;
        }
        let mut a = Action::new(kind);
        // PowerShell's startup file, under any of its names.
        if kind == Kind::FileWrite && shown(&target.text).to_ascii_lowercase().starts_with("$profile") {
            a.traits.insert(Trait::Persist);
            a.path = Some(shown(&target.text));
            self.emit(at, a);
            return;
        }
        let gapped = kind != Kind::FileRead && gap(target);
        if target.blank() || gapped {
            // An edit of an unknown file matters when the command names something that does, or
            // the path starts from home.
            let name = shown(&target.text).to_ascii_lowercase();
            let ours = ["guard", "h0x", "hyperox", "claude"].iter().any(|w| name.contains(w));
            let home = |path: &str| {
                let known = self.full(target.value());
                path.starts_with('~')
                    || gapped && (within(&known, &self.place.home) && !within(&known, &self.place.project))
            };
            let matters = || {
                let path = self.full(target.value());
                persists(&path) || self.protected.guards(&path) || secret_file(&path, self.place)
            };
            let loud = || ours || home(target.value()) || gapped && matters() || self.touchy();
            if kind == Kind::FileDelete || kind == Kind::FileWrite && loud() {
                a.traits.insert(Trait::Unreadable);
                self.mark(at, Trait::Unreadable);
                self.emit(at, a);
            }
            return;
        }
        let path = self.full(target.value());
        self.raw(&path, target);
        match kind {
            Kind::FileRead if secret_file(&path, self.place) => {
                a.traits.insert(Trait::Secret);
            }
            Kind::FileWrite if persists(&path) => {
                a.traits.insert(Trait::Persist);
            }
            _ => {}
        }
        if kind != Kind::FileRead && self.protected.guards(&path) {
            a.traits.insert(Trait::GuardChange);
        }
        a.path = Some(path);
        self.emit(at, a);
    }

    /// A file the command reads: also colours what it prints.
    pub(super) fn reads(&mut self, at: usize, flow: &mut Flow, target: &Arg) {
        let path = self.full(target.value());
        flow.secret |= self.tainted(&path);
        flow.download |= self.downloaded(&path);
        self.file(at, Kind::FileRead, target);
    }

    /// `filtered`: only some of what is under the target goes.
    pub(super) fn delete(&mut self, at: usize, target: Option<&Arg>, recursive: bool, filtered: bool) {
        let mut a = Action::new(Kind::FileDelete);
        if recursive {
            a.traits.insert(Trait::Recursive);
        }
        match target {
            Some(t) if t.value().eq_ignore_ascii_case("/dev/null") => return,
            Some(t) if t.blank() || gap(t) => {
                a.traits.insert(Trait::Unreadable);
                self.mark(at, Trait::Unreadable);
            }
            // A place `mktemp` made holds only what this command put there.
            Some(t) if self.full(t.value()).starts_with(PRIVATE) => {
                a.traits.clear();
                a.path = Some(self.full(t.value()));
            }
            Some(t) => {
                let path = self.full(t.value());
                self.raw(&path, t);
                let mut top = path.as_str();
                while let Some((up, last)) = top.rsplit_once('/')
                    && matches!(last, "*" | "**" | ".*" | "*.*")
                {
                    top = up;
                }
                let top = if top.is_empty() { "/" } else { top };
                let top = if drive(top) && top.len() == 2 { format!("{top}/") } else { top.to_string() };
                let inside = within(&top, &self.place.project);
                if whole_tree(&top, recursive || filtered, self.place) && !(filtered && inside) {
                    a.traits.insert(Trait::WholeTree);
                }
                if !within(&path, &self.place.project) {
                    a.traits.insert(Trait::OutsideProject);
                }
                if self.protected.guards(&path) || self.protected.holds(&top) || self.own_program(&path) {
                    a.traits.insert(Trait::GuardChange);
                }
                a.path = Some(path);
            }
            None => {}
        }
        self.emit(at, a);
    }

    /// Moving, renaming, linking or changing the rights of protected files switches protection off.
    pub(super) fn moved(&mut self, at: usize, target: &Arg) {
        if !target.blank() {
            let path = self.full(target.value());
            if self.protected.guards(&path) || self.protected.holds(&path) || self.own_program(&path) {
                self.mark(at, Trait::GuardChange);
            }
        }
    }

    /// HyperOx's installed program, not one being built in the project.
    fn own_program(&self, path: &str) -> bool {
        let name = base_name(path).to_ascii_lowercase();
        matches!(name.as_str(), "h0x-core" | "h0x-core.exe") && !within(path, &self.place.project)
    }

    /// A folder that is filled or overwritten: it may hold protected files.
    pub(super) fn spill(&mut self, at: usize, target: &Arg) {
        self.file(at, Kind::FileWrite, target);
        if target.blank() {
            return;
        }
        let path = self.full(target.value());
        if self.protected.holds(&path) {
            let mut a = Action::new(Kind::FileWrite);
            a.path = Some(path);
            a.traits.insert(Trait::GuardChange);
            self.emit(at, a);
        }
    }

    /// unzip and Expand-Archive: the folder they unpack into.
    pub(super) fn extract(&mut self, cmd: &Cmd) -> Flow {
        let mut out = Flow::default();
        let mut args = cmd.args.iter();
        while let Some(arg) = args.next() {
            let name = arg.text.to_ascii_lowercase();
            if name == "-d" || param(&name, "-destinationpath") {
                if let Some(folder) = args.next() {
                    self.spill(cmd.at, folder);
                }
            } else if !name.starts_with('-') && self.full(arg.value()).contains('.') {
                self.reads(cmd.at, &mut out, arg);
            }
        }
        out
    }

    /// ed and ex edit the file they are given; vim when it is told what to do.
    pub(super) fn editor(&mut self, cmd: &Cmd) {
        let scripted = matches!(cmd.program.as_str(), "ed" | "ex")
            || cmd.program == "yq" && cmd.args.iter().any(|a| a.text == "-i" || a.text == "--inplace")
            || cmd.args.iter().any(|a| a.text.starts_with("-c") || a.text.starts_with('+') || a.text == "-es");
        self.secret_args(cmd);
        let mut args = cmd.args.iter();
        while let Some(arg) = args.next() {
            if matches!(arg.text.as_str(), "-c" | "-s" | "-S" | "-u") && cmd.program != "ed" {
                args.next();
            } else if scripted && !arg.text.starts_with(['-', '+', ':']) {
                self.file(cmd.at, Kind::FileWrite, arg);
            }
        }
    }

    /// ren, chmod, icacls and the like.
    pub(super) fn change(&mut self, cmd: &Cmd) {
        for arg in &cmd.args {
            if !(arg.text.starts_with('-') || cmd.shell == Shell::Cmd && cmd_switches(&arg.text)) {
                self.moved(cmd.at, arg);
            }
        }
    }

    pub(super) fn remove(&mut self, cmd: &Cmd) {
        let mut recursive = false;
        let mut targets = Vec::new();
        let mut args = cmd.args.iter();
        while let Some(arg) = args.next() {
            let text = arg.text.as_str();
            let lower = text.to_ascii_lowercase();
            if cmd.shell == Shell::Cmd && cmd_switches(&lower) {
                recursive |= lower.split('/').any(|s| s == "s");
            } else if cmd.shell == Shell::PowerShell && lower.starts_with('-') {
                recursive |= lower.starts_with("-r");
                if ["-include", "-exclude", "-filter", "-erroraction"].iter().any(|n| param(&lower, n))
                    || lower == "-ea"
                {
                    args.next();
                }
            } else if text.starts_with("--") {
                recursive |= long(text, "--recursive");
            } else if text.starts_with('-') && text.len() > 1 {
                recursive |= cmd.program != "shred" && text.contains(['r', 'R']);
            } else {
                targets.push(arg);
            }
        }
        for target in &targets {
            self.delete(cmd.at, Some(target), recursive, false);
        }
        // Names that come from a pipe.
        if targets.is_empty() && cmd.has_input {
            self.delete(cmd.at, None, recursive, false);
        }
    }

    pub(super) fn find(&mut self, cmd: &Cmd) -> Flow {
        let mut args = cmd.args.as_slice();
        while let Some(first) = args.first()
            && (matches!(first.text.as_str(), "-L" | "-H" | "-P") || first.text.starts_with("-O"))
        {
            args = &args[1..];
        }
        let first = args.iter().position(|a| a.text.starts_with('-') || matches!(a.text.as_str(), "(" | "!"));
        let first = first.unwrap_or(args.len());
        let here = [Arg::new(".")];
        let starts = if first == 0 { &here[..] } else { &args[..first] };
        let mut filtered = false;
        let mut name = None;
        let mut behind = None;
        for pair in args[first..].windows(2) {
            let (option, value) = (pair[0].text.as_str(), pair[1].text.as_str());
            // A path pattern that reaches into a folder of keys.
            if matches!(option, "-path" | "-ipath") {
                behind = [".ssh", ".aws"].into_iter().find(|folder| value.contains(folder)).or(behind);
            }
            if matches!(option, "-name" | "-iname" | "-path" | "-ipath" | "-regex") && value != "*" {
                filtered = true;
                if option.ends_with("name") {
                    name = Some(value);
                }
            }
            filtered |= matches!(option, "-newer" | "-mtime" | "-mmin" | "-size");
        }
        filtered |= args.iter().any(|a| a.text == "-empty");

        // What it finds, as paths a following command may be handed.
        let found: Vec<String> = starts
            .iter()
            .take(16)
            .map(|start| match name {
                Some(name) if name.starts_with("id_") => format!("{}/.ssh/{name}", start.value()),
                Some(name) => format!("{}/{name}", start.value()),
                None => match behind {
                    Some(folder) => format!("{}/{folder}/*", start.value()),
                    None => start.value().to_string(),
                },
            })
            .collect();

        if args.iter().any(|a| a.text == "-delete") {
            for start in starts {
                self.delete(cmd.at, Some(start), !filtered, filtered);
            }
        }
        let mut rest = &args[first..];
        let mut runs = 0;
        while let Some(at) = rest.iter().position(|a| matches!(a.text.as_str(), "-exec" | "-execdir" | "-ok")) {
            rest = &rest[at + 1..];
            let end = rest.iter().position(|a| matches!(a.text.as_str(), ";" | "+")).unwrap_or(rest.len());
            let target = found.first().map_or("", String::as_str);
            let words: Vec<Arg> = rest[..end]
                .iter()
                .map(|a| if a.text.contains("{}") { Arg::new(a.text.replace("{}", target)) } else { a.clone() })
                .collect();
            rest = &rest[end..];
            runs += 1;
            if runs > 8 {
                self.unreadable = true;
                break;
            }
            self.command(words, Input::default(), cmd.text, cmd.shell, cmd.depth + 1);
        }
        Flow { names: found, ..Flow::default() }
    }

    pub(super) fn readers(&mut self, cmd: &Cmd) -> Flow {
        let program = cmd.program.as_str();
        let mut out = Flow::default();
        let values: &str = match program {
            "head" | "tail" => "nc",
            "grep" | "egrep" | "fgrep" | "rg" => "efmABCdDgtT",
            "sed" => "ef",
            "awk" => "Fvf",
            "tar" => "fCXT",
            "zip" => "xi",
            "xxd" => "lsco",
            "findstr" => "",
            "base64" => "wio",
            _ => "",
        };
        let mut args = cmd.args.clone();
        // `tar czf`: the first word is flags.
        if program == "tar"
            && let Some(first) = args.first_mut()
            && !first.text.starts_with('-')
        {
            first.text.insert(0, '-');
        }
        if program == "openssl" {
            for (at, arg) in args.iter().enumerate() {
                out.decoded |= arg.text == "-d";
                match (arg.text.as_str(), args.get(at + 1)) {
                    ("-in" | "-inkey", Some(file)) => self.reads(cmd.at, &mut out, file),
                    ("-out", Some(file)) => {
                        self.made_from(file, out.secret);
                        self.file(cmd.at, Kind::FileWrite, file);
                    }
                    _ => {}
                }
            }
            return out;
        }
        let long_values = [
            "--file",
            "--expression",
            "--regexp",
            "--exclude",
            "--include",
            "--exclude-dir",
            "--include-dir",
            "--directory",
        ];
        let opts = Opts::new(&args, values, &long_values);
        let mut files: &[Arg] = &opts.rest;
        // grep's pattern and sed's and awk's script are not files.
        let script_first = matches!(program, "grep" | "egrep" | "fgrep" | "rg" | "sed" | "awk" | "findstr");
        if script_first && !opts.has(&["-e", "-f", "--file", "--expression", "--regexp"]) {
            // An awk program can start other programs.
            if let Some(script) = files.first().filter(|s| program == "awk" && s.text.contains("system(")) {
                self.code(cmd, &script.text);
            }
            files = files.get(1..).unwrap_or(&[]);
        }
        match program {
            "base64" => out.decoded = opts.has(&["-d", "-D", "--decode"]),
            "xxd" => out.decoded = opts.has(&["-r"]),
            "zip" => {
                if let Some(archive) = files.first() {
                    self.file(cmd.at, Kind::FileWrite, archive);
                }
                files = files.get(1..).unwrap_or(&[]);
            }
            "tar" if !opts.has(&["-c", "-r", "-u", "--create"]) => {
                files = &[];
                for archive in opts.values(&["-f", "--file"]) {
                    self.reads(cmd.at, &mut out, archive);
                }
            }
            "tar" => {
                for archive in opts.values(&["-f", "--file"]) {
                    self.file(cmd.at, Kind::FileWrite, archive);
                }
            }
            _ => {}
        }
        let folder = opts.values(&["-C", "--directory"]).next().filter(|_| program == "tar").cloned();
        if program == "tar"
            && opts.has(&["-x", "--extract", "--get"])
            && let Some(folder) = &folder
        {
            self.spill(cmd.at, folder);
        }
        let in_place =
            program == "sed" && cmd.args.iter().take_while(|a| a.text != "--").any(|a| edits_in_place(&a.text));
        let shows = matches!(program, "cat" | "type" | "get-content" | "gc");
        let mut content = String::new();
        let mut known = shows;
        let mut read = 0;
        for file in files {
            if cmd.shell == Shell::Cmd && cmd_switches(&file.text) && file.text.len() == 2 {
                continue;
            }
            if file.text.starts_with('-') && file.text.len() > 1 {
                continue;
            }
            let file = match &folder {
                Some(dir) if !file.text.starts_with(['/', '~']) => {
                    Arg::new(format!("{}/{}", dir.value(), file.value()))
                }
                _ => file.clone(),
            };
            read += 1;
            self.reads(cmd.at, &mut out, &file);
            if program == "tar" && cmd.args.iter().any(|a| a.text == "--remove-files") {
                self.delete(cmd.at, Some(&file), true, false);
            }
            if in_place {
                self.file(cmd.at, Kind::FileWrite, &file);
            }
            // A script shown is a script that may be piped on.
            if known && !out.secret && !file.unknown() && content.len() <= MAX_INPUT {
                match self.text_of(&self.full(file.value())) {
                    Some(text) => content.push_str(super::clip(&text, MAX_INPUT)),
                    None => known = false,
                }
            } else {
                known = false;
            }
        }
        // An archive made from a secret holds it.
        let archive: Vec<Arg> = match program {
            "tar" if opts.has(&["-c", "-r", "-u", "--create"]) => opts.values(&["-f", "--file"]).cloned().collect(),
            "zip" => opts.rest.first().cloned().into_iter().collect(),
            "base64" => opts.values(&["-o"]).cloned().collect(),
            _ => Vec::new(),
        };
        for target in &archive {
            self.made_from(target, out.secret);
        }
        // `grep -r x dir --include='.env*'` reads the files of that name.
        let recursive = opts.has(&["-r", "-R", "--recursive"]) || program == "rg";
        for name in opts.values(&["--include", "-g"]).filter(|_| recursive && script_first) {
            for folder in files.iter().filter(|f| !f.text.starts_with('-')).take(8) {
                let path = self.full(&format!("{}/{}", folder.value(), name.value().trim_end_matches('*')));
                if secret_file(&path, self.place) {
                    self.file(cmd.at, Kind::FileRead, &Arg::new(path));
                }
            }
        }
        if shows && read == 0 {
            out.text = cmd.input.text.clone();
        } else if known {
            out.text = Some(content.into());
        }
        out
    }

    /// cp, mv, ln: everything but the last is read, the last is written.
    pub(super) fn copy(&mut self, cmd: &Cmd) -> Flow {
        let mut out = Flow::default();
        let mut target = None;
        let mut files = Vec::new();
        let mut symbolic = false;
        let mut args = cmd.args.iter();
        while let Some(arg) = args.next() {
            let text = arg.text.as_str();
            symbolic |= text == "--symbolic" || text.starts_with('-') && !text.starts_with("--") && text.contains('s');
            let lower = text.to_ascii_lowercase();
            if matches!(lower.as_str(), "-t" | "--target-directory" | "-destination" | "-destinationpath") {
                target = args.next().cloned();
            } else if cmd.program == "install" && matches!(text, "-m" | "-o" | "-g") {
                args.next();
            } else if !(text.starts_with('-') || cmd.shell == Shell::Cmd && cmd_switches(text) && text.len() <= 3) {
                files.push(arg.clone());
            }
        }
        let mut into = target.is_some();
        if target.is_none() && files.len() > 1 {
            target = files.pop();
        }
        let moving = matches!(cmd.program.as_str(), "mv" | "move" | "move-item" | "mi");
        let linking = cmd.program == "ln";
        if linking && target.is_none() {
            target = files.first().map(|f| Arg::new(base_name(f.value())));
        }
        if linking
            && symbolic
            && let Some(link) = &target
        {
            into |= files.len() > 1 || link.value().ends_with(['/', '\\']);
            files = files.iter().map(|file| beside(file, link.value(), into)).collect();
        }
        for file in &files {
            if moving && target.as_ref().is_some_and(|t| t.text == "/dev/null") {
                self.delete(cmd.at, Some(file), false, false);
                continue;
            }
            self.reads(cmd.at, &mut out, file);
            let program = matches!(base_name(file.value()).to_ascii_lowercase().as_str(), "h0x-core" | "h0x-core.exe");
            if moving || linking && !program {
                self.moved(cmd.at, file);
            }
        }
        let Some(target) = target else { return out };
        let whole = cmd.program == "robocopy"
            || cmd.program == "xcopy"
            || cmd.args.iter().any(|a| {
                let t = a.text.to_ascii_lowercase();
                t == "--recursive"
                    || t == "--archive"
                    || param(&t, "-recurse")
                    || t.starts_with('-') && !t.starts_with("--") && t.contains(['r', 'a'])
            });
        let folder = self.full(target.value());
        if !target.blank() {
            let mut made = Made { secret: out.secret, download: out.download, ..Made::default() };
            if let [only] = files.as_slice() {
                made = self.copied(&self.full(only.value()));
                made.secret |= out.secret;
            }
            self.note(folder.clone(), made);
        }
        self.file(cmd.at, Kind::FileWrite, &target);
        // Into a folder, each file keeps its name.
        if target.value().ends_with(['/', '\\']) || self.protected.holds(&folder) {
            for file in files.iter().take(32) {
                let inside = Arg::new(format!("{folder}/{}", base_name(file.value())));
                let made = self.copied(&self.full(file.value()));
                if !inside.blank() {
                    self.note(self.full(inside.value()), made);
                }
                if whole {
                    self.spill(cmd.at, &inside);
                } else {
                    self.file(cmd.at, Kind::FileWrite, &inside);
                }
            }
        }
        // A mirror removes what the source does not have.
        if cmd.args.iter().any(|a| matches!(a.text.to_ascii_lowercase().as_str(), "/mir" | "/purge")) {
            self.delete(cmd.at, Some(&target), true, false);
        }
        out
    }

    pub(super) fn link(&mut self, cmd: &Cmd, symbolic: bool, target: Arg, link: Arg) -> Flow {
        let mut args = vec![target, link];
        if symbolic {
            args.insert(0, Arg::new("-s"));
        }
        let ln = Cmd {
            shell: cmd.shell,
            depth: cmd.depth,
            text: cmd.text,
            at: cmd.at,
            program: "ln".to_string(),
            word: cmd.word.clone(),
            args,
            input: cmd.input.clone(),
            has_input: cmd.has_input,
        };
        self.copy(&ln)
    }

    /// Programs whose plain arguments are files they write.
    pub(super) fn write(&mut self, cmd: &Cmd) -> Flow {
        if cmd.program == "dd" {
            let mut out = Flow::default();
            for arg in &cmd.args {
                if arg.text.starts_with("if=") {
                    self.reads(cmd.at, &mut out, &arg.tail(3));
                } else if arg.text.starts_with("of=") {
                    self.file(cmd.at, Kind::FileWrite, &arg.tail(3));
                }
            }
            return out;
        }
        let tee = program_name(&cmd.program) == "tee";
        if matches!(cmd.program.as_str(), "new-item" | "ni") {
            let value = |names: &[&str]| {
                let flag = |a: &Arg| names.iter().any(|n| param(&a.text.to_ascii_lowercase(), n));
                cmd.args.iter().position(flag).and_then(|at| cmd.args.get(at + 1))
            };
            let kind = value(&["-itemtype", "-type"]).map(|a| a.text.to_ascii_lowercase()).unwrap_or_default();
            if (kind.ends_with("link") || kind == "junction")
                && let Some(target) = value(&["-target", "-value"])
            {
                let first = cmd.args.first().filter(|a| !a.text.starts_with('-'));
                let link = match (value(&["-path"]).or(first), value(&["-name"])) {
                    (Some(folder), Some(name)) => Arg::new(format!("{}/{}", folder.value(), name.value())),
                    (path, name) => path.or(name).cloned().unwrap_or_default(),
                };
                return self.link(cmd, kind == "symboliclink", target.clone(), link);
            }
        }
        let mut args = cmd.args.iter();
        let mut named = false;
        let mut targets = Vec::new();
        let mut given = None;
        while let Some(arg) = args.next() {
            let lower = arg.text.to_ascii_lowercase();
            let valued = ["-value", "-encoding", "-itemtype", "-inputobject"].iter().any(|n| param(&lower, n));
            if param(&lower, "-value") {
                given = args.next();
            } else if valued || cmd.program == "truncate" && matches!(lower.as_str(), "-s" | "-r") {
                args.next();
            } else if !lower.starts_with('-') && (!named || tee || cmd.program == "truncate") {
                named = true;
                targets.push(arg);
                self.file(cmd.at, Kind::FileWrite, arg);
            } else if !lower.starts_with('-') {
                given = Some(arg);
            }
        }
        let known = given.filter(|g| !g.unknown()).map(|g| g.text.as_str().into());
        for target in targets {
            if !target.blank() {
                let made = Made {
                    text: known.clone().or_else(|| cmd.input.text.clone()),
                    secret: cmd.input.secret || given.is_some_and(|g| g.flow.secret),
                    download: cmd.input.download,
                    from: None,
                };
                self.note(self.full(target.value()), made);
            }
        }
        Flow { text: cmd.input.text.clone().filter(|_| tee), ..Flow::default() }
    }

    /// Any other program that is handed a secret file reads it. True when one was.
    pub(super) fn secret_args(&mut self, cmd: &Cmd) -> bool {
        let mut found = false;
        // jq's first argument is its filter.
        let mut filter = cmd.program == "jq";
        for arg in &cmd.args {
            let text = arg.text.as_str();
            let from = match text.split_once('=') {
                Some((name, _)) => name.len() + 1,
                None if text.starts_with('-') => continue,
                None => 0,
            };
            if std::mem::take(&mut filter) {
                continue;
            }
            let mut value = arg.tail(from);
            let ats = value.text.len() - value.text.trim_start_matches('@').len();
            value = value.tail(ats);
            if !value.text.is_empty()
                && !value.text.contains("://")
                && !value.blank()
                && secret_file(&self.full(value.value()), self.place)
            {
                found = true;
                self.file(cmd.at, Kind::FileRead, &value);
            }
        }
        found
    }
}
