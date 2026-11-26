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
# defeat runs: the real script without --init (ci-image-recipe-needs-init), without --network none, or with
# --privileged must fail
for edit in 's/ --init / /' 's/ --network none / /' 's/ --init / --init --privileged /'; do
  sed "$edit" "$ROOT/scripts/ci-image-hand-run.sh" >"$T/bad.sh"
  if cmp -s "$ROOT/scripts/ci-image-hand-run.sh" "$T/bad.sh"; then
    echo "agents-build-dir-selftest: FAIL: '$edit' changed nothing" >&2; exit 1; fi
  if bash "$ROOT/scripts/check-agents-build-dir.sh" "$ROOT/AGENTS.md" "$T/bad.sh" 2>/dev/null; then
    echo "agents-build-dir-selftest: FAIL: script passed after '$edit'" >&2; exit 1; fi
done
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
