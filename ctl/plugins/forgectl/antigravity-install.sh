#!/usr/bin/env bash
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
target="${1:-$repo_root/.agents/plugins/forgectl}"

mkdir -p "$(dirname "$target")"
if [[ -e "$target" && ! -L "$target" ]]; then
  printf 'refusing to replace existing path: %s\n' "$target" >&2
  exit 2
fi
ln -sfn "$repo_root/plugins/forgectl" "$target"
printf 'installed: %s -> %s\n' "$target" "$repo_root/plugins/forgectl"
