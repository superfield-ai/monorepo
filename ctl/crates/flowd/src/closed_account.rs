//! The closed-account profile (`flowd-protected-install-on-hosted-platform`): a protected install with no second
//! user id.
//!
//! Plan: forge plan decision 2 (Platform accepts only a protected receipt). The owner refused a second user id on
//! 25 November 2026.
//! Intent: the receipt key stays out of reach of the code it judges, on a host whose one product account is closed.
//! Approach: flowd runs as that account. Nobody logs in as it, and only root's units start processes as it. Root owns
//! the program, the config and the key. systemd opens the key and hands flowd the descriptor. flowd holds the Docker
//! group, so no git runs in its unit: a helper with no such group runs it ([`crate::git_apart`]). flowd checks the host
//! by name ([`qualify`]) and refuses to start when one check fails. [`ProtectionGuard`] repeats the checks that
//! can change while it runs. What this protects against, and what it does not, is `docs/technical/daemon.md` §9.5.
//! Status: implemented, compile only, untested. Off until `config.yaml` holds a `closed_account` block. A receipt says
//! `protected-closed-account` ([`RECEIPT_PROFILE`]) when the guard's verdict held to the signature, and `developer` when
//! it did not. No verifier takes the first for `protected`. Platform and ctl's hosted plan each take it from one key that
//! an operator names, and from none by default. The verdict is an event of the attempt too.
//!
//! The older `protected` profile and its checks (`crate::profile`) are not touched by any of this.

use crate::config::FlowdConfig;
use crate::execution::{confined_run, AttemptStepRuntime, StepRun};
use crate::git_apart::GIT_UNIT;
use crate::profile::{HostView, PathStat, ProfileCheck, RealHost};
use crate::profile_limits::RuntimeCapabilities;
use crate::receipt::ReceiptKey;
use forge_core::SandboxConfig;
use forge_flowd_protocol::{InstallProfile, OperationId, RegisteredProject};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The name every line and event uses.
pub const PROFILE_NAME: &str = "protected-closed-account";

/// What a receipt of this profile says when [`ProtectionGuard::verdict`] held. It is not `protected`: whoever runs as
/// the account is outside this boundary, and a verifier has to say that it accepts that.
pub const RECEIPT_PROFILE: InstallProfile = InstallProfile::ProtectedClosedAccount;

/// The name the unit's `OpenFile=` gives the key's descriptor.
pub const KEY_FD_NAME: &str = "flowd-receipt-key";
/// Where root keeps the key, beside `config.yaml`.
pub const KEY_FILE: &str = "keys/receipt.key";

const FLOWD_UNIT: &str = "flowd.service";
const WATCHDOG_UNIT: &str = "flowd-watchdog.service";
/// [`crate::git_apart::LINK_DIR`] comes first, so `git` is the link that hands the call to the helper.
const UNIT_PATH_ENV: &str = "/usr/local/libexec/flowd:/usr/bin:/bin";
/// `/proc/<pid>/ns` of the host's first pid and user namespaces (`PROC_PID_INIT_INO`, `PROC_USER_INIT_INO`).
const INIT_NAMESPACES: [(&str, &str); 2] =
    [("pid", "pid:[4026531836]"), ("user", "user:[4026531837]")];
/// Groups whose members can become root on a common host.
const ROOT_GROUPS: [&str; 8] = [
    "sudo",
    "wheel",
    "admin",
    "lxd",
    "incus",
    "incus-admin",
    "libvirt",
    "disk",
];
const SCAN_INTERVAL: Duration = Duration::from_secs(2);
const DOCKER_ANSWER: Duration = Duration::from_secs(10);

/// `closed_account:` in `config.yaml`. Its presence is the declaration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClosedAccountConfig {
    /// The system units that may run processes as the account, `flowd.service` and `flowd-git.service` among them.
    pub trusted_units: Vec<String>,
}

/// Refuse a declaration that contradicts itself. Whether the host keeps it is [`qualify`]'s work.
pub fn validate_config(config: &FlowdConfig) -> Result<(), String> {
    let Some(closed) = &config.closed_account else {
        return Ok(());
    };
    let refuse = |why: String| Err(format!("closed_account: {why}"));
    for unit in &closed.trusted_units {
        if unit.contains('@') {
            return refuse(format!(
                "`trusted_units` names {unit}: a user manager or a template instance is never trusted"
            ));
        }
        let plain = unit.strip_suffix(".service").is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        });
        if !plain {
            return refuse(format!(
                "`trusted_units` names '{unit}', which is not a plain *.service name"
            ));
        }
    }
    for needed in [FLOWD_UNIT, GIT_UNIT] {
        if !closed.trusted_units.iter().any(|u| u == needed) {
            return refuse(format!("`trusted_units` must name {needed}"));
        }
    }
    if config
        .profile
        .is_some_and(|p| p != InstallProfile::Developer)
    {
        return refuse("another `profile:` is declared as well".into());
    }
    if config.receipt_key.is_some() {
        return refuse(
            "`receipt_key:` names a path, and this profile takes its key only from systemd".into(),
        );
    }
    Ok(())
}

