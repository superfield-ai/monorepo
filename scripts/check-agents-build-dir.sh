#!/usr/bin/env bash
# scripts/check-agents-build-dir.sh — root AGENTS.md must not tell parallel workers to make a private
# CARGO_TARGET_DIR without a release step (feature agents-md-parallel-worker-build-dir). It runs the CI image through
# scripts/ci-image-hand-run.sh, which keeps the run unprivileged and without egress. Since the owner decision of
# 11 December 2026 the script keeps the build dir between runs (hand-runs-hit-the-shared-compile-store): it must
# remove only one run's parts, hold the disk floor, compile with CARGO_INCREMENTAL=0, and mount the host compile
# store writable only for warm-store. It must also record the build dir's owner on each run, so a landing can free it
# (build-output-owned-by-worktree).
# Usage: check-agents-build-dir.sh [AGENTS.md path] [ci-image-hand-run.sh path]
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
f="${1:-$root/AGENTS.md}"
s="${2:-$root/scripts/ci-image-hand-run.sh}"
fail() { echo "check-agents-build-dir: FAIL: $1" >&2; exit 1; }
if grep -q 'private `CARGO_TARGET_DIR`' "$f" && ! grep -q 'trap .*rm -rf' "$f"; then
  fail "'private CARGO_TARGET_DIR' without a release step in $f"
fi
grep -q '^bash scripts/ci-image-hand-run.sh ' "$f" || fail "$f does not run the CI image through scripts/ci-image-hand-run.sh"
code=$(grep -v '^[[:space:]]*#' "$s")
has() { grep -Eq -- "$1" <<<"$code"; }
has '^trap end_run EXIT' || fail "no trap that ends the run in $s"
has 'rm -rf "\$\{d:\?\}/home" "\$d/melt" "\$d/rustc-store"' || fail "a run does not remove its HOME, melt root and own store in $s"
if has '^[[:space:]]*rm -rf "\$d"[[:space:]]*$|chmod -R'; then
  fail "$s removes the whole build dir on every run, or chmods files that may be hardlinks into the host store"
fi
has 'floor_gb=\$\{MONOREPO_HAND_RUN_FLOOR_GB:-40\}' && has 'forgectl build-output release' && has 'exit 3' ||
  fail "no disk floor (40 GB, release of merged or abandoned dirs, then refuse) in $s"
has '^[[:space:]]*forgectl build-output register --worktree "\$PWD" "\$d"' ||
  fail "a run does not register its build dir with its worktree in $s"
has '(^|[ (])-e CARGO_INCREMENTAL=0( |$)' || fail "the docker run recipe does not set CARGO_INCREMENTAL=0 in $s"
has '"\$store:\$store:ro"' || fail "the host compile store is not mounted read-only for ordinary runs in $s"
has 'monorepo-ci-user/\$\(basename "\$PWD"\)' || fail "target dir not derived from worktree in $s"
has '(^|[ (])--init( |$)' || fail "the docker run recipe has no --init in $s"
has '(^|[ (])--network none( |$)' || fail "the docker run recipe has no --network none in $s"
has '(^|[ (])--user "\$\(id -u\):\$\(id -g\)"' || fail "the docker run recipe does not run as your own user in $s"
if has '--privileged|docker\.sock'; then fail "$s grants --privileged or the docker socket"; fi
