#!/usr/bin/env bash
# scripts/host-run.sh — run one build or test command on this host, with no container, as your own user.
# docs/engineering-strategy.md section 4, "Local gates run on the host, decided 24 December 2026", says why.
#
#   bash scripts/host-run.sh <command...>   # such as: bash scripts/ci-gates.sh fast
#   bash scripts/host-run.sh proof-ids      # print "<tree id> <toolchain id>", the pair a run's proofs carry
#
# Run it from the worktree or checkout under test. It gives a run what the CI image gave a hand run:
#   build dir  target/host-run/ in the worktree, as CARGO_TARGET_DIR. It is kept between runs, it is on the worktree's
#              volume, so a compile cache there can share files with it, and `git worktree remove` deletes it.
#              forgectl records only dirs under ~/tmp/monorepo-ci-user, so no owner is recorded for it.
#   lock       runs of one worktree take turns on target/host-run.lock.
#   disk floor a run refuses to start under 40 GB free (MONOREPO_HAND_RUN_FLOOR_GB sets another floor), after one
#              `forgectl build-output release`. The refusal exits 3 with a `host-run: refused:` line.
#   TMPDIR     a new dir under ~/tmp, removed when the run ends. Never /tmp.
#   melt root  MELT_TEST_RUNTIME_ROOT, by default ~/.cache/melt, a short path for unix sockets.
#   no Docker  DOCKER_HOST names a socket that does not exist, so a test that wants a daemon finds none, as in the
#              image hand run. It prints `not run:` or fails by name.
#   compile    CARGO_INCREMENTAL=0. The compile cache is the host's cargo config's job, not this script's.
#
# It does not isolate the network, the home directory or the processes. The command runs with all of your access.
#
# Proofs (docs/technical/ci-strategy.md, "Tree proofs"). scripts/ci-gates.sh keeps its own step proofs on the host, under
# the tree id and the host toolchain id. scripts/gate-packages.sh names its plan file in GATE_PACKAGE_PLAN: the run's
# output, stderr joined to stdout, is then kept as gate.log, and one proof is written for each test binary that passed.
# A run ledger line is left here only for a refused scripts/ci-gates.sh run. Self-test: tests/host-run-selftest.sh.
set -euo pipefail

if [ $# -eq 0 ]; then
    echo "usage: host-run.sh proof-ids | <command...>" >&2
    exit 2
fi
if [ "$(id -u)" = 0 ]; then
    echo "host-run: refusing to run as root (uid 0). Gates never run as root" >&2
    exit 2
fi

cd "$(git rev-parse --show-toplevel)"
name=$(basename "$PWD")
target=$PWD/target/host-run
gate_tree_id() { python3 "$PWD/scripts/gate-proofs.py" tree-id 2>/dev/null || true; }
gate_host_id() { python3 "$PWD/scripts/gate-proofs.py" host-id 2>/dev/null || true; }
if [ "$1" = proof-ids ] && [ $# -eq 1 ]; then
    tree_id=$(gate_tree_id)
    host_id=$(gate_host_id)
    [ -n "$tree_id" ] && [ -n "$host_id" ] || exit 1
    printf '%s %s\n' "$tree_id" "$host_id"
    exit 0
fi
mkdir -p "$target"

exec 9>"$PWD/target/host-run.lock"
if ! flock -n 9; then
    echo "host-run: another run of $name holds target/host-run.lock; waiting" >&2
    flock 9
fi

floor_gb=${MONOREPO_HAND_RUN_FLOOR_GB:-40}
free_gb() { df -P -BG "$target" | awk 'NR == 2 { sub("G", "", $4); print $4 }'; }
if [ "$(free_gb)" -lt "$floor_gb" ]; then
    echo "host-run: $(free_gb) GB free is under the $floor_gb GB floor; freeing merged and abandoned build dirs" >&2
    if command -v forgectl >/dev/null; then
        forgectl build-output release >&2 || true
    fi
    if [ "$(free_gb)" -lt "$floor_gb" ]; then
        echo "host-run: refused: $(free_gb) GB free is still under the $floor_gb GB floor." \
            "Free disk by hand (merged worktrees and build dirs), then run again." >&2
        case "$*" in
            *"scripts/ci-gates.sh"*)
                if [ -f scripts/ci-waste.sh ] && ledger=$(bash scripts/ci-waste.sh start --command "$*") &&
                    [ -n "$ledger" ]; then
                    bash scripts/ci-waste.sh append "$ledger" 3 /dev/null || true
                fi
                ;;
        esac
        exit 3
    fi
fi

mkdir -p "$HOME/tmp"
run_tmp=$(mktemp -d "$HOME/tmp/hr.XXXXXX")
run_time=$(date -u +%Y-%m-%dT%H:%M:%SZ)
logs_dir=$HOME/tmp/monorepo-hand-run-logs/$name/$(date -u +%Y%m%dT%H%M%SZ)-$$
# End the run: move its logs out of the target dir, which goes away with the worktree, then remove its TMPDIR. The
# target dir stays for the next run. Never fails the run.
end_run() {
    set +e
    local found
    found=$(find "$target" -maxdepth 1 \( -name logs -o -name ccsd-evidence -o -name nextest \
        -o -name '*.log' -o -name '*.tsv' -o -name '*.xml' \) 2>/dev/null)
    if [ -n "$found" ] && mkdir -p "$logs_dir"; then
        printf '%s\n' "$found" | while IFS= read -r f; do mv "$f" "$logs_dir/"; done
        echo "host-run: logs kept in $logs_dir" >&2
    fi
    find "$run_tmp" -type d ! -perm -u=rwx -exec chmod u+rwx {} + 2>/dev/null
    rm -rf "${run_tmp:?}"
}
trap end_run EXIT

export CARGO_TARGET_DIR=$target
export CARGO_INCREMENTAL=0
export TMPDIR=$run_tmp
export MELT_TEST_RUNTIME_ROOT=${MELT_TEST_RUNTIME_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/melt}
export DOCKER_HOST=unix://$run_tmp/no-docker.sock
unset DOCKER_CONTEXT GATE_TREE_ID GATE_IMAGE_ID GATE_PROOF_DIR

plan=${GATE_PACKAGE_PLAN:-}
unset GATE_PACKAGE_PLAN
if [ -z "$plan" ]; then
    rc=0
    "$@" 9>&- || rc=$?
    exit "$rc"
fi

# A package run. The proofs come from its output, so the output is kept as it streams.
tree_id=$(gate_tree_id)
host_id=$(gate_host_id)
mkdir -p "$logs_dir"
log=$logs_dir/gate.log
set +e
CARGO_TERM_COLOR=never "$@" 2>&1 9>&- | tee "$log"
rc=${PIPESTATUS[0]}
set -e
if [ -z "$tree_id" ] || [ -z "$host_id" ]; then
    echo "host-run: no tree id or toolchain id, so this run writes no proof" >&2
elif [ "$(gate_tree_id)" != "$tree_id" ]; then
    echo "host-run: the tree changed during the run, so it writes no proof" >&2
else
    python3 "$PWD/scripts/gate-proofs.py" write-binaries --plan "$plan" --log "$log" \
        --root "$HOME/tmp/monorepo-gate-proofs" --tree "$tree_id" --toolchain "$host_id" --time "$run_time" \
        --target-dir "$CARGO_TARGET_DIR" --rc "$rc" ||
        echo "host-run: could not write the test binary proofs" >&2
fi
exit "$rc"
