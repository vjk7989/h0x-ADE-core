//! `h0x-core bridge pair|unpair|ls|lock|unlock|reset|log|qr|telegram|run|web|tunnel`:
//! who may control this machine remotely, the Telegram bot and the web panel.
//! Local files only, except `run`, `web`, `pair --link`, `telegram token --check`
//! and a cloudflared download.

use super::*;
use crate::bridge::Bridge;
use crate::bridge::web::tunnel;

#[derive(Subcommand)]
pub(super) enum BridgeCmd {
    /// Print a one-time pairing code (8 characters, valid 10 minutes, single use).
    Pair {
        /// Where the account to pair writes from.
        #[arg(long, default_value = "telegram", value_parser = clap::builder::PossibleValuesParser::new(crate::bridge::TRANSPORTS))]
        transport: String,
        /// The code as a full link and QR code: to your Telegram bot, or (--transport web) the running web panel.
        #[arg(long)]
        link: bool,
    },
    /// Remove a paired account (its id in `bridge ls`), or every one.
    Unpair {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<u32>,
        #[arg(long)]
        all: bool,
    },
    /// List paired accounts and whether remote control is locked.
    Ls,
    /// Refuse every remote command until `bridge unlock` on this machine.
    Lock,
    /// Allow remote commands again (only here, never remotely).
    Unlock,
    /// Move state.json aside (kept as state.json.bad-<time>) and start empty:
    /// no paired accounts, unlocked. For a corrupt state; only here.
    Reset,
    /// The last audit log entries: every remote command and pairing attempt.
    Log {
        /// How many entries.
        #[arg(short = 'n', default_value_t = 20)]
        n: usize,
    },
    /// A QR code for some text: terminal blocks, or with --json {"size": N, "rows": ["0101...", ...]}.
    Qr {
        /// The text to encode (a pairing link, say).
        text: String,
    },
    /// The Telegram bot's settings.
    Telegram {
        #[command(subcommand)]
        action: TelegramCmd,
    },
    /// Store the app's saved spaces for the bot's /projects: a JSON file of
    /// [{"name": "...", "folder": "/absolute/path"}] (at most 1000), or --clear.
    Spaces {
        /// Remove the stored spaces instead.
        #[arg(long)]
        clear: bool,
        /// The JSON file to read.
        #[arg(long, value_name = "PATH", required_unless_present = "clear", conflicts_with = "clear")]
        file: Option<std::path::PathBuf>,
    },
    /// Run the Telegram bot until stopped: answers paired accounts, sends notices.
    /// Under core: h0x-core run --bg --keep -- h0x-core bridge run
    Run,
    /// Serve the web panel until stopped: a page and a WebSocket API for paired devices.
    /// On 127.0.0.1; --lan: this machine's private network address (plain http);
    /// --tailscale: its Tailscale address.
    Web {
        /// Listen on this machine's private LAN address instead of 127.0.0.1.
        #[arg(long)]
        lan: bool,
        /// Listen on this machine's Tailscale address, so a phone on your tailnet reaches it from anywhere.
        #[arg(long, conflicts_with_all = ["lan", "via"])]
        tailscale: bool,
        /// The port (0: any free one).
        #[arg(long, default_value_t = crate::bridge::web::PORT)]
        port: u16,
        /// Reach it through your VPS: the name of an ssh machine (`machine add`).
        /// Opens a reverse port on the server's loopback; your HTTPS proxy there serves it.
        #[arg(long = "via", value_name = "MACHINE", requires = "public_host", conflicts_with = "lan")]
        via: Option<String>,
        /// The DNS name your HTTPS proxy serves, for the pairing link.
        #[arg(long, requires = "via")]
        public_host: Option<String>,
        /// The port on the server's loopback.
        #[arg(long, default_value_t = crate::bridge::web::PORT, requires = "via")]
        remote_port: u16,
        /// Also reach it from anywhere through a Cloudflare tunnel (end-to-end encrypted; Cloudflare delivers the page).
        #[arg(long)]
        tunnel: bool,
        #[command(flatten)]
        how: TunnelArgs,
    },
    /// The web panel's browser login (user, password and an authenticator code).
    Login {
        #[command(subcommand)]
        action: LoginCmd,
    },
    /// Turn "access from anywhere" (a Cloudflare tunnel) on or off for the running web panel.
    Tunnel {
        #[command(subcommand)]
        action: TunnelCmd,
    },
}

#[derive(clap::Args)]
pub(super) struct TunnelArgs {
    /// Stop the tunnel after this many minutes (1 to 1440).
    #[arg(long = "for", value_name = "MINUTES", default_value_t = tunnel::MINUTES,
          value_parser = clap::value_parser!(u64).range(1..=tunnel::MAX_MINUTES))]
    minutes: u64,
    /// Download the pinned cloudflared without asking, if none is on PATH.
    #[arg(long)]
    yes: bool,
}

#[derive(Subcommand)]
pub(super) enum TunnelCmd {
    /// Start a tunnel to the running panel and print a pairing link through it.
    On {
        #[command(flatten)]
        how: TunnelArgs,
    },
    /// Stop the tunnel.
    Off,
}

