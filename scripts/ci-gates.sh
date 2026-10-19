#!/usr/bin/env bash
# The monorepo's gates in one command.
#
#   scripts/ci-gates.sh fast   lints, dependency audit, doc checks, eval gate selftest, installer selftest, formatting, clippy, cargo check, fastenv manifest gate, melt check (default)
#   scripts/ci-gates.sh docs   fast without rustfmt, clippy, cargo check, and the fastenv manifest gate, plus the tests that read documents
#   scripts/ci-gates.sh ci     fast, plus the integration tests (the forgectl CI command)
#   scripts/ci-gates.sh full   fast, plus cargo test for the whole workspace (developer host)
#
# Each step prints its name. The script stops at the first failure and exits
# non-zero. `.forgectl.yaml` sets `ci` as the forgectl CI command. It runs in
# the CI image as an unprivileged uid under the docker_api capability, so Docker
# comes from forgectl's per-run, policy-checked socket (DOCKER_HOST). Tests that
# need root are skipped by name and listed (ci/not-run-in-ci.tsv).
#
# `ci` runs `cargo test` for every package under platform/, melt/, ccsd/, and
# anomaly/, plus studio/chord-server-rs. chord-server-rs grades the pinned Chord
# contract and its four frozen verdict vectors. It needs no database and has no
# skipped test. Those tests never skip: Postgres comes from melt-runtime's testpg on
# melt's own launcher (root, cgroup v2, no Docker), CCSD and sf are built by cargo
# inside the run, and Chromium comes from CDP_CHROME_BIN. A missing launcher,
# Docker, Postgres, or Chromium is a test failure.
# sharp runs in `ci` with its default features: it is git-backed and needs no
# database. Its postgres feature's tests stay out (sharp-retire-postgres-modules).
# wham's host-side crates (ui-core, wham-core, wham-elements, wham-ui) and the
# cdp-runner unit tests run in `ci`. They need no database and no browser. The
# cdp-runner browser tests (wham/crates/cdp-runner/tests) stay out until Chromium
# is wired into the CI image.
# The older Forge crates (crates/* apart from sharp, the rest of wham, and studio apart from chord-server-rs)
# are left out of `ci` on
# purpose. Their database tests return early, or are #[ignore]d, when
# DATABASE_URL, initdb, or a pgvector image is absent, so a green run there
# would not prove they ran. `full` still runs them on a developer host.
# nexum is the exception: ci/nexum-db-tests.sh builds a pgvector database from
# the master seed and runs nexum's database tests against it, with
# NEXUM_REQUIRE_DB=1 so a missing database fails. No nexum test is skipped: the
# script installs the governed weights into NEXUM_MODEL_DIR (a CI cache) first.
# `ci` also runs platform/tests/git_roundtrip.sh and the `superfield noop`
# smoke, and writes test counts to FORGECTL_CI_REPORT through
# ci/write-test-report.py.
#
# forgectl CI through flowd is the only CI (owner rule 14 October 2026). The
# repository has no GitHub Actions workflow. Every check those workflows ran
# that can run offline is a step here. docs/engineering-strategy.md, "What the
# retired GitHub Actions workflows checked", lists each one and its gaps.
#
# `docs` is the command of the `docs` CI profile in `.forgectl.yaml`. forgectl
# runs it instead of `ci` when every path a branch changes is a document. It
# runs every file check `fast` runs, and melt check. It skips rustfmt, clippy,
# cargo check, and the fastenv manifest gate,
# because no Rust source changed. It also runs the tests whose
# code embeds a document, and fails if that set of readers changes. Its report
# counts the checks it ran plus the tests it executed.
set -euo pipefail

cd "$(dirname "$0")/.."
mode="${1:-fast}"
case "$mode" in fast | docs | ci | full) ;; *)
  echo "usage: scripts/ci-gates.sh [fast|docs|ci|full]" >&2
  exit 2
  ;;
esac

step() { printf '\n== %s\n' "$1"; }

# Every file check runs through `check`, so the docs report counts real checks.
checks=0
check() {
  "$@"
  checks=$((checks + 1))
}

step "product dependency boundaries"
check python3 scripts/check-product-deps.py --selftest
check python3 scripts/check-product-deps.py

step "licensing policy"
check python3 scripts/check-licenses.py --selftest
check python3 scripts/check-licenses.py

