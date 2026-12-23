#!/usr/bin/env bash
# tests/integration-batch-selftest.sh — the batch script scripts/integration-batch.sh, which composes, records and
# lands through forgectl's batch commands (integration-batch-script-uses-forgectl-batch; docs/engineering-strategy.md
# section 4, "Batch gate runs, recorded 12 December 2026").
#
# Two modes. In both, a `forgectl` first on PATH fails the test when it is called with `force-close` or
# `adopt-merged`, and the script itself holds none of the old merging (grep).
#
# Stub mode (the default; scripts/ci-gates.sh fast runs it, in the CI image, with no forgectl and no flowd). The
# `forgectl` on PATH is a stub that logs every call and answers from fixtures. It checks the script's own work:
#   create  — exactly one `batch-compose <name> --feature <id>...` with the ids in order, the worktree on
#             integration/<name>, the batch build dir registered for every member; the <feature>=<branch> form is
#             refused;
#   land    — `batch-record` then `merge-feature --batch <name> --no-push`, in that order, the second under the
#             merge lock; the batch worktree is removed and the output names no adopt-merged;
#   codes   — a stub exit 6 makes land exit 2 and leaves the worktree on its branch; an exit 1 makes it exit 1;
#   old     — a forgectl whose help lacks batch-compose makes create exit 2 with `has no batch-compose`, and no ref
#             and no worktree changes;
#   lane    — accepts-lane exits 0 when `batch-record --help` names gate-lane and 2 with a named message when it does
#             not; land with a last `gate-lane` line does the same before batch-record, and lands with a newer stub;
#   packages — the union of the members' changes;
#   defeat  — a copy of the script that skips batch-record fails the order check, and one that prints an
#             adopt-merged line fails the output check and the grep; one whose land asks no probe fails the lane check.
#
# Real mode (INTEGRATION_SELFTEST_REAL=1, INTEGRATION_FORGECTL names a forgectl build with the batch commands and
# FLOWD_SOCKET a flowd that allows merge-feature; ctl/tests/integration_batch_script.rs runs it). A wrapper first on
# PATH passes every call but the forbidden two to that build. On a scratch repo and plan store it checks:
#   conflict — create with a conflicting feature exits non-zero, names the feature and a path, and leaves no
#              integration/<name> branch and no worktree;
#   refuse   — land with evidence for a stale sha, a fail line, or a missing package exits 2 with forgectl's reason;
#              a refused line exits 2 naming its not_run packages; a member with an open criterion exits 2 naming
#              it; trunk and both features stay unchanged each time;
#   lane     — a `gate-lane` line reaches forgectl: a docs lane on a trunk with no picker is refused by name;
#   land     — a pass for the tip lands: trunk is at the tip, both features read merged, both feature branches and
#              integration/<name> are gone, the output names no adopt-merged, and the plan export holds no
#              force-close;
#   defeat   — a copy of the script that skips batch-record does not print forgectl's stale-sha reason.
# Needs git, flock and python3; no network, no Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IB="$ROOT/scripts/integration-batch.sh"
fail() {
  echo "integration-batch-selftest: FAIL: $*" >&2
  exit 1
}
REAL=${INTEGRATION_SELFTEST_REAL:-}
if [ -n "$REAL" ]; then
  REAL_FCTL=${INTEGRATION_FORGECTL:-}
  [ -n "$REAL_FCTL" ] && [ -x "$REAL_FCTL" ] && [ -f "$REAL_FCTL" ] ||
    fail "real mode: INTEGRATION_FORGECTL (${REAL_FCTL:-unset}) is not an executable forgectl build"
  [ -n "${FLOWD_SOCKET:-}" ] || fail "real mode: FLOWD_SOCKET is unset: name a flowd that allows merge-feature"
  REAL_FCTL=$(readlink -f "$REAL_FCTL")
fi
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/integration-batch-selftest.XXXXXX")"
trap 'rm -rf "$T"' EXIT
unset INTEGRATION_FORGECTL INTEGRATION_FORGECTL_GUARD CI_TRUNK
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t

# The script holds none of the old merging (criterion: grep prints nothing).
grep_old() { ! grep -n 'adopt-merged\|integration-map\|merge --no-ff\|merge -q --ff-only' "$1"; }
grep_old "$IB" >/dev/null || fail "grep: the script still holds the old merging: $(grep_old "$IB")"

