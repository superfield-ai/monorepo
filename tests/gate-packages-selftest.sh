#!/usr/bin/env bash
# tests/gate-packages-selftest.sh — the gate helper scripts/gate-packages.sh (gate-batches-and-helper-in-repo,
# docs/engineering-strategy.md section 4, "Running gate jobs fast and right").
#
# The real script runs in a temp repository with a fake scripts/ci-image-hand-run.sh, a fake ci/not-run-in-ci.sh and
# a fake `cargo metadata`. The rules:
#   order    — the fast gate runs first, then one `cargo test --no-fail-fast` over every non-ctl package, then one
#              over the ctl packages, each with `-- --exact` and the skip args;
#   pass     — the evidence line says pass and names the sha and tree that ran, in the caller's file;
#   fast     — a failed fast gate stops the job before any package test, and the evidence says fail;
#   failure  — a failed package run still runs the ctl run, and the evidence says fail;
#   dirty    — a tree with uncommitted or untracked files is refused before anything runs;
#   moved    — a HEAD that moves during the job makes it void, and no pass line is written;
#   defeat   — a copy of the script without the end-of-job HEAD check writes pass for the moved case, and the moved
#              case then fails;
#   no jq    — every case runs with a `jq` that is not found, as in the CI image, which has no jq;
#   tool     — a python3 that is not found, or a failed `cargo metadata`, refuses the job (exit 2) before anything
#              runs and writes no evidence;
#   tool defeat — a copy without the parse and empty-name checks runs the fast gate in the tool case, and the case
#              then fails.
# Wired into scripts/ci-gates.sh fast. Needs git and python3; no network, no Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/gate-packages-selftest.XXXXXX")"
trap 'rm -rf "$T"' EXIT
fail() {
  echo "gate-packages-selftest: FAIL: $*" >&2
  exit 1
}

W="$T/wt"
mkdir -p "$W/scripts" "$W/ci" "$T/bin"
git -C "$W" init -q -b main
git -C "$W" config user.name t
git -C "$W" config user.email t@t
cat >"$W/scripts/ci-image-hand-run.sh" <<'HAND'
#!/usr/bin/env bash
# Fake hand run: log the command; fail fast on FAST_RC; fail a cargo run that names a package in FAIL_PKGS;
# run DURING (a shell command) once, inside the first package run.
echo "$*" >>"$FAKE_LOG"
if [ "$1 $2 $3" = "bash scripts/ci-gates.sh fast" ]; then exit "${FAST_RC:-0}"; fi
if [ -n "${DURING:-}" ] && [ ! -e "$FAKE_LOG.during" ]; then : >"$FAKE_LOG.during"; eval "$DURING"; fi
for a in "$@"; do for f in ${FAIL_PKGS:-}; do [ "$a" = "$f" ] && exit 101; done; done
exit 0
HAND
cat >"$W/ci/not-run-in-ci.sh" <<'NR'
#!/bin/sh
[ -n "${FORGE_DOCKER_API_CHILD:-}" ] && [ "$1" = --skip-args ] && printf -- '--skip\nsome::row\n'
exit 0
NR
cat >"$T/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
[ "$1" = metadata ] || exit 2
echo '{"packages":[{"name":"alpha","manifest_path":"/r/alpha/Cargo.toml"},{"name":"beta","manifest_path":"/r/melt/beta/Cargo.toml"},{"name":"forgectl","manifest_path":"/r/ctl/Cargo.toml"}]}'
CARGO
# The CI image has no jq: a jq on this PATH answers "not found", so any use of it fails every case.
printf '#!/bin/sh\necho "jq: command not found" >&2\nexit 127\n' >"$T/bin/jq"
mkdir -p "$T/nopy"
printf '#!/bin/sh\necho "python3: command not found" >&2\nexit 127\n' >"$T/nopy/python3"
chmod +x "$T/bin/cargo" "$T/bin/jq" "$T/nopy/python3"
printf 'scripts/gate-packages.sh\n' >"$W/.gitignore"
git -C "$W" add -A
git -C "$W" commit -q -m base

# gp <script> [VAR=value...] -- <args>: one job; output in $T/out, exit code in $rc, hand-run log in $T/log.
gp() {
  local script=$1
  shift
  local envs=()
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift
  rm -f "$T/log" "$T/log.during"
  : >"$T/log"
  cp "$script" "$W/scripts/gate-packages.sh"
  rc=0
  (cd "$W" && env PATH="${PREPATH:-}$T/bin:$PATH" FAKE_LOG="$T/log" "${envs[@]}" bash scripts/gate-packages.sh "$@" >"$T/out" 2>&1) || rc=$?
}
GP="$ROOT/scripts/gate-packages.sh"

