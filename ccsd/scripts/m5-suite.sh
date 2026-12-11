#!/usr/bin/env bash
# The M5 completion suite (feature ccsd-m5-completion-evidence-record).
# One command runs every M5 process test, in order, against the real ccsd binaries,
# then prints a record. The record names its tier: "local two-process". It is
# advisory evidence, run by hand or by the opt-in lane `scripts/ci-gates.sh ccsd-evidence`.
# It is in no merge gate and it never gates a release.
#
#   ccsd/scripts/m5-suite.sh [LOG_DIR]
#
# Exit status: 0 when every step passed and nothing was skipped, 1 when any step failed or ran no tests,
#                       or when a test was skipped and M5_ADVISORY is not 1.
# M5_ADVISORY=1         exit 0 although the isolated-child cases were SKIPPED BY NAME. The record says so.
# FASTENV_THROWAWAY_NS  launcher path, read by the tests too. Default: the installed fastenv-ns.
# ONLY="step-name ..."  runs just those steps (the defeat run uses it).
# RETRY=1               reruns a failed step once and labels a pass on rerun FLAKY
#                       (a flaky step still makes the suite exit 1: file it in the plan).
# CARGO_TARGET_DIR      is respected. Needs cargo, no root, one UID is enough.
# Every step logs to LOG_DIR/<n>-<step>.log. The record is LOG_DIR/record.txt.
set -uo pipefail
root=$(git rev-parse --show-toplevel)
cd "$root/ccsd"
out=${1:-${TMPDIR:-/tmp}/ccsd-m5-suite.$$}
mkdir -p "$out"
only=${ONLY:-}
retry=${RETRY:-0}

# step name | cargo package | test target ("lib" = filter the ccsd-core unit tests) | cases it proves
steps=(
  "operator-seal|ccsd-core|operator_seal_process|ADR 0022 seal service process, revoked instance, binding defeat"
  "seal-wire|ccsd-core|seal_wire_process|ADR 0026/0029 rotate, migrate, restore on the wire, team quorum erase"
  "seal-migration|ccsd-core|seal_migration_process|software vault migrates to the service process, dead service refuses"
  "audit-sink-verifier|ccsd-audit|verifier|ADR 0023 sink immutability, receipts, no receipt for gap/fork/bad signature"
  "audit-epochs|ccsd-audit|epochs|ADR 0032 epoch chain and key binding"
  "audit-two-process|ccsd-audit|two_process|sink and verifier as two processes, core accepts the receipt"
  "audit-ship|ccsd-audit|ship_process|ADR 0024/0032 shipper, kill and restart, deadline gates"
  "audit-shipper-wire|ccsd-core|audit_shipper_process|lying shipper, pinned issuer, shipper UID only, defeat switch"
  "sink-failure|ccsd-core|sink_failure_process|ADR 0011 failure cases, deadline deny, compromised verifier key, defeat"
  "verifier-alarm|ccsd-audit|alarm_process|running verifier alarms when an old incarnation advances, restart"
  "checkpoint-lib|ccsd-audit|checkpoint|ADR 0031 checkpoint chain, stale snapshot, defeat"
  "checkpoint-process|ccsd-audit|checkpoint_process|publish, restore reads freshness, dead store refuses"
  "checkpoint-daemon|ccsd-core|checkpoint_daemon_process|daemon publishes per commit, unreachable store keeps the commit"
  "freshness-restore|ccsd-core|freshness_restore_process|ADR 0033 old backup refused, stale sink refused, lost sink, defeat"
  "fencing|ccsd-core|fencing_process|ADR 0025 old writer fenced, new store activates with evidence"
  "fence-wire|ccsd-core|fence_wire_process|ADR 0027 each evidence kind activates, serve-before-activation defeat"
  "fencing-partition|ccsd-core|fencing_partition_process|D-11/AR-06 partitioned writer, two live daemons, defeat"
  "install|ccsd-core|install_process|ADR 0030 hardened startup aborts by name, install check from real facts"
  "hardened-custody|ccsd-core|hardened_custody_process|I1 hardened start needs the seal service and the hardened checkpoint store, software KEK defeat"
  "release-artifacts|ccsd-core|release_artifacts|ADR 0028 verified manifest, each defect refused, wrong key defeat"
  "shard-access|ccsd-core|shard_access_enrollment_process|D-01 D-02 D-04 D-08 two shards, clone, token expiry, wrong binding"
  "shard-recovery|ccsd-core|shard_recovery_process|D-05 D-09 provisioning crash, replaced host, fail closed, fallback defeat"
  "identity-gateway|ccsd-core|identity_gateway_process|ADR 0003 fixture gateway: trust, expiry, forged envelope, defeat"
  "key-rotation|ccsd-core|key_rotation_failure_process|D-06 each key rotates alone, stale epoch refused, kill during KEK rotation"
  "core-lib-m5|ccsd-core|lib|M5 unit tests: receipt, fencing, install, checkpoint, operator_seal, migration, audit_gate, fence_ops"
  "p5-approval|ccsd-core|team_process|P5 distinct enrolled approvers, self-approval refused"
  "p5-approver-cli|ccsd-core|approver_cli|P5 approver command drives a roster and a team policy"
  "p6-monitor|ccsd-core|monitor_process|P6 leak fixtures detected, lease revoked, incident without secret"
  "p3-provider|ccsd-core|provider_broker_process|P3 provider scope and expiry bounds, revocation, core JWT check, defeat"
  "p2-proxy|ccsd-core|proxy_transport|P2 TLS proxy, no secret in child inputs, address check (isolated-child cases need the installed launcher)"
)

