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
the tests ci/not-run-in-ci.tsv names with their reasons: the ones the lane
never starts.

A test that starts and returns early because a prerequisite is missing records
itself in FORGE_TEST_SKIP_LOG (ctl's forge_test_skip::skipping!, folded into
this gate by `ctl-import-ci-lane`). ci/skips.sh reads that log, and executed
does not count them, because they passed without running. The gate on an
undeclared skip is ci/skips.sh itself, run as its own step so a red gate still
leaves a report behind.

A test an open flake audit skips provisionally (`ci-flake-audit-and-recheck-log`)
never starts either: scripts/ci-gates.sh passes it to `cargo test --skip` from
ci/flake-audits.py, which reads the audits forgectl hands the run in
FORGECTL_FLAKE_AUDITS. The report lists it under `skipped` with the class
`flaky`, when this run selected its package, so a provisional skip is never
mistaken for coverage.

All three lists go into the report under the one key `skipped` (see SKIPPED_KEY).
forgectl has a single field for them, and `not_run` is its alias rather than a
second key, so a report that writes both spellings parses as nothing at all
and the run is refused for having no evidence.

The report carries one record per test binary under `per_check`
(`ci-infrastructure-failure-classes-and-per-check-outcomes`): the package, the
test binary, and its passed, failed and ignored counts, read from the
`Running ...` or `Doc-tests ...` line before each summary. The package comes
from `cargo metadata` (or the JSON file CI_CARGO_METADATA names), matched by
the binary's target name and source path; a binary it cannot match is
`unknown`. forgectl stores the records on the CI result and `show-feature`
prints the failing ones. scripts/ci-gates.sh writes the report before it
returns a failing test status, so a red run carries its failing checks.

It also prints the two records ctl's contextctl tests publish
(CONTEXTCTL_E2E_CASE_RECORD, CONTEXTCTL_CODING_EVAL_RECORD) into the run log:
they are written under the run's build directory, which is per-run, so a green
run keeps no copy unless the log does.

A test step scripts/ci-gates.sh reused from a proof of the identical tree and
image (gate-steps-reuse-proofs-for-identical-trees) ran no test in this run.
The file GATE_REUSED_COUNTS names holds one line per such step, "<collected>
<TAB> <executed> <TAB> <step> <TAB> <source log>", and those counts join the
totals: the executed ones as passed, the rest as ignored. The source run's
run-time skips come back through FORGE_TEST_SKIP_LOG, so they still leave
`executed`.

`--checks N` adds N document checks to both counts. The `docs` mode of
scripts/ci-gates.sh passes the number of checks it ran. Each check is a script
or selftest that exited 0, so it counts as collected and as executed.
"""

import io
import json
import os
import re
import subprocess
import sys
import tempfile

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


RUNNING = re.compile(r"^Running (?:unittests )?(\S+) \((.+)\)$")
DOCTESTS = re.compile(r"^Doc-tests (\S+)$")
# cargo names a test executable <target name with _ for ->-<16 hex digit hash>.
HASH_SUFFIX = re.compile(r"-[0-9a-f]{16}$")
# The report key forgectl reads the records from (`forge_ci::CiEvidence::per_check`).
PER_CHECK_KEY = "per_check"


def cargo_targets():
    """{(target name with _ for -, source path relative to its package): [package names]}, and the same for a
    library under (name, None) so a doc-test can find it. From the JSON file CI_CARGO_METADATA names, else from
    `cargo metadata --no-deps`. Empty when neither answers: every check is then `unknown`, never a guess."""
    path = os.environ.get("CI_CARGO_METADATA")
    try:
        if path:
            with open(path, encoding="utf-8") as fh:
                meta = json.load(fh)
        else:
            out = subprocess.run(
                ["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline"],
                check=True, capture_output=True, text=True, timeout=120,
            ).stdout
            meta = json.loads(out)
    except (OSError, ValueError, subprocess.SubprocessError):
        return {}
    targets = {}
    for pkg in meta.get("packages", []):
        root = os.path.dirname(pkg["manifest_path"])
        for t in pkg.get("targets", []):
            name = t["name"].replace("-", "_")
            rel = os.path.relpath(t["src_path"], root)
            targets.setdefault((name, rel), []).append(pkg["name"])
            if "lib" in t.get("kind", []) or "proc-macro" in t.get("kind", []):
                targets.setdefault((name, None), []).append(pkg["name"])
    return targets


def per_check(lines, targets):
    """One record per libtest summary line: the package, the test binary, passed, failed, ignored. The binary is
    the `Running` line's target and source (`forge_ci (src/lib.rs)`), or `doc-tests <crate>`."""
    checks = []
    current = None
    for line in lines:
        text = line.strip()
        m = RUNNING.match(text)
        if m:
            src, exe = m.groups()
            name = HASH_SUFFIX.sub("", os.path.basename(exe))
            current = ((name, src), f"{name} ({src})")
            continue
        m = DOCTESTS.match(text)
        if m:
            current = ((m.group(1), None), f"doc-tests {m.group(1)}")
            continue
        m = SUMMARY.match(text)
        if m:
            key, binary = current or ((None, None), "unknown")
            packages = targets.get(key, [])
            checks.append({
                "package": packages[0] if len(packages) == 1 else "unknown",
                "test_binary": binary,
                "passed": int(m.group(1)),
                "failed": int(m.group(2)),
                "ignored": int(m.group(3)),
            })
            current = None
    return checks