# ib <script> <dir> <args...>: one call with the `forgectl` of $T/bin first on PATH; output in $T/out, exit in $rc.
ib() {
  local script=$1 dir=$2
  shift 2
  rc=0
  (cd "$dir" && env PATH="$T/bin:$PATH" INTEGRATION_WORKTREE_ROOT="$T/wts" INTEGRATION_MERGE_LOCK="$T/merge.lock" \
    INTEGRATION_BUILD_ROOT="$T/build" bash "$script" "$@" >"$T/out" 2>&1) || rc=$?
}
forbidden_check() {
  [ ! -e "$T/forbidden" ] || fail "forgectl was called with a forbidden command: $(cat "$T/forbidden")"
}
no_adopt() { ! grep -q adopt-merged "$T/out"; }

# The forbidden-command guard both `forgectl`s start with.
GUARD_CASE='case " $* " in *" force-close "* | *" adopt-merged "*) echo "$*" >>"'"$T"'/forbidden"; exit 99 ;; esac'
mkdir -p "$T/bin"

if [ -z "$REAL" ]; then
  # ---------------------------------------------------------------- stub mode
  # repo: main with a fake selector, then feature/a (a/) and feature/b (b/).
  P="$T/repo"
  mkdir -p "$P/ci"
  git -C "$P" init -q -b main
  cat >"$P/ci/select-packages.sh" <<'SEL'
#!/usr/bin/env bash
cd "$(dirname "$0")/.."
git diff --name-only "$(git merge-base HEAD "${CI_TRUNK:-main}")" HEAD | cut -d/ -f1 | grep -v '^ci$' | sort -u
SEL
  echo base >"$P/README"
  git -C "$P" add -A
  git -C "$P" commit -q -m base
  for f in a b; do
    git -C "$P" checkout -q -b "feature/$f" main
    mkdir -p "$P/$f"
    echo "$f" >"$P/$f/x"
    git -C "$P" add -A
    git -C "$P" commit -q -m "$f"
  done
  git -C "$P" checkout -q main

  # The stub: logs `<cwd> <locked|free> <args>` to calls.log. Fixtures: $T/no-batch (help lacks batch-compose), $T/no-lane (batch-record --help lacks gate-lane),
  # $T/exit-<command> (that command's exit code).
  cat >"$T/bin/forgectl" <<STUB
#!/usr/bin/env bash
$GUARD_CASE
lock=free
flock -n "$T/merge.lock" true 2>/dev/null || lock=locked
echo "\$PWD \$lock \$*" >>"$T/calls.log"
code() { [ -f "$T/exit-\$1" ] && exit "\$(cat "$T/exit-\$1")"; return 0; }
case "\$1" in
  --help) [ -e "$T/no-batch" ] && echo "  merge-feature" || printf '  batch-compose\n  show-batch\n  batch-record\n' ;;
  batch-compose)
    code batch-compose
    name=\$2; shift 2
    : >"$T/members"
    while [ \$# -gt 0 ]; do [ "\$1" = --feature ] && echo "\$2" >>"$T/members"; shift; done
    tip=\$(git rev-parse main)
    while read -r id; do
      tree=\$(git merge-tree --write-tree "\$tip" "feature/\$id") || exit 6
      tip=\$(git commit-tree -p "\$tip" -p "feature/\$id" -m "merge: \$id" "\$tree")
    done <"$T/members"
    git update-ref "refs/heads/integration/\$name" "\$tip" ;;
  show-batch)
    printf '{"members": ['
    sep=
    while read -r id; do printf '%s{"id": "%s", "branch": "feature/%s"}' "\$sep" "\$id" "\$id"; sep=", "; done <"$T/members"
    printf ']}\n' ;;
  batch-record)
    if [ "\$2" = --help ]; then
      [ -e "$T/no-lane" ] && echo 'Record a hand-run gate-packages line' || echo 'Record a hand-run gate-packages or gate-lane line'
      exit 0
    fi
    code batch-record; echo "recorded" ;;
  merge-feature)
    code merge-feature
    git update-ref refs/heads/main "integration/\$3" && git branch -q -D "integration/\$3" ;;
  *) code "\$1"; echo ok ;;
