# shellcheck shell=bash
# The melt release tag forms, sourced by build-consumer-image.sh and publish-consumer-image.sh (docs/design/new.md,
# Pinning). A release tag is melt/vX.Y.Z, X.Y.Z the melt crate version at the tagged commit. The three date tags
# melt/v2026.11.03, .05 and .06 are legacy and still accepted. No other date tag is.
# shellcheck disable=SC2034 # read by the scripts that source this file
MELT_TAG_USAGE='<melt/vX.Y.Z or a legacy melt/v2026.11.0{3,5,6}>'

# melt_release_tag_ok <tag> [suffix-ok]: true for melt/vX.Y.Z or a legacy date tag. With suffix-ok, a semver tag may
# carry a -suffix, for the test builds of build-consumer-image.sh --at only.
melt_release_tag_ok() {
  local tag=$1 suffix=${2:-}
  local n='(0|[1-9][0-9]*)'
  case "$tag" in
    melt/v2026.11.03 | melt/v2026.11.05 | melt/v2026.11.06) return 0 ;;
  esac
  if [ -n "$suffix" ]; then
    [[ $tag =~ ^melt/v$n\.$n\.$n(-[a-z0-9.]+)?$ ]]
  else
    [[ $tag =~ ^melt/v$n\.$n\.$n$ ]]
  fi
}
