//! A throwaway rootless version 1 server for tests (feature `fastenv-throwaway-rootless-server-for-tests`).
//!
//! Canonical docs: "A throwaway server for tests" in `crates/fastenv/docs/service-seam.md`, and
//! "The typical app profile on the native provider" in `melt/docs/design/deploy.md`.
//!
//! [`ThrowawayServer::start`] opens the same server `fastenv serve --wire-socket` opens
//! (`wire_serve::open_server`, the `NsHold` launcher, the Linux probe), in this process, as this user,
//! on a private socket under a private root and a private cgroup root. Dropping it stops accepting,
//! kills every job in its cgroup root, and removes the root.
//!
//! Restart. [`ThrowawayServer::restart`] stops the server the way a daemon death does (the listener
//! closes, every open connection is cut, the server and its journal lock are released, nothing is
//! flushed on its behalf) and opens a new server on the same root, the same state directory and the same
//! cgroup root, so the new one replays the journal and reconciles the host. Jobs are not killed by the
//! restart: what survives it is what the new server's recovery decides. [`Hooks`] are the only test
//! knobs: a journal fault hook, a lower event retention, and a wrapper around the launcher. A server
//! started with [`ThrowawayServer::start`] has none.
//!
//! Where fastenv-ns comes from. [`Launcher::Named`] takes a path the caller names. [`Launcher::Workspace`]
//! builds the static fastenv-ns from a workspace checkout into a target dir the caller names, the way
//! `scripts/build-fastenv-ns.sh` does. The installed launcher at `grant::GRANT_PATH` is never consulted:
//! a named path that is missing or old is refused by name, never replaced by another binary.
//!
//! What it refuses, each by name and before anything is started: host root, a host with no delegated
//! cgroup v2 subtree, a launcher that does not list every name in [`REQUIRED`], a dynamic build, and a
//! launcher whose `probe` cannot make a user and mount namespace here (the host grant is the operator's
//! one-time step and is not made here).
//!
//! The domain watchdog. A timed job (`limits.wall_clock_secs`) is admitted only while a live domain
//! watchdog holds the server's domain ("The independent domain watchdog, as implemented"). The throwaway
//! server starts that watchdog as its own process, after the server opens, and holds it until it is
//! dropped. The process is this same executable, run again with [`WATCHDOG_DIR_ENV`] set: a hook placed
//! in `.init_array` runs [`crate::watchdog::Supervisor`] before `main` and exits, so a consumer's test
//! binary needs no binary of fastenv's to find. A restart keeps the watchdog, because it is a daemon
//! death and the deadline outlives the daemon. [`ThrowawayServer::stop_watchdog`] is a watchdog death:
//! timed-job admission closes and deadlines already admitted read `Unavailable`.
//! [`ThrowawayServer::start_watchdog`] starts the next generation. The watchdog ends itself when the
//! process that started it is gone, so it never outlives the server's own process.
//!
//! Signals. The watchdog and each job launcher run in a process group of their own, so a terminal's
//! interrupt or hangup reaches only the process that serves. It decides what ends, and its death ends
//! the watchdog and every job.
//!
//! Authority. The server enrolls nobody by itself. [`ThrowawayServer::enroll_self`] enrolls this process
//! as a host controller, and [`ThrowawayServer::spawn_enrolled`] starts a command held behind `/bin/sh`
//! until its process is enrolled and its token written, so the command's own pid is the pinned peer.
//! [`ThrowawayServer::spawn_enrolled_renewing`] also keeps that command's token fresh while it runs.
//!
//! Volumes. [`ThrowawayServer::register_volume`] is `fastenv register-volume` in process: it acts for a
//! controller [`Integrations::controllers`] records, with that record's ceilings, and refuses any other
//! principal by name.
//!
//! CCSD's watcher. With [`Integrations::ccsd`], the server enrolls CCSD's receipt issuer as the operator file's
//! `ccsd` section does, and [`ThrowawayServer::issue_watcher_token`] is `fastenv issue-watcher-token` in process: it
//! issues a watcher token, bound to one process, to a principal that section records among its `watchers`.
//!
//! A consumer crate uses it from its tests with `fastenv` as a dev-dependency at the same pinned tag as
//! its Melt crates. Evidence tier: whatever the run reached; the helper itself proves nothing.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::journal::FaultHook;
use crate::launcher::barrier::HoldLauncher;
use crate::launcher::ns_hold::NsHold;
use crate::socket_grant::{Enrollment, Grant, Peer};
use crate::watcher_token::{IssueRequest, IssuedToken, Record, RegisterVolumeRequest, Registered};
use crate::wire_serve::{
    CcsdConfig, CgroupPlacement, ControllerGrant, HostBind, ImagesConfig, OperatorConfig,
    VolumesConfig,
};
use crate::wire_server::{RecoveryView, Server};

/// The launcher features the throwaway server needs: the barrier protocol, the relay a job's egress and
/// ingress go through, and the pinned image root.
pub const REQUIRED: [&str; 3] = ["barrier", "relay", "pinned-root"];

/// The longest socket path a `sockaddr_un` holds, less the terminating NUL.
const MAX_SOCKET_PATH: usize = 107;

/// Set only on the throwaway server's own watchdog process: the domain directory it takes. A process
/// that starts with it set is that watchdog and nothing else: it never reaches `main`.
pub const WATCHDOG_DIR_ENV: &str = "FASTENV_THROWAWAY_WATCHDOG_DIR";
/// The server's cgroup root as a member reports it in `/proc/<pid>/cgroup` (`CgroupPlacement::reported`).
const WATCHDOG_CGROUP_ENV: &str = "FASTENV_THROWAWAY_WATCHDOG_CGROUP";
/// The pid of the process that started the watchdog. The watchdog runs while that is its parent.
const WATCHDOG_PARENT_ENV: &str = "FASTENV_THROWAWAY_WATCHDOG_PARENT";

/// How long a start waits for the new watchdog to hold the domain and be read as live.
const WATCHDOG_START_WAIT: Duration = Duration::from_secs(20);

// The watchdog entry. It runs before `main` in every executable that links this crate, and does nothing
// unless `WATCHDOG_DIR_ENV` is set, which only `ThrowawayServer::start_watchdog` sets, on the one child
// it starts. Before `main` there is one thread, so the supervisor runs with no fork-safety concern.
#[cfg(target_os = "linux")]
#[used]
#[link_section = ".init_array"]
static WATCHDOG_ENTRY: extern "C" fn() = watchdog_entry;

extern "C" fn watchdog_entry() {
    let Some(dir) = std::env::var_os(WATCHDOG_DIR_ENV) else {
        return;
    };
    // This process is a watchdog whatever happens next: it never falls through to the program's main.
    std::process::exit(watchdog_main(PathBuf::from(dir)));
}

