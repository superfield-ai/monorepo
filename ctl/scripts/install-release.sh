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
# directories (default <target-dir>/release and
# <target-dir>/x86_64-unknown-linux-gnu/release); the tests use them.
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
# ctl is a member of the monorepo's one Cargo workspace since 22 October 2026
# (ctl-import-release-cycle), so its build output is the workspace's target
# directory, not ctl/target. Ask cargo itself for it (`target_directory` in
# `cargo metadata`), so CARGO_TARGET_DIR, then the workspace config's
# `build.target-dir` (target/cli), then target/ all resolve as they do for the build.
target="$(cd "$root" && cargo metadata --format-version 1 --no-deps --offline 2>/dev/null | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
[ -n "$target" ] || { echo "cannot resolve the cargo target directory (cargo metadata failed)" >&2; exit 2; }
dest="${1:-$HOME/.local/bin}"
rel="${FORGE_RELEASE_DIR:-$target/release}"
wrel="${FORGE_RUSTC_CACHE_RELEASE_DIR:-$target/x86_64-unknown-linux-gnu/release}"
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
# `ci-node-oci-registry`: forge-oci-serve is optional. flowd mounts it into a
# run's registry container only on a node whose config has `oci_registry:`,
# so it is installed when it was built, and must be static like the wrapper.
# `docker-proxy-granted-egress-via-flowd-proxy`: forge-egress-relay is the
# same: flowd mounts it into a granted docker_api run's relay container.
extra=""
for opt in forge-oci-serve forge-egress-relay; do
  [ -e "$wrel/$opt" ] || continue
  case "$(ldd "$wrel/$opt" 2>&1)" in
    *"statically linked"*) extra="$extra $opt" ;;
    *) echo "refusing $wrel/$opt: it is not statically linked; build it with: cargo release-rustc-cache" >&2; exit 1 ;;
  esac
done
mkdir -p "$dest"
for bin in forgectl workctl flowd forge-rustc-cache $extra; do
  src="$rel/$bin"
  case "$bin" in forge-rustc-cache|forge-oci-serve|forge-egress-relay) src="$wrel/$bin" ;; esac
  tmp="$(mktemp "$dest/.$bin.XXXXXX")"
  cp "$src" "$tmp"
  chmod 0755 "$tmp"
  mv -f "$tmp" "$dest/$bin"
  echo "installed $dest/$bin: $("$dest/$bin" --version | head -n1)"
done
# The host compile cache is never enabled here: the worktree root holds
# other people's projects. Enable it per repo with `forgectl cache enable`
# (docs/technical/rustc-cache.md).
case ":$PATH:" in
  *":$dest:"*) ;;
  *) echo "note: $dest is not on PATH in this shell" >&2 ;;
esac
echo "a running flowd keeps its old build until: systemctl --user restart flowd"
