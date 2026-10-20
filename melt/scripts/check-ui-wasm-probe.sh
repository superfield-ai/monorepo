#!/usr/bin/env bash
# A wasm app that depends on melt-ui with default features off must build for
# wasm32-unknown-unknown without melt-http (docs/design/ui.md, the `serve` feature).
#
# Usage: scripts/check-ui-wasm-probe.sh            # the check: build passes, cargo tree shows no melt-http
#        scripts/check-ui-wasm-probe.sh --defeat   # the probe with `serve` on: the check must fail
#
# The probe is crates/melt-ui/wasm-probe. It is its own Cargo workspace, so no
# other crate in the monorepo can turn `serve` on through feature unification.
# It needs the wasm32-unknown-unknown target and the cargo registry cache. It
# builds into ~/tmp, never into the repository.
set -euo pipefail
cd "$(dirname "$0")/.."

target=wasm32-unknown-unknown
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/tmp/melt-ui-wasm-probe-target}"

# Run the check on one probe directory. Prints why it fails and returns 1.
probe_check() {
  local dir=$1 tree
  tree=$(cargo tree --manifest-path "$dir/Cargo.toml" -e normal --target "$target" --prefix none)
  if grep -q '^melt-http ' <<<"$tree"; then
    echo "melt-http is in the wasm32 dependency tree of $dir" >&2
    return 1
  fi
  if ! cargo build --manifest-path "$dir/Cargo.toml" --target "$target"; then
    echo "the probe in $dir does not build for $target" >&2
    return 1
  fi
}

probe=crates/melt-ui/wasm-probe

if [ "${1:-}" = "--defeat" ]; then
  # Copy the probe and turn `serve` on, the way an unconditional melt-http would.
  scratch=$(mktemp -d "$HOME/tmp/melt-ui-wasm-probe.XXXXXX")
  trap 'rm -rf "$scratch"' EXIT
  cp -r "$probe/src" "$probe/Cargo.toml" "$probe/Cargo.lock" "$scratch/"
  sed -i "s|^melt-ui = .*|melt-ui = { path = \"$PWD/crates/melt-ui\", features = [\"serve\"] }|" "$scratch/Cargo.toml"
  if probe_check "$scratch"; then
    echo "defeat run: the check passed with serve on. It proves nothing." >&2
    exit 1
  fi
  echo "check-ui-wasm-probe: defeat run failed as it must"
  exit 0
fi

probe_check "$probe"
echo "check-ui-wasm-probe: OK"
