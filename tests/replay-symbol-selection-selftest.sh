#!/usr/bin/env bash
# tests/replay-symbol-selection-selftest.sh — scripts/replay-symbol-selection.sh on a fixture repository with a stub
# sharp and a stub cargo (symbol-aware-test-runner-design).
#
# Cases:
#   rows      each of the newest merges that change a .rs file has one row. A merge of documents and a plain commit have none
#   errors    a sharp that fails, one that runs too long and a failed `cargo metadata` each make an error row with its
#             cause, and the merges after them are still replayed
#   all       sharp is asked also when level two answers `all`, and its answer is the row
#   outside   a selection that names a package level two did not choose is a fallback
#   resume    a stopped replay keeps its finished rows, and the next run does only the missing ones
#   against   --only and --against compare rows with a table, and a changed reason exits 1
#   refusals  another sharp on the same state, and a worktree the script did not make
# Defeat runs: a copy that skips a failed replay must fail `rows`, and a copy that asks sharp nothing when level two
# answers `all` must fail `all`.
#
# No network, no real cargo, no rust-analyzer. Wired into scripts/ci-gates.sh.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT=$ROOT/scripts/replay-symbol-selection.sh
mkdir -p "$HOME/tmp"
T=$(mktemp -d "$HOME/tmp/replay-selftest.XXXXXX")
trap 'rm -rf "$T"' EXIT
fail() { echo "replay-symbol-selection-selftest: FAIL $*" >&2; exit 1; }

R=$T/repo
mkdir -p "$R" "$T/bin"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
g() { git -C "$R" "$@"; }

# Two packages, `mid` depends on `leaf`. The stub answers `cargo metadata` for the checkout it runs in.
cat >"$T/bin/cargo" <<'STUB'
#!/usr/bin/env bash
[ "$1" = metadata ] || { echo "stub cargo: unexpected $*" >&2; exit 9; }
if [ -e broken-manifest ]; then printf 'error: failed to load manifest\n  at line 1\n' >&2; exit 101; fi
python3 - <<'PY'
import json, os
root = os.getcwd()
def package(name, deps):
    d = f"{root}/melt/crates/{name}"
    return {"name": name, "id": name, "manifest_path": f"{d}/Cargo.toml", "source": None, "metadata": None,
            "dependencies": [{"name": x, "path": f"{root}/melt/crates/{x}", "kind": None} for x in deps],
            "targets": [{"name": name, "kind": ["lib"], "src_path": f"{d}/src/lib.rs"}]}
packages = [package("leaf", []), package("mid", ["leaf"]), package("lone", [])]
print(json.dumps({"packages": packages, "workspace_members": [p["id"] for p in packages], "workspace_root": root,
                  "target_directory": f"{root}/target", "resolve": None}))
PY
STUB
printf '#!/bin/sh\necho rust-analyzer 0.0 stub\n' >"$T/bin/rust-analyzer"
# The stub sharp answers by the subject of the merge it is asked about.
cat >"$T/bin/sharp" <<STUB
#!/usr/bin/env bash
T=$T
STUB
cat >>"$T/bin/sharp" <<'STUB'
while [ $# -gt 0 ]; do [ "$1" = --head ] && head=$2; [ "$1" = --base ] && base=$2; shift; done
subject=$(git log -1 --format=%s "$head")
[ "$(git rev-parse HEAD)" = "$head" ] && [ "$(git rev-parse "$head^1")" = "$base" ] || { echo "wrong checkout" >&2; exit 8; }
echo "$subject" >>"$T/calls"
if [ "$(cat "$T/stop-at" 2>/dev/null)" = "$subject" ]; then kill -TERM "$(cat "$T/pid")"; sleep 20; fi
answer() { printf '{"fallback":%s,"fallback_reason":%s,"selected_tests":%s,"selected_packages":%s,"doctests":%s}\n' "$@"; }
case "$subject" in
  *narrow*) answer false null '["leaf/src/lib.rs::a","mid/src/lib.rs::b"]' '["leaf","mid"]' true ;;
  *gate*) answer false null '["leaf/src/lib.rs::a"]' '["leaf"]' false ;;
  *fails*) echo "sharp: no such object" >&2; exit 1 ;;
  *slow*) sleep 20 ;;
  *outside*) answer false null '["lone/src/lib.rs::c"]' '["lone"]' false ;;
  *) answer true '"public API change: the signature of `pub` `f` in melt/crates/leaf/src/lib.rs | x"' '[]' '[]' false ;;
