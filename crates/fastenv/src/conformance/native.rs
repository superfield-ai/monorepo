//! The `Native` conformance provider (feature `fastenv-native-conformance-provider`).
//!
//! [`NativeHarness`] is a [`Harness`] whose backend is the version 1 wire client ([`WireBackend`])
//! connected to a real throwaway server ([`ThrowawayServer`]) over its own unix socket. The catalog
//! runner ([`super::run_profile`]) runs against it unchanged: a case with a body runs against the real
//! server and reports what the server did, and a case with no body is `not covered` with its owner.
//!
//! Where the grant evidence comes from. The subject is `Native` with `grant` evidence only because a
//! [`GrantEvidence`] receipt was observed from the fastenv-ns the server launches jobs with: its
//! features, that it is static, its own `probe` making a user and mount namespace on this host, its
//! SHA-256, the boot and the kernel. [`admit`] is the check a consumer runs on a `Native` report: it
//! refuses a subject offered with no receipt, a receipt that does not re-verify against the launcher
//! it names on this boot, and a receipt from another host or user. A hand-built `Native` subject, the
//! kind every earlier run used, is refused there by name.
//!
//! What is not under test. The harness is the host controller. It enrolls itself and issues itself a
//! token covering each request it sends ([`crate::socket_grant::grant_covering`]), so a case sees the
//! backend's decision and never a refusal caused only by the harness's own token. The gate's
//! authorization of other principals is the catalog row `authorization-enrolled-principals`.
//!
//! Faults (feature `fastenv-native-fault-control-restartable-server`). [`NativeHarness::start`] injects
//! none, so a case that needs a fault is `not covered`, never passed. [`NativeHarness::start_with_faults`]
//! serves [`FaultControl`] against the same real server: a death is the journal's own crash or torn
//! write inside the server ([`crate::journal::FaultHook`]), a restart stops that server as a daemon
//! death and opens a new one on the same root ([`ThrowawayServer::restart`]), a lost reply is the
//! harness dropping the server's answer after it was journaled, and a lower retention restarts the
//! server with it. The effect counted is each job launch at the launcher boundary, by the request in
//! flight: the harness is the server's only client and sends one request at a time. The server serves
//! no `exec`, so an `exec` request launches nothing and counts none.
//!
//! Evidence tier. A developer-host run is `grant` evidence from an unprotected runner: the subject
//! is never `protected`, so [`super::Report`] never claims grant proof from it. Canonical documents:
//! `docs/technical/runtime-architecture/11-testing.md` and "A throwaway server for tests" in
//! `crates/fastenv/docs/service-seam.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock, Weak};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    EvidenceTier, FaultControl, Harness, HostInfo, ProviderKind, Report, Subject, VolumeControl,
    Workload,
};
use crate::backend::{
    Backend, BackendError, Capabilities, Cursor, Envelope, EventStream, IncarnationId, LogCursor,
    LogStream, Operation, RequestId, Scope, SessionId, Snapshot, StreamDialer, StreamTransport,
    Transport, TransportError, UnixStreamDialer, UnixTransport, WireBackend, PROTOCOL_VERSION,
};
use crate::journal::{Fault, FaultHook, Point};
use crate::launcher::barrier::{Held, HoldLauncher, JobDelivery, JobMounts};
use crate::quota::admission::DiskGuarantee;
use crate::quota::volume::{Access, JournalLiveness, NewVolume, Retain, Volumes};
use crate::socket_grant::{grant_covering, Grant};
use crate::throwaway::{self, Hooks, ThrowawayServer};
use crate::wire_server::Server;

/// The provider name a native subject carries.
pub const PROVIDER: &str = "fastenv-native-throwaway";

/// The host controller principal the harness enrolls as.
const PRINCIPAL: &str = "native-conformance";

// ---- the grant evidence -------------------------------------------------------------------------

