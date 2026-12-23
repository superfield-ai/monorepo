#!/usr/bin/env bash
# tests/gate-packages-selftest.sh — the gate helper scripts/gate-packages.sh (gate-batches-and-helper-in-repo,
# docs/engineering-strategy.md section 4, "Running gate jobs fast and right").
#
# The real script runs in a temp repository with a fake scripts/ci-image-hand-run.sh, a fake ci/not-run-in-ci.sh and
# a fake `cargo metadata`. The rules:
#   order    — the fast gate runs first, then one `cargo test --no-fail-fast` over every non-ctl package, then one
#              over the ctl packages, each with `-- --test-threads=4 --exact` and the skip args;
#   cap      — both package runs cap libtest at 4 test threads, GATE_PACKAGES_TEST_THREADS overrides it, and a
#              value that is not a positive integer is refused (exit 2) before anything runs, with no evidence
#              (gate-packages-caps-test-threads);
#   cap defeat — a copy that passes no --test-threads fails the cap case;
#   pass     — the evidence line says pass and names the sha and tree that ran, in the caller's file;
#   fast     — a failed fast gate stops the job before any package test, and the evidence says fail;
#   failure  — a failed package run still runs the ctl run, and the evidence says fail;
#   dirty    — a tree with uncommitted or untracked files is refused before anything runs;
#   moved    — a HEAD that moves during the job makes it void, and no pass line is written;
#   defeat   — a copy of the script without the end-of-job HEAD check writes pass for the moved case, and the moved
#              case then fails;
#   no jq    — every case runs with a `jq` that is not found, as in the CI image, which has no jq;
#   tool     — a python3 that is not found, or a failed `cargo metadata`, refuses the job (exit 2) before anything
#              runs and writes no evidence;
#   tool defeat — a copy without the parse and empty-name checks runs the fast gate in the tool case, and the case
#              then fails;
#   no package — a job with no package is refused (exit 2) before anything runs and writes no evidence;
#   refused ctl — a ctl run the hand run refuses (exit 3, the disk floor) makes the job refused (exit 4), with
#              not_run= and reason=floor, the stderr line, and no FAILED or PASSED line
#              (gate-packages-refused-run-is-not-a-result);
#   fast refused — a refused fast gate makes the job refused with every package in not_run= and no package run;
#   fail refused — a red package run plus a refused ctl run is refused, not fail, and prints FAILED and NOT RUN;
#   empty    — a package run that exits 0 with no `test result:` line is refused with reason=empty;
#   no pass  — no evidence file of a refused or empty job holds a pass line;
#   refused defeat — a copy that reads hand-run exit 3 as a failure fails the refused ctl case;
#   empty defeat — a copy without the `test result:` count fails the empty case;
#   nextest  — `--runner nextest` runs `cargo nextest run --profile gate` with the thread cap and skip args, then
#              `cargo test --doc` over the packages that have a doc-testable library, non-ctl then ctl
#              (gate-packages-runs-nextest);
#   flaky    — a test that passed on a retry leaves the job a pass and is named on stderr and in the evidence file,
#              and the verdict line stays last;
#   nextest failure, doc failure — a failed nextest run or a failed doc run makes the job fail, and the other runs
#              still run;
#   nextest empty — a nextest run that starts no test is refused with reason=empty;
#   no nextest — a CI image without cargo-nextest refuses the job (exit 2) before the fast gate;
#   runner   — an unknown --runner value is refused (exit 2) before anything runs;
#   doc defeat, skip defeat, flaky defeat — a copy that runs no doc test and a copy with no skip filter fail the
#              nextest case, and a copy that reads no FLAKY line fails the flaky case.
#   docs     — a docs-only change is refused (exit 2) before anything runs, a change with a Rust file is not, and
#              CI_DOCS_GUARD=off lets the docs-only one run (ci-docs-lane-without-cargo-and-docs-only-refusals);
#   docs defeat — a copy without the refusal runs the job, and the docs case then fails;
#   ledger   — through the real scripts/ci-image-hand-run.sh with a fake docker, a job appends its fast gate's lines and
#              one line per package run to the run ledger, each with the job `packages`, under both runners
#              (ci-run-ledger-and-waste-report);
#   ledger outcomes — a failed, refused, empty, void or cut-off package run reads as that, and never as ok, and a
#              refused docs-only job reads refused;
#   ledger defeat — a copy that passes no job name fails the ledger case, and a copy that does not mark a void job fails
#              the outcomes case.
# Wired into scripts/ci-gates.sh fast. Needs git and python3 with PyYAML; no network, no Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/gate-packages-selftest.XXXXXX")"
trap 'rm -rf "$T"' EXIT
fail() {
  echo "gate-packages-selftest: FAIL: $*" >&2
  exit 1
}

