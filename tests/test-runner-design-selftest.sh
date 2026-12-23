#!/usr/bin/env bash
# tests/test-runner-design-selftest.sh — the defeat runs of scripts/check-test-runner-design.py
# (symbol-aware-test-runner-design).
#
#   bash tests/test-runner-design-selftest.sh [DIR]    DIR holds the two documents (default: docs/technical)
#
# Each case changes one thing in a copy of docs/technical/test-runner-design.md and docs/technical/symbol-replay.md. The
# checker must pass on the unchanged copy and must name the change in every other one. It reads files and git history
# only. Wired into scripts/ci-gates.sh.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DOCS=${1:-$ROOT/docs/technical}
mkdir -p "$HOME/tmp"
T=$(mktemp -d "$HOME/tmp/runner-design-selftest.XXXXXX")
trap 'rm -rf "$T"' EXIT
failures=0

# <name> <file> <python re.sub pattern> <replacement> <the words the checker must print>
defeat() {
  local out
  cp "$DOCS/test-runner-design.md" "$DOCS/symbol-replay.md" "$T/"
  python3 - "$T/$2" "$3" "$4" <<'PY'
import re, sys
path, pattern, to = sys.argv[1:]
text = open(path, encoding="utf-8").read()
new, n = re.subn(pattern, to, text, count=1, flags=re.M)
if n != 1 or new == text:
    sys.exit(f"the change did not apply: {pattern} in {path}")
open(path, "w", encoding="utf-8").write(new)
PY
  if out=$(python3 "$ROOT/scripts/check-test-runner-design.py" --docs "$T" 2>&1); then
    printf 'FAIL  %s: the checker passed\n' "$1"
    failures=$((failures + 1))
  elif ! grep -qF -- "$5" <<<"$out"; then
    printf 'FAIL  %s: the checker did not say "%s"\n%s\n' "$1" "$5" "$out"
    failures=$((failures + 1))
  else
    printf 'PASS  %s\n' "$1"
  fi
}

python3 "$ROOT/scripts/check-test-runner-design.py" --docs "$DOCS" || {
  echo "test-runner-design-selftest: the checker fails on the unchanged documents" >&2
  exit 1
}
D=test-runner-design.md
S=symbol-replay.md
defeat "one replay row removed" $S '^\| `[0-9a-f]{40}` .*\n' '' 'rows for the merge'
defeat "one replay row doubled" $S '^(\| `[0-9a-f]{40}` .*\n)' '\1\1' 'has 2 rows for the merge'
defeat "another sha in a row" $S '^\| `[0-9a-f]{40}`' "| \`$(printf '0%.0s' {1..40})\`" 'is not one of the'
defeat "the summary's fallback rate" $S '^(\| Fallback rate +\| +)[0-9.]+%' '\g<1>1.2%' 'the summary says Fallback rate = 1.2%'
defeat "the summary's error count" $S '^(\| Error +\| +)[0-9]+' '\g<1>77' 'the summary says Error = 77'
defeat "a count per reason" $S '^(\| (?:fallback|error) +\| .*\| +)[0-9]+ \|$' '\g<1>99 |' 'the reasons say 99'
defeat "a row with no reason" $S '^(\| `[0-9a-f]{40}` .*\| fallback .*\| )`[^`]*` *\|$' '\1none |' 'needs a cause and a reason'
defeat "a row with no time" $S '^(\| `[0-9a-f]{40}` .*\| +)[0-9]+\.[0-9]( \|)' '\1-\2' "the time is '-'"
defeat "another fallback rate in the design" $D '(fallback rate is \**)[0-9.]+%' '\g<1>1.2%' 'quotes the fallback rate 1.2%'
defeat "a reuse row with no declared input" $D '^(\| [^|]+\| reuse +\| )[^|]+\|' '\1 |' 'is reused and names no declared input'
defeat "another decision" $D '^(\| [^|]+\| )reuse ' '\1maybe ' 'not run or reuse'
defeat "an input removed" $D '^\| Doctest .*\n' '' "no row for 'Doctest'"
defeat "a feature removed" $D '^\| `host-builds-use-kache` .*\n' '' "no row for 'host-builds-use-kache'"
defeat "a verdict that is none" $D '^(\| Coverage-based selection +\| )[a-z]+' '\1maybe' "the verdict for 'Coverage-based selection'"
defeat "a defeat run dropped" $D '^Defeat run: .*\n' '' "0 'Defeat run:' lines"
defeat "a slice with no criterion" $D '^Acceptance criteria:$' 'Criteria:' 'has no acceptance criterion'
defeat "the evidence rule dropped" $D 'writes no proof and counts as no evidence' 'is fine' 'does not say: A run narrowed'
defeat "an empty section" $D '(?s)^## Artifact sharing\n.*?(?=^## )' '## Artifact sharing\n\n' "no section 'Artifact sharing'"

if [ "$failures" -ne 0 ]; then
  echo "test-runner-design-selftest: $failures case(s) failed" >&2
  exit 1
fi
echo "test-runner-design-selftest: ok"
