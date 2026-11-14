#!/usr/bin/env bash
# The TypeScript Studio stays in the tree and runs in no default gate mode (owner decision of 14 November 2026:
# "I wouldn't remove any of these. I would just exclude them from tests and builds"; docs/engineering-strategy.md
# "What CI evidence covers", feature studio-typescript-delete).
#
# The stated list of excluded directories is `excluded` below. The check fails when
#   1. a gate script (scripts/ci-gates.sh or ci/*.sh) has a non-comment line that runs bun, vitest, npm, npx or
#      playwright against studio/server, studio/studio, studio/agent, studio/vamp, or the studio/ package itself, or
#   2. studio/chord-server-rs/Cargo.toml declares the whole studio/ bun package as an edge (`bun = ["superfield-studio"]`),
#      which would select chord-server-rs, and so Platform, for a change under an excluded directory.
#
# The suites still run when asked by name: `cd studio && bun run test` (studio/README.md).
#
#   bash ci/check-studio-ts-excluded.sh            # check this checkout
#   bash ci/check-studio-ts-excluded.sh --selftest # the check passes here and fails on each planted defeat
set -euo pipefail

excluded=(studio/server studio/studio studio/agent studio/vamp)

check() {
  local root=$1 bad=0 f hit
  local files=("$root/scripts/ci-gates.sh")
  for f in "$root"/ci/*.sh; do
    [ "$(basename "$f")" = check-studio-ts-excluded.sh ] || files+=("$f")
  done
  for f in "${files[@]}"; do
    [ -f "$f" ] || continue
    hit=$(grep -nvE '^[[:space:]]*#' "$f" |
      grep -E '(^|[^[:alnum:]_-])(bun|bunx|vitest|npm|npx|playwright)([^[:alnum:]_-]|$)' |
      grep -E "($(IFS='|'; echo "${excluded[*]}")|(cd|--cwd|--prefix)[ =]+\.?/?studio(/?[ \"';)&]|/?\$)|studio/package\.json)" || true)
    if [ -n "$hit" ]; then
      echo "studio exclusion check: $f runs a TypeScript Studio suite, excluded from every default gate (owner decision, 14 November 2026):" >&2
      echo "$hit" >&2
      bad=1
    fi
  done
  if grep -qE '^bun[[:space:]]*=.*"superfield-studio"' "$root/studio/chord-server-rs/Cargo.toml"; then
    echo "studio exclusion check: studio/chord-server-rs/Cargo.toml declares bun = [\"superfield-studio\"]: a change under ${excluded[*]} would select chord-server-rs. Use reads = [...] for the contract paths." >&2
    bad=1
  fi
  return $bad
}

selftest() {
  local root work
  root=$(cd "$(dirname "$0")/.." && pwd)
  work=$(mktemp -d)
  trap 'rm -rf "$work"' RETURN
  plant() { # a copy of the checked files, then the planted defeat in $2
    rm -rf "$work/t"; mkdir -p "$work/t/scripts" "$work/t/ci" "$work/t/studio/chord-server-rs"
    cp "$root/scripts/ci-gates.sh" "$work/t/scripts/"; cp "$root"/ci/*.sh "$work/t/ci/"
    cp "$root/studio/chord-server-rs/Cargo.toml" "$work/t/studio/chord-server-rs/"
    eval "$2"
  }
  check "$root" 2>/dev/null || { echo "selftest: the checkout fails its own check" >&2; return 1; }
  local n=0 desc cmd
  while IFS='|' read -r desc cmd; do
    plant x "$cmd"
    if check "$work/t" >/dev/null 2>&1; then echo "selftest: defeat not caught: $desc" >&2; return 1; fi
    n=$((n + 1))
  done <<'DEFEATS'
cd studio && bun run test|printf '(cd studio && bun run test)\n' >>"$work/t/scripts/ci-gates.sh"
vitest on studio/server|printf 'bunx vitest run studio/server\n' >>"$work/t/scripts/ci-gates.sh"
bun --cwd studio|printf 'bun --cwd studio test\n' >>"$work/t/ci/select-packages.sh"
bun edge on the whole studio|printf '[package.metadata.ci]\nbun = ["superfield-studio"]\n' >>"$work/t/studio/chord-server-rs/Cargo.toml"
DEFEATS
  plant x 'printf "# cd studio && bun run test is the explicit command\n" >>"$work/t/scripts/ci-gates.sh"'
  check "$work/t" >/dev/null 2>&1 || { echo "selftest: a comment naming the command failed the check" >&2; return 1; }
  echo "studio exclusion check selftest: ok ($n defeats caught)"
}

if [ "${1:-}" = --selftest ]; then
  selftest
else
  root=$(cd "$(dirname "$0")/.." && pwd)
  check "$root"
  echo "studio exclusion check: no gate runs ${excluded[*]}"
fi