/// What was observed of the fastenv-ns a native run launched its jobs with. It backs the subject's
/// `grant` evidence and is re-verified by [`admit`]. A receipt read from a file is only a claim until
/// [`GrantEvidence::verify`] has observed the same launcher again on the same boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantEvidence {
    /// The launcher path, exactly as the server was given it.
    pub launcher: PathBuf,
    /// `sha256:<hex>` of the launcher file.
    pub launcher_sha256: String,
    /// What the launcher's `features` listed.
    pub features: Vec<String>,
    /// The launcher's own `probe` reply. Only `ok` is ever recorded.
    pub probe: String,
    pub boot_id: String,
    pub kernel: String,
    pub uid: u32,
}

impl GrantEvidence {
    /// Observe `launcher`: its features, that it is static, its probe on this host, its digest.
    /// Every step that does not hold refuses by name; nothing is assumed.
    pub fn observe(launcher: &Path) -> Result<GrantEvidence, NativeRefusal> {
        let features = throwaway::check_features(launcher).map_err(NativeRefusal::Launcher)?;
        match throwaway::has_interpreter(launcher) {
            Ok(false) => {}
            Ok(true) => {
                return Err(NativeRefusal::Launcher(throwaway::Refusal::Dynamic(
                    launcher.to_path_buf(),
                )))
            }
            Err(e) => {
                return Err(NativeRefusal::Launcher(
                    throwaway::Refusal::LauncherUnreadable {
                        path: launcher.to_path_buf(),
                        why: e.to_string(),
                    },
                ))
            }
        }
        let out = Command::new(launcher)
            .arg("probe")
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                NativeRefusal::Launcher(throwaway::Refusal::LauncherUnreadable {
                    path: launcher.to_path_buf(),
                    why: format!("probe: {e}"),
                })
            })?;
        let line = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        match crate::ns::parse_probe_line(&line) {
            Some(Ok(())) => {}
            Some(Err((step, e))) => {
                return Err(NativeRefusal::ProbeRefused {
                    path: launcher.to_path_buf(),
                    reply: format!("{}: {}", step.name(), crate::ns::errno_name(e)),
                })
            }
            None => {
                return Err(NativeRefusal::ProbeRefused {
                    path: launcher.to_path_buf(),
                    reply: format!("unparsed reply {line:?}"),
                })
            }
        }
        let bytes = std::fs::read(launcher).map_err(|e| {
            NativeRefusal::Launcher(throwaway::Refusal::LauncherUnreadable {
                path: launcher.to_path_buf(),
                why: e.to_string(),
            })
        })?;
        let boot_id = crate::launcher::barrier::host_boot_id()
            .map_err(|e| NativeRefusal::Host(format!("boot id: {e}")))?;
        Ok(GrantEvidence {
            launcher: launcher.to_path_buf(),
            launcher_sha256: format!("sha256:{}", hex(&Sha256::digest(&bytes))),
            features,
            probe: line,
            boot_id,
            kernel: kernel(),
            // SAFETY: geteuid cannot fail.
            uid: unsafe { libc::geteuid() },
        })
    }

    /// Observe the launcher this receipt names again and refuse every field that differs. An empty
    /// list means the receipt describes the launcher on this host now; it is not grant proof.
    pub fn verify(&self) -> Vec<NativeRefusal> {
        let now = match GrantEvidence::observe(&self.launcher) {
            Ok(n) => n,
            Err(e) => return vec![e],
        };
        let mut out = Vec::new();
        let mut differs = |field: &'static str, receipt: String, observed: String| {
            if receipt != observed {
                out.push(NativeRefusal::ReceiptDiffers {
                    field,
                    receipt,
                    observed,
                });
            }
        };
        differs(
            "launcher_sha256",
            self.launcher_sha256.clone(),
            now.launcher_sha256,
        );
        differs("features", self.features.join(" "), now.features.join(" "));
        differs("probe", self.probe.clone(), now.probe);
        differs("boot_id", self.boot_id.clone(), now.boot_id);
        differs("kernel", self.kernel.clone(), now.kernel);
        differs("uid", self.uid.to_string(), now.uid.to_string());
        out
    }
}

fn kernel() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_owned())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---- refusals -----------------------------------------------------------------------------------

