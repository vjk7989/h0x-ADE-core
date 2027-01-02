//! Lost kept records, and sleeping ones, stay live without a holder until a replacement shell starts.
use crate::holder_proto as proto;
use crate::input::Step;
use crate::rpc::RpcError;
use crate::runtime::{Core, State, now_ms};
use crate::terminals::{AgentRun, KEEP_RETRY_MS, Terminal};
use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// `started_ms` of a saved agent run whose resume line is not typed yet.
pub(crate) const UNTYPED: u64 = 0;

impl Terminal {
    pub(crate) fn schedule_restart(&mut self, now: u64) {
        let stable = self.program_started_ms.is_some_and(|at| now.saturating_sub(at) >= 10_000);
        self.restart_delay_ms = if stable {
            KEEP_RETRY_MS
        } else {
            match self.restart_delay_ms {
                0 => KEEP_RETRY_MS,
                KEEP_RETRY_MS => 3000,
                3000 => 6000,
                6000 => 12_000,
                12_000 => 30_000,
                _ => 60_000,
            }
        };
        self.restart_after_ms = now + self.restart_delay_ms;
        self.program_started_ms = None;
    }
}

impl Core {
    pub(crate) fn spawn_failed(&self, st: &mut crate::runtime::State, id: u32) {
        let t = st.reg.terminals.get_mut(&id).expect("failed spawn");
        if st.killing.contains(&id) || !t.keep || t.reason.as_deref().is_none_or(|r| r == "spawn_pending") {
            let reason = t.reason.clone().filter(|r| r != "spawn_pending").unwrap_or_else(|| "holder_lost".into());
            self.record_finish(st, id, proto::Exit { code: None, signal: None }, &reason);
        } else {
            t.schedule_restart(now_ms());
        }
        // Only now: finish counts a loss by the holder or pid; `--rm` may have removed the record.
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            t.holder = None;
            t.pid = None;
        }
        self.save(st);
        self.changed.notify_waiters();
    }

    pub(crate) async fn recover_kept(self: Arc<Self>, startup: bool) {
        if startup {
            self.type_left_over();
        }
        let lost = |t: &Terminal| t.is_live() && t.keep && !t.asleep && t.holder.is_none();
        let pending = self.lock().reg.terminals.values().any(lost);
        if !pending || crate::platform::host_shutdown_in_progress() {
            return;
        }
        if self.sweeps.load(Ordering::SeqCst) != 0 || self.lock().stopping || self.restart.load(Ordering::SeqCst) {
            return;
        }
        let (shell, base_env) = match self.replacement_shell().await {
            Ok(ready) => ready,
            Err(e) => {
                let _ = writeln!(io::stderr(), "core: kept terminals waiting for {e}");
                return;
            }
        };
        let looks: Vec<_> = {
            let st = self.lock();
            let due = st.reg.terminals.values().filter(|t| lost(t));
            due.filter(|t| startup || t.restart_after_ms <= now_ms())
                .map(|t| (t.id(), tokio::spawn(crate::exec::look(folder_of(t)))))
                .collect()
        };
        let mut folders = std::collections::HashMap::new();
        for (id, look) in looks {
            folders.insert(id, look.await.ok().flatten().flatten());
        }
        let mut st = self.lock();
        if st.stopping
            || self.restart.load(Ordering::SeqCst)
            || self.sweeps.load(Ordering::SeqCst) != 0
            || crate::platform::host_shutdown_in_progress()
        {
            return;
        }
        let ids: Vec<u32> =
            st.reg.terminals.values().filter(|t| lost(t) && folders.contains_key(&t.id())).map(|t| t.id()).collect();
        let mut typed = Vec::new();
        for id in ids {
            let Some(instance) = st.current().map(|h| h.instance.clone()) else { break };
            let folder = folders.remove(&id).flatten();
            if let Some(resume) = self.start_shell(&mut st, id, instance, &shell, base_env.clone(), folder) {
                typed.push((id, resume));
            }
        }
        drop(st);
        for (id, shell) in typed {
            tokio::spawn(self.clone().type_resume(id, shell));
        }
    }

    /// A restart of the core can come between a new shell and its resume line.
    fn type_left_over(self: &Arc<Self>) {
        let mut st = self.lock();
        let untyped = |t: &&Terminal| {
            let waiting = t.agent.as_ref().is_some_and(|a| a.started_ms == UNTYPED);
            t.is_live() && !t.asleep && t.holder.is_some() && waiting
        };
        let ids: Vec<u32> = st.reg.terminals.values().filter(untyped).map(|t| t.id()).collect();
        for id in ids {
            let t = &st.reg.terminals[&id];
            let (scope, shell) = (t.scope.clone(), t.argv.first().cloned().unwrap_or_default());
            // What this shell was started with is not known here: resume, never start fresh.
            let Some((session, line, typed)) = resume_for(&st, id, Path::new(&shell), None) else { continue };
            let seen = st.output_seq.get(&id).copied().unwrap_or(0);
            if typed {
                st.resumed.insert(id, (session, None));
            }
            tokio::spawn(self.clone().type_resume(id, Resume { seen, scope, line, typed, fresh: None }));
        }
    }

    /// A holder for a replacement shell, the shell and the environment it starts from.
    async fn replacement_shell(self: &Arc<Self>) -> Result<(Vec<String>, BTreeMap<String, String>), String> {
        self.ensure_holder().await.map_err(|e| format!("a holder: {e}"))?;
        // A config that does not parse gives the default shell; `machine.list` tells why.
        let shell = self.settings().shell().map_err(|e| format!("a shell: {}", e.message))?;
        Ok((shell, crate::platform::program_env().await))
    }

    /// Asks the holder `instance` for a new shell in terminal `id`, in `folder` (`folder_of`) or
    /// else at home. Returns what `type_resume` needs, when its agent had a session to resume.
    fn start_shell(
        self: &Arc<Self>,
        st: &mut State,
        id: u32,
        instance: String,
        shell: &[String],
        base_env: BTreeMap<String, String>,
        folder: Option<String>,
    ) -> Option<Resume> {
        let shell_path = Path::new(shell.first().map_or("", String::as_str));
        let env = crate::api::child_env(base_env, st.reg.terminals[&id].restart_env.clone());
        let resume = resume_for(st, id, shell_path, Some(&env));
        let seen = st.output_seq.get(&id).copied().unwrap_or(0);
        let t = st.reg.terminals.get_mut(&id).expect("pending");
        // Its folder is gone: an agent must not carry on in another one.
        let resume = resume.filter(|_| folder.as_ref() == Some(t.last_cwd.as_ref().unwrap_or(&t.cwd)));
        // The run ends with its program, but stays saved until its line is typed: a stop before
        // then loses nothing, and a crash loop never resumes twice.
        let run = t.agent.take();
        if let Some((session, _, true)) = &resume {
            t.agent = run.clone().map(|run| AgentRun { id: Some(session.clone()), started_ms: UNTYPED, ..run });
        }
        let cwd = folder.unwrap_or_else(|| {
            env.get("HOME").or_else(|| env.get("USERPROFILE")).cloned().unwrap_or_else(|| "/".into())
        });
        let (env, scope) = crate::api::terminal_env(self, id, &cwd, env, t.parent.is_some());
        t.scope = Some(scope.clone());
        t.holder = Some(instance);
        t.argv = shell.to_vec();
        t.cwd = cwd.clone();
        t.template = None;
        t.reported = false;
        t.title.clear();
        t.full_screen = false;
        t.win32_input = false;
        t.printed = 0;
        t.screen = "exact".into();
        t.submit = None;
        t.stop = None;
        t.paste_gap_ms = None;
        let spawn = proto::Spawn { argv: t.argv.clone(), env, cwd, cols: t.cols, rows: t.rows };
        let mut screen = ghostty_vt::Terminal::new(t.cols, t.rows, self.history_bytes());
        screen.set_xtversion(&t.identity);
        st.screens.insert(id, screen);
        // Claim and queue the snapshot before sending: a slow holder never gets a second spawn.
        // If a crash leaves the spawn unrecorded, the next start kills it.
        self.save(st);
        if let Some(link) = st.link(id) {
            link.send(&proto::json_frame(proto::SPAWN, id, &spawn));
        }
        st.resumed.remove(&id);
        let (session, line, typed) = resume?;
        // Only a Claude that starts fresh gets a line without its session.
        let fresh = (!line.contains(&session)).then(|| session.clone());
        if typed {
            st.resumed.insert(id, (session, run));
        }
        Some(Resume { seen, scope: Some(scope), line, typed, fresh })
    }

    /// Ends the programs of `ids`, all at once, and keeps their records asleep. One that
    /// does not end in time keeps running; one still starting is left alone.
    pub(crate) async fn sleep(&self, ids: &[u32]) {
        let (mut mine, mut theirs) = (Vec::new(), Vec::new());
        {
            let mut st = self.lock();
            let State { reg, sleeping, resumed, waking, .. } = &mut *st;
            for &id in ids {
                waking.remove(&id);
                let Some(t) = reg.terminals.get(&id).filter(|t| t.is_live() && !t.asleep && !t.starting()) else {
                    continue;
                };
                if sleeping.contains_key(&id) {
                    theirs.push(id);
                    continue;
                }
                let cwd = t.foreground.as_ref().map(|f| f.cwd.clone()).or_else(|| t.last_cwd.clone());
                // One closed right after a wake still has the agent that was being resumed.
                let run = t.agent.clone().or_else(|| resumed.get(&id).and_then(|(_, run)| run.clone()));
                sleeping.insert(id, (run, cwd));
                mine.push(id);
            }
        }
        self.kill(&mine).await;
        {
            let mut st = self.lock();
            for id in &mine {
                st.sleeping.remove(id);
            }
        }
        self.changed.notify_waiters();
        // Another call is ending these: answer when it has.
        self.wait_for(Duration::from_secs(5), |st| !theirs.iter().any(|id| st.sleeping.contains_key(id))).await;
    }

    /// The end of a program ended by `sleep`: the record stays, with what a wake needs.
    pub(crate) fn put_to_sleep(&self, st: &mut State, id: u32, (agent, last_cwd): (Option<AgentRun>, Option<String>)) {
        let t = st.reg.terminals.get_mut(&id).expect("live id");
        t.asleep = true;
        t.keep = true;
        t.agent = agent;
        t.last_cwd = last_cwd;
        t.reason = Some("asleep".into());
        (t.holder, t.pid, t.scope, t.foreground) = (None, None, None, None);
        (t.restart_after_ms, t.restart_delay_ms, t.program_started_ms) = (0, 0, None);
        st.resumed.remove(&id);
        self.emit(st, "asleep", id, serde_json::json!({"asleep": true}));
        self.close_screen(st, id, &serde_json::json!({"reason": "asleep"}));
        self.save(st);
        self.changed.notify_waiters();
    }

    /// Gives the sleeping terminal `id` its shell, as `recover_kept` does a lost one.
    /// Nothing to do when it is awake.
    pub(crate) async fn wake(self: &Arc<Self>, id: u32) -> Result<(), RpcError> {
        // One wake at a time; a `send` that comes meanwhile is refused with `asleep`.
        let queue = self.lock().queues.entry(id).or_default().clone();
        let _turn = queue.lock().await;
        self.wait_for(Duration::from_secs(5), |st| !st.sleeping.contains_key(&id)).await;
        {
            let mut st = self.lock();
            if !is_asleep(&st, id)? {
                return Ok(());
            }
            st.waking.insert(id);
        }
        let (shell, base_env) =
            self.replacement_shell().await.map_err(|e| wake_failed(id, &format!("waiting for {e}")))?;
        let find = self.lock().reg.terminals.get(&id).map(folder_of);
        let folder = match find {
            Some(find) => crate::exec::look(find).await.flatten(),
            None => None,
        };
        let (run, typed, spawned) = {
            let mut st = self.lock();
            crate::api::not_stopping(&st)?;
            if !is_asleep(&st, id)? {
                return Ok(());
            }
            if !st.waking.remove(&id) {
                return Err(wake_failed(id, "it was put to sleep meanwhile"));
            }
            let t = &st.reg.terminals[&id];
            if t.holder.is_some() {
                return Err(wake_failed(id, "its shell is still starting"));
            }
            let run = t.agent.clone();
            let instance = st.current().ok_or_else(|| wake_failed(id, "the holder disconnected"))?.instance.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            st.pending.insert(id, tx);
            (run, self.start_shell(&mut st, id, instance, &shell, base_env, folder), rx)
        };
        let why = match tokio::time::timeout(Duration::from_secs(10), spawned).await {
            Ok(Ok(Ok(_))) => {
                if let Some(resume) = typed {
                    tokio::spawn(self.clone().type_resume(id, resume));
                }
                return Ok(());
            }
            Ok(Ok(Err(e))) => e,
            _ => "the holder did not answer".into(),
        };
        let mut st = self.lock();
        st.pending.remove(&id);
        st.resumed.remove(&id);
        if let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.asleep) {
            t.agent = run; // for the next try
            self.save(&st);
        }
        Err(wake_failed(id, &why))
    }

    /// Stops the idle agent in terminal `id` (ctrl+c twice) and types the line that resumes its
    /// session once the shell is back. Returns the agent and the session. Nothing is pressed
    /// unless the agent can be resumed; the line is worked out before the shell takes over.
    pub(crate) async fn restart_agent(&self, id: u32) -> Result<(String, String), crate::rpc::RpcError> {
        let _guard = RestartGuard::take(self, id)?;
        let (agent, session, line, seen, pid, scope) = self
            .type_in(id, Duration::ZERO, false, |st, t| {
                let (agent, session, line) = restart_plan(&st.reg, id)?;
                let ctrl_c = crate::keys::encode(st.screens.get(&id).expect("live terminal has a screen"), "ctrl+c")?;
                let seen = st.output_seq.get(&id).copied().unwrap_or(0);
                debug_assert!(t.is_live());
                let steps =
                    vec![Step::Write(ctrl_c.clone()), Step::Pause(Duration::from_millis(300)), Step::Write(ctrl_c)];
                Ok(((agent, session, line, seen, t.pid, t.scope.clone()), steps))
            })
            .await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        // The agent clearing means the shell is back, unless the shell itself went (the terminal
        // finished, or a kept one lost its program): then there is nothing to type into.
        loop {
            match self.lock().reg.terminals.get(&id) {
                Some(t) if t.is_live() && t.pid == pid => {
                    if t.agent.is_none() {
                        break;
                    }
                }
                _ => return Err(shell_ended(id)),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(crate::rpc::RpcError::new(
                    "agent_did_not_exit",
                    format!("{agent} did not stop in {}", crate::terminals::address(id)),
                    "it may be busy; stop it yourself, nothing was typed",
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.type_line(id, &Resume { seen, scope, line, typed: true, fresh: None }).await?;
        Ok((agent, session))
    }

    /// Types the resume line into the replacement shell of terminal `id`, or says in the
    /// terminal why it is not typed.
    async fn type_resume(self: Arc<Self>, id: u32, resume: Resume) {
        let why = if resume.typed {
            match self.type_line(id, &resume).await {
                Ok(()) => {
                    let mut st = self.lock();
                    let typed_into = |t: &&mut Terminal| {
                        t.scope == resume.scope && t.agent.as_ref().is_some_and(|a| a.started_ms == UNTYPED)
                    };
                    if let Some(t) = st.reg.terminals.get_mut(&id).filter(typed_into) {
                        t.agent = None;
                        self.save(&st);
                    }
                    return;
                }
                Err(e) if e.kind == "finished" => return,
                Err(e) => {
                    let _ = writeln!(io::stderr(), "core: resume line not typed: {}", e.message);
                    "The resume line could not be typed"
                }
            }
        } else {
            self.prompt_settled(id, resume.seen).await;
            "This shell cannot take the resume line"
        };
        self.notice(id, &resume.scope, &format!("{why}. To resume, type: {}", resume.line));
    }

    /// Shows `text` in terminal `id`, while its shell is still the one of `scope`.
    fn notice(&self, id: u32, scope: &Option<String>, text: &str) {
        let mut st = self.lock();
        if st.reg.terminals.get(&id).is_some_and(|t| t.is_live() && t.scope == *scope) {
            self.output(&mut st, id, format!("\r\n[{text}]\r\n").as_bytes());
        }
    }

    /// Waits until the prompt of terminal `id` has settled (it printed since `seen` and went
    /// quiet); 10 s at most: the terminal holds the input for the shell.
    async fn prompt_settled(&self, id: u32, seen: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ready = {
                let st = self.lock();
                if !st.reg.terminals.get(&id).is_some_and(|t| t.is_live()) {
                    break; // typing says it has finished
                }
                st.output_seq.get(&id).copied().unwrap_or(0) > seen
                    && st.last_output.get(&id).is_some_and(|at| at.elapsed() >= crate::input::OUTPUT_SETTLE)
            };
            if ready || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits for the prompt, then types `line` and Enter (`finished` if the terminal ended).
    /// The shell the line was worked out for must still be there.
    async fn type_line(&self, id: u32, resume: &Resume) -> Result<(), crate::rpc::RpcError> {
        let Resume { seen, scope, line, fresh, .. } = resume;
        self.prompt_settled(id, *seen).await;
        if let Some(session) = fresh {
            let text = format!(
                "Claude saved no conversation {session} here, so it starts fresh. \
                 If it is kept elsewhere: claude --resume {session}"
            );
            self.notice(id, scope, &text);
        }
        let bytes = format!("{line}\r").into_bytes();
        self.type_in(id, Duration::ZERO, false, |_, t| {
            if t.scope != *scope {
                return Err(shell_ended(id));
            }
            Ok(((), vec![Step::Write(bytes)]))
        })
        .await
    }
}

/// A line for one shell: its output count before, and its `scope`. Not `typed`: a shell that
/// cannot take it, so the person is told the command.
struct Resume {
    seen: u64,
    scope: Option<String>,
    line: String,
    typed: bool,
    /// The conversation a fresh start leaves behind, told before the line is typed.
    fresh: Option<String>,
}

/// The session terminal `id` resumes in `shell`, the line for it, and whether that can be typed.
/// `env`: what the shell is started with, when that is known.
fn resume_for(
    st: &State,
    id: u32,
    shell: &Path,
    env: Option<&BTreeMap<String, String>>,
) -> Option<(String, String, bool)> {
    let claimed = claimed_sessions(st, id, shell);
    let agent = st.reg.terminals.get(&id)?.agent.as_ref()?.agent.as_str();
    let unsaved = |session: &str| agent == "claude" && env.is_some_and(|env| never_saved(env, session));
    if let Some((session, line)) = resume_line(&st.reg, id, shell, &claimed) {
        // `--resume` of a conversation Claude never saved fails: it starts fresh.
        let line = if unsaved(&session) { line.replace(&format!(" '--resume' '{session}'"), "") } else { line };
        return Some((session, line, true));
    }
    // The same pick as for a shell that can take a line.
    let (session, _) = resume_line(&st.reg, id, Path::new("sh"), &claimed)?;
    if unsaved(&session) {
        return None;
    }
    let command = crate::sessions::resume_argv(agent, &session).ok()?.join(" ");
    Some((session, command, false))
}

/// The Claude store of a shell started with `env` is there and holds no conversation `id`.
fn never_saved(env: &BTreeMap<String, String>, id: &str) -> bool {
    let var = |name: &str| {
        if !cfg!(windows) {
            return env.get(name).cloned();
        }
        // Names in any case; Claude's home there is USERPROFILE, never HOME.
        let found = env.iter().find(|(key, _)| name != "HOME" && key.eq_ignore_ascii_case(name));
        found.map(|(_, value)| value.clone())
    };
    let projects = crate::sessions::Roots::new(var).claude.map(|root| root.join("projects"));
    let Some(Ok(folders)) = projects.map(std::fs::read_dir) else { return false };
    let file = format!("{id}.jsonl");
    !folders.flatten().any(|folder| folder.path().join(&file).is_file())
}

fn shell_ended(id: u32) -> crate::rpc::RpcError {
    let address = crate::terminals::address(id);
    crate::rpc::RpcError::new(
        "finished",
        format!("{address} ended while its agent was stopping"),
        format!("nothing was typed; see h0x-core read {address}"),
    )
}

/// Marks terminal `id` as restarting until dropped.
struct RestartGuard<'a>(&'a Core, u32);

impl<'a> RestartGuard<'a> {
    fn take(core: &'a Core, id: u32) -> Result<Self, crate::rpc::RpcError> {
        if core.lock().restarting.insert(id) {
            Ok(Self(core, id))
        } else {
            Err(crate::rpc::RpcError::new(
                "restarting",
                "A restart is already running in this terminal",
                "wait for it to finish",
            ))
        }
    }
}

impl Drop for RestartGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().restarting.remove(&self.1);
    }
}

/// Whether live terminal `id` sleeps.
fn is_asleep(st: &State, id: u32) -> Result<bool, RpcError> {
    let address = crate::terminals::address(id);
    match st.reg.terminals.get(&id) {
        Some(t) if t.is_live() => Ok(t.asleep),
        Some(_) => Err(RpcError::new("finished", format!("{address} has finished"), "nothing to wake")),
        None => Err(RpcError::new("not_found", format!("{address} was removed"), "see `h0x-core ls --all`")),
    }
}

/// Looks for the folder a new shell of `t` starts in: where its shell was last, else where it started.
fn folder_of(t: &Terminal) -> impl FnOnce() -> Option<String> + Send + 'static {
    let folders = [t.last_cwd.clone(), Some(t.cwd.clone())];
    || folders.into_iter().flatten().find(|f| Path::new(f).is_dir())
}

