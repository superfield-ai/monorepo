#!/usr/bin/env bash
# The monorepo's gates in one command.
#
#   scripts/ci-gates.sh fast   lints, dependency audit, doc checks, eval gate selftest, appliance removal gate, formatting, clippy, fastenv release build, fastenv manifest gate, fastenv host grant selftest, melt check (default)
#   scripts/ci-gates.sh docs   the checks of fast that call no cargo (the docs lane)
#   scripts/ci-gates.sh lane [--evidence FILE]  the lane scripts/ci-scope.sh picks for this change: docs, or fast for code. With --evidence, one gate-lane line
#   scripts/ci-gates.sh ctl    fast, plus ctl's tests only (the ctl CI profile)
#   scripts/ci-gates.sh platform  fast, plus Platform's tests, git round trip and smoke only (the platform CI profile)
#   scripts/ci-gates.sh blueprint  fast without rustfmt, clippy, the fastenv release build, the fastenv manifest gate, and the fastenv host grant selftest (the blueprint CI profile)
#   scripts/ci-gates.sh ci     fast, plus the integration tests (the forgectl CI command)
#   scripts/ci-gates.sh full   fast, plus cargo test for the whole workspace and the fastenv redesign-pending feature (developer host)
#   scripts/ci-gates.sh wham   fast, plus clippy and tests for Wham's packages and melt/examples/wham-demo, the one mode that builds them (opt in)
#   scripts/ci-gates.sh ccsd-evidence  fast, plus the CCSD M5 release evidence lane: ci/ccsd-repro-check.sh and ccsd/scripts/m5-suite.sh (opt in, advisory, about 15 minutes)
#
# Each step prints its name. The script stops at the first failure and exits
# non-zero. `.forgectl.yaml` sets `ci` as the forgectl CI command. It runs in
# the CI image as an unprivileged uid under the docker_api capability, so Docker
# comes from forgectl's per-run, policy-checked socket (DOCKER_HOST). Tests that
# need root are skipped by name and listed (ci/not-run-in-ci.tsv).
#
# `ci` runs `cargo test` for the packages under platform/, melt/, ccsd/, anomaly/, ctl/, and
# crates/fastenv (and crates/contextctl, ctl's package in the shared directory), plus studio/chord-server-rs, that the change reaches (ci/select-packages.sh;
# every package for a change it cannot place, and for CI_FULL=1). chord-server-rs grades the pinned Chord
# contract and its seven frozen verdict vectors (the schema-gate rejects included), the nav gate, the inbound
# frame cap and the bounded outbound queue. It needs no database and has no
# skipped test. Those tests never skip: Postgres comes from melt-runtime's testpg on
# melt's own launcher (root, cgroup v2, no Docker), CCSD and sf are built by cargo
# inside the run, and Chromium comes from CDP_CHROME_BIN. A missing launcher,
# Docker, Postgres, or Chromium is a test failure.
# sharp runs in `ci`: it is git-backed, has no database and no postgres feature. Its default build holds only
# `symbol-selection`. The "sharp non-selection-verbs feature" step tests the rest with the feature on.
# nexum is in no gate mode (owner decision of 14 November 2026, docs/engineering-strategy.md "What CI evidence
# covers"). It stays a workspace member and its code stays. Every workspace-wide cargo command here passes
# `--exclude nexum`, and ci/select-packages.sh never selects it. A hand run asks for it by name:
# `cargo test -p nexum` and `cargo clippy -p nexum --all-targets -- -D warnings`.
# fastenv runs in `ci` (fastenv-ci-regression-coverage). Its runnable unit and contract/integration
# tests run in CI, while host-grant launcher and unshared namespace defeat probes are declared
# by name in ci/not-run-in-ci.tsv and ci/skips.tsv.
# Wham (every package under wham/ and melt/examples/wham-demo) is in no default gate mode (owner decision of 14 November
# 2026, "What CI evidence covers"). It stays workspace members and its code stays. Every workspace-wide cargo command
# here passes `--exclude` for each name in `wham_packages` below, and ci/select-packages.sh never selects one.
# ci/check-wham-excluded.sh holds the list and fails when a package outside Wham depends on a Wham crate. The one
# mode that builds and tests Wham is `scripts/ci-gates.sh wham`.
# cdp-runner (crates/cdp-runner, no Wham crate) is the Chromium driver of melt-telemetry, melt-ui and web-reference. Its
# unit tests and its browser tests (crates/cdp-runner/tests/browser.rs) run in `ci`. They need no database and no wasm.
# The TypeScript Studio (studio/server, studio/studio, studio/agent, studio/vamp) is in no gate mode: the owner
# excluded it from default builds and tests on 14 November 2026, and its code stays. That list is `excluded` in
# ci/check-studio-ts-excluded.sh, which `fast` runs: it fails a gate script that starts running their bun or vitest
# suites. ci/select-packages.sh selects no Cargo package for a change under them. A hand run asks by name:
# `cd studio && bun run test`.
# The older Forge crates (crates/* apart from sharp, fastenv and cdp-runner, and studio apart
# from chord-server-rs) are left out of `ci` on purpose. Their database tests return early, or are
# #[ignore]d, when DATABASE_URL, initdb, or a pgvector image is absent, so a green run there
# would not prove they ran. `full` still runs them on a developer host.
# `ci` also runs platform/tests/git_roundtrip.sh, and writes test counts to FORGECTL_CI_REPORT through
# ci/write-test-report.py.
#
# Memory: the `ci` lane runs in an 8g container. See the "cargo test" step for what bounds its peak
# (`ci-lane-memory-peak-near-limit`).
#
# forgectl CI through flowd is the only CI (owner rule 14 October 2026). The
# repository has no GitHub Actions workflow. Every check those workflows ran
# that can run offline is a step here. docs/engineering-strategy.md, "What the
# retired GitHub Actions workflows checked", lists each one and its gaps.
#
# `ctl` is the command of the `ctl` CI profile in `.forgectl.yaml`
# (`ctl-import-ci-lane`). forgectl runs it instead of `ci` when every path a
# branch changes is under `ctl/`, and records `ctl` as the profile on the CI
# result. It runs every check `fast` runs, so rustfmt, clippy and the dependency
# audit are covered, then `cargo test` for ctl's 24 packages and nothing else: a
# ctl-only branch cannot reach another product's code. A diff that touches
# ctl/** and anything else matches no profile and runs `ci`, which tests ctl's
# packages too (ci/select-packages.sh lists them in the unfiltered set). A
# profile cannot choose an image, so there is no ctl image: ctl's container
# tests run through forgectl's docker API proxy on the images the node registry
# serves (`ci.oci_registry.images`), and ctl's own baked image store and inner
# dockerd are gone. ctl's run-time skip gate came with it: see `ci/skips.tsv`.
#
# `platform` is the command of the `platform` CI profile in `.forgectl.yaml`
# (`platform-ci-on-flowd`). forgectl runs it instead of `ci` when every path a
# branch changes is under `platform/` and not a document alone. It runs every
# check `fast` runs, then `cargo test` for Platform's packages (a selection
# within them, by the same selector `ci` uses), platform/tests/git_roundtrip.sh
# when superfield-platform is selected. It runs
# no wham browser tests. forgectl records `platform` as the profile on the
# result (`profile: platform`) and flowd appends `ci-profile=platform` to the
# ledger line's workflow_source. The workflow digest is the same as `ci`'s.
# A diff that touches platform/** and anything else runs `ci`, which tests
# Platform's packages too.
#
# `blueprint` is the command of the `blueprint` CI profile in `.forgectl.yaml`
# (`blueprint-import-ci-lane`). forgectl runs it instead of `ci` when every path a
# branch changes is under `blueprint/`. Blueprint is rules, YAML and bun tools, so
# the profile skips the Rust steps and reports the counts of Blueprint's own gate
# (blueprint/ci/gates.sh: rule validation, the retired terms tests, graph drift).
# That gate is a step of every mode, so a diff that touches blueprint/** and
# anything else, which runs `ci`, still runs it.
#
# `docs` is the command of the `docs` CI profile in `.forgectl.yaml`. forgectl
# runs it instead of `ci` when every path a branch changes is a document. It is
# the docs lane too (`ci-docs-lane-without-cargo-and-docs-only-refusals`). It
# runs every check of `fast` that calls no cargo, and it runs no cargo: a cargo
# call fails the mode. These steps of `fast` are dropped: "dependency audit",
# "package selection", "rustfmt", "clippy", "test build edges", "fastenv release
# build", "fastenv manifest gate", "fastenv host grant selftest" and "melt
# check". So are three checks inside kept steps: ci/check-wham-excluded.sh, the
# selftest of ci/write-test-report.py and ci/tmpdir-discovery-selftest.sh. The statements
# Rust tests read from documents are checked by scripts/check-doc-facts.sh,
# which every mode runs. The report counts the checks. CI_DOCS_READER_TESTS=on
# is the rollback switch: the docs mode then runs as it did before, with the
# dependency audit, the package selection, melt check and the cargo tests that
# read documents.
#
# `lane` asks scripts/ci-scope.sh for the lane and runs that mode. With
# --evidence FILE it writes one line to stdout and appends it to FILE:
#   gate-lane <pass|fail> lane=<docs|code> sha=<HEAD> tree=<tree id of HEAD> time=<UTC>
# The tree must be clean then, because the line names a commit: uncommitted or
# untracked files are refused (exit 2). A HEAD or a tracked file that changed
# during the run, or a run a signal ended, writes no line (exit 3). Exit 0 is a
# pass and 1 a fail. With no --evidence it runs on any tree and writes no line.
set -euo pipefail
# Only the docs mode names a row to ci/not-run-in-ci.sh, on the lines that use it. One inherited from the caller would
# change what the run lists as not run.
unset NOT_RUN_ALSO

