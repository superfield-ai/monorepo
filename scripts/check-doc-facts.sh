#!/usr/bin/env bash
# scripts/check-doc-facts.sh — the statements Rust tests read from documents, checked with no build
# (ci-docs-lane-without-cargo-and-docs-only-refusals, docs/technical/ci-strategy.md "The doc-facts check").
#
#   bash scripts/check-doc-facts.sh           # every mirrored check, then the reader-set guard
#   bash scripts/check-doc-facts.sh --list    # one line per row: mode, kind, reader, check, note
#   bash scripts/check-doc-facts.sh <check>   # one mirrored check
#
# The docs lane runs no cargo, so a Rust test that reads a document does not run on a docs-only change. Each such reader
# has one row below. `mirrored`: the named check here compares the same statements, so the docs lane still holds them.
# `code-lane`: the Rust test is the only check, and it runs when a code change next reaches its package, and at the
# release gate. A disagreement prints a `problem:` line and exits 1.
#
# The guard fails, naming the file, when the rows differ from the readers on the tree. A row's kind says where the
# readers of that kind are found:
#   embed   a .rs file with a tests-only include_str! or include_bytes! of a document (scripts/ci-scope.sh --embeds). A
#           document that shipped code embeds is code, so its readers need no row.
#   reads   a `[package.metadata.ci] reads` entry that is a document or a directory holding one. A `scans` entry counts
#           when the whole entry is inside the documents.
#   module  a module of ctl/tests/docs_tests.rs, except the helpers in ctl/tests/support.
#   hand    a file that reads a document at run time and declares nothing. The row is added by hand. The guard checks
#           only that the file exists and names the document.
#   tool    a command that reads documents.
# A new reader: add its row here, mirrored where the statement is a plain text one.
#
# Needs python3 (3.11 or later) with PyYAML. Reads files only. Self-test: tests/doc-facts-selftest.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -le 1 ] || { echo "usage: check-doc-facts.sh [--list | <check>]" >&2; exit 2; }
python3 - "${1:-}" <<'PY'
import os, re, subprocess, sys, tomllib

