//! `~/.config/h0x-core/config.toml`. A missing file means defaults.

use crate::rpc::RpcError;
use serde::Deserialize;
use std::path::Path;

/// The longest span a deadline can be set for: half of what a signed 64-bit
/// clock holds, so adding it (and a little more) to now never overflows.
pub(crate) const MAX_SPAN: std::time::Duration = std::time::Duration::from_secs(i64::MAX as u64 / 2);

/// Seconds as such a span; none if negative, not a number or longer.
pub(crate) fn span(secs: f64) -> Option<std::time::Duration> {
    std::time::Duration::try_from_secs_f64(secs).ok().filter(|d| *d <= MAX_SPAN)
}

#[derive(Deserialize, Default)]
pub struct Config {
    /// Executable and arguments for new shells (default: this machine's shell).
    pub shell: Option<Vec<String>>,
    /// The chord that detaches `h0x-core attach`: `ctrl+<key>`, default `ctrl+\`.
    pub detach_key: Option<String>,
    /// Seconds a `wait` runs before it checks in (default 180).
    pub wait_timeout: Option<f64>,
    /// Notes to parent agents and `<h0x>` tags on messages between agents, on
    /// or off (default on). Off: h0x-core types nothing on its own.
    pub notes: Option<bool>,
    /// Seconds of quiet before a note (default 3); after Enter or a clear it goes in at once.
    pub notes_quiet: Option<f64>,
    /// Size of a terminal nobody is typing in, `COLSxROWS` (default 160x50).
    pub headless: Option<String>,
    /// Scrollback kept per live terminal, in MB (default 3.6).
    pub history_mb: Option<f64>,
    /// Keep the machine from sleeping while a terminal's status is `working` or remote access
    /// (`bridge web`, `bridge run`) runs (default off).
    /// The display and the screen lock are not affected.
    /// A stuck `working` agent keeps the machine awake until it reports `done` or this is
    /// turned off: there is no time limit.
    pub keep_awake: Option<bool>,
    /// Where the core listens (default under $XDG_RUNTIME_DIR). `H0X_CORE_SOCKET` wins.
    pub socket: Option<String>,
    /// Seconds another machine gets to answer a call (a wait gets its own
    /// timeout on top), and to send anything at all before its line is
    /// given up and dialed again (default 30).
    pub machine_timeout: Option<f64>,
    /// Agent security proxy: "log" or "block"; anything else is off. Read as a raw
    /// value so a wrong type never fails the whole config.
    #[serde(default, deserialize_with = "raw_string")]
    pub safe_agents: Option<String>,
    /// Skill and MCP checks when a vouched agent starts: only a real `true` turns it on (the app writes it
    /// when Agent security is available). Any other value or type is off.
    #[serde(default, deserialize_with = "raw_bool")]
    pub skill_scan: Option<bool>,
    /// Claude Code starts with every skill, plugin and MCP server that is not allowed switched off:
    /// only a real `true` turns it on. Any other value or type is off.
    #[serde(default, deserialize_with = "raw_bool")]
    pub extension_hold: Option<bool>,
    /// Agent usage telemetry to HyperOx's own receiver: only a real `true` turns it on. Any other value or type is off.
    #[serde(default, deserialize_with = "raw_bool")]
    pub telemetry: Option<bool>,
    /// The action checker (`h0x-core guard claude`): "on", "watch" or "off". Missing is off; any
    /// other value, of any type, is on.
    pub guard: Option<toml::Value>,
    /// Remote control limits (`h0x-core bridge`).
    #[serde(default)]
    pub bridge: BridgeConfig,
}

/// A string value, or `None` for any other type.
fn raw_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match toml::Value::deserialize(d)? {
        toml::Value::String(s) => Some(s),
        _ => None,
    })
}

/// A boolean value, or `None` for any other type.
fn raw_bool<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Ok(match toml::Value::deserialize(d)? {
        toml::Value::Boolean(b) => Some(b),
        _ => None,
    })
}

/// `[bridge]`: limits on what paired chat accounts may do.
#[derive(Deserialize, Default)]
pub struct BridgeConfig {
    /// Commands one paired account may send per minute (default 30).
    pub rate_limit: Option<u32>,
    /// Seconds between two notices about one terminal (default 10).
    pub notice_quiet: Option<f64>,
}

impl BridgeConfig {
    pub fn rate_limit(&self) -> u32 {
        self.rate_limit.unwrap_or(30)
    }

