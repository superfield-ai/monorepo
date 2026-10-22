#!/usr/bin/env bash
# Self-test of ci/ssh-keygen-nss.sh, the CI image's ssh-keygen wrapper.
#
# Four cases. The first three run anywhere, on a copy of the script whose
# `real=` line points at a stub that prints the environment it was handed, so
# the dispatch is observable without a real key:
#
#   an entry exists      the real binary runs with no preload and no
#                        NSS_WRAPPER variable, so testpg still sees the uid
#                        unnamed (ci-testpg-nss-wrapper-uid).
#   no entry             the real binary runs with LD_PRELOAD and both
#                        NSS_WRAPPER files, the files name this uid and gid,
#                        and they are gone when it returns.
#   no library           the wrapper refuses by name instead of running a
#                        binary that would die with "No user exists for uid".
#
# The fourth is the proof, and it runs the unmodified script against the real
# ssh-keygen: a key is generated and reads back. It needs libnss_wrapper, which
# the CI image carries and a developer host generally does not, so outside the
# lane it prints why it did not run. Inside the lane (FORGE_DOCKER_API_CHILD)
# a missing library is a failure, not a skip: that is where the 29 failing ctl
# tests live.
#
# Its defeat run is in the same case and is the failure this wrapper exists
# for: the real /usr/bin/ssh-keygen, run directly as a uid with no passwd
# entry, must fail and must name the uid. If that ever starts passing, the
# wrapper is no longer load-bearing and should go.
#
# It needs no Docker and runs in the `fast` gate.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
shim="$here/ssh-keygen-nss.sh"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fail() {
  echo "ssh-keygen-nss selftest: $*" >&2
  exit 1
}

uid=$(id -u)
gid=$(id -g)

# A stub standing in for /usr/bin/ssh-keygen: it prints its environment and the
# arguments it was given, and copies the two NSS files out so the test can read
# them after the wrapper has removed them.
mkdir -p "$scratch/bin" "$scratch/stub" "$scratch/tmp"
cat >"$scratch/stub/ssh-keygen" <<'STUB'
#!/bin/sh
echo "ARGS: $*"
env | grep -E '^(LD_PRELOAD|NSS_WRAPPER_PASSWD|NSS_WRAPPER_GROUP)=' || true
[ -n "${NSS_WRAPPER_PASSWD:-}" ] && cp "$NSS_WRAPPER_PASSWD" "$STUB_OUT/passwd"
[ -n "${NSS_WRAPPER_GROUP:-}" ] && cp "$NSS_WRAPPER_GROUP" "$STUB_OUT/group"
exit 0
STUB
chmod 0755 "$scratch/stub/ssh-keygen"

# A copy of the wrapper that runs the stub rather than the real binary, and one
# that also points at a library which is not there. Copies, so that the
# wrapper the image installs is the one the fourth case proves.
copy() { # copy <destination> <real> <lib>
  sed -e "s|^real=.*|real=$2|" -e "s|^lib=.*|lib=$3|" "$shim" >"$1"
  chmod 0755 "$1"
  grep -q "^real=$2\$" "$1" || fail "the copy did not take a new real= line; did the wrapper's shape change?"
  grep -q "^lib=$3\$" "$1" || fail "the copy did not take a new lib= line; did the wrapper's shape change?"
}
touch "$scratch/fake-lib.so"
copy "$scratch/with-lib" "$scratch/stub/ssh-keygen" "$scratch/fake-lib.so"
copy "$scratch/no-lib" "$scratch/stub/ssh-keygen" "$scratch/missing/libnss_wrapper.so"

# A fake `getent` on PATH decides whether this uid looks like it has an entry.
fake_getent() { # fake_getent <exit status>
  printf '#!/bin/sh\nexit %s\n' "$1" >"$scratch/bin/getent"
  chmod 0755 "$scratch/bin/getent"
}

export STUB_OUT="$scratch"

# --- 0. The image still carries the two pieces the wrapper needs. ---
# A text check, on ci/Dockerfile. The case below that generates a real key is
# the behavioural proof, but it can only run where the library already is, so
# on a developer host nothing else would notice the image dropping it and the
# lane would go back to failing 29 ctl tests.
dockerfile="$here/Dockerfile"
[ -f "$dockerfile" ] || fail "ci/Dockerfile is not beside this selftest"
grep -q 'libnss-wrapper' "$dockerfile" ||
  fail "ci/Dockerfile no longer installs libnss-wrapper, which supplies the passwd entry ssh-keygen needs"
grep -q 'openssh-client' "$dockerfile" ||
  fail "ci/Dockerfile no longer installs openssh-client, so /usr/bin/ssh-keygen is not there for the wrapper to run"
grep -q 'COPY ci/ssh-keygen-nss.sh /usr/local/bin/ssh-keygen' "$dockerfile" ||
  fail "ci/Dockerfile no longer installs this wrapper as /usr/local/bin/ssh-keygen, so the real binary is reached first"

# --- 1. An entry exists: the real binary runs untouched. ---
fake_getent 0
rm -f "$scratch/passwd" "$scratch/group"
PATH="$scratch/bin:$PATH" TMPDIR="$scratch/tmp" "$scratch/with-lib" -t ed25519 -f /dev/null >"$scratch/out" 2>&1 ||
  fail "the wrapper refused a uid that has an entry: $(cat "$scratch/out")"
grep -q 'ARGS: -t ed25519 -f /dev/null' "$scratch/out" ||
  fail "the arguments did not reach the real binary: $(cat "$scratch/out")"
