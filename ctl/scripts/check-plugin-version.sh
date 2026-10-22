#!/usr/bin/env bash
#
# Fail when a plugin's committed content is not the content its version number
# was assigned to. Claude Code serves an installed plugin out of
# ~/.claude/plugins/cache/<marketplace>/<plugin>/<version>/, and the only thing
# it compares before deciding it is up to date is that version number. Content
# shipped under a version that a session already installed never reaches it.
# That has already cost this repo two undiagnosed bugs, so it is checked rather
# than remembered.
#
# Usage: check-plugin-version.sh [rev]     (default: HEAD)
#
# This checks the *state* of a revision, not a range of commits. A range check
# passes again as soon as the next push touches something else, so one ignored
# red build would leave unbumped content on the trunk forever — which is how
# the original bug survived 21 hours. The invariant here is permanent: for
# every plugin, no content consumed by a vendor may have changed since the
# commit that last set that vendor's version. It fails until somebody bumps.

set -euo pipefail

# The plugins live under the product that holds this script. ctl is at `ctl/`
# in the monorepo, so there they are `ctl/plugins/`. When the repository being
# checked is not the one holding this script (the tests run it on scratch
# repositories), its plugins are at its root.
product=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)

# Paths below are repo-relative, so anchor to the repo root rather than
# depending on where the caller happened to be standing.
cd "$(git rev-parse --show-toplevel)"
top=$(pwd -P)
prefix=""
case "$product/" in
  "$top/"?*) prefix="${product#"$top/"}/" ;;
esac

rev="${1:-HEAD}"