/// Why a native harness did not start, or why a report is not admitted as native grant evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeRefusal {
    /// The throwaway server did not start.
    Server(throwaway::Refusal),
    /// The launcher is missing, unreadable, lacks a feature, or is dynamic.
    Launcher(throwaway::Refusal),
    /// The launcher's own probe could not make a user and mount namespace here.
    ProbeRefused { path: PathBuf, reply: String },
    /// The host could not be read.
    Host(String),
    /// The wire client could not connect or negotiate.
    Connect(String),
    /// The subject is not of kind `Native`.
    NotNative { kind: ProviderKind },
    /// The subject names another provider.
    WrongProvider { provider: String },
    /// The subject claims less, or other, than grant evidence.
    NotGrantEvidence {
        evidence: EvidenceTier,
        label: String,
    },
    /// A `Native` subject offered with no fastenv-ns receipt: a synthetic record.
    NoLauncherEvidence,
    /// The receipt does not match what the launcher it names shows now.
    ReceiptDiffers {
        field: &'static str,
        receipt: String,
        observed: String,
    },
    /// The subject's host is not the receipt's host.
    SubjectDiffers {
        field: &'static str,
        subject: String,
        receipt: String,
    },
}

impl NativeRefusal {
    /// The short name a test prints and asserts on.
    pub fn name(&self) -> &'static str {
        match self {
            NativeRefusal::Server(_) => "server",
            NativeRefusal::Launcher(_) => "launcher",
            NativeRefusal::ProbeRefused { .. } => "probe-refused",
            NativeRefusal::Host(_) => "host",
            NativeRefusal::Connect(_) => "connect",
            NativeRefusal::NotNative { .. } => "not-native",
            NativeRefusal::WrongProvider { .. } => "wrong-provider",
            NativeRefusal::NotGrantEvidence { .. } => "not-grant-evidence",
            NativeRefusal::NoLauncherEvidence => "no-launcher-evidence",
            NativeRefusal::ReceiptDiffers { .. } => "receipt-differs",
            NativeRefusal::SubjectDiffers { .. } => "subject-differs",
        }
    }
}

impl fmt::Display for NativeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "native conformance refused ({}): ", self.name())?;
        match self {
            NativeRefusal::Server(r) | NativeRefusal::Launcher(r) => write!(f, "{r}"),
            NativeRefusal::ProbeRefused { path, reply } => {
                write!(f, "{} probe: {reply}", path.display())
            }
            NativeRefusal::Host(why) | NativeRefusal::Connect(why) => f.write_str(why),
            NativeRefusal::NotNative { kind } => write!(f, "the subject is {kind:?}, not Native"),
            NativeRefusal::WrongProvider { provider } => {
                write!(
                    f,
                    "the subject names provider {provider:?}, not {PROVIDER:?}"
                )
            }
            NativeRefusal::NotGrantEvidence { evidence, label } => write!(
                f,
                "the subject records {evidence:?} evidence labeled {label:?}, not grant"
            ),
            NativeRefusal::NoLauncherEvidence => f.write_str(
                "a Native subject offered with no fastenv-ns receipt is a synthetic record",
            ),
            NativeRefusal::ReceiptDiffers {
                field,
                receipt,
                observed,
            } => write!(
                f,
                "the receipt's {field} is {receipt:?} but the launcher shows {observed:?}"
            ),
            NativeRefusal::SubjectDiffers {
                field,
                subject,
                receipt,
            } => write!(
                f,
                "the subject's {field} is {subject:?} but the receipt's is {receipt:?}"
            ),
        }
    }
}

impl std::error::Error for NativeRefusal {}

/// Every reason `report` is not admitted as native grant evidence backed by `evidence`. An empty
/// list means the subject is a `Native` run whose receipt re-verified on this host now. It is never
/// grant proof by itself: that is [`super::Claims::grant_proof`], which needs a protected runner.
pub fn admit(report: &Report, evidence: Option<&GrantEvidence>) -> Vec<NativeRefusal> {
    let s = &report.subject;
    let mut out = Vec::new();
    if s.kind != ProviderKind::Native {
        out.push(NativeRefusal::NotNative { kind: s.kind });
    }
    if s.provider != PROVIDER {
        out.push(NativeRefusal::WrongProvider {
            provider: s.provider.clone(),
        });
    }
    if s.evidence != EvidenceTier::Grant || s.tier_label != "grant" {
        out.push(NativeRefusal::NotGrantEvidence {
            evidence: s.evidence,
            label: s.tier_label.clone(),
        });
    }
    let Some(e) = evidence else {
        out.push(NativeRefusal::NoLauncherEvidence);
        return out;
    };
    out.extend(e.verify());
    if s.host.kernel != e.kernel {
        out.push(NativeRefusal::SubjectDiffers {
            field: "kernel",
            subject: s.host.kernel.clone(),
            receipt: e.kernel.clone(),
        });
    }
    if s.host.uid != e.uid {
        out.push(NativeRefusal::SubjectDiffers {
            field: "uid",
            subject: s.host.uid.to_string(),
            receipt: e.uid.to_string(),
        });
    }
    out
}

