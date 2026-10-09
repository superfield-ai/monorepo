#!/usr/bin/env bash
#
# Install flowd under one of two named install profiles
# (docs/technical/daemon.md §9, `protected-install-profile`):
#
#   --profile protected (default): the `flowd` system user, the `flowd` and
#       `flowd-clients` groups, every path §3 lists with the ownership and
#       mode listed there (key custody under /etc/flowd), the built `flowd`
#       binary, the systemd unit, and the flowd-watchdog binary + unit. Root only.
#   --profile developer: the same-user path lazy-spawn.md §8 calls
#       dogfooding. No account, no root: the §3 layout is created under
#       --prefix (required), owned by the invoking user, and flowd's own
#       startup qualification will report `developer` for it by design.
#
# Usage:
#     sudo scripts/install-flowd.sh
#     sudo scripts/install-flowd.sh --binary target/release/flowd
#     sudo scripts/install-flowd.sh --prefix /tmp/flowd-scratch   # testing
#     scripts/install-flowd.sh --profile developer --prefix ~/.local/flowd
#     scripts/install-flowd.sh --dry-run [--profile ...]   # print the plan
#
# --dry-run prints every account, directory, file, mode and unit the chosen
# profile would create, as `plan: <kind> <path> <owner:group> <mode>` lines,
# and changes nothing; it needs neither root nor a built binary.
#
# --prefix redirects every absolute path in §3's table under PREFIX (e.g.
# PREFIX/etc/flowd instead of /etc/flowd) without changing who owns them —
# ownership is always the real `flowd`/`root`/`flowd-clients` principals,
# because flowd's own self-check (crates/flowd/src/selfcheck.rs) resolves
# those by name via NSS (getpwnam/getgrnam) regardless of where the files
# it is checking happen to sit. This is what lets this feature's test plan
# ("run scripts/install-flowd.sh on a scratch prefix and assert every path
# ... exists with the listed owner and mode") exercise the real install
# logic without touching the machine's real /etc, /run, /var — root is
# still required (creating/chowning to the flowd user needs it), but the
# real filesystem is not.
#
# Idempotent: re-running after a partial or previous install only creates
# what is missing and never overwrites an existing config.yaml/policy.yaml.

set -euo pipefail

PREFIX=""
BINARY=""
PROFILE="protected"
DRY_RUN=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --profile)
            PROFILE="$2"
            shift 2
            ;;
        --profile=*)
            PROFILE="${1#--profile=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --prefix)
            PREFIX="$2"
            shift 2
            ;;
        --prefix=*)
            PREFIX="${1#--prefix=}"
            shift
            ;;
        --binary)
            BINARY="$2"
            shift 2
            ;;
        --binary=*)
            BINARY="${1#--binary=}"
            shift
            ;;
        -h|--help)
            sed -n '2,30p' "$0"
            exit 0
            ;;
        *)
            echo "install-flowd.sh: unknown argument '$1'" >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    protected|developer) ;;
    *)
        echo "install-flowd.sh: unknown --profile '$PROFILE' (expected 'protected' or 'developer')" >&2
        exit 2
        ;;
esac

if [[ "$PROFILE" == "developer" && -z "$PREFIX" ]]; then
    echo "install-flowd.sh: --profile developer requires --prefix (it never touches /etc, /run, /var)" >&2
    exit 2
fi

if [[ "$DRY_RUN" -eq 0 && "$PROFILE" == "protected" && "$(id -u)" -ne 0 ]]; then
    echo "install-flowd.sh: --profile protected must run as root (creates a system user/group and chowns to them)" >&2
    exit 1
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ -z "$BINARY" ]]; then
    BINARY="${REPO_ROOT}/target/release/flowd"
fi
if [[ "$DRY_RUN" -eq 0 && ! -x "$BINARY" ]]; then
    echo "install-flowd.sh: no built binary at '$BINARY' — run \`cargo build --release -p forge-flowd\` first, or pass --binary PATH" >&2
    exit 1
fi

