#!/usr/bin/env bash
# tests/ci-waste-selftest.sh — the run ledger and the waste report (ci-run-ledger-and-waste-report,
# docs/technical/ci-strategy.md "Measuring waste").
#
# The gate runs are the real scripts/ci-gates.sh with its steps replaced by stub steps, in a temp repository, on the host
# and through the real scripts/ci-image-hand-run.sh with a fake `docker`. The rules:
#   host     — a host run appends one line per step with the nine fields, and the seconds of each end marker;
#   lane     — unknown with no scripts/ci-scope.sh, else what that script prints;
#   off      — CI_LEDGER=off appends nothing, and so does a forgectl CI run with no CI_LEDGER_FILE;
#   nested   — a gate script a step runs records nothing of its own;
#   host reuse — a step a host run reuses from its own proof reads reused;
#   outcome  — a failed step reads fail, a step a signal cut off reads killed, and a run whose tree changed reads void,
#              each with the run's exit code kept;
#   readonly — a ledger that cannot be written gives one warning and keeps the exit code;
#   image    — a run in the image is recorded on the host after the container exits, reused steps as reused, with the
#              tree id of its proofs; a run the disk floor refuses, a run whose container never started a step and a run
#              cut off in the container are recorded as that;
#   append   — 40 concurrent appends leave 40 whole lines, and a torn last line is not joined to the next one;
#   report   — the sums of a fixture, --since, and a torn line that is counted and named;
#   defeats  — a report that counts a reused line as ran, a report that counts a run after a fail as a repeat, an append
#              with no lock and a host run that reads a cut-off step as ok each fail their case.
# Its cases for scripts/gate-packages.sh are in tests/gate-packages-selftest.sh.
# Wired into scripts/ci-gates.sh fast. Needs git and python3; no network, no Docker.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/ci-waste-selftest.XXXXXX")"
trap 'chmod -R u+w "$T" 2>/dev/null; rm -rf "$T"' EXIT
fail() {
  echo "ci-waste-selftest: FAIL: $*" >&2
  exit 1
}
unset CI_LEDGER CI_LEDGER_JOB CI_TRUNK CI_LANES CI_FULL FORGECTL_CI_REPORT GATE_PROOF_DIR GATE_TREE_ID GATE_IMAGE_ID
# Host proofs are off, so each host run runs its steps. The `host reuse` case turns them on.
export HOME="$T/home" CI_LEDGER_FILE="$T/ledger/ledger.tsv" CI_HOST_PROOFS=off
L=$CI_LEDGER_FILE
W="$T/wt"
mkdir -p "$HOME" "$T/bin" "$W/scripts"
WASTE="$ROOT/scripts/ci-waste.sh"

# stub_gates FROM TO: scripts/ci-gates.sh up to its finish trap, then the stub steps, then the script's own last lines.
stub_gates() {
  sed '/^trap finish EXIT/q' "$1" >"$2"
  cat >>"$2" <<'STEPS'
checks=0
if step "alpha" check; then sleep "${SLOW:-0}"; fi
step "beta two"
[ -z "${NESTED:-}" ] || NESTED="" bash scripts/ci-gates.sh docs
[ -z "${TOUCH:-}" ] || echo x >new.txt
[ -z "${KILL:-}" ] || kill -TERM $$
[ "${FAIL_BETA:-0}" = 0 ]
step "gamma"
STEPS
  sed -n '/^end_step$/,$p' "$1" >>"$2"
}
stub_gates "$ROOT/scripts/ci-gates.sh" "$W/scripts/ci-gates.sh"
grep -q '^gate_done=1$' "$W/scripts/ci-gates.sh" || fail "the stub gate script lacks the last line of the real one"
cp "$ROOT/scripts/blocking-stdio.sh" "$ROOT/scripts/gate-proofs.py" "$ROOT/scripts/ci-image-hand-run.sh" "$WASTE" "$W/scripts/"
git -C "$W" init -q -b main
git -C "$W" config user.name t
git -C "$W" config user.email t@t
git -C "$W" add -A
git -C "$W" commit -q -m base
sha=$(git -C "$W" rev-parse HEAD)
tree=$(git -C "$W" rev-parse 'HEAD^{tree}')

