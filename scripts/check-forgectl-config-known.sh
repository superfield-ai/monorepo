#!/usr/bin/env bash
# Fail when the committed .forgectl.yaml sets a key the forgectl build on PATH rejects
# (`forgectl-resume-no-config-key-before-installed-build`, postmortem resume condition 7).
#
# An installed forgectl refuses an unknown key ("sets 'ci.x', which forgectl does not know") and then
# fails every command. This runs `forgectl show` against a copy of the candidate file in a scratch
# repo, so the real plan store is never read or written, and prints the rejected key.
#
# Usage: check-forgectl-config-known.sh [--selftest] [config-file]
# With no forgectl on PATH it prints that it did not run and exits 0 (the CI image carries none):
# the gate is advisory there and binding on a host that has the build.
set -u
root=$(cd "$(dirname "$0")/.." && pwd)

check_file() {
  local cfg=$1 scratch out rc key
  command -v forgectl >/dev/null 2>&1 || { echo "forgectl config keys: not run (no forgectl on PATH)"; return 0; }
  scratch=$(mktemp -d) || return 1
  mkdir "$scratch/repo" && git -C "$scratch/repo" init -q || { rm -rf "$scratch"; return 1; }
  cp "$cfg" "$scratch/repo/.forgectl.yaml"
  out=$(cd "$scratch/repo" && forgectl show 2>&1); rc=$?
  rm -rf "$scratch"
  if [ "$rc" -ne 0 ]; then
    key=$(printf '%s\n' "$out" | sed -n "s/.*sets '\([^']*\)'.*/\1/p" | head -1)
    echo "forgectl config keys: the forgectl on PATH ($(forgectl --version | head -1)) rejects $cfg" >&2
    [ -n "$key" ] && echo "  unknown key: $key" >&2
    printf '%s\n' "$out" | tail -3 >&2
    return 1
  fi
  echo "forgectl config keys: ok ($cfg)"
}

if [ "${1:-}" = "--selftest" ]; then
  command -v forgectl >/dev/null 2>&1 || { echo "forgectl config keys selftest: not run (no forgectl on PATH)"; exit 0; }
  t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
  check_file "$root/.forgectl.yaml" >/dev/null || { echo "selftest: the committed file must pass" >&2; exit 1; }
  cp "$root/.forgectl.yaml" "$t/bad.yaml"
  python3 - "$t/bad.yaml" <<'P'
import sys, yaml
p = sys.argv[1]
c = yaml.safe_load(open(p)); c["ci"]["bogus_key_zzz"] = True
yaml.safe_dump(c, open(p, "w"))
P
  err=$(check_file "$t/bad.yaml" 2>&1 >/dev/null) && { echo "selftest: an unknown ci key passed" >&2; exit 1; }
  case $err in *ci.bogus_key_zzz*) ;; *) echo "selftest: the key was not named: $err" >&2; exit 1;; esac
  echo "forgectl config keys selftest: ok"
  exit 0
fi

check_file "${1:-$root/.forgectl.yaml}"