# mode | kind | reader | check | note
ROWS = """
mirrored  | embed  | ccsd/crates/core/src/pg_rotation.rs | adr-0014-coverage | ADR 0014 coverage table
mirrored  | embed  | ccsd/crates/core/src/capture_source_monitor_tests.rs | ccsd-capture-sources | ccsd architecture.md names each capture source
mirrored  | embed  | crates/fastenv/src/grant.rs | fastenv-refusal-texts | the two refusal texts of redesign-architecture.md
code-lane | embed  | crates/fastenv/tests/org_vm.rs | - | ext-vm-design.md headings against the design record, which is computed
mirrored  | hand   | platform/src/payments.rs | platform-vendor-guard | platform/docs/billing.md names no payment vendor outside its record
code-lane | hand   | melt/crates/melt-cli/src/new.rs | - | melt/CHANGELOG.md
code-lane | hand   | melt/crates/melt-cli/tests/changelog_tags.rs | - | melt/CHANGELOG.md
code-lane | hand   | melt/crates/melt-cli/src/dev_ccsd/tests.rs | - | melt/docs/design/deploy.md
code-lane | hand   | melt/crates/melt-cli/src/native_deploy/accounts_tests.rs | - | melt/docs/design/deploy.md
code-lane | hand   | melt/crates/melt-test/tests/docs_structure.rs | - | melt/docs/decisions.md
code-lane | hand   | melt/examples/web-reference/tests/web_reference.rs | - | melt/README.md
code-lane | hand   | platform/tests/hosted_host_target.rs | - | platform/docs/operator-runbook.md
code-lane | reads  | melt/crates/melt-cli/Cargo.toml#platform/docs/operator-runbook.md | - | the upgrade and hung-lock steps, run
code-lane | reads  | platform/Cargo.toml#blueprint/docs/research-program.md | - | the promotion thresholds
code-lane | reads  | studio/chord-server-rs/Cargo.toml#chord | - | the pinned Chord contract
code-lane | reads  | studio/chord-server-rs/Cargo.toml#studio/chord | - | the pinned Chord contract
code-lane | reads  | crates/contextctl/Cargo.toml#ctl/docs/contextctl | - | the contextctl documents
code-lane | reads  | crates/contextctl/Cargo.toml#ctl/examples | - | the examples, which hold documents
code-lane | reads  | ccsd/crates/audit/Cargo.toml#ccsd/docs/code-reviews | - | the security review records
code-lane | module | ctl/tests/docs_tests.rs#ci_isolation_backends_doc | - |
code-lane | module | ctl/tests/docs_tests.rs#consumer_first_gate | - |
code-lane | module | ctl/tests/docs_tests.rs#control_flow_docs_match_code | - |
code-lane | module | ctl/tests/docs_tests.rs#flow_crates_decision | - |
code-lane | module | ctl/tests/docs_tests.rs#flowd_v2_conformance | - |
code-lane | module | ctl/tests/docs_tests.rs#group_path_ownership | - |
code-lane | module | ctl/tests/docs_tests.rs#guard_defeat_table_doc | - |
code-lane | module | ctl/tests/docs_tests.rs#no_root_doc | - |
code-lane | module | ctl/tests/docs_tests.rs#no_root_paths_doc | - |
code-lane | module | ctl/tests/docs_tests.rs#remove_feature_command | - |
code-lane | module | ctl/tests/docs_tests.rs#sandboxed_round_record_doc | - |
code-lane | module | ctl/tests/docs_tests.rs#select_batch_touchpoints | - |
code-lane | module | ctl/tests/docs_tests.rs#shell_commands | - |
code-lane | module | ctl/tests/docs_tests.rs#single_binary_name | - |
code-lane | module | ctl/tests/docs_tests.rs#sparse_group_worktrees | - |
code-lane | module | ctl/tests/docs_tests.rs#test_cwd_hygiene | - |
code-lane | module | ctl/tests/docs_tests.rs#trunk_arbiter | - |
code-lane | module | ctl/tests/docs_tests.rs#waiting_feature_doc | - |
code-lane | tool   | melt check | - | every Melt dependency has a line in melt/docs/deps.md, and architecture.md names every crate
"""
rows = [tuple(c.strip() for c in line.split("|")) for line in ROWS.strip().splitlines()]


class Problem(Exception):
    pass


def read(path):
    try:
        with open(path, encoding="utf-8") as fh:
            return fh.read()
    except OSError as e:
        raise Problem(f"{path} cannot be read: {e.strerror}")


def find(pattern, path, what, flags=re.S):
    m = re.search(pattern, read(path), flags)
    if not m:
        raise Problem(f"{path} no longer holds {what}, so this check has nothing to compare: update it with the code")
    return m.group(1)


STRING = r'"((?:\\.|[^"\\])*)"'


def adr_0014_coverage():
    code, adr = "ccsd/crates/core/src/pg_rotation.rs", "ccsd/docs/adr/0014-postgres-rotation-model.md"
    text = read(adr)
    # The statements the Rust test names, word for word.
    said = re.findall(r"adr\.contains\(\s*" + STRING, find(
        r"fn the_adr_coverage_table_agrees_with_the_code\(\) \{(.*?)\n    \}", code, "the ADR test"))
    if not said:
        raise Problem(f"{code}: the ADR test names no statement")
    for want in said:
        if want not in text:
            yield f"{adr} does not hold '{want}', which {code} expects"
    # Each adapter's three operations, from the table the code answers with.
    table = find(r"pub const ROTATION_COVERAGE[^=]*= &\[(.*?)\n\];", code, "ROTATION_COVERAGE")
    entries = re.findall(r'\(\s*"([a-z-]+)",\s*(true|false),\s*(true|false),\s*(true|false),', table)
    if not entries:
        raise Problem(f"{code}: ROTATION_COVERAGE has no entry this check can read")
    labels = {"postgres-role-password": "Postgres role password", "github-app-private-key": "GitHub App private key"}
    for name, *flags in entries:
        label = labels.get(name)
        cells = [[c.strip() for c in line.strip("| ").split("|")] for line in text.splitlines()
                 if label and line.startswith(f"| {label}")]
        want = ["yes" if f == "true" else "no" for f in flags]
        got = [re.split(r"\W", c, maxsplit=1)[0] for c in cells[0][1:4]] if len(cells) == 1 else None
        if got != want:
            yield f"{adr}: the row of {name} reads {got}, and {code} says {want}"


