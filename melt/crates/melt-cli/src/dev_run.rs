//! `melt dev run|hold|up|stop`: a whole native deployment of one spec on a private fastenv server, removed
//! afterwards. `melt dev check` makes the refusals of a run, and refuses a `TARGET_DIGEST` the spec does not pin.
//! It does nothing else. `melt dev status` asks the process that holds a run of `up` or `hold`, over a socket in the
//! run's root, whether its services are ready, and prints each `pg_rotation` entry's broker line.
//!
//! A spec with a `scram_verifier` job and a `pg_rotation` entry, or run with `--init-host`, deploys in two phases:
//! the database alone ([`dev_plan::database_phase`]), then `melt init-host` with `--init-host`, then the whole spec.
//!
//! Canonical docs: "Dev runs: `melt dev`" in `melt/docs/design/deploy.md`, and "A throwaway server for tests" in
//! `crates/fastenv/docs/service-seam.md`.
//!
//! A run owns everything it uses: a runtime root, a node registry (`melt registry serve`), a throwaway fastenv server
//! with its domain watchdog, the controllers `melt-deploy` and `melt-scheduler`, the volumes of the spec, the run's
//! CCSD when the spec names one ([`crate::dev_ccsd`]), the deploy and the scheduler. What it derives from the spec is
//! [`crate::dev_plan`]. Every refusal is made before anything exists. Teardown stops the deployment, then every
//! process the run started, newest first, then the server, and removes the root. A terminal's signals reach this
//! process and the check alone: the registry, the scheduler, `ccsd` and its brokers, and the server's watchdog and jobs
//! run in process groups of their own, so the deployment still runs when it is stopped.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use fastenv::backend::{Backend, HealthState, Lifecycle, Scope, ServiceId};
use fastenv::conformance::native;
use fastenv::relay::{Declarations, Declared};
use fastenv::throwaway::{self, Integrations, Launcher, Options, Renewal, ThrowawayServer};
use fastenv::watcher_token::{RegisterVolumeRequest, REGISTER_VOLUME};
use fastenv::wire_serve::{ImagesConfig, VolumesConfig};
use melt_auth::mnemonic;
use melt_runtime::{Digest, ImageRef};
use serde_json::{json, Value};

use crate::deploy::{self, Spec};
use crate::dev_ccsd::{self, CcsdGuard, FirstAdmin};
use crate::dev_plan::{
    self, DevPlan, DEPLOY_PRINCIPAL, SCHEDULER_PRINCIPAL, VOLUME_BYTES, VOLUME_INODES,
};
use crate::init_host;
use crate::native_deploy;
use crate::scheduler_wiring::READY_LINE;

const USAGE: &str = "usage: melt dev run <spec.yaml> --relay <file> [flags] -- CHECK... | melt dev hold <spec.yaml> --relay <file> [flags] | melt dev up <spec.yaml> --root <dir> --relay <file> [flags] | melt dev stop <root> | melt dev check <spec.yaml> --relay <file> [flags] | melt dev status <root>. Flags: [--ccsd-policy <file>] [--init-host <dir>] [--first-admin <ccsd-path>=<file>]";

/// The run record in the root: the process that holds the run, which `melt dev stop` ends.
const RECORD: &str = ".melt-dev-run";
/// The rendered spec of the run in its root, which the run deploys and asks about for `melt dev status`.
const SPEC: &str = "dev.yaml";
/// The spec of the first phase of a two-phase run in its root: the database alone.
const DATABASE_SPEC: &str = "database.yaml";
/// A debug build with this variable set skips the first phase and `melt init-host`, and then fails the run. For a
/// test's defeat run: it can only make a run fail.
#[cfg(debug_assertions)]
const ONE_PHASE_HOOK: &str = "MELT_DEV_TEST_ONE_PHASE";
/// The socket in the root on which the process that holds a run answers `melt dev status`.
const STATUS_SOCKET: &str = "status.sock";
/// The whole answer for a run whose every unscaled service is ready. No other answer exits 0.
const READY: &str = "ready";
/// How long the holder of a run waits for the provider before it answers that it did not.
const STATUS_QUERY_WAIT: Duration = Duration::from_secs(30);
/// How long `melt dev status` waits for the answer: longer than the holder waits, so the holder's error arrives.
const STATUS_REPLY_WAIT: Duration = Duration::from_secs(40);
/// The most `melt dev status` calls that wait for one question. A further one is closed with no answer.
const STATUS_WAITING: usize = 16;
/// The most of an answer that is read.
const STATUS_REPLY_MAX: u64 = 64 * 1024;
/// The variable `melt runbook step` sets to the digest of its run, for the command of each step.
const TARGET_DIGEST: &str = "TARGET_DIGEST";
/// The log of the process `melt dev up` leaves running.
const LOG: &str = "dev.log";
/// The stand-in root of `melt dev check`, which is given none and makes nothing. It is as short and plain as a root
/// can be, so no refusal comes of it: `melt dev up` makes the refusals of the root it is given.
const NO_ROOT: &str = "/r";
/// The longest runtime root. The longest socket a run binds under it, `<root>/rp/reg-<8>/registry.sock` of the
/// profile run, must fit a unix address of 107 bytes.
const MAX_ROOT: usize = 77;
/// The lifetime of each token a run writes, the socket grant's longest.
const TOKEN_TTL: Duration = Duration::from_secs(3600);
/// How long a started process may take to end after `SIGTERM`.
const END_GRACE: Duration = Duration::from_secs(15);
/// How long the node registry may take to listen.
const LISTEN_WAIT: Duration = Duration::from_secs(30);
/// How long the scheduler may take to wire its services.
const SCHEDULER_WAIT: Duration = Duration::from_secs(120);
/// How often `melt dev up` passes its signal on to a supervisor that has not ended.
const FORWARD_EVERY: Duration = Duration::from_secs(1);
/// How long processes of a torn down run may take to leave the process table.
const GONE_WAIT: Duration = Duration::from_secs(5);
/// How long `melt dev stop` waits for the run's process to end.
const STOP_WAIT: Duration = Duration::from_secs(900);
const POLL: Duration = Duration::from_millis(100);

/// The signal that asked this process to end, or 0.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Ordering::SeqCst);
}

/// The signals that end a run: an interrupt, a termination and a hangup.
const ENDING: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Hold (`SIG_BLOCK`) or let through (`SIG_UNBLOCK`) the ending signals on this thread. A held signal waits, across
/// an exec too. It is async-signal-safe.
fn mask_signals(how: libc::c_int) -> io::Result<()> {
    // SAFETY: a zeroed set, filled by sigemptyset and sigaddset before pthread_sigmask reads it.
    let error = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in ENDING {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(how, &set, std::ptr::null_mut())
    };
    match error {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}

/// Record an ending signal instead of dying, so the run is torn down.
fn catch_signals() {
    for signal in ENDING {
        // SAFETY: a zeroed sigaction with a handler that only stores into an atomic.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

fn interrupted() -> Result<(), String> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => Ok(()),
        n => Err(format!("interrupted by signal {n}")),
    }
}

/// One line on stderr. Stdout is the check's, or holds the runtime root alone.
pub(crate) fn say(line: impl std::fmt::Display) {
    let _ = writeln!(io::stderr(), "dev: {line}");
}

/// A program started as `fastenv-line-client` is the second principal of the profile run `melt dev` records
/// (`fastenv::conformance::native::record_with_launcher`), and nothing else.
pub fn line_client() -> Option<ExitCode> {
    let mut args = std::env::args();
    let called = args.next()?;
    if Path::new(&called).file_name()? != native::LINE_CLIENT {
        return None;
    }
    let (Some(socket), Some(requests)) = (args.next(), args.next()) else {
        say("usage: fastenv-line-client SOCKET REQUESTS");
        return Some(ExitCode::from(2));
    };
    Some(match native::line_client(&socket, &requests) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say(e);
            ExitCode::from(1)
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Bring up, run the check, tear down.
    Run,
    /// Bring up, print the root, wait, tear down.
    Hold,
    /// Start a supervisor and return once the deployment is up.
    Up,
    /// The process `up` leaves holding the run. Not for an operator.
    Supervise,
    /// Make the refusals of a run, and nothing else.
    Check,
}

#[derive(Debug)]
struct Args {
    mode: Mode,
    spec: PathBuf,
    relay: PathBuf,
    root: Option<PathBuf>,
    /// The `--ccsd-policy` file, applied in place of the policy derived from the spec.
    ccsd_policy: Option<PathBuf>,
    /// The `--init-host` directory, where `melt init-host` writes its key file between the two phases.
    init_host: Option<PathBuf>,
    /// The value of `--first-admin`: `<ccsd-path>=<file>`.
    first_admin: Option<String>,
    check: Vec<String>,
}

fn parse_args(mode: Mode, rest: &[String]) -> Result<Args, String> {
    let (mut spec, mut relay, mut root, mut check) = (None, None, None, Vec::new());
    let (mut ccsd_policy, mut init_host, mut first_admin) = (None, None, None);
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--" => {
                check = it.by_ref().cloned().collect();
                if mode != Mode::Run || check.is_empty() {
                    return Err(USAGE.into());
                }
            }
            "--relay" if relay.is_none() => relay = it.next().map(PathBuf::from),
            "--ccsd-policy" if ccsd_policy.is_none() => {
                ccsd_policy = Some(it.next().map(PathBuf::from).ok_or(USAGE)?)
            }
            "--init-host" if init_host.is_none() => {
                init_host = Some(it.next().map(PathBuf::from).ok_or(USAGE)?)
            }
            "--first-admin" if first_admin.is_none() => {
                first_admin = Some(it.next().cloned().ok_or(USAGE)?)
            }
            "--root" if root.is_none() && matches!(mode, Mode::Up | Mode::Supervise) => {
                root = it.next().map(PathBuf::from)
            }
            other if !other.starts_with('-') && spec.is_none() => spec = Some(PathBuf::from(other)),
            _ => return Err(USAGE.into()),
        }
    }
    let rootless = matches!(mode, Mode::Up | Mode::Supervise) && root.is_none();
    match (spec, relay) {
        (Some(spec), Some(relay)) if !rootless && (mode != Mode::Run || !check.is_empty()) => {
            Ok(Args {
                mode,
                spec,
                relay,
                root,
                ccsd_policy,
                init_host,
                first_admin,
                check,
            })
        }
        _ => Err(USAGE.into()),
    }
}