esac
STUB
  chmod +x "$T/bin/forgectl"
  calls() { cut -d' ' -f2- "$T/calls.log" 2>/dev/null | grep -v -- ' --help$' || true; }

  # stub_cases <script>: the create and land checks of the script's own work. Returns 1 at the first one missing.
  stub_cases() {
    rm -f "$T/calls.log" "$T"/exit-*
    ib "$1" "$P" create t1 a b
    [ "$rc" = 0 ] || { why="create exit $rc: $(cat "$T/out")"; return 1; }
    [ "$(calls | grep -c ' batch-compose ')" = 1 ] && calls | grep -qx 'free batch-compose t1 --feature a --feature b' ||
      { why="create: wanted one 'batch-compose t1 --feature a --feature b', got: $(calls)"; return 1; }
    [ "$(git -C "$T/wts/integration-t1" symbolic-ref --short HEAD)" = integration/t1 ] ||
      { why="create: the worktree is not on integration/t1"; return 1; }
    calls | grep -qF "free build-output register --batch integration-t1 --feature a --feature b $T/build/integration-t1 --owner ci-user:" ||
      { why="create: no batch build dir register: $(calls)"; return 1; }
    tip=$(git -C "$P" rev-parse integration/t1)
    echo "gate-packages pass sha=$tip tree=x packages=a,b time=t" >"$T/pass.txt"
    : >"$T/calls.log"
    ib "$1" "$T/wts/integration-t1" land --evidence "$T/pass.txt"
    [ "$rc" = 0 ] || { why="land exit $rc: $(cat "$T/out")"; return 1; }
    [ "$(calls | tr '\n' '|')" = "free batch-record t1 --evidence $T/pass.txt|locked merge-feature --batch t1 --no-push|" ] ||
      { why="land: wanted batch-record then merge-feature --batch t1 --no-push under the lock, got: $(calls)"; return 1; }
    no_adopt || { why="land: the output names adopt-merged: $(cat "$T/out")"; return 1; }
    grep -qx "landed: main is at $tip" "$T/out" || { why="land: no landed line: $(cat "$T/out")"; return 1; }
    [ ! -e "$T/wts/integration-t1" ] || { why="land: the batch worktree is still there"; return 1; }
    ! git -C "$P" rev-parse -q --verify integration/t1 >/dev/null || { why="land: integration/t1 is still there"; return 1; }
  }
  stub_cases "$IB" || fail "$why"
  forbidden_check
  # Every forgectl call ran in the principal checkout.
  [ -z "$(cut -d' ' -f1 "$T/calls.log" | grep -vx "$P")" ] || fail "a forgectl call ran outside the principal: $(cat "$T/calls.log")"

  # create: the <feature>=<branch> form is gone.
  ib "$IB" "$P" create t9 a=feature/a
  [ "$rc" = 2 ] && grep -q "form is gone" "$T/out" || fail "create: the <feature>=<branch> form was not refused (exit $rc): $(cat "$T/out")"

  # codes: a forgectl refusal (6) is 2 and leaves the worktree on its branch; a failure (1) is 1.
  git -C "$P" reset -q --hard "$(git -C "$P" rev-list --max-parents=0 HEAD)"
  ib "$IB" "$P" create t2 a b
  [ "$rc" = 0 ] || fail "codes: create exit $rc: $(cat "$T/out")"
  main0=$(git -C "$P" rev-parse main)
  tip=$(git -C "$P" rev-parse integration/t2)
  echo "gate-packages pass sha=$tip tree=x packages=a,b time=t" >"$T/pass.txt"
  echo 6 >"$T/exit-merge-feature"
  ib "$IB" "$T/wts/integration-t2" land --evidence "$T/pass.txt"
  [ "$rc" = 2 ] || fail "codes: a merge-feature exit 6 made land exit $rc: $(cat "$T/out")"
  [ "$(git -C "$T/wts/integration-t2" symbolic-ref --short -q HEAD)" = integration/t2 ] ||
    fail "codes: a refused landing left the worktree off integration/t2"
  [ "$(git -C "$P" rev-parse main)" = "$main0" ] || fail "codes: a refused landing moved main"
  echo 1 >"$T/exit-merge-feature"
  ib "$IB" "$T/wts/integration-t2" land --evidence "$T/pass.txt"
  [ "$rc" = 1 ] || fail "codes: a merge-feature exit 1 made land exit $rc: $(cat "$T/out")"
  rm -f "$T/exit-merge-feature"
  echo 6 >"$T/exit-batch-record"
  : >"$T/calls.log"
  ib "$IB" "$T/wts/integration-t2" land --evidence "$T/pass.txt"
  [ "$rc" = 2 ] || fail "codes: a batch-record exit 6 made land exit $rc: $(cat "$T/out")"
  calls | grep -q merge-feature && fail "codes: land ran merge-feature after batch-record refused: $(calls)"
  rm -f "$T/exit-batch-record"

  # packages: the union of the members' changes, only from a batch worktree.
  ib "$IB" "$T/wts/integration-t2" packages
  [ "$rc" = 0 ] && [ "$(tr '\n' ' ' <"$T/out")" = "a b " ] || fail "packages: wanted a b, got (exit $rc): $(cat "$T/out")"
  ib "$IB" "$P" packages
  [ "$rc" = 2 ] || fail "packages: ran outside a batch worktree"

  # lane: the probe, and land behind it. The older stub's help names no gate-lane.
  no_lane='integration-batch: this forgectl accepts no gate-lane line: land with a gate-packages line'
  ib "$IB" "$P" accepts-lane
  [ "$rc" = 0 ] || fail "lane: accepts-lane exit $rc with a newer forgectl: $(cat "$T/out")"
  touch "$T/no-lane"
  ib "$IB" "$P" accepts-lane
  [ "$rc" = 2 ] && grep -qxF "$no_lane" "$T/out" || fail "lane: accepts-lane with an older forgectl: exit $rc: $(cat "$T/out")"
  printf 'gate-packages pass sha=%s tree=x packages=a,b time=t\ngate-lane pass lane=code sha=%s tree=x time=t\n' "$tip" "$tip" >"$T/lane.txt"
  # old_lane_case <script>: an older forgectl gets neither batch-record nor merge-feature for a gate-lane line.
  old_lane_case() {
    : >"$T/calls.log"
    ib "$1" "$T/wts/integration-t2" land --evidence "$T/lane.txt"
    [ "$rc" = 2 ] && grep -qxF "$no_lane" "$T/out" || { why="lane: land with an older forgectl: exit $rc: $(cat "$T/out")"; return 1; }
    [ -z "$(calls)" ] || { why="lane: an older forgectl was called: $(calls)"; return 1; }
  }
  old_lane_case "$IB" || fail "$why"
  # defeat: a land that asks no probe hands the line to the older forgectl.
  sed '/gate-lane \]\] && need_lane$/d' "$IB" >"$T/defeat-lane.sh"
  cmp -s "$IB" "$T/defeat-lane.sh" && fail "defeat: the lane probe sed changed nothing"
  echo 6 >"$T/exit-batch-record"
  if old_lane_case "$T/defeat-lane.sh"; then fail "defeat: a land with no probe passed the older-stub case"; fi
  rm -f "$T/exit-batch-record"
  # A last gate-packages line needs no probe, whatever came before it.
  tac "$T/lane.txt" >"$T/packages-last.txt"
  echo 6 >"$T/exit-merge-feature"
  : >"$T/calls.log"
  ib "$IB" "$T/wts/integration-t2" land --evidence "$T/packages-last.txt"
  calls | grep -q "batch-record t2 --evidence $T/packages-last.txt" ||
    fail "lane: a last gate-packages line did not reach an older forgectl (exit $rc): $(cat "$T/out")"
  rm -f "$T/no-lane" "$T/exit-merge-feature"
  : >"$T/calls.log"
  ib "$IB" "$T/wts/integration-t2" land --evidence "$T/lane.txt"
  [ "$rc" = 0 ] || fail "lane: land with a newer forgectl: exit $rc: $(cat "$T/out")"
  [ "$(calls | tr '\n' '|')" = "free batch-record t2 --evidence $T/lane.txt|locked merge-feature --batch t2 --no-push|" ] ||
    fail "lane: wanted batch-record then merge-feature --batch t2 --no-push under the lock, got: $(calls)"
  git -C "$P" reset -q --hard "$main0"

  # old: a forgectl with no batch-compose is refused by name, and nothing is written.
  touch "$T/no-batch"
  before="$(git -C "$P" for-each-ref)|$(git -C "$P" worktree list --porcelain)"
  : >"$T/calls.log"
  ib "$IB" "$P" create t3 a b
  [ "$rc" = 2 ] && grep -q "has no batch-compose" "$T/out" || fail "old: create did not refuse by name (exit $rc): $(cat "$T/out")"
  [ "$before" = "$(git -C "$P" for-each-ref)|$(git -C "$P" worktree list --porcelain)" ] ||
    fail "old: a ref or a worktree changed"
  [ -z "$(calls)" ] || fail "old: forgectl got calls beyond --help: $(calls)"
  [ ! -e "$T/wts/integration-t3" ] || fail "old: the worktree was made"
  rm -f "$T/no-batch"

  # defeat: without batch-record the order check fails; with an adopt-merged line the output check and grep fail.
  sed '/fc batch-record "$name"/,/^  }$/d' "$IB" >"$T/defeat-record.sh"
  cmp -s "$IB" "$T/defeat-record.sh" && fail "defeat: the batch-record sed changed nothing"
  if stub_cases "$T/defeat-record.sh"; then fail "defeat: a script with no batch-record passed the order check"; fi
  [[ "$why" == *"wanted batch-record then merge-feature"* ]] || fail "defeat: the no-batch-record run failed elsewhere: $why"
  git -C "$P" worktree remove --force "$T/wts/integration-t1" 2>/dev/null || true
  git -C "$P" branch -q -D integration/t1 2>/dev/null || true
  sed 's|^  echo "  git push origin $trunk"$|&\n  echo "  forgectl adopt-merged x --commit $head"|' "$IB" >"$T/defeat-adopt.sh"
  cmp -s "$IB" "$T/defeat-adopt.sh" && fail "defeat: the adopt-merged sed changed nothing"
  if stub_cases "$T/defeat-adopt.sh"; then fail "defeat: a script that prints adopt-merged passed the output check"; fi
  [[ "$why" == *"names adopt-merged"* ]] || fail "defeat: the adopt-merged run failed elsewhere: $why"
  grep_old "$T/defeat-adopt.sh" >/dev/null && fail "defeat: the grep missed an adopt-merged line"
  forbidden_check
  echo "integration-batch-selftest: ok (stub: create, land order under the lock, exit codes, refused form, packages, no batch-compose, lane probe; defeat: no batch-record, adopt-merged line, no lane probe)"
  exit 0
