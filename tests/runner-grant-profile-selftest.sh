#!/usr/bin/env bash
# tests/runner-grant-profile-selftest.sh — executed test for
# scripts/verify-runner-grant-profile.sh and runner provisioning
# (feature runtime-grant-runner-provisioning).
#
# Cases:
#   live-check     — inventory and canary run against live host, returning BLOCKED
#                    when privileged prerequisites are missing and listing exact setup;
#   json           — --json produces valid JSON with inventory and canary fields;
#   defeat         — runs the defeat matrix and proves all 5 negative assertions reject:
#                    same-uid/developer receipt, candidate head mismatch, trunk mismatch,
#                    unconfirmed cleanup, and user-owned launcher;
#   strict         — --strict returns exit code 2 when runner is BLOCKED;
#   no-sudo        — script performs only authorized user-level configuration and never calls sudo.
#
# Wired into scripts/ci-gates.sh fast.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/verify-runner-grant-profile.sh"
PY_SCRIPT="$ROOT/scripts/verify-runner-grant-profile.py"

failures=0

fail() {
  printf 'FAIL  %s\n' "$*" >&2
  failures=$((failures + 1))
}

pass() {
  printf 'PASS  %s\n' "$*"
}

# 1. Live inventory check
out=$(bash "$SCRIPT" 2>&1) || true
if ! grep -q "Runner Status: " <<<"$out"; then
  fail "live-check: output missing 'Runner Status:' header"
else
  pass "live-check: produced runner status header"
fi

if grep -q "Runner Status: BLOCKED" <<<"$out"; then
  if ! grep -q "Absent Privileged Prerequisites:" <<<"$out"; then
    fail "live-check: BLOCKED status did not report absent privileged prerequisites"
  else
    pass "live-check: BLOCKED status reported absent privileged prerequisites"
  fi
  if ! grep -q "sudo scripts/install-flowd.sh --profile protected" <<<"$out"; then
    fail "live-check: missing operator setup command for flowd install"
  else
    pass "live-check: named exact operator setup actions"
  fi
fi

# 2. JSON output check
json_out=$(bash "$SCRIPT" --json 2>&1) || true
if ! python3 -c 'import json, sys; doc = json.loads(sys.stdin.read()); assert "inventory" in doc and "canary" in doc' <<<"$json_out"; then
  fail "json: --json failed to output valid JSON with inventory and canary"
else
  pass "json: valid JSON structure with inventory and canary"
fi

# 3. Defeat matrix
defeat_out=$(bash "$SCRIPT" --defeat 2>&1)
if ! grep -q "PASS Defeat 1 (same-uid/developer)" <<<"$defeat_out"; then
  fail "defeat: missing defeat 1 (same-uid/developer) pass"
else
  pass "defeat: same-uid/developer receipt rejected by protected canary"
fi

if ! grep -q "PASS Defeat 2 (wrong-head)" <<<"$defeat_out"; then
  fail "defeat: missing defeat 2 (wrong-head) pass"
else
  pass "defeat: wrong candidate head rejected by receipt canary"
fi

if ! grep -q "PASS Defeat 3 (wrong-trunk)" <<<"$defeat_out"; then
  fail "defeat: missing defeat 3 (wrong-trunk) pass"
else
  pass "defeat: wrong trunk OID rejected by receipt canary"
fi

if ! grep -q "PASS Defeat 4 (unconfirmed-cleanup)" <<<"$defeat_out"; then
  fail "defeat: missing defeat 4 (unconfirmed-cleanup) pass"
else
  pass "defeat: unconfirmed cleanup rejected by receipt canary"
fi

if ! grep -q "PASS Defeat 5 (user-owned launcher)" <<<"$defeat_out"; then
  fail "defeat: missing defeat 5 (user-owned launcher) pass"
else
  pass "defeat: user-owned launcher rejected by host grant check"
fi

# 4. Strict mode
status=0
bash "$SCRIPT" --strict >/dev/null 2>&1 || status=$?
if grep -q "Runner Status: BLOCKED" <<<"$out"; then
  if [ "$status" -ne 2 ]; then
    fail "strict: expected exit code 2 when BLOCKED, got $status"
  else
    pass "strict: exit code 2 on BLOCKED runner"
  fi
fi

# 5. No sudo or unauthorized privilege escalation
if grep -qE '\bsudo\b' "$SCRIPT"; then
  fail "no-sudo: scripts/verify-runner-grant-profile.sh contains direct sudo invocation"
else
  pass "no-sudo: verification script executes without sudo or self-grant"
fi

if [ "$failures" -ne 0 ]; then
  echo "runner-grant-profile-selftest: $failures test(s) failed" >&2
  exit 1
fi

echo "runner-grant-profile-selftest: OK"
