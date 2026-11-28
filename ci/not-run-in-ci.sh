#!/bin/sh
# Print the tests that do not run in the docker_api CI lane, with reasons.
#   (no argument)  one "not run in CI: <test> (<reason>)" line each, for the run log
#   --json         a JSON array of {"test","reason"} for the CI report
#   --skip-args    one "--skip <name>" pair per line, for `cargo test -- --exact`
# The name --skip-args emits is everything after the file, so a test inside a
# crate's own source carries its module path (`docker_api::job_networks_tests::
# a_job_...`). `--exact` makes libtest match a skip in full, not by substring,
# so a bare function name would skip nothing there and the test would run.
# Outside the lane (FORGE_DOCKER_API_CHILD unset) it prints nothing and an empty
# array, because there those tests run.
# A row whose third column is `hand` names a test that a hand run in the CI
# image cannot run (ci/not-run-in-ci.tsv). The lane starts it, so it is never
# printed, reported or skipped here.
set -eu
list="$(dirname "$0")/not-run-in-ci.tsv"
mode=${1:-lines}
if [ -z "${FORGE_DOCKER_API_CHILD:-}" ]; then
    [ "$mode" = "--json" ] && printf '[]'
    exit 0
fi
grep -v '^#' "$list" | awk -F '\t' -v mode="$mode" '
    function esc(s) { gsub(/\\/, "\\\\", s); gsub(/"/, "\\\"", s); return s }
    NF >= 2 && $3 != "hand" {
        libtest = $1
        sub(/^.*\.rs::/, "", libtest)
        if (mode == "--json") { out = out sep "{\"test\":\"" esc($1) "\",\"reason\":\"" esc($2) "\"}"; sep = "," }
        else if (mode == "--skip-args") { print "--skip"; print libtest }
        else print "not run in CI: " $1 " (" $2 ")"
    }
    END { if (mode == "--json") printf "[%s]", out }'
