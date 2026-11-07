#!/usr/bin/env bash
# Produce the native typical-profile real run's inputs and run it on a developer host
# (feature melt-native-typical-real-run-on-host; melt/docs/design/deploy.md, "The typical app profile on the
# native provider").
#
#   melt/scripts/native-real-env.sh build [OUT]   write the spec, the integrations, the images, the secrets,
#                                                 the volume registry and the queue PKI under OUT, and print
#                                                 the env lines for them
#   melt/scripts/native-real-env.sh run [OUT]     record the native-service profile run under OUT/evidence
#                                                 when none is there (crates/fastenv/tests/
#                                                 native_service_profile.rs), build, start the registry
#                                                 stand-in, empty the volume registry, and run
#                                                 tests/native_typical_real.rs with --nocapture; stop the
#                                                 registry when it ends
#   melt/scripts/native-real-env.sh snapshot [OUT] the same inputs and registry, then run
#                                                 tests/native_snapshot_real.rs: the native snapshot, restore
#                                                 and backup check against testpg through a real CCSD broker
#                                                 (feature melt-native-snapshot-grant-tier-run)
#
# OUT defaults to $HOME/tmp/mnr. Keep it short: OUT/registry.sock is a unix socket address. The host needs
# docker (to pull the pinned public images and export them), openssl, python3, a delegated cgroup v2 subtree,
# and a fastenv-ns the host grant covers, named in FASTENV_THROWAWAY_NS (default: the installed
# /usr/local/libexec/fastenv/fastenv-ns). Nothing here needs root, and nothing it writes is committed.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd -P)"
melt="$(dirname "$here")"
cmd="${1:-}"
out="${2:-$HOME/tmp/mnr}"
mkdir -p "$out"
out="$(cd "$out" && pwd -P)"
fixture="$melt/crates/melt-cli/tests/fixtures/native/typical-app.yaml"

build() {
  python3 -I "$here/native_real_env.py" build "$out" "$fixture"
}

# Record the profile run when there is none, or when the launcher is newer than it, build, empty the volume
# registry and start the registry stand-in. The caller then runs one test.
prepare() {
  export FASTENV_THROWAWAY_NS="${FASTENV_THROWAWAY_NS:-/usr/local/libexec/fastenv/fastenv-ns}"
  export FASTENV_THROWAWAY_PARENT="${FASTENV_THROWAWAY_PARENT:-$HOME/tmp/ft}"
  # The server advertises native-service only from a recorded passing run with this same fastenv-ns. A run
  # recorded before the launcher was reinstalled names another launcher, and the server refuses it.
  stale=yes
  for ev in "$out"/evidence/*-native-service.native.json; do
    if [ -f "$ev" ] && [ ! "$ev" -ot "$FASTENV_THROWAWAY_NS" ]; then stale=no; fi
  done
  if [ "$stale" = yes ]; then
    rm -f "$out"/evidence/*-native-service.native.json
    (cd "$melt/.." && FASTENV_PROFILE_EVIDENCE_DIR="$out/evidence" cargo test -p fastenv \
      --test native_service_profile -- --nocapture --test-threads 1)
  fi
  build >"$out/env.txt"
  cat "$out/env.txt"
  python3 -I "$here/native_real_env.py" reset-volumes "$out"
  python3 -I "$here/native_real_env.py" serve-registry "$out" >"$out/registry.log" 2>&1 &
  registry=$!
  trap 'kill "$registry" 2>/dev/null || true' EXIT
  for _ in $(seq 50); do [ -S "$out/registry.sock" ] && break; sleep 0.1; done
  [ -S "$out/registry.sock" ] || { echo "the registry stand-in did not start: $(cat "$out/registry.log")" >&2; exit 1; }
  set -a
  # shellcheck disable=SC1090
  . <(grep '^MELT_NATIVE_REAL_' "$out/env.txt")
  set +a
  cd "$melt/.."
}

case "$cmd" in
  build)
    build
    ;;
  run)
    prepare
    cargo test -p melt-cli --test native_typical_real -- --nocapture --test-threads 1
    ;;
  snapshot)
    prepare
    cargo test -p melt-cli --test native_snapshot_real -- --nocapture --test-threads 1
    ;;
  *)
    echo "usage: $0 build|run|snapshot [OUT]" >&2
    exit 2
    ;;
esac
