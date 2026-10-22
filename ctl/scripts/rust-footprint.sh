#!/bin/sh
# rust-footprint.sh: what building and testing a small Rust program costs a
# machine, in bytes by category and in seconds, under plain cargo defaults or
# the superfield defaults (ci/rust-defaults.config.toml).
#
#   scripts/rust-footprint.sh <fixture> <plain|superfield|config.toml> <scratch-dir>
#   scripts/rust-footprint.sh --table <scratch-dir>        # every fixture, both modes
#
# Everything the build writes goes under <scratch-dir>: its own CARGO_HOME
# (so the registry numbers are this build's alone) and its own target
# directory, never the repository's. Needs the network once, for `cargo
# fetch`; the timed build is offline. Prints key=value lines, or with --table
# a markdown table.
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
fixtures="$root/fixtures/rust-footprint"
defaults="$root/ci/rust-defaults.config.toml"

bytes() { du -s --block-size=1 "$1" 2>/dev/null | cut -f1 | grep . || echo 0; }
now() { date +%s.%N; }
secs() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1f", b - a }'; }

measure() {
    fixture=$1 mode=$2 scratch=$3
    [ -d "$fixtures/$fixture" ] || { echo "no fixture $fixture" >&2; exit 2; }
    work="$scratch/$fixture-$(basename "$mode" .toml)"
    rm -rf "$work"
    mkdir -p "$work"
    cp -R "$fixtures/$fixture" "$work/src"
    export CARGO_HOME="$work/cargo-home"
    export CARGO_TARGET_DIR="$work/target"
    export CARGO_TERM_COLOR=never
    unset CARGO_INCREMENTAL RUSTFLAGS CARGO_BUILD_RUSTFLAGS
    cfg=""
    case $mode in
        plain) ;;
        superfield) cfg="--config $defaults" ;;
        # A single cargo config file under measurement (an ablation).
        *.toml) cfg="--config $(cd "$(dirname "$mode")" && pwd)/$(basename "$mode")" ;;
    esac
    cd "$work/src"
    # shellcheck disable=SC2086
    cargo fetch --locked $cfg >/dev/null 2>&1 || {
        echo "rust-footprint: cargo fetch failed (the network is needed once per fixture)" >&2
        exit 3
    }
    t0=$(now)
    # shellcheck disable=SC2086
    cargo build --locked --offline $cfg >/dev/null 2>&1
    # shellcheck disable=SC2086
    cargo test --locked --offline $cfg >/dev/null 2>&1
    t1=$(now)
    # Warm: one source file touched, everything else already built.
    first=$(find . -name '*.rs' -path '*src*' | head -n1)
    printf '\n' >> "$first"
    t2=$(now)
    # shellcheck disable=SC2086
    cargo build --locked --offline $cfg >/dev/null 2>&1
    # shellcheck disable=SC2086
    cargo test --locked --offline $cfg >/dev/null 2>&1
    t3=$(now)
    exe=$(find "$work/target/debug" -maxdepth 1 -type f -perm -u+x -size +1k | head -n1)
    echo "fixture=$fixture"
    echo "mode=$mode"
    echo "rustc=$(rustc --version)"
    echo "cold_secs=$(secs "$t0" "$t1")"
    echo "warm_secs=$(secs "$t2" "$t3")"
    echo "target_bytes=$(bytes "$work/target")"
    echo "incremental_bytes=$(bytes "$work/target/debug/incremental")"
    echo "registry_cache_bytes=$(bytes "$work/cargo-home/registry/cache")"
    echo "registry_src_bytes=$(bytes "$work/cargo-home/registry/src")"
    echo "git_bytes=$(bytes "$work/cargo-home/git")"
    echo "exe_bytes=$( [ -n "$exe" ] && stat -c %s "$exe" || echo 0 )"
    total=$(( $(bytes "$work/target") + $(bytes "$work/cargo-home") ))
    echo "total_bytes=$total"
}

mb() { awk -v b="$1" 'BEGIN { printf "%.1f", b / 1048576 }'; }

if [ "${1:-}" = "--table" ]; then
    scratch=${2:?scratch dir}
    mkdir -p "$scratch"
    echo "| fixture | mode | cold s | warm s | target MB | incremental MB | registry cache MB | registry src MB | exe MB | total MB |"
    echo "|---|---|---|---|---|---|---|---|---|---|"
    for fixture in hello cli service workspace; do
        for mode in plain superfield; do
            out=$("$0" "$fixture" "$mode" "$scratch")
            get() { printf '%s\n' "$out" | sed -n "s/^$1=//p"; }
            echo "| $fixture | $mode | $(get cold_secs) | $(get warm_secs) | $(mb "$(get target_bytes)") | $(mb "$(get incremental_bytes)") | $(mb "$(get registry_cache_bytes)") | $(mb "$(get registry_src_bytes)") | $(mb "$(get exe_bytes)") | $(mb "$(get total_bytes)") |"
            rm -rf "$scratch/$fixture-$mode"
        done
    done
    exit 0
fi

fixture=${1:?fixture}
mode=${2:?plain|superfield}
scratch=${3:?scratch dir}
case $mode in plain | superfield | *.toml) ;; *) echo "mode must be plain, superfield or a .toml config file" >&2; exit 2 ;; esac
mkdir -p "$scratch"
measure "$fixture" "$mode" "$scratch"
