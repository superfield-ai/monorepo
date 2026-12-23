#!/usr/bin/env bash
# scripts/check-landing-instructions.sh — the landing instructions say one thing (single-feature-landing-uses-merge-feature-no-push).
# A feature lands through `scripts/integration-batch.sh land`, which runs `forgectl merge-feature --batch <name> --no-push`.
# `adopt-merged` is retired, and nobody lands a feature with `git merge --no-ff` in the main checkout
# (docs/engineering-strategy.md section 4, "Recording a merge" and "Owner decision 12 December 2026" under "Planner only").
# Each failure names the file and the line.
#
#   bash scripts/check-landing-instructions.sh [ROOT]     check ROOT (default: this repository)
#   bash scripts/check-landing-instructions.sh --selftest one case per rule on fixture copies, with the defeat runs
#
# ROOT holds AGENTS.md, docs/engineering-strategy.md and .claude/skills/cheap-loop/SKILL.md.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"

# A line that starts with a date ("Owner decision 12 December 2026: ...", "- **11 December 2026 ...") or holds the word
# `retired` is a dated record or the retirement itself. It may name `adopt-merged`.
months='(January|February|March|April|May|June|July|August|September|October|November|December)'
dated="^[-*> ]*(\*\*)?([A-Za-z]+ ){0,3}[0-9]{1,2} $months [0-9]{4}"

