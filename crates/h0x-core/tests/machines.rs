#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;
use serde_json::{Value, json};

#[test]
fn a_machine_is_added_renamed_kept_and_forgotten() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    let peer = rohan.json(&["server", "status"])["core"]["id"].clone();

    let added = s.json(&["machine", "add", "can@rohan"]);
    assert_eq!((&added["name"], &added["id"], &added["target"]), (&json!("rohan"), &peer, &json!("can@rohan")));
    assert_eq!((&added["via"], &added["temporary"]), (&json!(false), &json!(false)), "ssh, kept: {added}");

    s.json(&["machine", "rename", "rohan", "vps"]);
    s.core(&["server", "restart"]);
    let machines = s.json(&["machine", "ls"])["machines"].clone();
    assert_eq!((machines[0]["name"].as_str(), machines.as_array().unwrap().len()), (Some("vps"), 1), "{machines}");

    s.json(&["machine", "rm", "vps"]);
    assert_eq!(s.json(&["machine", "ls"])["machines"], json!([]));
}

#[test]
fn long_host_labels_get_short_names_and_numbered_collisions() {
    let first = Session::new();
    let second = Session::new();
    let third = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("node-07", &first), ("node-08", &second), ("node-09", &third)]));
    for (host, expected) in [
        ("alice@build-runner-staging-eu-west-3-node-07.example.com", "build-runner-staging-eu-west-3-n"),
        ("alice@build-runner-staging-eu-west-3-node-08.example.com", "build-runner-staging-eu-west-3-2"),
        ("alice@build-runner-staging-eu-west-3-node-09.example.com", "build-runner-staging-eu-west-3-3"),
    ] {
        let added = s.json(&["machine", "add", host, "--session", "test"]);
        assert_eq!(added["name"], expected, "{added}");
        assert_eq!(added["target"], host, "the connection target is never truncated");
        assert_eq!(added["session"], "test");
    }
    assert_eq!(s.json(&["machine", "ls"])["machines"].as_array().unwrap().len(), 3);
    let (_, error) = s.err(&["--json", "machine", "add", "other", "--name", "build-runner-staging-eu-west-3-n"]);
    assert_eq!(error["error"]["kind"], "name_taken", "explicit names still reject collisions");
}

#[test]
fn concurrent_machine_adds_allocate_names_from_the_registered_machines() {
    let first = Session::new();
    let second = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("node-07", &first), ("node-08", &second)]);
    let gate = s.root.join("gated-ssh");
    std::fs::write(
        &gate,
        format!(
            "#!/bin/sh\ntouch {root}/\"$1\"\nwhile [ ! -e {root}/release ]; do sleep 0.02; done\nexec {ssh} \"$@\"\n",
            root = s.root.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gate, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("H0X_CORE_SSH".into(), gate.display().to_string()));
    let hosts = ["build-runner-staging-eu-west-3-node-07", "build-runner-staging-eu-west-3-node-08"];
    let children: Vec<_> = hosts
        .iter()
        .map(|host| {
            s.cmd()
                .args(["--json", "machine", "add", host])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    wait_until("both adds connecting", || hosts.iter().all(|host| s.root.join(host).exists()));
    touch(&s, "release");
    let mut names: Vec<_> = children
        .into_iter()
        .map(|child| {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["name"].as_str().unwrap().to_string()
        })
        .collect();
    names.sort();
    assert_eq!(names, ["build-runner-staging-eu-west-3-2", "build-runner-staging-eu-west-3-n"]);
}

#[test]
fn a_windows_shell_with_sh_on_path_retries_the_native_line() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let wrapper = s.root.join("msys-ssh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \"$2\" in sh\\ *) exit 0;; esac\nexec {ssh} rohan '{} connect'\n",
            rohan.bin.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("H0X_CORE_SSH".into(), wrapper.display().to_string()));
    let peer = rohan.json(&["server", "status"])["core"]["id"].clone();
    let added = s.json(&["machine", "add", "windows-msys"]);
    assert_eq!(added["id"], peer, "{added}");
    s.json(&["machine", "rm", "windows-msys"]);
}

#[test]
fn powershell_with_git_sh_retries_after_a_mangled_script() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let wrapper = s.root.join("powershell-ssh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \"$2\" in sh\\ *) echo \"is: -c: line 2: syntax error: unexpected end of file from '{{' command on line 1\" >&2; exit 2;; esac\nexec {ssh} rohan '{} connect'\n",
            rohan.bin.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("H0X_CORE_SSH".into(), wrapper.display().to_string()));
    let added = s.json(&["machine", "add", "windows-powershell"]);
    assert_eq!(added["id"], rohan.json(&["server", "status"])["core"]["id"], "{added}");
    s.json(&["machine", "rm", "windows-powershell"]);
}

#[test]
fn localized_windows_shells_connect_to_an_installed_core() {
    for (error, code) in [
        ("'sh' 不是內部或外部命令、可執行的程式或批次檔。", 9009),
        ("sh : 無法辨識 'sh' 詞彙是否為 Cmdlet、函數、指令檔或可執行程式的名稱。", 1),
        ("Der Befehl 'sh' ist entweder falsch geschrieben oder konnte nicht gefunden werden.", 9009),
    ] {
        let rohan = Session::new();
        let mut s = Session::new();
        let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
        let wrapper = s.root.join("localized-ssh");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ncase \"$2\" in sh\\ *) cat >&2 <<'ERROR'\n{error}\nERROR\nexit {code};; esac\nexec {ssh} rohan '{} connect'\n",
                rohan.bin.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        s.env.push(("H0X_CORE_SSH".into(), wrapper.display().to_string()));
        let added = s.json(&["machine", "add", "localized-windows"]);
        assert_eq!(added["id"], rohan.json(&["server", "status"])["core"]["id"], "{added}");
        s.json(&["machine", "rm", "localized-windows"]);
    }
}

