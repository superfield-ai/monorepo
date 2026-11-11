#!/usr/bin/env bash
# check-runtime-contract.sh — assert the FastEnv and Melt canonical documents
# publish one reconciled runtime contract (feature fastenv-general-runtime-design).
#
#   1. The contract section exists in the FastEnv seam document, with its
#      service identities, operation states, profile schema and boundaries, and
#      the seam says exactly which version 1 operations are served, which are
#      not, and that the served ones have no grant-tier proof yet.
#   2. No canonical document claims a native root core or a root fallback, and
#      the rootless claims RL-1 to RL-9 stay in the PRD.
#   3. No canonical document keeps the withdrawn no-link wording for Melt.
#   4. The decided owner decisions (native recursive containment, collector
#      egress, job tokens, trusted tier, ctl agent migration) stay decided.
#   5. The CCSD key operations the documents list are the ones the protocol
#      code defines.
#
# Run from the repository root, or pass a tree root as $1 (the selftest does).
# Exits 0 when every check passes, 1 otherwise.

set -uo pipefail

ROOT="${1:-$(cd "$(dirname "$0")/.." && pwd)}"
SEAM="$ROOT/crates/fastenv/docs/service-seam.md"
PRD="$ROOT/crates/fastenv/docs/prd.md"
DECISIONS="$ROOT/melt/docs/decisions.md"
MELT_RT="$ROOT/melt/docs/design/runtime.md"
MELT_DEPLOY="$ROOT/melt/docs/design/deploy.md"
CCSD_PLAN="$ROOT/ccsd/docs/plan.md"
CCSD_LIB="$ROOT/ccsd/crates/protocol/src/lib.rs"
ARCH="$ROOT/docs/technical/runtime-architecture"

fail=0
pass() { printf 'PASS  %s\n' "$1"; }
note_fail() {
  printf 'FAIL  %s\n' "$1"
  fail=1
}
assert_match() {
  if grep -qE "$2" "$3"; then pass "$1"; else note_fail "$1 (expected /$2/ in $3)"; fi
}
assert_absent() {
  if grep -qE "$2" "$3"; then note_fail "$1 (did not expect /$2/ in $3)"; else pass "$1"; fi
}
# A phrase the prose must carry, whatever line prettier wrapped it onto.
assert_phrase() {
  if tr '\n' ' ' <"$3" | tr -s ' ' | grep -qF "$2"; then
    pass "$1"
  else
    note_fail "$1 (expected the phrase \"$2\" in $3)"
  fi
}

for f in "$SEAM" "$PRD" "$DECISIONS" "$MELT_RT" "$MELT_DEPLOY" "$CCSD_PLAN" "$CCSD_LIB"; do
  if [ ! -f "$f" ]; then
    note_fail "missing $f"
    exit 1
  fi
done

# 1. The published contract.
assert_match "seam publishes the version 1 contract" '^## Runtime contract, version 1' "$SEAM"
# A bounded subset of version 1 is served since `fastenv-wire-lifecycle-server`
# (service-seam.md, "The version 1 lifecycle server, as implemented"). The seam
# must name that subset, say the rest is still unserved, keep its own
# not-claimed list, and keep saying the grant-tier proof is outstanding.
assert_phrase "seam names the version 1 operations it serves" 'implements `capabilities`, `create`, `prepare`, `activate`, `status`, `operation`, `stop` and `remove` as a server' "$SEAM"
assert_phrase "seam says the rest of the contract is still unserved" 'Everything else in the contract is still designed and not served.' "$SEAM"
assert_match "seam has the section: The version 1 lifecycle server, as implemented" '^### The version 1 lifecycle server, as implemented' "$SEAM"
assert_phrase "seam keeps the server's not-claimed list" 'Not implemented by this feature, and not claimed:' "$SEAM"
assert_phrase "seam serves only credentials.mode none" 'is `none` only' "$SEAM"
assert_phrase "seam says the server has no grant-tier proof" 'grant_host_the_v1_lifecycle_server_runs_a_real_service` has not run' "$SEAM"
for h in "Service identities" "Operation states" "Profile schema" "Responsibility boundaries" "Owner decision state" "CCSD baseline"; do
  assert_match "seam has the section: $h" "^### $h" "$SEAM"
