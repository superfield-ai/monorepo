#!/usr/bin/env bash
# Defeat runs for the sandboxed end-to-end gate (`ctl-sandboxed-run-e2e-gate`).
#
#   scripts/defeat-sandbox-gate.sh
#
# Each defeat edits one line of the production path, runs the gate's container
# tests, requires each to FAIL, and restores the file by copy. A defeat that
# MISSES is a test that would have let the 22 October 2026 incident through
# again.
#
# Needs this host's docker and egress to index.crates.io, exactly as the gate
# does. Without docker the tests skip, every defeat reports MISSES, and the
# script says so rather than pretending it ran.
set -u
cd "$(git rev-parse --show-toplevel)/ctl" 2>/dev/null || cd "$(git rev-parse --show-toplevel)"
[ -f workctl/tests/e2e_sandbox_run.rs ] || { echo "run this from the ctl checkout" >&2; exit 2; }

if ! docker version >/dev/null 2>&1; then
  echo "docker is not usable here: every container test in the gate would skip," >&2
  echo "so a defeat run on this host proves nothing. Run it on a docker host." >&2
  exit 2
fi

# The egress legs. The breaker legs have their own defeat in the
# ctl-vendor-error-classification feature and are not re-run here.
EGRESS=the_sandboxed_run_merges_one_unit_and_the_proxy_allows_only_the_hosts_the_sandbox_names

defeat() {
  local name=$1 file=$2 from=$3 to=$4 tests=$5
  cp "$file" "$file.defeat-bak"
  python3 - "$file" "$from" "$to" <<'PY'
import sys
p, a, b = sys.argv[1:]
s = open(p).read()
assert a in s, a
open(p, "w").write(s.replace(a, b, 1))
PY
  echo "defeat: $name"
  for t in $tests; do
    if cargo test -p workctl --test e2e_sandbox_run "$t" -- --test-threads=1 2>&1 \
        | grep -q 'test result: FAILED'; then
      echo "  BITES  $t"
    else
      echo "  MISSES $t"
    fi
  done
  cp "$file.defeat-bak" "$file" && rm "$file.defeat-bak"
}

# (a) The incident itself: the sandbox is started without the egress network,
# so the container gets `--network none`, no proxy and no HTTPS_PROXY. This is
# what the 0.9-era runner did on 22 October, and `claude` then failed with
# duration_api_ms 0.
defeat "the sandbox is started without the egress network" \
  workctl/src/sandbox.rs \
  '    if profile.egress_hosts.is_empty() || (chosen && effective_network(config) == "none") {' \
  '    if true || profile.egress_hosts.is_empty() || (chosen && effective_network(config) == "none") {' \
  "$EGRESS a_running_loop_dispatches_with_the_sandbox_stored_now_not_the_one_it_started_with"

# (b) The proxy tunnels to anything asked of it, so confinement is a label.
# The allowed host still answers, so only an assertion about the *denied* one
# can catch this.
defeat "the egress proxy allows every host" \
  crates/sandbox/src/egress_proxy.rs \
  '    if !allowed.contains(&host) {' \
  '    if false && !allowed.contains(&host) {' \
  "$EGRESS"

# (c) The operator's `--egress-host` grants are dropped on the way to the
# proxy, which is the 13:15 finding's shape: canon named index.crates.io and
# the agent was answered 403 for it.
defeat "the stored egress hosts never reach the proxy" \
  workctl/src/sandbox.rs \
  '    let profile = &with_added_egress_hosts(profile, &config.egress_hosts);' \
  '    let profile = &with_added_egress_hosts(profile, &[]);' \
  "$EGRESS"

echo
echo "restore check: git status should be clean for the three edited files"
git status --porcelain workctl/src/sandbox.rs crates/sandbox/src/egress_proxy.rs
