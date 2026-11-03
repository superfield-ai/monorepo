//! The opt-in native fastenv agent sandbox (`ctl-agent-sandbox-on-fastenv`, `docs/architecture.md`, "The native
//! agent sandbox").
//!
//! Docker is the agent sandbox by default. The owner decided on 1 November 2026 that fastenv is the optional agent
//! sandbox behind an explicit operator switch until it can replace Docker
//! (`docs/technical/runtime-architecture/10-ctl.md` in the monorepo, "Agent runtime decision"). The switch is
//! `SandboxConfig::agent_backend`, set only by `workctl sandbox set --agent-backend fastenv`. Rules this file
//! keeps:
//!
//! - **Docker is the default.** An empty switch and `docker` are Docker ([`selected_agent_backend`]). Nothing here
//!   flips it, and an unknown value is refused by name.
//! - **Refused by name, never a fallback.** A selected native sandbox that is not ready, or a request it cannot
//!   serve, is an [`AgentRefusal`] with a stable name. Nothing falls back to Docker, to the host or to a wider
//!   profile ([`agent_route`]).
//! - **Bounded endpoints.** The job's only egress is the relay's `vendor_connect` endpoint
//!   ([`VENDOR_ENDPOINT`]). Every host the vendor needs must be on the settled list ([`VENDOR_CONNECT_HOSTS`], the
//!   Docker sandbox's own egress hosts), and the provider's declaration of the endpoint must be a subset of it
//!   ([`check_endpoint`]). The vendor CLI reaches it as `HTTPS_PROXY` on loopback.
//! - **Worktree isolation.** The job mounts exactly two volumes: its own worktree at `/workspace` and its private
//!   login home. Any other mount, and a worktree volume the operator did not approve for this worktree, is refused
//!   ([`accept`] and `native_ci::admit`).
//! - **Declared credential delivery.** The only delivery served is [`CredentialDelivery::PrivateLoginCopy`]: the
//!   vendor's login file in the job's private login home, the same exposure model as the Docker sandbox (the agent
//!   can read its own login). The monitored proxy (P10) is refused as `monitored-proxy-not-proven`, because ctl
//!   holds no binding or monitor proof. A raw-key client (an API key variable, or any forwarded `--env` name) is
//!   refused as `raw-key-client`.
//! - **Cancellation and child cleanup.** The lifecycle is `native_ci::run_native_ci_job`: cancel and the deadline
//!   stop the exact incarnation. After any started job ends, the job is removed and its descendant inventory must
//!   be empty. A survivor or an unconfirmed inventory is never a reply ([`Cleanup`]).
//!
//! The `NativeAgentHost` over the version 1 wire is `native_agent_wire.rs`: frames for the endpoint declaration, the
//! job's output and its descendant inventory, with the fastenv side in the monorepo's `agent_wire.rs`. A ready
//! provider therefore routes to [`AgentBackend::Fastenv`], and `native_agent_turn.rs` (`ctl-native-agent-turn-run`)
//! runs the turn: it creates the two volumes (`native_agent_volume_wire.rs`), mounts them into the job, delivers
//! the login, reads the edits back and removes everything.
//!
//! What this file does not claim, and was not observed: a real workctl turn on the pinned vendor image with a live
//! claude login and model call through the relay. That live parity run is a supervised step that has not run.

use crate::native_ci::{
    run_native_ci_job, HostError, NativeApproval, NativeCiHost, NativeCiOutcome, NativeCiRequest,
    NativeGrant, NativeMount, RunEnv,
};
use crate::{AuthProfile, LOGIN_HOME, STABLE_WORKDIR};
use forge_core::SandboxConfig;
use std::num::NonZeroU64;
use std::path::{Component, Path};

