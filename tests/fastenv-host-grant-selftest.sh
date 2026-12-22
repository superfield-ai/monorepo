#!/usr/bin/env bash
# tests/fastenv-host-grant-selftest.sh — executed test for scripts/fastenv-host-grant.sh
# (feature fastenv-host-grant-installs-a-prebuilt-launcher).
#
# The script calls sudo, so every run of it goes through run_script, which fails closed:
#   - a copy of the script runs under `env -i` with a PATH that is one scratch directory holding stub sudo, cargo
#     and apparmor_parser, plus links to the few tools it needs;
#   - before each run, those three names must resolve to the stubs under that PATH, and the script text must hold
#     no path to any of them and nothing that goes around PATH;
#   - the run has no_new_privs set, and the test refuses to run as root, so nothing in it can gain root.
# The stubs record their arguments and never run a real command with them.
#
# Cases:
#   prebuilt      — --launcher in a directory holding only the script and a static launcher installs that file
#                   from a private copy that is removed afterwards, calls no cargo, and a file name that starts with "-" is not read as an option;
#   refusals      — a wrong digest, a dynamic file, a file readelf cannot read, no readelf, a missing or
#                   non-regular file, and bad arguments all stop before any sudo call;
#   tamper        — an installed file with another digest is removed and no profile is loaded;
#   installed     — --installed-sha256 exits 0 or 1 without sudo;
#   default       — the default mode still calls scripts/build-fastenv-ns.sh (a stub here);
#   print-profile — --print-profile appends nothing to the profile;
#   subcommand    — every fastenv subcommand a "next:" line names is a command of the built fastenv. This is the one
#                   case that runs the real cargo, and it does not run the script.
#
# Needs bash, readelf, sha256sum, setpriv and cargo. Wired into scripts/ci-gates.sh in the modes that build Rust.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SCRIPT="$ROOT/scripts/fastenv-host-grant.sh"

die() {
  printf 'fastenv-host-grant-selftest: REFUSED: %s\n' "$*" >&2
  exit 1
}

[ "$(id -u)" != 0 ] || die "this test never runs as root"

dest=/usr/local/libexec/fastenv/fastenv-ns
profile=/etc/apparmor.d/fastenv-ns
next_line="next: fastenv probe   (exit 0 = the grant is in place)"
marker=fastenv-host-grant-selftest-stub

