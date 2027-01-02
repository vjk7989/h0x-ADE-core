//! `keep_awake`: while any live terminal's root status is `working`, or remote access (the web
//! panel, a chat bot) runs, the machine may not go to sleep. Only system sleep is blocked: the
//! display still turns off and the screen still locks.

use crate::runtime::Core;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Whether a sleep block is held now (`server status`).
static HELD: AtomicBool = AtomicBool::new(false);

pub fn held() -> bool {
    HELD.load(Ordering::SeqCst)
}

/// Why nothing keeps the machine awake: the setting cannot be read, and what the system refused.
static PROBLEMS: Mutex<(Option<String>, Option<String>)> = Mutex::new((None, None));

fn problems() -> MutexGuard<'static, (Option<String>, Option<String>)> {
    PROBLEMS.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn problem() -> Option<String> {
    let (config, system) = &*problems();
    config.clone().or_else(|| system.clone())
}

fn refused(why: String) {
    eprintln!("core: keep_awake: {why}");
    problems().1 = Some(why);
}

/// What the operating system gives us: a block on system sleep that is given back on `release`.
pub trait Inhibitor {
    /// Takes the block; false when the system would not give it (the reason is logged).
    fn hold(&mut self) -> bool;
    /// The block is still in force (a helper process may have exited).
    fn alive(&mut self) -> bool;
    fn release(&mut self);
}

/// Decides when the block is held; the OS part is the `Inhibitor`.
pub struct KeepAwake<I: Inhibitor> {
    inhibitor: I,
    /// The block is wanted now. Kept even when it could not be taken: no retry until the next turn.
    held: bool,
    /// The block is really in force.
    took: bool,
}

impl<I: Inhibitor> KeepAwake<I> {
    pub fn new(inhibitor: I) -> Self {
        Self { inhibitor, held: false, took: false }
    }

    /// `enabled`: the setting. `busy`: an agent is working or remote access runs.
    pub fn update(&mut self, enabled: bool, busy: bool) {
        let want = enabled && busy;
        if want && !self.held {
            self.took = self.inhibitor.hold();
        } else if want && self.took && !self.inhibitor.alive() {
            eprintln!("core: keep_awake: the sleep block ended on its own; nothing keeps the machine awake now");
            self.took = false;
        } else if !want && self.held {
            self.inhibitor.release();
            self.took = false;
        }
        self.held = want;
        HELD.store(self.holding(), Ordering::SeqCst);
    }

    /// The block is in force.
    pub fn holding(&self) -> bool {
        self.held && self.took
    }
}

impl<I: Inhibitor> Drop for KeepAwake<I> {
    fn drop(&mut self) {
        if self.held {
            self.inhibitor.release();
            HELD.store(false, Ordering::SeqCst);
        }
    }
}

/// Windows: `ES_SYSTEM_REQUIRED` lasts as long as the thread that set it, so a thread holds it.
#[cfg(windows)]
#[derive(Default)]
pub struct Os(Option<std::sync::mpsc::Sender<()>>);

#[cfg(windows)]
impl Inhibitor for Os {
    fn hold(&mut self) -> bool {
        use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let spawned = std::thread::Builder::new().name("keep-awake".into()).spawn(move || {
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
            let _ = wait.recv();
            unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        });
        match spawned {
            Ok(_) => {
                self.0 = Some(release);
                problems().1 = None;
            }
            Err(e) => refused(format!("cannot start a thread: {e}")),
        }
        self.0.is_some()
    }

    fn alive(&mut self) -> bool {
        true
    }

    fn release(&mut self) {
        // The thread wakes when its sender goes, and lets go.
        self.0 = None;
    }
}

/// macOS (`caffeinate -i`) and Linux (`systemd-inhibit`): a helper process that ends with us.
#[cfg(unix)]
#[derive(Default)]
pub struct Os(Option<std::process::Child>);

/// A helper that ships with the system, at a fixed place. Never looked up on PATH: a planted
/// binary earlier on it would run with the user's rights. Debug builds only: the integration
/// tests point `H0X_CORE_HELPER_DIRS` (absolute dirs; empty and relative entries are dropped, and
/// nothing valid left means the system dirs) at a stand-in; a release build never reads it.
/// A file that is not executable is reported and the search goes on.
#[cfg(unix)]
fn system_helper(name: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let set = if cfg!(debug_assertions) { std::env::var("H0X_CORE_HELPER_DIRS").ok() } else { None };
    let mut dirs: Vec<&str> =
        set.as_deref().unwrap_or("").split(':').filter(|d| std::path::Path::new(d).is_absolute()).collect();
    if dirs.is_empty() {
        dirs = vec!["/usr/bin", "/bin"];
    }
    for dir in dirs {
        let path = std::path::Path::new(dir).join(name);
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if !meta.is_file() {
            continue;
        }
        if meta.permissions().mode() & 0o111 == 0 {
            eprintln!("core: keep_awake: cannot start {}: permission denied (not executable)", path.display());
            continue;
        }
        return Some(path);
    }
    None
}

