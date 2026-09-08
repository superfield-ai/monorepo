#!/bin/sh
set -eu

: "${FORGECTL_CI_REPORT:?forgectl did not provide a CI report path}"

list_file=$(mktemp)
ignored_file=$(mktemp)
trap 'rm -f "$list_file" "$ignored_file"' EXIT HUP INT TERM

cargo test --workspace -- --list >"$list_file"
collected=$(awk '/: test$/ { count++ } END { print count + 0 }' "$list_file")

if [ "$collected" -eq 0 ]; then
    echo "cargo reported no workspace tests" >&2
    exit 1
fi

# `--list --ignored` asks the same test binaries which of their tests are
# `#[ignore]`d, rather than which tests run: the harness's `--ignored` flag
# means "run only the ignored ones" for both a real run and `--list`, so this
# is the count of tests `cargo test --workspace` (no flags, earlier in the CI
# command) skipped rather than ran. Collected counts every test the harness
# knows about; executed must not claim credit for the ones it never ran.
cargo test --workspace -- --list --ignored >"$ignored_file"
ignored=$(awk '/: test$/ { count++ } END { print count + 0 }' "$ignored_file")

executed=$((collected - ignored))
if [ "$executed" -lt 0 ]; then
    executed=0
fi

printf '{"collected":%s,"executed":%s}\n' "$collected" "$executed" >"$FORGECTL_CI_REPORT"
