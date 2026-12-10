#!/usr/bin/env python3
"""The workspace check on tests that return early or never start (`self-skipping-tests-declared-everywhere`).

libtest discards the output of a passing test, so a test that returns early for a missing prerequisite shows `ok`
and proves nothing. The rule (docs/engineering-strategy.md, "None of these tests skip silently"): such a test says
`not run: <test>: <prerequisite>` through a recorder that also appends it to FORGE_TEST_SKIP_LOG, which
ci/skips.sh gates and the CI report lists as skipped, and it is declared. This script reads source, never runs
cargo, and fails on four things (the first by file and line):

  1. A hand-written skip line. A `println!`, `eprintln!` or `writeln!(stderr, ..)` in test code whose first string
     starts with `not run`, `skip`, `skipping`, `[skip]` or `PREREQUISITE SKIPPED` (any case). Use a recorder:
     `forge_test_skip::skipping!` or `not_run_without!` (ctl), `fastenv::conformance::record_skip` (fastenv, melt,
     ccsd), `melt_runtime::record_skip` (platform), or ci/skip_log.rs (sharp, cdp-runner, wham-cdp). A line that
     reports part of a test that did run says `part of the test not run` or `step not run`, which this check
     leaves alone.
  2. A recorder call in a file whose tests have no row in ci/skips.tsv (or in ci/not-run-in-ci.tsv, which names
     the tests the lane never starts: they can only skip in a hand run). The row's name is
     `<crate>::<libtest name>`: the crate is the file stem under tests/, or a target of the file's package, and a
     file inside src/ must also name its module (`::<file stem>::`) in the row.
  3. A test marked `#[ignore]` with no row in ci/not-run-in-ci.tsv: an ignored test never starts, so it is not-run
     by definition and the lane names it.

  skip-sites.py [--root DIR]    scan the tracked .rs files under DIR (default: the repository), and read DIR's
                                ci/skips.tsv and ci/not-run-in-ci.tsv. Exit 1 on any finding.

  4. A #[test] of a [[test]] target whose required feature is off by default and that no CI step turns on
     (ENABLED_IN_CI), with no row in ci/not-run-in-ci.tsv: the target is never built, so the test never starts.

ci/skip-sites-selftest.sh holds the defeat runs.
"""
import os
import re
import subprocess
import sys

# The files that define a recorder write the line by hand, on purpose.
DEFINES = {
    "ctl/crates/test-skip/src/lib.rs",
    "crates/fastenv/src/conformance/mod.rs",
    "crates/fastenv/tests/support/not_run.rs",
    "ci/skip_log.rs",
}
PRINT = re.compile(r"\b(?:e?print(?:ln)?|writeln)!\(\s*(?:(?:std::)?io::stderr\(\)\s*,\s*)?(?=\")")
SKIP_LINE = re.compile(r'^"(?:LOUD:\s*)?(?:not run|skip|\[skip\]|PREREQUISITE SKIPPED)', re.I)
RECORDER = re.compile(
    r"\bskipping!\(|\brecord_skip\(|\bforge_test_skip::record\(|\bskip_log::record_skip\(|\bnot_run\(")
TEST_MOD = re.compile(r"#\[cfg\(test\)\]\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([a-z]+\))?\s+)?mod\s")
IGNORE = re.compile(r"^\s*#\[ignore\b")
FN = re.compile(r"^\s*(?:pub(?:\([a-z]+\))?\s+)?(?:async\s+)?fn\s+([A-Za-z0-9_]+)")


def files_under(root):
    out = subprocess.run(["git", "ls-files", "--cached", "--others", "--exclude-standard", "*.rs"],
                         cwd=root, capture_output=True, text=True, check=True).stdout.split("\n")
    return sorted(f for f in out if f and os.path.exists(os.path.join(root, f)))


def is_test_file(path):
    base = os.path.basename(path)
    return ("/tests/" in "/" + path or base.endswith("_tests.rs") or base == "tests.rs"
            or path.startswith("tests/"))