#[cfg(unix)]
impl Inhibitor for Os {
    fn hold(&mut self) -> bool {
        use std::os::unix::process::CommandExt;
        let pid = std::process::id().to_string();
        let mut helper = if cfg!(target_os = "macos") {
            let mut c = std::process::Command::new("/usr/bin/caffeinate");
            c.args(["-i", "-w", &pid]);
            c
        } else {
            let mut found = Vec::new();
            for name in ["systemd-inhibit", "tail"] {
                match system_helper(name) {
                    Some(path) => found.push(path),
                    None => {
                        refused(format!("cannot start {name}: not found in /usr/bin or /bin"));
                        return false;
                    }
                }
            }
            let mut c = std::process::Command::new(&found[0]);
            c.args(["--what=sleep", "--mode=block", "--who=h0x-core", "--why=an agent is working"]);
            c.arg(&found[1]).args(["--pid", &pid, "-f", "/dev/null"]);
            c
        };
        // Its own group: release ends the helper and whatever it started (`tail` under systemd-inhibit).
        helper
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match helper.spawn() {
            Ok(child) => {
                self.0 = Some(child);
                problems().1 = None;
            }
            Err(e) => refused(format!("cannot start {}: {e}", helper.get_program().to_string_lossy())),
        }
        self.0.is_some()
    }

