#!/usr/bin/env bash
# Defeat runs for network reachability (`ci-docker-test-lane` order (d)).
# Each defeat edits crates/flowd/src/docker_api/create_policy.rs, runs the
# named tests, requires each to FAIL, and restores by copy. The
# docker-gated test needs this host's docker and alpine:3.
set -u
cd "$(git rev-parse --show-toplevel)"
F=crates/flowd/src/docker_api/create_policy.rs
export CARGO_BUILD_JOBS=2
defeat() {
  local name=$1 tests=$2 from=$3 to=$4
  cp "$F" "$F.defeat-bak"
  python3 - "$F" "$from" "$to" <<'EOF'
import sys
p, a, b = sys.argv[1:]
s = open(p).read()
assert a in s, a
open(p, "w").write(s.replace(a, b, 1))
EOF
  echo "defeat: $name"
  for t in $tests; do
    if nice cargo test -p forge-flowd --lib "docker_api::run_network_tests::$t" -- --test-threads=1 2>&1 \
        | grep -q 'test result: FAILED'; then
      echo "  BITES  $t"
    else
      echo "  MISSES $t"
    fi
  done
  cp "$F.defeat-bak" "$F" && rm "$F.defeat-bak"
}
BOTH="an_internal_network_gets_an_isolated_gateway_and_no_ipv6 the_job_and_a_child_reach_nothing_on_the_host"
defeat "internal network without the isolated gateway" "$BOTH" \
  '        serde_json::json!({ ISOLATED_GATEWAY_OPTION: "isolated" }),' \
  '        serde_json::json!({}),'
defeat "network not forced internal" "$BOTH" \
  '    out.insert("Internal".into(), Value::Bool(true));' \
  '    out.insert("Internal".into(), Value::Bool(body.get("Internal").and_then(Value::as_bool) == Some(true)));'
R=crates/flowd/src/docker_api/run_network.rs
cp "$R" "$R.defeat-bak"
python3 - "$R" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read()
a = "    let Some(problem) = problem else {"
assert a in s
open(p, "w").write(s.replace(a, "    let problem: Option<String> = problem.and(None);\n" + a, 1))
PY
echo "defeat: an unisolated network is not verified"
if nice cargo test -p forge-flowd --lib docker_api::run_network_tests::a_network_the_daemon_did_not_isolate -- --test-threads=1 2>&1 | grep -q 'test result: FAILED'; then
  echo "  BITES  a_network_the_daemon_did_not_isolate_is_refused_and_removed"
else
  echo "  MISSES a_network_the_daemon_did_not_isolate_is_refused_and_removed"
fi
cp "$R.defeat-bak" "$R" && rm "$R.defeat-bak"
cp "$R" "$R.defeat-bak"
python3 - "$R" <<'PY'
import sys
p = sys.argv[1]
s = open(p).read()
a = "        Some(m) if m >= MIN_DOCKER_MAJOR => Ok(()),"
assert a in s
open(p, "w").write(s.replace(a, "        Some(_) => Ok(()),", 1))
PY
echo "defeat: any parseable daemon version accepted"
if nice cargo test -p forge-flowd --lib docker_api::run_network_tests::the_daemon_version_check -- --test-threads=1 2>&1 | grep -q 'test result: FAILED'; then
  echo "  BITES  the_daemon_version_check_refuses_docker_before_28"
else
  echo "  MISSES the_daemon_version_check_refuses_docker_before_28"
fi
cp "$R.defeat-bak" "$R" && rm "$R.defeat-bak"
