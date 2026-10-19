#!/bin/sh
# Entrypoint of the CI image (ci/Dockerfile).
#
# The CI command never runs as root. Owner rule 13 October 2026: CI jobs and
# their tests run as an ordinary user with zero admin setup
# (docs/engineering-strategy.md, "No Superfield tooling needs root"). forgectl's
# docker_api lane runs the job as the host user's numeric uid. A run that
# arrives as uid 0 is refused by name, before the command starts. There is no
# root path: the image starts no Docker daemon of its own. Containers come from
# forgectl's per-run docker API proxy (DOCKER_HOST).
#
# The one job left is a passwd entry. The host user's numeric uid has no name
# inside the image, so nss_wrapper supplies one. Its files go under TMPDIR,
# which is the container's own /tmp unless the caller names another directory.
# ci/docker-entrypoint-selftest.sh checks both paths.
set -eu

ci_uid=$(id -u)
ci_gid=$(id -g)
if [ "$ci_uid" = 0 ]; then
    echo "ci-entrypoint: refusing to run the CI command as root (uid 0). CI never runs as root" \
        "(docs/engineering-strategy.md, \"No Superfield tooling needs root\")." \
        "Run the container as your own user: docker run --user \"\$(id -u):\$(id -g)\" ..." >&2
    exit 1
fi

ci_tmp=${TMPDIR:-/tmp}
ci_passwd=$ci_tmp/forgectl-passwd
ci_group=$ci_tmp/forgectl-group
printf 'forgectl-ci:x:%s:%s:forgectl CI:%s:/bin/sh\n' "$ci_uid" "$ci_gid" "$ci_tmp" >"$ci_passwd"
printf 'forgectl-ci:x:%s:\n' "$ci_gid" >"$ci_group"
export NSS_WRAPPER_PASSWD="$ci_passwd"
export NSS_WRAPPER_GROUP="$ci_group"
export LD_PRELOAD=/usr/local/lib/libnss_wrapper.so

exec "$@"
