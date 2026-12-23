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
#   host     — a run outside the image proves its steps too. The next one on the same tree and toolchain reuses them
#              and prints the run that passed. A changed file, tracked or untracked, or another rustc reruns every step;
#   image and host — neither reuses a proof of the other on the same tree;
#   host off — CI_HOST_PROOFS=off, a container and forgectl's CI read and write no proof;
#   no proof — a failed step, a step the script was cut off in, and a run whose tree changed;
#   docs lane — its proofs never stand for the same step of another mode;
#   binaries — `gate-proofs.py write-binaries` writes one proof per test binary that passed with an executed test, and
#              none for a failed, empty, refused, killed or unclear one, for cargo and for cargo-nextest;
#   unseen inputs — a binary listed under `[package.metadata.ci] uncached`, on trunk or in the change, and one with a
#              workspace build script in its closure start on every new tree, and are reused on the identical one;
#   defeat   — no tree id check, no toolchain id in the key, a proof for a failed binary, and a
#              plan with no `uncached` list: each fails its case.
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
# The mark of a container is read from FAKE_DOCKERENV, so the host cases also run inside the CI image.
steps_of() { sed -n '/^script_start=/,/^trap finish EXIT/p' "$1" | sed -e '$d' -e 's#/\.dockerenv#"${FAKE_DOCKERENV:-/.none}"#' >"$2"; }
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
  if [ "${CUT_BETA:-0}" = 1 ]; then exit 0; fi
