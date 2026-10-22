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
# The job's uid has no passwd entry in the image, and the entrypoint gives it
# none. One mechanism supplies an entry, and only where a program needs it:
# melt-runtime's testpg preloads the Postgres image's own libnss_wrapper for
# initdb and postgres (melt/docs/design/runtime.md, "Test helpers", plain
# path). An entry made here would be a second one, and it hid the uid from
# testpg's check, so initdb failed with "could not look up effective user ID"
# (ci-testpg-nss-wrapper-uid, 19 October 2026). Nothing else the gates run needs
# one: cargo, rustup, bun, prettier, chromium, the Docker client and git take
# HOME and explicit identities from the environment. Without an entry, whoami
# and ssh refuse the uid, and Python's getpass.getuser() raises.
#
# `ctl-import-ci-lane` corrected one line that used to stand here. It said the
# lane uses no ssh because it has no egress. That is true of ssh the client and
# false of ssh-keygen: ctl's node identity is an ssh key, so every `forgectl
# node init` runs ssh-keygen, which refuses a uid with no passwd entry before
# it does anything else, and 29 ctl tests failed that way. ssh-keygen gets an
# entry of its own from ci/ssh-keygen-nss.sh, which the image installs ahead of
# the real binary on PATH -- the second instance of the rule above, not an
# exception to it. Still nothing here, and
# ci/docker-entrypoint-selftest.sh checks that no entry is added here again.
set -eu

ci_uid=$(id -u)
if [ "$ci_uid" = 0 ]; then
    echo "ci-entrypoint: refusing to run the CI command as root (uid 0). CI never runs as root" \
        "(docs/engineering-strategy.md, \"No Superfield tooling needs root\")." \
        "Run the container as your own user: docker run --user \"\$(id -u):\$(id -g)\" ..." >&2
    exit 1
fi

exec "$@"
