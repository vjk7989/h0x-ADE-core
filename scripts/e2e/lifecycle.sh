#!/usr/bin/env bash
# Does a person's install survive its life: update, uninstall and install again, a
# first install, a broken update? Only the PUBLIC releases are used.
#   E2E_ROOT=/tmp/lc bash scripts/e2e/lifecycle.sh
# Every check prints PASS, FAIL or NOTE with an id; the run goes on after a failure and
# ends with a table (also $E2E_ROOT/result.md and $GITHUB_STEP_SUMMARY). Logs: $E2E_ROOT/log.
# U_ARCHIVE (optional): a release build not published yet (h0x-ade-<os>-<arch>.tar.gz). The U cases
# then run first: the updater of the public old apps puts it in from a staged folder, as after a
# checked download.
# Each case has its own home under E2E_ROOT. On Windows the public installers write the
# user's registry, so there it runs on GitHub Actions only.
# Needs: curl, tar; Linux also xvfb-run; the U cases also python.
set -uo pipefail

: "${E2E_ROOT:?E2E_ROOT is not set}"
case "$(uname -s)" in
  Linux) os=linux ;;
  Darwin) os=macos ;;
  MINGW* | MSYS* | CYGWIN*) os=windows ;;
  *) echo "no build for $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) echo "no build for $(uname -m)" >&2; exit 1 ;;
esac
if [ "$os" = windows ] && [ "${GITHUB_ACTIONS:-}" != true ]; then
  echo "on Windows this changes the real user's PATH and registry: GitHub Actions only" >&2; exit 1
fi
local_mac=
if [ "$os" = macos ] && [ "${GITHUB_ACTIONS:-}" != true ]; then
  # A person's Mac: a clean environment, so none of their variables reaches the app, core or
  # installers, and none of their programs is found on PATH.
  [ -n "${LC_CLEAN:-}" ] || exec env -i LC_CLEAN=1 PATH=/usr/bin:/bin:/usr/sbin:/sbin E2E_ROOT="$E2E_ROOT" \
    U_ARCHIVE="${U_ARCHIVE:-}" U_ONLY="${U_ONLY:-}" U_CASES="${U_CASES:-}" P_ONLY="${P_ONLY:-}" APP_NEW="${APP_NEW:-}" CORE_NEW="${CORE_NEW:-}" RT_NEW="${RT_NEW:-}" /bin/bash "$0"
  local_mac=1
fi
# One display for the whole run.
if [ "$os" = linux ] && [ -z "${DISPLAY:-}" ]; then exec xvfb-run -a bash "$0"; fi

mkdir -p "$E2E_ROOT"
root=$(cd "$E2E_ROOT" && pwd -P)
bashx=bash
if [ "$os" = windows ]; then
  root=$(cygpath -m "$root")
  bashx=$(cygpath -m "$(command -v bash)")
  # Arguments like /VERYSILENT and JSON stay as written; paths here are all C:/ ones.
  export MSYS2_ARG_CONV_EXCL='*' MSYS_NO_PATHCONV=1
fi
log=$root/log
rm -rf "$log"
mkdir -p "$log" "$root/tools" "$root/dl"
rows=$log/rows.md
: >"$rows"
if [ -n "$local_mac" ]; then
  # One relaunch path of the app uses `open`, which would start it in the real home.
  mkdir -p "$root/tools/bin"
  printf '#!/bin/sh\nexec "$1/Contents/MacOS/HyperOx"\n' >"$root/tools/bin/open"
  chmod 755 "$root/tools/bin/open"
fi

case $os in
  linux) exe=h0x-ade syscurl=curl ;;
  macos) exe=Contents/MacOS/HyperOx syscurl=/usr/bin/curl ;;
  windows) exe=h0x-ade.exe syscurl=/c/Windows/System32/curl.exe ;;
esac

# The versions this run starts from. The targets (APP_NEW, CORE_NEW, RT_NEW) are read from the
# releases unless the caller sets them.
APP_OLD=0.1.52 CORE_OLD=0.1.30 RT_OLD=0.9.17 CORE_OLDEST=0.1.26
app_rel=https://github.com/hyper-0x/h0x-ADE-Releases/releases
core_rel=https://github.com/hyper-0x/h0x-ADE-Core-Releases/releases
rt_rel=https://github.com/hyper-0x/h0x-ADE-Runtime-Releases/releases

# --- results
fails=0
row() {
  local detail
  detail=$(printf '%s' "${3:-}" | tr '\n\r|' '  /' | head -c 400)
  printf '%s  %s%s\n' "$1" "$2" "${detail:+  -- $detail}"
  echo "| $2 | $1 | $detail |" >>"$rows"
}
pass() { row PASS "$1" "${2:-}"; }
fail() { row FAIL "$1" "${2:-}"; fails=$((fails + 1)); }
note() { row NOTE "$1" "${2:-}"; }
# is ID GOT WANT
is() { if [ "$2" = "$3" ]; then pass "$1" "$2"; else fail "$1" "it is '$2', not '$3'"; fi; }
poll() { local end=$((SECONDS + $1)); shift; while [ "$SECONDS" -lt "$end" ]; do "$@" >/dev/null 2>&1 && return 0; sleep 0.5; done; return 1; }
bounded() {
  local secs=$1 pid dog rc
  shift
  "$@" </dev/null &
  pid=$!
  (sleep "$secs"; kill "$pid" 2>/dev/null) >/dev/null 2>&1 &
  dog=$!
  wait "$pid"; rc=$?
  kill "$dog" 2>/dev/null
  return "$rc"
}

version_in() { sed -n 's/.*"version": *"\([^"]*\)".*/\1/p' "$1" 2>/dev/null | head -n 1; }
number() { grep -Eo '[0-9]+\.[0-9]+\.[0-9]+' | head -n 1; }
ver() { "$1" --version 2>/dev/null | number; }
core_running() { "$HC" server status --json 2>/dev/null | grep -Eo '"version": *"[^"]*"' | head -n 1 | number; }
fetch() { curl -fsSL --retry 3 --proto '=https' --proto-redir '=https' "$1" -o "$2"; }
winps() { env -u PSModulePath powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass "$@"; }

# --- homes: new_home NAME makes and enters an empty, isolated home.
homes=()
new_home() {
  name=$1
  h=$root/$name/h
  ade=$h/.config/h0x-ade
  if [ "$os" = windows ]; then
    # Programs get backslashes, as on a real machine; the script keeps C:/ copies (h, lad, ade).
    lad=$h/AppData/Local
    export HOME=$(cygpath -w "$h") USERPROFILE=$(cygpath -w "$h")
    export APPDATA=$(cygpath -w "$h/AppData/Roaming") LOCALAPPDATA=$(cygpath -w "$lad")
    export TEMP=$(cygpath -w "$lad/Temp") TMP=$(cygpath -w "$lad/Temp") H0X_ADE_HOME=$(cygpath -w "$ade")
    mkdir -p "$h/AppData/Roaming/Microsoft/Windows/Start Menu/Programs" "$lad/Temp"
    menu=$(winps -Command '[Environment]::GetFolderPath("Programs")' | tr -d '\r')
    menu=$(cygpath -m "${menu:-$h/AppData/Roaming/Microsoft/Windows/Start Menu/Programs}")
  else
    export HOME=$h USERPROFILE=$h H0X_ADE_HOME=$ade
    export XDG_CONFIG_HOME=$h/.config XDG_STATE_HOME=$h/.local/state XDG_DATA_HOME=$h/.local/share XDG_CACHE_HOME=$h/.cache
    export XDG_RUNTIME_DIR=$h/run TMPDIR=$h/tmp
    mkdir -p "$XDG_RUNTIME_DIR" "$TMPDIR"
    chmod 700 "$XDG_RUNTIME_DIR"
  fi
  export H0X_CORE_SESSION=e2e H0X_SESSION=e2e
  # macOS frameworks take the home from the user record, not from HOME.
  [ -z "$local_mac" ] || export CFFIXED_USER_HOME=$h
  # Without it a Windows start from a shell logs nowhere.
  export H0X_ADE_LOG=warn,h0x_ade=info
  case $os in
    linux) inst=$h/.local/share/h0x-ade HC=$h/.local/bin/h0x-core HRT=$h/.local/bin/h0x ;;
    macos) inst=$h/Applications/HyperOx.app HC=$h/.local/bin/h0x-core HRT=$h/.local/bin/h0x ;;
    windows)
      inst=$lad/Programs/h0x-ade
      HC=$lad/Programs/h0x-core/h0x-core.exe
      HRT=$lad/Programs/HyperOx/bin/h0x.exe
      ;;
  esac
  HX=$inst/$exe
  data=$h/lc-data
  applog=$log/$name-app.log
  ilog=$log/$name-install.log
  mkdir -p "$data" "$ade"
  homes+=("$name")
}