/// `melt dev ...`. Exit 2 is a refusal: nothing was made.
pub fn cli(args: &[String]) -> ExitCode {
    let mode = match args.first().map(String::as_str) {
        Some("run") => Mode::Run,
        Some("hold") => Mode::Hold,
        Some("up") => Mode::Up,
        Some("supervise") => Mode::Supervise,
        Some("check") => Mode::Check,
        Some("stop") if args.len() == 2 => return stop(Path::new(&args[1])),
        Some("status") if args.len() == 2 => return status(Path::new(&args[1])),
        _ => return refused(USAGE),
    };
    // `up` starts its supervisor with the ending signals held, so one sent while the supervisor starts is not
    // lost and does not kill it with the root half made. It is caught first, then let through.
    if mode == Mode::Supervise {
        catch_signals();
        if let Err(e) = mask_signals(libc::SIG_UNBLOCK) {
            return refused(&format!("signals: {e}"));
        }
    }
    let args = match parse_args(mode, &args[1..]) {
        Ok(a) => a,
        Err(e) => return refused(&e),
    };
    let checked = runtime_root(&args).and_then(|root| {
        let inputs = refusals(&args, &root)?;
        Ok((root, inputs))
    });
    let (root, inputs) = match checked {
        Ok(c) => c,
        Err(e) => return refused(&e),
    };
    // A check starts nothing, so a signal may end it.
    if mode != Mode::Check {
        catch_signals();
    }
    match mode {
        Mode::Check => {
            eprintln!("dev check: ready");
            ExitCode::SUCCESS
        }
        Mode::Up => {
            // The supervisor reads what it needs itself. This process keeps no first administrator password.
            drop(inputs);
            up(&args, &root)
        }
        Mode::Supervise => supervise(&root, inputs),
        Mode::Run | Mode::Hold => foreground(&args, &root, inputs),
    }
}

fn refused(why: &str) -> ExitCode {
    eprintln!("error: {why}");
    ExitCode::from(2)
}

// ---- the refusals -------------------------------------------------------------------------------

/// The runtime root of the run: `--root`, else a new name under `$HOME/tmp`. Nothing is made.
fn runtime_root(args: &Args) -> Result<PathBuf, String> {
    let root = match &args.root {
        Some(dir) => named_root(dir)?,
        // `check` takes no root, so it needs no `HOME`: the engine of a runbook step passes none.
        None if args.mode == Mode::Check => return Ok(PathBuf::from(NO_ROOT)),
        None => {
            let home = std::env::var_os("HOME").ok_or("root: HOME is not set")?;
            let mut tag = [0u8; 4];
            getrandom::fill(&mut tag).map_err(|e| format!("root: no randomness: {e}"))?;
            let tag: String = tag.iter().map(|b| format!("{b:02x}")).collect();
            std::path::absolute(Path::new(&home).join("tmp").join(format!("melt-dev-{tag}")))
                .map_err(|e| format!("root: {e}"))?
        }
    };
    let plain = root.to_str().is_some_and(|r| {
        r.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/-_.+~".contains(c))
    });
    if !plain {
        return Err(format!(
            "root: {} holds a character that cannot be written into the spec",
            root.display()
        ));
    }
    if root.as_os_str().len() > MAX_ROOT {
        return Err(format!(
            "root: socket-path-too-long: {} is longer than {MAX_ROOT} bytes, and the server's socket goes under it",
            root.display()
        ));
    }
    // Teardown removes the root, so `up` takes only a directory that holds nothing yet, and its supervisor one
    // that holds only the log `up` made.
    if matches!(args.mode, Mode::Up | Mode::Supervise) {
        match fs::read_dir(&root) {
            Ok(mut entries) => {
                let kept = (args.mode == Mode::Supervise).then_some(LOG);
                if entries.any(|e| !e.is_ok_and(|e| kept.is_some_and(|k| e.file_name() == k))) {
                    return Err(format!(
                        "root: {} exists and is not empty, and a dev run removes its root",
                        root.display()
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("root: {}: {e}", root.display())),
        }
    }
    Ok(root)
}

/// The directory `--root` names, absolute and with no trailing slash, so every process of the run names it the same
/// way. Teardown removes it, so it must be the directory it reads as: not a symlink to another, and no `..`.
fn named_root(dir: &Path) -> Result<PathBuf, String> {
    let root: PathBuf = std::path::absolute(dir)
        .map_err(|e| format!("root: {}: {e}", dir.display()))?
        .components()
        .collect();
    if root.components().any(|c| c == Component::ParentDir) {
        return Err(format!(
            "root: {} holds `..`, and a dev run removes the directory it names",
            root.display()
        ));
    }
    if fs::symlink_metadata(&root).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "root: {} is a symlink, and a dev run removes its root",
            root.display()
        ));
    }
    Ok(root)
}

/// What a run needs, read and checked before it makes anything.
struct Inputs {
    spec_text: String,
    relay: Vec<Declared>,
    launcher: PathBuf,
    plan: DevPlan,
    /// A workload declares `native-service`, which the server advertises only from a recorded run.
    native_service: bool,
    /// The spec names a CCSD socket, so the run sets up a CCSD of its own.
    ccsd: bool,
    ccsd_policy: Option<PathBuf>,
    init_host: Option<PathBuf>,
    /// The password of `--first-admin`, until the CCSD stage takes it.
    first_admin: Option<FirstAdmin>,
}

/// Refuse, by name and in this order: host root, a spec that is not `provider: fastenv` or does not parse, a plan
/// refusal, a refusal of the CCSD stage ([`dev_ccsd::check`]), then of `--init-host` and `--first-admin`
/// ([`first_deploy`]), for `check` alone a `TARGET_DIGEST` that no service pins ([`require_pinned`]), a launcher
/// without the required features, and a host without a delegated cgroup or the launcher's grant.
fn refusals(args: &Args, root: &Path) -> Result<Inputs, String> {
    // SAFETY: getuid cannot fail.
    if unsafe { libc::getuid() } == 0 {
        return Err("host-root: melt dev never runs as host root".into());
    }
    let spec_text = fs::read_to_string(&args.spec)
        .map_err(|e| format!("cannot read {}: {e}", args.spec.display()))?;
    // The spec as the run will render it, with stand-ins for what only the started run knows.
    let draft = render(
        &spec_text,
        root,
        &Wiring {
            socket: root.join("fastenv.sock"),
            token_file: root.join("fastenv.token"),
            registry: "127.0.0.1:1".into(),
        },
        &BTreeMap::new(),
    )?;
    let provider = draft["provider"].as_str();
    if provider != Some("fastenv") {
        return Err(format!(
            "provider: melt dev runs a spec with `provider: fastenv`, and this one names {}",
            provider.unwrap_or("none")
        ));
    }
    let parsed = Spec::parse(&draft.to_string())?;
    let relay = read_relay(&args.relay)?;
    let plan = dev_plan::plan(&draft, &relay).map_err(|e| e.to_string())?;
    check_lease_sockets(root, &draft)?;
    let ccsd = dev_ccsd::check(&parsed, root, args.ccsd_policy.as_deref())
        .map_err(|e| e.to_string())?
        .is_some();
    let first_admin = first_deploy(args, root, ccsd)?;
    if let (Mode::Check, Some(target)) = (args.mode, std::env::var_os(TARGET_DIGEST)) {
        require_pinned(&parsed, &target).map_err(|e| format!("digest: {e}"))?;
    }
    let native_service = ["jobs", "services"].iter().any(|section| {
        draft[*section]
            .as_array()
            .into_iter()
            .flatten()
            .any(|w| w["profile"] == "native-service")
    });
    // The installed launcher is the one path the host grant covers.
    let launcher = std::env::var_os("FASTENV_THROWAWAY_NS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(fastenv::grant::GRANT_PATH));
    let launcher = throwaway::check_host(&Launcher::Named(launcher)).map_err(|e| e.to_string())?;
    Ok(Inputs {
        spec_text,
        relay,
        launcher,
        plan,
        native_service,
        ccsd,
        ccsd_policy: args.ccsd_policy.clone(),
        init_host: args.init_host.clone(),
        first_admin,
    })
}

/// The refusals of `--init-host` and `--first-admin`, made before anything exists: either with a spec that names no
/// CCSD socket (`ccsd` false), then, with `--init-host`, a root too long for its brokers' sockets and its directory,
/// then `--first-admin`, whose file is read here.
fn first_deploy(args: &Args, root: &Path, ccsd: bool) -> Result<Option<FirstAdmin>, String> {
    let given = [
        ("--init-host", args.init_host.is_some()),
        ("--first-admin", args.first_admin.is_some()),
    ];
    if let Some((flag, _)) = given.iter().find(|(_, given)| *given && !ccsd) {
        return Err(format!(
            "ccsd: {flag} needs a spec that names a CCSD socket"
        ));
    }
    if let Some(dir) = &args.init_host {
        check_init_sockets(root)?;
        check_init_host(dir, root)
            .map_err(|why| format!("ccsd: --init-host {} {why}", dir.display()))?;
    }
    args.first_admin
        .as_deref()
        .map(FirstAdmin::read)
        .transpose()
        .map_err(|e| e.to_string())
}

/// With `--init-host`, each init broker binds a socket under the root, `<root>/ccsd/init/<database>/.s.PGSQL.1`. A
/// root that leaves no room for the longest is refused.
fn check_init_sockets(root: &Path) -> Result<(), String> {
    let longest = dev_ccsd::init_sockets(root)
        .into_iter()
        .max_by_key(|socket| socket.as_os_str().len());
    match longest.filter(|s| s.as_os_str().len() > deploy::MAX_SOCKET_PATH) {
        Some(socket) => Err(format!(
            "root: socket-path-too-long: an init broker's socket {} would be longer than {} bytes; name a shorter root",
            socket.display(),
            deploy::MAX_SOCKET_PATH
        )),
        None => Ok(()),
    }
}

/// Why `dir` cannot be the directory of `--init-host`: it is relative, holds `..`, is a symlink, lies in the root,
/// which the run removes, or is not new or empty, as one that holds the root is not.
fn check_init_host(dir: &Path, root: &Path) -> Result<(), String> {
    if !dir.is_absolute() {
        return Err("is not an absolute path".into());
    }
    if dir.components().any(|c| c == Component::ParentDir) {
        return Err("holds `..`".into());
    }
    // With no trailing slash, which would follow a symlink.
    let dir: PathBuf = dir.components().collect();
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("is a symlink".into());
    }
    let (real, real_root) = (resolved(&dir)?, resolved(root)?);
    if real.starts_with(&real_root) {
        return Err(format!(
            "is inside the dev run's root {}, which the run removes",
            root.display()
        ));
    }
    if real_root.starts_with(&real) {
        return Err(format!(
            "holds the dev run's root {}, so it is not new or empty",
            root.display()
        ));
    }
    match fs::read_dir(&dir).map(|mut entries| entries.next()) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err("is not empty".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("is not a directory that can be read: {e}")),
    }
}

