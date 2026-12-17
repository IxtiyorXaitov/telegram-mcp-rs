#!/bin/sh
# Installs telegram-mcp and telegram-mcp-login from the latest release.
#
#   curl -fsSL https://tgmcp.github.io/install.sh | sh
#
# The archive is checked against the release's SHA256SUMS before anything is installed. The
# programs go to ~/.local/bin, or to $TELEGRAM_MCP_INSTALL_DIR when it is set. A version can be
# pinned with TELEGRAM_MCP_VERSION=v0.3.1, as long as that release is still published: only the
# newest release is kept for download.
#
# On Linux the glibc build is used when the system's glibc is at least gnu_glibc (below).
# Anything else (musl systems such as Alpine, an older glibc, or a C library this script cannot
# identify) gets the static musl build, which runs on any Linux.
set -eu

repo="IxtiyorXaitov/telegram-mcp-rs"
dir="${TELEGRAM_MCP_INSTALL_DIR:-$HOME/.local/bin}"
version="${TELEGRAM_MCP_VERSION:-}"
# The oldest glibc the *-linux-gnu builds run on. The release builds them on Ubuntu 24.04; CI
# checks the built programs against this value.
gnu_glibc=2.39

say() { printf '%s\n' "$*"; }
fail() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

# The system's glibc version ("2.39"), or nothing on musl or when it cannot be told.
glibc_version() {
  v="$(getconf GNU_LIBC_VERSION 2>/dev/null)" || v=""
  case "$v" in
    "glibc "*) v="${v#glibc }" ;;
    *)
      v="$(ldd --version 2>&1 | head -n 1)" || v=""
      case "$v" in
        *GLIBC* | *"GNU libc"*) v="${v##* }" ;;
        *) v="" ;;
      esac ;;
  esac
  case "$v" in
    [0-9]*.[0-9]*) printf '%s\n' "$v" ;;
  esac
}

# Whether the dotted version $1 is at least $2 (compares major.minor).
at_least() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    split(a, x, "."); split(b, y, ".")
    exit !(x[1] + 0 > y[1] + 0 || (x[1] + 0 == y[1] + 0 && x[2] + 0 >= y[2] + 0))
  }'
}

linux_target() {
  glibc="$(glibc_version)"
  if [ -n "$glibc" ] && at_least "$glibc" "$gnu_glibc"; then
    target="$1-unknown-linux-gnu"
  else
    target="$1-unknown-linux-musl"
  fi
}

case "$(uname -s)/$(uname -m)" in
  Darwin/arm64 | Darwin/aarch64) target=aarch64-apple-darwin ;;
  Darwin/x86_64)
    # A shell running under Rosetta on Apple silicon reports x86_64 too.
    if [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
      target=aarch64-apple-darwin
    else
      target=x86_64-apple-darwin
    fi ;;
  Linux/x86_64 | Linux/amd64) linux_target x86_64 ;;
  Linux/aarch64 | Linux/arm64) linux_target aarch64 ;;
  *) fail "no build for $(uname -s) $(uname -m); see https://github.com/$repo#install" ;;
esac

# "0.3.1" means the tag v0.3.1.
case "$version" in
  "" | v*) ;;
  *) version="v$version" ;;
esac
latest="https://github.com/$repo/releases/latest/download"
if [ -n "$version" ]; then
  base="https://github.com/$repo/releases/download/$version"
  release="release $version"
else
  base="$latest"
  release="the latest release"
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

if ! fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS"; then
  # Older releases are deleted once a new one is out. If the latest one downloads, the network
  # is fine and the pinned version is gone.
  if [ -n "$version" ] && fetch "$latest/SHA256SUMS" "$tmp/latest" 2>/dev/null; then
    fail "$version is no longer available: only the newest release is kept for download. Unset TELEGRAM_MCP_VERSION to install it (https://github.com/$repo/releases/latest)"
  fi
  fail "download failed: $base/SHA256SUMS"
fi

want="$(awk -v f="$archive" '$2 == f || $2 == "*"f {print $1}' "$tmp/SHA256SUMS")"
[ -n "$want" ] || fail "$release has no build for $target; see https://github.com/$repo#install"

say "Downloading $archive"
fetch "$base/$archive" "$tmp/$archive" || fail "download failed: $base/$archive"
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

say "Installed telegram-mcp and telegram-mcp-login ($target) to $dir"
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
case "$target" in
  *-apple-darwin)
    if [ -n "$before" ] && [ "$before" != "$(digest "$dir/telegram-mcp")" ]; then
      settings="$(settings_file)"
      if [ -f "$settings" ] && grep -q '@keychain' "$settings" 2>/dev/null; then
        say "Your saved sessions are in the macOS keychain: run telegram-mcp-login --web once and choose Always Allow when macOS asks, so this version can read them."
      fi
    fi ;;
esac