W="$T/wt"
mkdir -p "$W/scripts" "$W/ci" "$T/bin"
git -C "$W" init -q -b main
git -C "$W" config user.name t
git -C "$W" config user.email t@t
cat >"$W/scripts/ci-image-hand-run.sh" <<'HAND'
#!/usr/bin/env bash
# Fake hand run: log the command; fail fast on FAST_RC; refuse the fast gate on REFUSE_FAST; run DURING (a shell
# command) once, inside the first package run; refuse a cargo run that names a package in REFUSE_PKGS; fail one that
# names a package in FAIL_PKGS; print no `test result:` line for one that names a package in EMPTY_PKGS.
echo "$*" >>"$FAKE_LOG"
refuse() {
  echo "ci-image-hand-run: refused: 28 GB free is still under the 40 GB floor." >&2
  exit 3
}
if [ "$1 $2 $3" = "bash scripts/ci-gates.sh fast" ]; then
  [ -n "${REFUSE_FAST:-}" ] && refuse
  exit "${FAST_RC:-0}"
fi
if [ -n "${DURING:-}" ] && [ ! -e "$FAKE_LOG.during" ]; then : >"$FAKE_LOG.during"; eval "$DURING"; fi
if [ "$1 $2 $3" = "cargo nextest --version" ]; then exit "${NO_NEXTEST:-0}"; fi
if [ "$2" = nextest ]; then
  for a in "$@"; do for f in ${FAIL_PKGS:-}; do [ "$a" = "$f" ] && echo "    Starting 1 test across 1 binary" && exit 100; done; done
  for a in "$@"; do for f in ${EMPTY_PKGS:-}; do [ "$a" = "$f" ] && echo "    Starting 0 tests across 1 binary" && exit 0; done; done
  echo "    Starting 2 tests across 1 binary (1 test skipped)"
  [ -n "${FLAKY:-}" ] && echo "   FLAKY 2/3 [   0.004s] $FLAKY"
  exit 0
fi
if [ "$3" = --doc ]; then
  for a in "$@"; do for f in ${DOC_FAIL_PKGS:-}; do [ "$a" = "$f" ] && echo "test result: FAILED. 0 passed; 1 failed" && exit 101; done; done
fi
for a in "$@"; do for f in ${REFUSE_PKGS:-}; do [ "$a" = "$f" ] && refuse; done; done
for a in "$@"; do for f in ${FAIL_PKGS:-}; do [ "$a" = "$f" ] && echo "test result: FAILED. 0 passed; 1 failed" && exit 101; done; done
for a in "$@"; do for f in ${EMPTY_PKGS:-}; do [ "$a" = "$f" ] && echo "    Finished test profile" && exit 0; done; done
echo "test result: ok. 1 passed; 0 failed"
exit 0
HAND
cat >"$W/ci/not-run-in-ci.sh" <<'NR'
#!/bin/sh
[ -n "${FORGE_DOCKER_API_CHILD:-}" ] && [ "$1" = --skip-args ] && printf -- '--skip\nsome::row\n'
exit 0
NR
cat >"$T/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
[ "$1" = metadata ] || exit 2
echo '{"packages":[{"name":"alpha","manifest_path":"/r/alpha/Cargo.toml","targets":[{"kind":["lib"],"doctest":true}]},{"name":"beta","manifest_path":"/r/melt/beta/Cargo.toml"},{"name":"forgectl","manifest_path":"/r/ctl/Cargo.toml","targets":[{"kind":["bin"],"doctest":false}]},{"name":"a","manifest_path":"/r/a/Cargo.toml"},{"name":"ctl-b","manifest_path":"/r/ctl/b/Cargo.toml"}]}'
CARGO
# The CI image has no jq: a jq on this PATH answers "not found", so any use of it fails every case.
printf '#!/bin/sh\necho "jq: command not found" >&2\nexit 127\n' >"$T/bin/jq"
mkdir -p "$T/nopy"
printf '#!/bin/sh\necho "python3: command not found" >&2\nexit 127\n' >"$T/nopy/python3"
chmod +x "$T/bin/cargo" "$T/bin/jq" "$T/nopy/python3"
printf 'scripts/gate-packages.sh\n' >"$W/.gitignore"
git -C "$W" add -A
git -C "$W" commit -q -m base