def reused_counts(path):
    """The (collected, executed, step, source) of each test step reused from a proof, from GATE_REUSED_COUNTS."""
    rows = []
    if not path or not os.path.isfile(path):
        return rows
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 2 and parts[0].isdigit() and parts[1].isdigit():
                rows.append((int(parts[0]), int(parts[1]), parts[2] if len(parts) > 2 else "", parts[3] if len(parts) > 3 else ""))
    return rows


def add_reused(c, rows):
    """Add the counts of reused test steps: executed as passed, the rest of collected as ignored."""
    c = dict(c)
    for collected, executed, _step, _source in rows:
        c["passed"] += executed
        c["ignored"] += max(0, collected - executed)
        c["executed"] += executed
        c["collected"] += max(collected, executed)
    return c


def add_checks(c, checks):
    c = dict(c)
    c["checks"] = checks
    c["collected"] += checks
    c["executed"] += checks
    return c


CI_DIR = os.path.dirname(os.path.abspath(__file__))

# The records ctl's contextctl tests publish, and the heading each gets in the log.
RECORDS = (
    ("CONTEXTCTL_E2E_CASE_RECORD", "continuation_e2e executed cases:"),
    ("CONTEXTCTL_CODING_EVAL_RECORD", "coding evaluation record:"),
)


def _json_script(name):
    script = os.path.join(CI_DIR, name)
    return json.loads(subprocess.run(["sh", script, "--json"], check=True, capture_output=True, text=True).stdout)


def without_skips(c, skips):
    """A test that skipped at run time passed without running, so it leaves `executed`."""
    c = dict(c)
    c["executed"] = max(0, c["executed"] - skips)
    return c


# The one key the report may carry the two lists under. `forge_ci::CiEvidence`
# (ctl/crates/ci/src/lib.rs) has a single field for them,
# `#[serde(default, alias = "not_run")] skipped`, so `not_run` is not a second
# key but another spelling of this one. A document holding both is a serde
# duplicate field: `read_ci_report` fails to parse it, returns None, and
# `ci.require_test_evidence` then refuses the green run as `ci-report-missing`.
# So the two lists go into one array, never two keys.
SKIPPED_KEY = "skipped"
SKIPPED_ALIAS = "not_run"


def selection_summary():
    """The package selection of this run (ci/select-packages.sh writes it to CI_SELECTION_RECORD): the mode, and for
    every package whether it was selected or skipped and why. None when the run recorded none."""
    path = os.environ.get("CI_SELECTION_RECORD")
    if not path or not os.path.exists(path):
        return None
    with open(path, encoding="utf-8") as fh:
        record = json.load(fh)
    pick = lambda want: {p["name"]: p["reason"] for p in record["packages"] if p["selected"] is want}
    summary = {
        "mode": record["mode"],
        "reason": record.get("all_reason", ""),
        "selected": pick(True),
        "skipped": pick(False),
    }
    if "symbol_selection" in record:
        summary["symbol_selection"] = record["symbol_selection"]
    return summary


