#!/bin/bash
# The CI image's wasm toolchain for the Wham demo's browser tests, wham-cdp (`ci-image-wasm-toolchain-for-browser-tests`).
# Those tests run only in the opt-in `wham` mode (docs/engineering-strategy.md "What CI evidence covers"); the image keeps
# the toolchain so that mode runs there too.
# Holds: ci/wasm-bindgen-cli.version equals the `wasm-bindgen` crate in Cargo.lock, the checksum file is a
# sha256, ci/Dockerfile adds the wasm32-unknown-unknown target and asserts it and the CLI version, and the
# not-run list names none of the browser tests, and the gate script runs both sets (cdp-runner in `ci`, wham-cdp in `wham`). DEFEAT=1 checks a Dockerfile copy without the
# `rustup target add` line, which must fail.
set -euo pipefail
cd "$(dirname "$0")/.."
dockerfile=ci/Dockerfile
if [ "${DEFEAT:-}" = 1 ]; then
  dockerfile=$(mktemp)
  trap 'rm -f "$dockerfile"' EXIT
  grep -v 'rustup target add wasm32-unknown-unknown' ci/Dockerfile >"$dockerfile"
fi
fail() { echo "wasm toolchain selftest: $*" >&2; exit 1; }
want=$(tr -d '[:space:]' <ci/wasm-bindgen-cli.version)
locked=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/[^0-9.]/, "", $0); print; exit }' Cargo.lock)
[ -n "$want" ] && [ "$want" = "$locked" ] || fail "wasm-bindgen-cli '$want' is not the Cargo.lock wasm-bindgen '$locked'"
grep -Eq '^[0-9a-f]{64}$' ci/wasm-bindgen-cli.sha256 || fail "ci/wasm-bindgen-cli.sha256 is not a sha256"
grep -q 'rustup target add wasm32-unknown-unknown' "$dockerfile" || fail "the image does not add the wasm32 target"
grep -q 'rustup target list --installed' "$dockerfile" || fail "the image build does not assert the wasm32 target"
grep -q 'sha256sum -c' "$dockerfile" || fail "the image does not check the wasm-bindgen-cli checksum"
grep -q 'cargo install --locked' "$dockerfile" || fail "the image does not build wasm-bindgen-cli --locked"
grep -q 'wasm-bindgen --version' "$dockerfile" || fail "the image build does not assert the CLI version"
if grep -qE '^(wham/crates/wham-cdp|crates/cdp-runner)/tests/[a-z]+\.rs::' ci/not-run-in-ci.tsv; then
  fail "ci/not-run-in-ci.tsv still lists browser tests"
fi
grep -q 'cargo test -p cdp-runner --test browser' scripts/ci-gates.sh || fail "scripts/ci-gates.sh does not run the cdp-runner browser tests in ci"
grep -q 'cargo test -p wham-cdp --test cdp' scripts/ci-gates.sh || fail "scripts/ci-gates.sh does not run the Wham browser tests in the wham mode"
echo "wasm toolchain selftest: OK (wasm-bindgen $want)"
