//! The trusted static prepare barrier (feature `fastenv-launcher-from-melt`).
//!
//! Canonical docs: `docs/technical/runtime-architecture/04-fastenv-service.md` (`prepare`, `activate`, "State and
//! recovery") and `07-credentials-ccsd.md` (steps 4 and 6), and "Launcher moved from Melt, as implemented" in
//! `crates/fastenv/docs/service-seam.md`.
//!
//! `prepare` starts the job inside its sandbox and holds it at a barrier in the static fastenv-ns binary
//! (`crate::ns::hold_at_barrier`). Every layer is installed first: namespaces, the read-only root, no_new_privs,
//! the capability drop, Landlock and seccomp. No image code and no pre-start code has run. The held process is the
//! one that later execs the entrypoint, so its pid and start time do not change across the exec.
//!
//! The daemon holds the only write end of the barrier pipe in a [`Barrier`]. [`Barrier::release`] takes an
//! [`ActivationGrant`], and only [`ActivationGrant::authorize`] makes one: the journal must already hold this
//! incarnation in `activating`, which needs its process identity durable, and the identity the daemon observes
//! must be the one the journal recorded. A grant for another incarnation or another process is refused by field.
//! Dropping a [`Barrier`] closes it: the job reads EOF and exits without running anything.
//!
//! What is not here: the server wiring that calls this from `prepare` and `activate` (`fastenv-seam-services`),
//! the activation receipt CCSD signs (`ccsd-bind-session-to-container`), and the preparation timeout. Nothing in
//! `fastenv serve` calls this module yet.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::backend::{IncarnationId, Lifecycle, Refusal};
use crate::journal::{Journal, ProcessIdentity};
use crate::ns::BARRIER_RELEASE;

/// The daemon's side of one incarnation's barrier: the only write end of its pipe.
#[derive(Debug)]
pub struct Barrier {
    incarnation: IncarnationId,
    release: Option<File>,
    identity: Option<ProcessIdentity>,
}

/// Permission to release one incarnation's barrier, for one pinned process.
/// Only [`ActivationGrant::authorize`] makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationGrant {
    incarnation: IncarnationId,
    identity: ProcessIdentity,
}

fn refused(reason: &str) -> Refusal {
    Refusal::new("incarnation", reason, None)
}

impl ActivationGrant {
    /// Authorize activation from the journal. Refused unless the journal holds `incarnation` in `activating`
    /// with a durable identity equal to `observed`, the identity the daemon reads from the host now.
    pub fn authorize(
        journal: &Journal,
        incarnation: &IncarnationId,
        observed: &ProcessIdentity,
    ) -> Result<ActivationGrant, Refusal> {
        let view = journal
            .incarnation(incarnation)
            .ok_or_else(|| refused("unknown-incarnation"))?;
        let identity = view
            .identity
            .ok_or_else(|| refused("identity-not-durable"))?;
        if view.lifecycle != Lifecycle::Activating {
            return Err(refused("activation-not-authorized"));
        }
        if &identity != observed {
            return Err(refused("identity-mismatch"));
        }
        Ok(ActivationGrant {
            incarnation: incarnation.clone(),
            identity,
        })
    }

    pub fn incarnation(&self) -> &IncarnationId {
        &self.incarnation
    }
}

impl Barrier {
    /// A new barrier for `incarnation`. Returns it and the read end, which the launcher installs as
    /// `ns::BARRIER_FD` in the job. Both ends are close-on-exec in this process.
    pub fn new(incarnation: IncarnationId) -> io::Result<(Barrier, OwnedFd)> {
        let mut fds = [0i32; 2];
        // SAFETY: fds is a valid two-int buffer.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe2 returned two new descriptors that nobody else owns.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
        Ok((
            Barrier {
                incarnation,
                release: Some(write),
                identity: None,
            },
            read,
        ))
    }

    pub fn incarnation(&self) -> &IncarnationId {
        &self.incarnation
    }

    /// Bind the identity of the held process, as the daemon journaled it. Set once.
    pub fn bind_identity(&mut self, identity: ProcessIdentity) -> Result<(), Refusal> {
        if self.identity.is_some() {
            return Err(refused("identity-already-bound"));
        }
        self.identity = Some(identity);
        Ok(())
    }

    /// Release the barrier: the job execs its entrypoint. Refused, and the barrier stays held, unless `grant`
    /// is for this incarnation and for the identity bound here.
    pub fn release(&mut self, grant: &ActivationGrant) -> Result<(), Refusal> {
        if grant.incarnation != self.incarnation {
            return Err(refused("wrong-incarnation"));
        }
        let bound = self
            .identity
            .as_ref()
            .ok_or_else(|| refused("identity-not-durable"))?;
        if bound != &grant.identity {
            return Err(refused("identity-mismatch"));
        }
        let mut w = self
            .release
            .take()
            .ok_or_else(|| refused("barrier-closed"))?;
        w.write_all(&[BARRIER_RELEASE])
            .map_err(|e| refused(&format!("barrier-closed: {e}")))
    }