BIN_DIR="${PREFIX}/usr/local/bin"
RUN_DIR="${PREFIX}/run/flowd"
ETC_DIR="${PREFIX}/etc/flowd"
VARLIB_DIR="${PREFIX}/var/lib/flowd"
VARLOG_DIR="${PREFIX}/var/log/flowd"
UNIT_DIR="${PREFIX}/etc/systemd/system"

log() { echo "install-flowd.sh: $*"; }

# --- dry run: render the plan for the chosen profile and stop ---
#
# Every line is `plan: <kind> <path> <owner:group> <mode>`, so a test can
# assert the protected plan names the account, the §3 table, the key custody
# paths and both units, and the developer plan names no account and no unit.

if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "plan: profile ${PROFILE}"
    if [[ "$PROFILE" == "protected" ]]; then
        OWNER="flowd"; GROUP="flowd"; CLIENTS="flowd-clients"
        echo "plan: group flowd-clients system"
        echo "plan: group flowd system"
        echo "plan: user flowd system nologin groups=docker,flowd-clients"
        echo "plan: binary ${BIN_DIR}/flowd root:root 0755"
    else
        OWNER="$(id -un)"; GROUP="$(id -gn)"; CLIENTS="$GROUP"
        echo "plan: user ${OWNER} (same-user; no account created)"
        echo "plan: binary ${BIN_DIR}/flowd ${OWNER}:${GROUP} 0755"
    fi
    echo "plan: dir ${RUN_DIR} ${OWNER}:${CLIENTS} 0750"
    echo "plan: dir ${RUN_DIR}/runs ${OWNER}:${GROUP} 0770"
    echo "plan: dir ${ETC_DIR} ${OWNER}:${GROUP} 0700"
    echo "plan: file ${ETC_DIR}/config.yaml ${OWNER}:${GROUP} 0600"
    echo "plan: file ${ETC_DIR}/policy.yaml ${OWNER}:${GROUP} 0600"
    echo "plan: dir ${ETC_DIR}/secrets ${OWNER}:${GROUP} 0700"
    echo "plan: key ${ETC_DIR}/push-key ${OWNER}:${GROUP} 0600"
    echo "plan: key ${ETC_DIR}/receipt.key ${OWNER}:${GROUP} 0600 (generated by flowd on first start)"
    echo "plan: dir ${VARLIB_DIR}/cache ${OWNER}:${CLIENTS} 2770"
    echo "plan: dir ${VARLIB_DIR}/repos ${OWNER}:${GROUP} 0700"
    echo "plan: dir ${VARLOG_DIR} ${OWNER}:${GROUP} 0750"
    echo "plan: dir ${VARLOG_DIR}/ci ${OWNER}:${CLIENTS} 0750"
    echo "plan: file ${VARLOG_DIR}/gate-audit.jsonl ${OWNER}:${GROUP} 0600"
    echo "plan: file ${VARLOG_DIR}/runs.jsonl ${OWNER}:${GROUP} 0600"
    if [[ "$PROFILE" == "protected" ]]; then
        echo "plan: unit ${UNIT_DIR}/flowd.service root:root 0644"
        echo "plan: unit ${UNIT_DIR}/flowd-watchdog.service root:root 0644"
        echo "plan: binary ${BIN_DIR}/flowd-watchdog root:root 0755"
        echo "plan: dir ${VARLIB_DIR}/watchdog flowd:flowd 0700"
    fi
    exit 0
fi

# --- users and groups (docs/technical/daemon.md §3, "Users and groups") ---
#
# The developer profile creates no account: every path is owned by the
# invoking user, which is exactly what flowd's startup qualification
# (crates/flowd/src/profile.rs) reports as `developer`.

if [[ "$PROFILE" == "developer" ]]; then
    FLOWD_UID="$(id -u)"
    FLOWD_GID="$(id -g)"
    CLIENTS_GID="$FLOWD_GID"
    ROOT_UID="$FLOWD_UID"
    ROOT_GID="$FLOWD_GID"
elif ! getent group flowd-clients >/dev/null; then
    log "creating group flowd-clients"
    groupadd --system flowd-clients
fi

if [[ "$PROFILE" == "protected" ]] && ! getent group flowd >/dev/null; then
    log "creating group flowd"
    groupadd --system flowd
