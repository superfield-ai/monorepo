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
# All the judgement lives in `fctl tree-status`, whose exit code is the whole
# answer: 0 clean, 1 dirty, 128 the question does not apply here (not a repo,
# not forge-managed, a linked worktree, or HEAD off trunk). This script only
# resolves a binary and reads that code — no JSON parsing, no python3, no
# second copy of the policy to drift out of sync.
#
# This must never fail the session: every exit path is 0. When trunk is dirty
# it asks Claude to keep going via the Stop hook's JSON `decision: block`
# channel rather than a non-zero exit, so a hook that is misconfigured, or a
# Claude Code that does not understand the payload, is a no-op instead of a
# wedged session.
set -u

payload="$(cat)"

# Already blocked once this stop. Blocking again would loop the session. A
# glob is enough for one flat boolean, and avoids depending on a JSON parser
# for the one check whose absence could spin.
case "$payload" in
  *'"stop_hook_active":true'* | *'"stop_hook_active": true'*) exit 0 ;;
esac

cd "${CLAUDE_PROJECT_DIR:-$PWD}" 2>/dev/null || exit 0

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
  root="$(git rev-parse --show-toplevel 2>/dev/null)"
  if [ -x "${root:-.}/target/release/fctl" ]; then
    printf '%s' "${root:-.}/target/release/fctl"; return 0
  fi
  for name in fctl forgectl; do
    command -v "$name" >/dev/null 2>&1 && { command -v "$name"; return 0; }
  done
  return 1
}

fctl_bin="$(resolve_fctl)" || exit 0

"$fctl_bin" tree-status >/dev/null 2>&1
case "$?" in
  1) ;;        # dirty trunk — the one case worth interrupting for
  *) exit 0 ;; # clean, not applicable, or the command could not run
esac

# A constant literal, deliberately: naming the dirty paths here would mean
# building JSON in shell and escaping whatever a filename contains. Claude can
# run tree-status itself, which is the command that knows the answer anyway.
cat <<'JSON'
{"decision":"block","reason":"Uncommitted work is still sitting in the trunk working tree, and nothing in the forgectl loop will pick it up: no feature tracks it, so no merge will happen and no backup push will fire.\n\nRun `fctl tree-status` to see the paths and which features' touchpoints claim them.\n\nCapture it before finishing: `fctl capture <id>` commits it onto a feature branch and registers it in the ledger, leaving trunk clean. Use `fctl capture <id> -- <paths>` to split unrelated changes into separate features rather than one blob commit. If leaving it dirty is deliberate, say so and stop."}
JSON

exit 0
