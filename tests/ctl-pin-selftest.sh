#!/usr/bin/env bash
# Self-test for scripts/ctl-pin.sh. It needs git only, never cargo or a ctl checkout.
#
# It builds a temp git repository with synthetic release tags. It then checks:
#   1. The committed ctl.pin parses.
#   2. --candidate picks the newest tag whose commit contains every other tag.
#   3. --candidate skips a newer tag that misses an older one.
#   4. --candidate fails when the tags have diverged.
#   5. --check accepts a pin that matches its tag.
#   6. --check refuses a wrong SHA, a branch name, a bare commit, and a moved tag.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
script="$here/scripts/ctl-pin.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail=0
pass() { printf 'PASS  %s\n' "$1"; }
bad() {
  printf 'FAIL  %s\n' "$1"
  fail=1
}

# 1. The committed pin parses.
if "$script" --show >/dev/null 2>&1; then pass "the committed ctl.pin parses"; else bad "the committed ctl.pin parses"; fi

repo="$work/ctl"
git init -q -b main "$repo"
g() { git -C "$repo" -c user.name=t -c user.email=t@t -c commit.gpgsign=false -c tag.gpgsign=false "$@"; }
n=0
# commit <message>: one commit with a fixed, rising date.
commit() {
  n=$((n + 1))
  GIT_COMMITTER_DATE="2026-10-0${n}T00:00:00Z" GIT_AUTHOR_DATE="2026-10-0${n}T00:00:00Z" \
    g commit -q --allow-empty -m "$1"
  g rev-parse HEAD
}
# tag <name> <day>: an annotated tag at HEAD, created on that day.
tag() { GIT_COMMITTER_DATE="2026-10-$2T12:00:00Z" g tag -a -m "$1" "$1"; }

run() { CTL_REPO="$repo" CTL_PIN_FILE="$work/pin" CTL_PINS_DIR="$work/pins" "$script" "$@"; }
expect_candidate() {
  local want="$1" desc="$2" got
  got="$(run --candidate 2>/dev/null || true)"
  if [ "$got" = "$want" ]; then pass "$desc"; else bad "$desc (want '$want', got '$got')"; fi
}

# A line: a, b, c. Each group tags its commit. v0.1.0 tags the tip.
a="$(commit a)"
tag alpha/v2026.10.01 01
b="$(commit b)"
tag beta/v2026.10.02 02
c="$(commit c)"
tag v0.1.0 03
expect_candidate v0.1.0 "the tip tag contains every other tag"

# 3. A newer tag on an older commit does not contain c. The older tip tag still wins.
GIT_COMMITTER_DATE="2026-10-09T12:00:00Z" g tag -a -m late late/v2026.10.09 "$b"
expect_candidate v0.1.0 "a newer tag that misses the tip is not a candidate"

# Two tags on the tip: the newer one wins.
GIT_COMMITTER_DATE="2026-10-08T12:00:00Z" g tag -a -m gamma gamma/v2026.10.08
expect_candidate gamma/v2026.10.08 "the newest of two tip tags wins"

# 4. A side branch from b with its own tag. Now no tag contains every other.
g checkout -q -b side "$b"
commit side >/dev/null
tag side/v2026.10.07 07
g checkout -q main
if run --candidate >/dev/null 2>&1; then bad "diverged tags have no candidate"; else pass "diverged tags have no candidate"; fi
g tag -d side/v2026.10.07 >/dev/null

# 5 and 6. --check against the synthetic repo.
check() {
  local desc="$1" want="$2" line="$3"
  printf '# test pin\n%s\n' "$line" >"$work/pin"
  if run --check >/dev/null 2>&1; then got=accept; else got=refuse; fi
  if [ "$got" = "$want" ]; then pass "$desc"; else bad "$desc (want $want, got $got)"; fi
}
check "a matching pin is accepted" accept "v0.1.0 $c"
check "a wrong SHA is refused" refuse "v0.1.0 $b"
check "a branch name is refused" refuse "main $c"
check "a bare commit is refused" refuse "$c $c"
check "a short SHA is refused" refuse "v0.1.0 ${c:0:7}"
GIT_COMMITTER_DATE="2026-10-09T12:00:00Z" g tag -f -a -m moved v0.1.0 "$a" >/dev/null
check "a moved tag is refused" refuse "v0.1.0 $c"

exit "$fail"