    /// Release the barrier and hand the job `block`, a well-formed release environment
    /// (`ns::release_env_well_formed`): the job execs its entrypoint with those variables set. The same
    /// checks as [`Barrier::release`] apply first. Only a launcher whose
    /// [`HoldLauncher::delivers_release_env`] is true reads the block. Any other held job reads
    /// [`crate::ns::BARRIER_RELEASE_ENV`] as a protocol error and exits without running, so a variable is never
    /// silently dropped (`ccsd-env-delivery-opt-in`).
    pub fn release_with_env(
        &mut self,
        grant: &ActivationGrant,
        block: &[u8],
    ) -> Result<(), Refusal> {
        if block.is_empty() {
            return self.release(grant);
        }
        if block.len() > crate::ns::RELEASE_ENV_MAX || !crate::ns::release_env_well_formed(block) {
            return Err(refused("release-env-malformed"));
        }
        if grant.incarnation != self.incarnation {
            return Err(refused("wrong-incarnation"));
        }
        let bound = self
            .identity
            .as_ref()
            .ok_or_else(|| refused("identity-not-durable"))?;
        if bound != &grant.identity {
            return Err(refused("identity-mismatch"));
        }
        let mut w = self
            .release
            .take()
            .ok_or_else(|| refused("barrier-closed"))?;
        let mut frame = Vec::with_capacity(5 + block.len());
        frame.push(crate::ns::BARRIER_RELEASE_ENV);
        frame.extend_from_slice(&(block.len() as u32).to_be_bytes());
        frame.extend_from_slice(block);
        let out = w
            .write_all(&frame)
            .map_err(|e| refused(&format!("barrier-closed: {e}")));
        wipe(&mut frame);
        out
    }

    /// Close the barrier without releasing it. The job exits and runs no image code.
    pub fn abort(mut self) {
        self.close();
    }

    /// Close the barrier in place, for a caller that holds it in a collection.
    /// Same effect as [`Barrier::abort`]: the job reads EOF and exits 125.
    pub fn close(&mut self) {
        self.release.take();
    }

    /// True while the barrier can still be released.
    pub fn is_held(&self) -> bool {
        self.release.is_some()
    }
}

