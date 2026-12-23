#!/usr/bin/env bash
# The driver of tests/init_host_cred_users_hand_run.rs (feature melt-init-host-starts-ccsd-roles-as-their-own-users;
# "The CCSD roles under their own users" in melt/docs/design/deploy.md). A hand run, advisory, never CI.
#
#   bash melt/crates/melt-cli/tests/init_host_cred_users_hand_run.sh all [LOG]
#       build, then run. LOG defaults to ~/tmp/monorepo-hand-run-logs/init-host-cred-users-<UTC time>.log. A log that
#       is evidence is copied to ccsd/docs/hand-runs/.
#   ... build    through scripts/ci-image-hand-run.sh, as your own user: melt and the test binary, into the worktree's
#                build dir ~/tmp/monorepo-ci-user/<worktree>.
#   ... run [LOG]
#
# The host is a throwaway monorepo-ci container without network, never the developer host. Its root is the
# container's own. It makes the accounts CALLER 52001, CORE 52002 and SEAL 52003 and the site /w/site, then runs the
# tests as CALLER with the ambient capabilities CAP_SETUID, CAP_SETGID and CAP_KILL and no other.
#
# A container that hangs ends `run` with an error within CRED_USERS_LIMIT_SECS (default 1000). `run` then removes its
# own container by the name it gave it: CRED_USERS_CONTAINER, or init-host-cred-users-<pid>.
set -euo pipefail

CALLER=52001 CORE=52002 SEAL=52003
NAME=init_host_cred_users_hand_run
SELF_REL=melt/crates/melt-cli/tests/$NAME.sh

cmd=${1:-}
shift || true

host_paths() {
    wt=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
    d=$HOME/tmp/monorepo-ci-user/$(basename "$wt")
}

tree_state() {
    echo "$(git -C "$wt" rev-parse HEAD) ($(git -C "$wt" status --porcelain | wc -l) changed files)"
}

