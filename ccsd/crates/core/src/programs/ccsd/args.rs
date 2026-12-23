use super::*;

pub(crate) const USAGE: &str = "usage: ccsd --socket PATH --allow-uid UID [--allow-uid UID ...] \
[--frame-deadline-ms MS] [--profile development|hardened] [--store DIR (--store-id HEX32 | --create-store) \
--seal-service SOCKET [--seal-service-uid UID] [--seal-service-key HEX64] \
[--admin UID ...] [--responder UID ...] [--pg-broker UID=PROVIDER ...] \
[--pg-workload FILE ...] [--pg-broker-bin PATH [--pg-broker-arg ARG ...]] [--proxy-workload FILE ...] [--rotation-provider PROVIDER ...] \
[--proxy-bin PATH [--proxy-arg ARG ...]] [--fastenv FILE ...] [--monitor FILE ...] \
[--monitor-bin PATH [--monitor-arg ARG ...]] [--monitor-restart-ms MS] \
[--audit-shipper FILE [--audit-shipper-bin PATH [--audit-shipper-arg ARG ...]] [--receipt-issuer-key HEX32:HEX64 ...]] \
[--checkpoint-socket SOCKET --checkpoint-key HEX64 [--checkpoint-publisher-seed-file F] [--checkpoint-hardened]] \
[--mcp-peer UID ...]] [--typed-sign FILE] [--remote-identity FILE]
   or: ccsd --socket PATH --allow-uid UID ... --store DIR --store-id HEX32 --migrate-from-software-kek KEKDIR \
[--seal-service-uid UID] [--seal-service-key HEX64] [--admin UID ...] [--responder UID ...]";

/// Longest provider identity accepted on the command line.
pub(crate) const MAX_PROVIDER_LEN: usize = 128;

/// How the store is reached: an existing one by its ID, or a new one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StoreMode {
    Open([u8; 16]),
    Create,
}

/// The runtime half of the configuration, present only with `--store`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StoreArgs {
    pub(crate) dir: PathBuf,
    pub(crate) mode: StoreMode,
    /// The software KEK directory: `KEKDIR` of `--migrate-from-software-kek`,
    /// the one way out of a software-sealed store. `None` means the default
    /// `DIR/kek`, which only a `test-software-seal` build opens.
    pub(crate) kek_dir: Option<PathBuf>,
    /// The seal the start named: `--seal-service`, or
    /// `--migrate-from-software-kek` (ADR 0005, ADR 0022).
    pub(crate) seal: SealChoice,
    /// The operator seal service's socket (ADR 0022).
    pub(crate) seal_service: Option<PathBuf>,
    /// Who core accepts behind the seal socket (ADR 0038).
    pub(crate) seal_peer: crate::operator_seal::SealPeer,
    pub(crate) admins: BTreeSet<u32>,
    pub(crate) responders: BTreeSet<u32>,
    /// UIDs of the optional MCP interface (ADR 0016).
    pub(crate) mcp_peers: BTreeSet<u32>,
    /// Broker UID to the one Postgres provider identity it serves.
    pub(crate) pg_brokers: BTreeMap<u32, String>,
    /// Static-key HTTP adapters, one per HTTP broker UID.
    pub(crate) http_adapters: Vec<HttpAdapter>,
    /// Provider identities whose rotation job is allowed (ADR 0007).
    pub(crate) rotation_providers: BTreeSet<String>,
    pub(crate) rotation_adapters: BTreeMap<String, String>,
    /// Scheduled rotations and their tick period.
    pub(crate) rotation_schedules: Vec<RotationSchedule>,
    pub(crate) rotation_tick: Duration,
    #[cfg(feature = "test-defeat-schedule-window")]
    pub(crate) defeat_schedule_window: bool,
    /// Test-only: skip the administrator and `Rotate` check of `RotationStart`.
    #[cfg(feature = "test-defeat-rotation-policy")]
    pub(crate) defeat_rotation_policy: bool,
    #[cfg(feature = "test-defeat-rotation-vault-flip")]
    pub(crate) defeat_rotation_vault_flip: bool,
    #[cfg(feature = "test-defeat-rotation-log")]
    pub(crate) defeat_rotation_log: bool,
    /// Writer fencing of a recovered store (ADR 0027).
    pub(crate) fencing: Option<crate::runtime::FencingSetup>,
    /// The external checkpoint store socket, the verifier's public key and
    /// whether a restore takes freshness from the store only (ADR 0031).
    pub(crate) checkpoint: Option<(PathBuf, [u8; 32], bool, Option<PathBuf>)>,
    #[cfg(feature = "test-defeat-fence-gate")]
    pub(crate) defeat_fence_gate: bool,
    #[cfg(feature = "test-defeat-seal-erase-quorum")]
    pub(crate) defeat_seal_erase_quorum: bool,
    #[cfg(feature = "test-defeat-seal-fallback")]
    pub(crate) defeat_seal_fallback: bool,
    /// Workloads whose broker this daemon starts and supervises.
    pub(crate) workloads: Vec<WorkloadBroker>,
    /// The broker program and its leading arguments, when not the default.
    pub(crate) broker_bin: Option<ChildCommand>,
    /// Workloads whose proxy this daemon starts and supervises.
    pub(crate) proxy_workloads: Vec<ProxyWorkload>,
    /// The proxy program and its leading arguments, when not the default.
    pub(crate) proxy_bin: Option<ChildCommand>,
    /// The fastenv enrollment files: one, or one per workload account
    /// (`fastenv_watch`, "accounts: separate").
    pub(crate) fastenv: Vec<PathBuf>,
    /// Mandatory sources this daemon runs a monitor for.
    pub(crate) monitors: Vec<MonitorSpec>,
    /// The monitor program and its leading arguments, when not the default.
    pub(crate) monitor_bin: Option<ChildCommand>,
    /// First wait before a monitor that exited is started again.
    pub(crate) monitor_restart: Duration,
    /// The audit shipper, the pinned receipt issuer keys (ADR 0024).
    pub(crate) audit: AuditShipArgs,
}

