#!/bin/sh
# Installs h0x-core, or updates it:
#
#   curl -fsSL https://github.com/hyper-0x/h0x-ADE-Core-Releases/releases/latest/download/install.sh | sh
#
# Into ~/.local/bin/h0x-core. An h0x-core that is already there is swapped
# the planned way (h0x-core update --from): running terminals keep running.
# The download must carry the release key's signature (its .minisig); an
# installed h0x-core checks it before anything downloaded runs.
# H0X_CORE_VERSION=0.2.0 picks a version; H0X_CORE_RELEASES_URL points
# elsewhere (tests); H0X_CORE_INSTALL_DIR installs elsewhere.
set -eu

releases=${H0X_CORE_RELEASES_URL:-https://github.com/hyper-0x/h0x-ADE-Core-Releases/releases}
bin=${H0X_CORE_INSTALL_DIR:-$HOME/.local/bin}

say() { printf '%s\n' "$*"; }
fail() { say "h0x-core: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || fail "needs $1"; }
need curl
need tar

case "$(uname -s)" in
  Linux) os=linux ;;
  Darwin) os=macos ;;
  *) fail "h0x-core runs on Linux and macOS for now" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) fail "no build for $(uname -m)" ;;
esac
target="$os-$arch"

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp" "$bin/h0x-core.staged"' EXIT

# https only, and the download on GitHub; a site set by H0X_CORE_RELEASES_URL
# (tests: a local http one) is trusted as it is.
proto='=https'
[ -n "${H0X_CORE_RELEASES_URL:-}" ] && proto='=https,http'

# A minute without a byte ends a download; a slow one may take as long as it needs.
stalled='--speed-limit 1 --speed-time 60'
manifest="$releases/latest/download/latest.json"
[ -n "${H0X_CORE_VERSION:-}" ] && manifest="$releases/download/v$H0X_CORE_VERSION/manifest.json"
# shellcheck disable=SC2086
curl -fsSL $stalled --proto "$proto" --proto-redir "$proto" "$manifest" -o "$tmp/manifest.json" || fail "cannot reach $manifest"
# Read without jq: the manifest is flat enough for sed once spaces are gone.
flat=$(tr -d '\n ' < "$tmp/manifest.json")
entry=$(printf '%s' "$flat" | sed -n "s/.*\"$target\":{\([^}]*\)}.*/\1/p")
url=$(printf '%s' "$entry" | sed -n 's/.*"url":"\([^"]*\)".*/\1/p')
want=$(printf '%s' "$entry" | sed -n 's/.*"sha256":"\([^"]*\)".*/\1/p')
version=$(printf '%s' "$flat" | sed -n 's/^{"version":"\([^"]*\)".*/\1/p')
[ -n "$url" ] && [ -n "$want" ] || fail "no build for $target in $manifest"

if [ -z "${H0X_CORE_RELEASES_URL:-}" ]; then
  case $url in
    https://github.com/* | https://objects.githubusercontent.com/* | https://release-assets.githubusercontent.com/*) ;;
    *) fail "refusing to download $url: not an https link on GitHub" ;;
  esac
fi
# Fetched exactly as the list gives it (a mirror's signed URL included),
# under the release's own file name: its signature is bound to that name.
asset=${url%%[?#]*}
asset=${asset##*/}
archive="$tmp/$asset"
# shellcheck disable=SC2086
curl -fsSL $stalled --proto "$proto" --proto-redir "$proto" "$url" -o "$archive" || fail "download failed: $url"
[ "$(sha256 "$archive")" = "$want" ] || fail "the download is damaged (checksum mismatch); try again"
# The checksum comes from the same place as the file: the signature is what
# proves the release key made it. Nothing from the download runs before that
# is checked. An h0x-core already installed (0.1.9 or newer, which has
# `update --from --check`) does the checking; only a first install, with
# nothing trusted on this machine yet, lets the downloaded h0x-core check
# itself (trust on first use: TLS to GitHub and the manifest's checksum).
# A site set by H0X_CORE_RELEASES_URL (tests) is not signed.
# Runs of the installed h0x-core are bounded (seconds in H0X_CORE_INSTALL_SECS, for
# tests; else 30 for --version, 120 for --check): one that does not answer in time
# stops the install.
bounded() {
  secs=$1; shift
  if command -v timeout >/dev/null 2>&1; then timeout "$secs" "$@"; return; fi
  "$@" & pid=$!
  # The program dies before its children: a script whose child is killed first
  # carries on and can exit 0. List the children while it still has them.
  # From there on this helper is not stopped itself, or the children would stay.
  # shellcheck disable=SC2086
  ( sleep "$secs"; trap '' TERM; kids=$(pgrep -P "$pid") || :; kill "$pid"; [ -z "$kids" ] || kill $kids ) >/dev/null 2>&1 & killer=$!
  rc=0; wait "$pid" || rc=$?
  kill "$killer" 2>/dev/null || true
  return "$rc"
}
checks_signatures() {
  [ -x "$bin/h0x-core" ] || return 1
  secs=${H0X_CORE_INSTALL_SECS:-30}
  rc=0
  bounded "$secs" "$bin/h0x-core" --version >"$tmp/installed.version" 2>/dev/null || rc=$?
  case $rc in
    0) ;;
    124 | 137 | 143) fail "the installed $bin/h0x-core did not answer within $secs seconds, so nothing was changed; try again" ;;
    *) return 1 ;;
  esac
  # X.Y.Z, then anything (a build note, a prerelease). A prerelease sorts below its
  # release (semver): 0.1.9-rc.1 is older than 0.1.9, 0.1.10-rc.1 is newer.
  v=$(sed -n 's/^h0x-core \([0-9][0-9]*\)\.\([0-9][0-9]*\)\.\([0-9][0-9]*\)\(.*\)$/\1 \2 \3 \4/p' "$tmp/installed.version" | head -n 1)
  [ -n "$v" ] || return 1
  # shellcheck disable=SC2086
  set -f; set -- $v; set +f
  [ "${#1}" -le 9 ] && [ "${#2}" -le 9 ] && [ "${#3}" -le 9 ] || return 1
  [ "$1" -gt 0 ] || [ "$2" -gt 1 ] || { [ "$2" -eq 1 ] && [ "$3" -gt 9 ]; } && return 0
  [ "$1" -eq 0 ] && [ "$2" -eq 1 ] && [ "$3" -eq 9 ] || return 1
  case ${4:-} in -*) return 1 ;; esac
  return 0
}
signed=
if [ -z "${H0X_CORE_RELEASES_URL:-}" ]; then
  signed=1
  # shellcheck disable=SC2086
