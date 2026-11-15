#!/usr/bin/env bash
# scripts/check-agents-build-dir.sh — root AGENTS.md must not tell parallel workers to make a private
# CARGO_TARGET_DIR without a release step (feature agents-md-parallel-worker-build-dir).
# Usage: check-agents-build-dir.sh [AGENTS.md path]
set -euo pipefail
f="${1:-$(cd "$(dirname "$0")/.." && pwd)/AGENTS.md}"
if grep -q 'private `CARGO_TARGET_DIR`' "$f" && ! grep -q 'trap .*rm -rf' "$f"; then
  echo "check-agents-build-dir: FAIL: 'private CARGO_TARGET_DIR' without a release step in $f" >&2
  exit 1
fi
grep -q 'trap .*rm -rf' "$f" || { echo "check-agents-build-dir: FAIL: no trap release in $f" >&2; exit 1; }
grep -q 'monorepo-ci-user/\$(basename "\$PWD")' "$f" || { echo "check-agents-build-dir: FAIL: target dir not derived from worktree in $f" >&2; exit 1; }
grep -Eq 'docker run .*--init( |$)' "$f" || { echo "check-agents-build-dir: FAIL: the docker run recipe has no --init in $f" >&2; exit 1; }
