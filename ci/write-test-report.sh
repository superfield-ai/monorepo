#!/bin/sh
set -eu

: "${FORGECTL_CI_REPORT:?forgectl did not provide a CI report path}"

list_file=$(mktemp)
ignored_file=$(mktemp)
trap 'rm -f "$list_file" "$ignored_file"' EXIT HUP INT TERM

# `ci-docs-only-profile`: with no arguments this counts the whole workspace,
# as the full `ci.command` runs it. A light profile passes the selections it
# actually ran, one `cargo test` argument string per positional (word-split on
# purpose, e.g. "-p forgectl --test trunk_arbiter"), and only those are
# counted — a profile must never claim the workspace's tests as executed.
if [ "$#" -eq 0 ]; then
    set -- "--workspace"
fi
: >"$list_file"
: >"$ignored_file"
for selection in "$@"; do
    # shellcheck disable=SC2086
    cargo test $selection -- --list >>"$list_file"
    # shellcheck disable=SC2086
    cargo test $selection -- --list --ignored >>"$ignored_file"
done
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
ignored=$(awk '/: test$/ { count++ } END { print count + 0 }' "$ignored_file")

executed=$((collected - ignored))
if [ "$executed" -lt 0 ]; then
    executed=0
fi

# `ci-docker-test-lane`: the tests that do not run in the docker_api lane are
# named, with their reasons, in the log and in the report. Empty elsewhere.
here=$(dirname "$0")
"$here/not-run-in-ci.sh"
skipped=$("$here/not-run-in-ci.sh" --json)
# Every skipped test comes from the committed TSV. Keeping the full entries
# lets the gate name the test and reason, while the client counts them for
# show-feature/check-merge-ready.
printf '{"collected":%s,"executed":%s,"skipped":%s}\n' "$collected" "$executed" "$skipped" >"$FORGECTL_CI_REPORT"
