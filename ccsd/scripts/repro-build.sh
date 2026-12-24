#!/usr/bin/env bash
# Reproducible ccsd and melt release build and proof (features ccsd-m5-reproducible-artifacts
# and ccsd-release-artifacts-cover-the-melt-program, ADR 0028). Builds every ccsd binary and
# the melt program, which contains them, twice from a copy of the tracked tree in two
# different directories, compares sha256, then writes the two SBOMs and a signed manifest.
#
#   ccsd/scripts/repro-build.sh OUT_DIR [KEY_FILE]
#   ccsd/scripts/repro-build.sh --selftest    the feature check on fixture text, no build
#
# OUT_DIR gets the release set (binaries, melt, ccsd.cdx.json, melt.cdx.json, MANIFEST,
# MANIFEST.sig) and repro.txt, the digest comparison and the release tag values. No root.
# Needs git, cargo, tar, sha256sum.
# MELT_RELEASE_TAG and MELT_RELEASE_COMMIT are compiled into melt. Both builds get the
# caller's values, or neither variable when the caller sets none.
# CCSD_REPRO_TEST_EMBED=path|time|tag is the defeat switch: it leaves a build path or a
# timestamp in the binaries, or gives the second build another MELT_RELEASE_TAG, so the
# check must fail.
set -euo pipefail

# Reads `cargo tree --format '{p}|{f}'` text. Every feature of these two crates is a test
# switch, so a release build has none. Fails and names each one it finds, and fails when the
# text does not hold both crates, because it then shows nothing about them.
feature_check() {
  awk -F'|' '
    /^ccsd-(core|audit) / {
      split($1, p, " "); seen[p[1]] = 1
      f = $2; sub(/ *\(\*\)$/, "", f)
      n = split(f, list, ",")
      for (i = 1; i <= n; i++) if (list[i] != "") {
        bad = 1; print "repro-build: refused: " p[1] " would be built with the feature " list[i]
      }
    }
    END {
      if (!("ccsd-core" in seen)) { bad = 1; print "repro-build: refused: no ccsd-core in the cargo tree text" }
      if (!("ccsd-audit" in seen)) { bad = 1; print "repro-build: refused: no ccsd-audit in the cargo tree text" }
      exit bad
    }'
}

selftest() {
  local core='ccsd-core v0.1.0 (/src/ccsd/crates/core)' audit='ccsd-audit v0.1.0 (/src/ccsd/crates/audit)'
  local ring='ring v0.17.14|alloc,default' bad=0
  expect() { # expect pass|NAME TEXT: the check passes, or fails and names NAME
    local got status=0
    got=$(printf '%s\n' "$2" | feature_check) || status=$?
    if [ "$1" = pass ]; then
      if [ "$status" != 0 ]; then echo "selftest: refused a tree with no feature: $got" >&2; bad=1; fi
    elif [ "$status" = 0 ] || [[ "$got" != *"$1"* ]]; then
      echo "selftest: wanted a refusal that names $1, got status $status: $got" >&2; bad=1
    fi
  }
  expect pass "$ring"$'\n'"$core|"$'\n'"$audit|"$'\n'"$core| (*)"
  expect test-defeat-skip-install-check "$core|test-defeat-skip-install-check"$'\n'"$audit|"
  expect test-software-seal "$core|"$'\n'"$audit|"$'\n'"$core|test-journal-bounds,test-software-seal (*)"
  expect test-defeat-audit "$core|"$'\n'"$audit|test-defeat-audit"
  expect 'no ccsd-core' "$audit|"
  expect 'no ccsd-audit' "$core|"
  [ "$bad" = 0 ] || return 1
  echo "repro-build selftest: ok"
}

if [ "${1:-}" = --selftest ]; then selftest; exit; fi

out=${1:?usage: repro-build.sh OUT_DIR [KEY_FILE] | --selftest}
key=${2:-}
root=$(git rev-parse --show-toplevel)
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/ccsd-repro.XXXXXX")
trap 'rm -rf "$work"' EXIT

