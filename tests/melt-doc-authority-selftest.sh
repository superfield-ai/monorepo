#!/usr/bin/env bash
# tests/melt-doc-authority-selftest.sh — executed end-to-end test for
# scripts/check-melt-doc-authority.sh (feature melt-doc-authority).
#
# Copies Melt's README, docs, and the check into a temp tree for each case, then
# proves:
#   positive — the live tree passes, and mentions that say a vendor is dropped,
#              replaced, or used only as an import format still pass;
#   direction — the engineering plan claiming to change plan.md, a "decisions
#              forced" heading, a decision with no decisions.md entry, a
#              decision that does not cite decisions.md, a removed owner
#              entry, a pending claim with no entry, and a dangling decisions.md date each fail;
#   vendor   — a dropped vendor named as a target, as an adopted dependency,
#              or as a deps.md row each fail, and a vendor added to the plan.md
#              table is caught (the list is read, not hard-coded);
#   authority — a removed authority statement, and plan.md saying the
#              engineering plan changes it, each fail.
#
# No git: the temp tree is a plain copy, so this runs in a container without a
# usable git directory. Wired into scripts/ci-gates.sh and
# .github/workflows/doc-conformance.yml.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SCRIPT="scripts/check-melt-doc-authority.sh"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fresh_tree() {
  local tree="$1"
  rm -rf "$tree"
  mkdir -p "$tree/scripts" "$tree/melt"
  cp -a "$ROOT/melt/docs" "$tree/melt/docs"
  cp -a "$ROOT/melt/README.md" "$tree/melt/README.md"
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
docs = os.path.join(tree, "melt", "docs")
plan = os.path.join(docs, "plan.md")
eplan = os.path.join(docs, "engineering-plan.md")
decisions = os.path.join(docs, "decisions.md")
deps = os.path.join(docs, "deps.md")
arch = os.path.join(docs, "architecture.md")
readme = os.path.join(tree, "melt", "README.md")
def rw(path, fn):
    s = open(path, encoding="utf-8").read()
    t = fn(s)
    assert t != s, "mutation for '$name' changed nothing"
    open(path, "w", encoding="utf-8").write(t)
SEC2 = "## 2. Where the blueprint meets Melt's direction\n"
$mutation
PY
  fi
  set +e
  (cd "$tree" && bash "$SCRIPT") >"$TMP/$name.out" 2>&1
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

# Zero-assertions guard: the anchors the mutations rely on exist in the live tree.
grep -F "## 2. Where the blueprint meets Melt's direction" melt/docs/engineering-plan.md >/dev/null
grep -F "## What melt replaces" melt/docs/plan.md >/dev/null
grep -F "## 2026-10-09: PostgreSQL is a named exception" melt/docs/decisions.md >/dev/null
grep -F "## 2026-10-09: Melt buys well-known utilities" melt/docs/decisions.md >/dev/null

# --- positive ---------------------------------------------------------------

run_case live pass "" \
  'PASS  plan.md drops [0-9]+ vendors: Docker, Kubernetes' \
  'PASS  engineering-plan.md:[0-9]+ direction claim backed by decisions.md 2026-10-09' \
  'PASS  no dropped vendor named as a target or adopted dependency' \
  'check passed'

run_case dropped-mentions-pass pass \
  'rw(arch, lambda s: s + "\nRedis is dropped. melt-queue replaces it. No crate depends on Redis.\n\nmelt-cred imports HashiCorp Vault export formats only. Melt does not target Kubernetes. Nothing links Datadog, which melt replaces.\n")' \
  'check passed'

# --- direction claims in engineering-plan.md --------------------------------

run_case plan-changes-plan-md fail \
  'rw(eplan, lambda s: s.replace(SEC2, SEC2 + "\nThese change what `docs/plan.md` said before this plan existed.\n", 1))' \
  "FAIL  engineering-plan.md:[0-9]+ claims a direction change without citing decisions.md: 'These change what"

run_case forced-decisions-heading fail \
  'rw(eplan, lambda s: s.replace(SEC2, "## 2. Decisions forced by the blueprint\n", 1))' \
  "FAIL  engineering-plan.md:[0-9]+ claims a direction change without citing decisions.md: 'Decisions forced by the blueprint'"

run_case decided-no-entry fail \
  'rw(eplan, lambda s: s.replace(SEC2, SEC2 + "\n**melt-queue keeps the on-disk log.** The owner decided this on 3 March 2026 (`docs/decisions.md`).\n", 1))' \
  'FAIL  engineering-plan.md:[0-9]+ claims a direction change with no matching owner entry in decisions.md \(dates cited: 2026-03-03\)'

run_case decided-no-cite fail \
  'rw(eplan, lambda s: s.replace(SEC2, SEC2 + "\n- anomaly is its own crate, decided 2 October 2026.\n", 1))' \
  "FAIL  engineering-plan.md:[0-9]+ claims a direction change without citing decisions.md: '- anomaly is its own crate, decided 2 October 2026.'"

