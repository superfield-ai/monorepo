//! One workload whose `ccsd-proxy` the daemon starts and supervises (feature
//! `ccsd-m2-installer-starts-proxy-per-session`, ADR 0009).
//!
//! [`ProxyWorkload`] holds the proxy's flags, less the session and the core
//! socket, which come from the bind and the daemon. The supervisor
//! (`crate::broker_supervisor`) starts one proxy per bound session of the
//! workload as the configured broker UID and restarts it with backoff.
//!
//! **No credential is configured here.** No field holds a secret, so no
//! argument, environment variable or file the supervisor writes can. The proxy
//! asks core for the credential over core's socket (`ReleaseToBroker`) and
//! holds it in memory only. `--ca-out` receives only the per-run CA's public
//! certificate.
//!
//! The listen address must name a port: the child learns the proxy's address
//! from configuration, not from the proxy's output.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::broker_supervisor::{fastenv_service_id, valid_workload_name, workload_service_id};

/// Longest accepted request body, matching `AdapterSpec` validation upstream.
const MAX_BODY_LIMIT: usize = 1 << 20;

/// One configured proxy workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyWorkload {
    pub workload: String,
    /// The session's principal: a bind for another UID starts nothing.
    pub workload_uid: u32,
    pub broker_uid: u32,
    /// Needed only when the daemon starts the proxy under another UID.
    pub broker_gid: Option<u32>,
    pub listen: SocketAddr,
    pub ca_out: PathBuf,
    pub upstream_ca: PathBuf,
    pub path: String,
    pub adapter: String,
    pub auth_header: String,
    pub auth_prefix: Option<String>,
    pub methods: Vec<String>,
    pub allowed_destinations: BTreeSet<String>,
    pub scopes: BTreeSet<String>,
    pub max_body: Option<usize>,
    pub read_deadline_ms: Option<u64>,
    pub monitor_socket: Option<PathBuf>,
    pub fastenv_service: Option<String>,
    /// Test builds only: pins the upstream address (skips the public-address
    /// check). The field does not exist in a build without the feature.
    #[cfg(feature = "test-plaintext-upstream")]
    pub test_pin_upstream: Option<SocketAddr>,
}

impl ProxyWorkload {
    /// The service ID a bind must carry to start this workload's proxy.
    pub fn service_id(&self) -> [u8; 16] {
        match &self.fastenv_service {
            Some(label) => fastenv_service_id(label),
            None => workload_service_id(&self.workload),
        }
    }

