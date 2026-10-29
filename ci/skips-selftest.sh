#!/bin/bash
# Checks the run-time skip gate (ci/skips.sh and ci/skips.tsv), folded in from
# ctl by `ctl-import-ci-lane`:
#   - a declared skip is named with its reason in the run log and the report,
#     and the same test skipping twice is one entry;
#   - an undeclared skip fails the gate by name, and a name with no reason is
#     not a declaration (the gate's own defeat run);
#   - no skip log means nothing skipped;
#   - every name ci/skips.tsv declares is a test that exists;
#   - an open flake audit (`ci-flake-audit-and-recheck-log`), read from
#     FORGECTL_FLAKE_AUDITS beside ci/skips.tsv: the banner names it with its
#     age, owner, expiry and recheck-log length, only a skip in force becomes a
#     `--skip` and a report entry with the class `flaky`, and the gate fails the
#     day after its expiry.
# Defeat runs: DEFEAT=1 adds a bogus declaration, and DEFEAT=flake replaces the
# audit gate with one that never fails; this must then fail.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d "${TMPDIR:-$HOME/tmp}/skips-selftest.XXXXXX")
trap 'rm -rf "$work"' EXIT
unset FORGECTL_FLAKE_AUDITS FLAKE_AUDIT_TODAY CI_SELECTION_RECORD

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

# An open flake audit. `skip` is true only for an audit graded flaky whose skip
# is in force; the second is still being graded, so its test stays required.
audits='[{"id":"store-lock","test":"binary::store_lock::two_writers","libtest":"store_lock::two_writers","package":"forgectl","owner":"repair-store-lock","state":"skipped","opened":"2026-10-25","age_days":3,"expires":"2026-11-08","recheck_log":2,"skip":true},{"id":"pending","test":"melt::a::b","libtest":"a::b","package":"melt-runtime","owner":"repair-b","state":"grading","opened":"2026-10-28","age_days":0,"expires":"2026-11-11","recheck_log":0,"skip":false}]'
gate=ci/skips.sh
if [ "${DEFEAT:-}" = flake ]; then
  mkdir -p "$work/ci"
  cp ci/skips.sh ci/skips.tsv "$work/ci/"
  printf '#!/usr/bin/env python3\n' >"$work/ci/flake-audits.py"
  gate=$work/ci/skips.sh
fi
flake() { FORGECTL_FLAKE_AUDITS="$audits" FLAKE_AUDIT_TODAY="$1" python3 ci/flake-audits.py "$2"; }
got=$(flake 2026-10-28 --banner)
case "$got" in
  *"flake audits: 2 open, 1 provisional skip(s) in force"*"flake audit store-lock: binary::store_lock::two_writers [skipped] age 3d, owner repair-store-lock, expires 2026-11-08, recheck log 2 -- SKIPPED in this run"*"flake audit pending: melt::a::b [grading] age 0d, owner repair-b, expires 2026-11-11, recheck log 0") ;;
  *) echo "the banner does not name each open audit with its age, owner, expiry and log: $got" >&2; exit 1 ;;
esac
[ "$(FORGECTL_FLAKE_AUDITS= python3 ci/flake-audits.py --banner)" = "flake audits: none open (FORGECTL_FLAKE_AUDITS not set by forgectl)" ] ||
  { echo "a run with no audits must say so" >&2; exit 1; }
[ "$(flake 2026-10-28 --skip-args | tr '\n' ' ')" = "--skip store_lock::two_writers " ] ||
  { echo "only the skip in force is skipped: $(flake 2026-10-28 --skip-args)" >&2; exit 1; }
flake 2026-10-28 --json |
  python3 -c 'import json,sys; d=json.load(sys.stdin); assert [(e["test"],e["class"]) for e in d]==[("binary::store_lock::two_writers","flaky")], d; assert d[0]["reason"].startswith("flaky: provisional skip under flake audit store-lock"), d'
printf '{"mode":"scoped","packages":[{"name":"melt","selected":true,"reason":"x"},{"name":"forgectl","selected":false,"reason":"y"}]}' >"$work/sel.json"
[ "$(CI_SELECTION_RECORD=$work/sel.json flake 2026-10-28 --json)" = '[]' ] ||
  { echo "a test whose package the run did not select is not reported skipped" >&2; exit 1; }
# The skip gate reads the audits beside ci/skips.tsv: the skip is printed by name, with its reason.
got=$(FORGECTL_FLAKE_AUDITS="$audits" FLAKE_AUDIT_TODAY=2026-11-08 FORGE_TEST_SKIP_LOG= "$gate")
case "$got" in
  "skipped: binary::store_lock::two_writers (flaky: provisional skip under flake audit store-lock"*) ;;
  *) echo "the skip gate does not name the flaky skip: $got" >&2; exit 1 ;;
esac
# The day after the expiry the gate fails, naming the audit; the run-time skip log is not needed for that.
if err=$(FORGECTL_FLAKE_AUDITS="$audits" FLAKE_AUDIT_TODAY=2026-11-09 FORGE_TEST_SKIP_LOG= "$gate" 2>&1 >/dev/null); then
  echo "an expired flake audit passed the skip gate" >&2; exit 1
fi
case "$err" in
  *"1 flake audit(s) past their expiry"*"flake audit store-lock"*"(EXPIRED)"*) ;;
  *) echo "the expiry refusal does not name the audit: $err" >&2; exit 1 ;;
esac
# A value that is not forgectl's JSON is refused, never read as no audit.
if FORGECTL_FLAKE_AUDITS='not json' python3 ci/flake-audits.py --banner >/dev/null 2>&1; then
  echo "a malformed audit hand-off passed" >&2; exit 1
fi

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