fi
if [ "${MOVE_TREE:-0}" = 1 ]; then echo "$RANDOM$RANDOM" >moved.txt; fi
echo "checks=$checks"
if [ -n "${GATE_REUSED_COUNTS:-}" ]; then sed 's/^/reused counts: /' "$GATE_REUSED_COUNTS"; fi
gate_done=1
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
    -e) case "$2" in GATE_*=* | CI_FULL=* | CI_HOST_PROOFS=*) envs+=("$2") ;; esac; shift 2 ;;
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
# The hand run registers its build dir with forgectl. The host's toolchain id comes from rustc and cargo.
printf '#!/bin/sh\nexit 0\n' >"$T/bin/forgectl"
printf '#!/bin/sh\necho "$(basename "$0") ${FAKE_RUSTC:-1}"\n' >"$T/bin/rustc"
cp "$T/bin/rustc" "$T/bin/cargo"
chmod +x "$T"/bin/*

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

# host_run <steps> [VAR=value...]: the gate script on the host, outside the image. Output in $T/out, errors in $T/err.
host_run() {
  local steps=$1
  shift
  (cd "$W" && env -u GATE_PROOF_DIR -u GATE_TREE_ID -u GATE_IMAGE_ID -u FORGECTL_CI_REPORT -u FORGE_DOCKER_API_CHILD \
    -u CI_FULL -u CI_HOST_PROOFS HOME="$T/home" PATH="$T/bin:$PATH" GATE_STEPS="$steps" "$@" \
    timeout 60 bash "$T/gates.sh" >"$T/out" 2>"$T/err" </dev/null)
}
fresh_tree() { echo "$1" >"$W/host.txt"; } # a tree no earlier case ran on
proof_count() { find "$store_root" -name '*.proof' | wc -l; }

# host: a host run proves its steps, and the next one on the same tree and toolchain reuses them.
fresh_tree host-1
host_run "$T/steps.sh" || fail "host: first run: $(cat "$T/err")"
none_reused "host, first run"
host_run "$T/steps.sh" || fail "host: second run: $(cat "$T/err")"
for s in alpha "unit tests" beta; do
  reused "$s" || fail "host: $s was not reused: $(cat "$T/out" "$T/err")"
  if ran "$s"; then fail "host: $s ran again"; fi
done
ran "empty tests" || fail "host: the step with no proof did not run"
grep -Eq '^::forge-gate:: end [0-9]+ 0 reused alpha$' "$T/out" || fail "host: no reused end marker"
src=$(sed -n 's/^reused: alpha from \(.*\) (20.*Z)$/\1/p' "$T/out")
[ -f "$src" ] && grep -q '^ran: alpha$' "$src" || fail "host: the printed source run '$src' is not the log of the run that passed"
hosts=("$store_root"/*-host-*)
[ "${#hosts[@]}" = 1 ] || fail "host: wanted one host store, found: ${hosts[*]}"
echo "ok: host"

# changed file: no step of a host run is reused after one changed file, tracked or untracked.
changed_case() { # changed_case <steps>
  host_run "$1" || return 1
  host_run "$1" || return 1
  reused alpha || { echo "the same tree reused nothing" >&2; return 1; }
  echo "$RANDOM$RANDOM" >>"$W/tracked.txt"
  host_run "$1" || return 1
  if grep -q '^reused: ' "$T/out"; then echo "a step was reused after a tracked change" >&2; return 1; fi
  echo "$RANDOM$RANDOM" >"$W/untracked.txt"
  host_run "$1" || return 1
  if grep -q '^reused: ' "$T/out"; then echo "a step was reused after an untracked change" >&2; return 1; fi
  rm "$W/untracked.txt"
  git -C "$W" checkout -q tracked.txt
}
changed_case "$T/steps.sh" || fail "host: changed file"
echo "ok: host changed file"

# toolchain: a changed rustc is another toolchain.
fresh_tree toolchain
host_run "$T/steps.sh" || fail "toolchain: first run"
host_run "$T/steps.sh" FAKE_RUSTC=2 || fail "toolchain: second run"
none_reused "another rustc"
echo "ok: host toolchain"

# image and host: on one tree, a host run reuses no image proof and an image run no host proof.
apart_case() { # apart_case <steps> <hand-run script> <name of a fresh tree>
  fresh_tree "$3-1"
  hand "$2" GATE_STEPS="$1" || return 1
  host_run "$1" || return 1
  if grep -q '^reused: ' "$T/out"; then echo "a host run reused an image proof" >&2; return 1; fi
  fresh_tree "$3-2"
  host_run "$1" || return 1
  hand "$2" GATE_STEPS="$1" || return 1
  if grep -q '^reused: ' "$T/out"; then echo "an image run reused a host proof" >&2; return 1; fi
}
apart_case "$T/steps.sh" "$HR" apart || fail "image and host"
echo "ok: image and host"

# off: no proof is read or written with CI_HOST_PROOFS=off, in a container, or in forgectl's CI. CI_FULL=1 reads none.
fresh_tree off
n=$(proof_count)
for v in CI_HOST_PROOFS=off FORGECTL_CI_REPORT=/x FORGE_DOCKER_API_CHILD=1 FAKE_DOCKERENV=/dev/null; do
  host_run "$T/steps.sh" "$v" || fail "off: $v"
  none_reused "$v"
  [ "$(proof_count)" = "$n" ] || fail "off: a run with $v wrote a proof"
done
host_run "$T/steps.sh" || fail "off: a run with proofs"
[ "$(proof_count)" = $((n + 3)) ] || fail "off: the run with proofs did not write three"
host_run "$T/steps.sh" CI_HOST_PROOFS=off || fail "off: over proofs"
none_reused "CI_HOST_PROOFS=off over proofs"
host_run "$T/steps.sh" CI_FULL=1 || fail "off: CI_FULL=1"
none_reused "CI_FULL=1 on the host"
echo "ok: host off"

# no proof: a failed step, a step that was open when the script was cut off, and a run whose tree changed.
fresh_tree cut
if host_run "$T/steps.sh" FAIL_BETA=1; then fail "no proof: a failing step did not fail the run"; fi
host_run "$T/steps.sh" CUT_BETA=1 || fail "no proof: the cut run failed"
reused alpha || fail "no proof: the passing step of a failed run was not proven"
host_run "$T/steps.sh" || fail "no proof: the third run failed"
ran beta || fail "no proof: a failed or cut step was reused"
fresh_tree moving
n=$(proof_count)
host_run "$T/steps.sh" MOVE_TREE=1 || fail "no proof: the run with a moving tree failed"
[ "$(proof_count)" = "$n" ] || fail "no proof: a run whose tree changed wrote a proof"
hand "$HR" MOVE_TREE=1 || fail "no proof: the image run with a moving tree failed"
[ "$(proof_count)" = "$n" ] || fail "no proof: an image run whose tree changed wrote a proof"
echo "ok: no proof"

# docs lane: it leaves checks out of a step, so its proofs do not stand for the same step of another mode.
fresh_tree docs
host_run "$T/steps.sh" no_cargo=1 || fail "docs lane: first run"
host_run "$T/steps.sh" || fail "docs lane: second run"
if reused alpha; then fail "docs lane: another mode reused a step of the docs lane"; fi
echo "ok: docs lane"

# Defeat runs. Without the tree id in the store's name and in the check, the changed-file case fails. Without the
# toolchain id in both, the image-and-host case fails.
sed -e 's/^  host_store=.*/  host_store=$HOME\/tmp\/monorepo-gate-proofs\/any-$host_id/' \
  -e '/\[ "$(proof_field tree "$f")" = "$GATE_TREE_ID" \] || return 1/d' "$ROOT/scripts/ci-gates.sh" >"$T/defeat-gates.sh"
