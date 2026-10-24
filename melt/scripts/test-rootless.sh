#!/usr/bin/env bash
# Run melt-runtime's rootless tests as an ordinary user from ONE stable directory.
#
# An AppArmor profile names a binary by path, and cargo puts a test binary at target/<profile>/deps/<name>-<hash>,
# which changes with every build. So this script builds the tests, copies each test binary into
# $MELT_TEST_RUNTIME_BIN (default: $HOME/tmp/melt-test-runtime-bin), and runs it from there. The profile grants
# `userns,` to that one directory. See melt/docs/design/runtime.md, "Host requirements".
#
# usage: melt/scripts/test-rootless.sh [test-name ...]     (default: rootless testpg)
set -euo pipefail

cd "$(dirname "$0")/.."
bin="${MELT_TEST_RUNTIME_BIN:-$HOME/tmp/melt-test-runtime-bin}"
bin="$(mkdir -p "$bin" && cd "$bin" && pwd -P)"
export MELT_TEST_RUNTIME_BIN="$bin"
# The runtime root must be on a file system overlayfs accepts as an upper directory (ext4, xfs, tmpfs).
export MELT_TEST_RUNTIME_ROOT="${MELT_TEST_RUNTIME_ROOT:-$HOME/tmp/melt-test-runtime-root}"
mkdir -p "$MELT_TEST_RUNTIME_ROOT"

if [ "$(id -u)" = 0 ]; then
  echo "test-rootless.sh is for an ordinary user; the root-mode tests run in the privileged CI image" >&2
  exit 2
fi

tests=("$@")
[ "${#tests[@]}" -gt 0 ] || tests=(rootless testpg)

args=()
for t in "${tests[@]}"; do args+=(--test "$t"); done
json="$(cargo test -p melt-runtime --no-run --message-format=json "${args[@]}")"

status=0
for t in "${tests[@]}"; do
  exe="$(printf '%s\n' "$json" | python3 -c '
import json, sys
name = sys.argv[1]
for line in sys.stdin:
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") == "compiler-artifact" and m["target"]["name"] == name and m.get("executable") and "test" in m["target"]["kind"]:
        print(m["executable"])
' "$t")"
  [ -n "$exe" ] || { echo "no test binary named $t" >&2; exit 1; }
  cp -f "$exe" "$bin/melt-runtime-$t"
  echo "== $bin/melt-runtime-$t"
  (cd "$PWD" && "$bin/melt-runtime-$t" --test-threads=1) || status=1
done
exit "$status"
