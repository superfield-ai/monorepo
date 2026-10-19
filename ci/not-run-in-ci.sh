#!/bin/sh
# Print the tests that do not run in the docker_api CI lane, with reasons.
#   (no argument)  one "not run in CI: <test> (<reason>)" line each, for the run log
#   --json         a JSON array of {"test","reason"} for the CI report
#   --skip-args    one "--skip <name>" pair per line, for `cargo test -- --exact`
# Outside the lane (FORGE_DOCKER_API_CHILD unset) it prints nothing and an empty
# array, because there those tests run.
set -eu
list="$(dirname "$0")/not-run-in-ci.tsv"
mode=${1:-lines}
if [ -z "${FORGE_DOCKER_API_CHILD:-}" ]; then
    [ "$mode" = "--json" ] && printf '[]'
    exit 0
fi
grep -v '^#' "$list" | awk -F '\t' -v mode="$mode" '
    function esc(s) { gsub(/\\/, "\\\\", s); gsub(/"/, "\\\"", s); return s }
    NF >= 2 {
        n = split($1, p, "::")
        if (mode == "--json") { out = out sep "{\"test\":\"" esc($1) "\",\"reason\":\"" esc($2) "\"}"; sep = "," }
        else if (mode == "--skip-args") { print "--skip"; print p[n] }
        else print "not run in CI: " $1 " (" $2 ")"
    }
    END { if (mode == "--json") printf "[%s]", out }'
