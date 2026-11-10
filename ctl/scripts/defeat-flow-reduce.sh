#!/usr/bin/env bash
# Defeat runs for `flow-model-reduce-and-event-log`. Each defeat edits one guard,
# runs the tests that name it, requires them to FAIL by an assertion (a build
# error is not a bite), and restores the file by copy. Exits 0 only when all
# four defeats bite. Follows scripts/defeat-docker-api-uid.sh.
set -u
cd "$(git rev-parse --show-toplevel)/ctl"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
MISSES=0
BACKUP=""
FILE=""
restore() {
  if [ -n "$BACKUP" ] && [ -f "$BACKUP" ]; then
    cp "$BACKUP" "$FILE" && rm -f "$BACKUP"
  fi
}
trap restore EXIT

# defeat NAME FILE FROM TO PACKAGE TEST_FILTER
defeat() {
  local name=$1 from=$2 old=$3 new=$4 pkg=$5 filter=$6 out
  FILE=$from
  BACKUP="$FILE.defeat-bak"
  cp "$FILE" "$BACKUP"
  echo "defeat: $name"
  if ! python3 - "$FILE" "$old" "$new" <<'PY'
import sys
path, old, new = sys.argv[1:]
s = open(path).read()
if old not in s:
    sys.exit("anchor not found: " + old)
open(path, "w").write(s.replace(old, new, 1))
PY
  then
    echo "  MISSES (the guard to defeat is gone)"
    MISSES=$((MISSES + 1))
    restore
    return
  fi
  out=$(nice cargo test -p "$pkg" --lib "$filter" 2>&1)
  if echo "$out" | grep -q 'could not compile\|^error\['; then
    echo "  MISSES (the defeat did not build)"
    MISSES=$((MISSES + 1))
  elif echo "$out" | grep -q 'test result: FAILED'; then
    echo "  BITES  $filter"
  else
    echo "  MISSES $filter"
    MISSES=$((MISSES + 1))
  fi
  restore
  BACKUP=""
}

defeat "budget check removed from reduce" \
  ../crates/flow-model/src/reduce.rs \
  '&& !budget_open(state)' \
  '&& false && !budget_open(state)' \
  forge-flow-model reduce::budget

defeat "Refused treated as Failure in Retry" \
  ../crates/flow-model/src/reduce.rs \
  'let concluded_failure = matches!(conclusion, StepConclusion::Failure);' \
  'let concluded_failure = conclusion.is_failure();' \
  forge-flow-model reduce::retry

defeat "fold skipping one event kind" \
  ../crates/flow-model/src/event_log.rs \
  '// fold-anchor' \
  'if matches!(&record.entry, Entry::Event(Event::StepFinished { .. })) { continue; }' \
  forge-flow-model fold_equals_state

defeat "flow_advance_on with its own routing and a changed default rule" \
  crates/core/src/db.rs \
  '// defeat-anchor: flow-advance-result' \
  'let mut reduced = reduced; if !reduced.flow.done && !flow.is_scheduled() && step.default.is_some() && step.branches.is_empty() { reduced.flow.done = true; }' \
  forge-core the_ledger_and_a_direct_reduce_agree

if [ "$MISSES" -ne 0 ]; then
  echo "$MISSES defeat(s) did not bite"
  exit 1
fi
echo "all four defeats bite"