def test_region_start(path, text):
    """Offset where test code begins: 0 for a test file, the first #[cfg(test)] otherwise, -1 for none."""
    if is_test_file(path):
        return 0
    m = TEST_MOD.search(text)
    return m.start() if m else -1


def line_of(text, offset):
    return text.count("\n", 0, offset) + 1


def table(root, name):
    path = os.path.join(root, "ci", name)
    rows = []
    if os.path.exists(path):
        for line in open(path, errors="replace"):
            if line.startswith("#") or not line.strip():
                continue
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 2 and parts[1].strip():
                rows.append(parts[0])
    return rows


def package_names(root, path):
    """The target names a file's tests can report as their crate: the package, its lib and its bins."""
    d = os.path.dirname(path)
    while True:
        manifest = os.path.join(root, d, "Cargo.toml")
        if os.path.exists(manifest):
            text = open(manifest, errors="replace").read()
            if re.search(r"^\[package\]", text, re.M):
                names = set()
                m = re.search(r"^\[package\][^\[]*?^name\s*=\s*\"([^\"]+)\"", text, re.M | re.S)
                if m:
                    names.add(m.group(1).replace("-", "_"))
                for m in re.finditer(r"^\[(?:lib|\[bin\])\][^\[]*?^name\s*=\s*\"([^\"]+)\"", text, re.M | re.S):
                    names.add(m.group(1).replace("-", "_"))
                for m in re.finditer(r"^\[\[bin\]\]\s*\n(?:[^\[]*?)^name\s*=\s*\"([^\"]+)\"", text, re.M | re.S):
                    names.add(m.group(1).replace("-", "_"))
                return names, d
        if not d:
            return set(), ""
        d = os.path.dirname(d)


def declared(rows, path, root):
    """True when ci/skips.tsv has a row this file's tests can have produced."""
    base = os.path.basename(path)
    stem = base[:-3]
    parts = path.split("/")
    names, pkg_dir = package_names(root, path)
    if parts[0] == "ctl" and len(parts) == 3 and parts[1] == "tests":
        # ctl's root tests are modules of one test executable, `binary` (ctl/tests/binary.rs).
        crates = {"binary"}
        module = stem
    elif "src" in parts[:-1] and "tests" in parts[parts.index("src"):-1]:
        # src/tests/x.rs is `include!`d into the crate's own `tests` module, so its name is not the file's.
        crates = names
        module = None
    elif "tests" in parts[:-1] and os.path.dirname(path).rsplit("/", 1)[-1] == "tests":
        crates = {stem}
        module = None
    elif "tests" in parts[:-1]:
        # tests/<dir>/mod.rs or tests/<dir>/x.rs is a support module: any test executable beside it can run it.
        base_dir = os.path.join(root, *parts[: parts.index("tests") + 1])
        crates = {f[:-3] for f in os.listdir(base_dir) if f.endswith(".rs")}
        crates.add(parts[parts.index("tests") + 1])
        module = None
    else:
        crates = names
        module = parts[-2] if stem in ("mod", "lib", "main") else stem
        if stem in ("lib", "main") or stem == "tests" or stem.endswith("_tests"):
            # An `_tests` file is a module declared with #[path] under any name: the crate alone says where.
            module = None
    for row in rows:
        head, _, rest = row.partition("::")
        if head not in crates:
            continue
        if module is None or f"::{module}::" in "::" + rest or rest.startswith(module + "::"):
            return True
        # An include of a `tests` module under another name keeps the crate only: accept the crate-level row for
        # a file named tests.rs or *_tests.rs, whose module path the libtest name spells in full.
    return False


