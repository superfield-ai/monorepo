#!/usr/bin/env bash
# Read-only inventory of every Cargo target directory under the given roots.
# Finds roots by their CACHEDIR.TAG (written by cargo) or .rustc_info.json, so the
# directory name and location do not matter. Deletes and writes nothing.
# Usage: scripts/inventory-rust-targets.sh [root ...]   (default: $HOME)
# Output (stdout, TSV): size_gb path owner mtime lastuse created branch_state variants
# Stderr: TOTAL line.
# Env: DU_TIMEOUT (seconds per directory, default 120), MAIN_REPO (default: parent of git common dir)
set -u
roots=("$@")
[ ${#roots[@]} -eq 0 ] && roots=("$HOME")
DU_TIMEOUT=${DU_TIMEOUT:-120}
common=$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
MAIN_REPO=${MAIN_REPO:-${common%/.git}}
merged=""
[ -n "$MAIN_REPO" ] && merged=$(git -C "$MAIN_REPO" branch --merged main --format='%(refname:short)' 2>/dev/null || true)

branch_state() { # $1 = target dir ; looks for a git worktree in the parent chain
  local d i=0 b
  d=$(dirname "$1")
  while [ "$d" != "/" ] && [ $i -lt 4 ]; do
    if [ -e "$d/.git" ]; then
      b=$(git -C "$d" branch --show-current 2>/dev/null || true)
      [ -z "$b" ] && { echo "worktree:detached"; return; }
      if [ "$b" = main ]; then echo "worktree:main"; return; fi
      if printf '%s\n' "$merged" | grep -qx -- "$b"; then echo "worktree:$b:MERGED"; else echo "worktree:$b:unmerged"; fi
      return
    fi
    d=$(dirname "$d"); i=$((i+1))
  done
  echo "no-worktree"
}

for root in "${roots[@]}"; do
  [ -d "$root" ] || continue
  find "$root" -xdev \( -name CACHEDIR.TAG -o -name .rustc_info.json \) -type f -print 2>/dev/null
done | while read -r f; do
  case "$f" in */CACHEDIR.TAG) grep -q cargo "$f" 2>/dev/null || continue ;; esac
  dirname "$f"
done | sort -u | awk '{ keep=1; for (p in seen) if (index($0, p "/")==1) keep=0; if (keep) { seen[$0]=1; print } }' |
while read -r t; do
  kb=$(timeout "$DU_TIMEOUT" du -skx "$t" 2>/dev/null | cut -f1); kb=${kb:-0}
  gb=$(awk -v k="$kb" 'BEGIN{printf "%.2f", k/1048576}')
  owner=$(stat -c %U "$t" 2>/dev/null)
  mt=$(stat -c %y "$t" | cut -d' ' -f1); ct=$(stat -c %w "$t" | cut -d' ' -f1)
  lu=$(find "$t" -maxdepth 2 -printf '%TY-%Tm-%Td\n' 2>/dev/null | sort | tail -1)
  var=$(find "$t" -maxdepth 1 -mindepth 1 -type d -printf '%f ' 2>/dev/null)
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$gb" "$t" "$owner" "$mt" "${lu:-?}" "$ct" "$(branch_state "$t")" "$var"
done | sort -rn | awk -F'\t' '{s+=$1; n++; print} END{printf "TOTAL\t%.1f GB\t%d dirs\n", s, n > "/dev/stderr"}'