    pub fn notice_quiet_ms(&self) -> u64 {
        // At most an hour: a longer quiet period would hide that it needs you.
        (self.notice_quiet.filter(|s| s.is_finite() && *s >= 0.0).unwrap_or(10.0).min(3600.0) * 1000.0) as u64
    }
}

impl Config {
    pub fn shell(&self) -> Result<Vec<String>, RpcError> {
        match &self.shell {
            None => Ok(crate::platform::own_shell()),
            Some(argv) if argv.first().is_some_and(|exe| !exe.is_empty()) => Ok(argv.clone()),
            Some(_) => Err(invalid("shell: give an executable and optional arguments, like [\"nu\"]".into())),
        }
    }

    pub fn headless(&self) -> Result<(u16, u16), RpcError> {
        let Some(spec) = &self.headless else { return Ok((160, 50)) };
        spec.split_once('x')
            .and_then(|(c, r)| Some((c.trim().parse().ok()?, r.trim().parse().ok()?)))
            .filter(|(c, r): &(u16, u16)| *c > 0 && *r > 0)
            .ok_or_else(|| invalid(format!("headless {spec:?}: use COLSxROWS, like \"160x50\"")))
    }

    pub fn machine_timeout(&self) -> std::time::Duration {
        self.machine_timeout.filter(|s| *s > 0.0).and_then(span).unwrap_or(std::time::Duration::from_secs(30))
    }

    pub fn history_bytes(&self) -> usize {
        (self.history_mb.unwrap_or(3.6).max(0.0) * 1024.0 * 1024.0) as usize
    }
}

fn invalid(message: String) -> RpcError {
    RpcError::new("config", message, "fix ~/.config/h0x-core/config.toml")
}

pub fn load(path: &Path) -> Result<Config, RpcError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| invalid(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(invalid(format!("{}: {e}", path.display()))),
    }
}

/// Sets or removes one top-level boolean key of the file; no other byte changes.
pub fn set_flag(path: &Path, key: &str, value: Option<bool>) -> Result<(), String> {
    // A link stays a link.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let read = || match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    };
    let old = read()?;
    let new = with_flag(old.as_deref().unwrap_or_default(), key, value)?;
    if old.as_deref().unwrap_or_default() == new {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    if read()? != old {
        return Err("it changed meanwhile".into());
    }
    crate::paths::write_atomic_unique(&path, new.as_bytes()).map_err(|e| e.to_string())
}

fn with_flag(text: &str, key: &str, value: Option<bool>) -> Result<String, String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bom = &text[..text.len() - body.len()];
    let mut wanted: toml::Table = toml::from_str(body).map_err(|e| e.to_string())?;
    let had = wanted.remove(key);
    if let Some(value) = value {
        wanted.insert(key.into(), value.into());
    }
    if had.as_ref() == wanted.get(key) {
        return Ok(text.to_owned());
    }
    // Every edit is read back: only one that changes this key and nothing else is taken.
    let right = |new: &str| toml::from_str::<toml::Table>(new).is_ok_and(|table| table == wanted);
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let names_key = |line: &str| {
        let line = line.trim_start().trim_start_matches(['"', '\'']);
        line.strip_prefix(key).is_some_and(|rest| rest.trim_start_matches(['"', '\'']).trim_start().starts_with('='))
    };
    for (at, line) in lines.iter().enumerate().filter(|(_, line)| names_key(line)) {
        let end = &line[line.trim_end_matches(['\r', '\n']).len()..];
        let put = value.map(|value| format!("{key} = {value}{end}")).unwrap_or_default();
        let new = format!("{}{put}{}", lines[..at].concat(), lines[at + 1..].concat());
        if right(&new) {
            return Ok(format!("{bom}{new}"));
        }
    }
    if let Some(value) = value {
        let end = if body.contains("\r\n") { "\r\n" } else { "\n" };
        let new = format!("{key} = {value}{end}{body}");
        if right(&new) {
            return Ok(format!("{bom}{new}"));
        }
    }
    Err(format!("{key} can't be changed without touching the rest of the file"))
}

/// A detach chord: the control byte it sends, and its key code for the
/// kitty and modifyOtherKeys encodings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetachKey {
    pub byte: u8,
    pub code: u32,
}

