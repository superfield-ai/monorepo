#!/usr/bin/env bash
# Test plan for the rootless fastenv spike (see docs/rootless-design.md, Evidence).
#
#   1. Re-run the proofs from the recorded commands and diff the normalized
#      output against a second run. Times are dropped, the rest must match.
#   2. Assert the recorded numbers and outcomes from the first run.
#   3. Failure paths: bad arguments, missing paths, and denied exec.
#
#   bash crates/fastenv/spike/test.sh
set -uo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="${FASTENV_SPIKE_DIR:-$HOME/tmp/fastenv-spike}"
export FASTENV_SPIKE_DIR="$root"
bin="$root/bin/spike"
fail=0

pass() { printf 'PASS  %s\n' "$1"; }
bad() {
  printf 'FAIL  %s\n' "$1"
  fail=1
}
# check DESC COMMAND...: run COMMAND, record PASS or FAIL.
check() {
  local desc="$1"
  shift
  if "$@"; then pass "$desc"; else bad "$desc"; fi
}

# normalize FILE: drop timings and per-run paths so two runs can be diffed.
normalize() {
  sed -E \
    -e 's/elapsed_us=[0-9]+/elapsed_us=N/g' \
    -e 's/run-[0-9T]+-[0-9]+/run-RUN/g' \
    -e 's/^# fastenv spike run: .*/# fastenv spike run: DATE/' \
    -e 's/^# results: .*/# results: RESULTS/' \
    "$1"
}

# Build and run twice.
bash "$here/run.sh" >"$root/test-run1.log" 2>&1
rc1=$?
bash "$here/run.sh" >"$root/test-run2.log" 2>&1
rc2=$?
check "run.sh exits 0 on the first run" test "$rc1" -eq 0
check "run.sh exits 0 on the second run" test "$rc2" -eq 0

res1=$(sed -n 's/^# results: //p' "$root/test-run1.log")
res2=$(sed -n 's/^# results: //p' "$root/test-run2.log")
check "a results file exists for the first run" test -f "$res1"
check "a results file exists for the second run" test -f "$res2"

# 1. Re-run comparison: normalized output must match, line for line.
normalize "$res1" >"$root/test-norm1.txt"
normalize "$res2" >"$root/test-norm2.txt"
check "re-run output matches after dropping timings and paths" \
  diff -q "$root/test-norm1.txt" "$root/test-norm2.txt"

R="$res1"
has() { grep -q -- "$1" "$R"; }

# 2. Recorded numbers, first run.
check "reflink: ext4 reports fs_magic=0xef53" has 'fs_magic=0xef53'
check "reflink: FICLONE is unsupported with EOPNOTSUPP" \
  has 'step=ficlone result=unsupported errno=EOPNOTSUPP'
check "copy: 268435456 bytes copied" has 'step=copy result=ok errno=0 elapsed_us=[0-9]* bytes=268435456'
check "verify: copy matches the source byte for byte" has 'step=verify result=match'
check "tree fork: 2000 files, 8192000 bytes" \
  has 'step=cp-a-tree result=ok files=2000 bytes=8192000'
check "confine: setup ok under Landlock ABI 4" has 'step=setup result=ok errno=0 elapsed_us=[0-9]* landlock_abi=4'
check "confine: /usr/bin/true exits 0 under the ruleset" has 'step=exec-true exit=0'

check "defeat: every confined probe passes (14 of 14)" \
  test "$(grep -c 'proof=defeat mode=confined .* result=PASS' "$R")" -eq 14
check "defeat: every control probe passes (14 of 14)" \
  test "$(grep -c 'proof=defeat mode=control .* result=PASS' "$R")" -eq 14
check "defeat: no defeat probe reports FAIL" sh -c "! grep 'proof=defeat' '$R' | grep -q 'result=FAIL'"
check "defeat: unshare(CLONE_NEWUSER) is EPERM confined, 0 unconfined" \
  sh -c "grep -q 'mode=confined attempt=unshare-newuser want=EPERM got=EPERM result=PASS' '$R' && grep -q 'mode=control attempt=unshare-newuser want=0 got=0 result=PASS' '$R'"
