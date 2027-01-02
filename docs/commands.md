# Commands

Generated from the built binary's help. Do not edit by hand.
Run `just docs` to refresh it and `just docs-check` to check it.

[Start here](../README.md) for a short tour.

## h0x-core

```text
h0x-core - run programs and coding agents in terminals that stay alive

Usage: h0x-core <command> [options]
       h0x-core               pick a terminal and attach (new… on top)

Terminals
  run <cmd|template> [task]   run it and wait like a shell (--bg: don't wait)
  ls                          list live terminals (--all: finished too)
  get <t>                     show one terminal
  attach [t]                  put this terminal on it (ctrl+\ detaches)
  read <t>                    print its screen and history
  kill <t>                    end its program
  rm <t>                      remove a finished terminal
  label <t> k=v...            set labels
  keep <t> [--off]            replace lost programs with a shell (also run --keep)
                              signal death recovers too; streams end on loss, reattach

Talk to programs
  send <t> <text>             paste text and press enter
  keys <t> <keys...>          press keys: enter, esc, up, ctrl+c
  interrupt <t>               press the stop key, report what happened
  wait <t>                    wait until it stops working (--output X: until it prints X,
                              --children: your helpers). Use it instead of sleep.
  put <t> <file>              send a file beside it, print where it landed

No terminal
  exec [--on m] <cmd>         run it, print exactly what it wrote, exit with its code
                              (-i: feed it what is piped in)
  file read|write|edit [--on m] <path>
                              a file here or there: print it, write what is piped
                              in, or replace exact text (--old X --new Y)
  session list [--on m] [folder]
                              agent sessions that ran there, newest first
                              (Claude Code, Codex, OpenCode)
  session resume|trash [--on m] <agent> <id>
                              the command that resumes one, or move its files
                              to the trash (Recycle Bin, Trash)

More
  templates                   list templates
  events                      follow changes live
  server start|stop|status|restart
                              stop parks kept terminals; next core start gives them shells
  update [--version X|--from <file>]   latest release, at least X, or a build
  machine add|ls|login|update|rename|rm   other machines, over ssh or a command
                              (--via 'fly ssh console -a x --pty=false -C')
  bridge pair|ls|unpair|lock|unlock|reset|log|qr|telegram token|run|web|tunnel
                              remote control from paired chat accounts: full
                              control of this machine (docs/bridge.md)
  safe status|install|calls   agent security guard for Claude Code: set safe_agents = "log" or
                              "block" in config.toml; install puts it in Hyper-0x's own folder
  skills scan|report|quarantine|install   check skills and MCP configs an agent can use
                              (SkillSpector + own checks, offline); quarantine moves a skill aside
  extensions list|start|allow|block|undo   skill, agent and MCP blocker: what is on hold and what you
                              allow or keep off; only the Hyper-0x app can decide
  connect                     the API over stdin/stdout (ssh box h0x-core connect)
  schema                      the API as JSON Schema, for app builders

<t> is an address like t7 or t1b, or a name. In a terminal, attach, read, get,
kill, rm, wait and interrupt pick one when it's left out.
Options: --json (default when piped; run and read print text), -V --version,
--licenses (what h0x-core includes, and their licenses).
Per command: h0x-core <command> --help
Settings: ~/.config/h0x-core/config.toml. notes = false: h0x-core types nothing
on its own (no notes to parent agents, no <h0x> tags on messages).
shell = ["nu"] overrides the shell for new terminals and keep recovery.

Examples
  h0x-core run --on vps "cd app && npm test"     like ssh, in a terminal that stays
  h0x-core run --bg claude                       Claude Code in a new terminal
  h0x-core attach t3                             take it over
  h0x-core run reviewer "review src/x.rs"        a template with a task

Agent? Run: h0x-core --skill
```

## h0x-core attach

```text
Put this terminal on a core terminal (detach: ctrl+\)

Usage: h0x-core attach [OPTIONS] [TERMINAL]

Arguments:
  [TERMINAL]  The terminal: `t7`, a name, or `machine/t7`

Options:
      --json               JSON output even in a terminal
      --observe            Watch only: never type or resize
      --history <HISTORY>  Scrollback lines to show first (main screen only) [default: 0]
  -h, --help               Print help
```

