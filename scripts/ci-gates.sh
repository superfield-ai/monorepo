#!/usr/bin/env bash
# The monorepo's gates in one command.
#
#   scripts/ci-gates.sh fast   lints, doc checks, formatting, clippy, cargo check, melt check (default)
#   scripts/ci-gates.sh ci     fast, plus the integration tests (the forgectl CI command)
#   scripts/ci-gates.sh full   fast, plus cargo test for the whole workspace (developer host)
#
# Each step prints its name. The script stops at the first failure and exits
# non-zero. `.forgectl.yaml` sets `ci` as the forgectl CI command. It runs in
# the CI image under the nested_containers capability, so Docker comes from the
# image's own inner dockerd (ci/docker-entrypoint.sh).
#
# `ci` runs `cargo test` for every package under platform/, melt/, ccsd/, and
# anomaly/. Those tests never skip: Postgres comes from melt-runtime's testpg on
# Docker, CCSD and sf are built by cargo inside the run, and Chromium comes from
# CDP_CHROME_BIN. A missing Docker, Postgres, or Chromium is a test failure.
# The older Forge crates (crates/*, wham, studio) are left out of that step on
# purpose. Their database tests return early, or are #[ignore]d, when
# DATABASE_URL, initdb, or a pgvector image is absent, so a green run there
# would not prove they ran. `full` still runs them on a developer host.
# nexum is the exception: ci/nexum-db-tests.sh builds a pgvector database from
# the master seed and runs nexum's database tests against it, with
# NEXUM_REQUIRE_DB=1 so a missing database fails. The tests that need the
# embedding weights are skipped by exact name until nexum-local-model-weights
# lands and CI installs the weights.
# `ci` also runs platform/tests/git_roundtrip.sh, and writes test counts to
# FORGECTL_CI_REPORT through ci/write-test-report.py.
set -euo pipefail

cd "$(dirname "$0")/.."
mode="${1:-fast}"
case "$mode" in fast | ci | full) ;; *)
  echo "usage: scripts/ci-gates.sh [fast|ci|full]" >&2
  exit 2
  ;;
esac

step() { printf '\n== %s\n' "$1"; }

step "product dependency boundaries"
python3 scripts/check-product-deps.py --selftest
python3 scripts/check-product-deps.py

step "licensing policy"
python3 scripts/check-licenses.py --selftest
python3 scripts/check-licenses.py

step "coverage truth"
bash scripts/check-coverage-truth.sh
bash tests/coverage-truth-selftest.sh

step "document format"
bash scripts/check-doc-prettier.sh
bash tests/doc-prettier-coverage-selftest.sh

step "document conformance"
bash scripts/check-doc-conformance.sh
bash tests/doc-conformance-selftest.sh
bash scripts/check-ccsd-design-findings.sh
bash tests/ccsd-design-findings-selftest.sh
bash scripts/check-melt-doc-authority.sh
bash tests/melt-doc-authority-selftest.sh

step "rustfmt"
cargo fmt --all --check

step "clippy"
cargo clippy --workspace --all-targets -- -D warnings

step "cargo check"
cargo check --workspace --all-targets

step "seccomp profile"
# melt-runtime's seccomp allow list is generated from a vendored, hash-pinned copy of moby's default
# profile and a vendored, hash-pinned syscall-number table. A hand edit to the generated file, or to
# either vendored file, fails here. It reads only those files and needs no cargo registry or network.
python3 melt/scripts/gen-seccomp-profile.py --selftest
python3 melt/scripts/gen-seccomp-profile.py --check

step "melt check"
# Melt's own lint (melt/scripts/verify.sh runs it too). Every Melt dependency
# has a line in melt/docs/deps.md, melt/docs/architecture.md names every crate,
# browser and server crates stay apart, no dependency goes unused, and the
# conformance ledger is valid. It reads files only, so it needs no git directory.
(cd melt && cargo run -q -p melt-cli -- check)

if [ "$mode" = "ci" ]; then
  step "integration test packages"
  python3 ci/write-test-report.py --selftest
  mapfile -t packages < <(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, os, sys
meta = json.load(sys.stdin)
root = meta["workspace_root"]
for p in meta["packages"]:
    rel = os.path.relpath(p["manifest_path"], root)
    if rel.split(os.sep)[0] in ("platform", "melt", "ccsd", "anomaly"):
        print(p["name"])
')
  if [ "${#packages[@]}" -eq 0 ]; then
    echo "found no package under platform/, melt/, ccsd/, or anomaly/" >&2
    exit 1
  fi
  printf '%s\n' "${packages[@]}"

  step "container engine"
  # Under forgectl this is the CI image's own inner dockerd (ci/docker-entrypoint.sh).
  # `docker info` exits 0 even when no daemon answers. `docker version` does not.
  if ! docker version --format 'docker server {{.Server.Version}}'; then
    echo "the integration tests need a Docker daemon and none answers. They cannot be skipped." >&2
    exit 1
  fi

  step "test images"
  bash ci/prime-test-images.sh

  step "cargo test"
  # No test is skipped. Do not add a skip without a feature in the plan.
  test_log=$(mktemp)
  trap 'rm -f "$test_log"' EXIT
  pkg_args=()
  for p in "${packages[@]}"; do pkg_args+=(-p "$p"); done
  cargo test --no-fail-fast "${pkg_args[@]}" 2>&1 | tee "$test_log"

  step "nexum database tests"
  # nexum's tests against a database built by the master seed. Its counts join the test report.
  bash ci/nexum-db-tests.sh 2>&1 | tee -a "$test_log"

  step "git round trip"
  bash platform/tests/git_roundtrip.sh

  step "test report"
  python3 ci/write-test-report.py "$test_log"
fi

if [ "$mode" = "full" ]; then
  # Some older Forge crates return early from database tests when DATABASE_URL,
  # initdb, or a pgvector image is absent, and some tests are #[ignore]d. See
  # `ci` above for the set that never skips.
  step "cargo test"
  cargo test --workspace
fi

printf '\nci-gates (%s): OK\n' "$mode"
