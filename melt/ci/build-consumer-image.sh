#!/usr/bin/env bash
# Build the Melt consumer CI image for one melt release tag, locally (`consumer-melt-ci-image`,
# docs/design/consumer-ci.md). It publishes nothing: melt/ci/publish-consumer-image.sh does that.
#
#   melt/ci/build-consumer-image.sh <melt/vX.Y.Z, or a legacy date tag melt/v2026.11.0{3,5,6}> [--name <image:tag>] [--at <branch, tag or commit sha>]
#
# Run it from a monorepo checkout that holds the tag. It stages a build context under
# ${MELT_CI_STAGING:-$HOME/tmp}, removed on exit:
#   src/           `git archive` of the tag, which the image builds the melt CLI from
#   monorepo.git/  a bare repository holding the commit's history, which seeds cargo's git cache
#   ci/            the tool pins next to this script (yq, cargo-deny)
# The Dockerfile is this checkout's melt/ci/consumer.Dockerfile, so an older tag that predates it builds too.
#
# --name  the local image name (default melt-ci:<tag with / as ->).
# --at    test builds only: build the commit at this branch, tag or commit sha and label it <tag> inside the image and
#         its git cache, without a real tag. The publish script refuses it.
# Prints the built image id on the last line.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=release-tag-form.sh
. "$here/release-tag-form.sh"
usage() { echo "usage: build-consumer-image.sh $MELT_TAG_USAGE [--name <image:tag>] [--at <branch, tag or commit sha>]" >&2; exit 2; }
tag=${1:-}
[ -n "$tag" ] || usage
shift
name=""
at=""
while [ $# -gt 0 ]; do
  case "$1" in
    --name) name=${2:?--name needs a value}; shift 2 ;;
    --at) at=${2:?--at needs a value}; shift 2 ;;
    *) usage ;;
  esac
done
# A -suffix is for --at test builds only: a real tag is exactly melt/vX.Y.Z or a legacy date tag.
if ! melt_release_tag_ok "$tag" ${at:+suffix-ok}; then
  echo "build-consumer-image: '$tag' is not a melt release tag $MELT_TAG_USAGE" >&2
  exit 2
fi

repo=$(git -C "$here" rev-parse --show-toplevel)
ref=${at:-$tag}
if [ -z "$at" ]; then
  git -C "$repo" rev-parse --verify -q "refs/tags/$tag" >/dev/null \
    || { echo "build-consumer-image: tag $tag does not exist in $repo" >&2; exit 2; }
fi
commit=$(git -C "$repo" rev-parse --verify "$ref^{commit}")
name=${name:-melt-ci:${tag//\//-}}

staging_root=${MELT_CI_STAGING:-$HOME/tmp}
mkdir -p "$staging_root"
staging=$(mktemp -d "$staging_root/melt-consumer-image.XXXXXX")
trap 'rm -rf "$staging"' EXIT

mkdir -p "$staging/src" "$staging/ci"
git -C "$repo" archive "$commit" | tar -x -C "$staging/src"
cp "$here/yq.version" "$here/yq.sha256" "$here/cargo-deny.version" "$staging/ci/"
# The commit's full history, not --depth 1: cargo's git fetch refuses refs from a shallow source. A fresh bare repository
# fetches the resolved commit itself, so --at takes a sha as well as a branch or tag (`git clone --branch` takes only a
# ref name). Only that commit's history comes along, under one branch the repository's HEAD names.
git init -q --bare "$staging/monorepo.git"
git -C "$staging/monorepo.git" fetch -q "file://$repo" "$commit:refs/heads/melt-ci-build"
git -C "$staging/monorepo.git" symbolic-ref HEAD refs/heads/melt-ci-build
git -C "$staging/monorepo.git" tag -f "$tag" "$commit" >/dev/null
test "$(git -C "$staging/monorepo.git" rev-parse "refs/tags/$tag^{commit}")" = "$commit"

echo "build-consumer-image: $tag at $commit as $name" >&2
docker build -q -f "$here/consumer.Dockerfile" \
  --build-arg "MELT_TAG=$tag" --build-arg "MELT_COMMIT=$commit" \
  -t "$name" "$staging"
