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

exec "$@"
