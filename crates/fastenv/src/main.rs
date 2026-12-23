// fastenv — OCI-native copy-on-write workspace forking for AI agent orchestration.
//
// Canonical docs:
//   - docs/prd.md
//   - crates/fastenv/docs/architecture.md
//   - docs/implementation-plan.md

// parity_check references crate::Cli so it must be declared in main.rs. It is one of the
// command-line-only modules behind the `redesign-pending` feature (crates/fastenv/src/lib.rs).
#[cfg(feature = "redesign-pending")]
pub mod parity_check;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use fastenv::grant;
use std::path::PathBuf;

// The command-line verbs over the fork, exec, diff and du mechanisms, the deployment tier and the CI
// manifest executor are built only with the `redesign-pending` feature (crates/fastenv/docs/architecture.md,
// "The redesign-pending feature"). The default binary keeps serve, watchdog, issue-watcher-token, probe,
// record-profile and lint-manifest.
#[cfg(feature = "redesign-pending")]
use fastenv::telemetry::{self, JobTrace, Step, Telemetry};
#[cfg(feature = "redesign-pending")]
use fastenv::{bench, boundary, ci_import, deployment, doctor, exec, gc, quota};

#[cfg(feature = "redesign-pending")]
use boundary::{GuestRuntime, HostControlPlane, LocalHostControlPlane};
#[cfg(feature = "redesign-pending")]
use exec::GuestNetworkMode;