/// The key descriptor systemd handed over.
pub struct HandedKey {
    file: std::fs::File,
    started_dumpable: libc::c_int,
}

/// Remove the three variables systemd set for this process, so a child that is flowd again takes no descriptor
/// from them.
///
/// `tests-never-mutate-process-env`: allowed past the `std::env::remove_var` ban in `clippy.toml` for the reason
/// its other callers are. [`take_handed_key`] is the first call of flowd's `main`, so no second thread exists that
/// could read the environment while it changes.
#[allow(clippy::disallowed_methods)]
fn forget_listen_variables() {
    for name in ["LISTEN_FDNAMES", "LISTEN_PID", "LISTEN_FDS"] {
        std::env::remove_var(name);
    }
}

/// Take the key descriptor, and seal this process first. Call it before anything else opens a file.
///
/// `Ok(None)` when systemd handed over no descriptor of this name: every other start is as it was.
pub fn take_handed_key() -> Result<Option<HandedKey>, String> {
    let names = std::env::var("LISTEN_FDNAMES").unwrap_or_default();
    if !names.split(':').any(|n| n == KEY_FD_NAME) {
        return Ok(None);
    }
    // SAFETY: `prctl` with integer arguments touches no memory.
    let (started_dumpable, sealed) = unsafe {
        (
            libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0),
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) == 0,
        )
    };
    if !sealed {
        return Err("process_sealed: PR_SET_DUMPABLE was refused".to_string());
    }
    let own = std::process::id().to_string();
    let for_us = std::env::var("LISTEN_PID").is_ok_and(|pid| pid == own);
    let only_one = std::env::var("LISTEN_FDS").is_ok_and(|n| n == "1");
    if names != KEY_FD_NAME || !for_us || !only_one {
        return Err(format!(
            "key_custody: systemd must hand this process exactly one descriptor, named {KEY_FD_NAME}"
        ));
    }
    forget_listen_variables();
    // SAFETY: descriptor 3 is the one systemd passed (`sd_listen_fds(3)`). `fcntl` proves it is open, and nothing
    // else in this process owns it.
    let file = unsafe {
        if libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) != 0 {
            return Err("key_custody: descriptor 3 is not open".to_string());
        }
        std::fs::File::from_raw_fd(3)
    };
    Ok(Some(HandedKey {
        file,
        started_dumpable,
    }))
}

impl HandedKey {
    pub fn raw_fd(&self) -> libc::c_int {
        self.file.as_raw_fd()
    }

    /// Read the key, and close the descriptor. `others` are the credentials it must differ from.
    pub fn into_key(mut self, issuer: &str, others: &[&Path]) -> Result<ReceiptKey, String> {
        let mut text = String::new();
        (&mut self.file)
            .take(4096)
            .read_to_string(&mut text)
            .map_err(|e| format!("key_custody: the handed receipt key is unreadable: {e}"))?;
        for other in others {
            let bytes = std::fs::read(other)
                .map_err(|e| format!("key_custody: {}: {e}", other.display()))?;
            if String::from_utf8_lossy(&bytes).trim() == text.trim() {
                return Err(format!(
                    "key_custody: the receipt key is the same as {}",
                    other.display()
                ));
            }
        }
        let seed: [u8; 32] = crate::receipt::hex_decode(text.trim())
            .ok()
            .and_then(|seed| seed.try_into().ok())
            .ok_or(
                "key_custody: the handed receipt key is not the 64 hex characters `flowd receipt-key new` writes",
            )?;
        key_from_seed(&seed, issuer)
    }
}

fn key_from_seed(seed: &[u8; 32], issuer: &str) -> Result<ReceiptKey, String> {
    let unnamed = ReceiptKey::from_seed(seed, "", issuer)?;
    let id = crate::receipt::derive_key_id(unnamed.public_key_bytes());
    ReceiptKey::from_seed(seed, id, issuer)
}

/// `flowd receipt-key new --out <path>`: root makes the key once, before flowd first starts. Returns what to print.
pub fn new_key_file(out: &Path) -> Result<Vec<String>, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        return Err("refusing: only root makes this key, because only root may hold it".into());
    }
    let mut seed = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut seed)
        .map_err(|_| "the system gave no random bytes".to_string())?;
    let key = key_from_seed(&seed, "")?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    writeln!(file, "{}", crate::receipt::hex_encode(&seed))
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    Ok(vec![
        format!("receipt key written to {}", out.display()),
        format!("key id: {}", key.key_id()),
        format!("public key: {}", key.public_key_hex()),
    ])
}

