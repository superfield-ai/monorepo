#!/usr/bin/env bash
# tests/melt-doc-reconcile-selftest.sh — executed end-to-end test for
# scripts/check-melt-doc-reconcile.sh (feature
# melt-docs-reconcile-auth-runtime-framework).
#
# Copies Melt's README, docs, the web-reference Cargo.toml, and the check into
# a temp tree for each case, then proves:
#   positive — the live tree passes, and plan.md saying "not a framework" with
#              a decisions.md entry dated after 2026-11-04 passes;
#   auth     — "melt-auth sessions" in README.md, architecture.md, or the
#              web-reference description fails, naming the file and phrase;
#   defeat   — the old README line 26 text restored fails;
#   runtime  — "only runtime Melt targets" or "designs with no code yet" in
#              architecture.md fails;
#   framework — "not a framework" in plan.md with no entry, or with an entry
#              dated 2026-11-04 (not after), fails;
#   row      — the melt-runtime row without the 2026-11-01 date, the legacy
#              default, or the native opt-in fails, and so does a decisions.md
#              with the 2026-11-01 entry removed.
#
# No git: the temp tree is a plain copy. The temp root is $HOME/tmp, never /tmp.
# Wired into scripts/ci-gates.sh.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

SCRIPT="scripts/check-melt-doc-reconcile.sh"

BASE="${HOME:?HOME must be set}/tmp"
mkdir -p "$BASE"
TMP="$(mktemp -d "$BASE/melt-doc-reconcile.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

fresh_tree() {
  local tree="$1"
  rm -rf "$tree"
  mkdir -p "$tree/scripts" "$tree/melt/examples/web-reference"
  cp -a "$ROOT/melt/docs" "$tree/melt/docs"
  cp -a "$ROOT/melt/README.md" "$tree/melt/README.md"
  cp -a "$ROOT/melt/examples/web-reference/Cargo.toml" "$tree/melt/examples/web-reference/Cargo.toml"
  cp -a "$ROOT/$SCRIPT" "$tree/$SCRIPT"
}

cases=0

# run_case <name> <expected: pass|fail> <python mutation> [required output regex...]
run_case() {
  local name="$1" expected="$2" mutation="$3"
  shift 3
  local tree="$TMP/$name"
  fresh_tree "$tree"
  if [ -n "$mutation" ]; then
    python3 - "$tree" <<PY
import re, sys, os
tree = sys.argv[1]
docs = os.path.join(tree, "melt", "docs")
plan = os.path.join(docs, "plan.md")
decisions = os.path.join(docs, "decisions.md")
arch = os.path.join(docs, "architecture.md")
readme = os.path.join(tree, "melt", "README.md")
cargo = os.path.join(tree, "melt", "examples", "web-reference", "Cargo.toml")
def rw(path, fn):
    s = open(path, encoding="utf-8").read()
    t = fn(s)
    assert t != s, "mutation for '$name' changed nothing"
    open(path, "w", encoding="utf-8").write(t)
def row(fn):
    def f(s):
        out = []
        for l in s.split("\n"):
            out.append(fn(l) if l.startswith("| \`melt-runtime\` |") else l)
        return "\n".join(out)
    rw(arch, f)
PLAN_OLD = "melt is a reference implementation, not a framework. A melt app owns its whole stack."
def plan_old(s):
    return re.sub(r"^melt is a reference implementation that apps build on\..*?A melt app owns its whole stack\.", PLAN_OLD, s, count=1, flags=re.M)
def entry(date):
    def f(s):
        e = (f"## {date}: plan.md keeps the framework sentence\n\nStatus: owner decision, test fixture. "
             "plan.md keeps 'not a framework' and the ledger status is renamed.\n\n")
        return s.replace("## 2026-11-04: Melt's docs say", e + "## 2026-11-04: Melt's docs say", 1)
    return f
$mutation
PY
  fi
  set +e
  (cd "$tree" && bash "$SCRIPT") >"$TMP/$name.out" 2>&1
  local status=$?
  set -e
  if [ "$expected" = pass ] && [ "$status" -ne 0 ]; then
    echo "ERROR: case '$name' expected pass but failed:" >&2
    cat "$TMP/$name.out" >&2
    exit 1
  fi
  if [ "$expected" = fail ] && [ "$status" -eq 0 ]; then
    echo "ERROR: case '$name' expected fail but passed:" >&2
    cat "$TMP/$name.out" >&2
    exit 1
  fi
  local re
  for re in "$@"; do
    if ! grep -Eq -- "$re" "$TMP/$name.out"; then
      echo "ERROR: case '$name' output lacks /$re/:" >&2
      cat "$TMP/$name.out" >&2
      exit 1
    fi
  done
  cases=$((cases + 1))
  echo "ok   $name ($expected)"
}