# A person who has been through the welcome: signed-in screen skipped, terms agreed, updates on,
# analytics off.
seed() {
  echo 1 >"$ade/signin-done"
  echo '{"consent": {"version": "beta-1", "at": 1700000000}, "check_updates": true, "share_analytics": false}' >"$ade/settings.json"
  echo '{"frame.welcomed": "finished"}' >"$ade/shared.json"
  echo "my own notes, nothing may touch them" >"$ade/e2e-user-file.txt"
  cp "$ade/settings.json" "$ade/e2e-user-file.txt" "$data/"
}

# The updater's folders and receipt beside the install (macOS adds .noindex).
beside() { if [ "$os" = macos ]; then echo "$inst.$1.noindex"; else echo "$inst.$1"; fi; }
staged_is() { [ "$(version_in "$(beside new.json)")" = "$1" ]; }

# --- the app
status() { "$HX" status; }
no_status() { ! status; }
app_pid=
app_procs() {
  if [ "$os" = windows ]; then
    [ -n "$(winps -Command "Get-Process | Where-Object { \$_.Path -like '*$(cygpath -w "$HX")' } | ForEach-Object Id" | tr -d '\r')" ]
  else
    pgrep -f "^$HX( |\$)" >/dev/null
  fi
}
no_app() { ! app_procs; }
# Kills this case's app (and its downloads) as a crash or a power cut would.
kill_app() {
  if [ "$os" = windows ]; then
    winps -Command "Get-CimInstance Win32_Process | Where-Object { \$_.ExecutablePath -like '*$(cygpath -w "$inst")\\*' -or (\$_.Name -eq 'curl.exe' -and \$_.CommandLine -like '*h0x-ade*') } | ForEach-Object { Stop-Process -Id \$_.ProcessId -Force -ErrorAction SilentlyContinue }"
  else
    kill -9 $(pgrep -f "^$HX( |\$)") $(pgrep -f "curl .*$root/$name/") 2>/dev/null
  fi
  app_pid=
  sleep 2
}
start_app() {
  local path d
  if [ "$os" = windows ]; then
    path=
    for d in "$(dirname "$HC")" "$(dirname "$HRT")"; do path=$path$(cygpath -u "$d"):; done
    # As on every PC, powershell is on PATH: h0x installs its own update with it.
    path=$path/c/Windows/System32:/c/Windows:/c/Windows/System32/WindowsPowerShell/v1.0:/usr/bin
  else
    path=$(dirname "$HC"):$h/.local/bin:/usr/bin:/bin:/usr/sbin:/sbin
    [ -z "$local_mac" ] || path=$root/tools/bin:$path
  fi
  cd "$h" || return 1
  PATH=$path "$HX" >>"$applog" 2>&1 </dev/null &
  app_pid=$!
  cd "$root" || return 1
}
# open_app ID: started and answering.
open_app() {
  start_app
  if poll 90 status; then return 0; fi
  fail "$1" "the main window never answered. status says: $("$HX" status 2>&1 | tr '\n' ' ') log: $(grep -E 'h0x|core' "$applog" 2>/dev/null | tail -n 3)"
  return 1
}
quit_app() {
  [ -x "${HX:-}" ] || return 0
  if status >/dev/null 2>&1; then
    "$HX" do app.quit >/dev/null 2>&1
    poll 30 no_status
  fi
  if ! poll 15 no_app; then
    note "$name.quit" "app.quit did not end the app; killed it"
    kill_app
  fi
  app_pid=
}
end_case() {
  quit_app
  [ -x "$HC" ] && "$HC" server stop >/dev/null 2>&1
  true
}

# --- terminals: each writes its pid once, prints a marker, then counts.
cat >"$root/tools/term.sh" <<'TERM_SH'
echo $$ >>"$2/$1.pid"
echo "marker-$1"
n=0
while :; do n=$((n + 1)); echo "$n" >"$2/$1.count"; sleep 1; done
TERM_SH
term_argv() { printf '["%s","%s","%s","%s"]' "$bashx" "$root/tools/term.sh" "$1" "$data"; }
# keep_id NAME KEY ANSWER: the core's id of the terminal just made, for every later read and get.
keep_id() {
  printf '%s\n' "$3" >>"$ilog"
  printf '%s' "$3" | sed -n "s/.*\"$2\": *\"\([^\"]*\)\".*/\1/p" | head -n 1 >"$data/$1.id"
  [ -s "$data/$1.id" ]
}
core_term() { keep_id "$1" address "$("$HC" --json run --bg --name "$1" -- "$bashx" "$root/tools/term.sh" "$1" "$data" 2>&1)"; }
# A terminal opened in the window has no core name: its id is in the answer.
app_term() {
  # In a variable first: macOS' bash 3.2 splits {a,b} inside nested quotes.
  local args said
  args="{\"name\":\"$1\",\"argv\":$(term_argv "$1")}"
  said=$("$HX" do terminal.open "$args" 2>&1)
  keep_id "$1" terminal "$said"
}
count() { cat "$data/$1.count" 2>/dev/null || echo 0; }
counted_past() { [ "$(count "$1")" -gt "$2" ]; }
# alive NAME...: the same program (started once), still counting, its old output readable.
# Prints what is wrong; nothing when all is well.
alive() {
  local t n id
  for t in "$@"; do
    n=$(count "$t")
    id=$(cat "$data/$t.id" 2>/dev/null)
    [ "$(wc -l <"$data/$t.pid" 2>/dev/null | tr -d ' ')" = 1 ] || { echo "$t: not started exactly once;"; continue; }
    poll 8 counted_past "$t" "$n" || echo "$t: stopped counting;"
    "$HC" read "$id" 2>&1 | grep -q "marker-$t" || echo "$t: its output is not readable as '$id';"
    "$HC" get "$id" >/dev/null 2>&1 || echo "$t: the core does not know '$id';"
  done
}
check_alive() {
  local id=$1 bad
  shift
  bad=$(alive "$@")
  if [ -z "$bad" ]; then pass "$id" "$* : same id and pid, counting, output readable"; else fail "$id" "$bad"; fi
}
# The window's spaces, tabs and terminals.
layout() { "$HX" ls 2>/dev/null | grep -Eo '"(name|terminal)": *("[^"]*"|null)' | sort; }

