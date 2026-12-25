//! Programs that work somewhere else: download tools, cloud storage, name lookups, containers,
//! WSL and `forfiles`.

use super::Shell;
use super::made::Made;
use super::walk::{Cmd, Input, Walk};
use super::words::{Arg, Flow, holed};
use super::wrappers::{Opts, param, verb_at};
use crate::guard::Trait;

fn lower(args: &[Arg]) -> Vec<String> {
    args.iter().map(|a| a.text.to_ascii_lowercase()).collect()
}

impl Walk<'_> {
    /// certutil, bitsadmin, Start-BitsTransfer and mshta.
    pub(super) fn fetcher(&mut self, cmd: &Cmd) -> Flow {
        let words = lower(&cmd.args);
        let url = cmd.args.iter().position(|a| a.text.contains("://"));
        match cmd.program.as_str() {
            "mshta" | "regsvr32" => {
                if let Some(at) = url {
                    // `/i:http://..`
                    let from = cmd.args[at].text.find("http").unwrap_or(0);
                    self.net(cmd.at, false, &cmd.args[at].tail(from), false);
                    self.mark(cmd.at, Trait::DownloadRun);
                }
            }
            "certutil" if !words.iter().any(|w| w.ends_with("urlcache") || w.ends_with("verifyctl")) => {
                if words.iter().any(|w| w.ends_with("code") || w.ends_with("codehex")) {
                    return self.copy(cmd);
                }
            }
            "start-bitstransfer" => {
                let mut plain = Vec::new();
                let mut upload = false;
                let mut args = cmd.args.iter();
                while let Some(arg) = args.next() {
                    let name = arg.text.to_ascii_lowercase();
                    if param(&name, "-transfertype") {
                        upload = args.next().is_some_and(|v| v.text.to_ascii_lowercase().starts_with("upload"));
                    } else if !name.starts_with('-') {
                        plain.push(arg);
                    }
                }
                let [source, target, ..] = plain.as_slice() else {
                    self.mark(cmd.at, Trait::Unreadable);
                    return Flow::default();
                };
                if upload || target.text.contains("://") {
                    let secret = self.sends_file(cmd.at, source);
                    self.net(cmd.at, true, target, secret);
                } else {
                    self.net(cmd.at, false, source, false);
                    self.save(cmd.at, target);
                }
            }
            _ => {
                if let Some(at) = url {
                    self.net(cmd.at, false, &cmd.args[at], false);
                    if let Some(target) = cmd.args.get(at + 1) {
                        self.save(cmd.at, target);
                    }
                }
            }
        }
        Flow::default()
    }

    /// msiexec, dpkg and others that run the file they are given.
    pub(super) fn installs_file(&mut self, cmd: &Cmd) {
        let fetched = cmd.args.iter().any(|a| a.file_sub && a.flow.download || self.downloaded(&self.full(a.value())));
        if fetched {
            self.mark(cmd.at, Trait::DownloadRun);
        }
        self.secret_args(cmd);
    }

    /// A compiler given downloaded source makes a downloaded program.
    pub(super) fn compiles(&mut self, cmd: &Cmd) {
        if cmd.args.iter().any(|a| self.downloaded(&self.full(a.value()))) {
            let named = cmd.args.iter().position(|a| a.text == "-o").and_then(|at| cmd.args.get(at + 1));
            let path = self.full(named.map_or("a.out", |a| a.value()));
            self.note(path, Made { download: true, ..Made::default() });
        }
        self.secret_args(cmd);
    }

    /// aws, gsutil, az, rclone, gcloud.
    pub(super) fn cloud(&mut self, cmd: &Cmd) -> Flow {
        let words = lower(&cmd.args);
        let has = |w: &str| words.iter().any(|a| a == w);
        let mut out = Flow::default();
        // These print a password or token.
        if has("print-access-token")
            || has("print-identity-token")
            || has("get-login-password")
            || has("get-secret-value")
            || has("get-session-token")
            || has("get-access-token")
            || has("configure") && (has("get") || has("export-credentials"))
        {
            out.secret = true;
            return out;
        }
        let copies = ["cp", "sync", "mv", "copy", "move", "rsync", "upload", "upload-batch"];
        if !copies.iter().any(|c| has(c)) {
            self.secret_args(cmd);
            return out;
        }
        let remote = |a: &Arg| {
            let t = a.text.as_str();
            t.starts_with("s3://")
                || t.starts_with("gs://")
                || cmd.program == "rclone" && t.find(':').is_some_and(|i| i > 1)
        };
        let valued = [
            "--acl",
            "--exclude",
            "--include",
            "--profile",
            "--region",
            "--content-type",
            "--storage-class",
            "--endpoint-url",
            "--cache-control",
            "--output",
        ];
        let plain = Opts::new(&cmd.args, "", &valued).rest;
        if words.iter().any(|w| w.starts_with("public-read")) {
            self.mark(cmd.at, Trait::Publish);
        }
        let Some((target, sources)) = plain.split_last() else { return out };
        let mut secret = cmd.input.secret;
        for source in sources {
            if !remote(source) && self.tainted(&self.full(source.value())) {
                secret |= self.sends_file(cmd.at, source);
            }
        }
        if cmd.program == "az" {
            self.net(cmd.at, true, &Arg::new("https://blob.core.windows.net"), secret);
        } else if remote(target) {
            let url = if target.text.contains("://") {
                target.clone()
            } else {
                Arg::new(format!("ssh://{}", target.text.split(':').next().unwrap_or("")))
            };
            self.net(cmd.at, true, &url, secret);
        }
        out
    }

    /// nslookup, dig, host: a name built from a variable carries it to the name server.
    pub(super) fn name_query(&mut self, cmd: &Cmd) {
        for arg in cmd.args.iter().filter(|a| holed(&a.text) || a.flow.secret) {
            let url = Arg { text: format!("dns://{}", arg.text), real: None, ..arg.clone() };
            self.net(cmd.at, true, &url, arg.key_var || arg.flow.secret);
        }
    }

    /// `docker run -v host:inside image command`: the command reaches the host's folder.
    pub(super) fn mounted(&mut self, cmd: &Cmd, verb: usize) {
        const VALUES: &[&str] = &[
            "-v",
            "--volume",
            "--mount",
            "-e",
            "--env",
            "-p",
            "--publish",
            "--name",
            "-w",
            "--workdir",
            "-u",
            "--user",
            "--network",
            "--entrypoint",
            "--platform",
            "--env-file",
            "-h",
            "--hostname",
            "-m",
            "--memory",
            "--cpus",
        ];
        let mut mounts: Vec<(String, String)> = Vec::new();
        let mut args = cmd.args.iter().skip(verb + 1);
        while let Some(arg) = args.next() {
            let text = arg.text.as_str();
            if matches!(text, "-v" | "--volume" | "--mount") {
                let Some(value) = args.next() else { break };
                let value = value.value();
                let pair = if text == "--mount" {
                    let field =
                        |names: &[&str]| value.split(',').find_map(|f| names.iter().find_map(|n| f.strip_prefix(n)));
                    field(&["source=", "src="]).zip(field(&["target=", "dst=", "destination="]))
                } else {
                    // `C:/x:/y`: the drive's colon is not the separator.
                    let drive =
                        value.starts_with(|c: char| c.is_ascii_alphabetic()) && value.as_bytes().get(1) == Some(&b':');
                    let skip = if drive { 2 } else { 0 };
                    value.get(skip..).and_then(|rest| rest.find(':')).map(|at| {
                        let (from, to) = value.split_at(at + skip);
                        (from, to[1..].split(':').next().unwrap_or(""))
                    })
                };
                if let Some((from, to)) = pair.filter(|(from, to)| !from.is_empty() && !to.is_empty())
                    && mounts.len() < 16
                {
                    mounts.push((from.to_string(), to.to_string()));
                }
            } else if VALUES.contains(&text) {
                args.next();
            } else if !text.starts_with('-') {
                break;
            }
        }
        if mounts.is_empty() {
            return;
        }
        // What follows the image runs inside.
        let inner: Vec<Arg> = args
            .map(|a| {
                let found = mounts.iter().find_map(|(from, to)| {
                    let rest = a.text.strip_prefix(to.as_str())?;
                    (rest.is_empty() || rest.starts_with('/') || to.ends_with('/'))
                        .then(|| format!("{}/{}", from.trim_end_matches('/'), rest.trim_start_matches('/')))
                });
                found.map_or_else(|| a.clone(), Arg::new)
            })
            .collect();
        if !inner.is_empty() {
            self.command(inner, Input::default(), cmd.text, Shell::Posix, cmd.depth + 1);
        }
    }

    pub(super) fn wsl(&mut self, cmd: &Cmd) {
        let values = ["-d", "--distribution", "-u", "--user", "--cd"];
        let at = verb_at(&cmd.args, &values).filter(|_| !cmd.args.iter().any(|a| a.text.starts_with("--list")));
        if let Some(at) = at {
            let inner = cmd.args[at..].to_vec();
            self.command(inner, Input::default(), cmd.text, Shell::Posix, cmd.depth + 1);
        }
    }

    /// `forfiles /p folder /c "command @path"`.
    pub(super) fn forfiles(&mut self, cmd: &Cmd) {
        let words = lower(&cmd.args);
        let after = |name: &str| words.iter().position(|w| w == name).and_then(|at| cmd.args.get(at + 1));
        let Some(code) = after("/c") else { return };
        let folder = after("/p").cloned().unwrap_or_else(|| Arg::new("."));
        let inner = code.text.replace("@path", &folder.text).replace("@file", &format!("{}\\*", folder.text));
        let removes = ["del ", "rd ", "rmdir ", "erase "].iter().any(|w| inner.to_ascii_lowercase().contains(w));
        if removes {
            self.delete(cmd.at, Some(&folder), true, words.iter().any(|w| w == "/m" || w == "/d"));
        } else {
            self.nested(&inner, Shell::Cmd, cmd.depth);
        }
    }

    /// Compress-Archive, ed, sponge and others: the last file named is made from the others.
    pub(super) fn made_from(&mut self, target: &Arg, secret: bool) {
        if !target.blank() {
            let path = self.full(target.value());
            self.note(path, Made { secret, ..Made::default() });
        }
    }
}
