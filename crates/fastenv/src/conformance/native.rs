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
//! flight: the harness is the server's only client and sends one request at a time. An `exec` is a
//! launch through the same launcher (`fastenv-native-server-exec`), so each command an `exec` runs
//! counts once against its request.
//!
//! Evidence tier. A developer-host run is `grant` evidence from an unprotected runner: the subject
//! is never `protected`, so [`super::Report`] never claims grant proof from it. Canonical documents:
//! `docs/technical/runtime-architecture/11-testing.md` and "A throwaway server for tests" in
//! `crates/fastenv/docs/service-seam.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::cases_identity::REPOSITORY;
use super::cases_identity::{IdentityControl, PrincipalClient};
use super::registry_stand_in::{
    job_root_layer_with, python_module_files, RegistryStandIn,
    POLICY_REVISION as STAND_IN_POLICY_REVISION,
};
use super::{
    EvidenceTier, FaultControl, Harness, HostInfo, IngressControl, NetworkControl, ProviderKind,
    Report, Subject, VolumeControl, Workload,
};
use crate::backend::{
    Backend, BackendError, Capabilities, Cursor, Envelope, EventStream, ImageRef, IncarnationId,
    LogCursor, LogStream, Operation, RequestId, Scope, SessionId, Snapshot, StreamDialer,
    StreamTransport, Transport, TransportError, UnixStreamDialer, UnixTransport, WireBackend,
    PROTOCOL_VERSION,
};
use crate::journal::{Fault, FaultHook, Point};
use crate::launcher::barrier::{Held, HoldLauncher, JobDelivery, JobMounts};
use crate::quota::admission::DiskGuarantee;
use crate::quota::volume::{Access, JournalLiveness, NewVolume, Retain, Volumes};
use crate::socket_grant::{grant_covering, Grant};
use crate::throwaway::{self, Hooks, ThrowawayServer};
use crate::wire_serve::{HostBind, ImagesConfig, VolumesConfig};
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
    /// cases that start a service report what the server says about it. A workload that names no
    /// service argv gets [`NATIVE_SERVICE`] and [`NATIVE_EXEC`] (see [`native_workload`]).
    pub workload: Workload,
    /// The `fastenv-line-client` binary the identity cases start as other principals, each in a
    /// process of its own. `None` reports those cases `not covered`.
    pub client: Option<PathBuf>,
    /// An image the server's own image admission authorizes. `None` means the server has none to
    /// offer, and the image admission case says what is missing.
    pub authorized_image: Option<ImageRef>,
}

/// The long-lived service a native job runs when the workload names none: a shell that becomes
/// `sleep`, so the incarnation stays running for every case. It needs `/bin/sh` and `sleep` in the
/// job root: a job with no admitted image sees only the server's read-only `host_binds`
/// (`throwaway::Integrations::host_binds`), so the harness's server binds the host's `/usr` and `/bin`.
pub const NATIVE_SERVICE: [&str; 3] = ["/bin/sh", "-c", "exec sleep 300"];

/// The programs the registry stand-in's image holds, at these paths, with their shared objects: what
/// [`NATIVE_SERVICE`] and [`NATIVE_EXEC`] run. A job with an admitted image sees only the image's tree.
pub const REGISTRY_IMAGE_PROGRAMS: [&str; 3] = ["/bin/sh", "/bin/sleep", "/bin/true"];

/// What the catalog's other case bodies run in a job, beside [`REGISTRY_IMAGE_PROGRAMS`]: the
/// networking case's `/bin/bash` client, and the limits and inventory cases' shell tools. A harness
/// with a registry and another integration serves a layer that holds them.
pub const CATALOG_TOOLS: [&str; 6] = [
    "/bin/bash",
    "/usr/bin/head",
    "/usr/bin/tr",
    "/usr/bin/date",
    "/usr/bin/setsid",
    "/usr/bin/sync",
];

/// The interpreter the readiness case's job server runs ([`IngressControl::server_argv`]).
pub const JOB_PYTHON: &str = "/usr/bin/python3";

/// The modules that job server imports.
pub const JOB_SERVER_IMPORTS: [&str; 2] = ["socket", "sys"];

/// What one harness serves, on one server ([`NativeHarness::start_integrated`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Integrated {
    /// [`FaultControl`] against the real server.
    pub faults: bool,
    /// A local authorized registry the server's image admission asks.
    pub registry: bool,
    /// A relay table entry to a far end on host loopback, and [`NetworkControl`].
    pub relay_peer: bool,
    /// A relay ingress and health endpoint for a job server, and [`IngressControl`].
    pub ingress: bool,
    /// A profile the server offers as a candidate under trial.
    pub trial: Option<String>,
    /// A protection the server turns off, at start and at every restart, for a defeat run. Debug
    /// builds only.
    #[cfg(debug_assertions)]
    pub defeat: Option<crate::wire_server::Defeat>,
}