# e_check CASE: the core answers, starts a terminal and keeps it over an app restart.
e_check() {
  local id=E.$1 t
  t=e-$(printf '%s' "$1" | tr 'A-Z' 'a-z')
  if ! core_term "$t" || ! poll 20 test -s "$data/$t.count"; then fail "$id" "no new terminal: $(tail -n 3 "$ilog")"; return; fi
  status >/dev/null 2>&1 || open_app "$id" || return
  quit_app
  open_app "$id" || return
  check_alive "$id" "$t"
}

# --- installers
run_logged() { "$@" >>"$ilog" 2>&1; }
# On a person's Mac the app installer must not register with LaunchServices.
quiet_installer() { [ -z "$local_mac" ] || sed -i '' '/lsregister -f/s/.*/:/' "$1"; }
# The release's own installer, told to read that release's manifest instead of the latest.
old_installer() {
  fetch "$1/download/v$2/$3" "$root/dl/$3.orig" || return 1
  sed "s|/latest/download/latest\\.json|/download/v$2/latest.json|g" "$root/dl/$3.orig" >"$root/dl/$3" &&
    quiet_installer "$root/dl/$3"
}
# install_old_app [VERSION]
install_old_app() {
  local v=${1:-$APP_OLD}
  if [ "$os" = windows ]; then
    old_installer "$app_rel" "$v" install.ps1 && run_logged winps -File "$root/dl/install.ps1"
  else
    old_installer "$app_rel" "$v" install.sh && run_logged sh "$root/dl/install.sh"
  fi
}
install_runtime() {
  # The runtime manages launchd jobs of the whole login session.
  [ -z "$local_mac" ] || return 1
  if [ "$os" = windows ]; then
    fetch "$rt_rel/download/v$1/install.ps1" "$root/dl/rt-install.ps1" &&
      run_logged winps -File "$root/dl/rt-install.ps1" -ManifestUrl "$rt_rel/download/v$1/latest.json"
  else
    old_installer "$rt_rel" "$1" install.sh && run_logged sh "$root/dl/install.sh"
  fi
}
# one_line URL-OF-RELEASES: the public command, as the READMEs give it.
one_line() {
  if [ "$os" = windows ]; then
    run_logged winps -Command "irm $1/latest/download/install.ps1 | iex"
  elif [ -n "$local_mac" ]; then
    fetch "$1/latest/download/install.sh" "$root/dl/one.sh" && quiet_installer "$root/dl/one.sh" && run_logged sh "$root/dl/one.sh"
  else
    curl -fsSL "$1/latest/download/install.sh" 2>>"$ilog" | sh >>"$ilog" 2>&1
  fi
}
install_core_at() { H0X_CORE_VERSION=$1 one_line "$core_rel"; }
why() { tail -n 3 "$ilog" 2>/dev/null; }

proxy_pid=
cleanup() {
  local n
  [ -z "$proxy_pid" ] || kill "$proxy_pid" 2>/dev/null
  for n in ${homes[@]+"${homes[@]}"}; do
    new_home "$n" >/dev/null 2>&1
    end_case >/dev/null 2>&1
  done
  # What is left of this run, by id: programs from E2E_ROOT and the test terminals.
  [ "$os" = windows ] || kill $(pgrep -f "^$root/") $(pgrep -f "$root/tools/term.sh") 2>/dev/null
  if [ -n "$local_mac" ]; then
    # macOS registers a bundle it has started: taken out again.
    find "$root" -maxdepth 6 -name '*.app*' -type d -exec \
      /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -u {} \; 2>/dev/null
  fi
}
trap cleanup EXIT