# gp <script> [VAR=value...] -- <args>: one job; stdout in $T/out, stderr in $T/err, exit code in $rc, hand-run log
# in $T/log.
gp() {
  local script=$1
  shift
  local envs=()
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift
  rm -f "$T/log" "$T/log.during"
  : >"$T/log"
  cp "$script" "$W/scripts/gate-packages.sh"
  rc=0
  (cd "$W" && env PATH="${PREPATH:-}$T/bin:$PATH" FAKE_LOG="$T/log" "${envs[@]}" bash scripts/gate-packages.sh "$@" >"$T/out" 2>"$T/err") || rc=$?
}
GP="$ROOT/scripts/gate-packages.sh"

# order and pass
gp "$GP" -- --evidence "$T/ev/pass.txt" alpha forgectl beta
[ "$rc" = 0 ] || fail "pass: exit $rc: $(cat "$T/out" "$T/err")"
want="bash scripts/ci-gates.sh fast
cargo test --no-fail-fast -p alpha -p beta -- --test-threads=4 --exact --skip some::row
cargo test --no-fail-fast -p forgectl -- --test-threads=4 --exact --skip some::row"
[ "$(cat "$T/log")" = "$want" ] || fail "order: the hand runs were:
$(cat "$T/log")"
head=$(git -C "$W" rev-parse HEAD)
tree=$(git -C "$W" rev-parse 'HEAD^{tree}')
grep -qE "^gate-packages pass sha=$head tree=$tree packages=alpha,forgectl,beta time=[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}Z$" "$T/ev/pass.txt" ||
  fail "pass: evidence line: $(cat "$T/ev/pass.txt")"

# cap: both package runs carry the thread cap, the default 4 or the variable's value.
cap() {
  local n value
  for value in "" 2 12; do
    n=${value:-4}
    gp "$1" GATE_PACKAGES_TEST_THREADS="$value" -- alpha forgectl
    [ "$rc" = 0 ] || return 1
    [ "$(grep -c '^cargo test ' "$T/log")" = 2 ] || return 1
    [ "$(grep -c "^cargo test .* -- --test-threads=$n --exact --skip some::row\$" "$T/log")" = 2 ] || return 1
  done
}
cap "$GP" || fail "cap: exit $rc, ran: $(cat "$T/log"), output: $(cat "$T/out" "$T/err")"
for bad in 0 -1 abc 4x 04; do
  gp "$GP" GATE_PACKAGES_TEST_THREADS="$bad" -- --evidence "$T/ev/cap.txt" alpha
  [ "$rc" = 2 ] && grep -q "GATE_PACKAGES_TEST_THREADS" "$T/err" && [ ! -s "$T/log" ] && [ ! -e "$T/ev/cap.txt" ] ||
    fail "cap: value '$bad' gave exit $rc, ran: $(cat "$T/log"), output: $(cat "$T/out" "$T/err")"
done

# cap defeat: a copy that passes no --test-threads.
sed 's/ --test-threads="$threads"//' "$GP" >"$T/defeat-cap.sh"
cmp -s "$GP" "$T/defeat-cap.sh" && fail "cap defeat: the sed changed nothing"
if cap "$T/defeat-cap.sh"; then fail "cap defeat: the cap case passed without --test-threads"; fi

# fast
gp "$GP" FAST_RC=1 -- --evidence "$T/ev/fast.txt" alpha
[ "$rc" = 1 ] || fail "fast: exit $rc"
[ "$(cat "$T/log")" = "bash scripts/ci-gates.sh fast" ] || fail "fast: a package ran after the fast gate failed: $(cat "$T/log")"
grep -q "^gate-packages fail sha=$head " "$T/ev/fast.txt" || fail "fast: evidence: $(cat "$T/ev/fast.txt")"

# failure
gp "$GP" FAIL_PKGS=alpha -- --evidence "$T/ev/failure.txt" alpha forgectl
[ "$rc" = 1 ] || fail "failure: exit $rc"
grep -q -- "-p forgectl" "$T/log" || fail "failure: the ctl run did not run after a failed package run"
grep -q "^gate-packages fail sha=$head " "$T/ev/failure.txt" || fail "failure: evidence: $(cat "$T/ev/failure.txt")"

