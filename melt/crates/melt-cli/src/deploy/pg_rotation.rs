//! The Postgres password rotation a deploy sets up (feature `melt-deploy-starts-pg-broker-in-rotation-mode`, ccsd ADR
//! 0014, `docs/design/deploy.md`, "Rotating a database password").
//!
//! A spec's `pg_rotation:` list declares a ccsd-managed database credential: the role a workload's `database` entry
//! names is a logical name, and CCSD rotates a blue and green pair of login roles that share one group role. For each
//! declaration `melt deploy`:
//!
//! 1. Provisions, once, the rotation administrator, the group role and the two login roles, through the admin role's
//!    CCSD broker on the database, as `melt init-host` reaches Postgres. Each password is generated here and goes
//!    only to CCSD's vault and, as a SCRAM-SHA-256 verifier, to Postgres. A later deploy finds the four roles and
//!    changes nothing, so it never resets a password a rotation chose.
//! 2. Starts `ccsd-pg-broker` in rotation mode on the declared endpoint under a session it binds as a CCSD
//!    administrator, unless a broker already listens there.
//!
//! The runbook's manual ceremony (`platform/docs/operator-runbook.md`, "Secret rotation", step 5) did both by hand.
//! Rotation itself stays CCSD's: `ccsd-ctl rotation`, or a schedule the CCSD daemon ticks.

use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use melt_cred::ccsd::{CcsdClient, CcsdError};
use melt_cred::policy::random_password;
use melt_pg::escape::{quote_ident, quote_literal};
use melt_pg::{ConnectOptions, Connection};
use serde_json::Value;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{DbCredentials, Fields, Spec, Workload};

/// A database password is a Tier 1 vault entry (ccsd ADR 0008).
pub(super) const TIER: u8 = 1;
/// A bound session lasts at most this long (runtime chapter 7, step 2).
pub(super) const SESSION_SECS: u64 = 60;
pub(super) const CCSD_TIMEOUT: Duration = Duration::from_secs(30);
const PG_TIMEOUT: Duration = Duration::from_secs(30);
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// A Unix socket path holds at most 107 bytes and a NUL.
const MAX_SOCKET_PATH: usize = 107;
/// The broker as CCSD's own program, which an entry's `broker_bin` can name and an older `melt` started.
const BROKER_PROGRAM: &str = "ccsd-pg-broker";
/// The broker as the `melt` program: the words after its path, before the broker's own arguments.
const BROKER_WORDS: [&str; 3] = crate::cred::leading_words("pg-broker");
/// Set to `1` it turns `melt deploy resume` off, for the defeat run.
pub(super) const NO_RESUME: &str = "MELT_TEST_NO_PG_RESUME";

/// One broker endpoint: the socket `<endpoint>/.s.PGSQL.<socket>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub endpoint: PathBuf,
    pub socket: u16,
}

impl Endpoint {
    pub fn path(&self) -> PathBuf {
        self.endpoint.join(format!(".s.PGSQL.{}", self.socket))
    }
}

/// One `pg_rotation:` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgRotationSpec {
    /// The logical role a workload's `database` entry names. Not a Postgres role.
    pub role: String,
    pub database: String,
    /// Where the broker listens. It must be the endpoint of one workload's `database` entry.
    pub broker: Endpoint,
    /// The Postgres administrator's CCSD broker on `database`, which provisioning reaches Postgres through.
    pub admin_role: String,
    pub admin_broker: Endpoint,
    pub ccsd_socket: PathBuf,
    /// The Postgres server the broker logs in to, `HOST:PORT`.
    pub upstream: String,
    /// The vault paths of the active login (`<login>:<password>`) and of the rotation administrator.
    pub path: String,
    pub admin_path: String,
    pub provider: String,
    pub scope: String,
    /// The UID of the workload that connects. CCSD holds the entries for it.
    pub owner_uid: u32,
    /// The UID the broker process runs as, and the UID CCSD names for the provider (`ccsd --pg-broker UID=PROVIDER`).
    /// The deploying UID when the spec names none, which is the one-account model. A UID of its own is a separate
    /// account (ccsd ADR 0035, item 14): the deploying UID then needs `CAP_SETUID` and `CAP_SETGID` to start it.
    pub broker_uid: u32,
    pub group: String,
    pub blue: String,
    pub green: String,
    /// The login that creates the candidate: `CREATEROLE`, never a superuser.
    pub rotation_admin: String,
    /// Existing roles the group joins, so it holds their privileges.
    pub member_of: Vec<String>,
    /// Grant the group table and sequence rights on schema `public`, but for the names listed.
    pub grant_tables: Option<GrantTables>,
    pub broker_bin: Option<PathBuf>,
    /// True for a `pg_rotation:` entry: its broker starts in rotation mode. False for a `telemetry_readers:` entry
    /// (`super::telemetry_readers`), which shares the session bind, the launch, the supervisor and the stop, and
    /// whose broker gets no `--rotation-*` flag. Its group, pair, rotation administrator and `admin_path` are empty.
    pub rotation: bool,
}

