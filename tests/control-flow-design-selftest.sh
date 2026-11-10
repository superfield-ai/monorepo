#!/usr/bin/env bash
# tests/control-flow-design-selftest.sh — executed test for
# scripts/check-control-flow-design.sh (feature control-flow-design-doc-merge).
#
# Copies the design, the ctl docs, and every file that cites the design into a
# temp tree for each case. Proves the live tree passes and each defeat fails
# with its own FAIL line: design deleted, status without 'built', heading put
# back to 'What the code does today', one 'Built by' cell emptied, two step ids
# swapped, a 15th row added, decision 2 reverted, the README row removed, and a
# relative link pointed at a missing file.
#
# No git: the temp tree is a plain copy. Wired into scripts/ci-gates.sh.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/check-control-flow-design.sh"
DESIGN_REL="ctl/docs/technical/control-flow-design.md"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

failures=0

# The files that name the design, so the check's citation guard sees them.
CITES="$(cd "$ROOT" && grep -rlI --exclude-dir=target --exclude-dir=node_modules --exclude-dir=.git \
  'control-flow-design\.md' crates ctl/crates ctl/workctl ctl/docs melt/crates melt/docs scripts docs 2>/dev/null | sort -u)"

# run_case <name> <expected: pass|fail> <file under the tree> <python snippet on t> [required output regex]
# The snippet rewrites the text `t`. A snippet that changes nothing is an error.
run_case() {
  local name="$1" expected="$2" file="$3" snippet="$4" want="${5:-}"
  local tree="$TMP/$name"
  mkdir -p "$tree"
  (cd "$ROOT" && cp -a --parents ctl/docs "$tree" && while IFS= read -r f; do
    case "$f" in ctl/docs/*) ;; *) cp -a --parents "$f" "$tree" ;; esac
  done <<<"$CITES")
  if [ "$file" = "DELETE" ]; then
    rm -f "$tree/$DESIGN_REL"
  elif [ -n "$file" ]; then
    python3 - "$tree/$file" "$snippet" <<'PY'
import re, sys
path, snippet = sys.argv[1:3]
text = open(path).read()
scope = {"t": text, "re": re}
exec(snippet, scope)
if scope["t"] == text:
    sys.exit(f"mutation did not change {path}: {snippet!r}")
open(path, "w").write(scope["t"])
PY
  fi
  local out status=0
  out=$(bash "$SCRIPT" "$tree" 2>&1) || status=$?
  local got=pass
  [ "$status" -ne 0 ] && got=fail
  if [ "$got" != "$expected" ]; then
    printf 'FAIL  %s: expected %s, got %s\n%s\n' "$name" "$expected" "$got" "$out"
    failures=$((failures + 1))
    return
  fi
  if [ -n "$want" ] && ! grep -qE "$want" <<<"$out"; then
    printf 'FAIL  %s: output lacks /%s/\n%s\n' "$name" "$want" "$out"
    failures=$((failures + 1))
    return
  fi
  printf 'PASS  %s (%s)\n' "$name" "$expected"
}

D="$DESIGN_REL"
run_case live pass "" "" ""
run_case design-deleted fail DELETE "" '^FAIL  design missing'
run_case status-without-built fail "$D" \
  "t = re.sub(r'(?s)^\*\*Status:.*?\n\n', '**Status: adopted 2026-11-10.** The owner settled the four decisions.\n\n', t, count=1, flags=re.M)" \
  '^FAIL  \(c\) status must say adopted and built'
run_case heading-reverted fail "$D" \
  "t = t.replace('## What the code did before the control-flow group', '## What the code does today', 1)" \
  "^FAIL  \(d\) the findings heading reads 'What the code does today'"
run_case built-by-cell-emptied fail "$D" \
  "t = re.sub(r'(^\| 3 \|.*\| )\`ctl-refuse-unconfined-run-step\`( \|)\$', r'\1\2', t, count=1, flags=re.M)" \
  "^FAIL  \(e\) order of work:.* step 3 has an empty 'Built by' cell"
run_case step-ids-swapped fail "$D" \
  "a, b = 'ctl-flow-docs-match-code', 'ctl-flow-delete-dead-engines-and-rename-traits'
t = re.sub(r'(^\| 1 \|.*\| )\`'+a+r'\`( \|)\$', r'\1\`'+b+r'\`\2', t, count=1, flags=re.M)
t = re.sub(r'(^\| 2 \|.*\| )\`'+b+r'\`( \|)\$', r'\1\`'+a+r'\`\2', t, count=1, flags=re.M)" \
  "^FAIL  \(e\) order of work:.* step 1 is built by 'ctl-flow-delete-dead-engines-and-rename-traits'"
run_case fifteenth-row fail "$D" \
  "t = re.sub(r'(^\| 14 \|.*\n)', r'\1| 15 | An extra step | 14 | \`extra-feature\` |\n', t, count=1, flags=re.M)" \
  '^FAIL  \(e\) the order-of-work table has 15 step rows, expected 14'
run_case decision-2-reverted fail "$D" \
  "t = re.sub(r'(^\| 2 \|[^\n]*?\| )The flow file pinned by path and digest in flowd.s policy\. A change takes effect when an operator pins the new digest', r\"\1Trunk's file, no operator re-pin\", t, count=1, flags=re.M)" \
  '^FAIL  \(f\) owner decision 2 must say'
run_case readme-row-removed fail ctl/docs/README.md \
  "t = re.sub(r'^\| Control flow design:[^\n]*\n', '', t, count=1, flags=re.M)" \
  '^FAIL  \(h\) ctl/docs/README.md does not list'
run_case readme-says-no-design fail ctl/docs/README.md \
  "t = t.replace('the design is [\`technical/control-flow-design.md\`](technical/control-flow-design.md) |', 'no design decided |', 1)" \
  "^FAIL  \(h\) the problem-definition row still says 'no design decided'"
run_case broken-link fail "$D" \
  "t = t.replace('](flowd.md)', '](no-such-file.md)', 1)" \
  '^FAIL  \(g\) relative links that do not resolve: no-such-file.md'

if [ "$failures" -ne 0 ]; then
  echo "control-flow-design-selftest: $failures case(s) failed" >&2
  exit 1
fi
echo "control-flow-design-selftest: all cases passed"
