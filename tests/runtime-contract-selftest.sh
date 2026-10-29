#!/usr/bin/env bash
# tests/runtime-contract-selftest.sh — executed test for
# scripts/check-runtime-contract.sh (feature fastenv-general-runtime-design).
#
# Copies the checked documents into a temp tree for each case, then proves the
# live documents pass and each defeat fails: a restored root-core claim, a
# restored no-link sentence, a closed open decision, a reopened decided one, a
# removed rootless claim, an invented CCSD operation, a dropped contract
# section, a dropped version 1 server section, a seam that stops saying the rest
# of the contract is unserved, and a seam that claims the grant-tier proof ran.
#
# No git: the temp tree is a plain copy. Wired into scripts/ci-gates.sh.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/check-runtime-contract.sh"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

failures=0
FILES="crates/fastenv/docs/service-seam.md crates/fastenv/docs/prd.md melt/docs/decisions.md melt/docs/design/runtime.md melt/docs/design/deploy.md ccsd/docs/plan.md ccsd/crates/protocol/src/lib.rs docs/technical/runtime-architecture/03-architecture.md"

# run_case <name> <pass|fail> <file> <python re.sub pattern> <replacement> [required output regex]
run_case() {
  local name="$1" expected="$2" file="$3" pattern="$4" replacement="$5" want="${6:-}"
  local tree="$TMP/$name" f
  for f in $FILES; do
    mkdir -p "$tree/$(dirname "$f")"
    cp "$ROOT/$f" "$tree/$f"
  done
  if [ -n "$file" ]; then
    python3 - "$tree/$file" "$pattern" "$replacement" <<'PY'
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

SEAM=crates/fastenv/docs/service-seam.md
run_case live pass "" "" ""
run_case root-core-restored fail docs/technical/runtime-architecture/03-architecture.md \
  '^\| Native `trusted` ' '| Native `root` ' 'no architecture table admits a native root tier'
run_case root-claim-in-seam fail $SEAM \
  'no native root tier and no native root fallback' 'a native root tier' \
  'seam states no native root tier'
run_case no-link-restored fail $SEAM \
  '^The seam is a wire contract' 'Platform and Melt call fastenv through this seam. They link no fastenv crate. The seam is a wire contract' \
  'seam no longer says Melt links no fastenv crate'
run_case decisions-no-link-restored fail melt/docs/decisions.md \
  'fastenv is the default provider\.' 'fastenv is the default provider, with no crate link.' \
  'provider has no crate link'
run_case sibling-reopened fail $SEAM \
  '(\*\*Resolved\.\*\*)' '**Open.**' 'seam records native nesting as confirmed'
run_case ctl-migration-reopened fail $SEAM \
  'Decided 25 October 2026: allowed only after CI parity' 'Open' 'seam records the ctl agent migration as decided'
run_case trusted-reopened fail $SEAM \
  'Decided 25 October 2026: rejected' 'Open' 'seam records the trusted tier as rejected'
run_case rootless-claim-removed fail crates/fastenv/docs/prd.md \
  '\*\*RL-5\*\*' '**RL-X**' 'prd.md keeps RL-5'
run_case invented-ccsd-op fail ccsd/crates/protocol/src/lib.rs \
  '^    KeyInspect\(KeyId\),' '    KeyInspect(KeyId),
    KeyRevoke(KeyId),' 'protocol defines operations the documents do not list: KeyRevoke'
run_case contract-section-dropped fail $SEAM \
  '^## Runtime contract, version 1' '## Something else' 'seam publishes the version 1 contract'
run_case v1-server-section-dropped fail $SEAM \
  '^### The version 1 lifecycle server, as implemented' '### Something else' \
  'seam has the section: The version 1 lifecycle server'
run_case v1-rest-claimed-served fail $SEAM \
  'still designed and not' 'now also' \
  'seam says the rest of the contract is still unserved'
run_case v1-grant-proof-overclaimed fail $SEAM \
  '^- Grant-tier proof\. `grant_host_the_v1_lifecycle_server_runs_a_real_service`$' \
  '- Grant-tier proof. `grant_host_the_v1_lifecycle_server_runs_a_real_service` has run and' \
  'seam says the server has no grant-tier proof'
run_case v1-served-ops-unnamed fail $SEAM \
  'implements `capabilities`, `create`, `prepare`,' 'implements everything,' \
  'seam names the version 1 operations it serves'

if [ "$failures" -ne 0 ]; then
  echo "runtime-contract-selftest: $failures case(s) failed" >&2
  exit 1
fi
echo "runtime-contract-selftest: all cases passed"
