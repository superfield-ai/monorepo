#!/usr/bin/env bash
# Guard: this repository must never write to the blueprint submodule.
#
# Offline checks always run. They need no network and tolerate a submodule that
# is not checked out. Pass --online to also confirm the pinned revision exists on
# upstream main.
set -euo pipefail

cd "$(dirname "$0")/.."
fail=0
err() { echo "FAIL  $*" >&2; fail=1; }

mode=$(git ls-tree HEAD blueprint | awk '{print $1}')
[ "$mode" = "160000" ] || err "blueprint must be a submodule pointer, found mode '${mode:-none}'"

[ "$(git config -f .gitmodules submodule.blueprint.branch || true)" = "main" ] \
  || err ".gitmodules must set submodule.blueprint.branch = main"

if [ -e blueprint/.git ]; then
  [ -z "$(git -C blueprint status --porcelain)" ] \
    || err "blueprint has local changes; edit it in its own repository"
  push_url=$(git -C blueprint remote get-url --push origin)
  case "$push_url" in
    no-push://*) ;;
    *) err "blueprint push URL is '$push_url'; run scripts/sync-blueprint.sh to disable pushing" ;;
  esac
  pinned=$(git ls-tree HEAD blueprint | awk '{print $3}')
  head=$(git -C blueprint rev-parse HEAD)
  [ "$pinned" = "$head" ] \
    || err "blueprint HEAD ($head) differs from the pinned revision ($pinned); run scripts/sync-blueprint.sh"
fi

if [ "${1:-}" = "--online" ]; then
  url=$(git config -f .gitmodules submodule.blueprint.url)
  pinned=$(git ls-tree HEAD blueprint | awk '{print $3}')
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  git init -q "$tmp"
  if git -C "$tmp" fetch -q --depth=1000 "$url" main 2>/dev/null; then
    git -C "$tmp" cat-file -e "$pinned^{commit}" 2>/dev/null \
      || err "pinned blueprint revision $pinned is not on upstream main"
  else
    err "could not fetch $url to verify the pinned revision"
  fi
fi

if [ "$fail" -ne 0 ]; then exit 1; fi
echo "PASS  blueprint is a read-only submodule pinned to an upstream main revision."
