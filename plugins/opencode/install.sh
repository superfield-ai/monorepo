#!/usr/bin/env bash
#
# Wire the forgectl plugin's opencode surfaces into ~/.config/opencode:
#
#   - commands/forgectl-<name>.md       symlinks to plugins/forgectl/skills/<name>/SKILL.md
#   - plugins/forgectl-trunk-check.ts   copy (not symlink) of the session.idle
#                                       hook plugin, with the repo root baked in
#   - agent/forgectl-demo-loop.md       copy (not symlink) of the demo-loop
#                                       agent definition
#
# opencode reads files from disk with no version-keyed cache, so symlinks to
# the repo are live. The hook plugin is copied because it embeds the repo
# root: a symlink would keep resolving the repo tree's neighbors, which is the
# relocation the baked-in path exists to survive. The agent definition is
# copied too, for the same reason the hook is: the config dir's agents should
# be real files, not pointers into a repo tree that may move or vanish.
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
    if [[ "$(readlink "$target")" == *"/plugins/common/commands/"* ]]; then
      ln -sfn "$source" "$target"
      printf 'migrated link: %s -> %s\n' "$target" "$source"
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

for skill in "$repo_root"/plugins/forgectl/skills/*/SKILL.md; do
  name="$(basename "$(dirname "$skill")")"
  link_path "$skill" "$config/commands/forgectl-$name.md"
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

mkdir -p "$config/agent"
target="$config/agent/forgectl-demo-loop.md"
if [[ -e "$target" ]] && [[ ! -L "$target" ]]; then
  printf 'refusing to replace existing path: %s\n' "$target" >&2
  exit 2
fi
cp "$repo_root/plugins/opencode/forgectl-demo-loop.md" "$target"
printf 'installed: %s\n' "$target"
