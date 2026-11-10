#!/usr/bin/env bash
# check-control-flow-design.sh — assert the control flow design is on main, is
# marked built, and keeps its review rules (feature control-flow-design-doc-merge).
#
#   (a) ctl/docs/technical/control-flow-design.md exists.
#   (b) Every file under crates/, ctl/, melt/, scripts/, and docs/ that names
#       control-flow-design.md names that one file. At least 10 such files exist.
#   (c) The status line says adopted and built.
#   (d) The findings heading is not "What the code does today", and its intro
#       names the control-flow group.
#   (e) The order-of-work table has 14 step rows, a "Built by" column, and the
#       14 feature ids in step order, none repeated.
#   (f) Owner decision 2 records the pin by path and digest.
#   (g) Every relative markdown link in the design resolves to a file.
#   (h) ctl/docs/README.md lists the design as adopted, and the problem-definition
#       row no longer says "no design decided".
#
# The expected id list is fixed here on purpose: a CI checkout may lack merge
# history, so the check validates the table's shape and not git.
#
# Run from the repository root, or pass a tree root as $1 (the selftest does).
# Exits 0 when every check passes, 1 otherwise.

set -uo pipefail

ROOT="${1:-$(cd "$(dirname "$0")/.." && pwd)}"
REL="ctl/docs/technical/control-flow-design.md"
DESIGN="$ROOT/$REL"
README="$ROOT/ctl/docs/README.md"

EXPECTED_IDS=(
  ctl-flow-docs-match-code
  ctl-flow-delete-dead-engines-and-rename-traits
  ctl-refuse-unconfined-run-step
  forge-ci-drops-flowd-server-link
  flowd-gate-steps-from-pinned-flow-file
  flow-model-reduce-and-event-log
  flow-driver-three-ports-and-run-once
  workctl-loops-on-the-flow-driver
  flow-pending-replies-adopt-on-replay
  flow-crates-move-to-shared-crates
  melt-worker-parked-outcome
  melt-flow-product-worker-host
  forgectl-ci-on-fan-out-strategy
  flowd-gate-lane-on-the-flow-driver
)

fail=0
pass() { printf 'PASS  %s\n' "$1"; }
note_fail() {
  printf 'FAIL  %s\n' "$1"
  fail=1
}

# (a)
if [ ! -f "$DESIGN" ]; then
  note_fail "design missing: $REL"
  exit 1
fi
pass "(a) design exists: $REL"

# (b) Every citation names the one file, by its bare name or by a path suffix.
cites=$(cd "$ROOT" && grep -rlI --exclude-dir=target --exclude-dir=node_modules --exclude-dir=.git \
  'control-flow-design\.md' crates ctl melt scripts docs 2>/dev/null | sort)
ncites=$(printf '%s\n' "$cites" | grep -c .)
copies=$(cd "$ROOT" && find crates ctl melt scripts docs \( -name target -o -name node_modules -o -name .git \) -prune \
  -o -name 'control-flow-design.md' -type f -print 2>/dev/null)
ncopies=$(printf '%s\n' "$copies" | grep -c .)
bad=""
while IFS= read -r f; do
  [ -n "$f" ] || continue
  while IFS= read -r tok; do
    case "$tok" in
      control-flow-design.md) ;;
      */control-flow-design.md)
        case "/$REL" in *"/$tok") ;; *) bad="$bad $f:$tok" ;; esac ;;
    esac
  done < <(grep -oE '[A-Za-z0-9_.][A-Za-z0-9_./-]*control-flow-design\.md' "$ROOT/$f")
done <<<"$cites"
if [ "$ncopies" -ne 1 ]; then
  note_fail "(b) expected one control-flow-design.md in the tree, found $ncopies"
elif [ "$ncites" -lt 10 ]; then
  note_fail "(b) only $ncites files cite control-flow-design.md, expected at least 10"
elif [ -n "$bad" ]; then
  note_fail "(b) citations that do not resolve to $REL:$bad"
else
  pass "(b) $ncites files cite control-flow-design.md and each resolves to $REL"
fi

# (c) The status paragraph: from the "**Status:" line to the next blank line.
status=$(awk '/^\*\*Status:/ {on=1} on && /^$/ {exit} on {print}' "$DESIGN")
if grep -q 'adopted' <<<"$status" && grep -q 'built' <<<"$status"; then
  pass "(c) status says adopted and built"
