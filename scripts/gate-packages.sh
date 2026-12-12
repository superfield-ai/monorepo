#!/usr/bin/env bash
# scripts/gate-packages.sh — one gate job by hand: the fast gate, then the named packages' tests as one cargo
# invocation, in the CI image. docs/engineering-strategy.md section 4, "Running gate jobs fast and right", says why.
#
#   bash scripts/gate-packages.sh [--evidence FILE] <package>...
#
# Run it from the root of the worktree under test, with a clean tree. It runs, in order:
#   1. bash scripts/ci-image-hand-run.sh bash scripts/ci-gates.sh fast. A failure stops the job.
#   2. bash scripts/ci-image-hand-run.sh cargo test --no-fail-fast -p <a> -p <b> ... -- --exact <skip args>, for
#      every named package outside ctl/.
#   3. the same command for the named ctl packages, as the `ci` lane of scripts/ci-gates.sh runs them.
# The skip args are the rows the lane never starts: FORGE_DOCKER_API_CHILD=1 sh ci/not-run-in-ci.sh --skip-args.
# Steps 2 and 3 both run, so the log lists every failure.
#
# Evidence. The job reads HEAD when it starts and again when it ends. It writes one line, to stdout and appended
# to FILE when --evidence is given:
#   gate-packages <pass|fail|void> sha=<HEAD> tree=<tree id> packages=<a,b,...> time=<UTC>
# The sha is the commit whose tree ran. A tree with uncommitted or untracked files is refused, because no sha names
# it. A HEAD that moved during the job makes the result void (exit 3): the run tested neither sha. A batch's
# evidence once named a stale sha, because the caller wrote the sha it had submitted, not the one that ran.
# Exit codes: 0 pass, 1 fail, 2 usage or refused, 3 void.
# Its self-test is tests/gate-packages-selftest.sh.
set -uo pipefail

die() {
  echo "gate-packages: $1" >&2
  exit "${2:-2}"
}

evidence=""
while [ $# -gt 0 ]; do
  case "$1" in
    --evidence)
      [ $# -ge 2 ] || die "--evidence needs a file"
      evidence=$2
      shift 2
      ;;
    -h | --help)
      sed -n '2,/^set -uo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    --*) die "unknown option $1" ;;
    *) break ;;
  esac
done

root=$(git rev-parse --show-toplevel 2>/dev/null) || die "not in a git worktree"
cd "$root" || die "cannot enter $root"
if [ -n "$evidence" ]; then
  case "$evidence" in /*) ;; *) evidence="$OLDPWD/$evidence" ;; esac
  mkdir -p "$(dirname "$evidence")" || die "cannot make the evidence dir"
fi

clean() { [ -z "$(git status --porcelain "$@")" ]; }
clean || die "the tree has uncommitted or untracked files, so no sha names it: commit them first"
sha=$(git rev-parse HEAD)
tree=$(git rev-parse 'HEAD^{tree}')

record() {
  local verdict=$1 line
  line="gate-packages $verdict sha=$sha tree=$tree packages=$(
    IFS=,
    echo "${*:2}"
  ) time=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "$line"
  if [ -n "$evidence" ]; then echo "$line" >>"$evidence"; fi
}

# The result stands only when HEAD is still the sha that started and no tracked file changed. A file the job itself
# leaves untracked does not void it.
finish() {
  local verdict=$1
  shift
  if [ "$(git rev-parse HEAD)" != "$sha" ] || ! clean --untracked-files=no; then
    echo "gate-packages: HEAD or the tree changed during the job (started at $sha), so the result is void" >&2
    record void "$@"
    exit 3
  fi
  record "$verdict" "$@"
  [ "$verdict" = pass ] && exit 0
  exit 1
}

hand=(bash scripts/ci-image-hand-run.sh)
skip=$(FORGE_DOCKER_API_CHILD=1 sh ci/not-run-in-ci.sh --skip-args) || die "ci/not-run-in-ci.sh --skip-args failed"
read -r -a skip_args <<<"$(echo "$skip" | tr '\n' ' ')"

# The ctl package names, read before the fast gate so a missing tool stops the job before anything runs. The parse
# uses python3, which the CI image has; the image has no jq, and a jq parse once read no names there.
command -v python3 >/dev/null 2>&1 || die "python3 is not on PATH: it parses cargo metadata"
meta=$(cargo metadata --no-deps --format-version 1) || die "cargo metadata failed"
names=$(printf '%s' "$meta" | python3 -c '
import json, sys
for p in json.load(sys.stdin)["packages"]:
    if "/ctl/" in p["manifest_path"]:
        print(p["name"])
') || die "python3 could not parse the cargo metadata output"
ctl_names=" $(echo "$names" | tr '\n' ' ') "
[ -n "$names" ] || [ $# -eq 0 ] || die "cargo metadata named no ctl package"

echo "== fast gate at $sha"
"${hand[@]}" bash scripts/ci-gates.sh fast || {
  echo "== fast gate FAILED"
  finish fail "$@"
}

other=()
ctl=()
for p in "$@"; do
  if [[ "$ctl_names" == *" $p "* ]]; then ctl+=(-p "$p"); else other+=(-p "$p"); fi
done

st=0
if [ ${#other[@]} -gt 0 ]; then
  echo "== package tests (one run): ${other[*]}"
  "${hand[@]}" cargo test --no-fail-fast "${other[@]}" -- --exact "${skip_args[@]}" || st=1
fi
if [ ${#ctl[@]} -gt 0 ]; then
  echo "== package tests (ctl run): ${ctl[*]}"
  "${hand[@]}" cargo test --no-fail-fast "${ctl[@]}" -- --exact "${skip_args[@]}" || st=1
fi
if [ $st -ne 0 ]; then
  echo "== FAILED (see the 'test result: FAILED' and 'error: test failed' lines above)"
  finish fail "$@"
fi
echo "== ALL PACKAGES PASSED"
finish pass "$@"