# dirty
echo new >"$W/untracked.txt"
gp "$GP" -- --evidence "$T/ev/dirty.txt" alpha
[ "$rc" = 2 ] || fail "dirty: exit $rc, wanted the refusal 2"
[ ! -s "$T/log" ] || fail "dirty: something ran: $(cat "$T/log")"
[ ! -e "$T/ev/dirty.txt" ] || fail "dirty: evidence was written"
rm "$W/untracked.txt"

# moved: a commit lands in the worktree during the first package run.
moved() {
  gp "$1" DURING="echo x >>'$W/moved.txt'; git -C '$W' add moved.txt; git -C '$W' commit -q -m moved" -- \
    --evidence "$T/ev/moved.txt" alpha
  git -C "$W" reset -q --hard "$head"
  [ "$rc" = 3 ] || return 1
  grep -q "^gate-packages void sha=$head " "$T/ev/moved.txt" || return 1
  if grep -q "^gate-packages pass" "$T/ev/moved.txt"; then return 1; fi
  rm -f "$T/ev/moved.txt"
}
moved "$GP" || fail "moved: exit $rc, evidence: $(cat "$T/ev/moved.txt" 2>/dev/null)"

# defeat: without the end-of-job HEAD check the moved case writes pass, and the case fails.
sed 's/if \[ "$(git rev-parse HEAD)" != "$sha" \] || /if /' "$GP" >"$T/defeat.sh"
cmp -s "$GP" "$T/defeat.sh" && fail "defeat: the sed changed nothing, so the defeat run proves nothing"
if moved "$T/defeat.sh"; then fail "defeat: the moved case passed without the HEAD check"; fi
# tool: a missing python3 or a failed cargo metadata stops the job before the fast gate and writes no evidence.
tool() {
  rm -f "$T/ev/tool.txt"
  PREPATH="$T/nopy:" gp "$1" -- --evidence "$T/ev/tool.txt" alpha forgectl
  [ "$rc" = 2 ] && [ ! -s "$T/log" ] && [ ! -e "$T/ev/tool.txt" ]
}
tool "$GP" || fail "tool: no python3 gave exit $rc, ran: $(cat "$T/log"), output: $(cat "$T/out" "$T/err")"
mv "$T/bin/cargo" "$T/cargo.real"
printf '#!/bin/sh\nexit 101\n' >"$T/bin/cargo"
chmod +x "$T/bin/cargo"
gp "$GP" -- --evidence "$T/ev/meta.txt" alpha
mv "$T/cargo.real" "$T/bin/cargo"
[ "$rc" = 2 ] && [ ! -s "$T/log" ] && [ ! -e "$T/ev/meta.txt" ] ||
  fail "tool: a failed cargo metadata gave exit $rc, ran: $(cat "$T/log")"

# tool defeat: without the parse and empty-name checks a missing python3 lets the fast gate run.
sed -e 's/) || die "python3 could not parse the cargo metadata output"/)/' \
  -e '/^command -v python3/d' -e '/die "cargo metadata named no ctl package"/d' "$GP" >"$T/defeat-tool.sh"
cmp -s "$GP" "$T/defeat-tool.sh" && fail "tool defeat: the sed changed nothing"
if tool "$T/defeat-tool.sh"; then fail "tool defeat: the tool case passed without the checks"; fi

# no package: refused before anything runs, with no evidence.
gp "$GP" -- --evidence "$T/ev/nopkg.txt"
[ "$rc" = 2 ] && grep -q "name at least one package" "$T/err" && [ ! -s "$T/log" ] && [ ! -e "$T/ev/nopkg.txt" ] ||
  fail "no package: exit $rc, ran: $(cat "$T/log"), output: $(cat "$T/out" "$T/err")"

# not_run_line <file> <packages> <not_run> <reason>: the file's last line is the refused line for HEAD.
not_run_line() {
  local last
  last=$(tail -n 1 "$1" 2>/dev/null)
  [[ "$last" =~ ^gate-packages\ refused\ sha=$head\ tree=$tree\ packages=$2\ not_run=$3\ reason=$4\ time=[0-9T:Z-]+$ ]]
}

# refused ctl: the hand run refuses the ctl run only.
refused_ctl() {
  gp "$1" REFUSE_PKGS=ctl-b -- --evidence "$T/ev/refused-ctl.txt" a ctl-b
  [ "$rc" = 4 ] || return 1
  not_run_line "$T/ev/refused-ctl.txt" a ctl-b floor || return 1
  grep -q "the ctl package tests did not run" "$T/err" || return 1
  if grep -q "^== FAILED" "$T/out" || grep -q "^== ALL PACKAGES PASSED" "$T/out"; then return 1; fi
  grep -q "^== NOT RUN" "$T/out"
}
refused_ctl "$GP" || fail "refused ctl: exit $rc, evidence: $(cat "$T/ev/refused-ctl.txt" 2>/dev/null), output: $(cat "$T/out" "$T/err")"

