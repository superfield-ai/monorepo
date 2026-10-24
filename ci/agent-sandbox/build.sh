#!/usr/bin/env bash
# Builds the agent sandbox image and prints its image ID.
#
# Step one builds ctl's agent image from ctl's own Dockerfile, at
# ctl/docker/claude-agent.Dockerfile in this repository. Step two adds this
# repository's layer from ci/agent-sandbox/Dockerfile. Pass the image ID it
# prints to `workctl sandbox set --image`, so the sandbox runs exactly this
# build. Run it from the repository root.
#
# Until `ctl-import-retire-old-repo` the base came from `$HOME/superfield/ctl`,
# the pre-import standalone checkout. That was a second source of truth for the
# sandbox: a stale checkout there built a different agent image than the branch
# under test describes, and the retired repository is gone. ctl's Dockerfile has
# no COPY, so its layers never read the build context and the image this builds
# is the same one the old path built. See "Retiring the standalone ctl
# repository" in docs/engineering-strategy.md section 3.
set -euo pipefail

tag="${AGENT_IMAGE_TAG:-monorepo-agent:bun-$(cat ci/bun.version)}"

docker build -q -f ctl/docker/claude-agent.Dockerfile -t forge-agent-claude ctl >/dev/null
docker build -q -f ci/agent-sandbox/Dockerfile -t "$tag" . >/dev/null

docker run --rm --network none --user "$(id -u):$(id -g)" "$tag" bash -c \
    'claude --version && cargo --version && cargo clippy --version && rustfmt --version && rust-analyzer --version && bun --version && prettier --version && cargo audit --version && git --version' >&2
docker image inspect --format '{{.Id}}' "$tag"
