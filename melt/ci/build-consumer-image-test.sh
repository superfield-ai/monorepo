#!/usr/bin/env bash
# The `--at` test of build-consumer-image.sh (`consumer-image-app-crates-offline`, docs/design/consumer-ci.md).
#
#   melt/ci/build-consumer-image-test.sh [<commit-ish>]
#
# Runs build-consumer-image.sh with `--at <sha>`, a commit named by its sha and not by a ref (HEAD~1 of this checkout by
# default). A stub `docker` first on PATH stands in for the image build: it checks the staged context, that the bare
# repository's tag names the sha and holds its history, and that `MELT_COMMIT` is the sha, then prints an id. No image
# is built. It stages the sha once under a semver tag (melt/vX.Y.Z) and once under a legacy date tag. The tag-form
# cases check that both scripts accept melt/vX.Y.Z and the three legacy date tags, and refuse every other form,
# without docker. The defeat run, by hand: put `git clone --bare --single-branch --branch "$ref"` back and this test
# fails, because `git clone --branch` takes no sha.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
sha=$(git -C "$repo" rev-parse --verify "${1:-HEAD~1}^{commit}")

base=${MELT_CI_TEST_DIR:-$HOME/tmp/melt-consumer-image-test}
mkdir -p "$base"
work=$(mktemp -d "$base/at-sha.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin"
cat >"$work/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
[ "$1" = build ] || { echo "stub docker: only build is expected, got $1" >&2; exit 1; }
ctx=${!#}
commit=""
for a in "$@"; do case "$a" in MELT_COMMIT=*) commit=${a#MELT_COMMIT=} ;; esac; done
test "$commit" = "$EXPECT_SHA" || { echo "stub docker: MELT_COMMIT=$commit, want $EXPECT_SHA" >&2; exit 1; }
test -d "$ctx/src/melt" || { echo "stub docker: no src/melt in the context" >&2; exit 1; }
got=$(git -C "$ctx/monorepo.git" rev-parse "refs/tags/$EXPECT_TAG^{commit}")
test "$got" = "$EXPECT_SHA" || { echo "stub docker: tag names $got, want $EXPECT_SHA" >&2; exit 1; }
test "$(git -C "$ctx/monorepo.git" rev-parse HEAD)" = "$EXPECT_SHA" || { echo "stub docker: HEAD is not the sha" >&2; exit 1; }
git -C "$ctx/monorepo.git" rev-parse --is-shallow-repository | grep -qx false \
  || { echo "stub docker: the bare repository is shallow" >&2; exit 1; }
git -C "$ctx/monorepo.git" cat-file -e "$EXPECT_SHA~1^{commit}" \
  || { echo "stub docker: the sha's history is missing" >&2; exit 1; }
echo "sha256:stub"
STUB
chmod 0755 "$work/bin/docker"

for tag in melt/v99.0.0-atsha melt/v2026.11.06; do
  echo "== at-sha: $tag --at $sha"
  out=$(PATH="$work/bin:$PATH" EXPECT_SHA=$sha EXPECT_TAG=$tag MELT_CI_STAGING="$work" \
    bash "$here/build-consumer-image.sh" "$tag" --name melt-ci:at-sha-test --at "$sha")
  test "$(printf '%s\n' "$out" | tail -1)" = "sha256:stub" || { echo "at-sha: FAILED: $out" >&2; exit 1; }
  echo "at-sha: ok ($tag --at $sha staged that commit)"
done

echo "== tag forms"
# shellcheck source=release-tag-form.sh
. "$here/release-tag-form.sh"
for ok in melt/v0.1.0 melt/v1.20.300 melt/v2026.11.03 melt/v2026.11.05 melt/v2026.11.06; do
  melt_release_tag_ok "$ok" || { echo "tag forms: FAILED: $ok refused" >&2; exit 1; }
done
for bad in melt/v2099.01.01 melt/v2026.11.07 melt/v01.2.3 melt/v0.1 melt/v0.1.0.1 melt/v0.1.0-rc1 v0.1.0 ""; do
  if melt_release_tag_ok "$bad"; then echo "tag forms: FAILED: '$bad' accepted" >&2; exit 1; fi
done
melt_release_tag_ok melt/v0.1.0-rc1 suffix-ok || { echo "tag forms: FAILED: a --at suffix refused" >&2; exit 1; }
# Both scripts refuse a bad form with exit 2 before any git or docker step. The stub docker fails any call.
for bad in melt/v2099.01.01 melt/v01.2.3; do
  for script in "build-consumer-image.sh $bad --at $sha" "build-consumer-image.sh $bad" "publish-consumer-image.sh $bad"; do
    set +e
    # shellcheck disable=SC2086
    PATH="$work/bin:$PATH" EXPECT_SHA=none EXPECT_TAG=none bash "$here"/$script >/dev/null 2>"$work/err"
    rc=$?
    set -e
    test "$rc" = 2 || { echo "tag forms: FAILED: $script exited $rc, want 2" >&2; exit 1; }
    grep -q "not a melt release tag" "$work/err" || { echo "tag forms: FAILED: $script: $(cat "$work/err")" >&2; exit 1; }
  done
done
# A real build (no --at) refuses a suffix.
set +e
PATH="$work/bin:$PATH" bash "$here/build-consumer-image.sh" melt/v0.1.0-rc1 >/dev/null 2>&1
rc=$?
set -e
test "$rc" = 2 || { echo "tag forms: FAILED: a suffixed tag without --at exited $rc, want 2" >&2; exit 1; }
echo "tag forms: ok (melt/vX.Y.Z and the legacy date tags pass; other forms are refused)"
