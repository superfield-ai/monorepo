#!/usr/bin/env bash
# Runs a command under the disk stall profile CCSD's time bounds are measured under
# (ccsd/docs/testing-design.md, "Time bounds under disk stall"): busy-loop CPU burners and disk writers,
# each writing one file of 256 MiB and fsyncing it, again every 2 seconds.
#
#   ccsd/crates/core/scripts/disk-stall-profile.sh COMMAND [ARG...]
#
#   STALL_CPU       CPU burners (default 20)
#   STALL_IO        disk writers (default 3)
#   STALL_DIR       where the writers write. Use the file system the command's data is on
#                   (default ${TMPDIR:-$HOME/tmp}/ccsd-disk-stall)
#   STALL_WARMUP    seconds of load before the command starts (default 45)
#   STALL_MAX_SECS  every burner and writer ends by itself after this long (default 5400)
#   STALL_SAMPLE    seconds between load samples (default 10)
#   STALL_GATE      a file to wait for before the load starts, so the build ahead of it runs unloaded
#                   and the caller can first check the host is quiet. Waits at most STALL_GATE_SECS (3600).
#
# Prints "stall start <UTC>", load samples and "stall end <UTC> ... survivors=N" on stdout.
# Exit status: the command's, or 1 when a burner or writer survived, or 75 when the gate never opened.
# It needs no root. It hurts every other process on the host: run it only when nothing else heavy does.
set -uo pipefail

[ $# -gt 0 ] || { echo "usage: disk-stall-profile.sh COMMAND [ARG...]" >&2; exit 2; }
cpu=${STALL_CPU:-20}
io=${STALL_IO:-3}
base=${STALL_DIR:-${TMPDIR:-$HOME/tmp}/ccsd-disk-stall}
warmup=${STALL_WARMUP:-45}
max=${STALL_MAX_SECS:-5400}
every=${STALL_SAMPLE:-10}

if [ -n "${STALL_GATE:-}" ]; then
    echo "stall gate: waiting for $STALL_GATE"
    for ((i = 0; i < ${STALL_GATE_SECS:-3600}; i += 5)); do
        [ -e "$STALL_GATE" ] && break
        sleep 5
    done
    [ -e "$STALL_GATE" ] || { echo "stall gate: $STALL_GATE never appeared" >&2; exit 75; }
fi

mkdir -p "$base"
dir=$(mktemp -d "$base/writers.XXXXXX")
groups=()
sampler=

sample() {
    echo "stall load $(date -u +%FT%TZ) loadavg=$(cut -d' ' -f1-3 /proc/loadavg | tr ' ' ,)" \
        "io_some_avg10=$(sed -n 's/^some avg10=\([0-9.]*\).*/\1/p' /proc/pressure/io 2>/dev/null)" \
        "io_full_avg10=$(sed -n 's/^full avg10=\([0-9.]*\).*/\1/p' /proc/pressure/io 2>/dev/null)"
}

# Starts "$@" as the leader of its own process group, which ends by itself after $max seconds.
start() {
    setsid timeout -k 5 "$max" "$@" </dev/null >/dev/null 2>&1 &
    groups+=($!)
}

cleanup() {
    local status=$? survivors=0 g
    trap - EXIT
    [ -n "$sampler" ] && kill "$sampler" 2>/dev/null
    for g in "${groups[@]}"; do kill -TERM -- "-$g" 2>/dev/null; done
    sleep 1
    for g in "${groups[@]}"; do
        kill -KILL -- "-$g" 2>/dev/null
    done
    for g in "${groups[@]}"; do wait "$g" 2>/dev/null; done
    for ((i = 0; i < 100; i++)); do
        survivors=0
        for g in "${groups[@]}"; do kill -0 -- "-$g" 2>/dev/null && survivors=$((survivors + 1)); done
        [ "$survivors" = 0 ] && break
        sleep 0.2
    done
    rm -rf "$dir"
    sample
    echo "stall end $(date -u +%FT%TZ) status=$status survivors=$survivors"
    [ "$survivors" = 0 ] || status=1
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

echo "stall start $(date -u +%FT%TZ) cpu=$cpu io=$io warmup=${warmup}s max=${max}s cpus=$(nproc) dir=$dir"
sample
for ((i = 0; i < cpu; i++)); do
    start bash -c 'while :; do :; done'
done
for ((i = 0; i < io; i++)); do
    # shellcheck disable=SC2016 # $1 is the writer's own argument.
    start bash -c 'while :; do dd if=/dev/zero of="$1" bs=1M count=256 conv=fsync status=none; sleep 2; done' \
        _ "$dir/writer$i"
done
(while sleep "$every"; do sample; done) &
sampler=$!
sleep "$warmup"
sample
"$@"
