#!/usr/bin/env bash
# platform/tests/ci_flowd_binding.sh — `platform-ci-on-flowd`: what the installed flowd binds a CI result to, and
# which stale claims forgectl refuses.
#
# A developer-host test, not a CI gate: it needs the installed `forgectl` and a flowd that answers on the node socket
# (flowd starts on demand; this script never starts or stops it), and it runs one real CI step in a scratch
# repository under $TMPDIR, so nothing here touches the monorepo's plan or its ledger lines. The flowd it talks to
# runs under the developer's own uid, so everything it shows is ADVISORY evidence (docs/engineering-strategy.md,
# "What CI evidence covers"). A developer receipt never satisfies a protected gate.
#
# Cases, each a real forgectl or flowd answer:
#   bound      one real `forgectl run-ci` on flowd writes a ledger line and a result file that name the commit and the
#              workflow digest. The result's `receipt` is null: forgectl 0.14.1 runs the v1 `run_step` path, and only
#              flowd's v2 execution attempts sign a receipt (ctl docs/technical/daemon.md, 7.4).
#   control    with that run, the branch is READY to merge (the defeat run of the two refusals below).
#   stale-sha  the claim for commit A is replayed against a newer commit B: `check-merge-ready` names `ci-stale`.
#   digest     the workflow digest changes (trunk's CI definition changes): the same sha gets a different workflow
#              hash on its next run, and the green from before the change is refused as `verdict-behind-trunk`.
#   defeat     the control case is the defeat run: the same checks, with nothing stale and nothing changed, say READY, so
#              the refusals are caused by the stale commit and the changed digest, not by the scratch setup.
#
# Usage: platform/tests/ci_flowd_binding.sh        (exit 0: every case held)
set -euo pipefail
export PATH=~/.local/bin:~/.bun/bin:$PATH
export FORGECTL_CAPS=spec,plan,replan

command -v forgectl >/dev/null || { echo "forgectl is not on PATH" >&2; exit 2; }
# The pin the node registry serves for alpine:3 (flowd config, oci_registry.images). A project that declares ci.sandbox
# pins its image by digest.
IMAGE=${PLATFORM_CI_BINDING_IMAGE:-docker.io/library/alpine@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6}
LEDGER=${FLOWD_LEDGER:-$HOME/.local/state/flowd/log/runs.jsonl}

base=$(mktemp -d "${TMPDIR:-$HOME/tmp}/ci-flowd-binding.XXXXXX")
name=$(basename "$base" | tr 'A-Z.' 'a-z-')
repo=$base/$name
wt_root=$HOME/tmp/superfield-worktrees/$name
cleanup() { rm -rf "$base" "$wt_root" "$HOME/.local/state/forgectl/$name"; }
trap cleanup EXIT

pass() { printf 'ok   %s\n' "$1"; }
fail() { printf 'FAIL %s\n' "$1" >&2; exit 1; }

mkdir -p "$repo" && cd "$repo"
git init -q -b main
git config user.email ci@example.invalid && git config user.name ci-binding
cat >.forgectl.yaml <<EOF
format_version: 1
forge_protocol_version: 1
trunk: 'main'
plan_path: ''
arbiter: ''
peers: []
ci:
  command: 'true'
  sandbox: [docker]
  image: '$IMAGE'
  workflow: []
  required_checks: []
  require_test_evidence: false
sandbox:
  image: ''
EOF
echo base >f && git add -A && git commit -qm base

forgectl add-feature f1 scratch f1 --status specced --acceptance-criteria x --test-plan y >/dev/null 2>&1
forgectl claim f1 >/dev/null 2>&1
forgectl ensure-worktree f1 >/dev/null 2>&1
wt=$wt_root/wt-f1
git -C "$wt" config user.email ci@example.invalid && git -C "$wt" config user.name ci-binding
echo A >"$wt/a.txt" && git -C "$wt" add -A && git -C "$wt" commit -qm A
sha_a=$(git -C "$wt" rev-parse HEAD)

