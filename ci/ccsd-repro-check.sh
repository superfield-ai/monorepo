#!/usr/bin/env bash
# The ccsd reproducibility policy hook (ADR 0028): build the ccsd binaries twice in two
# directories, sign the set with a throwaway key and verify it. Fails if any binary
# differs between the builds or the verifier refuses the genuine set. Slow (two release
# builds), so it is run by hand and before a hardened release, not in the fast gate.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
d=$(mktemp -d "${TMPDIR:-/tmp}/ccsd-repro-check.XXXXXX")
trap 'rm -rf "$d"' EXIT
bash "$root/ccsd/scripts/repro-build.sh" "$d/rel"
ctl="$d/rel/ccsd-ctl"
public=$("$ctl" release-key create "$d/key" | sed 's/^public_key //')
"$ctl" artifacts sign --dir "$d/rel" --key "$d/key"
"$ctl" verify-artifacts --dir "$d/rel" --public-key "$public"
