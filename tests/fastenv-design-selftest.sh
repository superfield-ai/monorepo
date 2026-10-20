#!/usr/bin/env bash
# tests/fastenv-design-selftest.sh — executed test for
# scripts/check-fastenv-design.sh (feature fastenv-redesign-architecture).
#
# Copies fastenv's docs into a temp tree for each case, then proves the live
# docs pass and each defeat fails: an untagged claim row, OD-5 put back to
# open, a missing decision date, a dropped grant refusal, a dropped backend
# refusal, and a dropped registry-off rule.
#
# No git: the temp tree is a plain copy. Wired into scripts/ci-gates.sh.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/check-fastenv-design.sh"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

failures=0

# run_case <name> <expected: pass|fail> <file under docs> <python re.sub pattern> <replacement> [required output regex]
run_case() {
  local name="$1" expected="$2" file="$3" pattern="$4" replacement="$5" want="${6:-}"
  local tree="$TMP/$name"
  mkdir -p "$tree/crates/fastenv"
  cp -a "$ROOT/crates/fastenv/docs" "$tree/crates/fastenv/docs"
  if [ -n "$file" ]; then
    python3 - "$tree/crates/fastenv/docs/$file" "$pattern" "$replacement" <<'PY'
import re, sys
path, pattern, replacement = sys.argv[1:4]
text = open(path).read()
new, n = re.subn(pattern, replacement, text, count=1, flags=re.M)
if n != 1:
    sys.exit(f"mutation did not apply: {pattern!r} in {path}")
open(path, "w").write(new)
PY
  fi
  local out status=0
  out=$(bash "$SCRIPT" "$tree" 2>&1) || status=$?
  local got=pass
  [ "$status" -ne 0 ] && got=fail
  if [ "$got" != "$expected" ]; then
    printf 'FAIL  %s: expected %s, got %s\n%s\n' "$name" "$expected" "$got" "$out"
    failures=$((failures + 1))
    return
  fi
  if [ -n "$want" ] && ! grep -qE "$want" <<<"$out"; then
    printf 'FAIL  %s: output lacks /%s/\n%s\n' "$name" "$want" "$out"
    failures=$((failures + 1))
    return
  fi
  printf 'PASS  %s (%s)\n' "$name" "$expected"
}

run_case live pass "" "" ""
run_case untagged-claim fail redesign-architecture.md \
  '(\| G-1 \|.*\| )inferred:' '\1assumed:' 'without a verified or inferred tag: G-1'
run_case od5-reopened fail prd.md \
  '^\*\*Decided: isolation strength \(OD-5\), 19 October 2026\.\*\*' \
  '**Open decision: isolation strength.**' 'prd.md records OD-5 with its date'
run_case od5-arch-open fail architecture.md \
  '^Decided 19 October 2026, option \(c\)' 'Open, option unknown' \
  'architecture.md marks OD-5 decided'
run_case no-grant-refusal fail redesign-architecture.md \
  'fastenv: refused: the fastenv host grant is missing' 'fastenv: warning: degraded' \
  'refusal on a host without the grant'
run_case no-backend-refusal fail redesign-architecture.md \
  "fastenv: refused: this job selects backend 'docker'" 'fastenv: runs anyway' \
  'job selects another backend'
run_case no-registry-rule fail redesign-architecture.md \
  'no node registry is configured' 'falls back to Docker Hub' \
  'registry is off'

if [ "$failures" -ne 0 ]; then
  echo "fastenv-design-selftest: $failures case(s) failed" >&2
  exit 1
fi
echo "fastenv-design-selftest: all cases passed"
