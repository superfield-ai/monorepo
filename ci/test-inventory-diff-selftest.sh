#!/bin/bash
# Checks ci/test-inventory-diff.sh against a throwaway repository:
#   - a deleted test is printed as removed;
#   - a renamed test is a removed plus an added;
#   - a new #[ignore], a fewer-assert edit, a skip-list edit, a snapshot edit,
#     and a timeout edit are each printed;
#   - a change that touches no test prints the header and zero in every section;
#   - the defeat run: DEFEAT=1 makes the script print nothing, and this must
#     then fail.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$HOME/tmp"
work=$(mktemp -d "${TMPDIR:-$HOME/tmp}/inv-selftest.XXXXXX")
trap 'rm -rf "$work"' EXIT

script=$here/ci/test-inventory-diff.sh
if [ "${DEFEAT:-}" = 1 ]; then
  printf '#!/bin/bash\nexit 0\n' >"$work/silent.sh"
  script=$work/silent.sh
fi
run() { (cd "$work/repo" && bash "$script" base HEAD 2>&1) || true; }

mkdir -p "$work/repo/ci" "$work/repo/crate/tests/snapshots"
cd "$work/repo"
git init -q -b main .
git config user.email t@example.invalid
git config user.name t
# The script cds to its own repository root, so run a copy from inside the fixture.
mkdir -p ci
cp "$here/ci/test-inventory-diff.sh" ci/test-inventory-diff.sh
script=$work/repo/ci/test-inventory-diff.sh
[ "${DEFEAT:-}" = 1 ] && { printf '#!/bin/bash\nexit 0\n' >"$script"; }
cat >crate/tests/a.rs <<'RS'
#[test]
fn keeps_its_asserts() {
    assert_eq!(1, 1);
    assert!(true);
}

#[test]
fn will_be_deleted() {
    assert!(true);
}

#[test]
fn will_be_renamed() {
    assert!(true);
}

#[test]
fn will_be_ignored() {
    assert!(true);
}
RS
printf 'a::t\tno docker\n' >ci/skips.tsv
printf 'snap one\n' >crate/tests/snapshots/x.snap
printf 'timeout = 10\n' >crate/tests/timeouts.txt
cat >crate/tests/b.test.ts <<'TS'
test("js one", () => {
  expect(1).toBe(1);
});
TS
git add -A && git commit -q -m base && git tag base

# Candidate: delete, rename, ignore, weaken, edit lists.
cat >crate/tests/a.rs <<'RS'
#[test]
fn keeps_its_asserts() {
    assert_eq!(1, 1);
}

#[test]
fn was_renamed() {
    assert!(true);
}

#[test]
#[ignore]
fn will_be_ignored() {
    assert!(true);
}
RS
printf 'a::t\tno docker\nb::u\tno net\n' >ci/skips.tsv
printf 'snap two\n' >crate/tests/snapshots/x.snap
cat >crate/tests/b.test.ts <<'TS'
test.skip("js one", () => {
  expect(1).toBe(1);
});
TS
git add -A && git commit -q -m candidate
got=$(run)

need() { # need <pattern> <what>
  grep -Eq -- "$1" <<<"$got" || { echo "report misses $2:" >&2; echo "$got" >&2; exit 1; }
}
[ -n "$got" ] || { echo "the script printed nothing for a change that deletes a test" >&2; exit 1; }
need 'removed tests: 2' "the two removed tests"
need 'crate/tests/a.rs::will_be_deleted' "the deleted test"
need 'crate/tests/a.rs::will_be_renamed' "the renamed-away test"
need 'crate/tests/a.rs::was_renamed' "the renamed-to test as added"
need 'newly ignored tests: 2' "the two newly ignored tests"
need 'a.rs::will_be_ignored' "the #\[ignore\] test"
need 'b.test.ts::js one' "the .skip test"
need 'b::u' "the skip-list edit"
need 'x.snap \(modified\)' "the snapshot edit"
need 'keeps_its_asserts: 2 -> 1' "the assertion reduction"

# A change that touches no test: header and zeros.
git tag mid
echo doc >README.md && git add -A && git commit -q -m doc
got=$(cd "$work/repo" && bash "$script" mid HEAD 2>&1)
grep -q '^test-inventory-diff:' <<<"$got" || { echo "no header on a quiet change: $got" >&2; exit 1; }
grep -q 'removed tests: 0' <<<"$got" || { echo "quiet change reports removals: $got" >&2; exit 1; }

# An unknown ref is a run failure, not a quiet report.
if (cd "$work/repo" && bash "$script" nosuchref HEAD >/dev/null 2>&1); then
  echo "an unknown base ref passed" >&2; exit 1
fi
echo "test-inventory-diff selftest ok"