/// The value of the switch that selects Docker. The empty value means the same.
pub const AGENT_BACKEND_DOCKER: &str = "docker";
/// The value of the switch that selects the native agent sandbox.
pub const AGENT_BACKEND_FASTENV: &str = "fastenv";
/// The fastenv profile a native agent job asks for.
pub const NATIVE_AGENT_PROFILE: &str = "native-agent";
/// The relay endpoint a native agent job is granted: one `vendor_connect` endpoint.
pub const VENDOR_ENDPOINT: &str = "vendor";
/// The relay class of [`VENDOR_ENDPOINT`] (`crates/fastenv/src/relay.rs` in the monorepo, `Class::VendorConnect`).
pub const VENDOR_ENDPOINT_CLASS: &str = "vendor_connect";
/// The loopback port the fastenv agent listens on inside the job, the vendor CLI's `HTTPS_PROXY`.
pub const VENDOR_PROXY_PORT: u16 = 3128;
/// The settled vendor CONNECT hosts, 1 November 2026 (`crates/fastenv/docs/service-seam.md` in the monorepo,
/// "Vendor-CLI endpoints"): the claude login's own hosts, then the Docker sandbox's `--egress-host` list. ctl links
/// no fastenv code, so this mirrors `relay::VENDOR_CONNECT_HOSTS`. A host off it is refused here and by the relay.
pub const VENDOR_CONNECT_HOSTS: [&str; 9] = [
    "api.anthropic.com",
    "console.anthropic.com",
    "platform.claude.com",
    "index.crates.io",
    "static.crates.io",
    "registry.npmjs.org",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
/// Bounds of a native agent job.
pub const AGENT_MEMORY_BYTES: u64 = 4 << 30;
pub const AGENT_STORAGE_BYTES: u64 = 16 << 30;
pub const AGENT_PIDS: u64 = 4096;

/// Which backend runs the agent sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentBackend {
    Docker,
    Fastenv,
}

/// A refusal of the native agent sandbox. `name` is stable; `detail` says what to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRefusal {
    pub name: &'static str,
    pub detail: String,
}

impl std::fmt::Display for AgentRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "agent sandbox 'fastenv' refused ({}): {}. There is no fallback to Docker or to the host.",
            self.name, self.detail
        )
    }
}

fn refusal(name: &'static str, detail: impl Into<String>) -> AgentRefusal {
    AgentRefusal {
        name,
        detail: detail.into(),
    }
}

/// The backend the operator switch names. Empty is Docker, the default.
pub fn selected_agent_backend(config: &SandboxConfig) -> Result<AgentBackend, AgentRefusal> {
    match config.agent_backend.as_str() {
        "" | AGENT_BACKEND_DOCKER => Ok(AgentBackend::Docker),
        AGENT_BACKEND_FASTENV => Ok(AgentBackend::Fastenv),
        other => Err(refusal(
            "agent-backend-unknown",
            format!(
                "the agent sandbox switch names {other:?}; it takes `{AGENT_BACKEND_DOCKER}` (the default) or \
                 `{AGENT_BACKEND_FASTENV}`"
            ),
        )),
    }
}

/// What workctl may do for a run under this config: `Ok(Docker)` runs the Docker sandbox exactly as before. A
/// selected native sandbox is decided by `native_ready`, the native readiness check, and is refused by name when
/// it is not ready. A ready provider is `Ok(Fastenv)`: its `NativeAgentHost` exists (`native_agent_wire`), and the
/// caller must run the turn on it (`native_agent_turn::run_turn`) or refuse by name. Nothing here returns Docker for a config
/// that selected fastenv, and a caller must never treat `Ok(Fastenv)` as `Ok(Docker)`.
pub fn agent_route(
    config: &SandboxConfig,
    native_ready: impl FnOnce() -> Result<(), String>,
) -> Result<AgentBackend, AgentRefusal> {
    match selected_agent_backend(config)? {
        AgentBackend::Docker => Ok(AgentBackend::Docker),
        AgentBackend::Fastenv => {
            let why = match native_ready() {
                Err(piece) => refusal(
                    "native-agent-not-ready",
                    format!(
                        "the operator switch selects it (workctl sandbox set --agent-backend fastenv) and the \
                         native provider is not ready: {piece}"
                    ),
                ),
                Ok(()) => return Ok(AgentBackend::Fastenv),
            };
            #[cfg(test)]
            if defeat() == Defeat::FallBackToDocker {
                return Ok(AgentBackend::Docker);
            }
            Err(why)
        }
    }
}