/// `path`, absolute, with each symlink of the part of it that exists resolved.
fn resolved(path: &Path) -> Result<PathBuf, String> {
    let mut missing = Vec::new();
    let mut at = path;
    loop {
        match fs::canonicalize(at) {
            Ok(real) => return Ok(missing.iter().rev().fold(real, |p, name| p.join(name))),
            // Nothing is at the name, a symlink that leads nowhere included.
            Err(e) if e.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(at).is_err() => {
                match (at.parent(), at.file_name()) {
                    (Some(parent), Some(name)) => {
                        missing.push(name);
                        at = parent;
                    }
                    _ => return Err(format!("cannot be resolved: {}: {e}", at.display())),
                }
            }
            Err(e) => return Err(format!("cannot be resolved: {}: {e}", at.display())),
        }
    }
}

/// Refuse a spec no service of which pins `target`, the digest of a runbook run: the runbook would record that its
/// steps passed for a digest that does not run. A job's image pins nothing here, and a value that is no digest is
/// pinned by no service. `check` and `status` ask this only when `TARGET_DIGEST` is set.
fn require_pinned(spec: &Spec, target: &OsStr) -> Result<(), String> {
    let digest = target.to_str().and_then(|t| Digest::parse(t).ok());
    let pinned = digest.is_some_and(|digest| {
        spec.services
            .iter()
            .any(|s| ImageRef::parse(&s.image).is_ok_and(|image| *image.digest() == digest))
    });
    if pinned {
        return Ok(());
    }
    Err(format!(
        "no service of the spec pins {TARGET_DIGEST} {target:?}"
    ))
}

/// The scheduler binds each replica's socket in the lease volume's data directory, under the root:
/// `<root>/volumes/data/<volume>/<replica>.sock`. A root that leaves no room for it is refused.
fn check_lease_sockets(root: &Path, spec: &Value) -> Result<(), String> {
    let services = spec["services"].as_array().into_iter().flatten();
    for volume in services.filter_map(|s| s["lease_volume"]["volume"].as_str()) {
        let socket = root.join("volumes/data").join(volume).join("99999.sock");
        if socket.as_os_str().len() > deploy::MAX_SOCKET_PATH {
            return Err(format!(
                "root: socket-path-too-long: a replica's socket {} would be longer than {} bytes; name a shorter root",
                socket.display(),
                deploy::MAX_SOCKET_PATH
            ));
        }
    }
    Ok(())
}

/// The relay table: a JSON list of endpoint declarations, as the `relay` field of a fastenv operator file.
fn read_relay(path: &Path) -> Result<Vec<Declared>, String> {
    let at = |e: &dyn std::fmt::Display| format!("relay: {}: {e}", path.display());
    let text = fs::read_to_string(path).map_err(|e| at(&e))?;
    let relay: Vec<Declared> = serde_json::from_str(&text).map_err(|e| at(&e))?;
    Declarations::load(relay.clone()).map_err(|e| at(&e))?;
    Ok(relay)
}

/// Where the run's server, token and node registry are.
struct Wiring {
    socket: PathBuf,
    token_file: PathBuf,
    /// `host:port` of the node registry.
    registry: String,
}

/// The spec as one run deploys it: `@ROOT@` is the runtime root, `fastenv` names the run's socket, token file and
/// node registry and no CCSD token source, and each lease volume's `volume_dir` is the data directory the run registered for it.
fn render(
    text: &str,
    root: &Path,
    wiring: &Wiring,
    volume_dirs: &BTreeMap<String, PathBuf>,
) -> Result<Value, String> {
    let text = text.replace("@ROOT@", &root.display().to_string());
    let mut spec: Value =
        serde_saphyr::from_str(&text).map_err(|e| format!("the spec does not parse: {e}"))?;
    if let Some(fastenv) = spec.get_mut("fastenv").and_then(Value::as_object_mut) {
        fastenv.insert("socket".into(), json!(wiring.socket));
        // The run's token is its own file, whatever source the spec names.
        fastenv.remove("token_ccsd");
        fastenv.remove("ccsd_socket");
        fastenv.insert("token_file".into(), json!(wiring.token_file));
        fastenv.insert(
            "registry".into(),
            json!(format!("http://{}", wiring.registry)),
        );
    }
    let services = spec.get_mut("services").and_then(Value::as_array_mut);
    for service in services.into_iter().flatten() {
        let Some(lease) = service
            .get_mut("lease_volume")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        let dir = lease
            .get("volume")
            .and_then(Value::as_str)
            .and_then(|v| volume_dirs.get(v));
        if let Some(dir) = dir {
            lease.insert("volume_dir".into(), json!(dir));
        }
    }
    Ok(spec)
}

// ---- the run ------------------------------------------------------------------------------------

/// One run and what it started. Dropping it tears it down.
struct Dev {
    root: PathBuf,
    inputs: Inputs,
    // In the order they start. Teardown ends the processes newest first, and the server last: its jobs end
    // with it.
    registry: Option<Child>,
    server: Option<ThrowawayServer>,
    /// The run's CCSD, from the moment its stage stands.
    ccsd: Option<CcsdGuard>,
    /// The spec of the deploy, from the moment it is attempted.
    deployed: Option<Spec>,
    scheduler: Option<(Child, Renewal)>,
    check: Option<Child>,
    /// Where `melt dev status` asks, while `up` or `hold` holds the run.
    status: Option<StatusSocket>,
    down: bool,
}

impl Dev {
    /// Make the runtime root, mode 0700, and record this process in it. `made` is true when `melt dev up` made
    /// it for this process.
    fn new(root: &Path, inputs: Inputs, made: bool) -> Result<Dev, String> {
        make_root(root, made)?;
        let dev = Dev {
            root: root.to_path_buf(),
            inputs,
            registry: None,
            server: None,
            ccsd: None,
            deployed: None,
            scheduler: None,
            check: None,
            status: None,
            down: false,
        };
        // From here a failure drops `dev`, which removes the root.
        write_record(root)?;
        say(format_args!("runtime root {}", root.display()));
        Ok(dev)
    }

