#!/usr/bin/env bash
# SCOUT(orphan-code-keep-or-delete-decisions) REMOVE: decision pending: deleted with melt-worker, with its selftest and
# its two lines in scripts/ci-gates.sh.
# check-melt-worker-deps.sh — the worker's export path links no database (feature melt-worker-telemetry-via-api).
#
# A worker has zero database connectivity (blueprint WORKER-P-001, TQ-X-006). It exports spans and logs through the
# API server with `worker.telemetry` (melt/docs/design/telemetry.md, "Workers"), never into the telemetry store. So
# `cargo tree -p melt-worker -e normal`, with every feature it offers, must name none of:
#   - the database crates: melt-auth, melt-data, melt-pg, postgres-protocol;
#   - the crates that hold the store or the queue on Postgres: melt-telemetry, melt-queue;
#   - the credential store and its vault client, which holds database role passwords: melt-cred, ccsd-protocol. A
#     replica reads its leases with the client crate melt-lease (feature melt-worker-replica-identity-from-lease).
# Dev-dependencies are not checked: the worker's tests stand up a real API server and store.
#
# It runs `cargo tree` offline against Cargo.lock. It builds nothing.
#
# Override, for tests/melt-worker-deps-selftest.sh:
#   MELT_WORKER_TREE  a file of `cargo tree --prefix none -e normal` output to read instead of running it
#
# Run locally:  bash scripts/check-melt-worker-deps.sh
# Selftest:     bash tests/melt-worker-deps-selftest.sh
# Exits 0 when the rule holds, 1 otherwise.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

tree="${MELT_WORKER_TREE:-}"
if [ -z "$tree" ]; then
  tree="$work/tree.txt"
  cargo tree --offline -q -p melt-worker -e normal --prefix none >"$tree"
  cargo tree --offline -q -p melt-worker --all-features -e normal --prefix none >>"$tree"
fi

BANNED=(melt-auth melt-data melt-pg postgres-protocol melt-telemetry melt-queue melt-cred ccsd-protocol)
fail=0
checked=0
while read -r name version _; do
  case "$version" in v*) ;; *) continue ;; esac
  checked=$((checked + 1))
  for banned in "${BANNED[@]}"; do
    if [ "$name" = "$banned" ]; then
      echo "FAIL  cargo tree -p melt-worker shows $name $version; a worker links no database crate and no telemetry store (WORKER-P-001)"
      fail=1
    fi
  done
done < <(sort -u "$tree")

if [ "$checked" -eq 0 ]; then
  echo "FAIL  cargo tree -p melt-worker printed no crates"
  exit 1
fi
if [ "$fail" -ne 0 ]; then
  exit 1
fi
echo "melt-worker dependency rule holds ($checked tree lines, none of ${BANNED[*]})"
