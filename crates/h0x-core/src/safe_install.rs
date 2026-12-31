//! Installing the agent security proxy (safeagents) on G:-side folders.
//!
//! `plan` is pure (what to download, check, unpack and run, with every folder
//! spelled out); `install` is the thin runner. uv and everything it installs go
//! under one root on the drive HyperOx lives on, never uv's own defaults (C:).

use crate::releases::{MAX_DOWNLOAD, curl, sha256, untar};
use crate::rpc::RpcError;
use serde::Serialize;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const UV_VERSION: &str = "0.13.15";
const EXCLUDE_NEWER: &str = "2026-12-12";
/// SkillSpector, pinned (Python 3.13 and a later cut-off date than safeagents).
const SKILLSPECTOR_PYTHON: &str = "3.13";
const SKILLSPECTOR_EXCLUDE_NEWER: &str = "2026-12-13";
const SKILLSPECTOR: &str = "skillspector==2.13.8";
const SAFEAGENTS: &str =
    "safeagents @ https://github.com/huggingface/safeagents/archive/fbc06c774bc22c8f0cc2abd463bc07ecda9cd6cc.zip";

/// (OS, arch, uv target, archive extension, sha256 of the 0.13.15 archive).
const UV_ARCHIVES: [(&str, &str, &str, &str, &str); 6] = [
    (
        "windows",
        "x86_64",
        "x86_64-pc-windows-msvc",
        "zip",
        "acd56d3aa1f34368c52f7f5d3230abdf3e17f43247c396c0096821f5219b5c6c",
    ),
    (
        "windows",
        "aarch64",
        "aarch64-pc-windows-msvc",
        "zip",
        "3992b7145b046670430ef0b7797c6df30072f934c944cc3cd0ef67630eef2055",
    ),
    (
        "linux",
        "x86_64",
        "x86_64-unknown-linux-gnu",
        "tar.gz",
        "0bfe1e1319fcf977189b2cae1e39de6525f9412714a580b5c6d209d03e7dceab",
    ),
    (
        "linux",
        "aarch64",
        "aarch64-unknown-linux-gnu",
        "tar.gz",
        "9c7ffc5ef480251577f6388ef1c09b5d717a61df5b23bdbd03ebf63ee9102767",
    ),
    (
        "macos",
        "x86_64",
        "x86_64-apple-darwin",
        "tar.gz",
        "75e3ab5a3697d6dcc63c1a164d22e1737b7f3d14f81ee0a139eae6727f95def5",
    ),
    (
        "macos",
        "aarch64",
        "aarch64-apple-darwin",
        "tar.gz",
        "fd5de59c5e2bb987ee79ecfc4176973a0ad0befa8a8833e2dbf09a17678a6c21",
    ),
];

/// The folders of one install, all below one root.
#[derive(Debug, Clone, PartialEq)]
pub struct Dirs {
    pub uv: PathBuf,
    pub tool: PathBuf,
    pub tool_bin: PathBuf,
    pub python: PathBuf,
    pub cache: PathBuf,
    pub downloads: PathBuf,
}

pub fn dirs(root: &Path) -> Dirs {
    Dirs {
        uv: root.join("uv"),
        tool: root.join("tool"),
        tool_bin: root.join("toolbin"),
        python: root.join("py"),
        cache: root.join("cache"),
        downloads: root.join("downloads"),
    }
}

/// The install root: beside the core's state, unless the core program is on
/// another drive (Windows keeps state on C:, HyperOx may live on G:); then it is
/// `<parent of the program's folder>\safeagents`, never inside the program's own
/// folder, which updates replace.
pub fn root(state: &Path, exe: &Path) -> PathBuf {
    use std::path::Prefix;
    // A drive is its letter, however it is spelled (`c:`, `C:`, `\\?\C:`).
    let prefix = |p: &Path| match p.components().next() {
        Some(Component::Prefix(x)) => Some(match x.kind() {
            Prefix::Disk(l) | Prefix::VerbatimDisk(l) => format!("{}:", char::from(l.to_ascii_uppercase())),
            _ => x.as_os_str().to_string_lossy().into_owned(),
        }),
        _ => None,
    };
    let other_drive = prefix(exe).is_some_and(|drive| prefix(state) != Some(drive));
    // An exe at the drive's top has no folder above its own: the drive root is the top.
    match exe.parent().map(|dir| dir.parent().unwrap_or(dir)) {
        Some(top) if other_drive => top.join("safeagents"),
        _ => state.join("safeagents"),
    }
}