def report_doc(c, not_started, skipped_at_run, checks=()):
    """The report JSON: the two counts, the package selection, both lists under the one key, and the per-check
    records. forgectl reads the counts, the skipped list, the selection and the per-check records."""
    doc = {"collected": c["collected"], "executed": c["executed"]}
    selection = selection_summary()
    if selection:
        doc["selection"] = selection
    entries = list(not_started) + list(skipped_at_run)
    if entries:
        doc[SKIPPED_KEY] = entries
    if checks:
        doc[PER_CHECK_KEY] = list(checks)
    return doc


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


def checks_only_report(n):
    """Write the report of a run whose evidence is its n file checks. Each is a script that exited 0."""
    report = os.environ.get("FORGECTL_CI_REPORT")
    if report:
        doc = {"collected": n, "executed": n}
        if selection_summary():
            doc["selection"] = selection_summary()
        report = report_target(report)
        with open(report, "w", encoding="utf-8") as f:
            json.dump(doc, f)
            f.write("\n")
        print(f"wrote {report}")
    return 0


def not_run():
    """The tests the docker_api lane does not run, from ci/not-run-in-ci.sh (empty outside the lane)."""
    return _json_script("not-run-in-ci.sh")


def skipped_at_run_time():
    """The tests that skipped at run time, from ci/skips.sh (empty with no skip log)."""
    return _json_script("skips.sh")


def flaky_skips():
    """The tests an open flake audit skips in this run, from ci/flake-audits.py (empty with no audit)."""
    script = os.path.join(CI_DIR, "flake-audits.py")
    return json.loads(subprocess.run([sys.executable, script, "--json"], check=True, capture_output=True, text=True).stdout)


