# Hyper-0x ADE core (h0x-core)

`h0x-core` is a headless terminal runtime for coding agents. It runs programs
and agents in terminals that stay alive after you leave; agents can start other
agents, send them work, and wait on them; you can attach to any terminal and
take over. It draws nothing: use it from your shell, an agent, or your own app.

## Install

Hyper-0x is in Beta: expect rough edges and breaking changes between releases.

### Linux and macOS

```sh
curl -fsSL https://github.com/hyper-0x/h0x-ADE-Core-Releases/releases/latest/download/install.sh | sh
```

This installs `h0x-core` into `~/.local/bin`; make sure that is on your PATH.

### Windows (PowerShell)

```powershell
irm https://github.com/hyper-0x/h0x-ADE-Core-Releases/releases/latest/download/install.ps1 | iex
```

This installs into `%LOCALAPPDATA%\Programs\h0x-core` and adds it to your PATH. No admin needed; open a new terminal afterwards. Templates and quoted shell commands need `sh` on PATH, such as Git for Windows provides.

### Manual download

Pick the file for your platform from the [latest release](https://github.com/hyper-0x/h0x-ADE-Core-Releases/releases/latest), unpack it and put `h0x-core` on your PATH:

| Platform | Asset |
|---|---|
| Linux x86_64 / aarch64 | `h0x-core-linux-x86_64.tar.gz` / `h0x-core-linux-aarch64.tar.gz` |
| macOS Intel / Apple Silicon | `h0x-core-macos-x86_64.tar.gz` / `h0x-core-macos-aarch64.tar.gz` |
| Windows x86_64 | `h0x-core-windows-x86_64.zip` |

Linux builds are static.

### Verify a download

Every release file has a [minisign](https://jedisct1.github.io/minisign/) signature beside it (`<file>.minisig`, same folder). The public key is:

```text
RWTEdqtOBn6VKQ/x9x3qWk/gIWUb/I1OlZXsTlHyrkp9Yq30qBki+tdt
```

```sh
base=https://github.com/hyper-0x/h0x-ADE-Core-Releases/releases/latest/download
curl -fsSLO $base/h0x-core-linux-x86_64.tar.gz
curl -fsSLO $base/h0x-core-linux-x86_64.tar.gz.minisig
minisign -Vm h0x-core-linux-x86_64.tar.gz -P RWTEdqtOBn6VKQ/x9x3qWk/gIWUb/I1OlZXsTlHyrkp9Yq30qBki+tdt
```

`h0x-core update` checks these signatures itself. Run it to update; running terminals keep running.

Updates and `h0x-core server restart` keep the environment the core started with;
stopping and starting takes a fresh one. The first update from 0.1.10 to the next
release uses the updater's environment once, because 0.1.10 cannot save it for the next core.
If saving fails, the restart still goes ahead with the launcher's environment.
Saved settings expire after three minutes and cannot carry over to another boot
on Linux or macOS. On Windows, a restart cut short by a fast reboot can reuse them
once. A plain SIGTERM keeps terminals and screens, but does not save settings.
The new launcher still chooses the session's location and, on macOS, whether it
starts from SSH or launchd.
See [security](docs/security.md) for the trust and signing details.

## Quick start

Check the install with `h0x-core --version`, then:

```sh
h0x-core run cargo test                  # stream output and wait for it
h0x-core run --bg --name web bun dev     # start it and return
h0x-core ls                              # see live terminals
h0x-core attach web                      # take over; Ctrl+\ detaches
h0x-core read web --lines 100            # read without attaching
```

Closing your viewer does not end the program. A waiting run checks in after
180 seconds by default, leaving the program running and printing the terminal's
address so you can read it or wait again.

For a terminal you want to keep even if its program is lost, use `h0x-core run --keep`.
Recovery starts a fresh shell, never reruns the task. A normal exit or an
explicit kill still ends it.

## Default shell

With no program, `h0x-core run --bg` starts the machine's shell: `$SHELL` (or
`/bin/sh`) on Unix, PowerShell 7 on Windows if available, else Windows PowerShell.
Override it in `~/.config/h0x-core/config.toml` (Windows:
`%APPDATA%\h0x-core\config.toml`):

```toml
shell = ["nu"]
```

The list is an executable followed by separate arguments. Changes apply to the
next new shell or recovery; running terminals keep their behavior.

## Agents run agents

Give an agent `h0x-core --skill`. It prints the agent manual in one read:
how to delegate, wait, report back, and clean up.

[Templates](docs/templates.md) give an agent a command and a role:

```sh
h0x-core templates
h0x-core run --bg --name review reviewer "Review src/x.rs. Read-only."
h0x-core send review "Focus on the error path."
h0x-core read review --lines 100
```

Agents started inside an `h0x-core` terminal become its children. They report
back with `h0x-core send`; the parent waits with `h0x-core wait --children all`
and gets a note when a child needs attention or ends. Children end with their
parent unless started with `--outlive-parent`.

## Machines

```sh
h0x-core machine add my-ssh-host --name box
h0x-core run --on box --cwd /srv/app cargo test
h0x-core attach box/t3
```

Use the address your run returns, not the example's `box/t3`. Programs and
files stay on that machine; your local core lists its terminals beside yours.
[Machines](docs/machines.md) covers SSH, custom connections, remote files, and reconnecting.

## Status comes from the program

A program can say it is working, done, blocked, or in error through OSC 7501,
the Program Status Protocol. Core stores what it reports and never guesses from
screen text. A program that does not report status has none.
Send `kind=permission` with `state=blocked` if a phone or chat may answer it; question and auth are answered only in the terminal.
Use `h0x-core get review` for a snapshot or `h0x-core events` to follow changes.

## Remote control

Pair a chat account to see and drive this machine's terminals while you are away.
See [Remote control (bridge)](docs/bridge.md).

## Build your own client

`h0x-core schema` prints the request/response API as OpenRPC with JSON Schema.
[The API docs](schema/README.md) cover connecting, terminal streams, events, and status.
`h0x-core connect` carries the protocol over stdin and stdout, including through SSH.

## Info

Hyper-0x by Buckleson: https://github.com/hyper-0x

## Part of Hyper-0x

The Hyper-0x desktop app, [`h0x-ade`](https://github.com/hyper-0x/h0x-ADE-Releases),
and the Hyper-0x terminal runtime, [`h0x`](https://github.com/hyper-0x/h0x-ADE-Runtime-Releases),
both run on this core.

## Docs

- [Commands](docs/commands.md): generated from the binary's help.
- [Machines](docs/machines.md): work across machines.
- [Templates](docs/templates.md): reusable agent roles.
- [Security](docs/security.md): access, state, and updates.
- [Bridge](docs/bridge.md): remote control from paired chat accounts.
- [API](schema/README.md): build a client.

For a quick lookup, run `h0x-core --help` or a command's help, such as `h0x-core run --help`.

## Build from source

You need Rust 1.95 or newer and Zig 0.17.0.

```sh
git clone --recurse-submodules https://github.com/vjk7989/h0x-ADE-core
cd h0x-ADE-core
cargo build --release
cargo test --locked
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for contributor setup and checks.

## License

[Apache-2.0](LICENSE); see [NOTICE](NOTICE) for attribution.
`h0x-core --licenses` prints the included third-party licenses.
Hyper-0x Worktrees is a modified copy of [worktrunk](https://github.com/max-sixty/worktrunk)
by Maximilian Roos (MIT OR Apache-2.0); see [NOTICE](NOTICE).
