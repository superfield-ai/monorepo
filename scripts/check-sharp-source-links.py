#!/usr/bin/env python3
"""check-sharp-source-links.py: every doc link in Sharp's source comments resolves.

Feature sharp-source-headers. A contributor must find a module's contract from
its code. The scan reads the comments of crates/sharp/src/*.rs,
crates/sharp/tests/*.rs and crates/sharp/ts-bridge/*.ts, one comment block (a
run of comment lines, joined) at a time. Four rules:

  1. A cited document (`docs/x.md`, `crates/sharp/docs/x.md`) exists. A
     `docs/` path resolves against crates/sharp, then the repository root.
  2. A section cited after a document (`docs/x.md` §3, §4.1) is a numbered
     heading of it. A quoted name after it (`docs/x.md`, "Name") is a heading
     of it, without its number. A bare `§N` belongs to the first document the
     file cites. A `§N` right after a document's stem (`engineering-plan §7a`)
     belongs to that document. The whitepaper is never cited by number,
     because it was renumbered (scripts/check-sharp-whitepaper-refs.py).
  3. No comment cites a missing `.ts`, `.tsx` or `.md` file, a path of the
     retired TypeScript prototype (`sharp/apps/`, `sharp/tests/harness/`), or
     the "Sharp subsystem" headings docs/architecture.md never had.
  4. The header of every `pub mod` in lib.rs, of the bridge script, and of
     tests/scenarios.rs links a section of a document in crates/sharp/docs.

Run:       python3 scripts/check-sharp-source-links.py [--list] [repo-root]
Selftest:  python3 scripts/check-sharp-source-links.py --selftest
Exits 0 when every link resolves, 1 otherwise.
"""

import os
import re
import sys
import tempfile

CRATE = os.path.join("crates", "sharp")
DOCS = os.path.join(CRATE, "docs")
WHITEPAPER = "whitepaper.md"
# Files whose header must link a crates/sharp/docs section, besides lib.rs's modules.
EXTRA_HEADERS = (os.path.join("ts-bridge", "tsserver-bridge.ts"), os.path.join("tests", "scenarios.rs"))

NUM = r"\d+[a-z]?(?:\.\d+)*"
HEADING = re.compile(r"^#{1,6}\s+(?:(" + NUM + r")\.?\s+)?(.+?)\s*$")
DOC_CITE = re.compile(r"(?<![\w./-])((?:crates/sharp/|\.\./)?docs/[\w./-]+?\.md)\b`?\)?")
SECTIONS_AFTER = re.compile(r"\s*§\s?(" + NUM + r")((?:\s*(?:,|and)\s*§\s?" + NUM + r")*)")
NAME_AFTER = re.compile(r',?\s*"([^"]+)"')
SECTION = re.compile(r"(?<![\w`])(?:([\w-]+)(?:\.md)?`?\)?,?\s+)?§\s?(" + NUM + r")")
FILE_PATH = re.compile(r"(?<![\w./<-])((?:[\w.-]+/)+[\w.-]+\.(?:ts|tsx|md))\b")
RETIRED = re.compile(r"\bsharp/(?:apps|tests/harness)/|Sharp subsystem|§architecture\.md")
PUB_MOD = re.compile(r"^pub mod (\w+);", re.MULTILINE)


def comment_blocks(text, ts):
    """Yield (first line number, joined comment text, is the file header)."""
    block, start, in_doc, header = [], 0, False, True
    for i, line in enumerate(text.splitlines(), 1):
        s = line.strip()
        body = None
        if ts and s.startswith("/**"):
            in_doc = not s.endswith("*/")
            body = s[3:].rstrip("*/").strip()
        elif ts and in_doc:
            if s.endswith("*/"):
                in_doc = False
            body = s.rstrip("*/").lstrip("*").strip()
        elif s.startswith("//"):
            body = s.lstrip("/").lstrip("!").strip()
        if body is not None:
            if not block:
                start = i
            block.append(body)
            continue
        if block:
            yield start, " ".join(block), header
            block = []
        if s:
            header = False
    if block:
        yield start, " ".join(block), header


def outline(path):
    """Return (numbers, names) of the headings of a markdown file outside fences."""
    numbers, names, fence = set(), set(), False
    for line in open(path, encoding="utf-8"):
        if line.lstrip().startswith("```"):
            fence = not fence
            continue
        m = None if fence else HEADING.match(line.rstrip("\n"))
        if m:
            if m.group(1):
                numbers.add(m.group(1))
            names.add(m.group(2))
    return numbers, names