#[test]
fn a_missing_unix_core_does_not_try_the_windows_line() {
    let mut s = Session::new();
    let wrapper = s.root.join("missing-unix-ssh");
    let calls = s.root.join("calls");
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\necho call >> '{}'\necho 'h0x-core is not installed here' >&2\nexit 127\n", calls.display()),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("H0X_CORE_SSH".into(), wrapper.display().to_string()));
    let (_, missing) = s.err(&["--json", "machine", "add", "unix-no-core"]);
    assert_eq!(missing["error"]["kind"], "h0x_core_missing", "{missing}");
    assert_eq!(std::fs::read_to_string(calls).unwrap(), "call\n");
}

#[test]
fn an_ssh_connection_failure_does_not_try_the_windows_line() {
    for via in [false, true] {
        let mut s = Session::new();
        let wrapper = s.root.join("offline-ssh");
        let calls = s.root.join("calls");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\necho call >> '{}'\necho 'Connection timed out' >&2\nexit 255\n", calls.display()),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let wrapper = wrapper.display().to_string();
        let args = if via {
            vec!["--json", "machine", "add", "--via", &wrapper, "--name", "offline"]
        } else {
            s.env.push(("H0X_CORE_SSH".into(), wrapper.clone()));
            vec!["--json", "machine", "add", "offline"]
        };
        let (_, error) = s.err(&args);
        assert_eq!(error["error"]["kind"], "unreachable", "{error}");
        assert!(error["error"]["message"].as_str().unwrap().ends_with("Connection timed out"), "{error}");
        assert_eq!(std::fs::read_to_string(calls).unwrap(), "call\n", "via={via}: dial only once");
    }
}

#[test]
fn a_windows_probe_keeps_a_native_protocol_mismatch() {
    let mut s = Session::new();
    let wrapper = s.root.join("incompatible-ssh");
    std::fs::write(&wrapper, "#!/bin/sh\ncase \"$2\" in sh\\ *) exit 0;; esac\nprintf '%s\\n' '{\"id\":0,\"error\":{\"data\":{\"kind\":\"unknown_method\"}}}' '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"data\":{\"kind\":\"unsupported_generation\"}}}'\n").unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("H0X_CORE_SSH".into(), wrapper.display().to_string()));
    let (_, error) = s.err(&["--json", "machine", "add", "old-windows"]);
    assert_eq!(error["error"]["kind"], "incompatible", "{error}");
}

#[test]
fn a_windows_probe_keeps_native_core_errors() {
    let mut s = Session::new();
    let wrapper = s.root.join("unavailable-ssh");
    std::fs::write(&wrapper, "#!/bin/sh\ncase \"$2\" in sh\\ *) exit 0;; esac\nprintf '%s\\n' '{\"id\":0,\"error\":{\"data\":{\"kind\":\"unknown_method\"}}}' '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"message\":\"native startup failed\",\"data\":{\"kind\":\"unavailable\"}}}'\n").unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("H0X_CORE_SSH".into(), wrapper.display().to_string()));
    let (_, error) = s.err(&["--json", "machine", "add", "unavailable-windows"]);
    assert_eq!(error["error"]["kind"], "unavailable", "{error}");
    assert_eq!(error["error"]["message"], "native startup failed", "{error}");
}

#[test]
fn a_windows_machine_with_git_sh_installs_the_native_build_when_missing() {
    for (uname, sh_error, sh_code, missing_error) in [
        ("MINGW64_NT-10.0 x86_64", "", 0, "is not recognized"),
        ("MSYS_NT-10.0 x86_64", "", 0, "is not recognized"),
        ("", "'sh' 不是內部或外部命令、可執行的程式或批次檔。", 9009, "系統找不到指定的路徑。"),
        ("", "sh : 無法辨識 'sh' 詞彙是否為 Cmdlet、函數、指令檔或可執行程式的名稱。", 1, "系統找不到指定的路徑。"),
        (
            "",
            "Der Befehl 'sh' konnte nicht gefunden werden.",
            9009,
            "Das System kann den angegebenen Pfad nicht finden.",
        ),
    ] {
        let rohan = Session::new();
        let mut s = Session::new();
        let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
        let bin = s.root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let releases = s.root.join(format!("releases/download/v{}", env!("CARGO_PKG_VERSION")));
        std::fs::create_dir_all(&releases).unwrap();
        std::fs::write(releases.join("windows.zip"), b"windows test build").unwrap();
        std::fs::write(
            releases.join("manifest.json"),
            json!({
                "version": env!("CARGO_PKG_VERSION"), "generation": 1,
                "targets": {"windows-x86_64": {
                    "url": format!("file://{}/windows.zip", releases.display()),
                    "sha256": "2ab258378fc8f9fb3de76603fe051843b98403eb35246087e05a6912ab85b88d"
                }}
            })
            .to_string(),
        )
        .unwrap();
        let wrapper = bin.join("ssh");
        std::fs::write(&wrapper, format!(r#"#!/bin/sh
case "$2" in
  sh\ *) cat >&2 <<'ERROR'
{sh_error}
ERROR
    exit {sh_code};;
  'uname -sm') [ -n '{uname}' ] || {{ echo '無法辨識 uname' >&2; exit 1; }}; echo '{uname}'; exit 0;;
  'cmd /d /c "echo h0x-core-windows"') echo h0x-core-windows; exit 0;;
  powershell\ *) [ -f '{root}/copied' ] || exit 1; touch '{root}/installed'; exit 0;;
  *--version) echo 'h0x-core test'; exit 0;;
esac
if [ ! -f '{root}/installed' ]; then
  case "$2" in
    'cmd /d /c '*"if exist "*"h0x-core is not installed here"*"exit /b 127"*) echo 'h0x-core is not installed here' >&2; exit 127;;
  esac
  echo '{missing_error}' >&2
  exit 1