else
  note_fail "(c) status must say adopted and built, found: $(head -c 120 <<<"$status")"
fi

# (d) The findings heading and its intro.
heading=$(grep -m1 -E '^## What the code' "$DESIGN" || true)
if [ -z "$heading" ]; then
  note_fail "(d) the findings heading is missing"
elif grep -q 'What the code does today' <<<"$heading"; then
  note_fail "(d) the findings heading reads 'What the code does today'"
else
  intro=$(awk -v h="$heading" '$0==h {on=1; next} on && /^\|/ {exit} on {print}' "$DESIGN")
  if tr '\n' ' ' <<<"$intro" | grep -q 'control-flow group'; then
    pass "(d) findings heading is '${heading#\#\# }' and its intro names the control-flow group"
  else
    note_fail "(d) the findings intro does not name the control-flow group"
  fi
fi

# (e) The order-of-work table.
order=$(awk '/^## Order of work/ {on=1; next} on && /^## / {exit} on {print}' "$DESIGN")
header=$(grep -m1 -E '^\| # \|' <<<"$order" || true)
rows=$(grep -E '^\| [0-9]+ \|' <<<"$order" || true)
nrows=$(printf '%s\n' "$rows" | grep -c .)
if ! grep -q 'Built by' <<<"$header"; then
  note_fail "(e) the order-of-work table has no 'Built by' column"
elif [ "$nrows" -ne 14 ]; then
  note_fail "(e) the order-of-work table has $nrows step rows, expected 14"
else
  msg=""
  i=0
  while IFS= read -r row; do
    i=$((i + 1))
    cell=$(awk -F'|' '{ c = $(NF-1); gsub(/[` ]/, "", c); print c }' <<<"$row")
    want="${EXPECTED_IDS[$((i - 1))]}"
    if [ -z "$cell" ]; then
      msg="$msg step $i has an empty 'Built by' cell;"
    elif [ "$cell" != "$want" ]; then
      msg="$msg step $i is built by '$cell', expected '$want';"
    fi
  done <<<"$rows"
  if [ -n "$msg" ]; then
    note_fail "(e) order of work:$msg"
  else
    pass "(e) 14 step rows with the 14 feature ids in order and a 'Built by' column"
  fi
fi

# (f) Owner decision 2.
decisions=$(awk '/^## Owner decisions/ {on=1; next} on && /^## / {exit} on {print}' "$DESIGN")
row2=$(grep -m1 -E '^\| 2 \|' <<<"$decisions" || true)
if grep -q 'path and digest' <<<"$row2" && grep -q 'pins the new digest' <<<"$row2"; then
  pass "(f) owner decision 2 records the pin by path and digest"
else
  note_fail "(f) owner decision 2 must say 'path and digest' and 'pins the new digest'"
fi

# (g) Relative markdown links.
broken=""
dir=$(dirname "$DESIGN")
while IFS= read -r link; do
  target="${link#\](}"
  target="${target%)}"
  target="${target%%#*}"
  case "$target" in
    "" | http://* | https://* | mailto:*) continue ;;
  esac
  [ -e "$dir/$target" ] || broken="$broken $target"
done < <(grep -oE '\]\([^)]*\)' "$DESIGN")
if [ -n "$broken" ]; then
  note_fail "(g) relative links that do not resolve:$broken"
else
  pass "(g) every relative link in the design resolves"
fi

# (h) The ctl docs README.
if [ ! -f "$README" ]; then
  note_fail "(h) missing ctl/docs/README.md"
else
  listed=$(grep -F '](technical/control-flow-design.md)' "$README" |
    awk -F'|' '{ c = $(NF-1); sub(/^ +/, "", c); if (c ~ /^adopted/) print "yes" }' | head -1)
  if [ "$listed" != "yes" ]; then
    note_fail "(h) ctl/docs/README.md does not list technical/control-flow-design.md as adopted"
  elif grep 'control-flow-problem-definition.md' "$README" | grep -q 'no design decided'; then
    note_fail "(h) the problem-definition row still says 'no design decided'"
  else
    pass "(h) README lists the design as adopted and the problem-definition row names no 'no design decided'"
  fi
fi

exit "$fail"