#[derive(Subcommand)]
pub(super) enum LoginCmd {
    /// Whether a login is set, for whom, and how many recovery codes are left.
    Status,
    /// Set (or replace) the login: prints the authenticator link and QR code and 10 recovery
    /// codes once, and signs out every browser signed in with the old login.
    Set {
        /// The user name (1 to 64 letters, digits, '.', '_' or '-').
        #[arg(long)]
        user: String,
        /// Make up a strong password and print it once.
        #[arg(long, required_unless_present = "password_stdin", conflicts_with = "password_stdin")]
        generate: bool,
        /// Read the password (12 to 1024 characters) from the first line of stdin.
        #[arg(long)]
        password_stdin: bool,
    },
    /// Turn the login off and sign out the browsers signed in with it.
    Off,
}

#[derive(Subcommand)]
pub(super) enum TelegramCmd {
    /// Store the bot token from @BotFather, read from stdin (not shown as you type)
    /// or from the first line of a file. The file is left for you to delete.
    Token {
        /// Remove the stored token instead.
        #[arg(long)]
        clear: bool,
        /// Read the token from the first line of this file instead of stdin.
        #[arg(long, value_name = "PATH", conflicts_with = "clear")]
        file: Option<std::path::PathBuf>,
        /// Ask Telegram first, and store the token only if it accepts it.
        #[arg(long, conflicts_with = "clear")]
        check: bool,
    },
}

/// cloudflared: one on PATH, else the one downloaded before, else the pinned
/// release, downloaded once the user says yes (`--yes`, or y at a prompt).
fn cloudflared(yes: bool) -> Result<(), RpcError> {
    let dir = tunnel::install_dir()?;
    if tunnel::find(std::env::var_os("PATH").as_deref(), &dir).is_some() {
        return Ok(());
    }
    let refused = |why: &str| RpcError::new("bridge", why, "install cloudflared on PATH, or pass --yes to download it");
    if !yes {
        if !std::io::stdin().is_terminal() {
            return Err(refused("cloudflared is not installed"));
        }
        eprint!("{}", tunnel::download_question(&dir));
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).map_err(|e| RpcError::internal(e.to_string()))?;
        if !answer.trim().eq_ignore_ascii_case("y") && !answer.trim().eq_ignore_ascii_case("yes") {
            return Err(refused("cloudflared was not downloaded"));
        }
    }
    eprintln!("downloading cloudflared into {}", dir.display());
    tunnel::download(&dir).map(drop)
}

/// The bot token: the first line of `file`, else typed without echo in a
/// terminal, else the first line piped in.
fn read_token(file: Option<&std::path::Path>) -> Result<String, RpcError> {
    if let Some(file) = file {
        let text = std::fs::read_to_string(file).map_err(|e| {
            RpcError::invalid_params(format!("cannot read the token file {}: {}", file.display(), e.kind()))
        })?;
        // Windows PowerShell 5.1 and Notepad start a UTF-8 file with a BOM.
        return Ok(text.trim_start_matches('\u{feff}').lines().next().unwrap_or_default().to_string());
    }
    if !std::io::stdin().is_terminal() {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).map_err(|e| RpcError::internal(e.to_string()))?;
        return Ok(text.lines().next().unwrap_or_default().to_string());
    }
    eprint!("bot token from @BotFather (not shown), then enter: ");
    let mut token = Vec::new();
    {
        let _raw = crate::platform::console::RawMode::enter();
        let mut input = crate::platform::console::stdin();
        let mut byte = [0u8];
        while input.read(&mut byte).map_err(|e| RpcError::internal(e.to_string()))? == 1 {
            match byte[0] {
                b'\r' | b'\n' => break,
                3 | 4 => return Err(cancelled()),
                8 | 127 => drop(token.pop()),
                b => token.push(b),
            }
        }
    }
    eprintln!();
    String::from_utf8(token).map_err(|_| RpcError::invalid_params("that is not a bot token"))
}

/// The password: the first line of stdin, without its line end.
fn read_password() -> Result<String, RpcError> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).map_err(|e| RpcError::internal(e.to_string()))?;
    first_line(&text)
}

fn first_line(text: &str) -> Result<String, RpcError> {
    // A file piped from Windows PowerShell 5.1 or Notepad starts with a BOM.
    match text.trim_start_matches('\u{feff}').lines().next() {
        Some(line) if !line.is_empty() => Ok(line.to_string()),
        _ => Err(RpcError::new("no_stdin", "no password on stdin", "pipe one line in, or use --generate")),
    }
}

/// The bytes of a spaces file; one bigger than any valid list is refused unread.
fn read_spaces(file: &std::path::Path) -> Result<Vec<u8>, RpcError> {
    const MAX: u64 = 8 << 20;
    let unreadable = |e: std::io::Error| {
        RpcError::invalid_params(format!("cannot read the spaces file {}: {}", file.display(), e.kind()))
    };
    let mut bytes = Vec::new();
    std::fs::File::open(file).and_then(|f| f.take(MAX + 1).read_to_end(&mut bytes)).map_err(unreadable)?;
    if bytes.len() as u64 > MAX {
        return Err(RpcError::invalid_params("the spaces file is too big"));
    }
    Ok(bytes)
}