/// Overwrite `v` with zeros in a way the optimizer keeps, for a buffer that held a secret.
pub fn wipe(v: &mut [u8]) {
    for b in v.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusive reference.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// A launcher that can start a command held at the prepare barrier. The version 1 lifecycle server
/// (`wire_server`) drives its `prepare` from the `prepare` operation, and the barrier conformance below
/// drives the same trait, so a launcher is proven by the same seam the server uses.
pub trait HoldLauncher: Send + Sync {
    fn name(&self) -> String;
    /// Where a workload writes `tag`: the path it uses, and the same file seen from the host.
    fn sentinel(&self, tag: &str) -> (String, PathBuf);
    /// Start `argv` held at the barrier whose read end is `barrier`. Returns once the job said "prepared".
    fn prepare(&self, argv: &[String], barrier: OwnedFd) -> io::Result<Held>;

    /// Start `argv` held at the barrier, with the job's ends of the relay's
    /// setup-time socketpairs installed at `relay::RELAY_FD_BASE..` and the
    /// agent's table on the launcher's own argv
    /// (`fastenv-network-relay`). `job_ends` is in the order
    /// `relay::Setup::open` returned it, which is the order `agent` names.
    ///
    /// The default is the honest one for a launcher that installs no relay
    /// descriptor: an empty table is the plain `prepare`, and a non-empty one
    /// is refused rather than quietly launched with no network. A job that
    /// asked for a relay never runs without it.
    fn prepare_relayed(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &crate::relay::AgentSpec,
    ) -> io::Result<Held> {
        if agent.is_empty() && job_ends.is_empty() {
            return self.prepare(argv, barrier);
        }
        Err(io::Error::other(format!(
            "launcher {} installs no relay descriptor, so it cannot start a job granted {} \
             relay endpoints",
            self.name(),
            agent.endpoints.len()
        )))
    }

    /// True only for a launcher that makes `JobMounts::root` the job's root and binds
    /// `JobMounts::binds` into it (`fastenv-launcher-job-root-and-volume-mounts`). The default is
    /// `false`: a launcher that mounts nothing says so, and the server refuses a job that needs a
    /// mount before it charges or launches anything.
    fn mounts_job_root_and_volumes(&self) -> bool {
        false
    }

    /// True only for a launcher that makes a mount point the pinned image lacks, outside the pinned tree
    /// (`mount_points`). The default is `false`: the server then refuses such a mount by name.
    fn makes_mount_points(&self) -> bool {
        false
    }

    /// True only for a launcher whose every job the kernel ends when the server that launched it ends.
    /// The next server then never adopts one: a process it still sees is exiting
    /// (`recovery::JobsAtRestart`). The default is `false`. A launcher that wraps another forwards it.
    fn jobs_end_with_server(&self) -> bool {
        false
    }

    /// Start `argv` held at the barrier, as `prepare_relayed`, with `mounts` applied: the verified
    /// image tree is the job's root and each volume is bound into it. Empty mounts are the plain
    /// relayed launch. The default refuses non-empty mounts rather than start the job in the
    /// launcher's own root or without its volume: a job that asked for a mount never runs without it.
    fn prepare_mounted(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &crate::relay::AgentSpec,
        mounts: &JobMounts,
    ) -> io::Result<Held> {
        if mounts.is_empty() {
            return self.prepare_relayed(argv, barrier, job_ends, agent);
        }
        Err(io::Error::other(format!(
            "launcher {} mounts no job root or volume, so it cannot start a job granted one",
            self.name()
        )))
    }

    /// True only for a launcher that puts `JobDelivery::env` in the job's process environment
    /// (`fastenv-server-delivers-job-env-and-files`). The default is `false`: the server then refuses a
    /// spec that sets `env` or `incarnation_env` by name, before any side effect, and never accepts it
    /// and drops it.
    fn delivers_env(&self) -> bool {
        false
    }

    /// True only for a launcher that runs the job as [`JobDelivery::user`]. The default is `false`: the
    /// server then refuses a spec that sets `image_user` by name, before any side effect, and never starts the job
    /// as another identity.
    fn maps_user(&self) -> bool {
        false
    }

    /// True only for a launcher whose held job reads [`crate::ns::BARRIER_RELEASE_ENV`] and execs with the
    /// released variables (`ccsd-env-delivery-opt-in`). The default is `false`: the server then refuses a
    /// release environment when it is presented, before any activation, and never releases the job without it.
    fn delivers_release_env(&self) -> bool {
        false
    }

    /// True only for a launcher whose relay agent answers a probe that found nothing accepting and
    /// then waits on the same pair for the next open (`fastenv-snapshot-reports-health`). The server
    /// gives such a probe's pair back only then. The default is `false`: an older agent stops reading
    /// the pair after its answer, so a pair given back would never be answered again.
    fn reuses_refused_probe_pairs(&self) -> bool {
        false
    }

    /// True only for a launcher whose relay agent speaks wire version 2: it frames each stream
    /// connection and reuses its pair (`fastenv-relay-pairs-reused-after-close`). The default is
    /// `false`: an older agent carries raw bytes, and a pair is spent when its connection closes.
    fn reuses_relay_pairs(&self) -> bool {
        false
    }

    /// True only for a launcher whose relay agent serves the `datagram_ingress` class
    /// (`fastenv-relay-carries-quic-into-a-job`). The default is `false`: the server then advertises no
    /// such endpoint and refuses a spec that names one as unsupported, by name.
    fn serves_datagram_ingress(&self) -> bool {
        false
    }

    /// True only for a launcher that puts each `JobDelivery::files` entry at its path, with its mode,
    /// read-only inside the job. The default is `false`, and the server refuses a spec that sets
    /// `files` by name.
    fn delivers_files(&self) -> bool {
        false
    }

    /// As `prepare_mounted`, with `delivery` handed to the job. An empty delivery is the plain mounted
    /// launch. The default refuses a non-empty one rather than start the job without it.
    fn prepare_delivered(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &crate::relay::AgentSpec,
        mounts: &JobMounts,
        delivery: &JobDelivery,
    ) -> io::Result<Held> {
        if delivery.is_empty() {
            return self.prepare_mounted(argv, barrier, job_ends, agent, mounts);
        }
        Err(io::Error::other(format!(
            "launcher {} delivers no job environment or file, so it cannot start a job that sets one",
            self.name()
        )))
    }
}

/// What the server hands a job besides its command: its environment and its files, decided and checked
/// by the server before the launch (`fastenv-server-delivers-job-env-and-files`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobDelivery {
    /// Each name and value the job's process environment holds, in addition to the launcher's own
    /// `PATH` and `HOME`, which a name here replaces. The incarnation the provider allocated is one
    /// entry here when the spec named `incarnation_env`.
    pub env: Vec<(String, String)>,
    /// Each file the job sees at `path`, read-only, with `content` and the permission bits `mode`.
    pub files: Vec<DeliveredFile>,
    /// The non-zero image identity `(uid, gid)` the job runs as, mapped to the daemon's own. `None` runs
    /// it as the daemon's own.
    pub user: Option<(u32, u32)>,
}

/// One file of a [`JobDelivery`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveredFile {
    /// Where the job sees it. Absolute and clean (the server checked it).
    pub path: PathBuf,
    pub content: Vec<u8>,
    /// Permission bits only, at most `0o777`.
    pub mode: u32,
}

impl JobDelivery {
    pub fn is_empty(&self) -> bool {
        self.env.is_empty() && self.files.is_empty() && self.user.is_none()
    }
}

/// What the server asks a launcher to mount, decided and verified by the server before the launch.
/// Nothing here widens a privilege: a launcher binds these inside the job's own mount namespace
/// (`ns::RunSpec`, `build_root`), never on the host, and the rootless policy is unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobMounts {
    /// The job's root: the pinned, verified, immutable image tree. `None` is a job whose image the
    /// daemon did not admit (no `Config::images`), which keeps the launcher's own root.
    pub root: Option<PathBuf>,
    /// Volumes bound into the root. A read-only bind is read-only inside the job. A writable bind is
    /// granted only to the one exclusive writer the journal's liveness proof admits.
    pub binds: Vec<crate::ns::Bind>,
}

