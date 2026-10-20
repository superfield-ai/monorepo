#!/usr/bin/env bash
# scripts/release-build.sh [dir] — build and stage the assets of a superfield release.
#
# It does what the retired GitHub Actions release workflow did before upload:
#
#   1. cargo build --release --locked -p superfield
#   2. copy target/release/superfield to <dir>/superfield-linux-amd64
#   3. write <dir>/SHA256SUMS with scripts/release-checksums.sh
#   4. check the staged files against SHA256SUMS with `sha256sum -c`
#
# <dir> defaults to dist. Only linux-amd64 is built. install.sh on arm64 stops
# with "no single line for superfield-linux-arm64" until an arm64 build exists.
#
# Publishing is a manual step. forgectl CI through flowd is the only CI (owner
# rule 14 October 2026), and no forgectl job publishes a release. A person with
# push rights uploads both files to the GitHub release of the tag that
# install.sh reads (README.md, "Install from a release").
set -euo pipefail

cd "$(dirname "$0")/.."
dir="${1:-dist}"

if [ "$(uname -m)" != "x86_64" ] || [ "$(uname -s)" != "Linux" ]; then
  echo "release-build: builds superfield-linux-amd64 only; this host is $(uname -s) $(uname -m)" >&2
  exit 1
fi

cargo build --release --locked -p superfield
target="${CARGO_TARGET_DIR:-target}"
mkdir -p "$dir"
cp "$target/release/superfield" "$dir/superfield-linux-amd64"
bash scripts/release-checksums.sh "$dir"
(cd "$dir" && sha256sum -c SHA256SUMS)
echo "release-build: staged $dir/superfield-linux-amd64 and $dir/SHA256SUMS"
