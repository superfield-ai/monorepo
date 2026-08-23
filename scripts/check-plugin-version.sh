#!/usr/bin/env bash
#
# Fail when a change to the plugin's contents forgot to bump the version in
# plugin.json. Claude Code serves an installed plugin out of a version-keyed
# cache directory, so an edit that reuses the current version is invisible to
# every session that already installed it — the source is right, the running
# plugin is whatever was cached under that version number. That has already
# cost this repo two undiagnosed bugs, so it is checked rather than remembered.
#
# Usage: check-plugin-version.sh <base-rev> [head-rev]
#
# The two revisions are compared as trees rather than commit by commit: a push
# usually delivers a feature's commits together with the merge commit that
# landed them, and only the range as a whole has to be self-consistent. A
# commit that edits the plugin and a later commit in the same push that bumps
# the version is a correct pair, not a violation.

set -euo pipefail

# Paths below are repo-relative, so anchor to the repo root rather than
# depending on where the caller happened to be standing.
cd "$(git rev-parse --show-toplevel)"

base="${1:-}"
head="${2:-HEAD}"

plugin_dir='claude-plugin/'
version_file='claude-plugin/forgectl/.claude-plugin/plugin.json'

# Read plugin.json's version as committed at a revision. A missing file yields
# the empty string, which is what we want: adding or deleting the plugin counts
# as the version having changed, and there is nothing to enforce against.
# Matched with bash's own regex rather than piped through sed and head: under
# `pipefail`, a downstream tool closing the pipe early would abort the whole
# check with a SIGPIPE status, which is a confusing way for a linter to die.
version_at() {
  local content
  content=$(git show "$1:$version_file" 2>/dev/null) || true
  if [[ "$content" =~ \"version\"[[:space:]]*:[[:space:]]*\"([^\"]*)\" ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
  fi
}

# No base to diff against is a normal condition, not a failure: a branch's
# first push reports an all-zero "before", and a shallow clone may simply not
# have the commit. Skipping loudly beats failing a push for the wrong reason.
if [ -z "$base" ] || [ "$base" = "0000000000000000000000000000000000000000" ]; then
  echo "plugin-version: no base revision to compare against, skipping."
  exit 0
fi
if ! git cat-file -e "$base^{commit}" 2>/dev/null; then
  echo "plugin-version: base revision $base is not in this clone, skipping."
  echo "plugin-version: the checkout needs enough history to reach it (fetch-depth: 0)."
  exit 0
fi

changed=$(git diff --name-only "$base" "$head" -- "$plugin_dir")
if [ -z "$changed" ]; then
  echo "plugin-version: no changes under $plugin_dir, nothing to check."
  exit 0
fi

base_version=$(version_at "$base")
head_version=$(version_at "$head")

# Compared for inequality rather than ordering. What this guards against is
# forgetting the bump entirely; deciding whether 0.8.0 properly follows 0.7.1
# would need a semver comparator in shell, for a mistake nobody has made.
if [ "$base_version" = "$head_version" ]; then
  echo "plugin-version: FAIL — $plugin_dir changed but the plugin version is still $head_version."
  echo
  echo "Changed files:"
  echo "  ${changed//$'\n'/$'\n'  }"
  echo
  echo "Claude Code caches an installed plugin under"
  echo "  ~/.claude/plugins/cache/<marketplace>/<plugin>/<version>/"
  echo "so a change that keeps the same version never reaches a session that"
  echo "already installed it. Bump \"version\" in"
  echo "  $version_file"
  echo "in the same change. See that plugin's README, 'Version-keyed cache'."
  exit 1
fi

echo "plugin-version: OK — $plugin_dir changed and the version moved $base_version -> $head_version."