## h0x-core bridge

```text
Remote control from paired chat accounts: pair, list, lock, audit log

Usage: h0x-core bridge [OPTIONS] <COMMAND>

Commands:
  pair      Print a one-time pairing code (8 characters, valid 10 minutes, single use)
  unpair    Remove a paired account (its id in `bridge ls`), or every one
  ls        List paired accounts and whether remote control is locked
  lock      Refuse every remote command until `bridge unlock` on this machine
  unlock    Allow remote commands again (only here, never remotely)
  reset     Move state.json aside (kept as state.json.bad-<time>) and start empty: no paired accounts, unlocked. For a corrupt state; only here
  log       The last audit log entries: every remote command and pairing attempt
  qr        A QR code for some text: terminal blocks, or with --json {"size": N, "rows": ["0101...", ...]}
  telegram  The Telegram bot's settings
  spaces    Store the app's saved spaces for the bot's /projects: a JSON file of [{"name": "...", "folder": "/absolute/path"}] (at most 1000), or --clear
  run       Run the Telegram bot until stopped: answers paired accounts, sends notices. Under core: h0x-core run --bg --keep -- h0x-core bridge run
  web       Serve the web panel until stopped: a page and a WebSocket API for paired devices. On 127.0.0.1; --lan: this machine's private network address (plain http); --tailscale: its Tailscale address
  login     The web panel's browser login (user, password and an authenticator code)
  tunnel    Turn "access from anywhere" (a Cloudflare tunnel) on or off for the running web panel
  help      Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge lock

```text
Refuse every remote command until `bridge unlock` on this machine