/// The refusal for a selected native sandbox reached with no vendor login profile (a run that names no vendor).
pub fn no_vendor_profile() -> AgentRefusal {
    refusal(
        "vendor-has-no-login-profile",
        "the vendor declares no login profile, so the hosts it needs are unknown",
    )
}

/// The refusal for a read-only review run on the native sandbox. The turn's worktree copy is written back, so a
/// read-only run is not served.
pub fn read_only_not_served() -> AgentRefusal {
    refusal(
        "read-only-not-served",
        "a read-only review run is not served by the native agent sandbox: its worktree copy is written back. \
         Clear the switch to review on the Docker sandbox",
    )
}

/// The native readiness of the installed provider for an agent job: the CI readiness, then the agent profile and
/// the vendor endpoint. The first missing piece is the error.
pub fn agent_readiness(probe: &crate::native_wire::Probe) -> Result<(), String> {
    let ready = crate::native_wire::readiness(probe)?;
    if !ready
        .capabilities
        .profiles
        .iter()
        .any(|p| p == NATIVE_AGENT_PROFILE)
    {
        return Err(format!(
            "missing piece: server profile `{NATIVE_AGENT_PROFILE}`"
        ));
    }
    if !ready
        .capabilities
        .egress_endpoints
        .iter()
        .any(|e| e == VENDOR_ENDPOINT)
    {
        return Err(format!(
            "missing piece: the relay endpoint `{VENDOR_ENDPOINT}` of class `{VENDOR_ENDPOINT_CLASS}`"
        ));
    }
    if let Err(piece) = crate::native_agent_wire::agent_host_support(&ready.capabilities) {
        return Err(format!("missing piece: {piece}"));
    }
    // A turn mounts volumes and reads the edits back, so those frames must be served too.
    if let Err(piece) = crate::native_agent_volume_wire::volume_host_support(&ready.capabilities) {
        return Err(format!("missing piece: {piece}"));
    }
    if !ready.capabilities.lists("agent_volume_read") {
        return Err("missing piece: server operation `agent_volume_read`".into());
    }
    Ok(())
}

/// How the vendor's login reaches the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialDelivery {
    /// The login file copied into the job's private login home volume. The agent can read its own login, as in
    /// the Docker sandbox. P10 is not claimed.
    PrivateLoginCopy,
    /// CCSD's monitored proxy. Refused: ctl holds no binding or monitor proof.
    MonitoredProxy,
}

impl CredentialDelivery {
    /// The exposure model, as a run record and a refusal state it.
    pub fn exposure(&self) -> &'static str {
        match self {
            CredentialDelivery::PrivateLoginCopy => {
                "private login copy: the vendor login file sits in the job's private login home, and the agent \
                 can read its own login (the Docker sandbox's model); the P10 agent-secret guarantee is not \
                 advertised"
            }
            CredentialDelivery::MonitoredProxy => {
                "monitored proxy (P10): not served, no binding or monitor proof"
            }
        }
    }
}

/// Everything a native agent turn is built from.
#[derive(Clone)]
pub struct AgentJobSpec<'a> {
    pub config: &'a SandboxConfig,
    /// The vendor's login profile. A vendor with none is refused: its hosts are unknown.
    pub profile: Option<&'a AuthProfile>,
    pub vendor_argv: Vec<String>,
    /// The worktree the turn edits, an absolute host path.
    pub worktree: &'a Path,
    /// The provider volume holding this worktree's isolated copy, as the operator approved it.
    pub worktree_volume: String,
    /// The provider volume holding the job's private login home.
    pub login_volume: String,
    pub head_sha: String,
    pub grant: NativeGrant,
    pub controller_epoch: NonZeroU64,
    pub image_repository: String,
    pub image_digest: String,
    pub uid: u32,
    pub gid: u32,
    pub wall_clock_secs: u64,
    pub credential: CredentialDelivery,
    /// The caller's environment, to see a raw key that is set.
    pub host_env: &'a dyn Fn(&str) -> Option<String>,
}