done
assert_match "seam names the lifecycle states" 'created -> preparing -> prepared -> activating -> running -> stopping -> exited -> removed' "$SEAM"
assert_match "seam names the four operation outcomes" '`pending`, `succeeded`, `failed` or' "$SEAM"
for p in native-worker native-agent-proxy native-service local-app ci-isolated; do
  assert_match "seam names the profile $p" "\`$p\`" "$SEAM"
done
assert_match "melt runtime.md has the provider contract" '^## Provider contract' "$MELT_RT"
assert_match "melt deploy.md has provider and profile selection" '^## Provider and profile selection' "$MELT_DEPLOY"

# 2. Rootless scope.
assert_match "seam states no native root tier and no root fallback" 'no native root tier and no native root fallback' "$SEAM"
assert_match "melt runtime.md states no native root tier" 'native core has no root tier and no root fallback' "$MELT_RT"
assert_absent "no architecture table admits a native root tier" '^\| Native `root`' "$ARCH/03-architecture.md"
assert_absent "seam does not allow a root core fallback" '(native|core)[^.|]*root (core|fallback)[^.|]*(is allowed|is supported|by default)' "$SEAM"
for n in 1 2 3 4 5 6 7 8 9; do
  assert_match "prd.md keeps RL-$n" "\*\*RL-$n\*\*" "$PRD"
done

# 3. Withdrawn no-link wording.
assert_absent "seam no longer says Melt links no fastenv crate" 'Platform and Melt call fastenv through this seam\. They link no fastenv crate' "$SEAM"
assert_absent "decisions.md no longer says the provider has no crate link" 'with no crate link' "$DECISIONS"
assert_match "decisions.md says melt-runtime links the fastenv library" "links fastenv's library crate, and the library's .Native. backend" "$DECISIONS"
assert_match "melt runtime.md records the supersession" 'supersedes that outcome' "$MELT_RT"

# 4. Owner decision state.
assert_match "seam records native nesting as confirmed" 'Sibling placement versus native nesting .*\*\*Resolved\.\*\*' "$SEAM"
assert_match "seam records the ctl agent migration as decided" 'ctl agent runtime migration +\| Decided 25 October 2026: allowed only after CI parity' "$SEAM"
assert_match "prd.md confirms native recursive containment" 'recursive containment confirmed' "$PRD"
assert_match "decisions.md records native nesting confirmed" 'native nesting requires recursive containment' "$DECISIONS"
assert_match "seam records collector egress as decided" 'Collector egress +\| Decided 25 October 2026' "$SEAM"
assert_match "seam records the job token as decided" 'Socket grant form +\| Decided 25 October 2026' "$SEAM"
assert_match "seam records the trusted tier as rejected" '`trusted` tier +\| Decided 25 October 2026: rejected' "$SEAM"
assert_absent "seam does not accept the trusted tier" '`tier`.*`grant`, `trusted`' "$SEAM"

# 5. CCSD key operations against the protocol code.
# SCOUT(ccsd-key-store-quota-delete-and-durability) EDIT: add KeyDelete to this op loop (protocol code, seam and ccsd
# plan must list it) and to the allow-list regex in the `extra=` line below (^(KeyCreate|KeyInspect|KeySign|KeyInfo|KeyDelete)$).
for op in Ping KeyCreate KeyInspect KeySign; do
  assert_match "protocol code defines $op" "^    $op" "$CCSD_LIB"
  assert_match "seam lists $op" "\`$op\`" "$SEAM"
  assert_match "ccsd plan lists $op" "\`$op\`" "$CCSD_PLAN"
done
extra=$(grep -oE '^    Key[A-Za-z]+' "$CCSD_LIB" | tr -d ' ' | sort -u | grep -vE '^(KeyCreate|KeyInspect|KeySign|KeyInfo)$' || true)
if [ -n "$extra" ]; then
  note_fail "protocol defines operations the documents do not list: $(echo $extra)"
else
  pass "documents list every Key operation the protocol defines"
fi

exit "$fail"