impl JobMounts {
    pub fn is_empty(&self) -> bool {
        self.root.is_none() && self.binds.is_empty()
    }

    /// Set this on a `ns::RunSpec`, for a launcher that runs fastenv-ns. The root and binds replace
    /// the spec's own, so a spec cannot keep a root the daemon did not verify.
    pub fn apply(&self, spec: &mut crate::ns::RunSpec) {
        if let Some(r) = &self.root {
            spec.root = r.clone();
        }
        spec.binds = self.binds.clone();
    }

    /// The structural checks every launcher relies on. A mount path that is relative, climbs with
    /// `..`, names the root itself, or repeats is refused.
    pub fn check_shape(&self) -> Result<(), String> {
        let clean = |p: &Path| {
            p.is_absolute()
                && p.components()
                    .all(|c| !matches!(c, std::path::Component::ParentDir))
        };
        if let Some(r) = &self.root {
            if !clean(r) {
                return Err(format!("root {} is not a clean absolute path", r.display()));
            }
        }
        let mut seen: Vec<&Path> = Vec::new();
        for b in &self.binds {
            if !clean(&b.source) || !clean(&b.target) {
                return Err(format!(
                    "bind {} is not a clean absolute path",
                    b.target.display()
                ));
            }
            if b.target == Path::new("/") {
                return Err("a bind cannot replace the job root".to_owned());
            }
            if seen.contains(&b.target.as_path()) {
                return Err(format!("{} is bound twice", b.target.display()));
            }
            seen.push(&b.target);
        }
        Ok(())
    }
}

/// A started, held job.
pub struct Held {
    /// The host pid of the process that will exec the workload.
    pub pid: u32,
    /// The rest of the status stream after "prepared".
    pub status: File,
    /// Reap the launcher's own process and return its exit code.
    pub wait: Box<dyn FnOnce() -> i32 + Send>,
    /// The read end of the job's own stdout and stderr, where the launcher
    /// gave it one. The daemon owns it: it is the only reader, so the capture
    /// spool is the only place the job's output goes
    /// (`fastenv-runtime-log-pipeline`, `fastenv-wire-event-log-streams`).
    /// `None` is a launcher that leaves the job the descriptors it inherited.
    pub output: Option<File>,
    /// A pidfd for the relay agent, when the launcher started one outside the
    /// job's own PID namespace. The launcher opens it while the agent is its
    /// unreaped child, so it names that process and no reuse of its number.
    /// The daemon kills it through this pidfd when the incarnation ends.
    /// `None` is every launcher that starts no agent, and also the fastenv-ns
    /// path, where the agent is a child of the job's PID 1 and the kernel
    /// reaps it with the namespace (`ns::start_relay_agent`).
    pub relay_agent: Option<OwnedFd>,
}

/// Read one line from `f` within `timeout`. `Ok(None)` is EOF.
pub fn read_line(f: &mut File, timeout: Duration) -> io::Result<Option<String>> {
    let deadline = Instant::now() + timeout;
    let mut line = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no line in time"));
        }
        let mut pfd = libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            continue;
        }
        let mut b = [0u8; 1];
        match f.read(&mut b)? {
            0 if line.is_empty() => return Ok(None),
            0 => return Ok(Some(String::from_utf8_lossy(&line).into_owned())),
            _ if b[0] == b'\n' => return Ok(Some(String::from_utf8_lossy(&line).into_owned())),
            _ => line.push(b[0]),
        }
    }
}

/// The host's boot ID.
pub fn host_boot_id() -> io::Result<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map(|s| s.trim().to_owned())
}

/// The barrier conformance: what every native launcher must show, and the defeat that shows it bites.
pub mod conformance {
    use std::ffi::CString;

    use serde_json::json;

    use super::*;
    use crate::backend::{Credentials, ImageRef};
    use crate::backend::{
        DeploymentId, Envelope, Generation, Limits, Mutation, NetworkSpec, RequestId, Scope,
        ServiceId, ServiceSpec, SessionId,
    };
    use crate::journal::{cgroup_name, fresh_uuid, Begin, Options, Outcome};
    use crate::ns::{self, BARRIER_FD, PREPARED_LINE, SETUP_FAILED, STATUS_FD};
    use crate::recovery::observe_proc;

    pub use super::{Held, HoldLauncher};

    /// One case: its id, and `Ok(assertions)` or the reason it failed.
    pub type CaseResult = (&'static str, Result<u32, String>);

    /// The failed cases of a run, by id.
    pub fn failures(results: &[CaseResult]) -> Vec<&'static str> {
        results
            .iter()
            .filter(|(_, r)| r.is_err())
            .map(|(id, _)| *id)
            .collect()
    }

    fn comm(pid: u32) -> String {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    }

    fn wait_for_file(p: &Path, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if p.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        p.exists()
    }

    fn uuid(n: u64) -> String {
        format!("00000000-0000-4000-8000-{n:012x}")
    }

