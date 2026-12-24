#!/usr/bin/env bash
# tests/memory-guard-selftest.sh — ci/memory-guard.py keeps the CI container's page cache below its trigger and names an
# OOM kill as an infrastructure failure (feature ci-lane-memory-peak-near-limit).
#
# Cases, against a fake cgroup directory:
#   below    — usage under the trigger evicts nothing;
#   above    — usage over the trigger evicts the files under the watched directory and reports the count;
#   no sync  — an eviction never calls os.sync(), which waits for the writes of the whole host;
#   inactive — usage is memory.current minus inactive_file, as `docker stats` shows it, so a cache that is all inactive
#              evicts nothing;
#   oom      — oom_kill above 0 in memory.events prints an infrastructure failure naming memory;
#   wiring   — scripts/ci-gates.sh starts the guard in the ci and ctl modes and stops it in finish, and a copy without
#              the start has no guard (the defeat of the wiring).
#
# Needs python3. Reads files only otherwise. Wired into scripts/ci-gates.sh fast.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() {
  echo "memory-guard-selftest: FAIL: $*" >&2
  exit 1
}

mkdir -p "$TMP/cg" "$TMP/watched/sub"
printf 'x' >"$TMP/watched/a"
printf 'y' >"$TMP/watched/sub/b"

# usage <current> <inactive_file> <oom_kill>: write the fake cgroup files.
fake() {
  printf '%s\n' "$1" >"$TMP/cg/memory.current"
  printf 'anon 100\nfile 200\ninactive_file %s\n' "$2" >"$TMP/cg/memory.stat"
  printf 'low 0\nhigh 0\nmax 0\noom 0\noom_kill %s\n' "$3" >"$TMP/cg/memory.events"
}

run() {
  MEMORY_GUARD_CGROUP="$TMP/cg" MEMORY_GUARD_TRIGGER_BYTES=1000 python3 "$ROOT/ci/memory-guard.py" --once "$TMP/watched" 2>&1
}

fake 500 0 0
out=$(run)
echo "$out" | grep -q ' 0 evictions, 0 files, oom_kill 0' || fail "below: $out"
echo "ok: below"

fake 5000 0 0
out=$(run)
echo "$out" | grep -q ' 1 evictions, 2 files, oom_kill 0' || fail "above: $out"
echo "ok: above"

out=$(MEMORY_GUARD_CGROUP="$TMP/cg" MEMORY_GUARD_TRIGGER_BYTES=1000 python3 -c '
import os, runpy, sys
def sync(): raise SystemExit("os.sync() was called")
os.sync = sync
sys.argv = sys.argv[1:]
runpy.run_path(sys.argv[0], run_name="__main__")' "$ROOT/ci/memory-guard.py" --once "$TMP/watched" 2>&1) || true
echo "$out" | grep -q ' 1 evictions, 2 files, oom_kill 0' || fail "no sync: $out"
echo "ok: no sync"

fake 5000 4500 0
out=$(run)
echo "$out" | grep -q ' 0 evictions, 0 files' || fail "inactive: $out"
echo "ok: inactive"

fake 500 0 2
out=$(run)
echo "$out" | grep -q 'infrastructure failure: memory: the kernel OOM-killed 2 process' || fail "oom: $out"
echo "ok: oom"

grep -q 'python3 ci/memory-guard.py watch' "$ROOT/scripts/ci-gates.sh" || fail "wiring: the script never starts the guard"
grep -q 'kill "\$guard_pid"' "$ROOT/scripts/ci-gates.sh" || fail "wiring: finish does not stop the guard"
grep -v 'python3 ci/memory-guard.py watch' "$ROOT/scripts/ci-gates.sh" >"$TMP/defeated.sh"
if grep -q 'python3 ci/memory-guard.py watch' "$TMP/defeated.sh"; then
  fail "defeat: the copy still starts the guard"
fi
echo "ok: wiring"
echo "memory-guard-selftest: OK"
