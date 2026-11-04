#!/usr/bin/env bash
# tests/melt-auth-deps-selftest.sh — executed test for scripts/check-melt-auth-deps.sh
# (feature melt-auth-browser-session-login).
#
# Proves:
#   positive — the live tree passes;
#   defeat   — a cargo tree that shows openssl, then one that shows native-tls,
#              each fail (a fake `cargo` on PATH prints the real tree plus the
#              forbidden crate);
#   pin      — a manifest that loosens the webauthn_rp pin fails;
#   reason   — a deps.md with a new crate's reason line removed fails.
#
# Wired into scripts/ci-gates.sh.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SCRIPT="scripts/check-melt-auth-deps.sh"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

REAL_CARGO="$(command -v cargo)"
REAL_TREE="$TMP/real-tree.txt"
"$REAL_CARGO" tree -p melt-auth -e normal --prefix none --offline --locked >"$REAL_TREE"

passes=0
failures=0

# expect <name> <pass|fail> <command...>
expect() {
  local name="$1" want="$2"
  shift 2
  local out rc=0
  out="$("$@" 2>&1)" || rc=$?
  if { [ "$want" = pass ] && [ "$rc" -eq 0 ]; } || { [ "$want" = fail ] && [ "$rc" -ne 0 ]; }; then
    echo "ok    $name"
    passes=$((passes + 1))
  else
    echo "FAIL  $name: wanted $want, exit $rc" >&2
    echo "$out" >&2
    failures=$((failures + 1))
  fi
}

# A fake cargo that prints the real melt-auth tree plus one extra line.
fake_cargo_with() {
  local extra="$1" dir="$TMP/fake-$1"
  mkdir -p "$dir"
  {
    echo '#!/usr/bin/env bash'
    echo "cat '$REAL_TREE'"
    echo "echo '$extra v0.10.0'"
  } >"$dir/cargo"
  chmod +x "$dir/cargo"
  echo "$dir"
}

# A copy of the files the check reads, for mutation cases.
fresh_tree() {
  local tree="$1"
  mkdir -p "$tree/scripts" "$tree/melt/crates/melt-auth" "$tree/melt/docs"
  cp "$ROOT/$SCRIPT" "$tree/$SCRIPT"
  cp "$ROOT/melt/crates/melt-auth/Cargo.toml" "$tree/melt/crates/melt-auth/Cargo.toml"
  cp "$ROOT/melt/docs/deps.md" "$tree/melt/docs/deps.md"
}

fake_real_dir="$TMP/fake-real"
mkdir -p "$fake_real_dir"
printf '#!/usr/bin/env bash\ncat %q\n' "$REAL_TREE" >"$fake_real_dir/cargo"
chmod +x "$fake_real_dir/cargo"

expect "the live tree passes" pass bash "$SCRIPT"

for bad in openssl native-tls; do
  dir="$(fake_cargo_with "$bad")"
  expect "a tree with $bad fails" fail env PATH="$dir:$PATH" bash "$SCRIPT"
done

pin="$TMP/pin"
fresh_tree "$pin"
sed -i 's/version = "=0.3.0"/version = "0.3"/' "$pin/melt/crates/melt-auth/Cargo.toml"
expect "a loose webauthn_rp pin fails" fail env PATH="$fake_real_dir:$PATH" MELT_AUTH_DEPS_ROOT="$pin" bash "$pin/$SCRIPT"

reason="$TMP/reason"
fresh_tree "$reason"
sed -i 's/`precis-core`, //' "$reason/melt/docs/deps.md"
expect "a new crate with no deps.md line fails" fail env PATH="$fake_real_dir:$PATH" MELT_AUTH_DEPS_ROOT="$reason" bash "$reason/$SCRIPT"

same="$TMP/same"
fresh_tree "$same"
expect "an unchanged copy passes" pass env PATH="$fake_real_dir:$PATH" MELT_AUTH_DEPS_ROOT="$same" bash "$same/$SCRIPT"

echo "melt-auth deps selftest: $passes passed, $failures failed"
[ "$failures" -eq 0 ]
