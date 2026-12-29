//! Waiting: on one terminal, or on children here and on other machines.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The given seconds, else config `wait_timeout`, else 180.
pub(super) fn wait_timeout(core: &Core, given: Option<f64>) -> Result<Duration, RpcError> {
    if let Some(given) = seconds(given)? {
        return Ok(given);
    }
    let set = crate::config::load(&core.paths.config)?.wait_timeout.and_then(crate::config::span);
    Ok(set.unwrap_or(Duration::from_secs(180)))
}

pub(super) async fn terminal_wait(core: Ctx<'_>, p: WaitParams) -> Result<WaitResult, RpcError> {
    let timeout = wait_timeout(core, p.timeout)?;
    if let Some(mode) = p.children {
        let result = wait_children_everywhere(core, &p, &word(&mode), timeout).await;
        core.flush_observed().await?;
        return result;
    }
    let terminal = p.terminal.as_deref().ok_or_else(|| RpcError::invalid_params("give a terminal, or children"))?;
    let id = resolve(core, terminal)?;
    let bare = p.output.is_none();
    // The turn the caller's last send started: kept through timeouts (a retry
    // still waits for it), dropped once a wait ends unless a newer send replaced it.
    let key = p.caller.clone().filter(|_| bare).map(|c| (c, id));
    let after_turn = key.as_ref().and_then(|k| core.lock().last_send.get(k).copied());
    let spec = WaitSpec { output: p.output, timeout, after_turn };
    let r = watched(core, p.caller.clone(), id, spec).await?;
    if r.ended
        && let Some(k) = key
    {
        let mut st = core.lock();
        if st.last_send.get(&k).copied() == after_turn {
            st.last_send.remove(&k);
        }
    }
    core.flush_observed().await?;
    Ok(r)
}

/// A wait in progress: while it runs, a parent that waits needs no note about
/// the terminal, and a finished `--rm` terminal stays until the last one ends
/// (longer if its live parent has not been told: `State::done_rm`).
/// Never drop it while holding the state lock.
pub(super) struct Watching {
    core: Arc<Core>,
    key: (String, u32),
}

impl Watching {
    pub(super) fn new(core: &Arc<Core>, st: &mut crate::runtime::State, caller: Option<&str>, id: u32) -> Self {
        let key = (caller.unwrap_or_default().to_string(), id);
        *st.waiting.entry(key.clone()).or_default() += 1;
        Watching { core: core.clone(), key }
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        let mut st = self.core.lock();
        if let Some(n) = st.waiting.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                st.waiting.remove(&self.key);
            }
        }
        if st.done_rm(self.key.1) {
            self.core.remove(&mut st, self.key.1);
        }
    }
}

/// A wait the caller is watching: it needs no note meanwhile, and what it
/// returns is seen before that ends (an exit it reports never becomes a note).
/// Given up on by its caller, it ends at once and marks nothing as seen.
pub(super) async fn watched(
    core: &Arc<Core>,
    caller: Option<String>,
    id: u32,
    spec: WaitSpec,
) -> Result<WaitResult, RpcError> {
    let guard = Watching::new(core, &mut core.lock(), caller.as_deref(), id);
    let waiter = caller.as_deref().and_then(crate::terminals::parse_id);
    let result = tokio::select! {
        result = core.wait(id, spec, waiter) => result,
        e = crate::server::send_cancelled() => return Err(e),
    };
    crate::server::check_cancelled()?;
    core.saw(caller.as_deref(), id);
    drop(guard);
    Ok(result)
}

/// A child as it is now, for `--children` replies.
pub(super) fn as_is(t: &Terminal, ended: bool) -> WaitResult {
    let reason = match (ended, t.is_live() && !t.program_lost()) {
        (false, _) => "running",
        (true, true) => "status",
        (true, false) => "exit",
    };
    WaitResult {
        terminal: t.address.clone(),
        ended,
        reason: reason.into(),
        status: t.status.as_ref().map(|s| s.state.clone()),
        turn: t.turn,
        exit_code: t.exit_code,
        signal: t.signal,
        children: Vec::new(),
        from: None,
    }
}

/// Resolve whose children: a local terminal or a parent on a peer.
pub(super) fn children_of(core: &Core, p: &WaitParams) -> Result<(Option<u32>, String), RpcError> {
    match (&p.terminal, &p.caller) {
        (Some(t), _) => match crate::remote::peer_address(core, t) {
            Some(afar) => Ok((None, afar)),
            None => resolve(core, t).map(|id| (Some(id), crate::terminals::address(id))),
        },
        (None, Some(caller)) => {
            crate::terminals::parse_id(caller).map(|id| (Some(id), crate::terminals::address(id))).ok_or_else(|| {
                RpcError::new("needs_target", "whose children?", "run it inside a terminal, or name the parent")
            })
        }
        (None, None) => Err(RpcError::new("needs_target", "whose children?", "name the parent")),
    }
}

