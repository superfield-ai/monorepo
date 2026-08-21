#!/usr/bin/env bash
# Stop hook: refuse to let a session end silently with work stranded in the
# trunk working tree.
#
# The failure this exists for: work gets done directly on trunk, no feature
# ever tracks it, `merge-feature` never runs so nothing ever pushes it, and
# the session ends. Nothing in the loop notices, because forgectl's own
# workflow only has a path for work that is registered as a feature. That is
# how 612 uncommitted lines came to sit on trunk.
#
# This must never fail the session: every exit path is 0.
# When trunk is dirty it asks Claude to keep going via the Stop hook's JSON
# `decision: block` channel rather than a non-zero exit, so a hook that is
# misconfigured, or a Claude Code that does not understand the payload, is a
# no-op instead of a wedged session.
set -u

payload="$(cat)"

if ! command -v python3 >/dev/null 2>&1; then
  exit 0
fi

field() {
  printf '%s' "$payload" | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(0)
value = data.get(sys.argv[1])
if value is not None:
    print(value)
' "$1" 2>/dev/null
}

# An unparseable payload means `stop_hook_active` cannot be read either, and a
# hook that blocks without being able to see that it already blocked would loop
# the session. Bail out instead.
if ! printf '%s' "$payload" | python3 -c 'import json,sys; json.load(sys.stdin)' 2>/dev/null; then
  exit 0
fi

# Already blocked once this stop. Blocking again would loop the session.
if [ "$(field stop_hook_active)" = "True" ]; then
  exit 0
fi

cwd="$(field cwd)"
cwd="${cwd:-${CLAUDE_PROJECT_DIR:-$PWD}}"
cd "$cwd" 2>/dev/null || exit 0

git rev-parse --is-inside-work-tree >/dev/null 2>&1 || exit 0

# Resolution matches the forgectl-workflow skill exactly: $FORGECTL_BIN, then
# <repo-root>/target/release/fctl, then PATH. The release path is a probe, not
# an assumption that the host repo is cargo-built — if it is absent, resolution
# just falls through. target/debug is excluded at every position: preferring a
# repo-local build under active edit is what made a half-built binary able to
# break the very workflow used to fix it.
resolve_fctl() {
  if [ -n "${FORGECTL_BIN:-}" ] && [ -x "$FORGECTL_BIN" ]; then
    printf '%s' "$FORGECTL_BIN"; return 0
  fi
  local root release
  root="$(git rev-parse --show-toplevel 2>/dev/null)"
  release="${root:-.}/target/release/fctl"
  if [ -x "$release" ]; then
    printf '%s' "$release"; return 0
  fi
  for name in fctl forgectl; do
    command -v "$name" >/dev/null 2>&1 && { command -v "$name"; return 0; }
  done
  return 1
}

fctl_bin="$(resolve_fctl)" || exit 0

# A repo that has not adopted forgectl is none of this hook's business.
root="$(git rev-parse --show-toplevel 2>/dev/null)"
[ -f "${root:-.}/.forgectl.db" ] || exit 0

# check-clean exits non-zero exactly when the trunk working tree is dirty. It
# stays quiet in a linked worktree or when HEAD is off trunk, so this only
# fires on the case that actually strands work.
if report="$("$fctl_bin" check-clean 2>/dev/null)"; then
  exit 0
fi

python3 -c '
import json, sys
report = sys.stdin.read().strip()
reason = (
    "Uncommitted work is still sitting in the trunk working tree, and nothing "
    "in the forgectl loop will pick it up: no feature tracks it, so no merge "
    "will happen and no backup push will fire.\n\n"
    + report
    + "\n\nCapture it before finishing: `fctl capture <id>` commits it onto a "
    "feature branch and registers it in the ledger, leaving trunk clean. Use "
    "`fctl capture <id> -- <paths>` to split unrelated changes into separate "
    "features rather than one blob commit. If leaving it dirty is deliberate, "
    "say so and stop."
)
print(json.dumps({"decision": "block", "reason": reason}))
' <<< "$report"

exit 0
