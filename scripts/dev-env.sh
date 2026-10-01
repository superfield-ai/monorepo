#!/usr/bin/env bash
# Source this file: `source scripts/dev-env.sh`.
# Points FORGECTL_BIN and PATH at ctl's release build. Binaries are never copied here.
# Override the ctl checkout with CTL_DIR.

_dev_env_fail() { echo "dev-env: $*" >&2; return 1; }

_dev_env_main() {
  local ctl="${CTL_DIR:-$HOME/superfield/ctl}"
  local bindir="$ctl/target/release"
  local bin banner head hash
  for bin in forgectl workctl; do
    [ -x "$bindir/$bin" ] || { _dev_env_fail "missing $bindir/$bin. Build it in $ctl with: cargo build --release -p $bin"; return 1; }
    banner="$("$bindir/$bin" --version 2>/dev/null | head -n1)" \
      || { _dev_env_fail "$bin --version failed"; return 1; }
    case "$banner" in
      *dirty*) _dev_env_fail "$bin was built from a dirty tree ($banner). Rebuild from clean trunk."; return 1 ;;
    esac
    hash="$(printf '%s' "$banner" | sed -n 's/.*(\([0-9a-f]\{7,\}\)).*/\1/p')"
    [ -n "$hash" ] || { _dev_env_fail "$bin banner has no commit hash ($banner)"; return 1; }
    head="$(git -C "$ctl" rev-parse HEAD 2>/dev/null)" \
      || { _dev_env_fail "$ctl is not a git checkout"; return 1; }
    case "$head" in
      "$hash"*) ;;
      *) _dev_env_fail "$bin is stale: built from $hash, ctl HEAD is ${head:0:7}. Rebuild it."; return 1 ;;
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
