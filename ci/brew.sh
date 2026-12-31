#!/usr/bin/env bash
set -euo pipefail
trap 'echo "FAIL line $LINENO: $BASH_COMMAND"' ERR
here=$(cd "$(dirname "$0")" && pwd)
export HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ANALYTICS=1 HOMEBREW_NO_INSTALL_CLEANUP=1
if [ "$(uname)" = Linux ]; then
  sudo apt-get update -qq
  sudo apt-get install -y -qq --no-install-recommends xvfb libvulkan1 mesa-vulkan-drivers \
    libxkbcommon0 libxkbcommon-x11-0 libwayland-client0 libfontconfig1 libx11-xcb1 libxcb-xkb1 libegl1 libgl1 >/dev/null
  command -v brew >/dev/null || [ -x /home/linuxbrew/.linuxbrew/bin/brew ] ||
    NONINTERACTIVE=1 bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)" >/dev/null
  eval "$(/home/linuxbrew/.linuxbrew/bin/brew shellenv)"
fi
brew --version | head -1
# A tap like the public one: a git repository, added by address.
src=$RUNNER_TEMP/tap; mkdir -p "$src/Formula"; cd "$src"; git init -q -b main
git config user.name t; git config user.email t@example.invalid
cp "$here/old/hyper-0x-ade.rb" Formula/; git add -A; git commit -qm old
brew tap hyper-0x/tap "$src"
f=hyper-0x/tap/hyper-0x-ade
if brew install $f >"$RUNNER_TEMP/untrusted.log" 2>&1; then echo "note: installs without trusting the tap"; brew uninstall hyper-0x-ade
else echo "note: without trust brew says: $(grep -i trust "$RUNNER_TEMP/untrusted.log" | head -2 || true)"; brew trust hyper-0x/tap; fi
is() { test "$(h0x-ade --version)" = "h0x-ade $1" && echo "ok   $2: $(h0x-ade --version)"; }
starts() {
  export H0X_ADE_HOME=$RUNNER_TEMP/ade-$1 H0X_CORE_SESSION=brew HC_SESSION=brew; mkdir -p "$H0X_ADE_HOME"
  local run=(h0x-ade); [ "$(uname)" = Darwin ] || run=(xvfb-run -a h0x-ade)
  "${run[@]}" >"$RUNNER_TEMP/$1.log" 2>&1 & local p=$!
  sleep 12
  if kill -0 $p 2>/dev/null; then echo "ok   $1: the app is open after 12 seconds"; else echo "FAIL $1: the app ended"; tail -20 "$RUNNER_TEMP/$1.log"; exit 1; fi
  pkill -f 'h0x-ade|HyperOx' || true; wait $p 2>/dev/null || true
}
brew install $f; is 0.1.56 "old version"
cp "$here/new/hyper-0x-ade.rb" Formula/; git commit -qam new
git -C "$(brew --repository hyper-0x/tap)" pull -q
brew upgrade $f; is 0.1.61 update; starts update
brew uninstall hyper-0x-ade; ! command -v h0x-ade; echo "ok   uninstall"
brew cleanup -s hyper-0x-ade >/dev/null 2>&1 || true
brew install $f; is 0.1.61 fresh
if [ "$(uname)" = Darwin ]; then
  app=$(brew --prefix hyper-0x-ade)/libexec/HyperOx.app
  codesign --verify --deep --strict "$app" && echo "ok   the app's signature is whole"
  ! xattr -r "$app" | grep -q com.apple.quarantine && echo "ok   no quarantine mark"
else
  test ! -e "$(brew --prefix hyper-0x-ade)/libexec/h0x-ade.svg" && echo "ok   the app leaves updates to Homebrew"
fi
starts fresh
brew style $f; brew test $f; echo "ok   style and test"
echo "ALL PASS"