if grep -qE '^(LD_PRELOAD|NSS_WRAPPER_)' "$scratch/out"; then
  fail "a uid that already has an entry was given a second one: $(cat "$scratch/out")"
fi

# --- 2. No entry: the entry is supplied, to this one process. ---
fake_getent 1
rm -f "$scratch/passwd" "$scratch/group"
PATH="$scratch/bin:$PATH" TMPDIR="$scratch/tmp" "$scratch/with-lib" -t ed25519 >"$scratch/out" 2>&1 ||
  fail "the wrapper failed for a uid with no entry: $(cat "$scratch/out")"
grep -q "^LD_PRELOAD=$scratch/fake-lib.so\$" "$scratch/out" ||
  fail "the real binary was not given the preload: $(cat "$scratch/out")"
grep -q '^NSS_WRAPPER_PASSWD=' "$scratch/out" ||
  fail "the real binary was not given a passwd file: $(cat "$scratch/out")"
grep -q '^NSS_WRAPPER_GROUP=' "$scratch/out" ||
  fail "the real binary was not given a group file: $(cat "$scratch/out")"
[ -f "$scratch/passwd" ] || fail "the passwd file the real binary saw was not captured"
awk -F: -v u="$uid" -v g="$gid" '$3 == u && $4 == g { ok = 1 } END { exit ok ? 0 : 1 }' "$scratch/passwd" ||
  fail "the passwd entry does not name uid $uid and gid $gid: $(cat "$scratch/passwd")"
awk -F: -v g="$gid" '$3 == g { ok = 1 } END { exit ok ? 0 : 1 }' "$scratch/group" ||
  fail "the group entry does not name gid $gid: $(cat "$scratch/group")"
# Nothing is left behind: the wrapper removes the directory it made. Every
# invocation above gets this test's own TMPDIR, so the check sees only what
# this run created -- not another run's debris, and not a concurrent one's.
left=$(find "$scratch/tmp" -maxdepth 1 -name 'forge-ssh-keygen.*' 2>/dev/null | head -5)
[ -z "$left" ] || fail "the wrapper left its scratch behind: $left"

# --- 3. No library: refused by name, rather than a confusing getpwuid death. ---
fake_getent 1
if PATH="$scratch/bin:$PATH" TMPDIR="$scratch/tmp" "$scratch/no-lib" -t ed25519 >"$scratch/out" 2>&1; then
  fail "the wrapper ran without the library that supplies the entry"
fi
grep -q 'has no passwd entry' "$scratch/out" ||
  fail "the missing-library refusal does not say why: $(cat "$scratch/out")"
grep -q 'libnss_wrapper.so' "$scratch/out" ||
  fail "the missing-library refusal does not name the library: $(cat "$scratch/out")"

# --- 4. The proof: a real key, from the wrapper the image installs. ---
real_lib=$(sed -n 's|^lib=||p' "$shim")
real_bin=$(sed -n 's|^real=||p' "$shim")
if [ ! -e "$real_lib" ] || [ ! -x "$real_bin" ]; then
  missing="$real_lib"
  [ -x "$real_bin" ] || missing="$real_bin"
  if [ -n "${FORGE_DOCKER_API_CHILD:-}" ]; then
    fail "in the CI lane and $missing is not here: ci/Dockerfile must install openssh-client and libnss-wrapper, or every forgectl node init in ctl's tests fails with \"No user exists for uid $uid\""
  fi
  echo "ssh-keygen-nss selftest: OK (3 of 4 cases; the real-key proof needs $missing, which this host does not have)"
  exit 0
fi

# The defeat run first: without the wrapper, a uid with no entry cannot run
# ssh-keygen at all. Skipped where this uid does have an entry, because then
# there is nothing to defeat.
if ! getent passwd "$uid" >/dev/null 2>&1; then
  if "$real_bin" -t ed25519 -N '' -C selftest -f "$scratch/defeat" -q >"$scratch/out" 2>&1; then
    fail "$real_bin generated a key for uid $uid with no passwd entry, so this wrapper is no longer needed; delete it and this selftest"
  fi
  grep -qi "no user exists for uid $uid" "$scratch/out" ||
    fail "$real_bin failed for another reason than the missing passwd entry: $(cat "$scratch/out")"
fi

# And now the wrapper, with a getent that reports no entry either way, so the
# supplying path is the one under test on any host.
fake_getent 1
rm -f "$scratch/key" "$scratch/key.pub"
PATH="$scratch/bin:$PATH" TMPDIR="$scratch/tmp" "$shim" -t ed25519 -N '' -C selftest -f "$scratch/key" -q >"$scratch/out" 2>&1 ||
  fail "the wrapper could not generate a key as uid $uid: $(cat "$scratch/out")"
[ -s "$scratch/key" ] || fail "the wrapper wrote no private key"
[ -s "$scratch/key.pub" ] || fail "the wrapper wrote no public key"
# Read it back the way forge_core::node::load does, through the wrapper again.
PATH="$scratch/bin:$PATH" TMPDIR="$scratch/tmp" "$shim" -lf "$scratch/key.pub" >"$scratch/fp" 2>&1 ||
  fail "the generated key does not read back: $(cat "$scratch/fp")"
grep -q 'SHA256:' "$scratch/fp" ||
  fail "the fingerprint does not look like one: $(cat "$scratch/fp")"

echo "ssh-keygen-nss selftest: OK (4 cases; a real ed25519 key generated as uid $uid with no passwd entry)"