fi

if [[ "$PROFILE" == "developer" ]]; then
    :
elif ! id -u flowd >/dev/null 2>&1; then
    log "creating system user flowd"
    useradd --system --gid flowd --groups docker,flowd-clients \
        --home-dir /nonexistent --no-create-home --shell /usr/sbin/nologin flowd
else
    # flowd-clients membership is what lets flowd's own process correct its
    # runtime directory/socket group at startup — see
    # crates/flowd/src/server.rs's chgrp_to_flowd_clients doc comment.
    log "flowd user already exists; ensuring docker/flowd-clients membership"
    usermod --append --groups docker,flowd-clients flowd
fi

if [[ "$PROFILE" == "protected" ]]; then
    FLOWD_UID="$(id -u flowd)"
    FLOWD_GID="$(getent group flowd | cut -d: -f3)"
    CLIENTS_GID="$(getent group flowd-clients | cut -d: -f3)"
    ROOT_UID=0
    ROOT_GID=0
fi

own() { chown "$2:$3" "$1"; }
mode() { chmod "$2" "$1"; }
mkown() { mkdir -p "$1"; own "$1" "$2" "$3"; mode "$1" "$4"; }

# --- /usr/local/bin/flowd, root:root, 0755 ---

mkdir -p "$BIN_DIR"
install -o "$ROOT_UID" -g "$ROOT_GID" -m 0755 "$BINARY" "${BIN_DIR}/flowd"
log "installed ${BIN_DIR}/flowd (root:root 0755)"

# --- /run/flowd/, flowd:flowd-clients, 0750 ---
#
# In production this is systemd's RuntimeDirectory=flowd, recreated fresh on
# every start (RuntimeDirectoryPreserve=no); flowd's Group=flowd unit
# setting means systemd itself creates it as flowd:flowd, not
# flowd:flowd-clients — flowd corrects the group itself at startup (see
# server::chgrp_to_flowd_clients). Creating it here too means a scratch
# --prefix install (no systemd involved) still ends up with every §3 path
# present and correctly owned for this feature's own tests.

mkown "$RUN_DIR" "$FLOWD_UID" "$CLIENTS_GID" 0750
mkown "${RUN_DIR}/runs" "$FLOWD_UID" "$FLOWD_GID" 0770
log "created ${RUN_DIR} (flowd:flowd-clients 0750)"

# --- /etc/flowd/*, flowd:flowd, 0600/0700 ---

mkown "$ETC_DIR" "$FLOWD_UID" "$FLOWD_GID" 0700

CONFIG_YAML="${ETC_DIR}/config.yaml"
if [[ ! -e "$CONFIG_YAML" ]]; then
    # Paths below are PREFIX-relative so a --prefix install's flowd, pointed
    # at this config.yaml, resolves run_root/cache_root/log_root (and
    # therefore /run/flowd/ itself, derived from run_root's parent — see
    # crates/flowd/src/selfcheck.rs's real_paths) under the same scratch
    # tree install-flowd.sh just populated, never the real host paths.
    cat > "$CONFIG_YAML" <<EOF
# flowd node configuration — docs/technical/daemon.md §5.1.
# Seeded by scripts/install-flowd.sh; add real capability_grants (and, once
# later features land, network_grants/secret_grants/push) before any step
# will be granted anything.
# profile states the operator's intent (daemon.md §9): flowd still
# qualifies the install itself at startup, and a protected declaration
# that fails qualification refuses to start instead of downgrading.
profile: ${PROFILE}
socket: ${RUN_DIR}/flowd.sock
cache_root: ${VARLIB_DIR}/cache
run_root: ${RUN_DIR}/runs
log_root: ${VARLOG_DIR}
capability_grants: []
EOF
fi
own "$CONFIG_YAML" "$FLOWD_UID" "$FLOWD_GID"
mode "$CONFIG_YAML" 0600
log "config.yaml at ${CONFIG_YAML} (flowd:flowd 0600)"

POLICY_YAML="${ETC_DIR}/policy.yaml"
if [[ ! -e "$POLICY_YAML" ]]; then
    cat > "$POLICY_YAML" <<'EOF'