curl -fsSL $stalled --proto "$proto" --proto-redir "$proto" "${url%%[?#]*}.minisig" -o "$archive.minisig" || fail "no signature for $asset: ${url%%[?#]*}.minisig"
  if checks_signatures; then
    bounded "${H0X_CORE_INSTALL_SECS:-120}" "$bin/h0x-core" update --from "$archive" --check >/dev/null || fail "$asset is not signed by the h0x-core release key (see above)"
    signed=installed
  fi
fi
tar -xzf "$archive" -C "$tmp"
core=$tmp/h0x-core
if ! "$core" --version >/dev/null 2>&1; then
  # A noexec mount under the temp dir fails the check with EACCES, which is
  # not "cannot run here": stage on the destination filesystem and re-check.
  mkdir -p "$bin"
  core=$bin/h0x-core.staged
  cp "$tmp/h0x-core" "$core" && chmod 755 "$core" || fail "cannot stage h0x-core in $bin"
  "$core" --version >/dev/null 2>&1 || fail "the downloaded h0x-core does not run on this machine"
fi
if [ "$signed" = 1 ]; then
  say "h0x-core: no installed h0x-core can check the signature: the downloaded one does (trusted on first use: TLS to GitHub and the checksum)."
  "$core" update --from "$archive" --check >/dev/null || fail "$asset is not signed by the h0x-core release key (see above)"
fi
mkdir -p "$bin"

if [ -x "$bin/h0x-core" ]; then
  # Swapped the planned way, so its terminals keep running.
  # The signed archive; a core older than this one takes only the bare binary
  # (verified above, so only who swaps changes).
  if [ -n "${H0X_CORE_RELEASES_URL:-}" ]; then from=$core; else from=$archive; fi
  if ! "$bin/h0x-core" update --from "$from" >/dev/null 2>"$tmp/update.err"; then
    "$bin/h0x-core" update --from "$core" >/dev/null 2>>"$tmp/update.err" ||
      { cat "$tmp/update.err" >&2; fail "updating $bin/h0x-core failed (see above)"; }
  fi
  say "h0x-core updated to $version."
else
  cp "$core" "$bin/h0x-core.new"
  chmod 755 "$bin/h0x-core.new"
  mv -f "$bin/h0x-core.new" "$bin/h0x-core"
  say "h0x-core $version installed into $bin/h0x-core."
fi

# h0x-wt beside it, when the archive carries it (older archives do not), on an update too:
# a core from before h0x-wt does not unpack it.
if [ -f "$tmp/h0x-core-tools/h0x-wt" ] && [ ! -L "$tmp/h0x-core-tools/h0x-wt" ]; then
  mkdir -p "$bin/h0x-core-tools"
  cp "$tmp/h0x-core-tools/h0x-wt" "$bin/h0x-core-tools/h0x-wt.new"
  chmod 755 "$bin/h0x-core-tools/h0x-wt.new"
  mv -f "$bin/h0x-core-tools/h0x-wt.new" "$bin/h0x-core-tools/h0x-wt"
fi

case ":$PATH:" in
  *":$bin:"*) ;;
  *) say "Add $bin to your PATH to use h0x-core." ;;
esac
say "Agents: h0x-core --skill. People: h0x-core --help."
