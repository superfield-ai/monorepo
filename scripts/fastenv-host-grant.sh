#!/usr/bin/env bash
# fastenv-host-grant.sh — the one-time operator step of the fastenv host grant
# (crates/fastenv/docs/redesign-architecture.md section 3, decision OD-5).
#
# Run it as yourself, from the repository root:   bash scripts/fastenv-host-grant.sh
# It builds the static launcher as you, then uses sudo for exactly two things:
# installing the launcher at the root-owned path and loading its AppArmor profile.
# Nothing else runs as root. Re-running it is safe: it replaces both files.
#
#   bash scripts/fastenv-host-grant.sh --print-profile   print the profile, change nothing
#   bash scripts/fastenv-host-grant.sh --check           check the profile's syntax, change nothing
#   bash scripts/fastenv-host-grant.sh --remove          take the grant away again

set -euo pipefail
cd "$(dirname "$0")/.."

dest=/usr/local/libexec/fastenv/fastenv-ns
profile=/etc/apparmor.d/fastenv-ns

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

case "${1:-}" in
  --print-profile) profile_text; exit 0 ;;
  --check)
    profile_text | apparmor_parser -QTK >/dev/null && echo "profile syntax ok"
    exit 0 ;;
  --remove)
    sudo sh -c "apparmor_parser -R $profile 2>/dev/null || true; rm -f $profile $dest"
    echo "fastenv host grant removed"
    exit 0 ;;
  "") ;;
  *) echo "usage: $0 [--print-profile|--check|--remove]" >&2; exit 2 ;;
esac

# The build runs as the invoking user, never as root. The script refuses to be run under sudo.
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

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$HOME/tmp/fastenv-target}
built=$(bash scripts/build-fastenv-ns.sh | tail -1)
echo "built $built"

if [ "$restrict" = 1 ]; then   # refuse before touching the system if the syntax is wrong
  profile_text | apparmor_parser -QTK >/dev/null
fi

sudo install -D -o root -g root -m 0755 "$built" "$dest"
if [ "$restrict" = 1 ]; then
  profile_text | sudo tee "$profile" >/dev/null
  sudo apparmor_parser -r "$profile"
fi
echo "installed $dest"

echo "next: cargo run -p fastenv -- doctor   (host_grant must read ok)"
