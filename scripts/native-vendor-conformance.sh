#!/usr/bin/env bash
# One command for the native agent sandbox vendor CLI conformance suite (feature
# native-agent-vendor-cli-conformance). No prompt, no browser login and no secret from a person:
# every vendor runs with an empty throwaway HOME and a loopback model service the tests start.
# A vendor that is not installed is recorded as "not installed: not tested".
# Run from anywhere. Needs the cargo registry offline cache, as the other gates do.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$HOME/.opencode/bin:$PATH"
: "${CARGO_TARGET_DIR:=$HOME/tmp/monorepo-ci-user/native-vendor-conformance}"
export CARGO_TARGET_DIR

echo "== the real vendor binaries in the native job (real in-process fastenv server)"
cargo test --offline -p fastenv --test wire_vendor_cli -- --nocapture --test-threads=1
echo "== the native sandbox's outcome for each vendor, by name (ctl, workctl)"
(cd ctl && cargo test --offline -p workctl --bin workctl -- tests::each_vendor tests::a_vendor tests::defeat_run_a_vendor tests::the_vendor_outcomes)
echo "== done: the VENDOR lines above are the per-vendor outcomes"
