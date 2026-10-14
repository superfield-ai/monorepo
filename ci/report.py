#!/usr/bin/env python3
"""Turn the gate log into forgectl's CI test report.

forgectl hands the CI command a path in FORGECTL_CI_REPORT. Whatever JSON the command
writes there, {"collected": N, "executed": M}, becomes the test counts on the CI record.
This script counts the PASS lines of validate_rules.py and the tests unittest ran
("Ran N tests"). Both count as collected and executed. It exits non-zero when nothing ran,
because a gate that ran nothing is not evidence.

Usage: report.py LOG
"""
import json
import os
import re
import sys


def counts(text):
    checks = len(re.findall(r"^\s+PASS: ", text, re.M))
    tests = sum(int(n) for n in re.findall(r"^Ran (\d+) tests? in ", text, re.M))
    return {"collected": checks + tests, "executed": checks + tests, "checks": checks, "tests": tests}


def main():
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    with open(sys.argv[1]) as fh:
        c = counts(fh.read())
    print(f"checks: {c['checks']} passed, tests: {c['tests']} passed")
    if c["executed"] == 0:
        print("the log shows no executed check or test", file=sys.stderr)
        return 1
    path = os.environ.get("FORGECTL_CI_REPORT")
    if path:
        with open(path, "w") as fh:
            json.dump({"collected": c["collected"], "executed": c["executed"]}, fh)
        print(f"wrote {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
