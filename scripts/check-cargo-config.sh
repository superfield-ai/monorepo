#!/usr/bin/env bash
# scripts/check-cargo-config.sh — no tracked cargo config may set target-dir (or build.target-dir) to a '~' path.
# Cargo does not expand '~', so it builds into a literal '~' directory beside .cargo
# (feature fastenv-cargo-config-target-dir-tilde).
# Usage: check-cargo-config.sh [config file ...]   (default: every tracked .cargo/config.toml and .cargo/config)
set -euo pipefail
cd "$(dirname "$0")/.."
if [ "$#" -gt 0 ]; then files=("$@"); else mapfile -t files < <(git ls-files '*.cargo/config.toml' '*.cargo/config'); fi
bad=0
for f in "${files[@]}"; do
  [ -f "$f" ] || continue
  hits=$(grep -nE '^[[:space:]]*(build\.)?target-dir[[:space:]]*=[[:space:]]*["'"'"']?~' "$f" || true)
  if [ -n "$hits" ]; then
    while IFS= read -r l; do echo "check-cargo-config: FAIL: $f:$l sets target-dir to a '~' path, which cargo does not expand" >&2; done <<<"$hits"
    bad=1
  fi
done
exit "$bad"
