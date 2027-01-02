//! `h0x-core`: one API call per command. Tables for people, JSON when piped or `--json`.

use crate::api::{
    AttachParams, ExecParams, InterruptParams, KeysParams, LabelParams, ListParams, PutParams, ReadParams, RunParams,
    SendParams, SubscribeParams, TerminalParams, WaitParams,
};
use crate::client;
use crate::paths::Paths;
use crate::picker;
use crate::rpc::RpcError;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{IsTerminal, Read};

mod bridge;
mod file;
mod machine;
pub(crate) mod output;
mod session;
mod update;
mod worktree;
use bridge::*;
use file::*;
use machine::*;
use output::*;
use session::*;
use update::*;
use worktree::*;

#[derive(Parser)]
#[command(name = "h0x-core", version, about = "Hyper-0x ADE core: terminals for coding agents")]
struct Cli {
    /// JSON output even in a terminal.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start a program, or a template by name with its task: h0x-core run reviewer "review src/x.rs".
    Run(RunParams),
    /// List live terminals.
    Ls(ListParams),
    /// Show one terminal.
    Get(TerminalParams),
    /// End a terminal's program (hangup, then escalate).
    Kill(TerminalParams),
    /// Remove a finished terminal.
    Rm(TerminalParams),
    /// Set labels (key=value; key= removes).
    Label(LabelParams),
    /// Keep a live terminal after loss (--off disables).
    Keep(crate::api::KeepParams),
    /// Paste text into a terminal and press Enter (waits for a person's unfinished draft).
    Send(SendParams),
    /// Wait for your children (--children any) or one terminal; a message to you also ends it.
    Wait(WaitParams),
    /// Press named keys (enter, esc, up, ctrl+c, alt+x, f5, a...).
    Keys(KeysParams),
    /// Press the stop key and report what happened.
    Interrupt(InterruptParams),
    /// Put this terminal on a core terminal (detach: ctrl+\).
    Attach(AttachParams),
    /// Print a terminal's screen and history.
    Read(ReadParams),
    /// Send a local file beside a terminal (on its machine); prints where it landed.
    Put(PutParams),
    /// Run one program without a terminal, here or on a machine: exactly what it wrote, and its exit code.
    Exec(ExecParams),
    /// Read, write or edit a file here or on a machine: an agent's hands there.
    File {
        #[command(subcommand)]
        action: FileCmd,
    },
    /// Start, stop or inspect the core.
    Server {
        #[command(subcommand)]
        action: ServerCmd,
    },
    /// Other machines, reached over ssh.
    Machine {
        #[command(subcommand)]
        action: MachineCmd,
    },
    /// Agent sessions (Claude Code, Codex, OpenCode): list, resume, trash.
    Session {
        #[command(subcommand)]
        action: SessionCmd,
    },
    /// Git worktrees: list, create, remove, merge (used by the app).
    #[command(hide = true)]
    Worktree {
        #[command(subcommand)]
        action: WorktreeCmd,
    },
    /// Follow fact changes as they happen (one JSON line each when piped).
    Events(SubscribeParams),
    /// Remote control from paired chat accounts: pair, list, lock, audit log.
    Bridge {
        #[command(subcommand)]
        action: BridgeCmd,
    },
    /// Templates you can run by name (~/.config/h0x-core/templates).
    Templates,
    /// The agent security guard for Claude Code: status, install, and what it caught.
    Safe {
        #[command(subcommand)]
        action: SafeAction,
    },
    /// Check the skills and MCP servers an agent can use: scan, last report, quarantine, install the scanner.
    Skills {
        #[command(subcommand)]
        action: SkillsAction,
    },
    /// The skill and MCP blocker: what is on hold, and what you allow or keep off.
    Extensions {
        #[command(subcommand)]
        action: ExtensionsAction,
    },
    /// Swap this h0x-core for another build and restart (terminals keep running).
    Update {
        /// A release archive (h0x-core-<target>.tar.gz or .zip) to use, with its
        /// .minisig beside it (default: download the latest release).
        #[arg(long, value_name = "FILE", conflicts_with = "version")]
        from: Option<std::path::PathBuf>,
        /// The signature of --from, if not <FILE>.minisig.
        #[arg(long, value_name = "FILE", requires = "from")]
        signature: Option<std::path::PathBuf>,
        /// Only check the signature of --from: nothing is swapped, no core starts.
        #[arg(long, requires = "from", conflicts_with = "force")]
        check: bool,
        /// At least this release (`0.1.4`): nothing changes when this h0x-core is
        /// already that or newer.
        #[arg(long, value_name = "X.Y.Z", value_parser = release_version)]
        version: Option<String>,
        /// Allow an older version (saved state only moves forward), or a
        /// release of another protocol generation.
        #[arg(long)]
        force: bool,
    },
    /// Every API method with its JSON Schema, for app builders.
    Schema,
    /// Speak the protocol over stdin/stdout (`ssh box h0x-core connect`).
    Connect {
        /// The h0x-core session to reach, like H0X_CORE_SESSION (one command that reads
        /// the same in sh, cmd and PowerShell).
        #[arg(long)]
        session: Option<String>,
    },
    #[command(hide = true)]
    Serve,
    /// The Token Saver hook (bare `gate` reads a hook event on stdin); `gate stats` shows its savings.
    #[command(hide = true)]
    Gate {
        #[command(subcommand)]
        action: Option<GateAction>,
    },
    /// Classify a session start: `{cwd?, prompt}` JSON on stdin, the decision as JSON on stdout.
    #[command(hide = true)]
    Route,
    /// A lexical code map of the current folder: `map callers <symbol>`, `map grep <word>`.
    #[command(hide = true)]
    Map {
        #[command(subcommand)]
        action: MapAction,
    },
    #[command(hide = true)]
    Hold {
        #[arg(long)]
        socket: std::path::PathBuf,
    },
}

#[derive(Subcommand)]
enum MapAction {
    /// Every whole-word use of a symbol, with the declaration it sits in.
    Callers {
        symbol: String,
        /// The folder to search (default: the current one).
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Every line with a whole-word match.
    Grep {
        word: String,
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum SafeAction {
    /// Whether the guard is installed, what an install needs, and the guards running now.
    Status,
    /// Download and install the guard (uv and safeagents, pinned and checked) into Hyper-0x's own folder.
    Install,
    /// The guard's newest calls that were flagged or blocked, newest first.
    Calls {
        /// How many (1 to 200).
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Check a finished Claude Code session with the guard's checks, offline (needs the guard installed).
    Review {
        /// The session's id (the file name in Claude's projects folder, without .jsonl).
        #[arg(long)]
        session: String,
        /// The folder the session ran in.
        #[arg(long)]
        cwd: std::path::PathBuf,
    },
    /// Save a copy of a Claude Code session with keys, emails, home folders and public IPs redacted (the session is not changed).
    Scrub {
        /// The session's id (the file name in Claude's projects folder, without .jsonl).
        #[arg(long)]
        session: String,
        /// The folder the session ran in.
        #[arg(long)]
        cwd: std::path::PathBuf,
    },
}

#[derive(Subcommand)]
enum SkillsAction {
    /// Check every skill and MCP config now (own checks plus SkillSpector when installed) and save the report.
    Scan {
        /// The project whose `.claude/skills` and `.mcp.json` count (default: here).
        #[arg(long)]
        cwd: Option<std::path::PathBuf>,
    },
    /// Print the last saved report, without scanning again.
    Report,
    /// Move a skill the last report lists to `skills-quarantine` beside its skills folder (nothing is deleted).
    Quarantine {
        /// The skill's folder.
        path: std::path::PathBuf,
    },
    /// Download and install the skill scanner (SkillSpector, pinned and offline) into Hyper-0x's own folder.
    Install,
}

#[derive(Subcommand)]
enum ExtensionsAction {
    /// What is on hold, blocked, logged and recently decided.
    List,
    /// Look at everything now; what changed or looks risky goes on hold.
    Start(crate::extensions::calls::ExtensionStartParams),
    /// Allow items on hold, each as its `key` and `digest` from `list --json`.
    Allow {
        #[arg(required = true, value_name = "KEY DIGEST")]
        words: Vec<String>,
    },
    /// Keep an item off.
    Block(crate::extensions::calls::ExtensionKeyParams),
    /// Take back the last decision on an item.
    Undo(crate::extensions::calls::ExtensionKeyParams),
    /// Write the block log as one HTML file into an existing folder.
    Report(crate::extensions::report::ExtensionReportParams),
}

#[derive(Subcommand)]
enum GateAction {
    /// Tokens saved so far on this machine.
    Stats,
}

#[derive(Subcommand)]
enum ServerCmd {
    Start,
    Stop,
    Status,
    /// Restart the core (e.g. after an update); programs keep running.
    Restart,
}

const HELP: &str = include_str!("help.txt");
const SKILL: &str = include_str!("SKILL.md");

/// Every command a person or agent can type (for checking the help names them all).
pub fn command_names() -> Vec<String> {
    use clap::CommandFactory;
    Cli::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .map(|c| c.get_name().to_string())
        .collect()
}

/// Exit status when output goes to a closed pipe (`h0x-core --skill | head -c 0`): the unix
/// convention for death by SIGPIPE, 128 + 13, on every platform.
const BROKEN_PIPE_EXIT: i32 = 141;

/// `print!` panics when stdout is closed. On the main thread that is a person's `| head`, not a
/// bug: leave quietly. The OS error number is matched because the text is localized.
fn quiet_on_broken_pipe() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or_default();
        // EPIPE; on Windows 32 is a sharing violation, so there it is ERROR_BROKEN_PIPE and ERROR_NO_DATA.
        let codes: &[&str] = if cfg!(windows) { &["(os error 109)", "(os error 232)"] } else { &["(os error 32)"] };
        let closed = message.starts_with("failed printing to std") && codes.iter().any(|code| message.ends_with(code));
        if closed && std::thread::current().name() == Some("main") {
            std::process::exit(BROKEN_PIPE_EXIT);
        }
        default(info);
    }));
}

pub fn main() -> i32 {
    crate::platform::quiet_errors();
    let mut argv = std::env::args_os();
    if let Some(name) = argv.next().and_then(|a| crate::shim::program(&a)) {
        return crate::shim::run(name, argv.collect());
    }
    let daemon = crate::platform::daemon_startup();
    client::remember_exe();
    let args: Vec<_> = if daemon { vec!["serve".into()] } else { std::env::args_os().skip(1).collect() };
    // Only commands a person runs: the core and the holder run on "main" too, and must panic as before.
    if !matches!(args.first().and_then(|a| a.to_str()), Some("serve" | "hold")) {
        quiet_on_broken_pipe();
    }
    match args.iter().map(|a| a.to_str()).collect::<Vec<_>>().as_slice() {
        [Some("--help" | "-h" | "help")] => {
            print!("{HELP}");
            return 0;
        }
        // A hook, not a command: no help entry, no session or paths, and it must always exit 0.
        [Some("gate")] => return crate::gate::run(),
        [Some("route")] => return crate::route::run(),
        [Some("handoff")] => return crate::handoff::run(),
        [Some("hook"), Some("session"), rest @ ..] => return crate::session_hook::run(rest),
        [Some("guard"), Some("claude"), rest @ ..] if matches!(rest, [] | [Some("--places"), ..]) => {
            return crate::guard_hook::run(rest);
        }
        [Some("--skill")] => {
            print!("{SKILL}");
            return 0;
        }
        [Some("--licenses")] => {
            print!("{}", include_str!("../THIRD-PARTY-NOTICES"));
            return 0;
        }
        _ => {}
    }
    // Before parsing we can only guess (for how to print a parse error).
    let piped = !std::io::stdout().is_terminal();
    let cli = match Cli::try_parse_from(std::env::args_os().take(1).chain(args.iter().cloned())) {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() || !(piped || args.iter().any(|a| a == "--json")) => e.exit(),
        Err(e) => return fail(&RpcError::new("usage", usage_message(&e), "see `h0x-core --help`"), true),
    };
    // A tool, not a core command: no session, no paths.
    if let Some(Cmd::Map { action }) = &cli.cmd {
        let (mode, word, dir) = match action {
            MapAction::Callers { symbol, dir } => (crate::map::Mode::Callers, symbol, dir),
            MapAction::Grep { word, dir } => (crate::map::Mode::Grep, word, dir),
        };
        return crate::map::run(mode, word, dir.as_deref());
    }
    // A template's trailing flags may include --json: parse them before choosing how to print.
    let (cmd, asked) = match cli.cmd {
        Some(Cmd::Run(p)) => match Paths::from_env().and_then(|paths| flags_after_task(&paths, p)) {
            Ok((p, trailing)) => (Some(Cmd::Run(p)), cli.json || trailing),
            Err(err) => return fail(&err, cli.json || piped),
        },
        cmd => (cmd, cli.json),
    };
    let json = asked || piped;
    match run(cmd, json, asked) {
        Ok(Some(out)) => {
            print(&out, json);
            0
        }
        Ok(None) => 0,
        Err(err) => fail(&err, json),
    }
}

