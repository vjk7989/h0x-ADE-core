//! The method table: every method's description, errors and handler. Its
//! params and results are in `api/types.rs`; `run` and the waits have their
//! own files.

use crate::extensions::{calls, clean, kept, report};
use crate::holder_proto as proto;
use crate::rpc::{RpcError, methods};
use crate::runtime::{Core, now_ms};
use crate::terminals::{NewTerminal, Public, Terminal};
use crate::wait::{WaitResult, WaitSpec};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

pub const GENERATION: u32 = 1;
pub const FEATURES: &[&str] = &[
    "framed",
    "attach",
    "events",
    "status",
    "shell",
    "resize_notifications",
    "automatic_input",
    "worktree_check",
    HOLD_ALL,
];
/// `extensions.start` takes `hold_all`. A core without it ignores the field and allows what is new.
pub(crate) const HOLD_ALL: &str = "extension_hold_all";
pub const FINISHED_LINES: usize = 1000;
/// Terminal identity variables replaced by the core's defaults unless explicitly overridden.
pub const IDENTITY_VARS: &[&str] = &["TERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "COLORTERM"];

mod doc;
mod run;
mod types;
use doc::*;
mod waiting;
use run::*;
pub(crate) use run::{check_levels, child_env, no_pagers, not_stopping, tail, terminal_env};
pub use types::*;
use waiting::*;

/// The whole API as an OpenRPC document, generated from the method table.
pub fn openrpc() -> serde_json::Value {
    let (methods, defs) = discover();
    crate::rpc::openrpc(methods, defs, &version(), GENERATION)
}

/// One call: the core plus the connection it came on.
pub struct Call<'a> {
    pub core: &'a Arc<Core>,
    /// The framed connection, if any.
    pub conn: Option<&'a Arc<crate::wire::Conn>>,
    /// Where a plain connection receives its subscription.
    pub plain: Option<&'a std::sync::Mutex<Option<PlainSub>>>,
    /// The process the OS says is on the other end of a plain connection; None when unknown (framed, or the OS cannot tell).
    pub peer: Option<u32>,
}

impl std::ops::Deref for Call<'_> {
    type Target = Arc<Core>;
    fn deref(&self) -> &Arc<Core> {
        self.core
    }
}

type Ctx<'a> = &'a Call<'a>;

