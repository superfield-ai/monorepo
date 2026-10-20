#!/usr/bin/env bash
# check-fastenv-design.sh — assert the fastenv redesign keeps its review rules
# (feature fastenv-redesign-architecture).
#
#   1. Every claim row (H-n, G-n, I-n, M-n) in redesign-architecture.md ends in
#      a cell tagged "verified" or "inferred".
#   2. The owner decision OD-5 is recorded, dated, and decided as option (c) in
#      prd.md section 0 and in architecture.md, and no "open" wording is left.
#   3. The design names the refusal on a host without the grant, the refusal
#      for a job that selects another backend, and what happens when the node
#      registry is off.
#
# Run from the repository root, or pass a tree root as $1 (the selftest does).
# Exits 0 when every check passes, 1 otherwise.

set -uo pipefail

ROOT="${1:-$(cd "$(dirname "$0")/.." && pwd)}"
DOCS="$ROOT/crates/fastenv/docs"
DESIGN="$DOCS/redesign-architecture.md"
PRD="$DOCS/prd.md"
ARCH="$DOCS/architecture.md"

fail=0
pass() { printf 'PASS  %s\n' "$1"; }
note_fail() {
  printf 'FAIL  %s\n' "$1"
  fail=1
}

for f in "$DESIGN" "$PRD" "$ARCH"; do
  if [ ! -f "$f" ]; then
    note_fail "missing $f"
    exit 1
  fi
done

# 1. Claim tags. A claim row starts with "| <ID> |". Its last cell is the tag.
rows=$(grep -cE '^\| (H|G|I|M)-[0-9]+ +\|' "$DESIGN")
untagged=$(grep -E '^\| (H|G|I|M)-[0-9]+ +\|' "$DESIGN" |
  awk -F'|' '{ tag = $(NF-1); sub(/^ +/, "", tag); if (tag !~ /^(verified|inferred)/) print $2 }')
if [ "$rows" -lt 1 ]; then
  note_fail "no claim rows found in $DESIGN"
elif [ -n "$untagged" ]; then
  note_fail "claim rows without a verified or inferred tag: $(echo $untagged)"
else
  pass "all $rows claim rows are tagged verified or inferred"
fi

# assert_match <desc> <regex> <file>
assert_match() {
  if grep -qE "$2" "$3"; then pass "$1"; else note_fail "$1 (expected /$2/ in $3)"; fi
}
# assert_absent <desc> <regex> <file>
assert_absent() {
  if grep -qE "$2" "$3"; then note_fail "$1 (did not expect /$2/ in $3)"; else pass "$1"; fi
}

# 2. The owner decision.
assert_match "prd.md records OD-5 with its date" \
  'Decided: isolation strength \(OD-5\), 19 October 2026' "$PRD"
assert_match "prd.md records option (c) in the owner's wording" \
  'an admin grant given once by an operator per' "$PRD"
assert_match "prd.md records that option (a) was rejected" \
  'rejected option \(a\)' "$PRD"
assert_absent "prd.md no longer calls the decision open" \
  'Open decision: isolation strength' "$PRD"
assert_match "architecture.md marks OD-5 decided as option (c)" \
  'Decided 19 October 2026, option \(c\)' "$ARCH"
assert_absent "architecture.md no longer calls OD-5 open" \
  'How strong is the rootless isolation\? This is open' "$ARCH"

# 3. The behaviours the design must state.
assert_match "design names the refusal on a host without the grant" \
  'fastenv: refused: the fastenv host grant is missing' "$DESIGN"
assert_match "design says there is no weaker mode" \
  'does not run jobs in a weaker mode' "$DESIGN"
assert_match "design names the refusal when a job selects another backend" \
  "fastenv: refused: this job selects backend 'docker'" "$DESIGN"
assert_match "design names the refusal when the registry is off" \
  'no node registry is configured' "$DESIGN"
assert_match "design states the relation to melt's unprivileged tier" \
  'melt-runtime-unprivileged: not a shared primitive' "$DESIGN"
assert_match "design states the relation to flowd's sandbox" \
  "flowd's sandbox: not a shared primitive" "$DESIGN"

exit "$fail"