[ "$(diff "$ROOT/scripts/ci-gates.sh" "$T/defeat-gates.sh" | grep -c '^<')" = 2 ] || fail "tree defeat: the edit did not change two lines"
steps_of "$T/defeat-gates.sh" "$T/defeat-steps.sh"
if changed_case "$T/defeat-steps.sh" 2>"$T/why"; then fail "tree defeat: the case passed without the tree id"; fi
grep -q 'a step was reused after a tracked change' "$T/why" || fail "tree defeat: failed for another reason: $(cat "$T/why")"
git -C "$W" checkout -q tracked.txt
rm -f "$W/untracked.txt"
sed -e 's/^  host_store=.*/  host_store=$HOME\/tmp\/monorepo-gate-proofs\/$host_tree-any/' \
  -e '/\[ "$(proof_field image "$f")" = "$GATE_IMAGE_ID" \] || return 1/d' "$ROOT/scripts/ci-gates.sh" >"$T/defeat-gates.sh"
[ "$(diff "$ROOT/scripts/ci-gates.sh" "$T/defeat-gates.sh" | grep -c '^<')" = 2 ] || fail "toolchain defeat: the edit did not change two lines"
steps_of "$T/defeat-gates.sh" "$T/defeat-steps.sh"
sed 's/monorepo-gate-proofs\/$tree_id-$image_id/monorepo-gate-proofs\/$tree_id-any/' "$HR" >"$T/defeat-hand-run.sh"
if cmp -s "$HR" "$T/defeat-hand-run.sh"; then fail "toolchain defeat: the hand run edit changed nothing"; fi
if apart_case "$T/defeat-steps.sh" "$T/defeat-hand-run.sh" defeat 2>"$T/why"; then fail "toolchain defeat: the case passed without the toolchain id"; fi
grep -q 'a host run reused an image proof' "$T/why" || fail "toolchain defeat: failed for another reason: $(cat "$T/why")"
echo "ok: host defeats"

# Binary proofs. `gate-proofs.py write-binaries` reads the log of one package run and its exit code. A binary gets a
# proof only when the log shows it whole: started once, `test result: ok`, and at least one executed test.
cat >"$T/binaries.py" <<'BINARIES'
import json, os, subprocess, sys, tempfile
SCRIPT, TMP = sys.argv[1:3]
def run_line(name): return f"     Running tests/{name}.rs (/t/debug/deps/{name}-0123456789abcdef)\n"
def result(n=1, failed=0, word=None):
    return (f"\nrunning {n} test{'' if n == 1 else 's'}\ntest result: {word or ('FAILED' if failed else 'ok')}. {n - failed} passed; "
            f"{failed} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n")
def closing(*names):
    return f"error: {len(names)} target{'s' if len(names) > 1 else ''} failed:\n" + "".join(f"    `-p {p} --test {t}`\n" for p, t in names)
def binary(package, name):
    return {"check": f"{package}/{name}", "package": package, "kind": "test", "target": name, "key": [name, f"tests/{name}.rs"],
            "source": f"{package}/tests/{name}.rs", "nextest": f"{package}::{name}", "features": False, "whole": False, "fingerprint": None}
