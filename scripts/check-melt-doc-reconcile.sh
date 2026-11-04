#!/usr/bin/env bash
# check-melt-doc-reconcile.sh — Melt's docs keep one reconciled statement on
# auth sessions, the runtime claim, and the framework claim
# (feature melt-docs-reconcile-auth-runtime-framework, consumer finding 13).
#
# Rules (each a regression guard; any failure exits non-zero and names the file
# and the phrase):
#
#   1. Auth. melt/README.md, melt/docs/architecture.md, and the `description` of
#      melt/examples/web-reference/Cargo.toml never say "melt-auth sessions"
#      (backticks ignored, any case). melt-auth provides the browser session
#      cookie in `melt_auth::session`; the example uses it and builds none.
#
#   2. Runtime. melt/docs/architecture.md never says "only runtime Melt
#      targets" or "designs with no code yet". Both contradict the code
#      (NativeLauncher, the native deployment client, the scheduler modules)
#      and the 2026-11-01 owner decision in melt/docs/decisions.md.
#
#   3. Framework. When melt/docs/plan.md says "not a framework", decisions.md
#      must hold an entry dated after 2026-11-04 whose body names plan.md and
#      says "not a framework". Without one the sentence contradicts `melt new`
#      (docs/design/new.md) and the ledger's `framework` status.
#
#   4. melt-runtime row. The `melt-runtime` row of the "## Crates" table in
#      architecture.md cites the 2026-11-01 decision (2026-11-01 or
#      1 November 2026), says the legacy launcher is the default, and says the
#      native provider is opt-in. decisions.md must still hold that entry with
#      the same two statements (zero-assertion guard).
#
# The rules are text heuristics over the documentation contract, not the code.
# No git: the root comes from this script's location, so it runs in a container
# where the worktree has no usable git directory.
#
# Run locally:   bash scripts/check-melt-doc-reconcile.sh
# Selftest:      bash tests/melt-doc-reconcile-selftest.sh
# Exits 0 when all checks pass, 1 otherwise.

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

python3 - "$ROOT" <<'PY'
import os, re, sys

root = sys.argv[1]
fail = False

def ok(msg):
    print(f"PASS  {msg}")

def bad(msg):
    global fail
    fail = True
    print(f"FAIL  {msg}")

paths = {
    "readme": "melt/README.md",
    "arch": "melt/docs/architecture.md",
    "plan": "melt/docs/plan.md",
    "decisions": "melt/docs/decisions.md",
    "cargo": "melt/examples/web-reference/Cargo.toml",
}
text = {}
for k, p in paths.items():
    full = os.path.join(root, p)
    if not os.path.isfile(full):
        bad(f"missing {p}")
        sys.exit(1)
    text[k] = open(full, encoding="utf-8").read()

def norm(s):
    return re.sub(r"\s+", " ", s.replace("`", ""))

# --- 1. Auth ------------------------------------------------------------------
AUTH = re.compile(r"melt-auth sessions?\b", re.I)
auth_hits = 0
for key in ("readme", "arch"):
    for i, line in enumerate(text[key].splitlines(), 1):
        if AUTH.search(norm(line)):
            auth_hits += 1
            bad(f"{paths[key]}:{i} says 'melt-auth sessions'; say melt_auth::session provides the browser session cookie")
desc = [(i, l) for i, l in enumerate(text["cargo"].splitlines(), 1) if re.match(r"\s*description\s*=", l)]
if not desc:
    bad(f"{paths['cargo']} has no description line")
for i, line in desc:
    if AUTH.search(norm(line)):
        auth_hits += 1
        bad(f"{paths['cargo']}:{i} description says 'melt-auth sessions'; say melt_auth::session provides the browser session cookie")
if auth_hits == 0:
    ok("no 'melt-auth sessions' in README.md, architecture.md, or the web-reference description")

# --- 2. Runtime ---------------------------------------------------------------
stale = 0
for phrase in ("only runtime Melt targets", "designs with no code yet"):
    rx = re.compile(re.escape(phrase).replace(r"\ ", r"\s+"), re.I)
    for i, line in enumerate(text["arch"].splitlines(), 1):
        if rx.search(norm(line)):
            stale += 1
            bad(f"{paths['arch']}:{i} says '{phrase}', which the code and the 2026-11-01 decision contradict")
if stale == 0:
    ok("architecture.md has no 'only runtime Melt targets' and no 'designs with no code yet'")

# --- 3. Framework -------------------------------------------------------------
entries = [(m.group(1), m.group(2), m.group(3)) for m in re.finditer(
    r"^## (\d{4}-\d{2}-\d{2}): ([^\n]*)\n(.*?)(?=^## |\Z)", text["decisions"], re.M | re.S)]
if not entries:
    bad(f"{paths['decisions']} has no '## YYYY-MM-DD: title' entries")
NOT_FW = re.compile(r"not\s+a\s+framework", re.I)
plan_hits = [i for i, l in enumerate(text["plan"].splitlines(), 1) if NOT_FW.search(l)]
if not plan_hits:
    ok("plan.md does not say 'not a framework'")
else:
    match = [d for d, _, b in entries
             if d > "2026-11-04" and NOT_FW.search(b) and "plan.md" in b]
    if match:
        ok(f"plan.md says 'not a framework', backed by decisions.md {match[0]}")
    else:
        for i in plan_hits:
            bad(f"{paths['plan']}:{i} says 'not a framework' with no decisions.md entry dated after 2026-11-04 that names plan.md and that phrase")

# --- 4. melt-runtime row ------------------------------------------------------
dec = [b for d, _, b in entries if d == "2026-11-01"]
LEGACY = re.compile(r"legacy launcher[^.|]*\bdefault\b", re.I)
NATIVE = re.compile(r"native[^.|]*\bopt-in\b", re.I)
if not dec:
    bad(f"{paths['decisions']} has no 2026-11-01 entry (the launcher decision)")
elif not (LEGACY.search(norm(dec[0])) and NATIVE.search(norm(dec[0]))):
    bad(f"{paths['decisions']} 2026-11-01 entry no longer says the legacy launcher is the default and native is opt-in")
else:
    ok("decisions.md 2026-11-01 says the legacy launcher is the default and native is opt-in")
rows, section = [], None
for i, l in enumerate(text["arch"].splitlines(), 1):
    if l.startswith("## "):
        section = l[3:].strip()
    elif section == "Crates" and re.match(r"\|\s*`melt-runtime`\s*\|", l):
        rows.append((i, l))
if len(rows) != 1:
    bad(f"{paths['arch']} has {len(rows)} melt-runtime rows in the '## Crates' table, expected 1")
else:
    i, row = rows[0]
    r = norm(row)
    missing = []
    if not re.search(r"2026-11-01|\b1 November 2026\b", r):
        missing.append("the 2026-11-01 decision")
    if not LEGACY.search(r):
        missing.append("'legacy launcher ... default'")
    if not NATIVE.search(r):
        missing.append("'native ... opt-in'")
    if missing:
        bad(f"{paths['arch']}:{i} melt-runtime row omits " + ", ".join(missing))
    else:
        ok("architecture.md melt-runtime row cites 2026-11-01: legacy launcher default, native opt-in")

sys.exit(1 if fail else 0)
PY
status=$?

echo
if [ "$status" -ne 0 ]; then
  echo "Melt doc-reconcile check FAILED: a stale statement on auth sessions,"
  echo "the runtime, or the framework claim is back in Melt's docs."
  exit 1
fi
echo "Melt doc-reconcile check passed."
exit 0