def ccsd_capture_sources():
    code, doc = "ccsd/crates/core/src/capture_source.rs", "ccsd/docs/architecture.md"
    text = read(doc)
    built = re.findall(r"\w+", find(r"pub const BUILT: \[Declared; \d+\] = \[(.*?)\];", code, "BUILT"))
    not_built = re.findall(r'\(\s*"([^"]+)",', find(r"pub const NOT_BUILT:[^=]*= \[(.*?)\n\];", code, "NOT_BUILT"))
    if not built or not not_built:
        raise Problem(f"{code}: BUILT or NOT_BUILT is empty")
    for name in built:
        adapter = find(rf'const {name}: Declared = Declared \{{.*?\badapter: "([^"]+)"', code, f"the adapter of {name}")
        if adapter not in text:
            yield f"{doc} omits the capture adapter {adapter}"
    for kind in not_built:
        if f"`{kind}`" not in text:
            yield f"{doc} omits the unsupported capture source `{kind}`"


def fastenv_refusal_texts():
    code, doc = "crates/fastenv/src/grant.rs", "crates/fastenv/docs/redesign-architecture.md"
    text = read(doc)
    for name in ("SECTION_3", "SECTION_4"):
        want = find(rf"const {name}: &str = {STRING};", code, name)
        if "\\" in want:
            raise Problem(f"{code}: {name} holds an escape this check does not read")
        if f"```text\n{want}\n```" not in text:
            yield f"{doc} does not hold the refusal text {name} of {code}"


def platform_vendor_guard():
    code, doc = "platform/src/payments.rs", "platform/docs/billing.md"
    record = find(r'const VENDOR_RECORD: &str = "([^"]+)"', code, "VENDOR_RECORD")
    listed = find(r"let vendors = \[(.*?)\n        \];", code, "the vendor list")
    vendors = ["".join(re.findall(r'"([^"]*)"', part)) for part in re.findall(r"\[(.*?)\]\.concat\(\)", listed)]
    if not vendors:
        raise Problem(f"{code}: the vendor list is empty")
    in_record, recorded = False, False
    for n, line in enumerate(read(doc).splitlines(), 1):
        if line.startswith("#"):
            in_record = line.startswith(record)
            recorded = recorded or in_record
        if in_record:
            continue
        rest = re.sub(r"payment_adapter_[a-z0-9_]*", "", line.lower())
        for v in vendors:
            if v in rest:
                yield f"{doc}:{n} names the vendor {v} outside '{record.strip()}'"
    if not recorded:
        yield f"{doc} has no '{record.strip()}' heading"


CHECKS = {
    "adr-0014-coverage": adr_0014_coverage,
    "ccsd-capture-sources": ccsd_capture_sources,
    "fastenv-refusal-texts": fastenv_refusal_texts,
    "platform-vendor-guard": platform_vendor_guard,
}


def tree():
    """Every tracked and untracked file, or every file outside the build and package directories without git."""
    run = subprocess.run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    if run.returncode == 0:
        return [f for f in run.stdout.decode("utf-8", "surrogateescape").split("\0") if f and os.path.exists(f)]
    out = []
    for base, dirs, files in os.walk("."):
        dirs[:] = [d for d in dirs if d not in ("target", "node_modules", ".git")]
        out += [os.path.normpath(os.path.join(base, f)) for f in files]
    return out


def docs_globs():
    import yaml

    # `**/x` is x at any depth, and `d/**` is everything under d: the two forms the docs profile uses.
    profiles = ((yaml.safe_load(read(".forgectl.yaml")) or {}).get("ci") or {}).get("profiles") or []
    for profile in profiles:
        if profile.get("name") == "docs":
            return profile.get("when_only") or []
    raise Problem(".forgectl.yaml names no docs profile")


