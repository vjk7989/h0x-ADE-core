//! The agent security proxy (safeagents): setting, binary lookup, command line,
//! output parsing and the choice of upstream. All pure; nothing is spawned here.

use crate::config::Config;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Off,
    Log,
    Block,
}

/// Exactly "log" or "block"; everything else is off.
pub fn mode(config: &Config) -> Mode {
    match config.safe_agents.as_deref() {
        Some("log") => Mode::Log,
        Some("block") => Mode::Block,
        _ => Mode::Off,
    }
}

/// An environment value; names are case-insensitive on Windows.
fn var<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    if cfg!(windows) {
        env.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    } else {
        env.get(key).map(String::as_str)
    }
}

/// Where the proxy is installed, in order: `UV_TOOL_BIN_DIR`, `XDG_BIN_HOME`,
/// `~/.local/bin`, then `PATH`. Only absolute folders count: an empty or relative
/// entry would resolve against the current folder (binary planting).
pub fn find_binary(env: &HashMap<String, String>, home: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let name = if cfg!(windows) { "safeagents.exe" } else { "safeagents" };
    let dir = |k: &str| var(env, k).map(PathBuf::from);
    let first = [dir("UV_TOOL_BIN_DIR"), dir("XDG_BIN_HOME"), Some(home.join(".local").join("bin"))];
    let path = var(env, "PATH").map(|p| std::env::split_paths(p).collect::<Vec<_>>()).unwrap_or_default();
    first.into_iter().flatten().chain(path).filter(|d| d.is_absolute()).map(|d| d.join(name)).find(|p| exists(p))
}

pub fn default_journal(home: &Path) -> PathBuf {
    home.join(".safeagents").join("hyperox-calls.jsonl")
}

/// Arguments after the binary name. `--log-only` only in `Log` mode; `None` when off.
pub fn start_args(upstream: &str, addr: &str, mode: Mode, journal: &Path) -> Option<Vec<String>> {
    if mode == Mode::Off {
        return None;
    }
    let mut args = vec!["start".to_string(), upstream.to_string(), addr.to_string()];
    if mode == Mode::Log {
        args.push("--log-only".into());
    }
    args.push("--journal".into());
    args.push(journal.display().to_string());
    Some(args)
}

#[derive(Debug, PartialEq)]
pub struct Started {
    pub id: u32,
    pub listen: String,
    pub upstream: String,
}

#[derive(Debug, PartialEq)]
pub struct Proxy {
    pub id: u32,
    pub pid: u32,
    pub listen: String,
    pub upstream: String,
    /// Local time, `YYYY-MM-DD HH:MM:SS`.
    pub started: String,
    /// What follows the time: `--journal PATH`, `--log-only`, ...
    pub options: String,
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    /// `safeagents: ADDR is already in use`
    InUse(String),
    /// `safeagents: no proxy N is running`
    NoProxy(u32),
}

/// `ID  LISTEN -> UPSTREAM  (log: PATH)`
pub fn parse_start(out: &str) -> Option<Started> {
    out.lines().find_map(|line| {
        let t: Vec<&str> = line.split_whitespace().collect();
        let [id, listen, "->", upstream, "(log:", ..] = t[..] else { return None };
        Some(Started { id: id.parse().ok()?, listen: url(listen)?, upstream: url(upstream)? })
    })
}

/// One line per proxy; `no proxies running` is an empty list.
pub fn parse_ls(out: &str) -> Option<Vec<Proxy>> {
    let lines: Vec<&str> = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines == ["no proxies running"] {
        return Some(Vec::new());
    }
    if lines.is_empty() {
        return None;
    }
    lines.into_iter().map(ls_line).collect()
}

fn ls_line(line: &str) -> Option<Proxy> {
    let t: Vec<&str> = line.split_whitespace().collect();
    let [id, "pid", pid, listen, "->", upstream, "started", date, time, ..] = t[..] else { return None };
    let started = format!("{date} {time}");
    let options = line.split_once(date)?.1.trim_start().strip_prefix(time)?.trim().to_string();
    Some(Proxy {
        id: id.parse().ok()?,
        pid: pid.parse().ok()?,
        listen: url(listen)?,
        upstream: url(upstream)?,
        started,
        options,
    })
}

