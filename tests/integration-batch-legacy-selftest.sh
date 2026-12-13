#!/usr/bin/env bash
# tests/integration-batch-legacy-selftest.sh — the fallback batch script scripts/integration-batch-legacy.sh, for a
# forgectl with no batch commands (gate-batches-and-helper-in-repo, integration-batch-script-uses-forgectl-batch,
# docs/engineering-strategy.md section 4, "Batch gate runs, recorded 12 December 2026").
#
# The real script runs on a temp repository with three feature branches and a fake ci/select-packages.sh that prints
# the top directory of each file changed against main. The rules:
#   create   — the batch worktree is made under the worktree root on integration/<name>, each feature is merged
#              with --no-ff, and the map holds each feature's merge sha; a conflicting feature is aborted and left
#              out of the map;
#   packages — the batch's packages are the union of the features' changes;
#   refuse   — land refuses evidence for a stale sha, a fail line, a refused line (naming its not_run packages) and
#              a pass that left out a selected package, and main does not move;
#   land     — a pass for HEAD fast-forwards main to the batch head and prints one adopt-merged line per feature
#              at its own merge sha; it runs no adopt;
#   register — create registers the batch build dir for every mapped feature with a fake forgectl that knows
#              --batch, and land then prints no rm of it; a forgectl without --batch registers nothing and create
#              says to remove the dir by hand (forgectl-build-output-owns-batch-dirs);
#   defeat   — a copy of the script without the evidence sha check lands the stale evidence, and the refuse case
#              then fails.
# Wired into scripts/ci-gates.sh fast. Needs git and flock; no network, no Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/integration-batch-legacy-selftest.XXXXXX")"
trap 'rm -rf "$T"' EXIT
fail() {
  echo "integration-batch-legacy-selftest: FAIL: $*" >&2
  exit 1
}

# repo: main with a fake selector, then feature/a (a/), feature/b (b/), feature/c (conflicts with b on b/x).
make_repo() {
  rm -rf "$T/repo" "$T/wts"
  P="$T/repo"
  mkdir -p "$P/ci"
  git -C "$P" init -q -b main
  git -C "$P" config user.name t
  git -C "$P" config user.email t@t
  cat >"$P/ci/select-packages.sh" <<'SEL'
#!/usr/bin/env bash
cd "$(dirname "$0")/.."
git diff --name-only "$(git merge-base HEAD "${CI_TRUNK:-main}")" HEAD | cut -d/ -f1 | grep -v '^ci$' | sort -u
SEL
  echo base >"$P/README"
  git -C "$P" add -A
  git -C "$P" commit -q -m base
  local f
  for f in a b c; do
    git -C "$P" checkout -q -b "feature/$f" main
    mkdir -p "$P/${f/c/b}"
    echo "$f" >"$P/${f/c/b}/x"
    git -C "$P" add -A
    git -C "$P" commit -q -m "$f"
  done
  git -C "$P" checkout -q main
}

# ib <script> <dir> <args...>: one call; output in $T/out, exit code in $rc.
ib() {
  local script=$1 dir=$2
  shift 2
  rc=0
  (cd "$dir" && env INTEGRATION_WORKTREE_ROOT="$T/wts" INTEGRATION_MERGE_LOCK="$T/merge.lock" \
    INTEGRATION_BUILD_ROOT="$T/build" INTEGRATION_FORGECTL="$FCTL" \
    bash "$script" "$@" >"$T/out" 2>&1) || rc=$?
}
IB="$ROOT/scripts/integration-batch-legacy.sh"

# A fake forgectl that knows `register --batch`: it logs each register to $T/fctl.log and lists what it logged.
FCTL="$T/fake-forgectl"
cat >"$FCTL" <<FAKE
#!/usr/bin/env bash
case "\$*" in
  "build-output register --help") echo "      --batch <BATCH>" ;;
  "build-output register "*) echo "\$*" >>"$T/fctl.log"; echo "Registered" ;;
  "build-output list") [ -s "$T/fctl.log" ] && awk '{print \$4 "\t" \$(NF-2) "\tci-user:t\t1"}' "$T/fctl.log" ;;
  *) exit 2 ;;
esac
FAKE
chmod +x "$FCTL"

# A batch of a, b and the conflicting c. Sets B (worktree), MAP, HEAD_SHA, MAIN0.
batch() {
  make_repo
  MAIN0=$(git -C "$P" rev-parse main)
  ib "$1" "$P" create t1 a b c
  B="$T/wts/integration-t1"
  MAP=$(git -C "$B" rev-parse --path-format=absolute --git-path integration-map)
  HEAD_SHA=$(git -C "$B" rev-parse HEAD)
}

