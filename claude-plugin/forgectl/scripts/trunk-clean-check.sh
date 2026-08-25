#!/usr/bin/env bash
# Stop hook: refuse to let a session end silently with work the forgectl loop
# will not pick up. Two kinds of it, one script:
#
#   1. Work stranded in the trunk working tree — uncommitted, tracked by no
#      feature, so `merge-feature` never runs and nothing ever pushes it. That
#      is how 612 uncommitted lines came to sit on trunk.
#   2. Work committed on a feature branch that no live claim covers. Only three
#      commands write a claim — `select-next --claim`, `select-batch --claim`
#      and `claim <id>` — and of those only `claim` takes an id. `tick` picks a
#      feature and prints it as PRIMARY without claiming it, and
#      `ensure-worktree <id>`, the command the workflow calls "before editing
#      anything", is a git operation that deliberately writes nothing to the
#      ledger. So a feature reached any way other than the two selectors reads
#      as free to every other session, and a second worker or a `workctl` loop
#      is handed work already under way. That happened on 2026-08-24 to three
#      features at once, for the better part of an hour, and the only thing
#      that noticed was an operator reading the store by hand.
#
# What is delegated and what is decided here, stated exactly, because a script
# that overstates its own thinness is how the first copy of "is trunk dirty"
# drifted:
#
#   - Delegated. Whether trunk is dirty, and which of the four reasons makes
#     the question inapplicable, is `forgectl tree-status --porcelain`. Which
#     worktrees exist, which feature owns each branch, and whether a claim on
#     that feature is live is `forgectl worktree-status`.
#   - Decided here. Reading that second answer, because `worktree-status` has
#     no porcelain form: the note per row is matched against the two literal
#     spellings that mean "no live claim", `UNCLAIMED` (src/lib.rs, the
#     `worktree_claim_note` fallback) and `claim expired` (the `claim_line`
#     rendering of a lapsed lease). Both live in the binary; if either is
#     reworded this match goes quiet and the hook under-reports.
#   - Decided here, and nowhere else. "Carries commits of its own" is
#     `git rev-list --count refs/heads/<trunk>..refs/heads/<branch>`, against
#     the trunk `tree-status` named. No forgectl subcommand answers this at hook
#     time: `check-merge-ready`'s `branch-has-no-commits` reads the stored
#     `draft` flag, which is only as fresh as the last `sync-all`.
#
# Where the session is standing does not change the answer. The worktree scan
# runs from the trunk checkout and from inside a linked worktree alike, because
# the layout this exists for is a session rooted in trunk that commits into
# `../wt-<id>`, and an earlier version of this script — which only looked when
# the session's own directory was the worktree — let exactly that case through.
#
# Two refusal channels, because Claude Code gives a Stop hook two and the
# messages need different things:
#
#   - Stranded trunk exits 0 and blocks through the JSON `decision: block`
#     channel, with a payload that is a constant literal. Deliberately: naming
#     the dirty paths would mean building JSON in shell and escaping whatever a
#     filename contains.
#   - Unclaimed work exits non-zero with its reason on stderr, which is the
#     other block channel. Its message *must* interpolate — the feature ids and
#     the `forgectl claim <id>` that fixes each are the whole point of the refusal —
#     and that is exactly what the payload above will not do.
#
# So when both are true the unclaimed refusal wins the channel and says the
# trunk is dirty too, rather than letting one guard mask the other: a second
# stop carries `stop_hook_active`, so whatever is not said the first time is
# never said at all.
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
# <repo-root>/target/release/forgectl, then PATH. `forgectl` is tried before
# `fctl` at every rung so a repo carrying both names ends up talking to the
# name the binary actually answers to (its version banner, its usage output,
# every capability refusal — all say "forgectl"). `fctl` stays as a fallback
# only for a repo still holding an older, unrebuilt binary; a rebuilt tree
# never reaches it. The release path is a probe, not an assumption that the
# host repo is cargo-built — if it is absent, resolution just falls through.
# target/debug is excluded at every position: preferring a repo-local build
# under active edit is what made a half-built binary able to break the very
# workflow used to fix it.
resolve_forgectl() {
  if [ -n "${FORGECTL_BIN:-}" ] && [ -x "$FORGECTL_BIN" ]; then
    printf '%s' "$FORGECTL_BIN"; return 0
  fi
  root="$(git rev-parse --show-toplevel 2>/dev/null)"
  if [ -x "${root:-.}/target/release/forgectl" ]; then
    printf '%s' "${root:-.}/target/release/forgectl"; return 0
  fi
  if [ -x "${root:-.}/target/release/fctl" ]; then
    printf '%s' "${root:-.}/target/release/fctl"; return 0
  fi
  for name in forgectl fctl; do
    command -v "$name" >/dev/null 2>&1 && { command -v "$name"; return 0; }
  done
  return 1
}

