#!/usr/bin/env bash
# tests/appliance-removal-selftest.sh — proves scripts/check-no-appliance-wiring.sh catches what it is for
# (sf-remove-appliance-crates). The real tree must pass. Each defeat plants one script or config line that names
# the removed `superfield` binary or an sf-* crate in a copy of the tree, and the gate must fail on it.
set -euo pipefail

cd "$(cd "$(dirname "$0")/.." && pwd)"
gate=scripts/check-no-appliance-wiring.sh
[ -f "$gate" ] || { echo "SELFTEST FAIL  $gate not found" >&2; exit 1; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail=0

if bash "$gate" . >/dev/null 2>&1; then
  echo "ok    [real-tree] no wiring names the removed appliance crates"
else
  echo "FAIL  [real-tree] the real tree names a removed appliance crate:" >&2
  bash "$gate" . >&2 || true
  fail=1
fi

# Copy only what the gate reads.
mk() {
  local t=$tmp/$1
  mkdir -p "$t"
  for p in scripts ci tests .forgectl.yaml Cargo.toml coverage-truth.toml docker-compose.yml; do
    [ -e "$p" ] && cp -a "$p" "$t/"
  done
  printf '%s' "$t"
}

# defeat <label> <file> <line>: append the line to the file in a fresh copy and require a failure.
defeat() {
  local label=$1 file=$2 line=$3 t
  t=$(mk "$label")
  printf '\n%s\n' "$line" >>"$t/$file"
  if bash "$gate" "$t" >/dev/null 2>&1; then
    echo "FAIL  [$label] the gate passed with '$line' planted in $file" >&2
    fail=1
  else
    echo "ok    [$label] the gate failed on '$line' planted in $file"
  fi
}

defeat noop-smoke scripts/ci-gates.sh 'cargo run -q -p superfield -- noop'
defeat release-binary scripts/ci-gates.sh 'cp target/release/superfield dist/'
defeat select-crate ci/select-packages.sh 'elif p["name"] == "sf-db":'
defeat compose-migrate docker-compose.yml '    command: ["cargo", "run", "-p", "superfield", "--", "migrate"]'
defeat forgectl-yaml .forgectl.yaml '# runs the `superfield noop` smoke'
defeat workspace-member Cargo.toml '    "crates/sf-serve",'
defeat coverage-row coverage-truth.toml 'path = "crates/sf-cli"'
defeat release-script scripts/ci-gates.sh 'bash scripts/release-build.sh dist'

# The control: a name that only starts with superfield must not trip the gate.
t=$(mk control)
printf '\ncargo test -p superfield-platform\nmkdir -p ~/.cache/superfield\n' >>"$t/scripts/ci-gates.sh"
if bash "$gate" "$t" >/dev/null 2>&1; then
  echo "ok    [control] superfield-platform and ~/.cache/superfield do not trip the gate"
else
  echo "FAIL  [control] the gate refused superfield-platform or ~/.cache/superfield" >&2
  fail=1
fi

if [ "$fail" -ne 0 ]; then
  echo "SELFTEST FAIL  one or more expectations were not met" >&2
  exit 1
fi
echo "SELFTEST PASS  the real tree is clean; every planted appliance name is caught."