fi
exec {ssh} rohan '{core} connect'
"#, root = s.root.display(), core = rohan.bin.display())).unwrap();
        let scp = bin.join("scp");
        std::fs::write(
            &scp,
            format!(
                r#"#!/bin/sh
for arg do
  case "$arg" in
    */h0x-core-windows-x86_64.zip) [ "$(cat "$arg")" = 'windows test build' ] || exit 1; zip=yes;;
    */h0x-core-install.ps1) [ -s "$arg" ] || exit 1; script=yes;;
  esac
done
[ "$zip:$script" = yes:yes ] || exit 1
touch '{root}/copied'
"#,
                root = s.root.display()
            ),
        )
        .unwrap();
        for file in [&wrapper, &scp] {
            std::fs::set_permissions(file, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        s.env.push(("PATH".into(), format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())));
        s.env.push(("H0X_CORE_SSH".into(), wrapper.display().to_string()));
        s.env.push(("H0X_CORE_RELEASES_URL".into(), format!("file://{}", s.root.join("releases").display())));
        let (_, missing) = s.err(&["--json", "machine", "add", "windows-msys"]);
        assert_eq!(missing["error"]["kind"], "h0x_core_missing", "{missing}");
        let added = s.json(&["machine", "add", "windows-msys", "--install"]);
        assert_eq!(added["id"], rohan.json(&["server", "status"])["core"]["id"], "{added}");
        assert!(s.root.join("installed").exists(), "the native installer ran");
        s.json(&["machine", "rm", "windows-msys"]);
    }
}

#[test]
fn a_failed_windows_probe_keeps_the_original_posix_error() {
    let mut s = Session::new();
    let wrapper = s.root.join("closed-ssh");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\ncase \"$2\" in sh\\ *) exit 0;; esac\necho 'Windows retry error' >&2; exit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push(("H0X_CORE_SSH".into(), wrapper.display().to_string()));
    let (_, error) = s.err(&["--json", "machine", "add", "posix"]);
    assert_eq!(error["error"]["kind"], "unreachable", "{error}");
    assert!(error["error"]["message"].as_str().unwrap().ends_with("the connection closed"), "{error}");
    assert!(!error.to_string().contains("Windows retry error"), "{error}");
}

#[test]
fn a_machine_shows_the_version_its_line_last_saw() {
    // Updated there since it was added (h0x-core machine update, or by hand).
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    s.core(&["server", "stop"]);
    let saved = s.root.join("state/h0x-core/test/machines.json");
    let stale = std::fs::read_to_string(&saved).unwrap().replace(env!("CARGO_PKG_VERSION"), "0.0.1");
    std::fs::write(&saved, stale).unwrap();
    wait_until("version refreshed", || {
        s.json(&["machine", "ls"])["machines"][0]["version"] == env!("CARGO_PKG_VERSION")
    });
}

#[test]
fn another_session_on_the_same_box_is_another_machine() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    let first = s.json(&["machine", "add", "rohan"]);
    let other = s.json(&["machine", "add", "rohan", "--session", "scratch", "--name", "rohan-scratch"]);
    s.json(&["machine", "rm", "rohan-scratch"]); // else its line starts that core again
    // A dial already on its way when the machine was removed can still start
    // that core (the fake ssh's `h0x-core connect` outlives it): stop until none comes back.
    let stop = || {
        let out = rohan.cmd().env("H0X_CORE_SESSION", "scratch").args(["server", "stop"]).output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["stopped"] == true
    };
    wait_until("no scratch core comes back", || {
        stop();
        std::thread::sleep(std::time::Duration::from_millis(300));
        !stop()
    });
    assert_ne!(other["id"], first["id"]);
    assert_eq!(other["session"], "scratch");
}

#[test]
fn interactive_add_uses_the_same_ssh_target_for_login_and_install() {
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/h0x-core");
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("bare", &bare)]);
    let wrapper =
        executable(&s, &format!("#!/bin/sh\n[ \"$1\" = ssh://can@bare:2222 ] || exit 255\nexec {ssh} \"$@\"\n"));
    s.env.push(("H0X_CORE_SSH".into(), wrapper));
    let t = run(&s, &["sh", "-c", &format!("{BIN} machine add can@bare:2222 --install; echo added-$?; sleep 100")]);
    wait_until("interactive add finished", || text(&s, &t).contains("added-"));
    let screen = text(&s, &t);
    assert!(screen.contains("added-0"), "{screen}");
    assert_eq!(s.json(&["machine", "ls"])["machines"][0]["target"], "ssh://can@bare:2222");
    bare.bin = bare.root.join(".local/bin/h0x-core");
    assert!(bare.bin.exists(), "installed through the normalized target");
}

#[test]
fn a_box_that_asks_for_a_code_is_added_from_a_terminal() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let attempts = s.root.join("ssh-attempts");
    let wrapper = executable(&s, &format!("#!/bin/sh\necho dial >> {}\nexec {ssh} \"$@\"\n", attempts.display()));
    s.env.push(("H0X_CORE_SSH".into(), wrapper));
    s.env.push(("H0X_CORE_RECONNECT_MS".into(), "100".into()));
    let (_, piped) = s.err(&["--json", "machine", "add", "otp-rohan"]);
    assert_eq!(piped["error"]["kind"], "needs_login", "{piped}");

    let t = run(&s, &["sh", "-c", &format!("{BIN} machine add otp-rohan; echo added-$?; sleep 100")]);
    wait_until("the code prompt", || text(&s, &t).contains("Verification code:"));
    s.json(&["send", &t, "123456"]);
    wait_until("added", || text(&s, &t).contains("added-0"));
    assert_eq!(s.json(&["machine", "ls"])["machines"][0]["name"], "otp-rohan");

    // The login lapses and the line drops: the line waits for a person.
    // (Connected first: the line's first dial is what starts h0x-core there.)
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::remove_file(s.root.join("otp-ok")).unwrap();
    rohan.core(&["server", "restart"]);
    wait_until("needs login", || s.json(&["machine", "ls"])["machines"][0]["state"] == "needs_login");
    let before = std::fs::read_to_string(&attempts).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert_eq!(std::fs::read_to_string(&attempts).unwrap(), before, "authentication must not retry rapidly");
    let t = run(&s, &["sh", "-c", &format!("{BIN} machine login otp-rohan; sleep 100")]);
    wait_until("the code prompt", || text(&s, &t).contains("Verification code:"));
    s.json(&["send", &t, "123456"]);
    wait_until("the line back at once", || text(&s, &t).contains("logged in to otp-rohan: connected"));
}

