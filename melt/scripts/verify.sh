#!/usr/bin/env bash
# The one command that decides whether work may be committed. Any failure stops it with a non-zero exit.
# Usage: scripts/verify.sh            # everything
#        scripts/verify.sh quick      # format, clippy, and tests that need no Docker
set -euo pipefail
cd "$(dirname "$0")/.."

# Melt shares one Cargo workspace with the other products, so scope every cargo
# command to Melt's own packages. A bare --workspace would cover the whole repo.
PKG_ARGS=$(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
here = "/melt/"
names = sorted(p["name"] for p in json.load(sys.stdin)["packages"] if here in p["manifest_path"])
print(" ".join("-p " + n for n in names))
')

echo "== fmt"
cargo fmt --check $PKG_ARGS

echo "== clippy"
cargo clippy $PKG_ARGS --all-targets -- -D warnings

echo "== ledger"
cargo run -q -p melt-cli -- check >/dev/null
cargo run -q -p melt-cli -- lint-tests .
if [ -d tests/fixtures ]; then
  cargo run -q -p melt-cli -- fixtures check tests/fixtures
fi

if [ "${1:-}" = "quick" ]; then
  echo "== unit tests (no Docker)"
  cargo test $PKG_ARGS --lib
else
  echo "== tests"
  cargo test $PKG_ARGS
fi
echo "verify: OK"