fi

# ---------------------------------------------------------------- real mode
export HOME="$T/home" XDG_STATE_HOME="$T/state" XDG_CONFIG_HOME="$T/xdg" FORGECTL_DB="$T/repo.plan"
export FORGECTL_AGENT=integration-batch-selftest
mkdir -p "$HOME" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME"
cat >"$T/bin/forgectl" <<WRAP
#!/usr/bin/env bash
$GUARD_CASE
exec "$REAL_FCTL" "\$@"
WRAP
chmod +x "$T/bin/forgectl"
F="$T/bin/forgectl"
P="$T/repo"
fok() { (cd "$P" && "$F" "$@") >"$T/fout" 2>&1 || fail "forgectl $*: $(cat "$T/fout")"; }
put() {
  mkdir -p "$(dirname "$P/$1")"
  printf '%b' "$2" >"$P/$1"
}

# repo: main holds trunk's selector, so batch-record checks the packages; feature/a writes alpha, feature/b and
# feature/c both write beta/src/b.rs.
mkdir -p "$P"
git -C "$P" init -q -b main
put base.txt 'base\n'
put ci/affected-packages.py 'import sys
a = sys.argv
changed = [l.strip() for l in open(a[a.index("--changed") + 1]) if l.strip()]
names = []
for c in changed:
    top = c.split("/")[0]
    if top in ("alpha", "beta"):
        if top not in names:
            names.append(top)
    else:
        print("ALL")
        sys.exit(0)
