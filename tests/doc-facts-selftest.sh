#!/usr/bin/env bash
# tests/doc-facts-selftest.sh — the docs lane: scripts/check-doc-facts.sh, and the docs and lane modes of
# scripts/ci-gates.sh (ci-docs-lane-without-cargo-and-docs-only-refusals, docs/technical/ci-strategy.md).
#
#   bash tests/doc-facts-selftest.sh           # what the gate runs
#   bash tests/doc-facts-selftest.sh --real    # also the docs mode of this repository's HEAD, every real check, about
#                                              # as long as the docs mode itself
#
# The cases run on a fixture repository. It holds the real scripts/ci-gates.sh, ci-scope.sh, check-doc-facts.sh and
# ci/write-test-report.py with what it reads, the real readers and their documents. Every other script the gate starts is an empty file,
# so a case costs seconds. What the empty files hide is a real check that starts cargo: the docs mode itself fails on
# any cargo call, in every real run, and --real shows it here.
#   list      — one row per reader, mirrored or code-lane;
#   guard     — a reader with no row, a row with no reader, a new module of ctl/tests/docs_tests.rs, a new `reads` entry
#               and an embedded document that is gone each fail, by name;
#   facts     — each mirrored check fails with a `problem:` line when its document disagrees with the code;
#   no cargo  — the docs mode passes on a docs-only tree, calls no cargo and writes a report that counts its checks;
#   evidence  — the lane mode writes one line for HEAD: pass, fail, none for an unclean tree or a HEAD that moved;
#   switch    — CI_DOCS_READER_TESTS=on brings the cargo calls back;
#   defeat    — a docs mode with a cargo step, a row dropped, and a writer that takes its sha from the caller.
# Wired into scripts/ci-gates.sh fast. Needs git and python3 with PyYAML. No network, no cargo.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/doc-facts-selftest.XXXXXX")"
trap 'rm -rf "$T"' EXIT
unset CI_LANES CI_TRUNK CI_DOCS_READER_TESTS CI_DOCS_GUARD CI_FULL FORGECTL_CI_REPORT FORGECTL_FLAKE_AUDITS \
  FORGE_TEST_SKIP_LOG FORGE_DOCKER_API_CHILD GATE_TREE_ID GATE_IMAGE_ID GATE_PROOF_DIR GATE_REUSED_COUNTS FASTENV_HOST_GRANT
fail() {
  echo "doc-facts-selftest: FAIL: $*" >&2
  exit 1
}

# list: this repository's rows.
bash "$ROOT/scripts/check-doc-facts.sh" --list >"$T/rows"
awk -F'\t' '$1 != "mirrored" && $1 != "code-lane" { exit 1 }' "$T/rows" || fail "list: a row has another mode: $(cat "$T/rows")"
for reader in ccsd/crates/core/src/pg_rotation.rs ccsd/crates/core/src/capture_source_monitor_tests.rs platform/src/payments.rs; do
  [ "$(awk -F'\t' -v r="$reader" '$3 == r { print $1 }' "$T/rows")" = mirrored ] || fail "list: $reader has no mirrored row"
done

# The fixture repository.
R="$T/r"
mkdir "$R"
bring() {
  local p
  for p in "$@"; do
    [ ! -e "$R/$p" ] || continue
    mkdir -p "$R/$(dirname "$p")"
    cp -P "$ROOT/$p" "$R/$p"
  done
}
bring .forgectl.yaml scripts/ci-gates.sh scripts/ci-scope.sh scripts/check-doc-facts.sh scripts/blocking-stdio.sh \
  ci/write-test-report.py ci/not-run-in-ci.sh ci/not-run-in-ci.tsv ci/skips.sh ci/skips.tsv ci/flake-audits.py ccsd/crates/core/src/capture_source.rs platform/docs/billing.md
