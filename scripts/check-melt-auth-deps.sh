#!/usr/bin/env bash
# check-melt-auth-deps.sh — the passkey dependency filters for melt-auth
# (feature melt-auth-browser-session-login, melt/docs/decisions.md 2026-11-04).
#
# melt-auth buys its WebAuthn verifier (webauthn_rp). The filters it was chosen
# by must keep holding as the lock file moves:
#
#   1. No TLS or OpenSSL stack in `cargo tree -p melt-auth` (normal edges):
#      openssl, openssl-sys, native-tls, aws-lc-sys, aws-lc-rs.
#   2. No HTTP client in that tree: reqwest, ureq, hyper, isahc, curl.
#   3. webauthn_rp is pinned exactly in melt/crates/melt-auth/Cargo.toml.
#   4. Every crate that webauthn_rp brought into Cargo.lock has a reason line
#      in melt/docs/deps.md (the list below is the set of new names the
#      decision added).
#
# Usage: check-melt-auth-deps.sh
# The tree comes from `cargo tree`, run offline against Cargo.lock. The selftest
# (tests/melt-auth-deps-selftest.sh) puts a fake `cargo` on PATH that adds a
# forbidden crate, and expects this script to fail.

set -euo pipefail

ROOT="${MELT_AUTH_DEPS_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}"
cd "$ROOT"

MANIFEST="melt/crates/melt-auth/Cargo.toml"
DEPS_DOC="melt/docs/deps.md"

FORBIDDEN=(openssl openssl-sys native-tls aws-lc-sys aws-lc-rs reqwest ureq hyper isahc curl)
WEBAUTHN_CRATES=(
  webauthn_rp rsa num-bigint-dig num-iter spin pkcs1
  p384 ed25519 ed25519-dalek curve25519-dalek curve25519-dalek-derive fiat-crypto
  precis-core precis-profiles precis-tools ucd-parse regex-lite
)

fail=0
say_fail() {
  echo "FAIL  melt-auth deps: $*" >&2
  fail=1
}

if ! tree="$(cargo tree -p melt-auth -e normal --prefix none --offline --locked 2>&1)"; then
  echo "FAIL  melt-auth deps: cargo tree -p melt-auth failed:" >&2
  echo "$tree" >&2
  exit 1
fi
names="$(printf '%s\n' "$tree" | awk 'NF {print $1}' | sort -u)"
if ! printf '%s\n' "$names" | grep -qx 'melt-auth'; then
  say_fail "cargo tree printed no melt-auth package; the check saw nothing"
fi

for crate in "${FORBIDDEN[@]}"; do
  if printf '%s\n' "$names" | grep -qx -- "$crate"; then
    say_fail "$crate is in cargo tree -p melt-auth. Passkeys were bought on the condition that no TLS stack or HTTP client enters melt-auth (melt/docs/decisions.md, 2026-11-04)."
  fi
done

if ! grep -Eq '^webauthn_rp = \{ version = "=0\.3\.0", default-features = false, features = \["bin", "serde", "serializable_server_state"\] \}' "$MANIFEST"; then
  say_fail "$MANIFEST must pin webauthn_rp = \"=0.3.0\" with default features off and features bin, serde, serializable_server_state"
fi

for crate in "${WEBAUTHN_CRATES[@]}"; do
  if ! grep -q -- "\`$crate\`" "$DEPS_DOC"; then
    say_fail "$crate has no reason line in $DEPS_DOC"
  fi
done

if [ "$fail" -ne 0 ]; then
  exit 1
fi
echo "PASS  melt-auth deps: no TLS stack or HTTP client in melt-auth, webauthn_rp pinned, every new crate has a deps.md line."