/// `5m ago`, from two ms timestamps.
fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then) / 1000;
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// `json`: --json was asked for (not merely piped); `web` then prints one JSON line.
pub(super) fn bridge(paths: &Paths, action: BridgeCmd, json: bool) -> Result<Out, RpcError> {
    let bridge = Bridge::open(paths)?;
    let now = crate::runtime::now_ms();
    let locked = |locked: bool| {
        let human = if locked { "remote control locked" } else { "remote control unlocked" };
        Out { json: json!({"locked": locked}), human: human.into() }
    };
    Ok(match action {
        BridgeCmd::Pair { transport, link } => {
            if link && transport == "web" {
                let (json, human) = crate::bridge::web::pair_running(paths, now)?;
                return Ok(Out { json, human });
            }
            // Asked before the code is made: no bot, no code.
            let bot = if link { Some(bridge.telegram_bot()?) } else { None };
            let (code, expires_ms) = bridge.pair(&transport, now)?;
            let minutes = (expires_ms - now) / 60_000;
            if let Some(bot) = bot {
                let link = format!("https://t.me/{bot}?start={code}");
                let human =
                    format!("{link}\n{}works once, expires in {minutes} minutes", crate::bridge::web::qr(&link));
                let json = json!({
                    "code": code, "transport": transport, "expires_ms": expires_ms,
                    "link": link, "bot": bot, "qr": crate::bridge::web::qr_json(&link)?,
                });
                return Ok(Out { json, human });
            }
            let mut human = format!(
                "pairing code for {transport}: {code}\nvalid {minutes} minutes, once; it gives that account full control of this machine"
            );
            if transport == "web" {
                human.push_str("\nenter it on the web panel, or use the link and QR code `h0x-core bridge web` prints");
            }
            Out { json: json!({"code": code, "transport": transport, "expires_ms": expires_ms}), human }
        }
        BridgeCmd::Unpair { id, all: _ } => {
            let removed = bridge.unpair(id)?;
            Out { json: json!({"removed": removed}), human: format!("removed {removed} paired account(s)") }
        }
        BridgeCmd::Ls => {
            let (identities, quantum_safe) = bridge.identities_and_quantum_safe()?;
            let locked = bridge.locked()?;
            let mut rows = Vec::new();
            let mut listed = Vec::new();
            for i in &identities {
                let when = ago(now, i.paired_at_ms);
                let mut row = format!("{:<4} {:<9} {:<16} {:<20} paired {when}", i.id, i.transport, i.user_id, i.label);
                let mut entry = json!(i);
                if i.transport == "web" {
                    let exchange = if quantum_safe.contains(&i.user_id) { "quantum-safe" } else { "standard" };
                    row.push_str(&format!(" · {exchange} key exchange"));
                    entry["key_exchange"] = json!(exchange);
                }
                rows.push(row);
                listed.push(entry);
            }
            if rows.is_empty() {
                rows.push("no paired accounts (h0x-core bridge pair)".into());
            }
            rows.push(format!("remote control {}", if locked { "locked" } else { "unlocked" }));
            let set = bridge.telegram_token()?.is_some();
            let token = if set { "set" } else { "unset" };
            rows.push(format!("telegram token: {token}"));
            let json = json!({
                "identities": listed, "locked": locked, "telegram_token": token,
                "telegram_token_in_file": set && bridge.telegram_token_in_file()
            });
            Out { json, human: rows.join("\n") }
        }
        BridgeCmd::Telegram { action: TelegramCmd::Token { clear: true, .. } } => {
            let human =
                if bridge.clear_telegram_token()? { "telegram token removed" } else { "no telegram token was set" };
            Out { json: json!({"telegram_token": "unset"}), human: human.into() }
        }
        BridgeCmd::Spaces { clear: true, .. } => {
            let human = if bridge.clear_spaces()? { "spaces removed" } else { "no spaces were stored" };
            Out { json: json!({"spaces": 0}), human: human.into() }
        }
        BridgeCmd::Spaces { clear: false, file } => {
            let bytes = read_spaces(&file.unwrap_or_default())?;
            let n = bridge.set_spaces(&bytes)?;
            Out { json: json!({"spaces": n}), human: format!("{n} space(s) stored") }
        }
        BridgeCmd::Qr { text } => {
            Out { json: crate::bridge::web::qr_json(&text)?, human: crate::bridge::web::qr(&text) }
        }
        BridgeCmd::Login { action: LoginCmd::Status } => {
            let st = bridge.login_status()?;
            let human = match &st.user {
                Some(user) => format!("login on for {user}; {} recovery code(s) left", st.recovery_left),
                None => "login off".into(),
            };
            let json = json!({
                "enabled": st.enabled, "user": st.user, "created_ms": st.created_ms, "recovery_left": st.recovery_left
            });
            Out { json, human }
        }
        BridgeCmd::Login { action: LoginCmd::Set { user, generate, password_stdin: _ } } => {
            let password = if generate { None } else { Some(read_password()?) };
            let set = bridge.login_set(&user, password.as_deref(), now)?;
            let mut human = format!("login set for {}", set.user);
            if let Some(password) = &set.password {
                human.push_str(&format!("\npassword (shown once): {password}"));
            }
            human.push_str(&format!(
                "\nscan in an authenticator app:\n{}\nor add by link: {}\nrecovery codes (each works once, shown once):\n  {}",
                crate::bridge::web::qr(&set.otpauth),
                set.otpauth,
                set.recovery.join("\n  ")
            ));
            if set.revoked > 0 {
                human.push_str(&format!("\nsigned out {} browser(s)", set.revoked));
            }
            let json = json!({
                "user": set.user, "password": set.password, "otpauth": set.otpauth,
                "qr": crate::bridge::web::qr_json(&set.otpauth)?, "recovery": set.recovery, "revoked": set.revoked
            });
            Out { json, human }
        }
        BridgeCmd::Login { action: LoginCmd::Off } => {
            let revoked = bridge.login_off(now)?;
            Out {
                json: json!({"enabled": false, "revoked": revoked}),
                human: format!("login off; signed out {revoked} browser(s)"),
            }
        }
        BridgeCmd::Telegram { action: TelegramCmd::Token { clear: false, file, check } } => {
            let token = read_token(file.as_deref())?;
            let bot = if check { Some(crate::bridge::telegram::bot_name(&token)?) } else { None };
            bridge.set_telegram_token(&token)?;
            let note =
                if Bridge::secrets_in_file() { " (no usable OS secret store: kept in an owner-only file)" } else { "" };
            let mut json = json!({"telegram_token": "set"});
            let mut human = String::from("telegram token stored");
            if let Some(bot) = bot {
                human.push_str(&format!(" for @{bot}"));
                json["bot"] = bot.into();
            }
            human.push_str(note);
            Out { json, human }
        }
        BridgeCmd::Web { lan, tailscale, port, via, public_host, remote_port, tunnel, how } => {
            let via = match (via, public_host) {
                (Some(machine), Some(host)) => {
                    Some(crate::bridge::web::vps::plan(paths, &machine, &host, remote_port)?)
                }
                _ => None,
            };
            if tunnel {
                cloudflared(how.yes)?;
            }
            crate::bridge::web::run(paths, lan, tailscale, port, via, tunnel.then_some(how.minutes), json)?;
            Out { json: Value::Null, human: String::new() }
        }
        BridgeCmd::Tunnel { action: TunnelCmd::On { how } } => {
            cloudflared(how.yes)?;
            let (json, human) = tunnel::ask(&bridge, Some(how.minutes))?;
            Out { json, human }
        }
        BridgeCmd::Tunnel { action: TunnelCmd::Off } => {
            let (json, human) = tunnel::ask(&bridge, None)?;
            Out { json, human }
        }
        BridgeCmd::Run => {
            crate::bridge::telegram::run(paths)?;
            Out { json: Value::Null, human: String::new() }
        }
        BridgeCmd::Lock => {
            bridge.set_locked(true)?;
            locked(true)
        }
        BridgeCmd::Unlock => {
            bridge.set_locked(false)?;
            locked(false)
        }
        BridgeCmd::Reset => {
            let aside = bridge.reset(now)?;
            let human = match &aside {
                Some(path) => format!("moved the old state to {}; no paired accounts now", path.display()),
                None => "nothing to reset".into(),
            };
            Out { json: json!({"moved_to": aside}), human }
        }
        BridgeCmd::Log { n } => {
            let entries = bridge.log(n)?;
            let rows: Vec<String> = entries
                .iter()
                .map(|e| {
                    let field = |k: &str| e[k].as_str().unwrap_or_default().to_string();
                    let when = ago(now, e["time_ms"].as_u64().unwrap_or_default());
                    format!(
                        "{when:<8} {:<20} {:<9} {:<6} {}",
                        field("identity"),
                        field("command"),
                        field("terminal"),
                        field("result")
                    )
                })
                .collect();
            let human = if rows.is_empty() { "no remote commands yet".into() } else { rows.join("\n") };
            Out { json: json!({"entries": entries}), human }
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn login_set_takes_a_user_and_exactly_one_password_source() {
        use super::{BridgeCmd, LoginCmd};
        use clap::Parser;
        let parse = |args: &[&str]| {
            let cli = crate::cli::Cli::try_parse_from([&["h0x-core", "bridge", "login"], args].concat());
            match cli.map_err(|e| e.kind())?.cmd {
                Some(crate::cli::Cmd::Bridge { action: BridgeCmd::Login { action } }) => Ok(action),
                _ => panic!("bridge login"),
            }
        };
        assert!(matches!(parse(&["status"]), Ok(LoginCmd::Status)));
        assert!(matches!(parse(&["off"]), Ok(LoginCmd::Off)));
        assert!(matches!(
            parse(&["set", "--user", "ana", "--generate"]),
            Ok(LoginCmd::Set { user, generate: true, password_stdin: false }) if user == "ana"
        ));
        assert!(matches!(
            parse(&["set", "--user", "ana", "--password-stdin"]),
            Ok(LoginCmd::Set { generate: false, password_stdin: true, .. })
        ));
        let err = |args: &[&str]| parse(args).err();
        assert_eq!(err(&["set", "--generate"]), Some(clap::error::ErrorKind::MissingRequiredArgument));
        assert_eq!(err(&["set", "--user", "ana"]), Some(clap::error::ErrorKind::MissingRequiredArgument));
        assert_eq!(
            err(&["set", "--user", "ana", "--generate", "--password-stdin"]),
            Some(clap::error::ErrorKind::ArgumentConflict)
        );
        assert_eq!(err(&["set", "--user"]), Some(clap::error::ErrorKind::InvalidValue));
        assert_eq!(err(&["status", "--user", "ana"]), Some(clap::error::ErrorKind::UnknownArgument));
    }

    #[test]
    fn the_password_is_the_first_stdin_line_and_nothing_is_no_stdin() {
        assert_eq!(super::first_line("correct horse battery\n").unwrap(), "correct horse battery");
        assert_eq!(super::first_line("correct horse battery\r\nsecond").unwrap(), "correct horse battery");
        assert_eq!(super::first_line("no newline").unwrap(), "no newline");
        assert_eq!(super::first_line("\u{feff}pw-with-bom-123\n").unwrap(), "pw-with-bom-123");
        for empty in ["", "\n", "\r\n", "\u{feff}", "\u{feff}\n"] {
            assert_eq!(super::first_line(empty).unwrap_err().kind, "no_stdin", "{empty:?}");
        }
    }

    #[test]
    fn a_blank_first_line_is_no_stdin_even_with_more_below_and_spaces_and_unicode_are_kept() {
        assert_eq!(super::first_line("\ncorrect horse battery").unwrap_err().kind, "no_stdin");
        assert_eq!(super::first_line("\r\ncorrect horse battery\n").unwrap_err().kind, "no_stdin");
        assert_eq!(super::first_line("  pässwört 🔑 lang  \n").unwrap(), "  pässwört 🔑 lang  ");
        assert_eq!(super::first_line("tab\tinside password\n").unwrap(), "tab\tinside password");
    }

    #[test]
    fn login_json_matches_the_contract_from_off_to_set_to_off_and_bad_users_change_nothing() {
        use clap::Parser;
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("h0x-core-login-cli-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            socket: dir.join("socket"),
            holder_socket: dir.join("holder"),
            state: dir.join("state"),
            config: dir.join("config.toml"),
        };
        let run = |args: &[&str]| {
            let cli = crate::cli::Cli::try_parse_from([&["h0x-core", "bridge", "login"], args].concat()).unwrap();
            let Some(crate::cli::Cmd::Bridge { action }) = cli.cmd else { panic!("bridge login {args:?}") };
            super::bridge(&paths, action, true)
        };
        let off = json!({"enabled": false, "user": null, "created_ms": null, "recovery_left": 0});

        // Off from the start: the status shape, and `off` again is not an error.
        let status = run(&["status"]).unwrap();
        assert_eq!((status.json, status.human.as_str()), (off.clone(), "login off"));
        assert_eq!(run(&["off"]).unwrap().json, json!({"enabled": false, "revoked": 0}));

        // Set with a generated password: exactly the contract's keys.
        let set = run(&["set", "--user", "ana", "--generate"]).unwrap().json;
        let mut keys: Vec<&str> = set.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["otpauth", "password", "qr", "recovery", "revoked", "user"]);
        assert_eq!((&set["user"], &set["revoked"]), (&json!("ana"), &json!(0)));
        let password = set["password"].as_str().expect("a generated password is printed");
        assert_eq!((password.len(), password.matches('-').count()), (23, 3), "{password}");
        let otpauth = set["otpauth"].as_str().unwrap();
        assert!(otpauth.starts_with("otpauth://totp/Hyper-0x:ana?secret="), "{otpauth}");
        assert_eq!(set["qr"], crate::bridge::web::qr_json(otpauth).unwrap(), "the same shape as `bridge qr --json`");
        let recovery = set["recovery"].as_array().unwrap();
        assert_eq!(recovery.len(), 10);
        assert!(recovery.iter().all(|c| c.as_str().is_some_and(|c| c.len() == 11)), "{recovery:?}");

        let on = run(&["status"]).unwrap();
        assert_eq!(
            (&on.json["enabled"], &on.json["user"], &on.json["recovery_left"]),
            (&json!(true), &json!("ana"), &json!(10))
        );
        assert!(on.json["created_ms"].is_u64());
        assert_eq!(on.json.as_object().unwrap().len(), 4);
        assert_eq!(on.human, "login on for ana; 10 recovery code(s) left");

        // A refused user name is `bad_user` and leaves ana's login as it was.
        for bad in ["", "a b", "anä", r"C:\Users\ana", "ana\u{0}", &"a".repeat(65)] {
            let err = run(&["set", "--user", bad, "--generate"]).err().map(|e| e.kind);
            assert_eq!(err.as_deref(), Some("bad_user"), "{bad:?}");
            assert_eq!(run(&["status"]).unwrap().json, on.json, "{bad:?}");
        }

        assert_eq!(run(&["off"]).unwrap().json, json!({"enabled": false, "revoked": 0}));
        assert_eq!(run(&["status"]).unwrap().json, off);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ages_read_like_people_say_them() {
        let ago = |s: u64| super::ago(1_000_000_000 + s * 1000, 1_000_000_000);
        assert_eq!(
            [ago(0), ago(59), ago(60), ago(3599), ago(3600), ago(86_400)],
            ["0s ago", "59s ago", "1m ago", "59m ago", "1h ago", "1d ago"]
        );
        assert_eq!(super::ago(0, 5_000), "0s ago", "a clock that went back");
    }

    #[test]
    fn web_via_needs_a_public_host_and_excludes_lan() {
        use super::{BridgeCmd, Cli, Cmd};
        use clap::Parser;
        let parse = |args: &[&str]| Cli::try_parse_from([&["h0x-core", "bridge", "web"], args].concat());
        for args in [
            &["--via", "vps"][..],
            &["--public-host", "h0x.example.com"],
            &["--remote-port", "9000"],
            &["--public-host", "h0x.example.com", "--remote-port", "9000"],
            &["--via", "vps", "--public-host", "h0x.example.com", "--lan"],
            &["--via", "vps", "--public-host", "h0x.example.com", "--remote-port", "65536"],
            &["--via", "vps", "--public-host", "h0x.example.com", "--remote-port", "-1"],
        ] {
            assert!(parse(args).is_err(), "{args:?} must be refused");
        }
        let Some(Cmd::Bridge { action: BridgeCmd::Web { lan, via, public_host, remote_port, .. } }) =
            parse(&["--via", "vps", "--public-host", "h0x.example.com"]).unwrap().cmd
        else {
            panic!("bridge web")
        };
        assert!(!lan);
        assert_eq!((via.as_deref(), public_host.as_deref()), (Some("vps"), Some("h0x.example.com")));
        assert_eq!(remote_port, crate::bridge::web::PORT, "default remote port");
        let Some(Cmd::Bridge { action: BridgeCmd::Web { via, remote_port, .. } }) = parse(&[]).unwrap().cmd else {
            panic!("bridge web")
        };
        assert_eq!(via, None, "plain bridge web still parses");
        assert_eq!(remote_port, crate::bridge::web::PORT);
    }

    #[test]
    fn a_token_file_may_start_with_a_utf8_bom() {
        const TOKEN: &str = "123456:ABCdef_ghi-JKLmnoPQRstuVWXyz0123";
        let dir = std::env::temp_dir().join(format!("h0x core bom {}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token.txt");
        std::fs::write(&path, format!("\u{feff}{TOKEN}\r\n")).unwrap();
        assert_eq!(super::read_token(Some(&path)).unwrap(), TOKEN);
        std::fs::write(&path, "\u{feff}").unwrap();
        assert_eq!(super::read_token(Some(&path)).unwrap(), "", "a BOM alone is an empty file");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn a_token_file_gives_its_first_line_validated_like_stdin_and_names_only_the_file_on_failure() {
        const TOKEN: &str = "123456:ABCdef_ghi-JKLmnoPQRstuVWXyz0123";
        let dir = std::env::temp_dir().join(format!("h0x core token {}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let bridge = crate::bridge::Bridge::at(dir.join("bridge"), Default::default());
        let path = dir.join("bot token.txt");
        let store = |content: &[u8]| {
            std::fs::write(&path, content).unwrap();
            super::read_token(Some(&path)).and_then(|line| bridge.set_telegram_token(&line))
        };

        for (content, why) in [
            (&b"\r\n"[..], "only a line end"),
            (b"", "an empty file"),
            (b"\n123456:ABCdef_ghi-JKLmnoPQRstuVWXyz0123\n", "the token on the second line"),
            (b"123456:short\r\n", "the wrong shape"),
        ] {
            let e = store(content).unwrap_err();
            assert_eq!((e.kind.as_str(), e.message.as_str()), ("invalid_params", "that is not a bot token"), "{why}");
            assert!(!format!("{}{}", e.message, e.hint).contains("ABCdef"), "{why}: the token is never in an error");
        }
        assert_eq!(bridge.telegram_token().unwrap(), None, "nothing stored");

        for content in [
            format!("  {TOKEN}  \r\nsecond line\r\n"),
            format!("\t{TOKEN}\n{TOKEN}x\n"),
            format!("{TOKEN}\r"),
            TOKEN.to_string(),
        ] {
            store(content.as_bytes()).unwrap_or_else(|e| panic!("{content:?}: {}", e.message));
            assert_eq!(bridge.telegram_token().unwrap().as_deref(), Some(TOKEN), "{content:?}");
            assert!(path.exists(), "the file is left for the caller to delete");
        }

        let gone = dir.join("no such dir").join("token.txt");
        let e = super::read_token(Some(&gone)).unwrap_err();
        assert_eq!(e.kind, "invalid_params");
        assert_eq!(
            e.message,
            format!("cannot read the token file {}: {}", gone.display(), std::io::ErrorKind::NotFound)
        );

        let e = super::read_token(Some(&dir)).unwrap_err();
        assert_eq!(e.kind, "invalid_params", "a directory, not a file");
        assert!(e.message.starts_with(&format!("cannot read the token file {}: ", dir.display())), "{}", e.message);

        std::fs::write(&path, [0xff, 0xfe, b'1', b'\n']).unwrap();
        let e = super::read_token(Some(&path)).unwrap_err();
        assert_eq!(
            e.message,
            format!("cannot read the token file {}: {}", path.display(), std::io::ErrorKind::InvalidData),
            "not UTF-8"
        );
        bridge.clear_telegram_token().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_file_takes_a_windows_path_with_spaces_and_conflicts_with_clear() {
        use super::{BridgeCmd, TelegramCmd};
        use clap::Parser;
        let parse = |args: &[&str]| {
            let cli = crate::cli::Cli::try_parse_from([&["h0x-core", "bridge", "telegram", "token"], args].concat());
            match cli.map_err(|e| e.kind())?.cmd {
                Some(crate::cli::Cmd::Bridge {
                    action: BridgeCmd::Telegram { action: TelegramCmd::Token { clear, file, .. } },
                }) => Ok((clear, file)),
                _ => panic!("bridge telegram token"),
            }
        };
        let windows = r"C:\Users\Jane Doe\My Tokens\bot token.txt";
        assert_eq!(parse(&["--file", windows]), Ok((false, Some(std::path::PathBuf::from(windows)))));
        assert_eq!(
            parse(&["--file", r"\\server\share\bot.txt"]).unwrap().1.unwrap().to_str(),
            Some(r"\\server\share\bot.txt")
        );
        assert_eq!(parse(&[]), Ok((false, None)), "stdin, as before");
        assert_eq!(parse(&["--clear"]), Ok((true, None)));
        assert_eq!(parse(&["--clear", "--file", windows]), Err(clap::error::ErrorKind::ArgumentConflict));
        assert_eq!(parse(&["--file", windows, "--clear"]), Err(clap::error::ErrorKind::ArgumentConflict));
        assert_eq!(parse(&["--file"]), Err(clap::error::ErrorKind::InvalidValue), "a path is required");
        assert_eq!(parse(&["--check", "--file", windows]), Ok((false, Some(std::path::PathBuf::from(windows)))));
        assert_eq!(parse(&["--check", "--clear"]), Err(clap::error::ErrorKind::ArgumentConflict));
        assert_eq!(parse(&["--clear", "--check"]), Err(clap::error::ErrorKind::ArgumentConflict));
    }

    #[test]
    fn spaces_take_a_file_or_clear_but_not_both_nor_neither() {
        use super::BridgeCmd;
        use clap::Parser;
        let parse = |args: &[&str]| {
            let cli = crate::cli::Cli::try_parse_from([&["h0x-core", "bridge", "spaces"], args].concat());
            match cli.map_err(|e| e.kind())?.cmd {
                Some(crate::cli::Cmd::Bridge { action: BridgeCmd::Spaces { clear, file } }) => Ok((clear, file)),
                _ => panic!("bridge spaces"),
            }
        };
        let windows = r"C:\Users\Jane Doe\spaces.json";
        assert_eq!(parse(&["--file", windows]), Ok((false, Some(std::path::PathBuf::from(windows)))));
        assert_eq!(parse(&["--clear"]), Ok((true, None)));
        assert_eq!(parse(&[]), Err(clap::error::ErrorKind::MissingRequiredArgument));
        assert_eq!(parse(&["--clear", "--file", windows]), Err(clap::error::ErrorKind::ArgumentConflict));
        assert_eq!(parse(&["--file"]), Err(clap::error::ErrorKind::InvalidValue));
    }

    #[test]
    fn a_spaces_file_is_validated_whole_and_nothing_is_stored_when_it_is_not() {
        let dir = std::env::temp_dir().join(format!("h0x core spaces {}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let bridge = crate::bridge::Bridge::at(dir.join("bridge"), Default::default());
        let path = dir.join("spaces list.json");
        let store = |content: &[u8]| {
            std::fs::write(&path, content).unwrap();
            super::read_spaces(&path).and_then(|bytes| bridge.set_spaces(&bytes))
        };
        let entry = |name: &str, folder: &str| serde_json::json!({"name": name, "folder": folder});
        let list = |entries: Vec<serde_json::Value>| serde_json::to_vec(&entries).unwrap();

        // Good lists: empty, Unix, drive, UNC, a BOM in front, the longest name and folder.
        assert_eq!(store(b"[]").unwrap(), 0);
        let good = list(vec![
            entry("Work", "/home/me/work"),
            entry("Win", r"C:\Users\Jane Doe\app"),
            entry("Win2", "D:/code"),
            entry("Share", r"\\server\share\app"),
            entry(&"n".repeat(200), &format!("/{}", "f".repeat(4095))),
        ]);
        assert_eq!(store(&good).unwrap(), 5);
        assert_eq!(bridge.spaces().len(), 5);
        assert_eq!(store(&[&b"\xef\xbb\xbf"[..], b"[]"].concat()).unwrap(), 0, "a BOM from PowerShell or Notepad");
        assert!(bridge.spaces().is_empty());
        assert_eq!(store(&good).unwrap(), 5);

        // Each bad one is invalid_params and leaves the five stored.
        let too_many = list((0..1001).map(|n| entry(&format!("s{n}"), "/x")).collect());
        let exactly = list((0..1000).map(|n| entry(&format!("s{n}"), "/x")).collect());
        let bad: Vec<(Vec<u8>, &str)> = vec![
            (b"".to_vec(), "an empty file"),
            (b"not json".to_vec(), "not JSON"),
            (vec![0xff, 0xfe, b'[', b']'], "not UTF-8"),
            (b"{\"name\":\"a\",\"folder\":\"/x\"}".to_vec(), "an object, not a list"),
            (b"[{\"name\":\"a\"}]".to_vec(), "a missing folder"),
            (b"[{\"name\":1,\"folder\":\"/x\"}]".to_vec(), "a number for a name"),
            (b"[\"/x\"]".to_vec(), "a string for an entry"),
            (too_many, "1001 entries"),
            (list(vec![entry("", "/x")]), "an empty name"),
            (list(vec![entry(&"n".repeat(201), "/x")]), "a name of 201 characters"),
            (list(vec![entry("a\nb", "/x")]), "a line end in the name"),
            (list(vec![entry("a", "relative/path")]), "a relative folder"),
            (list(vec![entry("a", "")]), "an empty folder"),
            (list(vec![entry("a", "C:")]), "a drive without a folder"),
            (list(vec![entry("a", "~/work")]), "a home shorthand"),
            (list(vec![entry("a", &format!("/{}", "f".repeat(4096)))]), "a folder of 4097 characters"),
            (list(vec![entry("a", "/x\u{7}")]), "a control character in the folder"),
            (list(vec![entry("ok", "/x"), entry("bad", "x")]), "one good entry then a bad one"),
        ];
        for (content, why) in &bad {
            let e = store(content).unwrap_err();
            assert_eq!(e.kind, "invalid_params", "{why}");
            assert_eq!(bridge.spaces().len(), 5, "{why}: the stored list is untouched");
        }
        assert_eq!(store(&exactly).unwrap(), 1000, "1000 is the limit");

        // A file that is not there, a folder, and one too big to read.
        let e = super::read_spaces(&dir.join("none.json")).unwrap_err();
        assert_eq!(e.kind, "invalid_params");
        assert!(e.message.starts_with("cannot read the spaces file "), "{}", e.message);
        assert_eq!(super::read_spaces(&dir).unwrap_err().kind, "invalid_params", "a folder");
        std::fs::write(&path, vec![b' '; (8 << 20) + 1]).unwrap();
        assert_eq!(super::read_spaces(&path).unwrap_err().message, "the spaces file is too big");

        assert!(bridge.clear_spaces().unwrap());
        assert!(!bridge.clear_spaces().unwrap(), "nothing left to clear");
        assert!(bridge.spaces().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spaces_keep_duplicates_and_dot_dot_folders_as_given_but_refuse_nul_and_read_exactly_8_mib() {
        let dir = std::env::temp_dir().join(format!("h0x-core-spaces-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let bridge = crate::bridge::Bridge::at(dir.join("bridge"), Default::default());
        assert!(!bridge.clear_spaces().unwrap(), "--clear with nothing stored, not even the folder");
        let entry = |name: &str, folder: &str| serde_json::json!({"name": name, "folder": folder});
        let list = |entries: Vec<serde_json::Value>| serde_json::to_vec(&entries).unwrap();

        // Absolute with `..` inside is still absolute: kept as typed, never resolved.
        let kept = list(vec![
            entry("Dup", "/work"),
            entry("Dup", "/work"),
            entry("Up", "/work/../etc"),
            entry("WinUp", r"C:\Users\..\Windows"),
            entry("UNC", r"\\server\share\..\other"),
            entry("Ünïcode 项目", "/home/jäne/项目"),
        ]);
        assert_eq!(bridge.set_spaces(&kept).unwrap(), 6);
        let stored = bridge.spaces();
        assert_eq!(stored.len(), 6, "duplicates are not merged");
        assert_eq!((stored[2].folder.as_str(), stored[3].folder.as_str()), ("/work/../etc", r"C:\Users\..\Windows"));
        assert_eq!(stored[5].name, "Ünïcode 项目");

        for (bad, why) in [
            (list(vec![entry("a\0b", "/x")]), "a NUL in the name"),
            (list(vec![entry("a", "/x\0/y")]), "a NUL in the folder"),
            (list(vec![entry("a", "/x\u{1b}[31m")]), "an escape in the folder"),
            (list(vec![entry("a\u{7f}", "/x")]), "DEL in the name"),
            (list(vec![entry("a", "../work")]), "a relative folder with .."),
            (list(vec![entry("a", r"\work")]), "one backslash is not UNC"),
            (list(vec![entry("a", "C:work")]), "a drive-relative folder"),
        ] {
            assert_eq!(bridge.set_spaces(&bad).unwrap_err().kind, "invalid_params", "{why}");
            assert_eq!(bridge.spaces().len(), 6, "{why}: the stored list is untouched");
        }
        // A verbatim path starts with two backslashes: taken like UNC.
        assert_eq!(bridge.set_spaces(&list(vec![entry("a", r"\\?\C:\work")])).unwrap(), 1);
        assert_eq!(bridge.set_spaces(&kept).unwrap(), 6);

        // Exactly 8 MiB is read whole (then judged as JSON); one byte more is refused.
        let path = dir.join("big.json");
        std::fs::write(&path, vec![b' '; 8 << 20]).unwrap();
        assert_eq!(super::read_spaces(&path).unwrap().len(), 8 << 20);
        assert_eq!(bridge.set_spaces(&super::read_spaces(&path).unwrap()).unwrap_err().kind, "invalid_params");
        assert_eq!(bridge.spaces().len(), 6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_spaces_file_is_read_through_its_link() {
        let dir = std::env::temp_dir().join(format!("h0x-core-spaces-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.json");
        std::fs::write(&real, br#"[{"name":"a","folder":"/x"}]"#).unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(super::read_spaces(&link).unwrap(), std::fs::read(&real).unwrap());
        std::os::unix::fs::symlink(dir.join("gone.json"), dir.join("dangling.json")).unwrap();
        let e = super::read_spaces(&dir.join("dangling.json")).unwrap_err();
        assert!(e.message.starts_with("cannot read the spaces file "), "{}", e.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tunnel_minutes_are_one_to_a_day_and_default_to_an_hour() {
        use super::{BridgeCmd, TunnelCmd};
        use clap::Parser;
        let parse = |args: &[&str]| {
            let cli = crate::cli::Cli::try_parse_from([&["h0x-core", "bridge"], args].concat()).ok()?;
            match cli.cmd? {
                crate::cli::Cmd::Bridge { action: BridgeCmd::Web { tunnel: true, how, .. } }
                | crate::cli::Cmd::Bridge { action: BridgeCmd::Tunnel { action: TunnelCmd::On { how } } } => {
                    Some((how.minutes, how.yes))
                }
                _ => None,
            }
        };
        for on in [&["web", "--tunnel"][..], &["tunnel", "on"][..]] {
            let with = |extra: &[&str]| parse(&[on, extra].concat());
            assert_eq!(with(&[]), Some((60, false)), "{on:?}: an hour by default");
            assert_eq!(with(&["--for", "1"]), Some((1, false)));
            assert_eq!(with(&["--for", "1440", "--yes"]), Some((1440, true)));
            for bad in ["0", "1441", "-1", "", "1.5", "60m", "18446744073709551616"] {
                assert_eq!(with(&["--for", bad]), None, "{on:?} --for {bad:?}");
            }
        }
        assert!(crate::cli::Cli::try_parse_from(["h0x-core", "bridge", "tunnel", "off", "--for", "5"]).is_err());
        assert!(crate::cli::Cli::try_parse_from(["h0x-core", "bridge", "tunnel"]).is_err(), "on or off");
    }
}