check "defeat: clone(CLONE_NEWUSER) is EPERM confined, 0 unconfined" \
  sh -c "grep -q 'mode=confined attempt=clone-newuser want=EPERM got=EPERM result=PASS' '$R' && grep -q 'mode=control attempt=clone-newuser want=0 got=0 result=PASS' '$R'"
check "defeat: writing outside the ruleset is EACCES confined, 0 unconfined" \
  sh -c "grep -q 'mode=confined attempt=write-outside-rw want=EACCES got=EACCES result=PASS' '$R' && grep -q 'mode=control attempt=write-outside-rw want=0 got=0 result=PASS' '$R'"
check "cgroup: memory.max 64 MiB OOM-kills the 512 MiB child" \
  has 'step=memory-limit result=PASS errno=0 elapsed_us=0 oom_kill=1 exited=-1 signal=9'
check "cgroup: pids.max 8 stops forks at 7 children with EAGAIN" \
  has 'step=pids-forks-created result=info count=7 eagain=1'
check "cgroup: mkdir above the delegation is EACCES" \
  has 'step=defeat-mkdir-above-delegation result=PASS errno=EACCES'
check "cgroup: writing the root subtree_control is EACCES" \
  has 'step=defeat-write-root-subtree-control result=PASS errno=EACCES'
check "cgroup: writing the slice memory.max is EACCES" \
  has 'step=defeat-write-slice-limit result=PASS errno=EACCES'
check "no FAIL or fail result anywhere in the run" \
  sh -c "! grep -qE 'result=(FAIL|fail)' '$R'"
check "no spike cgroup is left under user@UID.service" \
  sh -c "! ls /sys/fs/cgroup/user.slice/user-$(id -u).slice/user@$(id -u).service | grep -q '^fastenv-spike-'"

# 3. Failure paths. Each one must fail with the named result, not pass silently.
check "confine: a missing -- is a usage error (exit 2)" \
  sh -c "'$bin' confine --ro /usr /usr/bin/true >/dev/null 2>&1; test \$? -eq 2"
check "confine: an unknown flag is a usage error (exit 2)" \
  sh -c "'$bin' confine --bogus -- /usr/bin/true >/dev/null 2>&1; test \$? -eq 2"
check "confine: a missing --ro path fails closed (exit 126, ENOENT)" \
  sh -c "out=\$('$bin' confine --ro $root/no-such-dir -- /usr/bin/true 2>&1); rc=\$?; echo \"\$out\" | grep -q 'landlock-add-ro result=fail errno=ENOENT' && test \$rc -eq 126"
check "confine: a command outside the ruleset is denied the exec (exit 127, EACCES)" \
  sh -c "out=\$('$bin' confine --rw $root/work -- /usr/bin/true 2>&1); rc=\$?; echo \"\$out\" | grep -q 'exec result=fail errno=EACCES' && test \$rc -eq 127"
check "confine: a missing command is an ENOENT exec failure (exit 127)" \
  sh -c "out=\$('$bin' confine --ro /usr -- $root/no-such-cmd 2>&1); rc=\$?; echo \"\$out\" | grep -q 'exec result=fail errno=ENOENT' && test \$rc -eq 127"
check "probe: missing directories fail the write and read probes (exit 1)" \
  sh -c "'$bin' probe confined $root/no-rw $root/no-out >/dev/null 2>&1; test \$? -eq 1"
check "probe: a missing rw dir reports write-inside as FAIL" \
  sh -c "'$bin' probe confined $root/no-rw $root/no-out 2>&1 | grep -q 'attempt=write-inside-rw want=0 got=ENOENT result=FAIL'"
check "reflink: a missing directory fails with ENOENT (exit 1)" \
  sh -c "out=\$('$bin' reflink $root/no-such-dir 1 2>&1); rc=\$?; echo \"\$out\" | grep -q 'statfs result=fail errno=ENOENT' && test \$rc -eq 1"
check "main: an unknown subcommand is a usage error (exit 2)" \
  sh -c "'$bin' nonsense >/dev/null 2>&1; test \$? -eq 2"

if [ "$fail" -eq 0 ]; then
  echo "ALL PASS"
else
  echo "SOME CHECKS FAILED"
fi
exit "$fail"
