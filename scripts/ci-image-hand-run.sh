#!/usr/bin/env bash
# scripts/ci-image-hand-run.sh — run one command in the monorepo-ci image by hand, with no egress, as your own user.
# docs/engineering-strategy.md, "Running the gates in the CI image by hand", says why each mount is here.
#
#   bash scripts/ci-image-hand-run.sh seed            # once per host, on the host, with network
#   bash scripts/ci-image-hand-run.sh <command...>    # in the image, such as: bash scripts/ci-gates.sh docs
#
# Run it from the worktree or checkout under test. Build the image first: docker build -t monorepo-ci -f ci/Dockerfile .
# The build dir is removed when the script ends.
set -euo pipefail

if [ $# -eq 0 ]; then
    echo "usage: ci-image-hand-run.sh seed | <command...>" >&2
    exit 2
fi

cd "$(git rev-parse --show-toplevel)"
d=$HOME/tmp/monorepo-ci-user/$(basename "$PWD")
# The user's melt image store, found as melt testpg finds it (melt-runtime src/plain.rs, base_dir).
images=${MELT_TEST_RUNTIME_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/melt}/images
mkdir -p "$d/home" "$d/target" "$d/melt/images" "$d/rustc-store"
trap 'chmod -R u+rwX "$d" 2>/dev/null || true; rm -rf "$d"' EXIT # release the build dir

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