/// Clap's diagnostic without its usage footer, on one line: what is wrong and
/// what is missing, not just that something is.
fn usage_message(e: &clap::Error) -> String {
    let text = e.to_string();
    let lines = text.lines().take_while(|l| !l.starts_with("Usage:") && !l.starts_with("For more information"));
    let words: Vec<&str> = lines.map(str::trim).filter(|l| !l.is_empty()).collect();
    words.join(" ").trim_start_matches("error: ").to_string()
}

/// What a command printed: its JSON result and the line a person reads.
struct Out {
    json: Value,
    human: String,
}

impl Out {
    /// A record and the line made of it. Its text may come from a terminal, a transcript or another
    /// computer, so the line is made from a copy fit to print; the JSON stays exact.
    fn of(json: Value, human: impl FnOnce(&Value) -> String) -> Out {
        let human = human(&cleaned(&json));
        Out { json, human }
    }
}

/// The report as JSON, plus `report_path`: the absolute path of the Markdown report (where it will be written
/// when there is none yet), for "Open report".
fn skills_json(r: &crate::skillscan::cache::Report, state: &std::path::Path) -> Value {
    let mut v = serde_json::to_value(r).unwrap_or_default();
    let path = crate::skillscan::cache::report_path(state);
    let path = std::path::absolute(&path).unwrap_or(path);
    if let Some(o) = v.as_object_mut() {
        o.insert("report_path".into(), Value::String(path.display().to_string()));
    }
    v
}

/// Where the report is and one line on what it says.
fn skills_summary(r: &crate::skillscan::cache::Report, state: &std::path::Path) -> String {
    use crate::skillscan::cache::Color;
    let count = |c: Color| r.skills.iter().filter(|s| s.result.color == c).count();
    format!(
        "{}\n{} skills: {} red, {} yellow, {} with no known issues found; MCP servers: {}",
        crate::skillscan::cache::report_path(state).display(),
        r.skills.len(),
        count(Color::Red),
        count(Color::Yellow),
        count(Color::None),
        r.mcp.color.name()
    )
}

fn allow_request(words: &[String]) -> Result<Value, RpcError> {
    let (pairs, rest) = words.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(RpcError::new(
            "usage",
            "each KEY needs its DIGEST after it",
            "see `h0x-core extensions allow --help`",
        ));
    }
    let items: Vec<Value> = pairs.iter().map(|[key, digest]| json!({"key": key, "digest": digest})).collect();
    Ok(json!({"items": items}))
}

/// Short lines: the state, each item on hold or blocked, and the block log in one.
fn describe_extensions(r: &Value) -> String {
    let text = |v: &Value| error_text(v.as_str().unwrap_or_default()).replace('\n', " ");
    let rows = |name: &str| r[name].as_array().map(Vec::as_slice).unwrap_or_default();
    match r["state"].as_str() {
        Some("missing") => return "not checked yet: open Settings, 0x Modes, in the Hyper-0x app".into(),
        Some("broken") => return format!("the list can't be read: {}", text(&r["error"])),
        _ => {}
    }
    let mut lines = vec![format!(
        "{}: {} on hold, {} blocked",
        if r["on"] == true { "on" } else { "off" },
        rows("held").len(),
        rows("blocked").len()
    )];
    for item in rows("held") {
        lines.push(format!("held     {}  ({})", text(&item["key"]), text(&item["reason"])));
    }
    for item in rows("blocked") {
        lines.push(format!("blocked  {}", text(&item["key"])));
    }
    let newest: Vec<String> = rows("log")
        .iter()
        .take(5)
        .map(|l| format!("{} {} {}", text(&l["action"]), text(&l["kind"]), text(&l["name"])))
        .collect();
    let newest = if newest.is_empty() { String::new() } else { format!("; newest: {}", newest.join(", ")) };
    lines.push(format!("{} blocks{newest}", r["blocks"]));
    lines.join("\n")
}

fn print(out: &Out, json: bool) {
    if json {
        println!("{}", out.json);
    } else {
        println!("{}", out.human);
    }
}

/// An error may quote another computer: fit to print and not endless, its lines and tabs kept.
fn error_text(s: &str) -> String {
    let s: String = s.chars().take(8192).collect();
    s.split('\n').map(crate::map::shown_text).collect::<Vec<_>>().join("\n")
}

fn fail(err: &RpcError, json: bool) -> i32 {
    if err.kind == "cancelled" {
        // Esc in the picker: nothing to report.
    } else if json && err.kind == "rolled_back" {
        eprintln!("{}", rolled_back_body(&err.message));
    } else if json {
        let body = json!({"error": {"kind": err.kind, "message": err.message, "hint": err.hint}});
        eprintln!("{body}");
    } else {
        eprintln!("error: {}", error_text(&err.message));
        if !err.hint.is_empty() {
            eprintln!("hint: {}", error_text(&err.hint));
        }
    }
    err.exit_code()
}

