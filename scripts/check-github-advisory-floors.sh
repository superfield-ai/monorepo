#!/usr/bin/env bash
# check-github-advisory-floors.sh — every open GitHub dependency alert on a Rust crate has a floor.
#
# cargo audit sees only the RustSec database, so an advisory published only on GitHub needs a floor in
# ci/advisory-floors.toml. This lists the repository's open Dependabot alerts with `gh api` (read only) and fails,
# naming the crate, on an alert whose crate has no floor at or above the patched version. An alert with no patched
# version fails too, because no floor can answer it. An alert outside the Rust ecosystem has no crate: it is printed
# as not checked.
#
# Host only: it needs network and a `gh` login that may read the alerts. The CI lane has no network and does not run
# it. tests/github-advisory-floors-selftest.sh runs it on fixture alert lists, with a stand-in for `gh`.
#
# Run: bash scripts/check-github-advisory-floors.sh
set -euo pipefail

cd "$(dirname "$0")/.."

# python runs gh and reads its output: an alert wave is larger than one argument or environment string may be.
exec python3 - <<'PY'
import importlib.util
import json
import subprocess
import sys

sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("audit_gate", "scripts/check-cargo-audit.py")
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


def fail(message):
    print(f"FAIL  GitHub advisory floors: {message}", file=sys.stderr)
    sys.exit(1)


try:
    listed = subprocess.run(
        ["gh", "api", "--paginate", "repos/{owner}/{repo}/dependabot/alerts?state=open&per_page=100", "--jq", ".[]"],
        stdout=subprocess.PIPE, text=True)
except OSError as err:
    fail(f"gh api could not list the open dependency alerts: {err}")
if listed.returncode != 0:
    fail("gh api could not list the open dependency alerts")

try:
    with open(gate.FLOORS_FILE, encoding="utf-8") as fh:
        floors = gate.load_floors(fh.read())
    alerts = [json.loads(line) for line in listed.stdout.split("\n") if line.strip()]
    failures, checked, other = [], 0, 0
    for alert in alerts:
        package = alert["dependency"]["package"]
        name, advisory = package["name"], alert["security_advisory"]["ghsa_id"]
        if package["ecosystem"] != "rust":
            print(f"NOT CHECKED  {package['ecosystem']} package {name} ({advisory}): floors cover Rust crates only")
            other += 1
            continue
        checked += 1
        patched = (alert["security_vulnerability"].get("first_patched_version") or {}).get("identifier")
        if not patched:
            failures.append(f"{name} ({advisory}) has no patched version, so no floor answers it")
            continue
        want = gate.version_key(patched)
        if not any(crate == name and gate.version_key(floor) >= want for crate, floor, _ in floors):
            failures.append(f"{name} ({advisory}) has no floor at or above {patched} in {gate.FLOORS_FILE}")
except (OSError, ValueError, KeyError, TypeError, AttributeError, gate.GateError) as err:
    fail(f"cannot read the floors or the alert list: {err!r}")
if failures:
    fail("\n  ".join(failures))
print(f"PASS  GitHub advisory floors: {checked} open Rust alerts each have a floor, {other} other alerts not checked.")
PY
