#!/usr/bin/env python3
"""Fail when a script the CI gates run can download at run time.

The docker CI lane runs the job on an internal network with no egress, so a
download fails there and makes the gate depend on whatever the network serves.
Starting from scripts/ci-gates.sh, this follows every .sh and .py path named on
a non-comment line, and fails on any non-comment line that runs bunx, npx, curl,
or wget.

Two declarations exempt a whole script and every script it runs. Each is a
comment line with a reason:

  # ci.prefetch: <why>   the script fetches into a CI cache before any test reads it
  # ci.loopback: <why>   every request the script makes in CI goes to 127.0.0.1

Usage: check-ci-offline.py [--root DIR] [--selftest]
"""
import os
import re
import sys
import tempfile

ENTRY = "scripts/ci-gates.sh"
FETCHER = re.compile(r"(?:^|[\s;|&(`$])(bunx|npx|curl|wget)(?=\s|$)")
REFERENCE = re.compile(r"(?<![\w/.-])((?:[\w.-]+/)*[\w.-]+\.(?:sh|py))\b")
DECLARATION = re.compile(r"^\s*#\s*ci\.(prefetch|loopback):\s*\S")


def code_lines(path):
    with open(path, encoding="utf-8") as fh:
        for number, line in enumerate(fh, 1):
            if not line.lstrip().startswith("#"):
                yield number, line.rstrip("\n")


def reachable(root):
    seen, todo = [], [ENTRY]
    while todo:
        rel = todo.pop(0)
        if rel in seen:
            continue
        seen.append(rel)
        if declared(os.path.join(root, rel)):
            continue
        for _, line in code_lines(os.path.join(root, rel)):
            for match in REFERENCE.finditer(line):
                name = match.group(1)
                for candidate in (name, os.path.normpath(os.path.join(os.path.dirname(rel), name))):
                    if os.path.isfile(os.path.join(root, candidate)):
                        todo.append(candidate)
                        break
    return seen


def declared(path):
    with open(path, encoding="utf-8") as fh:
        return any(DECLARATION.match(line) for line in fh)


def check(root):
    errors = []
    for rel in reachable(root):
        path = os.path.join(root, rel)
        if declared(path):
            continue
        for number, line in code_lines(path):
            match = FETCHER.search(line)
            if match:
                errors.append(f"{rel}:{number}: runs {match.group(1)}: {line.strip()}")
    return errors


def selftest():
    with tempfile.TemporaryDirectory() as tmp:
        def write(rel, text):
            path = os.path.join(tmp, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as fh:
                fh.write(text)

        write(ENTRY, "bash scripts/check-doc-prettier.sh\n# bash scripts/commented.sh\n")
        write("scripts/check-doc-prettier.sh", "source scripts/pinned-prettier.sh\nprettier --check '*.md'\n")
        write("scripts/pinned-prettier.sh", "prettier --version\n")
        write("scripts/commented.sh", "curl https://example.com\n")
        assert check(tmp) == [], check(tmp)

        write("scripts/check-doc-prettier.sh", "bunx prettier --check '*.md'\n")
        errors = check(tmp)
        assert len(errors) == 1 and "bunx" in errors[0], f"bunx must fail: {errors}"

        write("scripts/check-doc-prettier.sh", "x=$(npx prettier --version)\n")
        assert len(check(tmp)) == 1, "npx in a substitution must fail"

        write("scripts/check-doc-prettier.sh", "bash scripts/pinned-prettier.sh\n")
        write("scripts/pinned-prettier.sh", "wget -q https://example.com/prettier\n")
        assert len(check(tmp)) == 1, "a script reached through another must be checked"

        write("scripts/pinned-prettier.sh", "# ci.prefetch: fills a cache\nwget -q https://example.com/prettier\n")
        assert check(tmp) == [], "a ci.prefetch script is exempt"

        write("scripts/pinned-prettier.sh", "# ci.loopback: serves a fake release\nbash scripts/installer.sh\n")
        write("scripts/installer.sh", "curl -fsSL \"$URL\"\n")
        assert check(tmp) == [], "a ci.loopback script covers the scripts it runs"

        write("scripts/pinned-prettier.sh", "# ci.prefetch:\nwget -q https://example.com/prettier\n")
        assert len(check(tmp)) == 1, "a declaration with no reason does not exempt"

        write("scripts/pinned-prettier.sh", "write('.forge-tmp/bunx-1/package.json')\nGIT_TRACE_CURL=1 git fetch\n")
        assert check(tmp) == [], "a name that only contains a fetcher word is not a call"
    print("SELFTEST PASS  bunx, npx, curl, and wget fail in CI scripts unless the script declares ci.prefetch or ci.loopback.")


if __name__ == "__main__":
    args = sys.argv[1:]
    if "--selftest" in args:
        selftest()
        sys.exit(0)
    root = args[args.index("--root") + 1] if "--root" in args else os.getcwd()
    errs = check(root)
    if errs:
        print(f"FAIL  {len(errs)} run-time download(s) in scripts the CI gates run:")
        for e in errs:
            print("  - " + e)
        print("The CI job has no egress. Install the tool in ci/Dockerfile, or declare ci.prefetch.")
        sys.exit(1)
    print(f"PASS  {len(reachable(root))} scripts the CI gates run never download.")
