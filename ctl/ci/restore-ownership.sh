#!/bin/sh
# `ci-container-drops-root`: give every root-owned file under the named
# paths back to the caller. Run by ci/docker-entrypoint.sh on exit when the
# CI command had to run as root (FORGE_CI_KEEP_ROOT=1): a bind-mounted cache
# or workspace must never come back to the host owned by root, or
# `forgectl ci prune` and the operator alike cannot remove it.
#
# usage: restore-ownership.sh <uid> <gid> <path>...
set -u
uid=$1
gid=$2
shift 2
status=0
for path in "$@"; do
    [ -e "$path" ] || continue
    # Only what root wrote: files already owned by the caller are untouched,
    # so this is proportional to the run's own output, not the whole cache.
    find "$path" -xdev -user 0 -exec chown -h "$uid:$gid" {} + || status=1
done
exit "$status"
