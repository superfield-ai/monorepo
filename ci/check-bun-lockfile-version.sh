#!/bin/bash
# Every committed bun.lock must be readable by the bun that ci/bun.version pins
# (`ci-image-bun-lockfile-version`). A newer bun writes a newer lockfileVersion,
# and an older bun refuses it with "Unknown lockfile version" under
# --frozen-lockfile. ci/Dockerfile runs those installs, so without this check the
# image build is the first thing to fail, and only on a network host. This check
# reads the files only, so it runs in every gate mode before any docker build.
#
# Usage:
#   ci/check-bun-lockfile-version.sh [--root DIR] [--pin VERSION]
#   ci/check-bun-lockfile-version.sh --selftest
#
# --root defaults to the repository root and --pin to the contents of
# <root>/ci/bun.version. The locks checked are the ones `git ls-files` lists.
set -euo pipefail

# The highest lockfileVersion each bun minor release reads. Each row was seen,
# not assumed: bun 1.3.14 fails `bun install --frozen-lockfile` on a version 2
# lock with "Unknown lockfile version", and bun 1.4.4 reads the version 1 and
# version 2 locks of this repository with --frozen-lockfile and leaves them
# unchanged (4 November 2026). A pin whose minor release is not listed fails, so
# a bump adds its row here after the same check.
max_lockfile_version() {
  case "$1" in
    1.3.*) echo 1 ;;
    1.4.*) echo 2 ;;
    *) return 1 ;;
  esac
}

check() { # check <root> <pin>
  local root=$1 pin=$2 max lock version bad=0 count=0
  if ! max=$(max_lockfile_version "$pin"); then
    echo "bun lockfile check: ci/bun.version pins bun $pin, which has no row in max_lockfile_version in $0" >&2
    return 1
  fi
  while IFS= read -r lock; do
    count=$((count + 1))
    version=$(sed -n 's/^[[:space:]]*"lockfileVersion":[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$root/$lock" | head -n 1)
    if [ -z "$version" ]; then
      echo "bun lockfile check: $lock has no lockfileVersion" >&2
      bad=1
    elif [ "$version" -gt "$max" ]; then
      echo "bun lockfile check: $lock is lockfileVersion $version, but bun $pin (ci/bun.version) reads only up to $max." >&2
      echo "  Regenerate the lock with bun $pin, or bump ci/bun.version to the bun that wrote it." >&2
      bad=1
    fi
  done < <(git -C "$root" ls-files -- 'bun.lock' '**/bun.lock')
  [ "$bad" -eq 0 ] || return 1
  echo "bun lockfile check: $count bun.lock files, all readable by bun $pin (lockfileVersion <= $max)"
}

selftest() {
  local work base=${TMPDIR:-$HOME/tmp}
  mkdir -p "$base"
  work=$(mktemp -d "$base/bun-lockfile-selftest.XXXXXX")
  trap 'rm -rf "$work"' RETURN
  fixture() { # fixture <dir> <lockfileVersion>...
    local dir=$1 v i=0
    shift
    mkdir -p "$dir"
    git -C "$dir" init -q
    for v in "$@"; do
      i=$((i + 1))
      mkdir -p "$dir/pkg$i"
      printf '{\n  "lockfileVersion": %s,\n  "workspaces": {},\n}\n' "$v" >"$dir/pkg$i/bun.lock"
    done
    git -C "$dir" add -A
  }
  expect_fail() { # expect_fail <what> <root> <pin> <text>
    local err
    if err=$(check "$2" "$3" 2>&1 >/dev/null); then
      echo "selftest: $1 passed, but must fail" >&2
      return 1
    fi
    case "$err" in *"$4"*) ;; *)
      echo "selftest: $1 failed without naming '$4': $err" >&2
      return 1
      ;;
    esac
  }

  # Locks the pin reads pass.
  fixture "$work/ok" 1 2
  check "$work/ok" 1.4.4 >/dev/null || { echo "selftest: version 1 and 2 locks under bun 1.4.4 failed" >&2; return 1; }
  # A lock above what the pin reads fails, naming the file.
  fixture "$work/newer" 1 3
  expect_fail "a version 3 lock under bun 1.4.4" "$work/newer" 1.4.4 "pkg2/bun.lock is lockfileVersion 3"
  # The defect this check exists for: a version 2 lock with the old pin.
  fixture "$work/old-pin" 1 2
  expect_fail "a version 2 lock under bun 1.3.14" "$work/old-pin" 1.3.14 "pkg2/bun.lock is lockfileVersion 2"
  # A pin with no row fails rather than passing unchecked.
  expect_fail "an unknown pin" "$work/ok" 9.9.9 "has no row"
  # A lock with no version fails.
  fixture "$work/none" 1
  printf '{}\n' >"$work/none/pkg1/bun.lock"
  expect_fail "a lock with no lockfileVersion" "$work/none" 1.4.4 "has no lockfileVersion"
  echo "bun lockfile check selftest: ok"
}

repo=$(cd "$(dirname "$0")/.." && pwd)
root=$repo
pin=
case "${1:-}" in
  --selftest)
    selftest
    exit
    ;;
esac
while [ $# -gt 0 ]; do
  case "$1" in
    --root) root=$2; shift 2 ;;
    --pin) pin=$2; shift 2 ;;
    *) echo "usage: $0 [--root DIR] [--pin VERSION] | --selftest" >&2; exit 2 ;;
  esac
done
[ -n "$pin" ] || pin=$(tr -d '[:space:]' <"$root/ci/bun.version")
check "$root" "$pin"
