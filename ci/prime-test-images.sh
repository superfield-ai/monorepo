#!/usr/bin/env bash
# Load the container images the integration tests start into the CI's own
# inner Docker daemon, before any test runs.
#
# The image names come from the test helpers themselves (`pub const IMAGE` in
# melt-runtime's testpg.rs and testmail.rs, and in sf-db's test helper, whose
# pgvector image ci/nexum-db-tests.sh starts), so this list cannot drift from
# what the tests start.
#
# When CI_IMAGE_CACHE names a writable directory (a forgectl cache, see
# .forgectl.yaml), each image is kept there as a tarball. The next run loads it
# instead of pulling it again. Without the cache the images are pulled.
set -euo pipefail

cd "$(dirname "$0")/.."
cache="${CI_IMAGE_CACHE:-}"

mapfile -t images < <(sed -n 's/^pub const IMAGE: &str = "\(.*\)";$/\1/p' \
  melt/crates/melt-runtime/src/testpg.rs melt/crates/melt-runtime/src/testmail.rs \
  crates/sf-db/tests/common/mod.rs)
if [ "${#images[@]}" -eq 0 ]; then
  echo "prime-test-images: found no IMAGE constant in melt-runtime or sf-db" >&2
  exit 1
fi

for image in "${images[@]}"; do
  tarball=""
  if [ -n "$cache" ] && mkdir -p "$cache" 2>/dev/null && [ -w "$cache" ]; then
    tarball="$cache/$(printf '%s' "$image" | tr '/:' '__').tar"
  fi
  if [ -n "$tarball" ] && [ -s "$tarball" ] && docker load -q -i "$tarball" >/dev/null; then
    echo "$image: loaded from cache"
    continue
  fi
  docker pull -q "$image" >/dev/null
  echo "$image: pulled"
  if [ -n "$tarball" ]; then
    docker save -o "$tarball.tmp.$$" "$image"
    mv -f "$tarball.tmp.$$" "$tarball"
  fi
done
