#!/usr/bin/env bash
# Defeat runs for the uid rule (`ci-docker-test-lane` order (b)). Each defeat
# edits crates/sandbox/src/backend.rs, runs the two uid-recording tests with
# FORGE_DOCKER_API_CHILD=65534:65534 against this host's docker, requires
# both to FAIL, and restores the file by copy. Docker-gated tests: on a host
# without docker they skip, and this script reports MISSES.
set -u
cd "$(git rev-parse --show-toplevel)"
F=crates/sandbox/src/backend.rs
export CARGO_BUILD_JOBS=2 FORGE_DOCKER_API_CHILD=65534:65534
run_both() {
  local bites=0
  for spec in "forge-flowd a_flowd_run_reports_its_backend_and_uid" \
              "forge-ci a_declared_docker_run_is_read_only_and_records_its_uid"; do
    set -- $spec
    if nice cargo test -p "$1" --lib "$2" -q 2>&1 | grep -q 'test result: FAILED'; then
      echo "  BITES  $2"; bites=$((bites+1))
    else
      echo "  MISSES $2"
    fi
  done
}
defeat() {
  local name=$1 from=$2 to=$3
  cp "$F" "$F.defeat-bak"
  python3 - "$F" "$from" "$to" <<'EOF'
import sys
p, a, b = sys.argv[1:]
s = open(p).read()
assert a in s, a
open(p, "w").write(s.replace(a, b, 1))
EOF
  echo "defeat: $name"
  run_both
  cp "$F.defeat-bak" "$F" && rm "$F.defeat-bak"
}
# The argv keeps the workspace owner's uid, while the record says 65534.
defeat "argv not rewritten, record says 65534" \
  'argv[at + 1] = format!("{child_uid}:{child_gid}");' \
  'let _ = at;'
# The env is ignored: argv and record both name the workspace owner.
defeat "child env ignored" \
  'let (uid, gid) = match docker_api_child()? {' \
  'let (uid, gid) = match None::<(u32, u32)> {'
