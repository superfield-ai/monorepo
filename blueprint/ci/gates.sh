#!/usr/bin/env bash
# Blueprint's gates in one command. The monorepo's scripts/ci-gates.sh runs this as a step of every
# mode, and its `blueprint` mode is the command of the `blueprint` CI profile (`blueprint-import-ci-lane`).
#
#   rule files parse, rule records have the required fields (validate_rules.ts)
#   no retired term in normative rule text (validate_rules.ts check 8)
#   the unit tests under tests/: retired terms, rule paths, the deterministic evaluator, the evaluation harness,
#   the engine's adapters (tests/engine.test.ts) and the engine against the frozen baselines
#   the tools match the retired Python tools byte for byte (tests/parity.test.ts)
#   graph.yaml is up to date (regenerated in a scratch copy and compared)
#
# The tools run with bun (blueprint-tooling-to-bun-typescript). Their one dependency, `yaml`, resolves from
# blueprint/node_modules (`bun install --frozen-lockfile` here) or, in the CI image, from NODE_PATH
# (/opt/blueprint-tooling/node_modules). --no-install keeps bun from fetching it: the CI job has no egress, and a
# missing package fails by name.
# The test counts reach forgectl through FORGECTL_CI_REPORT (ci/report.ts), which fails on any skipped test.
set -euo pipefail

cd "$(dirname "$0")/.."
here=$PWD
log=$(mktemp)
scratch=$(mktemp -d)
linked=""
cleanup() {
    rm -rf "$log" "$scratch"
    if [ -n "$linked" ]; then rm -f "$here/node_modules"; fi
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$1"; }

# `bun test` ignores NODE_PATH (bun 1.3.14 and 1.4.4), so with no node_modules here the gate links the first
# NODE_PATH entry that holds `yaml` as node_modules for the run, and removes the link when it ends.
if [ ! -e node_modules ]; then
    IFS=: read -r -a entries <<<"${NODE_PATH:-}"
    for entry in "${entries[@]}"; do
        if [ -n "$entry" ] && [ -f "$entry/yaml/package.json" ]; then
            ln -s "$entry" node_modules
            linked=1
            break
        fi
    done
fi
export NODE_PATH="$here/node_modules${NODE_PATH:+:$NODE_PATH}"

if ! bun --no-install -e 'await import("yaml")' >/dev/null 2>&1; then
    echo "blueprint: the yaml package does not resolve. Run 'bun install --frozen-lockfile' in blueprint/," >&2
    echo "or put the CI image's /opt/blueprint-tooling/node_modules on NODE_PATH." >&2
    exit 1
fi

step "rule validation"
bun --no-install validate_rules.ts 2>&1 | tee -a "$log"

step "unit tests"
# bun ends a test after 5 s by default. A test that starts a tool took 5.2 s on a host at load 55 and failed the gate.
bun test --no-install --timeout 60000 ./tests 2>&1 | tee -a "$log"

step "graph drift"
cp -r rules generate_graph.ts tooling "$scratch"/
(cd "$scratch" && bun --no-install generate_graph.ts)
if ! diff -q rules/graph.yaml "$scratch/rules/graph.yaml" >/dev/null; then
    echo "rules/graph.yaml is out of date. Run 'bun generate_graph.ts' and commit the result." >&2
    exit 1
fi
echo "graph.yaml is up to date"

step "test report"
bun --no-install ci/report.ts "$log"

printf '\nci-gates (blueprint): OK\n'