# Failure reports are sent whatever the analytics setting says (docs/security.md).
# So everything but GitHub goes to a proxy that is not there.
# via PROXY [DIRECT-HOSTS]
via() {
  export https_proxy=$1 HTTPS_PROXY=$1
  export no_proxy=127.0.0.1,localhost${2:+,$2}
  export NO_PROXY=$no_proxy
}
net_usual() { via http://127.0.0.1:9 github.com,githubusercontent.com; }
net_usual
if "$syscurl" -s -m 10 https://eu.i.posthog.com >/dev/null 2>&1; then
  fail 0.analytics "eu.i.posthog.com is reachable"
else
  pass 0.analytics "the analytics host is blocked"
fi

fetch "$app_rel/latest/download/latest.json" "$root/dl/app.json"
fetch "$core_rel/latest/download/latest.json" "$root/dl/core.json"
fetch "$rt_rel/latest/download/latest.json" "$root/dl/rt.json"
APP_NEW=${APP_NEW:-$(version_in "$root/dl/app.json")}
CORE_NEW=${CORE_NEW:-$(version_in "$root/dl/core.json")}
RT_NEW=${RT_NEW:-$(version_in "$root/dl/rt.json")}
if [ -n "$APP_NEW" ] && [ -n "$CORE_NEW" ] && [ -n "$RT_NEW" ]; then
  note 0.latest "app $APP_NEW, core $CORE_NEW, runtime $RT_NEW; from app $APP_OLD, core $CORE_OLD, runtime $RT_OLD"
else
  fail 0.latest "cannot read the latest versions: app '$APP_NEW' core '$CORE_NEW' runtime '$RT_NEW'"
fi

# wait_latest ID SINCE: core (and the runtime, if there) becoming latest by themselves, up to 6 min.
wait_latest() {
  local id=$1 since=$2 core_t= rt_t= end=$((SECONDS + 360))
  while [ "$SECONDS" -lt "$end" ]; do
    [ -n "$core_t" ] || [ "$(core_running)" != "$CORE_NEW" ] || core_t=$((SECONDS - since))
    [ -n "$rt_t" ] || [ ! -x "$HRT" ] || [ "$(ver "$HRT")" != "$RT_NEW" ] || rt_t=$((SECONDS - since))
    [ -n "$core_t" ] && { [ -n "$rt_t" ] || [ ! -x "$HRT" ]; } && break
    sleep 5
  done
  if [ -n "$core_t" ]; then pass "$id.core" "core $CORE_NEW by itself after ${core_t}s"; else fail "$id.core" "still $(core_running) after 6 min"; fi
  [ -x "$HRT" ] || return 0
  if [ -z "$rt_t" ] && [ "$os" = windows ]; then
    # The app's update failed quietly: once by hand in the same home, for the installer's own error.
    bounded 180 "$HRT" update --yes --json >"$log/$name-runtime-update.txt" 2>&1
    note "$id.runtime-by-hand" "exit $?; h0x $(ver "$HRT") after; $(tail -n 5 "$log/$name-runtime-update.txt") (all in $name-runtime-update.txt)"
  fi
  if [ -n "$rt_t" ]; then note "$id.runtime" "runtime $RT_NEW by itself after ${rt_t}s"; else note "$id.runtime" "runtime still $(ver "$HRT") after 6 min; beside it: $(ls "$(dirname "$HRT")" 2>/dev/null | tr '\n' ' ')"; fi
}

# --- U: the updater people already have watches a new, unpublished build.
# Rows per case: .1 the new version still runs after 120 s, .2 the core became latest by itself,
# .3 the terminals (same id and pid, output), .4 last-good.json, .5 nothing was put back.
TERMS="one two counter"
# u_setup CASE APP CORE: the public app and core of those versions, three terminals, the app closed.
u_setup() {
  local id=$1 n
  id=$(printf '%s' "$id" | tr 'a-z' 'A-Z')
  new_home "$1"
  install_core_at "$3" && install_old_app "$2" || { fail "$id.install" "$(why)"; return 1; }
  [ "$(ver "$HX") $(ver "$HC")" = "$2 $3" ] || { fail "$id.install" "app $(ver "$HX") core $(ver "$HC"), wanted $2 and $3"; return 1; }
  seed
  run_logged "$HC" server start
  core_term one && core_term two && core_term counter || { fail "$id.terminals" "$(why)"; return 1; }
  for n in $TERMS; do poll 30 test -s "$data/$n.count"; done
  check_alive "$id.before" $TERMS
}
# The staged folder and receipt, exactly as download_update leaves them.
stage_new() {
  cp -a "$new_build" "$(beside new)" && printf '{"version":"%s"}' "$U_NEW" >"$(beside new.json)"
}
u_good() { [ "$(version_in "$ade/last-good.json")" = "$U_NEW" ]; }
nothing_put_back() {
  local left
  left=$(ls -d "$inst".failed-* 2>/dev/null)
  if [ -z "$left" ]; then pass "$1" "no .failed folder"; else fail "$1" "put back: $left"; fi
}
# u_watch ID: start the app, wait for the core (up to 6 min) and at least 120 s, then the rows.
u_watch() {
  local id=$1 t=$SECONDS core_t=
  start_app
  while [ $((SECONDS - t)) -lt 360 ]; do
    [ "$(core_running)" = "$CORE_NEW" ] && { core_t=$((SECONDS - t)); break; }
    sleep 3
  done
  while [ $((SECONDS - t)) -lt 120 ]; do sleep 5; done
  poll 60 u_good
  if [ "$(ver "$HX")" = "$U_NEW" ] && app_procs && poll 30 status; then
    pass "$id.1" "$U_NEW runs and answers after $((SECONDS - t))s"
  else
    fail "$id.1" "installed $(ver "$HX"); status says: $("$HX" status 2>&1 | tr '\n' ' ') log: $(grep -E 'h0x|core' "$applog" 2>/dev/null | tail -n 3)"
  fi
  if [ -n "$core_t" ]; then pass "$id.2" "core $CORE_NEW by itself after ${core_t}s"; else fail "$id.2" "core still $(core_running)"; fi
  check_alive "$id.3" $TERMS
  is "$id.4" "$(version_in "$ade/last-good.json")" "$U_NEW"
  nothing_put_back "$id.5"
}
case_u() {
  u_setup "$1" "$2" "$CORE_OLD" || return 1
  stage_new || { fail "$1.stage" "cannot stage the new build"; return 1; }
  u_watch "$(printf '%s' "$1" | tr 'a-z' 'A-Z')"
}
# U9: a core we may not replace (laid out as Homebrew does) and too old. The new build must leave it
# alone, the old version must come back, the programs keep running.
case_u9() {
  if [ "$os" = windows ]; then
    note U9 "no core is recognised as managed on Windows: the path marks use forward slashes, and the folder test always says replaceable"
    return 1
  fi
  new_home u9
  HC=$h/Cellar/h0x-core/$CORE_OLD/bin/h0x-core
  PATH=$(dirname "$HC"):$PATH H0X_CORE_INSTALL_DIR=$(dirname "$HC") install_core_at "$CORE_OLD" &&
    PATH=$(dirname "$HC"):$PATH install_old_app || { fail U9.install "$(why)"; return 1; }
  seed
  run_logged "$HC" server start
  note U9.managed "installed_by: $("$HC" server status --json 2>/dev/null | grep -Eo '"installed_by": *("[^"]*"|null)')"
  core_term one && core_term two && core_term counter || { fail U9.terminals "$(why)"; return 1; }
  local n
  for n in $TERMS; do poll 30 test -s "$data/$n.count"; done
  stage_new || { fail U9.stage "cannot stage the new build"; return 1; }
  start_app
  sleep 100
  if [ "$(ver "$HX")" = "$APP_OLD" ] && poll 60 status; then pass U9.1 "$APP_OLD is back and answers"; else fail U9.1 "installed $(ver "$HX"); status says: $("$HX" status 2>&1 | tr '\n' ' ')"; fi
  is U9.2 "$(ver "$HC")" "$CORE_OLD"
  check_alive U9.3 $TERMS
  if [ -n "$(ls -d "$inst".failed-* 2>/dev/null)" ]; then pass U9.4 "the new build was put back"; else fail U9.4 "no .failed folder"; fi
  # Without this the old app would now fetch the public latest, and the E check's quit would put it in.
  kill_app
  echo '{"consent": {"version": "beta-1", "at": 1700000000}, "check_updates": false, "share_analytics": false}' >"$ade/settings.json"
  rm -rf "$(beside new)" "$(beside new.json)"
}
# U10: 0.1.53 was put back before (FAILURES times; BAD: given up), as 0.1.52 leaves update-state.json.
case_u10() {
  local id
  id=$(printf '%s' "$1" | tr 'a-z' 'A-Z')
  u_setup "$1" "$APP_OLD" "$CORE_OLD" || return 1
  printf '{"current":"%s","ok":1,"trying":null,"launching":null,"failed":"0.1.53","failures":%s,"bad":%s}' \
    "$APP_OLD" "$2" "$3" >"$ade/update-state.json"
  stage_new || { fail "$id.stage" "cannot stage the new build"; return 1; }
  u_watch "$id"
  note "$id.state" "$(cat "$ade/update-state.json" 2>/dev/null)"
}
# The core download takes more than 90 s.
case_u6() {
  u_setup u6 "$APP_OLD" "$CORE_OLD" || return 1
  stage_new || { fail U6.stage "cannot stage the new build"; return 1; }
  local py
  py=$(command -v python3 || command -v python) || { fail U6.proxy "python is missing"; return 1; }
  rm -f "$root/tools/port"
  # About 16 MB of core at 120 kB/s: over two minutes.
  "$py" "$here/slow_proxy.py" "$root/tools/port" 120000 >"$log/u6-proxy.log" 2>&1 &
  proxy_pid=$!
  poll 20 test -s "$root/tools/port" || { fail U6.proxy "the slow proxy did not start"; return 1; }
  via "http://127.0.0.1:$(cat "$root/tools/port")"
  u_watch U6
  note U6.speed "the core had to arrive through 120 kB/s; U6.2 has the seconds (under 90 proves nothing)"
}
# No connection at all, then the connection back.
case_u7() {
  u_setup u7 "$APP_OLD" "$CORE_OLD" || return 1
  stage_new || { fail U7.stage "cannot stage the new build"; return 1; }
  local said
  via http://127.0.0.1:9
  start_app
  sleep 120
  if [ "$(ver "$HX")" = "$U_NEW" ] && app_procs; then pass U7.1 "offline: $U_NEW is still open after 120 s"; else fail U7.1 "offline: installed $(ver "$HX"), or the app is not open"; fi
  said=$("$HX" status 2>&1 | tr '\n' ' ')
  case $said in
    *"the window did not answer"*) pass U7.screen "the setup screen stays open" ;;
    *) note U7.screen "status says: $said" ;;
  esac
  note U7.core "core $(core_running) while offline"
  check_alive U7.3 $TERMS
  nothing_put_back U7.5
  kill_app
  net_usual
  u_watch U7.back
}
# Already stuck: the new build's files where 0.1.53 was, core 0.1.26, no update before.
case_u8() {
  u_setup u8 0.1.53 "$CORE_OLDEST" || return 1
  rm -rf "$inst" && cp -a "$new_build" "$inst" || { fail U8.replace "cannot replace the app"; return 1; }
  u_watch U8
}

