#!/usr/bin/env python3
"""check-sharp-doc-paths.py: every repository path Sharp's docs cite exists, or is labelled.

Feature sharp-docs-retired-stack. A reader of crates/sharp/docs must be able to
build against what exists. Two rules, checked per paragraph (a run of
non-blank lines, or one fenced block):

  1. A cited repository path either exists, or its paragraph says "not built"
     or "deleted". A path counts as cited when it starts at one of ROOTS:
     a directory of this repository that Sharp's docs cite, a crate-relative
     src/ or tests/, or a retired root (apps/, packages/, deprecated/,
     orchestrator/, examples/). It resolves against the repository root,
     then crates/sharp/, then crates/sharp/docs/. Line suffixes (`:42`) are
     dropped. Templates with <...>, {...}, * or ... are skipped unless they
     start at a retired root, and so is a
     path qualified by another repository (`repo-a:src/x.rs`). Inside a
     fence, other paths are a reader's own project in an example, so only
     crates/ and retired roots are checked there.
  2. The retired TypeScript/Bun stack is never current: a paragraph that names
     @sharp/episodes, Bun.serve, an oven/bun image, or runs a `bun` command
     says "not built" or "deleted".

Run:       python3 scripts/check-sharp-doc-paths.py [--list] [repo-root]
Selftest:  python3 scripts/check-sharp-doc-paths.py --selftest
Exits 0 when every cite passes, 1 otherwise.
"""

import os
import re
import sys
import tempfile

DOCS = os.path.join("crates", "sharp", "docs")
RETIRED_ROOTS = ("apps", "packages", "deprecated", "orchestrator", "examples")
LABEL = re.compile(r"not built|deleted", re.IGNORECASE)
RETIRED_STACK = re.compile(
    r"@sharp/episodes|Bun\.serve|oven/bun|\bbun (?:run|install|build|test|x|apps|add)\b"
)
TEMPLATE = re.compile(r"[<>{}*]|\.\.\.")


ROOTS = ("crates", "docs", "scripts", "ci", ".github", "melt", "platform", "src", "tests", "ts-bridge") + RETIRED_ROOTS
FENCE_ROOTS = ("crates",) + RETIRED_ROOTS


def paragraphs(text):
    """Yield (first line number, lines, fenced) for each paragraph."""
    block, start, fence = [], 0, False
    for i, line in enumerate(text.splitlines(), 1):
        if line.lstrip().startswith("```"):
            if fence:
                block.append(line)
                yield start, block, True
                block, fence = [], False
            else:
                if block:
                    yield start, block, False
                block, start, fence = [line], i, True
            continue
        if fence:
            block.append(line)
        elif line.strip():
            if not block:
                start = i
            block.append(line)
        elif block:
            yield start, block, False
            block = []
    if block:
        yield start, block, fence


def exists(repo, path):
    return any(
        os.path.exists(os.path.join(repo, base, path))
        for base in ("", os.path.join("crates", "sharp"), DOCS)
    )


def check(repo):
    """Return (cites, failures): every cited path, and every unlabelled problem."""
    tops = ROOTS
    path_re = re.compile(
        r"(?<![\w./@:-])((?:" + "|".join(re.escape(t) for t in tops) + r")/[\w./{}*,<>-]*)"
    )
    cites, failures = [], []
    docs = os.path.join(repo, DOCS)
    for name in sorted(os.listdir(docs)):
        if not name.endswith(".md"):
            continue
        text = open(os.path.join(docs, name), encoding="utf-8").read()
        for start, lines, fenced in paragraphs(text):
            labelled = any(LABEL.search(l) for l in lines)
            for offset, line in enumerate(lines):
                where = f"{DOCS}/{name}:{start + offset}"
                if RETIRED_STACK.search(line) and not labelled:
                    failures.append(f"{where}: retired TypeScript/Bun stack cited as current")
                for m in path_re.finditer(line):
                    path = re.sub(r":[\d,-]+$", "", m.group(1).rstrip(".,:;)"))
                    retired = path.split("/")[0] in RETIRED_ROOTS
                    if TEMPLATE.search(path) and not retired:
                        continue
                    if fenced and path.split("/")[0] not in FENCE_ROOTS:
                        continue
                    ok = not retired and exists(repo, path)
                    cites.append((where, path, "exists" if ok else "labelled" if labelled else "MISSING"))
                    if not ok and not labelled:
                        failures.append(f"{where}: {path} does not exist and is not labelled not built")
    return cites, failures


