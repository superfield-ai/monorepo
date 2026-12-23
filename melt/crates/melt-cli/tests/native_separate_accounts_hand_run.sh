#!/usr/bin/env bash
# The driver of tests/native_separate_accounts_hand_run.rs (feature melt-fastenv-separate-accounts; "Separate
# accounts on the fastenv provider" in melt/docs/design/deploy.md). A hand run, advisory, never CI.
#
#   bash melt/crates/melt-cli/tests/native_separate_accounts_hand_run.sh all [LOG] [TEST...]
#       build, then run. LOG defaults to ~/tmp/monorepo-hand-run-logs/fastenv-accounts-<UTC time>.log.
#   bash melt/crates/melt-cli/tests/native_separate_accounts_hand_run.sh build
#       through scripts/ci-image-hand-run.sh, as your own user in the monorepo-ci image: melt, fastenv, ccsd,
#       ccsd-ctl, ccsd-pg-broker and ccsd-seal-service (debug), the test binary, and the static probe
#       (tests/fixtures/fastenv_accounts_probe.rs), into the worktree's build dir ~/tmp/monorepo-ci-user/<worktree>.
#   bash melt/crates/melt-cli/tests/native_separate_accounts_hand_run.sh run [LOG] [TEST...]
#       a throwaway monorepo-ci container, then every test of the file, or the TESTs named (exact names).
#
# The host is a throwaway container, never the developer host: `docker run --rm --network none --user 0
# --security-opt writable-cgroups=true --security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined --cgroupns=private`, with a tmpfs at /w,
# the build dir's target/ and the installed /usr/local/libexec/fastenv mounted read-only. Not --privileged. Its root
# is the container's root, not the host's: it plays the operator. It makes four accounts (ADMIN 52001, BROKER 52002,
# WA 52003, WB 52004), moves its own processes to /init.scope, enables cpu, memory and pids, and gives each workload
# account the systemd delegation shape user.slice/user-<uid>.slice/user@<uid>.service, which fastenv's
# delegation_root looks for. Then, for each workload account, as that account and inside its delegated subtree:
# `fastenv record-profile` (the native-service profile run), its operator file (an endpoint table with a tcp
# readiness endpoint for port 9100 and the outside endpoint egress.test:8443, the node registry, and the grant of
# the principal melt-deploy), `fastenv serve` and `fastenv watchdog` on /w/<account>/fastenv.sock, and the provider
# volume pgb, registered read-only. WA's pgb data directory is given to BROKER: it is WA's broker endpoint
# directory. WB's pgb data directory is a link to it, so job B can try A's broker socket. The operator also starts
# `melt registry serve`, a TLS server for egress.test:8443 (openssl and python3; /etc/hosts sends egress.test and
# undeclared.test to loopback), and builds the probe image with `melt image build`. CCSD, its seal, the broker and
# Postgres are started by the broker test itself, as the administrator. The tests run as ADMIN with CAP_SETUID,
# CAP_SETGID, CAP_CHOWN and CAP_KILL as ambient capabilities and nothing else.
#
# The container's logs (the servers', the registry's, the TLS server's) are printed at the end of the run, so
# everything is in LOG. Nothing is written to the host but LOG. Removing the container removes every account file.
set -euo pipefail

ADMIN=52001 BROKER=52002 WA=52003 WB=52004
EGRESS_PORT=8443 EGRESS_LISTEN=18443 UNDECLARED_LISTEN=18444
VOLUME=pgb
REPO=accounts/probe
SELF_REL=melt/crates/melt-cli/tests/native_separate_accounts_hand_run.sh

cmd=${1:-}
shift || true

host_paths() {
    wt=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
    d=$HOME/tmp/monorepo-ci-user/$(basename "$wt")
    images=${MELT_TEST_RUNTIME_ROOT:-${XDG_CACHE_HOME:-$HOME/.cache}/melt}/images
}

build() {
    host_paths
    (cd "$wt" && bash scripts/ci-image-hand-run.sh bash "$SELF_REL" build-in-image)
}