methods! { Ctx<'_>;
    "hello" => hello, HelloParams => HelloResult,
        "Handshake: protocol generation, core identity, methods and features. `framed: true` switches the connection to framed mode.",
        errors ["unsupported_generation"];
    "server.status" => server_status, Empty => StatusResult,
        "This core's identity, version, pid, uptime, holder and terminal counts.",
        errors [];
    "server.stop" => server_stop, Empty => StopResult,
        "Stop the core and its programs. Kept terminals remain pending and get new shells when the core next starts.",
        errors [];
    "server.restart" => server_restart, Empty => StopResult,
        "Planned restart (e.g. after an update): screens are saved, programs keep running, the next core adopts them.",
        errors [];
    "terminal.run" => terminal_run, RunParams => RunResult,
        "Start a program in a new terminal; or, when argv[0] names a template, start its command and send its body plus the rest of argv as the first message once the agent is ready. Returns once it runs (and the first message is sent or not).",
        errors ["invalid_params", "name_taken", "spawn_failed", "unavailable", "invalid_template", "not_found", "machine_unknown", "config"];
    "templates.list" => templates_list, Empty => TemplatesResult,
        "Templates by name and description, so you can pick a role without knowing its command.",
        errors [];
    "gate.stats" => gate_stats, Empty => crate::gate::GateStats,
        "What the Token Saver has saved on this machine: tokens, replaced outputs, bytes in and bytes shown (zeros when it never ran).",
        errors ["unavailable"];
    "telemetry.stats" => telemetry_stats, Empty => crate::telemetry::AgentUsage,
        "Cost and tokens the coding agents in Hyper-0x terminals reported to this core (only while telemetry is on; empty otherwise). No prompts or account details are kept.",
        errors [];
    "route" => route, crate::route::RouteParams => crate::route::RouteResult,
        "Classify a session start from its working directory and first prompt, with rules only: the session kind, the tools it needs, whether a code map helps and whether the cheap model is enough. Without `cwd` (a remote machine) there is no code map and no model change; an empty prompt or an unreadable directory gives the edit profile.",
        errors [];
    "text.redact" => text_redact, crate::bridge::RedactParams => crate::bridge::RedactResult,
        "Replace API keys, tokens, private keys and `password=...` values in a text with `[redacted]`. A pattern list, not a guarantee. Refuses more than 64 KB (`too_large`), with no partial answer. Empty in, empty out. No network.",
        errors ["too_large"];
    "terminal.vouch" => terminal_vouch, VouchParams => VouchResult,
        "Whether the caller is inside this live terminal: its secret matches (`H0X_SCOPE`) and the caller's process runs below the terminal's program. Any doubt is false. Never returns the secret.",
        errors [];
    "safe.ensure" => safe_ensure, SafeEnsureParams => SafeEnsureResult,
        "The agent security guard's address for an agent that is starting in this live terminal, starting the guard when needed (about 5 s the first time). Answers `off` when the setting is off or the caller is not vouched, and `error` with a short reason when the guard cannot start (the agent then runs unguarded). Local only.",
        errors [];
    "skills.scan" => skills_scan, SkillsScanParams => SkillsScanResult,
        "Check the skills and MCP servers for an agent that is starting in this live terminal, in the background: returns at once. Does nothing (`started: false`) when the `skill_scan` setting is not true, the caller is not vouched, or a scan is already running. The report is saved on this machine (`h0x-core skills report`). Local only.",
        errors [];
    "extensions.watch" => extensions_watch, calls::ExtensionWatchParams => kept::Watched,
        "Have the core keep the blocker's switch and decisions: a looser change of either that did not come through the app is put back, and `extensions list` says so in `changed`. `last` is the answer of an earlier call, for a core that was restarted: it only makes things stricter. With `seen` unchanged, `last` is left out. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused"];
    "extensions.switch" => extensions_switch, calls::ExtensionSwitchParams => Empty,
        "Switch the blocker on or off (`extension_hold` in config.toml), which also answers what was changed outside. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused"];
    "extensions.current" => extensions_current, Empty => kept::Current,
        "Whether the blocker is on, after putting back what was loosened outside the app, and whether the app switched it off on this core. Local only.",
        errors ["refused"];
    "extensions.list" => extensions_list, Empty => calls::ExtensionList,
        "The skill and MCP blocker on this machine: what is on hold, what the person blocked, the block log and the last decisions. Local only.",
        errors ["refused"];
    "extensions.start" => extensions_start, calls::ExtensionStartParams => calls::ExtensionStartResult,
        "Look at every skill, agent file, plugin and MCP server (the first check, and checking again): the first check allows what it finds, or with `hold_all` holds it; after that what is new or changed goes on hold. Risky ones go on hold in both. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused"];
    "extensions.allow" => extensions_allow, calls::ExtensionAllowParams => Empty,
        "Allow items on hold with exactly the contents that were shown; all or none. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused", "invalid_params"];
    "extensions.block" => extensions_block, calls::ExtensionKeyParams => Empty,
        "Keep an item off. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused"];
    "extensions.undo" => extensions_undo, calls::ExtensionKeyParams => Empty,
        "Take back the last decision on an item. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused"];
    "extensions.tools" => extensions_tools, calls::ExtensionToolsParams => Empty,
        "Set the whole tool list of an allowed MCP server that has one, or `null` to allow all its tools again. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused", "invalid_params"];
    "extensions.report" => extensions_report, report::ExtensionReportParams => report::ExtensionReportResult,
        "Write the block log with what the items hold as one HTML file into an existing folder; nothing is overwritten or sent. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused"];
    "extensions.clean" => extensions_clean, calls::ExtensionKeyParams => clean::ExtensionCleanResult,
        "A preview of a cleaned copy of a held skill, made by fixed rules, or why none is offered; nothing is changed. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused"];
    "extensions.clean_keep" => extensions_clean_keep, clean::ExtensionCleanKeepParams => clean::ExtensionCleanKeepResult,
        "Put the previewed cleaned copy beside the original as `<name>-clean` and allow it; the original stays on hold. The Hyper-0x app only, not from a terminal. Local only.",
        errors ["refused"];
    "terminal.list" => terminal_list, ListParams => ListResult,
        "Live terminals (all with `all`), optionally filtered by labels.",
        errors [];
    "terminal.get" => terminal_get, TerminalParams => Public,
        "One terminal's facts, live or finished.",
        errors ["not_found", "machine_unknown"];
    "terminal.kill" => terminal_kill, TerminalParams => Public,
        "End the program: hangup, then terminate, then kill. Returns the observed result.",
        errors ["not_found", "machine_unknown", "unavailable"];
    "terminal.sleep" => terminal_sleep, SleepParams => SleepResult,
        "End the programs of terminals here (all live ones without `terminals`, sub-agents too) as `terminal.kill` does, all at once, but keep their records live and asleep until `terminal.wake`, across core restarts. `left` names those that were not put to sleep, and why; one that did not end in time keeps running.",
        errors ["unavailable"];
    "terminal.wake" => terminal_wake, TerminalParams => Public,
        "Give a sleeping terminal a shell in its last folder and type the line that resumes its agent's session (not with the label `h0x.resume=off`). An awake one is left as it is.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "spawn_failed"];
    "terminal.rm" => terminal_rm, TerminalParams => RemoveResult,
        "Remove a finished or sleeping terminal.",
        errors ["not_found", "machine_unknown", "live", "unavailable"];
    "terminal.keep" => terminal_keep, KeepParams => Public,
        "Set whether a live terminal restarts as a shell after loss, including death by signal without an exit code. Exit with a code and explicit kill close it. Recovery runs on every OS after a grace delay, except while the core stops/restarts or Windows reports session shutdown. Streams end on loss; reattach after restarted.", errors ["not_found", "invalid_params", "unavailable"];
    "terminal.label" => terminal_label, LabelParams => Public,
        "Set or remove labels (free-form `key=value`, never interpreted).",
        errors ["not_found", "machine_unknown", "invalid_params", "unavailable"];
    "terminal.read" => terminal_read, ReadParams => ReadResult,
        "The screen plus `lines` of history as text, live or finished.",
        errors ["not_found", "machine_unknown"];
    "terminal.attach" => terminal_attach, AttachParams => AttachResult,
        "Open a raw stream to a live terminal on this framed connection (see `hello` with `framed`). Loss ends the stream even when kept; reattach after the restarted event.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "needs_framed", "asleep"];
    "terminal.send" => terminal_send, SendParams => SendResult,
        "Paste text and press Enter after a person sends or clears their draft (at most 60 s since their last key), otherwise after ~3 s of quiet. Keys pressed during delivery are held, then delivered. Refuses a blocked program unless `force`.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "blocked", "status_mismatch", "at_shell", "invalid_params", "config", "asleep"];
    "terminal.wait" => terminal_wait, WaitParams => crate::wait::WaitResult,
        "Wait until the program is not working (any word but working, or it exited/was lost); already not working returns at once. A program that never reported status is working until it exits. After a send from the same caller, waits for the turn that send started. A message to the caller also ends it: ended false, reason message, from = sender. A timeout is a check-in: ended false, current status.",
        errors ["not_found", "machine_unknown", "invalid_params", "needs_target", "config", "unavailable"];
    "terminal.keys" => terminal_keys, KeysParams => KeysResult,
        "Press named keys, encoded for the program's current keyboard modes, after ~3 s of quiet. Does not wait for an unsent draft.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "invalid_params", "asleep"];
    "terminal.interrupt" => terminal_interrupt, InterruptParams => InterruptResult,
        "Press the stop key (esc if it reports status, else ctrl+c), then report what was observed. Never escalates.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "invalid_params", "asleep"];
    "terminal.restart_agent" => terminal_restart_agent, RestartAgentParams => RestartAgentResult,
        "Restart the coding agent in a terminal and resume the same session (for example after Claude Code updates itself). Only while the agent is idle.",
        errors ["not_found", "machine_unknown", "finished", "unavailable", "no_agent", "status_mismatch", "cannot_resume", "restarting", "agent_did_not_exit", "asleep"];
    "terminal.put" => terminal_put, PutParams => PutResult,
        "Write bytes to a file beside a live terminal, on its machine, for its program to read (a pasted image). Lands in a folder of its own, removed with the terminal; the name is kept (a suffix when taken). Types nothing: paste the path yourself.",
        errors ["not_found", "machine_unknown", "finished", "invalid_params", "asleep"];
    "machine.exec" => machine_exec, ExecParams => ExecResult,
        "Run one program here or on a machine (`on`) without a terminal; return its exit code and exactly what it wrote (base64). `argv` runs as given, `line` in that machine's shell. Everything it started ends with it: at its exit, at `timeout` (default 60 s), or when the caller goes away. A nonzero exit or a timeout is a result, not an error.",
        errors ["invalid_params", "spawn_failed", "machine_unknown", "unavailable", "needs_update"];
    "file.read" => file_read, FileReadParams => FileReadResult,
        "Read a text file here or on a machine (`on`): lines from `offset`, at most `limit` and 8 MB, and how many it has.",
        errors ["invalid_params", "not_found", "not_text", "io", "machine_unknown", "unavailable", "needs_update"];
    "file.write" => file_write, FileWriteParams => FileResult,
        "Write a file here or on a machine (`on`), making missing folders. Swapped in whole: a reader sees old or new, never half. An existing file keeps its mode; a symlink is followed.",
        errors ["invalid_params", "io", "machine_unknown", "unavailable", "needs_update"];
    "file.edit" => file_edit, FileEditParams => FileResult,
        "Edit a text file here or on a machine (`on`): each `old` must be found exactly once in the file as it was, edits must not overlap; all are made or none. Written like file.write.",
        errors ["invalid_params", "edit_failed", "not_found", "not_text", "io", "machine_unknown", "unavailable", "needs_update"];
    "doc.get" => doc_get, DocGetParams => DocGetResult,
        "Read an opaque JSON document and its version (zero when never written). Optional on selects another machine.",
        errors ["invalid_params", "machine_unknown", "unavailable", "needs_update"];
    "doc.set" => doc_set, DocSetParams => DocSetResult,
        "Write an opaque JSON document (at most 1 MiB) if its version still matches. Null deletes the value but retains its version. Persists atomically and emits a doc event.",
        errors ["invalid_params", "conflict", "internal", "machine_unknown", "unavailable", "needs_update"];
    "session.list" => session_list, SessionListParams => SessionListResult,
        "The agent sessions that ran in a folder, here or on a machine (`on`), newest first: every agent Hyper-0x has a session finder for (Claude Code, Codex, OpenCode, Gemini and more), read from each agent's own store (OpenCode's database read-only). Files that cannot be read are left out.",
        errors ["invalid_params", "machine_unknown", "unavailable", "needs_update"];
    "session.resume_argv" => session_resume_argv, SessionParams => SessionResumeResult,
        "The command (argv, never a shell string) that resumes an agent's session, here or on a machine (`on`): Claude Code, Codex, OpenCode and the other agents the runtime restores. The id must have its agent's shape.",
        errors ["invalid_params", "machine_unknown", "unavailable", "needs_update"];
    "session.trash" => session_trash, SessionParams => SessionTrashResult,
        "Move a Claude Code, Codex or OpenCode (JSON storage) session's files from the agent's own store to the OS trash (Recycle Bin, Trash), here or on a machine (`on`); never a permanent delete. Links are never followed. `unsupported` where there is no trash, or for an OpenCode session kept in its database.",
        errors ["invalid_params", "not_found", "unsupported", "unavailable", "machine_unknown", "needs_update"];
    "worktree.list" => worktree_list, WorktreeListParams => crate::worktree::Listing,
        "Every worktree of the repository a folder belongs to, here or on a machine (`on`): path, branch (null when detached), main checkout first, uncommitted changes, commits ahead of and behind the default branch, why its work is already in the default branch, and its last commit time. Done by h0x-wt, shipped next to h0x-core.",
        errors ["not_git", "missing_tool", "failed", "invalid_params", "machine_unknown", "unavailable", "needs_update"];
    "worktree.create" => worktree_create, WorktreeCreateParams => crate::worktree::Created,
        "Make a worktree for a branch at `~/.h0x/worktrees/<repo>/<branch folder>`, here or on a machine (`on`): a new branch from `base` (default: the default branch), or the existing branch as it is. Never runs the repository's hooks. `checked_out` when the branch already has a worktree.",
        errors ["not_git", "missing_tool", "checked_out", "failed", "invalid_params", "machine_unknown", "unavailable", "needs_update"];
    "worktree.remove" => worktree_remove, WorktreeRemoveParams => crate::worktree::Removed,
        "Remove a worktree, here or on a machine (`on`). `unpushed` when a submodule has commits no remote has (unless `force`). The branch goes too only when its work is already in the default branch. `dirty` when it has uncommitted changes (unless `force`); `main_checkout` for the main checkout. Never runs hooks.",
        errors ["not_git", "missing_tool", "dirty", "unpushed", "main_checkout", "failed", "invalid_params", "machine_unknown", "unavailable", "needs_update"];
    "worktree.merge" => worktree_merge, WorktreeMergeParams => crate::worktree::Merged,
        "Merge a worktree's branch into the default branch (or `target`), squashed unless `squash` is false (then rebased and fast-forwarded), and remove the worktree and branch, here or on a machine (`on`). `conflict` lists the conflicting files and leaves both branches as they were. Never runs hooks.",
        errors ["not_git", "missing_tool", "conflict", "unpushed", "main_checkout", "failed", "invalid_params", "machine_unknown", "unavailable", "needs_update"];
    "events.subscribe" => events_subscribe, SubscribeParams => SubscribeResult,
        "Snapshot of matching terminals, then every fact change in order (created, lost, restarted, asleep, keep, finished, removed, status, turn, title, labels, report, size, doc) as `event` notifications, `heartbeat` every 15 s, and `missed` + fresh snapshot for a subscriber that fell behind.",
        errors ["not_found", "machine_unknown"];
    "machine.add" => machine_add, MachineAddParams => crate::machines::Machine,
        "Add another machine: dial it over ssh, check that h0x-core answers there, and keep it under a name.",
        errors ["invalid_params", "name_taken", "already_added", "unreachable", "h0x_core_missing", "incompatible", "unavailable"];
    "machine.list" => machine_list, Empty => MachineListResult,
        "The machines this core has added, and `save_error` while its state can't be saved or `config.toml` can't be read.",
        errors [];
    "machine.connect" => machine_connect, MachineParams => crate::remote::MachineView,
        "Dial a machine now instead of at its next retry (after a login), and report its line.",
        errors ["machine_unknown"];
    "machine.rename" => machine_rename, MachineRenameParams => crate::machines::Machine,
        "Give a machine a new name here. Only this core's name for it changes.",
        errors ["invalid_params", "name_taken", "machine_unknown", "unavailable"];
    "machine.rm" => machine_rm, MachineParams => RemoveResult,
        "Forget a machine. Its terminals keep running there.",
        errors ["machine_unknown", "unavailable"];
    "rpc.discover" => rpc_discover, Empty => serde_json::Value,
        "The whole API as an OpenRPC document: every method with its params, result and errors in JSON Schema.",
        errors [];
}

