#!/usr/bin/env bash
# scripts/ci-image-hand-run.sh — run one command in the monorepo-ci image by hand, with no egress, as your own user.
# docs/engineering-strategy.md, "Running the gates in the CI image by hand", says why each mount is here.
#
#   bash scripts/ci-image-hand-run.sh seed            # once per host, on the host, with network
#   bash scripts/ci-image-hand-run.sh warm-store [-p <package>...]   # after each merge to main, from the warm worktree
#   bash scripts/ci-image-hand-run.sh <command...>    # in the image, such as: bash scripts/ci-gates.sh docs
#   bash scripts/ci-image-hand-run.sh proof-ids       # print "<tree id> <image id>", the pair a run's proofs carry
#
# Run it from the worktree or checkout under test. Build the image first: docker build -t monorepo-ci -f ci/Dockerfile .
# The build dir ~/tmp/monorepo-ci-user/<worktree name> is kept between runs of one worktree, so its target/ is
# compiled once (owner decision, 11 December 2026). Each run ends by removing only its HOME, its melt runtime
# root and its own compile store. Each run except warm-store records the dir's owner first, with `forgectl build-output
# register --worktree`: the plan feature of the worktree's branch, or the worktree itself. A record that exists stays.
# `forgectl merge-feature` (single or `--batch`) or `forgectl build-output release` frees the whole dir once the
# feature is merged or abandoned, or once the owning worktree is gone. A run refuses to start under the disk floor (40 GB free, or
# MONOREPO_HAND_RUN_FLOOR_GB) after one `forgectl build-output release`, which frees merged or abandoned
# features' dirs only. Runs of one worktree take turns on a lock in the build dir.
# Every compile in the image has CARGO_INCREMENTAL=0: the shared compile store passes an incremental compile
# through and stores nothing (ctl/docs/technical/rustc-cache.md), so the worktree's own crates would never hit.
# Each run's logs are copied to
# ~/tmp/monorepo-hand-run-logs/<worktree name>/<UTC time>-<pid>/, and the script prints that path
# (build-logs-kept-on-every-cleanup-path). A log is what forgectl's build-dir release keeps: a file directly in the
# build dir or in its target/ with the extension log, out, txt, md, json, jsonl, tsv or xml (hidden files
# excluded), and every file under a logs, ccsd-evidence or nextest directory there. Symlinks are never followed.
# A copied log is removed from the build dir, so the next run does not copy it again.
#
# warm-store builds merged main's tests (`cargo test --no-run`) in the image and writes them to the host compile
# store, so a new worktree restores main's crates instead of compiling them. It runs only on a clean tree whose
# HEAD is main's commit. Branch code never writes the host store: every other run mounts it read-only.
#
# Result reuse on an identical tree (docs/engineering-strategy.md section 4, gate-steps-reuse-proofs-for-identical-trees).
# A run computes the tree id of the worktree, uncommitted and untracked files included (a temporary index, git add -A,
# git write-tree: scripts/gate-proofs.py tree-id), and the monorepo-ci image id. It passes both to the container as GATE_TREE_ID and GATE_IMAGE_ID and
# mounts the proof store of that pair, ~/tmp/monorepo-gate-proofs/<tree>-<image>/, read-only at the same path
# (GATE_PROOF_DIR). scripts/ci-gates.sh then reuses each step a proof there covers. After the container exits, this
# script keeps the run's output as gate.log in the run's log directory and writes one proof for each proof-eligible
# step that ended ok (scripts/gate-proofs.py). A failed step writes nothing, a test step that executed no test writes
# nothing, and the container never writes the store. CI_FULL=1 reaches the container and mounts no store, so nothing
# is reused, but its passing steps still write proofs. A tree that changed while the run went on gets no proof.
#
# A package run. scripts/gate-packages.sh names its plan file in GATE_PACKAGE_PLAN. The command's stderr then joins its
# stdout inside the container, because cargo names each test binary on stderr and the binary prints its result on
# stdout: as two streams they reach the log out of order. After the run, one proof is written for each test binary that
# passed (scripts/gate-proofs.py write-binaries), in the same store.
#
# The run ledger (scripts/ci-waste.sh, ci-run-ledger-and-waste-report). The container cannot write the host, so this
# script appends one line per step of a scripts/ci-gates.sh run when the run ends, from the step markers in its output.
# A run the disk floor refuses, and a run that is cut off, leave a line too.
set -euo pipefail