/// Who this process is, and which units may share its uid.
#[derive(Debug, Clone)]
struct Account {
    uid: u32,
    gid: u32,
    trusted_units: Vec<String>,
    docker_gid: Option<u32>,
}

fn account(closed: &ClosedAccountConfig) -> Account {
    let own = crate::secret_delivery::authority_identity();
    Account {
        uid: own.uid,
        gid: own.gid,
        trusted_units: closed.trusted_units.clone(),
        docker_gid: crate::selfcheck::gid_of("docker").ok(),
    }
}

fn check(name: &'static str, result: Result<(), String>) -> ProfileCheck {
    ProfileCheck {
        name,
        failure: result.err(),
    }
}

/// Every check that holds or fails for the whole run. The live ones are [`ProtectionGuard::check_now`]'s.
pub fn qualify(
    config: &FlowdConfig,
    closed: &ClosedAccountConfig,
    config_path: &Path,
    key: &HandedKey,
) -> Vec<ProfileCheck> {
    let me = account(closed);
    let host = RealHost;
    let etc = crate::selfcheck::sibling_dir(config_path);
    vec![
        check("system_unit", system_unit(&me)),
        check("account_closed", account_closed(&me)),
        check("runtime_closed", runtime_closed(&me, config, &host)),
        check("key_custody", key_custody(key, &etc, &host)),
        check("process_sealed", process_sealed(key.started_dumpable)),
        check("ptrace_closed", ptrace_closed()),
        check(
            "git_apart",
            crate::git_apart::check(me.docker_gid, |path| root_custody(path, &host)),
        ),
        check("program_custody", program_custody(&host)),
        check("config_custody", root_custody(config_path, &host)),
        check(
            "policy_custody",
            root_custody(&etc.join("policy.yaml"), &host),
        ),
        check("state_custody", state_custody(&me, config, &host)),
        check("session_callers", session_callers(config)),
        check("no_push_key", no_push_key(config, &etc)),
    ]
}

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

fn status_field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
        .map(str::trim)
}

fn system_unit(me: &Account) -> Result<(), String> {
    let status = read("/proc/self/status")?;
    let field = |name| status_field(&status, name).unwrap_or_default();
    let uids: Vec<u32> = numbers(field("Uid"));
    if me.uid == 0 || uids.len() != 4 || uids.iter().any(|u| *u != me.uid) {
        return Err("flowd must run as one ordinary user id".into());
    }
    let cgroup = own_cgroup(&read("/proc/self/cgroup")?);
    if cgroup.as_deref() != Some(&format!("/system.slice/{FLOWD_UNIT}")) {
        return Err(format!(
            "flowd must run in /system.slice/{FLOWD_UNIT}, and it runs in {}",
            cgroup.as_deref().unwrap_or("no version 2 cgroup")
        ));
    }
    if field("PPid") != "1" {
        return Err("systemd must start flowd itself".into());
    }
    if field("NoNewPrivs") != "1" {
        return Err("the unit must set NoNewPrivileges=yes".into());
    }
    for set in ["CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"] {
        if field(set).is_empty() || field(set).bytes().any(|b| b != b'0') {
            return Err(format!(
                "the unit must leave no capability, and {set} is not empty"
            ));
        }
    }
    for (name, init) in INIT_NAMESPACES {
        let path = format!("/proc/self/ns/{name}");
        let link = std::fs::read_link(&path).map_err(|e| format!("{path}: {e}"))?;
        if link.as_os_str() != init {
            return Err(format!(
                "flowd must run in the host's own {name} namespace, or it cannot see who shares its uid"
            ));
        }
    }
    if std::env::var("PATH").as_deref() != Ok(UNIT_PATH_ENV) {
        return Err(format!("the unit must set PATH={UNIT_PATH_ENV}"));
    }
    Ok(())
}

fn account_closed(me: &Account) -> Result<(), String> {
    let accounts = accounts();
    let named: Vec<&PasswdEntry> = accounts.iter().filter(|a| a.uid == me.uid).collect();
    let [entry] = named[..] else {
        return Err(format!(
            "uid {} must have exactly one account name, and it has {}",
            me.uid,
            named.len()
        ));
    };
    let shell = entry.shell.rsplit('/').next().unwrap_or_default();
    if !["nologin", "false"].contains(&shell) {
        return Err(format!(
            "account {} has the login shell '{}'",
            entry.name, entry.shell
        ));
    }
    for path in [
        PathBuf::from(format!("/run/user/{}", me.uid)),
        Path::new("/var/lib/systemd/linger").join(&entry.name),
        Path::new(&entry.home).join(".ssh"),
    ] {
        absent(&path).map_err(|e| format!("account {} is or was open: {e}", entry.name))?;
    }
    for file in ["/etc/subuid", "/etc/subgid"] {
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{file}: {e}")),
        };
        let uid = me.uid.to_string();
        if text
            .lines()
            .filter_map(|l| l.split(':').next())
            .any(|who| who == entry.name || who == uid)
        {
            return Err(format!("{file} gives account {} a range", entry.name));
        }
    }
    Ok(())
}