fn version() -> String {
    env!("CARGO_PKG_VERSION").into()
}

fn resolve(core: &Core, address: &str) -> Result<u32, RpcError> {
    let local = crate::addr::local(address, &core.info.id, &core.info.name)?;
    core.lock().reg.resolve(local)
}

fn record(core: &Core, id: u32) -> Result<Terminal, RpcError> {
    core.lock().reg.terminals.get(&id).cloned().ok_or_else(|| {
        RpcError::new("not_found", format!("{} was removed", crate::terminals::address(id)), "see `h0x-core ls --all`")
    })
}

async fn hello(core: Ctx<'_>, p: HelloParams) -> Result<HelloResult, RpcError> {
    if let Some(g) = p.generation.filter(|g| *g != GENERATION) {
        return Err(RpcError::new(
            "unsupported_generation",
            format!("protocol generation {g} not supported"),
            format!("this core speaks generation {GENERATION}"),
        ));
    }
    Ok(HelloResult {
        generation: GENERATION,
        version: version(),
        core: core.info.clone(),
        framed: p.framed,
        methods: METHOD_NAMES.iter().map(|m| m.to_string()).collect(),
        features: FEATURES.iter().map(|f| f.to_string()).collect(),
    })
}

async fn server_status(core: Ctx<'_>, _: Empty) -> Result<StatusResult, RpcError> {
    let st = core.lock();
    let live = st.reg.terminals.values().filter(|t| t.is_live() && !t.asleep).count();
    let holders: Vec<HolderInfo> = st
        .holders
        .iter()
        .map(|l| HolderInfo {
            pid: l.pid,
            instance: l.instance.clone(),
            current: l.current,
            terminals: st
                .reg
                .terminals
                .values()
                .filter(|t| t.is_live() && t.holder.as_ref() == Some(&l.instance))
                .count(),
        })
        .collect();
    Ok(StatusResult {
        core: core.info.clone(),
        version: version(),
        pid: std::process::id(),
        uptime_ms: core.started.elapsed().as_millis() as u64,
        holder: holders.iter().find(|h| h.current).cloned(),
        holders,
        live,
        finished: st.reg.terminals.len() - live,
        keep_awake: crate::awake::held(),
        keep_awake_problem: crate::awake::problem(),
        installed_by: crate::client::installed_by().map(String::from),
    })
}

async fn server_stop(core: Ctx<'_>, _: Empty) -> Result<StopResult, RpcError> {
    if core.restart.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(RpcError::new("unavailable", "the core is restarting", "run it again once it has restarted"));
    }
    crate::restart::discard(&core.paths);
    crate::safeagents::stop_all(&core.paths.state).await;
    // A running skill scan ends with the core: its scanner is killed and no partial report is written.
    if let Some(cancel) = SCAN_CANCEL.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    for _ in 0..60 {
        if !SCAN_RUNNING.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    if let Err(e) = core.shutdown().await {
        let _ = writeln!(io::stderr(), "core: shutdown registry flush failed: {}", e.message);
    }
    Ok(StopResult { stopped: true })
}

async fn server_restart(core: Ctx<'_>, _: Empty) -> Result<StopResult, RpcError> {
    // The next core knows only what is saved, and would end the programs it has no record of.
    core.save(&core.lock());
    if core.flush_saved().await.is_err() {
        let why = core.save_error(&core.lock()).unwrap_or_else(|| "the terminals can't be saved".into());
        return Err(RpcError::new("unavailable", format!("not restarted, nothing was stopped. {why}"), ""));
    }
    crate::restart::prepare(core).map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(StopResult { stopped: true })
}

async fn templates_list(core: Ctx<'_>, _: Empty) -> Result<TemplatesResult, RpcError> {
    Ok(TemplatesResult { templates: crate::templates::list(&core.paths) })
}

async fn route(_: Ctx<'_>, params: crate::route::RouteParams) -> Result<crate::route::RouteResult, RpcError> {
    blocking(move || Ok(crate::route::route(&params))).await
}

async fn text_redact(_: Ctx<'_>, params: crate::bridge::RedactParams) -> Result<crate::bridge::RedactResult, RpcError> {
    crate::bridge::redact_rpc(&params)
}

