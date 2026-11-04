# The Melt consumer CI image (`consumer-melt-ci-image`, docs/design/consumer-ci.md). One image per melt release tag.
# A Melt app outside the monorepo names it in `ci.image` of its .forgectl.yaml. Its CI job runs with no network and no
# secrets, and the monorepo is private, so everything the app's gate needs is baked in here: the toolchain, yq,
# cargo-deny, the melt CLI built at the tag, and a cargo cache that resolves the tag's melt git dependencies offline.
#
# Do not `docker build` this file by hand. ci/build-consumer-image.sh stages the context: `src/` is `git archive` of the
# tag, `monorepo.git/` is a bare clone of the tag's history, and `ci/` holds the pins below. The monorepo checkout is
# where the sources already are, so no GitHub credential is needed and none reaches the image.

# rust:1.98, pinned by digest, the same base as the monorepo's own ci/Dockerfile.
FROM rust:1.98@sha256:a8a5f0a1e5fe7dfe1d352591e4a1c7dd2c08fd70475cae872cf3458ba0df0546

ARG MELT_TAG
ARG MELT_COMMIT
ARG MELT_GIT_URL=https://github.com/superfield-ai/monorepo
RUN test -n "$MELT_TAG" && test -n "$MELT_COMMIT"
LABEL org.opencontainers.image.title="melt-ci" \
      org.opencontainers.image.version="$MELT_TAG" \
      org.opencontainers.image.revision="$MELT_COMMIT" \
      org.opencontainers.image.source="$MELT_GIT_URL"

# The CI job runs as the host user's uid, which has no passwd entry here, so every cache below is opened to any uid.
# A generated app's rust-toolchain.toml says `channel = "stable"`. With no network rustup cannot install a toolchain by
# that name, so the image's own toolchain is pinned for every cargo call. The base image ships git and curl.
ENV RUSTUP_TOOLCHAIN=1.98.1-x86_64-unknown-linux-gnu
RUN rustup component add rustfmt clippy \
    && rustup target add wasm32-unknown-unknown \
    && rustfmt --version \
    && cargo clippy --version \
    && git --version

# mikefarah yq v4, the one binary yq.version names, checked against the sha256 the release publishes (yq.sha256).
# Debian's `yq` package is a different program (the Python jq wrapper), so it is never installed.
COPY ci/yq.version ci/yq.sha256 /opt/yq/
RUN curl -fsSL "https://github.com/mikefarah/yq/releases/download/v$(cat /opt/yq/yq.version)/yq_linux_amd64" \
        -o /usr/local/bin/yq \
    && echo "$(cat /opt/yq/yq.sha256)  /usr/local/bin/yq" | sha256sum -c - \
    && chmod 0755 /usr/local/bin/yq \
    && yq --version | grep -q "version v$(cat /opt/yq/yq.version)\$"

# cargo-deny at the version cargo-deny.version pins, built --locked in a throwaway CARGO_HOME so the image's own cache
# holds only what the seed app below fetched.
COPY ci/cargo-deny.version /opt/cargo-deny/
RUN CARGO_HOME=/opt/cargo-deny/home cargo install --locked --root /usr/local \
        cargo-deny --version "$(cat /opt/cargo-deny/cargo-deny.version)" \
    && rm -rf /opt/cargo-deny/home \
    && test "$(cargo deny --version | awk '{print $2}')" = "$(cat /opt/cargo-deny/cargo-deny.version)"

# The melt CLI, built from the tag's source with the monorepo's own Cargo.lock. MELT_RELEASE_TAG and
# MELT_RELEASE_COMMIT are compiled in, so `melt --version` names the tag. The build tree is dropped.
COPY src /opt/melt-src
RUN MELT_RELEASE_TAG="$MELT_TAG" MELT_RELEASE_COMMIT="$MELT_COMMIT" \
        CARGO_HOME=/opt/melt-build/home CARGO_TARGET_DIR=/opt/melt-build/target \
        cargo install --locked --root /usr/local --path /opt/melt-src/melt/crates/melt-cli \
    && rm -rf /opt/melt-build /opt/melt-src \
    && test "$(melt --version | awk '{print $2}')" = "$MELT_TAG"

# The cargo cache. A seed app is scaffolded by the melt CLI above, pinned to the tag, and fetched for every target, so
# CARGO_HOME holds the git database and checkout of the monorepo at the tag and every crates.io crate a scaffolded app
# locks. The fetch reads the bare clone through a git `insteadOf` that lives only in this step's GIT_CONFIG_GLOBAL, and
# cargo keys its cache by the URL the app's Cargo.toml names, so the cache serves the real GitHub URL. The bare clone,
# the seed app and the rewrite are all removed: the image holds cargo's cache and nothing that redirects a fetch.
COPY monorepo.git /opt/melt-git/monorepo.git
RUN mkdir -p /opt/melt-seed \
    && printf '[url "file:///opt/melt-git/monorepo.git"]\n\tinsteadOf = %s\n' "$MELT_GIT_URL" > /opt/melt-seed/gitconfig \
    && cd /opt/melt-seed \
    && GIT_CONFIG_GLOBAL=/opt/melt-seed/gitconfig CARGO_NET_GIT_FETCH_WITH_CLI=true \
        melt new seed --ci forgectl --melt-git "$MELT_GIT_URL" --melt-tag "$MELT_TAG" \
    && test -f seed/Cargo.lock \
    && grep -q "git+$MELT_GIT_URL?tag=" seed/Cargo.lock \
    && cd seed \
    && GIT_CONFIG_GLOBAL=/opt/melt-seed/gitconfig CARGO_NET_GIT_FETCH_WITH_CLI=true cargo fetch --locked \
    && cd / \
    && rm -rf /opt/melt-seed /opt/melt-git \
    && test -n "$(ls /usr/local/cargo/git/db)" \
    && chmod -R a+rwX /usr/local/cargo /usr/local/rustup

# The job has no network. Offline cargo resolves a fresh app's lock (`melt new` runs `cargo generate-lockfile`) and
# builds a locked one from the cache above, and fails by name on anything the cache lacks instead of trying the network.
ENV CARGO_NET_OFFLINE=true
ENV MELT_CI_TAG=$MELT_TAG

# No entrypoint and no source: the app's tree arrives as forgectl's per-run bind mount, and forgectl runs its
# ci.command as the invoking uid.
