// `unattended-run-refuses-no-sandbox`: `workctl run` is the loop nobody
// watches, so it never starts an agent on the host. `--debug-no-sandbox` would run
// the agent as the operator's uid with the operator's files, keys and docker
// access. Owner decision 22 October 2026: `--no-sandbox` is retired; `work` and
// `loop` keep `--debug-no-sandbox`, hidden from --help, for debugging only.

/// `workctl-debug-no-sandbox`: `--no-sandbox` is retired. clap would refuse it
/// as unknown and then suggest the similar hidden `--debug-no-sandbox`, which
/// is the one thing a refusal must not do, so the exact token is refused here,
/// before clap parses, with the sandbox command instead. Exits 2, as clap does.
fn refuse_retired_no_sandbox_flag(args: impl Iterator<Item = String>) {
    if let Some(message) = retired_no_sandbox_refusal(args) {
        eprintln!("{message}");
        std::process::exit(2);
    }
}

fn retired_no_sandbox_refusal(mut args: impl Iterator<Item = String>) -> Option<String> {
    args.any(|arg| arg == "--no-sandbox").then(|| {
        "error: unexpected argument '--no-sandbox' found\n\n  \
         --no-sandbox is retired: agents always run in the plan's sandbox.\n  \
         Set one up:  workctl sandbox set --image <image-with-the-agent-cli>"
            .to_string()
    })
}

/// Honoured only by a debug build, so the installed release can never be told
/// to run unattended and unconfined. workctl's own integration tests drive
/// `run` with stand-in vendors and no container, and set it.
const UNATTENDED_NO_SANDBOX_TEST_ENV: &str = "WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX";

fn unattended_no_sandbox_test_override() -> bool {
    cfg!(debug_assertions) && std::env::var_os(UNATTENDED_NO_SANDBOX_TEST_ENV).is_some()
}

/// Refuse an unattended run that would start an agent unconfined, or confined
/// in a container that can reach flowd's files, the plan store or the docker
/// socket. Runs before the loop selects, claims or spawns anything.
fn refuse_unattended_unconfined(
    db: &Database,
    db_path: &Path,
    no_sandbox: bool,
) -> Result<(), String> {
    if no_sandbox {
        if !unattended_no_sandbox_test_override() {
            return Err(
                "workctl run refuses --debug-no-sandbox: an unattended run never starts an agent \
                 on the host, where it would run as your uid with your files, keys and \
                 docker access.\n\
                 Set up the agent sandbox:  workctl sandbox set --image <image-with-the-agent-cli>"
                    .to_string(),
            );
        }
        eprintln!(
            "Warning: {} is set in a debug build; this unattended run starts agents unconfined.",
            UNATTENDED_NO_SANDBOX_TEST_ENV
        );
        return Ok(());
    }
    if db.sandbox.is_configured() {
        unattended_exposure(&db.sandbox, &unattended_protected_paths(db, db_path))?;
    }
    Ok(())
}

/// What an unattended agent container must never see on a same-user install:
/// flowd's config (its policy and push credentials), its runtime directory
/// (the socket), its state and cache, this node's signing key, the plan store
/// (the ledger), and the docker socket.
fn unattended_protected_paths(db: &Database, db_path: &Path) -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/docker.sock"),
        db.config().node_key_path.value.clone(),
        db_path.to_path_buf(),
    ];
    if let Some(layout) = forge_core::config::FlowdLayout::user_from_process() {
        for dir in [&layout.config, &layout.socket, &layout.log_root] {
            if let Some(parent) = dir.parent() {
                paths.push(parent.to_path_buf());
            }
        }
        paths.push(layout.cache_root.clone());
    }
    paths
}

/// Refuse a sandbox whose `docker_args` hand the container the docker socket
/// or bind-mount anything that contains, or sits inside, a protected path.
/// Every other mount the agent gets is built by workctl itself: the worktree
/// and its shadow git tree, a private HOME, and the vendor login.
fn unattended_exposure(
    config: &forge_core::SandboxConfig,
    protected: &[PathBuf],
) -> Result<(), String> {
    if forge_sandbox::identity::docker_socket_mounted(&config.docker_args) {
        return Err(
            "workctl run refuses this sandbox: its docker_args give the agent the docker socket"
                .to_string(),
        );
    }
    if config.env.iter().any(|name| name == "DOCKER_HOST") {
        return Err(
            "workctl run refuses this sandbox: it forwards DOCKER_HOST into the agent".to_string(),
        );
    }
    for source in docker_mount_sources(&config.docker_args) {
        let source = Path::new(&source);
        if !source.is_absolute() {
            continue; // a named volume, not a host path
        }
        if let Some(hit) = protected
            .iter()
            .find(|p| source.starts_with(p) || p.starts_with(source))
        {
            return Err(format!(
                "workctl run refuses this sandbox: its docker_args mount {} into the agent, \
                 which exposes {}",
                source.display(),
                hit.display()
            ));
        }
    }
    Ok(())
}

