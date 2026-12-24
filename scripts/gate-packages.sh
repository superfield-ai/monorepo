#!/usr/bin/env bash
# scripts/gate-packages.sh — one gate job by hand: the fast gate, then the named packages' tests as one cargo
# invocation, on this host with no container. docs/engineering-strategy.md section 4, "Running gate jobs fast and right"
# and "Local gates run on the host, decided 24 December 2026", say why.
#
#   bash scripts/gate-packages.sh [--evidence FILE] [--runner cargo|nextest] <package>...
#
# Run it from the root of the worktree under test, with a clean tree. It runs, in order:
#   1. bash scripts/host-run.sh bash scripts/ci-gates.sh fast. A failure stops the job.
#   2. bash scripts/host-run.sh cargo test --no-fail-fast -p <a> -p <b> ... --
#      --test-threads=<n> --exact <skip args>, for every named package outside ctl/.
#   3. the same command for the named ctl packages, as the `ci` lane of scripts/ci-gates.sh runs them.
# The skip args are the rows the lane never starts: FORGE_DOCKER_API_CHILD=1 sh ci/not-run-in-ci.sh --skip-args.
# Steps 2 and 3 both run, so the log lists every failure.
#
# <n> caps how many tests each test binary runs at once. It is 4, or GATE_PACKAGES_TEST_THREADS when that is set:
# a positive integer, else the job is refused (exit 2) before anything runs. Every test still runs.
#
# --runner nextest (default cargo) replaces steps 2 and 3, each with two runs:
#   cargo nextest run --profile gate --no-fail-fast ... --test-threads=<n> -E <skip filter> -p <a> ... -- --exact <skip args>
#   cargo test --doc --no-fail-fast -p <libs> ... -- --test-threads=<n> --exact <skip args>
# nextest runs each test in its own process and runs test binaries at once, so <n> caps the whole run. It runs no doc
# test, so the second run covers the named packages that have a doc-testable library. The `gate` profile and the
# test groups are in .config/nextest.toml: a failed test is retried at most 2 times, and a slow one is stopped. A test
# that passes on a retry does not fail the job. The job prints each one, and writes `flaky sha=<HEAD> test=<name>`
# before the evidence line. A job on a host with no cargo-nextest is refused (exit 2) before the fast gate.
# <skip filter> names the same skipped tests as the skip args, each by its exact name: `not (test(=<a>) | ...)`. It is
# what skips them. cargo-nextest 0.9.143 ignores `--skip` beside `--exact` when no test is named to run.
#
# Name at least one package: a job with none is refused (exit 2) before anything runs.
#
# A docs-only change is refused (exit 2) before anything runs: scripts/ci-scope.sh answers lane=docs, and the docs lane
# (bash scripts/ci-gates.sh lane) is its gate. CI_DOCS_GUARD=off turns the refusal off.
#
# Each run ends one of four ways: it ran and passed; it ran and failed; it was refused, because
# scripts/host-run.sh exited 3 with its `host-run: refused:` line before it started the command
# (the disk floor); or it was empty, because a package run exited 0 with no `test result:` line (with nextest: started
# no test), so no test binary ran. A refused or empty run did not run. It is never read as a failed test, and never as a pass.
#
# What starts. The job starts the test binaries that have no recorded pass, and reuses the rest
# (ci-tree-proofs-failed-only-reruns-and-closure-selection, docs/technical/ci-strategy.md). scripts/gate-proofs.py
# decides. Every doubt starts the binary. These rules hold for both runners, and a pass under one runner is never
# reused under the other.
#   - A rerun on the same tree and host toolchain starts only the binaries with no pass: the failed ones, and every binary of
#     a run that was refused, empty or killed. CI_RERUN_FAILED_ONLY=off starts every binary of the job.
#   - On another tree a binary is reused when nothing it depends on changed: the files of its package's dependency
#     closure as trunk's ci/affected-packages.py draws it, the files they embed or declare, the global inputs, the host
#     toolchain id (scripts/gate-proofs.py host-id) and the skip args. A binary whose inputs cannot be told starts, and so does one its package lists under
#     [package.metadata.ci] uncached. CI_CLOSURE_SELECT=off reuses only this tree's.
#   - CI_FULL=1 starts every binary and reuses nothing.
# With cargo test the job still makes one run for the non-ctl packages and one for ctl's. A run names only the packages
# that hold a binary to start. It adds target filters (--lib, --bin, --test, --doc) when they start no binary that has a
# pass, else it starts every binary of those packages. nextest starts exactly the binaries with no pass, by filterset.
# A binary that ran and held no test is not started again on the same inputs, and is not counted as reused. The job
# prints one `reused:` line per reused binary. With no toolchain id, or no plan, everything starts and no proof is written.
#
# Evidence. The job reads HEAD when it starts and again when it ends. It writes one line, to stdout and appended
# to FILE when --evidence is given:
#   gate-packages <pass|fail|void> sha=<HEAD> tree=<tree id> packages=<a,b,...> reused=<n> time=<UTC>
#   gate-packages refused sha=<HEAD> tree=<tree id> packages=<ran> not_run=<did not run> reason=<why> reused=<n> time=<UTC>
# packages= names every package of the job, also one whose binaries were all reused. reused= counts the reused binaries.
# pass: every run ran and passed. fail: a run ran and failed, and every run ran. refused: a run was refused or
# empty; it wins over fail. Its packages= lists only the packages whose run started and ended, not_run= the rest,
# and reason= is floor (a package run refused), empty (a package run ran no test) or fast-refused (the fast gate
# refused, so no package run started). A refused job prints `gate-packages: the <run> did not run: <reason>` on
# stderr and closes with `== NOT RUN ...`. Free the cause and run the job again with the same packages: what did not
# run has no pass, so it starts.
# The sha is the commit whose tree ran. A tree with uncommitted or untracked files is refused, because no sha names
# it. A HEAD that moved during the job makes the result void (exit 3): the run tested neither sha. So does a host
# toolchain that changed during a job that reused a binary: the reused pass is of the old toolchain. Void wins over
# every other verdict. A batch's evidence once named a stale sha, because the caller wrote the sha it had submitted,
# not the one that ran.
# Exit codes: 0 pass, 1 fail, 2 usage or refused before the job started, 3 void, 4 a run was refused or empty.
#
# The run ledger (scripts/ci-waste.sh, ci-run-ledger-and-waste-report). Every line of a job names the job `packages`. The
# fast gate's lines come from scripts/ci-gates.sh. This script appends one line per package run when the job
# ends, named by the run, its packages and its target filters, and one `reused` line per reused binary. A void job's lines read void, and a run that was cut off reads killed.
# Its self-test is tests/gate-packages-selftest.sh.
set -uo pipefail

