#!/usr/bin/env bash
# scripts/integration-batch-legacy.sh — the batch flow for a forgectl with no batch commands (0.23.0 and older).
# scripts/integration-batch.sh is the batch script: it composes, records and lands through forgectl's batch commands.
# This copy keeps the old flow working until a ctl release with `batch-compose` is on PATH on every host, then it is
# removed (integration-batch-script-uses-forgectl-batch). The `adopt-merged` it names exists only in those old builds:
# ctl removed it after 0.24.0 (forgectl-adopt-merged-removed). docs/engineering-strategy.md section 4, "Batch gate runs,
# recorded 12 December 2026", names when to use it.
#
#   bash scripts/integration-batch-legacy.sh create <name> <feature>[=<branch>]...   from any checkout of the repo
#   bash scripts/integration-batch-legacy.sh packages                                from the batch worktree
#   bash scripts/integration-batch-legacy.sh land --evidence FILE [--lock FILE]      from the batch worktree
#
# create   makes branch integration/<name> from trunk in the worktree <root>/integration-<name>, where <root> is
#          ~/tmp/superfield-worktrees/<repo> (INTEGRATION_WORKTREE_ROOT overrides it). It merges each feature's
#          branch (feature/<id> unless given) with --no-ff, and records `<id> <merge sha>` in the batch map,
#          integration-map in the worktree's own git dir. Run it again on an existing batch to add features. A
#          conflict aborts that merge and stops. It then lists the feature build dirs the batch makes removable.
#          It makes the batch build dir <build root>/integration-<name> and registers it for every feature in the
#          map with `forgectl build-output register --batch integration-<name> --feature <id>...`, so the last
#          member's `forgectl adopt-merged` (0.23.0 and older; removed after 0.24.0) frees it. A forgectl whose register has no --batch registers nothing:
#          create then says to remove the dir by hand. INTEGRATION_FORGECTL names the forgectl (default forgectl),
#          INTEGRATION_BUILD_ROOT the build root (default ~/tmp/monorepo-ci-user).
# packages prints the packages the batch's gate job tests: ci/select-packages.sh on the batch head against trunk.
#          Selection works per changed file, so this is the union of the features' own selections.
# land     checks that the last line of the evidence file is a `gate-packages pass` line whose sha is the batch
#          HEAD and whose packages hold every package `packages` prints. A `gate-packages refused` line is refused
#          with the names of its not_run packages: free the cause and run the whole job again. It then fast-forwards trunk in the
#          principal checkout to that sha under `flock -o -w 900 <lock>`. The lock defaults to
#          <git common dir>/superfield-merge.lock (INTEGRATION_MERGE_LOCK or --lock overrides it). It prints the push,
#          the `forgectl adopt-merged <id> --commit <sha>` line of each feature (removed after 0.24.0), and the cleanup.
#          It runs none of them.
# CI_TRUNK names trunk (default main). Exit codes: 0 done, 1 failed, 2 usage or refused.
# Its self-test is tests/integration-batch-legacy-selftest.sh.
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
  register_batch_dir "integration-$name" "$map"
}

# register_batch_dir <batch> <map>: own <build root>/<batch> for every feature in the map, so the last member's
# adopt-merged (removed after 0.24.0) frees it (forgectl-build-output-owns-batch-dirs). A forgectl without --batch registers nothing.
register_batch_dir() {
  local batch=$1 map=$2 dir=$build_root/$1 id sha help args=()
  help=$("$fctl" build-output register --help 2>/dev/null || true)
  if [[ "$help" != *--batch* ]]; then
    echo "the forgectl on PATH cannot register a batch, so remove $dir by hand when its job ends."
    return 0
  fi
  while read -r id sha; do args+=(--feature "$id"); done <"$map"
  mkdir -p "$dir"
  if "$fctl" build-output register --batch "$batch" "${args[@]}" "$dir" --owner "ci-user:${USER:-$(id -un)}"; then
    echo "registered $dir for batch $batch: the last member's forgectl adopt-merged frees it" # removed after ctl 0.24.0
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
  case "$line" in
    "gate-packages pass "*) ;;
    "gate-packages refused "*)
      die "the last evidence line is refused: these packages did not run: $(sed -n 's/.* not_run=\([^ ]*\) .*/\1/p' <<<"$line" | tr , ' ').
Free the cause and run the whole gate job again: ${line}" ;;
    *) die "the last evidence line is not a pass: ${line:-none}" ;;
  esac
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
    echo "  forgectl adopt-merged $id --commit $sha" # ctl 0.23.0 only: removed after 0.24.0
  done <"$map"
  echo "  git worktree remove $root"
  local dir
  dir=$build_root/$(basename "$root")
  # The ledger stores the canonical path.
  dir=$(readlink -f "$dir" 2>/dev/null || echo "$dir")
  if "$fctl" build-output list 2>/dev/null | awk -F'\t' -v d="$dir" '$2==d{f=1} END{exit !f}'; then
    echo "  (the last adopt-merged frees $dir: it is registered for the batch)" # removed after ctl 0.24.0
  else
    echo "  rm -rf $dir"
  fi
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