# flowd gate policy — docs/technical/daemon.md §5.2.
# Seeded empty by scripts/install-flowd.sh; flowd-gate-authority is the
# feature that first reads this file's `gate:` entries.
gate: []
EOF
fi
own "$POLICY_YAML" "$FLOWD_UID" "$FLOWD_GID"
mode "$POLICY_YAML" 0600
log "policy.yaml at ${POLICY_YAML} (flowd:flowd 0600)"

mkown "${ETC_DIR}/secrets" "$FLOWD_UID" "$FLOWD_GID" 0700
log "secrets/ at ${ETC_DIR}/secrets (flowd:flowd 0700)"

PUSH_KEY="${ETC_DIR}/push-key"
if [[ ! -e "$PUSH_KEY" ]]; then
    printf '# placeholder — replace with a real ssh private key for push.key (daemon.md §5.1)\n' > "$PUSH_KEY"
fi
own "$PUSH_KEY" "$FLOWD_UID" "$FLOWD_GID"
mode "$PUSH_KEY" 0600
log "push-key at ${PUSH_KEY} (flowd:flowd 0600, placeholder until flowd-gate-authority)"

# The dedicated receipt signing key (signed-receipts, daemon.md §7.4) is
# generated by flowd itself on first start at ${ETC_DIR}/receipt.key, mode
# 0600, owned by the account flowd runs as. Nothing is written here: the
# installer never holds receipt key material. An existing key is kept as is.
RECEIPT_KEY="${ETC_DIR}/receipt.key"
if [[ -e "$RECEIPT_KEY" ]]; then
    own "$RECEIPT_KEY" "$FLOWD_UID" "$FLOWD_GID"
    mode "$RECEIPT_KEY" 0600
    log "receipt.key at ${RECEIPT_KEY} (flowd:flowd 0600, kept)"
else
    log "receipt.key will be generated by flowd at ${RECEIPT_KEY} on first start (flowd:flowd 0600)"
fi

# --- /var/lib/flowd/*, 0700 flowd:flowd or 2770 flowd:flowd-clients ---

mkown "${VARLIB_DIR}/cache" "$FLOWD_UID" "$CLIENTS_GID" 2770
log "cache/ at ${VARLIB_DIR}/cache (flowd:flowd-clients 2770, setgid)"

mkown "${VARLIB_DIR}/repos" "$FLOWD_UID" "$FLOWD_GID" 0700
log "repos/ at ${VARLIB_DIR}/repos (flowd:flowd 0700)"

# --- /var/log/flowd/*, 0600 flowd:flowd (ledgers) / 0640 flowd:flowd-clients (per-run) ---

mkown "$VARLOG_DIR" "$FLOWD_UID" "$FLOWD_GID" 0750
mkown "${VARLOG_DIR}/ci" "$FLOWD_UID" "$CLIENTS_GID" 0750

for ledger in gate-audit.jsonl runs.jsonl; do
    path="${VARLOG_DIR}/${ledger}"
    [[ -e "$path" ]] || : > "$path"
    own "$path" "$FLOWD_UID" "$FLOWD_GID"
    mode "$path" 0600
done
log "gate-audit.jsonl and runs.jsonl at ${VARLOG_DIR} (flowd:flowd 0600)"

# --- systemd units (protected profile only; daemon.md §9) ---
#
# The watchdog unit runs `flowd-watchdog` (`execution-watchdog`, daemon.md
# §4.2): the authority-owned process that bounds every attempt even when
# flowd is stuck or dead. It is installed as the same user as flowd (so flowd
# can read the renewal token beside the socket) and is wanted by flowd.service
# so that `systemctl enable flowd` brings it along; it does not depend on
# flowd and keeps running across flowd restarts.

