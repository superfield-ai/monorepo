#!/usr/bin/env bash
# tests/ci-select-selftest.sh — which packages a CI run tests (feature ci-merge-runs-select-by-package-graph).
#
# Builds a throwaway git repository with a small Cargo workspace, a bun package and a Blueprint-style lane, commits
# the real ci/select-packages.sh and ci/affected-packages.py as trunk, then branches and checks what
# select_packages chooses for each kind of change:
#
# SCOUT(ci-selector-includes-working-tree-and-runtime-readers) DOC: add two entries to this list: `worktree` (an
# uncommitted edit and an untracked file select their package; the commit-only defeat selects nothing) and `reads`
# (a change to a file a package declares in `[package.metadata.ci] reads` selects that package).
#   leaf       a change to a crate others depend on selects it and every dependent, and nothing else;
#   top        a change to a crate nothing depends on selects only that crate;
#   bun        a change under a bun package selects the Cargo package that declares it;
#   lane       a change under blueprint/ selects no Cargo package;
#   docs       a document outside every crate selects only the packages that embed documents;
#   unplaced   a file in no package, a lock file, ci/ or scripts/ selects every package;
#   record     the selection record names every package, selected or skipped, with a reason;
#   pinned     a branch that rewrites ci/affected-packages.py to select nothing still gets trunk's selection;
#   full       CI_FULL=1 selects every package;
#   no-trunk   a repository with no trunk ref runs every package;
#   clone      a flowd private clone (no local main, only origin/main) selects like a checkout; without the fallback it runs every package;
#   defeat     a selector that drops reverse dependencies misses a dependent, which the leaf case catches.
#   symbol     level three's record (ci-merge-runs-select-by-symbol-graph) is stored beside the package selection in
#              shadow mode, and falls back with a reason here: this fixture has no Sharp to build, a docs change has
#              no Rust item, a full run is a full run. crates/sharp/tests/symbol_selection.rs runs the placed cases.
#
# Needs git, cargo (offline, no dependencies to fetch), python3 with PyYAML. Runs in `fast`.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() {
  echo "ci-select-selftest: FAIL: $*" >&2
  exit 1
}

W="$TMP/w"
mkdir -p "$W/ci" "$W/crates/leaf/src" "$W/crates/mid/src" "$W/crates/top/src" "$W/crates/other/src" \
  "$W/crates/web/src" "$W/web/src" "$W/crates/docsreader/src" "$W/blueprint/rules" "$W/scripts" "$W/docs"
cat >"$W/Cargo.toml" <<'EOF'
[workspace]
resolver = "2"
members = ["crates/*"]
EOF
mk() { # name dir deps...
  local name=$1 dir=$2
  shift 2
  {
    printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n' "$name"
    for d in "$@"; do printf '%s = { path = "../%s" }\n' "$d" "$d"; done
  } >"$W/crates/$dir/Cargo.toml"
  echo "pub fn f() {}" >"$W/crates/$dir/src/lib.rs"
}
mk leaf leaf
mk mid mid leaf
mk top top mid
mk other other
mk web web
mk docsreader docsreader
printf '\n[package.metadata.ci]\nbun = ["webapp"]\n' >>"$W/crates/web/Cargo.toml"
echo 'pub fn d() { let _ = include_str!("../../../docs/guide.md"); }' >"$W/crates/docsreader/src/lib.rs"
echo '{"name": "webapp", "dependencies": {}}' >"$W/web/package.json"
echo 'export {}' >"$W/web/src/app.ts"
echo "rule: a" >"$W/blueprint/rules/a.yaml"
echo "# guide" >"$W/docs/guide.md"
echo "one" >"$W/docs/other.md"
echo "echo hi" >"$W/scripts/x.sh"
cat >"$W/.forgectl.yaml" <<'EOF'
trunk: main
ci:
  profiles:
    - name: docs
      when_only: ['**/*.md', 'docs/**']
      command: 'true'