/// The throwaway server's watchdog process. Takes the domain at `dir` and supervises it while the
/// process that started it is its parent. Exits 0 when that process is gone, 3 on a refusal.
fn watchdog_main(dir: PathBuf) -> i32 {
    let fail = |what: String| {
        eprintln!("throwaway watchdog: {what}");
        3
    };
    let Ok(reported) = std::env::var(WATCHDOG_CGROUP_ENV) else {
        return fail(format!("{WATCHDOG_CGROUP_ENV} is not set"));
    };
    let Some(parent) = std::env::var(WATCHDOG_PARENT_ENV)
        .ok()
        .and_then(|p| p.parse::<libc::pid_t>().ok())
    else {
        return fail(format!("{WATCHDOG_PARENT_ENV} is not a pid"));
    };
    // SAFETY: getuid and getppid cannot fail.
    if unsafe { libc::getuid() } == 0 {
        return fail("the watchdog never runs as host root".into());
    }
    let parent_alive = || unsafe { libc::getppid() } == parent;
    if !parent_alive() {
        return fail(format!("the process {parent} that started it is gone"));
    }
    let boot = match crate::launcher::barrier::host_boot_id() {
        Ok(b) => b,
        Err(e) => return fail(format!("boot id: {e}")),
    };
    let probe = crate::recovery::LinuxProbe::new(Path::new("/sys/fs/cgroup"), &reported);
    let dog = match crate::watchdog::Supervisor::open(
        &dir,
        &boot,
        Box::new(probe),
        Arc::new(crate::journal::SystemClock),
        crate::watchdog::Settings::default(),
    ) {
        Ok(d) => d,
        Err(e) => return fail(format!("{}: {e}", dir.display())),
    };
    eprintln!(
        "throwaway watchdog: holds {} at epoch {}",
        dog.dir().display(),
        dog.epoch()
    );
    dog.run_while(parent_alive);
    0
}

/// Where fastenv-ns comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launcher {
    /// A fastenv-ns binary at this path, used as is.
    Named(PathBuf),
    /// Build `fastenv-ns` from the workspace whose root `Cargo.toml` is in `workspace`, into `target_dir`.
    Workspace {
        workspace: PathBuf,
        target_dir: PathBuf,
    },
}

/// The operator integrations a test may hand the server. Each is absent unless named, and an absent
/// one is refused by the server as unsupported, exactly as under `fastenv serve`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Integrations {
    /// Read-only host paths a job with no admitted image sees, as in the operator file. Default: none.
    #[serde(default)]
    pub host_binds: Vec<HostBind>,
    #[serde(default)]
    pub images: Option<ImagesConfig>,
    #[serde(default)]
    pub volumes: Option<VolumesConfig>,
    #[serde(default)]
    pub worker_max: BTreeMap<String, u64>,
    /// The bounded TCP relay table: every endpoint a spec may name in `network.egress` or
    /// `network.ingress`, and every readiness endpoint. Absent: a spec that names one is refused.
    #[serde(default)]
    pub relay: Option<Vec<crate::relay::Declared>>,
    /// A recorded `Native` run (`conformance::native::NativeRun`, as `NativeRun::write_to` writes it).
    /// The server advertises that run's profile only when the run passes the profile-evidence gate
    /// (`native_foundation::proven_profile`) against this server's own launcher, checked again at each
    /// open. A run that does not pass refuses the server by name: no profile is advertised from it.
    /// Absent: the server advertises `native-worker` only.
    #[serde(default)]
    pub profile_evidence: Option<PathBuf>,
    /// The operator-owned controllers record, as in the operator file: the principals
    /// [`ThrowawayServer::register_volume`] acts for, each with its volume prefixes and ceilings.
    /// Absent: no principal is recorded, and every registration is refused.
    #[serde(default)]
    pub controllers: BTreeMap<String, ControllerGrant>,
    /// CCSD's enrolled receipt issuer and the record of its watcher principals, as the operator file's `ccsd`
    /// section. Absent: no `ccsd-proxy` job is served, no principal is a recorded watcher, and no watcher token is
    /// issued.
    #[serde(default)]
    pub ccsd: Option<CcsdConfig>,
}

impl Integrations {
    /// Read the integrations from a JSON file. Unknown fields are refused.
    pub fn read(path: &Path) -> Result<Integrations, Refusal> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Refusal::Config(format!("{}: {e}", path.display())))?;
        serde_json::from_str(&text).map_err(|e| Refusal::Config(format!("{}: {e}", path.display())))
    }
}

/// What a throwaway server needs.
#[derive(Debug, Clone)]
pub struct Options {
    pub launcher: Launcher,
    /// A directory the private root is made under. Never `/tmp` by default: the caller names it.
    pub parent: PathBuf,
    pub integrations: Integrations,
}

/// Wraps the launcher a server starts jobs with.
pub type WrapLauncher = Arc<dyn Fn(Arc<dyn HoldLauncher>) -> Arc<dyn HoldLauncher> + Send + Sync>;

/// The test knobs a throwaway server opens its wire server with, at start and again at each restart.
/// The default sets none, which is exactly the server `fastenv serve` opens.
#[derive(Clone, Default)]
pub struct Hooks {
    /// The journal's fault hook: a crash or a torn write at one record kind and point.
    pub journal_fault: Option<FaultHook>,
    /// The journal's event retention, when it is not `journal::DEFAULT_MAX_EVENTS`.
    pub max_events: Option<usize>,
    /// A wrapper around the launcher, for a harness that observes each launch.
    pub wrap_launcher: Option<WrapLauncher>,
    /// A profile the server offers as a candidate under trial: it is advertised so the catalog runner
    /// runs the profile's positive cases against this server, and the run that results is the only
    /// thing that can make a later server advertise it (`Integrations::profile_evidence`). A trial is
    /// never evidence by itself, and `native_foundation::accept_profiles` refuses a server advertising
    /// a profile with no passing run.
    pub trial_profile: Option<String>,
    /// A protection the wire server turns off, for a defeat run. Debug builds only.
    #[cfg(debug_assertions)]
    pub defeat: Option<crate::wire_server::Defeat>,
}

impl fmt::Debug for Hooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hooks")
            .field("journal_fault", &self.journal_fault.is_some())
            .field("max_events", &self.max_events)
            .field("wrap_launcher", &self.wrap_launcher.is_some())
            .field("trial_profile", &self.trial_profile)
            .finish_non_exhaustive()
    }
}