/// The host side of every `-v`/`--volume`/`--mount` in `docker_args`.
fn docker_mount_sources(docker_args: &[String]) -> Vec<String> {
    let mut sources = Vec::new();
    let mut args = docker_args.iter();
    while let Some(arg) = args.next() {
        let (spec, is_mount) = match arg.as_str() {
            "-v" | "--volume" => (args.next().cloned(), false),
            "--mount" => (args.next().cloned(), true),
            a => match a.strip_prefix("--mount=") {
                Some(spec) => (Some(spec.to_string()), true),
                None => (
                    a.strip_prefix("--volume=")
                        .or_else(|| a.strip_prefix("-v").filter(|s| !s.is_empty()))
                        .map(str::to_string),
                    false,
                ),
            },
        };
        let Some(spec) = spec else { continue };
        let source = if is_mount {
            spec.split(',').find_map(|field| {
                field
                    .strip_prefix("source=")
                    .or_else(|| field.strip_prefix("src="))
                    .map(str::to_string)
            })
        } else {
            spec.split(':').next().map(str::to_string)
        };
        sources.extend(source);
    }
    sources
}

// --- `ctl-run-restarts-on-new-build`: is this still the installed build? ---
//
// A `workctl run` is built to outlive any one unit of work, which means it
// can also outlive the build it is running. On 22 October 2026 one did: the
// runner was a 0.9-era binary, deleted from disk and replaced by 0.10.1 the
// day before, still executing from memory. It kept launching sandboxed
// agents the way the old build did — with no egress proxy — so `claude`
// failed with `duration_api_ms` 0 every time. Those failures were labelled
// `transport`, then `cost-exhausted`; the claude breaker opened for an hour
// and twelve features parked. The loop sat idle about nine hours and
// nothing warned. Every durability mechanism worked exactly as designed on
// top of code that no longer existed on disk.
//
// A process cannot reload itself, so the only honest move is to stop
// dispatching and exit with a code a supervisor can act on. This is the
// detection half: what build this process is, what build is installed at
// the path it was started from, and whether those are still the same.
// `run_continuous` owns what to do about it, and `status` reports it.

/// The marker the Linux kernel appends to `/proc/self/exe` once the file
/// behind a running process is unlinked. Checked by hand on this host:
/// renaming a new file over a running binary — what every install does —
/// unlinks the old dentry, and the link then reads `/path/to/bin (deleted)`.
/// Deleting it outright reads the same, which is the state the 22 October
/// runner was found in.
const DELETED_EXE_SUFFIX: &str = " (deleted)";

/// Honoured only by a debug build, so the installed release can never be
/// told to keep dispatching from a build that is no longer installed. This
/// is the defeat switch the feature's test plan calls for, and it is the
/// same shape, and there for the same reason, as
/// [`UNATTENDED_NO_SANDBOX_TEST_ENV`] above.
const IGNORE_BUILD_REPLACED_TEST_ENV: &str = "WORKCTL_DEBUG_IGNORE_BUILD_REPLACED";

fn build_replaced_check_disabled() -> bool {
    cfg!(debug_assertions) && std::env::var_os(IGNORE_BUILD_REPLACED_TEST_ENV).is_some()
}

/// How one build of `workctl` names itself: the version it was compiled at
/// and the commit it came from, exactly as `--version` renders them. Two
/// builds are the same build when these strings are equal.
fn running_build() -> String {
    format!(
        "{} ({})",
        env!("CARGO_PKG_VERSION"),
        forge_core::GIT_COMMIT
    )
}

/// What the running build is, where it came from, and what the file there
/// looked like when this run started.
struct RunnerBuild {
    /// This process's own build, per [`running_build`].
    running: String,
    /// The path this process was started from, with any
    /// [`DELETED_EXE_SUFFIX`] stripped — the path an install writes to.
    path: PathBuf,
    /// The identity the file at `path` had at startup. Comparing it first
    /// keeps the steady state free of subprocesses: nothing is asked for
    /// its version until the file behind the path has actually changed.
    identity_at_start: Option<String>,
}

