#!/usr/bin/env bash
# melt-preserve-order-selftest.sh — scripts/check-melt-preserve-order.sh passes on the checkout as it is and fails
# when serde_json's `preserve_order` is turned on again.
#
# The defeat runs: the real cargo resolution with `--features serde_json/preserve_order` passed to every Melt
# library crate (what re-enabling it in a manifest does), and a copy of the real tree with the lines cargo prints when
# melt/crates/melt-telemetry/Cargo.toml enables it, passed through MELT_PRESERVE_ORDER_TREE. Nothing in the checkout
# changes, so it works offline.
#
# Run: bash tests/melt-preserve-order-selftest.sh

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
script=scripts/check-melt-preserve-order.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail=0

expect() {
  local want=$1 desc=$2 needle=$3
  shift 3
  local out status=0
  out=$("$@" 2>&1) || status=$?
  if [ "$want" = pass ] && [ "$status" -eq 0 ] && grep -qF -- "$needle" <<<"$out"; then
    echo "PASS  $desc"
  elif [ "$want" = fail ] && [ "$status" -ne 0 ] && grep -qF -- "$needle" <<<"$out"; then
    echo "PASS  $desc"
  else
    echo "FAIL  $desc (exit $status)"
    echo "$out"
    fail=1
  fi
}

# Positive control: the checkout as it is, with melt-telemetry and anomaly among the crates checked.
expect pass "the checkout passes" "rule holds" bash "$script"
expect pass "melt-telemetry is checked" "melt-telemetry" bash "$script"
expect pass "anomaly is checked" "anomaly " bash "$script"

# Defeat: the real resolution with preserve_order turned on for the Melt library crates.
expect fail "turning preserve_order on fails" "enables serde_json/preserve_order" \
  bash "$script" --features serde_json/preserve_order

# Defeat: the tree cargo prints when melt-telemetry's manifest enables it names melt-telemetry.
cat >"$work/tree.telemetry.txt" <<'TREE'
0serde_json v1.0.145
1melt-telemetry v0.1.0 (melt/crates/melt-telemetry)
0serde_json feature "default"
1melt-telemetry v0.1.0 (melt/crates/melt-telemetry) (*)
1serde_json feature "preserve_order"
2melt-telemetry v0.1.0 (melt/crates/melt-telemetry)
1serde_json feature "std"
TREE
expect fail "melt-telemetry enabling it fails and is named" "2melt-telemetry" \
  env MELT_PRESERVE_ORDER_TREE="$work/tree.telemetry.txt" bash "$script"

# Defeat: a third-party crate a Melt library links that enables it fails too.
cat >"$work/tree.indirect.txt" <<'TREE'
0serde_json v1.0.145
0serde_json feature "preserve_order"
1some-dep v1.0.0
2anomaly v0.1.0 (anomaly/crates/anomaly)
TREE
expect fail "an indirect enable fails and names the chain" "2anomaly" \
  env MELT_PRESERVE_ORDER_TREE="$work/tree.indirect.txt" bash "$script"

# An empty tree is not a pass.
: >"$work/tree.empty.txt"
expect fail "an empty tree fails" "printed nothing" env MELT_PRESERVE_ORDER_TREE="$work/tree.empty.txt" bash "$script"

exit "$fail"