def resolve(repo, cite):
    """The repository-relative path a doc cite names, or None."""
    cite = cite[3:] if cite.startswith("../") else cite
    for base in ("", CRATE) if cite.startswith("crates/") else (CRATE, ""):
        path = os.path.normpath(os.path.join(base, cite))
        if os.path.isfile(os.path.join(repo, path)):
            return path
    return None


def sources(repo):
    crate = os.path.join(repo, CRATE)
    for sub, ext in (("src", ".rs"), ("tests", ".rs"), ("ts-bridge", ".ts")):
        d = os.path.join(crate, sub)
        if os.path.isdir(d):
            for name in sorted(os.listdir(d)):
                if name.endswith(ext):
                    yield os.path.join(sub, name)


def check(repo):
    """Return (links, failures): every resolved link, and every problem."""
    outlines = {}

    def headings(path):
        if path not in outlines:
            outlines[path] = outline(os.path.join(repo, path))
        return outlines[path]

    def section_ok(path, number=None, name=None):
        numbers, names = headings(path)
        return number in numbers if number else name in names

    links, failures, header_ok = [], [], {}
    for rel in sources(repo):
        text = open(os.path.join(repo, CRATE, rel), encoding="utf-8").read()
        primary = None
        header_ok[rel] = False
        for start, block, header in comment_blocks(text, rel.endswith(".ts")):
            where = f"{CRATE}/{rel}:{start}"
            for m in RETIRED.finditer(block):
                failures.append(f"{where}: cites {m.group(0)!r}, which does not exist")
            for m in FILE_PATH.finditer(block):
                path = m.group(1)
                if "docs/" not in path and not os.path.exists(os.path.join(repo, CRATE, path)) \
                        and not os.path.exists(os.path.join(repo, path)):
                    failures.append(f"{where}: cites {path}, which does not exist")
            consumed = []
            for m in DOC_CITE.finditer(block):
                path = resolve(repo, m.group(1))
                if path is None:
                    failures.append(f"{where}: cites {m.group(1)}, which does not exist")
                    continue
                primary = primary or path
                in_docs = os.path.dirname(path) == DOCS
                rest = block[m.end():]
                sm, nm = SECTIONS_AFTER.match(rest), NAME_AFTER.match(rest)
                resolved = False
                if sm:
                    consumed.append((m.end(), m.end() + sm.end()))
                    numbers = [sm.group(1)] + re.findall(NUM, sm.group(2) or "")
                    for n in numbers:
                        if os.path.basename(path) == WHITEPAPER and in_docs:
                            failures.append(f"{where}: cites the whitepaper by number (§{n}); name the heading")
                        elif not section_ok(path, number=n):
                            failures.append(f"{where}: {path} has no section §{n}")
                        else:
                            resolved = True
                            links.append((where, f"{path} §{n}"))
                elif nm:
                    if section_ok(path, name=nm.group(1)):
                        resolved = True
                        links.append((where, f'{path}, "{nm.group(1)}"'))
                    else:
                        failures.append(f'{where}: {path} has no heading "{nm.group(1)}"')
                if header and in_docs and resolved:
                    header_ok[rel] = True
            for m in SECTION.finditer(block):
                if any(a <= m.start(2) < b for a, b in consumed):
                    continue
                stem, n = m.group(1), m.group(2)
                path = None
                if stem and stem != "docs" and os.path.isfile(os.path.join(repo, DOCS, stem + ".md")):
                    path = os.path.join(DOCS, stem + ".md")
                    if stem + ".md" == WHITEPAPER:
                        failures.append(f"{where}: cites the whitepaper by number (§{n}); name the heading")
                        continue
                elif primary:
                    path = primary
                if path is None:
                    failures.append(f"{where}: §{n} names no document; cite the document first")
                elif not section_ok(path, number=n):
                    failures.append(f"{where}: {path} has no section §{n}")
                else:
                    links.append((where, f"{path} §{n}"))
    lib = os.path.join(repo, CRATE, "src", "lib.rs")
    required = [os.path.join("src", m + ".rs") for m in PUB_MOD.findall(open(lib, encoding="utf-8").read())]
    for rel in required + [p for p in EXTRA_HEADERS if os.path.isfile(os.path.join(repo, CRATE, p))]:
        if not header_ok.get(rel):
            failures.append(f"{CRATE}/{rel}: the header links no section of a document in {DOCS}")
    return links, failures


