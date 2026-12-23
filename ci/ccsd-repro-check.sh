#!/usr/bin/env bash
# The ccsd reproducibility policy hook (ADR 0028): build the ccsd binaries and the melt
# program twice in two directories, sign the set with a throwaway key and verify it with
# ccsd-ctl and with the set's own melt. Fails if any binary differs between the builds, the
# melt SBOM does not hold melt's whole closure, or a verifier refuses the genuine set. Slow
# (two release builds), so it is not in the fast gate. The opt-in advisory lane
# `scripts/ci-gates.sh ccsd-evidence` runs it with ccsd/scripts/m5-suite.sh
# (ccsd/docs/CI.md, "M5 release evidence lane").
set -euo pipefail
root=$(git rev-parse --show-toplevel)
d=$(mktemp -d "${TMPDIR:-/tmp}/ccsd-repro-check.XXXXXX")
trap 'rm -rf "$d"' EXIT
fail() { echo "ccsd-repro-check: $*" >&2; exit 1; }

bash "$root/ccsd/scripts/repro-build.sh" "$d/rel"
# The comparison record describes the set. It is no file of the set.
mv "$d/rel/repro.txt" "$d/repro.txt"

for b in melt ccsd ccsd-pg-broker ccsd-monitor ccsd-proxy ccsd-provider-broker ccsd-mcp \
  ccsd-seal-service ccsd-ctl ccsd-approver; do
  grep -Eq "^match +[0-9a-f]{64} $b\$" "$d/repro.txt" || fail "repro.txt has no match line for $b"
done
tag=${MELT_RELEASE_TAG-untagged} commit=${MELT_RELEASE_COMMIT-unknown commit}
grep -Fxq "MELT_RELEASE_TAG $tag" "$d/repro.txt" || fail "repro.txt does not record the release tag $tag"
grep -Fxq "MELT_RELEASE_COMMIT $commit" "$d/repro.txt" || fail "repro.txt does not record the release commit $commit"
version=$("$d/rel/melt" --version)
[ "$version" = "melt $tag ($commit)" ] || fail "melt --version says '$version', repro.txt says $tag ($commit)"

# The melt SBOM against melt's closure, listed here again and not taken from the build script.
for f in melt melt.cdx.json; do [ -f "$d/rel/$f" ] || fail "the set has no $f"; done
(cd "$root" && cargo tree -p melt-cli --locked -e normal,build --prefix none --format '{p}') |
  awk '{print $1, $2}' | sort -u >"$d/melt.txt"
for p in ccsd-core ccsd-audit; do grep -q "^$p " "$d/melt.txt" || fail "the melt package list has no $p"; done
want=$(wc -l <"$d/melt.txt")
got=$(python3 -c 'import json, sys; print(len(json.load(open(sys.argv[1]))["components"]))' "$d/rel/melt.cdx.json")
[ "$got" -eq "$want" ] || fail "melt.cdx.json has $got components, the melt-cli package list has $want"
echo "melt.cdx.json holds the $got packages of melt-cli"

ctl="$d/rel/ccsd-ctl"
public=$("$ctl" release-key create "$d/key" | sed 's/^public_key //')
"$ctl" artifacts sign --dir "$d/rel" --key "$d/key"
verified() { # verified PROGRAM...: that program's verify-artifacts accepts the 12 files
  local said
  said=$("$@" verify-artifacts --dir "$d/rel" --public-key "$public") || fail "${*##*/} refused the genuine set"
  echo "${*##*/} verify-artifacts: $said"
  [ "$said" = "verified 12 files" ] || fail "wanted 'verified 12 files'"
}
verified "$ctl"
verified "$d/rel/melt" cred ctl