if [[ "$PROFILE" == "protected" ]]; then
    mkdir -p "$UNIT_DIR"
    install -o "$ROOT_UID" -g "$ROOT_GID" -m 0644 "${REPO_ROOT}/scripts/flowd.service" \
        "${UNIT_DIR}/flowd.service"
    log "unit at ${UNIT_DIR}/flowd.service (root:root 0644)"
    WATCHDOG_BIN_SRC="$(dirname "$BINARY")/flowd-watchdog"
    if [[ -x "$WATCHDOG_BIN_SRC" ]]; then
        install -o "$ROOT_UID" -g "$ROOT_GID" -m 0755 "$WATCHDOG_BIN_SRC" \
            "${BIN_DIR}/flowd-watchdog"
        log "binary at ${BIN_DIR}/flowd-watchdog (root:root 0755)"
    else
        log "warning: ${WATCHDOG_BIN_SRC} not built; ${BIN_DIR}/flowd-watchdog not installed (cargo build --release -p flowd-watchdog)"
    fi
    WATCHDOG_STATE="${VARLIB_DIR}/watchdog"
    mkdir -p "$WATCHDOG_STATE"
    own "$WATCHDOG_STATE" "$FLOWD_UID" "$FLOWD_GID"
    mode "$WATCHDOG_STATE" 0700
    log "watchdog registry dir at ${WATCHDOG_STATE} (flowd:flowd 0700)"
    WATCHDOG_UNIT="${UNIT_DIR}/flowd-watchdog.service"
    cat > "$WATCHDOG_UNIT" <<'UNIT'
[Unit]
Description=flowd-watchdog — independent execution watchdog (docs/technical/daemon.md §4.2)
Requires=docker.service
After=docker.service

[Service]
User=flowd
Group=flowd
SupplementaryGroups=docker
# /run/flowd is created by flowd.service's RuntimeDirectory=; the watchdog
# puts its socket and token beside flowd's socket there.
RuntimeDirectory=flowd
RuntimeDirectoryPreserve=yes
RuntimeDirectoryMode=0750
ExecStart=/usr/local/bin/flowd-watchdog --socket /run/flowd/flowd-watchdog.sock --token /run/flowd/flowd-watchdog.token --registry /var/lib/flowd/watchdog/registry.json
Restart=always
RestartSec=1
KillMode=mixed
TimeoutStopSec=15
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/flowd/watchdog /run/flowd
ProtectHome=yes

# flowd wants us, we do not need flowd: an attempt stays bounded while
# flowd is stopped, restarting, or wedged.
[Install]
WantedBy=multi-user.target flowd.service
UNIT
    own "$WATCHDOG_UNIT" "$ROOT_UID" "$ROOT_GID"
    mode "$WATCHDOG_UNIT" 0644
    log "watchdog unit at ${WATCHDOG_UNIT} (root:root 0644; enable with: systemctl enable --now flowd-watchdog)"
fi

log "install complete (profile: ${PROFILE})."
if [[ "$PROFILE" == "protected" && -z "$PREFIX" ]]; then
    cat <<EOF

Next steps, in this order (daemon.md §9.4): install, bootstrap, start,
verify the fingerprint, enrol controllers.
  1. Finish ${CONFIG_YAML}: capability_grants (and, later,
     network_grants/secret_grants/push), and for the v2 endpoint
     endpoint:, tls_cert:, tls_key: and installation:.
  2. Add the operator's uid to flowd-clients: usermod -aG flowd-clients <uid's user>
     (and remove it from docker, per daemon.md §2/§9).
  3. Bootstrap the operator credential, once, before the first start:
         flowd bootstrap operator --config ${CONFIG_YAML} --out /root/flowd-operator.token
     It prints the server certificate's SHA-256 fingerprint and writes the
     credential to that 0600 file exactly once; nothing else ever stores it.
     A second run is refused. Lost it? \`--recover\` as root (daemon.md §9.4).
  4. systemctl daemon-reload && systemctl enable --now flowd
     flowd's first log line names the active profile; it must say
     "install profile: protected", else it lists the failed checks.
  5. On each client, verify the fingerprint from step 3 against the
     endpoint out of band before trusting it, then enrol controllers with
     the operator credential (EnrollController); worker sessions descend
     from those and never reach the administrative route.
EOF
elif [[ "$PROFILE" == "developer" ]]; then
    cat <<EOF

Developer install under ${PREFIX}: start flowd with
    flowd --config ${CONFIG_YAML}
It will report "install profile: developer" by design (no separate uid).
EOF
fi
