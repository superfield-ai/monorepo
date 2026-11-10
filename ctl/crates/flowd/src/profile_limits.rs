//! Named execution profiles with enforced resource limits
//! (`execution-profiles-limits`; spec:
//! `docs/code-reivew/20260917-134455-astra/01-authority-and-production-contract.md`,
//! "Proposed budgets, subject to measurement").
//!
//! An [`ExecutionProfile`] is the complete budget one attempt runs under:
//! CPU, memory, process count, writable workspace/build storage, a
//! whole-attempt deadline (preparation through cleanup) and the retained
//! output budget. Profiles are configured under `execution_profiles:` in
//! `config.yaml`; the built-in [`ci_small`] is the default. There is no
//! implicit unbounded profile: a project naming a profile that is not
//! configured is refused at admission, and a profile with any zero
//! (unbounded) limit is admitted only as an explicitly named developer
//! profile — a protected gate refuses its evidence ([`gate_evidence_check`]).
//!
//! The runtime must actually enforce the hard limits. [`RuntimeCapabilities`]
//! is what the step runtime can enforce (Docker's pids controller and
//! writable-layer quota); [`admit`] refuses, by name, a profile whose hard
//! storage or pids limit the runtime cannot enforce. Nothing ever runs under
//! a silently weaker limit.

use std::path::Path;

use forge_core::SandboxConfig;
use serde::{Deserialize, Serialize};

/// The built-in default profile's name.
pub const DEFAULT_PROFILE_NAME: &str = "ci-small";
/// The name registrations written before this feature used; carries the
/// same limits as [`DEFAULT_PROFILE_NAME`] so an existing `policy.yaml`
/// keeps a bounded profile instead of an unknown one.
pub const LEGACY_PROFILE_NAME: &str = "ci-unprivileged";
/// The profile name the v1 `run_step` path stamps on its ledger lines: that
/// path confines with the caller's sandbox, not a named profile, and says so.
pub const UNPROFILED: &str = "unprofiled";
/// Terminal-state capacity, separate from output capacity: a failure reason
/// is cut to this many bytes so the terminal record always fits, however
/// much output the step produced.
pub const TERMINAL_REASON_MAX_BYTES: usize = 4096;

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

/// One named execution profile. Every field is a hard limit; `0` means
/// unbounded for that dimension, which makes the profile ineligible for a
/// protected gate ([`ExecutionProfile::is_bounded`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawExecutionProfile")]
pub struct ExecutionProfile {
    pub name: String,
    /// `docker run --cpus`.
    pub cpu_cores: f64,
    /// `docker run --memory` (and `--memory-swap`, so it cannot be swapped past).
    pub memory_bytes: u64,
    /// `docker run --pids-limit`.
    pub pids_max: u64,
    /// Writable workspace/build storage: `--storage-opt size=` on the
    /// container's writable layer.
    pub workspace_bytes: u64,
    /// Whole-attempt deadline in seconds, preparation through cleanup.
    pub attempt_deadline: u64,
    /// Cumulative stdout+stderr retained per attempt; exceeding it stops
    /// execution ([`forge_flowd_protocol::StopCause::OutputLimitExceeded`]).
    pub output_retained_bytes: u64,
    /// `secret-identity-delivery`: the uid the step container runs as. The
    /// authority picks it here; it is never read from worktree ownership.
    /// `None` means the authority's own effective uid.
    #[serde(default)]
    pub uid: Option<u32>,
    /// The gid counterpart of [`ExecutionProfile::uid`].
    #[serde(default)]
    pub gid: Option<u32>,
    /// The one explicit permission that lets a step hold a secret and a
    /// network at the same time. Off unless the operator writes it.
    #[serde(default)]
    pub allow_network_with_secrets: bool,
    /// How a step's secrets reach the container. When a loaded profile omits
    /// it, a profile that names a uid or gid resolves to
    /// [`SecretDelivery::File`] and every other profile to
    /// [`SecretDelivery::Env`].
    pub secret_delivery: SecretDelivery,
}