def print_records():
    """Each published test record that exists, into the run log."""
    for env, heading in RECORDS:
        path = os.environ.get(env)
        if path and os.path.isfile(path):
            print(heading)
            with open(path, encoding="utf-8", errors="replace") as fh:
                print(fh.read(), end="")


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
        with tempfile.TemporaryDirectory() as d:
            rc = os.path.join(d, "reused")
            with open(rc, "w", encoding="utf-8") as f:
                f.write("10\t8\tcargo test\t/logs/a\nbad line\n")
            rows = reused_counts(rc)
            assert rows == [(10, 8, "cargo test", "/logs/a")], rows
            r = add_reused(counts(["test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out"]), rows)
            assert (r["collected"], r["executed"], r["passed"], r["ignored"]) == (12, 9, 9, 3), r
            assert reused_counts(os.path.join(d, "absent")) == []
        with_checks = add_checks(got, 4)
        assert (with_checks["collected"], with_checks["executed"], with_checks["checks"]) == (11, 10, 4)
        assert got["collected"] == 7, "add_checks must not change its input"
        os.environ.pop("FORGE_DOCKER_API_CHILD", None)
        assert not_run() == []
        os.environ["FORGE_DOCKER_API_CHILD"] = "65534:65534"
        listed = not_run()
        assert listed and all(t["test"] and t["reason"] for t in listed), listed
        os.environ.pop("FORGE_TEST_SKIP_LOG", None)
        assert skipped_at_run_time() == []
        with tempfile.TemporaryDirectory() as tmp:
            log = os.path.join(tmp, "skips.tsv")
            with open(log, "w", encoding="utf-8") as fh:
                fh.write("c::a\tno docker on this host\n")
            os.environ["FORGE_TEST_SKIP_LOG"] = log
            assert skipped_at_run_time() == [{"test": "c::a", "reason": "no docker on this host"}]
            del os.environ["FORGE_TEST_SKIP_LOG"]
            # A skip passed without running, so it leaves `executed`.
            c = counts(["test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"])
            assert without_skips(c, 2)["executed"] == 1
            assert without_skips(c, 9)["executed"] == 0, "never negative"
            record = os.path.join(tmp, "cases.md")
            with open(record, "w", encoding="utf-8") as fh:
                fh.write("one case\n")
            os.environ["CONTEXTCTL_E2E_CASE_RECORD"] = record
            os.environ["CONTEXTCTL_CODING_EVAL_RECORD"] = os.path.join(tmp, "absent.md")
            # Captured, not printed: a fixture record in the run log would read
            # as a real one, the way an unlabelled selftest FAIL line once read
            # as a trunk failure (docs/engineering-strategy.md, 20 October 2026).
            buffered, sys.stdout = sys.stdout, io.StringIO()
            try:
                print_records()
                shown = sys.stdout.getvalue()
            finally:
                sys.stdout = buffered
            assert shown == "continuation_e2e executed cases:\none case\n", shown
            del os.environ["CONTEXTCTL_E2E_CASE_RECORD"], os.environ["CONTEXTCTL_CODING_EVAL_RECORD"]
        # The report never carries `skipped` and `not_run` at once. They are
        # one field of `forge_ci::CiEvidence` under two spellings, so a
        # document with both is a serde duplicate field: forgectl parses
        # nothing, and `ci.require_test_evidence` refuses the green run as
        # `ci-report-missing`. The lane produces both lists in every run, so
        # this is the shape the ctl lane actually writes.
        counted = counts(["test result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"])
        starts = [{"test": "a::never_starts", "reason": "needs root"}]
        runtime = [{"test": "b::returns_early", "reason": "no strace"}]
        doc = report_doc(counted, starts, runtime)
        assert SKIPPED_ALIAS not in doc, doc
        assert doc[SKIPPED_KEY] == starts + runtime, doc
        assert len([k for k in doc if k in (SKIPPED_KEY, SKIPPED_ALIAS)]) == 1, doc
        # Both lists reach the report; neither is dropped to dodge the duplicate.
        assert all(t in doc[SKIPPED_KEY] for t in starts + runtime), doc
        # Nothing skipped: no key at all, so a run with no skips reports none.
        assert SKIPPED_KEY not in report_doc(counted, [], []), report_doc(counted, [], [])
        # Round trip: the document a run writes is the document forgectl reads.
        assert json.loads(json.dumps(doc)) == doc
        # The package selection rides in the report without touching the counts or the skipped list.
        with tempfile.TemporaryDirectory() as tmp:
            rec = os.path.join(tmp, "selection.json")
            with open(rec, "w", encoding="utf-8") as fh:
                json.dump({"mode": "scoped", "all_reason": "", "packages": [
                    {"name": "a", "selected": True, "reason": "changed: a/x.rs"},
                    {"name": "b", "selected": False, "reason": "nothing reached it"}]}, fh)
            os.environ["CI_SELECTION_RECORD"] = rec
            with_selection = report_doc(counted, [], [])
            del os.environ["CI_SELECTION_RECORD"]
            assert with_selection["collected"] == 9 and with_selection["executed"] == 9, with_selection
            assert with_selection["selection"] == {"mode": "scoped", "reason": "", "selected": {"a": "changed: a/x.rs"},
                                                   "skipped": {"b": "nothing reached it"}}, with_selection
            assert "selection" not in report_doc(counted, [], [])

        # The same shape through the real write path, as a lane run takes it:
        # the lane marker set, so the not-run list is non-empty, and a skip log
        # with a run-time skip in it. A regression that writes the two lists
        # under their two spellings again fails here, not in the lane.
        with tempfile.TemporaryDirectory() as tmp:
            log = os.path.join(tmp, "cargo.log")
            with open(log, "w", encoding="utf-8") as fh:
                fh.write("test result: ok. 40 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out\n")
            skips = os.path.join(tmp, "skips.tsv")
            with open(skips, "w", encoding="utf-8") as fh:
                fh.write("c::returns_early\tno strace in the CI image\n")
            out = os.path.join(tmp, "report.json")
            env = dict(os.environ)
            env.update(
                FORGE_DOCKER_API_CHILD="65534:65534",
                FORGE_TEST_SKIP_LOG=skips,
                FORGECTL_CI_REPORT=out,
            )
            env.pop("CONTEXTCTL_E2E_CASE_RECORD", None)
            env.pop("CONTEXTCTL_CODING_EVAL_RECORD", None)
            env.pop("CI_SELECTION_RECORD", None)
            # One open flake audit whose skip is in force, one still being graded.
            env["FORGECTL_FLAKE_AUDITS"] = json.dumps([
                {"id": "lock", "test": "binary::lock::t", "libtest": "lock::t", "package": "forgectl",
                 "owner": "repair", "state": "skipped", "age_days": 1, "expires": "2999-01-01",
                 "recheck_log": 0, "skip": True},
                {"id": "pending", "test": "binary::x::y", "libtest": "x::y", "package": "forgectl",
                 "owner": "repair-y", "state": "grading", "age_days": 0, "expires": "2999-01-01",
                 "recheck_log": 0, "skip": False}])
            run = subprocess.run(
                [sys.executable, os.path.abspath(__file__), log],
                env=env, capture_output=True, text=True,
            )
            assert run.returncode == 0, run.stderr
            with open(out, encoding="utf-8") as fh:
                written = json.load(fh)
            assert SKIPPED_ALIAS not in written, written
            assert written["collected"] == 42 and written["executed"] == 39, written
            entries = written[SKIPPED_KEY]
            assert {"test": "c::returns_early", "reason": "no strace in the CI image"} in entries, entries
            flaky = [e for e in entries if e.get("class") == "flaky"]
            assert [e["test"] for e in flaky] == ["binary::lock::t"], entries
            assert flaky[0]["reason"].startswith("flaky: provisional skip under flake audit lock"), flaky
            assert len(entries) == len(not_run()) + 2, len(entries)
        # A scoped run whose packages hold no test reports its file checks. A full run that shows no test is refused.
        with tempfile.TemporaryDirectory() as tmp:
            log = os.path.join(tmp, "empty.log")
            with open(log, "w", encoding="utf-8") as fh:
                fh.write("test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n")
            out = os.path.join(tmp, "report.json")
            for mode, want in (("scoped", 0), ("all", 1)):
                rec = os.path.join(tmp, "selection.json")
                with open(rec, "w", encoding="utf-8") as fh:
                    json.dump({"mode": mode, "packages": [{"name": "a", "selected": True, "reason": "x"}]}, fh)
                env = dict(os.environ, FORGECTL_CI_REPORT=out, CI_SELECTION_RECORD=rec)
                env.pop("FORGE_DOCKER_API_CHILD", None)
                run = subprocess.run(
                    [sys.executable, os.path.abspath(__file__), "--checks-if-empty", "7", log],
                    env=env, capture_output=True, text=True,
                )
                assert run.returncode == want, (mode, run.returncode, run.stdout, run.stderr)
            with open(out, encoding="utf-8") as fh:
                written = json.load(fh)
            assert written["collected"] == 7 and written["executed"] == 7, written
            assert written["selection"]["mode"] == "scoped", written
            # When fastenv is selected, an empty test run is refused even in scoped mode with checks-if-empty.
            rec_fastenv = os.path.join(tmp, "selection-fastenv.json")
            with open(rec_fastenv, "w", encoding="utf-8") as fh:
                json.dump({"mode": "scoped", "packages": [{"name": "fastenv", "selected": True, "reason": "changed: crates/fastenv"}]}, fh)
            env = dict(os.environ, FORGECTL_CI_REPORT=out, CI_SELECTION_RECORD=rec_fastenv)
            env.pop("FORGE_DOCKER_API_CHILD", None)
            run = subprocess.run(
                [sys.executable, os.path.abspath(__file__), "--checks-if-empty", "7", log],
                env=env, capture_output=True, text=True,
            )
            assert run.returncode == 1, (run.returncode, run.stdout, run.stderr)
            assert "fastenv was selected but 0 tests were executed; refusing empty test report" in run.stderr, run.stderr
        # Per-check records from a log with several binaries of two packages, a doc-test, and a failing binary,
        # with a second package holding a test target of the same name (told apart by its source path),
        # through the real write path. The package comes from the metadata file, matched by target and source.
        with tempfile.TemporaryDirectory() as tmp:
            meta = os.path.join(tmp, "metadata.json")
            with open(meta, "w", encoding="utf-8") as fh:
                json.dump({"packages": [
                    {"name": "forge-ci", "manifest_path": "/r/ctl/crates/ci/Cargo.toml", "targets": [
                        {"name": "forge_ci", "kind": ["lib"], "src_path": "/r/ctl/crates/ci/src/lib.rs"}]},
                    {"name": "forgectl", "manifest_path": "/r/ctl/Cargo.toml", "targets": [
                        {"name": "forgectl", "kind": ["lib"], "src_path": "/r/ctl/src/lib.rs"},
                        {"name": "forgectl", "kind": ["bin"], "src_path": "/r/ctl/src/main.rs"},
                        {"name": "binary", "kind": ["test"], "src_path": "/r/ctl/tests/binary_tests.rs"}]},
                    {"name": "other", "manifest_path": "/r/other/Cargo.toml", "targets": [
                        {"name": "binary", "kind": ["test"], "src_path": "/r/other/tests/binary.rs"}]},
                ]}, fh)
            log = os.path.join(tmp, "multi.log")
            with open(log, "w", encoding="utf-8") as fh:
                fh.write(
                    "     Running unittests src/lib.rs (target/debug/deps/forge_ci-0123456789abcdef)\n"
                    "running 12 tests\n"
                    "test result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.1s\n"
                    "     Running unittests src/main.rs (/w/target/debug/deps/forgectl-fedcba9876543210)\n"
                    "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
                    "     Running tests/binary_tests.rs (target/debug/deps/binary-00112233445566aa)\n"
                    "test result: FAILED. 40 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n"
                    "   Doc-tests forge_ci\n"
                    "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
                )
            out = os.path.join(tmp, "report.json")
            env = dict(os.environ, FORGECTL_CI_REPORT=out, CI_CARGO_METADATA=meta)
            for k in ("FORGE_DOCKER_API_CHILD", "FORGE_TEST_SKIP_LOG", "CI_SELECTION_RECORD"):
                env.pop(k, None)
            run = subprocess.run([sys.executable, os.path.abspath(__file__), log], env=env, capture_output=True, text=True)
            assert run.returncode == 0, run.stderr
            assert "failing check: binary (tests/binary_tests.rs) in package forgectl: 2 failed" in run.stdout, run.stdout
            with open(out, encoding="utf-8") as fh:
                written = json.load(fh)
            assert written[PER_CHECK_KEY] == [
                {"package": "forge-ci", "test_binary": "forge_ci (src/lib.rs)", "passed": 12, "failed": 0, "ignored": 1},
                {"package": "forgectl", "test_binary": "forgectl (src/main.rs)", "passed": 3, "failed": 0, "ignored": 0},
                {"package": "forgectl", "test_binary": "binary (tests/binary_tests.rs)", "passed": 40, "failed": 2,
                 "ignored": 0},
                {"package": "forge-ci", "test_binary": "doc-tests forge_ci", "passed": 4, "failed": 0, "ignored": 0},
            ], written[PER_CHECK_KEY]
            # The records agree with the summed counts, and sit beside the one skipped key, never not_run.
            assert sum(ch["passed"] + ch["failed"] + ch["ignored"] for ch in written[PER_CHECK_KEY]) == written["collected"]
            assert SKIPPED_ALIAS not in written, written
            # A binary two packages could own, or a summary with no Running line, is unknown, never a guess.
            unmatched = per_check([
                "Running tests/binary_tests.rs (target/debug/deps/binary-00112233445566aa)",
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
            ], {("binary", "tests/binary_tests.rs"): ["forgectl", "other"]})
            assert [ch["package"] for ch in unmatched] == ["unknown", "unknown"], unmatched
            assert unmatched[1]["test_binary"] == "unknown", unmatched
            # A report with per_check and skipped together keeps both keys; one with skipped and not_run is never
            # written (above), since forgectl refuses it as a duplicate field.
            both = report_doc(counts(["test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"]),
                              [{"test": "a", "reason": "r"}], [], unmatched)
            assert set(both) == {"collected", "executed", SKIPPED_KEY, PER_CHECK_KEY}, both
        print("write-test-report selftest: OK")
        return 0
    args = sys.argv[1:]
    if len(args) == 2 and args[0] == "--checks-only" and args[1].isdigit() and int(args[1]) > 0:
        # A feature run whose change reaches no tested package (ci/affected-packages.py). The file checks it ran are
        # the whole evidence, and the report says so. No test log is read, so a run with tests cannot use this.
        sel = selection_summary() or {}
        if "fastenv" in sel.get("selected", {}):
            print("write-test-report: fastenv was selected but 0 tests were executed; refusing empty test report", file=sys.stderr)
            return 1
        n = int(args[1])
        print(f"report: {n} file checks, no test package reached by this change")
        return checks_only_report(n)
    checks = 0
    if_empty = 0
    if len(args) == 3 and args[0] == "--checks" and args[1].isdigit():
        checks = int(args[1])
        args = args[2:]
    elif len(args) == 3 and args[0] == "--checks-if-empty" and args[1].isdigit():
        # The `ci` and `ctl` modes: a scoped run can select only packages that hold no test (ccsd-policy has none).
        # Its file checks are then the evidence. A run of every package that shows no test is still refused.
        if_empty = int(args[1])
        args = args[2:]
    if len(args) != 1:
        print("usage: write-test-report.py [--checks N] LOG | --selftest", file=sys.stderr)
        return 2
    print_records()
    with open(args[0], encoding="utf-8", errors="replace") as f:
        log_lines = f.readlines()
    c = counts(log_lines)
    checks_run = per_check(log_lines, cargo_targets()) if c["binaries"] else []
    reused = reused_counts(os.environ.get("GATE_REUSED_COUNTS"))
    for collected, executed, step, source in reused:
        print(f"reused: {step}: {collected} collected, {executed} executed, from {source}")
    c = add_reused(c, reused)
    for check in checks_run:
        if check["failed"]:
            print("failing check: {test_binary} in package {package}: {failed} failed".format(**check))
    print(
        "tests: {collected} collected, {executed} executed ({passed} passed, {failed} failed), "
        "{ignored} ignored, across {binaries} test binaries".format(**c)
    )
    sel = selection_summary() or {}
    if "fastenv" in sel.get("selected", {}) and c["executed"] == 0:
        print("write-test-report: fastenv was selected but 0 tests were executed; refusing empty test report", file=sys.stderr)
        return 1
    if c["executed"] == 0 and if_empty > 0 and sel.get("mode") == "scoped":
        print(f"report: the selected packages hold no executed test, so the {if_empty} file checks are the evidence")
        return checks_only_report(if_empty)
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
    ran_skips = skipped_at_run_time()
    for t in ran_skips:
        print(f"skipped at run time: {t['test']} ({t['reason']})")
    # Never started, so never counted as executed: nothing to subtract.
    flaky = flaky_skips()
    for t in flaky:
        print(f"skipped, flaky: {t['test']} ({t['reason']})")
    skipped = skipped + flaky
    if ran_skips:
        c = without_skips(c, len(ran_skips))
        print(f"report: {len(ran_skips)} test(s) skipped at run time leave executed at {c['executed']}")
        if c["executed"] == 0:
            print("write-test-report: tests skipped at run time left 0 executed tests; refusing empty test report", file=sys.stderr)
            return 1
    report = os.environ.get("FORGECTL_CI_REPORT")
    if report:
        report = report_target(report)
        with open(report, "w", encoding="utf-8") as f:
            json.dump(report_doc(c, skipped, ran_skips, checks_run), f)
            f.write("\n")
        print(f"wrote {report}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