EOF
cp "$ROOT/ci/select-packages.sh" "$ROOT/ci/affected-packages.py" "$W/ci/"
(
  cd "$W"
  git init -q -b main
  git config user.email t@example.com
  git config user.name t
  git config commit.gpgsign false
  cargo generate-lockfile --offline -q
  git add -A
  git commit -q -m trunk
)

PKGS=(leaf mid top other web docsreader)

# Run select_packages on a branch with the given change and print the result: "selected:<names>" on one line.
# SCOUT(ci-selector-includes-working-tree-and-runtime-readers) TEST: choose() commits every change (git add -A, git
# commit below). Add an uncommitted path (a flag or a sibling choose_uncommitted that skips the add and commit): edit
# crates/leaf/src/lib.rs and add an untracked file, and assert select_packages selects leaf mid top. Add a fixture
# package with `[package.metadata.ci] reads = ["scripts/x.sh"]` (a ctl-like flowd and install-script pair) and
# assert a change to that script selects it. Defeat run: in the fixture copy of ci/select-packages.sh swap
# `git diff --name-only "$base"` back to `git diff --name-only "$base" HEAD`, and assert the uncommitted case selects
# nothing.
choose() { # args: shell snippet that changes the tree
  (
    cd "$W"
    git checkout -q -f -B branch main
    eval "$1"
    git add -A
    git commit -q -m change
    packages=("${PKGS[@]}")
    # shellcheck disable=SC1091
    . ci/select-packages.sh
    select_packages >"$TMP/log" 2>&1 || { cat "$TMP/log" >&2; exit 1; }
    echo "selected:$(printf '%s\n' "${selected[@]}" | sort | tr '\n' ' ')"
    cp "$selection_json" "$TMP/record.json"
    git checkout -q -f main
  )
}

want() { # name expected snippet
  local got
  got=$(choose "$3") || fail "$1: select_packages failed: $(cat "$TMP/log")"
  [ "$got" = "selected:$2 " ] || fail "$1: wanted [$2] got [$got]. Log: $(cat "$TMP/log")"
  echo "  ok $1: $2"
}

ALL="docsreader leaf mid other top web"
want leaf "leaf mid top" 'echo "// x" >>crates/leaf/src/lib.rs'
want top "top" 'echo "// x" >>crates/top/src/lib.rs'
want bun "web" 'echo "// x" >>web/src/app.ts'
want lane "" 'echo "rule: b" >>blueprint/rules/a.yaml'
want docs "docsreader" 'echo "more" >>docs/other.md'
want unplaced-file "$ALL" 'echo x >stray.bin'
want lock "$ALL" 'echo "# x" >>Cargo.lock'
want ci-dir "$ALL" 'echo "# x" >>ci/note.txt'
want scripts-dir "$ALL" 'echo "# x" >>scripts/x.sh'
want forgectl-yaml "$ALL" 'echo "# x" >>.forgectl.yaml'
want lane-with-unplaced "$ALL" 'echo "r" >>blueprint/rules/a.yaml; echo x >stray.bin'

# The record names every package with a reason, selected or skipped.
choose 'echo "// x" >>crates/leaf/src/lib.rs' >/dev/null
python3 - "$TMP/record.json" <<'PY' || fail "the selection record is wrong"
import json, sys
r = json.load(open(sys.argv[1]))
by = {p["name"]: p for p in r["packages"]}
assert r["mode"] == "scoped", r
assert by["mid"] == {"name": "mid", "selected": True, "reason": "depends on leaf, reached from the changed leaf"}, by["mid"]
assert by["leaf"]["reason"].startswith("changed: crates/leaf/src/lib.rs"), by["leaf"]
assert by["other"]["selected"] is False and "nothing it depends on changed" in by["other"]["reason"], by["other"]
# Level three is recorded beside it, never gates, and falls back closed: this fixture has no sharp package to build.
s = r["symbol_selection"]
assert s["mode"] == "shadow" and s["gates"] is False and s["fallback"] is True, s
assert s["fallback_reason"].startswith("sharp could not be built"), s
assert s["selected_packages"] == ["leaf", "mid", "top"], s
PY
echo "  ok record: every package has a reason"
grep -q "symbol selection (shadow): falls back to the package set: sharp could not be built" "$TMP/log" ||
  fail "symbol: the log does not say why level three fell back: $(cat "$TMP/log")"