# in_w [VAR=value...] <command...>: run in the temp repository; output in $T/out and $T/err, exit code in $rc.
in_w() {
  rc=0
  (cd "$W" && export PATH="$T/bin:$PATH" MONOREPO_HAND_RUN_FLOOR_GB=0 && exec env "$@") >"$T/out" 2>"$T/err" || rc=$?
}
# lines: the ledger without its time and seconds, which differ from run to run.
lines() { cut -f 2-6,8,9 "$L"; }
# want CASE LANE JOB "<check>|<how>|<result>"...: the ledger holds exactly these lines, for tree and HEAD.
want() {
  local name=$1 lane=$2 job=$3 row
  shift 3
  for row in "$@"; do printf '%s\t%s\t%s\t%s\t%s\n' "$tree" "$sha" "$lane" "$job" "${row//|/$'\t'}"; done >"$T/want"
  lines | diff "$T/want" - >"$T/diff" || { echo "$name: the ledger differs: $(cat "$T/diff" "$T/err")" >&2; return 1; }
  awk -F'\t' 'NF != 9 || $1 !~ /^20[0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9]Z$/ { exit 1 }' "$L" ||
    { echo "$name: a line lacks a field: $(cat "$L")" >&2; return 1; }
}
# same_seconds: the ledger's seconds are those of the end markers in the run's output.
same_seconds() { diff <(sed -n 's/^::forge-gate:: end [0-9]* \([0-9]*\) .*/\1/p' "$T/out") <(cut -f 7 "$L"); }

rm -rf "$T/ledger"
in_w SLOW=1 bash scripts/ci-gates.sh fast
[ "$rc" = 0 ] || fail "host: exit $rc: $(cat "$T/err")"
want host unknown fast "alpha|ran|ok" "beta two|ran|ok" "gamma|ran|ok" || fail host
same_seconds || fail "host: the seconds differ from the end markers"
[ "$(sed -n 1p "$L" | cut -f 7)" -ge 1 ] || fail "host: the first step took a second and the line says none"
echo "ok: host"

# host reuse: a step a host run reuses from its own proof reads reused, not ran.
if [ ! -e /.dockerenv ]; then
  for tool in rustc cargo; do printf '#!/bin/sh\necho stub\n' >"$T/bin/$tool" && chmod +x "$T/bin/$tool"; done
  in_w CI_HOST_PROOFS=on bash scripts/ci-gates.sh fast
  rm "$L"
  in_w CI_HOST_PROOFS=on bash scripts/ci-gates.sh fast
  [ "$rc" = 0 ] || fail "host reuse: exit $rc: $(cat "$T/err")"
  want "host reuse" unknown fast "alpha|reused|ok" "beta two|ran|ok" "gamma|ran|ok" || fail "host reuse"
  rm "$T/bin/rustc" "$T/bin/cargo"
fi
echo "ok: host reuse"

for lane in docs code; do
  rm "$L"
  printf 'echo lane=%s\necho "code: a.rs: not a document"\n' "$lane" >"$W/scripts/ci-scope.sh"
  git -C "$W" add -A && git -C "$W" commit -q -m "$lane"
  sha=$(git -C "$W" rev-parse HEAD) tree=$(git -C "$W" rev-parse 'HEAD^{tree}')
  in_w bash scripts/ci-gates.sh lane
  job=fast
  [ "$lane" = code ] || job=docs
  want "lane $lane" "$lane" "$job" "alpha|ran|ok" "beta two|ran|ok" "gamma|ran|ok" || fail "lane $lane"
done
echo "ok: lane"

rm "$L"
in_w CI_LEDGER=off bash scripts/ci-gates.sh fast
[ "$rc" = 0 ] && [ ! -e "$L" ] || fail "off: exit $rc, or a line was appended"
in_w -u CI_LEDGER_FILE FORGECTL_CI_REPORT="$T/report" bash scripts/ci-gates.sh fast
[ "$rc" = 0 ] && [ ! -e "$HOME/tmp/monorepo-ci-ledger" ] || fail "off: a forgectl CI run appended a line"
if [ ! -e /.dockerenv ]; then
  in_w -u CI_LEDGER_FILE bash scripts/ci-gates.sh fast
  [ "$(wc -l <"$HOME/tmp/monorepo-ci-ledger/ledger.tsv")" = 3 ] || fail "off: the default ledger lacks the run"
fi
echo "ok: off"

in_w NESTED=1 bash scripts/ci-gates.sh fast
[ "$rc" = 0 ] && [ "$(wc -l <"$L")" = 3 ] || fail "nested: exit $rc, ledger: $(cat "$L")"
echo "ok: nested"

