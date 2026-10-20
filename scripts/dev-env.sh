#!/usr/bin/env bash
# Source this file: `source scripts/dev-env.sh`.
# Checks that forgectl, workctl, and flowd are on PATH, then points FORGECTL_BIN
# at the forgectl found there. ctl builds and installs those binaries, not this
# repository. Binaries are never copied here.

_dev_env_fail() { echo "dev-env: $*" >&2; return 1; }

_dev_env_main() {
  local bin banner forgectl_path
  forgectl_path="$(command -v forgectl)" || { _dev_env_fail "forgectl is not on PATH. Put ctl's forgectl, workctl, and flowd on PATH."; return 1; }
  for bin in forgectl workctl flowd; do
    command -v "$bin" >/dev/null || { _dev_env_fail "$bin is not on PATH. Put ctl's forgectl, workctl, and flowd on PATH."; return 1; }
    banner="$("$bin" --version 2>/dev/null | head -n1)" \
      || { _dev_env_fail "$bin --version failed"; return 1; }
    case "$banner" in
      *dirty*) _dev_env_fail "$bin is a dirty ctl build ($banner). Put a clean ctl build on PATH."; return 1 ;;
    esac
  done
  export FORGECTL_BIN="$forgectl_path"
}

_dev_env_main
_dev_env_rc=$?
unset -f _dev_env_main _dev_env_fail
return "$_dev_env_rc" 2>/dev/null || exit "$_dev_env_rc"