if [ $# -eq 0 ]; then
    echo "usage: ci-image-hand-run.sh seed | warm-store | <command...>" >&2
    exit 2
fi

cd "$(git rev-parse --show-toplevel)"
d=$HOME/tmp/monorepo-ci-user/$(basename "$PWD")
name=$(basename "$PWD")
gate_tree_id() { python3 "$PWD/scripts/gate-proofs.py" tree-id 2>/dev/null || true; }
gate_image_id() {
    local id
    id=$(docker image inspect --format '{{.Id}}' monorepo-ci 2>/dev/null) || return 0
    id=${id#sha256:}
    case "$id" in *[!0-9a-f]*) ;; *) printf '%s' "$id" ;; esac
}
if [ "$1" = proof-ids ] && [ $# -eq 1 ]; then
    tree_id=$(gate_tree_id)
    image_id=$(gate_image_id)
    [ -n "$tree_id" ] && [ -n "$image_id" ] || exit 1
    printf '%s %s\n' "$tree_id" "$image_id"
    exit 0
fi
# The user's melt image store, found as melt testpg finds it (melt-runtime src/plain.rs, base_dir).
images=${MELT_TEST_RUNTIME_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/melt}/images
mkdir -p "$d/home" "$d/target" "$d/melt/images" "$d/rustc-store"

# Runs of one worktree share its build dir, so they take turns.
exec 9>"$d/.hand-run.lock"
if ! flock -n 9; then
    echo "ci-image-hand-run: another run of $name holds $d/.hand-run.lock; waiting" >&2
    flock 9
fi

# ledger_start ARG...: the ledger's context of this run, when it runs scripts/ci-gates.sh. Never fails the run.
ledger=""
run_rc="cut"
gate_log=/dev/null
gate_command=$*
ledger_start() {
    case "$gate_command" in *"bash scripts/ci-gates.sh"* | scripts/ci-gates.sh* | ./scripts/ci-gates.sh*) ;; *) return 0 ;; esac
    [ -f scripts/ci-waste.sh ] || return 0
    ledger=$(bash scripts/ci-waste.sh start --command "$gate_command" "$@") || ledger=""
}
ledger_end() {
    [ -z "$ledger" ] || bash scripts/ci-waste.sh append "$ledger" "$run_rc" "$gate_log" || true
}
# The dir's owner record, so a landing can free the dir later. It never stops the run: a forgectl that fails, hangs, is
# absent or lacks --worktree costs one line. The child does not inherit the run lock.
if [ "$1" != warm-store ]; then
    reg=$d/.register.$$
    timeout -k 5 "${MONOREPO_HAND_RUN_REGISTER_SECS:-30}" \
        forgectl build-output register --worktree "$PWD" "$d" >"$reg" 2>&1 </dev/null 9>&- ||
        echo "ci-image-hand-run: $d has no new owner record (exit $?): $(grep -v '^forgectl [0-9]' "$reg" | head -n 1)" >&2
    rm -f "$reg"
fi

# The disk floor. A kept build dir costs disk, so a run below the floor first frees the dirs of merged or abandoned
# features (never a live feature's dir, never by age), then refuses if that was not enough.
floor_gb=${MONOREPO_HAND_RUN_FLOOR_GB:-40}
free_gb() { df -P -BG "$d" | awk 'NR == 2 { sub("G", "", $4); print $4 }'; }
if [ "$(free_gb)" -lt "$floor_gb" ]; then
    echo "ci-image-hand-run: $(free_gb) GB free is under the $floor_gb GB floor; freeing merged and abandoned build dirs" >&2
    if command -v forgectl >/dev/null; then
        forgectl build-output release >&2 || true
    fi
    if [ "$(free_gb)" -lt "$floor_gb" ]; then
        echo "ci-image-hand-run: refused: $(free_gb) GB free is still under the $floor_gb GB floor." \
            "Free disk by hand (merged worktrees, their build dirs), then run again." >&2
        ledger_start
        run_rc=3
        ledger_end
        exit 3
    fi
fi