impl Config {
    pub fn detach_key(&self) -> Result<DetachKey, RpcError> {
        let spec = self.detach_key.as_deref().unwrap_or("ctrl+\\");
        let key = spec.strip_prefix("ctrl+").and_then(|k| {
            let mut chars = k.chars();
            let c = chars.next()?.to_ascii_lowercase();
            (chars.next().is_none() && (c.is_ascii_lowercase() || "@[\\]^_".contains(c))).then_some(c)
        });
        let c = key.ok_or_else(|| {
            invalid(format!("detach_key {spec:?}: use a ctrl chord like \"ctrl+\\\\\" or \"ctrl+]\""))
        })?;
        Ok(DetachKey { byte: c as u8 & 0x1f, code: c as u32 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(spec: &str) -> Result<DetachKey, RpcError> {
        Config { detach_key: Some(spec.into()), ..Default::default() }.detach_key()
    }

    #[test]
    fn detach_keys_are_ctrl_chords_only() {
        assert_eq!(Config::default().detach_key().unwrap(), DetachKey { byte: 0x1c, code: 92 });
        assert_eq!(key("ctrl+]").unwrap(), DetachKey { byte: 0x1d, code: 93 });
        assert_eq!(key("ctrl+A").unwrap(), DetachKey { byte: 0x01, code: 97 });
        for bad in ["alt+x", "ctrl+", "ctrl+ab", "ctrl+1", "x"] {
            assert_eq!(key(bad).unwrap_err().kind, "config", "{bad}");
        }
    }

    fn with(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    fn headless(spec: &str) -> Result<(u16, u16), RpcError> {
        Config { headless: Some(spec.into()), ..Default::default() }.headless()
    }

    fn history(mb: f64) -> usize {
        Config { history_mb: Some(mb), ..Default::default() }.history_bytes()
    }

    #[test]
    fn without_settings_a_terminal_keeps_3_6_mb_and_starts_at_160x50() {
        // 3.6 * 1024 * 1024 = 3_774_873.6, truncated.
        for config in [Config::default(), with(""), with("notes = true\n")] {
            assert_eq!(config.history_bytes(), 3_774_873);
            assert_eq!(config.history_bytes(), (3.6 * 1024.0 * 1024.0) as usize);
            assert_eq!(config.headless().unwrap(), (160, 50));
        }
        let missing = Path::new(env!("CARGO_MANIFEST_DIR")).join("no-such-dir").join("config.toml");
        let config = load(&missing).unwrap();
        assert_eq!((config.history_bytes(), config.headless().unwrap()), (3_774_873, (160, 50)));
    }

    #[test]
    fn an_explicit_history_mb_wins_and_negatives_are_zero() {
        assert_eq!(history(0.0), 0);
        assert_eq!(history(-0.0), 0);
        assert_eq!(history(-1.0), 0);
        assert_eq!(history(-1e300), 0);
        assert_eq!(history(f64::NEG_INFINITY), 0);
        assert_eq!(history(f64::NAN), 0, "NaN.max(0.0) is 0");
        assert_eq!(history(0.05), 52_428, "0.05 MB = 52_428.8 bytes, truncated");
        assert_eq!(history(1.0 / 1024.0 / 1024.0), 1, "one byte");
        assert_eq!(history(0.5 / 1024.0 / 1024.0), 0, "half a byte truncates to none");
        assert_eq!(history(3.6), 3_774_873, "explicit default equals the default");
        assert_eq!(history(5.0), 5 * 1024 * 1024, "the old default is still reachable");
        assert_eq!(history(1024.0), 1024 * 1024 * 1024);
        assert_eq!(history(1e300), usize::MAX, "huge values saturate");
        assert_eq!(history(f64::INFINITY), usize::MAX);
        // Through the file format too.
        assert_eq!(with("history_mb = 0.0").history_bytes(), 0);
        assert_eq!(with("history_mb = -2.5").history_bytes(), 0);
        assert_eq!(with("history_mb = 0.05").history_bytes(), 52_428);
        assert_eq!(with("history_mb = 200.0").history_bytes(), 200 * 1024 * 1024);
        assert!(toml::from_str::<Config>("history_mb = \"3.6\"").is_err(), "a string is not a size");
    }

    #[test]
    fn an_explicit_headless_size_wins() {
        assert_eq!(headless("200x120").unwrap(), (200, 120), "the old default is still reachable");
        assert_eq!(headless("160x50").unwrap(), (160, 50));
        assert_eq!(headless("80x24").unwrap(), (80, 24));
        assert_eq!(headless("1x1").unwrap(), (1, 1), "smallest size");
        assert_eq!(headless("65535x65535").unwrap(), (65535, 65535), "largest size");
        assert_eq!(headless(" 160 x 50 ").unwrap(), (160, 50), "spaces around the numbers are trimmed");
        assert_eq!(with("headless = \"200x120\"").headless().unwrap(), (200, 120));
    }

    #[test]
    fn a_malformed_headless_size_is_a_config_error_that_suggests_160x50() {
        for bad in [
            "",
            " ",
            "x",
            "160x",
            "x50",
            "160",
            "0x0",
            "0x50",
            "160x0",
            "160X50",
            "160 50",
            "160*50",
            "16 0x50",
            "70000x50",
            "160x70000",
            "65536x1",
            "-1x50",
            "160x-50",
            "1.5x2",
            "160x50x2",
            "wide",
            "160x50 rows",
        ] {
            let err = headless(bad).unwrap_err();
            assert_eq!(err.kind, "config", "{bad:?}");
            assert!(
                err.message.contains("like \"160x50\""),
                "{bad:?}: the example names the new default: {}",
                err.message
            );
            assert!(!err.message.contains("200x120"), "{bad:?}: the old default is gone: {}", err.message);
        }
    }

    #[test]
    fn a_machine_timeout_no_clock_can_hold_is_the_default() {
        for (value, secs) in [
            ("0.5", 0.5),
            ("1e12", 1e12),
            ("4.6e18", 4.6e18),
            ("4.7e18", 30.0),
            ("1e19", 30.0),
            ("1e100", 30.0),
            ("nan", 30.0),
            ("inf", 30.0),
            ("-inf", 30.0),
            ("0.0", 30.0),
            ("-0.0", 30.0),
            ("-1.0", 30.0),
        ] {
            let timeout = with(&format!("machine_timeout = {value}")).machine_timeout();
            assert_eq!(timeout.as_secs_f64(), secs, "{value}");
            // A call there may add a day of waiting to it.
            let _ = std::time::Instant::now() + timeout + std::time::Duration::from_secs(86_400);
        }
    }

    #[test]
    fn notice_quiet_is_capped_at_an_hour() {
        let quiet = |secs: f64| BridgeConfig { notice_quiet: Some(secs), ..Default::default() }.notice_quiet_ms();
        assert_eq!((quiet(3600.0), quiet(3601.0), quiet(1e12)), (3_600_000, 3_600_000, 3_600_000));
    }

    #[test]
    fn bridge_limits_fall_back_on_odd_values() {
        let bridge = |text: &str| toml::from_str::<Config>(text).map(|c| c.bridge);
        let quiet = |value: &str| bridge(&format!("[bridge]\nnotice_quiet = {value}")).unwrap().notice_quiet_ms();
        assert_eq!(bridge("").unwrap().notice_quiet_ms(), 10_000);
        assert_eq!(bridge("").unwrap().rate_limit(), 30);
        for (value, ms) in
            [("0.0", 0), ("0.0004", 0), ("-1.0", 10_000), ("nan", 10_000), ("inf", 10_000), ("-inf", 10_000)]
        {
            assert_eq!(quiet(value), ms, "{value}");
        }
        for bad in ["-1", "4294967296", "\"30\""] {
            assert!(bridge(&format!("[bridge]\nrate_limit = {bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn extension_hold_is_on_only_for_a_real_true() {
        assert_eq!(with("extension_hold = true\n").extension_hold, Some(true));
        assert_eq!(with("extension_hold = false\n").extension_hold, Some(false));
        for off in ["extension_hold = \"true\"\n", "extension_hold = 1\n", "extension_hold = [true]\n", ""] {
            assert_ne!(with(off).extension_hold, Some(true), "{off:?}");
        }
    }

    #[test]
    fn a_flag_is_changed_without_touching_another_byte() {
        let set = |text: &str, value: Option<bool>| with_flag(text, "extension_hold", value);
        let inside = "a = \"\"\"\nextension_hold = true\n\"\"\"\n";
        let (inside_on, below) = (format!("extension_hold = true\n{inside}"), format!("{inside}extension_hold = "));
        let (below_off, below_on) = (format!("{below}false\n"), format!("{below}true\n"));
        let rows: [(&str, &str, &str); 13] = [
            ("", "extension_hold = true\n", ""),
            ("a = 1", "extension_hold = true\na = 1", "a = 1"),
            ("# c\r\n\r\na = 1\r\n", "extension_hold = true\r\n# c\r\n\r\na = 1\r\n", "# c\r\n\r\na = 1\r\n"),
            ("\u{feff}a = 1\n", "\u{feff}extension_hold = true\na = 1\n", "\u{feff}a = 1\n"),
            (
                "a = 1 # c\nextension_hold = false\n\n[b]\n",
                "a = 1 # c\nextension_hold = true\n\n[b]\n",
                "a = 1 # c\n\n[b]\n",
            ),
            ("a = 1\r\n  extension_hold=false\r\nb = 2", "a = 1\r\nextension_hold = true\r\nb = 2", "a = 1\r\nb = 2"),
            ("a = 1\nextension_hold = false", "a = 1\nextension_hold = true", "a = 1\n"),
            ("\"extension_hold\" = 1\n[b]\n", "extension_hold = true\n[b]\n", "[b]\n"),
            ("'extension_hold' = false\n", "extension_hold = true\n", ""),
            (
                "[b]\nextension_hold = false\n",
                "extension_hold = true\n[b]\nextension_hold = false\n",
                "[b]\nextension_hold = false\n",
            ),
            (inside, &inside_on, inside),
            (&below_off, &below_on, inside),
            (
                "extension_hold_more = true\n",
                "extension_hold = true\nextension_hold_more = true\n",
                "extension_hold_more = true\n",
            ),
        ];
        for (text, on, off) in rows {
            assert_eq!(set(text, Some(true)).as_deref(), Ok(on), "{text:?}");
            assert_eq!(set(on, Some(true)).as_deref(), Ok(on), "{text:?}: on already");
            assert_eq!(set(text, None).as_deref(), Ok(off), "{text:?}");
            assert_eq!(set(off, None).as_deref(), Ok(off), "{text:?}: off already");
        }
        // What can't be done in one line is not done.
        for text in ["a = [", "extension_hold = false\nextension_hold = false\n", "extension_hold = [\n1,\n]\n"] {
            for value in [Some(true), None] {
                assert!(set(text, value).is_err(), "{text:?}");
            }
        }
    }

    #[test]
    fn a_flag_is_written_where_there_is_no_file_and_never_into_one_that_is_broken() {
        let dir = std::env::temp_dir().join(format!("h0x-flag-\u{e9} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("h0x-core").join("config.toml");
        set_flag(&path, "extension_hold", None).unwrap();
        assert!(!dir.exists(), "nothing to change");
        set_flag(&path, "extension_hold", Some(true)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "extension_hold = true\n");
        for text in [&b"a = ["[..], b"\xff\xfea = 1"] {
            std::fs::write(&path, text).unwrap();
            assert!(set_flag(&path, "extension_hold", Some(true)).is_err());
            assert!(std::fs::read(&path).unwrap() == text);
        }
        #[cfg(unix)]
        {
            let real = dir.join("real.toml");
            std::fs::write(&real, "a = 1\n").unwrap();
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&real, &path).unwrap();
            set_flag(&path, "extension_hold", Some(true)).unwrap();
            assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
            assert_eq!(std::fs::read_to_string(&real).unwrap(), "extension_hold = true\na = 1\n");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keep_awake_is_off_unless_a_readable_config_says_true() {
        let keep_awake = |text: &str| toml::from_str::<Config>(text).map(|c| c.keep_awake);
        assert_eq!(keep_awake("").unwrap(), None, "absent means the default, off");
        assert_eq!(keep_awake("keep_awake = true").unwrap(), Some(true));
        assert_eq!(keep_awake("keep_awake = false").unwrap(), Some(false));
        // Not a boolean: the whole file is rejected, so the watcher sees no `true`.
        for bad in ["\"true\"", "\"yes\"", "1", "0", "[]", "\"\""] {
            assert!(keep_awake(&format!("keep_awake = {bad}")).is_err(), "{bad}");
        }
        // A missing file is the defaults (off); a path that cannot be read as a file is an error.
        let missing = Path::new(env!("CARGO_MANIFEST_DIR")).join("no-such-dir").join("config.toml");
        assert_eq!(load(&missing).unwrap().keep_awake, None);
        assert!(load(Path::new(env!("CARGO_MANIFEST_DIR"))).is_err(), "a directory is not a config file");
    }
}
