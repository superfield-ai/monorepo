#!/usr/bin/env bash
# coverage-truth-selftest.sh — proves check-coverage-truth.sh actually catches
# divergence (issue #759). A validator that never fails is worthless, so this
# self-test drives scripts/check-coverage-truth.sh against TAMPERED COPIES of
# coverage-truth.toml and asserts a NON-ZERO exit for each tamper, plus a ZERO
# exit on the real, untampered manifest.
#
# It never edits the committed coverage-truth.toml in place — every tamper is a
# copy in a throwaway temp dir, removed on exit.
#
# USAGE
#   tests/coverage-truth-selftest.sh
#   Exits 0 iff: the real manifest passes AND every tamper is rejected.

set -euo pipefail

if ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" && [ -n "$ROOT" ]; then
  :
else
  ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fi
cd "$ROOT"

CHECK="scripts/check-coverage-truth.sh"
MANIFEST="coverage-truth.toml"

if [ ! -x "$CHECK" ] && [ ! -f "$CHECK" ]; then
  echo "SELFTEST FAIL  $CHECK not found" >&2
  exit 1
fi
if [ ! -f "$MANIFEST" ]; then
  echo "SELFTEST FAIL  $MANIFEST not found" >&2
  exit 1
fi

TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

fail=0

# pass_case: the check MUST exit 0 against the given manifest.
pass_case() {
  local label="$1" file="$2"
  if bash "$CHECK" "$file" >/dev/null 2>&1; then
    echo "ok    [$label] check passed as expected"
  else
    echo "FAIL  [$label] expected exit 0 but check FAILED" >&2
    fail=1
  fi
}

# reject_case: the check MUST exit non-zero against the given tampered manifest.
reject_case() {
  local label="$1" file="$2"
  if bash "$CHECK" "$file" >/dev/null 2>&1; then
    echo "FAIL  [$label] expected NON-ZERO exit but check PASSED (tamper undetected)" >&2
    fail=1
  else
    echo "ok    [$label] tamper rejected as expected"
  fi
}

# ── Baseline: the real manifest must pass ─────────────────────────────────────
pass_case "real-manifest" "$MANIFEST"

# ── Tamper 1: remove a [[unit]] row (drop crates/fastenv block) ───────────────
T1="$TMPDIR/removed-row.toml"
awk '
  /^\[\[unit\]\]/ { block=""; capture=1 }
  capture {
    block = block $0 "\n"
    if ($0 ~ /^path = "crates\/fastenv"/) { drop=1 }
    if ($0 == "") {
      if (!drop) printf "%s", block
      capture=0; drop=0; block=""
      next
    }
    next
  }
  { print }
  END { if (capture && !drop) printf "%s", block }
' "$MANIFEST" > "$T1"
reject_case "removed-row" "$T1"

# SCOUT(orphan-code-keep-or-delete-decisions) TEST: decision pending: retarget this tamper to another crate's
# coverage-truth.toml entry if Nexum is deleted.
# ── Tamper 2: under-claim nexum tests_executed_in_ci (>0 -> 0) ────────────────
T2="$TMPDIR/falsified-nexum.toml"
# `ci` runs nexum's tests on melt testpg (nexum-architecture-and-test-harness).
# Recording 0 while a gate runs them is an under-claim, and the check must reject it.
awk '
  /^path = "crates\/nexum"/ { innexum=1 }
  innexum && /^tests_executed_in_ci = / { sub(/= [0-9]+/, "= 0"); innexum=0 }
  { print }
' "$MANIFEST" > "$T2"
reject_case "falsified-nexum-count" "$T2"

# ── Tamper 3: over-claim migrated_in_ci on a crate with no seeded harness (fastenv false->true) ──
T3="$TMPDIR/overclaim-crate.toml"
awk '
  /^path = "crates\/fastenv"/ { infast=1 }
  infast && /^migrated_in_ci = false/ { sub(/= false/, "= true"); infast=0 }
  { print }
' "$MANIFEST" > "$T3"
reject_case "overclaim-crate-migrated" "$T3"

# ── Tamper 4: lie about migrated_in_ci (deny nexum's seed, which its harness applies) ──
T4="$TMPDIR/falsified-migrated.toml"
awk '
  /^path = "crates\/nexum"/ { innex=1 }
  innex && /^migrated_in_ci = true/ { sub(/= true/, "= false"); innex=0 }
  { print }
' "$MANIFEST" > "$T4"
reject_case "falsified-migrated" "$T4"

# ── Sanity: confirm each tamper file actually differs from the original ───────
for f in "$T1" "$T2" "$T3" "$T4"; do
  if cmp -s "$f" "$MANIFEST"; then
    echo "FAIL  tamper file $f is identical to the original (awk no-op)" >&2
    fail=1
  fi
done