# --- N: the new build as a fresh install: put where the installers put it, core from its public installer.
put_new() { mkdir -p "$(dirname "$inst")" && cp -a "$new_build" "$inst"; }
# no_update ID: nothing is downloaded or staged for 3 minutes.
no_update() {
  local t=$SECONDS
  while [ $((SECONDS - t)) -lt 180 ]; do
    if [ -e "$(beside download)" ] || [ -e "$(beside new.json)" ]; then fail "$1" "an update began after $((SECONDS - t))s"; return; fi
    sleep 2
  done
  pass "$1" "no download or staged update in 3 minutes; state: $(cat "$ade/update-state.json" 2>/dev/null)"
}
# n_open ID: the new build answers, and is what is installed.
n_open() {
  start_app
  if poll 150 status; then pass "$1.1" "opens and answers"; else fail "$1.1" "status says: $("$HX" status 2>&1 | tr '\n' ' ')"; return 1; fi
  is "$1.app" "$(ver "$HX")" "$U_NEW"
  poll 60 core_is_new
  is "$1.core" "$(core_running)" "$CORE_NEW"
}
# N1: an empty home.
case_n1() {
  new_home n1
  one_line "$core_rel" && put_new || { fail N1.install "$(why)"; return 1; }
  seed
  n_open N1 || return 1
  no_update N1.no-update
}
# N2: an old core is already there.
case_n2() {
  new_home n2
  install_core_at "$CORE_OLD" || { fail N2.install "$(why)"; return 1; }
  run_logged "$HC" server start
  core_term old && poll 30 test -s "$data/old.count" || fail N2.terminal "$(why)"
  put_new || { fail N2.install "cannot put the new build in"; return 1; }
  seed
  n_open N2 || return 1
  check_alive N2.old-terminal old
  no_update N2.no-update
}
# N3 (in N1's home): the app removed and put in again.
case_n3() {
  local n gone
  run_logged "$HX" do space.new "{\"name\":\"lc-space\"}" &&
    app_term one && app_term two && core_term counter || { fail N3.create "$(why)"; return 1; }
  for n in $TERMS; do poll 30 test -s "$data/$n.count"; done
  sleep 3
  layout >"$log/n3-layout-before.txt"
  quit_app
  rm -rf "$inst" && put_new || { fail N3.again "cannot replace the app"; return 1; }
  open_app N3.open || return 1
  sleep 3
  check_alive N3.terms $TERMS
  layout >"$log/n3-layout-after.txt"
  gone=$(comm -23 "$log/n3-layout-before.txt" "$log/n3-layout-after.txt")
  if [ -z "$gone" ] && grep -q lc-space "$log/n3-layout-after.txt"; then pass N3.spaces "earlier spaces and terminals are back"; else fail N3.spaces "missing: $gone"; fi
  settings_kept N3.settings
}

# X (in N2's home): the new version's own uninstall, NEW_INSTALLER (Mac and Linux; the app's CI has Windows).
case_x() {
  local pid
  poll 5 test -s "$data/old.count" || { fail X.before "no terminal is running"; return 1; }
  quit_app
  if run_logged sh "$NEW_INSTALLER" --uninstall </dev/null; then fail X.asks "it did not stop at a running terminal"; else pass X.asks "refuses while a terminal runs and nobody can answer"; fi
  if [ -x "$HX" ] && [ -x "$HC" ]; then pass X.untouched "app and core are still there"; else fail X.untouched "something was removed"; return 1; fi
  check_alive X.terminal old
  if run_logged sh "$NEW_INSTALLER" --uninstall --yes </dev/null; then pass X.uninstall; else fail X.uninstall "$(why)"; fi
  if [ ! -e "$inst" ] && [ ! -e "$HC" ]; then pass X.gone "app and core are gone"; else fail X.gone "left: $(ls -d "$inst" "$HC" 2>/dev/null | tr '\n' ' ')"; fi
  pid=$(pgrep -f "$h/" | head -n 3 | tr '\n' ' ')
  if [ -z "$pid" ]; then pass X.stopped "no program of this home runs"; else fail X.stopped "$(ps -o pid=,args= -p $pid 2>/dev/null | cut -c1-200)"; fi
  settings_kept X.settings
  one_line "$core_rel" && put_new || { fail X.again "$(why)"; return 1; }
  n_open X.again && settings_kept X.again-settings
}

# --- A, AA: an old install updates. A: the app while the core is still old. AA: the core first,
# by itself (idle 2 minutes) or else by `h0x-core update`, then the app: the way most people take.
core_is_new() { [ "$(core_running)" = "$CORE_NEW" ]; }
app_is_new() { [ "$(version_in "$ade/last-good.json")" = "$APP_NEW" ]; }
# The swap removes the receipt; the reply itself can be lost when the window goes.
swapped() { "$HX" do app.update; [ ! -e "$(beside new.json)" ]; }
# A6: after the put-back, is the version offered again, and does it go in once the core is new?
after_put_back() {
  local t=$SECONDS
  run_logged "$HX" do app.check_updates
  if poll 300 staged_is "$APP_NEW"; then
    pass A6.offered "$APP_NEW staged again after $((SECONDS - t))s"
  else
    fail A6.offered "not offered again; state: $(cat "$ade/update-state.json" 2>/dev/null)"; return
  fi
  note A6.core "core $(core_running) before the second try"
  sleep 3
  poll 30 swapped || { fail A6.goes-in "app.update was refused: $("$HX" do app.update 2>&1)"; return; }
  poll 150 app_is_new
  is A6.goes-in "$(ver "$HX")" "$APP_NEW"
  poll 90 status
  check_alive A6.terms $TERMS
}
case_a() {
  new_home "$1"
  local p t=$SECONDS t_update old_pid before
  p=$(printf '%s' "$1" | tr 'a-z' 'A-Z')
  install_old_app || { fail "$p"1.app "$(why)"; return 1; }
  is "$p"1.app "$(ver "$HX")" "$APP_OLD"
  is "$p"1.core "$(ver "$HC")" "$CORE_OLD"
  if [ -n "$local_mac" ]; then
    note "$p"1.runtime "not installed on a person's Mac (launchd)"
  elif install_runtime "$RT_OLD"; then is "$p"1.runtime "$(ver "$HRT")" "$RT_OLD"; else fail "$p"1.runtime "$(why)"; fi
  note "$p"1.time "$((SECONDS - t))s"

  seed
  open_app "$p"2.open || return 1
  run_logged "$HX" do space.new "{\"name\":\"lc-space\"}" &&
    app_term one && app_term two && core_term counter || fail "$p"2.create "$(why)"
  local n
  for n in $TERMS; do poll 30 test -s "$data/$n.count"; done
  check_alive "$p"2.terms $TERMS
  sleep 3
  layout >"$log/$name-layout-before.txt"
  if grep -q lc-space "$log/$name-layout-before.txt"; then pass "$p"2.spaces "space lc-space is there"; else fail "$p"2.spaces "no space lc-space in 'h0x-ade ls'"; fi
  note "$p"2.pids "$(for n in $TERMS; do printf '%s=%s ' "$n" "$(head -n 1 "$data/$n.pid" 2>/dev/null)"; done)"

  if [ "$p" = AA ]; then
    t=$SECONDS
    if poll 360 core_is_new; then
      note AA3.core-first "core $CORE_NEW by itself after $((SECONDS - t))s"
    else
      run_logged "$HC" update
      note AA3.core-first "not by itself in 6 min; ran h0x-core update"
    fi
    is AA3.core "$(core_running)" "$CORE_NEW"
    check_alive AA3.terms $TERMS
  fi
  t=$SECONDS
  run_logged "$HX" do app.check_updates
  if poll 300 staged_is "$APP_NEW"; then
    pass "$p"3.staged "$APP_NEW staged after $((SECONDS - t))s"
  else
    fail "$p"3.staged "$(beside new.json) never named $APP_NEW"; return 1
  fi
  note "$p"3.before "before the restart: core $(core_running), runtime $(ver "$HRT")"
  # The receipt is written just before the app marks the update ready.
  sleep 3
  old_pid=$app_pid
  t_update=$SECONDS
  poll 30 swapped || { fail "$p"3.update "app.update was refused: $("$HX" do app.update 2>&1)"; return 1; }
  gone() { ! kill -0 "$old_pid"; }
  if poll 60 gone && poll 90 status; then pass "$p"3.update "restarted by itself in $((SECONDS - t_update))s"; else fail "$p"3.update "no restart into the update"; fi
  app_pid=

  poll 90 app_is_new
  is "$p"4.app "$(ver "$HX")" "$APP_NEW"
  is "$p"4.last-good "$(version_in "$ade/last-good.json")" "$APP_NEW"
  wait_latest "$p"4 "$t_update"

  check_alive "$p"5.terms $TERMS
  layout >"$log/$name-layout-after.txt"
  if before=$(diff "$log/$name-layout-before.txt" "$log/$name-layout-after.txt"); then pass "$p"5.spaces "spaces and terminals unchanged"; else fail "$p"5.spaces "$before"; fi
  settings_kept "$p"5.settings
  quit_app
  open_app "$p"5.restart || return 1
  check_alive "$p"5.restart $TERMS
  [ "$p" = A ] || return 0
  if [ "$(ver "$HX")" = "$APP_NEW" ]; then note A6 "no put-back: the app is $APP_NEW"; else after_put_back; fi
}
settings_kept() {
  local f bad=
  for f in settings.json e2e-user-file.txt; do
    cmp -s "$data/$f" "$ade/$f" || bad="$bad $f changed: $(head -c 150 "$ade/$f" 2>&1)"
  done
  if [ -z "$bad" ]; then pass "$1" "settings and own file unchanged"; else fail "$1" "$bad"; fi
}

