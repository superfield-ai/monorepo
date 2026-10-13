#!/usr/bin/env bash
# otlp-proto.sh — anomaly's OTLP message types come from pinned .proto files.
#
#   anomaly/scripts/otlp-proto.sh generate   Regenerate src/proto/*.rs from proto/ with prost-build.
#                                            Then rewrite proto/SHA256SUMS. Needs protoc and the crates.io registry.
#   anomaly/scripts/otlp-proto.sh verify     Regenerate into a temporary directory. Fail when the result differs
#                                            from the committed files. Needs protoc and the crates.io registry.
#   anomaly/scripts/otlp-proto.sh check      Fail when a vendored proto or a generated file differs from its pin,
#                                            or when a file is not pinned. Reads files only. ci-gates.sh runs it.
#
# The generator is anomaly/tools/gen-otlp-proto. It is its own cargo workspace, so prost-build stays out of the
# monorepo's Cargo.lock. proto/SOURCE names the upstream commit the protos were copied from.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CRATE="$ROOT/anomaly/crates/anomaly"
GEN="$ROOT/anomaly/tools/gen-otlp-proto/Cargo.toml"
SUMS="proto/SHA256SUMS"

pinned_files() {
  (cd "$CRATE" && find proto -name '*.proto' && find src/proto -name '*.rs') | LC_ALL=C sort
}

run_generator() {
  CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}/gen-otlp-proto" \
    cargo run -q --locked --manifest-path "$GEN" -- "$CRATE" "$1"
}

case "${1:-}" in
generate)
  rm -f "$CRATE"/src/proto/*.rs
  run_generator "$CRATE/src/proto"
  (cd "$CRATE" && pinned_files | xargs sha256sum >"$SUMS")
  echo "wrote $CRATE/src/proto and $CRATE/$SUMS"
  ;;
verify)
  out="$(mktemp -d)"
  trap 'rm -rf "$out"' EXIT
  run_generator "$out"
  if ! diff -r "$out" "$CRATE/src/proto"; then
    echo "src/proto differs from what prost-build generates. Run: anomaly/scripts/otlp-proto.sh generate" >&2
    exit 1
  fi
  echo "src/proto matches prost-build output"
  ;;
check)
  cd "$CRATE"
  if ! sha256sum --quiet --check "$SUMS"; then
    echo "a vendored proto or a generated file changed by hand. Run: anomaly/scripts/otlp-proto.sh generate" >&2
    exit 1
  fi
  if ! diff <(pinned_files) <(awk '{print $2}' "$SUMS" | LC_ALL=C sort); then
    echo "the files above are not pinned in $SUMS. Run: anomaly/scripts/otlp-proto.sh generate" >&2
    exit 1
  fi
  echo "OTLP protos and generated types match their pins"
  ;;
*)
  echo "usage: anomaly/scripts/otlp-proto.sh generate|verify|check" >&2
  exit 2
  ;;
esac
