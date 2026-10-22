#!/usr/bin/env bash
# Defeat runs for flowd's wiring of a docker_api run (`ci-docker-test-lane`
# item 4). Each defeat edits one file, runs the named tests, requires each
# to FAIL, and restores the file by copy. The flowd tests need this host's
# docker (28 or later), alpine:3 and docker:27-cli.
set -u
cd "$(git rev-parse --show-toplevel)"
export CARGO_BUILD_JOBS=2
defeat() {
  local name=$1 file=$2 cargo_args=$3 tests=$4; shift 4
  cp "$file" "$file.defeat-bak"
  python3 - "$file" "$@" <<'EOF'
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
    # shellcheck disable=SC2086
    if timeout 900 nice cargo test $cargo_args "$t" 2>&1 | grep -q 'test result: FAILED'; then
      echo "  BITES  $t"
    else
      echo "  MISSES $t"
    fi
  done
  cp "$file.defeat-bak" "$file" && rm "$file.defeat-bak"
}
FL="-p forge-flowd --lib"
defeat "socket not mounted into the job" crates/flowd/src/docker_api/wiring.rs "$FL" \
  server::docker_api_tests::a_docker_api_job_reaches_docker_only_through_its_proxy \
  'format!("{}:{JOB_SOCKET}:ro", proxy.socket().display()),' \
  'format!("{}:/forge/elsewhere.sock:ro", proxy.socket().display()),'
defeat "no teardown after the job exits" crates/flowd/src/server.rs "$FL" \
  server::docker_api_tests::a_killed_docker_api_job_leaves_nothing_behind \
  'let docker_api_report = docker_api_run.map(|run| run.finish());' \
  'let docker_api_report: Option<crate::docker_api::RunReport> = { std::mem::forget(docker_api_run); None };'
defeat "no run summary lines" crates/flowd/src/server.rs "$FL" \
  server::docker_api_tests::a_docker_api_job_reaches_docker_only_through_its_proxy \
  'for line in crate::docker_api::wiring::summary_lines(report) {' \
  'for line in crate::docker_api::wiring::summary_lines(report).into_iter().take(0) {'
defeat "a granted job's run network as a second --network (the egress network dropped)" crates/flowd/src/docker_api/wiring.rs "$FL" \
  docker_api::job_networks_tests::a_granted_job_on_the_default_bridge_reaches_its_proxy_and_its_run_network \
  '    let connect = vec![run_network.to_string()];
    forge_sandbox::check_connectable(&forge_sandbox::effective_network(sandbox), &connect)?;
    Ok(connect)' \
  '    sandbox.docker_args.push("--network".to_string());
    sandbox.docker_args.push(run_network.to_string());
    Ok(Vec::new())'
# "the lane lists nothing" used to be a defeat here, over ctl's own
# ci/not-run-in-ci.sh. `ctl-import-ci-lane` folded that list into the
# monorepo's gate, so its defeat run is now `DEFEAT=1 bash
# ci/not-run-in-ci-selftest.sh` at the repository root.
defeat "the volume sweep takes a live run's volume" crates/sandbox/src/volumes.rs "-p forge-sandbox --lib" \
  real_docker_sweep_reclaims_owned_and_spares_unlabeled_volumes \
  '    let ids = without_live_run_volumes(ids);
' ''