impl PgRotationSpec {
    /// How this entry names itself in what the deploy prints.
    pub fn label(&self) -> String {
        if self.rotation {
            format!("pg_rotation {}", self.role)
        } else {
            format!("telemetry reader {}", self.role)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct GrantTables {
    pub except_tables: Vec<String>,
    pub except_sequences: Vec<String>,
}

/// Becomes `uid` and `gid` and nothing more, in a child before exec (ccsd ADR 0035, item 14). Drops the supplementary
/// groups (std drops them only when the parent is root), sets the real, effective and saved IDs, then clears every
/// capability the deploying account passed on (ambient, permitted, effective, inheritable) and sets `no_new_privs`,
/// so the broker can regain neither the administrator's account nor another. Async-signal-safe calls only.
///
/// # Safety
/// Call only from a `pre_exec` closure.
unsafe fn become_account(uid: u32, gid: u32) -> std::io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let ok = |r: libc::c_long| {
        if r == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    ok(libc::setgroups(0, std::ptr::null()) as libc::c_long)?;
    ok(libc::setresgid(gid, gid, gid) as libc::c_long)?;
    ok(libc::setresuid(uid, uid, uid) as libc::c_long)?;
    // PR_CAP_AMBIENT = 47, PR_CAP_AMBIENT_CLEAR_ALL = 4. A kernel without it has no ambient set, so no failure.
    let _ = libc::prctl(47, 4, 0, 0, 0);
    let mut head = Header {
        version: 0x2008_0522,
        pid: 0,
    };
    let zero = [Data {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    ok(libc::syscall(
        libc::SYS_capset,
        &mut head as *mut Header,
        zero.as_ptr(),
    ))?;
    ok(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) as libc::c_long)?;
    Ok(())
}

/// The primary group of `uid`, from the account database. `None` when the UID has no account.
pub(super) fn primary_gid(uid: u32) -> Option<u32> {
    // SAFETY: getpwuid returns null or a pointer into libc's static buffer, read at once on this one thread.
    unsafe {
        let pw = libc::getpwuid(uid);
        (!pw.is_null()).then(|| (*pw).pw_gid)
    }
}

pub(super) fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// A Postgres role name this module puts in SQL: lowercase letters, digits and `_`, 1 to 63 bytes, a letter or `_` first.
pub(super) fn valid_role(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 63
        && !n.starts_with(|c: char| c.is_ascii_digit())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// `HOST:PORT`, as a broker's upstream and a session's destination are written.
pub(super) fn is_host_port(v: &str) -> bool {
    v.rsplit_once(':')
        .is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok())
}

pub(super) fn valid_vault_path(p: &str) -> bool {
    p.starts_with('/')
        && p.len() > 1
        && p.len() <= 200
        && !p.contains("..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
}

pub(super) fn endpoint_of(what: &str, f: &mut Fields<'_>) -> Result<Endpoint, String> {
    let endpoint = PathBuf::from(f.required("endpoint")?);
    let socket = f
        .number("socket")?
        .ok_or_else(|| format!("{what}: socket is required"))?;
    if !endpoint.is_absolute() {
        return Err(format!("{what}: endpoint must be an absolute path"));
    }
    let socket = u16::try_from(socket)
        .ok()
        .filter(|s| *s != 0)
        .ok_or_else(|| format!("{what}: socket must be 1 to 65535"))?;
    let e = Endpoint { endpoint, socket };
    if e.path().as_os_str().len() > MAX_SOCKET_PATH {
        return Err(format!(
            "{what}: the socket path {} is longer than {MAX_SOCKET_PATH} bytes",
            e.path().display()
        ));
    }
    Ok(e)
}

fn parse_names(what: &str, v: &Value) -> Result<Vec<String>, String> {
    let Value::Array(a) = v else {
        return Err(format!("{what} must be a list of names"));
    };
    a.iter()
        .map(|e| match e {
            Value::String(s) if valid_role(s) => Ok(s.clone()),
            _ => Err(format!(
                "{what}: each name must be 1 to 63 of a-z, 0-9 and _, and not start with a digit"
            )),
        })
        .collect()
}

fn parse_entry(i: usize, v: &Value) -> Result<PgRotationSpec, String> {
    let what = format!("pg_rotation[{i}]");
    let mut f = Fields::new(&what, v)?;
    let role = f.required("role")?;
    if !valid_role(&role) {
        return Err(format!(
            "{what}: role {role:?} must be 1 to 63 of a-z, 0-9 and _, and not start with a digit"
        ));
    }
    let database = f.required("database")?;
    if !super::valid_db_name(&database) {
        return Err(format!("{what}: database {database:?} is not a valid name"));
    }
    let bv = f.get("broker").ok_or_else(|| {
        format!(
            "{what}: broker is required: the endpoint and socket of the workload's database entry"
        )
    })?;
    let mut bf = Fields::new(&format!("{what}.broker"), bv)?;
    let broker = endpoint_of(&format!("{what}.broker"), &mut bf)?;
    bf.done()?;
    let av = f.get("admin").ok_or_else(|| {
        format!(
            "{what}: admin is required: the Postgres administrator's CCSD broker on the database"
        )
    })?;
    let mut af = Fields::new(&format!("{what}.admin"), av)?;
    let admin_role = af.required("role")?;
    let admin_broker = endpoint_of(&format!("{what}.admin"), &mut af)?;
    af.done()?;
    if !valid_role(&admin_role) {
        return Err(format!(
            "{what}.admin: role {admin_role:?} is not a valid role name"
        ));
    }
    if admin_broker.path() == broker.path() {
        return Err(format!(
            "{what}: admin and broker name one socket. The workload's broker never logs in as the administrator"
        ));
    }
    let ccsd_socket = PathBuf::from(f.required("ccsd_socket")?);
    if !ccsd_socket.is_absolute() {
        return Err(format!(
            "{what}: ccsd_socket must be the absolute path of the CCSD daemon's socket"
        ));
    }
    let upstream = f.required("upstream")?;
    if !is_host_port(&upstream) {
        return Err(format!(
            "{what}: upstream must be HOST:PORT, not {upstream:?}"
        ));
    }
    let path = f
        .string("path")?
        .unwrap_or_else(|| format!("/melt/db/{role}"));
    let admin_path = f
        .string("admin_path")?
        .unwrap_or_else(|| format!("/melt/db/{role}-rotation-admin"));
    for (k, p) in [("path", &path), ("admin_path", &admin_path)] {
        if !valid_vault_path(p) {
            return Err(format!(
                "{what}: {k} {p:?} must be an absolute CCSD path of letters, digits, '/', '-', '_' and '.'"
            ));
        }
    }
    if path == admin_path {
        return Err(format!(
            "{what}: path and admin_path name one CCSD entry. The login and the administrator are two"
        ));
    }
    let provider = f
        .string("provider")?
        .unwrap_or_else(|| crate::init_host::DEFAULT_PROVIDER.to_string());
    let scope = f.string("scope")?.unwrap_or_else(|| "connect".to_string());
    let owner_uid = match f.number("owner_uid")? {
        None => me(),
        Some(u) => u32::try_from(u).map_err(|_| format!("{what}: owner_uid is not a UID"))?,
    };
    let broker_uid = match f.number("broker_uid")? {
        None => me(),
        Some(u) => u32::try_from(u).map_err(|_| format!("{what}: broker_uid is not a UID"))?,
    };
    let mut name = |key: &'static str, suffix: &str| -> Result<String, String> {
        let n = f.string(key)?.unwrap_or_else(|| format!("{role}_{suffix}"));
        if valid_role(&n) {
            Ok(n)
        } else {
            Err(format!(
                "{what}: {key} {n:?} must be 1 to 63 of a-z, 0-9 and _, and not start with a digit"
            ))
        }
    };
    let group = name("group", "grp")?;
    let blue = name("blue", "blue")?;
    let green = name("green", "green")?;
    let rotation_admin = name("rotation_admin", "rotadm")?;
    let member_of = match f.get("member_of") {
        None => Vec::new(),
        Some(v) => parse_names(&format!("{what}: member_of"), v)?,
    };
    let grant_tables = match f.get("grant_tables") {
        None => None,
        Some(v) => {
            let w = format!("{what}.grant_tables");
            let mut gf = Fields::new(&w, v)?;
            let g = GrantTables {
                except_tables: match gf.get("except_tables") {
                    None => Vec::new(),
                    Some(v) => parse_names(&format!("{w}: except_tables"), v)?,
                },
                except_sequences: match gf.get("except_sequences") {
                    None => Vec::new(),
                    Some(v) => parse_names(&format!("{w}: except_sequences"), v)?,
                },
            };
            gf.done()?;
            Some(g)
        }
    };
    let broker_bin = f.string("broker_bin")?.map(PathBuf::from);
    if broker_bin.as_ref().is_some_and(|p| !p.is_absolute()) {
        return Err(format!("{what}: broker_bin must be an absolute path"));
    }
    f.done()?;
    let roles = [&group, &blue, &green, &rotation_admin];
    for (i, a) in roles.iter().enumerate() {
        if roles[i + 1..].contains(a) {
            return Err(format!(
                "{what}: the group, the two logins and the administrator are four roles, and {a} is named twice"
            ));
        }
    }
    if roles.iter().any(|r| **r == admin_role) || member_of.iter().any(|m| roles.contains(&m)) {
        return Err(format!(
            "{what}: a role this entry makes is also the Postgres administrator or a member_of role"
        ));
    }
    Ok(PgRotationSpec {
        role,
        database,
        broker,
        admin_role,
        admin_broker,
        ccsd_socket,
        upstream,
        path,
        admin_path,
        provider,
        scope,
        owner_uid,
        broker_uid,
        group,
        blue,
        green,
        rotation_admin,
        member_of,
        grant_tables,
        broker_bin,
        rotation: true,
    })
}

/// The `pg_rotation:` list.
pub(super) fn parse_list(v: &Value) -> Result<Vec<PgRotationSpec>, String> {
    let Value::Array(a) = v else {
        return Err("pg_rotation must be a list".into());
    };
    if a.is_empty() {
        return Err("pg_rotation is empty: name an entry or drop the key".into());
    }
    a.iter()
        .enumerate()
        .map(|(i, e)| parse_entry(i, e))
        .collect()
}

/// Each declaration names the exact broker `database` entry of one workload, and no two declarations share a role,
/// an endpoint socket or a pair of roles.
pub(super) fn check_against_workloads(
    list: &[PgRotationSpec],
    workloads: &[&Workload],
) -> Result<(), String> {
    for (i, d) in list.iter().enumerate() {
        let hit = workloads.iter().any(|w| {
            w.databases.iter().any(|e| {
                e.role == d.role
                    && e.name == d.database
                    && matches!(&e.credentials, DbCredentials::Broker { endpoint, socket, .. }
                        if *endpoint == d.broker.endpoint && *socket == d.broker.socket)
            })
        });
        if !hit {
            return Err(format!(
                "pg_rotation[{i}]: no workload has a ccsd-broker database entry for role {}, database {}, endpoint {} socket {}. A rotation declaration belongs to one entry of a workload",
                d.role,
                d.database,
                d.broker.endpoint.display(),
                d.broker.socket
            ));
        }
        for (j, o) in list.iter().enumerate().skip(i + 1) {
            let clash = |what: &str| {
                Err(format!(
                    "pg_rotation[{i}] and pg_rotation[{j}] name the same {what}"
                ))
            };
            if o.broker.path() == d.broker.path() {
                return clash("broker socket");
            }
            if o.role == d.role {
                return clash("role");
            }
            if o.path == d.path || o.admin_path == d.admin_path || o.path == d.admin_path {
                return clash("CCSD path");
            }
            let mine = [&d.group, &d.blue, &d.green, &d.rotation_admin];
            if [&o.group, &o.blue, &o.green, &o.rotation_admin]
                .iter()
                .any(|r| mine.contains(r))
            {
                return clash("Postgres role");
            }
        }
    }
    Ok(())
}

pub(super) fn is_socket(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_socket())
}

/// A listener answers on the socket now. A file left by a broker that died does not.
pub(super) fn listening(p: &Path) -> bool {
    is_socket(p) && UnixStream::connect(p).is_ok()
}

pub(super) fn state_dir(spec: &Spec) -> PathBuf {
    spec.root.join("pg-rotation")
}

/// The root's deploy lock, held until dropped. `deploy`, `stop` and `resume` take it before they read or change
/// [`state_dir`], and the session supervisor takes it while it starts a broker again, so a stop never runs between
/// a start and its record. It waits for any holder. Not re-entrant: a second call in one process blocks on the
/// first. The descriptor is close-on-exec, so no broker or supervisor this process starts holds the lock.
pub(super) fn lock_state(spec: &Spec) -> Result<fs::File, String> {
    let path = spec.root.join("pg-rotation.lock");
    let fail = |e: std::io::Error| format!("pg_rotation: cannot lock {}: {e}", path.display());
    fs::create_dir_all(&spec.root).map_err(fail)?;
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(fail)?;
    loop {
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(f);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(fail(e));
        }
    }
}

pub(super) fn ccsd_failure(d: &PgRotationSpec, step: &str, e: CcsdError) -> String {
    let paths = if d.rotation {
        format!("{} and {}", d.path, d.admin_path)
    } else {
        d.path.clone()
    };
    format!(
        "{}: CCSD at {} refused {step}: {e}. It needs the deploying UID as an --admin, and a policy that allows UID {} on {paths}",
        d.label(),
        d.ccsd_socket.display(),
        d.owner_uid,
    )
}

/// What `melt deploy plan` prints for each declaration. Reads only.
pub(crate) fn plan_lines(spec: &Spec) -> Vec<String> {
    spec.pg_rotation
        .iter()
        .map(|d| {
            let have = if listening(&d.broker.path()) {
                "a broker already listens, it is kept"
            } else {
                "starts ccsd-pg-broker in rotation mode"
            };
            format!(
                "{}: provisions rotation admin {}, group {} and logins {} and {} once through the admin broker at {}, then {have} at {}",
                d.label(),
                d.rotation_admin,
                d.group,
                d.blue,
                d.green,
                d.admin_broker.path().display(),
                d.broker.path().display()
            )
        })
        .collect()
}

/// What `melt deploy` and `melt deploy plan` refuse about the accounts a spec names, one line each, before anything is
/// changed. The deploying UID is CCSD's administrator (it binds and renews as `--admin`).
///
/// * Never root: `ccsd-ctl` refuses root as a session's principal and the broker refuses to run as root.
/// * With `accounts: separate` (ccsd ADR 0035, item 14, "Separate accounts" in `docs/design/deploy.md`): the
///   administrator's UID runs no workload and no broker, every workload (job or service) names a numeric `user:` of
///   its own, no two workloads share a UID, and a broker's UID is no workload's and no administrator's. A spec that
///   leaves one of them to the deploying UID would be the one-account model under another name.
pub(crate) fn account_refusals(spec: &Spec) -> Vec<String> {
    let admin = me();
    let mut out = Vec::new();
    for d in &spec.pg_rotation {
        for (what, uid) in [("owner_uid", d.owner_uid), ("broker_uid", d.broker_uid)] {
            if uid == 0 {
                out.push(format!(
                    "{}: {what} is root (0). CCSD refuses root as a session's principal and the broker refuses to run as root",
                    d.label()
                ));
            }
        }
    }
    for (i, d) in spec.telemetry_readers.iter().enumerate() {
        for (what, uid) in [("owner_uid", d.owner_uid), ("broker_uid", d.broker_uid)] {
            if uid == 0 {
                out.push(format!(
                    "telemetry_readers[{i}] ({}): {what} is root (0). CCSD refuses root as a session's principal and the broker refuses to run as root",
                    d.role
                ));
            }
        }
    }
    if !spec.separate_accounts {
        return out;
    }
    let mut seen: Vec<(u32, String)> = Vec::new();
    // `provider: fastenv` with `fastenv.accounts`: the account is the workload's `account`, and its `user` is a user
    // of its image, which no host account stands in for.
    let native = !spec.fastenv_accounts.is_empty();
    for (kind, w) in spec
        .jobs
        .iter()
        .map(|w| ("job", w))
        .chain(spec.services.iter().map(|w| ("service", w)))
    {
        let at = format!("{kind} {}", w.name);
        if native {
            let section = if kind == "job" { "jobs" } else { "services" };
            let Some(uid) = w.account else {
                out.push(format!(
                    "accounts: separate: {section}.{}.account is missing. On provider: fastenv each workload names the host UID of its fastenv.accounts entry, and its user is a user of its image, not a host account",
                    w.name
                ));
                continue;
            };
            if uid == 0 {
                out.push(format!(
                    "accounts: separate: {section}.{}.account is root (0)",
                    w.name
                ));
            } else if uid == admin {
                out.push(format!(
                    "accounts: separate: {section}.{}.account is UID {uid}, the deploying UID, which is CCSD's administrator. The administrator's account runs no workload",
                    w.name
                ));
            } else if let Some((_, other)) = seen.iter().find(|(u, _)| *u == uid) {
                out.push(format!(
                    "accounts: separate: {at} and {other} both name account {uid}. Each workload runs as an account of its own"
                ));
            } else {
                seen.push((uid, at));
            }
            continue;
        }
        let user = w.user.as_deref();
        // Digits and one colon only: `+5001` parses as a number and is no account name.
        let strict = user.is_some_and(|u| u.bytes().all(|b| b.is_ascii_digit() || b == b':'));
        let Some((uid, gid)) = user.filter(|_| strict).and_then(super::numeric_user) else {
            out.push(format!(
                "accounts: separate: {at} names no numeric user (uid or uid:gid). Each workload runs as an account of its own"
            ));
            continue;
        };
        // SAFETY: getgid has no preconditions.
        let admin_gid = unsafe { libc::getgid() };
        if gid == 0 || gid == admin_gid {
            out.push(format!(
                "accounts: separate: {at} runs with group {gid}, {}. A workload's group is its own",
                if gid == 0 {
                    "root's"
                } else {
                    "the deploying account's"
                }
            ));
        }
        if uid == 0 {
            out.push(format!("accounts: separate: {at} runs as root (0)"));
        } else if uid == admin {
            out.push(format!(
                "accounts: separate: {at} runs as UID {uid}, the deploying UID, which is CCSD's administrator. The administrator's account runs no workload"
            ));
        } else if let Some((_, other)) = seen.iter().find(|(u, _)| *u == uid) {
            out.push(format!(
                "accounts: separate: {at} and {other} both run as UID {uid}. Each workload runs as an account of its own"
            ));
        } else {
            seen.push((uid, at));
        }
    }
    for d in &spec.pg_rotation {
        if d.owner_uid == admin {
            out.push(format!(
                "accounts: separate: pg_rotation {}: owner_uid is the deploying UID {admin}, which is CCSD's administrator. Name the workload's own UID",
                d.role
            ));
        }
        if d.broker_uid == admin {
            out.push(format!(
                "accounts: separate: pg_rotation {}: broker_uid is the deploying UID {admin}, which is CCSD's administrator. Name an account of the broker's own",
                d.role
            ));
        }
        if d.broker_uid == d.owner_uid {
            out.push(format!(
                "accounts: separate: pg_rotation {}: broker_uid and owner_uid are both {}. The broker and the workload are two accounts",
                d.role, d.owner_uid
            ));
        }
        if let Some((_, at)) = seen.iter().find(|(u, _)| *u == d.broker_uid) {
            out.push(format!(
                "accounts: separate: pg_rotation {}: broker_uid {} is the account of {at}. A broker's account runs no workload",
                d.role, d.broker_uid
            ));
        }
    }
    if native {
        out.extend(native_account_refusals(spec));
    }
    for (i, d) in spec.telemetry_readers.iter().enumerate() {
        let at = format!("accounts: separate: telemetry_readers[{i}] ({})", d.role);
        if d.owner_uid == admin {
            out.push(format!(
                "{at}: owner_uid is the deploying UID {admin}, which is CCSD's administrator. Name the operator's own UID"
            ));
        }
        if d.broker_uid == admin {
            out.push(format!(
                "{at}: broker_uid is the deploying UID {admin}, which is CCSD's administrator. Name an account of the broker's own"
            ));
        }
        if d.broker_uid == d.owner_uid {
            out.push(format!(
                "{at}: broker_uid and owner_uid are both {}. The broker and the operator are two accounts",
                d.owner_uid
            ));
        }
        if let Some((_, w)) = seen.iter().find(|(u, _)| *u == d.broker_uid) {
            out.push(format!(
                "{at}: broker_uid {} is the account of {w}. A broker's account runs no workload",
                d.broker_uid
            ));
        }
    }
    out
}

/// The account rules of `fastenv.accounts` that need the workloads' accounts: a `pg_rotation` entry's `owner_uid` is
/// the account of the workload whose database entry it rotates, because the broker reads the job's host UID, which
/// is now its account's, as the session's owner. And every account serves a workload.
fn native_account_refusals(spec: &Spec) -> Vec<String> {
    let mut out = Vec::new();
    for d in &spec.pg_rotation {
        for w in spec.jobs.iter().chain(&spec.services) {
            let hit = w.databases.iter().any(|e| {
                e.role == d.role
                    && e.name == d.database
                    && matches!(&e.credentials, DbCredentials::Broker { endpoint, socket, .. }
                        if *endpoint == d.broker.endpoint && *socket == d.broker.socket)
            });
            if hit && w.account.is_some_and(|a| a != d.owner_uid) {
                out.push(format!(
                    "accounts: separate: pg_rotation {}: owner_uid {} is not the account of {} ({}), whose database entry it rotates. The broker reads the job's host UID, its account's, as the session's owner",
                    d.role,
                    d.owner_uid,
                    w.name,
                    w.account.unwrap_or_default()
                ));
            }
        }
    }
    for (i, a) in spec.fastenv_accounts.iter().enumerate() {
        if !spec
            .jobs
            .iter()
            .chain(&spec.services)
            .any(|w| w.account == Some(a.uid))
        {
            out.push(format!(
                "accounts: separate: fastenv.accounts[{i}] (UID {}) serves no workload. Name it in the account of the workload it runs, or remove it",
                a.uid
            ));
        }
    }
    out
}

/// The sockets the declarations will listen on, which a plan must not call missing.
pub(crate) fn declared_sockets(spec: &Spec) -> Vec<PathBuf> {
    spec.brokers().map(|d| d.broker.path()).collect()
}

/// Provisions and starts every declaration. `Ok` lines say what happened. An `Err` names the declaration and the
/// refusal. Runs before the workloads' own broker checks, because the broker it starts is what they look for. A
/// spec with no `pg_rotation:` returns at once and touches nothing.
pub(crate) fn ensure(spec: &Spec) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    // Taken once, before the first change under the state directory, and held for every declaration after it.
    let mut lock = None;
    for d in &spec.pg_rotation {
        lines.push(provision(d)?);
        if lock.is_none() {
            lock = Some(lock_state(spec)?);
        }
        // A supervisor that runs would start the broker again behind this call, so it ends first.
        super::pg_session::stop_supervisor(spec, d);
        lines.push(start_broker(spec, d)?);
        lines.extend(super::pg_session::ensure_supervisor(spec, d, false)?);
    }
    Ok(lines)
}

pub(super) fn admin_connection(d: &PgRotationSpec) -> Result<Connection, String> {
    let p = d.admin_broker.path();
    if !is_socket(&p) {
        return Err(format!(
            "{}: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for the administrator {} on database {} first, because provisioning reaches Postgres only through it",
            d.label(),
            p.display(),
            d.admin_role,
            d.database
        ));
    }
    open_pinned(&ConnectOptions {
        host: d.admin_broker.endpoint.display().to_string(),
        port: d.admin_broker.socket,
        user: d.admin_role.clone(),
        password: melt_core::Redacted::new(String::new()),
        database: d.database.clone(),
        timeout: Some(PG_TIMEOUT),
        statement_timeout: None,
    })
    .map_err(|e| {
        let e = e.to_string();
        if e.contains(UPSTREAM_UNREACHABLE) {
            return database_not_running(d, &p);
        }
        format!(
            "{}: cannot log in as {} through its broker at {}: {e}",
            d.label(),
            d.admin_role,
            p.display()
        )
    })
}

/// What `ccsd-pg-broker` answers when it cannot connect to its upstream (`ccsd/crates/core/src/pg_broker.rs`,
/// `open_upstream`). Only `src/cred.rs` uses `ccsd-core`, so `tests/deploy_redeploy_after_stop.rs` holds the two
/// together against the shipped broker.
const UPSTREAM_UNREACHABLE: &str = "ccsd broker: upstream unreachable";

/// The refusal when the database itself is not there. Provisioning runs before `melt deploy` starts any service, so a
/// spec that holds the database cannot start it first. The message names the step that does
/// (`docs/design/deploy.md`, "Redeploy after stop").
fn database_not_running(d: &PgRotationSpec, broker: &Path) -> String {
    format!(
        "{}: the administrator's broker at {} cannot reach its Postgres (this entry's upstream is {}). The database is most likely not running, as after melt deploy stop or on a new host: pg_rotation and telemetry_readers provision before melt deploy starts any service. Run the database-alone step first: melt deploy a spec with only the database service and its setup jobs (deploy/database.yaml from melt new). Then give the broker a new session if its own has ended, and run melt deploy on this spec again. If the database does run, check the broker's --upstream. See melt/docs/design/deploy.md, \"Redeploy after stop\"",
        d.label(),
        broker.display(),
        d.upstream
    )
}

/// The one setting every admin session of this module makes first (ccsd ADR 0014, "Search path"). The application
/// that owns the database can put a schema ahead of `pg_catalog` with `ALTER DATABASE ... SET search_path`, or
/// `ALTER ROLE`, and plant a view or a function there that a statement of the ceremony would resolve to instead
/// of the catalog's: `pg_roles`, `pg_tables`, `format`, an operator, a type. `search_path = pg_catalog` set by
/// the session outranks both, and the statements name every other object with a schema (`public.%I`).
const PIN_SEARCH_PATH: &str = "set search_path = pg_catalog";

/// Logs in and pins the name lookup before any statement runs.
fn open_pinned(opts: &ConnectOptions) -> Result<Connection, melt_pg::PgError> {
    let mut c = Connection::connect(opts)?;
    c.batch_execute(PIN_SEARCH_PATH)?;
    Ok(c)
}

/// Which of the four roles of the declaration the database already holds.
fn roles_present(admin: &mut Connection, d: &PgRotationSpec) -> Result<Vec<String>, String> {
    let names = [&d.rotation_admin, &d.group, &d.blue, &d.green];
    let rows = admin
        .query(
            "select rolname from pg_roles where rolname in ($1, $2, $3, $4)",
            &[
                Some(names[0].as_str()),
                Some(names[1].as_str()),
                Some(names[2].as_str()),
                Some(names[3].as_str()),
            ],
        )
        .map_err(|e| format!("{}: cannot read pg_roles: {e}", d.label()))?;
    Ok(rows
        .rows
        .iter()
        .filter_map(|r| r.first().cloned().flatten())
        .collect())
}

fn q(d: &PgRotationSpec, name: &str) -> Result<String, String> {
    quote_ident(name).map_err(|_| format!("{}: {name} holds a NUL", d.label()))
}

fn lit(d: &PgRotationSpec, s: &str) -> Result<String, String> {
    quote_literal(s).map_err(|_| format!("{}: a value holds a NUL", d.label()))
}

/// The statements of the ceremony in one batch, so Postgres makes all of it or none. Passwords arrive as verifiers.
fn ceremony_sql(
    d: &PgRotationSpec,
    admin_verifier: &str,
    blue_verifier: &str,
) -> Result<String, String> {
    let (adm, grp, blue, green) = (
        q(d, &d.rotation_admin)?,
        q(d, &d.group)?,
        q(d, &d.blue)?,
        q(d, &d.green)?,
    );
    let mut sql = format!(
        "create role {adm} login createrole password {};",
        lit(d, admin_verifier)?
    );
    sql.push_str(&format!("create role {grp} nologin"));
    if !d.member_of.is_empty() {
        let m: Result<Vec<String>, String> = d.member_of.iter().map(|r| q(d, r)).collect();
        sql.push_str(&format!(" in role {}", m?.join(", ")));
    }
    sql.push(';');
    sql.push_str(&format!(
        "create role {blue} login password {} in role {grp};",
        lit(d, blue_verifier)?
    ));
    sql.push_str(&format!("create role {green} nologin in role {grp};"));
    sql.push_str(&format!(
        "grant {blue}, {green}, {grp} to {adm} with admin option;"
    ));
    sql.push_str(&format!(
        "comment on role {blue} is 'ccsd v1 active';grant connect on database {} to {grp};",
        q(d, &d.database)?
    ));
    if let Some(g) = &d.grant_tables {
        let list = |names: &[String]| -> Result<String, String> {
            if names.is_empty() {
                return Ok("array[]::text[]".into());
            }
            let l: Result<Vec<String>, String> = names.iter().map(|n| lit(d, n)).collect();
            Ok(format!("array[{}]", l?.join(", ")))
        };
        let group = lit(d, &d.group)?;
        sql.push_str(&format!(
            "do $$ declare t text; begin \
             for t in select tablename from pg_tables where schemaname = 'public' and tablename <> all ({}) loop \
             execute format('grant select, insert, update, delete on public.%I to %I', t, {group}); end loop; \
             for t in select sequencename from pg_sequences where schemaname = 'public' and sequencename <> all ({}) loop \
             execute format('grant usage, select on sequence public.%I to %I', t, {group}); end loop; end $$;",
            list(&g.except_tables)?,
            list(&g.except_sequences)?,
        ));
    }
    Ok(sql)
}

/// Make the administrator, the group and the pair, and put the first password and the administrator's in CCSD. A
/// deploy that finds all four roles changes nothing: a rotation moves the passwords, and a deploy never resets one.
fn provision(d: &PgRotationSpec) -> Result<String, String> {
    let mut admin = admin_connection(d)?;
    let names = [&d.rotation_admin, &d.group, &d.blue, &d.green];
    let present = roles_present(&mut admin, d)?;
    if present.len() == names.len() {
        return Ok(format!(
            "{}: roles {}, {}, {} and {} exist, so nothing was provisioned and no password changed",
            d.label(),
            d.rotation_admin,
            d.group,
            d.blue,
            d.green
        ));
    }
    if !present.is_empty() {
        let missing: Vec<&str> = names
            .iter()
            .filter(|n| !present.contains(n))
            .map(|n| n.as_str())
            .collect();
        return Err(format!(
            "{}: part of the role set exists ({}) and part is missing ({}). Drop the part or make the rest by hand, because a deploy does not guess which password the survivors hold",
            d.label(),
            present.join(", "),
            missing.join(", ")
        ));
    }
    let random = || {
        random_password()
            .map(Zeroizing::new)
            .map_err(|e| format!("no randomness: {e}"))
    };
    let (blue_pw, admin_pw) = (random()?, random()?);
    // CCSD first. A failure after this leaves an unused version of an entry, and a rerun imports the next.
    let connect = || {
        CcsdClient::connect(&d.ccsd_socket, CCSD_TIMEOUT).map_err(|e| {
            format!(
                "{}: cannot reach the CCSD daemon at {}: {e}",
                d.label(),
                d.ccsd_socket.display()
            )
        })
    };
    let mut ccsd = connect()?;
    match ccsd.vault_init() {
        Ok(()) => {}
        // The client drops its connection after a refusal, so the imports go on a new one.
        Err(e) if e.is_vault_exists() => ccsd = connect()?,
        Err(e) => return Err(ccsd_failure(d, "the vault init", e)),
    }
    let login = Zeroizing::new(format!("{}:{}", d.blue, blue_pw.as_str()));
    ccsd.vault_import(d.owner_uid, &d.path, TIER, &d.provider, login.as_bytes())
        .map_err(|e| ccsd_failure(d, &format!("the import of {}", d.path), e))?;
    ccsd.vault_import(
        d.owner_uid,
        &d.admin_path,
        TIER,
        &d.provider,
        admin_pw.as_bytes(),
    )
    .map_err(|e| ccsd_failure(d, &format!("the import of {}", d.admin_path), e))?;
    let sql = Zeroizing::new(ceremony_sql(
        d,
        &melt_pg::scram_verifier(&admin_pw),
        &melt_pg::scram_verifier(&blue_pw),
    )?);
    admin
        .batch_execute(&sql)
        .map_err(|e| format!("{}: provisioning the roles failed: {e}", d.label()))?;
    Ok(format!(
        "{}: provisioned rotation admin {}, group {} and logins {} (active) and {}, and stored {} and {} in CCSD",
        d.label(), d.rotation_admin, d.group, d.blue, d.green, d.path, d.admin_path
    ))
}

fn digest_of(tag: &str) -> [u8; 32] {
    Sha256::digest(tag.as_bytes()).into()
}

pub(super) fn pid_file(spec: &Spec, d: &PgRotationSpec) -> PathBuf {
    state_dir(spec).join(format!("{}.pid", d.role))
}

fn log_file(spec: &Spec, d: &PgRotationSpec) -> PathBuf {
    state_dir(spec).join(format!("{}.log", d.role))
}

/// The program that is the broker of `d`, and the words before the broker's own arguments: the entry's `broker_bin`
/// with none, else the running `melt` program with [`BROKER_WORDS`].
fn broker_program(d: &PgRotationSpec) -> Result<(PathBuf, &'static [&'static str]), String> {
    match &d.broker_bin {
        Some(p) => Ok((p.clone(), &[])),
        None => crate::dev_run::own_binary()
            .map(|melt| (melt, &BROKER_WORDS[..]))
            .map_err(|e| format!("{}: {e}", d.label())),
    }
}

