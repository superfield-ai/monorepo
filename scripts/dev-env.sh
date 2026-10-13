#!/usr/bin/env bash
# Source this file: `source scripts/dev-env.sh`.
# Points FORGECTL_BIN and PATH at the pinned ctl build that scripts/ctl-pin.sh makes.
# It never uses ctl's working build. Binaries are never copied here.
# Override the pinned bin folder with CTL_PIN_BIN.

_dev_env_fail() { echo "dev-env: $*" >&2; return 1; }

_dev_env_main() {
  local root bindir pin bin banner hash
  root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
  bindir="${CTL_PIN_BIN:-$HOME/tmp/ctl-pins/bin}"
  pin="$(bash "$root/scripts/ctl-pin.sh" --show)" || { _dev_env_fail "cannot read ctl.pin"; return 1; }
  pin="${pin#* }"
  for bin in forgectl workctl flowd; do
    [ -x "$bindir/$bin" ] || { _dev_env_fail "missing $bindir/$bin. Build the pin with: bash scripts/ctl-pin.sh"; return 1; }
    banner="$("$bindir/$bin" --version 2>/dev/null | head -n1)" \
      || { _dev_env_fail "$bin --version failed"; return 1; }
    case "$banner" in
      *dirty*) _dev_env_fail "$bin was built from a dirty tree ($banner). Rebuild with: bash scripts/ctl-pin.sh"; return 1 ;;
    esac
    hash="$(printf '%s' "$banner" | sed -n 's/.*(\([0-9a-f]\{7,\}\)).*/\1/p')"
    [ -n "$hash" ] || { _dev_env_fail "$bin banner has no commit hash ($banner)"; return 1; }
    case "$pin" in
      "$hash"*) ;;
      *) _dev_env_fail "$bin is stale: built from $hash, ctl.pin says ${pin:0:7}. Rebuild with: bash scripts/ctl-pin.sh"; return 1 ;;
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
