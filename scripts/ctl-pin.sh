#!/usr/bin/env bash
# Build the pinned ctl release, so the loop never runs ctl's working build.
#
#   scripts/ctl-pin.sh              build the tag in ctl.pin, then print the bin folder
#   scripts/ctl-pin.sh --check      verify the pin against ctl, without building
#   scripts/ctl-pin.sh --candidate  print the newest tag whose commit contains every other tag
#   scripts/ctl-pin.sh --show       print the pin's tag and SHA, without touching ctl
#
# ctl.pin holds one line: a tag name and the full commit SHA it points at.
# The build is a fresh `git clone --branch <tag>` of ctl into ~/tmp/ctl-pins/<tag>.
# `cargo build --release --locked` runs there with its own target folder.
# The script refuses when:
#   - the pin's name is not a tag in ctl (a branch name or a bare commit),
#   - the tag's commit differs from the pin's SHA (a moved tag or a wrong pin),
#   - the build folder is at another commit, or has local changes,
#   - the built forgectl, workctl, or flowd reports another commit, or a dirty tree.
# After a good build, ~/tmp/ctl-pins/bin links to the tag's release folder.
# The loop puts that link on its PATH. Moving the pin is one edit to ctl.pin, then one run of this script.
#
# Environment, for tests and other hosts:
#   CTL_REPO      ctl checkout to read tags from (default ~/superfield/ctl)
#   CTL_PINS_DIR  where pinned builds live (default ~/tmp/ctl-pins)
#   CTL_PIN_FILE  pin file (default ctl.pin at this repository's root)
#
# The rule for a pin candidate is in docs/engineering-strategy.md, "Running the loop unattended".
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
repo="${CTL_REPO:-$HOME/superfield/ctl}"
pins="${CTL_PINS_DIR:-$HOME/tmp/ctl-pins}"
pin_file="${CTL_PIN_FILE:-$root/ctl.pin}"

die() {
  echo "ctl-pin: $*" >&2
  exit 1
}
say() { echo "ctl-pin: $*" >&2; }

# Reads the one non-comment line of the pin file into $pin_tag and $pin_sha.
read_pin() {
  [ -f "$pin_file" ] || die "no pin file at $pin_file"
  local lines
  lines="$(grep -vE '^[[:space:]]*(#|$)' "$pin_file" || true)"
  [ "$(printf '%s\n' "$lines" | grep -c .)" -eq 1 ] || die "$pin_file must hold exactly one pin line"
  read -r pin_tag pin_sha extra <<<"$lines"
  [ -z "${extra:-}" ] || die "the pin line has extra fields: $lines"
  [ -n "${pin_tag:-}" ] || die "the pin line names no tag"
  [[ "${pin_sha:-}" =~ ^[0-9a-f]{40}$ ]] || die "the pin SHA must be 40 lowercase hex digits, got '${pin_sha:-}'"
  git check-ref-format "refs/tags/$pin_tag" || die "'$pin_tag' is not a valid tag name"
}

# Prints the commit a tag points at in repository $1, or nothing when $2 is not a tag.
tag_commit() {
  git -C "$1" rev-parse --verify --quiet "refs/tags/$2^{commit}" || true
}

# Refuses unless the pin's tag exists in ctl and points at the pin's SHA.
verify_pin_in_ctl() {
  [ -d "$repo" ] || die "no ctl checkout at $repo"
  local actual
  actual="$(tag_commit "$repo" "$pin_tag")"
  [ -n "$actual" ] || die "'$pin_tag' is not a tag in $repo. The pin must name an exact release tag, never a branch or a commit."
  [ "$actual" = "$pin_sha" ] || die "tag $pin_tag is at $actual in $repo, but the pin says $pin_sha. The tag moved or the pin is wrong. Refusing."
}

