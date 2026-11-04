#!/usr/bin/env bash
# The Melt consumer CI image tests (`consumer-melt-ci-image`, docs/design/consumer-ci.md).
#
#   melt/ci/consumer-image-test.sh <image> [tools|offline|defeat-git-cache|all]
#
# tools             bash, cargo, rustfmt, clippy, cargo-deny, melt and yq run in the image. yq is v4, and
#                   `melt --version` names the image's tag (MELT_CI_TAG).
# offline           with --network none: `melt new` scaffolds an app pinned to the image's tag, then
#                   `cargo build --locked --offline` and `melt check` pass in it.
# defeat-git-cache  the offline test again with cargo's git cache removed from the container. It must fail resolving
#                   the melt git dependency, which proves the offline test passes because of the cache.
# all               the three in order (the default).
#
# Every container runs as the invoking uid with no network. The app is written under a host directory,
# ${MELT_CI_TEST_DIR:-$HOME/tmp/melt-consumer-image-test}, removed on exit. Exit 0 when every chosen test holds.
set -euo pipefail

image=${1:?usage: consumer-image-test.sh <image> [tools|offline|defeat-git-cache|all]}
mode=${2:-all}

base=${MELT_CI_TEST_DIR:-$HOME/tmp/melt-consumer-image-test}
mkdir -p "$base"
work=$(mktemp -d "$base/run.XXXXXX")
trap 'rm -rf "$work"' EXIT

run() {
  docker run --rm --network none --user "$(id -u):$(id -g)" \
    -e HOME=/work/home -v "$work:/work" -w /work "$image" bash -c "$1"
}

tools() {
  echo "== tools: $image"
  run '
    set -euo pipefail
    bash --version | head -1
    cargo --version
    rustfmt --version
    cargo clippy --version
    cargo deny --version
    yq --version
    melt --version
    yq --version | grep -Eq "version v4\.[0-9]+\.[0-9]+$" || { echo "yq is not mikefarah v4" >&2; exit 1; }
    test -n "${MELT_CI_TAG:-}" || { echo "MELT_CI_TAG is not set in the image" >&2; exit 1; }
    test "$(melt --version | cut -d" " -f2)" = "$MELT_CI_TAG" \
      || { echo "melt --version does not name the image tag $MELT_CI_TAG" >&2; exit 1; }
  '
  echo "tools: ok"
}

# The offline scaffold, build and check. $1 is a command run first inside the container (the defeat run's removal).
offline_script() {
  cat <<EOF
set -euo pipefail
$1
mkdir -p home && rm -rf demo
melt new demo --ci forgectl --melt-tag "\$MELT_CI_TAG"
cd demo
test -f Cargo.lock
grep -q "tag = \"\$MELT_CI_TAG\"" crates/core/Cargo.toml
cargo build --locked --offline
melt check
EOF
}

offline() {
  echo "== offline: $image"
  run "$(offline_script ':')"
  echo "offline: ok"
}

defeat_git_cache() {
  echo "== defeat-git-cache: $image"
  local log="$work/defeat.log"
  if run "$(offline_script 'rm -rf /usr/local/cargo/git')" >"$log" 2>&1; then
    cat "$log"
    echo "defeat-git-cache: FAILED: the offline test passed with no git cache, so it does not test the cache" >&2
    exit 1
  fi
  # The failure must be the melt git dependency, not anything else.
  if ! grep -Eq "superfield-ai/monorepo|melt-(core|auth|http|data|pg|worker)" "$log"; then
    cat "$log"
    echo "defeat-git-cache: FAILED: the offline test failed, but not on the melt git dependency" >&2
    exit 1
  fi
  grep -E "superfield-ai/monorepo|error" "$log" | head -5
  echo "defeat-git-cache: ok (the offline test fails without the cache)"
}

case "$mode" in
  tools) tools ;;
  offline) offline ;;
  defeat-git-cache) defeat_git_cache ;;
  all) tools && offline && defeat_git_cache ;;
  *) echo "unknown mode: $mode" >&2; exit 2 ;;
esac
