#!/usr/bin/env python3
"""Grade a suspected flaky test on unchanged code, and recheck logged commits.

`ci-flake-audit-and-recheck-log`, step 2 of chapter 8 of the agentic
development proposal (docs/technical/agentic-development/08-failures-and-recovery.md):
the test runs repeatedly on one fixed tree per role, alone (`--exact`) and
inside its original test binary and suite, and every outcome, duration and
resource condition is recorded. Infrastructure outcomes (no result line for
the test: a build failure, a lost process) count as neither pass nor fail.

This script only runs and records. The grade is forgectl's: the receipt it
writes is what `forgectl flake-audit grade <id> --receipt <file>` records,
and `forgectl flake-audit recheck <id> --receipt <file>` records the same
shape for the rechecks after a skip lifts (one tree per logged commit, named
by its sha). `forgectl flake-audit show <id>` prints the exact command line.

Usage:
  flake-grade.py --test CRATE::LIBTEST --package PKG --tree ROLE=REV [--tree ROLE=REV ...]
                 [--repeats N] [--target ARGS] [--modes alone,suite] [--out FILE]
  flake-grade.py --selftest

A tree value that is a directory is used as is (its HEAD is recorded). Any
other value is a git revision: a detached worktree of it is made under
$FLAKE_GRADE_WORKDIR (default $HOME/tmp/flake-grade), never under /tmp, and
removed afterwards. --target is the cargo target selection (`--lib`,
`--test binary`); by default it is `--lib` when the test id's crate segment
is the package's own crate name and `--test <crate>` otherwise.
$FLAKE_GRADE_CARGO names the cargo binary (the selftest substitutes one).
"""

import argparse
import json
import os
import platform
import re
import shlex
import subprocess
import sys
import tempfile
import time

# A result line may follow another test's unfinished "test X ... " prefix on the same line
# (a daemon helper sharing the piped stdout), so it starts a line or follows "... ".
RESULT = "(?:^|\\.\\.\\. )test {name} \\.\\.\\. (ok|FAILED|ignored)\\b"


def libtest_name(test):
    return test.split("::", 1)[1] if "::" in test else test


def default_target(test, package):
    crate = test.split("::", 1)[0]
    return ["--lib"] if crate == package.replace("-", "_") else ["--test", crate]


def resources():
    """The load average and free memory when a run starts, as this host reports them."""
    out = {}
    try:
        with open("/proc/loadavg", encoding="utf-8") as fh:
            out["loadavg"] = " ".join(fh.read().split()[:3])
    except OSError:
        pass
    try:
        with open("/proc/meminfo", encoding="utf-8") as fh:
            for line in fh:
                if line.startswith("MemAvailable:"):
                    out["mem_available_kb"] = line.split()[1]
    except OSError:
        pass
    return out


def outcome_of(output, name):
    match = re.search(RESULT.format(name=re.escape(name)), output, re.MULTILINE)
    if not match:
        return "infra"
    return {"ok": "pass", "FAILED": "fail"}.get(match.group(1), "infra")


def git(*args, cwd=None):
    return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


def resolve_tree(value, workdir, made):
    """A directory as is, or a detached worktree of a revision. Returns (dir, sha)."""
    if os.path.isdir(value):
        try:
            sha = git("rev-parse", "HEAD", cwd=value)
        except (subprocess.CalledProcessError, FileNotFoundError):
            sha = ""
        return value, sha
    sha = git("rev-parse", "--verify", value + "^{commit}")
    os.makedirs(workdir, exist_ok=True)
    path = tempfile.mkdtemp(prefix=f"tree-{sha[:12]}-", dir=workdir)
    os.rmdir(path)
    git("worktree", "add", "--detach", path, sha)
    made.append(path)
    return path, sha


def run_once(cargo, tree_dir, package, target, name, mode):
    argv = [cargo, "test", "-p", package, *target]
    if mode == "alone":
        argv += ["--", name, "--exact"]
    started = time.monotonic()
    proc = subprocess.run(argv, cwd=tree_dir, capture_output=True, text=True)
    duration_ms = int((time.monotonic() - started) * 1000)
    return outcome_of(proc.stdout + proc.stderr, name), duration_ms, proc.returncode


def grade_runs(args):
    cargo = os.environ.get("FLAKE_GRADE_CARGO", "cargo")
    name = libtest_name(args.test)
    target = shlex.split(args.target) if args.target is not None else default_target(args.test, args.package)
    modes = [m for m in args.modes.split(",") if m]
    workdir = os.environ.get("FLAKE_GRADE_WORKDIR", os.path.join(os.path.expanduser("~"), "tmp", "flake-grade"))
    made = []
    receipt = {
        "kind": "flake-grade-receipt",
        "test": args.test,
        "package": args.package,
        "repeats": args.repeats,
        "target": " ".join(target),
        "trees": {},
        "environment": {
            "host": platform.node(),
            "kernel": platform.release(),
            "image": os.environ.get("FLAKE_GRADE_IMAGE", ""),
            "cargo": cargo,
            "cargo_target_dir": os.environ.get("CARGO_TARGET_DIR", ""),
            "seed": "none: libtest runs in declaration order on stable",
        },
        "runs": [],
    }
    try:
        for spec in args.tree:
            role, _, value = spec.partition("=")
            if not role or not value:
                raise SystemExit(f"--tree takes ROLE=REV, got {spec!r}")
            tree_dir, sha = resolve_tree(value, workdir, made)
            receipt["trees"][role] = sha
            for mode in modes:
                for i in range(1, args.repeats + 1):
                    res = resources()
                    outcome, duration_ms, code = run_once(cargo, tree_dir, args.package, target, name, mode)
                    receipt["runs"].append({
                        "tree": role,
                        "sha": sha,
                        "mode": mode,
                        "iteration": i,
                        "outcome": outcome,
                        "duration_ms": duration_ms,
                        "seed": None,
                        "resources": res,
                    })
                    print(f"{role} {mode} #{i}: {outcome} ({duration_ms} ms, exit {code})", flush=True)
    finally:
        for path in made:
            subprocess.run(["git", "worktree", "remove", "--force", path], capture_output=True)
    return receipt