# fast refused: no package run starts.
gp "$GP" REFUSE_FAST=1 -- --evidence "$T/ev/fast-refused.txt" alpha forgectl
[ "$rc" = 4 ] && not_run_line "$T/ev/fast-refused.txt" "" alpha,forgectl fast-refused &&
  [ "$(cat "$T/log")" = "bash scripts/ci-gates.sh fast" ] ||
  fail "fast refused: exit $rc, ran: $(cat "$T/log"), evidence: $(cat "$T/ev/fast-refused.txt" 2>/dev/null)"

# fail refused: a red non-ctl run and a refused ctl run.
gp "$GP" FAIL_PKGS=alpha REFUSE_PKGS=forgectl -- --evidence "$T/ev/fail-refused.txt" alpha forgectl
[ "$rc" = 4 ] && not_run_line "$T/ev/fail-refused.txt" alpha forgectl floor &&
  grep -q "^== FAILED" "$T/out" && grep -q "^== NOT RUN" "$T/out" ||
  fail "fail refused: exit $rc, evidence: $(cat "$T/ev/fail-refused.txt" 2>/dev/null), output: $(cat "$T/out")"

# empty: the non-ctl run exits 0 with no test result line.
empty_case() {
  gp "$1" EMPTY_PKGS=alpha -- --evidence "$T/ev/empty.txt" alpha forgectl
  [ "$rc" = 4 ] && not_run_line "$T/ev/empty.txt" forgectl alpha empty && grep -q "the package tests did not run" "$T/err"
}
empty_case "$GP" || fail "empty: exit $rc, evidence: $(cat "$T/ev/empty.txt" 2>/dev/null), output: $(cat "$T/out" "$T/err")"

# no pass: every evidence file of a refused or empty job, and every file holding a refused line, has no pass line.
for f in refused-ctl fast-refused fail-refused empty; do
  grep -q "^gate-packages refused " "$T/ev/$f.txt" || fail "no pass: $f.txt holds no refused line"