choose 'echo "more" >>docs/other.md' >/dev/null
python3 - "$TMP/record.json" <<'PY' || fail "symbol: a docs change must record why level three does not run"
import json, sys
s = json.load(open(sys.argv[1]))["symbol_selection"]
assert s["fallback"] and s["fallback_reason"].startswith("no Rust source changed"), s
PY
CI_FULL=1 choose 'echo "// x" >>crates/top/src/lib.rs' >/dev/null
python3 - "$TMP/record.json" <<'PY' || fail "symbol: a full run must record level three as a fallback"
import json, sys
r = json.load(open(sys.argv[1]))
assert r["symbol_selection"]["fallback"] and r["symbol_selection"]["fallback_reason"] == r["all_reason"], r
PY
echo "  ok symbol: level three is recorded in shadow mode and falls back with a reason"

# Pinned: a branch that makes the selector select nothing, and changes a leaf, still gets trunk's answer. The edit is a
# change to ci/, which trunk's selector cannot place in a package, so the answer is every package.
# The branch's copy leaves a marker file if anything runs it for a selection (its --selftest is called with that flag).
got=$(choose 'printf "#!/usr/bin/env python3\nimport sys\nopen(\"'"$TMP"'/branch-selector-ran\", \"a\").write(str(sys.argv[1:]))\nprint()\n" >ci/affected-packages.py; echo "// x" >>crates/leaf/src/lib.rs') ||
  fail "pinned: select_packages failed: $(cat "$TMP/log")"
[ "$got" = "selected:$ALL " ] || fail "pinned: a branch rewrote the selector and got [$got]. Log: $(cat "$TMP/log")"
if grep -v -e '^\[.--selftest.\]$' "$TMP/branch-selector-ran" 2>/dev/null | grep -q .; then
  fail "pinned: the branch's own selector chose the packages: $(cat "$TMP/branch-selector-ran")"
fi
grep -q "from main" "$TMP/log" || fail "pinned: the log does not say the selector came from trunk"
echo "  ok pinned: a branch's own selector is not used"

# Pinned, second way: the branch edits its select-packages.sh copy to a no-op and its .forgectl.yaml to drop the docs
# profile. Trunk's copies still answer, and trunk's docs profile still says what a document is.
got=$(choose 'sed -i "s/^  python3 ci\/affected-packages.py --selftest/  true/" ci/select-packages.sh; echo "more" >>docs/other.md') ||
  fail "pinned-2: select_packages failed"
[ "$got" = "selected:$ALL " ] || fail "pinned-2: [$got]"
echo "  ok pinned: an edit to ci/select-packages.sh selects every package"

# CI_FULL=1 tests every package.
got=$(CI_FULL=1 choose 'echo "// x" >>crates/top/src/lib.rs') || fail "full: select_packages failed"
[ "$got" = "selected:$ALL " ] || fail "full: [$got]"
echo "  ok full: CI_FULL=1 selects every package"

# No trunk ref: every package, and the log says why.
got=$(CI_TRUNK=no-such-trunk choose 'echo "// x" >>crates/top/src/lib.rs') || fail "no-trunk: select_packages failed"
[ "$got" = "selected:$ALL " ] || fail "no-trunk: [$got]"
grep -q "no trunk ref" "$TMP/log" || fail "no-trunk: the log does not say why"
echo "  ok no-trunk: no trunk ref runs every package"

