# Changelog

## [Unreleased]

### Added

- Skill and MCP blocker: with `extension_hold = true`, new or changed skills, agent files, plugins and MCP servers stay off in Claude Code started in a Hyper-0x ADE terminal until you allow them; Codex's skills and MCP servers are checked at its start. `h0x-core extensions list|start|allow|block|undo`; only the Hyper-0x app can decide. `start --hold-all` holds everything new.
- The blocker covers Claude Code's agent files (`.claude/agents/*.md`) too: one that is not allowed is denied for that start, and `--agent` naming it is not started.
- Blocked items report: `h0x-core extensions report <folder>` (`extensions.report`) writes the block log, with what the items hold, as one HTML file. Nothing is sent.
- Cleaned copy of a held skill (`extensions.clean`, `extensions.clean_keep`, app only): fixed rules take the marked parts out of a copy, you review it, and the original stays on hold.
- Tool lists for MCP servers: a server can be allowed with a list of its tools (`extensions.allow` with `tools_only`, `extensions.tools`, app only); a call of any other tool is stopped and listed as asked for. Once a list is in use, an older core can't read the file and keeps everything off.
- While the app uses a core, the blocker's switch and decisions change through the app only (`extensions.switch`, `extensions.watch`, `extensions.current`): a looser `extension_hold` or list written elsewhere is put back within seconds and the app asks about it. Databases, logs, tables and notes that a server keeps its data in no longer put it on hold.

### Changed

- With `keep_awake = true`, the computer also stays awake while the web panel or the Telegram bot runs, so it can still be reached when no agent is working. A Telegram bot already running counts after a restart.

## [0.1.37] - 2027-01-01

An edited message in Claude Code no longer leaves the old one on the screen.

### Fixed

- Editing an earlier message in Claude Code no longer shows the conversation twice. Claude starts in its full-screen view, unless you chose a view yourself (`/tui`, its settings or its variables) or Claude turned the view off on this computer. To go back: `/tui classic`, from the next start on.
- On Windows, closing a terminal first asks its programs to end, as on macOS and Linux, and ends them by force only after that. Claude Code no longer counts such a close as a failed start, and programs can save.

## [0.1.36] - 2026-12-31

Closing the app can free the memory its terminals use.

### Added

- `machine.list` has `save_error` while core can't save its state: the reason and what helps.
- `terminal.sleep` ends the programs of terminals on this computer and keeps the terminals, and `terminal.wake` gives one back a shell in its folder, with its agent's session resumed. Sleeping terminals stay asleep across restarts of core.

### Changed

- `cwd` of a sleeping terminal is the folder it wakes in, not the one it started in.
- Five wrong Telegram pairing codes now refuse only the account that sent them for 10 minutes; 50 wrong codes from all accounts together end the code.
- Approve in Telegram and in the web panel answers only the question that was shown. If it changed, nothing is pressed and you are told. The panel shows the question beside Approve.
- A long reply in Telegram arrives as its last 4 messages and says that it was cut.

### Fixed