check() {
  local root=$1 agents strategy skill bad=0
  agents="$root/AGENTS.md"
  strategy="$root/docs/engineering-strategy.md"
  skill="$root/.claude/skills/cheap-loop/SKILL.md"
  for f in "$agents" "$strategy" "$skill"; do
    [ -f "$f" ] || { echo "check-landing-instructions: FAIL: $f is missing" >&2; return 1; }
  done
  fail() { echo "check-landing-instructions: FAIL: $1" >&2; bad=1; }

  # section FILE START_RE: "<line>\t<text>" for each line from the heading START_RE to the next heading of any level.
  section() {
    awk -v re="$2" '
      $0 ~ re { on = 1; print NR "\t" $0; next }
      on && /^#+ / { exit }
      on { print NR "\t" $0 }' "$1"
  }

  # Rule 1: no `adopt-merged` outside a dated or retired line.
  # Each loop reads "<file>:<line>\t<text>": the file and line are one field, $n.
  local n text
  while IFS=$'\t' read -r n text; do
    [[ "$text" == *adopt-merged* ]] || continue  # the retired command
    grep -Eq "$dated" <<<"$text" && continue
    [[ "$text" == *retired* ]] && continue
    fail "$n tells a reader to run the retired adopt-merged: ${text:0:120}"
  done < <(
    awk '{ print FILENAME ":" FNR "\t" $0 }' "$agents" "$skill"
    section "$strategy" '^### Planner only' | sed "s|^|$strategy:|"
  )

  # Rule 2: no `git merge --no-ff` as a way to land a feature, in AGENTS.md or the cheap-loop Merge section.
  while IFS=$'\t' read -r n text; do
    [[ "$text" == *"git merge --no-ff"* ]] && fail "$n lands a feature with git merge --no-ff: ${text:0:120}"
  done < <(
    awk '{ print FILENAME ":" FNR "\t" $0 }' "$agents"
    section "$skill" '^## Merge' | sed "s|^|$skill:|"
  )

  # A sentence that names a plain `git merge` must forbid it (ci-plan-documents-and-agent-instructions).
  while IFS=$'\t' read -r n text; do
    grep -Eq 'git merge([ `]|$)' <<<"$text" || continue
    grep -Eq '(^|[^A-Za-z])(Never|never|Nobody|nobody|not|Not)([^A-Za-z]|$)' <<<"$text" && continue
    fail "$n lands a change with git merge: ${text:0:120}"
  done < <(
    {
      awk '{ print FILENAME ":" FNR "\t" $0 }' "$agents"
      section "$skill" '^## Merge' | sed "s|^|$skill:|"
    } | awk -F'\t' '{ n = split($2, part, /[.!?] +/); for (i = 1; i <= n; i++) print $1 "\t" part[i] }'
  )

  # Rule 3: AGENTS.md names `scripts/integration-batch.sh land`; "Recording a merge" names `merge-feature --batch`,
  # `--no-push` and the decision of 12 December 2026.
  grep -q 'scripts/integration-batch.sh land' "$agents" ||
    fail "$agents does not name 'scripts/integration-batch.sh land' as the way a feature merges"
  local rec
  rec=$(section "$strategy" '^### Planner only' | awk -F'\t' '
    $2 ~ /^- Recording a merge\./ { on = 1; print; next }
    on && $2 ~ /^  / { print; next }
    on { exit }')
  if [ -z "$rec" ]; then
    fail "$strategy has no 'Recording a merge' bullet under 'Planner only'"
  else
    for want in 'merge-feature --batch' '--no-push' '12 December 2026'; do
      grep -qF -- "$want" <<<"$rec" ||
        fail "$strategy:$(head -1 <<<"$rec" | cut -f1) 'Recording a merge' does not name '$want'"
    done
  fi

  # Rule 4 (owner decision, 21 December 2026): the strategy says `force-close` is for plan cleanup only, that an agent
  # runs `--merged` for work already on main, and that only the owner runs `--wontfix`; AGENTS.md has one instruction
  # line on `force-close`, and it points at that rule and forbids `--wontfix`.
  grep -F '`forgectl force-close` is for plan cleanup only' "$strategy" >/dev/null ||
    fail "$strategy does not say that force-close is for plan cleanup only"
  grep -F 'An agent runs `force-close --merged` itself' "$strategy" >/dev/null ||
    fail "$strategy does not say that an agent runs force-close --merged for work already on main"
  grep -F 'Only the owner runs `force-close --wontfix`' "$strategy" >/dev/null ||
    fail "$strategy does not say that only the owner runs force-close --wontfix"
  local fc
  fc=$(grep -n 'force-close' "$agents" || true)
  if [ "$(grep -c . <<<"$fc")" -ne 1 ] || [ -z "$fc" ]; then
    fail "$agents needs exactly one instruction line on force-close, found: ${fc:-none}"
  elif ! grep -q 'engineering-strategy.md' <<<"$fc"; then
    fail "$agents:${fc%%:*} names force-close without pointing at the rule in docs/engineering-strategy.md"
  elif ! grep -q 'Never run it with `--wontfix`' <<<"$fc"; then
    fail "$agents:${fc%%:*} does not forbid force-close --wontfix"
  fi

  # Rule 5: the paused list under "Planner only" holds the `--no-push` allowance in the same paragraph.
  local paused
  paused=$(section "$strategy" '^### Planner only' | awk -F'\t' '$2 ~ /^What is paused/')
  if [ -z "$paused" ]; then
    fail "$strategy has no 'What is paused' paragraph under 'Planner only'"
  elif ! grep -qF 'merge-feature --batch <name> --no-push' <<<"$paused"; then
    fail "$strategy:${paused%%$'\t'*} pauses every form of merge-feature: the --no-push allowance is not in the paragraph"
  fi

  # Rule 6 (forgectl-landing-accepts-lane-proof): an AGENTS.md line that names the `gate-lane` landing names the probe
  # `integration-batch.sh accepts-lane` before it, because an older forgectl on PATH accepts no such line.
  while IFS=: read -r n text; do
    [[ "${text%%gate-lane*}" == *'integration-batch.sh accepts-lane'* ]] ||
      fail "$agents:$n lands on a gate-lane line without 'integration-batch.sh accepts-lane' first: ${text:0:120}"
  done < <(grep -n 'gate-lane' "$agents" || true)
  return "$bad"
}

selftest() {
  # T is global: the EXIT trap reads it after selftest returns.
  T=$(mktemp -d)
  trap 'rm -rf "$T"' EXIT
  fixture() {
    rm -rf "$T/r"
    mkdir -p "$T/r/docs" "$T/r/.claude/skills/cheap-loop"
    cp "$here/AGENTS.md" "$T/r/AGENTS.md"
    cp "$here/docs/engineering-strategy.md" "$T/r/docs/engineering-strategy.md"
    cp "$here/.claude/skills/cheap-loop/SKILL.md" "$T/r/.claude/skills/cheap-loop/SKILL.md"
  }
  fixture
  check "$T/r" || { echo "check-landing-instructions selftest: FAIL: the real files fail" >&2; exit 1; }
  local cases=0
  # expect_fail NAME FILE PATTERN: the check fails, and its message holds PATTERN (the file and line it names).
  expect_fail() {
    local out
    if out=$(check "$T/r" 2>&1); then
      echo "check-landing-instructions selftest: FAIL: '$1' passed" >&2; exit 1
    fi
    grep -qE -- "$3" <<<"$out" || {
      echo "check-landing-instructions selftest: FAIL: '$1' did not name $3: $out" >&2; exit 1
    }
    cases=$((cases + 1))
    fixture
  }
  local agents="$T/r/AGENTS.md" strategy="$T/r/docs/engineering-strategy.md" skill="$T/r/.claude/skills/cheap-loop/SKILL.md"
  # Defeat run: the old AGENTS.md:44 sentence back.
  echo '- Merge into `main` with git from the main checkout, only after the gates pass. Then record it: `forgectl adopt-merged <id> --commit <sha>`.' >>"$agents"  # the retired command
  expect_fail "old AGENTS merge line" "$agents" "AGENTS.md:$(wc -l <"$agents") tells"
  # The retired adopt-merged in the cheap-loop skill.
  sed -i 's/^5\. `git worktree remove/5. `forgectl adopt-merged <id> --commit <sha>`. `git worktree remove/' "$skill"  # the retired command
  expect_fail "adopt-merged in cheap-loop" "$skill" "SKILL.md:[0-9]+ tells"  # the retired command
  # adopt-merged in the Planner only list, on a line with no date and no `retired`.
  sed -i 's/^- Isolation\. /- Isolation. Then run `forgectl adopt-merged <id>`. /' "$strategy"  # the retired command
  expect_fail "adopt-merged in Planner only" "$strategy" "engineering-strategy.md:[0-9]+ tells"  # the retired command
  # A dated line and a retired line may name it; outside "Planner only" the strategy is not checked.
  echo 'Owner decision 1 January 2027: `adopt-merged` was used once.' >>"$agents"
  check "$T/r" || { echo "check-landing-instructions selftest: FAIL: a dated line failed" >&2; exit 1; }
  fixture
  # Defeat run: `git merge --no-ff <branch>` back in the cheap-loop Merge section.
  sed -i 's/^2\. Compose a batch of one: /2. From the main checkout: `git merge --no-ff <branch>`. Compose a batch of one: /' "$skill"
  expect_fail "git merge --no-ff in cheap-loop Merge" "$skill" "SKILL.md:[0-9]+ lands"
  # git merge --no-ff in AGENTS.md.
  echo '- Land it: `git merge --no-ff feature/<id>` from the main checkout.' >>"$agents"
  expect_fail "git merge --no-ff in AGENTS" "$agents" "AGENTS.md:[0-9]+ lands"
  # Defeat run: a code change landed with a plain git merge in the main checkout.
  echo '- Land a code change with `git merge` in the main checkout.' >>"$agents"
  expect_fail "plain git merge in AGENTS" "$agents" "AGENTS.md:[0-9]+ lands a change with git merge"
  # AGENTS.md without the land command.
  sed -i 's#scripts/integration-batch.sh land#scripts/integration-batch.sh finish#g' "$agents"
  expect_fail "no land in AGENTS" "$agents" "does not name 'scripts/integration-batch.sh land'"
  # "Recording a merge" without the 12 December 2026 decision.
  sed -i '/^- Recording a merge\./,/^$/ s/12 December 2026/a day/g' "$strategy"
  expect_fail "Recording a merge without the decision" "$strategy" "engineering-strategy.md:[0-9]+ 'Recording a merge' does not name '12 December 2026'"
  # "Recording a merge" without the batch form.
  sed -i '/^- Recording a merge\./,/^$/ s/merge-feature --batch/merge-feature/g' "$strategy"
  expect_fail "Recording a merge without --batch" "$strategy" "does not name 'merge-feature --batch'"
  # The strategy without the owner-only --wontfix rule, then without the agent's --merged rule.
  sed -i 's/Only the owner runs `force-close --wontfix`/Anyone runs `force-close --wontfix`/' "$strategy"
  expect_fail "no owner-only force-close --wontfix" "$strategy" "only the owner runs force-close --wontfix"
  sed -i 's/An agent runs `force-close --merged` itself/Only the owner runs `force-close --merged`/' "$strategy"
  expect_fail "no agent force-close --merged" "$strategy" "an agent runs force-close --merged"
  # AGENTS.md with a second force-close line, then with one that does not point at the rule.
  echo '- Close debris with `forgectl force-close <id> --wontfix`.' >>"$agents"
  expect_fail "two force-close lines" "$agents" "exactly one instruction line on force-close"
  sed -i '/force-close/ s#\[docs/engineering-strategy.md\](docs/engineering-strategy.md)#the strategy#' "$agents"
  expect_fail "force-close line with no pointer" "$agents" "AGENTS.md:[0-9]+ names force-close without pointing"
  # AGENTS.md with a force-close line that no longer forbids --wontfix.
  sed -i '/force-close/ s/ Never run it with `--wontfix`\.//' "$agents"
  expect_fail "force-close line that allows --wontfix" "$agents" "AGENTS.md:[0-9]+ does not forbid force-close --wontfix"
  # The paused paragraph listing every form of merge-feature.
  sed -i '/^What is paused/ s/ `merge-feature --batch <name> --no-push` and `check-merge-ready --batch <name>` are allowed by the owner decision of 12 December 2026 below\.//' "$strategy"
  expect_fail "paused list without the --no-push allowance" "$strategy" "engineering-strategy.md:[0-9]+ pauses every form"
  # Defeat run: the lane line of AGENTS.md without its probe. Then a probe named only after the landing.
  local lane_line
  lane_line=$(grep -n 'gate-lane' "$agents" | head -1 | cut -d: -f1)
  [ -n "$lane_line" ] || { echo "check-landing-instructions selftest: FAIL: AGENTS.md has no gate-lane line" >&2; exit 1; }
  sed -i "${lane_line}s#integration-batch.sh accepts-lane#integration-batch.sh probe#" "$agents"
  expect_fail "gate-lane landing with no probe" "$agents" "AGENTS.md:$lane_line lands on a gate-lane line without"
  echo '- Land on a `gate-lane` line. Then run `bash scripts/integration-batch.sh accepts-lane`.' >>"$agents"
  expect_fail "gate-lane landing before the probe" "$agents" "AGENTS.md:$(wc -l <"$agents") lands on a gate-lane line without"
  echo "check-landing-instructions selftest: ok ($cases cases)"
}

if [ "${1:-}" = --selftest ]; then
  selftest
else
  check "${1:-$here}"
  echo "check-landing-instructions: ok"
fi
