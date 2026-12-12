#!/usr/bin/env bash
# tests/gate-proof-selftest.sh — result reuse on an identical tree (gate-steps-reuse-proofs-for-identical-trees,
# docs/engineering-strategy.md section 4, "Result reuse on an identical tree is on").
#
# The real scripts/ci-image-hand-run.sh and scripts/gate-proofs.py run in a temp repository with a fake `docker`, and
# the command they run is a small gate script built on the step functions of the real scripts/ci-gates.sh. The rules:
#   reuse    — a second run of an unchanged tree reuses every proven step: it prints `reused: <step> from <log>`,
#              ends the step with the verdict reused, carries the step's checks and a test step's counts, and lists
#              reused steps apart in the timings;
#   tree     — a one-byte change to a tracked file, then to an untracked file, reruns every step;
#   image    — a different image id reruns every step;
#   full     — CI_FULL=1 reruns every step;
#   fail     — a failed step leaves no proof, and a test step that executed no test leaves none;
#   store    — the store is mounted read-only, and the container cannot write it;
#   ids      — a proof of another tree, no mounted store, or a missing tree id reuses nothing;
#   defeat   — a copy of scripts/ci-gates.sh without the tree id check reuses a proof of another tree, and the ids
#              case then fails.
# Wired into scripts/ci-gates.sh fast. Needs git and python3; no network, no Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/gate-proof-selftest.XXXXXX")"
trap 'chmod -R u+w "$T" 2>/dev/null; rm -rf "$T"' EXIT
fail() {
  echo "gate-proof-selftest: FAIL: $*" >&2
  exit 1
}

# The step functions of a ci-gates.sh, the way tests/ci-gates-order-selftest.sh takes them.
steps_of() { sed -n '/^script_start=/,/^trap finish EXIT/p' "$1" | sed '$d' >"$2"; }
steps_of "$ROOT/scripts/ci-gates.sh" "$T/steps.sh"
[ -s "$T/steps.sh" ] || fail "could not extract the step functions"

# A gate script with a check step, a test step, a test step that runs no test, and a step that fails on request.
cat >"$T/gates.sh" <<'GATES'
set -euo pipefail
mode=fast
restore_blocking_stdio() { :; }
. "$GATE_STEPS"
trap finish EXIT
checks=0
check() { "$@"; checks=$((checks + 1)); }
if step "alpha" check; then
  echo "ran: alpha"
  check true
  check true
fi
if step "unit tests" test "$mode one"; then
  echo "ran: unit tests"
  echo "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out"
fi
if step "empty tests" test "$mode"; then
  echo "ran: empty tests"
  echo "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
fi
if step "beta" check; then
  echo "ran: beta"
  [ "${FAIL_BETA:-0}" = 0 ]
fi
echo "checks=$checks"
if [ -n "${GATE_REUSED_COUNTS:-}" ]; then sed 's/^/reused counts: /' "$GATE_REUSED_COUNTS"; fi
GATES

