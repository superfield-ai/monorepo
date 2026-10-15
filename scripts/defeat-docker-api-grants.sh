#!/usr/bin/env bash
# Defeat runs for `project:` on capability grants (`ci-docker-test-lane`).
# Each defeat edits crates/flowd/src/capability.rs, runs the named tests,
# requires each to FAIL, and restores the file by copy.
set -u
cd "$(git rev-parse --show-toplevel)"
export CARGO_BUILD_JOBS=2
F=crates/flowd/src/capability.rs
defeat() {
  local name=$1 tests=$2 from=$3 to=$4
  cp "$F" "$F.defeat-bak"
  python3 - "$F" "$from" "$to" <<'PY'
import sys
p, a, b = sys.argv[1:]
s = open(p).read()
assert a in s, a
open(p, "w").write(s.replace(a, b, 1))
PY
  echo "defeat: $name"
  for t in $tests; do
    if nice cargo test -p forge-flowd --lib "capability_project_tests::$t" 2>&1 | grep -q 'test result: FAILED'; then
      echo "  BITES  $t"
    else
      echo "  MISSES $t"
    fi
  done
  cp "$F.defeat-bak" "$F" && rm "$F.defeat-bak"
}
defeat "grant project ignored" a_grant_naming_ctl_reaches_ctl_and_refuses_monorepo_by_name \
  '&& (self.project.is_empty() || self.project == project)' '&& !project.is_empty() || project.is_empty()'
defeat "docker_api grant without a project accepted" a_docker_api_grant_without_a_project_is_refused_at_load \
  'if g.capability == ContainerCapability::DockerApi && g.project.is_empty() {' 'if false && g.project.is_empty() {'
