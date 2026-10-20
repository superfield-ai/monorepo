#!/usr/bin/env python3
"""check-sharp-whitepaper-refs.py: every whitepaper section reference in Sharp's docs resolves.

Feature sharp-docs-merge-model. The whitepaper was renumbered, and a number
that still resolves can land on an unrelated section. So a reference names the
section by its heading, the convention branch-semantics.md uses:
`whitepaper.md, "The merge paths as built"`. Three rules, checked per
paragraph (a run of non-blank lines, joined, so a reference may wrap):

  1. Outside whitepaper.md, a whitepaper section is never cited by number
     (`whitepaper §6.7`, `§2.1 of the whitepaper`).
  2. A quoted name after a whitepaper mention is a heading of whitepaper.md,
     without its number.
  3. Inside whitepaper.md, a bare `§N` resolves to a numbered heading, and a
     quoted name after it (`§5, "Landing without a merge queue"`) is a
     heading or a bold run-in lead inside that section. A `§N` right after
     another document's name belongs to that document and is skipped.

Run:       python3 scripts/check-sharp-whitepaper-refs.py [--list] [repo-root]
Selftest:  python3 scripts/check-sharp-whitepaper-refs.py --selftest
Exits 0 when every reference resolves, 1 otherwise.
"""

import os
import re
import sys
import tempfile

DOCS = os.path.join("crates", "sharp", "docs")
WHITEPAPER = "whitepaper.md"

HEADING = re.compile(r"^(#{2,4})\s+(?:(\d+(?:\.\d+)*)\.?\s+)?(.+?)\s*$")
# A whitepaper mention, then optional link target, backtick, possessive or
# closing parenthesis, then the reference itself.
MENTION = r"\bwhitepaper(?:\.md)?\]?(?:\(\./whitepaper\.md\))?`?(?:'s)?\)?"
BY_NUMBER = re.compile(
    MENTION + r"[,:]?\s*\(?§\s?\d"
    # "the whitepaper's root axiom (§1.1)", "the whitepaper fixes (§1.1)"
    + r"|\bwhitepaper(?:'s)?(?:\s+[\w-]+){1,3}\s+\(§\s?\d"
    + r"|§\s?\d[\d.]*\s+of\s+the\s+whitepaper",
    re.IGNORECASE,
)
BY_NAME = re.compile(MENTION + r"[,:]?\s*\(?\"([^\"]+)\"", re.IGNORECASE)
# Inside the whitepaper: §N, optionally followed by `, "Name"`.
INTERNAL = re.compile(r"(?<![\w.`])(\S+\s+)?§\s?(\d+(?:\.\d+)*)(?:,\s*\"([^\"]+)\")?")
OTHER_DOC = re.compile(r"[\w-]+\.md`?\)?,?$|research$|design$", re.IGNORECASE)


def paragraphs(text):
    """Yield (first line number, joined text) for each paragraph outside fences."""
    block, start, fence = [], 0, False
    for i, line in enumerate(text.splitlines(), 1):
        if line.lstrip().startswith("```"):
            fence = not fence
            continue
        if fence:
            continue
        if line.strip():
            if not block:
                start = i
            block.append(line.strip())
        elif block:
            yield start, " ".join(block)
            block = []
    if block:
        yield start, " ".join(block)


def outline(text):
    """Return (names, sections): every heading name, and number -> body text."""
    names, sections, current, body = set(), {}, None, []
    fence = False
    for line in text.splitlines():
        if line.lstrip().startswith("```"):
            fence = not fence
        m = None if fence else HEADING.match(line)
        if m:
            if current:
                sections[current] = "\n".join(body)
            names.add(m.group(3))
            current, body = m.group(2), []
            continue
        body.append(line)
    if current:
        sections[current] = "\n".join(body)
    return names, sections


def section_text(sections, number):
    """The body of `number` and of every subsection under it."""
    return "\n".join(v for k, v in sections.items() if k == number or k.startswith(number + "."))


