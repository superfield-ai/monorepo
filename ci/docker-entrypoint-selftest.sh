#!/usr/bin/env bash
# Self-test of ci/docker-entrypoint.sh: the CI command never runs as root.
#
# A fake `id` on PATH makes the entrypoint see uid 0, then an ordinary uid.
#   uid 0     the entrypoint refuses by name and the command never runs.
#   uid 1003  the command runs, and the entrypoint gives it no passwd entry.
#             testpg supplies the only one, to initdb and postgres
#             (ci-testpg-nss-wrapper-uid): a second one here hid the uid from it.
# It also fails if the entrypoint starts a Docker daemon again: CI gets
# containers from forgectl's docker API proxy, never from a root dockerd.
# It needs no Docker and runs in the `fast` gate.
set -euo pipefail

entry="$(cd "$(dirname "$0")" && pwd)/docker-entrypoint.sh"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() {
  echo "docker-entrypoint selftest: $*" >&2
  exit 1
}

mkdir -p "$scratch/bin" "$scratch/tmp"
fake_id() {
  printf '#!/bin/sh\ncase "$1" in -u) echo %s ;; -g) echo %s ;; *) exit 2 ;; esac\n' "$1" "$2" >"$scratch/bin/id"
  chmod 0755 "$scratch/bin/id"
}
# The command the entrypoint runs: it leaves a marker and prints the environment it was given.
cmd=(sh -c 'touch "$1"; env' cmd "$scratch/ran")

# uid 0: refused by name, the command never runs.
fake_id 0 0
rm -f "$scratch/ran"
if PATH="$scratch/bin:$PATH" TMPDIR="$scratch/tmp" sh "$entry" "${cmd[@]}" >"$scratch/out" 2>"$scratch/err"; then
  fail "the entrypoint ran the command as uid 0"
fi
grep -q 'refusing to run the CI command as root' "$scratch/err" ||
  fail "the uid 0 refusal does not name its reason: $(cat "$scratch/err")"
[ ! -e "$scratch/ran" ] || fail "the command ran as uid 0"

# An ordinary uid: the command runs, with no passwd entry from the entrypoint.
fake_id 1003 1003
rm -f "$scratch/ran"
env -u LD_PRELOAD -u NSS_WRAPPER_PASSWD -u NSS_WRAPPER_GROUP PATH="$scratch/bin:$PATH" TMPDIR="$scratch/tmp" sh "$entry" "${cmd[@]}" >"$scratch/out" 2>"$scratch/err" ||
  fail "the entrypoint refused uid 1003: $(cat "$scratch/err")"
[ -e "$scratch/ran" ] || fail "the command did not run as uid 1003"
if grep -E '^(NSS_WRAPPER_[A-Z]*|LD_PRELOAD)=' "$scratch/out"; then
  fail "the entrypoint gives the job a second passwd entry; testpg's is the only one (melt/docs/design/runtime.md)"
fi
if grep -nE 'nss_wrapper|NSS_WRAPPER|LD_PRELOAD' "$entry" | grep -v '^[0-9]*:#'; then
  fail "the entrypoint preloads nss_wrapper again"
fi

# No root path: the entrypoint starts no Docker daemon.
if grep -nE '(^|[^-])dockerd|FORGE_NESTED_CONTAINERS' "$entry" | grep -v '^[0-9]*:#'; then
  fail "the entrypoint starts a Docker daemon or reads FORGE_NESTED_CONTAINERS again"
fi

echo "docker-entrypoint selftest: OK (uid 0 refused, uid 1003 runs with no passwd entry from the entrypoint)"
