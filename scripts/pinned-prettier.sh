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

# prettier runs under bun in the CI image. Bun sets O_NONBLOCK on the stdout and stderr it shares with the rest of the gate, and a
# later write by any other process then fails with EAGAIN once the pipe is full. Every call in a gate script goes
# through this function, which clears the flag again when prettier ends (scripts/blocking-stdio.sh).
# shellcheck source=blocking-stdio.sh
source "$(dirname "${BASH_SOURCE[0]}")/blocking-stdio.sh"
prettier() {
  local rc=0
  command prettier "$@" || rc=$?
  restore_blocking_stdio
  return "$rc"
}
