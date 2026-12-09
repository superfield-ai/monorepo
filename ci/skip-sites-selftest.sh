#!/bin/bash
# Checks ci/skip-sites.py (`self-skipping-tests-declared-everywhere`):
#   - the real tree passes it;
#   - the defeat runs, each on a fixture repository, fail it by file:
#       a test that returns early with a hand-written `not run:` line and no recorder (the line libtest hides from
#       a passing test), the same with `skipping`, a recorder call whose file has no row in ci/skips.tsv, and an
#       #[ignore] test with no row in ci/not-run-in-ci.tsv, and a test of a target behind a feature nothing turns
#       on with no row;
#   - the fixes pass: the recorder with its row, and the row of the ignored test;
#   - a line that reports part of a test that did run (`part of the test not run`) is left alone.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d "${TMPDIR:-$HOME/tmp}/skip-sites-selftest.XXXXXX")
trap 'rm -rf "$work"' EXIT

python3 ci/skip-sites.py >/dev/null || { echo "the real tree fails ci/skip-sites.py" >&2; python3 ci/skip-sites.py; exit 1; }

fixture() { # fixture <name>: an empty repository with one package and both tables
  local r="$work/$1"
  mkdir -p "$r/ci" "$r/pkg/tests"
  printf '[package]\nname = "pkg"\nversion = "0.0.0"\n' >"$r/pkg/Cargo.toml"
  printf '# test\treason\n' >"$r/ci/skips.tsv"
  printf '# test\treason\n' >"$r/ci/not-run-in-ci.tsv"
  git -C "$r" init -q
  echo "$r"
}
expect_fail() { # expect_fail <repo> <text the refusal must name>
  local err
  if err=$(python3 ci/skip-sites.py --root "$1" 2>&1 >/dev/null); then
    echo "defeat run not caught: $2" >&2; exit 1
  fi
  case "$err" in *"$2"*) ;; *) echo "the refusal does not name '$2': $err" >&2; exit 1 ;; esac
}

# 1. The defeat run of the criterion: a test that returns early without recording itself.
r=$(fixture handwritten)
cat >"$r/pkg/tests/early.rs" <<'RS'
#[test]
fn needs_docker() {
    if std::env::var_os("DOCKER_HOST").is_none() {
        eprintln!("not run: needs_docker: no docker daemon");
        return;
    }
}
RS
expect_fail "$r" "pkg/tests/early.rs:4: a hand-written skip line"
sed -i 's/not run: needs_docker/skipping: needs_docker/' "$r/pkg/tests/early.rs"
expect_fail "$r" "pkg/tests/early.rs:4: a hand-written skip line"
sed -i 's/eprintln!("skipping: /eprintln!("SKIP: /' "$r/pkg/tests/early.rs"
expect_fail "$r" "pkg/tests/early.rs:4: a hand-written skip line"

# 2. A recorder call with no row: listed or refused. With the row it passes.
r=$(fixture undeclared)
cat >"$r/pkg/tests/early.rs" <<'RS'
#[test]
fn needs_docker() {
    if std::env::var_os("DOCKER_HOST").is_none() {
        forge_test_skip::skipping!("no docker daemon");
        return;
    }
}
RS
expect_fail "$r" "pkg/tests/early.rs: records a skip, and ci/skips.tsv has no row"
printf 'early::needs_docker\tno docker daemon in the hand-run image\n' >>"$r/ci/skips.tsv"
python3 ci/skip-sites.py --root "$r" >/dev/null || { echo "a recorded and declared skip failed the check" >&2; exit 1; }
# A row for another crate does not declare it.
printf '# test\treason\nother::needs_docker\tx\n' >"$r/ci/skips.tsv"
expect_fail "$r" "pkg/tests/early.rs: records a skip"

# 3. An ignored test with no row.
r=$(fixture ignored)
cat >"$r/pkg/tests/slow.rs" <<'RS'
#[test]
#[ignore = "needs a model file"]
fn real_model() {}
RS
expect_fail "$r" "pkg/tests/slow.rs:2: #[ignore] test real_model has no row in ci/not-run-in-ci.tsv"
printf 'pkg/tests/slow.rs::real_model\tignored: needs a model file\n' >>"$r/ci/not-run-in-ci.tsv"
python3 ci/skip-sites.py --root "$r" >/dev/null || { echo "a declared ignored test failed the check" >&2; exit 1; }

# 4. A test target behind a feature that is off by default never starts: each of its tests needs a row.
r=$(fixture gated)
printf '\n[features]\ndefault = []\nextra = []\n\n[[test]]\nname = "gated"\nrequired-features = ["extra"]\n' >>"$r/pkg/Cargo.toml"
printf '#[test]\nfn only_with_the_feature() {}\n' >"$r/pkg/tests/gated.rs"
expect_fail "$r" "pkg/tests/gated.rs:2: test only_with_the_feature is behind feature extra"
printf 'pkg/tests/gated.rs::only_with_the_feature\tfeature extra is off in every ci run\n' >>"$r/ci/not-run-in-ci.tsv"
python3 ci/skip-sites.py --root "$r" >/dev/null || { echo "a declared feature-gated test failed the check" >&2; exit 1; }

# 5. A line about part of a test that did run is not a skip.
r=$(fixture partial)
cat >"$r/pkg/tests/part.rs" <<'RS'
#[test]
fn most_of_it_runs() {
    println!("part of the test not run: the optional half");
}
RS
python3 ci/skip-sites.py --root "$r" >/dev/null || { echo "a partial-run line was refused" >&2; exit 1; }

echo "skip-sites selftest: OK"
