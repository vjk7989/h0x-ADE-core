//! Windows: which shell, and execs. An exec runs in its own job, which ends
//! everything it started when terminated or closed. It starts suspended and
//! joins the job before it runs, so nothing it starts escapes.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr::null;
use std::sync::Arc;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::*;

/// This machine's own shell: PowerShell 7 if installed, else Windows PowerShell.
/// PowerShell's `cd` never tells Windows, so h0x-core couldn't see its folder: each
/// prompt does, after the person's own prompt ran (it reads `$?`).
/// A pseudo console always has PowerShell in front, so h0x-core can't see a
/// program hand it back: the prompt also turns off the mouse and focus
/// reports a program left on (`foreground::INPUT_REPORTS`), or every move of
/// the mouse would be typed at it.
pub fn own_shell() -> Vec<String> {
    let on_path = |exe: &str| {
        std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(exe).is_file()))
    };
    let exe = if on_path("pwsh.exe") { "pwsh.exe" } else { "powershell.exe" };
    // Windows PowerShell lands in $PSHOME when its folder's name has [ or ].
    let hook = "if ((-not $PWD.ProviderPath -or $PWD.ProviderPath -eq $PSHOME) -and $PSHOME -ne [Environment]::CurrentDirectory) { \
                Set-Location -LiteralPath ([Environment]::CurrentDirectory) -ErrorAction Ignore }; \
                $global:__hc_prompt = $function:prompt; function global:prompt { $p = & $global:__hc_prompt; \
                $l = $ExecutionContext.SessionState.Path.CurrentLocation; \
                if ($l.Provider.Name -eq 'FileSystem') { try { [Environment]::CurrentDirectory = $l.ProviderPath } catch {} }; \
                [Console]::Write(-join (9,1000,1002,1003,1004,1005,1006,1015,1016 | ForEach-Object { '' + [char]27 + '[?' + $_ + 'l' })); $p }";
    [exe, "-NoExit", "-Command", hook].map(String::from).to_vec()
}

/// Windows has no display to reach: nothing to drop.
pub fn drop_unreachable_displays(_env: &mut std::collections::BTreeMap<String, String>) {}

/// A shell line as this machine runs one: cmd reads the rest of its command
/// line itself (`/s`: verbatim between the outer quotes), so the line goes
/// raw, never quoted as an argument.
pub fn shell_line(line: &str) -> Vec<String> {
    let cmd = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into());
    vec![cmd, "/d".into(), "/s".into(), "/c".into(), line.into()]
}

/// Whether `argv` is a `shell_line`: cmd itself, which never reads the
/// usual argument quoting, so its line must go raw.
pub fn is_shell_line(argv: &[String]) -> bool {
    let is_cmd = |program: &String| {
        let name = std::path::Path::new(program).file_name().and_then(|f| f.to_str()).unwrap_or_default();
        name.eq_ignore_ascii_case("cmd.exe") || name.eq_ignore_ascii_case("cmd")
    };
    argv.len() == 5 && is_cmd(&argv[0]) && argv[1..4] == ["/d", "/s", "/c"]
}

/// Returns once the child exited (a job holds what it started, so reaping
/// it early is safe).
pub async fn exited(child: &mut tokio::process::Child) {
    let _ = child.wait().await;
}

pub fn exec_group(cmd: &mut tokio::process::Command) {
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
}

#[derive(Clone)]
pub struct ExecGroup(Arc<OwnedHandle>);

impl ExecGroup {
    /// Puts the suspended child in a new job, then lets it run. An error
    /// leaves it suspended, for the caller to end.
    pub fn new(child: &tokio::process::Child) -> io::Result<ExecGroup> {
        let (Some(process), Some(pid)) = (child.raw_handle(), child.id()) else {
            return Err(io::Error::other("it is gone already"));
        };
        let job = unsafe { join_job(process as HANDLE) }.ok_or_else(io::Error::last_os_error)?;
        match unsafe { resume(pid) } {
            0 => Err(io::Error::other("its threads could not be resumed")),
            _ => Ok(ExecGroup(Arc::new(job))),
        }
    }

    pub fn end(&self) {
        unsafe { TerminateJobObject(self.0.as_raw_handle() as HANDLE, 1) };
    }

    pub fn kill(&self) {
        self.end();
    }
}

