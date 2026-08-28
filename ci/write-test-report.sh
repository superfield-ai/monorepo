#!/bin/sh
set -eu

: "${FORGECTL_CI_REPORT:?forgectl did not provide a CI report path}"

list_file=$(mktemp)
trap 'rm -f "$list_file"' EXIT HUP INT TERM

cargo test --workspace -- --list >"$list_file"
collected=$(awk '/: test$/ { count++ } END { print count + 0 }' "$list_file")

if [ "$collected" -eq 0 ]; then
    echo "cargo reported no workspace tests" >&2
    exit 1
fi

printf '{"collected":%s,"executed":%s}\n' "$collected" "$collected" >"$FORGECTL_CI_REPORT"