build() {
    host_paths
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

# bounded_container NAME SECS ARG...: `docker run --rm --name NAME ARG...`, which returns within SECS. On a hang it
# removes the container and returns 124. The end of a hung docker client (5 s) and the removal (20 s, 5 s more to end
# a removal that hangs too) are part of SECS.
bounded_container() {
    local name=$1 secs=$2 reserve=30 began=$SECONDS code=0
    shift 2
    [ "$secs" -gt "$reserve" ] || { echo "the container's time limit is over $reserve s, not $secs" >&2; return 2; }
    timeout -k 5 $((secs - reserve)) docker run --rm --name "$name" "$@" || code=$?
    # `timeout` exits 124, or 137 when it had to kill. The container's own exit can be either, so the clock decides.
    if [ "$code" = 0 ] || [ $((SECONDS - began)) -lt $((secs - reserve)) ]; then
        return "$code"
    fi
    echo "container start: \`docker run --name $name\` did not end in $((secs - reserve)) s" >&2
    # A daemon that is slow to create the container can still make it after the removal found none, so say so.
    local said
    if ! said=$(timeout -k 5 20 docker rm -f "$name" 2>&1) || [[ "$said" == *"No such container"* ]]; then
        echo "the removal did not find it or failed ($said): check later with \`docker rm -f $name\`" >&2
    fi
    return 124
}

run() {
    host_paths
    local log=${1:-$HOME/tmp/monorepo-hand-run-logs/init-host-cred-users-$(date -u +%Y%m%dT%H%M%SZ).log}
    [ -s "$d/target/$NAME/test-bin.txt" ] || { echo "nothing built in $d/target: run build first" >&2; exit 2; }
    mkdir -p "$(dirname "$log")"
    local name=${CRED_USERS_CONTAINER:-init-host-cred-users-$$} secs=${CRED_USERS_LIMIT_SECS:-1000}
    local flags=(--init --pull never --network none --user 0 --entrypoint /bin/bash
        --tmpfs "/w:rw,exec,mode=755,size=1g" -v "$d/target:/target:ro" -v "$wt:$wt:ro" -w /)
    {
        echo "Hand run of melt/crates/melt-cli/tests/$NAME.rs, $(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo "worktree $wt at $(tree_state)"
        echo "built from $(cat "$d/target/$NAME/built-from.txt")"
        echo "feature melt-init-host-starts-ccsd-roles-as-their-own-users, proven by ccsd-roles-run-under-three-real-accounts"
        echo "host kernel $(uname -r); image monorepo-ci $(timeout -k 1 4 docker image inspect --format '{{.Id}}' monorepo-ci)"
        echo "accounts CALLER $CALLER, CORE $CORE, SEAL $SEAL; not --privileged, no --device, no sudo; limit $secs s"
        echo "command docker run --rm --name $name ${flags[*]} monorepo-ci $wt/$SELF_REL inside"
    } | tee "$log"
    set +e
    # 5 s of the limit are the image inspect's.
    bounded_container "$name" $((secs - 5)) "${flags[@]}" monorepo-ci "$wt/$SELF_REL" inside 2>&1 | tee -a "$log"
    local code=${PIPESTATUS[0]}
    set -e
    echo "run exit $code; log $log" | tee -a "$log"
    return "$code"
}

# ---- inside the container, as its root ---------------------------------------------------------------------

inside() {
    [ "$(id -u)" = 0 ] || { echo "inside runs as the container's root" >&2; exit 2; }
    local a s=/w/site
    for a in $CALLER:hcaller $CORE:hcore $SEAL:hseal; do
        groupadd -g "${a%%:*}" "${a##*:}"
        useradd -u "${a%%:*}" -g "${a%%:*}" -M -d / "${a##*:}"
        id "${a%%:*}"
    done
    # What the operator makes: Melt makes no directory for another user. The seal service's socket directory lets
    # core's group through, and its socket has that group (--socket-gid).
    install -d -m 755 $s
    install -d -o $CALLER -g $CALLER -m 700 $s/caller
    install -d -o $CORE -g $CORE -m 711 $s/run
    install -d -o $CORE -g $CORE -m 700 $s/var
    install -d -o $SEAL -g $CORE -m 710 $s/seal
    install -d -o $SEAL -g $SEAL -m 700 $s/key
    cat >$s/f.yaml <<YAML
socket: $s/run/core.sock
store: $s/var/store
state: $s/caller/state
users:
  core: $CORE
  service: $SEAL
  allow: [$CALLER]
  admin: [$CALLER]
seal: { socket: $s/seal/s.sock, uid: $SEAL, dir: $s/key }
start:
  - role: seal-service
    user: "$SEAL:$CORE"
    args: ["--socket-gid", "$CORE"]
  - role: core
YAML
    chmod 644 $s/f.yaml
    cat $s/f.yaml
    ls -lan $s
    set +e
    (cd $s/caller && setpriv --reuid $CALLER --regid $CALLER --clear-groups --inh-caps +setuid,+setgid,+kill \
        --ambient-caps +setuid,+setgid,+kill env -i PATH="$PATH" HOME=/ RUST_BACKTRACE=1 \
        CRED_USERS_UIDS=$CALLER,$CORE,$SEAL CRED_USERS_SITE=$s \
        timeout 900 "$(cat /target/$NAME/test-bin.txt)" --ignored --test-threads=1 --nocapture)
    local code=$?
    set -e
    for a in keeper seal-service core; do
        echo "---- $a.log"
        cat "$s/caller/state/$a.log" || true
    done
    echo "test exit $code"
    return $code
}

case "$cmd" in
    build) build ;;
    build-in-image) build_in_image ;;
    run) run "$@" ;;
    all)
        build
        run "$@"
        ;;
    inside) inside ;;
    *)
        echo "usage: $0 all [LOG] | build | run [LOG]" >&2
        exit 2
        ;;
esac