    fn bring_up(&mut self) -> Result<(), String> {
        interrupted()?;
        let root = self.root.clone();
        let secrets = root.join("secrets").join("fastenv");
        let volumes = root.join("volumes");
        for dir in [&secrets, &volumes] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let evidence = if self.inputs.native_service {
            say("recording the native-service profile run with this launcher");
            let path = native::record_with_launcher(
                &self.inputs.launcher,
                &root.join("profile"),
                &root.join("rp"),
                |summary| say(summary),
            )?;
            Some(path)
        } else {
            None
        };
        interrupted()?;
        // CCSD's receipt key is made first: the server enrolls its public half when it opens.
        let ccsd_record = if self.inputs.ccsd {
            Some(dev_ccsd::receipt_issuer(&root).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let registry = self.start_registry()?;
        let plan = self.inputs.plan.clone();
        let integrations = Integrations {
            host_binds: Vec::new(),
            images: Some(ImagesConfig {
                cache_dir: root.join("images-cache"),
                registry_socket: None,
                node_registry: Some(format!("http://{registry}")),
                policy_revision: 1,
                principals: plan
                    .image_principals
                    .iter()
                    .map(|(principal, repositories)| {
                        let on_node = repositories
                            .iter()
                            .map(|r| format!("{registry}/{r}"))
                            .collect();
                        (principal.clone(), on_node)
                    })
                    .collect(),
                max_bytes: 4 << 30,
                max_files: 200_000,
                max_secs: 600,
            }),
            volumes: Some(VolumesConfig { dir: volumes }),
            worker_max: plan.worker_max.clone(),
            relay: Some(self.inputs.relay.clone()),
            profile_evidence: evidence,
            controllers: plan.controllers.clone(),
            ccsd: ccsd_record,
        };
        let server = ThrowawayServer::start(&Options {
            launcher: Launcher::Named(self.inputs.launcher.clone()),
            parent: root.clone(),
            integrations,
        })
        .map_err(|e| e.to_string())?;
        self.server = Some(server);
        let server = self.server.as_ref().ok_or("no server runs")?;
        say(format_args!(
            "started the fastenv server on {} with fastenv-ns {}",
            server.socket().display(),
            server.launcher().display()
        ));
        let deploy_token = secrets.join("deploy.token");
        let scheduler_token = secrets.join("scheduler.token");
        enroll_deploy(server, &plan, &deploy_token)?;
        // A registration needs its owner enrolled. The scheduler's process starts after the deploy, which enrolls
        // the principal again.
        if plan.volumes.iter().any(|v| v.owner == SCHEDULER_PRINCIPAL) {
            let mut held = server
                .spawn_enrolled(
                    &Command::new("/bin/true"),
                    SCHEDULER_PRINCIPAL,
                    &plan.controllers[SCHEDULER_PRINCIPAL].grant(),
                    &scheduler_token,
                )
                .map_err(|e| e.to_string())?;
            held.wait()
                .map_err(|e| format!("enroll {SCHEDULER_PRINCIPAL}: {e}"))?;
        }
        let deployment = plan
            .grant
            .deployments
            .first()
            .ok_or("fastenv: the spec names no deployment")?;
        let mut dirs = BTreeMap::new();
        for v in &plan.volumes {
            let registered = server
                .register_volume(&RegisterVolumeRequest {
                    verb: REGISTER_VOLUME.into(),
                    principal: v.owner.into(),
                    id: v.name.clone(),
                    scope: format!("{deployment}/{}", v.workload),
                    shared_readonly: v.shared,
                    byte_budget: VOLUME_BYTES,
                    inode_budget: VOLUME_INODES,
                })
                .map_err(|e| format!("register the volume {}: {e}", v.name))?;
            say(format_args!(
                "registered the volume {} for {}",
                v.name, v.owner
            ));
            dirs.insert(v.name.clone(), registered.data_dir);
        }
        let rendered = self.render_with(server, &deploy_token, &registry, &dirs)?;
        let for_scheduler = self.render_with(server, &scheduler_token, &registry, &dirs)?;
        let spec_file = root.join(SPEC);
        let scheduler_file = root.join("scheduler.yaml");
        write_private(&spec_file, &rendered.to_string())?;
        write_private(&scheduler_file, &for_scheduler.to_string())?;
        let spec = Spec::parse(&rendered.to_string())?;
        interrupted()?;
        self.set_up_ccsd(&spec)?;
        // The session supervisor of a `pg_rotation` entry reads the spec this deploy runs.
        deploy::pg_session::remember_spec_file(Some(&spec_file.display().to_string()));
        interrupted()?;
        let skipped = self.database_first(&rendered, !spec.pg_rotation.is_empty())?;
        say(format_args!("deploying {}", spec_file.display()));
        self.deploy(spec)?;
        if skipped {
            return Err("the first phase was skipped by a test hook, so the run fails".into());
        }
        interrupted()?;
        if !plan.worker_max.is_empty() {
            self.start_scheduler(&scheduler_file, &scheduler_token)?;
        }
        Ok(())
    }

    /// One `melt deploy` of `spec`, which teardown stops from the moment it is attempted.
    fn deploy(&mut self, spec: Spec) -> Result<(), String> {
        let report = deploy::deploy(self.deployed.insert(spec))?;
        for line in &report.lines {
            say(line);
        }
        if report.code != 0 {
            return Err(format!("melt deploy exited {}", report.code));
        }
        Ok(())
    }

    /// What comes before the deploy of the whole spec, when it has a `pg_rotation` entry (`rotation`) or the run has
    /// `--init-host`. First the database alone ([`dev_plan::database_phase`] of the rendered spec): `pg_rotation` is
    /// provisioned on a server that runs. A spec with no database of its own has no such phase. Then, with
    /// `--init-host`, `melt init-host`. True when the test hook skipped both.
    fn database_first(&mut self, rendered: &Value, rotation: bool) -> Result<bool, String> {
        let out = self.inputs.init_host.clone();
        if !rotation && out.is_none() {
            return Ok(false);
        }
        if let Some(database) = dev_plan::database_phase(rendered) {
            #[cfg(debug_assertions)]
            if std::env::var_os(ONE_PHASE_HOOK).is_some() {
                return Ok(true);
            }
            let file = self.root.join(DATABASE_SPEC);
            let text = database.to_string();
            write_private(&file, &text)?;
            say(format_args!("deploying {}", file.display()));
            Spec::parse(&text)
                .and_then(|spec| self.deploy(spec))
                .map_err(|e| format!("database deploy: {e}"))?;
            interrupted()?;
        }
        if let Some(out) = out {
            self.init_host(&out)?;
            interrupted()?;
        }
        Ok(false)
    }

    /// `melt init-host --out out` in this process, through admin brokers the run's CCSD stage starts for it and stops
    /// again. The recovery phrase is made here and goes nowhere: it is not printed, written or passed on, and is
    /// zeroized when dropped. The key file `out` gets is the caller's, and the run never removes it.
    fn init_host(&mut self, out: &Path) -> Result<(), String> {
        let ccsd = self.ccsd.as_mut().ok_or("init-host: the run has no CCSD")?;
        let config = ccsd.start_init_brokers(out).map_err(|e| e.to_string())?;
        let (phrase, _) = mnemonic::generate().map_err(|e| format!("init-host: {e}"))?;
        let report = init_host::run(&config, &phrase).map_err(|e| format!("init-host: {e}"))?;
        say(format_args!(
            "init-host: made the roles {} and stored their passwords in CCSD",
            report.roles.join(", ")
        ));
        for file in &report.files {
            say(format_args!("init-host: wrote {}", file.display()));
        }
        ccsd.stop_init_brokers().map_err(|e| e.to_string())
    }

    /// The CCSD stage, after the server started and before the deploy ([`dev_ccsd::setup`]).
    fn set_up_ccsd(&mut self, spec: &Spec) -> Result<(), String> {
        let first_admin = self.inputs.first_admin.take();
        let server = self.server.as_ref();
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let stage = match (self.inputs.ccsd_policy.as_deref(), first_admin) {
            (None, None) => dev_ccsd::setup(spec, &self.root, uid, server),
            (Some(_), _) if !self.inputs.ccsd => {
                say("the spec names no CCSD socket, so --ccsd-policy is not applied");
                Ok(None)
            }
            (file, first_admin) => {
                dev_ccsd::setup_with(spec, &self.root, uid, server, file, first_admin)
            }
        };
        self.ccsd = stage.map_err(|e| e.to_string())?;
        Ok(())
    }

    fn render_with(
        &self,
        server: &ThrowawayServer,
        token_file: &Path,
        registry: &str,
        volume_dirs: &BTreeMap<String, PathBuf>,
    ) -> Result<Value, String> {
        render(
            &self.inputs.spec_text,
            &self.root,
            &Wiring {
                socket: server.socket().to_path_buf(),
                token_file: token_file.to_path_buf(),
                registry: registry.to_owned(),
            },
            volume_dirs,
        )
    }

    /// Start the run's node registry, its store in the root, and return its `host:port`.
    fn start_registry(&mut self) -> Result<String, String> {
        let log = append(&self.root.join("registry.log"))?;
        let mut cmd = Command::new(own_binary()?);
        cmd.args(["registry", "serve", "--listen", "127.0.0.1:0", "--store"])
            .arg(self.root.join("registry"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log)
            // A terminal's interrupt reaches the run alone, which ends the registry after the deployment.
            .process_group(0);
        // SAFETY: prctl is async-signal-safe. It ends the registry with a run that was killed.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let child = cmd
            .spawn()
            .map_err(|e| format!("start melt registry serve: {e}"))?;
        let child = self.registry.insert(child);
        let out = child.stdout.take().ok_or("the registry has no stdout")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = BufReader::new(out);
            let mut line = String::new();
            let _ = out.read_line(&mut line);
            let _ = tx.send(line);
            let _ = io::copy(&mut out, &mut io::sink());
        });
        let line = rx.recv_timeout(LISTEN_WAIT).unwrap_or_default();
        let Some(host) = line.trim_end().strip_prefix("listening: ") else {
            return Err(format!(
                "melt registry serve did not listen: {}",
                tail(&self.root.join("registry.log"))
            ));
        };
        say(format_args!("started the node registry on {host}"));
        Ok(host.to_owned())
    }

    /// Start `melt deploy scheduler`, enrolled as its own principal with a renewed token.
    fn start_scheduler(&mut self, spec: &Path, token: &Path) -> Result<(), String> {
        let server = self.server.as_ref().ok_or("no server runs")?;
        let log = append(&self.root.join("scheduler.log"))?;
        let mut cmd = Command::new(own_binary()?);
        cmd.args(["deploy", "scheduler"]).arg(spec);
        let (mut child, renewal) = server
            .spawn_enrolled_renewing(
                &cmd,
                SCHEDULER_PRINCIPAL,
                &self.inputs.plan.controllers[SCHEDULER_PRINCIPAL].grant(),
                token,
                TOKEN_TTL,
            )
            .map_err(|e| e.to_string())?;
        let out = child.stdout.take();
        let err = child.stderr.take();
        copy_into(err, &log);
        say(format_args!("started the scheduler (pid {})", child.id()));
        let (child, _) = self.scheduler.insert((child, renewal));
        let ready = watch_for(out, &log, READY_LINE);
        let deadline = Instant::now() + SCHEDULER_WAIT;
        loop {
            match ready.recv_timeout(POLL) {
                Ok(()) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                // Its output closed without the line: it is ending.
                Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(POLL),
            }
            if let Some(status) = ended(child) {
                return Err(format!(
                    "the scheduler ended before it was ready ({status}): {}",
                    tail(&self.root.join("scheduler.log"))
                ));
            }
            interrupted()?;
            if Instant::now() >= deadline {
                return Err(format!(
                    "the scheduler was not ready within {} s: {}",
                    SCHEDULER_WAIT.as_secs(),
                    tail(&self.root.join("scheduler.log"))
                ));
            }
        }
    }

    /// Why the run can no longer stand: a process it holds ended by failing. A scheduler that exited 0 was asked
    /// to stop.
    fn failure(&mut self) -> Option<String> {
        if let Some(status) = self.registry.as_mut().and_then(ended) {
            return Some(format!("the node registry ended ({status})"));
        }
        let (child, _) = self.scheduler.as_mut()?;
        let status = ended(child).filter(|s| !s.success())?;
        Some(format!(
            "the scheduler ended ({status}): {}",
            tail(&self.root.join("scheduler.log"))
        ))
    }

    /// Run the check against the deployment and return its exit code, 128 plus the signal when one ended it.
    fn check(&mut self, argv: &[String]) -> Result<i32, String> {
        let child = Command::new(&argv[0])
            .args(&argv[1..])
            .spawn()
            .map_err(|e| format!("start the check {}: {e}", argv[0]))?;
        say(format_args!("started the check (pid {})", child.id()));
        self.check = Some(child);
        loop {
            if let Some(status) = self.check.as_mut().and_then(ended) {
                say(format_args!("the check ended ({status})"));
                return Ok(status
                    .code()
                    .or_else(|| status.signal().map(|s| 128 + s))
                    .unwrap_or(1));
            }
            interrupted()?;
            if let Some(why) = self.failure() {
                return Err(why);
            }
            std::thread::sleep(POLL);
        }
    }

    /// Wait until a signal asks the run to end, answering `melt dev status` meanwhile.
    fn wait(&mut self) -> Result<(), String> {
        let ended = loop {
            if interrupted().is_err() {
                break Ok(());
            }
            if let Some(why) = self.failure() {
                break Err(why);
            }
            self.answer_status();
            std::thread::sleep(POLL);
        };
        // A run that is ending answers no more, so a `melt dev status` that waits exits 1.
        self.status = None;
        ended
    }

    /// Listen for `melt dev status`, before the run says it is up. A run that cannot listen still runs, and
    /// `melt dev status` of it exits 1.
    fn listen_for_status(&mut self) {
        match StatusSocket::bind(&self.root, STATUS_QUERY_WAIT) {
            Ok(socket) => self.status = Some(socket),
            Err(e) => say(format_args!(
                "melt dev status gets no answer from this run: {e}"
            )),
        }
    }

    /// One turn of answering `melt dev status`. It waits for no client and not for the question about the services,
    /// which a thread asks. The token is enrolled here, on the wait loop, with no time limit.
    fn answer_status(&mut self) {
        let (Some(socket), Some(server)) = (self.status.as_mut(), self.server.as_ref()) else {
            return;
        };
        let (root, plan) = (&self.root, &self.inputs.plan);
        socket.serve(|| {
            // The server takes a token from this process alone, and the one of a long run has expired.
            let token = root.join("secrets/fastenv/deploy.token");
            let enrolled = enroll_deploy(server, plan, &token);
            let root = root.clone();
            let (tx, rx) = mpsc::channel();
            // A thread that does not start drops `tx`, which the socket answers as an error.
            let _ = std::thread::Builder::new().spawn(move || {
                let _ = tx.send(enrolled.and_then(|()| unready(&root)));
            });
            rx
        });
    }

    /// Stop the deployment, then each process the run started, newest first, then the server, whose jobs end with
    /// it, and remove the root. Returns what is left: nothing, for a clean teardown.
    fn teardown(&mut self) -> Vec<String> {
        if std::mem::replace(&mut self.down, true) {
            return Vec::new();
        }
        say("tearing down");
        let mut left = Vec::new();
        if let (Some(spec), Some(server)) = (&self.deployed, &self.server) {
            let token = self.root.join("secrets/fastenv/deploy.token");
            // The token of a long run has expired, so the stop takes a new one.
            if let Err(e) = enroll_deploy(server, &self.inputs.plan, &token) {
                say(e);
            }
            match deploy::stop(spec) {
                Ok(report) => {
                    for line in &report.lines {
                        say(line);
                    }
                }
                Err(e) => say(format_args!("melt deploy stop failed: {e}")),
            }
        }
        if let Some(mut child) = self.check.take() {
            end("the check", &mut child);
        }
        if let Some((mut child, renewal)) = self.scheduler.take() {
            end("the scheduler", &mut child);
            drop(renewal);
        }
        // The brokers and `ccsd`, which started after the server and before the deploy.
        if let Some(ccsd) = self.ccsd.take() {
            for what in ccsd.teardown() {
                left.push(format!("{what} is still alive"));
            }
        }
        if let Some(mut child) = self.registry.take() {
            end("the node registry", &mut child);
        }
        if let Some(server) = self.server.take() {
            let cgroup = server.cgroup().to_path_buf();
            drop(server);
            say(format_args!(
                "stopped the fastenv server, cgroup {}",
                cgroup.display()
            ));
            if cgroup.exists() {
                left.push(format!("the cgroup {} remains", cgroup.display()));
            }
        }
        match remove_root(&self.root) {
            Ok(()) => say(format_args!("removed {}", self.root.display())),
            Err(e) => left.push(format!("cannot remove {}: {e}", self.root.display())),
        }
        let me = std::process::id();
        let alive = wait_gone(|| {
            let mut alive = processes_naming(&self.root);
            alive.extend(descendants(me));
            alive
        });
        let ours: BTreeSet<u32> = descendants(me).into_iter().map(|p| p.0).collect();
        for (pid, command) in alive {
            left.push(format!("process {pid} is still alive: {command}"));
            // A process this run started is ended. Another that only names the root is left alone.
            if ours.contains(&pid) {
                signal(pid, libc::SIGKILL);
            }
        }
        for what in &left {
            say(format_args!("error: {what}"));
        }
        left
    }
}

impl Drop for Dev {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// `run` and `hold`: the run lives in this process.
fn foreground(args: &Args, root: &Path, inputs: Inputs) -> ExitCode {
    let mut dev = match Dev::new(root, inputs, false) {
        Ok(d) => d,
        Err(e) => {
            say(format_args!("error: {e}"));
            return ExitCode::from(1);
        }
    };
    let outcome = dev.bring_up().and_then(|()| {
        if args.mode == Mode::Run {
            return dev.check(&args.check);
        }
        dev.listen_for_status();
        print_root(root);
        say("up. Ctrl-C or melt dev stop ends the run");
        dev.wait().map(|()| 0)
    });
    if let Err(e) = &outcome {
        say(format_args!("error: {e}"));
    }
    let left = dev.teardown();
    match outcome {
        Ok(code) if left.is_empty() => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        _ => ExitCode::from(1),
    }
}

/// `melt dev up`: start the supervisor in a session of its own, relay its log until it says the deployment is up,
/// then print the root and return.
fn up(args: &Args, root: &Path) -> ExitCode {
    match start_supervisor(args, root) {
        Ok(true) => {
            print_root(root);
            ExitCode::SUCCESS
        }
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            say(format_args!("error: {e}"));
            let _ = remove_root(root);
            ExitCode::from(1)
        }
    }
}

/// `Ok(true)` once the supervisor says the deployment is up. `Ok(false)` when it ended first, having torn down.
/// `Err` when it never started.
fn start_supervisor(args: &Args, root: &Path) -> Result<bool, String> {
    make_root(root, true)?;
    let log = root.join(LOG);
    let write = append(&log)?;
    // Held open, so the log of a run that removed its root is still read to its end.
    let mut read = fs::File::open(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let absolute = |p: &Path| std::path::absolute(p).map_err(|e| format!("{}: {e}", p.display()));
    let mut cmd = Command::new(own_binary()?);
    cmd.args(["dev", "supervise"])
        .arg(absolute(&args.spec)?)
        .arg("--root")
        .arg(root)
        .arg("--relay")
        .arg(absolute(&args.relay)?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(write);
    if let Some(file) = &args.ccsd_policy {
        cmd.arg("--ccsd-policy").arg(absolute(file)?);
    }
    if let Some(dir) = &args.init_host {
        cmd.arg("--init-host").arg(dir);
    }
    // The CCSD path and the file's name. The refusals read the file, so the value holds a `=`.
    if let Some((path, file)) = args.first_admin.as_deref().and_then(|a| a.split_once('=')) {
        let mut value = std::ffi::OsString::from(format!("{path}="));
        value.push(absolute(Path::new(file))?);
        cmd.arg("--first-admin").arg(value);
    }
    // SAFETY: setsid and pthread_sigmask are async-signal-safe. The supervisor outlives this process and its
    // terminal, and starts with the ending signals held.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            mask_signals(libc::SIG_BLOCK)
        });
    }
    let signals = |e: io::Error| format!("signals: {e}");
    mask_signals(libc::SIG_BLOCK).map_err(signals)?;
    let spawned = cmd.spawn();
    mask_signals(libc::SIG_UNBLOCK).map_err(signals)?;
    let mut child = spawned.map_err(|e| format!("start the supervisor: {e}"))?;
    let out = child.stdout.take().ok_or("the supervisor has no stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        if BufReader::new(out).read_line(&mut line).is_ok() {
            let _ = tx.send(line);
        }
    });
    let mut relay_log = move || {
        let _ = io::copy(&mut read, &mut io::stderr());
    };
    let mut forwarded: Option<Instant> = None;
    loop {
        relay_log();
        match rx.recv_timeout(POLL) {
            // A run this process was asked to end is not reported up: the signal is passed on below.
            Ok(line) if line == "up\n" && interrupted().is_ok() => {
                relay_log();
                return Ok(true);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The channel closed without the word: the supervisor is ending.
            _ => std::thread::sleep(POLL),
        }
        if let Some(status) = ended(&mut child) {
            relay_log();
            say(format_args!("error: the supervisor ended ({status})"));
            // It refused, so it made nothing and the root is this process's to remove.
            if status.code() == Some(2) {
                let _ = remove_root(root);
            }
            if root.exists() {
                say(format_args!("error: {} remains", root.display()));
            }
            return Ok(false);
        }
        if interrupted().is_err() && forwarded.is_none_or(|at| at.elapsed() >= FORWARD_EVERY) {
            signal(child.id(), libc::SIGTERM);
            forwarded = Some(Instant::now());
        }
    }
}

