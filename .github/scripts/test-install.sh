#!/bin/sh
# Usage: test-install.sh TARGET   (from the repository root)
#
# Runs site/install.sh as a user would, against the latest published release, and checks that it
# installed the TARGET build, then updates over it. A release made before TARGET was built has
# no archive for it: then the script must say exactly that and stop. Finally, a pinned version
# that is not published must fail with a clear message.
set -eu

target="$1"
work="$(mktemp -d)"
bin="$work/bin"
fail() { printf '::error::%s\n' "$*"; exit 1; }

if TELEGRAM_MCP_INSTALL_DIR="$bin" sh site/install.sh > "$work/log" 2>&1; then
  cat "$work/log"
  grep -qF "($target)" "$work/log" || fail "install.sh did not install the $target build"
  "$bin/telegram-mcp" --version
  "$bin/telegram-mcp-login" --help > /dev/null
  echo "Updating over the installed programs"
  TELEGRAM_MCP_INSTALL_DIR="$bin" sh site/install.sh
  "$bin/telegram-mcp" --version
else
  cat "$work/log"
  grep -qF "the latest release has no build for $target" "$work/log" || fail "install.sh failed"
  echo "The latest release has no $target build yet, and install.sh said so."
fi

if TELEGRAM_MCP_INSTALL_DIR="$work/old" TELEGRAM_MCP_VERSION=v0.0.1 sh site/install.sh > "$work/old.log" 2>&1; then
  cat "$work/old.log"
  fail "install.sh claims to have installed v0.0.1, which was never published"
fi
cat "$work/old.log"
grep -qF "v0.0.1 is no longer available" "$work/old.log" || fail "no clear message for a version that is not published"
[ ! -e "$work/old" ] || fail "install.sh created the install folder for a version it could not download"
rm -rf "$work"