step "no run-time downloads"
# The docker lane's job has no egress. No script these gates run may call bunx, npx, curl, or wget
# unless it declares ci.prefetch or ci.loopback (scripts/check-ci-offline.py).
check python3 scripts/check-ci-offline.py --selftest
check python3 scripts/check-ci-offline.py

step "dependency audit"
# cargo audit on Cargo.lock, offline, at the cargo-audit version and advisory-db revision ci/Dockerfile
# pins. It reads the lockfile only, so it runs in every mode. A missing or stale database, an expired
# or unused entry in ci/cargo-audit-ignore.toml, and any unreviewed advisory fail.
check python3 scripts/check-cargo-audit.py --selftest
check python3 scripts/check-cargo-audit.py

step "coverage truth"
check bash scripts/check-coverage-truth.sh
check bash tests/coverage-truth-selftest.sh

step "document format"
check bash scripts/check-doc-prettier.sh
check bash tests/doc-prettier-coverage-selftest.sh

step "document conformance"
check bash scripts/check-doc-conformance.sh
check bash tests/doc-conformance-selftest.sh
check bash scripts/check-ccsd-design-findings.sh
check bash tests/ccsd-design-findings-selftest.sh
check bash scripts/check-melt-doc-authority.sh
check bash tests/melt-doc-authority-selftest.sh

step "Tier-2 eval gate"
# The red conditions of scripts/eval-tier2-nightly-gate.sh and the corpus envelope
# scripts/eval-tier2-nightly-aggregate.py builds, against committed fixtures. The
# live eval itself needs a model key and egress, so no gate runs it.
check bash tests/eval-tier2-nightly-gate-selftest.sh

step "ci entrypoint"
# The CI image's entrypoint refuses uid 0 by name and starts no Docker daemon. CI never runs as root.
check bash ci/docker-entrypoint-selftest.sh

step "installer checksum"
# install.sh against a fake release on 127.0.0.1: a good binary installs, a
# tampered one is refused, and a defeat run without the check installs it.
check bash tests/install-selftest.sh

if [ "$mode" != "docs" ]; then
  step "rustfmt"
  cargo fmt --all --check

  step "clippy"
  cargo clippy --workspace --all-targets -- -D warnings

  step "cargo check"
  cargo check --workspace --all-targets

  step "fastenv manifest gate"
  # fastenv's static gate on the committed example CI manifest. It rejects a manifest that would
  # report a false green. It reads one file and needs no database or network.
  cargo run -q -p fastenv --bin fastenv -- lint-manifest crates/fastenv/docs/examples/monorepo-ci.manifest.json
fi

step "seccomp profile"
# melt-runtime's seccomp allow list is generated from a vendored, hash-pinned copy of moby's default
# profile and a vendored, hash-pinned syscall-number table. A hand edit to the generated file, or to
# either vendored file, fails here. It reads only those files and needs no cargo registry or network.
check python3 melt/scripts/gen-seccomp-profile.py --selftest
check python3 melt/scripts/gen-seccomp-profile.py --check

step "anomaly OTLP protos"
# anomaly's OTLP message types are generated by prost-build from vendored, pinned .proto files.
# A hand edit to a generated file or a vendored proto fails here. It reads only those files and the pins.
bash anomaly/scripts/otlp-proto.sh check

step "melt check"
# Melt's own lint (melt/scripts/verify.sh runs it too). Every Melt dependency
# has a line in melt/docs/deps.md, melt/docs/architecture.md names every crate,
# browser and server crates stay apart, no dependency goes unused, and the
# conformance ledger is valid. It reads files only, so it needs no git directory.
melt_check() { (cd melt && cargo run -q -p melt-cli -- check); }
check melt_check

if [ "$mode" = "docs" ]; then
  step "tests that read documents"
  # Rust code anywhere in the tree that embeds a document with include_str!.
  # A document-only branch can break its build or its tests, so the docs
  # profile runs them. A new or removed reader fails here until this list and
  # the tests below are updated with it. crates/fastenv is left out because
  # the profile does not cover its docs folder. It uses grep, not git, so it
  # runs in the CI image.
  expected_readers="melt/crates/melt-cli/src/new.rs
