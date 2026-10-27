#!/usr/bin/env bash
# scripts/verify-runner-grant-profile.sh — Inventory, verify, and run canaries for
# protected grant runner configuration (feature runtime-grant-runner-provisioning).
#
# Canonical documents:
#   - docs/engineering-strategy.md
#   - ctl/docs/technical/ci-sandbox-backends.md
#   - docs/technical/runtime-architecture/11-testing.md
#
# Usage:
#   bash scripts/verify-runner-grant-profile.sh                # inventory and canary report
#   bash scripts/verify-runner-grant-profile.sh --json         # JSON report
#   bash scripts/verify-runner-grant-profile.sh --defeat       # execute defeat matrix
#   bash scripts/verify-runner-grant-profile.sh --selftest     # run automated selftest
#   bash scripts/verify-runner-grant-profile.sh --strict       # exit 2 if runner is BLOCKED

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

# Configure only authorized user-level settings: ensure scratch directory exists
mkdir -p "$HOME/tmp"
chmod 0700 "$HOME/tmp" 2>/dev/null || true

STRICT=0
ARGS=()

for arg in "$@"; do
  case "$arg" in
    --strict)
      STRICT=1
      ;;
    *)
      ARGS+=("$arg")
      ;;
  esac
done

status=0
python3 "$ROOT/scripts/verify-runner-grant-profile.py" "${ARGS[@]}" || status=$?

if [ "$status" -eq 2 ] && [ "$STRICT" -eq 0 ]; then
  # Reporting BLOCKED status is an inspection answer; exit 0 unless --strict requested
  exit 0
fi

exit "$status"
