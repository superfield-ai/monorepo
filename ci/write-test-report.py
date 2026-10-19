#!/usr/bin/env python3
"""Turn a `cargo test` log into forgectl's CI test report.

forgectl hands the CI command a path in FORGECTL_CI_REPORT. Whatever JSON the
command writes there, `{"collected": N, "executed": M}`, becomes the test
counts on the CI record. This script sums every libtest summary line in the
log, such as

    test result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out

collected is passed + failed + ignored. executed is passed + failed, so an
#[ignore]d test is counted as collected and never as executed.

Usage: write-test-report.py [--checks N] LOG. Prints the counts. Writes the
report when FORGECTL_CI_REPORT is set. Exits non-zero when the log shows no
executed test, because a test step that ran nothing is not evidence.

In the docker_api lane (FORGE_DOCKER_API_CHILD set) the report also carries
`not_run`, the tests ci/not-run-in-ci.tsv names with their reasons.

`--checks N` adds N document checks to both counts. The `docs` mode of
scripts/ci-gates.sh passes the number of checks it ran. Each check is a script
or selftest that exited 0, so it counts as collected and as executed.
"""

import json
import os
import re
import subprocess
import sys

SUMMARY = re.compile(
    r"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out"
)


def counts(lines):
    passed = failed = ignored = binaries = 0
    for line in lines:
        m = SUMMARY.match(line.strip())
        if m:
            binaries += 1
            passed += int(m.group(1))
            failed += int(m.group(2))
            ignored += int(m.group(3))
    return {
        "collected": passed + failed + ignored,
        "executed": passed + failed,
        "passed": passed,
        "failed": failed,
        "ignored": ignored,
        "binaries": binaries,
    }


def add_checks(c, checks):
    c = dict(c)
    c["checks"] = checks
    c["collected"] += checks
    c["executed"] += checks
    return c


def not_run():
    """The tests the docker_api lane does not run, from ci/not-run-in-ci.sh (empty outside the lane)."""
    script = os.path.join(os.path.dirname(os.path.abspath(__file__)), "not-run-in-ci.sh")
    return json.loads(subprocess.run(["sh", script, "--json"], check=True, capture_output=True, text=True).stdout)


def main():
    if len(sys.argv) == 2 and sys.argv[1] == "--selftest":
        sample = [
            "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.1s",
            "noise",
            "  test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 4 filtered out",
        ]
        got = counts(sample)
        want = {"collected": 7, "executed": 6, "passed": 5, "failed": 1, "ignored": 1, "binaries": 2}
        assert got == want, got
        assert counts(["running 0 tests"])["executed"] == 0
        with_checks = add_checks(got, 4)
        assert (with_checks["collected"], with_checks["executed"], with_checks["checks"]) == (11, 10, 4)
        assert got["collected"] == 7, "add_checks must not change its input"
        os.environ.pop("FORGE_DOCKER_API_CHILD", None)
        assert not_run() == []
        os.environ["FORGE_DOCKER_API_CHILD"] = "65534:65534"
        listed = not_run()
        assert listed and all(t["test"] and t["reason"] for t in listed), listed
        print("write-test-report selftest: OK")
        return 0
    args = sys.argv[1:]
    if len(args) == 2 and args[0] == "--checks-only" and args[1].isdigit() and int(args[1]) > 0:
        # A feature run whose change reaches no tested package (ci/affected-packages.py). The file checks it ran are
        # the whole evidence, and the report says so. No test log is read, so a run with tests cannot use this.
        n = int(args[1])
        print(f"report: {n} file checks, no test package reached by this change")
        report = os.environ.get("FORGECTL_CI_REPORT")
        if report:
            with open(report, "w", encoding="utf-8") as f:
                json.dump({"collected": n, "executed": n}, f)
                f.write("\n")
            print(f"wrote {report}")
        return 0
    checks = 0
    if len(args) == 3 and args[0] == "--checks" and args[1].isdigit():
        checks = int(args[1])
        args = args[2:]
    if len(args) != 1:
        print("usage: write-test-report.py [--checks N] LOG | --selftest", file=sys.stderr)
        return 2
    with open(args[0], encoding="utf-8", errors="replace") as f:
        c = counts(f)
    print(
        "tests: {collected} collected, {executed} executed ({passed} passed, {failed} failed), "
        "{ignored} ignored, across {binaries} test binaries".format(**c)
    )
    if c["executed"] == 0:
        print("write-test-report: the log shows no executed test", file=sys.stderr)
        return 1
    if checks:
        c = add_checks(c, checks)
        print(
            "report: {checks} document checks plus the tests above, "
            "{collected} collected, {executed} executed".format(**c)
        )
    skipped = not_run()
    for t in skipped:
        print(f"not run in CI: {t['test']} ({t['reason']})")
    report = os.environ.get("FORGECTL_CI_REPORT")
    if report:
        with open(report, "w", encoding="utf-8") as f:
            doc = {"collected": c["collected"], "executed": c["executed"]}
            if skipped:
                doc["not_run"] = skipped
            json.dump(doc, f)
            f.write("\n")
        print(f"wrote {report}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
