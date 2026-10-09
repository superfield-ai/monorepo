#!/usr/bin/env bash
# check-melt-doc-authority.sh — Assert Melt's documents keep one order of
# authority, and that no derived document changes Melt's direction on its own.
#
# Order of authority (stated in the docs themselves):
#   melt/README.md and melt/docs/plan.md set Melt's direction.
#   melt/docs/decisions.md is the only place direction changes. An entry that
#   changes direction names the owner's decision and its date.
#   melt/docs/engineering-plan.md maps Blueprint rules to work. It never changes
#   direction. A conflict is a deviation that waits for an owner decision.
#
# Rules (each a regression guard; any failure exits non-zero):
#
#   1. Authority statements. README and plan.md say they set Melt's direction.
#      decisions.md says it is the only place direction changes and that an
#      entry names the owner's decision and its date. The top of
#      engineering-plan.md says it never changes direction and records a
#      conflict as a deviation that waits for an owner decision. README and
#      plan.md never say the engineering plan changes, overrides, or supersedes
#      them.
#
#   2. Direction claims in engineering-plan.md. A sentence is a direction claim
#      when it matches one of:
#        - "change(s) what ... plan.md"            (the plan rewrites plan.md)
#        - "decision(s) forced by" / "forced decision"
#        - "owner|we|melt|it|was|is decided", "decided on|that|this|to|in",
#          "decided <date>", "owner decision", "owner ruled"
#        - "supersede(s/d) ... plan.md|README" (either order)
#        - "override(s) ... plan.md|README|direction"
#        - "direction|plan.md ... is/was reversed|changed"
#        - "owner confirmation pending"
#      A sentence that says it waits for a decision ("waits for an owner
#      decision") is a recorded deviation, not a claim, and passes. Every claim
#      passes only when its line cites decisions.md and a date (2026-10-09 or
#      9 October 2026) that matches a "## YYYY-MM-DD: title" entry whose body
#      says "owner decision", "owner ruled", or "owner confirmation pending",
#      and every topic word of that entry's title (4+ letters, minus a few
#      stop words, parenthetical dropped) also appears in the claim's line.
#      A line in engineering-plan.md that cites decisions.md with dates must
#      also name at least one date that has an entry (no dangling citation).
#
#   3. Dropped vendors. The vendor list is read from the "Vendor dropped"
#      column of the "What melt replaces" table in melt/docs/plan.md (cells
#      starting with "none" are skipped). It is never hard-coded. In every
#      melt/docs/**/*.md file and melt/README.md, a sentence (or table cell)
#      that names a dropped vendor fails when it also names it as a target
#      ("target", "targets", "targeted", "targeting") or as an adopted
#      dependency ("adopt*", "buy", "buys", "bought", "depend(s) on",
#      "dependency on", "link", "links", "linked", "linking", "named
#      exception"). It passes when:
#        - the same sentence says the vendor is dropped or replaced ("drop*",
#          "replac*", "remov*", "retir*", "revers*", "supersed*", "gone",
#          "goes", "instead", "rather than", "stay out");
#        - it is used only as an import format ("import format", "export
#          format", "for import", "import from", "import only");
#        - it reports what the blueprint says ("the blueprint says/names/
#          asks/requires"); or
#        - a negation ("not", "no", "never", "neither", "nor", "without",
#          "n't") sits within three words before the target or adoption word
#          ("does not target Kubernetes"), or right before the vendor ("no
#          Redis"). A negation elsewhere does not count, so "Kubernetes is a
#          deployment target, not a dependency" fails.
#      A table row in docs/deps.md whose first cell names a dropped vendor is
#      an adopted dependency and fails unless the row says it is dropped.
#      A vendor matches as written in the table or in lower case, as a whole
#      word (a hyphen or underscore next to it breaks the match).
#
# The rules are text heuristics. A claim worded to dodge every trigger passes.
# They validate the documentation contract only, not any code.
# No git: the check resolves its root from its own location, so it runs in a
# container where the worktree has no usable git directory.
#
# Run locally:   scripts/check-melt-doc-authority.sh
# Selftest:      tests/melt-doc-authority-selftest.sh
# Exits 0 when all checks pass, 1 otherwise.

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

python3 - "$ROOT/melt" <<'PY'
import os, re, sys

melt = sys.argv[1]
docs = os.path.join(melt, "docs")
paths = {
    "readme": os.path.join(melt, "README.md"),
    "plan": os.path.join(docs, "plan.md"),
    "decisions": os.path.join(docs, "decisions.md"),
    "eplan": os.path.join(docs, "engineering-plan.md"),
    "deps": os.path.join(docs, "deps.md"),
}
fail = False

def ok(msg):
    print(f"PASS  {msg}")

def bad(msg):
    global fail
    fail = True
    print(f"FAIL  {msg}")

def rel(p):
    return os.path.relpath(p, os.path.dirname(melt))

text = {}
for k, p in paths.items():
    if not os.path.isfile(p):
        bad(f"missing {rel(p)}")
        sys.exit(1)
    text[k] = open(p, encoding="utf-8").read()

MONTHS = {m: i for i, m in enumerate(
    "january february march april may june july august september october november december".split(), 1)}

