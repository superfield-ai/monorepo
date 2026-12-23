#!/usr/bin/env bash
# tests/ci-gates-order-selftest.sh — scripts/ci-gates.sh runs the cheap gates before the long ones, and reports each
# gate as it starts and ends (feature forgectl-ci-shows-progress-cheapest-first).
#
# Cases, each against the real scripts/ci-gates.sh (or a copy of it for the defeat run):
#   order     — the "cheap tests" step comes before rustfmt, clippy, and the cargo test step;
#   markers   — the step functions print a start and an end marker with the name and the seconds, and the step that
#               was running when the script failed ends with `fail`;
#   fail-fast — the test runs use --no-fail-fast only when FORGE_CI_NO_FAIL_FAST is set;
#   defeat    — a copy with the cheap tests step moved after clippy fails the order case, so the case fails for the
#               order's sake.
#
# Reads files only. Wired into scripts/ci-gates.sh fast.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() {
  echo "ci-gates-order-selftest: FAIL: $*" >&2
  exit 1
}

# The line number of the first `step "<name>"` call in a script, bare or as `if step "<name>" <kind>...; then` (a step a
# proof can reuse, gate-steps-reuse-proofs-for-identical-trees).
step_line() {
  grep -nE "^ *(if )?step \"$2\"( .*; then)?\$" "$1" | head -n 1 | cut -d: -f1
}

# Fails unless the cheap tests step comes before every long gate in the script at $1.
check_order() {
  local script=$1 cheap long name
  cheap=$(step_line "$script" "cheap tests")
  [ -n "$cheap" ] || { echo "no cheap tests step" >&2; return 1; }
  for name in rustfmt clippy "cargo test"; do
    long=$(step_line "$script" "$name")
    [ -n "$long" ] || { echo "no $name step" >&2; return 1; }
    if [ "$cheap" -ge "$long" ]; then
      echo "cheap tests (line $cheap) does not come before $name (line $long)" >&2
      return 1
    fi
  done
}

check_order "$ROOT/scripts/ci-gates.sh" || fail "order"
echo "ok: order"

# The CI plan check and its self-test run in the "ci gate order" step.
gate_step=$(sed -n '/^if step "ci gate order" check; then$/,/^fi$/p' "$ROOT/scripts/ci-gates.sh")
for line in 'check bash scripts/check-ci-strategy.sh' 'check bash scripts/check-ci-strategy.sh --selftest'; do
  grep -qxF "  $line" <<<"$gate_step" || fail "the ci gate order step does not run: $line"
done
echo "ok: ci-strategy"

# The step functions, run alone: two steps, then a failure.
sed -n '/^script_start=/,/^trap finish EXIT/p' "$ROOT/scripts/ci-gates.sh" | sed '$d' >"$TMP/steps.sh"
[ -s "$TMP/steps.sh" ] || fail "could not extract the step functions"
# The functions call restore_blocking_stdio, which the script sources before the extracted part.
out=$(CI_HOST_PROOFS=off bash -c 'set -euo pipefail; mode=ci; . "$2"; . "$1"; step first; step second; false_status=3; end_step "$false_status"' _ "$TMP/steps.sh" "$ROOT/scripts/blocking-stdio.sh")
printf '%s\n' "$out" | grep -Eq '^::forge-gate:: start [0-9]+ first$' || fail "no start marker for the first step"
printf '%s\n' "$out" | grep -Eq '^::forge-gate:: end [0-9]+ [0-9]+ ok first$' || fail "no ok end marker for the first step"
printf '%s\n' "$out" | grep -Eq '^::forge-gate:: end [0-9]+ [0-9]+ fail second$' || fail "no fail end marker for the failed step"
echo "ok: markers"

grep -q 'FORGE_CI_NO_FAIL_FAST' "$ROOT/scripts/ci-gates.sh" || fail "fail-fast: the script does not read FORGE_CI_NO_FAIL_FAST"
if grep -n -- '--no-fail-fast' "$ROOT/scripts/ci-gates.sh" | grep -v 'fail_fast_args=(--no-fail-fast)' |
  grep -v '^[0-9]*:#' | grep -v 'cargo test --no-fail-fast -p melt-cli' | grep -v 'cargo test --no-fail-fast -p superfield-platform' | grep -v 'cargo test --no-fail-fast -p ccsd-core' |
  grep -v 'forgectl run-ci' | grep -q .; then
  fail "fail-fast: a test run in the ci and ctl modes still passes --no-fail-fast unconditionally"
fi
echo "ok: fail-fast"

# Defeat: the cheap tests step moved after clippy.
awk '
  /^if \[ "\$mode" = "ci" \] \|\| \[ "\$mode" = "ctl" \]; then$/ && !held { buf = $0; held = 1; next }
  held == 1 { buf = buf "\n" $0; if ($0 == "fi") { held = 2 } ; next }
  { print }
  /^ +cargo clippy / && held == 2 { print "  step \"cheap tests\""; held = 3 }
' "$ROOT/scripts/ci-gates.sh" >"$TMP/defeated.sh"
if check_order "$TMP/defeated.sh" 2>/dev/null; then
  fail "defeat: the order check passed with the cheap tests step after clippy"
fi
echo "ok: defeat"
echo "ci-gates-order-selftest: OK"
