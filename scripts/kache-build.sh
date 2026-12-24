#!/usr/bin/env bash
# Run cargo through the pinned kache with the settings in kache-build.toml.
# Edits no user or shell configuration.
#
#   KACHE_BIN=/path/kache KACHE_CACHE_DIR=/clonefs/kache-store \
#     CARGO_TARGET_DIR=/clonefs/target/<name> scripts/kache-build.sh build
set -euo pipefail

VERSION=2.5.1
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
kache=${KACHE_BIN:-$(command -v kache || true)}
[ -x "$kache" ] || { echo "kache-build: set KACHE_BIN to kache $VERSION" >&2; exit 2; }
"$kache" --version | grep -qw "$VERSION" || { echo "kache-build: $kache is not kache $VERSION" >&2; exit 2; }
: "${KACHE_CACHE_DIR:?set KACHE_CACHE_DIR on the filesystem that holds the target folders}"

export KACHE_CACHE_DIR KACHE_CONFIG="$here/kache-build.toml"
export KACHE_VERIFY_RESTORES=always KACHE_BUILD_SCRIPT_CACHE=0
export RUSTC_WRAPPER="$kache"
# Debug data in separate files: smaller test programs, line numbers kept.
export CARGO_PROFILE_DEV_SPLIT_DEBUGINFO=unpacked
exec cargo "$@"