fn interactive(json: bool) -> bool {
    !json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn call(paths: &Paths, method: &str, params: Value) -> Result<Value, RpcError> {
    let stream = client::connect_or_start(paths)?;
    client::call(&stream, method, params).map_err(|e| client::explain_closed(paths, e))
}

/// The given target, else a picker in a terminal, else an error naming the
/// candidates: live terminals, or with `finished` (for rm) finished ones.
fn target(paths: &Paths, given: Option<String>, json: bool, finished: bool) -> Result<String, RpcError> {
    if let Some(t) = given {
        return Ok(t);
    }
    let list = call(paths, "terminal.list", json!({"all": finished}))?;
    let state = if finished { "finished" } else { "live" };
    let live: Vec<&Value> =
        list["terminals"].as_array().into_iter().flatten().filter(|t| t["state"] == state).collect();
    if interactive(json) {
        let live: Vec<Value> = live.into_iter().cloned().collect();
        let orders: Vec<_> = orders(&live).into_iter().map(|(name, ts)| (name, items(&ts, false))).collect();
        return picker::pick("which terminal?", &orders).ok_or_else(cancelled);
    }
    let names: Vec<String> = live
        .iter()
        .map(|t| match t["name"].as_str() {
            Some(name) => format!("{} ({name})", t["address"].as_str().unwrap_or("?")),
            None => t["address"].as_str().unwrap_or("?").to_string(),
        })
        .collect();
    let message = if names.is_empty() {
        format!("no terminal given, and none are {state}")
    } else {
        format!("which terminal? {}", names.join(", "))
    };
    Err(RpcError::new("needs_target", message, "pass an address like t7 or a name"))
}

fn cancelled() -> RpcError {
    RpcError::new("cancelled", "", "")
}

/// Bare `h0x-core`: a picker with "new" on top in a terminal, an overview when piped.
fn bare(paths: &Paths, json: bool) -> Result<Option<Out>, RpcError> {
    let list = call(paths, "terminal.list", json!({}))?;
    if !interactive(json) {
        let mut r = list;
        r["commands"] = json!([
            "h0x-core run <cmd>",
            "h0x-core ls",
            "h0x-core read <t>",
            "h0x-core attach <t>",
            "h0x-core --skill"
        ]);
        let human = table(&r);
        return Ok(Some(Out { json: r, human }));
    }
    let mut choices = vec![picker::Item {
        value: String::new(),
        mark: "\x1b[36m+\x1b[39m".into(),
        head: "new".into(),
        rest: "\x1b[2ma shell here\x1b[22m".into(),
        short: "a shell here".into(),
        tail: String::new(),
        parent: None,
    }];
    // A shell on each connected machine too (`+name`: no address starts with +),
    // but not on a temporary one: a sandbox is an agent's, not a place to go.
    let connected = list["machines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["state"] == "connected" && m["temporary"] != true);
    choices.extend(connected.filter_map(|m| m["name"].as_str()).map(|name| picker::Item {
        value: format!("+{name}"),
        mark: "\x1b[36m+\x1b[39m".into(),
        head: format!("new on {name}"),
        rest: "\x1b[2ma shell there, in its home\x1b[22m".into(),
        short: format!("a shell on {name}"),
        tail: String::new(),
        parent: None,
    }));
    let terminals = list["terminals"].as_array().map(Vec::as_slice).unwrap_or_default();
    let orders: Vec<_> = orders(terminals)
        .into_iter()
        .map(|(name, ts)| (name, choices.iter().cloned().chain(items(&ts, false)).collect()))
        .collect();
    let chosen = picker::pick("h0x-core", &orders).ok_or_else(cancelled)?;
    let address = if chosen.is_empty() {
        // Our shell if we have one, else the machine's own (Windows has no $SHELL).
        let argv: Vec<String> = std::env::var("SHELL").into_iter().filter(|s| !s.is_empty()).collect();
        let r = call(paths, "terminal.run", json!({"argv": argv, "cwd": here()}))?;
        r["address"].as_str().unwrap_or_default().to_string()
    } else if let Some(machine) = chosen.strip_prefix('+') {
        // No program: its own shell, whatever that is there.
        let r = call(paths, "terminal.run", json!({"on": machine}))?;
        r["address"].as_str().unwrap_or_default().to_string()
    } else {
        chosen
    };
    eprintln!("{}", crate::attach::run(paths, &address, false, 0)?);
    Ok(None)
}

/// `json`: print JSON (asked, or piped). `asked`: `--json` itself, not a
/// program's argument that happens to read `--json`.
fn run(cmd: Option<Cmd>, json: bool, asked: bool) -> Result<Option<Out>, RpcError> {
    let paths = Paths::from_env_for(!matches!(cmd, Some(Cmd::Safe { .. } | Cmd::Skills { .. })))?;
    let Some(cmd) = cmd else {
        return bare(&paths, json);
    };
    let call = |method: &str, params: Value| call(&paths, method, params);
    let target = |given: Option<String>| target(&paths, given, json, false);
    // Commands that can open the picker take an empty target to mean "pick".
    let pick = |given: String| target((!given.is_empty()).then_some(given));
    let pick_finished = |given: String| crate::cli::target(&paths, (!given.is_empty()).then_some(given), json, true);
    Ok(Some(match cmd {
        Cmd::Serve => {
            crate::platform::prepare_core();
            crate::server::serve().map_err(|e| RpcError::internal(e.to_string()))?;
            return Ok(None);
        }
        Cmd::Gate { action: None } => std::process::exit(crate::gate::run()),
        Cmd::Route => std::process::exit(crate::route::run()),
        Cmd::Map { .. } => unreachable!("`map` is dispatched before the session is read"),
        Cmd::Gate { action: Some(GateAction::Stats) } => {
            // Never starts a core: without one the counter file says the same.
            let json = match client::connect_existing(&paths) {
                Some(stream) => client::call(&stream, "gate.stats", json!({}))?,
                None => {
                    let stats = crate::gate::read_stats(&paths.state).map_err(|e| RpcError::internal(e.to_string()))?;
                    serde_json::to_value(stats).unwrap_or_default()
                }
            };
            let n = |k: &str| json[k].as_u64().unwrap_or(0);
            let human = format!(
                "Token Saver: {} tokens saved ({} outputs, {} bytes in, {} shown)",
                n("tokens_saved"),
                n("outputs"),
                n("bytes_in"),
                n("bytes_shown")
            );
            Out { json, human }
        }
        Cmd::Safe { action } => match action {
            // Files only: no core is started or asked.
            SafeAction::Status => {
                let json = crate::safeagents::status_json(&paths.state, crate::safe_install::has_python312());
                let human = if json["installed"] == true {
                    format!("safeagents installed at {}", json["path"].as_str().unwrap_or_default())
                } else {
                    format!(
                        "safeagents is not installed (needs about {} MB download, {} MB disk): h0x-core safe install",
                        json["needs"]["total_download_mb"], json["needs"]["disk_mb"]
                    )
                };
                Out { json, human }
            }
            SafeAction::Install => {
                let _one = crate::safeagents::install_lock(&paths.state)?;
                crate::safe_install::install(&paths.state, &mut |line| eprintln!("{line}"))?;
                Out { json: json!({"installed": true}), human: "safeagents installed".into() }
            }
            SafeAction::Calls { limit } => {
                let journal = crate::safeagents::journal_path()
                    .ok_or_else(|| RpcError::internal("no home folder".to_string()))?;
                let mut json = crate::safeagents::calls_json(&journal, limit);
                crate::safe_who::fill(&mut json, &paths.state);
                Out::of(json, |json| {
                    let rows: Vec<String> = json["calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|c| {
                            format!(
                                "{:<6} {}  {}",
                                c["verdict"].as_str().unwrap_or("?"),
                                c["command"].as_str().unwrap_or(""),
                                c["finding"].as_str().unwrap_or("")
                            )
                        })
                        .collect();
                    if rows.is_empty() { "no flagged or blocked calls".to_string() } else { rows.join("\n") }
                })
            }
            SafeAction::Review { session, cwd } => {
                let json = crate::safe_review::review(&paths.state, &session, &cwd)?;
                Out::of(json, crate::safe_review::summary)
            }
            SafeAction::Scrub { session, cwd } => {
                let json = crate::safe_review::scrub(&paths.state, &session, &cwd)?;
                Out::of(json, |json| {
                    let found = json["found"].as_u64().unwrap_or(0);
                    format!(
                        "{found} string{} redacted, copy saved at {}",
                        if found == 1 { "" } else { "s" },
                        json["path"].as_str().unwrap_or_default()
                    )
                })
            }
        },
        Cmd::Skills { action } => match action {
            // Files and the local scanner only: no core is started or asked.
            SkillsAction::Scan { cwd } => {
                let cwd = match cwd {
                    Some(c) => std::path::absolute(&c)
                        .map_err(|e| RpcError::new("usage", format!("--cwd {}: {e}", c.display()), ""))?,
                    None => std::env::current_dir().map_err(|e| RpcError::internal(e.to_string()))?,
                };
                if !cwd.is_dir() {
                    return Err(RpcError::new(
                        "usage",
                        format!("--cwd {} is not an existing folder", cwd.display()),
                        "see `h0x-core skills scan --help`",
                    ));
                }
                let report = crate::skillscan::scan_now(&paths.state, &cwd)?;
                let human = skills_summary(&report, &paths.state);
                Out { json: skills_json(&report, &paths.state), human }
            }
            SkillsAction::Report => {
                let report = crate::skillscan::cache::last_report(&paths.state);
                let human = skills_summary(&report, &paths.state);
                Out { json: skills_json(&report, &paths.state), human }
            }
            SkillsAction::Quarantine { path } => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or_default();
                let moved = crate::skillscan::quarantine(&paths.state, &path, now)?;
                Out {
                    json: json!({"quarantined": moved.display().to_string()}),
                    human: format!("moved to {}", moved.display()),
                }
            }
            SkillsAction::Install => {
                let _one = crate::safeagents::install_lock(&paths.state)?;
                crate::safe_install::install_skillspector(&paths.state, &mut |line| eprintln!("{line}"))?;
                Out { json: json!({"installed": true}), human: "SkillSpector installed".into() }
            }
        },
        Cmd::Extensions { action } => match action {
            ExtensionsAction::List => {
                let r = call("extensions.list", json!({}))?;
                let human = describe_extensions(&r);
                Out { json: r, human }
            }
            ExtensionsAction::Start(p) => {
                // A running core of an older build would allow what is new without a word.
                if p.hold_all
                    && !call("hello", json!({}))?["features"]
                        .as_array()
                        .is_some_and(|all| all.iter().any(|f| f == crate::api::HOLD_ALL))
                {
                    return Err(RpcError::new(
                        "unsupported",
                        "unknown command: the running core is older and does not have --hold-all; nothing was changed",
                        "run `h0x-core server restart`",
                    ));
                }
                let r = call("extensions.start", to(&p))?;
                let agents = r["agents"].as_u64().map_or_else(String::new, |n| format!(", {n} agents"));
                let human = format!(
                    "{} skills, {} plugins, {} MCP servers{agents}: {} on, {} on hold",
                    r["skills"], r["plugins"], r["servers"], r["on"], r["held"]
                );
                Out { json: r, human }
            }
            ExtensionsAction::Allow { words } => {
                let r = call("extensions.allow", allow_request(&words)?)?;
                Out { json: r, human: "allowed".into() }
            }
            ExtensionsAction::Block(p) => Out { json: call("extensions.block", to(&p))?, human: "blocked".into() },
            ExtensionsAction::Undo(p) => Out { json: call("extensions.undo", to(&p))?, human: "undone".into() },
            ExtensionsAction::Report(mut p) => {
                // The core's own folder is not the caller's; an empty one is left for it to refuse.
                p.folder = std::path::absolute(&p.folder).unwrap_or(p.folder);
                let r = call("extensions.report", to(&p))?;
                let human = error_text(r["path"].as_str().unwrap_or_default());
                Out { json: r, human }
            }
        },
        Cmd::Hold { socket } => {
            crate::holder::run(socket).map_err(|e| RpcError::internal(e.to_string()))?;
            return Ok(None);
        }
        Cmd::Attach(p) => {
            let message = crate::attach::run(&paths, &pick(p.terminal)?, p.observe, p.history)?;
            eprintln!("{message}");
            return Ok(None);
        }
        Cmd::Wait(mut p) => {
            if p.children.is_none() {
                p.terminal = Some(target(p.terminal)?);
            }
            p.caller = Some(caller());
            let r = call("terminal.wait", to(&p))?;
            let human = describe_wait(&r);
            Out { json: r, human }
        }
        Cmd::Send(mut p) => {
            if p.text == "-" {
                p.text = piped_text()?;
            }
            p.caller = Some(caller());
            let r = call("terminal.send", to(&p))?;
            Out::of(r, |r| {
                let started = match r["started"].as_bool() {
                    Some(true) => "it started working",
                    Some(false) => "it did not start working",
                    None => "it doesn't report status",
                };
                let mut human =
                    format!("sent at turn {} ({}); {started}", r["turn"], r["status"].as_str().unwrap_or("no status"));
                if !r["wait"].is_null() {
                    human = format!("{human}\n{}", describe_wait(&r["wait"]));
                }
                human
            })
        }
        Cmd::Keys(mut p) => {
            p.caller = Some(caller());
            let r = call("terminal.keys", to(&p))?;
            Out { json: r, human: "keys sent".into() }
        }
        Cmd::Interrupt(mut p) => {
            p.terminal = pick(p.terminal)?;
            let r = call("terminal.interrupt", to(&p))?;
            let text = |r: &Value, k: &str| r[k].as_str().unwrap_or("?").to_string();
            Out::of(r, |r| format!("sent {}: {}", text(r, "key"), text(r, "outcome")))
        }
        Cmd::Run(mut p) => {
            if p.on.is_none() {
                p.cwd = from_here(p.cwd); // our folder means nothing on another machine
            }
            p.caller = Some(caller());
            if let Some(line) = shell_line(&p.argv) {
                (p.line, p.argv) = (Some(line), Vec::new());
            }
            p.wait = !p.bg;
            // Not without a program: that is a shell for a person to attach to.
            if p.bg && (p.line.is_some() || !p.argv.is_empty()) {
                crate::api::no_pagers(&mut p.env);
            }
            p.die_with_parent = !p.outlive_parent; // what an older core reads
            let r = call("terminal.run", to(&p))?;
            if p.wait && !asked {
                return ran(&r);
            }
            let shown = cleaned(&r);
            let mut human = format!("{} started", shown["address"].as_str().unwrap_or("?"));
            if let Some(first) = shown.get("first_message") {
                match first["sent"].as_bool() {
                    Some(true) => human.push_str("; first message sent"),
                    _ => human
                        .push_str(&format!("; first message NOT sent: {}", first["reason"].as_str().unwrap_or("?"))),
                }
            }
            let mut json = short(&r);
            for key in ["first_message", "wait", "output"] {
                if let Some(v) = r.get(key) {
                    json[key] = v.clone();
                }
            }
            Out { json, human }
        }
        Cmd::Ls(p) => {
            let r = call("terminal.list", to(&p))?;
            let human = table(&r);
            let rows: Vec<Value> = r["terminals"].as_array().into_iter().flatten().map(short).collect();
            let mut json = json!({"terminals": rows, "hidden_finished": r["hidden_finished"]});
            if let Some(machines) = r["machines"].as_array().filter(|m| !m.is_empty()) {
                let keep = |m: &Value| -> Value {
                    let fields = ["name", "state", "since_ms", "why"].into_iter();
                    fields
                        .filter_map(|k| m.get(k).filter(|v| !v.is_null()).map(|v| (k.to_string(), v.clone())))
                        .collect::<serde_json::Map<_, _>>()
                        .into()
                };
                json["machines"] = machines.iter().map(keep).collect();
            }
            Out { json, human }
        }
        Cmd::Get(mut p) => {
            (p.terminal, p.caller) = (pick(p.terminal)?, Some(caller()));
            let r = call("terminal.get", to(&p))?;
            let human = describe(&r);
            Out { json: r, human }
        }
        Cmd::Kill(mut p) => {
            (p.terminal, p.caller) = (pick(p.terminal)?, Some(caller()));
            let r = call("terminal.kill", to(&p))?;
            let human = describe(&r);
            Out { json: r, human }
        }
        Cmd::Rm(mut p) => {
            p.terminal = pick_finished(p.terminal)?;
            let r = call("terminal.rm", to(&p))?;
            Out::of(r, |r| format!("removed {}", r["removed"].as_str().unwrap_or("?")))
        }
        Cmd::Keep(p) => {
            let r = call("terminal.keep", to(&p))?;
            let human = describe(&r);
            Out { json: r, human }
        }
        Cmd::Label(p) => {
            let r = call("terminal.label", to(&p))?;
            let human = describe(&r);
            Out { json: r, human }
        }
        Cmd::Read(mut p) => {
            p.terminal = pick(p.terminal)?;
            p.caller = Some(caller());
            let r = call("terminal.read", to(&p))?;
            let mut human = r["text"].as_str().unwrap_or_default().to_string();
            if r["why"] == "working" {
                human.push_str("\n[h0x-core] only its screen: it is working; read again once it stops for its history");
            } else if let Some(state @ ("blocked" | "error")) = r["why"].as_str() {
                human.push_str(&format!(
                    "\n[h0x-core] only its screen: it is {state}; history is not scrolled in this state"
                ));
            } else if r["complete"] == false {
                human.push_str("\n[h0x-core] incomplete: older output may be missing");
            }
            // Its output is text: plain even when piped, JSON only when asked.
            if !asked {
                println!("{human}");
                return Ok(None);
            }
            Out { json: r, human }
        }
        Cmd::Put(mut p) => {
            // No more is read than shows that the file is over the limit.
            let max = crate::put::MAX_BYTES;
            let mut bytes = Vec::new();
            std::fs::File::open(&p.name)
                .and_then(|file| file.take(max as u64 + 1).read_to_end(&mut bytes))
                .map_err(|e| RpcError::new("usage", format!("cannot read {}: {e}", p.name), ""))?;
            if bytes.len() > max {
                return Err(RpcError::invalid_params(format!("at most {} MB per put", max >> 20)));
            }
            p.data = crate::put::encode(&bytes);
            let r = call("terminal.put", to(&p))?;
            Out::of(r, |r| r["path"].as_str().unwrap_or_default().to_string())
        }
        Cmd::Exec(mut p) => {
            if p.on.is_none() {
                p.cwd = from_here(p.cwd);
            }
            if let Some(line) = shell_line(&p.argv) {
                (p.line, p.argv) = (Some(line), Vec::new());
            }
            if p.stdin {
                p.input = Some(crate::put::encode(&piped(crate::exec::MAX_STDIN)?));
            }
            let r = call("machine.exec", to(&p))?;
            if !asked {
                exec_out(&r);
            }
            Out { json: r, human: String::new() }
        }
        Cmd::Connect { session } => {
            let paths = match session {
                Some(s) => {
                    // SAFETY: no other thread runs yet; a core this starts inherits it.
                    unsafe { std::env::set_var("H0X_CORE_SESSION", s) };
                    Paths::from_env()?
                }
                None => paths,
            };
            connect(&paths)?;
            return Ok(None);
        }
        Cmd::Events(p) => {
            follow_events(&paths, to(&p), json)?;
            return Ok(None);
        }
        Cmd::Templates => {
            let r = call("templates.list", json!({}))?;
            Out::of(r, |r| {
                let rows: Vec<String> = r["templates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| match t["error"].as_str() {
                        Some(e) => format!("{:<16} (broken: {e})", t["name"].as_str().unwrap_or("?")),
                        None => {
                            format!(
                                "{:<16} {}",
                                t["name"].as_str().unwrap_or("?"),
                                t["description"].as_str().unwrap_or("")
                            )
                        }
                    })
                    .collect();
                if rows.is_empty() {
                    format!("no templates yet: add markdown files to {}", crate::templates::dir(&paths).display())
                } else {
                    rows.join("\n")
                }
            })
        }
        Cmd::Schema => {
            let r = call("rpc.discover", json!({}))?;
            let human = serde_json::to_string_pretty(&r).unwrap_or_default();
            Out { json: r, human }
        }
        Cmd::Server { action: action @ (ServerCmd::Start | ServerCmd::Status | ServerCmd::Restart) } => {
            if matches!(action, ServerCmd::Restart)
                && let Some(stream) = client::connect_existing(&paths)
            {
                client::call(&stream, "server.restart", json!({}))?;
                wait_closed(&stream);
            }
            let r = if crate::platform::status_may_start_core() {
                call("server.status", json!({}))?
            } else {
                let stream = if matches!(action, ServerCmd::Status) {
                    client::require_existing(&paths)?
                } else {
                    client::connect_or_start_explicit(&paths)?
                };
                client::call(&stream, "server.status", json!({}))?
            };
            let id = r["core"]["id"].as_str().unwrap_or("?");
            let human = format!(
                "core {} ({}) running, pid {}, up {}s",
                r["core"]["name"].as_str().unwrap_or("?"),
                id.get(..8).unwrap_or(id),
                r["pid"],
                r["uptime_ms"].as_u64().unwrap_or(0) / 1000
            ) + if r["keep_awake"] == true { ", keeping the machine awake" } else { "" };
            Out { json: r, human }
        }
        Cmd::Server { action: ServerCmd::Stop } => stop(&paths)?,
        Cmd::Update { from: None, version, force, .. } => {
            let this = format!("h0x-core {}", env!("CARGO_PKG_VERSION"));
            if let Some(v) = &version
                && !force
                && !older(&this, &format!("h0x-core {v}"))
            {
                let human = format!("{this} is already {v} or newer");
                return Ok(Some(up_to_date(&paths, v, human)?));
            }
            // Only when asked: h0x-core never checks for updates on its own.
            let scratch = crate::releases::Scratch::new()?;
            let m = crate::releases::manifest(version.as_deref(), &scratch.0)?;
            // Apps and scripts built for this generation would break on another one.
            if m.generation != crate::api::GENERATION && !force {
                return Err(RpcError::new(
                    "refused",
                    format!(
                        "h0x-core {} speaks protocol generation {}, this h0x-core {}: apps built for it would stop working",
                        m.version,
                        m.generation,
                        crate::api::GENERATION
                    ),
                    "update the apps that use h0x-core first, then h0x-core update --force",
                ));
            }
            // --force never takes an older "latest": the list may be an old one served again.
            if version.is_none() && force && older(&format!("h0x-core {}", m.version), &this) {
                return Err(RpcError::new(
                    "refused",
                    format!("the latest release list says {}, older than this {this}", m.version),
                    "h0x-core update --version <version> goes back on purpose",
                ));
            }
            if version.is_none() && !force && !older(&this, &format!("h0x-core {}", m.version)) {
                let human = format!("{this} is up to date (latest release: {})", m.version);
                up_to_date(&paths, &m.version, human)?
            } else {
                let file = crate::releases::download(&m, &crate::releases::this_target(), &scratch.0)?;
                let mut out = update(&paths, &file, force)?;
                out.json["release"] = m.version.into();
                out
            }
        }
        Cmd::Update { from: Some(from), signature, check: true, .. } => {
            crate::releases::verify_archive(&from, signature.as_deref())?;
            let human = format!("{}: signed by the h0x-core release key", from.display());
            Out { json: json!({"verified": from.display().to_string()}), human }
        }
        Cmd::Update { from: Some(from), signature, force, .. } => {
            let scratch = crate::releases::Scratch::new()?;
            update(&paths, &crate::releases::from_file(&from, signature.as_deref(), &scratch.0)?, force)?
        }
        Cmd::Machine { action } => machine(&paths, action, call)?,
        Cmd::Session { action } => session(action, call)?,
        Cmd::Worktree { action } => worktree(action, call)?,
        Cmd::Bridge { action } => bridge(&paths, action, asked)?,
        Cmd::File { action } => match file(action, asked, call)? {
            Some(out) => out,
            None => return Ok(None),
        },
    }))
}