/// `stopped ID  LISTEN -> UPSTREAM`
pub fn parse_stop(out: &str) -> Option<Started> {
    out.lines().find_map(|line| {
        let t: Vec<&str> = line.split_whitespace().collect();
        let ["stopped", id, listen, "->", upstream] = t[..] else { return None };
        Some(Started { id: id.parse().ok()?, listen: url(listen)?, upstream: url(upstream)? })
    })
}

/// The `safeagents: …` error lines we act on.
pub fn parse_failure(out: &str) -> Option<Failure> {
    out.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("safeagents: ")?;
        if let Some(addr) = rest.strip_suffix(" is already in use") {
            return (!addr.is_empty()).then(|| Failure::InUse(addr.to_string()));
        }
        let id = rest.strip_prefix("no proxy ")?.strip_suffix(" is running")?;
        Some(Failure::NoProxy(id.parse().ok()?))
    })
}

fn url(s: &str) -> Option<String> {
    (s.starts_with("http://") || s.starts_with("https://")).then(|| s.to_string())
}

#[derive(Debug, PartialEq)]
pub enum Upstream {
    /// Start a proxy in front of this URL.
    Route(String),
    /// The URL is already one of our proxies.
    Reuse(String),
    /// The user's setup is not ours to redirect.
    Skip(String),
}

/// Where an agent's API calls go today. `owned` are the listen URLs of our own proxies.
pub fn upstream(env: &HashMap<String, String>, home: &Path, cwd: &Path, owned: &[String]) -> Upstream {
    for key in ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY"] {
        if var(env, key).is_some_and(truthy) {
            return Upstream::Skip(format!("{key} is set"));
        }
    }
    let files = [
        home.join(".claude").join("settings.json"),
        cwd.join(".claude").join("settings.json"),
        cwd.join(".claude").join("settings.local.json"),
    ];
    for file in files {
        if settings_sets_base_url(&file) {
            return Upstream::Skip(format!("{} sets ANTHROPIC_BASE_URL", file.display()));
        }
    }
    let base = var(env, "ANTHROPIC_BASE_URL").map(|v| v.trim().trim_end_matches('/')).filter(|v| !v.is_empty());
    let base = base.unwrap_or("https://api.anthropic.com").to_string();
    let lower = base.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Upstream::Skip("ANTHROPIC_BASE_URL is not an http(s) URL".into());
    }
    let key = origin_lowercased(&base);
    if owned.iter().any(|o| origin_lowercased(o.trim_end_matches('/')) == key) {
        Upstream::Reuse(base)
    } else {
        Upstream::Route(base)
    }
}

/// The URL with scheme and host in lower case; the path keeps its case.
fn origin_lowercased(url: &str) -> String {
    let start = url.find("://").map_or(0, |i| i + 3);
    let end = url[start..].find('/').map_or(url.len(), |i| start + i);
    format!("{}{}", url[..end].to_ascii_lowercase(), &url[end..])
}

fn truthy(v: &str) -> bool {
    !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false" | "no" | "off")
}