- When the saved spaces and tabs are damaged, `machine.list` now says that they start empty and where the old file is kept (`set_aside`).
- Text that leaves this machine: a `Bearer` token or a private key after a name such as `auth_token :=` or `"ssh_key":` is blanked whole.
- Messages from a connected computer that wait for your unfinished input are dropped when you remove that computer, and carry its new name after a rename.
- The checker for Claude Code also asks when a search starts in a linked folder that leads to keys, when a very long path exists that it cannot follow, and for a settings folder moved with `XDG_CONFIG_HOME`.
- `bridge lock`, `unpair`, `login off` and pairing from two processes at once no longer undo each other.
- A Telegram button from before a bridge restart does nothing and says so.
- Many `/pair` messages from unknown accounts no longer slow down your own commands; only a few are answered each minute.
- A bad pairing link no longer signs a paired browser out.
- Wrong-login limits keep working with many addresses and with tries at the same moment, and `login set` or `login off` also stops a sign-in that is under way.
- `bridge pair --link` no longer offers the address of a panel that has stopped.
- The panel closes a connection that stops taking data.
- `tailscale serve`, cloudflared and ssh end with the panel, even when the panel is killed.
- Release downloads now stop when they stall for a minute or are far larger than expected, and a slow one still finishes, also in the install scripts.
- On Linux and macOS the temporary download folder is readable by its owner only.
- `update --force` without `--version` no longer installs a "latest" release older than the running one.
- Worktree commands no longer treat a folder as a bare git repository on their own; open a project through a checkout or its `.git` file.
- A secret saved to the fallback file is no longer replaced by the older one in the keyring.
- Deleting a secret now fails when the keyring or keychain refuses.
- On macOS a secret counts as saved in the keychain only after it reads back the same; otherwise it is kept in the owner-only file.
- The usage receiver accepts records only from agents started by h0x-core.
- Saved spaces and tabs are kept when their file is locked or can't be opened as core starts. Only a file with broken content is put aside, and an earlier copy is never overwritten.
- Adding, renaming or removing a machine fails, and changes nothing, when it can't be saved.
- A terminal that started is reported as started when the disk is full.
- A finished update is no longer reported as failed when `last-good.json` can't be written; the answer has a `warning`.
- The Token Saver total and the agent usage totals no longer restart from zero when their file can't be read for a moment. A file with broken content is kept beside the new one.
- A terminal whose folder or program is on a drive that does not answer holds up only itself. Starting one there says after 8 seconds that the folder does not answer.
- `server stop` also ends a background process that was too busy to answer at that moment; before, it could stay and start core again.
- Core starts even when the background process of earlier terminals does not answer. Those terminals stay listed, and core reaches them again by itself when it answers.
- A terminal that lost its connection twice in a row is reconnected by itself. Until then it says that it does not answer, instead of taking keys that go nowhere.
- Kept terminals in a folder on a missing network drive start in the home folder instead of holding up core.
- Agents on a connected computer that is off or out of reach no longer count as working.
- Locking, unpairing or resetting remote control always wins over a sign-in that is being checked, also from another h0x-core.
- A parent agent is told about a child that finished before core restarted, once.
- `h0x-core run --bg` gives its program `cat` as its pager, like a run that waits, so a command such as `git log` can no longer stop at a pager nobody sees. A pager set in the request is kept.
- Attaching terminals to each other in a ring, which repeated their output without end, is refused.
- `h0x-core send <terminal> -` types the text piped into it, and says so when nothing is piped in.
- Adding a computer works when its shell start-up files end with an error.
- Mac: if watching for a shutdown cannot start, core keeps trying.
- A template file that cannot be read is reported.
- Windows: `.cmd` and `.bat` programs are run by the system's own `cmd.exe`.
- Windows: an environment variable holding a zero character, or a name holding `=`, is refused. Terminals no longer get the `WT_` variables of the Windows Terminal core was started from.
- Connections to other computers through a jump host never ask for a password there.
- A terminal with a long coloured history no longer opens empty, and output printed while it loads no longer drops that history.
- A view one column wide no longer resizes the terminal, which could keep a processor core busy.
- A line to another computer that can no longer send counts as lost, and calls on it fail at once.
- Moving the mouse or changing focus no longer holds back text waiting to be sent.
- After an agent has ended, `send` and `interrupt` treat its terminal as a shell again.
- A `run` that waits stops waiting when its caller is gone, and the news of the end is not used up.
- If core cannot list its holders at start, it stops with an error instead of marking running terminals as stopped.
- A connected computer keeps the same limits on every connection it opens.
- `events` and notices lose no event that arrives together with the first answer.
- After `/clear` in Claude Code, a restart brings back the new conversation, not the old one.
- On Windows, an agent you quit no longer starts again after a restart.
- Restart agent works for agents started by the app and with the default Windows shell.
- `file.write` and `file.edit` keep a file's access rights on Windows, and its owner and group on Linux and macOS where your account may set them.
- A note or a report is no longer typed into another program that took the agent's place in its terminal, and it waits while core cannot tell what is in front.
- On Windows, the guard's tools are installed beside h0x-core in a folder only your account can change. An older install there that other accounts can change is no longer used: delete the folder the message names and install again.
- On Windows, busy pipes of other programs no longer hold up the start of core.
- On Windows, core is recognised by who owns its pipe, not by a process number.
- On Windows, core moves to a new pipe name when another account holds its own.

## [0.1.35] - 2026-12-31

