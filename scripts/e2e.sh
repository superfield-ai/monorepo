#!/usr/bin/env bash
#
# Run the end-to-end suite: a real agent, in a container, driving the real forge.
#
# Builds the agent image if it is missing, then runs the tests. Uses OpenCode
# against a free model, so a run costs nothing.
#
#     ./scripts/e2e.sh                    # build if needed, then run
#     ./scripts/e2e.sh --rebuild          # force a rebuild first
#     FORGE_E2E_MODEL=... ./scripts/e2e.sh
#
# OPENCODE_API_KEY must be set. It is forwarded into the container at run time
# and never stored.

set -euo pipefail

IMAGE="forge-agent-opencode"
DOCKERFILE="docker/opencode.Dockerfile"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ "${1:-}" == "--rebuild" ]]; then
    REBUILD=1
    shift
else
    REBUILD=0
fi

if [[ -z "${OPENCODE_API_KEY:-}" ]]; then
    echo "OPENCODE_API_KEY is not set." >&2
    echo >&2
    echo "OpenCode stores its key at ~/.local/share/opencode/auth.json; export it with:" >&2
    echo "  export OPENCODE_API_KEY=\$(python3 -c \"import json;print(json.load(open('\$HOME/.local/share/opencode/auth.json'))['opencode']['key'])\")" >&2
    exit 1
fi

if ! docker --version >/dev/null 2>&1; then
    echo "docker is not usable; the suite runs agents in containers." >&2
    exit 1
fi

if [[ "$REBUILD" == "1" ]] || ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    echo "==> building $IMAGE from $DOCKERFILE"
    docker build -f "$DOCKERFILE" -t "$IMAGE" .
else
    echo "==> using existing image $IMAGE (--rebuild to refresh)"
fi

echo "==> building the workspace"
cargo build --workspace --quiet

echo "==> running the end-to-end suite"
# Serially: each test drives docker and a live model, and they are slow enough
# that interleaved output would be unreadable.
cargo test -p workctl --test e2e_opencode -- --ignored --test-threads=1 --nocapture "$@"
