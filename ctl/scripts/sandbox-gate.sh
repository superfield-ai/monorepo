#!/usr/bin/env bash
# The sandboxed end-to-end release gate: run it, and record that it passed on
# one commit (`ctl-sandboxed-run-e2e-gate`).
#
#   scripts/sandbox-gate.sh run    [<commit>]   # default HEAD: build, test, record
#   scripts/sandbox-gate.sh check  [<commit>]   # default HEAD: exit 0 iff recorded
#   scripts/sandbox-gate.sh show                # every receipt on this host
#
# `workctl/tests/e2e_sandbox_run.rs` drives `workctl run` through a real agent
# container on workctl's own egress proxy, with no sandbox bypass flag, and
# merges one unit. It is the only automated test of the path the unattended
# loop actually runs agents with. `docs/technical/sandboxed-run-gate.md` is
# its contract and says which lanes run it.
#
# Why a receipt rather than "just run the tests before tagging": `cargo test`
# *skips* every container test on a host without docker, and a skip is a pass
# as far as an exit code is concerned. A tag cut from such a run would claim
# the gate for a commit nothing ever exercised. So `run` refuses to record
# unless docker was real, the tree was clean, no test skipped, and the suite
# came back `ok`. `scripts/release-tag.sh` refuses to tag a commit with no
# receipt, and prints this command.
#
# Receipts live outside the repository, under
# $FORGE_SANDBOX_GATE_DIR (default ${XDG_STATE_HOME:-$HOME/.local/state}/forge/sandbox-gate),
# one file per commit sha. They are a property of this host having run the
# gate, not of the tree, so they are never committed.
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

IMAGE="${FORGE_SANDBOX_GATE_IMAGE:-forge-sandbox-gate}"
DOCKERFILE="docker/sandbox-gate.Dockerfile"
TEST="e2e_sandbox_run"
receipts="${FORGE_SANDBOX_GATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/forge/sandbox-gate}"

die() { echo "$*" >&2; exit 1; }

# The full sha of a revision, refusing anything git cannot resolve: a receipt
# keyed on an abbreviation would be a receipt for whatever that abbreviation
# grows into.
resolve() {
  git rev-parse --verify "${1}^{commit}" 2>/dev/null || die "not a commit in this repository: $1"
}

mode="${1:-run}"
case "$mode" in run | check | show) shift || true ;; *) mode=run ;; esac

if [ "$mode" = show ]; then
  [ -d "$receipts" ] || { echo "no gate receipts on this host ($receipts)"; exit 0; }
  found=0
  for f in "$receipts"/*; do
    [ -f "$f" ] || continue
    found=1
    printf '%s  %s\n' "$(basename "$f")" "$(sed -n 's/^recorded: //p' "$f" | head -n1)"
  done
  [ "$found" = 1 ] || echo "no gate receipts on this host ($receipts)"
  exit 0
fi

sha="$(resolve "${1:-HEAD}")"
receipt="$receipts/$sha"

if [ "$mode" = check ]; then
  if [ -f "$receipt" ]; then
    echo "gate: PASSED on $sha"
    sed -n 's/^/  /p' "$receipt"
    exit 0
  fi
  echo "gate: NOT RUN on $sha" >&2
  echo "  the sandboxed end-to-end gate has not passed on this commit on this host." >&2
  echo "  run it:  git checkout $sha && scripts/sandbox-gate.sh run" >&2
  echo "  (needs docker and egress to index.crates.io; see docs/technical/sandboxed-run-gate.md)" >&2
  exit 1
fi

# --- run ---

# A build and a test run against a dirty tree are not a run against this
# commit, and the receipt would say they were. `build.rs` makes the same
# judgement with its `-dirty` stamp.
if [ -n "$(git status --porcelain)" ]; then
  die "refusing to record the gate: the working tree is dirty, so this run is not $sha"
fi
head_now="$(git rev-parse HEAD)"
[ "$head_now" = "$sha" ] || die "refusing: HEAD is $head_now, not the $sha this run would record"

docker version >/dev/null 2>&1 || die "docker is not usable; this gate runs the agent in a real container"

echo "==> building $IMAGE from $DOCKERFILE"
if [ -n "${FORGE_SANDBOX_GATE_IMAGE:-}" ]; then
  docker image inspect "$IMAGE" >/dev/null 2>&1 \
    || die "FORGE_SANDBOX_GATE_IMAGE names $IMAGE, which docker cannot inspect"
  echo "    using the pre-built $IMAGE named by FORGE_SANDBOX_GATE_IMAGE"
else
  docker build -f "$DOCKERFILE" -t "$IMAGE" . || die "the gate image did not build"
fi

skips="$(mktemp)"
log="$(mktemp)"
trap 'rm -f "$skips" "$log"' EXIT

# The tests drive the `forgectl` beside the test binary. It belongs to
# another package, so `cargo test -p workctl` does not build it, and a fresh
# target directory would fail every test on a missing binary.
echo "==> building forgectl"
cargo build -p forgectl || die "forgectl did not build"

echo "==> running $TEST"
# Serially: each test starts containers and talks to the real internet, and
# interleaved output would be unreadable. `--nocapture` so a failure shows
# what the container reported rather than only the assertion.
set +e
FORGE_TEST_SKIP_LOG="$skips" FORGE_SANDBOX_GATE_IMAGE="$IMAGE" \
  cargo test -p workctl --test "$TEST" -- --test-threads=1 --nocapture 2>&1 | tee "$log"
status=${PIPESTATUS[0]}
set -e

[ "$status" = 0 ] || die "the gate failed; nothing recorded"
grep -q '^test result: ok\.' "$log" || die "no 'test result: ok.' line in the run; nothing recorded"

if [ -s "$skips" ]; then
  echo "the gate skipped tests, so it did not run the production path:" >&2
  sed -n 's/^/  /p' "$skips" >&2
  die "nothing recorded"
fi

passed="$(grep -c '^test .* \.\.\. ok$' "$log" || true)"
[ "${passed:-0}" -ge 1 ] || die "no test reported ok; nothing recorded"
ignored="$(sed -n 's/^test result: ok\. .*; \([0-9]*\) ignored.*/\1/p' "$log" | head -n1)"
[ "${ignored:-0}" = 0 ] || die "$ignored test(s) were ignored rather than run; nothing recorded"

mkdir -p "$receipts"
{
  echo "commit: $sha"
  echo "recorded: $(date -u +%FT%TZ)"
  echo "host: $(uname -n)"
  echo "image: $IMAGE"
  echo "workctl: $(git -C "$root" describe --tags --always 2>/dev/null || echo unknown)"
  echo "tests passed: $passed"
  grep '^test .* \.\.\. ok$' "$log" | sed 's/^test /  - /; s/ \.\.\. ok$//'
} > "$receipt"
echo
echo "==> gate PASSED and recorded for $sha"
echo "    $receipt"
echo "    a release tag on this commit is now allowed: scripts/release-tag.sh <tag> $sha"
