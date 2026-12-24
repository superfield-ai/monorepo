#!/usr/bin/env bash
# scripts/ci-scope.sh — the lane of a change: docs or code (ci-docs-lane-without-cargo-and-docs-only-refusals,
# docs/technical/ci-strategy.md "The lanes").
#
#   bash scripts/ci-scope.sh                  # this worktree against trunk
#   bash scripts/ci-scope.sh --changed FILE   # the paths in FILE, one per line, relative to the repository root
#   bash scripts/ci-scope.sh --embeds         # every embed of a document in this tree
#
# The first line is `lane=docs` or `lane=code`. Then one line per path that made it code: `code: <path>: <reason>`.
#
# With no argument the change is every path that differs from the merge base with trunk: commits, staged, unstaged and
# untracked files. Both names of a moved file count. CI_TRUNK names the trunk ref. The default is main, or origin/main
# in a clone with no main.
#
# A document is a path the `when_only` globs of the profile named `docs` in trunk's .forgectl.yaml cover. The globs come
# from trunk's commit, so a branch cannot lighten its own lane. A document that shipped Rust code embeds with
# include_str! or include_bytes! is code. The embeds are read from trunk's tree and from this one. An embed is
# tests-only when its .rs file is under a tests/ or benches/ directory, is named tests.rs or *_tests.rs, or when the
# embed is inside an item marked #[cfg(test)]. Every other embed is shipped.
#
# Every doubt is lane=code: no changed path, an unreadable trunk, a path with a control character, an embed whose path
# cannot be read from the source, and a failed scan. CI_LANES=off makes every change lane=code (the rollback switch).
#
# --embeds prints `<document> <TAB> <.rs file> <TAB> shipped|tests` for this tree alone, by this tree's own globs. It
# needs no git. scripts/check-doc-facts.sh reads it.
#
# forgectl runs a scratch copy of this file from outside the repository, in the checkout it asks about. So it finds the
# repository from the working directory, and it needs no other file beside it. Needs python3 with PyYAML.
# Self-test: tests/ci-scope-selftest.sh.
set -uo pipefail

usage() {
  echo "usage: ci-scope.sh [--changed FILE | --embeds]" >&2
  exit 2
}
what=tree
list=""
case "${1:-}" in
  "") [ $# -eq 0 ] || usage ;;
  --changed) [ $# -eq 2 ] || usage; what=list; list=$2 ;;
  --embeds) [ $# -eq 1 ] || usage; what=embeds ;;
  -h | --help) sed -n '2,/^set -uo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 0 ;;
  *) usage ;;
esac
if [ "$what" != embeds ] && [ "${CI_LANES:-on}" = off ]; then
  printf 'lane=code\ncode: CI_LANES=off: every change takes the code lane\n'
  exit 0
