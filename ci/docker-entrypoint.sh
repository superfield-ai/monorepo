#!/bin/sh
set -eu

ci_passwd=/tmp/forgectl-passwd
ci_group=/tmp/forgectl-group
ci_uid=$(id -u)
ci_gid=$(id -g)

printf 'forgectl-ci:x:%s:%s:forgectl CI:/tmp:/bin/sh\n' "$ci_uid" "$ci_gid" > "$ci_passwd"
printf 'forgectl-ci:x:%s:\n' "$ci_gid" > "$ci_group"

export NSS_WRAPPER_PASSWD="$ci_passwd"
export NSS_WRAPPER_GROUP="$ci_group"
export LD_PRELOAD=/usr/local/lib/libnss_wrapper.so

# Unset CARGO_NET_OFFLINE to allow network access for cargo commands
unset CARGO_NET_OFFLINE

# `forge_sandbox::docker_argv` sets FORGE_NESTED_CONTAINERS=1 — and, on top
# of it, --privileged, no --cap-drop, no no-new-privileges, no forced
# non-root --user (see crates/sandbox/src/lib.rs) — whenever this project's
# own CI requested and was granted the `nested_containers` capability
# (`sandbox-docker-in-docker`, `.forgectl.yaml`'s `ci.capabilities`). Docker
# is *this project's own choice* of isolation tool for its own CI, so this
# entrypoint — and only this entrypoint; `forge_sandbox` itself never does
# this for any caller — concretely bootstraps and manages a real, isolated
# inner dockerd on top of that grant: its own storage under
# /var/lib/forge-dind, never the host's /var/run/docker.sock, never
# reachable from outside this container, and gone with it when the outer
# --rm container is removed.
if [ "${FORGE_NESTED_CONTAINERS:-}" = "1" ]; then
    mkdir -p /var/lib/forge-dind /run/forge-dind
    dockerd \
        --host=unix:///run/forge-dind/docker.sock \
        --data-root=/var/lib/forge-dind \
        --pidfile=/run/forge-dind/dockerd.pid \
        --storage-driver=vfs \
        >/tmp/forge-dind.log 2>&1 &
    dind_pid=$!

    ready=0
    i=0
    while [ "$i" -lt 60 ]; do
        if [ -S /run/forge-dind/docker.sock ] \
            && docker --host=unix:///run/forge-dind/docker.sock version >/dev/null 2>&1; then
            ready=1
            break
        fi
        # A dockerd that exited during startup will never become ready —
        # fail fast instead of waiting out the full 60s for a process that
        # is already gone.
        if ! kill -0 "$dind_pid" 2>/dev/null; then
            break
        fi
        i=$((i + 1))
        sleep 1
    done
    if [ "$ready" -ne 1 ]; then
        echo "forge-ci: inner dockerd did not become ready within 60s; log follows:" >&2
        cat /tmp/forge-dind.log >&2 || true
        exit 1
    fi

    export DOCKER_HOST=unix:///run/forge-dind/docker.sock
fi

exec "$@"