async fn terminal_vouch(core: Ctx<'_>, p: VouchParams) -> Result<VouchResult, RpcError> {
    Ok(VouchResult { ok: vouch_ok(core, &p.terminal, &p.scope).await })
}

async fn safe_ensure(core: Ctx<'_>, p: SafeEnsureParams) -> Result<SafeEnsureResult, RpcError> {
    let off = SafeEnsureResult { off: Some(true), ..Default::default() };
    if from_afar(core) || !vouch_ok(core, &p.terminal, &p.scope).await {
        return Ok(off);
    }
    let mode = crate::config::load(&core.paths.config)
        .map(|c| crate::safeagents::mode(&c))
        .unwrap_or(crate::safeagents::Mode::Off);
    let Some(pid) = core.peer.filter(|_| mode != crate::safeagents::Mode::Off) else { return Ok(off) };
    let terminal = resolve(core, &p.terminal).map(crate::terminals::address).unwrap_or_default();
    Ok(match crate::safeagents::ensure(&core.paths.state, mode, &p.upstream, pid, &terminal).await {
        Ok(url) => SafeEnsureResult { url: Some(url), ..Default::default() },
        Err(error) => SafeEnsureResult { error: Some(error), ..Default::default() },
    })
}

/// One background scan at a time.
static SCAN_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The running scan's stop flag: `server.stop` sets it, which kills the scanner.
static SCAN_CANCEL: std::sync::Mutex<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> =
    std::sync::Mutex::new(None);

async fn skills_scan(core: Ctx<'_>, p: SkillsScanParams) -> Result<SkillsScanResult, RpcError> {
    use std::sync::atomic::Ordering;
    let no = SkillsScanResult { started: false };
    if from_afar(core) || !vouch_ok(core, &p.terminal, &p.scope).await {
        return Ok(no);
    }
    // A config that can't be loaded scans nothing, whatever the hold makes of it.
    let config = crate::config::load(&core.paths.config).ok();
    let hold = config.as_ref().is_some_and(|c| c.extension_hold == Some(true));
    let on = hold || config.is_some_and(|c| c.skill_scan == Some(true));
    let cwd = std::path::PathBuf::from(&p.cwd);
    let folder = cwd.clone();
    if !on || !cwd.is_absolute() || crate::exec::look(move || folder.is_dir()).await != Some(true) {
        return Ok(no);
    }
    if SCAN_RUNNING.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return Ok(no);
    }
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    *SCAN_CANCEL.lock().unwrap_or_else(|p| p.into_inner()) = Some(cancel.clone());
    let state = core.paths.state.clone();
    std::thread::spawn(move || {
        // A panic must not leave the flag set.
        let _ = std::panic::catch_unwind(|| {
            let report = crate::skillscan::scan_now_cancellable(&state, &cwd, &cancel);
            if let Ok(report) = report
                && hold
            {
                calls::flag(&state, &report);
            }
        });
        SCAN_RUNNING.store(false, Ordering::SeqCst);
    });
    Ok(SkillsScanResult { started: true })
}

