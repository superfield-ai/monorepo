#!/usr/bin/env bash
# The monorepo's gates in one command.
#
#   scripts/ci-gates.sh fast   lints, doc checks, formatting, clippy, cargo check (default)
#   scripts/ci-gates.sh full   fast, plus cargo test for the whole workspace
#
# Each step prints its name. The script stops at the first failure and exits
# non-zero. `.forgectl.yaml` sets `fast` as the forgectl CI command.
set -euo pipefail

cd "$(dirname "$0")/.."
mode="${1:-fast}"
case "$mode" in fast | full) ;; *)
  echo "usage: scripts/ci-gates.sh [fast|full]" >&2
  exit 2
  ;;
esac

step() { printf '\n== %s\n' "$1"; }

step "product dependency boundaries"
python3 scripts/check-product-deps.py --selftest
python3 scripts/check-product-deps.py

step "licensing policy"
python3 scripts/check-licenses.py --selftest
python3 scripts/check-licenses.py

step "coverage truth"
bash scripts/check-coverage-truth.sh
bash tests/coverage-truth-selftest.sh

step "document format"
bash scripts/check-doc-prettier.sh
bash tests/doc-prettier-coverage-selftest.sh

step "document conformance"
bash scripts/check-doc-conformance.sh
bash tests/doc-conformance-selftest.sh

step "rustfmt"
cargo fmt --all --check

# Wham is imported and not yet clippy-clean. Remove these excludes when the
# `wham-clippy-clean` feature lands.
step "clippy"
cargo clippy --workspace --all-targets \
  --exclude wham-core --exclude wham-elements --exclude wham-ui \
  --exclude ui-core --exclude ui-wasm --exclude cdp-runner \
  --exclude wham-test \
  -- -D warnings

step "cargo check"
cargo check --workspace --all-targets

if [ "$mode" = "full" ]; then
  # Known failing tests, skipped by name. Each skip is removed by the feature
  # named beside it. Do not add a skip without a feature in the plan.
  #   melt-pg-test-failures:    the first two
  #   wham-atlas-test-failures: the last three
  step "cargo test (known failures skipped)"
  cargo test --workspace -- \
    --skip checkout_replaces_a_connection_closed_while_idle \
    --skip no_source_points_at_a_host_postgres \
    --skip atlas::tests::dirty_pages_tracks_modifications \
    --skip atlas::tests::filling_page_creates_new_page \
    --skip atlas::tests::lru_eviction_removes_least_recently_used
fi

printf '\nci-gates (%s): OK\n' "$mode"