def dates_in(s):
    out = set(re.findall(r"\b(\d{4}-\d{2}-\d{2})\b", s))
    for d, m, y in re.findall(r"\b(\d{1,2}) (January|February|March|April|May|June|July|August|September|October|November|December) (\d{4})\b", s):
        out.add(f"{y}-{MONTHS[m.lower()]:02d}-{int(d):02d}")
    return out

def sentences(line):
    """Split a markdown line into sentences. Table rows split into cells first."""
    parts = [c for c in line.strip().strip("|").split("|")] if line.lstrip().startswith("|") else [line]
    out = []
    for part in parts:
        out.extend(x for x in re.split(r"(?<=[.!?])\s+|(?<=[.!?]\*\*)\s+", part) if x.strip())
    return out

def strip_fences(s):
    """Yield (lineno, line) outside fenced code blocks."""
    inside = False
    for i, line in enumerate(s.splitlines(), 1):
        if line.lstrip().startswith("```"):
            inside = not inside
            continue
        if not inside:
            yield i, line

# --- 1. Authority statements -------------------------------------------------
def need(key, pattern, desc, scope=None):
    body = text[key] if scope is None else scope
    if re.search(pattern, body):
        ok(desc)
    else:
        bad(f"{desc} (expected /{pattern}/ in {rel(paths[key])})")

need("readme", r"set Melt's direction", "README says it and plan.md set Melt's direction")
need("plan", r"set Melt's direction", "plan.md says it and the README set Melt's direction")
need("decisions", r"only place Melt's direction changes", "decisions.md says it is the only place direction changes")
need("decisions", r"owner's decision and its date", "decisions.md says a direction change names the owner's decision and its date")
top = "\n".join(text["eplan"].splitlines()[:8])
need("eplan", r"never changes Melt's direction", "engineering-plan.md top says it never changes direction", top)
need("eplan", r"deviation that waits for an owner decision", "engineering-plan.md top records a conflict as a deviation that waits for an owner decision", top)

for key in ("readme", "plan"):
    hits = [f"{i}: {l.strip()[:120]}" for i, l in strip_fences(text[key])
            if re.search(r"engineering[- ]plan", l, re.I)
            and re.search(r"\b(changes|overrides|supersedes)\b", l, re.I)]
    if hits:
        bad(f"{rel(paths[key])} says the engineering plan changes it: " + " | ".join(hits))
    else:
        ok(f"{rel(paths[key])} never says the engineering plan changes it")

# --- 2. Direction claims in engineering-plan.md ------------------------------
entries = []  # (date, title, body)
for m in re.finditer(r"^## (\d{4}-\d{2}-\d{2}): ([^\n]*)\n(.*?)(?=^## |\Z)", text["decisions"], re.M | re.S):
    entries.append((m.group(1), m.group(2), m.group(3)))
if entries:
    ok(f"decisions.md has {len(entries)} dated entries")
else:
    bad("decisions.md has no '## YYYY-MM-DD: title' entries (zero-assertion guard)")

OWNER = re.compile(r"owner (decision|ruled|confirmation pending)", re.I)
STOP = {"melt", "does", "owner", "confirmation", "pending", "decision", "with", "from", "that", "this", "into", "only", "uses"}

def topic_words(title):
    title = re.sub(r"\([^)]*\)", " ", title).lower()
    return {w for w in re.findall(r"[a-z0-9][a-z0-9-]*[a-z0-9]", title) if len(w) >= 4 and w not in STOP}

def has_word(line, w):
    return re.search(rf"(?<![a-z0-9-]){re.escape(w)}(?![a-z0-9-])", line.lower()) is not None

CLAIM = [
    re.compile(r"\bchang\w* what\b[^.]*\bplan\.md", re.I),
    re.compile(r"\bdecisions? forced by\b|\bforced decisions?\b", re.I),
    re.compile(r"\b(owner|we|melt|it|was|were|is|been) decided\b|\bdecided (on|that|this|to|in)\b|\bdecided \d|\bowner decision\b|\bowner ruled\b", re.I),
    re.compile(r"\bsupersed\w*\b[^.]*\b(plan\.md|README)\b|\b(plan\.md|README)\b[^.]*\bsupersed\w*", re.I),
    re.compile(r"\boverrid\w*\b[^.]*\b(plan\.md|README|direction)\b", re.I),
    re.compile(r"\b(direction|plan\.md)\b[^.]*\b(is|was|are|were) (reversed|changed)\b", re.I),
    re.compile(r"\bowner confirmation pending\b", re.I),
]
WAITS = re.compile(r"\bwait\w* for\b[^.]*\bdecision\b", re.I)
entry_dates = {d for d, _, _ in entries}

