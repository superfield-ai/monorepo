#!/usr/bin/env bash
# check-melt-multi-host-direction.sh — Assert that Melt's three records of its
# multi-host direction agree (feature melt-deploy-multi-host-direction).
#
#   melt/docs/decisions.md            has the entry headed
#       "## 2026-11-04: Melt stays single-host; separate-host frontends are the direction"
#       whose body holds lines starting "Choice:", "Alternatives:",
#       "Recommendation:" and "Owner decision:", in that order.
#   melt/docs/design/deploy.md        its "Limits" section has a bullet that
#       says "single host", cites 2026-11-04, and does not say "need more than this".
#   melt/docs/blueprint/conformance.yaml  the ENV-C-021 entry is status pending
#       and its note says "stays pending by decision 2026-11-04".
#
# Usage: check-melt-multi-host-direction.sh [ROOT]   (ROOT defaults to the repo root)
# Every failure names the file. Exits non-zero on any failure.

set -euo pipefail

ROOT="${1:-$(cd "$(dirname "$0")/.." && pwd)}"
DECISIONS="melt/docs/decisions.md"
DEPLOY="melt/docs/design/deploy.md"
LEDGER="melt/docs/blueprint/conformance.yaml"
HEADING='## 2026-11-04: Melt stays single-host; separate-host frontends are the direction'

fail=0
err() {
  printf 'check-melt-multi-host-direction: %s: %s\n' "$1" "$2" >&2
  fail=1
}

# 1. decisions.md entry with its four labelled lines, in order.
if [ ! -f "$ROOT/$DECISIONS" ]; then
  err "$DECISIONS" "file missing"
else
  missing=$(awk -v h="$HEADING" '
    $0 == h { inside = 1; found = 1; next }
    inside && /^## / { inside = 0 }
    inside {
      if (want == 0 && index($0, "Choice:") == 1) want = 1
      else if (want == 1 && index($0, "Alternatives:") == 1) want = 2
      else if (want == 2 && index($0, "Recommendation:") == 1) want = 3
      else if (want == 3 && index($0, "Owner decision:") == 1) want = 4
    }
    END {
      if (!found) { print "no heading"; exit }
      labels[0] = "Choice:"; labels[1] = "Alternatives:"; labels[2] = "Recommendation:"; labels[3] = "Owner decision:"
      if (want < 4) print "no line starting \"" labels[want] "\" (in order) under the heading"
    }' "$ROOT/$DECISIONS")
  if [ "$missing" = "no heading" ]; then
    err "$DECISIONS" "no heading '$HEADING'"
  elif [ -n "$missing" ]; then
    err "$DECISIONS" "$missing"
  fi
fi

# 2. deploy.md Limits: the single-host bullet cites the decision.
if [ ! -f "$ROOT/$DEPLOY" ]; then
  err "$DEPLOY" "file missing"
else
  limits=$(awk '/^## Limits$/ { inside = 1; next } inside && /^## / { inside = 0 } inside' "$ROOT/$DEPLOY")
  if [ -z "$limits" ]; then
    err "$DEPLOY" "no '## Limits' section"
  else
    bullet=$(printf '%s\n' "$limits" | grep -i -- '^- .*single host' | head -n 1 || true)
    if [ -z "$bullet" ]; then
      err "$DEPLOY" "Limits has no 'single host' bullet"
    else
      case "$bullet" in
      *2026-11-04*) ;;
      *) err "$DEPLOY" "the Limits 'single host' bullet does not cite 2026-11-04" ;;
      esac
    fi
    if printf '%s\n' "$limits" | grep -qF 'need more than this'; then
      err "$DEPLOY" "Limits still says 'need more than this'"
    fi
  fi
fi

# 3. ENV-C-021 stays pending by the decision.
if [ ! -f "$ROOT/$LEDGER" ]; then
  err "$LEDGER" "file missing"
else
  entry=$(grep -F 'id: ENV-C-021,' "$ROOT/$LEDGER" || true)
  if [ -z "$entry" ]; then
    err "$LEDGER" "no ENV-C-021 entry"
  else
    case "$entry" in
    *"status: pending,"*) ;;
    *) err "$LEDGER" "ENV-C-021 is not status pending" ;;
    esac
    case "$entry" in
    *"stays pending by decision 2026-11-04"*) ;;
    *) err "$LEDGER" "ENV-C-021 note lacks 'stays pending by decision 2026-11-04'" ;;
    esac
  fi
fi

if [ "$fail" -ne 0 ]; then
  exit 1
fi
echo "check-melt-multi-host-direction: ok (decisions.md, deploy.md Limits and ENV-C-021 agree)"