/// The on-disk shape of [`ExecutionProfile`]: `secret_delivery` stays
/// optional here so "omitted" and "explicit env" are told apart at load.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExecutionProfile {
    name: String,
    cpu_cores: f64,
    memory_bytes: u64,
    pids_max: u64,
    workspace_bytes: u64,
    attempt_deadline: u64,
    output_retained_bytes: u64,
    #[serde(default)]
    uid: Option<u32>,
    #[serde(default)]
    gid: Option<u32>,
    #[serde(default)]
    allow_network_with_secrets: bool,
    #[serde(default)]
    secret_delivery: Option<SecretDelivery>,
}

impl From<RawExecutionProfile> for ExecutionProfile {
    fn from(raw: RawExecutionProfile) -> Self {
        let secret_delivery =
            raw.secret_delivery
                .unwrap_or(if raw.uid.is_some() || raw.gid.is_some() {
                    SecretDelivery::File
                } else {
                    SecretDelivery::Env
                });
        ExecutionProfile {
            name: raw.name,
            cpu_cores: raw.cpu_cores,
            memory_bytes: raw.memory_bytes,
            pids_max: raw.pids_max,
            workspace_bytes: raw.workspace_bytes,
            attempt_deadline: raw.attempt_deadline,
            output_retained_bytes: raw.output_retained_bytes,
            uid: raw.uid,
            gid: raw.gid,
            allow_network_with_secrets: raw.allow_network_with_secrets,
            secret_delivery,
        }
    }
}

/// How secrets are handed to a step container.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretDelivery {
    /// Environment variables (the delivery before `secret-identity-delivery`;
    /// kept so existing deployments keep working).
    #[default]
    Env,
    /// Read-only, ephemeral files under `/run/secrets`, removed once the
    /// container's termination is confirmed.
    File,
}

impl ExecutionProfile {
    /// Every dimension has a hard, non-zero limit.
    pub fn is_bounded(&self) -> bool {
        self.cpu_cores > 0.0
            && self.memory_bytes > 0
            && self.pids_max > 0
            && self.workspace_bytes > 0
            && self.attempt_deadline > 0
            && self.output_retained_bytes > 0
    }

    /// Which hard limits are missing, for refusals that name the gap.
    pub fn unbounded_dimensions(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.cpu_cores <= 0.0 {
            out.push("cpu_cores");
        }
        if self.memory_bytes == 0 {
            out.push("memory_bytes");
        }
        if self.pids_max == 0 {
            out.push("pids_max");
        }
        if self.workspace_bytes == 0 {
            out.push("workspace_bytes");
        }
        if self.attempt_deadline == 0 {
            out.push("attempt_deadline");
        }
        if self.output_retained_bytes == 0 {
            out.push("output_retained_bytes");
        }
        out
    }

    fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("execution profile with an empty name".to_string());
        }
        if self.name == UNPROFILED {
            return Err(format!(
                "execution profile name `{UNPROFILED}` is reserved for the unprofiled v1 path"
            ));
        }
        if !self.cpu_cores.is_finite() || self.cpu_cores < 0.0 {
            return Err(format!(
                "execution profile {}: cpu_cores must be a finite non-negative number",
                self.name
            ));
        }
        Ok(())
    }
}

/// The spec's starting `ci-small`: 2 CPU, 4 GiB RAM, 512 processes, 10 GiB
/// writable storage, a 30-minute whole-attempt deadline, 64 MiB retained
/// output.
pub fn ci_small() -> ExecutionProfile {
    ExecutionProfile {
        name: DEFAULT_PROFILE_NAME.to_string(),
        cpu_cores: 2.0,
        memory_bytes: 4 * GIB,
        pids_max: 512,
        workspace_bytes: 10 * GIB,
        attempt_deadline: 30 * 60,
        output_retained_bytes: 64 * MIB,
        uid: None,
        gid: None,
        allow_network_with_secrets: false,
        secret_delivery: SecretDelivery::Env,
    }
}

/// The configured profile set: built-ins plus `execution_profiles:`.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionProfiles {
    profiles: Vec<ExecutionProfile>,
}