    /// The proxy's argv after the program name: exactly the flags
    /// `programs/ccsd_proxy.rs` takes. Nothing here is a credential.
    pub fn proxy_args(
        &self,
        core_socket: &Path,
        session: &[u8; 16],
        incarnation: &[u8; 16],
    ) -> Vec<OsString> {
        let mut a: Vec<OsString> = vec![
            "--core-socket".into(),
            core_socket.into(),
            "--broker-uid".into(),
            self.broker_uid.to_string().into(),
            "--session-id".into(),
            hex::encode(session).into(),
            "--incarnation-id".into(),
            hex::encode(incarnation).into(),
            "--listen".into(),
            self.listen.to_string().into(),
            "--ca-out".into(),
            self.ca_out.clone().into(),
            "--upstream-ca".into(),
            self.upstream_ca.clone().into(),
            "--path".into(),
            self.path.clone().into(),
            "--adapter".into(),
            self.adapter.clone().into(),
            "--auth-header".into(),
            self.auth_header.clone().into(),
        ];
        if let Some(p) = &self.auth_prefix {
            a.push("--auth-prefix".into());
            a.push(p.into());
        }
        for m in &self.methods {
            a.push("--method".into());
            a.push(m.into());
        }
        for d in &self.allowed_destinations {
            a.push("--allow-destination".into());
            a.push(d.into());
        }
        for s in &self.scopes {
            a.push("--scope".into());
            a.push(s.into());
        }
        if let Some(n) = self.max_body {
            a.push("--max-body".into());
            a.push(n.to_string().into());
        }
        if let Some(ms) = self.read_deadline_ms {
            a.push("--read-deadline-ms".into());
            a.push(ms.to_string().into());
        }
        if let Some(p) = &self.monitor_socket {
            a.push("--monitor-socket".into());
            a.push(p.into());
        }
        #[cfg(feature = "test-plaintext-upstream")]
        if let Some(p) = &self.test_pin_upstream {
            a.push("--test-pin-upstream".into());
            a.push(p.to_string().into());
        }
        a
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProxyFile {
    workload: String,
    workload_uid: u32,
    broker_uid: u32,
    #[serde(default)]
    broker_gid: Option<u32>,
    listen: String,
    ca_out: PathBuf,
    upstream_ca: PathBuf,
    path: String,
    adapter: String,
    auth_header: String,
    #[serde(default)]
    auth_prefix: Option<String>,
    methods: Vec<String>,
    allowed_destinations: Vec<String>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    max_body: Option<usize>,
    #[serde(default)]
    read_deadline_ms: Option<u64>,
    #[serde(default)]
    monitor_socket: Option<PathBuf>,
    #[serde(default)]
    fastenv_service: Option<String>,
    #[cfg(feature = "test-plaintext-upstream")]
    #[serde(default)]
    test_pin_upstream: Option<String>,
}

/// Reads and checks one `--proxy-workload` file. A JSON document with unknown
/// fields refused. It has no field for a credential.
pub fn proxy_workload_from_file(file: &str) -> Result<ProxyWorkload, String> {
    let bad = |e: String| format!("--proxy-workload {file:?}: {e}");
    let text = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
    let w: ProxyFile = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if !valid_workload_name(&w.workload) {
        return Err(bad(format!(
            "invalid workload name {:?} (1 to 128 of A-Z a-z 0-9 - _ .)",
            w.workload
        )));
    }
    if w.workload_uid == 0 {
        return Err(bad("workload_uid is never root (0)".into()));
    }
    if w.broker_uid == 0 {
        return Err(bad("broker_uid is never root (0)".into()));
    }
    if w.broker_gid == Some(0) {
        return Err(bad("broker_gid is never root (0)".into()));
    }
    let listen: SocketAddr = w
        .listen
        .parse()
        .map_err(|_| bad(format!("listen must be IP:PORT, got {:?}", w.listen)))?;
    if listen.port() == 0 {
        return Err(bad("listen must name a port, not 0".into()));
    }
    for (name, p) in [("ca_out", &w.ca_out), ("upstream_ca", &w.upstream_ca)] {
        if !p.is_absolute() {
            return Err(bad(format!("{name} must be an absolute path")));
        }
    }
    if let Some(p) = &w.monitor_socket {
        if !p.is_absolute() {
            return Err(bad("monitor_socket must be an absolute path".into()));
        }
    }
    if w.methods.is_empty() {
        return Err(bad("methods needs at least one method".into()));
    }
    if w.allowed_destinations.is_empty() {
        return Err(bad(
            "allowed_destinations needs at least one HOST:PORT".into()
        ));
    }
    for (name, v) in [
        ("path", &w.path),
        ("adapter", &w.adapter),
        ("auth_header", &w.auth_header),
    ] {
        if v.is_empty() {
            return Err(bad(format!("{name} is empty")));
        }
    }
    if w.max_body.is_some_and(|n| n == 0 || n > MAX_BODY_LIMIT) {
        return Err(bad(format!("max_body must be 1 to {MAX_BODY_LIMIT}")));
    }
    if w.read_deadline_ms == Some(0) {
        return Err(bad("read_deadline_ms must be positive".into()));
    }
    if let Some(l) = &w.fastenv_service {
        if !valid_workload_name(l) {
            return Err(bad(format!(
                "invalid fastenv_service {l:?} (1 to 128 of A-Z a-z 0-9 - _ .)"
            )));
        }
    }
    let n = w.scopes.len();
    let scopes: BTreeSet<String> = w.scopes.into_iter().collect();
    if scopes.len() != n {
        return Err(bad("scopes repeats a member".into()));
    }
    let n = w.allowed_destinations.len();
    let allowed_destinations: BTreeSet<String> = w.allowed_destinations.into_iter().collect();
    if allowed_destinations.len() != n {
        return Err(bad("allowed_destinations repeats a member".into()));
    }
    #[cfg(feature = "test-plaintext-upstream")]
    let test_pin_upstream = match &w.test_pin_upstream {
        Some(v) => Some(
            v.parse::<SocketAddr>()
                .map_err(|_| bad(format!("invalid test_pin_upstream {v:?}")))?,
        ),
        None => None,
    };
    Ok(ProxyWorkload {
        workload: w.workload,
        workload_uid: w.workload_uid,
        broker_uid: w.broker_uid,
        broker_gid: w.broker_gid,
        listen,
        ca_out: w.ca_out,
        upstream_ca: w.upstream_ca,
        path: w.path,
        adapter: w.adapter,
        auth_header: w.auth_header,
        auth_prefix: w.auth_prefix,
        methods: w.methods,
        allowed_destinations,
        scopes,
        max_body: w.max_body,
        read_deadline_ms: w.read_deadline_ms,
        monitor_socket: w.monitor_socket,
        fastenv_service: w.fastenv_service,
        #[cfg(feature = "test-plaintext-upstream")]
        test_pin_upstream,
    })
}