rm "$L"
in_w FAIL_BETA=1 bash scripts/ci-gates.sh fast
[ "$rc" = 1 ] || fail "outcome: a failed step gave exit $rc"
want fail code fast "alpha|ran|ok" "beta two|ran|fail" || fail "outcome"
killed() {
  rm -f "$L"
  in_w KILL=1 bash "$1" fast
  [ "$rc" = 143 ] || { echo "a killed run gave exit $rc" >&2; return 1; }
  want killed code fast "alpha|ran|ok" "beta two|ran|killed"
}
killed scripts/ci-gates.sh || fail "outcome"
rm "$L"
in_w TOUCH=1 bash scripts/ci-gates.sh fast
rm "$W/new.txt"
[ "$rc" = 0 ] || fail "outcome: a changed tree gave exit $rc"
want void code fast "alpha|ran|void" "beta two|ran|void" "gamma|ran|void" || fail "outcome"
echo "ok: outcome"

# Defeat run: a host run that does not tell append it was cut off reads the killed step as ok.
sed '/then ended=cut; fi$/d' "$W/scripts/ci-gates.sh" >"$W/scripts/defeat.sh"
cmp -s "$W/scripts/ci-gates.sh" "$W/scripts/defeat.sh" && fail "cut defeat: the edit changed nothing"
mv "$W/scripts/ci-gates.sh" "$T/keep.sh" && cp "$W/scripts/defeat.sh" "$W/scripts/ci-gates.sh"
rm "$W/scripts/defeat.sh"
(tree=$(cd "$W" && cp .git/index "$T/index" && export GIT_INDEX_FILE="$T/index" && git add -A . && git write-tree)
  if killed scripts/ci-gates.sh 2>/dev/null; then exit 1; fi
  grep -q $'beta two\t0\tran\tok$' "$L") || fail "cut defeat: the killed case passed, or the step did not read ok"
mv "$T/keep.sh" "$W/scripts/ci-gates.sh"
echo "ok: cut defeat"

rm "$L"
chmod a-w "$T/ledger"
for want_rc in 0 1; do
  in_w FAIL_BETA=$want_rc bash scripts/ci-gates.sh fast
  [ "$rc" = "$want_rc" ] || fail "readonly: exit $rc, wanted $want_rc"
  [ "$(grep -c '^ci-waste: could not append' "$T/err")" = 1 ] && [ "$(wc -l <"$T/err")" = 1 ] ||
    fail "readonly: wanted one warning: $(cat "$T/err")"
done
chmod u+w "$T/ledger"
[ ! -e "$L" ] || fail "readonly: a line was appended"
echo "ok: readonly"

# The fake docker: it runs the command here with the GATE_*, CI_FULL and CI_LEDGER variables it was given.
cat >"$T/bin/docker" <<'DOCKER'
#!/usr/bin/env bash
if [ "$1" = image ]; then [ -z "${NO_IMAGE:-}" ] && echo "sha256:aaaa1111"; exit; fi
shift
envs=()
while [ $# -gt 0 ]; do
  case "$1" in
    --rm | --init) shift ;;
    -e) case "$2" in GATE_*=* | CI_FULL=* | CI_LEDGER=*) envs+=("$2") ;; esac; shift 2 ;;
    --pull | --network | --user | -w | -v) shift 2 ;;
    *) break ;;
  esac
