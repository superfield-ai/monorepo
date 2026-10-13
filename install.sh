#!/usr/bin/env bash
# Superfield CLI installer
#
# Usage:
#   curl -fsSL https://superfield.dev/install.sh | bash
#   curl -fsSL https://superfield.dev/install.sh | bash -s -- --force
#
# Options:
#   --force     Overwrite an existing installation even if it is newer.
#   --dir <d>   Install to <d> instead of the default location.
#   --version   Install a specific tag (default: latest).
#
# Verification:
#   Each release publishes a SHA256SUMS file beside its binaries
#   (.github/workflows/release.yml, scripts/release-checksums.sh). This script
#   downloads SHA256SUMS and the binary, and installs the binary only when its
#   SHA-256 matches the line for its file name. A missing SHA256SUMS, a missing
#   line, or a mismatch stops the install and leaves any existing binary alone.
#   The release metadata is JSON. It is read with python3's json module.
#
# Overrides (for mirrors and for tests/install-selftest.sh):
#   SUPERFIELD_RELEASE_API   where `releases/latest` is read
#                            (default: https://api.github.com/repos/superfield-ai/monorepo)
#   SUPERFIELD_RELEASE_BASE  where `<tag>/<asset>` and `<tag>/SHA256SUMS` are read
#                            (default: https://github.com/superfield-ai/monorepo/releases/download)

set -euo pipefail

REPO="superfield-ai/monorepo"
BINARY="superfield"
DEFAULT_INSTALL_DIR="${HOME}/.local/bin"
RELEASE_API="${SUPERFIELD_RELEASE_API:-https://api.github.com/repos/${REPO}}"
RELEASE_BASE="${SUPERFIELD_RELEASE_BASE:-https://github.com/${REPO}/releases/download}"
SUMS_FILE="SHA256SUMS"

FORCE=0
INSTALL_DIR=""
TAG=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --force)  FORCE=1; shift ;;
    --dir)    INSTALL_DIR="$2"; shift 2 ;;
    --version) TAG="v$2"; shift 2 ;;
    *)        echo "Unknown option: $1" >&2; exit 1 ;;
  esac
done

INSTALL_DIR="${INSTALL_DIR:-$DEFAULT_INSTALL_DIR}"

# Detect OS and architecture.
OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Linux) OS_SLUG="linux" ;;
  *)
    echo "Unsupported OS: $OS (only Linux is supported)" >&2
    exit 1
    ;;
esac

case "$ARCH" in
  x86_64 | amd64) ARCH_SLUG="amd64" ;;
  arm64 | aarch64) ARCH_SLUG="arm64" ;;
  *)
    echo "Unsupported architecture: $ARCH" >&2
    exit 1
    ;;
esac

ASSET="${BINARY}-${OS_SLUG}-${ARCH_SLUG}"

# Print the SHA-256 of a file as 64 lowercase hex digits.
sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d' ' -f1
  else
    python3 -I -c 'import hashlib, sys
h = hashlib.sha256()
with open(sys.argv[1], "rb") as f:
    for chunk in iter(lambda: f.read(1 << 20), b""):
        h.update(chunk)
print(h.hexdigest())' "$1"
  fi
}

# Print the expected SHA-256 for asset $2 from the SHA256SUMS file $1.
# Lines are "<64 hex>  <name>" or "<64 hex> *<name>", as sha256sum writes them.
# Exactly one line must name the asset.
expected_sha256() {
  awk -v name="$2" '
    NF == 2 && length($1) == 64 && $1 ~ /^[0-9a-fA-F]+$/ {
      n = $2; sub(/^\*/, "", n)
      if (n == name) { found++; sum = tolower($1) }
    }
    END { if (found == 1) print sum; else exit 1 }
  ' "$1"
}

# Refuse unless file $1 hashes to the SHA256SUMS line for asset $2.
verify_checksum() {
  local file="$1" asset="$2" sums="$3" want got
  if ! want="$(expected_sha256 "$sums" "$asset")"; then
    echo "Refusing to install: ${SUMS_FILE} for ${TAG} has no single line for ${asset}." >&2
    return 1
  fi
  got="$(sha256_of "$file")"
  if [[ "$got" != "$want" ]]; then
    echo "Refusing to install: the SHA-256 of ${asset} does not match ${SUMS_FILE}." >&2
    echo "  expected ${want}" >&2
    echo "  got      ${got}" >&2
    return 1
  fi
  echo "Verified SHA-256 ${got}"
}