/// Before an install into `root`: makes one beside the program this account's alone.
fn claim(root: &Path) -> Result<(), RpcError> {
    if !crate::safeagents::beside_program(root) {
        return Ok(());
    }
    crate::platform::make_own_dir(root).map_err(|e| {
        RpcError::new("refused", format!("{}: {e}", root.display()), "delete that folder, then install again")
    })
}

pub fn uv_binary(d: &Dirs) -> PathBuf {
    d.uv.join(if cfg!(windows) { "uv.exe" } else { "uv" })
}

pub fn safeagents_binary(d: &Dirs) -> PathBuf {
    d.tool_bin.join(if cfg!(windows) { "safeagents.exe" } else { "safeagents" })
}

/// The guard's own Python (its tool folder is a virtual environment), where atif-scan lives.
pub fn tool_python(d: &Dirs) -> PathBuf {
    d.tool.join("safeagents").join(if cfg!(windows) { "Scripts/python.exe" } else { "bin/python" })
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Needs {
    pub uv_mb: u32,
    pub total_download_mb: u32,
    pub disk_mb: u32,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Status {
    pub installed: bool,
    pub path: PathBuf,
    pub uv: bool,
    pub needs: Needs,
    pub targets: Vec<PathBuf>,
}

/// What is installed under `root`, and what an install would cost.
pub fn status(root: &Path, python312: bool) -> Status {
    let d = dirs(root);
    let path = safeagents_binary(&d);
    let uv = uv_binary(&d).is_file();
    let extra = |mb| if python312 { 0 } else { mb };
    Status {
        installed: path.is_file(),
        uv,
        path,
        needs: Needs {
            uv_mb: if uv { 0 } else { 16 },
            total_download_mb: if uv { 9 } else { 25 } + extra(30),
            disk_mb: 75 + extra(60),
        },
        targets: vec![d.uv, d.tool, d.tool_bin, d.python, d.cache, d.downloads],
    }
}

/// Whether a Python 3.12 is on this machine (uv then downloads none).
pub fn has_python312() -> bool {
    let tries: [(&str, &[&str]); 3] =
        [("python3.12", &["--version"]), ("py", &["-3.12", "--version"]), ("python", &["--version"])];
    tries.iter().any(|(prog, args)| {
        Command::new(prog).args(*args).output().is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout).contains("Python 3.12")
                || String::from_utf8_lossy(&o.stderr).contains("Python 3.12")
        })
    })
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Mkdir(Vec<PathBuf>),
    Download {
        url: String,
        to: PathBuf,
    },
    /// The file must hash to `sha256`, else it is deleted and the install stops.
    Verify {
        file: PathBuf,
        sha256: &'static str,
    },
    /// Unpack with the system tar; `strip` drops the archive's top folder; the archive is then deleted.
    Extract {
        archive: PathBuf,
        into: PathBuf,
        strip: bool,
    },
    Run {
        program: PathBuf,
        args: Vec<String>,
        env: Vec<(&'static str, PathBuf)>,
    },
}

/// The environment of every uv call: all five folders, none empty.
fn uv_env(d: &Dirs) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("UV_TOOL_DIR", d.tool.clone()),
        ("UV_TOOL_BIN_DIR", d.tool_bin.clone()),
        ("UV_PYTHON_INSTALL_DIR", d.python.clone()),
        ("UV_CACHE_DIR", d.cache.clone()),
        ("UV_INSTALL_DIR", d.uv.clone()),
    ]
}

/// The steps that install uv and safeagents under `root` for `os`/`arch`
/// (`std::env::consts` names). Never a shell, never an unchecked download.
pub fn plan(root: &Path, os: &str, arch: &str) -> Result<Vec<Step>, RpcError> {
    plan_tool(root, os, arch, true, ["3.12", EXCLUDE_NEWER, SAFEAGENTS])
}