def check(repo):
    """Return (refs, failures)."""
    docs = os.path.join(repo, DOCS)
    wp = open(os.path.join(docs, WHITEPAPER), encoding="utf-8").read()
    names, sections = outline(wp)
    refs, failures = [], []
    for name in sorted(os.listdir(docs)):
        if not name.endswith(".md"):
            continue
        text = open(os.path.join(docs, name), encoding="utf-8").read()
        for start, para in paragraphs(text):
            where = f"{DOCS}/{name}:{start}"
            if name == WHITEPAPER:
                for m in INTERNAL.finditer(para):
                    before, number, quoted = m.group(1) or "", m.group(2), m.group(3)
                    if OTHER_DOC.search(before.strip()):
                        continue
                    refs.append((where, f"§{number}"))
                    if number not in sections:
                        failures.append(f"{where}: §{number} is no heading of the whitepaper")
                    elif quoted and quoted not in names and f"**{quoted}**" not in section_text(sections, number):
                        failures.append(f'{where}: §{number} has no section or lead named "{quoted}"')
                continue
            for m in BY_NUMBER.finditer(para):
                refs.append((where, m.group(0)))
                failures.append(f"{where}: cites the whitepaper by number ({m.group(0)!r}); name the heading")
            for m in BY_NAME.finditer(para):
                refs.append((where, m.group(1)))
                if m.group(1) not in names:
                    failures.append(f'{where}: whitepaper has no heading "{m.group(1)}"')
    return refs, failures


def main(argv):
    listing = "--list" in argv
    args = [a for a in argv if not a.startswith("--")]
    repo = args[0] if args else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    refs, failures = check(repo)
    if listing:
        for where, ref in refs:
            print(f"{where}: {ref}")
    for f in failures:
        print(f"FAIL  {f}")
    if failures:
        print(f"Sharp whitepaper refs: {len(failures)} failure(s) in {len(refs)} references.")
        return 1
    print(f"Sharp whitepaper refs: all {len(refs)} references resolve.")
    return 0


WP = """# Sharp

## 4. Sharp v1: what exists today

### 4.1 The merge paths as built

See §5, "Landing without a merge queue", and `git-backed-design.md` §14.

## 5. What the protocol unlocks

**Landing without a merge queue** [design target].
"""


def selftest():
    cases = [
        # name, doc text, whitepaper text, expected pass
        ("named heading", 'See whitepaper.md, "The merge paths as built".\n', WP, True),
        ("named heading in backticks", 'See (`whitepaper.md`, "What the protocol unlocks").\n', WP, True),
        ("named heading wraps a line", 'See `whitepaper.md`, "The merge\npaths as built".\n', WP, True),
        ("unknown heading", 'See whitepaper.md, "The three-tier merge".\n', WP, False),
        ("number", "See whitepaper §4.1.\n", WP, False),
        ("number after link", "See [whitepaper](./whitepaper.md) §5.\n", WP, False),
        ("number after the name", "See §2.1 of the whitepaper.\n", WP, False),
        ("number after a phrase", "The whitepaper's root axiom (§1.1) rejects it.\n", WP, False),
        ("number in a fence is an example", "```\nwhitepaper §9\n```\n", WP, True),
        ("other doc's number", "See `git-backed-design.md` §14.\n", WP, True),
        ("internal ref resolves", "", WP, True),
        ("internal ref to a missing number", "", WP + "\nSee §6.3.\n", False),
        ("internal ref with a wrong lead", "", WP + '\nSee §5, "No such lead".\n', False),
        ("internal ref to another doc", "", WP + "\nSee `semantic-patches.md` §9.\n", True),
    ]
    bad = 0
    with tempfile.TemporaryDirectory() as tmp:
        for name, text, wp, want in cases:
            repo = os.path.join(tmp, re.sub(r"\W+", "-", name))
            os.makedirs(os.path.join(repo, DOCS))
            open(os.path.join(repo, DOCS, WHITEPAPER), "w").write(wp)
            open(os.path.join(repo, DOCS, "doc.md"), "w").write(text)
            _, failures = check(repo)
            if (not failures) != want:
                bad += 1
                print(f"selftest FAIL  {name}: expected {'pass' if want else 'fail'}, got {failures}")
    # The defeat run: the live docs must yield references of both kinds, or a pattern is broken.
    repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    refs, _ = check(repo)
    if not any(r.startswith("§") for _, r in refs) or not any(not r.startswith("§") for _, r in refs):
        bad += 1
        print("selftest FAIL  the live docs yield no internal or no named reference: a pattern is broken")
    if bad:
        return 1
    print(f"check-sharp-whitepaper-refs selftest: {len(cases)} cases passed.")
    return 0


if __name__ == "__main__":
    if "--selftest" in sys.argv[1:]:
        sys.exit(selftest())
    sys.exit(main(sys.argv[1:]))