# --- B: uninstall and install again, in A's home
listing() { (cd "$h" && find . -maxdepth 6 \( -name '*h0x*' -o -name '*HyperOx*' \) | sort) >"$log/$1" 2>/dev/null; }
case_b() {
  local said= out n
  quit_app
  if [ "$os" != windows ]; then
    # install.sh takes no arguments: --help runs the installer again.
    fetch "$app_rel/latest/download/install.sh" "$root/dl/help.sh" && quiet_installer "$root/dl/help.sh"
    out=$(sh "$root/dl/help.sh" --help 2>&1)
    printf '%s\n' "$out" >>"$ilog"
    printf '%s' "$out" | grep -qi uninstall && said="install.sh --help"
  fi
  "$HX" --help 2>&1 | grep -qi uninstall && said="$said h0x-ade --help"
  "$HC" --help 2>&1 | grep -qi uninstall && said="$said h0x-core --help"
  if [ -z "$said" ]; then note B1.no-uninstall "no uninstall command in any --help (install.sh ignores arguments and installs)"; else note B1.no-uninstall "'uninstall' is named by: $said"; fi

  listing b-before.txt
  case $os in
    linux)
      rm -rf "$inst" "$h/.local/bin/h0x-ade" "$XDG_DATA_HOME/applications/h0x-ade.desktop" \
        "$XDG_DATA_HOME/icons/hicolor/scalable/apps/h0x-ade.svg"
      ;;
    macos) rm -rf "$inst" "$h/.local/bin/h0x-ade" ;;
    windows)
      rm -rf "$inst" "$menu/HyperOx.lnk"
      winps -File "$root/tools/win.ps1" clean 'h0x-ade'
      ;;
  esac
  listing b-after.txt
  note B1.left "beside the removed app: $(cd "$(dirname "$inst")" && ls -d "$(basename "$inst")".* 2>/dev/null | tr '\n' ' ')(file lists in the log folder)"
  if [ ! -e "$inst" ] && [ -f "$ade/settings.json" ]; then pass B1.removed "app removed by hand, app home and core state kept"; else fail B1.removed "the app is still there or the data is gone"; fi
  check_alive B1.core-runs $TERMS

  one_line "$app_rel" || { fail B2.install "$(why)"; return 1; }
  is B2.install "$(ver "$HX")" "$APP_NEW"
  open_app B2.open || return 1
  sleep 3
  check_alive B2.terms $TERMS
  layout >"$log/b-layout-after.txt"
  # A's layout plus the terminals the E check started is expected: nothing from A may be missing.
  n=$(comm -23 "$log/a-layout-before.txt" "$log/b-layout-after.txt")
  if [ -z "$n" ]; then pass B2.spaces "earlier spaces and terminals are back"; else fail B2.spaces "missing: $n"; fi
  settings_kept B2.settings
}