# Read a plugin.json's version as committed at a revision. A missing file
# yields the empty string. Matched with bash's own regex rather than piped
# through sed and head: under `pipefail`, a downstream tool closing the pipe
# early would abort the whole check with a SIGPIPE status, which is a
# confusing way for a linter to die.
version_at() {
  local content
  content=$(git show "$1:$2" 2>/dev/null) || true
  if [[ "$content" =~ \"version\"[[:space:]]*:[[:space:]]*\"([^\"]*)\" ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
  fi
}

# Render all manifest metadata except the cache key itself. A change to the
# version field is the setter and must be allowed; any other Codex manifest
# change after that setter is content shipped under a stale snapshot key.
manifest_metadata_at() {
  local content blob
  content=$(git show "$1:$2" 2>/dev/null) || {
    printf 'missing:%s:%s' "$1" "$2"
    return
  }
  blob=$(git rev-parse "$1:$2" 2>/dev/null) || blob="$1:$2"
  printf '%s' "$content" | python3 -c '
import json, sys
manifest = json.load(sys.stdin)
manifest.pop("version", None)
json.dump(manifest, sys.stdout, sort_keys=True, separators=(",", ":"))
' 2>/dev/null || printf 'invalid:%s' "$blob"
}

fail() {
  echo "plugin-version: FAIL — $1"
  echo
  shift
  local line
  for line in "$@"; do echo "$line"; done
  echo
  echo "Claude Code serves an installed plugin from"
  echo "  ~/.claude/plugins/cache/<marketplace>/<plugin>/<version>/"
  echo "and a version it has already installed is never re-copied. See"
  echo "'Version-keyed cache' in plugins/forgectl/README.md."
  exit 1
}

# Answering the question at all takes history, so refuse up front when there
# isn't any rather than reaching a confident-looking conclusion from one
# commit. A shallow clone's oldest commit has no reachable parent and is
# therefore indistinguishable from a root commit, which would make an unbumped
# edit look like the moment its version was set. Everywhere this check runs, a
# truncated history is a misconfigured checkout, never a normal condition — and
# a skip is indistinguishable from a pass in a build log.
if [ "$(git rev-parse --is-shallow-repository)" = "true" ]; then
  fail "this clone's history is truncated, so nothing can be verified." \
    "Checking that plugin content has not moved since its version was set" \
    "means reading back through that version's history, which a shallow" \
    "clone does not have. Fetch it in full — actions/checkout needs" \
    "fetch-depth: 0 — and run this again."
fi

# Every directory directly under plugins/ that carries a manifest is a plugin
# with its own independent version, so each is checked against its own version
# and its own subtree. The marketplace manifest declares `plugins` as an array,
# so a second plugin is a shape this repo's format already anticipates; keying
# the whole check off one hardcoded manifest would demand a bump to the wrong
# plugin the day one appears.
manifests=$(git ls-tree -r --full-name --name-only "$rev" -- "${prefix}plugins/" \
  | grep -E "^${prefix}plugins/[^/]+/\\.claude-plugin/plugin\\.json\$" || true)

if [ -z "$manifests" ]; then
  fail "no plugin manifest found under ${prefix}plugins/ at $rev." \
    "Either the plugin was removed, or its directory was renamed and this" \
    "check can no longer find it. A check that cannot find what it guards" \
    "must not report success."
fi

checked=0
while IFS= read -r manifest; do
  [ -n "$manifest" ] || continue
  plugin_dir="${manifest%/.claude-plugin/plugin.json}/"
  name="${manifest%/.claude-plugin/plugin.json}"
  name="${name##*/}"

  current=$(version_at "$rev" "$manifest")
  if [ -z "$current" ]; then
    fail "$manifest has no \"version\" field at $rev." \
      "The version is the cache key; without it nothing can be served."
  fi

  # Walk the manifest's own history newest-first and find the oldest commit in
  # the unbroken run still carrying today's version. That commit is where the
  # current version was set, and it is the moment the cache key was fixed. The
  # run can be longer than one commit because a manifest edit that leaves the
  # version alone — a reworded description — also shows up in this log.
  mapfile -t touched < <(git log --format=%H "$rev" -- "$manifest")
  versions=()
  setter=""
  for commit in "${touched[@]}"; do
    v=$(version_at "$commit" "$manifest")
    versions+=("$v")
    if [ "$v" = "$current" ] && [ -z "${setter_broken:-}" ]; then
      setter="$commit"
    else
      setter_broken=1
    fi
  done
  unset setter_broken

  if [ -z "$setter" ]; then
    fail "could not find the commit that set $name's version $current." \
      "This means the manifest's history is not reachable from $rev."
  fi

  # Fail closed when the history needed to answer the question is absent. A
  # shallow clone can end mid-run, which would make the oldest visible commit
  # look like the setter and quietly turn this check into a no-op. The tell is
  # that the supposed setter's parent already carried the same version, so
  # nothing was actually set there. Everywhere this check runs, missing history
  # is a misconfigured checkout — never a normal condition to skip over.
  if parent=$(git rev-parse -q --verify "$setter^" 2>/dev/null); then
    if [ "$(version_at "$parent" "$manifest")" = "$current" ]; then
      fail "cannot tell where $name's version $current was set — history is truncated." \
        "The commit that appears to set it, $setter, has a parent that already" \
        "carried $current, so the real setter is out of reach. Fetch full" \
        "history (actions/checkout needs fetch-depth: 0) and run this again."
    fi
  fi

  # Content that moved after the version was fixed is content no session will
  # ever see. This is the whole check.
  changed=$(git diff --name-only "$setter" "$rev" -- \
    "$plugin_dir" \
    ":(exclude)${plugin_dir}.codex-plugin/**")
  if [ -n "$changed" ]; then
    fail "$plugin_dir changed after its version was set to $current." \
      "Changed since $setter:" \
      "  ${changed//$'\n'/$'\n'  }" \
      "" \
      "Bump \"version\" in $manifest in the same change."
  fi

  # A version number that was published once already has a cache directory on
  # every machine that installed it, and superseded directories are kept, not
  # deleted — verified on this machine, where an orphaned 0.1.0 still holds a
  # script deleted from source. Re-using such a number ships new content to a
  # key whose directory already exists, so the refresh finds nothing to replace
  # and serves the old snapshot. Reached most easily by reverting a bump, which
  # is why inequality against the previous version is not enough.
  for ((i = 0; i < ${#versions[@]}; i++)); do
    if [ "${touched[$i]}" = "$setter" ]; then break; fi
  done
  for ((j = i + 1; j < ${#versions[@]}; j++)); do
    if [ "${versions[$j]}" = "$current" ]; then
      fail "$name's version $current was already published, at ${touched[$j]}." \
        "Moving a version back onto a key that was used before is not a fresh" \
        "key: that directory already exists in the cache and is never" \
        "replaced. Choose a version this plugin has never carried."
    fi
  done

  # A package may also carry a Codex manifest beside its Claude manifest.
  # Both hosts snapshot the same source root but use independent cache keys,
  # so a shared skill change must be covered by both versions.
  codex_manifest="${plugin_dir}.codex-plugin/plugin.json"
  if git cat-file -e "$rev:$codex_manifest" 2>/dev/null; then
    codex_current=$(version_at "$rev" "$codex_manifest")
    if [[ ! "$codex_current" =~ \+codex\.[^+]+$ ]]; then
      fail "$codex_manifest must carry a +codex.<cachebuster> version." \
        "Codex refreshes its local plugin snapshot under that independent key." \
        "Use update_plugin_cachebuster.py when the shared skill changes."
    fi

    mapfile -t codex_touched < <(git log --format=%H "$rev" -- "$codex_manifest")
    codex_setter=""
    for commit in "${codex_touched[@]}"; do
      v=$(version_at "$commit" "$codex_manifest")
      if [ "$v" = "$codex_current" ] && [ -z "${codex_setter_broken:-}" ]; then
        codex_setter="$commit"
      else
        codex_setter_broken=1
      fi
    done
    unset codex_setter_broken

    if [ -z "$codex_setter" ]; then
      fail "could not find the commit that set $name's Codex version $codex_current." \
        "This means the Codex manifest's history is not reachable from $rev."
    fi

    if parent=$(git rev-parse -q --verify "$codex_setter^" 2>/dev/null); then
      if [ "$(version_at "$parent" "$codex_manifest")" = "$codex_current" ]; then
        fail "cannot tell where $name's Codex version $codex_current was set — history is truncated." \
          "Fetch full history and run this again."
      fi
    fi

    changed=$(git diff --name-only "$codex_setter" "$rev" -- "${plugin_dir}skills/")
    codex_manifest_changed=""
    if [ "$(manifest_metadata_at "$codex_setter" "$codex_manifest")" != \
         "$(manifest_metadata_at "$rev" "$codex_manifest")" ]; then
      codex_manifest_changed="$codex_manifest"
    fi
    codex_changed="${changed}${changed:+$'\n'}${codex_manifest_changed}"
    if [ -n "$codex_changed" ]; then
      fail "Codex plugin content changed after version $codex_current was set." \
        "Changed since $codex_setter:" \
        "  ${codex_changed//$'\n'/$'\n'  }" \
        "" \
        "Refresh the Codex cachebuster in $codex_manifest."
    fi

    for ((i = 0; i < ${#codex_touched[@]}; i++)); do
      if [ "${codex_touched[$i]}" = "$codex_setter" ]; then break; fi
    done
    for ((j = i + 1; j < ${#codex_touched[@]}; j++)); do
      if [ "$(version_at "${codex_touched[$j]}" "$codex_manifest")" = "$codex_current" ]; then
        fail "$name's Codex version $codex_current was already published, at ${codex_touched[$j]}." \
          "Choose a fresh Codex cachebuster rather than reusing a snapshot key."
      fi
    done
  fi

  echo "plugin-version: OK — $name is at $current, set in $setter, unchanged since."
  checked=$((checked + 1))
done <<< "$manifests"

echo "plugin-version: $checked plugin(s) checked at $rev."