platform/src/payments.rs"
  readers=$(grep -rlE --include='*.rs' --exclude-dir=target --exclude-dir=node_modules \
    --exclude-dir=.git 'include_(str|bytes)!\("[^"]*(docs/[^"]*|\.md)"\)' . |
    sed 's|^\./||' | grep -v '^crates/fastenv/' | sort)
  if [ "$readers" != "$expected_readers" ]; then
    printf 'the Rust files that embed a document changed. Expected:\n%s\nFound:\n%s\n' \
      "$expected_readers" "$readers" >&2
    echo "update the docs mode in scripts/ci-gates.sh to run their tests" >&2
    exit 1
  fi
  checks=$((checks + 1))
  python3 ci/write-test-report.py --selftest
  test_log=$(mktemp)
  trap 'rm -f "$test_log"' EXIT
  # melt-cli embeds Melt's conformance ledger and its pull request template.
  cargo test --no-fail-fast -p melt-cli 2>&1 | tee "$test_log"
  # Platform's vendor guard reads platform/docs/billing.md.
  vendor_test=payments::tests::no_vendor_is_named_outside_the_mock
  cargo test --no-fail-fast -p superfield-platform --bin superfield-platform "$vendor_test" -- --exact 2>&1 |
    tee -a "$test_log"
  if ! grep -q "^test $vendor_test \.\.\. ok$" "$test_log"; then
    echo "the docs mode did not run $vendor_test" >&2
    exit 1
  fi

  step "test report"
  python3 ci/write-test-report.py --checks "$checks" "$test_log"
fi

if [ "$mode" = "ci" ]; then
  step "integration test packages"
  python3 ci/write-test-report.py --selftest
  bash ci/not-run-in-ci-selftest.sh
  mapfile -t packages < <(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, os, sys
meta = json.load(sys.stdin)
root = meta["workspace_root"]
for p in meta["packages"]:
    rel = os.path.relpath(p["manifest_path"], root)
    if rel.split(os.sep)[0] in ("platform", "melt", "ccsd", "anomaly"):
        print(p["name"])
    elif os.path.dirname(rel) == os.path.join("studio", "chord-server-rs"):
        print(p["name"])
    elif p["name"] in ("ui-core", "wham-core", "wham-elements", "wham-ui") and rel.split(os.sep)[0] == "wham":
        print(p["name"])
    elif p["name"] == "sharp" and os.path.dirname(rel) == os.path.join("crates", "sharp"):
        print(p["name"])
')
  if [ "${#packages[@]}" -eq 0 ]; then
    echo "found no package under platform/, melt/, ccsd/, or anomaly/" >&2
    exit 1
  fi
  printf '%s\n' "${packages[@]}"

  step "container engine"
  # Under forgectl this is the per-run docker API proxy socket (DOCKER_HOST, capability docker_api).
  # `docker info` exits 0 even when no daemon answers. `docker version` does not.
  if ! docker version --format 'docker server {{.Server.Version}}'; then
    echo "the integration tests need a Docker daemon and none answers. They cannot be skipped." >&2
    exit 1
  fi

  step "cargo test"
  # No test is skipped. Do not add a skip without a feature in the plan.
  test_log=$(mktemp)
  trap 'rm -f "$test_log"' EXIT
  pkg_args=()
  for p in "${packages[@]}"; do pkg_args+=(-p "$p"); done
  # In the docker_api lane the job is unprivileged. The launcher tests that need root are skipped by exact
  # name, printed here, and listed in the CI report (ci/not-run-in-ci.tsv). Outside the lane the list is empty.
  ci/not-run-in-ci.sh
  skip_args=()
  mapfile -t skip_args < <(ci/not-run-in-ci.sh --skip-args)
  if [ "${#skip_args[@]}" -gt 0 ]; then
    cargo test --no-fail-fast "${pkg_args[@]}" -- --exact "${skip_args[@]}" 2>&1 | tee "$test_log"
  else
    cargo test --no-fail-fast "${pkg_args[@]}" 2>&1 | tee "$test_log"
  fi

  step "wham cdp-runner unit tests"
  # The browser tests in wham/crates/cdp-runner/tests need Chromium and are not part of this step.
  cargo test -p cdp-runner --lib 2>&1 | tee -a "$test_log"

  step "nexum database tests"
  # nexum's tests against a database built by the master seed. Its counts join the test report.
  bash ci/nexum-db-tests.sh 2>&1 | tee -a "$test_log"

  step "git round trip"
  bash platform/tests/git_roundtrip.sh

  step "superfield smoke"
  # The single binary starts and exits 0 before it opens a database.
  cargo run -q -p superfield -- noop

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