impl Integrated {
    /// Every integration the `native-service` catalog's cases need, with `native-service` under
    /// trial. Operator volumes are the server's own (`throwaway::Integrations::volumes`).
    pub fn native_service() -> Integrated {
        Integrated {
            faults: true,
            registry: true,
            relay_peer: true,
            ingress: true,
            trial: Some("native-service".to_owned()),
            #[cfg(debug_assertions)]
            defeat: None,
        }
    }
}

/// The exec a native workload with no service argv runs in its running service.
pub const NATIVE_EXEC: [&str; 1] = ["/bin/true"];

/// The workload the native harness hands the cases. An empty service argv means "run the case's own
/// name" (`Workload::service`), which only a provider that runs nothing accepts: a native job would
/// exec `/bin/a`, fail at execve and exit 127 at once. So such a workload gets [`NATIVE_SERVICE`] and
/// [`NATIVE_EXEC`] in place of its names. A workload that names its own service argv is kept as is.
pub fn native_workload(workload: &Workload) -> Workload {
    if !workload.service.is_empty() {
        return workload.clone();
    }
    Workload {
        service: NATIVE_SERVICE.iter().map(|a| (*a).to_owned()).collect(),
        exec: NATIVE_EXEC.iter().map(|a| (*a).to_owned()).collect(),
        ..workload.clone()
    }
}

/// The `Native` conformance provider. Field order is drop order: the client closes before the
/// server is torn down.
pub struct NativeHarness {
    /// The wire client. `None` only while a restart has no server to connect to.
    wire: RwLock<Option<WireBackend<Issuing>>>,
    mint: Arc<Mint>,
    evidence: GrantEvidence,
    workload: Workload,
    client: Option<PathBuf>,
    authorized_image: Option<ImageRef>,
    images_configured: bool,
    host: HostInfo,
    faults: Option<NativeFaults>,
    /// The profile the server offers as a candidate under trial, at start and at every restart.
    trial: Option<String>,
    /// The protection the server turns off, at start and at every restart (`Integrated::defeat`).
    #[cfg(debug_assertions)]
    defeat: Option<crate::wire_server::Defeat>,
    server: ThrowawayServer,
    /// The local authorized registry the server's image admission asks, when
    /// [`NativeHarness::start_with_registry`] started one. It outlives the server.
    registry: Option<RegistryStandIn>,
    /// The far end of the declared egress endpoint, when the harness configured the relay table.
    peer: Option<RelayPeer>,
    /// The host loopback port of the declared ingress, when the harness declared one for a job server.
    ingress_port: Option<u16>,
}

// ---- a declared ingress and readiness endpoint --------------------------------------------------

/// The ingress endpoint [`NativeHarness::start_with_ingress`] declares in the server's relay table.
pub const INGRESS_ENDPOINT: &str = "conformance-web";

/// The health endpoint it declares on the same job port.
pub const HEALTH_ENDPOINT: &str = "conformance-health";

/// The one path that health endpoint scopes.
pub const HEALTH_PATH: &str = "/healthz";

/// The loopback port the job's own server listens on inside the job. It is the job's own network
/// namespace, so a fixed port is free.
pub const SERVE_JOB_PORT: u16 = 15_602;

/// The relay table entries for a job server on [`SERVE_JOB_PORT`]: one ingress reached on host
/// loopback `host_port`, and one health endpoint scoping [`HEALTH_PATH`]. A probe that is refused
/// before the job listens spends its pair, so the health endpoint holds enough pairs for the server
/// to start within the daemon's readiness wait.
pub fn ingress_declarations(host_port: u16) -> Vec<crate::relay::Declared> {
    let to = crate::relay::Target::JobPort {
        port: SERVE_JOB_PORT,
    };
    vec![
        crate::relay::Declared {
            name: INGRESS_ENDPOINT.to_owned(),
            class: crate::relay::Class::Ingress,
            protocol: "tcp".to_owned(),
            listen_port: Some(host_port),
            to: to.clone(),
            slots: 4,
            max_connections: None,
            max_buffer_bytes: crate::relay::MIN_BUFFER_BYTES,
            health_paths: Vec::new(),
        },
        crate::relay::Declared {
            name: HEALTH_ENDPOINT.to_owned(),
            class: crate::relay::Class::Health,
            protocol: "tcp".to_owned(),
            listen_port: None,
            to,
            slots: 48,
            max_connections: None,
            max_buffer_bytes: crate::relay::MIN_BUFFER_BYTES,
            health_paths: vec![HEALTH_PATH.to_owned()],
        },
    ]
}