// ---- the token mint -----------------------------------------------------------------------------

/// Issues the harness a token covering each line it sends, from the server's own authority. The grant
/// only grows, so a later `logs` line, which names an incarnation and not a scope, is covered by the
/// scope its `create` already added.
///
/// It holds the server weakly: a restart must be able to release the old server and its journal lock.
struct Mint {
    server: Mutex<Weak<Server>>,
    held: Mutex<(Grant, String)>,
}

impl Mint {
    /// Start again from `token` for `grant`, issued by `server`, after a restart.
    fn reset(&self, server: &Arc<Server>, grant: Grant, token: String) {
        *self.server.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(server);
        *self.held.lock().unwrap_or_else(|p| p.into_inner()) = (grant, token);
    }

    fn token_for(&self, line: &Value) -> String {
        let Some(server) = self
            .server
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .upgrade()
        else {
            // The server is gone: the line is refused or fails with the token it has.
            return self
                .held
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .1
                .clone();
        };
        let mut held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        // A line the gate refuses by its shape keeps the current token: the gate's refusal is the
        // backend's answer and the case reads it.
        let Ok(need) = grant_covering(line) else {
            return held.1.clone();
        };
        if need.within(&held.0) {
            return held.1.clone();
        }
        let mut g = held.0.clone();
        g.ops.extend(need.ops);
        g.deployments.extend(need.deployments);
        g.services.extend(need.services);
        g.images.extend(need.images);
        g.endpoints.extend(need.endpoints);
        g.mounts.extend(need.mounts);
        g.tiers.extend(need.tiers);
        g.profiles.extend(need.profiles);
        for (k, v) in need.ceilings {
            let c = g.ceilings.entry(k).or_insert(v);
            *c = (*c).max(v);
        }
        match server
            .authority()
            .issue_root(PRINCIPAL, PRINCIPAL, g.clone(), None, None)
        {
            Ok(issued) => {
                *held = (g, issued.token.expose().to_owned());
                held.1.clone()
            }
            // The gate then refuses the line with the token it has, and the case reads that.
            Err(_) => held.1.clone(),
        }
    }

    /// `line` with its token replaced by one covering it. A line that is not a JSON object with a
    /// token is sent as it is.
    fn retoken(&self, line: &str) -> String {
        let Ok(Value::Object(mut o)) = serde_json::from_str::<Value>(line) else {
            return line.to_owned();
        };
        if o.remove("token").is_none() {
            return line.to_owned();
        }
        let tok = self.token_for(&Value::Object(o.clone()));
        o.insert("token".into(), Value::String(tok));
        Value::Object(o).to_string()
    }
}

struct Issuing {
    inner: UnixTransport,
    mint: Arc<Mint>,
}

impl Transport for Issuing {
    fn exchange(&mut self, line: &str) -> Result<String, TransportError> {
        let line = self.mint.retoken(line);
        self.inner.exchange(&line)
    }
}

struct IssuingDialer {
    inner: UnixStreamDialer,
    mint: Arc<Mint>,
}

impl StreamDialer for IssuingDialer {
    fn dial(&self, request: &str) -> Result<(String, Box<dyn StreamTransport>), TransportError> {
        self.inner.dial(&self.mint.retoken(request))
    }
}

// ---- the harness --------------------------------------------------------------------------------