Text appears at once after a cancelled control sequence, and a failed start says why.

### Fixed
- Output after a cancelled or unfinished title or device sequence appears at once. Before, up to 512 characters could stay hidden until more output came, for example after a program was stopped halfway or a binary file was printed.
- When core can't start, the message names the reason and the log file, not only that it did not start within 15 seconds.
- Windows PowerShell opens in the right folder when the folder's name has square brackets.
- A connected computer names only its own terminals, and what it sends to a session here goes only to an agent, always with its name.
- A new session reported without its details by a connected computer is ignored.

## [0.1.34] - 2026-12-30

Ready for Pavii Memory in the Hyper-0x app.

### Added
- Pavii Memory for Claude Code: a terminal started with `H0X_PAVII_MEMORY=1` and `H0X_PAVII_MEMORY_DIR` (the folder with Pavii Memory) gives Claude its memory hooks. The Hyper-0x app sets both when its Pavii Memory switch is on; without them nothing changes. Claude started with its own `--settings` gets no memory hooks.

## [0.1.33] - 2026-12-30

Fixes for sub-sessions, OpenCode 2, updates and Windows.

### Fixed
- OpenCode 2 is now told how to open sessions also when its background service was already running.
- A wait that was given up (Ctrl+C, a command time limit, or news from another machine first) no longer uses up a child's news or holds back its notes.
- A very large timeout is refused, or for `machine_timeout` replaced by the default, instead of crashing core.
- `wait --children any` returns at once, with an empty list, when no child is working and there is no news or message. It still waits while a machine holding children can't be reached.
- A sent text is typed but not submitted when the program opens a dialog before Enter is pressed.
- `file write` with empty input no longer empties the file; `--allow-empty` does it on purpose.
- A dropped link to a terminal holder no longer ends its programs.
- Output is kept when core crashes right after an update.
- A crash when a terminal gets wider.
- Windows: installing and updating work for user names with letters outside the system's code page.

## [0.1.32] - 2026-12-29

Sessions that open more sessions, fewer libraries, and a rare wait on the Mac fixed.

### Added
- Claude Code, Codex and OpenCode sessions in a Hyper-0x terminal are told how to open more sessions, each with its own worktree, for when you ask for them. Sessions started by a session are told too, and open more only when a person asks them. `H0X_SESSIONS_HINT=0` in the terminal's environment switches this off.
- `h0x-core run ... opencode|gemini|agy 'TASK'` starts the agent with that first task, like `claude` and `codex`.
- A session 3 levels below the one you started cannot start more sessions.
- An agent that another session starts in the background with a task is asked to report the result to that session when it is done or stuck.
- What a session last reported to the session that started it is part of its listing (`last_report`) and comes as a `report` event: one line, at most 300 characters, known secret shapes redacted.

### Changed
- One message on the local plain connection can be up to 16 MiB; a longer one is answered with a `too_large` error and the connection closes.
- Browser login: wrong tries are counted per address first; a user name is locked after 20 wrong tries within an hour.
- Own server (`--via`): when `X-Forwarded-For` and `X-Real-IP` name different addresses, neither is used and password login is refused.
- Linux: when a secret is kept in the keyring and `secret-tool` is missing or finds nothing, core reports an error.
- The installers stop when the installed h0x-core does not answer in time.
- `h0x-wt switch` needs a branch: the interactive picker and the old `h0x-wt select` are gone. `h0x-wt list` shows the worktrees. A `[switch.picker]` or `[select]` section left in your settings gets a warning and can be deleted.
- Help and errors of `h0x-core` commands are plain text, with no colours and no "did you mean" suggestion. Shell commands in `h0x-wt` output are no longer coloured.

### Fixed
- A report for a session on the same machine whose agent has ended is kept and no longer typed at its command line.
- On a Mac, a command that h0x-core or the app runs no longer waits for ever in rare cases, when core or a terminal started at the same moment.
- `h0x-core run --rm` prints the program's output when the terminal has no parent that runs it; before, it could print an empty line. The terminal is removed once everyone who waits for it has read it.
- A kept terminal gets its new shell back sooner after its program was lost: one loss counted several times and made the wait longer each time.

## [0.1.31] - 2026-12-28

Clearer questions before a remote answer is sent.

