#!/usr/bin/env bash
# Copy the promoted release binaries (forgectl, workctl, flowd) and the static
# forge-rustc-cache wrapper to a directory on this user's PATH, so any session
# gets the latest build without pointing at ./target/release. The wrapper goes
# next to forgectl because that is where `ci.rustc_cache: true` looks for it
# (`forge_ci::rustc_cache`).
#
#   scripts/install-release.sh [<dest-dir>]     # default: $HOME/.local/bin
#
# FORGE_RELEASE_DIR and FORGE_RUSTC_CACHE_RELEASE_DIR name other source
# directories (default target/release and
# target/x86_64-unknown-linux-gnu/release); the tests use them.
#
# Refuses to run as root and refuses a destination outside the user's home:
# the install must never write root-owned or system-disk files. Refuses a
# release that is stale against trunk (`scripts/check-release.sh`), so only a
# build somebody decided was good enough is published. Each file is copied to a
# temporary name next to the target and renamed over it, which replaces a
# binary a running process (flowd) has open without "text file busy".
# Build first with: cargo release-all && cargo release-rustc-cache
set -eu
root="$(cd "$(dirname "$0")/.." && pwd)"
dest="${1:-$HOME/.local/bin}"
rel="${FORGE_RELEASE_DIR:-$root/target/release}"
wrel="${FORGE_RUSTC_CACHE_RELEASE_DIR:-$root/target/x86_64-unknown-linux-gnu/release}"
if [ "$(id -u)" = 0 ]; then
  echo "refusing to install as root: run this as the user whose PATH should carry the binaries" >&2
  exit 2
fi
case "$dest" in
  "$HOME"/*) ;;
  *) echo "refusing destination '$dest': it must be inside \$HOME ($HOME)" >&2; exit 2 ;;
esac
"$root/scripts/check-release.sh" "$rel" "$wrel" || {
  echo "release binaries are stale against trunk; run: cargo release-all && cargo release-rustc-cache" >&2
  exit 1
}
# The wrapper runs inside CI images whose libc is not this host's, so only a
# static build may be published.
case "$(ldd "$wrel/forge-rustc-cache" 2>&1)" in
  *"statically linked"*) ;;
  *) echo "refusing $wrel/forge-rustc-cache: it is not statically linked; build it with: cargo release-rustc-cache" >&2; exit 1 ;;
esac
mkdir -p "$dest"
for bin in forgectl workctl flowd forge-rustc-cache; do
  src="$rel/$bin"
  [ "$bin" = forge-rustc-cache ] && src="$wrel/$bin"
  tmp="$(mktemp "$dest/.$bin.XXXXXX")"
  cp "$src" "$tmp"
  chmod 0755 "$tmp"
  mv -f "$tmp" "$dest/$bin"
  echo "installed $dest/$bin: $("$dest/$bin" --version | head -n1)"
done
# `superfield-shared-compile-cache`: host builds under the superfield roots
# compile through the shared store by default. Opt out with
# FORGE_RUSTC_CACHE_HOST=0, or later with `forgectl cache disable`. A refusal
# (for example a .cargo/config.toml forgectl did not write) is loud, and the
# install itself still stands.
if [ "${FORGE_RUSTC_CACHE_HOST:-1}" != 0 ]; then
  "$dest/forgectl" cache enable --wrapper "$dest/forge-rustc-cache" \
    || echo "warning: forgectl cache enable refused (above); host builds do not use the shared compile store" >&2
fi
case ":$PATH:" in
  *":$dest:"*) ;;
  *) echo "note: $dest is not on PATH in this shell" >&2 ;;
esac
echo "a running flowd keeps its old build until: systemctl --user restart flowd"
