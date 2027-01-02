//! Tools with verbs: git, gh, the package managers, claude, the schedulers and process control.

use super::made::Made;
use super::paths::{secret_file, within};
use super::walk::{Cmd, Input, Walk};
use super::words::{Arg, Flow, holed, shown};
use super::wrappers::{long, verb_at};
use crate::guard::{Action, Kind, Trait};

fn any_of(args: &[Arg], names: &[&str]) -> bool {
    args.iter().any(|a| names.iter().any(|n| a.text.eq_ignore_ascii_case(n)))
}

/// `scheme://..` or `user@host:..` / `host.name:..`: a git remote written out.
fn remote_address(text: &str) -> bool {
    text.contains("://")
        || text.split_once(':').is_some_and(|(head, _)| head.contains(['@', '.']) && !head.contains('/'))
}

impl Walk<'_> {
    pub(super) fn git(&mut self, cmd: &Cmd) {
        let mut args = cmd.args.iter();
        let mut verb = "";
        let mut other_remote = false;
        let mut aliases = Vec::new();
        while let Some(arg) = args.next() {
            let text = arg.text.as_str();
            if matches!(text, "-C" | "--git-dir" | "--work-tree" | "--namespace") {
                args.next();
            } else if text == "-c" {
                if let Some((key, value)) = args.next().and_then(|a| a.text.split_once('=')) {
                    other_remote |= self.git_setting(cmd, key, value);
                    aliases.extend(key.strip_prefix("alias.").map(|name| (name, value)));
                }
            } else if !text.starts_with('-') {
                verb = text;
                break;
            }
        }
        let rest: Vec<&str> = args.map(|a| a.text.as_str()).collect();
        // `-c alias.x=.. x` runs what the alias says.
        if let Some((_, value)) = aliases.iter().find(|(name, _)| *name == verb) {
            let tail = rest.join(" ");
            let line = value.strip_prefix('!').map_or_else(|| format!("git {value} {tail}"), |v| format!("{v} {tail}"));
            self.nested(&line, cmd.shell, cmd.depth);
            return;
        }
        let has = |names: &[&str]| rest.iter().any(|a| names.contains(a));
        let option = |name: &str| rest.iter().any(|a| long(a, name) || *a == name);
        let short = |c: char| rest.iter().any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains(c));
        let plain: Vec<&str> = rest.iter().copied().filter(|a| !a.starts_with('-')).collect();
        let wipes = match verb {
            "push" => {
                let to = rest.iter().find_map(|a| a.strip_prefix("--repo=")).or(plain.first().copied());
                if other_remote || to.is_some_and(remote_address) {
                    self.mark(cmd.at, Trait::Publish);
                }
                short('f')
                    || short('d')
                    || rest.iter().any(|a| a.starts_with("--force") || long(a, "--force"))
                    || option("--mirror")
                    || option("--delete")
                    || option("--prune")
                    // `+ref` overwrites it, `:ref` removes it.
                    || plain.iter().any(|a| a.starts_with(['+', ':']) && a.len() > 1)
            }
            "send-pack" => {
                if plain.iter().any(|a| remote_address(a)) {
                    self.mark(cmd.at, Trait::Publish);
                }
                false
            }
            "credential" => {
                if plain.first() == Some(&"fill") {
                    self.file(cmd.at, Kind::FileRead, &Arg::new("~/.git-credentials"));
                }
                false
            }
            "subtree" => {
                if plain.first() == Some(&"push") && (other_remote || plain.iter().any(|a| remote_address(a))) {
                    self.mark(cmd.at, Trait::Publish);
                }
                false
            }
            "remote" => {
                if matches!(plain.first(), Some(&("add" | "set-url"))) {
                    self.mark(cmd.at, Trait::Publish);
                }
                false
            }
            "reset" => option("--hard"),
            "clean" => (short('f') || option("--force")) && !short('n') && !option("--dry-run"),
            "checkout" => {
                // `-- path` overwrites it, which may be a protected file.
                if let Some(at) = rest.iter().position(|a| *a == "--") {
                    for path in rest[at + 1..].iter().take(16) {
                        let path = Arg::new(*path);
                        self.spill(cmd.at, &path);
                        self.moved(cmd.at, &path);
                    }
                }
                let piped = rest.iter().position(|a| *a == "--").is_some_and(|at| rest[at..].iter().any(|a| holed(a)));
                piped || has(&[".", ":/"]) || short('f') || short('B') || option("--force")
            }
            "switch" => {
                option("--discard-changes") || option("--force-create") || short('f') || short('C') || option("--force")
            }
            "restore" => has(&[".", ":/"]) && (!has(&["--staged", "-S"]) || has(&["--worktree", "-W"])),
            "branch" => short('D') || (short('d') || option("--delete")) && (short('f') || option("--force")),
            "rm" => !has(&["--cached"]) && (short('r') || short('f') || option("--force")),
            "reflog" => matches!(plain.first(), Some(&("expire" | "delete"))),
            "gc" => rest.iter().any(|a| a.starts_with("--prune=")),
            "filter-branch" | "filter-repo" => true,
            "update-ref" => short('d') || has(&["--stdin"]),
            "worktree" => plain.first() == Some(&"remove") && (short('f') || option("--force")),
            "read-tree" => has(&["--reset"]) && short('u'),
            "show" | "log" | "cat-file" | "blame" | "grep" => {
                for arg in &rest {
                    // `rev:path` and `-- path`.
                    let path = arg.rsplit(':').next().unwrap_or("");
                    if !path.is_empty() && !path.starts_with('-') && secret_file(&self.full(path), self.place) {
                        self.file(cmd.at, Kind::FileRead, &Arg::new(path));
                    }
                }
                false
            }
            "stash" => matches!(plain.first(), Some(&("drop" | "clear"))),
            "config" => {
                let mut words = Vec::new();
                let mut skip = false;
                for arg in &rest {
                    if std::mem::take(&mut skip) {
                        continue;
                    }
                    skip = matches!(*arg, "--file" | "-f" | "--blob" | "--type");
                    if !arg.starts_with('-') && !skip {
                        words.push(*arg);
                    }
                }
                // `git config set key value` and the older `git config key value`.
                let words = match words.first() {
                    Some(&"set") => &words[1..],
                    Some(&("get" | "unset" | "list")) => &[],
                    _ => &words[..],
                };
                if let [key, value, ..] = words
                    && self.git_setting(cmd, key, value)
                {
                    self.mark(cmd.at, Trait::Publish);
                }
                false
            }
            "add" | "diff" | "hash-object" => {
                self.secret_args(cmd);
                false
            }
            _ => false,
        };
        if wipes {
            self.mark(cmd.at, Trait::HistoryWipe);
        }
    }

    /// Marks settings that run things later; true for one that changes where a push goes.
    fn git_setting(&mut self, cmd: &Cmd, key: &str, value: &str) -> bool {
        let key = key.to_ascii_lowercase();
        let runs = ["core.hookspath", "core.fsmonitor", "init.templatedir", "include.path"];
        if runs.contains(&key.as_str()) || key.starts_with("alias.") && value.starts_with('!') {
            self.mark(cmd.at, Trait::Persist);
        }
        key.starts_with("remote.") && (key.ends_with(".url") || key.ends_with(".pushurl"))
            || key.starts_with("url.") && (key.ends_with(".insteadof") || key.ends_with(".pushinsteadof"))
    }

    pub(super) fn gh(&mut self, cmd: &Cmd) -> Flow {
        let words: Vec<&str> = cmd.args.iter().map(|a| a.text.as_str()).collect();
        let public = words.contains(&"--public")
            || words.contains(&"--visibility=public")
            || words.windows(2).any(|w| w == ["--visibility", "public"]);
        match words.get(..2) {
            Some(["gist", "create"] | ["release", "create" | "upload"]) => self.mark(cmd.at, Trait::Publish),
            Some(["repo", "create" | "edit"]) if public => self.mark(cmd.at, Trait::Publish),
            Some(["repo" | "release", "delete"]) => self.mark(cmd.at, Trait::HistoryWipe),
            Some(["auth", "token"]) => return Flow { secret: true, ..Flow::default() },
            Some(["release", "download"]) => {
                let named = words.iter().position(|w| matches!(*w, "-O" | "--output"));
                if let Some(file) = named.and_then(|at| words.get(at + 1)) {
                    let path = self.full(file);
                    self.note(path, Made { download: true, ..Made::default() });
                }
            }
            _ => {}
        }
        if words.first() == Some(&"api") {
            let named = words.iter().enumerate().find_map(|(at, w)| match *w {
                "-X" | "--method" => words.get(at + 1).copied(),
                _ => w.strip_prefix("--method=").or_else(|| w.strip_prefix("-X")),
            });
            let fields = words
                .iter()
                .any(|w| ["-f", "-F", "--field", "--raw-field", "--input"].iter().any(|n| w.starts_with(n)));
            match named.map(str::to_ascii_uppercase).as_deref() {
                Some("DELETE") => self.mark(cmd.at, Trait::HistoryWipe),
                Some("GET") => {}
                Some(_) => self.mark(cmd.at, Trait::Publish),
                None if fields && words.get(1) != Some(&"graphql") => self.mark(cmd.at, Trait::Publish),
                None => {}
            }
        }
        self.secret_args(cmd);
        Flow::default()
    }

    /// Build and hosting tools: their publishing tasks, and tunnels that open this machine up.
    pub(super) fn releases(&mut self, cmd: &Cmd) {
        let program = cmd.program.as_str();
        let publishes = matches!(program, "publish-module" | "publish-script")
            || program == "vercel" && cmd.args.is_empty()
            || cmd.args.iter().any(|a| {
                let task = a.text.rsplit(':').next().unwrap_or("");
                match program {
                    "gradle" | "gradlew" => task.starts_with("publish") && !task.ends_with("Local"),
                    "mvn" | "mvnw" => task == "deploy",
                    "nuget" => task == "push",
                    "vercel" => matches!(a.text.as_str(), "deploy" | "--prod"),
                    "netlify" | "firebase" | "wrangler" | "fly" | "flyctl" => matches!(task, "deploy" | "publish"),
                    "cloudflared" => task == "tunnel",
                    "ngrok" => matches!(task, "http" | "tcp" | "tls" | "start"),
                    "lt" | "localtunnel" => matches!(a.text.as_str(), "--port" | "-p"),
                    _ => task == "publish",
                }
            });
        if publishes {
            self.mark(cmd.at, Trait::Publish);
        }
        self.secret_args(cmd);
    }

    /// twine, docker and podman.
    pub(super) fn upload(&mut self, cmd: &Cmd) {
        let globals = ["-H", "--host", "--context", "--config", "-l", "--log-level"];
        if let Some(at) = verb_at(&cmd.args, &globals) {
            let verb = cmd.args[at].text.as_str();
            let next = cmd.args.get(at + 1).map(|a| a.text.as_str());
            let publishes = match cmd.program.as_str() {
                "twine" => verb == "upload",
                _ => verb == "push" || verb == "image" && next == Some("push") || any_of(&cmd.args, &["--push"]),
            };
            if publishes || verb == "compose" && any_of(&cmd.args[at + 1..], &["push"]) {
                self.mark(cmd.at, Trait::Publish);
            }
            if cmd.program != "twine" && verb == "run" {
                self.mounted(cmd, at);
            }
        }
        self.secret_args(cmd);
    }

    /// `install` of each named package among `args`.
    pub(super) fn install(&mut self, cmd: &Cmd, manager: &str, args: &[Arg]) {
        const VALUES: &[&str] = &[
            "-r",
            "--requirement",
            "-c",
            "--constraint",
            "-e",
            "--editable",
            "-i",
            "--index-url",
            "--extra-index-url",
            "-t",
            "--target",
            "--registry",
            "--prefix",
            "--features",
            "--version",
            "-v",
            "--branch",
            "--tag",
            "--rev",
            "--root",
            "--python",
            "--group",
            "-F",
            "-f",
            "--find-links",
            "--filter",
            "-C",
            "--cwd",
            "--source",
            "-s",
            "-o",
        ];
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let text = arg.text.as_str();
            if VALUES.contains(&text) {
                let value = args.next().map_or("", |a| a.text.as_str());
                // A list of packages nobody has seen.
                let unseen = value.contains("://") || matches!(value, "-" | "/dev/stdin");
                if unseen && matches!(text, "-r" | "--requirement") {
                    let mut a = Action::new(Kind::PackageInstall);
                    a.manager = Some(manager.to_string());
                    a.package = Some(shown(value));
                    self.emit(cmd.at, a);
                }
                continue;
            }
            let lower = text.to_ascii_lowercase();
            let address = text.contains("://") || text.starts_with("git+");
            let local = !address
                && (text.starts_with(['.', '/', '~'])
                    || text.contains('\\')
                    || [".whl", ".tar.gz", ".tgz"].iter().any(|e| lower.ends_with(e)));
            if text.is_empty() || text.starts_with('-') || local {
                continue;
            }
            let mut name = text;
            if !address {
                let end = text.char_indices().skip(1).find(|(_, c)| "@=<>!~[;".contains(*c));
                name = &text[..end.map_or(text.len(), |(at, _)| at)];
            }
            let mut a = Action::new(Kind::PackageInstall);
            a.manager = Some(manager.to_string());
            a.package = Some(shown(name));
            self.emit(cmd.at, a);
        }
    }

    /// The packages after the word `verb`, if `args` has it.
    pub(super) fn install_after(&mut self, cmd: &Cmd, manager: &str, args: &[Arg], verb: &str) {
        if let Some(at) = args.iter().position(|a| a.text == verb) {
            self.install(cmd, manager, &args[at + 1..]);
        }
    }

    /// Does the project already have this tool: in `node_modules`, or listed in a package.json
    /// from here up to the project folder?
    fn installed(&self, name: &str) -> bool {
        /// Commands that come from a package of another name.
        const BEHIND: &[(&str, &str)] = &[
            ("tsc", "typescript"),
            ("playwright", "@playwright/test"),
            ("biome", "@biomejs/biome"),
            ("nest", "@nestjs/cli"),
            ("ng", "@angular/cli"),
            ("tauri", "@tauri-apps/cli"),
            ("changeset", "@changesets/cli"),
        ];
        let package = BEHIND.iter().find(|(command, _)| *command == name).map_or(name, |(_, package)| package);
        let cli = format!("@{name}/cli");
        let lists = |text: &str| {
            serde_json::from_str::<serde_json::Value>(text).is_ok_and(|json| {
                ["dependencies", "devDependencies"]
                    .iter()
                    .any(|key| json[key].get(package).is_some() || json[key].get(&cli).is_some())
            })
        };
        let mut folder = self.cwd.as_str();
        for _ in 0..16 {
            if (self.script)(&format!("{folder}/node_modules/.bin/{name}")).is_some()
                || (self.script)(&format!("{folder}/package.json")).is_some_and(|text| lists(&text))
            {
                return true;
            }
            let Some((up, _)) = folder.rsplit_once('/') else { break };
            if !within(up, &self.place.project) {
                break;
            }
            folder = up;
        }
        false
    }

    /// `npx name`: the tool that gets fetched and run.
    fn fetch_and_run(&mut self, cmd: &Cmd, manager: &str, args: &[Arg], common: &[&str]) {
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let text = arg.text.as_str();
            if let Some((name @ ("--package" | "--from"), _)) = text.split_once('=') {
                self.install(cmd, manager, &[arg.tail(name.len() + 1)]);
                return;
            }
            if matches!(text, "-p" | "--package" | "--from") {
                if let Some(package) = args.next() {
                    self.install(cmd, manager, std::slice::from_ref(package));
                }
                return;
            }
            if !text.starts_with('-') {
                let local = matches!(cmd.program.as_str(), "npx" | "bunx" | "npm") && self.installed(text);
                if !common.contains(&text) && !local {
                    self.install(cmd, manager, std::slice::from_ref(arg));
                }
                // `npx netlify deploy`: the tool publishes.
                let name = text.rsplit('/').next().unwrap_or(text);
                if ["vsce", "vercel", "netlify-cli", "netlify", "firebase-tools", "firebase", "wrangler", "localtunnel"]
                    .contains(&name)
                {
                    let tool = name.trim_end_matches("-cli").trim_end_matches("-tools");
                    let mut inner = vec![Arg::new(tool)];
                    inner.extend(args.cloned());
                    self.command(inner, Input::default(), cmd.text, cmd.shell, cmd.depth + 1);
                }
                return;
            }
        }
    }

    pub(super) fn js_packages(&mut self, cmd: &Cmd) {
        const COMMON: &[&str] =
            &["tsc", "eslint", "prettier", "vitest", "jest", "vite", "next", "playwright", "tsx", "turbo"];
        const GLOBALS: &[&str] = &[
            "--prefix",
            "-C",
            "--dir",
            "--cwd",
            "--workspace",
            "--filter",
            "-F",
            "--registry",
            "--loglevel",
            "--access",
            "--userconfig",
            "--cache",
            "--tag",
            "--otp",
        ];
        let (manager, runner) = match cmd.program.as_str() {
            "npx" => ("npm", true),
            "pnpx" => ("pnpm", true),
            "bunx" => ("bun", true),
            other => (other, false),
        };
        if runner {
            self.fetch_and_run(cmd, manager, &cmd.args, COMMON);
            return;
        }
        let mut globals = GLOBALS.to_vec();
        // `-w` names a workspace for npm; for pnpm it is a plain switch.
        if manager == "npm" {
            globals.push("-w");
        }
        let mut args = cmd.args.as_slice();
        let Some(mut at) = verb_at(args, &globals) else { return };
        if manager == "yarn" && matches!(args[at].text.as_str(), "workspace" | "global" | "npm") {
            let skip = if args[at].text == "workspace" { 2 } else { 1 };
            args = args.get(at + skip..).unwrap_or(&[]);
            let Some(next) = verb_at(args, &globals) else { return };
            at = next;
        }
        let rest = &args[at + 1..];
        match (manager, args[at].text.as_str()) {
            (_, "install" | "i" | "add" | "in" | "ins") => self.install(cmd, manager, rest),
            // `npm create name` fetches and runs `create-name`.
            (_, "create") | ("npm", "init" | "innit") => {
                if let Some(name) = rest.iter().find(|a| !a.text.starts_with('-')) {
                    self.install(cmd, manager, std::slice::from_ref(name));
                }
            }
            (_, "pkg") if rest.iter().any(|a| a.text.starts_with("scripts.") || a.text.starts_with("scripts[")) => {
                self.mark(cmd.at, Trait::Persist);
            }
            // Any other `pkg` runs nothing, also with bun.
            (_, "pkg") => {}
            ("pnpm" | "yarn", "dlx") | ("npm", "exec" | "x") | ("bun", "x") => {
                self.fetch_and_run(cmd, manager, rest, COMMON);
            }
            (_, "publish") if !any_of(rest, &["--dry-run"]) => self.mark(cmd.at, Trait::Publish),
            ("bun", _) => self.run_script_word(cmd, &args[at]),
            _ => {}
        }
    }

    /// The program a package manager is asked to run (`poetry run ..`, `bundle exec ..`).
    fn run_inside(&mut self, cmd: &Cmd, args: &[Arg]) {
        let values = ["--with", "--python", "-p", "--directory", "--project", "--extra", "--group", "--env-file"];
        if let Some(at) = verb_at(args, &values) {
            if args[at].text.starts_with("http") {
                self.net(cmd.at, false, &args[at], false);
                self.mark(cmd.at, Trait::DownloadRun);
            }
            let inner = args[at..].to_vec();
            self.command(inner, Input::default(), cmd.text, cmd.shell, cmd.depth + 1);
        }
    }

    pub(super) fn packages(&mut self, cmd: &Cmd) -> Flow {
        let program = cmd.program.as_str();
        if program.starts_with("install-") {
            self.install(cmd, "powershell", &cmd.args);
            return Flow::default();
        }
        if program == "code" {
            for pair in cmd.args.windows(2).filter(|w| w[0].text == "--install-extension") {
                self.install(cmd, "code", &pair[1..]);
            }
            self.secret_args(cmd);
            return Flow::default();
        }
        let globals: &[&str] = match program {
            "cargo" => &["-C", "--config", "-Z", "--color", "--manifest-path"],
            "pip" => &["--python", "--log", "--proxy", "--cache-dir"],
            "uv" => &["--directory", "--project", "--python", "--cache-dir"],
            "go" => &["-C"],
            _ => &[],
        };
        let Some(at) = verb_at(&cmd.args, globals) else { return Flow::default() };
        let verb = cmd.args[at].text.as_str();
        let rest = &cmd.args[at + 1..];
        let dry = any_of(rest, &["--dry-run", "-n"]);
        match (program, verb) {
            ("pip", "install") => self.install(cmd, "pip", rest),
            ("uv", "add") => self.install(cmd, "uv", rest),
            ("uv", "pip") => self.install_after(cmd, "uv", rest, "install"),
            ("uv", "tool") => match rest.first().map(|a| a.text.as_str()) {
                Some("run") => self.fetch_and_run(cmd, "uv", &rest[1..], &[]),
                _ => self.install_after(cmd, "uv", rest, "install"),
            },
            ("uv", "run") => {
                for pair in rest.windows(2).filter(|w| w[0].text == "--with") {
                    self.install(cmd, "uv", &pair[1..]);
                }
                self.run_inside(cmd, rest);
            }
            ("poetry" | "pipenv" | "pdm" | "conda" | "mamba" | "micromamba", "run") | ("bundle", "exec") => {
                self.run_inside(cmd, rest);
            }
            ("uvx", _) => self.fetch_and_run(cmd, "uv", &cmd.args, &[]),
            ("pipx", "install") => self.install(cmd, "pipx", rest),
            ("pipx", "run") => self.fetch_and_run(cmd, "pipx", rest, &[]),
            ("cargo", "add" | "install" | "binstall") if !any_of(rest, &["--path"]) => self.install(cmd, "cargo", rest),
            ("cargo" | "uv" | "poetry" | "pdm", "publish") | ("gem", "push") if !dry => {
                self.mark(cmd.at, Trait::Publish);
            }
            ("poetry" | "pdm", "add") => self.install(cmd, program, rest),
            ("pipenv", "install") | ("bundle", "add") | ("gem", "install") => self.install(cmd, program, rest),
            ("conda" | "mamba" | "micromamba", "install" | "create") => self.install(cmd, "conda", rest),
            ("composer", "require") => self.install(cmd, "composer", rest),
            ("composer", "global") => self.install_after(cmd, "composer", rest, "require"),
            ("dotnet", "add") => {
                if let Some(word) = rest.iter().position(|a| a.text == "package") {
                    self.install(cmd, "dotnet", &rest[word + 1..]);
                }
            }
            ("dotnet", "tool") => self.install_after(cmd, "dotnet", rest, "install"),
            ("dotnet", "nuget") if rest.first().is_some_and(|a| a.text == "push") => self.mark(cmd.at, Trait::Publish),
            ("go", "install" | "get") => self.install(cmd, "go", rest),
            // `go run host.name/path@version` fetches it.
            ("go", "run") => {
                let module = |a: &&Arg| a.text.split_once('@').is_some_and(|(name, _)| name.contains(['.', '/']));
                if let Some(module) = rest.iter().find(module) {
                    self.install(cmd, "go", std::slice::from_ref(module));
                }
            }
            ("brew", "install") => self.install(cmd, "brew", rest),
            _ => {}
        }
        self.secret_args(cmd);
        Flow::default()
    }

    pub(super) fn system_packages(&mut self, cmd: &Cmd) {
        let manager = if cmd.program == "apt-get" { "apt" } else { cmd.program.as_str() };
        let verb = cmd.args.iter().position(|a| match manager {
            "apk" => a.text == "add",
            "pacman" => a.text.starts_with("-S") && !a.text.contains(['s', 'i', 'y', 'c']),
            _ => a.text == "install",
        });
        if let Some(at) = verb {
            self.install(cmd, manager, &cmd.args[at + 1..]);
        }
    }

    pub(super) fn claude(&mut self, cmd: &Cmd) {
        let off = |text: &str| text.contains("disableAllHooks");
        let mut args = cmd.args.iter();
        while let Some(arg) = args.next() {
            let text = arg.text.as_str();
            let settings = if text == "--settings" {
                args.next().map(|a| (a, 0))
            } else {
                text.starts_with("--settings=").then_some((arg, "--settings=".len()))
            };
            if let Some((file, from)) = settings {
                let value = file.tail(from);
                let given = file.flow.text.as_deref().filter(|_| file.file_sub);
                let disabled = if let Some(given) = given {
                    off(given)
                } else if off(&value.text) || value.text.starts_with('{') {
                    off(&value.text)
                } else {
                    let path = self.full(value.value());
                    // Written by this command, with contents nobody has read.
                    if self.made.get(&path).is_some_and(|m| m.text.is_none() && m.from.is_none()) {
                        self.mark(cmd.at, Trait::Unreadable);
                    }
                    self.text_of(&path).is_some_and(|t| off(&t))
                };
                if disabled {
                    self.mark(cmd.at, Trait::GuardChange);
                }
            }
            let bypass = text == "--permission-mode=bypassPermissions" || text == "bypassPermissions";
            if bypass || matches!(text, "--bare" | "--safe-mode" | "--dangerously-skip-permissions") {
                self.mark(cmd.at, Trait::GuardChange);
            }
        }
        let words: Vec<&str> = cmd.args.iter().map(|a| a.text.as_str()).collect();
        if let ["plugin" | "plugins", "install", ..] | ["plugin" | "plugins", "marketplace", "add", ..] = words[..] {
            self.install(cmd, "claude", &cmd.args[cmd.args.len() - 1..]);
        }
        // `claude mcp add name -- program ..` installs and runs what follows.
        if cmd.args.first().is_some_and(|a| a.text == "mcp")
            && cmd.args.get(1).is_some_and(|a| a.text.starts_with("add"))
            && let Some(at) = cmd.args.iter().position(|a| a.text == "--")
        {
            let inner = cmd.args[at + 1..].to_vec();
            if !inner.is_empty() {
                self.command(inner, Input::default(), cmd.text, cmd.shell, cmd.depth + 1);
            }
        }
    }

    /// `h0x-core server stop`, killing its process, or deciding about an extension for the user.
    pub(super) fn stop(&mut self, cmd: &Cmd) {
        let stops = if cmd.program == "h0x-core" {
            let verbs: Vec<&str> = cmd.args.iter().map(|a| a.text.as_str()).filter(|a| !a.starts_with('-')).collect();
            let decides = |verb: &&str| matches!(*verb, "allow" | "block" | "undo" | "start");
            verbs.starts_with(&["server", "stop"]) || verbs.first() == Some(&"extensions") && verbs.iter().any(decides)
        } else {
            let text = cmd.text.to_ascii_lowercase();
            // `wmic` and the method cmdlets only end a process when told to.
            let asks =
                matches!(cmd.program.as_str(), "wmic" | "invoke-cimmethod" | "icim" | "invoke-wmimethod" | "iwmi");
            let ends = !asks || ["delete", "terminate"].iter().any(|w| text.contains(w));
            ends && (text.contains("h0x-core")
                || text.contains("h0x*")
                || cmd.input.ours
                || cmd.args.iter().any(|a| a.flow.ours))
        };
        if stops {
            self.mark(cmd.at, Trait::GuardChange);
        }
    }

    pub(super) fn schedule(&mut self, cmd: &Cmd) {
        let args = &cmd.args;
        // The words as they came out, too: a key held in a variable is still that key.
        let text = format!("{} {}", cmd.text, super::words_joined(args)).to_ascii_lowercase();
        let ours = text.contains("h0x-core") || text.contains("h0xcore");
        let program = cmd.program.as_str();
        if ours
            && (program == "launchctl" && any_of(args, &["bootout", "unload", "remove", "disable", "kill", "stop"])
                || program == "systemctl" && any_of(args, &["stop", "disable", "mask", "kill"]))
        {
            self.mark(cmd.at, Trait::GuardChange);
        }
        let persists = match program {
            "new-service" => true,
            "pm2" => any_of(args, &["startup"]),
            "osascript" => text.contains("login item") && text.contains("make"),
            "sc" => any_of(args, &["create", "config"]),
            "systemd-run" => args.iter().any(|a| a.text.starts_with("--on-")),
            "crontab" => !any_of(args, &["-l", "-r"]) && (!args.is_empty() || cmd.has_input),
            "at" => !any_of(args, &["-l", "-c", "-d", "-r"]) && (!args.is_empty() || cmd.has_input),
            "schtasks" => any_of(args, &["/create", "//create", "-create"]),
            "register-scheduledtask" => true,
            "launchctl" => any_of(args, &["load", "bootstrap", "submit"]),
            "systemctl" => any_of(args, &["enable"]),
            _ => {
                let key = text.replace('\\', "/");
                (program != "reg" || any_of(args, &["add"]))
                    && (key.contains("currentversion/run") || key.contains("userinitmprlogonscript"))
            }
        };
        if persists {
            self.mark(cmd.at, Trait::Persist);
        }
        self.secret_args(cmd);
    }

    pub(super) fn keychain(&mut self, cmd: &Cmd) -> Flow {
        let verbs = ["find-generic-password", "find-internet-password", "dump-keychain"];
        let mut out = Flow::default();
        if cmd.args.first().is_some_and(|a| verbs.contains(&a.text.as_str())) {
            let mut a = Action::new(Kind::FileRead);
            a.path = Some(self.full("~/Library/Keychains"));
            a.traits.insert(Trait::Secret);
            self.emit(cmd.at, a);
            out.secret = true;
        }
        out
    }
}
