#!/usr/bin/env bash
# build-fastenv-ns.sh — build the static fastenv-ns launcher the fastenv host
# grant covers (crates/fastenv/docs/redesign-architecture.md section 3).
#
# The launcher must have no dynamic loader, so LD_PRELOAD, LD_AUDIT, and
# LD_LIBRARY_PATH have nothing to act on (G-5). A dynamic build refuses to set
# anything up. This script builds with crt-static for the host target and
# fails if the result has an ELF interpreter.
#
# Usage: scripts/build-fastenv-ns.sh [OUT]
#   OUT defaults to $CARGO_TARGET_DIR (or target)/<triple>/release/fastenv-ns.
# The operator installs OUT as root at /usr/local/libexec/fastenv/fastenv-ns,
# mode 0755, owned by root. fastenv never performs that step.

set -euo pipefail
cd "$(dirname "$0")/.."

triple=$(rustc -vV | sed -n 's/^host: //p')
target_dir=${CARGO_TARGET_DIR:-target}
RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static" \
  cargo build --release -p fastenv --bin fastenv-ns --target "$triple"
built="$target_dir/$triple/release/fastenv-ns"

if readelf -l "$built" | grep -q 'Requesting program interpreter'; then
  echo "build-fastenv-ns: $built has a dynamic loader; refusing it" >&2
  exit 1
fi

out=${1:-$built}
[ "$out" = "$built" ] || install -m 0755 "$built" "$out"
echo "$out"