    /// A journal of one service, driven through the contract's moves.
    struct Svc {
        j: Journal,
        session: SessionId,
        scope: Scope,
        next: u64,
        cgroup_root: String,
    }

    impl Svc {
        fn open(dir: &Path, boot: &str, svc: &str) -> Result<Svc, String> {
            let cgroup_root = "/fastenv-barrier-conformance".to_owned();
            let (j, _) = Journal::open(dir, Options::new(boot, &cgroup_root))
                .map_err(|e| format!("journal: {e}"))?;
            let session = SessionId::parse(&uuid(1)).map_err(|e| format!("{e:?}"))?;
            j.open_session("principal-barrier", &session)
                .map_err(|e| format!("session: {e}"))?;
            let scope = Scope {
                deployment_id: DeploymentId::parse("barrier").map_err(|e| format!("{e:?}"))?,
                service_id: ServiceId::parse(svc).map_err(|e| format!("{e:?}"))?,
            };
            Ok(Svc {
                j,
                session,
                scope,
                next: 10,
                cgroup_root,
            })
        }

        fn env(
            &mut self,
            gen: Option<u64>,
            inc: Option<&IncarnationId>,
            body: Mutation,
        ) -> Envelope {
            self.next += 1;
            Envelope {
                protocol: 1,
                session: self.session.clone(),
                request: RequestId::parse(&uuid(self.next)).expect("a valid uuid"),
                scope: self.scope.clone(),
                expected_generation: gen.and_then(Generation::new),
                incarnation: inc.cloned(),
                body,
            }
        }

        fn begin(&mut self, e: &Envelope) -> Result<crate::journal::Ticket, String> {
            match self.j.begin("principal-barrier", e) {
                Ok(Begin::Fresh(t)) => Ok(t),
                other => Err(format!("begin: {other:?}")),
            }
        }

        /// Create the service and allocate a preparing incarnation.
        fn preparing(&mut self) -> Result<(IncarnationId, crate::journal::Ticket), String> {
            let spec = ServiceSpec {
                image: ImageRef {
                    repository: "conformance/barrier".into(),
                    digest: format!("sha256:{}", "b".repeat(64)),
                },
                command: vec!["/bin/sh".into()],
                env: Default::default(),
                network: NetworkSpec::default(),
                limits: Limits::default(),
                tier: "grant".into(),
                profile: "native-worker".into(),
                credentials: Credentials {
                    mode: "none".into(),
                },
                volumes: vec![],
                files: vec![],
                readiness: None,
                incarnation_env: None,
                image_user: None,
            };
            let e = self.env(None, None, Mutation::Create { spec: spec.clone() });
            let t = self.begin(&e)?;
            self.j
                .allocate_generation(&t, &spec)
                .map_err(|e| format!("generation: {e}"))?;
            self.j
                .complete(&t, Outcome::Succeeded(json!({})), None)
                .map_err(|e| format!("complete: {e}"))?;
            let e = self.env(Some(1), None, Mutation::Prepare);
            let t = self.begin(&e)?;
            let id = self
                .j
                .allocate_incarnation(&t)
                .map_err(|e| format!("incarnation: {e}"))?;
            self.j
                .transition(&id, Lifecycle::Preparing, None, None)
                .map_err(|e| format!("preparing: {e}"))?;
            Ok((id, t))
        }

        /// The identity of `pid` as the host shows it, under the reserved cgroup name. The fixture launchers
        /// create no cgroup, so the cgroup is the reserved name, not an observation.
        fn identity(
            &self,
            boot: &str,
            id: &IncarnationId,
            pid: u32,
        ) -> Result<ProcessIdentity, String> {
            let seen = observe_proc(Path::new("/proc"), pid)
                .map_err(|e| format!("observe {pid}: {e}"))?
                .ok_or_else(|| format!("the held process {pid} is gone"))?;
            Ok(ProcessIdentity {
                boot_id: boot.to_owned(),
                pid,
                start_time: seen.start_time,
                cgroup: format!("{}/{}", self.cgroup_root, cgroup_name(id)),
            })
        }
    }

    /// Run every case against `launcher`, with a journal under `dir`.
    pub fn run(launcher: &dyn HoldLauncher, dir: &Path) -> Vec<CaseResult> {
        let mut out: Vec<CaseResult> = Vec::new();
        let boot = match host_boot_id() {
            Ok(b) => b,
            Err(e) => {
                out.push(("journal-setup", Err(format!("boot id: {e}"))));
                return out;
            }
        };
        let r = held_then_released(launcher, &dir.join("release"), &boot, &mut out);
        if let Err(e) = r {
            out.push(("journal-setup", Err(e)));
        }
        out.push((
            "closing-the-barrier-runs-no-code",
            closed_barrier(launcher, &dir.join("abort"), &boot),
        ));
        out
    }