/// A template's task is plain text, so `--name x` after it is h0x-core's, not part
/// of the task. A program's arguments stay its own.
/// Flags given before the program stay; flags after the task are added.
/// Also says whether those flags asked for --json.
fn flags_after_task(paths: &Paths, p: RunParams) -> Result<(RunParams, bool), RpcError> {
    let Some((q, json)) = trailing_flags(paths, &p.argv)? else { return Ok((p, false)) };
    let merged = RunParams {
        argv: q.argv,
        name: q.name.or(p.name),
        cwd: q.cwd.or(p.cwd),
        on: q.on.or(p.on),
        labels: [p.labels, q.labels].concat(),
        parent: q.parent.or(p.parent),
        no_parent: p.no_parent || q.no_parent,
        no_notify: p.no_notify || q.no_notify,
        outlive_parent: p.outlive_parent || q.outlive_parent,
        rm: p.rm || q.rm,
        keep: p.keep || q.keep,
        bg: p.bg || q.bg,
        timeout: q.timeout.or(p.timeout),
        ..p
    };
    if merged.parent.is_some() && merged.no_parent {
        return Err(RpcError::new("usage", "--parent and --no-parent together", "see `h0x-core run --help`"));
    }
    Ok((merged, json))
}

/// The task with h0x-core's flags moved out of it, parsed on their own (behind a
/// `--`, so a flag missing its value can't take the template's name).
fn trailing_flags(paths: &Paths, argv: &[String]) -> Result<Option<(RunParams, bool)>, RpcError> {
    use clap::CommandFactory;
    if argv.len() < 2 || !matches!(crate::templates::load(paths, &argv[0]), Ok(Some(_))) {
        return Ok(None);
    }
    let cli = Cli::command();
    let Some(run) = cli.find_subcommand("run") else { return Ok(None) };
    let (mut flags, mut task) = (Vec::new(), Vec::new());
    let mut rest = argv[1..].iter();
    while let Some(a) = rest.next() {
        let long = a.strip_prefix("--").map(|l| l.split('=').next().unwrap_or(l));
        match long.and_then(|l| run.get_arguments().chain(cli.get_arguments()).find(|arg| arg.get_long() == Some(l))) {
            Some(arg) => {
                flags.push(a.clone());
                if arg.get_action().takes_values() && !a.contains('=') {
                    flags.extend(rest.next().cloned());
                }
            }
            None => task.push(a.clone()),
        }
    }
    if flags.is_empty() {
        return Ok(None);
    }
    let args = ["h0x-core".to_string(), "run".into()]
        .into_iter()
        .chain(flags)
        .chain(["--".into(), argv[0].clone()])
        .chain(task);
    match Cli::try_parse_from(args) {
        Ok(Cli { cmd: Some(Cmd::Run(q)), json, .. }) => Ok(Some((q, json))),
        Ok(_) => Ok(None),
        Err(e) => Err(RpcError::new("usage", usage_message(&e), "see `h0x-core run --help`")),
    }
}

/// A request as the JSON the API takes.
fn to(params: &impl serde::Serialize) -> Value {
    serde_json::to_value(params).unwrap_or_default()
}

/// One string with spaces or shell signs is a shell line, as in a bash tool.
pub(crate) fn shell_line(argv: &[String]) -> Option<String> {
    let shell_sign = |c: char| c.is_whitespace() || ";|&<>$`*?(){}~'\"".contains(c);
    match argv {
        [line] if line.contains(shell_sign) => Some(line.clone()),
        _ => None,
    }
}

/// The directory we run in, as the shell names it ($PWD keeps symlinks like
/// macOS /var/tmp), else as the OS resolves it.
fn here() -> Option<String> {
    let real = std::env::current_dir().ok()?;
    let logical = std::env::var("PWD").ok().filter(|p| std::fs::canonicalize(p).ok() == real.canonicalize().ok());
    Some(logical.unwrap_or_else(|| real.display().to_string()))
}

/// What `send <terminal> -` types: the piped text, without the BOM Windows PowerShell 5.1 puts
/// first or the line end a shell adds (send presses Enter itself).
fn piped_text() -> Result<String, RpcError> {
    let text =
        String::from_utf8(piped(1 << 20)?).map_err(|_| RpcError::invalid_params("what is piped in is not text"))?;
    let text = text.trim_start_matches('\u{feff}').trim_end_matches(['\r', '\n']);
    if text.is_empty() {
        return Err(RpcError::new("usage", "nothing piped in", "pipe it in: h0x-core send <terminal> - < file"));
    }
    Ok(text.to_string())
}

/// A folder here as the caller means it: relative ones start where h0x-core runs,
/// not where the core does.
fn from_here(cwd: Option<String>) -> Option<String> {
    match (cwd, here()) {
        (Some(cwd), Some(here)) => Some(std::path::Path::new(&here).join(cwd).display().to_string()),
        (cwd, here) => cwd.or(here),
    }
}

/// Who is asking: this h0x-core terminal, else the shell or script that ran us.
fn caller() -> String {
    client::terminal_id().unwrap_or_else(|| format!("ppid:{}", crate::platform::parent_pid()))
}

/// Prints the snapshot, then every notification until the core goes away.
fn follow_events(paths: &Paths, params: Value, json: bool) -> Result<(), RpcError> {
    use std::io::BufRead;
    let stream = client::connect_or_start(paths)?;
    let mut reader = std::io::BufReader::new(&stream);
    let snapshot = client::call_buffered(&mut reader, "events.subscribe", params)?;
    if json {
        println!("{snapshot}");
    } else {
        println!("{}", table(&json!({"terminals": snapshot["terminals"]})));
    }
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if json {
            println!("{line}");
            continue;
        }
        let msg = cleaned(&serde_json::from_str(&line).unwrap_or_default());
        let p = &msg["params"];
        match msg["method"].as_str() {
            Some("event") if p["type"] == "doc" => {
                let name = p["data"]["name"].as_str().unwrap_or("?");
                let machine = p["machine"].as_str().map(|m| format!("{m}/")).unwrap_or_default();
                println!("{machine}{name}  doc  version {}", p["data"]["version"]);
            }
            Some("event") => println!(
                "{:<6} {:<10} {}",
                p["terminal"].as_str().unwrap_or("?"),
                p["type"].as_str().unwrap_or("?"),
                p["data"]
            ),
            Some("missed") => {
                println!("[missed some events; {} terminals now]", p["terminals"].as_array().map_or(0, Vec::len))
            }
            _ => {}
        }
    }
    Ok(())
}

/// Stops the core and returns once it has exited (its connection closes).
fn stop(paths: &Paths) -> Result<Out, RpcError> {
    let Some(stream) = client::connect_existing(paths) else {
        crate::restart::discard_if_stopped(paths);
        return Ok(Out { json: json!({"stopped": false}), human: "no core running".into() });
    };
    let r = client::call(&stream, "server.stop", json!({}))?;
    wait_closed(&stream);
    Ok(Out { json: r, human: "core stopped".into() })
}

/// A run that waited: its output as text (like read), a last line when there
/// is more to say, and the program's exit code as h0x-core's (124: still running).
fn ran(r: &Value) -> Result<Option<Out>, RpcError> {
    use std::io::Write;
    // The program's output stays as it is; everything said about it is made fit to print.
    let shown = cleaned(r);
    let t = shown["address"].as_str().unwrap_or("?");
    // An older h0x-core (on another machine) ignores the wait: it only started it.
    if r.get("wait").is_none() {
        let fix = t.split_once('/').map(|(m, _)| format!(": h0x-core machine update {m}")).unwrap_or_default();
        println!("[h0x-core] started as {t}, not waited on: that h0x-core is older{fix}");
        std::process::exit(0);
    }
    let w = &shown["wait"];
    let status = w["status"].as_str().unwrap_or("no status");
    let (note, code) = match w["reason"].as_str() {
        Some("timeout") => (Some(format!("still running as {t}: h0x-core wait {t}, h0x-core read {t}")), 124),
        Some("exit") => match (w["exit_code"].as_i64(), w["signal"].as_i64()) {
            (Some(0), _) => (None, 0),
            (Some(c), _) => (Some(format!("{t} exited (exit {c})")), c as i32),
            (_, Some(sig)) => (Some(format!("{t} ended by signal {sig}")), 128 + sig as i32),
            _ => (Some(format!("{t} ended")), 1),
        },
        _ if status == "blocked" => {
            (Some(format!("{t} is blocked: read it, then answer with h0x-core send or h0x-core keys")), 0)
        }
        _ => (Some(format!("{t} is {status}: h0x-core send {t} <text>")), 0),
    };
    let mut text = r["output"].as_str().unwrap_or_default().trim_end().to_string();
    if let Some(first) = shown.get("first_message").filter(|f| f["sent"] != true) {
        text.push_str(&format!("\n[h0x-core] first message NOT sent: {}", first["reason"].as_str().unwrap_or("?")));
    }
    if let Some(note) = note {
        text.push_str(&format!("\n[h0x-core] {note}"));
    }
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}", text.trim_start_matches('\n')).and_then(|_| out.flush());
    std::process::exit(code);
}

/// The core closes every connection when its process exits.
fn wait_closed(stream: &crate::platform::Stream) {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30))).ok();
    let _ = (&*stream).read_to_end(&mut Vec::new());
}

/// Copies bytes between stdin/stdout and the core: plain or framed, untouched,
/// inside our encryption if the first line asks for it.
fn connect(paths: &Paths) -> Result<(), RpcError> {
    let stream = client::connect_or_start(paths)?;
    let mut to_core = stream.try_clone().map_err(|e| RpcError::internal(e.to_string()))?;
    let owed = std::sync::Arc::new(std::sync::Mutex::new(Owed::default()));
    let input = owed.clone();
    // Unbuffered: std's stdout holds bytes until a newline, and frames have none.
    let stdout: &'static std::fs::File = Box::leak(Box::new(crate::platform::console::stdout()));
    let out = std::sync::Arc::new(ToCaller::new(Box::new(stdout)));
    let to_caller = out.clone();
    let state = paths.state.clone();
    std::thread::spawn(move || {
        let mut stdin = crate::platform::console::stdin();
        take_input(std::io::BufReader::new(&mut *stdin), &to_caller, &state, &mut to_core, &input);
        let mut owed = input.lock().unwrap();
        owed.input_done = true;
        // A pipe can't half-close, so on Windows the core never sees this end:
        // close once every plain request has its reply.
        if cfg!(unix) || owed.replies == 0 {
            let _ = to_core.shutdown(std::net::Shutdown::Write);
        }
    });
    let mut buf = [0u8; 64 * 1024];
    let mut counting = true;
    while let Ok(n @ 1..) = (&stream).read(&mut buf) {
        if std::io::Write::write_all(&mut *out.lock().unwrap(), &buf[..n]).is_err() {
            break;
        }
        let mut owed = owed.lock().unwrap();
        // Plain replies are one line each, in order.
        for _ in buf[..n].iter().filter(|b| **b == b'\n') {
            if !counting {
                break;
            }
            owed.replies = owed.replies.saturating_sub(1);
            counting = !(owed.plain_ended && owed.replies == 0);
        }
        if cfg!(windows) && owed.input_done && owed.replies == 0 {
            break;
        }
    }
    Ok(())
}