# The readers, and the documents they name.
while IFS=$'\t' read -r _ kind reader _ note; do
  case "$kind" in
    embed) bring "$reader" ;;
    hand) bring "$reader"; [ ! -f "$ROOT/${note%% *}" ] || bring "${note%% *}" ;;
    module) bring "${reader%%#*}" ;;
    reads)
      bring "${reader%%#*}"
      entry=${reader#*#}
      if [ -L "$ROOT/$entry" ] || [ -f "$ROOT/$entry" ]; then
        bring "$entry"
      else
        mapfile -t documents < <(cd "$ROOT" && find "$entry" -name node_modules -prune -o -name '*.md' -print | head -n 3)
        bring "${documents[@]}"
      fi
      ;;
  esac
done <"$T/rows"
while IFS=$'\t' read -r doc rs _; do bring "$doc" "$rs"; done < <(cd "$ROOT" && bash scripts/ci-scope.sh --embeds)
# Every other script the gate names is empty.
while read -r p; do
  [ -e "$R/$p" ] && continue
  mkdir -p "$R/$(dirname "$p")"
  : >"$R/$p"
done < <(grep -oE '(^|[ (])(ci|scripts|tests|crates|anomaly|blueprint|ctl|ccsd)/[A-Za-z0-9_/.-]+\.(sh|py|ts)' "$ROOT/scripts/ci-gates.sh" | tr -d ' (' | sort -u)
g() { git -C "$R" "$@"; }
g init -q -b main
g config user.name t
g config user.email t@example.invalid
g add -A
g commit -q -m base
g checkout -q -b change
base=$(g rev-parse HEAD)
facts() { (cd "$R" && bash scripts/check-doc-facts.sh "$@") >"$T/out" 2>&1; }
facts || fail "the fixture's own facts fail: $(cat "$T/out")"

# guard: each change makes the check fail and name the file. The fixture is reset after each.
guard() {
  local what=$1 want=$2
  if facts; then fail "guard: $what passed"; fi
  grep -E '^problem: reader-set: ' "$T/out" | grep -qF -- "$want" || fail "guard: $what did not name $want: $(cat "$T/out")"
  g reset -q --hard
  g clean -q -f -d
}
mkdir -p "$R/melt/crates/new/tests"
echo 'const D: &str = include_str!("../../../README.md");' >"$R/melt/crates/new/tests/it.rs"
guard "a new reader" melt/crates/new/tests/it.rs
sed -i 's/include_str!("\([^"]*\)")/"\1"/' "$R/crates/fastenv/tests/org_vm.rs"
guard "a row of a file that embeds no document" crates/fastenv/tests/org_vm.rs
echo 'mod new_document_test;' >>"$R/ctl/tests/docs_tests.rs"
guard "a new docs_tests module" 'ctl/tests/docs_tests.rs#new_document_test'
printf '[package]\nname = "n"\n[package.metadata.ci]\nreads = ["melt/README.md", "scripts"]\n' >"$R/melt/crates/new.toml"
mkdir -p "$R/melt/crates/new"
mv "$R/melt/crates/new.toml" "$R/melt/crates/new/Cargo.toml"
guard "a new reads entry" 'melt/crates/new/Cargo.toml#melt/README.md'
rm "$R/crates/fastenv/docs/ext-vm-design.md"
guard "an embedded document that is gone" crates/fastenv/docs/ext-vm-design.md
# defeat: one row dropped.
row_dropped() {
  sed -i '/^code-lane | embed  | crates\/fastenv\/tests\/org_vm.rs/d' "$R/scripts/check-doc-facts.sh"
  g diff --quiet && fail "row defeat: the sed changed nothing"
  local rc=0
  facts || rc=$?
  g reset -q --hard
  return $rc
}
if row_dropped; then fail "row defeat: the reader set passed with a row dropped"; fi
grep -q 'crates/fastenv/tests/org_vm.rs reads a document and has no row' "$T/out" || fail "row defeat: $(cat "$T/out")"

# facts: one disagreement per mirrored check.
disagrees() {
  local check=$1 file=$2 edit=$3
  facts "$check" || fail "facts: $check fails before the edit: $(cat "$T/out")"
  sed -i -E "$edit" "$R/$file"
  g diff --quiet && fail "facts: the edit of $file changed nothing"
  if facts "$check"; then fail "facts: $check passed with $file changed"; fi
  grep -q "^problem: $check: " "$T/out" || fail "facts: $check printed no problem: $(cat "$T/out")"
  g reset -q --hard
}
adr=ccsd/docs/adr/0014-postgres-rotation-model.md
disagrees adr-0014-coverage "$adr" 's/^(\| GitHub App private key \| no \|) no/\1 yes/'
disagrees adr-0014-coverage "$adr" 's/^(\| Postgres role password .*) yes \(`NOLOGIN`/\1 no (`NOLOGIN`/'
disagrees adr-0014-coverage ccsd/crates/core/src/pg_rotation.rs '/"github-app-private-key",$/{n;s/false/true/}'
disagrees ccsd-capture-sources ccsd/docs/architecture.md 's/`clipboard`/clipboard/g'
disagrees ccsd-capture-sources ccsd/docs/architecture.md 's/TerminalCaptureSource/TerminalSource/g'
disagrees fastenv-refusal-texts crates/fastenv/docs/redesign-architecture.md 's/^one CI backend\./one backend./'
vendor=$(printf '%s%s' pay pal)
disagrees platform-vendor-guard platform/docs/billing.md "1s/\$/ with $vendor/"
printf '\nThe vendor is %s.\n' "$vendor" >"$T/named"
sed -i "/^## Vendor adapter record, /r $T/named" "$R/platform/docs/billing.md"
facts platform-vendor-guard || fail "facts: a vendor inside the dated record is refused: $(cat "$T/out")"
g reset -q --hard
if facts no-such-check; then fail "facts: an unknown check passed"; fi

# no cargo: the docs mode on a docs-only commit, with a cargo first on PATH that records each call.
mkdir "$T/bin"
printf '#!/bin/sh\necho "$*" >>"%s"\nexit "${CARGO_RC:-1}"\n' "$T/cargo-calls" >"$T/bin/cargo"
chmod +x "$T/bin/cargo"
echo >>"$R/README.md"
echo 'One more line.' >>"$R/$adr"
g add -A
g commit -q -m docs
head=$(g rev-parse HEAD)
gates() {
  local script=$1
  shift
  : >"$T/cargo-calls"
  rm -f "$T/report.json"
  (cd "$R" && PATH="$T/bin:$PATH" FORGECTL_CI_REPORT="$T/report.json" bash "$script" "$@") >"$T/out" 2>&1
}
no_cargo() {
  gates "$1" docs && [ ! -s "$T/cargo-calls" ] &&
    python3 -c 'import json, sys; r = json.load(open(sys.argv[1])); sys.exit(not (r["executed"] > 0 and r["collected"] == r["executed"]))' "$T/report.json"
}
no_cargo scripts/ci-gates.sh || fail "no cargo: $(cat "$T/cargo-calls" "$T/out")"
# switch: the old cargo reader tests are back. This cargo exits 0 and runs no test, so the mode still ends red.
if CARGO_RC=0 CI_DOCS_READER_TESTS=on gates scripts/ci-gates.sh docs; then fail "switch: the docs mode passed with no test run"; fi
grep -q '^test .*-p melt-cli' "$T/cargo-calls" || fail "switch: no cargo reader test ran: $(cat "$T/cargo-calls" "$T/out")"
# defeat: the cargo reader tests put back with the switch unset.
sed 's/^if \[ "$mode" = docs \] && \[ "${CI_DOCS_READER_TESTS:-off}" != on \]; then$/if false; then/' \
  "$ROOT/scripts/ci-gates.sh" >"$R/scripts/ci-gates.sh"
g diff --quiet && fail "no cargo defeat: the sed changed nothing"
if no_cargo scripts/ci-gates.sh; then fail "no cargo defeat: the case passed with the cargo reader tests in the docs mode"; fi
[ -s "$T/cargo-calls" ] || fail "no cargo defeat: the copy called no cargo, so it proves nothing"
g reset -q --hard
# A check that starts cargo fails the docs mode, also when the check itself passes.
echo 'cargo metadata || true' >"$R/scripts/check-coverage-truth.sh"
if gates scripts/ci-gates.sh docs; then fail "no cargo: a check that starts cargo passed"; fi
grep -q 'the docs lane called cargo' "$T/out" || fail "no cargo: the call is not named: $(cat "$T/out")"
g reset -q --hard

# evidence.
ev="$T/ev/lane.txt"
line_is() { # <pass|fail> <sha> <tree>
  [[ "$(tail -n 1 "$ev")" =~ ^gate-lane\ $1\ lane=docs\ sha=$2\ tree=$3\ time=[0-9TZ:-]+$ ]]
}
evidence_line() {
  rm -rf "$T/ev"
  gates scripts/ci-gates.sh lane --evidence "$ev" && line_is pass "$(g rev-parse HEAD)" "$(g rev-parse 'HEAD^{tree}')"
}
evidence_line || fail "evidence: $(cat "$ev" "$T/out")"
[ "$(tail -n 1 "$ev")" = "$(tail -n 1 "$T/out")" ] || fail "evidence: stdout holds another line: $(tail -n 3 "$T/out")"
echo x >"$R/untracked"
rc=0
gates scripts/ci-gates.sh lane --evidence "$T/ev/none.txt" || rc=$?
[ "$rc" = 2 ] && [ ! -e "$T/ev/none.txt" ] || fail "evidence: an untracked file gave exit $rc: $(cat "$T/out")"
# With no --evidence the lane runs on an unclean tree, before a commit, and writes no line.
mv "$R/untracked" "$R/untracked.md"
gates scripts/ci-gates.sh lane || fail "evidence: a lane run before a commit failed: $(cat "$T/out")"
if grep -q '^gate-lane ' "$T/out"; then fail "evidence: a run with no --evidence printed a line"; fi
rm "$R/untracked.md"
if gates scripts/ci-gates.sh lane --evidence; then fail "evidence: --evidence with no file was accepted"; fi
# A failing document check.
sed -i 's/^| GitHub App private key | no/| GitHub App private key | yes/' "$R/$adr"
g commit -q -am 'a wrong statement'
rc=0
gates scripts/ci-gates.sh lane --evidence "$ev" || rc=$?
[ "$rc" = 1 ] && line_is fail "$(g rev-parse HEAD)" "$(g rev-parse 'HEAD^{tree}')" ||
  fail "evidence: a failing document check gave exit $rc: $(cat "$ev" "$T/out")"
g reset -q --hard "$head"
# HEAD moves during the run: a check that commits, on trunk too, so the change stays docs-only.
g checkout -q main
echo 'git commit -q --allow-empty -m moved' >"$R/scripts/check-coverage-truth.sh"
g commit -q -am 'a check that commits'
g checkout -q change
g merge -q --no-edit main
rm -f "$ev"
rc=0
gates scripts/ci-gates.sh lane --evidence "$ev" || rc=$?
[ "$rc" = 3 ] && [ ! -e "$ev" ] || fail "evidence: a HEAD that moved gave exit $rc: $(cat "$T/out")"
g checkout -q main
g reset -q --hard "$base"
g checkout -q change
g reset -q --hard "$head"
# A code change runs fast: here the stub cargo fails it, and the line reads lane=code.
echo '// more' >>"$R/crates/fastenv/src/grant.rs"
g commit -q -am code
rc=0
gates scripts/ci-gates.sh lane --evidence "$ev" || rc=$?
[ "$rc" = 1 ] && grep -q "^gate-lane fail lane=code sha=$(g rev-parse HEAD) " "$ev" && [ -s "$T/cargo-calls" ] ||
  fail "evidence: a code change gave exit $rc: $(cat "$T/out")"
g reset -q --hard "$head"
# defeat: the writer takes the sha from the caller. The copy is trunk's too, so the change stays docs-only.
g checkout -q main
sed -i 's/^  lane_sha=$(git rev-parse HEAD) || exit 2$/  lane_sha=${LANE_SHA:-}/; s/^  if \[ "$(git rev-parse HEAD)" != "$lane_sha" \] || /  if /' \
  "$R/scripts/ci-gates.sh"
g diff --quiet && fail "writer defeat: the sed changed nothing"
g commit -q -am 'writer defeat'
g checkout -q change
g merge -q --no-edit main
if LANE_SHA=$base evidence_line; then fail "writer defeat: the evidence case passed with the caller's sha"; fi
grep -q "^gate-lane pass lane=docs sha=$base " "$ev" || fail "writer defeat: the copy wrote no line, so it proves nothing: $(cat "$T/out")"

real=""
if [ "${1:-}" = --real ]; then
  # The docs mode of HEAD plus one document commit, with every real check. HEAD is its trunk.
  git clone -q "$ROOT" "$T/real"
  R="$T/real"
  g config user.name t
  g config user.email t@example.invalid
  g config gc.auto 0
  g checkout -q -B main
  g checkout -q -b change
  sed -i '1s/$/ /; 1s/ $//' "$R/README.md"
  printf '\nOne more line.\n' >>"$R/README.md"
  g commit -q -am docs
  for d in blueprint melt/examples/web-reference/web; do
    [ ! -d "$ROOT/$d/node_modules" ] || cp -r "$ROOT/$d/node_modules" "$R/$d/"
  done
  [ "$(cd "$R" && bash scripts/ci-scope.sh)" = lane=docs ] || fail "real: the change is not docs"
  no_cargo scripts/ci-gates.sh || fail "real: $(cat "$T/cargo-calls"; tail -n 60 "$T/out")"
  sed -n '/^step timings/,$p' "$T/out"
  real=", real docs mode: $(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["executed"])' "$T/report.json") checks"
fi
echo "doc-facts-selftest: ok (list, guard, facts, no cargo, evidence, switch, 3 defeat runs$real)"
