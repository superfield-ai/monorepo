#!/usr/bin/env bash
# tests/ci-scope-selftest.sh — the lane picker scripts/ci-scope.sh (ci-docs-lane-without-cargo-and-docs-only-refusals,
# docs/technical/ci-strategy.md "The lanes").
#
# On this repository, with HEAD as trunk: the embeds it lists, a document shipped code embeds, a document only tests
# embed, and a mixed change. The other cases run on a small fixture repository:
#   lists     — documents alone are docs; one Rust file, an empty list, a missing list and an odd path are code;
#   change    — with no argument, committed, staged, unstaged and untracked files count, and both names of a rename;
#   trunk     — the globs come from trunk, and an unreadable trunk is code;
#   embeds    — shipped or tests by place, by name and by #[cfg(test)] item; trunk's embeds count; a computed path is
#               read by its tail, or is a doubt;
#   forgectl  — a scratch copy outside the repository answers in the checkout, as forgectl runs it at a landing;
#   switch    — CI_LANES=off makes every change code;
#   defeat    — a copy with no shipped-embed rule, and a copy that reads the globs from the working tree, each fail.
# Wired into scripts/ci-gates.sh fast. Needs git and python3 with PyYAML. No network, no cargo.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/ci-scope-selftest.XXXXXX")"
trap 'rm -rf "$T"' EXIT
unset CI_LANES CI_TRUNK
SCOPE="$ROOT/scripts/ci-scope.sh"
cases=0
fail() {
  echo "ci-scope-selftest: FAIL: $*" >&2
  exit 1
}
# first <dir> <args...>: the first line the picker at $SCOPE gives in <dir>. The whole answer is in $T/out.
first() {
  local dir=$1
  shift
  (cd "$dir" && bash "$SCOPE" "$@") >"$T/out" 2>"$T/err" || fail "the picker exited non-zero for: $* ($(cat "$T/err"))"
  head -n 1 "$T/out"
}
# lane <docs|code> <dir> <path>...: the lane of a path list.
lane() {
  local want=$1 dir=$2
  shift 2
  : >"$T/list"
  [ $# -eq 0 ] || printf '%s\n' "$@" >"$T/list"
  [ "$(first "$dir" --changed "$T/list")" = "lane=$want" ] || fail "wanted lane=$want for '$*': $(cat "$T/out")"
  cases=$((cases + 1))
}

# This repository.
(cd "$ROOT" && bash "$SCOPE" --embeds) >"$T/embeds"
new=melt/crates/melt-cli/src/new.rs
[ "$(awk -F'\t' -v rs="$new" '$2 == rs && $3 == "shipped"' "$T/embeds" | wc -l)" = 4 ] ||
  fail "$new is not the shipped reader of four documents: $(cat "$T/embeds")"
for rs in ccsd/crates/core/src/pg_rotation.rs crates/fastenv/src/grant.rs crates/fastenv/tests/org_vm.rs; do
  [ "$(awk -F'\t' -v rs="$rs" '$2 == rs { print $3 }' "$T/embeds")" = tests ] || fail "$rs is not a tests-only reader"
done
adr=ccsd/docs/adr/0014-postgres-rotation-model.md
guide=melt/crates/melt-cli/templates/deploy-guide.md
export CI_TRUNK=HEAD
guide_case() { [ "$(printf '%s\n' "$guide" >"$T/list"; first "$ROOT" --changed "$T/list")" = lane=code ]; }
guide_case || fail "$guide is embedded by shipped code and is not code: $(cat "$T/out")"
grep -q "^code: $guide: .*$new" "$T/out" || fail "the answer does not name the file that embeds $guide: $(cat "$T/out")"
lane docs "$ROOT" "$adr" README.md docs/technical/ci-strategy.md platform/docs/billing.md
lane docs "$ROOT" "$adr"
lane code "$ROOT" "$adr" "$new"

# forgectl's way, on this repository: a scratch copy, a list outside the tree, and a commit as the trunk.
mkdir "$T/scratch"
cp "$SCOPE" "$T/scratch/ci-scope.sh"
printf '%s\n' "$adr" >"$T/scratch/changed"
[ "$(cd "$ROOT" && CI_TRUNK=$(git rev-parse HEAD) bash "$T/scratch/ci-scope.sh" --changed "$T/scratch/changed" | head -n 1)" = lane=docs ] ||
  fail "a scratch copy outside the repository did not answer lane=docs"
unset CI_TRUNK

# The fixture repository.
R="$T/r"
git init -q -b main "$R"
git -C "$R" config user.name t
git -C "$R" config user.email t@example.invalid
g() { git -C "$R" "$@"; }
mkdir -p "$R/docs" "$R/a/src/x" "$R/a/tests"
cat >"$R/.forgectl.yaml" <<'YAML'
ci:
  profiles:
    - name: other
      when_only: ['**']
    - name: docs
      when_only: ['**/*.md', 'docs/**']
YAML
for d in shipped tested named placed after bundled plain; do echo "$d" >"$R/docs/$d.md"; done
cat >"$R/a/src/lib.rs" <<'RS'
#[cfg(test)]
const T: &str = include_str!("../../docs/tested.md");
pub const S: &str = include_str!(
    "../../docs/shipped.md"
);
#[cfg(test)]
mod tests {
    const BRACE: char = '}';
    const D: &[u8] = include_bytes!("../../docs/tested.md"); // }
}
pub const AFTER: &str = include_str!("../../docs/after.md");
/// `include_str!(...)` in a comment is no embed.
pub const B: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/bundled.md"));
RS
echo 'const N: &str = include_str!("../../docs/named.md");' >"$R/a/src/x_tests.rs"
echo 'const P: &str = include_str!("../../docs/placed.md");' >"$R/a/tests/it.rs"
g add -A
g commit -q -m base

lane docs "$R" docs/plain.md README.md docs/deep/data.json a/notes.md
lane docs "$R" docs/tested.md docs/named.md docs/placed.md
lane code "$R" docs/plain.md docs/plain2.md a/src/lib.rs
grep -q '^code: a/src/lib.rs: ' "$T/out" && ! grep -q 'plain' "$T/out" || fail "the answer names more than the Rust file: $(cat "$T/out")"
lane code "$R" docs/shipped.md
lane code "$R" docs/after.md
lane code "$R" docs/bundled.md
lane code "$R"
lane code "$R" 'docs/../a/src/lib.md'
lane code "$R" $'docs/tab\there.md'
[ "$(first "$R" --changed "$T/no-such-list")" = lane=code ] || fail "a missing list is not code"
CI_TRUNK=no-such-ref lane code "$R" docs/plain.md
CI_LANES=off lane code "$R" docs/plain.md
if (cd "$R" && bash "$SCOPE" --nope) >/dev/null 2>&1; then fail "an unknown option was accepted"; fi

# With no argument: this tree against trunk.
tree() { [ "$(first "$R")" = "lane=$1" ] || fail "$2: wanted lane=$1: $(cat "$T/out")"; cases=$((cases + 1)); }
g checkout -q -b change
tree code "no change"
echo more >>"$R/docs/plain.md"
tree docs "an unstaged document"
g commit -q -am docs
tree docs "a committed document"
echo x >"$R/new.rs"
tree code "an untracked Rust file"
g add new.rs
tree code "a staged Rust file"
g rm -q -f new.rs
g mv a/src/x_tests.rs docs/moved.md
tree code "a Rust file renamed to a document"
grep -q '^code: a/src/x_tests.rs: ' "$T/out" || fail "the rename does not name the old path: $(cat "$T/out")"
g reset -q --hard
(cd "$R/docs" && [ "$(bash "$SCOPE" | head -n 1)" = lane=docs ]) || fail "a run from a subdirectory is not docs"

# trunk: a branch that adds Rust files to its own globs. The .rs file's own line says trunk's globs judged it.
trunk_globs() {
  sed -i "s@'docs/\*\*'@'docs/**', '**/*.rs', '.forgectl.yaml'@" "$R/.forgectl.yaml"
  echo '// more' >>"$R/a/tests/it.rs"
  g commit -q -am 'lighter globs'
  local rc=0
  [ "$(first "$R")" = lane=code ] && grep -q '^code: a/tests/it.rs: not a document' "$T/out" || rc=1
  g reset -q --hard HEAD~1
  return $rc
}
trunk_globs || fail "a branch's own globs lightened its lane: $(cat "$T/out")"
# An embed only trunk has still makes its document code.
g checkout -q main
echo 'pub const L: &str = include_str!("../../docs/plain.md");' >"$R/a/src/late.rs"
g add -A
g commit -q -m late
g checkout -q change
tree code "a document trunk's shipped code embeds"
g checkout -q main
g reset -q --hard HEAD~1
g checkout -q change
# An embed whose path cannot be read is a doubt for every document.
echo 'macro_rules! doc { ($n:expr) => { include_str!(concat!("../../docs/", $n)) }; }' >"$R/a/src/late.rs"
lane code "$R" docs/plain.md
grep -q 'a/src/late.rs embeds a file whose path cannot be read' "$T/out" || fail "the doubt does not name the file: $(cat "$T/out")"
rm "$R/a/src/late.rs"
# A clone with no main reads origin/main. A checkout with neither is code.
git clone -q "$R" "$T/clone"
git -C "$T/clone" branch -q -D main 2>/dev/null || true
[ "$(first "$T/clone")" = lane=docs ] || fail "a clone with origin/main alone is not docs: $(cat "$T/out")"
git -C "$T/clone" remote remove origin
[ "$(first "$T/clone")" = lane=code ] || fail "a clone with no trunk is not code"
# No python3: the scan fails, and the answer is code.
mkdir "$T/nopy"
printf '#!/bin/sh\nexit 127\n' >"$T/nopy/python3"
chmod +x "$T/nopy/python3"
[ "$(PATH="$T/nopy:$PATH" first "$R")" = lane=code ] || fail "a failed scan is not code"

# defeat: every .md path is a document, whoever embeds it.
sed 's/^    if documents:$/    if False:/' "$ROOT/scripts/ci-scope.sh" >"$T/defeat-embed.sh"
cmp -s "$ROOT/scripts/ci-scope.sh" "$T/defeat-embed.sh" && fail "embed defeat: the sed changed nothing"
SCOPE="$T/defeat-embed.sh"
if CI_TRUNK=HEAD guide_case; then fail "embed defeat: the deploy-guide.md case passed with no shipped-embed rule"; fi
# defeat: the globs come from the working tree.
sed 's/git("show", trunk + ":.forgectl.yaml").decode("utf-8")/open(".forgectl.yaml").read()/' \
  "$ROOT/scripts/ci-scope.sh" >"$T/defeat-trunk.sh"
cmp -s "$ROOT/scripts/ci-scope.sh" "$T/defeat-trunk.sh" && fail "trunk defeat: the sed changed nothing"
SCOPE="$T/defeat-trunk.sh"
if trunk_globs; then fail "trunk defeat: the trunk-pinned case passed with the working tree's globs"; fi
echo "ci-scope-selftest: ok ($cases lane cases, forgectl's way, 2 defeat runs)"
