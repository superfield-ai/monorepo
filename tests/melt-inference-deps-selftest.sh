#!/usr/bin/env bash
# SCOUT(orphan-code-keep-or-delete-decisions) REMOVE: decision pending: deleted with melt-inference and
# scripts/check-melt-inference-deps.sh.
# melt-inference-deps-selftest.sh — scripts/check-melt-inference-deps.sh passes on the tree as it is and fails on
# each kind of breakage: reqwest added to the crate, a version that is not pinned exactly, a second hyper major, and
# a database crate (melt-pg, melt-data, melt-auth) back in the tree, and a PDF reader (lopdf, pdf-extract) back in
# Cargo.lock.
#
# The breakages are made on copies: a copy of the manifest or of Cargo.lock with the change, and a copy of the real `cargo tree`
# output with what cargo would then resolve, passed through the script's override variables. Nothing in the
# checkout changes, and no cargo resolution runs, so it works offline.
#
# Run: bash tests/melt-inference-deps-selftest.sh

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
script=scripts/check-melt-inference-deps.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail=0

# The real tree and metadata, once.
cargo tree --offline -q -p melt-inference -e normal --prefix none >"$work/tree.txt"
cargo tree --offline -q -p melt-inference --features bought-adapter -e normal --prefix none >>"$work/tree.txt"
cargo tree --offline -q -p melt-inference --all-features -e normal --prefix none >>"$work/tree.txt"
cargo metadata --offline --format-version 1 --all-features >"$work/metadata.json"
export MELT_INFERENCE_METADATA="$work/metadata.json"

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

# Positive control: the checkout as it is, with nothing overridden.
expect pass "the checkout passes" "" env -u MELT_INFERENCE_METADATA bash "$script"

# reqwest added to the crate: the manifest declares it and the tree shows it.
manifest="$work/Cargo.reqwest.toml"
sed 's/^\[dependencies\]$/[dependencies]\nreqwest = { version = "=0.12.12", default-features = false }/' \
  melt/crates/melt-inference/Cargo.toml >"$manifest"
grep -q '^reqwest' "$manifest"
cp "$work/tree.txt" "$work/tree.reqwest.txt"
echo "reqwest v0.12.12" >>"$work/tree.reqwest.txt"
expect fail "adding reqwest fails" "reqwest" \
  env MELT_INFERENCE_MANIFEST="$manifest" MELT_INFERENCE_TREE="$work/tree.reqwest.txt" bash "$script"
# The tree alone, so the tree rule is held on its own.
expect fail "reqwest in the tree alone fails" "cargo tree -p melt-inference shows reqwest" \
  env MELT_INFERENCE_TREE="$work/tree.reqwest.txt" bash "$script"

# A version range instead of an exact pin.
manifest="$work/Cargo.range.toml"
sed 's/^serde_json = "=1\.0\.[0-9]*"$/serde_json = "1"/' melt/crates/melt-inference/Cargo.toml >"$manifest"
grep -q '^serde_json = "1"$' "$manifest"
expect fail "an unpinned version fails" "serde_json is not pinned exactly" \
  env MELT_INFERENCE_MANIFEST="$manifest" MELT_INFERENCE_TREE="$work/tree.txt" bash "$script"

# A second hyper major.
cp "$work/tree.txt" "$work/tree.hyper.txt"
echo "hyper v0.14.32" >>"$work/tree.hyper.txt"
expect fail "a second hyper major fails" "hyper majors" \
  env MELT_INFERENCE_TREE="$work/tree.hyper.txt" bash "$script"

# A database crate back in the tree, as melt-http's default `auth` feature would bring: melt-auth, then melt-data and
# melt-pg through it. Each one alone fails.
for crate in melt-pg melt-data melt-auth; do
  cp "$work/tree.txt" "$work/tree.$crate.txt"
  echo "$crate v0.1.0 (melt/crates/$crate)" >>"$work/tree.$crate.txt"
  expect fail "$crate in the tree fails" "database crate $crate" \
    env MELT_INFERENCE_TREE="$work/tree.$crate.txt" bash "$script"
done

# A PDF reader back in the workspace lockfile.
for crate in lopdf pdf-extract; do
  cp Cargo.lock "$work/Cargo.$crate.lock"
  printf '\n[[package]]\nname = "%s"\nversion = "0.47.0"\n' "$crate" >>"$work/Cargo.$crate.lock"
  expect fail "$crate in Cargo.lock fails" "holds $crate" \
    env MELT_INFERENCE_LOCK="$work/Cargo.$crate.lock" MELT_INFERENCE_TREE="$work/tree.txt" bash "$script"
done

if [ "$fail" -ne 0 ]; then
  echo "melt-inference deps selftest FAILED"
  exit 1
fi
echo "melt-inference deps selftest passed"