# A CI step runs in flowd's private clone of the commit: `git clone --local` of the worktree, the commit checked out
# detached, no local `main`, trunk only as `origin/main` (feature ci-selection-finds-trunk-in-private-clone). Before
# the origin/main fallback this printed "no trunk ref (main)" and tested every package.
choose_in_clone() { # args: shell snippet that changes the tree; $2 = path of the select-packages.sh to use
  (
    cd "$W"
    git checkout -q -f -B branch main
    eval "$1"
    git add -A
    git commit -q -m change
    sha=$(git rev-parse HEAD)
    rm -rf "$TMP/clone"
    git clone -q --local "$W" "$TMP/clone"
    cd "$TMP/clone"
    git config user.email t@example.com
    git config user.name t
    git checkout -q --detach "$sha"
    git branch -D main branch >/dev/null 2>&1 || true
    git rev-parse --verify --quiet main >/dev/null && { echo "the clone still has a local main" >&2; exit 1; }
    [ -n "${2:-}" ] && cp "$2" ci/select-packages.sh
    packages=("${PKGS[@]}")
    # shellcheck disable=SC1091
    . ci/select-packages.sh
    select_packages >"$TMP/log" 2>&1 || { cat "$TMP/log" >&2; exit 1; }
    echo "selected:$(printf '%s\n' "${selected[@]}" | sort | tr '\n' ' ')"
    cd "$W"
    git checkout -q -f main
  )
}
got=$(choose_in_clone 'echo "// x" >>crates/leaf/src/lib.rs') || fail "clone: select_packages failed: $(cat "$TMP/log")"
[ "$got" = "selected:leaf mid top " ] || fail "clone: a private clone with only origin/main selected [$got], not the leaf's dependents. Log: $(cat "$TMP/log")"
grep -q "no trunk ref" "$TMP/log" && fail "clone: the log still says there is no trunk ref"
echo "  ok clone: a private clone with only origin/main selects the leaf's dependents"

# Defeat: the selector without the origin/main fallback tests every package in that clone.
grep -v 'origin/\$trunk\|trunk=origin/\$trunk' "$ROOT/ci/select-packages.sh" >"$TMP/no-fallback.sh"
python3 - "$ROOT/ci/select-packages.sh" "$TMP/no-fallback.sh" <<'PY'
import re, sys
s = open(sys.argv[1]).read()
start = s.index('  if [ -z "${CI_TRUNK:-}${CI_BASE:-}" ] && ! git rev-parse')
end = s.index("    trunk=origin/$trunk\n  fi\n", start) + len("    trunk=origin/$trunk\n  fi\n")
open(sys.argv[2], "w").write(s[:start] + s[end:])
PY
got=$(choose_in_clone 'echo "// x" >>crates/leaf/src/lib.rs' "$TMP/no-fallback.sh") || fail "clone defeat: select_packages failed"
[ "$got" = "selected:$ALL " ] || fail "clone defeat: without the fallback the clone should test every package, got [$got]"
echo "  ok clone defeat: without the origin/main fallback a private clone tests every package"

# Defeat: trunk's selector drops reverse dependencies. The leaf case then misses a dependent, which is how the case
# fails the gate when the selector regresses.
(
  cd "$W"
  git checkout -q -f main
  python3 - <<'PY'
p = "ci/affected-packages.py"
s = open(p).read()
a = "        for r in sorted(rdeps.get(n, ())):"
assert a in s
open(p, "w").write(s.replace(a, "        for r in ():"))
PY
  git add -A
  git commit -q -m "defeat: drop reverse dependencies"
)
got=$(choose 'echo "// x" >>crates/leaf/src/lib.rs') || fail "defeat: select_packages failed: $(cat "$TMP/log")"
[ "$got" != "selected:leaf mid top " ] || fail "defeat: the broken selector was not caught"
echo "  ok defeat: a selector without reverse dependencies selects [$got], not the dependents"

# Restored: with trunk's selector back, the dependents are selected again, so the inter-crate change is tested.
(cd "$W" && git checkout -q -f main && git reset -q --hard HEAD~1)
want restored "leaf mid top" 'echo "// x" >>crates/leaf/src/lib.rs'

echo "ci-select-selftest: OK"
