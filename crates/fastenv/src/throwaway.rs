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
//! Authority. The server enrolls nobody by itself. [`ThrowawayServer::enroll_self`] enrolls this process
//! as a host controller, and [`ThrowawayServer::spawn_enrolled`] starts a command held behind `/bin/sh`
//! until its process is enrolled and its token written, so the command's own pid is the pinned peer.
//!
//! A consumer crate uses it from its tests with `fastenv` as a dev-dependency at the same pinned tag as
//! its Melt crates. Evidence tier: whatever the run reached; the helper itself proves nothing.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::launcher::ns_hold::NsHold;
use crate::socket_grant::{Enrollment, Grant, Peer};
use crate::wire_serve::{CgroupPlacement, ImagesConfig, OperatorConfig, VolumesConfig};
use crate::wire_server::Server;

/// The launcher features the throwaway server needs: the barrier protocol, the relay a job's egress and
/// ingress go through, and the pinned image root.
pub const REQUIRED: [&str; 3] = ["barrier", "relay", "pinned-root"];

/// The longest socket path a `sockaddr_un` holds, less the terminating NUL.
const MAX_SOCKET_PATH: usize = 107;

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
            Refusal::Config(why) | Refusal::Open(why) | Refusal::Enroll(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Refusal {}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A running throwaway server. Dropping it tears it down.
pub struct ThrowawayServer {
    root: PathBuf,
    socket: PathBuf,
    launcher: PathBuf,
    boot_id: String,
    cgroup: PathBuf,
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl fmt::Debug for ThrowawayServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThrowawayServer")
            .field("root", &self.root)
            .field("socket", &self.socket)
            .field("launcher", &self.launcher)
            .field("cgroup", &self.cgroup)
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
        let mine = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        if crate::run_cgroup::delegation_root(&mine, Path::new("/sys/fs/cgroup")).is_none() {
            return Err(Refusal::NoDelegation(
                "this process is not under a cgroup v2 subtree delegated to its uid (user@UID.service)"
                    .into(),
            ));
        }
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
        match Self::open(opts, &root, &socket, &launcher, &boot_id, &placement) {
            Ok((server, stop, accept)) => Ok(ThrowawayServer {
                root,
                socket,
                launcher,
                boot_id,
                cgroup: placement.root,
                server,
                stop,
                accept: Some(accept),
            }),
            Err(e) => {
                teardown_cgroup(&placement.root);
                let _ = std::fs::remove_dir_all(&root);
                Err(e)
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn open(
        opts: &Options,
        root: &Path,
        socket: &Path,
        launcher: &Path,
        boot_id: &str,
        placement: &CgroupPlacement,
    ) -> Result<(Arc<Server>, Arc<AtomicBool>, JoinHandle<()>), Refusal> {
        let cfg = OperatorConfig {
            state_dir: root.join("state"),
            launcher: Some(launcher.to_path_buf()),
            workspace: None,
            host_binds: Vec::new(),
            images: opts.integrations.images.clone(),
            volumes: opts.integrations.volumes.clone(),
            worker_max: opts.integrations.worker_max.clone(),
            relay: opts.integrations.relay.clone(),
        };
        cfg.check().map_err(|e| Refusal::Config(e.to_string()))?;
        let ns = crate::wire_serve::launcher_for(&cfg);
        let probe = Box::new(crate::recovery::LinuxProbe::new(
            Path::new("/sys/fs/cgroup"),
            &placement.reported,
        ));
        let server = crate::wire_serve::open_server(&cfg, boot_id, placement, Arc::new(ns), probe)
            .map_err(|e| Refusal::Open(e.to_string()))?;
        let listener =
            crate::service::bind(socket).map_err(|e| Refusal::Open(format!("bind: {e}")))?;
        crate::socket_grant::enable_passcred(&listener)
            .map_err(|e| Refusal::Open(format!("passcred: {e}")))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| Refusal::Open(format!("nonblocking: {e}")))?;
        let stop = Arc::new(AtomicBool::new(false));
        let accept = {
            let (server, stop) = (Arc::clone(&server), Arc::clone(&stop));
            std::thread::spawn(move || accept_loop(listener, server, stop))
        };
        Ok((server, stop, accept))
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
        &self.cgroup
    }

    /// The server, for a test that drives it directly.
    pub fn server(&self) -> &Arc<Server> {
        &self.server
    }

    fn enroll(&self, principal: &str, pid: u32, grant: &Grant) -> Result<String, Refusal> {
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
        let auth = self.server.authority();
        auth.unenroll(principal);
        auth.enroll(Enrollment::controller(principal, &peer, &self.boot_id))
            .map_err(|e| Refusal::Enroll(format!("enroll {principal}: {e:?}")))?;
        let issued = auth
            .issue_root(principal, principal, grant.clone(), None, None)
            .map_err(|e| Refusal::Enroll(format!("issue a token to {principal}: {e:?}")))?;
        Ok(issued.token.expose().to_owned())
    }

    /// Enroll this process as the host controller `principal` and return its token.
    pub fn enroll_self(&self, principal: &str, grant: &Grant) -> Result<String, Refusal> {
        self.enroll(principal, std::process::id(), grant)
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
        let raw = r.as_raw_fd();
        // SAFETY: dup2 is async-signal-safe; it gives the child the read end as fd 3, without CLOEXEC.
        unsafe {
            held.pre_exec(move || {
                if libc::dup2(raw, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = held
            .spawn()
            .map_err(|e| Refusal::Enroll(format!("spawn {:?}: {e}", cmd.get_program())))?;
        drop(r);
        let enrolled = self
            .enroll(principal, child.id(), grant)
            .and_then(|token| write_token(token_file, &token));
        match enrolled {
            Ok(()) => {
                let mut w = std::fs::File::from(w);
                w.write_all(b"go\n")
                    .map_err(|e| Refusal::Enroll(format!("release the held command: {e}")))?;
                Ok(child)
            }
            Err(e) => {
                drop(w);
                let _ = child.wait();
                Err(e)
            }
        }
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

fn accept_loop(listener: UnixListener, server: Arc<Server>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                let me = Arc::clone(&server);
                std::thread::spawn(move || {
                    let _ = me.serve_connection(stream);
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
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
        teardown_cgroup(&self.cgroup);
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
        ];
        let names: std::collections::BTreeSet<_> = all.iter().map(Refusal::name).collect();
        assert_eq!(names.len(), all.len());
    }
}
