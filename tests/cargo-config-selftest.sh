#!/usr/bin/env bash
# tests/cargo-config-selftest.sh — scripts/check-cargo-config.sh passes on the root config and fails, naming file and
# line, on a fixture with the old fastenv line (defeat run).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
bash "$ROOT/scripts/check-cargo-config.sh" "$ROOT/.cargo/config.toml"
bash "$ROOT/scripts/check-cargo-config.sh"
printf '[build]\n# note\ntarget-dir = "~/.cache/cargo-target/fastenv"\n' >"$T/config.toml"
if out=$(bash "$ROOT/scripts/check-cargo-config.sh" "$T/config.toml" 2>&1); then
  echo "cargo-config-selftest: FAIL: old line passed" >&2; exit 1; fi
case "$out" in *"$T/config.toml:3:"*) ;; *) echo "cargo-config-selftest: FAIL: file and line not named: $out" >&2; exit 1;; esac
echo "cargo-config-selftest: ok"