die() {
  echo "gate-packages: $1" >&2
  exit "${2:-2}"
}

evidence=""
runner=cargo
while [ $# -gt 0 ]; do
  case "$1" in
    --evidence)
      [ $# -ge 2 ] || die "--evidence needs a file"
      evidence=$2
      shift 2
      ;;
    --runner)
      [ $# -ge 2 ] || die "--runner needs cargo or nextest"
      runner=$2
      shift 2
      ;;
    -h | --help)
      sed -n '2,/^set -uo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    --*) die "unknown option $1" ;;
    *) break ;;
  esac
done

[ $# -gt 0 ] || die "name at least one package"
case "$runner" in cargo | nextest) ;; *) die "--runner must be cargo or nextest, not '$runner'" ;; esac
threads=${GATE_PACKAGES_TEST_THREADS:-4}
case "$threads" in
  *[!0-9]* | 0*) die "GATE_PACKAGES_TEST_THREADS must be a positive integer, not '$threads'" ;;
esac

root=$(git rev-parse --show-toplevel 2>/dev/null) || die "not in a git worktree"
cd "$root" || die "cannot enter $root"
export CI_LEDGER_JOB=packages
if [ -n "$evidence" ]; then
  case "$evidence" in /*) ;; *) evidence="$OLDPWD/$evidence" ;; esac
  mkdir -p "$(dirname "$evidence")" || die "cannot make the evidence dir"
fi

# The ledger's lines of this job's package runs, as step markers, and the marker of the run that is open.
ledger=""
ledger_status=0
run_marks=()
run_open=""
ledger_start() {
  [ ! -f scripts/ci-waste.sh ] || ledger=$(bash scripts/ci-waste.sh start --job packages) || ledger=""
}
ledger_append() { [ -z "$ledger" ] || bash scripts/ci-waste.sh append "$ledger" "$1" || true; }
ledger_end() {
  [ -z "$run_open" ] || run_marks+=("$run_open")
  [ ${#run_marks[@]} -eq 0 ] || printf '%s\n' "${run_marks[@]}" | ledger_append "$ledger_status"
}

clean() { [ -z "$(git status --porcelain "$@")" ]; }
clean || die "the tree has uncommitted or untracked files, so no sha names it: commit them first"
if [ "${CI_DOCS_GUARD:-on}" != off ] && [ -f scripts/ci-scope.sh ]; then
  scope=$(bash scripts/ci-scope.sh) || scope=""
  if [ "${scope%%$'\n'*}" = lane=docs ]; then
    ledger_start
    echo "::forge-gate:: end $(date +%s) 0 refused package job: $*" | ledger_append 0
    die "refused: docs-only change: no package job runs for it. Run bash scripts/ci-gates.sh lane"
  fi
fi
sha=$(git rev-parse HEAD)
tree=$(git rev-parse 'HEAD^{tree}')
ledger_start

joined() (
  IFS=,
  echo "$*"
)

# record <verdict> <package>...: the evidence line. A refused line also names not_run= and reason= from the
# not_run and reasons arrays.
record() {
  local verdict=$1 line extra=""
  if [ "$verdict" = refused ]; then
    extra=" not_run=$(joined "${not_run[@]}") reason=$(joined "${reasons[@]}")"
  fi
  line="gate-packages $verdict sha=$sha tree=$tree packages=$(joined "${@:2}")$extra reused=$reused time=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "$line"
  if [ -n "$evidence" ]; then echo "$line" >>"$evidence"; fi
}

# The result stands only when HEAD is still the sha that started and no tracked file changed. A file the job itself
# leaves untracked does not void it.
finish() {
  local verdict=$1
  shift
  if [ "$(git rev-parse HEAD)" != "$sha" ] || ! clean --untracked-files=no; then
    echo "gate-packages: HEAD or the tree changed during the job (started at $sha), so the result is void" >&2
    ledger_status=void
    record void "$@"
    exit 3
  fi
  if [ "$reused" -gt 0 ] && [ "$(proof_ids | cut -d ' ' -f 2)" != "$toolchain" ]; then
    echo "gate-packages: the host toolchain changed during the job, and $reused binaries were reused, so the result is void" >&2
    ledger_status=void
    record void "$@"
    exit 3
  fi
  ledger_status="done"
  record "$verdict" "$@"
  case "$verdict" in
    pass) exit 0 ;;
    refused) exit 4 ;;
  esac
  exit 1
}

# Runs that did not run: the packages they would have tested, and why (floor, empty, fast-refused).
not_run=()
reasons=()
add_reason() {
  local r
  for r in "${reasons[@]}"; do [ "$r" = "$1" ] && return 0; done
  reasons+=("$1")
}

# hand_run <kind> <command...>: one hand run, its output shown as it comes and kept in a temp file, then classified.
# Sets `ending` to pass, fail, refused or empty. kind is fast or packages: only a package run can be empty, since
# only a cargo test run prints `test result:` lines.
mkdir -p "$HOME/tmp"
run_out=$(mktemp "$HOME/tmp/gate-packages-run.XXXXXX") || die "cannot make a temp file under $HOME/tmp"
plans=$(mktemp -d "$HOME/tmp/gate-packages-plan.XXXXXX") || die "cannot make a temp dir under $HOME/tmp"
trap 'ledger_end; rm -rf "$run_out" "$plans"' EXIT
run_name=""
hand_run() {
  local kind=$1 rc began
  shift
  printf -v began '%(%s)T' -1
  [ "$kind" = fast ] || run_open="::forge-gate:: start $began $run_name"
  "${hand[@]}" "$@" 2>&1 | tee "$run_out"
  rc=${PIPESTATUS[0]}
  if [ "$rc" = 3 ] && grep -q '^host-run: refused:' "$run_out"; then
    ending=refused
  elif [ "$rc" != 0 ]; then
    ending=fail
  elif [ "$kind" = packages ] && ! grep -q 'test result:' "$run_out"; then
    ending=empty
  elif [ "$kind" = nextest ] && ! grep -qE 'Starting [1-9][0-9]* tests? across' "$run_out"; then
    ending=empty
  else
    ending=pass
  fi
  if [ -n "$run_open" ]; then
    run_open=""
    run_marks+=("::forge-gate:: end $(date +%s) $(($(date +%s) - began)) ${ending/pass/ok} $run_name")
  fi
}

hand=(bash scripts/host-run.sh)
reused=0
toolchain=""
proof_ids() { "${hand[@]}" proof-ids 2>/dev/null; }
skip=$(FORGE_DOCKER_API_CHILD=1 sh ci/not-run-in-ci.sh --skip-args) || die "ci/not-run-in-ci.sh --skip-args failed"
read -r -a skip_args <<<"$(echo "$skip" | tr '\n' ' ')"

# The ctl package names, read before the fast gate so a missing tool stops the job before anything runs. The parse
# uses python3, not jq: a jq parse once read no names in the CI image, which has none.
command -v python3 >/dev/null 2>&1 || die "python3 is not on PATH: it parses cargo metadata"
meta=$(cargo metadata --no-deps --format-version 1) || die "cargo metadata failed"
names=$(printf '%s' "$meta" | python3 -c '
import json, sys
for p in json.load(sys.stdin)["packages"]:
    if "/ctl/" in p["manifest_path"]:
        print("ctl", p["name"])
    libs = {"lib", "rlib", "proc-macro"}
    if any(t.get("doctest") and libs & set(t.get("kind", [])) for t in p.get("targets", [])):
        print("doc", p["name"])
') || die "python3 could not parse the cargo metadata output"
ctl_names=" $(echo "$names" | sed -n 's/^ctl //p' | tr '\n' ' ') "
doc_names=" $(echo "$names" | sed -n 's/^doc //p' | tr '\n' ' ') "
[ -n "${ctl_names// /}" ] || die "cargo metadata named no ctl package"

if [ "$runner" = nextest ]; then
  "${hand[@]}" cargo nextest --version >/dev/null 2>&1 ||
    die "cargo nextest does not run on this host: install the version ci/Dockerfile pins, and check the disk floor"
fi

echo "== fast gate at $sha"
hand_run fast bash scripts/ci-gates.sh fast
case "$ending" in
  refused)
    echo "gate-packages: the fast gate did not run: fast-refused (scripts/host-run.sh refused it)" >&2
    not_run=("$@")
    add_reason fast-refused
    echo "== NOT RUN (a refused run is not a failed test: free the cause and run the job again)"
    finish refused
    ;;
  fail)
    echo "== fast gate FAILED"
    finish fail "$@"
    ;;
esac

# The ids a proof carries, and the input fingerprint of each package. Without the ids nothing is reused or proven.
ids=$(proof_ids) || ids=""
if [ -n "$ids" ] && [ "${ids%% *}" = "$tree" ]; then
  toolchain=${ids#* }
  printf '%s' "$meta" >"$plans/meta.json"
  trunk=${CI_TRUNK:-${CI_BASE:-main}}
  if [ -z "${CI_TRUNK:-}${CI_BASE:-}" ] && ! git rev-parse --verify -q "$trunk^{commit}" >/dev/null &&
    git rev-parse --verify -q "origin/$trunk^{commit}" >/dev/null; then
    trunk=origin/$trunk
  fi
  if ! python3 scripts/gate-proofs.py fingerprints --meta "$plans/meta.json" --trunk "$trunk" --toolchain "$toolchain" \
    --runner "$runner" --skip="$skip" "$@" >"$plans/fingerprints.json"; then
    toolchain=""
  fi
fi
[ -n "$toolchain" ] || echo "gate-packages: no tree id, toolchain id or fingerprints, so every binary starts and no proof is written" >&2
# Which recorded passes count: this tree's, and those with the same inputs on another tree.
reuse=tree,closure
[ "${CI_CLOSURE_SELECT:-on}" != off ] || reuse=tree
[ "${CI_RERUN_FAILED_ONLY:-on}" != off ] || reuse=""
[ "${CI_FULL:-0}" != 1 ] || reuse=""

# plan_lane <reuse> <package>...: which binaries of the lane start, as files in $plan. Returns 1 with no plan, and then
# everything starts.
plan_lane() {
  local with=$1
  shift
  plan=$plans/lane
  rm -rf "$plan"
  lane_reused=0
  [ -n "$toolchain" ] || return 1
  mkdir "$plan" && python3 scripts/gate-proofs.py plan --meta "$plans/meta.json" --fingerprints "$plans/fingerprints.json" \
    --root "$HOME/tmp/monorepo-gate-proofs" --tree "$tree" --toolchain "$toolchain" --sha "$sha" --runner "$runner" \
    --skip="$skip" --reuse="$with" --out "$plan" "$@" >"$plan/said" || { rm -rf "$plan"; return 1; }
  lane_reused=$(sed -n 's/^reused=//p' "$plan/said")
  case "$lane_reused" in '' | *[!0-9]*) lane_reused=0; rm -rf "$plan"; return 1 ;; esac
  sed '/^reused=/d' "$plan/said"
}

other=()
ctl=()
for p in "$@"; do
  if [[ "$ctl_names" == *" $p "* ]]; then ctl+=("$p"); else other+=("$p"); fi
done

# named <cargo args>: the packages and target filters of a run, for its line in the ledger.
named() {
  local a out=()
  for a in "$@"; do [ "$a" = -p ] || out+=("$a"); done
  echo "${out[*]}"
}
# plan_file <run>: the plan of one run, for scripts/host-run.sh to write its proofs by. Empty with no plan.
plan_file() { [ ! -f "$plan/$1.json" ] || printf '%s' "$plan/$1.json"; }

# nextest_run <package>...: the nextest run, then the doc tests. Sets `ending` to the worse of the two. The names that
# passed only on a retry go to `flaky`.
flaky=()
nextest_run() {
  local a first=empty name filter="" args=() docs=() planned=0
  [ "$lane_reused" -eq 0 ] || first=pass
  [ -d "$plan" ] && planned=1
  for a in "${skip_args[@]}"; do
    [ "$a" = --skip ] || filter+="${filter:+ | }test(=$a)"
  done
  filter=${filter:+not ($filter)}
  for a in "$@"; do
    args+=(-p "$a")
    [[ "$doc_names" == *" $a "* ]] && docs+=(-p "$a")
  done
  if [ $planned = 1 ]; then
    args=() docs=()
    [ ! -f "$plan/nextest.args" ] || mapfile -t args <"$plan/nextest.args"
    [ ! -f "$plan/doc.args" ] || mapfile -t docs <"$plan/doc.args"
    # Only the binaries with no pass: the skip filter still holds inside them.
    if [ -s "$plan/filter" ]; then filter="($(<"$plan/filter"))${filter:+ & $filter}"; fi
  fi
  if [ ${#args[@]} -gt 0 ]; then
    run_name="$label (nextest): $(named "${args[@]}")"
    GATE_PACKAGE_PLAN=$(plan_file nextest) hand_run nextest cargo nextest run --profile gate --no-fail-fast --no-tests=warn --color=never \
      --test-threads="$threads" -E "${filter:-all()}" "${args[@]}" -- --exact "${skip_args[@]}"
    while IFS= read -r name; do
      [[ " ${flaky[*]} " == *" ${name// /::} "* ]] || flaky+=("${name// /::}")
    done < <(sed -nE 's/^ *FLAKY +[0-9]+\/[0-9]+ +\[[^]]*\] +(\([^)]*\) +)?//p' "$run_out")
    first=$ending
  fi
  ending=$first
  if [ "$first" = refused ] || [ ${#docs[@]} -eq 0 ]; then return; fi
  echo "== doc tests: ${docs[*]}"
  run_name="$label (doc tests): ${docs[*]}"
  GATE_PACKAGE_PLAN=$(plan_file doc) hand_run packages cargo test --doc --no-fail-fast "${docs[@]}" -- --test-threads="$threads" --exact "${skip_args[@]}"
  case "$first:$ending" in
    *:refused) ;;
    empty:* | *:empty) ending=empty ;;
    fail:*) ending=fail ;;
  esac
}

# lane_run <package>...: the runs of one lane by its plan. Sets `ending`. A lane with nothing to start passes, on the
# passes it reuses.
lane_run() {
  local a args=()
  if [ "$runner" = nextest ]; then
    nextest_run "$@"
    return
  fi
  for a in "$@"; do args+=(-p "$a"); done
  if [ -d "$plan" ]; then
    args=()
    [ ! -f "$plan/cargo.args" ] || mapfile -t args <"$plan/cargo.args"
  fi
  ending=empty
  [ "$lane_reused" -eq 0 ] || ending=pass
  if [ ${#args[@]} -gt 0 ]; then
    run_name="$label: $(named "${args[@]}")"
    GATE_PACKAGE_PLAN=$(plan_file cargo) hand_run packages cargo test --no-fail-fast "${args[@]}" -- --test-threads="$threads" --exact "${skip_args[@]}"
  fi
}

# package_run <label> <package>...: one lane, and its ending recorded.
failed=0
ran=" "
package_run() {
  local label=$1 why
  shift
  plan_lane "$reuse" "$@"
  lane_run "$@"
  if [ "$ending" = empty ] && [ "$lane_reused" -gt 0 ]; then
    # The binaries left to start held no test. That proves nothing, so the lane runs whole.
    echo "gate-packages: the narrowed $label ran no test, so every binary of the lane starts" >&2
    plan_lane "" "$@"
    lane_run "$@"
  fi
  reused=$((reused + lane_reused))
  # A reused binary leaves a line in the ledger too: it took no time, and its pass is a recorded one.
  if [ "$lane_reused" -gt 0 ]; then
    mapfile -t -O "${#run_marks[@]}" run_marks < <(sed -nE "s/^reused: (.*) from .*/::forge-gate:: end $(date +%s) 0 reused \\1/p" "$plan/said")
  fi
  case "$ending" in
    pass) ran+="$* " ;;
    fail)
      failed=1
      ran+="$* "
      ;;
    refused | empty)
      if [ "$ending" = refused ]; then
        why="floor (scripts/host-run.sh refused it: the disk is under its floor)"
        add_reason floor
      else
        why="empty (it exited 0 with no 'test result:' line, or nextest started no test, so no test binary ran)"
        add_reason empty
      fi
      echo "gate-packages: the $label did not run: $why" >&2
      not_run+=("$@")
      ;;
  esac
}
if [ ${#other[@]} -gt 0 ]; then
  echo "== package tests (one run): ${other[*]/#/-p }"
  package_run "package tests" "${other[@]}"
fi
if [ ${#ctl[@]} -gt 0 ]; then
  echo "== package tests (ctl run): ${ctl[*]/#/-p }"
  package_run "ctl package tests" "${ctl[@]}"
fi
for t in "${flaky[@]}"; do
  echo "gate-packages: flaky (passed on a retry): $t" >&2
  if [ -n "$evidence" ]; then echo "flaky sha=$sha test=$t" >>"$evidence"; fi
done
if [ $failed -ne 0 ]; then
  if [ "$runner" = nextest ]; then
    echo "== FAILED (see the FAIL, TIMEOUT and SIG lines of the nextest summary and any 'test result: FAILED' above)"
  else
    echo "== FAILED (see the 'test result: FAILED' and 'error: test failed' lines above)"
  fi
fi
if [ ${#not_run[@]} -gt 0 ]; then
  echo "== NOT RUN (a refused run is not a failed test: free the cause and run the job again)"
  ran_list=()
  for p in "$@"; do [[ "$ran" == *" $p "* ]] && ran_list+=("$p"); done
  finish refused "${ran_list[@]}"
fi
[ $failed -ne 0 ] && finish fail "$@"
echo "== ALL PACKAGES PASSED"
finish pass "$@"
