#!/usr/bin/env bash
#
# Wire the forgectl plugin's opencode surfaces into ~/.config/opencode:
#
#   - commands/forgectl-<name>.md       symlinks to plugins/common/commands/<name>.md
#   - plugins/forgectl-trunk-check.ts   copy (not symlink) of the session.idle
#                                       hook plugin, with the repo root baked in
#
# opencode reads files from disk with no version-keyed cache, so symlinks to
# the repo are live. The hook plugin is copied because it embeds the repo
# root: a symlink would keep resolving the repo tree's neighbors, which is the
# relocation the baked-in path exists to survive.
#
# opencode carries no loop-driving agent definition — that surface
# (`forgectl-demo-loop.md`, the opencode entry point for the retired
# `plugin-loop-stopgap`) was deleted by `stopgap-retirement`; unattended,
# continuous work runs through `workctl run` now, not a vendor-side agent.
#
# Refuses (exit 2) to clobber anything it did not create, mirroring
# install-vendor-adapter.sh: an existing symlink pointing elsewhere, or a real
# file where a link should go, is left untouched.

set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
config="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"

link_path() {
  local source="$1"
  local target="$2"
  mkdir -p "$(dirname "$target")"

  if [[ -L "$target" ]]; then
    if [[ "$(readlink -f "$target")" == "$(readlink -f "$source")" ]]; then
      printf 'already linked: %s\n' "$target"
      return
    fi
    printf 'refusing to replace existing symlink: %s -> %s\n' "$target" "$(readlink "$target")" >&2
    exit 2
  fi
  if [[ -e "$target" ]]; then
    printf 'refusing to replace existing path: %s\n' "$target" >&2
    exit 2
  fi
  ln -s "$source" "$target"
  printf 'linked: %s -> %s\n' "$target" "$source"
}

for command in "$repo_root"/plugins/common/commands/*.md; do
  name="$(basename "$command")"
  # demo-loop.md is a Claude/Codex-only surface — opencode carries no
  # loop-driving command of its own; see the note above.
  [[ "$name" == "demo-loop.md" ]] && continue
  link_path "$command" "$config/commands/forgectl-$name"
done

mkdir -p "$config/plugins"
target="$config/plugins/forgectl-trunk-check.ts"
if [[ -e "$target" ]] && [[ ! -L "$target" ]]; then
  printf 'refusing to replace existing path: %s\n' "$target" >&2
  exit 2
fi
sed "s#__REPO_ROOT__#${repo_root}#" \
  "$repo_root/plugins/opencode/forgectl-trunk-check.ts" > "$target"
printf 'installed: %s\n' "$target"