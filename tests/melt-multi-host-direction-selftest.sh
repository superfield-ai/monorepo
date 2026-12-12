#!/usr/bin/env bash
# tests/melt-multi-host-direction-selftest.sh — executed test for
# scripts/check-melt-multi-host-direction.sh (feature melt-deploy-multi-host-direction).
#
# Copies the three docs into a temp tree for each case and runs the check on it:
#   positive — the live copy passes;
#   defeat   — one at a time on fresh copies: the decisions.md entry removed, a
#              labelled line removed, the date deleted from the Limits bullet,
#              'need more than this' put back, the ENV-C-021 note reworded, and
#              ENV-C-021 made non-pending. Each must exit non-zero naming the file.
# Wiring: the document conformance step of scripts/ci-gates.sh must hold the check
# and this selftest, matched by fixed string (grep -F). Defeat: a copy of
# ci-gates.sh with either line removed must fail the match.
#
# No git: the temp tree is a plain copy. Wired into scripts/ci-gates.sh.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SCRIPT="scripts/check-melt-multi-host-direction.sh"
GATES="scripts/ci-gates.sh"
CHECK_LINE='bash scripts/check-melt-multi-host-direction.sh'
SELFTEST_LINE='bash tests/melt-multi-host-direction-selftest.sh'
DOCS=(melt/docs/decisions.md melt/docs/design/deploy.md melt/docs/blueprint/conformance.yaml)

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

failures=0
pass() { printf 'ok   %s\n' "$1"; }
bad() {
  printf 'FAIL %s\n' "$1" >&2
  failures=$((failures + 1))
}

fresh_tree() {
  local tree="$1" f
  rm -rf "$tree"
  for f in "${DOCS[@]}"; do
    mkdir -p "$tree/$(dirname "$f")"
    cp "$ROOT/$f" "$tree/$f"
  done
}

# expect_fail <name> <file the message must name> — runs the check on $TMP/t.
expect_fail() {
  local name="$1" file="$2" out
  if out=$(bash "$ROOT/$SCRIPT" "$TMP/t" 2>&1); then
    bad "$name: check passed on a broken copy"
  elif ! printf '%s\n' "$out" | grep -qF "$file"; then
    bad "$name: failure did not name $file: $out"
  else
    pass "$name"
  fi
}

# positive
fresh_tree "$TMP/t"
if out=$(bash "$ROOT/$SCRIPT" "$TMP/t" 2>&1); then pass "good copy passes"; else bad "good copy fails: $out"; fi

# defeat: decisions.md entry removed
fresh_tree "$TMP/t"
sed -i '/^## 2026-11-04: Melt stays single-host; separate-host frontends are the direction$/d' "$TMP/t/melt/docs/decisions.md"
expect_fail "decisions.md entry removed" "melt/docs/decisions.md"

# defeat: the Owner decision line removed from the entry
fresh_tree "$TMP/t"
awk '/^## 2026-11-04: Melt stays single-host/ { e = 1 } e && /^## / && !/single-host/ { e = 0 }
  e && /^Owner decision:/ { next } { print }' "$ROOT/melt/docs/decisions.md" >"$TMP/t/melt/docs/decisions.md"
expect_fail "Owner decision line removed" "melt/docs/decisions.md"

# defeat: date deleted from the Limits bullet
fresh_tree "$TMP/t"
awk '/^## Limits$/ { l = 1 } l && /^## / && !/Limits/ { l = 0 }
  l && /single host/ { gsub(/2026-11-04/, "") } { print }' "$ROOT/melt/docs/design/deploy.md" >"$TMP/t/melt/docs/design/deploy.md"
expect_fail "Limits bullet without the date" "melt/docs/design/deploy.md"

# defeat: the old wording put back in Limits
fresh_tree "$TMP/t"
awk '/^## Limits$/ { print; print ""; print "- One host. Two frontend instances on separate hosts (ENV-C-021) need more than this."; next } { print }' \
  "$ROOT/melt/docs/design/deploy.md" >"$TMP/t/melt/docs/design/deploy.md"
expect_fail "Limits says need more than this" "melt/docs/design/deploy.md"

# defeat: ENV-C-021 note reworded without the required text
fresh_tree "$TMP/t"
sed -i '/id: ENV-C-021,/s/stays pending by decision 2026-11-04/is pending for now/' "$TMP/t/melt/docs/blueprint/conformance.yaml"
expect_fail "ENV-C-021 note reworded" "melt/docs/blueprint/conformance.yaml"

# defeat: ENV-C-021 no longer pending
fresh_tree "$TMP/t"
sed -i '/id: ENV-C-021,/s/status: pending,/status: framework,/' "$TMP/t/melt/docs/blueprint/conformance.yaml"
expect_fail "ENV-C-021 not pending" "melt/docs/blueprint/conformance.yaml"

# wiring: both command strings sit in the document conformance step of ci-gates.sh.
conformance_step() {
  # A step a proof may reuse is written `if step "<name>" check; then` (gate-steps-reuse-proofs-for-identical-trees).
  awk '/^(if )?step "document conformance"( .*; then)?$/ { s = 1; next } s && /^(if )?step "/ { s = 0 } s' "$1"
}
wired() {
  local text
  text=$(conformance_step "$1")
  printf '%s\n' "$text" | grep -qF "$CHECK_LINE" && printf '%s\n' "$text" | grep -qF "$SELFTEST_LINE"
}
if wired "$ROOT/$GATES"; then pass "ci-gates.sh document conformance step runs the check and selftest"; else bad "ci-gates.sh document conformance step lacks '$CHECK_LINE' or '$SELFTEST_LINE'"; fi

grep -vF "$CHECK_LINE" "$ROOT/$GATES" >"$TMP/gates-no-check.sh"
if wired "$TMP/gates-no-check.sh"; then bad "wiring match passed with the check line removed"; else pass "wiring defeat: check line removed fails"; fi
grep -vF "$SELFTEST_LINE" "$ROOT/$GATES" >"$TMP/gates-no-selftest.sh"
if wired "$TMP/gates-no-selftest.sh"; then bad "wiring match passed with the selftest line removed"; else pass "wiring defeat: selftest line removed fails"; fi

if [ "$failures" -ne 0 ]; then
  echo "melt-multi-host-direction-selftest: $failures failure(s)" >&2
  exit 1
fi
echo "melt-multi-host-direction-selftest: ok"
