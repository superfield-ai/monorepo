#!/usr/bin/env bash
# pinned-prettier.sh — the one prettier the document format gate runs.
#
# Sourced by scripts/check-doc-prettier.sh and tests/doc-prettier-coverage-selftest.sh.
# ci/Dockerfile installs prettier at the version ci/prettier.version pins, and the CI
# job has no egress. So this never downloads: it runs the `prettier` on PATH and fails
# when it is missing or is not the pinned version. A developer host installs it with
# `bun add -g prettier@$(cat ci/prettier.version)`.

require_pinned_prettier() {
  local want have
  want="$(tr -d '[:space:]' < ci/prettier.version)"
  if ! command -v prettier >/dev/null 2>&1; then
    echo "prettier is not on PATH. Install prettier@$want (ci/prettier.version)." >&2
    return 1
  fi
  have="$(prettier --version)"
  if [ "$have" != "$want" ]; then
    echo "prettier on PATH is $have, but ci/prettier.version pins $want." >&2
    return 1
  fi
}
