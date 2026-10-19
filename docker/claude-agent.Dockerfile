# Agent image for `workctl sandbox` runs under the Claude login.
#
# Claude Code plus this repository's Rust toolchain, so a sandboxed
# `workctl work --vendor claude --flow monorepo-development` run can edit,
# build, test and commit the feature it was given. The toolchain comes from
# the official rust image; `cargo test --workspace`, clippy and rustfmt are
# part of that image.
#
# Build it with (from the repository root):
#     docker build -f docker/claude-agent.Dockerfile -t forge-agent-claude .
# Then point the sandbox at it:
#     workctl sandbox set --image forge-agent-claude
#
# Credentials are never baked in. The Claude login is mounted read-only at
# run time by `workctl` from the host login profile, so no API key is needed
# and none is forwarded.

# rust:latest on Debian trixie, pinned by digest so a rebuild months from now
# uses the exact same base — re-resolve with:
#   docker pull rust:latest && docker inspect --format='{{index .RepoDigests 0}}' rust:latest
FROM rust@sha256:e259494b14672950a909b4c54527e19d29cae6ebf980672114c8bb85e5594e4a

# git is required, not optional: the agent commits its work, and the forge reads
# those commits to decide whether anything actually happened. nodejs and npm
# are needed only to install the Claude Code CLI below.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        git \
        ca-certificates \
        curl \
        nodejs \
        npm \
    && rm -rf /var/lib/apt/lists/*

# The rust image ships the minimal profile, so clippy and rustfmt are added
# here: they are the other two host gates in AGENTS.md.
RUN rustup component add clippy rustfmt

# Claude Code. Pinned rather than tracking latest, so a run is reproducible
# and an upstream change cannot alter behaviour mid-project. Bump the ARG and
# rebuild; the same pin is used by docker/agent.Dockerfile.
ARG CLAUDE_CODE_VERSION=2.1.237
RUN npm install -g "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
    && claude --version

# git refuses to operate on a repository owned by a different user, which is
# exactly what a bind-mounted worktree looks like from inside the container.
# This is an ownership check and never a write boundary: what the container
# may write is decided by the harness's bind mounts (see "Sandboxing" in
# docs/architecture.md).
RUN git config --system --add safe.directory '*'

# The agent commits, so it needs an identity. Overridden by any repo-local
# config the worktree already carries.
RUN git config --system user.email "agent@forge.local" \
    && git config --system user.name "forge agent"

CMD ["claude", "--version"]
