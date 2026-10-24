# Agent image for the end-to-end test suite: OpenCode plus a toolchain.
#
# This is the image the e2e suite builds and runs, chosen because OpenCode
# offers free models — the suite can exercise a real agent on every run without
# spending anything. The paid vendors (Claude, Codex, Antigravity) are a later
# step; the harness already supports them, nothing here is opencode-specific
# beyond the install.
#
# Build it with:
#     docker build -f docker/opencode.Dockerfile -t forge-agent-opencode .
# or just run the suite, which builds it if missing:
#     ./scripts/e2e.sh
#
# Credentials are never baked in. The harness forwards OPENCODE_API_KEY from the
# caller's environment at run time (`docker run -e OPENCODE_API_KEY`), which
# OpenCode accepts in place of an on-disk auth.json.

# debian:bookworm-slim, pinned by digest rather than a mutable tag so a rebuild
# months from now uses the exact same base — re-resolve with:
#   docker pull debian:bookworm-slim && docker inspect --format='{{index .RepoDigests 0}}' debian:bookworm-slim
FROM debian@sha256:abd67ffcfa541b485a3dff59865ab629aa048a6c613e639d36e7456b0b229241

# git is required, not optional: the agent commits its work, and the forge reads
# those commits to decide whether anything actually happened. python3 is here as
# a stand-in project toolchain for the fixtures the suite builds. tar unpacks
# the pinned OpenCode release below.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        git \
        ca-certificates \
        curl \
        tar \
        python3 \
    && rm -rf /var/lib/apt/lists/*

# OpenCode ships a native binary, downloaded and verified directly rather than
# through `curl | bash` — the installer at opencode.ai/install always resolves
# "latest" unless pinned, and does not verify a checksum either way (confirmed:
# its release assets carry no published SHA256SUMS/checksums file for the CLI
# tarball — only the desktop app's electron-builder manifest is signed, which
# is a different artifact). Pinning both the version and a checksum recorded
# from a real download turns "whatever curl fetches at build time" into an
# exact, auditable byte sequence — not upstream-signed, since nothing here is,
# but reproducible and tamper-evident against this Dockerfile's own history.
#
# To bump the version: download the new release's linux-x64 tarball, compute
# `sha256sum`, and update both ARGs.
#   curl -fsSLO https://github.com/anomalyco/opencode/releases/download/v<VERSION>/opencode-linux-x64.tar.gz
#   sha256sum opencode-linux-x64.tar.gz
ARG OPENCODE_VERSION=1.18.21
ARG OPENCODE_LINUX_X64_SHA256=d910c3ed7613bb5791a328904615d41cc25b7d3a6b470e3199ab0426a995b38a
RUN curl -fsSL -o /tmp/opencode.tar.gz \
        "https://github.com/anomalyco/opencode/releases/download/v${OPENCODE_VERSION}/opencode-linux-x64.tar.gz" \
    && echo "${OPENCODE_LINUX_X64_SHA256}  /tmp/opencode.tar.gz" | sha256sum -c - \
    && tar xzf /tmp/opencode.tar.gz -C /usr/local/bin opencode \
    && chmod 0755 /usr/local/bin/opencode \
    && rm -f /tmp/opencode.tar.gz \
    && opencode --version

# git refuses to operate on a repository owned by a different user, which is
# exactly what a bind-mounted worktree looks like from inside the container.
# Note that this is an ownership check and never a write boundary. What the
# container may write to is decided entirely by the harness's bind mounts: the
# git directory it sees is a throwaway copy, and the repository's real refs,
# config and hooks are not mounted into it at all. See "Sandboxing" in
# docs/architecture.md.
RUN git config --system --add safe.directory '*'

# The agent commits, so it needs an identity. Overridden by any repo-local
# config the worktree already carries.
RUN git config --system user.email "agent@forge.local" \
    && git config --system user.name "forge agent"

CMD ["opencode", "--version"]
