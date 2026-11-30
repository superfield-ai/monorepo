#!/usr/bin/env bash
# Builds CCSD's test binaries, loops the named suites side by side under disk-stall-profile.sh, and prints every
# run's result and how long each bounded operation took (ccsd/docs/testing-design.md, "Time bounds under disk
# stall"). The profile of that section is one lane per suite:
#
#   bash scripts/ci-image-hand-run.sh bash ccsd/crates/core/scripts/disk-stall-measure.sh ROUNDS LANE...
#
#   ROUNDS  how many times each suite must run
#   LANE    SUITE[,SUITE...]: suites run one after another. Lanes run side by side. A lane that has run its
#           suites ROUNDS times keeps going until every lane has, so the load holds for every counted run.
#   SUITE   a ccsd-core integration test (seal_wire_process), or lib=TEST_PATH for one ccsd-core unit test,
#           or lib=MODULE:: for every unit test whose path holds it
#
# The STALL_ variables of disk-stall-profile.sh apply (STALL_CPU=0 STALL_IO=0 gives an unloaded run). Test data
# and the writers go under TMPDIR, which must be on a disk, not on a memory file system.
# Output lines: "run ..." per run, a failed run's whole output between "----- " lines, "suite ..." tallies,
# "timing ..." percentiles per operation, and the raw "raw ..." lines behind them. Times are whole operations as
# the caller saw them, from the `test-bound-timing` feature (ccsd/crates/core/src/bound_timing.rs).
# Exit status: 0 only when every run of every suite passed and ran at least one test.
set -uo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)
self=$root/ccsd/crates/core/scripts/disk-stall-measure.sh
log=/dev/shm/ccsd-bound-timing.log
max=${STALL_MAX_SECS:-5400}

# ---- the part that runs under load -------------------------------------------

if [ "${1:-}" = --loop ]; then
    state=$2 rounds=$3
    shift 3
    lanes=$#
    deadline=$((SECONDS + max - ${STALL_WARMUP:-45} - 60))

    run_one() {
        local suite=$1 n=$2 bin args=() out t0 s0 rc load0 hi sampler result
        case $suite in
        lib=*::) bin=$(cat "$state/bin.lib") args=("${suite#lib=}") ;;
        lib=*) bin=$(cat "$state/bin.lib") args=(--exact "${suite#lib=}") ;;
        *) bin=$(cat "$state/bin.$suite") ;;
        esac
        out=$state/out.$BASHPID
        : >"$out.load"
        (while sleep 2; do cut -d' ' -f1 /proc/loadavg >>"$out.load"; done) &
        sampler=$!
        load0=$(cut -d' ' -f1 /proc/loadavg) t0=$(date -u +%FT%TZ) s0=$SECONDS
        (cd "$root/ccsd/crates/core" &&
            CARGO_MANIFEST_DIR=$PWD exec setsid -w timeout -k 10 900 "$bin" "${args[@]}") >"$out" 2>&1
        rc=$?
        kill "$sampler" 2>/dev/null
        wait "$sampler" 2>/dev/null
        cut -d' ' -f1 /proc/loadavg >>"$out.load"
        hi=$(sort -g "$out.load" | tail -1)
        result=$(grep '^test result' "$out" | tail -1)
        # A filter that matches nothing is a failed run, not a pass.
        [ "$rc" = 0 ] && ! grep -q '^test result: ok\. [1-9]' <<<"$result" && rc=no-test-ran
        (
            flock 9
            echo "run $suite $n start=$t0 secs=$((SECONDS - s0)) exit=$rc load_start=$load0 load_max=$hi result=[$result]"
            if [ "$rc" != 0 ]; then
                echo "----- begin output: $suite run $n"
                cat "$out"
                echo "----- end output: $suite run $n"
            fi
            echo "$suite $n $rc" >>"$state/results"
        ) 9>"$state/lock"
        rm -f "$out" "$out.load"
    }

    lane() {
        local id=$1 round suite
        IFS=, read -ra suites <<<"$2"
        for ((round = 1; ; round++)); do
            for suite in "${suites[@]}"; do
                if [ "$round" -gt "$rounds" ] && [ "$(find "$state" -name 'done.*' | wc -l)" -ge "$lanes" ]; then
                    return
                fi
                if [ "$SECONDS" -ge "$deadline" ]; then
                    echo "lane $id: the load ends soon (STALL_MAX_SECS=$max): stopped in round $round"
                    touch "$state/expired" "$state/done.$id"
                    return
                fi
                run_one "$suite" "$round"
            done
            [ "$round" -ge "$rounds" ] && touch "$state/done.$id"
        done
    }

    i=0
    for l in "$@"; do
        i=$((i + 1))
        lane "$i" "$l" &
    done
    wait
    status=0
    for l in "$@"; do
        IFS=, read -ra suites <<<"$l"
        for suite in "${suites[@]}"; do
            awk -v s="$suite" -v r="$rounds" '$1 == s { n++; if ($3 != 0) f++; else if ($2 <= r) c++ }
                END { printf "suite %s runs=%d failed=%d counted_passes=%d of %d\n", s, n, f, c, r; exit !(f == 0 && c == r) }' \
                "$state/results" || status=1
        done
    done
    [ -e "$state/expired" ] && status=1
    exit "$status"