/// Plain-mode replies the caller is still owed.
#[derive(Default)]
struct Owed {
    replies: usize,
    /// A framed `hello` or `events.subscribe` was sent: nothing after it is a plain reply.
    plain_ended: bool,
    input_done: bool,
}

/// Where the caller's output goes: as it is, or sealed once our layer is on.
type ToCaller = std::sync::Mutex<Box<dyn std::io::Write + Send>>;

/// `forward`, after a look at the first line: `secure` is answered here and never reaches the core.
fn take_input(
    mut from: impl std::io::BufRead,
    out: &ToCaller,
    state: &std::path::Path,
    to_core: &mut impl std::io::Write,
    owed: &std::sync::Mutex<Owed>,
) {
    let mut first = Vec::new();
    if !matches!(from.read_until(b'\n', &mut first), Ok(1..)) {
        return;
    }
    let request: Value = serde_json::from_slice(&first).unwrap_or_default();
    if request["method"] != "secure" {
        return forward(&mut std::io::Cursor::new(first).chain(from), to_core, owed);
    }
    let failed = |message: String, hint: &str| RpcError::new("secure_failed", message, hint);
    let accepted = crate::line::key(state)
        .map_err(|e| failed(e.to_string(), "fix this on the computer you connect to"))
        .and_then(|key| {
            crate::line::accept(request["params"]["hello"].as_str().unwrap_or_default(), &key).map_err(|e| {
                failed(format!("the encryption could not be set up: {e}"), "update h0x-core on both computers")
            })
        });
    let answer = |result| format!("{}\n", crate::rpc::response(request["id"].clone(), result));
    // The core is sent nothing before the switch below, so none of its replies can pass in the clear.
    let mut out = out.lock().unwrap();
    let (hello, channel) = match accepted {
        Ok(accepted) => accepted,
        Err(e) => {
            let _ = std::io::Write::write_all(&mut *out, answer(Err(e)).as_bytes());
            return;
        }
    };
    if std::io::Write::write_all(&mut *out, answer(Ok(json!({"hello": hello}))).as_bytes()).is_err() {
        return;
    }
    let plain = std::mem::replace(&mut *out, Box::new(std::io::sink()));
    let (opening, sealing) = crate::line::blocking(channel, from, plain);
    *out = Box::new(sealing);
    drop(out);
    forward(&mut std::io::BufReader::new(opening), to_core, owed);
}

/// Forwards the caller's input, counting the plain-mode lines the core answers.
fn forward(from: &mut impl std::io::BufRead, to: &mut impl std::io::Write, owed: &std::sync::Mutex<Owed>) {
    let mut line = Vec::new();
    loop {
        line.clear();
        if !matches!(from.read_until(b'\n', &mut line), Ok(1..)) {
            return;
        }
        // Input that ends mid-line still ends that line, as EOF does on Unix.
        if line.last() != Some(&b'\n') {
            line.push(b'\n');
        }
        let (answered, last) = plain_line(&line);
        {
            let mut owed = owed.lock().unwrap();
            owed.replies += usize::from(answered);
            owed.plain_ended |= last;
        }
        if to.write_all(&line).is_err() {
            return;
        }
        if last {
            return pump(from, to);
        }
    }
}

/// Whether the core answers this plain-mode line, and whether plain mode ends after it.
fn plain_line(line: &[u8]) -> (bool, bool) {
    let text = String::from_utf8_lossy(line);
    if text.trim().is_empty() {
        return (false, false);
    }
    let Ok(request) = serde_json::from_str::<Value>(&text) else { return (true, false) };
    let method = request["method"].as_str();
    // A notification (a method, no id) is the one message without a reply.
    let answered = method.is_none() || request.get("id").is_some();
    let last = method == Some("events.subscribe") || (method == Some("hello") && request["params"]["framed"] == true);
    (answered, last)
}

fn pump(from: &mut impl Read, to: &mut impl std::io::Write) {
    let mut buf = [0u8; 64 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buf) {
        if to.write_all(&buf[..n]).is_err() {
            return;
        }
    }
}

