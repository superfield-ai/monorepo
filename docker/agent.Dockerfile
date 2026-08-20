# Reference agent image for `workctl sandbox`.
#
# THIS IS A STARTING POINT, NOT THE IMAGE YOU SHOULD RUN.
#
# The container is where your project's work actually happens, so it needs your
# project's toolchain — compilers, package managers, linters, test runners. This
# file has none of that, because it cannot know what your project is. Copy it,
# add what your build needs, and point the sandbox at your image:
#
#     docker build -f my-agent.Dockerfile -t my-agent .
#     workctl sandbox set --image my-agent --env ANTHROPIC_API_KEY
#
# The same image can serve the forge's CI and compliance commands, which keeps
# one definition of "the environment work happens in":
#
#     forgectl set-ci-command "docker run --rm -v \$(pwd):/w -w /w my-agent cargo test"
#
# Credentials are never baked in. `workctl sandbox set --env NAME` forwards the
# host's value at run time via `docker run -e NAME`, so secrets stay in the
# caller's environment and out of both the image and the database.

FROM node:22-slim

# git is required, not optional: the agent commits its work, and the forge reads
# those commits to decide whether anything actually happened.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        git \
        ca-certificates \
        curl \
    && rm -rf /var/lib/apt/lists/*

# Claude Code. Pin a version rather than tracking latest, so a run is
# reproducible and an upstream change cannot alter behaviour mid-project.
ARG CLAUDE_CODE_VERSION=2.1.237
RUN npm install -g "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}"

# Other agent CLIs install differently — OpenCode and Codex ship native binaries
# rather than npm packages. Add whichever you actually use, for example:
#   RUN curl -fsSL https://opencode.ai/install | bash
#   RUN npm install -g @openai/codex

# The harness mounts the worktree at its host path and sets the working
# directory, so nothing here needs to know where the code will live.
#
# Running as root inside the container means files written to the mounted
# worktree are owned by root on the host. If that matters, pass your own ids:
#   workctl sandbox set --image my-agent --arg=--user=1000:1000
# and make sure the image has a matching user.

# git refuses to operate on a repository owned by a different user, which is
# what a bind-mounted worktree looks like from inside the container.
RUN git config --system --add safe.directory '*'

CMD ["bash"]