impl Default for ExecutionProfiles {
    fn default() -> Self {
        Self::builtin()
    }
}

impl ExecutionProfiles {
    /// `ci-small` and its legacy-named twin only.
    pub fn builtin() -> Self {
        let legacy = ExecutionProfile {
            name: LEGACY_PROFILE_NAME.to_string(),
            ..ci_small()
        };
        ExecutionProfiles {
            profiles: vec![ci_small(), legacy],
        }
    }

    /// Built-ins overlaid with the operator's `execution_profiles:`. An
    /// operator entry named like a built-in replaces it (a larger
    /// `ci-small` is an explicit choice); duplicate operator names and
    /// malformed entries are load-time errors.
    pub fn from_config(configured: &[ExecutionProfile]) -> Result<Self, String> {
        let mut set = Self::builtin();
        for (i, profile) in configured.iter().enumerate() {
            profile
                .validate()
                .map_err(|e| format!("execution_profiles[{i}]: {e}"))?;
            if configured[..i].iter().any(|p| p.name == profile.name) {
                return Err(format!(
                    "execution_profiles[{i}]: duplicate execution profile name {}",
                    profile.name
                ));
            }
            set.profiles.retain(|p| p.name != profile.name);
            set.profiles.push(profile.clone());
        }
        Ok(set)
    }

    pub fn get(&self, name: &str) -> Option<&ExecutionProfile> {
        self.profiles.iter().find(|p| p.name == name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.profiles.iter().map(|p| p.name.as_str()).collect()
    }
}

/// What the step runtime can enforce. Asked of the runtime itself
/// ([`crate::execution::AttemptStepRuntime::capabilities`]): Docker is probed once
/// at startup; a fake runner answers for itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCapabilities {
    /// `--pids-limit` is honored (a pids cgroup controller exists).
    pub pids_limit: bool,
    /// `--storage-opt size=` is honored on the container's writable layer.
    pub storage_quota: bool,
    /// Where the answer came from, for the refusal and the startup line.
    pub detail: String,
}

impl RuntimeCapabilities {
    /// Every hard limit enforceable (local-process fakes; tests).
    pub fn enforcing_all() -> Self {
        RuntimeCapabilities {
            pids_limit: true,
            storage_quota: true,
            detail: "assumed by a non-docker runtime".to_string(),
        }
    }

    /// Nothing hard enforceable: the answer for a runtime that could not be
    /// asked. Every bounded profile is refused until it can be.
    pub fn none(detail: &str) -> Self {
        RuntimeCapabilities {
            pids_limit: false,
            storage_quota: false,
            detail: detail.to_string(),
        }
    }

    /// Decide from what `docker info` and `/proc/mounts` say. Pure, so the
    /// decision table is testable without a daemon:
    /// - pids: cgroup v2 always has the controller; v1 needs `/sys/fs/cgroup/pids`.
    /// - storage quota: `btrfs`, `zfs` and `devicemapper` enforce
    ///   `--storage-opt size`; `overlay2` only on an xfs backing filesystem
    ///   mounted with project quota (`prjquota`). The containerd snapshotter
    ///   (`overlayfs`) and overlay2-on-ext4 do not.
    pub fn from_docker_facts(
        driver: &str,
        cgroup_version: &str,
        pids_controller_present: bool,
        backing_fs: &str,
        root_mount_options: &str,
    ) -> Self {
        let pids_limit = cgroup_version.trim() == "2" || pids_controller_present;
        let driver = driver.trim();
        let storage_quota = match driver {
            "btrfs" | "zfs" | "devicemapper" => true,
            "overlay2" => {
                backing_fs.trim().eq_ignore_ascii_case("xfs")
                    && root_mount_options
                        .split(',')
                        .any(|o| o == "prjquota" || o == "pquota")
            }
            _ => false,
        };
        let backing_detail = if backing_fs.trim().is_empty() {
            "backing filesystem unavailable (Docker did not report Backing Filesystem)".to_string()
        } else {
            format!("backing filesystem {}", backing_fs.trim())
        };
        RuntimeCapabilities {
            pids_limit,
            storage_quota,
            detail: format!(
                "docker driver {driver}, cgroup v{}, {backing_detail}",
                cgroup_version.trim(),
            ),
        }
    }

