#!/bin/sh
# Entrypoint of the CI image (ci/Dockerfile).
#
# Two jobs, in order:
#
# 1. Give the run a passwd entry. A confined run arrives as the host user's
#    numeric uid, which has no name inside the image. nss_wrapper supplies one.
#
# 2. Start this container's own Docker daemon when forgectl granted the
#    `nested_containers` capability. ctl's contract
#    (`docs/technical/universal-isolation.md`, "Nested containers") is that the
#    step then runs `--privileged`, as root, with FORGE_NESTED_CONTAINERS=1 set.
#    It never mounts or proxies the host's /var/run/docker.sock. The image must
#    bring its own engine, and this script is that engine's bootstrap. The inner
#    dockerd keeps its own storage under /var/lib/forge-dind, listens only on a
#    socket inside this container, and dies with it.
#
# Without the grant nothing in step 2 runs, and `docker` inside the container
# reaches no daemon. Tests that need Postgres then fail. They never skip.
set -eu

ci_passwd=/tmp/forgectl-passwd
ci_group=/tmp/forgectl-group
ci_uid=$(id -u)
ci_gid=$(id -g)
if [ "$ci_uid" != 0 ]; then
    printf 'forgectl-ci:x:%s:%s:forgectl CI:/tmp:/bin/sh\n' "$ci_uid" "$ci_gid" >"$ci_passwd"
    printf 'forgectl-ci:x:%s:\n' "$ci_gid" >"$ci_group"
    export NSS_WRAPPER_PASSWD="$ci_passwd"
    export NSS_WRAPPER_GROUP="$ci_group"
    export LD_PRELOAD=/usr/local/lib/libnss_wrapper.so
fi

if [ "${FORGE_NESTED_CONTAINERS:-}" = "1" ]; then
    if [ -n "${DOCKER_HOST:-}" ]; then
        echo "ci-entrypoint: DOCKER_HOST is set to $DOCKER_HOST; refusing to use any daemon but our own" >&2
        exit 1
    fi
    if [ -S /var/run/docker.sock ]; then
        echo "ci-entrypoint: /var/run/docker.sock is mounted; CI must never use the host's daemon" >&2
        exit 1
    fi

    # cgroup v2: this container's root cgroup arrives with no controllers
    # delegated and with our own processes inside it. The inner daemon then
    # cannot give its containers cpu or memory limits. Move our processes into a
    # child cgroup and delegate every controller, as the upstream docker:dind
    # entrypoint does.
    if [ -f /sys/fs/cgroup/cgroup.controllers ]; then
        mkdir -p /sys/fs/cgroup/init
        xargs -rn1 </sys/fs/cgroup/cgroup.procs >/sys/fs/cgroup/init/cgroup.procs || true
        sed -e 's/ / +/g' -e 's/^/+/' </sys/fs/cgroup/cgroup.controllers \
            >/sys/fs/cgroup/cgroup.subtree_control || true
    fi

    # /var/lib/forge-dind is a VOLUME in ci/Dockerfile, so it sits on a plain
    # host filesystem rather than the container's overlay root. overlay2 then
    # works there. vfs is the fallback, and it copies every image layer.
    mkdir -p /var/lib/forge-dind /run/forge-dind
    sock=/run/forge-dind/docker.sock
    start_dockerd() {
        rm -f "$sock" /run/forge-dind/dockerd.pid
        dockerd \
            --host="unix://$sock" \
            --data-root=/var/lib/forge-dind \
            --exec-root=/run/forge-dind/exec \
            --pidfile=/run/forge-dind/dockerd.pid \
            --storage-driver="$1" \
            >>/tmp/forge-dind.log 2>&1 &
        dind_pid=$!
        i=0
        while [ "$i" -lt 60 ]; do
            if [ -S "$sock" ] && docker --host="unix://$sock" version >/dev/null 2>&1; then
                return 0
            fi
            kill -0 "$dind_pid" 2>/dev/null || return 1
            i=$((i + 1))
            sleep 1
        done
        kill "$dind_pid" 2>/dev/null || true
        return 1
    }
    if start_dockerd overlay2; then
        driver=overlay2
    elif start_dockerd vfs; then
        driver=vfs
    else
        echo "ci-entrypoint: the inner dockerd did not become ready within 60s; log follows:" >&2
        cat /tmp/forge-dind.log >&2 || true
        exit 1
    fi
    export DOCKER_HOST="unix://$sock"
    echo "ci-entrypoint: inner dockerd ready at $DOCKER_HOST (storage $driver)" >&2
fi

exec "$@"