fn wake_failed(id: u32, why: &str) -> RpcError {
    let address = crate::terminals::address(id);
    RpcError::new("spawn_failed", format!("{address} did not wake: {why}"), "it stays asleep; try again")
}

/// Sessions another terminal runs or was just given: `id` never resumes one of them too.
fn claimed_sessions(st: &State, id: u32, shell: &Path) -> HashSet<String> {
    let other = |o: u32| o != id && st.reg.terminals.get(&o).is_some_and(|t| t.is_live() && !t.asleep);
    let given = st.resumed.iter().filter(|(o, _)| other(**o)).map(|(_, (session, _))| session.clone());
    let running = st.reg.terminals.values().filter(|t| t.holder.is_some() && other(t.id()));
    let run = running.filter_map(|t| session_line(&st.reg, t.id(), shell, &HashSet::new()));
    given.chain(run.map(|(session, _)| session)).collect()
}

/// `session_line` for a lost terminal, unless resume is off (`h0x.resume=off`).
fn resume_line(
    reg: &crate::terminals::Registry,
    id: u32,
    shell: &Path,
    claimed: &HashSet<String>,
) -> Option<(String, String)> {
    if reg.terminals.get(&id)?.labels.get("h0x.resume").is_some_and(|v| v == "off") {
        return None;
    }
    session_line(reg, id, shell, claimed)
}