def judge(log, rc, binaries, runner="cargo", before=()):
    """The checks with a proof after one run. `before` names the checks that had one."""
    with tempfile.TemporaryDirectory(dir=TMP) as d:
        plan = {"tree": "t" * 40, "toolchain": "cafe", "sha": "s", "runner": runner, "run": runner, "env": "e", "binaries": binaries}
        open(f"{d}/plan", "w").write(json.dumps(plan))
        open(f"{d}/log", "w").write(log)
        os.makedirs(f"{d}/target/debug/deps")
        for p, exe in (("a", "same-00000000000000aa"), ("b", "same-00000000000000bb")):
            open(f"{d}/target/debug/deps/{exe}.d", "w").write(f"/t/debug/deps/{exe}: {p}/tests/same.rs\n")
        def write(log, rc, binaries):
            open(f"{d}/log", "w").write(log)
            open(f"{d}/plan", "w").write(json.dumps({**plan, "binaries": binaries}))
            subprocess.run([sys.executable, SCRIPT, "write-binaries", "--plan", f"{d}/plan", "--log", f"{d}/log", "--root", f"{d}/root",
                            "--tree", plan["tree"], "--toolchain", "cafe", "--time", "2026", "--target-dir", f"{d}/target", "--rc", str(rc)],
                           check=True, stderr=subprocess.DEVNULL, timeout=60)
        if before:
            write("".join(run_line(n) + result() for n in before), 0, [binary("p", n) for n in before])
        write(log, rc, binaries)
        out = set()
        for base, _, files in os.walk(f"{d}/root"):
            for f in files:
                fields = dict(x.split("=", 1) for x in open(f"{base}/{f}").read().splitlines())
                if f.endswith(".proof"):
                    assert int(fields["executed"]) > 0 and fields["source_log"] == f"{d}/log", fields
                    out.add(fields["check"])
        return out
bad = []
def want(case, got, names):
    if got != set(names):
        bad.append(f"{case}: wanted {sorted(names)}, got {sorted(got)}")
one, two, three = (binary("p", n) for n in ("one", "two", "three"))
three_ok = run_line("one") + result() + run_line("two") + result() + run_line("three") + result()
want("ok", judge(three_ok, 0, [one, two, three]), ["p/one", "p/two", "p/three"])
failed = run_line("one") + result() + run_line("two") + result(2, 1) + run_line("three") + result()
want("failed", judge(failed + closing(("p", "two")), 101, [one, two, three]), ["p/one", "p/three"])
want("failed, no closing list", judge(failed, 101, [one, two, three]), [])
want("ok lines, failed exit", judge(three_ok, 101, [one, two, three]), [])
want("empty", judge(run_line("one") + result(0) + run_line("two") + result(), 0, [one, two]), ["p/two"])
want("all ignored", judge(run_line("one") + "\nrunning 1 test\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n", 0, [one]), [])
want("refused", judge("ci-image-hand-run: refused\n", 4, [one, two]), [])
want("killed", judge(run_line("one") + result() + run_line("two") + "\nrunning 1 test\n", 137, [one, two]), [])
want("killed, exit 101", judge(run_line("one") + result() + run_line("two") + "\nrunning 1 test\n" + closing(("p", "two")), 101, [one, two]), ["p/one"])
want("two headers in a row", judge(run_line("one") + run_line("two") + result() + result() + closing(("p", "three")), 101, [one, two, three]), [])
want("a binary not in the plan", judge(run_line("other") + result() + run_line("one") + result(), 0, [one]), ["p/one"])
want("taken back", judge(run_line("one") + result(1, 1) + closing(("p", "one")), 101, [one], before=["one", "two"]), ["p/two"])
want("cut off takes back", judge(run_line("one"), 137, [one], before=["one", "two"]), ["p/two"])
a, b = binary("a", "same"), binary("b", "same")
def same(x): return f"     Running tests/same.rs (/t/debug/deps/same-00000000000000{x})\n"
want("same name", judge(same("aa") + result() + same("bb") + result(1, 1) + closing(("b", "same")), 101, [a, b]), ["a/same"])
want("same name, no dep-info", judge(same("cc") + result() + same("bb") + result(1, 1) + closing(("b", "same")), 101, [a, b]), [])
def nx(started, *rows, ran=None):
    return (f"    Starting {started} tests across 3 binaries\n" + "".join(f"        {w} [   0.004s] (1/9) {t}\n" for w, t in rows)
            + f"     Summary [   0.1s] {started if ran is None else ran} tests run: 1 passed, 0 skipped\n")