fn runtime_closed(me: &Account, config: &FlowdConfig, host: &dyn HostView) -> Result<(), String> {
    if !config.docker_api.images.is_empty() || config.docker_api.binds_root.is_some() {
        return Err("`docker_api` is configured, which hands Docker to a job".into());
    }
    let socket = Path::new("/run/docker.sock");
    let stat = host
        .stat(socket)
        .ok_or_else(|| format!("{} does not exist", socket.display()))?;
    let docker = me.docker_gid.ok_or("there is no docker group")?;
    if stat.uid != 0 || stat.gid != docker || stat.is_symlink || stat.mode & 0o007 != 0 {
        return Err(format!(
            "{} must be root:docker and closed to others",
            socket.display()
        ));
    }
    // The units grant the group. A member in the database could start a container from anywhere.
    if let Some(member) = group_members("docker").first() {
        return Err(format!("{member} is a member of the docker group"));
    }
    let accounts = accounts();
    if let Some(member) = accounts.iter().find(|a| a.gid == docker) {
        return Err(format!("docker is the primary group of {}", member.name));
    }
    for entry in accounts.iter().filter(|a| a.uid == me.uid) {
        if let Some(group) = ROOT_GROUPS
            .iter()
            .find(|g| group_members(g).contains(&entry.name))
        {
            return Err(format!("account {} is in the {group} group", entry.name));
        }
    }
    Ok(())
}

fn key_custody(key: &HandedKey, etc: &Path, host: &dyn HostView) -> Result<(), String> {
    let meta = key.file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err("the receipt key must be one plain file, root's alone".into());
    }
    // SAFETY: `fcntl` reads the flags of a descriptor this value owns.
    let flags = unsafe { libc::fcntl(key.raw_fd(), libc::F_GETFL) };
    if flags < 0 || flags & libc::O_ACCMODE != libc::O_RDONLY {
        return Err("the receipt key must be handed over read-only".into());
    }
    let path = etc.join(KEY_FILE);
    let dir = crate::selfcheck::sibling_dir(&path);
    root_custody(&dir, host)?;
    if host.stat(&dir).is_none_or(|s| s.mode & 0o077 != 0) {
        return Err(format!("{} must be closed to all but root", dir.display()));
    }
    // Proof by trying: this process must not reach the key by its path.
    match std::fs::File::open(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
        Ok(_) => Err(format!(
            "flowd's own account can open {}, so any process of it can",
            path.display()
        )),
    }
}

/// 0 or 2 at the start says the kernel found the program unreadable for this account. After the seal only 0 is right.
fn process_sealed(started_dumpable: libc::c_int) -> Result<(), String> {
    if ![0, 2].contains(&started_dumpable) {
        return Err("the program is readable for its account, so another process could read its memory before the seal".into());
    }
    still_sealed()
}

/// A `docker` that flowd or the watchdog starts holds the Docker group, and its program is readable, so nothing seals
/// it. Without this limit of the kernel's any process of the account could enter it.
fn ptrace_closed() -> Result<(), String> {
    let path = "/proc/sys/kernel/yama/ptrace_scope";
    match read(path)?.trim().parse::<u8>() {
        Ok(scope) if scope >= 1 => Ok(()),
        _ => Err(format!(
            "{path} must be 1 or more, or a process of the account could take the docker group from a running client"
        )),
    }
}

fn still_sealed() -> Result<(), String> {
    let mut core = libc::rlimit {
        rlim_cur: 1,
        rlim_max: 1,
    };
    // SAFETY: `prctl` takes integers, and `getrlimit` writes only `core`.
    let (dumpable, limited) = unsafe {
        (
            libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0),
            libc::getrlimit(libc::RLIMIT_CORE, &mut core) == 0,
        )
    };
    if dumpable != 0 {
        return Err("another process of this account could read flowd's memory".into());
    }
    if !limited || core.rlim_max != 0 {
        return Err("the unit must set LimitCORE=0".into());
    }
    Ok(())
}