# The run's log directory: the logs copied out of the build dir, and the gate log the proofs point to.
run_time=$(date -u +%Y-%m-%dT%H:%M:%SZ)
logs_dir=$HOME/tmp/monorepo-hand-run-logs/$name/$(date -u +%Y%m%dT%H%M%SZ)-$$
# Copy the run's logs out of the build dir, then print where they are. Never fails the run.
keep_logs() (
    set +e
    [ -d "$d" ] || exit 0
    cd "$d" || exit 0
    # Directories only. A file may be a hardlink into the host compile store (a host build's restore), and a chmod
    # through it would make the store's file writable, which the wrapper then refuses as restore-failed.
    find . -type d ! -perm -u=rwx -exec chmod u+rwx {} + 2>/dev/null
    dest=$logs_dir
    list=$(mktemp "$HOME/tmp/hand-run-logs.XXXXXX") || {
        echo "ci-image-hand-run: cannot list the logs, so they stay in the build dir $d" >&2
        exit 1
    }
    found=0
    for base in . target; do
        [ -d "$base" ] && [ ! -L "$base" ] || continue
        find "$base" -maxdepth 1 -type f ! -name '.*' \
            \( -name '*.log' -o -name '*.out' -o -name '*.txt' -o -name '*.md' -o -name '*.json' \
            -o -name '*.jsonl' -o -name '*.tsv' -o -name '*.xml' \) -print0 || found=1
        for sub in logs ccsd-evidence nextest; do
            if [ -d "$base/$sub" ] && [ ! -L "$base/$sub" ]; then
                find "$base/$sub" -type f -print0 || found=1
            fi
        done
    done >"$list"
    if [ "$found" != 0 ]; then
        echo "ci-image-hand-run: cannot read every log, so they stay in the build dir $d" >&2
        rm -f "$list"
        exit 1
    fi
    if [ -s "$list" ]; then
        if mkdir -p "$dest" && xargs -0 -a "$list" cp --parents -P -p -t "$dest"; then
            xargs -0 -a "$list" rm -f
            echo "ci-image-hand-run: logs kept in $dest" >&2
        else
            echo "ci-image-hand-run: could not copy the logs to $dest, so they stay in the build dir $d" >&2
            rm -f "$list"
            exit 1
        fi
    fi
    rm -f "$list"
)
# End the run: keep its logs, then remove what one run owns. target/ stays for the next run of this worktree.
end_run() {
    ledger_end
    keep_logs || true
    find "$d" -type d ! -perm -u=rwx -exec chmod u+rwx {} + 2>/dev/null || true
    rm -rf "${d:?}/home" "$d/melt" "$d/rustc-store" "$d/seed-target" "$d/.gate.log"
    if [ "${warm:-0}" = 1 ]; then rm -rf "$d"; fi
}
trap end_run EXIT

if [ "$1" = seed ] && [ $# -eq 1 ]; then
    # A host build: its own target dir, so the image's target/ never mixes with a host compile.
    CARGO_TARGET_DIR="$d/seed-target" cargo run --locked -q -p melt-runtime --example seed_test_images
    exit
fi

warm=0
if [ "$1" = warm-store ]; then
    # Only merged main may write the host store. The tree must be main's commit with nothing changed or added.
    main=$(git rev-parse --verify -q 'main^{commit}') || { echo "ci-image-hand-run: warm-store: no main branch" >&2; exit 2; }
    if [ "$(git rev-parse HEAD)" != "$main" ]; then
        echo "ci-image-hand-run: warm-store refused: HEAD $(git rev-parse --short HEAD) is not main ($(git rev-parse --short "$main"))" >&2
        exit 2
    fi
    if [ -n "$(git status --porcelain --untracked-files=all)" ]; then
        echo "ci-image-hand-run: warm-store refused: the tree has changes or untracked files" >&2
        exit 2
    fi
    shift
    for a in "$@"; do
        case "$a" in -p | --package | [a-z]*) ;; *)
            echo "ci-image-hand-run: warm-store takes only -p <package> arguments" >&2
            exit 2
            ;;
        esac
    done
    warm=1
fi

g=$(git rev-parse --path-format=absolute --git-common-dir)
mkdir -p "$HOME/.cargo/registry" "$HOME/.cargo/git" # docker would make a missing one as root
# HOME and the melt runtime root get short paths in the container: a unix socket path under a long worktree name
# exceeds SUN_LEN.
args=(--rm --init --pull never --network none --user "$(id -u):$(id -g)"
    -v "$PWD:$PWD" -w "$PWD" -v "$g:$g:ro"
    -v "$d:$d" -v "$d/home:/h" -e HOME=/h
    -v "$d/target:/target" -e CARGO_TARGET_DIR=/target
    -v "$d/melt:/m" -e MELT_TEST_RUNTIME_ROOT=/m
    -e CARGO_INCREMENTAL=0
    -v "$HOME/.cargo/registry:/usr/local/cargo/registry:ro"
    -v "$HOME/.cargo/git:/usr/local/cargo/git:ro")

if [ -d "$images/blobs/sha256" ]; then
    args+=(-v "$images:/m/images:ro")
