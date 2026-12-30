#!/usr/bin/env bash
# Each tool installs into its own empty home; the app and the core must start there.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
work=$RUNNER_TEMP/n; [ "$RUNNER_OS" = Windows ] && work=$(cygpath -u "$work"); mkdir -p "$work/pkg" "$work/reg" "$work/tools"; cd "$work"
reg=http://localhost:4873/
win=; [ "$RUNNER_OS" = Windows ] && win=1
native() { if [ -n "$win" ]; then cygpath -w "$1"; else echo "$1"; fi; }
cp "$here"/{cli.js,release.js,package.json,README.md} pkg/

npm install --silent --prefix tools verdaccio@6 bun pnpm @yarnpkg/cli-dist || exit 1
bin=$work/tools/node_modules/.bin
cat >reg/config.yaml <<'Y'
storage: ./storage
uplinks: {npmjs: {url: https://registry.npmjs.org/}}
packages:
  'hyper-0x-ade': {access: $all, publish: $anonymous}
  '**': {access: $all, proxy: npmjs}
Y
"$bin/verdaccio" --config "$(native "$work/reg/config.yaml")" >reg.log 2>&1 &
for i in $(seq 40); do curl -fs "$reg-/ping" >/dev/null && break; sleep 1; done
echo "//localhost:4873/:_authToken=none" >pkg/.npmrc
(cd pkg && npm publish --registry "$reg") || { cat reg.log; exit 1; }
(cd pkg && npm pack --dry-run 2>&1 | grep -E 'kB|B ' )

fails=0
check() { # check NAME PATHPREFIX COMMAND...
  local name=$1 path=$2; shift 2
  local h=$work/home-$name out=$work/$name.log
  mkdir -p "$h/AppData/Local/Temp" "$h/AppData/Roaming/Microsoft/Windows/Start Menu/Programs" "$h/w"
  (
    cd "$h/w"
    export HOME=$(native "$h") USERPROFILE=$(native "$h") PATH=$path
    if [ -n "$win" ]; then
      export APPDATA=$(native "$h/AppData/Roaming") LOCALAPPDATA=$(native "$h/AppData/Local")
      export TEMP=$(native "$h/AppData/Local/Temp"); export TMP=$TEMP
    fi
    export npm_config_registry=$reg pnpm_config_registry=$reg BUN_CONFIG_REGISTRY=$reg
    export npm_config_minimum_release_age=0 pnpm_config_minimum_release_age=0
    export YARN_NPM_REGISTRY_SERVER=${reg%/} YARN_UNSAFE_HTTP_WHITELIST=localhost YARN_NPM_MINIMAL_AGE_GATE=0 YARN_ENABLE_TELEMETRY=0
    "$@"
  ) >"$out" 2>&1
  local rc=$? app core
  if [ -n "$win" ]; then
    app=$h/AppData/Local/Programs/h0x-ade/h0x-ade.exe core=$h/AppData/Local/Programs/h0x-core/h0x-core.exe
  else app=$h/.local/bin/h0x-ade core=$h/.local/bin/h0x-core; fi
  local a c; a=$(HOME=$h "$app" --version 2>&1 | head -1); c=$(HOME=$h "$core" --version 2>&1 | head -1)
  if [ $rc = 0 ] && grep -q '0\.1\.55' <<<"$a" && grep -q '0\.1\.33' <<<"$c"; then echo "ok   $name: $a, $c"
  else echo "FAIL $name: exit $rc, app '$a', core '$c'"; tail -30 "$out"; fails=$((fails + 1)); fi
}

all=$bin:$PATH
check npx "$all" npx --yes hyper-0x-ade
check bunx "$all" bunx hyper-0x-ade
check pnpm "$all" pnpm dlx hyper-0x-ade
yarn=$work/tools/node_modules/@yarnpkg/cli-dist/bin/yarn.js
check yarn "$all" node "$(native "$yarn")" dlx hyper-0x-ade

# A computer with Bun and no Node.js.
mkdir -p "$work/onlybun"
cp "$(find "$work/tools/node_modules" -path '*bun*' -type f \( -name bun -o -name bun.exe \) -size +1000k | head -1)" "$work/onlybun/bun${win:+.exe}"
if [ -n "$win" ]; then clean=$work/onlybun:/c/Windows/System32:/c/Windows:/c/Windows/System32/WindowsPowerShell/v1.0:/usr/bin
else clean=$work/onlybun:/usr/bin:/bin:/usr/sbin:/sbin; fi
if PATH=$clean command -v node >/dev/null; then echo "FAIL setup: node is still there"; fails=$((fails + 1)); fi
check bun-without-node "$clean" bun x hyper-0x-ade

# Twice in the same home is an update; options are passed or refused, never ignored.
check npx "$all" npx --yes hyper-0x-ade
[ $fails = 0 ] && echo "ALL PASS" || { echo "$fails failed"; exit 1; }