want("nextest ok", judge(nx(2, ("PASS", "p::one x"), ("PASS", "p::two x")), 0, [one, two, three], "nextest"), ["p/one", "p/two"])
want("nextest failed", judge(nx(2, ("PASS", "p::one x"), ("FAIL", "p::two x")), 100, [one, two], "nextest"), ["p/one"])
want("nextest killed", judge(nx(2, ("PASS", "p::one x"), ran=1), 137, [one, two], "nextest"), [])
want("nextest lost test", judge(nx(2, ("PASS", "p::one x")), 0, [one, two], "nextest"), [])
want("nextest flaky", judge(nx(2, ("PASS", "p::one x"), ("TRY 1 FAIL", "p::two x"), ("TRY 2 PASS", "p::two x")), 0, [one, two], "nextest"), ["p/one"])
want("nextest leaky", judge(nx(2, ("PASS", "p::one x"), ("LEAK", "p::two x")), 0, [one, two], "nextest"), ["p/one"])
if bad:
    sys.exit("\n".join(bad))
BINARIES
python3 "$T/binaries.py" "$ROOT/scripts/gate-proofs.py" "$T" || fail "binaries"
echo "ok: binaries"

# Defeat run: a writer that takes a failed binary for a pass. The failed case must fail.
sed -e 's/^        if len(found) == 1 and found\[0\]\["ok"\] and check not in failed:$/        if True:/' \
  -e 's/^            if found\[0\]\["executed"\] > 0:$/            if found[0]["runs"] != [0]:/' "$ROOT/scripts/gate-proofs.py" >"$T/defeat-proofs.py"
[ "$(diff "$ROOT/scripts/gate-proofs.py" "$T/defeat-proofs.py" | grep -c '^<')" = 2 ] || fail "binaries defeat: the edit did not change two lines"
sed -i 's/^                passed\[check\] = found\[0\]\["executed"\]$/                passed[check] = 1/' "$T/defeat-proofs.py"
if python3 "$T/binaries.py" "$T/defeat-proofs.py" "$T" 2>"$T/why"; then fail "binaries defeat: the case passed"; fi
grep -q "^failed: wanted \['p/one', 'p/three'\], got \['p/one', 'p/three', 'p/two'\]" "$T/why" || fail "binaries defeat: failed for another reason: $(cat "$T/why")"
echo "ok: binaries defeat"
# Unseen inputs. A binary that `[package.metadata.ci] uncached` lists, and one with a workspace build script in its
# closure, start on every new tree. The real `fingerprints`, `plan` and `write-binaries` run in a fixture workspace. Each
# job reads the Cargo.toml files of the work tree, as `cargo metadata` does, and every started binary passes.
cat >"$T/unseen.py" <<'UNSEEN'
import json, os, re, shutil, subprocess, sys, tomllib
SCRIPT, SELECTOR, TMP = sys.argv[1:4]
F, ROOT = f"{TMP}/unseen", f"{TMP}/unseen-proofs"
NOTE = "starts on every new tree: a/{0} (tests/{0}.rs): a lists {0} under [package.metadata.ci] uncached"
FILES = {
    ".forgectl.yaml": "ci:\n  profiles:\n    - name: docs\n      when_only: ['docs/**']\n",
    "Cargo.lock": "lock\n", "docs/a.md": "doc\n",
    "a/tests/listed.rs": "// listed\n", "a/tests/free.rs": "// free\n",
    # `user` depends on `env`, and `env` has a build script that reads a variable. The one of `prog` runs a program.
    "env/tests/e.rs": "// e\n", "user/tests/u.rs": "// u\n", "prog/tests/p.rs": "// p\n",
    "env/build.rs": 'fn main() { println!("cargo:rustc-env=V={}", std::env::var("V").unwrap_or_default()); }\n',
    "prog/custom.rs": 'fn main() { std::process::Command::new("git").arg("status").status().unwrap(); }\n',
}
DEPS, SCRIPTS = {"user": ["env"]}, {"env": "build.rs", "prog": "custom.rs"}
def git(*args): subprocess.run(["git", "-C", F, *args], check=True, stdout=subprocess.DEVNULL, timeout=60)
def put(path, text):
    os.makedirs(os.path.dirname(f"{F}/{path}"), exist_ok=True)
    open(f"{F}/{path}", "w").write(text)