    fn held_then_released(
        launcher: &dyn HoldLauncher,
        dir: &Path,
        boot: &str,
        out: &mut Vec<CaseResult>,
    ) -> Result<(), String> {
        let mut svc = Svc::open(dir, boot, "held")?;
        let (id, prep) = svc.preparing()?;
        let (inside, sentinel) = launcher.sentinel("released");
        let _ = std::fs::remove_file(&sentinel);
        let argv = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!("echo ran > {inside}; sleep 2"),
        ];
        let (mut barrier, read) = Barrier::new(id.clone()).map_err(|e| e.to_string())?;
        let held = launcher
            .prepare(&argv, read)
            .map_err(|e| format!("prepare: {e}"))?;
        let pid = held.pid;
        let held_comm = comm(pid);

        // 1. Prepared, not activated: no workload code runs.
        std::thread::sleep(Duration::from_millis(300));
        let mut n = 0;
        let held_ok = (|| {
            n += 1;
            if sentinel.exists() {
                return Err("application code ran before activation was authorized".to_owned());
            }
            n += 1;
            if observe_proc(Path::new("/proc"), pid)
                .ok()
                .flatten()
                .is_none()
            {
                return Err(format!("the held process {pid} is not alive"));
            }
            Ok(n)
        })();
        out.push(("code-is-held-until-activation", held_ok));

        // Journal the identity and the prepared state.
        let identity = svc.identity(boot, &id, pid)?;
        svc.j
            .record_identity(&id, identity.clone())
            .map_err(|e| format!("identity: {e}"))?;
        svc.j
            .complete(
                &prep,
                Outcome::Succeeded(json!({})),
                Some((id.clone(), Lifecycle::Prepared, None)),
            )
            .map_err(|e| format!("prepared: {e}"))?;
        barrier
            .bind_identity(identity.clone())
            .map_err(|r| r.to_string())?;

        // 2. A grant needs the journal's activation, and the barrier refuses another incarnation's grant.
        let r = (|| {
            let mut n = 0;
            match ActivationGrant::authorize(&svc.j, &id, &identity) {
                Err(r) if r.field == "incarnation" && r.reason == "activation-not-authorized" => {
                    n += 1
                }
                other => return Err(format!("a prepared incarnation was authorized: {other:?}")),
            }
            let mut moved = identity.clone();
            moved.start_time += 1;
            let act = svc.env(Some(1), Some(&id), Mutation::Activate);
            let t = svc.begin(&act)?;
            svc.j
                .transition(&id, Lifecycle::Activating, None, None)
                .map_err(|e| format!("activating: {e}"))?;
            match ActivationGrant::authorize(&svc.j, &id, &moved) {
                Err(r) if r.reason == "identity-mismatch" => n += 1,
                other => return Err(format!("another process was authorized: {other:?}")),
            }
            let other_id = IncarnationId::parse(&fresh_uuid().map_err(|e| e.to_string())?)
                .map_err(|e| format!("{e:?}"))?;
            let (mut other_barrier, _r) = Barrier::new(other_id).map_err(|e| e.to_string())?;
            other_barrier
                .bind_identity(identity.clone())
                .map_err(|r| r.to_string())?;
            let grant = ActivationGrant::authorize(&svc.j, &id, &identity)
                .map_err(|r| format!("the activating incarnation was refused: {r}"))?;
            match other_barrier.release(&grant) {
                Err(r) if r.reason == "wrong-incarnation" => n += 1,
                other => return Err(format!("a grant opened another barrier: {other:?}")),
            }
            n += 1;
            if sentinel.exists() {
                return Err("application code ran before the barrier was released".into());
            }
            Ok((n, grant, t))
        })();
        let (grant, ticket) = match r {
            Ok((n, g, t)) => {
                out.push(("release-needs-a-journal-authorized-activation", Ok(n)));
                (g, t)
            }
            Err(e) => {
                out.push(("release-needs-a-journal-authorized-activation", Err(e)));
                barrier.abort();
                let _ = (held.wait)();
                return Ok(());
            }
        };