# In the monorepo-ci image, as the invoking user, with CARGO_TARGET_DIR=/target.
build_in_image() {
    [ "${CARGO_TARGET_DIR:-}" = /target ] || { echo "build-in-image runs only in the CI image (scripts/ci-image-hand-run.sh)" >&2; exit 2; }
    local out=/target/fastenv-accounts
    mkdir -p "$out"
    cargo build --locked --offline -p melt-cli -p fastenv-cli -p ccsd-core \
        --bin melt --bin fastenv --bin ccsd --bin ccsd-ctl --bin ccsd-pg-broker --bin ccsd-seal-service
    cargo test --locked --offline -p melt-cli --test native_separate_accounts_hand_run --no-run \
        --message-format=json >"$out/test-build.json"
    python3 -I -c '
import json, sys
for line in open(sys.argv[1]):
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m["target"]["name"] == "native_separate_accounts_hand_run":
        print(m["executable"])
' "$out/test-build.json" >"$out/test-bin.txt"
    [ -s "$out/test-bin.txt" ] || { echo "no test binary in the build output" >&2; exit 1; }
    rustc --edition 2021 -C opt-level=1 -C panic=abort -C target-feature=+crt-static \
        -o "$out/probe" melt/crates/melt-cli/tests/fixtures/fastenv_accounts_probe.rs
    echo "built: $(cat "$out/test-bin.txt"), $out/probe"
}

run() {
    host_paths
    local log=${1:-$HOME/tmp/monorepo-hand-run-logs/fastenv-accounts-$(date -u +%Y%m%dT%H%M%SZ).log}
    shift || true
    [ -s "$d/target/fastenv-accounts/test-bin.txt" ] || { echo "nothing built in $d/target: run build first" >&2; exit 2; }
    [ -x /usr/local/libexec/fastenv/fastenv-ns ] || { echo "no installed fastenv-ns: the fastenv host grant is missing" >&2; exit 2; }
    [ -d "$images/blobs/sha256" ] || { echo "no melt image store at $images: run scripts/ci-image-hand-run.sh seed" >&2; exit 2; }
    mkdir -p "$(dirname "$log")"
    local name=fastenv-accounts-handrun-$$
    {
        echo "Hand run of melt/crates/melt-cli/tests/native_separate_accounts_hand_run.rs, $(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo "worktree $wt at $(git -C "$wt" rev-parse HEAD) ($(git -C "$wt" status --porcelain | wc -l) changed files)"
        echo "host kernel $(uname -r); launcher /usr/local/libexec/fastenv/fastenv-ns sha256 $(sha256sum /usr/local/libexec/fastenv/fastenv-ns | cut -c1-16)"
        echo "container $name: docker run --rm --network none --user 0 --security-opt writable-cgroups=true --security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined --cgroupns=private (not --privileged)"
    } | tee "$log"
    set +e
    docker run --rm --init --pull never --name "$name" --network none --user 0 --entrypoint /bin/bash \
        --security-opt writable-cgroups=true --security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined --cgroupns=private \
        --tmpfs /w:rw,exec,size=8g \
        -v "$d/target:/target:ro" -v "$wt:$wt:ro" -w "$wt" \
        -v /usr/local/libexec/fastenv:/usr/local/libexec/fastenv:ro \
        -v "$images:/w/m/images:ro" \
        monorepo-ci "$wt/$SELF_REL" inside "$@" 2>&1 | tee -a "$log"
    local code=${PIPESTATUS[0]}
    set -e
    echo "run exit $code; log $log" | tee -a "$log"
    return "$code"
}

# ---- inside the container, as its root ---------------------------------------------------------------------

as() { local u=$1; shift; setpriv --reuid "$u" --regid "$u" --clear-groups "$@"; }

# Start `$@` as account $1 inside cgroup $2, in the background, with output to $3. Prints the pid.
start_in() {
    local u=$1 cg=$2 log=$3
    shift 3
    sh -c 'echo $$ > "$0/cgroup.procs" && exec "$@"' "$cg" setpriv --reuid "$u" --regid "$u" --clear-groups \
        env -i PATH="$PATH" HOME="/w/$(acct "$u")" FASTENV_HOST_GRANT=1 "$@" >"$log" 2>&1 &
    echo $!
}

acct() { case $1 in "$WA") echo wa ;; "$WB") echo wb ;; *) echo "u$1" ;; esac; }

wait_for() { # what, seconds, test command...
    local what=$1 secs=$2
    shift 2
    for _ in $(seq $((secs * 5))); do "$@" && return 0; sleep 0.2; done
    echo "timed out after ${secs}s waiting for $what" >&2
    return 1
}

