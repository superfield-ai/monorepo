#!/bin/bash
# The docker_api lane's TMPDIR is <checkout>/.forge-tmp. ctl's tests make scratch repositories and scratch
# cargo crates there and assume neither a git repository nor a cargo workspace encloses them. This holds
# both: with GIT_CEILING_DIRECTORIES=<TMPDIR> (scripts/ci-gates.sh) git finds no repository, and cargo
# (root Cargo.toml `exclude`) takes a scratch crate as its own. Defeat runs: DEFEAT=git drops the git
# ceiling and DEFEAT=cargo puts the crate where no `exclude` names it. Each must fail.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
mkdir -p "$root/.forge-tmp"
scratch=$(mktemp -d -p "$root/.forge-tmp" discovery.XXXXXX)
outside=$root/.forge-tmp-discovery-defeat.$$
trap 'rm -rf "$scratch" "$outside"' EXIT
crate=$scratch/crate
[ "${DEFEAT:-}" = cargo ] && crate=$outside/crate
mkdir -p "$crate/src" "$scratch/plain"
printf '[package]\nname = "scratch-crate"\nversion = "0.0.0"\nedition = "2021"\n' >"$crate/Cargo.toml"
echo 'fn main() {}' >"$crate/src/main.rs"

ceiling="$root/.forge-tmp"
[ "${DEFEAT:-}" = git ] && ceiling=""
if (cd "$scratch/plain" && GIT_CEILING_DIRECTORIES="$ceiling" git rev-parse --git-dir >/dev/null 2>&1); then
  echo "git found a repository above the scratch directory" >&2
  exit 1
fi
if ! (cd "$crate" && cargo metadata --offline --no-deps --format-version 1 >/dev/null 2>"$scratch/cargo.err"); then
  echo "cargo does not take the scratch crate as its own:" >&2
  cat "$scratch/cargo.err" >&2
  exit 1
fi
echo "tmpdir discovery selftest: OK"