run_case decided-wrong-topic fail \
  'rw(eplan, lambda s: s.replace(SEC2, SEC2 + "\n**Melt adds a GraphQL edge.** The owner decided this on 9 October 2026 (`docs/decisions.md`).\n", 1))' \
  'FAIL  engineering-plan.md:[0-9]+ claims a direction change with no matching owner entry in decisions.md \(dates cited: 2026-10-09\)'

run_case confirmed-entry-removed fail \
  'rw(decisions, lambda s: re.sub(r"^## 2026-10-09: PostgreSQL is a named exception\n.*?(?=^## |\Z)", "", s, count=1, flags=re.M | re.S))' \
  "FAIL  engineering-plan.md:[0-9]+ claims a direction change with no matching owner entry in decisions.md \(dates cited: 2026-10-09\): 'The owner decided this on 9 October 2026"

run_case pending-claim-no-entry fail \
  'rw(eplan, lambda s: s.replace(SEC2, SEC2 + "\n**melt-search is the full-text index.** Owner confirmation pending (`docs/decisions.md`, 2026-09-29).\n", 1))' \
  "FAIL  engineering-plan.md:[0-9]+ claims a direction change with no matching owner entry in decisions.md \(dates cited: 2026-09-29\): 'Owner confirmation pending"

run_case owner-entry-removed fail \
  'rw(decisions, lambda s: re.sub(r"^## 2026-10-09: Melt buys well-known utilities\n.*?(?=^## |\Z)", "", s, count=1, flags=re.M | re.S))' \
  "FAIL  engineering-plan.md:[0-9]+ claims a direction change with no matching owner entry in decisions.md \(dates cited: 2026-10-09\): 'The owner decided this on 9 October 2026"

run_case dangling-decisions-date fail \
  'rw(eplan, lambda s: s.replace(SEC2, SEC2 + "\nSee `docs/decisions.md`, 2026-01-15, for the reasoning.\n", 1))' \
  'FAIL  engineering-plan.md:[0-9]+ cites decisions.md with dates that have no entry: 2026-01-15'

run_case waiting-deviation-passes pass \
  'rw(eplan, lambda s: s.replace(SEC2, SEC2 + "\n**Deviation: the queue sweep interval.** The blueprint asks for one minute. Which interval holds waits for an owner decision.\n", 1))' \
  'check passed'

# --- dropped vendors --------------------------------------------------------

run_case kubernetes-target fail \
  'rw(eplan, lambda s: s.replace(SEC2, SEC2 + "\n**Kubernetes is a deployment target, not a dependency.** melt emits those manifests from `melt-cli deploy`.\n", 1))' \
  "FAIL  melt/docs/engineering-plan.md:[0-9]+ names dropped vendor 'Kubernetes' as a target"

run_case vendor-adopted-in-architecture fail \
  'rw(arch, lambda s: s + "\nmelt-telemetry adopts Datadog as its trace backend.\n")' \
  "FAIL  melt/docs/architecture.md:[0-9]+ names dropped vendor 'Datadog' as an adopted dependency"

run_case vendor-deps-row fail \
  'rw(deps, lambda s: s + "| `redis` | `melt-queue` | Queue backend. Mature and ubiquitous. |\n")' \
  "FAIL  melt/docs/deps.md:[0-9]+ lists dropped vendor 'Redis' as a dependency in deps.md"

run_case vendor-read-from-plan-table fail \
  'rw(plan, lambda s: s.replace("| HTTP server and client |", "| Search | Elasticsearch | none | none | `melt-search` |\n| HTTP server and client |", 1)); rw(arch, lambda s: s + "\n`melt-search` depends on Elasticsearch.\n")' \
  'PASS  plan.md drops [0-9]+ vendors: .*Elasticsearch' \
  "FAIL  melt/docs/architecture.md:[0-9]+ names dropped vendor 'Elasticsearch' as an adopted dependency"

run_case vendor-column-missing fail \
  'rw(plan, lambda s: s.replace("| Concern | Vendor dropped |", "| Concern | Vendor |", 1))' \
  "FAIL  plan.md 'What melt replaces' table has no 'Vendor dropped' column"

# --- authority statements ---------------------------------------------------

run_case eplan-authority-removed fail \
  'rw(eplan, lambda s: s.replace("It never changes Melt'"'"'s direction. ", "", 1))' \
  'FAIL  engineering-plan.md top says it never changes direction'

run_case decisions-authority-removed fail \
  'rw(decisions, lambda s: s.replace("This is the only place Melt'"'"'s direction changes. ", "", 1))' \
  'FAIL  decisions.md says it is the only place direction changes'

run_case plan-defers-to-eplan fail \
  'rw(plan, lambda s: s.replace("which maps Blueprint rules to this plan'"'"'s work.", "which changes three things below.", 1))' \
  'FAIL  melt/docs/plan.md says the engineering plan changes it'

echo
echo "melt-doc-authority selftest passed."