dump_logs() {
    set +e
    echo "==== container logs ===="
    for f in /w/registry.log /w/tls/tls.log /w/wa/serve.log /w/wa/watchdog.log /w/wb/serve.log /w/wb/watchdog.log \
        /w/wa/record-profile.log /w/wb/record-profile.log; do
        [ -f "$f" ] && { echo "---- $f"; tail -n 200 "$f"; }
    done
    for x in wa wb; do
        for f in $(find "/w/$x/op" -type f -name '*.log' 2>/dev/null | head -40); do
            echo "---- $f"
            tail -n 40 "$f"
        done
    done
}

inside() {
    [ "$(id -u)" = 0 ] || { echo "inside runs as the container's root" >&2; exit 2; }
    local T=/target/debug
    export PATH=$T:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
    trap dump_logs EXIT
    for a in $ADMIN:fadmin $BROKER:fbroker $WA:fwa $WB:fwb; do
        groupadd -g "${a%%:*}" "${a##*:}"
        useradd -u "${a%%:*}" -g "${a%%:*}" -M -d /w "${a##*:}"
        id "${a%%:*}"
    done
    echo "image: $(. /etc/os-release; echo "$PRETTY_NAME"); kernel $(uname -r)"
    echo "127.0.0.1 egress.test undeclared.test" >>/etc/hosts
    chmod 755 /w

    # The cgroup delegation an operator gives each workload account (systemd's shape).
    local cg=/sys/fs/cgroup
    mkdir -p $cg/init.scope
    for p in $(cat $cg/cgroup.procs); do echo "$p" >$cg/init.scope/cgroup.procs 2>/dev/null || true; done
    echo "+cpu +memory +pids" >$cg/cgroup.subtree_control
    mkdir -p $cg/user.slice
    echo "+cpu +memory +pids" >$cg/user.slice/cgroup.subtree_control
    for u in $WA $WB; do
        local s=$cg/user.slice/user-$u.slice
        mkdir -p "$s"
        echo "+cpu +memory +pids" >"$s/cgroup.subtree_control"
        mkdir -p "$s/user@$u.service/app.slice/serve.scope" "$s/user@$u.service/app.slice/record.scope"
        # systemd's Delegate=yes: the controllers are enabled for the account's own children.
        echo "+cpu +memory +pids" >"$s/user@$u.service/cgroup.subtree_control"
        chown -R "$u:$u" "$s/user@$u.service"
        mkdir -p "/w/$(acct "$u")"
        chown "$u:$u" "/w/$(acct "$u")"
        chmod 755 "/w/$(acct "$u")"
    done
    # The administrator's own delegated subtree: testpg, which the broker test starts, makes a limited cgroup there.
    local sa=$cg/user.slice/user-$ADMIN.slice
    mkdir -p "$sa/user@$ADMIN.service/app.slice/test.scope"
    echo "+cpu +memory +pids" >"$sa/cgroup.subtree_control"
    echo "+cpu +memory +pids" >"$sa/user@$ADMIN.service/cgroup.subtree_control"
    chown -R "$ADMIN:$ADMIN" "$sa/user@$ADMIN.service"
    mkdir -p /w/work /w/tls /w/reg
    chown $ADMIN:$ADMIN /w/work /w/reg /w/m
    chmod 755 /w/work

    # The outside endpoint: a TLS server for egress.test on loopback.
    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=egress.test -addext subjectAltName=DNS:egress.test \
        -keyout /w/tls/key.pem -out /w/tls/cert.pem 2>/dev/null
    cat >/w/tls/serve.py <<'PY'
import socket, ssl, sys
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain("/w/tls/cert.pem", "/w/tls/key.pem")
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(sys.argv[1])))
s.listen(16)
print("tls: listening on", sys.argv[1], flush=True)
while True:
    c, peer = s.accept()
    print("tls: connection from", peer, flush=True)
    try:
        t = ctx.wrap_socket(c, server_side=True)
        print("tls: handshake done, server name", t.server_hostname, flush=True)
        t.close()
    except Exception as e:
        print("tls: handshake ended:", e, flush=True)
        c.close()
