#!/usr/bin/env bash
# tests/ci-select-selftest.sh — which packages a CI run tests (feature ci-merge-runs-select-by-package-graph).
#
# Builds a throwaway git repository with a small Cargo workspace, a bun package and a Blueprint-style lane, commits
# the real ci/select-packages.sh and ci/affected-packages.py as trunk, then branches and checks what
# select_packages chooses for each kind of change:
#
#   leaf       a change to a crate others depend on selects it and every dependent, and nothing else;
#   top        a change to a crate nothing depends on selects only that crate;
#   bun        a change under a bun package selects the Cargo package that declares it;
#   lane       a change under blueprint/ selects no Cargo package;
#   docs       a document outside every crate selects only the packages that embed that file, and none when no package
#              does;
#   unplaced   a file in no package, a lock file, ci/ or scripts/ selects every package;
#   record     the selection record names every package, selected or skipped, with a reason;
#   pinned     a branch that rewrites ci/affected-packages.py to select nothing still gets trunk's selection;
#   full       CI_FULL=1 selects every package;
#   no-trunk   a repository with no trunk ref runs every package;
#   clone      a flowd private clone (no local main, only origin/main) selects like a checkout; without the fallback it runs every package;
#   defeat     a selector that drops reverse dependencies misses a dependent, which the leaf case catches.
#   worktree   a staged or unstaged edit and an untracked file select their package before any commit; a changed tree
#              that reaches no package gives the gate's last line a reason; the commit-only defeat selects nothing
#              (feature ci-selector-includes-working-tree-and-runtime-readers);
#   reads      a change to a file a package declares in `[package.metadata.ci] reads` selects that package, the way
#              forge-flowd reads ctl/scripts/install-flowd.sh; a selector that ignores `reads` misses it (defeat).
#   scans      a package whose test walks files as data (`[package.metadata.ci] scans`, like forge-uds walking ctl's
#              sources) is selected alone when they change, not with the packages that depend on it, and a change in
#              that package's own source still selects its dependents. Declared as `reads` the scan selects the
#              dependents too, which the scans defeat catches (feature workctl-resume-ci-gate-under-ten-minutes).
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
mkdir -p "$W/ci" "$W/crates/flowd/src" "$W/crates/other/scripts" "$W/crates/leaf/src" "$W/crates/mid/src" "$W/crates/top/src" "$W/crates/other/src" \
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
mk flowd flowd
# flowd's tests run a script that belongs to `other`, with no Cargo edge between them (like ctl's install-flowd.sh).
printf '\n[package.metadata.ci]\nreads = ["crates/other/scripts/install.sh"]\n' >>"$W/crates/flowd/Cargo.toml"
echo "echo install" >"$W/crates/other/scripts/install.sh"
# leaf's tests walk a directory of `other`'s as data, and mid and top depend on leaf (like forge-uds scanning ctl).
printf '\n[package.metadata.ci]\nscans = ["crates/other/scanned"]\n' >>"$W/crates/leaf/Cargo.toml"
mkdir -p "$W/crates/other/scanned"
echo "data" >"$W/crates/other/scanned/data.txt"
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

PKGS=(leaf mid top other web docsreader flowd)

# Run select_packages on a branch with the given change and print the result: "selected:<names>" on one line.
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

ALL="docsreader flowd leaf mid other top web"
want leaf "leaf mid top" 'echo "// x" >>crates/leaf/src/lib.rs'
want top "top" 'echo "// x" >>crates/top/src/lib.rs'
want bun "web" 'echo "// x" >>web/src/app.ts'
want lane "" 'echo "rule: b" >>blueprint/rules/a.yaml'
want docs "" 'echo "more" >>docs/other.md'
want docs-embedded "docsreader" 'echo "more" >>docs/guide.md'
want unplaced-file "$ALL" 'echo x >stray.bin'
want lock "$ALL" 'echo "# x" >>Cargo.lock'
want ci-dir "$ALL" 'echo "# x" >>ci/note.txt'
want scripts-dir "$ALL" 'echo "# x" >>scripts/x.sh'
want forgectl-yaml "$ALL" 'echo "# x" >>.forgectl.yaml'
want lane-with-unplaced "$ALL" 'echo "r" >>blueprint/rules/a.yaml; echo x >stray.bin'
want reads "flowd other" 'echo "# x" >>crates/other/scripts/install.sh'
want reads-not-elsewhere "other" 'echo "// x" >>crates/other/src/lib.rs'
# Both directions of the scans narrowing. A scanned file selects the scanner and its owner, not leaf's dependents.
want scans-leaf-not-dependents "leaf other" 'echo "x" >>crates/other/scanned/data.txt'
# A change to the scanning crate's own source still reaches everything built on it.
want scans-owner-still-reaches-dependents "leaf mid top" 'echo "// x" >>crates/leaf/src/lib.rs'

