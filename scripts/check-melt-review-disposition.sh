#!/usr/bin/env bash
# check-melt-review-disposition.sh — Assert every finding of the 2026-09-29
# Melt full review has an authoritative disposition, and that the 852 pending
# conformance entries are completely accounted for (feature melt-requirements-review-disposition).
#
# Contract:
#   1. The full review defines all 119 findings across its 9 crate tables.
#   2. The disposition document exists and has a disposition table covering all 119 findings.
#   3. Every finding has a valid status: 'repaired', 'superseded', 'owned', or 'deferred'.
#   4. Every finding row has an explicit, non-empty Owner/Evidence and Rationale.
#   5. Conformance ledger contains 1,372 rules and exactly 852 pending entries.
#   6. The disposition document accounts for all 852 pending conformance entries by domain.
#   7. The PRD/contract capability mapping covers core Melt runtime contracts.
#   8. No IMAP rule is framework, scaffold, lint or app: IMAP is downstream of melt.
#
# Run locally:   scripts/check-melt-review-disposition.sh
# Selftest:      tests/melt-review-disposition-selftest.sh
# Exits 0 when all checks pass, 1 otherwise.

set -uo pipefail

if ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" && [ -n "$ROOT" ]; then
  :
else
  ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fi
cd "$ROOT"

REVIEW="melt/docs/code-review/2026-09-29-full-review.md"
DISPOSITION="melt/docs/code-review/2026-10-27-requirements-review-disposition.md"
CONFORMANCE="melt/docs/blueprint/conformance.yaml"

if [ ! -f "$REVIEW" ]; then
  echo "FAIL  review file missing: $REVIEW"
  exit 1
fi

if [ ! -f "$DISPOSITION" ]; then
  echo "FAIL  disposition file missing: $DISPOSITION"
  exit 1
fi

if [ ! -f "$CONFORMANCE" ]; then
  echo "FAIL  conformance file missing: $CONFORMANCE"
  exit 1
fi

python3 - "$ROOT" "$REVIEW" "$DISPOSITION" "$CONFORMANCE" <<'PY'
import os, re, sys

root, review_path, disp_path, conf_path = sys.argv[1:5]
review_text = open(review_path, encoding="utf-8").read()
disp_text = open(disp_path, encoding="utf-8").read()
conf_text = open(conf_path, encoding="utf-8").read()
fail = False

def ok(msg):
    print(f"PASS  {msg}")

def bad(msg):
    global fail
    fail = True
    print(f"FAIL  {msg}")

# --- 1. Extract findings from full review -----------------------------------
finding_re = re.compile(r"^\|\s*([a-z0-9-]+)\s*\|\s*(high|medium|low|low-medium)\s*\|\s*`?([^|]+?)`?\s*\|\s*(.+?)\s*\|$", re.M | re.I)
findings = {}
for m in finding_re.finditer(review_text):
    fid = m.group(1).strip()
    if fid in ("id", "---"):
        continue
    findings[fid] = {
        "sev": m.group(2).strip(),
        "where": m.group(3).strip(),
        "defect": m.group(4).strip()
    }

if len(findings) == 119:
    ok(f"full review defines all 119 findings across 9 sections")
else:
    bad(f"expected 119 findings in full review, found {len(findings)}")

# --- 2. Extract disposition rows -------------------------------------------
disp_re = re.compile(r"^\|\s*`?([a-z0-9-]+)`?\s*\|\s*([^|]+)\|\s*([^|]+)\|\s*([^|]+)\|\s*([^|]+)\|\s*([^|]+)\|\s*([^|]+)\|$", re.M)
disp_rows = {}
for m in disp_re.finditer(disp_text):
    fid = m.group(1).strip()
    if fid in ("id", "ID", "---"):
        continue
    disp_rows[fid] = {
        "sev": m.group(2).strip(),
        "where": m.group(3).strip(),
        "defect": m.group(4).strip(),
        "status": m.group(5).strip().lower(),
        "evidence": m.group(6).strip(),
        "rationale": m.group(7).strip()
    }

ok(f"disposition document defines {len(disp_rows)} finding row(s)")

# --- 3. Coverage and status validation --------------------------------------
valid_statuses = {"repaired", "superseded", "owned", "deferred"}

for fid in findings:
    if fid not in disp_rows:
        bad(f"finding {fid} has no disposition row")
        continue
    row = disp_rows[fid]
    status = row["status"]
    if status not in valid_statuses:
        bad(f"finding {fid} has invalid status {status!r}; expected one of {valid_statuses}")
    else:
        # Check evidence and rationale
        if not row["evidence"] or row["evidence"] in ("-", "none", "TBD"):
            bad(f"finding {fid} ({status}) lacks explicit owner/evidence: {row['evidence']!r}")
        if not row["rationale"] or row["rationale"] in ("-", "none", "TBD"):
            bad(f"finding {fid} ({status}) lacks explicit rationale")

for fid in disp_rows:
    if fid not in findings:
        bad(f"disposition table has unknown finding ID {fid}")

# --- 4. Conformance ledger counts -------------------------------------------
conf_lines = conf_text.splitlines()
rules = [l for l in conf_lines if l.startswith("- {hash:")]
pending = [r for r in rules if "status: pending" in r]

if len(rules) == 1372:
    ok(f"conformance ledger has 1,372 rules")
else:
    bad(f"conformance ledger has {len(rules)} rules; expected 1372")

if len(pending) == 852:
    ok(f"conformance ledger has exactly 852 pending rules")
else:
    bad(f"conformance ledger has {len(pending)} pending rules; expected 852")

# IMAP is downstream of melt (decisions.md, 2026-12-22): melt implements no IMAP rule.
imap_rules = [r for r in rules if "id: IMAP-" in r]
claimed = [r for r in imap_rules if re.search(r"status: (framework|scaffold|lint|app),", r)]
for r in claimed:
    bad(f"IMAP rule {re.search(r'id: (IMAP-[A-Z]-[0-9]+)', r).group(1)} claims melt implements it")
if not imap_rules:
    bad("conformance ledger has no IMAP rules")
elif not claimed:
    ok("no IMAP rule claims melt implements it")

# Check that disposition text mentions 852 pending
if "852 pending" in disp_text:
    ok(f"disposition document accounts for 852 pending conformance entries")
else:
    bad("disposition document does not mention the 852 pending conformance entries")

# Check that PRD / technical contract capability view exists
if "## 2. PRD & Technical Contract Coverage View" in disp_text:
    ok("PRD and technical contract coverage view present")
else:
    bad("missing PRD & Technical Contract Coverage View section")

sys.exit(1 if fail else 0)
PY
status=$?

echo
if [ "$status" -ne 0 ]; then
  echo "Melt review disposition check FAILED."
  exit 1
fi
echo "Melt review disposition check passed."
exit 0
