#!/usr/bin/env bash
# Builds the agent sandbox image and prints its image ID.
#
# Step one builds ctl's agent image from ctl's own Dockerfile. Step two adds
# this repository's layer from ci/agent-sandbox/Dockerfile. Pass the image ID
# it prints to `workctl sandbox set --image`, so the sandbox runs exactly this
# build. Run it from the repository root.
set -euo pipefail

ctl_dir="${CTL_DIR:-$HOME/superfield/ctl}"
tag="${AGENT_IMAGE_TAG:-monorepo-agent:bun-$(cat ci/bun.version)}"

docker build -q -f "$ctl_dir/docker/claude-agent.Dockerfile" -t forge-agent-claude "$ctl_dir" >/dev/null
docker build -q -f ci/agent-sandbox/Dockerfile -t "$tag" . >/dev/null

docker run --rm --network none --user "$(id -u):$(id -g)" "$tag" bash -c \
    'claude --version && cargo --version && cargo clippy --version && rustfmt --version && rust-analyzer --version && bun --version && prettier --version && cargo audit --version && git --version' >&2
docker image inspect --format '{{.Id}}' "$tag"