/// The steps that install uv (unless `fetch_uv` is false) and then `spec` with `uv tool install --python <python>
/// --exclude-newer <date>` (`tool` = [python, date, spec]).
fn plan_tool(root: &Path, os: &str, arch: &str, fetch_uv: bool, tool: [&str; 3]) -> Result<Vec<Step>, RpcError> {
    let [python, exclude_newer, spec] = tool;
    let (_, _, target, ext, sha) = UV_ARCHIVES.iter().find(|r| r.0 == os && r.1 == arch).ok_or_else(|| {
        RpcError::new("refused", format!("no pinned uv for {os} {arch}"), "install safeagents with uv yourself")
    })?;
    if root.as_os_str().is_empty() {
        return Err(RpcError::internal("empty install folder".to_string()));
    }
    let d = dirs(root);
    let archive = d.downloads.join(format!("uv-{target}.{ext}"));
    let url = format!("https://github.com/astral-sh/uv/releases/download/{UV_VERSION}/uv-{target}.{ext}");
    let uv = uv_binary(&d);
    let env = uv_env(&d);
    let args =
        ["tool", "install", "--python", python, "--exclude-newer", exclude_newer, spec].map(String::from).to_vec();
    let mkdir = Step::Mkdir(vec![
        d.uv.clone(),
        d.tool.clone(),
        d.tool_bin.clone(),
        d.python.clone(),
        d.cache.clone(),
        d.downloads.clone(),
    ]);
    let run = Step::Run { program: uv, args, env };
    if !fetch_uv {
        return Ok(vec![mkdir, run]);
    }
    Ok(vec![
        mkdir,
        Step::Download { url, to: archive.clone() },
        Step::Verify { file: archive.clone(), sha256: sha },
        // Windows zips are flat; the tar.gz ones hold one `uv-<target>` folder.
        Step::Extract { archive, into: d.uv.clone(), strip: ext == &"tar.gz" },
        run,
    ])
}

/// The steps that install SkillSpector: uv is downloaded only when it is not there yet.
pub fn plan_skillspector(root: &Path, os: &str, arch: &str) -> Result<Vec<Step>, RpcError> {
    let fetch_uv = !uv_binary(&dirs(root)).is_file();
    plan_tool(root, os, arch, fetch_uv, [SKILLSPECTOR_PYTHON, SKILLSPECTOR_EXCLUDE_NEWER, SKILLSPECTOR])
}

/// Runs the plan for this machine. Every line goes to `log` and to
/// `<state>/logs/safeagents-install.log`; a failure carries the last line.
pub fn install(state: &Path, log: &mut dyn FnMut(&str)) -> Result<(), RpcError> {
    // The same folder `safe status` and the core's lookup use.
    let root = crate::safeagents::install_root(state);
    let steps = plan(&root, std::env::consts::OS, std::env::consts::ARCH)?;
    claim(&root)?;
    run_plan(state, &steps, "safeagents", log)
}

/// Install SkillSpector under the same root as safeagents, then empty the uv cache it used.
pub fn install_skillspector(state: &Path, log: &mut dyn FnMut(&str)) -> Result<(), RpcError> {
    let root = crate::safeagents::install_root(state);
    let steps = plan_skillspector(&root, std::env::consts::OS, std::env::consts::ARCH)?;
    claim(&root)?;
    let done = run_plan(state, &steps, "skillspector", log);
    // The cache goes whether the install worked or not.
    let _ = std::fs::remove_dir_all(dirs(&root).cache);
    done
}

fn run_plan(state: &Path, steps: &[Step], label: &str, log: &mut dyn FnMut(&str)) -> Result<(), RpcError> {
    let logs = state.join("logs");
    let _ = std::fs::create_dir_all(&logs);
    let log_name = format!("{label}-install.log");
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(logs.join(&log_name)).ok();
    let mut say = |line: &str| {
        if line.trim().is_empty() {
            return;
        }
        if let Some(f) = file.as_mut() {
            let _ = writeln!(f, "{line}");
        }
        log(line);
    };
    let mut last = String::new();
    for step in steps {
        if let Err(why) = run_step(step, &mut say) {
            let line = if why.is_empty() { last } else { why };
            say(&format!("failed: {line}"));
            return Err(RpcError::new(
                "failed",
                format!("{label} install failed: {line}"),
                format!("see {}", logs.join(&log_name).display()),
            ));
        }
        last = describe(step);
    }
    say(&format!("{label} installed"));
    Ok(())
}

fn describe(step: &Step) -> String {
    match step {
        Step::Mkdir(_) => "creating folders".into(),
        Step::Download { url, .. } => format!("downloaded {url}"),
        Step::Verify { file, .. } => format!("checked {}", file.display()),
        Step::Extract { archive, .. } => format!("unpacked {}", archive.display()),
        Step::Run { .. } => "uv tool install".into(),
    }
}

