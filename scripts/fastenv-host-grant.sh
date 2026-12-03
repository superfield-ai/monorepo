#!/usr/bin/env bash
# fastenv-host-grant.sh — the one-time operator step of the fastenv host grant
# (crates/fastenv/docs/redesign-architecture.md section 3, decision OD-5).
#
# Run it as yourself, from the repository root:   bash scripts/fastenv-host-grant.sh
# It builds the static launcher as you, then uses sudo for exactly two things:
# installing the launcher at the root-owned path and loading its AppArmor profile.
# Nothing else runs as root. Re-running it is safe: it replaces both files.
# (A prebuilt launcher that changes during the install is removed again, with sudo.)
#
# On a host where nothing is built, copy this script and a launcher built on another host, and run from any
# directory (no repository, no cargo):
#
#   bash fastenv-host-grant.sh --launcher FILE --sha256 HEX
#       install FILE, whose sha256 is HEX. Take HEX from the build host, never from the copied directory.
#       Check this script's own digest against the build host's too: nothing here verifies the script itself.
#   bash fastenv-host-grant.sh --installed-sha256 HEX
#       without sudo: exit 0 if the installed launcher's sha256 is HEX, else print it (or "none") and exit 1
#
#   bash scripts/fastenv-host-grant.sh --print-profile   print the profile, change nothing
#   bash scripts/fastenv-host-grant.sh --check           check the profile's syntax, change nothing
#   bash scripts/fastenv-host-grant.sh --remove          take the grant away again

set -euo pipefail

dest=/usr/local/libexec/fastenv/fastenv-ns
profile=/etc/apparmor.d/fastenv-ns
# Only tests/fastenv-host-grant-selftest.sh sets this. It moves where the installed launcher is READ from.
# Every sudo command names $dest.
read_dest=${FASTENV_GRANT_SELFTEST_ONLY_READ_PATH:-$dest}

# The profile names the exact path, so a copy of the launcher elsewhere gets no grant (G-4).
# `userns` lifts the unprivileged-userns restriction for this binary only. The ptrace deny
# binds only confined tracers: the kernel skips it for an unconfined one. G-6 containment
# comes from Yama scope 1, the PID namespace, PR_SET_DUMPABLE 0, and the launcher's
# TracerPid refusal (crates/fastenv/docs/redesign-architecture.md, G-6).
profile_text() {
  cat <<EOF
abi <abi/4.0>,
include <tunables/global>

profile fastenv-ns $dest flags=(unconfined) {
  userns,
  deny ptrace (readby, tracedby),
}
EOF
}

usage() {
  echo "usage: $0 [--print-profile|--check|--remove|--launcher FILE --sha256 HEX|--installed-sha256 HEX]" >&2
  exit 2
}

is_sha256() { [[ $1 =~ ^[[:xdigit:]]{64}$ ]]; }

sha256_of() {
  local line
  line=$(sha256sum <"$1") || return 1
  printf '%s\n' "${line%% *}"
}

launcher=""
want=""   # the sha256 a prebuilt launcher must have. Empty: build the launcher here.
case "${1:-}" in
  --print-profile) profile_text; exit 0 ;;
  --check)
    profile_text | apparmor_parser -QTK >/dev/null && echo "profile syntax ok"
    exit 0 ;;
  --remove)
    sudo sh -c "apparmor_parser -R $profile 2>/dev/null || true; rm -f $profile $dest"
    echo "fastenv host grant removed"
    exit 0 ;;
  --launcher)
    [ $# = 4 ] && [ -n "$2" ] && [ "$3" = --sha256 ] && is_sha256 "$4" || usage
    launcher=$2
    want=${4,,}
    # install would read a leading "-" as an option, and readelf a leading "@" as a file of options.
    case $launcher in -* | @*) launcher=./$launcher ;; esac ;;
  --installed-sha256)
    [ $# = 2 ] && is_sha256 "$2" || usage
    installed=none
    if [ -f "$read_dest" ]; then installed=$(sha256_of "$read_dest"); fi
    [ "$installed" != "${2,,}" ] || exit 0
    echo "$installed"
    exit 1 ;;
  "") [ $# = 0 ] || usage ;;
  *) usage ;;
esac

# The build and the install run as the invoking user, never as root. The script refuses to be run under sudo.
if [ "$(id -u)" = 0 ]; then
  echo "fastenv-host-grant: run this as your own user, it calls sudo itself" >&2
  exit 1
fi

# AppArmor restriction of unprivileged user namespaces (H-1). Without it no profile is needed.
restrict=$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || echo 0)
max_ns=$(cat /proc/sys/user/max_user_namespaces 2>/dev/null || echo 0)
if [ "$max_ns" = 0 ]; then
  echo "fastenv-host-grant: user.max_user_namespaces is 0: this host is out of scope for fastenv" >&2
  exit 1
fi

# Get the launcher: build it from the repository, or check the prebuilt file. Both happen before any sudo call.
if [ -z "$want" ]; then
  cd "$(dirname "$0")/.."
  export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$HOME/tmp/fastenv-target}
  launcher=$(bash scripts/build-fastenv-ns.sh | tail -1)
  echo "built $launcher"
else
  if [ ! -f "$launcher" ]; then
    echo "fastenv-host-grant: refused: $launcher is not a regular file" >&2
    exit 1
  fi
  # Root must never re-open the operator's path: whoever can write it could swap the file after the checks.
  # So copy it once into a private directory, then hash, check and install only that copy.
  private=$(mktemp -d)
  trap 'rm -rf -- "$private"' EXIT
  cp -- "$launcher" "$private/fastenv-ns"
  launcher=$private/fastenv-ns
  got=$(sha256_of "$launcher")
  if [ "$got" != "$want" ]; then
    echo "fastenv-host-grant: refused: the file has sha256 $got, not the --sha256 $want" >&2
    exit 1
  fi
  # The rule of scripts/build-fastenv-ns.sh: no dynamic loader (G-5). A file readelf cannot read is refused too,
  # and so is one with no loadable segment, because readelf exits 0 on a truncated file.
  if ! headers=$(LC_ALL=C readelf -l "$launcher" 2>&1) || [[ $headers == *'readelf: Error'* ]] ||
    [[ $headers != *LOAD* ]]; then
    echo "fastenv-host-grant: refused: readelf cannot read a loadable ELF file: $headers" >&2
    exit 1
  fi
  if [[ $headers == *'Requesting program interpreter'* || $headers == *INTERP* ]]; then
    echo "fastenv-host-grant: refused: the file has a dynamic loader" >&2
    exit 1
  fi
fi

if [ "$restrict" = 1 ]; then   # refuse before touching the system if the syntax is wrong
  profile_text | apparmor_parser -QTK >/dev/null
fi

sudo install -D -o root -g root -m 0755 "$launcher" "$dest"
# A prebuilt file can change between the check above and the install, so check what was installed.
if [ -n "$want" ]; then
  installed=$(sha256_of "$read_dest") || installed=none
  if [ "$installed" != "$want" ]; then
    echo "fastenv-host-grant: refused: the installed launcher has sha256 $installed, not the --sha256 $want; removing $dest" >&2
    sudo rm -f -- "$dest"
    exit 1
  fi
fi
if [ "$restrict" = 1 ]; then
  profile_text | sudo tee "$profile" >/dev/null
  sudo apparmor_parser -r "$profile"
fi
echo "installed $dest"

echo "next: fastenv probe   (exit 0 = the grant is in place)"