### Changed
- Remote control: approve, deny, text and keys go through with one tap only when an agent that Hyper-0x knows runs in front in that terminal. For any other program, also over ssh, in WSL or in tmux, you are asked first, and the question shows the keys, the terminal, the program and its folder.
- Remote views and notices show the name of the program that runs in a terminal, unless it is an agent that Hyper-0x knows.
- If the prompt or the program changed since you were asked, nothing is pressed.

## [0.1.30] - 2026-12-27

Checks for what Claude Code does, before it does it, and the new name: Hyper-0x ADE.

### Added
- Action checks for Claude Code, off by default: with `guard = "on"` in config.toml, h0x-core checks each action of a Claude Code session started from its terminals before it runs, with fixed rules on this computer, and answers ask or block for reading keys, sending data out, destructive commands, installs, download-and-run, and changes to the guard itself. Needs Claude Code 2.1.295 or later. It helps protect against common dangers and does not catch everything: see `docs/security.md`.
- When the guard was switched off since your last session, the next Claude Code session says so once.

### Changed
- The product is now called Hyper-0x ADE in help, messages, the web panel and the documents. Commands, folders, file names and settings keep their names, so nothing needs to be set up again.
- Updates come only from the public repository, https://github.com/hyper-0x/h0x-ADE-Core-Releases. Help and issue links in `h0x-wt` point to it too.

### Fixed
- Starting Claude Code with your own `--settings` keeps h0x-core's session hooks and the guard; before, the session hooks were left out.
- `safe review` reads a session with nothing in it as zero steps, and skips side conversations and linked files.
- `safe scrub` reports every value it masked.

### Security
- Keys and tokens are masked in new lines of the guard's call journal, also inside nested and escaped JSON. Lines written before this version are not changed.

## [0.1.29] - 2026-12-19

Agent security for everyone: see what the guard blocked and which agent tried it, and check or clean a finished session.

### Added
- `safe calls --json` names what each guarded call touched as `subject {kind, name}` (an MCP server, skill, program, package, website or tool), masked like the other fields, and adds `counts {block, flag, warn}` over the whole journal. The name is a best guess from the tool and its arguments; secrets in command lines never become the name.
- h0x-core tells which terminal a guarded call came from. It remembers which terminal each guarded agent runs in and, when several run, matches the call against that agent's Claude Code session. Calls it cannot tell apart stay unknown rather than guessed. A blocked call raises the terminal label `h0x.guard` (the number of blocked calls), so HyperOx can show it on the agent; flagged calls never do.
- `safe review --session <id> --cwd <dir>`: checks a finished Claude Code session with the same atif-scan detectors the live guard uses, offline, at low priority, and lists what it found by step and line. Nothing from the session is run.
- `safe scrub --session <id> --cwd <dir>`: saves a copy of a Claude Code session with keys, emails and home paths masked, under h0x-core's state folder. The original is never changed and nothing is uploaded.

## [0.1.28] - 2026-12-17

Restart an agent and keep its conversation, and see what agents cost.

### Added
- `terminal.restart_agent`: restart the coding agent in a terminal and resume the same session, for example after Claude Code prints "Update installed · Restart to update". It only runs while the agent is idle, works out the resume command for the terminal's shell before stopping anything, presses ctrl+c twice, waits up to 10 s for the shell, then types the command. If the agent is busy, no session is found, the shell can't take a command (cmd, a `sh -c` wrapper), a restart is already running, the agent doesn't exit, or the terminal ends meanwhile, nothing is typed and the reason is returned. Works on remote `machine/tN` terminals and even when automatic resume is off for that terminal.
- Agent telemetry, off by default: with `telemetry = true` in config.toml, h0x-core listens on 127.0.0.1 only for the OpenTelemetry logs Claude Code sends from terminals it starts, and keeps per terminal, agent, model and session totals of requests, USD cost and tokens in `agent-usage.json`. Prompts, responses, email and account ids are never stored; nothing leaves the machine. Read them with `telemetry.stats`.

### Changed
- `docs/security.md` now says plainly that updates are checked against the release signing key, and describes agent telemetry.

## [0.1.27] - 2026-12-17

Fewer start failures on a busy Windows PC, and safer folder checks.

