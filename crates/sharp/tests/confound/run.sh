#!/usr/bin/env bash
# Run the confound corpus. See README.md in this directory.
#
#   bash run.sh [--keep] [case-name ...]
#
# Environment:
#   SHARP   path to a sharp binary; defaults to `sharp` on PATH; absent is fine.
#   TMPDIR  where the throwaway repositories go.
#
# For each case: build the repo with setup.sh, record what plain git does
# (`git merge-tree --write-tree a b`), then, when a sharp binary is present,
# run `sharp projection b --target a` and the case's check on the projection
# tree. Print a markdown scoreboard. Exit non-zero when a git expectation
# fails (the fixture is not a confounding merge) or, with a binary present,
# when a sharp expectation fails.
set -uo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
keep=0
cases=()
for arg in "$@"; do
  case "$arg" in
    --keep) keep=1 ;;
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    *) cases+=("$arg") ;;
  esac
done
if [ ${#cases[@]} -eq 0 ]; then
  for d in "$here"/cases/[0-9]*/; do
    cases+=("$(basename "$d")")
  done
fi

SHARP=${SHARP:-$(command -v sharp 2>/dev/null || true)}
if [ -n "$SHARP" ] && [ ! -x "$SHARP" ]; then
  echo "SHARP=$SHARP is not executable" >&2
  exit 2
fi

work=$(mktemp -d "${TMPDIR:-/tmp}/sharp-confound.XXXXXX")
# A git shim that fails loudly, put first on PATH for every sharp run (§13).
shim="$work/noshim"
mkdir -p "$shim"
printf '#!/bin/sh\necho "git binary invoked: $*" >&2\nexit 97\n' > "$shim/git"
chmod +x "$shim/git"
export CARGO_TARGET_DIR="$work/target"
export CARGO_NET_OFFLINE=true
cleanup() {
  if [ "$keep" -eq 1 ]; then
    echo "kept: $work" >&2
  else
    rm -rf "$work"
  fi
}
trap cleanup EXIT

# toml_get <file> <key>: the value of a one-line string key, basic or literal.
toml_get() {
  sed -n -e "s/^[[:space:]]*$2[[:space:]]*=[[:space:]]*\"\(.*\)\"[[:space:]]*$/\1/p" \
         -e "s/^[[:space:]]*$2[[:space:]]*=[[:space:]]*'\(.*\)'[[:space:]]*$/\1/p" "$1" | head -1
}

# run_check <repo> <tree> <command> <outdir>: materialise <tree> with
# git archive and run <command> inside it. Prints pass or fail.
run_check() {
  local repo=$1 tree=$2 cmd=$3 out=$4
  rm -rf "$out"
  mkdir -p "$out"
  if ! git -C "$repo" archive "$tree" | tar -x -C "$out"; then
    echo "fail"
    return
  fi
  if (cd "$out" && bash -c "$cmd") >"$out.log" 2>&1; then
    echo "pass"
  else
    echo "fail"
  fi
}

# sharp_status <output>: the projection status word from sharp's output.
sharp_status() {
  local s
  s=$(printf '%s' "$1" | grep -o -E '"status"[[:space:]]*:[[:space:]]*"(clean|dilemma|stale)"' | head -1 | grep -o -E 'clean|dilemma|stale')
  if [ -z "$s" ]; then
    s=$(printf '%s' "$1" | grep -o -E -w 'clean|dilemma|stale' | head -1)
  fi
  echo "${s:-unknown}"
}

# sharp_tree <repo> <output>: the projection tree, from the ref the spec
# names (refs/sharp/projections/<target>/<branch>) or from a tree field.
sharp_tree() {
  local repo=$1 out=$2 t
  t=$(git -C "$repo" rev-parse -q --verify 'refs/sharp/projections/a/b^{tree}' 2>/dev/null || true)
  if [ -z "$t" ]; then
    t=$(printf '%s' "$out" | grep -o -E '"tree"[[:space:]]*:[[:space:]]*"[0-9a-f]{40,64}"' | head -1 | grep -o -E '[0-9a-f]{40,64}')
  fi
  echo "$t"
}

git_fail=0
sharp_fail=0
rows=()

for name in "${cases[@]}"; do
  cdir="$here/cases/$name"
  if [ ! -f "$cdir/setup.sh" ] || [ ! -f "$cdir/expect.toml" ]; then
    echo "skipping $name: setup.sh or expect.toml missing" >&2
    continue
  fi
  exp_git=$(toml_get "$cdir/expect.toml" git)
  exp_sharp=$(toml_get "$cdir/expect.toml" sharp)
  check=$(toml_get "$cdir/expect.toml" check)
  taxonomy=$(toml_get "$cdir/expect.toml" taxonomy)
  repo="$work/$name/repo"

  if ! bash "$cdir/setup.sh" "$repo" >"$work/$name.setup.log" 2>&1; then
    rows+=("| $name | $taxonomy | setup failed | - | - | FAIL |")
    git_fail=$((git_fail + 1))
    continue
  fi

  # Plain git. merge-tree prints the tree id on the first line, exit 0 clean
  # or 1 with conflicts; the conflicted tree carries markers.
  mt_out=$(git -C "$repo" merge-tree --write-tree a b 2>"$work/$name.merge-tree.err")
  mt_rc=$?
  git_tree=$(printf '%s\n' "$mt_out" | head -1)
  case $mt_rc in
    0)
      if [ "$(run_check "$repo" "$git_tree" "$check" "$work/$name/git-tree")" = pass ]; then
        git_result="clean-ok"
      else
        git_result="wrong"
      fi
      ;;
    1) git_result="conflict" ;;
    *) git_result="error($mt_rc)" ;;
  esac
  if [ "$git_result" = "$exp_git" ]; then
    git_ok=1
  else
    git_ok=0
    git_fail=$((git_fail + 1))
  fi

  if [ -z "$SHARP" ]; then
    if [ $git_ok -eq 1 ]; then verdict="ok"; else verdict="FAIL (git: expected $exp_git)"; fi
    rows+=("| $name | $taxonomy | $git_result | - | - | $verdict |")
    continue
  fi

  # Sharp. The projection of branch b onto target a, per git-backed-design §5.
  # The git binary is shadowed for the sharp run (§13): a Sharp that shells
  # out to git fails the case.
  sh_out=$(cd "$repo" && PATH="$shim:$PATH" "$SHARP" projection b --target a 2>"$work/$name.sharp.err")
  sh_rc=$?
  printf '%s\n' "$sh_out" >"$work/$name.sharp.out"
  status=$(sharp_status "$sh_out")
  if [ "$status" = unknown ] && [ $sh_rc -ne 0 ]; then
    status="error($sh_rc)"
  fi
  tree=$(sharp_tree "$repo" "$sh_out")
  if [ -n "$tree" ]; then
    sh_check=$(run_check "$repo" "$tree" "$check" "$work/$name/sharp-tree")
  else
    sh_check="no-tree"
  fi

  case "$exp_sharp" in
    clean)   [ "$status" = clean ] && [ "$sh_check" = pass ] && sharp_ok=1 || sharp_ok=0 ;;
    dilemma) [ "$status" = dilemma ] && sharp_ok=1 || sharp_ok=0 ;;
    *)       sharp_ok=0 ;;
  esac
  if [ $sharp_ok -eq 0 ]; then sharp_fail=$((sharp_fail + 1)); fi

  if [ $git_ok -eq 1 ] && [ $sharp_ok -eq 1 ]; then
    verdict="ok"
  else
    verdict="FAIL (expected git=$exp_git sharp=$exp_sharp)"
  fi
  rows+=("| $name | $taxonomy | $git_result | $status | $sh_check | $verdict |")
done

echo
echo "| case | taxonomy | git | sharp | check | result |"
echo "| --- | --- | --- | --- | --- | --- |"
printf '%s\n' "${rows[@]}"
echo
echo "cases: ${#rows[@]}, git mismatches: $git_fail, sharp mismatches: $sharp_fail"
if [ -z "$SHARP" ]; then
  echo "note: no sharp binary on PATH and SHARP unset; the sharp and check columns are empty."
fi

if [ $git_fail -gt 0 ]; then
  exit 1
fi
if [ -n "$SHARP" ] && [ $sharp_fail -gt 0 ]; then
  exit 1
fi
exit 0