fn settings_sets_base_url(file: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(file) else { return false };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else { return false };
    json.get("env").and_then(|e| e.get("ANTHROPIC_BASE_URL")).is_some_and(|v| !v.is_null())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/safeagents").join(name);
        std::fs::read_to_string(p).unwrap()
    }

    fn cfg(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn mode_is_exact_and_never_fails_the_config() {
        assert_eq!(mode(&cfg("")), Mode::Off);
        assert_eq!(mode(&cfg("safe_agents = \"log\"")), Mode::Log);
        assert_eq!(mode(&cfg("safe_agents = \"block\"")), Mode::Block);
        for bad in ["\"\"", "\"LOG\"", "\"yes\"", "true", "5", "[1]", "{a = 1}"] {
            assert_eq!(mode(&cfg(&format!("safe_agents = {bad}"))), Mode::Off, "{bad}");
        }
        assert_eq!(cfg("safe_agents = 5\nnotes = false").notes, Some(false));
    }

    #[test]
    fn binary_lookup_order() {
        let home = abs("home");
        let home = home.as_path();
        let name = if cfg!(windows) { "safeagents.exe" } else { "safeagents" };
        let at = |d: &str| abs(d).join(name);
        let all = |_: &Path| true;
        let (uv, xdg, p1) =
            (abs("uv").display().to_string(), abs("xdg").display().to_string(), abs("p1").display().to_string());
        let e = env(&[("UV_TOOL_BIN_DIR", &uv), ("XDG_BIN_HOME", &xdg), ("PATH", &p1)]);
        assert_eq!(find_binary(&e, home, all), Some(at("uv")));
        let only = |want: PathBuf| move |p: &Path| p == want;
        assert_eq!(find_binary(&e, home, only(at("xdg"))), Some(at("xdg")));
        assert_eq!(
            find_binary(&e, home, only(home.join(".local/bin").join(name))),
            Some(home.join(".local/bin").join(name))
        );
        assert_eq!(find_binary(&e, home, only(at("p1"))), Some(at("p1")));
        assert_eq!(find_binary(&e, home, |_| false), None);
        // empty variables are unset
        let e = env(&[("UV_TOOL_BIN_DIR", ""), ("XDG_BIN_HOME", &xdg)]);
        assert_eq!(find_binary(&e, home, all), Some(at("xdg")));
        // relative values are ignored
        let e = env(&[("UV_TOOL_BIN_DIR", "uv"), ("XDG_BIN_HOME", "xdg")]);
        assert_eq!(find_binary(&e, home, all), Some(home.join(".local/bin").join(name)));
        assert_eq!(find_binary(&HashMap::new(), home, all), Some(home.join(".local/bin").join(name)));
    }

    #[test]
    fn start_arguments() {
        let j = default_journal(Path::new("h"));
        assert!(j.ends_with("hyperox-calls.jsonl") && j.to_string_lossy().contains(".safeagents"));
        let j = Path::new("j.jsonl");
        assert_eq!(
            start_args("http://u", "127.0.0.1:1", Mode::Block, j).unwrap(),
            ["start", "http://u", "127.0.0.1:1", "--journal", "j.jsonl"]
        );
        assert_eq!(
            start_args("http://u", "127.0.0.1:1", Mode::Log, j).unwrap(),
            ["start", "http://u", "127.0.0.1:1", "--log-only", "--journal", "j.jsonl"]
        );
        assert_eq!(start_args("http://u", "127.0.0.1:1", Mode::Off, j), None);
    }

    #[test]
    fn parses_start() {
        let s = parse_start(&fixture("start.txt")).unwrap();
        assert_eq!(
            s,
            Started { id: 1, listen: "http://127.0.0.1:18788".into(), upstream: "http://127.0.0.1:18081".into() }
        );
        assert_eq!(parse_start(&fixture("start-log-only.txt")).unwrap().listen, "http://127.0.0.1:18787");
        for junk in
            ["", "hello", "x  http://a -> http://b  (log: z)", &fixture("start-port-busy.txt"), &fixture("ls.txt")]
        {
            assert_eq!(parse_start(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn parses_ls() {
        assert_eq!(parse_ls(&fixture("ls-empty.txt")), Some(vec![]));
        let one = parse_ls(&fixture("ls.txt")).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!((one[0].id, one[0].pid), (1, 17508));
        assert_eq!(one[0].listen, "http://127.0.0.1:18788");
        assert_eq!(one[0].upstream, "http://127.0.0.1:18081");
        assert_eq!(one[0].started, "2026-12-12 22:17:49");
        assert!(one[0].options.starts_with("--journal G:"));
        let two = parse_ls(&fixture("ls-two.txt")).unwrap();
        assert_eq!(two.iter().map(|p| p.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(two[1].options, "--log-only");
        for junk in ["", "\r\n", "nonsense", "1 pid x http://a -> http://b started d t", &fixture("start.txt")] {
            assert_eq!(parse_ls(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn parses_stop_and_failures() {
        let s = parse_stop(&fixture("stop.txt")).unwrap();
        assert_eq!((s.id, s.listen.as_str()), (1, "http://127.0.0.1:18788"));
        assert_eq!(parse_stop(&fixture("stop-unknown.txt")), None);
        assert_eq!(parse_stop("stopped"), None);
        assert_eq!(parse_failure(&fixture("stop-unknown.txt")), Some(Failure::NoProxy(99)));
        assert_eq!(parse_failure(&fixture("start-port-busy.txt")), Some(Failure::InUse("127.0.0.1:18788".into())));
        assert_eq!(parse_failure(&fixture("stop.txt")), None);
        assert_eq!(parse_failure("safeagents: no proxy x is running"), None);
    }

    struct Dirs {
        home: PathBuf,
        cwd: PathBuf,
    }

    fn dirs(tag: &str) -> Dirs {
        let root = std::env::temp_dir().join(format!("h0x-safeagents-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let d = Dirs { home: root.join("home"), cwd: root.join("cwd") };
        std::fs::create_dir_all(d.home.join(".claude")).unwrap();
        std::fs::create_dir_all(d.cwd.join(".claude")).unwrap();
        d
    }

    #[test]
    fn upstream_default_trim_and_reuse() {
        let d = dirs("plain");
        let up = |e: &[(&str, &str)], owned: &[String]| upstream(&env(e), &d.home, &d.cwd, owned);
        assert_eq!(up(&[], &[]), Upstream::Route("https://api.anthropic.com".into()));
        assert_eq!(up(&[("ANTHROPIC_BASE_URL", "")], &[]), Upstream::Route("https://api.anthropic.com".into()));
        assert_eq!(up(&[("ANTHROPIC_BASE_URL", "http://gw:1/x//")], &[]), Upstream::Route("http://gw:1/x".into()));
        let own = ["http://127.0.0.1:18788".to_string()];
        assert_eq!(
            up(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:18788/")], &own),
            Upstream::Reuse("http://127.0.0.1:18788".into())
        );
        assert_eq!(
            up(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:18789")], &own),
            Upstream::Route("http://127.0.0.1:18789".into())
        );
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    #[test]
    fn upstream_skips_for_the_users_own_setup() {
        let d = dirs("skip");
        let write = |p: PathBuf, text: &str| std::fs::write(p, text).unwrap();
        let skip = |e: &[(&str, &str)]| matches!(upstream(&env(e), &d.home, &d.cwd, &[]), Upstream::Skip(_));
        for key in ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY"] {
            assert!(skip(&[(key, "1")]), "{key}");
            assert!(skip(&[(key, "true")]), "{key}");
            assert!(!skip(&[(key, "0")]), "{key}");
            assert!(!skip(&[(key, "")]), "{key}");
        }
        let files = [
            d.home.join(".claude/settings.json"),
            d.cwd.join(".claude/settings.json"),
            d.cwd.join(".claude/settings.local.json"),
        ];
        for f in &files {
            write(f.clone(), "{ not json");
            assert!(!skip(&[]), "malformed is ignored");
            write(f.clone(), r#"{"env":{"OTHER":"x"}}"#);
            assert!(!skip(&[]));
            write(f.clone(), r#"{"env":{"ANTHROPIC_BASE_URL":"http://x"}}"#);
            assert!(skip(&[]), "{}", f.display());
            std::fs::remove_file(f).unwrap();
        }
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    // ---- edge cases (test writer, SA-1) ----

    const SEP: &str = if cfg!(windows) { ";" } else { ":" };
    const EXE: &str = if cfg!(windows) { "safeagents.exe" } else { "safeagents" };

    /// An absolute directory on this OS: `C:\<dir>` or `/<dir>`.
    fn abs(dir: &str) -> PathBuf {
        PathBuf::from(if cfg!(windows) { format!(r"C:\{dir}") } else { format!("/{dir}") })
    }

    #[test]
    fn safe_agents_of_any_other_type_or_spelling_is_off_and_the_rest_still_loads() {
        for text in [
            "safe_agents = 0",
            "safe_agents = -1",
            "safe_agents = 1.5",
            "safe_agents = nan",
            "safe_agents = false",
            "safe_agents = true",
            "safe_agents = []",
            "safe_agents = [\"log\"]",
            "safe_agents = {}",
            "safe_agents = { mode = \"log\" }",
            "safe_agents = 1979-05-27T07:32:00Z",
            "[safe_agents]\nmode = \"block\"",
            "safe_agents = \" log \"",
            "safe_agents = \"Log\"",
            "safe_agents = \"BLOCK\"",
            "safe_agents = \"log\\n\"",
            "safe_agents = \"off\"",
            "safe_agents = \"logblock\"",
            "[bridge]\nsafe_agents = \"block\"",
        ] {
            let c = toml::from_str::<Config>(&format!("notes = false\n{text}"))
                .unwrap_or_else(|e| panic!("{text:?} failed the config: {e}"));
            assert_eq!(mode(&c), Mode::Off, "{text:?}");
            assert_eq!(c.notes, Some(false), "{text:?}");
        }
        // other TOML string forms are still strings
        assert_eq!(mode(&cfg("safe_agents = 'block'")), Mode::Block);
        assert_eq!(mode(&cfg("safe_agents = \"\"\"log\"\"\"")), Mode::Log);
    }

    #[test]
    fn a_duplicate_safe_agents_key_is_a_toml_error_not_a_silent_pick() {
        assert!(toml::from_str::<Config>("safe_agents = \"log\"\nsafe_agents = \"block\"").is_err());
        assert!(toml::from_str::<Config>("safe_agents = 5\nsafe_agents = \"block\"").is_err());
    }

    #[test]
    fn config_load_from_a_crlf_file_survives_a_wrong_type() {
        let d = dirs("load");
        let f = d.home.join("config.toml");
        std::fs::write(&f, "safe_agents = [1, 2]\r\nnotes = false\r\n").unwrap();
        let Ok(c) = crate::config::load(&f) else { panic!("a wrong safe_agents type failed the config") };
        assert_eq!((mode(&c), c.notes), (Mode::Off, Some(false)));
        std::fs::write(&f, "safe_agents = \"block\"\r\n").unwrap();
        let Ok(c) = crate::config::load(&f) else { panic!("load") };
        assert_eq!(mode(&c), Mode::Block);
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    /// Binary planting (ADR, cloudflared REM-3b): an empty or relative PATH entry
    /// resolves against the current folder and must never be used.
    #[test]
    fn binary_lookup_never_uses_an_empty_or_relative_path_entry() {
        let home = abs("home");
        let good = abs("Program Files").join("sa bin");
        let path = format!("{SEP}rel{SEP}.{SEP}{}{SEP}", good.display());
        let e = env(&[("PATH", path.as_str())]);
        let relative_or_good = |p: &Path| p.is_relative() || p == good.join(EXE);
        assert_eq!(find_binary(&e, &home, relative_or_good), Some(good.join(EXE)));
        assert_eq!(find_binary(&e, &home, |p: &Path| p.is_relative()), None);
        let only_bad = format!("{SEP}{SEP}.{SEP}..{SEP}bin");
        let e = env(&[("PATH", only_bad.as_str())]);
        assert_eq!(find_binary(&e, &home, |p: &Path| p.is_relative()), None);
    }

    #[test]
    fn binary_lookup_with_spaces_and_non_ascii_dirs() {
        let home = abs("Users").join("Jöhn Dœ 名前");
        let local = home.join(".local").join("bin").join(EXE);
        let e = env(&[("UV_TOOL_BIN_DIR", ""), ("XDG_BIN_HOME", ""), ("PATH", "")]);
        let found = find_binary(&e, &home, |p: &Path| p == local);
        assert_eq!(found, Some(local));
        let uv = abs("uv tools ü");
        let uvs = uv.display().to_string();
        let e = env(&[("UV_TOOL_BIN_DIR", uvs.as_str())]);
        assert_eq!(find_binary(&e, &home, |_: &Path| true), Some(uv.join(EXE)));
        assert_eq!(find_binary(&e, &home, |_: &Path| false), None);
    }

    #[test]
    fn every_candidate_is_named_for_this_os_and_tried_in_order() {
        let home = abs("home");
        let (uv, xdg, p1, p2) = (abs("uv"), abs("xdg"), abs("p 1"), abs("p2"));
        let path = format!("{}{SEP}{}", p1.display(), p2.display());
        let (uvs, xdgs) = (uv.display().to_string(), xdg.display().to_string());
        let e = env(&[("UV_TOOL_BIN_DIR", uvs.as_str()), ("XDG_BIN_HOME", xdgs.as_str()), ("PATH", path.as_str())]);
        let seen = std::cell::RefCell::new(Vec::new());
        let found = find_binary(&e, &home, |p: &Path| {
            seen.borrow_mut().push(p.to_path_buf());
            false
        });
        assert_eq!(found, None);
        let want: Vec<PathBuf> =
            [uv, xdg, home.join(".local").join("bin"), p1, p2].iter().map(|d| d.join(EXE)).collect();
        assert_eq!(seen.into_inner(), want);
    }

    #[cfg(windows)]
    #[test]
    fn windows_finds_an_upper_case_exe_in_a_real_folder() {
        let d = dirs("exe");
        let dir = d.home.join("bin dir ü");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SAFEAGENTS.EXE"), b"").unwrap();
        let p = dir.display().to_string();
        let e = env(&[("PATH", p.as_str())]);
        assert_eq!(find_binary(&e, &d.cwd, |q: &Path| q.is_file()), Some(dir.join("safeagents.exe")));
        // no extension-less file is ever a candidate on Windows
        assert_eq!(find_binary(&e, &d.cwd, |q: &Path| q.extension().is_none()), None);
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    /// Windows environment names are case-insensitive; `std::env::vars()` there
    /// usually yields `Path`, not `PATH`.
    #[cfg(windows)]
    #[test]
    fn windows_env_names_are_case_insensitive() {
        let dir = abs("tools");
        let p = dir.display().to_string();
        let e = env(&[("Path", p.as_str())]);
        assert_eq!(find_binary(&e, &abs("home"), |q: &Path| q == dir.join(EXE)), Some(dir.join(EXE)));
        let d = dirs("wincase");
        let e = env(&[("Claude_Code_Use_Bedrock", "1")]);
        assert!(matches!(upstream(&e, &d.home, &d.cwd, &[]), Upstream::Skip(_)));
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    #[test]
    fn start_args_keep_a_journal_path_with_spaces_as_one_argument() {
        let home = abs("Users").join("Jöhn Dœ");
        let j = default_journal(&home);
        assert_eq!(j, home.join(".safeagents").join("hyperox-calls.jsonl"));
        let js = j.display().to_string();
        assert_eq!(
            start_args("https://gw/v1", "[::1]:0", Mode::Block, &j).unwrap(),
            ["start", "https://gw/v1", "[::1]:0", "--journal", js.as_str()]
        );
        assert_eq!(
            start_args("https://gw/v1", "[::1]:0", Mode::Log, &j).unwrap(),
            ["start", "https://gw/v1", "[::1]:0", "--log-only", "--journal", js.as_str()]
        );
    }

    #[test]
    fn parse_start_edges() {
        let line = "12  http://[::1]:18788 -> https://gw/v1  (log: C:\\Users\\Jöhn Dœ\\.safeagents\\run\\12.log)\r\n";
        assert_eq!(
            parse_start(line),
            Some(Started { id: 12, listen: "http://[::1]:18788".into(), upstream: "https://gw/v1".into() })
        );
        let with_trailer = format!("{}rc=0\n", fixture("start.txt"));
        assert_eq!(parse_start(&with_trailer).map(|s| s.id), Some(1));
        for junk in [
            "\r\n",
            "rc=0",
            "1 http://a->http://b (log: x)",
            "-1  http://a -> http://b  (log: x)",
            "4294967296  http://a -> http://b  (log: x)",
            "1  ftp://a -> http://b  (log: x)",
            "1  http://a -> b  (log: x)",
            "1  http://a -> http://b",
        ] {
            assert_eq!(parse_start(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn parse_ls_edges() {
        let out = "  12    pid   4242    http://[::1]:18788   ->   https://gw/v1    started 2026-12-12 22:17:49    \
                   --journal C:\\Users\\Jöhn Dœ\\calls.jsonl  \r\n\r\n\
                   3 pid 7 http://127.0.0.1:1 -> http://127.0.0.1:2 started 2026-12-12 22:18:11   \r\n";
        let ps = parse_ls(out).unwrap();
        assert_eq!(ps.len(), 2);
        assert_eq!(
            ps[0],
            Proxy {
                id: 12,
                pid: 4242,
                listen: "http://[::1]:18788".into(),
                upstream: "https://gw/v1".into(),
                started: "2026-12-12 22:17:49".into(),
                options: "--journal C:\\Users\\Jöhn Dœ\\calls.jsonl".into(),
            }
        );
        assert_eq!((ps[1].id, ps[1].pid, ps[1].options.as_str()), (3, 7, ""));
        let tabbed = "1\tpid\t5\thttp://a\t->\thttp://b\tstarted\t2026-12-12 22:17:49\t--log-only";
        assert_eq!(parse_ls(tabbed).unwrap()[0].options, "--log-only");
        assert_eq!(parse_ls("  no proxies running  \r\n\r\n"), Some(vec![]));
        // one line that is not a proxy rejects the whole listing
        let junk: [String; 9] = [
            format!("{}rc=0\n", fixture("ls.txt")),
            format!("{}rc=0\n", fixture("ls-empty.txt")),
            format!("{}{}", fixture("ls-empty.txt"), fixture("ls.txt")),
            "no proxies running\r\nno proxies running".into(),
            "\r\n\r\n".into(),
            "4294967296 pid 1 http://a -> http://b started d t".into(),
            "1 pid -5 http://a -> http://b started d t".into(),
            "1 pid 5 http://a -> b started d t".into(),
            "1 pid 5 http://a -> http://b started 2026-12-12".into(),
        ];
        for j in junk {
            assert_eq!(parse_ls(&j), None, "{j:?}");
        }
    }

    #[test]
    fn parse_stop_and_failure_edges() {
        assert_eq!(
            parse_stop("stopped 12  http://[::1]:1 -> https://gw/v1\r\nrc=0\n"),
            Some(Started { id: 12, listen: "http://[::1]:1".into(), upstream: "https://gw/v1".into() })
        );
        for junk in [
            "",
            "\r\n",
            "rc=0",
            "stopped x  http://a -> http://b",
            "stopped 1  http://a -> http://b  extra",
            "Stopped 1  http://a -> http://b",
            "stopped 1 http://a->http://b",
        ] {
            assert_eq!(parse_stop(junk), None, "{junk:?}");
        }
        assert_eq!(
            parse_failure("  safeagents: [::1]:18788 is already in use  \r\nrc=1\n"),
            Some(Failure::InUse("[::1]:18788".into()))
        );
        assert_eq!(parse_failure("safeagents: no proxy 123 is running\r\n"), Some(Failure::NoProxy(123)));
        for junk in [
            "",
            "\r\n",
            "rc=1",
            "safeagents:no proxy 1 is running",
            "error: no proxy 1 is running",
            "safeagents: no proxy -1 is running",
            "safeagents: no proxy 4294967296 is running",
            "safeagents: something else",
        ] {
            assert_eq!(parse_failure(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn upstream_env_value_edges() {
        let d = dirs("edges");
        let up = |v: &str, owned: &[String]| upstream(&env(&[("ANTHROPIC_BASE_URL", v)]), &d.home, &d.cwd, owned);
        let default = Upstream::Route("https://api.anthropic.com".into());
        for blank in [" ", "\t", " \r\n"] {
            assert_eq!(up(blank, &[]), default, "{blank:?}");
        }
        assert_eq!(up("https://gw/v1", &[]), Upstream::Route("https://gw/v1".into()));
        assert_eq!(up(" https://gw/v1/ ", &[]), Upstream::Route("https://gw/v1".into()));
        assert_eq!(up("HTTPS://GW.example/V1", &[]), Upstream::Route("HTTPS://GW.example/V1".into()));
        let own = ["http://127.0.0.1:18788/".to_string()];
        assert_eq!(up("http://127.0.0.1:18788", &own), Upstream::Reuse("http://127.0.0.1:18788".into()));
        assert_eq!(up("http://127.0.0.1:18788/", &own), Upstream::Reuse("http://127.0.0.1:18788".into()));
        assert_eq!(up("http://127.0.0.1:18788/v1", &own), Upstream::Route("http://127.0.0.1:18788/v1".into()));
        assert_eq!(up("http://127.0.0.1:1878", &own), Upstream::Route("http://127.0.0.1:1878".into()));
        // an empty owned entry never makes the default "ours"
        assert_eq!(upstream(&HashMap::new(), &d.home, &d.cwd, &[String::new()]), default);
        // folders that do not exist are no settings
        let none = d.home.join("missing");
        assert_eq!(upstream(&HashMap::new(), &none, &none, &[]), default);
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    #[test]
    fn cloud_provider_flags_follow_truthy_values() {
        let d = dirs("truthy");
        let skip = |k: &str, v: &str| matches!(upstream(&env(&[(k, v)]), &d.home, &d.cwd, &[]), Upstream::Skip(_));
        for key in ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY"] {
            for off in ["0", "false", "FALSE", "False", " 0 ", "no", "NO", "off", "Off", " ", ""] {
                assert!(!skip(key, off), "{key}={off:?}");
            }
            for on in [" 1 ", "1", "TRUE", "yes", "on"] {
                assert!(skip(key, on), "{key}={on:?}");
            }
        }
        // the flag wins even over a base URL that is already ours
        let e = env(&[("CLAUDE_CODE_USE_VERTEX", "1"), ("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")]);
        assert!(matches!(upstream(&e, &d.home, &d.cwd, &["http://127.0.0.1:1".to_string()]), Upstream::Skip(_)));
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    #[test]
    fn settings_file_edges() {
        let d = dirs("settings Jö 名");
        let skip = || matches!(upstream(&HashMap::new(), &d.home, &d.cwd, &[]), Upstream::Skip(_));
        let files = [
            d.home.join(".claude").join("settings.json"),
            d.cwd.join(".claude").join("settings.json"),
            d.cwd.join(".claude").join("settings.local.json"),
        ];
        for f in &files {
            // a directory where the file should be is no setting, and no panic
            std::fs::create_dir(f).unwrap();
            assert!(!skip(), "{}", f.display());
            std::fs::remove_dir(f).unwrap();
            for (text, want) in [
                ("", false),
                ("\r\n", false),
                ("null", false),
                ("[]", false),
                ("\"x\"", false),
                (r#"{"env":null}"#, false),
                (r#"{"env":[]}"#, false),
                (r#"{"env":"ANTHROPIC_BASE_URL"}"#, false),
                (r#"{"env":{"ANTHROPIC_BASE_URL":null}}"#, false),
                (r#"{"ANTHROPIC_BASE_URL":"http://x"}"#, false),
                // set to "" still overrides our process value inside the agent
                (r#"{"env":{"ANTHROPIC_BASE_URL":""}}"#, true),
                ("{\r\n  \"env\": {\r\n    \"ANTHROPIC_BASE_URL\": \"http://gw\"\r\n  }\r\n}\r\n", true),
            ] {
                std::fs::write(f, text).unwrap();
                assert_eq!(skip(), want, "{} = {text:?}", f.display());
            }
            std::fs::remove_file(f).unwrap();
        }
        // a settings file wins over an env value that is ours
        std::fs::write(&files[0], r#"{"env":{"ANTHROPIC_BASE_URL":"http://gw"}}"#).unwrap();
        let e = env(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")]);
        assert!(matches!(upstream(&e, &d.home, &d.cwd, &["http://127.0.0.1:1".to_string()]), Upstream::Skip(_)));
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    #[test]
    fn reuse_compares_scheme_and_host_case_insensitively() {
        let d = dirs("reusecase");
        let own = ["http://127.0.0.1:18788".to_string()];
        let up = |v: &str| upstream(&env(&[("ANTHROPIC_BASE_URL", v)]), &d.home, &d.cwd, &own);
        assert_eq!(up("HTTP://127.0.0.1:18788"), Upstream::Reuse("HTTP://127.0.0.1:18788".into()));
        let own = ["http://Localhost:1/Ab".to_string()];
        let e = env(&[("ANTHROPIC_BASE_URL", "HTTP://LOCALHOST:1/Ab")]);
        assert!(matches!(upstream(&e, &d.home, &d.cwd, &own), Upstream::Reuse(_)));
        let e = env(&[("ANTHROPIC_BASE_URL", "http://localhost:1/ab")]);
        assert!(matches!(upstream(&e, &d.home, &d.cwd, &own), Upstream::Route(_)));
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    #[test]
    fn a_non_http_base_url_is_skipped() {
        let d = dirs("scheme");
        for v in ["ftp://x", "gw.example", "file:///x", "127.0.0.1:8080", "httpx://a"] {
            let r = upstream(&env(&[("ANTHROPIC_BASE_URL", v)]), &d.home, &d.cwd, &[]);
            assert_eq!(r, Upstream::Skip("ANTHROPIC_BASE_URL is not an http(s) URL".into()), "{v}");
        }
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    #[test]
    fn a_settings_file_with_a_bom_is_still_read() {
        let d = dirs("bom");
        let f = d.cwd.join(".claude").join("settings.json");
        std::fs::write(&f, "\u{feff}{\"env\":{\"ANTHROPIC_BASE_URL\":\"http://gw\"}}").unwrap();
        assert!(matches!(upstream(&HashMap::new(), &d.home, &d.cwd, &[]), Upstream::Skip(_)));
        let _ = std::fs::remove_dir_all(d.home.parent().unwrap());
    }

    #[test]
    fn ls_tolerates_spaces_in_the_time_and_failure_needs_an_address() {
        let l = "1 pid 5 http://a -> http://b started 2026-12-12   22:17:49   --log-only";
        let p = parse_ls(l).unwrap();
        assert_eq!((p[0].started.as_str(), p[0].options.as_str()), ("2026-12-12 22:17:49", "--log-only"));
        assert_eq!(parse_failure("safeagents:  is already in use"), None);
        assert_eq!(parse_failure("safeagents: is already in use"), None);
    }
}