# The isolated-child cases need the fastenv host grant: they run when the installed launcher is present.
# A present launcher that cannot do the work fails them by name. It never skips them.
isolated=(
  test_e04_the_isolated_child_has_no_direct_route_to_the_observer_or_any_address
  test_e05_the_isolated_child_cannot_reach_core_or_the_proxy_and_holds_only_a_handle
  test_e04_the_isolated_child_reaches_the_proxy_only_through_the_launchers_relay
  test_defeat_run_without_the_relay_the_child_cannot_reach_the_proxy
  test_defeat_run_a_child_that_does_not_trust_the_per_run_ca_gets_no_interception
)
launcher=${FASTENV_THROWAWAY_NS:-/usr/local/libexec/fastenv/fastenv-ns}
proxy_env=()
proxy_args=()
if [ -e "$launcher" ]; then
  proxy_env=(FASTENV_HOST_GRANT=1)
  grant="present at $launcher, isolated-child cases run"
else
  for t in "${isolated[@]}"; do proxy_args+=(--skip "$t"); done
  grant="not present at $launcher, isolated-child cases are skipped by name"
fi
lib_filters=(receipt fencing install checkpoint operator_seal migration audit_gate fence_ops seal_migration custody refusal_codes)

uid=$(id -u)
start=$(date +%s)
{
  echo "CCSD M5 completion record"
  echo "tier: local two-process"
  echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "commit: $(git rev-parse HEAD)"
  echo "host: $(uname -srm), uid $uid"
  echo "one host uid by design (owner decision 2026-11-25)"
  echo "fastenv host grant launcher: $grant"
  echo
} | tee "$out/record.txt"

run_step() { # run_step LOG PKG TARGET -> prints nothing, returns cargo status
  local log=$1 pkg=$2 target=$3
  case "$target" in
    lib) cargo test -p "$pkg" --lib -- "${lib_filters[@]}" >"$log" 2>&1 ;;
    proxy_transport) env "${proxy_env[@]}" cargo test -p "$pkg" --test "$target" -- "${proxy_args[@]}" >"$log" 2>&1 ;;
    *) cargo test -p "$pkg" --test "$target" >"$log" 2>&1 ;;
  esac
}

fail=0
n=0
rows=()
skipped=0
for s in "${steps[@]}"; do
  IFS='|' read -r name pkg target proves <<<"$s"
  n=$((n + 1))
  if [ -n "$only" ] && ! [[ " $only " == *" $name "* ]]; then continue; fi
  log="$out/$(printf '%02d' "$n")-$name.log"
  t0=$(date +%s)
  run_step "$log" "$pkg" "$target"
  st=$?
  label=PASS
  if [ $st -ne 0 ]; then
    label=FAIL
    if [ "$retry" = 1 ]; then
      cp "$log" "$log.first"
      run_step "$log" "$pkg" "$target" && label=FLAKY
    fi
  fi
  ran=$(grep -E '^test result:' "$log" | sed -E 's/.* ([0-9]+) passed.*/\1/' | awk '{s+=$1} END {print s+0}')
  ran=${ran:-0}
  if [ "$label" = PASS ] && [ "$ran" -eq 0 ]; then label=FAIL; echo "step $name ran no tests" >>"$log"; fi
  # With the launcher present, a green proxy step must show each isolated-child case passing.
  if [ "$label" = PASS ] && [ "$target" = proxy_transport ] && [ -e "$launcher" ]; then
    for c in "${isolated[@]}"; do
      grep -qE "^test $c \.\.\. ok$" "$log" || { label=FAIL; echo "isolated-child case did not run: $c" | tee -a "$log" "$out/record.txt"; }
    done
  fi
  [ "$label" = PASS ] || fail=1
  t=$(($(date +%s) - t0))
  failed=$( (grep -hE '^test .* FAILED$' "$log" "$log.first" 2>/dev/null || true) | sed -E 's/^test (.*) \.\.\. FAILED/\1/' | sort -u | paste -sd, )
  line=$(printf '%-6s %-18s %4ss  %3s tests  %s::%s  [local two-process, one UID]' "$label" "$name" "$t" "$ran" "$pkg" "$target")
  rows+=("$line")
  echo "$line" | tee -a "$out/record.txt"
  [ -z "$failed" ] || echo "       failing or flaky: $failed" | tee -a "$out/record.txt"
  if [ "$target" = proxy_transport ] && [ ! -e "$launcher" ]; then
    for c in "${isolated[@]}"; do
      skipped=$((skipped + 1))
      echo "       SKIPPED BY NAME: $pkg::$target::$c (no launcher at $launcher)" | tee -a "$out/record.txt"
    done
  fi
done

total=$(($(date +%s) - start))
result=PASS
note=
if [ $skipped -gt 0 ]; then
  note=", $skipped tests SKIPPED BY NAME"
  if [ "${M5_ADVISORY:-0}" = 1 ]; then
    note="$note (advisory mode, not proven)"
  else
    fail=1
    note="$note (a skip is not a pass, M5_ADVISORY=1 accepts it)"
  fi
fi
[ $fail -eq 0 ] || result=FAIL
{
  echo
  echo "RESULT: $result, ${#rows[@]} steps, ${total}s total, tier local two-process$note"
  echo "Not proven: real two-host network, machine isolation (same host, one UID), hardware or host seal"
  echo "(software seal only), real object-lock sink, real SPIFFE or CI issuer, real provider,"
  echo "independent security review."
  [ $skipped -eq 0 ] || echo "Not proven in this run: the isolated-child cases listed as SKIPPED BY NAME."
  echo "Not tested by design: the kernel's DAC rule against another account."
  echo "Logs: $out"
} | tee -a "$out/record.txt"
exit $fail
