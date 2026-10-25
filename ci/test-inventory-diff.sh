#!/bin/bash
# Test inventory diff (ci-test-inventory-diff-and-weakened-assertion-flags).
#
# A later change can delete a delivered feature's test, turn it into an early
# return, or bless a regression in a snapshot, and aggregate test counts hide
# it. This prints what changed in the test inventory between trunk and the
# candidate, so a reviewer sees a lost test before merge.
#
#   ci/test-inventory-diff.sh [<base-ref> [<head-ref>]]
#
# base defaults to the merge base of origin/main (else main) and HEAD; head
# defaults to HEAD. It reads git objects only: it builds nothing and runs no
# test. Only files the change touches are parsed, so it is cheap.
#
# It prints, each under a heading:
#   removed tests          a test in the base that the candidate no longer has
#                          (a rename shows as one removed and one added)
#   newly ignored tests    #[ignore] on a Rust test, .skip / .todo / xit / xtest
#                          on a bun test, that the base did not carry
#   changed skip lists     added or removed lines in ci/skips.tsv and
#                          ci/not-run-in-ci.tsv
#   changed snapshots      snapshot files the change touches
#   changed timeouts       added or removed lines that name a timeout in a test
#                          file or in CI configuration
#   assertion reductions   a test in both sides whose assert count fell
#
# The report always has a header line, so an empty report is never silent. The
# script exits 0 on findings: the gate does not fail on it, the reviewer judges
# it (advisory evidence). It exits non-zero only when it cannot run.
set -euo pipefail
cd "$(dirname "$0")/.."

head_ref=${2:-HEAD}
if [ -n "${1:-}" ]; then
  base_ref=$1
else
  trunk=origin/main
  git rev-parse --verify -q "$trunk" >/dev/null || trunk=main
  base_ref=$(git merge-base "$trunk" "$head_ref")
fi
git rev-parse --verify -q "$base_ref^{commit}" >/dev/null || { echo "test-inventory-diff: unknown base ref $base_ref" >&2; exit 2; }
git rev-parse --verify -q "$head_ref^{commit}" >/dev/null || { echo "test-inventory-diff: unknown head ref $head_ref" >&2; exit 2; }

exec python3 -I - "$base_ref" "$head_ref" <<'PY'
import re, subprocess, sys

base, head = sys.argv[1], sys.argv[2]

def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout

def show(ref, path):
    r = subprocess.run(["git", "show", f"{ref}:{path}"], capture_output=True, text=True)
    return r.stdout if r.returncode == 0 else None

changed = {}  # path -> status letter, renames split into delete + add
for line in git("diff", "--name-status", "--no-renames", f"{base}", f"{head}").splitlines():
    status, _, path = line.partition("\t")
    changed[path] = status[0]

RS_TEST = re.compile(r"^\s*#\[\s*(?:[\w:]+::)?(?:test|rstest|test_case)\b")
RS_IGNORE = re.compile(r"^\s*#\[\s*ignore\b")
RS_FN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+(\w+)")
RS_ASSERT = re.compile(r"\b(?:debug_)?assert(?:_eq|_ne|_matches)?!|\bassert_[a-z_]+!")
JS_TEST = re.compile(r"""^\s*(?:test|it|xit|xtest)(\.(?:skip|todo|only|each\([^)]*\)))?\s*\(\s*(['"`])(.*?)\2""")
JS_ASSERT = re.compile(r"\bexpect\s*\(|\bassert(?:\.\w+)?\s*\(")

def body_end(lines, i):
    """Index of the line that closes the first brace block at or after line i."""
    depth, seen = 0, False
    for j in range(i, len(lines)):
        # drop strings and line comments so their braces do not count
        s = re.sub(r'"(?:\\.|[^"\\])*"', '""', lines[j])
        s = re.sub(r"//.*", "", s)
        for ch in s:
            if ch == "{":
                depth += 1; seen = True
            elif ch == "}":
                depth -= 1
        if seen and depth <= 0:
            return j
        if not seen and j > i + 6:
            break
    return min(i, len(lines) - 1)

