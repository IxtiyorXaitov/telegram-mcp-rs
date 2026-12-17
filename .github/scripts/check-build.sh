#!/bin/sh
# Usage: check-build.sh TARGET DIR
#
# Checks the release programs built for TARGET in DIR before they are shipped:
# - *-linux-gnu: they run on the glibc version site/install.sh requires before it picks them
#   (gnu_glibc), so the script never hands a system a build it cannot start;
# - *-linux-musl: they are static, with no shared libraries to load;
# - when the runner can execute them, they start.
set -eu

target="$1"
dir="$2"
fail() { printf '::error::%s\n' "$*"; exit 1; }

ext=""
case "$target" in *-windows-*) ext=.exe ;; esac
for bin in telegram-mcp telegram-mcp-login; do
  [ -f "$dir/$bin$ext" ] || fail "$dir/$bin$ext was not built"
done

case "$target" in
  *-linux-gnu)
    want="$(sed -n 's/^gnu_glibc=//p' site/install.sh)"
    [ -n "$want" ] || fail "site/install.sh does not set gnu_glibc"
    for bin in telegram-mcp telegram-mcp-login; do
      need="$(objdump -T "$dir/$bin" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/^GLIBC_//' |
        sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)"
      [ -n "$need" ] || fail "no glibc symbol versions found in $bin"
      echo "$bin needs glibc $need (install.sh picks this build from glibc $want)"
      awk -v a="$want" -v b="$need" 'BEGIN {
        split(a, x, "."); split(b, y, ".")
        exit !(x[1] + 0 > y[1] + 0 || (x[1] + 0 == y[1] + 0 && x[2] + 0 >= y[2] + 0))
      }' || fail "$bin needs glibc $need, newer than gnu_glibc=$want in site/install.sh; raise it there and in the download tables (README.md, .github/release-head.md)"
    done ;;
  *-linux-musl)
    for bin in telegram-mcp telegram-mcp-login; do
      if readelf -d "$dir/$bin" | grep -q '(NEEDED)'; then
        readelf -d "$dir/$bin" | grep '(NEEDED)'
        fail "$bin loads shared libraries; the musl build must be static"
      fi
      echo "$bin is static"
    done ;;
esac

host="$(rustc -vV | sed -n 's/^host: //p')"
case "$target" in
  "$host" | "${host%%-*}-unknown-linux-musl")
    "$dir/telegram-mcp$ext" --version
    "$dir/telegram-mcp-login$ext" --help > /dev/null
    echo "both programs start" ;;
  *) echo "not started: a $host runner cannot run $target programs" ;;
esac