#[test]
fn a_login_after_which_the_machine_still_does_not_answer_is_an_error() {
    let rohan = Session::new();
    let mut s = Session::new();
    let (_, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    let down = s.root.join("down");
    // The login itself (`exit`) goes through, the line to the core does not.
    let wrapper = executable(
        &s,
        &format!(
            "#!/bin/sh\nif [ -e {} ]; then case \"$*\" in *exit) exit 0;; *) echo no route >&2; exit 255;; esac; fi\nexec {ssh} \"$@\"\n",
            down.display()
        ),
    );
    s.env.push(("H0X_CORE_SSH".into(), wrapper));
    s.json(&["machine", "add", "rohan"]);
    std::fs::write(&down, "").unwrap();
    s.core(&["server", "restart"]);
    let login = |s: &Session| {
        let t = run(s, &["sh", "-c", &format!("{BIN} machine login rohan; echo code-$?; sleep 100")]);
        wait_until("the login answered", || text(s, &t).contains("code-"));
        text(s, &t)
    };
    let screen = login(&s);
    assert!(!screen.contains("code-0") && !screen.contains("logged in"), "{screen}");
    std::fs::remove_file(&down).unwrap();
    let screen = login(&s);
    assert!(screen.contains("code-0") && screen.contains("logged in to rohan: connected"), "{screen}");
}

#[test]
fn a_box_without_hc_gets_this_one_when_you_say_yes() {
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/h0x-core"); // nothing there: no h0x-core on that box
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("bare", &bare)]));
    let (_, piped) = s.err(&["--json", "machine", "add", "bare"]);
    assert_eq!(piped["error"]["kind"], "h0x_core_missing");
    assert!(piped["error"]["hint"].as_str().unwrap().contains("in a terminal"), "{piped}");

    let t = run(&s, &["sh", "-c", &format!("{BIN} machine add bare; echo added-$?; sleep 100")]);
    wait_until("the offer", || text(&s, &t).contains("[Y/n]"));
    s.json(&["send", &t, "y"]);
    wait_until("added", || text(&s, &t).contains("added-0"));
    bare.bin = bare.root.join(".local/bin/h0x-core");
    assert!(bare.bin.exists(), "installed");
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");

    let before = bare.json(&["server", "status"])["pid"].clone();
    let updated = s.json(&["machine", "update", "bare"]);
    assert!(updated["version"].as_str().is_some_and(|v| v.starts_with("h0x-core ")), "{updated}");
    assert_ne!(bare.json(&["server", "status"])["pid"], before, "its core restarted on the new binary");
    wait_until("connected again", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
}

#[test]
fn a_machine_reached_through_any_command_works_like_one_over_ssh() {
    let rohan = Session::new();
    let mut bare = Session::new();
    bare.bin = bare.root.join("bin/h0x-core"); // no h0x-core there
    let s = Session::new();
    // The fake ssh stands in for a provider's own command; h0x-core's ssh is not involved.
    let (_, command) = fake_ssh(&s, &[("rohan", &rohan), ("bare", &bare)]);
    let via = format!("{command} rohan");
    let (_, nameless) = s.err(&["--json", "machine", "add", "--via", &via]);
    assert_eq!(nameless["error"]["kind"], "invalid_params", "{nameless}");

    let added = s.json(&["machine", "add", "--via", &via, "--name", "box", "--temp"]);
    let reach = |m: &serde_json::Value| (m["target"].clone(), m["via"].clone(), m["temporary"].clone());
    assert_eq!(reach(&added), (json!(via), json!(true), json!(true)), "{added}");
    let out = s.core(&["exec", "--on", "box", "echo", "hi there"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hi there\n");
    s.core(&["server", "restart"]);
    wait_until("back, as it was", || {
        let m = s.json(&["machine", "ls"])["machines"][0].clone();
        m["state"] == "connected" && reach(&m) == reach(&added)
    });

    // Some connection wrappers collapse all remote failures to exit code 1.
    // A box without h0x-core still gets this one through that command; --install approves the copy.
    let bare_via = format!("f() {{ {command} bare \"$@\" || exit 1; }}; f");
    let (_, missing) = s.err(&["--json", "machine", "add", "--via", &bare_via, "--name", "bare"]);
    assert_eq!(missing["error"]["kind"], "h0x_core_missing", "{missing}");
    s.json(&["machine", "add", "--via", &bare_via, "--name", "bare", "--install"]);
    bare.bin = bare.root.join(".local/bin/h0x-core"); // so it is stopped at the end
    assert!(bare.bin.exists());
    s.json(&["machine", "rm", "box"]);
}

#[test]
fn a_login_banner_does_not_get_in_the_way() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "noisy-rohan"]);
}

