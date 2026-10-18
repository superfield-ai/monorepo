#!/usr/bin/env bash
# tests/ccsd-design-findings-selftest.sh — executed end-to-end test for the
# acceptance criterion of feature ccsd-design-high-findings:
#   "Each high finding is closed in the design or recorded as a written
#    owner-approved exception."
#
# Copies the CCSD doc set and the check script into a temp tree, then proves:
#   positive  — the live tree passes;
#   authority — an exception row with an approver and date passes, and the same
#               row without an approver fails loudly as unauthorized;
#   failure   — a missing row, a dropped owning-document reference, a dangling
#               owning link, an unknown status, and a new High finding with no
#               row each fail and name the finding in the output.
#
# Wired into scripts/ci-gates.sh and .github/workflows/doc-conformance.yml.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SCRIPT="scripts/check-ccsd-design-findings.sh"
REVIEW="ccsd/docs/code-reviews/2026-09-28-adversarial-design-review.md"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Build a fresh temp tree from the live docs for each case. The temp tree is not
# a git repo, so the check resolves its root from $(dirname "$0")/.. and reads
# the mutated copy, never the live tree.
fresh_tree() {
  local tree="$1"
  rm -rf "$tree"
  mkdir -p "$tree/scripts" "$tree/ccsd"
  cp -a "$ROOT/ccsd/docs" "$tree/ccsd/docs"
  cp -a "$ROOT/ccsd/README.md" "$tree/ccsd/README.md"
  cp -a "$ROOT/$SCRIPT" "$tree/$SCRIPT"
}

# run_case <name> <expected: pass|fail> <python mutation> [required output regex...]
run_case() {
  local name="$1" expected="$2" mutation="$3"
  shift 3
  local tree="$TMP/$name"
  fresh_tree "$tree"
  if [ -n "$mutation" ]; then
    python3 - "$tree" <<PY
import re, sys, os
tree = sys.argv[1]
review = os.path.join(tree, "$REVIEW")
def rw(path, fn):
    s = open(path, encoding="utf-8").read()
    t = fn(s)
    assert t != s, "mutation for '$name' changed nothing"
    open(path, "w", encoding="utf-8").write(t)
$mutation
PY
  fi
  set +e
  # TMPDIR may sit inside the checkout (forgectl uses .forge-tmp). The ceiling stops git
  # from finding the real checkout above the temp tree, so the script checks the copy.
  (cd "$tree" && GIT_CEILING_DIRECTORIES="$TMP" bash "$SCRIPT") >"$TMP/$name.out" 2>&1
  local status=$?
  set -e
  if [ "$expected" = pass ] && [ "$status" -ne 0 ]; then
    echo "ERROR: case '$name' expected pass but failed:" >&2
    cat "$TMP/$name.out" >&2
    exit 1
  fi
  if [ "$expected" = fail ] && [ "$status" -eq 0 ]; then
    echo "ERROR: case '$name' expected fail but passed:" >&2
    cat "$TMP/$name.out" >&2
    exit 1
  fi
  for pattern in "$@"; do
    if ! grep -E "$pattern" "$TMP/$name.out" >/dev/null; then
      echo "ERROR: case '$name' output does not match /$pattern/:" >&2
      cat "$TMP/$name.out" >&2
      exit 1
    fi
  done
  echo "ok    $name ($expected)"
}

# Zero-assertions guard: the live review must define the High findings the
# feature is scoped to, so the cases below mutate real rows.
for fid in AR-01 AR-02 AR-03 AR-04 AR-05 AR-06; do
  grep -E "^### $fid — High:" "$REVIEW" >/dev/null
done

# Positive path: the live tree passes and names every High finding as closed.
run_case live pass "" \
  'PASS  AR-01 status' 'PASS  AR-02 status' 'PASS  AR-03 status' \
  'PASS  AR-04 status' 'PASS  AR-05 status' 'PASS  AR-06 status' \
  'check passed'

# Authority path, positive: a written owner-approved exception is accepted.
run_case exception-approved pass \
  'rw(review, lambda s: s.replace("| AR-02 | Closed in design |", "| AR-02 | Exception approved by Lucas Geiger on 2026-10-02 |"))' \
  'PASS  AR-02 is an owner-approved exception \(approved by Lucas Geiger on 2026-10-02\)' 'check passed'

# Authority path, negative: the same exception without an approver is refused.
run_case exception-unapproved fail \
  'rw(review, lambda s: s.replace("| AR-02 | Closed in design |", "| AR-02 | Exception |"))' \
  'FAIL  AR-02 claims an exception without' 'unauthorized exception' 'check FAILED'

# Authority path, negative: an approver with no date is refused.
run_case exception-undated fail \
  'rw(review, lambda s: s.replace("| AR-02 | Closed in design |", "| AR-02 | Exception approved by Lucas Geiger |"))' \
  'FAIL  AR-02 claims an exception without'

# Failure path: a High finding loses its disposition row.
run_case missing-row fail \
  'rw(review, lambda s: re.sub(r"^\| AR-03 \|[^\n]*\n", "", s, flags=re.M))' \
  'FAIL  AR-03 \(High\) has no disposition row'

# Failure path: an owning document stops recording the closure.
run_case dropped-backref fail \
  'rw(os.path.join(tree, "ccsd/docs/adr/0010-denial-durability-and-fencing.md"), lambda s: s.replace("AR-05", "AR-xx"))' \
  'FAIL  AR-05 is not referenced by owning document ../adr/0010-denial-durability-and-fencing.md'

# Failure path: an owning-document link dangles.
run_case dangling-link fail \
  'rw(review, lambda s: s.replace("[ADR 0011](../adr/0011-audit-receipts.md)", "[ADR 0011](../adr/0011-missing.md)", 1))' \
  'FAIL  AR-07 owning document does not exist: ../adr/0011-missing.md'

# Failure path: a status outside the contract.
run_case unknown-status fail \
  'rw(review, lambda s: s.replace("| AR-04 | Closed in design |", "| AR-04 | Deferred |"))' \
  "FAIL  AR-04 has an unknown status 'Deferred'"

# Failure path: a new High finding appears with no row.
run_case new-high-finding fail \
  'rw(review, lambda s: s.replace("### AR-07 — Medium:", "### AR-99 — High: synthetic regression\n\n**Evidence:** none.\n\n### AR-07 — Medium:", 1))' \
  'FAIL  AR-99 \(High\) has no disposition row'

# Failure path: a row for a finding the review never defined.
run_case phantom-row fail \
  'rw(review, lambda s: s.replace("| AR-07 | Closed in design |", "| AR-42 | Closed in design |"))' \
  'FAIL  AR-42 has a disposition row but the review defines no such finding'

# Failure path: the disposition section is removed entirely.
run_case no-disposition fail \
  'rw(review, lambda s: s.split("## Current disposition")[0])' \
  "FAIL  review has no '## Current disposition' section"

echo
echo "ccsd-design-findings selftest passed."
