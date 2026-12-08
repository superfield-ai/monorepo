// org_vm.rs — bounded prototype of the optional `fastenv-ext-vm` org VM profile.
//
// Canonical docs:
//   - crates/fastenv/docs/ext-vm-design.md (the design this prototype tests)
//   - crates/fastenv/docs/prd.md section 0 (N-2, N-5, N-8, OD-1 widened to the org)
//
// Plan: fastenv-ext-vm-design
// Status: prototype. It is not wired into the Backend trait, `PlacementIntent::OrgVm` or any
//         launcher, and core never calls it (N-8: an optional tier is never the default).
//         `fastenv-ext-vm-per-org` owns the real lifecycle. What this module proves, and what it
//         does not, is stated in "Evidence and its limits" in ext-vm-design.md.
//
// What it is. A host-side supervisor that keeps one VMM process per org, under
// `<root>/orgs/<org>/`, with a generation-fenced state record, adoption by process identity, a
// per-org volume that carries a canary, and an isolation inventory. The inventory reads two
// things: the exact Firecracker `--config-file` document the VMM is given, and the open file
// descriptors of the running VMM process. Either one naming a path of another org, the host
// control socket or a socket the org does not own is a `Violation`, and the boot is refused or
// the VMM is killed.
//
// What it is not. The VMM is whatever `Launcher` returns. The tests start a stand-in process,
// because this host grants no `/dev/kvm` access and has no Firecracker binary. Nothing here
// boots a guest kernel, and the config document is modelled on Firecracker's documented
// `--config-file` schema, never run against a real Firecracker. The guest agent, the host/guest
// handshake and the real vsock are design only.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::org_vm_guest::{ChannelError, ChannelKey, ConfigDrive, GuestChannel};
use crate::placement::OrgVmPrerequisite;

// Optional, experimental snapshot and resume (fastenv-vm-snapshot-resume-dedup). A child module so
// it reaches the private lifecycle helpers. Not compiled without the `vm-snapshot` feature.
#[cfg(feature = "vm-snapshot")]
#[path = "vm_snapshot/supervisor.rs"]
pub mod snapshot_ext;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Typed refusals. Callers downcast an `anyhow::Error` to this to branch on the reason.
#[derive(Debug, thiserror::Error)]
pub enum OrgVmError {
    #[error(
        "invalid org key '{0}': 1 to 24 characters of a-z, 0-9 and '-', not starting or ending with '-'"
    )]
    InvalidOrg(String),
    #[error("org VM prerequisites missing: {0:?}")]
    PrerequisitesMissing(Vec<OrgVmPrerequisite>),
    #[error("org '{org}' has no provisioned VM")]
    NotProvisioned { org: String },
    #[error("limit {field} = {requested} exceeds the operator ceiling {ceiling}")]
    LimitExceeded {
        field: &'static str,
        requested: u64,
        ceiling: u64,
    },
    #[error("org '{org}' VM generation {generation} is already running")]
    AlreadyRunning { org: String, generation: u64 },
    #[error("org '{org}' VM is not running")]
    NotRunning { org: String },
    #[error("stale generation: the caller holds {expected}, the current generation is {current}")]
    StaleGeneration { expected: u64, current: u64 },
    #[error("the isolation inventory refused the VM of org '{org}': {violations:?}")]
    IsolationViolation {
        org: String,
        violations: Vec<Violation>,
    },
    #[error("ingress port {port} is not approved for org '{org}'")]
    IngressRefused { org: String, port: u32 },
    #[error("boot failed: {0}")]
    BootFailed(String),
    #[error("socket path '{0}' is too long for a unix socket (limit 100 bytes)")]
    SocketPathTooLong(PathBuf),
}

// ---------------------------------------------------------------------------
// Keys, limits, state
// ---------------------------------------------------------------------------

/// The org key. It names a directory and appears in the VMM `--id`, so it is a strict slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgId(String);

