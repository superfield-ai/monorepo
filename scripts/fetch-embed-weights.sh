#!/usr/bin/env bash
# SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: removed with Nexum (about 90 MB of weights), with
# the weights step in ci/Dockerfile.
# Install the governed embedding weights into a local directory.
#
# Usage:
#   scripts/fetch-embed-weights.sh <dir>
#
# This is the install path for the weights. Nexum never downloads them.
# Point NEXUM_MODEL_DIR at <dir> after this script succeeds.
#
# The pinned digests live in models/embedding.sha256. Nexum compiles in the
# same file and refuses any file whose digest differs. This script checks the
# files against it with `sha256sum --strict -c`. A file that is already present
# and matches is kept. A file that is missing or differs is fetched again. The
# script fails if any file still differs after the fetch.
#
# The revision comes from models/embedding.lock. The script fetches from
# huggingface.co at that exact commit.
#
# No CI gate runs this script: the CI job has no egress. ci/Dockerfile runs it at
# image build time and sets NEXUM_MODEL_DIR to the result, so nexum's embedding
# tests find the weights in the image. A developer runs it once per host.

set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "usage: $0 <dir>" >&2
  exit 2
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
manifest="${repo_root}/models/embedding.sha256"
lock="${repo_root}/models/embedding.lock"
dest="$1"

model="$(sed -n 's/^hf_model_id *= *"\(.*\)"$/\1/p' "${lock}")"
revision="$(sed -n 's/^revision *= *"\(.*\)"$/\1/p' "${lock}")"
if [[ -z "${model}" || -z "${revision}" ]]; then
  echo "FAIL: could not read hf_model_id and revision from ${lock}" >&2
  exit 1
fi

mkdir -p "${dest}"

# Check the files in place. Prints nothing and returns 0 only if every file
# exists and matches.
verify() {
  (cd "${dest}" && sha256sum --strict --quiet -c "${manifest}") >/dev/null 2>&1
}

if verify; then
  echo "OK: governed weights in ${dest} match ${manifest}"
  exit 0
fi

echo "Fetching ${model}@${revision} into ${dest}"
while read -r digest file; do
  [[ -z "${file}" ]] && continue
  if [[ -f "${dest}/${file}" ]] && echo "${digest}  ${dest}/${file}" | sha256sum --strict --quiet -c - >/dev/null 2>&1; then
    continue
  fi
  url="https://huggingface.co/${model}/resolve/${revision}/${file}"
  echo "Downloading ${file} <- ${url}"
  curl -fsSL --retry 3 --retry-delay 2 -o "${dest}/${file}.part" "${url}"
  mv "${dest}/${file}.part" "${dest}/${file}"
done < "${manifest}"

# The final check prints each file's status. Any mismatch fails the script.
(cd "${dest}" && sha256sum --strict -c "${manifest}")
echo "OK: governed weights installed in ${dest}. Set NEXUM_MODEL_DIR=${dest}"
