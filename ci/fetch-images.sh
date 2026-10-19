#!/bin/sh
# fetch-images.sh <images.tsv> <store-root> [platform]
#
# Stock a forge-oci store (`<store-root>/blobs/sha256/<hex>`) with every pin
# ci/images.tsv names, for one platform (default linux/amd64): the pinned
# manifest, the platform's child manifest when it is an index, and every
# blob a manifest names. Each file is hashed before it enters the store, and
# a mismatch stops the fetch by name with nothing of it kept. Run by
# ci/Dockerfile at image build, which has egress; the CI run itself fetches
# nothing (`ci-skipped-tests-run-in-ci`).
#
# FORGE_IMAGE_REGISTRY (default Docker Hub) and FORGE_IMAGE_AUTH (its token
# endpoint; empty for none) exist so a test can serve a fixture registry.
set -eu
list=$1
store=$2
platform=${3:-linux/amd64}
registry=${FORGE_IMAGE_REGISTRY:-https://registry-1.docker.io}
auth=${FORGE_IMAGE_AUTH-https://auth.docker.io/token?service=registry.docker.io}
os=${platform%%/*}
arch=${platform#*/}
accept='application/vnd.oci.image.index.v1+json,application/vnd.docker.distribution.manifest.list.v2+json,application/vnd.oci.image.manifest.v1+json,application/vnd.docker.distribution.manifest.v2+json'
blobs=$store/blobs/sha256
staging=$store/staging
mkdir -p "$blobs" "$staging"

# get <repo> <manifests|blobs> <digest>: into the store, verified.
get() {
    hex=${3#sha256:}
    [ -f "$blobs/$hex" ] && return 0
    staged=$staging/$hex
    if [ -n "$token" ]; then
        curl -fsSL -H "Authorization: Bearer $token" -H "Accept: $accept" \
            -o "$staged" "$registry/v2/$1/$2/$3"
    else
        curl -fsSL -H "Accept: $accept" -o "$staged" "$registry/v2/$1/$2/$3"
    fi
    got=sha256:$(sha256sum "$staged" | cut -d' ' -f1)
    if [ "$got" != "$3" ]; then
        rm -f "$staged"
        echo "fetch-images: refused $1 $2 $3: the content hashes to $got" >&2
        exit 1
    fi
    mv "$staged" "$blobs/$hex"
}

grep -v '^#' "$list" | while IFS='	' read -r name pin; do
    [ -n "$name" ] || continue
    repo=${pin%@*}
    digest=${pin##*@}
    token=
    if [ -n "$auth" ]; then
        token=$(curl -fsS "$auth&scope=repository:$repo:pull" | jq -r .token)
    fi
    get "$repo" manifests "$digest"
    manifests=$digest
    if jq -e 'has("manifests")' "$blobs/${digest#sha256:}" >/dev/null; then
        manifests=$(jq -r --arg os "$os" --arg arch "$arch" \
            '.manifests[] | select(.platform.os == $os and .platform.architecture == $arch) | .digest' \
            "$blobs/${digest#sha256:}")
        if [ -z "$manifests" ]; then
            echo "fetch-images: $name ($pin) names no $platform manifest" >&2
            exit 1
        fi
    fi
    for m in $manifests; do
        get "$repo" manifests "$m"
        for b in $(jq -r '.config.digest, .layers[].digest' "$blobs/${m#sha256:}"); do
            get "$repo" blobs "$b"
        done
    done
    echo "fetched $name ($pin)"
done
rmdir "$staging"