fn program_custody(host: &dyn HostView) -> Result<(), String> {
    let program = std::fs::read_link("/proc/self/exe").map_err(|e| e.to_string())?;
    // The watchdog holds the Docker group too. The kernel seals a program its account cannot read.
    let watchdog = program.with_file_name("flowd-watchdog");
    for program in [program, watchdog] {
        root_custody(&program, host)?;
        if host.stat(&program).is_none_or(|s| s.mode & 0o044 != 0) {
            return Err(format!(
                "{} must be unreadable for others (0711)",
                program.display()
            ));
        }
    }
    Ok(())
}

/// `path` and every directory above it belong to root, and nobody else can write or replace one.
fn root_custody(path: &Path, host: &dyn HostView) -> Result<(), String> {
    for part in path.ancestors() {
        let stat = stat_of(part, host)?;
        if stat.uid != 0 || stat.is_symlink || stat.mode & 0o022 != 0 {
            return Err(format!("{} must be root's alone to write", part.display()));
        }
    }
    Ok(())
}

/// Nothing is at `path`. A path this process may not look at counts as present.
fn absent(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
        Ok(_) => Err(format!("{} exists", path.display())),
    }
}

fn stat_of(path: &Path, host: &dyn HostView) -> Result<PathStat, String> {
    host.stat(path)
        .ok_or_else(|| format!("{} does not exist or cannot be seen", path.display()))
}

fn state_custody(me: &Account, config: &FlowdConfig, host: &dyn HostView) -> Result<(), String> {
    let durable = config
        .durable_root
        .as_deref()
        .ok_or("durable_root is unset")?;
    for root in [
        &config.run_root,
        &config.cache_root,
        &config.log_root,
        &config.repos_root,
        &config.context_root,
        durable,
    ] {
        // systemd makes the run directory afresh, and flowd makes `runs` in it.
        let first = root
            .ancestors()
            .find(|p| host.stat(p).is_some())
            .unwrap_or(root);
        let stat = stat_of(first, host)?;
        if stat.uid != me.uid || stat.is_symlink || stat.mode & 0o077 != 0 {
            return Err(format!(
                "{} must be the account's alone (0700)",
                first.display()
            ));
        }
        for above in first.ancestors().skip(1) {
            let stat = stat_of(above, host)?;
            if ![0, me.uid].contains(&stat.uid) || stat.is_symlink || stat.mode & 0o022 != 0 {
                return Err(format!(
                    "{} can be replaced by another account",
                    above.display()
                ));
            }
        }
    }
    Ok(())
}

fn session_callers(config: &FlowdConfig) -> Result<(), String> {
    if !config.is_legacy_listener_disabled() {
        return Err(
            "`legacy_listener: disabled` is needed, because the old socket trusts a uid".into(),
        );
    }
    if config.endpoint.is_none() || config.tls_cert.is_none() || config.tls_key.is_none() {
        return Err("`endpoint`, `tls_cert` and `tls_key` are needed for session callers".into());
    }
    if config.revocation_listen.is_some() {
        return Err("`revocation_listen` opens a caller path that no session guards".into());
    }
    Ok(())
}

fn no_push_key(config: &FlowdConfig, etc: &Path) -> Result<(), String> {
    if config.push.is_some() || absent(&etc.join("push-key")).is_err() {
        return Err(
            "this flowd must hold no push key, which every process of its account could read"
                .into(),
        );
    }
    Ok(())
}

fn numbers(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect()
}

/// The path on the unified hierarchy.
fn own_cgroup(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(str::to_string)
}

struct PasswdEntry {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
    shell: String,
}

/// Every account the host lists. `getpwent` is not reentrant, and only the start calls this.
fn accounts() -> Vec<PasswdEntry> {
    let mut found = Vec::new();
    // SAFETY: `getpwent` returns null or a record libc owns until the next call. Every field is copied before that.
    unsafe {
        let text = |p: *const libc::c_char| {
            if p.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        libc::setpwent();
        loop {
            let entry = libc::getpwent();
            if entry.is_null() {
                break;
            }
            found.push(PasswdEntry {
                name: text((*entry).pw_name),
                uid: (*entry).pw_uid,
                gid: (*entry).pw_gid,
                home: text((*entry).pw_dir),
                shell: text((*entry).pw_shell),
            });
        }
        libc::endpwent();
    }
    found
}

fn group_members(name: &str) -> Vec<String> {
    let Ok(name) = std::ffi::CString::new(name) else {
        return Vec::new();
    };
    let mut members = Vec::new();
    // SAFETY: `getgrnam` returns null or a record libc owns until the next call. `gr_mem` ends in a null pointer.
    unsafe {
        let entry = libc::getgrnam(name.as_ptr());
        if !entry.is_null() {
            let mut at = (*entry).gr_mem;
            while !at.is_null() && !(*at).is_null() {
                members.push(std::ffi::CStr::from_ptr(*at).to_string_lossy().into_owned());
                at = at.add(1);
            }
        }
    }
    members
}

/// One process that shares flowd's uid or holds the docker group.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Process {
    pid: u32,
    shares_uid: bool,
    holds_docker: bool,
    cgroup: String,
}