/// Err carries the last output line of what failed.
fn run_step(step: &Step, say: &mut dyn FnMut(&str)) -> Result<(), String> {
    say(&describe(step));
    match step {
        Step::Mkdir(dirs) => {
            dirs.iter().try_for_each(|d| std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display())))
        }
        Step::Download { url, to } => curl(url, to, MAX_DOWNLOAD).map_err(|e| e.message),
        Step::Verify { file, sha256: want } => {
            if sha256(file).as_deref() == Some(*want) {
                Ok(())
            } else {
                let _ = std::fs::remove_file(file);
                Err(format!("checksum mismatch for {}; the download was deleted", file.display()))
            }
        }
        Step::Extract { archive, into, strip } => {
            let mut cmd = untar(archive, into).map_err(|e| format!("{}: {e}", archive.display()))?;
            if *strip {
                cmd.arg("--strip-components=1");
            }
            let out = cmd.output().map_err(|e| format!("tar: {e}"))?;
            // On Windows it holds the archive open.
            drop(cmd);
            if !out.status.success() {
                return Err(last_line(&out).unwrap_or_else(|| "tar failed".into()));
            }
            let _ = std::fs::remove_file(archive);
            Ok(())
        }
        Step::Run { program, args, env } => {
            let mut cmd = Command::new(program);
            cmd.args(args);
            for (k, v) in env {
                cmd.env(k, v);
            }
            let out = cmd.output().map_err(|e| format!("{}: {e}", program.display()))?;
            for line in String::from_utf8_lossy(&out.stderr).lines().chain(String::from_utf8_lossy(&out.stdout).lines())
            {
                say(line.trim_end());
            }
            if out.status.success() { Ok(()) } else { Err(last_line(&out).unwrap_or_else(|| "uv failed".into())) }
        }
    }
}

