#!/usr/bin/env bash
# check-ccsd-design-findings.sh — Assert every High finding of the CCSD
# adversarial design review is closed in the design or carries a written
# owner-approved exception (feature ccsd-design-high-findings).
#
# Contract (each assertion is a regression guard; any failure exits non-zero):
#   1. The review lists at least one "### AR-NN — High:" finding (zero-assertion guard).
#   2. The review has a "## Current disposition" table with one row per finding.
#   3. Every High finding has a row. A row for an ID the review does not define fails.
#   4. A row's status is exactly "Closed in design" or
#      "Exception approved by <owner> on YYYY-MM-DD". Anything else fails, and an
#      exception without an approver or date fails (the authority path).
#   5. Every owning-document link in a row resolves to an existing file.
#   6. For "Closed in design", every owning document mentions the finding ID, so
#      the closure is recorded where the design lives, not only in the table.
#
# This validates the documentation contract only. It is not evidence that any
# described mechanism works. Modeled on scripts/check-sharp-doc-framing.sh.
#
# Run locally:   scripts/check-ccsd-design-findings.sh
# Exits 0 when all checks pass, 1 otherwise.

set -uo pipefail

if ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" && [ -n "$ROOT" ]; then
  :
else
  ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fi
cd "$ROOT"

REVIEW="ccsd/docs/code-reviews/2026-09-28-adversarial-design-review.md"

if [ ! -f "$REVIEW" ]; then
  echo "FAIL  review file missing: $REVIEW"
  exit 1
fi

python3 - "$REVIEW" <<'PY'
import os, re, sys

review = sys.argv[1]
base = os.path.dirname(review)
text = open(review, encoding="utf-8").read()
fail = False

def ok(msg):
    print(f"PASS  {msg}")

def bad(msg):
    global fail
    fail = True
    print(f"FAIL  {msg}")

# --- 1. High findings -------------------------------------------------------
finding_re = re.compile(r"^### (AR-\d+) — (High|Medium|Low): ", re.M)
findings = {m.group(1): m.group(2) for m in finding_re.finditer(text)}
high = [fid for fid, sev in findings.items() if sev == "High"]
if high:
    ok(f"review defines {len(high)} High finding(s): {', '.join(high)}")
else:
    bad("review defines no High finding (zero-assertion guard)")

# --- 2. Disposition table ---------------------------------------------------
m = re.search(r"^## Current disposition[^\n]*\n(.*?)(?=^## |\Z)", text, re.M | re.S)
if not m:
    bad("review has no '## Current disposition' section")
    sys.exit(1)
section = m.group(1)
rows = {}
for line in section.splitlines():
    cells = [c.strip() for c in line.strip().strip("|").split("|")]
    if len(cells) >= 3 and re.fullmatch(r"AR-\d+", cells[0]):
        rows[cells[0]] = cells
if rows:
    ok(f"disposition table has {len(rows)} finding row(s)")
else:
    bad("disposition table has no finding rows")

# --- 3. Coverage ------------------------------------------------------------
for fid in high:
    if fid in rows:
        ok(f"{fid} (High) has a disposition row")
    else:
        bad(f"{fid} (High) has no disposition row")
for fid in rows:
    if fid not in findings:
        bad(f"{fid} has a disposition row but the review defines no such finding")

# --- 4–6. Row contract ------------------------------------------------------
closed_re = re.compile(r"\AClosed in design\Z")
exception_re = re.compile(r"\AException approved by (?P<owner>[^|]+?) on (?P<date>\d{4}-\d{2}-\d{2})\b")
link_re = re.compile(r"\[[^\]]*\]\(([^)\s]+)\)")

for fid, cells in rows.items():
    status, owners = cells[1], cells[2]
    if closed_re.match(status):
        ok(f"{fid} status is 'Closed in design'")
        need_backref = True
    elif exception_re.match(status):
        em = exception_re.match(status)
        ok(f"{fid} is an owner-approved exception (approved by {em.group('owner').strip()} on {em.group('date')})")
        need_backref = False
    elif status.startswith("Exception"):
        bad(f"{fid} claims an exception without 'approved by <owner> on YYYY-MM-DD' (unauthorized exception): {status!r}")
        continue
    else:
        bad(f"{fid} has an unknown status {status!r}; expected 'Closed in design' or an owner-approved exception")
        continue

    targets = [t.split("#", 1)[0] for t in link_re.findall(owners)]
    targets = [t for t in targets if t]
    if not targets:
        bad(f"{fid} names no owning document link")
        continue
    for t in targets:
        path = os.path.normpath(os.path.join(base, t))
        if not os.path.isfile(path):
            bad(f"{fid} owning document does not exist: {t} (resolved {path})")
            continue
        if need_backref:
            body = open(path, encoding="utf-8").read()
            if re.search(rf"\b{re.escape(fid)}\b", body):
                ok(f"{fid} is referenced by owning document {t}")
            else:
                bad(f"{fid} is not referenced by owning document {t}")

sys.exit(1 if fail else 0)
PY
status=$?

echo
if [ "$status" -ne 0 ]; then
  echo "CCSD design-findings check FAILED — a High finding of the adversarial"
  echo "design review is neither closed in the design nor an owner-approved exception."
  exit 1
fi
echo "CCSD design-findings check passed."
exit 0