/// The job's HTTP/1.0 server, as a Python program with no site imports: argv is the port and the
/// token. It needs `/usr/bin/python3` in the job's root.
const JOB_SERVER: &str = r#"import socket,sys
p=int(sys.argv[1]);t=sys.argv[2].encode();h=sys.argv[3].encode()
s=socket.socket();s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1);s.bind(("127.0.0.1",p));s.listen(16)
while True:
 c,_=s.accept()
 try:
  c.settimeout(5);d=b""
  while b"\r\n\r\n" not in d:
   x=c.recv(4096)
   if not x:break
   d+=x
  r=d.split(b" ")
  b=(b"ok" if r[1]==h else t if r[1]==b"/" else None) if len(r)>1 and r[0]==b"GET" else None
  if d:c.sendall(b"HTTP/1.0 200 OK\r\nContent-Length: %d\r\n\r\n%s"%(len(b),b) if b is not None else b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n")
 except Exception:pass
 finally:c.close()
"#;

// ---- the relay table and its far end ------------------------------------------------------------

/// The egress endpoint [`NativeHarness::start_with_relay_peer`] declares in the server's relay table.
pub const PEER_ENDPOINT: &str = "conformance-peer";

/// The loopback port that endpoint is reached on inside the job. It is the job's own network
/// namespace, so a fixed port is free.
pub const PEER_JOB_PORT: u16 = 15_601;

/// The relay table entry for a far end listening on host loopback `port`: one `database`-class TCP
/// endpoint, two connections, the smallest buffers that carry a line.
pub fn peer_declaration(port: u16) -> crate::relay::Declared {
    crate::relay::Declared {
        name: PEER_ENDPOINT.to_owned(),
        class: crate::relay::Class::Database,
        protocol: "tcp".to_owned(),
        listen_port: Some(PEER_JOB_PORT),
        to: crate::relay::Target::Addr {
            addr: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            port,
        },
        slots: 2,
        max_connections: None,
        max_buffer_bytes: crate::relay::MIN_BUFFER_BYTES,
        health_paths: Vec::new(),
    }
}

/// A host loopback TCP service the relay table points at. It records every line it is sent and
/// answers each line that is not itself an answer with `ack-<line>`. Dropping it stops it.
struct RelayPeer {
    port: u16,
    lines: Arc<Mutex<Vec<String>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RelayPeer {
    fn start() -> io::Result<RelayPeer> {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (l, st) = (Arc::clone(&lines), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((conn, _)) => {
                        let l = Arc::clone(&l);
                        std::thread::spawn(move || serve_peer(conn, &l));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Ok(RelayPeer {
            port,
            lines,
            stop,
            thread: Some(thread),
        })
    }
}

/// One connection to the far end: record each line, answer each that is not an answer.
fn serve_peer(conn: std::net::TcpStream, lines: &Mutex<Vec<String>>) {
    if conn.set_nonblocking(false).is_err()
        || conn
            .set_read_timeout(Some(Duration::from_secs(30)))
            .is_err()
    {
        return;
    }
    let Ok(mut out) = conn.try_clone() else {
        return;
    };
    for line in BufReader::new(conn).lines() {
        let Ok(line) = line else { return };
        lines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(line.clone());
        if !line.starts_with("ack-") && writeln!(out, "{}", peer_reply(&line)).is_err() {
            return;
        }
    }
}

fn peer_reply(line: &str) -> String {
    format!("ack-{line}")
}

impl Drop for RelayPeer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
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
    fn jobs_end_with_server(&self) -> bool {
        self.inner.jobs_end_with_server()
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
    fn maps_user(&self) -> bool {
        self.inner.maps_user()
    }
    fn reuses_refused_probe_pairs(&self) -> bool {
        self.inner.reuses_refused_probe_pairs()
    }
    fn reuses_relay_pairs(&self) -> bool {
        self.inner.reuses_relay_pairs()
    }
    fn serves_datagram_ingress(&self) -> bool {
        self.inner.serves_datagram_ingress()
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
            ..Hooks::default()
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
        Self::start_integrated(opts, Integrated::default())
    }

    /// The same, serving [`FaultControl`] against the real server (this module's header says how).
    pub fn start_with_faults(opts: &NativeOptions) -> Result<NativeHarness, NativeRefusal> {
        Self::start_integrated(
            opts,
            Integrated {
                faults: true,
                ..Integrated::default()
            },
        )
    }

    /// The same, with a local authorized registry stand-in ([`RegistryStandIn`]) the server's image
    /// admission asks. The stand-in serves one layer built from this host's own `/bin/sh`, `sleep` and
    /// `true` and their shared objects, under the identity cases' repository, and that pinned digest is
    /// the harness's [`IdentityControl::authorized_image`] and the workload's image. The options'
    /// `integrations.images` and `authorized_image` are replaced by the stand-in's. Nothing is fetched:
    /// the socket and blobs are under `opts.server.parent`.
    pub fn start_with_registry(opts: &NativeOptions) -> Result<NativeHarness, NativeRefusal> {
        Self::start_integrated(
            opts,
            Integrated {
                registry: true,
                ..Integrated::default()
            },
        )
    }

    /// The registry stand-in, when the harness started one.
    pub fn registry(&self) -> Option<&RegistryStandIn> {
        self.registry.as_ref()
    }

    /// The same as [`NativeHarness::start`], with the server's relay table configured: the harness
    /// runs a far end on host loopback and adds [`PEER_ENDPOINT`] for it ([`peer_declaration`]) to
    /// whatever table `opts` names, then serves [`NetworkControl`] so the networking case completes
    /// a declared path. The job needs `/bin/bash` in its root, so `opts` names the `host_binds`.
    pub fn start_with_relay_peer(opts: &NativeOptions) -> Result<NativeHarness, NativeRefusal> {
        Self::start_integrated(
            opts,
            Integrated {
                relay_peer: true,
                ..Integrated::default()
            },
        )
    }

    /// The same as [`NativeHarness::start`], with the server's relay table declaring an ingress and
    /// a health endpoint for a job server ([`ingress_declarations`]), added to whatever table `opts`
    /// names. The ingress is reached on a host loopback port free when the harness starts. The
    /// harness then serves [`IngressControl`] so the case `readiness-health-and-ingress` exposes and
    /// probes a real job. The job needs `/usr/bin/python3` in its root, so `opts` names the
    /// `host_binds`.
    pub fn start_with_ingress(opts: &NativeOptions) -> Result<NativeHarness, NativeRefusal> {
        Self::start_integrated(
            opts,
            Integrated {
                ingress: true,
                ..Integrated::default()
            },
        )
    }

    /// One harness with every integration `with` names, on one server (feature
    /// `fastenv-native-service-profile-proven`). Each integration is the one its own starter above
    /// adds. With more than one, they share the server:
    ///
    /// - `registry` with any other integration serves a layer that also holds what those cases' jobs
    ///   run ([`CATALOG_TOOLS`], and with `ingress` the host's `python3` and the modules its job server
    ///   imports), and an empty `/data` when `opts` names operator volumes. A server with its own image
    ///   admission runs only a digest its registry serves, so the workload's image is that digest, and
    ///   the harness's own principal is enrolled in the registry for the image's repository.
    /// - `trial`, when set, is offered by the server as a candidate under trial
    ///   ([`throwaway::Hooks::trial_profile`]), at start and at every restart, so the catalog runner
    ///   runs that profile's positive cases here. The method says so. A trial is not evidence: only the
    ///   recorded run is, through `native_foundation::proven_profile`.
    pub fn start_integrated(
        opts: &NativeOptions,
        with: Integrated,
    ) -> Result<NativeHarness, NativeRefusal> {
        let refuse = |what: String| NativeRefusal::Server(throwaway::Refusal::Config(what));
        let mut opts = opts.clone();
        let mut registry = None;
        if with.registry {
            let tag = crate::journal::fresh_uuid().map_err(|e| refuse(format!("uuid: {e}")))?;
            let dir = opts.server.parent.join(format!("reg-{}", &tag[..8]));
            std::fs::create_dir_all(&dir).map_err(|e| refuse(format!("{}: {e}", dir.display())))?;
            let mut reg = RegistryStandIn::start(&dir)
                .map_err(|e| refuse(format!("registry stand-in: {e}")))?;
            // The socket, the blobs and the layer cache go with the harness.
            reg.remove_on_drop(dir.clone());
            let mut programs: Vec<String> = REGISTRY_IMAGE_PROGRAMS
                .iter()
                .map(|p| (*p).to_owned())
                .collect();
            if with.faults || with.relay_peer || with.ingress {
                programs.extend(CATALOG_TOOLS.iter().map(|p| (*p).to_owned()));
            }
            if with.ingress {
                programs.push(JOB_PYTHON.to_owned());
                programs.extend(
                    python_module_files(JOB_PYTHON, &JOB_SERVER_IMPORTS)
                        .map_err(|e| refuse(format!("the job server's python modules: {e}")))?,
                );
            }
            let mount_dirs: Vec<&str> = if opts.server.integrations.volumes.is_some() {
                vec!["data"]
            } else {
                vec![]
            };
            let refs: Vec<&str> = programs.iter().map(String::as_str).collect();
            let layer = job_root_layer_with(&refs, &mount_dirs)
                .map_err(|e| refuse(format!("the job root layer: {e}")))?;
            let digest = reg
                .serve(REPOSITORY, &layer)
                .map_err(|e| refuse(format!("registry stand-in: {e}")))?;
            opts.server.integrations.images = Some(ImagesConfig {
                cache_dir: dir.join("cache"),
                registry_socket: Some(reg.socket().to_path_buf()),
                node_registry: None,
                policy_revision: STAND_IN_POLICY_REVISION,
                // The harness's own principal pulls the workload image. Each other principal is
                // enrolled when the harness enrolls it at the gate.
                principals: [(PRINCIPAL.to_owned(), vec![REPOSITORY.to_owned()])].into(),
                max_bytes: 256 << 20,
                max_files: 10_000,
                max_secs: 60,
            });
            let image = ImageRef {
                repository: REPOSITORY.to_owned(),
                digest,
            };
            opts.workload.image = image.clone();
            opts.authorized_image = Some(image);
            registry = Some(reg);
        }
        let peer = if with.relay_peer {
            let peer = RelayPeer::start().map_err(|e| {
                refuse(format!(
                    "the relay peer could not listen on host loopback: {e}"
                ))
            })?;
            opts.server
                .integrations
                .relay
                .get_or_insert_with(Vec::new)
                .push(peer_declaration(peer.port));
            Some(peer)
        } else {
            None
        };
        let ingress_port = if with.ingress {
            let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .and_then(|l| l.local_addr())
                .map(|a| a.port())
                .map_err(|e| {
                    refuse(format!(
                        "no host loopback port is free for the declared ingress: {e}"
                    ))
                })?;
            opts.server
                .integrations
                .relay
                .get_or_insert_with(Vec::new)
                .extend(ingress_declarations(port));
            Some(port)
        } else {
            None
        };
        let faults = with.faults.then(NativeFaults::new);
        #[cfg(debug_assertions)]
        let mut h = Self::build(&opts, faults, with.trial.clone(), with.defeat)?;
        #[cfg(not(debug_assertions))]
        let mut h = Self::build(&opts, faults, with.trial.clone())?;
        h.registry = registry;
        h.peer = peer;
        h.ingress_port = ingress_port;
        Ok(h)
    }

    /// The hooks the server opens with now: the fault plan's, the profile under trial, and in a
    /// debug build the defeat the harness was started with.
    fn hooks_of(&self, faults: Option<&NativeFaults>) -> Hooks {
        #[allow(unused_mut)]
        let mut hooks = Self::base_hooks(faults, &self.trial);
        #[cfg(debug_assertions)]
        {
            hooks.defeat = self.defeat;
        }
        hooks
    }

    fn base_hooks(faults: Option<&NativeFaults>, trial: &Option<String>) -> Hooks {
        let mut hooks = faults.map(NativeFaults::hooks).unwrap_or_default();
        hooks.trial_profile = trial.clone();
        hooks
    }

    fn build(
        opts: &NativeOptions,
        faults: Option<NativeFaults>,
        trial: Option<String>,
        #[cfg(debug_assertions)] defeat: Option<crate::wire_server::Defeat>,
    ) -> Result<NativeHarness, NativeRefusal> {
        #[allow(unused_mut)]
        let mut hooks = Self::base_hooks(faults.as_ref(), &trial);
        #[cfg(debug_assertions)]
        {
            hooks.defeat = defeat;
        }
        let server =
            ThrowawayServer::start_with(&opts.server, &hooks).map_err(NativeRefusal::Server)?;
        let evidence = GrantEvidence::observe(server.launcher())?;
        let mint = Arc::new(Mint {
            server: Mutex::new(Weak::new()),
            held: Mutex::new((Grant::default(), String::new())),
        });
        let wire = connect(&server, &mint)?;
        Ok(NativeHarness {
            wire: RwLock::new(Some(wire)),
            mint,
            evidence,
            workload: native_workload(&opts.workload),
            client: opts.client.clone(),
            authorized_image: opts.authorized_image.clone(),
            images_configured: opts.server.integrations.images.is_some(),
            host: HostInfo::observe(),
            faults,
            trial,
            #[cfg(debug_assertions)]
            defeat,
            server,
            registry: None,
            peer: None,
            ingress_port: None,
        })
    }

    fn with<T>(
        &self,
        f: impl FnOnce(&WireBackend<Issuing>) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        let client = self.wire.read().unwrap_or_else(|p| p.into_inner());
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
            Some(_) => "faults: the journal's own crash and torn-write faults inside the server, then a restart that stops the server as a daemon death and opens a new one on the same root; a lost reply is the harness dropping the server's journaled answer; the effect counted is each job launch at the launcher boundary, by the request in flight, and an exec's command is one such launch".to_owned(),
        });
        if let Some(p) = &self.peer {
            m.push(format!("network: the harness declares the relay endpoint {PEER_ENDPOINT} (job loopback port {PEER_JOB_PORT}) to its own far end on host loopback port {}, and reads what that far end was actually sent", p.port));
        }
        if let Some(port) = self.ingress_port {
            m.push(format!("ingress: the harness declares the relay ingress {INGRESS_ENDPOINT} on host loopback port {port} and the health endpoint {HEALTH_ENDPOINT} scoping {HEALTH_PATH}, both to job port {SERVE_JOB_PORT}; the job serves that port with the host's python3, and the case reaches it from the host through the ingress itself"));
        }
        if let Some(r) = &self.registry {
            m.push(format!("images: the server's own image admission asks the local registry stand-in on {}; the workload's image is the one digest it serves", r.socket().display()));
        }
        if let Some(p) = &self.trial {
            m.push(format!("trial: the server offers {p} as a candidate under trial so its positive cases run here; the trial is not evidence, and only this recorded run, passed by native_foundation::proven_profile, can make a server advertise {p}"));
        }
        if self.operator_volumes().is_some() {
            m.push("volumes: the harness provisions each volume as the operator and reads the server's own fence record; a contending writer is presented to the server's volume store with its journal as the liveness proof".to_owned());
        }
        m
    }

    fn workload(&self) -> Workload {
        self.workload.clone()
    }

    fn identity(&self) -> Option<&dyn IdentityControl> {
        Some(self)
    }
    fn volumes(&self) -> Option<&dyn VolumeControl> {
        self.operator_volumes().map(|_| self as &dyn VolumeControl)
    }
    fn network(&self) -> Option<&dyn NetworkControl> {
        self.peer.as_ref().map(|_| self as &dyn NetworkControl)
    }
    fn ingress(&self) -> Option<&dyn IngressControl> {
        self.ingress_port.map(|_| self as &dyn IngressControl)
    }
}

impl IngressControl for NativeHarness {
    fn ingress_endpoint(&self) -> String {
        INGRESS_ENDPOINT.to_owned()
    }
    fn host_addr(&self) -> std::net::SocketAddr {
        std::net::SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            self.ingress_port.unwrap_or_default(),
        ))
    }
    fn job_port(&self) -> u16 {
        SERVE_JOB_PORT
    }
    fn server_argv(&self, token: &str) -> Vec<String> {
        vec![
            JOB_PYTHON.into(),
            "-I".into(),
            "-S".into(),
            "-c".into(),
            JOB_SERVER.into(),
            SERVE_JOB_PORT.to_string(),
            token.into(),
            HEALTH_PATH.into(),
        ]
    }
}