/// One `--pg-workload` file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkloadFile {
    pub(crate) workload: String,
    pub(crate) workload_uid: u32,
    pub(crate) broker_uid: u32,
    #[serde(default)]
    pub(crate) broker_gid: Option<u32>,
    pub(crate) socket_dir: PathBuf,
    pub(crate) socket_number: u16,
    pub(crate) upstream: String,
    pub(crate) path: String,
    pub(crate) database: String,
    pub(crate) role: String,
    #[serde(default)]
    pub(crate) scopes: Vec<String>,
    #[serde(default)]
    pub(crate) upstream_tls_ca: Option<PathBuf>,
    #[serde(default)]
    pub(crate) upstream_tls_name: Option<String>,
    #[serde(default)]
    pub(crate) channel_binding: Option<String>,
    #[serde(default)]
    pub(crate) fastenv_service: Option<String>,
}

/// Reads and checks one `--pg-workload` file.
pub(crate) fn workload_from(file: &str) -> Result<WorkloadBroker, String> {
    let bad = |e: String| format!("--pg-workload {file:?}: {e}");
    let text = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
    let w: WorkloadFile = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if !valid_workload_name(&w.workload) {
        return Err(bad(format!(
            "invalid workload name {:?} (1 to 128 of A-Z a-z 0-9 - _ .)",
            w.workload
        )));
    }
    if w.workload_uid == 0 {
        return Err(bad("workload_uid is never root (0)".into()));
    }
    if w.broker_uid == 0 {
        return Err(bad("broker_uid is never root (0)".into()));
    }
    if w.broker_gid == Some(0) {
        return Err(bad("broker_gid is never root (0)".into()));
    }
    if w.upstream.parse::<std::net::SocketAddr>().is_err() {
        return Err(bad(format!(
            "upstream must be IP:PORT, got {:?}",
            w.upstream
        )));
    }
    if !w.socket_dir.is_absolute() {
        return Err(bad("socket_dir must be an absolute path".into()));
    }
    if w.upstream_tls_ca.is_some() != w.upstream_tls_name.is_some() {
        return Err(bad(
            "upstream_tls_ca and upstream_tls_name go together".into()
        ));
    }
    if let Some(b) = &w.channel_binding {
        if b != "prefer" && b != "require" {
            return Err(bad(format!(
                "channel_binding must be prefer or require, got {b:?}"
            )));
        }
    }
    if let Some(l) = &w.fastenv_service {
        if !valid_workload_name(l) {
            return Err(bad(format!(
                "invalid fastenv_service {l:?} (1 to 128 of A-Z a-z 0-9 - _ .)"
            )));
        }
    }
    let n = w.scopes.len();
    let scopes: BTreeSet<String> = w.scopes.into_iter().collect();
    if scopes.len() != n {
        return Err(bad("scopes repeats a member".into()));
    }
    Ok(WorkloadBroker {
        workload: w.workload,
        workload_uid: w.workload_uid,
        broker_uid: w.broker_uid,
        broker_gid: w.broker_gid,
        socket_dir: w.socket_dir,
        socket_number: w.socket_number,
        upstream: w.upstream,
        path: w.path,
        database: w.database,
        role: w.role,
        scopes,
        upstream_tls_ca: w.upstream_tls_ca,
        upstream_tls_name: w.upstream_tls_name,
        channel_binding: w.channel_binding,
        fastenv_service: w.fastenv_service,
    })
}

pub(crate) struct Args {
    pub(crate) daemon: Config,
    pub(crate) store: Option<StoreArgs>,
    pub(crate) profile: Profile,
    /// The `--typed-sign` file (ADR 0018). Typed signing is off without it.
    pub(crate) typed_sign: Option<String>,
    /// `--remote-identity`: the ADR 0003 gate config. Remote identity is
    /// disabled without a complete one, and the start says so.
    pub(crate) remote_identity: Option<String>,
    /// `--service-uid`: the service user the hardened install check expects.
    pub(crate) service_uid: Option<u32>,
}

/// The flags this run uses that need Linux isolation.
pub(crate) fn linux_only_flags(args: &Args) -> Vec<&'static str> {
    let mut v = Vec::new();
    if let Some(s) = &args.store {
        for (present, flag) in [
            (!s.workloads.is_empty(), "--pg-workload"),
            (!s.proxy_workloads.is_empty(), "--proxy-workload"),
            (!s.monitors.is_empty(), "--monitor"),
            (!s.fastenv.is_empty(), "--fastenv"),
        ] {
            if present {
                v.push(flag);
            }
        }
    }
    v
}

/// Refuses what this host cannot serve, before anything is touched.
pub(crate) fn check_host(host: Host, args: &Args) -> Result<(), String> {
    platform::check_profile(host, args.profile)?;
    platform::check_linux_only(host, &linux_only_flags(args))?;
    if args.profile == Profile::Hardened {
        hardened_install_check(args)?;
    }
    Ok(())
}

/// The default program of each child role but the shipper, looked up next to
/// this executable.
pub(crate) const PG_BROKER_PROGRAM: &str = "ccsd-pg-broker";
pub(crate) const PROXY_PROGRAM: &str = "ccsd-proxy";
pub(crate) const MONITOR_PROGRAM: &str = "ccsd-monitor";

