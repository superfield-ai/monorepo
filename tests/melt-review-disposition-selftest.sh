#!/usr/bin/env bash
# tests/melt-review-disposition-selftest.sh — executed defeat run for
# feature melt-requirements-review-disposition:
#   "Compare the three historical reviews, current source and conformance ledger
#    with the live plan and named tests; validate every new repair feature and
#    document each disposition rationale.
#    Defeat run: Remove the owner/evidence for a known surviving finding or mark a
#    fixture-only path implemented and show the coverage audit identifies the unowned claim."
#
# Copies the docs and check script into a temp tree under $HOME/tmp, then proves:
#   positive               — the live tree passes;
#   defeat-remove-owner    — removing owner/evidence for a surviving finding fails and names unowned claim;
#   defeat-missing-finding — dropping a finding row fails and names the missing finding;
#   defeat-invalid-status  — setting an unrecognized status fails loudly;
#   defeat-altered-pending — altering conformance pending count fails loudly;
#   defeat-imap-framework  — marking one IMAP rule `framework` again fails and names the rule.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SCRIPT="scripts/check-melt-review-disposition.sh"
REVIEW="melt/docs/code-review/2026-09-29-full-review.md"
DISPOSITION="melt/docs/code-review/2026-10-27-requirements-review-disposition.md"
CONFORMANCE="melt/docs/blueprint/conformance.yaml"

mkdir -p "$HOME/tmp"
TMP="$(mktemp -d "$HOME/tmp/melt-review-selftest-XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

fresh_tree() {
  local tree="$1"
  rm -rf "$tree"
  mkdir -p "$tree/scripts" "$tree/melt/docs/code-review" "$tree/melt/docs/blueprint"
  cp -a "$ROOT/$REVIEW" "$tree/$REVIEW"
  cp -a "$ROOT/$DISPOSITION" "$tree/$DISPOSITION"
  cp -a "$ROOT/$CONFORMANCE" "$tree/$CONFORMANCE"
  cp -a "$ROOT/$SCRIPT" "$tree/$SCRIPT"
  chmod +x "$tree/$SCRIPT"
}

run_case() {
  local name="$1" expected="$2" mutation="$3"
  shift 3
  local tree="$TMP/$name"
  fresh_tree "$tree"
  if [ -n "$mutation" ]; then
    python3 - "$tree" <<PY
import re, sys, os
tree = sys.argv[1]
disp = os.path.join(tree, "$DISPOSITION")
conf = os.path.join(tree, "$CONFORMANCE")
rev = os.path.join(tree, "$REVIEW")
$mutation
PY
  fi

  local log="$TMP/$name.log"
  local status=0
  (cd "$tree" && bash "$SCRIPT") >"$log" 2>&1 || status=$?

  if [ "$expected" = "pass" ] && [ "$status" -ne 0 ]; then
    echo "FAIL  $name expected pass, got status $status"
    cat "$log"
    exit 1
  elif [ "$expected" = "fail" ] && [ "$status" -eq 0 ]; then
    echo "FAIL  $name expected fail, got exit 0"
    cat "$log"
    exit 1
  fi

  for needle in "$@"; do
    if ! grep -qE "$needle" "$log"; then
      echo "FAIL  $name: output did not match expected regex /$needle/"
      cat "$log"
      exit 1
    fi
  done
  echo "ok    $name ($expected)"
}

# --- 1. Positive: live docs pass --------------------------------------------
run_case live pass ""

# --- 2. Defeat run: remove owner/evidence for a known surviving finding -----
run_case defeat-remove-owner fail '
body = open(disp, encoding="utf-8").read()
# Remove owner/evidence for auth-1 or cli-15
body = re.sub(r"(\|\s*`auth-1`\s*\|[^|]+\|[^|]+\|[^|]+\|\s*repaired\s*\|)[^|]+(\|)", r"\1 -\2", body)
open(disp, "w", encoding="utf-8").write(body)
' "finding auth-1 .* lacks explicit owner/evidence"

# --- 3. Defeat run: drop finding row ---------------------------------------
run_case defeat-missing-finding fail '
body = open(disp, encoding="utf-8").read()
lines = [l for l in body.splitlines() if not l.strip().startswith("| `cli-15`")]
open(disp, "w", encoding="utf-8").write("\n".join(lines))
' "finding cli-15 has no disposition row"

# --- 4. Defeat run: invalid status -----------------------------------------
run_case defeat-invalid-status fail '
body = open(disp, encoding="utf-8").read()
body = body.replace("| repaired |", "| fictional_status |", 1)
open(disp, "w", encoding="utf-8").write(body)
' "invalid status 'fictional_status'"

# --- 5. Defeat run: altered pending count ----------------------------------
run_case defeat-altered-pending fail '
body = open(conf, encoding="utf-8").read()
body = body.replace("status: pending", "status: framework", 1)
open(conf, "w", encoding="utf-8").write(body)
' "conformance ledger has 851 pending rules; expected 852"

# --- 6. Defeat run: an IMAP rule claimed again ------------------------------
run_case defeat-imap-framework fail '
body = open(conf, encoding="utf-8").read()
body, n = re.subn(r"(id: IMAP-C-001, kind: checklist, status: )n/a", r"\1framework", body)
assert n == 1
open(conf, "w", encoding="utf-8").write(body)
' "IMAP rule IMAP-C-001 claims melt implements it"

echo
echo "melt-review-disposition selftest passed."
exit 0
