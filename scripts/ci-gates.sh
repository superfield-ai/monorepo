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
  # No test is skipped. Do not add a skip without a feature in the plan.
  step "cargo test"
  cargo test --workspace
fi

printf '\nci-gates (%s): OK\n' "$mode"