/// The session a terminal's agent resumes and the line that types it into `shell`.
/// None if no agent was running, no session can be told, or the shell cannot take
/// a line. Never a session in `claimed`.
fn session_line(
    reg: &crate::terminals::Registry,
    id: u32,
    shell: &Path,
    claimed: &HashSet<String>,
) -> Option<(String, String)> {
    let t = reg.terminals.get(&id)?;
    let run = t.agent.as_ref()?;
    let labelled = |o: &Terminal| {
        let (agent, session) = o.labels.get("h0x.session")?.split_once(':')?;
        (agent == run.agent).then(|| session.to_string())
    };
    // Claude's hook keeps the label current across `/clear`; its arguments still name the first session.
    let session = labelled(t)
        .filter(|_| run.agent == "claude")
        .or_else(|| run.id.clone())
        .or_else(|| labelled(t))
        .or_else(|| {
            let held = |s: &str| {
                reg.terminals.values().filter(|o| o.id() != id).any(|o| {
                    o.agent.as_ref().is_some_and(|a| a.agent == run.agent && a.id.as_deref() == Some(s))
                        || labelled(o).as_deref() == Some(s)
                })
            };
            let cwd = t.last_cwd.as_deref().unwrap_or(&t.cwd);
            crate::sessions::newest_since(&run.agent, cwd, run.started_ms, &held)
        })
        .filter(|s| !claimed.contains(s))?;
    Some((session.clone(), crate::sessions::resume_line(run, &session, shell)?))
}

/// Whether `argv` is a shell given a command to run (`-c`, `-lc`, pwsh `-Command`): it
/// exits with that command, so there is no shell to type into afterwards.
pub(crate) fn runs_a_command(argv: &[String]) -> bool {
    let name = argv.first().map_or("", |a| a.rsplit(['/', '\\']).next().unwrap_or_default()).to_ascii_lowercase();
    let powershell = name.starts_with("pwsh") || name.starts_with("powershell");
    argv.iter().skip(1).map(|a| a.to_ascii_lowercase()).any(|a| {
        if powershell {
            a.len() >= 2 && "-command".starts_with(a.as_str())
        } else {
            a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| c.is_ascii_alphabetic()) && a.contains('c')
        }
    })
}