/// The process `melt dev up` leaves: bring the run up in `root`, say so on stdout, and hold it. Its stdout is the
/// channel to `up` and nothing else: everything it and its children print goes to the log on stderr.
fn supervise(root: &Path, inputs: Inputs) -> ExitCode {
    // SAFETY: F_DUPFD_CLOEXEC returns a new descriptor this function owns. dup2 replaces stdout with stderr.
    let status = unsafe {
        let fd = libc::fcntl(io::stdout().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10);
        if fd < 0 || libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) < 0 {
            say(format_args!("error: {}", io::Error::last_os_error()));
            let _ = remove_root(root);
            return ExitCode::from(1);
        }
        fs::File::from_raw_fd(fd)
    };
    let mut dev = match Dev::new(root, inputs, true) {
        Ok(d) => d,
        Err(e) => {
            say(format_args!("error: {e}"));
            let _ = remove_root(root);
            return ExitCode::from(1);
        }
    };
    let outcome = dev.bring_up().and_then(|()| {
        dev.listen_for_status();
        say("up. melt dev stop ends the run");
        let mut status = status;
        status
            .write_all(b"up\n")
            .map_err(|e| format!("tell melt dev up: {e}"))?;
        drop(status);
        dev.wait()
    });
    if let Err(e) = &outcome {
        say(format_args!("error: {e}"));
    }
    let left = dev.teardown();
    if outcome.is_ok() && left.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// `melt dev stop <root>`: end the process that holds the run, which tears it down, and check that it did.
