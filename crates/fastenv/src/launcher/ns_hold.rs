//! The production `HoldLauncher`: fastenv-ns under the host grant
//! (feature `fastenv-hold-launcher-mounts-implementation`).
//!
//! Canonical docs: "The job's root and volume mounts, as implemented" and "The production launcher, as
//! implemented" in `crates/fastenv/docs/service-seam.md`, and `redesign-architecture.md` (rootless policy).
//!
//! [`NsHold`] starts a job by running the installed `fastenv-ns run --barrier`. fastenv-ns installs every
//! layer, holds the job at the barrier and says "prepared". This module adds no privilege: it spawns the
//! one binary the grant covers, as the daemon's own user, and never makes a namespace or a mount itself.
//!
//! What it mounts. `JobMounts::root` is the job's root: the pinned, verified image tree. The launcher passes
//! `--pinned-root`, so fastenv-ns makes the root bind read-only before any other mount and mounts only onto
//! directories the tree already holds (`ns::require_under`). Where the operator turned on
//! `make_mount_points` and the tree lacks one, the tree is an overlay's lower layer instead
//! (`mount_points`), and the job's root is read-only all the same. `JobMounts::binds` are the volumes, bound
//! inside the job's own mount namespace, read-only exactly where the daemon said so. A job with no admitted
//! image keeps a fresh empty scratch root plus the operator's `host_binds`.
//!
//! What it delivers (`fastenv-server-delivers-job-env-and-files`). A job's environment is fastenv-ns's own
//! (`ns::RunSpec`), so [`JobDelivery::env`] is set on the fastenv-ns process, over `PATH` and `HOME`, and
//! nothing else is inherited. Each [`JobDelivery::files`] entry is written with its mode into a fresh `0700`
//! directory under `scratch` and bound read-only at its path, after every other bind; the directory goes
//! when the job is reaped. Both work on every installed fastenv-ns, because neither needs a launcher feature:
//! fastenv-ns has always passed its environment to the job and bound a file source onto a file. A pinned
//! tree must already hold the file (the server checks that before the launch).
//!
//! What it claims. [`NsHold::mounts_job_root_and_volumes`] is true only when the launcher binary at
//! `launcher` printed every name in [`REQUIRED_FEATURES`] from `fastenv-ns features`. A launcher installed
//! before those features is observed as lacking them, and the server then refuses a job that needs a mount
//! as unsupported instead of starting it in the wrong root. Nothing here is claimed from a build constant.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::barrier::{read_line, Held, HoldLauncher, JobDelivery, JobMounts};
use super::mount_points;
use crate::ns::{self, Bind, RunSpec};
use crate::relay::{AgentSpec, RELAY_FD_BASE};

/// The launcher features this production launcher needs to mount a job's root and volumes.
pub const REQUIRED_FEATURES: [&str; 2] = ["barrier", "pinned-root"];

/// How a test breaks delivery, for the defeat run of `fastenv-server-delivers-job-env-and-files`. It exists
/// only when debug assertions are on.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryDefeat {
    /// Start the job with `PATH` and `HOME` only, as this launcher did before the feature.
    DropEnv,
}

/// fastenv-ns as a `HoldLauncher`.
#[derive(Debug)]
pub struct NsHold {
    /// The installed launcher, normally `grant::GRANT_PATH`.
    pub launcher: PathBuf,
    /// A host directory bound read-write at `/workspace` in a job with no admitted image.
    pub workspace: PathBuf,
    /// Where a job with no admitted image gets its empty scratch root.
    pub scratch: PathBuf,
    /// Read-only host binds for a job with no admitted image (the operator's choice, empty by default).
    pub host_binds: Vec<Bind>,
    /// Make a mount point the pinned image lacks, in an overlay of the one launch (`mount_points`). Off by
    /// default, and then such a mount is refused. `wire_serve` sets it from the operator's `ci` section.
    pub make_mount_points: bool,
    /// What the installed launcher printed for `features`, or why it could not be asked.
    features: Result<Vec<String>, String>,
    next: AtomicU64,
    /// Start each launcher in a process group of its own, so a signal to the group of the process that
    /// serves, such as a terminal's interrupt, reaches no job. The job still ends with that process
    /// (`PR_SET_PDEATHSIG`). Off for `fastenv serve`. The throwaway server turns it on.
    pub own_process_group: bool,
    /// The defeat run's switch. `None` everywhere else.
    #[cfg(debug_assertions)]
    pub defeat: Option<DeliveryDefeat>,
}