# The features the build below resolves: the same two packages, no dev-dependency.
(cd "$root" && cargo tree -p ccsd-core -p melt-cli --locked -e normal,build --prefix none --format '{p}|{f}') >"$work/features.txt"
feature_check <"$work/features.txt" >&2

epoch=$(git -C "$root" log -1 --format=%ct HEAD)
# The release set is melt and every [[bin]] of ccsd-core that builds without a cargo feature. A bin with
# required-features (the identity gateway test fixture) is not built by `--bins` here and is not shipped.
bins=$(awk '/^\[\[bin\]\]/ {inbin = 1; name = ""; next} /^\[/ {inbin = 0}
  inbin && /^name = / {gsub(/name = "|"/, ""); name = $0; list[++n] = name}
  inbin && /^required-features/ {skip[name] = 1}
  END {for (i = 1; i <= n; i++) if (!(list[i] in skip)) print list[i]}' "$root/ccsd/crates/core/Cargo.toml")
bins="$bins melt"

build() { # build NAME [VAR=VALUE]: copy the tracked tree to $work/NAME/src and build there
  local src="$work/$1/src" cargo_home=${CARGO_HOME:-$HOME/.cargo}
  mkdir -p "$src"
  (cd "$root" && git ls-files -z | tar --null -T - -cf -) | tar -xf - -C "$src"
  local flags="--remap-path-prefix=$src=/build --remap-path-prefix=$cargo_home=/cargo"
  # defeat: the build directory is written into every binary (an rpath, as a leaked path would be)
  if [ "${CCSD_REPRO_TEST_EMBED:-}" = path ]; then flags="$flags -C link-arg=-Wl,-rpath,$src/lib"; fi
  (cd "$src" && env -u RUSTC_WRAPPER -u CARGO_BUILD_RUSTC_WRAPPER \
    RUSTFLAGS="$flags -C debuginfo=0 -C strip=symbols" SOURCE_DATE_EPOCH="$epoch" \
    CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$work/$1/target" "${@:2}" \
    cargo build --release --locked -p ccsd-core -p melt-cli --bins >&2)
  if [ "${CCSD_REPRO_TEST_EMBED:-}" = time ]; then # defeat: a timestamp in each binary
    for b in $bins; do date +%s%N >>"$work/$1/target/release/$b"; done
  fi
}

build one
if [ "${CCSD_REPRO_TEST_EMBED:-}" = tag ]; then # defeat: another release tag in the second build
  build two "MELT_RELEASE_TAG=${MELT_RELEASE_TAG-}-defeat"
else
  build two
fi
# What `melt --version` says for an unset variable (melt/crates/melt-cli/src/main.rs).
{
  echo "MELT_RELEASE_TAG ${MELT_RELEASE_TAG-untagged}"
  echo "MELT_RELEASE_COMMIT ${MELT_RELEASE_COMMIT-unknown commit}"
} >"$out/repro.txt"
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
closure() { # closure PACKAGE: its normal and build dependencies, one `name version` line each
  (cd "$root" && cargo tree -p "$1" --locked -e normal,build --prefix none --format '{p}' | awk '{print $1, $2}' | sort -u)
}
closure ccsd-core >"$work/ccsd.txt"
closure melt-cli >"$work/melt.txt"
melt_version=$(awk '$1 == "melt-cli" {print substr($2, 2)}' "$work/melt.txt")
"$ctl" artifacts sbom --lock "$root/Cargo.lock" --packages "$work/ccsd.txt" --out "$out/ccsd.cdx.json"
"$ctl" artifacts sbom --lock "$root/Cargo.lock" --packages "$work/melt.txt" \
  --name melt --version "$melt_version" --out "$out/melt.cdx.json"
if [ -n "$key" ]; then
  "$ctl" artifacts sign --dir "$out" --key "$key"
fi