/// Which API method each command calls. Methods missing here are API-only.
pub const COMMANDS: &[(&str, &str)] = &[
    ("run", "terminal.run"),
    ("ls", "terminal.list"),
    ("get", "terminal.get"),
    ("kill", "terminal.kill"),
    ("rm", "terminal.rm"),
    ("label", "terminal.label"),
    ("keep", "terminal.keep"),
    ("send", "terminal.send"),
    ("wait", "terminal.wait"),
    ("keys", "terminal.keys"),
    ("interrupt", "terminal.interrupt"),
    ("attach", "terminal.attach"),
    ("read", "terminal.read"),
    ("put", "terminal.put"),
    ("exec", "machine.exec"),
    ("file read", "file.read"),
    ("file write", "file.write"),
    ("file edit", "file.edit"),
    ("session list", "session.list"),
    ("session resume", "session.resume_argv"),
    ("session trash", "session.trash"),
    ("worktree list", "worktree.list"),
    ("worktree create", "worktree.create"),
    ("worktree remove", "worktree.remove"),
    ("worktree merge", "worktree.merge"),
    ("events", "events.subscribe"),
    ("templates", "templates.list"),
    ("gate stats", "gate.stats"),
    ("extensions list", "extensions.list"),
    ("extensions start", "extensions.start"),
    ("extensions allow", "extensions.allow"),
    ("extensions block", "extensions.block"),
    ("extensions undo", "extensions.undo"),
    ("extensions report", "extensions.report"),
    ("schema", "rpc.discover"),
    ("server start", "server.status"),
    ("server status", "server.status"),
    ("server stop", "server.stop"),
    ("server restart", "server.restart"),
    ("machine add", "machine.add"),
    ("machine ls", "machine.list"),
    ("machine login", "machine.connect"),
    ("machine rename", "machine.rename"),
    ("machine rm", "machine.rm"),
];
/// Methods with no command: handshake, `terminal.restart_agent`, `terminal.sleep`, `terminal.wake` and the clean-copy, tool-list and switch calls (the app and the launchers call them), opaque document storage, the rules-only `route` (its hidden command reads stdin, not a request), `text.redact` and the hooks' `terminal.vouch`.
pub const API_ONLY: &[&str] = &[
    "hello",
    "doc.get",
    "doc.set",
    "route",
    "text.redact",
    "terminal.vouch",
    "safe.ensure",
    "skills.scan",
    "telemetry.stats",
    "terminal.restart_agent",
    "terminal.sleep",
    "terminal.wake",
    "extensions.clean",
    "extensions.clean_keep",
    "extensions.tools",
    "extensions.watch",
    "extensions.switch",
    "extensions.current",
];

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parsed(args: &[&str]) -> Cmd {
        Cli::try_parse_from([&["h0x-core"], args].concat()).unwrap().cmd.unwrap()
    }

    #[test]
    fn a_rolled_back_update_exits_non_zero_with_or_without_json() {
        let err = RpcError::new("rolled_back", "Update to h0x-core 0.2.0 failed, went back to h0x-core 0.1.0: x", "");
        assert_eq!(fail(&err, true), 1);
        assert_eq!(fail(&err, false), 1);
    }

    #[test]
    fn a_broken_pipe_panic_off_the_main_thread_still_panics() {
        // Installed for the rest of this test process; it hands every other panic on.
        quiet_on_broken_pipe();
        for message in [
            "failed printing to stdout: Broken pipe (os error 32)",
            "failed printing to stderr: The pipe is being closed. (os error 232)",
            "failed printing to stdout: The pipe has been ended. (os error 109)",
        ] {
            let worker = std::thread::Builder::new()
                .name("worker".into())
                .spawn(move || std::panic::panic_any(message.to_string()))
                .unwrap();
            // Had the hook exited, this test process would have ended with 141 here.
            let payload = worker.join().expect_err("the worker panics");
            assert_eq!(payload.downcast_ref::<String>().map(String::as_str), Some(message));
        }
    }

    #[test]
    fn the_picker_orders_by_last_change_by_what_needs_you_and_by_name() {
        let t = |address: &str, name: &str, state: Option<&str>, ms: u64| {
            let status = state.map(|s| serde_json::json!({"state": s}));
            serde_json::json!({"address": address, "name": name, "state": "live", "created_ms": 1,
                "status": status, "status_ms": state.map(|_| ms)})
        };
        let all = [
            t("t1", "web", Some("working"), 30),
            t("t2", "api", Some("done"), 20),
            t("t3", "shell", None, 0),
            t("t4", "Docs", Some("blocked"), 10),
            t("t5", "cli", Some("idle"), 40),
        ];
        let orders: Vec<(&str, String)> = orders(&all)
            .into_iter()
            .map(|(name, ts)| (name, ts.iter().map(|t| t["address"].as_str().unwrap()).collect::<Vec<_>>().join(" ")))
            .collect();
        assert_eq!(
            orders,
            [
                ("recent", "t5 t1 t2 t4 t3".into()),
                ("status", "t4 t1 t5 t2 t3".into()),
                ("name", "t2 t5 t4 t3 t1".into()),
            ]
        );
    }

    #[test]
    fn picker_rows_narrower_than_the_headings_list_without_a_header() {
        let t = serde_json::json!({"address": "t1", "argv": ["pi"], "cwd": "/a"});
        assert_eq!(items(&[t], false).len(), 1);
    }

    #[test]
    fn rows_say_where_a_terminal_lives_else_its_folder_and_no_other_labels() {
        let t = |extra: Value| {
            let mut t = serde_json::json!({"address": "t1", "argv": ["pi"], "cwd": "/a/bliss", "state": "live"});
            t.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let item = items(&[t], false).remove(0);
            (picker::plain(&item.rest), item.short)
        };
        let labels = serde_json::json!({"where": "HyperOx / review", "h0x.tab": "tab3", "ws": "x9"});
        let (rest, short) = t(serde_json::json!({"labels": labels, "name": "rev"}));
        assert_eq!(short, "rev \u{b7} HyperOx / review");
        assert!(
            rest.contains("HyperOx / review")
                && !rest.contains("bliss")
                && !rest.contains("x9")
                && !rest.contains("tab3"),
            "{rest}"
        );
        assert_eq!(t(serde_json::json!({"labels": {"ws": "x9"}})).1, "pi \u{b7} bliss");
    }

    #[test]
    fn human_folders_follow_the_foreground_but_json_keeps_the_launch_folder() {
        for foreground in [json!({"cwd": "/current/work"}), json!({"cwd": null}), Value::Null] {
            let t = json!({"address": "t1", "argv": ["bash"], "cwd": "/launch/start", "foreground": foreground});
            let original = t.clone();
            let cwd = if foreground["cwd"].is_string() { "/current/work" } else { "/launch/start" };
            assert_eq!(folder(&t), cwd.rsplit('/').next().unwrap());
            assert!(picker::plain(&items(std::slice::from_ref(&t), false)[0].rest).contains(&folder(&t)));
            assert!(describe(&t).contains(&format!("  cwd: {cwd}\n")));
            assert_eq!(short(&t), json!({"address": "t1", "cwd": "/launch/start", "agent": "bash"}));
            assert_eq!(t, original, "formatting must not change the full get record");
        }
    }

    #[test]
    fn get_keeps_an_unsent_first_message_visible_to_people() {
        let mut t = json!({"address": "t1", "argv": ["pi"], "state": "live"});
        assert!(!describe(&t).contains("first message"));
        t["first_message"] = json!({"sent": false, "reason": "output did not settle"});
        assert!(describe(&t).contains("first message NOT sent: output did not settle"));
    }

    #[test]
    fn every_api_method_has_a_command_or_is_api_only() {
        Cli::command().debug_assert();
        for method in crate::api::METHOD_NAMES {
            let covered = COMMANDS.iter().any(|(_, m)| m == method) || API_ONLY.contains(method);
            assert!(covered, "{method} has no command and is not marked API-only");
        }
        for (command, _) in COMMANDS {
            let mut cmd = Cli::command();
            for word in command.split(' ') {
                cmd = cmd.find_subcommand(word).unwrap_or_else(|| panic!("no command `{command}`")).clone();
            }
        }
    }

    #[test]
    fn text_redact_is_an_api_only_method_with_no_command() {
        assert!(crate::api::METHOD_NAMES.contains(&"text.redact"));
        assert!(API_ONLY.contains(&"text.redact"));
        assert!(!COMMANDS.iter().any(|(_, m)| *m == "text.redact"), "text.redact has a command");
        for word in ["text", "redact"] {
            assert!(Cli::command().find_subcommand(word).is_none(), "a `{word}` command exists");
        }
    }

    #[test]
    fn safe_ensure_is_an_api_only_method_with_no_command() {
        assert!(crate::api::METHOD_NAMES.contains(&"safe.ensure"));
        assert!(API_ONLY.contains(&"safe.ensure"));
        assert!(!COMMANDS.iter().any(|(_, m)| *m == "safe.ensure"), "safe.ensure has a command");
    }

    /// Every `.rs` file below `dir`.
    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn no_safe_method_is_named_in_the_remote_or_bridge_code() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![src.join("remote.rs")];
        rust_files(&src.join("remote"), &mut files);
        rust_files(&src.join("bridge"), &mut files);
        assert!(files.len() > 3, "the remote and bridge sources were not found: {files:?}");
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            for needle in [
                "\"safe.",
                "safe_ensure",
                "safeagents::",
                "\"skills.",
                "skillscan::",
                "skills_scan",
                "\"extensions.",
                "extensions::",
            ] {
                assert!(
                    !text.contains(needle),
                    "{} names `{needle}`: safe.*, skills.* and extensions.* are local only",
                    file.display()
                );
            }
        }
    }

    #[test]
    fn a_command_line_becomes_the_api_request() {
        let Cmd::Send(p) = parsed(&["send", "t3", "hi there", "--if", "idle", "--wait", "--timeout", "2.5"]) else {
            panic!()
        };
        let want = json!({"terminal": "t3", "text": "hi there", "if": "idle", "force": false, "wait": true, "timeout": 2.5, "caller": null});
        assert_eq!(to(&p), want);
        assert!(serde_json::from_value::<SendParams>(want).is_ok(), "and the API reads it back");

        let Cmd::Wait(p) = parsed(&["wait", "t3", "--output", "ready"]) else { panic!() };
        assert_eq!(to(&p)["output"], "ready");

        let Cmd::Run(p) = parsed(&["run", "--label", "a=1", "--label", "b=x=y", "--label", "a=2", "sh", "-c", "true"])
        else {
            panic!()
        };
        assert_eq!(
            to(&p)["labels"],
            json!({"a": "2", "b": "x=y"}),
            "an object; values may hold =; the last repeat wins"
        );
        assert_eq!(to(&p)["argv"], json!(["sh", "-c", "true"]));
    }

    #[test]
    fn a_wait_prints_what_happened() {
        let one = |reason: &str| json!({"terminal": "t1", "ended": reason != "timeout", "reason": reason, "status": "working", "turn": 2, "exit_code": 42, "children": []});
        assert!(describe_wait(&one("timeout")).starts_with("t1 still running: working"));
        assert!(describe_wait(&one("exit")).starts_with("t1 exited (exit 42"));
        let all = json!({"terminal": "t0", "reason": "children", "children": [one("exit")]});
        assert!(describe_wait(&all).starts_with("t1 exited"));
        let none = json!({"terminal": "t0", "reason": "children", "children": []});
        assert_eq!(describe_wait(&none), "no children are working");
        let message = json!({"terminal": "t0", "reason": "message", "from": "t2", "children": []});
        assert!(describe_wait(&message).contains("t2"), "{}", describe_wait(&message));
        let mut interrupted = one("message");
        interrupted["ended"] = false.into();
        interrupted["from"] = "t1".into();
        assert_eq!(
            describe_wait(&interrupted),
            "a message from t1 (already in your input)\nt1 still running: working, turn 2 (wait again to keep waiting)"
        );
    }

    #[test]
    fn older_compares_versions_as_numbers() {
        assert!(older("h0x-core 0.1.9", "h0x-core 0.2.0") && older("h0x-core 0.2.0", "h0x-core 0.10.0"));
        assert!(
            !older("h0x-core 0.2.0", "h0x-core 0.2.0")
                && !older("h0x-core 0.10.0", "h0x-core 0.9.9")
                && !older("h0x-core dev", "h0x-core 0.2.0")
        );
    }

    #[test]
    fn labels_need_a_key() {
        assert!(Cli::try_parse_from(["h0x-core", "label", "t1", "nokey"]).is_err());
        assert!(Cli::try_parse_from(["h0x-core", "label", "t1", "=v"]).is_err());
        let Cmd::Label(p) = parsed(&["label", "t1", "gone="]) else { panic!() };
        assert_eq!(to(&p)["labels"], json!({"gone": ""}), "an empty value removes it");
    }

    #[test]
    fn resume_and_trash_sessions_need_an_agent_and_an_id() {
        let missing = Cli::try_parse_from(["h0x-core", "session", "resume", "claude"]).err().unwrap();
        assert!(missing.to_string().contains("<ID>"), "{missing}");
        for args in [
            &["session", "trash"][..],
            &["session", "trash", "claude", "a", "b"],
            &["session", "resume", "--on"],
            &["session", "resume", "claude", "-x"],
        ] {
            assert!(Cli::try_parse_from([&["h0x-core"], args].concat()).is_err(), "{args:?}");
        }
        // After `--` an id is only a value: the API judges its shape.
        let Cmd::Session { action: SessionCmd::Trash(p) } =
            parsed(&["session", "trash", "--on", "m", "claude", "--", "-x"])
        else {
            panic!()
        };
        assert_eq!(to(&p), json!({"agent": "claude", "id": "-x", "on": "m"}));
        let Cmd::Session { action: SessionCmd::Resume(p) } = parsed(&["session", "resume", "opencode", "ses_1"]) else {
            panic!()
        };
        assert_eq!(to(&p), json!({"agent": "opencode", "id": "ses_1"}), "no `on` here");
    }

    #[test]
    fn worktree_commands_become_requests_and_stay_hidden() {
        let Cmd::Worktree { action: WorktreeCmd::Merge(p) } =
            parsed(&["worktree", "merge", "/w/x", "--no-squash", "--target", "dev"])
        else {
            panic!()
        };
        assert_eq!(to(&p), json!({"path": "/w/x", "target": "dev", "squash": false}));
        let Cmd::Worktree { action: WorktreeCmd::Merge(p) } = parsed(&["worktree", "merge", "/w/x", "--on", "m"])
        else {
            panic!()
        };
        assert_eq!(to(&p), json!({"path": "/w/x", "squash": true, "on": "m"}));
        let Cmd::Worktree { action: WorktreeCmd::Create(p) } =
            parsed(&["worktree", "create", "feat/x", "--base", "main"])
        else {
            panic!()
        };
        assert_eq!(to(&p), json!({"branch": "feat/x", "folder": ".", "base": "main"}));
        let Cmd::Worktree { action: WorktreeCmd::Remove(p) } = parsed(&["worktree", "remove", "/w/x", "--force"])
        else {
            panic!()
        };
        assert_eq!(to(&p), json!({"path": "/w/x", "force": true}));
        let Cmd::Worktree { action: WorktreeCmd::List(p) } = parsed(&["worktree", "list"]) else { panic!() };
        assert_eq!(to(&p), json!({"folder": "."}));
        assert!(Cli::try_parse_from(["h0x-core", "worktree", "remove"]).is_err(), "a path is required");
        assert!(!command_names().contains(&"worktree".to_string()), "worktree is hidden");
    }

    #[test]
    fn safe_has_status_install_and_calls_with_a_limit() {
        assert!(command_names().contains(&"safe".to_string()), "safe is listed");
        assert!(matches!(parsed(&["safe", "status"]), Cmd::Safe { action: SafeAction::Status }));
        assert!(matches!(parsed(&["safe", "install"]), Cmd::Safe { action: SafeAction::Install }));
        assert!(matches!(parsed(&["safe", "calls"]), Cmd::Safe { action: SafeAction::Calls { limit: 50 } }));
        let Cmd::Safe { action: SafeAction::Scrub { session, cwd } } =
            parsed(&["safe", "scrub", "--session", "abc", "--cwd", "/w/my proj"])
        else {
            panic!("scrub")
        };
        assert_eq!((session.as_str(), cwd.to_str()), ("abc", Some("/w/my proj")));
        assert!(Cli::try_parse_from(["h0x-core", "safe", "scrub", "--session", "a"]).is_err());
        let Cmd::Safe { action: SafeAction::Review { session, cwd } } =
            parsed(&["safe", "review", "--session", "abc", "--cwd", "/w/my proj"])
        else {
            panic!("review")
        };
        assert_eq!((session.as_str(), cwd.to_str()), ("abc", Some("/w/my proj")));
        for bad in [&["safe", "review"][..], &["safe", "review", "--session", "a"], &["safe", "review", "--cwd", "/w"]]
        {
            assert!(Cli::try_parse_from(["h0x-core"].into_iter().chain(bad.iter().copied())).is_err(), "{bad:?}");
        }
        assert!(matches!(
            parsed(&["safe", "calls", "--limit", "7"]),
            Cmd::Safe { action: SafeAction::Calls { limit: 7 } }
        ));
        for bad in
            [&["safe"][..], &["safe", "calls", "--limit", "x"], &["safe", "calls", "--limit", "-1"], &["safe", "stop"]]
        {
            assert!(Cli::try_parse_from([&["h0x-core"], bad].concat()).is_err(), "{bad:?}");
        }
        assert!(include_str!("help.txt").contains("safe status|install|calls"));
    }

    #[test]
    fn safe_review_takes_json_anywhere_and_a_windows_cwd_as_given() {
        let cwd = r"C:\Users\Zoë Ünï\my proj";
        for (args, json) in [
            (&["safe", "review", "--session", "abc", "--cwd", cwd, "--json"][..], true),
            (&["--json", "safe", "review", "--cwd", cwd, "--session", "abc"], true),
            (&["safe", "review", "--session", "abc", "--cwd", cwd], false),
        ] {
            let cli = Cli::try_parse_from([&["h0x-core"], args].concat()).unwrap();
            assert_eq!(cli.json, json, "{args:?}");
            let Some(Cmd::Safe { action: SafeAction::Review { session, cwd: given } }) = cli.cmd else {
                panic!("{args:?}")
            };
            assert_eq!((session.as_str(), given), ("abc", std::path::PathBuf::from(cwd)), "{args:?}");
        }
        // An empty id parses; finding it is what fails.
        let Cmd::Safe { action: SafeAction::Review { session, .. } } =
            parsed(&["safe", "review", "--session", "", "--cwd", "."])
        else {
            panic!("review")
        };
        assert_eq!(session, "");
    }

    #[test]
    fn update_check_and_signature_need_from_and_check_never_forces() {
        for args in [
            &["update", "--check"][..],
            &["update", "--signature", "a.minisig"],
            &["update", "--check", "--signature", "a.minisig"],
            &["update", "--from", "a.tar.gz", "--check", "--force"],
            &["update", "--from", "a.tar.gz", "--signature"],
            &["update", "--from", "a.tar.gz", "--check", "yes"],
        ] {
            assert!(Cli::try_parse_from([&["h0x-core"], args].concat()).is_err(), "{args:?}");
        }
        // Windows paths with spaces reach the check exactly as given.
        let Cmd::Update { from, signature, check, force, version } = parsed(&[
            "update",
            "--from",
            r"C:\Users\Jane Doe\Downloads\h0x-core-windows-x86_64.zip",
            "--signature",
            r"D:\sigs\h0x-core-windows-x86_64.zip.minisig",
            "--check",
        ]) else {
            panic!()
        };
        assert_eq!(from.unwrap(), std::path::Path::new(r"C:\Users\Jane Doe\Downloads\h0x-core-windows-x86_64.zip"));
        assert_eq!(signature.unwrap(), std::path::Path::new(r"D:\sigs\h0x-core-windows-x86_64.zip.minisig"));
        assert!(check && !force && version.is_none());
        // Without --check, --from with --signature swaps (and may force).
        let Cmd::Update { check, force, .. } =
            parsed(&["update", "--from", "a.tar.gz", "--signature", "b.minisig", "--force"])
        else {
            panic!()
        };
        assert!(!check && force);
    }

    #[test]
    fn connect_counts_the_plain_lines_the_core_answers() {
        for (line, answered, last) in [
            (r#"{"jsonrpc":"2.0","id":1,"method":"doc.get"}"#, true, false),
            (r#"{"jsonrpc":"2.0","id":null,"method":"doc.get"}"#, true, false),
            (r#"{"jsonrpc":"2.0","method":"doc.get"}"#, false, false),
            (r#"{"foo":1}"#, true, false),
            ("[1,2]", true, false),
            ("not json", true, false),
            (" \r", false, false),
            (r#"{"id":1,"method":"events.subscribe","params":{}}"#, true, true),
            (r#"{"id":1,"method":"hello","params":{"framed":true}}"#, true, true),
            (r#"{"id":1,"method":"hello","params":{"framed":false}}"#, true, false),
        ] {
            assert_eq!(plain_line(format!("{line}\n").as_bytes()), (answered, last), "{line}");
        }
    }

    #[test]
    fn connect_counts_odd_lines_as_the_core_answers_them() {
        for (line, answered, last) in [
            (&b"\n"[..], false, false),
            (b"\r\n", false, false),
            (b"\xff\xfe not utf-8\n", true, false),
            (br#"{"method":5,"id":1}"#, true, false),
            (br#"{"method":"events.subscribe"}"#, false, true),
            (br#"{"id":1,"method":"hello"}"#, true, false),
            (br#"{"id":1,"method":"hello","params":{"framed":"true"}}"#, true, false),
            (br#"{"id":1,"method":"Events.Subscribe"}"#, true, false),
        ] {
            assert_eq!(plain_line(line), (answered, last), "{}", String::from_utf8_lossy(line));
        }
    }

    fn forwarded(input: &[u8]) -> (Vec<u8>, usize, bool) {
        let owed = std::sync::Mutex::new(Owed::default());
        let mut out = Vec::new();
        forward(&mut std::io::BufReader::new(input), &mut out, &owed);
        let owed = owed.into_inner().unwrap();
        assert!(!owed.input_done, "forward leaves that to its caller");
        (out, owed.replies, owed.plain_ended)
    }

    #[test]
    fn connect_forwards_input_and_owes_one_reply_per_answered_line() {
        assert_eq!(forwarded(b""), (Vec::new(), 0, false), "no input: nothing owed");
        let get = |id: u32| format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"doc.get"}}"#);
        let note = r#"{"jsonrpc":"2.0","method":"doc.get"}"#;
        // The last line has no newline: it still ends, as EOF does on Unix.
        let input = format!("{}\n{note}\n\n \r\nnot json\n{}", get(1), get(2));
        let (out, replies, ended) = forwarded(input.as_bytes());
        assert_eq!(out, format!("{input}\n").into_bytes());
        assert_eq!((replies, ended), (3, false));
    }

    #[test]
    fn connect_passes_everything_after_a_subscription_through_uncounted() {
        for first in [
            r#"{"id":1,"method":"events.subscribe","params":{}}"#,
            r#"{"id":1,"method":"hello","params":{"framed":true}}"#,
        ] {
            let mut input = format!("{first}\n{{\"id\":2,\"method\":\"doc.get\"}}\n").into_bytes();
            input.extend_from_slice(b"\x00\x01framed bytes, no newline");
            let (out, replies, ended) = forwarded(&input);
            assert_eq!(out, input, "framed bytes are sent as they are: {first}");
            assert_eq!((replies, ended), (1, true), "{first}");
        }
    }

    #[test]
    fn connect_stops_forwarding_when_the_core_side_is_gone() {
        struct Gone(usize);
        impl std::io::Write for Gone {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                self.0 += 1;
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let owed = std::sync::Mutex::new(Owed::default());
        let mut gone = Gone(0);
        forward(&mut std::io::BufReader::new(&b"{\"id\":1}\n{\"id\":2}\n"[..]), &mut gone, &owed);
        assert_eq!(gone.0, 1, "no write after the first failed");
        assert_eq!(owed.lock().unwrap().replies, 1);
    }

    /// What the caller was written; reading takes it.
    #[derive(Clone, Default)]
    struct Wire(std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<u8>>>);

    impl Read for Wire {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            Read::read(&mut *self.0.lock().unwrap(), buf)
        }
    }

    impl std::io::Write for Wire {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn line_state() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("h0x-core connect é {}", crate::platform::random_hex()))
    }

    /// What the core side gets, the replies owed, and whether plain mode ended.
    fn taken(from: impl std::io::BufRead, out: &ToCaller, state: &std::path::Path) -> (Vec<u8>, usize, bool) {
        let owed = std::sync::Mutex::new(Owed::default());
        let mut core = Vec::new();
        take_input(from, out, state, &mut core, &owed);
        let owed = owed.into_inner().unwrap();
        assert!(!owed.input_done, "take_input leaves that to its caller");
        (core, owed.replies, owed.plain_ended)
    }

    /// A caller's input: `secure`, then `records` once the answer to it is there.
    struct Dialer {
        next: std::collections::VecDeque<u8>,
        dialing: Option<crate::line::Dialing>,
        fp: String,
        wire: Wire,
        /// The first record's length: known before its keys, so it comes with the `secure` line.
        head: Vec<u8>,
        records: Vec<Vec<u8>>,
        change: fn(&mut Vec<u8>),
        opening: Option<crate::line::Opening<Wire>>,
    }

    impl Read for Dialer {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            use std::io::Write as _;
            if self.next.is_empty()
                && let Some(dialing) = self.dialing.take()
            {
                let line: Vec<u8> = std::mem::take(&mut *self.wire.0.lock().unwrap()).into();
                assert!(line.strip_suffix(b"\n").is_some_and(|line| !line.contains(&b'\n')), "one plain line");
                let answer: Value = serde_json::from_slice(&line).unwrap();
                let hello = answer["result"]["hello"].as_str().unwrap();
                assert_eq!(answer, json!({"jsonrpc": "2.0", "id": "dial 1", "result": {"hello": hello}}));
                let (_, channel) = dialing.finish(hello, Some(&self.fp)).unwrap();
                let mut sealed = Vec::new();
                self.opening = Some({
                    let (opening, mut sealing) = crate::line::blocking(channel, self.wire.clone(), &mut sealed);
                    for record in &self.records {
                        sealing.write_all(record)?;
                    }
                    opening
                });
                (self.change)(&mut sealed);
                assert!(sealed.starts_with(&self.head));
                self.next = sealed.split_off(self.head.len()).into();
            }
            self.next.read(buf)
        }
    }

    /// Takes the input of a caller whose sealed records pass through `change`.
    fn secured(records: Vec<Vec<u8>>, change: fn(&mut Vec<u8>)) -> ((Vec<u8>, usize, bool), Dialer, ToCaller) {
        let state = line_state();
        let fp = crate::line::key(&state).unwrap().fp();
        let (line, dialing) = crate::line::dial();
        let line = line.replacen(r#""id":0"#, r#""id":"dial 1""#, 1);
        let head = records.first().map(|r| (r.len() as u32 + 16).to_be_bytes().to_vec()).unwrap_or_default();
        let wire = Wire::default();
        let out = ToCaller::new(Box::new(wire.clone()));
        let mut dialer = Dialer {
            next: [line.as_bytes(), &head].concat().into(),
            dialing: Some(dialing),
            fp,
            wire,
            head,
            records,
            change,
            opening: None,
        };
        let got = taken(std::io::BufReader::new(&mut dialer), &out, &state);
        std::fs::remove_dir_all(&state).unwrap();
        (got, dialer, out)
    }

    #[test]
    fn connect_secured_gives_the_core_the_records_content_and_seals_all_replies() {
        use std::io::Write as _;
        let get = r#"{"id":1,"method":"doc.get"}"#;
        let second = crate::line::dial().0;
        let lines = format!("{get}\n{second}\n{{\"method\":\"doc.get\"}}\nnot json\n{get}").into_bytes();
        let mut framed = b"{\"id\":1,\"method\":\"hello\",\"params\":{\"framed\":true}}\n".to_vec();
        framed.extend((0..40_000).map(|i| (i % 251) as u8));
        for (plain, size, replies, ended) in [
            (lines, 37, 4, false),
            (framed.clone(), 5000, 1, true),
            (framed, 16 * 1024, 1, true),
            (vec![], 1, 0, false),
        ] {
            let (got, dialer, out) = secured(plain.chunks(size).map(<[u8]>::to_vec).collect(), |_| {});
            assert!(got == forwarded(&plain), "{size}: the same bytes and counts as outside the layer");
            assert_eq!((got.1, got.2), (replies, ended), "{size}: `secure` itself is not counted");

            let reply = b"{\"id\":1,\"result\":\"done\"}\n";
            let sent = [reply.to_vec(), vec![b'x'; 40_000], reply.to_vec()];
            for part in &sent {
                out.lock().unwrap().write_all(part).unwrap();
            }
            let raw: Vec<u8> = dialer.wire.0.lock().unwrap().iter().copied().collect();
            assert!(!raw.windows(8).any(|w| w == b"\"result\"" || w == b"xxxxxxxx"), "in the clear");
            let mut opened = Vec::new();
            dialer.opening.unwrap().read_to_end(&mut opened).unwrap();
            assert!(opened == sent.concat(), "{size}: the replies open to what was written");
        }
    }

    #[test]
    fn connect_secured_ends_at_a_bad_record_or_an_end_inside_one() {
        // Four records of one length: the third starts at half of the bytes.
        type Change = fn(&mut Vec<u8>);
        let changes: [(&str, Change); 5] = [
            ("changed content", |b| {
                let at = b.len() * 5 / 8;
                b[at] ^= 1;
            }),
            ("changed length", |b| {
                let at = b.len() / 2;
                b[at] ^= 0x80;
            }),
            ("end in the content", |b| b.truncate(b.len() * 5 / 8)),
            ("end in the length", |b| b.truncate(b.len() / 2 + 2)),
            ("end between two records", |b| b.truncate(b.len() / 2)),
        ];
        let lines: Vec<Vec<u8>> =
            (1..=4).map(|id| format!("{{\"id\":{id},\"method\":\"doc.get\"}}\n").into_bytes()).collect();
        let mut framed = vec![b"{\"id\":1,\"method\":\"hello\",\"params\":{\"framed\":true}}\n".to_vec()];
        let len = framed[0].len();
        framed.extend((1..=3).map(|n| vec![n; len]));
        for (what, change) in changes {
            for (records, replies, ended) in [(&lines, 2, false), (&framed, 1, true)] {
                let (got, ..) = secured(records.clone(), change);
                assert_eq!(got, (records[..2].concat(), replies, ended), "{what}");
            }
        }
    }

    #[test]
    fn connect_without_secure_as_the_first_line_passes_all_input_unchanged() {
        let secure = crate::line::dial().0;
        let get = r#"{"id":1,"method":"doc.get"}"#;
        let framed = b"{\"id\":1,\"method\":\"hello\",\"params\":{\"framed\":true}}\n\x00\x01no newline".to_vec();
        let texts = [
            String::new(),
            "\n".into(),
            "not json".into(),
            get.into(),
            format!("{get}\n{get}"),
            format!("{get}\n{secure}"),
            format!("\r\n{secure}{get}\n"),
            format!("[{}]\n", secure.trim_end()),
            "\"secure\"\n".into(),
            "{\"id\":1,\"method\":\"Secure\"}\n".into(),
            "{\"id\":1,\"method\":[\"secure\"]}\n".into(),
            "{\"id\":1,\"params\":{\"method\":\"secure\"}}\n".into(),
            format!("{{\"id\":1,\"method\":\"events.subscribe\"}}\n{secure}no newline"),
        ];
        let inputs = texts.map(String::into_bytes).into_iter().chain([framed, b"\xff\xfe\n\xff".to_vec()]);
        let state = line_state();
        for input in inputs {
            let wire = Wire::default();
            let out = ToCaller::new(Box::new(wire.clone()));
            let got = taken(std::io::BufReader::with_capacity(7, &input[..]), &out, &state);
            assert_eq!(got, forwarded(&input), "{}", String::from_utf8_lossy(&input));
            assert!(wire.0.lock().unwrap().is_empty(), "nothing is answered here");
            out.lock().unwrap().write_all(b"reply").unwrap();
            assert_eq!(*wire.0.lock().unwrap(), b"reply", "replies stay as they are");
        }
        assert!(!state.exists(), "no key is made");
    }

    /// One `secure` line and two ordinary ones, and what the caller gets for them.
    fn refused(request: &Value, state: &std::path::Path) -> Value {
        let input = format!("{request}\n{{\"id\":8,\"method\":\"doc.get\"}}\n{{\"id\":9,\"method\":\"doc.get\"}}\n");
        let mut wire = Wire::default();
        let out = ToCaller::new(Box::new(wire.clone()));
        assert_eq!(taken(input.as_bytes(), &out, state), (Vec::new(), 0, false), "{request}");
        let mut answer = String::new();
        wire.read_to_string(&mut answer).unwrap();
        assert!(answer.strip_suffix('\n').is_some_and(|line| !line.contains('\n')), "one line: {answer}");
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["id"], request["id"], "{answer}");
        assert_eq!(answer["error"]["data"]["kind"], "secure_failed", "{answer}");
        assert_ne!(answer["error"]["code"], RpcError::unknown_method("").code, "{answer}");
        assert!(answer.get("result").is_none(), "{answer}");
        answer
    }

    #[test]
    fn connect_refuses_a_bad_hello_or_key_with_one_error_and_sends_the_core_nothing() {
        let state = line_state();
        let good: Value = serde_json::from_str(&crate::line::dial().0).unwrap();
        let hello: Value = serde_json::from_str(good["params"]["hello"].as_str().unwrap()).unwrap();
        let mut without_k = hello.clone();
        without_k.as_object_mut().unwrap().remove("k").unwrap();
        for params in [
            Value::Null,
            json!([]),
            json!({}),
            json!({"hello": null}),
            json!({"hello": 7}),
            json!({"hello": ""}),
            json!({"hello": "not a hello"}),
            json!({"hello": hello}),
            json!({"hello": without_k.to_string()}),
        ] {
            for id in [json!(7), json!("a\nb"), Value::Null] {
                refused(&json!({"id": id, "method": "secure", "params": params}), &state);
            }
        }
        refused(&json!({"method": "secure"}), &state);

        let path = state.join("line.key");
        std::fs::write(&path, "damaged").unwrap();
        let answer = refused(&good, &state);
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert_eq!(std::fs::read(&path).unwrap(), b"damaged");
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn connect_ends_with_nothing_sent_when_the_answer_to_secure_cannot_be_written() {
        let state = line_state();
        for secure in [crate::line::dial().0, "{\"id\":1,\"method\":\"secure\"}\n".into()] {
            let input = format!("{secure}{{\"id\":2,\"method\":\"doc.get\"}}\n");
            for room in [0, 5] {
                // Full after `room` bytes, then every write fails.
                let full = std::io::Cursor::new(vec![0u8; room].into_boxed_slice());
                let got = taken(input.as_bytes(), &ToCaller::new(Box::new(full)), &state);
                assert_eq!(got, (Vec::new(), 0, false), "{room}: {secure}");
            }
        }
        std::fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn skills_has_four_actions_and_skills_scan_is_api_only() {
        assert!(command_names().contains(&"skills".to_string()));
        assert!(matches!(parsed(&["skills", "scan"]), Cmd::Skills { action: SkillsAction::Scan { cwd: None } }));
        assert!(matches!(
            parsed(&["skills", "scan", "--cwd", "/p"]),
            Cmd::Skills { action: SkillsAction::Scan { cwd: Some(_) } }
        ));
        assert!(matches!(parsed(&["skills", "report"]), Cmd::Skills { action: SkillsAction::Report }));
        assert!(matches!(parsed(&["skills", "install"]), Cmd::Skills { action: SkillsAction::Install }));
        assert!(matches!(
            parsed(&["skills", "quarantine", "/a b/c"]),
            Cmd::Skills { action: SkillsAction::Quarantine { .. } }
        ));
        for bad in [&["skills"][..], &["skills", "quarantine"], &["skills", "stop"]] {
            assert!(Cli::try_parse_from(std::iter::once("h0x-core").chain(bad.iter().copied())).is_err(), "{bad:?}");
        }
        assert!(API_ONLY.contains(&"skills.scan") && crate::api::METHOD_NAMES.contains(&"skills.scan"));
        assert!(!COMMANDS.iter().any(|(_, m)| *m == "skills.scan"));
    }

    #[test]
    fn the_skills_summary_names_the_report_and_never_says_safe() {
        let r = crate::skillscan::cache::last_report(std::path::Path::new("state"));
        let text = skills_summary(&r, std::path::Path::new("state"));
        assert!(text.contains("skillscan-report.md") && text.contains("0 skills: 0 red, 0 yellow"), "{text}");
        assert!(!text.to_lowercase().contains("safe"));
    }

    /// The words of a shell line, quotes taken off: up to a comment, `;` or `<`.
    fn shell_words(line: &str) -> Vec<String> {
        let (mut words, mut word, mut quote) = (vec![], None::<String>, None);
        for c in line.chars() {
            match quote {
                Some(q) if c == q => quote = None,
                Some(_) => word.get_or_insert_default().push(c),
                None if c == '"' || c == '\'' => {
                    quote = Some(c);
                    word.get_or_insert_default();
                }
                None if c == ';' || (c == '#' && word.is_none()) => break,
                None if c == ' ' => words.extend(word.take()),
                None => word.get_or_insert_default().push(c),
            }
        }
        assert_eq!(quote, None, "an open quote in {line:?}");
        words.extend(word);
        if let Some(from) = words.iter().position(|w| w == "<") {
            words.truncate(from);
        }
        words
    }

    /// What the parser makes of a documented `h0x-core …` line.
    fn documented(line: &str) -> Cmd {
        let words = shell_words(line);
        assert_eq!(words[0], "h0x-core", "{line}");
        Cli::try_parse_from(&words).unwrap_or_else(|e| panic!("{line}: {e}")).cmd.unwrap()
    }

    #[test]
    fn every_command_in_the_sessions_hint_is_understood_as_meant() {
        for hint in [crate::session_hook::SESSIONS_HINT, crate::session_hook::CHILD_SESSIONS_HINT] {
            let code: Vec<&str> = hint.split('`').skip(1).step_by(2).collect();
            let [run, create, cwd, git, wt, merge, manual] = code[..] else { panic!("{code:?}") };
            assert_eq!((git, wt, manual), ("git worktree", "wt", "h0x-core --skill"));

            let Cmd::Run(p) = documented(run) else { panic!("{run}") };
            assert_eq!((p.bg, p.name.as_deref(), p.cwd.as_deref()), (true, Some("NAME"), None));
            assert_eq!(p.argv, ["AGENT", "TASK"]);
            // `--cwd 'PATH'` goes before AGENT; a path and a task with spaces, `&` and Windows slashes stay whole.
            let with_cwd = run
                .replace("AGENT", &format!("{cwd} AGENT"))
                .replace("PATH", r"C:\R&D files\fix-é")
                .replace("AGENT", "codex")
                .replace("TASK", "Fix a.rs & b.rs; run it");
            let Cmd::Run(p) = documented(&with_cwd) else { panic!("{with_cwd}") };
            assert_eq!((p.bg, p.cwd.as_deref()), (true, Some(r"C:\R&D files\fix-é")));
            assert_eq!(p.argv, ["codex", "Fix a.rs & b.rs; run it"]);

            let Cmd::Worktree { action: WorktreeCmd::Create(p) } = documented(create) else { panic!("{create}") };
            assert_eq!(to(&p), json!({"branch": "BRANCH", "folder": "."}), "in the folder the agent is in");
            let Cmd::Worktree { action: WorktreeCmd::Merge(p) } = documented(merge) else { panic!("{merge}") };
            assert_eq!(to(&p), json!({"path": "PATH", "squash": true}));
        }
    }

    #[test]
    fn every_command_line_of_the_manual_is_accepted() {
        let blocks: Vec<&str> = SKILL.split("```sh\n").skip(1).map(|b| b.split("```").next().unwrap()).collect();
        let lines: Vec<&str> = blocks.iter().flat_map(|b| b.lines()).filter(|l| l.starts_with("h0x-core ")).collect();
        assert!(lines.len() > 20, "{lines:?}");
        for line in &lines {
            // `a; b`: each on its own.
            for part in line.split(" #").next().unwrap().split("; ").filter(|p| p.starts_with("h0x-core ")) {
                if !part.contains('"') {
                    documented(part);
                }
            }
            if line.contains('"') {
                documented(line);
            }
        }
    }

    #[test]
    fn the_manuals_worktree_part_parses_to_what_it_says() {
        let part = SKILL.split("\n## ").find(|p| p.starts_with("Worktrees: own files")).unwrap();
        let block = part.split("```sh\n").nth(1).unwrap().split("```").next().unwrap();
        let commands: Vec<Cmd> = block.lines().map(documented).collect();
        let [
            Cmd::Worktree { action: WorktreeCmd::Create(create) },
            Cmd::Run(run),
            Cmd::Worktree { action: WorktreeCmd::List(list) },
            Cmd::Worktree { action: WorktreeCmd::Merge(merge) },
            Cmd::Worktree { action: WorktreeCmd::Remove(remove) },
        ] = &commands[..]
        else {
            panic!("{block}")
        };
        assert_eq!(to(create), json!({"branch": "fix-tests", "folder": "."}));
        assert_eq!((run.bg, run.name.as_deref(), run.cwd.as_deref()), (true, Some("fix"), Some("<path>")));
        assert_eq!(run.argv, ["claude", "Fix the failing test in x.rs. Commit your work."]);
        assert_eq!(to(list), json!({"folder": "."}));
        assert_eq!(to(merge), json!({"path": "<path>", "squash": true}));
        assert_eq!(to(remove)["path"], "<path>");
        assert_ne!(to(remove)["force"], true, "never forced by itself");
        // The options named in the text.
        for (option, line) in [
            ("--base", "h0x-core worktree create x --base main"),
            ("--target", "h0x-core worktree merge '<path>' --target main"),
            ("--no-squash", "h0x-core worktree merge '<path>' --no-squash"),
            ("--force", "h0x-core worktree remove '<path>' --force"),
        ] {
            assert!(part.contains(&format!("`{option}`")), "{option}");
            documented(line);
        }
    }

    #[test]
    fn an_error_is_cut_at_8192_characters_and_never_inside_one() {
        for c in ["x", "\u{e9}", "\u{65e5}", "\u{1f980}"] {
            let full = c.repeat(8192);
            assert_eq!(error_text(&c.repeat(8191)), c.repeat(8191), "{c}");
            assert_eq!(error_text(&full), full, "{c}");
            assert_eq!(error_text(&format!("{full}y")), full, "{c}");
        }
        let mut list = String::from("several terminals match:");
        for n in 1.. {
            let line = format!("\n  t{n}\tname-{n}\t/w/{n}");
            if list.chars().count() + line.chars().count() > 8192 {
                break;
            }
            list.push_str(&line);
        }
        assert_eq!(error_text(&list), list, "a long list is complete");
    }

    #[test]
    fn an_error_keeps_its_lines_and_tabs_and_nothing_else_a_terminal_acts_on() {
        assert_eq!(error_text(""), "");
        assert_eq!(error_text("one\r\n\n\ttwo\n"), "one\n\n\ttwo\n");
        assert_eq!(error_text("a\u{1b}[2Jb\u{7}\u{9b}c\u{202e}d\u{2028}e\0"), "a[2Jbcde");
        let path = r"cannot read \\srv\share\new\table: C:\Users\me";
        assert_eq!(error_text(path), path);
    }

    /// What the four worktree commands print when each text in the answer is `s`.
    fn worktree_prints(s: &str) -> Vec<String> {
        let answer = json!({"path": s, "target": s, "worktrees": [{"branch": s, "path": s, "dirty": true}]});
        [&["list"][..], &["create", "b"], &["remove", "/w/b"], &["merge", "/w/b"]]
            .into_iter()
            .map(|args| {
                let Cmd::Worktree { action } = parsed(&[&["worktree"], args, &["--on", "m"]].concat()) else {
                    panic!()
                };
                let Ok(out) = worktree(action, |_, _| Ok(answer.clone())) else { panic!() };
                assert_eq!(out.json, answer, "JSON keeps the exact values");
                out.human
            })
            .collect()
    }

    #[test]
    fn worktree_commands_print_no_control_or_direction_characters() {
        let shown = |s: &str| {
            [format!("{s:<24} {s} *"), s.to_string(), format!("removed {s}"), format!("merged into {s}")].to_vec()
        };
        assert_eq!(worktree_prints("a\u{202e}b\u{1b}[31m\u{9b}\u{2067}"), shown("ab[31m"));
        for same in ["", r"C:\w\new\table", r"\\srv\share\w", "\u{65e5}\u{672c} e\u{301}"] {
            assert_eq!(worktree_prints(same), shown(same));
        }
        let detached = json!({"worktrees": [{"branch": null, "path": null}]});
        let Cmd::Worktree { action } = parsed(&["worktree", "list", "--on", "m"]) else { panic!() };
        let Ok(out) = worktree(action, |_, _| Ok(detached.clone())) else { panic!() };
        assert_eq!(out.human.trim_end(), "(detached)");
    }

    #[test]
    fn a_tab_or_line_break_in_a_worktree_folder_becomes_a_space() {
        for s in ["a\tb", "a\nb"] {
            assert_eq!(worktree_prints(s), worktree_prints("a b"), "{s:?}");
        }
    }

    #[test]
    fn a_record_is_printed_from_a_clean_copy_and_its_json_stays_exact() {
        // The commands that need a running core are in tests/printed.rs.
        let printed = |s: &str| {
            let r = json!({
                "path": s, "argv": [s, s], "trashed": [s, s], "sessions": [{"agent": s, "id": s, "title": s}],
            });
            let mut lines = Vec::new();
            for args in [
                &["session", "list", "--on", "m"][..],
                &["session", "resume", "claude", "id"],
                &["session", "trash", "claude", "id"],
                &["file", "edit", "f", "--old", "a", "--new", "b", "--on", "m"],
            ] {
                let out = match parsed(args) {
                    Cmd::Session { action } => session(action, |_, _| Ok(r.clone())),
                    Cmd::File { action } => file(action, false, |_, _| Ok(r.clone())).map(Option::unwrap),
                    _ => panic!(),
                };
                let Ok(out) = out else { panic!("{args:?}") };
                assert_eq!(out.json, r, "{args:?}");
                lines.push(out.human);
            }
            lines
        };
        let fit = |s: &str| {
            let trashed = format!("moved to the trash:\n{s}\n{s}");
            [format!("{s:<9} {s:<36} {s}"), format!("{s} {s}"), trashed, format!("edited {s}")].to_vec()
        };
        assert_eq!(printed("a\u{202e}b\tc\nd\r\u{1b}[31me\u{9b}\u{2067}f"), fit("ab c d [31mef"));
        for same in ["", r"C:\w\new\table", r"\\srv\share\w", "\u{65e5}\u{672c} e\u{301}"] {
            assert_eq!(printed(same), fit(same));
        }
        let none = Out::of(Value::Null, |r| r["path"].as_str().unwrap_or("?").to_string());
        assert_eq!((none.json, none.human.as_str()), (Value::Null, "?"));
    }
}