### Fixed
- On Windows, h0x-core no longer lets a blocking "unable to start correctly" box appear when a program it starts cannot get memory; starting the core retries quietly (0.5 s, 1 s, 2 s) and says plainly that Windows is low on memory if it still fails.
- Routing a folder never probes a network share or device path, and never blocks the core while it checks.
- Checking a large JSON object for duplicate keys stays fast.
- `session.list` describes every agent it can list, not only Claude Code, Codex and OpenCode.

## [0.1.26] - 2026-12-16

Browser login for the web panel.

### Added
- Browser login: sign in to the web panel with a username, password and authenticator code, as an alternative to QR pairing (`h0x-core bridge login status|set|off`). Passwords are stored with Argon2id; codes are standard 6-digit TOTP; 10 single-use recovery codes. Login works only over https or from this machine, a private network or Tailscale. Five failed tries lock the address and the username for 15 minutes, doubling up to a day. Every attempt is written to the audit log, never the password or code. Turning login off or setting a new one signs out the browsers signed in with it.

### Security
- ecdsa 0.17.1 (RUSTSEC-2026-0675); yanked serde 1.0.229 and pin-project-lite 0.2.17 replaced.

## [0.1.25] - 2026-12-13

Agent security (Enterprise preview, off by default) and dependency security fixes.

### Added
- Safe agents: Claude Code started in a HyperOx terminal can be checked by the safeagents guard (`h0x-core safe status|install|calls`, `safe.ensure`). Log-only by default; blocking is a separate setting. If the guard cannot start, the session runs with a clear "NOT checked" warning.
- Skill & MCP scan: `h0x-core skills scan|report|quarantine|install` and `skills.scan` check agent skills (own checks plus NVIDIA SkillSpector, run offline) and MCP server settings; quarantine moves a flagged skill aside only when asked.

### Security
- serde_json 1.0.157 (RUSTSEC-2026-0649, -0650, -0659).

## [0.1.24] - 2026-12-03

Easier phone pairing.

### Added
- `h0x-core bridge pair --transport web --link` prints a fresh pairing link and QR code for the running phone panel. The link carries the panel's key fingerprint, so the phone checks it is talking to your computer. The app's Pair phone button and `h0x pair` use it.

## [0.1.23] - 2026-12-02

Hyper-0x Worktrees, automatic resume of your agent sessions after a restart, and Codex support. (0.1.22 was built but never released; its changes are included here.)

### Added
- Hyper-0x Worktrees: a new `h0x-wt` tool, installed and updated together with the core, and worktree create, list, switch, merge and remove from the app.
- After a crash or reboot, HyperOx resumes the agent a terminal was running, including Claude sessions. It can find saved sessions of many more agents.
- Codex usage is shown, and a Codex shim makes Codex work like the other agents.
- Agents typed in a HyperOx terminal get the HyperOx features too, and the hook commands only work in HyperOx terminals.

### Changed
- Approving from the phone is tied to the exact prompt the phone showed, so a different prompt can't be approved by mistake.
- The licence notices were regenerated to include the new dependencies.

## [0.1.21] - 2026-11-24

Less memory per terminal, app updates that go through on Windows, and many stability fixes. (0.1.20 was built but never released; its changes are included here.)

### Changed
- Each terminal keeps 3.6 MB of history by default (was 5 MB), and terminals without a window start at 160x50 (was 200x120). Both use less memory and can still be changed in the settings.
- The core sets the terminal type itself, so terminals look the same however they are started.

### Fixed
- The core no longer holds the folder it was started from, so an app update can always replace its files on Windows.
- A full disk or a closed error output no longer stops the core and its terminals.
- A failed save of the terminal list is retried and reported instead of being lost.
- Remote machines: viewer sizes and reattach changes are kept, ssh addresses with IPv6 and ports work, login retries back off, and remote cores load the login environment.
- Windows: the program running in a terminal is named correctly, and connections and pipes close cleanly.
- A second core started with different settings no longer takes over the running core's terminals.
- Waiting on a terminal no longer leaks memory over time.
- Waiting for output no longer misses text when a character is split between two reads, and a program that exits ends the wait with the right reason.

## [0.1.19] - 2026-11-23

Phone panel over Tailscale, safer data handling, and a faster Windows core.

