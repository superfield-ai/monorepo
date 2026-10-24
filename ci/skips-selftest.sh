#!/bin/bash
# Checks the run-time skip gate (ci/skips.sh and ci/skips.tsv), folded in from
# ctl by `ctl-import-ci-lane`:
#   - a declared skip is named with its reason in the run log and the report,
#     and the same test skipping twice is one entry;
#   - an undeclared skip fails the gate by name, and a name with no reason is
#     not a declaration (the gate's own defeat run);
#   - no skip log means nothing skipped;
#   - every name ci/skips.tsv declares is a test that exists.
# A defeat run: DEFEAT=1 adds a bogus declaration and this must then fail.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

skip=$'suite::tests::needs_docker\tno docker on this host\n'

run() { # run <declared-file> <log-file> [--json]
  FORGE_TEST_SKIPS_DECLARED="$1" FORGE_TEST_SKIP_LOG="$2" ci/skips.sh "${3:-}"
}

# A declared skip, recorded twice, is one named line and one report entry.
printf '%s%s' "$skip" "$skip" >"$work/log"
printf '# test\treason\nsuite::tests::needs_docker\tthe lane has no docker\n' >"$work/declared"
got=$(run "$work/declared" "$work/log")
[ "$got" = "skipped: suite::tests::needs_docker (no docker on this host)" ] || {
  echo "the log line is wrong: $got" >&2; exit 1; }
run "$work/declared" "$work/log" --json |
  python3 -c 'import json,sys; d=json.load(sys.stdin); assert d==[{"test":"suite::tests::needs_docker","reason":"no docker on this host"}], d'

# Defeat run: the same skip with nothing declared fails, naming the test.
printf '# test\treason\n' >"$work/none"
if err=$(run "$work/none" "$work/log" 2>&1 >/dev/null); then
  echo "an undeclared skip passed the gate" >&2; exit 1
fi
case "$err" in
  *"1 test(s) skipped without a declaration"*"suite::tests::needs_docker (no docker on this host)"*) ;;
  *) echo "the refusal does not name the test: $err" >&2; exit 1 ;;
esac

# A name with no reason is not a declaration either.
printf 'suite::tests::needs_docker\t\n' >"$work/noreason"
if run "$work/noreason" "$work/log" >/dev/null 2>&1; then
  echo "a declaration with no reason passed the gate" >&2; exit 1
fi

# No log: nothing skipped, in both modes.
[ -z "$(FORGE_TEST_SKIP_LOG= ci/skips.sh)" ] || { echo "no log must print nothing" >&2; exit 1; }
[ "$(FORGE_TEST_SKIP_LOG= ci/skips.sh --json)" = '[]' ] || { echo "no log must report []" >&2; exit 1; }
[ "$(FORGE_TEST_SKIP_LOG=$work/absent ci/skips.sh --json)" = '[]' ] || { echo "a missing log must report []" >&2; exit 1; }

# Every declared name is a test that exists. The name is <crate>::<libtest
# name>, so the last segment is the function.
list=ci/skips.tsv
if [ "${DEFEAT:-}" = 1 ]; then
  list=$work/skips.tsv
  { cat ci/skips.tsv; printf 'binary::no_such_module::no_such_test\tbogus\n'; } >"$list"
fi
entries=0
while IFS=$'\t' read -r id reason; do
  case "$id" in '' | '#'*) continue ;; esac
  [ -n "$reason" ] || { echo "no reason for $id" >&2; exit 1; }
  name=${id##*::}
  grep -rqE --include='*.rs' --exclude-dir=target "fn $name\(" . ||
    { echo "the skip list names a missing test: $id" >&2; exit 1; }
  entries=$((entries + 1))
done <"$list"
[ "$entries" -gt 0 ] || { echo "the skip list is empty" >&2; exit 1; }
echo "skips selftest: OK ($entries declared skips)"