fn stop(root: &Path) -> ExitCode {
    let root = match absolute_root(root) {
        Ok(r) => r,
        Err(e) => return refused(&format!("stop: {}: {e}", root.display())),
    };
    let path = root.join(RECORD);
    let record = match read_record(&path) {
        Ok(r) => r,
        Err(e) => {
            return refused(&format!(
                "stop: {} holds no dev run: {}: {e}",
                root.display(),
                path.display()
            ))
        }
    };
    let Some((pid, start)) = recorded_process(&record) else {
        return refused(&format!("stop: {} names no process", path.display()));
    };
    let holds = || holds_run(&record, pid, start);
    if !holds() {
        eprintln!(
            "error: the process {pid} of the run is gone and {} remains: nothing tears it down",
            root.display()
        );
        return ExitCode::from(1);
    }
    signal(pid, libc::SIGTERM);
    let deadline = Instant::now() + STOP_WAIT;
    while holds() {
        if Instant::now() >= deadline {
            eprintln!(
                "error: the process {pid} of the run still runs {} s after the stop",
                STOP_WAIT.as_secs()
            );
            return ExitCode::from(1);
        }
        std::thread::sleep(POLL);
    }
    let mut left = Vec::new();
    if root.exists() {
        left.push(format!("{} remains", root.display()));
    }
    for (pid, command) in wait_gone(|| processes_naming(&root)) {
        left.push(format!("process {pid} is still alive: {command}"));
    }
    for what in &left {
        eprintln!("error: {what}");
    }
    if left.is_empty() {
        say(format_args!("stopped the run of {}", root.display()));
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

// ---- status -------------------------------------------------------------------------------------

/// `melt dev status <root>`: ask the process that holds the live run in `root` whether each unscaled service of the
/// spec the run rendered is ready, and print each `pg_rotation` entry's broker line ([`rotation_lines`]). Exit 0
/// only when the holder answers that each service is ready and each of those lines says `broker serving`. That is no
/// full health check: no query goes through a broker or to a database. Exit 1 when a service is not ready or a line
/// says otherwise, when the root holds no live run, and when no whole answer comes. With `TARGET_DIGEST` set, it
/// exits 1 before it asks unless a service of the rendered spec pins that digest. It makes and changes nothing. The
/// holder's answer is one line, and each entry adds one. The lines that fail come last, so the line
/// `melt runbook step` reports on a failure, the last one, names a failure.
fn status(root: &Path) -> ExitCode {
    let root = match absolute_root(root) {
        Ok(r) => r,
        Err(e) => return refused(&format!("status: {}: {e}", root.display())),
    };
    let live = read_record(&root.join(RECORD)).is_ok_and(|record| {
        recorded_process(&record).is_some_and(|(pid, start)| holds_run(&record, pid, start))
    });
    if !live {
        eprintln!("dev status: no run at {}", root.display());
        return ExitCode::from(1);
    }
    if let Some(target) = std::env::var_os(TARGET_DIGEST) {
        if let Err(e) = rendered_spec(&root).and_then(|spec| require_pinned(&spec, &target)) {
            eprintln!("dev status: {}", e.replace('\n', " "));
            return ExitCode::from(1);
        }
    }
    let answer = match ask_holder(root.join(STATUS_SOCKET), STATUS_REPLY_WAIT) {
        Ok(answer) => (answer == READY, format!("dev status: {answer}")),
        Err(e) => (
            false,
            format!(
                "dev status: no answer from the run at {}: {e}",
                root.display()
            ),
        ),
    };
    let mut lines = vec![answer];
    lines.extend(rotation_lines(&root));
    lines.sort_by_key(|(good, _)| !good);
    for (_, line) in &lines {
        eprintln!("{line}");
    }
    if lines.iter().all(|(good, _)| *good) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// One line for each `pg_rotation` entry of the spec the run in `root` rendered, the one `melt deploy status` prints,
/// and whether it says the broker serves. They come from the run's own files and sockets, which any process of the
/// user reads, so the holder is not asked. A run that rendered no spec yet has none.
fn rotation_lines(root: &Path) -> Vec<(bool, String)> {
    if !root.join(SPEC).exists() {
        return Vec::new();
    }
    let spec = match rendered_spec(root) {
        Ok(spec) => spec,
        Err(e) => return vec![(false, format!("dev status: {}", e.replace('\n', " ")))],
    };
    spec.pg_rotation
        .iter()
        .zip(deploy::pg_rotation::status(&spec))
        .map(|(entry, line)| {
            let serving = format!("pg_rotation {}: broker serving,", entry.role);
            (line.starts_with(&serving), line)
        })
        .collect()
}

/// The answer on `socket`: one whole line and then the end of the stream. Anything else is an error, and so is no end
/// within `wait`, whatever blocks: the connection or a read.
fn ask_holder(socket: PathBuf, wait: Duration) -> Result<String, String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reply = Vec::new();
        let read = UnixStream::connect(socket)
            .and_then(|s| s.take(STATUS_REPLY_MAX).read_to_end(&mut reply));
        let _ = tx.send(read.map(|_| reply));
    });
    let reply = rx
        .recv_timeout(wait)
        .map_err(|_| format!("nothing ended within {} s", wait.as_secs()))?
        .map_err(|e| e.to_string())?;
    let reply = String::from_utf8_lossy(&reply);
    match reply.strip_suffix('\n') {
        Some(line) if !line.is_empty() && !line.contains('\n') => Ok(line.to_owned()),
        _ => Err(format!("a reply that is not one whole line: {reply:?}")),
    }
}

/// What a question to the provider finds: each unscaled service that is not ready, or why it could not be asked.
type Found = Result<Vec<String>, String>;

/// The one line that answers `melt dev status`.
fn answer_line(found: Found) -> String {
    let line = match found {
        Ok(unready) if unready.is_empty() => READY.to_owned(),
        Ok(unready) => format!("not ready: {}", unready.join(", ")),
        Err(e) => format!("error: {e}"),
    };
    line.replace('\n', " ")
}

/// A question the provider has not answered.
struct Question {
    found: mpsc::Receiver<Found>,
    /// When its clients stop waiting for it.
    deadline: Instant,
    clients: Vec<UnixStream>,
}

/// The status socket of a run that `up` or `hold` holds. It is in the root, which only the run's user can enter. Only
/// the holder can ask the provider, because fastenv pins its token to one process, so `melt dev status` connects,
/// sends nothing, and reads one line. The holder blocks on no client and on no question about the services.
struct StatusSocket {
    listener: UnixListener,
    /// The clients of the next question.
    next: Vec<UnixStream>,
    asked: Option<Question>,
    /// How long a question may take.
    within: Duration,
}

impl StatusSocket {
    fn bind(root: &Path, within: Duration) -> Result<StatusSocket, String> {
        let path = root.join(STATUS_SOCKET);
        let at = |e: io::Error| format!("{}: {e}", path.display());
        let listener = UnixListener::bind(&path).map_err(at)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(at)?;
        listener.set_nonblocking(true).map_err(at)?;
        Ok(StatusSocket {
            listener,
            next: Vec::new(),
            asked: None,
            within,
        })
    }