# The candidate rule: the newest tag whose commit contains every other tag's commit.
# Newest means the most recent tag creation date. A tie goes to the later name.
candidate() {
  [ -d "$repo" ] || die "no ctl checkout at $repo"
  local -a tags commits
  local name commit
  while read -r name commit; do
    tags+=("$name")
    commits+=("$commit")
  done < <(git -C "$repo" for-each-ref --sort=-refname --sort=-creatordate --format='%(refname:short)' refs/tags |
    while read -r t; do printf '%s %s\n' "$t" "$(git -C "$repo" rev-parse "refs/tags/$t^{commit}")"; done)
  [ "${#tags[@]}" -gt 0 ] || die "$repo has no tags"
  # git sorts by the last --sort key first. So the order above is by date, then by name.
  local i j ok
  for i in "${!tags[@]}"; do
    ok=1
    for j in "${!tags[@]}"; do
      [ "$i" = "$j" ] && continue
      if ! git -C "$repo" merge-base --is-ancestor "${commits[$j]}" "${commits[$i]}"; then
        ok=0
        break
      fi
    done
    if [ "$ok" = 1 ]; then
      printf '%s %s\n' "${tags[$i]}" "${commits[$i]}"
      return 0
    fi
  done
  die "no tag in $repo contains every other tag. The tags have diverged. Ask ctl for a release tag that merges them."
}

# Refuses unless the build folder is a clean checkout of the pin's tag at the pin's SHA.
verify_checkout() {
  local dest="$1" head tagged dirty
  head="$(git -C "$dest" rev-parse HEAD)"
  [ "$head" = "$pin_sha" ] || die "$dest is at $head, not $pin_sha. Refusing a moved build folder. Remove it to rebuild."
  tagged="$(tag_commit "$dest" "$pin_tag")"
  [ "$tagged" = "$pin_sha" ] || die "in $dest the tag $pin_tag is at '${tagged:-nothing}', not $pin_sha. Refusing a moved tag."
  dirty="$(git -C "$dest" status --porcelain)"
  [ -z "$dirty" ] || die "$dest has local changes. Refusing a dirty build folder:
$dirty"
}

# Refuses unless each binary reports the pin's commit, with no dirty marker.
verify_binaries() {
  local bin="$1" tool version stamp
  for tool in forgectl workctl flowd; do
    [ -x "$bin/$tool" ] || die "the build made no $tool in $bin"
    version="$("$bin/$tool" --version)"
    stamp="$(printf '%s' "$version" | sed -nE 's/.*\(([^)]*)\).*/\1/p')"
    [[ "$stamp" =~ ^[0-9a-f]{7,40}$ ]] || die "$tool reports '$version'. Expected a clean commit in parentheses."
    [ "${pin_sha#"$stamp"}" != "$pin_sha" ] || die "$tool reports commit $stamp, not $pin_sha"
    say "$version"
  done
}

build() {
  read_pin
  verify_pin_in_ctl
  local dest="$pins/$pin_tag"
  if [ -e "$dest" ]; then
    verify_checkout "$dest"
  else
    mkdir -p "$(dirname "$dest")"
    say "cloning $pin_tag from $repo into $dest"
    git -c advice.detachedHead=false clone --quiet --branch "$pin_tag" "$repo" "$dest"
    verify_checkout "$dest"
  fi
  say "building $pin_tag ($pin_sha) in $dest"
  # The build stamps its commit from git. A stale override would hide the real one.
  (cd "$dest" && env -u FORGE_GIT_COMMIT_OVERRIDE CARGO_TARGET_DIR="$dest/target" cargo build --release --locked >&2)
  verify_checkout "$dest"
  verify_binaries "$dest/target/release"
  # Swap the stable link in one rename, so a running loop never sees it missing.
  ln -sfn "$dest/target/release" "$pins/bin.tmp.$$"
  mv -Tf "$pins/bin.tmp.$$" "$pins/bin"
  say "$pins/bin now points at $pin_tag. Restart flowd if it runs from there."
  printf '%s\n' "$pins/bin"
}

case "${1:-build}" in
  build) build ;;
  --check)
    read_pin
    verify_pin_in_ctl
    say "pin $pin_tag matches $repo"
    ;;
  --candidate) candidate | cut -d' ' -f1 ;;
  --show)
    read_pin
    printf '%s %s\n' "$pin_tag" "$pin_sha"
    ;;
  -h | --help) sed -n '2,25p' "$0" | sed 's/^# \{0,1\}//' ;;
  *) die "unknown argument '$1'. See --help." ;;
esac