# --- B on Windows: the Setup.exe and its own uninstaller (writes for the real user: CI only).
cat >"$root/tools/win.ps1" <<'WIN_PS1'
param($mode, $pattern)
$ErrorActionPreference = "SilentlyContinue"
if ($mode -eq "clean") {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    $raw = [string]$key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $kept = ($raw -split ";" | Where-Object { $_ -notmatch $pattern }) -join ";"
    $key.SetValue("Path", $kept, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    return
}
$un = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\h0x-ade_is1"
if ($mode -eq "where") { return (Get-ItemProperty $un).InstallLocation }
"uninstall key: $(Test-Path $un)"
$run = (Get-ItemProperty "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run").PSObject.Properties |
    Where-Object { "$($_.Value)" -match "h0x|HyperOx" } | ForEach-Object { "$($_.Name)=$($_.Value)" }
"Run key: $run"
"user PATH: $(([Environment]::GetEnvironmentVariable('Path', 'User') -split ';' | Where-Object { $_ -match 'h0x|HyperOx' }) -join ';')"
foreach ($d in [Environment]::GetFolderPath("Programs"), [Environment]::GetFolderPath("Desktop")) {
    Get-ChildItem $d -Recurse -Filter "*.lnk" | Where-Object { $_.Name -match "h0x|Hyper" } | ForEach-Object { "shortcut: $($_.FullName)" }
}
foreach ($base in ([Environment]::GetFolderPath("LocalApplicationData"), $env:LOCALAPPDATA | Sort-Object -Unique)) {
    foreach ($d in "Programs\h0x-ade", "Programs\h0x-core", "h0x-core") {
        $p = Join-Path $base $d
        if (Test-Path $p) { "folder: $p ($((Get-ChildItem $p -Recurse -File).Count) files)" }
    }
}
if (Test-Path $env:H0X_ADE_HOME) { "data: $env:H0X_ADE_HOME ($((Get-ChildItem $env:H0X_ADE_HOME -Recurse -File).Count) files)" }
WIN_PS1
snapshot() { winps -File "$root/tools/win.ps1" snapshot | tr -d '\r' >"$log/$1"; tr '\n' ';' <"$log/$1"; }
case_setup() {
  local checker=$HC asset=HyperOx-Setup-x64.exe setup loc t
  setup=$root/dl/$asset
  fetch "$app_rel/download/v$APP_OLD/$asset" "$setup" && fetch "$app_rel/download/v$APP_OLD/$asset.minisig" "$setup.minisig" ||
    { fail B1.setup-download "no Setup.exe of $APP_OLD"; return 1; }
  if "$checker" update --from "$setup" --check >/dev/null 2>&1; then pass B1.setup-signature; else note B1.setup-signature "h0x-core update --check does not accept it"; fi
  new_home s
  winps -File "$root/tools/win.ps1" clean 'h0x|HyperOx'
  seed
  note B1.setup-before "$(snapshot setup-before.txt)"
  t=$SECONDS
  "$setup" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- >>"$ilog" 2>&1 || { fail B1.setup-install "exit $?"; return 1; }
  loc=$(winps -File "$root/tools/win.ps1" where | tr -d '\r')
  [ -n "$loc" ] || { fail B1.setup-install "no uninstall key"; return 1; }
  inst=$(cygpath -m "$loc")
  inst=${inst%/}
  HX=$inst/$exe
  is B1.setup-install "$(ver "$HX")" "$APP_OLD"
  note B1.setup-time "$((SECONDS - t))s"
  open_app B1.setup-open && quit_app
  note B1.setup-installed "$(snapshot setup-installed.txt)"
  "$inst/unins000.exe" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART >>"$ilog" 2>&1
  uninstalled() { [ -z "$(winps -File "$root/tools/win.ps1" where | tr -d '\r')" ] && [ ! -e "$HX" ]; }
  if poll 90 uninstalled; then pass B1.setup-uninstall; else fail B1.setup-uninstall "the app or its uninstall key is still there"; fi
  sleep 5
  note B1.setup-after "$(snapshot setup-after.txt)"
  if [ -f "$ade/settings.json" ]; then pass B1.setup-data "app home kept"; else fail B1.setup-data "the app home is gone"; fi
}

# --- C: a first install with the one public command
case_c1() {
  new_home c1
  local t=$SECONDS
  one_line "$app_rel" || { fail C1.install "$(why)"; return 1; }
  note C1.time "$((SECONDS - t))s"
  is C1.app "$(ver "$HX")" "$APP_NEW"
  is C1.core "$(ver "$HC")" "$CORE_NEW"
  (cd "$h" && find . \( -type f -o -type l \) | sort) >"$log/c1-files.txt"
  note C1.files "app $inst; core $HC; file list c1-files.txt"
  seed
  open_app C1.open || return 1
  no_update C1.no-update
  "$HX" status >"$log/c1-status.json" 2>&1
  if [ -x "$HRT" ]; then note C1.runtime "h0x is there: $(ver "$HRT")"; else note C1.runtime "no h0x runtime: only its own installer installs it"; fi
}
case_c2() {
  new_home c2
  local t
  install_core_at "$CORE_OLDEST" || { fail C2.old-core "$(why)"; return 1; }
  is C2.old-core "$(ver "$HC")" "$CORE_OLDEST"
  run_logged "$HC" server start
  core_term old || fail C2.old-terminal "$(why)"
  poll 30 test -s "$data/old.count"
  one_line "$app_rel" || { fail C2.install "$(why)"; return 1; }
  note C2.after-script "right after the script: core file $(ver "$HC"), running $(core_running)"
  seed
  local opened=1 said
  t=$SECONDS
  start_app
  if poll 90 status; then
    pass C2.open "the main window answers"
  else
    opened=
    said=$("$HX" status 2>&1 | tr '\n' ' ')
    case $said in
      *"the window did not answer"*) fail C2.open "the setup screen, not the main window: core $(core_running) is older than the app needs; status says: $said" ;;
      *) fail C2.open "status says: $said log: $(grep -E 'h0x|core' "$applog" 2>/dev/null | tail -n 3)" ;;
    esac
  fi
  wait_latest C2 "$t"
  check_alive C2.old-terminal old
  [ -n "$opened" ]
}

# --- D: broken updates
# A fresh old app, open and about to update.
old_install() {
  new_home "$1"
  install_old_app || { fail "$2.install" "$(why)"; return 1; }
  seed
  open_app "$2.open"
}
later_update() {
  local t=$SECONDS
  run_logged "$HX" do app.check_updates
  if poll 300 staged_is "$APP_NEW"; then
    pass "$1" "a later check staged $APP_NEW after $((SECONDS - t))s"
  else
    fail "$1" "not staged; state: $(cat "$ade/update-state.json" 2>/dev/null)"
  fi
}
case_d1() {
  old_install d1 D1 || return 1
  local end=$((SECONDS + 180)) work
  work=$(beside download)
  run_logged "$HX" do app.check_updates
  while [ ! -e "$work" ] && [ "$SECONDS" -lt "$end" ]; do sleep 0.1; done
  sleep 1
  if [ -e "$(beside new.json)" ]; then note D1.cut "the download had finished before the kill"; elif [ -e "$work" ]; then note D1.cut "killed during the download"; else note D1.cut "no download was seen"; fi
  kill_app
  open_app D1.restart || return 1
  is D1.old-works "$(ver "$HX")" "$APP_OLD"
  later_update D1.later
}
case_d2() {
  old_install d2 D2 || return 1
  run_logged "$HX" do app.check_updates
  poll 300 staged_is "$APP_NEW" || { fail D2.staged "nothing staged"; return 1; }
  sleep 3
  # Killed, not quit: a quit would put the update in.
  kill_app
  : >"$(beside new)/$exe" || { fail D2.destroy "cannot cut the staged program"; return 1; }
  local starts=1
  start_app
  if ! poll 60 status; then
    starts=2
    start_app
    poll 60 status
  fi
  if status >/dev/null 2>&1 && [ "$(ver "$HX")" = "$APP_OLD" ]; then pass D2.old-works "$APP_OLD answers after $starts start(s)"; else fail D2.old-works "version '$(ver "$HX")' after $starts start(s): $(tail -n 3 "$applog")"; fi
  note D2.state "update-state.json: $(cat "$ade/update-state.json" 2>/dev/null)"
  later_update D2.later
}
case_d3() {
  new_home d3
  install_core_at "$CORE_OLD" || { fail D3.install "$(why)"; return 1; }
  run_logged "$HC" server start
  core_term kept || fail D3.terminal "$(why)"
  poll 30 test -s "$data/kept.count"
  local pid
  "$HC" update >>"$ilog" 2>&1 </dev/null &
  pid=$!
  sleep 1
  if kill -0 "$pid" 2>/dev/null; then
    kill -9 "$pid" 2>/dev/null
    [ "$os" = windows ] || kill -9 $(pgrep -f "curl .*$root/$name/") 2>/dev/null
    note D3.cut "h0x-core update killed after 1s"
  else
    note D3.cut "h0x-core update had finished within 1s"
  fi
  sleep 3
  core_running >/dev/null || run_logged "$HC" server start
  if [ -n "$(ver "$HC")" ] && [ -n "$(core_running)" ]; then pass D3.core-works "core $(core_running) answers"; else fail D3.core-works "$(why)"; fi
  check_alive D3.terminal kept
  run_logged "$HC" update
  is D3.next-update "$(ver "$HC")" "$CORE_NEW"
  # The app, for the E check.
  one_line "$app_rel" || { fail D3.app "$(why)"; return 1; }
  seed
}