# bound
forgectl run-ci f1 2>&1 | grep -q 'ci=PASS' || fail "bound: run-ci did not pass on flowd"
line=$(grep "\"project\":\"$name\"" "$LEDGER" | grep "\"sha\":\"$sha_a\"" | tail -1)
[ -n "$line" ] || fail "bound: flowd's ledger has no line for the commit"
hash_1=$(sed -n 's/.*"workflow_hash":"\([0-9a-f]*\)".*/\1/p' <<<"$line")
grep -q '"exit_code":0' <<<"$line" || fail "bound: the ledger line is not a pass"
grep -q '"profile":"developer"' <<<"$line" || fail "bound: the ledger line does not name the developer profile"
result=$base/$name.plan/ci/$sha_a/ci-*/ci.yaml
# shellcheck disable=SC2086
result=$(ls $result)
grep -q "^sha: '$sha_a'" "$result" && grep -q "^workflow_hash: '$hash_1'" "$result" ||
  fail "bound: the result file does not carry the commit and the workflow digest"
pass "bound: ledger line and result file name sha ${sha_a:0:9} and workflow digest $hash_1 (profile developer)"
grep -q '^receipt: null' "$result" && pass "bound: the result carries no signed receipt (receipt: null), as forgectl 0.14.1 on flowd v1 records it"

# control
forgectl sync-branch f1 >/dev/null 2>&1 || true
forgectl set-review f1 pass >/dev/null 2>&1
out=$(forgectl check-merge-ready f1 2>&1)
grep -q 'READY to merge' <<<"$out" || fail "control: the branch is not READY at the commit CI ran on: $out"
pass "control: READY at the commit and digest CI ran on"

# stale-sha: the green for A, replayed against B
echo B >"$wt/b.txt" && git -C "$wt" add -A && git -C "$wt" commit -qm B
forgectl sync-branch f1 >/dev/null 2>&1 || true
out=$(forgectl check-merge-ready f1 2>&1 || true)
grep -q 'ci-stale' <<<"$out" || fail "stale-sha: a green for the older commit was not refused: $out"
grep -q 'READY to merge' <<<"$out" && fail "stale-sha: READY after a newer commit"
pass "stale-sha: the green for ${sha_a:0:9} is refused against the newer commit (ci-stale)"

# digest: trunk's CI definition changes, so the workflow digest does
forgectl run-ci f1 >/dev/null 2>&1
forgectl sync-branch f1 >/dev/null 2>&1 || true
forgectl set-review f1 pass >/dev/null 2>&1
out=$(forgectl check-merge-ready f1 2>&1 || true)
grep -q 'READY to merge' <<<"$out" || fail "digest: not READY before the definition changed: $out"
sha_b=$(git -C "$wt" rev-parse HEAD)
cd "$repo"
sed -i "s#command: 'true'#command: 'true \&\& true'#" .forgectl.yaml
git commit -qam "change the CI definition"
out=$(forgectl check-merge-ready f1 2>&1 || true)
grep -q 'READY to merge' <<<"$out" && fail "digest: READY after trunk's CI definition changed"
grep -qE 'verdict-behind-trunk|branch-behind' <<<"$out" || fail "digest: refused for an unexpected reason: $out"
pass "digest: a green from before trunk's CI definition changed is refused ($(grep -oE 'verdict-behind-trunk|branch-behind' <<<"$out" | sort -u | paste -sd, -))"
# The digest really is different for the same commit: run again at the same sha under the new definition.
forgectl run-ci f1 >/dev/null 2>&1 || true
hash_2=$(grep "\"project\":\"$name\"" "$LEDGER" | grep "\"sha\":\"$sha_b\"" | tail -1 | sed -n 's/.*"workflow_hash":"\([0-9a-f]*\)".*/\1/p')
[ -n "$hash_2" ] && [ "$hash_2" != "$hash_1" ] || fail "digest: the workflow digest did not change with the CI definition ($hash_1 / $hash_2)"
pass "digest: the same commit ${sha_b:0:9} is recorded under a new workflow digest ($hash_1 -> $hash_2)"

echo "ci_flowd_binding: every case held (advisory evidence: same-uid flowd, no signed receipt)"
