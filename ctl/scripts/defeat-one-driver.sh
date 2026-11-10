#!/usr/bin/env bash
# Defeat runs for `workctl-loops-on-the-flow-driver`. Each defeat breaks one
# guarantee, runs the tests of workctl/src/tests/one_driver.rs, and requires the
# tests it names to FAIL by an assertion (a build error is not a bite). The file
# is restored by copy. Exits 0 only when every defeat bites. Follows
# scripts/defeat-flow-reduce.sh.
#
#   1. The feature-bound path goes back to the loop that calls flow_advance
#      directly (run_flow_auto_with_feature as it was before the change, from
#      BASE). The budget, spin-check, spend and one-advance-site tests must fail.
#   2. The row store stops seeding the driver, so a recorded execution starts
#      over: the steps it already ran are advanced a second time. The in-flight
#      tests must fail.
set -u
cd "$(git rev-parse --show-toplevel)/ctl"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
BASE=${DEFEAT_BASE:-36c30387}
MISSES=0
BACKUP=""
FILE=""
restore() {
  if [ -n "$BACKUP" ] && [ -f "$BACKUP" ]; then
    cp "$BACKUP" "$FILE" && rm -f "$BACKUP"
  fi
}
trap restore EXIT

# run_defeat NAME FILE "TEST TEST ..." — FILE has already been changed.
run_defeat() {
  local name=$1 tests=$2 out missed=0 t
  echo "defeat: $name"
  out=$(nice cargo test -p workctl one_driver 2>&1)
  if echo "$out" | grep -q 'could not compile\|^error\['; then
    echo "  MISSES (the defeat did not build)"
    MISSES=$((MISSES + 1))
    return
  fi
  for t in $tests; do
    if echo "$out" | grep -q "$t ... FAILED"; then
      echo "  BITES  $t"
    else
      echo "  MISSES $t"
      missed=1
    fi
  done
  [ "$missed" -eq 0 ] || MISSES=$((MISSES + 1))
}

FILE=workctl/src/feature_flow.rs
BACKUP="$FILE.defeat-bak"
cp "$FILE" "$BACKUP"
git show "$BASE:ctl/$FILE" > "$FILE"
run_defeat "the feature-bound path calls flow_advance directly" \
  "work_halts_an_execution_that_has_spent_its_token_budget work_runs_the_spin_check_and_halts_a_stalled_execution work_records_the_spend_of_every_prompt_step_and_none_for_a_run_step flow_auto_work_and_the_batch_advance_only_through_the_driver"
restore
BACKUP=""

FILE=workctl/src/drive.rs
BACKUP="$FILE.defeat-bak"
cp "$FILE" "$BACKUP"
python3 - "$FILE" <<'PY'
import sys
path = sys.argv[1]
s = open(path).read()
old = "    fn seed(&mut self) -> Option<ExecState> {\n"
if old not in s:
    sys.exit("anchor not found")
open(path, "w").write(s.replace(old, old + "        if self.s.calls.get() < u32::MAX {\n            return None;\n        }\n", 1))
PY
run_defeat "a recorded execution is started over instead of resumed" \
  "an_execution_recorded_before_the_driver_finishes_exactly_once_on_it flow_auto_resumes_an_old_record_at_the_step_it_stands_on"
restore
BACKUP=""

if [ "$MISSES" -ne 0 ]; then
  echo "$MISSES defeat(s) did not bite"
  exit 1
fi
echo "all defeats bite"
