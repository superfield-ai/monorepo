#!/usr/bin/env bash
# The one command that decides whether work may be committed. Any failure stops it with a non-zero exit.
# Usage: scripts/verify.sh            # everything
#        scripts/verify.sh quick      # format, clippy, and tests that need no Docker
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== fmt"
cargo fmt --check

echo "== clippy"
cargo clippy --workspace --all-targets -- -D warnings

echo "== ledger"
cargo run -q -p melt-cli -- check >/dev/null
cargo run -q -p melt-cli -- lint-tests .
if [ -d tests/fixtures ]; then
  cargo run -q -p melt-cli -- fixtures check tests/fixtures
fi

if [ "${1:-}" = "quick" ]; then
  echo "== unit tests (no Docker)"
  cargo test --workspace --lib
else
  echo "== tests"
  cargo test --workspace
fi
echo "verify: OK"