    /// Ask the host's Docker. A daemon that will not answer yields
    /// [`RuntimeCapabilities::none`]; a probe never assumes.
    pub fn probe_docker() -> Self {
        let output = std::process::Command::new("docker")
            .args([
                "info",
                "--format",
                "{{.Driver}}\t{{.CgroupVersion}}\t{{.DockerRootDir}}\t{{range .DriverStatus}}{{index . 0}}={{index . 1}};{{end}}",
            ])
            .output();
        let output = match output {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
            Ok(o) => {
                return Self::none(&format!(
                    "docker info failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ))
            }
            Err(e) => return Self::none(&format!("docker info could not run: {e}")),
        };
        let mut fields = output.trim_end().split('\t');
        let driver = fields.next().unwrap_or_default().to_string();
        let cgroup_version = fields.next().unwrap_or_default().to_string();
        let root_dir = fields.next().unwrap_or_default().to_string();
        let status = fields.next().unwrap_or_default();
        let backing_fs = status
            .split(';')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("Backing Filesystem"))
            .map(|(_, v)| v.trim().to_string())
            .unwrap_or_default();
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        let root_mount_options = mount_options_for(&mounts, Path::new(&root_dir));
        let pids_controller_present = Path::new("/sys/fs/cgroup/pids").exists();
        Self::from_docker_facts(
            &driver,
            &cgroup_version,
            pids_controller_present,
            &backing_fs,
            &root_mount_options,
        )
    }
}

/// The mount options of the longest `/proc/mounts` mount point that
/// contains `path`.
pub fn mount_options_for(proc_mounts: &str, path: &Path) -> String {
    let mut best: Option<(usize, String)> = None;
    for line in proc_mounts.lines() {
        let mut parts = line.split_whitespace();
        let (Some(_dev), Some(mount), Some(_fs), Some(opts)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if path.starts_with(mount) && best.as_ref().is_none_or(|(len, _)| mount.len() > *len) {
            best = Some((mount.len(), opts.to_string()));
        }
    }
    best.map(|(_, o)| o).unwrap_or_default()
}

/// Admission: the profile `name` resolves to a configured profile whose
/// hard limits this runtime can enforce. Refusals name the profile, the
/// limit and the fix (configure a separately named weaker developer
/// profile) — never a silent downgrade.
pub fn admit(
    profiles: &ExecutionProfiles,
    name: &str,
    capabilities: &RuntimeCapabilities,
) -> Result<ExecutionProfile, String> {
    admit_with_consumers(profiles, name, capabilities, &[])
}

/// Admission with the configured project names that consume `name`.  The
/// names make a startup diagnostic actionable without implying that every CI
/// run on the node is refused: only requests that explicitly select this
/// profile are affected.
pub fn admit_with_consumers(
    profiles: &ExecutionProfiles,
    name: &str,
    capabilities: &RuntimeCapabilities,
    consumers: &[String],
) -> Result<ExecutionProfile, String> {
    let Some(profile) = profiles.get(name) else {
        return Err(format!(
            "execution profile {name} is not configured (known: {}); there is no implicit \
             unbounded profile — add it under execution_profiles: in config.yaml",
            profiles.names().join(", ")
        ));
    };
    let mut unenforceable = Vec::new();
    if profile.pids_max > 0 && !capabilities.pids_limit {
        unenforceable.push(format!("pids_max={}", profile.pids_max));
    }
    if profile.workspace_bytes > 0 && !capabilities.storage_quota {
        unenforceable.push(format!("workspace_bytes={}", profile.workspace_bytes));
    }
    if !unenforceable.is_empty() {
        let consumers = if consumers.is_empty() {
            String::new()
        } else {
            format!("; configured consumers: {}", consumers.join(", "))
        };
        return Err(format!(
            "execution profile {name} is unavailable on this host: hard limit(s) {} \
             cannot be enforced ({}){}. Only runs that explicitly name {name} are affected; \
             runs that do not name this profile are unaffected. Configure a separately named \
             weaker developer profile under `execution_profiles:` in config.yaml (and select \
             it explicitly) instead of running {name} under weaker limits",
            unenforceable.join(", "),
            capabilities.detail,
            consumers
        ));
    }
    Ok(profile.clone())
}

/// Gate: evidence from an attempt is admissible for a protected gate only
/// when its profile is a configured, fully bounded one.
pub fn gate_evidence_check(profiles: &ExecutionProfiles, name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(
            "attempt records no execution profile (unbounded/unknown); not eligible for a \
             protected gate"
                .to_string(),
        );
    }
    let Some(profile) = profiles.get(name) else {
        return Err(format!(
            "execution profile {name} is unknown to this node; not eligible for a protected gate"
        ));
    };
    if !profile.is_bounded() {
        return Err(format!(
            "execution profile {name} is unbounded in {}; not eligible for a protected gate",
            profile.unbounded_dimensions().join(", ")
        ));
    }
    Ok(())
}

/// Map the profile onto the container: `--cpus`, `--memory` (+swap, via
/// the sandbox crate), `--pids-limit`, and `--storage-opt size=` for the
/// writable layer. A project's own `runtime_limits` may only tighten.
pub fn apply_to_sandbox(
    profile: &ExecutionProfile,
    project_limits: &forge_flowd_protocol::ResourceLimits,
    sandbox: &mut SandboxConfig,
) {
    let mut cpus = profile.cpu_cores;
    if let Some(millicores) = project_limits.cpu_millicores {
        let project = millicores as f64 / 1000.0;
        if project > 0.0 && (cpus <= 0.0 || project < cpus) {
            cpus = project;
        }
    }
    sandbox.cpus = if cpus > 0.0 {
        format!("{cpus:.2}")
    } else {
        "unlimited".to_string()
    };

    let mut memory = profile.memory_bytes;
    if let Some(bytes) = project_limits.memory_bytes {
        if bytes > 0 && (memory == 0 || bytes < memory) {
            memory = bytes;
        }
    }
    sandbox.memory = if memory > 0 {
        format!("{memory}b")
    } else {
        "unlimited".to_string()
    };

    sandbox.pids = if profile.pids_max > 0 {
        profile.pids_max.to_string()
    } else {
        "unlimited".to_string()
    };

    let mut storage = profile.workspace_bytes;
    if let Some(disk) = project_limits.disk_bytes {
        if disk > 0 && (storage == 0 || disk < storage) {
            storage = disk;
        }
    }
    sandbox
        .docker_args
        .retain(|a| !a.starts_with("--storage-opt=size="));
    if storage > 0 {
        sandbox
            .docker_args
            .push(format!("--storage-opt=size={storage}b"));
    }
}

/// The whole-attempt horizon: the profile's deadline, never later than the
/// project's `max_attempt_duration_seconds`.
pub fn attempt_deadline(
    profile: &ExecutionProfile,
    manifest_max_attempt_seconds: u64,
    now: u64,
) -> u64 {
    let budget = if profile.attempt_deadline > 0 {
        profile.attempt_deadline.min(manifest_max_attempt_seconds)
    } else {
        manifest_max_attempt_seconds
    };
    now.saturating_add(budget)
}

/// The effective retained-output budget: the profile's, capped by the
/// engine's own ceiling.
pub fn output_budget(profile: &ExecutionProfile, engine_ceiling: u64) -> u64 {
    if profile.output_retained_bytes > 0 {
        profile.output_retained_bytes.min(engine_ceiling)
    } else {
        engine_ceiling
    }
}

/// Cut a failure reason to the terminal record's own capacity.
pub fn terminal_reason(reason: &str) -> String {
    if reason.len() <= TERMINAL_REASON_MAX_BYTES {
        return reason.to_string();
    }
    let mut end = TERMINAL_REASON_MAX_BYTES;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &reason[..end])
}