impl NetworkControl for NativeHarness {
    fn endpoint(&self) -> String {
        PEER_ENDPOINT.to_owned()
    }
    fn client_argv(&self, token: &str) -> Vec<String> {
        // bash's own loopback client, so the job needs no tool beyond the shell. The job then
        // stays running, so the case stops it as it would any service.
        let script = format!(
            "exec 3<>/dev/tcp/127.0.0.1/{PEER_JOB_PORT} || exit 1; printf '%s\\n' '{token}' >&3; \
             IFS= read -r reply <&3 || exit 1; printf '%s\\n' \"$reply\" >&3; exec 3>&-; exec sleep 300"
        );
        vec!["/bin/bash".into(), "-c".into(), script]
    }
    fn received(&self) -> Vec<String> {
        self.peer
            .as_ref()
            .map(|p| p.lines.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default()
    }
    fn reply_to(&self, line: &str) -> String {
        peer_reply(line)
    }
}

// ---- other principals ---------------------------------------------------------------------------

/// One `fastenv-line-client` process enrolled with the throwaway server as a host controller. It
/// sends each line the case gives it from its own pid, so the gate pins the line to it. Dropping it
/// kills the process.
struct LineClient {
    name: String,
    token: String,
    requests: Mutex<std::fs::File>,
    replies: Mutex<BufReader<ChildStdout>>,
    child: Mutex<Child>,
}

impl PrincipalClient for LineClient {
    fn name(&self) -> &str {
        &self.name
    }