PY
    python3 -I /w/tls/serve.py $EGRESS_PORT >/w/tls/tls.log 2>&1 &
    wait_for "the TLS server" 10 grep -q listening /w/tls/tls.log

    # The node registry, as the administrator.
    as $ADMIN env -i PATH="$PATH" HOME=/w/work melt registry serve --listen 127.0.0.1:0 --store /w/reg >/w/registry.log 2>&1 &
    wait_for "melt registry serve" 30 grep -q '^listening: ' /w/registry.log
    local reg
    reg=$(sed -n 's/^listening: //p' /w/registry.log | head -1)
    echo "registry: http://$reg"

    # The probe image.
    mkdir -p /w/layout && chown $ADMIN:$ADMIN /w/layout
    local built digest
    built=$(as $ADMIN env -i PATH="$PATH" HOME=/w/work melt image build --binary /target/fastenv-accounts/probe \
        --out /w/layout/probe --mount-dir /run/melt-db/$VOLUME)
    echo "$built"
    digest=$(echo "$built" | sed -n 's/^digest: //p')
    [ -n "$digest" ] || { echo "melt image build printed no digest" >&2; exit 1; }

    # Each workload account: its profile run, operator file, server, watchdog and provider volume.
    local u x svc evidence
    for u in $WA $WB; do
        x=$(acct "$u")
        svc=$cg/user.slice/user-$u.slice/user@$u.service
        echo "--- $x (UID $u): fastenv record-profile"
        evidence=$(sh -c 'echo $$ > "$0/cgroup.procs" && exec "$@"' "$svc/app.slice/record.scope" \
            setpriv --reuid "$u" --regid "$u" --clear-groups env -i PATH="$PATH" HOME="/w/$x" FASTENV_HOST_GRANT=1 \
            fastenv record-profile --out "/w/$x/evidence" --work "/w/$x/ft" 2>"/w/$x/record-profile.log") || {
            echo "fastenv record-profile failed for $x" >&2
            cat "/w/$x/record-profile.log" >&2
            exit 1
        }
        echo "evidence: $evidence"
        X=$x DEPLOYMENT=$x REG=$reg DIGEST=$digest EVIDENCE=$evidence REPO=$REPO EGRESS_PORT=$EGRESS_PORT \
            EGRESS_LISTEN=$EGRESS_LISTEN VOLUME=$VOLUME python3 -I -c '
