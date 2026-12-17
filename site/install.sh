#!/bin/sh
# Installs telegram-mcp and telegram-mcp-login from the latest release.
#
#   curl -fsSL https://tgmcp.github.io/install.sh | sh
#
# The archive is checked against the release's SHA256SUMS before anything is installed. The
# programs go to ~/.local/bin, or to $TELEGRAM_MCP_INSTALL_DIR when it is set. A version can be
# pinned with TELEGRAM_MCP_VERSION=v0.3.0.
set -eu

repo="IxtiyorXaitov/telegram-mcp-rs"
dir="${TELEGRAM_MCP_INSTALL_DIR:-$HOME/.local/bin}"
version="${TELEGRAM_MCP_VERSION:-}"

say() { printf '%s\n' "$*"; }
fail() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

case "$(uname -s)/$(uname -m)" in
  Darwin/arm64 | Darwin/aarch64) target=aarch64-apple-darwin ;;
  Darwin/x86_64)
    # The Apple silicon build does not run on Intel Macs.
    fail "there is no build for Intel Macs yet; install from source with: cargo install --locked --git https://github.com/$repo telegram-mcp telegram-mcp-login" ;;
  Linux/x86_64 | Linux/amd64) target=x86_64-unknown-linux-gnu ;;
  Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-gnu ;;
  *) fail "no build for $(uname -s) $(uname -m); see https://github.com/$repo#install" ;;
esac

if [ -n "$version" ]; then
  base="https://github.com/$repo/releases/download/$version"
else
  base="https://github.com/$repo/releases/latest/download"
fi
archive="telegram-mcp-$target.tar.gz"

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL --retry 3 -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -O "$2" "$1"; }
else
  fail "needs curl or wget"
fi

if command -v sha256sum >/dev/null 2>&1; then
  digest() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  digest() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  fail "needs sha256sum or shasum to check the download"
fi

tmp="$(mktemp -d 2>/dev/null || mktemp -d -t telegram-mcp)"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "Downloading $archive"
fetch "$base/$archive" "$tmp/$archive" || fail "download failed: $base/$archive"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || fail "download failed: $base/SHA256SUMS"

want="$(awk -v f="$archive" '$2 == f || $2 == "*"f {print $1}' "$tmp/SHA256SUMS")"
[ -n "$want" ] || fail "$archive is not listed in SHA256SUMS"
[ "$(digest "$tmp/$archive")" = "$want" ] || fail "checksum mismatch for $archive; nothing was installed"

mkdir -p "$tmp/x"
tar -xzf "$tmp/$archive" -C "$tmp/x"
mkdir -p "$dir"
# The build being replaced, if any (see the keychain note below).
before=""
[ -f "$dir/telegram-mcp" ] && before="$(digest "$dir/telegram-mcp")"
for bin in telegram-mcp telegram-mcp-login; do
  [ -f "$tmp/x/$bin" ] || fail "$bin is missing from the archive"
  # Replace through a rename, so a running server keeps its old file.
  cp "$tmp/x/$bin" "$dir/.$bin.new"
  chmod 755 "$dir/.$bin.new"
  mv -f "$dir/.$bin.new" "$dir/$bin"
done

say "Installed telegram-mcp and telegram-mcp-login to $dir"
case ":$PATH:" in
  *":$dir:"*) say "Next: telegram-mcp-login --web" ;;
  *)
    say "$dir is not on your PATH. Add it, or run:"
    say "  $dir/telegram-mcp-login --web" ;;
esac

# The per-user settings file, as telegram-mcp finds it.
settings_file() {
  case "${TELEGRAM_MCP_ENV_FILE:-}" in
    *[![:space:]]*) printf '%s\n' "$TELEGRAM_MCP_ENV_FILE"; return ;;
  esac
  case "${XDG_CONFIG_HOME:-}" in
    *[![:space:]]*) printf '%s\n' "$XDG_CONFIG_HOME/telegram-mcp/.env" ;;
    *) if [ -n "${HOME:-}" ]; then printf '%s\n' "$HOME/.config/telegram-mcp/.env"; fi ;;
  esac
}

# macOS takes a new build for a different program and asks before it reads the secrets the old
# one saved in the keychain. An AI app starting the server cannot show that question, so the
# setup page asks it instead.
if [ "$target" = aarch64-apple-darwin ] && [ -n "$before" ] &&
  [ "$before" != "$(digest "$dir/telegram-mcp")" ]; then
  settings="$(settings_file)"
  if [ -f "$settings" ] && grep -q '@keychain' "$settings" 2>/dev/null; then
    say "Your saved sessions are in the macOS keychain: run telegram-mcp-login --web once and choose Always Allow when macOS asks, so this version can read them."
  fi
fi