def commit():
    git("add", "-A")
    git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "c")
def manifest(name, uncached=None):
    put(f"{name}/Cargo.toml", f'[package]\nname = "{name}"\n' + (f"[package.metadata.ci]\nuncached = {uncached}\n" if uncached else ""))
def world(uncached=None):
    shutil.rmtree(F, ignore_errors=True)
    shutil.rmtree(ROOT, ignore_errors=True)
    for path, text in FILES.items():
        put(path, text)
    put("ci/affected-packages.py", open(SELECTOR).read())
    for name in ("env", "user", "prog"):
        manifest(name)
    manifest("a", uncached)
    git("init", "-q", "-b", "main")
    commit()
    git("checkout", "-q", "-b", "work")
def docs():
    """A new tree on which no input of any binary changed."""
    with open(f"{F}/docs/a.md", "a") as f:
        f.write("more\n")
    commit()
def job(*packages, fail=()):
    """The binaries one package run starts, and what the plan said."""
    meta = {"workspace_root": F, "workspace_members": ["a", "env", "user", "prog"], "packages": []}
    for name in meta["workspace_members"]:
        with open(f"{F}/{name}/Cargo.toml", "rb") as f:
            own = tomllib.load(f)["package"]
        targets = [{"name": t[:-3], "kind": ["test"], "test": True, "doctest": False, "src_path": f"{F}/{name}/tests/{t}"}
                   for t in sorted(os.listdir(f"{F}/{name}/tests"))]
        if name in SCRIPTS:
            targets.append({"name": "build-script-build", "kind": ["custom-build"], "test": False, "doctest": False,
                            "src_path": f"{F}/{name}/{SCRIPTS[name]}"})
        meta["packages"].append({"name": name, "id": name, "manifest_path": f"{F}/{name}/Cargo.toml", "targets": targets,
                                 "dependencies": [{"name": d} for d in DEPS.get(name, [])], "metadata": own.get("metadata")})
    out = f"{TMP}/unseen-plan"
    shutil.rmtree(out, ignore_errors=True)
    os.makedirs(out)
    json.dump(meta, open(f"{out}/meta", "w"))
    tree = subprocess.run(["git", "-C", F, "rev-parse", "HEAD^{tree}"], check=True, capture_output=True, text=True, timeout=60).stdout.strip()
    def run(*args):
        return subprocess.run([sys.executable, SCRIPT, *args], cwd=F, env={**os.environ, "HOME": TMP}, check=True,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=60).stdout
    open(f"{out}/fp", "w").write(run("fingerprints", "--meta", f"{out}/meta", "--trunk", "main", "--toolchain", "cafe",
                                     "--runner", "cargo", "--skip=", *packages))
    said = run("plan", "--meta", f"{out}/meta", "--fingerprints", f"{out}/fp", "--root", ROOT, "--tree", tree, "--toolchain", "cafe",
               "--sha", "s", "--runner", "cargo", "--skip=", "--reuse", "tree,closure", "--out", out, *packages)
    if not os.path.exists(f"{out}/cargo.json"):
        return [], said
    started = json.load(open(f"{out}/cargo.json"))["binaries"]
    log = "".join(f"     Running tests/{b['target']}.rs (/t/debug/deps/{b['target']}-0123456789abcdef)\n\nrunning 1 test\ntest result: "
                  + ("FAILED. 0 passed; 1" if b["target"] in fail else "ok. 1 passed; 0") + " failed; 0 ignored; 0 measured; 0 filtered out\n"
                  for b in started)
    bad = [b for b in started if b["target"] in fail]
    log += f"error: {len(bad)} target{'s' if len(bad) > 1 else ''} failed:\n" + "".join(
        f"    `-p {b['package']} --test {b['target']}`\n" for b in bad) if bad else ""
    open(f"{out}/log", "w").write(log)
    run("write-binaries", "--plan", f"{out}/cargo.json", "--log", f"{out}/log", "--root", ROOT, "--tree", tree, "--toolchain", "cafe",
        "--time", "2026", "--target-dir", out, "--rc", "101" if bad else "0")
    return sorted(b["target"] for b in started), said
