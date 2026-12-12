#!/usr/bin/env bash
# scripts/warm-compile-store.sh — after each merge to main, build merged main's tests in the CI image and write them
# to the host compile store, so every new worktree restores main's crates instead of compiling them
# (hand-runs-hit-the-shared-compile-store; docs/engineering-strategy.md, "Standing setup for hand runs").
#
#   bash scripts/warm-compile-store.sh     # from the main checkout, after the merge commit is on main
#
# It keeps one detached worktree at main's commit, ~/tmp/superfield-worktrees/monorepo/main-store-warm, inside the
# cache-enabled worktree folder, and runs `scripts/ci-image-hand-run.sh warm-store` there. That mode refuses any tree
# that is not main's commit or that has changes, so branch code never writes the host store.
set -euo pipefail

common=$(git rev-parse --path-format=absolute --git-common-dir)
repo=$(basename "$(dirname "$common")")
wt=$HOME/tmp/superfield-worktrees/$repo/main-store-warm
main=$(git rev-parse --verify 'main^{commit}')

if [ ! -e "$wt/.git" ]; then
    git worktree add --detach "$wt" "$main" >&2
else
    git -C "$wt" checkout -q --detach "$main"
fi
if [ -n "$(git -C "$wt" status --porcelain --untracked-files=all)" ]; then
    echo "warm-compile-store: $wt has changes or untracked files; remove it with git worktree remove --force and run again" >&2
    exit 2
fi
echo "warm-compile-store: warming the host store from main at $(git rev-parse --short "$main")" >&2
cd "$wt"
exec bash scripts/ci-image-hand-run.sh warm-store