# The fake docker: `image inspect` prints FAKE_IMAGE_ID; `run` records its mounts, makes the proof store read-only for
# the run as the :ro mount would, and runs the command here with the GATE_* and CI_FULL variables it was given.
mkdir -p "$T/bin" "$T/home"
cat >"$T/bin/docker" <<'DOCKER'
#!/usr/bin/env bash
set -euo pipefail
if [ "$1" = image ] && [ "$2" = inspect ]; then echo "sha256:$FAKE_IMAGE_ID"; exit 0; fi
[ "$1" = run ] || exit 2
shift
envs=() ro=() wd=$PWD
: >"$FAKE_MOUNTS"
while [ $# -gt 0 ]; do
  case "$1" in
    --rm | --init) shift ;;
    --pull | --network | --user) shift 2 ;;
    -w) wd=$2; shift 2 ;;
    -e) case "$2" in GATE_*=* | CI_FULL=*) envs+=("$2") ;; esac; shift 2 ;;
    -v)
      echo "$2" >>"$FAKE_MOUNTS"
      case "$2" in "$HOME"/tmp/monorepo-gate-proofs/*:ro) ro+=("${2%%:*}") ;; esac
      shift 2
      ;;
    *) break ;;
  esac
done
shift # the image
for r in "${ro[@]}"; do chmod a-w "$r"; done
rc=0
(cd "$wd" && env "${envs[@]}" "$@") || rc=$?
for r in "${ro[@]}"; do chmod u+w "$r"; done
exit "$rc"
DOCKER
chmod +x "$T/bin/docker"

W="$T/wt"
mkdir -p "$W/scripts"
git -C "$W" init -q
echo one >"$W/tracked.txt"
git -C "$W" add tracked.txt
git -C "$W" -c user.name=t -c user.email=t@t commit -q -m base

# hand <hand-run script> [VAR=value...]: one hand run of the gate script; output in $T/out, errors in $T/err.
hand() {
  local script=$1
  shift
  cp "$ROOT/scripts/gate-proofs.py" "$W/scripts/gate-proofs.py"
  (cd "$W" && env HOME="$T/home" PATH="$T/bin:$PATH" MONOREPO_HAND_RUN_FLOOR_GB=0 FAKE_IMAGE_ID=aaaa1111 \
    FAKE_MOUNTS="$T/mounts" GATE_STEPS="$T/steps.sh" "$@" bash "$script" bash "$T/gates.sh" >"$T/out" 2>"$T/err")
}
HR="$ROOT/scripts/ci-image-hand-run.sh"
store_root="$T/home/tmp/monorepo-gate-proofs"
ran() { grep -q "^ran: $1\$" "$T/out"; }
reused() { grep -q "^reused: $1 from " "$T/out"; }
none_reused() {
  if grep -q '^reused: ' "$T/out"; then fail "$1: a step was reused: $(grep '^reused: ' "$T/out")"; fi
  for s in alpha "unit tests" "empty tests" beta; do ran "$s" || fail "$1: $s did not run"; done
}

# The scripts/gate-proofs.py file is untracked in the temp repository, so it is part of every tree id: that is fine,
# it never changes between runs.
hand "$HR" || fail "first run failed: $(cat "$T/err")"
none_reused "first run"
stores=("$store_root"/*)
[ "${#stores[@]}" = 1 ] || fail "wanted one store dir, found: ${stores[*]}"
store=${stores[0]}
case "$(basename "$store")" in [0-9a-f]*-aaaa1111) ;; *) fail "store dir $(basename "$store") is not <tree>-<image>" ;; esac
grep -q ":$store:ro\$" "$T/mounts" || fail "the store was not mounted read-only: $(cat "$T/mounts")"
proofs=$(find "$store" -name '*.proof' | wc -l)
[ "$proofs" = 3 ] || fail "wanted 3 proofs (alpha, unit tests, beta), found $proofs: $(ls "$store")"
grep -lq '^step=empty tests$' "$store"/*.proof && fail "a test step that executed no test wrote a proof"
tp=$(grep -l '^step=unit tests$' "$store"/*.proof)
for f in "kind=test" "mode=fast" "key=fast one" "collected=4" "executed=3"; do
  grep -qx "$f" "$tp" || fail "the test proof lacks $f: $(cat "$tp")"
done
ap=$(grep -l '^step=alpha$' "$store"/*.proof)
grep -qx 'checks=2' "$ap" || fail "the alpha proof lacks its 2 checks: $(cat "$ap")"
grep -q '^mode=' "$ap" && fail "a step that does not depend on the mode names one: $(cat "$ap")"
src=$(sed -n 's/^source_log=//p' "$ap")
[ -f "$src" ] || fail "the proof's source log $src does not exist"
grep -q '^source_time=20' "$ap" || fail "the proof has no source time"
echo "ok: proofs written"

hand "$HR" || fail "second run failed: $(cat "$T/err")"
for s in alpha "unit tests" beta; do reused "$s" || fail "reuse: $s was not reused: $(cat "$T/out")"; done
for s in alpha "unit tests" beta; do ran "$s" && fail "reuse: $s ran again"; done
ran "empty tests" || fail "reuse: the step with no proof did not run"
grep -Eq '^::forge-gate:: end [0-9]+ 0 reused alpha$' "$T/out" || fail "reuse: no reused end marker"
grep -q 'skipped' <(grep '^::forge-gate:: end' "$T/out") && fail "reuse: a step ended skipped"
grep -qx 'checks=2' "$T/out" || fail "reuse: the reused checks were not counted"
grep -q "^reused counts: 4	3	unit tests	$src\$" "$T/out" || fail "reuse: the test counts were not carried: $(cat "$T/out")"
grep -q '^reused from a proof of this tree and image (not run):$' "$T/out" || fail "reuse: no reused timings table"
echo "ok: reuse"

echo two >>"$W/tracked.txt"
hand "$HR" || fail "tracked change run failed"
none_reused "tracked change"
git -C "$W" checkout -q tracked.txt
echo x >"$W/new.txt"
hand "$HR" || fail "untracked change run failed"
none_reused "untracked change"
echo y >"$W/new.txt"
hand "$HR" || fail "untracked one-byte change run failed"
none_reused "untracked one-byte change"
rm "$W/new.txt"
hand "$HR" || fail "restored tree run failed"
reused alpha || fail "tree: the restored tree did not reuse its proofs"
echo "ok: tree"

hand "$HR" FAKE_IMAGE_ID=bbbb2222 || fail "other image run failed"
none_reused "other image"
echo "ok: image"

hand "$HR" CI_FULL=1 || fail "CI_FULL run failed"
none_reused "CI_FULL=1"
if grep -q 'monorepo-gate-proofs' "$T/mounts"; then fail "CI_FULL=1 mounted the store"; fi
echo "ok: full"

echo z >"$W/fresh.txt"
before=("$store_root"/*)
if hand "$HR" FAIL_BETA=1; then fail "a failing step did not fail the run"; fi
fresh=""
for s in "$store_root"/*; do
  case " ${before[*]} " in *" $s "*) ;; *) fresh=$s ;; esac
done
[ -n "$fresh" ] && [ -d "$fresh" ] || fail "fail: the failed run made no store dir"
grep -lq '^step=alpha$' "$fresh"/*.proof || fail "fail: the passing step of a failed run wrote no proof"
if grep -lq '^step=beta$' "$fresh"/*.proof; then fail "fail: a failed step wrote a proof"; fi
rm "$W/fresh.txt"
echo "ok: fail"

# The container cannot write the store: the gate script tries while the fake holds it read-only.
cat >"$T/write.sh" <<'WRITE'
if touch "$GATE_PROOF_DIR/x" 2>/dev/null; then echo "wrote the store"; exit 1; fi
WRITE
(cd "$W" && env HOME="$T/home" PATH="$T/bin:$PATH" MONOREPO_HAND_RUN_FLOOR_GB=0 FAKE_IMAGE_ID=aaaa1111 \
  FAKE_MOUNTS="$T/mounts" bash "$HR" bash "$T/write.sh" >"$T/out" 2>"$T/err") || fail "store: the container wrote the store"
echo "ok: store"

# direct <steps> [VAR=value...]: the gate script alone, with the ids and store given.
direct() {
  local steps=$1
  shift
  (cd "$W" && env -u GATE_PROOF_DIR -u GATE_TREE_ID -u GATE_IMAGE_ID GATE_STEPS="$steps" "$@" bash "$T/gates.sh" >"$T/out" 2>"$T/err")
}
tree=$(sed -n 's/^tree=//p' "$ap")
ids_case() { # ids_case <steps>: fails when a proof is reused where it must not be
  local steps=$1
  direct "$steps" GATE_PROOF_DIR="$store" GATE_TREE_ID="$tree" GATE_IMAGE_ID=aaaa1111 || return 1
  reused alpha || { echo "the matching ids reused nothing" >&2; return 1; }
  direct "$steps" GATE_PROOF_DIR="$store" GATE_TREE_ID=0123456789abcdef0123456789abcdef01234567 \
    GATE_IMAGE_ID=aaaa1111 || return 1
  if grep -q '^reused: ' "$T/out"; then echo "a proof of another tree was reused" >&2; return 1; fi
  direct "$steps" GATE_PROOF_DIR="$store" GATE_TREE_ID="$tree" GATE_IMAGE_ID=cccc3333 || return 1
  if grep -q '^reused: ' "$T/out"; then echo "a proof of another image was reused" >&2; return 1; fi
  direct "$steps" GATE_TREE_ID="$tree" GATE_IMAGE_ID=aaaa1111 || return 1
  if grep -q '^reused: ' "$T/out"; then echo "a step was reused with no store mounted" >&2; return 1; fi
  direct "$steps" GATE_PROOF_DIR="$store" GATE_IMAGE_ID=aaaa1111 || return 1
  if grep -q '^reused: ' "$T/out"; then echo "a step was reused with no tree id" >&2; return 1; fi
  direct "$steps" GATE_PROOF_DIR="$store" GATE_TREE_ID="$tree" || return 1
  if grep -q '^reused: ' "$T/out"; then echo "a step was reused with no image id" >&2; return 1; fi
}
ids_case "$T/steps.sh" || fail "ids"
echo "ok: ids"

# Defeat run: without the tree id check a proof of another tree is reused, and the ids case must fail.
grep -v '\[ "$(proof_field tree "$f")" = "$GATE_TREE_ID" \] || return 1' "$ROOT/scripts/ci-gates.sh" >"$T/defeat-gates.sh"
if cmp -s "$T/defeat-gates.sh" "$ROOT/scripts/ci-gates.sh"; then fail "defeat: the edit changed nothing"; fi
steps_of "$T/defeat-gates.sh" "$T/defeat-steps.sh"
if ids_case "$T/defeat-steps.sh" 2>/dev/null; then fail "defeat: the ids case passed without the tree id check"; fi
echo "ok: defeat"
echo "gate-proof-selftest: OK"