/// The program of every child role this start configures, each once: the path of
/// the role's `-bin` flag, or its sibling name next to this executable. A role
/// that is not configured adds none. Nothing here checks that a path exists:
/// the install check fails on one it cannot inspect.
pub(crate) fn child_programs(s: &StoreArgs) -> Vec<PathBuf> {
    let role = |configured: bool, bin: &Option<ChildCommand>, name: &str| {
        if !configured {
            return None;
        }
        match bin {
            Some(c) => Some(c.program.clone()),
            None => sibling_path(name),
        }
    };
    let mut programs: Vec<PathBuf> = Vec::new();
    for p in [
        role(!s.workloads.is_empty(), &s.broker_bin, PG_BROKER_PROGRAM),
        role(!s.proxy_workloads.is_empty(), &s.proxy_bin, PROXY_PROGRAM),
        role(!s.monitors.is_empty(), &s.monitor_bin, MONITOR_PROGRAM),
        s.audit.program(),
    ]
    .into_iter()
    .flatten()
    {
        if !programs.contains(&p) {
            programs.push(p);
        }
    }
    programs
}

/// Hardened startup: every isolation control must hold, or this names the ones
/// that do not. The caller exits, so the daemon never runs as development.
pub(crate) fn hardened_install_check(args: &Args) -> Result<(), String> {
    let store = args
        .store
        .as_ref()
        .ok_or("hardened startup aborted: --profile hardened needs --store")?;
    let service_uid = args.service_uid.ok_or(
        "hardened startup aborted: core-service-uids: --profile hardened needs --service-uid",
    )?;
    crate::install::make_non_dumpable();
    let facts = crate::install::RealFacts;
    let spec = crate::install::Spec {
        core_uid: crate::install::HostFacts::euid(&facts),
        service_uid,
        store_dir: store.dir.clone(),
        socket: std::path::absolute(&args.daemon.socket_path)
            .unwrap_or_else(|_| args.daemon.socket_path.clone()),
        programs: child_programs(store),
    };
    crate::install::enforce(&spec, &facts)
}

/// The refusal of a hardened start with no operator seal service. The software
/// KEK is retired (ADR 0005, ADR 0022).
pub(crate) const HARDENED_NEEDS_SEAL: &str = "hardened startup aborted: seal-service: \
--profile hardened needs --seal-service SOCKET with --service-uid and --seal-service-key \
(the software KEK is retired)";

/// The refusal of a hardened start with no external checkpoint store, or one
/// not in its hardened profile (ADR 0031, architecture.md "pinned checkpoints").
pub(crate) const HARDENED_NEEDS_CHECKPOINT: &str = "hardened startup aborted: \
checkpoint-store: --profile hardened needs --checkpoint-socket SOCKET with --checkpoint-key, \
--checkpoint-publisher-seed-file and --checkpoint-hardened";

/// Test-only defeat switch: `CCSD_TEST_DEFEAT_HARDENED_CUSTODY` drops the
/// hardened seal service and checkpoint requirements, for the defeat run of
/// `tests/hardened_custody_process.rs`. Without the feature it is always false.
pub(crate) fn defeat_hardened_custody() -> bool {
    #[cfg(feature = "test-defeat-hardened-custody")]
    if std::env::var_os("CCSD_TEST_DEFEAT_HARDENED_CUSTODY").is_some() {
        return true;
    }
    false
}

/// The hardened checkpoint profile: an external checkpoint store, in its
/// hardened mode, is required. `checkpoint` is the parsed `--checkpoint-*`
/// flags, with whether `--checkpoint-hardened` was given.
pub(crate) fn hardened_checkpoint_check(
    profile: Profile,
    checkpoint_hardened: Option<bool>,
) -> Result<(), String> {
    if profile != Profile::Hardened || defeat_hardened_custody() {
        return Ok(());
    }
    match checkpoint_hardened {
        Some(true) => Ok(()),
        _ => Err(HARDENED_NEEDS_CHECKPOINT.into()),
    }
}

/// Who core accepts behind `--seal-service` (ADR 0038). The hardened profile
/// requires the service, takes the UID from `--service-uid` and requires the
/// pinned service key.
/// Elsewhere the UID is `--seal-service-uid` or this process's own, and the
/// key is optional.
pub(crate) fn seal_peer_of(
    profile: Profile,
    service_uid: Option<u32>,
    has_service: bool,
    uid: Option<u32>,
    key: Option<[u8; 32]>,
) -> Result<crate::operator_seal::SealPeer, String> {
    use crate::operator_seal::SealPeer;
    if profile == Profile::Hardened && !has_service && !defeat_hardened_custody() {
        service_uid.ok_or("hardened startup aborted: --profile hardened needs --service-uid")?;
        return Err(HARDENED_NEEDS_SEAL.into());
    }
    if !has_service {
        if uid.is_some() || key.is_some() {
            return Err("--seal-service-uid and --seal-service-key need --seal-service".into());
        }
        return Ok(SealPeer::own());
    }
    if profile == Profile::Hardened {
        let svc = service_uid
            .ok_or("hardened startup aborted: --profile hardened needs --service-uid")?;
        if uid.is_some_and(|u| u != svc) {
            return Err("--seal-service-uid differs from --service-uid".into());
        }
        let key = key.ok_or(
            "hardened startup aborted: seal-service-authenticated: --seal-service needs \
             --seal-service-key (the service's pinned public key)",
        )?;
        return Ok(SealPeer {
            uid: svc,
            key: Some(key),
        });
    }
    Ok(SealPeer {
        uid: uid.unwrap_or_else(|| SealPeer::own().uid),
        key,
    })
}

/// The seal a start with `--store` uses. There is no implicit default and no
/// software seal on a supported path: the start names the operator seal
/// service (ADR 0022). A store still sealed by a software KEK has one way out,
/// `--migrate-from-software-kek`, which serves only `seal migrate` and
/// `seal erase-retired` (feature `ccsd-software-seal-retired`, ADR 0005).
/// `--test-software-seal` exists only in a `test-software-seal` build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SealChoice {
    /// `--seal-service SOCKET`: the KEK lives in `ccsd-seal-service`.
    Service,
    /// `--migrate-from-software-kek KEKDIR`: the software KEK in KEKDIR opens
    /// the store for its move to a seal service and the KEK's erase, and
    /// nothing else.
    MigrateFromSoftwareKek,
    /// `--test-software-seal`: the software KEK in `DIR/kek`. Test builds only.
    #[cfg(feature = "test-software-seal")]
    TestSoftware,
}

