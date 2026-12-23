#!/usr/bin/env bash
# tests/ci-image-hand-run-logs-selftest.sh — scripts/ci-image-hand-run.sh keeps a run's logs under ~/tmp when a
# run ends, prints the path, removes the copied logs and one run's HOME from the build dir, keeps target/ for the next
# run (owner decision 11 December 2026, hand-runs-hit-the-shared-compile-store), keeps the command's exit code, and
# never follows a symlink (build-logs-kept-on-every-cleanup-path). It registers the build dir with its worktree before
# the container starts, and no forgectl problem stops the run (build-output-owned-by-worktree). A fake `docker` writes the files a run would leave. A defeat run
# deletes the keep step from a copy of the script, and this test must then fail.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$HOME/tmp"
T="$(mktemp -d "$HOME/tmp/hand-run-logs-selftest.XXXXXX")"; trap 'rm -rf "$T"' EXIT
fail() { echo "ci-image-hand-run-logs-selftest: FAIL: $1" >&2; exit 1; }

mkdir -p "$T/bin" "$T/home" "$T/wt-sample" "$T/outside"
# The fake forgectl: note each call. No run here reaches a real one.
cat >"$T/bin/forgectl" <<'FORGECTL'
#!/usr/bin/env bash
echo "forgectl $*" >>"$HOME/calls"
FORGECTL
cat >"$T/bin/docker" <<'DOCKER'
#!/usr/bin/env bash
[ "$1" != run ] || echo "docker run" >>"$HOME/calls"
# The fake: leave what a run leaves in the build dir, then exit with FAKE_RC.
b=$HOME/tmp/monorepo-ci-user/$(basename "$FAKE_WT")
mkdir -p "$b/logs/deep" "$b/target/debug" "$b/target/nextest/ci" "$b/home" "$b/target/ccsd-evidence"
echo fast >"$b/logs/fast.log"; echo deep >"$b/logs/deep/t.out"; echo top >"$b/run.log"
echo junit >"$b/target/nextest/ci/junit.xml"; echo ev >"$b/target/ccsd-evidence/e.json"
echo skips >"$b/target/forge-test-skips.tsv"
echo artefact >"$b/target/debug/artifact"; echo hidden >"$b/target/.rustc_info.json"; echo sh >"$b/run.sh"
echo secret >"$FAKE_OUTSIDE/secret.log"
ln -s "$FAKE_OUTSIDE/secret.log" "$b/linked.log"
ln -s "$FAKE_OUTSIDE" "$b/target/logs"
exit "${FAKE_RC:-0}"
DOCKER
chmod +x "$T/bin/docker" "$T/bin/forgectl"
git -C "$T/wt-sample" init -q
git -C "$T/wt-sample" -c user.name=t -c user.email=t@t commit -q --allow-empty -m base

run() { # run <script> <rc>: from the worktree, with the fake docker; stderr to $T/err
  (cd "$T/wt-sample" && HOME="$T/home" PATH="$T/bin:$PATH" FAKE_WT="$T/wt-sample" FAKE_OUTSIDE="$T/outside" \
    FAKE_RC="$2" MONOREPO_HAND_RUN_FLOOR_GB=0 bash "$1" true 2>"$T/err") && return 0 || return $?
}

