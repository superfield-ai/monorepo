#!/usr/bin/env bash
# Report which of the three release binaries (forgectl, workctl, flowd) differ
# from trunk. Exit 0 when all three are current, 1 when any is stale.
#
#   scripts/check-release.sh [<bin-dir>]     # default: <repo-root>/target/release
#
# A binary is current only when `<bin> --version` carries the exact short sha of
# HEAD with no `-dirty` / `-unknown` suffix. `--version` never starts the flowd
# daemon, so this is safe to run beside a live one.
# Rebuild all three with: cargo release-all   (see AGENTS.md)
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
dir="${1:-$root/target/release}"
# FORGE_GIT_COMMIT_OVERRIDE is how a confined container (whose worktree .git
# points at an unreachable gitdir) learns the trunk sha; see crates/core/build.rs.
if [ -n "${FORGE_GIT_COMMIT_OVERRIDE:-}" ]; then
  head="${FORGE_GIT_COMMIT_OVERRIDE%-dirty}"; head="${head%-unknown}"
else
  head="$(git -C "$root" rev-parse --short HEAD)" || { echo "not a git checkout" >&2; exit 2; }
fi
stale=0
for bin in forgectl workctl flowd; do
  path="$dir/$bin"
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
