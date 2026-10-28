# The agent image for this repository's `workctl sandbox`.
#
# The base is ctl's agent image, built from ctl's own
# docker/claude-agent.Dockerfile: Claude Code, cargo, clippy, rustfmt, node,
# npm and git. This file adds only what this workspace needs on top of it:
# bun at the version in ci/bun.version, rust-analyzer, and the pins the fast
# gate checks. The host toolchain
# is never mounted. Build it with ci/agent-sandbox/build.sh, which builds the
# base first. The image, egress hosts and limits are recorded under "Running
# the loop unattended" in docs/engineering-strategy.md section 5.
ARG BASE=forge-agent-claude
FROM ${BASE}

RUN apt-get update \
    && apt-get install -y --no-install-recommends unzip \
    && rm -rf /var/lib/apt/lists/*

# bun from its pinned release zip, checked against the sha256 that release
# publishes in SHASUMS256.txt. Bump BUN_VERSION with ci/bun.version, and
# BUN_SHA256 with it.
ARG BUN_VERSION=1.3.14
ARG BUN_SHA256=951ee2aee855f08595aeec6225226a298d3fea83a3dcd6465c09cbccdf7e848f
COPY ci/bun.version /opt/bun/bun.version
RUN test "$(cat /opt/bun/bun.version)" = "${BUN_VERSION}" \
    && curl -fsSL -o /opt/bun/bun.zip \
        "https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VERSION}/bun-linux-x64.zip" \
    && echo "${BUN_SHA256}  /opt/bun/bun.zip" | sha256sum -c - \
    && unzip -q /opt/bun/bun.zip -d /opt/bun \
    && install -m 0755 /opt/bun/bun-linux-x64/bun /usr/local/bin/bun \
    && ln -s /usr/local/bin/bun /usr/local/bin/bunx \
    && rm -rf /opt/bun/bun.zip /opt/bun/bun-linux-x64 \
    && test "$(bun --version)" = "${BUN_VERSION}"

# The agent runs as the host uid with no home of its own, so rustup's files
# must be readable by any uid.
RUN rustup component add rust-analyzer \
    && chmod -R a+rX "${RUSTUP_HOME:-/usr/local/rustup}" \
    && rust-analyzer --version

# The agent runs `bash scripts/ci-gates.sh fast` before it commits. Those gates
# never download, so the pins they check are installed here the way
# ci/Dockerfile installs them: python3-yaml, prettier at ci/prettier.version,
# Blueprint's `yaml` package at blueprint/bun.lock, cargo-audit at
# ci/cargo-audit.version, and the RustSec database at ci/advisory-db.rev.
# Rebuild the image when one of those files changes.
RUN apt-get update \
    && apt-get install -y --no-install-recommends python3 python3-yaml \
    && rm -rf /var/lib/apt/lists/*

COPY ci/prettier.version /opt/prettier/prettier.version
RUN cd /opt/prettier \
    && bun add --exact "prettier@$(cat prettier.version)" \
    && printf '#!/bin/sh\nexec bun /opt/prettier/node_modules/prettier/bin/prettier.cjs "$@"\n' \
        > /usr/local/bin/prettier \
    && chmod 0755 /usr/local/bin/prettier \
    && chmod -R a+rX /opt/prettier \
    && test "$(prettier --version)" = "$(cat prettier.version)"

# Blueprint's tools import `yaml` at the version blueprint/bun.lock pins, and the gate runs bun with
# --no-install, as ci/Dockerfile installs it.
COPY blueprint/package.json blueprint/bun.lock /opt/blueprint-tooling/
RUN cd /opt/blueprint-tooling \
    && bun install --frozen-lockfile \
    && chmod -R a+rX /opt/blueprint-tooling \
    && test -f node_modules/yaml/package.json
ENV NODE_PATH=/opt/blueprint-tooling/node_modules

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

CMD ["claude", "--version"]
