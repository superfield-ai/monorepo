#!/bin/sh
# stock-images.sh: give the CI run's docker every image ci/images.tsv names,
# under that name (`ci-skipped-tests-run-in-ci`).
#
# The content is the store ci/fetch-images.sh baked into the CI image. It is
# served with this workspace's own forge-oci-serve on a loopback port, which
# re-verifies every byte, and docker pulls each pin from it by digest, so the
# image keeps a digest reference (the docker_api tests pin by it), then tags
# it with the name the tests inspect for. Nothing comes from Docker Hub.
# Exits non-zero, by name, for an image it could not stock.
#
# FORGE_CI_IMAGE_STORE, FORGE_CI_IMAGE_LISTEN and FORGE_OCI_SERVE override
# the baked store, the port and the server binary (built here when unset).
set -eu
here=$(dirname "$0")
list=${FORGE_CI_IMAGES:-$here/images.tsv}
store=${FORGE_CI_IMAGE_STORE:-/usr/local/share/forge/ci-images/store}
listen=${FORGE_CI_IMAGE_LISTEN:-127.0.0.1:5015}
server=${FORGE_OCI_SERVE:-}
if [ ! -d "$store/blobs/sha256" ]; then
    echo "stock-images: no image store at $store (ci/Dockerfile bakes it)" >&2
    exit 1
fi
if [ -z "$server" ]; then
    cargo build --locked -q -p forge-oci --bin forge-oci-serve
    server=${CARGO_TARGET_DIR:-target}/debug/forge-oci-serve
fi

pins=$(grep -v '^#' "$list" | cut -f2 | grep . || true)
set --
for pin in $pins; do
    set -- "$@" --pin "$pin"
done
"$server" --store "$store" --listen "$listen" "$@" &
served=$!
trap 'kill "$served" 2>/dev/null || true' EXIT
i=0
until curl -fsS -o /dev/null "http://$listen/v2/"; do
    i=$((i + 1))
    if [ "$i" -ge 50 ] || ! kill -0 "$served" 2>/dev/null; then
        echo "stock-images: forge-oci-serve did not answer on $listen" >&2
        exit 1
    fi
    sleep 0.2
done

grep -v '^#' "$list" | while IFS='	' read -r name pin; do
    [ -n "$name" ] || continue
    if ! docker pull -q "$listen/$pin" >/dev/null; then
        echo "stock-images: could not pull $name ($pin) from $listen" >&2
        exit 1
    fi
    docker tag "$listen/$pin" "$name"
    echo "stocked $name ($pin)"
done