done
for f in "$T"/ev/*.txt; do
  if grep -q "^gate-packages refused " "$f" && grep -q "^gate-packages pass" "$f"; then
    fail "no pass: $f holds a pass line for a refused job: $(cat "$f")"
  fi
done

# refused defeat: a copy that reads hand-run exit 3 as a failed run.
sed 's/if \[ "$rc" = 3 \] && grep/if false \&\& grep/' "$GP" >"$T/defeat-refused.sh"
cmp -s "$GP" "$T/defeat-refused.sh" && fail "refused defeat: the sed changed nothing"
rm -f "$T/ev/refused-ctl.txt"
if refused_ctl "$T/defeat-refused.sh"; then fail "refused defeat: the refused ctl case passed with exit 3 read as a failure"; fi

# empty defeat: a copy without the test result count.
sed "s/elif \[ \"\$kind\" = packages \] && ! grep -q 'test result:' \"\$run_out\"; then/elif false; then/" "$GP" >"$T/defeat-empty.sh"
cmp -s "$GP" "$T/defeat-empty.sh" && fail "empty defeat: the sed changed nothing"
rm -f "$T/ev/empty.txt"
if empty_case "$T/defeat-empty.sh"; then fail "empty defeat: the empty case passed without the test result count"; fi
# nextest: the commands. The -E filter is what skips: nextest ignores --skip beside --exact. alpha has a library with doc tests; beta and forgectl have none.
nextest_case() {
  gp "$1" -- --evidence "$T/ev/nextest.txt" --runner nextest alpha forgectl beta
  [ "$rc" = 0 ] || return 1
  local run="cargo nextest run --profile gate --no-fail-fast --no-tests=warn --color=never --test-threads=4 -E not (test(=some::row))"
  [ "$(cat "$T/log")" = "cargo nextest --version
bash scripts/ci-gates.sh fast
$run -p alpha -p beta -- --exact --skip some::row
cargo test --doc --no-fail-fast -p alpha -- --test-threads=4 --exact --skip some::row
$run -p forgectl -- --exact --skip some::row" ] || return 1
  grep -qE "^gate-packages pass sha=$head tree=$tree packages=alpha,forgectl,beta time=[0-9T:Z-]+$" "$T/ev/nextest.txt"
}
nextest_case "$GP" || fail "nextest: exit $rc, ran: $(cat "$T/log"), output: $(cat "$T/out" "$T/err")"

flaky_case() {
  rm -f "$T/ev/flaky.txt"
  gp "$1" FLAKY="alpha::it timing::is_slow" -- --evidence "$T/ev/flaky.txt" --runner nextest alpha
  [ "$rc" = 0 ] || return 1
  grep -q "flaky (passed on a retry): alpha::it::timing::is_slow" "$T/err" || return 1
  [ "$(head -n 1 "$T/ev/flaky.txt")" = "flaky sha=$head test=alpha::it::timing::is_slow" ] || return 1
  tail -n 1 "$T/ev/flaky.txt" | grep -q "^gate-packages pass "
}
flaky_case "$GP" || fail "flaky: exit $rc, evidence: $(cat "$T/ev/flaky.txt"), output: $(cat "$T/out" "$T/err")"

gp "$GP" FAIL_PKGS=alpha -- --runner nextest alpha forgectl
[ "$rc" = 1 ] && grep -q -- "--doc" "$T/log" && grep -q "nextest run .* -p forgectl" "$T/log" ||
  fail "nextest failure: exit $rc, ran: $(cat "$T/log")"
gp "$GP" DOC_FAIL_PKGS=alpha -- --runner nextest alpha forgectl
[ "$rc" = 1 ] && grep -q "nextest run .* -p forgectl" "$T/log" || fail "doc failure: exit $rc, ran: $(cat "$T/log")"

rm -f "$T/ev/nx-empty.txt"
gp "$GP" EMPTY_PKGS=alpha -- --evidence "$T/ev/nx-empty.txt" --runner nextest alpha forgectl
[ "$rc" = 4 ] && not_run_line "$T/ev/nx-empty.txt" forgectl alpha empty ||
  fail "nextest empty: exit $rc, evidence: $(cat "$T/ev/nx-empty.txt"), output: $(cat "$T/out" "$T/err")"

gp "$GP" NO_NEXTEST=101 -- --evidence "$T/ev/nonx.txt" --runner nextest alpha
[ "$rc" = 2 ] && [ "$(cat "$T/log")" = "cargo nextest --version" ] && [ ! -e "$T/ev/nonx.txt" ] ||
  fail "no nextest: exit $rc, ran: $(cat "$T/log")"
gp "$GP" -- --runner pytest alpha
[ "$rc" = 2 ] && [ ! -s "$T/log" ] || fail "runner: exit $rc, ran: $(cat "$T/log")"

sed 's/^  hand_run packages cargo test --doc .*/  ending=pass/' "$GP" >"$T/defeat-doc.sh"
cmp -s "$GP" "$T/defeat-doc.sh" && fail "doc defeat: the sed changed nothing"
if nextest_case "$T/defeat-doc.sh"; then fail "doc defeat: the nextest case passed with no doc test run"; fi
sed 's/ -E "\${filter:-all()}"//' "$GP" >"$T/defeat-skip.sh"
cmp -s "$GP" "$T/defeat-skip.sh" && fail "skip defeat: the sed changed nothing"
if nextest_case "$T/defeat-skip.sh"; then fail "skip defeat: the nextest case passed with no skip filter"; fi
sed 's/\*FLAKY +/*NOTFLAKY +/' "$GP" >"$T/defeat-flaky.sh"
cmp -s "$GP" "$T/defeat-flaky.sh" && fail "flaky defeat: the sed changed nothing"
if flaky_case "$T/defeat-flaky.sh"; then fail "flaky defeat: the flaky case passed without reading FLAKY lines"; fi

