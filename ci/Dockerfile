# rust:1.98, pinned by digest. forgectl refuses a CI image whose base can move under a verdict
# (ctl docs/technical/ci-sandbox-backends.md).
FROM rust:1.98@sha256:a8a5f0a1e5fe7dfe1d352591e4a1c7dd2c08fd70475cae872cf3458ba0df0546

# The sandbox runs as the invoking host user's numeric uid, which has no passwd
# entry here. The image adds none (ci/docker-entrypoint.sh says why).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        python3 python3-yaml git curl unzip ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# The step runs as the host user's uid, but the source tree it mounts may be
# owned by another uid, such as a checkout another account made. Git refuses
# such a tree as "dubious ownership", and both the doc gates and Platform's
# release tests run git on it. Git honours safe.directory only from system or
# global config, and a local file:// clone drops GIT_CONFIG_* variables, so it
# is set here. The image only ever holds a throwaway CI run.
RUN git config --system --add safe.directory '*'

# The Docker client only. The job runs as an unprivileged uid and reaches
# forgectl's per-run, policy-checked docker API proxy through DOCKER_HOST
# (capability docker_api in .forgectl.yaml). The image carries no Docker
# daemon: a daemon of its own would need root in a privileged container, and
# the CI command never runs as root (ci/docker-entrypoint.sh refuses uid 0).
RUN apt-get update \
    && apt-get install -y --no-install-recommends docker-cli \
    && rm -rf /var/lib/apt/lists/*

# Platform's browser tests drive a real headless Chromium over CDP and never
# skip. They find it through CDP_CHROME_BIN. Debian's package installs the
# binary at /usr/bin/chromium.
RUN apt-get update \
    && apt-get install -y --no-install-recommends chromium fonts-liberation \
    && rm -rf /var/lib/apt/lists/* \
    && /usr/bin/chromium --version
ENV CDP_CHROME_BIN=/usr/bin/chromium

# Bun runs prettier for the document format check and Sharp's tsserver bridge.
# ci/bun.version pins the version the repository is developed against.
COPY ci/bun.version /opt/bun/bun.version
RUN curl -fsSL https://bun.sh/install \
        | BUN_INSTALL=/usr/local bash -s "bun-v$(cat /opt/bun/bun.version)" \
    && test "$(bun --version)" = "$(cat /opt/bun/bun.version)"

# Sharp's tsserver bridge (crates/sharp/ts-bridge) imports `typescript`. The CI
# job has no egress, so the package is installed here at the version the
# bridge's bun.lock pins. The source tree arrives as a bind mount without
# node_modules, so NODE_PATH points bun at this copy. The bridge test runs bun
# with --no-install and fails by name if the package does not resolve.
COPY crates/sharp/ts-bridge/package.json crates/sharp/ts-bridge/bun.lock /opt/sharp-ts-bridge/
RUN cd /opt/sharp-ts-bridge \
    && bun install --frozen-lockfile \
    && chmod -R a+rX /opt/sharp-ts-bridge \
    && test -f node_modules/typescript/package.json
ENV NODE_PATH=/opt/sharp-ts-bridge/node_modules

# Prettier is installed here, at the version ci/prettier.version pins. The CI
# job has no egress, so scripts/check-doc-prettier.sh runs this binary and never
# downloads. The image has no node, so the wrapper runs prettier under bun.
COPY ci/prettier.version /opt/prettier/prettier.version
RUN cd /opt/prettier \
    && bun add --exact "prettier@$(cat prettier.version)" \
    && printf '#!/bin/sh\nexec bun /opt/prettier/node_modules/prettier/bin/prettier.cjs "$@"\n' \
        > /usr/local/bin/prettier \
    && chmod 0755 /usr/local/bin/prettier \
    && chmod -R a+rX /opt/prettier \
    && test "$(prettier --version)" = "$(cat prettier.version)"

# rust images ship rustc and cargo only. The gates need rustfmt and clippy.
# Sharp's merge and scenario tests need rust-analyzer, at the same pinned
# toolchain, and fail by name without it.
# Re-open the toolchain directories so any uid can write cache entries.
RUN rustup component add rustfmt clippy rust-analyzer \
    && rust-analyzer --version \
    && chmod -R a+rwX /usr/local/cargo /usr/local/rustup

# The dependency audit gate (scripts/check-cargo-audit.py). The CI job has no egress, so the
# cargo-audit version ci/cargo-audit.version pins and the RustSec advisory database at the revision
# ci/advisory-db.rev pins are both fetched here, at build time. The gate runs cargo audit with
# --no-fetch and refuses a database that is missing, at another revision, or stale. cargo-audit
# builds in a throwaway CARGO_HOME so the image's registry cache stays as the layer above left it.
COPY ci/cargo-audit.version ci/advisory-db.rev /opt/cargo-audit/
RUN CARGO_HOME=/opt/cargo-audit/home cargo install --locked --root /usr/local \
        cargo-audit --version "$(cat /opt/cargo-audit/cargo-audit.version)" \
    && rm -rf /opt/cargo-audit/home \
    && test "$(cargo audit --version | awk '{print $NF}')" = "$(cat /opt/cargo-audit/cargo-audit.version)" \
    && git init -q /opt/rustsec-advisory-db \
    && git -C /opt/rustsec-advisory-db fetch -q --depth 1 https://github.com/rustsec/advisory-db.git \
        "$(cat /opt/cargo-audit/advisory-db.rev)" \
    && git -C /opt/rustsec-advisory-db checkout -q FETCH_HEAD \
    && test "$(git -C /opt/rustsec-advisory-db rev-parse HEAD)" = "$(cat /opt/cargo-audit/advisory-db.rev)" \
    && chmod -R a+rX /opt/rustsec-advisory-db

# The governed embedding weights (docs/architecture.md, "Model weights"). The CI job has no egress, so
# scripts/fetch-embed-weights.sh installs them here, at build time, at the revision models/embedding.lock pins,
# and checks every file against models/embedding.sha256. nexum's embedding tests read them through
# NEXUM_MODEL_DIR. Nexum compiles in the same manifest and refuses a missing file or a wrong digest.
COPY models/embedding.lock models/embedding.sha256 /opt/embed-weights-src/models/
COPY scripts/fetch-embed-weights.sh /opt/embed-weights-src/scripts/
RUN bash /opt/embed-weights-src/scripts/fetch-embed-weights.sh /opt/embed-weights \
    && chmod -R a+rX /opt/embed-weights \
    && rm -rf /opt/embed-weights-src
ENV NEXUM_MODEL_DIR=/opt/embed-weights

# The entrypoint refuses to run the CI command as uid 0.
COPY ci/docker-entrypoint.sh /usr/local/bin/ci-entrypoint
RUN chmod 0755 /usr/local/bin/ci-entrypoint
ENTRYPOINT ["/usr/local/bin/ci-entrypoint"]

# There is deliberately no COPY of the source and no dependency fetch. The
# source arrives as a per-run bind mount, and caches are per-step mounts named
# in .forgectl.yaml.