impl SealChoice {
    /// The start line that names the seal in use, from the backend's
    /// capability profile label.
    pub(crate) fn start_line(self) -> String {
        match self {
            SealChoice::Service => format!("seal: {}", crate::operator_seal::PROFILE),
            SealChoice::MigrateFromSoftwareKek => format!(
                "seal: {} (--migrate-from-software-kek: serves only seal migrate and \
                 seal erase-retired)",
                crate::seal::SOFTWARE_PROFILE
            ),
            #[cfg(feature = "test-software-seal")]
            SealChoice::TestSoftware => format!(
                "seal: {} (--test-software-seal)",
                crate::seal::SOFTWARE_PROFILE
            ),
        }
    }
}

/// The refusal of a store start that names no seal service.
pub(crate) const NO_SEAL_CHOICE: &str = "seal: a start with --store needs --seal-service SOCKET \
(the operator seal service, ADR 0022): the software seal is retired (ADR 0005). A store still \
sealed by a software KEK moves with --migrate-from-software-kek KEKDIR";

/// Test-only defeat switch: `CCSD_TEST_DEFEAT_SEAL_CHOICE` restores the old
/// implicit software default, for the defeat run of
/// `tests/software_seal_retired_process.rs`. Without the feature it is always
/// false.
pub(crate) fn defeat_seal_choice() -> bool {
    #[cfg(feature = "test-defeat-seal-choice")]
    if std::env::var_os("CCSD_TEST_DEFEAT_SEAL_CHOICE").is_some() {
        return true;
    }
    false
}

/// Chooses the seal of a store start from its flags, or names the refusal.
/// The three seal flags are exclusive. `--migrate-from-software-kek` opens an
/// existing store only, never under `--profile hardened`. A hardened start
/// with no service is left to `seal_peer_of`, which names `--seal-service`.
pub(crate) fn seal_choice(
    profile: Profile,
    test_software_seal: bool,
    has_service: bool,
    migrate: bool,
    create: bool,
) -> Result<SealChoice, String> {
    if usize::from(test_software_seal) + usize::from(has_service) + usize::from(migrate) > 1 {
        return Err(
            "--seal-service, --migrate-from-software-kek and --test-software-seal are \
                    exclusive: a store has one seal"
                .into(),
        );
    }
    if migrate {
        if profile == Profile::Hardened {
            return Err(
                "hardened startup aborted: migrate-from-software-kek: a hardened \
                        store was never software-sealed (the KEK lives in --seal-service)"
                    .into(),
            );
        }
        if create {
            return Err(
                "--migrate-from-software-kek opens an existing store: it needs \
                        --store-id, never --create-store"
                    .into(),
            );
        }
        return Ok(SealChoice::MigrateFromSoftwareKek);
    }
    if has_service {
        return Ok(SealChoice::Service);
    }
    #[cfg(feature = "test-software-seal")]
    if test_software_seal
        || defeat_seal_choice()
        || (profile == Profile::Hardened && defeat_hardened_custody())
    {
        return Ok(SealChoice::TestSoftware);
    }
    let _ = (test_software_seal, defeat_seal_choice());
    Err(NO_SEAL_CHOICE.into())
}

