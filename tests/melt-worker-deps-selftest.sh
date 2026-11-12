#!/usr/bin/env bash
# SCOUT(orphan-code-keep-or-delete-decisions) REMOVE: decision pending: deleted with melt-worker and
# scripts/check-melt-worker-deps.sh.
# melt-worker-deps-selftest.sh — scripts/check-melt-worker-deps.sh passes on the tree as it is and fails when the
# worker links the telemetry store or a database crate.
#
# The breakages are made on a copy of the real `cargo tree` output, with what cargo would resolve if
# melt/crates/melt-worker/Cargo.toml linked melt-telemetry (which brings melt-pg and melt-auth), passed through
# MELT_WORKER_TREE. Nothing in the checkout changes, so it works offline.
#
# Run: bash tests/melt-worker-deps-selftest.sh

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
script=scripts/check-melt-worker-deps.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail=0

cargo tree --offline -q -p melt-worker -e normal --prefix none >"$work/tree.txt"

expect() {
  local want=$1 desc=$2 needle=$3
  shift 3
  local out status=0
  out=$("$@" 2>&1) || status=$?
  if [ "$want" = pass ] && [ "$status" -eq 0 ]; then
    echo "PASS  $desc"
  elif [ "$want" = fail ] && [ "$status" -ne 0 ] && grep -qF -- "$needle" <<<"$out"; then
    echo "PASS  $desc"
  else
    echo "FAIL  $desc (exit $status)"
    echo "$out"
    fail=1
  fi
}

# Positive control: the checkout as it is.
expect pass "the checkout passes" "" bash "$script"

# Defeat: the worker links melt-telemetry's store. Its tree then shows melt-telemetry, melt-pg and melt-auth.
cp "$work/tree.txt" "$work/tree.store.txt"
cat >>"$work/tree.store.txt" <<'TREE'
melt-telemetry v0.1.0 (melt/crates/melt-telemetry)
melt-auth v0.1.0 (melt/crates/melt-auth)
melt-pg v0.1.0 (melt/crates/melt-pg)
TREE
expect fail "linking the telemetry store fails" "shows melt-telemetry" \
  env MELT_WORKER_TREE="$work/tree.store.txt" bash "$script"

# Each database crate, and the credential store and its vault client, alone fails.
for crate in melt-pg melt-data melt-auth postgres-protocol melt-queue melt-cred ccsd-protocol; do
  cp "$work/tree.txt" "$work/tree.$crate.txt"
  echo "$crate v0.1.0 (somewhere)" >>"$work/tree.$crate.txt"
  expect fail "$crate in the tree fails" "shows $crate" \
    env MELT_WORKER_TREE="$work/tree.$crate.txt" bash "$script"
done

# An empty tree is not a pass.
: >"$work/tree.empty.txt"
expect fail "an empty tree fails" "printed no crates" env MELT_WORKER_TREE="$work/tree.empty.txt" bash "$script"

exit "$fail"