impl OrgId {
    pub fn new(org: &str) -> Result<Self> {
        let ok = !org.is_empty()
            && org.len() <= 24
            && !org.starts_with('-')
            && !org.ends_with('-')
            && org
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if ok {
            Ok(Self(org.to_string()))
        } else {
            Err(OrgVmError::InvalidOrg(org.to_string()).into())
        }
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What one org may use. The operator's ceilings bound every field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgVmLimits {
    pub vcpus: u32,
    pub mem_mib: u32,
    pub volume_bytes: u64,
    /// Guest vsock ports the host broker may reach. Nothing else is reachable (no NIC).
    pub ingress_ports: Vec<u32>,
}

/// The operator's hard ceilings. A request above one is refused at provision and at boot.
#[derive(Debug, Clone)]
pub struct OrgVmCeilings {
    pub max_vcpus: u32,
    pub max_mem_mib: u32,
    pub max_volume_bytes: u64,
}

/// Content pins for the approved kernel and root filesystem (sha256, lowercase hex).
#[derive(Debug, Clone)]
pub struct ImagePins {
    pub kernel_sha256: String,
    pub rootfs_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Provisioned,
    /// The generation is bumped and persisted before the VMM is spawned. A crash in the window
    /// leaves `Booting` with no identity, which `adopt` resolves by looking for the VMM token.
    Booting,
    Running,
    Stopped,
    /// `adopt` found a recorded VMM that is no longer alive.
    Crashed,
}

/// Process identity: a pid alone is reused, so the start time is part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmmIdentity {
    pub pid: u32,
    pub start_ticks: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgVmState {
    pub org: String,
    pub generation: u64,
    pub phase: Phase,
    pub canary: String,
    pub limits: OrgVmLimits,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vmm: Option<VmmIdentity>,
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// Every path an org VM may touch, all under one 0700 directory, except the shared read-only
/// approved images.
#[derive(Debug, Clone)]
pub struct OrgLayout {
    pub org_dir: PathBuf,
    pub volume_dir: PathBuf,
    pub volume: PathBuf,
    pub logs_dir: PathBuf,
    pub api_sock: PathBuf,
    pub vsock: PathBuf,
    pub config: PathBuf,
    /// The read-only identity drive (org, generation, canary, per-boot key). See `org_vm_guest`.
    pub config_drive: PathBuf,
    pub state: PathBuf,
    pub lock: PathBuf,
}

impl OrgLayout {
    fn new(root: &Path, org: &OrgId) -> Self {
        let org_dir = root.join("orgs").join(org.as_str());
        let volume_dir = org_dir.join("volume");
        Self {
            volume: volume_dir.join("data.img"),
            volume_dir,
            logs_dir: org_dir.join("logs"),
            api_sock: org_dir.join("api.sock"),
            vsock: org_dir.join("v.sock"),
            config: org_dir.join("vm-config.json"),
            config_drive: org_dir.join("config.img"),
            state: org_dir.join("state.json"),
            lock: org_dir.join("lifecycle.lock"),
            org_dir,
        }
    }
}

// ---------------------------------------------------------------------------
// Isolation inventory
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViolationKind {
    /// A path that resolves into another org's directory.
    ForeignOrgPath,
    /// The host control socket, or a descriptor bound to it.
    HostAuthority,
    /// A path outside the org's directory and the approved image store.
    PathOutsideOrg,
    /// A volume whose header names another org or carries another canary.
    ForeignCanary,
    /// A drive is not a regular file.
    NotRegularFile,
    /// An image whose content or name does not match the approved pin.
    ImageNotApproved,
    /// A shared image attached writable, or the volume attached read-only.
    WrongAccess,
    /// A network interface. The profile has no guest NIC.
    NetworkInterface,
    /// A drive id, or a config section, the profile does not list.
    Unlisted,
    /// The vsock path is not the org's own.
    VsockPath,
    /// The machine config is above the operator ceiling.
    ResourceCeiling,
    /// A path the document names does not exist or cannot be read.
    Missing,
    /// The identity drive does not name this org and generation, or is not the org's own file.
    IdentityMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub kind: ViolationKind,
    pub subject: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryEntry {
    pub role: String,
    pub path: PathBuf,
}

/// What the VMM can reach (`entries`) and every rule it breaks (`violations`).
#[derive(Debug, Default, Clone)]
pub struct InventoryReport {
    pub entries: Vec<InventoryEntry>,
    pub violations: Vec<Violation>,
}

impl InventoryReport {
    fn violate(&mut self, kind: ViolationKind, subject: &str, detail: impl Into<String>) {
        self.violations.push(Violation {
            kind,
            subject: subject.to_string(),
            detail: detail.into(),
        });
    }
    pub fn is_clean(&self) -> bool {
        self.violations.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Host prerequisites
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCheckState {
    Present,
    Missing(String),
    /// The design never needs it, so its absence is not a prerequisite.
    NotRequired(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCheck {
    pub name: &'static str,
    pub state: HostCheckState,
}

/// Classify this host against the org VM profile. Read-only; it changes nothing.
pub fn classify_host(firecracker_bin: &Path) -> Vec<HostCheck> {
    let kvm = match OpenOptions::new().read(true).write(true).open("/dev/kvm") {
        Ok(_) => HostCheckState::Present,
        Err(e) => HostCheckState::Missing(format!("cannot open /dev/kvm read-write: {e}")),
    };
    let bin = match fs::metadata(firecracker_bin) {
        Ok(m) if m.is_file() && m.permissions().mode() & 0o111 != 0 => HostCheckState::Present,
        Ok(_) => HostCheckState::Missing(format!(
            "{} is not an executable file",
            firecracker_bin.display()
        )),
        Err(e) => HostCheckState::Missing(format!("{}: {e}", firecracker_bin.display())),
    };
    vec![
        HostCheck {
            name: "kvm_device_rw",
            state: kvm,
        },
        HostCheck {
            name: "firecracker_binary",
            state: bin,
        },
        HostCheck {
            name: "guest_agent_observed",
            // No real guest has booted on any host this code has seen. The agent exists as host
            // code (`org_vm_guest::GuestAgent`) and is proven in process and against a stand-in.
            // The prerequisite is met only by an observed handshake with an agent inside a booted
            // guest, which no code here can fabricate. It is never reported present.
            state: HostCheckState::Missing(
                "no authenticated handshake with a guest agent inside a booted guest has been observed"
                    .into(),
            ),
        },
        HostCheck {
            name: "dev_net_tun",
            state: HostCheckState::NotRequired(
                "the profile has no guest NIC, so no TAP device is created",
            ),
        },
        HostCheck {
            name: "dev_vhost_vsock",
            state: HostCheckState::NotRequired(
                "Firecracker serves vsock in user space over a unix socket",
            ),
        },
        HostCheck {
            name: "jailer_root",
            state: HostCheckState::NotRequired(
                "the profile runs the VMM directly as the invoking user; whether to also require the jailer is an open owner decision",
            ),
        },
    ]
}

/// The `OrgVmPrerequisite`s the checks leave missing.
pub fn missing_prerequisites(checks: &[HostCheck]) -> Vec<OrgVmPrerequisite> {
    let mut out = Vec::new();
    for c in checks {
        if matches!(c.state, HostCheckState::Missing(_)) {
            match c.name {
                "kvm_device_rw" => out.push(OrgVmPrerequisite::Kvm),
                "firecracker_binary" => out.push(OrgVmPrerequisite::OperatorConfiguration),
                "guest_agent_observed" => out.push(OrgVmPrerequisite::HostGuestTransport),
                _ => {}
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Supervisor
// ---------------------------------------------------------------------------

/// Everything the launcher needs to build the VMM command line.
#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub org: String,
    pub generation: u64,
    /// The VMM `--id`. It carries the org and generation, so adoption can recognise the process.
    pub id_token: String,
    pub api_sock: PathBuf,
    pub config_file: PathBuf,
    pub log_file: PathBuf,
}

pub type Launcher = Box<dyn Fn(&LaunchPlan) -> Command + Send + Sync>;
pub type PrerequisiteProbe = Box<dyn Fn() -> Vec<OrgVmPrerequisite> + Send + Sync>;

pub struct OrgVmConfig {
    /// The tier root, for example `<state>/org-vm`. It holds `images/` and `orgs/`.
    pub root: PathBuf,
    pub pins: ImagePins,
    pub ceilings: OrgVmCeilings,
    pub boot_timeout: Duration,
    pub stop_timeout: Duration,
    pub launcher: Launcher,
    pub prerequisites: PrerequisiteProbe,
}

impl OrgVmConfig {
    /// The real Firecracker launcher and the real host probe. Unproven here: see the module header.
    pub fn firecracker(
        root: PathBuf,
        pins: ImagePins,
        ceilings: OrgVmCeilings,
        firecracker_bin: PathBuf,
    ) -> Self {
        let probe_bin = firecracker_bin.clone();
        Self {
            root,
            pins,
            ceilings,
            boot_timeout: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(5),
            launcher: Box::new(move |plan| firecracker_command(&firecracker_bin, plan)),
            prerequisites: Box::new(move || missing_prerequisites(&classify_host(&probe_bin))),
        }
    }
}

/// The documented Firecracker invocation: no jailer, no REST boot sequence, one config document.
pub fn firecracker_command(bin: &Path, plan: &LaunchPlan) -> Command {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&plan.log_file);
    let mut cmd = Command::new(bin);
    cmd.arg("--api-sock")
        .arg(&plan.api_sock)
        .arg("--id")
        .arg(&plan.id_token)
        .arg("--config-file")
        .arg(&plan.config_file)
        .stdin(Stdio::null());
    match log.and_then(|f| f.try_clone().map(|g| (f, g))) {
        Ok((out, err)) => {
            cmd.stdout(Stdio::from(out)).stderr(Stdio::from(err));
        }
        Err(_) => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    cmd
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgVmStatus {
    NotProvisioned,
    Provisioned,
    Running {
        generation: u64,
        pid: u32,
    },
    /// A VMM was recorded and is not alive. `adopt` records the crash.
    Dead {
        generation: u64,
    },
    Stopped {
        generation: u64,
    },
    Crashed {
        generation: u64,
    },
}

pub struct OrgVmSupervisor {
    cfg: OrgVmConfig,
    tag: String,
}

impl OrgVmSupervisor {
    pub fn new(cfg: OrgVmConfig) -> Self {
        let tag = hex::encode(&Sha256::digest(cfg.root.to_string_lossy().as_bytes())[..4]);
        Self { cfg, tag }
    }

    /// The VMM `--id` for an org and generation under this tier.
    pub fn vmm_token(&self, org: &str, generation: u64) -> String {
        id_token(&self.tag, org, generation)
    }

    pub fn layout(&self, org: &OrgId) -> OrgLayout {
        OrgLayout::new(&self.cfg.root, org)
    }

    /// The path of the host's own control socket. No VM may ever reach it.
    pub fn host_control_sock(&self) -> PathBuf {
        self.cfg.root.join("host-control.sock")
    }

    fn images_dir(&self) -> PathBuf {
        self.cfg.root.join("images")
    }

    /// Store an approved image by content: `images/<sha256>`, mode 0400. Returns the digest.
    pub fn store_image(&self, bytes: &[u8]) -> Result<String> {
        mkdir_private(&self.images_dir())?;
        let digest = hex::encode(Sha256::digest(bytes));
        let path = self.images_dir().join(&digest);
        if !path.exists() {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o400)
                .open(&path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        Ok(digest)
    }

    // -- provision ----------------------------------------------------------

    /// Create the org's directory, sparse volume (with its canary header) and state record.
    /// Idempotent: an existing org keeps its state, limits and canary.
    pub fn provision(&self, org: &str, limits: OrgVmLimits) -> Result<OrgVmState> {
        let org = OrgId::new(org)?;
        self.check_ceilings(&limits)?;
        let l = self.layout(&org);
        mkdir_private(&l.volume_dir)?;
        mkdir_private(&l.logs_dir)?;
        mkdir_private(&self.images_dir())?;
        let _lock = lock(&l)?;
        if l.state.exists() {
            return load_state(&l);
        }
        let canary = random_hex(32)?;
        let header = volume_header(org.as_str(), &canary);
        let mut v = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&l.volume)?;
        v.write_all(&header)?;
        v.set_len(limits.volume_bytes.max(2 * VOLUME_HEADER_BYTES as u64))?;
        v.sync_all()?;
        let st = OrgVmState {
            org: org.as_str().to_string(),
            generation: 0,
            phase: Phase::Provisioned,
            canary,
            limits,
            vmm: None,
        };
        self.write_config_drive(&l, &st)?;
        persist_state(&l, &st)?;
        Ok(st)
    }

    /// Write the identity drive for the state's generation with a fresh key. The key comes from
    /// the kernel, goes only into this 0400 file, and is replaced at every boot.
    fn write_config_drive(&self, l: &OrgLayout, st: &OrgVmState) -> Result<()> {
        let drive = ConfigDrive {
            org: st.org.clone(),
            generation: st.generation,
            canary: st.canary.clone(),
            key: ChannelKey::generate()?,
        };
        drive.write(&l.config_drive)?;
        Ok(())
    }

    fn check_ceilings(&self, l: &OrgVmLimits) -> Result<()> {
        let c = &self.cfg.ceilings;
        for (field, requested, ceiling) in [
            ("vcpus", l.vcpus as u64, c.max_vcpus as u64),
            ("mem_mib", l.mem_mib as u64, c.max_mem_mib as u64),
            ("volume_bytes", l.volume_bytes, c.max_volume_bytes),
        ] {
            if requested == 0 || requested > ceiling {
                return Err(OrgVmError::LimitExceeded {
                    field,
                    requested,
                    ceiling,
                }
                .into());
            }
        }
        Ok(())
    }

    // -- status, adopt ------------------------------------------------------

    pub fn status(&self, org: &str) -> Result<OrgVmStatus> {
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        if !l.state.exists() {
            return Ok(OrgVmStatus::NotProvisioned);
        }
        let st = load_state(&l)?;
        Ok(match st.phase {
            Phase::Provisioned => OrgVmStatus::Provisioned,
            Phase::Stopped => OrgVmStatus::Stopped {
                generation: st.generation,
            },
            Phase::Crashed => OrgVmStatus::Crashed {
                generation: st.generation,
            },
            Phase::Running | Phase::Booting => match live_identity(&st, &self.tag) {
                Some(id) => OrgVmStatus::Running {
                    generation: st.generation,
                    pid: id.pid,
                },
                None => OrgVmStatus::Dead {
                    generation: st.generation,
                },
            },
        })
    }

    /// Re-attach to a VMM a previous supervisor started. Returns the state when the recorded
    /// process is alive. A recorded process that is gone is recorded as `Crashed`, its sockets
    /// are removed, and `None` is returned. Nothing is signalled and nothing is spawned.
    pub fn adopt(&self, org: &str) -> Result<Option<OrgVmState>> {
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        if !l.state.exists() {
            return Ok(None);
        }
        let _lock = lock(&l)?;
        let mut st = load_state(&l)?;
        if !matches!(st.phase, Phase::Running | Phase::Booting) {
            return Ok(None);
        }
        if let Some(id) = live_identity(&st, &self.tag) {
            st.vmm = Some(id);
            st.phase = Phase::Running;
            persist_state(&l, &st)?;
            return Ok(Some(st));
        }
        if st.vmm.is_none() {
            // The crash window between persisting `Booting` and persisting the identity.
            if let Some(id) = find_by_token(&self.vmm_token(org.as_str(), st.generation)) {
                st.vmm = Some(id);
                st.phase = Phase::Running;
                persist_state(&l, &st)?;
                return Ok(Some(st));
            }
        }
        remove_sockets(&l);
        st.phase = Phase::Crashed;
        st.vmm = None;
        persist_state(&l, &st)?;
        Ok(None)
    }

    // -- boot ---------------------------------------------------------------

    /// Boot the org's VM as the next generation. Refuses before any side effect when a host
    /// prerequisite is missing. Refuses, and leaves no VMM running, when the isolation
    /// inventory finds a violation in the config document or in the running process.
    pub fn boot(&self, org: &str) -> Result<OrgVmState> {
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        if !l.state.exists() {
            return Err(OrgVmError::NotProvisioned {
                org: org.as_str().to_string(),
            }
            .into());
        }
        let missing = (self.cfg.prerequisites)();
        if !missing.is_empty() {
            return Err(OrgVmError::PrerequisitesMissing(missing).into());
        }
        for p in [&l.api_sock, &l.vsock] {
            if p.as_os_str().len() >= 100 {
                return Err(OrgVmError::SocketPathTooLong(p.clone()).into());
            }
        }
        let _lock = lock(&l)?;
        let mut st = load_state(&l)?;
        self.check_ceilings(&st.limits)?;
        if live_identity(&st, &self.tag).is_some()
            || (st.phase == Phase::Booting
                && find_by_token(&self.vmm_token(org.as_str(), st.generation)).is_some())
        {
            return Err(OrgVmError::AlreadyRunning {
                org: st.org.clone(),
                generation: st.generation,
            }
            .into());
        }

        // Fence first: the generation is durable before any process exists.
        st.generation += 1;
        st.phase = Phase::Booting;
        st.vmm = None;
        persist_state(&l, &st)?;
        remove_sockets(&l);
        self.write_config_drive(&l, &st)?;

        let plan = LaunchPlan {
            org: st.org.clone(),
            generation: st.generation,
            id_token: self.vmm_token(&st.org, st.generation),
            api_sock: l.api_sock.clone(),
            config_file: l.config.clone(),
            log_file: l.logs_dir.join("vmm.log"),
        };
        let config = self.vm_config(&org, &st, &l);
        write_private(&l.config, serde_json::to_string_pretty(&config)?.as_bytes())?;

        let report = self.inventory_config(&org, &config)?;
        if !report.is_clean() {
            return self.refuse_boot(&l, st, report.violations);
        }

        let mut child = (self.cfg.launcher)(&plan)
            .spawn()
            .context("cannot spawn the VMM")?;
        let pid = child.id();
        let deadline = Instant::now() + self.cfg.boot_timeout;
        let ready = loop {
            if UnixStream::connect(&l.vsock).is_ok() {
                break Ok(());
            }
            if let Some(status) = child.try_wait()? {
                break Err(format!(
                    "the VMM exited before its vsock was ready ({status})"
                ));
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!(
                    "the vsock did not appear within {:?}",
                    self.cfg.boot_timeout
                ));
            }
            thread::sleep(Duration::from_millis(25));
        };
        if let Err(why) = ready {
            remove_sockets(&l);
            st.phase = Phase::Stopped;
            persist_state(&l, &st)?;
            return Err(OrgVmError::BootFailed(why).into());
        }

        let start_ticks = proc_stat(pid)
            .map(|(_, t)| t)
            .ok_or_else(|| anyhow!("cannot read /proc/{pid}/stat"))?;
        // The VMM runs on after the handle is dropped. `adopt` finds it by identity.
        drop(child);
        let process = self.inventory_process(&org, pid)?;
        if !process.is_clean() {
            kill_hard(pid);
            return self.refuse_boot(&l, st, process.violations);
        }
        st.vmm = Some(VmmIdentity { pid, start_ticks });
        st.phase = Phase::Running;
        persist_state(&l, &st)?;
        Ok(st)
    }

    fn refuse_boot(
        &self,
        l: &OrgLayout,
        mut st: OrgVmState,
        violations: Vec<Violation>,
    ) -> Result<OrgVmState> {
        remove_sockets(l);
        st.phase = Phase::Stopped;
        st.vmm = None;
        persist_state(l, &st)?;
        Err(OrgVmError::IsolationViolation {
            org: st.org,
            violations,
        }
        .into())
    }

    // -- stop, reboot -------------------------------------------------------

    /// Stop the VMM of generation `expected_generation`: SIGTERM, then SIGKILL after the
    /// timeout. A caller holding an older generation is refused, so a stale handle cannot stop
    /// the VMM a newer boot started. The volume is kept.
    pub fn stop(&self, org: &str, expected_generation: u64) -> Result<OrgVmState> {
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        if !l.state.exists() {
            return Err(OrgVmError::NotProvisioned {
                org: org.as_str().to_string(),
            }
            .into());
        }
        let _lock = lock(&l)?;
        let mut st = load_state(&l)?;
        if st.generation != expected_generation {
            return Err(OrgVmError::StaleGeneration {
                expected: expected_generation,
                current: st.generation,
            }
            .into());
        }
        if let Some(id) = live_identity(&st, &self.tag) {
            // Identity was just re-checked, so this cannot signal a reused pid.
            signal(id.pid, libc::SIGTERM);
            let deadline = Instant::now() + self.cfg.stop_timeout;
            while is_alive(&id) && Instant::now() < deadline {
                reap(id.pid);
                thread::sleep(Duration::from_millis(25));
            }
            if is_alive(&id) {
                signal(id.pid, libc::SIGKILL);
                let hard = Instant::now() + Duration::from_secs(2);
                while is_alive(&id) && Instant::now() < hard {
                    reap(id.pid);
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
        remove_sockets(&l);
        st.phase = Phase::Stopped;
        st.vmm = None;
        persist_state(&l, &st)?;
        Ok(st)
    }

    /// Stop whatever is recorded, then boot the next generation. A crashed VMM needs no stop.
    pub fn reboot(&self, org: &str) -> Result<OrgVmState> {
        let st = load_state(&self.layout(&OrgId::new(org)?)).map_err(|_| {
            OrgVmError::NotProvisioned {
                org: org.to_string(),
            }
        })?;
        if matches!(st.phase, Phase::Running | Phase::Booting) {
            self.stop(org, st.generation)?;
        }
        self.boot(org)
    }

    // -- cleanup ------------------------------------------------------------

    /// Remove what a boot created and a stopped org no longer needs: the sockets, the VMM
    /// config document and the identity drive (so the per-boot key does not outlive its boot).
    /// Refused while a VMM is alive. The volume, the state record and the logs are kept: the
    /// retention and deletion of an org volume is Platform's tenant offboarding policy, which is
    /// not recorded, so no operation deletes a volume. Returns the paths it removed.
    pub fn cleanup(&self, org: &str) -> Result<Vec<PathBuf>> {
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        if !l.state.exists() {
            return Err(OrgVmError::NotProvisioned {
                org: org.as_str().to_string(),
            }
            .into());
        }
        let _lock = lock(&l)?;
        let st = load_state(&l)?;
        if live_identity(&st, &self.tag).is_some()
            || (st.phase == Phase::Booting
                && find_by_token(&self.vmm_token(org.as_str(), st.generation)).is_some())
        {
            return Err(OrgVmError::AlreadyRunning {
                org: st.org,
                generation: st.generation,
            }
            .into());
        }
        let mut removed = Vec::new();
        for p in [&l.api_sock, &l.vsock, &l.config, &l.config_drive] {
            if fs::remove_file(p).is_ok() {
                removed.push(p.clone());
            }
        }
        Ok(removed)
    }

    // -- host and guest control channel ----------------------------------------

    /// One authenticated control request to the org's guest agent, over the org's own vsock path
    /// and with the per-boot key from the org's own identity drive. Only an approved ingress port
    /// is tried. The reply is authenticated. A refused frame is an error, never a result.
    pub fn guest_call(&self, org: &str, port: u32, request: &Value) -> Result<Value> {
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        let st = load_state(&l).map_err(|_| OrgVmError::NotProvisioned {
            org: org.as_str().to_string(),
        })?;
        if !st.limits.ingress_ports.contains(&port) {
            return Err(OrgVmError::IngressRefused { org: st.org, port }.into());
        }
        if live_identity(&st, &self.tag).is_none() {
            return Err(OrgVmError::NotRunning { org: st.org }.into());
        }
        let drive = ConfigDrive::read(&l.config_drive)
            .map_err(|e: ChannelError| anyhow!("identity drive: {e}"))?;
        if drive.org != st.org || drive.generation != st.generation {
            return Err(anyhow!(
                "the identity drive does not match the recorded generation {}",
                st.generation
            ));
        }
        let mut ch = GuestChannel::connect(&l.vsock, port, &drive, Duration::from_secs(5))?;
        Ok(ch.call(request)?)
    }

    // -- ingress ------------------------------------------------------------

    /// One request from the host broker to the org's guest, over the org's own vsock socket,
    /// using Firecracker's host-initiated protocol (`CONNECT <port>` then `OK <port>`). Only a
    /// port the org's limits approve is tried. There is no other way in: the guest has no NIC.
    pub fn ingress(&self, org: &str, port: u32) -> Result<String> {
        let org = OrgId::new(org)?;
        let l = self.layout(&org);
        let st = load_state(&l).map_err(|_| OrgVmError::NotProvisioned {
            org: org.as_str().to_string(),
        })?;
        if !st.limits.ingress_ports.contains(&port) {
            return Err(OrgVmError::IngressRefused { org: st.org, port }.into());
        }
        if live_identity(&st, &self.tag).is_none() {
            return Err(OrgVmError::NotRunning { org: st.org }.into());
        }
        let mut s = UnixStream::connect(&l.vsock).context("cannot reach the org vsock")?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.set_write_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(format!("CONNECT {port}\n").as_bytes())?;
        let mut r = BufReader::new(s);
        let mut ack = String::new();
        r.read_line(&mut ack)?;
        if !ack.starts_with("OK ") {
            return Err(anyhow!("the guest refused port {port}: {}", ack.trim()));
        }
        let mut reply = String::new();
        r.read_line(&mut reply)?;
        Ok(reply.trim_end().to_string())
    }

    // -- the Firecracker config document -----------------------------------

    /// The document handed to `--config-file`. The boot path inventories this exact value.
    pub fn vm_config(&self, _org: &OrgId, st: &OrgVmState, l: &OrgLayout) -> Value {
        json!({
            "boot-source": {
                "kernel_image_path": self.images_dir().join(&self.cfg.pins.kernel_sha256),
                "boot_args": "console=ttyS0 reboot=k panic=1 pci=off",
            },
            "drives": [
                {
                    "drive_id": "rootfs",
                    "path_on_host": self.images_dir().join(&self.cfg.pins.rootfs_sha256),
                    "is_root_device": true,
                    "is_read_only": true,
                },
                {
                    "drive_id": "data",
                    "path_on_host": l.volume,
                    "is_root_device": false,
                    "is_read_only": false,
                },
                {
                    "drive_id": "config",
                    "path_on_host": l.config_drive,
                    "is_root_device": false,
                    "is_read_only": true,
                },
            ],
            "machine-config": { "vcpu_count": st.limits.vcpus, "mem_size_mib": st.limits.mem_mib },
            "vsock": { "guest_cid": 3, "uds_path": l.vsock },
            "network-interfaces": [],
        })
    }

    // -- the isolation inventory -------------------------------------------

    /// Everything a VMM started from `config` could reach, and every rule the document breaks.
    pub fn inventory_config(&self, org: &OrgId, config: &Value) -> Result<InventoryReport> {
        let l = self.layout(org);
        let st = load_state(&l)?;
        let mut rep = InventoryReport::default();

        match config.as_object() {
            Some(obj) => {
                const LISTED: [&str; 5] = [
                    "boot-source",
                    "drives",
                    "machine-config",
                    "vsock",
                    "network-interfaces",
                ];
                for k in obj.keys().filter(|k| !LISTED.contains(&k.as_str())) {
                    rep.violate(
                        ViolationKind::Unlisted,
                        k,
                        "the profile lists no such config section",
                    );
                }
            }
            None => rep.violate(
                ViolationKind::Unlisted,
                "config",
                "the document is not an object",
            ),
        }

        if config
            .get("network-interfaces")
            .and_then(Value::as_array)
            .is_none_or(|a| !a.is_empty())
        {
            rep.violate(
                ViolationKind::NetworkInterface,
                "network-interfaces",
                "the profile has no guest NIC",
            );
        }

        match config
            .pointer("/boot-source/kernel_image_path")
            .and_then(Value::as_str)
        {
            Some(p) => self.check_image(
                &mut rep,
                "kernel",
                Path::new(p),
                &self.cfg.pins.kernel_sha256,
            ),
            None => rep.violate(ViolationKind::Missing, "kernel", "no kernel_image_path"),
        }

        let (mut seen_rootfs, mut seen_data, mut seen_config) = (false, false, false);
        for d in config
            .get("drives")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = d.get("drive_id").and_then(Value::as_str).unwrap_or("");
            let path = d.get("path_on_host").and_then(Value::as_str).map(Path::new);
            let read_only = d
                .get("is_read_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match (id, path) {
                ("rootfs", Some(p)) => {
                    seen_rootfs = true;
                    if !read_only {
                        rep.violate(
                            ViolationKind::WrongAccess,
                            "rootfs",
                            "the shared approved image must be read-only",
                        );
                    }
                    self.check_image(&mut rep, "rootfs", p, &self.cfg.pins.rootfs_sha256);
                }
                ("data", Some(p)) => {
                    seen_data = true;
                    if read_only {
                        rep.violate(
                            ViolationKind::WrongAccess,
                            "data",
                            "the org volume must be writable",
                        );
                    }
                    self.check_volume(&mut rep, org, &st.canary, &l, p);
                }
                ("config", Some(p)) => {
                    seen_config = true;
                    if !read_only {
                        rep.violate(
                            ViolationKind::WrongAccess,
                            "config",
                            "the identity drive must be read-only",
                        );
                    }
                    self.check_config_drive(&mut rep, org, &st, &l, p);
                }
                (other, _) => rep.violate(
                    ViolationKind::Unlisted,
                    other,
                    "the profile lists only the rootfs, data and config drives",
                ),
            }
        }
        if !seen_rootfs {
            rep.violate(ViolationKind::Missing, "rootfs", "no rootfs drive");
        }
        if !seen_data {
            rep.violate(ViolationKind::Missing, "data", "no data drive");
        }
        if !seen_config {
            rep.violate(ViolationKind::Missing, "config", "no identity drive");
        }

        match config.pointer("/vsock/uds_path").and_then(Value::as_str) {
            Some(p) if Path::new(p) == l.vsock => rep.entries.push(InventoryEntry {
                role: "vsock".into(),
                path: l.vsock.clone(),
            }),
            Some(p) => {
                let kind = self.classify_outside(Path::new(p), &l);
                rep.violate(
                    if kind == ViolationKind::PathOutsideOrg {
                        ViolationKind::VsockPath
                    } else {
                        kind
                    },
                    "vsock",
                    format!("uds_path {p} is not the org's own socket"),
                );
            }
            None => rep.violate(ViolationKind::Missing, "vsock", "no uds_path"),
        }

        let c = &self.cfg.ceilings;
        let vcpus = config
            .pointer("/machine-config/vcpu_count")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        let mem = config
            .pointer("/machine-config/mem_size_mib")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        if vcpus == 0 || vcpus > c.max_vcpus as u64 || mem == 0 || mem > c.max_mem_mib as u64 {
            rep.violate(
                ViolationKind::ResourceCeiling,
                "machine-config",
                format!("vcpus {vcpus}, mem {mem} MiB"),
            );
        }
        Ok(rep)
    }

    /// The identity drive must be this org's own file and must name this org, this generation and
    /// this org's canary. A drive carrying another org's key would let that org's guest talk to
    /// this org's host channel, so it is a violation even when the path is right.
    fn check_config_drive(
        &self,
        rep: &mut InventoryReport,
        org: &OrgId,
        st: &OrgVmState,
        l: &OrgLayout,
        path: &Path,
    ) {
        let Ok(resolved) = fs::canonicalize(path) else {
            rep.violate(
                ViolationKind::Missing,
                "config",
                format!("{} does not exist", path.display()),
            );
            return;
        };
        let own = fs::canonicalize(&l.config_drive).unwrap_or_else(|_| l.config_drive.clone());
        if resolved != own {
            let kind = self.classify_outside(&resolved, l);
            rep.violate(
                kind,
                "config",
                format!("{} is not the org's own identity drive", resolved.display()),
            );
            return;
        }
        match ConfigDrive::read(&resolved) {
            Ok(d)
                if d.org == org.as_str()
                    && d.generation == st.generation
                    && d.canary == st.canary =>
            {
                rep.entries.push(InventoryEntry {
                    role: "config".into(),
                    path: resolved,
                })
            }
            Ok(d) => rep.violate(
                ViolationKind::IdentityMismatch,
                "config",
                format!(
                    "the identity drive names org '{}' generation {}, not this org's",
                    d.org, d.generation
                ),
            ),
            Err(e) => rep.violate(
                ViolationKind::IdentityMismatch,
                "config",
                format!("unreadable identity drive: {e}"),
            ),
        }
    }

    fn check_image(&self, rep: &mut InventoryReport, role: &str, path: &Path, pin: &str) {
        let images = fs::canonicalize(self.images_dir()).unwrap_or_else(|_| self.images_dir());
        let Ok(resolved) = fs::canonicalize(path) else {
            rep.violate(
                ViolationKind::Missing,
                role,
                format!("{} does not exist", path.display()),
            );
            return;
        };
        if resolved.parent() != Some(images.as_path()) {
            rep.violate(
                ViolationKind::ImageNotApproved,
                role,
                format!("{} is outside the approved image store", resolved.display()),
            );
            return;
        }
        let name_ok = resolved.file_name().and_then(|n| n.to_str()) == Some(pin);
        let digest_ok = sha256_file(&resolved).map(|d| d == pin).unwrap_or(false);
        if !(name_ok && digest_ok) {
            rep.violate(
                ViolationKind::ImageNotApproved,
                role,
                format!("{} does not match the pin {pin}", resolved.display()),
            );
            return;
        }
        rep.entries.push(InventoryEntry {
            role: role.to_string(),
            path: resolved,
        });
    }

    fn check_volume(
        &self,
        rep: &mut InventoryReport,
        org: &OrgId,
        canary: &str,
        l: &OrgLayout,
        path: &Path,
    ) {
        let Ok(resolved) = fs::canonicalize(path) else {
            rep.violate(
                ViolationKind::Missing,
                "data",
                format!("{} does not exist", path.display()),
            );
            return;
        };
        let own = fs::canonicalize(&l.volume_dir).unwrap_or_else(|_| l.volume_dir.clone());
        if !resolved.starts_with(&own) {
            let kind = self.classify_outside(&resolved, l);
            rep.violate(
                kind,
                "data",
                format!(
                    "{} resolves outside the org volume directory",
                    resolved.display()
                ),
            );
            return;
        }
        match fs::metadata(&resolved) {
            Ok(m) if m.is_file() => {}
            _ => {
                rep.violate(
                    ViolationKind::NotRegularFile,
                    "data",
                    format!("{} is not a regular file", resolved.display()),
                );
                return;
            }
        }
        match read_volume_header(&resolved) {
            Ok((hdr_org, hdr_canary)) if hdr_org == org.as_str() && hdr_canary == canary => {
                rep.entries.push(InventoryEntry {
                    role: "data".into(),
                    path: resolved,
                });
            }
            Ok((hdr_org, _)) => rep.violate(
                ViolationKind::ForeignCanary,
                "data",
                format!(
                    "the volume header names org '{hdr_org}' or another canary, not this org's"
                ),
            ),
            Err(e) => rep.violate(
                ViolationKind::ForeignCanary,
                "data",
                format!("no readable canary header: {e}"),
            ),
        }
    }

    /// Name the boundary a path outside the org's own directory crosses.
    fn classify_outside(&self, path: &Path, l: &OrgLayout) -> ViolationKind {
        let root = fs::canonicalize(&self.cfg.root).unwrap_or_else(|_| self.cfg.root.clone());
        let host = root.join("host-control.sock");
        let orgs = root.join("orgs");
        if path == self.host_control_sock() || path == host {
            ViolationKind::HostAuthority
        } else if (path.starts_with(&orgs) || path.starts_with(self.cfg.root.join("orgs")))
            && !path.starts_with(&l.org_dir)
            && !path.starts_with(fs::canonicalize(&l.org_dir).unwrap_or_else(|_| l.org_dir.clone()))
        {
            ViolationKind::ForeignOrgPath
        } else {
            ViolationKind::PathOutsideOrg
        }
    }

    /// What a running VMM process holds open. A descriptor on a file or socket under the tier
    /// root that is not this org's own, or that is the host control socket, is a violation.
    /// Only the tier root is policed: this does not claim to bound the VMM's other host access.
    pub fn inventory_process(&self, org: &OrgId, pid: u32) -> Result<InventoryReport> {
        let l = self.layout(org);
        let root = fs::canonicalize(&self.cfg.root).unwrap_or_else(|_| self.cfg.root.clone());
        let own = fs::canonicalize(&l.org_dir).unwrap_or_else(|_| l.org_dir.clone());
        let images = root.join("images");
        let sockets = unix_socket_paths();
        let mut rep = InventoryReport::default();
        for entry in fs::read_dir(format!("/proc/{pid}/fd"))
            .with_context(|| format!("cannot read /proc/{pid}/fd"))?
        {
            let entry = entry?;
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            let t = target.to_string_lossy().to_string();
            let path =
                if let Some(inode) = t.strip_prefix("socket:[").and_then(|s| s.strip_suffix(']')) {
                    match inode.parse::<u64>().ok().and_then(|i| sockets.get(&i)) {
                        Some(p) => PathBuf::from(p),
                        None => continue,
                    }
                } else if t.starts_with('/') {
                    PathBuf::from(t.trim_end_matches(" (deleted)"))
                } else {
                    continue;
                };
            let resolved = fs::canonicalize(&path).unwrap_or(path);
            if !resolved.starts_with(&root) {
                continue;
            }
            let subject = format!("fd {}", entry.file_name().to_string_lossy());
            if resolved.starts_with(&own) || resolved.starts_with(&images) {
                rep.entries.push(InventoryEntry {
                    role: subject,
                    path: resolved,
                });
            } else {
                let kind = self.classify_outside(&resolved, &l);
                rep.violate(
                    kind,
                    &subject,
                    format!("the VMM holds {} open", resolved.display()),
                );
            }
        }
        Ok(rep)
    }
}

// ---------------------------------------------------------------------------
// Process identity helpers
// ---------------------------------------------------------------------------

/// The VMM `--id`: `fastenv-<tier tag>-<org>-g<generation>`, at most 54 characters (Firecracker
/// allows 64). The tag is eight hex characters of the tier root's hash, so two tiers on one uid
/// never share a token.
fn id_token(tag: &str, org: &str, generation: u64) -> String {
    format!("fastenv-{tag}-{org}-g{generation}")
}

/// `(state, start_ticks)` from `/proc/<pid>/stat`, or `None` when the pid does not exist.
fn proc_stat(pid: u32) -> Option<(char, u64)> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 1..];
    let mut f = rest.split_whitespace();
    let state = f.next()?.chars().next()?;
    // Field 22 (starttime) is the 20th field counted from the state, which was field 3.
    let start = f.nth(18)?.parse().ok()?;
    Some((state, start))
}

fn cmdline_args(pid: u32) -> Vec<String> {
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| {
            b.split(|&c| c == 0)
                .map(|a| String::from_utf8_lossy(a).to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn is_alive(id: &VmmIdentity) -> bool {
    matches!(proc_stat(id.pid), Some((s, t)) if s != 'Z' && s != 'X' && t == id.start_ticks)
}

/// The recorded VMM, if it is the same live process: pid, start time and the id token all match.
fn live_identity(st: &OrgVmState, tag: &str) -> Option<VmmIdentity> {
    let id = st.vmm.clone()?;
    reap(id.pid);
    if is_alive(&id)
        && cmdline_args(id.pid)
            .iter()
            .any(|a| *a == id_token(tag, &st.org, st.generation))
    {
        Some(id)
    } else {
        None
    }
}

/// Find a live process of this uid whose argv holds the exact id token.
fn find_by_token(token: &str) -> Option<VmmIdentity> {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    for e in fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if fs::metadata(e.path()).map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        if cmdline_args(pid).iter().any(|a| a == token) {
            if let Some((s, t)) = proc_stat(pid) {
                if s != 'Z' && s != 'X' {
                    return Some(VmmIdentity {
                        pid,
                        start_ticks: t,
                    });
                }
            }
        }
    }
    None
}

fn signal(pid: u32, sig: i32) {
    // SAFETY: kill(2) on a pid whose identity the caller just verified.
    unsafe { libc::kill(pid as i32, sig) };
}

/// Kill a VMM that failed the process inventory right after its own spawn.
fn kill_hard(pid: u32) {
    signal(pid, libc::SIGKILL);
    for _ in 0..80 {
        reap(pid);
        if !matches!(proc_stat(pid), Some((s, _)) if s != 'Z' && s != 'X') {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// Reap the pid if it is our own exited child, so it does not linger as a zombie. Harmless otherwise.
fn reap(pid: u32) {
    let mut status = 0;
    // SAFETY: waitpid with WNOHANG on a pid, with a valid status pointer.
    unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
}

/// inode -> bound path, from `/proc/net/unix`.
fn unix_socket_paths() -> HashMap<u64, String> {
    let mut m = HashMap::new();
    if let Ok(s) = fs::read_to_string("/proc/net/unix") {
        for line in s.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() >= 8 {
                if let Ok(inode) = f[6].parse::<u64>() {
                    m.insert(inode, f[7..].join(" "));
                }
            }
        }
    }
    m
}

// ---------------------------------------------------------------------------
// Files: state, volume header, locks
// ---------------------------------------------------------------------------

const VOLUME_HEADER_BYTES: usize = 4096;

fn volume_header(org: &str, canary: &str) -> Vec<u8> {
    let mut h = format!("FASTENV-ORG-VOLUME v1 org={org} canary={canary}\n").into_bytes();
    h.resize(VOLUME_HEADER_BYTES, 0);
    h
}

/// `(org, canary)` from a volume's first block.
pub fn read_volume_header(path: &Path) -> Result<(String, String)> {
    let mut buf = vec![0u8; VOLUME_HEADER_BYTES];
    File::open(path)?.read_exact(&mut buf)?;
    let line = String::from_utf8_lossy(&buf);
    let line = line.lines().next().unwrap_or("");
    let rest = line
        .strip_prefix("FASTENV-ORG-VOLUME v1 ")
        .ok_or_else(|| anyhow!("not an org volume"))?;
    let org = rest
        .split_whitespace()
        .find_map(|w| w.strip_prefix("org="))
        .ok_or_else(|| anyhow!("no org in header"))?;
    let canary = rest
        .split_whitespace()
        .find_map(|w| w.strip_prefix("canary="))
        .ok_or_else(|| anyhow!("no canary in header"))?;
    Ok((org.to_string(), canary.to_string()))
}

fn load_state(l: &OrgLayout) -> Result<OrgVmState> {
    let f = File::open(&l.state).with_context(|| format!("cannot open {}", l.state.display()))?;
    serde_json::from_reader(f).with_context(|| format!("cannot parse {}", l.state.display()))
}

fn persist_state(l: &OrgLayout, st: &OrgVmState) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(&l.org_dir)?;
    tmp.write_all(serde_json::to_string_pretty(st)?.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&l.state)
        .map_err(|e| anyhow!("cannot persist the state record: {e}"))?;
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

fn mkdir_private(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))
}

fn remove_sockets(l: &OrgLayout) {
    let _ = fs::remove_file(&l.api_sock);
    let _ = fs::remove_file(&l.vsock);
}

/// Serialises lifecycle operations on one org. Held for the length of the call.
fn lock(l: &OrgLayout) -> Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&l.lock)?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(anyhow!(
            "cannot lock {}: {}",
            l.lock.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(f)
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut b = vec![0u8; bytes];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(hex::encode(b))
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

// ---------------------------------------------------------------------------
// The lifecycle trait
// ---------------------------------------------------------------------------

impl crate::placement::OrgVmLifecycle for OrgVmSupervisor {
    type VmHandle = OrgVmState;
    type Error = anyhow::Error;

    /// Refuses before any side effect. Only `PlacementIntent::OrgVm` is this profile; any other
    /// placement is refused, never redirected. The image digest must be the pinned rootfs, and
    /// every host prerequisite the probe reports missing is named.
    fn preflight(
        &self,
        intent: &crate::placement::PlacementIntent,
    ) -> Result<(), Vec<OrgVmPrerequisite>> {
        let crate::placement::PlacementIntent::OrgVm {
            org, image_digest, ..
        } = intent
        else {
            return Err(vec![OrgVmPrerequisite::OperatorConfiguration]);
        };
        let mut missing = (self.cfg.prerequisites)();
        let pinned = hex::decode(&self.cfg.pins.rootfs_sha256).unwrap_or_default();
        if OrgId::new(org).is_err() || pinned.as_slice() != image_digest.as_slice() {
            missing.push(OrgVmPrerequisite::ApprovedGuestImage);
        }
        missing.dedup();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(missing)
        }
    }

    /// Boot the org's VM. `generation` is the generation the caller expects this boot to be, so
    /// a caller holding a stale view is refused instead of silently booting another one.
    fn boot(
        &self,
        intent: &crate::placement::PlacementIntent,
        generation: std::num::NonZeroU64,
    ) -> Result<OrgVmState, anyhow::Error> {
        if let Err(missing) = self.preflight(intent) {
            return Err(OrgVmError::PrerequisitesMissing(missing).into());
        }
        let crate::placement::PlacementIntent::OrgVm { org, .. } = intent else {
            unreachable!("preflight refused every other intent")
        };
        match self.status(org)? {
            OrgVmStatus::NotProvisioned => {
                return Err(OrgVmError::NotProvisioned { org: org.clone() }.into())
            }
            _ => {
                let current = load_state(&self.layout(&OrgId::new(org)?))?.generation;
                if current + 1 != generation.get() {
                    return Err(OrgVmError::StaleGeneration {
                        expected: generation.get(),
                        current,
                    }
                    .into());
                }
            }
        }
        OrgVmSupervisor::boot(self, org)
    }

    fn adopt(&self, org: &str) -> Result<Option<OrgVmState>, anyhow::Error> {
        OrgVmSupervisor::adopt(self, org)
    }

    /// Stop the handle's generation, then clean. A stale handle is refused by the fence.
    fn stop_and_clean(&self, vm: OrgVmState) -> Result<(), anyhow::Error> {
        self.stop(&vm.org, vm.generation)?;
        self.cleanup(&vm.org)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_keys_are_strict_slugs() {
        for ok in ["a", "acme", "org-1", "a1-b2"] {
            assert!(OrgId::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-a",
            "a-",
            "A",
            "a_b",
            "a/b",
            "..",
            "a b",
            &"x".repeat(25),
        ] {
            assert!(OrgId::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_volume_header_round_trips_and_a_plain_file_is_not_a_volume() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("v");
        fs::write(&p, volume_header("acme", "abc123")).unwrap();
        assert_eq!(
            read_volume_header(&p).unwrap(),
            ("acme".into(), "abc123".into())
        );
        let q = d.path().join("plain");
        fs::write(&q, vec![7u8; VOLUME_HEADER_BYTES]).unwrap();
        assert!(read_volume_header(&q).is_err());
    }

    #[test]
    fn proc_stat_reports_this_process_as_alive_with_a_start_time() {
        let (state, ticks) = proc_stat(std::process::id()).expect("own stat");
        assert!(state != 'Z');
        assert!(ticks > 0);
        assert!(proc_stat(u32::MAX - 1).is_none());
    }

    #[test]
    fn host_classification_names_each_missing_prerequisite_and_what_is_not_required() {
        let checks = classify_host(Path::new("/nonexistent/firecracker"));
        let by = |n: &str| checks.iter().find(|c| c.name == n).unwrap().state.clone();
        assert!(matches!(
            by("firecracker_binary"),
            HostCheckState::Missing(_)
        ));
        assert!(matches!(by("dev_net_tun"), HostCheckState::NotRequired(_)));
        assert!(matches!(
            by("dev_vhost_vsock"),
            HostCheckState::NotRequired(_)
        ));
        assert!(matches!(by("jailer_root"), HostCheckState::NotRequired(_)));
        let missing = missing_prerequisites(&checks);
        assert!(missing.contains(&OrgVmPrerequisite::OperatorConfiguration));
        // The KVM verdict must match what an open of /dev/kvm actually does on this host.
        let can_open = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .is_ok();
        assert_eq!(missing.contains(&OrgVmPrerequisite::Kvm), !can_open);
        eprintln!("org_vm host classification (this host): {checks:#?}");
    }
}
