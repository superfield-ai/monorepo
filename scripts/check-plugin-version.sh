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
# every plugin, nothing under its directory may have changed since the commit
# that last set its version. It fails until somebody actually bumps.

set -euo pipefail

# Paths below are repo-relative, so anchor to the repo root rather than
# depending on where the caller happened to be standing.
cd "$(git rev-parse --show-toplevel)"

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
  echo "'Version-keyed cache' in plugins/common/README.md."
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

# Every directory under plugins/<vendor>/ that carries a manifest is a plugin
# with its own independent version, so each is checked against its own version
# and its own subtree. The marketplace manifest declares `plugins` as an array,
# so a second plugin is a shape this repo's format already anticipates; keying
# the whole check off one hardcoded manifest would demand a bump to the wrong
# plugin the day one appears.
manifests=$(git ls-tree -r --name-only "$rev" -- 'plugins/' \
  | grep -E '^plugins/[^/]+/[^/]+/\.claude-plugin/plugin\.json$' || true)

if [ -z "$manifests" ]; then
  fail "no plugin manifest found under plugins/ at $rev." \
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
  changed=$(git diff --name-only "$setter" "$rev" -- "$plugin_dir")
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

  # A package that also declares a Codex manifest materializes the same shared
  # content for two independently cached plugin hosts. A Claude version bump
  # alone cannot make Codex receive a changed workflow: Codex keys local
  # refreshes on its own cachebuster. The Codex bundle lives in its own vendor
  # directory — `plugins/claude/<name>/` for Claude, `plugins/codex/<name>/`
  # for Codex — so the sibling manifest is resolved by swapping the vendor
  # segment, not by appending next to the Claude manifest.
  codex_dir=""
  codex_manifest="plugins/codex/${plugin_dir#plugins/*/}.codex-plugin/plugin.json"
  if git cat-file -e "$rev:$codex_manifest" 2>/dev/null; then
    codex_dir="plugins/codex/${plugin_dir#plugins/*/}"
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

    changed=$(git diff --name-only "$codex_setter" "$rev" -- "${codex_dir}skills/")
    if [ -n "$changed" ]; then
      fail "${codex_dir}skills/ changed after Codex version $codex_current was set." \
        "Changed since $codex_setter:" \
        "  ${changed//$'\n'/$'\n'  }" \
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

  # Vendor plugin installers copy the plugin directory into a version-keyed
  # cache and do not follow symlinks, so plugins/common/ is the single source
  # of truth and every vendor bundle must be a byte-identical materialization
  # of it. Compare blob shas and paths as committed at the checked revision;
  # anything that diverged means the vendor copy was hand-edited or the sync
  # was never run, and the cache would serve stale content. `codex_dir` is set
  # above only when the plugin has a Codex sibling; a Claude-only plugin has
  # just its own bundle to check.
  #
  # One deliberate exception: the Claude bundle's commands/ carries one file
  # common/commands/ does not — loop.md, the claude-only /forgectl:loop
  # command, whose canonical copy lives at plugins/common/loop-command/loop.md
  # (outside the synced directories). The sync script re-materializes it into
  # the claude bundle after regenerating commands/, so it is compared against
  # that canonical copy instead of against common/commands/ — drift between
  # the two still fails here. The Codex bundle has no command surface and
  # stays a strict byte-match.
  for vendor_dir in "$plugin_dir" "${codex_dir:-}"; do
    [ -n "$vendor_dir" ] || continue
    for sub in commands skills scripts; do
      common=$(git ls-tree -r "$rev" "plugins/common/$sub/" \
        | awk -v pre="plugins/common/$sub/" '{print $3 " " substr($4, length(pre) + 1)}')
      vendor=$(git ls-tree -r "$rev" "${vendor_dir}${sub}/" \
        | awk -v pre="${vendor_dir}${sub}/" '{print $3 " " substr($4, length(pre) + 1)}')
      if [ "$sub" = commands ] && [ "$vendor_dir" = "$plugin_dir" ]; then
        vendor=$(printf '%s\n' "$vendor" | grep -v ' loop\.md$' || true)
        loop_common=$(git ls-tree -r "$rev" "plugins/common/loop-command/" \
          | awk -v pre="plugins/common/loop-command/" '{print $3 " " substr($4, length(pre) + 1)}')
        loop_vendor=$(git ls-tree -r "$rev" "${vendor_dir}commands/" \
          | awk -v pre="${vendor_dir}commands/" '{print $3 " " substr($4, length(pre) + 1)}' \
          | grep ' loop\.md$' || true)
        if [ "$loop_common" != "$loop_vendor" ]; then
          fail "${vendor_dir}commands/loop.md does not byte-match plugins/common/loop-command/loop.md at $rev." \
            "The /forgectl:loop command is claude-only; the sync script copies" \
            "it from plugins/common/loop-command/ after regenerating the" \
            "bundles. Edit the canonical copy and run" \
            "scripts/sync-plugin-vendors.sh."
        fi
      fi
      if [ "$common" != "$vendor" ]; then
        fail "${vendor_dir}${sub}/ does not byte-match plugins/common/$sub/ at $rev." \
          "The vendor bundle is materialized from plugins/common/ by" \
          "scripts/sync-plugin-vendors.sh; hand-editing it or skipping the sync" \
          "serves a different snapshot from the cache. Run" \
          "scripts/sync-plugin-vendors.sh and commit the regenerated copies."
      fi
    done
  done

  echo "plugin-version: OK — $name is at $current, set in $setter, unchanged since."
  checked=$((checked + 1))
done <<< "$manifests"

echo "plugin-version: $checked plugin(s) checked at $rev."
