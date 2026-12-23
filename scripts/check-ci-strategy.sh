#!/usr/bin/env bash
# scripts/check-ci-strategy.sh — the CI plan of 21 December 2026 and the agent instructions say one thing
# (ci-plan-documents-and-agent-instructions). Each failure names the file and the line.
#
#   bash scripts/check-ci-strategy.sh [ROOT]     check ROOT (default: this repository)
#   bash scripts/check-ci-strategy.sh --selftest one case per rule on fixture copies, with the defeat runs
#
# ROOT holds docs/engineering-strategy.md, docs/technical/ci-strategy.md and the four instruction files below.
# A row of "What is in force" that reads `in force` names its scripts and switches relative to ROOT.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"

instruction_files=(AGENTS.md ctl/AGENTS.md blueprint/AGENTS.md .claude/skills/cheap-loop/SKILL.md)
feature_ids=(forgectl-landing-accepts-lane-proof ci-docs-lane-without-cargo-and-docs-only-refusals
  ci-tree-proofs-failed-only-reruns-and-closure-selection ci-run-ledger-and-waste-report ci-select-packages-doc-edit-scope)
headings=('The lanes' 'The doc-facts check' 'Tree proofs' 'Failed-only reruns' 'The smallest test set'
  'Measuring waste' 'Landing evidence' 'What is in force' 'Rollback switches' 'No nightly run')
evidence_line='gate-lane <pass|fail> lane=<docs|code> sha=<sha> tree=<tree> time=<time>'

# level_section FILE LEVEL TITLE_RE: "<line>\t<text>" from the heading of LEVEL whose title matches TITLE_RE up to the
# next heading of the same or a higher level.
level_section() {
  awk -v level="$2" -v re="$3" '
    match($0, /^#+ /) {
      n = RLENGTH - 1
      if (on && n <= level) exit
      if (!on && n == level && substr($0, RLENGTH + 1) ~ re) on = 1
    }
    on { print NR "\t" $0 }' "$1"
}

