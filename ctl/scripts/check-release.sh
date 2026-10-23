#!/usr/bin/env bash
# Report which of the release binaries (forgectl, workctl, flowd, and the
# static forge-rustc-cache wrapper) differ from trunk. Exit 0 when all are
# current, 1 when any is stale.
#
#   scripts/check-release.sh [<bin-dir> [<wrapper-dir>]]
#
# <bin-dir> defaults to <repo-root>/target/release. <wrapper-dir> defaults to
# <bin-dir> when one is named, else to
# <repo-root>/target/x86_64-unknown-linux-gnu/release, where
# `cargo release-rustc-cache` puts the static build.
#
# A binary is current only when `<bin> --version` carries the exact short sha of
# HEAD with no `-dirty` / `-unknown` suffix. `--version` never starts the flowd
# daemon, so this is safe to run beside a live one.
# Rebuild with: cargo release-all && cargo release-rustc-cache   (see AGENTS.md)
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
# ctl is a member of the monorepo's one Cargo workspace since 22 October 2026
# (ctl-import-release-cycle), so its build output is the workspace's target
# directory, not ctl/target. CARGO_TARGET_DIR wins when set, as it does for cargo.
target="${CARGO_TARGET_DIR:-$(dirname "$(cd "$root" && cargo locate-project --workspace --message-format plain)")/target}"
dir="${1:-$target/release}"
if [ -n "${1:-}" ]; then wdir="${2:-$1}"; else wdir="$target/x86_64-unknown-linux-gnu/release"; fi
# FORGE_GIT_COMMIT_OVERRIDE is how a confined container (whose worktree .git
# points at an unreachable gitdir) learns the trunk sha; see crates/core/build.rs.
if [ -n "${FORGE_GIT_COMMIT_OVERRIDE:-}" ]; then
  head="${FORGE_GIT_COMMIT_OVERRIDE%-dirty}"; head="${head%-unknown}"
else
  head="$(git -C "$root" rev-parse --short HEAD)" || { echo "not a git checkout" >&2; exit 2; }
fi
stale=0
for bin in forgectl workctl flowd forge-rustc-cache; do
  path="$dir/$bin"
  [ "$bin" = forge-rustc-cache ] && path="$wdir/$bin"
  if [ ! -x "$path" ]; then
    echo "STALE   $bin: missing ($path)"; stale=1; continue
  fi
  out="$("$path" --version 2>/dev/null)" || out=""
  # Banner shape: `<name> <ver> (<sha>[-dirty|-unknown]) · ...`
  stamp="$(printf '%s' "$out" | sed -n 's/^[^ ]* [^ ]* (\([^)]*\)).*/\1/p' | head -n1)"
  if [ "$stamp" = "$head" ]; then
    echo "current $bin: $stamp"
  else
    echo "STALE   $bin: built at '${stamp:-unreadable}', trunk is $head"; stale=1
  fi
done
exit "$stale"