unsafe fn join_job(process: HANDLE) -> Option<OwnedHandle> {
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return None;
        }
        let job = OwnedHandle::from_raw_handle(job as RawHandle);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set = SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        (set != 0 && AssignProcessToJobObject(job.as_raw_handle() as HANDLE, process) != 0).then_some(job)
    }
}

/// Resumes the threads of a process started suspended (std keeps its main
/// thread's handle to itself); returns how many.
unsafe fn resume(pid: u32) -> usize {
    let mut resumed = 0;
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return 0;
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot as RawHandle);
        let mut entry: THREADENTRY32 = zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot.as_raw_handle() as HANDLE, &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    resumed += usize::from(ResumeThread(thread) != u32::MAX);
                    CloseHandle(thread);
                }
            }
            more = Thread32Next(snapshot.as_raw_handle() as HANDLE, &mut entry);
        }
    }
    resumed
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_prompt_turns_off_the_reports_a_program_left_on() {
        let shell = super::own_shell();
        let out = std::process::Command::new(&shell[0])
            .args(["-NoProfile", "-NonInteractive", "-Command", &format!("{}; prompt", shell[3])])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let off: String = [9, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 1016].map(|m| format!("\x1b[?{m}l")).concat();
        assert!(text.starts_with(&off), "{text:?} {}", String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("PS "), "the person's own prompt follows: {text:?}");
        assert!(!text.contains("2004"), "bracketed paste is left alone");
    }

    /// Runs the hook in Windows PowerShell started in each `folder`, after `profile`.
    /// Gives what each printed: the state it left, then its folder in hex (no code page touches that).
    fn after_the_hook(folders: &[&std::path::Path], profile: &str) -> Vec<String> {
        let state = "$ok = $?; '{0} {1} {2} {3}|' -f $ok, $Error.Count, @(Get-History).Count, \
                     @(Get-Variable p, l -ErrorAction Ignore).Count; \
                     -join ($PWD.ProviderPath.ToCharArray() | ForEach-Object { '{0:x4}' -f [int]$_ })";
        let script = format!("{profile}{}; {state}", super::own_shell()[3]);
        let started: Vec<_> = folders
            .iter()
            .map(|folder| {
                std::process::Command::new("powershell.exe")
                    .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                    .current_dir(folder)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let ended = started.into_iter().map(|child| child.wait_with_output().unwrap());
        ended
            .map(|out| {
                assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
                String::from_utf8(out.stdout).unwrap()
            })
            .collect()
    }

    /// Nothing before the state, `$?` true, no error, no history, no variable of ours, and then the folder.
    fn clean_in(folder: &std::path::Path) -> String {
        // PowerShell gives the long names, TEMP may hold short ones (`RUNNER~1`).
        let long = folder.canonicalize().unwrap();
        let long = long.to_str().unwrap().trim_start_matches(r"\\?\");
        let hex: String = long.encode_utf16().map(|unit| format!("{unit:04x}")).collect();
        format!("True 0 0 0|\r\n{hex}\r\n")
    }

    #[test]
    fn windows_powershell_starts_in_its_folder_whatever_the_name() {
        let root = std::env::temp_dir().join(format!("h0x-core-shell-in-{}", crate::platform::random_hex()));
        let folders =
            ["plain", "with space", "[x]", "it's [open", "\u{fc}n\u{ef} \u{65e5}\u{672c} [1]"].map(|n| root.join(n));
        for folder in &folders {
            std::fs::create_dir_all(folder).unwrap();
        }
        let printed = after_the_hook(&folders.each_ref().map(|f| f.as_path()), "");
        for (folder, printed) in folders.iter().zip(printed) {
            assert_eq!(printed, clean_in(folder), "{}", folder.display());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_the_profile_chose_is_kept() {
        let root = std::env::temp_dir().join(format!("h0x-core-shell-profile-{}", crate::platform::random_hex()));
        let [plain, brackets, chosen] = ["plain", "[x]", "chosen [y]"].map(|n| root.join(n));
        for folder in [&plain, &brackets, &chosen] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let profile = format!("Set-Location -LiteralPath '{}'; ", chosen.display());
        for printed in after_the_hook(&[&plain, &brackets], &profile) {
            assert_eq!(printed, clean_in(&chosen));
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
