#!/usr/bin/env bash
# Publish the Melt consumer CI image of one melt release tag and record its digest (`consumer-melt-ci-image`,
# docs/design/consumer-ci.md). The owner runs this. It is outward-facing: it pushes to a registry.
#
#   melt/ci/publish-consumer-image.sh <melt/vX.Y.Z, or a legacy date tag melt/v2026.11.0{3,5,6}>
#
# 1. Builds the image with build-consumer-image.sh (a real tag only, never --at).
# 2. Runs consumer-image-test.sh on it (tools, offline, and the git-cache defeat run) and stops on any failure.
# 3. Pushes it to ${MELT_CI_REGISTRY:-ghcr.io/superfield-ai/melt-ci}:<tag with / as -> and reads the digest the
#    registry returns.
# 4. Writes the row `| <tag> | <registry>@sha256:<digest> |` into the image table of docs/design/consumer-ci.md, which
#    `melt new --ci forgectl` reads. Commit that change through the normal gate.
#
# Needs `docker login ghcr.io` with a token that may write the org's packages. The package stays private: the image
# holds the monorepo's history, closed products included (docs/decisions.md, 2026-11-04 consumer CI image entry).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=release-tag-form.sh
. "$here/release-tag-form.sh"
tag=${1:-}
if [ -z "$tag" ] || [ $# -ne 1 ]; then
  echo "usage: publish-consumer-image.sh $MELT_TAG_USAGE" >&2
  exit 2
fi
if ! melt_release_tag_ok "$tag"; then
  echo "publish-consumer-image: '$tag' is not a melt release tag $MELT_TAG_USAGE" >&2
  exit 2
fi
repo=$(git -C "$here" rev-parse --show-toplevel)
doc="$repo/melt/docs/design/consumer-ci.md"
registry=${MELT_CI_REGISTRY:-ghcr.io/superfield-ai/melt-ci}
local_name="melt-ci:${tag//\//-}"
remote="$registry:${tag//\//-}"

if grep -Fq "| \`$tag\` |" "$doc"; then
  echo "publish-consumer-image: $tag already has an image in $doc; a tag's image never moves" >&2
  exit 2
fi

bash "$here/build-consumer-image.sh" "$tag" --name "$local_name"
bash "$here/consumer-image-test.sh" "$local_name" all

docker tag "$local_name" "$remote"
docker push -q "$remote"
digest=$(docker image inspect --format '{{range .RepoDigests}}{{println .}}{{end}}' "$remote" \
  | grep -F "$registry@sha256:" | head -1)
[[ $digest =~ @sha256:[0-9a-f]{64}$ ]] || { echo "publish-consumer-image: no registry digest for $remote" >&2; exit 1; }

# Append the row just above the end marker.
python3 - "$doc" "$tag" "$digest" <<'EOF'
import sys
path, tag, image = sys.argv[1:]
text = open(path).read()
end = "<!-- consumer-ci-images:end -->"
assert text.count(end) == 1, "the image table end marker is missing"
head, tail = text.split(end)
# The row joins the table: it goes after the table's last line, ahead of the blank line before the marker.
text = head.rstrip() + f"\n| `{tag}` | `{image}` |\n\n" + end + tail
open(path, "w").write(text)
EOF
# Keep the doc in the shape the doc format gate expects.
if command -v prettier >/dev/null; then prettier --write "$doc" >/dev/null; fi
echo "recorded $tag -> $digest in $doc"
