#!/usr/bin/env bash
# Throwaway runner for the rootless fastenv spike. Runs every proof as the
# invoking user and prints each command before its key=value output.
#
#   bash crates/fastenv/spike/run.sh            # scratch under ~/tmp/fastenv-spike
#   FASTENV_SPIKE_DIR=<dir> bash run.sh         # another scratch root
#
# Build: gcc -O2 -static -Wall -Wextra -Werror -Wno-format-truncation -o BIN spike.c
# Static linking keeps the confined exec independent of /etc and the loader.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="${FASTENV_SPIKE_DIR:-$HOME/tmp/fastenv-spike}"
run="$root/run-$(date +%Y%m%dT%H%M%S)-$$"
bin="$root/bin/spike"
mkdir -p "$root/bin" "$run"
results="$run/results.txt"

say() { printf '%s\n' "$*" | tee -a "$results"; }
cmd() { say "\$ $*"; }

say "# fastenv spike run: $(date -Is)"
say "# host: $(uname -r) uid=$(id -u) fs: $(stat -f -c %T "$run")"

cmd "gcc -O2 -static -Wall -Wextra -Werror -Wno-format-truncation -o $bin spike.c"
gcc -O2 -static -Wall -Wextra -Werror -Wno-format-truncation \
  -o "$bin" "$here/spike.c"

# Proof 1: reflink attempt, copy, and byte verify on a 256 MiB source.
cmd "spike reflink <run>/reflink 256"
mkdir -p "$run/reflink"
"$bin" reflink "$run/reflink" 256 | tee -a "$results"

# Proof 1b: directory fork as a tree of small files, with cp -a.
cmd "cp -a <run>/tree-src <run>/tree-fork   (2000 files of 4 KiB)"
mkdir -p "$run/tree-src"
for i in $(seq 1 2000); do
  head -c 4096 /dev/urandom >"$run/tree-src/f$i"
done
t0=$EPOCHREALTIME
cp -a "$run/tree-src" "$run/tree-fork"
t1=$EPOCHREALTIME
files=$(find "$run/tree-fork" -type f | wc -l)
bytes=$(du -sb "$run/tree-fork" | cut -f1)
say "proof=reflink step=cp-a-tree result=ok files=$files bytes=$bytes elapsed_us=$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.0f", (b-a)*1e6}')"

# Proof 2: confined exec setup and a clean exec.
ro_args=(--ro /usr --ro "$root/bin")
mkdir -p "$run/rw" "$run/outside"
cmd "spike confine --ro /usr --ro <bin> --rw <run>/rw -- /usr/bin/true"
"$bin" confine "${ro_args[@]}" --rw "$run/rw" -- /usr/bin/true | tee -a "$results"
say "proof=confine step=exec-true exit=${PIPESTATUS[0]}"

# Proof 3: forbidden actions. Confined first, then the unconfined control.
echo top-secret >"$run/outside/secret.txt"
cmd "spike confine ${ro_args[*]} --rw <run>/rw -- spike probe confined <run>/rw <run>/outside"
set +e
"$bin" confine "${ro_args[@]}" --rw "$run/rw" -- \
  "$bin" probe confined "$run/rw" "$run/outside" | tee -a "$results"
confined_rc=${PIPESTATUS[0]}
cmd "spike probe control <run>/rw <run>/outside"
"$bin" probe control "$run/rw" "$run/outside" | tee -a "$results"
control_rc=${PIPESTATUS[0]}
set -e
say "proof=defeat step=summary confined_exit=$confined_rc control_exit=$control_rc"

# Proof 4: cgroup delegation under user@UID.service.
cmd "spike cgroup"
set +e
"$bin" cgroup | tee -a "$results"
cgroup_rc=${PIPESTATUS[0]}
set -e
say "proof=cgroup step=summary exit=$cgroup_rc"

say "# results: $results"