        // 3. The authorized release execs the workload in the same process.
        let r = (|| {
            barrier.release(&grant).map_err(|r| r.to_string())?;
            if !wait_for_file(&sentinel, Duration::from_secs(10)) {
                return Err("the released workload never ran".to_owned());
            }
            let after = observe_proc(Path::new("/proc"), pid)
                .map_err(|e| e.to_string())?
                .ok_or("the released process is gone before its sleep ended")?;
            if after.start_time != identity.start_time {
                return Err(format!(
                    "the start time changed across the exec: {} then {}",
                    identity.start_time, after.start_time
                ));
            }
            let now = comm(pid);
            if now == held_comm || now != "sh" {
                return Err(format!(
                    "pid {pid} is {now:?} after release, {held_comm:?} before"
                ));
            }
            Ok(4)
        })();
        out.push(("authorized-release-execs-with-a-stable-pid", r));
        let _ = svc.j.complete(
            &ticket,
            Outcome::Succeeded(json!({})),
            Some((id, Lifecycle::Running, None)),
        );
        // SAFETY: a signal to the pid this case started and pinned by start time above.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        let _ = (held.wait)();
        let _ = std::fs::remove_file(&sentinel);
        Ok(())
    }

    fn closed_barrier(launcher: &dyn HoldLauncher, dir: &Path, boot: &str) -> Result<u32, String> {
        let mut svc = Svc::open(dir, boot, "aborted")?;
        let (id, _prep) = svc.preparing()?;
        let (inside, sentinel) = launcher.sentinel("aborted");
        let _ = std::fs::remove_file(&sentinel);
        let argv = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!("echo ran > {inside}"),
        ];
        let (barrier, read) = Barrier::new(id).map_err(|e| e.to_string())?;
        let mut held = launcher
            .prepare(&argv, read)
            .map_err(|e| format!("prepare: {e}"))?;
        barrier.abort();
        let line = read_line(&mut held.status, Duration::from_secs(10))
            .map_err(|e| format!("status: {e}"))?;
        let code = (held.wait)();
        let mut n = 1;
        let failure = line.as_deref().and_then(ns::parse_status_line);
        if failure != Some((ns::Step::Barrier, libc::ECANCELED)) {
            return Err(format!("the closed barrier reported {line:?}"));
        }
        n += 1;
        if code != SETUP_FAILED {
            return Err(format!(
                "the closed barrier exited {code}, not {SETUP_FAILED}"
            ));
        }
        n += 1;
        if sentinel.exists() {
            return Err("a closed barrier ran application code".into());
        }
        Ok(n)
    }

    /// How the fixture launcher breaks the barrier, for the defeat run.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Defeat {
        /// The job says "prepared" and execs at once: the barrier is released before any authorization.
        ReleaseBeforeAuthorization,
    }

    /// A fixture launcher with no isolation: a forked child that holds at the same barrier code fastenv-ns runs
    /// (`ns::hold_at_barrier`), then execs. It proves the barrier protocol on any host. It is not a launch path
    /// and makes no isolation claim: grant-tier proof is the same conformance run through fastenv-ns on a grant
    /// host (`crates/fastenv/tests/grant_host.rs`).
    pub struct PlainHold {
        pub dir: PathBuf,
        pub defeat: Option<Defeat>,
    }

    impl HoldLauncher for PlainHold {
        fn name(&self) -> String {
            match self.defeat {
                None => "plain-hold".into(),
                Some(d) => format!("plain-hold-defeat-{d:?}"),
            }
        }

        fn sentinel(&self, tag: &str) -> (String, PathBuf) {
            let p = self.dir.join(format!("sentinel-{tag}"));
            (p.display().to_string(), p)
        }

        /// The held child reads the release environment with the same code fastenv-ns runs.
        fn delivers_release_env(&self) -> bool {
            true
        }

        fn prepare(&self, argv: &[String], barrier: OwnedFd) -> io::Result<Held> {
            let args: Vec<CString> = argv
                .iter()
                .map(|a| CString::new(a.as_bytes()))
                .collect::<Result<_, _>>()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let mut ptrs: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
            ptrs.push(std::ptr::null());
            let mut fds = [0i32; 2];
            // SAFETY: fds is a valid two-int buffer.
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: pipe2 returned two new descriptors.
            let (status_r, status_w) =
                unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
            let skip = self.defeat == Some(Defeat::ReleaseBeforeAuthorization);
            let (b, s) = (barrier.as_raw_fd(), status_w.as_raw_fd());
            // Allocated before the fork, so the held child allocates nothing.
            let mut env_buf: Box<[u8; ns::RELEASE_ENV_MAX]> = Box::new([0u8; ns::RELEASE_ENV_MAX]);
            let mut env_len = 0usize;
            // SAFETY: the child makes only async-signal-safe system calls on memory prepared above, then
            // execs or exits.
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                return Err(io::Error::last_os_error());
            }
            if pid == 0 {
                unsafe {
                    let hb = libc::fcntl(b, libc::F_DUPFD, 10);
                    let hs = libc::fcntl(s, libc::F_DUPFD, 10);
                    if hb < 0
                        || hs < 0
                        || libc::dup2(hs, STATUS_FD) < 0
                        || libc::dup2(hb, BARRIER_FD) < 0
                    {
                        libc::_exit(SETUP_FAILED);
                    }
                    // Hold no descriptor of another test's barrier while held.
                    libc::close_range(BARRIER_FD as u32 + 1, u32::MAX, 0);
                    if skip {
                        const LINE: &[u8] = b"prepared\n";
                        libc::write(STATUS_FD, LINE.as_ptr().cast(), LINE.len());
                    } else {
                        match ns::hold_at_barrier_env(STATUS_FD, &mut env_buf) {
                            Ok(n) => env_len = n,
                            Err((step, e)) => {
                                let mut buf = [0u8; 32];
                                let n = fmt_status(&mut buf, step as u8, e);
                                libc::write(STATUS_FD, buf.as_ptr().cast(), n);
                                libc::_exit(SETUP_FAILED);
                            }
                        }
                    }
                    libc::fcntl(STATUS_FD, libc::F_SETFD, libc::FD_CLOEXEC);
                    ns::exec_with_release_env(&ptrs, &mut env_buf, env_len);
                    libc::_exit(127);
                }
            }
            drop(status_w);
            drop(barrier);
            let mut status = status_r;
            match read_line(&mut status, Duration::from_secs(10)) {
                Ok(Some(l)) if l == PREPARED_LINE => {}
                other => {
                    // SAFETY: the child this call forked.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    ns::wait_for(pid);
                    return Err(io::Error::other(format!(
                        "the job did not say prepared: {other:?}"
                    )));
                }
            }
            Ok(Held {
                pid: pid as u32,
                status,
                wait: Box::new(move || ns::exit_code(ns::wait_for(pid))),
                // This fixture leaves the job the descriptors it inherited, so
                // there is no capture pipe to hand over.
                output: None,
                relay_agent: None,
            })
        }
    }

    /// Write "<step> <errno>\n" into `buf` without allocating. Returns the length.
    fn fmt_status(buf: &mut [u8; 32], step: u8, e: i32) -> usize {
        fn put(buf: &mut [u8; 32], at: &mut usize, mut v: u64) {
            let mut tmp = [0u8; 20];
            let mut i = 0;
            loop {
                tmp[i] = b'0' + (v % 10) as u8;
                v /= 10;
                i += 1;
                if v == 0 {
                    break;
                }
            }
            while i > 0 {
                i -= 1;
                buf[*at] = tmp[i];
                *at += 1;
            }
        }
        let mut at = 0;
        put(buf, &mut at, step as u64);
        buf[at] = b' ';
        at += 1;
        put(buf, &mut at, e.unsigned_abs() as u64);
        buf[at] = b'\n';
        at + 1
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_status_line_is_written_without_allocating() {
            let mut buf = [0u8; 32];
            let n = fmt_status(&mut buf, ns::Step::Barrier as u8, libc::ECANCELED);
            let line = std::str::from_utf8(&buf[..n]).unwrap();
            assert_eq!(
                ns::parse_status_line(line),
                Some((ns::Step::Barrier, libc::ECANCELED))
            );
        }
    }
}

