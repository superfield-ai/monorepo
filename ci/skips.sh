#!/bin/sh
# The tests that skipped at run time in this CI run, and the gate on them
# (ctl's `ci-report-counts-skips`, folded into this gate by
# `ctl-import-ci-lane`). A test that cannot run here calls
# `forge_test_skip::skipping!`, which appends "<test><TAB><reason>" to the
# file $FORGE_TEST_SKIP_LOG names. Without this gate libtest discards a
# passing test's stderr, so a whole class of tests can stop running with no
# trace in a green run.
# With no argument: one "skipped: <test> (<reason>)" line each, for the run
# log, and exit 1 naming every skip not declared in ci/skips.tsv. With
# --json: a JSON array of {"test","reason"} for the CI report
# (ci/write-test-report.py).
# A third column `hand` marks a test that called `not_run_without!`: its row is in
# ci/not-run-in-ci.tsv with `hand`, which ci/not-run-in-ci-selftest.sh checks, so
# this gate prints and reports it and does not need a ci/skips.tsv row for it
# (`self-skipping-tests-declared-everywhere`).
# No log (the variable unset or the file absent): nothing skipped.
#
# The gate also reads the open flake audits beside ci/skips.tsv
# (`ci-flake-audit-and-recheck-log`): forgectl hands them to the run in
# FORGECTL_FLAKE_AUDITS, never in this tree. In the lines mode each test a
# flake audit skips provisionally is printed with its reason, and the gate
# fails the day after an open audit's expiry (ci/flake-audits.py --gate).
# Those tests never start, so they are not in the run-time log and the
# --json list leaves them out: ci/write-test-report.py reports them under
# `skipped` with the class `flaky` (ci/flake-audits.py --json).
set -eu
here=$(dirname "$0")
declared="${FORGE_TEST_SKIPS_DECLARED:-$here/skips.tsv}"
mode=${1:-lines}
log=${FORGE_TEST_SKIP_LOG:-}
status=0
if [ -z "$log" ] || [ ! -f "$log" ]; then
    [ "$mode" = "--json" ] && printf '[]' && exit 0
else
sort -u "$log" | awk -F '\t' -v mode="$mode" -v declared="$declared" '
    function esc(s) { gsub(/\\/, "\\\\", s); gsub(/"/, "\\\"", s); return s }
    BEGIN {
        while ((getline line < declared) > 0) {
            if (line ~ /^#/) continue
            split(line, f, "\t")
            if (f[2] != "") ok[f[1]] = 1
        }
    }
    NF >= 2 {
        if (mode == "--json") { out = out sep "{\"test\":\"" esc($1) "\",\"reason\":\"" esc($2) "\"}"; sep = "," }
        else {
            print "skipped: " $1 " (" $2 ")"
            if ($3 != "hand" && !($1 in ok)) { bad = bad "\n  " $1 " (" $2 ")"; n++ }
        }
    }
    END {
        if (mode == "--json") printf "[%s]", out
        else if (n > 0) {
            printf "%d test(s) skipped without a declaration in %s, by name with a reason:%s\n", n, declared, bad > "/dev/stderr"
            exit 1
        }
    }' || status=$?
fi
if [ "$mode" != "--json" ]; then
    python3 "$here/flake-audits.py" --gate || status=1
fi
exit "$status"
