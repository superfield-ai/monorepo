#!/usr/bin/env bash
# Install the pinned Chrome for Testing build for cdp-runner's browser tests.
#
# Chrome for Testing publishes no checksum. The digest below is the one this
# repository recorded from its first verified download (20 October 2026). The
# script refuses any archive with another digest. The pin also lives in
# crates/cdp-runner/src/pin.rs, and a unit test keeps the two equal.
#
# Usage: bash crates/cdp-runner/scripts/install-chrome.sh
# Result: $CDP_CACHE_DIR or ~/.cache/cdp-runner, then
#         chrome-for-testing/<version>/chrome-linux64/chrome
set -euo pipefail

version="151.0.7922.34"
sha256="ae8736ac28bc69278551500f219fc749575648263c43ec5990749eff43b9fcf8"
url="https://storage.googleapis.com/chrome-for-testing-public/${version}/linux64/chrome-linux64.zip"

root="${CDP_CACHE_DIR:-$HOME/.cache/cdp-runner}"
dest="$root/chrome-for-testing/$version"
if [ -x "$dest/chrome-linux64/chrome" ]; then
  echo "already installed: $dest/chrome-linux64/chrome"
  exit 0
fi

work="$(mktemp -d "${TMPDIR:-$HOME/tmp}/cdp-chrome.XXXXXX")"
trap 'rm -rf "$work"' EXIT
echo "downloading $url"
curl -sS -L --fail -o "$work/chrome-linux64.zip" "$url"
got="$(sha256sum "$work/chrome-linux64.zip" | cut -d' ' -f1)"
if [ "$got" != "$sha256" ]; then
  echo "refused: sha256 $got does not match the pin $sha256" >&2
  exit 1
fi
mkdir -p "$dest"
unzip -q "$work/chrome-linux64.zip" -d "$dest"
"$dest/chrome-linux64/chrome" --version
echo "installed: $dest/chrome-linux64/chrome"