/// What a native harness needs.
#[derive(Debug, Clone)]
pub struct NativeOptions {
    /// The throwaway server: the launcher, a short parent directory, the operator integrations.
    pub server: throwaway::Options,
    /// The image and commands the cases start. The default names an image no server holds, so the
    /// cases that start a service report what the server says about it.
    pub workload: Workload,
}

/// The `Native` conformance provider. Field order is drop order: the client closes before the
/// server is torn down.
pub struct NativeHarness {
    /// The wire client. `None` only while a restart has no server to connect to.
    client: RwLock<Option<WireBackend<Issuing>>>,
    mint: Arc<Mint>,
    evidence: GrantEvidence,
    workload: Workload,
    host: HostInfo,
    faults: Option<NativeFaults>,
    server: ThrowawayServer,
}

// ---- fault control ------------------------------------------------------------------------------

#[derive(Default)]
struct Plan {
    die: Option<(String, Point, Fault)>,
    lose_reply: bool,
}

/// Job launches, by the request in flight when each happened.
#[derive(Default)]
struct Launches {
    current: Mutex<Option<String>>,
    counts: Mutex<BTreeMap<String, usize>>,
}

impl Launches {
    fn launched(&self) {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(r) = current {
            *self
                .counts
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(r)
                .or_default() += 1;
        }
    }
}

/// The server's launcher, counting each job it starts against the request in flight. Every method
/// is the inner launcher's own, so nothing the server decides from the launcher changes.
struct CountingLauncher {
    inner: Arc<dyn HoldLauncher>,
    launches: Arc<Launches>,
}

impl CountingLauncher {
    fn count(&self, held: io::Result<Held>) -> io::Result<Held> {
        if held.is_ok() {
            self.launches.launched();
        }
        held
    }
}

impl HoldLauncher for CountingLauncher {
    fn name(&self) -> String {
        self.inner.name()
    }
    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        self.inner.sentinel(tag)
    }
    fn prepare(&self, argv: &[String], barrier: OwnedFd) -> io::Result<Held> {
        self.count(self.inner.prepare(argv, barrier))
    }
    fn prepare_relayed(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &crate::relay::AgentSpec,
    ) -> io::Result<Held> {
        self.count(self.inner.prepare_relayed(argv, barrier, job_ends, agent))
    }
    fn mounts_job_root_and_volumes(&self) -> bool {
        self.inner.mounts_job_root_and_volumes()
    }
    fn prepare_mounted(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &crate::relay::AgentSpec,
        mounts: &JobMounts,
    ) -> io::Result<Held> {
        self.count(
            self.inner
                .prepare_mounted(argv, barrier, job_ends, agent, mounts),
        )
    }
    fn delivers_env(&self) -> bool {
        self.inner.delivers_env()
    }
    fn delivers_files(&self) -> bool {
        self.inner.delivers_files()
    }
    fn prepare_delivered(
        &self,
        argv: &[String],
        barrier: OwnedFd,
        job_ends: Vec<OwnedFd>,
        agent: &crate::relay::AgentSpec,
        mounts: &JobMounts,
        delivery: &JobDelivery,
    ) -> io::Result<Held> {
        self.count(
            self.inner
                .prepare_delivered(argv, barrier, job_ends, agent, mounts, delivery),
        )
    }
}

/// What a harness started with faults holds.
struct NativeFaults {
    plan: Arc<Mutex<Plan>>,
    max_events: Mutex<usize>,
    launches: Arc<Launches>,
}

impl NativeFaults {
    fn new() -> NativeFaults {
        NativeFaults {
            plan: Arc::default(),
            max_events: Mutex::new(crate::journal::DEFAULT_MAX_EVENTS),
            launches: Arc::default(),
        }
    }

    /// The hooks the server opens with: the plan's journal fault, this retention, the counting
    /// launcher.
    fn hooks(&self) -> Hooks {
        let plan = Arc::clone(&self.plan);
        let fault: FaultHook = Arc::new(move |kind, point, _attempt| {
            let mut p = plan.lock().unwrap_or_else(|p| p.into_inner());
            match &p.die {
                Some((k, pt, f)) if k == kind && *pt == point => {
                    let f = *f;
                    p.die = None;
                    f
                }
                _ => Fault::None,
            }
        });
        let launches = Arc::clone(&self.launches);
        Hooks {
            journal_fault: Some(fault),
            max_events: Some(*self.max_events.lock().unwrap_or_else(|p| p.into_inner())),
            wrap_launcher: Some(Arc::new(move |inner| {
                Arc::new(CountingLauncher {
                    inner,
                    launches: Arc::clone(&launches),
                }) as Arc<dyn HoldLauncher>
            })),
        }
    }
}

