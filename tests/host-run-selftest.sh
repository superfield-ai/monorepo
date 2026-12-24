#!/usr/bin/env bash
# tests/host-run-selftest.sh — scripts/host-run.sh gives a host run what the CI image gave a hand run: a kept build
# dir inside the worktree, a TMPDIR under ~/tmp that is removed, a short melt root, no Docker daemon, the run's exit
# code, a lock per worktree, and the disk floor. No cargo, no network, no Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/host-run-selftest.XXXXXX")"
trap 'rm -rf "$T"' EXIT
fail() { echo "host-run-selftest: FAIL: $1" >&2; exit 1; }

mkdir -p "$T/bin" "$T/home" "$T/wt-sample"
printf '#!/bin/sh\necho "forgectl $*" >>"$HOME/calls"\n' >"$T/bin/forgectl" # never a real one
chmod +x "$T/bin/forgectl"
git -C "$T/wt-sample" init -q
git -C "$T/wt-sample" -c user.name=t -c user.email=t@t commit -q --allow-empty -m base
target=$T/wt-sample/target/host-run

run() { # run <script> [VAR=value...] -- <command...>
  local script=$1 envs=()
  shift
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift
  (cd "$T/wt-sample" && env -u MELT_TEST_RUNTIME_ROOT -u XDG_CACHE_HOME HOME="$T/home" PATH="$T/bin:$PATH" \
    MONOREPO_HAND_RUN_FLOOR_GB=0 "${envs[@]}" bash "$script" "$@" 2>"$T/err")
}
SHOW='printf "%s\n" "$CARGO_TARGET_DIR" "$TMPDIR" "$MELT_TEST_RUNTIME_ROOT" "$DOCKER_HOST" "$CARGO_INCREMENTAL"
  : >"$TMPDIR/scratch"; mkdir -p "$CARGO_TARGET_DIR/nextest"; echo junit >"$CARGO_TARGET_DIR/nextest/junit.xml"'
environment() { # environment <script>
  rm -rf "$T/home" "$T/wt-sample/target"
  mkdir -p "$T/home"
  local out
  out=$(run "$1" -- bash -c "$SHOW") || return 1
  local got tmp melt docker inc
  { read -r got; read -r tmp; read -r melt; read -r docker; read -r inc; } <<<"$out"
  [ "$got" = "$target" ] || return 1
  [[ "$tmp" == "$T/home/tmp/hr."* ]] && [ ! -e "$tmp" ] || return 1
  [ "$melt" = "$T/home/.cache/melt" ] || return 1
  [ "$docker" = "unix://$tmp/no-docker.sock" ] && [ "$inc" = 0 ] || return 1
  [ -d "$target" ] && [ ! -e "$T/home/tmp/monorepo-ci-user" ] || return 1
  [ -n "$(find "$T/home/tmp/monorepo-hand-run-logs/wt-sample" -name junit.xml 2>/dev/null)" ]
}
H="$ROOT/scripts/host-run.sh"
environment "$H" || fail "environment: $(cat "$T/err")"

rc=0
run "$H" -- sh -c 'exit 7' || rc=$?
[ "$rc" = 7 ] || fail "exit code: got $rc"

# floor: refused with exit 3 and the line scripts/gate-packages.sh reads; the command does not start.
rc=0
run "$H" MONOREPO_HAND_RUN_FLOOR_GB=99999999 -- touch "$T/ran" || rc=$?
[ "$rc" = 3 ] && grep -q '^host-run: refused:' "$T/err" && [ ! -e "$T/ran" ] || fail "floor: exit $rc: $(cat "$T/err")"

# lock: a second run of the worktree waits for the first.
locked() { # locked <script>
  rm -f "$T/held"
  (flock 9 && : >"$T/held" && sleep 2 && : >"$T/released") 9>"$target.lock" &
  local holder=$! ok=0
  while [ ! -e "$T/held" ]; do sleep 0.05; done
  run "$1" -- test -e "$T/released" || ok=1
  wait "$holder"
  rm -f "$T/released"
  return "$ok"
}
locked "$H" || fail "lock: a run started while another held the lock"

# defeat runs
defeat() { # defeat <name> <sed expression> <case>
  sed "$2" "$H" >"$T/defeat.sh"
  cmp -s "$H" "$T/defeat.sh" && fail "$1 defeat: the sed changed nothing"
  if "$3" "$T/defeat.sh"; then fail "$1 defeat: the case passed without the rule"; fi
}
defeat lock 's/^    flock 9$/    :/' locked
defeat docker '/^export DOCKER_HOST=/d' environment
defeat target 's|^target=.*|target=$HOME/tmp/monorepo-ci-user/$name/host-target|' environment
defeat tmpdir '/^export TMPDIR=/d' environment
echo "host-run-selftest: ok (environment, exit code, floor, lock, four defeat runs)"
