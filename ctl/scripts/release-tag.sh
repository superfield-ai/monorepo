#!/usr/bin/env bash
# Cut a ctl release tag, refusing a commit the sandboxed end-to-end gate has
# not passed on (`ctl-sandboxed-run-e2e-gate`).
#
#   scripts/release-tag.sh <tag> [<commit>] [-m <message>]
#   scripts/release-tag.sh --check <tag> [<commit>]     # say yes or no, tag nothing
#
# <tag> is one of the two shapes AGENTS.md's release cycle cuts:
#   <group>/vYYYY.MM.DD[.N]   the group tag, on the group's last branch head
#   v<version>                the trunk tag, on the bump commit
# <commit> defaults to HEAD.
#
# This is step 5 of "The release cycle" in AGENTS.md. It exists because the
# three defects that caused the 22 October 2026 nine-hour stall — a sandbox
# with no egress, a misread vendor error, and a breaker that blocked a fresh
# runner — all shipped in a tagged build. Nothing in the release cycle had
# ever run the path the unattended loop uses, so nothing could have refused
# them. `scripts/sandbox-gate.sh` is that run, and this is where its result
# becomes a condition of tagging.
#
# What it refuses, by name: a tag that already exists, a tag name of neither
# documented shape, a commit git cannot resolve, and a commit with no gate
# receipt. It never pushes: `forgectl backup` sends trunk and its `<group>/v*`
# tags, and the command to do that is printed rather than run.
#
# `ctl-import-release-cycle` moves ctl's release out of the standalone
# checkout. Whatever cuts the tag then must keep this condition; see
# docs/technical/sandboxed-run-gate.md, "When the release cycle moves".
set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

die() { echo "$*" >&2; exit 1; }
usage() { echo "usage: scripts/release-tag.sh [--check] <tag> [<commit>] [-m <message>]" >&2; exit 2; }

check_only=0
if [ "${1:-}" = "--check" ]; then check_only=1; shift; fi
tag="${1:-}"; [ -n "$tag" ] || usage
shift
commit="HEAD"
message=""
while [ $# -gt 0 ]; do
  case "$1" in
    -m) shift; message="${1:-}"; [ -n "$message" ] || usage ;;
    -m*) message="${1#-m}" ;;
    -*) usage ;;
    *) commit="$1" ;;
  esac
  shift
done

# The two shapes AGENTS.md cuts, and nothing else: a typo'd tag is a tag
# nobody comparing two releases will find.
case "$tag" in
  v[0-9]*.[0-9]*.[0-9]*) kind="trunk" ;;
  */v[0-9][0-9][0-9][0-9].[0-9][0-9].[0-9][0-9]) kind="group" ;;
  */v[0-9][0-9][0-9][0-9].[0-9][0-9].[0-9][0-9].[0-9]*) kind="group" ;;
  *) die "refusing the tag name '$tag': expected <group>/vYYYY.MM.DD[.N] or v<version> (AGENTS.md, \"Cutting a release tag\")" ;;
esac

sha="$(git rev-parse --verify "${commit}^{commit}" 2>/dev/null)" \
  || die "not a commit in this repository: $commit"

if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  die "refusing: the tag '$tag' already exists, at $(git rev-parse --short "refs/tags/$tag")"
fi

# The gate, and the whole reason this script exists.
if ! scripts/sandbox-gate.sh check "$sha" >/dev/null 2>&1; then
  {
    echo "REFUSED: $tag would tag $sha, and the sandboxed end-to-end gate has not passed on it."
    echo
    scripts/sandbox-gate.sh check "$sha" 2>&1 | sed -n 's/^/  /p'
    echo
    echo "  The gate drives workctl run through a real agent container on the egress proxy,"
    echo "  with no sandbox bypass. It is the only automated test of the path the unattended"
    echo "  loop runs agents with: docs/technical/sandboxed-run-gate.md."
  } >&2
  exit 1
fi
echo "gate: passed on $sha"

if [ "$check_only" = 1 ]; then
  echo "would tag: $tag ($kind) -> $sha"
  exit 0
fi

if [ -z "$message" ]; then
  case "$kind" in
    group) message="${tag%%/*}: ${tag##*/v}" ;;
    trunk) message="forgectl, workctl, flowd ${tag#v}" ;;
  esac
fi

git tag -a "$tag" "$sha" -m "$message" || die "git tag refused"
echo "tagged $tag -> $(git rev-parse --short "$sha")  ($message)"
echo
echo "nothing was pushed. To send it with trunk:"
echo "  forgectl backup"
case "$kind" in
  trunk) echo "  git push origin $tag   # backup does not send the trunk tag yet (AGENTS.md step 6)" ;;
esac