bad = []
def want(case, got, names, note=None):
    started, said = got
    if started != names or (note and note not in said.splitlines()):
        bad.append(f"{case}: wanted {names}{f' and the line {note!r}' if note else ''}, got {started} and {said!r}")
listed = NOTE.format("listed")
# The control: with no list, a new tree with the same inputs starts nothing.
world()
want("no list, first run", job("a"), ["free", "listed"])
docs()
want("no list, new tree", job("a"), [])
# The list is on trunk and in the change.
world('["listed"]')
want("listed, first run", job("a"), ["free", "listed"])
want("listed, the identical tree", job("a"), [])
docs()
want("listed, new tree", job("a"), ["listed"], listed)
want("listed, the identical tree again", job("a"), [])
# The change takes the name off the list. Trunk still has it.
world('["listed"]')
manifest("a")
commit()
want("removed by the change, first run", job("a"), ["free", "listed"])
docs()
want("removed by the change, new tree", job("a"), ["listed"], listed)
# The change adds a name. Trunk has another one.
world('["listed"]')
manifest("a", '["free"]')
commit()
job("a")
docs()
want("added by the change, new tree", job("a"), ["free", "listed"], NOTE.format("free"))
# A list that is no list of names cannot be read, so everything starts.
world()
manifest("a", '"listed"')
commit()
job("a")
docs()
want("a malformed list, new tree", job("a"), ["free", "listed"])
# A listed binary that fails takes back the pass it had on these inputs from before it was listed.
world()
job("a")
git("checkout", "-q", "main")
manifest("a", '["listed"]')
commit()
git("checkout", "-q", "work")
docs()
want("listed by trunk later", job("a", fail=["listed"]), ["listed"], listed)
git("branch", "-f", "main", "main~1")
docs()
want("off trunk's list after a failure", job("a"), ["listed"])
# Build scripts. `a` has none in its closure, so it is reused beside them.
world()
want("build scripts, first run", job("a", "env", "user", "prog"), ["e", "free", "listed", "p", "u"])
want("build scripts, the identical tree", job("a", "env", "user", "prog"), [])
docs()
want("build scripts, new tree", job("a", "env", "user", "prog"), ["e", "p", "u"])
if bad:
    sys.exit("\n".join(bad))
UNSEEN
mkdir -p "$T/tmp"
python3 "$T/unseen.py" "$ROOT/scripts/gate-proofs.py" "$ROOT/ci/affected-packages.py" "$T" || fail "unseen inputs"
echo "ok: unseen inputs"

# Defeat run: a plan that leaves the list out. The case with the listed binary must fail.
sed 's/^            b\["uncached"\] = .*/            b["uncached"] = False/' "$ROOT/scripts/gate-proofs.py" >"$T/defeat-proofs.py"
if cmp -s "$T/defeat-proofs.py" "$ROOT/scripts/gate-proofs.py"; then fail "unseen defeat: the edit changed nothing"; fi
if python3 "$T/unseen.py" "$T/defeat-proofs.py" "$ROOT/ci/affected-packages.py" "$T" 2>"$T/why"; then fail "unseen defeat: the case passed"; fi
grep -q "^listed, new tree: wanted \['listed'\]" "$T/why" || fail "unseen defeat: failed for another reason: $(cat "$T/why")"
echo "ok: unseen inputs defeat"
echo "gate-proof-selftest: OK"
