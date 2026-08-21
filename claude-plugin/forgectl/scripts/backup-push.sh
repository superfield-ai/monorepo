#!/usr/bin/env bash
# PostToolUse hook (Bash matcher): after any Bash tool call, checks whether
# the command looked like a forgectl/fctl merge and, if so, pushes main to
# origin as a backup mirror.
#
# forgectl's own `merge-feature` never calls std::process::exit on a "not
# ready" outcome — it just prints and returns, so the Bash tool call itself
# always exits 0 and this hook always fires on a matching command, whether
# or not a merge actually happened. Rather than parse forgectl's stdout for
# a success string (brittle if the message wording ever changes), this
# script always pushes on a match: `git push` is idempotent, so if nothing
# actually merged, the push is a harmless no-op.
#
# This hook must never fail the session — every exit path is 0. Failures
# are logged to stderr with a pointer to /forgectl:backup.
set -u

payload="$(cat)"

if ! command -v python3 >/dev/null 2>&1; then
  echo "forgectl backup-push: python3 not found, skipping (use /forgectl:backup to push manually)" >&2
  exit 0
fi

extract() {
  # $1: dotted key path segment name to pull from tool_input (or top level for cwd)
  printf '%s' "$payload" | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(0)
key = sys.argv[1]
value = data.get("tool_input", {}).get(key) if key == "command" else data.get(key)
if value:
    print(value)
' "$1" 2>/dev/null
}

cmd="$(extract command)"

if [ -z "$cmd" ]; then
  exit 0
fi

# `capture --push` pushes its own feature branch from inside forgectl, so this
# hook must not treat it as a merge and push the trunk on top of it: the two
# would be pushing different branches for different reasons, and the trunk push
# would be a no-op that only muddies the log. A capture without `--push` is
# purely local and equally none of this hook's business.
if printf '%s' "$cmd" | grep -Eq '(forgectl|fctl|\$\{?[A-Za-z_][A-Za-z_0-9]*\}?)"?'"'"'?[[:space:]]+capture[[:space:]]'; then
  exit 0
fi

# Match on the `merge-feature` subcommand and whatever immediately precedes it.
# Three shapes have to hit: a bare `fctl`/`forgectl`, a resolved absolute path
# (`/repo/target/debug/fctl`, possibly quoted), and a shell variable holding
# either (`"$FCTL" merge-feature`) — the last matters because binary resolution
# now prefers the repo-local cargo build, which the model may hold in a var.
# The variable branch is broad, but `merge-feature` is forgectl-specific enough
# to carry it, and a false positive costs only a redundant push of the trunk.
if ! printf '%s' "$cmd" | grep -Eq '((forgectl|fctl)|\$\{?[A-Za-z_][A-Za-z_0-9]*\}?)"?'"'"'?[[:space:]]+merge-feature'; then
  exit 0
fi

cwd="$(extract cwd)"
cwd="${cwd:-${CLAUDE_PROJECT_DIR:-$PWD}}"

if ! cd "$cwd" 2>/dev/null; then
  echo "forgectl backup-push: could not cd into '$cwd', skipping" >&2
  exit 0
fi

if ! git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  exit 0
fi

if ! git remote get-url origin >/dev/null 2>&1; then
  echo "forgectl backup-push: no 'origin' remote configured, skipping" >&2
  exit 0
fi

# FORGECTL_BACKUP_BRANCH is an explicit override, checked first. Otherwise
# ask forgectl itself what its configured trunk is (`set-default-branch`) —
# querying it here avoids a second, easily-stale copy of that same setting
# living only in this script. Falls back to "main" (forgectl's own default)
# if no binary can be resolved or the query fails for any reason.
#
# Resolution order matches the forgectl-workflow skill: $FORGECTL_BIN, then the
# repo-local cargo builds, then PATH. The local build outranks PATH on purpose
# — in the forgectl repo itself, target/debug/fctl is the build under test, and
# a stale installed copy could report a different trunk than the one the merge
# just used. In any other repo those paths don't exist and this falls through.
resolve_fctl() {
  if [ -n "${FORGECTL_BIN:-}" ] && [ -x "$FORGECTL_BIN" ]; then
    printf '%s' "$FORGECTL_BIN"
    return 0
  fi
  root="$(git rev-parse --show-toplevel 2>/dev/null)"
  if [ -n "$root" ]; then
    for candidate in "$root/target/debug/fctl" "$root/target/release/fctl"; do
      if [ -x "$candidate" ]; then
        printf '%s' "$candidate"
        return 0
      fi
    done
  fi
  for name in fctl forgectl; do
    if command -v "$name" >/dev/null 2>&1; then
      command -v "$name"
      return 0
    fi
  done
  return 1
}

branch="${FORGECTL_BACKUP_BRANCH:-}"
if [ -z "$branch" ]; then
  if fctl_bin="$(resolve_fctl)"; then
    branch="$("$fctl_bin" show-default-branch 2>/dev/null)"
  fi
  branch="${branch:-main}"
fi

if push_output="$(git push origin "$branch" 2>&1)"; then
  echo "forgectl backup-push: pushed $branch to origin" >&2
else
  echo "forgectl backup-push: push failed, local merge is intact — push manually with /forgectl:backup" >&2
  echo "$push_output" >&2
fi

exit 0