# positive
run_case live pass "" "Melt doc-reconcile check passed"
run_case framework-with-later-entry pass 'rw(plan, plan_old); rw(decisions, entry("2026-11-05"))' \
  "backed by decisions.md 2026-11-05"

# auth
run_case readme-melt-auth-sessions fail \
  'rw(readme, lambda s: s.replace("served by `melt-http`.", "served by `melt-http`, with `melt-auth` sessions.", 1))' \
  "FAIL  melt/README.md:[0-9]+ says 'melt-auth sessions'"
run_case cargo-melt-auth-sessions fail \
  'rw(cargo, lambda s: s.replace("served by melt-http.", "served by melt-http with melt-auth sessions.", 1))' \
  "FAIL  melt/examples/web-reference/Cargo.toml:[0-9]+ description says 'melt-auth sessions'"
run_case arch-melt-auth-sessions fail \
  'rw(arch, lambda s: s.replace("It uses `melt-http`,", "It uses `melt-http`, `melt-auth` sessions,", 1))' \
  "FAIL  melt/docs/architecture.md:[0-9]+ says 'melt-auth sessions'"

# defeat run: the README line 26 text as it stood before this feature
OLD26='**Reference web UI, 2 November 2026:** [`examples/web-reference`](examples/web-reference) is the reference web UI. It is a plain HTML and Alpine.js bundle built to the Blueprint WEB rules and served by `melt-http`, with `melt-auth` sessions, a `melt-cred` outside call, a Chord surface from `studio/chord-client-js` that Vamp checks, and browser and server telemetry in the `anomaly` store. Go-to-market demos start from it ([strategy](../docs/engineering-strategy.md)).'
export OLD26
run_case defeat-readme-line-26 fail \
  'rw(readme, lambda s: re.sub(r"^\*\*Reference web UI, 2 November 2026:\*\*.*$", lambda m: os.environ["OLD26"], s, count=1, flags=re.M))' \
  "FAIL  melt/README.md:26 says 'melt-auth sessions'"

# runtime
run_case arch-only-runtime fail \
  'row(lambda l: l.replace(" Providers follow", " It is the only runtime Melt targets. Providers follow", 1))' \
  "FAIL  melt/docs/architecture.md:[0-9]+ says 'only runtime Melt targets'"
run_case arch-no-code-yet fail \
  'row(lambda l: l.replace(" Providers follow", " The Native and Docker providers are designs with no code yet. Providers follow", 1))' \
  "FAIL  melt/docs/architecture.md:[0-9]+ says 'designs with no code yet'"

# framework
run_case plan-not-a-framework fail 'rw(plan, plan_old)' \
  "FAIL  melt/docs/plan.md:[0-9]+ says 'not a framework'"
run_case plan-not-a-framework-same-day-entry fail 'rw(plan, plan_old); rw(decisions, entry("2026-11-04"))' \
  "FAIL  melt/docs/plan.md:[0-9]+ says 'not a framework'"

# melt-runtime row
run_case row-no-date fail \
  'row(lambda l: l.replace(", 2026-11-01)", ")").replace("1 November 2026", "the owner"))' \
  "melt-runtime row omits the 2026-11-01 decision"
run_case row-no-legacy-default fail \
  'row(lambda l: l.replace("The legacy launcher stays the default:", "The legacy launcher stays:"))' \
  "melt-runtime row omits 'legacy launcher \.\.\. default'"
run_case row-no-native-opt-in fail \
  'row(lambda l: l.replace("is opt-in and experimental", "is experimental"))' \
  "melt-runtime row omits 'native \.\.\. opt-in'"
run_case decisions-no-2026-11-01 fail \
  'rw(decisions, lambda s: s.replace("## 2026-11-01: both launchers stay", "## 2026-10-02: both launchers stay", 1))' \
  "has no 2026-11-01 entry"

echo "melt-doc-reconcile selftest: $cases cases passed."