### Added
- The phone panel can be reached through Tailscale, over HTTPS when Tailscale Serve is enabled.
- The phone panel can list your sessions.
- A `text.redact` method that removes secrets from text.
- Agent handoff support for HyperOx.

### Changed
- Secret redaction catches more kinds of keys and tokens.
- Streaming terminals use less CPU on Windows.

### Fixed
- Fixes from a security review, and a test that sometimes failed on macOS.

## [0.1.18] - 2026-11-20

Token Saver fixes.

### Changed
- Token Saver leaves JSON outputs of 8 KB or less alone. Bigger JSON is re-encoded with a note saying the command printed JSON, so agents do not misread the real output.
- Big code files get an outline of their start and end with a line naming the skipped declarations, so the whole file is covered. A code file without declarations gets the normal text summary instead.

## [0.1.17] - 2026-11-20

Token Saver.

### Added
- `h0x-core gate`: a hook for Claude Code that shrinks big tool outputs (over 8 KB) before the agent reads them: an outline for code files, repeated lines folded with `[xN alike]`, a per-section summary for long logs, and JSON re-encoded losslessly as a table. Small, unknown or non-text outputs pass through unchanged. HyperOx turns it on from Settings → 0x Modes → Token Saver.
- `h0x-core gate stats` and the `gate.stats` method report the tokens saved; each terminal shows its own total in the `h0x.saved` label.
- Terminals get `H0X_CORE_EXE`, the path of the core that started them.

## [0.1.16] - 2026-11-13

Safer updates.

### Changed
- `h0x-core update` keeps the previous release (with its Windows console files) in a `previous` folder, checks the new core after handing your terminals over, and goes back to the previous one automatically if it doesn't come up, reports the wrong version, or loses a terminal. `--json` reports `rolled_back`.
- Updates are looked up in the new release repository first (github.com/buckleson/h0x-ADE-Core-Releases), then here.

## [0.1.15] - 2026-11-11

Telegram you can navigate.

### Added
- The bot registers its commands with Telegram, so the menu button next to the message box lists them.
- `/menu` shows buttons for Sessions, Projects and Help.
- `/sessions` lists running and finished terminals; tap one to select it, then plain messages are typed into it, through the same checks as `/send` (rate limit, audit log, lock, and a confirmation for a plain shell). The selection ends on `/lock`, a lock at the machine, unpairing, or when the terminal ends.
- `/projects` (or `/folders`) lists the app's saved spaces and the folders of live terminals; tap one to see its sessions.
- `h0x-core bridge spaces --file <json>` / `--clear` stores the app's saved spaces for `/projects` in an owner-only file.

### Fixed
- CI's upgrade check builds the last release with Zig 0.17.

## [0.1.14] - 2026-11-11

Security release from the final QA round.

### Fixed
- Built on Ghostty 1.4.0 (Zig 0.17), which fixes four terminal-engine advisories (GHSA-w9q4-5jvv-mcv4, GHSA-qjfx-r533-6vx3, GHSA-jqr7-69mm-v35h, GHSA-3r5j-c6rj-xq2v). Terminals saved by the previous version still restore.
- A program flooding status reports no longer freezes the core: every word change is still told at once and in order, routine updates are coalesced, and saves are paced.
- `attach` filters split screen-mode sequences across reads, never holds back more than 64 bytes, and filters in one pass.
- keep_awake runs its helpers from fixed system paths only and never signals a helper it has already reaped.
- Ending a terminal falls back to its leader process when the group signal is refused (sandboxes such as OpenShell) and never signals an invalid process id.

## [0.1.13] - 2026-11-10

### Added

- `keep_awake = true` in the config keeps the machine from sleeping while a terminal's status is `working` (system sleep only; the display and the lock screen are untouched). Off by default; `server status` shows `keep_awake` while a block is held. A stuck `working` agent keeps the machine awake until it reports `done` or the setting is turned off; there is no time limit.

### Fixed

- Output to a closed pipe (`h0x-core get x | head -c 0`) ends quietly with exit status 141 instead of a panic.

## [0.1.12] - 2026-11-09

Program status (OSC 7501) now follows the Program Status Protocol rev 0.4, and remote approvals are stricter.

### Changed

