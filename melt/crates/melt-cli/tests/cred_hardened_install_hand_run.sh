#!/usr/bin/env bash
# The driver of tests/cred_hardened_install_hand_run.rs (feature ccsd-hardened-start-passes-every-control, ccsd ADR
# 0030). A hand run, advisory, never CI.
#
#   bash melt/crates/melt-cli/tests/cred_hardened_install_hand_run.sh all [LOG]
#       build, then run. LOG defaults to ~/tmp/monorepo-hand-run-logs/cred-hardened-install-<UTC time>.log. A log that
#       is evidence is copied to ccsd/docs/hand-runs/.
#   ... build    through scripts/ci-image-hand-run.sh, as your own user: melt and the test binary, into the worktree's
#                build dir ~/tmp/monorepo-ci-user/<worktree>.
#   ... run [LOG]
#
# The host is a throwaway monorepo-ci container without network, never the developer host. The test runs as the
# container's own root, which is the operator of the install plan. The container has Docker's default capabilities. The
# host's installed fastenv-ns, which root owns, is mounted read-only. /srv/ccsd is a nosuid,nodev,noexec tmpfs for the
# store and core's socket. /srv/ccsd-exec is the same without noexec, for the test of the broken mount.
# The image's own entrypoint refuses uid 0, because CI never runs as root, so the test binary takes its place.
#
# A container that has not ended after CRED_HARDENED_LIMIT_SECS (default 600) is removed by its own name.
set -euo pipefail

NAME=cred_hardened_install_hand_run
SELF_REL=melt/crates/melt-cli/tests/$NAME.sh
LAUNCHER=/usr/local/libexec/fastenv

cmd=${1:-}
shift || true
wt=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
d=$HOME/tmp/monorepo-ci-user/$(basename "$wt")

tree_state() {
    echo "$(git -C "$wt" rev-parse HEAD) with $(git -C "$wt" status --porcelain | wc -l) changed files"
}

build() {
    local from
    from=$(tree_state)
    (cd "$wt" && bash scripts/ci-image-hand-run.sh bash "$SELF_REL" build-in-image)
    echo "$from" >"$d/target/$NAME/built-from.txt"
}

# In the monorepo-ci image, as the invoking user, with CARGO_TARGET_DIR=/target.
build_in_image() {
    [ "${CARGO_TARGET_DIR:-}" = /target ] || { echo "build-in-image runs only in the CI image (scripts/ci-image-hand-run.sh)" >&2; exit 2; }
    local out=/target/$NAME
    mkdir -p "$out"
    cargo test --locked --offline -p melt-cli --test $NAME --no-run --message-format=json >"$out/build.json"
    python3 -I -c '
import json, sys
for line in open(sys.argv[1]):
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m["target"]["name"] == sys.argv[2]:
        print(m["executable"])
' "$out/build.json" $NAME >"$out/test-bin.txt"
    [ -s "$out/test-bin.txt" ] || { echo "no test binary in the build output" >&2; exit 1; }
    echo "built: $(cat "$out/test-bin.txt")"
}

run() {
    local log=${1:-$HOME/tmp/monorepo-hand-run-logs/cred-hardened-install-$(date -u +%Y%m%dT%H%M%SZ).log}
    local limit=${CRED_HARDENED_LIMIT_SECS:-600} name=${CRED_HARDENED_CONTAINER:-cred-hardened-install-$$} code=0
    [ -s "$d/target/$NAME/test-bin.txt" ] || { echo "nothing built in $d/target: run build first" >&2; exit 2; }
    [ -x "$LAUNCHER/fastenv-ns" ] || { echo "no installed $LAUNCHER/fastenv-ns on this host" >&2; exit 2; }
    mkdir -p "$(dirname "$log")"
    local flags=(--rm --init --pull never --network none --user 0 --ulimit memlock=-1 --ulimit core=0
        --tmpfs /srv/ccsd:rw,nosuid,nodev,noexec,mode=755,size=256m
        --tmpfs /srv/ccsd-exec:rw,nosuid,nodev,exec,mode=755,size=64m
        --tmpfs /w:rw,nosuid,nodev,noexec,mode=755,size=256m
        -v "$LAUNCHER:$LAUNCHER:ro" -v "$d/target:/target:ro" -w / -e CRED_HARDENED_CONTAINER=1
        --entrypoint "$(cat "$d/target/$NAME/test-bin.txt")")
    {
        echo "Hand run of melt/crates/melt-cli/tests/$NAME.rs, $(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo "worktree $wt at $(tree_state)"
        echo "built from $(cat "$d/target/$NAME/built-from.txt")"
        echo "host kernel $(uname -r); container flags: ${flags[*]}"
        echo "Not --privileged, no --device, no sudo. The container's root is the operator."
    } | tee "$log"
    timeout -k 10 "$limit" docker run --name "$name" "${flags[@]}" monorepo-ci \
        --ignored --test-threads=1 --nocapture 2>&1 | tee -a "$log" || code=$?
    if [ "$code" = 124 ] || [ "$code" = 137 ]; then
        echo "the container did not end in $limit s" | tee -a "$log"
        timeout -k 5 30 docker rm -f "$name" >&2 || echo "container $name may be left" >&2
    fi
    echo "run exit $code; log $log" | tee -a "$log"
    return "$code"
}

case "$cmd" in
    build) build ;;
    build-in-image) build_in_image ;;
    run) run "$@" ;;
    all)
        build
        run "$@"
        ;;
    *)
        echo "usage: $0 all [LOG] | build | run [LOG]" >&2
        exit 2
        ;;
esac
