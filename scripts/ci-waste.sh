#!/usr/bin/env bash
# scripts/ci-waste.sh — the ledger of every gate run, and the report of where the CI minutes went
# (ci-run-ledger-and-waste-report, docs/technical/ci-strategy.md "Measuring waste").
#
#   bash scripts/ci-waste.sh report [--ledger FILE] [--since YYYY-MM-DD]
#   bash scripts/ci-waste.sh start (--job JOB | --command CMD) [--tree TREE]
#   bash scripts/ci-waste.sh append CONTEXT STATUS [FILE]
#
# The ledger is ~/tmp/monorepo-ci-ledger/ledger.tsv, or CI_LEDGER_FILE. It is append-only: nothing rewrites or removes a
# line. No gate reads it. CI_LEDGER=off appends nothing. A line is one check of one run, with nine tab-separated fields:
#   time     when the check ended, in UTC
#   tree     the tree id, uncommitted and untracked files included, as scripts/ci-image-hand-run.sh computes it
#   sha      HEAD when the run started
#   lane     docs or code, as scripts/ci-scope.sh says; unknown on a tree without that script
#   job      the mode of scripts/ci-gates.sh, or packages for every run scripts/gate-packages.sh starts
#   check    the step's name, or the label and the packages of a package run
#   seconds  how long it ran; 0 for a check that did not run
#   how      ran, reused (a proof stood in for it) or not-run (it was refused before it started)
#   result   ok, fail, refused, empty (no test ran), killed (cut off before it ended) or void (the tree or HEAD changed
#            during the run). Only ok is a pass.
#
# The gate scripts call `start` before a run and `append` after it.
#   start   prints the run's context: tree, sha, lane and job. It prints nothing when the run is not recorded: under
#           CI_LEDGER=off, and inside a container or a forgectl CI run, whose home is not this host's, unless
#           CI_LEDGER_FILE is set. CI_LEDGER_JOB names the job in place of --job and --command.
#   append  reads the `::forge-gate::` step markers of the run from FILE or stdin, and appends one line per step that
#           ended. A step that started and never ended is killed. A run that started no step leaves one line, for the
#           check `gate run`. STATUS is the run's exit code, `cut` for a run that did not reach its end, `void`, or
#           `done` when the caller itself has checked that the tree did not change.
# Appends take a lock on the ledger. An append that fails prints one warning on stderr and exits 0, so it never changes
# the result of a gate. Self-test: tests/ci-waste-selftest.sh.
set -uo pipefail

usage() {
  sed -n '5,7s/^# *//p' "$0" >&2
  exit 2
}

ledger_file() { printf '%s' "${CI_LEDGER_FILE:-$HOME/tmp/monorepo-ci-ledger/ledger.tsv}"; }

# The tree id scripts/ci-image-hand-run.sh puts in its proofs: the worktree through a temporary index. Prints nothing
# when git cannot say.
tree_id() (
  mkdir -p "$HOME/tmp" && idx=$(mktemp -u "$HOME/tmp/ci-ledger-index.XXXXXX") || return 0
  trap 'rm -f "$idx" "$idx.lock"' EXIT
  cd "$(git rev-parse --show-toplevel)" && src=$(git rev-parse --path-format=absolute --git-path index) || return 0
  if [ -f "$src" ]; then cp -p "$src" "$idx" || return 0; fi
  GIT_INDEX_FILE=$idx git add -A . >/dev/null && GIT_INDEX_FILE=$idx git write-tree
) 2>/dev/null

