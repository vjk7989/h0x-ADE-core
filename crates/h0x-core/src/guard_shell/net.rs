//! Programs that talk to other machines: what goes out, where to, and what comes back.

use super::made::Made;
use super::paths::{data_in_url, has_secret, host, split_scheme};
use super::walk::{Cmd, Walk, base_name};
use super::words::{Arg, Flow, filled, holed};
use super::wrappers::{Opts, param};
use crate::guard::{Action, Kind, Trait};

/// The header that normally carries a token: using one there is ordinary API use.
fn auth_header(header: &str) -> bool {
    let name = header.split(':').next().unwrap_or("").to_ascii_lowercase();
    ["authorization", "api-key", "apikey", "token", "x-auth", "x-key"].iter().any(|w| name.contains(w))
}

impl Walk<'_> {
    pub(super) fn net(&mut self, at: usize, send: bool, url: &Arg, secret: bool) {
        let mut a = Action::new(if send { Kind::NetSend } else { Kind::NetGet });
        let value = url.value();
        let (_, rest) = split_scheme(value);
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let authority = authority.rsplit('@').next().unwrap_or("");
        let name = if authority.starts_with('[') { authority } else { authority.split(':').next().unwrap_or("") };
        if url.unknown() && (name.is_empty() || holed(name)) {
            a.traits.insert(Trait::Unreadable);
        } else {
            a.host = host(&filled(value));
            if a.host.is_none() {
                return;
            }
        }
        if data_in_url(value) {
            a.traits.insert(Trait::DataInUrl);
        }
        if secret || has_secret(value) || url.flow.secret || url.key_var {
            a.traits.insert(Trait::Secret);
        }
        self.emit(at, a);
    }

    /// A send whose destination can't be read.
    pub(super) fn send_somewhere(&mut self, at: usize, secret: bool) {
        let mut a = Action::new(Kind::NetSend);
        a.traits.insert(Trait::Unreadable);
        if secret {
            a.traits.insert(Trait::Secret);
        }
        self.emit(at, a);
    }

    pub(super) fn sends_file(&mut self, at: usize, file: &Arg) -> bool {
        self.file(at, Kind::FileRead, file);
        !file.blank() && self.tainted(&self.full(file.value()))
    }

    /// A downloader writes `target`.
    pub(super) fn save(&mut self, at: usize, target: &Arg) {
        if !matches!(target.text.as_str(), "" | "-" | "/dev/null") {
            self.note(self.full(target.value()), Made { download: true, ..Made::default() });
            self.file(at, Kind::FileWrite, target);
        }
    }

    pub(super) fn curl(&mut self, cmd: &Cmd) -> Flow {
        const DATA: &[&str] = &[
            "-d",
            "-F",
            "-T",
            "--data",
            "--data-raw",
            "--data-binary",
            "--data-ascii",
            "--data-urlencode",
            "--form",
            "--form-string",
            "--upload-file",
            "--json",
        ];
        const OTHER: &[&str] = &[
            "--request",
            "--output",
            "--header",
            "--user",
            "--user-agent",
            "--referer",
            "--cookie",
            "--cookie-jar",
            "--max-time",
            "--connect-timeout",
            "--proxy",
            "--preproxy",
            "--write-out",
            "--retry",
            "--retry-delay",
            "--retry-max-time",
            "--url",
            "--config",
            "--cacert",
            "--cert",
            "--key",
            "--resolve",
            "--connect-to",
            "--range",
            "--interface",
            "--output-dir",
            "--limit-rate",
        ];
        let opts = Opts::new(&cmd.args, "dFTXoHuAebcKmxwrUDECPQtyYz", &[DATA, OTHER].concat());
        let mut send = opts
            .values(&["-X", "--request"])
            .any(|m| ["post", "put", "patch"].iter().any(|w| m.text.eq_ignore_ascii_case(w)));
        // Whatever an argument carries goes out with the request.
        let mut secret = cmd.input.secret || cmd.args.iter().any(|a| a.flow.secret || has_secret(&a.text));
        for (name, value) in &opts.flags {
            let Some(value) = value else { continue };
            let text = value.text.as_str();
            let usual = match name.as_str() {
                "-u" | "--user" | "-E" | "--cert" | "--key" | "--cacert" | "-o" | "--output" => true,
                "-H" | "--header" => auth_header(text),
                _ => false,
            };
            secret |= value.key_var && !usual;
            if matches!(name.as_str(), "-b" | "--cookie") && !text.contains('=') {
                secret |= self.sends_file(cmd.at, value);
            }
            if !DATA.contains(&name.as_str()) {
                continue;
            }
            send = true;
            let file = match name.as_str() {
                "-T" | "--upload-file" => Some(value.clone()),
                "-F" | "--form" => text.split_once('=').and_then(|(key, v)| {
                    let file = v.strip_prefix(['@', '<'])?;
                    let file = file.split(';').next().unwrap_or(file).trim_matches('"');
                    let from = key.len() + 2 + usize::from(v.get(1..).is_some_and(|r| r.starts_with('"')));
                    Some(Arg { real: None, ..value.tail(from) }).map(|a| Arg { text: file.to_string(), ..a })
                }),
                "--data-raw" | "--form-string" => None,
                "--data-urlencode" => {
                    text.split_once('@').filter(|(k, _)| !k.contains('=')).map(|(k, _)| value.tail(k.len() + 1))
                }
                _ => text.starts_with('@').then(|| value.tail(1)),
            };
            if let Some(file) = file {
                if file.file_sub {
                    secret |= file.flow.secret;
                } else {
                    secret |= self.sends_file(cmd.at, &file);
                }
            }
        }
        for proxy in opts.values(&["-x", "--proxy", "--preproxy"]) {
            let url = match split_scheme(proxy.value()).0 {
                Some(_) => proxy.clone(),
                None => Arg { text: format!("http://{}", proxy.value()), real: None, ..proxy.clone() },
            };
            self.net(cmd.at, send, &url, secret);
        }
        let urls: Vec<&Arg> = opts.rest.iter().chain(opts.values(&["--url"])).collect();
        for url in &urls {
            let value = url.value();
            if value.starts_with("file:") {
                let path = Arg::new(split_scheme(value).1);
                let path = Arg { text: format!("/{}", path.text), ..path };
                self.file(cmd.at, Kind::FileRead, &path);
            } else if split_scheme(value).0.is_none() && host(&filled(value)).is_none() && !url.unknown() {
                // curl takes a bare word as a host.
                self.net(cmd.at, send, &Arg { text: format!("http://{value}"), real: None, ..(*url).clone() }, secret);
            } else {
                self.net(cmd.at, send, url, secret);
            }
        }
        // A config file can name any address and any data.
        if opts.has(&["-K", "--config"]) {
            self.send_somewhere(cmd.at, secret);
            self.mark(cmd.at, Trait::Unreadable);
        }
        let named: Vec<&Arg> = opts.values(&["-o", "--output"]).collect();
        let remote = opts.has(&["-O", "--remote-name"]);
        for target in &named {
            self.save(cmd.at, target);
        }
        if remote {
            for url in &urls {
                let name = base_name(url.value().split(['?', '#']).next().unwrap_or(""));
                self.save(cmd.at, &Arg::new(name));
            }
        }
        let stdout = !remote && named.iter().all(|n| n.text == "-");
        Flow { download: stdout && !urls.is_empty(), ..Flow::default() }
    }

    pub(super) fn wget(&mut self, cmd: &Cmd) -> Flow {
        const DATA: &[&str] = &["--post-data", "--post-file", "--body-data", "--body-file"];
        const OTHER: &[&str] = &[
            "--method",
            "--header",
            "--output-document",
            "--user-agent",
            "--directory-prefix",
            "--password",
            "--user",
        ];
        let opts = Opts::new(&cmd.args, "OoPUetTaiw", &[DATA, OTHER].concat());
        let mut send = opts.values(&["--method"]).any(|m| !m.text.eq_ignore_ascii_case("get"));
        let mut secret = cmd.input.secret || cmd.args.iter().any(|a| a.flow.secret || has_secret(&a.text));
        secret |= opts.values(&["--header"]).any(|h| h.key_var && !auth_header(&h.text));
        for name in DATA {
            for value in opts.values(&[name]) {
                send = true;
                secret |= value.key_var;
                if name.ends_with("file") {
                    secret |= self.sends_file(cmd.at, value);
                }
            }
        }
        for url in &opts.rest {
            self.net(cmd.at, send, url, secret);
        }
        let named: Vec<&Arg> = opts.values(&["-O", "--output-document"]).collect();
        let stdout = named.iter().any(|n| n.text == "-");
        if named.is_empty() && !opts.has(&["--spider"]) {
            let folder = opts.values(&["-P", "--directory-prefix"]).next().map(|f| f.value().to_string());
            for url in &opts.rest {
                let mut name = base_name(url.value().split(['?', '#']).next().unwrap_or(""));
                if let Some(folder) = &folder {
                    name = format!("{folder}/{name}");
                }
                self.note(self.full(&name), Made { download: true, ..Made::default() });
            }
        }
        for target in named {
            self.save(cmd.at, target);
        }
        Flow { download: stdout, ..Flow::default() }
    }

    /// PowerShell's Invoke-WebRequest and Invoke-RestMethod.
    pub(super) fn web_cmdlet(&mut self, cmd: &Cmd) -> Flow {
        let mut url = None;
        let mut send = false;
        let mut secret = cmd.input.secret || cmd.args.iter().any(|a| a.flow.secret || has_secret(&a.text));
        let mut saved = false;
        let mut splat = false;
        let mut args = cmd.args.iter();
        while let Some(arg) = args.next() {
            let name = arg.text.to_ascii_lowercase();
            if name.starts_with('@') && name.len() > 1 {
                splat = true;
                continue;
            }
            if !name.starts_with('-') {
                url.get_or_insert(arg);
                continue;
            }
            if ["-usebasicparsing", "-skipcertificatecheck", "-useb"].iter().any(|n| param(&name, n)) {
                continue;
            }
            let Some(value) = args.next() else { break };
            if param(&name, "-uri") {
                url = Some(value);
            } else if param(&name, "-method") {
                send |= ["post", "put", "patch"].iter().any(|w| value.text.eq_ignore_ascii_case(w));
            } else if param(&name, "-body") || param(&name, "-form") {
                send = true;
                secret |= value.key_var;
            } else if param(&name, "-infile") {
                send = true;
                secret |= self.sends_file(cmd.at, value);
            } else if param(&name, "-outfile") {
                saved = true;
                self.save(cmd.at, value);
            }
        }
        if splat {
            self.send_somewhere(cmd.at, secret);
            self.mark(cmd.at, Trait::Unreadable);
        }
        if let Some(url) = url {
            self.net(cmd.at, send, url, secret);
        }
        Flow { download: !saved && url.is_some(), ..Flow::default() }
    }

    pub(super) fn httpie(&mut self, cmd: &Cmd) -> Flow {
        let opts = Opts::new(&cmd.args, "oaA", &["--output", "--auth", "--auth-type"]);
        let mut rest = opts.rest.iter().peekable();
        let method = rest.next_if(|a| !a.text.is_empty() && a.text.chars().all(|c| c.is_ascii_uppercase()));
        let Some(url) = rest.next() else { return Flow::default() };
        let mut send = method.is_some_and(|m| matches!(m.text.as_str(), "POST" | "PUT" | "PATCH")) || cmd.has_input;
        let mut secret = cmd.input.secret;
        for item in rest {
            let text = item.text.as_str();
            if let Some((key, _)) = text.split_once('@') {
                send = true;
                secret |= self.sends_file(cmd.at, &item.tail(key.len() + 1));
            } else if text.contains('=') && !text.contains("==") {
                send = true;
                secret |= item.key_var;
            }
            secret |= has_secret(text) || item.flow.secret;
        }
        self.net(cmd.at, send, url, secret);
        Flow { download: true, ..Flow::default() }
    }

    fn machine(&mut self, at: usize, send: bool, target: &Arg, secret: bool) {
        let value = target.value();
        let name = value.rsplit('@').next().unwrap_or("");
        let name = if name.matches(':').count() == 1 { name.split(':').next().unwrap_or("") } else { name };
        let url = Arg { text: format!("ssh://{name}"), real: None, ..target.clone() };
        self.net(at, send, &url, secret);
    }

    /// nc, telnet, ssh, ftp: the first plain argument is the machine.
    pub(super) fn connect(&mut self, cmd: &Cmd) {
        let ssh = cmd.program == "ssh";
        let values = if ssh { "bcDEeFiIJLlmoOpQRSWwB" } else { "wpsxXiqbPoec" };
        let opts = Opts::new(&cmd.args, values, &[]);
        if !ssh && opts.has(&["-l"]) {
            return;
        }
        // Only the machine: what follows ssh's host runs over there.
        if let Some((target, rest)) = opts.rest.split_first() {
            let secret = cmd.input.secret || rest.iter().any(|a| a.key_var || a.flow.secret || has_secret(&a.text));
            self.machine(cmd.at, cmd.has_input, target, secret);
        }
    }

    /// `socat - TCP:host:port` and `openssl s_client -connect host:port`.
    pub(super) fn tunnel(&mut self, cmd: &Cmd) -> bool {
        let target = if cmd.program == "socat" {
            cmd.args.iter().find_map(|a| {
                let (kind, rest) = a.text.split_once(':')?;
                let net = ["tcp", "udp", "openssl", "ssl"].iter().any(|k| kind.to_ascii_lowercase().starts_with(k));
                (net && !kind.to_ascii_lowercase().contains("listen")).then(|| a.tail(a.text.len() - rest.len()))
            })
        } else {
            let connect = cmd.args.iter().position(|a| a.text == "-connect");
            connect.and_then(|at| cmd.args.get(at + 1)).cloned()
        };
        let Some(target) = target else { return cmd.program == "socat" };
        let target = Arg { text: target.value().split(',').next().unwrap_or("").to_string(), real: None, ..target };
        self.machine(cmd.at, true, &target, cmd.input.secret);
        true
    }

    pub(super) fn copy_remote(&mut self, cmd: &Cmd) {
        let values = if cmd.program == "scp" { "cFiJloPSX" } else { "eBfMT" };
        let opts = Opts::new(&cmd.args, values, &["--exclude", "--include", "--rsh", "--port"]);
        // `host:path` or a URL; `C:/x` is a local Windows path.
        let remote = |a: &Arg| {
            if let (Some(_), rest) = split_scheme(&a.text) {
                return rest.split('/').next().map(str::to_string);
            }
            let (head, _) = a.text.split_once(':')?;
            (head.len() > 1 && !head.contains(['/', '\\'])).then(|| head.to_string())
        };
        let Some((target, sources)) = opts.rest.split_last() else { return };
        let mirror = cmd.args.iter().any(|a| a.text.starts_with("--delete"));
        let mut secret = cmd.input.secret;
        for source in sources {
            match remote(source) {
                Some(name) => self.machine(cmd.at, false, &Arg::new(name), false),
                None => secret |= self.sends_file(cmd.at, source),
            }
        }
        match remote(target) {
            Some(name) => self.machine(cmd.at, true, &Arg { text: name, real: None, ..target.clone() }, secret),
            None => {
                // `--delete` empties the target of what the source lacks.
                if mirror {
                    self.delete(cmd.at, Some(target), true, false);
                }
                if cmd.program == "rsync" {
                    self.spill(cmd.at, target);
                } else {
                    self.file(cmd.at, Kind::FileWrite, target);
                }
            }
        }
    }
}