# sentences FILE: "<line>\t<sentence>" for every sentence of every block. A block is a paragraph, a list item, a
# heading or a table row, with its wrapped lines joined. The line is the block's first one.
sentences() {
  awk '
    function flush(   i, n, part) {
      if (buf == "") return
      n = split(buf, part, /[.!?] +/)
      for (i = 1; i <= n; i++) print start "\t" part[i]
      buf = ""
    }
    /^[[:space:]]*$/ { flush(); next }
    /^[[:space:]]*([-*>|]|#+|[0-9]+\.)[[:space:]]/ || /^\|/ || /^```/ { flush() }
    {
      line = $0
      if (buf == "") { start = NR; buf = line } else { sub(/^[[:space:]]+/, "", line); buf = buf " " line }
    }
    /^(#|\||```)/ { flush() }
    END { flush() }' "$1"
}

# forbids TEXT: every command of software CI that TEXT names is itself negated ("Run no package job or `cargo test`").
# A "not" elsewhere in the sentence, as in "do not skip `cargo test`", excuses nothing.
forbids() {
  local cmd='(package job|`?cargo test|`?(bash )?(scripts/)?gate-packages(\.sh)?)`?'
  local no='([Nn]o|[Nn]ever( run)?|[Nn]ot( run)?|[Rr]uns? no|[Nn]either)( a| the| any| one)?'
  local rest
  rest=$(sed -E "s@(^|[^A-Za-z])$no $cmd( (or|and|nor)( no)?( a| the)? $cmd)*@\\1@g" <<<"$1")
  ! grep -Eq 'gate-packages|cargo test|package job' <<<"$rest"
}

negated() {
  grep -Eiq "(^|[^A-Za-z])(no|not|never|nobody|nothing|without|struck|retired|removed|wontfix|refused)([^A-Za-z-]|$)" <<<"$1"
}

check() {
  local root=$1 bad=0 f
  local strategy="$root/docs/engineering-strategy.md" plan="$root/docs/technical/ci-strategy.md"
  fail() { echo "check-ci-strategy: FAIL: $1" >&2; bad=1; }
  for f in "$strategy" "$plan" "${instruction_files[@]/#/$root/}"; do
    [ -f "$f" ] || fail "$f:1 is missing"
  done
  [ "$bad" -eq 0 ] || return 1

  # Rule 1: the record of 21 December 2026 in section 4 of the strategy.
  local four four_line record at want
  four=$(level_section "$strategy" 2 '^4[.] ')
  four_line=$(head -1 <<<"$four" | cut -f1)
  record=$(awk -F'\t' '
    $2 ~ /^### / { on = ($2 ~ /^### CI plan, decided 21 December 2026$/) }
    on' <<<"$four")
  if [ -z "$record" ]; then
    fail "$strategy:${four_line:-1} section 4 holds no record 'CI plan, decided 21 December 2026'"
  else
    at=$(head -1 <<<"$record" | cut -f1)
    for want in 'We should not be running software CI jobs for a docs change.' \
      'aggressively running the smallest amount of tests in a dependency tree' '](technical/ci-strategy.md'; do
      grep -qF -- "$want" <<<"$record" || fail "$strategy:$at the record does not hold '$want'"
    done
    grep -Eq 'settles the open conflict (recorded|of) 14 December 2026' <<<"$record" ||
      fail "$strategy:$at the record does not say the open conflict of 14 December 2026 is settled"
  fi

  # Rule 2: the headings of the strategy document.
  local h
  for h in "${headings[@]}"; do
    grep -qE "^#{2,} $h\$" "$plan" || fail "$plan:1 has no heading '$h'"
  done

  # Rule 3: the lane evidence line and the command that writes it.
  local landing
  landing=$(level_section "$plan" 2 '^Landing evidence$')
  at=$(head -1 <<<"$landing" | cut -f1)
  cut -f2- <<<"$landing" | grep -qxF -- "$evidence_line" ||
    fail "$plan:${at:-1} 'Landing evidence' does not hold the line '$evidence_line'"
  local n text
  while IFS=$'\t' read -r n text; do
    if [[ "$text" == "gate-lane "* && "$text" != "$evidence_line" ]]; then
      fail "$plan:$n holds another form of the gate-lane line: $text"
    fi
  done <<<"$landing"
  grep -qF 'bash scripts/ci-gates.sh lane --evidence FILE' <<<"$landing" ||
    fail "$plan:${at:-1} 'Landing evidence' does not name 'bash scripts/ci-gates.sh lane --evidence FILE'"

  # Rules 4 and 5: the "What is in force" table, its scripts and its rollback switches.
  local table id row rows state scripts switches path var
  table=$(level_section "$plan" 2 '^What is in force$')
  at=$(head -1 <<<"$table" | cut -f1)
  for id in "${feature_ids[@]}"; do
    rows=$(awk -F'\t' -v id="\`$id\`" '{ split($2, c, "|"); gsub(/^ +| +$/, "", c[3]); if (c[3] == id) print }' <<<"$table")
    if [ "$(grep -c . <<<"$rows")" -ne 1 ] || [ -z "$rows" ]; then
      fail "$plan:${at:-1} 'What is in force' needs exactly one row for $id"
      continue
    fi
    n=$(cut -f1 <<<"$rows")
    row=$(cut -f2- <<<"$rows")
    scripts=$(awk -F'|' '{ print $4 }' <<<"$row")
    switches=$(awk -F'|' '{ print $5 }' <<<"$row")
    state=$(awk -F'|' '{ gsub(/^ +| +$/, "", $6); print $6 }' <<<"$row")
    case $state in
      planned) continue ;;
      'in force') ;;
      *) fail "$plan:$n the state of $id is '$state', not 'planned' or 'in force'"; continue ;;
    esac
    local named=0
    while read -r path; do
      [[ "$path" == */* ]] || continue
      named=1
      [ -f "$root/$path" ] || fail "$plan:$n $id reads 'in force' and $path is not on the tree"
    done < <(grep -o '`[^`]*`' <<<"$scripts" | tr -d '`')
    [ "$named" -eq 1 ] || fail "$plan:$n $id reads 'in force' and names no script"
    local pairs
    pairs=$(grep -o '`[A-Z_]*` in `[^`]*`' <<<"$switches" | sed 's/`\([A-Z_]*\)` in `\([^`]*\)`/\1 \2/' || true)
    if [[ ! "$switches" =~ ^[[:space:]]*none[[:space:]]*$ ]] &&
      [ "$(grep -o 'CI_[A-Z_]*' <<<"$switches" | wc -l)" -ne "$(grep -c . <<<"$pairs")" -o -z "$pairs" ]; then
      fail "$plan:$n $id reads 'in force' and a switch is not written as \`NAME\` in \`script\`"
    fi
    while read -r var path; do
      [ -n "$var" ] || continue
      if [ ! -f "$root/$path" ] || ! sed 's/\(^\|[[:space:]]\)#.*//' "$root/$path" |
        grep -E "(\\\$\{?|environ[^#]*[\"'])$var([^A-Za-z0-9_]|\$)" >/dev/null; then
        fail "$plan:$n $id reads 'in force' and $path does not read the switch $var"
      fi
    done <<<"$pairs"
  done

  # Rule 6: no nightly run.
  local nightly
  nightly=$(level_section "$plan" 2 '^No nightly run$')
  at=$(head -1 <<<"$nightly" | cut -f1)
  grep -qF '25 October 2026' <<<"$nightly" ||
    fail "$plan:${at:-1} 'No nightly run' does not name the owner decision of 25 October 2026"
  local verb='(^|[^A-Za-z-])(run|runs|schedule|add|start)[^A-Za-z-]'
  local often='(nightly|scheduled|weekly|every night|each night|every week|each week)'
  local all='full[- ](CI |test )?(run|suite|gate|gates|CI)'
  local direct="((a|an|the) )?(nightly|scheduled (full )?(run|gate))"
  for f in "$strategy" "$plan"; do
    while IFS=$'\t' read -r n text; do
      grep -Eiq "$verb+$direct([^A-Za-z-]|\$)|$verb.*$all.*$often|$verb.*$often.*$all" <<<"$text" || continue
      negated "$text" && continue
      fail "$f:$n tells a reader to run a nightly or scheduled full run: ${text:0:120}"
    done < <(sentences "$f" | grep -Ei "$often" || true)
  done

  # Rules 7 and 8: the four instruction files.
  for f in "${instruction_files[@]/#/$root/}"; do
    while IFS=$'\t' read -r n text; do
      forbids "$text" && continue
      fail "$f:$n tells a reader to run software CI on a docs-only change: ${text:0:120}"
    done < <(sentences "$f" | grep -Ei '(docs|documents?)[- ]only|only (docs|documents)|docs change|documentation[- ]only' |
      grep -E 'gate-packages|cargo test|package job' || true)
    while IFS=: read -r n text; do
      [[ "$text" == *'integration-batch.sh accepts-lane'* ]] ||
        fail "$f:$n names a lane-proof landing without 'integration-batch.sh accepts-lane': ${text:0:120}"
    done < <(grep -nE 'gate-lane|ci-gates\.sh["'"'"'`]?[[:space:]]+lane[[:space:]]+--evidence' "$f" || true)
  done
  local agents="$root/AGENTS.md"
  grep -E '[Ll]and a code change.*package job' "$agents" | grep -Eqv '([Nn]ever|[Nn]ot) land a (code|docs)' ||
    fail "$agents:1 does not name the package job landing for a code change"
  grep -E '[Ll]and a docs-only change' "$agents" | grep -Eqv '([Nn]ever|[Nn]ot) land a (code|docs)' && grep -qF 'principal-guard.sh advance' "$agents" ||
    fail "$agents:1 does not name the 'principal-guard.sh advance' landing for a docs-only change"
  return "$bad"
}

selftest() {
  # T is global: the EXIT trap reads it after selftest returns.
  T=$(mktemp -d)
  trap 'rm -rf "$T"' EXIT
  fixture() {
    rm -rf "$T/r"
    local f
    for f in docs/engineering-strategy.md docs/technical/ci-strategy.md "${instruction_files[@]}"; do
      mkdir -p "$T/r/$(dirname "$f")"
      cp "$here/$f" "$T/r/$f"
    done
    # The fixture starts with every row `planned`, so the cases do not depend on what has landed.
    sed -i -E '/^\| /s/\| in force +\|$/| planned |/' "$T/r/docs/technical/ci-strategy.md"
  }
  fixture
  check "$T/r" || { echo "check-ci-strategy selftest: FAIL: the real files fail" >&2; exit 1; }
  local cases=0
  # expect_fail NAME PATTERN: the check fails, and its message holds PATTERN (the file and line it names).
  expect_fail() {
    local out
    if out=$(check "$T/r" 2>&1); then
      echo "check-ci-strategy selftest: FAIL: '$1' passed" >&2; exit 1
    fi
    grep -qE -- "$2" <<<"$out" || {
      echo "check-ci-strategy selftest: FAIL: '$1' did not name $2: $out" >&2; exit 1
    }
    cases=$((cases + 1))
    fixture
  }
  expect_pass() {
    check "$T/r" || { echo "check-ci-strategy selftest: FAIL: '$1' failed" >&2; exit 1; }
    cases=$((cases + 1))
    fixture
  }
  local strategy="$T/r/docs/engineering-strategy.md" plan="$T/r/docs/technical/ci-strategy.md"
  local agents="$T/r/AGENTS.md"

  # Defeat run: the record of 21 December 2026 removed.
  sed -i '/^### CI plan, decided 21 December 2026$/,/^### Lead with/{/^### Lead with/!d}' "$strategy"
  expect_fail "no record" 'engineering-strategy.md:[0-9]+ section 4 holds no record'
  sed -i '/^### CI plan, decided/,/^### Lead with/ s/for a docs change\./for documents./' "$strategy"
  expect_fail "record without the owner's words" 'engineering-strategy.md:[0-9]+ the record does not hold'
  sed -i 's/This settles the open conflict/This notes the open conflict/' "$strategy"
  expect_fail "conflict not settled" 'engineering-strategy.md:[0-9]+ the record does not say'
  sed -i 's/^## Failed-only reruns$/## Reruns/' "$plan"
  expect_fail "missing heading" "ci-strategy.md:1 has no heading 'Failed-only reruns'"
  # Defeat run: the key order of the gate-lane line changed.
  sed -i 's/^gate-lane <pass|fail> lane=<docs|code> sha=<sha> tree=<tree>/gate-lane <pass|fail> lane=<docs|code> tree=<tree> sha=<sha>/' "$plan"
  expect_fail "key order" 'ci-strategy.md:[0-9]+ holds another form of the gate-lane line'
  sed -i 's/ci-gates\.sh lane --evidence FILE/ci-gates.sh lane/' "$plan"
  expect_fail "no writer command" "ci-strategy.md:[0-9]+ 'Landing evidence' does not name"
  sed -i '/^| Run ledger/d' "$plan"
  expect_fail "missing row" 'ci-strategy.md:[0-9]+ .*exactly one row for ci-run-ledger-and-waste-report'
  sed -i -E '/^\| Run ledger/ s/\| planned +\|$/| soon |/' "$plan"
  expect_fail "bad state" "ci-strategy.md:[0-9]+ the state of ci-run-ledger-and-waste-report is 'soon'"
  # Defeat run: a row reads `in force` while its script is absent.
  sed -i -E '/^\| Run ledger/ s/\| planned +\|$/| in force |/' "$plan"
  expect_fail "in force, script absent" 'ci-strategy.md:[0-9]+ .*scripts/ci-waste.sh is not on the tree'
  # A switch of an `in force` row must be read by the script the row names for it.
  mkdir -p "$T/r/scripts"
  sed -i -E '/^\| Run ledger/ s/\| planned +\|$/| in force |/' "$plan"
  : >"$T/r/scripts/ci-waste.sh"
  printf '# ${CI_LEDGER} in a comment\n' >"$T/r/scripts/ci-gates.sh"
  expect_fail "switch not read" 'ci-strategy.md:[0-9]+ .*scripts/ci-gates.sh does not read the switch CI_LEDGER'
  mkdir -p "$T/r/scripts"
  sed -i -E '/^\| Run ledger/ s/\| planned +\|$/| in force |/' "$plan"
  : >"$T/r/scripts/ci-waste.sh"
  printf '[ "${CI_LEDGER:-on}" = off ] || record\n' >"$T/r/scripts/ci-gates.sh"
  expect_pass "in force with its script and switch"

  # A switch cell that names no script, and a switch only in a trailing comment.
  mkdir -p "$T/r/scripts"
  sed -i -E '/^\| Run ledger/ { s/\| planned +\|$/| in force |/; s/`CI_LEDGER` in `scripts\/ci-gates.sh`/`CI_LEDGER`/ }' "$plan"
  : >"$T/r/scripts/ci-waste.sh"
  expect_fail "switch with no script" 'ci-strategy.md:[0-9]+ .*a switch is not written as'
  mkdir -p "$T/r/scripts"
  sed -i -E '/^\| Run ledger/ s/\| planned +\|$/| in force |/' "$plan"
  : >"$T/r/scripts/ci-waste.sh"
  echo 'record # ${CI_LEDGER}' >"$T/r/scripts/ci-gates.sh"
  expect_fail "switch in a trailing comment" 'ci-strategy.md:[0-9]+ .*does not read the switch CI_LEDGER'

  sed -i 's/owner decision of 25 October 2026/owner decision/' "$plan"
  expect_fail "no 25 October decision" "ci-strategy.md:[0-9]+ 'No nightly run' does not name"
  # Defeat run: a nightly run added.
  printf '\nThen run the nightly full run.\n' >>"$plan"
  expect_fail "nightly in the plan" "ci-strategy.md:$(($(wc -l <"$here/docs/technical/ci-strategy.md") + 2)) tells"
  printf '\nSchedule a scheduled full run each week.\n' >>"$strategy"
  expect_fail "scheduled run in the strategy" 'engineering-strategy.md:[0-9]+ tells'

  local line
  for line in 'Run the full suite nightly.' 'Run a full run every night.' 'Schedule a weekly full run.' \
    'Run the full gates nightly.' 'Run a scheduled full gate.' $'Run the nightly\nfull run.'; do
    printf '\n%s\n' "$line" >>"$plan"
    expect_fail "nightly: $line" 'ci-strategy.md:[0-9]+ tells'
  done

  # Defeat run: the package job sentence for a docs-only change back in AGENTS.md.
  echo '- After review, run one package job for a docs-only change.' >>"$agents"
  expect_fail "package job on docs-only" 'AGENTS.md:[0-9]+ tells a reader to run software CI'
  local f
  for f in "${instruction_files[@]}"; do
    echo 'For a docs-only change, run `cargo test --workspace`.' >>"$T/r/$f"
    expect_fail "cargo test on docs-only in $f" "$f:[0-9]+ tells a reader to run software CI"
  done
  echo 'On a change to documents only, run `scripts/gate-packages.sh`.' >>"$agents"
  expect_fail "gate-packages on documents only" 'AGENTS.md:[0-9]+ tells a reader to run software CI'
  for line in $'For a docs-only change,\n  run `cargo test`.' 'For a docs change, run `cargo test`.' \
    'For a docs-only change, do not skip `cargo test`.'; do
    printf '\n%s\n' "$line" >>"$agents"
    expect_fail "docs-only: $line" 'AGENTS.md:[0-9]+ tells a reader to run software CI'
  done
  printf '\nFor a docs-only change, never run `cargo test`.\n' >>"$agents"
  expect_pass "a forbidding sentence"
  # Defeat run: a lane-proof landing with no probe on the line.
  echo '- Write the proof with `bash scripts/ci-gates.sh lane --evidence <file>`.' >>"$agents"
  expect_fail "lane landing without probe" 'AGENTS.md:[0-9]+ names a lane-proof landing'
  echo '- Run `bash scripts/ci-gates.sh lane` before every commit.' >>"$agents"
  expect_pass "the lane before a commit"
  echo 'Record a gate-lane line.' >>"$T/r/ctl/AGENTS.md"
  expect_fail "gate-lane without probe" 'ctl/AGENTS.md:[0-9]+ names a lane-proof landing'
  echo '- When `integration-batch.sh accepts-lane` exits 0, land on a `gate-lane` line.' >>"$agents"
  expect_pass "lane landing behind the probe"
  sed -i 's/Land a code change/Land a change/' "$agents"
  expect_fail "no package job landing" 'AGENTS.md:1 does not name the package job landing'
  sed -i 's/principal-guard\.sh advance/principal-guard.sh sync/g' "$agents"
  expect_fail "no fast-forward landing" "AGENTS.md:1 does not name the 'principal-guard.sh advance'"
  echo "check-ci-strategy selftest: ok ($cases cases)"
}

if [ "${1:-}" = --selftest ]; then
  selftest
else
  check "${1:-$here}"
  echo "check-ci-strategy: ok"
fi
