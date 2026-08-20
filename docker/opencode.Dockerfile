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

FROM debian:bookworm-slim

# git is required, not optional: the agent commits its work, and the forge reads
# those commits to decide whether anything actually happened. python3 is here as
# a stand-in project toolchain for the fixtures the suite builds.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        git \
        ca-certificates \
        curl \
        unzip \
        python3 \
    && rm -rf /var/lib/apt/lists/*

# OpenCode ships a native binary rather than an npm package. The installer
# ignores any install-dir hint and always writes to $HOME/.opencode/bin, so move
# the binary onto the global PATH afterwards — leaving it under /root would make
# it unreachable whenever the container runs as another uid (--arg=--user).
RUN curl -fsSL https://opencode.ai/install | bash \
    && mv "$HOME/.opencode/bin/opencode" /usr/local/bin/opencode \
    && chmod 0755 /usr/local/bin/opencode \
    && rm -rf "$HOME/.opencode" \
    && opencode --version

# git refuses to operate on a repository owned by a different user, which is
# exactly what a bind-mounted worktree looks like from inside the container.
RUN git config --system --add safe.directory '*'

# The agent commits, so it needs an identity. Overridden by any repo-local
# config the worktree already carries.
RUN git config --system user.email "agent@forge.local" \
    && git config --system user.name "forge agent"

CMD ["opencode", "--version"]