esac
STUB
chmod +x "$T"/bin/*
export PATH="$T/bin:$PATH" SHARP_BIN=$T/bin/sharp

git init -q -b main "$R"
mkdir -p "$R/ci" "$R/scripts" "$R/docs" "$R"/melt/crates/{leaf,mid,lone}/src
cp "$ROOT/ci/affected-packages.py" "$ROOT/ci/select-packages.sh" "$R/ci/"
cp "$ROOT/.forgectl.yaml" "$R/"
for p in leaf mid lone; do echo "fn f() {}" >"$R/melt/crates/$p/src/lib.rs"; done
g add -A
g commit -qm base
change() { # <subject> <file>...
  local subject=$1 f
  shift
  g checkout -qb side
  for f in "$@"; do echo "// $subject" >>"$R/$f"; done
  g add -A
  g commit -qm "work on $subject"
  g checkout -q main
  g merge -q --no-ff -m "$subject" side
  g branch -qD side
}
leaf=melt/crates/leaf/src/lib.rs
change "merge: too old to be counted" $leaf
change "merge: narrow" $leaf
change "merge: gate" $leaf scripts/x.sh
change "merge: documents" docs/a.md
change "merge: fails" $leaf
change "Merge main" $leaf
echo "// plain" >>"$R/$leaf"
g commit -qam "a plain commit"
change "merge: slow" $leaf
change "merge: metadata" $leaf broken-manifest
g rm -q broken-manifest
g commit -qm "the manifest is whole again"
change "merge: outside" $leaf
sha() { g log --format='%H %s' main | sed -nE "s/^([0-9a-f]+) $1\$/\1/p"; }

run() { # <script> <state> [args...]
  local script=$1 state=$2
  shift 2
  (cd "$R" && exec bash "$script" --state "$state" --count 7 --timeout 2 --worktree "$T/wt" "$@") >"$T/out" 2>&1
}
row() { grep -F "| \`$(sha "$1")\` |" "$2" | sed -E 's/ +\|/ |/g'; }

rows_case() { # <script> <state>: one row for each merge that changes a .rs file
  local want
  run "$1" "$2" || return 1
  for want in "merge: narrow" "merge: gate" "merge: fails" "Merge main" "merge: slow" "merge: metadata" "merge: outside"; do
    [ "$(row "$want" "$2/symbol-replay.md" | wc -l)" = 1 ] || { echo "no single row for '$want'" >>"$T/out"; return 1; }
  done
  [ "$(grep -c '^| `' "$2/symbol-replay.md")" = 7 ]
}
all_case() { # <state>: level two answered `all` and the row holds sharp's own answer
  row "merge: gate" "$1/symbol-replay.md" | grep -q '| no | all | narrowed | 1 | '
}

rows_case "$SCRIPT" "$T/s1" || fail "rows: $(cat "$T/out")"
table=$T/s1/symbol-replay.md
all_case "$T/s1" || fail "all: $(cat "$table")"
row "merge: narrow" "$table" | grep -q '| no | 2 of 3 | narrowed | 2 + doctests | .* | none | none |' || fail "narrow: $(cat "$table")"
row "merge: fails" "$table" | grep -q '| error | package set | .* | sharp failed | `sharp failed (exit 1): sharp: no such object` |' ||
  fail "errors, sharp fails: $(cat "$table")"
row "merge: slow" "$table" | grep -q '| error | package set | .* | sharp timed out | `sharp ran past 2 s` |' ||
  fail "errors, sharp runs too long: $(cat "$table")"
row "merge: metadata" "$table" |
  grep -q '| unknown | error | package set | .* | cargo metadata failed | `cargo metadata failed (exit 101): error: failed to load manifest` |' ||
  fail "errors, cargo metadata: $(cat "$table")"
row "merge: outside" "$table" | grep -q '| fallback | package set | .* | outside the package selection |' || fail "outside: $(cat "$table")"
row "Merge main" "$table" | grep -q '| yes | 2 of 3 | fallback | .* | public API change | `public API change: the signature of pub f in melt/crates/leaf/src/lib.rs / x` |' ||
  fail "a fallback row: $(cat "$table")"
grep -qE '^\| Fallback rate +\| +28.6% \|$' "$table" || fail "summary, 2 of 7: $(cat "$table")"
grep -qE '^\| Fallback rate without catch-up merges +\| +16.7% \|$' "$table" || fail "summary, 1 of 6: $(cat "$table")"
grep -qE '^\| Error +\| +3 \|$' "$table" || fail "summary, errors: $(cat "$table")"

# resume: the oldest merge is replayed last. A signal there loses that row and no other.
: >"$T/calls"
echo "merge: narrow" >"$T/stop-at"
(cd "$R" && echo "$BASHPID" >"$T/pid" && exec bash "$SCRIPT" --state "$T/s2" --count 7 --timeout 5 --worktree "$T/wt") >"$T/out" 2>&1 &&
  fail "resume: the stopped replay passed"
[ "$(find "$T/s2/rows" -name '*.json' | wc -l)" = 6 ] || fail "resume: the finished rows are not kept: $(ls "$T/s2/rows")"
[ ! -e "$T/s2/rows/$(sha 'merge: narrow').json" ] || fail "resume: the stopped merge has a row"
rm "$T/stop-at"
: >"$T/calls"
(cd "$R" && bash "$SCRIPT" --state "$T/s2" --count 7 --timeout 5 --worktree "$T/wt") >"$T/out" 2>&1 || fail "resume: $(cat "$T/out")"
[ "$(cat "$T/calls")" = "merge: narrow" ] || fail "resume: the second run asked again: $(cat "$T/calls")"

# against
two=$(sha "merge: gate"),$(sha "Merge main")
run "$SCRIPT" "$T/s3" --only "$two" --against "$table" || fail "against: $(cat "$T/out")"
grep -q '2 of 2 rows agree' "$T/out" || fail "against: $(cat "$T/out")"
[ ! -e "$T/s3/symbol-replay.md" ] || fail "against: --only wrote a table"
sed 's/the signature of pub f/another reason/' "$table" >"$T/changed.md"
if run "$SCRIPT" "$T/s3" --only "$two" --against "$T/changed.md"; then fail "against: a changed reason passed"; fi

# refusals
cp "$T/bin/sharp" "$T/other-sharp"
echo "# another program" >>"$T/other-sharp"
if SHARP_BIN=$T/other-sharp run "$SCRIPT" "$T/s1"; then fail "refusals: another sharp shares the state"; fi
grep -q 'holds rows of another run' "$T/out" || fail "refusals: $(cat "$T/out")"
g worktree add -q --detach "$T/foreign" main
if (cd "$R" && bash "$SCRIPT" --state "$T/s4" --count 7 --worktree "$T/foreign") >"$T/out" 2>&1; then
  fail "refusals: a worktree the script did not make was used"
fi
grep -q 'is not a worktree this script made' "$T/out" || fail "refusals: $(cat "$T/out")"

# Defeat runs.
sed 's/^path = os.path.join(os.path.dirname(work), "rows".*/if row["outcome"] == "error": sys.exit(0)\n&/' \
  "$SCRIPT" >"$T/skips.sh"
cmp -s "$SCRIPT" "$T/skips.sh" && fail "defeat, skipped errors: the copy is unchanged"
if rows_case "$T/skips.sh" "$T/d1"; then fail "defeat, skipped errors: the rows case passed"; fi
sed 's/^    bounded "\$limit" "\$work\/symbol.json"/    [ "$level" != ALL ] \&\& &/' "$SCRIPT" >"$T/hides.sh"
cmp -s "$SCRIPT" "$T/hides.sh" && fail "defeat, all hides: the copy is unchanged"
run "$T/hides.sh" "$T/d2" || true
if [ -f "$T/d2/symbol-replay.md" ] && all_case "$T/d2"; then fail "defeat, all hides: the all case passed"; fi
grep -q "$(sha 'merge: gate' | cut -c1-9) level two all: error" "$T/out" || fail "defeat, all hides: $(cat "$T/out")"

echo "replay-symbol-selection-selftest: ok"
