//! The customer deployment executor: an admitted `deployment` request becomes one new generation of a customer
//! application on the native provider, and its route is promoted only after readiness and, in production, an
//! operator approval (`platform/docs/architecture.md`, "Customer deployments on the native provider"; feature
//! `platform-customer-deploy-executor`).
//!
//! It implements `executor::Executor`, so the dispatcher (`dispatch.rs`) owns every policy question: when to
//! submit, retry, cancel, and what a report means for the request. This module holds the deployment semantics.
//!
//! - **What a request names.** `repository`, `commit_sha` and `artifact_digest`, as before. Everything else comes
//!   from the retained source and the operator. The retained snapshot carries `superfield.deploy.json`, the
//!   deployment manifest: provider, tier, services (profile, command, resources, endpoints, health), volumes, the
//!   route, the database attachment and the rollback target. The operator's policy (`PLATFORM_DEPLOY_POLICY`)
//!   bounds every field. A manifest that asks for more than the policy allows is refused.
//! - **Source-bound artifact.** The artifact digest is trusted only with a build provenance statement signed by a
//!   builder the operator trusts. The statement binds the digest to the tenant, repository, commit and retained
//!   manifest digest. A caller's SHA and digest pair, with no statement or with a statement for another commit, is
//!   refused before the provider is called.
//! - **Generations.** Each deployment is a new generation, started beside the promoted one under its own service
//!   names. The route (`<data>/deployments/routes/<domain>.json`) moves only after every service of the new
//!   generation passes its readiness gate. A failed gate stops the new generation by exact incarnation and leaves
//!   the route where it was. A writable volume has one writer, so a generation that shares one with the promoted
//!   generation stops it first. That outage is recorded, and a failed gate restores the previous generation.
//! - **Production.** A production deployment needs an operator approval proof (`melt-runbook`'s target-bound
//!   `prod:authorize-cutover` approval) for this artifact digest. It is verified at admission and again, and spent
//!   once, at promotion. A schema change needs the master seed run as a pre-rollout job. A schema version never
//!   goes down. Data moves are offline, and the manifest cannot ask for an online one.
//! - **Tenants.** A domain belongs to one organisation. A volume belongs to one project. Service and volume names
//!   at the provider derive from a hash, so one tenant's name is never another's.
//! - **Where customer code runs.** In the provider, never in this process.
//!
//! What was not observed: a real container, a real customer image, a real route carrying traffic, a database
//! credential for the application (the provider activates none), and the real fastenv server. See the
//! architecture document for the recorded limits.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use melt_runbook::auth::{ApprovalTarget, OperatorVerifier};
use melt_runtime::native_app::{AppHealth, AppHost, AppObservation, AppProbe, AppSpec, AppVolume};
use melt_runtime::native_job::{JobError, JobExit, JobPhase, NativeJobs};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

mod live;
mod operator;
pub use live::{resolve, TelemetryEnroller};
use live::{HealthState, RollbackState};

use crate::executor::{
    Artifact, Configured, Executor, Inventory, Lookup, Operation, Report, Submit,
};

/// The manifest's path in the retained source.
pub const MANIFEST_PATH: &str = "superfield.deploy.json";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const STOP_GRACE_SECS: u64 = 5;
/// The credential mode a project database attachment activates (`credentials.mode` of the fastenv service seam).
const POSTGRES_CREDENTIAL_MODE: &str = "ccsd-proxy";
/// The domain-separation prefix of a build provenance signature.
const PROVENANCE_DOMAIN: &[u8] = b"superfield-build-provenance/1\n";
const PROVENANCE_SCHEMA: &str = "superfield-build-provenance/1";
/// A statement may not claim a build further in the future than this.
const FUTURE_SKEW_SECS: u64 = 300;
/// Endpoint names that reach the control plane. No policy may grant one to a customer workload.
const CONTROL_PLANE_ENDPOINTS: &[&str] = &[
    "platform-api",
    "platform-db",
    "platform-worker",
    "platform-edge",
    "fastenv-socket",
    "ccsd",
];
/// The optional org VM tier of fastenv (`crates/fastenv/docs/ext-vm-design.md`). No provider lists it and multi-org
/// hosting is refused until `platform-org-vm-acceptance` observes it on real VMs (`platform/docs/architecture.md`,
/// "Org VM acceptance"). A policy may not offer it and a manifest that asks for it is refused by name, before
/// anything reaches the provider. It never falls back to another tier.
pub const ORG_VM_PROFILE: &str = "org-vm";
/// The refusal code of a request for the org VM tier.
pub const ORG_VM_REFUSAL: &str = "deploy_profile_unsupported";
/// The action, step and environment of the runbook gate that authorizes a production cutover.
const APPROVAL_ACTION: &str = "attest";
const APPROVAL_STEP: &str = "prod:authorize-cutover";
const APPROVAL_ENV: &str = "prod";