/// Read `/proc`. A process that ends while it is read is left out: it is one of the named limits.
fn processes(me: &Account) -> Result<Vec<Process>, String> {
    let mut found = Vec::new();
    let mut saw_init = false;
    for entry in std::fs::read_dir("/proc").map_err(|e| format!("/proc: {e}"))? {
        let entry = entry.map_err(|e| format!("/proc: {e}"))?;
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        let Some(status) = proc_text(pid, "status")? else {
            continue;
        };
        saw_init |= pid == 1;
        let ids = |name| status_field(&status, name).map(numbers).unwrap_or_default();
        let (uids, mut gids) = (ids("Uid"), ids("Gid"));
        gids.extend(ids("Groups"));
        if uids.len() != 4 {
            return Err(format!("/proc/{pid}/status names no user ids"));
        }
        let shares_uid = uids.contains(&me.uid);
        let holds_docker =
            uids.iter().any(|u| *u != 0) && me.docker_gid.is_some_and(|g| gids.contains(&g));
        if !shares_uid && !holds_docker {
            continue;
        }
        let Some(cgroup) = proc_text(pid, "cgroup")? else {
            continue;
        };
        found.push(Process {
            pid,
            shares_uid,
            holds_docker,
            cgroup: own_cgroup(&cgroup).unwrap_or_default(),
        });
    }
    if !saw_init {
        return Err("/proc hides other processes, so nobody can say who shares the uid".into());
    }
    Ok(found)
}

/// `None` when the process is gone.
fn proc_text(pid: u32, file: &str) -> Result<Option<String>, String> {
    let path = format!("/proc/{pid}/{file}");
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        Err(e) => Err(format!("{path}: {e}")),
    }
}

/// The container id of a `/system.slice/docker-<id>.scope` path, and of no other.
fn container_of(cgroup: &str) -> Option<&str> {
    let id = cgroup
        .strip_prefix("/system.slice/docker-")?
        .strip_suffix(".scope")?;
    (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// The processes that may not be there. `live` holds the ids of this flowd's own attempt containers.
fn foreign<'a>(
    processes: &'a [Process],
    trusted_units: &[String],
    live: &HashSet<String>,
) -> Vec<&'a Process> {
    let unit = |p: &Process| p.cgroup.strip_prefix("/system.slice/").map(str::to_string);
    processes
        .iter()
        .filter(|p| {
            let unit = unit(p);
            let in_unit = unit.as_ref().is_some_and(|u| trusted_units.contains(u));
            let docker_unit = unit.is_some_and(|u| [FLOWD_UNIT, WATCHDOG_UNIT].contains(&&*u));
            let ours = container_of(&p.cgroup).is_some_and(|id| live.contains(id));
            p.shares_uid && !in_unit && !ours || p.holds_docker && !docker_unit
        })
        .collect()
}

/// This flowd's containers as Docker lists them: full id to name.
fn own_containers() -> Result<HashMap<String, String>, String> {
    let label = format!("label={}", crate::reconcile::instance_label());
    let mut child = std::process::Command::new("docker")
        .args(["ps", "-a", "--no-trunc", "--filter", &label])
        .args(["--format", "{{.ID}} {{.Names}}"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("docker ps: {e}"))?;
    let deadline = Instant::now() + DOCKER_ANSWER;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("docker ps: {e}"))? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("docker ps gave no answer".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut text = String::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_string(&mut text)
            .map_err(|e| format!("docker ps: {e}"))?;
    }
    if !status.success() {
        return Err("docker ps failed".into());
    }
    Ok(text
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(id, name)| (id.to_string(), name.to_string()))
        .collect())
}

#[derive(Default)]
struct GuardState {
    /// Why protection was lost. Never cleared: only a restart qualifies again.
    lost: Option<String>,
    /// Names of containers that may run as this uid.
    names: HashSet<String>,
    /// The attempts this process began, and why one of them is not protected.
    begun: HashMap<OperationId, Option<String>>,
}

/// Watches what can change while flowd runs. Once a check fails, the node signs nothing as protected until a restart.
pub struct ProtectionGuard {
    me: Account,
    state: Mutex<GuardState>,
}

