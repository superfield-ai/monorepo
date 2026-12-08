#!/usr/bin/env bash
# scripts/check-agents-build-dir.sh — root AGENTS.md must not tell parallel workers to make a private
# CARGO_TARGET_DIR without a release step (feature agents-md-parallel-worker-build-dir). It runs the CI image through
# scripts/ci-image-hand-run.sh, which releases the build dir and keeps the run unprivileged and without egress.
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
has '^trap release_build_dir EXIT' && has 'rm -rf "\$d"' || has 'trap .*rm -rf' || fail "no trap release in $s"
has 'monorepo-ci-user/\$\(basename "\$PWD"\)' || fail "target dir not derived from worktree in $s"
has '(^|[ (])--init( |$)' || fail "the docker run recipe has no --init in $s"
has '(^|[ (])--network none( |$)' || fail "the docker run recipe has no --network none in $s"
has '(^|[ (])--user "\$\(id -u\):\$\(id -g\)"' || fail "the docker run recipe does not run as your own user in $s"
if has '--privileged|docker\.sock'; then fail "$s grants --privileged or the docker socket"; fi