pub(super) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Start the broker in rotation mode under a session this process binds as a CCSD administrator.
pub(super) fn start_broker(spec: &Spec, d: &PgRotationSpec) -> Result<String, String> {
    let sock = d.broker.path();
    if listening(&sock) {
        return Ok(format!(
            "{}: a broker already listens at {}, so none was started",
            d.label(),
            sock.display()
        ));
    }
    if is_socket(&sock) {
        // A broker that died leaves its socket. Nothing answers on it.
        fs::remove_file(&sock).map_err(|e| {
            format!(
                "{}: cannot remove the stale socket {}: {e}",
                d.label(),
                sock.display()
            )
        })?;
    }
    let child = launch(spec, d, false)?;
    // Detached: the broker is its own process, and nothing here waits on it.
    drop(child);
    if !d.rotation {
        return Ok(format!(
            "{}: started ccsd-pg-broker at {} for UID {}",
            d.label(),
            sock.display(),
            d.owner_uid
        ));
    }
    Ok(format!(
        "{}: started ccsd-pg-broker in rotation mode at {} (pair {} and {}, group {})",
        d.label(),
        sock.display(),
        d.blue,
        d.green,
        d.group
    ))
}

/// The tag a role's service ID and digest derive from.
fn tag_of(d: &PgRotationSpec) -> String {
    if d.rotation {
        format!("melt-pg-rotation:{}", d.role)
    } else {
        format!("melt-telemetry-reader:{}", d.role)
    }
}

