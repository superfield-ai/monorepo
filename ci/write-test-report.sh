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
not_run=$("$here/not-run-in-ci.sh" --json)
# `ci-report-counts-skips`: the tests that skipped at run time, each by name
# with its reason. They passed without running, so executed does not count
# them. The report is written first, then the gate: a skip not declared in
# ci/skips.tsv fails the run here, by name.
ran_skipped=$("$here/skips.sh" --json)
ran_skips=$(printf '%s' "$ran_skipped" | grep -o '"test":' | wc -l)
executed=$((executed - ran_skips))
if [ "$executed" -lt 0 ]; then
    executed=0
fi
a=${not_run#[}
a=${a%]}
b=${ran_skipped#[}
b=${b%]}
skipped="[$a${a:+${b:+,}}$b]"
printf '{"collected":%s,"executed":%s,"skipped":%s}\n' "$collected" "$executed" "$skipped" >"$FORGECTL_CI_REPORT"

# `e2e-case-record-out-of-repo-root`: contextctl's continuation e2e test
# records every case it executed, with the deployment it ran in, in the file
# $CONTEXTCTL_E2E_CASE_RECORD names — under the run's build directory, which
# is ephemeral, and never in the checkout (an untracked file there dirties a
# worktree before a merge). libtest keeps a *failing* test's output, so a red
# run already names its cases in the log; this is how a green one does.
# Printed before the skip gate below, which can exit nonzero.
record=${CONTEXTCTL_E2E_CASE_RECORD:-}
if [ -n "$record" ] && [ -f "$record" ]; then
    echo "continuation_e2e executed cases:"
    cat "$record"
fi

# `ctx-continuation-evaluation`: the coding evaluation's published record, for
# the same reason and under the same rule — the preregistered terms, the
# native and maintained-handoff baselines, the losses, the regressions, the
# total recovery effort and the measured release decision.
record=${CONTEXTCTL_CODING_EVAL_RECORD:-}
if [ -n "$record" ] && [ -f "$record" ]; then
    echo "coding evaluation record:"
    cat "$record"
fi

"$here/skips.sh"