done
shift # the image
[ -z "${NO_START:-}" ] || exit 125
[ ! -s "$CI_LEDGER_FILE" ] || cp "$CI_LEDGER_FILE" "$FAKE_BEFORE"
env -u CI_LEDGER_FILE "${envs[@]}" "$@"
rc=$?
if [ -e "$CI_LEDGER_FILE" ] && [ ! -e "$FAKE_BEFORE" ]; then echo "the container wrote the ledger" >&2; exit 9; fi
[ -z "${LOST:-}" ] || { echo "::forge-gate:: start $(date +%s) delta"; exit 137; }
exit "$rc"
DOCKER
chmod +x "$T/bin/docker"
hand=(FAKE_BEFORE="$T/before" bash scripts/ci-image-hand-run.sh bash scripts/ci-gates.sh)
in_w SLOW=1 "${hand[@]}" fast
[ "$rc" = 0 ] || fail "image: exit $rc: $(cat "$T/err")"
want image code fast "alpha|ran|ok" "beta two|ran|ok" "gamma|ran|ok" || fail image
same_seconds || fail "image: the seconds differ from the end markers"
[ -d "$HOME/tmp/monorepo-gate-proofs/$tree-aaaa1111" ] || fail "image: the ledger's tree is not the proofs' tree"
rm "$L"
in_w "${hand[@]}" lane
want "image reused" code fast "alpha|reused|ok" "beta two|ran|ok" "gamma|ran|ok" || fail image
rm "$L"
in_w FAIL_BETA=1 "${hand[@]}"
[ "$rc" = 1 ] || fail "image: a failed step gave exit $rc"
want "image fail" code fast "alpha|reused|ok" "beta two|ran|fail" || fail image
rm "$L"
in_w KILL=1 CI_FULL=1 "${hand[@]}" fast
[ "$rc" = 143 ] || fail "image: a killed gate gave exit $rc"
want "image killed" code fast "alpha|ran|ok" "beta two|ran|killed" || fail image
rm "$L"
in_w LOST=1 "${hand[@]}" fast
[ "$rc" = 137 ] || fail "image: a lost container gave exit $rc"
want "image lost" code fast "alpha|reused|ok" "beta two|ran|ok" "gamma|ran|ok" "delta|ran|killed" || fail image
rm "$L"
in_w NO_START=1 "${hand[@]}" fast
[ "$rc" = 125 ] || fail "image: a container that did not start gave exit $rc"
want "image not started" code fast "gate run|not-run|refused" || fail image
rm "$L"
in_w MONOREPO_HAND_RUN_FLOOR_GB=99999999 "${hand[@]}" docs
[ "$rc" = 3 ] || fail "image: the floor gave exit $rc"
want "image refused" code docs "gate run|not-run|refused" || fail image
rm "$L"
in_w NO_IMAGE=1 "${hand[@]}" fast
[ "$rc" = 0 ] || fail "image: a run with no image id gave exit $rc"
want "image no id" code fast "alpha|ran|ok" "beta two|ran|ok" "gamma|ran|ok" || fail image
rm "$L"
in_w CI_LEDGER=off "${hand[@]}" fast
[ ! -e "$L" ] || fail "image: CI_LEDGER=off appended a line"
in_w FAKE_BEFORE="$T/before" bash scripts/ci-image-hand-run.sh true
[ "$rc" = 0 ] && [ ! -e "$L" ] || fail "image: a command that is no gate appended a line"
echo "ok: image"

# 40 appends at once. Each line is longer than one write of the shell, so without the lock they mix.
context=$(printf '%s\t%s\tcode\tfast' "$tree" "$sha")
long=$(printf 'x%.0s' {1..30000})
concurrent() { # concurrent <script>
  local i pids=()
  rm -f "$L"
  for i in {1..40}; do
    printf '::forge-gate:: end 1766000000 1 ok %s %s\n' "$i" "$long" | bash "$1" append "$context" "done" &
    pids+=($!)
  done
  for i in "${pids[@]}"; do wait "$i" || return 1; done
  [ "$(wc -l <"$L")" = 40 ] || return 1
  [ "$(awk -F'\t' -v long="$long" 'NF == 9 && $6 ~ /^[0-9]+ / && substr($6, index($6, " ") + 1) == long && $9 == "ok" { print $6 + 0 }' "$L" |
    sort -un | wc -l)" = 40 ]
}
concurrent "$WASTE" || fail "append: $(wc -l <"$L") lines, or a torn one"
sed '/^  flock -w 10 9 /d' "$WASTE" >"$T/no-lock.sh"
cmp -s "$WASTE" "$T/no-lock.sh" && fail "lock defeat: the edit changed nothing"
torn=0
for _ in {1..10}; do concurrent "$T/no-lock.sh" || { torn=1; break; }; done
[ "$torn" = 1 ] || fail "lock defeat: 10 rounds without the lock tore no line"
printf 'half a li' >"$L"
echo '::forge-gate:: end 1766000000 1 ok one' | bash "$WASTE" append "$context" "done"
[ "$(sed -n 1p "$L")" = "half a li" ] && [ "$(wc -l <"$L")" = 2 ] || fail "append: a line was joined to a torn one"
echo "ok: append"