/// Children here and on every machine the parent started work on, waited on
/// together: `any` ends with the first news anywhere, `all` once none is
/// working anywhere. A machine that can't be reached is left out, but `any`
/// then waits on for news or a message rather than say that nothing is working.
pub(super) async fn wait_children_everywhere(
    core: &Arc<Core>,
    p: &WaitParams,
    mode: &str,
    timeout: Duration,
) -> Result<WaitResult, RpcError> {
    let (parent, _) = children_of(core, p)?;
    let afar: Vec<crate::machines::Machine> = {
        let st = core.lock();
        let ids = parent.and_then(|id| st.reg.terminals.get(&id)).map(|t| t.afar.clone()).unwrap_or_default();
        st.machines.iter().filter(|m| ids.contains(&m.id)).cloned().collect()
    };
    let Some(parent) = parent.filter(|_| !afar.is_empty()) else {
        return wait_children(core, p, mode, timeout, &AtomicUsize::new(0)).await;
    };
    let mut sides = tokio::task::JoinSet::new();
    let unheard = Arc::new(AtomicUsize::new(afar.len()));
    for machine in afar {
        let params = json!({
            "terminal": format!("{}/{}", core.info.id, crate::terminals::address(parent)),
            "children": mode,
            "timeout": timeout.as_secs_f64(),
            "caller": p.caller.as_ref().map(|c| format!("{}/{c}", core.info.id)),
        });
        let (c, u) = (core.clone(), unheard.clone());
        sides.spawn(async move {
            let r = crate::remote::forward(&c, &machine, "terminal.wait", params).await?;
            let r = serde_json::from_value::<WaitResult>(r).map_err(|e| RpcError::internal(e.to_string()))?;
            u.fetch_sub(1, Ordering::SeqCst);
            c.changed.notify_waiters(); // this side may end now
            Ok::<_, RpcError>(r)
        });
    }
    // In this task, not spawned: it sees that the caller gave the wait up.
    let here = wait_children(core, p, mode, timeout, &unheard);
    tokio::pin!(here);
    let mut here_done = false;
    let mut merged: Option<WaitResult> = None;
    while !here_done || !sides.is_empty() {
        let r = tokio::select! {
            r = &mut here, if !here_done => {
                here_done = true;
                r?
            }
            Some(side) = sides.join_next() => {
                let Ok(Ok(r)) = side else { continue };
                r
            }
            // Dropping the machines' sides cancels them there.
            e = crate::server::send_cancelled() => return Err(e),
        };
        // News or a message anywhere ends `any` (dropping the others cancels them there).
        // An empty list only says that nothing is working on that side.
        if r.reason == "message" || (mode == "any" && r.ended && !r.children.is_empty()) {
            return Ok(WaitResult { terminal: crate::terminals::address(parent), ..r });
        }
        merged = Some(match merged {
            None => WaitResult { terminal: crate::terminals::address(parent), ..r },
            Some(mut m) => {
                m.children.extend(r.children);
                if !r.ended {
                    (m.ended, m.reason) = (false, r.reason);
                }
                m
            }
        });
    }
    merged.ok_or_else(|| RpcError::new("unavailable", "no answer from any machine", ""))
}