impl NsHold {
    /// Ask the launcher at `launcher` which protocol it speaks. The answer is observed, never assumed.
    pub fn observe(launcher: impl Into<PathBuf>, workspace: PathBuf, scratch: PathBuf) -> NsHold {
        let launcher = launcher.into();
        let features = ask_features(&launcher);
        NsHold {
            launcher,
            workspace,
            scratch,
            host_binds: Vec::new(),
            make_mount_points: false,
            features,
            next: AtomicU64::new(0),
            own_process_group: false,
            #[cfg(debug_assertions)]
            defeat: None,
        }
    }

    /// A launcher with a stated feature list, for tests that cannot run the installed binary.
    pub fn with_features(
        launcher: impl Into<PathBuf>,
        workspace: PathBuf,
        scratch: PathBuf,
        features: &str,
    ) -> NsHold {
        NsHold {
            launcher: launcher.into(),
            workspace,
            scratch,
            host_binds: Vec::new(),
            make_mount_points: false,
            features: Ok(features.split_whitespace().map(str::to_owned).collect()),
            next: AtomicU64::new(0),
            own_process_group: false,
            #[cfg(debug_assertions)]
            defeat: None,
        }
    }

    /// The features observed, or the reason none could be.
    pub fn features(&self) -> Result<&[String], &str> {
        self.features
            .as_ref()
            .map(Vec::as_slice)
            .map_err(String::as_str)
    }

