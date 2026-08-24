#!/usr/bin/env bash
# Stop hook: refuse to let a session end silently with work the forgectl loop
# will not pick up. Two kinds of it, one script:
#
#   1. Work stranded in the trunk working tree — uncommitted, tracked by no
#      feature, so `merge-feature` never runs and nothing ever pushes it. That
#      is how 612 uncommitted lines came to sit on trunk.
#   2. Work committed in a feature worktree that no live claim covers. Claiming
#      is a side effect of the *pick* (`select-next --claim`, `select-batch
#      --claim`, `tick`), and none of those take an id; `ensure-worktree <id>`,
#      the one command that does, is a git operation and deliberately writes
#      nothing to the ledger. So a feature reached any other way reads as
#      unclaimed to every other session, and a second worker or a `workctl`
#      loop is handed work already under way. That happened on 2026-08-24 to
#      three features at once, for the better part of an hour, and the only
#      thing that noticed was an operator reading the store by hand.
#
# Neither case is detected here. Both judgements come from `fctl`: `tree-status`
# for the first, `worktree-status` for the second. This script resolves a
# binary, reads their answers and phrases the refusal — no JSON parsing, no
# python3, no second copy of the policy to drift out of sync.
#
# Two refusal channels, because Claude Code gives a Stop hook two and the
# messages need different things:
#
#   - Stranded trunk exits 0 and blocks through the JSON `decision: block`
#     channel, with a payload that is a constant literal. Deliberately: naming
#     the dirty paths would mean building JSON in shell and escaping whatever a
#     filename contains.
#   - Unclaimed worktree exits non-zero with its reason on stderr, which is the
#     other block channel. Its message *must* interpolate — a feature id and
#     the `fctl claim <id>` that fixes it are the whole point of the refusal —
#     and that is exactly what the payload above will not do.
#
# Neither can wedge a session. `stop_hook_active` is checked first, so a second
# stop is always allowed through; every other path exits 0, so a hook that is
# misconfigured, or a Claude Code that does not understand the payload, is a
# no-op.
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

# One call decides which of the two questions this session is even in a
# position to be asked. `--porcelain` rather than the bare exit code, because
# 128 alone cannot tell "this is a linked worktree" from the other three
# reasons tree-status declines to answer, and only that one leads on to the
# claim check.
report="$("$fctl_bin" tree-status --porcelain 2>/dev/null)"
tree_code=$?

if [ "$tree_code" -eq 128 ]; then
  # Not applicable — no trunk to be dirty. `linked-worktree` is the one of the
  # four reasons that says where we are: standing in a feature worktree, which
  # is the only place the unclaimed check has anything to look at.
  case "$report" in
    *"reason linked-worktree"*) ;;
    *) exit 0 ;;
  esac

  # `trunk` is printed on every porcelain report, applicable or not, so the
  # branch to measure "commits of its own" against does not have to be guessed
  # from `.forgectl.yaml` or from a hardcoded `main`.
  trunk="$(printf '%s\n' "$report" | sed -n 's/^trunk //p' | head -n 1)"
  [ -n "$trunk" ] || exit 0

  branch="$(git symbolic-ref --quiet --short HEAD 2>/dev/null)" || exit 0
  [ -n "$branch" ] || exit 0
  git rev-parse --verify --quiet "refs/heads/$trunk" >/dev/null 2>&1 || exit 0

  # Commits of its own, and nothing else counts. A worktree created only to
  # read a branch sits on trunk's tip and is no offence: `ensure-worktree` is
  # allowed to be used for looking. Only once something has been committed here
  # is there work a second worker could duplicate.
  own="$(git rev-list --count "refs/heads/$trunk..HEAD" 2>/dev/null)" || exit 0
  case "$own" in '' | 0) exit 0 ;; esac

  # Who holds it is `worktree-status`'s answer, not this script's. Its row for
  # a branch carries the feature id and the claim, in exactly two forms that
  # mean "no live claim": `UNCLAIMED — nobody holds it; fctl claim <id>` and
  # `claim expired (<who>, lease ran out <age> ago) — free to take`. A live
  # lease renders as `claimed by <who> (<age> ago)`, a finished feature as
  # `<status> — finished; leftover worktree`, and a branch no feature names as
  # `claim=? (no feature has this branch)`; none of those are matched, so none
  # of them refuse.
  row="$("$fctl_bin" worktree-status 2>/dev/null | grep -F " branch=$branch " | head -n 1)"
  case "$row" in
    *UNCLAIMED* | *"claim expired"*) ;;
    *) exit 0 ;;
  esac

  # The id `worktree-status` resolved from the branch, taken from its own row
  # rather than re-derived here. Anchored on `] branch=` so a worktree path
  # containing a space cannot shift the field.
  fid="$(printf '%s\n' "$row" | sed -n 's/.*\[\([^][]*\)\] branch=.*/\1/p')"
  case "$fid" in '' | '?') exit 0 ;; esac

  cat >&2 <<EOF
This session is standing in the worktree for feature '$fid', which carries $own commit(s) of its own, and the ledger records no live claim on it. Every other session and every workctl loop still reads that feature as free, so the same work can be handed out twice — which is what happened to three features at once on 2026-08-24.

Take it before finishing: FORGECTL_AGENT=<your-name> fctl claim $fid

A worktree is not a claim: \`ensure-worktree\` is a git operation and writes nothing to the ledger, so claiming is yours to do. Put FORGECTL_AGENT on the claiming command itself — every Bash call is a fresh shell, so an export from an earlier call is already gone and the claim lands as \`unidentified\`. The lease runs 4 hours from the moment you claim and is refreshed only by claiming again. If leaving this feature unclaimed is deliberate, say so and stop.
EOF
  exit 2
fi

# 1 is a dirty trunk — the one remaining case worth interrupting for. 0 is
# clean and anything else means the command could not run.
[ "$tree_code" -eq 1 ] || exit 0

# A constant literal, deliberately: naming the dirty paths here would mean
# building JSON in shell and escaping whatever a filename contains. Claude can
# run tree-status itself, which is the command that knows the answer anyway.
cat <<'JSON'
{"decision":"block","reason":"Uncommitted work is still sitting in the trunk working tree, and nothing in the forgectl loop will pick it up: no feature tracks it, so no merge will happen and no backup push will fire.\n\nRun `fctl tree-status` to see the paths and which features' touchpoints claim them.\n\nCapture it before finishing: `fctl capture <id>` commits it onto a feature branch and registers it in the ledger, leaving trunk clean. Use `fctl capture <id> -- <paths>` to split unrelated changes into separate features rather than one blob commit. If leaving it dirty is deliberate, say so and stop."}
JSON

exit 0