    /// One turn: take the clients that came, put one question to the provider for them with `ask`, and answer them
    /// when it has. A client is answered only by a question put after it came. It never blocks, and at most one
    /// question is out: while one is late, each client is told so.
    fn serve(&mut self, ask: impl FnOnce() -> mpsc::Receiver<Found>) {
        for _ in 0..STATUS_WAITING {
            let Ok((client, _)) = self.listener.accept() else {
                break;
            };
            // A write to a client that reads nothing fails at once instead of waiting for it.
            if self.next.len() < STATUS_WAITING && client.set_nonblocking(true).is_ok() {
                self.next.push(client);
            }
        }
        if let Some(question) = &mut self.asked {
            let late = Instant::now() >= question.deadline;
            match question.found.try_recv() {
                // An answer that comes late is dropped: its clients were told, or are closed with none.
                Ok(found) => {
                    if !late {
                        answer(&mut question.clients, &answer_line(found));
                    }
                    self.asked = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let none = Err("the question to the provider ended with no answer".into());
                    answer(&mut question.clients, &answer_line(none));
                    self.asked = None;
                }
                Err(mpsc::TryRecvError::Empty) if late => {
                    let within = self.within.as_secs();
                    let silent = Err(format!("the provider did not answer within {within} s"));
                    question.clients.append(&mut self.next);
                    answer(&mut question.clients, &answer_line(silent));
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.asked.is_none() && !self.next.is_empty() {
            self.asked = Some(Question {
                found: ask(),
                deadline: Instant::now() + self.within,
                clients: std::mem::take(&mut self.next),
            });
        }
    }
}

/// Send `line` to each client and close it. A client that does not take it gets a short reply, which it reads as none.
fn answer(clients: &mut Vec<UnixStream>, line: &str) {
    for mut client in clients.drain(..) {
        let _ = client.write_all(format!("{line}\n").as_bytes());
    }
}

/// The spec the run in `root` rendered, which it deploys.
fn rendered_spec(root: &Path) -> Result<Spec, String> {
    let path = root.join(SPEC);
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("cannot read the rendered spec {}: {e}", path.display()))?;
    Spec::parse(&text)
}

/// Each unscaled service of the run's rendered spec that the provider does not report ready, with what it reports.
/// It reads the spec and asks as `melt deploy status` does, with the token of the deploy that the spec names, which
/// the server takes only from the process that holds the run.
fn unready(root: &Path) -> Found {
    let spec = rendered_spec(root)?;
    // A scaled service is no service of the deploy: its replicas are the scheduler's.
    let want = native_deploy::desired(&spec).map_err(|why| why.join("; "))?;
    if want.services.is_empty() {
        return Ok(Vec::new());
    }
    let backend = native_deploy::connect(&spec)?;
    let mut found = Vec::new();
    for service in &want.services {
        let name = &service.name;
        let scope = Scope {
            deployment_id: want.deployment.clone(),
            service_id: ServiceId::parse(name).map_err(|e| format!("{name}: {e}"))?,
        };
        let seen = backend
            .snapshot(&scope)
            .map_err(|e| format!("snapshot of {name}: {e}"))?
            .services
            .into_iter()
            .find(|v| v.scope.service_id == scope.service_id)
            .map(|v| (v.lifecycle, v.health));
        if let Some(why) = not_ready(seen, service.spec.readiness.is_some()) {
            found.push(format!("{name} ({why})"));
        }
    }
    Ok(found)
}

/// What the provider reports of a service that is not ready, and `None` for one that is. The rule is the one of the
/// deploy's health gate: running and healthy, or running with no readiness probe declared and not seen unhealthy.
fn not_ready(seen: Option<(Lifecycle, HealthState)>, probed: bool) -> Option<String> {
    match seen {
        Some((Lifecycle::Running, HealthState::Healthy)) => None,
        Some((Lifecycle::Running, health)) if !probed && health != HealthState::Unhealthy => None,
        Some((lifecycle, health)) => Some(format!("{lifecycle:?}/{health:?}")),
        None => Some("the provider has no such service".into()),
    }
}

// ---- files and processes ------------------------------------------------------------------------

/// `root`, absolute and with no trailing slash, as the processes of a run name it.
fn absolute_root(root: &Path) -> io::Result<PathBuf> {
    Ok(std::path::absolute(root)?.components().collect())
}

/// The run record at `path`.
fn read_record(path: &Path) -> Result<Value, String> {
    fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
}

/// The process a run record names, as its pid and start time.
fn recorded_process(record: &Value) -> Option<(u32, u64)> {
    let pid = record["pid"].as_u64().and_then(|p| u32::try_from(p).ok())?;
    Some((pid, record["start_time"].as_u64()?))
}

/// Whether the process the record names still runs, in the boot that recorded it. Then the run is live.
fn holds_run(record: &Value, pid: u32, start: u64) -> bool {
    record["boot_id"] == json!(boot_id()) && start_time(pid) == Some(start)
}

/// The runtime root alone on stdout, for a caller that reads it.
fn print_root(root: &Path) {
    let mut out = io::stdout();
    let _ = writeln!(out, "{}", root.display()).and_then(|()| out.flush());
}

/// Make `root`, mode 0700. With `may_exist`, take the directory that is there: one the refusals found empty, or
/// the one `melt dev up` made.
fn make_root(root: &Path, may_exist: bool) -> Result<(), String> {
    let at = |e: io::Error| format!("{}: {e}", root.display());
    if let Some(parent) = root.parent() {
        fs::create_dir_all(parent).map_err(at)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => Ok(()),
        Err(e) if may_exist && e.kind() == io::ErrorKind::AlreadyExists => {
            fs::set_permissions(root, fs::Permissions::from_mode(0o700)).map_err(at)
        }
        Err(e) => Err(at(e)),
    }
}

/// Remove the root. fastenv seals the trees it pins read-only, so each directory is made writable first.
fn remove_root(root: &Path) -> io::Result<()> {
    fn unseal(dir: &Path) {
        if fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                unseal(&entry.path());
            }
        }
    }
    unseal(root);
    match fs::remove_dir_all(root) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Write `text` to `path`, mode 0600, replacing an earlier file in one rename.
fn write_private(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension("new");
    let _ = fs::remove_file(&tmp);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&tmp, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn append(path: &Path) -> Result<fs::File, String> {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The last lines of a log, for an error that would otherwise go with the root.
fn tail(log: &Path) -> String {
    let text = fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(12)..].join("\n")
}

/// Copy a child's output into the log, line by line, until it closes. The channel gets one message when a line is
/// exactly `wanted`.
fn watch_for(
    from: Option<impl Read + Send + 'static>,
    log: &fs::File,
    wanted: &'static str,
) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    if let (Some(from), Ok(mut log)) = (from, log.try_clone()) {
        std::thread::spawn(move || {
            let mut from = BufReader::new(from);
            let mut line = Vec::new();
            while from.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                let _ = log.write_all(&line);
                // The scheduler stamps each line with the time ([`crate::scheduler_wiring::stamped`]).
                let text = String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(&line));
                if crate::scheduler_wiring::unstamped(&text) == wanted {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
    }
    rx
}

/// Copy a child's pipe into the log until it closes.
fn copy_into(from: Option<impl Read + Send + 'static>, log: &fs::File) {
    if let (Some(mut from), Ok(mut log)) = (from, log.try_clone()) {
        std::thread::spawn(move || {
            let _ = io::copy(&mut from, &mut log);
        });
    }
}

/// The running `melt` program, which starts itself again for its other roles.
pub fn own_binary() -> Result<PathBuf, String> {
    std::env::current_exe()
        .map(installed)
        .map_err(|e| format!("cannot name this executable: {e}"))
}

/// The path to start `exe` from. The kernel ends the name of a program whose file was replaced since it started with
/// ` (deleted)`. The new `melt` is at the name without it, and a process that outlives an upgrade starts that one.
fn installed(exe: PathBuf) -> PathBuf {
    match exe.to_str().and_then(|e| e.strip_suffix(" (deleted)")) {
        Some(name) if !exe.exists() => name.into(),
        _ => exe,
    }
}

/// Enroll this process as the deploy principal and write its token.
fn enroll_deploy(server: &ThrowawayServer, plan: &DevPlan, token: &Path) -> Result<(), String> {
    let text = server
        .enroll_self_for(DEPLOY_PRINCIPAL, &plan.grant, TOKEN_TTL)
        .map_err(|e| e.to_string())?;
    write_private(token, &text)
}

fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// The start time of the live process `pid`. `None` when it is gone or a zombie.
fn start_time(pid: u32) -> Option<u64> {
    fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .ok()
        .flatten()
        .map(|o| o.start_time)
}

fn write_record(root: &Path) -> Result<(), String> {
    let pid = std::process::id();
    let record = json!({"pid": pid, "start_time": start_time(pid), "boot_id": boot_id()});
    write_private(&root.join(RECORD), &record.to_string())
}

/// The exit status of a child that has ended.
fn ended(child: &mut Child) -> Option<ExitStatus> {
    child.try_wait().ok().flatten()
}

fn signal(pid: u32, signal: libc::c_int) {
    if let Ok(pid) = libc::pid_t::try_from(pid) {
        if pid > 1 {
            // SAFETY: kill takes any pid and signal. The pid is never 0, 1 or a group.
            unsafe { libc::kill(pid, signal) };
        }
    }
}

/// End a process the run started, and whatever it started: `SIGTERM`, then `SIGKILL` after the grace.
fn end(name: &str, child: &mut Child) {
    let pid = child.id();
    if let Some(status) = ended(child) {
        say(format_args!(
            "stopped {name} (pid {pid}, it had ended: {status})"
        ));
        return;
    }
    let family = descendants(pid);
    signal(pid, libc::SIGTERM);
    let deadline = Instant::now() + END_GRACE;
    while ended(child).is_none() && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    if ended(child).is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    for (pid, command) in family {
        // Still the same program under the same pid.
        if command_of(pid).is_some_and(|now| now == command) {
            signal(pid, libc::SIGKILL);
        }
    }
    say(format_args!("stopped {name} (pid {pid})"));
}

/// The arguments of a process, joined by spaces. `None` when it is gone or has none, as a zombie.
fn command_of(pid: u32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let joined = String::from_utf8_lossy(&raw)
        .trim_end_matches('\0')
        .replace('\0', " ");
    (!joined.is_empty()).then_some(joined)
}

/// The parent of a process, from `/proc/<pid>/stat`.
fn parent_of(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may hold spaces and parentheses. The last ')' ends it.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn pids() -> impl Iterator<Item = u32> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
}

/// Every live process below `root_pid`.
fn descendants(root_pid: u32) -> Vec<(u32, String)> {
    let parents: Vec<(u32, u32)> = pids().filter_map(|p| Some((p, parent_of(p)?))).collect();
    let mut found = vec![root_pid];
    let mut i = 0;
    while i < found.len() {
        let parent = found[i];
        found.extend(parents.iter().filter(|(_, pp)| *pp == parent).map(|p| p.0));
        i += 1;
    }
    found
        .into_iter()
        .skip(1)
        .filter_map(|p| Some((p, command_of(p)?)))
        .collect()
}

/// Whether `command` names `root` as a path of its own, never as the start of a longer name.
fn names_path(command: &str, root: &str) -> bool {
    command.match_indices(root).any(|(at, _)| {
        command[at + root.len()..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    })
}

/// Every process whose arguments name the root, except this one, the processes that started it, and a
/// `melt dev stop` that waits for the run.
fn processes_naming(root: &Path) -> Vec<(u32, String)> {
    let mut mine = BTreeSet::new();
    let mut at = Some(std::process::id());
    while let Some(pid) = at.filter(|p| *p > 0 && mine.insert(*p)) {
        at = parent_of(pid);
    }
    let root = root.display().to_string();
    pids()
        .filter(|p| !mine.contains(p))
        .filter_map(|p| Some((p, command_of(p)?)))
        .filter(|(_, c)| names_path(c, &root) && !c.contains(" dev stop "))
        .collect()
}

/// What `alive` still finds after the processes of a run had time to leave the process table.
fn wait_gone(alive: impl Fn() -> Vec<(u32, String)>) -> BTreeMap<u32, String> {
    let deadline = Instant::now() + GONE_WAIT;
    loop {
        let found: BTreeMap<u32, String> = alive().into_iter().collect();
        if found.is_empty() || Instant::now() >= deadline {
            return found;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::{not_ready, Found, HealthState, Lifecycle, StatusSocket, STATUS_SOCKET};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// A process that outlives an upgrade starts the `melt` that took its file's place.
    #[test]
    fn a_replaced_program_is_started_from_its_own_path() {
        let gone = PathBuf::from("/srv/no-such-dir/melt");
        let marked = PathBuf::from("/srv/no-such-dir/melt (deleted)");
        assert_eq!(super::installed(marked), gone);
        assert_eq!(super::installed(gone.clone()), gone);
    }

    /// Feature `fastenv-deploy-token-from-ccsd`: a dev run keeps its own token file.
    #[test]
    fn a_dev_run_renders_its_own_token_file_over_a_ccsd_source() {
        let spec = "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_ccsd: /melt/fastenv/deploy-token, ccsd_socket: /srv/ccsd/core.sock, deployment: shop}\n";
        let wiring = super::Wiring {
            socket: PathBuf::from("/srv/dev/fastenv.sock"),
            token_file: PathBuf::from("/srv/dev/fastenv.token"),
            registry: "127.0.0.1:1".into(),
        };
        let rendered = super::render(
            spec,
            &PathBuf::from("/srv/dev"),
            &wiring,
            &Default::default(),
        )
        .unwrap();
        let fastenv = rendered["fastenv"].as_object().unwrap();
        assert_eq!(fastenv["token_file"], "/srv/dev/fastenv.token");
        assert!(!fastenv.contains_key("token_ccsd"), "{fastenv:?}");
        assert!(!fastenv.contains_key("ccsd_socket"), "{fastenv:?}");
        assert_eq!(fastenv["deployment"], "shop");
    }

    /// The readiness rule of `melt dev status`. A live run proves what a provider reports: `live_up_*` in
    /// `tests/dev_run.rs`.
    #[test]
    fn status_is_ready_only_for_a_running_service_the_health_gate_would_pass() {
        use HealthState::{Healthy, Starting, Unhealthy, Unobserved};
        let running = |health, probed| not_ready(Some((Lifecycle::Running, health)), probed);
        assert_eq!(running(Healthy, true), None);
        assert_eq!(running(Healthy, false), None);
        assert_eq!(running(Unobserved, false), None);
        for health in [Starting, Unhealthy, Unobserved] {
            assert!(running(health, true).is_some(), "{health:?}");
        }
        assert_eq!(
            running(Unhealthy, false).as_deref(),
            Some("Running/Unhealthy")
        );
        assert_eq!(
            not_ready(Some((Lifecycle::Exited, Healthy)), true).as_deref(),
            Some("Exited/Healthy")
        );
        assert_eq!(
            not_ready(None, true).as_deref(),
            Some("the provider has no such service")
        );
    }

    /// A private run root with a short path under `$HOME/tmp`, removed on drop.
    struct Root(PathBuf);

    impl Root {
        fn new(tag: &str) -> Root {
            let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
            let dir = home
                .join("tmp")
                .join(format!("mdh-{tag}{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Root(dir)
        }

        fn client(&self) -> UnixStream {
            let client = UnixStream::connect(self.0.join(STATUS_SOCKET)).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            client
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// All the client is sent, to the end of the stream.
    fn read(mut client: UnixStream) -> String {
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        reply
    }

    /// A question the provider has already answered.
    fn answered(found: Found) -> mpsc::Receiver<Found> {
        let (tx, rx) = mpsc::channel();
        tx.send(found).unwrap();
        rx
    }

    #[test]
    fn status_holder_answers_each_waiting_client_with_one_whole_line() {
        use std::os::unix::fs::PermissionsExt;
        let root = Root::new("answers");
        let mut socket = StatusSocket::bind(&root.0, Duration::from_secs(30)).unwrap();
        let mode = std::fs::metadata(root.0.join(STATUS_SOCKET))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // No client, no question.
        socket.serve(|| unreachable!("a question with no client"));
        let unready = ["api (Exited/Healthy)", "db (gone)"].map(String::from);
        let cases: [(Found, &str); 3] = [
            (Ok(Vec::new()), "ready\n"),
            (
                Ok(unready.to_vec()),
                "not ready: api (Exited/Healthy), db (gone)\n",
            ),
            (Err("refused:\nno".into()), "error: refused: no\n"),
        ];
        for (found, line) in cases {
            let (first, second) = (root.client(), root.client());
            let mut questions = 0;
            for _ in 0..2 {
                socket.serve(|| {
                    questions += 1;
                    answered(found.clone())
                });
            }
            assert_eq!(questions, 1);
            assert_eq!(read(first), line);
            assert_eq!(read(second), line);
        }
    }

    /// A client that sends and reads nothing, and a provider that answers nothing: each turn returns at once, the
    /// clients are told the provider is late, one question is out at a time, and a late answer reaches no one.
    #[test]
    fn status_holder_never_waits_for_a_silent_client_or_a_hung_provider() {
        let root = Root::new("late");
        let within = Duration::from_millis(200);
        let mut socket = StatusSocket::bind(&root.0, within).unwrap();
        let (late, hung) = mpsc::channel();
        let mut hung = Some(hung);
        let mut turn = |socket: &mut StatusSocket| {
            let before = Instant::now();
            socket.serve(|| hung.take().expect("a second question while one is out"));
            assert!(before.elapsed() < Duration::from_secs(5), "the turn waited");
        };
        let silent = root.client();
        turn(&mut socket);
        turn(&mut socket);
        std::thread::sleep(within * 2);
        turn(&mut socket);
        let told = "error: the provider did not answer within 0 s\n";
        assert_eq!(read(silent), told);
        let next = root.client();
        turn(&mut socket);
        assert_eq!(read(next), told);
        // The answer comes late. It is dropped, and the next client gets a question of its own.
        late.send(Ok(Vec::new())).unwrap();
        turn(&mut socket);
        // The new question must not be late on a loaded host.
        socket.within = Duration::from_secs(30);
        let after = root.client();
        for _ in 0..2 {
            socket.serve(|| answered(Ok(vec!["api (gone)".into()])));
        }
        assert_eq!(read(after), "not ready: api (gone)\n");
    }

    #[test]
    fn status_holder_that_ends_closes_a_waiting_client_with_no_answer() {
        let root = Root::new("ends");
        let mut socket = StatusSocket::bind(&root.0, Duration::from_secs(30)).unwrap();
        let (_unanswered, rx) = mpsc::channel();
        let mut client = root.client();
        client.write_all(b"ignored").unwrap();
        socket.serve(|| rx);
        drop(socket);
        let mut reply = String::new();
        // Closed with unread bytes, the stream ends or is reset. Neither carries an answer.
        let _ = client.read_to_string(&mut reply);
        assert_eq!(reply, "");
        assert!(UnixStream::connect(root.0.join(STATUS_SOCKET)).is_err());
    }
}
