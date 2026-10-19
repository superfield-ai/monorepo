#!/usr/bin/env bash
# superfield-build-cleanup: one command that gives back the cargo output of
# finished superfield worktrees across every repo under
# ~/tmp/superfield-worktrees, and the CI cache partitions of merged or removed
# checkouts. A live, unmerged worktree is never touched.
#
#   scripts/build-cleanup.sh --dry-run   # list exactly what would be deleted
#   scripts/build-cleanup.sh             # delete it and report bytes freed
#   scripts/build-cleanup.sh --root DIR  # sweep another worktrees root
#
# The rule lives in forgectl (`forgectl ci build-cleanup`, crates/core
# build_cleanup.rs); this script only finds the binary. Runs as the calling
# user, never as root.
set -euo pipefail
if [ "$(id -u)" = 0 ]; then
  echo "build-cleanup: refusing to run as root" >&2
  exit 1
fi
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# The installed forgectl, never a build under target/ (AGENTS.md, "Which
# binary drives the work").
bin="${FORGECTL_BIN:-$(command -v forgectl || true)}"
if [ -z "$bin" ]; then
  echo "build-cleanup: no forgectl binary (set FORGECTL_BIN or run cargo release-all)" >&2
  exit 1
fi
cd "$repo_root"
exec "$bin" ci build-cleanup "$@"