import json, os
e = os.environ
x = e["X"]
grant = {
    "ops": ["capabilities", "status", "operation", "attest", "pull", "create", "prepare", "activate", "replace",
            "stop", "signal", "exec", "remove", "snapshot", "events", "logs"],
    "deployments": [e["DEPLOYMENT"]],
    "services": ["wa", "wb", "egress-a", "egress-b", "pg-a", "pg-b"],
    "images": [e["DIGEST"]],
    "endpoints": ["egress.test:%s" % e["EGRESS_PORT"]],
    "mounts": [e["VOLUME"]],
    "profiles": ["native-service", "native-worker"],
    "tiers": ["grant"],
    "ceilings": {"memory_bytes": 1 << 40, "cpus": 64000, "pids": 65536, "disk_bytes": 1 << 40,
                 "wall_clock_secs": 86400},
    "volume_prefixes": [e["VOLUME"]],
    "volume_max_bytes": 1 << 30,
    "volume_max_inodes": 100000,
}
cfg = {
    "state_dir": "/w/%s/op" % x,
    "cgroup_root": "fe-%s" % x,
    "images": {"cache_dir": "/w/%s/cache" % x, "node_registry": "http://" + e["REG"], "policy_revision": 1,
               "principals": {"melt-deploy": ["%s/%s" % (e["REG"], e["REPO"])]},
               "max_bytes": 1 << 30, "max_files": 100000, "max_secs": 300},
    "volumes": {"dir": "/w/%s/volumes" % x},
    "capture": {"max_raw_bytes": 1 << 20},
    "relay": [
        {"name": "health-9100", "class": "health", "to": {"kind": "job_port", "port": 9100}, "slots": 8,
         "max_buffer_bytes": 65536},
        {"name": "egress.test:%s" % e["EGRESS_PORT"], "class": "outside", "listen_port": int(e["EGRESS_LISTEN"]),
         "to": {"kind": "outside", "host": "egress.test", "port": int(e["EGRESS_PORT"])}, "slots": 8,
         "max_buffer_bytes": 65536},
    ],
    "controllers": {"melt-deploy": grant},
    "profile_evidence": e["EVIDENCE"],
}
open("/w/%s/op.json" % x, "w").write(json.dumps(cfg, indent=1))
'
        mkdir -p "/w/$x/volumes"
        chown "$u:$u" "/w/$x/op.json" "/w/$x/volumes"
        echo "--- $x: fastenv serve and fastenv watchdog in $svc/app.slice/serve.scope"
        start_in "$u" "$svc/app.slice/serve.scope" "/w/$x/serve.log" \
            fastenv serve --wire-config "/w/$x/op.json" --wire-socket "/w/$x/fastenv.sock" >/dev/null
        wait_for "$x's fastenv serve" 60 test -S "/w/$x/fastenv.sock" -a -S "/w/$x/op/operator/operator.sock" || {
            cat "/w/$x/serve.log"
            exit 1
        }
        start_in "$u" "$svc/app.slice/serve.scope" "/w/$x/watchdog.log" \
            fastenv watchdog --wire-config "/w/$x/op.json" >/dev/null
        sleep 1
        ls -la "/w/$x"
        echo "--- $x: the provider volume $VOLUME, read-only"
        local scope=$x/pg-a
        [ "$x" = wb ] && scope=wb/pg-b
        as "$u" env -i PATH="$PATH" HOME="/w/$x" fastenv run-enrolled --wire-config "/w/$x/op.json" \
            --principal melt-deploy --out "/w/$x/volume.token" -- \
            fastenv register-volume --wire-config "/w/$x/op.json" --principal melt-deploy --id $VOLUME \
            --scope "$scope" --shared-readonly --byte-budget 1073741824 --inode-budget 10000 | tee "/w/$x/volume.txt"
    done
    local ep_a ep_b p
    ep_a=$(sed -n 's/^volume [^ ]* data_dir \([^ ]*\) .*/\1/p' /w/wa/volume.txt)
    ep_b=$(sed -n 's/^volume [^ ]* data_dir \([^ ]*\) .*/\1/p' /w/wb/volume.txt)
    [ -d "$ep_a" ] && [ -d "$ep_b" ] || { echo "no volume data directories: $ep_a $ep_b" >&2; exit 1; }
    # WA's broker endpoint directory is BROKER's, and every account may walk to it.
    chown $BROKER:$BROKER "$ep_a"
    chmod 755 "$ep_a"
    p=$(dirname "$ep_a")
    while [ "$p" != /w ] && [ "$p" != / ]; do chmod o+x "$p"; p=$(dirname "$p"); done
    rmdir "$ep_b"
    ln -s "$ep_a" "$ep_b"
    chown -h $WB:$WB "$ep_b"
    ls -la "$ep_a" "$ep_b"

    local bin
    bin=$(cat /target/fastenv-accounts/test-bin.txt)
    local filter=()
    if [ $# -gt 0 ]; then filter=(--exact "$@"); fi
    echo "--- the tests, as ADMIN $ADMIN with CAP_SETUID, CAP_SETGID, CAP_CHOWN and CAP_KILL (ambient)"
    set +e
    (cd /w/work && echo $BASHPID >"$sa/user@$ADMIN.service/app.slice/test.scope/cgroup.procs" && setpriv --reuid $ADMIN --regid $ADMIN --clear-groups --inh-caps +setuid,+setgid,+chown,+kill \
        --ambient-caps +setuid,+setgid,+chown,+kill env -i PATH="$PATH" HOME=/w/work RUST_BACKTRACE=1 \
        FASTENV_ACCOUNTS_UIDS=$ADMIN,$BROKER,$WA,$WB \
        FASTENV_ACCOUNTS_SOCKETS=/w/wa/fastenv.sock,/w/wb/fastenv.sock \
        FASTENV_ACCOUNTS_TOKENS=/w/wa/token,/w/wb/token \
        FASTENV_ACCOUNTS_WIRE_CONFIGS=/w/wa/op.json,/w/wb/op.json \
        FASTENV_ACCOUNTS_CGROUPS=$cg/user.slice/user-$WA.slice/user@$WA.service/fe-wa,$cg/user.slice/user-$WB.slice/user@$WB.service/fe-wb \
        FASTENV_ACCOUNTS_WORK=/w/work FASTENV_ACCOUNTS_REGISTRY="http://$reg" \
        FASTENV_ACCOUNTS_PROBE="registry.example/$REPO:1@$digest" FASTENV_ACCOUNTS_PROBE_LAYOUT=/w/layout/probe \
        FASTENV_ACCOUNTS_EGRESS=egress.test:$EGRESS_PORT=$EGRESS_LISTEN,undeclared.test:$EGRESS_PORT=$UNDECLARED_LISTEN \
        FASTENV_ACCOUNTS_BROKER="$ep_a,$VOLUME" MELT_TEST_RUNTIME_ROOT=/w/m \
        timeout 3600 "$bin" --ignored --test-threads=1 --nocapture "${filter[@]}")
    local code=$?
    set -e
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
    inside) inside "$@" ;;
    *)
        echo "usage: $0 all [LOG] [TEST...] | build | run [LOG] [TEST...]" >&2
        exit 2
        ;;
esac
