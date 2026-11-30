#!/bin/bash
# Checks the not-run list: every listed test exists as a #[test] fn in its file,
# the lane prints every entry of its own in all three modes and no `hand` entry,
# and outside the lane it prints none. A `hand` entry's test calls
# forge_test_skip::not_run_without!, and every ctl or fastenv test that calls a not_run_without! has a row.
# A defeat run: set DEFEAT=1 to add a bogus entry and see this fail.
set -euo pipefail
cd "$(dirname "$0")/.."
list=ci/not-run-in-ci.tsv
unset NOT_RUN_ALSO
# DEFEAT=1 adds a test that does not exist, DEFEAT=2 adds a plain fn that carries no test attribute, DEFEAT=3 adds
# a `hand` row for a test with no guard, DEFEAT=4 drops the rows of a guarded test, DEFEAT=5 of a fastenv one.
if [ -n "${DEFEAT:-}" ]; then
  list=$(mktemp -p "$HOME/tmp")
  case "$DEFEAT" in
    1) { cat ci/not-run-in-ci.tsv; printf 'melt/crates/melt-runtime/tests/launcher.rs::no_such_test\tbogus\n'; } >"$list" ;;
    2) { cat ci/not-run-in-ci.tsv; printf 'crates/sharp/tests/sandbox_launcher.rs::through_the_launcher\tbogus\n'; } >"$list" ;;
    3) { cat ci/not-run-in-ci.tsv; printf 'ctl/crates/test-skip/src/lib.rs::tests::each_skip_is_one_line_of_test_and_reason\tbogus\thand\n'; } >"$list" ;;
    4) grep -v '::startup_closes_inherited_fds' ci/not-run-in-ci.tsv >"$list" ;;
    5) grep -v '::a_pid_inside_the_job_cgroup_root_is_refused_by_name' ci/not-run-in-ci.tsv >"$list" ;;
    *) echo "unknown DEFEAT=$DEFEAT" >&2; exit 2 ;;
  esac
fi
# Each test of a file that calls not_run_without!, one name per line.
guarded() {
  awk '
    /^[[:space:]]*#\[([A-Za-z0-9_]+::)*test([](]|[[:space:]]*\()/ { armed = 1; next }
    /^[[:space:]]*(#|\/\/|$)/ { next }
    {
      if (armed && match($0, /fn [A-Za-z0-9_]+/)) name = substr($0, RSTART + 3, RLENGTH - 3)
      armed = 0
      if (index($0, "forge_test_skip::not_run_without!(") || index($0, "crate::not_run_without!(")) print name
    }' "$1" | sort -u
}
entries=0
hand=0
while IFS=$'\t' read -r id reason lanes; do
  case "$id" in '' | '#'*) continue ;; esac
  file=${id%%::*}
  name=${id##*::}
  [ -n "$reason" ] || { echo "no reason for $id" >&2; exit 1; }
  # A test attribute (#[test], #[tokio::test], #[tokio::test(flavor = ..)]) must precede `fn name(`,
  # with only more attributes, comments, or blank lines between. The checker reads source and never
  # runs cargo, so a test behind a cargo feature (sharp's non-selection-verbs) is seen the same way.
  awk -v name="$name" '
    /^[[:space:]]*#\[([A-Za-z0-9_]+::)*test([](]|[[:space:]]*\()/ { armed = 1; next }
    /^[[:space:]]*(#|\/\/|$)/ { next }
    { if (armed && $0 ~ "^[[:space:]]*(pub[[:space:]]+)?(async[[:space:]]+)?fn[[:space:]]+" name "[[:space:](<]") found = 1; armed = 0 }
    END { exit !found }' "$file" || { echo "not-run list names a missing test: $id" >&2; exit 1; }
  case "$lanes" in
    '') entries=$((entries + 1)) ;;
    hand)
      guarded "$file" | grep -qx "$name" || { echo "hand row whose test does not call not_run_without!: $id" >&2; exit 1; }
      hand=$((hand + 1))
      ;;
    *) echo "unknown third column '$lanes' for $id" >&2; exit 1 ;;
  esac
