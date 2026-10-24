#!/usr/bin/env bash
# tests/blocking-stdio-selftest.sh — the CI gate's stdout stays blocking (feature ci-gate-stdout-eagain-kills-full-runs).
#
# Root cause: prettier runs under bun in the CI image. Bun sets O_NONBLOCK on the stdout and stderr pipe the whole gate shares, so a
# later awk or python write fails with EAGAIN once the pipe is full. scripts/blocking-stdio.sh clears the flag.
#
# Cases:
#   repro    — a non-blocking pipe, a reader that waits one second, and a 64 MB writer: the writer fails with EAGAIN;
#   fixed    — the same with restore_blocking_stdio first: every byte arrives;
#   prettier — a bun prettier (a stand-in on PATH) leaves the shared pipe non-blocking (the cause), and the gate's `prettier`
#              function from scripts/pinned-prettier.sh does not;
#   wiring   — scripts/ci-gates.sh restores at every step and every check, and a copy without those calls fails.
#
# Needs bun and python3 on PATH. Reads files only otherwise.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

fail() {
  echo "blocking-stdio-selftest: FAIL: $*" >&2
  exit 1
}

# shellcheck source=../scripts/blocking-stdio.sh
source scripts/blocking-stdio.sh
size=$((64 * 1024 * 1024))

# Run the body in $1 as the writer of a pipe whose reader waits one second, then counts. Prints "<writer status> <bytes>".
through_slow_pipe() {
  local body=$1 out status
  out=$({ (eval "$body" 2>/dev/null) | { sleep 1; wc -c; }; } 2>/dev/null; true)
  status=$(
    (eval "$body" 2>/dev/null) | { sleep 1; cat >/dev/null; }
    echo "${PIPESTATUS[0]}"
  )
  printf '%s %s\n' "$status" "$(echo "$out" | tr -d ' \n')"
}

set_nonblocking='python3 -c "import os; os.set_blocking(1, False)"'

# repro
got=$(through_slow_pipe "$set_nonblocking; head -c $size /dev/zero")
[ "${got%% *}" != 0 ] || fail "repro: a 64 MB write to a non-blocking pipe with a slow reader should fail, got: $got"

# fixed
got=$(through_slow_pipe "$set_nonblocking; source scripts/blocking-stdio.sh; restore_blocking_stdio; head -c $size /dev/zero")
[ "$got" = "0 $size" ] || fail "fixed: expected status 0 and $size bytes, got: $got"

# prettier
# The CI image runs prettier under bun (/usr/local/bin/prettier is `exec bun .../prettier/bin/prettier.cjs`), and bun
# writes to stdout through a non-blocking descriptor. A stand-in on PATH does what that prettier does to the descriptor
# (bun writing to process.stdout), so the case needs bun, not the image's prettier build, and ignores a node prettier.
command -v bun >/dev/null || fail "bun is not on PATH"
mkdir "$TMP/bin"
cat >"$TMP/bin/prettier" <<'STUB'
#!/bin/sh
exec bun -e 'process.stdout.write("All matched files use Prettier code style!\n")'
STUB
chmod +x "$TMP/bin/prettier"
flag() { python3 -c 'import os; print(int(os.get_blocking(1)))'; }
raw=$( (PATH="$TMP/bin:$PATH"; command prettier; flag) | tail -n 1)
wrapped=$( (PATH="$TMP/bin:$PATH"; source scripts/pinned-prettier.sh; prettier; flag) | tail -n 1)
[ "$raw" = 0 ] || fail "prettier: expected a bun prettier to leave the pipe non-blocking (the cause), got blocking=$raw"
[ "$wrapped" = 1 ] || fail "prettier: the gate's prettier function left the pipe non-blocking"

# wiring
wired() {
  grep -q '^source .*blocking-stdio.sh' "$1" &&
    awk '/^step\(\) \{/,/^\}/' "$1" | grep -q restore_blocking_stdio &&
    awk '/^check\(\) \{/,/^\}/' "$1" | grep -q restore_blocking_stdio
}
wired scripts/ci-gates.sh || fail "wiring: scripts/ci-gates.sh does not restore blocking stdio in step and check"
sed '/restore_blocking_stdio/d' scripts/ci-gates.sh >"$TMP/defeat.sh"
if wired "$TMP/defeat.sh"; then fail "wiring: the defeat copy still passed"; fi

echo "blocking-stdio-selftest: OK"
