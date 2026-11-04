#!/usr/bin/env bash
# The CI gate forgectl runs (`ci.command` in .forgectl.yaml). It runs the same cargo commands as the rust-build,
# rust-lint, rust-format, rust-unit and rust-integration workflows of a GitHub-mode Melt app, offline: run
# `cargo fetch` once with the network before the first run. It stops at the first failing check and exits non-zero.
set -euo pipefail
cd "$(dirname "$0")/.."

check() {
  local name=$1
  shift
  echo "== $name: $*"
  if ! "$@"; then
    echo "FAILED: $name" >&2
    exit 1
  fi
}

check build cargo build --workspace --locked --offline
check lint cargo clippy --workspace --all-targets --locked --offline -- -D warnings
check format cargo fmt --all -- --check
check unit cargo test --workspace --lib --locked --offline
check integration cargo test --workspace --tests --locked --offline
echo "ci-gates: all checks passed"