/// The flags `--migrate-from-software-kek` refuses: it starts no broker,
/// proxy, monitor, shipper, watcher or schedule, because the store serves
/// nothing but its move.
pub(crate) fn migrate_only_flags(present: &[(&'static str, bool)]) -> Result<(), String> {
    match present.iter().find(|(_, on)| *on) {
        Some((flag, _)) => Err(format!(
            "--migrate-from-software-kek serves only seal migrate and seal erase-retired: \
             {flag} is refused with it"
        )),
        None => Ok(()),
    }
}

pub(crate) fn uid(flag: &str, v: &str) -> Result<u32, String> {
    v.parse().map_err(|_| format!("{flag}: invalid UID {v:?}"))
}

pub(crate) fn hex16(flag: &str, v: &str) -> Result<[u8; 16], String> {
    let bad = || format!("{flag} must be 32 hex digits");
    if v.len() != 32 || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

pub(crate) fn hex32(flag: &str, v: &str) -> Result<[u8; 32], String> {
    let bad = || format!("{flag} must be 64 hex digits");
    if v.len() != 64 || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(crate) fn valid_provider(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= MAX_PROVIDER_LEN
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The command of a role's `-bin` flag and its leading arguments. `None` means
/// the default program, which takes no leading argument.
fn child_command(
    bin_flag: &str,
    bin: Option<PathBuf>,
    arg_flag: &str,
    leading: Vec<OsString>,
) -> Result<Option<ChildCommand>, String> {
    match bin {
        Some(program) => Ok(Some(ChildCommand { program, leading })),
        None if leading.is_empty() => Ok(None),
        None => Err(leading_needs_bin(arg_flag, bin_flag)),
    }
}

pub(crate) fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut socket_path = None;
    let mut allowed_uids = BTreeSet::new();
    let mut frame_deadline = DEFAULT_FRAME_DEADLINE;
    let mut store_dir: Option<PathBuf> = None;
    let mut store_id = None;
    let mut create_store = false;
    let mut kek_dir: Option<PathBuf> = None;
    #[cfg(feature = "test-software-seal")]
    let mut test_software_seal = false;
    #[cfg(not(feature = "test-software-seal"))]
    let test_software_seal = false;
    let mut seal_service = None;
    let mut seal_service_uid: Option<u32> = None;
    let mut seal_service_key: Option<[u8; 32]> = None;
    let mut admins = BTreeSet::new();
    let mut responders = BTreeSet::new();
    let mut mcp_peers = BTreeSet::new();
    let mut pg_brokers = BTreeMap::new();
    let mut http_adapters: Vec<HttpAdapter> = Vec::new();
    let mut rotation_providers: BTreeSet<String> = BTreeSet::new();
    let mut rotation_adapters: BTreeMap<String, String> = BTreeMap::new();
    let mut schedule_files: Vec<String> = Vec::new();
    let mut rotation_tick = DEFAULT_TICK_PERIOD;
    #[cfg(feature = "test-defeat-schedule-window")]
    let mut defeat_schedule_window = false;
    #[cfg(feature = "test-defeat-rotation-policy")]
    let mut defeat_rotation_policy = false;
    #[cfg(feature = "test-defeat-rotation-vault-flip")]
    let mut defeat_rotation_vault_flip = false;
    #[cfg(feature = "test-defeat-rotation-log")]
    let mut defeat_rotation_log = false;
    let mut fencing_file: Option<PathBuf> = None;
    let mut checkpoint_socket: Option<PathBuf> = None;
    let mut checkpoint_key: Option<[u8; 32]> = None;
    let mut checkpoint_hardened = false;
    let mut checkpoint_publisher: Option<PathBuf> = None;
    #[cfg(feature = "test-defeat-fence-gate")]
    let mut defeat_fence_gate = false;
    #[cfg(feature = "test-defeat-seal-erase-quorum")]
    let mut defeat_seal_erase_quorum = false;
    #[cfg(feature = "test-defeat-seal-fallback")]
    let mut defeat_seal_fallback = false;
    let mut workloads: Vec<WorkloadBroker> = Vec::new();
    let mut broker_bin = None;
    let mut broker_leading = Vec::new();
    let mut proxy_workloads: Vec<ProxyWorkload> = Vec::new();
    let mut proxy_bin = None;
    let mut proxy_leading = Vec::new();
    let mut fastenv: Vec<PathBuf> = Vec::new();
    let mut monitors: Vec<MonitorSpec> = Vec::new();
    let mut monitor_bin = None;
    let mut monitor_leading = Vec::new();
    let mut monitor_restart = RESTART_BACKOFF_MIN;
    let mut typed_sign = None;
    let mut remote_identity = None;
    let mut audit = AuditShipArgs::default();
    let mut profile = Profile::default();
    let mut service_uid = None;
    // Flags that only mean something with a store, to name them if it is missing.
    let mut store_flags: Vec<&'static str> = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--socket" => socket_path = Some(PathBuf::from(value()?)),
            "--profile" => profile = Profile::parse(&value()?)?,
            "--service-uid" => service_uid = Some(uid("--service-uid", &value()?)?),
            "--allow-uid" => {
                allowed_uids.insert(uid("--allow-uid", &value()?)?);
            }
            // Test-only, for `tests/session_keep_process.rs`: smaller journal
            // bounds for this process, and the defeat run of the renewal fold.
            #[cfg(feature = "test-journal-bounds")]
            "--test-journal-bounds" => {
                let v = value()?;
                let bad = || format!("--test-journal-bounds must be BYTES:RECORDS, got {v:?}");
                let (b, r) = v.split_once(':').ok_or_else(bad)?;
                let (b, r): (u64, u64) =
                    (b.parse().map_err(|_| bad())?, r.parse().map_err(|_| bad())?);
                if b == 0 || r == 0 {
                    return Err(bad());
                }
                crate::journal::set_test_bounds(b, r);
            }
            #[cfg(feature = "test-journal-bounds")]
            "--test-no-renewal-fold" => crate::runtime::set_test_no_renewal_fold(),
            "--frame-deadline-ms" => {
                let v = value()?;
                let ms: u64 = v.parse().map_err(|_| format!("invalid deadline {v:?}"))?;
                if ms == 0 {
                    return Err("--frame-deadline-ms must be positive".into());
                }
                frame_deadline = Duration::from_millis(ms);
            }
            "--store" => {
                if store_dir.is_some() {
                    return Err("--store is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--store needs a directory".into());
                }
                store_dir = Some(PathBuf::from(v));
            }
            "--store-id" => {
                if store_id.is_some() {
                    return Err("--store-id is given twice".into());
                }
                store_id = Some(hex16("--store-id", &value()?)?);
                store_flags.push("--store-id");
            }
            "--create-store" => {
                create_store = true;
                store_flags.push("--create-store");
            }
            "--migrate-from-software-kek" => {
                if kek_dir.is_some() {
                    return Err("--migrate-from-software-kek is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--migrate-from-software-kek needs a directory".into());
                }
                kek_dir = Some(PathBuf::from(v));
                store_flags.push("--migrate-from-software-kek");
            }
            #[cfg(feature = "test-software-seal")]
            "--test-software-seal" => {
                test_software_seal = true;
                store_flags.push("--test-software-seal");
            }
            "--seal-service" => {
                if seal_service.is_some() {
                    return Err("--seal-service is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--seal-service needs a socket path".into());
                }
                seal_service = Some(PathBuf::from(v));
                store_flags.push("--seal-service");
            }
            "--seal-service-uid" => {
                seal_service_uid = Some(uid("--seal-service-uid", &value()?)?);
                store_flags.push("--seal-service-uid");
            }
            "--seal-service-key" => {
                seal_service_key = Some(hex32("--seal-service-key", &value()?)?);
                store_flags.push("--seal-service-key");
            }
            "--admin" => {
                admins.insert(uid("--admin", &value()?)?);
                store_flags.push("--admin");
            }
            "--responder" => {
                responders.insert(uid("--responder", &value()?)?);
                store_flags.push("--responder");
            }
            "--typed-sign" => {
                typed_sign = Some(value()?);
            }
            "--remote-identity" => {
                remote_identity = Some(value()?);
            }
            "--mcp-peer" => {
                mcp_peers.insert(uid("--mcp-peer", &value()?)?);
                store_flags.push("--mcp-peer");
            }
            "--pg-broker" => {
                let v = value()?;
                let (u, provider) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--pg-broker must be UID=PROVIDER, got {v:?}"))?;
                let u = uid("--pg-broker", u)?;
                if u == 0 {
                    return Err("--pg-broker: a broker UID is never root (0)".into());
                }
                if !valid_provider(provider) {
                    return Err(format!(
                        "--pg-broker: invalid provider identity {provider:?} \
                         (1 to {MAX_PROVIDER_LEN} of A-Z a-z 0-9 - _ .)"
                    ));
                }
                if provider == STATIC_RELEASE_PROVIDER {
                    return Err(format!(
                        "--pg-broker: {STATIC_RELEASE_PROVIDER:?} is reserved for released \
                         static secrets"
                    ));
                }
                if pg_brokers.insert(u, provider.to_string()).is_some() {
                    return Err(format!(
                        "--pg-broker: UID {u} is given twice; a broker UID serves one provider"
                    ));
                }
                store_flags.push("--pg-broker");
            }
            "--http-adapter" => {
                let a = http_adapter_from_file(&value()?, STATIC_RELEASE_PROVIDER)?;
                if http_adapters.iter().any(|o| o.broker_uid == a.broker_uid) {
                    return Err(format!(
                        "--http-adapter: broker_uid {} is given twice; a broker UID serves \
                         one provider",
                        a.broker_uid
                    ));
                }
                if let Some(o) = http_adapters
                    .iter()
                    .find(|o| o.provider == a.provider && o.spec != a.spec)
                {
                    return Err(format!(
                        "--http-adapter: provider {:?} of broker_uid {} declares a different \
                         adapter than broker_uid {}; a provider has one adapter",
                        a.provider, a.broker_uid, o.broker_uid
                    ));
                }
                http_adapters.push(a);
                store_flags.push("--http-adapter");
            }
            "--rotation-provider" => {
                let v = value()?;
                if !valid_provider(&v) {
                    return Err(format!(
                        "--rotation-provider: invalid provider identity {v:?} \
                         (1 to {MAX_PROVIDER_LEN} of A-Z a-z 0-9 - _ .)"
                    ));
                }
                if !rotation_providers.insert(v.clone()) {
                    return Err(format!("--rotation-provider {v:?} is given twice"));
                }
                store_flags.push("--rotation-provider");
            }
            "--rotation-adapter" => {
                rotation_adapter_arg(&value()?, &mut rotation_adapters)?;
                store_flags.push("--rotation-adapter");
            }
            "--rotation-schedule" => {
                schedule_files.push(value()?);
                store_flags.push("--rotation-schedule");
            }
            "--rotation-tick-ms" => {
                rotation_tick = rotation_tick_arg(&value()?)?;
                store_flags.push("--rotation-tick-ms");
            }
            #[cfg(feature = "test-defeat-schedule-window")]
            "--test-defeat-schedule-window" => {
                defeat_schedule_window = true;
                store_flags.push("--test-defeat-schedule-window");
            }
            #[cfg(feature = "test-defeat-rotation-policy")]
            "--test-defeat-rotation-policy" => {
                defeat_rotation_policy = true;
                store_flags.push("--test-defeat-rotation-policy");
            }
            #[cfg(feature = "test-defeat-rotation-vault-flip")]
            "--test-defeat-rotation-vault-flip" => {
                defeat_rotation_vault_flip = true;
                store_flags.push("--test-defeat-rotation-vault-flip");
            }
            #[cfg(feature = "test-defeat-rotation-log")]
            "--test-defeat-rotation-log" => {
                defeat_rotation_log = true;
                store_flags.push("--test-defeat-rotation-log");
            }
            "--checkpoint-socket" => {
                checkpoint_socket = Some(PathBuf::from(value()?));
                store_flags.push("--checkpoint-socket");
            }
            "--checkpoint-key" => {
                checkpoint_key = Some(hex32("--checkpoint-key", &value()?)?);
                store_flags.push("--checkpoint-key");
            }
            "--checkpoint-publisher-seed-file" => {
                checkpoint_publisher = Some(PathBuf::from(value()?));
                store_flags.push("--checkpoint-publisher-seed-file");
            }
            "--checkpoint-hardened" => {
                checkpoint_hardened = true;
                store_flags.push("--checkpoint-hardened");
            }
            "--fencing-config" => {
                fencing_file = Some(PathBuf::from(value()?));
                store_flags.push("--fencing-config");
            }
            #[cfg(feature = "test-defeat-fence-gate")]
            "--test-defeat-fence-gate" => {
                defeat_fence_gate = true;
                store_flags.push("--test-defeat-fence-gate");
            }
            #[cfg(feature = "test-defeat-seal-erase-quorum")]
            "--test-defeat-seal-erase-quorum" => {
                defeat_seal_erase_quorum = true;
                store_flags.push("--test-defeat-seal-erase-quorum");
            }
            #[cfg(feature = "test-defeat-seal-fallback")]
            "--test-defeat-seal-fallback" => {
                defeat_seal_fallback = true;
                store_flags.push("--test-defeat-seal-fallback");
            }
            "--pg-workload" => {
                let w = workload_from(&value()?)?;
                if workloads.iter().any(|o| o.workload == w.workload) {
                    return Err(format!(
                        "--pg-workload: workload {:?} is given twice",
                        w.workload
                    ));
                }
                if workloads
                    .iter()
                    .any(|o| o.socket_dir == w.socket_dir && o.socket_number == w.socket_number)
                {
                    return Err(format!(
                        "--pg-workload: workload {:?} reuses another workload's endpoint",
                        w.workload
                    ));
                }
                workloads.push(w);
                store_flags.push("--pg-workload");
            }
            "--pg-broker-bin" => {
                if broker_bin.is_some() {
                    return Err("--pg-broker-bin is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--pg-broker-bin needs a path".into());
                }
                broker_bin = Some(PathBuf::from(v));
                store_flags.push("--pg-broker-bin");
            }
            "--pg-broker-arg" => {
                broker_leading.push(leading_arg("--pg-broker-arg", value()?)?);
                store_flags.push("--pg-broker-arg");
            }
            "--proxy-workload" => {
                let w = proxy_workload_from_file(&value()?)?;
                if proxy_workloads.iter().any(|o| o.workload == w.workload) {
                    return Err(format!(
                        "--proxy-workload: workload {:?} is given twice",
                        w.workload
                    ));
                }
                if proxy_workloads.iter().any(|o| o.listen == w.listen) {
                    return Err(format!(
                        "--proxy-workload: workload {:?} reuses another workload's listen address",
                        w.workload
                    ));
                }
                proxy_workloads.push(w);
                store_flags.push("--proxy-workload");
            }
            "--proxy-bin" => {
                if proxy_bin.is_some() {
                    return Err("--proxy-bin is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--proxy-bin needs a path".into());
                }
                proxy_bin = Some(PathBuf::from(v));
                store_flags.push("--proxy-bin");
            }
            "--proxy-arg" => {
                proxy_leading.push(leading_arg("--proxy-arg", value()?)?);
                store_flags.push("--proxy-arg");
            }
            "--fastenv" => {
                let v = value()?;
                if v.is_empty() {
                    return Err("--fastenv needs a file".into());
                }
                let f = PathBuf::from(v);
                if fastenv.contains(&f) {
                    return Err(format!(
                        "--fastenv {:?} is given twice",
                        f.display().to_string()
                    ));
                }
                fastenv.push(f);
                store_flags.push("--fastenv");
            }
            "--monitor" => {
                let m = spec_from_file(&value()?)?;
                if monitors.iter().any(|o| o.source == m.source) {
                    return Err(format!("--monitor: source {:?} is given twice", m.source));
                }
                monitors.push(m);
                store_flags.push("--monitor");
            }
            "--monitor-bin" => {
                if monitor_bin.is_some() {
                    return Err("--monitor-bin is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--monitor-bin needs a path".into());
                }
                monitor_bin = Some(PathBuf::from(v));
                store_flags.push("--monitor-bin");
            }
            "--monitor-arg" => {
                monitor_leading.push(leading_arg("--monitor-arg", value()?)?);
                store_flags.push("--monitor-arg");
            }
            "--monitor-restart-ms" => {
                monitor_restart = match value()?.parse::<u64>() {
                    Ok(ms) if ms > 0 => Duration::from_millis(ms),
                    _ => return Err("--monitor-restart-ms must be a positive number".into()),
                };
                store_flags.push("--monitor-restart-ms");
            }
            f if AuditShipArgs::is_flag(f) => store_flags.push(audit.take(f, &mut value)?),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let socket_path = socket_path.ok_or("--socket is required")?;
    if allowed_uids.is_empty() {
        return Err("at least one --allow-uid is required".into());
    }
    let store = match store_dir {
        None => {
            if let Some(flag) = store_flags.first() {
                return Err(format!("{flag} needs --store"));
            }
            None
        }
        Some(dir) => {
            let mode = match (store_id, create_store) {
                (Some(id), false) => StoreMode::Open(id),
                (None, true) => StoreMode::Create,
                (Some(_), true) => {
                    return Err("--store-id and --create-store are exclusive: \
                                a new store's ID comes from the CSPRNG"
                        .into())
                }
                (None, false) => {
                    return Err(
                        "--store needs --store-id to open a store, or --create-store".into(),
                    )
                }
            };
            let broker_bin = child_command(
                "--pg-broker-bin",
                broker_bin,
                "--pg-broker-arg",
                broker_leading,
            )?;
            let proxy_bin = child_command("--proxy-bin", proxy_bin, "--proxy-arg", proxy_leading)?;
            let monitor_bin = child_command(
                "--monitor-bin",
                monitor_bin,
                "--monitor-arg",
                monitor_leading,
            )?;
            for (flag, uids) in [
                ("--admin", &admins),
                ("--responder", &responders),
                ("--mcp-peer", &mcp_peers),
            ] {
                if let Some(u) = uids.iter().find(|u| !allowed_uids.contains(u)) {
                    return Err(format!("{flag} UID {u} is not an --allow-uid"));
                }
            }
            if let Some(u) = mcp_peers.iter().find(|u| {
                admins.contains(u) || responders.contains(u) || pg_brokers.contains_key(u)
            }) {
                return Err(format!(
                    "--mcp-peer UID {u} is also an --admin, a --responder or a broker"
                ));
            }
            if let Some(u) = pg_brokers.keys().find(|u| !allowed_uids.contains(u)) {
                return Err(format!("--pg-broker UID {u} is not an --allow-uid"));
            }
            for a in &http_adapters {
                if !allowed_uids.contains(&a.broker_uid) {
                    return Err(format!(
                        "--http-adapter broker_uid {} is not an --allow-uid",
                        a.broker_uid
                    ));
                }
                if pg_brokers.contains_key(&a.broker_uid) {
                    return Err(format!(
                        "--http-adapter broker_uid {} is also a --pg-broker UID; a broker UID \
                         serves one provider",
                        a.broker_uid
                    ));
                }
                if pg_brokers.values().any(|p| *p == a.provider) {
                    return Err(format!(
                        "--http-adapter provider {:?} is also a --pg-broker provider; a \
                         provider is either Postgres or HTTP",
                        a.provider
                    ));
                }
            }
            if let Some(p) = rotation_providers.iter().find(|p| {
                !pg_brokers.values().any(|b| b == *p)
                    && !http_adapters.iter().any(|a| &a.provider == *p)
            }) {
                return Err(format!(
                    "--rotation-provider {p:?} is not the provider of any --pg-broker or \
                     --http-adapter UID, so no broker could carry its rotation"
                ));
            }
            let rotation_schedules = rotation_schedules_from(
                &schedule_files,
                &admins,
                &rotation_providers,
                &rotation_adapters,
            )?;
            if let Some(w) = workloads
                .iter()
                .find(|w| !pg_brokers.contains_key(&w.broker_uid))
            {
                return Err(format!(
                    "--pg-workload {:?}: broker_uid {} is not a --pg-broker UID",
                    w.workload, w.broker_uid
                ));
            }
            for w in &proxy_workloads {
                let http = http_adapters.iter().find(|a| a.broker_uid == w.broker_uid);
                if http.is_none() && !pg_brokers.contains_key(&w.broker_uid) {
                    return Err(format!(
                        "--proxy-workload {:?}: broker_uid {} is not a --pg-broker UID or an \
                         --http-adapter UID",
                        w.workload, w.broker_uid
                    ));
                }
                if let Some(a) = http.filter(|a| a.spec.name != w.adapter) {
                    return Err(format!(
                        "--proxy-workload {:?}: adapter {:?} is not the --http-adapter name \
                         {:?} of broker_uid {}",
                        w.workload, w.adapter, a.spec.name, w.broker_uid
                    ));
                }
            }
            if proxy_workloads.is_empty() && proxy_bin.is_some() {
                return Err("--proxy-bin needs a --proxy-workload".into());
            }
            if let Some(m) = monitors.iter().find(|m| !allowed_uids.contains(&m.uid)) {
                return Err(format!(
                    "--monitor {:?}: uid {} is not an --allow-uid",
                    m.source, m.uid
                ));
            }
            if monitors.is_empty() && monitor_bin.is_some() {
                return Err("--monitor-bin needs a --monitor".into());
            }
            if profile == Profile::Hardened && !test_software_seal && seal_service.is_none() {
                // A hardened start with no seal is named by seal_peer_of.
                seal_peer_of(
                    profile,
                    service_uid,
                    false,
                    seal_service_uid,
                    seal_service_key,
                )?;
            }
            let seal = seal_choice(
                profile,
                test_software_seal,
                seal_service.is_some(),
                kek_dir.is_some(),
                mode == StoreMode::Create,
            )?;
            if seal == SealChoice::MigrateFromSoftwareKek {
                migrate_only_flags(&[
                    ("--pg-workload", !workloads.is_empty()),
                    ("--proxy-workload", !proxy_workloads.is_empty()),
                    ("--monitor", !monitors.is_empty()),
                    ("--fastenv", !fastenv.is_empty()),
                    ("--rotation-schedule", !schedule_files.is_empty()),
                    ("--audit-shipper", audit.program().is_some()),
                    ("--checkpoint-socket", checkpoint_socket.is_some()),
                    ("--fencing-config", fencing_file.is_some()),
                ])?;
            }
            // The migration's target service is named by `seal migrate`, and
            // these flags pin who core accepts behind it (ADR 0038).
            let seal_peer = seal_peer_of(
                profile,
                service_uid,
                seal_service.is_some() || seal == SealChoice::MigrateFromSoftwareKek,
                seal_service_uid,
                seal_service_key,
            )?;
            audit.check(&allowed_uids, profile)?;
            if fastenv.is_empty() {
                if let Some(w) = proxy_workloads.iter().find(|w| w.fastenv_service.is_some()) {
                    return Err(format!(
                        "--proxy-workload {:?}: fastenv_service needs --fastenv",
                        w.workload
                    ));
                }
                if let Some(w) = workloads.iter().find(|w| w.fastenv_service.is_some()) {
                    return Err(format!(
                        "--pg-workload {:?}: fastenv_service needs --fastenv",
                        w.workload
                    ));
                }
            }
            let checkpoint = match (checkpoint_socket, checkpoint_key) {
                (Some(_), Some(_)) if checkpoint_hardened && checkpoint_publisher.is_none() => {
                    return Err("--checkpoint-hardened needs \
                         --checkpoint-publisher-seed-file: the service must authenticate \
                         the publisher"
                        .into())
                }
                (Some(s), Some(k)) => Some((s, k, checkpoint_hardened, checkpoint_publisher)),
                (None, None) if !checkpoint_hardened && checkpoint_publisher.is_none() => None,
                _ => {
                    return Err("--checkpoint-socket and --checkpoint-key go together, and \
                         --checkpoint-hardened needs both"
                        .into())
                }
            };
            hardened_checkpoint_check(profile, checkpoint.as_ref().map(|c| c.2))?;
            Some(StoreArgs {
                dir,
                mode,
                kek_dir,
                seal,
                seal_service,
                seal_peer,
                admins,
                responders,
                mcp_peers,
                pg_brokers,
                http_adapters,
                rotation_providers,
                rotation_adapters,
                rotation_schedules,
                rotation_tick,
                #[cfg(feature = "test-defeat-schedule-window")]
                defeat_schedule_window,
                #[cfg(feature = "test-defeat-rotation-policy")]
                defeat_rotation_policy,
                #[cfg(feature = "test-defeat-rotation-vault-flip")]
                defeat_rotation_vault_flip,
                #[cfg(feature = "test-defeat-rotation-log")]
                defeat_rotation_log,
                fencing: match &fencing_file {
                    Some(p) => Some(crate::fencing_config::load(p, profile)?),
                    None => None,
                },
                checkpoint,
                #[cfg(feature = "test-defeat-fence-gate")]
                defeat_fence_gate,
                #[cfg(feature = "test-defeat-seal-erase-quorum")]
                defeat_seal_erase_quorum,
                #[cfg(feature = "test-defeat-seal-fallback")]
                defeat_seal_fallback,
                workloads,
                broker_bin,
                proxy_workloads,
                proxy_bin,
                fastenv,
                monitors,
                monitor_bin,
                monitor_restart,
                audit,
            })
        }
    };
    Ok(Args {
        daemon: Config {
            socket_path,
            allowed_uids,
            frame_deadline,
        },
        store,
        profile,
        typed_sign,
        remote_identity,
        service_uid,
    })
}