/// The last non-empty line of stderr, else of stdout.
fn last_line(out: &std::process::Output) -> Option<String> {
    let last =
        |b: &[u8]| String::from_utf8_lossy(b).lines().rev().map(str::trim).find(|l| !l.is_empty()).map(String::from);
    last(&out.stderr).or_else(|| last(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Vec<PathBuf> {
        ["/data/h0x/safeagents", "/with space/ünï/safeagents", "/%USERPROFILE%/safeagents"]
            .iter()
            .map(PathBuf::from)
            .collect()
    }

    #[test]
    fn plan_has_five_steps_and_the_pinned_install_line() {
        for root in roots() {
            let steps = plan(&root, "windows", "x86_64").unwrap();
            assert_eq!(steps.len(), 5);
            let Step::Run { args, program, .. } = &steps[4] else { panic!() };
            assert_eq!(program, &root.join("uv").join(if cfg!(windows) { "uv.exe" } else { "uv" }));
            assert_eq!(
                args.join(" "),
                "tool install --python 3.12 --exclude-newer 2026-12-12 safeagents @ https://github.com/huggingface/safeagents/archive/fbc06c774bc22c8f0cc2abd463bc07ecda9cd6cc.zip"
            );
            let Step::Verify { sha256, .. } = &steps[2] else { panic!() };
            assert_eq!(*sha256, "acd56d3aa1f34368c52f7f5d3230abdf3e17f43247c396c0096821f5219b5c6c");
            let Step::Download { url, .. } = &steps[1] else { panic!() };
            assert_eq!(url, "https://github.com/astral-sh/uv/releases/download/0.13.15/uv-x86_64-pc-windows-msvc.zip");
        }
    }

    #[test]
    fn skillspector_plan_has_the_pinned_line_and_fetches_uv_only_when_it_is_missing() {
        let root = std::env::temp_dir().join(format!("h0x ss plan é {}", std::process::id()));
        let steps = plan_skillspector(&root, "windows", "x86_64").unwrap();
        assert_eq!(steps.len(), 5, "uv is not there yet: the same download steps as safeagents");
        let Step::Run { args, env, .. } = &steps[4] else { panic!() };
        assert_eq!(args.join(" "), "tool install --python 3.13 --exclude-newer 2026-12-13 skillspector==2.13.8");
        assert!(env.iter().all(|(_, v)| v.starts_with(&root) && !v.as_os_str().is_empty()), "{env:?}");
        assert_eq!(env.len(), 5);
        let d = dirs(&root);
        std::fs::create_dir_all(&d.uv).unwrap();
        std::fs::write(uv_binary(&d), b"x").unwrap();
        let steps = plan_skillspector(&root, "windows", "x86_64").unwrap();
        assert_eq!(steps.len(), 2, "uv is there: only the folders and the install");
        assert!(matches!(steps[0], Step::Mkdir(_)) && matches!(steps[1], Step::Run { .. }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_never_has_an_empty_path_or_value() {
        for (os, arch, ..) in UV_ARCHIVES.iter() {
            let steps = plan(Path::new("/r/safeagents"), os, arch).unwrap();
            for step in &steps {
                let paths: Vec<&Path> = match step {
                    Step::Mkdir(d) => d.iter().map(PathBuf::as_path).collect(),
                    Step::Download { to, .. } => vec![to],
                    Step::Verify { file, .. } => vec![file],
                    Step::Extract { archive, into, .. } => vec![archive, into],
                    Step::Run { program, env, .. } => {
                        let names: Vec<_> = env.iter().map(|(k, _)| *k).collect();
                        assert_eq!(
                            names,
                            [
                                "UV_TOOL_DIR",
                                "UV_TOOL_BIN_DIR",
                                "UV_PYTHON_INSTALL_DIR",
                                "UV_CACHE_DIR",
                                "UV_INSTALL_DIR"
                            ]
                        );
                        std::iter::once(program.as_path()).chain(env.iter().map(|(_, v)| v.as_path())).collect()
                    }
                };
                for p in paths {
                    assert!(!p.as_os_str().is_empty());
                    assert!(p.starts_with("/r/safeagents"), "{p:?} escapes the root");
                }
            }
        }
        assert!(plan(Path::new(""), "linux", "x86_64").is_err());
    }

    #[test]
    fn plan_per_os() {
        let root = Path::new("/r");
        let Step::Extract { strip, .. } = &plan(root, "linux", "aarch64").unwrap()[3] else { panic!() };
        assert!(*strip);
        let Step::Extract { strip, .. } = &plan(root, "windows", "x86_64").unwrap()[3] else { panic!() };
        assert!(!*strip);
        let Step::Verify { sha256, .. } = &plan(root, "macos", "aarch64").unwrap()[2] else { panic!() };
        assert_eq!(*sha256, "fd5de59c5e2bb987ee79ecfc4176973a0ad0befa8a8833e2dbf09a17678a6c21");
        assert!(plan(root, "freebsd", "x86_64").is_err());
        assert!(plan(root, "linux", "riscv64").is_err());
    }

    #[test]
    fn the_tool_python_is_in_the_tool_venv() {
        let d = dirs(Path::new("/r/ünï space/safeagents"));
        let python = tool_python(&d);
        assert!(python.starts_with(&d.tool), "{python:?}");
        let tail = if cfg!(windows) { r"safeagents\Scripts\python.exe" } else { "safeagents/bin/python" };
        assert!(python.ends_with(tail), "{python:?}");
    }

    #[test]
    fn status_needs_and_targets() {
        let root = std::env::temp_dir().join(format!("h0x-si-{}", std::process::id())).join("ünï space");
        let with = status(&root, true);
        assert!(!with.installed && !with.uv);
        assert_eq!(with.needs, Needs { uv_mb: 16, total_download_mb: 25, disk_mb: 75 });
        let without = status(&root, false);
        assert_eq!(without.needs, Needs { uv_mb: 16, total_download_mb: 55, disk_mb: 135 });
        assert_eq!(with.targets.len(), 6);
        assert!(with.targets.iter().all(|t| t.starts_with(&root)));
        assert_eq!(with.path, safeagents_binary(&dirs(&root)));
        // Installed once the binary exists.
        let d = dirs(&root);
        std::fs::create_dir_all(&d.tool_bin).unwrap();
        std::fs::write(safeagents_binary(&d), b"x").unwrap();
        assert!(status(&root, true).installed);
        std::fs::create_dir_all(&d.uv).unwrap();
        std::fs::write(uv_binary(&d), b"x").unwrap();
        let s = status(&root, true);
        assert!(s.uv);
        assert_eq!(s.needs.uv_mb, 0);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn root_stays_with_the_state_off_windows_drives() {
        assert_eq!(
            root(Path::new("/s/h0x-core/default"), Path::new("/usr/bin/h0x-core")),
            Path::new("/s/h0x-core/default/safeagents")
        );
    }

    #[cfg(windows)]
    #[test]
    fn root_follows_the_exe_drive_on_windows() {
        let state = Path::new(r"C:\Users\a b\AppData\Local\h0x-core\default");
        assert_eq!(root(state, Path::new(r"G:\HyperOx\core\h0x-core.exe")), Path::new(r"G:\HyperOx\safeagents"));
        assert_eq!(root(state, Path::new(r"G:\Hyper Ox ü\core\h0x-core.exe")), Path::new(r"G:\Hyper Ox ü\safeagents"));
        assert_eq!(root(state, Path::new(r"C:\Program Files\x\h0x-core.exe")), state.join("safeagents"));
    }

    #[test]
    fn mismatch_deletes_the_file() {
        let dir = std::env::temp_dir().join(format!("h0x-si-v-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("uv.zip");
        std::fs::write(&f, b"not uv").unwrap();
        let step = Step::Verify { file: f.clone(), sha256: "00" };
        let err = run_step(&step, &mut |_| {}).unwrap_err();
        assert!(err.contains("checksum mismatch"));
        assert!(!f.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("h0x-si-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(windows)]
    #[test]
    fn root_windows_path_shapes() {
        let state = Path::new(r"C:\Users\a\AppData\Local\h0x-core\default");
        let on = |exe: &str| root(state, Path::new(exe));
        assert_eq!(on(r"\\server\share\HyperOx\core\h0x-core.exe"), Path::new(r"\\server\share\HyperOx\safeagents"));
        assert_eq!(on("G:/HyperOx/core/h0x-core.exe"), Path::new(r"G:\HyperOx\safeagents"));
        assert_eq!(on(r"G:\core\h0x-core.exe"), Path::new(r"G:\safeagents"));
        assert_eq!(on("h0x-core.exe"), state.join("safeagents"));
        // State and exe on the same share: beside the state.
        let unc_state = Path::new(r"\\server\share\state\default");
        assert_eq!(
            root(unc_state, Path::new(r"\\server\share\HyperOx\core\h0x-core.exe")),
            unc_state.join("safeagents")
        );
    }

    #[cfg(windows)]
    #[test]
    fn root_exe_at_a_drive_root_stays_on_that_drive() {
        let state = Path::new(r"C:\Users\a\AppData\Local\h0x-core\default");
        let r = root(state, Path::new(r"G:\h0x-core.exe"));
        assert!(r.starts_with(r"G:\"), "exe on G: but the install goes to {r:?}");
    }

    #[cfg(windows)]
    #[test]
    fn root_same_drive_in_another_case_is_the_same_drive() {
        let lower = Path::new(r"c:\Users\a\AppData\Local\h0x-core\default");
        assert_eq!(root(lower, Path::new(r"C:\Program Files\x\h0x-core.exe")), lower.join("safeagents"));
        let upper = Path::new(r"C:\Users\a\AppData\Local\h0x-core\default");
        assert_eq!(root(upper, Path::new(r"c:\Program Files\x\h0x-core.exe")), upper.join("safeagents"));
    }

    #[cfg(windows)]
    #[test]
    fn root_verbatim_exe_on_the_state_drive_is_the_same_drive() {
        let state = Path::new(r"C:\Users\a\AppData\Local\h0x-core\default");
        assert_eq!(root(state, Path::new(r"\\?\C:\Program Files\x\h0x-core.exe")), state.join("safeagents"));
    }

    #[test]
    fn plan_refuses_unknown_targets() {
        let odd = [
            ("", ""),
            ("windows", ""),
            ("", "x86_64"),
            ("Windows", "x86_64"),
            ("linux", "X86_64"),
            ("windows", "x86"),
            ("linux", "arm"),
            ("macos", "x86"),
            ("ios", "aarch64"),
            ("freebsd", "x86_64"),
        ];
        for (os, arch) in odd {
            let err = plan(Path::new("/r"), os, arch).unwrap_err();
            assert_eq!(err.kind, "refused", "{os:?} {arch:?}");
            // An unknown target is refused even with an empty root.
            assert_eq!(plan(Path::new(""), os, arch).unwrap_err().kind, "refused");
        }
    }

    #[test]
    fn plan_runs_no_shell_and_pipes_nothing() {
        for (os, arch, ..) in UV_ARCHIVES.iter() {
            for step in plan(Path::new("/r/safeagents"), os, arch).unwrap() {
                match step {
                    Step::Run { program, args, .. } => {
                        let name = program.file_stem().unwrap().to_string_lossy().to_lowercase();
                        assert_eq!(name, "uv");
                        for a in &args {
                            let low = a.to_lowercase();
                            for bad in ["|", "sh -c", "iex", "&&", ";", "`", "$("] {
                                assert!(!low.contains(bad), "{bad:?} in argument {a:?}");
                            }
                            for shell in ["sh", "bash", "cmd", "cmd.exe", "powershell", "pwsh", "-c", "/c", "-command"]
                            {
                                assert_ne!(low, shell);
                            }
                        }
                    }
                    Step::Download { url, .. } => {
                        assert!(url.starts_with("https://github.com/astral-sh/uv/releases/download/0.13.15/"), "{url}");
                        assert!(!url.contains('|') && !url.contains(' '), "{url}");
                    }
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn pinned_archives_are_lowercase_sha256_and_consistent() {
        for (os, arch, target, ext, sha) in UV_ARCHIVES.iter() {
            assert_eq!(sha.len(), 64, "{sha}");
            assert!(sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{sha}");
            assert!(target.starts_with(*arch), "{target}");
            let want_ext = if *os == "windows" { "zip" } else { "tar.gz" };
            assert_eq!(*ext, want_ext);
            let steps = plan(Path::new("/r"), os, arch).unwrap();
            let (Step::Download { url, to }, Step::Verify { file, sha256 }, Step::Extract { archive, into, .. }) =
                (&steps[1], &steps[2], &steps[3])
            else {
                panic!("steps out of order for {os} {arch}")
            };
            assert_eq!(url, &format!("https://github.com/astral-sh/uv/releases/download/0.13.15/uv-{target}.{ext}"));
            assert_eq!(to, file);
            assert_eq!(file, archive);
            assert_eq!(sha256, sha);
            let Step::Run { program, env, .. } = &steps[4] else { panic!() };
            // uv unpacks where UV_INSTALL_DIR points and runs from there.
            let install_dir = env.iter().find(|(k, _)| *k == "UV_INSTALL_DIR").map(|(_, v)| v).unwrap();
            assert_eq!(into, install_dir);
            assert_eq!(program.parent(), Some(install_dir.as_path()));
        }
        let mut shas: Vec<&str> = UV_ARCHIVES.iter().map(|r| r.4).collect();
        shas.sort_unstable();
        shas.dedup();
        assert_eq!(shas.len(), UV_ARCHIVES.len());
    }

    #[test]
    fn run_env_is_never_empty_for_odd_roots() {
        for r in ["/", "r", r"C:\", r"\\server\share\safeagents", "G:/Hyper Ox/safeagents"] {
            let root = Path::new(r);
            let steps = plan(root, "windows", "x86_64").unwrap();
            let Step::Run { env, program, .. } = &steps[4] else { panic!() };
            assert_eq!(env.len(), 5);
            for (k, v) in env {
                assert!(!v.as_os_str().is_empty(), "{k} empty for {r}");
                assert!(v.starts_with(root) && v.as_path() != root, "{k}={v:?} not below {r}");
            }
            assert!(program.starts_with(root));
            let mut values: Vec<&PathBuf> = env.iter().map(|(_, v)| v).collect();
            values.sort();
            values.dedup();
            assert_eq!(values.len(), 5, "two uv folders are the same for {r}");
        }
    }

    #[test]
    fn verify_accepts_a_match_and_rejects_the_rest() {
        let dir = scratch("verify");
        let f = dir.join("uv.zip");
        std::fs::write(&f, b"abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(run_step(&Step::Verify { file: f.clone(), sha256: abc }, &mut |_| {}), Ok(()));
        assert!(f.exists(), "a matching download was deleted");
        // The comparison is exact: an uppercase pin does not match (all pins are lowercase).
        let upper = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
        assert!(run_step(&Step::Verify { file: f.clone(), sha256: upper }, &mut |_| {}).is_err());
        assert!(!f.exists());
        // A missing file is a mismatch, not a panic.
        let err = run_step(&Step::Verify { file: f, sha256: abc }, &mut |_| {}).unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn verify_with_a_backslash_in_the_folder_name() {
        let dir = scratch("bs").join(r"a\b");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("uv.tar.gz");
        std::fs::write(&f, b"abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(run_step(&Step::Verify { file: f, sha256: abc }, &mut |_| {}), Ok(()));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn failing_steps_say_why() {
        let dir = scratch("fail");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"a file, not a folder").unwrap();
        let err = run_step(&Step::Mkdir(vec![blocker.join("sub")]), &mut |_| {}).unwrap_err();
        assert!(err.contains("blocker"), "{err}");

        let program = dir.join("no-such-uv.exe");
        let err = run_step(&Step::Run { program, args: Vec::new(), env: Vec::new() }, &mut |_| {}).unwrap_err();
        assert!(err.contains("no-such-uv"), "{err}");

        let step = Step::Extract { archive: dir.join("missing.zip"), into: dir.clone(), strip: false };
        let err = run_step(&step, &mut |_| {}).unwrap_err();
        assert!(!err.trim().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn extract_works_under_letters_outside_the_ansi_code_page_and_removes_only_a_good_archive() {
        let dir = scratch("odd letters");
        std::fs::create_dir_all(dir.join("uv-x")).unwrap();
        std::fs::write(dir.join("uv-x").join("uv"), b"a program").unwrap();
        let odd = dir.join("\u{10d}\u{65e5} user");
        let plain = if cfg!(windows) { "uv.zip" } else { "uv-plain.tar.gz" };
        for (name, strip) in [("uv.tar.gz", true), (plain, false)] {
            let (packed, archive, into) = (dir.join(name), odd.join(name), odd.join(format!("into {strip}")));
            std::fs::create_dir_all(&into).unwrap();
            // On Windows this is System32's tar: Rust looks there before PATH.
            let made = Command::new("tar").arg("-acf").arg(&packed).arg("-C").arg(&dir).arg("uv-x").status().unwrap();
            assert!(made.success());
            let step = Step::Extract { archive: archive.clone(), into: into.clone(), strip };
            std::fs::write(&archive, b"no archive").unwrap();
            let err = run_step(&step, &mut |_| {}).unwrap_err();
            assert!(!err.trim().is_empty() && archive.exists(), "{name}: {err}");
            std::fs::copy(&packed, &archive).unwrap();
            assert_eq!(run_step(&step, &mut |_| {}), Ok(()), "{name}");
            let uv = if strip { into.join("uv") } else { into.join("uv-x").join("uv") };
            assert_eq!(std::fs::read(uv).unwrap(), b"a program", "{name}");
            assert!(!archive.exists(), "{name}: the unpacked download stays");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn each_step_is_logged_before_it_runs() {
        let dir = scratch("say");
        let mut lines = Vec::new();
        let _ = run_step(&Step::Mkdir(vec![dir.join("x")]), &mut |l: &str| lines.push(l.to_string()));
        assert_eq!(lines, ["creating folders"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn output(stdout: &str, stderr: &str) -> std::process::Output {
        std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn last_line_skips_whitespace_only_lines() {
        assert_eq!(last_line(&output("", "")), None);
        assert_eq!(last_line(&output("  \n\t\n", " \r\n\r\n")), None);
        assert_eq!(last_line(&output("out last\n", "   \n")).as_deref(), Some("out last"));
        assert_eq!(last_line(&output("out\n", "err1\nerr last  \r\n\n   \n")).as_deref(), Some("err last"));
        assert_eq!(last_line(&output("", "only\r\n")).as_deref(), Some("only"));
        assert_eq!(last_line(&output("a\nb", "")).as_deref(), Some("b"));
    }

    #[test]
    fn status_needs_with_uv_and_without_python() {
        let root = scratch("needs");
        let d = dirs(&root);
        // Folders named like the binaries are not the binaries.
        std::fs::create_dir_all(uv_binary(&d)).unwrap();
        std::fs::create_dir_all(safeagents_binary(&d)).unwrap();
        let s = status(&root, false);
        assert!(!s.uv && !s.installed);
        assert_eq!(s.needs, Needs { uv_mb: 16, total_download_mb: 55, disk_mb: 135 });
        std::fs::remove_dir(uv_binary(&d)).unwrap();
        std::fs::write(uv_binary(&d), b"x").unwrap();
        let s = status(&root, false);
        assert!(s.uv);
        assert_eq!(s.needs.uv_mb, 0);
        assert_eq!((s.needs.total_download_mb, s.needs.disk_mb), (9 + 30, 75 + 60));
        let _ = std::fs::remove_dir_all(root);
    }
}
