#!/usr/bin/env bash
#
# Wire the forgectl plugin's opencode surfaces into ~/.config/opencode:
#
#   - commands/forgectl-<name>.md       copies thin OpenCode naming adapters,
#                                       resolving their canonical skill paths
#   - plugins/forgectl-trunk-check.ts   copy (not symlink) of the session.idle
#                                       hook plugin, with the repo root baked in
#   - agent/forgectl-demo-loop.md       copy (not symlink) of the demo-loop
#                                       agent definition
#
# OpenCode reads these files from disk with no version-keyed cache. The command
# adapters and hook are copied because they embed absolute paths into this
# source checkout; the agent definition is copied so global config does not
# depend on a symlink into a repo tree that may move or vanish.
#
# Refuses (exit 2) to clobber anything it did not create, mirroring
# install-vendor-adapter.sh: an existing symlink pointing elsewhere, or a real
# file where a link should go, is left untouched.

set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
config="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"

install_command() {
  local source="$1"
  local target="$2"
  mkdir -p "$(dirname "$target")"

  if [[ -L "$target" ]]; then
    if [[ "$(readlink -f "$target")" == "$(readlink -f "$source")" ]] ||
       [[ "$(readlink "$target")" == *"/plugins/common/commands/"* ]] ||
       [[ "$(readlink "$target")" == *"/plugins/forgectl/skills/"* ]]; then
      rm "$target"
    else
      printf 'refusing to replace existing symlink: %s -> %s\n' "$target" "$(readlink "$target")" >&2
      exit 2
    fi
  elif [[ -e "$target" ]] && ! grep -q 'forgectl-opencode-command-adapter' "$target"; then
    printf 'refusing to replace existing path: %s\n' "$target" >&2
    exit 2
  fi

  local staged="${target}.forgectl-new"
  sed "s#@plugins/forgectl/#@${repo_root}/plugins/forgectl/#" "$source" > "$staged"
  mv "$staged" "$target"
  printf 'installed: %s\n' "$target"
}

for adapter in "$repo_root"/.opencode/commands/forgectl-*.md; do
  name="$(basename "$adapter")"
  install_command "$adapter" "$config/commands/$name"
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
