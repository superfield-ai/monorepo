#!/usr/bin/env bash
# Defeat runs for cross-run and cross-project visibility (`ci-docker-test-lane`
# order (c)). Each defeat edits crates/flowd/src/docker_api/ownership.rs,
# runs the named tests, requires every one to FAIL, and restores by copy.
# The docker-gated tests need this host's docker and alpine:3.
set -u
cd "$(git rev-parse --show-toplevel)"
F=crates/flowd/src/docker_api/ownership.rs
export CARGO_BUILD_JOBS=2
INJECT='        .push(Value::String(format!("{LABEL_RUN}={run_id}")));'
NO_INJECT='        .push(Value::String(String::new())); let _ = run_id;'
FILTER='    let keep = |v: &Value| is_owned(kind, v, run_id);'
NO_FILTER='    let keep = |_: &Value| true;'
OWNED='    if !is_owned(kind, &found, &scope.run_id) {'
NO_OWNED='    if false && !is_owned(kind, &found, &scope.run_id) {'
defeat() {
  local name=$1; shift
  local tests=$1; shift
  cp "$F" "$F.defeat-bak"
  python3 - "$F" "$@" <<'EOF'
import sys
p, *pairs = sys.argv[1:]
s = open(p).read()
for a, b in zip(pairs[::2], pairs[1::2]):
    assert a in s, a
    s = s.replace(a, b, 1)
open(p, "w").write(s)
EOF
  echo "defeat: $name"
  for t in $tests; do
    if nice cargo test -p forge-flowd --lib "docker_api::ownership_tests::$t" -- --test-threads=1 2>&1 \
        | grep -q 'test result: FAILED'; then
      echo "  BITES  $t"
    else
      echo "  MISSES $t"
    fi
  done
  cp "$F.defeat-bak" "$F" && rm "$F.defeat-bak"
}
defeat "no run label injected into list filters" list_filters_carry_the_run_label "$INJECT" "$NO_INJECT"
defeat "list response not filtered" list_responses_drop_foreign_entries "$FILTER" "$NO_FILTER"
defeat "both list layers off" \
  "a_run_sees_and_touches_only_its_own_containers a_run_sees_only_its_own_volumes_and_networks" \
  "$INJECT" "$NO_INJECT" "$FILTER" "$NO_FILTER"
defeat "no ownership check on references" \
  "a_run_sees_and_touches_only_its_own_containers a_run_sees_only_its_own_volumes_and_networks" \
  "$OWNED" "$NO_OWNED"
