#!/usr/bin/env bash
# Sync the read-only blueprint submodule to the tip of its upstream main.
#
# Blueprint is edited only in its own repository, through its own forgectl plan.
# This repository never writes to it. This script is the one allowed way to move
# the pinned revision: it fetches, checks out upstream main, disables pushing from
# the submodule, and stages the new pointer. Use --commit to also commit it.
set -euo pipefail

cd "$(dirname "$0")/.."

git submodule update --init --checkout -- blueprint
git -C blueprint fetch --quiet origin main

# Refuse to discard local edits. Blueprint changes belong upstream.
if [ -n "$(git -C blueprint status --porcelain)" ]; then
  echo "FAIL  blueprint has local changes. Make them in the blueprint repository instead." >&2
  exit 1
fi

git -C blueprint checkout --quiet --detach origin/main
git -C blueprint remote set-url --push origin "no-push://blueprint-is-read-only-here"

new=$(git -C blueprint rev-parse HEAD)
old=$(git ls-tree HEAD blueprint | awk '{print $3}')
git add blueprint

if [ "$new" = "$old" ]; then
  echo "blueprint already at upstream main ($new)"
  exit 0
fi
echo "blueprint: $old -> $new"
if [ "${1:-}" = "--commit" ]; then
  git commit -q -m "Sync blueprint to upstream main

Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>" -- blueprint
  echo "committed"
fi
