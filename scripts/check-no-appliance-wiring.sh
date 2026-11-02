#!/usr/bin/env bash
# check-no-appliance-wiring.sh — fail when CI, the scripts, the compose file, the workspace manifests or
# .forgectl.yaml name the removed `superfield` binary or an sf-* appliance crate (sf-remove-appliance-crates).
# The crates are gone (docs/engineering-strategy.md section 3, "The `sf-*` appliance crates are deprecated").
# A name left behind is dead wiring: a step that cannot run, or a doc that points at nothing.
#
# Usage: check-no-appliance-wiring.sh [root]   (default: the repository root)
# Exits 0 when no wiring names them, 1 otherwise.
set -euo pipefail

root=${1:-$(cd "$(dirname "$0")/.." && pwd)}
cd "$root"

# `superfield-platform`, `superfield-studio`, `~/.cache/superfield` and the like are other things and do not match.
pattern='(-p"?,? ?"?superfield([[:space:]"'"'"']|$))|((release|debug|bin)/superfield([[:space:]"'"'"']|$))|(superfield (noop|migrate|serve|status|restore))|(crates/(superfield|sf-(db|auth|cli|serve|loop|deploy))([^A-Za-z0-9_-]|$))|(\bsf[-_](db|auth|cli|serve|loop|deploy)\b)|(release-build\.sh|release-checksums\.sh|install-selftest)|(superfield-linux)'

targets=()
for t in scripts ci tests .forgectl.yaml Cargo.toml coverage-truth.toml docker-compose.yml docker-compose.replication.yml install.sh; do
  [ -e "$t" ] && targets+=("$t")
done

# This gate and its selftest name the patterns on purpose.
hits=$(grep -rnIE "$pattern" "${targets[@]}" \
  --exclude-dir=node_modules --exclude-dir=target --exclude-dir=.git \
  --exclude=check-no-appliance-wiring.sh --exclude=appliance-removal-selftest.sh || true)

if [ -n "$hits" ]; then
  echo "check-no-appliance-wiring: wiring still names the removed superfield binary or an sf-* appliance crate:" >&2
  printf '%s\n' "$hits" >&2
  exit 1
fi
echo "check-no-appliance-wiring: nothing in scripts, ci, tests, .forgectl.yaml, the compose file or the manifests names the removed appliance crates"
