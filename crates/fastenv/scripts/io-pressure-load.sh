#!/usr/bin/env bash
# Raise the host's io pressure for a bounded time, for the grant-host run of `fastenv record-profile`
# under io load (tests/record_profile.rs).
#
# Usage: io-pressure-load.sh SECONDS DIR
#
# Needs fio. Buffered writers build a backlog of dirty pages and synchronous writers stall on the disk.
# Every file is written under DIR, which must be absent or empty, and DIR is removed on exit. The files
# take about 16 GiB. The run ends by itself after SECONDS, or at once on SIGTERM or SIGINT.
# IO_LOAD_BUFFERED_JOBS (default 8, 1 GiB each) and IO_LOAD_SYNC_JOBS (default 64, 128 MiB each) set the
# writer counts.
set -euo pipefail
secs=${1:?usage: io-pressure-load.sh SECONDS DIR}
dir=${2:?usage: io-pressure-load.sh SECONDS DIR}
command -v fio >/dev/null || { echo "io-pressure-load: fio is not installed" >&2; exit 2; }
mkdir -p "$dir"
[ -z "$(ls -A "$dir")" ] || { echo "io-pressure-load: $dir is not empty" >&2; exit 2; }
fio_pid=
cleanup() {
    if [ -n "$fio_pid" ]; then
        kill "$fio_pid" 2>/dev/null || true
        wait "$fio_pid" 2>/dev/null || true
    fi
    rm -rf -- "$dir"
}
trap cleanup EXIT
trap 'exit 0' TERM INT
timeout --kill-after=10 "$((secs + 30))" fio --directory="$dir" --time_based --runtime="$secs" --minimal \
    --name=buffered --rw=write --bs=1M --size=1G --numjobs="${IO_LOAD_BUFFERED_JOBS:-8}" --ioengine=psync \
    --name=syncw --rw=randwrite --bs=4k --size=128M --numjobs="${IO_LOAD_SYNC_JOBS:-64}" --ioengine=psync \
    --fdatasync=1 >/dev/null &
fio_pid=$!
wait "$fio_pid"