else
    echo "ci-image-hand-run: no melt image store at $images, so every test that needs an image fails at its pull." \
        "Fill it first: bash scripts/ci-image-hand-run.sh seed" >&2
fi

# The shared compile store, when this host has it.
wrapper=$HOME/.local/bin/forge-rustc-cache
if [ -x "$wrapper" ]; then
    store=$HOME/.cache/forge-rustc-cache
    mkdir -p "$store"
    args+=(-v "$wrapper:/usr/local/bin/forge-rustc-cache:ro" -e RUSTC_WRAPPER=/usr/local/bin/forge-rustc-cache)
    if [ "$warm" = 1 ]; then
        args+=(-v "$store:$store" -e FORGE_RUSTC_CACHE_DIR="$store")
    else
        args+=(-v "$store:$store:ro" -e FORGE_RUSTC_CACHE_READ_ONLY_DIR="$store"
            -e FORGE_RUSTC_CACHE_DIR="$d/rustc-store")
    fi
elif [ "$warm" = 1 ]; then
    echo "ci-image-hand-run: warm-store needs $wrapper" >&2
    exit 2
fi

if [ "$warm" = 1 ]; then
    # The packages and excludes of the ci lane (scripts/ci-gates.sh): the workspace without nexum and Wham.
    excludes=(--exclude nexum)
    for p in wham-core wham-elements wham-font wham-ui ui-core ui-wasm wham-test wham-cdp melt-example-wham-demo; do
        excludes+=(--exclude "$p")
    done
    if [ $# -eq 0 ]; then set -- --workspace "${excludes[@]}"; fi
    set -- cargo test --locked --offline "$@" --no-run
fi

image=monorepo-ci
proof_dir=""
if [ "$warm" = 0 ]; then
    tree_id=$(gate_tree_id)
    image_id=$(gate_image_id)
    if [ -n "$tree_id" ] && [ -n "$image_id" ]; then
        # The run uses the image it measured, so a rebuild during the run cannot put two images under one proof.
        image=sha256:$image_id
        proof_dir=$HOME/tmp/monorepo-gate-proofs/$tree_id-$image_id
        mkdir -p "$proof_dir"
        args+=(-e GATE_TREE_ID="$tree_id" -e GATE_IMAGE_ID="$image_id")
        if [ "${CI_FULL:-0}" != 1 ]; then
            args+=(-v "$proof_dir:$proof_dir:ro" -e GATE_PROOF_DIR="$proof_dir")
        fi
    else
        echo "ci-image-hand-run: no tree id or image id, so this run reuses no step and writes no proof" >&2
    fi
fi
if [ -n "${CI_FULL:-}" ]; then args+=(-e CI_FULL="$CI_FULL"); fi
# scripts/ci-gates.sh in the container never keeps proofs of its own: this script does, under the image's id.
args+=(-e CI_HOST_PROOFS=off)
args+=(-e CI_LEDGER=off)
ledger_start --tree "${tree_id:-}"
if [ -n "${GATE_PACKAGE_PLAN:-}" ]; then set -- bash -c 'exec "$@" 2>&1' package-run "$@"; fi

if [ -z "$proof_dir" ]; then
    gate_log=$d/.gate.log
    docker run "${args[@]}" "$image" "$@" | tee "$gate_log" && run_rc=0 || run_rc=$?
    exit "$run_rc"
fi

# The proofs come from the step markers in the run's output, so the output is kept as it streams.
mkdir -p "$logs_dir"
gate_log=$logs_dir/gate.log
set +e
docker run "${args[@]}" "$image" "$@" | tee "$gate_log"
rc=${PIPESTATUS[0]}
run_rc=$rc
set -e
if [ "$(gate_tree_id)" != "$tree_id" ]; then
    echo "ci-image-hand-run: the tree changed during the run, so it writes no proof" >&2
elif [ -n "${GATE_PACKAGE_PLAN:-}" ]; then
    python3 "$PWD/scripts/gate-proofs.py" write-binaries --plan "$GATE_PACKAGE_PLAN" --log "$gate_log" \
        --root "$HOME/tmp/monorepo-gate-proofs" --tree "$tree_id" --toolchain "$image_id" --time "$run_time" \
        --target-dir "$d/target" --rc "$rc" ||
        echo "ci-image-hand-run: could not write the test binary proofs" >&2
    exit "$rc"
else
    python3 "$PWD/scripts/gate-proofs.py" write "$gate_log" "$proof_dir" "$tree_id" "$image_id" "$run_time" ||
        echo "ci-image-hand-run: could not write the step proofs" >&2
fi
exit "$rc"