fi
if [ -n "$list" ]; then
  case "$list" in /*) ;; *) list=$PWD/$list ;; esac
fi
root=$(git rev-parse --show-toplevel 2>/dev/null) || root=$PWD

scan() {
  python3 - "$root" "$what" "$list" "${CI_TRUNK:-}" <<'PY'
import sys

sys.path[:] = [p for p in sys.path if p]  # never a module of the checkout
import os, re, subprocess

root, what, list_file, trunk_name = sys.argv[1:5]
os.chdir(root)


class Doubt(Exception):
    pass


def git(*args, ok=(0,), stdin=None):
    try:
        run = subprocess.run(["git", *args], input=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    except OSError as e:
        raise Doubt(f"git cannot run: {e}")
    if run.returncode not in ok:
        raise Doubt(f"git {args[0]} failed: {run.stderr.decode(errors='replace').strip()}")
    return run.stdout


def names(blob):
    return [n.decode("utf-8", "surrogateescape") for n in blob.split(b"\0") if n]


# The same glob rules as ci/affected-packages.py: `**/` spans any number of directories, `*` stays in one.
def glob_regex(glob):
    out, i = "", 0
    while i < len(glob):
        if glob.startswith("**/", i):
            out, i = out + "(?:.*/)?", i + 3
        elif glob.startswith("**", i):
            out, i = out + ".*", i + 2
        else:
            c = glob[i]
            out, i = out + {"*": "[^/]*", "?": "[^/]"}.get(c, re.escape(c)), i + 1
    return re.compile(out)


def docs_globs(text):
    import yaml

    for profile in ((yaml.safe_load(text) or {}).get("ci") or {}).get("profiles") or []:
        if profile.get("name") == "docs":
            return [glob_regex(g) for g in profile.get("when_only") or []]
    return []


EMBED = re.compile(r'\binclude_(?:str|bytes)!\s*[(\[{]\s*')
PLAIN = re.compile(r'r?(#*)"([^"\\]*)"\1\s*,?\s*[)\]}]')
# Comments, strings and character literals, blanked before braces are counted.
OPAQUE = re.compile(
    r"""//[^\n]*|/\*.*?\*/|\br(#*)".*?"\1|"(?:\\.|[^"\\])*"|'(?:\\.[^'\n]*|[^\\'\n])'""", re.S)


def blank(text):
    return OPAQUE.sub(lambda m: re.sub(r"[^\n]", " ", m.group(0)), text)


def test_spans(code):
    """The extents of the items marked #[cfg(test)], in blanked source. An item ends at its `;` or its closing brace."""
    spans = []
    for m in re.finditer(r"#\[cfg\(test\)\]", code):
        i, depth = m.end(), 0
        while i < len(code):
            c = code[i]
            if c == "#" and depth == 0 and code[i:i + 2] == "#[":
                i = code.find("]", i)
                if i < 0:
                    break
            elif c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
                if depth <= 0:
                    break
            elif c == ";" and depth == 0:
                break
            i += 1
        spans.append((m.start(), i if i >= 0 else m.end()))
    return spans


def embeds(rs, text):
    """(path or None, tail or None, "shipped"|"tests") per embed in the file `rs`. A computed path that ends in a known
    tail gives the tail. One that cannot be read gives neither."""
    if not EMBED.search(text):
        return
    parts = rs.split("/")
    by_place = bool({"tests", "benches"} & set(parts[:-1])) or parts[-1] == "tests.rs" or parts[-1].endswith("_tests.rs")
    code = blank(text)
    spans = test_spans(code)
    for m in EMBED.finditer(text):
        kind = "tests" if by_place or any(a <= m.start() < b for a, b in spans) else "shipped"
        plain = PLAIN.match(text, m.end())
        if plain:
            yield os.path.normpath(os.path.join(os.path.dirname(rs), plain.group(2))), None, kind
            continue
        if code[m.start()] == " ":
            continue  # words in a comment or in a string: no embed
        depth, end = 1, m.end()
        while end < len(code) and depth:
            depth += {"(": 1, "[": 1, "{": 1, ")": -1, "]": -1, "}": -1}.get(code[end], 0)
            end += 1
        arg = re.sub(r'\benv!\s*\(\s*"[^"]*"\s*\)', "", text[m.end():end - 1])
        joined = "".join(re.findall(r'"([^"\\]*)"', arg))
        rest = re.sub(r'"[^"\\]*"|\bconcat!|[\s(),]', "", arg)
        tail = joined.rsplit("../", 1)[-1].lstrip("/")
        yield None, (tail if tail and not rest else None), kind


def tree_sources():
    """(path, text) of every .rs file of the working tree. Without git, every one outside build and package dirs."""
    if what == "embeds":
        try:
            found = names(git("ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "*.rs"))
        except Doubt:
            found = []
            for base, dirs, files in os.walk("."):
                dirs[:] = [d for d in dirs if d not in ("target", "node_modules", ".git")]
                found += [os.path.normpath(os.path.join(base, f)) for f in files if f.endswith(".rs")]
    else:
        found = names(git("ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", "*.rs"))
    for rs in sorted(set(found)):
        if os.path.isfile(rs):
            with open(rs, encoding="utf-8", errors="replace") as fh:
                yield rs, fh.read()


def trunk_sources(commit):
    hits = names(git("grep", "-l", "-z", "-E", "include_(str|bytes)!", commit, "--", "*.rs", ok=(0, 1)))
    for hit in hits:
        yield hit.split(":", 1)[1], git("cat-file", "blob", hit).decode("utf-8", "replace")


def print_embeds():
    with open(".forgectl.yaml", encoding="utf-8") as fh:
        globs = docs_globs(fh.read())
    rows = set()
    for rs, text in tree_sources():
        for path, tail, kind in embeds(rs, text):
            if path is None:
                print(f"ci-scope: {rs}: an embed with a computed path ({tail or 'unreadable'})", file=sys.stderr)
            elif any(g.fullmatch(path) for g in globs):
                rows.add((path, rs, kind))
    for row in sorted(rows):
        print("\t".join(row))


def trunk_commit():
    for name in [trunk_name] if trunk_name else ["main", "origin/main"]:
        out = git("rev-parse", "--verify", "--quiet", "--end-of-options", name + "^{commit}", ok=(0, 1, 128)).decode().strip()
        if out:
            return out
    raise Doubt(f"trunk ({trunk_name or 'main'}) cannot be read")


def lane():
    """The reasons the change is code, or none for a change of documents."""
    trunk = trunk_commit()
    if what == "list":
        try:
            with open(list_file, encoding="utf-8", errors="surrogateescape", newline="\n") as fh:
                changed = [line for line in fh.read().split("\n") if line]
        except OSError as e:
            raise Doubt(f"the path list cannot be read: {e}")
    else:
        base = git("merge-base", "HEAD", trunk).decode().strip()
        changed = names(git("diff", "--name-only", "-z", "--no-renames", "--no-relative", base, "--"))
        changed += names(git("ls-files", "-z", "--others", "--exclude-standard"))
    changed = sorted(set(changed))
    if not changed:
        raise Doubt("no changed path")
    globs = docs_globs(git("show", trunk + ":.forgectl.yaml").decode("utf-8"))
    if not globs:
        raise Doubt("trunk's .forgectl.yaml names no docs profile")
    why, documents = [], []
    for path in changed:
        if re.search(r"[\x00-\x1f\x7f\udc80-\udcff]", path) or path != os.path.normpath(path):
            why.append(f"{path!r}: not a plain path")
        elif not any(g.fullmatch(path) for g in globs):
            why.append(f"{path}: not a document")
        else:
            documents.append(path)
    if documents:
        shipped, tails = {}, {}
        for sources in (trunk_sources(trunk), tree_sources()):
            for rs, text in sources:
                for path, tail, kind in embeds(rs, text):
                    if kind == "tests":
                        continue
                    if path is not None:
                        shipped.setdefault(path, rs)
                        # The same file through a directory that is a symbolic link.
                        shipped.setdefault(os.path.relpath(os.path.realpath(path), os.path.realpath(".")), rs)
                    elif tail is not None:
                        tails.setdefault(tail, rs)
                    else:
                        raise Doubt(f"{rs} embeds a file whose path cannot be read from the source")
        for path in documents:
            by = shipped.get(path) or next((rs for t, rs in tails.items() if ("/" + path).endswith("/" + t)), None)
            if by:
                why.append(f"{path}: shipped code embeds it ({by})")
    return why


if what == "embeds":
    print_embeds()
else:
    try:
        why = lane()
    except Doubt as e:
        why = [str(e)]
    print("lane=code" if why else "lane=docs")
    for reason in why:
        print("code: " + reason)
PY
}

if [ "$what" = embeds ]; then
  scan
  exit
fi
# A picker that fails, or that answers anything else, is a doubt too.
if out=$(scan) && [[ "$out" == lane=docs || "$out" == lane=code$'\n'* ]]; then
  printf '%s\n' "$out"
else
  printf 'lane=code\ncode: the scan failed\n'
fi