impl fmt::Debug for NativeHarness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeHarness")
            .field("server", &self.server)
            .field("evidence", &self.evidence)
            .finish_non_exhaustive()
    }
}

impl NativeHarness {
    /// Start a throwaway server, observe its launcher's grant evidence, enroll this process as the
    /// host controller and connect the version 1 wire client to the server's socket. No fault is
    /// injected: a case that needs one is `not covered`.
    pub fn start(opts: &NativeOptions) -> Result<NativeHarness, NativeRefusal> {
        Self::build(opts, None)
    }

    /// The same, serving [`FaultControl`] against the real server (this module's header says how).
    pub fn start_with_faults(opts: &NativeOptions) -> Result<NativeHarness, NativeRefusal> {
        Self::build(opts, Some(NativeFaults::new()))
    }

    fn build(
        opts: &NativeOptions,
        faults: Option<NativeFaults>,
    ) -> Result<NativeHarness, NativeRefusal> {
        let hooks = faults.as_ref().map(NativeFaults::hooks).unwrap_or_default();
        let server =
            ThrowawayServer::start_with(&opts.server, &hooks).map_err(NativeRefusal::Server)?;
        let evidence = GrantEvidence::observe(server.launcher())?;
        let mint = Arc::new(Mint {
            server: Mutex::new(Weak::new()),
            held: Mutex::new((Grant::default(), String::new())),
        });
        let client = connect(&server, &mint)?;
        Ok(NativeHarness {
            client: RwLock::new(Some(client)),
            mint,
            evidence,
            workload: opts.workload.clone(),
            host: HostInfo::observe(),
            faults,
            server,
        })
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&WireBackend<Issuing>) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        let client = self.client.read().unwrap_or_else(|p| p.into_inner());
        let b = client.as_ref().ok_or_else(|| {
            BackendError::Backend("the server is down: the last restart did not open it".into())
        })?;
        f(b)
    }

    /// The receipt the subject's grant evidence rests on.
    pub fn evidence(&self) -> &GrantEvidence {
        &self.evidence
    }

    /// The server under test.
    pub fn server(&self) -> &ThrowawayServer {
        &self.server
    }

    /// Run the cases `profile` requires, through the catalog runner, and keep the receipt with it.
    pub fn run(&self, profile: &str) -> NativeRun {
        NativeRun {
            report: super::run_profile(self, profile),
            evidence: self.evidence.clone(),
        }
    }
}

impl Harness for NativeHarness {
    fn subject(&self) -> Subject {
        let backend_version = self.capabilities().map(|c| c.backend_version).unwrap_or(0);
        Subject {
            provider: PROVIDER.to_owned(),
            kind: ProviderKind::Native,
            tier_label: "grant".to_owned(),
            evidence: EvidenceTier::Grant,
            backend_version,
            // A protected runner's receipt is the release record's (`release.rs`), never this run's.
            protected: false,
            host: self.host.clone(),
        }
    }

    fn backend(&self) -> &dyn Backend {
        self
    }

    fn faults(&self) -> Option<&dyn FaultControl> {
        self.faults.as_ref().map(|_| self as &dyn FaultControl)
    }