# The working tree counts (CTL-N-3): the gate runs before a commit, so an edit nobody committed yet is the change.
# Like choose, with no commit. $2 names the select-packages.sh to source (default the branch's). It writes the reason
# the gate's last line would carry to $TMP/untested.
choose_uncommitted() {
  (
    cd "$W"
    git checkout -q -f -B branch main
    eval "$1"
    packages=("${PKGS[@]}")
    # shellcheck disable=SC1090
    . "${2:-ci/select-packages.sh}"
    select_packages >"$TMP/log" 2>&1 || { cat "$TMP/log" >&2; exit 1; }
    untested_reason 0 >"$TMP/untested"
    echo "selected:$(printf '%s\n' "${selected[@]}" | sort | tr '\n' ' ')"
    git checkout -q -f main
    git clean -q -fd
  )
}
want_uncommitted() { # name expected snippet
  local got
  got=$(choose_uncommitted "$3") || fail "$1: select_packages failed: $(cat "$TMP/log")"
  [ "$got" = "selected:$2 " ] || fail "$1: wanted [$2] got [$got]. Log: $(cat "$TMP/log")"
  echo "  ok $1: $2"
}
want_uncommitted worktree-unstaged "leaf mid top" 'echo "// x" >>crates/leaf/src/lib.rs'
want_uncommitted worktree-staged "top" 'echo "// x" >>crates/top/src/lib.rs; git add crates/top/src/lib.rs'
want_uncommitted worktree-untracked "other" 'echo "// x" >crates/other/src/new.rs'
[ ! -s "$TMP/untested" ] || fail "worktree: a run that tested a package has an untested reason: $(cat "$TMP/untested")"
want_uncommitted worktree-reads "flowd other" 'echo "# x" >>crates/other/scripts/install.sh'
# A changed tree that reaches no package: the gate's last line carries a reason, never a bare OK.
want_uncommitted worktree-lane "" 'echo "rule: b" >>blueprint/rules/a.yaml'
grep -q "^1 files differ from trunk and reach no package" "$TMP/untested" ||
  fail "worktree-lane: no reason for the gate's last line: [$(cat "$TMP/untested")]"
echo "  ok worktree-lane: the untested reason is: $(cat "$TMP/untested")"
# A tree that is trunk's has nothing to test and needs no reason.
want_uncommitted worktree-clean "" ':'
[ ! -s "$TMP/untested" ] || fail "worktree-clean: a clean tree has an untested reason: $(cat "$TMP/untested")"
echo "  ok worktree-clean: a tree with no change ends in a bare OK"

# Defeat: the commit-only diff (`git diff "$base" HEAD`) sees no uncommitted edit, so the same case selects nothing.
worktree_diff='{ git diff --name-only --no-renames "$base" && git ls-files --others --exclude-standard; }'
selector_text=$(cat "$ROOT/ci/select-packages.sh")
[[ "$selector_text" == *"$worktree_diff"* ]] ||
  fail "worktree defeat: the working-tree diff is not where the defeat expects it"
printf '%s\n' "${selector_text/"$worktree_diff"/git diff --name-only \"\$base\" HEAD}" >"$TMP/commit-only.sh"
grep -qF 'git diff --name-only "$base" HEAD' "$TMP/commit-only.sh" || fail "worktree defeat: the swap did not apply"
got=$(choose_uncommitted 'echo "// x" >>crates/leaf/src/lib.rs' "$TMP/commit-only.sh") ||
  fail "worktree defeat: select_packages failed: $(cat "$TMP/log")"
[ "$got" = "selected: " ] || fail "worktree defeat: the commit-only diff should select nothing, got [$got]"
echo "  ok worktree defeat: the commit-only diff selects nothing for an uncommitted edit"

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

# Defeat: trunk's selector ignores `reads`. The script change then misses flowd, which the reads case catches.
(
  cd "$W"
  git checkout -q -f main
  sed -i 's/^        for r in sorted(run_readers(reads, path)):$/        for r in ():/' ci/affected-packages.py
  grep -q '^        for r in ():$' ci/affected-packages.py || { echo "the reads loop is not where the defeat expects it" >&2; exit 1; }
  git add -A
  git commit -q -m "defeat: ignore reads"
) || fail "reads defeat: could not break the selector"
got=$(choose 'echo "# x" >>crates/other/scripts/install.sh') || fail "reads defeat: select_packages failed"
[ "$got" = "selected:other " ] || fail "reads defeat: a selector without reads should select only other, got [$got]"
echo "  ok reads defeat: a selector without reads selects [$got], not flowd"
(cd "$W" && git checkout -q -f main && git reset -q --hard HEAD~1)
want reads-restored "flowd other" 'echo "# x" >>crates/other/scripts/install.sh'

# Defeat: the old broad rule. Every scan is treated as a run-time read, so a scanned file selects the scanner's
# dependents. The scans case then selects mid and top as well, which the case catches.
(
  cd "$W"
  git checkout -q -f main
  sed -i 's/^        for path in ci.get("reads", \[\]):$/        for path in ci.get("reads", []) + ci.get("scans", []):/' ci/affected-packages.py
  grep -q 'ci.get("reads", \[\]) + ci.get("scans", \[\])' ci/affected-packages.py ||
    { echo "the reads loop is not where the scans defeat expects it" >&2; exit 1; }
  git add -A
  git commit -q -m "defeat: scans widen to reads"
) || fail "scans defeat: could not break the selector"
got=$(choose 'echo "x" >>crates/other/scanned/data.txt') || fail "scans defeat: select_packages failed"
[ "$got" = "selected:leaf mid other top " ] || fail "scans defeat: the old broad rule should select the dependents, got [$got]"
[ "$got" != "selected:leaf other " ] || fail "scans defeat: the broken selector was not caught"
echo "  ok scans defeat: the old broad rule selects [$got], so the scans case fails"
(cd "$W" && git checkout -q -f main && git reset -q --hard HEAD~1)
want scans-restored "leaf other" 'echo "x" >>crates/other/scanned/data.txt'

echo "ci-select-selftest: OK"
