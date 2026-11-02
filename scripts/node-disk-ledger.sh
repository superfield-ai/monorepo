#!/usr/bin/env bash
# Read-only per-node disk ledger by class (RM-6, docs/technical/code-aware-sdlc.md). Deletes and writes nothing.
# Classes: build (cargo target dirs), worktrees, images, volumes, agent (agent session data).
# Build totals come from scripts/inventory-rust-targets.sh, so the same dirs are counted as in the scout.
# Usage: scripts/node-disk-ledger.sh [--budgets FILE]
# Output (stdout, TSV): class  used_gb  budget_gb  status(ok|BREACH)  detail
# A breach is also printed to stderr as: BREACH <class>: <used> GB over budget <budget> GB
# Exit: 0 all within budget, 2 at least one breach, 1 bad budget file.
# Env (all optional):
#   LEDGER_BUILD_ROOTS   space-separated roots scanned for cargo target dirs (default: $HOME)
#   LEDGER_WORKTREES_DIR worktree root (default: $HOME/tmp/superfield-worktrees)
#   LEDGER_AGENT_DIRS    colon-separated agent session dirs (default: ~/.claude*/projects, ~/.codex, ~/.local/state/forgectl)
#   LEDGER_DOCKER_DF     file holding `docker system df --format '{{.Type}}\t{{.Size}}'` output (default: ask docker)
#   DU_TIMEOUT           seconds per du (default 120)
set -u
here=$(cd "$(dirname "$0")" && pwd)
budgets="$here/node-disk-budgets.conf"
[ "${1:-}" = "--budgets" ] && { budgets="${2:-}"; shift 2; }

# parse_budgets FILE : prints "class gb" lines, or an error on stderr and returns 1.
parse_budgets() {
  local f=$1 line cls val n=0 bad=0 seen=" "
  [ -r "$f" ] || { echo "ledger: cannot read budget file $f" >&2; return 1; }
  while IFS= read -r line || [ -n "$line" ]; do
    n=$((n+1))
    line=${line%%#*}; line=${line//[[:space:]]/}
    [ -z "$line" ] && continue
    cls=${line%%=*}; val=${line#*=}
    case "$cls" in build|worktrees|images|volumes|agent) ;; *) echo "ledger: $f:$n: unknown class '$cls'" >&2; bad=1; continue ;; esac
    case "$seen" in *" $cls "*) echo "ledger: $f:$n: duplicate class '$cls'" >&2; bad=1; continue ;; esac
    if ! [[ "$val" =~ ^[0-9]+(\.[0-9]+)?G$ ]]; then echo "ledger: $f:$n: budget for '$cls' must look like 200G, got '$val'" >&2; bad=1; continue; fi
    seen="$seen$cls "; printf '%s %s\n' "$cls" "${val%G}"
  done < "$f"
  for cls in build worktrees images volumes agent; do
    case "$seen" in *" $cls "*) ;; *) echo "ledger: $f: missing budget for '$cls'" >&2; bad=1 ;; esac
  done
  return $bad
}

if [ "${LEDGER_PARSE_ONLY:-}" = 1 ]; then parse_budgets "$budgets"; exit $?; fi
bud=$(parse_budgets "$budgets") || exit 1
budget_of() { printf '%s\n' "$bud" | awk -v c="$1" '$1==c{print $2}'; }

DU_TIMEOUT=${DU_TIMEOUT:-120}
gb_of_dir() { local kb; kb=$(timeout "$DU_TIMEOUT" du -skx "$1" 2>/dev/null | cut -f1); awk -v k="${kb:-0}" 'BEGIN{printf "%.2f", k/1048576}'; }

# build: reuse the inventory script.
read -r -a roots <<< "${LEDGER_BUILD_ROOTS:-$HOME}"
inv=$("$here/inventory-rust-targets.sh" "${roots[@]}" 2>/dev/null)
build_gb=$(printf '%s\n' "$inv" | awk -F'\t' 'NF>1{s+=$1} END{printf "%.2f", s+0}')
build_n=$(printf '%s\n' "$inv" | awk -F'\t' 'NF>1{n++} END{print n+0}')

# worktrees: tree size minus the build dirs inside it (already counted as build).
wt_root=${LEDGER_WORKTREES_DIR:-$HOME/tmp/superfield-worktrees}
if [ -d "$wt_root" ]; then
  wt_total=$(gb_of_dir "$wt_root")
  wt_builds=$(printf '%s\n' "$inv" | awk -F'\t' -v r="$wt_root/" 'NF>1 && index($2,r)==1{s+=$1} END{printf "%.2f", s+0}')
  wt_gb=$(awk -v a="$wt_total" -v b="$wt_builds" 'BEGIN{v=a-b; if(v<0)v=0; printf "%.2f", v}')
  wt_n=$(find "$wt_root" -mindepth 2 -maxdepth 2 -type d 2>/dev/null | wc -l)
  wt_detail="$wt_n trees under $wt_root, build dirs excluded"
else wt_gb=0.00; wt_detail="$wt_root absent"; fi

# images and volumes: docker system df.
if [ -n "${LEDGER_DOCKER_DF:-}" ]; then df_out=$(cat "$LEDGER_DOCKER_DF" 2>/dev/null)
else df_out=$(timeout 20 docker system df --format '{{.Type}}\t{{.Size}}' 2>/dev/null || true); fi
to_gb() { awk -v s="$1" 'BEGIN{ if (match(s,/^[0-9.]+/)) {n=substr(s,RSTART,RLENGTH)+0; u=toupper(substr(s,RLENGTH+1)); gsub(/I?B$/,"",u);
  m=(u=="K")?1/1048576:(u=="M")?1/1024:(u=="G")?1:(u=="T")?1024:(u=="")?1/1073741824:0; printf "%.2f", n*m } else printf "0.00" }'; }
size_for() { printf '%s\n' "$df_out" | awk -F'\t' -v t="$1" 'index($1,t)==1{print $2; exit}'; }
if [ -n "$df_out" ]; then
  img_gb=$(to_gb "$(size_for Images)"); vol_gb=$(to_gb "$(size_for 'Local Volumes')"); dk_detail="docker system df"
else img_gb=0.00; vol_gb=0.00; dk_detail="docker unavailable, counted as 0"; fi

# agent session data.
agent_gb=0.00; agent_n=0
if [ -n "${LEDGER_AGENT_DIRS:-}" ]; then IFS=: read -r -a adirs <<< "$LEDGER_AGENT_DIRS"
else adirs=("$HOME"/.claude*/projects "$HOME/.codex" "$HOME/.local/state/forgectl"); fi
for d in "${adirs[@]}"; do
  [ -d "$d" ] || continue
  agent_gb=$(awk -v a="$agent_gb" -v b="$(gb_of_dir "$d")" 'BEGIN{printf "%.2f", a+b}'); agent_n=$((agent_n+1))
done

rc=0
emit() { # class used detail
  local b s=ok; b=$(budget_of "$1")
  if awk -v u="$2" -v b="$b" 'BEGIN{exit !(u>b)}'; then s=BREACH; rc=2; echo "BREACH $1: $2 GB over budget $b GB" >&2; fi
  printf '%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$b" "$s" "$3"
}
printf 'class\tused_gb\tbudget_gb\tstatus\tdetail\n'
emit build "$build_gb" "$build_n cargo target dirs via inventory-rust-targets.sh under ${roots[*]}"
emit worktrees "$wt_gb" "$wt_detail"
emit images "$img_gb" "$dk_detail"
emit volumes "$vol_gb" "$dk_detail"
emit agent "$agent_gb" "$agent_n session dirs"
exit $rc