print("\\n".join(names))
'
put ci/select-packages.sh "list_ci_packages() { printf 'alpha\\\\nbeta\\\\n'; }\n"
put .forgectl.yaml 'ci:\n  command: true\n'
put Cargo.toml '[workspace]\nmembers = ["alpha", "beta"]\nresolver = "2"\n'
for pkg in alpha beta; do
  put "$pkg/Cargo.toml" "[package]\nname = \"$pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
  put "$pkg/src/lib.rs" ''
done
git -C "$P" add -A
git -C "$P" commit -q -m base
for spec in a:alpha/src/a.rs b:beta/src/b.rs c:beta/src/b.rs; do
  id=${spec%%:*}
  file=${spec#*:}
  git -C "$P" checkout -q -b "feature/$id" main
  put "$file" "// $id\n"
  git -C "$P" add -A
  git -C "$P" commit -q -m "work $id"
  git -C "$P" checkout -q main
  fok add-feature "$id" work "feature/$id" --acceptance-criteria "it works"
  fok complete-checklist-item "$id" legacy-acceptance-criteria legacy-1 --evidence tested
  fok sync-branch "$id"
done
status() {
  (cd "$P" && "$F" show-feature "$1" 2>&1) | sed -n 's/^ *Status: *//p' | head -n 1
}
# unchanged <main sha>: trunk is there, and a and b are open with their branches.
unchanged() {
  [ "$(git -C "$P" rev-parse main)" = "$1" ] || { why="trunk moved"; return 1; }
  local id
  for id in a b; do
    [ "$(status "$id")" != merged ] || { why="$id reads merged"; return 1; }
    git -C "$P" rev-parse -q --verify "feature/$id" >/dev/null || { why="feature/$id is gone"; return 1; }
  done
}
main0=$(git -C "$P" rev-parse main)

# conflict: c conflicts with b.
ib "$IB" "$P" create t0 b c
[ "$rc" != 0 ] || fail "conflict: create of a conflicting batch exited 0: $(cat "$T/out")"
grep -q "c: merge conflicts" "$T/out" && grep -q "beta/src/b.rs" "$T/out" ||
  fail "conflict: the output names neither c nor beta/src/b.rs: $(cat "$T/out")"
! git -C "$P" rev-parse -q --verify integration/t0 >/dev/null || fail "conflict: integration/t0 was left"
[ ! -e "$T/wts/integration-t0" ] || fail "conflict: the worktree was left"
[ "$(git -C "$P" worktree list | wc -l)" = 1 ] || fail "conflict: a worktree was added: $(git -C "$P" worktree list)"

ib "$IB" "$P" create t1 a b
[ "$rc" = 0 ] || fail "create: exit $rc: $(cat "$T/out")"
B="$T/wts/integration-t1"
tip=$(git -C "$P" rev-parse integration/t1)
tree=$(git -C "$P" rev-parse "integration/t1^{tree}")
[ "$(git -C "$B" rev-parse HEAD)" = "$tip" ] || fail "create: the worktree is not at the batch tip"
ev() {
  echo "gate-packages $1 sha=$2 tree=$3 packages=$4 time=2026-12-13T00:00:00Z" >"$T/ev-$5.txt"
  echo "$T/ev-$5.txt"
}

# stale_case <script>: stale evidence is refused with forgectl's reason and nothing lands.
stale_case() {
  ib "$1" "$B" land --evidence "$(ev pass "$main0" "$tree" alpha,beta stale)"
  [ "$rc" = 2 ] || { why="stale: exit $rc: $(cat "$T/out")"; return 1; }
  grep -q "sha mismatch" "$T/out" || { why="stale: no forgectl reason (sha mismatch): $(cat "$T/out")"; return 1; }
  unchanged "$main0" || { why="stale: $why"; return 1; }
}
# defeat first: without batch-record, the stale case does not get forgectl's reason (merge-feature refuses instead).
sed '/fc batch-record "$name"/,/^  }$/d' "$IB" >"$T/defeat-record.sh"
cmp -s "$IB" "$T/defeat-record.sh" && fail "defeat: the batch-record sed changed nothing"
if stale_case "$T/defeat-record.sh"; then fail "defeat: the stale case passed with no batch-record"; fi
[[ "$why" == *"sha mismatch"* ]] || fail "defeat: the stale case failed elsewhere: $why"
[ "$(git -C "$B" symbolic-ref --short -q HEAD)" = integration/t1 ] || fail "defeat: the worktree was left off integration/t1"

stale_case "$IB" || fail "$why"
ib "$IB" "$B" land --evidence "$(ev fail "$tip" "$tree" alpha,beta fail)"
[ "$rc" = 2 ] && grep -q "reads fail" "$T/out" || fail "fail line: exit $rc, no forgectl reason: $(cat "$T/out")"
unchanged "$main0" || fail "fail line: $why"
ib "$IB" "$B" land --evidence "$(ev pass "$tip" "$tree" alpha narrow)"
[ "$rc" = 2 ] && grep -q "package selection mismatch" "$T/out" && grep -q beta "$T/out" ||
  fail "missing package: exit $rc, no forgectl reason naming beta: $(cat "$T/out")"
unchanged "$main0" || fail "missing package: $why"
echo "gate-packages refused sha=$tip tree=$tree packages=alpha not_run=x,y reason=floor time=t" >"$T/ev-refused.txt"
ib "$IB" "$B" land --evidence "$T/ev-refused.txt"
[ "$rc" = 2 ] && grep -q "not run: x, y" "$T/out" || fail "refused line: exit $rc, x and y not named: $(cat "$T/out")"
unchanged "$main0" || fail "refused line: $why"

# lane: the built forgectl takes a gate-lane line, and refuses a docs lane it cannot check.
ib "$IB" "$P" accepts-lane
[ "$rc" = 0 ] || fail "lane: accepts-lane exit $rc: $(cat "$T/out")"
echo "gate-lane pass lane=docs sha=$tip tree=$tree time=t" >"$T/ev-lane.txt"
ib "$IB" "$B" land --evidence "$T/ev-lane.txt"
[ "$rc" = 2 ] && grep -q "batch-lane-no-scope" "$T/out" || fail "lane: exit $rc, no batch-lane-no-scope: $(cat "$T/out")"
unchanged "$main0" || fail "lane: $why"

# open criterion: b has one, so nothing lands and b is named.
fok reopen-checklist-item b legacy-acceptance-criteria legacy-1
ib "$IB" "$B" land --evidence "$(ev pass "$tip" "$tree" alpha,beta pass)"
[ "$rc" = 2 ] && grep -q "b: NOT ready — open-criteria" "$T/out" || fail "open criterion: exit $rc, b not named: $(cat "$T/out")"
grep -q "a: NOT ready" "$T/out" && fail "open criterion: a was named too: $(cat "$T/out")"
unchanged "$main0" || fail "open criterion: $why"
fok complete-checklist-item b legacy-acceptance-criteria legacy-1 --evidence tested

# land.
ib "$IB" "$B" land --evidence "$(ev pass "$tip" "$tree" alpha,beta pass)"
[ "$rc" = 0 ] || fail "land: exit $rc: $(cat "$T/out")"
forbidden_check
no_adopt || fail "land: the output names adopt-merged: $(cat "$T/out")"
[ "$(git -C "$P" rev-parse main)" = "$tip" ] || fail "land: trunk is not at the batch tip $tip"
grep -qx "landed: main is at $tip" "$T/out" || fail "land: no landed line: $(cat "$T/out")"
for id in a b; do
  [ "$(status "$id")" = merged ] || fail "land: $id reads $(status "$id"), not merged"
  ! git -C "$P" rev-parse -q --verify "feature/$id" >/dev/null || fail "land: feature/$id is still there"
done
! git -C "$P" rev-parse -q --verify integration/t1 >/dev/null || fail "land: integration/t1 is still there"
[ ! -e "$B" ] || fail "land: the batch worktree is still there: $(cat "$T/out")"
(cd "$P" && "$F" export) >"$T/export.json" 2>"$T/export.err" || fail "export: $(cat "$T/export.err")"
grep -qi 'force.close\|force_close\|forceclose' "$T/export.json" && fail "export: a feature carries a force-close outcome"
forbidden_check
echo "integration-batch-selftest: ok (real: conflict, stale sha, fail line, missing package, refused line, lane, open criterion, land; defeat: no batch-record)"
