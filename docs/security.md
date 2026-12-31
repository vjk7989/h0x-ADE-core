# Security and trust

Core runs commands with your account's access. It is not a sandbox or a permission broker for agents.
Anyone who can connect to its API can run commands, read and change files, and control its terminals with that access.

[Back to the README](../README.md) · [API](../schema/README.md) · [Report a vulnerability](../SECURITY.md)

## What runs

The CLI starts a background core when it needs one.
Holder processes own the terminals so a core restart or update can leave programs running.
Programs run as the account that runs core, with its filesystem and network access.
Templates are shell commands and opening instructions, not isolation rules.

Do not run core as root or as an administrator unless you intend to give its clients that access.
A status of blocked can prevent a normal send, but it is not an access boundary against another client.

## Remote control

Accounts paired through the bridge get full control of this machine from a chat service. See [bridge](bridge.md) for pairing, confirmations, the lock, redaction and the audit log.

## Who can connect

On Unix, core listens on a local Unix socket, not a public TCP port.
It creates its state and socket directories with mode 0700.
It does not repair permissions on directories that already exist.
Keep custom socket paths in directories only your account can enter.
There is no separate API password or per-client permission check.
Other programs running as your account are part of the trust boundary.

On Windows, core uses named pipes. Their access rules allow the current account and SYSTEM.
The integrity label prevents a lower-integrity process from controlling an elevated core.
State files use the filesystem's directory permissions; core does not install a separate Windows state-directory ACL.

Do not expose the socket or forward the raw API to people you would not trust with a shell on that machine.

## Sessions

The default session is named default.
Setting `H0X_CORE_SESSION` selects a separate core, terminals, and state directory:

```sh
H0X_CORE_SESSION=scratch h0x-core ls
```

Sessions are useful for tests and separate sets of work.
They are not security boundaries: another process under the same account can select the same session.
Config and templates are shared across sessions in the same config home.
Tests should also use scratch XDG directories so they do not touch your real state or config.

## Remote trust

SSH handles login, host keys, and encryption. Core carries its protocol through that connection.
A custom connection command must provide its own trust and transport guarantees.
Core adds its own encryption layer inside that connection when both computers have it.
It does not replace SSH and does not authenticate a remote user itself.
See [encryption between two computers](machines.md#encryption-between-two-computers).

Adding a machine gives local clients access to its h0x-core account's commands, files, and terminals.
Trust the destination, the SSH target, and any custom connection command.
Machine installation or update copies executable code there and restarts that session's core.
Forgetting a machine removes the connection here, not its remote programs or state.
See [machines](machines.md).

## State and endpoints

| Item | Default |
| --- | --- |
| Unix state | `~/.local/state/h0x-core/<session>/` |
| Unix config | `~/.config/h0x-core/config.toml` |
| Windows state | `%LOCALAPPDATA%\h0x-core\<session>\` |
| Windows config | `%APPDATA%\h0x-core\config.toml` |
| Templates | A templates directory beside the config file |

`XDG_STATE_HOME` and `XDG_CONFIG_HOME` override the state and config homes on both platforms.
On Unix, sockets live under `$XDG_RUNTIME_DIR/h0x-core/` when set.
Otherwise core uses `/run/user/<uid>/h0x-core/` if that runtime directory exists, then falls back to the session's state directory.
The client socket is named `<session>.sock`; holder sockets sit beside it.
On Windows, pipe names include the account name and session.

`H0X_CORE_SOCKET` overrides the client endpoint. Otherwise the socket setting in config can override it.
A custom endpoint does not move the state directory.
Keep Unix socket paths short; the OS limits their length.

State includes terminal records, saved screens and history, machine connections, peer records, and API documents.
Core and holder logs also live there. Treat the whole directory as private: terminal output and saved screens may contain secrets.
State is not encrypted by core. Removing state is destructive, not a way to stop running programs safely.

## Updates and signing

```sh
h0x-core update
h0x-core update --version 0.1.5
```

The version form means at least that version, not an exact downgrade.
Updates restart the core while holders keep the terminals running.
An update may also restart an older running core when the installed binary is already current.

Release installers and updates download a manifest and check the archive's SHA-256 against it.
The default release service is HTTPS at github.com/hyper-0x/h0x-ADE-Core-Releases/releases.
Releases are also signed with a minisign key, and h0x-core embeds the public key.
Updates download the manifest and the archive with their `.minisig` files and check both against that key.
If a signature is missing, bad or made for another file, the update fails and nothing is installed.

Windows release signing is conditional in the release workflow.
When the signing profile is configured, the workflow signs and verifies the executable with Azure Artifact Signing.
If the profile is unset, it publishes unsigned builds. Windows may block those builds.
Do not assume every downloaded build is signed.

`h0x-core update --from h0x-core-<target>.tar.gz` (or `.zip`) installs a release archive you already have.
Its `.minisig` must sit beside it (or be given with `--signature`) and must verify against the embedded release key for that file name; a bare binary is refused in release builds, and nothing is swapped on any failure.
`--check` only verifies. When an installed h0x-core does not answer in time, `install.sh` and `install.ps1` stop and change nothing. `install.sh` and `install.ps1` download the asset's `.minisig` and have the downloaded h0x-core check it before installing; that first check trusts the freshly downloaded binary itself (trust on first use, anchored in TLS to GitHub), and every later update is checked by the h0x-core already installed.
On Windows `install.ps1` locks an install folder outside your profile (no inherited rights; only you, SYSTEM and Administrators).

## Agent telemetry

Agent telemetry is off by default.
Set `telemetry = true` in `config.toml` to turn it on when the core starts.
The core then listens on 127.0.0.1 only, on a random port, for OTLP/HTTP JSON.
Terminals the core starts get Claude Code's telemetry settings for logs only, tagged `h0x.terminal`.
Prompt and response logging is never turned on, and any `OTEL_*` value you set yourself wins.
The core keeps counts per terminal, agent, model and session: requests, cost in USD and tokens.
The receiver takes only requests that carry the token the core puts in those terminals, and none sent by a web page.
They are saved in `agent-usage.json` in the state directory, at most 1000 rows.
It never stores email, account or organization ids, prompts or responses.
Nothing leaves your machine.
Read the counts with the `telemetry.stats` RPC.

## Action checks for Claude Code

Off by default. Set `guard = "on"` in `config.toml` to turn it on for the next
Claude Code session started from an h0x-core terminal. `"off"` or no setting
turns it off. If the value can't be read, the checks are on.

- Claude Code asks h0x-core before each action. Fixed rules on
  this computer decide: allow, ask you, or block. No AI decides, and nothing is
  sent anywhere.
- It asks or blocks for reading keys and logins, sending data out, publishing,
  destructive commands, installing packages, running downloaded scripts,
  setting something to run later, and changing the guard or Claude's hooks.
- If the check crashes, is missing or takes too long, Claude Code blocks the
  action. In a `claude -p` run nobody can answer, so an ask is a refusal.
- Your own rules go in `guard-rules.json` beside `config.toml`.
- A session that can't be checked still starts and prints a line that starts
  with "Hyper-0x: this Claude Code session is NOT checked", with the reason. It
  needs Claude Code 2.1.295 or later.

**It does not catch everything.** It reads the action, not what a program does
once it runs. In our last test with new, unseen attacks it caught about 6 in 10.
Known gaps include packages added to a manifest and then installed, installers
in a downloaded archive or cloned repository, `make` and `npm run` scripts,
commands run on another machine over `ssh`, and disguised commands. Commands
you type yourself with `!` are not checked. Use it as a helper, not as a wall.
