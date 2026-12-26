#!/usr/bin/env bash
# Does a RELEASED app update itself, and refuse a tampered update?
#   E2E_ROOT=/tmp/u FROM=0.1.40 bash scripts/e2e/update.sh
# Part A: app FROM updates to the latest release from the real github.com.
# Part B: the same app against a local server that answers as github.com (update_server.py).
#   Part B changes the machine's trust store and hosts file, so it runs on GitHub Actions only.
# Needs: curl, tar; Linux also xvfb-run; Part B also openssl, python and root (sudo).
set -uo pipefail

: "${E2E_ROOT:?E2E_ROOT is not set}" "${FROM:?FROM is not set}"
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
target=$os-$arch
# One display for the whole run.
if [ "$os" = linux ] && [ -z "${DISPLAY:-}" ]; then exec xvfb-run -a bash "$0"; fi

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
mkdir -p "$E2E_ROOT"
root=$(cd "$E2E_ROOT" && pwd)
if [ "$os" = windows ]; then here=$(cygpath -m "$here"); root=$(cygpath -m "$root"); fi

# Everything the app and core write goes under w/h; w is rebuilt from base/ for each case.
w=$root/w
h=$w/h
export HOME=$h USERPROFILE=$h
export XDG_CONFIG_HOME=$h/config XDG_STATE_HOME=$h/state XDG_DATA_HOME=$h/state XDG_CACHE_HOME=$h/state
export APPDATA=$h/appdata LOCALAPPDATA=$h/localappdata TEMP=$h/tmp TMP=$h/tmp TMPDIR=$h/tmp
export XDG_RUNTIME_DIR=$h/run
export H0X_ADE_HOME=$h/app H0X_CORE_SESSION=e2e H0X_SESSION=e2e
# Without it a Windows start from a shell logs nowhere.
export H0X_ADE_LOG=warn,h0x_ade=info

case $os in
  linux) packed=h0x-ade exe=h0x-ade syscurl=curl ;;
  macos) packed=HyperOx.app exe=Contents/MacOS/HyperOx syscurl=/usr/bin/curl ;;
  windows) packed=h0x-ade exe=h0x-ade.exe syscurl=/c/Windows/System32/curl.exe ;;
esac
inst=$w/app/$packed
HX=$inst/$exe
# The updater's folders and receipt beside the install (macOS adds .noindex).
beside() { if [ "$os" = macos ]; then echo "$inst.$1.noindex"; else echo "$inst.$1"; fi; }
receipt=$(beside new.json)

fails=0
passes=0
app_pid=
server_pid=
core_started=
applog=$root/app.log
pass() { echo "PASS  $1"; passes=$((passes + 1)); }
fail() {
  echo "FAIL  $1${2:+  -- $2}"; fails=$((fails + 1))
  if [ -s "$applog" ]; then echo "--- app log (last 40 lines)"; tail -n 40 "$applog"; echo "---"; fi
}
warn() { echo "WARN  $1  -- $2"; }
skip() { echo "SKIP  $1  -- $2"; }
summary() { echo "SUMMARY: $passes passed, $fails failed"; [ "$fails" = 0 ]; }
die() { fail "$1" "${2:-}"; summary; exit 1; }
poll() { local end=$((SECONDS + $1)); shift; while [ "$SECONDS" -lt "$end" ]; do "$@" >/dev/null 2>&1 && return 0; sleep 0.5; done; return 1; }

version_in() { sed -n 's/.*"version": *"\([^"]*\)".*/\1/p' "$1" 2>/dev/null | head -n 1; }
app_version() { "$1" --version 2>/dev/null | tr -d '\r' | sed -n 's/^h0x-ade //p'; }
status() { "$HX" status; }
app_gone() { ! status && ! kill -0 "$app_pid"; }

# Starts the installed app. Its PATH holds the isolated h0x-core and the system only.
start_app() {
  local bin path
  if [ "$os" = windows ]; then
    bin=$(cygpath -u "$root/bin/core"); path=$bin:/c/Windows/System32:/c/Windows
  else
    path=$root/bin/core:/usr/bin:/bin:/usr/sbin:/sbin
  fi
  core_started=1
  cd "$h" || return 1
  PATH=$path "$HX" >>"$applog" 2>&1 </dev/null &
  app_pid=$!
  cd "$root" || return 1
}

# Quits through the control socket, as a person quitting would (the app then applies a staged update).
quit_app() {
  [ -n "$app_pid" ] || return 0
  "$HX" do app.quit >/dev/null 2>&1
  if ! poll 30 app_gone; then
    warn "clean quit" "app.quit did not end the app; killed it"
    kill "$app_pid" >/dev/null 2>&1
    sleep 2
  fi
  app_pid=
}

stop_core() {
  [ -n "$core_started" ] && "$HC" server stop >/dev/null 2>&1
  core_started=
}