/// A native agent job request: the native job and what the agent sandbox adds to it.
#[derive(Debug, Clone)]
pub struct NativeAgentRequest {
    pub job: NativeCiRequest,
    pub vendor: String,
    /// The hosts the vendor needs through [`VENDOR_ENDPOINT`].
    pub hosts: Vec<String>,
    pub credential: CredentialDelivery,
    /// The variables that carry an API key for this vendor. None may appear in the job's environment.
    pub api_key_env: Vec<String>,
}

/// The loopback proxy URL the job's vendor CLI uses.
pub fn proxy_url() -> String {
    format!("http://127.0.0.1:{VENDOR_PROXY_PORT}")
}

fn clean_abs(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

/// Build the request for one native agent turn, or refuse it by name before any side effect.
pub fn build_request(spec: &AgentJobSpec<'_>) -> Result<NativeAgentRequest, AgentRefusal> {
    if selected_agent_backend(spec.config)? != AgentBackend::Fastenv {
        return Err(refusal(
            "agent-backend-not-selected",
            "the operator switch does not select the native agent sandbox; Docker is the default",
        ));
    }
    let Some(profile) = spec.profile else {
        return Err(refusal(
            "vendor-has-no-login-profile",
            "the vendor declares no login profile, so the hosts it needs are unknown",
        ));
    };
    let c = spec.config;
    if !c.docker_args.is_empty() {
        return Err(refusal(
            "docker-only-setting",
            "--arg passes docker flags, and a native job has no docker argv",
        ));
    }
    if !(c.network.is_empty() || c.network == "none") {
        return Err(refusal(
            "broader-network",
            format!(
                "--network {} asks for a network, and a native agent job's only egress is the `{VENDOR_ENDPOINT}` \
                 endpoint",
                c.network
            ),
        ));
    }
    if c.nested_containers {
        return Err(refusal(
            "docker-only-setting",
            "--nested-containers is a Docker sandbox grant; a native agent job gets no sibling-launch authority",
        ));
    }
    if !c.cargo_registry.is_empty() {
        return Err(refusal(
            "host-mount-not-approved",
            "--cargo-registry mounts a host directory, and a native agent job mounts only its worktree and its \
             login home",
        ));
    }
    if spec.worktree_volume.is_empty() || spec.login_volume.is_empty() {
        return Err(refusal(
            "worktree-not-isolated",
            "the job needs its own worktree volume and its own login home volume",
        ));
    }
    if !clean_abs(spec.worktree) {
        return Err(refusal(
            "worktree-not-isolated",
            format!(
                "worktree {} is not a clean absolute path",
                spec.worktree.display()
            ),
        ));
    }
    let mut hosts: Vec<String> = Vec::new();
    for h in profile.egress_hosts.iter().chain(c.egress_hosts.iter()) {
        if !hosts.contains(h) {
            hosts.push(h.clone());
        }
    }
    let mut env: Vec<(String, String)> = vec![
        ("HOME".into(), LOGIN_HOME.into()),
        ("HTTPS_PROXY".into(), proxy_url()),
        ("https_proxy".into(), proxy_url()),
    ];
    env.extend(profile.container_env.iter().cloned());
    #[cfg(test)]
    if defeat() == Defeat::RawCredentialFallback {
        // The defeat: copy every raw key the host holds into the job instead of refusing.
        for name in profile.api_key_env.iter().chain(c.env.iter()) {
            if let Some(v) = (spec.host_env)(name) {
                env.push((name.clone(), v));
            }
        }
    }
    let request = NativeAgentRequest {
        job: NativeCiRequest {
            sha: spec.head_sha.clone(),
            grant: spec.grant.clone(),
            controller_epoch: spec.controller_epoch,
            image_digest: spec.image_digest.clone(),
            image_repository: spec.image_repository.clone(),
            command: spec.vendor_argv.clone(),
            env,
            profile: NATIVE_AGENT_PROFILE.into(),
            mounts: vec![
                NativeMount {
                    volume: spec.worktree_volume.clone(),
                    path: STABLE_WORKDIR.into(),
                    read_only: false,
                },
                NativeMount {
                    volume: spec.login_volume.clone(),
                    path: LOGIN_HOME.into(),
                    read_only: false,
                },
            ],
            egress: vec![VENDOR_ENDPOINT.into()],
            uid: spec.uid,
            gid: spec.gid,
            memory_bytes: AGENT_MEMORY_BYTES,
            storage_bytes: AGENT_STORAGE_BYTES,
            pids: Some(AGENT_PIDS),
            wall_clock_secs: spec.wall_clock_secs,
            nested_containers: false,
        },
        vendor: profile.vendor.clone(),
        hosts,
        credential: spec.credential,
        api_key_env: profile.api_key_env.clone(),
    };
    // A raw key that is set, or any forwarded variable, makes this a raw-key client.
    #[cfg(test)]
    let raw_check = defeat() != Defeat::RawCredentialFallback;
    #[cfg(not(test))]
    let raw_check = true;
    if raw_check {
        if let Some(name) = profile
            .api_key_env
            .iter()
            .find(|n| (spec.host_env)(n).is_some_and(|v| !v.is_empty()))
        {
            return Err(refusal(
                "raw-key-client",
                format!(
                    "{name} is set, and the native agent sandbox uses the vendor login, never an API key. Unset \
                     it and sign in with the vendor CLI"
                ),
            ));
        }
        if !c.env.is_empty() {
            return Err(refusal(
                "raw-key-client",
                format!(
                    "--env forwards {} into the job, and a native agent job receives no secret by variable",
                    c.env.join(", ")
                ),
            ));
        }
    }
    accept(&request)?;
    Ok(request)
}

/// The sandbox acceptance of a native agent request, checked again right before the job starts. `Ok` only when
/// the request is the bounded, isolated, login-only shape [`build_request`] makes.
pub fn accept(r: &NativeAgentRequest) -> Result<(), AgentRefusal> {
    if r.credential == CredentialDelivery::MonitoredProxy {
        return Err(refusal(
            "monitored-proxy-not-proven",
            "credential delivery `monitored proxy` (P10) needs CCSD's binding and monitor proof, which ctl does \
             not hold; the login is never copied in its place",
        ));
    }
    #[cfg(test)]
    let raw_check = defeat() != Defeat::RawCredentialFallback;
    #[cfg(not(test))]
    let raw_check = true;
    if raw_check {
        if let Some((k, _)) = r.job.env.iter().find(|(k, _)| r.api_key_env.contains(k)) {
            return Err(refusal(
                "raw-key-client",
                format!("the job environment carries {k}, an API key variable"),
            ));
        }
    }
    if r.job.profile != NATIVE_AGENT_PROFILE {
        return Err(refusal(
            "profile-not-admitted",
            format!(
                "profile {} is not the native agent profile `{NATIVE_AGENT_PROFILE}`",
                r.job.profile
            ),
        ));
    }
    // A root uid or gid is refused by the native admission (`native_ci::admit`, field `user`).
    if r.job.nested_containers {
        return Err(refusal(
            "docker-only-setting",
            "a native agent job gets no nested containers",
        ));
    }
    #[cfg(test)]
    let net_check = defeat() != Defeat::BroaderNetwork;
    #[cfg(not(test))]
    let net_check = true;
    if net_check {
        if r.job.egress != [VENDOR_ENDPOINT.to_string()] {
            return Err(refusal(
                "broader-network",
                format!(
                    "the job asks for egress {:?}; its only egress is `{VENDOR_ENDPOINT}`",
                    r.job.egress
                ),
            ));
        }
        if let Some(h) = r
            .hosts
            .iter()
            .find(|h| !VENDOR_CONNECT_HOSTS.contains(&h.as_str()))
        {
            return Err(refusal(
                "connect-host-not-settled",
                format!(
                    "{} needs {h}, which is not on the settled vendor CONNECT list",
                    r.vendor
                ),
            ));
        }
        let proxy = proxy_url();
        if !r
            .job
            .env
            .iter()
            .any(|(k, v)| k == "HTTPS_PROXY" && *v == proxy)
        {
            return Err(refusal(
                "broader-network",
                format!("the job's HTTPS_PROXY is not the loopback vendor endpoint {proxy}"),
            ));
        }
    }
    let paths: Vec<&str> = r.job.mounts.iter().map(|m| m.path.as_str()).collect();
    if paths != [STABLE_WORKDIR, LOGIN_HOME] {
        return Err(refusal(
            "worktree-not-isolated",
            format!(
                "the job mounts {paths:?}; it mounts exactly its worktree at {STABLE_WORKDIR} and its login home at \
                 {LOGIN_HOME}"
            ),
        ));
    }
    Ok(())
}

/// How the provider declares a relay endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointDecl {
    pub class: String,
    pub hosts: Vec<String>,
}