/// Name the limit a killed step most likely hit: exit 137 is SIGKILL, which
/// under a memory ceiling is the OOM killer. The step still fails as
/// `step_failed`; the annotation makes the recorded reason say which budget.
pub fn annotate_exit(exit_code: Option<i32>, profile: &ExecutionProfile) -> Option<String> {
    match exit_code {
        Some(137) if profile.memory_bytes > 0 => Some(format!(
            "killed (exit 137): memory limit {} bytes of profile {} likely exceeded",
            profile.memory_bytes, profile.name
        )),
        _ => None,
    }
}

/// What the authority host keeps for itself before any attempt is admitted.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorityReserve {
    pub cpu_cores: f64,
    pub memory_bytes: u64,
    pub storage_bytes: u64,
}

impl Default for AuthorityReserve {
    /// One core, 1 GiB and 2 GiB of storage for flowd, the proxy and the
    /// control plane's own deadlines.
    fn default() -> Self {
        AuthorityReserve {
            cpu_cores: 1.0,
            memory_bytes: GIB,
            storage_bytes: 2 * GIB,
        }
    }
}

/// What the host has.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostCapacity {
    pub cpu_cores: f64,
    pub memory_bytes: u64,
    /// Free bytes under the run root; `None` when it could not be measured.
    pub storage_bytes: Option<u64>,
}