forgectl_bin="$(resolve_forgectl)" || exit 0

# `--porcelain` rather than the bare exit code, because 128 alone cannot tell
# the four inapplicable reasons apart, and they do not all mean the same thing
# here: `linked-worktree` and `off-trunk` are still inside a forge-managed repo
# whose worktrees can be scanned, while `not-a-repo` and `no-database` are not.
report="$("$forgectl_bin" tree-status --porcelain 2>/dev/null)"
tree_code=$?

case "$report" in
  *"reason not-a-repo"* | *"reason no-database"*) exit 0 ;;
esac

# `trunk` is printed on every porcelain report, applicable or not, so the branch
# to measure against does not have to be guessed from `.forgectl.yaml` or from a
# hardcoded `main`.
trunk="$(printf '%s\n' "$report" | sed -n 's/^trunk //p' | head -n 1)"

unclaimed=""
if [ -n "$trunk" ] && git rev-parse --verify --quiet "refs/heads/$trunk" >/dev/null 2>&1; then
  rows="$("$forgectl_bin" worktree-status 2>/dev/null)"
  while IFS= read -r row; do
    # Row shape: `  <path> [<id>] branch=<b> head=<sha> <state> <claim note>`.
    # The note is cut out before matching rather than globbing the whole line,
    # because the path comes first and a checkout directory is free to contain
    # the word UNCLAIMED.
    note="$(printf '%s\n' "$row" | sed -n 's/.*\] branch=[^ ]* head=[^ ]* [^ ]* //p')"
    case "$note" in
      UNCLAIMED*) ;;
      "claim expired"*) ;;
      *) continue ;;
    esac

    branch="$(printf '%s\n' "$row" | sed -n 's/.*\] branch=\([^ ]*\) head=.*/\1/p')"
    [ -n "$branch" ] || continue
    # Anchored on `] branch=` so a worktree path containing a space or a
    # bracket cannot shift the field.
    fid="$(printf '%s\n' "$row" | sed -n 's/.*\[\([^][]*\)\] branch=.*/\1/p')"
    case "$fid" in '' | '?') continue ;; esac

    # A worktree created only to read a branch sits on trunk's tip and is no
    # offence: `ensure-worktree` is allowed to be used for looking. Only once
    # something has been committed is there work a second worker could
    # duplicate.
    own="$(git rev-list --count "refs/heads/$trunk..refs/heads/$branch" 2>/dev/null)" || continue
    case "$own" in '' | 0) continue ;; esac

    unclaimed="$unclaimed
  - '$fid' ($branch, $own commit(s) of its own): FORGECTL_AGENT=<your-name> forgectl claim $fid"
  done <<< "$rows"
fi

if [ -n "$unclaimed" ]; then
  also=""
  if [ "$tree_code" -eq 1 ]; then
    also="

Trunk is dirty as well, and this channel can only carry one refusal: run \`forgectl tree-status\` and capture that work too (\`forgectl capture <id>\`)."
  fi
  cat >&2 <<EOF
Feature work in this repo carries commits that the ledger records no live claim on:
$unclaimed

Every other session and every workctl loop still reads those features as free, so the same work can be handed out twice — which is what happened to three features at once on 2026-08-24. Claim them before finishing.

A worktree is not a claim: \`ensure-worktree\` is a git operation and writes nothing to the ledger, and \`tick\` prints its PRIMARY pick without claiming it either, so claiming is yours to do. The identity is an agent id, \`<node-id>/<agent-name>\`, whose name half is whatever \`agent_name\` resolves to: \`\$FORGECTL_AGENT\` is that key's environment layer and wins when set, a global \`agent_name:\` in ~/.config/forgectl/config.yaml is the default when it is not, and with neither the name is a nonce generated for that one process — unique to it, and unrecognisable to you. Put the variable on the claiming command itself if you are relying on it: every Bash call is a fresh shell, so an export from an earlier call is already gone. Read the \`Claimed <id> for <caller>\` line back. The lease runs 4 hours from the moment you claim and is refreshed only by claiming again.$also

If leaving this work unclaimed is deliberate, say so and stop.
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
{"decision":"block","reason":"Uncommitted work is still sitting in the trunk working tree, and nothing in the forgectl loop will pick it up: no feature tracks it, so no merge will happen and no backup push will fire.\n\nRun `forgectl tree-status` to see the paths and which features' touchpoints claim them.\n\nCapture it before finishing: `forgectl capture <id>` commits it onto a feature branch and registers it in the ledger, leaving trunk clean. Use `forgectl capture <id> -- <paths>` to split unrelated changes into separate features rather than one blob commit. If leaving it dirty is deliberate, say so and stop."}
JSON

exit 0