# docs: trunk holds the real lane picker, and the branch changes one document.
unset CI_DOCS_GUARD CI_LANES CI_TRUNK
cp "$ROOT/scripts/ci-scope.sh" "$W/scripts/ci-scope.sh"
printf "ci:\n  profiles:\n    - name: docs\n      when_only: ['**/*.md']\n" >"$W/.forgectl.yaml"
git -C "$W" add -A
git -C "$W" commit -q -m "lane picker"
git -C "$W" checkout -q -b docs-only
echo doc >"$W/a.md"
git -C "$W" add -A
git -C "$W" commit -q -m docs
docs_case() {
  gp "$1" -- --evidence "$T/ev/docs.txt" alpha
  [ "$rc" = 2 ] && grep -q "^gate-packages: refused: docs-only change" "$T/err" && [ ! -s "$T/log" ] && [ ! -e "$T/ev/docs.txt" ]
}
docs_case "$GP" || fail "docs: exit $rc, ran: $(cat "$T/log"), output: $(cat "$T/out" "$T/err")"
gp "$GP" CI_DOCS_GUARD=off -- alpha
[ "$rc" = 0 ] && [ -s "$T/log" ] || fail "docs: CI_DOCS_GUARD=off gave exit $rc: $(cat "$T/out" "$T/err")"
sed 's/^if \[ "${CI_DOCS_GUARD:-on}" != off \] && /if false \&\& /' "$GP" >"$T/defeat-docs.sh"
cmp -s "$GP" "$T/defeat-docs.sh" && fail "docs defeat: the sed changed nothing"
if docs_case "$T/defeat-docs.sh"; then fail "docs defeat: the docs case passed without the refusal"; fi
echo 'fn main() {}' >"$W/main.rs"
git -C "$W" add -A
git -C "$W" commit -q -m code
gp "$GP" -- alpha
[ "$rc" = 0 ] && [ -s "$T/log" ] || fail "docs: a change with a Rust file gave exit $rc: $(cat "$T/out" "$T/err")"

# ledger: the real hand run and a fake docker that starts the command, so the fast gate's lines are the hand run's.
unset CI_LEDGER CI_LEDGER_JOB FORGECTL_CI_REPORT CI_FULL
cp "$W/scripts/ci-image-hand-run.sh" "$T/fake-hand.sh"
cp "$ROOT/scripts/ci-image-hand-run.sh" "$ROOT/scripts/ci-waste.sh" "$ROOT/scripts/gate-proofs.py" "$W/scripts/"
cat >"$W/scripts/ci-gates.sh" <<'GATES'
echo "::forge-gate:: start 1766000000 alpha step"
echo "::forge-gate:: end 1766000007 7 ok alpha step"
echo "::forge-gate:: end 1766000007 0 reused beta step"
GATES
cat >"$T/bin/docker" <<'DOCKER'
#!/usr/bin/env bash
if [ "$1" = image ]; then echo sha256:aaaa1111; exit; fi
while [ "$1" != sha256:aaaa1111 ]; do shift; done
case "$2 $3" in
  "bash scripts/ci-gates.sh") bash scripts/ci-gates.sh fast ;;
  "cargo nextest") echo "    Starting 2 tests across 1 binary" ;;
  *) echo "test result: ok. 1 passed; 0 failed" ;;
esac
DOCKER
chmod +x "$T/bin/docker"
git -C "$W" add -A
git -C "$W" commit -q -m "real hand run"
L="$T/ledger.tsv"
# ledger_is <row>...: the ledger holds exactly these rows, `job|check|seconds|how|result`, for HEAD and its tree. A
# package run's seconds are its own, so its row says `s` there.
ledger_is() {
  local ids
  ids="$(git -C "$W" rev-parse 'HEAD^{tree}')|$(git -C "$W" rev-parse HEAD)|${LANE:-code}"
  printf "$ids|%s\n" "$@" | diff - <(cut -f 2- "$L" | tr '\t' '|' | sed -E 's/^(.*tests[^|]*)\|[0-9]+\|ran/\1|s|ran/') >&2
}
ledger_case() { # ledger_case <script>
  rm -f "$L"
  gp "$1" HOME="$T/home" CI_LEDGER_FILE="$L" MONOREPO_HAND_RUN_FLOOR_GB=0 -- alpha forgectl beta
  [ "$rc" = 0 ] || return 1
  ledger_is "packages|alpha step|7|ran|ok" "packages|beta step|0|reused|ok" \
    "packages|package tests: alpha beta|s|ran|ok" "packages|ctl package tests: forgectl|s|ran|ok" || return 1
  rm -f "$L"
  gp "$1" HOME="$T/home" CI_LEDGER_FILE="$L" MONOREPO_HAND_RUN_FLOOR_GB=0 -- --runner nextest alpha forgectl
  [ "$rc" = 0 ] || return 1
  ledger_is "packages|alpha step|7|ran|ok" "packages|beta step|0|reused|ok" \
    "packages|package tests (nextest): alpha|s|ran|ok" "packages|package tests (doc tests): -p alpha|s|ran|ok" \
    "packages|ctl package tests (nextest): forgectl|s|ran|ok"
}
ledger_case "$GP" || fail "ledger: exit $rc, ledger: $(cat "$L"), output: $(cat "$T/err")"
gp "$GP" HOME="$T/home" CI_LEDGER_FILE="$T/off.tsv" CI_LEDGER=off MONOREPO_HAND_RUN_FLOOR_GB=0 -- alpha
[ "$rc" = 0 ] && [ ! -e "$T/off.tsv" ] || fail "ledger: CI_LEDGER=off gave exit $rc or a line"
sed -e '/^export CI_LEDGER_JOB=packages$/d' -e 's/ start --job packages/ start/' "$GP" >"$T/defeat-job.sh"
cmp -s "$GP" "$T/defeat-job.sh" && fail "ledger defeat: the sed changed nothing"
if ledger_case "$T/defeat-job.sh" 2>/dev/null; then fail "ledger defeat: the ledger case passed with no job name"; fi

