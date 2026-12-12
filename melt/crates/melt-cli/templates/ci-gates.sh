#!/usr/bin/env bash
# The CI gate forgectl runs (`ci.command` in .forgectl.yaml). It runs the same cargo commands as the rust-build,
# rust-lint, rust-format, rust-unit and rust-integration workflows of a GitHub-mode Melt app, offline: run
# `cargo fetch` once with the network before the first run. It stops at the first failing check and exits non-zero.
# Each test runs once: the unit step runs the lib and bin unit tests, and the integration step runs only the integration
# test targets (`--test '*'`). `--tests` would run every unit test a second time.
# The unit and integration steps' libtest `test result:` lines are summed into the test report forgectl reads from
# the path in FORGECTL_CI_REPORT: {"collected": passed + failed + ignored, "executed": passed + failed}. The gate fails
# when those steps executed no test.
set -euo pipefail
cd "$(dirname "$0")/.."

tests_log=$(mktemp)
trap 'rm -f "$tests_log"' EXIT

check() {
  local name=$1
  shift
  echo "== $name: $*"
  if ! "$@"; then
    echo "FAILED: $name" >&2
    exit 1
  fi
}

# A test step: its output is kept so the report can count it.
test_check() {
  local name=$1
  shift
  echo "== $name: $*"
  if ! "$@" | tee -a "$tests_log"; then
    echo "FAILED: $name" >&2
    exit 1
  fi
}

check build cargo build --workspace --locked --offline
check lint cargo clippy --workspace --all-targets --locked --offline -- -D warnings
check format cargo fmt --all -- --check
test_check unit cargo test --workspace --lib --bins --locked --offline
# `cargo test --test '*'` exits 101 when no target matches, so an app with no integration test target skips the step.
metadata=$(cargo metadata --no-deps --format-version 1 --locked --offline)
if grep -q '"kind":\["test"\]' <<<"$metadata"; then
  test_check integration cargo test --workspace --test '*' --locked --offline
else
  echo "== integration: no integration test target, nothing to run"
fi

read -r collected executed < <(
  awk '/^test result:/ {p += $4; f += $6; i += $8} END {printf "%d %d\n", p + f + i, p + f}' "$tests_log"
)
if [ -n "${FORGECTL_CI_REPORT:-}" ]; then
  printf '{"collected": %d, "executed": %d}\n' "$collected" "$executed" >"$FORGECTL_CI_REPORT"
fi
echo "ci-gates: tests collected=$collected executed=$executed"
if [ "$executed" -eq 0 ]; then
  echo "FAILED: tests: the unit and integration steps executed no test" >&2
  exit 1
fi
echo "ci-gates: all checks passed"
