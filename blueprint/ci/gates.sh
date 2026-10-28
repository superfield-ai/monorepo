#!/usr/bin/env bash
# Blueprint's gates in one command. The monorepo's scripts/ci-gates.sh runs this as a step of every
# mode, and its `blueprint` mode is the command of the `blueprint` CI profile (`blueprint-import-ci-lane`).
#
#   rule files parse, rule records have the required fields (validate_rules.py)
#   no retired term in normative rule text (validate_rules.py check 8)
#   the unit tests under tests/: retired terms, rule paths, the deterministic evaluator
#   graph.yaml is up to date (regenerated in a scratch copy and compared)
#
# The test counts reach forgectl through FORGECTL_CI_REPORT (ci/report.py).
set -euo pipefail

cd "$(dirname "$0")/.."
log=$(mktemp)
scratch=$(mktemp -d)
trap 'rm -rf "$log" "$scratch"' EXIT

step() { printf '\n== %s\n' "$1"; }

step "rule validation"
python3 validate_rules.py 2>&1 | tee -a "$log"

step "retired terms tests"
python3 -m unittest discover -s tests 2>&1 | tee -a "$log"

step "graph drift"
cp -r rules generate_graph.py "$scratch"/
(cd "$scratch" && python3 generate_graph.py)
if ! diff -q rules/graph.yaml "$scratch/rules/graph.yaml" >/dev/null; then
    echo "rules/graph.yaml is out of date. Run 'python3 generate_graph.py' and commit the result." >&2
    exit 1
fi
echo "graph.yaml is up to date"

step "test report"
python3 ci/report.py "$log"

printf '\nci-gates (blueprint): OK\n'