    fn method(&self) -> Vec<String> {
        let mut m = vec![
            format!(
                "native provider: version 1 wire client over the throwaway server's socket {}",
                self.server.socket().display()
            ),
            format!(
                "grant evidence: fastenv-ns {} ({}), probe {}, features {}",
                self.evidence.launcher.display(),
                self.evidence.launcher_sha256,
                self.evidence.probe,
                self.evidence.features.join(" ")
            ),
            "authorization: the harness is the enrolled host controller and issues itself a token covering each request; the gate's authorization of other principals is not under test".to_owned(),
            "runner: developer host, not protected; advisory".to_owned(),
        ];
        m.insert(3, match self.faults {
            None => "faults: none injected; cases that need a fault or an effect count are not covered".to_owned(),
            Some(_) => "faults: the journal's own crash and torn-write faults inside the server, then a restart that stops the server as a daemon death and opens a new one on the same root; a lost reply is the harness dropping the server's journaled answer; the effect counted is each job launch at the launcher boundary, by the request in flight; the server serves no exec, so an exec request launches nothing".to_owned(),
        });
        if self.operator_volumes().is_some() {
            m.push("volumes: the harness provisions each volume as the operator and reads the server's own fence record; a contending writer is presented to the server's volume store with its journal as the liveness proof".to_owned());
        }
        m
    }

    fn workload(&self) -> Workload {
        self.workload.clone()
    }

    fn volumes(&self) -> Option<&dyn VolumeControl> {
        self.operator_volumes().map(|_| self as &dyn VolumeControl)
    }
}

impl NativeHarness {
    /// The server's operator volumes, when it was started with the volumes integration.
    fn operator_volumes(&self) -> Option<Arc<Volumes>> {
        self.server.server().config().volumes.clone()
    }

    fn served_volumes(&self) -> Result<Arc<Volumes>, String> {
        self.operator_volumes()
            .ok_or_else(|| "the server under test serves no volumes integration".to_owned())
    }
}

fn scope_key(scope: &Scope) -> String {
    format!(
        "{}/{}",
        scope.deployment_id.as_str(),
        scope.service_id.as_str()
    )
}

/// The operator's side of the server's volumes (`wire_server::Config::volumes`). Provisioning is the
/// operator's step, and the fence record read back is the server's own. The contender is presented to the
/// same store, with the server's journal as the liveness proof, as a racing prepare would be.
impl VolumeControl for NativeHarness {
    fn provision(&self, scope: &Scope) -> Result<String, String> {
        let vols = self.served_volumes()?;
        let id = format!(
            "conformance-{}",
            &crate::journal::fresh_uuid().map_err(|e| e.to_string())?[..8]
        );
        let server = self.server.server();
        let cfg = server.config();
        vols.create(
            NewVolume {
                id: id.clone(),
                owner: PRINCIPAL.to_owned(),
                scope: scope_key(scope),
                byte_budget: 1 << 20,
                inode_budget: 1000,
                retain: Retain::Retain,
                shared_readonly: false,
                guarantee: DiskGuarantee::Observed,
            },
            server.ledger(),
            &cfg.grant_node,
            cfg.storage,
        )
        .map_err(|e| e.refusal().to_string())?;
        Ok(id)
    }

    fn writers(&self, name: &str) -> Result<(u64, Vec<String>), String> {
        let rec = self
            .served_volumes()?
            .get(name)
            .ok_or_else(|| format!("unknown-volume: {name}"))?;
        let writers = rec
            .attachments
            .iter()
            .filter(|a| a.access == Access::ExclusiveWrite)
            .map(|a| a.incarnation.clone())
            .collect();
        Ok((rec.generation, writers))
    }

    fn contend(&self, name: &str, scope: &Scope) -> Result<(), String> {
        let vols = self.served_volumes()?;
        let rec = vols
            .get(name)
            .ok_or_else(|| format!("unknown-volume: {name}"))?;
        let contender = crate::journal::fresh_uuid().map_err(|e| e.to_string())?;
        let server = self.server.server();
        vols.attach(
            PRINCIPAL,
            &scope_key(scope),
            name,
            &contender,
            Access::ExclusiveWrite,
            rec.generation,
            &JournalLiveness(server.journal()),
        )
        .map(|_| ())
        .map_err(|e| e.refusal().to_string())
    }
}