claims = 0
for lineno, line in strip_fences(text["eplan"]):
    where = f"engineering-plan.md:{lineno}"
    for sent in sentences(line):
        if not any(c.search(sent) for c in CLAIM):
            continue
        if WAITS.search(sent):
            continue
        claims += 1
        short = sent.strip()[:110]
        if "decisions.md" not in line:
            bad(f"{where} claims a direction change without citing decisions.md: {short!r}")
            continue
        ds = dates_in(line)
        match = [(d, t) for d, t, b in entries
                 if d in ds and OWNER.search(b) and topic_words(t) and all(has_word(line, w) for w in topic_words(t))]
        if match:
            ok(f"{where} direction claim backed by decisions.md {match[0][0]}: {match[0][1]}")
        else:
            bad(f"{where} claims a direction change with no matching owner entry in decisions.md (dates cited: {', '.join(sorted(ds)) or 'none'}): {short!r}")
    if "decisions.md" in line:
        ds = dates_in(line)
        if ds and not (ds & entry_dates):
            bad(f"{where} cites decisions.md with dates that have no entry: {', '.join(sorted(ds))}")
print(f"note  engineering-plan.md has {claims} direction claim(s)")

# --- 3. Dropped vendors -------------------------------------------------------
m = re.search(r"^## What melt replaces[^\n]*\n(.*?)(?=^## |\Z)", text["plan"], re.M | re.S)
vendors = []
if not m:
    bad("plan.md has no '## What melt replaces' section")
else:
    rows = [l for l in m.group(1).splitlines() if l.lstrip().startswith("|")]
    header = [c.strip() for c in rows[0].strip().strip("|").split("|")] if rows else []
    if "Vendor dropped" not in header:
        bad("plan.md 'What melt replaces' table has no 'Vendor dropped' column")
    else:
        col = header.index("Vendor dropped")
        for r in rows[1:]:
            cells = [c.strip() for c in r.strip().strip("|").split("|")]
            if len(cells) <= col or re.fullmatch(r":?-+:?", cells[col]):
                continue
            cell = cells[col]
            if cell.lower().startswith("none"):
                continue
            vendors.extend(v.strip() for v in cell.split(",") if v.strip())
if vendors:
    ok(f"plan.md drops {len(vendors)} vendors: {', '.join(vendors)}")
else:
    bad("read no dropped vendor from plan.md (zero-assertion guard)")

def vendor_re(v):
    alts = {re.escape(v), re.escape(v.lower())}
    return re.compile(r"(?<![\w-])(" + "|".join(sorted(alts)) + r")(?![\w-])")

VRE = [(v, vendor_re(v)) for v in vendors]
TARGET = re.compile(r"\btarget(s|ed|ing)?\b", re.I)
ADOPT = re.compile(r"\b(adopt\w*|buys?|bought|depends? on|dependency on|links?|linked|linking|named exception)\b", re.I)
STRONG = re.compile(
    r"\b(drop\w*|replac\w*|remov\w*|retir\w*|revers\w*|supersed\w*|gone|goes|instead|rather than|stays? out)\b"
    r"|\b(import|export) formats?\b|\bfor import\b|\bimports? from\b|\bimport only\b"
    r"|\bblueprint (says|names|asks|requires)\b", re.I)
NEG = {"not", "no", "never", "neither", "nor", "without"}

def negated_before(sent, pos, n):
    words = re.findall(r"[\w']+", sent[:pos].lower())[-n:]
    return any(w in NEG or w.endswith("n't") for w in words)

def vendor_claim(sent, rx):
    """Return 'a target' or 'an adopted dependency' when sent claims it, else None."""
    if STRONG.search(sent):
        return None
    if any(negated_before(sent, vm.start(), 1) for vm in rx.finditer(sent)):
        return None
    for kind, cue in (("a target", TARGET), ("an adopted dependency", ADOPT)):
        for cm in cue.finditer(sent):
            if not negated_before(sent, cm.start(), 3):
                return kind
    return None

files = [paths["readme"]]
for d, _, fs in os.walk(docs):
    files.extend(os.path.join(d, f) for f in sorted(fs) if f.endswith(".md"))
scanned = 0
vendor_fail = False
for f in sorted(files):
    body = open(f, encoding="utf-8").read()
    is_deps = os.path.abspath(f) == os.path.abspath(paths["deps"])
    scanned += 1
    for lineno, line in strip_fences(body):
        where = f"{rel(f)}:{lineno}"
        if is_deps and line.lstrip().startswith("|"):
            first = line.strip().strip("|").split("|")[0]
            for v, rx in VRE:
                if rx.search(first) and not STRONG.search(line):
                    bad(f"{where} lists dropped vendor {v!r} as a dependency in deps.md")
                    vendor_fail = True
        for sent in sentences(line):
            for v, rx in VRE:
                if not rx.search(sent):
                    continue
                kind = vendor_claim(sent, rx)
                if kind:
                    bad(f"{where} names dropped vendor {v!r} as {kind}: {sent.strip()[:120]!r}")
                    vendor_fail = True
if not vendor_fail:
    ok(f"no dropped vendor named as a target or adopted dependency in {scanned} file(s) under melt/")

sys.exit(1 if fail else 0)
PY
status=$?

echo
if [ "$status" -ne 0 ]; then
  echo "Melt doc-authority check FAILED — a Melt document changes direction"
  echo "without an owner entry in melt/docs/decisions.md, or adopts a vendor"
  echo "that melt/docs/plan.md drops."
  exit 1
fi
echo "Melt doc-authority check passed."
exit 0