/// Whether the caller is inside this live terminal (its secret, and its process below the terminal's program).
async fn vouch_ok(core: Ctx<'_>, terminal: &str, scope: &str) -> bool {
    // A command started the instant the terminal opened can ask before the program's pid is
    // recorded: wait for it (the caller gives up after 1 s).
    let id = resolve(core, terminal).ok();
    let mut program = None;
    for _ in 0..50 {
        let (pid, waiting) = match id
            .and_then(|id| core.lock().reg.terminals.get(&id).map(|t| (t.vouched_pid(scope), t.awaiting_pid(scope))))
        {
            Some(found) => found,
            None => break,
        };
        program = pid;
        if pid.is_some() || !waiting {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    // The caller must descend from the program: a window detached from the terminal still carries the secret.
    match (program, core.peer) {
        (Some(program), Some(peer)) => crate::platform::descends_from(peer, program),
        _ => false,
    }
}

async fn extensions_watch(core: Ctx<'_>, p: calls::ExtensionWatchParams) -> Result<kept::Watched, RpcError> {
    from_the_app(core).await?;
    let (state, config, id) = (core.paths.state.clone(), core.paths.config.clone(), core.info.id.clone());
    blocking(move || kept::watch(&state, &config, &id, p.last, p.seen.as_deref()).map_err(refused)).await
}

async fn extensions_switch(core: Ctx<'_>, p: calls::ExtensionSwitchParams) -> Result<Empty, RpcError> {
    from_the_app(core).await?;
    let (state, config, id) = (core.paths.state.clone(), core.paths.config.clone(), core.info.id.clone());
    blocking(move || kept::switch(&state, &config, &id, p.on).map(|()| Empty {}).map_err(refused)).await
}

/// How long after its start a core that took over running terminals keeps the question waiting for
/// the app to be back.
const APP_BACK: std::time::Duration = std::time::Duration::from_secs(5);

async fn extensions_current(core: Ctx<'_>, _: Empty) -> Result<kept::Current, RpcError> {
    if from_afar(core) {
        return Err(refused("the blocker is only asked about on its own computer".into()));
    }
    let took_over = core.took_over.load(std::sync::atomic::Ordering::SeqCst);
    while took_over && !kept::armed(&core.paths.state) && core.started.elapsed() < APP_BACK {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let (state, config) = (core.paths.state.clone(), core.paths.config.clone());
    blocking(move || Ok(kept::current(&state, &config))).await
}

async fn extensions_list(core: Ctx<'_>, _: Empty) -> Result<calls::ExtensionList, RpcError> {
    if from_afar(core) {
        return Err(refused("the skill and MCP list is only given on its own computer".into()));
    }
    let (state, config) = (core.paths.state.clone(), core.paths.config.clone());
    blocking(move || Ok(calls::list(&state, &config))).await
}

async fn extensions_start(
    core: Ctx<'_>,
    p: calls::ExtensionStartParams,
) -> Result<calls::ExtensionStartResult, RpcError> {
    from_the_app(core).await?;
    let state = core.paths.state.clone();
    blocking(move || calls::start_with(&state, p.hold_all).map_err(refused)).await
}

async fn extensions_allow(core: Ctx<'_>, p: calls::ExtensionAllowParams) -> Result<Empty, RpcError> {
    from_the_app(core).await?;
    if p.items.is_empty() {
        return Err(RpcError::invalid_params("items is empty"));
    }
    let state = core.paths.state.clone();
    blocking(move || calls::allow(&state, p.items).map(|()| Empty {}).map_err(refused)).await
}

async fn extensions_block(core: Ctx<'_>, p: calls::ExtensionKeyParams) -> Result<Empty, RpcError> {
    from_the_app(core).await?;
    let state = core.paths.state.clone();
    blocking(move || calls::block(&state, &p.key).map(|()| Empty {}).map_err(refused)).await
}

async fn extensions_undo(core: Ctx<'_>, p: calls::ExtensionKeyParams) -> Result<Empty, RpcError> {
    from_the_app(core).await?;
    let state = core.paths.state.clone();
    blocking(move || calls::undo(&state, &p.key).map(|()| Empty {}).map_err(refused)).await
}

async fn extensions_tools(core: Ctx<'_>, p: calls::ExtensionToolsParams) -> Result<Empty, RpcError> {
    from_the_app(core).await?;
    let state = core.paths.state.clone();
    blocking(move || calls::set_tools(&state, &p).map(|()| Empty {}).map_err(refused)).await
}

async fn extensions_report(
    core: Ctx<'_>,
    p: report::ExtensionReportParams,
) -> Result<report::ExtensionReportResult, RpcError> {
    from_the_app(core).await?;
    let state = core.paths.state.clone();
    blocking(move || calls::personal_places().and_then(|places| report::write(&state, &places, &p)).map_err(refused))
        .await
}

async fn extensions_clean(
    core: Ctx<'_>,
    p: calls::ExtensionKeyParams,
) -> Result<clean::ExtensionCleanResult, RpcError> {
    from_the_app(core).await?;
    let state = core.paths.state.clone();
    blocking(move || calls::personal_places().map(|places| clean::preview(&state, &places, &p.key)).map_err(refused))
        .await
}

async fn extensions_clean_keep(
    core: Ctx<'_>,
    p: clean::ExtensionCleanKeepParams,
) -> Result<clean::ExtensionCleanKeepResult, RpcError> {
    from_the_app(core).await?;
    let state = core.paths.state.clone();
    let now = crate::runtime::now_ms() / 1000;
    blocking(move || calls::personal_places().and_then(|places| clean::keep(&state, &places, &p, now)).map_err(refused))
        .await
}

fn refused(why: String) -> RpcError {
    RpcError::new("refused", why, "see `h0x-core extensions list`")
}

/// Deciding what may run is the person's: taken only from a program the app itself started.
async fn from_the_app(core: Ctx<'_>) -> Result<(), RpcError> {
    let no = || refused("this can only be done in the Hyper-0x app, not from a terminal".into());
    let Some(peer) = core.peer.filter(|_| !from_afar(core)) else { return Err(no()) };
    let mut programs: Vec<u32> =
        core.lock().reg.terminals.values().filter(|t| t.is_live()).filter_map(|t| t.pid).filter(|p| *p > 1).collect();
    blocking(move || {
        use crate::platform::{app_parent, descends_from, in_terminal_job, session_of};
        let Some(app) = app_parent(peer) else { return Err(no()) };
        let callers = [peer, app];
        // One whose parents are gone still has its terminal's session, or on Windows its job.
        let in_session = callers.iter().any(|&c| session_of(c).is_some_and(|session| programs.contains(&session)));
        // Not even its own parent seen: then no look at the parents can be trusted.
        if in_session || in_terminal_job(&callers, &programs) || !descends_from(peer, app) {
            return Err(no());
        }
        // `exec` runs its program under the core, outside any terminal.
        programs.push(std::process::id());
        match callers.iter().any(|&c| programs.iter().any(|&program| descends_from(c, program))) {
            true => Err(no()),
            false => Ok(()),
        }
    })
    .await
}

async fn gate_stats(core: Ctx<'_>, _: Empty) -> Result<crate::gate::GateStats, RpcError> {
    crate::gate::read_stats(&core.paths.state)
        .map_err(|e| RpcError::new("unavailable", format!("cannot read the Token Saver counter: {e}"), "try again"))
}

async fn telemetry_stats(_: Ctx<'_>, _: Empty) -> Result<crate::telemetry::AgentUsage, RpcError> {
    Ok(crate::telemetry::stats())
}

async fn terminal_list(core: Ctx<'_>, p: ListParams) -> Result<ListResult, RpcError> {
    // Asked from another machine: only ours. Two machines that added each
    // other would otherwise ask each other back until the timeout.
    let afar = from_afar(core);
    let (mut terminals, mut hidden_finished, machines) = {
        let mut st = core.lock();
        core.prune(&mut st);
        let matching: Vec<&Terminal> = st
            .reg
            .terminals
            .values()
            .filter(|t| p.labels.iter().all(|Label(k, v)| t.labels.get(k) == Some(v)))
            .collect();
        let hidden = if p.all { 0 } else { matching.iter().filter(|t| !t.is_live()).count() };
        let terminals: Vec<serde_json::Value> =
            matching.into_iter().filter(|t| p.all || t.is_live()).cloned().map(|t| json!(Public(t))).collect();
        let machines = if afar { Vec::new() } else { st.machines.clone() };
        (terminals, hidden, machines)
    };
    // Each machine at once, each given a moment: a slow one never holds up the list.
    let asks: Vec<_> = machines
        .iter()
        .map(|m| {
            let (core, m, params) = (core.core.clone(), m.clone(), serde_json::to_value(&p).unwrap_or_default());
            tokio::spawn(async move {
                let ask = crate::remote::forward(&core, &m, "terminal.list", params);
                tokio::time::timeout(Duration::from_secs(3), ask).await.ok().and_then(Result::ok)
            })
        })
        .collect();
    let mut silent = Vec::new();
    for (ask, m) in asks.into_iter().zip(&machines) {
        if let Ok(Some(r)) = ask.await {
            terminals.extend(r["terminals"].as_array().cloned().unwrap_or_default());
            hidden_finished += r["hidden_finished"].as_u64().unwrap_or(0) as usize;
        } else {
            silent.push(&m.id);
        }
    }
    let machines = {
        let st = core.lock();
        let view = |m: &crate::machines::Machine| {
            let mut view = crate::remote::view(&st, m);
            // Its line is up, yet its terminals are missing from this list.
            if view.state == "connected" && silent.contains(&&m.id) {
                view.why = Some("not answering".into());
            }
            view
        };
        machines.iter().map(view).collect()
    };
    core.flush_observed().await?;
    Ok(ListResult { terminals, hidden_finished, machines })
}

async fn terminal_get(core: Ctx<'_>, p: TerminalParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    core.saw(p.caller.as_deref(), id);
    let result = record(core, id).map(Public);
    core.flush_observed().await?;
    result
}

async fn terminal_kill(core: Ctx<'_>, p: TerminalParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    if core.lock().reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
        // A link that just broke is usually back at once.
        core.wait_for(Duration::from_secs(3), |st| st.reachable(id).is_ok()).await;
        core.lock().reachable(id)?;
        core.lock().killing.insert(id);
        core.kill(&[id]).await;
    }
    core.saw(p.caller.as_deref(), id); // covers the exit it caused
    let result = record(core, id).map(Public);
    core.flush_saved().await?;
    result
}

async fn terminal_sleep(core: Ctx<'_>, p: SleepParams) -> Result<SleepResult, RpcError> {
    let mut left = Vec::new();
    let mut ids = Vec::new();
    not_stopping(&core.lock())?;
    match p.terminals {
        None => {
            let mut st = core.lock();
            st.waking.clear();
            // The app's phone panel and Telegram bot outlive "Close all terminals".
            ids.extend(
                st.reg
                    .terminals
                    .values()
                    .filter(|t| t.is_live() && !t.asleep && !t.labels.contains_key("h0x-bridge"))
                    .map(Terminal::id),
            );
        }
        Some(asked) => {
            for terminal in asked {
                match resolve(core, &terminal) {
                    Ok(id) => ids.push(id),
                    Err(e) if e.kind == "machine_unknown" => left.push(LeftAwake {
                        terminal,
                        why: "it is on another computer: only terminals on this one can sleep".into(),
                    }),
                    Err(e) => left.push(LeftAwake { terminal, why: e.message }),
                }
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    core.sleep(&ids).await;
    let mut slept = Vec::new();
    {
        let st = core.lock();
        for id in ids {
            let terminal = crate::terminals::address(id);
            let why = match st.reg.terminals.get(&id).filter(|t| t.is_live()) {
                Some(t) if t.asleep && t.holder.is_none() => {
                    slept.push(terminal);
                    continue;
                }
                Some(t) if t.asleep || t.starting() => "it is still starting",
                Some(_) => "it did not end in time and keeps running",
                None => "it has finished",
            };
            left.push(LeftAwake { terminal, why: why.into() });
        }
    }
    let _ = core.flush_observed().await; // it sleeps, saved or not; `save_error` tells
    Ok(SleepResult { slept, left })
}

async fn terminal_wake(core: Ctx<'_>, p: TerminalParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    core.core.wake(id).await?;
    let result = record(core, id).map(Public);
    let _ = core.flush_observed().await; // it runs, saved or not; `save_error` tells
    result
}

async fn terminal_rm(core: Ctx<'_>, p: TerminalParams) -> Result<RemoveResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        // A sleeping one has nothing to end: it closes as killed (its parent hears of it), then goes.
        if st.reg.terminals.get(&id).is_some_and(|t| t.asleep && t.holder.is_none()) {
            st.killing.insert(id);
            core.record_finish(&mut st, id, proto::Exit { code: None, signal: None }, "killed");
        }
        if st.reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
            return Err(RpcError::new(
                "live",
                format!("{} is still running", crate::terminals::address(id)),
                format!("kill it first: h0x-core kill {}", crate::terminals::address(id)),
            ));
        }
        core.remove(&mut st, id);
    }
    core.flush_saved().await?;
    Ok(RemoveResult { removed: crate::terminals::address(id) })
}

async fn terminal_keep(core: Ctx<'_>, p: KeepParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    // `--rm` forgets a finished terminal at once: keep what it looked like at its end.
    let mut ended = None;
    {
        let mut st = core.lock();
        let t = st.reg.terminals.get_mut(&id).expect("resolved");
        if !t.is_live() {
            return Err(RpcError::invalid_params("only live terminals can be kept"));
        }
        t.keep = p.keep;
        let lost = (!p.keep && t.holder.is_none()).then(|| t.reason.clone().unwrap_or_else(|| "holder_lost".into()));
        let before = t.clone();
        core.emit(&mut st, "keep", id, json!({"keep": p.keep}));
        if let Some(reason) = lost {
            core.record_finish(&mut st, id, proto::Exit { code: None, signal: None }, &reason);
            core.changed.notify_waiters();
            if !st.reg.terminals.contains_key(&id) {
                ended = Some(Terminal { state: "finished".into(), pid: None, reason: Some(reason), ..before });
            }
        }
        core.save(&st);
    }
    let result = record(core, id).map(Public);
    core.flush_saved().await?;
    match (result, ended) {
        (Err(_), Some(ended)) => Ok(Public(ended)),
        (result, _) => result,
    }
}

async fn terminal_label(core: Ctx<'_>, p: LabelParams) -> Result<Public, RpcError> {
    let id = resolve(core, &p.terminal)?;
    {
        let mut st = core.lock();
        let was = st.reg.terminals.get(&id).cloned();
        st.reg.label(id, &labels(&p.labels))?;
        core.save(&st);
        let labels = serde_json::to_value(&st.reg.terminals[&id].labels).unwrap_or_default();
        core.emit_from(&mut st, "labels", id, json!({"labels": labels}), was.as_ref());
    }
    let result = record(core, id).map(Public);
    core.flush_saved().await?;
    result
}

async fn terminal_read(core: Ctx<'_>, p: ReadParams) -> Result<ReadResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    core.saw(p.caller.as_deref(), id);
    // A full-screen app keeps its history to itself: scroll it to read it.
    let full_screen = core.lock().screens.get(&id).is_some_and(|s| s.alt_screen());
    if full_screen && p.lines > 0 {
        let lines = p.lines.min(FINISHED_LINES);
        let result = match core.stitch(id, lines).await {
            Some((text, complete)) => ReadResult { text, complete, how: "stitched".into(), why: None },
            None => {
                let st = core.lock();
                let text = st.screens.get(&id).map(|s| crate::stitch::text(&s.screen_rows())).unwrap_or_default();
                let why = st
                    .reg
                    .terminals
                    .get(&id)
                    .and_then(|t| t.status.as_ref())
                    .filter(|s| matches!(s.state.as_str(), "working" | "blocked" | "error"))
                    .map(|s| s.state.clone());
                ReadResult { text, complete: false, how: "screen".into(), why }
            }
        };
        core.flush_observed().await?;
        return Ok(result);
    }
    let result = {
        let st = core.lock();
        let t = st.reg.terminals.get(&id).expect("resolved");
        let lines = if t.is_live() { p.lines } else { p.lines.min(FINISHED_LINES) };
        let rows = t.rows as usize;
        let exact = t.screen == "exact";
        let text = core.screen_text(&st, id);
        let mut complete = exact && text.is_some();
        let text = text.unwrap_or_default();
        let all: Vec<&str> = text.trim_end_matches('\n').lines().collect();
        let start = all.len().saturating_sub(rows + lines);
        // Asked for more than is kept, and more was printed than is kept: some is gone.
        let kept = all.len().saturating_sub(rows).min(lines);
        if p.lines > kept && t.printed > (kept + rows) as u64 {
            complete = false;
        }
        if p.lines > 0 && !t.is_live() && t.full_screen {
            complete = false;
        }
        ReadResult {
            text: all[start..].join("\n"),
            complete,
            how: if p.lines == 0 { "screen" } else { "history" }.into(),
            why: None,
        }
    };
    core.flush_observed().await?;
    Ok(result)
}

async fn terminal_attach(core: Ctx<'_>, p: AttachParams) -> Result<AttachResult, RpcError> {
    let Some(conn) = core.conn else {
        return Err(RpcError::new(
            "needs_framed",
            "attach needs a framed connection",
            "send hello with framed: true first, or use `h0x-core attach`",
        ));
    };
    let id = resolve(core, &p.terminal)?;
    let req = crate::viewers::AttachRequest {
        observe: p.observe,
        resize_notifications: p.resize_notifications,
        history: p.history,
        size: (p.cols, p.rows),
        display: p.display,
        resumed: p.resumed,
        caller: p.caller,
    };
    let channel = core.attach(conn, id, req)?;
    Ok(AttachResult {
        channel,
        terminal: Public(record(core, id)?),
        resize_notifications: p.observe && p.resize_notifications,
        automatic_input: true,
    })
}

/// Keeps what `child` sent as its last report, if `parent` is the terminal that started it.
/// `typed`: the parent has read it, so the end of this turn is no news to it.
fn keep_report(
    core: &Core,
    st: &mut crate::runtime::State,
    child: u32,
    parent: u32,
    text: &str,
    turn: u64,
    typed: bool,
) {
    let parent = crate::terminals::address(parent);
    let Some(c) = st.reg.terminals.get_mut(&child).filter(|c| c.parent.as_deref() == Some(parent.as_str())) else {
        return;
    };
    c.told_parent |= typed;
    if let Some(mut report) = crate::terminals::Report::new(text, crate::runtime::now_ms()) {
        report.turn = turn;
        c.last_report = Some(report.clone());
        core.save(st);
        core.emit(st, "report", child, json!({"last_report": report}));
    }
}

async fn terminal_send(core: Ctx<'_>, p: SendParams) -> Result<SendResult, RpcError> {
    send(core, p, false).await
}

/// `terminal.send` from a machine this core dialed: typed only into a reporting agent.
pub(crate) async fn send_back(core: Ctx<'_>, params: serde_json::Value) -> Result<serde_json::Value, RpcError> {
    let sent = send(core, crate::rpc::parse_params(params)?, true).await?;
    serde_json::to_value(sent).map_err(|e| RpcError::internal(e.to_string()))
}

async fn send(core: Ctx<'_>, p: SendParams, agent_only: bool) -> Result<SendResult, RpcError> {
    let timeout = wait_timeout(core, p.timeout)?; // checked before anything is typed
    let id = resolve(core, &p.terminal)?;
    let text = if agent_only {
        core.tagged_afar(p.caller.as_deref().unwrap_or_default(), &p.text)
    } else {
        core.tagged(p.caller.as_deref(), id, &p.text, false)
    };
    let child = p.caller.as_deref().and_then(crate::terminals::parse_id);
    // The sender's turn now: the send may wait for the parent until after it ends.
    let turn = child.and_then(|c| core.lock().reg.terminals.get(&c).map(|t| t.turn)).unwrap_or_default();
    let from = if agent_only { Some(crate::input::Asker::Machine) } else { child.map(crate::input::Asker::Child) };
    let sent = core.send_from(from, id, &text, p.force, p.only_if.map(|w| word(&w)).as_deref()).await;
    // A report refused because the parent's agent is not in front is kept all the same.
    if let Some(child) = child
        && sent.as_ref().map_or_else(|e| e.kind == "at_shell", |_| true)
    {
        keep_report(core, &mut core.lock(), child, id, &p.text, turn, sent.is_ok());
    }
    let sent = sent?;
    if sent.status.as_deref() == Some("working") {
        let mut st = core.lock();
        let from = p
            .caller
            .as_deref()
            .and_then(crate::terminals::parse_id)
            .and_then(|c| st.reg.terminals.get(&c))
            .map(|t| t.address.clone());
        let from = from.or_else(|| p.caller.clone().filter(|c| c.contains('/'))); // a child on another machine
        st.messages.insert(id, from);
        drop(st);
        core.changed.notify_waiters();
    }
    core.saw(p.caller.as_deref(), id);
    if let Some(caller) = &p.caller {
        core.lock().last_send.insert((caller.clone(), id), sent.turn);
    }
    let wait = if p.wait && sent.started == Some(false) {
        Some(core.wait_result(id, false, "not_started", None))
    } else if p.wait {
        let spec = WaitSpec { output: None, timeout, after_turn: Some(sent.turn) };
        Some(watched(core, p.caller.clone(), id, spec).await?)
    } else {
        None
    };
    core.flush_observed().await?;
    Ok(SendResult { status: sent.status, turn: sent.turn, started: sent.started, wait })
}

async fn machine_exec(core: Ctx<'_>, p: ExecParams) -> Result<ExecResult, RpcError> {
    crate::exec::run(core, p, from_afar(core)).await
}

fn from_afar(core: Ctx<'_>) -> bool {
    core.conn.is_some_and(|conn| crate::remote::is_peer(conn))
}

async fn file_read(core: Ctx<'_>, p: FileReadParams) -> Result<FileReadResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::read(p, afar)).await
}

async fn file_write(core: Ctx<'_>, p: FileWriteParams) -> Result<FileResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::write(p, afar)).await
}

async fn file_edit(core: Ctx<'_>, p: FileEditParams) -> Result<FileResult, RpcError> {
    let afar = from_afar(core);
    blocking(move || crate::files::edit(p, afar)).await
}

async fn session_list(core: Ctx<'_>, p: SessionListParams) -> Result<SessionListResult, RpcError> {
    if p.folder.is_empty() {
        return Err(RpcError::invalid_params("folder is empty"));
    }
    let folder = crate::exec::folder(Some(&p.folder), from_afar(core));
    let roots = crate::sessions::Roots::from_env();
    blocking(move || Ok(SessionListResult { sessions: crate::sessions::list(&folder, &roots) })).await
}

async fn session_resume_argv(_: Ctx<'_>, p: SessionParams) -> Result<SessionResumeResult, RpcError> {
    let argv = crate::sessions::resume_argv(&p.agent, &p.id).map_err(RpcError::invalid_params)?;
    Ok(SessionResumeResult { argv })
}

async fn session_trash(_: Ctx<'_>, p: SessionParams) -> Result<SessionTrashResult, RpcError> {
    let roots = crate::sessions::Roots::from_env();
    blocking(move || {
        let trashed = crate::sessions::trash(&p.agent, &p.id, &roots)?;
        Ok(SessionTrashResult { trashed: trashed.iter().map(|p| p.display().to_string()).collect() })
    })
    .await
}

async fn worktree_list(core: Ctx<'_>, p: WorktreeListParams) -> Result<crate::worktree::Listing, RpcError> {
    if p.folder.is_empty() {
        return Err(RpcError::invalid_params("folder is empty"));
    }
    let folder = crate::exec::folder(Some(&p.folder), from_afar(core));
    blocking(move || crate::worktree::list(&folder).map_err(crate::worktree::Error::rpc)).await
}

async fn worktree_create(core: Ctx<'_>, p: WorktreeCreateParams) -> Result<crate::worktree::Created, RpcError> {
    if p.folder.is_empty() {
        return Err(RpcError::invalid_params("folder is empty"));
    }
    let folder = crate::exec::folder(Some(&p.folder), from_afar(core));
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .ok_or_else(|| RpcError::internal("no home folder"))?;
    blocking(move || {
        crate::worktree::create(&home, &folder, &p.branch, p.base.as_deref()).map_err(crate::worktree::Error::rpc)
    })
    .await
}

async fn worktree_remove(core: Ctx<'_>, p: WorktreeRemoveParams) -> Result<crate::worktree::Removed, RpcError> {
    if p.path.is_empty() {
        return Err(RpcError::invalid_params("path is empty"));
    }
    let path = crate::exec::folder(Some(&p.path), from_afar(core));
    let remove = if p.check { crate::worktree::check } else { crate::worktree::remove };
    blocking(move || remove(&path, p.force).map_err(crate::worktree::Error::rpc)).await
}

async fn worktree_merge(core: Ctx<'_>, p: WorktreeMergeParams) -> Result<crate::worktree::Merged, RpcError> {
    if p.path.is_empty() {
        return Err(RpcError::invalid_params("path is empty"));
    }
    let path = crate::exec::folder(Some(&p.path), from_afar(core));
    blocking(move || crate::worktree::merge(&path, p.target.as_deref(), p.squash).map_err(crate::worktree::Error::rpc))
        .await
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, RpcError> + Send + 'static) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(f).await.map_err(|e| RpcError::internal(e.to_string()))?
}

async fn terminal_put(core: Ctx<'_>, p: PutParams) -> Result<PutResult, RpcError> {
    let too_big = || RpcError::invalid_params(format!("at most {} MB per put", crate::put::MAX_BYTES >> 20));
    if p.data.len() / 4 * 3 > crate::put::MAX_BYTES + 3 {
        return Err(too_big());
    }
    let bytes = crate::put::decode(&p.data).ok_or_else(|| RpcError::invalid_params("data is not base64"))?;
    if bytes.len() > crate::put::MAX_BYTES {
        return Err(too_big());
    }
    let id = resolve(core, &p.terminal)?;
    if !record(core, id)?.is_live() {
        return Err(RpcError::new(
            "finished",
            format!("{} has finished", crate::terminals::address(id)),
            "nothing there to read it",
        ));
    }
    let t = record(core, id)?;
    if t.asleep {
        t.check_program()?;
    }
    let path = crate::put::stage(&core.paths.state, id, &p.name, &bytes)
        .map_err(|e| RpcError::internal(format!("cannot write the file: {e}")))?;
    Ok(PutResult { path: path.display().to_string(), bytes: bytes.len() })
}

async fn terminal_keys(core: Ctx<'_>, p: KeysParams) -> Result<KeysResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let (status, turn) = core.keys(id, &p.keys).await?;
    core.saw(p.caller.as_deref(), id);
    core.flush_observed().await?;
    Ok(KeysResult { status, turn })
}

async fn terminal_interrupt(core: Ctx<'_>, p: InterruptParams) -> Result<InterruptResult, RpcError> {
    use crate::input::Interrupted;
    let timeout = seconds(p.timeout)?.unwrap_or(Duration::from_secs(10));
    let id = resolve(core, &p.terminal)?;
    let (outcome, key) = core.interrupt(id, timeout).await?;
    let outcome = match outcome {
        Interrupted::Stopped => "stopped",
        Interrupted::Exited => "exited",
        Interrupted::StillWorking => "still_working",
        Interrupted::Unknown => "unknown",
    };
    core.flush_observed().await?;
    Ok(InterruptResult { outcome: outcome.into(), key })
}

async fn terminal_restart_agent(core: Ctx<'_>, p: RestartAgentParams) -> Result<RestartAgentResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let (agent, session) = core.restart_agent(id).await?;
    core.flush_observed().await?;
    Ok(RestartAgentResult { agent, session })
}

async fn events_subscribe(core: Ctx<'_>, p: SubscribeParams) -> Result<SubscribeResult, RpcError> {
    use crate::events::{Filter, Sink};
    // A terminal on a machine is named as it is here; one here, by its id.
    let address = |t: &str| match t.split_once('/').filter(|(m, _)| core.lock().machines.iter().any(|x| x.name == *m)) {
        Some(_) => Ok(t.to_string()),
        None => resolve(core, t).map(crate::terminals::address),
    };
    let terminal = p.terminal.as_deref().map(address).transpose()?;
    let children_of = p.children_of.as_deref().map(address).transpose()?;
    let filter = Filter { terminal, children_of, labels: labels(&p.labels), here_only: from_afar(core) };
    let (sink, channel) = match (core.conn, core.plain) {
        (Some(conn), _) => {
            let channel = conn.new_channel();
            conn.with(|out| out.open(channel));
            (Sink::Framed { conn: conn.clone(), channel }, Some(channel))
        }
        (None, Some(slot)) => {
            let (tx, rx) = tokio::sync::mpsc::channel(crate::events::PLAIN_QUEUE);
            let behind = Arc::new(std::sync::atomic::AtomicBool::new(false));
            *slot.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(PlainSub { rx, behind: behind.clone(), filter: filter.clone() });
            (Sink::Plain { tx, behind }, None)
        }
        (None, None) => return Err(RpcError::internal("no connection to deliver events on")),
    };
    let (seq, terminals) = {
        let mut st = core.lock();
        let terminals = core.matching(&st, &filter);
        core.subscribe(&mut st, filter, sink);
        (st.events.seq, terminals)
    };
    if let Some(channel) = channel {
        crate::server::heartbeat(core.core.clone(), core.conn.expect("framed").clone(), channel);
    }
    Ok(SubscribeResult { seq, terminals, channel })
}

/// A machine name that is free: valid, not another machine's, not this core's own.
fn free_name(core: &Core, st: &crate::runtime::State, name: &str) -> Result<(), RpcError> {
    crate::addr::check_name(name)?;
    if name == core.info.name || name == core.info.id || st.machines.iter().any(|m| m.name == name) {
        return Err(RpcError::new(
            "name_taken",
            format!("{name:?} is already a machine here"),
            "pick another with --name",
        ));
    }
    Ok(())
}

async fn machine_add(core: Ctx<'_>, p: MachineAddParams) -> Result<crate::machines::Machine, RpcError> {
    let (target, via) = match (p.target, p.via) {
        (Some(target), None) => (crate::machines::ssh_target(target), false),
        (None, Some(command)) => (command, true),
        _ => return Err(RpcError::invalid_params("give either target or via")),
    };
    let to = crate::machines::Reach { target: &target, via };
    crate::machines::check_target(to)?;
    if let Some(session) = &p.session {
        crate::addr::check_name(session)?;
    }
    let name = |st: &crate::runtime::State| match &p.name {
        Some(name) => free_name(core, st, name).map(|_| name.clone()),
        None => (!via)
            .then(|| crate::machines::default_name(&target, |name| free_name(core, st, name).is_err()))
            .flatten()
            .ok_or_else(|| {
                RpcError::invalid_params(format!("can't make a name from {target:?}")).with_hint("give one with --name")
            }),
    };
    name(&core.lock())?;
    let (hello, line_key) = crate::machines::hello(&core.paths, to, p.session.as_deref()).await?;
    let text = |k: &str| hello["core"][k].as_str().unwrap_or_default().to_string();
    let mut st = core.lock();
    let machine = crate::machines::Machine {
        name: name(&st)?,
        target,
        via,
        temporary: p.temporary,
        session: p.session,
        id: text("id"),
        host: text("name"),
        version: hello["version"].as_str().unwrap_or_default().into(),
        line_key,
    };
    if machine.id == core.info.id {
        return Err(RpcError::invalid_params(format!("{} is this core", machine.target))
            .with_hint("add another machine, or another --session"));
    }
    if let Some(m) = st.machines.iter().find(|m| m.id == machine.id) {
        // Reached another way yet the same core: a copy of that machine's disk
        // whose system kept its machine id (some container images).
        if (m.target.as_str(), m.via) != (machine.target.as_str(), machine.via) {
            return Err(RpcError::new(
                "already_added",
                format!("{} answers as {}'s core: it looks like a copy of {}", machine.target, m.name, m.name),
                "on the copy, stop h0x-core and delete its core.json and line.key in h0x-core's state folder, then add it again",
            ));
        }
        return Err(RpcError::new(
            "already_added",
            format!("that core is already added as {}", m.name),
            format!("rename it: h0x-core machine rename {} <name>", m.name),
        ));
    }
    let mut machines = st.machines.clone();
    machines.push(machine.clone());
    crate::machines::save(&core.paths.state, &machines)?;
    st.machines = machines;
    drop(st);
    crate::remote::keep_up(core.core, machine.id.clone());
    Ok(machine)
}

async fn machine_list(core: Ctx<'_>, _: Empty) -> Result<MachineListResult, RpcError> {
    let config = crate::config::load(&core.paths.config).err();
    let st = core.lock();
    Ok(MachineListResult {
        machines: st.machines.iter().map(|m| crate::remote::view(&st, m)).collect(),
        save_error: core
            .save_error(&st)
            .or_else(|| config.map(|e| format!("Settings can't be read, so the defaults are used: {}", e.message))),
        set_aside: crate::paths::kept_aside(&core.paths.state.join("docs.json")).map(|kept| {
            format!(
                "Saved spaces and tabs were damaged, so they start empty. The old file is kept at {}",
                kept.display()
            )
        }),
    })
}

async fn machine_connect(core: Ctx<'_>, p: MachineParams) -> Result<crate::remote::MachineView, RpcError> {
    let m = {
        let st = core.lock();
        st.machines
            .iter()
            .find(|m| m.name == p.machine)
            .cloned()
            .ok_or_else(|| crate::machines::unknown(&st.machines, &p.machine))?
    };
    let connected = matches!(core.lock().lines.get(&m.id), Some(crate::remote::LineState::Connected(_)));
    if !connected {
        crate::remote::keep_up(core.core, m.id.clone());
        crate::remote::dialed(core, &m.id).await;
    }
    Ok(crate::remote::view(&core.lock(), &m))
}

async fn machine_rename(core: Ctx<'_>, p: MachineRenameParams) -> Result<crate::machines::Machine, RpcError> {
    let mut st = core.lock();
    let i = st
        .machines
        .iter()
        .position(|m| m.name == p.machine)
        .ok_or_else(|| crate::machines::unknown(&st.machines, &p.machine))?;
    if p.new_name != p.machine {
        free_name(core, &st, &p.new_name)?;
    }
    let id = st.machines[i].id.clone();
    let mut machines = st.machines.clone();
    machines[i].name = p.new_name.clone();
    crate::machines::save(&core.paths.state, &machines)?;
    st.machines = machines;
    if p.new_name != p.machine {
        crate::remote::rename_mirror(core, &mut st, &id, &p.machine, &p.new_name);
    }
    Ok(st.machines[i].clone())
}

async fn machine_rm(core: Ctx<'_>, p: MachineParams) -> Result<RemoveResult, RpcError> {
    let mut st = core.lock();
    let i = st
        .machines
        .iter()
        .position(|m| m.name == p.machine)
        .ok_or_else(|| crate::machines::unknown(&st.machines, &p.machine))?;
    let mut machines = st.machines.clone();
    let gone = machines.remove(i);
    crate::machines::save(&core.paths.state, &machines)?;
    st.machines = machines;
    crate::remote::forget(core, &mut st, &gone);
    let last_on_target = !st.machines.iter().any(|m| m.target == gone.target);
    drop(st);
    if last_on_target {
        crate::machines::logout(&core.paths, gone.reach());
    }
    Ok(RemoveResult { removed: gone.name })
}

async fn rpc_discover(_: Ctx<'_>, _: Empty) -> Result<serde_json::Value, RpcError> {
    Ok(openrpc())
}
