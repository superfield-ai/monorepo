#!/usr/bin/env bash
# scripts/ci-image-hand-run.sh — run one command in the monorepo-ci image by hand, with no egress, as your own user.
# docs/engineering-strategy.md, "Running the gates in the CI image by hand", says why each mount is here.
#
#   bash scripts/ci-image-hand-run.sh seed            # once per host, on the host, with network
#   bash scripts/ci-image-hand-run.sh <command...>    # in the image, such as: bash scripts/ci-gates.sh docs
#
# Run it from the worktree or checkout under test. Build the image first: docker build -t monorepo-ci -f ci/Dockerfile .
# The build dir is removed when the script ends. Its logs are copied first to
# ~/tmp/monorepo-hand-run-logs/<worktree name>/<UTC time>-<pid>/, and the script prints that path
# (build-logs-kept-on-every-cleanup-path). A log is what `forgectl adopt-merged` keeps: a file directly in the
# build dir or in its target/ with the extension log, out, txt, md, json, jsonl, tsv or xml (hidden files
# excluded), and every file under a logs, ccsd-evidence or nextest directory there. Symlinks are never followed.
set -euo pipefail

if [ $# -eq 0 ]; then
    echo "usage: ci-image-hand-run.sh seed | <command...>" >&2
    exit 2
fi

cd "$(git rev-parse --show-toplevel)"
d=$HOME/tmp/monorepo-ci-user/$(basename "$PWD")
name=$(basename "$PWD")
# The user's melt image store, found as melt testpg finds it (melt-runtime src/plain.rs, base_dir).
images=${MELT_TEST_RUNTIME_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/melt}/images
mkdir -p "$d/home" "$d/target" "$d/melt/images" "$d/rustc-store"

# Copy the run's logs out of the build dir, then print where they are. Never fails the run.
keep_logs() (
    set +e
    [ -d "$d" ] || exit 0
    cd "$d" || exit 0
    chmod -R u+rwX . 2>/dev/null
    dest=$HOME/tmp/monorepo-hand-run-logs/$name/$(date -u +%Y%m%dT%H%M%SZ)-$$
    list=$(mktemp "$HOME/tmp/hand-run-logs.XXXXXX") || {
        echo "ci-image-hand-run: cannot list the logs, so the build dir $d is kept" >&2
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
        echo "ci-image-hand-run: cannot read every log, so the build dir $d is kept" >&2
        rm -f "$list"
        exit 1
    fi
    if [ -s "$list" ]; then
        if mkdir -p "$dest" && xargs -0 -a "$list" cp --parents -P -p -t "$dest"; then
            echo "ci-image-hand-run: logs kept in $dest" >&2
        else
            echo "ci-image-hand-run: could not copy the logs to $dest, so the build dir $d is kept" >&2
            rm -f "$list"
            exit 1
        fi
    fi
    rm -f "$list"
)
# Release the build dir, but only after its logs are safe: a failed copy keeps the dir.
release_build_dir() {
    if keep_logs; then
        chmod -R u+rwX "$d" 2>/dev/null || true
        rm -rf "$d"
    fi
}
trap release_build_dir EXIT

if [ "$1" = seed ] && [ $# -eq 1 ]; then
    CARGO_TARGET_DIR="$d/target" cargo run --locked -q -p melt-runtime --example seed_test_images
    exit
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
    args+=(-v "$wrapper:/usr/local/bin/forge-rustc-cache:ro" -e RUSTC_WRAPPER=/usr/local/bin/forge-rustc-cache
        -v "$store:$store:ro" -e FORGE_RUSTC_CACHE_READ_ONLY_DIR="$store"
        -e FORGE_RUSTC_CACHE_DIR="$d/rustc-store")
fi

docker run "${args[@]}" monorepo-ci "$@"