# Resolve the release tag.
if [[ -z "$TAG" ]]; then
  if ! command -v python3 >/dev/null 2>&1; then
    echo "python3 is needed to read the latest release. Install it, or pass --version X.Y.Z." >&2
    exit 1
  fi
  echo "Fetching latest release tag…"
  # Fetch first, then parse, so a failed download stops the script under set -e.
  RELEASE_JSON="$(curl -fsSL "${RELEASE_API}/releases/latest")"
  TAG="$(printf '%s' "$RELEASE_JSON" | python3 -I -c 'import json, sys
tag = json.load(sys.stdin).get("tag_name")
if isinstance(tag, str):
    print(tag)' || true)"
  if [[ -z "$TAG" ]]; then
    echo "Could not determine the latest release tag." >&2
    exit 1
  fi
fi

case "$TAG" in
  */* | *[!A-Za-z0-9._+-]*)
    echo "Refusing an unexpected release tag: ${TAG}" >&2
    exit 1
    ;;
esac

DOWNLOAD_URL="${RELEASE_BASE}/${TAG}/${ASSET}"
SUMS_URL="${RELEASE_BASE}/${TAG}/${SUMS_FILE}"
INSTALL_PATH="${INSTALL_DIR}/${BINARY}"

# Version check — skip if --force is set or no existing installation.
if [[ -x "$INSTALL_PATH" && "$FORCE" -eq 0 ]]; then
  INSTALLED_VERSION="$("$INSTALL_PATH" --version 2>/dev/null | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1 || true)"
  RELEASE_VERSION="${TAG#v}"
  if [[ -n "$INSTALLED_VERSION" && "$INSTALLED_VERSION" == "$RELEASE_VERSION" ]]; then
    echo "${BINARY} ${INSTALLED_VERSION} is already installed and up to date."
    exit 0
  fi
  if [[ -n "$INSTALLED_VERSION" ]]; then
    INSTALLED_MAJOR="${INSTALLED_VERSION%%.*}"
    RELEASE_MAJOR="${RELEASE_VERSION%%.*}"
    INSTALLED_MINOR="${INSTALLED_VERSION#*.}"; INSTALLED_MINOR="${INSTALLED_MINOR%%.*}"
    RELEASE_MINOR="${RELEASE_VERSION#*.}";  RELEASE_MINOR="${RELEASE_MINOR%%.*}"
    INSTALLED_PATCH="${INSTALLED_VERSION##*.}"
    RELEASE_PATCH="${RELEASE_VERSION##*.}"

    if (( INSTALLED_MAJOR > RELEASE_MAJOR )) || \
       (( INSTALLED_MAJOR == RELEASE_MAJOR && INSTALLED_MINOR > RELEASE_MINOR )) || \
       (( INSTALLED_MAJOR == RELEASE_MAJOR && INSTALLED_MINOR == RELEASE_MINOR && INSTALLED_PATCH >= RELEASE_PATCH )); then
      echo "Installed ${BINARY} ${INSTALLED_VERSION} is not older than ${RELEASE_VERSION}. Use --force to overwrite."
      exit 0
    fi
  fi
fi

echo "Installing ${BINARY} ${TAG} (${OS_SLUG}/${ARCH_SLUG}) → ${INSTALL_PATH}"

mkdir -p "$INSTALL_DIR"
TMP_DIR="$(mktemp -d)"
STAGED=""
trap 'rm -rf "$TMP_DIR"; if [[ -n "$STAGED" ]]; then rm -f "$STAGED"; fi' EXIT

if ! curl -fsSL "$SUMS_URL" -o "${TMP_DIR}/${SUMS_FILE}"; then
  echo "Refusing to install: could not download ${SUMS_URL}." >&2
  exit 1
fi
curl -fsSL "$DOWNLOAD_URL" -o "${TMP_DIR}/${ASSET}"

verify_checksum "${TMP_DIR}/${ASSET}" "$ASSET" "${TMP_DIR}/${SUMS_FILE}"

# Stage in the install directory, so the final rename is atomic on one filesystem.
STAGED="$(mktemp "${INSTALL_DIR}/.${BINARY}.XXXXXX")"
mv "${TMP_DIR}/${ASSET}" "$STAGED"
chmod 0755 "$STAGED"
mv "$STAGED" "$INSTALL_PATH"

echo "Installed successfully."

# Advise on PATH if the install dir isn't already on it.
if ! echo ":${PATH}:" | grep -q ":${INSTALL_DIR}:"; then
  echo ""
  echo "Add ${INSTALL_DIR} to your PATH by adding to your shell profile:"
  echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
fi

"$INSTALL_PATH" --version 2>/dev/null || true