Usage: h0x-core bridge lock [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge log

```text
The last audit log entries: every remote command and pairing attempt

Usage: h0x-core bridge log [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -n <N>      How many entries [default: 20]
  -h, --help  Print help
```

## h0x-core bridge login

```text
The web panel's browser login (user, password and an authenticator code)

Usage: h0x-core bridge login [OPTIONS] <COMMAND>

Commands:
  status  Whether a login is set, for whom, and how many recovery codes are left
  set     Set (or replace) the login: prints the authenticator link and QR code and 10 recovery codes once, and signs out every browser signed in with the old login
  off     Turn the login off and sign out the browsers signed in with it
  help    Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge login off

```text
Turn the login off and sign out the browsers signed in with it

Usage: h0x-core bridge login off [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge login set

```text
Set (or replace) the login: prints the authenticator link and QR code and 10 recovery codes once, and signs out every browser signed in with the old login

Usage: h0x-core bridge login set [OPTIONS] --user <USER>

Options:
      --json            JSON output even in a terminal
      --user <USER>     The user name (1 to 64 letters, digits, '.', '_' or '-')
      --generate        Make up a strong password and print it once
      --password-stdin  Read the password (12 to 1024 characters) from the first line of stdin
  -h, --help            Print help
```

## h0x-core bridge login status

```text
Whether a login is set, for whom, and how many recovery codes are left

Usage: h0x-core bridge login status [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge ls

```text
List paired accounts and whether remote control is locked

Usage: h0x-core bridge ls [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge pair

```text
Print a one-time pairing code (8 characters, valid 10 minutes, single use)

Usage: h0x-core bridge pair [OPTIONS]

Options:
      --json                   JSON output even in a terminal
      --transport <TRANSPORT>  Where the account to pair writes from [default: telegram] [possible values: telegram, web]
      --link                   The code as a full link and QR code: to your Telegram bot, or (--transport web) the running web panel
  -h, --help                   Print help
```

## h0x-core bridge qr

```text
A QR code for some text: terminal blocks, or with --json {"size": N, "rows": ["0101...", ...]}

Usage: h0x-core bridge qr [OPTIONS] <TEXT>

Arguments:
  <TEXT>  The text to encode (a pairing link, say)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge reset

```text
Move state.json aside (kept as state.json.bad-<time>) and start empty: no paired accounts, unlocked. For a corrupt state; only here

Usage: h0x-core bridge reset [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge run

```text
Run the Telegram bot until stopped: answers paired accounts, sends notices. Under core: h0x-core run --bg --keep -- h0x-core bridge run

Usage: h0x-core bridge run [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge spaces

```text
Store the app's saved spaces for the bot's /projects: a JSON file of [{"name": "...", "folder": "/absolute/path"}] (at most 1000), or --clear

Usage: h0x-core bridge spaces [OPTIONS]

Options:
      --clear        Remove the stored spaces instead
      --json         JSON output even in a terminal
      --file <PATH>  The JSON file to read
  -h, --help         Print help
```

## h0x-core bridge telegram

```text
The Telegram bot's settings

Usage: h0x-core bridge telegram [OPTIONS] <COMMAND>

Commands:
  token  Store the bot token from @BotFather, read from stdin (not shown as you type) or from the first line of a file. The file is left for you to delete
  help   Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge telegram token

```text
Store the bot token from @BotFather, read from stdin (not shown as you type) or from the first line of a file. The file is left for you to delete

Usage: h0x-core bridge telegram token [OPTIONS]

Options:
      --clear        Remove the stored token instead
      --json         JSON output even in a terminal
      --file <PATH>  Read the token from the first line of this file instead of stdin
      --check        Ask Telegram first, and store the token only if it accepts it
  -h, --help         Print help
```

## h0x-core bridge tunnel

```text
Turn "access from anywhere" (a Cloudflare tunnel) on or off for the running web panel

Usage: h0x-core bridge tunnel [OPTIONS] <COMMAND>

Commands:
  on    Start a tunnel to the running panel and print a pairing link through it
  off   Stop the tunnel
  help  Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge tunnel off

```text
Stop the tunnel

Usage: h0x-core bridge tunnel off [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge tunnel on

```text
Start a tunnel to the running panel and print a pairing link through it

Usage: h0x-core bridge tunnel on [OPTIONS]

Options:
      --for <MINUTES>  Stop the tunnel after this many minutes (1 to 1440) [default: 60]
      --json           JSON output even in a terminal
      --yes            Download the pinned cloudflared without asking, if none is on PATH
  -h, --help           Print help
```

## h0x-core bridge unlock

```text
Allow remote commands again (only here, never remotely)

Usage: h0x-core bridge unlock [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge unpair

```text
Remove a paired account (its id in `bridge ls`), or every one

Usage: h0x-core bridge unpair [OPTIONS] [ID]

Arguments:
  [ID]  

Options:
      --all   
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core bridge web

```text
Serve the web panel until stopped: a page and a WebSocket API for paired devices. On 127.0.0.1; --lan: this machine's private network address (plain http); --tailscale: its Tailscale address

Usage: h0x-core bridge web [OPTIONS]

Options:
      --json                       JSON output even in a terminal
      --lan                        Listen on this machine's private LAN address instead of 127.0.0.1
      --tailscale                  Listen on this machine's Tailscale address, so a phone on your tailnet reaches it from anywhere
      --port <PORT>                The port (0: any free one) [default: 8377]
      --via <MACHINE>              Reach it through your VPS: the name of an ssh machine (`machine add`). Opens a reverse port on the server's loopback; your HTTPS proxy there serves it
      --public-host <PUBLIC_HOST>  The DNS name your HTTPS proxy serves, for the pairing link
      --remote-port <REMOTE_PORT>  The port on the server's loopback [default: 8377]
      --tunnel                     Also reach it from anywhere through a Cloudflare tunnel (end-to-end encrypted; Cloudflare delivers the page)
      --for <MINUTES>              Stop the tunnel after this many minutes (1 to 1440) [default: 60]
      --yes                        Download the pinned cloudflared without asking, if none is on PATH
  -h, --help                       Print help
```

## h0x-core connect

```text
Speak the protocol over stdin/stdout (`ssh box h0x-core connect`)

Usage: h0x-core connect [OPTIONS]

Options:
      --json               JSON output even in a terminal
      --session <SESSION>  The h0x-core session to reach, like H0X_CORE_SESSION (one command that reads the same in sh, cmd and PowerShell)
  -h, --help               Print help
```

## h0x-core events

```text
Follow fact changes as they happen (one JSON line each when piped)

Usage: h0x-core events [OPTIONS]

Options:
      --json                       JSON output even in a terminal
      --terminal <TERMINAL>        Only this terminal
      --children-of <CHILDREN_OF>  Only children of this terminal
      --label <K=V>                Only terminals carrying all of these labels (repeatable)
  -h, --help                       Print help
```

## h0x-core exec

```text
Run one program without a terminal, here or on a machine: exactly what it wrote, and its exit code

Usage: h0x-core exec [OPTIONS] <ARGV>...

Arguments:
  <ARGV>...  Program and arguments, run as given (no shell)

Options:
      --json               JSON output even in a terminal
      --on <MACHINE>       Run it on another machine (see `h0x-core machine ls`)
      --cwd <CWD>          Working directory (default: where h0x-core runs; through the API, the core's; with --on, that machine's home)
      --env <K=V>          Set on top of the core's environment, key=value (repeatable)
      --timeout <TIMEOUT>  Seconds before it and everything it started are ended (default 60, at most 600)
  -i, --stdin              Feed what is piped into h0x-core to its stdin
  -h, --help               Print help
```

## h0x-core extensions

```text
The skill and MCP blocker: what is on hold, and what you allow or keep off

Usage: h0x-core extensions [OPTIONS] <COMMAND>

Commands:
  list    What is on hold, blocked, logged and recently decided
  start   Look at everything now; what changed or looks risky goes on hold
  allow   Allow items on hold, each as its `key` and `digest` from `list --json`
  block   Keep an item off
  undo    Take back the last decision on an item
  report  Write the block log as one HTML file into an existing folder
  help    Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core extensions allow

```text
Allow items on hold, each as its `key` and `digest` from `list --json`

Usage: h0x-core extensions allow [OPTIONS] <KEY DIGEST>...

Arguments:
  <KEY DIGEST>...  

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core extensions block

```text
Keep an item off

Usage: h0x-core extensions block [OPTIONS] <KEY>

Arguments:
  <KEY>  The item's `key` from `extensions list --json`

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core extensions list

```text
What is on hold, blocked, logged and recently decided

Usage: h0x-core extensions list [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core extensions report

```text
Write the block log as one HTML file into an existing folder

Usage: h0x-core extensions report [OPTIONS] <FOLDER>

Arguments:
  <FOLDER>  An existing folder, as a full path

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core extensions start

```text
Look at everything now; what changed or looks risky goes on hold

Usage: h0x-core extensions start [OPTIONS]

Options:
      --hold-all  On the first check, new items go on hold too, instead of being allowed as they are
      --json      JSON output even in a terminal
  -h, --help      Print help
```

## h0x-core extensions undo

```text
Take back the last decision on an item

Usage: h0x-core extensions undo [OPTIONS] <KEY>

Arguments:
  <KEY>  The item's `key` from `extensions list --json`

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core file

```text
Read, write or edit a file here or on a machine: an agent's hands there

Usage: h0x-core file [OPTIONS] <COMMAND>

Commands:
  read   Print a text file, or lines of it (--offset, --limit)
  write  Write what is piped in as the file, making missing folders
  edit   Replace exact text found once (--old X --new Y, repeatable); all or none
  help   Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core file edit

```text
Replace exact text found once (--old X --new Y, repeatable); all or none

Usage: h0x-core file edit [OPTIONS] --old <OLD> --new <NEW> <PATH>

Arguments:
  <PATH>  The file: absolute, or from `cwd`

Options:
      --json          JSON output even in a terminal
      --on <MACHINE>  On another machine (see `h0x-core machine ls`)
      --cwd <CWD>     Where a relative path starts (default: where h0x-core runs; through the API, the core's; with --on, that machine's home)
      --old <OLD>     Exact text found once in the file (repeatable, paired with --new in order)
      --new <NEW>     What replaces it
  -h, --help          Print help
```

## h0x-core file read

```text
Print a text file, or lines of it (--offset, --limit)

Usage: h0x-core file read [OPTIONS] <PATH>

Arguments:
  <PATH>  The file: absolute, or from `cwd`

Options:
      --json             JSON output even in a terminal
      --on <MACHINE>     On another machine (see `h0x-core machine ls`)
      --cwd <CWD>        Where a relative path starts (default: where h0x-core runs; through the API, the core's; with --on, that machine's home)
      --offset <OFFSET>  The first line to give, from 1
      --limit <LIMIT>    At most this many lines (default: all, up to 8 MB)
  -h, --help             Print help
```

## h0x-core file write

```text
Write what is piped in as the file, making missing folders

Usage: h0x-core file write [OPTIONS] <PATH>

Arguments:
  <PATH>  The file: absolute, or from `cwd`

Options:
      --json          JSON output even in a terminal
      --on <MACHINE>  On another machine (see `h0x-core machine ls`)
      --cwd <CWD>     Where a relative path starts (default: where h0x-core runs; through the API, the core's; with --on, that machine's home)
      --allow-empty   Write an empty file when nothing comes in
  -h, --help          Print help
```

## h0x-core get

```text
Show one terminal

Usage: h0x-core get [OPTIONS] [TERMINAL]

Arguments:
  [TERMINAL]  The terminal: `t7`, a name, or `machine/t7`

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core interrupt

```text
Press the stop key and report what happened

Usage: h0x-core interrupt [OPTIONS] [TERMINAL]

Arguments:
  [TERMINAL]  The terminal: `t7`, a name, or `machine/t7`

Options:
      --json               JSON output even in a terminal
      --timeout <TIMEOUT>  Seconds to watch for an effect (default 10)
  -h, --help               Print help
```

## h0x-core keep

```text
Keep a live terminal after loss (--off disables)

Usage: h0x-core keep [OPTIONS] <TERMINAL>

Arguments:
  <TERMINAL>  The terminal: `t7`, a name, or `machine/t7`

Options:
      --json  JSON output even in a terminal
      --off   Keep this live terminal after loss. Existing streams end with the loss reason; reattach after `restarted`
  -h, --help  Print help
```

## h0x-core keys

```text
Press named keys (enter, esc, up, ctrl+c, alt+x, f5, a...)

Usage: h0x-core keys [OPTIONS] <TERMINAL> <KEYS>...

Arguments:
  <TERMINAL>  The terminal: `t7`, a name, or `machine/t7`
  <KEYS>...   Key names: enter, esc, tab, up, ctrl+c, alt+x, f5, a, ...

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core kill

```text
End a terminal's program (hangup, then escalate)

Usage: h0x-core kill [OPTIONS] [TERMINAL]

Arguments:
  [TERMINAL]  The terminal: `t7`, a name, or `machine/t7`

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core label

```text
Set labels (key=value; key= removes)

Usage: h0x-core label [OPTIONS] <TERMINAL> <K=V>...

Arguments:
  <TERMINAL>  The terminal: `t7`, a name, or `machine/t7`
  <K=V>...    Labels to set, key=value; `key=` removes one

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core ls

```text
List live terminals

Usage: h0x-core ls [OPTIONS]

Options:
      --all          Include finished terminals
      --json         JSON output even in a terminal
      --label <K=V>  Only terminals carrying all of these labels (repeatable)
  -h, --help         Print help
```

## h0x-core machine

```text
Other machines, reached over ssh

Usage: h0x-core machine [OPTIONS] <COMMAND>

Commands:
  add     Add a machine you reach with ssh: h0x-core machine add vps
  ls      List the machines added here
  login   Log in again (a password or code) after the machine says it needs one. On Windows: reconnect once its SSH keys work
  update  Copy this h0x-core there and restart h0x-core there (its terminals keep running)
  rename  Give a machine a new name here
  rm      Forget a machine (its terminals keep running there)
  help    Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core machine add

```text
Add a machine you reach with ssh: h0x-core machine add vps

Usage: h0x-core machine add [OPTIONS] [TARGET]

Arguments:
  [TARGET]  How ssh reaches it: `vps`, `can@10.0.0.7`, `can@10.0.0.7:2222`, a Host from ~/.ssh/config

Options:
      --json               JSON output even in a terminal
      --via <COMMAND>      Reach it with this command instead of ssh: it is given a shell line to run there as its last argument, like ssh (`ssh -p 2222 -i key user@ip`, `fly ssh console -a app --pty=false -C`). It must pass bytes both ways untouched and ask nothing. Needs --name
      --temp               Mark it short-lived (a sandbox for a task), so clients can show it apart from machines that stay. h0x-core treats it like any other; remove it with `h0x-core machine rm`
      --install            Copy this h0x-core there when it has none or one too old, without asking (for scripts; in a terminal you are asked)
      --name <NAME>        What to call it here (default: the target's host)
      --session <SESSION>  The h0x-core session on that machine (default: its default)
  -h, --help               Print help
```

## h0x-core machine login

```text
Log in again (a password or code) after the machine says it needs one. On Windows: reconnect once its SSH keys work

Usage: h0x-core machine login [OPTIONS] <MACHINE>

Arguments:
  <MACHINE>  The machine's name

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core machine ls

```text
List the machines added here

Usage: h0x-core machine ls [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core machine rename

```text
Give a machine a new name here

Usage: h0x-core machine rename [OPTIONS] <MACHINE> <NEW_NAME>

Arguments:
  <MACHINE>   The machine's name now
  <NEW_NAME>  Its new name. Addresses with the old one stop working

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core machine rm

```text
Forget a machine (its terminals keep running there)

Usage: h0x-core machine rm [OPTIONS] <MACHINE>

Arguments:
  <MACHINE>  The machine's name

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core machine update

```text
Copy this h0x-core there and restart h0x-core there (its terminals keep running)

Usage: h0x-core machine update [OPTIONS] <MACHINE>

Arguments:
  <MACHINE>  The machine's name

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core put

```text
Send a local file beside a terminal (on its machine); prints where it landed

Usage: h0x-core put [OPTIONS] <TERMINAL> <FILE>

Arguments:
  <TERMINAL>  The terminal: `t7`, a name, or `machine/t7`
  <FILE>      The file's name, kept so `.png` stays `.png` (CLI: the local file to send)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core read

```text
Print a terminal's screen and history

Usage: h0x-core read [OPTIONS] [TERMINAL]

Arguments:
  [TERMINAL]  The terminal: `t7`, a name, or `machine/t7`

Options:
      --json           JSON output even in a terminal
      --lines <LINES>  Lines of history above the screen [default: 0]
  -h, --help           Print help
```

## h0x-core rm

```text
Remove a finished terminal

Usage: h0x-core rm [OPTIONS] [TERMINAL]

Arguments:
  [TERMINAL]  The terminal: `t7`, a name, or `machine/t7`

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core run

```text
Start a program, or a template by name with its task: h0x-core run reviewer "review src/x.rs"

Usage: h0x-core run [OPTIONS] [ARGV]...

Arguments:
  [ARGV]...  Program and arguments, or a template name and its task. With neither argv nor line: that machine's own shell

Options:
      --json               JSON output even in a terminal
      --name <NAME>        Name, unique among live terminals: 1-32 of a-z 0-9 - _ 
      --cwd <CWD>          Working directory (default: where h0x-core runs; through the API, the core's; with --on, that machine's home)
      --on <MACHINE>       Run it on another machine (see `h0x-core machine ls`); its address is `machine/t7`
      --label <K=V>        Labels, key=value (repeatable)
      --parent <PARENT>    Parent terminal (default: the terminal it is started from)
      --no-parent          No parent, even when started from a terminal
      --no-notify          Don't type notes about it into its parent
      --outlive-parent     Keep it running when its parent's program ends (by default it ends too)
      --rm                 Remove it right after it exits (once a waiting parent has the exit code)
      --keep               Replace lost programs with a shell in place, never re-run the original command
      --bg                 Start it and come back at once (a server, several workers)
      --timeout <TIMEOUT>  Seconds before a wait checks in, leaving it running (default: config `wait_timeout`, else 180)
  -h, --help               Print help
```

## h0x-core safe

```text
The agent security guard for Claude Code: status, install, and what it caught

Usage: h0x-core safe [OPTIONS] <COMMAND>

Commands:
  status   Whether the guard is installed, what an install needs, and the guards running now
  install  Download and install the guard (uv and safeagents, pinned and checked) into Hyper-0x's own folder
  calls    The guard's newest calls that were flagged or blocked, newest first
  review   Check a finished Claude Code session with the guard's checks, offline (needs the guard installed)
  scrub    Save a copy of a Claude Code session with keys, emails, home folders and public IPs redacted (the session is not changed)
  help     Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core safe calls

```text
The guard's newest calls that were flagged or blocked, newest first

Usage: h0x-core safe calls [OPTIONS]

Options:
      --json           JSON output even in a terminal
      --limit <LIMIT>  How many (1 to 200) [default: 50]
  -h, --help           Print help
```

## h0x-core safe install

```text
Download and install the guard (uv and safeagents, pinned and checked) into Hyper-0x's own folder

Usage: h0x-core safe install [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core safe review

```text
Check a finished Claude Code session with the guard's checks, offline (needs the guard installed)

Usage: h0x-core safe review [OPTIONS] --session <SESSION> --cwd <CWD>

Options:
      --json               JSON output even in a terminal
      --session <SESSION>  The session's id (the file name in Claude's projects folder, without .jsonl)
      --cwd <CWD>          The folder the session ran in
  -h, --help               Print help
```

## h0x-core safe scrub

```text
Save a copy of a Claude Code session with keys, emails, home folders and public IPs redacted (the session is not changed)

Usage: h0x-core safe scrub [OPTIONS] --session <SESSION> --cwd <CWD>

Options:
      --json               JSON output even in a terminal
      --session <SESSION>  The session's id (the file name in Claude's projects folder, without .jsonl)
      --cwd <CWD>          The folder the session ran in
  -h, --help               Print help
```

## h0x-core safe status

```text
Whether the guard is installed, what an install needs, and the guards running now

Usage: h0x-core safe status [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core schema

```text
Every API method with its JSON Schema, for app builders

Usage: h0x-core schema [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core send

```text
Paste text into a terminal and press Enter (waits for a person's unfinished draft)

Usage: h0x-core send [OPTIONS] <TERMINAL> <TEXT>

Arguments:
  <TERMINAL>  The terminal: `t7`, a name, or `machine/t7`
  <TEXT>      Pasted, then submitted with Enter

Options:
      --force              Type even if the program is blocked (it may answer its dialog)
      --json               JSON output even in a terminal
      --if <STATUS>        Only type if the status is exactly this [possible values: idle, working]
      --wait               Then wait for the turn this send started
      --timeout <TIMEOUT>  With wait: seconds before it checks in (default: config, else 180)
  -h, --help               Print help
```

## h0x-core server

```text
Start, stop or inspect the core

Usage: h0x-core server [OPTIONS] <COMMAND>

Commands:
  start    
  stop     
  status   
  restart  Restart the core (e.g. after an update); programs keep running
  help     Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core server restart

```text
Restart the core (e.g. after an update); programs keep running

Usage: h0x-core server restart [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core server start

```text
Usage: h0x-core server start [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core server status

```text
Usage: h0x-core server status [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core server stop

```text
Usage: h0x-core server stop [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core session

```text
Agent sessions (Claude Code, Codex, OpenCode): list, resume, trash

Usage: h0x-core session [OPTIONS] <COMMAND>

Commands:
  list    Agent sessions that ran in a folder (default: here), newest first
  resume  The command that resumes a session (run it in the folder it ran in)
  trash   Move a session's files to the trash (Recycle Bin, Trash), never deleting them
  help    Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core session list

```text
Agent sessions that ran in a folder (default: here), newest first

Usage: h0x-core session list [OPTIONS] [FOLDER]

Arguments:
  [FOLDER]  The folder they ran in: absolute, or from where h0x-core runs (through the API, the core's folder; with --on, that machine's home) [default: .]

Options:
      --json          JSON output even in a terminal
      --on <MACHINE>  On another machine (see `h0x-core machine ls`)
  -h, --help          Print help
```

## h0x-core session resume

```text
The command that resumes a session (run it in the folder it ran in)

Usage: h0x-core session resume [OPTIONS] <AGENT> <ID>

Arguments:
  <AGENT>  Its agent: `claude`, `codex`, `opencode`, or another the runtime resumes (`copilot`, `qwen`, `grok`, ...)
  <ID>     The agent's id for it, in that agent's shape (Claude Code and Codex: a UUID; OpenCode: `ses_...`)

Options:
      --json          JSON output even in a terminal
      --on <MACHINE>  On another machine (see `h0x-core machine ls`)
  -h, --help          Print help
```

## h0x-core session trash

```text
Move a session's files to the trash (Recycle Bin, Trash), never deleting them

Usage: h0x-core session trash [OPTIONS] <AGENT> <ID>

Arguments:
  <AGENT>  Its agent: `claude`, `codex`, `opencode`, or another the runtime resumes (`copilot`, `qwen`, `grok`, ...)
  <ID>     The agent's id for it, in that agent's shape (Claude Code and Codex: a UUID; OpenCode: `ses_...`)

Options:
      --json          JSON output even in a terminal
      --on <MACHINE>  On another machine (see `h0x-core machine ls`)
  -h, --help          Print help
```

## h0x-core skills

```text
Check the skills and MCP servers an agent can use: scan, last report, quarantine, install the scanner

Usage: h0x-core skills [OPTIONS] <COMMAND>

Commands:
  scan        Check every skill and MCP config now (own checks plus SkillSpector when installed) and save the report
  report      Print the last saved report, without scanning again
  quarantine  Move a skill the last report lists to `skills-quarantine` beside its skills folder (nothing is deleted)
  install     Download and install the skill scanner (SkillSpector, pinned and offline) into Hyper-0x's own folder
  help        Print this message or the help of the given subcommand(s)

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core skills install

```text
Download and install the skill scanner (SkillSpector, pinned and offline) into Hyper-0x's own folder

Usage: h0x-core skills install [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core skills quarantine

```text
Move a skill the last report lists to `skills-quarantine` beside its skills folder (nothing is deleted)

Usage: h0x-core skills quarantine [OPTIONS] <PATH>

Arguments:
  <PATH>  The skill's folder

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core skills report

```text
Print the last saved report, without scanning again

Usage: h0x-core skills report [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core skills scan

```text
Check every skill and MCP config now (own checks plus SkillSpector when installed) and save the report

Usage: h0x-core skills scan [OPTIONS]

Options:
      --cwd <CWD>  The project whose `.claude/skills` and `.mcp.json` count (default: here)
      --json       JSON output even in a terminal
  -h, --help       Print help
```

## h0x-core templates

```text
Templates you can run by name (~/.config/h0x-core/templates)

Usage: h0x-core templates [OPTIONS]

Options:
      --json  JSON output even in a terminal
  -h, --help  Print help
```

## h0x-core update

```text
Swap this h0x-core for another build and restart (terminals keep running)

Usage: h0x-core update [OPTIONS]

Options:
      --from <FILE>       A release archive (h0x-core-<target>.tar.gz or .zip) to use, with its .minisig beside it (default: download the latest release)
      --json              JSON output even in a terminal
      --signature <FILE>  The signature of --from, if not <FILE>.minisig
      --check             Only check the signature of --from: nothing is swapped, no core starts
      --version <X.Y.Z>   At least this release (`0.1.4`): nothing changes when this h0x-core is already that or newer
      --force             Allow an older version (saved state only moves forward), or a release of another protocol generation
  -h, --help              Print help
```

## h0x-core wait

```text
Wait for your children (--children any) or one terminal; a message to you also ends it

Usage: h0x-core wait [OPTIONS] [TERMINAL]

Arguments:
  [TERMINAL]
          The terminal; with `children`, whose children (default: the caller)

Options:
      --children <CHILDREN>
          Wait on children instead: all = until none is working, any = news or a message to you.
          
          `all`: until none of the children is working (one that hasn't reported yet counts as working). `any`: the parent's unseen news (a turn ended, it blocked, it hit an error, it exited), else the next child to stop working; for the parent itself, also a message typed into it while it worked (reason `message`). With no news, message or working child, `any` returns at once with an empty list; if a machine holding children can't be reached, it waits on instead. A child with a sent launch task counts as working until its turn advances past delivery, or it reports done, blocked, error, or exits. Startup idle does not complete that task in either mode. Without a launch task, idle still counts as stopped.
          
          [possible values: any, all]

      --json
          JSON output even in a terminal

      --output <OUTPUT>
          For programs, not agents: end when output printed after the wait started contains this text (plain text, escape sequences stripped). Blocked, error or exit end it too

      --timeout <TIMEOUT>
          Seconds before it checks in (default: config `wait_timeout`, else 180)

  -h, --help
          Print help (see a summary with '-h')
```
