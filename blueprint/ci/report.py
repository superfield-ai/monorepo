#!/usr/bin/env python3
"""Turn the gate log into forgectl's CI test report.

forgectl hands the CI command a path in FORGECTL_CI_REPORT. Whatever JSON the command
writes there, {"collected": N, "executed": M}, becomes the test counts on the CI record.
This script counts the PASS lines of validate_rules.py and the tests unittest ran
("Ran N tests"). Both count as collected and executed. It exits non-zero when nothing ran,
because a gate that ran nothing is not evidence, and when a test skipped, because a skip no plan
feature tracks is not allowed (docs/engineering-strategy.md, "Rules that keep the loop honest").

Usage: report.py LOG
"""
import json
import os
import re
import sys


def counts(text):
    checks = len(re.findall(r"^\s+PASS: ", text, re.M))
    tests = sum(int(n) for n in re.findall(r"^Ran (\d+) tests? in ", text, re.M))
    # unittest prints "OK (skipped=N)" and counts a skipped test in "Ran N tests". A skip is not
    # an executed test, so it is subtracted, and main() refuses the report.
    skipped = sum(int(n) for n in re.findall(r"skipped=(\d+)", text))
    return {
        "collected": checks + tests,
        "executed": checks + tests - skipped,
        "checks": checks,
        "tests": tests,
        "skipped": skipped,
    }


def report_target(path):
    """Where to write the CI report. forgectl names the path under the live worktree. A CI step that runs in a
    private clone of the commit (flowd `run-ci-private-clone`) cannot see that directory: write the same file
    name at the clone's top, where flowd copies it back from. A path whose directory exists is used as given."""
    if os.path.isdir(os.path.dirname(path) or "."):
        return path
    top = os.getcwd()
    while not os.path.exists(os.path.join(top, ".git")) and os.path.dirname(top) != top:
        top = os.path.dirname(top)
    if not os.path.exists(os.path.join(top, ".git")):
        top = os.getcwd()
    return os.path.join(top, os.path.basename(path))


def main():
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    with open(sys.argv[1]) as fh:
        c = counts(fh.read())
    print(f"checks: {c['checks']} passed, tests: {c['tests']} ran, {c['skipped']} skipped")
    if c["skipped"]:
        print("a test skipped: no plan feature tracks a skip here, so the gate fails", file=sys.stderr)
        return 1
    if c["executed"] == 0:
        print("the log shows no executed check or test", file=sys.stderr)
        return 1
    path = os.environ.get("FORGECTL_CI_REPORT")
    if path:
        path = report_target(path)
        with open(path, "w") as fh:
            json.dump({"collected": c["collected"], "executed": c["executed"]}, fh)
        print(f"wrote {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