# create
batch "$IB"
[ "$rc" = 1 ] || fail "create: the conflicting feature c did not stop create (exit $rc): $(cat "$T/out")"
[ "$(git -C "$B" symbolic-ref --short HEAD)" = integration/t1 ] || fail "create: the worktree is not on integration/t1"
[ "$(cut -d' ' -f1 "$MAP" | tr '\n' ' ')" = "a b " ] || fail "create: the map is not a then b: $(cat "$MAP")"
sha_a=$(awk '$1=="a"{print $2}' "$MAP")
sha_b=$(awk '$1=="b"{print $2}' "$MAP")
[ "$sha_b" = "$HEAD_SHA" ] || fail "create: b's merge sha is not the batch head"
for s in "$sha_a" "$sha_b"; do
  [ "$(git -C "$B" rev-list --parents -n 1 "$s" | wc -w)" = 3 ] || fail "create: $s is not a --no-ff merge commit"
done
[ -z "$(git -C "$B" status --porcelain)" ] || fail "create: the aborted merge of c left the worktree dirty"
ib "$IB" "$P" create t1 a
grep -q "already in the batch: a" "$T/out" || fail "create: a second create merged a again: $(cat "$T/out")"

# register: the batch dir is owned by both mapped features.
want="build-output register --batch integration-t1 --feature a --feature b $T/build/integration-t1 --owner ci-user:"
[ "$(grep -c . "$T/fctl.log")" = 1 ] && grep -qF "$want" "$T/fctl.log" ||
  fail "register: wanted one '$want', got: $(cat "$T/fctl.log" 2>/dev/null)"
[ -d "$T/build/integration-t1" ] || fail "register: create did not make the batch build dir"
grep -q "registered $T/build/integration-t1 for batch integration-t1" "$T/out" || fail "register: no report: $(cat "$T/out")"
FCTL=false ib "$IB" "$P" create t1 a
grep -q "cannot register a batch, so remove $T/build/integration-t1 by hand" "$T/out" ||
  fail "register: a forgectl without --batch did not fall back to removal by hand: $(cat "$T/out")"

# packages
ib "$IB" "$B" packages
[ "$rc" = 0 ] && [ "$(tr '\n' ' ' <"$T/out")" = "a b " ] || fail "packages: wanted a b, got (exit $rc): $(cat "$T/out")"
ib "$IB" "$P" packages
[ "$rc" = 2 ] || fail "packages: ran outside a batch worktree"

# refuse: stale sha, fail line, a selected package left out. Returns 1 when any refusal is missing.
refuse() {
  local stale
  stale=$(git -C "$B" rev-parse HEAD^)
  echo "gate-packages pass sha=$stale tree=x packages=a,b time=t" >"$T/stale.txt"
  ib "$1" "$B" land --evidence "$T/stale.txt"
  [ "$rc" = 2 ] || return 1
  echo "gate-packages fail sha=$HEAD_SHA tree=x packages=a,b time=t" >"$T/failed.txt"
  ib "$1" "$B" land --evidence "$T/failed.txt"
  [ "$rc" = 2 ] || return 1
  echo "gate-packages refused sha=$HEAD_SHA tree=x packages=a not_run=x,y reason=floor time=t" >"$T/refused.txt"
  ib "$1" "$B" land --evidence "$T/refused.txt"
  [ "$rc" = 2 ] && grep -q "did not run: x y" "$T/out" || return 1
  echo "gate-packages pass sha=$HEAD_SHA tree=x packages=a time=t" >"$T/narrow.txt"
  ib "$1" "$B" land --evidence "$T/narrow.txt"
  [ "$rc" = 2 ] && grep -q "did not test: b" "$T/out" || return 1
  [ "$(git -C "$P" rev-parse main)" = "$MAIN0" ] || return 1
}
refuse "$IB" || fail "refuse: a bad evidence file landed or main moved (exit $rc): $(cat "$T/out")"

# land
echo "gate-packages pass sha=$HEAD_SHA tree=x packages=a,b time=t" >"$T/pass.txt"
ib "$IB" "$B" land --evidence "$T/pass.txt"
[ "$rc" = 0 ] || fail "land: exit $rc: $(cat "$T/out")"
[ "$(git -C "$P" rev-parse main)" = "$HEAD_SHA" ] || fail "land: main is not at the batch head"
grep -qx "  forgectl adopt-merged a --commit $sha_a" "$T/out" || fail "land: no adopt line for a at $sha_a: $(cat "$T/out")"
grep -qx "  forgectl adopt-merged b --commit $sha_b" "$T/out" || fail "land: no adopt line for b at $sha_b: $(cat "$T/out")"
grep -q "rm -rf" "$T/out" && fail "land: printed an rm of a registered batch dir: $(cat "$T/out")"
grep -q "the last adopt-merged frees $T/build/integration-t1" "$T/out" || fail "land: no note of the registered dir: $(cat "$T/out")"

# defeat: without the sha check, stale evidence lands.
sed 's/\[ "$ev_sha" = "$head" \] || die/true || die/' "$IB" >"$T/defeat.sh"
cmp -s "$IB" "$T/defeat.sh" && fail "defeat: the sed changed nothing, so the defeat run proves nothing"
git -C "$P" worktree remove --force "$B"
batch "$T/defeat.sh"
if refuse "$T/defeat.sh"; then fail "defeat: stale evidence was refused without the sha check"; fi
echo "integration-batch-legacy-selftest: ok (create, register, packages, refuse: stale, fail, refused line, narrow; land, defeat)"