def summary(receipt):
    out = {}
    for run in receipt["runs"]:
        t = out.setdefault(run["tree"], {"pass": 0, "fail": 0, "infra": 0})
        t[run["outcome"]] += 1
    return out


# The keys forgectl's `forge_core::flake_audit::Receipt` and `Run` read. The
# selftest holds the script to them, and ctl's own test parses a receipt this
# script wrote (ctl/tests/flake_audit_command.rs).
RECEIPT_KEYS = {"test", "package", "repeats", "trees", "environment", "runs"}
RUN_KEYS = {"tree", "sha", "mode", "iteration", "outcome", "duration_ms", "seed", "resources"}


def selftest():
    """A fake cargo whose one test passes on odd calls and fails on even ones, on two directory trees."""
    base = os.environ.get("TMPDIR") or os.path.join(os.path.expanduser("~"), "tmp")
    os.makedirs(base, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base) as tmp:
        counter = os.path.join(tmp, "count")
        fake = os.path.join(tmp, "cargo")
        with open(fake, "w", encoding="utf-8") as fh:
            fh.write(
                "#!/bin/sh\n"
                f"n=$(cat {counter} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {counter}\n"
                'case "$PWD" in *stable*) r=ok ;; *) if [ $((n % 2)) -eq 1 ]; then r=ok; else r=FAILED; fi ;; esac\n'
                'case "$PWD" in *broken*) echo "error: could not compile"; exit 101 ;; esac\n'
                'echo "test store_lock::two_writers_take_turns ... $r"\n'
                'echo "test store_lock::other ... ok"\n'
            )
        os.chmod(fake, 0o755)
        trees = {}
        for role in ("flaky", "stable", "broken"):
            trees[role] = os.path.join(tmp, role)
            os.makedirs(trees[role])
        os.environ["FLAKE_GRADE_CARGO"] = fake
        ns = argparse.Namespace(
            test="binary::store_lock::two_writers_take_turns", package="forgectl", repeats=2, target=None,
            modes="alone,suite", tree=[f"candidate={trees['flaky']}", f"trunk={trees['flaky']}",
                                      f"stable={trees['stable']}", f"broken={trees['broken']}"])
        receipt = grade_runs(ns)
        assert set(receipt) >= RECEIPT_KEYS, receipt.keys()
        assert all(set(r) == RUN_KEYS for r in receipt["runs"]), receipt["runs"][0]
        assert receipt["target"] == "--test binary", receipt["target"]
        s = summary(receipt)
        # Four runs per tree: two alone, two in the suite, every one recorded.
        assert len(receipt["runs"]) == 16, len(receipt["runs"])
        assert s["candidate"]["pass"] and s["candidate"]["fail"], s
        assert s["trunk"]["pass"] and s["trunk"]["fail"], s
        assert s["stable"] == {"pass": 4, "fail": 0, "infra": 0}, s
        # A run with no result line for the test is infrastructure, never a pass or a failure.
        assert s["broken"] == {"pass": 0, "fail": 0, "infra": 4}, s
        assert {r["mode"] for r in receipt["runs"]} == {"alone", "suite"}
        assert all("loadavg" in r["resources"] or not os.path.exists("/proc/loadavg") for r in receipt["runs"])
        assert default_target("forge_sandbox::volumes::tests::t", "forge-sandbox") == ["--lib"]
        assert outcome_of("test a::b ... ok\ntest a::bc ... FAILED\n", "a::b") == "pass"
        assert outcome_of("test a::bc ... FAILED\n", "a::b") == "infra", "a prefix is not the test"
        assert outcome_of("test a::b ... FAILED\n", "a::b") == "fail"
        glued = "test h ... test a::b ... ok\n"
        assert outcome_of(glued, "a::b") == "pass", "a result glued to another test's prefix"
        assert outcome_of("test h ... test a::b ... FAILED\n", "a::b") == "fail"
        assert outcome_of("test h ... test a::bc ... ok\n", "a::b") == "infra", "a glued prefix is not the test"
        assert outcome_of("test xa::b ... ok\n", "a::b") == "infra", "a name inside another word"
        json.dumps(receipt)
        os.environ.pop("FLAKE_GRADE_CARGO")
    print("flake-grade selftest: OK")
    return 0


def main():
    if sys.argv[1:] == ["--selftest"]:
        return selftest()
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--test", required=True)
    p.add_argument("--package", required=True)
    p.add_argument("--tree", action="append", required=True)
    p.add_argument("--repeats", type=int, default=10)
    p.add_argument("--target")
    p.add_argument("--modes", default="alone,suite")
    p.add_argument("--out")
    args = p.parse_args()
    receipt = grade_runs(args)
    for tree, t in summary(receipt).items():
        print(f"{tree}: {t['pass']} pass, {t['fail']} fail, {t['infra']} infra")
    text = json.dumps(receipt, indent=1) + "\n"
    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            fh.write(text)
        print(f"wrote {args.out}")
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
