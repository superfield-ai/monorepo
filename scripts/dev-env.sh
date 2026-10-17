#!/usr/bin/env bash
# Source this file: `source scripts/dev-env.sh`.
# Points FORGECTL_BIN and PATH at ctl's release binaries in ~/.local/bin, which
# ctl's scripts/install-release.sh installs. Binaries are never copied here.
# Override the bin folder with CTL_BIN.

_dev_env_fail() { echo "dev-env: $*" >&2; return 1; }

_dev_env_main() {
  local bindir bin banner
  bindir="${CTL_BIN:-$HOME/.local/bin}"
  for bin in forgectl workctl flowd; do
    [ -x "$bindir/$bin" ] || { _dev_env_fail "missing $bindir/$bin. Install ctl with: bash ~/superfield/ctl/scripts/install-release.sh"; return 1; }
    banner="$("$bindir/$bin" --version 2>/dev/null | head -n1)" \
      || { _dev_env_fail "$bin --version failed"; return 1; }
    case "$banner" in
      *dirty*) _dev_env_fail "$bin was built from a dirty tree ($banner). Rebuild ctl from a clean trunk, then reinstall."; return 1 ;;
    esac
  done
  export FORGECTL_BIN="$bindir/forgectl"
  case ":$PATH:" in
    *":$bindir:"*) ;;
    *) export PATH="$bindir:$PATH" ;;
  esac
}

_dev_env_main
_dev_env_rc=$?
unset -f _dev_env_main _dev_env_fail
return "$_dev_env_rc" 2>/dev/null || exit "$_dev_env_rc"
