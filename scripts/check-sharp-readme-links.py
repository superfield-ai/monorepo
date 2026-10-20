#!/usr/bin/env python3
"""check-sharp-readme-links.py: every link in Sharp's README resolves.

Feature sharp-readme. crates/sharp/README.md is where a new reader starts, so
it must not send them to a file that is gone. Two rules:

  1. Every relative markdown link, [text](target), names a file or directory
     that exists, resolved against crates/sharp/. A `#fragment` is dropped.
     Absolute URLs (scheme://) and mailto: are not checked.
  2. Every document in crates/sharp/docs/ is linked, so the reading order
     names every doc.

Run:       python3 scripts/check-sharp-readme-links.py [repo-root]
Selftest:  python3 scripts/check-sharp-readme-links.py --selftest
Exits 0 when every link resolves and every doc is listed, 1 otherwise.
"""

import os
import re
import sys
import tempfile

CRATE = os.path.join("crates", "sharp")
README = os.path.join(CRATE, "README.md")
DOCS = os.path.join(CRATE, "docs")
LINK = re.compile(r"\]\(([^)\s]+)\)")


def check(repo):
    """Return (links, failures): every relative link checked, and every problem."""
    crate = os.path.join(repo, CRATE)
    readme = os.path.join(repo, README)
    if not os.path.isfile(readme):
        return [], [f"{README} does not exist"]
    links, failures, targets = [], [], set()
    fence = False
    for n, line in enumerate(open(readme, encoding="utf-8").read().splitlines(), 1):
        if line.lstrip().startswith("```"):
            fence = not fence
            continue
        if fence:
            continue
        for m in LINK.finditer(line):
            target = m.group(1)
            if re.match(r"^[a-z][a-z0-9+.-]*:", target):
                continue
            path = target.split("#", 1)[0]
            if not path:
                continue
            links.append(path)
            full = os.path.normpath(os.path.join(crate, path))
            targets.add(full)
            if not os.path.exists(full):
                failures.append(f"{README}:{n}: link {target} does not resolve")
    for name in sorted(os.listdir(os.path.join(repo, DOCS))):
        if name.endswith(".md") and os.path.normpath(os.path.join(repo, DOCS, name)) not in targets:
            failures.append(f"{README}: {DOCS}/{name} is not linked")
    return links, failures


def main(argv):
    args = [a for a in argv if not a.startswith("--")]
    repo = args[0] if args else os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    links, failures = check(repo)
    for f in failures:
        print(f"FAIL  {f}")
    if failures:
        print(f"Sharp README links: {len(failures)} failure(s) in {len(links)} links.")
        return 1
    print(f"Sharp README links: all {len(links)} links resolve and every doc is listed.")
    return 0


def selftest():
    cases = [
        # name, README text, expected pass
        ("doc link", "[a](docs/a.md)\n", True),
        ("source link", "[a](docs/a.md) [lib](src/lib.rs)\n", True),
        ("repository link", "[a](docs/a.md) [s](../../scripts/x.py)\n", True),
        ("fragment dropped", "[a](docs/a.md#intro)\n", True),
        ("url skipped", "[a](docs/a.md) [jj](https://example.com/none)\n", True),
        ("missing doc", "[a](docs/a.md) [b](docs/b.md)\n", False),
        ("missing source", "[a](docs/a.md) [x](src/gone.rs)\n", False),
        ("missing repository path", "[a](docs/a.md) [s](../../scripts/gone.py)\n", False),
        ("doc not listed", "[lib](src/lib.rs)\n", False),
        ("link inside a fence is not a link", "[a](docs/a.md)\n```\n[x](src/gone.rs)\n```\n", True),
        ("listed only inside a fence", "```\n[a](docs/a.md)\n```\n", False),
    ]
    bad = 0
    with tempfile.TemporaryDirectory() as tmp:
        for name, text, want in cases:
            repo = os.path.join(tmp, re.sub(r"\W+", "-", name))
            os.makedirs(os.path.join(repo, DOCS))
            os.makedirs(os.path.join(repo, CRATE, "src"))
            os.makedirs(os.path.join(repo, "scripts"))
            open(os.path.join(repo, CRATE, "src", "lib.rs"), "w").close()
            open(os.path.join(repo, "scripts", "x.py"), "w").close()
            open(os.path.join(repo, DOCS, "a.md"), "w").close()
            open(os.path.join(repo, README), "w").write(text)
            _, failures = check(repo)
            if (not failures) != want:
                bad += 1
                print(f"selftest FAIL  {name}: expected {'pass' if want else 'fail'}, got {failures}")
        repo = os.path.join(tmp, "no-readme")
        os.makedirs(os.path.join(repo, DOCS))
        if not check(repo)[1]:
            bad += 1
            print("selftest FAIL  a missing README passed")
    # The defeat run: the live README must yield links, or the pattern matches nothing.
    links, _ = check(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    if not links:
        bad += 1
        print("selftest FAIL  the live README yields no link: the link pattern is broken")
    if bad:
        return 1
    print(f"check-sharp-readme-links selftest: {len(cases) + 1} cases passed.")
    return 0


if __name__ == "__main__":
    if "--selftest" in sys.argv[1:]:
        sys.exit(selftest())
    sys.exit(main(sys.argv[1:]))