# A clean copy of the install and the home.
fresh() {
  stop_core
  cd "$root" || die "work folder"
  local i
  for i in 1 2 3 4 5 6; do rm -rf "$w" 2>/dev/null && break; sleep 2; done
  [ ! -e "$w" ] || die "cannot clear $w"
  cp -a "$root/base" "$w" || die "cannot copy the clean install"
  chmod 700 "$XDG_RUNTIME_DIR"
  : >"$applog"
}

hosts=/etc/hosts
[ "$os" = windows ] && hosts=/c/Windows/System32/drivers/etc/hosts
as_root() { if [ "$os" = windows ]; then "$@"; else sudo -H "$@"; fi; }
flush_dns() {
  case $os in
    macos) as_root dscacheutil -flushcache ;;
    windows) MSYS_NO_PATHCONV=1 ipconfig /flushdns >/dev/null ;;
  esac
}
redirected=
trusted=
restore() {
  if [ -n "$redirected" ]; then as_root cp "$root/hosts.bak" "$hosts"; flush_dns; redirected=; fi
  if [ -n "$trusted" ]; then
    case $os in
      linux) as_root rm -f /usr/local/share/ca-certificates/h0x-e2e.crt; as_root update-ca-certificates --fresh >/dev/null ;;
      macos) as_root security remove-trusted-cert -d "$root/srv/ca.crt"; as_root security delete-certificate -c "h0x e2e CA" /Library/Keychains/System.keychain ;;
      windows) certutil -delstore Root "h0x e2e CA" >/dev/null ;;
    esac
    trusted=
  fi
}
cleanup() {
  quit_app
  stop_core
  if [ -n "$server_pid" ]; then
    if [ "$os" = windows ]; then kill "$server_pid" 2>/dev/null; else as_root kill "$(cat "$root/srv/server.pid")" 2>/dev/null; fi
  fi
  restore
}
trap cleanup EXIT

# --- download app FROM and the newest h0x-core, checked as install.sh does
fetch() { curl -fsSL --retry 3 --proto '=https' --proto-redir '=https' "$1" -o "$2"; }
native() { if [ "$os" = windows ]; then cygpath -w "$1"; else printf '%s' "$1"; fi; }
core_rel=https://github.com/hyper-0x/h0x-ADE-Core-Releases/releases/latest/download
app_rel=https://github.com/hyper-0x/h0x-ADE-Releases/releases
old_rel=https://github.com/vjk7989/h0x-ADE-app/releases/download
asset=h0x-ade-$target.tar.gz

rm -rf "$w" "$root/bin" "$root/base" "$root/srv" "$root/dl"
mkdir -p "$root/bin/core" "$root/base/app" "$root/dl" "$root/srv/serve/older" \
  "$h"/{app,config,state,appdata,localappdata,tmp,run}

echo "== h0x-core"
if [ "$os" = windows ]; then
  H0X_CORE_INSTALL_DIR=$(native "$root/bin/core") pwsh -NoProfile -Command "irm $core_rel/install.ps1 | iex"
  HC=$root/bin/core/h0x-core.exe
else
  fetch "$core_rel/install.sh" "$root/dl/core-install.sh" && H0X_CORE_INSTALL_DIR=$root/bin/core sh "$root/dl/core-install.sh"
  HC=$root/bin/core/h0x-core
fi
[ -x "$HC" ] || die "h0x-core did not install"

echo "== h0x-ade $FROM ($target)"
# verified URL-FOLDER DEST-FOLDER: the archive and its .minisig, checked against the release key.
verified() {
  fetch "$1/$asset" "$2/$asset" && fetch "$1/$asset.minisig" "$2/$asset.minisig" &&
    "$HC" update --from "$(native "$2/$asset")" --check >/dev/null
}
verified "$old_rel/v$FROM" "$root/dl" || die "download h0x-ade $FROM" "not downloaded or its signature is wrong"
if [ "$os" = windows ]; then
  # Windows' own tar: Git Bash's reads `D:` as a remote host.
  /c/Windows/System32/tar.exe -xzf "$(native "$root/dl/$asset")" -C "$(native "$root/base/app")"
else
  tar -xzf "$root/dl/$asset" -C "$root/base/app"
fi
[ "$(app_version "$root/base/app/$packed/$exe")" = "$FROM" ] || die "the v$FROM archive holds h0x-ade $FROM"

# The signed feed as it is now; its version is what the app must end up on.
serve=$root/srv/serve
fetch "$app_rel/latest/download/latest.json" "$serve/latest.json" || die "download latest.json"
fetch "$app_rel/latest/download/latest.json.minisig" "$serve/latest.json.minisig" || die "download latest.json.minisig"
latest=$(version_in "$serve/latest.json")
[ -n "$latest" ] && [ "$latest" != "$FROM" ] || die "a newer release than $FROM exists" "latest is '$latest'"
echo "latest: $latest"