#[cfg(test)]
mod mount_tests {
    use super::*;
    use crate::ns::Bind;

    fn bind(target: &str, ro: bool) -> Bind {
        Bind {
            source: PathBuf::from("/vol/data"),
            target: PathBuf::from(target),
            read_only: ro,
        }
    }

    struct Bare;
    impl HoldLauncher for Bare {
        fn name(&self) -> String {
            "bare".into()
        }
        fn sentinel(&self, _: &str) -> (String, PathBuf) {
            (String::new(), PathBuf::new())
        }
        fn prepare(&self, _: &[String], _: OwnedFd) -> io::Result<Held> {
            Err(io::Error::other("plain prepare reached"))
        }
    }

    fn fd() -> OwnedFd {
        Barrier::new(IncarnationId::parse("00000000-0000-4000-8000-000000000001").unwrap())
            .unwrap()
            .1
    }

    #[test]
    fn a_launcher_that_mounts_nothing_refuses_a_mounted_job_and_says_so() {
        assert!(!Bare.mounts_job_root_and_volumes());
        let m = JobMounts {
            root: Some(PathBuf::from("/cache/trees/abc")),
            binds: vec![],
        };
        let e = Bare
            .prepare_mounted(&[], fd(), vec![], &Default::default(), &m)
            .err()
            .unwrap();
        assert!(
            e.to_string().contains("mounts no job root or volume"),
            "{e}"
        );
        // Empty mounts are the plain launch: the default reaches `prepare`.
        let e = Bare
            .prepare_mounted(
                &[],
                fd(),
                vec![],
                &Default::default(),
                &JobMounts::default(),
            )
            .err()
            .unwrap();
        assert!(e.to_string().contains("plain prepare reached"), "{e}");
    }

    #[test]
    fn mount_shapes_that_could_escape_or_collide_are_refused() {
        let ok = JobMounts {
            root: Some(PathBuf::from("/cache/trees/abc")),
            binds: vec![bind("/data", false), bind("/ro", true)],
        };
        assert_eq!(ok.check_shape(), Ok(()));
        for bad in [
            JobMounts {
                root: Some(PathBuf::from("relative")),
                binds: vec![],
            },
            JobMounts {
                root: None,
                binds: vec![bind("/a/../etc", false)],
            },
            JobMounts {
                root: None,
                binds: vec![bind("/", false)],
            },
            JobMounts {
                root: None,
                binds: vec![bind("/data", false), bind("/data", true)],
            },
        ] {
            assert!(bad.check_shape().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn apply_replaces_the_spec_root_and_binds_so_the_daemon_decides_both() {
        let mut spec = crate::ns::RunSpec::parse(
            &[
                "--root",
                "/somewhere/else",
                "--bind",
                "/x",
                "/y",
                "rw",
                "--",
                "/bin/true",
            ]
            .map(std::ffi::OsString::from),
        )
        .unwrap();
        let m = JobMounts {
            root: Some(PathBuf::from("/cache/trees/abc")),
            binds: vec![bind("/data", true)],
        };
        m.apply(&mut spec);
        assert_eq!(spec.root, PathBuf::from("/cache/trees/abc"));
        assert_eq!(spec.binds, vec![bind("/data", true)]);
        let args = spec.to_args();
        assert!(args.windows(4).any(|w| w[0] == "--bind" && w[3] == "ro"));
    }
}
