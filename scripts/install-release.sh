#!/usr/bin/env bash
# Copy the promoted release binaries (forgectl, workctl, flowd) to a directory
# on this user's PATH, so any session gets the latest build without pointing
# at ./target/release.
#
#   scripts/install-release.sh [<dest-dir>]     # default: $HOME/.local/bin
#
# Refuses to run as root and refuses a destination outside the user's home:
# the install must never write root-owned or system-disk files. Refuses a
# release that is stale against trunk (`scripts/check-release.sh`), so only a
# build somebody decided was good enough is published. Each file is copied to a
# temporary name next to the target and renamed over it, which replaces a
# binary a running process (flowd) has open without "text file busy".
# Build first with: cargo release-all
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
dest="${1:-$HOME/.local/bin}"
if [ "$(id -u)" = 0 ]; then
  echo "refusing to install as root: run this as the user whose PATH should carry the binaries" >&2
  exit 2
fi
case "$dest" in
  "$HOME"/*) ;;
  *) echo "refusing destination '$dest': it must be inside \$HOME ($HOME)" >&2; exit 2 ;;
esac
"$root/scripts/check-release.sh" || {
  echo "release binaries are stale against trunk; run: cargo release-all" >&2
  exit 1
}
mkdir -p "$dest"
for bin in forgectl workctl flowd; do
  tmp="$(mktemp "$dest/.$bin.XXXXXX")"
  cp "$root/target/release/$bin" "$tmp"
  chmod 0755 "$tmp"
  mv -f "$tmp" "$dest/$bin"
  echo "installed $dest/$bin: $("$dest/$bin" --version | head -n1)"
done
case ":$PATH:" in
  *":$dest:"*) ;;
  *) echo "note: $dest is not on PATH in this shell" >&2 ;;
esac
echo "a running flowd keeps its old build until: systemctl --user restart flowd"