- Telegram and the web panel answer only a `permission` prompt. A question, a sign-in or a prompt of unknown kind must be answered in the terminal, and a pending question in any sub-task blocks a remote answer. The prompt is checked again at confirmation; if it changed or is no longer waiting, nothing is typed. Programs that want phone or chat answers send `kind=permission` with `state=blocked`.
- When a program exits, its `done` and `error` statuses stay; `working`, `blocked` and `idle` are cleared. `wait` answers the same either way.
- A new shell prompt clears `working` and `blocked` statuses.
- At the status limit the least recently updated record is dropped, and a sub-task without a program name takes its nearest parent's.

### Fixed

- Status titles and messages lose control, direction-changing and invisible characters; joiners used by emoji and scripts are kept.
- A failure summary that can't be written to the audit log is kept and written later instead of being lost, and a due summary is written before the next command.

## [0.1.11] - 2026-11-09

Fixes ported from upstream herdr-core, hardened and tested.

### Fixed
- Updates and `h0x-core server restart` keep the environment the core started with; stopping and starting takes a fresh one. A failed save no longer blocks a restart; the saved note expires after three minutes and cannot cross a boot. (ported from herdr-core cd12ddd)
- Agent messages and parent notes wait for you to send or clear an unfinished draft, instead of submitting it with their message. A draft left alone holds messages for at most a minute (`H0X_CORE_DRAFT_MS`, in milliseconds; values above 10 minutes are cut to 10 minutes). Sends to another machine wait too. Ported from herdrdev/herdr-core 3ba03e6.
- Windows: PATH entries like `%USERPROFILE%\bin` are expanded, so PowerShell 7, Git and other tools on such entries are found. (ported from herdr-core c0a205e)
- Linux: works with systemd 239 (RHEL/Rocky 8); an unknown systemd version uses the older, compatible unit. (ported from herdr-core 1fe7bc6)
- `attach` no longer garbles text or misses focus reports around multi-byte characters, and a program can no longer slip a hidden mode change past the filter by nesting or splitting it. (ported from herdr-core f4ca1c0, hardened)
- Clients wait up to 15 s for a starting core. (ported from herdr-core ad23942)

## [0.1.10] - 2026-11-09

Security release from the second audit (Cloudflare security-audit tool).

### Changed

- Install scripts check a new download with the h0x-core you already have (0.1.9 or newer); only a first install trusts the downloaded core's own check. Calls to the installed core time out instead of hanging, and odd version numbers are handled safely.
- `update --from` unpacks exactly the bytes it verified.
- Notes from another machine arrive labelled with that machine's name; a forged note cannot pose as a local agent.
- Behind your own VPS proxy (`--via`), each visitor is counted by the proxy's `X-Forwarded-For` address; one visitor can hold at most 8 unauthenticated connections; floods of failed attempts are summarised in the audit log instead of pushing real entries out.
- A phone you unpair is disconnected within 20 seconds.

### Fixed

- Every audit-log write respects the size cap.
- Exit and error notes escape the program's output, and stray carriage returns can no longer act as Enter.
- Windows: an old pipe name taken by another account no longer stops the core from starting.

## [0.1.9] - 2026-11-09

Security release from a full audit.

### Changed

- Phone panel: every way of reaching it (Wi-Fi, Cloudflare, your VPS) now says who delivers the page; `bridge web --json` has a `warning` field.
- Phone sessions expire 30 days after pairing.
- Wrong pairing codes are limited per sender, web and Telegram pairing no longer block each other, the panel accepts at most 64 connections, and the audit log rotates at 1 MiB.
- `update --from` and the install scripts verify the release signature before installing; `install.ps1` locks an install folder outside your profile to you, SYSTEM and Administrators.
- Telegram/web approvals for a plain shell always ask for confirmation, even if a program claims to be an agent.
- Messages between agents can no longer forge a second message or carry terminal control codes.

### Fixed

- An install-folder `cloudflared` is checked against its known fingerprint before every start.
- A temporary secret-store problem no longer replaces the panel's key.
- Windows: the core's pipe name is unique per user, and a terminal that cannot join its clean-up job is not started.

## [0.1.8] - 2026-11-08

### New