/// The service ID and digest a role's session is bound with, which a renewal presents again.
pub(super) fn binding_of(d: &PgRotationSpec) -> ([u8; 16], [u8; 32]) {
    let tag = tag_of(d);
    let mut service_id = [0u8; 16];
    service_id.copy_from_slice(&digest_of(&tag)[..16]);
    (service_id, digest_of(&tag))
}

/// The file that records the session the running broker was started with: `<session hex> <incarnation hex>`.
pub(super) fn session_file(spec: &Spec, d: &PgRotationSpec) -> PathBuf {
    state_dir(spec).join(format!("{}.session", d.role))
}

/// Bind a new CCSD session as an administrator and start the broker on it, with its socket free. Waits until the
/// broker listens. With `replace` the broker that runs is ended after the bind succeeds, so a refused bind leaves it
/// alone. The caller owns the returned child. The session and its incarnation are recorded for the
/// supervisor that renews it.
pub(super) fn launch(
    spec: &Spec,
    d: &PgRotationSpec,
    replace: bool,
) -> Result<std::process::Child, String> {
    let sock = d.broker.path();
    let dir = state_dir(spec);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {}: {e}", d.label(), dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {}: {e}", d.label(), dir.display()))?;

    let mut incarnation = [0u8; 16];
    getrandom::fill(&mut incarnation).map_err(|e| format!("no randomness: {e}"))?;
    let (service_id, digest) = binding_of(d);
    let mut ccsd = CcsdClient::connect(&d.ccsd_socket, CCSD_TIMEOUT).map_err(|e| {
        format!(
            "{}: cannot reach the CCSD daemon at {}: {e}",
            d.label(),
            d.ccsd_socket.display()
        )
    })?;
    let session = ccsd
        .operator_session_bind(
            d.owner_uid,
            service_id,
            incarnation,
            digest,
            &d.path,
            TIER,
            SESSION_SECS,
            std::slice::from_ref(&d.scope),
            &d.upstream,
        )
        .map_err(|e| ccsd_failure(d, "the session bind", e))?;

    if replace {
        kill_broker(spec, d);
        if is_socket(&sock) && !listening(&sock) {
            let _ = fs::remove_file(&sock);
        }
    }
    // A host restart can take the endpoint directory with it.
    fs::create_dir_all(&d.broker.endpoint).map_err(|e| {
        format!(
            "{}: cannot make the endpoint directory {}: {e}",
            d.label(),
            d.broker.endpoint.display()
        )
    })?;
    let record = format!("{} {}\n", hex(&session), hex(&incarnation));
    let sf = session_file(spec, d);
    fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&sf)
        .and_then(|mut f| f.write_all(record.as_bytes()))
        .map_err(|e| format!("{}: {}: {e}", d.label(), sf.display()))?;

    let log = log_file(spec, d);
    let stderr = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&log)
        .map_err(|e| format!("{}: {}: {e}", d.label(), log.display()))?;
    let (program, words) = broker_program(d)?;
    let mut cmd = Command::new(&program);
    cmd.args(words)
        .arg("--core-socket")
        .arg(&d.ccsd_socket)
        .args(["--broker-uid", &d.broker_uid.to_string()])
        .args(["--session-id", &hex(&session)])
        .args(["--incarnation-id", &hex(&incarnation)])
        .arg("--socket-dir")
        .arg(&d.broker.endpoint)
        .args(["--socket-number", &d.broker.socket.to_string()])
        .args(["--upstream", &d.upstream])
        .args(["--path", &d.path, "--database", &d.database])
        .args(["--role", &d.role, "--scope", &d.scope]);
    if d.rotation {
        cmd.args(["--rotation-admin-path", &d.admin_path])
            .args(["--rotation-admin-role", &d.rotation_admin])
            .args(["--rotation-admin-owner-uid", &d.owner_uid.to_string()])
            .args(["--rotation-group", &d.group])
            .args(["--rotation-blue", &d.blue])
            .args(["--rotation-green", &d.green]);
    }
    cmd.env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        // Its own process group, so it outlives this deploy and a signal to the deploy does not reach it.
        .process_group(0);
    let separate = d.broker_uid != me();
    if separate {
        // A broker under its own account (ccsd ADR 0035, item 14). Starting a process as another UID needs
        // `CAP_SETUID` and `CAP_SETGID`, which the deploying account holds or the start fails and names them.
        let gid = primary_gid(d.broker_uid).ok_or_else(|| {
            format!(
                "{}: broker_uid {} has no account on this host",
                d.label(),
                d.broker_uid
            )
        })?;
        // The endpoint directory is the broker's own: the deploying UID cannot give it away (no `CAP_CHOWN`), so the
        // operator makes it, owned by `broker_uid`, before the first deploy.
        match fs::metadata(&d.broker.endpoint) {
            Ok(m) if m.uid() == d.broker_uid => {}
            Ok(m) => {
                return Err(format!(
                    "{}: the endpoint directory {} is owned by UID {}, and the broker runs as UID {}. Make it the broker's own before the deploy",
                    d.label(),
                    d.broker.endpoint.display(),
                    m.uid(),
                    d.broker_uid
                ))
            }
            Err(e) => {
                return Err(format!(
                    "{}: the endpoint directory {} cannot be read ({e}). The operator makes it before the deploy, owned by UID {}, the broker's account",
                    d.label(),
                    d.broker.endpoint.display(),
                    d.broker_uid
                ))
            }
        }
        let uid = d.broker_uid;
        // SAFETY: the closure runs in the forked child before exec and calls only async-signal-safe system calls.
        unsafe {
            cmd.pre_exec(move || become_account(uid, gid));
        }
    }
    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "{}: cannot start {}: {e}. Name its path with broker_bin{}",
            d.label(),
            program.display(),
            if separate {
                ". Running the broker as UID {} needs CAP_SETUID and CAP_SETGID on the deploying account"
                    .replace("{}", &d.broker_uid.to_string())
            } else {
                String::new()
            }
        )
    })?;
    let mut pid = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(pid_file(spec, d))
        .map_err(|e| format!("{}: pid file: {e}", d.label()))?;
    let _ = writeln!(pid, "{}", child.id());
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "{}: the broker exited ({status}): {}",
                d.label(),
                fs::read_to_string(&log).unwrap_or_default().trim()
            ));
        }
        if fs::read_to_string(&log).is_ok_and(|t| t.contains("listening on")) && is_socket(&sock) {
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "{}: the broker did not listen at {} within {}s: {}",
                d.label(),
                sock.display(),
                READY_TIMEOUT.as_secs(),
                fs::read_to_string(&log).unwrap_or_default().trim()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(child)
}