# Features some CI step turns on for a package: its targets behind them do start (scripts/ci-gates.sh).
ENABLED_IN_CI = {("sharp", "non-selection-verbs")}
TEST_FN = re.compile(r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+([A-Za-z0-9_]+)")
TEST_ATTR = re.compile(r"^\s*#\[([A-Za-z0-9_]+::)*test([\](]|\s*\()")


def tests_in(text):
    armed = False
    for i, line in enumerate(text.split("\n")):
        if TEST_ATTR.match(line):
            armed = True
            continue
        if re.match(r"^\s*(#|//|$)", line):
            continue
        m = TEST_FN.match(line)
        if armed and m:
            yield i + 1, m.group(1)
        armed = False


def gated_targets(root):
    """(file, features) of each [[test]] target that needs a feature which is off by default and in no CI step."""
    out = subprocess.run(["git", "ls-files", "--cached", "--others", "--exclude-standard", "*Cargo.toml"],
                         cwd=root, capture_output=True, text=True, check=True).stdout.split("\n")
    for manifest in sorted(m for m in out if m):
        text = open(os.path.join(root, manifest), errors="replace").read()
        directory = os.path.dirname(manifest)
        package = re.search(r"^\[package\][^\[]*?^name\s*=\s*\"([^\"]+)\"", text, re.M | re.S)
        default = re.search(r"^default\s*=\s*\[([^\]]*)\]", text, re.M)
        default = set(re.findall(r'"([^"]+)"', default.group(1))) if default else set()
        for block in re.finditer(r"^\[\[test\]\]\n(.*?)(?=^\[|\Z)", text, re.M | re.S):
            body = block.group(1)
            need = re.search(r"required-features\s*=\s*\[([^\]]*)\]", body)
            if not need:
                continue
            feats = set(re.findall(r'"([^"]+)"', need.group(1)))
            if feats <= default or any((package and package.group(1), f) in ENABLED_IN_CI for f in feats):
                continue
            name = re.search(r'name\s*=\s*"([^"]+)"', body).group(1)
            path = re.search(r'path\s*=\s*"([^"]+)"', body)
            rel = path.group(1) if path else f"tests/{name}.rs"
            yield os.path.normpath(os.path.join(directory, rel)), sorted(feats)


def ignored_tests(text):
    lines = text.split("\n")
    for i, line in enumerate(lines):
        if IGNORE.match(line):
            for j in range(i + 1, min(i + 8, len(lines))):
                m = FN.match(lines[j])
                if m:
                    yield i + 1, m.group(1)
                    break


def main():
    root = os.getcwd()
    if "--root" in sys.argv:
        root = sys.argv[sys.argv.index("--root") + 1]
    skips = table(root, "skips.tsv")
    not_run = table(root, "not-run-in-ci.tsv")
    findings = []
    for path in files_under(root):
        if path in DEFINES:
            continue
        text = open(os.path.join(root, path), errors="replace").read()
        start = test_region_start(path, text)
        if start < 0:
            continue
        for m in PRINT.finditer(text, start):
            if SKIP_LINE.match(text[m.end():m.end() + 60]):
                findings.append(f"{path}:{line_of(text, m.start())}: a hand-written skip line; "
                                "use a recorder so the skip reaches FORGE_TEST_SKIP_LOG")
        region = text[start:]
        if RECORDER.search(region) and not declared(skips, path, root) and not any(
                r.split("::")[0] == path for r in not_run):
            findings.append(f"{path}: records a skip, and ci/skips.tsv has no row for a test of this file "
                            "(<crate>::<libtest name>, with the module of a file under src/)")
        for line, name in ignored_tests(text):
            if not any(r.split("::")[0] == path and r.rsplit("::", 1)[-1] == name for r in not_run):
                findings.append(f"{path}:{line}: #[ignore] test {name} has no row in ci/not-run-in-ci.tsv")
    for path, feats in gated_targets(root):
        if not os.path.exists(os.path.join(root, path)):
            continue
        for line, name in tests_in(open(os.path.join(root, path), errors="replace").read()):
            if not any(r.split("::")[0] == path and r.rsplit("::", 1)[-1] == name for r in not_run):
                findings.append(f"{path}:{line}: test {name} is behind feature {', '.join(feats)}, which no CI "
                                "step turns on, and has no row in ci/not-run-in-ci.tsv")
    for f in findings:
        print(f"skip-sites: {f}", file=sys.stderr)
    if findings:
        print(f"skip-sites: {len(findings)} finding(s)", file=sys.stderr)
        return 1
    print("skip-sites: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