- The phone panel is end-to-end encrypted. Everything between your phone and this computer goes through an encrypted channel (P-256 key agreement, HKDF-SHA256, AES-256-GCM), so the Wi-Fi, Cloudflare or your VPS only see ciphertext.
- The QR link carries this computer's fingerprint. Your phone remembers it and refuses a different computer, so nobody in between can pretend to be yours.
- Each paired phone is bound to its own device key; a stolen session token alone does not log in.
- Bridge secrets (the Telegram bot token and the panel's server key) are kept in the system's secret store: Windows DPAPI, the macOS Keychain or the Linux Secret Service, with an owner-only file as the fallback. Tokens saved by older versions are moved in automatically.

### Changed

- Phones paired with an older version must scan the QR code once more.
- The panel's warnings now say plainly what the encryption covers: the page itself is still delivered by your Wi-Fi, Cloudflare or VPS.

## [0.1.7] - 2026-11-08

### New

- `bridge qr <text> [--json]` prints a QR code for any text, so the app can draw the pairing code.
- `bridge telegram token --file <path>` reads the bot token from a file (first line; CRLF and a UTF-8 BOM are accepted).
- `bridge web --json` prints one line with the panel link, the pairing link, the tunnel and the VPS address.

### Fixed

- A kept terminal that runs `h0x-core` now runs this same core, not whichever `h0x-core` is first on PATH.

## [0.1.6] - 2026-11-08

### New

- Remote control (`h0x-core bridge`):
  - Pair your Telegram account and control agents from chat: alerts with Approve, Deny, Show and Interrupt buttons, reply to type into a terminal, and the commands /agents, /read, /send, /keys, /run, /kill and /lock.
  - A web panel for your phone (`bridge web`): QR pairing on the same Wi-Fi (`--lan`), from anywhere through a Cloudflare tunnel (`--tunnel`), or through your own VPS over SSH (`--via`).
  - Safety: one-time pairing codes, a confirm step for risky actions, an audit log, rate limits, secrets hidden in anything sent out, and `bridge lock` as a kill switch.

## [0.1.5] - 2026-11-05

### New

- Agent sessions: `session list`, `session resume` and `session trash` (API `session.list`, `session.resume_argv`, `session.trash`) find, resume and remove past Claude Code, Codex and OpenCode sessions.
- Trashing a session moves its files to the Recycle Bin or Trash; it never deletes them permanently.

### Fixed

- Stray mouse and focus reports no longer reach the shell after a full-screen program exits.

## [0.1.4] - 2026-11-05

### Changed

- Includes the herdr-core 0.1.18 changes: a terminal's environment survives planned core restarts, terminals start with the display's current facts, and wait/template fixes.
- `terminal.run` accepts the caller's colors and cell size, so a program's display queries are answered from its first moment.
- The core raises its open file limit at startup, so many terminals at once no longer run out of file handles.
- The macOS signing and notarization changes from herdr-core 0.1.18 were not taken: HyperOx ships unsigned GitHub Releases.

### Fixed

- A template's first message is retried if the program is not ready yet; if it still cannot be sent, the terminal keeps it so it can be inspected.
- Waiting on a terminal's children waits for the tasks sent to them to finish, keeps finished tasks across a planned core restart, and ignores replayed startup reports.

## [0.1.3] - 2026-11-05

### Changed

- Faster terminal output: fewer copies and system calls between terminals and the apps watching them.
- The notices readme names h0x-core.

## [0.1.2] - 2026-11-05

### Fixed

- Fixed (security): a remote machine you ran a command on could gain the right to type into any of your local terminals; now only the terminal that called it.
- Remote machines can no longer force input into a terminal waiting on you, and their input is always labelled with the machine.
- Remote machines can no longer show their terminals as yours.
- Pasted text can no longer end bracketed paste early.
- Release files must be signed for that exact file, and a release list for another version is refused.

## [0.1.1] - 2026-11-05

### New

- Updates are signed: h0x-core checks a minisign signature on every release it downloads.
- Downloads go only over HTTPS and only from GitHub's release hosts.

### Fixed

- ssh and scp targets can no longer be read as options.
- Socket folders are private to your user and checked for their owner, sockets are readable by you alone (0600), and on Windows h0x-core refuses a pipe served by another account.
- The release-URL and ssh overrides work only in debug and test builds.