scratch=${TMPDIR:-$HOME/tmp}
mkdir -p "$scratch"
tmp=$(mktemp -d "${scratch%/}/fastenv-host-grant.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
# A relative PATH entry would resolve against each run's directory, and a ":" would split it.
case $tmp in
  *:* | *\'*) die "unusable scratch path $tmp" ;;
  /*) ;;
  *) die "scratch path $tmp is not absolute" ;;
esac

bin="$tmp/bin"
installed="$tmp/installed-launcher" # what the stub sudo "installs", in place of the root-owned path
sudo_log="$tmp/sudo.log"
cargo_log="$tmp/cargo.log"
build_log="$tmp/build.log"
mkdir -p "$bin" "$tmp/home" "$tmp/tmpdir"

for tool in bash cat id dirname tail sha256sum readelf mktemp cp rm; do
  path=$(command -v "$tool") || die "$tool is not installed"
  [[ $path == /* ]] || die "$tool resolves to $path, not a file"
  ln -s "$path" "$bin/$tool"
done
real_bash=$(command -v bash)
real_cat=$(command -v cat)
real_rm=$(command -v rm)

cat >"$bin/sudo" <<EOF
#!$real_bash
# $marker
printf '%s\n' "\$*" >>'$sudo_log'
case \${1:-} in
  install)
    if [ -e '$tmp/tamper' ]; then
      printf 'other bytes\n' >'$installed'
    else
      '$real_cat' <"\${@: -2:1}" >'$installed'
    fi ;;
  rm) '$real_rm' -f '$installed' ;;
  tee) '$real_cat' >/dev/null ;;
esac
EOF
cat >"$bin/cargo" <<EOF
#!$real_bash
# $marker
printf '%s\n' "\$*" >>'$cargo_log'
EOF
cat >"$bin/apparmor_parser" <<EOF
#!$real_bash
# $marker
printf '%s\n' "\$*" >>'$tmp/apparmor_parser.log'
'$real_cat' >/dev/null
EOF
chmod 0755 "$bin/sudo" "$bin/cargo" "$bin/apparmor_parser"

no_new_privs=$(setpriv --no-new-privs "$bin/bash" -c \
  'while read -r key value; do [ "$key" != NoNewPrivs: ] || echo "$value"; done </proc/self/status') ||
  die "setpriv --no-new-privs does not work here"
[ "$no_new_privs" = 1 ] || die "no_new_privs is not set under setpriv"

# Dies unless the script at $1 can reach only the stubs.
assert_safe() {
  local script=$1 name got status=0
  [ -f "$script" ] || die "no script at $script"
  grep -nE '/(sudo|apparmor_parser|cargo)([^[:alnum:]_./-]|$)|(^|[^[:alnum:]_])PATH\+?=|command +-[[:alpha:]]*p|hash +-p|enable +-f' \
    "$script" >&2 || status=$?
  [ "$status" = 1 ] || die "$script names sudo, cargo or apparmor_parser by path, or goes around PATH (grep exit $status)"
  for name in sudo cargo apparmor_parser; do
    got=$(env -i PATH="$bin" "$bin/bash" -c 'command -v "$1"' _ "$name") || die "$name does not resolve"
    [ "$got" = "$bin/$name" ] || die "$name resolves to $got, not the stub"
    if [ -L "$got" ] || ! grep -q "$marker" "$got"; then die "$got is not the stub"; fi
  done
}

# run_script DIR SCRIPT ARGS...: runs SCRIPT (relative to DIR, or absolute) from DIR. Sets $status and $out.
status=0
out=""
run_script() {
  local dir=$1 script=$2 path=$2
  shift 2
  [[ $path == /* ]] || path="$dir/$path"
  assert_safe "$path"
  : >"$sudo_log"
  : >"$cargo_log"
  : >"$build_log"
  status=0
  out=$(cd "$dir" && setpriv --no-new-privs env -i HOME="$tmp/home" TMPDIR="$tmp/tmpdir" PATH="$bin" \
    FASTENV_GRANT_SELFTEST_ONLY_READ_PATH="$installed" "$bin/bash" "$script" "$@" 2>&1) || status=$?
  # A prebuilt launcher is installed from a private copy, never from the operator's path. Name it <private>.
  normalize_sudo_log
}
normalize_sudo_log() {
  sed -i -E "s#$tmp/tmpdir/tmp\\.[A-Za-z0-9]+/fastenv-ns#<private>#g" "$sudo_log"
}

failures=0
fail() {
  printf 'FAIL  %s\n' "$*" >&2
  printf '      exit %s, output: %s\n      sudo calls: %s\n' "$status" "$out" "$(cat "$sudo_log")" >&2
  failures=$((failures + 1))
}
pass() { printf 'PASS  %s\n' "$*"; }

sha() {
  local line
  line=$(sha256sum <"$1")
  printf '%s\n' "${line%% *}"
}

# Fixtures. The static launcher is a hand-written ELF64 file with one PT_LOAD header and no PT_INTERP, so no
# compiler is needed. The dynamic one is the host's own sha256sum.
alone="$tmp/alone" # holds the script and the launcher, nothing else: no repository
mkdir -p "$alone"
cp "$SCRIPT" "$alone/fastenv-host-grant.sh"
{
  printf '\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00'
  printf '\x02\x00\x3e\x00\x01\x00\x00\x00'
  printf '\x00\x00\x40\x00\x00\x00\x00\x00'
  printf '\x40\x00\x00\x00\x00\x00\x00\x00'
  printf '\x00\x00\x00\x00\x00\x00\x00\x00'
  printf '\x00\x00\x00\x00\x40\x00\x38\x00\x01\x00\x40\x00\x00\x00\x00\x00'
  printf '\x01\x00\x00\x00\x05\x00\x00\x00'
  printf '\x00\x00\x00\x00\x00\x00\x00\x00'
  printf '\x00\x00\x40\x00\x00\x00\x00\x00'
  printf '\x00\x00\x40\x00\x00\x00\x00\x00'
  printf '\x78\x00\x00\x00\x00\x00\x00\x00'
  printf '\x78\x00\x00\x00\x00\x00\x00\x00'
  printf '\x00\x10\x00\x00\x00\x00\x00\x00'
} >"$alone/fastenv-ns"
static_headers=$(LC_ALL=C readelf -l "$alone/fastenv-ns" 2>&1) || die "readelf refuses the static fixture"
[[ $static_headers == *LOAD* && $static_headers != *INTERP* ]] || die "the static fixture is not static: $static_headers"
static_sha=$(sha "$alone/fastenv-ns")

files="$tmp/files"
mkdir -p "$files/a-directory"
cp "$(command -v sha256sum)" "$files/dynamic"
dynamic_headers=$(LC_ALL=C readelf -l "$files/dynamic")
[[ $dynamic_headers == *'Requesting program interpreter'* ]] || die "the dynamic fixture is not dynamically linked"
printf 'not an ELF file\n' >"$files/text"
other_sha=$(sha "$files/text")

# What sudo must be asked to do for a launcher named $1. The profile steps run only under the AppArmor restriction.
restrict=$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || echo 0)
install_calls() {
  printf 'install -D -o root -g root -m 0755 %s %s\n' "$1" "$dest"
  if [ "$restrict" = 1 ]; then printf 'tee %s\napparmor_parser -r %s\n' "$profile" "$profile"; fi
}

# prebuilt (AC1). The exact sudo argv also shows that the read-path override reaches no sudo call.
listing=$(ls -A "$alone")
[ "$listing" = $'fastenv-host-grant.sh\nfastenv-ns' ] || die "the empty directory holds: $listing"
run_script "$alone" fastenv-host-grant.sh --launcher fastenv-ns --sha256 "$static_sha"
if [ "$status" = 0 ] && [ "$(cat "$sudo_log")" = "$(install_calls "<private>")" ] && [ ! -s "$cargo_log" ] &&
  [ "${out##*$'\n'}" = "$next_line" ] && [ "$(ls -A "$alone")" = "$listing" ] &&
  [ "$(sha "$installed")" = "$static_sha" ] && [ -z "$(ls -A "$tmp/tmpdir")" ]; then
  pass "prebuilt: installs the given file from a directory with no repository, with no cargo"
else
  fail "prebuilt: expected exit 0, the install argv, no cargo call and the next: line"
fi

cp "$alone/fastenv-ns" "$files/-launcher"
run_script "$files" "$alone/fastenv-host-grant.sh" --launcher -launcher --sha256 "$static_sha"
if [ "$status" = 0 ] && [ "$(cat "$sudo_log")" = "$(install_calls "<private>")" ]; then
  pass "prebuilt: a file name that starts with - is passed to install as ./-launcher"
else
  fail "prebuilt: a file name that starts with - must reach install as a path"
fi

# refusals (AC2, AC3). refused NAME WANT_STATUS ARGS...
refused() {
  local name=$1 want=$2
  shift 2
  run_script "$files" "$alone/fastenv-host-grant.sh" "$@"
  if [ "$status" = "$want" ] && [ ! -s "$sudo_log" ] && [ ! -s "$cargo_log" ]; then
    pass "refusals: $name stops before any sudo call"
  else
    fail "refusals: $name: expected exit $want and no sudo or cargo call"
  fi
}

refused "a wrong digest" 1 --launcher "$alone/fastenv-ns" --sha256 "$other_sha"
if [ "$(grep -c '' <<<"$out")" = 1 ] && [[ $out == *"$static_sha"* && $out == *"$other_sha"* ]]; then
  pass "refusals: the wrong-digest refusal is one line that names both digests"
else
  fail "refusals: the wrong-digest refusal must be one line naming $static_sha and $other_sha"
fi

refused "a dynamically linked file" 1 --launcher dynamic --sha256 "$(sha "$files/dynamic")"
[[ $out == *'dynamic loader'* ]] || fail "refusals: the dynamic file was refused for another reason"
refused "a file readelf cannot read" 1 --launcher text --sha256 "$other_sha"
[[ $out == *'readelf cannot read'* ]] || fail "refusals: the non-ELF file was refused for another reason"
rm "$bin/readelf"
refused "a host with no readelf" 1 --launcher "$alone/fastenv-ns" --sha256 "$static_sha"
[[ $out == *'readelf cannot read'* ]] || fail "refusals: without readelf the file was refused for another reason"
ln -s "$(command -v readelf)" "$bin/readelf"
refused "a missing file" 1 --launcher absent --sha256 "$static_sha"
refused "a directory" 1 --launcher a-directory --sha256 "$static_sha"
refused "no file" 2 --launcher
refused "no --sha256" 2 --launcher text
refused "no digest" 2 --launcher text --sha256
refused "a short digest" 2 --launcher text --sha256 abc123
refused "a digest that is not hex" 2 --launcher text --sha256 "${other_sha%?}g"
refused "an empty file name" 2 --launcher "" --sha256 "$other_sha"
refused "another flag in place of --sha256" 2 --launcher text --sha1 "$other_sha"
refused "an extra argument" 2 --launcher text --sha256 "$other_sha" extra
refused "--installed-sha256 with no digest" 2 --installed-sha256
refused "--installed-sha256 with a bad digest" 2 --installed-sha256 xyz
refused "--installed-sha256 with an extra argument" 2 --installed-sha256 "$other_sha" extra
refused "an unknown flag" 2 --bogus
refused "an empty first argument" 2 "" --launcher

# tamper: the file changes between the digest check and the install.
: >"$tmp/tamper"
run_script "$alone" fastenv-host-grant.sh --launcher fastenv-ns --sha256 "$static_sha"
rm "$tmp/tamper"
if [ "$status" = 1 ] &&
  [ "$(cat "$sudo_log")" = "install -D -o root -g root -m 0755 <private> $dest"$'\n'"rm -f -- $dest" ] &&
  [ ! -e "$installed" ] && [[ $out != *next:* ]]; then
  pass "tamper: an installed file with another digest is removed and no profile is loaded"
else
  fail "tamper: expected install, then removal of $dest, then exit 1"
fi

# installed (AC4).
installed_case() {
  local name=$1 want_status=$2 want_out=$3 digest=$4
  run_script "$files" "$alone/fastenv-host-grant.sh" --installed-sha256 "$digest"
  if [ "$status" = "$want_status" ] && [ "$out" = "$want_out" ] && [ ! -s "$sudo_log" ] && [ ! -s "$cargo_log" ]; then
    pass "installed: $name exits $want_status with no sudo call"
  else
    fail "installed: $name: expected exit $want_status, output '$want_out' and no sudo call"
  fi
}
cp "$alone/fastenv-ns" "$installed"
installed_case "a matching file" 0 "" "$static_sha"
installed_case "a matching file named in upper case" 0 "" "${static_sha^^}"
installed_case "a different file" 1 "$static_sha" "$other_sha"
rm "$installed"
installed_case "a missing file" 1 none "$static_sha"

# default (AC6): a scratch tree with the script and a stub build script, run from outside it.
repo="$tmp/repo"
mkdir -p "$repo/scripts"
cp "$SCRIPT" "$repo/scripts/fastenv-host-grant.sh"
cat >"$repo/scripts/build-fastenv-ns.sh" <<EOF
printf '%s %s\n' "\$PWD" "\$CARGO_TARGET_DIR" >>'$build_log'
echo "building"
echo '$alone/fastenv-ns'
EOF
run_script "$files" "$repo/scripts/fastenv-host-grant.sh"
if [ "$status" = 0 ] && [ "$(cat "$build_log")" = "$repo $tmp/home/tmp/fastenv-target" ] &&
  [ "$(cat "$sudo_log")" = "$(install_calls "$alone/fastenv-ns")" ] && [ ! -s "$cargo_log" ] &&
  [ "${out##*$'\n'}" = "$next_line" ]; then
  pass "default: calls scripts/build-fastenv-ns.sh and installs what it built"
else
  fail "default: expected one build from $repo (got: $(cat "$build_log")), the install and the next: line"
fi

# print-profile
run_script "$files" "$alone/fastenv-host-grant.sh" --print-profile
if [ "$status" = 0 ] && [ "${out##*$'\n'}" = "}" ] && [[ $out != *next:* ]] && [ ! -s "$sudo_log" ]; then
  pass "print-profile: prints the profile alone"
else
  fail "print-profile: expected the profile and nothing after it"
fi

# subcommand (AC5). No run of the script: its text, and the help of the real fastenv.
status=0
out=""
: >"$sudo_log"
# `cargo run -p fastenv ... -- X` and `fastenv X` both name the subcommand X.
named=$(grep -vE '^[[:space:]]*#' "$SCRIPT" | grep 'next:' |
  sed -E 's/cargo run [^;&|]*fastenv[^;&|]* -- +/fastenv /g' |
  grep -oE '(^|[^[:alnum:]_./-])fastenv +[a-z][a-z0-9-]*' | awk '{ print $NF }' | sort -u) || named=""
help=$(cd "$ROOT" && cargo run -q --locked -p fastenv-cli --bin fastenv -- --help) || help=""
# The first column of the Commands section, so a word in a description does not count.
commands=$(awk '/^Commands:$/ { on = 1; next } /^[^ ]/ || /^$/ { on = 0 } on && /^  [a-z]/ { print $1 }' <<<"$help")
if [ -z "$named" ]; then
  fail "subcommand: no next: line of the script names a fastenv subcommand"
elif [ -z "$commands" ]; then
  fail "subcommand: cargo run -p fastenv-cli -- --help listed no command"
else
  for name in $named; do
    if grep -qxF -- "$name" <<<"$commands"; then
      pass "subcommand: fastenv $name is a command of the built fastenv"
    else
      fail "subcommand: a next: line names 'fastenv $name', and fastenv --help has no such command"
    fi
  done
fi

if [ "$failures" -ne 0 ]; then
  echo "fastenv-host-grant-selftest: $failures case(s) failed" >&2
  exit 1
fi
echo "fastenv-host-grant-selftest: OK"