/// Check the provider's declaration of [`VENDOR_ENDPOINT`] against what the job needs: the class is
/// `vendor_connect`, it declares no host off the settled list, and it declares every host the vendor needs.
pub fn check_endpoint(decl: &EndpointDecl, needed: &[String]) -> Result<(), AgentRefusal> {
    if decl.class != VENDOR_ENDPOINT_CLASS {
        return Err(refusal(
            "endpoint-class-not-vendor-connect",
            format!(
                "the provider's `{VENDOR_ENDPOINT}` endpoint is class {:?}, not `{VENDOR_ENDPOINT_CLASS}`",
                decl.class
            ),
        ));
    }
    if let Some(h) = decl
        .hosts
        .iter()
        .find(|h| !VENDOR_CONNECT_HOSTS.contains(&h.as_str()))
    {
        return Err(refusal(
            "endpoint-wider-than-settled",
            format!(
                "the provider's `{VENDOR_ENDPOINT}` endpoint declares {h}, which is not settled"
            ),
        ));
    }
    if let Some(h) = needed.iter().find(|h| !decl.hosts.contains(h)) {
        return Err(refusal(
            "endpoint-missing-host",
            format!("the provider's `{VENDOR_ENDPOINT}` endpoint does not declare {h}"),
        ));
    }
    Ok(())
}