# A person who has been through the welcome: signed-in screen skipped, terms agreed, updates on,
# analytics off.
mkdir -p "$root/base/h"/{app,config,state,appdata,localappdata,tmp,run}
echo 1 >"$root/base/h/app/signin-done"
echo '{"consent": {"version": "beta-1", "at": 1700000000}, "check_updates": true, "share_analytics": false}' >"$root/base/h/app/settings.json"
echo '{"frame.welcomed": "finished"}' >"$root/base/h/app/shared.json"
echo "my own notes, the update must not touch them" >"$root/base/h/app/e2e-user-file.txt"

# Failure reports are sent whatever the analytics setting says (docs/security.md).
# So from here on everything but GitHub goes to a proxy that is not there.
export https_proxy=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9
export no_proxy=github.com,githubusercontent.com,127.0.0.1,localhost
export NO_PROXY=$no_proxy
if "$syscurl" -s -m 10 -o /dev/null https://eu.i.posthog.com; then die "analytics host is blocked" "eu.i.posthog.com is reachable"; else pass "analytics host is blocked"; fi

# --- Part A: the real path
echo "== part A: $FROM updates to $latest from github.com"
fresh
# Stands for the Windows installer's uninstaller.
[ "$os" = windows ] && echo uninstaller >"$inst/unins000.exe"
staged_is() { [ "$(version_in "$receipt")" = "$1" ]; }
last_good_is() { [ "$(version_in "$H0X_ADE_HOME/last-good.json")" = "$1" ]; }
start_app
if poll 60 status; then pass "app $FROM starts and answers status"; else fail "app $FROM starts" "status never answered"; fi
if poll 300 staged_is "$latest"; then
  pass "the update to $latest is downloaded and staged"
  # The receipt is written just before the app marks the update ready.
  sleep 3
else
  fail "the update to $latest is staged" "$receipt never named it"
fi
quit_app
start_app
if poll 90 last_good_is "$latest"; then pass "last-good.json names $latest (window shown, core connected)"; else fail "last-good.json names $latest" "it says '$(version_in "$H0X_ADE_HOME/last-good.json")'"; fi
if poll 30 status; then pass "the updated app answers status"; else fail "the updated app answers status"; fi
v=$(app_version "$HX")
if [ "$v" = "$latest" ]; then pass "installed version is $latest"; else fail "installed version is $latest" "it is '$v'"; fi
v=$(app_version "$(beside previous)/$exe")
if [ "$v" = "$FROM" ]; then pass "previous holds $FROM"; else fail "previous holds $FROM" "it holds '$v'"; fi
quit_app
for f in settings.json e2e-user-file.txt; do
  if cmp -s "$root/base/h/app/$f" "$H0X_ADE_HOME/$f"; then pass "$f is unchanged"; else fail "$f is unchanged" "now: $(head -c 300 "$H0X_ADE_HOME/$f" 2>&1)"; fi
done
if [ "$os" = windows ]; then
  if [ -f "$inst/unins000.exe" ]; then pass "the uninstaller file survives the update"; else warn "the uninstaller file survives the update" "unins000.exe is gone from the install folder (known bug)"; fi
fi
stop_core

# --- Part B: refusals
if [ "${GITHUB_ACTIONS:-}" != true ]; then
  skip "refusal cases" "they change the trust store and hosts file: GitHub Actions only"
  summary
  exit
fi
echo "== part B: $FROM against a tampering server"
py=$(command -v python3 || command -v python) || die "python is missing"