    /// The required features this launcher does not list. Empty means it can mount.
    pub fn missing_features(&self) -> Vec<&'static str> {
        match &self.features {
            Ok(f) => REQUIRED_FEATURES
                .iter()
                .copied()
                .filter(|r| !f.iter().any(|x| x == r))
                .collect(),
            Err(_) => REQUIRED_FEATURES.to_vec(),
        }
    }

    /// The `RunSpec` for a launch. Pure: it starts nothing. `root` is the pinned image tree when the
    /// daemon verified one, else `scratch_root` (a fresh empty directory) with the operator's binds.
    pub fn spec(
        &self,
        argv: &[String],
        mounts: &JobMounts,
        agent: &AgentSpec,
        scratch_root: &Path,
    ) -> RunSpec {
        let mut spec = RunSpec {
            root: scratch_root.to_path_buf(),
            overlay: None,
            binds: Vec::new(),
            cgroup: None,
            cwd: "/".into(),
            command: argv.to_vec(),
            map_user: None,
            barrier: true,
            relay: if agent.is_empty() {
                None
            } else {
                Some(agent.clone())
            },
            pinned_root: false,
        };
        match &mounts.root {
            Some(_) => {
                mounts.apply(&mut spec);
                spec.pinned_root = true;
            }
            None => {
                spec.binds = self.host_binds.clone();
                spec.binds.push(Bind {
                    source: self.workspace.clone(),
                    target: "/workspace".into(),
                    read_only: false,
                });
                spec.binds.extend(mounts.binds.iter().cloned());
                spec.cwd = "/workspace".into();
            }
        }
        spec
    }

    /// The environment fastenv-ns, and so the job, starts with: `PATH` and `HOME`, then each delivered
    /// variable, which replaces either of those by name. Nothing is inherited from the daemon.
    pub fn job_env(&self, delivery: &JobDelivery) -> Vec<(String, String)> {
        let mut env = vec![
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("HOME".to_owned(), "/nonexistent".to_owned()),
        ];
        #[cfg(debug_assertions)]
        if self.defeat == Some(DeliveryDefeat::DropEnv) {
            return env;
        }
        for (k, v) in &delivery.env {
            env.retain(|(n, _)| n != k);
            env.push((k.clone(), v.clone()));
        }
        env
    }

    /// Write each delivered file into `dir` with its mode and return the read-only binds that show them
    /// at their paths. A file whose path is, contains or lies under another bind's target is refused: it
    /// would be hidden by that bind or written into its source.
    fn file_binds(dir: &Path, delivery: &JobDelivery, binds: &[Bind]) -> io::Result<Vec<Bind>> {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut out = Vec::new();
        for (i, f) in delivery.files.iter().enumerate() {
            if f.mode & !0o777 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("file {} asks for mode {:o}", f.path.display(), f.mode),
                ));
            }
            if let Some(b) = binds
                .iter()
                .find(|b| f.path.starts_with(&b.target) || b.target.starts_with(&f.path))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "file {} overlaps the bind at {}",
                        f.path.display(),
                        b.target.display()
                    ),
                ));
            }
            let source = dir.join(format!("file-{i}"));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&source)?;
            file.write_all(&f.content)?;
            file.sync_all()?;
            // The umask never narrows the mode the spec asked for.
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(f.mode))?;
            out.push(Bind {
                source,
                target: f.path.clone(),
                read_only: true,
            });
        }
        Ok(out)
    }

    fn start(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &AgentSpec,
        mounts: &JobMounts,
        delivery: &JobDelivery,
    ) -> io::Result<Held> {
        mounts
            .check_shape()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let missing = self.missing_features();
        if delivery.user.is_some() && !self.maps_user() {
            return Err(io::Error::other(format!(
                "the launcher at {} does not list map-user: reinstall it from this commit",
                self.launcher.display()
            )));
        }
        let needs_relay = !agent.is_empty() || !job_ends.is_empty();
        if !mounts.is_empty() && !self.mounts_job_root_and_volumes() {
            return Err(io::Error::other(format!(
                "the launcher at {} does not list {:?}: reinstall it from this commit",
                self.launcher.display(),
                missing
            )));
        }
        if needs_relay && missing.contains(&"relay") {
            return Err(io::Error::other(format!(
                "the launcher at {} does not list relay: reinstall it from this commit",
                self.launcher.display()
            )));
        }
        // A job with no admitted image runs in a fresh empty root the launcher fills with binds.
        let scratch_root = if mounts.root.is_some() {
            None
        } else {
            let n = self.next.fetch_add(1, Ordering::SeqCst);
            let dir = self
                .scratch
                .join(format!("root-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir)?;
            Some(dir)
        };
        let mut spec = self.spec(
            argv,
            mounts,
            agent,
            scratch_root.as_deref().unwrap_or_else(|| Path::new("/")),
        );
        // The delivered files: a fresh 0700 directory the job never sees, one file per entry, each bound
        // read-only after every other bind.
        let files_dir = if delivery.files.is_empty() {
            None
        } else {
            let n = self.next.fetch_add(1, Ordering::SeqCst);
            let dir = self
                .scratch
                .join(format!("files-{}-{n}", std::process::id()));
            Some(dir)
        };
        let mut made: Vec<PathBuf> = scratch_root.iter().cloned().collect();
        let cleanup = |made: &[PathBuf]| {
            for d in made {
                mount_points::unlock(d);
                let _ = std::fs::remove_dir_all(d);
            }
        };
        // An image that lacks a mount point is the lower layer of an overlay only this launch has. fastenv-ns
        // takes an overlay or `--pinned-root`, and with either the job's root is read-only before it runs.
        if let Some(lower) = mounts.root.as_deref().filter(|_| self.make_mount_points) {
            use std::os::unix::fs::DirBuilderExt;
            let files = delivery.files.iter().map(|f| f.path.as_path());
            let missing = mount_points::missing(mounts, files)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            if missing {
                let n = self.next.fetch_add(1, Ordering::SeqCst);
                let dir = self
                    .scratch
                    .join(format!("points-{}-{n}", std::process::id()));
                std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
                made.push(dir.clone());
                match mount_points::overlay(&dir, lower) {
                    Ok((root, overlay)) => {
                        spec.root = root;
                        spec.overlay = Some(overlay);
                        spec.pinned_root = false;
                    }
                    Err(e) => {
                        cleanup(&made);
                        return Err(e);
                    }
                }
            }
        }
        if let Some(dir) = &files_dir {
            use std::os::unix::fs::DirBuilderExt;
            if let Err(e) = std::fs::DirBuilder::new().mode(0o700).create(dir) {
                cleanup(&made);
                return Err(e);
            }
            made.push(dir.clone());
            match Self::file_binds(dir, delivery, &spec.binds) {
                Ok(b) => spec.binds.extend(b),
                Err(e) => {
                    cleanup(&made);
                    return Err(e);
                }
            }
        }
        // The server admitted the identity against `maps_user`. A launcher built without it never starts the
        // job as another one.
        spec.map_user = delivery.user;
        let env = self.job_env(delivery);
        match self.spawn(spec, barrier, job_ends, &env) {
            Ok(mut held) => {
                if !made.is_empty() {
                    let inner = std::mem::replace(&mut held.wait, Box::new(|| -1));
                    held.wait = Box::new(move || {
                        let code = inner();
                        for d in &made {
                            mount_points::unlock(d);
                            let _ = std::fs::remove_dir_all(d);
                        }
                        code
                    });
                }
                Ok(held)
            }
            Err(e) => {
                cleanup(&made);
                Err(e)
            }
        }
    }

    fn spawn(
        &self,
        spec: RunSpec,
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        env: &[(String, String)],
    ) -> io::Result<Held> {
        let mut fds = [0i32; 2];
        // SAFETY: fds is a valid two-int buffer.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe2 returned two descriptors nobody else owns.
        let (mut status, status_w) =
            unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let (b, s) = (barrier.as_raw_fd(), status_w.as_raw_fd());
        let relay: Vec<i32> = job_ends.iter().map(AsRawFd::as_raw_fd).collect();
        if relay.len() > 64 {
            return Err(io::Error::other("more relay descriptors than the bound"));
        }
        let mut cmd = Command::new(&self.launcher);
        // The job's environment is fastenv-ns's own (`ns::RunSpec`), so this is exactly what the job
        // starts with. fastenv-ns is static, so no variable here reaches a loader (G-5).
        cmd.args(spec.to_args())
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null());
        if self.own_process_group {
            cmd.process_group(0);
        }
        // One pipe carries the job's stdout and stderr. The launcher gives the job the write end as
        // descriptors 1 and 2, and the daemon keeps the read end as `Held::output`: it is the only reader.
        let (out_r, out_w) = capture_pipe()?;
        // Defeat run (debug builds only): the launcher as it was, with the job on the daemon's own
        // stdout and stderr and no capture pipe. The capture tests must fail under it.
        let defeat_no_pipe = cfg!(debug_assertions)
            && std::env::var("FASTENV_DEFEAT_NS_NO_CAPTURE_PIPE").as_deref() == Ok("1");
        let out_r = if defeat_no_pipe {
            None
        } else {
            cmd.stdout(Stdio::from(out_w.try_clone()?))
                .stderr(Stdio::from(out_w));
            Some(out_r)
        };
        // SAFETY: only fcntl, dup2 and close_range between fork and exec, on numbers prepared above.
        unsafe {
            cmd.pre_exec(move || {
                // Move every source above the destinations first, so a dup2 never overwrites one.
                let high = 200;
                let hb = libc::fcntl(b, libc::F_DUPFD, high);
                let hs = libc::fcntl(s, libc::F_DUPFD, high);
                if hb < 0 || hs < 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut moved = [0i32; 64];
                for (i, fd) in relay.iter().enumerate() {
                    moved[i] = libc::fcntl(*fd, libc::F_DUPFD, high);
                    if moved[i] < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if libc::dup2(hs, ns::STATUS_FD) < 0 || libc::dup2(hb, ns::BARRIER_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                for (i, fd) in moved.iter().take(relay.len()).enumerate() {
                    if libc::dup2(*fd, RELAY_FD_BASE + i as i32) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                // Everything else closes on exec. The destinations stay open: dup2 clears
                // close-on-exec, and this range starts past them.
                libc::close_range(
                    (RELAY_FD_BASE as u32) + relay.len() as u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC as i32,
                );
                Ok(())
            });
        }
        let spawned = cmd.spawn();
        // The command owns the write ends. Dropping it leaves the launcher and its job the only
        // writers, so the read end reaches EOF when the job's tree is gone.
        drop(cmd);
        let mut child = spawned?;
        drop(status_w);
        drop(barrier);
        // The launcher has the job's ends. The daemon holds none, so only the agent does.
        drop(job_ends);
        match read_line(&mut status, Duration::from_secs(20)) {
            Ok(Some(l)) if l == ns::PREPARED_LINE => {}
            other => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other(format!(
                    "the job did not say prepared: {other:?}"
                )));
            }
        }
        let job = match job_pid(child.id()) {
            Some(p) => p,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other("the held job has no host pid"));
            }
        };
        Ok(Held {
            pid: job,
            status,
            wait: Box::new(move || child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1)),
            output: out_r,
            // The relay agent is a child of the job's own PID 1, which the kernel reaps with the
            // namespace (`ns::start_relay_agent`).
            relay_agent: None,
        })
    }
}