/// The native provider, as an agent turn needs it: the CI lifecycle and three more facts.
pub trait NativeAgentHost: NativeCiHost {
    /// The provider's declaration of a relay endpoint.
    fn endpoint(&self, name: &str) -> Result<EndpointDecl, HostError>;
    /// The job's stdout, once it exited. `None` when there is none to read.
    fn output(&self, id: &str) -> Result<Option<Vec<u8>>, HostError>;
    /// Remove the job and everything it started.
    fn remove(&self, id: &str) -> Result<(), HostError>;
    /// The pids still alive under the job, after removal. Empty means the subtree is gone.
    fn descendants(&self, id: &str) -> Result<Vec<u32>, HostError>;
}

/// Whether the job's whole process tree was shown gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cleanup {
    /// Nothing was started.
    NotStarted,
    /// Removed, and the descendant inventory is empty.
    Clean,
    /// Processes survived the removal.
    Survivors(Vec<u32>),
    /// The removal or the inventory failed, so nobody can say.
    Unconfirmed(String),
}

/// What a native agent turn is. Only a reply with a bound exit, its output and a clean subtree is a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeAgentOutcome {
    /// Refused before any side effect.
    Refused(AgentRefusal),
    /// The job started (or was cancelled before it could). `job` is the lifecycle outcome.
    Finished {
        job: NativeCiOutcome,
        stdout: Option<Vec<u8>>,
        cleanup: Cleanup,
    },
}