/// OCI-native copy-on-write workspace forking for AI agent orchestration.
#[derive(Parser)]
#[command(name = "fastenv", version, about, long_about = None)]
struct Cli {
    /// fastenv data root directory (default: /var/lib/fastenv).
    #[arg(long, global = true, default_value = "/var/lib/fastenv")]
    root: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Build and register a base snapshot from a local directory.
    #[cfg(feature = "redesign-pending")]
    BuildBase {
        /// Path to the source directory to package as a base.
        dir: PathBuf,
        /// Registry key for the new base (e.g. "ubuntu-22").
        #[arg(long)]
        name: String,
    },
    /// Fork a new writable workspace from the named base snapshot.
    #[cfg(feature = "redesign-pending")]
    Fork {
        /// Name of the base snapshot to fork from.
        #[arg(long)]
        base: String,
        /// Unique identifier for the new fork.
        #[arg(long)]
        name: String,
        /// Maximum writable disk quota for this fork's upper layer.
        /// Accepts human-readable sizes: 512B, 10KiB, 1MiB, 2GiB, etc.
        /// On prjquota filesystems, hard quota is enforced by the kernel.
        /// On other filesystems, quota is tracked in soft mode (warn-only via `du`).
        #[arg(long)]
        quota: Option<String>,
    },
    /// Discard a fork and release its snapshot resources.
    #[cfg(feature = "redesign-pending")]
    Discard {
        /// Fork identifier to discard
        fork_id: String,
    },
    /// Execute a command inside a fork, through fastenv-ns.
    ///
    /// Runs the probe first. Without the fastenv host grant it refuses by
    /// name and exits 3; it never runs the job in a weaker mode.
    #[cfg(feature = "redesign-pending")]
    Exec {
        /// Fork identifier to run inside
        fork_id: String,
        /// Command and arguments to execute
        #[arg(trailing_var_arg = true, num_args = 1..)]
        command: Vec<String>,
        /// The CI backend the job request selects. Anything but fastenv is refused.
        #[arg(long, default_value = "fastenv")]
        backend: String,
        /// CPU constraint: integer → cpu.weight from shares; a cpuset is refused
        #[arg(long)]
        cpu: Option<String>,
        /// cpu.max as a number of CPUs (e.g. 1.5)
        #[arg(long)]
        cpus: Option<f64>,
        /// Memory limit in bytes (memory.max, with memory.swap.max 0)
        #[arg(long)]
        memory: Option<u64>,
        /// Process limit (pids.max)
        #[arg(long)]
        pids: Option<u64>,
        /// Network mode. Only none (loopback only) is available.
        #[arg(long, value_enum, default_value_t = GuestNetworkMode::None)]
        network: GuestNetworkMode,
        /// Host directory bound read-write at /workspace, the job's cwd
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Declared mount SRC:DST[:ro|rw], repeatable (caches)
        #[arg(long = "bind")]
        binds: Vec<String>,
        /// Write the record of the files the job reads under --workspace to this file, as JSON
        /// (fastenv.exec-read-record.v1). Needs --workspace. The record names every gap it has.
        #[arg(long)]
        read_record: Option<PathBuf>,
        /// The named set of bounds the job runs under. Only ci-step is served: it needs --memory, --pids,
        /// --wall-clock-secs, --cpu-seconds and --disk-bytes, has loopback only and takes no secret. Its disk
        /// bound is observed, never hard. ci-isolated is refused: it needs a hard disk bound.
        #[arg(long)]
        profile: Option<String>,
        /// End the run when it has run this many seconds
        #[arg(long)]
        wall_clock_secs: Option<u64>,
        /// End the run when it has used this many seconds of CPU time
        #[arg(long)]
        cpu_seconds: Option<u64>,
        /// End the run when the fork's own layer, the workspace and, under a profile, the writable mounts hold
        /// more than this many bytes. An observed bound: a walk about ten times a second
        #[arg(long)]
        disk_bytes: Option<u64>,
        /// Write what the run used to this file, as JSON (fastenv.exec-usage.v1): CPU time, peak memory, bytes
        /// on disk before and after, wall time, and the limit that ended the run. A refused run writes none.
        #[arg(long)]
        usage_record: Option<PathBuf>,
    },
    /// Serve the version 1 lifecycle server on --wire-socket. With the redesign-pending feature, the
    /// version 0 seam (fork, exec, diff, and du) is served on --socket only when that flag is given.
    ///
    /// The wire protocol is crates/fastenv/docs/service-seam.md.
    Serve {
        /// Opt in to the version 0 seam on this socket path (mode 0600). It has no default and is not
        /// bound without this flag. It is ungated: no token, and no bound on a request line.
        #[cfg(feature = "redesign-pending")]
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Also open the version 1 lifecycle server on this socket (mode 0600). Needs --wire-config.
        #[arg(long, requires = "wire_config")]
        wire_socket: Option<PathBuf>,
        /// The operator's JSON file naming the state directory, the launcher and the image and
        /// volume integrations (crate::wire_serve::OperatorConfig). An integration absent from it
        /// is refused as unsupported, never defaulted on.
        #[arg(long, requires = "wire_socket")]
        wire_config: Option<PathBuf>,
    },
    /// Run the domain watchdog of the version 1 server `serve --wire-config FILE` opens.
    ///
    /// Its own process, as the same ordinary uid as `serve`, in the foreground until it is ended.
    /// A timed job (limits.wall_clock_secs) is admitted only while it runs, and it ends every timed
    /// job at its deadline whether or not `serve` is alive. A second watchdog on the same state
    /// directory is refused. See "Starting the domain watchdog" in
    /// crates/fastenv/docs/service-seam.md.
    Watchdog {
        /// The same operator JSON file `serve --wire-config` reads. Only its state directory is used.
        #[arg(long)]
        wire_config: PathBuf,
    },
    /// Issue CCSD's lifecycle watcher its token, from the running `serve --wire-config FILE`.
    ///
    /// Asks the operator socket that `serve` opens when FILE has a `ccsd` section. The token is bound
    /// to the one process PID (its uid, start time and cgroup, read by fastenv), granted only `attest`,
    /// `attest_snapshot` and `present_receipt`, and written to OUT with mode 0600. Any other operation
    /// is refused and nothing is written. Prints the token ID and expiry, never the token. See "The
    /// watcher token, as implemented" in crates/fastenv/docs/service-seam.md.
    IssueWatcherToken {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
        /// The watcher principal, one of the file's `ccsd.watchers`.
        #[arg(long)]
        principal: String,
        /// The CCSD daemon process the token is bound to.
        #[arg(long)]
        pid: u32,
        /// The file the token is written to (mode 0600). An earlier token file is replaced.
        #[arg(long)]
        out: PathBuf,
        /// An operation to grant, repeatable. Default: all three watcher operations.
        #[arg(long = "op")]
        ops: Vec<String>,
        /// The token lifetime in seconds (default 900, at most 3600).
        #[arg(long)]
        ttl_secs: Option<u64>,
    },
    /// Enroll a recorded controller principal as a running process, from `serve --wire-config FILE`.
    ///
    /// Asks the operator socket that `serve` opens when FILE has a `controllers` record. The principal
    /// must be one of the record's keys. fastenv reads the process PID's uid, start time and cgroup
    /// from /proc itself and enrolls it. The token, carrying the grant the record names, is written to
    /// OUT with mode 0600. The process may start before it is enrolled. Prints the token ID and expiry,
    /// never the token. See "The controller enrollment, as implemented" in
    /// crates/fastenv/docs/service-seam.md.
    EnrollController {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
        /// The controller principal, a key of the file's `controllers`.
        #[arg(long)]
        principal: String,
        /// The process the principal is enrolled as.
        #[arg(long)]
        pid: u32,
        /// The file the token is written to (mode 0600). An earlier token file is replaced.
        #[arg(long)]
        out: PathBuf,
        /// The token lifetime in seconds (default 900, at most 3600).
        #[arg(long)]
        ttl_secs: Option<u64>,
    },
    /// Run a command as a recorded controller principal, from `serve --wire-config FILE`.
    ///
    /// fastenv holds COMMAND before its first instruction, enrolls its pid as PRINCIPAL through the
    /// operator socket, writes the token to OUT with mode 0600 or stores it in CCSD at OUT_CCSD, prints
    /// the token ID and expiry, and only then lets COMMAND run. The token is never in COMMAND's
    /// arguments or environment. A refusal ends COMMAND before it runs and exits 1. Otherwise the exit code is COMMAND's. See "The native deploy
    /// token, as implemented" in crates/fastenv/docs/service-seam.md.
    #[command(group(clap::ArgGroup::new("destination").required(true).multiple(false).args(["out", "out_ccsd"])))]
    RunEnrolled {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
        /// The controller principal, a key of the file's `controllers`.
        #[arg(long)]
        principal: String,
        /// The file the token is written to (mode 0600). An earlier token file is replaced. Name
        /// exactly one of --out and --out-ccsd.
        #[arg(long)]
        out: Option<PathBuf>,
        /// The CCSD path the token is stored at, as a static secret for the uid that runs this command.
        /// No file is written. CCSD stores for a configured administrator only. Needs --ccsd-socket.
        #[arg(long, value_name = "PATH", requires = "ccsd_socket")]
        out_ccsd: Option<String>,
        /// The CCSD daemon's socket, for --out-ccsd.
        #[arg(
            long,
            value_name = "SOCKET",
            requires = "out_ccsd",
            conflicts_with = "out"
        )]
        ccsd_socket: Option<PathBuf>,
        /// The token lifetime in seconds (default 900, at most 3600).
        #[arg(long)]
        ttl_secs: Option<u64>,
        /// Keep the token fresh while COMMAND runs: at two thirds of its lifetime, write a new one
        /// to OUT in one rename, or store it as a new version at OUT_CCSD, and log its ID and expiry
        /// on stderr. A refused renewal is logged, and
        /// COMMAND keeps running.
        #[arg(long)]
        renew: bool,
        /// The command and its arguments, after `--`.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// End a recorded controller's enrollment, from `serve --wire-config FILE`.
    ///
    /// Every later call with the principal's tokens is refused `not-enrolled`. Another principal is
    /// untouched. Unenrolling a principal that is not enrolled is no error.
    UnenrollController {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
        /// The controller principal, a key of the file's `controllers`.
        #[arg(long)]
        principal: String,
    },
    /// Issue a token that names exactly one job to an enrolled controller, from `serve --wire-config FILE`.
    ///
    /// The principal must already be enrolled (`enroll-controller`) and have `job_prefix` and
    /// `job_max_ttl_secs` in the file's `controllers`. JOB must be that prefix and 36 characters of
    /// `[0-9a-f-]`, never a pattern, and not granted before. The token names only JOB and ends at TTL_SECS.
    /// It is written to OUT with mode 0600. Prints the token ID and expiry, never the token. See "The job
    /// grant, as implemented" in crates/fastenv/docs/service-seam.md.
    GrantJob {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
        /// The enrolled controller principal.
        #[arg(long)]
        principal: String,
        /// The one job name the token grants.
        #[arg(long)]
        job: String,
        /// The lifetime in seconds, which is the job deadline.
        #[arg(long)]
        ttl_secs: u64,
        /// The file the token is written to (mode 0600). An earlier token file is replaced.
        #[arg(long)]
        out: PathBuf,
        /// A registered volume of the principal the token may mount, by exact name. Repeatable.
        #[arg(long = "volume")]
        volumes: Vec<String>,
    },
    /// Register a volume on the live registry of `serve --wire-config FILE`, for an enrolled controller.
    ///
    /// The principal must be enrolled and have `volume_prefixes`, `volume_max_bytes` and
    /// `volume_max_inodes` in the file's `controllers`. ID must start with one of those prefixes. The
    /// server makes the record, the ledger reservation and the data directory, and prints the
    /// directory. See "The volume registration, as implemented" in crates/fastenv/docs/service-seam.md.
    RegisterVolume {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
        #[arg(long)]
        principal: String,
        #[arg(long)]
        id: String,
        /// The service scope that may write it, `<deployment>/<service>`.
        #[arg(long)]
        scope: String,
        /// Other scopes of the owner may attach it read-only.
        #[arg(long)]
        shared_readonly: bool,
        #[arg(long)]
        byte_budget: u64,
        #[arg(long)]
        inode_budget: u64,
    },
    /// Delete a registered volume, its data and its reservation, from `serve --wire-config FILE`.
    ///
    /// Refused by name when the volume is attached, owned by another principal or not delete-on-request.
    UnregisterVolume {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
        #[arg(long)]
        principal: String,
        #[arg(long)]
        id: String,
    },
    /// List every incarnation of the running `serve --wire-config FILE`, across principals.
    ///
    /// One line each: incarnation id, principal, scope (deployment/service), image, state, pid. Only the
    /// daemon's own uid, outside its job cgroup root, is answered. The operator file must serve the operator
    /// socket.
    ListIncarnations {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
    },
    /// Stop one incarnation by id on `serve --wire-config FILE`, whatever principal started it.
    ///
    /// The server's own stop runs: pidfd identity check, SIGTERM then SIGKILL after the grace, cgroup kill,
    /// release of the reservation. The journal's record of the end names the operator that asked.
    StopIncarnation {
        /// The same operator JSON file `serve --wire-config` reads.
        #[arg(long)]
        wire_config: PathBuf,
        /// The incarnation id, as `list-incarnations` prints it.
        #[arg(long)]
        id: String,
        /// Seconds between SIGTERM and SIGKILL (default 10, at most 600).
        #[arg(long)]
        grace_secs: Option<u64>,
    },
    /// Record the native-service profile run `fastenv serve` advertises the profile from.
    ///
    /// Starts a throwaway server as this user, runs every case the profile requires against it, once,
    /// and writes the run to `OUT/<provider>-native-service.native.json`: the file the operator file's
    /// `profile_evidence` names. It needs the installed fastenv-ns, a delegated cgroup v2 subtree and
    /// the host's /bin/sh and /usr/bin/python3. Record again after a reboot or a launcher reinstall.
    /// Exit 0 = the run proves the profile; 1 = it was refused, each cause named. Never host root.
    RecordProfile {
        /// The directory the run is written to.
        #[arg(long)]
        out: PathBuf,
        /// The fastenv-ns the server that names this run launches with (the operator file's
        /// `launcher`). Default: the installed grant path.
        #[arg(long)]
        launcher: Option<PathBuf>,
        /// A short directory for the throwaway server's sockets. Default: $HOME/tmp/ft.
        #[arg(long)]
        work: Option<PathBuf>,
    },
    /// Check the fastenv host grant and the layers a job gets.
    ///
    /// Installs the Landlock ruleset and the seccomp filter a job gets, then
    /// checks that fastenv-ns can write its uid_map and make a mount
    /// namespace. Exit 0 = a job can run; 3 = the grant is missing; 1 = any
    /// other refusal or error.
    Probe,
    /// Show a unified diff of changes made inside a fork.
    #[cfg(feature = "redesign-pending")]
    Diff {
        /// Fork identifier to diff
        fork_id: String,
    },
    /// Report disk usage of a fork's upper (writable) layer.
    #[cfg(feature = "redesign-pending")]
    Du {
        /// Fork identifier to inspect
        fork_id: String,
    },
    /// Export a fork's changes as a patch archive.
    #[cfg(feature = "redesign-pending")]
    ExportPatch {
        /// Fork identifier to export
        fork_id: String,
        /// Write tar to this file instead of stdout
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Garbage-collect stale or orphaned forks and snapshots.
    #[cfg(feature = "redesign-pending")]
    Gc {
        /// Maximum age of a fork before it is evicted (e.g. "24h", "30m", "0s").
        /// Forks older than this value are eviction candidates.
        /// Default: "24h".
        #[arg(long, default_value = "24h")]
        max_age: String,
        /// Maximum number of forks to retain.  When the live count exceeds this,
        /// the oldest forks are evicted first.
        #[arg(long)]
        max_forks: Option<usize>,
        /// Print eviction candidates without performing any removals.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Print the host mount path for an active fork's overlayfs.
    #[cfg(feature = "redesign-pending")]
    MountPath {
        /// Fork identifier
        fork_id: String,
    },
    /// Unmount the overlayfs for an active fork.
    #[cfg(feature = "redesign-pending")]
    Unmount {
        /// Fork identifier to unmount
        fork_id: String,
    },
    /// Run a performance benchmark against core fastenv operations.
    #[cfg(feature = "redesign-pending")]
    Bench {
        /// Base snapshot name to fork from (required).
        #[arg(long)]
        base: String,
        /// Number of fork+discard iterations to run.
        #[arg(long, default_value = "100")]
        iterations: u32,
        /// Also measure exec start latency (runs exec /bin/true for each iteration).
        #[arg(long)]
        exec: bool,
        /// Measure VM-tier latencies: Firecracker boot time, crun container
        /// startup inside the VM, and eBPF overhead per layer.
        /// Requires KVM access (/dev/kvm); VM tiers are skipped gracefully
        /// when KVM is unavailable.
        /// Also enabled by setting the environment variable FASTENV_BENCH_VM=1.
        #[arg(long)]
        vm: bool,
    },
    /// Check host prerequisites for the optional Firecracker tier (`fastenv-ext-vm`).
    ///
    /// Core fastenv never requires `/dev/kvm`, firecracker, or crun (prd.md N-2,
    /// section 0.2); a failed report here does not block `exec` or `serve`.
    ///
    /// Prints a pass/fail report for: /dev/kvm, CPU virtualisation flags,
    /// firecracker binary, crun binary, /dev/net/tun, overlayfs, kernel
    /// version, and free memory.  Exit code 0 = all required checks pass;
    /// exit code 1 = one or more required checks failed.
    #[cfg(feature = "redesign-pending")]
    Doctor {
        /// Emit machine-readable JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
        /// Path to the firecracker binary.
        #[arg(long, default_value = "/usr/local/bin/firecracker")]
        firecracker_path: std::path::PathBuf,
        /// Path to the crun binary.
        #[arg(long, default_value = "/usr/bin/crun")]
        crun_path: std::path::PathBuf,
        /// Minimum free memory in MiB (advisory warning only).
        #[arg(long, default_value = "512")]
        min_free_mib: u64,
    },
    /// Deployment-tier entrypoint: bring up long-lived workloads from a manifest.
    ///
    /// Consumes a `FastenvManifest` (the engine-agnostic spec; its TypeScript
    /// emitter in `packages/control-core/` is retired) and supervises the described
    /// workloads as long-lived host processes via the deployment-tier
    /// `FastenvSupervisor` — no kubectl, Docker daemon, kube-proxy, or CoreDNS.
    /// Stateful workloads (Postgres) start before, and stop after, the app.
    ///
    /// With `--health-gate`, the command starts the workloads, waits until every
    /// workload reports `Healthy` (or times out), then leaves them supervised —
    /// this is the path the `init -> deploy-env -> health gate` flow drives on
    /// the fastenv backend (issue #660 criterion 4). Without it, the command
    /// applies the manifest and returns.
    ///
    /// Canonical docs: crates/fastenv/docs/architecture.md §11,
    /// docs/technical-requirements.md.
    #[cfg(feature = "redesign-pending")]
    Up {
        /// Path to the FastenvManifest JSON file describing the workloads.
        #[arg(long)]
        manifest: PathBuf,
        /// After starting workloads, block until each one reports Healthy.
        #[arg(long, default_value_t = false)]
        health_gate: bool,
        /// Maximum seconds to wait for the health gate before failing.
        #[arg(long, default_value_t = 120)]
        health_timeout_secs: u64,
    },
    /// Execute a CI job-manifest natively on the FastENV substrate (issue #822).
    ///
    /// Runs the manifest's jobs in dependency order, each inside its own fork
    /// workspace that is discarded after the job (no host-disk accumulation),
    /// enforcing the per-job `TestContract` loudly. This is FastENV running the
    /// manifest itself — NOT an ACT-style GitHub-runner emulator.
    #[cfg(feature = "redesign-pending")]
    RunManifest {
        /// Path to the CiManifest JSON file describing the job graph.
        #[arg(long)]
        manifest: PathBuf,
        /// Base snapshot key every job forks its workspace from.
        #[arg(long)]
        base: String,
    },
    /// Import a GitHub Actions workflow YAML into a CiManifest (issue #823).
    ///
    /// Unsupported GHA constructs (marketplace `uses:`, `strategy.matrix`,
    /// reusable workflows, `${{ }}` contexts, scripted `run:`) fail loudly,
    /// naming the construct — they are never silently dropped.
    #[cfg(feature = "redesign-pending")]
    ImportWorkflow {
        /// Path to the `.github/workflows/*.yml` file to import.
        workflow: PathBuf,
        /// Write the manifest JSON here instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Emit a GitHub Actions workflow YAML from a CiManifest (issue #823).
    ///
    /// A downstream adapter at the GitHub boundary: an OUTPUT, not the source
    /// of truth. Re-attaches a fixed substrate (`runs-on`, `on:`).
    #[cfg(feature = "redesign-pending")]
    EmitGha {
        /// Path to the CiManifest JSON file.
        manifest: PathBuf,
        /// Write the workflow YAML here instead of stdout.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Statically validate a CI manifest against the four executed-coverage
    /// invariants (docs/testing-invariants.md) and the ci-taxonomy job-class
    /// rules, rejecting any manifest that would produce a false green BEFORE it
    /// runs. Does NOT execute the manifest — it inspects the typed TestContract
    /// / gate fields. Exits non-zero (loud red) if any violation is found.
    ///
    /// Canonical docs: docs/adr-ci-execution-manifest.md (the gate is the
    /// enforcement boundary), crate::manifest_lint (the gate itself).
    LintManifest {
        /// Path to the CiManifest JSON file to validate.
        manifest: PathBuf,
    },
}

/// JSON log lines, on stdout. `to_stderr` keeps stdout for a command whose output a caller reads.
fn init_tracing(to_stderr: bool) {
    let log = tracing_subscriber::fmt()
        .json()
        .with_current_span(false)
        .with_span_list(false);
    if to_stderr {
        log.with_writer(std::io::stderr).init();
    } else {
        log.init();
    }
}

/// `record-profile`: the run is written whatever its verdict, and its path is printed only when it
/// passes the same gate `serve` applies.
fn record_profile(out: PathBuf, launcher: Option<PathBuf>, work: Option<PathBuf>) -> Result<()> {
    use fastenv::conformance::native;
    let launcher = launcher.unwrap_or_else(|| PathBuf::from(grant::GRANT_PATH));
    let work = match work {
        Some(w) => w,
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set; pass --work")?)
            .join("tmp/ft"),
    };
    let out = std::path::absolute(out).context("--out")?;
    let path = native::record_with_launcher(&launcher, &out, &work, |s| eprintln!("{s}"))
        .map_err(anyhow::Error::msg)?;
    println!("{}", path.display());
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let called_as = args
        .first()
        .and_then(|a| std::path::Path::new(a).file_name());
    if called_as
        == Some(std::ffi::OsStr::new(
            fastenv::conformance::native::LINE_CLIENT,
        ))
    {
        let [_, socket, requests] = args.as_slice() else {
            anyhow::bail!("usage: fastenv-line-client SOCKET REQUESTS");
        };
        return Ok(fastenv::conformance::native::line_client(socket, requests)?);
    }
    let cli = Cli::parse();
    // `record-profile` prints the run's path, and nothing else, on stdout.
    init_tracing(matches!(cli.command, Commands::RecordProfile { .. }));
    #[cfg(feature = "redesign-pending")]
    let host = LocalHostControlPlane::new();
    #[cfg(feature = "redesign-pending")]
    let guest = host.guest();

    match cli.command {
        #[cfg(feature = "redesign-pending")]
        Commands::BuildBase { dir, name } => {
            guest.build_base(&dir, &name, &cli.root)?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Fork { base, name, quota } => {
            let quota_bytes = quota.as_deref().map(quota::parse_quota_size).transpose()?;
            let (tel, job) = (Telemetry::from_env(), JobTrace::from_env());
            let r = telemetry::traced(&tel, job.as_ref(), Step::Fork, || {
                guest.fork_base(&base, &name, &cli.root, quota_bytes)
            });
            tel.flush(std::time::Duration::from_secs(2));
            r?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Discard { fork_id } => {
            let (tel, job) = (Telemetry::from_env(), JobTrace::from_env());
            let r = telemetry::traced(&tel, job.as_ref(), Step::Discard, || {
                guest.discard_fork(&fork_id, &cli.root)
            });
            tel.flush(std::time::Duration::from_secs(2));
            r?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Exec {
            fork_id,
            command,
            backend,
            cpu,
            cpus,
            memory,
            pids,
            network,
            workspace,
            binds,
            read_record,
            profile,
            wall_clock_secs,
            cpu_seconds,
            disk_bytes,
            usage_record,
        } => {
            let cpu_spec = cpu.as_deref().map(exec::parse_cpu_spec).transpose()?;
            let binds = binds
                .iter()
                .map(|b| exec::parse_bind(b))
                .collect::<Result<Vec<_>>>()?;
            let opts = exec::ExecOptions {
                backend,
                cpu: cpu_spec,
                cpus,
                memory,
                pids,
                network,
                workspace,
                binds,
                secret_leases: Vec::new(),
                wall_clock: wall_clock_secs.map(std::time::Duration::from_secs),
                cpu_seconds,
                disk_bytes,
                trace: JobTrace::from_env(),
            };
            // A profile is checked before the read record starts, so a refused request leaves nothing behind.
            if let Some(name) = &profile {
                if let Err(r) = exec::check_profile(name, &opts) {
                    eprintln!("{r}");
                    std::process::exit(r.exit_code());
                }
            }
            let tel = Telemetry::from_env();
            // The record starts before the job and ends after its exit was observed (exec.rs, "The step read
            // record of one `exec`"). A record that cannot start refuses the run.
            let recording = read_record
                .as_deref()
                .map(|file| exec::begin_read_record(file, &fork_id, &command, &cli.root, &opts))
                .transpose()?;
            // A profile, a usage record or a stop limit takes the path that reports them. It writes no span.
            let reported = profile.is_some()
                || usage_record.is_some()
                || opts.wall_clock.is_some()
                || opts.cpu_seconds.is_some()
                || opts.disk_bytes.is_some();
            let result = match opts.trace {
                _ if reported => exec::exec_profiled(
                    &fork_id,
                    &command,
                    &cli.root,
                    &opts,
                    profile.as_deref(),
                    usage_record.as_deref(),
                ),
                // The traced path reports why fastenv stopped a run as well.
                Some(_) => {
                    telemetry::exec_traced(&tel, &fork_id, &command, &cli.root, &opts).map(|o| {
                        if let Some(reason) = &o.stopped {
                            eprintln!("fastenv: {reason}");
                        }
                        o.exit_code
                    })
                }
                None => guest.run_exec(&fork_id, &command, &cli.root, &opts),
            };
            tel.flush(std::time::Duration::from_secs(2));
            if let Some(recording) = recording {
                recording.finish(result.is_ok())?;
            }
            match result {
                Ok(exit_code) => std::process::exit(exit_code),
                Err(e) => match e.downcast_ref::<grant::Refusal>() {
                    Some(r) => {
                        eprintln!("{r}");
                        std::process::exit(r.exit_code());
                    }
                    None => return Err(e),
                },
            }
        }
        Commands::Serve {
            #[cfg(feature = "redesign-pending")]
            socket,
            wire_socket,
            wire_config,
        } => {
            // The soft open-file limit goes up to the hard limit before anything is opened, and
            // both values are logged once (redesign-architecture.md, "The open-file limit of
            // fastenv serve"). A failed raise is logged: the headroom check at prepare still
            // refuses a job by name before the limit is hit.
            match fastenv::fd_headroom::raise_open_file_limit() {
                Ok(raised) => eprintln!("{}", raised.log_line()),
                Err(e) => eprintln!("fastenv serve: open-file limit: the raise failed: {e}"),
            }
            // The default build has no version 0 seam (service::v0 is behind `redesign-pending`), so
            // it serves only version 1 and needs both of its flags.
            #[cfg(not(feature = "redesign-pending"))]
            if wire_socket.is_none() || wire_config.is_none() {
                anyhow::bail!(
                    "serve needs --wire-socket and --wire-config: this build has no version 0 \
                     socket (it needs the redesign-pending feature)"
                );
            }
            #[cfg(feature = "redesign-pending")]
            if socket.is_none() && wire_socket.is_none() {
                anyhow::bail!(
                    "serve needs --wire-socket and --wire-config, or --socket for the ungated \
                     version 0 seam: nothing is bound by default"
                );
            }
            // The ungated version 0 socket is bound only when `--socket` names it. There is no
            // default path.
            #[cfg(feature = "redesign-pending")]
            let v0_listener = match socket {
                Some(socket) => {
                    if let Some(dir) = socket.parent() {
                        std::fs::create_dir_all(dir)
                            .with_context(|| format!("cannot create {}", dir.display()))?;
                    }
                    let listener = fastenv::service::bind(&socket)?;
                    eprintln!(
                        "fastenv: serving version 0 (ungated) on {}",
                        socket.display()
                    );
                    Some(listener)
                }
                None => None,
            };
            let mut v1 = None;
            if let (Some(wire_socket), Some(wire_config)) = (wire_socket, wire_config) {
                let text = std::fs::read_to_string(&wire_config)
                    .with_context(|| format!("cannot read {}", wire_config.display()))?;
                let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
                let (server, notes) = fastenv::wire_serve::open_on_host(&operator)?;
                for n in &notes {
                    eprintln!("fastenv: {n}");
                }
                if let Some(dir) = wire_socket.parent() {
                    std::fs::create_dir_all(dir)
                        .with_context(|| format!("cannot create {}", dir.display()))?;
                }
                let wire_listener = fastenv::service::bind(&wire_socket)?;
                eprintln!("fastenv: version 1 server on {}", wire_socket.display());
                if operator.serves_operator_socket() {
                    let path = fastenv::wire_serve::operator_socket(&operator);
                    let op_listener = fastenv::watcher_token::bind(&path)
                        .with_context(|| format!("cannot bind {}", path.display()))?;
                    eprintln!("fastenv: operator socket on {}", path.display());
                    let server = std::sync::Arc::clone(&server);
                    let record = fastenv::watcher_token::Record {
                        watchers: operator
                            .ccsd
                            .as_ref()
                            .map(|c| c.watchers())
                            .unwrap_or_default(),
                        controllers: operator.controller_grants(),
                        jobs: operator.job_policies(),
                        volumes: operator.volume_policies(),
                    };
                    std::thread::spawn(move || {
                        if let Err(e) =
                            fastenv::watcher_token::serve_record(op_listener, server, record)
                        {
                            eprintln!("fastenv: operator socket stopped: {e}");
                            std::process::exit(1);
                        }
                    });
                }
                v1 = Some(std::thread::spawn(move || {
                    if let Err(e) = server.serve(wire_listener) {
                        eprintln!("fastenv: version 1 server stopped: {e}");
                        std::process::exit(1);
                    }
                }));
            }
            // Serve version 0 here only when it was asked for. Otherwise join the version 1 server.
            #[cfg(feature = "redesign-pending")]
            if let Some(listener) = v0_listener {
                let _ = &v1;
                fastenv::service::serve(listener, cli.root.clone())?;
                return Ok(());
            }
            if let Some(v1) = v1 {
                v1.join()
                    .map_err(|_| anyhow::anyhow!("the version 1 server thread panicked"))?;
            }
        }
        Commands::RecordProfile {
            out,
            launcher,
            work,
        } => record_profile(out, launcher, work)?,
        Commands::Watchdog { wire_config } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let dog = fastenv::wire_serve::open_watchdog_on_host(&operator)?;
            eprintln!(
                "fastenv: domain watchdog holds {} at epoch {}",
                dog.dir().display(),
                dog.epoch()
            );
            dog.run();
        }
        Commands::IssueWatcherToken {
            wire_config,
            principal,
            pid,
            out,
            ops,
            ttl_secs,
        } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let ops = if ops.is_empty() {
                fastenv::socket_grant::WATCHER_OPS
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            } else {
                ops
            };
            let req = fastenv::watcher_token::IssueRequest {
                principal,
                pid,
                ops,
                ttl_secs,
            };
            let socket = fastenv::wire_serve::operator_socket(&operator);
            match fastenv::watcher_token::request(&socket, &req) {
                Err(why) => {
                    eprintln!("fastenv: issue-watcher-token: {why}");
                    std::process::exit(1);
                }
                Ok(t) => {
                    fastenv::watcher_token::write_token_file(&out, &t.token)
                        .with_context(|| format!("cannot write {}", out.display()))?;
                    println!("token_id {} expires_ms {}", t.token_id, t.expires_ms);
                }
            }
        }
        Commands::EnrollController {
            wire_config,
            principal,
            pid,
            out,
            ttl_secs,
        } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let socket = fastenv::wire_serve::operator_socket(&operator);
            match fastenv::watcher_token::request_enroll(&socket, &principal, pid, ttl_secs) {
                Err(why) => {
                    eprintln!("fastenv: enroll-controller: {why}");
                    std::process::exit(1);
                }
                Ok(t) => {
                    fastenv::watcher_token::write_token_file(&out, &t.token)
                        .with_context(|| format!("cannot write {}", out.display()))?;
                    println!("token_id {} expires_ms {}", t.token_id, t.expires_ms);
                }
            }
        }
        Commands::RunEnrolled {
            wire_config,
            principal,
            out,
            out_ccsd,
            ccsd_socket,
            ttl_secs,
            renew,
            command,
        } => {
            use fastenv::watcher_token::TokenDestination;
            let to = match (&out, &out_ccsd, &ccsd_socket) {
                (Some(file), None, None) => TokenDestination::File(file),
                (None, Some(path), Some(socket)) => TokenDestination::Ccsd { socket, path },
                _ => anyhow::bail!(
                    "name exactly one of --out FILE and --out-ccsd PATH with --ccsd-socket SOCKET"
                ),
            };
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let socket = fastenv::wire_serve::operator_socket(&operator);
            let announce = |t: &fastenv::watcher_token::IssuedToken| {
                println!("token_id {} expires_ms {}", t.token_id, t.expires_ms);
            };
            // A closed stderr must not end the supervisor, so a failed write is dropped.
            let mut renewed = |r: Result<&fastenv::watcher_token::IssuedToken, &str>| {
                use std::io::Write as _;
                let line = match r {
                    Ok(t) => format!(
                        "renewed token_id {} expires_ms {}",
                        t.token_id, t.expires_ms
                    ),
                    Err(why) => format!("renewal failed, the command keeps running: {why}"),
                };
                let _ = writeln!(std::io::stderr(), "fastenv: run-enrolled: {line}");
            };
            let ran = if renew {
                fastenv::watcher_token::run_enrolled_renewing(
                    &socket,
                    &principal,
                    ttl_secs,
                    &to,
                    &command,
                    announce,
                    &mut renewed,
                )
            } else {
                fastenv::watcher_token::run_enrolled(
                    &socket, &principal, ttl_secs, &to, &command, announce,
                )
            };
            match ran {
                Err(why) => {
                    eprintln!("fastenv: run-enrolled: {why}");
                    std::process::exit(1);
                }
                Ok(code) => std::process::exit(code),
            }
        }
        Commands::UnenrollController {
            wire_config,
            principal,
        } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let socket = fastenv::wire_serve::operator_socket(&operator);
            match fastenv::watcher_token::request_unenroll(&socket, &principal) {
                Err(why) => {
                    eprintln!("fastenv: unenroll-controller: {why}");
                    std::process::exit(1);
                }
                Ok(was) => println!("unenrolled {principal} was_enrolled {was}"),
            }
        }
        Commands::GrantJob {
            wire_config,
            principal,
            job,
            ttl_secs,
            out,
            volumes,
        } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let socket = fastenv::wire_serve::operator_socket(&operator);
            match fastenv::watcher_token::request_grant_job_with_volumes(
                &socket, &principal, &job, ttl_secs, &volumes,
            ) {
                Err(why) => {
                    eprintln!("fastenv: grant-job: {why}");
                    std::process::exit(1);
                }
                Ok(t) => {
                    fastenv::watcher_token::write_token_file(&out, &t.token)
                        .with_context(|| format!("cannot write {}", out.display()))?;
                    println!("token_id {} expires_ms {}", t.token_id, t.expires_ms);
                }
            }
        }
        Commands::RegisterVolume {
            wire_config,
            principal,
            id,
            scope,
            shared_readonly,
            byte_budget,
            inode_budget,
        } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let socket = fastenv::wire_serve::operator_socket(&operator);
            match fastenv::watcher_token::request_register_volume(
                &socket,
                &principal,
                &id,
                &scope,
                shared_readonly,
                byte_budget,
                inode_budget,
            ) {
                Err(why) => {
                    eprintln!("fastenv: register-volume: {why}");
                    std::process::exit(1);
                }
                Ok(v) => println!(
                    "volume {} data_dir {} created {}",
                    v.id,
                    v.data_dir.display(),
                    v.created
                ),
            }
        }
        Commands::UnregisterVolume {
            wire_config,
            principal,
            id,
        } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let socket = fastenv::wire_serve::operator_socket(&operator);
            match fastenv::watcher_token::request_unregister_volume(&socket, &principal, &id) {
                Err(why) => {
                    eprintln!("fastenv: unregister-volume: {why}");
                    std::process::exit(1);
                }
                Ok(()) => println!("unregistered {id}"),
            }
        }
        Commands::ListIncarnations { wire_config } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let socket = fastenv::wire_serve::operator_socket(&operator);
            match fastenv::watcher_token::request_list_incarnations(&socket) {
                Err(why) => {
                    eprintln!("fastenv: list-incarnations: {why}");
                    std::process::exit(1);
                }
                Ok(rows) => {
                    for r in rows {
                        println!(
                            "{} principal {} scope {}/{} image {} state {} pid {}",
                            r.id,
                            r.principal,
                            r.deployment,
                            r.service,
                            r.image.as_deref().unwrap_or("unknown"),
                            serde_json::to_string(&r.state)
                                .unwrap_or_default()
                                .trim_matches('"'),
                            r.pid.map_or_else(|| "none".to_owned(), |p| p.to_string()),
                        );
                    }
                }
            }
        }
        Commands::StopIncarnation {
            wire_config,
            id,
            grace_secs,
        } => {
            let text = std::fs::read_to_string(&wire_config)
                .with_context(|| format!("cannot read {}", wire_config.display()))?;
            let operator = fastenv::wire_serve::OperatorConfig::parse(&text)?;
            let socket = fastenv::wire_serve::operator_socket(&operator);
            match fastenv::watcher_token::request_stop_incarnation(&socket, &id, grace_secs) {
                Err(why) => {
                    eprintln!("fastenv: stop-incarnation: {why}");
                    std::process::exit(1);
                }
                Ok(done) => println!("stopped {} exit {}", done.incarnation, done.exit),
            }
        }
        Commands::Probe => {
            std::process::exit(grant::run_probe_command());
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Diff { fork_id } => {
            let (tel, job) = (Telemetry::from_env(), JobTrace::from_env());
            let r = telemetry::traced(&tel, job.as_ref(), Step::Diff, || {
                guest.diff_fork(&fork_id, &cli.root)
            });
            tel.flush(std::time::Duration::from_secs(2));
            r?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Du { fork_id } => {
            guest.du_fork(&fork_id, &cli.root)?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::ExportPatch { fork_id, output } => {
            guest.export_patch(&fork_id, &cli.root, output.as_deref())?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Gc {
            max_age,
            max_forks,
            dry_run,
        } => {
            let max_age_duration = gc::parse_duration(&max_age)
                .with_context(|| format!("invalid --max-age value: '{}'", max_age))?;
            let opts = gc::GcOptions {
                max_age: Some(max_age_duration),
                max_forks,
                dry_run,
            };
            guest.run_gc(&cli.root, &opts)?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::MountPath { fork_id } => {
            tracing::warn!(
                command = "mount-path",
                fork_id = %fork_id,
                boundary = "boundary::GuestRuntime",
                "deprecated CLI entrypoint; use the explicit host/guest boundary"
            );
            guest.mount_path(&fork_id, &cli.root)?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Unmount { fork_id } => {
            tracing::warn!(
                command = "unmount",
                fork_id = %fork_id,
                boundary = "boundary::GuestRuntime",
                "deprecated CLI entrypoint; use the explicit host/guest boundary"
            );
            guest.unmount_fork(&fork_id, &cli.root)?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Bench {
            base,
            iterations,
            exec,
            vm,
        } => {
            let result = guest.run_bench(
                &base,
                &cli.root,
                &bench::BenchOptions {
                    iterations,
                    measure_exec: exec,
                    measure_vm: vm,
                },
            )?;
            let json = serde_json::to_string_pretty(&result).context("serialize bench result")?;
            println!("{json}");
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Doctor {
            json,
            firecracker_path,
            crun_path,
            min_free_mib,
        } => {
            let env = doctor::DoctorEnv {
                firecracker_path,
                crun_path,
                min_free_memory_bytes: min_free_mib * 1024 * 1024,
                ..Default::default()
            };
            let exit_code = if json {
                doctor::run_json(&env)?
            } else {
                doctor::run(&env)?
            };
            std::process::exit(exit_code);
        }
        #[cfg(feature = "redesign-pending")]
        Commands::Up {
            manifest,
            health_gate,
            health_timeout_secs,
        } => {
            // Deployment-tier 'up' (issue #662): parse the FastenvManifest and
            // drive the REAL supervisor, which starts/health-checks/stops
            // long-lived workloads on the fastenv backend — no kubectl/docker.
            use deployment::ManifestSupervisor;

            let raw = std::fs::read_to_string(&manifest)
                .with_context(|| format!("read manifest: {}", manifest.display()))?;
            let parsed: deployment::FastenvManifest = serde_json::from_str(&raw)
                .with_context(|| format!("parse FastenvManifest: {}", manifest.display()))?;

            let supervisor =
                deployment::FastenvSupervisor::new(deployment::HostProcessLauncher::new());
            supervisor.apply(&parsed)?;
            tracing::info!(
                command = "up",
                manifest = %manifest.display(),
                workloads = parsed.workloads.len(),
                "deployment-tier 'up' started workloads"
            );

            if health_gate {
                deployment::wait_until_healthy(
                    &supervisor,
                    &parsed,
                    std::time::Duration::from_secs(health_timeout_secs),
                )
                .context("health gate")?;
                tracing::info!(
                    command = "up",
                    manifest = %manifest.display(),
                    "deployment-tier health gate passed; all workloads Healthy"
                );
            }
        }
        #[cfg(feature = "redesign-pending")]
        Commands::RunManifest { manifest, base } => {
            // CI-tier 'run-manifest' (issue #822): FastENV executes the manifest
            // job graph natively — no hosted-runner emulation. Delegates directly
            // to the executor (mirrors how `Up` calls `deployment::` directly).
            let report = fastenv::ci_executor::run_manifest(&manifest, &cli.root, &base)?;
            tracing::info!(
                command = "run-manifest",
                manifest = %manifest.display(),
                executed_jobs = report.executed_jobs.len(),
                bytes_reclaimed = report.bytes_reclaimed,
                "ci-tier 'run-manifest' executed the job graph"
            );
        }
        #[cfg(feature = "redesign-pending")]
        Commands::ImportWorkflow { workflow, output } => {
            ci_import::run_import_workflow(&workflow, output.as_deref())?;
        }
        #[cfg(feature = "redesign-pending")]
        Commands::EmitGha { manifest, output } => {
            ci_import::run_emit_gha(&manifest, output.as_deref())?;
        }
        Commands::LintManifest { manifest } => {
            // Static manifest gate (issue #824): parse the CiManifest and run
            // the real validator in crate::manifest_lint. Violations print to stderr
            // and exit non-zero (loud red) so a false-green manifest is rejected
            // BEFORE it runs; a clean manifest prints OK and exits 0.
            let raw = std::fs::read_to_string(&manifest)
                .with_context(|| format!("read manifest: {}", manifest.display()))?;
            let parsed: fastenv::manifest::CiManifest = serde_json::from_str(&raw)
                .with_context(|| format!("parse CiManifest: {}", manifest.display()))?;

            match fastenv::manifest_lint::run_lint(&parsed) {
                Ok(()) => {
                    println!(
                        "OK: manifest '{}' ({}) passes the ci-taxonomy + test-coverage gate",
                        manifest.display(),
                        parsed.name
                    );
                }
                Err(violations) => {
                    eprintln!(
                        "REJECTED: manifest '{}' has {} gate violation(s):",
                        manifest.display(),
                        violations.len()
                    );
                    for v in &violations {
                        let scope = if v.job_id.is_empty() {
                            "<manifest>".to_string()
                        } else {
                            v.job_id.clone()
                        };
                        eprintln!("  [{:?}] {}: {}", v.rule, scope, v.message);
                    }
                    std::process::exit(1);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_cli_build_base() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn all_subcommands_present() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let subcommands: Vec<&str> = cmd.get_subcommands().map(|c| c.get_name()).collect();
        #[cfg(feature = "redesign-pending")]
        let gated = [
            "build-base",
            "fork",
            "discard",
            "exec",
            "diff",
            "du",
            "export-patch",
            "gc",
            "mount-path",
            "unmount",
            "bench",
            "doctor",
            // Deployment-tier entrypoint (scout stub, issue #663). The seam is
            // present and parses args, but supervision is a no-op until #662.
            "up",
            // CI-tier manifest executor (issue #822).
            "run-manifest",
            // GHA backward-compat adapter subcommands (issue #823).
            "import-workflow",
            "emit-gha",
        ];
        #[cfg(not(feature = "redesign-pending"))]
        let gated: [&str; 0] = [];
        let always = [
            // Static manifest gate (issue #824): validates a CiManifest against
            // the four executed-coverage invariants + ci-taxonomy class rules.
            "lint-manifest",
            // The fastenv host grant probe (redesign-architecture.md section 3).
            "probe",
            // The native-service profile run `serve` advertises from (docs/service-seam.md).
            "record-profile",
            // The service seam Platform calls (docs/service-seam.md).
            "serve",
            // The domain watchdog of the version 1 server (docs/service-seam.md).
            "watchdog",
            // CCSD watcher token from the operator socket (docs/service-seam.md).
            "issue-watcher-token",
            // The operator verbs of the same socket (docs/service-seam.md).
            "enroll-controller",
            "run-enrolled",
            "unenroll-controller",
            "grant-job",
            "register-volume",
            "unregister-volume",
            "list-incarnations",
            "stop-incarnation",
        ];
        let expected: Vec<&str> = gated.iter().chain(always.iter()).copied().collect();
        for name in &expected {
            assert!(
                subcommands.contains(name),
                "subcommand '{}' is missing from CLI",
                name
            );
        }
        assert_eq!(
            subcommands.len(),
            expected.len(),
            "unexpected number of subcommands: {:?}",
            subcommands
        );
    }

    #[cfg(feature = "redesign-pending")]
    #[test]
    fn up_subcommand_parses_manifest_arg() {
        // The deployment-tier entrypoint must parse its --manifest argument
        // into the Up variant, with the health-gate flags defaulting off.
        let cli = Cli::try_parse_from(["fastenv", "up", "--manifest", "/tmp/m.json"])
            .expect("up should parse with --manifest");
        match cli.command {
            Commands::Up {
                manifest,
                health_gate,
                health_timeout_secs,
            } => {
                assert_eq!(manifest, PathBuf::from("/tmp/m.json"));
                assert!(!health_gate);
                assert_eq!(health_timeout_secs, 120);
            }
            _ => panic!("expected Commands::Up variant"),
        }
    }

    #[cfg(feature = "redesign-pending")]
    #[test]
    fn up_subcommand_parses_health_gate_flags() {
        let cli = Cli::try_parse_from([
            "fastenv",
            "up",
            "--manifest",
            "/tmp/m.json",
            "--health-gate",
            "--health-timeout-secs",
            "30",
        ])
        .expect("up should parse with health-gate flags");
        match cli.command {
            Commands::Up {
                health_gate,
                health_timeout_secs,
                ..
            } => {
                assert!(health_gate);
                assert_eq!(health_timeout_secs, 30);
            }
            _ => panic!("expected Commands::Up variant"),
        }
    }

    #[cfg(feature = "redesign-pending")]
    #[test]
    fn run_manifest_subcommand_parses_args() {
        // The CI-tier executor entrypoint must parse --manifest/--base into the
        // RunManifest variant.
        let cli = Cli::try_parse_from([
            "fastenv",
            "run-manifest",
            "--manifest",
            "/tmp/ci.json",
            "--base",
            "ubuntu-22",
        ])
        .expect("run-manifest should parse with --manifest and --base");
        match cli.command {
            Commands::RunManifest { manifest, base } => {
                assert_eq!(manifest, PathBuf::from("/tmp/ci.json"));
                assert_eq!(base, "ubuntu-22");
            }
            _ => panic!("expected Commands::RunManifest variant"),
        }
    }
}