/// Whether the command line `args` starts as a broker's: the `melt` program with [`BROKER_WORDS`], the entry's
/// `broker_bin`, or CCSD's own program, which an older `melt` started. A zombie's command line is empty, so it is none.
fn is_broker(args: &[&[u8]], broker_bin: Option<&Path>) -> bool {
    let Some((program, rest)) = args.split_first() else {
        return false;
    };
    program.ends_with(BROKER_PROGRAM.as_bytes())
        || broker_bin.is_some_and(|p| *program == p.as_os_str().as_bytes())
        || rest.starts_with(&BROKER_WORDS.map(str::as_bytes))
}

/// The pid of the running broker this deploy started for `d`: the broker program, started with the session the
/// deploy state records. After a reboot the recorded pid may be any process, another declaration's broker included.
pub(super) fn broker_pid(spec: &Spec, d: &PgRotationSpec) -> Option<i32> {
    let pid = fs::read_to_string(pid_file(spec, d))
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok())
        .filter(|p| *p > 1)?;
    let record = fs::read_to_string(session_file(spec, d)).ok()?;
    let session = record.split_whitespace().next()?.as_bytes();
    let cmd = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let args: Vec<&[u8]> = cmd.split(|b| *b == 0).collect();
    (is_broker(&args, d.broker_bin.as_deref())
        && args
            .windows(2)
            .any(|w| w[0] == b"--session-id" && w[1] == session))
    .then_some(pid)
}