impl NativeAgentOutcome {
    /// The vendor's stdout, when the turn is a trustworthy reply: an exit observed and bound to this request, its
    /// output read, and the subtree shown gone.
    pub fn reply(&self) -> Option<&[u8]> {
        match self {
            NativeAgentOutcome::Finished {
                job: NativeCiOutcome::Passed(_) | NativeCiOutcome::Failed { .. },
                stdout: Some(out),
                cleanup: Cleanup::Clean,
            } => Some(out),
            _ => None,
        }
    }
}

/// Run one native agent turn. See the module comment for the rules.
pub fn run_native_agent_turn(
    host: &dyn NativeAgentHost,
    request: &NativeAgentRequest,
    approval: &NativeApproval,
    env: &RunEnv<'_>,
) -> NativeAgentOutcome {
    if let Err(r) = accept(request) {
        return NativeAgentOutcome::Refused(r);
    }
    #[cfg(test)]
    let endpoint_check = defeat() != Defeat::BroaderNetwork;
    #[cfg(not(test))]
    let endpoint_check = true;
    if endpoint_check {
        let decl = match host.endpoint(VENDOR_ENDPOINT) {
            Ok(d) => d,
            Err(e) => {
                return NativeAgentOutcome::Refused(refusal(
                    "endpoint-not-declared",
                    format!("the provider does not declare `{VENDOR_ENDPOINT}`: {e:?}"),
                ))
            }
        };
        if let Err(r) = check_endpoint(&decl, &request.hosts) {
            return NativeAgentOutcome::Refused(r);
        }
    }
    let job = run_native_ci_job(host, &request.job, approval, env);
    if let NativeCiOutcome::Refused { field, reason } = &job {
        return NativeAgentOutcome::Refused(AgentRefusal {
            name: "native-admission",
            detail: format!("{field}: {reason}"),
        });
    }
    if matches!(job, NativeCiOutcome::Cancelled { started: false, .. }) {
        return NativeAgentOutcome::Finished {
            job,
            stdout: None,
            cleanup: Cleanup::NotStarted,
        };
    }
    let id = request.job.job_id();
    let stdout = match &job {
        NativeCiOutcome::Passed(_) | NativeCiOutcome::Failed { .. } => {
            host.output(&id).ok().flatten()
        }
        _ => None,
    };
    let cleanup = clean_up(host, &id);
    NativeAgentOutcome::Finished {
        job,
        stdout,
        cleanup,
    }
}

fn clean_up(host: &dyn NativeAgentHost, id: &str) -> Cleanup {
    if let Err(e) = host.remove(id) {
        return Cleanup::Unconfirmed(format!("remove failed: {e:?}"));
    }
    #[cfg(test)]
    if defeat() == Defeat::SkipChildInventory {
        return Cleanup::Clean;
    }
    match host.descendants(id) {
        Ok(pids) if pids.is_empty() => Cleanup::Clean,
        Ok(pids) => Cleanup::Survivors(pids),
        Err(e) => Cleanup::Unconfirmed(format!("the descendant inventory failed: {e:?}")),
    }
}

/// A deliberately broken agent sandbox, for the defeat runs. Test builds only.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Defeat {
    #[default]
    None,
    /// A selected native sandbox that refuses falls back to Docker.
    FallBackToDocker,
    /// A raw-key client is served by copying the key into the job.
    RawCredentialFallback,
    /// The single-endpoint, settled-host and provider-declaration checks are skipped.
    BroaderNetwork,
    /// Cleanup reports clean without reading the descendant inventory.
    SkipChildInventory,
}

#[cfg(test)]
thread_local! {
    pub(crate) static DEFEAT: std::cell::Cell<Defeat> = const { std::cell::Cell::new(Defeat::None) };
}

#[cfg(test)]
fn defeat() -> Defeat {
    DEFEAT.with(|d| d.get())
}

#[cfg(test)]
#[path = "native_agent_tests.rs"]
pub(crate) mod native_agent_tests;