/// A pipe whose read end is close-on-exec and whose write end is owned. `Stdio` clears close-on-exec on
/// the copy it dups onto 1 and 2, so the job gets the write end and never the read end.
fn capture_pipe() -> io::Result<(File, std::os::fd::OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-int buffer.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two descriptors nobody else owns.
    Ok(unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

impl HoldLauncher for NsHold {
    fn name(&self) -> String {
        "fastenv-ns".into()
    }

    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        (
            format!("/workspace/sentinel-{tag}"),
            self.workspace.join(format!("sentinel-{tag}")),
        )
    }

    fn prepare(&self, argv: &[String], barrier: OwnedFd) -> io::Result<Held> {
        self.start(
            argv,
            barrier,
            Vec::new(),
            &AgentSpec::default(),
            &JobMounts::default(),
            &JobDelivery::default(),
        )
    }

    fn prepare_relayed(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &AgentSpec,
    ) -> io::Result<Held> {
        self.start(
            argv,
            barrier,
            job_ends,
            agent,
            &JobMounts::default(),
            &JobDelivery::default(),
        )
    }

    fn mounts_job_root_and_volumes(&self) -> bool {
        self.missing_features().is_empty()
    }

    fn makes_mount_points(&self) -> bool {
        self.make_mount_points
    }

    // fastenv-ns sets `PR_SET_PDEATHSIG` (owner decision of 6 November 2026, "A job ends with its server").
    fn jobs_end_with_server(&self) -> bool {
        true
    }

    fn prepare_mounted(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &AgentSpec,
        mounts: &JobMounts,
    ) -> io::Result<Held> {
        self.start(
            argv,
            barrier,
            job_ends,
            agent,
            mounts,
            &JobDelivery::default(),
        )
    }

    fn delivers_env(&self) -> bool {
        true
    }

    /// True only when the installed fastenv-ns printed `map-user`, observed as every feature is.
    fn maps_user(&self) -> bool {
        self.features
            .as_ref()
            .is_ok_and(|f| f.iter().any(|x| x == "map-user"))
    }

    /// True only when the installed fastenv-ns printed `release-env` from `fastenv-ns features`. A
    /// launcher installed before it reads the release environment as a protocol error, so it is never
    /// claimed from a build constant.
    fn delivers_release_env(&self) -> bool {
        self.features
            .as_ref()
            .is_ok_and(|f| f.iter().any(|x| x == "release-env"))
    }

    /// True only when the installed fastenv-ns printed `relay-probe-reuse`: its relay agent keeps a
    /// probe pair whose connect found nothing accepting open for the next probe.
    fn reuses_refused_probe_pairs(&self) -> bool {
        self.features
            .as_ref()
            .is_ok_and(|f| f.iter().any(|x| x == "relay-probe-reuse"))
    }

    /// True only when the installed fastenv-ns printed `relay-pair-reuse`.
    fn reuses_relay_pairs(&self) -> bool {
        self.features
            .as_ref()
            .is_ok_and(|f| f.iter().any(|x| x == "relay-pair-reuse"))
    }

    /// True only when the installed fastenv-ns printed `relay-datagram-ingress`.
    fn serves_datagram_ingress(&self) -> bool {
        self.features
            .as_ref()
            .is_ok_and(|f| f.iter().any(|x| x == "relay-datagram-ingress"))
    }

    fn delivers_files(&self) -> bool {
        true
    }

    fn prepare_delivered(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &AgentSpec,
        mounts: &JobMounts,
        delivery: &JobDelivery,
    ) -> io::Result<Held> {
        self.start(argv, barrier, job_ends, agent, mounts, delivery)
    }
}

/// What `<launcher> features` prints, split. A launcher that predates the command prints its usage and
/// exits non-zero, which is an error here and so lists no feature.
fn ask_features(launcher: &Path) -> Result<Vec<String>, String> {
    let out = Command::new(launcher)
        .arg("features")
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", launcher.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} does not answer `features` (it predates the barrier protocol)",
            launcher.display()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect())
}