    fn token(&self) -> &str {
        &self.token
    }

    fn send(&self, line: &Value) -> Result<Value, String> {
        self.exchange(line)
    }
}

impl LineClient {
    fn exchange(&self, line: &Value) -> Result<Value, String> {
        let mut line = line.clone();
        if let Some(o) = line.as_object_mut() {
            o.entry("token")
                .or_insert_with(|| Value::String(self.token.clone()));
        }
        let mut w = self.requests.lock().unwrap_or_else(|p| p.into_inner());
        writeln!(w, "{line}")
            .and_then(|()| w.flush())
            .map_err(|e| format!("write to {}: {e}", self.name))?;
        let mut reply = String::new();
        let n = self
            .replies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .read_line(&mut reply)
            .map_err(|e| format!("read from {}: {e}", self.name))?;
        if n == 0 {
            return Err(format!("{} exited", self.name));
        }
        serde_json::from_str(&reply).map_err(|e| format!("{}: {e}: {reply}", self.name))
    }
}

impl Drop for LineClient {
    fn drop(&mut self) {
        let mut c = self.child.lock().unwrap_or_else(|p| p.into_inner());
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Open the write end of `fifo` once its reader has opened it, within `limit`.
fn open_fifo_writer(
    fifo: &Path,
    child: &mut Child,
    limit: Duration,
) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let deadline = Instant::now() + limit;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(fifo)
        {
            Ok(f) => {
                // SAFETY: a valid descriptor this function owns; clearing O_NONBLOCK makes writes wait.
                unsafe {
                    let fd = std::os::fd::AsRawFd::as_raw_fd(&f);
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK);
                }
                return Ok(f);
            }
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline => {
                if let Ok(Some(st)) = child.try_wait() {
                    return Err(format!("the line client exited before reading: {st}"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("{}: {e}", fifo.display())),
        }
    }
}

impl IdentityControl for NativeHarness {
    fn principal(
        &self,
        principal: &str,
        grant: &Grant,
    ) -> Result<Box<dyn PrincipalClient>, String> {
        let client = self.client.as_ref().ok_or(
            "no fastenv-line-client binary was named (NativeOptions::client), so no other principal can send from a process of its own",
        )?;
        // The operator enrolls the principal in the registry as it enrolls it at the gate: the
        // repository of the authorized image only. The digests still come from the principal's token.
        if let (Some(img), Some(images)) = (
            &self.authorized_image,
            &self.server.server().config().images,
        ) {
            images
                .enroll_controller(principal, &[img.repository.as_str()])
                .map_err(|e| format!("registry enrollment of {principal}: {e}"))?;
        }
        let dir = self.server.root().join(format!("principal-{principal}"));
        std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let fifo = dir.join("requests");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes())
            .map_err(|e| e.to_string())?;
        // SAFETY: a NUL-terminated path.
        if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
            return Err(format!(
                "mkfifo {}: {}",
                fifo.display(),
                std::io::Error::last_os_error()
            ));
        }
        let token_file = dir.join("token");
        let mut cmd = Command::new(client);
        cmd.arg(self.server.socket()).arg(&fifo);
        let mut child = self
            .server
            .spawn_enrolled(&cmd, principal, grant, &token_file)
            .map_err(|e| e.to_string())?;
        let token = std::fs::read_to_string(&token_file)
            .map_err(|e| format!("{}: {e}", token_file.display()))?;
        let requests = match open_fifo_writer(&fifo, &mut child, Duration::from_secs(10)) {
            Ok(f) => f,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let replies = BufReader::new(child.stdout.take().expect("piped"));
        Ok(Box::new(LineClient {
            name: principal.to_owned(),
            token: token.trim().to_owned(),
            requests: Mutex::new(requests),
            replies: Mutex::new(replies),
            child: Mutex::new(child),
        }))
    }

    fn unenroll(&self, principal: &str) {
        self.server.server().authority().unenroll(principal);
    }

    fn send_from_harness(&self, line: &Value) -> Result<Value, String> {
        let mut s = std::os::unix::net::UnixStream::connect(self.server.socket())
            .map_err(|e| format!("connect: {e}"))?;
        writeln!(s, "{line}")
            .and_then(|()| s.flush())
            .map_err(|e| format!("send: {e}"))?;
        let mut reply = String::new();
        BufReader::new(&s)
            .read_line(&mut reply)
            .map_err(|e| format!("read: {e}"))?;
        serde_json::from_str(&reply).map_err(|e| format!("{e}: {reply}"))
    }

    fn authorized_image(&self) -> Result<ImageRef, String> {
        match (&self.authorized_image, self.images_configured) {
            (Some(i), true) => Ok(i.clone()),
            (_, false) => Err("this throwaway server has no authorized registry descriptor socket (throwaway::Integrations::images is unset, and no installed registry transport was named on this host), so it admits images by form only and its registry reach, pin, tampered-tree, traversal and expansion refusals are not reachable".to_owned()),
            (None, true) => Err("the server has image admission, but the harness was named no image its registry serves (NativeOptions::authorized_image)".to_owned()),
        }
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
        let mut client = self.wire.write().unwrap_or_else(|p| p.into_inner());
        // The client's connection closes first, as a client of a dead daemon sees.
        *client = None;
        let view = self
            .server
            .restart(&self.hooks_of(Some(f)))
            .map_err(|e| e.to_string())?;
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

    fn adoption(&self) -> Result<(), String> {
        Err(NO_ADOPTION.to_owned())
    }
}

/// Why a Native job does not outlive a restart: owner decision of 6 November 2026 ("A job ends with its
/// server" in `docs/service-seam.md`). fastenv-ns sets `PR_SET_PDEATHSIG` (`ns::run`, step 1, and PID 1),
/// and the server's launch thread ends with the server (`wire_server::LaunchThread`), so a restart kills
/// every job the old server launched. The next server's recovery then finds each process gone and
/// reports its incarnation `Exited` with a note (`recovery::reconcile`); it never adopts or relaunches
/// it. The cases check that guarantee in place of the adoption steps.
pub const NO_ADOPTION: &str = "no adoption, by owner decision of 6 November 2026: a native job ends with the server that launched it (fastenv-ns sets PR_SET_PDEATHSIG and the launch thread ends with the server), and the restarted server reports its incarnation ended, never adopted and never relaunched";

// ---- recording the native-service run ------------------------------------------------------------

/// What the `native-service` run is recorded with: every integration the profile's cases need is
/// added by [`Integrated::native_service`], over a throwaway server under `parent` that sees the
/// host's `/usr` and merged-usr directories read-only (a job with no admitted image needs them) and
/// operator volumes in the empty directory `volumes`.
pub fn native_service_options(
    launcher: throwaway::Launcher,
    parent: PathBuf,
    volumes: PathBuf,
    client: PathBuf,
) -> NativeOptions {
    let host_binds = ["/usr", "/bin", "/lib", "/lib64"]
        .iter()
        .filter(|p| Path::new(p).exists())
        .map(|p| HostBind {
            source: PathBuf::from(p),
            target: PathBuf::from(p),
        })
        .collect();
    NativeOptions {
        server: throwaway::Options {
            launcher,
            parent,
            integrations: throwaway::Integrations {
                host_binds,
                volumes: Some(VolumesConfig { dir: volumes }),
                ..throwaway::Integrations::default()
            },
        },
        workload: Workload::default(),
        client: Some(client),
        authorized_image: None,
    }
}

/// Run the `native-service` catalog once against a throwaway server under `opts` and write the run
/// to `out`. The run is written whatever its verdict. Only `native_foundation::proven_profile` says
/// whether it proves the profile.
pub fn record_native_service(
    opts: &NativeOptions,
    out: &Path,
) -> Result<(PathBuf, NativeRun), NativeRefusal> {
    // A launcher that cannot be used is refused before anything is built or served.
    if matches!(opts.server.launcher, throwaway::Launcher::Named(_)) {
        throwaway::resolve_launcher(&opts.server.launcher).map_err(NativeRefusal::Server)?;
    }
    let harness = NativeHarness::start_integrated(opts, Integrated::native_service())?;
    let run = harness.run("native-service");
    drop(harness);
    let path = run.write_to(out).map_err(|e| {
        NativeRefusal::Server(throwaway::Refusal::Config(format!(
            "cannot write the run under {}: {e}",
            out.display()
        )))
    })?;
    Ok((path, run))
}

/// Record the `native-service` run of the launcher at `launcher` into `out`, over scratch directories
/// under `work` (a short path: a throwaway server's socket is under it), and return the run's path.
/// `fastenv record-profile` and `melt dev` are its callers. The calling program answers as
/// [`line_client`] when it is started under the name [`LINE_CLIENT`]: a second principal's process is
/// this same executable under that name. The run is written whatever its verdict, `summary` is told
/// its summary, and the path comes back only when the run passes the gate `serve` applies. `Err` names
/// the cause.
pub fn record_with_launcher(
    launcher: &Path,
    out: &Path,
    work: &Path,
    summary: impl FnOnce(&str),
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(work).map_err(|e| format!("cannot create {}: {e}", work.display()))?;
    let scratch = tempfile::Builder::new()
        .prefix("rp-")
        .tempdir_in(work)
        .map_err(|e| format!("cannot create a directory in {}: {e}", work.display()))?;
    let volumes = scratch.path().join("volumes");
    std::fs::create_dir(&volumes).map_err(|e| format!("{}: {e}", volumes.display()))?;
    // A second principal sends from a process of its own: this binary, under the line client's name.
    let client = scratch.path().join(LINE_CLIENT);
    std::env::current_exe()
        .and_then(|me| std::os::unix::fs::symlink(me, &client))
        .map_err(|e| format!("{}: {e}", client.display()))?;
    let opts = native_service_options(
        throwaway::Launcher::Named(launcher.to_path_buf()),
        work.to_path_buf(),
        volumes,
        client,
    );
    let (path, run) = record_native_service(&opts, out).map_err(|e| e.to_string())?;
    summary(&run.report.summary());
    if let Err(refusals) = crate::native_foundation::proven_profile(&run, Some(launcher)) {
        let causes: Vec<String> = refusals.iter().map(ToString::to_string).collect();
        return Err(format!(
            "profile-evidence: the run at {} does not prove native-service: {}",
            path.display(),
            causes.join("; ")
        ));
    }
    Ok(path)
}

/// The program name a second principal's process runs under (`fastenv-line-client SOCKET REQUESTS`).
pub const LINE_CLIENT: &str = "fastenv-line-client";

/// What a second principal's process does ([`NativeOptions::client`]). The version 1 gate pins every
/// request line to the process that sent it, so another principal sends from a process of its own.
/// Each line read from the FIFO `requests` is sent exactly as read on a fresh connection to
/// `socket`, which is closed after its first reply line, and that reply line is written to stdout.
/// The harness puts the token in the line, so nothing is decided here. Returns when the FIFO closes.
pub fn line_client(socket: &str, requests: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let requests = BufReader::new(std::fs::File::open(requests)?);
    let stdout = std::io::stdout();
    for line in requests.lines() {
        let Ok(line) = line else { break };
        let reply = line_exchange(socket, &line).unwrap_or_else(|e| {
            serde_json::json!({"ok": false, "error": {"kind": "transport", "message": e}})
                .to_string()
        });
        let mut out = stdout.lock();
        if writeln!(out, "{}", reply.trim_end())
            .and_then(|()| out.flush())
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

fn line_exchange(socket: &str, line: &str) -> Result<String, String> {
    use std::io::Write as _;
    let mut s = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|e| format!("connect {socket}: {e}"))?;
    s.write_all(line.as_bytes())
        .and_then(|()| s.write_all(b"\n"))
        .and_then(|()| s.flush())
        .map_err(|e| format!("send: {e}"))?;
    let mut reply = String::new();
    BufReader::new(&s)
        .read_line(&mut reply)
        .map_err(|e| format!("read: {e}"))?;
    if reply.is_empty() {
        return Err("the server closed before replying".into());
    }
    Ok(reply)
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
