#!/usr/bin/env bash
# The Melt consumer CI image tests (`consumer-melt-ci-image`, docs/design/consumer-ci.md).
#
#   melt/ci/consumer-image-test.sh <image> [tools|offline|defeat-git-cache|app-crates|all]
#
# tools             bash, cargo, rustfmt, clippy, cargo-deny, melt and yq run in the image. yq is v4, and
#                   `melt --version` names the image's tag (MELT_CI_TAG).
# offline           with --network none: `melt new` scaffolds an app pinned to the image's tag, then
#                   `cargo build --locked --offline` and `melt check` pass in it.
# defeat-git-cache  the offline test again with cargo's git cache removed from the container. It must fail resolving
#                   the melt git dependency, which proves the offline test passes because of the cache.
# app-crates        `consumer-image-app-crates-offline`: `melt new --ci forgectl` scaffolds an app in the image, and
#                   the app adds tokio's `signal` feature, whose `signal-hook-registry` the image does not cache. Its
#                   lockfile is updated in the image with network, the Melt git source served from the cache. The app's
#                   own `ci/Dockerfile` is built, with its FROM pointed at <image> (a local build has no registry
#                   digest), and `cargo build --locked --offline` passes in it with --network none. Then the defeat
#                   run: the same Dockerfile with its `cargo fetch` step dropped must fail on `signal-hook-registry`.
#                   Needs network for the lockfile update and the image build, as forgectl's host build has.
# all               tools, offline and defeat-git-cache in order (the default). publish-consumer-image.sh runs it.
#
# Every container runs as the invoking uid with no network. The app is written under a host directory,
# ${MELT_CI_TEST_DIR:-$HOME/tmp/melt-consumer-image-test}, removed on exit. Exit 0 when every chosen test holds.
set -euo pipefail

image=${1:?usage: consumer-image-test.sh <image> [tools|offline|defeat-git-cache|app-crates|all]}
mode=${2:-all}

base=${MELT_CI_TEST_DIR:-$HOME/tmp/melt-consumer-image-test}
mkdir -p "$base"
work=$(mktemp -d "$base/run.XXXXXX")
built=()
cleanup() {
  local t
  for t in "${built[@]}"; do docker rmi -f "$t" >/dev/null 2>&1 || true; done
  rm -rf "$work"
}
trap cleanup EXIT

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

# The app-crates test and its defeat run. The app is scaffolded once and shared.
app_crates() {
  echo "== app-crates: $image"
  run '
    set -euo pipefail
    mkdir -p home && rm -rf app
    melt new app --ci forgectl --melt-tag "$MELT_CI_TAG"
    cd app
    test -f ci/Dockerfile
    grep -q "^COPY Cargo.toml Cargo.lock " ci/Dockerfile
    grep -q "cargo fetch --locked" ci/Dockerfile
    grep -q "dockerfile:ci/Dockerfile:\." .forgectl.yaml
    printf "tokio = { version = \"1\", features = [\"signal\"] }\n" >> crates/server/Cargo.toml
  '
  # The lockfile update needs crates.io. The Melt git source stays at its locked commit, which the cache holds.
  docker run --rm --user "$(id -u):$(id -g)" -e HOME=/work/home -e CARGO_NET_OFFLINE=false \
    -v "$work:/work" -w /work/app "$image" bash -c '
      set -euo pipefail
      cargo update --workspace
      grep -q "name = \"signal-hook-registry\"" Cargo.lock
    '
  # The app's ci/Dockerfile, FROM the image under test. Every other line is the scaffold's.
  sed -E "s|^FROM .*|FROM $image|" "$work/app/ci/Dockerfile" > "$work/app.Dockerfile"
  # The defeat Dockerfile: the same with the RUN step that holds `cargo fetch` (and its continuation lines) dropped.
  awk '
    /^RUN / { block = $0; while (block ~ /\\$/) { if ((getline line) <= 0) break; block = block "\n" line }
              if (block ~ /cargo fetch/) next; print block; next }
    { print }
  ' "$work/app.Dockerfile" > "$work/defeat.Dockerfile"
  if grep -q "CARGO_NET_OFFLINE=false cargo fetch" "$work/defeat.Dockerfile"; then
    echo "app-crates: FAILED: the defeat Dockerfile still fetches" >&2
    exit 1
  fi
  local tagbase="melt-ci-app-crates-test:$(basename "$work" | tr 'A-Z' 'a-z')"
  built+=("$tagbase-app" "$tagbase-defeat")
  docker build -q -f "$work/app.Dockerfile" -t "$tagbase-app" "$work/app" >/dev/null
  docker build -q -f "$work/defeat.Dockerfile" -t "$tagbase-defeat" "$work/app" >/dev/null

  local script='
    set -euo pipefail
    mkdir -p /work/home
    cd /work/app
    cargo build --locked --offline -p app-server
  '
  docker run --rm --network none --user "$(id -u):$(id -g)" -e HOME=/work/home \
    -v "$work:/work" -w /work "$tagbase-app" bash -c "$script"
  echo "app-crates: ok (the app's ci/Dockerfile builds it offline)"

  echo "== defeat-app-crates: $image"
  local log="$work/defeat-app.log"
  if docker run --rm --network none --user "$(id -u):$(id -g)" -e HOME=/work/home \
    -v "$work:/work" -w /work "$tagbase-defeat" bash -c "$script" >"$log" 2>&1; then
    cat "$log"
    echo "defeat-app-crates: FAILED: the app built offline with no fetch step, so the test does not test it" >&2
    exit 1
  fi
  if ! grep -q "signal-hook-registry" "$log"; then
    cat "$log"
    echo "defeat-app-crates: FAILED: the build failed, but not on signal-hook-registry" >&2
    exit 1
  fi
  grep -m 3 -E "signal-hook-registry|error" "$log"
  echo "defeat-app-crates: ok (without the fetch step the build fails on signal-hook-registry)"
}

case "$mode" in
  tools) tools ;;
  offline) offline ;;
  defeat-git-cache) defeat_git_cache ;;
  app-crates) app_crates ;;
  all) tools && offline && defeat_git_cache ;;
  *) echo "unknown mode: $mode" >&2; exit 2 ;;
esac
