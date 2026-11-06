#!/usr/bin/env bash
# check-melt-preserve-order.sh — no Melt library crate turns on serde_json's `preserve_order`
# (feature melt-telemetry-no-preserve-order).
#
# Cargo unifies features across a whole build. A Melt library that enables `serde_json/preserve_order` turns
# `serde_json::Map` into an insertion-ordered map for every crate a consumer builds with it, so JSON key order changes
# in crates that never link Melt. melt-telemetry once did, for its log lines. LogLine::build now writes its keys in an
# explicit order (melt/crates/melt-telemetry/src/logline.rs).
#
# The check lists every package under melt/crates and anomaly/crates that has a library target, then runs
# `cargo tree -e normal,features -i serde_json` over all of them together, with default features and again with
# every feature on. The rule holds when no line names `serde_json feature "preserve_order"`. Dev-dependencies are
# not checked: they never reach a consumer's build.
#
# It runs `cargo metadata` and `cargo tree` offline against Cargo.lock. It builds nothing.
#
# Arguments are passed on to both `cargo tree` runs (the selftest's defeat run adds
# `--features serde_json/preserve_order`).
#
# Override, for tests/melt-preserve-order-selftest.sh:
#   MELT_PRESERVE_ORDER_TREE  a file of `cargo tree --prefix depth` output to read instead of running it
#
# Run locally:  bash scripts/check-melt-preserve-order.sh
# Selftest:     bash tests/melt-preserve-order-selftest.sh
# Exits 0 when the rule holds, 1 otherwise.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

tree="${MELT_PRESERVE_ORDER_TREE:-}"
if [ -z "$tree" ]; then
  cargo metadata --offline --no-deps --format-version 1 >"$work/metadata.json"
  python3 - "$work/metadata.json" >"$work/crates.txt" <<'PY'
import json, os, sys

meta = json.load(open(sys.argv[1]))
root = meta["workspace_root"]
for p in meta["packages"]:
    rel = os.path.relpath(p["manifest_path"], root)
    if not rel.startswith(("melt/crates/", "anomaly/crates/")):
        continue
    kinds = {k for t in p["targets"] for k in t["kind"]}
    if kinds & {"lib", "rlib", "dylib", "proc-macro"}:
        print(p["name"])
PY
  if [ ! -s "$work/crates.txt" ]; then
    echo "FAIL  found no library crate under melt/crates or anomaly/crates"
    exit 1
  fi
  args=()
  while read -r name; do args+=(-p "$name"); done <"$work/crates.txt"
  tree="$work/tree.txt"
  cargo tree --offline -q "${args[@]}" -e normal,features -i serde_json --prefix depth "$@" >"$tree"
  cargo tree --offline -q "${args[@]}" --all-features -e normal,features -i serde_json --prefix depth "$@" >>"$tree"
  echo "checked $(wc -l <"$work/crates.txt") library crates: $(tr '\n' ' ' <"$work/crates.txt")"
fi

if ! grep -q 'serde_json' "$tree"; then
  echo "FAIL  cargo tree -i serde_json printed nothing; the check would pass on an empty tree"
  exit 1
fi

if grep -q 'serde_json feature "preserve_order"' "$tree"; then
  echo "FAIL  a Melt library crate enables serde_json/preserve_order. Cargo turns it on for every crate in a"
  echo "      consumer's build and changes JSON key order there. Write keys in an explicit order instead."
  echo "      What enables it (depth, then crate or feature):"
  # The lines right under each preserve_order node name what turned it on.
  awk '/serde_json feature "preserve_order"/ { d = $0 + 0; show = 1; print "        " $0; next }
       show { if ($0 + 0 > d) { print "        " $0 } else { show = 0 } }' "$tree" | sort -u
  exit 1
fi
echo "melt preserve_order rule holds: no Melt library crate enables serde_json/preserve_order"