impl HostCapacity {
    /// Measure this host: logical CPUs, `MemTotal`, and free space under
    /// `run_root` (`df`).
    pub fn measure(run_root: &Path) -> Self {
        let cpu_cores = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(0.0);
        let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        HostCapacity {
            cpu_cores,
            memory_bytes: mem_total_bytes(&meminfo),
            storage_bytes: free_bytes_under(run_root),
        }
    }
}

/// `MemTotal: <kB>` from `/proc/meminfo`, in bytes.
pub fn mem_total_bytes(meminfo: &str) -> u64 {
    meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| kb.saturating_mul(1024))
        .unwrap_or(0)
}

fn free_bytes_under(path: &Path) -> Option<u64> {
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        probe = probe.parent()?.to_path_buf();
    }
    let out = std::process::Command::new("df")
        .args(["-B1", "--output=avail"])
        .arg(&probe)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)
        .and_then(|l| l.trim().parse::<u64>().ok())
}

/// How many attempts of `profile` fit at once, per dimension and overall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcurrencyHint {
    pub by_cpu: u64,
    pub by_memory: u64,
    /// `None` when storage could not be measured (it then does not bound).
    pub by_storage: Option<u64>,
    pub max_concurrent: u64,
}

/// `min(cpu, memory, storage)` after the authority reserve. An unbounded
/// dimension of the profile does not bound the count; a host with nothing
/// left after the reserve admits zero.
pub fn concurrency_hint(
    host: HostCapacity,
    reserve: AuthorityReserve,
    profile: &ExecutionProfile,
) -> ConcurrencyHint {
    let by_cpu = if profile.cpu_cores > 0.0 {
        ((host.cpu_cores - reserve.cpu_cores).max(0.0) / profile.cpu_cores).floor() as u64
    } else {
        u64::MAX
    };
    let by_memory = host
        .memory_bytes
        .saturating_sub(reserve.memory_bytes)
        .checked_div(profile.memory_bytes)
        .unwrap_or(u64::MAX);
    let by_storage = host.storage_bytes.map(|free| {
        free.saturating_sub(reserve.storage_bytes)
            .checked_div(profile.workspace_bytes)
            .unwrap_or(u64::MAX)
    });
    let max_concurrent = by_cpu.min(by_memory).min(by_storage.unwrap_or(u64::MAX));
    ConcurrencyHint {
        by_cpu,
        by_memory,
        by_storage,
        max_concurrent,
    }
}

impl std::fmt::Display for ConcurrencyHint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let show = |n: u64| {
            if n == u64::MAX {
                "unbounded".to_string()
            } else {
                n.to_string()
            }
        };
        write!(
            f,
            "max concurrent attempts {} (by cpu {}, by memory {}, by storage {})",
            show(self.max_concurrent),
            show(self.by_cpu),
            show(self.by_memory),
            self.by_storage.map(show).unwrap_or_else(|| "?".to_string())
        )
    }
}
