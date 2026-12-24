#!/usr/bin/env bash
# scripts/check-agents-build-dir.sh — root AGENTS.md must not tell parallel workers to make a private
# CARGO_TARGET_DIR without a release step (feature agents-md-parallel-worker-build-dir). Since the owner decision of
# 24 December 2026 a gate by hand runs on the host, through scripts/host-run.sh: AGENTS.md must name it and must not
# tell a reader to run the CI image by hand. host-run.sh keeps the build dir between runs, so it must hold the disk
# floor, keep the dir inside the worktree (so it shares the worktree's volume and is deleted with it), keep TMPDIR
# under ~/tmp and start no container. scripts/ci-image-hand-run.sh stays for the image, so its
# own rules are checked too: unprivileged, no egress, one run's parts removed, the host compile store read-only.
# Usage: check-agents-build-dir.sh [AGENTS.md path] [ci-image-hand-run.sh path] [host-run.sh path]
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
f="${1:-$root/AGENTS.md}"
s="${2:-$root/scripts/ci-image-hand-run.sh}"
h="${3:-$root/scripts/host-run.sh}"
fail() { echo "check-agents-build-dir: FAIL: $1" >&2; exit 1; }
if grep -q 'private `CARGO_TARGET_DIR`' "$f" && ! grep -q 'trap .*rm -rf' "$f"; then
  fail "'private CARGO_TARGET_DIR' without a release step in $f"
fi
grep -q '^bash scripts/host-run.sh ' "$f" || fail "$f does not run gates on the host through scripts/host-run.sh"
if grep -Eq '^(docker |bash scripts/ci-image-hand-run\.sh )' "$f"; then
  fail "$f tells a reader to run the CI image by hand"
fi
code=$(grep -v '^[[:space:]]*#' "$h")
has() { grep -Eq -- "$1" <<<"$code"; }
has '^trap end_run EXIT' || fail "no trap that ends the run in $h"
has 'floor_gb=\$\{MONOREPO_HAND_RUN_FLOOR_GB:-40\}' && has 'forgectl build-output release' && has 'exit 3' ||
  fail "no disk floor (40 GB, release of merged or abandoned dirs, then refuse) in $h"
has '^target=\$PWD/target/host-run$' && has '^export CARGO_TARGET_DIR=\$target' ||
  fail "the build dir is not inside the worktree in $h"
has 'mktemp -d "\$HOME/tmp/' && has '^export TMPDIR=\$run_tmp' || fail "TMPDIR is not a new dir under ~/tmp in $h"
if has '(^|[ (])docker (run|build|exec)( |$)|rm -rf "\$target"'; then fail "$h starts a container or removes the whole build dir"; fi
code=$(grep -v '^[[:space:]]*#' "$s")
has() { grep -Eq -- "$1" <<<"$code"; }
has '^trap end_run EXIT' || fail "no trap that ends the run in $s"
has 'rm -rf "\$\{d:\?\}/home" "\$d/melt" "\$d/rustc-store"' || fail "a run does not remove its HOME, melt root and own store in $s"
if has '^[[:space:]]*rm -rf "\$d"[[:space:]]*$|chmod -R'; then
  fail "$s removes the whole build dir on every run, or chmods files that may be hardlinks into the host store"
fi
has 'floor_gb=\$\{MONOREPO_HAND_RUN_FLOOR_GB:-40\}' && has 'forgectl build-output release' && has 'exit 3' ||
  fail "no disk floor (40 GB, release of merged or abandoned dirs, then refuse) in $s"
has '^[[:space:]]*forgectl build-output register --worktree "\$PWD" "\$d"' ||
  fail "a run does not register its build dir with its worktree in $s"
has '(^|[ (])-e CARGO_INCREMENTAL=0( |$)' || fail "the docker run recipe does not set CARGO_INCREMENTAL=0 in $s"
has '"\$store:\$store:ro"' || fail "the host compile store is not mounted read-only in $s"
has 'monorepo-ci-user/\$\(basename "\$PWD"\)' || fail "target dir not derived from worktree in $s"
has '(^|[ (])--init( |$)' || fail "the docker run recipe has no --init in $s"
has '(^|[ (])--network none( |$)' || fail "the docker run recipe has no --network none in $s"
has '(^|[ (])--user "\$\(id -u\):\$\(id -g\)"' || fail "the docker run recipe does not run as your own user in $s"
if has '--privileged|docker\.sock'; then fail "$s grants --privileged or the docker socket"; fi
if has '"\$store:\$store"[^:]|"\$store:\$store"$'; then fail "$s mounts the host compile store writable"; fi