    fn alive(&mut self) -> bool {
        let Some(child) = self.0.as_mut() else { return false };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                refused(format!("the helper that blocks sleep ended ({status})"));
                // Reaped: its pid may be reused, so release must not signal that group any more.
                self.0 = None;
                false
            }
            Err(_) => false,
        }
    }

    fn release(&mut self) {
        if let Some(mut child) = self.0.take() {
            // The group id is the helper's pid.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// An agent works, or the machine must stay reachable. With the setting off, nothing is looked at.
fn busy(config: &std::path::Path, enabled: bool, working: bool) -> bool {
    working || enabled && crate::bridge::remote_running(config)
}

impl Core {
    /// Follows the setting and the terminals: on each tick, hold or release.
    pub async fn watch_awake(self: Arc<Self>) {
        let mut awake = KeepAwake::new(Os::default());
        let mut complained: Option<String> = None;
        loop {
            // A config that cannot be read means off; say so once per distinct error.
            let enabled = match crate::config::load(&self.paths.config) {
                Ok(c) => {
                    complained = None;
                    let enabled = c.keep_awake.unwrap_or(false);
                    let mut problems = problems();
                    problems.0 = None;
                    if !enabled {
                        problems.1 = None;
                    }
                    enabled
                }
                Err(e) => {
                    problems().0 = Some(format!("keep_awake is off until the settings can be read: {}", e.message));
                    if complained.as_deref() != Some(e.message.as_str()) {
                        eprintln!("core: keep_awake is off until the config is fixed: {}", e.message);
                        complained = Some(e.message);
                    }
                    false
                }
            };
            let working = self
                .lock()
                .reg
                .terminals
                .values()
                .any(|t| t.is_live() && t.status.as_ref().is_some_and(|s| s.state == "working"));
            awake.update(enabled, busy(&self.paths.config, enabled, working));
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Fake(Arc<Mutex<Vec<&'static str>>>, Arc<Mutex<(bool, bool)>>);

    impl Fake {
        /// `(takes the block, stays in force)`; the default is both.
        fn behaving(takes: bool, stays: bool) -> Self {
            Fake(Arc::default(), Arc::new(Mutex::new((takes, stays))))
        }
    }

    impl Default for Fake {
        fn default() -> Self {
            Fake::behaving(true, true)
        }
    }

    impl Inhibitor for Fake {
        fn hold(&mut self) -> bool {
            self.0.lock().unwrap().push("hold");
            self.1.lock().unwrap().0
        }
        fn alive(&mut self) -> bool {
            self.1.lock().unwrap().1
        }
        fn release(&mut self) {
            self.0.lock().unwrap().push("release");
        }
    }

    fn log(fake: &Fake) -> Vec<&'static str> {
        std::mem::take(&mut *fake.0.lock().unwrap())
    }

    #[test]
    fn it_holds_only_when_enabled_and_working_and_once() {
        let fake = Fake::default();
        let mut awake = KeepAwake::new(fake.clone());
        awake.update(false, true);
        awake.update(true, false);
        assert!(log(&fake).is_empty(), "off by default; idle holds nothing");
        awake.update(true, true);
        awake.update(true, true);
        assert_eq!(log(&fake), ["hold"], "one block however many ticks");
    }

    #[test]
    fn it_releases_when_work_stops_and_holds_again_for_the_next_turn() {
        let fake = Fake::default();
        let mut awake = KeepAwake::new(fake.clone());
        awake.update(true, true);
        awake.update(true, false);
        awake.update(true, false);
        awake.update(true, true);
        assert_eq!(log(&fake), ["hold", "release", "hold"]);
    }

    #[test]
    fn turning_the_setting_off_releases_at_once_and_on_again_holds() {
        let fake = Fake::default();
        let mut awake = KeepAwake::new(fake.clone());
        awake.update(true, true);
        awake.update(false, true);
        assert_eq!(log(&fake), ["hold", "release"]);
        awake.update(true, true);
        assert_eq!(log(&fake), ["hold"]);
    }

    #[test]
    fn shutdown_releases_a_held_block_and_only_a_held_one() {
        let fake = Fake::default();
        drop(KeepAwake::new(fake.clone()));
        assert!(log(&fake).is_empty());
        let mut awake = KeepAwake::new(fake.clone());
        awake.update(true, true);
        drop(awake);
        assert_eq!(log(&fake), ["hold", "release"]);
    }

    #[test]
    fn rapid_toggling_never_holds_twice_or_releases_what_it_does_not_hold() {
        let fake = Fake::default();
        let mut awake = KeepAwake::new(fake.clone());
        // A fixed pseudo-random walk over (setting, working), including runs of the same input.
        let mut seed: u32 = 0x9e37_79b9;
        let mut want = false;
        for _ in 0..2000 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let (enabled, working) = (seed & 1 == 1, seed & 2 == 2);
            awake.update(enabled, working);
            want = enabled && working;
        }
        let calls = log(&fake);
        assert!(!calls.is_empty());
        for pair in calls.windows(2) {
            assert_ne!(pair[0], pair[1], "a hold is always followed by a release and back: {calls:?}");
        }
        assert_eq!(calls[0], "hold", "nothing to release before the first hold");
        assert_eq!(calls.last() == Some(&"hold"), want, "the last call matches the last input");
        // Shutdown gives back exactly what is still held.
        drop(awake);
        assert_eq!(log(&fake), if want { vec!["release"] } else { vec![] });
    }

    #[test]
    fn a_release_after_the_setting_goes_off_is_not_repeated_at_shutdown() {
        let fake = Fake::default();
        let mut awake = KeepAwake::new(fake.clone());
        awake.update(true, true);
        awake.update(false, true);
        awake.update(false, false);
        drop(awake);
        assert_eq!(log(&fake), ["hold", "release"]);
    }

    #[test]
    fn a_block_the_system_would_not_give_is_not_claimed_nor_retried() {
        let fake = Fake::behaving(false, true);
        let mut awake = KeepAwake::new(fake.clone());
        for _ in 0..3 {
            awake.update(true, true);
            assert!(!awake.holding(), "nothing was taken");
        }
        assert_eq!(log(&fake), ["hold"], "one try per working turn");
        awake.update(true, false);
        awake.update(true, true);
        assert_eq!(log(&fake), ["release", "hold"], "the next turn tries again");
    }

    #[test]
    fn a_helper_that_starts_and_then_dies_stops_being_claimed_until_the_next_turn() {
        let fake = Fake::default();
        let mut awake = KeepAwake::new(fake.clone());
        awake.update(true, true);
        assert!(awake.holding());
        *fake.1.lock().unwrap() = (true, false);
        awake.update(true, true);
        assert!(!awake.holding(), "the block ended on its own");
        awake.update(true, true);
        assert_eq!(log(&fake), ["hold"], "no respawn while the same turn goes on");
        awake.update(true, false);
        *fake.1.lock().unwrap() = (true, true);
        awake.update(true, true);
        assert!(awake.holding());
        assert_eq!(log(&fake), ["release", "hold"]);
    }

    #[test]
    fn a_running_bot_or_panel_holds_the_block_and_its_end_releases_it() {
        let root = std::env::temp_dir().join(format!("h0x-core-awake-{}", crate::platform::random_hex()));
        let config = root.join("config.toml");
        let bridge = crate::bridge::Bridge::at(root.join("bridge"), Default::default());
        assert!(!busy(&config, true, false), "no bridge folder");
        let fake = Fake::default();
        let mut awake = KeepAwake::new(fake.clone());
        for _ in 0..2 {
            let bot = bridge.hold_telegram().unwrap();
            assert!(!busy(&config, false, false), "the setting is off");
            awake.update(false, busy(&config, false, false));
            assert!(log(&fake).is_empty());
            awake.update(true, busy(&config, true, false));
            assert!(awake.holding(), "no agent works, the bot runs");
            // Closing the file is what the system does for a process that crashed or was killed.
            drop(bot);
            awake.update(true, busy(&config, true, false));
            assert_eq!(log(&fake), ["hold", "release"]);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn files_left_behind_and_other_locks_are_not_remote_access() {
        let root = std::env::temp_dir().join(format!("h0x-core-awake-{}", crate::platform::random_hex()));
        let config = root.join("config.toml");
        let dir = root.join("bridge");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["bridge-web.json", "bridge-web-127.0.0.1-8377.lock", "bridge-telegram.lock"] {
            std::fs::write(dir.join(name), "{}").unwrap();
        }
        let open =
            |name: &str| std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(name));
        let state = open("state.lock").unwrap();
        assert!(crate::platform::try_lock(&state));
        assert!(!busy(&config, true, false), "nobody holds a bridge's lock");
        assert!(busy(&config, true, true), "an agent still counts");
        let panel = open("bridge-web-127.0.0.1-8377.lock").unwrap();
        assert!(crate::platform::try_lock(&panel));
        assert!(busy(&config, true, false), "a panel holds its lock");
        drop((state, panel));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_reaped_helper_is_forgotten_so_release_never_signals_its_old_group() {
        let mut os = Os(Some(std::process::Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap()));
        while os.alive() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(os.0.is_none(), "the reaped child is dropped");
        os.release();
    }

    #[cfg(unix)]
    #[test]
    fn system_helpers_come_from_fixed_system_dirs_only() {
        let sh = system_helper("sh").unwrap();
        assert!(sh.starts_with("/usr/bin") || sh.starts_with("/bin"), "{sh:?}");
        assert!(system_helper("h0x-no-such-helper").is_none());
    }

    /// Runs under `cargo test --release` only: there the override must be dead. (No other test
    /// can race on the variable: a release build never reads it.)
    #[cfg(all(unix, not(debug_assertions)))]
    #[test]
    fn a_release_build_ignores_the_helper_dir_override() {
        let dir = std::env::temp_dir().join(format!("h0x-core-helper-dirs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("h0x-planted-helper"), "#!/bin/sh\n").unwrap();
        std::fs::write(dir.join("sh"), "#!/bin/sh\n").unwrap();
        unsafe { std::env::set_var("H0X_CORE_HELPER_DIRS", &dir) };
        let planted = system_helper("h0x-planted-helper");
        let sh = system_helper("sh");
        unsafe { std::env::remove_var("H0X_CORE_HELPER_DIRS") };
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(planted, None);
        let sh = sh.unwrap();
        assert!(sh.starts_with("/usr/bin") || sh.starts_with("/bin"), "{sh:?}");
    }

    #[tokio::test]
    async fn server_status_says_that_a_damaged_config_keeps_nothing_awake_until_it_is_fixed() {
        let root = std::env::temp_dir().join(format!("h0x-core-awake-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            state: root.join("state"),
            config: root.join("config.toml"),
            socket: root.join("run/core.sock"),
            holder_socket: root.join("run/core.holder.sock"),
        };
        paths.create_dirs().unwrap();
        std::fs::write(&paths.config, "keep_awake = true\n[broken").unwrap();
        let config = paths.config.clone();
        let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
        let watch = tokio::spawn(core.clone().watch_awake());
        let call = crate::api::Call { core: &core, conn: None, plain: None, peer: None };
        let mut seen = Vec::new();
        for (text, says) in [(None, true), (Some("keep_awake = false"), false)] {
            if let Some(text) = text {
                std::fs::write(&config, text).unwrap();
            }
            let start = std::time::Instant::now();
            // The setting is read every 2 s.
            loop {
                let status = crate::api::dispatch(&call, "server.status", serde_json::json!({})).await.unwrap();
                let told = status.to_string().contains("config.toml");
                if told == says || start.elapsed() > Duration::from_secs(5) {
                    seen.push((told, status));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        watch.abort();
        let _ = watch.await;
        drop(core);
        let _ = std::fs::remove_dir_all(root);
        assert!(seen[0].0, "the switch is on and nothing says why it does not work: {}", seen[0].1);
        assert!(!seen[1].0, "switched off: {}", seen[1].1);
    }
}