def main(argv):
    listing = "--list" in argv
    args = [a for a in argv if not a.startswith("--")]
    repo = args[0] if args else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cites, failures = check(repo)
    if listing:
        for where, path, state in cites:
            print(f"{state:9} {where}: {path}")
    for f in failures:
        print(f"FAIL  {f}")
    if failures:
        print(f"Sharp doc paths: {len(failures)} failure(s) in {len(cites)} cited paths.")
        return 1
    print(f"Sharp doc paths: all {len(cites)} cited paths exist or are labelled.")
    return 0


def selftest():
    cases = [
        # name, doc text, expected pass
        ("existing path", "See `crates/sharp/src/lib.rs:12`.\n", True),
        ("crate-relative path", "See `src/lib.rs`.\n", True),
        ("missing path", "See `crates/sharp/src/nothing.rs`.\n", False),
        ("missing path labelled", "`crates/sharp/src/nothing.rs` is not built.\n", True),
        ("retired root", "The server is `apps/server/src/index.ts`.\n", False),
        ("retired root, label in paragraph", "The server was\n`apps/server/src/index.ts` (deleted).\n", True),
        ("label in another paragraph", "Deleted.\n\nThe server is `apps/server`.\n", False),
        ("template skipped", "Fixtures live at `tests/scenarios/<category>/`.\n", True),
        ("retired template", "The client was `deprecated/sharp-ts/apps/client/src/{a,b}.ts`.\n", False),
        ("retired elided path", "See `deprecated/sharp-ts/.../server.ts`.\n", False),
        ("example src in fence", "```\nsrc/api.ts\n```\n", True),
        ("example docs path in fence", "```sh\nsharp task touch docs/plan.md\n```\n", True),
        ("retired root in fence", "```sh\nnode apps/server/src/index.ts\n```\n", False),
        ("missing docs path in prose", "See `docs/nothing.md`.\n", False),
        ("word with a slash is not a path", "models/harnesses vary.\n", True),
        ("repo-qualified example path", "Read `repo-a:src/api.rs`.\n", True),
        ("rooted path in fence", "```\ncrates/sharp/src/gone.rs\n```\n", False),
        ("bun command", "Run `bun run test:differential`.\n", False),
        ("bun command labelled", "`bun run test:differential` is not built.\n", True),
        ("episodes package", "```ts\nimport { x } from \"@sharp/episodes\";\n```\n", False),
        ("bun.lock is not a command", "`bun.lock` conflicts are lockfile conflicts.\n", True),
    ]
    bad = 0
    with tempfile.TemporaryDirectory() as tmp:
        for name, text, want in cases:
            repo = os.path.join(tmp, re.sub(r"\W+", "-", name))
            os.makedirs(os.path.join(repo, DOCS))
            os.makedirs(os.path.join(repo, "crates", "sharp", "src"))
            open(os.path.join(repo, "crates", "sharp", "src", "lib.rs"), "w").close()
            open(os.path.join(repo, DOCS, "doc.md"), "w").write(text)
            _, failures = check(repo)
            got = not failures
            if got != want:
                bad += 1
                print(f"selftest FAIL  {name}: expected {'pass' if want else 'fail'}, got {failures}")
    # The defeat run: the live tree must name at least one cite, or the scan matches nothing.
    repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    cites, _ = check(repo)
    if not any(state == "exists" for _, _, state in cites):
        bad += 1
        print("selftest FAIL  the live docs yield no existing cite: the path pattern is broken")
    if bad:
        return 1
    print(f"check-sharp-doc-paths selftest: {len(cases)} cases passed.")
    return 0


if __name__ == "__main__":
    if "--selftest" in sys.argv[1:]:
        sys.exit(selftest())
    sys.exit(main(sys.argv[1:]))