/// Decided from the children's current facts, again on every change:
/// `all`: none is working (unreported children and sent first tasks still pending count too);
/// the reply lists every child, finished ones too. `any`: a child with news
/// (for the parent itself: news it hasn't seen, even from before the wait), or
/// a message typed into the waiting parent (it sits in its queue until this
/// call ends). With no news or message, `any` ends with an empty list once none
/// is working and no machine is `unheard` from.
pub(super) async fn wait_children(
    core: &Arc<Core>,
    p: &WaitParams,
    mode: &str,
    timeout: Duration,
    unheard: &AtomicUsize,
) -> Result<WaitResult, RpcError> {
    if p.output.is_some() {
        return Err(RpcError::invalid_params("children waits take no output; wait on one terminal for that"));
    }
    let (parent, address) = children_of(core, p)?;
    let done = |children: Vec<WaitResult>| WaitResult {
        terminal: address.clone(),
        ended: true,
        reason: "children".into(),
        status: None,
        turn: 0,
        exit_code: None,
        signal: None,
        children,
        from: None,
    };
    let any = mode == "any";
    let caller = p.caller.clone();
    let listen = caller.as_deref() == Some(address.as_str());
    let kids_of = |st: &crate::runtime::State| -> Vec<Terminal> {
        st.reg.terminals.values().filter(|t| t.parent.as_deref() == Some(address.as_str())).cloned().collect()
    };
    let busy = |t: &Terminal| {
        t.is_live()
            && !t.program_lost()
            && (!t.reported || t.first_task_turn.is_some() || t.status.as_ref().is_some_and(|s| s.state == "working"))
    };
    // While the caller waits on them, it needs no notes about them.
    let (start, _watching): (std::collections::HashMap<u32, u64>, Vec<Watching>) = {
        let mut st = core.lock();
        let kids = kids_of(&st);
        let watching = kids.iter().map(|t| Watching::new(core, &mut st, caller.as_deref(), t.id())).collect();
        (kids.iter().map(|t| (t.id(), t.news)).collect(), watching)
    };
    let news = |t: &Terminal| match listen {
        true => t.news > t.seen.max(t.noted),
        false => t.news > start.get(&t.id()).copied().unwrap_or(0),
    };
    // The caller has these now.
    let seen = |ids: &[u32]| ids.iter().for_each(|&id| core.saw(caller.as_deref(), id));
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        // Given up on by its caller (the other side of `any` had news first):
        // what it took from here would reach nobody.
        crate::server::check_cancelled()?;
        let (kids, message) = {
            let mut st = core.lock();
            (kids_of(&st), parent.filter(|_| listen).and_then(|id| st.messages.remove(&id)))
        };
        let ready: Option<Vec<&Terminal>> = match any {
            true => {
                let fresh: Vec<&Terminal> =
                    kids.iter().filter(|t| news(t) && (!busy(t) || t.first_task_turn.is_none())).collect();
                let idle = !kids.iter().any(busy) && unheard.load(Ordering::SeqCst) == 0;
                (!fresh.is_empty() || message.is_some() || idle).then_some(fresh)
            }
            false => (!kids.iter().any(busy)).then(|| kids.iter().collect()),
        };
        if let (None, Some(from)) = (&ready, &message) {
            let children = kids.iter().map(|t| as_is(t, !busy(t))).collect();
            return Ok(WaitResult { ended: false, reason: "message".into(), from: from.clone(), ..done(children) });
        }
        if let Some(results) = ready {
            seen(&results.iter().map(|t| t.id()).collect::<Vec<_>>());
            let mut r = done(results.iter().map(|t| as_is(t, true)).collect());
            if let Some(from) = message {
                if r.children.is_empty() {
                    r.reason = "message".into();
                }
                r.from = from;
            }
            return Ok(r);
        }
        if tokio::time::Instant::now() >= deadline {
            let children = kids.iter().filter(|t| t.is_live()).map(|t| as_is(t, !busy(t))).collect();
            return Ok(WaitResult { ended: false, reason: "timeout".into(), ..done(children) });
        }
        tokio::select! {
            _ = tokio::time::timeout_at(deadline, changed) => {}
            // At once: while it waits, no note about these children goes out.
            e = crate::server::send_cancelled() => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_core() -> (Arc<Core>, std::path::PathBuf) {
        let root = crate::platform::test_scratch().join(format!("h0x-core-waiting-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            socket: root.join("core.sock"),
            holder_socket: root.join("holder.sock"),
            state: root.clone(),
            config: root.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        (Core::start(paths, CoreInfo { id: "here".into(), name: "here".into() }).unwrap(), root)
    }

    fn new_terminal(core: &Core, parent: Option<&str>) -> u32 {
        let new = NewTerminal { argv: vec!["sh".into()], parent: parent.map(String::from), ..Default::default() };
        let mut st = core.lock();
        let id = st.reg.create(new, 0).unwrap();
        st.screens.insert(id, ghostty_vt::Terminal::new(80, 24, 1 << 16));
        id
    }

    fn report(core: &Core, id: u32, state: &'static str) {
        let report = ghostty_vt::StatusReport {
            state,
            kind: None,
            progress: None,
            id: String::new(),
            app: String::new(),
            title: String::new(),
            message: String::new(),
        };
        core.report_status(&mut core.lock(), id, &[report]);
    }

    #[tokio::test]
    async fn a_timeout_the_clock_cannot_hold_is_refused_first_and_the_longest_one_is_waited_with() {
        let (core, root) = test_core();
        let call = Call { core: &core, conn: None, plain: None, peer: None };
        // No such terminal, and `run` would add one: the timeout is refused before either is looked at.
        for bad in [1e19, 1e300, 4.7e18, -1.0] {
            for (method, mut params) in [
                ("terminal.wait", json!({"terminal": "t404"})),
                ("terminal.wait", json!({"terminal": "t404", "children": "any"})),
                ("terminal.wait", json!({"terminal": "t404", "children": "all"})),
                ("terminal.interrupt", json!({"terminal": "t404"})),
                ("terminal.send", json!({"terminal": "t404", "text": "hi", "wait": true})),
                ("terminal.run", json!({"argv": ["sh"], "wait": true})),
            ] {
                params["timeout"] = json!(bad);
                let e = crate::api::dispatch(&call, method, params).await.unwrap_err();
                assert_eq!(e.kind, "invalid_params", "{method} {bad}: {e:?}");
                assert!(e.message.contains("timeout must be"), "{method} {bad}: {e:?}");
            }
        }
        assert!(core.lock().reg.terminals.is_empty(), "nothing was started");

        for long in [1e12, 4.6e18] {
            for (method, mut params) in [
                ("terminal.wait", json!({})),
                ("terminal.wait", json!({"children": "any"})),
                ("terminal.wait", json!({"children": "all"})),
                ("terminal.interrupt", json!({})),
                ("terminal.send", json!({"text": "hi", "wait": true})),
            ] {
                let id = new_terminal(&core, None);
                let address = crate::terminals::address(id);
                let kid = new_terminal(&core, Some(&address));
                params["terminal"] = json!(address);
                params["timeout"] = json!(long);
                let asked = crate::api::dispatch(&call, method, params.clone());
                let ends = async {
                    // An interrupt shows nowhere, but is waiting once this runs.
                    while method != "terminal.interrupt" && core.lock().waiting.is_empty() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    for id in [kid, id] {
                        core.finish(&mut core.lock(), id, proto::Exit { code: Some(0), signal: None });
                    }
                };
                let both = async { tokio::join!(asked, ends).0.unwrap() };
                let r = tokio::time::timeout(Duration::from_secs(10), both).await.expect("the end ends the wait");
                let how = [&r["reason"], &r["outcome"], &r["wait"]["reason"]].into_iter().find_map(|v| v.as_str());
                let want = match method {
                    "terminal.interrupt" => "exited",
                    _ if params["children"].is_string() => "children",
                    _ => "exit",
                };
                assert_eq!(how, Some(want), "{method} {long}: {r}");
            }
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_configured_wait_timeout_no_clock_can_hold_gives_the_default() {
        let (core, root) = test_core();
        let mut got = Vec::new();
        for value in ["0.0", "2.5", "1e12", "1e19", "1e100", "nan", "inf", "-1.0"] {
            std::fs::write(&core.paths.config, format!("wait_timeout = {value}\n")).unwrap();
            got.push((value, wait_timeout(&core, None).map_or_else(|e| e.message, |d| d.as_secs_f64().to_string())));
        }
        drop(core);
        let _ = std::fs::remove_dir_all(root);
        let want = ["0", "2.5", "1000000000000", "180", "180", "180", "180", "180"].map(String::from);
        assert_eq!(got.iter().map(|(_, secs)| secs.clone()).collect::<Vec<_>>(), want, "{got:?}");
    }

    /// The clock is paused: a wait that has something to say takes no time at all.
    #[tokio::test(start_paused = true)]
    async fn any_waits_only_while_a_child_is_busy_and_gives_unseen_news_first_and_once() {
        const FULL: Duration = Duration::from_secs(5);
        let (core, root) = test_core();
        let parent = new_terminal(&core, None);
        let address = crate::terminals::address(parent);
        // (reason, children listed, whether it waited the whole time)
        let ask = async |mode: &str, caller: Option<&str>| {
            let start = tokio::time::Instant::now();
            let p = WaitParams {
                terminal: Some(address.clone()),
                children: None,
                output: None,
                timeout: None,
                caller: caller.map(String::from),
            };
            let r = wait_children_everywhere(&core, &p, mode, FULL).await.unwrap();
            let took = start.elapsed();
            assert!(took.is_zero() || took >= FULL, "neither at once nor the whole time: {took:?}");
            (r.reason, r.children.into_iter().map(|c| c.terminal).collect::<Vec<_>>(), !took.is_zero())
        };
        let me = Some(address.as_str());
        let nothing = || ("children".to_string(), Vec::<String>::new(), false);
        let news = |id: u32| ("children".to_string(), vec![crate::terminals::address(id)], false);
        let waited = |ids: &[u32]| {
            ("timeout".to_string(), ids.iter().map(|id| crate::terminals::address(*id)).collect::<Vec<_>>(), true)
        };
        let say = |id: u32, state: &'static str| report(&core, id, state);

        for caller in [me, None] {
            for mode in ["any", "all"] {
                assert_eq!(ask(mode, caller).await, nothing(), "no children, {mode}");
            }
        }
        let a = new_terminal(&core, me);
        assert_eq!(ask("any", me).await, waited(&[a]), "it has not reported yet");
        say(a, "working");
        assert_eq!(ask("any", me).await, waited(&[a]));
        assert_eq!(ask("any", None).await, waited(&[a]), "someone else asking about them");
        say(a, "done");
        assert_eq!(ask("any", me).await, news(a));
        assert_eq!(ask("any", me).await, nothing(), "news only once");
        // Its first task is in, but idle is still the word from before it.
        say(a, "idle");
        {
            let mut st = core.lock();
            let t = st.reg.terminals.get_mut(&a).unwrap();
            t.first_task_turn = Some(t.turn);
        }
        assert_eq!(ask("any", me).await, waited(&[a]), "its first task has not started");
        say(a, "done");
        // News comes before the wait for another child, still busy.
        let b = new_terminal(&core, me);
        say(b, "working");
        assert_eq!(ask("any", me).await, news(a));
        assert_eq!(ask("any", me).await, waited(&[a, b]));
        core.finish(&mut core.lock(), b, proto::Exit { code: Some(3), signal: None });
        assert_eq!(ask("any", me).await, news(b));
        assert_eq!(ask("any", me).await, nothing(), "one idle, one gone");
        assert_eq!(ask("all", me).await.1.len(), 2, "all still lists every child");
        core.lock().messages.insert(parent, Some("t9".into()));
        assert_eq!(ask("any", me).await, ("message".to_string(), vec![], false), "a message is no empty answer");
        assert_eq!(ask("any", me).await, nothing(), "and is given once");
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Cancels waits on a busy child: before one looks, as the child ends, and with nothing going on.
    /// `elsewhere`: the parent also has children on a machine that can't be reached.
    async fn cancelled_waits_take_nothing(elsewhere: bool) {
        for when in ["before it looks", "as the child ends", "while nothing happens"] {
            let (core, root) = test_core();
            let parent = new_terminal(&core, None);
            let address = crate::terminals::address(parent);
            let kid = new_terminal(&core, Some(&address));
            report(&core, kid, "working");
            if elsewhere {
                let machine = json!({"name": "away", "target": "away", "id": "away", "host": "away", "version": "x"});
                let mut st = core.lock();
                st.machines.push(serde_json::from_value(machine).unwrap());
                st.reg.terminals.get_mut(&parent).unwrap().afar.insert("away".into());
            }
            let p = WaitParams {
                terminal: None,
                children: Some(Children::Any),
                output: None,
                timeout: None,
                caller: Some(address),
            };
            let news = || {
                report(&core, kid, "done");
                core.lock().messages.insert(parent, Some("t9".into()));
                core.changed.notify_waiters();
            };
            let flag = Arc::new(std::sync::atomic::AtomicBool::new(when == "before it looks"));
            if when == "before it looks" {
                news();
            }
            let start = tokio::time::Instant::now();
            let waiting = crate::server::SEND_CANCELLED
                .scope(flag.clone(), wait_children_everywhere(&core, &p, "any", Duration::from_secs(60)));
            let (r, ()) = tokio::join!(waiting, async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                flag.store(true, Ordering::SeqCst);
                if when == "as the child ends" {
                    news();
                }
            });
            let e = r.expect_err(when);
            assert!(elsewhere || e.kind == "cancelled", "{when}: {e:?}");
            assert!(start.elapsed() < Duration::from_secs(1), "{when}: at once, not at its timeout");
            tokio::task::yield_now().await;
            assert!(core.lock().waiting.is_empty(), "{when}: notes would still be held back");

            // Everything is still there for the next wait.
            if when == "while nothing happens" {
                news();
            }
            let r = wait_children_everywhere(&core, &p, "any", Duration::from_secs(60)).await.unwrap();
            let told: Vec<_> = r.children.iter().map(|c| c.terminal.clone()).collect();
            assert_eq!((told, r.from.as_deref()), (vec![crate::terminals::address(kid)], Some("t9")), "{when}");
            drop(core);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_wait_on_children_takes_neither_news_nor_a_message() {
        cancelled_waits_take_nothing(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_wait_on_children_here_and_elsewhere_takes_nothing_either() {
        cancelled_waits_take_nothing(true).await;
    }
}