/// Why the throwaway server did not start, or a client could not be enrolled. Each names its cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The helper never runs as host root.
    HostRoot,
    /// No cgroup v2 subtree is delegated to this uid.
    NoDelegation(String),
    /// Building fastenv-ns from the workspace failed.
    Build(String),
    /// The named launcher cannot be run or does not answer `features`.
    LauncherUnreadable { path: PathBuf, why: String },
    /// The launcher lacks these required features. It is never replaced by another binary.
    LacksFeatures {
        path: PathBuf,
        missing: Vec<&'static str>,
        listed: Vec<String>,
    },
    /// The launcher has a dynamic loader.
    Dynamic(PathBuf),
    /// The launcher's probe could not make a user and mount namespace here.
    NoGrant {
        path: PathBuf,
        step: String,
        errno: String,
    },
    /// The private socket path is too long for a unix socket address.
    SocketPathTooLong(PathBuf),
    /// The integrations file or a path in it is unusable.
    Config(String),
    /// The server did not open.
    Open(String),
    /// A client could not be enrolled or its token written.
    Enroll(String),
    /// The server could not be stopped and opened again on its root.
    Restart(String),
    /// The recorded run named as profile evidence does not pass the profile-evidence gate.
    ProfileEvidence(String),
    /// The domain watchdog did not start, or did not come to hold the domain.
    Watchdog(String),
}

impl Refusal {
    /// The short name a test prints and asserts on.
    pub fn name(&self) -> &'static str {
        match self {
            Refusal::HostRoot => "host-root",
            Refusal::NoDelegation(_) => "no-cgroup-delegation",
            Refusal::Build(_) => "launcher-build-failed",
            Refusal::LauncherUnreadable { .. } => "launcher-unreadable",
            Refusal::LacksFeatures { .. } => "launcher-lacks-features",
            Refusal::Dynamic(_) => "launcher-not-static",
            Refusal::NoGrant { .. } => "no-host-grant",
            Refusal::SocketPathTooLong(_) => "socket-path-too-long",
            Refusal::Config(_) => "integrations",
            Refusal::Open(_) => "server-open",
            Refusal::Enroll(_) => "enroll",
            Refusal::Restart(_) => "restart",
            Refusal::ProfileEvidence(_) => "profile-evidence",
            Refusal::Watchdog(_) => "watchdog",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "throwaway fastenv server refused ({}): ", self.name())?;
        match self {
            Refusal::HostRoot => f.write_str("it never runs as host root"),
            Refusal::NoDelegation(why) => f.write_str(why),
            Refusal::Build(why) => f.write_str(why),
            Refusal::LauncherUnreadable { path, why } => write!(f, "{}: {why}", path.display()),
            Refusal::LacksFeatures {
                path,
                missing,
                listed,
            } => write!(
                f,
                "{} lacks {} (it lists {}); it is not replaced by the installed launcher",
                path.display(),
                missing.join(", "),
                listed.join(" ")
            ),
            Refusal::Dynamic(path) => write!(
                f,
                "{} has a dynamic loader; fastenv-ns must be a static build",
                path.display()
            ),
            Refusal::NoGrant { path, step, errno } if path != Path::new(crate::grant::GRANT_PATH) => {
                write!(
                    f,
                    "{} cannot make a user and mount namespace on this host ({step}: {errno}); the \
                     AppArmor userns profile grants only {}, so a launcher at any other path, such as a \
                     fresh build under a cargo target dir, cannot. Use the installed launcher: set \
                     FASTENV_HOST_GRANT=1 (tests) or FASTENV_THROWAWAY_NS=<path> (a launcher the host \
                     grants)",
                    path.display(),
                    crate::grant::GRANT_PATH
                )
            }
            Refusal::NoGrant { path, step, errno } => write!(
                f,
                "{} cannot make a user and mount namespace on this host ({step}: {errno}); the host \
                 grant for that path is the operator's step (scripts/fastenv-host-grant.sh)",
                path.display()
            ),
            Refusal::SocketPathTooLong(p) => write!(
                f,
                "{} is longer than {MAX_SOCKET_PATH} bytes; name a shorter parent",
                p.display()
            ),
            Refusal::Config(why)
            | Refusal::Open(why)
            | Refusal::Enroll(why)
            | Refusal::Restart(why)
            | Refusal::ProfileEvidence(why)
            | Refusal::Watchdog(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Refusal {}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// How long a stop waits for every holder of the old server to let go, so its journal lock is free.
const RELEASE_WAIT: Duration = Duration::from_secs(15);

/// The open connections of one server instance, by a serial, so a stop can cut each.
type Conns = Arc<Mutex<BTreeMap<u64, UnixStream>>>;

/// One open instance of the server on the root.
struct Live {
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    conns: Conns,
}

impl Live {
    /// Stop as a daemon death does: stop accepting, cut every connection, and wait until nothing holds
    /// the server, so its journal lock is released. Returns how many references were still held when
    /// the wait ran out; zero means the server is gone.
    fn halt(mut self) -> usize {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        for s in self
            .conns
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
        {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        let deadline = Instant::now() + RELEASE_WAIT;
        while Arc::strong_count(&self.server) > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let held = Arc::strong_count(&self.server) - 1;
        drop(self.server);
        held
    }
}

/// A running throwaway server. Dropping it tears it down.
pub struct ThrowawayServer {
    root: PathBuf,
    socket: PathBuf,
    launcher: PathBuf,
    boot_id: String,
    placement: CgroupPlacement,
    opts: Options,
    live: Mutex<Option<Live>>,
    /// The domain watchdog this server started and holds, as its own process.
    watchdog: Mutex<Option<Child>>,
}

impl fmt::Debug for ThrowawayServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThrowawayServer")
            .field("root", &self.root)
            .field("socket", &self.socket)
            .field("launcher", &self.launcher)
            .field("cgroup", &self.placement.root)
            .finish_non_exhaustive()
    }
}

/// Resolve the launcher: build it or take the named path. Then check its features and that it is
/// static. Never consults `grant::GRANT_PATH`.
pub fn resolve_launcher(launcher: &Launcher) -> Result<PathBuf, Refusal> {
    let path = match launcher {
        Launcher::Named(p) => p.clone(),
        Launcher::Workspace {
            workspace,
            target_dir,
        } => build_launcher(workspace, target_dir)?,
    };
    check_features(&path)?;
    if has_interpreter(&path).map_err(|e| Refusal::LauncherUnreadable {
        path: path.clone(),
        why: e.to_string(),
    })? {
        return Err(Refusal::Dynamic(path));
    }
    Ok(path)
}

/// The required features `path` does not list, refused by name.
pub fn check_features(path: &Path) -> Result<Vec<String>, Refusal> {
    if !path.is_file() {
        return Err(Refusal::LauncherUnreadable {
            path: path.to_path_buf(),
            why: "no such file".into(),
        });
    }
    let ns = NsHold::observe(path, PathBuf::new(), PathBuf::new());
    let listed: Vec<String> = match ns.features() {
        Ok(f) => f.to_vec(),
        Err(why) => {
            return Err(Refusal::LauncherUnreadable {
                path: path.to_path_buf(),
                why: why.to_owned(),
            })
        }
    };
    let missing: Vec<&'static str> = REQUIRED
        .iter()
        .copied()
        .filter(|r| !listed.iter().any(|x| x == r))
        .collect();
    if !missing.is_empty() {
        return Err(Refusal::LacksFeatures {
            path: path.to_path_buf(),
            missing,
            listed,
        });
    }
    Ok(listed)
}

/// Build the static fastenv-ns, as `scripts/build-fastenv-ns.sh` does, into `target_dir`.
fn build_launcher(workspace: &Path, target_dir: &Path) -> Result<PathBuf, Refusal> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let host = Command::new(&rustc)
        .arg("-vV")
        .output()
        .map_err(|e| Refusal::Build(format!("rustc -vV: {e}")))?;
    let triple = String::from_utf8_lossy(&host.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("host: ").map(str::to_owned))
        .ok_or_else(|| Refusal::Build("rustc -vV names no host triple".into()))?;
    let flags = format!(
        "{} -C target-feature=+crt-static",
        std::env::var("RUSTFLAGS").unwrap_or_default()
    );
    let out = Command::new(&cargo)
        .current_dir(workspace)
        .args(["build", "-p", "fastenv", "--bin", "fastenv-ns", "--target"])
        .arg(&triple)
        .env("CARGO_TARGET_DIR", target_dir)
        .env("RUSTFLAGS", flags.trim())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Refusal::Build(format!("cargo build fastenv-ns: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.lines().rev().take(20).collect();
        return Err(Refusal::Build(format!(
            "cargo build -p fastenv --bin fastenv-ns in {} exited {:?}: {}",
            workspace.display(),
            out.status.code(),
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        )));
    }
    Ok(target_dir.join(&triple).join("debug").join("fastenv-ns"))
}

/// Whether the ELF file at `path` asks for a program interpreter (a dynamic loader).
pub fn has_interpreter(path: &Path) -> io::Result<bool> {
    let mut b = Vec::new();
    std::fs::File::open(path)?.read_to_end(&mut b)?;
    let bad = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "not a 64-bit little-endian ELF file",
        )
    };
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[4] != 2 || b[5] != 1 {
        return Err(bad());
    }
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let phoff = u64::from_le_bytes(b[0x20..0x28].try_into().unwrap()) as usize;
    let (phentsize, phnum) = (u16_at(0x36), u16_at(0x38));
    for i in 0..phnum {
        let at = phoff + i * phentsize;
        let Some(t) = b.get(at..at + 4) else {
            return Err(bad());
        };
        // PT_INTERP
        if u32::from_le_bytes(t.try_into().unwrap()) == 3 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether this process is under a cgroup v2 subtree delegated to its uid.
fn check_delegation() -> Result<(), Refusal> {
    let mine = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    match crate::run_cgroup::delegation_root(&mine, Path::new("/sys/fs/cgroup")) {
        Some(_) => Ok(()),
        None => Err(Refusal::NoDelegation(
            "this process is not under a cgroup v2 subtree delegated to its uid (user@UID.service)"
                .into(),
        )),
    }
}

/// Every check a start makes of the host and the launcher, for a caller that must refuse before it
/// makes anything of its own: not host root, a launcher that lists [`REQUIRED`] and is static, a
/// delegated cgroup v2 subtree, and the launcher's probe. Returns the launcher's path.
pub fn check_host(launcher: &Launcher) -> Result<PathBuf, Refusal> {
    // SAFETY: getuid cannot fail.
    if unsafe { libc::getuid() } == 0 {
        return Err(Refusal::HostRoot);
    }
    let path = resolve_launcher(launcher)?;
    check_delegation()?;
    probe(&path)?;
    Ok(path)
}

/// Run the launcher's own probe. It is the only process here that makes a namespace.
fn probe(path: &Path) -> Result<(), Refusal> {
    let out = Command::new(path)
        .arg("probe")
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Refusal::LauncherUnreadable {
            path: path.to_path_buf(),
            why: format!("probe: {e}"),
        })?;
    let line = String::from_utf8_lossy(&out.stdout);
    match crate::ns::parse_probe_line(&line) {
        Some(Ok(())) => Ok(()),
        Some(Err((step, e))) => Err(Refusal::NoGrant {
            path: path.to_path_buf(),
            step: step.name().to_owned(),
            errno: crate::ns::errno_name(e),
        }),
        None => Err(Refusal::NoGrant {
            path: path.to_path_buf(),
            step: "probe".into(),
            errno: format!("unparsed reply {:?}", line.trim()),
        }),
    }
}

impl ThrowawayServer {
    /// Start a throwaway server. Every check runs before anything is created, cheapest first.
    pub fn start(opts: &Options) -> Result<ThrowawayServer, Refusal> {
        Self::start_with(opts, &Hooks::default())
    }