start() {
  local job="" command="" tree="" sha lane=unknown scope
  while [ $# -ge 2 ]; do
    case "$1" in
      --job) job=$2 ;;
      --command) command=$2 ;;
      --tree) tree=$2 ;;
      *) usage ;;
    esac
    shift 2
  done
  [ $# -eq 0 ] || usage
  [ "${CI_LEDGER:-on}" != off ] || return 0
  if [ -z "${CI_LEDGER_FILE:-}" ] && { [ -e /.dockerenv ] || [ -n "${FORGECTL_CI_REPORT:-}" ]; }; then return 0; fi
  [ -n "$tree" ] || tree=$(tree_id)
  sha=$(git rev-parse --verify -q HEAD 2>/dev/null) || sha=unknown
  if [ -f scripts/ci-scope.sh ]; then
    scope=$(bash scripts/ci-scope.sh 2>/dev/null) || scope=""
    case "${scope%%$'\n'*}" in lane=docs) lane=docs ;; lane=code) lane=code ;; esac
  fi
  if [ -z "$job" ]; then
    [[ "$command" =~ ci-gates\.sh\ +([a-z][a-z-]*) ]] && job=${BASH_REMATCH[1]}
    case "$job" in "") job=fast ;; lane) if [ "$lane" = docs ]; then job=docs; else job=fast; fi ;; esac
  fi
  printf '%s\t%s\t%s\t%s\n' "${tree:-unknown}" "$sha" "$lane" "${CI_LEDGER_JOB:-$job}"
}

# rows CONTEXT STATUS: the ledger lines of the markers on stdin.
rows() {
  local context=$1 status=$2 tree sha lane job mark at secs result name
  local judged=0
  if [ "$status" = "done" ]; then judged=1 status=0; fi
  local names=() ats=() all_secs=() results=() open="" opened=0 now how i last
  IFS=$'\t' read -r tree sha lane job <<<"$context"
  while IFS= read -r mark; do
    case "$mark" in
      "::forge-gate:: start "*)
        read -r _ _ opened open <<<"$mark"
        ;;
      "::forge-gate:: end "*)
        read -r _ _ at secs result name <<<"$mark"
        [[ "$at$secs" =~ ^[0-9]+$ ]] && [ -n "$name" ] || continue
        names+=("$name") ats+=("$at") all_secs+=("$secs") results+=("$result")
        open=""
        ;;
      # The last line of a run of scripts/ci-gates.sh that reached its end.
      "ci-gates ("*) [ "$status" = void ] || status=0 ;;
    esac
  done
  printf -v now '%(%s)T' -1
  last=$((${#names[@]} - 1))
  if [ -n "$open" ]; then
    names+=("$open") ats+=("$now") all_secs+=("$((now - opened))") results+=(killed)
  elif [ "$last" -lt 0 ]; then
    [ "$status" != 0 ] || return 0
    result=refused
    [ "$status" != cut ] || result=killed
    names=("gate run") ats=("$now") all_secs=(0) results=("$result")
  else
    # A shell that a signal ends closes its open step with the status of the last command, which can be 0. So a last
    # step that reads ok in a run that never reached its end was cut off.
    case "${results[last]}:$status" in
      ok:0 | fail:0 | *:void) ;;
      ok:*) results[last]=killed ;;
      fail:cut) results[last]=killed ;;
      fail:*) [ "$status" -le 128 ] || results[last]=killed ;;
    esac
  fi
  # A tree that changed during the run was not the tree under test for every step.
  if [ "$judged" = 0 ] && [ "$tree" != unknown ] && [ "$(tree_id)" != "$tree" ]; then status=void; fi
  for i in "${!names[@]}"; do
    result=${results[i]} how=ran secs=${all_secs[i]}
    case "$result" in
      reused) how=reused result=ok ;;
      refused) how=not-run secs=0 ;;
      ok | fail | empty | killed) ;;
      *) result=fail ;;
    esac
    if [ "$status" = void ] && [ "$how" != not-run ]; then result=void; fi
    TZ=UTC printf '%(%Y-%m-%dT%H:%M:%SZ)T\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
      "${ats[i]}" "$tree" "$sha" "$lane" "$job" "${names[i]//$'\t'/ }" "$secs" "$how" "$result"
  done
}