/// The children of `pid`, from /proc.
fn children(pid: u32) -> Vec<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}

/// The host pid of the held job: fastenv-ns, then PID 1 of the job's namespace, then the job. PID 1 also
/// parents the relay agent, which closed the barrier descriptor, so the held job is the child that still
/// has it. Where that cannot be read, the later child is the job (the agent is forked first).
fn job_pid(launcher: u32) -> Option<u32> {
    let pid1 = *children(launcher).first()?;
    let kids = children(pid1);
    let holds_barrier =
        |p: &u32| std::fs::symlink_metadata(format!("/proc/{p}/fd/{}", ns::BARRIER_FD)).is_ok();
    kids.iter()
        .copied()
        .find(holds_barrier)
        .or_else(|| kids.iter().copied().max())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hold(features: &str) -> NsHold {
        NsHold::with_features(
            "/nonexistent/fastenv-ns",
            "/ws".into(),
            "/scratch".into(),
            features,
        )
    }

    #[test]
    fn a_launcher_claims_mounts_only_when_it_lists_the_features() {
        assert!(hold("barrier relay pinned-root").mounts_job_root_and_volumes());
        let stale = hold("barrier map-user nest-scope nest-narrow relay");
        assert!(!stale.mounts_job_root_and_volumes());
        assert_eq!(stale.missing_features(), vec!["pinned-root"]);
        let none = NsHold::observe("/nonexistent/fastenv-ns", "/ws".into(), "/s".into());
        assert!(!none.mounts_job_root_and_volumes());
        assert!(none.features().is_err());
    }

    #[test]
    fn a_user_is_mapped_only_by_a_launcher_that_lists_map_user() {
        assert!(HoldLauncher::maps_user(&hold("barrier map-user")));
        assert!(!HoldLauncher::maps_user(&hold("barrier relay pinned-root")));
    }

    #[test]
    fn this_build_of_the_launcher_lists_what_the_production_launcher_requires() {
        for f in REQUIRED_FEATURES {
            assert!(
                ns::FEATURES.split_whitespace().any(|x| x == f),
                "{f} missing from ns::FEATURES"
            );
        }
    }

    #[test]
    fn a_pinned_root_job_gets_the_tree_as_its_read_only_root_and_the_volumes_as_binds() {
        let h = hold("barrier relay pinned-root");
        let mounts = JobMounts {
            root: Some("/cache/trees/abc".into()),
            binds: vec![
                Bind {
                    source: "/vols/data".into(),
                    target: "/data".into(),
                    read_only: false,
                },
                Bind {
                    source: "/vols/ref".into(),
                    target: "/ref".into(),
                    read_only: true,
                },
            ],
        };
        let argv = vec!["/bin/app".to_owned()];
        let s = h.spec(&argv, &mounts, &AgentSpec::default(), Path::new("/unused"));
        assert_eq!(s.root, Path::new("/cache/trees/abc"));
        assert!(s.pinned_root && s.barrier);
        assert_eq!(
            s.binds, mounts.binds,
            "no operator bind joins a pinned tree"
        );
        let args = s.to_args();
        assert!(args.iter().any(|a| a == "--pinned-root"));
        let back = RunSpec::parse(&args[1..]).unwrap();
        assert_eq!(back.root, s.root);
        assert!(back.pinned_root);
        assert_eq!(back.binds, s.binds);
    }

    #[test]
    fn a_job_with_no_image_keeps_a_scratch_root_and_is_never_marked_pinned() {
        let mut h = hold("barrier relay pinned-root");
        h.host_binds = vec![Bind {
            source: "/usr".into(),
            target: "/usr".into(),
            read_only: true,
        }];
        let s = h.spec(
            &["/bin/sh".to_owned()],
            &JobMounts::default(),
            &AgentSpec::default(),
            Path::new("/scratch/root-1"),
        );
        assert_eq!(s.root, Path::new("/scratch/root-1"));
        assert!(!s.pinned_root);
        assert_eq!(s.binds.len(), 2);
    }

    #[test]
    fn delivered_env_replaces_path_and_home_by_name_and_inherits_nothing_else() {
        let h = hold("barrier");
        let d = JobDelivery {
            user: None,
            env: vec![
                ("APP_MODE".into(), "prod".into()),
                ("HOME".into(), "/home/app".into()),
            ],
            files: vec![],
        };
        let env = h.job_env(&d);
        assert_eq!(
            env,
            vec![
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                ("APP_MODE".to_owned(), "prod".to_owned()),
                ("HOME".to_owned(), "/home/app".to_owned()),
            ]
        );
    }

    #[test]
    fn delivered_files_are_written_with_their_mode_and_bound_read_only() {
        use crate::launcher::barrier::DeliveredFile;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let d = JobDelivery {
            user: None,
            env: vec![],
            files: vec![DeliveredFile {
                path: "/srv/secrets/db".into(),
                content: b"s3cret".to_vec(),
                mode: 0o400,
            }],
        };
        let binds = NsHold::file_binds(dir.path(), &d, &[]).unwrap();
        assert_eq!(binds.len(), 1);
        assert!(binds[0].read_only);
        assert_eq!(binds[0].target, Path::new("/srv/secrets/db"));
        let md = std::fs::metadata(&binds[0].source).unwrap();
        assert_eq!(md.permissions().mode() & 0o7777, 0o400);
        assert_eq!(std::fs::read(&binds[0].source).unwrap(), b"s3cret");

        // A file under another bind would be written into that bind's source or hidden by it.
        let other = tempfile::tempdir().unwrap();
        let ws = Bind {
            source: "/ws".into(),
            target: "/srv".into(),
            read_only: false,
        };
        let err = NsHold::file_binds(other.path(), &d, &[ws]).unwrap_err();
        assert!(err.to_string().contains("overlaps"), "{err}");
    }

    #[test]
    fn a_stale_launcher_refuses_a_mounted_job_by_name_and_starts_nothing() {
        let h = hold("barrier map-user nest-scope nest-narrow relay");
        let (_b, read) = crate::launcher::barrier::Barrier::new(
            crate::backend::IncarnationId::parse("00000000-0000-4000-8000-000000000001").unwrap(),
        )
        .unwrap();
        let mounts = JobMounts {
            root: Some("/cache/trees/abc".into()),
            binds: vec![],
        };
        let err = h
            .prepare_mounted(
                &["/bin/app".to_owned()],
                read,
                Vec::new(),
                &AgentSpec::default(),
                &mounts,
            )
            .err()
            .expect("a stale launcher must refuse");
        let text = err.to_string();
        assert!(
            text.contains("pinned-root") && text.contains("reinstall"),
            "{text}"
        );
    }
}
