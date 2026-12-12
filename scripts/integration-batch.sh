#!/usr/bin/env bash
# scripts/integration-batch.sh — batch gate runs: several finished features share one gate job.
# docs/engineering-strategy.md section 4, "Batch gate runs, recorded 12 December 2026", is the procedure.
#
#   bash scripts/integration-batch.sh create <name> <feature>[=<branch>]...   from any checkout of the repo
#   bash scripts/integration-batch.sh packages                                from the batch worktree
#   bash scripts/integration-batch.sh land --evidence FILE [--lock FILE]      from the batch worktree
#
# create   makes branch integration/<name> from trunk in the worktree <root>/integration-<name>, where <root> is
#          ~/tmp/superfield-worktrees/<repo> (INTEGRATION_WORKTREE_ROOT overrides it). It merges each feature's
#          branch (feature/<id> unless given) with --no-ff, and records `<id> <merge sha>` in the batch map,
#          integration-map in the worktree's own git dir. Run it again on an existing batch to add features. A
#          conflict aborts that merge and stops. It then lists the feature build dirs the batch makes removable.
# packages prints the packages the batch's gate job tests: ci/select-packages.sh on the batch head against trunk.
#          Selection works per changed file, so this is the union of the features' own selections.
# land     checks that the last line of the evidence file is a `gate-packages pass` line whose sha is the batch
#          HEAD and whose packages hold every package `packages` prints. It then fast-forwards trunk in the
#          principal checkout to that sha under `flock -o -w 900 <lock>`. The lock defaults to
#          <git common dir>/superfield-merge.lock (INTEGRATION_MERGE_LOCK or --lock overrides it). It prints the push,
#          the `forgectl adopt-merged <id> --commit <sha>` line of each feature, and the cleanup. It runs none of them.
# CI_TRUNK names trunk (default main). Exit codes: 0 done, 1 failed, 2 usage or refused.
# Its self-test is tests/integration-batch-selftest.sh.
set -euo pipefail

die() {
  echo "integration-batch: $1" >&2
  exit "${2:-2}"
}
trunk=${CI_TRUNK:-main}
common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || die "not in a git repository"
repo=$(basename "$(dirname "$common")")
wt_root=${INTEGRATION_WORKTREE_ROOT:-$HOME/tmp/superfield-worktrees/$repo}
build_root=$HOME/tmp/monorepo-ci-user