/// Enroll this process as the host controller of the server now open and connect the wire client to
/// its socket, with `mint` issuing from that server.
fn connect(
    server: &ThrowawayServer,
    mint: &Arc<Mint>,
) -> Result<WireBackend<Issuing>, NativeRefusal> {
    let hello = Grant {
        ops: ["capabilities".to_owned()].into_iter().collect(),
        ..Grant::default()
    };
    let token = server
        .enroll_self(PRINCIPAL, &hello)
        .map_err(NativeRefusal::Server)?;
    mint.reset(&server.server(), hello, token.clone());
    let inner = UnixTransport::connect(server.socket())
        .map_err(|e| NativeRefusal::Connect(format!("{}: {e}", server.socket().display())))?;
    let backend = WireBackend::connect_with_token(
        Issuing {
            inner,
            mint: Arc::clone(mint),
        },
        &[PROTOCOL_VERSION],
        &token,
    )
    .map_err(|e: BackendError| NativeRefusal::Connect(e.to_string()))?
    .with_stream_dialer(Arc::new(IssuingDialer {
        inner: UnixStreamDialer::new(server.socket()),
        mint: Arc::clone(mint),
    }));
    Ok(backend)
}

/// The wire client, with the request in flight marked for the launch count and a planned lost reply
/// dropped after the server answered.
impl Backend for NativeHarness {
    fn capabilities(&self) -> Result<Capabilities, BackendError> {
        self.with(|b| b.capabilities())
    }

    fn submit(&self, env: &Envelope) -> Result<Operation, BackendError> {
        let Some(f) = &self.faults else {
            return self.with(|b| b.submit(env));
        };
        *f.launches.current.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(env.request.to_string());
        let op = self.with(|b| b.submit(env));
        *f.launches.current.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let op = op?;
        if std::mem::take(&mut f.plan.lock().unwrap_or_else(|p| p.into_inner()).lose_reply) {
            return Err(BackendError::Backend("the reply was lost".into()));
        }
        Ok(op)
    }

    fn operation(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Operation, BackendError> {
        self.with(|b| b.operation(session, request))
    }

    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError> {
        self.with(|b| b.snapshot(scope))
    }

    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError> {
        self.with(|b| b.events(scope, after))
    }

    fn logs(&self, inc: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError> {
        self.with(|b| b.logs(inc, from))
    }
}

impl NativeHarness {
    fn faulting(&self) -> &NativeFaults {
        self.faults
            .as_ref()
            .expect("fault control is served only by a harness started with faults")
    }
}

impl FaultControl for NativeHarness {
    fn effects(&self, request: &RequestId) -> usize {
        self.faulting()
            .launches
            .counts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(request.as_str())
            .copied()
            .unwrap_or(0)
    }

    fn lose_next_reply(&self) {
        self.faulting()
            .plan
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .lose_reply = true;
    }

    fn die_at(&self, record_kind: &str, point: Point, fault: Fault) {
        self.faulting()
            .plan
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .die = Some((record_kind.to_owned(), point, fault));
    }

    fn restart(&self) -> Result<Vec<RequestId>, String> {
        let f = self.faulting();
        {
            let mut p = f.plan.lock().unwrap_or_else(|p| p.into_inner());
            p.die = None;
            p.lose_reply = false;
        }
        let mut client = self.client.write().unwrap_or_else(|p| p.into_inner());
        // The client's connection closes first, as a client of a dead daemon sees.
        *client = None;
        let view = self.server.restart(&f.hooks()).map_err(|e| e.to_string())?;
        *client = Some(connect(&self.server, &self.mint).map_err(|e| e.to_string())?);
        Ok(view.interrupted)
    }

    fn limit_event_retention(&self, max_events: usize) -> Result<(), String> {
        *self
            .faulting()
            .max_events
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = max_events;
        self.restart().map(|_| ())
    }
}

/// A native run: the report and the receipt its grant evidence rests on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeRun {
    pub report: Report,
    pub evidence: GrantEvidence,
}

impl NativeRun {
    /// Every reason this run is not admitted: the report's own overclaims are
    /// [`Report::validate`]'s; these are the native subject's.
    pub fn refusals(&self) -> Vec<NativeRefusal> {
        admit(&self.report, Some(&self.evidence))
    }

    /// Write the run as JSON to `<dir>/<provider>-<profile>.native.json`.
    pub fn write_to(&self, dir: &Path) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!(
            "{}-{}.native.json",
            self.report.subject.provider, self.report.profile
        ));
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(&path, json)?;
        Ok(path)
    }
}