/// A running build that is no longer the installed one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplacedBuild {
    /// The build still executing — the stale one.
    running: String,
    /// The build at the same path now, or `None` when nothing there will
    /// say which build it is (the file is gone, or will not answer).
    installed: Option<String>,
    /// The path both builds were, and are, installed at.
    path: PathBuf,
    /// What gave it away, for the line the run exits with.
    how: String,
}

impl ReplacedBuild {
    /// The installed side as a report names it. An unnameable build says so
    /// and says where it looked, rather than being rendered as a version.
    fn installed_label(&self) -> String {
        match &self.installed {
            Some(build) => format!("workctl {}", build),
            None => format!(
                "unnameable — nothing at {} answers --version",
                self.path.display()
            ),
        }
    }
}

impl RunnerBuild {
    /// Capture the running build and the file it came from, once, before the
    /// loop starts.
    fn of_this_process() -> Self {
        let link = std::fs::read_link("/proc/self/exe")
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let path = match link {
            // Already deleted before the loop even started. Keep the real
            // path so the check below can still name what is there now.
            Some(l) => PathBuf::from(l.strip_suffix(DELETED_EXE_SUFFIX).unwrap_or(&l)),
            // No `/proc` to read: fall back to what the process was
            // launched as. Without the link there is no deletion signal, so
            // only a changed build id at that path is detectable.
            None => std::env::current_exe().unwrap_or_default(),
        };
        RunnerBuild {
            running: running_build(),
            identity_at_start: file_identity(&path),
            path,
        }
    }

    /// `Some` when the executable behind this process is no longer the build
    /// installed at its own path: either the file was unlinked, or the file
    /// there now reports a different build.
    ///
    /// An install that lays down the *same* build — a reinstall, a touched
    /// mtime — is not a replacement, even when it unlinked the running
    /// inode: the code on disk and the code in memory agree, so there is
    /// nothing a restart would fix and nothing to warn about.
    fn replaced(&self) -> Option<ReplacedBuild> {
        if build_replaced_check_disabled() {
            return None;
        }
        let deleted = exe_is_deleted();
        if !deleted && file_identity(&self.path) == self.identity_at_start {
            return None;
        }
        let installed = installed_build(&self.path);
        if installed.as_deref() == Some(self.running.as_str()) {
            return None;
        }
        Some(ReplacedBuild {
            running: self.running.clone(),
            installed,
            path: self.path.clone(),
            how: if deleted {
                format!(
                    "the file it was started from, {}, was unlinked",
                    self.path.display()
                )
            } else {
                format!("a different build is installed at {}", self.path.display())
            },
        })
    }
}

/// Whether the kernel says the file behind this process has been unlinked.
/// A `/proc` that cannot be read answers "no": an undetectable replacement
/// must never read as a detected one.
fn exe_is_deleted() -> bool {
    std::fs::read_link("/proc/self/exe")
        .map(|p| p.to_string_lossy().ends_with(DELETED_EXE_SUFFIX))
        .unwrap_or(false)
}

/// The identity of the file at `path`, as cheaply as the OS will state it:
/// the inode it is, on the device it is on, plus size and mtime for a
/// filesystem that recycles inode numbers. `None` when there is nothing
/// there to stat, which is itself a change worth noticing.
fn file_identity(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some(format!(
        "dev {} inode {} size {} mtime {}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime()
    ))
}

/// Ask the binary at `path` which build it is. `None` when there is nothing
/// runnable there, or when it will not say.
///
/// Asking rather than hashing, and `--version` specifically, because that is
/// already how this crate establishes what another binary is: `require_forge`
/// resolves `--forge` by spawning `<forge> --version`, for the same reason —
/// a binary's own answer is the only authority on which build it is. The
/// cost is one subprocess, and only on a cycle where the file behind the
/// path has actually changed.
fn installed_build(path: &Path) -> Option<String> {
    let out = std::process::Command::new(path).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(strip_version_line(line))
}

/// `workctl 0.10.1 (abc1234) · by superfield.co` as `0.10.1 (abc1234)`, so
/// what a binary prints can be compared with [`running_build`]. Anything
/// that is not one of this project's banners is returned as it came: a file
/// that answers `--version` with something else is not this build, and
/// saying what it did answer is more use than saying "unknown".
fn strip_version_line(line: &str) -> String {
    let line = line.trim();
    let body = line.strip_prefix("workctl ").unwrap_or(line);
    body.strip_suffix("· by superfield.co")
        .unwrap_or(body)
        .trim()
        .to_string()
}
