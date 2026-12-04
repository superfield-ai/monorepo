#!/usr/bin/env bash
# github-advisory-floors-selftest.sh — scripts/check-github-advisory-floors.sh on fixture alert lists.
#
# The script runs whole, in a scratch tree with fixture floors and a stand-in for `gh` that prints the fixture alerts
# one JSON object per line, as `gh api --paginate --jq '.[]'` does. No network. The defeat run: with the floor
# comparison removed from a copy of the script, the alert with no floor passes, so the case that wants it refused
# would fail.
#
# Run: bash tests/github-advisory-floors-selftest.sh

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
fail=0

tree=$work/tree
mkdir -p "$tree/scripts" "$tree/ci" "$work/bin"
cp "$ROOT/scripts/check-github-advisory-floors.sh" "$ROOT/scripts/check-cargo-audit.py" "$tree/scripts/"
script=$tree/scripts/check-github-advisory-floors.sh

cat >"$tree/ci/advisory-floors.toml" <<'TOML'
[[floor]]
crate = "zip"
patched = "9.0.5"
advisories = ["GHSA-zip"]

[[floor]]
crate = "gix"
patched = "0.90.0"
advisories = ["GHSA-gix"]
TOML

cat >"$work/bin/gh" <<'SH'
#!/usr/bin/env bash
want="api --paginate repos/{owner}/{repo}/dependabot/alerts?state=open&per_page=100 --jq .[]"
[ "$*" = "$want" ] || { echo "stand-in gh: unexpected arguments: $*" >&2; exit 2; }
[ -f "$ALERTS" ] || { echo "stand-in gh: HTTP 403" >&2; exit 1; }
cat "$ALERTS"
SH
chmod 755 "$work/bin/gh"

# alert <ecosystem> <package> <advisory> <patched version, or null>
alert() {
  local patched=null
  [ "$4" = null ] || patched="{\"identifier\":\"$4\"}"
  printf '{"state":"open","dependency":{"package":{"ecosystem":"%s","name":"%s"}},' "$1" "$2"
  printf '"security_advisory":{"ghsa_id":"%s"},"security_vulnerability":{"first_patched_version":%s}}\n' "$3" "$patched"
}

expect() {
  local want=$1 desc=$2 needle=$3 alerts=$4
  local out status=0
  out=$(PATH="$work/bin:$PATH" ALERTS="$alerts" bash "$script" 2>&1) || status=$?
  if [ "$want" = pass ] && [ "$status" -eq 0 ] && grep -qF -- "$needle" <<<"$out"; then
    echo "PASS  $desc"
  elif [ "$want" = fail ] && [ "$status" -ne 0 ] && grep -qF -- "$needle" <<<"$out"; then
    echo "PASS  $desc"
  else
    echo "FAIL  $desc (exit $status)"
    echo "$out"
    fail=1
  fi
}

: >"$work/none"
expect pass "no open alert passes" "0 open Rust alerts" "$work/none"

{ alert rust zip GHSA-a 9.0.0; alert rust zip GHSA-b 9.0.5; alert rust gix GHSA-c 0.90.0; } >"$work/covered"
expect pass "alerts at or below their floor pass" "3 open Rust alerts each have a floor" "$work/covered"

{ cat "$work/covered"; alert rust rustls GHSA-d 0.23.46; } >"$work/nofloor"
expect fail "a crate with no floor is refused by name" "rustls (GHSA-d) has no floor at or above 0.23.46" "$work/nofloor"

# An alert wave: GitHub's alerts run to several KiB each, more together than one environment string holds (128 KiB).
pad=$(printf '%5000s' '' | tr ' ' x)
for n in $(seq 1 40); do
  line=$(alert rust zip "GHSA-w$n" 9.0.5)
  printf '%s,"description":"%s"}\n' "${line%\}}" "$pad"
done >"$work/wave"
expect pass "a list over 128 KiB is read whole" "40 open Rust alerts each have a floor" "$work/wave"

alert rust zip GHSA-e 9.0.6 >"$work/low"
expect fail "a floor below the patched version is refused" "zip (GHSA-e) has no floor at or above 9.0.6" "$work/low"

alert rust gix GHSA-f null >"$work/unpatched"
expect fail "an alert with no patched version is refused" "gix (GHSA-f) has no patched version" "$work/unpatched"

alert npm vite GHSA-g 6.4.3 >"$work/npm"
expect pass "an npm alert is printed as not checked" "NOT CHECKED  npm package vite (GHSA-g)" "$work/npm"

expect fail "a failed gh call is refused" "gh api could not list" "$work/absent"

echo '{"message":"Not Found"}' >"$work/garbage"
expect fail "an answer that is not an alert is refused" "cannot read the floors or the alert list" "$work/garbage"

# Defeat run: without the floor comparison the missing floor goes unseen.
sed -i 's/^        if not any(crate == name .*:$/        if False:/' "$script"
if cmp -s "$script" "$ROOT/scripts/check-github-advisory-floors.sh"; then
  echo "FAIL  defeat run: the floor comparison was not removed"
  fail=1
fi
expect pass "defeat run: without the comparison the crate with no floor passes" "4 open Rust alerts" "$work/nofloor"

exit "$fail"
