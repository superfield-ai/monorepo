#!/usr/bin/env bash
# Defeat runs for the docker API proxy server, teardown and quotas
# (`ci-docker-test-lane` items 1-3). Each defeat edits
# crates/flowd/src/docker_api/server.rs, runs the named tests, requires each
# to FAIL, and restores the file by copy. The tests need this host's docker
# (28 or later) and alpine:3.
set -u
cd "$(git rev-parse --show-toplevel)"
export CARGO_BUILD_JOBS=2
F=crates/flowd/src/docker_api/server.rs
defeat() {
  local name=$1 tests=$2; shift 2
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
    if timeout 600 nice cargo test -p forge-flowd --lib "docker_api::server_tests::$t" 2>&1 \
        | grep -q 'test result: FAILED'; then
      echo "  BITES  $t"
    else
      echo "  MISSES $t"
    fi
  done
  cp "$F.defeat-bak" "$F" && rm "$F.defeat-bak"
}
defeat "socket directory open to every uid" another_local_uid_cannot_reach_the_socket \
  'from_mode(0o700))' 'from_mode(0o755))'
defeat "no SO_PEERCRED check" a_peer_with_another_uid_is_not_served \
  'if peer.as_ref().map(|p| p.uid).ok() != Some(shared.job_uid) {' 'if peer.is_err() {'
defeat "unlisted endpoints forwarded" everything_off_the_allowlist_is_refused_by_name \
  '        _ => Err(refusal(
            "endpoint",' '        _ if { raw(conn, m, format!("{path}{}", encode_query(&req.query)), Some(&req.body), false); true } => Ok(()),
        _ => Err(refusal(
            "endpoint",'
defeat "/info forwarded instead of the stub" everything_off_the_allowlist_is_refused_by_name \
  '        ("GET", ["info"]) => {' '        ("GET", ["info"]) if { raw(conn, m, "/info".into(), None, false); true } => Ok(()),
        ("GET", ["info"]) => {'
defeat "no isolation check after a job network create" \
  a_job_network_the_daemon_did_not_isolate_is_refused_and_removed \
  '            verify_isolated(&shared.engine, &name)' '            Ok::<(), String>(())'
defeat "teardown removes nothing" teardown_removes_everything_when_the_job_is_killed \
  '        let leaked = remove_run_objects(&shared.engine, &format!("{LABEL_RUN}={run}"));' \
  '        let leaked: Vec<String> = { let _ = &run; Vec::new() };'
defeat "reconcile not scoped by flowd instance" \
  reconcile_sweeps_a_dead_flowds_objects_and_spares_another_flowds \
  '"label": ["forge.owned=1", format!("{}={flowd_instance}", super::LABEL_FLOWD)]' \
  '"label": ["forge.owned=1"], "x": [flowd_instance]'
defeat "no quotas" quotas_hold_and_peaks_are_recorded \
  '    if used >= cap {' '    if used >= cap && cap == usize::MAX {'