    /// Start a throwaway server whose wire server opens with `hooks`. Only a test harness sets one.
    pub fn start_with(opts: &Options, hooks: &Hooks) -> Result<ThrowawayServer, Refusal> {
        // SAFETY: getuid cannot fail.
        if unsafe { libc::getuid() } == 0 {
            return Err(Refusal::HostRoot);
        }
        // A named launcher costs nothing to check, so it is refused first. A workspace build is the
        // expensive step, so it waits until the host is known to have a delegated cgroup.
        let named = match &opts.launcher {
            Launcher::Named(_) => Some(resolve_launcher(&opts.launcher)?),
            Launcher::Workspace { .. } => None,
        };
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let tag = format!("{}-{n}", std::process::id());
        let root = opts.parent.join(format!("fe-{tag}"));
        let socket = root.join("v1.sock");
        if socket.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(Refusal::SocketPathTooLong(socket));
        }
        check_delegation()?;
        let launcher = match named {
            Some(p) => p,
            None => resolve_launcher(&opts.launcher)?,
        };
        probe(&launcher)?;
        let boot_id = crate::launcher::barrier::host_boot_id()
            .map_err(|e| Refusal::Open(format!("boot id: {e}")))?;

        std::fs::create_dir_all(&opts.parent)
            .map_err(|e| Refusal::Open(format!("{}: {e}", opts.parent.display())))?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .map_err(|e| Refusal::Open(format!("{}: {e}", root.display())))?;
        let placement =
            match crate::wire_serve::delegated_placement_named(&format!("fastenv-throwaway-{tag}"))
            {
                Ok(p) => p,
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&root);
                    return Err(Refusal::NoDelegation(e.to_string()));
                }
            };
        match Self::open(opts, &root, &socket, &launcher, &boot_id, &placement, hooks) {
            Ok(live) => {
                let me = ThrowawayServer {
                    root,
                    socket,
                    launcher,
                    boot_id,
                    placement,
                    opts: opts.clone(),
                    live: Mutex::new(Some(live)),
                    watchdog: Mutex::new(None),
                };
                // A server that cannot hold a watchdog is torn down by its drop and refused: it would
                // refuse every timed job.
                me.start_watchdog()?;
                Ok(me)
            }
            Err(e) => {
                teardown_cgroup(&placement.root);
                let _ = std::fs::remove_dir_all(&root);
                Err(e)
            }
        }
    }

    fn open(
        opts: &Options,
        root: &Path,
        socket: &Path,
        launcher: &Path,
        boot_id: &str,
        placement: &CgroupPlacement,
        hooks: &Hooks,
    ) -> Result<Live, Refusal> {
        let cfg = operator_config(&opts.integrations, root, launcher);
        cfg.check().map_err(|e| Refusal::Config(e.to_string()))?;
        let proven = match &opts.integrations.profile_evidence {
            None => None,
            Some(path) => Some(
                crate::wire_serve::proven_profile_evidence(path, launcher)
                    .map_err(|e| Refusal::ProfileEvidence(e.to_string()))?,
            ),
        };
        let mut launcher = crate::wire_serve::launcher_for(&cfg);
        // This process is the caller's: its terminal's signals must not end a job the caller still stops.
        launcher.own_process_group = true;
        let ns: Arc<dyn HoldLauncher> = Arc::new(launcher);
        let ns = match &hooks.wrap_launcher {
            Some(wrap) => wrap(ns),
            None => ns,
        };
        let probe = Box::new(crate::recovery::LinuxProbe::new(
            Path::new("/sys/fs/cgroup"),
            &placement.reported,
        ));
        let server =
            crate::wire_serve::open_server_tuned(&cfg, boot_id, placement, ns, probe, |c| {
                c.journal_fault = hooks.journal_fault.clone();
                for p in proven.iter().chain(hooks.trial_profile.iter()) {
                    if !c.profiles.contains(p) {
                        c.profiles.push(p.clone());
                    }
                }
                if let Some(n) = hooks.max_events {
                    c.max_events = n;
                }
                #[cfg(debug_assertions)]
                if let Some(d) = hooks.defeat {
                    c.defeat = d;
                }
            })
            .map_err(|e| Refusal::Open(e.to_string()))?;
        let listener =
            crate::service::bind(socket).map_err(|e| Refusal::Open(format!("bind: {e}")))?;
        crate::socket_grant::enable_passcred(&listener)
            .map_err(|e| Refusal::Open(format!("passcred: {e}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| Refusal::Open(format!("nonblocking: {e}")))?;
        let stop = Arc::new(AtomicBool::new(false));
        let conns: Conns = Arc::default();
        let accept = {
            let (server, stop, conns) =
                (Arc::clone(&server), Arc::clone(&stop), Arc::clone(&conns));
            std::thread::spawn(move || accept_loop(listener, server, stop, conns))
        };
        Ok(Live {
            server,
            stop,
            accept: Some(accept),
            conns,
        })
    }

    /// Stop the server as a daemon death does and open a new one on the same root, state directory and
    /// cgroup root, with `hooks`. The new server replays the journal and reconciles the host before
    /// it accepts a connection; what it decided is returned. Every client must connect again. Refused
    /// by name when the old server is still held after a bounded wait, or the new one does not open:
    /// the helper is then stopped, and a later restart may try again.
    pub fn restart(&self, hooks: &Hooks) -> Result<RecoveryView, Refusal> {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(old) = live.take() {
            let held = old.halt();
            if held > 0 {
                return Err(Refusal::Restart(format!(
                    "the stopped server is still held by {held} references after {RELEASE_WAIT:?}, so its journal lock is not free"
                )));
            }
        }
        let _ = std::fs::remove_file(&self.socket);
        let next = Self::open(
            &self.opts,
            &self.root,
            &self.socket,
            &self.launcher,
            &self.boot_id,
            &self.placement,
            hooks,
        )
        .map_err(|e| Refusal::Restart(e.to_string()))?;
        let view = next.server.recovery().clone();
        *live = Some(next);
        Ok(view)
    }

    /// The domain directory the server enrolls deadlines under and its watchdog holds.
    pub fn watchdog_dir(&self) -> PathBuf {
        self.root
            .join("state")
            .join("state")
            .join(crate::watchdog::DIR)
    }

    /// Start the domain watchdog as its own process, unless one this server started is running, and wait
    /// until the server reads it live. Returns the epoch the server reads. The start is refused by name
    /// when the process exits, or the server does not read a live watchdog inside a bounded wait; the
    /// process is then stopped.
    pub fn start_watchdog(&self) -> Result<u64, Refusal> {
        let mut held = self.watchdog.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(child) = held.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                let epoch = self.server().deadlines().supervision().live_epoch();
                return epoch.ok_or_else(|| {
                    Refusal::Watchdog(format!(
                        "the watchdog {} runs but the server reads it as not live",
                        child.id()
                    ))
                });
            }
            let _ = child.wait();
            *held = None;
        }
        let log_path = self.root.join("watchdog.log");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)
            .map_err(|e| Refusal::Watchdog(format!("{}: {e}", log_path.display())))?;
        // `/proc/self/exe` is resolved by the child, so it names this same executable even if its path
        // was replaced since it started.
        let mut child = Command::new("/proc/self/exe")
            .env(WATCHDOG_DIR_ENV, self.watchdog_dir())
            .env(WATCHDOG_CGROUP_ENV, &self.placement.reported)
            .env(WATCHDOG_PARENT_ENV, std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            // A terminal's signal to the caller's group does not end it: it ends with the caller.
            .process_group(0)
            .spawn()
            .map_err(|e| Refusal::Watchdog(format!("spawn the watchdog: {e}")))?;
        let pid = child.id();
        let deadline = Instant::now() + WATCHDOG_START_WAIT;
        loop {
            match self.server().deadlines().supervision() {
                crate::watchdog::Supervision::Live { epoch, pid: live } if live == pid => {
                    *held = Some(child);
                    return Ok(epoch);
                }
                _ => {}
            }
            let exited = child.try_wait().ok().flatten();
            if exited.is_some() || Instant::now() >= deadline {
                let _ = child.kill();
                let status = child.wait();
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                return Err(Refusal::Watchdog(format!(
                    "the watchdog {pid} did not hold {} ({}): {}",
                    self.watchdog_dir().display(),
                    match status {
                        Ok(s) => format!("{s}"),
                        Err(e) => format!("wait: {e}"),
                    },
                    log.trim()
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// End the domain watchdog this server started, as a watchdog death: `SIGKILL` to its exact pid, and
    /// wait for it. Timed-job admission then closes. Returns the pid it ended, or `None` when none ran.
    pub fn stop_watchdog(&self) -> Option<u32> {
        let mut held = self.watchdog.lock().unwrap_or_else(|p| p.into_inner());
        let mut child = held.take()?;
        let pid = child.id();
        let _ = child.kill();
        let _ = child.wait();
        Some(pid)
    }

    /// The pid of the domain watchdog this server started, while it holds one.
    pub fn watchdog_pid(&self) -> Option<u32> {
        let held = self.watchdog.lock().unwrap_or_else(|p| p.into_inner());
        held.as_ref().map(Child::id)
    }

    /// The version 1 socket a client connects to.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The private root: state, scratch and workspace live under it.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The fastenv-ns binary the server launches jobs with.
    pub fn launcher(&self) -> &Path {
        &self.launcher
    }

    /// The private cgroup root every job runs under.
    pub fn cgroup(&self) -> &Path {
        &self.placement.root
    }

    /// The server now open on the root, for a test that drives it directly. After a restart it is the
    /// new instance. Panics only if the last restart left no server open.
    pub fn server(&self) -> Arc<Server> {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(
            &live
                .as_ref()
                .expect("the throwaway server is open (the last restart refused)")
                .server,
        )
    }

    /// Enroll the process `pid` as `principal` and issue it a token of `ttl_ms`, the socket grant's
    /// default when `None`. Returns the token and the peer it is pinned to.
    fn enroll(
        &self,
        principal: &str,
        pid: u32,
        grant: &Grant,
        ttl_ms: Option<u64>,
    ) -> Result<(String, Peer), Refusal> {
        let seen = crate::recovery::observe_proc(Path::new("/proc"), pid)
            .map_err(|e| Refusal::Enroll(format!("observe pid {pid}: {e}")))?
            .ok_or_else(|| Refusal::Enroll(format!("pid {pid} is gone")))?;
        let peer = Peer {
            // SAFETY: getuid cannot fail.
            uid: unsafe { libc::getuid() },
            pid,
            start_time: seen.start_time,
            cgroup: seen.cgroup,
        };
        let server = self.server();
        let auth = server.authority();
        auth.unenroll(principal);
        auth.enroll(Enrollment::controller(principal, &peer, &self.boot_id))
            .map_err(|e| Refusal::Enroll(format!("enroll {principal}: {e:?}")))?;
        let issued = auth
            .issue_root(principal, principal, grant.clone(), ttl_ms, None)
            .map_err(|e| Refusal::Enroll(format!("issue a token to {principal}: {e:?}")))?;
        Ok((issued.token.expose().to_owned(), peer))
    }

    /// Enroll this process as the host controller `principal` and return its token.
    pub fn enroll_self(&self, principal: &str, grant: &Grant) -> Result<String, Refusal> {
        self.enroll(principal, std::process::id(), grant, None)
            .map(|(token, _)| token)
    }

    /// [`ThrowawayServer::enroll_self`] with a token that lives `ttl`, at most the socket grant's
    /// longest lifetime.
    pub fn enroll_self_for(
        &self,
        principal: &str,
        grant: &Grant,
        ttl: Duration,
    ) -> Result<String, Refusal> {
        self.enroll(principal, std::process::id(), grant, Some(millis(ttl)))
            .map(|(token, _)| token)
    }

    /// Register a volume on the server's live registry for a recorded, enrolled controller, as
    /// `fastenv register-volume` does ([`crate::watcher_token::register_volume`]). A principal
    /// [`Integrations::controllers`] does not record is refused `controller-not-recorded`.
    pub fn register_volume(
        &self,
        req: &RegisterVolumeRequest,
    ) -> Result<Registered, crate::backend::Refusal> {
        let cfg = operator_config(&self.opts.integrations, &self.root, &self.launcher);
        let record = Record {
            watchers: Default::default(),
            controllers: cfg.controller_grants(),
            jobs: cfg.job_policies(),
            volumes: cfg.volume_policies(),
        };
        crate::watcher_token::register_volume(&self.server(), &record, req)
    }

    /// Issue a watcher token on the server's live authority, as `fastenv issue-watcher-token` does
    /// ([`crate::watcher_token::issue`]): for a principal [`Integrations::ccsd`] records among its `watchers`, bound
    /// to the process `req.pid`. An unrecorded principal is refused `watcher-not-recorded`, and a server with no
    /// `ccsd` record `no-receipt-issuer`.
    pub fn issue_watcher_token(
        &self,
        req: &IssueRequest,
    ) -> Result<IssuedToken, crate::backend::Refusal> {
        let ccsd = self.opts.integrations.ccsd.as_ref();
        let watchers = ccsd.map(CcsdConfig::watchers).unwrap_or_default();
        crate::watcher_token::issue(&self.server(), &watchers, req)
    }

    /// Start `cmd` as the host controller `principal`. The command is held behind `/bin/sh` until its
    /// process is enrolled and its token is written to `token_file` (mode 0600). `sh` then execs the
    /// command in place, so the enrolled pid is the command's own. Stdin is null; stdout and stderr are
    /// piped. If enrolling fails, the held process exits 125 without running the command.
    pub fn spawn_enrolled(
        &self,
        cmd: &Command,
        principal: &str,
        grant: &Grant,
        token_file: &Path,
    ) -> Result<Child, Refusal> {
        self.spawn_held(cmd, principal, grant, token_file, None, false)
            .map(|(child, _)| child)
    }

    /// [`ThrowawayServer::spawn_enrolled`] for a command that may outlive its token, such as
    /// `melt deploy scheduler`. Each token lives `ttl`. When two thirds of that has passed, a new
    /// token for the same principal and process replaces `token_file` in one rename, so the command
    /// reads a live token before the old one expires, as `fastenv run-enrolled --renew` does. Nothing
    /// is renewed once the command has ended, the principal was enrolled again, the server restarted,
    /// or the returned [`Renewal`] was dropped. The command runs in a process group of its own, so a
    /// terminal's interrupt reaches only the caller, which ends it.
    pub fn spawn_enrolled_renewing(
        &self,
        cmd: &Command,
        principal: &str,
        grant: &Grant,
        token_file: &Path,
        ttl: Duration,
    ) -> Result<(Child, Renewal), Refusal> {
        let ttl_ms = millis(ttl);
        let (child, peer) =
            self.spawn_held(cmd, principal, grant, token_file, Some(ttl_ms), true)?;
        let renewal = Renewal::start(Renew {
            server: Arc::downgrade(&self.server()),
            principal: principal.to_owned(),
            peer,
            grant: grant.clone(),
            token_file: token_file.to_path_buf(),
            ttl_ms,
        });
        Ok((child, renewal))
    }

    /// Start `cmd` held, enroll it, write its token and release it.
    fn spawn_held(
        &self,
        cmd: &Command,
        principal: &str,
        grant: &Grant,
        token_file: &Path,
        ttl_ms: Option<u64>,
        own_group: bool,
    ) -> Result<(Child, Peer), Refusal> {
        let mut fds = [0i32; 2];
        // SAFETY: a valid two-element array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(Refusal::Enroll(format!(
                "pipe: {}",
                io::Error::last_os_error()
            )));
        }
        // SAFETY: pipe2 returned two fresh descriptors we now own.
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let mut held = Command::new("/bin/sh");
        held.arg("-c")
            .arg("IFS= read -r go <&3 || exit 125; [ \"$go\" = go ] || exit 125; exec 3<&-; exec \"$@\"")
            .arg("fastenv-throwaway-held")
            .arg(cmd.get_program())
            .args(cmd.get_args())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in cmd.get_envs() {
            match v {
                Some(v) => held.env(k, v),
                None => held.env_remove(k),
            };
        }
        if let Some(d) = cmd.get_current_dir() {
            held.current_dir(d);
        }
        inherit_fd_as(&mut held, r.as_raw_fd(), 3);
        if own_group {
            held.process_group(0);
        }
        let mut child = held
            .spawn()
            .map_err(|e| Refusal::Enroll(format!("spawn {:?}: {e}", cmd.get_program())))?;
        drop(r);
        let enrolled = self
            .enroll(principal, child.id(), grant, ttl_ms)
            .and_then(|(token, peer)| write_token(token_file, &token).map(|()| peer));
        match enrolled {
            Ok(peer) => {
                let mut w = std::fs::File::from(w);
                w.write_all(b"go\n")
                    .map_err(|e| Refusal::Enroll(format!("release the held command: {e}")))?;
                Ok((child, peer))
            }
            Err(e) => {
                drop(w);
                let _ = child.wait();
                Err(e)
            }
        }
    }
}

/// The operator configuration the server opens with.
fn operator_config(integrations: &Integrations, root: &Path, launcher: &Path) -> OperatorConfig {
    OperatorConfig {
        state_dir: root.join("state"),
        launcher: Some(launcher.to_path_buf()),
        workspace: None,
        host_binds: integrations.host_binds.clone(),
        images: integrations.images.clone(),
        volumes: integrations.volumes.clone(),
        worker_max: integrations.worker_max.clone(),
        relay: integrations.relay.clone(),
        ccsd: integrations.ccsd.clone(),
        capture: None,
        controllers: integrations.controllers.clone(),
        cgroup_root: None,
        profile_evidence: None,
        ci: None,
    }
}

/// A lifetime in milliseconds, as the token authority reads one.
fn millis(ttl: Duration) -> u64 {
    u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)
}

/// How often a renewal looks for the command's end and a due token.
const RENEW_POLL: Duration = Duration::from_millis(50);

/// What a renewal issues, and to whom.
struct Renew {
    server: Weak<Server>,
    principal: String,
    peer: Peer,
    grant: Grant,
    token_file: PathBuf,
    ttl_ms: u64,
}

impl Renew {
    /// Renew until the command ends, `stop` is set, or the server no longer holds the enrollment.
    fn run(self, stop: &AtomicBool) {
        let interval = Duration::from_millis(self.ttl_ms.saturating_mul(2) / 3);
        let mut due = Instant::now() + interval;
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(RENEW_POLL);
            let alive = matches!(
                crate::recovery::observe_proc(Path::new("/proc"), self.peer.pid),
                Ok(Some(o)) if o.start_time == self.peer.start_time
            );
            if !alive {
                return;
            }
            if Instant::now() < due {
                continue;
            }
            let Some(server) = self.server.upgrade() else {
                return;
            };
            let auth = server.authority();
            // A renewal never takes the principal back from a later enrollment.
            if !auth.is_enrolled_as(&self.principal, &self.peer) {
                return;
            }
            let written = auth
                .issue_root(
                    &self.principal,
                    &self.principal,
                    self.grant.clone(),
                    Some(self.ttl_ms),
                    None,
                )
                .map_err(|e| format!("{e:?}"))
                .and_then(|issued| {
                    write_token(&self.token_file, issued.token.expose()).map_err(|e| e.to_string())
                });
            due = Instant::now()
                + match written {
                    Ok(()) => interval,
                    Err(why) => {
                        tracing::warn!(principal = %self.principal, %why, "a token was not renewed");
                        // Tried again while the old token still lives.
                        interval / 8
                    }
                };
        }
    }
}