# ledger outcomes: the fake hand run again, which records nothing itself.
cp "$T/fake-hand.sh" "$W/scripts/ci-image-hand-run.sh"
git -C "$W" commit -q -am "fake hand run"
outcome() { # outcome <exit code> [VAR=value...] -- <row>...: one job over alpha and forgectl
  local want=$1 envs=()
  shift
  while [ "$1" != -- ]; do envs+=("$1"); shift; done
  shift
  rm -f "$L"
  gp "${SCRIPT:-$GP}" CI_LEDGER_FILE="$L" "${envs[@]}" -- alpha forgectl
  [ "$rc" = "$want" ] || { echo "exit $rc, wanted $want" >&2; return 1; }
  ledger_is "$@"
}
a="packages|package tests: alpha" c="packages|ctl package tests: forgectl"
outcome 1 FAIL_PKGS=alpha -- "$a|s|ran|fail" "$c|s|ran|ok" || fail "ledger outcomes: fail"
outcome 4 REFUSE_PKGS=forgectl -- "$a|s|ran|ok" "$c|0|not-run|refused" || fail "ledger outcomes: refused"
outcome 4 EMPTY_PKGS=alpha -- "$a|s|ran|empty" "$c|s|ran|ok" || fail "ledger outcomes: empty"
outcome 0 DURING="echo x >left.txt" -- "$a|s|ran|ok" "$c|s|ran|ok" || fail "ledger outcomes: an untracked file"
rm "$W/left.txt"
sed 's/^export CI_LEDGER_JOB=packages$/&\necho $$ >"$FAKE_LOG.pid"/' "$GP" >"$T/with-pid.sh"
SCRIPT="$T/with-pid.sh" outcome 143 DURING='kill -TERM "$(cat "$FAKE_LOG.pid")"; sleep 1' -- "$a|s|ran|killed" ||
  fail "ledger outcomes: killed"
void_case() { # void_case <script>: HEAD moves during the job; the lines name the sha that started
  local start rc_case=0
  start=$(git -C "$W" rev-parse HEAD)
  rm -f "$L"
  gp "$1" CI_LEDGER_FILE="$L" DURING="git commit -q --allow-empty -m moved" -- alpha forgectl
  git -C "$W" reset -q --hard "$start"
  [ "$rc" = 3 ] || return 1
  ledger_is "$a|s|ran|void" "$c|s|ran|void" || rc_case=1
  return $rc_case
}
void_case "$GP" || fail "ledger outcomes: void"
sed '/^    ledger_status=void$/d' "$GP" >"$T/defeat-void.sh"
cmp -s "$GP" "$T/defeat-void.sh" && fail "ledger defeat: the void sed changed nothing"
if void_case "$T/defeat-void.sh" 2>/dev/null; then fail "ledger defeat: the void case passed with no void mark"; fi
git -C "$W" checkout -q main
cp "$ROOT/scripts/ci-waste.sh" "$W/scripts/"
git -C "$W" add -A
git -C "$W" commit -q -m "ledger on trunk"
git -C "$W" checkout -q -b docs-again
echo doc >"$W/b.md"
git -C "$W" add -A
git -C "$W" commit -q -m docs
LANE=docs outcome 2 -- "packages|package job: alpha forgectl|0|not-run|refused" || fail "ledger outcomes: docs"
echo "gate-packages-selftest: ok (ledger, ledger outcomes, ledger defeat, docs, docs defeat, nextest, flaky, nextest failure, doc failure, nextest empty, no nextest, runner, doc defeat, skip defeat, flaky defeat, order, pass, cap, cap defeat, fast, failure, dirty, moved, defeat, no jq, tool, tool defeat, no package, refused ctl, fast refused, fail refused, empty, no pass, refused defeat, empty defeat)"