# Everything the server needs, fetched before github.com points at it.
url=$(sed -n "s|.*\"url\": *\"\([^\"]*/$asset\)\".*|\1|p" "$serve/latest.json" | head -n 1)
[ -n "$url" ] || die "latest.json names no $asset"
verified "${url%/*}" "$serve" || die "download h0x-ade $latest" "not downloaded or its signature is wrong"
older=${FROM%.*}.$((${FROM##*.} - 1))
for f in latest.json latest.json.minisig; do
  fetch "$old_rel/v$older/$f" "$serve/older/$f" || die "download $f of $older"
done

# A throwaway CA and a certificate for github.com.
cd "$root/srv" || die "server folder"
cat >ca.cnf <<'CNF'
[req]
distinguished_name = dn
x509_extensions = v3_ca
prompt = no
[dn]
CN = h0x e2e CA
[v3_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
[leaf]
basicConstraints = CA:FALSE
keyUsage = critical,digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:github.com
crlDistributionPoints = URI:http://127.0.0.1:8089/ca.crl
authorityKeyIdentifier = keyid
[ca]
default_ca = own
[own]
database = index.txt
default_md = sha256
default_crl_days = 2
CNF
printf '[req]\ndistinguished_name = dn\nprompt = no\n[dn]\nCN = github.com\n' >leaf.cnf
: >index.txt
{
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -config ca.cnf -keyout ca.key -out ca.crt &&
    openssl req -new -newkey rsa:2048 -nodes -config leaf.cnf -keyout key.pem -out leaf.csr &&
    openssl x509 -req -sha256 -days 2 -in leaf.csr -CA ca.crt -CAkey ca.key -set_serial 2 -extfile ca.cnf -extensions leaf -out cert.pem &&
    openssl ca -gencrl -config ca.cnf -keyfile ca.key -cert ca.crt -out crl.pem &&
    openssl crl -in crl.pem -outform DER -out ca.crl
} >openssl.log 2>&1 || die "make the test certificate" "$(tail -n 5 openssl.log | tr '\n' ' ')"
cd "$root" || die "work folder"

trusted=1
case $os in
  linux) as_root cp "$root/srv/ca.crt" /usr/local/share/ca-certificates/h0x-e2e.crt && as_root update-ca-certificates >/dev/null ;;
  macos) as_root security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain "$root/srv/ca.crt" ;;
  windows) certutil -addstore -f Root "$(native "$root/srv/ca.crt")" >/dev/null ;;
esac || die "trust the test CA"

echo 0 >"$root/srv/mode"
: >"$root/srv/requests.log"
if [ "$os" = windows ]; then "$py" "$here/update_server.py" "$root/srv" >"$root/srv/server.log" 2>&1 &
else sudo "$py" "$here/update_server.py" "$root/srv" >"$root/srv/server.log" 2>&1 & fi
server_pid=$!
poll 20 test -s "$root/srv/server.pid" || die "the server starts" "$(tail -n 5 "$root/srv/server.log" | tr '\n' ' ')"

cp "$hosts" "$root/hosts.bak" || die "back up the hosts file"
redirected=1
if [ "$os" = windows ]; then printf '\r\n127.0.0.1 github.com\r\n' >>"$hosts"; else printf '\n127.0.0.1 github.com\n' | sudo tee -a "$hosts" >/dev/null; fi
flush_dns
feed=https://github.com/vjk7989/h0x-ADE-app/releases/latest/download/latest.json
err=$("$syscurl" -fsS -m 30 "$feed" -o "$root/srv/probe.json" 2>&1) && cmp -s "$root/srv/probe.json" "$serve/latest.json" ||
  die "github.com is answered by the test server" "$err"
pass "github.com is answered by the test server"

asked() { grep -Eq -- "$1" "$root/srv/requests.log"; }
work_gone() { [ ! -e "$(beside download)" ]; }
# set_case N: clean copy, server in mode N, empty request log, app started.
set_case() {
  fresh
  echo "$1" >"$root/srv/mode"
  : >"$root/srv/requests.log"
  start_app
}

set_case 0
control=
if poll 150 staged_is "$latest"; then
  control=1
  pass "case 0 (control): the untouched release is staged"
else
  fail "case 0 (control): the untouched release is staged" "requests: $(tail -n 10 "$root/srv/requests.log" | tr '\n' ' ')"
fi
quit_app

# refused N NAME PATTERN: the app must have asked for PATTERN (the tampered file), and staged nothing.
refused() {
  local n=$1 name="case $1: $2" pat=$3 bad=
  if [ -z "$control" ]; then fail "$name" "the control failed, so a refusal proves nothing"; return; fi
  set_case "$n"
  if ! poll 90 asked "$pat"; then
    fail "$name" "never asked (requests: $(tail -n 10 "$root/srv/requests.log" | tr '\n' ' '))"
    quit_app
    return
  fi
  if poll 40 test -e "$receipt"; then bad="an update was staged"; fi
  work_gone || bad="${bad:+$bad; }a .download folder is left"
  quit_app
  [ ! -e "$receipt" ] || bad=${bad:-"an update was staged"}
  [ "$(app_version "$HX")" = "$FROM" ] || bad="${bad:+$bad; }the installed version changed"
  start_app
  poll 60 status || bad="${bad:+$bad; }it no longer starts and answers status"
  quit_app
  if [ -z "$bad" ]; then pass "$name"; else fail "$name" "$bad"; fi
}

tarball='/h0x-ade-[^ ]*\.tar\.gz'
refused 1 "latest.json changed by one byte is refused" '/latest\.json\.minisig$'
refused 2 "latest.json without a signature is refused" '/latest\.json\.minisig$'
refused 3 "an archive with a flipped byte is refused" "$tarball\.minisig\$"
refused 4 "an archive without a signature is refused" "$tarball\.minisig\$"
refused 5 "an archive cut in mid-download is refused" "cut=1 .*$tarball\$"
refused 6 "an older version ($older) is not installed" '/latest\.json\.minisig$'
refused 7 "a server error changes nothing" '/latest\.json$'

summary