#[test]
fn adding_says_what_went_wrong_and_saves_nothing() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan), ("self", &s)]));
    s.json(&["machine", "add", "rohan"]);
    let kind = |args: &[&str]| s.err(&[&["--json", "machine"], args].concat()).1["error"]["kind"].clone();

    assert_eq!(kind(&["add", "nohc"]), "h0x_core_missing");
    let (_, down) = s.err(&["--json", "machine", "add", "down"]);
    assert_eq!(down["error"]["kind"], "unreachable");
    assert!(down["error"]["message"].as_str().unwrap().contains("Could not resolve"), "{down}");
    assert_eq!(kind(&["add", "self"]), "invalid_params");
    assert_eq!(kind(&["add", "rohan"]), "already_added");
    assert_eq!(kind(&["add", "rohan", "--name", "again"]), "already_added");
    // The same core reached at another address: a copy of rohan's disk.
    let (_, copy) = s.err(&["--json", "machine", "add", "can@rohan-copy", "--name", "copy"]);
    assert!(copy["error"]["message"].as_str().unwrap().contains("looks like a copy of rohan"), "{copy}");
    for bad in ["Rohan", "t7", "a b", "-x", ""] {
        assert_eq!(kind(&["add", "rohan", &format!("--name={bad}")]), "invalid_params", "{bad:?}");
    }
    assert_eq!(kind(&["rename", "nope", "x"]), "machine_unknown");
    assert_eq!(kind(&["rm", "nope"]), "machine_unknown");
    assert_eq!(s.json(&["machine", "ls"])["machines"].as_array().unwrap().len(), 1);
}

#[test]
fn the_id_of_another_core_is_shown_clean_and_cut_to_80_characters() {
    let s = Session::new();
    let answer = |id: &str| {
        json!({"jsonrpc": "2.0", "id": 1, "result": {"version": "0.0.1", "core": {"id": id, "name": "away"}}})
            .to_string()
    };
    let at = |name: &str| s.root.join(name).display().to_string();
    // Each dial is met like by an older core: it refuses `secure`, then answers hello.
    let older = json!({"id": 0, "error": {"data": {"kind": "unknown_method"}}});
    std::fs::write(at("first"), format!("{older}\n{}\n", answer("away-id"))).unwrap();
    let other = answer(&format!("a\u{202e}b\u{9b}{}", "x".repeat(200)));
    std::fs::write(at("later"), format!("{older}\n{other}\n")).unwrap();
    // The first dial adds the machine; every later one meets another core.
    std::fs::write(
        at("dial"),
        format!("if [ -e {0} ]; then cat {1}; else : > {0}; cat {2}; fi\n", at("added"), at("later"), at("first")),
    )
    .unwrap();
    s.json(&["machine", "add", "--via", &format!("sh {} #", at("dial")), "--name", "box"]);
    let want = format!("a different core answers there (\"ab{})", "x".repeat(77));
    let mut why = json!(null);
    wait_until("the other core is noticed", || {
        why = s.json(&["machine", "ls"])["machines"][0]["why"].clone();
        !why.is_null()
    });
    assert_eq!(why, want);
}

