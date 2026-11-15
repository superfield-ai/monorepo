#!/usr/bin/env bash
# Reproducible ccsd release build and proof (feature ccsd-m5-reproducible-artifacts,
# ADR 0028). Builds every ccsd binary twice from a copy of the tracked tree in two
# different directories, compares sha256, then writes the SBOM and a signed manifest.
#
#   ccsd/scripts/repro-build.sh OUT_DIR [KEY_FILE]
#
# OUT_DIR gets the release set (binaries, ccsd.cdx.json, MANIFEST, MANIFEST.sig) and
# repro.txt, the digest comparison. No root. Needs git, cargo, tar, sha256sum.
# CCSD_REPRO_TEST_EMBED=path|time is the defeat switch: it leaves a build path or a
# timestamp in the binaries so the check must fail.
set -euo pipefail
out=${1:?usage: repro-build.sh OUT_DIR [KEY_FILE]}
key=${2:-}
root=$(git rev-parse --show-toplevel)
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/ccsd-repro.XXXXXX")
trap 'rm -rf "$work"' EXIT

epoch=$(git -C "$root" log -1 --format=%ct HEAD)
# The release set is every [[bin]] that builds without a cargo feature. A bin with required-features
# (the identity gateway test fixture) is not built by `--bins` here and is not shipped.
bins=$(awk '/^\[\[bin\]\]/ {inbin = 1; name = ""; next} /^\[/ {inbin = 0}
  inbin && /^name = / {gsub(/name = "|"/, ""); name = $0; list[++n] = name}
  inbin && /^required-features/ {skip[name] = 1}
  END {for (i = 1; i <= n; i++) if (!(list[i] in skip)) print list[i]}' "$root/ccsd/crates/core/Cargo.toml")

build() { # build NAME: copy the tracked tree to $work/NAME/src and build there
  local src="$work/$1/src" cargo_home=${CARGO_HOME:-$HOME/.cargo}
  mkdir -p "$src"
  (cd "$root" && git ls-files -z | tar --null -T - -cf -) | tar -xf - -C "$src"
  local flags="--remap-path-prefix=$src=/build --remap-path-prefix=$cargo_home=/cargo"
  # defeat: the build directory is written into every binary (an rpath, as a leaked path would be)
  if [ "${CCSD_REPRO_TEST_EMBED:-}" = path ]; then flags="$flags -C link-arg=-Wl,-rpath,$src/lib"; fi
  (cd "$src" && env -u RUSTC_WRAPPER -u CARGO_BUILD_RUSTC_WRAPPER \
    RUSTFLAGS="$flags -C debuginfo=0 -C strip=symbols" SOURCE_DATE_EPOCH="$epoch" \
    CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$work/$1/target" \
    cargo build --release --locked -p ccsd-core --bins >&2)
  if [ "${CCSD_REPRO_TEST_EMBED:-}" = time ]; then # defeat: a timestamp in each binary
    for b in $bins; do date +%s%N >>"$work/$1/target/release/$b"; done
  fi
}

build one
build two
: >"$out/repro.txt"
fail=0
for b in $bins; do
  a=$(sha256sum "$work/one/target/release/$b" | cut -d' ' -f1)
  c=$(sha256sum "$work/two/target/release/$b" | cut -d' ' -f1)
  if [ "$a" = "$c" ]; then echo "match   $a $b" >>"$out/repro.txt"
  else echo "DIFFER  $b one=$a two=$c" >>"$out/repro.txt"; fail=1; fi
done
cat "$out/repro.txt"
[ "$fail" = 0 ] || { echo "repro-build: the two builds differ" >&2; exit 1; }

for b in $bins; do cp "$work/one/target/release/$b" "$out/$b"; done
ctl="$out/ccsd-ctl"
(cd "$root" && cargo tree -p ccsd-core --locked -e normal,build --prefix none --format '{p}' | sort -u) >"$work/closure.txt"
"$ctl" artifacts sbom --lock "$root/Cargo.lock" --packages "$work/closure.txt" --out "$out/ccsd.cdx.json"
if [ -n "$key" ]; then
  "$ctl" artifacts sign --dir "$out" --key "$key"
fi