append() {
  [ $# -eq 2 ] || [ $# -eq 3 ] || usage
  [ "${CI_LEDGER:-on}" != off ] && [ -n "$1" ] || return 0
  local file lines why
  file=$(ledger_file)
  lines=$(grep -aE '^(::forge-gate:: (start|end) |ci-gates \()' "${3:--}" 2>/dev/null | rows "$1" "$2")
  [ -n "$lines" ] || return 0
  why=$(write_lines "$file" "$lines" 2>&1) || echo "ci-waste: could not append to $file: ${why##*: }" >&2
  return 0
}

# write_lines FILE LINES: append under the lock. A line that an earlier crash tore keeps its own line.
write_lines() {
  local file=$1
  mkdir -p "$(dirname "$file")" || return 1
  { exec 9>>"$file"; } || return 1
  flock -w 10 9 || { echo "the lock was not free in 10 seconds"; return 1; }
  if [ -s "$file" ] && [ -n "$(tail -c 1 "$file")" ]; then echo >&9; fi
  printf '%s\n' "$2" >&9
}

report() {
  local file since=""
  file=$(ledger_file)
  while [ $# -ge 2 ]; do
    case "$1" in
      --ledger) file=$2 ;;
      --since) since=$2 ;;
      *) usage ;;
    esac
    shift 2
  done
  [ $# -eq 0 ] || usage
  [[ -z "$since" || "$since" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || { echo "ci-waste: --since takes YYYY-MM-DD" >&2; exit 2; }
  python3 -I - "$file" "$since" <<'PY'
import re
import sys

path, since = sys.argv[1:3]
SHAPE = re.compile(
    r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ)\t([0-9a-f]{40,64}|unknown)\t(?:[0-9a-f]{40,64}|unknown)\t(docs|code|unknown)"
    r"\t([^\t]+)\t([^\t]+)\t(\d+)\t(ran|reused|not-run)\t(ok|fail|refused|empty|killed|void)")
lanes, jobs, passed, bad = {}, {}, set(), []
again = packages_on_docs = lines = 0
try:
    ledger = open(path, encoding="utf-8", errors="replace", newline="\n")
except OSError as e:
    sys.exit(f"ci-waste: cannot read {path}: {e.strerror}")
with ledger:
    for number, line in enumerate(ledger, 1):
        m = SHAPE.fullmatch(line.rstrip("\n"))
        if not m:
            bad.append(number)
            continue
        time, tree, lane, job, check, seconds, how, result = m.groups()
        seconds = int(seconds)
        key = (tree, job, check)
        # A pass before --since still makes a later run of the same check a repeat.
        repeat = how == "ran" and key in passed
        if result == "ok" and tree != "unknown":
            passed.add(key)
        if since and time < since:
            continue
        lines += 1
        lanes[lane] = lanes.get(lane, 0) + seconds
        jobs[job] = jobs.get(job, 0) + seconds
        again += seconds if repeat else 0
        packages_on_docs += seconds if how == "ran" and job == "packages" and lane == "docs" else 0


def minutes(seconds):
    return f"{seconds / 60:.1f}"


print(f"ledger: {path} ({lines} lines{', since ' + since if since else ''})")
for title, sums in (("lane", lanes), ("job", jobs)):
    print(f"minutes by {title}:")
    for name in sorted(sums):
        print(f"  {name}: {minutes(sums[name])}")
print(f"minutes on a tree that already had a pass: {minutes(again)}")
print(f"minutes of package jobs on docs-only changes: {minutes(packages_on_docs)}")
print(f"minutes with lane unknown: {minutes(lanes.get('unknown', 0))}")
if bad:
    print("not parsed: line " + ", ".join(map(str, bad)))
    print(f"{len(bad)} line{'' if len(bad) == 1 else 's'} not parsed")
PY
}

case "${1:-}" in
  start | append | report)
    "$@"
    ;;
  -h | --help) sed -n '2,/^set -uo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//' ;;
  *) usage ;;
esac