def readers():
    """{kind: {reader}} as the tree has them, and one problem per embedded document that is missing."""
    out = {"embed": set(), "reads": set(), "module": set()}
    run = subprocess.run(["bash", "scripts/ci-scope.sh", "--embeds"], stdout=subprocess.PIPE, text=True)
    if run.returncode != 0 or not run.stdout.strip():
        raise Problem("scripts/ci-scope.sh --embeds failed or found no embed")
    embeds = [line.split("\t") for line in run.stdout.splitlines()]
    shipped = {doc for doc, _, kind in embeds if kind == "shipped"}
    missing = [f"{rs} embeds {doc}, which does not exist" for doc, rs, _ in embeds if not os.path.isfile(doc)]
    out["embed"] = {rs for doc, rs, _ in embeds if doc not in shipped}

    globs = docs_globs()
    regexes = []
    for g in globs:
        body = re.escape(g).replace(r"\*\*/", "(?:.*/)?").replace(r"\*\*", ".*").replace(r"\*", "[^/]*")
        regexes.append(re.compile(body))
    is_doc = lambda p: any(r.fullmatch(p) for r in regexes) and p not in shipped
    files = tree()
    for manifest in [f for f in files if os.path.basename(f) == "Cargo.toml"]:
        try:
            ci = (((tomllib.loads(read(manifest)).get("package") or {}).get("metadata") or {}).get("ci")) or {}
        except tomllib.TOMLDecodeError as e:
            raise Problem(f"{manifest} cannot be read: {e}")
        for entry in ci.get("reads", []):
            path = entry.rstrip("/")
            real = os.path.relpath(os.path.realpath(path), os.path.realpath("."))
            if is_doc(path) or any(f.startswith(real + "/") and is_doc(f) for f in files):
                out["reads"].add(f"{manifest}#{path}")
        for entry in ci.get("scans", []):
            path = entry.rstrip("/")
            if is_doc(path) or (os.path.isdir(path) and is_doc(path + "/any")):
                out["reads"].add(f"{manifest}#{path}")
    docs_tests = "ctl/tests/docs_tests.rs"
    text = re.sub(r"//[^\n]*", "", read(docs_tests))
    for attrs, name in re.findall(r"((?:#\[[^\]]*\]\s*)*)\bmod\s+(\w+)\s*;", text):
        if name != "support" and '"support/' not in attrs:
            out["module"].add(f"{docs_tests}#{name}")
    return out, missing


def guard():
    found, missing = readers()
    yield from missing
    seen = set()
    for mode, kind, reader, check, note in rows:
        if (kind, reader) in seen:
            yield f"{reader} has two {kind} rows"
        seen.add((kind, reader))
        if mode not in ("mirrored", "code-lane") or (mode == "mirrored") != (check in CHECKS):
            yield f"{reader}: the row reads {mode} with the check '{check}'"
        if kind in found and reader not in found[kind]:
            what = {"embed": "embeds no document of the docs lane", "module": "is no module on the tree",
                    "reads": "is no declared read of a document"}[kind]
            yield f"{reader} has a row and {what}: remove the row"
        elif kind == "hand":
            doc = note.split()[0] if mode == "code-lane" else "platform/docs/billing.md"
            if not os.path.isfile(reader) or os.path.basename(doc) not in read(reader) or not os.path.isfile(doc):
                yield f"{reader} has a row for {doc}, and the file, the document or the read is gone: fix the row"
        elif kind not in found and kind != "tool":
            yield f"{reader}: the row has the unknown kind {kind}"
    for kind, there in found.items():
        for reader in sorted(there - {r for _, k, r, _, _ in rows if k == kind}):
            yield f"{reader} reads a document and has no row in scripts/check-doc-facts.sh: add one"


def run(name, check):
    problems = 0
    try:
        for problem in check():
            print(f"problem: {name}: {problem}")
            problems += 1
    except Problem as e:
        print(f"problem: {name}: {e}")
        problems += 1
    if not problems:
        print(f"ok: {name}")
    return problems


asked = sys.argv[1]
if asked == "--list":
    for row in rows:
        print("\t".join(row).rstrip())
    sys.exit(0)
if asked and asked not in CHECKS:
    print(f"check-doc-facts: no check named {asked}. The checks: {' '.join(CHECKS)}", file=sys.stderr)
    sys.exit(2)
todo = {asked: CHECKS[asked]} if asked else {**CHECKS, "reader-set": guard}
bad = sum(run(name, check) for name, check in todo.items())
sys.exit(1 if bad else 0)
PY