caller_dir=$PWD
cd "$(dirname "$0")/.."
mode="${1:-fast}"
if [ "$mode" = lane ]; then
  evidence=""
  case "$#:${2:-}" in
    1:) ;;
    3:--evidence) evidence=$3 ;;
    *) echo "usage: scripts/ci-gates.sh lane [--evidence FILE]" >&2; exit 2 ;;
  esac
  lane_clean() { local s; s=$(git status --porcelain "$@") && [ -z "$s" ]; }
  if [ -n "$evidence" ]; then
    case "$evidence" in /*) ;; *) evidence=$caller_dir/$evidence ;; esac
    lane_clean --untracked-files=all || {
      echo "ci-gates lane: refused: the tree has uncommitted or untracked files, so no sha names it: commit them first" >&2
      exit 2
    }
    mkdir -p "$(dirname "$evidence")" || exit 2
  fi
  lane_sha=$(git rev-parse HEAD) || exit 2
  lane_tree=$(git rev-parse 'HEAD^{tree}') || exit 2
  scope=$(bash scripts/ci-scope.sh) || scope="lane=code"
  printf '%s\n' "$scope"
  lane=code
  lane_mode=fast
  if [ "${scope%%$'\n'*}" = lane=docs ]; then lane=docs lane_mode=docs; fi
  lane_status=0
  bash scripts/ci-gates.sh "$lane_mode" || lane_status=$?
  [ -n "$evidence" ] || exit "$lane_status"
  if [ "$lane_status" -gt 128 ]; then
    echo "ci-gates lane: a signal ended the run (exit $lane_status), so its result is unknown and no line is written" >&2
    exit 3
  fi
  if [ "$(git rev-parse HEAD)" != "$lane_sha" ] || ! lane_clean --untracked-files=no; then
    echo "ci-gates lane: HEAD or the tree changed during the run (started at $lane_sha), so no line is written" >&2
    exit 3
  fi
  verdict=pass
  [ "$lane_status" -eq 0 ] || verdict=fail
  line="gate-lane $verdict lane=$lane sha=$lane_sha tree=$lane_tree time=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  printf '%s\n' "$line" >>"$evidence" || exit 2
  printf '%s\n' "$line"
  [ "$verdict" = pass ] || exit 1
  exit 0
fi
case "$mode" in fast | docs | ctl | blueprint | platform | ci | full | wham | ccsd-evidence) ;; *)
  echo "usage: scripts/ci-gates.sh [fast|docs|lane|ctl|blueprint|platform|ci|full|wham|ccsd-evidence]" >&2
  exit 2
  ;;
esac
# The docs lane runs no cargo. A cargo first on PATH refuses and records each call, and the mode fails if there was one.
no_cargo=0
no_cargo_dir=""
if [ "$mode" = docs ] && [ "${CI_DOCS_READER_TESTS:-off}" != on ]; then
  no_cargo=1
  no_cargo_dir=$(mktemp -d)
  cat >"$no_cargo_dir/cargo" <<'NO_CARGO'
#!/bin/sh
echo "cargo $*" >>"$(dirname "$0")/calls"
echo "the docs lane runs no cargo (scripts/ci-gates.sh): cargo $*" >&2
exit 1
NO_CARGO
  chmod +x "$no_cargo_dir/cargo"
  export PATH="$no_cargo_dir:$PATH"
fi

# Wham's packages, left out of every mode but `wham` (owner decision, 14 November 2026). ci/check-wham-excluded.sh
# holds this list equal to the packages under wham/ and melt/examples/wham-demo, so it is one line, kept literal.
wham_packages=(wham-core wham-elements wham-font wham-ui ui-core ui-wasm wham-test wham-cdp melt-example-wham-demo)
wham_excludes=()
for wham_pkg in "${wham_packages[@]}"; do wham_excludes+=(--exclude "$wham_pkg"); done

# The run ledger (scripts/ci-waste.sh, ci-run-ledger-and-waste-report): a host run appends one line per step when it ends.
# A run in the CI image is recorded by scripts/ci-image-hand-run.sh. scripts/host-run.sh runs on the host. CI_LEDGER=off records nothing. A gate script that a
# step runs is part of that step, so it records nothing of its own.
ledger=""
if [ "${CI_LEDGER:-on}" != off ] && [ -f scripts/ci-waste.sh ]; then
  ledger=$(bash scripts/ci-waste.sh start --job "$mode") || ledger=""
fi
export CI_LEDGER=off

# Every step reports its elapsed seconds, and the script ends with a table of all of them and the total, also when a
# step fails. The test step adds the time of each test binary (see test_times).
#
# Each step also prints one marker line when it starts and one when it ends, with its name and its seconds
# (`forgectl-ci-shows-progress-cheapest-first`). forgectl reads them from the live container and writes a
# gate_start and a gate_end record to the CI jsonl as each appears, so a person can see which gate runs. The format
# is in ctl/crates/ci/src/gates.rs. The step that fails ends with `fail`.
# Any program in the gate that is a bun or Node program (the CI image's prettier is bun) can leave the shared stdout non-blocking, and a later
# write then fails with EAGAIN when the pipe is full (`ci-gate-stdout-eagain-kills-full-runs`). Each step and each
# check starts with both descriptors blocking again.
# shellcheck source=blocking-stdio.sh
source "$(dirname "$0")/blocking-stdio.sh"
script_start=$(date +%s)
step_name=""
step_start=$script_start
timings=()
# The end marker of each step, for the run ledger.
step_ends=()
# Set by the last line of the script. A run that ends without it failed or was cut off. The step that is open then
# prints no proof line, whatever status the shell left with.
gate_done=0
# Result reuse on an identical tree (docs/engineering-strategy.md section 4, "Result reuse on an identical tree is
# on", gate-steps-reuse-proofs-for-identical-trees). scripts/ci-image-hand-run.sh computes the tree id of the worktree
# (uncommitted and untracked files included) and the CI image id, mounts the proof store for that pair read-only at
# GATE_PROOF_DIR, and after the run writes one proof per proof-eligible step that ended ok. A step called with a kind
# (`step NAME check` or `step NAME test KEY`) is eligible. KEY holds what the step depends on beyond the tree and the
# image, such as the mode and the selected packages, so a proof of one mode never stands in for another. A step with
# no kind always runs and is never proven: it makes state later steps read, or it reads something outside the tree.
# `step` returns 1 when a proof matches the tree, the image, the step and its key, so an eligible step is written
# `if step NAME check; then ...; fi`. Nothing is reused under CI_FULL=1, without a mounted store, or without both ids.
# A reused step ends with the verdict `reused`, never `skipped`. forgectl's CI never mounts a store, so it never sees
# that verdict (ctl/crates/ci/src/gates.rs reads only ok and fail).
#
# A run on the host, outside the image, keeps proofs too (ci-tree-proofs-failed-only-reruns-and-closure-selection). It
# computes the tree id and a toolchain id of this host (scripts/gate-proofs.py host-id) itself, keeps its own output in
# ~/tmp/monorepo-hand-run-logs/<worktree name>/<UTC time>-<pid>/gate.log, and writes its step proofs when it ends. A
# host id never equals an image id, so neither reuses the other's proofs. CI_HOST_PROOFS=off turns this off.
# forgectl's CI and any other container get none of it.
host_log=""
host_tree=""
if [ "${CI_HOST_PROOFS:-on}" != off ] && [ ! -e /.dockerenv ] &&
  [ -z "${GATE_TREE_ID:-}${GATE_IMAGE_ID:-}${FORGECTL_CI_REPORT:-}${FORGE_DOCKER_API_CHILD:-}" ]; then
  host_tree=$(python3 scripts/gate-proofs.py tree-id 2>/dev/null) || host_tree=""
  # The docs lane puts a refusing cargo first on PATH. Its version is asked of the real one, and nothing is built.
  host_id=$(PATH=${PATH#"${no_cargo_dir:-/none}:"} python3 scripts/gate-proofs.py host-id 2>/dev/null) || host_id=""
  host_time=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  host_dir=$HOME/tmp/monorepo-hand-run-logs/$(basename "$PWD")/$(date -u +%Y%m%dT%H%M%SZ)-$$
  host_store=$HOME/tmp/monorepo-gate-proofs/$host_tree-$host_id
  if [ -n "$host_tree" ] && [ -n "$host_id" ] && mkdir -p "$host_dir" "$host_store"; then
    GATE_TREE_ID=$host_tree
    GATE_IMAGE_ID=$host_id
    GATE_PROOF_DIR=$host_store
    host_log=$host_dir/gate.log
    exec {host_out}>&1
    exec > >(exec tee -i "$host_log")
    host_tee=$!
  else
    echo "ci-gates: no tree id or toolchain id, so this run reuses no step and writes no proof" >&2
  fi
fi
# Write the step proofs of a host run from its own output, once its last line is in the log. A run that was cut off, or
# whose tree changed while it ran, writes none of them.
host_proofs() {
  [ -n "$host_log" ] || return 0
  exec >&"$host_out"
  local n=0
  # tee ends when every writer has: a process a step left behind can hold it open, so the wait is bounded.
  while kill -0 "$host_tee" 2>/dev/null && [ $((n += 1)) -le 50 ] &&
    ! tail -n 1 "$host_log" 2>/dev/null | grep -qx ' *[0-9]*s  total'; do sleep 0.1; done
  if ! tail -n 1 "$host_log" | grep -qx ' *[0-9]*s  total'; then
    echo "ci-gates: the run's log is not whole, so it writes no proof" >&2
  elif [ "$(python3 scripts/gate-proofs.py tree-id 2>/dev/null)" != "$host_tree" ]; then
    echo "ci-gates: the tree changed during the run, so it writes no proof" >&2
  else
    python3 scripts/gate-proofs.py write "$host_log" "$host_store" "$host_tree" "$host_id" "$host_time" ||
      echo "ci-gates: could not write the step proofs" >&2
  fi
}
reused_timings=()
step_kind=""
step_key=""
step_checks0=0
step_skips0=0
proofs_on=0
if [ -n "${GATE_TREE_ID:-}" ] && [ -n "${GATE_IMAGE_ID:-}" ]; then proofs_on=1; fi
reuse_on=0
if [ "$proofs_on" = 1 ] && [ "${CI_FULL:-0}" != 1 ] && [ -n "${GATE_PROOF_DIR:-}" ] && [ -d "${GATE_PROOF_DIR:-}" ]; then
  reuse_on=1
fi
# The proof file of a step and key. scripts/ci-image-hand-run.sh names it the same way.
proof_file() {
  local slug hash
  slug=$(printf '%s' "$1" | tr -c 'a-zA-Z0-9' '-')
  hash=$(printf '%s\t%s' "$1" "$2" | sha256sum | cut -c1-16)
  printf '%s/%s-%s.proof\n' "$GATE_PROOF_DIR" "$slug" "$hash"
}
proof_field() { sed -n "s/^$1=//p" "$2" | head -n 1; }
skip_lines() { if [ -n "${FORGE_TEST_SKIP_LOG:-}" ] && [ -f "$FORGE_TEST_SKIP_LOG" ]; then wc -l <"$FORGE_TEST_SKIP_LOG"; else echo 0; fi; }
reused_counts=""
end_step() {
  if [ -n "$step_name" ]; then
    local now secs verdict=ok
    now=$(date +%s)
    secs=$((now - step_start))
    [ "${1:-0}" -eq 0 ] || verdict=fail
    printf '   [%ss] %s\n' "$secs" "$step_name"
    if [ -n "$step_kind" ] && [ "$proofs_on" = 1 ] && [ "${2:-}" != cut ]; then
      # What the hand-run script needs to write this step's proof: its kind, its checks, its mode and key, and for a
      # test step the run-time skips it recorded, which a reuse replays into FORGE_TEST_SKIP_LOG.
      if [ "$step_kind" = test ] && [ -n "${FORGE_TEST_SKIP_LOG:-}" ] && [ -f "$FORGE_TEST_SKIP_LOG" ]; then
        tail -n "+$((step_skips0 + 1))" "$FORGE_TEST_SKIP_LOG" | sed 's/^/::forge-gate:: proof-skip\t/'
      fi
      printf '::forge-gate:: proof\t%s\t%s\t%s\t%s\t%s\n' "$step_kind" "$((${checks:-0} - step_checks0))" \
        "${step_key:+$mode}" "$step_key" "$step_name"
    fi
    printf '::forge-gate:: end %s %s %s %s\n' "$now" "$secs" "$verdict" "$step_name"
    step_ends+=("::forge-gate:: end $now $secs $verdict $step_name")
    timings+=("$(printf '%6ss  %s' "$secs" "$step_name")")
    step_name=""
  fi
}
# Reuse the step's proof when one matches. Returns 0 when it did.
reuse_step() {
  [ "$reuse_on" = 1 ] && [ -n "$step_kind" ] || return 1
  local f
  f=$(proof_file "$step_name" "$step_key")
  [ -f "$f" ] || return 1
  [ "$(proof_field tree "$f")" = "$GATE_TREE_ID" ] || return 1
  [ "$(proof_field image "$f")" = "$GATE_IMAGE_ID" ] || return 1
  [ "$(proof_field step "$f")" = "$step_name" ] || return 1
  [ "$(proof_field key "$f")" = "$step_key" ] || return 1
  [ "$(proof_field kind "$f")" = "$step_kind" ] || return 1
  local source_log source_time n
  source_log=$(proof_field source_log "$f")
  source_time=$(proof_field source_time "$f")
  n=$(proof_field checks "$f")
  checks=$((${checks:-0} + ${n:-0}))
  if [ "$step_kind" = test ]; then
    # The source run's counts go to the test report (ci/write-test-report.py reads GATE_REUSED_COUNTS), and its
    # run-time skips go back into the skip log, so the report and ci/skips.sh see what the source run saw.
    if [ -z "$reused_counts" ]; then
      reused_counts=$(mktemp)
      export GATE_REUSED_COUNTS=$reused_counts
    fi
    printf '%s\t%s\t%s\t%s\n' "$(proof_field collected "$f")" "$(proof_field executed "$f")" "$step_name" \
      "$source_log" >>"$reused_counts"
    if [ -n "${FORGE_TEST_SKIP_LOG:-}" ]; then
      sed -n 's/^skip=//p' "$f" >>"$FORGE_TEST_SKIP_LOG"
    fi
  fi
  printf 'reused: %s from %s (%s)\n' "$step_name" "$source_log" "$source_time"
  printf '::forge-gate:: end %s 0 reused %s\n' "$(date +%s)" "$step_name"
  step_ends+=("::forge-gate:: end $(date +%s) 0 reused $step_name")
  reused_timings+=("$(printf '%6s   %s (from %s)' reused "$step_name" "$source_time")")
  step_name=""
  return 0
}
# step NAME [KIND [KEY]]: start a step. Returns 1, having ended it as reused, when a proof matches.
step() {
  end_step
  restore_blocking_stdio
  printf '\n== %s\n' "$1"
  step_name=$1
  step_kind=${2:-}
  step_key=${3:-}
  # The docs lane leaves checks out of steps the other modes run whole, so its proofs stand for its own steps only.
  if [ -n "$step_kind" ] && [ -z "$step_key" ] && [ "${no_cargo:-0}" = 1 ]; then step_key=no-cargo; fi
  step_start=$(date +%s)
  step_checks0=${checks:-0}
  step_skips0=$(skip_lines)
  printf '::forge-gate:: start %s %s\n' "$step_start" "$step_name"
  if reuse_step; then return 1; fi
  return 0
}
test_log=""
records_tmp=""
guard_pid=""
finish() {
  local status=$?
  if [ "$gate_done" = 1 ]; then end_step "$status"; else end_step "$status" cut; fi
  if [ -n "$guard_pid" ]; then
    kill "$guard_pid" 2>/dev/null || true
    wait "$guard_pid" 2>/dev/null || true
  fi
  printf '\nstep timings (%s):\n' "$mode"
  printf '%s\n' "${timings[@]}"
  if [ "${#reused_timings[@]}" -gt 0 ]; then
    printf 'reused from a proof of this tree and %s (not run):\n' "$([ -n "$host_log" ] && echo toolchain || echo image)"
    printf '%s\n' "${reused_timings[@]}"
  fi
  printf '%6ss  total\n' "$(($(date +%s) - script_start))"
  [ -n "$test_log" ] && rm -f "$test_log"
  [ -n "$records_tmp" ] && rm -rf "$records_tmp"
  [ -n "$reused_counts" ] && rm -f "$reused_counts"
  [ -n "${no_cargo_dir:-}" ] && rm -rf "$no_cargo_dir"
  if [ -n "${ledger:-}" ]; then
    local ended=$status
    if [ "$gate_done" = 0 ] && [ "$status" -eq 0 ]; then ended=cut; fi
    printf '%s\n' "${step_ends[@]}" | CI_LEDGER=on bash scripts/ci-waste.sh append "$ledger" "$ended" || true
  fi
  host_proofs
  return $status
}
trap finish EXIT

# The time each test binary ran, from cargo test's own "finished in" lines, longest first. It leaves out compile
# time, which the step total shows. A unit-test binary is named for its crate, an integration test for its file.
# `sed -n 1,25p`, not `head -25`: head exits after 25 lines, and once the table passes sort's 4 KB output buffer
# sort can die of SIGPIPE, which pipefail and set -e turn into the end of the run before the test report is written.
test_times() {
  awk '
    /^ +Running / { name = $0; sub(/.*\(/, "", name); sub(/\)$/, "", name); sub(/.*\//, "", name); sub(/-[0-9a-f]{16}$/, "", name) }
    /^ +Doc-tests / { name = "doc-tests " $2 }
    /^test result:/ { if (match($0, /finished in [0-9.]+s/)) { t = substr($0, RSTART + 12, RLENGTH - 13); secs[name] += t; total += t } }
    END { for (n in secs) printf "%8.1fs  %s\n", secs[n], n; printf "%8.1fs  all test binaries\n", total }
  ' "$1" | sort -rn | sed -n '1,25p'
}

# Every file check runs through `check`, so the docs report counts real checks.
checks=0
check() {
  restore_blocking_stdio
  "$@"
  restore_blocking_stdio
  checks=$((checks + 1))
}

# ctl's tests write three files that must never land in the checkout: an
# untracked file there dirties a worktree before a merge (ctl's
# `e2e-case-record-out-of-repo-root`). FORGE_TEST_SKIP_LOG collects the tests
# that skipped at run time (ci/skips.sh gates them), and contextctl publishes
# its continuation-case and coding-evaluation records. All three go under the
# build directory, which is the lane's /workspace/target (CARGO_TARGET_DIR in
# `.forgectl.yaml`); a run without one gets a temporary directory that `finish`
# removes. The report script prints both records into the run log, because that
# directory does not outlive the run.
ctl_test_records() {
  local dir=${CARGO_TARGET_DIR:-}
  if [ -z "$dir" ]; then
    records_tmp=$(mktemp -d)
    dir=$records_tmp
  fi
  export FORGE_TEST_SKIP_LOG="$dir/forge-test-skips.tsv"
  export CONTEXTCTL_E2E_CASE_RECORD="$dir/continuation-e2e-cases.md"
  export CONTEXTCTL_CODING_EVAL_RECORD="$dir/coding-evaluation.md"
  rm -f "$FORGE_TEST_SKIP_LOG" "$CONTEXTCTL_E2E_CASE_RECORD" "$CONTEXTCTL_CODING_EVAL_RECORD"
}

# `ci-lane-memory-peak-near-limit`: the lane's container counts the page cache of the build directory as used memory
# (about 7.7 GB of cargo artifacts against the 8g limit, with the processes holding 1 to 3 GB). In the long modes a
# guard drops that cache when usage passes its trigger, so the run's peak stays below 75 percent of the limit, and it
# reports a kernel OOM kill as an infrastructure failure naming memory. ci/memory-guard.py has the measurements.
# MEMORY_GUARD=0 turns it off (the defeat run of the feature).
if { [ "$mode" = "ci" ] || [ "$mode" = "ctl" ] || [ "$mode" = "platform" ]; } && [ "${MEMORY_GUARD:-1}" != "0" ] &&
  [ -r /sys/fs/cgroup/memory.current ]; then
  python3 ci/memory-guard.py watch "${CARGO_TARGET_DIR:-$PWD/target}" "${CARGO_HOME:-/usr/local/cargo}/registry" \
    "${CARGO_HOME:-/usr/local/cargo}/git" "${CI_IMAGE_CACHE:-/nonexistent}" &
  guard_pid=$!
fi

step "flake audits"
# `ci-flake-audit-and-recheck-log`: every run, in every mode, names each open flake audit with its age, owning
# feature, expiry and recheck-log length, and which tests this run skips provisionally. forgectl hands the audits to
# the run in FORGECTL_FLAKE_AUDITS; they live in the plan store, never in this tree. A provisional skip is not
# coverage, so it is said on every run. The expiry gate is ci/skips.sh, after the test report.
python3 ci/flake-audits.py --banner

if step "product dependency boundaries" check; then
  check python3 scripts/check-product-deps.py --selftest
  check python3 scripts/check-product-deps.py
fi

if step "operator runbook commands" check; then
  # Every command platform/docs/operator-runbook.md names resolves to a real binary and subcommand in the tree.
  check python3 scripts/check-operator-runbook.py --selftest
  check python3 scripts/check-operator-runbook.py
fi

if step "no run-time downloads" check; then
  # The docker lane's job has no egress. No script these gates run may call bunx, npx, curl, or wget
  # unless it declares ci.prefetch or ci.loopback (scripts/check-ci-offline.py).
  check python3 scripts/check-ci-offline.py --selftest
  check python3 scripts/check-ci-offline.py
fi

if step "bun lockfile version" check; then
  # `ci-image-bun-lockfile-version`: every committed bun.lock is a lockfileVersion the bun in ci/bun.version reads.
  # ci/Dockerfile installs those locks with --frozen-lockfile, so a lock a newer host bun wrote breaks the image build.
  # This reads the files only and fails here first, in every mode.
  check bash ci/check-bun-lockfile-version.sh --selftest
  check bash ci/check-bun-lockfile-version.sh
  check bash ci/check-studio-ts-excluded.sh --selftest
  check bash ci/check-studio-ts-excluded.sh
  if [ "$no_cargo" = 0 ]; then
    check bash ci/check-wham-excluded.sh --selftest
    check bash ci/check-wham-excluded.sh
  fi
fi

if [ "$no_cargo" = 0 ] && step "dependency audit" check; then
  # cargo audit on every audited lockfile, offline, at the cargo-audit version and advisory-db revision ci/Dockerfile
  # pins. It reads lockfiles only, so it runs in every mode. A missing or stale database, an expired
  # or unused entry in ci/cargo-audit-ignore.toml, any unreviewed advisory, a crate below its floor in
  # ci/advisory-floors.toml, and a committed Cargo.lock that is neither audited nor exempt fail.
  check python3 scripts/check-cargo-audit.py --selftest
  check python3 scripts/check-cargo-audit.py
  # The host-only GitHub alert floor check needs network, so only its selftest on fixture alert lists runs here.
  check bash tests/github-advisory-floors-selftest.sh
  # melt-auth's bought passkey verifier keeps the filters it was chosen by: no OpenSSL, native-tls,
  # aws-lc, or HTTP client in its tree, an exact pin, and a deps.md line per new crate.
  check bash scripts/check-melt-auth-deps.sh
  check bash tests/melt-auth-deps-selftest.sh
  # No Melt library crate turns on serde_json/preserve_order, which Cargo would turn on for every crate in a
  # consumer's build. The selftest's defeat run turns it back on and needs the check to fail.
  check bash scripts/check-melt-preserve-order.sh
  check bash tests/melt-preserve-order-selftest.sh
fi

if step "coverage truth" check; then
  check bash scripts/check-coverage-truth.sh
  check bash tests/coverage-truth-selftest.sh
fi

if step "test path env" check; then
  check python3 scripts/check-test-path-env.py
  check python3 scripts/check-test-path-env.py --selftest
fi

if step "document format" check; then
  check bash scripts/check-doc-prettier.sh
  check bash tests/doc-prettier-coverage-selftest.sh
fi

if step "document conformance" check; then
  check bash scripts/check-doc-conformance.sh
  check bash tests/doc-conformance-selftest.sh
  check bash scripts/check-ccsd-design-findings.sh
  check bash tests/ccsd-design-findings-selftest.sh
  check bash scripts/check-melt-doc-authority.sh
  check bash tests/melt-doc-authority-selftest.sh
  # Melt's multi-host direction (2026-11-04) agrees across decisions.md, deploy.md Limits and ENV-C-021
  # (melt-deploy-multi-host-direction).
  check bash scripts/check-melt-multi-host-direction.sh
  check bash tests/melt-multi-host-direction-selftest.sh
  # Melt's docs keep one reconciled statement on melt-auth sessions, the launcher default
  # (2026-11-01), and the framework claim (melt-docs-reconcile-auth-runtime-framework).
  check bash scripts/check-melt-doc-reconcile.sh
  check bash tests/melt-doc-reconcile-selftest.sh
  check bash scripts/check-melt-review-disposition.sh
  check bash tests/melt-review-disposition-selftest.sh
  check bash scripts/check-fastenv-design.sh
  check bash tests/fastenv-design-selftest.sh
  # The control flow design is on main, marked built, and keeps its table, decisions and links
  # (control-flow-design-doc-merge).
  check bash scripts/check-control-flow-design.sh
  check bash tests/control-flow-design-selftest.sh
  check bash scripts/check-runtime-contract.sh
  check bash tests/runtime-contract-selftest.sh
  # The test runner design and the replay table it quotes: the table is recomputed from its rows and from git, and the
  # replay script runs on a fixture repository with a stub sharp and a stub cargo (symbol-aware-test-runner-design).
  check python3 scripts/check-test-runner-design.py
  check bash tests/test-runner-design-selftest.sh
  check bash tests/replay-symbol-selection-selftest.sh
  # Every repository path Sharp's docs cite exists or is labelled not built, and
  # no doc presents the deleted TypeScript/Bun stack as current.
  check python3 scripts/check-sharp-doc-paths.py --selftest
  check python3 scripts/check-sharp-doc-paths.py
  # Every whitepaper section reference in Sharp's docs names a heading that exists.
  check python3 scripts/check-sharp-whitepaper-refs.py --selftest
  check python3 scripts/check-sharp-whitepaper-refs.py
  # Every doc link in Sharp's source comments resolves, every public module's
  # header links a crates/sharp/docs section, and no comment cites the deleted
  # TypeScript prototype.
  check python3 scripts/check-sharp-source-links.py --selftest
  check python3 scripts/check-sharp-source-links.py
  # Every link in Sharp's README resolves, and the README lists every Sharp doc.
  check python3 scripts/check-sharp-readme-links.py --selftest
  check python3 scripts/check-sharp-readme-links.py
fi

if step "lanes and document facts" check; then
  # The statements Rust tests read from documents, with no build, and the guard on the set of those readers. Then the
  # lane picker, the docs lane, the evidence line and the refusals, each with its defeat runs
  # (ci-docs-lane-without-cargo-and-docs-only-refusals). tests/doc-facts-selftest.sh runs this script on a fixture tree.
  check bash scripts/check-doc-facts.sh
  check bash tests/ci-scope-selftest.sh
  check bash tests/doc-facts-selftest.sh
  check bash ctl/plugins/forgectl/scripts/refuse-software-ci-on-docs.sh --selftest
fi

# evals/ is excluded from every gate mode (owner decision 14 November 2026). The Tier-2 eval gate
# self-test, tests/eval-tier2-nightly-gate-selftest.sh, runs only when asked by name.

if step "run-time skip gate" check; then
  # ctl's `ci-report-counts-skips`, folded in here. A test that returns early
  # because a prerequisite is missing records itself in FORGE_TEST_SKIP_LOG, and a
  # skip ci/skips.tsv does not declare by name, with a reason, fails the run.
  # Without it libtest discards a passing test's stderr and a whole class of tests
  # can stop running inside a green gate.
  check bash ci/skips-selftest.sh
  # The not-run rows must name real tests (#[tokio::test] included). This ran only in `ci` and missed a tokio row on main.
  check bash ci/not-run-in-ci-selftest.sh
  # A test that returns early names its prerequisite through a recorder, is declared, and an #[ignore]d or
  # feature-gated test has its row (`self-skipping-tests-declared-everywhere`). The selftest holds the defeat runs.
  check python3 ci/skip-sites.py
  check bash ci/skip-sites-selftest.sh
  # The flake audit grading runner (`ci-flake-audit-and-recheck-log`): it runs a test alone and in its suite on fixed
  # trees and records every outcome, with a build failure recorded as infrastructure, never as a pass or a failure.
  check python3 ci/flake-grade.py --selftest
  # The report script's own selftest, here rather than only in the modes that
  # write a report: it holds the shape forgectl can read. Both lists the lane
  # produces — the tests it never starts and the ones that skipped at run time —
  # go under the report's single `skipped` key, because `not_run` is an alias of
  # that field and a report carrying both spellings parses as nothing, which
  # `ci.require_test_evidence` then refuses as `ci-report-missing`. A green run
  # refused for having no evidence is the failure this catches.
  if [ "$no_cargo" = 0 ]; then check python3 ci/write-test-report.py --selftest; fi
fi

step "test inventory diff"
# Which tests the change removes, ignores, or weakens (`ci-test-inventory-diff-and-weakened-assertion-flags`).
# The selftest holds the script, with a defeat run for a script that prints nothing. The report itself is advisory:
# it goes in the run log and the review step reads it, and the gate does not fail on it. A host with no trunk ref
# to diff against prints a note instead.
check bash ci/test-inventory-diff-selftest.sh
bash ci/test-inventory-diff.sh || echo "test inventory diff: not available here (no trunk ref to diff against)"

if step "CI configuration" check; then
  # The committed `.forgectl.yaml` still asks for the ctl lane, the images ctl's
  # container tests pull, and the settings that bound a run's footprint, and this
  # script and ci/select-packages.sh still answer for them.
  check python3 scripts/check-ci-config.py --selftest
  check python3 scripts/check-ci-config.py
  # The forgectl build on PATH reads the committed .forgectl.yaml (resume condition 7); it prints "not run" where none is installed.
  check bash scripts/check-forgectl-config-known.sh --selftest
  check bash scripts/check-forgectl-config-known.sh
  # The lane's TMPDIR stays inside the checkout: git stops at it and cargo does not count it as a member.
  if [ "$no_cargo" = 0 ]; then check bash ci/tmpdir-discovery-selftest.sh; fi
fi

if [ "$no_cargo" = 0 ] && step "package selection" check; then
  # Which packages a run tests: the changed ones and what depends on them, by trunk's selector, with the record of what
  # was selected and skipped (`ci-merge-runs-select-by-package-graph`). Needs git, cargo and PyYAML; offline.
  check bash tests/ci-select-selftest.sh
fi

if step "ci gate order" check; then
  # The cheap tests step comes before the long gates, each step prints start and end markers, and the test runs fail
  # fast unless FORGE_CI_NO_FAIL_FAST is set (forgectl-ci-shows-progress-cheapest-first).
  check bash tests/ci-gates-order-selftest.sh
  check bash scripts/check-agents-build-dir.sh
  check bash tests/agents-build-dir-selftest.sh
  # The landing instructions: no retired adopt-merged, no git merge landing, merge-feature --batch --no-push named
  # (single-feature-landing-uses-merge-feature-no-push). The self-test runs the defeat runs on fixture copies.
  check bash scripts/check-landing-instructions.sh
  check bash scripts/check-landing-instructions.sh --selftest
  # The CI plan of 21 December 2026: the strategy, docs/technical/ci-strategy.md and the agent instructions agree
  # (ci-plan-documents-and-agent-instructions). The self-test runs the defeat runs on fixture copies.
  check bash scripts/check-ci-strategy.sh
  check bash scripts/check-ci-strategy.sh --selftest
  # The run ledger and the waste report, with their defeat runs (ci-run-ledger-and-waste-report).
  check bash tests/ci-waste-selftest.sh
  check bash tests/ci-image-hand-run-logs-selftest.sh
  # A gate by hand runs on the host, not in a container (owner decision, 24 December 2026).
  check bash tests/host-run-selftest.sh
  # Result reuse on an identical tree: proofs, their keys, and the defeat run (gate-steps-reuse-proofs-for-identical-trees).
  check bash tests/gate-proof-selftest.sh
  # The gate helper and the batch script, each with a defeat run (gate-batches-and-helper-in-repo). The batch script's
  # self-test runs in stub mode here; ctl/tests/integration_batch_script.rs runs its real mode against the built
  # forgectl (integration-batch-script-uses-forgectl-batch). The legacy script serves a forgectl with no batch commands.
  check bash tests/gate-packages-selftest.sh
  check bash tests/integration-batch-selftest.sh
  check bash tests/integration-batch-legacy-selftest.sh
  check bash scripts/check-cargo-config.sh
  check bash tests/cargo-config-selftest.sh
  # The CCSD release build refuses a cargo feature on ccsd-core or ccsd-audit (ADR 0028); no build runs here.
  check bash ccsd/scripts/repro-build.sh --selftest
  check bash scripts/check-node-disk-ledger.sh
fi

if step "blocking stdio" check; then
  # The gate's stdout stays blocking after prettier (bun) runs (`ci-gate-stdout-eagain-kills-full-runs`).
  check bash tests/blocking-stdio-selftest.sh
  check bash tests/ci-report-path-selftest.sh
fi

if step "memory guard" check; then
  # The lane's page cache stays below the guard's trigger and a kernel OOM kill is named as an infrastructure failure
  # (`ci-lane-memory-peak-near-limit`).
  check bash tests/memory-guard-selftest.sh
fi

if step "ci entrypoint" check; then
  # The CI image's entrypoint refuses uid 0 by name and starts no Docker daemon. CI never runs as root.
  check bash ci/docker-entrypoint-selftest.sh
fi

if step "ci ssh-keygen wrapper" check; then
  # ctl's node key comes from ssh-keygen, which refuses a uid with no passwd
  # entry, and in this lane no uid has one. The wrapper supplies one to
  # ssh-keygen alone, never to the job (ci/ssh-keygen-nss.sh). In the CI image
  # this check generates a real key as that uid; elsewhere it says what it could
  # not run.
  check bash ci/ssh-keygen-nss-selftest.sh
  check bash ci/wasm-toolchain-selftest.sh
fi

if step "appliance removal" check; then
  # Nothing in CI, the scripts, the compose file or .forgectl.yaml may name the removed `superfield` binary or an
  # sf-* appliance crate (sf-remove-appliance-crates). The selftest leaves one such name behind and shows the gate fails.
  check bash tests/appliance-removal-selftest.sh
  check bash scripts/check-no-appliance-wiring.sh
fi

if step "runner grant profile" check; then
  # Inventory, verification, and receipt canary for the protected grant runner profile
  # (runtime-grant-runner-provisioning).
  check bash tests/runner-grant-profile-selftest.sh
fi

if [ "$mode" = "ci" ] || [ "$mode" = "ctl" ]; then
  if step "cheap tests" check; then
    # Seconds-long checks run before the long gates (`forgectl-ci-shows-progress-cheapest-first`). On
    # 23 October 2026 a 17 minute run failed on the plugin version check, which needs seconds, after clippy and the
    # whole test suite had run. The step list is held in order by tests/ci-gates-order-selftest.sh.
    # The script itself, from ctl/ as the test `plugin_version_check::this_repository_satisfies_the_invariant` runs it.
    # The test lives in forgectl's `binary` test target, which compiles for minutes, so it is not the cheap way to ask.
    (cd ctl && bash scripts/check-plugin-version.sh)
  fi
fi

if [ "$mode" != "docs" ] && [ "$mode" != "blueprint" ]; then
  if step "rustfmt" check; then
    cargo fmt --all --check
  fi

  if step "clippy" check; then
    cargo clippy --workspace --all-targets --exclude nexum "${wham_excludes[@]}" -- -D warnings
  fi

  # No separate `cargo check`: clippy --all-targets type-checks the same targets with the same features, so a check
  # after it compiled nothing new and took 9 to 11 seconds to say so.

  if step "test build edges" check; then
    # A test that runs `cargo build -p NAME` depends on NAME without a Cargo edge. The package declares it under
    # [package.metadata.ci] builds, and the affected-packages choice (ci/select-packages.sh) reads that.
    python3 ci/affected-packages.py --selftest
    edges_meta=$(mktemp)
    cargo metadata --format-version 1 >"$edges_meta"
    edges_nodes=$(mktemp)
    git ls-files '*package.json' | grep -v node_modules >"$edges_nodes" || true
    python3 ci/affected-packages.py --metadata "$edges_meta" --nodes "$edges_nodes" --check-builds
    # The default fastenv program builds from main.rs of crates/fastenv, in package fastenv-cli: the CI package list
    # holds that package, and a change to main.rs selects it (fastenv-cli-own-package-no-clap-in-library).
    # shellcheck source=../ci/select-packages.sh
    . ci/select-packages.sh
    ci_list=$(list_ci_packages)
    grep -qx fastenv-cli <<<"$ci_list" || { echo "fastenv-cli is not in the CI package list" >&2; exit 1; }
    echo crates/fastenv/src/main.rs >"$edges_nodes.changed"
    main_rs=$(python3 ci/affected-packages.py --metadata "$edges_meta" --nodes "$edges_nodes" \
      --changed "$edges_nodes.changed" --scope "$(paste -sd, <<<"$ci_list")" 2>/dev/null)
    grep -qxE 'fastenv-cli|ALL' <<<"$main_rs" || {
      echo "a change to crates/fastenv/src/main.rs does not select fastenv-cli" >&2
      exit 1
    }
    rm -f "$edges_meta" "$edges_nodes" "$edges_nodes.changed"
  fi

  if step "fastenv release build" check; then
    # Every other step builds with debug assertions on, so code that compiles only with them (an unguarded use of the
    # debug-only `wire_server::Defeat`) would reach main unseen and break every release build
    # (`fastenv-release-build-compiles`).
    cargo build --release --locked -p fastenv -p fastenv-cli
  fi

  if step "fastenv manifest gate" check; then
    # fastenv's static gate on the committed example CI manifest. It rejects a manifest that would
    # report a false green. It reads one file and needs no database or network. It runs the default
    # build: `manifest` and its static gate (`manifest_lint`) stay out of the `redesign-pending` feature
    # (docs/engineering-strategy.md section 8, "Orphan code decisions").
    cargo run -q -p fastenv-cli --bin fastenv -- lint-manifest crates/fastenv/docs/examples/monorepo-ci.manifest.json
  fi

  if step "fastenv host grant selftest" check; then
    # scripts/fastenv-host-grant.sh under stub sudo, cargo and apparmor_parser, with no_new_privs, so no case touches
    # the host (`fastenv-host-grant-installs-a-prebuilt-launcher`). Its last case asks the real fastenv for its commands,
    # so it runs after the builds above.
    check bash tests/fastenv-host-grant-selftest.sh
  fi
fi

if [ "${FASTENV_HOST_GRANT:-}" = "1" ]; then
  # On the host this step reads the host's own grant, which is in no tree and no toolchain id, so it always runs there.
  grant_kind=check
  if [ -n "$host_log" ]; then grant_kind=""; fi
  if step "fastenv native-service profile (grant host)" "$grant_kind"; then
    # Required grant-host CI job path (fastenv-record-profile-lifecycle-conformance):
    # executes the native-service conformance catalog and grant-host record-profile tests,
    # reports executed case counts, and fails loudly on missing launcher/delegated cgroup.
    check bash scripts/ci-fastenv-native-service-profile.sh
  fi
fi

if step "seccomp profile" check; then
  # The launcher's seccomp allow list (fastenv::launcher, moved from melt-runtime by
  # fastenv-launcher-from-melt) is generated from a vendored, hash-pinned copy of moby's default
  # profile and a vendored, hash-pinned syscall-number table. A hand edit to the generated file, or to
  # either vendored file, fails here. It reads only those files and needs no cargo registry or network.
  check python3 crates/fastenv/scripts/gen-seccomp-profile.py --selftest
  check python3 crates/fastenv/scripts/gen-seccomp-profile.py --check
fi

if step "anomaly OTLP protos" check; then
  # anomaly's OTLP message types are generated by prost-build from vendored, pinned .proto files.
  # A hand edit to a generated file or a vendored proto fails here. It reads only those files and the pins.
  bash anomaly/scripts/otlp-proto.sh check
fi

if [ "$no_cargo" = 0 ] && step "melt check" check; then
  # Melt's own lint (melt/scripts/verify.sh runs it too). Every Melt dependency
  # has a line in melt/docs/deps.md, melt/docs/architecture.md names every crate,
  # browser and server crates stay apart, no dependency goes unused, and the
  # conformance ledger is valid. It reads files only, so it needs no git directory.
  melt_check() { (cd melt && cargo run -q -p melt-cli -- check); }
  check melt_check
  # melt-inference pins every dependency exactly, keeps a permissive licence and a deps.md line for each crate it
  # brings, and keeps reqwest, native-tls, OpenSSL, aws-lc-sys and a second hyper major out of its tree, with the
  # bought adapter on and off (melt/docs/decisions.md, 2026-11-04). Offline: cargo tree and cargo metadata only.
  # SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: melt-inference is not linked by Platform; if it is deleted,
  # this check and its selftest leave the fast gate.
  check bash scripts/check-melt-inference-deps.sh
  check bash tests/melt-inference-deps-selftest.sh
  # A worker's export path links no database crate and no telemetry store: `cargo tree -p melt-worker` names no
  # melt-auth, melt-data, melt-pg, postgres-protocol, melt-telemetry, melt-queue, melt-cred or ccsd-protocol (WORKER-P-001, TQ-X-006;
  # melt/docs/design/telemetry.md, "Workers"). Offline: cargo tree only.
  # SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: melt-worker is not linked by Platform; if it is deleted,
  # this check and its selftest leave the fast gate.
  check bash scripts/check-melt-worker-deps.sh
  check bash tests/melt-worker-deps-selftest.sh
fi

# The blueprint mode's report reads this step's log, so in that mode the step always runs.
blueprint_log=""
blueprint_kind=check
if [ "$mode" = "blueprint" ]; then blueprint_kind=""; fi
if step "blueprint gates" "$blueprint_kind"; then
  # Blueprint's own gate (blueprint/ci/gates.sh): rule validation, the retired terms
  # tests, and graph drift. Its tools run with bun and import `yaml`, which the CI image
  # carries on NODE_PATH (`blueprint-tooling-to-bun-typescript`).
  # Its log is kept so the blueprint mode can report the counts.
  blueprint_log=$(mktemp)
  # Not `check ... || handler`: a command run in an `||` list ignores set -e, so `check` would return 0.
  blueprint_status=0
  bash blueprint/ci/gates.sh >"$blueprint_log" 2>&1 || blueprint_status=$?
  cat "$blueprint_log"
  if [ "$blueprint_status" -ne 0 ]; then
    rm -f "$blueprint_log"
    echo "blueprint/ci/gates.sh failed (exit $blueprint_status)" >&2
    exit "$blueprint_status"
  fi
  checks=$((checks + 1))
fi

if [ "$mode" = "blueprint" ]; then
  step "test report"
  bun --no-install blueprint/ci/report.ts "$blueprint_log"
fi
[ -z "$blueprint_log" ] || rm -f "$blueprint_log"

if [ "$no_cargo" = 1 ]; then
  if [ -s "$no_cargo_dir/calls" ]; then
    echo "the docs lane called cargo:" >&2
    cat "$no_cargo_dir/calls" >&2
    exit 1
  fi
  step "test report"
  python3 ci/write-test-report.py --checks-only "$checks"
elif [ "$mode" = "docs" ]; then
  # CI_DOCS_READER_TESTS=on: the cargo tests that read documents, as the docs mode ran them before the docs lane.
  step "tests that read documents"
  test_log=$(mktemp)
  # melt-cli embeds Melt's conformance ledger and its pull request template. A test an open flake audit skips
  # provisionally is left out by exact name (ci/flake-audits.py).
  # One more test is left out by exact name, in the lane and outside it: the cgroup test of `melt dev check-clean`
  # reads no document, and it fails by name wherever no cgroup v2 subtree is delegated, as in the lane and the CI
  # image. Its ci/not-run-in-ci.tsv row gives the reason and where it runs. The row is printed here and the report
  # lists it as not run (docs/engineering-strategy.md section 4).
  docs_not_run=melt/crates/melt-cli/tests/dev_check_clean.rs::a_leftover_melt_dev_cgroup_under_the_delegated_subtree_is_named
  env -u FORGE_DOCKER_API_CHILD NOT_RUN_ALSO="$docs_not_run" ci/not-run-in-ci.sh
  docs_skip=()
  mapfile -t docs_skip < <(env -u FORGE_DOCKER_API_CHILD NOT_RUN_ALSO="$docs_not_run" ci/not-run-in-ci.sh --skip-args)
  mapfile -t -O "${#docs_skip[@]}" docs_skip < <(python3 ci/flake-audits.py --skip-args)
  if [ "${#docs_skip[@]}" -gt 0 ]; then docs_skip=(-- --exact "${docs_skip[@]}"); fi
  cargo test --no-fail-fast -p melt-cli "${docs_skip[@]}" 2>&1 | tee "$test_log"
  # Platform's vendor guard reads platform/docs/billing.md.
  vendor_test=payments::tests::no_vendor_is_named_outside_an_adapter
  cargo test --no-fail-fast -p superfield-platform --bin superfield-platform "$vendor_test" -- --exact 2>&1 |
    tee -a "$test_log"
  if ! grep -q "^test $vendor_test \.\.\. ok$" "$test_log"; then
    echo "the docs mode did not run $vendor_test" >&2
    exit 1
  fi
  # ccsd-core embeds ADR 0014 (pg_rotation.rs) and ccsd's architecture.md (capture_source_monitor_tests.rs).
  ccsd_tests=(
    pg_rotation::tests::the_adr_coverage_table_agrees_with_the_code
    runtime::monitor_ops::monitor_tests::capture_sources::architecture_md_names_each_adapter_and_each_unsupported_source_individually
  )
  cargo test --no-fail-fast -p ccsd-core --lib -- --exact "${ccsd_tests[@]}" 2>&1 | tee -a "$test_log"
  for t in "${ccsd_tests[@]}"; do
    if ! grep -qE "^test .*${t##*::} \.\.\. ok$" "$test_log"; then
      echo "the docs mode did not run ${t##*::}" >&2
      exit 1
    fi
  done

  # ccsd-core applies the CCSD policy of the deploy guide `melt new` writes (scram_verifier_activation.rs).
  guide_tests=(
    the_deploy_guides_policy_lets_an_initdb_job_with_scram_verifier_start
    the_deploy_guides_policy_refuses_an_initdb_session_naming_another_destination
    defeat_run_an_initdb_session_naming_no_destination_is_refused_by_the_guides_policy
    defeat_run_without_the_admin_rules_destination_another_destination_is_allowed
  )
  cargo test --no-fail-fast -p ccsd-core --test scram_verifier_activation -- --exact "${guide_tests[@]}" 2>&1 |
    tee -a "$test_log"
  for t in "${guide_tests[@]}"; do
    if ! grep -q "^test $t \.\.\. ok$" "$test_log"; then
      echo "the docs mode did not run $t" >&2
      exit 1
    fi
  done

  # ccsd-core runs the commands of the same guide, with and without the renewal (session_keep_process.rs).
  keep_tests=(
    following_the_scaffold_guide_the_seed_job_connects_90_seconds_after_the_bind
    defeat_run_following_the_scaffold_guide_with_no_renewal_the_seed_job_is_refused
  )
  cargo test --no-fail-fast -p ccsd-core --test session_keep_process -- --exact "${keep_tests[@]}" 2>&1 |
    tee -a "$test_log"
  for t in "${keep_tests[@]}"; do
    if ! grep -q "^test $t \.\.\. ok$" "$test_log"; then
      echo "the docs mode did not run $t" >&2
      exit 1
    fi
  done

  step "test report"
  NOT_RUN_ALSO="$docs_not_run" python3 ci/write-test-report.py --checks "$checks" "$test_log"
fi

if [ "$mode" = "ci" ] || [ "$mode" = "ctl" ] || [ "$mode" = "platform" ]; then
  step "integration test packages"
  bash ci/not-run-in-ci-selftest.sh
  # shellcheck source=../ci/select-packages.sh
  . ci/select-packages.sh
  # The `ctl` profile tests ctl's packages and nothing else; `ci` tests every
  # package, ctl's included, so a diff that touches ctl/** and anything else
  # still runs ctl's tests.
  if [ "$mode" = "ctl" ]; then
    mapfile -t packages < <(list_ci_packages ctl)
  elif [ "$mode" = "platform" ]; then
    mapfile -t packages < <(list_ci_packages platform)
  else
    mapfile -t packages < <(list_ci_packages)
  fi
  if [ "${#packages[@]}" -eq 0 ]; then
    echo "found no package under platform/, melt/, ccsd/, anomaly/, ctl/, or crates/fastenv" >&2
    exit 1
  fi
  printf '%s\n' "${packages[@]}"

  step "affected packages"
  # The packages this change reaches, chosen by trunk's copy of the selector (owner decision of 24 October 2026,
  # `ci-merge-runs-select-by-package-graph`). The change includes uncommitted and untracked files. CI_FULL=1 tests
  # every package: a full run by hand, which nothing schedules (no backstop, owner decision of 25 October 2026).
  select_packages
  # The platform lane tests Platform's packages: the selector's cdp-runner answer never applies to it.
  if [ "$mode" = "platform" ]; then run_cdp=0; fi
  export CI_SELECTION_RECORD="$selection_json"

  step "container engine"
  # Under forgectl this is the per-run docker API proxy socket (DOCKER_HOST, capability docker_api).
  # `docker info` exits 0 even when no daemon answers. `docker version` does not.
  if ! docker version --format 'docker server {{.Server.Version}}'; then
    echo "the integration tests need a Docker daemon and none answers. They cannot be skipped." >&2
    exit 1
  fi

  # No test is skipped silently. Do not add a skip without a feature in the
  # plan: a test that returns early records itself in FORGE_TEST_SKIP_LOG and
  # ci/skips.sh fails the run unless ci/skips.tsv declares it by name.
  # The records start before the "cargo test" step, so the step's proof holds exactly the skips it recorded.
  ctl_test_records
  # A run stops at the first failing test binary. `forgectl run-ci --no-fail-fast` sets FORGE_CI_NO_FAIL_FAST and
  # the run reports every failure instead.
  fail_fast_args=()
  if [ -n "${FORGE_CI_NO_FAIL_FAST:-}" ]; then
    fail_fast_args=(--no-fail-fast)
  fi
  test_log=$(mktemp)
  # A failing test must not hide the timings, so the status is kept and returned after they print.
  test_status=0
  if [ "${#selected[@]}" -gt 0 ]; then
    # In the docker_api lane the job is unprivileged. The launcher tests that need root are skipped by exact
    # name, printed here, and listed in the CI report (ci/not-run-in-ci.tsv). Outside the lane the list is empty.
    ci/not-run-in-ci.sh
    skip_args=()
    mapfile -t skip_args < <(ci/not-run-in-ci.sh --skip-args)
    # `ci-flake-audit-and-recheck-log`: a test whose flake audit has the skip in force leaves the run by exact name.
    # The banner above named it, and the report lists it under skipped with the class flaky.
    mapfile -t -O "${#skip_args[@]}" skip_args < <(python3 ci/flake-audits.py --skip-args)
    if [ "${#skip_args[@]}" -gt 0 ]; then
      skip_args=(-- --exact "${skip_args[@]}")
    fi
    # ctl's tests make scratch repositories and cargo workspaces under TMPDIR and assume it is in
    # no git repository and no cargo workspace. In the docker_api lane TMPDIR is /workspace/.forge-tmp,
    # inside this checkout, and ctl's packages keep it there: it is the only bind source the
    # docker_api proxy accepts, it is on the workspace disk (the disk-floor tests need 20 GB free),
    # and programs can exec from it (the job's scratch tmpfs does not allow exec, so the e2e_loop
    # agent stand-in could not commit). Git stops looking for a repository at TMPDIR
    # (GIT_CEILING_DIRECTORIES, set for ctl's packages below), and cargo does not count TMPDIR as
    # part of this workspace (`exclude` in the root Cargo.toml). ci/tmpdir-discovery-selftest.sh
    # holds both.
    other_args=()
    ctl_args=()
    mapfile -t ctl_packages < <(list_ci_packages ctl)
    # A plain string match, not printf | grep -q: under pipefail grep's early exit can SIGPIPE the printf and
    # misread a ctl package as another product's.
    ctl_list=" ${ctl_packages[*]} "
    for p in "${selected[@]}"; do
      if [[ "$ctl_list" == *" $p "* ]]; then ctl_args+=(-p "$p"); else other_args+=(-p "$p"); fi
    done
    ctl_env=()
    case "${TMPDIR:-}" in
      "$PWD"/*) ctl_env=(env "GIT_CEILING_DIRECTORIES=$TMPDIR") ;;
    esac
    : >"$test_log"
    # A test step's proof holds for this mode, this package selection and these skips only. Each test step ends with
    # the test status so far, so a step whose tests failed never ends ok and never gets a proof.
    test_key="$mode ${selected[*]} ${skip_args[*]}"
    if step "cargo test" test "$test_key"; then
      if [ "${#other_args[@]}" -gt 0 ]; then
        cargo test "${fail_fast_args[@]}" "${other_args[@]}" "${skip_args[@]}" 2>&1 | tee -a "$test_log" || test_status=$?
      fi
      if [ "${#ctl_args[@]}" -gt 0 ] && { [ "$test_status" -eq 0 ] || [ "${#fail_fast_args[@]}" -gt 0 ]; }; then
        "${ctl_env[@]}" cargo test "${fail_fast_args[@]}" "${ctl_args[@]}" "${skip_args[@]}" 2>&1 | tee -a "$test_log" || test_status=$?
      fi
    fi
    # contextctl's library-only build (`contextctl-library-for-products`): a product links it with default features
    # off, so its unit tests and its boundary test (the dependency tree, the process scan) run without the harness.
    # The default-features run above covers the rest.
    if [[ " ${selected[*]} " == *" contextctl "* ]] && { [ "$test_status" -eq 0 ] || [ "${#fail_fast_args[@]}" -gt 0 ]; }; then
      end_step "$test_status"
      if step "contextctl library-only tests" test "$test_key"; then
        "${ctl_env[@]}" cargo test "${fail_fast_args[@]}" -p contextctl --no-default-features --lib --test boundary \
          "${skip_args[@]}" 2>&1 | tee -a "$test_log" || test_status=$?
      fi
    fi
    # Sharp's non-default `non-selection-verbs` feature (land, merge, mono, task, episode, hooks, the semantic-merge
    # ladder) has no caller in the default build, so this step builds and tests it with the feature on, and the
    # flagged code does not rot. It runs in `ci`, `ctl` and `platform` whenever `sharp` is selected, the same as the
    # default-feature run above (docs/engineering-strategy.md, "What CI evidence covers").
    if [[ " ${selected[*]} " == *" sharp "* ]] && { [ "$test_status" -eq 0 ] || [ "${#fail_fast_args[@]}" -gt 0 ]; }; then
      end_step "$test_status"
      if step "sharp non-selection-verbs feature" test "$test_key"; then
        cargo test "${fail_fast_args[@]}" -p sharp --features non-selection-verbs "${skip_args[@]}" 2>&1 |
          tee -a "$test_log" || test_status=$?
      fi
    fi
    end_step "$test_status"
    printf '\ntest time per binary (longest first):\n'
    test_times "$test_log"
    # Level three's shadow report (`ci-merge-runs-select-by-symbol-graph`): the tests this package run executed and
    # failed, against the symbol selection recorded beside it, before a red run exits. Advisory: it never changes the
    # verdict, and the symbol selection gates nothing until the owner approves a report with no miss.
    python3 ci/affected-packages.py --shadow-report --record "$selection_json" --test-log "$test_log" \
      --metadata <(cargo metadata --no-deps --format-version 1) || echo "symbol shadow report: not computed"
    if [ "$test_status" -ne 0 ]; then
      # A red run still writes its report, so forgectl stores the per-check record and `show-feature` names the
      # failing checks (`ci-infrastructure-failure-classes-and-per-check-outcomes`). The test status stays the
      # verdict: the report cannot turn the run green, and a log with no test summary writes no report.
      step "test report (red run)"
      python3 ci/write-test-report.py "$test_log" || true
      exit "$test_status"
    fi
  fi

  if [ "$mode" = "ci" ] || [ "$mode" = "platform" ]; then
    if [ "$mode" = "ci" ] && [ "$run_cdp" = 1 ]; then
      if step "cdp-runner unit tests" test "$mode"; then
        cargo test -p cdp-runner --lib 2>&1 | tee -a "$test_log"
      fi
      # The browser tests run as a step of their own, after the workspace's `cargo test` has exited, so
      # Chromium never shares the lane's memory with the big test binaries. Two threads bound the Chromium processes.
      if step "cdp-runner browser tests" test "$mode"; then
        cargo test -p cdp-runner --test browser -- --test-threads=2 2>&1 | tee -a "$test_log"
      fi
    elif [ "$mode" = "ci" ]; then
      echo "skipped: cdp-runner unit and browser tests, not reachable from the change"
    fi

    if [ "$run_roundtrip" = 1 ]; then
      if step "git round trip" check; then
        bash platform/tests/git_roundtrip.sh
      fi
    fi

  fi

  step "test report"
  # Nothing selected, nothing to run: the file checks above are the evidence, the way the docs mode counts them.
  # The cdp-runner unit tests count when they ran, so they are evidence too.
  ran_cdp=0
  if [ "$mode" = "ci" ] && [ "$run_cdp" = 1 ]; then ran_cdp=1; fi
  # A changed tree that reaches no package is said in the last line, never hidden behind a bare OK (CTL-N-3).
  untested=$(untested_reason "$ran_cdp")
  if [ "${#selected[@]}" -eq 0 ] && [ "$ran_cdp" = 0 ]; then
    python3 ci/write-test-report.py --checks-only "$checks"
  else
    # A scoped run can select only packages that hold no test, so its file checks stand in for the tests then.
    python3 ci/write-test-report.py --checks-if-empty "$checks" "$test_log"
  fi

  step "run-time skips"
  # Every test that skipped at run time, by name with its reason, and the gate
  # on them: a skip ci/skips.tsv does not declare fails the run here, and so
  # does a flake audit the day after its expiry. After the
  # report, not before, so a run this gate turns red still carries the counts
  # and the same list as evidence rather than being refused as report-missing.
  ci/skips.sh
fi

if [ "$mode" = "wham" ]; then
  # The one opt-in mode that builds and tests Wham (owner decision, 14 November 2026). Run it by hand on a host
  # with Chromium (CDP_CHROME_BIN), the wasm32-unknown-unknown target and the wasm-bindgen CLI that ci/wasm-bindgen-cli.version
  # names (`ci-image-wasm-toolchain-for-browser-tests`): wham-cdp's browser tests build ui-wasm for the demo page.
  wham_p=()
  for wham_pkg in "${wham_packages[@]}"; do [ "$wham_pkg" = wham-cdp ] || wham_p+=(-p "$wham_pkg"); done

  step "wham clippy"
  cargo clippy -p wham-cdp "${wham_p[@]}" --all-targets -- -D warnings

  step "wham host tests"
  cargo test "${wham_p[@]}"

  step "wham cdp unit tests"
  cargo test -p wham-cdp --lib

  step "wham browser tests"
  # After the host tests have exited, so Chromium and the wasm build never share memory with them. Two threads
  # bound the Chromium processes. The first test builds wham/examples/web/pkg (ensure_wasm_bundle).
  # tests/shapes.rs needs a WebGL2 context (SwiftShader) this host lacks: it never ran in `ci`, so it is not run here; ask for it by name.
  cargo test -p wham-cdp --test cdp -- --test-threads=2
fi

if [ "$mode" = "ccsd-evidence" ]; then
  # The CCSD M5 release evidence lane (`ccsd-m5-ci-release-evidence-job`, ccsd/docs/CI.md "M5 release evidence lane").
  # Opt in and advisory: no forgectl profile and no merge gate runs it, and no schedule exists (owner decision of
  # 25 October 2026, "No backstop"). A person or a release run starts it. It runs both scripts even when the first
  # fails, writes their records under CCSD_EVIDENCE_DIR (default: ccsd-evidence under CARGO_TARGET_DIR, else a new
  # temporary directory the run keeps), prints them into the run log, and exits non-zero if either failed.
  ev=${CCSD_EVIDENCE_DIR:-${CARGO_TARGET_DIR:+$CARGO_TARGET_DIR/ccsd-evidence}}
  [ -n "$ev" ] || ev=$(mktemp -d "${TMPDIR:-/tmp}/ccsd-evidence.XXXXXX")
  mkdir -p "$ev"
  ev_fail=0

  step "ccsd two-build reproducibility check"
  repro_start=$(date +%s)
  if bash ci/ccsd-repro-check.sh >"$ev/repro.log" 2>&1; then repro_result=PASS; else repro_result=FAIL; ev_fail=1; fi
  {
    echo "CCSD two-build reproducibility record"
    echo "tier: local build, two directories, one host"
    echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "commit: $(git rev-parse HEAD)"
    echo "RESULT: $repro_result, $(($(date +%s) - repro_start))s"
  } >"$ev/repro-record.txt"
  cat "$ev/repro-record.txt"
  [ "$repro_result" = PASS ] || tail -n 40 "$ev/repro.log"

  step "ccsd m5 suite"
  # The lane is advisory, so a host with no fastenv-ns launcher (the CI image) stays able to pass it: the suite
  # lists the isolated-child cases as SKIPPED BY NAME in its record and says so on the RESULT line.
  m5_status=0
  M5_ADVISORY=1 bash ccsd/scripts/m5-suite.sh "$ev/m5" || m5_status=$?
  [ "$m5_status" -eq 0 ] || ev_fail=1

  printf '\nccsd evidence records are in %s (repro-record.txt, repro.log, m5/record.txt, m5/*.log)\n' "$ev"
  if [ "$ev_fail" -ne 0 ]; then
    echo "ccsd-evidence: FAIL (advisory evidence, not a merge gate)" >&2
    exit 1
  fi
fi

if [ "$mode" = "full" ]; then
  # Some older Forge crates return early from database tests when DATABASE_URL,
  # initdb, or a pgvector image is absent, and some tests are #[ignore]d. See
  # `ci` above for the set that never skips.
  step "cargo test"
  cargo test --workspace --exclude nexum "${wham_excludes[@]}"

  step "fastenv redesign-pending feature"
  # FastEnv's command-line-only modules and its version 0 socket sit behind the non-default cargo
  # feature `redesign-pending`, so no default build, `fast` clippy or `ci` package run compiles them
  # (docs/engineering-strategy.md section 8, "Orphan code decisions"; consumer: Stage 4 item 2, M6).
  # This step builds, lints and tests fastenv with the feature on. No other mode runs it.
  cargo clippy -p fastenv --all-targets --features redesign-pending -- -D warnings
  cargo test -p fastenv --features redesign-pending
fi

end_step
if [ -n "${untested:-}" ]; then
  printf '\nci-gates (%s): OK, but no package tested: %s\n' "$mode" "$untested"
else
  printf '\nci-gates (%s): OK\n' "$mode"
fi
gate_done=1
