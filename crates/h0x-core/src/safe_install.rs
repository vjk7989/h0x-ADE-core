//! Installing the agent security proxy (safeagents) on G:-side folders.
//!
//! `plan` is pure (what to download, check, unpack and run, with every folder
//! spelled out); `install` is the thin runner. uv and everything it installs go
//! under one root on the drive HyperOx lives on, never uv's own defaults (C:).

use crate::releases::{curl, sha256, tar_program};
use crate::rpc::RpcError;
use serde::Serialize;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const UV_VERSION: &str = "0.13.15";
const EXCLUDE_NEWER: &str = "2026-12-12";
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
    let prefix = |p: &Path| match p.components().next() {
        Some(Component::Prefix(x)) => Some(x.as_os_str().to_owned()),
        _ => None,
    };
    let other_drive = prefix(exe).is_some_and(|drive| prefix(state).as_ref() != Some(&drive));
    match exe.parent().and_then(Path::parent) {
        Some(top) if other_drive => top.join("safeagents"),
        _ => state.join("safeagents"),
    }
}

pub fn uv_binary(d: &Dirs) -> PathBuf {
    d.uv.join(if cfg!(windows) { "uv.exe" } else { "uv" })
}

pub fn safeagents_binary(d: &Dirs) -> PathBuf {
    d.tool_bin.join(if cfg!(windows) { "safeagents.exe" } else { "safeagents" })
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
        needs: Needs { uv_mb: if uv { 0 } else { 16 }, total_download_mb: 25 + extra(30), disk_mb: 75 + extra(60) },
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
    let args = ["tool", "install", "--python", "3.12", "--exclude-newer", EXCLUDE_NEWER, SAFEAGENTS]
        .map(String::from)
        .to_vec();
    Ok(vec![
        Step::Mkdir(vec![
            d.uv.clone(),
            d.tool.clone(),
            d.tool_bin.clone(),
            d.python.clone(),
            d.cache.clone(),
            d.downloads.clone(),
        ]),
        Step::Download { url, to: archive.clone() },
        Step::Verify { file: archive.clone(), sha256: sha },
        // Windows zips are flat; the tar.gz ones hold one `uv-<target>` folder.
        Step::Extract { archive, into: d.uv.clone(), strip: ext == &"tar.gz" },
        Step::Run { program: uv, args, env },
    ])
}

/// Runs the plan for this machine. Every line goes to `log` and to
/// `<state>/logs/safeagents-install.log`; a failure carries the last line.
pub fn install(state: &Path, log: &mut dyn FnMut(&str)) -> Result<(), RpcError> {
    let exe = std::env::current_exe().map_err(|e| RpcError::internal(e.to_string()))?;
    let steps = plan(&root(state, &exe), std::env::consts::OS, std::env::consts::ARCH)?;
    let logs = state.join("logs");
    let _ = std::fs::create_dir_all(&logs);
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(logs.join("safeagents-install.log")).ok();
    let mut say = |line: &str| {
        if let Some(f) = file.as_mut() {
            let _ = writeln!(f, "{line}");
        }
        log(line);
    };
    let mut last = String::new();
    for step in &steps {
        if let Err(why) = run_step(step, &mut say) {
            let line = if why.is_empty() { last } else { why };
            say(&format!("failed: {line}"));
            return Err(RpcError::new(
                "failed",
                format!("safeagents install failed: {line}"),
                format!("see {}", logs.join("safeagents-install.log").display()),
            ));
        }
        last = describe(step);
    }
    say("safeagents installed");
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
        Step::Download { url, to } => curl(url, to).map_err(|e| e.message),
        Step::Verify { file, sha256: want } => {
            if sha256(file).as_deref() == Some(*want) {
                Ok(())
            } else {
                let _ = std::fs::remove_file(file);
                Err(format!("checksum mismatch for {}; the download was deleted", file.display()))
            }
        }
        Step::Extract { archive, into, strip } => {
            let mut cmd = Command::new(tar_program());
            cmd.arg("-xf").arg(archive).arg("-C").arg(into);
            if *strip {
                cmd.arg("--strip-components=1");
            }
            let out = cmd.output().map_err(|e| format!("tar: {e}"))?;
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
            assert_eq!(program, &root.join("uv").join("uv.exe"));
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
}