impl ProtectionGuard {
    /// `live_attempts` are the attempts an earlier flowd left. Their containers are known, and they stay `developer`.
    pub fn new(closed: &ClosedAccountConfig, live_attempts: &HashSet<String>) -> Self {
        let instance = crate::reconcile::instance_id();
        let names = live_attempts
            .iter()
            .map(|id| format!("flowd-{instance}-{id}"))
            .collect();
        ProtectionGuard {
            me: account(closed),
            state: Mutex::new(GuardState {
                names,
                ..GuardState::default()
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, GuardState> {
        // A panic elsewhere must not hide a loss.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run the live checks. The first failure is remembered and logged.
    pub fn check_now(&self) -> Result<(), String> {
        if let Some(lost) = &self.state().lost {
            return Err(lost.clone());
        }
        let result = still_sealed()
            .map_err(|e| format!("process_sealed: {e}"))
            .and_then(|()| {
                self.sole_occupant()
                    .map_err(|e| format!("sole_occupant: {e}"))
            });
        if let Err(why) = &result {
            let mut state = self.state();
            if state.lost.is_none() {
                eprintln!("flowd: install profile: {PROFILE_NAME} is lost until a restart: {why}");
                state.lost = Some(why.clone());
            }
        }
        result
    }

    fn sole_occupant(&self) -> Result<(), String> {
        let processes = processes(&self.me)?;
        let none = HashSet::new();
        if foreign(&processes, &self.me.trusted_units, &none).is_empty() {
            return Ok(());
        }
        // Docker is asked after the scan, so every container the scan saw had its chance to be listed.
        let names = self.state().names.clone();
        let live = own_containers()?
            .into_iter()
            .filter(|(_, name)| names.contains(name))
            .map(|(id, _)| id)
            .collect();
        for process in foreign(&processes, &self.me.trusted_units, &live) {
            // A container that ended between the scan and the question is no stranger.
            let now = proc_text(process.pid, "cgroup")?;
            if now.is_none() && container_of(&process.cgroup).is_some() {
                continue;
            }
            return Err(format!(
                "process {} in cgroup {} {}",
                process.pid,
                process.cgroup,
                if process.shares_uid {
                    "runs as flowd's own account"
                } else {
                    "holds the docker group"
                }
            ));
        }
        Ok(())
    }

    /// This process began `attempt`. `boundary` says why its job is not confined well enough, if it is not.
    pub(crate) fn began(&self, attempt: OperationId, boundary: Option<String>) {
        let mut state = self.state();
        state
            .names
            .insert(crate::runtime_identity::runtime_name_here(attempt));
        state.begun.insert(attempt, boundary);
    }

    /// Whether `attempt` was protected from its first step to this moment. Asked directly before the signature.
    pub(crate) fn verdict(&self, attempt: OperationId) -> Result<(), String> {
        self.check_now()?;
        match self.state().begun.get(&attempt) {
            Some(None) => Ok(()),
            Some(Some(why)) => Err(format!("job_boundary: {why}")),
            None => Err("this flowd did not begin the attempt, so nobody watched all of it".into()),
        }
    }

    /// `attempt` is settled.
    pub(crate) fn ended(&self, attempt: OperationId) {
        let mut state = self.state();
        state.begun.remove(&attempt);
        state
            .names
            .remove(&crate::runtime_identity::runtime_name_here(attempt));
    }

    /// Scan on a thread of its own, so a busy reaper cannot delay it.
    pub fn watch(self: &Arc<Self>) -> std::io::Result<()> {
        let guard = Arc::clone(self);
        std::thread::Builder::new()
            .name("flowd-protection".into())
            .spawn(move || {
                while guard.check_now().is_ok() {
                    std::thread::sleep(SCAN_INTERVAL);
                }
            })
            .map(|_| ())
    }
}

/// What this profile never runs. A refusal, because the container itself would end the protection of every attempt.
pub(crate) fn refuse_job(
    project: &RegisteredProject,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<(), String> {
    let own = crate::secret_delivery::authority_identity();
    let network = project.network_rules.first().map_or("", String::as_str);
    let why = if project.image.starts_with(forge_sandbox::DOCKERFILE_PREFIX) {
        "its image is built per run, and the builder is privileged"
    } else if !project.mounts.is_empty() {
        "it registers a shared writable cache, which another attempt could have written"
    } else if network == "host" || network.starts_with("container:") {
        "its network is not its own"
    } else if uid.is_some_and(|u| u != own.uid) || gid.is_some_and(|g| g != own.gid) {
        "its execution profile names another user id"
    } else {
        return Ok(());
    };
    Err(format!(
        "job_boundary: {PROFILE_NAME} does not run project {}: {why}",
        project.project_id
    ))
}

/// Why an attempt that may run is still not protected.
pub(crate) fn weak_boundary(project: &RegisteredProject, own_workspace: bool) -> Option<String> {
    if !own_workspace {
        return Some("the workspace is the caller's".into());
    }
    let pinned = forge_core::ci_backend::is_digest_pinned(&project.image);
    (!pinned).then(|| format!("image {} is not pinned by digest", project.image))
}

/// Runs a step under this profile: as flowd's own uid, unprivileged, with a read-only root, and with no host path but
/// the attempt's own.
pub struct ClosedStepRunner {
    guard: Arc<ProtectionGuard>,
    run_root: PathBuf,
    repos_root: PathBuf,
}

impl ClosedStepRunner {
    pub fn new(guard: Arc<ProtectionGuard>, run_root: PathBuf, repos_root: PathBuf) -> Self {
        ClosedStepRunner {
            guard,
            run_root,
            repos_root,
        }
    }
}

impl AttemptStepRuntime for ClosedStepRunner {
    fn run(
        &self,
        command: &str,
        workspace: &Path,
        sandbox: &SandboxConfig,
        env: &[(String, String)],
        label: &str,
        max_output_bytes: u64,
    ) -> Result<StepRun, String> {
        let me = &self.guard.me;
        let attempt = workspace
            .strip_prefix(self.run_root.join("attempts"))
            .ok()
            .filter(|rest| rest.components().count() == 1)
            .ok_or("job_boundary: the workspace is not one flowd made")?;
        // `symlink_metadata`, so a link is seen and not followed. A step sees only the mount and cannot swap it.
        let stat = std::fs::symlink_metadata(workspace)
            .map_err(|e| format!("job_boundary: {}: {e}", workspace.display()))?;
        if !stat.is_dir() || stat.uid() != me.uid {
            return Err("job_boundary: the workspace is not a directory of flowd's own".into());
        }
        let mut sandbox = sandbox.clone();
        // Any declared backend takes the unprivileged read-only argv (`ci_docker_argv`).
        sandbox.ci_sandbox = vec!["docker".to_string()];
        forge_sandbox::identity::set_container_identity(&mut sandbox, me.uid, me.gid);
        let secrets = crate::secret_delivery::secret_dir(&self.run_root, attempt.display());
        let approve = |argv: &[String]| {
            check_argv(
                argv,
                (me.uid, me.gid),
                workspace,
                &secrets,
                &self.repos_root,
            )
            .map_err(|e| format!("job_boundary: {e}"))
        };
        // A loss is remembered by the guard, and the verdict before the signature reads it. The step still runs,
        // because a developer result is still a result.
        let _ = self.guard.check_now();
        let run = confined_run(
            command,
            workspace,
            &sandbox,
            env,
            label,
            max_output_bytes,
            Some(&approve),
        );
        let _ = self.guard.check_now();
        run
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        crate::execution::ConfinedStepRunner.capabilities()
    }
}

/// Check the final `docker run` argv: one user, flowd's own, and no host path but the approved ones.
fn check_argv(
    argv: &[String],
    (uid, gid): (u32, u32),
    workspace: &Path,
    secrets: &Path,
    repos_root: &Path,
) -> Result<(), String> {
    // The command itself comes after the image and is the job's own text.
    let end = argv
        .iter()
        .position(|a| a == "sh")
        .ok_or("the argv names no command")?;
    let mut users = Vec::new();
    let mut args = argv[..end].iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if arg.starts_with("--") => (flag, Some(value)),
            _ => (arg.as_str(), None),
        };
        match flag {
            "--user" | "-u" => users.push(inline.or(args.next().map(String::as_str))),
            "-v" | "--volume" => {
                let spec = inline
                    .or(args.next().map(String::as_str))
                    .unwrap_or_default();
                check_mount(spec, workspace, secrets, repos_root)?;
            }
            "--mount" | "--volumes-from" | "--device" | "--privileged" | "--cgroup-parent"
            | "--pid" | "--ipc" | "--uts" | "--userns" | "--cgroupns" => {
                return Err(format!("the container was given {flag}"));
            }
            _ if arg.starts_with("-v") || arg.starts_with("-u") => {
                return Err(format!(
                    "the argument {arg} is not in a form flowd can check"
                ));
            }
            _ => {}
        }
    }
    if users != [Some(format!("{uid}:{gid}").as_str())] {
        return Err("the container does not run as flowd's own user id".into());
    }
    Ok(())
}

fn check_mount(
    spec: &str,
    workspace: &Path,
    secrets: &Path,
    repos_root: &Path,
) -> Result<(), String> {
    let mut parts = spec.split(':');
    let source = Path::new(parts.next().unwrap_or_default());
    let _inside = parts.next();
    let options = parts.next();
    let read_only = options == Some("ro") && parts.next().is_none();
    let clone = source.parent().and_then(|p| p.canonicalize().ok())
        == repos_root.canonicalize().ok()
        && source.file_name().is_some();
    if source == workspace || read_only && (source == secrets || clone) {
        return Ok(());
    }
    Err(format!("the mount {spec} is not one flowd approves"))
}