def parse(path, text):
    """-> {test id: (ignored, assertion count)}"""
    tests = {}
    lines = text.splitlines()
    if path.endswith(".rs"):
        i = 0
        while i < len(lines):
            if RS_TEST.match(lines[i]):
                ignored, j = False, i
                while j < len(lines) and not RS_FN.match(lines[j]):
                    if RS_IGNORE.match(lines[j]):
                        ignored = True
                    j += 1
                if j < len(lines):
                    end = body_end(lines, j)
                    n = len(RS_ASSERT.findall("\n".join(lines[j:end + 1])))
                    tests[f"{path}::{RS_FN.match(lines[j]).group(1)}"] = (ignored, n)
                    i = max(i + 1, j)
                    continue
            i += 1
    else:
        for i, line in enumerate(lines):
            m = JS_TEST.match(line)
            if m:
                word = line.strip().split("(")[0]
                ignored = bool(re.match(r"x(it|test)", word)) or bool(m.group(1) and re.match(r"\.(skip|todo)", m.group(1)))
                end = body_end(lines, i)
                n = len(JS_ASSERT.findall("\n".join(lines[i:end + 1])))
                key = f"{path}::{m.group(3)}"
                if key in tests:
                    key += f"#{i + 1}"
                tests[key] = (ignored, n)
    return tests

before, after = {}, {}
for path, st in changed.items():
    if not (path.endswith(".rs") or re.search(r"\.(test|spec)\.[cm]?[jt]sx?$", path)):
        continue
    if st != "A":
        t = show(base, path)
        if t is not None:
            before.update(parse(path, t))
    if st != "D":
        t = show(head, path)
        if t is not None:
            after.update(parse(path, t))

removed = sorted(set(before) - set(after))
added = sorted(set(after) - set(before))
added_ignored = [t for t in added if after[t][0]]
newly_ignored = sorted(t for t in set(before) & set(after) if after[t][0] and not before[t][0])
reduced = sorted(t for t in set(before) & set(after) if after[t][1] < before[t][1])

out = []
def section(title, rows):
    out.append(f"{title}: {len(rows)}")
    out.extend(f"  {r}" for r in rows)

def diff_lines(path_filter, line_filter=None):
    rows = []
    paths = [p for p in changed if path_filter(p)]
    for p in sorted(paths):
        d = git("diff", "--no-renames", "-U0", base, head, "--", p)
        for l in d.splitlines():
            if l[:1] in "+-" and l[:3] not in ("+++", "---") and l[1:].strip() and not l[1:].lstrip().startswith("#"):
                if line_filter is None or line_filter.search(l):
                    rows.append(f"{p}: {l}")
    return rows

snap = lambda p: bool(re.search(r"(^|/)(__snapshots__|snapshots)/|\.snap(\.new)?$", p))
skip_files = ("ci/skips.tsv", "ci/not-run-in-ci.tsv")
timeout_re = re.compile(r"timeout", re.I)

out.append(f"test-inventory-diff: base {base[:12]} -> head {head[:12]}; {len(changed)} files changed, "
           f"{len(before)} tests in changed files on base, {len(after)} on the candidate")
section("removed tests", [f"{t}" + (" (ignored)" if before[t][0] else "") for t in removed])
section("added tests (a rename is a removed plus an added)", [t + (" [ignored]" if after[t][0] else "") for t in added])
section("newly ignored tests", [t for t in newly_ignored] + [f"{t} (new and ignored)" for t in added_ignored])
section("changed skip lists", diff_lines(lambda p: p in skip_files))
section("changed snapshots", [f"{p} ({ {'A':'added','D':'deleted','M':'modified'}.get(s, s) })" for p, s in sorted(changed.items()) if snap(p)])
section("changed timeouts", diff_lines(
    lambda p: p.endswith(".rs") or bool(re.search(r"\.(test|spec)\.[cm]?[jt]sx?$", p)) or p.startswith("ci/") or p in ("scripts/ci-gates.sh", ".forgectl.yaml"),
    timeout_re))
section("assertion reductions (tests in both, fewer asserts)", [f"{t}: {before[t][1]} -> {after[t][1]}" for t in reduced])
out.append("advisory: the gate does not fail on this report; the reviewer judges it.")
print("\n".join(out))
PY