# order and pass
gp "$GP" -- --evidence "$T/ev/pass.txt" alpha forgectl beta
[ "$rc" = 0 ] || fail "pass: exit $rc: $(cat "$T/out")"
want="bash scripts/ci-gates.sh fast
cargo test --no-fail-fast -p alpha -p beta -- --exact --skip some::row
cargo test --no-fail-fast -p forgectl -- --exact --skip some::row"
[ "$(cat "$T/log")" = "$want" ] || fail "order: the hand runs were:
$(cat "$T/log")"
head=$(git -C "$W" rev-parse HEAD)
tree=$(git -C "$W" rev-parse 'HEAD^{tree}')
grep -q "^gate-packages pass sha=$head tree=$tree packages=alpha,forgectl,beta time=" "$T/ev/pass.txt" ||
  fail "pass: evidence line: $(cat "$T/ev/pass.txt")"

# fast
gp "$GP" FAST_RC=1 -- --evidence "$T/ev/fast.txt" alpha
[ "$rc" = 1 ] || fail "fast: exit $rc"
[ "$(cat "$T/log")" = "bash scripts/ci-gates.sh fast" ] || fail "fast: a package ran after the fast gate failed: $(cat "$T/log")"
grep -q "^gate-packages fail sha=$head " "$T/ev/fast.txt" || fail "fast: evidence: $(cat "$T/ev/fast.txt")"

# failure
gp "$GP" FAIL_PKGS=alpha -- --evidence "$T/ev/failure.txt" alpha forgectl
[ "$rc" = 1 ] || fail "failure: exit $rc"
grep -q -- "-p forgectl" "$T/log" || fail "failure: the ctl run did not run after a failed package run"
grep -q "^gate-packages fail sha=$head " "$T/ev/failure.txt" || fail "failure: evidence: $(cat "$T/ev/failure.txt")"

# dirty
echo new >"$W/untracked.txt"
gp "$GP" -- --evidence "$T/ev/dirty.txt" alpha
[ "$rc" = 2 ] || fail "dirty: exit $rc, wanted the refusal 2"
[ ! -s "$T/log" ] || fail "dirty: something ran: $(cat "$T/log")"
[ ! -e "$T/ev/dirty.txt" ] || fail "dirty: evidence was written"
rm "$W/untracked.txt"

# moved: a commit lands in the worktree during the first package run.
moved() {
  gp "$1" DURING="echo x >>'$W/moved.txt'; git -C '$W' add moved.txt; git -C '$W' commit -q -m moved" -- \
    --evidence "$T/ev/moved.txt" alpha
  git -C "$W" reset -q --hard "$head"
  [ "$rc" = 3 ] || return 1
  grep -q "^gate-packages void sha=$head " "$T/ev/moved.txt" || return 1
  if grep -q "^gate-packages pass" "$T/ev/moved.txt"; then return 1; fi
  rm -f "$T/ev/moved.txt"
}
moved "$GP" || fail "moved: exit $rc, evidence: $(cat "$T/ev/moved.txt" 2>/dev/null)"

# defeat: without the end-of-job HEAD check the moved case writes pass, and the case fails.
sed 's/if \[ "$(git rev-parse HEAD)" != "$sha" \] || /if /' "$GP" >"$T/defeat.sh"
cmp -s "$GP" "$T/defeat.sh" && fail "defeat: the sed changed nothing, so the defeat run proves nothing"
if moved "$T/defeat.sh"; then fail "defeat: the moved case passed without the HEAD check"; fi
# tool: a missing python3 or a failed cargo metadata stops the job before the fast gate and writes no evidence.
tool() {
  rm -f "$T/ev/tool.txt"
  PREPATH="$T/nopy:" gp "$1" -- --evidence "$T/ev/tool.txt" alpha forgectl
  [ "$rc" = 2 ] && [ ! -s "$T/log" ] && [ ! -e "$T/ev/tool.txt" ]
}
tool "$GP" || fail "tool: no python3 gave exit $rc, ran: $(cat "$T/log"), output: $(cat "$T/out")"
mv "$T/bin/cargo" "$T/cargo.real"
printf '#!/bin/sh\nexit 101\n' >"$T/bin/cargo"
chmod +x "$T/bin/cargo"
gp "$GP" -- --evidence "$T/ev/meta.txt" alpha
mv "$T/cargo.real" "$T/bin/cargo"
[ "$rc" = 2 ] && [ ! -s "$T/log" ] && [ ! -e "$T/ev/meta.txt" ] ||
  fail "tool: a failed cargo metadata gave exit $rc, ran: $(cat "$T/log")"

# tool defeat: without the parse and empty-name checks a missing python3 lets the fast gate run.
sed -e 's/) || die "python3 could not parse the cargo metadata output"/)/' \
  -e '/^command -v python3/d' -e '/die "cargo metadata named no ctl package"/d' "$GP" >"$T/defeat-tool.sh"
cmp -s "$GP" "$T/defeat-tool.sh" && fail "tool defeat: the sed changed nothing"
if tool "$T/defeat-tool.sh"; then fail "tool defeat: the tool case passed without the checks"; fi
echo "gate-packages-selftest: ok (order, pass, fast, failure, dirty, moved, defeat, no jq, tool, tool defeat)"