fi

# ---- build, run, report ------------------------------------------------------

[ $# -ge 2 ] || { echo "usage: disk-stall-measure.sh ROUNDS LANE..." >&2; exit 2; }
rounds=$1
shift
export TMPDIR=${TMPDIR:-$HOME/t}
mkdir -p "$TMPDIR"
state=$(mktemp -d "$TMPDIR/stall-state.XXXXXX")
trap 'rm -rf "$state" "$log"' EXIT
cd "$root" || exit 1

echo "measure head $(git rev-parse HEAD 2>/dev/null)$(git diff --quiet HEAD 2>/dev/null || echo +dirty) rounds=$rounds lanes=$*"
cargo build --locked -p ccsd-audit --bins || exit 1
cargo test --locked -p ccsd-core --no-run 2>&1 | tee "$state/build.log" || exit 1
for l in "$@"; do
    IFS=, read -ra suites <<<"$l"
    for suite in "${suites[@]}"; do
        case $suite in
        lib=*) name=lib target='unittests src/lib\.rs' ;;
        *) name=$suite target="tests/$suite\\.rs" ;;
        esac
        bin=$(sed -n "s#^ *Executable $target (\(.*\))\$#\1#p" "$state/build.log" | head -1)
        [ -n "$bin" ] || { echo "no test binary for $suite" >&2; exit 1; }
        realpath "$bin" >"$state/bin.$name"
    done
done

: >"$log" || exit 1
bash "$root/ccsd/crates/core/scripts/disk-stall-profile.sh" bash "$self" --loop "$state" "$rounds" "$@"
status=$?

# Percentiles per bound, program and operation (the wire message type or the seal operation).
awk '{ p = $3; sub(/-[0-9a-f]+$/, "", p); print $2, p, $4, $5, $6 }' "$log" |
    sort -k1,1 -k2,2 -k3,3n -k4,4n |
    awk 'function rank(q,   i) { i = int(n * q); if (i < n * q) i++; return v[i] / 1000 }
        function flush() { if (n) printf "timing %s n=%d p50_ms=%.1f p90_ms=%.1f p99_ms=%.1f max_ms=%.1f over_2500ms=%d over_5000ms=%d over_10000ms=%d err=%d\n",
            key, n, rank(0.5), rank(0.9), rank(0.99), v[n] / 1000, a, b, c, e }
        { k = $1 " " $2 " op=" $3 }
        k != key { flush(); key = k; n = a = b = c = e = 0 }
        { v[++n] = $4; if ($4 > 2500000) a++; if ($4 > 5000000) b++; if ($4 > 10000000) c++; if ($5 == "err") e++ }
        END { flush() }'
sed 's/^/raw /' "$log"
echo "measure end $(date -u +%FT%TZ) status=$status"
exit "$status"