# The batch worktree the caller stands in: its root, branch and map.
in_batch() {
  root=$(git rev-parse --show-toplevel)
  branch=$(git -C "$root" symbolic-ref --short -q HEAD || true)
  case "$branch" in integration/*) ;; *) die "run this from a batch worktree (branch integration/<name>), not ${branch:-a detached HEAD}" ;; esac
  map=$(git -C "$root" rev-parse --path-format=absolute --git-path integration-map)
  [ -s "$map" ] || die "the batch has no map at $map: make it with create"
}

# The worktree that has branch $1 checked out, or nothing.
worktree_of() {
  git worktree list --porcelain | awk -v b="refs/heads/$1" '/^worktree /{w=substr($0,10)} $0=="branch "b{print w}'
}

cmd_create() {
  [ $# -ge 2 ] || die "usage: create <name> <feature>[=<branch>]..."
  local name=$1 wt
  shift
  wt="$wt_root/integration-$name"
  if [ -d "$wt" ]; then
    [ "$(git -C "$wt" symbolic-ref --short -q HEAD)" = "integration/$name" ] || die "$wt is not on integration/$name"
  else
    git show-ref -q --verify "refs/heads/integration/$name" && die "branch integration/$name exists without $wt"
    mkdir -p "$wt_root"
    git worktree add -q "$wt" -b "integration/$name" "$trunk" || die "git worktree add failed"
  fi
  local map spec id br sha
  map=$(git -C "$wt" rev-parse --path-format=absolute --git-path integration-map)
  touch "$map"
  for spec in "$@"; do
    id=${spec%%=*}
    br=feature/$id
    [ "$spec" = "$id" ] || br=${spec#*=}
    if awk -v id="$id" '$1==id{f=1} END{exit !f}' "$map"; then
      echo "already in the batch: $id"
      continue
    fi
    if ! git -C "$wt" merge -q --no-ff --no-edit -m "merge: $id in batch $name ($id)" "$br"; then
      echo "integration-batch: $id ($br) conflicts with the batch:" >&2
      git -C "$wt" diff --name-only --diff-filter=U >&2 || true
      git -C "$wt" merge --abort || true
      die "drop $id or fix it on its branch, then run create again" 1
    fi
    sha=$(git -C "$wt" rev-parse HEAD)
    echo "$id $sha" >>"$map"
    echo "merged $id at $sha"
  done
  echo "batch integration/$name at $(git -C "$wt" rev-parse HEAD), worktree $wt, map $map"
  # Fact 3 of the procedure: a feature in a batch no longer needs its own build dirs.
  local fw
  while read -r id sha; do
    fw=$(worktree_of "feature/$id")
    [ -n "$fw" ] || continue
    [ -d "$fw/target" ] && echo "removable now: $fw/target"
    [ -d "$build_root/$(basename "$fw")" ] && echo "removable now: $build_root/$(basename "$fw")"
  done <"$map"
  echo "forgectl build-output register refuses a batch, so remove $build_root/integration-$name by hand when its job ends."
}

cmd_packages() {
  [ $# -eq 0 ] || die "usage: packages"
  in_batch
  (cd "$root" && SYMBOL_SELECTION=0 CI_TRUNK="$trunk" bash ci/select-packages.sh 2>/dev/null) ||
    die "ci/select-packages.sh failed: run it by hand in $root to see why" 1
}

cmd_land() {
  local evidence="" lock=${INTEGRATION_MERGE_LOCK:-$common/superfield-merge.lock}
  while [ $# -gt 0 ]; do
    case "$1" in
      --evidence) [ $# -ge 2 ] || die "--evidence needs a file"; evidence=$2; shift 2 ;;
      --lock) [ $# -ge 2 ] || die "--lock needs a file"; lock=$2; shift 2 ;;
      *) die "usage: land --evidence FILE [--lock FILE]" ;;
    esac
  done
  [ -n "$evidence" ] || die "usage: land --evidence FILE [--lock FILE]"
  [ -s "$evidence" ] || die "no evidence at $evidence"
  in_batch
  [ -z "$(git -C "$root" status --porcelain --untracked-files=no)" ] || die "the batch worktree has uncommitted changes"
  local head line ev_sha ev_pkgs pkgs p missing=()
  head=$(git -C "$root" rev-parse HEAD)
  line=$(grep '^gate-packages ' "$evidence" | tail -n 1 || true)
  case "$line" in "gate-packages pass "*) ;; *) die "the last evidence line is not a pass: ${line:-none}" ;; esac
  ev_sha=$(sed -n 's/.* sha=\([0-9a-f]*\) .*/\1/p' <<<"$line")
  [ "$ev_sha" = "$head" ] || die "the evidence names $ev_sha, but the batch HEAD is $head: run the gate job again on HEAD"
  ev_pkgs=",$(sed -n 's/.* packages=\([^ ]*\) .*/\1/p' <<<"$line"),"
  pkgs=$(cmd_packages) || die "cannot list the batch's packages" 1
  for p in $pkgs; do
    [[ "$ev_pkgs" == *",$p,"* ]] || missing+=("$p")
  done
  [ ${#missing[@]} -eq 0 ] || die "the evidence did not test: ${missing[*]}"
  local principal
  principal=$(git worktree list --porcelain | sed -n '1s/^worktree //p')
  [ "$(git -C "$principal" symbolic-ref --short -q HEAD)" = "$trunk" ] || die "the principal checkout $principal is not on $trunk"
  git -C "$principal" merge-base --is-ancestor "$trunk" "$head" ||
    die "$trunk moved past the batch: merge $trunk into the batch and run the gate job again"
  mkdir -p "$(dirname "$lock")"
  flock -o -w 900 "$lock" git -C "$principal" merge -q --ff-only "$head" || die "the fast-forward failed" 1
  [ "$(git -C "$principal" rev-parse HEAD)" = "$head" ] || die "$trunk is not at $head after the fast-forward" 1
  echo "landed: $trunk is at $head"
  echo "next, from $principal:"
  echo "  git push origin $trunk"
  local id sha
  while read -r id sha; do
    git -C "$principal" merge-base --is-ancestor "$sha" "$head" || die "map sha $sha of $id is not on $trunk" 1
    echo "  forgectl adopt-merged $id --commit $sha"
  done <"$map"
  echo "  git worktree remove $root"
  echo "  rm -rf $build_root/$(basename "$root")"
}

cmd=${1:-}
[ -n "$cmd" ] || die "usage: create | packages | land (see the header of $0)"
shift
case "$cmd" in
  create) cmd_create "$@" ;;
  packages) cmd_packages "$@" ;;
  land) cmd_land "$@" ;;
  *) die "unknown subcommand $cmd" ;;
esac
