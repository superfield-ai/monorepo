#!/usr/bin/env bash
# scripts/integration-batch.sh — batch gate runs: several finished features share one gate job.
# docs/engineering-strategy.md section 4, "Batch gate runs, recorded 12 December 2026", is the procedure.
# It composes, records and lands through forgectl's batch commands (integration-batch-script-uses-forgectl-batch).
# Every refusal is forgectl's: the script prints forgectl's message and maps its exit code.
#
#   bash scripts/integration-batch.sh create <name> <feature>...                from any checkout of the repo
#   bash scripts/integration-batch.sh packages                                  from the batch worktree
#   bash scripts/integration-batch.sh accepts-lane                              from any checkout of the repo
#   bash scripts/integration-batch.sh land --evidence FILE [--lock FILE]        from the batch worktree
#
# It needs a forgectl with `batch-compose` (the ctl build that holds forgectl-merge-feature-lands-batch-local; 0.23.0
# and older lack it). A forgectl without it is refused by name before anything is written. Until every host has that
# build on PATH, scripts/integration-batch-legacy.sh keeps the old flow.
#
# create   runs `forgectl batch-compose <name> --feature <id>...` with the ids in the order given. forgectl merges each
#          feature's plan branch onto trunk and points integration/<name> at the tip; it refuses a conflict, naming
#          the feature and the paths, and writes nothing then. create then adds the worktree <root>/integration-<name>
#          on that branch, where <root> is ~/tmp/superfield-worktrees/<repo> (INTEGRATION_WORKTREE_ROOT overrides
#          it). Run again on an existing batch with the full member list, it composes again, moves the worktree to
#          the new tip, and says the earlier evidence is cleared. It lists the feature build dirs the batch makes
#          removable. It makes the batch build dir <build root>/integration-<name> and registers it for every member
#          with `forgectl build-output register --batch integration-<name> --feature <id>...`, so the landing frees
#          it. INTEGRATION_BUILD_ROOT names the build root (default ~/tmp/monorepo-ci-user).
# packages prints the packages the batch's gate job tests: ci/select-packages.sh on the batch head against trunk.
#          Selection works per changed file, so this is the union of the features' own selections.
# accepts-lane
#          exits 0 when forgectl takes a `gate-lane` line as landing evidence: its `batch-record --help` names it
#          (forgectl-landing-accepts-lane-proof). Exits 2 with a named message when it does not.
# land     runs `forgectl batch-record <name> --evidence FILE`, which binds the last `gate-packages` or `gate-lane`
#          line to the tip (it refuses a stale sha or tree, a fail, a refused line naming its not_run packages, a
#          missing package, and a docs lane on a change that needs code). A last line that is a `gate-lane` line is
#          refused here, before forgectl is asked, when accepts-lane would exit 2. Then, under
#          `flock -o -w 900 <lock>`, it runs `forgectl merge-feature --batch <name> --no-push`,
#          which lands every member whole by compare-and-swap on trunk, or nothing. When INTEGRATION_FORGECTL_GUARD
#          names the guarded wrapper (~/.agents/scripts/_shared/forgectl-guarded.sh) the landing runs through it.
#          The lock defaults to <git common dir>/superfield-merge.lock (INTEGRATION_MERGE_LOCK or --lock overrides
#          it). On success it removes the batch worktree, untracked build output and all, unless a tracked file changed, and
#          prints the push. It runs no push.
# Every forgectl call runs in the principal checkout. INTEGRATION_FORGECTL names the forgectl (default forgectl).
# CI_TRUNK names trunk (default main). Exit codes: 0 done, 1 failed (after trunk moved, or forgectl failed), 2 usage
# or refused. Its self-test is tests/integration-batch-selftest.sh.
set -euo pipefail

die() {
  echo "integration-batch: $1" >&2
  exit "${2:-2}"
}
trunk=${CI_TRUNK:-main}
common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || die "not in a git repository"
repo=$(basename "$(dirname "$common")")
wt_root=${INTEGRATION_WORKTREE_ROOT:-$HOME/tmp/superfield-worktrees/$repo}
build_root=${INTEGRATION_BUILD_ROOT:-$HOME/tmp/monorepo-ci-user}
fctl=${INTEGRATION_FORGECTL:-forgectl}
principal=$(git worktree list --porcelain | sed -n '1s/^worktree //p')

