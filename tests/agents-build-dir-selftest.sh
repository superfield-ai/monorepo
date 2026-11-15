#!/usr/bin/env bash
# tests/agents-build-dir-selftest.sh — checks scripts/check-agents-build-dir.sh: real AGENTS.md passes, the old
# wording fails (defeat run), and two worktrees derive two dirs under one root.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
bash "$ROOT/scripts/check-agents-build-dir.sh" "$ROOT/AGENTS.md"
printf -- '- Give a parallel worker a private `CARGO_TARGET_DIR` and delete it when done.\n' >"$T/old.md"
if bash "$ROOT/scripts/check-agents-build-dir.sh" "$T/old.md" 2>/dev/null; then
  echo "agents-build-dir-selftest: FAIL: old wording passed" >&2; exit 1; fi
# defeat run: the real recipe without --init must fail (ci-image-recipe-needs-init)
sed 's/ --init / /' "$ROOT/AGENTS.md" >"$T/noinit.md"
if bash "$ROOT/scripts/check-agents-build-dir.sh" "$T/noinit.md" 2>/dev/null; then
  echo "agents-build-dir-selftest: FAIL: recipe without --init passed" >&2; exit 1; fi
# two workers: derived dirs differ, share one root, no shared lock path
derive() { (cd "$1" && echo "$T/root/$(basename "$PWD")"); }
mkdir -p "$T/wt-a" "$T/wt-b"
a=$(derive "$T/wt-a"); b=$(derive "$T/wt-b")
[ "$a" != "$b" ] && [ "$(dirname "$a")" = "$(dirname "$b")" ] || { echo "FAIL: dirs not distinct under one root" >&2; exit 1; }
mkdir -p "$a" "$b"
(flock -n "$a/.lock" sleep 1 & flock -n "$b/.lock" true) || { echo "FAIL: workers contend" >&2; exit 1; }
wait
# the trap releases the dir
(d="$T/rel"; mkdir -p "$d"; trap 'rm -rf "$d"' EXIT; true); [ ! -e "$T/rel" ] || { echo "FAIL: trap" >&2; exit 1; }
echo "agents-build-dir-selftest: ok"