def main(argv):
    listing = "--list" in argv
    args = [a for a in argv if not a.startswith("--")]
    repo = args[0] if args else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    links, failures = check(repo)
    if listing:
        for where, link in links:
            print(f"{where}: {link}")
    for f in failures:
        print(f"FAIL  {f}")
    if failures:
        print(f"Sharp source links: {len(failures)} failure(s) in {len(links)} links.")
        return 1
    print(f"Sharp source links: all {len(links)} links resolve.")
    return 0


DOC = "# Doc\n\n## 1. Intro\n\n## 2. Errors\n\n### 2.1 Codes\n\n## Plain heading\n"
WP = "# WP\n\n## 4. As built\n\n### 4.1 The merge paths as built\n"
GOOD = '//! A module. Contract: `docs/doc.md` §2.\n\npub fn f() {}\n'


def selftest():
    cases = [
        # name, src/a.rs text, expected pass
        ("numbered section", GOOD, True),
        ("subsection and list", "//! `docs/doc.md` §2.1, §1 and §2.\n", True),
        ("quoted heading", '//! `docs/doc.md`, "Plain heading".\n', True),
        ("crate-qualified cite", "//! `crates/sharp/docs/doc.md` §1.\n", True),
        ("whitepaper by heading", '//! `docs/whitepaper.md`, "The merge paths as built".\n', True),
        ("bare section uses the first doc", GOOD + "/// See §2.1.\n", True),
        ("missing document", "//! `docs/gone.md` §1.\n", False),
        ("missing section", "//! `docs/doc.md` §9.\n", False),
        ("missing section in a list", "//! `docs/doc.md` §1, §9.\n", False),
        ("missing quoted heading", '//! `docs/doc.md`, "No such".\n', False),
        ("whitepaper by number", "//! `docs/whitepaper.md` §4.1.\n", False),
        ("whitepaper stem by number", GOOD + "/// Per whitepaper §4.\n", False),
        ("doc stem resolves to its doc", GOOD + "/// Per doc §9.\n", False),
        ("bare section, no doc", "//! The thing (§2).\n", False),
        ("bare section missing in primary", GOOD + "/// See §7.\n", False),
        ("header without a section", "//! `docs/doc.md` describes it.\n", False),
        ("header without a doc", "//! A module.\n", False),
        ("doc link only below the header", "//! A module.\n\nuse x;\n\n/// `docs/doc.md` §1.\n", False),
        ("retired TS source", GOOD + "/// Ports `sharp/apps/client/src/merge/index.ts`.\n", False),
        ("retired harness dir", GOOD + "/// Port of `sharp/tests/harness/`.\n", False),
        ("missing ts file", GOOD + "/// Mirrors harness/types.ts.\n", False),
        ("existing ts file", GOOD + "/// Spawns `ts-bridge/tsserver-bridge.ts`.\n", True),
        ("Sharp subsystem heading", GOOD + "//! §architecture.md — Sharp subsystem (x)\n", False),
        ("code is not a comment", GOOD + 'const A: &str = "(§7)";\n', True),
    ]
    bad = 0
    with tempfile.TemporaryDirectory() as tmp:
        for name, text, want in cases:
            repo = os.path.join(tmp, re.sub(r"\W+", "-", name))
            for d in ("docs", "src", "ts-bridge"):
                os.makedirs(os.path.join(repo, CRATE, d))
            open(os.path.join(repo, DOCS, "doc.md"), "w").write(DOC)
            open(os.path.join(repo, DOCS, WHITEPAPER), "w").write(WP)
            open(os.path.join(repo, CRATE, "ts-bridge", "tsserver-bridge.ts"), "w").write(
                "/**\n * Bridge. `docs/doc.md` §1.\n */\nexport {};\n")
            open(os.path.join(repo, CRATE, "src", "lib.rs"), "w").write(
                "//! Lib. `docs/doc.md` §1.\n\npub mod a;\n")
            open(os.path.join(repo, CRATE, "src", "a.rs"), "w").write(text)
            _, failures = check(repo)
            got = not failures
            if got != want:
                bad += 1
                print(f"selftest FAIL  {name}: expected {'pass' if want else 'fail'}, got {failures}")
    # The defeat run: the live tree must yield resolved links, or the scan matches nothing.
    repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    links, _ = check(repo)
    if len(links) < 50:
        bad += 1
        print(f"selftest FAIL  the live tree yields {len(links)} links: the cite pattern is broken")
    if bad:
        return 1
    print(f"check-sharp-source-links selftest: {len(cases)} cases passed.")
    return 0


if __name__ == "__main__":
    if "--selftest" in sys.argv[1:]:
        sys.exit(selftest())
    sys.exit(main(sys.argv[1:]))
