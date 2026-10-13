#!/usr/bin/env bash
# scripts/release-checksums.sh <dir> — write <dir>/SHA256SUMS for a superfield release.
#
# The release workflow (.github/workflows/release.yml) runs this on the
# directory of binaries it is about to upload, and uploads SHA256SUMS beside
# them. install.sh downloads SHA256SUMS and refuses a binary whose SHA-256
# does not match its line. tests/install-selftest.sh builds its fake release
# with this same script, so the format the installer checks is the format the
# workflow publishes.
#
# The format is the one `sha256sum` writes and `sha256sum -c` reads: one line
# per file, 64 lowercase hex digits, two spaces, the bare file name. Lines are
# sorted by file name. Every regular file in <dir> is listed except SHA256SUMS.
set -euo pipefail

if [ "$#" -ne 1 ] || [ ! -d "$1" ]; then
  echo "usage: scripts/release-checksums.sh <release dir>" >&2
  exit 2
fi

cd "$1"
files=()
while IFS= read -r -d '' f; do
  files+=("${f#./}")
done < <(find . -maxdepth 1 -type f ! -name SHA256SUMS -print0 | LC_ALL=C sort -z)

if [ "${#files[@]}" -eq 0 ]; then
  echo "release-checksums: no files in $1" >&2
  exit 1
fi

sha256sum -- "${files[@]}" > SHA256SUMS.tmp
mv SHA256SUMS.tmp SHA256SUMS
cat SHA256SUMS