check_keeps() { # check_keeps <script>
  rm -rf "$T/home/tmp" "$T/outside"/*
  local rc=0
  run "$1" 3 || rc=$?
  [ "$rc" = 3 ] || fail "exit code $rc, wanted the command's 3"
  local b="$T/home/tmp/monorepo-ci-user/wt-sample"
  [ -f "$b/target/debug/artifact" ] || fail "target/ was not kept for the next run"
  [ ! -e "$b/home" ] || fail "the run's HOME was not removed"
  [ ! -e "$b/logs/fast.log" ] && [ ! -e "$b/target/nextest/ci/junit.xml" ] || fail "a copied log stayed in the build dir"
  local kept; kept=$(sed -n 's/^ci-image-hand-run: logs kept in //p' "$T/err")
  [ -n "$kept" ] || fail "no path printed: $(cat "$T/err")"
  case "$kept" in "$T"/home/tmp/*) ;; *) fail "$kept is not under ~/tmp" ;; esac
  for f in logs/fast.log logs/deep/t.out run.log target/nextest/ci/junit.xml target/ccsd-evidence/e.json \
    target/forge-test-skips.tsv; do
    [ -f "$kept/$f" ] || fail "$f was not kept in $kept"
  done
  for f in target/debug/artifact target/.rustc_info.json run.sh linked.log; do
    [ ! -e "$kept/$f" ] || fail "$f must not be kept"
  done
  [ ! -e "$kept/target/logs" ] || fail "a symlinked logs dir was followed"
  [ "$(find "$kept" -type f | wc -l)" = 6 ] || fail "wrong file set: $(find "$kept" -type f)"
}
check_keeps "$ROOT/scripts/ci-image-hand-run.sh"

# A run with no logs prints no path and keeps target/.
rm -rf "$T/home/tmp"; mkdir -p "$T/bin2"
printf '#!/usr/bin/env bash\nmkdir -p "$HOME/tmp/monorepo-ci-user/wt-sample/target/debug"\n' >"$T/bin2/docker"
chmod +x "$T/bin2/docker"; cp "$T/bin/forgectl" "$T/bin2/forgectl"
(cd "$T/wt-sample" && HOME="$T/home" PATH="$T/bin2:$PATH" MONOREPO_HAND_RUN_FLOOR_GB=0 \
  bash "$ROOT/scripts/ci-image-hand-run.sh" true 2>"$T/err")
if grep -q 'logs kept' "$T/err"; then fail "a run with no logs printed a path"; fi
[ -d "$T/home/tmp/monorepo-ci-user/wt-sample/target/debug" ] || fail "target/ was not kept"

# A log listing or a log copy that fails leaves the logs in the build dir and says so. The fake mktemp or cp fails.
for tool in mktemp cp; do
  rm -rf "$T/home/tmp" "$T/bin3"; mkdir -p "$T/bin3"
  printf '#!/usr/bin/env bash\nexit 1\n' >"$T/bin3/$tool"; chmod +x "$T/bin3/$tool"
  rc=0
  (cd "$T/wt-sample" && HOME="$T/home" PATH="$T/bin3:$T/bin:$PATH" FAKE_WT="$T/wt-sample" \
    FAKE_OUTSIDE="$T/outside" FAKE_RC=0 MONOREPO_HAND_RUN_FLOOR_GB=0 bash "$ROOT/scripts/ci-image-hand-run.sh" true \
    2>"$T/err") || rc=$?
  [ "$rc" = 0 ] || fail "$tool failure: exit code $rc, wanted the command's 0"
  [ -f "$T/home/tmp/monorepo-ci-user/wt-sample/logs/fast.log" ] || fail "$tool failure: the logs were removed"
  grep -q 'so they stay in the build dir' "$T/err" || fail "$tool failure: no message: $(cat "$T/err")"
  if grep -q 'logs kept in' "$T/err"; then fail "$tool failure: claimed the logs were kept"; fi
done

# Registration: each run calls register with its worktree and build dir before the container starts.
b="$T/home/tmp/monorepo-ci-user/wt-sample"
rm -f "$T/home/calls"
rc=0; run "$ROOT/scripts/ci-image-hand-run.sh" 4 || rc=$?
[ "$rc" = 4 ] || fail "registered run: exit code $rc, wanted the command's 4"
printf 'forgectl build-output register --worktree %s %s\ndocker run\n' "$T/wt-sample" "$b" >"$T/wanted"
cmp -s "$T/wanted" "$T/home/calls" || fail "wrong calls: $(cat "$T/home/calls")"
if grep -q 'owner record' "$T/err"; then fail "a good registration printed a problem: $(cat "$T/err")"; fi

# A forgectl that fails, hangs, lacks the option or is absent: one line, the container still runs, its exit code is kept.
# The tools of a run are linked into one dir, so the absent case has no forgectl anywhere on PATH.
mkdir -p "$T/tools"
for dir in /usr/local/bin /usr/bin /bin; do
  for tool in "$dir"/*; do
    [ "${tool##*/}" = forgectl ] || [ -e "$T/tools/${tool##*/}" ] || ln -s "$tool" "$T/tools/" 2>/dev/null || true
  done
done
for case in fails hangs lacks absent; do
  rm -rf "$T/bin4" "$T/home/calls"; mkdir -p "$T/bin4"; cp "$T/bin/docker" "$T/bin4/docker"
  case $case in
    fails) body='echo "forgectl 0.0.0 (x)"; echo "the ledger is broken" >&2; exit 6'; want='the ledger is broken' ;;
    hangs) body='sleep 300'; want='exit 124' ;;
    lacks) body="echo \"error: unexpected argument '--worktree' found\" >&2; exit 2"; want="unexpected argument" ;;
    absent) body=""; want='exit 127' ;;
  esac
  if [ -n "$body" ]; then
    printf '#!/usr/bin/env bash\n%s\n' "$body" >"$T/bin4/forgectl"; chmod +x "$T/bin4/forgectl"
  fi
  rc=0
  (cd "$T/wt-sample" && HOME="$T/home" PATH="$T/bin4:$T/tools" FAKE_WT="$T/wt-sample" FAKE_OUTSIDE="$T/outside" \
    FAKE_RC=5 MONOREPO_HAND_RUN_FLOOR_GB=0 MONOREPO_HAND_RUN_REGISTER_SECS=2 \
    bash "$ROOT/scripts/ci-image-hand-run.sh" true 2>"$T/err") || rc=$?
  [ "$rc" = 5 ] || fail "forgectl $case: exit code $rc, wanted the command's 5: $(cat "$T/err")"
  grep -qx 'docker run' "$T/home/calls" || fail "forgectl $case: the container never ran"
  [ "$(grep -c 'has no new owner record' "$T/err")" = 1 ] || fail "forgectl $case: not one line: $(cat "$T/err")"
  grep 'has no new owner record' "$T/err" | grep -q -- "$want" || fail "forgectl $case: no reason: $(cat "$T/err")"
  [ -z "$(find "$b" -maxdepth 1 -name '.register.*')" ] || fail "forgectl $case: left a file in the build dir"
done

# Defeat run: without the keep step the same check must fail.
sed 's/^    keep_logs || true$/    true/' "$ROOT/scripts/ci-image-hand-run.sh" >"$T/defeat.sh"
if cmp -s "$T/defeat.sh" "$ROOT/scripts/ci-image-hand-run.sh"; then fail "the defeat edit changed nothing"; fi
if (check_keeps "$T/defeat.sh") 2>/dev/null; then fail "the check passed without the keep step"; fi
echo "ci-image-hand-run-logs-selftest: ok"