/// End the broker this deploy started, if one runs, and wait until it is gone so its socket can be reused.
pub(super) fn kill_broker(spec: &Spec, d: &PgRotationSpec) -> Option<i32> {
    let file = pid_file(spec, d);
    let pid = broker_pid(spec, d)?;
    // The pid is of a process whose command line is this broker's, read just above.
    if end_process(pid) {
        let _ = fs::remove_file(&file);
    }
    Some(pid)
}

/// Whether `pid` runs. A reaped process has no /proc entry, and a zombie has an empty command line.
pub(super) fn runs(pid: i32) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| !c.is_empty())
}

/// `SIGTERM`, then `SIGKILL` after 10 seconds, to a process the caller has identified. True when it is gone.
pub(super) fn end_process(pid: i32) -> bool {
    for (signal, wait) in [(libc::SIGTERM, 10), (libc::SIGKILL, 5)] {
        // SAFETY: kill on a pid the caller read from its record and checked by its command line.
        unsafe { libc::kill(pid, signal) };
        let deadline = Instant::now() + Duration::from_secs(wait);
        while runs(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !runs(pid) {
            return true;
        }
    }
    false
}

/// What `melt deploy status` prints for each declaration: whether the broker's CCSD session is kept alive, and the
/// failure by name when it is not.
pub(crate) fn status(spec: &Spec) -> Vec<String> {
    spec.brokers()
        .map(|d| super::pg_session::status_line(spec, d))
        .collect()
}

/// `melt deploy resume`: melt's startup path after a host restart. Starts the session supervisor of each declaration
/// again from the deploy state, and the supervisor starts the broker. Nothing is provisioned or deployed. The code
/// is 1 when a supervisor could not be started, and 2 while a `melt deploy stop` runs. `disabled` is the defeat run's switch, [`NO_RESUME`].
pub(crate) fn resume(spec: &Spec, disabled: bool) -> (i32, Vec<String>) {
    if disabled {
        return (
            1,
            vec![format!(
                "pg_rotation: the restart path is disabled by {NO_RESUME}, so nothing was resumed"
            )],
        );
    }
    if spec.brokers().next().is_none() {
        return (
            0,
            vec![
                "the spec declares no pg_rotation or telemetry_readers, so nothing was resumed"
                    .into(),
            ],
        );
    }
    match super::unless_stopping(spec, "melt deploy resume", || resume_held(spec)) {
        Ok(r) => (r.code, r.lines),
        Err(e) => (1, vec![format!("error: {e}")]),
    }
}

fn resume_held(spec: &Spec) -> Result<super::Report, String> {
    let _lock = lock_state(spec)?;
    let mut code = 0;
    let mut lines = Vec::new();
    for d in spec.brokers() {
        match super::pg_session::resume(spec, d) {
            Ok(l) => lines.extend(l),
            Err(e) => {
                code = 1;
                lines.push(format!("error: {e}"));
            }
        }
    }
    Ok(super::Report { code, lines })
}

/// `melt deploy stop`: end each broker this deploy started, found by its pid file and checked by its command line,
/// and its session supervisor. A process that survives is the error, and the records of that entry stay.
pub(crate) fn stop(spec: &Spec) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut left = Vec::new();
    if spec.brokers().next().is_none() {
        return Ok(out);
    }
    let _lock = lock_state(spec)?;
    for d in spec.brokers() {
        // The supervisor first, or it would start the broker again.
        let supervisor = super::pg_session::stop_supervisor(spec, d);
        let broker = kill_broker(spec, d);
        let mut gone = true;
        for (what, pid) in [("session supervisor", supervisor), ("broker", broker)] {
            match pid {
                Some(pid) if runs(pid) => {
                    gone = false;
                    left.push(format!(
                        "{}: the {what} (pid {pid}) still runs after SIGKILL",
                        d.label()
                    ));
                }
                Some(pid) => out.push(format!("{}: stopped the {what} (pid {pid})", d.label())),
                None => {}
            }
        }
        if gone {
            super::pg_session::forget(spec, d);
        }
    }
    if left.is_empty() {
        Ok(out)
    } else {
        Err(left.join(". "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A spec with one job whose `database` entry is the one a declaration names. No path here exists.
    fn spec_text(extra: &str) -> String {
        spec_text_for("app_rw", "appdb", extra)
    }

    fn spec_text_for(role: &str, db: &str, extra: &str) -> String {
        format!(
            "release: r1\nruntime: {{root: /nonexistent/pgrot-unit, cgroup: /sys/fs/cgroup/x}}\njobs:\n  - name: j\n    image: a@sha256:{d}\n    database: {{role: {role}, name: {db}, endpoint: /nonexistent/pgrot-app, socket: 6571}}\nservices:\n  - name: s\n    image: b@sha256:{d}\n    health: {{kind: tcp, port: 8080, deadline_secs: 5}}\n{extra}",
            d = "0".repeat(64),
            role = role,
            db = db
        )
    }

    const ENTRY: &str = "pg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {endpoint: /nonexistent/pgrot-app, socket: 6571}\n    admin: {role: postgres, endpoint: /nonexistent/pgrot-adm, socket: 6571}\n    ccsd_socket: /nonexistent/pgrot-ccsd.sock\n    upstream: '127.0.0.1:6570'\n";

    /// A running broker is known as the `melt` program, as the entry's `broker_bin`, and by the name an older `melt`
    /// started it under.
    #[test]
    fn a_broker_is_known_by_its_leading_words_its_broker_bin_or_its_old_name() {
        let known = |line: &str, bin: Option<&str>| {
            let args: Vec<&[u8]> = line.split(' ').map(str::as_bytes).collect();
            super::is_broker(&args, bin.map(std::path::Path::new))
        };
        let own = "/opt/melt cred --no-settings pg-broker --core-socket /s";
        assert!(known(own, None));
        assert!(known("/opt/ccsd-pg-broker --core-socket /s", None));
        assert!(known("ccsd-pg-broker --core-socket /s", None));
        assert!(known(
            "/opt/my-broker --core-socket /s",
            Some("/opt/my-broker")
        ));
        for other in [
            "",
            "/opt/my-broker --core-socket /s",
            "/opt/melt cred pg-broker --core-socket /s",
            "/opt/melt cred --no-settings core --socket /s",
            "/opt/melt deploy pg-supervise /spec app_rw",
        ] {
            assert!(!known(other, None), "{other}");
            assert!(!known(other, Some("/opt/another")), "{other}");
        }
    }

    #[test]
    fn a_declaration_parses_with_names_derived_from_the_role() {
        let spec = Spec::parse(&spec_text(ENTRY)).unwrap();
        let [d] = spec.pg_rotation.as_slice() else {
            panic!("one declaration")
        };
        assert_eq!(
            (d.group.as_str(), d.blue.as_str(), d.green.as_str()),
            ("app_rw_grp", "app_rw_blue", "app_rw_green")
        );
        assert_eq!(d.rotation_admin, "app_rw_rotadm");
        assert_eq!(d.path, "/melt/db/app_rw");
        assert_eq!(d.admin_path, "/melt/db/app_rw-rotation-admin");
        assert_eq!(d.provider, "melt-pg");
        assert_eq!(d.scope, "connect");
    }

    #[test]
    fn a_spec_without_the_declaration_has_none_and_ensure_touches_nothing() {
        let spec = Spec::parse(&spec_text("")).unwrap();
        assert!(spec.pg_rotation.is_empty());
        assert_eq!(ensure(&spec), Ok(Vec::new()));
        assert!(plan_lines(&spec).is_empty());
        assert_eq!(stop(&spec), Ok(Vec::new()));
        assert!(!state_dir(&spec).exists());
    }

    #[test]
    fn a_declaration_that_fits_no_workload_entry_or_is_malformed_is_refused_by_name() {
        let refused = |entry: &str| Spec::parse(&spec_text(entry)).unwrap_err();
        let e = refused(&ENTRY.replace("role: app_rw\n    database", "role: other\n    database"));
        assert!(
            e.contains("no workload has a ccsd-broker database entry for role other"),
            "{e}"
        );
        let e = refused(&ENTRY.replace("socket: 6571}\n    admin", "socket: 6572}\n    admin"));
        assert!(e.contains("pg_rotation[0]: no workload"), "{e}");
        let e = refused(&format!("{ENTRY}    password: hunter2\n"));
        assert!(e.contains("unknown field password"), "{e}");
        let e = refused(&ENTRY.replace("    ccsd_socket: /nonexistent/pgrot-ccsd.sock\n", ""));
        assert!(e.contains("ccsd_socket is required"), "{e}");
        let e = refused(&format!("{ENTRY}    blue: same\n    green: same\n"));
        assert!(e.contains("four roles"), "{e}");
        let e = refused(&ENTRY.replace(
            "endpoint: /nonexistent/pgrot-adm",
            "endpoint: /nonexistent/pgrot-app",
        ));
        assert!(e.contains("one socket"), "{e}");
        let e = refused(&format!("{ENTRY}    blue: 'Bad;Role'\n"));
        assert!(e.contains("blue"), "{e}");
        let e = refused("pg_rotation: []\n");
        assert!(e.contains("pg_rotation is empty"), "{e}");
    }

    /// A spec with `accounts: separate`, a job and a service each under the numeric user named, and one declaration.
    fn separate(job: &str, service: &str, owner: u32, broker: u32) -> Spec {
        let text = format!(
            "release: r1\naccounts: separate\nruntime: {{root: /nonexistent/pgrot-unit, cgroup: /sys/fs/cgroup/x}}\njobs:\n  - name: j\n    image: a@sha256:{d}\n    user: '{job}'\n    database: {{role: app_rw, name: appdb, endpoint: /nonexistent/pgrot-app, socket: 6571}}\nservices:\n  - name: s\n    image: b@sha256:{d}\n    user: '{service}'\n    health: {{kind: tcp, port: 8080, deadline_secs: 5}}\n{ENTRY}    owner_uid: {owner}\n    broker_uid: {broker}\n",
            d = "0".repeat(64)
        );
        Spec::parse(&text).unwrap()
    }

    /// Separate accounts (ccsd ADR 0035, item 14): the spec names an account per workload and per broker, and the
    /// deploying UID, which is CCSD's administrator, runs none of them.
    #[test]
    fn separate_accounts_refuse_a_spec_that_leaves_a_workload_or_a_broker_to_the_administrator() {
        let admin = me();
        // The control: three accounts and none is the administrator's.
        let good = separate("5001:5001", "5002:5002", 5001, 5003);
        assert_eq!(account_refusals(&good), Vec::<String>::new());
        let (d, root) = (&good.pg_rotation[0], 0);
        assert_eq!((d.owner_uid, d.broker_uid, root), (5001, 5003, 0));
        // Every workload's launch asks the runtime for its own account, as the numeric user named.
        for w in good.jobs.iter().chain(&good.services) {
            let s = w
                .service_spec(Path::new("/nonexistent/pgrot-unit"))
                .unwrap();
            assert!(s.own_account, "{}", w.name);
            assert_eq!(s.user, w.user);
        }
        let refused = |spec: &Spec, want: &str| {
            let got = account_refusals(spec);
            assert!(got.iter().any(|l| l.contains(want)), "{want}: {got:?}");
        };
        // A workload on the administrator's UID is the one-account model under another name.
        refused(
            &separate(&format!("{admin}:{admin}"), "5002:5002", 5001, 5003),
            "the deploying UID, which is CCSD's administrator",
        );
        refused(
            &separate("5001:5001", &admin.to_string(), 5001, 5003),
            "The administrator's account runs no workload",
        );
        // Two workloads on one UID.
        refused(
            &separate("5001:5001", "5001:5009", 5001, 5003),
            "both run as UID 5001",
        );
        // A workload with no numeric user.
        refused(
            &separate("app", "5002:5002", 5001, 5003),
            "names no numeric user",
        );
        // A broker or an owner on the administrator's UID, a broker on its workload's UID, one UID for both.
        refused(
            &separate("5001:5001", "5002:5002", 5001, admin),
            "broker_uid is the deploying UID",
        );
        refused(
            &separate("5001:5001", "5002:5002", admin, 5003),
            "owner_uid is the deploying UID",
        );
        refused(
            &separate("5001:5001", "5002:5002", 5001, 5001),
            "broker_uid and owner_uid are both 5001",
        );
        refused(
            &separate("5001:5001", "5002:5002", 5001, 5002),
            "A broker's account runs no workload",
        );
        // A group of root's or of the administrator's, and a name that only parses as a number.
        refused(
            &separate("5001:0", "5002:5002", 5001, 5003),
            "runs with group 0, root's",
        );
        // SAFETY: getgid has no preconditions.
        let admin_gid = unsafe { libc::getgid() };
        refused(
            &separate(&format!("5001:{admin_gid}"), "5002:5002", 5001, 5003),
            "the deploying account's",
        );
        refused(
            &separate("+5001", "5002:5002", 5001, 5003),
            "names no numeric user",
        );
        // Root is refused in either model.
        refused(
            &separate("5001:5001", "5002:5002", 0, 5003),
            "owner_uid is root",
        );
        let one = Spec::parse(&spec_text(&format!("{ENTRY}    broker_uid: 0\n"))).unwrap();
        refused(&one, "broker_uid is root");
        // Both sides see the refusals: deploy and plan change nothing.
        let root = std::env::temp_dir().join(format!("pgrot-refused-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut spec = separate(&format!("{admin}:{admin}"), "5002:5002", 5001, 5003);
        spec.root = root.clone();
        let deployed = super::super::deploy(&spec).unwrap();
        let planned = super::super::plan::plan(&spec).unwrap();
        for report in [deployed, planned] {
            assert_eq!(report.code, 2, "{:?}", report.lines);
            assert!(
                report
                    .lines
                    .iter()
                    .any(|l| l.starts_with("refused: accounts: separate: job j runs as UID")),
                "{:?}",
                report.lines
            );
            assert_eq!(report.lines.last().unwrap(), "nothing was changed");
        }
        assert!(!state_dir(&spec).exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// Defeat run: the one-account model, the default, accepts the spec the test above
    /// refuses. A check that always refused, or never ran, fails one of the two.
    #[test]
    fn defeat_run_the_one_account_model_leaves_the_administrators_uid_to_every_workload() {
        let admin = me();
        let text = format!(
            "release: r1\nruntime: {{root: /nonexistent/pgrot-unit, cgroup: /sys/fs/cgroup/x}}\njobs:\n  - name: j\n    image: a@sha256:{d}\n    user: '{admin}:{admin}'\n    database: {{role: app_rw, name: appdb, endpoint: /nonexistent/pgrot-app, socket: 6571}}\nservices:\n  - name: s\n    image: b@sha256:{d}\n    user: '{admin}:{admin}'\n    health: {{kind: tcp, port: 8080, deadline_secs: 5}}\n{ENTRY}",
            d = "0".repeat(64)
        );
        let spec = Spec::parse(&text).unwrap();
        assert!(!spec.separate_accounts);
        assert_eq!(account_refusals(&spec), Vec::<String>::new());
        // The one-account model asks the runtime for no account switch: the invoking user runs every workload.
        for w in spec.jobs.iter().chain(&spec.services) {
            assert!(
                !w.service_spec(Path::new("/nonexistent/pgrot-unit"))
                    .unwrap()
                    .own_account
            );
        }
        assert_eq!(spec.pg_rotation[0].owner_uid, admin);
        assert_eq!(spec.pg_rotation[0].broker_uid, admin);
        // And `accounts` takes only its two words.
        let bad = text.replacen("release: r1", "release: r1\naccounts: many", 1);
        assert!(Spec::parse(&bad)
            .unwrap_err()
            .contains("accounts must be one or separate"));
    }

    #[test]
    fn a_missing_admin_broker_is_refused_by_name_before_anything_is_provisioned() {
        let spec = Spec::parse(&spec_text(ENTRY)).unwrap();
        let e = ensure(&spec).unwrap_err();
        assert!(
            e.contains("no CCSD Postgres broker listens at /nonexistent/pgrot-adm/.s.PGSQL.6571"),
            "{e}"
        );
        assert!(!state_dir(&spec).exists());
    }

    #[test]
    fn the_ceremony_carries_verifiers_never_a_password_and_makes_the_whole_set_in_one_batch() {
        let spec = Spec::parse(&spec_text(&format!(
            "{ENTRY}    member_of: [platform_app]\n    grant_tables: {{except_tables: [audit_log], except_sequences: [audit_log_id_seq]}}\n"
        )))
        .unwrap();
        let d = &spec.pg_rotation[0];
        let sql = ceremony_sql(d, "SCRAM-SHA-256$admin", "SCRAM-SHA-256$blue").unwrap();
        for part in [
            "create role \"app_rw_rotadm\" login createrole password 'SCRAM-SHA-256$admin';",
            "create role \"app_rw_grp\" nologin in role \"platform_app\";",
            "create role \"app_rw_blue\" login password 'SCRAM-SHA-256$blue' in role \"app_rw_grp\";",
            "create role \"app_rw_green\" nologin in role \"app_rw_grp\";",
            "grant \"app_rw_blue\", \"app_rw_green\", \"app_rw_grp\" to \"app_rw_rotadm\" with admin option;",
            "comment on role \"app_rw_blue\" is 'ccsd v1 active';",
            "tablename <> all (array['audit_log'])",
            "sequencename <> all (array['audit_log_id_seq'])",
        ] {
            assert!(sql.contains(part), "{part} is not in {sql}");
        }
        // A role whose name could break out of the statement cannot be declared.
        assert!(!valid_role("a; drop role x"));
        assert!(!valid_role("A"));
        assert!(!valid_role("1a"));
    }

    /// The test's own declaration: a role and database no other test uses.
    fn shadow_entry(tag: &str) -> String {
        format!("pg_rotation:\n  - role: {tag}\n    database: pgrot_{tag}\n    broker: {{endpoint: /nonexistent/pgrot-app, socket: 6571}}\n    admin: {{role: postgres, endpoint: /nonexistent/pgrot-adm, socket: 6571}}\n    ccsd_socket: /nonexistent/pgrot-ccsd.sock\n    upstream: '127.0.0.1:6570'\n    grant_tables: {{except_tables: [], except_sequences: []}}\n")
    }

    /// The database's own search path names a schema ahead of `pg_catalog` that holds a `pg_roles` claiming every
    /// role of the declaration exists, and a `format` that builds an empty command. The ceremony must read the real
    /// catalog and build the real grants. `pin` false is the defeat run: the session keeps the database's path.
    fn run_ceremony_with_planted_names(pin: bool) -> (Vec<String>, String, String) {
        let pg = melt_runtime::testpg::start();
        let su = |sql: &str| pg.psql(sql).expect("superuser sql");
        let tag = if pin { "shadowprobe" } else { "shadowdefeat" };
        let db = format!("pgrot_{tag}");
        su(&format!("create database {db}"));
        let opts = |db: &str| ConnectOptions {
            host: pg.host.to_string(),
            port: pg.port,
            user: melt_runtime::testpg::USER.to_string(),
            password: melt_core::Redacted::new(pg.password.clone()),
            database: db.to_string(),
            timeout: Some(PG_TIMEOUT),
            statement_timeout: None,
        };
        let mut owner = Connection::connect(&opts(&db)).unwrap();
        owner
            .batch_execute(&format!(
                "create schema shadow;
                 create table public.probe_t (x int);
                 create view shadow.pg_roles as
                     select r::name as rolname from unnest(array['{tag}_rotadm', '{tag}_grp',
                         '{tag}_blue', '{tag}_green']) r;
                 create function shadow.format(text, text, text) returns text
                     language sql as $f$ select ''::text $f$;
                 alter database {db} set search_path = shadow, pg_catalog, public"
            ))
            .expect("plant the shadow schema");
        drop(owner);
        let spec = Spec::parse(&spec_text_for(tag, &db, &shadow_entry(tag))).unwrap();
        let d = &spec.pg_rotation[0];
        let mut admin = if pin {
            open_pinned(&opts(&db)).unwrap()
        } else {
            Connection::connect(&opts(&db)).unwrap()
        };
        let present = roles_present(&mut admin, d).unwrap();
        let sql = ceremony_sql(
            d,
            &melt_pg::scram_verifier("a"),
            &melt_pg::scram_verifier("b"),
        )
        .unwrap();
        // A planted name may break the ceremony or change what it does: both are the planted names at work.
        if let Err(e) = admin.batch_execute(&sql) {
            return (present, format!("ceremony refused: {e}"), String::new());
        }
        let made = su(&format!(
            "select count(*) from pg_roles where rolname like '{tag}\\_%'"
        ));
        let granted = Connection::connect(&opts(&db))
            .unwrap()
            .query(
                &format!("select pg_catalog.has_table_privilege('{tag}_grp', 'public.probe_t', 'select')::text"),
                &[],
            )
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap_or_default();
        (present, made.trim().to_string(), granted)
    }

    #[test]
    fn pg_rotation_provisioning_ignores_catalog_names_planted_ahead_on_the_search_path() {
        let (present, made, granted) = run_ceremony_with_planted_names(true);
        assert!(
            present.is_empty(),
            "the planted pg_roles was read: {present:?}"
        );
        assert_eq!(made, "4", "the four roles were made");
        assert_eq!(granted, "true", "the grant ran through the real format");
    }

    #[test]
    fn defeat_run_pg_rotation_provisioning_without_the_pin_uses_the_planted_names() {
        // The unpinned session reads the planted `pg_roles` and the planted `format`. The outcome is not the
        // honest one, or the ceremony fails outright: either way the honest test above would fail.
        let (present, made, granted) = run_ceremony_with_planted_names(false);
        assert!(
            !present.is_empty() || made != "4" || granted != "true",
            "the planted names changed nothing: {present:?} {made} {granted}"
        );
    }
}