# --- F (Windows): `h0x update` on a healthy install, as the installer left it. Notes only.
# case_f VERSION [running|broken]: `running`: an h0x server of this home is open the whole time;
# `broken` (row F.broken): the HyperOx\bin junction is removed first, a state the script makes.
case_f() {
  local v=$1 how=${2:-} id out rc cur server_pid=
  id=F.$1${how:+.$how}
  [ "$how" != broken ] || id=F.broken.$v
  new_home "f-$v${how:+-$how}"
  install_runtime "$v" || { note "$id" "did not install: $(why)"; return 0; }
  cur=$h/.h0x/packages/standalone/current/h0x.exe
  if [ "$how" = running ]; then
    "$cur" server >"$log/$name-server.log" 2>&1 </dev/null &
    server_pid=$!
    sleep 5
    note "$id.server" "$("$cur" status server 2>&1 | tr '\n' ' ')"
  fi
  if [ "$how" = broken ]; then
    cmd /c rmdir "$(cygpath -w "$(dirname "$HRT")")" >>"$ilog" 2>&1
    [ ! -e "$HRT" ] || { note "$id" "could not remove the junction"; return 0; }
  fi
  # To a file: a server it starts would hold a pipe open.
  bounded 180 "$cur" update >"$log/$name.txt" 2>&1
  rc=$?
  out=$(cat "$log/$name.txt")
  printf '%s\n' "$out" >>"$ilog"
  if printf '%s' "$out" | grep -q 'failed to keep the current binary as'; then
    note "$id" "the message appears (exit $rc): $(printf '%s' "$out" | grep 'failed to keep')"
  else
    note "$id" "exit $rc, h0x $(ver "$cur") after: $(printf '%s' "$out" | tail -n 3)"
  fi
  if [ "$rc" != 0 ]; then
    note "$id.old" "after the failed update the old h0x answers '$(ver "$cur")'"
    if one_line "$rt_rel"; then
      note "$id.again" "install.ps1 again: h0x $(ver "$HRT") (current: $(ver "$cur"))"
    else
      note "$id.again" "install.ps1 again failed: $(why)"
    fi
  fi
  "$cur" server stop >/dev/null 2>&1
  [ -z "$server_pid" ] || kill "$server_pid" 2>/dev/null
  true
}

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
if [ "$os" = windows ]; then here=$(cygpath -m "$here"); fi
if [ -n "${U_ARCHIVE:-}" ]; then
  mkdir -p "$root/newbuild"
  if [ "$os" = windows ]; then
    # Windows' own tar: Git Bash's reads `D:` as a remote host.
    /c/Windows/System32/tar.exe -xzf "$(cygpath -w "$U_ARCHIVE")" -C "$(cygpath -w "$root/newbuild")"
  else
    tar -xzf "$U_ARCHIVE" -C "$root/newbuild"
  fi
  case $os in
    macos) new_build=$root/newbuild/HyperOx.app ;;
    *) new_build=$root/newbuild/h0x-ade ;;
  esac
  U_NEW=$(ver "$new_build/$exe")
  if [ -z "$U_NEW" ]; then
    fail U.build "$U_ARCHIVE holds no h0x-ade that runs"
  else
    note U.build "new build $U_NEW"
    # A download keeps the quarantine mark, which Gatekeeper asks about.
    [ "$os" != macos ] || xattr -dr com.apple.quarantine "$new_build" 2>/dev/null
    # U_CASES=n: only the fresh installs of the new build.
    if [ "${U_CASES:-}" != n ]; then
    if case_u u52 0.1.52; then e_check U52; fi
    end_case
    if case_u u53 0.1.53; then e_check U53; fi
    end_case
    # What people have today, with the core before the last and the last one.
    if CORE_OLD=0.1.36 case_u u61 0.1.61; then e_check U61; fi
    end_case
    if CORE_OLD=0.1.34 case_u u56 0.1.56; then e_check U56; fi
    end_case
    if CORE_OLD=0.1.35 case_u u56b 0.1.56; then e_check U56B; fi
    end_case
    if CORE_OLD=0.1.33 case_u u55 0.1.55; then e_check U55; fi
    end_case
    if CORE_OLD=0.1.31 case_u u54 0.1.54; then e_check U54; fi
    end_case
    if CORE_OLD=0.1.32 case_u u54b 0.1.54; then e_check U54B; fi
    end_case
    if case_u6; then
      kill "$proxy_pid" 2>/dev/null
      proxy_pid=
      net_usual
      e_check U6
    fi
    end_case
    net_usual
    if case_u7; then e_check U7; fi
    end_case
    net_usual
    if case_u8; then e_check U8; fi
    end_case
    if case_u9; then e_check U9; fi
    end_case
    if case_u10 u10 1 null; then e_check U10; fi
    end_case
    if case_u10 u10b 2 '"0.1.53"'; then e_check U10B; fi
    end_case
    fi
    if case_n1; then
      e_check N1
      if case_n3; then e_check N3; fi
    fi
    end_case
    if case_n2; then
      e_check N2
      if [ "$os" != windows ] && [ -n "${NEW_INSTALLER:-}" ]; then case_x; fi
    fi
    end_case
  fi
else
  note U "no U_ARCHIVE: skipped"
fi

# --- P: a published release. The public 0.1.53 with a core that is too old for it stops on its
# setup screen: the download goes on there, and the next start puts the new version in.
case_p() {
  local t U_NEW=$APP_NEW
  u_setup p 0.1.53 "$CORE_OLD" || return 1
  t=$SECONDS
  start_app
  if poll 300 staged_is "$APP_NEW"; then
    pass P.staged "$APP_NEW downloaded and checked after $((SECONDS - t))s; core $(core_running)"
  else
    fail P.staged "$(beside new.json) never named $APP_NEW; log: $(grep -E 'h0x|core' "$applog" 2>/dev/null | tail -n 3)"; return 1
  fi
  sleep 3
  kill_app
  u_watch P
}
# P_ONLY="aa p aa53 c1 c2": just these cases, with the latest public versions.
for one in ${P_ONLY:-}; do
  case $one in
    a) if case_a a; then e_check A5; fi ;;
    aa) if case_a aa; then e_check AA5; fi ;;
    aa53) if APP_OLD=0.1.53 CORE_OLD=$CORE_NEW case_a aa; then e_check AA5; fi ;;
    p) if case_p; then e_check P; fi ;;
    c1) if case_c1; then e_check C1; fi ;;
    c2) if case_c2; then e_check C2; fi ;;
    *) fail P_ONLY "no case '$one'" ;;
  esac
  end_case
done

# U_ONLY: just the cases above.
if [ -z "${U_ONLY:-}${P_ONLY:-}" ]; then
# After a case that worked, the E check; then the case's app and core stop.
if case_a a; then
  e_check A5
  if case_b; then e_check B2; fi
else
  note B "skipped: A did not get far enough"
fi
if [ "$os" = windows ]; then
  # HC is still A's: it checks the Setup.exe signature.
  quit_app
  case_setup
fi
end_case
new_home a >/dev/null && end_case
if case_a aa; then e_check AA5; fi
end_case
if case_c1; then e_check C1; fi
end_case
if case_c2; then e_check C2; fi
end_case
if case_d1; then e_check D1; fi
end_case
if case_d2; then e_check D2; fi
end_case
if case_d3; then e_check D3; fi
end_case
if [ "$os" = windows ]; then
  case_f "$RT_OLD"
  case_f "$RT_OLD" running
  case_f "$RT_OLD" broken
  case_f "$RT_NEW"
else
  note F "Windows only"
fi
fi

{
  echo "### lifecycle ($os-$arch): $fails failed, ${SECONDS}s"
  echo
  echo "| step | result | detail |"
  echo "|---|---|---|"
  cat "$rows"
} >"$root/result.md"
cp "$root/result.md" "$log/result.md"
cat "$root/result.md"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then cat "$root/result.md" >>"$GITHUB_STEP_SUMMARY"; fi
[ "$fails" = 0 ]