done <"$list"
[ "$entries" -gt 0 ] || { echo "the not-run list is empty" >&2; exit 1; }
# The other direction: a guarded test with no row would go unrun unseen. forge-test-skip's own fixture is the
# macro's self-test.
while IFS= read -r file; do
  while IFS= read -r name; do
    [ "$name" = a_not_run_fixture ] && continue
    awk -F '\t' -v file="$file::" -v name="$name" '
      index($1, file) == 1 { n = split($1, part, "::"); if (part[n] == name) found = 1 }
      END { exit !found }' "$list" || { echo "$file::$name calls not_run_without! and has no row" >&2; exit 1; }
  done < <(guarded "$file")
done < <(git grep -l --untracked 'not_run_without!(' -- 'ctl/*.rs' 'crates/fastenv/*.rs')
[ "$list" = ci/not-run-in-ci.tsv ] || rm -f "$list"
lane=$(FORGE_DOCKER_API_CHILD=65534:65534 ci/not-run-in-ci.sh | wc -l)
[ "$lane" -eq "$entries" ] || { echo "lane lists $lane of $entries" >&2; exit 1; }
skips=$(FORGE_DOCKER_API_CHILD=65534:65534 ci/not-run-in-ci.sh --skip-args | grep -c '^--skip$')
[ "$skips" -eq "$entries" ] || { echo "lane skips $skips of $entries" >&2; exit 1; }
json=$(FORGE_DOCKER_API_CHILD=65534:65534 ci/not-run-in-ci.sh --json | python3 -c 'import json,sys; print(len(json.load(sys.stdin)))')
[ "$json" -eq "$entries" ] || { echo "lane reports $json of $entries" >&2; exit 1; }
# The job itself runs in the lane, so "outside" must unset the marker it inherits.
[ -z "$(env -u FORGE_DOCKER_API_CHILD ci/not-run-in-ci.sh)" ] || { echo "outside the lane the list must be empty" >&2; exit 1; }
[ "$(env -u FORGE_DOCKER_API_CHILD ci/not-run-in-ci.sh --json)" = '[]' ] || { echo "outside the lane the report must be []" >&2; exit 1; }
# NOT_RUN_ALSO names the one row the docs mode of scripts/ci-gates.sh leaves out. Outside the lane the script prints
# that row alone, in the lane it prints the whole list, and a name with no row is refused.
also=$(sed -n 's/^  docs_not_run=//p' scripts/ci-gates.sh)
[ -n "$also" ] || { echo "scripts/ci-gates.sh names no docs_not_run row" >&2; exit 1; }
alone() { env -u FORGE_DOCKER_API_CHILD NOT_RUN_ALSO="$also" ci/not-run-in-ci.sh "$@"; }
[ "$(alone | wc -l)" -eq 1 ] || { echo "outside the lane the docs mode row must be printed alone" >&2; exit 1; }
[ "$(alone --skip-args)" = "$(printf -- '--skip\n%s' "${also##*.rs::}")" ] || { echo "the docs mode row must skip its one test" >&2; exit 1; }
reported=$(alone --json)
if [[ $reported != "[{\"test\":\"$also\",\"reason\":\""*"\"}]" ]] || [ "$(grep -o '"test":' <<<"$reported" | wc -l)" -ne 1 ]; then
  echo "outside the lane the report must list the docs mode row alone, not: $reported" >&2
  exit 1
fi
whole=$(FORGE_DOCKER_API_CHILD=65534:65534 NOT_RUN_ALSO="$also" ci/not-run-in-ci.sh | wc -l)
[ "$whole" -eq "$entries" ] || { echo "in the lane the docs mode lists $whole of $entries" >&2; exit 1; }
if env -u FORGE_DOCKER_API_CHILD NOT_RUN_ALSO=ci/no_such.rs::no_such_test ci/not-run-in-ci.sh >/dev/null 2>&1; then
  echo "a NOT_RUN_ALSO name with no row was accepted" >&2
  exit 1
fi
# Defeat runs, once, from the plain run: a missing test and a plain fn must each fail this check.
if [ -z "${DEFEAT:-}" ]; then
  for d in 1 2 3 4 5; do
    if DEFEAT=$d bash "$0" >/dev/null 2>&1; then echo "defeat $d was not caught" >&2; exit 1; fi
  done
fi
echo "not-run-in-ci selftest: OK ($entries tests the lane skips, $hand a hand run cannot run)"