# fc <args...>: one forgectl call in the principal checkout.
fc() { (cd "$principal" && "$fctl" "$@"); }

# code_of <forgectl exit>: the script's exit for a forgectl failure. 6 (refused), 3 (flowd refused) and 2 (usage)
# changed nothing; anything else is a failure.
code_of() {
  case "$1" in 2 | 3 | 6) echo 2 ;; *) echo 1 ;; esac
}

# A forgectl without the batch commands is refused before anything is written.
need_batch() {
  local help
  help=$(fc --help 2>/dev/null || true)
  [[ "$help" == *batch-compose* ]] ||
    die "the forgectl on PATH has no batch-compose: upgrade ctl (until then, scripts/integration-batch-legacy.sh is the fallback)"
}

# A forgectl that takes no `gate-lane` line is refused by name (forgectl-landing-accepts-lane-proof).
need_lane() {
  local help
  help=$(fc batch-record --help 2>/dev/null || true)
  [[ "$help" == *gate-lane* ]] || die "this forgectl accepts no gate-lane line: land with a gate-packages line"
}

# The batch worktree the caller stands in: its root, branch and name.
in_batch() {
  root=$(git rev-parse --show-toplevel)
  branch=$(git -C "$root" symbolic-ref --short -q HEAD || true)
  case "$branch" in integration/*) ;; *) die "run this from a batch worktree (branch integration/<name>), not ${branch:-a detached HEAD}" ;; esac
  name=${branch#integration/}
}

# The worktree that has branch $1 checked out, or nothing.
worktree_of() {
  git worktree list --porcelain | awk -v b="refs/heads/$1" '/^worktree /{w=substr($0,10)} $0=="branch "b{print w}'
}

# members <name>: the batch's member ids and branches, `<id> <branch>` per line, from `forgectl show-batch --json`.
members() {
  local json
  json=$(fc show-batch "$1" --json) || return 1
  python3 -c '
import json, sys
text = sys.stdin.read()
for m in json.loads(text[text.index("{"):])["members"]:
    print(m["id"], m["branch"])
' <<<"$json"
}

cmd_create() {
  [ $# -ge 2 ] || die "usage: create <name> <feature>..."
  local name=$1 wt id again=0 rc=0
  shift
  for id in "$@"; do
    [[ "$id" != *=* ]] || die "$id: the <feature>=<branch> form is gone: the branch is the one the plan records"
  done
  need_batch
  wt="$wt_root/integration-$name"
  if [ -e "$wt" ]; then
    [ "$(git -C "$wt" symbolic-ref --short -q HEAD 2>/dev/null)" = "integration/$name" ] ||
      die "$wt is not on integration/$name"
    [ -z "$(git -C "$wt" status --porcelain --untracked-files=no)" ] || die "the batch worktree $wt has uncommitted changes"
    again=1
  fi
  local args=()
  for id in "$@"; do args+=(--feature "$id"); done
  fc batch-compose "$name" "${args[@]}" || {
    rc=$?
    die "forgectl batch-compose refused batch $name (exit $rc): its message is above" "$(code_of "$rc")"
  }
  if [ "$again" = 1 ]; then
    # forgectl moved the branch under the worktree: bring the files to the new tip.
    git -C "$wt" reset -q --hard "integration/$name" || die "could not move $wt to the new tip" 1
    echo "recomposed batch $name: the earlier evidence is cleared, so run the gate job again on the new tip"
  else
    mkdir -p "$wt_root"
    git worktree add -q "$wt" "integration/$name" || die "git worktree add failed" 1
  fi
  echo "batch integration/$name at $(git -C "$wt" rev-parse HEAD), worktree $wt"
  local list br fw
  list=$(members "$name") || die "forgectl show-batch $name failed" 1
  # Fact 3 of the procedure: a feature in a batch no longer needs its own build dirs.
  while read -r id br; do
    fw=$(worktree_of "$br")
    [ -n "$fw" ] || continue
    [ -d "$fw/target" ] && echo "removable now: $fw/target"
    [ -d "$build_root/$(basename "$fw")" ] && echo "removable now: $build_root/$(basename "$fw")"
  done <<<"$list"
  register_batch_dir "integration-$name" "$list"
}

# register_batch_dir <batch> <members>: own <build root>/<batch> for every member, so the landing frees it
# (forgectl-build-output-owns-batch-dirs).
register_batch_dir() {
  local batch=$1 list=$2 dir=$build_root/$1 id br args=()
  while read -r id br; do args+=(--feature "$id"); done <<<"$list"
  mkdir -p "$dir"
  if fc build-output register --batch "$batch" "${args[@]}" "$dir" --owner "ci-user:${USER:-$(id -un)}"; then
    echo "registered $dir for batch $batch: the landing frees it"
  else
    echo "integration-batch: forgectl build-output register refused $dir, so remove it by hand when its job ends" >&2
  fi
}

cmd_packages() {
  [ $# -eq 0 ] || die "usage: packages"
  in_batch
  (cd "$root" && SYMBOL_SELECTION=0 CI_TRUNK="$trunk" bash ci/select-packages.sh 2>/dev/null) ||
    die "ci/select-packages.sh failed: run it by hand in $root to see why" 1
}

cmd_accepts_lane() {
  [ $# -eq 0 ] || die "usage: accepts-lane"
  need_lane
}

cmd_land() {
  local evidence="" lock=${INTEGRATION_MERGE_LOCK:-$common/superfield-merge.lock} rc=0
  while [ $# -gt 0 ]; do
    case "$1" in
      --evidence) [ $# -ge 2 ] || die "--evidence needs a file"; evidence=$2; shift 2 ;;
      --lock) [ $# -ge 2 ] || die "--lock needs a file"; lock=$2; shift 2 ;;
      *) die "usage: land --evidence FILE [--lock FILE]" ;;
    esac
  done
  [ -n "$evidence" ] || die "usage: land --evidence FILE [--lock FILE]"
  [ -s "$evidence" ] || die "no evidence at $evidence"
  evidence=$(readlink -f "$evidence")
  in_batch
  need_batch
  [ -z "$(git -C "$root" status --porcelain --untracked-files=no)" ] || die "the batch worktree has uncommitted changes"
  # The last gate line is the one forgectl reads.
  local last
  last=$(grep -aE '^[[:space:]]*gate-(packages|lane)[[:space:]]' "$evidence" | tail -n 1 || true)
  [[ "$last" =~ ^[[:space:]]*gate-lane ]] && need_lane
  fc batch-record "$name" --evidence "$evidence" || {
    rc=$?
    die "forgectl batch-record refused the evidence for batch $name (exit $rc): its message is above" "$(code_of "$rc")"
  }
  # forgectl deletes integration/<name> once the batch lands, and git keeps a branch a worktree has checked out, so
  # the worktree lets go of the branch for the landing and takes it back on a refusal.
  git -C "$root" checkout -q --detach || die "could not detach $root from $branch" 1
  local land=("$fctl")
  [ -z "${INTEGRATION_FORGECTL_GUARD:-}" ] || land=(bash "$INTEGRATION_FORGECTL_GUARD")
  mkdir -p "$(dirname "$lock")"
  (cd "$principal" && flock -o -w 900 "$lock" "${land[@]}" merge-feature --batch "$name" --no-push) || rc=$?
  if [ "$rc" != 0 ]; then
    git -C "$root" checkout -q "$branch" 2>/dev/null || echo "integration-batch: $root stays detached: run git checkout $branch there" >&2
    die "forgectl merge-feature --batch $name refused or failed (exit $rc): its message is above" "$(code_of "$rc")"
  fi
  local head
  head=$(git -C "$principal" rev-parse "$trunk")
  # Its tracked files are the landed commit, so what is left is untracked build output (node_modules, caches).
  if [ -z "$(git -C "$root" status --porcelain --untracked-files=no)" ]; then
    git -C "$principal" worktree remove --force "$root" || echo "integration-batch: remove the batch worktree by hand: git worktree remove $root" >&2
  else
    echo "integration-batch: $root has changes to tracked files, so it is kept: look, then git worktree remove $root" >&2
  fi
  echo "landed: $trunk is at $head"
  echo "next, from $principal:"
  echo "  git push origin $trunk"
}

cmd=${1:-}
[ -n "$cmd" ] || die "usage: create | packages | accepts-lane | land (see the header of $0)"
shift
case "$cmd" in
  create) cmd_create "$@" ;;
  packages) cmd_packages "$@" ;;
  accepts-lane) cmd_accepts_lane "$@" ;;
  land) cmd_land "$@" ;;
  *) die "unknown subcommand $cmd" ;;
esac