/// The shell left to type into once `argv` has done its command; None when it exits with it.
fn staying_shell(argv: &[String]) -> Option<&str> {
    let first = argv.first()?;
    if !runs_a_command(argv) {
        return Some(first);
    }
    let name = first.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
    if (name.starts_with("pwsh") || name.starts_with("powershell"))
        && argv.iter().any(|a| a.eq_ignore_ascii_case("-noexit"))
    {
        return Some(first);
    }
    // The app's wrapper around an agent: `"$@"; exec "$0" -li`, and in fish `exec $argv[1] -li`.
    let last = argv.get(2)?.rsplit("; ").next()?;
    (last.starts_with("exec \"$0\" -") || last.starts_with("exec $argv[1] -")).then(|| argv.get(3))?.map(String::as_str)
}

/// The agent, session and resume line for restarting the agent in terminal `id`: it must be
/// running, neither working nor blocked, with a session and a shell that can take the line.
fn restart_plan(reg: &crate::terminals::Registry, id: u32) -> Result<(String, String, String), crate::rpc::RpcError> {
    use crate::rpc::RpcError;
    let address = crate::terminals::address(id);
    let t = reg
        .terminals
        .get(&id)
        .ok_or_else(|| RpcError::new("not_found", format!("{address} was removed"), "see `h0x-core ls --all`"))?;
    let Some(run) = t.agent.as_ref().filter(|a| a.started_ms != UNTYPED) else {
        return Err(RpcError::new("no_agent", format!("No coding agent is running in {address}"), "nothing was typed"));
    };
    if let Some(word) =
        crate::input::state_word(t).map(|w| w.to_ascii_lowercase()).filter(|w| w == "working" || w == "blocked")
    {
        return Err(RpcError::new(
            "status_mismatch",
            format!("{address} is {word}, not idle"),
            "wait until the agent is idle; nothing was typed",
        ));
    }
    let (session, line) = staying_shell(&t.argv)
        .and_then(|shell| session_line(reg, id, Path::new(shell), &HashSet::new()))
        .ok_or_else(|| {
            RpcError::new(
                "cannot_resume",
                format!(
                    "{} can't be resumed here: no session was found, or this shell can't take a resume command",
                    run.agent
                ),
                "nothing was typed",
            )
        })?;
    Ok((run.agent.clone(), session, line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminals::{NewTerminal, Registry};

    #[test]
    fn retries_back_off_forever_and_reset_only_after_a_stable_program() {
        let mut reg = Registry::default();
        let id = reg.create(NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0).unwrap();
        let t = reg.terminals.get_mut(&id).unwrap();
        for delay in [1500, 3000, 6000, 12_000, 30_000, 60_000, 60_000] {
            t.schedule_restart(100_000);
            assert_eq!(t.restart_delay_ms, delay);
            assert_eq!(t.restart_after_ms, 100_000 + delay);
        }
        t.program_started_ms = Some(90_001);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 60_000, "a short-lived program does not reset retries");
        t.program_started_ms = Some(90_000);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 1500);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 3000);
        assert!(t.is_live());
    }

    fn running(reg: &mut Registry, keep: bool, holder: Option<&str>, pid: Option<u32>) -> u32 {
        let id = reg.create(NewTerminal { argv: vec!["sh".into()], keep, ..Default::default() }, 0).unwrap();
        respawned(reg, id, holder, pid, None);
        id
    }

    fn respawned(reg: &mut Registry, id: u32, holder: Option<&str>, pid: Option<u32>, started: Option<u64>) {
        let t = reg.terminals.get_mut(&id).unwrap();
        t.holder = holder.map(Into::into);
        t.pid = pid;
        t.program_started_ms = started;
    }

    /// Loses the terminal; its restart delay, and when it may restart.
    fn lose(reg: &mut Registry, id: u32, reason: &str, now: u64) -> (u64, u64) {
        reg.finish(id, None, None, reason, now);
        let t = &reg.terminals[&id];
        assert_eq!((t.is_live(), t.reason.as_deref()), (true, Some(reason)));
        assert_eq!((t.holder.as_deref(), t.pid, t.finished_ms), (None, None, None), "{reason}");
        (t.restart_delay_ms, t.restart_after_ms)
    }

    #[test]
    fn one_loss_reported_three_times_counts_once_and_keeps_the_last_reason() {
        let mut reg = Registry::default();
        let id = running(&mut reg, true, Some("h1"), Some(7));
        for (reason, now) in [("signaled", 100_000), ("server_stop", 100_500), ("stopped_by_restart", 200_000)] {
            assert_eq!(lose(&mut reg, id, reason, now), (1500, 101_500), "{reason}");
        }
    }

    #[test]
    fn a_loss_counts_with_only_a_holder_or_only_a_pid() {
        for (holder, pid) in [(Some("h1"), None), (None, Some(7))] {
            for reason in ["holder_lost", "stopped_by_restart", "server_stop", "host_shutdown", "signaled"] {
                let mut reg = Registry::default();
                let id = running(&mut reg, true, holder, pid);
                assert_eq!(lose(&mut reg, id, reason, 100_000), (1500, 101_500), "{reason}, {holder:?}, {pid:?}");
            }
        }
    }

    #[test]
    fn each_new_program_lost_counts_again_until_one_ran_ten_seconds() {
        let mut reg = Registry::default();
        let id = running(&mut reg, true, Some("h1"), Some(7));
        assert_eq!(lose(&mut reg, id, "holder_lost", 100_000), (1500, 101_500));
        respawned(&mut reg, id, Some("h2"), Some(8), Some(102_000));
        assert_eq!(lose(&mut reg, id, "holder_lost", 111_999), (3000, 114_999), "ran just under 10 s");
        assert_eq!(lose(&mut reg, id, "server_stop", 112_000), (3000, 114_999), "the same loss");
        respawned(&mut reg, id, Some("h3"), Some(9), Some(115_000));
        assert_eq!(lose(&mut reg, id, "holder_lost", 125_000), (1500, 126_500), "ran 10 s");
    }

    #[test]
    fn a_terminal_without_keep_finishes_and_schedules_nothing() {
        let mut reg = Registry::default();
        let id = running(&mut reg, false, Some("h1"), Some(7));
        reg.finish(id, None, None, "holder_lost", 100_000);
        let t = &reg.terminals[&id];
        assert_eq!((t.state.as_str(), t.reason.as_deref()), ("finished", Some("holder_lost")));
        assert_eq!((t.finished_ms, t.restart_delay_ms, t.restart_after_ms), (Some(100_000), 0, 0));
    }

    const UUID: &str = "123e4567-e89b-42d3-a456-426614174000";
    const OTHER: &str = "223e4567-e89b-42d3-a456-426614174000";

    fn lost(reg: &mut Registry, agent: &str, id: Option<&str>) -> u32 {
        let t = reg.create(NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0).unwrap();
        reg.terminals.get_mut(&t).unwrap().agent = Some(crate::terminals::AgentRun {
            agent: agent.into(),
            id: id.map(Into::into),
            flags: vec![],
            started_ms: 5,
        });
        t
    }

    fn line(reg: &Registry, id: u32, claimed: &[&str]) -> Option<(String, String)> {
        let claimed = claimed.iter().map(|s| s.to_string()).collect();
        resume_line(reg, id, Path::new("/bin/sh"), &claimed)
    }

    #[test]
    fn a_session_given_to_one_terminal_is_claimed_until_it_sleeps() {
        let mut st = State::default();
        let a = lost(&mut st.reg, "codex", Some(UUID));
        let b = lost(&mut st.reg, "codex", Some(UUID));
        st.resumed.insert(a, (UUID.into(), None));
        assert!(claimed_sessions(&st, b, Path::new("/bin/sh")).contains(UUID));
        assert!(claimed_sessions(&st, a, Path::new("/bin/sh")).is_empty(), "its own");
        st.reg.terminals.get_mut(&a).unwrap().asleep = true;
        assert!(claimed_sessions(&st, b, Path::new("/bin/sh")).is_empty());
    }

    #[test]
    fn restart_types_into_a_shell_that_stays_after_the_agent() {
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let stays = |words: &[&str]| staying_shell(&argv(words)).map(str::to_string);
        assert_eq!(stays(&["pwsh.exe", "-NoExit", "-Command", "& 'claude'"]).as_deref(), Some("pwsh.exe"));
        let wrapper = ["/bin/zsh", "-lic", "\"$@\"; exec \"$0\" -li", "/bin/zsh", "claude"];
        assert_eq!(stays(&wrapper).as_deref(), Some("/bin/zsh"));
        let fish = ["/usr/bin/fish", "-ic", "command $argv[2..]; exec $argv[1] -i", "/usr/bin/fish", "claude"];
        assert_eq!(stays(&fish).as_deref(), Some("/usr/bin/fish"));
        assert_eq!(stays(&["pwsh", "-Command", "claude"]), None);
        assert_eq!(stays(&["sh", "-c", "claude"]), None);
    }

    /// Windows has the shell itself in front once the agent it ran has ended.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_powershell_prompt_ends_the_agent_run() {
        let root = std::env::temp_dir().join(format!("h0x-core-prompt-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            state: root.join("state"),
            config: root.join("config.toml"),
            socket: root.join("run/core.sock"),
            holder_socket: root.join("run/core.holder.sock"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
        {
            let mut st = core.lock();
            let id = lost(&mut st.reg, "claude", Some(UUID));
            st.reg.terminals.get_mut(&id).unwrap().pid = Some(7);
            let argv = vec!["pwsh.exe".into(), "-NoExit".into(), "-Command".into(), "claude".into()];
            let shell = crate::foreground::Foreground { pid: 7, name: "pwsh.exe".into(), argv, cwd: "C:\\".into() };
            core.foreground_is(&mut st, id, Some(shell));
            assert!(st.reg.terminals[&id].agent.is_none());
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_sleeping_terminal_keeps_its_record_until_it_is_killed() {
        let root = std::env::temp_dir().join(format!("h0x-core-sleep-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            state: root.join("state"),
            config: root.join("config.toml"),
            socket: root.join("run/core.sock"),
            holder_socket: root.join("run/core.holder.sock"),
        };
        paths.create_dirs().unwrap();
        let info = crate::api::CoreInfo { id: "test".into(), name: "test".into() };
        let core = Core::start(paths, info).unwrap();
        let id = {
            let mut st = core.lock();
            let id = lost(&mut st.reg, "codex", Some(UUID));
            st.reg.terminals.get_mut(&id).unwrap().keep = false;
            id
        };
        let address = crate::terminals::address(id);
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let ask = |method: &'static str, params| crate::api::dispatch(&call, method, params);

        let named = serde_json::json!({"terminals": [address]});
        let both = tokio::join!(ask("terminal.sleep", serde_json::json!({})), ask("terminal.sleep", named));
        for r in [both.0, both.1] {
            assert_eq!(r.unwrap(), serde_json::json!({"slept": [address], "left": []}));
        }
        core.clone().recover_kept(true).await;
        {
            let st = core.lock();
            let t = &st.reg.terminals[&id];
            assert_eq!((t.is_live(), t.asleep, t.keep, t.holder.as_deref()), (true, true, true, None));
            assert_eq!(t.agent.as_ref().and_then(|a| a.id.as_deref()), Some(UUID));
        }
        let saved = std::fs::read_to_string(root.join("state/terminals.json")).unwrap();
        assert!(saved.contains(r#""asleep":true"#), "{saved}");
        let send = serde_json::json!({"terminal": address, "text": "hi"});
        assert_eq!(ask("terminal.send", send).await.unwrap_err().kind, "asleep");

        let r = ask("terminal.kill", serde_json::json!({"terminal": address})).await.unwrap();
        assert_eq!((r["state"].as_str(), r.get("asleep")), (Some("finished"), None), "{r}");
        let wake = ask("terminal.wake", serde_json::json!({"terminal": address})).await;
        assert_eq!(wake.unwrap_err().kind, "finished");
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The foreground is asked for twice a second, for as long as it sleeps.
    #[tokio::test]
    async fn asking_a_sleeping_terminal_for_its_foreground_leaves_nothing_behind() {
        let root = std::env::temp_dir().join(format!("h0x-core-front-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            state: root.join("state"),
            config: root.join("config.toml"),
            socket: root.join("run/core.sock"),
            holder_socket: root.join("run/core.holder.sock"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
        let id = lost(&mut core.lock().reg, "codex", Some(UUID));
        core.sleep(&[id]).await;
        for _ in 0..3 {
            assert_eq!(core.foreground(id).await, -1);
        }
        let kept = core.lock().foreground.get(&id).map_or(0, Vec::len);
        drop(core);
        let _ = std::fs::remove_dir_all(root);
        assert_eq!(kept, 0, "one more for every question");
    }

    #[test]
    fn auto_resume_types_the_table_resume_words_for_the_recorded_id() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        reg.terminals.get_mut(&id).unwrap().argv = vec!["secret-program".into(), "--token=x".into()];
        let (session, line) = line(&reg, id, &[]).unwrap();
        assert_eq!(session, UUID);
        assert_eq!(line, format!("'codex' 'resume' '{UUID}'"));
    }

    #[test]
    fn auto_resume_is_off_when_the_label_says_off_and_on_otherwise() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        let t = reg.terminals.get_mut(&id).unwrap();
        t.labels.insert("h0x.resume".into(), "off".into());
        assert!(line(&reg, id, &[]).is_none());
        let t = reg.terminals.get_mut(&id).unwrap();
        t.labels.insert("h0x.resume".into(), "on".into());
        assert!(line(&reg, id, &[]).is_some());
    }

    #[test]
    fn auto_resume_needs_a_running_agent_and_a_session() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        reg.terminals.get_mut(&id).unwrap().agent = None;
        assert!(line(&reg, id, &[]).is_none(), "the agent exited normally");
        // No id, no label and no store to find one in: a plain shell.
        let id = lost(&mut reg, "codex", None);
        assert!(line(&reg, id, &[]).is_none());
        let id = lost(&mut reg, "amp", Some(UUID));
        assert!(line(&reg, id, &[]).is_none(), "no resume row");
    }

    #[test]
    fn auto_resume_falls_back_to_the_claude_session_label_of_its_own_terminal() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "claude", None);
        reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.session".into(), format!("claude:{OTHER}"));
        assert_eq!(line(&reg, id, &[]).unwrap().1, format!("'claude' '--resume' '{OTHER}'"));
        reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.session".into(), "claude:--evil".into());
        assert!(line(&reg, id, &[]).is_none(), "an id of the wrong shape is never typed");
    }

    #[test]
    fn auto_resume_resumes_a_session_once() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        assert!(line(&reg, id, &[UUID]).is_none());
        assert!(line(&reg, id, &[OTHER]).is_some());
    }

    #[test]
    fn auto_resume_refuses_a_shell_it_cannot_quote_for() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        assert!(resume_line(&reg, id, Path::new(r"C:\Windows\System32\cmd.exe"), &HashSet::new()).is_none());
    }

    /// A lost terminal in a folder no agent store can hold, so only its own id or label can resume it.
    fn nowhere(reg: &mut Registry, agent: &str, id: Option<&str>) -> u32 {
        let t = lost(reg, agent, id);
        let dir = std::env::temp_dir().join(format!("h0x-core-no-sessions-{}", crate::platform::random_hex()));
        reg.terminals.get_mut(&t).unwrap().last_cwd = Some(dir.display().to_string());
        t
    }

    #[test]
    fn auto_resume_edge_only_the_exact_label_off_turns_it_off() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        for on in ["OFF", "Off", "", "on", "off ", " off", "no", "false", "0"] {
            reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.resume".into(), on.into());
            assert!(line(&reg, id, &[]).is_some(), "{on:?}");
        }
        reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.resume".into(), "off".into());
        assert!(line(&reg, id, &[]).is_none());
        reg.terminals.get_mut(&id).unwrap().labels.remove("h0x.resume");
        assert!(line(&reg, id, &[]).is_some(), "no label: on");
    }

    #[test]
    fn auto_resume_edge_a_session_label_counts_only_for_its_own_agent() {
        let mut reg = Registry::default();
        let id = nowhere(&mut reg, "claude", None);
        let label = |reg: &mut Registry, v: &str| {
            reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.session".into(), v.into());
        };
        for ignored in [
            format!("codex:{UUID}"),
            format!("Claude:{UUID}"),
            format!("claude :{UUID}"),
            format!(":{UUID}"),
            UUID.to_string(),
            "claude:".to_string(),
            "claude".to_string(),
            String::new(),
            format!("claude:{UUID} "),
            format!("claude:{UUID}\n"),
        ] {
            label(&mut reg, &ignored);
            assert!(line(&reg, id, &[]).is_none(), "{ignored:?}");
        }
        label(&mut reg, &format!("claude:{UUID}"));
        assert_eq!(line(&reg, id, &[]).unwrap().0, UUID);
        // Claude's label is newer than the id in its arguments (`/clear`).
        reg.terminals.get_mut(&id).unwrap().agent.as_mut().unwrap().id = Some(OTHER.into());
        assert_eq!(line(&reg, id, &[]).unwrap().0, UUID);
        // For other agents the recorded id wins over the label.
        let codex = nowhere(&mut reg, "codex", Some(OTHER));
        reg.terminals.get_mut(&codex).unwrap().labels.insert("h0x.session".into(), format!("codex:{UUID}"));
        assert_eq!(line(&reg, codex, &[]).unwrap().0, OTHER);
        // Another terminal's label is never this terminal's session.
        let mut reg = Registry::default();
        let mine = nowhere(&mut reg, "claude", None);
        let other = nowhere(&mut reg, "claude", None);
        reg.terminals.get_mut(&other).unwrap().labels.insert("h0x.session".into(), format!("claude:{UUID}"));
        assert!(line(&reg, mine, &[]).is_none());
    }

    #[test]
    fn auto_resume_edge_two_terminals_with_one_session_resume_it_once() {
        let mut reg = Registry::default();
        let a = nowhere(&mut reg, "codex", Some(UUID));
        let b = nowhere(&mut reg, "claude", None);
        reg.terminals.get_mut(&b).unwrap().labels.insert("h0x.session".into(), format!("claude:{UUID}"));
        let c = nowhere(&mut reg, "codex", Some(UUID));
        // As one recovery pass does: each resumed session is claimed before the next terminal.
        let mut claimed = HashSet::new();
        let mut resumed = Vec::new();
        for id in [a, b, c] {
            if let Some((session, _)) = resume_line(&reg, id, Path::new("/bin/bash"), &claimed) {
                assert!(claimed.insert(session.clone()), "{session} twice");
                resumed.push(id);
            }
        }
        assert_eq!(resumed, vec![a], "the same id, whichever agent or source named it, resumes once");
    }

    #[test]
    fn auto_resume_edge_never_types_the_programs_argv_prompt_or_env() {
        let evil = ["$(touch /tmp/pwned)", "`id`", "a'b\"c", "line\nnext", "; rm -rf ~", "--settings=/x.json"];
        let mut argv = vec!["codex".to_string(), "resume".into(), UUID.into()];
        argv.extend(evil.iter().map(|s| s.to_string()));
        let run = crate::sessions::detect(&argv, 9).unwrap();
        let mut reg = Registry::default();
        let id = nowhere(&mut reg, "codex", None);
        let t = reg.terminals.get_mut(&id).unwrap();
        t.agent = Some(run);
        t.argv = argv.clone();
        t.restart_env.insert("SECRET_TOKEN".into(), "hunter2".into());
        for (shell, want) in [
            ("/bin/sh", format!("'codex' 'resume' '{UUID}'")),
            ("/usr/bin/zsh", format!("'codex' 'resume' '{UUID}'")),
            ("/usr/local/bin/fish", format!("'codex' 'resume' '{UUID}'")),
            (
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                format!("& {{ $PSNativeCommandArgumentPassing = 'Legacy'; & 'codex' 'resume' '{UUID}' }}"),
            ),
        ] {
            let (session, typed) = resume_line(&reg, id, Path::new(shell), &HashSet::new()).unwrap();
            assert_eq!(session, UUID);
            assert_eq!(typed, want, "{shell}");
            for word in evil.iter().chain(&["hunter2", "SECRET_TOKEN", "pwned", "settings"]) {
                assert!(!typed.contains(word), "{shell}: {word:?} in {typed:?}");
            }
        }
    }

    #[test]
    fn auto_resume_edge_shells_that_cannot_take_a_line_get_none() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        for shell in ["", "/", "cmd.exe", "CMD.EXE", r"C:\WINDOWS\system32\CMD.EXE", "/usr/bin/nu", "/bin/csh", "xonsh"]
        {
            assert!(resume_line(&reg, id, Path::new(shell), &HashSet::new()).is_none(), "{shell:?}");
        }
        for shell in ["/bin/BASH", "dash", r"C:\Program Files\Git\bin\bash.exe", "powershell.exe", "/opt/fish"] {
            assert!(resume_line(&reg, id, Path::new(shell), &HashSet::new()).is_some(), "{shell:?}");
        }
    }

    #[test]
    fn auto_resume_edge_kept_flags_go_before_the_resume_words_and_bad_ones_refuse() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        let flags = |reg: &mut Registry, f: &[&str]| {
            reg.terminals.get_mut(&id).unwrap().agent.as_mut().unwrap().flags =
                f.iter().map(|s| s.to_string()).collect();
        };
        flags(&mut reg, &["--model", "o'3 $(x)"]);
        assert_eq!(line(&reg, id, &[]).unwrap().1, format!(r"'codex' '--model' 'o'\''3 $(x)' 'resume' '{UUID}'"));
        // A control character would end the line early: nothing is typed.
        flags(&mut reg, &["--model", "a\rb"]);
        assert!(line(&reg, id, &[]).is_none());
        flags(&mut reg, &["--model", "a\nb"]);
        assert!(line(&reg, id, &[]).is_none());
    }

    #[test]
    fn auto_resume_edge_a_malformed_or_unknown_recorded_run_is_no_line() {
        let mut reg = Registry::default();
        for (agent, id) in [
            ("codex", "123e4567-e89b-42d3-a456-42661417400"),
            ("codex", "--last"),
            ("codex", ""),
            ("devin", "-x"),
            ("devin", "a b"),
            ("opencode", "abc"),
        ] {
            let t = nowhere(&mut reg, agent, Some(id));
            assert!(line(&reg, t, &[]).is_none(), "{agent} {id:?}");
        }
        for agent in ["", "unknown", "cursor-agent", "Codex"] {
            let t = nowhere(&mut reg, agent, Some(UUID));
            assert!(line(&reg, t, &[]).is_none(), "{agent:?}");
        }
        assert!(line(&reg, 9999, &[]).is_none(), "no such terminal");
    }

    /// The closed-store agents: no store is read, so only a hook-reported or explicit id resumes them.
    fn closed() -> [(&'static str, &'static str, [&'static str; 2]); 5] {
        let cursor = if cfg!(windows) { "cursor-agent.cmd" } else { "cursor-agent" };
        [
            ("cursor", cursor, ["--resume", "id_1"]),
            ("droid", "droid", ["--resume", "id_1"]),
            ("devin", "devin", ["--resume", "id_1"]),
            ("agy", "agy", ["--conversation", "id_1"]),
            ("grok", "grok", ["--resume", "id_1"]),
        ]
    }

    #[test]
    fn closed_store_agents_resume_from_the_hook_reported_id_of_their_own_terminal() {
        for (agent, command, words) in closed() {
            let mut reg = Registry::default();
            let id = nowhere(&mut reg, agent, None);
            assert!(line(&reg, id, &[]).is_none(), "{agent}: no id, no store: a plain shell");
            let labels = &mut reg.terminals.get_mut(&id).unwrap().labels;
            labels.insert("h0x.session".into(), format!("{agent}:id_1"));
            let want = format!("'{command}' '{}' '{}'", words[0], words[1]);
            assert_eq!(line(&reg, id, &[]).unwrap(), ("id_1".to_string(), want), "{agent}");
            // Another agent's label, or an id of the wrong shape, resumes nothing.
            let labels = &mut reg.terminals.get_mut(&id).unwrap().labels;
            labels.insert("h0x.session".into(), "claude:id_1".into());
            assert!(line(&reg, id, &[]).is_none(), "{agent}: another agent's label");
            reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.session".into(), format!("{agent}:--evil"));
            assert!(line(&reg, id, &[]).is_none(), "{agent}: an id of the wrong shape");
        }
    }

    #[test]
    fn closed_store_agents_prefer_an_explicit_resume_id_in_the_launch_over_the_label() {
        for (agent, command, words) in closed() {
            let mut reg = Registry::default();
            let program = if agent == "cursor" { "cursor-agent" } else { agent };
            let argv = [program, words[0], "explicit_2", "a prompt"].map(String::from);
            let run = crate::sessions::detect(&argv, 5).unwrap();
            assert_eq!(run.id.as_deref(), Some("explicit_2"), "{agent}");
            let id = nowhere(&mut reg, agent, None);
            let t = reg.terminals.get_mut(&id).unwrap();
            t.agent = Some(run);
            t.labels.insert("h0x.session".into(), format!("{agent}:id_1"));
            let (session, typed) = line(&reg, id, &[]).unwrap();
            assert_eq!(session, "explicit_2", "{agent}");
            assert_eq!(typed, format!("'{command}' '{}' 'explicit_2'", words[0]), "{agent}");
        }
    }

    fn plan(reg: &Registry, id: u32) -> Result<(String, String, String), crate::rpc::RpcError> {
        restart_plan(reg, id)
    }

    fn status(reg: &mut Registry, id: u32, state: &str) {
        reg.terminals.get_mut(&id).unwrap().status = Some(crate::status::Status {
            state: state.into(),
            kind: None,
            progress: None,
            app: String::new(),
            title: String::new(),
            msg: String::new(),
        });
    }

    #[test]
    fn restart_plan_names_the_agent_the_session_and_the_quoted_line_for_the_terminals_shell() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        for (shell, want) in [
            ("/bin/bash", format!("'codex' 'resume' '{UUID}'")),
            (
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                format!("& {{ $PSNativeCommandArgumentPassing = 'Legacy'; & 'codex' 'resume' '{UUID}' }}"),
            ),
        ] {
            reg.terminals.get_mut(&id).unwrap().argv = vec![shell.into(), "-NoLogo".into()];
            status(&mut reg, id, "idle");
            let (agent, session, line) = plan(&reg, id).unwrap();
            assert_eq!((agent.as_str(), session.as_str()), ("codex", UUID), "{shell}");
            assert_eq!(line, want, "{shell}");
        }
    }

    #[test]
    fn restart_plan_works_for_a_program_that_never_reported_status() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        assert!(reg.terminals[&id].status.is_none());
        assert!(plan(&reg, id).is_ok());
    }

    #[test]
    fn restart_plan_refuses_with_a_code_and_a_hint_that_nothing_was_typed() {
        let mut reg = Registry::default();
        let err = |reg: &Registry, id| plan(reg, id).unwrap_err();
        assert_eq!(err(&reg, 99).kind, "not_found");
        let plain = reg.create(NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0).unwrap();
        assert_eq!(err(&reg, plain).kind, "no_agent");
        let id = lost(&mut reg, "codex", Some(UUID));
        for state in ["working", "blocked"] {
            status(&mut reg, id, state);
            let e = err(&reg, id);
            assert_eq!(e.kind, "status_mismatch", "{state}");
            assert!(e.message.contains(state), "{}", e.message);
        }
        status(&mut reg, id, "idle");
        for shell in ["cmd.exe", r"C:\WINDOWS\system32\CMD.EXE", "/usr/bin/nu", ""] {
            reg.terminals.get_mut(&id).unwrap().argv = vec![shell.into()];
            let e = err(&reg, id);
            assert_eq!(e.kind, "cannot_resume", "{shell:?}");
            assert!(e.message.contains("can't be resumed"), "{}", e.message);
        }
        reg.terminals.get_mut(&id).unwrap().argv.clear();
        assert_eq!(err(&reg, id).kind, "cannot_resume", "no argv: no shell");
    }

    #[test]
    fn restart_plan_has_no_session_to_resume_without_an_id_a_label_or_a_store() {
        let mut reg = Registry::default();
        let id = nowhere(&mut reg, "claude", None);
        assert_eq!(plan(&reg, id).unwrap_err().kind, "cannot_resume");
    }

    #[test]
    fn restart_plan_refuses_a_session_id_of_an_odd_shape() {
        let mut reg = Registry::default();
        for odd in ["--evil", "a b", "'; rm -rf ~", ""] {
            let id = lost(&mut reg, "claude", Some(odd));
            reg.terminals.get_mut(&id).unwrap().last_cwd = Some(
                std::env::temp_dir().join(format!("h0x-none-{}", crate::platform::random_hex())).display().to_string(),
            );
            assert_eq!(plan(&reg, id).unwrap_err().kind, "cannot_resume", "{odd:?}");
        }
    }

    #[test]
    fn restart_plan_resumes_the_session_a_label_names_and_quotes_a_cwd_with_spaces() {
        let mut reg = Registry::default();
        let id = nowhere(&mut reg, "claude", None);
        let t = reg.terminals.get_mut(&id).unwrap();
        t.labels.insert("h0x.session".into(), format!("claude:{UUID}"));
        t.cwd = r"C:\Users\Some One\My Project".into();
        t.argv = vec![r"C:\Program Files\Git\bin\bash.exe".into()];
        let (agent, session, line) = plan(&reg, id).unwrap();
        assert_eq!((agent.as_str(), session.as_str()), ("claude", UUID));
        assert!(line.contains(UUID) && !line.contains("Some One"), "{line}");
    }

    #[test]
    fn restart_plan_edge_an_explicit_restart_ignores_the_auto_resume_off_label() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.resume".into(), "off".into());
        status(&mut reg, id, "idle");
        // `h0x.resume=off` only turns off the automatic resume after a loss.
        assert!(line(&reg, id, &[]).is_none(), "auto resume stays off");
        let (agent, session, typed) = plan(&reg, id).expect("the person asked for this restart");
        assert_eq!((agent.as_str(), session.as_str()), ("codex", UUID));
        assert_eq!(typed, format!("'codex' 'resume' '{UUID}'"));
    }

    #[test]
    fn restart_plan_edge_a_session_label_names_only_its_own_agents_session() {
        let mut reg = Registry::default();
        for (running, label) in [("claude", format!("codex:{UUID}")), ("codex", format!("claude:{UUID}"))] {
            let id = nowhere(&mut reg, running, None);
            reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.session".into(), label.clone());
            assert_eq!(plan(&reg, id).unwrap_err().kind, "cannot_resume", "{running} with {label}");
        }
        let id = nowhere(&mut reg, "codex", None);
        reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.session".into(), format!("codex:{OTHER}"));
        let (agent, session, typed) = plan(&reg, id).unwrap();
        assert_eq!((agent.as_str(), session.as_str()), ("codex", OTHER));
        assert_eq!(typed, format!("'codex' 'resume' '{OTHER}'"));
    }

    #[test]
    fn restart_plan_edge_an_empty_or_mangled_labelled_id_is_refused_and_never_echoed() {
        let mut reg = Registry::default();
        for (agent, id) in [
            ("claude", String::new()),
            ("claude", format!("{UUID}\n")),
            ("claude", format!("{UUID}\r")),
            ("claude", format!("{UUID};rm -rf ~")),
            ("claude", "$(touch pwned)".to_string()),
            ("claude", "`touch pwned`".to_string()),
            ("claude", format!("{UUID} --dangerously-skip-permissions")),
            ("claude", "--dangerously-skip-permissions".to_string()),
            ("claude", "../../etc/passwd".to_string()),
            ("claude", r"C:\Users\a b\.claude\x.jsonl".to_string()),
            ("claude", UUID.to_uppercase().replace('E', "G")),
            ("opencode", "ses_".to_string()),
            ("opencode", "ses_a b".to_string()),
            ("opencode", "ses_a;b".to_string()),
            ("opencode", "abc".to_string()),
            ("codex", "ses_abc".to_string()),
        ] {
            let t = nowhere(&mut reg, agent, None);
            reg.terminals.get_mut(&t).unwrap().labels.insert("h0x.session".into(), format!("{agent}:{id}"));
            let e = plan(&reg, t).unwrap_err();
            assert_eq!(e.kind, "cannot_resume", "{agent} {id:?}");
            assert!(id.is_empty() || !e.message.contains(&id), "{id:?} echoed in {}", e.message);
        }
    }

    #[test]
    fn restart_plan_edge_codex_and_opencode_rows_type_their_own_resume_words() {
        let mut reg = Registry::default();
        let id = nowhere(&mut reg, "opencode", Some("ses_abc123XYZ"));
        let (agent, session, typed) = plan(&reg, id).unwrap();
        assert_eq!((agent.as_str(), session.as_str()), ("opencode", "ses_abc123XYZ"));
        assert_eq!(typed, "'opencode' '--session' 'ses_abc123XYZ'");
        let id = nowhere(&mut reg, "codex", None);
        reg.terminals.get_mut(&id).unwrap().labels.insert("h0x.session".into(), format!("codex:{UUID}"));
        assert_eq!(plan(&reg, id).unwrap().2, format!("'codex' 'resume' '{UUID}'"));
        // A row with no resume command refuses.
        let id = nowhere(&mut reg, "amp", Some(UUID));
        assert_eq!(plan(&reg, id).unwrap_err().kind, "cannot_resume");
    }

    #[test]
    fn restart_plan_edge_never_types_the_cwd_even_with_a_quote_and_spaces() {
        let mut reg = Registry::default();
        let id = nowhere(&mut reg, "claude", None);
        let t = reg.terminals.get_mut(&id).unwrap();
        t.labels.insert("h0x.session".into(), format!("claude:{UUID}"));
        t.cwd = r"C:\Users\a b\it's".into();
        t.last_cwd = Some(r"C:\Users\a b\it's".into());
        for (shell, want) in [
            (r"C:\Program Files\Git\bin\bash.exe", format!("'claude' '--resume' '{UUID}'")),
            ("/usr/local/bin/fish", format!("'claude' '--resume' '{UUID}'")),
            (
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                format!("& {{ $PSNativeCommandArgumentPassing = 'Legacy'; & 'claude' '--resume' '{UUID}' }}"),
            ),
        ] {
            reg.terminals.get_mut(&id).unwrap().argv = vec![shell.into()];
            let typed = plan(&reg, id).unwrap().2;
            assert_eq!(typed, want, "{shell}");
            assert!(!typed.contains("it's") && !typed.contains("a b"), "{typed}");
        }
    }

    #[test]
    fn restart_plan_edge_quotes_kept_flags_once_for_zsh_fish_powershell_and_pwsh() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        reg.terminals.get_mut(&id).unwrap().agent.as_mut().unwrap().flags =
            vec!["--model".into(), r"o'3\x".into(), "--dangerously-bypass-approvals-and-sandbox".into()];
        let ps = format!(
            "& {{ $PSNativeCommandArgumentPassing = 'Legacy'; & 'codex' '--model' 'o''3\\x' \
             '--dangerously-bypass-approvals-and-sandbox' 'resume' '{UUID}' }}"
        );
        for (shell, want) in [
            (
                "/usr/bin/zsh",
                format!(r"'codex' '--model' 'o'\''3\x' '--dangerously-bypass-approvals-and-sandbox' 'resume' '{UUID}'"),
            ),
            (
                "/usr/local/bin/fish",
                format!(r"'codex' '--model' 'o\'3\\x' '--dangerously-bypass-approvals-and-sandbox' 'resume' '{UUID}'"),
            ),
            (r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe", ps.clone()),
            (r"C:\Program Files\PowerShell\7\PWSH.EXE", ps),
        ] {
            reg.terminals.get_mut(&id).unwrap().argv = vec![shell.into(), "-NoLogo".into()];
            let typed = plan(&reg, id).unwrap().2;
            assert_eq!(typed, want, "{shell}");
            assert_eq!(typed.matches("'--model'").count(), 1, "{typed}");
            assert_eq!(typed.matches("dangerously").count(), 1, "{typed}");
        }
    }

    #[test]
    fn restart_plan_edge_a_detected_launch_resumes_without_its_prompt_or_launch_flags() {
        let argv = ["claude", "--model", "x", "--dangerously-skip-permissions", "--session-id", UUID, "secret prompt"]
            .map(String::from);
        let run = crate::sessions::detect(&argv, 5).unwrap();
        let mut reg = Registry::default();
        let id = nowhere(&mut reg, "claude", None);
        reg.terminals.get_mut(&id).unwrap().agent = Some(run);
        let (agent, session, typed) = plan(&reg, id).unwrap();
        assert_eq!((agent.as_str(), session.as_str()), ("claude", UUID));
        assert_eq!(typed, format!("'claude' '--resume' '{UUID}'"));
    }

    #[test]
    fn restart_plan_edge_any_status_but_working_or_blocked_may_restart() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        for state in ["idle", "done", "error"] {
            status(&mut reg, id, state);
            assert!(plan(&reg, id).is_ok(), "{state}");
        }
        status(&mut reg, id, "working");
        assert_eq!(plan(&reg, id).unwrap_err().kind, "status_mismatch");
        reg.terminals.get_mut(&id).unwrap().status = None;
        assert!(plan(&reg, id).is_ok(), "no status at all");
    }

    #[test]
    fn restart_plan_edge_the_agent_or_an_unknown_program_as_argv0_cannot_take_a_line() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "codex", Some(UUID));
        status(&mut reg, id, "idle");
        for program in [
            "codex",
            "claude",
            "/usr/local/bin/codex",
            r"C:\Users\a b\AppData\Roaming\npm\codex.cmd",
            "node",
            "python3",
            "cmd",
            r"C:\Program Files\nu\bin\nu.exe",
            "sh-wrapper",
        ] {
            reg.terminals.get_mut(&id).unwrap().argv = vec![program.into(), "resume".into(), UUID.into()];
            assert_eq!(plan(&reg, id).unwrap_err().kind, "cannot_resume", "{program}");
        }
        for shell in [r"C:\Program Files\Git\usr\bin\zsh.exe", r"C:\msys64\usr\bin\DASH.EXE", "/bin/sh"] {
            reg.terminals.get_mut(&id).unwrap().argv = vec![shell.into()];
            assert!(plan(&reg, id).is_ok(), "{shell}");
        }
    }

    #[test]
    fn restart_plan_refuses_a_wrapper_shell_that_exits_with_its_command() {
        let mut reg = Registry::default();
        let id = lost(&mut reg, "claude", Some(UUID));
        for argv in [
            vec!["sh", "-c", "claude"],
            vec!["bash", "-lc", "claude"],
            vec!["pwsh", "-Command", "claude"],
            vec!["powershell.exe", "-c", "claude"],
        ] {
            reg.terminals.get_mut(&id).unwrap().argv = argv.iter().map(|s| s.to_string()).collect();
            assert_eq!(plan(&reg, id).unwrap_err().kind, "cannot_resume", "{argv:?}");
        }
        for argv in [vec!["bash", "-l"], vec!["pwsh", "-NoLogo", "-ExecutionPolicy", "Bypass"], vec!["zsh", "--login"]]
        {
            reg.terminals.get_mut(&id).unwrap().argv = argv.iter().map(|s| s.to_string()).collect();
            assert!(plan(&reg, id).is_ok(), "{argv:?}");
        }
    }

    /// `/new` in Codex: its arguments still name the first session.
    #[tokio::test]
    async fn a_session_reported_after_the_agent_started_is_newer_than_its_arguments() {
        const OLD: &str = "323e4567-e89b-42d3-a456-426614174000";
        let root = std::env::temp_dir().join(format!("h0x-core-newer-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            state: root.join("state"),
            config: root.join("config.toml"),
            socket: root.join("run/core.sock"),
            holder_socket: root.join("run/core.holder.sock"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
        let id = {
            let new = NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() };
            core.lock().reg.create(new, 0).unwrap()
        };
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let reports = |session: &str| {
            let labels = serde_json::json!({"h0x.session": format!("codex:{session}")});
            let params = serde_json::json!({"terminal": crate::terminals::address(id), "labels": labels});
            crate::api::dispatch(&call, "terminal.label", params)
        };
        let is_in_front = || {
            let argv = ["codex", "resume", UUID].map(String::from).to_vec();
            let codex = crate::foreground::Foreground { pid: 20, name: "codex".into(), argv, cwd: "/".into() };
            core.foreground_is(&mut core.lock(), id, Some(codex));
        };
        let resumes = || line(&core.lock().reg, id, &[]).unwrap().0;
        reports(OLD).await.unwrap();
        is_in_front();
        assert_eq!(resumes(), UUID, "the label is from an earlier run");
        reports(OTHER).await.unwrap();
        is_in_front(); // seen again twice a second
        let after = resumes();
        drop(core);
        let _ = std::fs::remove_dir_all(root);
        assert_eq!(after, OTHER, "the conversation the person left comes back");
    }
}