/// Stands between two cores. Keeps what passes in `up.<number>.<pid>` and `down.<number>.<pid>`, a pair per dial.
/// The file `mode` says what it does from its next dial on: `older` (the core there does not know `secure`),
/// `answer` or `record` (one bit changed in the answer to `secure`, or in every record after it), `hold` (keeps
/// the answer back). The file `flip` changes one bit in the next record.
const RELAY: &str = r#"
import os, subprocess, sys, threading, time
root, ssh = sys.argv[1], sys.argv[2]
path = lambda name: os.path.join(root, name)
mode = open(path("mode")).read() if os.path.exists(path("mode")) else ""
name = "%04d.%d" % (sum(f.startswith("up.") for f in os.listdir(root)), os.getpid())
down = open(path("down." + name), "wb", 0)
up = open(path("up." + name), "wb", 0)
there = subprocess.Popen([ssh] + sys.argv[3:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def upward():
    try:
        data = sys.stdin.buffer.readline()
        up.write(data)
        if mode == "older":
            data = data.replace(b'"secure"', b'"older"')
        while data:
            there.stdin.write(data)
            there.stdin.flush()
            data = sys.stdin.buffer.read1(65536)
            up.write(data)
        there.stdin.close()
    except OSError:
        pass
def downward(data):
    down.write(data)
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()
def changed(data, at):
    return data[:at] + bytes([data[at] ^ 1]) + data[at + 1:]
threading.Thread(target=upward, daemon=True).start()
try:
    answer = there.stdout.readline()
    while mode == "hold":
        time.sleep(0.05)
    downward(changed(answer, len(answer) // 2) if mode == "answer" else answer)
    while mode == "older" and (data := there.stdout.read1(65536)):
        downward(data)
    while head := there.stdout.read(4):
        record = there.stdout.read(int.from_bytes(head, "big"))
        flip = os.path.exists(path("flip"))
        if record and (flip or mode == "record"):
            record = changed(record, 0)
        if flip:
            os.remove(path("flip"))
        downward(head + record)
except OSError:
    pass
os._exit(there.wait())
"#;

/// `rohan` as `s` reaches it through `RELAY`.
fn relayed(s: &mut Session, rohan: &Session) {
    let (var, ssh) = fake_ssh(s, &[("rohan", rohan)]);
    let relay = s.root.join("relay.py");
    std::fs::write(&relay, RELAY).unwrap();
    let ssh =
        executable(s, &format!("#!/bin/sh\nexec python3 {} {} {ssh} \"$@\"\n", relay.display(), s.root.display()));
    s.env.push((var, ssh));
    s.env.push(("H0X_CORE_RECONNECT_MS".into(), "100".into()));
}

fn mode(s: &Session, mode: &str) {
    std::fs::write(s.root.join("mode"), mode).unwrap();
}

struct Dial {
    pid: i64,
    up: Vec<u8>,
    down: Vec<u8>,
}

/// The dials so far, in order.
fn dials(s: &Session) -> Vec<Dial> {
    let entries = std::fs::read_dir(&s.root).unwrap();
    let mut names: Vec<String> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.retain(|name| name.starts_with("up."));
    names.sort();
    let dial = |name: &String| Dial {
        pid: name.rsplit_once('.').unwrap().1.parse().unwrap(),
        up: std::fs::read(s.root.join(name)).unwrap(),
        down: std::fs::read(s.root.join(name.replacen("up", "down", 1))).unwrap(),
    };
    names.iter().map(dial).collect()
}

/// Every dial from the `from`th on was sent the `secure` line and nothing after it.
fn only_secure_was_sent(s: &Session, from: usize) {
    let dials = dials(s);
    assert!(dials[from..].iter().any(|d| !d.up.is_empty()), "no dial");
    for d in &dials[from..] {
        // Empty: that dial has only begun.
        let one_line = d.up.is_empty() || d.up.iter().position(|b| *b == b'\n') == Some(d.up.len() - 1);
        assert!(one_line, "{}", String::from_utf8_lossy(&d.up));
    }
}

fn has(bytes: &[u8], text: &str) -> bool {
    bytes.windows(text.len()).any(|w| w == text.as_bytes())
}

/// The only machine `s` has, as `machine ls` shows it.
fn machine(s: &Session) -> Value {
    let list = s.json(&["machine", "ls"]);
    assert_eq!(list["machines"].as_array().unwrap().len(), 1, "{list}");
    list["machines"][0].clone()
}

fn connected(s: &Session, encryption: &str) {
    wait_until(&format!("connected with {encryption}"), || {
        let m = machine(s);
        assert_eq!(m.get("encryption").is_some(), m["state"] == "connected", "only while connected: {m}");
        m["encryption"] == encryption
    });
}

/// Waits until the machine is down for a reason with `text`; that reason.
fn refused(s: &Session, text: &str) -> String {
    let mut why = String::new();
    wait_until(text, || {
        let m = machine(s);
        why = m["why"].as_str().unwrap_or_default().into();
        why.contains(text) && m["state"] == "unreachable" && m.get("encryption").is_none()
    });
    why
}

fn saved_machines(s: &Session) -> Value {
    serde_json::from_slice(&std::fs::read(s.root.join("state/h0x-core/test/machines.json")).unwrap()).unwrap()
}

#[test]
fn two_new_cores_encrypt_all_between_them_and_keep_the_key_over_a_restart_and_a_rename() {
    let rohan = Session::new();
    let mut s = Session::new();
    relayed(&mut s, &rohan);
    let key = s.json(&["machine", "add", "can@rohan"])["line_key"].clone();
    assert!(key.as_str().is_some_and(|key| !key.is_empty()), "{key}");
    connected(&s, "quantum-safe");
    assert_eq!((&machine(&s)["line_key"], &saved_machines(&s)[0]["line_key"]), (&key, &key));

    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo mark-start; while read l; do echo mark-$l; done"]);
    s.json(&["send", &t, "before"]);
    wait_until("typed there", || text(&s, &t).contains("mark-before"));
    let content = "mark-file ".repeat(5000);
    let file = s.root.join("sent.txt");
    std::fs::write(&file, &content).unwrap();
    let there = s.json(&["put", &t, file.to_str().unwrap()])["path"].as_str().unwrap().to_string();
    assert_eq!(std::fs::read_to_string(&there).unwrap(), content);
    let back = s.core(&["exec", "--on", "rohan", "cat", &there]);
    assert!(back.stdout == content.as_bytes(), "{}", String::from_utf8_lossy(&back.stderr));

    let pid = get(&s, &t)["pid"].clone();
    touch(&s, "down");
    rohan.core(&["server", "restart"]);
    refused(&s, "Connection refused");
    assert_eq!(machine(&s)["line_key"], key);
    std::fs::remove_file(s.root.join("down")).unwrap();
    connected(&s, "quantum-safe");
    assert_eq!((&get(&s, &t)["pid"], &machine(&s)["line_key"]), (&pid, &key), "the same program and key");
    s.json(&["send", &t, "after"]);
    wait_until("typed there again", || text(&s, &t).contains("mark-after"));

    s.json(&["machine", "rename", "rohan", "vps"]);
    assert_eq!((&machine(&s)["line_key"], &saved_machines(&s)[0]["line_key"]), (&key, &key));

    // The first line of each direction sets the layer up; the rest is unreadable.
    let mut read = 0;
    for d in dials(&s) {
        for (way, bytes) in [("up", &d.up), ("down", &d.down)] {
            let end = bytes.iter().position(|b| *b == b'\n').map_or(bytes.len(), |at| at + 1);
            let (first, rest) = bytes.split_at(end);
            assert!(first.is_empty() || has(first, "hello"), "{way}: {}", String::from_utf8_lossy(first));
            for plain in ["jsonrpc", "\"method\"", "\"result\"", "mark-", "sent.txt"] {
                assert!(!has(rest, plain), "{way}: {plain} in the clear");
            }
            read += rest.len();
        }
    }
    assert!(read > 2 * content.len(), "the file passed there and back: {read}");
}

#[test]
fn an_older_core_there_works_through_ssh_alone_until_it_has_shown_a_key() {
    let rohan = Session::new();
    let mut s = Session::new();
    relayed(&mut s, &rohan);
    mode(&s, "older");
    let added = s.json(&["machine", "add", "rohan"]);
    assert!(added.get("line_key").is_none(), "{added}");
    connected(&s, "ssh");
    let out = s.core(&["exec", "--on", "rohan", "echo", "works"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "works\n");
    assert!(machine(&s).get("line_key").is_none());
    assert!(saved_machines(&s)[0].get("line_key").is_none());
    let line = dials(&s).pop().unwrap();
    assert!(has(&line.up, "events.subscribe") && has(&line.down, "\"result\""), "readable outside our layer");

    // Updated there. The list saved here has no key yet.
    mode(&s, "");
    s.core(&["server", "restart"]);
    connected(&s, "quantum-safe");
    let key = machine(&s)["line_key"].clone();
    assert!(key.is_string(), "learnt at the next dial");
    assert_eq!(saved_machines(&s)[0]["line_key"], key);

    // From now on the layer is never left out.
    let before = dials(&s).len();
    mode(&s, "older");
    rohan.core(&["server", "restart"]);
    let why = refused(&s, "rohan runs an older h0x-core without the encryption used before");
    assert!(why.contains("`h0x-core machine update rohan`"), "{why}");
    only_secure_was_sent(&s, before);
    assert_eq!(saved_machines(&s)[0]["line_key"], key);
    mode(&s, "");
    connected(&s, "quantum-safe");
    assert_eq!(machine(&s)["line_key"], key);
}

#[test]
fn a_key_that_cannot_be_saved_is_not_shown_and_is_learnt_again_at_the_next_dial() {
    let rohan = Session::new();
    let mut s = Session::new();
    relayed(&mut s, &rohan);
    mode(&s, "older");
    s.json(&["machine", "add", "rohan"]);
    connected(&s, "ssh");
    let before = saved_machines(&s);

    // A folder where the list is written first: that fails for every user, and only for this file.
    let blocked = s.root.join("state/h0x-core/test/machines.tmp");
    std::fs::create_dir(&blocked).unwrap();
    mode(&s, "");
    rohan.core(&["server", "restart"]);
    connected(&s, "quantum-safe");
    assert!(machine(&s).get("line_key").is_none(), "{}", machine(&s));
    assert_eq!(saved_machines(&s), before);
    let out = s.core(&["exec", "--on", "rohan", "echo", "works"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "works\n");

    std::fs::remove_dir(&blocked).unwrap();
    rohan.core(&["server", "restart"]);
    wait_until("the key is learnt", || machine(&s)["line_key"].is_string());
    assert_eq!(saved_machines(&s)[0]["line_key"], machine(&s)["line_key"]);
    connected(&s, "quantum-safe");
}

#[test]
fn a_computer_with_another_key_is_refused_until_it_is_added_again() {
    let rohan = Session::new();
    let mut s = Session::new();
    relayed(&mut s, &rohan);
    s.json(&["machine", "add", "can@rohan", "--name", "box", "--session", "test"]);
    connected(&s, "quantum-safe");
    let key = machine(&s)["line_key"].clone();

    let before = dials(&s).len();
    let key_file = rohan.root.join("state/h0x-core/test/line.key");
    std::fs::remove_file(&key_file).unwrap();
    rohan.core(&["server", "restart"]);
    let why = refused(&s, "box has another key than before, so it was not connected");
    only_secure_was_sent(&s, before);
    assert_eq!((&machine(&s)["line_key"], &saved_machines(&s)[0]["line_key"]), (&key, &key));
    let steps: Vec<&str> = why.split('`').skip(1).step_by(2).collect();
    assert_eq!(steps, ["h0x-core machine rm box", "h0x-core machine add can@rohan --name box --session test"]);
    for step in steps {
        s.json(&step.split(' ').skip(1).collect::<Vec<_>>());
    }
    connected(&s, "quantum-safe");
    let new_key = machine(&s)["line_key"].clone();
    assert!(new_key.is_string() && new_key != key, "{new_key}");

    // A damaged key file there says so here, and is never a reason to go on without the layer.
    let before = dials(&s).len();
    std::fs::write(&key_file, "damaged").unwrap();
    rohan.core(&["server", "restart"]);
    let why = refused(&s, "the key file is damaged");
    assert!(why.contains(&key_file.display().to_string()) && why.contains("delete it to make a new key"), "{why}");
    s.json(&["machine", "rm", "box"]);
    let (_, error) = s.err(&["--json", "machine", "add", "can@rohan"]);
    assert_eq!(error["error"]["kind"], "secure_failed", "{error}");
    assert!(error["error"]["message"].as_str().unwrap().contains("the key file is damaged"), "{error}");
    only_secure_was_sent(&s, before);
    assert_eq!(saved_machines(&s), json!([]));
    assert_eq!(std::fs::read(&key_file).unwrap(), b"damaged");
}

#[test]
fn a_changed_byte_on_the_way_never_connects_and_a_later_one_dials_again() {
    let rohan = Session::new();
    let mut s = Session::new();
    relayed(&mut s, &rohan);
    for changed in ["answer", "record"] {
        mode(&s, changed);
        let (_, error) = s.err(&["--json", "machine", "add", "rohan"]);
        assert!(["secure_failed", "unreachable"].contains(&error["error"]["kind"].as_str().unwrap()), "{error}");
        assert!(!error["error"]["message"].as_str().unwrap().is_empty(), "{error}");
        assert_eq!(s.json(&["machine", "ls"])["machines"], json!([]), "{changed}");
    }

    // Added without the layer: a first record that does not open teaches no key.
    mode(&s, "older");
    s.json(&["machine", "add", "rohan"]);
    connected(&s, "ssh");
    mode(&s, "record");
    rohan.core(&["server", "restart"]);
    refused(&s, "the encrypted connection could not be opened");
    assert!(machine(&s).get("line_key").is_none());
    assert!(saved_machines(&s)[0].get("line_key").is_none());
    mode(&s, "");
    connected(&s, "quantum-safe");

    let core = s.json(&["server", "status"])["pid"].clone();
    let key = machine(&s)["line_key"].clone();
    let t = run(&s, &["--on", "rohan", "sleep", "100"]);
    let pid = get(&s, &t)["pid"].clone();
    let before = dials(&s).len();
    touch(&s, "flip");
    // Its answer is the changed record, unless an event passes before it.
    s.core(&["exec", "--on", "rohan", "true"]);
    wait_until("another dial", || dials(&s).len() > before);
    connected(&s, "quantum-safe");
    assert_eq!((&get(&s, &t)["pid"], &machine(&s)["line_key"]), (&pid, &key));
    assert_eq!(s.json(&["server", "status"])["pid"], core, "the core here went on");
}

#[test]
fn a_computer_removed_while_it_is_dialed_leaves_no_key_and_no_process() {
    let rohan = Session::new();
    let mut s = Session::new();
    relayed(&mut s, &rohan);
    mode(&s, "older");
    s.json(&["machine", "add", "rohan"]);
    connected(&s, "ssh");

    // A dial that would learn the key, stopped just before.
    let before = dials(&s).len();
    mode(&s, "hold");
    rohan.core(&["server", "restart"]);
    wait_until("the dial is on its way", || dials(&s).get(before).is_some_and(|d| !d.up.is_empty()));
    let dial = dials(&s)[before].pid;
    assert!(pid_alive(dial));
    s.json(&["machine", "rm", "rohan"]);
    assert_eq!(saved_machines(&s), json!([]));
    mode(&s, "older");
    s.json(&["machine", "add", "rohan"]);
    connected(&s, "ssh");
    wait_until("the old dial's process is gone", || !pid_alive(dial));
    assert!(machine(&s).get("line_key").is_none());
    assert!(saved_machines(&s)[0].get("line_key").is_none());
}

/// What ssh writes to stderr at `LogLevel=DEBUG1` until it is logged in.
fn ssh_says(kex: &str) -> String {
    format!(
        "debug1: Connecting to 192.0.2.7 [192.0.2.7] port 22.\ndebug1: kex: algorithm: {kex}\n\
         Authenticated to 192.0.2.7 ([192.0.2.7]:22) using \"publickey\".\ndebug1: pledge: fork\n"
    )
}

/// `command` with the file `said` written to stderr first; it stops there while the file `broken` exists.
fn speaking(s: &Session, command: &str) -> String {
    let root = s.root.display();
    std::fs::write(s.root.join("said"), "").unwrap();
    executable(s, &format!("#!/bin/sh\ncat {root}/said >&2\n[ -e {root}/broken ] && exit 255\nexec {command} \"$@\"\n"))
}

/// Waits until the only machine is connected with `encryption` over `kex`. The text of
/// `machine ls` is checked in src/cli/output.rs: piped stdout is JSON.
fn connected_over(s: &Session, encryption: &str, kex: Option<&str>) {
    wait_until(&format!("connected with {encryption} over {kex:?}"), || {
        let m = machine(s);
        m["state"] == "connected"
            && m["encryption"] == encryption
            && m.get("ssh_kex").map(|name| name.as_str().unwrap()) == kex
    });
}

#[test]
fn the_key_exchange_of_ssh_is_shown_for_as_long_as_its_connection_lasts() {
    let rohan = Session::new();
    let mut s = Session::new();
    relayed(&mut s, &rohan);
    let ssh = s.env.iter().position(|(name, _)| name == "H0X_CORE_SSH").unwrap();
    s.env[ssh].1 = speaking(&s, &s.env[ssh].1);
    let says = |text: &str| std::fs::write(s.root.join("said"), text).unwrap();

    mode(&s, "older");
    s.json(&["machine", "add", "rohan"]);
    connected_over(&s, "ssh", None);

    mode(&s, "");
    says(&ssh_says("mlkem768x25519-sha256"));
    rohan.core(&["server", "restart"]);
    connected_over(&s, "quantum-safe", Some("mlkem768x25519-sha256"));

    says(&ssh_says("curve25519-sha256"));
    touch(&s, "down");
    rohan.core(&["server", "restart"]);
    let why = refused(&s, "Connection refused");
    assert!(!why.contains("debug1"), "{why}");
    assert!(machine(&s).get("ssh_kex").is_none(), "{}", machine(&s));
    std::fs::remove_file(s.root.join("down")).unwrap();
    connected_over(&s, "quantum-safe", Some("curve25519-sha256"));
}

#[test]
fn nothing_a_connection_command_says_is_taken_for_ssh() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(("H0X_CORE_RECONNECT_MS".into(), "100".into()));
    let (_, command) = fake_ssh(&s, &[("rohan", &rohan)]);
    let via = format!("{} rohan", speaking(&s, &command));
    std::fs::write(s.root.join("said"), ssh_says("mlkem768x25519-sha256") + "debug1: tunnel closed\n").unwrap();
    s.json(&["machine", "add", "--via", &via, "--name", "box"]);
    connected_over(&s, "quantum-safe", None);

    touch(&s, "broken");
    rohan.core(&["server", "restart"]);
    let why = refused(&s, "debug1: tunnel closed");
    assert!(why.ends_with(": debug1: tunnel closed"), "{why}");
}

#[test]
#[ignore = "set H0X_CORE_OLD_CORE to a released h0x-core binary without the encryption layer"]
fn a_released_core_works_in_both_directions_and_shares_its_key_once_updated() {
    let old = std::env::var("H0X_CORE_OLD_CORE").expect("H0X_CORE_OLD_CORE");
    let hears = |s: &Session| {
        let out = s.core(&["exec", "--on", "rohan", "echo", "works"]);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "works\n", "{}", String::from_utf8_lossy(&out.stderr));
    };
    let mut rohan = Session::new();
    rohan.bin = old.clone().into();
    let mut s = Session::new();
    let (var, ssh) = fake_ssh(&s, &[("rohan", &rohan)]);
    s.env.push((var, ssh.clone()));
    s.env.push(("H0X_CORE_RECONNECT_MS".into(), "100".into()));
    let added = s.json(&["machine", "add", "rohan"]);
    assert!(added.get("line_key").is_none(), "{added}");
    connected(&s, "ssh");
    hears(&s);

    rohan.bin = BIN.into();
    let _ = fake_ssh(&s, &[("rohan", &rohan)]);
    rohan.core(&["server", "restart"]);
    connected(&s, "quantum-safe");
    assert!(saved_machines(&s)[0]["line_key"].is_string());
    hears(&s);

    // The older core here reads the list with the key, and dials without `secure`.
    s.core(&["server", "stop"]);
    s.bin = old.into();
    // A released core knows no `H0X_CORE_SSH`: it finds the stand-in as `ssh`, with ssh's options.
    let bin = s.root.join("ssh-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script =
        executable(&s, &format!("#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec {ssh} \"$@\"\n"));
    std::fs::rename(script, bin.join("ssh")).unwrap();
    s.env.push(("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())));
    wait_until("connected by the older core", || machine(&s)["state"] == "connected");
    hears(&s);
}
