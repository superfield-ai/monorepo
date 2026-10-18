#!/bin/bash
# Checks the not-run list: every listed test exists as a #[test] fn in its file,
# the lane prints every entry in all three modes, and outside the lane it prints
# none. A defeat run: set DEFEAT=1 to add a bogus entry and see this fail.
set -euo pipefail
cd "$(dirname "$0")/.."
list=ci/not-run-in-ci.tsv
[ "${DEFEAT:-}" = 1 ] && list=$(mktemp -p "$HOME/tmp") && { cat ci/not-run-in-ci.tsv; printf 'melt/crates/melt-runtime/tests/launcher.rs::no_such_test\tbogus\n'; } >"$list"
entries=0
while IFS=$'\t' read -r id reason; do
  case "$id" in '' | '#'*) continue ;; esac
  file=${id%%::*}
  name=${id##*::}
  [ -n "$reason" ] || { echo "no reason for $id" >&2; exit 1; }
  grep -A3 '#\[test\]' "$file" | grep -q "fn $name(" || { echo "not-run list names a missing test: $id" >&2; exit 1; }
  entries=$((entries + 1))
done <"$list"
[ "$entries" -gt 0 ] || { echo "the not-run list is empty" >&2; exit 1; }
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
echo "not-run-in-ci selftest: OK ($entries tests)"
