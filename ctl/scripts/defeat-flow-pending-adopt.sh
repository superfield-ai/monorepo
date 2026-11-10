#!/usr/bin/env bash
# Defeat run for `flow-pending-replies-adopt-on-replay`. It edits the driver so a
# reissue of a pending step drops the recorded handle and mints a different
# attempt key, runs the `pending_adopt` test binary, and requires it to FAIL by
# an assertion (a build error is not a bite). The driver is restored by copy.
# Exits 0 only when the defeat bites, 1 otherwise. Follows defeat-flow-reduce.sh.
set -u
cd "$(git rev-parse --show-toplevel)/ctl"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
FILE=../crates/flow/src/driver.rs
BACKUP="$FILE.defeat-bak"
restore() {
  if [ -f "$BACKUP" ]; then
    cp "$BACKUP" "$FILE" && rm -f "$BACKUP"
  fi
}
trap restore EXIT
cp "$FILE" "$BACKUP"

echo "defeat: the driver drops the recorded handle and attempt key on reissue"
if ! python3 - "$FILE" <<'PY'
import sys
path = sys.argv[1]
s = open(path).read()
old = "        let handle = state.handle_of(key);\n"
new = (
    "        let reissued = state.handle_of(key).is_some();\n"
    "        let handle: Option<&str> = None;\n"
    "        let minted = AttemptKey { attempt: key.attempt + 1000, ..key.clone() };\n"
    "        let key = if reissued { &minted } else { key };\n"
)
if old not in s:
    sys.exit("anchor not found: " + old)
open(path, "w").write(s.replace(old, new, 1))
PY
then
  echo "  MISSES (the code to defeat is gone)"
  exit 1
fi

out=$(nice cargo test --offline -p forge-flow --test pending_adopt 2>&1)
if echo "$out" | grep -q 'could not compile\|^error\['; then
  echo "  MISSES (the defeat did not build)"
  exit 1
elif echo "$out" | grep -q 'test result: FAILED'; then
  echo "  BITES  pending_adopt"
  exit 0
fi
echo "  MISSES pending_adopt still passes"
exit 1
