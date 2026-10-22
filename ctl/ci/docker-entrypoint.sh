#!/bin/sh
set -eu

ci_passwd=/tmp/forgectl-passwd
ci_group=/tmp/forgectl-group
ci_uid=$(id -u)
ci_gid=$(id -g)

# `ci-container-drops-root`: a `nested_containers` run starts as root so the
# inner dockerd can, and forge_sandbox tells this entrypoint who the caller
# is (FORGE_CI_UID/FORGE_CI_GID). The command itself runs as that caller once
# the daemon is up — unless the image says its own suite needs root
# (FORGE_CI_KEEP_ROOT=1, which this image sets: its protected-install tests
# create system users), in which case every root-owned file written into
# the workspace or a cache mount is given back to the caller on exit.
# `ci-entrypoint-root-passwd-entry`: the passwd file must name whoever the
# command actually runs as. When root is kept that is uid 0, and the first
# version of this file named only the caller, so every ssh-keygen in the
# suite failed with "No user exists for uid 0". Both identities are written:
# root's (when this process is root) and the caller's (so chown targets and
# a dropped command both resolve).
: > "$ci_passwd"
: > "$ci_group"
if [ "$ci_uid" = "0" ]; then
    printf 'root:x:0:0:root:/root:/bin/sh\n' >> "$ci_passwd"
    printf 'root:x:0:\n' >> "$ci_group"
fi
if [ -n "${FORGE_CI_UID:-}" ] && [ "${FORGE_CI_UID}" != "$ci_uid" ]; then
    ci_uid=$FORGE_CI_UID
    ci_gid=${FORGE_CI_GID:-$FORGE_CI_UID}
fi
if [ "$ci_uid" != "0" ]; then
    printf 'forgectl-ci:x:%s:%s:forgectl CI:/tmp:/bin/sh\n' "$ci_uid" "$ci_gid" >> "$ci_passwd"
    printf 'forgectl-ci:x:%s:\n' "$ci_gid" >> "$ci_group"
fi

export NSS_WRAPPER_PASSWD="$ci_passwd"
export NSS_WRAPPER_GROUP="$ci_group"
export LD_PRELOAD=/usr/local/lib/libnss_wrapper.so

# `rust-efficient-build-defaults`: layer the measured Rust build settings
# (no incremental state, line tables for the workspace, none for
# dependencies, compressed leftover debug sections) through cargo's own
# user-level config, which the tool owns, never through the project's
# Cargo.toml. A project that already has a cargo config of its own is left
# alone, and FORGE_RUST_DEFAULTS=0 turns the whole thing off.
if [ "${FORGE_RUST_DEFAULTS:-1}" != "0" ] && [ -n "${CARGO_HOME:-}" ] \
    && [ ! -e "$CARGO_HOME/config.toml" ] && [ ! -e "$CARGO_HOME/config" ] \
    && [ -f /usr/local/share/forge/rust-defaults.config.toml ]; then
    cp /usr/local/share/forge/rust-defaults.config.toml "$CARGO_HOME/config.toml" 2>/dev/null || true
fi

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
    # cgroup v2 delegation: this container's own root cgroup (what
    # `/sys/fs/cgroup` shows from inside it) arrives with an *empty*
    # `cgroup.subtree_control` — nothing pushed down to children — while
    # this shell, and every process forgectl's `docker run --privileged`
    # started so far (this entrypoint, its children), sit directly in that
    # root cgroup as member processes. Cgroup v2's "no internal process
    # constraint" then means the inner dockerd (started below) cannot
    # enable a domain controller (`cpu`, `memory`) for ITS OWN children
    # either: the one-level-down grandchild container `dockerd` creates for
    # a doubly-nested `docker run --cpus=...`/`--memory=...` fails with
    # runc's "cannot enter cgroupv2 ... with domain controllers -- it is in
    # an invalid state / in threaded mode" (reproduced directly on this
    # host — see sandbox-nested-cgroup-limitation's handoff). A single
    # level of nesting never hit this because the *outer* container's own
    # cgroup limits are applied by the *host's* dockerd, which delegates
    # properly; it is only the container's own internal root, as seen by
    # anything running inside it, that starts undelegated.
    #
    # The fix — identical to the one upstream `docker:*-dind` images ship
    # in their own entrypoint for the same reason — is to move every
    # process already in the root cgroup into a child cgroup of its own
    # (clearing the "member processes" blocker), then push every available
    # controller down via `cgroup.subtree_control` so the inner dockerd,
    # and anything it in turn spawns, can actually apply `--cpus`/
    # `--memory` to their own children. Only meaningful under
    # `nested_containers`; an ordinary confined run's cgroup is never
    # touched, and this container's own resource ceiling (set by the host
    # dockerd above it) is unaffected either way.
    if [ -f /sys/fs/cgroup/cgroup.controllers ]; then
        mkdir -p /sys/fs/cgroup/init
        xargs -rn1 < /sys/fs/cgroup/cgroup.procs > /sys/fs/cgroup/init/cgroup.procs || true
        sed -e 's/ / +/g' -e 's/^/+/' < /sys/fs/cgroup/cgroup.controllers \
            > /sys/fs/cgroup/cgroup.subtree_control
    fi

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

if [ "$(id -u)" = "0" ] && [ -n "${FORGE_CI_UID:-}" ]; then
    if [ "${FORGE_CI_KEEP_ROOT:-}" = "1" ]; then
        restore_ownership() {
            # shellcheck disable=SC2086
            /usr/local/bin/ci-restore-ownership "$FORGE_CI_UID" "${FORGE_CI_GID:-$FORGE_CI_UID}" \
                /workspace $(printf '%s' "${FORGE_CI_CACHE_PATHS:-}" | tr ':' ' ')
        }
        trap restore_ownership EXIT
        "$@"
        exit $?
    fi
    # The inner docker socket is root-owned; the caller must reach it.
    [ -S /run/forge-dind/docker.sock ] && chmod 0666 /run/forge-dind/docker.sock
    exec setpriv --reuid="$FORGE_CI_UID" --regid="${FORGE_CI_GID:-$FORGE_CI_UID}" --clear-groups "$@"
fi

exec "$@"