fn is_label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn sha_hex(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

// ---- The operator's policy ----

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Builder {
    pub id: String,
    /// The Ed25519 public key, 64 hex characters.
    pub public_key: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductionPolicy {
    /// The runbook the approval names.
    pub runbook: String,
    /// The scope the approving operator must hold.
    #[serde(default = "cutover")]
    pub scope: String,
}

fn cutover() -> String {
    "cutover".into()
}

fn default_services() -> usize {
    4
}

fn default_volumes() -> usize {
    2
}

fn default_deadline() -> u64 {
    30
}

/// What the operator allows a customer deployment to ask for.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub providers: Vec<String>,
    pub profiles: Vec<String>,
    /// Registry paths a customer artifact may live under.
    pub artifact_repositories: Vec<String>,
    #[serde(default)]
    pub ingress: Vec<String>,
    #[serde(default)]
    pub egress: Vec<String>,
    pub max_memory_bytes: u64,
    #[serde(default)]
    pub max_cpus: Option<f64>,
    #[serde(default)]
    pub max_pids: Option<u64>,
    #[serde(default = "default_services")]
    pub max_services: usize,
    #[serde(default = "default_volumes")]
    pub max_volumes: usize,
    pub trusted_builders: Vec<Builder>,
    /// Platform's own release images. A customer deployment never runs one.
    #[serde(default)]
    pub platform_image_digests: Vec<String>,
    /// Every route domain ends in `.<domain_suffix>`.
    pub domain_suffix: String,
    #[serde(default = "default_deadline")]
    pub health_deadline_secs: u64,
    #[serde(default)]
    pub production: Option<ProductionPolicy>,
    /// Failed health checks in a row, after promotion, before the route is suspended and the rollback starts.
    #[serde(default = "default_unhealthy_checks")]
    pub unhealthy_checks_before_rollback: u32,
}

fn default_unhealthy_checks() -> u32 {
    2
}

impl Policy {
    pub fn parse(text: &str) -> Result<Policy, String> {
        let p: Policy = serde_json::from_str(text).map_err(|e| format!("deploy policy: {e}"))?;
        let at = |why: &str| format!("deploy policy: {why}");
        if p.providers.is_empty() || p.providers.iter().any(|x| x != "fastenv") {
            return Err(at("providers must be [\"fastenv\"]"));
        }
        if p.profiles.is_empty() {
            return Err(at("profiles must name at least one profile"));
        }
        if p.profiles.iter().any(|x| x == ORG_VM_PROFILE) {
            return Err(at(&format!(
                "profile {ORG_VM_PROFILE:?} cannot be offered: no provider lists the org VM tier and multi-org hosting is refused (platform-org-vm-acceptance)"
            )));
        }
        if p.artifact_repositories.is_empty() {
            return Err(at("artifact_repositories must name at least one path"));
        }
        for name in p.ingress.iter().chain(p.egress.iter()) {
            if CONTROL_PLANE_ENDPOINTS.contains(&name.as_str()) {
                return Err(at(&format!(
                    "{name:?} reaches the control plane and cannot be granted to a customer workload"
                )));
            }
            if !is_label(name) {
                return Err(at(&format!("{name:?} is not an endpoint name")));
            }
        }
        if p.max_memory_bytes == 0 || p.max_services == 0 {
            return Err(at("max_memory_bytes and max_services must be set"));
        }
        if p.trusted_builders.is_empty() {
            return Err(at("trusted_builders must name at least one builder"));
        }
        for b in &p.trusted_builders {
            if !is_label(&b.id) || !is_hex(&b.public_key, 64) {
                return Err(at(&format!(
                    "builder {:?} needs a label id and a 32-byte hex public key",
                    b.id
                )));
            }
        }
        for d in &p.platform_image_digests {
            if !d.strip_prefix("sha256:").is_some_and(|h| is_hex(h, 64)) {
                return Err(at(
                    "platform_image_digests are sha256: and 64 hex characters",
                ));
            }
        }
        if p.domain_suffix.is_empty()
            || !p
                .domain_suffix
                .split('.')
                .all(|l| !l.is_empty() && is_label(l))
        {
            return Err(at("domain_suffix must be a DNS name in lower case"));
        }
        if !(1..=600).contains(&p.health_deadline_secs) {
            return Err(at("health_deadline_secs must be from 1 to 600"));
        }
        if !(1..=live::MAX_UNHEALTHY_CHECKS).contains(&p.unhealthy_checks_before_rollback) {
            return Err(at("unhealthy_checks_before_rollback must be from 1 to 100"));
        }
        Ok(p)
    }
}

// ---- The manifest ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    Staging,
    Production,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactDecl {
    pub repository: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthDecl {
    /// `tcp` or `http`.
    pub kind: String,
    pub port: u16,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeDecl {
    pub name: String,
    pub path: String,
    /// Attach a volume that already exists, by its provider name. It must belong to this project.
    #[serde(default)]
    pub existing: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceDecl {
    pub name: String,
    pub profile: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub egress: Vec<String>,
    #[serde(default)]
    pub ingress: Vec<String>,
    pub memory_bytes: u64,
    #[serde(default)]
    pub cpus: Option<f64>,
    #[serde(default)]
    pub pids: Option<u64>,
    #[serde(default)]
    pub health: Option<HealthDecl>,
    #[serde(default)]
    pub volumes: Vec<VolumeDecl>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteDecl {
    pub domain: String,
    pub service: String,
    pub endpoint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataMove {
    #[serde(rename = "none")]
    None,
    /// A background worker moves data in bounded batches, offline from the rollout.
    #[serde(rename = "offline-worker")]
    OfflineWorker,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseDecl {
    /// `volume` (a database kept on a project volume) or `project-postgres` (the project's Postgres, reached with a
    /// credential the provider activates for the service: `credentials.activation`, mode `ccsd-proxy`). Where the
    /// provider offers no activation a `project-postgres` attachment is refused by name.
    pub kind: String,
    #[serde(default)]
    pub volume: Option<String>,
    /// For `project-postgres`: the services that receive the credential. Empty means every service. The master seed
    /// job always receives it.
    #[serde(default)]
    pub services: Vec<String>,
    pub schema_version: u64,
    pub data_move: DataMove,
    /// The master seed, run as a pre-rollout job when the schema version rises.
    #[serde(default)]
    pub seed_command: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackDecl {
    /// `previous` keeps the previous generation as the rollback target. `none` keeps none.
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    pub environment: Environment,
    pub provider: String,
    pub tier: String,
    pub artifact: ArtifactDecl,
    pub services: Vec<ServiceDecl>,
    pub route: RouteDecl,
    #[serde(default)]
    pub database: Option<DatabaseDecl>,
    pub rollback: RollbackDecl,
}

fn secret_name(k: &str) -> bool {
    let u = k.to_ascii_uppercase();
    ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "KEY", "CREDENTIAL"]
        .iter()
        .any(|w| u.contains(w))
        || u.starts_with("PLATFORM_")
}

impl Manifest {
    /// Check the manifest against the policy. Answers a refusal code and detail, or `Ok`.
    pub fn admit(&self, policy: &Policy, artifact_digest: &str) -> Result<(), String> {
        let bad = |why: String| Err(format!("deploy_policy_refused: {why}"));
        if !is_label(&self.name) {
            return bad("name must be a lower-case label".into());
        }
        // The org VM tier is refused by name before any policy check, so no policy and no fallback admits it.
        let org_vm_field = if self.tier == ORG_VM_PROFILE {
            Some("tier".to_string())
        } else {
            self.services
                .iter()
                .find(|s| s.profile == ORG_VM_PROFILE)
                .map(|s| format!("services.{}.profile", s.name))
        };
        if let Some(field) = org_vm_field {
            return Err(format!(
                "{ORG_VM_REFUSAL}: {field}: profile:{ORG_VM_PROFILE} is listed by no provider and multi-org org VM hosting is refused (missing profile:{ORG_VM_PROFILE})"
            ));
        }
        if !policy.providers.contains(&self.provider) {
            return bad(format!("provider {:?} is not offered", self.provider));
        }
        if self.tier != "grant" {
            return bad(format!(
                "tier {:?} is not offered; only grant is",
                self.tier
            ));
        }
        let repo = &self.artifact.repository;
        let under = policy
            .artifact_repositories
            .iter()
            .any(|p| repo == p || repo.starts_with(&format!("{p}/")));
        if !under || repo.contains("..") || repo.contains('@') || repo.contains(':') {
            return bad(format!(
                "artifact repository {repo:?} is not under an allowed registry path and is named without a tag"
            ));
        }
        if !crate::defeat::on(crate::defeat::Hook::AllowPlatformSelfImage)
            && policy
                .platform_image_digests
                .iter()
                .any(|d| d == artifact_digest)
        {
            return Err(
                "deploy_self_image_refused: Platform's own image is not a customer artifact".into(),
            );
        }
        if self.services.is_empty() || self.services.len() > policy.max_services {
            return bad(format!("services must number 1 to {}", policy.max_services));
        }
        let mut names = BTreeSet::new();
        let mut volumes = BTreeSet::new();
        for s in &self.services {
            let at = |why: &str| format!("services.{}: {why}", s.name);
            if !is_label(&s.name) || !names.insert(s.name.clone()) {
                return bad(at("the name must be a unique lower-case label"));
            }
            if !policy.profiles.contains(&s.profile) {
                return bad(at(&format!("profile {:?} is not offered", s.profile)));
            }
            if s.command.is_empty() {
                return bad(at("an explicit command is required"));
            }
            if s.memory_bytes == 0 || s.memory_bytes > policy.max_memory_bytes {
                return bad(at(&format!(
                    "memory_bytes must be from 1 to {}",
                    policy.max_memory_bytes
                )));
            }
            if let (Some(c), max) = (s.cpus, policy.max_cpus) {
                if c <= 0.0 || max.is_some_and(|m| c > m) {
                    return bad(at("cpus exceeds what is offered"));
                }
            }
            if let (Some(p), Some(max)) = (s.pids, policy.max_pids) {
                if p == 0 || p > max {
                    return bad(at("pids exceeds what is offered"));
                }
            }
            if let Some(e) = s.egress.iter().find(|e| !policy.egress.contains(e)) {
                return bad(at(&format!("egress endpoint {e:?} is not offered")));
            }
            if let Some(e) = s.ingress.iter().find(|e| !policy.ingress.contains(e)) {
                return bad(at(&format!("ingress endpoint {e:?} is not offered")));
            }
            if let Some(k) = s.env.keys().find(|k| secret_name(k)) {
                return bad(at(&format!(
                    "env {k:?} looks like a secret or a Platform setting; a manifest carries neither"
                )));
            }
            if let Some(h) = &s.health {
                match (h.kind.as_str(), &h.path) {
                    ("tcp", None) => {}
                    ("http", Some(p)) if p.starts_with('/') => {}
                    _ => {
                        return bad(at(
                            "health is tcp with no path, or http with an absolute path",
                        ))
                    }
                }
            }
            let mut paths = BTreeSet::new();
            for v in &s.volumes {
                if !is_label(&v.name)
                    || !v.path.starts_with('/')
                    || v.path.contains("..")
                    || !paths.insert(v.path.clone())
                {
                    return bad(at("a volume needs a label name and a unique absolute path"));
                }
                volumes.insert(v.name.clone());
            }
        }
        if volumes.len() > policy.max_volumes {
            return bad(format!(
                "volumes must number at most {}",
                policy.max_volumes
            ));
        }
        // The route.
        let Some(routed) = self.services.iter().find(|s| s.name == self.route.service) else {
            return bad("route.service names no service".into());
        };
        if routed.health.is_none() {
            return bad(
                "the routed service needs a health probe; a route is promoted on readiness".into(),
            );
        }
        if !routed.ingress.contains(&self.route.endpoint) {
            return bad("route.endpoint is not an ingress endpoint of the routed service".into());
        }
        let suffix = format!(".{}", policy.domain_suffix);
        let d = &self.route.domain;
        let label = d.strip_suffix(&suffix).unwrap_or("");
        if !label.split('.').all(is_label) || label.is_empty() {
            return bad(format!(
                "route.domain must be a name under {:?}",
                policy.domain_suffix
            ));
        }
        // The database.
        if let Some(db) = &self.database {
            match db.kind.as_str() {
                "volume" => {
                    if !db.volume.as_ref().is_some_and(|v| volumes.contains(v)) {
                        return bad("database.volume must name a declared volume".into());
                    }
                }
                "project-postgres" => {
                    if db.volume.is_some() {
                        return bad("database.volume is for kind volume only".into());
                    }
                    let names: BTreeSet<&str> =
                        self.services.iter().map(|s| s.name.as_str()).collect();
                    if db.services.iter().any(|n| !names.contains(n.as_str())) {
                        return bad("database.services must name declared services".into());
                    }
                }
                other => return bad(format!("database.kind {other:?} is not offered")),
            }
            if db.schema_version == 0 {
                return bad("database.schema_version starts at 1".into());
            }
        }
        match self.rollback.target.as_str() {
            "previous" | "none" => {}
            other => return bad(format!("rollback.target {other:?} is not previous or none")),
        }
        if self.environment == Environment::Production && policy.production.is_none() {
            return bad("this operator offers no production environment".into());
        }
        Ok(())
    }

    /// The writable volume names the manifest declares, with the services that mount each.
    fn volume_decls(&self) -> Vec<&VolumeDecl> {
        self.services
            .iter()
            .flat_map(|s| s.volumes.iter())
            .collect()
    }
}

// ---- Build provenance ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvenancePayload {
    schema: String,
    artifact_digest: String,
    tenant_id: String,
    repository: String,
    commit_sha: String,
    manifest_digest: String,
    builder: String,
    built_at: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvenanceFile {
    payload: ProvenancePayload,
    /// Hex Ed25519 signature over [`PROVENANCE_DOMAIN`] and the payload's JSON.
    signature: String,
}

/// The message a builder signs for `payload`. Tests sign with it, as a builder would.
#[cfg(test)]
pub fn provenance_message(payload: &Value) -> Result<Vec<u8>, String> {
    let p: ProvenancePayload =
        serde_json::from_value(payload.clone()).map_err(|e| format!("provenance payload: {e}"))?;
    let mut m = PROVENANCE_DOMAIN.to_vec();
    m.extend(serde_json::to_vec(&p).map_err(|e| e.to_string())?);
    Ok(m)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Provenance {
    builder: String,
    built_at: u64,
    statement_sha256: String,
}

// ---- The records ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Admitted,
    /// The promoted generation is stopped first because the new one shares a writable volume with it.
    Handoff,
    Seeding,
    Starting,
    Promoting,
    Retiring,
    /// The new generation is stopped, and the previous one is restored when the handoff stopped it.
    Reverting,
    Done,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Svc {
    name: String,
    provider_id: String,
    incarnation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Gen {
    generation: u64,
    operation_id: String,
    artifact_digest: String,
    commit_sha: String,
    /// `starting`, `promoted`, `retired`, `failed` or `canceled`.
    status: String,
    manifest: Manifest,
    services: Vec<Svc>,
    /// The copies started to restore this generation after a failed handoff.
    #[serde(default)]
    restored_as: Vec<Svc>,
}

impl Gen {
    /// The services that run this generation now.
    fn live(&self) -> &[Svc] {
        if self.restored_as.is_empty() {
            &self.services
        } else {
            &self.restored_as
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct App {
    tenant_id: String,
    project_id: String,
    name: String,
    domain: String,
    next_generation: u64,
    route_generation: Option<u64>,
    schema_version: Option<u64>,
    active_operation: Option<String>,
    generations: Vec<Gen>,
    /// The application is being removed: its route is gone and its services are stopping.
    #[serde(default)]
    removing: bool,
    #[serde(default)]
    removed: bool,
    /// Rollbacks started after promotion, so each restored copy has a name of its own.
    #[serde(default)]
    restores: u32,
    #[serde(default)]
    rollback: Option<RollbackState>,
    #[serde(default)]
    health: HealthState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Event {
    at: u64,
    event: String,
    detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    operation_id: String,
    request_id: String,
    tenant_id: String,
    project_id: String,
    appkey: String,
    commit_sha: String,
    manifest_digest: String,
    manifest_sha256: String,
    artifact_digest: String,
    tool_version: String,
    policy_version: String,
    manifest: Manifest,
    generation: u64,
    previous_generation: Option<u64>,
    outage: bool,
    needs_seed: bool,
    phase: Phase,
    created_unix: u64,
    /// When the services were first started: the readiness deadline counts from here.
    started_unix: Option<u64>,
    outage_unix: Option<u64>,
    outage_secs: Option<u64>,
    cancel_requested: bool,
    cancel_after_promotion: bool,
    failure: Option<String>,
    provenance: Provenance,
    approval: Option<ApprovalSummary>,
    services: Vec<Svc>,
    seed: Option<Svc>,
    restore_n: u32,
    restore_unix: Option<u64>,
    restore: Vec<Svc>,
    route_promoted: bool,
    rolled_back_to: Option<u64>,
    events: Vec<Event>,
    finished: Option<Report>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ApprovalSummary {
    approver: String,
    approval_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RouteRecord {
    domain: String,
    tenant_id: String,
    project_id: String,
    app: String,
    generation: u64,
    service: String,
    endpoint: String,
    artifact_digest: String,
    promoted_unix: u64,
    /// Why the edge answers 503: the promoted version failed its health checks. `None` serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suspended: Option<String>,
}

// ---- The executor ----

pub struct DeployExecutor {
    host: Arc<dyn AppHost>,
    root: PathBuf,
    policy: Policy,
    builders: Vec<(String, Vec<u8>)>,
    verifier: Option<OperatorVerifier>,
    provenance_dir: PathBuf,
    approvals_dir: PathBuf,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// One record changes at a time.
    lock: Mutex<()>,
    /// Where an enrolled incarnation's ingest grant is made (`live.rs`). Set once by the worker.
    enroller: std::sync::OnceLock<Arc<dyn TelemetryEnroller>>,
    /// The origin deployed services send OTLP to. Without it no service is enrolled.
    telemetry_endpoint: Option<String>,
}

fn refuse(status: u16, detail: &str) -> Submit {
    Submit::Refused {
        status,
        detail: detail.into(),
    }
}

fn unsupported_text(field: &str, reason: &str, missing: &Option<String>) -> String {
    format!(
        "deploy_unsupported_by_provider: {field}: {reason}{}",
        missing
            .as_ref()
            .map(|m| format!(" (missing {m})"))
            .unwrap_or_default()
    )
}

impl DeployExecutor {
    pub fn new(
        host: Arc<dyn AppHost>,
        root: PathBuf,
        policy: Policy,
        verifier: Option<OperatorVerifier>,
    ) -> Result<DeployExecutor, String> {
        let builders = policy
            .trusted_builders
            .iter()
            .map(|b| {
                hex::decode(&b.public_key)
                    .map(|k| (b.id.clone(), k))
                    .map_err(|_| "deploy policy: builder key is not hex".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        if policy.production.is_some() && verifier.is_none() {
            return Err("a production policy needs the operator verifier".into());
        }
        let base = root.join("deployments");
        Ok(DeployExecutor {
            host,
            policy,
            builders,
            verifier,
            provenance_dir: base.join("provenance"),
            approvals_dir: base.join("approvals"),
            root,
            clock: Arc::new(crate::ci_runs::now_secs),
            lock: Mutex::new(()),
            enroller: std::sync::OnceLock::new(),
            telemetry_endpoint: None,
        })
    }

    /// Read build provenance statements and approval proofs from these directories instead of the defaults.
    pub fn with_dirs(mut self, provenance: PathBuf, approvals: PathBuf) -> DeployExecutor {
        self.provenance_dir = provenance;
        self.approvals_dir = approvals;
        self
    }

    #[cfg(test)]
    fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> DeployExecutor {
        self.clock = clock;
        self
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    // ---- storage ----

    fn base(&self) -> PathBuf {
        self.root.join("deployments")
    }

    fn op_path(&self, id: &str) -> Result<PathBuf, String> {
        if !safe_id(id) {
            return Err("invalid_operation_id".into());
        }
        Ok(self.base().join("ops").join(format!("{id}.json")))
    }

    fn write_json<T: Serialize>(&self, path: &Path, value: &T) -> Result<(), String> {
        use std::io::Write as _;
        let dir = path.parent().ok_or("no store")?;
        fs::create_dir_all(dir).map_err(|e| format!("deploy_store: {e}"))?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("x");
        let tmp = dir.join(format!(".{name}.tmp"));
        let mut f = fs::File::create(&tmp).map_err(|e| format!("deploy_store: {e}"))?;
        f.write_all(&serde_json::to_vec(value).map_err(|e| e.to_string())?)
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("deploy_store: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("deploy_store: {e}"))
    }

    fn read_json<T: for<'de> Deserialize<'de>>(&self, path: &Path) -> Result<Option<T>, String> {
        match fs::read(path) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|e| format!("deploy_record_unreadable: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("deploy_record_unreadable: {e}")),
        }
    }

    fn load(&self, id: &str) -> Result<Option<Record>, String> {
        self.read_json(&self.op_path(id)?)
    }

    fn save(&self, r: &Record) -> Result<(), String> {
        self.write_json(&self.op_path(&r.operation_id)?, r)
    }

    fn app_path(&self, appkey: &str) -> PathBuf {
        self.base().join("apps").join(format!("{appkey}.json"))
    }

    fn load_app(&self, appkey: &str) -> Result<Option<App>, String> {
        self.read_json(&self.app_path(appkey))
    }

    fn save_app(&self, appkey: &str, app: &App) -> Result<(), String> {
        self.write_json(&self.app_path(appkey), app)
    }

    fn route_path(&self, domain: &str) -> PathBuf {
        self.base().join("routes").join(format!("{domain}.json"))
    }

    /// The promoted route of `domain`, if any.
    #[cfg(test)]
    pub fn route(&self, domain: &str) -> Result<Option<Value>, String> {
        let r: Option<RouteRecord> = self.read_json(&self.route_path(domain))?;
        Ok(r.map(|r| serde_json::to_value(r).unwrap_or(Value::Null)))
    }

    /// True when this executor holds the operation. The router asks before it routes a lookup or a cancel.
    pub fn holds(&self, operation_id: &str) -> bool {
        matches!(self.load(operation_id), Ok(Some(_)))
    }

    fn event(&self, r: &mut Record, event: &str, detail: &str) {
        use std::io::Write as _;
        let e = Event {
            at: self.now(),
            event: event.into(),
            detail: detail.into(),
        };
        // The tenant's own audit trail, appended before the record that holds the event is saved.
        let dir = self.base().join("audit");
        if fs::create_dir_all(&dir).is_ok() {
            if let Ok(mut f) = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(format!("{}.jsonl", r.tenant_id)))
            {
                let line = json!({
                    "at": e.at, "operation_id": r.operation_id, "request_id": r.request_id,
                    "project_id": r.project_id, "deployment": r.manifest.name,
                    "generation": r.generation, "event": e.event, "detail": e.detail,
                });
                let _ = writeln!(f, "{line}");
            }
        }
        r.events.push(e);
    }

    // ---- derived names ----

    fn appkey(tenant: &str, project: &str, name: &str) -> String {
        format!("a{}", &sha_hex(&[tenant, project, name])[..12])
    }

    fn volume_name(tenant: &str, project: &str, vol: &VolumeDecl) -> String {
        match &vol.existing {
            Some(existing) => existing.clone(),
            None => format!("v{}-{}", &sha_hex(&[tenant, project])[..12], vol.name),
        }
    }

    // ---- admission checks ----

    /// Verify the build provenance of `artifact_hex` for this operation's pinned source.
    fn verify_provenance(
        &self,
        op: &Operation,
        artifact_hex: &str,
        now: u64,
    ) -> Result<Provenance, String> {
        let path = self.provenance_dir.join(format!("{artifact_hex}.json"));
        let bytes = fs::read(&path).map_err(|_| "provenance_missing".to_string())?;
        let file: ProvenanceFile =
            serde_json::from_slice(&bytes).map_err(|_| "provenance_malformed".to_string())?;
        let p = &file.payload;
        let check = || -> Result<(), String> {
            self.check_statement(&file, artifact_hex)?;
            if p.tenant_id != op.tenant_id || p.repository != op.repository {
                return Err("provenance_source_mismatch".into());
            }
            if p.commit_sha != op.commit_sha {
                return Err("provenance_commit_mismatch".into());
            }
            if p.manifest_digest != op.manifest_digest {
                return Err("provenance_manifest_mismatch".into());
            }
            if p.built_at > now.saturating_add(FUTURE_SKEW_SECS) {
                return Err("provenance_from_the_future".into());
            }
            Ok(())
        };
        // DEFEAT HOOK (test build only, `defeat.rs`): believe the caller's SHA and digest pair.
        if !crate::defeat::on(crate::defeat::Hook::TrustAssertedProvenance) {
            check()?;
        }
        Ok(Provenance {
            builder: p.builder.clone(),
            built_at: p.built_at,
            statement_sha256: hex::encode(Sha256::digest(&bytes)),
        })
    }

    /// The checks of a statement that do not depend on a request: the schema, a trusted builder, a good signature
    /// and the artifact digest it names. A submission is held to these before it is stored.
    fn check_statement(&self, file: &ProvenanceFile, artifact_hex: &str) -> Result<(), String> {
        let p = &file.payload;
        if p.schema != PROVENANCE_SCHEMA {
            return Err("provenance_unsupported_version".into());
        }
        let Some((_, key)) = self.builders.iter().find(|(id, _)| *id == p.builder) else {
            return Err("provenance_untrusted_builder".into());
        };
        let sig = hex::decode(&file.signature)
            .ok()
            .filter(|s| s.len() == 64)
            .ok_or("provenance_bad_signature")?;
        let mut message = PROVENANCE_DOMAIN.to_vec();
        message.extend(serde_json::to_vec(p).map_err(|_| "provenance_malformed")?);
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&message, &sig)
            .map_err(|_| "provenance_bad_signature")?;
        if p.artifact_digest != format!("sha256:{artifact_hex}") {
            return Err("provenance_artifact_mismatch".into());
        }
        Ok(())
    }

    /// Verify the operator approval for `artifact_hex`. It does not spend the approval.
    fn verify_approval(&self, artifact_hex: &str, now: u64) -> Result<(String, String), String> {
        let proof = fs::read_to_string(self.approvals_dir.join(format!("{artifact_hex}.proof")))
            .map_err(|_| "approval_missing".to_string());
        // Without a production environment no approval can be read or checked.
        if self.policy.production.is_none() || self.verifier.is_none() {
            return Err("approval_unavailable".into());
        }
        self.verify_proof(artifact_hex, &proof?, now)
    }

    /// Verify `proof` as the approval for `artifact_hex`.
    fn verify_proof(
        &self,
        artifact_hex: &str,
        proof: &str,
        now: u64,
    ) -> Result<(String, String), String> {
        let (Some(prod), Some(verifier)) = (&self.policy.production, &self.verifier) else {
            return Err("approval_unavailable".into());
        };
        let target = ApprovalTarget {
            action: APPROVAL_ACTION.into(),
            runbook: prod.runbook.clone(),
            digest: format!("sha256:{artifact_hex}"),
            step: APPROVAL_STEP.into(),
            env: APPROVAL_ENV.into(),
        };
        let v = verifier
            .verify(Some(proof), now, &target)
            .map_err(|e| format!("approval_refused: {}", e.reason))?;
        if !v.scopes.contains(&prod.scope) {
            return Err(format!(
                "approval_refused: the approver lacks the {} scope",
                prod.scope
            ));
        }
        Ok((v.approver, v.approval_id))
    }

    fn spent_path(&self, approval_id: &str) -> PathBuf {
        self.base()
            .join("approvals-spent")
            .join(sha_hex(&[approval_id]))
    }

    /// The operation that spent `approval_id`, if any.
    fn spent_by(&self, approval_id: &str) -> Option<String> {
        fs::read_to_string(self.spent_path(approval_id)).ok()
    }

    /// Spend an approval for `operation_id`. Spending twice for the same operation is harmless.
    fn spend(&self, approval_id: &str, operation_id: &str) -> Result<(), String> {
        use std::io::Write as _;
        let path = self.spent_path(approval_id);
        fs::create_dir_all(path.parent().ok_or("no store")?)
            .map_err(|e| format!("deploy_store: {e}"))?;
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => f
                .write_all(operation_id.as_bytes())
                .and_then(|()| f.sync_all())
                .map_err(|e| format!("deploy_store: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if self.spent_by(approval_id).as_deref() == Some(operation_id) {
                    Ok(())
                } else {
                    Err("approval_already_spent".into())
                }
            }
            Err(e) => Err(format!("deploy_store: {e}")),
        }
    }

    /// One organisation owns a domain, and one application serves it.
    fn claim_domain(
        &self,
        tenant: &str,
        project: &str,
        app: &str,
        domain: &str,
    ) -> Result<(), String> {
        use std::io::Write as _;
        let path = self.base().join("domains").join(format!("{domain}.json"));
        fs::create_dir_all(path.parent().ok_or("no store")?)
            .map_err(|e| format!("deploy_store: {e}"))?;
        let claim = json!({"tenant_id": tenant, "project_id": project, "app": app});
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => f
                .write_all(claim.to_string().as_bytes())
                .and_then(|()| f.sync_all())
                .map_err(|e| format!("deploy_store: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let held: Value = fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or(Value::Null);
                if held["tenant_id"] != tenant {
                    Err("deploy_domain_owned_by_another_org".into())
                } else if held["project_id"] != project || held["app"] != app {
                    Err("deploy_domain_in_use".into())
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(format!("deploy_store: {e}")),
        }
    }

    /// A volume belongs to one project. `existing` attaches a volume by its provider name, which must be the
    /// caller project's own.
    fn claim_volume(
        &self,
        tenant: &str,
        project: &str,
        name: &str,
        adopt: bool,
    ) -> Result<(), String> {
        use std::io::Write as _;
        let path = self.base().join("volumes").join(format!("{name}.json"));
        fs::create_dir_all(path.parent().ok_or("no store")?)
            .map_err(|e| format!("deploy_store: {e}"))?;
        let owner = json!({"tenant_id": tenant, "project_id": project});
        let held: Option<Value> = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        match held {
            Some(h) if h["tenant_id"] == tenant && h["project_id"] == project => Ok(()),
            // DEFEAT HOOK (test build only, `defeat.rs`): attach a volume without asking who owns it.
            Some(_) if crate::defeat::on(crate::defeat::Hook::SkipVolumeOwnership) => Ok(()),
            Some(_) => Err("deploy_volume_not_owned".into()),
            None if adopt && !crate::defeat::on(crate::defeat::Hook::SkipVolumeOwnership) => {
                Err("deploy_volume_unknown".into())
            }
            None if adopt => Ok(()),
            None => match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => f
                    .write_all(owner.to_string().as_bytes())
                    .and_then(|()| f.sync_all())
                    .map_err(|e| format!("deploy_store: {e}")),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err("deploy_volume_not_owned".into())
                }
                Err(e) => Err(format!("deploy_store: {e}")),
            },
        }
    }

    // ---- specs ----

    /// The provider specs of one generation: `restore` is 0 for the generation itself and counts the copies
    /// started to restore it.
    fn specs(
        &self,
        who: &Who,
        restore: u32,
        m: &Manifest,
        artifact_digest: &str,
        commit_sha: &str,
    ) -> Vec<(Svc, AppSpec)> {
        let gen = if restore == 0 {
            format!("g{}", who.generation)
        } else {
            format!("g{}r{restore}", who.generation)
        };
        m.services
            .iter()
            .map(|s| {
                let provider_id = format!("{}-{gen}-{}", who.appkey, s.name);
                let mut env = s.env.clone();
                env.insert("PLATFORM_COMMIT_SHA".into(), commit_sha.into());
                env.insert("PLATFORM_ARTIFACT_DIGEST".into(), artifact_digest.into());
                env.insert(
                    "PLATFORM_DEPLOYMENT_GENERATION".into(),
                    who.generation.to_string(),
                );
                env.insert("PLATFORM_SERVICE".into(), s.name.clone());
                if s.egress.iter().any(|e| e == "collector") {
                    self.telemetry_env(&provider_id, &mut env);
                }
                let spec = AppSpec {
                    id: provider_id.clone(),
                    image_repository: m.artifact.repository.clone(),
                    image_digest: artifact_digest.into(),
                    command: s.command.clone(),
                    env,
                    profile: s.profile.clone(),
                    egress: s.egress.clone(),
                    ingress: s.ingress.clone(),
                    memory_bytes: s.memory_bytes,
                    cpus: s.cpus,
                    pids: s.pids,
                    wall_clock_secs: None,
                    volumes: s
                        .volumes
                        .iter()
                        .map(|v| AppVolume {
                            name: Self::volume_name(who.tenant, who.project, v),
                            path: v.path.clone(),
                        })
                        .collect(),
                    readiness: s.health.as_ref().map(|h| match h.kind.as_str() {
                        "http" => AppProbe::Http {
                            port: h.port,
                            path: h.path.clone().unwrap_or_default(),
                        },
                        _ => AppProbe::Tcp { port: h.port },
                    }),
                    credentials_mode: Self::credentials_mode_of(m, &s.name),
                };
                (
                    Svc {
                        name: s.name.clone(),
                        provider_id,
                        incarnation: None,
                    },
                    spec,
                )
            })
            .collect()
    }

    /// The credential mode a service of `m` needs: `ccsd-proxy` for a service that receives the project database
    /// credential, otherwise `none`.
    fn credentials_mode_of(m: &Manifest, service: &str) -> String {
        match &m.database {
            Some(db)
                if db.kind == "project-postgres"
                    && (db.services.is_empty() || db.services.iter().any(|n| n == service)) =>
            {
                POSTGRES_CREDENTIAL_MODE.into()
            }
            _ => "none".into(),
        }
    }

    /// The master seed job: the artifact's image, the seed command, the database volume or credential, no network.
    fn seed_spec(&self, r: &Record) -> Option<AppSpec> {
        let db = r.manifest.database.as_ref()?;
        let command = db.seed_command.clone()?;
        let postgres = db.kind == "project-postgres";
        let vol = match (&db.volume, postgres) {
            (Some(vol_name), false) => Some(
                r.manifest
                    .volume_decls()
                    .into_iter()
                    .find(|v| &v.name == vol_name)?,
            ),
            (None, true) => None,
            _ => return None,
        };
        let mut env = BTreeMap::new();
        env.insert("PLATFORM_COMMIT_SHA".into(), r.commit_sha.clone());
        env.insert(
            "PLATFORM_SCHEMA_VERSION".into(),
            db.schema_version.to_string(),
        );
        let profile = r.manifest.services.first()?.profile.clone();
        Some(AppSpec {
            id: format!("{}-g{}-seed", r.appkey, r.generation),
            image_repository: r.manifest.artifact.repository.clone(),
            image_digest: r.artifact_digest.clone(),
            command,
            env,
            profile,
            egress: Vec::new(),
            ingress: Vec::new(),
            memory_bytes: r.manifest.services.iter().map(|s| s.memory_bytes).max()?,
            cpus: None,
            pids: None,
            wall_clock_secs: Some(600),
            volumes: vol
                .map(|vol| AppVolume {
                    name: Self::volume_name(&r.tenant_id, &r.project_id, vol),
                    path: vol.path.clone(),
                })
                .into_iter()
                .collect(),
            readiness: None,
            credentials_mode: if postgres {
                POSTGRES_CREDENTIAL_MODE.into()
            } else {
                "none".into()
            },
        })
    }

    fn all_specs(&self, r: &Record) -> Vec<(Svc, AppSpec)> {
        let who = Who {
            tenant: &r.tenant_id,
            project: &r.project_id,
            appkey: &r.appkey,
            generation: r.generation,
        };
        self.specs(&who, 0, &r.manifest, &r.artifact_digest, &r.commit_sha)
    }

    // ---- provider helpers ----

    fn observe(&self, id: &str) -> Result<AppObservation, String> {
        self.host
            .observe(id)
            .map_err(|e| format!("provider_observation: {e}"))
    }

    /// Stop the exact incarnation of `s`. When the start's reply was lost the record holds none, so the
    /// incarnation comes from the observation, never from the name alone.
    fn stop_svc(&self, s: &Svc) -> Result<(), String> {
        let inc = match &s.incarnation {
            Some(i) => Some(i.clone()),
            None => self.observe(&s.provider_id)?.incarnation,
        };
        match inc {
            Some(inc) => self
                .host
                .stop(&s.provider_id, &inc, STOP_GRACE_SECS)
                .map_err(|e| format!("provider_stop: {e}")),
            None => Ok(()),
        }
    }

    /// Stop every service of `list` that is alive. True when none is.
    fn stop_all(&self, list: &[Svc]) -> Result<bool, String> {
        let mut clear = true;
        for s in list {
            if self.observe(&s.provider_id)?.alive() {
                self.stop_svc(s)?;
                if self.observe(&s.provider_id)?.alive() {
                    clear = false;
                }
            }
        }
        Ok(clear)
    }

    /// Start the services of `plan` that have no incarnation yet. `Ok(None)` means all are started. An answer
    /// that left the outcome unknown waits for the next step, which resends the same requests.
    fn start_all(&self, plan: &mut [(Svc, AppSpec)]) -> Result<Option<StartFailure>, String> {
        for (svc, spec) in plan.iter_mut() {
            if svc.incarnation.is_some() {
                continue;
            }
            match self.host.start(spec) {
                Ok(s) => svc.incarnation = Some(s.incarnation),
                Err(JobError::Unknown(_)) => {
                    // The provider may have applied the start. Only an observation of the service can say, and
                    // the incarnation it names is the exact one. The same request is never sent as a new one.
                    match self.observe(&spec.id)? {
                        o if o.alive() && o.incarnation.is_some() => {
                            svc.incarnation = o.incarnation
                        }
                        _ => return Ok(Some(StartFailure::Wait)),
                    }
                }
                Err(JobError::Unavailable(_)) => return Ok(Some(StartFailure::Wait)),
                Err(JobError::Unsupported {
                    field,
                    reason,
                    missing,
                }) => {
                    return Ok(Some(StartFailure::Fail(unsupported_text(
                        &field, &reason, &missing,
                    ))))
                }
                Err(JobError::Failed(m)) => {
                    return Ok(Some(StartFailure::Fail(format!(
                        "deploy_start_failed: {m}"
                    ))))
                }
            }
        }
        Ok(None)
    }
}

/// Whose generation a set of provider names belongs to.
struct Who<'a> {
    tenant: &'a str,
    project: &'a str,
    appkey: &'a str,
    generation: u64,
}

enum StartFailure {
    Wait,
    Fail(String),
}

/// The readiness of a set of services.
enum Gate {
    Ready,
    Waiting,
    Failed(String),
}

impl DeployExecutor {
    /// Observe `services` and decide whether the generation passed its readiness gate. A service with a probe
    /// needs `healthy`. A service with none needs to be running, and its health is reported as not observed.
    fn gate(&self, since: u64, services: &[Svc], manifest: &Manifest) -> Result<Gate, String> {
        let mut waiting = false;
        for s in services {
            if s.incarnation.is_none() {
                waiting = true;
                continue;
            }
            let obs = self.observe(&s.provider_id)?;
            let probe = manifest
                .services
                .iter()
                .find(|d| d.name == s.name)
                .is_some_and(|d| d.health.is_some());
            match obs.phase {
                JobPhase::Exited | JobPhase::Failed | JobPhase::Removed | JobPhase::Absent => {
                    return Ok(Gate::Failed(format!("deploy_service_exited: {}", s.name)));
                }
                _ => {}
            }
            if obs.health == AppHealth::Unhealthy {
                return Ok(Gate::Failed(format!(
                    "deploy_readiness_failed: {} is unhealthy",
                    s.name
                )));
            }
            let running = obs.phase == JobPhase::Running;
            let ok = running && (!probe || obs.health == AppHealth::Healthy);
            if !ok {
                waiting = true;
            }
        }
        if waiting {
            if self.now() > since + self.policy.health_deadline_secs {
                return Ok(Gate::Failed("deploy_readiness_deadline_exceeded".into()));
            }
            return Ok(Gate::Waiting);
        }
        Ok(Gate::Ready)
    }

    fn fail(&self, r: &mut Record, why: String) {
        self.event(r, "failed", &why);
        r.failure = Some(why);
        r.phase = Phase::Reverting;
    }

    /// Move the record as far as it can go without waiting on the provider. `Ok(true)` when it finished.
    fn advance(&self, r: &mut Record, app: &mut App) -> Result<bool, String> {
        for _ in 0..32 {
            if r.finished.is_some() {
                return Ok(true);
            }
            // A cancel before the route moves ends the deployment. After it, the route has moved already.
            if r.cancel_requested
                && matches!(
                    r.phase,
                    Phase::Admitted
                        | Phase::Handoff
                        | Phase::Seeding
                        | Phase::Starting
                        | Phase::Promoting
                )
            {
                self.event(r, "cancel", "canceled before the route moved");
                r.phase = Phase::Reverting;
            }
            match r.phase {
                Phase::Admitted => {
                    self.event(r, "admitted", &format!("generation {}", r.generation));
                    r.phase = if r.outage {
                        Phase::Handoff
                    } else if r.needs_seed {
                        Phase::Seeding
                    } else {
                        Phase::Starting
                    };
                }
                Phase::Handoff => {
                    let prev = app
                        .generations
                        .iter()
                        .find(|g| Some(g.generation) == r.previous_generation)
                        .cloned();
                    let live: Vec<Svc> = prev.map(|g| g.live().to_vec()).unwrap_or_default();
                    if r.outage_unix.is_none() {
                        r.outage_unix = Some(self.now());
                        self.event(
                            r,
                            "outage",
                            "the previous generation is stopped to free its writable volume",
                        );
                        self.save(r)?;
                    }
                    if !self.stop_all(&live)? {
                        return Ok(false);
                    }
                    r.phase = if r.needs_seed {
                        Phase::Seeding
                    } else {
                        Phase::Starting
                    };
                }
                Phase::Seeding => {
                    let Some(spec) = self.seed_spec(r) else {
                        self.fail(
                            r,
                            "deploy_seed_missing: a schema change needs database.seed_command"
                                .into(),
                        );
                        continue;
                    };
                    if r.seed.is_none() {
                        r.seed = Some(Svc {
                            name: "seed".into(),
                            provider_id: spec.id.clone(),
                            incarnation: None,
                        });
                        self.save(r)?;
                    }
                    if r.seed.as_ref().is_some_and(|s| s.incarnation.is_none()) {
                        match self.host.start(&spec) {
                            Ok(s) => {
                                if let Some(sd) = r.seed.as_mut() {
                                    sd.incarnation = Some(s.incarnation);
                                }
                                self.event(r, "seed", "the master seed job started");
                                self.save(r)?;
                            }
                            Err(JobError::Unknown(_) | JobError::Unavailable(_)) => {
                                if self.now() > r.created_unix + self.policy.health_deadline_secs {
                                    self.fail(r, "deploy_start_outcome_unknown".into());
                                    continue;
                                }
                                return Ok(false);
                            }
                            Err(JobError::Unsupported {
                                field,
                                reason,
                                missing,
                            }) => {
                                self.fail(r, unsupported_text(&field, &reason, &missing));
                                continue;
                            }
                            Err(JobError::Failed(m)) => {
                                self.fail(r, format!("deploy_seed_failed: {m}"));
                                continue;
                            }
                        }
                    }
                    let obs = self.observe(&spec.id)?;
                    if obs.alive() {
                        return Ok(false);
                    }
                    match (obs.phase.clone(), obs.exit) {
                        (JobPhase::Exited, Some(JobExit::Code(0))) => {
                            self.event(r, "seed", "the master seed job exited 0");
                            r.phase = Phase::Starting;
                        }
                        _ => self.fail(
                            r,
                            format!("deploy_seed_failed: {:?} {:?}", obs.phase, obs.exit),
                        ),
                    }
                }
                Phase::Starting => {
                    // Each service that may reach the collector is enrolled before it starts.
                    let who = Who {
                        tenant: &r.tenant_id.clone(),
                        project: &r.project_id.clone(),
                        appkey: &r.appkey.clone(),
                        generation: r.generation,
                    };
                    if let Err(e) = self.ensure_enrolled(&who, 0, &r.manifest) {
                        if self.now() > r.created_unix + self.policy.health_deadline_secs {
                            self.fail(r, format!("deploy_telemetry_enroll_failed: {e}"));
                            continue;
                        }
                        return Ok(false);
                    }
                    let mut plan = self.all_specs(r);
                    for ((svc, _), have) in plan.iter_mut().zip(r.services.iter()) {
                        svc.incarnation = have.incarnation.clone();
                    }
                    // Admit the whole plan before the first side effect.
                    if r.services.iter().all(|s| s.incarnation.is_none()) {
                        for (_, spec) in &plan {
                            match self.host.admit(spec) {
                                Ok(()) => {}
                                Err(JobError::Unsupported {
                                    field,
                                    reason,
                                    missing,
                                }) => {
                                    self.fail(r, unsupported_text(&field, &reason, &missing));
                                    break;
                                }
                                Err(JobError::Failed(m)) => {
                                    self.fail(r, format!("deploy_start_failed: {m}"));
                                    break;
                                }
                                Err(_) => return Ok(false),
                            }
                        }
                        if r.phase == Phase::Reverting {
                            continue;
                        }
                    }
                    let outcome = self.start_all(&mut plan)?;
                    r.services = plan.iter().map(|(s, _)| s.clone()).collect();
                    if r.started_unix.is_none()
                        && r.services.iter().any(|s| s.incarnation.is_some())
                    {
                        r.started_unix = Some(self.now());
                        self.event(r, "started", "the new generation's services started");
                    }
                    self.save(r)?;
                    match outcome {
                        Some(StartFailure::Wait) => {
                            if self.now() > r.created_unix + self.policy.health_deadline_secs {
                                self.fail(r, "deploy_start_outcome_unknown".into());
                                continue;
                            }
                            return Ok(false);
                        }
                        Some(StartFailure::Fail(why)) => {
                            self.fail(r, why);
                            continue;
                        }
                        None => {}
                    }
                    // DEFEAT HOOK (test build only, `defeat.rs`): move the route before the readiness gate.
                    if crate::defeat::on(crate::defeat::Hook::PromoteBeforeReadiness) {
                        r.phase = Phase::Promoting;
                        continue;
                    }
                    let since = r.started_unix.unwrap_or(r.created_unix);
                    match self.gate(since, &r.services.clone(), &r.manifest.clone())? {
                        Gate::Ready => {
                            self.event(r, "ready", "every service passed its readiness gate");
                            r.phase = Phase::Promoting;
                        }
                        Gate::Waiting => return Ok(false),
                        Gate::Failed(why) => self.fail(r, why),
                    }
                }
                Phase::Promoting => {
                    if r.manifest.environment == Environment::Production {
                        let hex = r.artifact_digest.trim_start_matches("sha256:").to_string();
                        // DEFEAT HOOK (test build only, `defeat.rs`): promote without the operator approval.
                        if !crate::defeat::on(crate::defeat::Hook::SkipPromotionApproval) {
                            match self.verify_approval(&hex, self.now()) {
                                Ok((approver, id)) => {
                                    if let Err(e) = self.spend(&id, &r.operation_id) {
                                        self.fail(r, format!("deploy_approval_refused: {e}"));
                                        continue;
                                    }
                                    r.approval = Some(ApprovalSummary {
                                        approver,
                                        approval_id: id,
                                    });
                                }
                                Err(e) => {
                                    self.fail(r, format!("deploy_approval_refused: {e}"));
                                    continue;
                                }
                            }
                        }
                    }
                    let route = RouteRecord {
                        domain: r.manifest.route.domain.clone(),
                        tenant_id: r.tenant_id.clone(),
                        project_id: r.project_id.clone(),
                        app: r.manifest.name.clone(),
                        generation: r.generation,
                        service: r
                            .services
                            .iter()
                            .find(|s| s.name == r.manifest.route.service)
                            .map(|s| s.provider_id.clone())
                            .unwrap_or_default(),
                        endpoint: r.manifest.route.endpoint.clone(),
                        artifact_digest: r.artifact_digest.clone(),
                        promoted_unix: self.now(),
                        suspended: None,
                    };
                    self.write_json(&self.route_path(&route.domain), &route)?;
                    r.route_promoted = true;
                    self.event(
                        r,
                        "promoted",
                        &format!("{} now serves generation {}", route.domain, r.generation),
                    );
                    if let Some(g) = app
                        .generations
                        .iter_mut()
                        .find(|g| g.generation == r.generation)
                    {
                        g.status = "promoted".into();
                        g.services = r.services.clone();
                    }
                    app.route_generation = Some(r.generation);
                    if let Some(db) = &r.manifest.database {
                        app.schema_version = Some(db.schema_version);
                    }
                    self.save_app(&r.appkey, app)?;
                    r.phase = Phase::Retiring;
                    self.save(r)?;
                }
                Phase::Retiring => {
                    let prev = app
                        .generations
                        .iter()
                        .find(|g| Some(g.generation) == r.previous_generation)
                        .cloned();
                    if let Some(prev) = prev {
                        if !self.stop_all(prev.live())? {
                            return Ok(false);
                        }
                        if let Some(g) = app
                            .generations
                            .iter_mut()
                            .find(|g| g.generation == prev.generation)
                        {
                            g.status = "retired".into();
                        }
                        self.revoke_services(
                            &r.tenant_id,
                            &r.project_id,
                            &r.manifest.name,
                            prev.live(),
                        );
                        self.event(
                            r,
                            "retired",
                            &format!("generation {} stopped", prev.generation),
                        );
                    }
                    if r.manifest.rollback.target == "none" {
                        app.generations.retain(|g| g.status == "promoted");
                    }
                    r.phase = Phase::Done;
                }
                Phase::Reverting => {
                    // Stop every process of the new generation, by exact incarnation.
                    let mut mine: Vec<Svc> = r.services.clone();
                    mine.extend(r.seed.clone());
                    if !self.stop_all(&mine)? {
                        return Ok(false);
                    }
                    self.revoke_services(&r.tenant_id, &r.project_id, &r.manifest.name, &mine);
                    // A handoff stopped the promoted generation. Restore it.
                    if r.outage && r.rolled_back_to.is_none() {
                        let prev = app
                            .generations
                            .iter()
                            .find(|g| Some(g.generation) == r.previous_generation)
                            .cloned();
                        if let Some(prev) = prev {
                            if r.restore.is_empty() {
                                r.restore_n += 1;
                                let who = Who {
                                    tenant: &r.tenant_id,
                                    project: &r.project_id,
                                    appkey: &r.appkey,
                                    generation: prev.generation,
                                };
                                let plan = self.specs(
                                    &who,
                                    r.restore_n,
                                    &prev.manifest,
                                    &prev.artifact_digest,
                                    &prev.commit_sha,
                                );
                                r.restore = plan.into_iter().map(|(s, _)| s).collect();
                                self.event(
                                    r,
                                    "restore",
                                    &format!("restoring generation {}", prev.generation),
                                );
                                self.save(r)?;
                            }
                            let who = Who {
                                tenant: &r.tenant_id,
                                project: &r.project_id,
                                appkey: &r.appkey,
                                generation: prev.generation,
                            };
                            let mut plan = self.specs(
                                &who,
                                r.restore_n,
                                &prev.manifest,
                                &prev.artifact_digest,
                                &prev.commit_sha,
                            );
                            for ((svc, _), have) in plan.iter_mut().zip(r.restore.iter()) {
                                svc.incarnation = have.incarnation.clone();
                            }
                            let outcome = self.start_all(&mut plan)?;
                            r.restore = plan.iter().map(|(s, _)| s.clone()).collect();
                            self.save(r)?;
                            match outcome {
                                Some(StartFailure::Wait) => return Ok(false),
                                Some(StartFailure::Fail(why)) => {
                                    self.event(r, "restore_failed", &why);
                                    r.failure = Some(format!(
                                        "{}; restore_failed: {why}",
                                        r.failure.clone().unwrap_or_default()
                                    ));
                                    r.phase = Phase::Done;
                                    continue;
                                }
                                None => {}
                            }
                            let since = *r.restore_unix.get_or_insert_with(|| self.now());
                            match self.gate(since, &r.restore.clone(), &prev.manifest)? {
                                Gate::Waiting => return Ok(false),
                                Gate::Failed(why) => {
                                    self.event(r, "restore_failed", &why);
                                    r.failure = Some(format!(
                                        "{}; restore_failed: {why}",
                                        r.failure.clone().unwrap_or_default()
                                    ));
                                    r.phase = Phase::Done;
                                    continue;
                                }
                                Gate::Ready => {
                                    r.rolled_back_to = Some(prev.generation);
                                    if let Some(g) = app
                                        .generations
                                        .iter_mut()
                                        .find(|g| g.generation == prev.generation)
                                    {
                                        g.restored_as = r.restore.clone();
                                    }
                                    // The route follows the restored services.
                                    if let Ok(Some(mut route)) = self.read_json::<RouteRecord>(
                                        &self.route_path(&prev.manifest.route.domain),
                                    ) {
                                        if let Some(s) = r
                                            .restore
                                            .iter()
                                            .find(|s| s.name == prev.manifest.route.service)
                                        {
                                            route.service = s.provider_id.clone();
                                            self.write_json(
                                                &self.route_path(&route.domain),
                                                &route,
                                            )?;
                                        }
                                    }
                                    self.event(
                                        r,
                                        "rolled_back",
                                        &format!("generation {} restored", prev.generation),
                                    );
                                }
                            }
                        }
                    } else if !r.outage && r.previous_generation.is_some() {
                        // The promoted generation was never touched, and it is the rollback target.
                        r.rolled_back_to = r.previous_generation;
                    }
                    if let Some(g) = app
                        .generations
                        .iter_mut()
                        .find(|g| g.generation == r.generation)
                    {
                        g.status = if r.cancel_requested {
                            "canceled"
                        } else {
                            "failed"
                        }
                        .into();
                    }
                    r.phase = Phase::Done;
                }
                Phase::Done => {
                    return self.finish(r, app).map(|_| true);
                }
            }
            self.save(r)?;
        }
        Ok(false)
    }

    // ---- finishing ----

    fn observed(&self, list: &[Svc]) -> Vec<Value> {
        list.iter()
            .map(|s| {
                let o = self.observe(&s.provider_id).ok();
                json!({
                    "service": s.name,
                    "provider_service": s.provider_id,
                    "incarnation": s.incarnation,
                    "phase": o.as_ref().map(|o| format!("{:?}", o.phase).to_lowercase()),
                    "health": o.as_ref().map(|o| match o.health {
                        AppHealth::Starting => "starting",
                        AppHealth::Healthy => "healthy",
                        AppHealth::Unhealthy => "unhealthy",
                        AppHealth::Unobserved => "unobserved",
                    }),
                    "exit": o.as_ref().and_then(|o| o.exit).map(|e| match e {
                        JobExit::Code(c) => json!({"code": c}),
                        JobExit::Signal(s) => json!({"signal": s}),
                        JobExit::Unobserved => json!({"unobserved": true}),
                    }),
                })
            })
            .collect()
    }

    fn children(&self, r: &Record) -> Option<Vec<Value>> {
        let mut out = Vec::new();
        let mut all: Vec<&Svc> = r.services.iter().collect();
        all.extend(r.seed.iter());
        for s in all {
            match self.observe(&s.provider_id) {
                Ok(o) if o.alive() => out.push(json!({
                    "kind": "service", "service": s.name, "incarnation": o.incarnation,
                })),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
        Some(out)
    }

    fn status_doc(&self, r: &Record, app: &App, outcome: &str) -> Value {
        let m = &r.manifest;
        json!({
            "deployment": m.name,
            "environment": m.environment,
            "generation": r.generation,
            "outcome": outcome,
            "failure": r.failure,
            "desired": {
                "provider": m.provider,
                "tier": m.tier,
                "artifact": {"repository": m.artifact.repository, "digest": r.artifact_digest},
                "commit_sha": r.commit_sha,
                "manifest_digest": r.manifest_digest,
                "deploy_manifest_sha256": r.manifest_sha256,
                "services": m.services.iter().map(|s| json!({
                    "name": s.name, "profile": s.profile, "egress": s.egress, "ingress": s.ingress,
                    "memory_bytes": s.memory_bytes, "health": s.health,
                    "volumes": s.volumes.iter().map(|v| json!({"name": v.name, "path": v.path})).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                "route": m.route,
                "database": m.database.as_ref().map(|d| json!({
                    "kind": d.kind, "volume": d.volume, "schema_version": d.schema_version,
                    "data_move": d.data_move, "seed_ran": r.seed.is_some() && r.phase != Phase::Seeding,
                })),
                "rollback": m.rollback,
            },
            "provenance": {
                "builder": r.provenance.builder,
                "built_at": r.provenance.built_at,
                "statement_sha256": r.provenance.statement_sha256,
            },
            "approval": r.approval.as_ref().map(|a| json!({"approver": a.approver, "approval_id": a.approval_id})),
            "observed": {
                "services": self.observed(&r.services),
                "restored": self.observed(&r.restore),
            },
            "route": {
                "domain": m.route.domain,
                "promoted": r.route_promoted,
                "serving_generation": app.route_generation,
                "endpoint": m.route.endpoint,
                "traffic": "carried by the customer edge when PLATFORM_CUSTOMER_BIND is set; advisory, never observed on a real network",
            },
            "rollback": {
                "target": m.rollback.target,
                "previous_generation": r.previous_generation,
                "performed": r.rolled_back_to.is_some() && !r.route_promoted,
                "serving_generation": r.rolled_back_to,
            },
            "outage": {
                "occurred": r.outage_unix.is_some(),
                "seconds": r.outage_secs,
            },
            "cancel": {
                "requested": r.cancel_requested,
                "after_promotion": r.cancel_after_promotion,
            },
            "telemetry": {
                "deployment": m.name,
                "incarnations": r.services.iter().filter_map(|s| s.incarnation.clone()).collect::<Vec<_>>(),
                "collector_egress": m.services.iter().any(|s| s.egress.iter().any(|e| e == "collector")),
            },
            "unobserved": [
                "no traffic over a real network reached the route",
                "no real container or customer image ran",
                "no database credential was delivered unless database.kind is project-postgres and the provider activated it",
            ],
        })
    }

    fn finish(&self, r: &mut Record, app: &mut App) -> Result<Report, String> {
        let canceled = r.cancel_requested && !r.route_promoted;
        let (status, error) = if r.route_promoted && r.failure.is_none() {
            ("succeeded", None)
        } else if canceled {
            (
                "canceled",
                Some(r.failure.clone().unwrap_or_else(|| "canceled".into())),
            )
        } else {
            (
                "failed",
                Some(r.failure.clone().unwrap_or_else(|| "deploy_failed".into())),
            )
        };
        if let Some(t) = r.outage_unix {
            r.outage_secs = Some(self.now().saturating_sub(t));
        }
        let outcome = match status {
            "succeeded" => "promoted",
            "canceled" => "canceled",
            _ => "failed",
        };
        self.event(r, "finished", outcome);
        let status_doc = self.status_doc(r, app, outcome);
        let mut logs = String::new();
        for s in r.services.iter().chain(r.restore.iter()) {
            if let Some(inc) = &s.incarnation {
                logs.push_str(&format!("== {} ==\n", s.name));
                logs.push_str(&self.host.logs(inc).unwrap_or_default());
            }
        }
        let audit = json!({"events": r.events});
        let summary = match status {
            "succeeded" => Some(format!(
                "deployment {} generation {} promoted on {}",
                r.manifest.name, r.generation, r.manifest.route.domain
            )),
            _ => error.clone(),
        };
        let report = Report {
            operation_id: r.operation_id.clone(),
            run: None,
            selection: None,
            status: status.into(),
            tool_version: Some(r.tool_version.clone()),
            policy_version: Some(r.policy_version.clone()),
            commit_sha: Some(r.commit_sha.clone()),
            manifest_digest: Some(r.manifest_digest.clone()),
            summary,
            error,
            logs: logs.clone(),
            artifacts: vec![
                artifact(
                    "deployment-status.json",
                    serde_json::to_vec_pretty(&status_doc).unwrap_or_default(),
                    "application/json",
                ),
                artifact(
                    "deployment-audit.json",
                    serde_json::to_vec_pretty(&audit).unwrap_or_default(),
                    "application/json",
                ),
                artifact("deployment.log", logs.into_bytes(), "text/plain"),
            ],
            // A promoted generation runs on purpose: the application record owns it, not this operation. Any other
            // end lists what of the new generation still lives.
            inventory: if status == "succeeded" {
                Some(Inventory::empty())
            } else {
                self.children(r).map(|c| Inventory {
                    children: Some(c),
                    credential_grants: Some(Vec::new()),
                })
            },
            receipt: None,
        };
        r.finished = Some(report.clone());
        if app.active_operation.as_deref() == Some(&r.operation_id) {
            app.active_operation = None;
        }
        self.save_app(&r.appkey, app)?;
        self.save(r)?;
        Ok(report)
    }

    fn running_report(&self, r: &Record) -> Report {
        let canceling = r.cancel_requested && !r.route_promoted;
        Report {
            operation_id: r.operation_id.clone(),
            run: None,
            selection: None,
            status: if canceling { "canceling" } else { "running" }.into(),
            tool_version: Some(r.tool_version.clone()),
            policy_version: Some(r.policy_version.clone()),
            commit_sha: Some(r.commit_sha.clone()),
            manifest_digest: Some(r.manifest_digest.clone()),
            inventory: self.children(r).map(|c| Inventory {
                children: Some(c),
                credential_grants: Some(Vec::new()),
            }),
            ..Report::default()
        }
    }

    fn reconcile(&self, r: &mut Record) -> Result<Report, String> {
        if let Some(done) = &r.finished {
            return Ok(done.clone());
        }
        let mut app = self
            .load_app(&r.appkey)?
            .ok_or_else(|| "deploy_app_record_missing".to_string())?;
        // A crash between the record and the app leaves the app without its active operation.
        if app.active_operation.is_none() {
            app.active_operation = Some(r.operation_id.clone());
            app.next_generation = app.next_generation.max(r.generation + 1);
            if !app.generations.iter().any(|g| g.generation == r.generation) {
                app.generations.push(self.new_gen(r));
            }
            self.save_app(&r.appkey, &app)?;
        } else if app.active_operation.as_deref() != Some(&r.operation_id) {
            r.failure = Some("deploy_superseded".into());
            return self.finish(r, &mut app);
        }
        let done = self.advance(r, &mut app)?;
        self.save(r)?;
        if done {
            return r
                .finished
                .clone()
                .ok_or_else(|| "deploy_finished_without_report".to_string());
        }
        self.save_app(&r.appkey, &app)?;
        Ok(self.running_report(r))
    }

    fn new_gen(&self, r: &Record) -> Gen {
        Gen {
            generation: r.generation,
            operation_id: r.operation_id.clone(),
            artifact_digest: r.artifact_digest.clone(),
            commit_sha: r.commit_sha.clone(),
            status: "starting".into(),
            manifest: r.manifest.clone(),
            services: Vec::new(),
            restored_as: Vec::new(),
        }
    }
}

fn artifact(name: &str, bytes: Vec<u8>, mime: &str) -> Artifact {
    Artifact {
        name: name.into(),
        sha256: hex::encode(Sha256::digest(&bytes)),
        content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        mime_type: Some(mime.into()),
    }
}

impl Executor for DeployExecutor {
    fn name(&self) -> &'static str {
        "deployment"
    }

    fn submit(&self, op: &Operation) -> Submit {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if op.kind != "deployment" {
            return refuse(422, "deploy_executor_runs_deployment_requests_only");
        }
        if !safe_id(&op.operation_id) {
            return refuse(422, "invalid_operation_id");
        }
        match self.load(&op.operation_id) {
            Ok(Some(_)) => return Submit::Accepted,
            Ok(None) => {}
            Err(e) => return Submit::Unknown { detail: e },
        }
        if op.tool_version != crate::requests::Kind::Deployment.tool_version()
            || op.policy_version != crate::requests::Kind::Deployment.policy_version()
        {
            return refuse(422, "deploy_version_not_supported");
        }
        let Some(project) = op.project_id.clone() else {
            return refuse(422, "deploy_needs_a_project");
        };
        let Some(hex_digest) = op
            .params
            .get("artifact_digest")
            .and_then(Value::as_str)
            .filter(|d| is_hex(d, 64))
        else {
            return refuse(422, "deploy_artifact_digest_missing");
        };
        if op.params.as_object().is_some_and(|o| o.len() != 1) {
            return refuse(422, "deploy_params_unknown");
        }
        let artifact_digest = format!("sha256:{hex_digest}");
        // The pinned source is verified whole, and the manifest is read from it.
        let (_, files_dir) = match crate::blueprint::verify_snapshot(&self.root, op) {
            Ok(v) => v,
            Err(e) => return refuse(422, &format!("retained_source_mismatch: {e}")),
        };
        let manifest_bytes = match fs::metadata(files_dir.join(MANIFEST_PATH)) {
            Ok(m) if m.is_file() && m.len() <= MAX_MANIFEST_BYTES => {
                match fs::read(files_dir.join(MANIFEST_PATH)) {
                    Ok(b) => b,
                    Err(_) => return refuse(422, "deploy_manifest_missing"),
                }
            }
            Ok(_) => return refuse(422, "deploy_manifest_invalid: not a file under 64 KiB"),
            Err(_) => return refuse(422, "deploy_manifest_missing"),
        };
        let manifest: Manifest = match serde_json::from_slice(&manifest_bytes) {
            Ok(m) => m,
            Err(e) => return refuse(422, &format!("deploy_manifest_invalid: {e}")),
        };
        if let Err(e) = manifest.admit(&self.policy, &artifact_digest) {
            return refuse(422, &e);
        }
        // A project database needs a credential the provider activates. Where it offers none, the attachment is
        // refused by name before anything starts.
        if manifest
            .database
            .as_ref()
            .is_some_and(|d| d.kind == "project-postgres")
        {
            match self.host.capabilities() {
                Ok(caps)
                    if caps
                        .credential_modes
                        .iter()
                        .any(|m| m == POSTGRES_CREDENTIAL_MODE) => {}
                Ok(_) => {
                    return refuse(422, "deploy_unsupported_by_provider: database.project-postgres: the provider offers no credential activation for the application (credentials.activation, missing credentials:ccsd-proxy)");
                }
                Err(e) => {
                    return Submit::Unknown {
                        detail: format!("provider_capabilities: {e}"),
                    }
                }
            }
        }
        let now = self.now();
        // The artifact is source-bound, or it is refused before the provider is called.
        let prov = match self.verify_provenance(op, hex_digest, now) {
            Ok(p) => p,
            Err(e) => return refuse(422, &format!("deploy_provenance_refused: {e}")),
        };
        // Production needs an approval for this digest now. It is checked again, and spent, at promotion.
        // DEFEAT HOOK (test build only, `defeat.rs`): skip the approval, here and at promotion.
        if manifest.environment == Environment::Production
            && !crate::defeat::on(crate::defeat::Hook::SkipPromotionApproval)
        {
            match self.verify_approval(hex_digest, now) {
                Ok((_, id)) => {
                    if self.spent_by(&id).is_some() {
                        return refuse(422, "deploy_approval_refused: approval_already_spent");
                    }
                }
                Err(e) => return refuse(422, &format!("deploy_approval_refused: {e}")),
            }
        }
        let appkey = Self::appkey(&op.tenant_id, &project, &manifest.name);
        let mut app = match self.load_app(&appkey) {
            Ok(Some(a)) => a,
            Ok(None) => App {
                tenant_id: op.tenant_id.clone(),
                project_id: project.clone(),
                name: manifest.name.clone(),
                domain: manifest.route.domain.clone(),
                next_generation: 1,
                route_generation: None,
                schema_version: None,
                active_operation: None,
                generations: Vec::new(),
                removing: false,
                removed: false,
                restores: 0,
                rollback: None,
                health: HealthState::default(),
            },
            Err(e) => return Submit::Unknown { detail: e },
        };
        if app.domain != manifest.route.domain {
            return refuse(
                422,
                "deploy_domain_change_refused: an application keeps its domain",
            );
        }
        if app.active_operation.is_some() {
            return refuse(409, "deploy_in_progress");
        }
        if app.removing || app.rollback.is_some() {
            return refuse(
                409,
                "deploy_app_busy: a removal or a rollback is still finishing",
            );
        }
        // The master seed and data-move policy.
        let mut needs_seed = false;
        if let Some(db) = &manifest.database {
            if let Some(have) = app.schema_version {
                if db.schema_version < have {
                    return refuse(
                        422,
                        &format!(
                            "deploy_schema_downgrade: schema {} is below the promoted {have}; there is no down-migration",
                            db.schema_version
                        ),
                    );
                }
                needs_seed = db.schema_version > have;
            }
            if manifest.environment == Environment::Production
                && (needs_seed || app.schema_version.is_none())
                && db.seed_command.as_ref().is_none_or(|c| c.is_empty())
            {
                return refuse(
                    422,
                    "deploy_seed_missing: a production schema change runs the master seed as a pre-rollout job (database.seed_command)",
                );
            }
            if app.schema_version.is_none() {
                // The first schema is applied by the seed too.
                needs_seed = db.seed_command.as_ref().is_some_and(|c| !c.is_empty());
            }
        }
        // The previous generation, and whether a writable volume forces a handoff.
        let previous = app
            .route_generation
            .and_then(|g| app.generations.iter().find(|x| x.generation == g).cloned());
        let mut outage = false;
        if let Some(prev) = &previous {
            let mine: BTreeSet<String> = manifest
                .volume_decls()
                .iter()
                .map(|v| Self::volume_name(&op.tenant_id, &project, v))
                .collect();
            outage = prev
                .manifest
                .volume_decls()
                .iter()
                .any(|v| mine.contains(&Self::volume_name(&op.tenant_id, &project, v)));
            if outage && manifest.rollback.target != "previous" {
                return refuse(
                    422,
                    "deploy_rollback_target_required: a handoff of a shared writable volume stops the promoted generation, so rollback.target must be previous",
                );
            }
        }
        // Tenant isolation: the domain and the volumes.
        if let Err(e) = self.claim_domain(
            &op.tenant_id,
            &project,
            &manifest.name,
            &manifest.route.domain,
        ) {
            return refuse(422, &e);
        }
        for v in manifest.volume_decls() {
            let name = Self::volume_name(&op.tenant_id, &project, v);
            if let Err(e) = self.claim_volume(&op.tenant_id, &project, &name, v.existing.is_some())
            {
                return refuse(422, &e);
            }
        }
        let generation = app.next_generation;
        let mut rec = Record {
            operation_id: op.operation_id.clone(),
            request_id: op.request_id.clone(),
            tenant_id: op.tenant_id.clone(),
            project_id: project.clone(),
            appkey: appkey.clone(),
            commit_sha: op.commit_sha.clone(),
            manifest_digest: op.manifest_digest.clone(),
            manifest_sha256: hex::encode(Sha256::digest(&manifest_bytes)),
            artifact_digest,
            tool_version: op.tool_version.clone(),
            policy_version: op.policy_version.clone(),
            manifest,
            generation,
            previous_generation: previous.as_ref().map(|g| g.generation),
            outage,
            needs_seed,
            phase: Phase::Admitted,
            created_unix: now,
            started_unix: None,
            outage_unix: None,
            outage_secs: None,
            cancel_requested: false,
            cancel_after_promotion: false,
            failure: None,
            provenance: prov,
            approval: None,
            services: Vec::new(),
            seed: None,
            restore_n: 0,
            restore_unix: None,
            restore: Vec::new(),
            route_promoted: false,
            rolled_back_to: None,
            events: Vec::new(),
            finished: None,
        };
        rec.services = self.all_specs(&rec).into_iter().map(|(s, _)| s).collect();
        self.event(
            &mut rec,
            "admitted_request",
            "provenance verified, policy admitted",
        );
        // The intent is durable before the provider hears of it.
        if let Err(e) = self.save(&rec) {
            return Submit::Unknown { detail: e };
        }
        app.next_generation = generation + 1;
        // A removed application is deployed again as a new generation. Its volume data was kept.
        app.removed = false;
        app.active_operation = Some(rec.operation_id.clone());
        app.generations.push(self.new_gen(&rec));
        if let Err(e) = self.save_app(&appkey, &app) {
            return Submit::Unknown { detail: e };
        }
        Submit::Accepted
    }

    fn query(&self, operation_id: &str) -> Result<Lookup, String> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let Some(mut rec) = self.load(operation_id)? else {
            return Ok(Lookup::Absent);
        };
        self.reconcile(&mut rec).map(|r| Lookup::Found(Box::new(r)))
    }

    fn cancel(&self, operation_id: &str) -> Result<(), String> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let Some(mut rec) = self.load(operation_id)? else {
            return Ok(());
        };
        if rec.finished.is_some() {
            return Ok(());
        }
        if rec.route_promoted {
            // The route moved already. A cancel cannot undo a promotion.
            rec.cancel_after_promotion = true;
            self.event(
                &mut rec,
                "cancel_ignored",
                "the route was promoted before the cancel",
            );
            return self.save(&rec);
        }
        rec.cancel_requested = true;
        self.event(&mut rec, "cancel_requested", "");
        self.save(&rec)?;
        // Stop the new generation's exact incarnations now. Platform learns the result from a later lookup only.
        let mut mine = rec.services.clone();
        mine.extend(rec.seed.clone());
        for s in &mine {
            self.stop_svc(s)?;
        }
        Ok(())
    }
}

// ---- Routing and wiring ----

/// The dispatcher's executor: deployment operations go to the deployment executor, and everything else goes
/// where it went before. With no deployment executor configured nothing changes.
struct RoutedDeploys {
    deploy: Arc<DeployExecutor>,
    other: Option<Arc<dyn Executor>>,
}

impl Executor for RoutedDeploys {
    fn name(&self) -> &'static str {
        if self.other.is_some() {
            "deployment+other"
        } else {
            "deployment"
        }
    }

    fn submit(&self, op: &Operation) -> Submit {
        if op.kind == "deployment" {
            return self.deploy.submit(op);
        }
        match &self.other {
            Some(o) => o.submit(op),
            None => refuse(503, "executor_unavailable"),
        }
    }

    fn query(&self, operation_id: &str) -> Result<Lookup, String> {
        if self.deploy.holds(operation_id) {
            return self.deploy.query(operation_id);
        }
        match &self.other {
            Some(o) => o.query(operation_id),
            None => Ok(Lookup::Absent),
        }
    }

    fn cancel(&self, operation_id: &str) -> Result<(), String> {
        if self.deploy.holds(operation_id) {
            return self.deploy.cancel(operation_id);
        }
        match &self.other {
            Some(o) => o.cancel(operation_id),
            None => Ok(()),
        }
    }
}

/// The deployment executor from the environment, or `None` when `PLATFORM_DEPLOY_POLICY` is unset. A policy
/// without a socket and a token, or any bad setting, is an error: the worker refuses to start rather than leave
/// deployment requests to a fallback.
pub fn from_env(root: &Path) -> Result<Option<Arc<DeployExecutor>>, String> {
    let Ok(policy_path) = std::env::var("PLATFORM_DEPLOY_POLICY") else {
        return Ok(None);
    };
    let text = fs::read_to_string(&policy_path)
        .map_err(|e| format!("cannot read PLATFORM_DEPLOY_POLICY {policy_path}: {e}"))?;
    let policy = Policy::parse(&text)?;
    let need = |name: &str| {
        std::env::var(name).map_err(|_| format!("{name} is required with PLATFORM_DEPLOY_POLICY"))
    };
    let socket = need("PLATFORM_DEPLOY_FASTENV_SOCKET")?;
    let token = need("PLATFORM_DEPLOY_FASTENV_TOKEN_FILE")?;
    let deployment = std::env::var("PLATFORM_DEPLOY_FASTENV_DEPLOYMENT")
        .unwrap_or_else(|_| "platform-apps".into());
    let session = session(root)?;
    let host = NativeJobs::connect(Path::new(&socket), Path::new(&token), &deployment, &session)?;
    // DEFEAT HOOK (test build only, `defeat.rs`): run a credentialed service on an activation that consumed no receipt.
    #[cfg(debug_assertions)]
    if crate::defeat::on(crate::defeat::Hook::SkipCredentialReceiptCheck) {
        host.set_defeat(melt_runtime::native_job::JobDefeat::SkipReceiptCheck);
    }
    let verifier =
        match (
            &policy.production,
            std::env::var("PLATFORM_DEPLOY_OPERATOR_KEYFILE"),
        ) {
            (Some(_), Ok(keyfile)) => Some(OperatorVerifier::from_keyfile(Path::new(&keyfile))?),
            (Some(_), Err(_)) => return Err(
                "PLATFORM_DEPLOY_OPERATOR_KEYFILE is required when the policy offers production"
                    .into(),
            ),
            (None, _) => None,
        };
    let mut exec = DeployExecutor::new(Arc::new(host), root.to_path_buf(), policy, verifier)?;
    if let Ok(origin) = std::env::var("PLATFORM_DEPLOY_TELEMETRY_ENDPOINT") {
        if !(origin.starts_with("http://") || origin.starts_with("https://"))
            || origin.ends_with('/')
        {
            return Err(
                "PLATFORM_DEPLOY_TELEMETRY_ENDPOINT must be an http(s) origin with no trailing slash"
                    .into(),
            );
        }
        exec = exec.with_telemetry_endpoint(origin);
    }
    let dir =
        |name: &str, default: PathBuf| std::env::var(name).map(PathBuf::from).unwrap_or(default);
    exec = exec.with_dirs(
        dir(
            "PLATFORM_DEPLOY_PROVENANCE_DIR",
            root.join("deployments").join("provenance"),
        ),
        dir(
            "PLATFORM_DEPLOY_APPROVALS_DIR",
            root.join("deployments").join("approvals"),
        ),
    );
    Ok(Some(Arc::new(exec)))
}

/// The session ID that request IDs derive from. It is made once and kept, so a restart resends the same
/// request IDs and the provider starts nothing twice.
fn session(root: &Path) -> Result<String, String> {
    let path = root.join("deployments").join("session");
    if let Ok(s) = fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if crate::registry::uuid_shape(&s).is_some() {
            return Ok(s);
        }
        return Err("the deployment session file is not a UUID".into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    fs::create_dir_all(root.join("deployments")).map_err(|e| format!("deploy_store: {e}"))?;
    fs::write(&path, &id).map_err(|e| format!("deploy_store: {e}"))?;
    Ok(id)
}

/// The executor the dispatcher uses with deployments routed to `deploy`. The lease timeout the dispatcher checks
/// is the longer of the two.
pub fn executor(
    deploy: Option<Arc<DeployExecutor>>,
    other: Option<Configured>,
) -> Option<Configured> {
    let Some(deploy) = deploy else {
        return other;
    };
    let timeout = other
        .as_ref()
        .map(|(_, t)| *t)
        .unwrap_or(Duration::from_secs(10))
        .max(Duration::from_secs(10));
    Some((
        Arc::new(RoutedDeploys {
            deploy,
            other: other.map(|(e, _)| e),
        }),
        timeout,
    ))
}

#[cfg(test)]
mod tests;