# ── A dropped test step must be caught ───────────────────────────────────────
# check-coverage-truth.sh reads what CI runs from scripts/ci-gates.sh. These
# cases feed it a SYNTHETIC gates script via CI_GATES_OVERRIDE (the real
# manifest is untouched). The control keeps the sharp, nexum, fastenv, flow, and contextctl selectors and must pass. It
# names clippy, not cargo check, because clippy --all-targets is what compiles every crate in the
# real gates. The guard drops sharp's, so the crates/sharp row over-claims and must be rejected.
SYNTH_KEEP="$TMPDIR/gates-keep.sh"
{
  echo 'cargo clippy --workspace --all-targets -- -D warnings'
  echo 'elif p["name"] == "sharp" and os.path.dirname(rel) == os.path.join("crates", "sharp"):'
  echo 'elif p["name"] == "nexum" and os.path.dirname(rel) == os.path.join("crates", "nexum"):'
  echo 'elif p["name"] == "fastenv" and os.path.dirname(rel) == os.path.join("crates", "fastenv"):'
  echo 'elif p["name"] == "forge-flow" and os.path.dirname(rel) == os.path.join("crates", "flow"):'
  echo 'elif p["name"] == "forge-flow-model" and os.path.dirname(rel) == os.path.join("crates", "flow-model"):'
  echo 'if p["name"] == "contextctl" and os.path.dirname(rel) == os.path.join("crates", "contextctl"):'
} > "$SYNTH_KEEP"
if CI_GATES_OVERRIDE="$SYNTH_KEEP" bash "$CHECK" "$MANIFEST" >/dev/null 2>&1; then
  echo "ok    [dropped-step:control] synthetic gates with the sharp, nexum, fastenv, flow, and contextctl selectors pass"
else
  echo "FAIL  [dropped-step:control] synthetic gates with every selector should pass but FAILED" >&2
  fail=1
fi

SYNTH_DROP="$TMPDIR/gates-drop.sh"
{
  echo 'cargo clippy --workspace --all-targets -- -D warnings'
  echo '# os.path.join("crates", "sharp") in a comment does not count'
  echo 'elif p["name"] == "nexum" and os.path.dirname(rel) == os.path.join("crates", "nexum"):'
  echo 'elif p["name"] == "fastenv" and os.path.dirname(rel) == os.path.join("crates", "fastenv"):'
  echo 'elif p["name"] == "forge-flow" and os.path.dirname(rel) == os.path.join("crates", "flow"):'
  echo 'elif p["name"] == "forge-flow-model" and os.path.dirname(rel) == os.path.join("crates", "flow-model"):'
  echo 'if p["name"] == "contextctl" and os.path.dirname(rel) == os.path.join("crates", "contextctl"):'
} > "$SYNTH_DROP"
if CI_GATES_OVERRIDE="$SYNTH_DROP" bash "$CHECK" "$MANIFEST" >/dev/null 2>&1; then
  echo "FAIL  [dropped-step] the gates no longer run sharp's tests but the check PASSED (silent over-claim)" >&2
  fail=1
else
  echo "ok    [dropped-step] the crates/sharp row is rejected once the gates stop running it"
fi

# Gates that stop running nexum's tests, with the manifest still saying they run, are
# an over-claim, and nexum's seed is no longer applied by any harness CI runs. Both must be rejected.
SYNTH_NEXUM="$TMPDIR/gates-nexum-dropped.sh"
{
  echo 'cargo clippy --workspace --all-targets -- -D warnings'
  echo 'elif p["name"] == "sharp" and os.path.dirname(rel) == os.path.join("crates", "sharp"):'
  echo 'elif p["name"] == "fastenv" and os.path.dirname(rel) == os.path.join("crates", "fastenv"):'
  echo 'elif p["name"] == "forge-flow" and os.path.dirname(rel) == os.path.join("crates", "flow"):'
  echo 'elif p["name"] == "forge-flow-model" and os.path.dirname(rel) == os.path.join("crates", "flow-model"):'
  echo 'if p["name"] == "contextctl" and os.path.dirname(rel) == os.path.join("crates", "contextctl"):'
} > "$SYNTH_NEXUM"
if CI_GATES_OVERRIDE="$SYNTH_NEXUM" bash "$CHECK" "$MANIFEST" >/dev/null 2>&1; then
  echo "FAIL  [nexum-dropped] the gates no longer run nexum's tests but the check PASSED" >&2
  fail=1
else
  echo "ok    [nexum-dropped] the nexum row is rejected once the gates stop running them"
fi

if [ "$fail" -ne 0 ]; then
  echo "SELFTEST FAIL  one or more expectations were not met" >&2
  exit 1
fi

echo "SELFTEST PASS  real manifest passes; all 4 tampers rejected; a dropped test step is caught."
exit 0