# The fixture. Tree a: clippy fails for 60 s, then passes in 120, then runs again for 180 (a repeat), then is reused with
# 30 on its line. Its killed and void runs are no pass, so what follows them is no repeat. Tree b: another tree, a package
# job on a docs change, and a package pass that runs again as a fail.
a=$(printf 'a%.0s' {1..40}) b=$(printf 'b%.0s' {1..40})
row() { printf '2026-12-%sT10:00:00Z\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$1" "$2" "$sha" "${@:3}"; }
{
  row 01 "$a" code fast clippy 60 ran fail
  row 02 "$a" code fast clippy 120 ran ok
  row 03 "$a" code fast clippy 180 ran ok
  row 03 "$a" code fast clippy 30 reused ok
  row 03 "$a" code ci clippy 6 ran ok
  row 03 "$a" code fast rustfmt 12 ran killed
  row 03 "$a" code fast rustfmt 12 ran void
  row 03 "$a" code fast rustfmt 12 ran ok
  row 04 "$b" docs packages "package tests: alpha" 600 ran ok
  row 04 "$b" docs packages "package tests: alpha" 300 ran fail
  row 04 "$b" docs packages "package tests: beta" 0 not-run refused
  row 04 "$b" docs docs "document format" 24 ran ok
  row 05 unknown unknown fast clippy 90 ran ok
  row 05 unknown unknown fast clippy 90 ran ok
} >"$T/fixture.tsv"
sums() { # sums <script>: the report of the fixture is the known one
  bash "$1" report --ledger "$T/fixture.tsv" >"$T/out" 2>&1 || return 1
  diff - "$T/out" >"$T/diff" <<WANT
ledger: $T/fixture.tsv (14 lines)
minutes by lane:
  code: 7.2
  docs: 15.4
  unknown: 3.0
minutes by job:
  ci: 0.1
  docs: 0.4
  fast: 10.1
  packages: 15.0
minutes on a tree that already had a pass: 8.0
minutes of package jobs on docs-only changes: 15.0
minutes with lane unknown: 3.0
WANT
}
sums "$WASTE" || fail "report: $(cat "$T/diff")"
bash "$WASTE" report --ledger "$T/fixture.tsv" --since 2026-12-03 >"$T/out"
grep -qx 'minutes on a tree that already had a pass: 8.0' "$T/out" && grep -qx '  code: 4.2' "$T/out" ||
  fail "report: --since: $(cat "$T/out")"
{ head -n 7 "$T/fixture.tsv"; printf '2026-12-03T10:00:00Z\t%s\tco\n' "$a"; tail -n +8 "$T/fixture.tsv"; } >"$T/torn.tsv"
bash "$WASTE" report --ledger "$T/torn.tsv" >"$T/torn.out" || fail "report: a torn line gave exit $?"
[ "$(tail -n 1 "$T/torn.out")" = "1 line not parsed" ] && grep -qx 'not parsed: line 8' "$T/torn.out" ||
  fail "report: a torn line: $(cat "$T/torn.out")"
diff <(sed 1d "$T/torn.out" | head -n -2) <(sums "$WASTE" && sed 1d "$T/out") || fail "report: a torn line changed the sums"
if bash "$WASTE" report --ledger "$T/none.tsv" 2>/dev/null; then fail "report: a missing ledger was reported"; fi
echo "ok: report"

# Defeat runs: a reused line counted as ran, and a fail that counts as a pass.
sed 's/repeat = how == "ran" and key in passed/repeat = key in passed/' "$WASTE" >"$T/defeat-reused.sh"
cmp -s "$WASTE" "$T/defeat-reused.sh" && fail "reused defeat: the edit changed nothing"
if sums "$T/defeat-reused.sh"; then fail "reused defeat: the sums held with a reused line counted as ran"; fi
grep -qx 'minutes on a tree that already had a pass: 8.5' "$T/out" || fail "reused defeat: $(cat "$T/out")"
sed 's/if result == "ok" and tree/if result in ("ok", "fail") and tree/' "$WASTE" >"$T/defeat-fail.sh"
cmp -s "$WASTE" "$T/defeat-fail.sh" && fail "fail defeat: the edit changed nothing"
if sums "$T/defeat-fail.sh"; then fail "fail defeat: the sums held with a run after a fail counted as waste"; fi
grep -qx 'minutes on a tree that already had a pass: 10.0' "$T/out" || fail "fail defeat: $(cat "$T/out")"
echo "ok: defeats"
echo "ci-waste-selftest: ok"