/// Keeps the token of a [`ThrowawayServer::spawn_enrolled_renewing`] command fresh. Dropping it ends
/// the renewal and leaves the command and its last token as they are.
#[derive(Debug)]
pub struct Renewal {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Renewal {
    fn start(renew: Renew) -> Renewal {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        Renewal {
            stop,
            thread: Some(std::thread::spawn(move || renew.run(&flag))),
        }
    }
}

impl Drop for Renewal {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Give the child `cmd` starts the descriptor `raw` as `target`, open across exec. `raw` is O_CLOEXEC
/// in this process. When `raw` already is `target`, `dup2` returns without touching it and leaves
/// FD_CLOEXEC set, so the exec would close it: the child's FD_CLOEXEC is cleared instead. Which number
/// `pipe2` returns depends on which descriptors the other test threads hold at that moment.
fn inherit_fd_as(cmd: &mut Command, raw: i32, target: i32) {
    // SAFETY: dup2 and fcntl are async-signal-safe; the closure touches only the child's descriptors.
    unsafe {
        cmd.pre_exec(move || {
            if raw == target {
                let flags = libc::fcntl(target, libc::F_GETFD);
                if flags < 0 || libc::fcntl(target, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(raw, target) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn write_token(path: &Path, token: &str) -> Result<(), Refusal> {
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| Refusal::Enroll(format!("{}: {e}", tmp.display())))?;
    f.write_all(token.as_bytes())
        .map_err(|e| Refusal::Enroll(format!("{}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, path).map_err(|e| Refusal::Enroll(format!("{}: {e}", path.display())))
}

fn accept_loop(listener: UnixListener, server: Arc<Server>, stop: Arc<AtomicBool>, conns: Conns) {
    let mut serial = 0u64;
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                // A stop cuts every open connection through this clone; the thread forgets it when
                // the connection ends.
                serial += 1;
                let id = serial;
                if let Ok(c) = stream.try_clone() {
                    conns
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(id, c);
                }
                let me = Arc::clone(&server);
                let conns = Arc::clone(&conns);
                std::thread::spawn(move || {
                    let _ = me.serve_connection(stream);
                    drop(me);
                    conns.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Kill every process under `root` and remove the cgroup tree, deepest first. Bounded.
fn teardown_cgroup(root: &Path) {
    let _ = std::fs::write(root.join("cgroup.kill"), "1");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let events = std::fs::read_to_string(root.join("cgroup.events")).unwrap_or_default();
        if !events.lines().any(|l| l == "populated 1") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    fn remove(dir: &Path) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    remove(&e.path());
                }
            }
        }
        let _ = std::fs::remove_dir(dir);
    }
    remove(root);
}

impl Drop for ThrowawayServer {
    fn drop(&mut self) {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(live) = live {
            live.halt();
        }
        self.stop_watchdog();
        teardown_cgroup(&self.placement.root);
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_test_binary_is_an_elf_file_the_interpreter_check_reads() {
        let me = std::env::current_exe().unwrap();
        // A test binary is dynamic or static depending on the build; the check must only read it.
        has_interpreter(&me).expect("reads the program headers");
    }

    /// The held command reads its release from the inherited descriptor. When `pipe2` hands back the
    /// target number itself, the descriptor must still survive the exec.
    fn inherited_read(same_number: bool) -> (std::process::ExitStatus, String) {
        let mut fds = [0i32; 2];
        // SAFETY: a valid two-element array.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: pipe2 returned two fresh descriptors we now own.
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let raw = r.as_raw_fd();
        // A free number distinct from `raw` for the other path; it is only ever a child descriptor.
        let target = if same_number { raw } else { 200 };
        let mut cmd = Command::new("head");
        cmd.arg("-c")
            .arg("3")
            .arg(format!("/dev/fd/{target}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        inherit_fd_as(&mut cmd, raw, target);
        let child = cmd.spawn().expect("spawn head");
        drop(r);
        let mut w = std::fs::File::from(w);
        // The child may already have exited; a broken pipe is what the defeat shows.
        let _ = w.write_all(b"go\n");
        drop(w);
        let out = child.wait_with_output().expect("wait head");
        (
            out.status,
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }

    #[test]
    fn a_descriptor_already_at_its_target_number_survives_the_exec() {
        let (status, out) = inherited_read(true);
        assert!(status.success(), "head exited {status}");
        assert_eq!(out, "go\n");
    }

    #[test]
    fn a_descriptor_at_another_number_is_duplicated_to_its_target() {
        let (status, out) = inherited_read(false);
        assert!(status.success(), "head exited {status}");
        assert_eq!(out, "go\n");
    }

    #[test]
    fn a_no_grant_refusal_for_a_build_names_the_real_cause_and_both_fixes() {
        let built = Refusal::NoGrant {
            path: PathBuf::from("/t/fastenv-ns-build/x/fastenv-ns"),
            step: "uid_map".into(),
            errno: "EPERM".into(),
        }
        .to_string();
        assert!(built.contains("FASTENV_HOST_GRANT"), "{built}");
        assert!(built.contains("FASTENV_THROWAWAY_NS"), "{built}");
        assert!(built.contains(crate::grant::GRANT_PATH), "{built}");
        let installed = Refusal::NoGrant {
            path: PathBuf::from(crate::grant::GRANT_PATH),
            step: "uid_map".into(),
            errno: "EPERM".into(),
        }
        .to_string();
        assert!(installed.contains("operator's step"), "{installed}");
    }

    /// An integrations file written before the controllers record existed.
    #[test]
    fn integrations_without_the_new_fields_parse_to_the_same_value_as_before() {
        let text = r#"{"host_binds":[{"source":"/usr","target":"/usr"}],
            "volumes":{"dir":"/srv/volumes"},"worker_max":{"worker":2},
            "profile_evidence":"/srv/run.native.json"}"#;
        let read: Integrations = serde_json::from_str(text).expect("an older file parses");
        assert_eq!(
            read,
            Integrations {
                host_binds: vec![HostBind {
                    source: PathBuf::from("/usr"),
                    target: PathBuf::from("/usr"),
                }],
                images: None,
                volumes: Some(VolumesConfig {
                    dir: PathBuf::from("/srv/volumes"),
                }),
                worker_max: [("worker".to_owned(), 2)].into_iter().collect(),
                relay: None,
                profile_evidence: Some(PathBuf::from("/srv/run.native.json")),
                controllers: BTreeMap::new(),
                ccsd: None,
            }
        );
        assert_eq!(
            serde_json::from_str::<Integrations>("{}").unwrap(),
            Integrations::default()
        );
    }

    #[test]
    fn integrations_with_a_controllers_record_name_each_grant() {
        let read: Integrations = serde_json::from_str(
            r#"{"controllers":{"melt-deploy":{"ops":["create"],"volume_prefixes":["pgdata"],
                "volume_max_bytes":1,"volume_max_inodes":1}}}"#,
        )
        .unwrap();
        assert_eq!(read.controllers["melt-deploy"].volume_prefixes, ["pgdata"]);
    }

    #[test]
    fn every_refusal_has_a_distinct_name() {
        let p = PathBuf::from("/x");
        let all = [
            Refusal::HostRoot,
            Refusal::NoDelegation(String::new()),
            Refusal::Build(String::new()),
            Refusal::LauncherUnreadable {
                path: p.clone(),
                why: String::new(),
            },
            Refusal::LacksFeatures {
                path: p.clone(),
                missing: vec![],
                listed: vec![],
            },
            Refusal::Dynamic(p.clone()),
            Refusal::NoGrant {
                path: p.clone(),
                step: String::new(),
                errno: String::new(),
            },
            Refusal::SocketPathTooLong(p),
            Refusal::Config(String::new()),
            Refusal::Open(String::new()),
            Refusal::Enroll(String::new()),
            Refusal::Restart(String::new()),
            Refusal::ProfileEvidence(String::new()),
            Refusal::Watchdog(String::new()),
        ];
        let names: std::collections::BTreeSet<_> = all.iter().map(Refusal::name).collect();
        assert_eq!(names.len(), all.len());
    }
}
