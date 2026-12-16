#!/usr/bin/env bash
# Required grant-host CI job for the fastenv native-service profile.
# Runs the native-service conformance catalog and the grant-host record-profile
# test. Fails loudly when the grant launcher or delegated cgroup is absent.
# Prereqs: FASTENV_HOST_GRANT=1, fastenv-ns installed at the grant path with its
# AppArmor profile, and a cgroup v2 subtree delegated to the test uid.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

if [ "${FASTENV_HOST_GRANT:-}" != "1" ]; then
  echo "ci-fastenv-native-service-profile: FASTENV_HOST_GRANT=1 is required (this is a required grant-host CI job)" >&2
  exit 2
fi

# Preflight: fail loudly with named missing prerequisites before running tests.
if ! command -v fastenv >/dev/null 2>&1; then
  # fastenv binary is built by the test harness; probe the installed launcher directly.
  :
fi

launcher="${FASTENV_GRANT_LAUNCHER:-/usr/local/libexec/fastenv/fastenv-ns}"
if [ ! -x "$launcher" ]; then
  echo "ci-fastenv-native-service-profile: missing grant launcher: $launcher" >&2
  exit 2
fi

# Delegated cgroup v2 subtree is required for the throwaway server / jobs.
if [ ! -r /sys/fs/cgroup/cgroup.controllers ]; then
  echo "ci-fastenv-native-service-profile: missing delegated cgroup v2 (/sys/fs/cgroup/cgroup.controllers)" >&2
  exit 2
fi
# Require a writable delegated subtree for the current uid (user slice or direct).
cg_probe_ok=0
for base in /sys/fs/cgroup/user.slice/user-$(id -u).slice /sys/fs/cgroup; do
  if [ -d "$base" ] && [ -w "$base/cgroup.procs" ] && [ -w "$base/cgroup.subtree_control" ]; then
    cg_probe_ok=1
    break
  fi
done
if [ "$cg_probe_ok" -ne 1 ]; then
  echo "ci-fastenv-native-service-profile: missing delegated cgroup v2 subtree for uid $(id -u) (need writable cgroup.procs+cgroup.subtree_control)" >&2
  exit 2
fi

run_test() {
  local name="$1"; shift
  local log
  log=$(mktemp)
  echo "==> $name" >&2
  set +e
  "$@" 2>&1 | tee "$log"
  local status=${PIPESTATUS[0]}
  set -e
  if [ "$status" -ne 0 ]; then
    echo "ci-fastenv-native-service-profile: FAIL $name (exit $status)" >&2
    rm -f "$log"
    return "$status"
  fi
  # Require evidence the test actually executed (not silently filtered/skipped).
  local count
  count=$(grep -E '^test .* \.\.\. ok$|^test result: ok\. [1-9][0-9]* passed' "$log" | wc -l | tr -d ' ')
  local passed
  passed=$(grep -E '^test result: ok\.' "$log" | sed -n 's/.*ok\. \([0-9][0-9]*\) passed.*/\1/p' | tail -1)
  if [ -z "$passed" ] || [ "$passed" -lt 1 ]; then
    echo "ci-fastenv-native-service-profile: $name reported no executed tests" >&2
    rm -f "$log"
    return 1
  fi
  if grep -q 'not run:' "$log"; then
    echo "ci-fastenv-native-service-profile: $name reported a skip ('not run:') on a grant-host job" >&2
    rm -f "$log"
    return 1
  fi
  echo "ci-fastenv-native-service-profile: PASS $name ($passed passed)" >&2
  rm -f "$log"
}

run_test "native_conformance catalog (grant tier)" \
  cargo test -p fastenv --test native_conformance \
    native_provider_runs_the_native_service_catalog_at_grant_tier_where_the_host_allows \
    -- --exact --nocapture

run_test "record_profile grant-host" \
  cargo test -p fastenv --test record_profile \
    grant_host_record_profile_from_a_copy_outside_the_checkout_records_a_run_serve_accepts \
    -- --exact --nocapture

echo "ci-fastenv-native-service-profile: ok" >&2
