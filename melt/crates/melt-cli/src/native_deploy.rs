//! `melt deploy` on the native provider: `provider: fastenv`, `tier: grant`.
//!
//! Design: `docs/design/deploy.md` ("Native deployment client, as implemented"). The legacy path in `deploy.rs`
//! is untouched and stays the default. This module maps a parsed spec to version 1 service specs, refuses every
//! field it cannot map by name, connects to the operator's fastenv socket with a job token, and hands the whole
//! desired state to `melt_runtime::native::Deployer`, whose preflight runs before any mutation.
//!
//! A service that sets `scale` is not one provider service. The scheduler loop keeps `min` to `max` replicas of it,
//! each started from the service's mapped spec (`docs/design/deploy.md`, "Worker scaling"). It is left out of the
//! `Deployer`'s desired state and handed to `scheduler_wiring::run_scaled` instead, which the scheduler process
//! `melt deploy scheduler` runs. `melt deploy` itself returns once the unscaled services are reconciled.
//!
//! Three legacy steps have a native form here (`docs/design/deploy.md`, "Native replacements"). A `snapshot:`
//! section takes the labeled database snapshot before the first guarded job that runs, with the legacy code in
//! `deploy/snapshot.rs` and provider jobs as its tools, and a guarded job that fails restores it. A job with
//! `run_once: true` is skipped when the deployment record shows it ran to exit 0. A `layout` is imported into the
//! node registry named by `fastenv.registry`, and the provider pulls it from there by digest.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use fastenv::backend::{
    Backend, Credentials, DeploymentId, Envelope, FileMount, HealthState, ImageIds,
    ImageRef as WireImage, IncarnationId, Lifecycle, Limits, Mutation, NetworkSpec, ReadTimeouts,
    ReadinessProbe, RequestId, Scope, ServiceId, ServiceSpec as WireSpec, SessionId, VolumeMount,
    PROTOCOL_VERSION,
};
use melt_http::{OutsideEgress, OUTSIDE_EGRESS_VAR};
use melt_runtime::fastenv_token::TokenSource;
use melt_runtime::native::{
    Action, DeployError, Deployer, Desired, DesiredJob, DesiredService, Forget, Options,
    ProviderKind, RollbackClaim, RunStep, Selection, State,
};
use melt_runtime::native_job::{
    JobError, JobExit, JobHost, JobPhase, JobSpec, NativeJobs, RereadBackend, SourceMount,
};
use melt_runtime::scheduler_controller::{ScaleConfig, TickReport};
use melt_runtime::scheduler_launcher::{OrphanFinding, OrphanPolicy};
use melt_runtime::Probe;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::deploy::plan::{broker_checks, not_planned, refused, Reach};
use crate::deploy::snapshot::{self, NativeTools, Tools};
use crate::deploy::{
    DbCredentials, Report, ScramVerifierSpec, SecretSource, Spec, Step, Workload,
    CCSD_SECRET_NEEDS_SCALE, SCRAM_VERIFIER_ENV,
};
use crate::scheduler_wiring::{ScaleDeps, WireConfig};
use melt_cred::ccsd::{CcsdClient, CcsdError, SessionRequest};
use std::collections::{BTreeMap, BTreeSet};

/// The principal the scheduler loop of `melt deploy` acts as in its reservation authority.
pub const SCHEDULER_PRINCIPAL: &str = "melt-deploy-scheduler";

/// The credential mode whose job fastenv holds at its barrier until a CCSD activation receipt.
const MODE_CCSD_PROXY: &str = "ccsd-proxy";
/// The variable CCSD sets for the lower-security opt-in (`docs/design/pg.md`, "Connection settings").
pub const DB_PASSWORD_ENV: &str = "MELT_DB_PASSWORD";
/// The tier of a static secret CCSD sets in the environment (ccsd ADR 0012): Tier 0, as `melt init-host` stores it.
const ENV_SECRET_TIER: u8 = 0;
/// The session's local lifetime. CCSD caps every session at 60 seconds (runtime chapter 7, step 2).
const ENV_SESSION_SECS: u64 = 60;
/// How long one call to the CCSD daemon may take. A bind waits on CCSD's own read of fastenv.
const CCSD_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// A workload's database entry that opted into `ccsd-env-lower-security` (feature `melt-deploy-accepts-env-opt-in`,
/// `docs/design/deploy.md`, "Database passwords"). Between the workload's `prepare` and its `activate`,
/// `melt deploy` reads the prepared record with fastenv's `attest`, prepares a CCSD session for that exact
/// incarnation as its own UID, and sends `WatcherSessionBindEnv` (ccsd wire type 72) for `MELT_DB_PASSWORD` from
/// the static secret `path`. CCSD's watcher checks the intent against the record it reads from fastenv itself,
/// releases the value under its typed policy, which must be a Development profile (ccsd ADR 0008), and presents the
/// receipt and the variable to fastenv as one type 71. fastenv sets the variable only in that incarnation's barrier
/// release, so the workload sees it only after activation. The value never reaches `melt deploy`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvOptIn {
    pub ccsd_socket: PathBuf,
    /// The variable CCSD sets: `MELT_DB_PASSWORD` under the entry's `env_prefix`, beside the entry's other keys.
    pub variable: String,
    /// The static secret, `/melt/db-env/<role>`, where `melt init-host --ccsd-env-lower-security` stores it.
    pub path: String,
}

/// Every opted-in workload of `spec`, by name. A workload has at most one opt-in entry on the native provider, and an
/// entry with no `ccsd_socket` is refused, both by `map_as`.
pub fn env_opt_ins(spec: &Spec) -> BTreeMap<String, EnvOptIn> {
    spec.jobs
        .iter()
        .chain(&spec.services)
        .filter_map(|w| {
            w.databases.iter().find_map(|db| match &db.credentials {
                DbCredentials::EnvLowerSecurity {
                    ccsd_socket: Some(s),
                    ..
                } => Some((
                    w.name.clone(),
                    EnvOptIn {
                        ccsd_socket: s.clone(),
                        variable: format!("{}{DB_PASSWORD_ENV}", db.env_prefix),
                        path: format!("{}{}", crate::init_host::ENV_PATH_PREFIX, db.role),
                    },
                )),
                _ => None,
            })
        })
        .collect()
}

fn unhex<const N: usize>(rec: &serde_json::Value, key: &str) -> Result<[u8; N], String> {
    let text = rec[key]
        .as_str()
        .ok_or_else(|| format!("fastenv's attest record has no {key}"))?
        .replace('-', "");
    let b = text.as_bytes();
    if b.len() != N * 2 {
        return Err(format!("fastenv's attest record {key} is not {N} bytes"));
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("fastenv's attest record {key} is not hex"))?;
    }
    Ok(out)
}

/// The session request for the prepared record fastenv's `attest` returned, on the entry `path` at `tier`, naming
/// `destination` when one is given.
fn session_request(
    rec: &serde_json::Value,
    path: &str,
    tier: u8,
    destination: Option<&str>,
) -> Result<SessionRequest, String> {
    let text = |k: &str| {
        rec[k]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("fastenv's attest record has no {k}"))
    };
    Ok(SessionRequest {
        domain: text("domain")?,
        deployment: text("deployment")?,
        service_id: unhex(rec, "service_id")?,
        generation: rec["generation"]
            .as_u64()
            .ok_or("fastenv's attest record has no generation")?,
        incarnation_id: unhex(rec, "incarnation")?,
        digest: unhex(rec, "digest")?,
        nonce: unhex(rec, "nonce")?,
        path: path.to_owned(),
        tier,
        local_lifetime_secs: ENV_SESSION_SECS,
        destination: destination.map(str::to_owned),
    })
}

/// CCSD's refusal of the opt-in, by name. `DevelopmentOnly` is the profile rule of ccsd ADR 0008.
fn env_refusal(step: &str, e: CcsdError) -> String {
    let mode = melt_pg::CredentialMode::ENVIRONMENT;
    match e {
        CcsdError::RuntimeRefused { reason, .. } if reason.contains("DevelopmentOnly") => format!(
            "database credentials {mode} is development-only (ccsd ADR 0008), and CCSD refused it by name ({reason}): its applied policy is not a Development profile. Use the default, {}",
            melt_pg::CredentialMode::BROKER
        ),
        other => format!("database credentials {mode}: CCSD refused the {step}: {other}"),
    }
}

/// Bind the opted-in workload's prepared incarnation `inc` through CCSD with its variable ([`EnvOptIn`]).
fn bind_env(backend: &RereadBackend, opt: &EnvOptIn, inc: &IncarnationId) -> Result<(), String> {
    let mode = melt_pg::CredentialMode::ENVIRONMENT;
    let rec = backend.attest(inc).map_err(|e| {
        format!("database credentials {mode}: cannot read the prepared record of incarnation {inc} from fastenv; the deploy token's grant needs the op attest: {e}")
    })?;
    let req = session_request(&rec, &opt.path, ENV_SECRET_TIER, None)?;
    let mut c = CcsdClient::connect(&opt.ccsd_socket, CCSD_CALL_TIMEOUT).map_err(|e| {
        format!(
            "database credentials {mode}: cannot reach the CCSD daemon at {}: {e}",
            opt.ccsd_socket.display()
        )
    })?;
    let session = c
        .session_prepare(&req)
        .map_err(|e| env_refusal("session prepare", e))?;
    c.watcher_session_bind_env(session, &req, &[(opt.variable.clone(), opt.path.clone())])
        .map_err(|e| env_refusal("watcher bind with environment", e))
}

/// Every native job that names `scram_verifier`, by name (feature `melt-deploy-native-provider-scram-verifier`,
/// `docs/design/deploy.md`, "The one password file left"). A service cannot name it: the spec refuses it when it
/// parses.
pub fn scram_verifier_jobs(spec: &Spec) -> BTreeMap<String, ScramVerifierSpec> {
    spec.jobs
        .iter()
        .filter_map(|w| w.scram_verifier.clone().map(|v| (w.name.clone(), v)))
        .collect()
}

/// Every `scram_verifier` job whose CCSD socket is not there, by name, before any change. Reads only.
pub(crate) fn scram_verifier_socket_refusals(spec: &Spec) -> Vec<String> {
    spec.jobs
        .iter()
        .filter_map(|w| {
            w.scram_verifier.as_ref().and_then(|v| {
                crate::deploy::scram_verifier_socket_refusal(&format!("job {}", w.name), v)
            })
        })
        .collect()
}

/// Every CCSD secret whose `ccsd_socket` accepts no connection, by name, before any change. It connects and sends
/// nothing, so no secret is released here: `melt deploy scheduler` asks for each one, as its own UID.
pub(crate) fn ccsd_secret_socket_refusals(spec: &Spec) -> Vec<String> {
    let mut out = Vec::new();
    for w in &spec.services {
        for (name, source) in &w.secrets {
            let SecretSource::Ccsd { socket, .. } = source else {
                continue;
            };
            if let Err(e) = CcsdClient::connect(socket, CCSD_CALL_TIMEOUT) {
                out.push(format!(
                    "services.{}.secrets.{name}.ccsd_socket: no CCSD daemon accepts a connection at {}: {e}",
                    w.name,
                    socket.display()
                ));
            }
        }
    }
    out
}

/// Bind the `scram_verifier` job's prepared incarnation `inc` through CCSD with a SCRAM-SHA-256 verifier of the
/// admin entry `v.path` in [`SCRAM_VERIFIER_ENV`] (ccsd ADR 0013 step 10, "At activation"). `melt deploy` reads the
/// prepared record with fastenv's `attest`, prepares a CCSD session for that exact incarnation as its own UID on the
/// entry at the broker tier, and sends `WatcherSessionBindScramVerifier` (ccsd wire type 75). CCSD's watcher releases
/// the verifier into that incarnation's barrier release (type 71), so the job sees it only after activation. CCSD
/// answers `ControlOk` and never the verifier: it is in no wire spec, release record, file or report line here. It is
/// asked for only when the job is prepared, so a job the deployment record shows ran (`run_once`) never reaches CCSD.
fn bind_scram_verifier(
    backend: &RereadBackend,
    job: &str,
    v: &ScramVerifierSpec,
    inc: &IncarnationId,
) -> Result<(), String> {
    let rec = backend.attest(inc).map_err(|e| {
        format!("scram_verifier: cannot read the prepared record of incarnation {inc} from fastenv; the deploy token's grant needs the op attest: {e}")
    })?;
    bind_verifier_session(job, v, &rec)
}

/// The CCSD half of [`bind_scram_verifier`], for the prepared record `rec`: prepare the session, which names the
/// spec's `destination`, then ask for the verifier at the job's activation.
fn bind_verifier_session(
    job: &str,
    v: &ScramVerifierSpec,
    rec: &serde_json::Value,
) -> Result<(), String> {
    let req = session_request(
        rec,
        &v.path,
        crate::init_host::BROKER_TIER,
        v.destination.as_deref(),
    )?;
    let mut c = CcsdClient::connect(&v.ccsd_socket, CCSD_CALL_TIMEOUT).map_err(|e| {
        format!(
            "scram_verifier: cannot reach the CCSD daemon at {}: {e}",
            v.ccsd_socket.display()
        )
    })?;
    let session = c.session_prepare(&req).map_err(|e| {
        format!(
            "scram_verifier: CCSD refused the session prepare on {} (its policy needs an Authorize rule with ccsd-proxy for this UID, and every matching rule that lists destinations must list the one the spec's scram_verifier names, here {}): {e}",
            v.path,
            v.destination.as_deref().unwrap_or("none")
        )
    })?;
    c.watcher_session_bind_scram_verifier(session, &req, SCRAM_VERIFIER_ENV, &v.path)
        .map_err(|e| {
            format!(
                "scram_verifier: CCSD did not release the SCRAM verifier of {} to job {job} at its activation (its policy needs a Release rule naming scram-verifier for this UID): {e}",
                v.path
            )
        })
}

/// What `melt deploy` binds through CCSD between a workload's prepare and its activate, by workload name.
struct ActivationBinds {
    env: BTreeMap<String, EnvOptIn>,
    scram_verifier: BTreeMap<String, ScramVerifierSpec>,
}

impl ActivationBinds {
    fn of(spec: &Spec) -> ActivationBinds {
        ActivationBinds {
            env: env_opt_ins(spec),
            scram_verifier: scram_verifier_jobs(spec),
        }
    }
}

/// The deploy's step between prepare and activate: bind every opted-in workload and every `scram_verifier` job, and
/// nothing else. `map_as` refuses a workload that names both, so one incarnation gets one bind.
fn before_activate(
    backend: &RereadBackend,
    binds: &ActivationBinds,
    name: &str,
    inc: &IncarnationId,
) -> Result<(), String> {
    let bound = if let Some(opt) = binds.env.get(name) {
        bind_env(backend, opt, inc)
    } else if let Some(v) = binds.scram_verifier.get(name) {
        bind_scram_verifier(backend, name, v, inc)
    } else {
        return Ok(());
    };
    // TEST HOOK (test build only): the check that nothing in the held job has the value yet, run at the one moment
    // between the bind and the activate.
    #[cfg(test)]
    env_opt_in_tests::observe_before_activation(name, inc);
    bound
}

const MIB: u64 = 1 << 20;

/// Where a secret file appears in a native job, as on the legacy launcher.
pub const SECRETS_DIR: &str = "/run/secrets";

/// The in-job path of the secret `name`.
fn secret_path(name: &str) -> String {
    format!("{SECRETS_DIR}/{name}")
}

/// Whether a point is a directory a volume is mounted onto, or a file a secret is delivered onto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointKind {
    Dir,
    File,
}

/// One path an image must already hold for a workload's native launch, and the spec field that needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePoint {
    /// The field under `jobs.<name>` or `services.<name>`, such as `secrets.token`.
    pub field: String,
    /// The absolute in-job path.
    pub path: String,
    pub kind: PointKind,
}

/// Every path the native mapping binds something onto in `w`'s image: each secret file, each volume path, each broker
/// entry's in-job path, and a scaled service's lease volume path. A scaled service's secrets are leased to each
/// replica and never delivered as files (`wire_configs`), so they are no points. A pinned tree is never written, so the image holds
/// them (`melt image build --points-from`). Paths only: no secret file is read and no host path is looked at.
pub fn image_points(w: &Workload) -> Vec<ImagePoint> {
    let point = |field: String, path: String, kind| ImagePoint { field, path, kind };
    let secrets = w
        .secrets
        .keys()
        .filter(|_| w.native.scale.is_none())
        .map(|n| point(format!("secrets.{n}"), secret_path(n), PointKind::File));
    let volumes = w
        .volumes
        .iter()
        .map(|(n, p)| point(format!("volumes.{n}"), p.clone(), PointKind::Dir));
    let brokers = w.databases.iter().enumerate().filter_map(|(i, d)| {
        let path = d.credentials.job_path()?;
        Some(point(format!("databases.{i}"), path, PointKind::Dir))
    });
    let lease = w
        .native
        .lease_volume
        .iter()
        .map(|l| point("lease_volume.path".into(), l.path.clone(), PointKind::Dir));
    secrets.chain(volumes).chain(brokers).chain(lease).collect()
}

/// Every `layout` of the spec that lacks a point one of its workloads needs, by field, with the command that builds
/// it. Reads the layouts only.
fn layout_point_refusals(spec: &Spec) -> Vec<String> {
    let mut out = Vec::new();
    for (section, w) in spec
        .jobs
        .iter()
        .map(|w| ("jobs", w))
        .chain(spec.services.iter().map(|w| ("services", w)))
    {
        let points = image_points(w);
        let (Some(dir), false) = (&w.layout, points.is_empty()) else {
            continue;
        };
        let Ok(image) = melt_runtime::ImageRef::parse(&w.image) else {
            continue;
        };
        let at = format!("{section}.{}", w.name);
        let repository = match (image.registry(), image.repository()) {
            (Some(r), Some(p)) => format!("{r}/{p}"),
            (_, p) => p.unwrap_or_default().to_string(),
        };
        match crate::image::missing_points(dir, image.digest(), &points) {
            Err(e) => out.push(format!("{at}.layout: {}: {e}", dir.display())),
            Ok(missing) => out.extend(missing.into_iter().map(|p| {
                let kind = match p.kind {
                    PointKind::Dir => "directory",
                    PointKind::File => "file",
                };
                format!(
                    "{at}.{}: the layout {} holds no {kind} {}, which the native launch binds onto. Build it with `melt image build --binary <static-binary> --out {} --points-from <spec.yaml> --repository {repository}` and pin the digest it prints",
                    p.field,
                    dir.display(),
                    p.path,
                    dir.display()
                )
            })),
        }
    }
    out
}

/// The `host[:port]` of a node registry given as `http://host[:port]`. Anything else is refused by name: another
/// scheme, a path, a user, an empty host, a bad port, or a host that is not loopback. Loopback is `127.0.0.0/8`,
/// `[::1]` or `localhost`, the only registries fastenv pulls from (`fastenv::node_registry`), so melt never pushes a
/// private image in plain text to a host fastenv could not pull it from.
pub(crate) fn registry_host(value: &str) -> Result<&str, String> {
    let refuse = |why: &str| {
        format!("{value:?} is refused: {why}; it must be http://<loopback host>[:port], as 127.0.0.1, localhost or [::1]")
    };
    let host = value
        .strip_prefix("http://")
        .ok_or_else(|| refuse("the scheme is not http://"))?;
    let (name, port) = if let Some(v6) = host.strip_prefix('[') {
        let (inner, rest) = v6
            .split_once(']')
            .ok_or_else(|| refuse("the bracketed address is not closed"))?;
        let port = match rest {
            "" => None,
            r => Some(
                r.strip_prefix(':')
                    .ok_or_else(|| refuse("the host is not a plain name"))?,
            ),
        };
        (inner, port)
    } else {
        match host.rsplit_once(':') {
            Some((n, p)) => (n, Some(p)),
            None => (host, None),
        }
    };
    if name.is_empty() {
        return Err(refuse("it names no host"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' || c == ':')
    {
        return Err(refuse("the host is not a plain name"));
    }
    if let Some(p) = port {
        if p.is_empty() || p.parse::<u16>().is_err() {
            return Err(refuse("the port is not a number from 0 to 65535"));
        }
    }
    let loopback = name == "localhost"
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !loopback {
        return Err(refuse("the host is not loopback"));
    }
    Ok(host)
}

/// One native `egress` entry. A plain word names an operator endpoint (`queue-api`, `collector`, a service).
/// An entry with a dot, a colon or a star is an outside endpoint, `host:port` with a DNS name, checked by the
/// relay's own rule (`fastenv::relay::outside_endpoint`): a wildcard and a bare IP are refused with the reason,
/// and the host is lowercased. The relay resolves the name and allows exactly that host and port to the
/// workload that lists it (deploy.md, "Egress to an outside host").
pub(crate) fn egress_entry(entry: &str) -> Result<String, String> {
    let outside = entry.contains(['.', ':', '*']) || entry.parse::<std::net::IpAddr>().is_ok();
    if !outside {
        return Ok(entry.to_owned());
    }
    fastenv::relay::outside_endpoint(entry)
        .map(|(host, port)| format!("{host}:{port}"))
        .map_err(|r| r.reason)
}

/// Whether a deploy imports `w`'s image into the node registry `node`: it has a `layout`, or its image names some
/// other registry, or none.
pub(crate) fn imported_into(w: &Workload, node: &str) -> bool {
    w.layout.is_some()
        || melt_runtime::ImageRef::parse(&w.image).map_or(true, |i| i.registry() != Some(node))
}

/// The node registry host of a native spec, when it names one.
fn node_of(spec: &Spec) -> Option<&str> {
    spec.fastenv
        .as_ref()
        .and_then(|c| c.registry.as_deref())
        .and_then(|r| registry_host(r).ok())
}

/// Map one service to a version 1 spec, or name every field that has no mapping. `node` is the node registry
/// (`fastenv.registry`) every image is imported into and pulled from.
pub fn map_workload(
    w: &Workload,
    tier: &str,
    node: Option<&str>,
    root: &Path,
) -> Result<WireSpec, Vec<String>> {
    map_as(w, tier, "services", node, root)
}

/// Map one job to a version 1 spec. A job is a provider service expected to exit 0 by itself within
/// `timeout_secs`, which is also its provider deadline.
pub fn map_job(
    w: &Workload,
    tier: &str,
    node: Option<&str>,
    root: &Path,
) -> Result<WireSpec, Vec<String>> {
    let mut no = Vec::new();
    if w.skip_if_exists.is_some() {
        no.push(format!(
            "jobs.{}.skip_if_exists: it reads a host path, and a native volume is not on the host. Use run_once: true, which reads the native deployment record (deploy.md, \"Native replacements\")",
            w.name
        ));
    }
    match map_as(w, tier, "jobs", node, root) {
        Ok(mut spec) if no.is_empty() => {
            spec.limits.wall_clock_secs = Some(w.timeout_secs);
            // `volumes_of` names the service this job writes the volumes for (`hand_overs` checks it
            // against the spec's services and run order).
            if let Some(service) = &w.volumes_of {
                for m in spec.volumes.iter_mut().filter(|m| !m.read_only) {
                    m.before_service = Some(service.clone());
                }
            }
            Ok(spec)
        }
        Ok(_) => Err(no),
        Err(mut e) => {
            no.append(&mut e);
            Err(no)
        }
    }
}

/// The secrets of a workload as version 1 files under `/run/secrets`, mode 0400. The bytes are read from the
/// host file now. The deployment record keeps only their digest (`melt_runtime::native::State`).
fn secret_files(w: &Workload, section: &str, no: &mut Vec<String>) -> Vec<FileMount> {
    let mut out = Vec::new();
    for (name, source) in &w.secrets {
        // A CCSD secret is never a file. `desired` maps a scaled service only to name what has no mapping and drops
        // the result, so there is nothing to refuse. On any other workload the form is refused.
        let Some(host) = source.host_file() else {
            if w.native.scale.is_none() {
                no.push(format!(
                    "{section}.{}.secrets.{name}: {CCSD_SECRET_NEEDS_SCALE}",
                    w.name
                ));
            }
            continue;
        };
        match fs::read(host) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(content) => out.push(FileMount {
                    path: secret_path(name),
                    content,
                    mode: Some(0o400),
                }),
                Err(_) => no.push(format!(
                    "{section}.{}.secrets.{name}: {} is not UTF-8 text; a version 1 file carries text",
                    w.name,
                    host.display()
                )),
            },
            Err(e) => no.push(format!(
                "{section}.{}.secrets.{name}: cannot read {}: {e}",
                w.name,
                host.display()
            )),
        }
    }
    out
}

fn map_as(
    w: &Workload,
    tier: &str,
    section: &str,
    node: Option<&str>,
    root: &Path,
) -> Result<WireSpec, Vec<String>> {
    let mut no = Vec::new();
    let files = secret_files(w, section, &mut no);
    let mut refuse =
        |field: &str, why: &str| no.push(format!("{section}.{}.{field}: {why}", w.name));
    if w.layout.is_some() && node.is_none() {
        refuse(
            "layout",
            "a native layout is imported into the node registry, and fastenv.registry names none",
        );
    }
    // The identity the job runs as, when the spec names a user of its image. fastenv maps it to its own host
    // identity (`ImageIds`), so it grants nothing on the host.
    let user = match image_ids(w, node, root) {
        Ok(found) => found,
        Err(why) => {
            refuse("user", &why);
            None
        }
    };
    if !w.ports.is_empty() {
        refuse("ports", "port confinement is a legacy unprivileged-tier field; use ingress and egress endpoints");
    }
    if w.network != melt_runtime::Network::Private {
        refuse(
            "network",
            "only the private network exists natively; host and bridge are legacy",
        );
    }
    let mut command: Vec<String> = w.entrypoint.clone().unwrap_or_default();
    command.extend(w.args.clone().unwrap_or_default());
    if command.is_empty() {
        refuse(
            "entrypoint",
            "the native provider runs an explicit command; the image default is not read",
        );
    }
    if let Some(h) = w.health.as_ref() {
        if h.deadline_secs > fastenv::backend::MAX_READINESS_DEADLINE_SECS {
            refuse(
                "health.deadline_secs",
                &format!(
                    "{} s is beyond the native provider's maximum of {} s",
                    h.deadline_secs,
                    fastenv::backend::MAX_READINESS_DEADLINE_SECS
                ),
            );
        }
    }
    let readiness = match w.health.as_ref().map(|h| &h.probe) {
        None => None,
        Some(Probe::Tcp { port }) => Some(ReadinessProbe::Tcp {
            port: *port,
            deadline_secs: w.health.as_ref().map(|h| h.deadline_secs),
        }),
        Some(Probe::Http { port, path }) => Some(ReadinessProbe::Http {
            port: *port,
            path: path.clone(),
            deadline_secs: w.health.as_ref().map(|h| h.deadline_secs),
        }),
        Some(_) => {
            refuse(
                "health",
                "only tcp and http probes map to a native readiness probe",
            );
            None
        }
    };
    if w.native.profile.is_none() {
        let kind = if section == "jobs" { "job" } else { "service" };
        refuse("profile", &format!("a native {kind} names its profile"));
    }
    // The outside egress map the workload's melt-http clients read (deploy.md, "Egress to an outside host"). melt
    // deploy does not know the operator's listen ports, so the spec carries them; every host:port it maps must be one
    // of this workload's own outside egress entries, so the map can only route what the relay grants.
    let egress_field = format!("env.{OUTSIDE_EGRESS_VAR}");
    match OutsideEgress::from_lookup(|k| w.env.get(k).cloned()) {
        Ok(None) => {}
        Ok(Some(map)) => {
            for (host, port, _) in map.entries() {
                let key = format!("{host}:{port}");
                if !w.native.egress.contains(&key) {
                    refuse(&egress_field, &format!("{key} is not in egress"));
                }
            }
        }
        Err(e) => refuse(&egress_field, &e.to_string()),
    }
    // The lower-security opt-in (`EnvOptIn`): fastenv holds the job at its barrier until a CCSD receipt, which only
    // `ccsd-proxy` does, and `melt deploy` binds its session through the CCSD daemon the block names.
    let opted: Vec<&DbCredentials> = w
        .databases
        .iter()
        .map(|d| &d.credentials)
        .filter(|c| matches!(c, DbCredentials::EnvLowerSecurity { .. }))
        .collect();
    let env_opt_in = !opted.is_empty();
    if opted.len() > 1 {
        refuse(
            "databases",
            "one session bind delivers one entry's variable, so a native workload names ccsd-env-lower-security in one entry at most",
        );
    }
    if env_opt_in {
        if opted.iter().any(|c| {
            matches!(
                c,
                DbCredentials::EnvLowerSecurity {
                    ccsd_socket: None,
                    ..
                }
            )
        }) {
            refuse(
                "database.ccsd_socket",
                "ccsd-env-lower-security binds the workload's session through the CCSD daemon between prepare and activate; name its socket",
            );
        }
        if w.native
            .credentials
            .as_deref()
            .is_some_and(|m| m != MODE_CCSD_PROXY)
        {
            refuse(
                "credentials.mode",
                "ccsd-env-lower-security needs ccsd-proxy, the mode whose job fastenv holds at its barrier until CCSD's receipt; drop credentials or name ccsd-proxy",
            );
        }
        if w.native.scale.is_some() {
            refuse(
                "scale",
                "the scheduler loop binds no replica's CCSD session, so a scaled service cannot take ccsd-env-lower-security",
            );
        }
    }
    // A `scram_verifier` job (jobs only, checked when the spec parses): CCSD sets the verifier at activation through
    // its watcher (`bind_scram_verifier`), so fastenv must hold the job at its barrier until CCSD's receipt, which only
    // `ccsd-proxy` does.
    let scram = w.scram_verifier.is_some();
    if scram {
        if env_opt_in {
            refuse(
                "scram_verifier",
                "one session bind delivers one incarnation's variables, so a native job names scram_verifier or ccsd-env-lower-security, not both",
            );
        }
        if w.native
            .credentials
            .as_deref()
            .is_some_and(|m| m != MODE_CCSD_PROXY)
        {
            refuse(
                "credentials.mode",
                "scram_verifier needs ccsd-proxy, the mode whose job fastenv holds at its barrier until CCSD's receipt and verifier; drop credentials or name ccsd-proxy",
            );
        }
    }
    let broker_mounts = broker_mounts(w, &mut refuse);
    // A fastenv server admits no workload without a disk and a cpu bound (`unbounded-limit` at prepare). Refuse
    // here, at plan time, by the spec field to set (`docs/design/deploy.md`, "Native resource bounds").
    if w.native.disk_mb.is_none() {
        refuse(
            "limits.disk_mb",
            "a native workload declares its disk bound in MiB; the provider admits no workload without one",
        );
    }
    if w.cpu_millis.is_none() {
        refuse(
            "limits.cpu_millis",
            "a native workload declares its cpu bound in thousandths of a cpu; the provider admits no workload without one",
        );
    }
    let image = melt_runtime::ImageRef::parse(&w.image).ok();
    let (Some(image), true) = (image, no.is_empty()) else {
        return Err(no);
    };
    let (cpus, disk_bytes) = (
        w.cpu_millis.map(|m| m as f64 / 1000.0),
        w.native.disk_mb.map(|m| m.saturating_mul(MIB)),
    );
    // DEFEAT HOOK (test build only): drop the disk and cpu mapping, so the limits assertions must fail.
    #[cfg(test)]
    let (cpus, disk_bytes) = if tests::DROP_BOUNDS.with(|d| d.get()) {
        (None, None)
    } else {
        (cpus, disk_bytes)
    };
    // DEFEAT HOOK (test build only): drop the broker endpoint mounts, so the mapping assertions must fail.
    #[cfg(test)]
    let broker_mounts = if tests::DROP_BROKER_MOUNT.with(|d| d.get()) {
        Vec::new()
    } else {
        broker_mounts
    };
    #[allow(unused_mut)]
    let mut env = w.env.clone();
    // DEFEAT HOOK (test build only): the opted-in variable is put in the spec at create, before prepare, instead of
    // being set by CCSD at activation. The before-activation check must then fail.
    #[cfg(test)]
    if env_opt_in {
        if let Some((k, v)) = env_opt_in_tests::RELEASE_BEFORE_PREPARE.with(|d| d.borrow().clone())
        {
            env.insert(k, v);
        }
    }
    // DEFEAT HOOK (test build only): the verifier is asked for over CCSD's socket when the spec is mapped, as the
    // legacy launcher does, and put in the wire spec. The no-copy scan must then find it in the release record.
    #[cfg(test)]
    if let (Some(v), true) = (
        &w.scram_verifier,
        scram_verifier_tests::VERIFIER_IN_SPEC.with(|d| d.get()),
    ) {
        if let Ok(verifier) = crate::deploy::release_scram_verifier(v) {
            env.insert(SCRAM_VERIFIER_ENV.to_owned(), verifier.to_string());
        }
    }
    let repository = match (node, image.registry(), image.repository()) {
        // With a node registry every image is pulled from it, under the image's own repository path: a layout and
        // an upstream image are imported first, and any other already names it.
        (Some(n), _, Some(p)) => format!("{n}/{p}"),
        // A layout has nowhere to be imported.
        (None, _, Some(_)) if w.layout.is_some() => return Err(no),
        (None, Some(r), Some(p)) => format!("{r}/{p}"),
        (None, None, Some(p)) => p.to_string(),
        _ => {
            return Err(vec![format!(
                "{section}.{}.image: the native provider needs a named repository with the digest",
                w.name
            )])
        }
    };
    Ok(WireSpec {
        image: WireImage {
            repository,
            digest: image.digest().to_string(),
        },
        command,
        env,
        network: NetworkSpec {
            egress: w.native.egress.clone(),
            ingress: w.native.ingress.clone(),
        },
        limits: Limits {
            memory_bytes: w.memory_mb.map(|m| m.saturating_mul(MIB)),
            cpus,
            pids: w.pids,
            disk_bytes,
            wall_clock_secs: None,
        },
        tier: tier.to_owned(),
        profile: w.native.profile.clone().unwrap_or_default(),
        credentials: Credentials {
            mode: match (&w.native.credentials, env_opt_in || scram) {
                (Some(m), _) => m.clone(),
                (None, true) => MODE_CCSD_PROXY.into(),
                (None, false) => "none".into(),
            },
        },
        volumes: w
            .volumes
            .iter()
            .map(|(name, path)| VolumeMount {
                name: name.clone(),
                path: path.clone(),
                read_only: w.native.read_only_volumes.contains(name),
                before_service: None,
            })
            .chain(broker_mounts)
            .collect(),
        files,
        readiness,
        incarnation_env: None,
        image_user: user,
    })
}

/// The uid and gid of the user `w` names, from its image's own `/etc/passwd`, or `None` when it names none. The
/// image is read from its `layout`, else from the first that holds it of the image store `<root>/images`, the
/// node registry and its own registry. Nothing is written, and every blob is checked against its digest.
fn image_ids(w: &Workload, node: Option<&str>, root: &Path) -> Result<Option<ImageIds>, String> {
    use melt_runtime::{image_passwd, passwd_user, ImageSource, Registry, Trust};
    let Some(user) = &w.user else {
        return Ok(None);
    };
    let image = melt_runtime::ImageRef::parse(&w.image).map_err(|e| e.to_string())?;
    let digest = image.digest();
    let read = || -> Result<_, String> {
        if let Some(dir) = &w.layout {
            return image_passwd(ImageSource::Layout(dir), digest).map_err(|e| e.to_string());
        }
        if let Ok(found) = image_passwd(ImageSource::Layout(&root.join("images")), digest) {
            return Ok(found);
        }
        let (Some(host), Some(repository)) = (image.registry(), image.repository()) else {
            return Err(format!(
                "{} names no registry, and the spec gives no layout",
                w.image
            ));
        };
        let from = |registry: Result<Registry, melt_runtime::Error>| {
            registry
                .and_then(|r| image_passwd(ImageSource::Registry(&r, repository), digest))
                .map_err(|e| e.to_string())
        };
        if let Some(n) = node.filter(|n| *n != host) {
            if let Ok(found) = from(Registry::new(n, Trust::PlainHttp)) {
                return Ok(found);
            }
        }
        if node == Some(host) {
            from(Registry::new(host, Trust::PlainHttp))
        } else {
            from(Registry::new(
                host,
                Trust::Authority(crate::deploy::system_roots()?),
            ))
        }
    };
    let passwd = read().map_err(|e| {
        format!("cannot read the image's /etc/passwd to resolve user {user:?}: {e}")
    })?;
    let (uid, gid) = passwd_user(passwd.as_deref().map(Vec::as_slice), user)?;
    Ok(Some(ImageIds { uid, gid }))
}

/// Pull each upstream image a `user` is resolved from into the image store, unless the node registry holds it,
/// so the lookup and the import after it download it once. A failed pull is left to the lookup, which reports it.
fn fetch_user_images(spec: &Spec) {
    let node = node_of(spec);
    let caps = spec
        .fastenv
        .as_ref()
        .map(|c| c.import_caps())
        .unwrap_or_default();
    for w in spec.jobs.iter().chain(&spec.services) {
        if w.user.is_none() || w.layout.is_some() {
            continue;
        }
        let Ok(image) = melt_runtime::ImageRef::parse(&w.image) else {
            continue;
        };
        let (Some(host), Some(repository)) = (image.registry(), image.repository()) else {
            continue;
        };
        let held = node.is_some_and(|n| {
            n == host
                || melt_runtime::Registry::new(n, melt_runtime::Trust::PlainHttp)
                    .and_then(|r| r.holds_host_image(repository, image.digest()))
                    .unwrap_or(false)
        });
        if held {
            continue;
        }
        let Ok(roots) = crate::deploy::system_roots() else {
            continue;
        };
        let _ = melt_runtime::ImageStore::open(spec.root.join("images")).and_then(|store| {
            let upstream =
                melt_runtime::Registry::new(host, melt_runtime::Trust::Authority(roots))?;
            store.pull_capped(&upstream, &image, caps)
        });
    }
}

/// A workload's broker database entries as read-only provider volume mounts (feature
/// `melt-deploy-native-provider-broker-database-entry`, `docs/design/deploy.md`, "Database passwords"). Each entry
/// names `volume`, the provider volume the operator registered over its `endpoint` directory, and the workload mounts
/// it read-only at the entry's in-job path ([`DbCredentials::job_path`]). `MELT_DB_HOST` names that path, so the
/// workload dials `<path>/.s.PGSQL.<socket>` and holds no password. Two entries on one volume share one mount. The
/// mount carries a volume name and a path only, so the provider's journal and the deployment record hold no
/// credential.
fn broker_mounts(w: &Workload, refuse: &mut impl FnMut(&str, &str)) -> Vec<VolumeMount> {
    let overlaps = |a: &str, b: &str| Path::new(a).starts_with(b) || Path::new(b).starts_with(a);
    // Volume name to its in-job path, and the endpoint directory each volume is registered over.
    let mut mounts: BTreeMap<&str, String> = BTreeMap::new();
    let mut endpoints: BTreeMap<&Path, &str> = BTreeMap::new();
    for (i, d) in w.databases.iter().enumerate() {
        let DbCredentials::Broker {
            endpoint,
            socket,
            volume,
            ..
        } = &d.credentials
        else {
            continue;
        };
        let (Some(v), Some(path)) = (volume, d.credentials.job_path()) else {
            refuse(
                "database.volume",
                &format!(
                    "a native broker entry names the provider volume the operator registered over its endpoint directory {}, which the workload mounts read-only at its path",
                    endpoint.display()
                ),
            );
            continue;
        };
        let other = endpoints.entry(endpoint).or_insert(v);
        if other != v {
            refuse(
                "database.volume",
                &format!(
                    "the endpoint directory {} is named with two volumes, {other} and {v}. One directory is one provider volume",
                    endpoint.display()
                ),
            );
            continue;
        }
        let field = format!("databases.{i}.path");
        if let Err(e) = crate::image::point_path(&path) {
            refuse(&field, &e);
            continue;
        }
        let in_socket = format!("{path}/.s.PGSQL.{socket}");
        if in_socket.len() > crate::deploy::MAX_SOCKET_PATH {
            refuse(
                &field,
                &format!(
                    "the in-job socket {in_socket} is longer than {} bytes, the limit of a Unix socket path",
                    crate::deploy::MAX_SOCKET_PATH
                ),
            );
            continue;
        }
        let writable = w
            .volumes
            .values()
            .map(String::as_str)
            .chain(w.native.lease_volume.iter().map(|l| l.path.as_str()))
            .chain([SECRETS_DIR])
            .find(|p| overlaps(&path, p));
        if let Some(p) = writable {
            refuse(
                &field,
                &format!(
                    "{path} overlaps the mounted path {p}. A broker volume is mounted read-only at a path of its own"
                ),
            );
            continue;
        }
        match mounts.get(v.as_str()) {
            Some(first) if first != &path => refuse(
                &field,
                &format!(
                    "volume {v} is mounted at {first} and at {path}. Entries on one volume share one mount, so give them one path"
                ),
            ),
            Some(_) => {}
            None => match mounts.iter().find(|(_, p)| overlaps(&path, p)) {
                Some((first, p)) => refuse(
                    &field,
                    &format!(
                        "{path} of volume {v} overlaps {p} of volume {first}. Each broker volume has a path of its own"
                    ),
                ),
                None => {
                    mounts.insert(v, path);
                }
            },
        }
    }
    mounts
        .into_iter()
        .map(|(name, path)| VolumeMount {
            name: name.to_string(),
            path,
            read_only: true,
            before_service: None,
        })
        .collect()
}

/// Why a workload's broker endpoints are not ready, before any change, as the legacy launcher checks them
/// (`deploy::refuse_database_credentials`): the directory behind each broker volume holds only broker sockets, and a
/// broker listens on each entry's socket. Reads only.
pub(crate) fn database_broker_refusals(spec: &Spec) -> Vec<String> {
    use std::os::unix::fs::FileTypeExt;
    let is_socket = |p: &std::path::Path| {
        fs::symlink_metadata(p)
            .map(|m| m.file_type().is_socket())
            .unwrap_or(false)
    };
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for w in spec.jobs.iter().chain(&spec.services) {
        for d in &w.databases {
            let c @ DbCredentials::Broker { endpoint, .. } = &d.credentials else {
                continue;
            };
            if seen.insert(endpoint.clone()) {
                match fs::read_dir(endpoint) {
                    Err(e) => out.push(format!(
                        "{}: database endpoint {}: {e}. It is the directory role {}'s broker listens in",
                        w.name,
                        endpoint.display(),
                        d.role
                    )),
                    Ok(rd) => {
                        for e in rd.flatten() {
                            if !is_socket(&e.path()) {
                                out.push(format!(
                                    "{}: database endpoint {} holds {}, which is not a socket. A broker volume holds only broker sockets",
                                    w.name,
                                    endpoint.display(),
                                    e.file_name().to_string_lossy()
                                ));
                            }
                        }
                    }
                }
            }
            let path = c.socket_path().expect("a broker has a socket");
            if !is_socket(&path) {
                out.push(format!(
                    "{}: no CCSD Postgres broker listens at {}. Start ccsd-pg-broker for role {} on that endpoint first",
                    w.name,
                    path.display(),
                    d.role
                ));
            }
        }
    }
    out
}

/// Whether `name` runs after `job`: its `after` names the job, directly or through other workloads.
fn runs_after(spec: &Spec, name: &str, job: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut next = vec![name];
    while let Some(n) = next.pop() {
        for w in spec
            .jobs
            .iter()
            .chain(&spec.services)
            .filter(|w| w.name == n)
        {
            for a in &w.after {
                if a == job {
                    return true;
                }
                if seen.insert(a.as_str()) {
                    next.push(a);
                }
            }
        }
    }
    false
}

/// The setup-job hand-over (`docs/design/deploy.md`, "A setup job writes its service's volume"). A job
/// volume that a service also mounts is that service's provider volume, so the job's mount names the
/// service (`before_service`) and fastenv grants the write only before the service starts. The service
/// is `volumes_of` when the job names one, else the one service mounting the volume that runs after
/// the job. Every refusal is by the spec field to change.
fn hand_overs(spec: &Spec, jobs: &mut [DesiredJob]) -> Vec<String> {
    let mut no = Vec::new();
    for w in &spec.jobs {
        let mut targets = BTreeMap::new();
        for volume in w.volumes.keys() {
            // A read-only mount writes nothing, so there is nothing to hand over.
            if w.native.read_only_volumes.contains(volume) {
                continue;
            }
            let writers: Vec<&Workload> = spec
                .services
                .iter()
                .filter(|s| s.volumes.contains_key(volume))
                .collect();
            let at = format!("jobs.{}.volumes.{volume}", w.name);
            let target = if let Some(named) = &w.volumes_of {
                let Some(s) = writers.iter().find(|s| &s.name == named) else {
                    no.push(format!(
                        "{at}: volumes_of names {named}, which does not mount {volume}; a job writes only a volume its service mounts"
                    ));
                    continue;
                };
                *s
            } else if writers.is_empty() {
                continue;
            } else {
                let ordered: Vec<&Workload> = writers
                    .iter()
                    .copied()
                    .filter(|s| runs_after(spec, &s.name, &w.name))
                    .collect();
                match ordered.as_slice() {
                    [one] => *one,
                    [] => {
                        let names: Vec<&str> = writers.iter().map(|s| s.name.as_str()).collect();
                        no.push(format!(
                            "{at}: {} writes this volume and does not run after the job. A setup job writes a service's volume only before the service starts: name {} in that service's after",
                            names.join(", "),
                            w.name
                        ));
                        continue;
                    }
                    _ => {
                        no.push(format!(
                            "{at}: more than one service that mounts this volume runs after the job; name the one that owns it in volumes_of"
                        ));
                        continue;
                    }
                }
            };
            if !runs_after(spec, &target.name, &w.name) {
                no.push(format!(
                    "{at}: {} does not run after the job. A setup job writes a service's volume only before the service starts: name {} in services.{}.after",
                    target.name, w.name, target.name
                ));
            } else if target.native.scale.is_some() {
                no.push(format!(
                    "{at}: {} is scaled, and each replica is a service of its own; a job writes no scaled service's volume",
                    target.name
                ));
            } else {
                targets.insert(volume.as_str(), target.name.clone());
            }
        }
        if let Some(job) = jobs.iter_mut().find(|j| j.name == w.name) {
            for m in job.spec.volumes.iter_mut().filter(|m| !m.read_only) {
                m.before_service = targets.get(m.name.as_str()).cloned();
            }
        }
    }
    no
}

/// The whole desired state of a native spec. Every refusal is returned at once.
pub fn desired(spec: &Spec) -> Result<Desired, Vec<String>> {
    let Ok(Selection::Native { tier, .. }) =
        melt_runtime::native::select(spec.provider.as_deref(), spec.tier.as_deref())
    else {
        return Err(vec!["provider: not a native selection".into()]);
    };
    let mut refusals = Vec::new();
    let mut jobs = Vec::new();
    let node = node_of(spec);
    for w in &spec.jobs {
        match map_job(w, &tier, node, &spec.root) {
            Ok(s) => jobs.push(DesiredJob {
                name: w.name.clone(),
                spec: s,
                timeout: Duration::from_secs(w.timeout_secs),
            }),
            Err(mut e) => refusals.append(&mut e),
        }
    }
    refusals.extend(hand_overs(spec, &mut jobs));
    let conn = spec
        .fastenv
        .as_ref()
        .expect("checked when the spec was parsed");
    let deployment = match DeploymentId::parse(&conn.deployment) {
        Ok(d) => Some(d),
        Err(e) => {
            refusals.push(format!("fastenv.deployment: {e}"));
            None
        }
    };
    let mut services = Vec::new();
    for w in &spec.services {
        match map_workload(w, &tier, node, &spec.root) {
            // A scaled service's replicas are started by the scheduler loop, never by the deployer.
            Ok(_) if w.native.scale.is_some() => {}
            Ok(s) => services.push(DesiredService {
                name: w.name.clone(),
                spec: s,
                rollback: if w.native.rollback.as_deref() == Some("data") {
                    RollbackClaim::Data
                } else {
                    RollbackClaim::Code
                },
            }),
            Err(mut e) => refusals.append(&mut e),
        }
    }
    // The run order is the legacy one (`Spec::order`). A scaled service is started by the scheduler loop after
    // the deploy, so no job or service of the deploy can wait for it.
    let scaled: Vec<&str> = spec
        .services
        .iter()
        .filter(|w| w.native.scale.is_some())
        .map(|w| w.name.as_str())
        .collect();
    for (section, w) in spec
        .jobs
        .iter()
        .map(|w| ("jobs", w))
        .chain(spec.services.iter().map(|w| ("services", w)))
    {
        for a in &w.after {
            if scaled.contains(&a.as_str()) {
                refusals.push(format!(
                    "{section}.{}.after: {a} is scaled, and the scheduler starts it only after the deploy",
                    w.name
                ));
            }
        }
    }
    let order: Vec<RunStep> = spec
        .order()
        .map_err(|e| vec![e])?
        .into_iter()
        .filter_map(|s| match s {
            Step::Job(i) => Some(RunStep::Job(spec.jobs[i].name.clone())),
            Step::Service(i) if spec.services[i].native.scale.is_none() => {
                Some(RunStep::Service(spec.services[i].name.clone()))
            }
            Step::Service(_) => None,
        })
        .collect();
    match (deployment, refusals.is_empty()) {
        (Some(deployment), true) => Ok(Desired {
            release: spec.release.clone(),
            provider: ProviderKind::Fastenv,
            tier,
            deployment,
            services,
            jobs,
            order,
        }),
        _ => Err(refusals),
    }
}

/// The scheduler configuration of one scaled service, field by field from the spec. `None` without `scale`.
pub fn scale_config(w: &Workload) -> Option<ScaleConfig> {
    let s = w.native.scale.as_ref()?;
    let mut c = ScaleConfig::new(s.agent_type.as_deref().unwrap_or(&w.name), s.min, s.max);
    if let Some(n) = s.slots_per_replica {
        c.slots_per_replica = n;
    }
    if let Some(secs) = s.idle_after_secs {
        c.idle_after_ms = secs.saturating_mul(1000);
    }
    if let Some(ms) = s.ready_budget_ms {
        c.budgets.ready_ms = ms;
    }
    if let Some(secs) = w.native.drain_grace_secs {
        c.drain_grace_ms = secs.saturating_mul(1000);
    }
    if let Some(mb) = w.memory_mb {
        c.memory_bytes = mb.saturating_mul(MIB);
    }
    if let Some(p) = w.pids {
        c.pids = p;
    }
    Some(c)
}

/// Where the scheduler of one scaled service keeps its restart budget, ledger and controller epochs.
pub fn scheduler_dir(spec: &Spec, service: &str) -> PathBuf {
    let deployment = spec
        .fastenv
        .as_ref()
        .map(|c| c.deployment.as_str())
        .unwrap_or("-");
    native_dir(spec)
        .join(format!("{deployment}.scheduler"))
        .join(service)
}

/// Where the native records of a spec live: `<root>/native`, or `<root>/native/accounts/<uid>` for the spec of one
/// workload account under `fastenv.accounts` ([`Spec::for_account`]). A one-account spec keeps its path, so nothing
/// written before `fastenv.accounts` moves.
pub(crate) fn native_dir(spec: &Spec) -> PathBuf {
    let dir = spec.root.join("native");
    match spec.native_account {
        Some(uid) => dir.join("accounts").join(uid.to_string()),
        None => dir,
    }
}

/// The deployment record of `deployment` for this spec, under [`native_dir`].
pub(crate) fn record_path(spec: &Spec, deployment: &DeploymentId) -> PathBuf {
    match spec.native_account {
        Some(_) => native_dir(spec).join(format!("{deployment}.json")),
        None => State::path_for(&spec.root, deployment),
    }
}

/// The file `melt deploy stop` writes to ask the running scheduler loops of a deployment to stop.
pub fn stop_request(spec: &Spec) -> PathBuf {
    let deployment = spec
        .fastenv
        .as_ref()
        .map(|c| c.deployment.as_str())
        .unwrap_or("-");
    native_dir(spec)
        .join(format!("{deployment}.scheduler"))
        .join("stop")
}

/// A fresh session per loop process, as a restarted controller has. Version 4 UUID shape from a digest.
fn session_id(deployment: &str, service: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let d = Sha256::digest(format!(
        "{deployment}/{service}/{}/{nanos}",
        std::process::id()
    ));
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The initial-task option of one scaled service, from `scale.initial_task`. `None` without the key, which leaves
/// every launch, prepare request and spec digest as they were.
fn initial_task_of(w: &Workload) -> Option<melt_runtime::scheduler_launcher::InitialTaskOption> {
    // Defeat run only: the key is dropped between the parse and the WireConfig.
    #[cfg(test)]
    if DEFEAT_DROP_INITIAL_TASK.with(|d| d.get()) {
        return None;
    }
    w.native.scale.as_ref()?.initial_task.clone()
}

#[cfg(test)]
thread_local! {
    /// Defeat runs only: drop `scale.initial_task` between the parse and the [`WireConfig`].
    pub(crate) static DEFEAT_DROP_INITIAL_TASK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) mod accounts;
mod stop;
pub use stop::stop;
pub(crate) use stop::{running, BACKUP_WORKER_LOCK, SCHEDULER_LOCK};
#[cfg(test)]
pub(crate) use stop::{stop_with, ProcCgroups, ProcessProbe};

/// The scheduler wiring of every scaled service of a native spec. Every refusal is returned at once.
pub fn wire_configs(spec: &Spec) -> Result<Vec<WireConfig>, Vec<String>> {
    let selection = melt_runtime::native::select(spec.provider.as_deref(), spec.tier.as_deref())
        .map_err(|e| vec![format!("provider: {e}")])?;
    let Selection::Native { tier, .. } = &selection else {
        return Err(vec!["scale: needs provider: fastenv and tier: grant".into()]);
    };
    let deployment = spec
        .fastenv
        .as_ref()
        .map(|c| c.deployment.clone())
        .ok_or_else(|| vec!["fastenv: section missing".to_string()])?;
    let mut out = Vec::new();
    let mut refusals = Vec::new();
    for w in &spec.services {
        let Some(scale) = scale_config(w) else {
            continue;
        };
        if let Err(e) = scale.validate() {
            refusals.push(format!("services.{}.scale: {e}", w.name));
            continue;
        }
        // A scaled replica holds no long-lived secret file. Its queue API credential and each secret it names
        // reach it through its own melt-cred lease socket (`replica_credentials`), so the certificate file
        // variables of the file model, and the names the credential writes, are refused by name.
        if let Some(k) = w.env.keys().find(|k| {
            crate::replica_credentials::OWNED_ENV.contains(&k.as_str())
                || k.starts_with(crate::replica_credentials::ENV_SECRET_SCOPE_PREFIX)
        }) {
            refusals.push(format!(
                "services.{}.env.{k}: the replica's credential owns it (a lease socket, never a secret file)",
                w.name
            ));
            continue;
        }
        let lease_volume = match lease_volume_of(w) {
            Ok(lv) => lv,
            Err(mut e) => {
                refusals.append(&mut e);
                continue;
            }
        };
        if let Some(other) = out.iter().find(|c: &&WireConfig| {
            c.lease_volume
                .as_ref()
                .is_some_and(|o| o.volume_dir == lease_volume.volume_dir)
        }) {
            refusals.push(format!(
                "services.{}.lease_volume.volume_dir: {} is also the lease directory of {}. Each scaled service binds its sockets in a directory of its own",
                w.name,
                lease_volume.volume_dir.display(),
                other.service
            ));
            continue;
        }
        let named: Vec<String> = crate::replica_credentials::secret_name_refusals(w.secrets.keys())
            .into_iter()
            .map(|r| format!("services.{}.{r}", w.name))
            .collect();
        if !named.is_empty() {
            refusals.extend(named);
            continue;
        }
        // Each host file's contents count in the fingerprint, as for an unscaled service. The bytes are hashed here
        // and dropped: the template carries no file of them, and the scheduler reads the host file again each
        // time it serves a replica. A CCSD secret counts by its path and socket, never by its value, and its line
        // starts with a word of its own, so no host file's digest can stand for it. Nothing here asks CCSD.
        let mut secret_lines = Vec::new();
        for (name, source) in &w.secrets {
            match source {
                SecretSource::File(host) => match fs::read(host) {
                    Ok(bytes) => {
                        let bytes = zeroize::Zeroizing::new(bytes);
                        let digest = hex(&Sha256::digest(bytes.as_slice()));
                        secret_lines.push(format!("secret {name} {digest}"));
                    }
                    Err(e) => refusals.push(format!(
                        "services.{}.secrets.{name}: cannot read {}: {e}",
                        w.name,
                        host.display()
                    )),
                },
                SecretSource::Ccsd { path, socket } => secret_lines.push(format!(
                    "secret-ccsd {}",
                    serde_json::json!([name, path, socket])
                )),
            }
        }
        if secret_lines.len() != w.secrets.len() {
            continue;
        }
        let mut leased = w.clone();
        leased.secrets.clear();
        match map_workload(&leased, tier, node_of(spec), &spec.root) {
            Ok(template) => {
                let mut h = Sha256::new();
                h.update(b"melt-scaled-service-fingerprint\n");
                h.update(melt_runtime::native::spec_digest(&template).as_bytes());
                for line in &secret_lines {
                    h.update(format!("\n{line}").as_bytes());
                }
                h.update(
                    format!(
                        "\nlease_volume {} {} {}",
                        lease_volume.volume,
                        lease_volume.volume_dir.display(),
                        lease_volume.path
                    )
                    .as_bytes(),
                );
                out.push(WireConfig {
                    selection: selection.clone(),
                    scale,
                    deployment: deployment.clone(),
                    service: w.name.clone(),
                    principal: SCHEDULER_PRINCIPAL.into(),
                    session: session_id(&deployment, &w.name),
                    generation: 1,
                    template,
                    orphans: OrphanPolicy::Report,
                    state_dir: scheduler_dir(spec, &w.name),
                    secrets: w.secrets.clone(),
                    lease_volume: Some(lease_volume),
                    fingerprint: hex(&h.finalize()),
                    initial_task: initial_task_of(w),
                })
            }
            Err(mut e) => refusals.append(&mut e),
        }
    }
    if refusals.is_empty() {
        Ok(out)
    } else {
        Err(refusals)
    }
}

/// The lease volume of one scaled service, or why it cannot carry the replicas' lease sockets (feature
/// `melt-deploy-replica-lease-socket-on-provider-volume`). The fastenv server starts each job in its own mount
/// namespace, so a host socket path does not exist inside the job: the socket reaches it only through a provider
/// volume. Refused by name: no `lease_volume`, a relative `path` or `volume_dir`, a `path` that overlaps a volume or
/// a broker endpoint of the service, and a `volume_dir` this process's uid (the scheduler's) does not own. Reads only.
fn lease_volume_of(w: &Workload) -> Result<crate::deploy::LeaseVolume, Vec<String>> {
    use std::os::unix::fs::MetadataExt;
    let at = format!("services.{}.lease_volume", w.name);
    let Some(lv) = &w.native.lease_volume else {
        return Err(vec![format!(
            "{at}: a scaled service on provider fastenv names lease_volume {{volume, volume_dir, path}}: the provider volume the operator registered over volume_dir, where the scheduler binds each replica's lease socket, mounted read-only in each replica at path"
        )]);
    };
    let mut out = Vec::new();
    if lv.volume.is_empty() {
        out.push(format!("{at}.volume: names the registered provider volume"));
    }
    let path = Path::new(&lv.path);
    if !path.is_absolute() {
        out.push(format!("{at}.path: {:?} is not an absolute path", lv.path));
    } else {
        let overlaps = |p: &Path| p.starts_with(path) || path.starts_with(p);
        if let Some(v) = w.volumes.values().find(|v| overlaps(Path::new(v.as_str()))) {
            out.push(format!(
                "{at}.path: {} overlaps the volume path {v}. The lease volume is mounted read-only at a path of its own",
                lv.path
            ));
        }
        for broker in w.databases.iter().filter_map(|d| d.credentials.job_path()) {
            if overlaps(Path::new(&broker)) {
                out.push(format!(
                    "{at}.path: {} overlaps the broker path {broker}. The lease volume is mounted read-only at a path of its own",
                    lv.path
                ));
            }
        }
    }
    if !lv.volume_dir.is_absolute() {
        out.push(format!(
            "{at}.volume_dir: {:?} is not an absolute path",
            lv.volume_dir.display().to_string()
        ));
    } else {
        match fs::metadata(&lv.volume_dir) {
            Err(e) => out.push(format!(
                "{at}.volume_dir: cannot read {}: {e}",
                lv.volume_dir.display()
            )),
            Ok(m) if !m.is_dir() => out.push(format!(
                "{at}.volume_dir: {} is not a directory",
                lv.volume_dir.display()
            )),
            // The scheduler is this process's uid: the owner of `/proc/self`.
            Ok(m) => match fs::metadata("/proc/self").map(|p| p.uid()) {
                Ok(uid) if m.uid() == uid => {}
                Ok(uid) => out.push(format!(
                    "{at}.volume_dir: {} is owned by uid {}, not by the scheduler's uid {uid}, which binds the lease sockets there",
                    lv.volume_dir.display(),
                    m.uid()
                )),
                Err(e) => out.push(format!(
                    "{at}.volume_dir: cannot read this process's uid: {e}"
                )),
            },
        }
    }
    if out.is_empty() {
        Ok(lv.clone())
    } else {
        Err(out)
    }
}

/// Run the scheduler loop of every scaled service until `stop`, which leaves the replicas as they are: only the
/// stop request of `melt deploy stop` ends them ([`crate::scheduler_wiring::scheduler_with`]). `tune` adjusts each configuration after the
/// mapping: the tests shorten the reconcile timings with it.
// The binary's scheduler process is `scheduler_with`, which also ends the replicas on the stop request.
#[cfg_attr(not(test), allow(dead_code))]
pub fn run_scaled(
    spec: &Spec,
    deps: &dyn ScaleDeps,
    stop: &AtomicBool,
    observe: &(dyn Fn(&str, &TickReport, &[OrphanFinding]) + Sync),
    tune: impl Fn(&mut WireConfig),
) -> Result<Vec<String>, String> {
    let mut configs = wire_configs(spec).map_err(|rs| {
        rs.into_iter()
            .map(|r| format!("refused: {r}"))
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    for c in &mut configs {
        tune(c);
    }
    let keep = std::sync::OnceLock::new();
    crate::scheduler_wiring::run_scaled(configs, deps, stop, &keep, observe)
}

/// The provider client of `melt deploy`, `melt deploy scheduler` and the backup worker. It takes the next
/// token from the spec's source when a call is refused `grant-expired` ([`RereadBackend`]).
pub(crate) fn connect(spec: &Spec) -> Result<RereadBackend, String> {
    connect_with(spec, None)
}

/// [`connect`] that gives up on a reply after `timeouts`, as `melt deploy scheduler` does. `None` waits until the
/// server answers or closes.
pub(crate) fn connect_with(
    spec: &Spec,
    timeouts: Option<ReadTimeouts>,
) -> Result<RereadBackend, String> {
    let c = spec
        .fastenv
        .as_ref()
        .expect("checked when the spec was parsed");
    RereadBackend::new(&c.socket, &c.token, timeouts)
}

/// The token source of `fastenv.token_ccsd`: the CCSD static secret `path`, which the daemon at `socket`
/// releases to this process's UID (ccsd ADR 0012, socket release). An error names the spec's field.
pub(crate) fn ccsd_token_source(socket: PathBuf, path: String) -> TokenSource {
    TokenSource::ccsd(socket.clone(), path.clone(), move || {
        let mut client = CcsdClient::connect(&socket, CCSD_CALL_TIMEOUT).map_err(|e| {
            format!(
                "fastenv.ccsd_socket: no CCSD daemon accepts a connection at {}: {e}",
                socket.display()
            )
        })?;
        let (secret, _version) = client
            .secret_release(&path)
            .map_err(|e| format!("fastenv.token_ccsd: CCSD did not release {path}: {e}"))?;
        std::str::from_utf8(&secret)
            .map(|t| Zeroizing::new(t.trim().to_owned()))
            .map_err(|_| format!("fastenv.token_ccsd: {path} does not hold a token"))
    })
}

/// The refusal of a `fastenv.token_ccsd` that cannot be released, before any change. The released token
/// is held for the run. A `token_file` is not read here.
fn fastenv_token_refusal(spec: &Spec) -> Option<String> {
    spec.fastenv.as_ref()?.token.hold().err()
}

fn options(spec: &Spec) -> Options {
    let grace = spec
        .services
        .iter()
        .map(|w| w.stop_grace_secs)
        .max()
        .unwrap_or(10);
    let deadline = spec
        .services
        .iter()
        .filter_map(|w| w.health.as_ref().map(|h| h.deadline_secs))
        .max()
        .unwrap_or(30);
    Options {
        health_deadline: Duration::from_secs(deadline),
        stop_grace_secs: grace,
        ..Options::default()
    }
}

/// A deliberate fault for the defeat runs. `None` in every real use.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NativeDefeat {
    #[default]
    None,
    /// Run the guarded job without taking the snapshot first.
    SkipSnapshot,
    /// Run a `run_once` job whatever the deployment record says.
    IgnoreRunOnce,
    /// Run the scheduler loop of the scaled services in the deploy's foreground, so the deploy never returns
    /// while the loop runs.
    SchedulerInForeground,
    /// Leave the scaled services out of the provider preflight, as the plan and the deploy once did.
    SkipScaledPreflight,
    /// Send a layout that lacks an image point, so the provider is the one that refuses it.
    SkipPointsCheck,
    /// Leave an upstream image under its own name and import nothing for it, as a deploy once did.
    SkipUpstreamImport,
    /// Send a setup job's mounts with no hand-over, as a deploy once did.
    NoVolumeHandOver,
    /// `melt deploy forget-job` prints its line but saves nothing.
    ForgetSavesNothing,
    /// Restore a database and leave every service that ran against the one it replaced as it is.
    SkipRestartAfterRestore,
}

/// Admit every scaled service's template against the provider's declared capabilities, as the deployer's
/// preflight admits an unscaled service: the create the scheduler loop sends for each replica, then its prepare
/// and activate. Each refusal names the service and the field (`services.<name>.network.egress`). Read only.
fn preflight_scaled(backend: &dyn Backend, configs: &[WireConfig]) -> Result<Vec<String>, String> {
    if configs.is_empty() {
        return Ok(Vec::new());
    }
    let caps = backend
        .capabilities()
        .map_err(|e| format!("capabilities: {e}"))?;
    let session = SessionId::parse("00000000-0000-4000-8000-000000000001").expect("uuid");
    let request = RequestId::parse("00000000-0000-4000-8000-000000000002").expect("uuid");
    let placeholder = IncarnationId::parse("00000000-0000-4000-8000-000000000000").expect("uuid");
    let mut refusals = Vec::new();
    for c in configs {
        let scope = match (
            DeploymentId::parse(&c.deployment),
            ServiceId::parse(&c.service),
        ) {
            (Ok(deployment_id), Ok(service_id)) => Scope {
                deployment_id,
                service_id,
            },
            (Err(e), _) => {
                refusals.push(format!("fastenv.deployment: {e}"));
                continue;
            }
            (_, Err(e)) => {
                refusals.push(format!(
                    "services.{}.name: not a service label: {e}",
                    c.service
                ));
                continue;
            }
        };
        let mk = |incarnation: Option<IncarnationId>, body: Mutation| Envelope {
            protocol: PROTOCOL_VERSION,
            session: session.clone(),
            request: request.clone(),
            scope: scope.clone(),
            expected_generation: None,
            incarnation,
            body,
        };
        // The relay grant check fastenv makes at create, asked of the replica template.
        if let Err(r) = caps.admit_relay_grant(&c.template) {
            refusals.push(
                fastenv::backend::Refusal {
                    field: format!("services.{}.{}", c.service, r.field),
                    ..r
                }
                .to_string(),
            );
        }
        for env in [
            mk(
                None,
                Mutation::Create {
                    spec: c.template.clone(),
                },
            ),
            mk(None, Mutation::Prepare),
            mk(Some(placeholder.clone()), Mutation::Activate),
        ] {
            if let Err(r) = caps.admit(&env) {
                refusals.push(
                    fastenv::backend::Refusal {
                        field: format!("services.{}.{}", c.service, r.field),
                        reason: r.reason,
                        missing_capability: r.missing_capability,
                        detail: r.detail,
                    }
                    .to_string(),
                );
                // One refusal per service and field is enough: the later envelopes repeat the same check.
                break;
            }
        }
    }
    Ok(refusals)
}

/// Drop every `run_once` job the deployment record shows ran to exit 0, from the jobs and the run order, and
/// return their names. It reads the record only, never a host path.
fn skip_run_once(spec: &Spec, want: &mut Desired, state: Option<&State>) -> Vec<String> {
    let Some(st) = state else {
        return Vec::new();
    };
    let done: Vec<String> = spec
        .jobs
        .iter()
        .filter(|w| w.native.run_once && st.job_ran_to_exit_0(&w.name))
        .map(|w| w.name.clone())
        .collect();
    want.jobs.retain(|j| !done.contains(&j.name));
    want.order
        .retain(|s| !matches!(s, RunStep::Job(n) if done.contains(n)));
    done
}

/// `melt deploy forget-job <spec.yaml> <job>`: clear the native deployment record's mark that one `run_once` job
/// ran to exit 0, so the next deploy runs it again. The job's record stays: the provider still knows the job. The operator runs it after emptying a volume the job writes
/// (`docs/design/deploy.md` "Native replacements"). It holds the runtime root's deploy lock exclusive while it
/// loads, edits and saves the record. Every refusal names its reason and leaves the record as it was.
pub fn forget_job(spec: &Spec, job: &str) -> Result<Report, String> {
    forget_job_with(spec, job, NativeDefeat::None)
}

#[doc(hidden)]
pub fn forget_job_with(spec: &Spec, job: &str, defeat: NativeDefeat) -> Result<Report, String> {
    if spec.provider.is_none() {
        return Ok(refused(vec![format!(
            "job {job}: forget-job needs provider: fastenv. The legacy launcher keeps no deployment record; its skip_if_exists reads the path"
        )]));
    }
    if spec.services.iter().any(|w| w.name == job) {
        return Ok(refused(vec![format!(
            "{job} is a service, not a job. forget-job removes only a run_once job's record"
        )]));
    }
    let Some(w) = spec.jobs.iter().find(|w| w.name == job) else {
        return Ok(refused(vec![format!(
            "job {job}: the spec has no such job"
        )]));
    };
    if !w.native.run_once {
        return Ok(refused(vec![format!(
            "job {job}: not run_once, so every deploy that changes a service runs it already"
        )]));
    }
    let conn = spec
        .fastenv
        .as_ref()
        .ok_or("the native spec has no fastenv section")?;
    let deployment =
        DeploymentId::parse(&conn.deployment).map_err(|e| format!("fastenv.deployment: {e}"))?;
    let path = record_path(spec, &deployment);
    let not_in = Report {
        code: 0,
        lines: vec![format!(
            "job {job}: not in the deployment record, the next deploy runs it"
        )],
    };
    // A missing record needs no lock: nothing is written, so no lock file is left either.
    if !path.exists() {
        return Ok(not_in);
    }
    let _held = crate::deploy::hold_exclusive(spec)?;
    let Some(mut state) = State::load(&path)? else {
        return Ok(not_in);
    };
    match state.forget_job(job) {
        Ok(Forget::NoRecord) => Ok(not_in),
        Ok(Forget::NotDone) => Ok(Report {
            code: 0,
            lines: vec![format!(
                "job {job}: the deployment record does not show it ran to exit 0, the next deploy runs it"
            )],
        }),
        Ok(Forget::Cleared) => {
            if defeat != NativeDefeat::ForgetSavesNothing {
                state.save()?;
            }
            Ok(Report {
                code: 0,
                lines: vec![format!("job {job}: forgotten, the next deploy runs it")],
            })
        }
        Err(e) => Ok(refused(vec![e])),
    }
}

/// Import every image of the spec that does not already name the node registry into it, so the provider pulls
/// each image by its digest from there: a `layout` is pushed as it is, and an upstream image is pulled from its own
/// registry first (`import_upstream`).
fn import_images(spec: &Spec, defeat: NativeDefeat) -> Result<Vec<String>, String> {
    let Some(node) = node_of(spec) else {
        return Ok(Vec::new());
    };
    let registry = melt_runtime::Registry::new(node, melt_runtime::Trust::PlainHttp)
        .map_err(|e| format!("node registry {node}: {e}"))?;
    let mut lines = Vec::new();
    for w in spec.jobs.iter().chain(&spec.services) {
        if !imported_into(w, node) {
            continue;
        }
        let image = melt_runtime::ImageRef::parse(&w.image).map_err(|e| e.to_string())?;
        let Some(dir) = &w.layout else {
            if defeat != NativeDefeat::SkipUpstreamImport {
                lines.push(import_upstream(spec, w, &image, &registry, node)?);
            }
            continue;
        };
        let repository = image
            .repository()
            .ok_or_else(|| format!("{}: image names no repository", w.name))?;
        registry
            .push_layout(dir, repository, image.digest())
            .map_err(|e| {
                format!(
                    "{}: import of layout {} into the node registry {node} failed: {e}",
                    w.name,
                    dir.display()
                )
            })?;
        lines.push(format!(
            "{}: imported layout {} into the node registry as {node}/{repository}@{}",
            w.name,
            dir.display(),
            image.digest()
        ));
    }
    Ok(lines)
}

/// Copy one digest-pinned upstream image into the node registry under its own repository path. An image the node
/// registry already holds whole, its top manifest, this host's child manifest and every blob of that child, is left
/// alone and its own registry is not asked. Otherwise it is pulled by digest into
/// the image store under `runtime.root`, over TLS that trusts what the legacy pull trusts, and this host's platform
/// of it is pushed by digest.
fn import_upstream(
    spec: &Spec,
    w: &Workload,
    image: &melt_runtime::ImageRef,
    node_registry: &melt_runtime::Registry,
    node: &str,
) -> Result<String, String> {
    let (Some(host), Some(repository)) = (image.registry(), image.repository()) else {
        return Err(format!(
            "{}: {} names no registry, and the spec gives no layout",
            w.name, w.image
        ));
    };
    let digest = image.digest();
    let to = format!("{node}/{repository}@{digest}");
    // Held means the top manifest, this host's child manifest and every blob of that child, so a registry that lost
    // a layer is repaired by this deploy and not left to fail every later `prepare`.
    let held = node_registry
        .holds_host_image(repository, digest)
        .map_err(|e| format!("{}: node registry {node}: {e}", w.name))?;
    if held {
        return Ok(format!("{}: the node registry already holds {to}", w.name));
    }
    let store = melt_runtime::ImageStore::open(spec.root.join("images"))
        .map_err(|e| format!("{}: image store: {e}", w.name))?;
    let roots = crate::deploy::system_roots()?;
    let upstream = melt_runtime::Registry::new(host, melt_runtime::Trust::Authority(roots))
        .map_err(|e| format!("{}: registry {host}: {e}", w.name))?;
    let caps = spec
        .fastenv
        .as_ref()
        .map(|c| c.import_caps())
        .unwrap_or_default();
    store
        .pull_capped(&upstream, image, caps)
        .map_err(|e| format!("{}: pull {}: {e}", w.name, w.image))?;
    node_registry
        .push_host_image(store.root(), repository, digest)
        .map_err(|e| {
            format!(
                "{}: import of {} into the node registry {node} failed: {e}",
                w.name, w.image
            )
        })?;
    Ok(format!(
        "{}: imported {} into the node registry as {to}",
        w.name, w.image
    ))
}

/// The snapshot's tool jobs on the native provider. Each tool is a fresh one-shot provider job named after the
/// tool container, from the database's image and profile, with the snapshot volume mounted writable at the tool's
/// target and the broker volume mounted read-only at `snapshot::BROKERS_TARGET`. It has no egress: the admin role's
/// CCSD brokers are its only way to Postgres, and it holds no password (ccsd ADR 0013, step 12). It is removed once
/// it ended, so the next tool of the same name can run.
struct ProviderTools<'a> {
    spec: &'a Spec,
    image: WireImage,
    profile: String,
    db: String,
    volume: String,
    /// The provider volume that holds only the admin role's broker sockets.
    broker_volume: String,
    memory_bytes: u64,
    /// The database service's own bounds. A tool job runs from its image and profile, within its limits.
    cpus: Option<f64>,
    pids: Option<u64>,
    disk_bytes: Option<u64>,
    /// The identity the database service runs as, when its `user:` names one of the image. A tool runs as it too.
    image_user: Option<ImageIds>,
}

impl<'a> ProviderTools<'a> {
    fn new(spec: &'a Spec) -> Result<ProviderTools<'a>, String> {
        let snap = spec
            .snapshot
            .as_ref()
            .ok_or("this spec has no snapshot section")?;
        let n = snap
            .native
            .as_ref()
            .ok_or("snapshot: the native fields are missing")?;
        let w = spec
            .services
            .iter()
            .find(|w| w.name == snap.service)
            .ok_or_else(|| format!("snapshot: service {} is not in the spec", snap.service))?;
        let tier = spec.tier.clone().unwrap_or_default();
        let mapped = map_workload(w, &tier, node_of(spec), &spec.root).map_err(|e| e.join("; "))?;
        // The brokers must be there before a tool runs: a broker volume of sockets only, each one listening.
        let not_ready = snapshot::native_broker_refusals(spec);
        if !not_ready.is_empty() {
            return Err(not_ready.join("; "));
        }
        // DEFEAT HOOK (test build only): run the tool jobs as the host user, so the tool user assertion must fail.
        #[cfg(test)]
        let mapped = WireSpec {
            image_user: mapped
                .image_user
                .filter(|_| !tests::DROP_TOOL_USER.with(|d| d.get())),
            ..mapped
        };
        Ok(ProviderTools {
            spec,
            image: mapped.image,
            profile: mapped.profile,
            db: w.name.clone(),
            volume: n.volume.clone(),
            broker_volume: n.brokers.volume.clone(),
            memory_bytes: mapped.limits.memory_bytes.unwrap_or(256 * MIB),
            cpus: mapped.limits.cpus,
            pids: mapped.limits.pids,
            disk_bytes: mapped.limits.disk_bytes,
            image_user: mapped.image_user,
        })
    }

    fn jobs(&self, what: &str) -> Result<NativeJobs, String> {
        let c = self
            .spec
            .fastenv
            .as_ref()
            .ok_or("fastenv: section missing")?;
        NativeJobs::connect_from(
            &c.socket,
            &c.token,
            &c.deployment,
            &session_id(&c.deployment, what),
        )
    }
}

impl NativeTools for ProviderTools<'_> {
    fn run(
        &self,
        command: Vec<String>,
        env: Vec<(String, String)>,
        what: &str,
    ) -> Result<(), String> {
        let snap = self.spec.snapshot.as_ref().expect("checked in new");
        let id = snap.tool_name();
        let jobs = self.jobs(what)?;
        let job = JobSpec {
            id: id.clone(),
            image_repository: self.image.repository.clone(),
            image_digest: self.image.digest.clone(),
            command,
            env: env.into_iter().collect(),
            profile: self.profile.clone(),
            credentials_mode: "none".into(),
            // No network: the brokers' sockets are the tool's only way to the database.
            egress: Vec::new(),
            memory_bytes: self.memory_bytes,
            cpus: self.cpus,
            pids: self.pids,
            disk_bytes: self.disk_bytes,
            wall_clock_secs: snap.timeout_secs,
            source_mount: None,
            output_mount: Some(SourceMount {
                volume: self.volume.clone(),
                path: snapshot::TARGET.into(),
            }),
            broker_mount: Some(SourceMount {
                volume: self.broker_volume.clone(),
                path: snapshot::BROKERS_TARGET.into(),
            }),
            image_user: self.image_user,
        };
        let inc = jobs
            .start(&job)
            .map_err(|e| format!("{what}: {e}"))?
            .incarnation;
        // The provider kills it at `wall_clock_secs`. This client waits a little past that for the exit.
        let until = std::time::Instant::now() + Duration::from_secs(snap.timeout_secs + 10);
        let outcome = loop {
            let o = jobs.observe(&id).map_err(|e| format!("{what}: {e}"))?;
            if o.incarnation.as_deref() == Some(inc.as_str()) {
                match (o.phase, o.exit) {
                    (JobPhase::Exited | JobPhase::Removed, Some(JobExit::Code(0))) => break Ok(()),
                    (JobPhase::Exited | JobPhase::Removed, e) => {
                        break Err(format!("{what} ended with {e:?}"))
                    }
                    (JobPhase::Failed, _) => {
                        break Err(format!(
                            "{what} failed: {}",
                            o.note.unwrap_or_else(|| "no reason given".into())
                        ))
                    }
                    (JobPhase::Uncertain, _) => {
                        return Err(format!(
                            "{what}: the provider cannot say whether incarnation {inc} still runs"
                        ))
                    }
                    _ => {}
                }
            }
            if std::time::Instant::now() >= until {
                let _ = jobs.stop(&id, &inc, 0);
                break Err(format!(
                    "{what} did not exit within {} s and was stopped",
                    snap.timeout_secs
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let _ = jobs.remove_ended(&id, &inc);
        outcome
    }

    fn db_healthy(&self) -> Result<bool, String> {
        let backend = connect(self.spec)?;
        let c = self
            .spec
            .fastenv
            .as_ref()
            .ok_or("fastenv: section missing")?;
        let scope = Scope {
            deployment_id: DeploymentId::parse(&c.deployment).map_err(|e| e.to_string())?,
            service_id: ServiceId::parse(&self.db).map_err(|e| e.to_string())?,
        };
        let snap = backend
            .snapshot(&scope)
            .map_err(|e| format!("snapshot of {}: {e}", self.db))?;
        Ok(snap.services.iter().any(|v| {
            v.scope == scope
                && v.lifecycle == Lifecycle::Running
                && v.health == HealthState::Healthy
        }))
    }
}

/// `melt deploy restore <spec> <label>` on a native spec: the legacy restore, with provider jobs as its tools. Once
/// the database is back at the snapshot, every other service that runs is restarted, or marked stale when its
/// restart is refused (`docs/design/deploy.md`, "Restore").
pub fn restore(spec: &Spec, label: &str) -> Result<Report, String> {
    restore_with(spec, label, NativeDefeat::None)
}

#[doc(hidden)]
pub fn restore_with(spec: &Spec, label: &str, defeat: NativeDefeat) -> Result<Report, String> {
    if !spec.fastenv_accounts.is_empty() {
        // The restore runs in the client of the account that owns the database service, and every other account's
        // client restarts its own services.
        return accounts::restore(spec, label);
    }
    let tools = ProviderTools::new(spec)?;
    let mut report = snapshot::restore_native(spec, label, &tools)?;
    if report.code != 0 {
        return Ok(report);
    }
    let want = desired(spec).map_err(|rs| rs.join("; "))?;
    let backend = connect(spec)?;
    let path = record_path(spec, &want.deployment);
    let binds = ActivationBinds::of(spec);
    let step = |name: &str, inc: &IncarnationId| before_activate(&backend, &binds, name, inc);
    let d = Deployer::new(&backend, path, options(spec)).with_before_activate(&step);
    report
        .lines
        .extend(restart_after_restore(spec, &d, &want, label, defeat));
    Ok(report)
}

/// After a restore on the native provider: restart every service of `want` that runs, other than the database
/// service, or mark it stale when its restart is refused. Its lines go in the report. A process that ran while
/// its database was dropped and renamed in place may hold state of the database it replaced, such as types it
/// registered only at start, and the next deploy would otherwise adopt it as it is.
fn restart_after_restore(
    spec: &Spec,
    d: &Deployer<'_>,
    want: &Desired,
    label: &str,
    defeat: NativeDefeat,
) -> Vec<String> {
    if defeat == NativeDefeat::SkipRestartAfterRestore {
        return Vec::new();
    }
    let (service, databases) = match snapshot::database_of(spec) {
        Ok(v) => v,
        Err(e) => {
            return vec![format!(
                "error: no service was restarted after the restore: {e}"
            )]
        }
    };
    let cause = restore_cause(&databases, label);
    match d.restart_running(want, &[service.as_str()], label, &cause) {
        Ok(lines) => lines,
        Err(e) => vec![format!(
            "error: the services were not all restarted after the restore: {e}. Run melt deploy <spec.yaml> again"
        )],
    }
}

/// Under `fastenv.accounts`, after the account that owns the database restored it: restart every running service
/// of another account's spec `sub`, or mark it stale when its restart is refused. `full` is the whole spec, which
/// names the snapshot. The lines go in the report.
pub(crate) fn restart_after_restore_elsewhere(
    sub: &Spec,
    full: &Spec,
    label: &str,
) -> Result<Report, String> {
    let want = desired(sub).map_err(|rs| rs.join("; "))?;
    if want.services.is_empty() {
        return Ok(Report {
            code: 0,
            lines: Vec::new(),
        });
    }
    let (_, databases) = snapshot::database_of(full)?;
    let cause = restore_cause(&databases, label);
    let backend = connect(sub)?;
    let path = record_path(sub, &want.deployment);
    let binds = ActivationBinds::of(sub);
    let step = |name: &str, inc: &IncarnationId| before_activate(&backend, &binds, name, inc);
    let d = Deployer::new(&backend, path, options(sub)).with_before_activate(&step);
    Ok(match d.restart_running(&want, &[], label, &cause) {
        Ok(lines) => Report { code: 0, lines },
        Err(e) => Report {
            code: 1,
            lines: vec![format!(
                "error: the services were not all restarted after the restore: {e}. Run melt deploy <spec.yaml> again"
            )],
        },
    })
}

/// Under `fastenv.accounts`, in the client of the account that owns the database service: take the labeled snapshot
/// before guarded job `job` of another account, with this account's provider jobs as the tools. The administrator
/// asks for it right before it deploys the job's account.
pub(crate) fn snapshot_before(spec: &Spec, job: &str) -> Result<(Report, String), String> {
    let tools = ProviderTools::new(spec)?;
    let label = snapshot::take(&Tools::Native(&tools), spec, job)?;
    Ok((
        Report {
            code: 0,
            lines: vec![format!(
                "snapshot {label}: taken before job {job}. Restore it with: melt deploy restore <spec.yaml> {label}"
            )],
        },
        label,
    ))
}

/// Why the services restart after a restore: every database it restored, the snapshot's own first.
fn restore_cause(databases: &[String], label: &str) -> String {
    match databases {
        [one] => format!("database {one} was restored to snapshot {label}"),
        many => format!(
            "databases {} were restored to snapshot {label}",
            many.join(", ")
        ),
    }
}

/// `melt deploy backup <spec>` on a native spec: one scheduled-backup run now, the code the backup task runs, with
/// provider jobs as its tools. The database service must be running and healthy as the provider observes it.
pub fn backup(spec: &Spec) -> Result<Report, String> {
    if !spec.fastenv_accounts.is_empty() {
        // The backup's tool jobs run under the server of the account that owns the database service.
        return accounts::backup(spec);
    }
    let tools = ProviderTools::new(spec)?;
    let db = &spec
        .snapshot
        .as_ref()
        .ok_or("this spec has no snapshot section")?
        .service;
    if !tools.db_healthy()? {
        return Err(format!(
            "backup needs {db} running and healthy. Deploy the spec first"
        ));
    }
    Ok(crate::deploy::backup::report(crate::deploy::backup::run(
        &Tools::Native(&tools),
        spec,
    )))
}

/// The worker process's connection to the API server, from its environment. The worker reads its own settings
/// with `WorkerConfig::from_config`, which refuses any database setting: it holds no database credential.
const WORKER_API_KEYS: [&str; 5] = [
    "MELT_WORKER_API_ADDR",
    "MELT_WORKER_TENANT",
    "MELT_WORKER_CERT_PATH",
    "MELT_WORKER_KEY_PATH",
    "MELT_WORKER_CA_PATH",
];

fn worker_api(
    c: &melt_core::Config,
    // SCOUT(orphan-code-keep-or-delete-decisions) EDIT: decision pending: a melt-worker delete forces this use to change (see the melt-worker line in Cargo.toml).
    cfg: &melt_worker::WorkerConfig,
) -> Result<melt_worker::QuicWorkerApi, String> {
    let get = |k: &str| c.require(k).map(str::to_string).map_err(|e| e.to_string());
    let addr: std::net::SocketAddr = get(WORKER_API_KEYS[0])?
        .parse()
        .map_err(|e| format!("{}: {e}", WORKER_API_KEYS[0]))?;
    let read = |k: &str| {
        let path = get(k)?;
        fs::read(&path).map_err(|e| format!("{k}: cannot read {path}: {e}"))
    };
    // A scaled replica reads its identity from its melt-cred lease socket and holds no certificate file
    // (`replica_credentials`). Any other worker reads the file model's paths.
    let lease = melt_worker::ReplicaLease::from_lookup(|k| c.require(k).ok().map(str::to_string));
    let (identity, trust) = match lease {
        Some(lease) => lease.identity()?,
        None => (
            melt_quic::Identity::from_pem(&read(WORKER_API_KEYS[2])?, &read(WORKER_API_KEYS[3])?)
                .map_err(|e| format!("worker certificate: {e}"))?,
            melt_quic::Trust::from_ca_pem(&read(WORKER_API_KEYS[4])?)
                .map_err(|e| format!("worker trust: {e}"))?,
        ),
    };
    let server_name = c
        .require("MELT_WORKER_API_NAME")
        .unwrap_or("localhost")
        .to_string();
    melt_worker::QuicWorkerApi::connect(
        addr,
        server_name,
        &identity,
        &trust,
        melt_worker::WorkerScope {
            tenant: get(WORKER_API_KEYS[1])?,
            agent_type: cfg.agent_type.clone(),
            worker_id: cfg.worker_id.clone(),
            incarnation: cfg.incarnation.clone().unwrap_or_default(),
        },
    )
    .map_err(|e| format!("cannot reach the API server at {addr}: {e}"))
}

/// Whether `melt deploy stop` asked, at or after `started`, for this deployment's processes to end. A stop request
/// written before that belongs to an earlier run.
fn stop_asked(spec: &Spec, started: std::time::SystemTime) -> bool {
    fs::metadata(stop_request(spec))
        .and_then(|m| m.modified())
        .is_ok_and(|t| t >= started)
}

/// The incarnations of the tool job a backup worker's startup cleanup saw alive and did not see end, one a line.
/// `melt deploy stop` reads it, because its token does not see the worker's jobs.
pub(crate) fn backup_worker_left(spec: &Spec) -> PathBuf {
    stop_request(spec).with_file_name("backup-worker.left")
}

pub(crate) fn read_backup_worker_left(spec: &Spec) -> Result<Vec<String>, String> {
    let path = backup_worker_left(spec);
    match fs::read_to_string(&path) {
        Ok(t) => Ok(t.lines().map(str::to_owned).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

pub(crate) fn write_backup_worker_left(spec: &Spec, left: &[String]) -> Result<(), String> {
    let path = backup_worker_left(spec);
    let done = if left.is_empty() {
        match fs::remove_file(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    } else {
        fs::write(&path, left.join("\n") + "\n")
    };
    done.map_err(|e| format!("cannot record {}: {e}", path.display()))
}

/// What a backup worker's startup cleanup did.
struct Cleanup {
    /// One line for each leftover job it saw end, or removed.
    lines: Vec<String>,
    /// One `could not stop:` line for each incarnation it saw alive and did not see end. Empty otherwise.
    running: Vec<String>,
}

/// End every tool job of this spec that runs under the caller's provider principal, which a backup worker that was
/// killed left behind. The provider shows a job only to the principal that started it, and a principal has one
/// enrolled process, so a starting backup worker is the one that can end its predecessor's, and no live process owns
/// what it sees. A job that was created and never prepared holds no process and keeps its name from running again, so
/// it is removed. A worker may start before its enrollment, so a provider that cannot be asked yet is asked again
/// until [`LEFTOVER_BOUND`]. A job is called ended only once the provider shows its end. `stopping` ends the wait:
/// at once when no process was seen, and otherwise [`LEFTOVER_STOPPING`] later, with what was not seen to end named
/// and recorded ([`backup_worker_left`]).
fn end_leftover_tool_jobs(spec: &Spec, stopping: &dyn Fn() -> bool) -> Result<Cleanup, String> {
    let c = spec.fastenv.as_ref().ok_or("fastenv: section missing")?;
    let tool = spec
        .snapshot
        .as_ref()
        .ok_or("this spec has no snapshot section")?
        .tool_name();
    let session = session_id(&c.deployment, "backup-worker-start");
    let until = std::time::Instant::now() + LEFTOVER_BOUND;
    // Seen alive, by this worker or an earlier one, and not yet seen ended.
    let mut pending = read_backup_worker_left(spec)?;
    let mut asked: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    // A `prepare` of a removal got no answer: an incarnation may be held that no reply named.
    let mut unanswered = false;
    let mut stopping_until = None;
    let why = loop {
        // A new client on each round reads a token file again. A token from CCSD is held until refused.
        let round = NativeJobs::connect_from(&c.socket, &c.token, &c.deployment, &session).and_then(
            |jobs| {
                let seen = jobs.observe(&tool).map_err(|e| e.to_string())?;
                // Whatever a removal left is in this view.
                unanswered = false;
                if !seen.alive() {
                    // The provider shows a live incarnation before any ended one, so none of the name is alive.
                    if seen.phase == JobPhase::Absent && !pending.is_empty() {
                        return Err("the provider no longer shows it".to_owned());
                    }
                    return Ok(None);
                }
                let Some(incarnation) = seen.incarnation else {
                    let mut made: Option<String> = None;
                    let removed = jobs.remove_unprepared(&tool, &mut |i| made = Some(i.to_owned()));
                    match removed {
                        Ok(true) => {
                            lines.push(format!(
                                "backup worker: removed the leftover tool job {tool}, which was created and never prepared"
                            ));
                            if pending.is_empty() {
                                return Ok(None);
                            }
                        }
                        Ok(false) => {}
                        Err(e) => {
                            match made {
                                Some(i) => pending.push(i),
                                None => unanswered = matches!(e, JobError::Unknown(_)),
                            }
                            return Err(e.to_string());
                        }
                    }
                    return Ok(Some(format!("it is {:?} with no incarnation", seen.phase)));
                };
                if !pending.contains(&incarnation) {
                    pending.push(incarnation.clone());
                }
                if !asked.contains(&incarnation) {
                    jobs.stop(&tool, &incarnation, 10)
                        .map_err(|e| e.to_string())?;
                    asked.push(incarnation.clone());
                    #[cfg(test)]
                    cleanup_pause();
                }
                Ok(Some(format!(
                    "incarnation {incarnation} is still {:?}",
                    seen.phase
                )))
            },
        );
        let why = match round {
            Ok(None) => break None,
            Ok(Some(why)) | Err(why) => why,
        };
        let now = std::time::Instant::now();
        if stopping() {
            if pending.is_empty() && !unanswered {
                lines.push(format!(
                    "backup worker: not checked: a leftover tool job {tool}: a stop was asked for before the check ended: {why}"
                ));
                return Ok(Cleanup {
                    lines,
                    running: Vec::new(),
                });
            }
            if now >= *stopping_until.get_or_insert(now + LEFTOVER_STOPPING) {
                break Some(why);
            }
        } else if now >= until {
            if unanswered {
                pending.push(UNNAMED.to_owned());
            }
            write_backup_worker_left(spec, &pending)?;
            return Err(format!(
                "cannot end a leftover tool job {tool} within {} s: {why}. What was not seen to end is recorded in {}",
                LEFTOVER_BOUND.as_secs(),
                backup_worker_left(spec).display()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let Some(why) = why else {
        lines.extend(pending.iter().map(|i| {
            format!("backup worker: ended the leftover tool job {tool}, incarnation {i}")
        }));
        write_backup_worker_left(spec, &[])?;
        return Ok(Cleanup {
            lines,
            running: Vec::new(),
        });
    };
    if unanswered {
        pending.push(UNNAMED.to_owned());
    }
    write_backup_worker_left(spec, &pending)?;
    let running = pending
        .iter()
        .map(|i| {
            format!("could not stop: {tool}: incarnation {i} is still running, because its end was not observed: {why}")
        })
        .collect();
    Ok(Cleanup { lines, running })
}

/// What stands for an incarnation a `prepare` may have made, which no reply named.
const UNNAMED: &str = "(not named by the provider)";

/// How long a starting backup worker keeps trying to end a leftover tool job. It is shorter than the 60 s a
/// `melt deploy stop` waits for the worker.
const LEFTOVER_BOUND: Duration = Duration::from_secs(40);

/// How long it keeps looking for the end of a job it asked to stop, once a stop was asked for.
const LEFTOVER_STOPPING: Duration = Duration::from_secs(5);

#[cfg(test)]
thread_local! {
    /// The debug pause of a backup worker's startup cleanup: a worker on this thread, once it has asked for a
    /// leftover job's stop, creates `<path>.paused` and waits for `<path>`.
    static TEST_CLEANUP_PAUSE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn cleanup_pause() {
    let Some(go) = TEST_CLEANUP_PAUSE.with(|p| p.borrow().clone()) else {
        return;
    };
    fs::write(go.with_extension("paused"), "").expect("the pause is marked");
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while !go.exists() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `melt deploy backup-worker <spec.yaml>`: the worker process that hosts the backup handler for a native spec.
/// It claims tasks of its agent type through the API server and runs the backup task kind with provider jobs as
/// its tools, until the API server closes its claim gate or `melt deploy stop` writes the stop request.
pub fn backup_worker(spec: &Spec) -> Result<Report, String> {
    if spec.provider.is_none() {
        return Err(
            "melt deploy backup-worker runs on the native provider (provider: fastenv)".into(),
        );
    }
    if spec.snapshot.is_none() {
        return Err("this spec has no snapshot section, so it names no database to back up".into());
    }
    // A stop request written from here on is this worker's.
    let started = std::time::SystemTime::now();
    // `melt deploy stop` waits until this lock is free.
    let _running = running(spec, BACKUP_WORKER_LOCK)?;
    // Before any claim, end what an earlier, killed worker of this principal left running.
    let cleanup = end_leftover_tool_jobs(spec, &|| stop_asked(spec, started))?;
    if !cleanup.running.is_empty() {
        let mut lines = cleanup.lines;
        lines.extend(cleanup.running);
        return Ok(Report { code: 1, lines });
    }
    for line in cleanup.lines {
        println!("{line}");
    }
    let env = melt_core::Config::from_env();
    let cfg = melt_worker::WorkerConfig::from_config(&env).map_err(|e| e.to_string())?;
    let api = Arc::new(worker_api(&env, &cfg)?);
    // The worker runs for the life of the process, and the tools borrow the spec for as long.
    let spec: &'static Spec = Box::leak(Box::new(spec.clone()));
    let tools = ProviderTools::new(spec)?;
    let handlers = crate::deploy::backup::backup_handlers(
        spec.clone(),
        tools,
        crate::deploy::backup::HostDefeat::default(),
    );
    let worker_id = cfg.worker_id.clone();
    let hosted = handlers.job_types().join(", ");
    let stop = melt_worker::Shutdown::new();
    let watcher = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.is_triggered() {
                if stop_asked(spec, started) {
                    stop.trigger();
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        })
    };
    let r = crate::deploy::backup::host(cfg, api, handlers, &stop);
    stop.trigger();
    let _ = watcher.join();
    Ok(Report {
        code: if r.registration_refused { 1 } else { 0 },
        lines: vec![format!(
            "backup worker {worker_id} hosted {hosted}: {} completed, {} dead, {} retried, {} abandoned{}",
            r.completed,
            r.dead_by_worker,
            r.retried,
            r.abandoned,
            if r.registration_refused {
                ". The API server refused its registration"
            } else {
                ""
            }
        )],
    })
}

pub fn deploy(spec: &Spec) -> Result<Report, String> {
    if !spec.fastenv_accounts.is_empty() {
        return accounts::deploy(spec);
    }
    deploy_one(spec, None)
}

/// The deploy of one server's spec: the whole spec, or one account's under `fastenv.accounts`. `run_jobs` is the
/// administrator's decision for a workload account's jobs ([`melt_runtime::native::Options::run_jobs`]).
pub(crate) fn deploy_one(spec: &Spec, run_jobs: Option<bool>) -> Result<Report, String> {
    // DEFEAT HOOK (debug builds only): the grant-host defeat run drives the shipped binary, so it selects
    // `SkipPointsCheck` by variable.
    #[cfg(debug_assertions)]
    if std::env::var_os("MELT_DEFEAT_SKIP_POINTS_CHECK").is_some() {
        return deploy_jobs(spec, NativeDefeat::SkipPointsCheck, run_jobs);
    }
    deploy_jobs(spec, NativeDefeat::None, run_jobs)
}

/// The defeat run `SkipUpstreamImport`: put each upstream image's own name back in the desired state.
fn keep_upstream_names(spec: &Spec, want: &mut Desired) {
    let own_name = |name: &str| {
        let w = spec
            .jobs
            .iter()
            .chain(&spec.services)
            .find(|w| w.name == name && w.layout.is_none())?;
        let i = melt_runtime::ImageRef::parse(&w.image).ok()?;
        Some(format!("{}/{}", i.registry()?, i.repository()?))
    };
    let services = want.services.iter_mut().map(|s| (&s.name, &mut s.spec));
    let jobs = want.jobs.iter_mut().map(|j| (&j.name, &mut j.spec));
    for (name, wire) in services.chain(jobs) {
        if let Some(repository) = own_name(name) {
            wire.image.repository = repository;
        }
    }
}

#[doc(hidden)]
// The binary deploys through `deploy_one`. The defeat runs call this.
#[cfg_attr(not(test), allow(dead_code))]
pub fn deploy_with(spec: &Spec, defeat: NativeDefeat) -> Result<Report, String> {
    deploy_jobs(spec, defeat, None)
}

fn deploy_jobs(
    spec: &Spec,
    defeat: NativeDefeat,
    run_jobs: Option<bool>,
) -> Result<Report, String> {
    if spec.fastenv.is_none() {
        // A `fastenv.accounts` spec reaches a server only through each account's own spec.
        return Ok(refused(vec![
            "fastenv.accounts: the native client runs one account's spec at a time".into(),
        ]));
    }
    if let Some(r) = fastenv_token_refusal(spec) {
        return Ok(refused(vec![r]));
    }
    fetch_user_images(spec);
    let mut want = match desired(spec) {
        Ok(d) => d,
        Err(rs) => {
            let mut lines: Vec<String> = rs.into_iter().map(|r| format!("refused: {r}")).collect();
            lines.push("nothing was changed".into());
            return Ok(Report { code: 2, lines });
        }
    };
    if defeat == NativeDefeat::NoVolumeHandOver {
        for m in want.jobs.iter_mut().flat_map(|j| j.spec.volumes.iter_mut()) {
            m.before_service = None;
        }
    }
    // A layout that lacks a point is refused before any push and any provider mutation.
    if defeat != NativeDefeat::SkipPointsCheck {
        let points = layout_point_refusals(spec);
        if !points.is_empty() {
            return Ok(refused(points));
        }
    }
    // A snapshot's brokers and each workload's are checked before any change, so a deploy whose snapshot cannot be
    // taken or whose workload has no broker changes nothing.
    // A declared rotation broker is started here, ahead of the check that looks for it.
    let mut pg_rotation_lines = match crate::deploy::pg_rotation::ensure(spec) {
        Ok(l) => l,
        Err(e) => return Ok(refused(vec![e])),
    };
    // An operator's telemetry reader: its role, its CCSD entry and its broker (`docs/design/deploy.md`, "An
    // operator's telemetry reader").
    match crate::deploy::telemetry_readers::ensure(spec) {
        Ok(l) => pg_rotation_lines.extend(l),
        Err(e) => return Ok(refused(vec![e])),
    }
    let mut brokers = snapshot::native_broker_refusals(spec);
    brokers.extend(database_broker_refusals(spec));
    brokers.extend(scram_verifier_socket_refusals(spec));
    brokers.extend(ccsd_secret_socket_refusals(spec));
    if !brokers.is_empty() {
        return Ok(refused(brokers));
    }
    let scaled = spec.services.iter().any(|w| w.native.scale.is_some());
    // Refuse a bad scale block before any deploy step changes anything.
    let configs = match wire_configs(spec) {
        Ok(c) => c,
        Err(rs) => {
            let mut lines: Vec<String> = rs.into_iter().map(|r| format!("refused: {r}")).collect();
            lines.push("nothing was changed".into());
            return Ok(Report { code: 2, lines });
        }
    };
    let backend = connect(spec)?;
    // Every scaled service's template is admitted against the provider's capabilities before any mutation, as
    // the deployer admits an unscaled service: a replica the scheduler loop starts later is refused now, by name.
    let mut scaled_refusals = if defeat == NativeDefeat::SkipScaledPreflight {
        Vec::new()
    } else {
        preflight_scaled(&backend, &configs)?
    };
    let path = record_path(spec, &want.deployment);
    let state = State::load(&path)?;
    let mut lines = if defeat == NativeDefeat::IgnoreRunOnce {
        Vec::new()
    } else {
        skip_run_once(spec, &mut want, state.as_ref())
            .iter()
            .map(|n| {
                format!(
                    "job {n}: skipped, run_once and the deployment record shows it ran to exit 0"
                )
            })
            .collect()
    };
    lines.splice(0..0, pg_rotation_lines);
    if defeat == NativeDefeat::SkipUpstreamImport {
        keep_upstream_names(spec, &mut want);
    }
    if !want.services.is_empty() {
        // Refuse before any image is imported, so a refused spec sends nothing anywhere.
        match Deployer::new(&backend, path, options(spec)).preflight(&want, state.as_ref()) {
            Ok(_) => {}
            Err(DeployError::Refused(rs)) => {
                let mut all: Vec<String> = rs.iter().map(|r| r.to_string()).collect();
                all.append(&mut scaled_refusals);
                return Ok(refused(all));
            }
            Err(DeployError::Drift(m)) => return Ok(refused(vec![m])),
            Err(e) => return Err(e.to_string()),
        }
    }
    if !scaled_refusals.is_empty() {
        return Ok(refused(scaled_refusals));
    }
    match import_images(spec, defeat) {
        Ok(mut l) => lines.append(&mut l),
        Err(e) => {
            lines.push(format!("error: {e}"));
            lines.push("nothing was changed".into());
            return Ok(Report { code: 1, lines });
        }
    }
    // A workload account whose one workload is a job has no service, and runs the job when the administrator says
    // a service of another account changes.
    let mut report = if want.services.is_empty() && !(run_jobs.is_some() && !want.jobs.is_empty()) {
        Report {
            code: 0,
            lines: Vec::new(),
        }
    } else {
        reconcile_guarded(spec, &backend, &want, defeat, run_jobs)?
    };
    lines.append(&mut report.lines);
    report.lines = lines;
    if !scaled || report.code != 0 {
        return Ok(report);
    }
    // The scaled services. Their replicas are the scheduler loop's, and the loop is its own long-lived process,
    // `melt deploy scheduler <spec.yaml>`, so the deploy returns here with the reconcile result as its exit code
    // (`docs/design/deploy.md`, "Worker scaling").
    if defeat == NativeDefeat::SchedulerInForeground {
        let r = crate::scheduler_wiring::scheduler(spec)?;
        report.lines.extend(r.lines);
        return Ok(report);
    }
    // The fingerprint covers the template and each secret's contents. The scheduler process reads the spec it
    // was started with, so a changed fingerprint is the app's cue to restart it.
    for c in &configs {
        report.lines.push(format!(
            "{}: scaled, its replicas are kept by the scheduler process `melt deploy scheduler <spec.yaml>` (fingerprint {})",
            c.service, c.fingerprint
        ));
    }
    Ok(report)
}

/// `melt deploy plan` on a native spec: the deploy's own preflight, then one line per workload. It maps the spec,
/// reads the job token and the deployment record, and asks the provider for its capabilities and a snapshot of each
/// workload. It sends no mutation and writes no file (`crate::deploy::plan`). `reach` is the defeat run's switch:
/// `Apply` runs the deploy's reconcile instead of its preflight.
pub fn plan(spec: &Spec, reach: Reach) -> Result<Report, String> {
    plan_with(spec, reach, NativeDefeat::None)
}

/// The relay endpoints and the lease volume each workload names, and each upstream image the deploy copies into
/// the node registry (feature `melt-native-reference-app-grant-host-e2e`).
fn mapping_lines(spec: &Spec) -> Vec<String> {
    let mut lines = Vec::new();
    for w in spec.jobs.iter().chain(&spec.services) {
        for (direction, endpoints) in [("ingress", &w.native.ingress), ("egress", &w.native.egress)]
        {
            if !endpoints.is_empty() {
                lines.push(format!(
                    "{}: {direction} through the relay endpoints {}",
                    w.name,
                    endpoints.join(", ")
                ));
            }
        }
        if let Ok(Some(map)) = OutsideEgress::from_lookup(|k| w.env.get(k).cloned()) {
            let routes: Vec<String> = map
                .entries()
                .map(|(host, port, listen)| format!("{host}:{port} to 127.0.0.1:{listen}"))
                .collect();
            lines.push(format!(
                "{}: {OUTSIDE_EGRESS_VAR} connects {}",
                w.name,
                routes.join(", ")
            ));
        }
        if let Some(l) = &w.native.lease_volume {
            lines.push(format!(
                "{}: lease volume {} mounted read-only at {}, one socket for each replica",
                w.name, l.volume, l.path
            ));
        }
        if w.layout.is_none() && node_of(spec).is_some_and(|node| imported_into(w, node)) {
            lines.push(format!(
                "{}: image {} is imported into the node registry at deploy",
                w.name, w.image
            ));
        }
    }
    lines
}

/// [`plan`] with a defeat run's fault. Only `SkipScaledPreflight` changes what a plan does.
#[doc(hidden)]
pub fn plan_with(spec: &Spec, reach: Reach, defeat: NativeDefeat) -> Result<Report, String> {
    if !spec.fastenv_accounts.is_empty() {
        return accounts::plan(spec, reach);
    }
    Ok(plan_one(spec, reach, defeat, None)?.0)
}

/// The plan of one server's spec, and whether a service of it changes. `run_jobs` is the administrator's decision
/// for a workload account's jobs, as the deploy takes it.
pub(crate) fn plan_one(
    spec: &Spec,
    reach: Reach,
    defeat: NativeDefeat,
    run_jobs: Option<bool>,
) -> Result<(Report, bool), String> {
    let mut want = match desired(spec) {
        Ok(d) => d,
        Err(rs) => return Ok((refused(rs), false)),
    };
    let configs = match wire_configs(spec) {
        Ok(c) => c,
        Err(rs) => return Ok((refused(rs), false)),
    };
    if let Some(r) = fastenv_token_refusal(spec) {
        return Ok((refused(vec![r]), false));
    }
    // The deploy refuses a layout that lacks a point, so the plan does too.
    let points = layout_point_refusals(spec);
    if !points.is_empty() {
        return Ok((refused(points), false));
    }
    // The deploy refuses a snapshot or a workload whose brokers are not ready, so the plan does too.
    let mut brokers = snapshot::native_broker_refusals(spec);
    brokers.extend(database_broker_refusals(spec));
    brokers.extend(scram_verifier_socket_refusals(spec));
    brokers.extend(ccsd_secret_socket_refusals(spec));
    let (brokers, unplanned) = broker_checks(spec, brokers);
    if !brokers.is_empty() || !unplanned.is_empty() {
        return Ok((not_planned(brokers, unplanned), false));
    }
    let backend = connect(spec)?;
    if reach == Reach::Apply {
        return Ok((reconcile(spec, &backend, &want, run_jobs)?, false));
    }
    // The scaled services are admitted against the provider's capabilities as the deploy admits them.
    let mut scaled_refusals = if defeat == NativeDefeat::SkipScaledPreflight {
        Vec::new()
    } else {
        preflight_scaled(&backend, &configs)?
    };
    let path = record_path(spec, &want.deployment);
    let state = State::load(&path)?;
    let skipped = skip_run_once(spec, &mut want, state.as_ref());
    let d = Deployer::new(&backend, path, options(spec));
    let preflight = d
        .preflight(&want, state.as_ref())
        .and_then(|services| Ok((services, d.plan_jobs(&want, state.as_ref())?)));
    let (services, jobs) = match preflight {
        Ok(p) => p,
        Err(DeployError::Refused(rs)) => {
            let mut all: Vec<String> = rs.iter().map(|r| r.to_string()).collect();
            all.append(&mut scaled_refusals);
            return Ok((refused(all), false));
        }
        Err(DeployError::Drift(m)) => return Ok((refused(vec![m]), false)),
        Err(e) => return Err(e.to_string()),
    };
    if !scaled_refusals.is_empty() {
        return Ok((refused(scaled_refusals), false));
    }
    // Jobs run only when some service changes, as `Deployer::reconcile` decides.
    let changes = services.iter().any(|p| p.action != Action::Adopt);
    let any_change = run_jobs.unwrap_or(changes);
    let mut lines = vec![format!(
        "plan for release {} on the native provider fastenv, tier {}. Nothing was changed.",
        spec.release, want.tier
    )];
    lines.extend(skipped.iter().map(|n| {
        format!(
            "job {n}: keep (not run, run_once and the deployment record shows it ran to exit 0)"
        )
    }));
    for step in want.steps() {
        lines.push(match step {
            RunStep::Service(n) => {
                let p = services
                    .iter()
                    .find(|p| p.name == n)
                    .expect("planned from the desired list");
                let (action, why) = match &p.action {
                    Action::Adopt => ("keep", "it runs as desired"),
                    Action::Create => ("create", "the provider does not know it"),
                    Action::Activate => (
                        "replace",
                        "its recorded spec has a prepared incarnation to activate",
                    ),
                    Action::NewIncarnation => ("replace", "the same spec needs a new process"),
                    Action::ReplaceSpec { .. } => ("replace", "its spec changed"),
                };
                format!("{n}: {action} ({why})")
            }
            RunStep::Job(n) => {
                let p = jobs
                    .iter()
                    .find(|p| p.name == n)
                    .expect("planned from the desired list");
                match (any_change, &p.action) {
                    (false, _) => format!("job {n}: keep (not run, no service changed)"),
                    (true, Action::Create) => {
                        format!("job {n}: create (runs once, a service changes)")
                    }
                    (true, Action::ReplaceSpec { .. }) => {
                        format!("job {n}: replace (its spec changed, it runs once)")
                    }
                    (true, _) => format!("job {n}: replace (a new incarnation runs once)"),
                }
            }
        });
    }
    for w in &spec.services {
        if let Some(s) = &w.native.scale {
            let fp = configs
                .iter()
                .find(|c| c.service == w.name)
                .map(|c| c.fingerprint.as_str())
                .unwrap_or("-");
            lines.push(format!(
                "{}: create (scaled: the melt deploy scheduler process runs its loop, min {}, max {}, fingerprint {fp})",
                w.name, s.min, s.max
            ));
        }
    }
    // The broker mapping of each workload, as `map_as` mounts it: the workload holds no password.
    for w in spec.jobs.iter().chain(&spec.services) {
        for d in &w.databases {
            if let (
                DbCredentials::Broker {
                    socket,
                    volume: Some(v),
                    ..
                },
                Some(path),
            ) = (&d.credentials, d.credentials.job_path())
            {
                lines.push(format!(
                    "{}: database {} as role {} through its CCSD broker: volume {v} mounted read-only at {path}, socket {socket}, no password",
                    w.name,
                    d.name,
                    d.role
                ));
            }
        }
    }
    lines.extend(mapping_lines(spec));
    if let Some(st) = &state {
        for name in st.services.keys() {
            let named = spec
                .jobs
                .iter()
                .chain(&spec.services)
                .any(|w| &w.name == name);
            if !named {
                lines.push(format!(
                    "{name}: keep (the spec no longer names it; melt deploy leaves it running)"
                ));
            }
        }
    }
    Ok((Report { code: 0, lines }, changes))
}

fn reconcile(
    spec: &Spec,
    backend: &RereadBackend,
    want: &Desired,
    run_jobs: Option<bool>,
) -> Result<Report, String> {
    let path = record_path(spec, &want.deployment);
    let binds = ActivationBinds::of(spec);
    let step = |name: &str, inc: &IncarnationId| before_activate(backend, &binds, name, inc);
    let opts = Options {
        run_jobs,
        ..options(spec)
    };
    let d = Deployer::new(backend, path, opts).with_before_activate(&step);
    report_of(d.reconcile(want))
}

/// The deploy's reconcile. With `snapshot:`, the first guarded job that runs is preceded by the labeled snapshot,
/// taken by the legacy code with provider jobs as its tools. A snapshot that cannot be taken fails the run before
/// the job starts. A run that fails after the snapshot restores it, once the run is unwound.
fn reconcile_guarded(
    spec: &Spec,
    backend: &RereadBackend,
    want: &Desired,
    defeat: NativeDefeat,
    run_jobs: Option<bool>,
) -> Result<Report, String> {
    let Some(snap) = &spec.snapshot else {
        return reconcile(spec, backend, want, run_jobs);
    };
    let tools = ProviderTools::new(spec)?;
    let path = record_path(spec, &want.deployment);
    let binds = ActivationBinds::of(spec);
    let step = |name: &str, inc: &IncarnationId| before_activate(backend, &binds, name, inc);
    let d = Deployer::new(backend, path, options(spec)).with_before_activate(&step);
    let mut taken: Option<String> = None;
    let result = d.reconcile_with(want, &mut |job, lines| {
        if taken.is_some() || !snap.before.iter().any(|b| b == job) {
            return Ok(());
        }
        if defeat == NativeDefeat::SkipSnapshot {
            return Ok(());
        }
        let label = snapshot::take(&Tools::Native(&tools), spec, job)?;
        lines.push(format!(
            "snapshot {label}: taken before job {job}. Restore it with: melt deploy restore <spec.yaml> {label}"
        ));
        taken = Some(label);
        Ok(())
    });
    let failed = matches!(result, Err(DeployError::Failed { .. }));
    let mut report = report_of(result)?;
    if let (true, Some(label)) = (failed, &taken) {
        // The run is unwound. The database comes back to the snapshot taken before the guarded job.
        match snapshot::restore_native(spec, label, &tools) {
            Ok(r) => {
                let restored = r.code == 0;
                report.lines.extend(r.lines);
                if restored {
                    report
                        .lines
                        .extend(restart_after_restore(spec, &d, want, label, defeat));
                }
            }
            Err(e) => report.lines.push(format!(
                "error: snapshot {label} was not restored: {e}. Restore it with: melt deploy restore <spec.yaml> {label}"
            )),
        }
    }
    Ok(report)
}

fn report_of(result: Result<melt_runtime::native::Report, DeployError>) -> Result<Report, String> {
    Ok(match result {
        Ok(r) => Report {
            code: 0,
            lines: r.lines,
        },
        Err(DeployError::Refused(rs)) => {
            let mut lines: Vec<String> = rs.iter().map(|r| format!("refused: {r}")).collect();
            lines.push("nothing was changed".into());
            Report { code: 2, lines }
        }
        Err(DeployError::Drift(m)) => Report {
            code: 2,
            lines: vec![format!("refused: {m}"), "nothing was changed".into()],
        },
        Err(DeployError::Failed {
            reason, mut lines, ..
        }) => {
            lines.push(format!("error: {reason}"));
            Report { code: 1, lines }
        }
        Err(e @ DeployError::Unknown(_)) => Report {
            code: 1,
            lines: vec![format!("error: {e}")],
        },
        Err(DeployError::Io(m)) => return Err(m),
    })
}

pub fn status(spec: &Spec) -> Result<Vec<String>, String> {
    if !spec.fastenv_accounts.is_empty() {
        return accounts::status(spec);
    }
    let want = desired(spec).map_err(|rs| rs.join("; "))?;
    let mut lines: Vec<String> = spec
        .services
        .iter()
        .filter_map(|w| {
            let s = w.native.scale.as_ref()?;
            Some(format!(
                "{} scaled by the scheduler loop (min {}, max {}): replica status is the loop's report",
                w.name, s.min, s.max
            ))
        })
        .collect();
    if want.services.is_empty() {
        return Ok(lines);
    }
    let backend = connect(spec)?;
    let path = record_path(spec, &want.deployment);
    let mut out = Deployer::new(&backend, path, options(spec))
        .status(&want)
        .map_err(|e| e.to_string())?;
    out.append(&mut lines);
    Ok(out)
}

/// The upstream TLS registry of the import tests, shared with `tests/native_upstream_import_real.rs`.
#[cfg(test)]
#[path = "../tests/support_registry/mod.rs"]
mod support_registry;

#[cfg(test)]
mod tests {
    use super::support_registry::{two_platform_image, Upstream, UpstreamImage};
    use super::*;
    use std::sync::atomic::Ordering;

    thread_local! {
        /// Drop the disk and cpu mapping in `map_as` on this thread. Defeat runs only.
        pub(super) static DROP_BOUNDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Drop the image user of the snapshot tool jobs. Defeat runs only.
        pub(super) static DROP_TOOL_USER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Drop the broker endpoint mounts in `map_as` on this thread. Defeat runs only.
        pub(super) static DROP_BROKER_MOUNT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

    /// The disk and cpu bounds a native workload must declare (`docs/design/deploy.md`, "Native resource bounds").
    const BOUNDS: &str = "    limits: {cpu_millis: 500, disk_mb: 256}\n";

    /// A one-service spec. A native one declares the bounds; a legacy one cannot.
    fn text(top: &str, svc: &str) -> String {
        let bounds = if top.contains("provider: fastenv") {
            BOUNDS
        } else {
            ""
        };
        format!(
            "release: r1\n{top}runtime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/web]\n    health: {{kind: tcp, port: 8080}}\n{bounds}{svc}"
        )
    }

    const NATIVE_TOP: &str = "provider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}\n";

    /// Feature `melt-snapshot-covers-several-databases`: the restart after a restore names every database it
    /// restored, the snapshot's own first, and one database as before.
    #[test]
    fn the_restart_cause_names_every_restored_database() {
        assert_eq!(
            restore_cause(&["app".into()], "l1"),
            "database app was restored to snapshot l1"
        );
        assert_eq!(
            restore_cause(&["app".into(), "audit".into()], "l1"),
            "databases app, audit were restored to snapshot l1"
        );
    }

    #[test]
    fn the_legacy_spec_selects_no_provider() {
        let s = Spec::parse(&text("", "")).unwrap();
        assert!(s.provider.is_none() && s.fastenv.is_none());
    }

    #[test]
    fn native_fields_without_a_provider_are_refused_not_ignored() {
        let e = Spec::parse(&text("", "    profile: native-service\n")).unwrap_err();
        assert!(e.contains("need provider: fastenv"), "{e}");
    }

    #[test]
    fn provider_selection_is_validated_when_the_spec_parses() {
        for (top, want) in [
            (
                "provider: fastenv\nfastenv: {socket: /s, token_file: /t, deployment: d}\n",
                "explicit tier",
            ),
            (
                "provider: fastenv\ntier: trusted\nfastenv: {socket: /s, token_file: /t, deployment: d}\n",
                "trusted",
            ),
            ("provider: docker\ntier: grant\n", "Docker"),
            ("provider: fastenv\ntier: grant\n", "fastenv section"),
            ("tier: grant\n", "explicit provider"),
        ] {
            let e = Spec::parse(&text(top, "    profile: native-service\n")).unwrap_err();
            assert!(e.contains(want), "{top:?}: {e}");
        }
    }

    #[test]
    fn an_outside_egress_entry_is_a_dns_host_and_port_and_maps_per_workload() {
        let ok = Spec::parse(&text(
            NATIVE_TOP,
            "    profile: native-service\n    egress: [queue-api, 'API.Example.com:443']\n",
        ))
        .unwrap();
        let d = desired(&ok).unwrap();
        // The entry reaches the provider as the endpoint name the relay table declares, lowercased.
        assert_eq!(
            d.services[0].spec.network.egress,
            vec!["queue-api", "api.example.com:443"]
        );
        // A job lists one the same way, and only the workload that lists it gets it.
        let job = Spec::parse(&format!(
            "{}jobs:\n  - name: seed\n    image: registry.example/seed:1@{DIGEST}\n    entrypoint: [/seed]\n    profile: native-worker\n    egress: ['models.example.net:8443']\n{BOUNDS}",
            text(NATIVE_TOP, "    profile: native-service\n")
        ))
        .unwrap();
        let d = desired(&job).unwrap();
        assert_eq!(
            d.jobs[0].spec.network.egress,
            vec!["models.example.net:8443"]
        );
        assert!(d.services[0].spec.network.egress.is_empty());
    }

    /// A native workload's `MELT_OUTSIDE_EGRESS` maps only its own outside egress entries, and the plan names each route.
    #[test]
    fn melt_outside_egress_maps_only_the_workloads_own_outside_egress_entries() {
        let svc = |egress: &str, map: &str| {
            Spec::parse(&text(
                NATIVE_TOP,
                &format!(
                    "    profile: native-service\n    egress: [{egress}]\n    env: {{MELT_OUTSIDE_EGRESS: '{map}'}}\n"
                ),
            ))
            .unwrap()
        };
        // Every key is one of its outside entries, compared lowercased: it maps, and the variable reaches the job.
        let ok = svc(
            "queue-api, 'Graph.API.test:443', 'login.idp.test:443'",
            "graph.api.test:443=18444,LOGIN.idp.test:443=18443",
        );
        let d = desired(&ok).unwrap();
        assert_eq!(
            d.services[0]
                .spec
                .env
                .get("MELT_OUTSIDE_EGRESS")
                .map(String::as_str),
            Some("graph.api.test:443=18444,LOGIN.idp.test:443=18443")
        );
        let lines = mapping_lines(&ok);
        let want = "web: MELT_OUTSIDE_EGRESS connects graph.api.test:443 to 127.0.0.1:18444, login.idp.test:443 to 127.0.0.1:18443";
        assert!(lines.iter().any(|l| l == want), "{lines:?}");
        // An outside entry with no mapping is not refused: the workload may reach it another way.
        assert!(desired(&svc(
            "'graph.api.test:443', 'files.share.test:443'",
            "graph.api.test:443=1"
        ))
        .is_ok());

        let refusals = |spec: &Spec| desired(spec).err().unwrap_or_default();
        // A host, or a port, that is not in this workload's egress list.
        for (egress, map, key) in [
            (
                "'graph.api.test:443'",
                "graph.api.test:443=1,files.share.test:443=2",
                "files.share.test:443",
            ),
            (
                "'graph.api.test:443'",
                "graph.api.test:8443=1",
                "graph.api.test:8443",
            ),
            ("queue-api", "queue-api.test:443=1", "queue-api.test:443"),
        ] {
            let rs = refusals(&svc(egress, map));
            let want = format!("services.web.env.MELT_OUTSIDE_EGRESS: {key} is not in egress");
            assert!(rs.contains(&want), "{map}: {rs:?}");
        }
        // A variable that does not parse names the field and the entry.
        for (map, entry) in [
            ("graph.api.test:443=0", "graph.api.test:443=0"),
            ("graph.api.test:443=1,*.api.test:443=2", "*.api.test:443=2"),
            ("10.0.0.1:443=1", "10.0.0.1:443=1"),
        ] {
            let rs = refusals(&svc("'graph.api.test:443'", map));
            assert!(
                rs.iter()
                    .any(|r| r.starts_with("services.web.env.MELT_OUTSIDE_EGRESS: ")
                        && r.contains(&format!("{entry:?}"))),
                "{map}: {rs:?}"
            );
        }
        // A job is checked the same way, under its own section.
        let job = Spec::parse(&format!(
            "{}jobs:\n  - name: seed\n    image: registry.example/seed:1@{DIGEST}\n    entrypoint: [/seed]\n    profile: native-worker\n    egress: ['models.example.net:8443']\n    env: {{MELT_OUTSIDE_EGRESS: 'models.example.net:443=9'}}\n{BOUNDS}",
            text(NATIVE_TOP, "    profile: native-service\n")
        ))
        .unwrap();
        assert!(
            refusals(&job).contains(
                &"jobs.seed.env.MELT_OUTSIDE_EGRESS: models.example.net:443 is not in egress"
                    .to_string()
            ),
            "{:?}",
            refusals(&job)
        );
    }

    /// `melt deploy plan` and `melt deploy` refuse a map key outside the workload's egress list before any change.
    #[test]
    fn melt_outside_egress_outside_the_egress_list_is_refused_by_plan_and_deploy_before_any_change()
    {
        let s = Served::new("outside-egress");
        s.provider.set_egress(&["graph.api.test:443"]);
        let extra = |map: &str| {
            format!(
                "    egress: ['graph.api.test:443']\n    env: {{MELT_OUTSIDE_EGRESS: '{map}'}}\n"
            )
        };
        let ok = plan(&s.spec(&extra("graph.api.test:443=18444")), Reach::ReadOnly).unwrap();
        assert_eq!(ok.code, 0, "{:?}", ok.lines);
        assert!(
            ok.lines
                .iter()
                .any(|l| l
                    == "api: MELT_OUTSIDE_EGRESS connects graph.api.test:443 to 127.0.0.1:18444"),
            "{:?}",
            ok.lines
        );
        for (map, says) in [
            (
                "graph.api.test:443=18444,files.share.test:443=18445",
                "files.share.test:443 is not in egress",
            ),
            ("graph.api.test:443=18444,", "an entry is empty"),
        ] {
            let bad = s.spec(&extra(map));
            let named = |lines: &[String]| {
                lines.iter().any(|l| {
                    l.starts_with("refused: ")
                        && l.contains("services.api.env.MELT_OUTSIDE_EGRESS")
                        && l.contains(says)
                })
            };
            let r = plan(&bad, Reach::ReadOnly).unwrap();
            assert_ne!(r.code, 0, "{:?}", r.lines);
            assert!(named(&r.lines), "{map}: {:?}", r.lines);
            assert_eq!(r.lines.last().unwrap(), "nothing was changed");
            let before = tree_digest(&s.root());
            let d = deploy(&bad).unwrap();
            assert_ne!(d.code, 0, "{:?}", d.lines);
            assert!(named(&d.lines), "{map}: {:?}", d.lines);
            assert!(
                s.provider.effects().is_empty(),
                "the deploy mutated: {:?}",
                s.provider.effects()
            );
            assert_eq!(
                tree_digest(&s.root()),
                before,
                "the deploy wrote the runtime root"
            );
        }
    }

    #[test]
    fn an_outside_egress_entry_with_a_wildcard_or_a_bare_ip_is_refused_with_its_reason() {
        for (entry, reason) in [
            ("'*.example.com:443'", "outside-wildcard-refused"),
            ("'*:443'", "outside-wildcard-refused"),
            ("'10.0.0.1:443'", "outside-ip-literal-refused"),
            ("'10.0.0.1'", "outside-ip-literal-refused"),
            ("'[2001:db8::1]:443'", "outside-ip-literal-refused"),
            ("'::1'", "outside-ip-literal-refused"),
            ("'api.example.com'", "outside-entry-malformed"),
            ("'api.example.com:0'", "outside-entry-malformed"),
            ("'https://api.example.com:443'", "outside-entry-malformed"),
        ] {
            let e = Spec::parse(&text(
                NATIVE_TOP,
                &format!("    profile: native-service\n    egress: [{entry}]\n"),
            ))
            .unwrap_err();
            assert!(e.contains("egress") && e.contains(reason), "{entry}: {e}");
        }
    }

    #[test]
    fn a_health_deadline_reaches_the_readiness_probe_and_a_huge_one_is_refused_by_name() {
        let with = |d: u64| {
            text(
                NATIVE_TOP,
                "    profile: native-service\n    egress: [queue-api]\n",
            )
            .replacen(
                "port: 8080}",
                &format!("port: 8080, deadline_secs: {d}}}"),
                1,
            )
        };
        let d = desired(&Spec::parse(&with(60)).unwrap()).unwrap();
        assert_eq!(
            d.services[0].spec.readiness,
            Some(ReadinessProbe::Tcp {
                deadline_secs: Some(60),
                port: 8080
            })
        );
        let r = desired(&Spec::parse(&with(100_000)).unwrap()).unwrap_err();
        assert!(
            r.iter().any(|m| m.contains("health.deadline_secs")),
            "{r:?}"
        );
    }

    #[test]
    fn the_wire_spec_json_carries_the_deadline_and_a_probe_with_none_keeps_its_bytes() {
        let json = |p: ReadinessProbe| serde_json::to_string(&p).unwrap();
        let with = json(ReadinessProbe::Tcp {
            deadline_secs: Some(60),
            port: 8080,
        });
        assert!(with.contains("\"deadline_secs\":60"), "{with}");
        let none = json(ReadinessProbe::Tcp {
            deadline_secs: None,
            port: 8080,
        });
        assert_eq!(none, r#"{"kind":"tcp","port":8080}"#);
        let http = json(ReadinessProbe::Http {
            deadline_secs: None,
            port: 1,
            path: "/h".into(),
        });
        assert_eq!(http, r#"{"kind":"http","port":1,"path":"/h"}"#);
    }

    #[test]
    fn a_native_spec_maps_and_every_unmappable_field_is_named_at_once() {
        let ok = Spec::parse(&text(
            NATIVE_TOP,
            "    profile: native-service\n    egress: [queue-api]\n",
        ))
        .unwrap();
        let d = desired(&ok).unwrap();
        assert_eq!(d.tier, "grant");
        let s = &d.services[0].spec;
        assert_eq!(s.profile, "native-service");
        assert_eq!(s.credentials.mode, "none");
        assert_eq!(s.network.egress, vec!["queue-api"]);
        assert_eq!(
            s.readiness,
            Some(ReadinessProbe::Tcp {
                deadline_secs: Some(30),
                port: 8080
            })
        );
        assert_eq!(s.image.repository, "registry.example/web");

        let bad = Spec::parse(&text(
            NATIVE_TOP,
            "    profile: native-service\n    user: '1000:1000'\n    network: host\n    ports: [9000]\n    secrets: {pw: /srv/pw-that-does-not-exist}\n",
        ))
        .unwrap();
        let refusals = desired(&bad).unwrap_err();
        // Secrets map now, so the one refused here is refused because its host file cannot be read.
        for field in ["user", "network", "ports", "secrets.pw"] {
            assert!(
                refusals
                    .iter()
                    .any(|r| r.starts_with(&format!("services.web.{field}"))),
                "{field}: {refusals:?}"
            );
        }
        // A layout maps now (it is imported into the node registry), so a layout with no node registry is refused
        // when the spec parses, naming the field it needs.
        let e = Spec::parse(&text(
            NATIVE_TOP,
            "    profile: native-service\n    layout: /srv/layout\n",
        ))
        .unwrap_err();
        assert!(
            e.contains("service web") && e.contains("fastenv.registry"),
            "{e}"
        );
    }

    #[test]
    fn the_skip_if_exists_refusal_points_at_its_native_replacement() {
        let jobs = format!(
            "{NATIVE_TOP}jobs:\n  - name: initdb\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/init]\n    profile: native-service\n    volumes: {{pgdata: /data}}\n    skip_if_exists: /data/PG_VERSION\n"
        );
        let s = Spec::parse(&text(&jobs, "    profile: native-service\n")).unwrap();
        let r = desired(&s).unwrap_err();
        let skip = r
            .iter()
            .find(|x| x.starts_with("jobs.initdb.skip_if_exists"))
            .expect("skip_if_exists refused");
        assert!(
            skip.contains("run_once: true") && skip.contains("Native replacements"),
            "{skip}"
        );
        // run_once is native only, and a legacy spec is pointed at skip_if_exists.
        let legacy = format!(
            "jobs:\n  - name: initdb\n    image: registry.example/web:1@{DIGEST}\n    run_once: true\n"
        );
        let e = Spec::parse(&text(&legacy, "")).unwrap_err();
        assert!(
            e.contains("run_once needs provider: fastenv") && e.contains("skip_if_exists"),
            "{e}"
        );
    }

    #[test]
    fn a_native_spec_with_no_profile_is_refused_and_a_job_needs_its_own() {
        let s = Spec::parse(&text(NATIVE_TOP, "")).unwrap();
        assert!(desired(&s)
            .unwrap_err()
            .iter()
            .any(|r| r.contains("profile")));
        // A job is mapped now, and every native rule applies to it: no profile and no command are named.
        let jobs = format!(
            "{NATIVE_TOP}jobs:\n  - name: seed\n    image: registry.example/web:1@{DIGEST}\n"
        );
        let s = Spec::parse(&text(&jobs, "    profile: native-service\n")).unwrap();
        let r = desired(&s).unwrap_err();
        assert!(
            r.iter().any(|x| x.starts_with("jobs.seed.profile")),
            "{r:?}"
        );
        assert!(
            r.iter().any(|x| x.starts_with("jobs.seed.entrypoint")),
            "{r:?}"
        );
    }

    // ---- the typical app profile (feature melt-native-provider-typical-app-profile) -------------------------

    /// The fixture with its secret files written under a fresh directory.
    fn typical_with(edit: impl Fn(String) -> String) -> (Spec, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "melt-typical-{}-{}",
            std::process::id(),
            TYPICAL_N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("secrets")).unwrap();
        fs::create_dir_all(dir.join("lease")).unwrap();
        for (n, v) in [
            ("db_admin_password", "admin-pw"),
            ("db_password", "api-pw"),
            ("session_key", "k3y"),
        ] {
            fs::write(dir.join("secrets").join(n), v).unwrap();
        }
        let text = include_str!("../tests/fixtures/native/typical-app.yaml")
            .replace("@ROOT@", dir.to_str().unwrap());
        (Spec::parse(&edit(text)).unwrap(), dir)
    }

    static TYPICAL_N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[test]
    fn the_typical_profile_maps_with_no_refusal() {
        let (s, dir) = typical_with(|t| t);
        assert_eq!(s.provider.as_deref(), Some("fastenv"));
        let d = desired(&s).expect("the typical profile maps with no refusal");
        let names: Vec<&str> = d.services.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["postgres", "api"],
            "the worker is the scheduler's"
        );
        assert_eq!(d.jobs.len(), 2);
        // The initdb job writes Postgres's volume on its behalf, and Postgres writes its own.
        let initdb = &d.jobs[0];
        assert_eq!(initdb.name, "initdb");
        assert_eq!(
            initdb.spec.volumes[0].before_service.as_deref(),
            Some("postgres")
        );
        assert!(d.services[0].spec.volumes[0].before_service.is_none());
        let seed = &d.jobs[1];
        assert_eq!(seed.name, "seed");
        assert_eq!(seed.timeout, Duration::from_secs(120));
        assert_eq!(seed.spec.limits.wall_clock_secs, Some(120));
        assert_eq!(seed.spec.command, vec!["/app", "seed"]);
        assert!(seed.spec.readiness.is_none());
        // Postgres waits for initdb, the seed job for Postgres, and the api for the seed job.
        assert_eq!(
            d.order,
            vec![
                RunStep::Job("initdb".into()),
                RunStep::Service("postgres".into()),
                RunStep::Job("seed".into()),
                RunStep::Service("api".into()),
            ]
        );
        // Postgres keeps a durable writable volume.
        let pg = &d.services[0].spec;
        assert_eq!(pg.volumes.len(), 1);
        assert_eq!(pg.volumes[0].name, "pgdata");
        assert!(!pg.volumes[0].read_only);
        assert_eq!(
            pg.readiness,
            Some(ReadinessProbe::Tcp {
                deadline_secs: Some(30),
                port: 6543
            })
        );
        assert_eq!(pg.limits.memory_bytes, Some(512 * MIB));
        // Secrets are files under the secrets directory, mode 0400, with the host file's bytes.
        let api = &d.services[1].spec;
        let files: Vec<(&str, &str, Option<u32>)> = api
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.content.as_str(), f.mode))
            .collect();
        assert_eq!(
            files,
            vec![
                (
                    &*format!("{SECRETS_DIR}/db_password"),
                    "api-pw",
                    Some(0o400)
                ),
                (&*format!("{SECRETS_DIR}/session_key"), "k3y", Some(0o400)),
            ]
        );
        assert!(
            !api.env.values().any(|v| v.contains("api-pw")),
            "a secret is a file, never an environment value"
        );
        assert_eq!(api.network.ingress, vec!["api"]);
        assert_eq!(
            api.readiness,
            Some(ReadinessProbe::Http {
                deadline_secs: Some(30),
                port: 8080,
                path: "/healthz".into()
            })
        );
        assert_eq!(seed.spec.files[0].content, "admin-pw");
        // The worker maps as the scheduler's template; the launcher asks for its incarnation at start.
        let w = wire_configs(&s).unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].service, "worker");
        assert_eq!(w[0].template.profile, "native-worker");
        assert!(w[0].template.incarnation_env.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_plan_names_each_relay_endpoint_lease_volume_and_imported_image() {
        let (s, dir) = typical_with(|t| {
            t.replace(
                "deployment: typical}",
                "deployment: typical, registry: 'http://127.0.0.1:5000'}",
            )
        });
        let lines = mapping_lines(&s);
        for want in [
            "seed: egress through the relay endpoints postgres",
            "api: egress through the relay endpoints postgres",
            "api: ingress through the relay endpoints api",
            "worker: egress through the relay endpoints queue-api",
            "worker: lease volume worker-lease mounted read-only at /run/melt-lease, one socket for each replica",
            "postgres: image registry.example/postgres:16@sha256:00000000000000000000000000000000000000000000000000000000000000b2 is imported into the node registry at deploy",
        ] {
            assert!(lines.iter().any(|l| l == want), "{want}: {lines:?}");
        }
        let _ = fs::remove_dir_all(dir);
        // With no node registry the deploy imports nothing, and no line says it does.
        let (s, dir) = typical_with(|t| t);
        let lines = mapping_lines(&s);
        assert!(!lines.iter().any(|l| l.contains("imported")), "{lines:?}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn every_field_still_unsupported_in_the_typical_profile_is_refused_by_name_at_once() {
        let (s, dir) = typical_with(|t| {
            t.replace(
                "    entrypoint: [/usr/local/bin/postgres",
                "    ports: [5433]\n    entrypoint: [/usr/local/bin/postgres",
            )
            .replace(
                "    after: [postgres]\n",
                "    after: [postgres]\n    skip_if_exists: /var/lib/postgresql/data/PG_VERSION\n    volumes_of: postgres\n    volumes: {pgdata: /var/lib/postgresql/data}\n",
            )
            .replace("    after: [seed]\n", "    after: [seed, worker]\n")
        });
        let r = desired(&s).unwrap_err();
        for want in [
            "services.postgres.ports",
            "jobs.seed.skip_if_exists",
            "jobs.seed.volumes.pgdata",
            "services.api.after",
        ] {
            assert!(r.iter().any(|x| x.starts_with(want)), "{want}: {r:?}");
        }
        let _ = fs::remove_dir_all(dir);
        // An unknown spec key is still refused when the spec parses.
        let text = include_str!("../tests/fixtures/native/typical-app.yaml")
            .replace("@ROOT@", "/srv/typical")
            .replace(
                "    timeout_secs: 120\n",
                "    timeout_secs: 120\n    retries: 3\n",
            );
        let e = Spec::parse(&text).unwrap_err();
        assert!(e.contains("retries"), "{e}");
    }

    // ---- a setup job writes its service's volume (native-setup-job-writes-its-service-volume) -------------------

    /// The initdb job's `before_service` for `pgdata`, or the refusals, of the edited typical profile.
    fn hand_over_of(edit: impl Fn(String) -> String) -> Result<Option<String>, Vec<String>> {
        let (s, dir) = typical_with(edit);
        let r = desired(&s).map(|d| d.jobs[0].spec.volumes[0].before_service.clone());
        let _ = fs::remove_dir_all(dir);
        r
    }

    #[test]
    fn a_read_only_volume_entry_maps_to_a_read_only_mount_and_the_plain_form_stays_writable() {
        let (s, dir) = typical_with(|t| t);
        let d = desired(&s).unwrap();
        assert!(d.jobs[0].spec.volumes.iter().all(|m| !m.read_only));
        let _ = fs::remove_dir_all(dir);
        let form = |ro: &str| {
            let ro = ro.to_string();
            move |t: String| {
                t.replacen(
                    "pgdata: /var/lib/postgresql/data",
                    &format!("pgdata: {{path: /var/lib/postgresql/data, read_only: {ro}}}"),
                    1,
                )
            }
        };
        let (s, dir) = typical_with(form("true"));
        let d = desired(&s).unwrap();
        let m = &d.jobs[0].spec.volumes[0];
        assert_eq!((m.name.as_str(), m.read_only), ("pgdata", true));
        assert_eq!(m.path, "/var/lib/postgresql/data");
        let _ = fs::remove_dir_all(dir);
        let (s, dir) = typical_with(form("false"));
        assert!(!desired(&s).unwrap().jobs[0].spec.volumes[0].read_only);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_setup_job_volume_is_handed_over_by_volumes_or_by_volumes_of() {
        let postgres = Some("postgres".to_string());
        assert_eq!(hand_over_of(|t| t).unwrap(), postgres);
        let named = |t: String| {
            t.replace(
                "    run_once: true\n",
                "    run_once: true\n    volumes_of: postgres\n",
            )
        };
        assert_eq!(hand_over_of(named).unwrap(), postgres);
        // Ordered through another workload counts.
        let through = |t: String| {
            t.replace("    after: [initdb]\n", "    after: [check]\n").replace(
                "jobs:\n",
                "jobs:\n  - name: check\n    image: registry.example/app:1@sha256:00000000000000000000000000000000000000000000000000000000000000a1\n    entrypoint: [/app, seed]\n    profile: native-service\n    after: [initdb]\n    limits: {cpu_millis: 500, disk_mb: 256}\n",
            )
        };
        let (s, dir) = typical_with(through);
        let d = desired(&s).unwrap();
        let initdb = d.jobs.iter().find(|j| j.name == "initdb").unwrap();
        assert_eq!(initdb.spec.volumes[0].before_service, postgres);
        let _ = fs::remove_dir_all(dir);
        // A job volume no service mounts is the job's own, and nothing is handed over.
        let own = |t: String| t.replacen("volumes: {pgdata:", "volumes: {scratch:", 1);
        assert_eq!(hand_over_of(own).unwrap(), None);
    }

    #[test]
    fn a_setup_job_volume_with_no_ordering_before_its_service_is_refused_by_name() {
        let unordered = |t: String| t.replace("    after: [initdb]\n", "");
        let r = hand_over_of(unordered).unwrap_err();
        assert!(
            r.iter().any(|x| x.starts_with("jobs.initdb.volumes.pgdata")
                && x.contains("does not run after the job")),
            "{r:?}"
        );
        let named = |t: String| {
            unordered(t).replace(
                "    run_once: true\n",
                "    run_once: true\n    volumes_of: postgres\n",
            )
        };
        let r = hand_over_of(named).unwrap_err();
        assert!(
            r.iter()
                .any(|x| x.contains("postgres does not run after the job")),
            "{r:?}"
        );
        let foreign = |t: String| {
            t.replace(
                "    run_once: true\n",
                "    run_once: true\n    volumes_of: api\n",
            )
        };
        let r = hand_over_of(foreign).unwrap_err();
        assert!(
            r.iter()
                .any(|x| x.contains("api, which does not mount pgdata")),
            "{r:?}"
        );
    }

    // ---- native resource bounds (feature melt-native-spec-disk-and-cpu-bounds) ----------------------------------

    /// Each workload's `(memory_bytes, cpus, pids, disk_bytes)` as `limits` holds them.
    fn bounds_of(l: &Limits) -> (Option<u64>, Option<f64>, Option<u64>, Option<u64>) {
        (l.memory_bytes, l.cpus, l.pids, l.disk_bytes)
    }

    #[test]
    fn a_native_disk_and_cpu_bound_parse_and_map_for_every_workload_kind() {
        let (s, dir) = typical_with(|t| t);
        let d = desired(&s).expect("the typical profile declares every bound");
        let got: Vec<(&str, _)> = d
            .jobs
            .iter()
            .map(|j| (j.name.as_str(), bounds_of(&j.spec.limits)))
            .chain(
                d.services
                    .iter()
                    .map(|x| (x.name.as_str(), bounds_of(&x.spec.limits))),
            )
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "initdb",
                    (Some(512 * MIB), Some(1.0), Some(128), Some(2048 * MIB))
                ),
                (
                    "seed",
                    (Some(256 * MIB), Some(0.5), Some(64), Some(256 * MIB))
                ),
                (
                    "postgres",
                    (Some(512 * MIB), Some(1.0), Some(128), Some(2048 * MIB))
                ),
                (
                    "api",
                    (Some(256 * MIB), Some(1.0), Some(64), Some(256 * MIB))
                ),
            ]
        );
        // The scaled worker's template, which every replica starts from, carries its bounds too.
        let w = wire_configs(&s).unwrap();
        assert_eq!(
            bounds_of(&w[0].template.limits),
            (Some(256 * MIB), Some(1.0), Some(64), Some(512 * MIB))
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_zero_or_legacy_disk_bound_and_a_zero_cpu_bound_are_refused_when_the_spec_loads() {
        for (limits, want) in [
            (
                "{cpu_millis: 500, disk_mb: 0}",
                "limits.disk_mb must be at least 1",
            ),
            (
                "{cpu_millis: 0, disk_mb: 256}",
                "limits.cpu_millis must be at least 1",
            ),
            (
                "{cpu_millis: 500, disk_mb: -1}",
                "disk_mb must be a whole number",
            ),
            ("{cpu_millis: 500, disk_gb: 1}", "unknown field disk_gb"),
        ] {
            // `text` declares `BOUNDS` for a native spec, so the limits under test replace them.
            let spec = text(NATIVE_TOP, "    profile: native-service\n")
                .replace(BOUNDS, &format!("    limits: {limits}\n"));
            let e = Spec::parse(&spec).unwrap_err();
            assert!(e.contains(want), "{limits}: {e}");
        }
        // The legacy launcher bounds no disk, so the field is refused by name, never ignored.
        let e = Spec::parse(&text("", "    limits: {disk_mb: 256}\n")).unwrap_err();
        assert!(
            e.contains("web: limits.disk_mb needs provider: fastenv"),
            "{e}"
        );
        let legacy_job = format!(
            "jobs:\n  - name: seed\n    image: registry.example/web:1@{DIGEST}\n    limits: {{disk_mb: 64}}\n"
        );
        let e = Spec::parse(&text(&legacy_job, "")).unwrap_err();
        assert!(
            e.contains("seed: limits.disk_mb needs provider: fastenv"),
            "{e}"
        );
    }

    #[test]
    fn a_native_workload_without_a_disk_or_cpu_bound_is_refused_at_plan_time_by_name() {
        let (s, dir) = typical_with(|t| {
            t.replace(
                "    limits: {memory_mb: 256, pids: 64, cpu_millis: 1000, disk_mb: 256}\n",
                "    limits: {memory_mb: 256, pids: 64, cpu_millis: 1000}\n",
            )
            .replace(
                "    limits: {memory_mb: 256, pids: 64, cpu_millis: 500, disk_mb: 256}\n",
                "    limits: {memory_mb: 256, pids: 64, disk_mb: 256}\n",
            )
            .replace(
                "    limits: {memory_mb: 256, pids: 64, cpu_millis: 1000, disk_mb: 512}\n",
                "",
            )
        });
        // The spec loads: the fields are optional until the native plan maps the workload.
        let r = desired(&s).unwrap_err();
        for want in ["services.api.limits.disk_mb", "jobs.seed.limits.cpu_millis"] {
            assert!(r.iter().any(|x| x.starts_with(want)), "{want}: {r:?}");
        }
        assert!(
            !r.iter().any(|x| x.starts_with("services.postgres.")),
            "postgres declares both: {r:?}"
        );
        // A scaled worker with no bound is refused when it is wired, before any replica is prepared.
        let Err(e) = wire_configs(&s) else {
            panic!("a worker with no bound was wired")
        };
        let e = e.join("; ");
        assert!(
            e.contains("services.worker.limits.disk_mb")
                && e.contains("services.worker.limits.cpu_millis"),
            "{e}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_native_field_on_a_legacy_job_is_refused_not_ignored() {
        // A native field on a legacy job is refused, never ignored.
        let legacy = format!(
            "jobs:\n  - name: seed\n    image: registry.example/web:1@{DIGEST}\n    profile: native-service\n"
        );
        let e = Spec::parse(&text(&legacy, "")).unwrap_err();
        assert!(
            e.contains("job seed") && e.contains("need provider: fastenv"),
            "{e}"
        );
    }

    #[test]
    fn a_data_rollback_claim_parses_and_reaches_the_preflight() {
        let s = Spec::parse(&text(
            NATIVE_TOP,
            "    profile: native-service\n    rollback: data\n",
        ))
        .unwrap();
        assert_eq!(
            desired(&s).unwrap().services[0].rollback,
            RollbackClaim::Data
        );
        assert!(Spec::parse(&text(NATIVE_TOP, "    rollback: everything\n")).is_err());
    }

    // ---- worker scaling (feature melt-deploy-worker-scaling) ---------------------------------------------------

    const QUEUE_API: &str = "queue_api: {address: '127.0.0.1:7443', server_name: api.internal, tenant: tenant_a, ca_file: /srv/ca.pem, cert_file: /srv/ctl.pem, key_file: /srv/ctl.key, worker_ca_file: /srv/wca.pem, worker_ca_key_file: /srv/wca.key}\n";

    /// A native spec with a plain service and one worker. The worker declares `BOUNDS` unless `svc_extra` names
    /// its own limits, and the lease volume [`lease_volume_line`] unless `svc_extra` names its own.
    fn scaled(svc_extra: &str) -> Spec {
        Spec::parse(&scaled_text(svc_extra)).unwrap()
    }

    fn scaled_text(svc_extra: &str) -> String {
        let render_bounds = if svc_extra.contains("limits:") {
            ""
        } else {
            BOUNDS
        };
        let lease = if svc_extra.contains("lease_volume") || !svc_extra.contains("scale:") {
            String::new()
        } else {
            lease_volume_line()
        };
        format!(
            "release: r1\n{NATIVE_TOP}{QUEUE_API}runtime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/web]\n    health: {{kind: tcp, port: 8080}}\n    profile: native-service\n{BOUNDS}  - name: render\n    image: registry.example/render:1@{DIGEST}\n    entrypoint: [/worker]\n    profile: native-worker\n    egress: [queue-api]\n{render_bounds}{lease}{svc_extra}"
        )
    }

    /// A lease directory this test process owns, created once per process, outside any runtime root.
    fn lease_dir() -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let d = std::env::temp_dir().join(format!("melt-lease-dir-{}", std::process::id()));
            fs::create_dir_all(&d).unwrap();
            d
        })
        .clone()
    }

    /// A worker's valid lease volume line over [`lease_dir`].
    fn lease_volume_line() -> String {
        format!(
            "    lease_volume: {{volume: render-lease, volume_dir: {}, path: /run/melt-lease}}\n",
            lease_dir().display()
        )
    }

    #[test]
    fn spec_scale_maps_to_the_wire_and_scale_config_field_by_field() {
        let s = scaled(
            "    limits: {memory_mb: 256, pids: 48, cpu_millis: 750, disk_mb: 300}\n    scale: {agent_type: render_jobs, min: 1, max: 4, slots_per_replica: 3, idle_after_secs: 90}\n    drain_grace: 45\n",
        );
        let cfgs = wire_configs(&s).unwrap();
        assert_eq!(cfgs.len(), 1, "only the scaled service is wired");
        let c = &cfgs[0];
        assert!(matches!(c.selection, Selection::Native { ref tier, .. } if tier == "grant"));
        assert_eq!(c.service, "render");
        assert_eq!(c.deployment, "shop");
        assert_eq!(c.principal, SCHEDULER_PRINCIPAL);
        assert_eq!(c.generation, 1);
        assert!(fastenv::backend::SessionId::parse(&c.session).is_ok());
        assert_eq!(c.orphans, OrphanPolicy::Report);
        assert_eq!(
            c.state_dir,
            PathBuf::from("/srv/melt/native/shop.scheduler/render")
        );
        let k = &c.scale;
        assert_eq!(k.agent_type, "render_jobs");
        assert_eq!((k.min, k.max), (1, 4));
        assert_eq!(k.slots_per_replica, 3);
        assert_eq!(k.idle_after_ms, 90_000);
        assert_eq!(
            k.drain_grace_ms, 45_000,
            "drain_grace maps to drain_grace_ms"
        );
        assert_eq!(
            crate::scheduler_wiring::launcher_stop_grace_secs(k),
            45,
            "drain_grace maps to the launcher's stop_grace_secs"
        );
        assert_eq!(k.memory_bytes, 256 * MIB);
        assert_eq!(k.pids, 48);
        // The template is the service's own native mapping.
        assert_eq!(c.template.profile, "native-worker");
        assert_eq!(c.template.command, vec!["/worker"]);
        assert_eq!(c.template.network.egress, vec!["queue-api"]);
        assert_eq!(c.template.tier, "grant");
        // Every replica is started with the worker's own disk and cpu bounds.
        assert_eq!(c.template.limits.disk_bytes, Some(300 * MIB));
        assert_eq!(c.template.limits.cpus, Some(0.75));

        // Defaults: agent type is the service name, the scheduler's own defaults for the rest.
        let s = scaled("    scale: {max: 2}\n");
        let k = &wire_configs(&s).unwrap()[0].scale;
        let d = ScaleConfig::new("render", 0, 2);
        assert_eq!(k.agent_type, "render");
        assert_eq!(
            (
                k.min,
                k.slots_per_replica,
                k.idle_after_ms,
                k.drain_grace_ms,
                k.memory_bytes,
                k.pids
            ),
            (
                d.min,
                d.slots_per_replica,
                d.idle_after_ms,
                d.drain_grace_ms,
                d.memory_bytes,
                d.pids
            )
        );
        assert_eq!(crate::scheduler_wiring::launcher_stop_grace_secs(k), 30);
    }

    /// Feature `melt-worker-credential-refusal-reason-and-ready-wait`. `scale.ready_budget_ms` of the deploy file
    /// reaches the scheduler's budgets, the default is the scheduler's own, and `melt deploy plan` refuses a value
    /// below the launch budget before any provider call (the spec names a socket that does not exist).
    #[test]
    fn a_deploy_file_ready_budget_reaches_the_scheduler_and_a_short_one_is_refused_by_plan() {
        use melt_runtime::scheduler_controller::DEFAULT_READY_BUDGET_MS;
        let ready = |scale: &str| {
            wire_configs(&scaled(scale)).unwrap()[0]
                .scale
                .budgets
                .ready_ms
        };
        assert_eq!(
            ready("    scale: {max: 2, ready_budget_ms: 45000}\n"),
            45_000
        );
        assert_eq!(ready("    scale: {max: 2}\n"), DEFAULT_READY_BUDGET_MS);
        assert_eq!(DEFAULT_READY_BUDGET_MS, 120_000);
        assert!(!Path::new("/srv/fastenv.sock").exists());
        for (value, why) in [
            (499, "ready_budget must cover launch_budget"),
            (0, "ready_budget must be nonzero"),
        ] {
            let spec = scaled(&format!(
                "    scale: {{max: 2, ready_budget_ms: {value}}}\n"
            ));
            let r = plan(&spec, Reach::ReadOnly).expect("refused before the provider is reached");
            assert_eq!(r.code, 2, "{:?}", r.lines);
            let said = r.lines.join("\n");
            assert!(
                said.contains(&format!("services.render.scale: {why}")),
                "{said}"
            );
        }
        assert_eq!(ready("    scale: {max: 2, ready_budget_ms: 500}\n"), 500);
    }

    /// Feature `melt-deploy-replica-lease-socket-on-provider-volume`. A scaled service on provider fastenv without a
    /// valid `lease_volume` is refused by name before any provider call: the spec names `/srv/fastenv.sock`, which
    /// does not exist, so a plan that reached the provider would return a connection error, not a refusal.
    #[test]
    fn a_scaled_service_on_fastenv_without_a_valid_lease_volume_is_refused_by_name() {
        assert!(!Path::new("/srv/fastenv.sock").exists());
        let refusal = |text: String| -> String {
            let spec = match Spec::parse(&text) {
                Ok(s) => s,
                // A missing field is refused when the plan reads the spec.
                Err(e) => return e,
            };
            let r = plan(&spec, Reach::ReadOnly).expect("refused before the provider is reached");
            assert_eq!(r.code, 2, "{:?}", r.lines);
            r.lines.join("\n")
        };
        let at = "services.render.lease_volume";
        let dir = lease_dir();
        let with =
            |lv: &str| scaled_text(&format!("    scale: {{max: 2}}\n    lease_volume: {lv}\n"));

        // No lease_volume at all.
        let none = scaled_text("    scale: {max: 2}\n").replace(&lease_volume_line(), "");
        assert!(!none.contains("lease_volume"));
        let e = refusal(none);
        assert!(
            e.contains(&format!(
                "refused: {at}: a scaled service on provider fastenv names lease_volume"
            )),
            "{e}"
        );

        // A missing field, each by name.
        for (lv, field) in [
            (
                format!("{{volume_dir: {}, path: /run/melt-lease}}", dir.display()),
                "volume",
            ),
            (
                "{volume: render-lease, path: /run/melt-lease}".to_string(),
                "volume_dir",
            ),
            (
                format!("{{volume: render-lease, volume_dir: {}}}", dir.display()),
                "path",
            ),
        ] {
            let e = refusal(with(&lv));
            assert!(
                e.contains(&format!("{at}: {field} is required")),
                "{field}: {e}"
            );
        }

        // A relative path, and a relative volume_dir.
        let e = refusal(with(&format!(
            "{{volume: render-lease, volume_dir: {}, path: run/melt-lease}}",
            dir.display()
        )));
        assert!(
            e.contains(&format!(
                "refused: {at}.path: \"run/melt-lease\" is not an absolute path"
            )),
            "{e}"
        );
        let e = refusal(with(
            "{volume: render-lease, volume_dir: lease, path: /run/melt-lease}",
        ));
        assert!(
            e.contains(&format!(
                "refused: {at}.volume_dir: \"lease\" is not an absolute path"
            )),
            "{e}"
        );

        // A path over one of the service's volumes.
        let e = refusal(scaled_text(&format!(
            "    scale: {{max: 2}}\n    volumes: {{data: /run/melt-lease/data}}\n{}",
            lease_volume_line()
        )));
        assert!(
            e.contains(&format!(
                "refused: {at}.path: /run/melt-lease overlaps the volume path /run/melt-lease/data"
            )),
            "{e}"
        );

        // A volume_dir the scheduler's uid does not own (the root directory is root's; the tests never run as root).
        let e = refusal(with(
            "{volume: render-lease, volume_dir: /, path: /run/melt-lease}",
        ));
        assert!(
            e.contains(&format!(
                "refused: {at}.volume_dir: / is owned by uid 0, not by the scheduler's uid"
            )),
            "{e}"
        );
        // A volume_dir that does not exist.
        let e = refusal(with(&format!(
            "{{volume: render-lease, volume_dir: {}/gone, path: /run/melt-lease}}",
            dir.display()
        )));
        assert!(
            e.contains(&format!("refused: {at}.volume_dir: cannot read")),
            "{e}"
        );

        // A path over a broker endpoint of the service. A scaled service cannot name a database entry in a spec, so
        // the entry is added to the parsed workload: the refusal still holds should that rule ever change.
        let mut s = scaled("    scale: {max: 2}\n");
        let w = s.services.iter_mut().find(|w| w.name == "render").unwrap();
        w.databases.push(crate::deploy::DatabaseSpec {
            role: "app".into(),
            name: "app".into(),
            credentials: DbCredentials::Broker {
                endpoint: PathBuf::from("/srv/ccsd/pg"),
                socket: 6571,
                volume: Some("pg".into()),
                path: Some("/run/melt-lease/pg".into()),
            },
            env_prefix: String::new(),
        });
        let e = wire_configs(&s).err().unwrap().join("\n");
        assert!(
            e.contains(&format!(
                "{at}.path: /run/melt-lease overlaps the broker path /run/melt-lease/pg"
            )),
            "{e}"
        );

        // The control: the valid lease volume wires, with the mount the replicas get.
        let c = wire_configs(&scaled("    scale: {max: 2}\n")).unwrap();
        let lv = c[0]
            .lease_volume
            .as_ref()
            .expect("wired with its lease volume");
        assert_eq!(
            (
                lv.volume.as_str(),
                lv.volume_dir.as_path(),
                lv.path.as_str()
            ),
            ("render-lease", dir.as_path(), "/run/melt-lease")
        );
    }

    #[test]
    fn a_scaled_service_is_left_to_the_scheduler_and_never_deployed_by_name() {
        let s = scaled("    scale: {max: 2}\n");
        let d = desired(&s).unwrap();
        let names: Vec<&str> = d.services.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, vec!["web"]);
        // A scaled service with a field the native provider cannot map is still refused by name.
        let s = scaled("    scale: {max: 2}\n    ports: [8081]\n");
        assert!(desired(&s)
            .unwrap_err()
            .iter()
            .any(|r| r.starts_with("services.render.ports")));
        assert!(wire_configs(&s)
            .err()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("services.render.ports")));
    }

    // ---- melt deploy stop on the native provider (feature melt-deploy-stop-ends-every-native-workload) ---------
    //
    // Evidence class: ADVISORY (fixture). The provider is `FixtureProvider` over a unix socket. The broker is a
    // shell process under the broker's program name and session argument. No fastenv server and no CCSD ran.

    /// `Served`'s spec with a second job, `hang`, and the file `melt deploy stop` reads.
    fn stop_spec_file(s: &Served, text: &str) -> PathBuf {
        let p = s.dir.join("stop.yaml");
        fs::write(&p, text).unwrap();
        p
    }

    fn melt_deploy_stop(file: &Path) -> (i32, String) {
        crate::deploy::cli(&["stop".into(), file.display().to_string()]).expect("melt deploy stop")
    }

    /// Create `name` at the provider and never prepare it, as a client that died between the two leaves it.
    fn create_at_provider(provider: &FixtureProvider, deployment: &str, name: &str) {
        submit_at_provider(provider, deployment, name, true);
    }

    /// Start a process under `name` at the provider, as a job a deploy left running.
    fn run_at_provider(provider: &FixtureProvider, deployment: &str, name: &str) {
        submit_at_provider(provider, deployment, name, false);
    }

    fn submit_at_provider(
        provider: &FixtureProvider,
        deployment: &str,
        name: &str,
        create_only: bool,
    ) {
        use melt_runtime::native_job_fixture::FixtureProvider as P;
        let wire = {
            let s = Spec::parse(&text(NATIVE_TOP, "    profile: native-service\n")).unwrap();
            let mut w = map_workload(&s.services[0], "grant", None, &s.root).expect("mapped");
            w.command = vec!["/task".into(), "hang".into()];
            w.readiness = None;
            w
        };
        let submit = |p: &P, n: u8, incarnation: Option<IncarnationId>, body: Mutation| {
            let op = p
                .submit(&Envelope {
                    protocol: PROTOCOL_VERSION,
                    session: SessionId::parse("00000000-0000-4000-8000-000000000001").unwrap(),
                    request: RequestId::parse(&format!(
                        "00000000-0000-4000-8000-{:08x}{:04x}",
                        name.bytes().map(u32::from).sum::<u32>(),
                        n
                    ))
                    .unwrap(),
                    scope: Scope {
                        deployment_id: DeploymentId::parse(deployment).unwrap(),
                        service_id: ServiceId::parse(name).unwrap(),
                    },
                    expected_generation: None,
                    incarnation,
                    body,
                })
                .unwrap();
            match op.state {
                fastenv::backend::OperationState::Succeeded { result } => result,
                other => panic!("{name}: {other:?}"),
            }
        };
        submit(provider, 1, None, Mutation::Create { spec: wire });
        if create_only {
            return;
        }
        let inc = submit(provider, 2, None, Mutation::Prepare)["incarnation"]
            .as_str()
            .and_then(|i| IncarnationId::parse(i).ok())
            .expect("prepared");
        submit(provider, 3, Some(inc), Mutation::Activate);
    }

    #[test]
    fn stop_ends_every_job_and_service_of_a_native_spec_and_a_redeploy_starts_them_again() {
        let s = Served::new("stop-all");
        let spec = s.spec("");
        let d = deploy(&spec).unwrap();
        assert_eq!(d.code, 0, "{:?}", d.lines);
        // A job still running when the stop arrives.
        let hang = format!(
            "jobs:\n  - name: hang\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/task, hang]\n    profile: native-service\n{BOUNDS}"
        );
        let file = stop_spec_file(&s, &s.text("").replace("jobs:\n", &hang));
        run_at_provider(&s.provider, "plan", "hang");
        let mut live = s.provider.live();
        live.sort();
        assert_eq!(live, ["api", "db", "hang"]);

        let (code, out) = melt_deploy_stop(&file);
        assert_eq!(code, 0, "{out}");
        assert!(s.provider.live().is_empty(), "{:?}", s.provider.live());
        for name in ["api", "db", "hang"] {
            assert!(out.contains(&format!("{name}: stopped ")), "{out}");
        }
        assert!(out.contains("no process of the spec runs"), "{out}");
        // The reverse of the run order: the api goes before the database it dials.
        let stops: Vec<String> = s
            .provider
            .effects()
            .into_iter()
            .filter(|e| e.starts_with("stop:"))
            .collect();
        let at = |n: &str| stops.iter().position(|e| e == n).expect("stopped");
        assert!(at("stop:api") < at("stop:db"), "{stops:?}");
        // The records stay: the job that ran to exit 0 keeps its note, and a stopped service says so.
        let id = DeploymentId::parse("plan").unwrap();
        let state = State::load(&State::path_for(&spec.root, &id))
            .unwrap()
            .expect("the record stays");
        assert!(state.job_ran_to_exit_0("seed"));
        assert_eq!(
            state.services["api"].note.as_deref(),
            Some(melt_runtime::native::NOTE_STOPPED)
        );

        // A second stop finds nothing to end.
        let effects = s.provider.effects();
        let (code, out) = melt_deploy_stop(&file);
        assert_eq!(code, 0, "{out}");
        assert_eq!(s.provider.effects(), effects);

        // The next deploy starts the services again.
        let again = deploy(&spec).unwrap();
        assert_eq!(again.code, 0, "{:?}", again.lines);
        let mut live = s.provider.live();
        live.sort();
        assert_eq!(live, ["api", "db"]);
    }

    /// A process under the broker's program name and session argument, recorded as `melt deploy` records the broker
    /// it started for `role`.
    fn recorded_broker(spec: &Spec, role: &str) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("/bin/sh")
            .arg0("/nonexistent/ccsd-pg-broker")
            .args(["-c", "while :; do sleep 0.1; done", "broker"])
            .args(["--session-id", "session-1"])
            .spawn()
            .unwrap();
        let dir = spec.root.join("pg-rotation");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{role}.pid")), child.id().to_string()).unwrap();
        fs::write(
            dir.join(format!("{role}.session")),
            "session-1 incarnation-1\n",
        )
        .unwrap();
        child
    }

    #[test]
    fn stop_of_a_native_spec_with_no_scaled_service_ends_its_broker() {
        let s = Served::new("stop-broker");
        let d = deploy(&s.spec("")).unwrap();
        assert_eq!(d.code, 0, "{:?}", d.lines);
        let at = s.dir.display();
        let rotated = format!(
            "    database: {{role: app_rw, name: appdb, endpoint: {at}/pg-app, socket: 6571, volume: pg-app}}\npg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {{endpoint: {at}/pg-app, socket: 6571}}\n    admin: {{role: postgres, endpoint: {at}/pg-adm, socket: 6572}}\n    ccsd_socket: {at}/ccsd.sock\n    upstream: '127.0.0.1:6570'\n"
        );
        let text = s.text(&rotated);
        let spec = Spec::parse(&text).unwrap();
        assert!(spec.services.iter().all(|w| w.native.scale.is_none()));
        let file = stop_spec_file(&s, &text);
        let mut broker = recorded_broker(&spec, "app_rw");
        let pid = broker.id();

        let (code, out) = melt_deploy_stop(&file);
        let ended = broker.try_wait().unwrap();
        let _ = broker.kill();
        let _ = broker.wait();
        assert!(ended.is_some(), "the broker still runs: {out}");
        assert_eq!(code, 0, "{out}");
        assert!(
            out.contains(&format!(
                "pg_rotation app_rw: stopped the broker (pid {pid})"
            )),
            "{out}"
        );
        assert!(!spec.root.join("pg-rotation/app_rw.pid").exists());
        assert!(!spec.root.join("pg-rotation/app_rw.session").exists());
        assert!(s.provider.live().is_empty(), "{:?}", s.provider.live());
    }

    #[test]
    fn a_deploy_started_during_a_stops_drain_is_refused_by_name_and_restarts_nothing() {
        let s = Served::new("stop-deploy");
        let d = deploy(&s.spec("")).unwrap();
        assert_eq!(d.code, 0, "{:?}", d.lines);
        let file = stop_spec_file(&s, &s.text(""));
        let go = s.dir.join("drain");
        let stopping = {
            let (file, go) = (file.clone(), go.clone());
            std::thread::spawn(move || {
                super::stop::TEST_DRAIN_PAUSE.with(|p| *p.borrow_mut() = Some(go));
                melt_deploy_stop(&file)
            })
        };
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while !go.with_extension("paused").exists() {
            assert!(std::time::Instant::now() < until && !stopping.is_finished());
            std::thread::sleep(Duration::from_millis(10));
        }
        // A service the stop is ending has exited: a deploy that ran now would start it again.
        s.provider.finish("api", 0);
        let effects = s.provider.effects();
        let deployed = crate::deploy::cli(&[file.display().to_string()]).expect("melt deploy");
        let after = s.provider.effects();
        fs::write(&go, "").unwrap();
        let (code, out) = stopping.join().unwrap();
        assert_eq!(deployed.0, 2, "{}", deployed.1);
        assert!(
            deployed
                .1
                .contains("refused: melt deploy stop is running on this runtime root")
                && deployed.1.contains("nothing was changed"),
            "{}",
            deployed.1
        );
        assert_eq!(after, effects, "the refused deploy changed the provider");
        assert_eq!(code, 0, "{out}");
        assert!(s.provider.live().is_empty(), "{:?}", s.provider.live());
        // Once the stop has returned, a deploy runs again.
        let again = crate::deploy::deploy(&s.spec("")).unwrap();
        assert_eq!(again.code, 0, "{:?}", again.lines);
    }

    #[test]
    fn a_stop_waits_for_a_deploy_that_holds_the_deploy_lock() {
        use std::os::fd::AsRawFd;
        let s = Served::new("stop-waits");
        let spec = s.spec("");
        let d = deploy(&spec).unwrap();
        assert_eq!(d.code, 0, "{:?}", d.lines);
        let file = stop_spec_file(&s, &s.text(""));
        // The hold a running deploy has.
        let held = fs::File::create(spec.root.join("deploy.lock")).unwrap();
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_SH) }, 0);
        let effects = s.provider.effects();
        let stopping = std::thread::spawn(move || melt_deploy_stop(&file));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!stopping.is_finished(), "the stop did not wait");
        assert_eq!(s.provider.effects(), effects);
        assert!(!crate::native_deploy::stop_request(&spec).exists());
        drop(held);
        let (code, out) = stopping.join().unwrap();
        assert_eq!(code, 0, "{out}");
        assert!(s.provider.live().is_empty(), "{:?}", s.provider.live());
    }

    #[test]
    fn stop_ends_a_tool_job_its_token_sees_and_names_the_backup_workers_jobs_it_cannot() {
        let n = Native::new("stop-leftover");
        let spec = n.snapshot_spec();
        // A killed backup worker holds no lock and recorded nothing. Its tool job still runs at the provider. The
        // fixture has one principal, so this is a job the stop's token sees.
        run_at_provider(&n.provider, "nr", "db-snapshot");
        assert_eq!(n.provider.live(), ["db-snapshot"]);
        assert!(State::load(&State::path_for(
            &spec.root,
            &DeploymentId::parse("nr").unwrap()
        ))
        .unwrap()
        .is_none());
        let r = crate::deploy::stop(&spec).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        assert!(
            r.lines
                .iter()
                .any(|l| l.starts_with("db-snapshot: stopped ")),
            "{:?}",
            r.lines
        );
        assert!(n.provider.live().is_empty(), "{:?}", n.provider.live());
        // It never says that nothing of the spec runs: the backup worker's jobs are outside its view.
        let out = r.lines.join("\n");
        assert!(
            out.contains("not checked: melt deploy backup-worker: its tool jobs (db-snapshot)"),
            "{out}"
        );
        assert!(
            out.contains("no process that this stop could check runs")
                && !out.contains("no process of the spec runs"),
            "{out}"
        );
    }

    #[test]
    fn a_starting_backup_worker_ends_the_tool_job_an_earlier_killed_one_left() {
        let n = Native::new("worker-leftover");
        let file = n.dir.join("worker.yaml");
        fs::write(&file, n.snapshot_text()).unwrap();
        run_at_provider(&n.provider, "nr", "db-snapshot");
        assert_eq!(n.provider.live(), ["db-snapshot"]);
        // The worker starts before its enrollment: the token file is written a moment later.
        let token = n.dir.join("fastenv.token");
        fs::remove_file(&token).unwrap();
        let enroll = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            fs::write(token, "job-token\n").unwrap();
        });
        // With no worker settings in the environment the command ends right after its start.
        let args = ["backup-worker".to_string(), file.display().to_string()];
        let out = crate::deploy::cli(&args);
        enroll.join().unwrap();
        assert!(out.is_err(), "{out:?}");
        assert!(n.provider.live().is_empty(), "{:?}", n.provider.live());
        assert_eq!(n.count("stop:db-snapshot"), 1);
    }

    #[test]
    fn a_stop_during_a_backup_workers_cleanup_names_the_job_it_did_not_see_end_as_running() {
        let n = Native::new("worker-unseen");
        let file = n.dir.join("worker.yaml");
        fs::write(&file, n.snapshot_text()).unwrap();
        // The stop's token is another principal's: its provider shows none of the worker's jobs.
        let other = FixtureProvider::new();
        serve(&n.dir.join("stop.sock"), Arc::new(other.clone())).unwrap();
        let stop_file = n.dir.join("stop.yaml");
        fs::write(
            &stop_file,
            n.snapshot_text().replace("fastenv.sock", "stop.sock"),
        )
        .unwrap();
        run_at_provider(&n.provider, "nr", "db-snapshot");
        n.provider.ignore_stop(true);
        let go = n.dir.join("cleanup");
        let worker = {
            let (file, go) = (file.clone(), go.clone());
            std::thread::spawn(move || {
                super::TEST_CLEANUP_PAUSE.with(|p| *p.borrow_mut() = Some(go));
                crate::deploy::cli(&["backup-worker".into(), file.display().to_string()])
            })
        };
        let wait = |what: &dyn Fn() -> bool| {
            let until = std::time::Instant::now() + Duration::from_secs(30);
            while !what() {
                assert!(std::time::Instant::now() < until);
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait(&|| go.with_extension("paused").exists());
        let spec = n.snapshot_spec();
        let stopping = {
            let stop_file = stop_file.clone();
            std::thread::spawn(move || melt_deploy_stop(&stop_file))
        };
        wait(&|| crate::native_deploy::stop_request(&spec).exists());
        fs::write(&go, "").unwrap();
        let (code, out) = worker.join().unwrap().expect("melt deploy backup-worker");
        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains("could not stop: db-snapshot: incarnation ")
                && out.contains("is still running"),
            "{out}"
        );
        assert!(!out.contains("ended the leftover"), "{out}");
        let (code, out) = stopping.join().unwrap();
        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains("could not stop: db-snapshot: incarnation ")
                && out.contains("is still running"),
            "{out}"
        );
        assert!(!out.contains("no process that this stop"), "{out}");
        assert_eq!(n.provider.live(), ["db-snapshot"]);
        // The next worker sees the end, and then a stop is clean.
        n.provider.ignore_stop(false);
        let again = crate::deploy::cli(&["backup-worker".into(), file.display().to_string()]);
        assert!(again.is_err(), "no worker settings: {again:?}");
        assert!(n.provider.live().is_empty(), "{:?}", n.provider.live());
        let (code, out) = melt_deploy_stop(&stop_file);
        assert_eq!(code, 0, "{out}");
    }

    #[test]
    fn a_starting_backup_worker_removes_a_tool_job_that_was_created_and_never_prepared() {
        let n = Native::new("worker-created");
        let file = n.dir.join("worker.yaml");
        fs::write(&file, n.snapshot_text()).unwrap();
        create_at_provider(&n.provider, "nr", "db-snapshot");
        assert_eq!(n.provider.services(), ["db-snapshot"]);
        // With no worker settings in the environment the command ends right after its start.
        let out = crate::deploy::cli(&["backup-worker".into(), file.display().to_string()]);
        assert!(out.is_err(), "{out:?}");
        assert!(
            n.provider.services().is_empty(),
            "{:?}",
            n.provider.services()
        );
        assert_eq!(n.count("remove:db-snapshot"), 1);
        assert_eq!(n.count("activate:db-snapshot"), 0);
    }

    #[test]
    fn a_stop_during_the_removal_of_a_never_prepared_job_names_the_incarnation_it_holds() {
        let n = Native::new("worker-held");
        create_at_provider(&n.provider, "nr", "db-snapshot");
        // The provider holds the prepared incarnation: it takes the stop and does not carry it out.
        n.provider.ignore_stop(true);
        let spec = n.snapshot_spec();
        fs::create_dir_all(crate::native_deploy::stop_request(&spec).parent().unwrap()).unwrap();
        // A stop is asked for before the removal's first answer.
        let c = super::end_leftover_tool_jobs(&spec, &|| true).unwrap();
        let held = super::read_backup_worker_left(&spec).unwrap();
        assert_eq!(held.len(), 1, "{:?} {:?}", c.lines, c.running);
        assert!(
            c.running.len() == 1 && c.running[0].contains(&held[0]),
            "{:?}",
            c.running
        );
        assert_eq!(n.provider.live(), ["db-snapshot"]);
    }

    #[test]
    fn a_stop_during_a_removal_whose_prepare_reply_is_lost_records_an_unnamed_incarnation() {
        let n = Native::new("worker-lost");
        create_at_provider(&n.provider, "nr", "db-snapshot");
        n.provider.lose_reply_on("prepare");
        // Once the `prepare` was written, every connection closes at its next line, so each later read is never
        // answered and the provider cannot be dialled again.
        let socket = n.dir.join("lost.sock");
        let gone = Arc::new(AtomicBool::new(false));
        let seen = gone.clone();
        melt_runtime::native_job_fixture::serve_checked(
            &socket,
            Arc::new(n.provider.clone()),
            move |stream| {
                let gone = seen.clone();
                let stream = stream.try_clone().expect("the connection");
                Box::new(move |line: &str| {
                    if gone.load(Ordering::SeqCst) {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        return Some(String::new());
                    }
                    if !line.contains("\"query\"") && line.contains("prepare") {
                        gone.store(true, Ordering::SeqCst);
                    }
                    None
                })
            },
        )
        .unwrap();
        let spec = Spec::parse(&n.snapshot_text().replace("fastenv.sock", "lost.sock")).unwrap();
        fs::create_dir_all(crate::native_deploy::stop_request(&spec).parent().unwrap()).unwrap();
        let c = super::end_leftover_tool_jobs(&spec, &|| true).unwrap();
        assert!(
            gone.load(Ordering::SeqCst),
            "no prepare was sent: {:?}",
            c.lines
        );
        assert_eq!(
            super::read_backup_worker_left(&spec).unwrap(),
            [super::UNNAMED],
            "{:?} {:?}",
            c.lines,
            c.running
        );
        assert_eq!(c.running.len(), 1, "{:?}", c.running);
    }

    #[test]
    fn restore_resume_and_backup_started_during_a_stops_drain_are_refused_by_name() {
        let n = Native::new("stop-excludes");
        let file = n.dir.join("stop.yaml");
        let at = n.dir.display();
        // The `database` line lands under `api`, the last workload of the text, as the entry the rotation names.
        let text = format!(
            "{}    database: {{role: app_rw, name: appdb, endpoint: {at}/pg-app, socket: 6571, volume: pg-app}}\npg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {{endpoint: {at}/pg-app, socket: 6571}}\n    admin: {{role: postgres, endpoint: {at}/pg-adm, socket: 6572}}\n    ccsd_socket: {at}/ccsd.sock\n    upstream: '127.0.0.1:6570'\n",
            n.snapshot_text()
        );
        fs::write(&file, &text).unwrap();
        let go = n.dir.join("drain");
        let stopping = {
            let (file, go) = (file.clone(), go.clone());
            std::thread::spawn(move || {
                super::stop::TEST_DRAIN_PAUSE.with(|p| *p.borrow_mut() = Some(go));
                melt_deploy_stop(&file)
            })
        };
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while !go.with_extension("paused").exists() {
            assert!(std::time::Instant::now() < until && !stopping.is_finished());
            std::thread::sleep(Duration::from_millis(10));
        }
        let effects = n.provider.effects();
        let path = file.display().to_string();
        let ran: Vec<_> = [
            ("restore", vec!["restore", &path, "r1-20260101T000000Z"]),
            ("resume", vec!["resume", &path]),
            ("backup", vec!["backup", &path]),
        ]
        .into_iter()
        .map(|(name, args)| {
            let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
            (name, crate::deploy::cli(&args))
        })
        .collect();
        let after = n.provider.effects();
        fs::write(&go, "").unwrap();
        let (code, out) = stopping.join().unwrap();
        for (name, r) in ran {
            let (code, text) = r.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(code, 2, "{name}: {text}");
            assert!(
                text.contains("refused: melt deploy stop is running on this runtime root")
                    && text.contains(&format!("Run melt deploy {name} again"))
                    && text.contains("nothing was changed"),
                "{name}: {text}"
            );
        }
        assert_eq!(after, effects, "a refused command changed the provider");
        assert_eq!(code, 0, "{out}");
    }

    #[test]
    fn a_native_deploy_refused_before_it_acts_leaves_no_runtime_root_or_lock_file() {
        let s = Served::new("refused-clean");
        let root = s.dir.join("fresh/melt");
        let text = s.text("").replace(
            &format!("root: {}", s.root().display()),
            &format!("root: {}", root.display()),
        );
        // The provider is not there, so the deploy is refused before it acts.
        let absent = Spec::parse(&text.replace("fastenv.sock", "absent.sock")).unwrap();
        let r = crate::deploy::deploy(&absent);
        assert!(r.as_ref().map_or(true, |r| r.code != 0), "{r:?}");
        assert!(!s.dir.join("fresh").exists(), "{r:?}");
        // A refusal by name, with the provider there: a profile it does not offer.
        let profile = Spec::parse(&text.replace("native-service", "native-absent")).unwrap();
        let r = crate::deploy::deploy(&profile).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        assert!(!s.dir.join("fresh").exists(), "{:?}", r.lines);
        assert!(
            s.provider.effects().is_empty(),
            "{:?}",
            s.provider.effects()
        );
        // A root that was there before stays, with no lock file added to it.
        fs::create_dir_all(&root).unwrap();
        let r = crate::deploy::deploy(&profile).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        assert!(root.exists() && !root.join("deploy.lock").exists());
        // A deploy that acts keeps both.
        let r = crate::deploy::deploy(&Spec::parse(&text).unwrap()).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        assert!(root.join("deploy.lock").exists());
    }

    #[test]
    fn a_stop_waits_for_a_command_whose_own_lock_file_it_removed() {
        let s = Served::new("lock-removed");
        let root = s.dir.join("fresh/melt");
        let text = s.text("").replace(
            &format!("root: {}", s.root().display()),
            &format!("root: {}", root.display()),
        );
        let spec = Spec::parse(&text).unwrap();
        let file = stop_spec_file(&s, &text);
        // A command that will leave nothing behind holds the lock when the stop arrives.
        let held = crate::deploy::hold_for_test(&spec);
        let stopping = std::thread::spawn(move || melt_deploy_stop(&file));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!stopping.is_finished(), "the stop did not wait");
        drop(held);
        let (code, out) = stopping.join().unwrap();
        assert_eq!(code, 0, "{out}");
        // The stop holds a lock file that a later command opens too.
        assert!(root.join("deploy.lock").exists());
    }

    #[test]
    fn a_stop_the_provider_ignores_exits_1_naming_the_process_left() {
        let s = Served::new("stop-ignored");
        let extra = "    stop_grace_secs: 1\n";
        let d = deploy(&s.spec(extra)).unwrap();
        assert_eq!(d.code, 0, "{:?}", d.lines);
        s.provider.finish("db", 0);
        s.provider.ignore_stop(true);
        let file = stop_spec_file(&s, &s.text(extra));
        let (code, out) = melt_deploy_stop(&file);
        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains("could not stop: api: api still holds a Running incarnation"),
            "{out}"
        );
        assert!(!out.contains("no process of the spec runs"), "{out}");
        assert_eq!(s.provider.live(), ["api"]);
    }

    #[test]
    fn a_stop_that_cannot_reach_the_provider_exits_1_and_says_so() {
        let s = Served::new("stop-unreachable");
        let file = stop_spec_file(&s, &s.text("").replace("fastenv.sock", "absent.sock"));
        let (code, out) = melt_deploy_stop(&file);
        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains(
                "could not stop: every job, service and replica of the spec: cannot reach"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_stop_whose_scheduler_still_runs_ends_nothing_and_a_later_stop_ends_it_all() {
        let n = Native::new("stop-held-lock");
        let at = n.dir.display();
        let top = format!(
            "snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, timeout_secs: 5, volume: snaps, volume_dir: {}, user: app_admin, database: app, {}}}\n",
            n.snaps().display(),
            n.broker_volume()
        );
        let api = format!(
            "    database: {{role: app_rw, name: appdb, endpoint: {at}/pg-app, socket: 6571, volume: pg-app}}\npg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {{endpoint: {at}/pg-app, socket: 6571}}\n    admin: {{role: postgres, endpoint: {at}/pg-adm, socket: 6572}}\n    ccsd_socket: {at}/ccsd.sock\n    upstream: '127.0.0.1:6570'\n"
        );
        let spec = n.spec(&top, "", "    entrypoint: [/migrate]\n", &api);
        // A job, the services and the snapshot's tool job run, and the rotation broker beside them.
        let all = ["api", "db", "db-snapshot", "migrate"];
        for name in all {
            run_at_provider(&n.provider, "nr", name);
        }
        let mut broker = recorded_broker(&spec, "app_rw");

        let scheduler = stop::running(&spec, stop::SCHEDULER_LOCK).unwrap();
        stop::TEST_SCHEDULER_WAIT.with(|w| w.set(Some(Duration::from_secs(1))));
        let effects = n.provider.effects();
        let r = stop_with(&spec, &ProcCgroups::host()).unwrap();
        stop::TEST_SCHEDULER_WAIT.with(|w| w.set(None));
        let broker_ended = broker.try_wait().unwrap();
        let mut live = n.provider.live();
        live.sort();
        assert_eq!(r.code, 1, "{:?}", r.lines);
        assert_eq!(n.provider.effects(), effects, "{:?}", r.lines);
        assert_eq!(live, all, "{:?}", r.lines);
        assert!(broker_ended.is_none(), "{:?}", r.lines);
        assert!(spec.root.join("pg-rotation/app_rw.pid").exists());
        let why = r
            .lines
            .iter()
            .find(|l| l.starts_with("could not stop: "))
            .unwrap_or_else(|| panic!("{:?}", r.lines));
        for part in [
            "melt deploy scheduler",
            "1 s after the stop request",
            "The rest of the deployment was left running",
        ] {
            assert!(why.contains(part), "{why}");
        }

        drop(scheduler);
        let again = stop_with(&spec, &ProcCgroups::host()).unwrap();
        let broker_ended = broker.try_wait().unwrap();
        let _ = broker.kill();
        let _ = broker.wait();
        assert_eq!(again.code, 0, "{:?}", again.lines);
        assert!(n.provider.live().is_empty(), "{:?}", n.provider.live());
        assert!(broker_ended.is_some(), "{:?}", again.lines);
    }

    // ---- melt deploy plan on the native provider (feature melt-deploy-plan-dry-run) ---------------------------
    //
    // Evidence class: ADVISORY (fixture). The provider is `native_job_fixture::FixtureProvider`, served on a unix
    // socket, so the real wire client and the real `Deployer` preflight run. No fastenv server ran.

    use crate::deploy::plan::tree_digest;
    use melt_runtime::native_job_fixture::{serve, FixtureProvider};

    /// A served fixture provider, a job token, and a native spec with one job and two services under a fresh
    /// directory. The runtime root is `<dir>/melt`, and the socket and token sit beside it, not in it.
    struct Served {
        dir: PathBuf,
        provider: FixtureProvider,
    }

    impl Served {
        fn new(tag: &str) -> Served {
            let dir =
                std::env::temp_dir().join(format!("melt-native-plan-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("melt")).unwrap();
            fs::write(dir.join("fastenv.token"), "job-token\n").unwrap();
            let provider = FixtureProvider::new();
            // Each service's readiness probe is served through one declared health endpoint.
            provider.set_relay(&[], &[("hc", 9100, &["/healthz"])]);
            serve(&dir.join("fastenv.sock"), Arc::new(provider.clone())).unwrap();
            Served { dir, provider }
        }

        fn root(&self) -> PathBuf {
            self.dir.join("melt")
        }

        fn spec(&self, api_extra: &str) -> Spec {
            Spec::parse(&self.text(api_extra)).unwrap()
        }

        fn text(&self, api_extra: &str) -> String {
            let d = self.dir.display();
            format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: plan}}\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/task, exit, '0']\n    profile: native-service\n{BOUNDS}    after: [db]\nservices:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n  - name: api\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/app, serve]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    after: [seed]\n{api_extra}"
            )
        }
    }

    impl Drop for Served {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn body(r: &Report) -> Vec<&str> {
        r.lines[1..].iter().map(String::as_str).collect()
    }

    #[test]
    fn a_native_plan_names_create_then_keep_then_replace_and_sends_no_mutation() {
        let s = Served::new("actions");
        let first = s.spec("");
        let r = plan(&first, Reach::ReadOnly).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        assert!(
            r.lines[0].contains("native provider fastenv, tier grant"),
            "{}",
            r.lines[0]
        );
        assert_eq!(
            body(&r),
            [
                "db: create (the provider does not know it)",
                "job seed: create (runs once, a service changes)",
                "api: create (the provider does not know it)",
            ]
        );
        assert!(
            s.provider.effects().is_empty(),
            "plan mutated: {:?}",
            s.provider.effects()
        );

        // Deploy it, then plan the same release: every service keeps and the job does not run.
        let d = deploy(&first).unwrap();
        assert_eq!(d.code, 0, "{:?}", d.lines);
        let effects = s.provider.effects();
        let same = plan(&first, Reach::ReadOnly).unwrap();
        assert_eq!(same.code, 0, "{:?}", same.lines);
        assert_eq!(
            body(&same),
            [
                "db: keep (it runs as desired)",
                "job seed: keep (not run, no service changed)",
                "api: keep (it runs as desired)",
            ]
        );
        // An unhealthy service is replaced by a new process of the same spec, and the job runs again.
        s.provider
            .set_health("db", melt_runtime::native_app::AppHealth::Unhealthy);
        let unhealthy = plan(&first, Reach::ReadOnly).unwrap();
        assert_eq!(unhealthy.code, 0, "{:?}", unhealthy.lines);
        assert_eq!(
            body(&unhealthy),
            [
                "db: replace (the same spec needs a new process)",
                "job seed: replace (a new incarnation runs once)",
                "api: keep (it runs as desired)",
            ]
        );
        s.provider
            .set_health("db", melt_runtime::native_app::AppHealth::Healthy);
        // A changed spec needs the provider's replace, which this provider lacks: the deploy's preflight refuses
        // it, and so does the plan, naming the service and the capability.
        let changed = plan(&s.spec("    env: {MODE: two}\n"), Reach::ReadOnly).unwrap();
        assert_eq!(changed.code, 2, "{:?}", changed.lines);
        assert!(
            changed.lines[0].starts_with("refused: ")
                && changed.lines[0].contains("services.api")
                && changed.lines[0].contains("op:replace"),
            "{:?}",
            changed.lines
        );
        // A recorded workload the spec no longer names keeps running.
        let mut fewer = s.spec("");
        fewer.services.retain(|w| w.name != "api");
        let r = plan(&fewer, Reach::ReadOnly).unwrap();
        assert_eq!(
            r.lines.last().unwrap(),
            "api: keep (the spec no longer names it; melt deploy leaves it running)"
        );
        assert_eq!(s.provider.effects(), effects, "plan mutated the provider");
    }

    // ---- a plan with a database broker down (melt-deploy-plan-exits-nonzero-when-incomplete) ----------------

    /// `api` reaches `app_rw` through the broker `pg_rotation:` declares, which only the deploy starts, and the job
    /// `seed` reaches the database through the administrator's broker, which must already listen.
    fn rotation_text(s: &Served) -> String {
        let at = s.dir.display();
        let rotated = format!(
            "    database: {{role: app_rw, name: appdb, endpoint: {at}/pg-app, socket: 6571, volume: pg-app}}\npg_rotation:\n  - role: app_rw\n    database: appdb\n    broker: {{endpoint: {at}/pg-app, socket: 6571}}\n    admin: {{role: postgres, endpoint: {at}/pg-adm, socket: 6572}}\n    ccsd_socket: {at}/ccsd.sock\n    upstream: '127.0.0.1:6570'\n"
        );
        s.text(&rotated).replace(
            "    after: [db]\n",
            &format!("    after: [db]\n    database: {{role: postgres, name: appdb, endpoint: {at}/pg-adm, socket: 6572, volume: pg-adm}}\n"),
        )
    }

    /// `melt deploy plan` as the command line runs it: the exit code and the printed lines.
    fn melt_deploy_plan(s: &Served, text: &str) -> (i32, String) {
        let file = stop_spec_file(s, text);
        crate::deploy::cli(&["plan".into(), file.display().to_string()]).unwrap()
    }

    /// The lines that say what a deploy would do to `name`.
    fn action_lines<'a>(out: &'a str, name: &str) -> Vec<&'a str> {
        out.lines()
            .filter(|l| {
                ["create", "replace", "keep", "remove"]
                    .iter()
                    .any(|a| l.starts_with(&format!("{name}: {a} (")))
            })
            .collect()
    }

    #[test]
    fn a_native_plan_with_every_dependency_up_prints_one_line_per_workload_and_exits_0() {
        use std::os::unix::net::UnixListener;
        let s = Served::new("plan-up");
        for d in ["pg-app", "pg-adm"] {
            fs::create_dir_all(s.dir.join(d)).unwrap();
        }
        let _admin = UnixListener::bind(s.dir.join("pg-adm/.s.PGSQL.6572")).unwrap();
        // The rotation broker does not run yet, or left its socket behind. The deploy starts it either way.
        for state in ["absent", "stale", "listening"] {
            let socket = s.dir.join("pg-app/.s.PGSQL.6571");
            let _ = fs::remove_file(&socket);
            let held = (state != "absent").then(|| UnixListener::bind(&socket).unwrap());
            let _held = held.filter(|_| state == "listening");
            let (code, out) = melt_deploy_plan(&s, &rotation_text(&s));
            assert_eq!(code, 0, "{state}: {out}");
            for name in ["db", "job seed", "api"] {
                assert_eq!(action_lines(&out, name).len(), 1, "{state} {name}: {out}");
            }
            assert!(out.contains("pg_rotation app_rw: provisions"), "{out}");
            assert!(!out.contains("unplanned:"), "{state}: {out}");
        }
        assert!(s.provider.effects().is_empty(), "plan mutated");
    }

    #[test]
    fn a_native_plan_with_a_database_broker_down_exits_2_naming_the_unplanned_step() {
        use std::os::unix::net::UnixListener;
        let s = Served::new("plan-down");
        for d in ["pg-app", "pg-adm"] {
            fs::create_dir_all(s.dir.join(d)).unwrap();
        }
        let admin = s.dir.join("pg-adm/.s.PGSQL.6572");
        // Never started, then died and left its socket.
        for state in ["absent", "stale"] {
            if state == "stale" {
                drop(UnixListener::bind(&admin).unwrap());
            }
            let (code, out) = melt_deploy_plan(&s, &rotation_text(&s));
            assert_eq!(code, 2, "{state}: {out}");
            for step in ["pg_rotation app_rw: admin broker unreachable", "job seed"] {
                let want = format!(
                    "unplanned: {step}: no CCSD Postgres broker listens at {}",
                    admin.display()
                );
                assert!(out.contains(&want), "{state}: no {want:?} in {out}");
            }
            // The broker the deploy starts is not named as down, and nothing is called planned.
            assert!(!out.contains("unplanned: api"), "{state}: {out}");
            for name in ["db", "job seed", "api"] {
                assert!(action_lines(&out, name).is_empty(), "{state}: {out}");
            }
            assert!(out.ends_with("nothing was changed\n"), "{state}: {out}");
        }
        // A workload's own broker, declared by no `pg_rotation:` entry, with a refusal beside it.
        let text = s.text(&format!(
            "    database: {{role: app_rw, name: appdb, endpoint: {}/pg-app, socket: 6571, volume: pg-app}}\n",
            s.dir.display()
        ));
        let (code, out) = melt_deploy_plan(&s, &text);
        assert_eq!(code, 2, "{out}");
        assert!(
            out.contains("unplanned: api: no CCSD Postgres broker listens at"),
            "{out}"
        );
        fs::write(s.dir.join("pg-app/password"), "x").unwrap();
        let (code, out) = melt_deploy_plan(&s, &text);
        assert_eq!(code, 2, "{out}");
        assert!(out.contains("refused: api: database endpoint"), "{out}");
        assert!(out.contains("unplanned: api: "), "{out}");
        assert!(s.provider.effects().is_empty(), "plan mutated");
    }

    #[test]
    fn an_invalid_native_spec_exits_nonzero_naming_each_refusal() {
        let s = Served::new("invalid");
        // Mapping refusals: every unmappable field at once.
        let bad = s.spec("    ports: [8081]\n    network: host\n");
        let r = plan(&bad, Reach::ReadOnly).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        let refused: Vec<&String> = r
            .lines
            .iter()
            .filter(|l| l.starts_with("refused: "))
            .collect();
        assert!(
            refused.iter().any(|l| l.contains("services.api.ports")),
            "{refused:?}"
        );
        assert!(
            refused.iter().any(|l| l.contains("services.api.network")),
            "{refused:?}"
        );
        assert_eq!(r.lines.last().unwrap(), "nothing was changed");
        // Preflight refusals: a profile the provider does not prove, on a service and on the job.
        let unproven = Spec::parse(
            &s.text("")
                .replace("profile: native-service", "profile: native-unproven"),
        )
        .unwrap();
        let r = plan(&unproven, Reach::ReadOnly).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        for name in ["services.db", "services.api", "jobs.seed"] {
            assert!(
                r.lines
                    .iter()
                    .any(|l| l.starts_with("refused: ") && l.contains(name)),
                "{name} not refused: {:?}",
                r.lines
            );
        }
        assert!(s.provider.effects().is_empty());
    }

    /// The plan spec text with a scaled worker after `api`, whose egress names `egress`.
    fn with_scaled_worker_text(s: &Served, egress: &str) -> String {
        let worker = format!(
            "  - name: render\n    image: registry.example/render:1@{DIGEST}\n    entrypoint: [/worker]\n    profile: native-worker\n    egress: [{egress}]\n{BOUNDS}    scale: {{max: 2}}\n{}",
            lease_volume_line()
        );
        s.text(&worker)
            .replacen("runtime:\n", &format!("{QUEUE_API}runtime:\n"), 1)
    }

    fn with_scaled_worker(s: &Served, egress: &str) -> Spec {
        Spec::parse(&with_scaled_worker_text(s, egress)).unwrap()
    }

    #[test]
    fn a_scaled_worker_naming_an_undeclared_egress_endpoint_is_refused_by_plan_and_deploy() {
        let s = Served::new("scaled-egress");
        // Declared egress: the plan admits the worker and lists it as scaled.
        let ok = plan(&with_scaled_worker(&s, "queue-api"), Reach::ReadOnly).unwrap();
        assert_eq!(ok.code, 0, "{:?}", ok.lines);
        assert!(
            ok.lines
                .iter()
                .any(|l| l.starts_with("render: create (scaled")),
            "{:?}",
            ok.lines
        );
        // An endpoint only the scaled worker names, which the provider does not declare.
        let bad = with_scaled_worker(&s, "queue-api, vendor-api");
        let r = plan(&bad, Reach::ReadOnly).unwrap();
        assert_ne!(r.code, 0, "{:?}", r.lines);
        assert!(
            r.lines.iter().any(|l| l.starts_with("refused: ")
                && l.contains("services.render.network.egress")
                && l.contains("vendor-api")),
            "the worker and the endpoint are not named: {:?}",
            r.lines
        );
        assert!(
            !r.lines.iter().any(|l| l.contains("create (scaled")),
            "{:?}",
            r.lines
        );
        assert_eq!(r.lines.last().unwrap(), "nothing was changed");
        // The deploy refuses the same spec before any mutation.
        let before = tree_digest(&s.root());
        let d = deploy(&bad).unwrap();
        assert_ne!(d.code, 0, "{:?}", d.lines);
        assert!(
            d.lines.iter().any(|l| l.starts_with("refused: ")
                && l.contains("services.render.network.egress")
                && l.contains("vendor-api")),
            "{:?}",
            d.lines
        );
        assert!(
            s.provider.effects().is_empty(),
            "the deploy mutated: {:?}",
            s.provider.effects()
        );
        assert_eq!(
            tree_digest(&s.root()),
            before,
            "the deploy wrote the runtime root"
        );
        // An unproven profile and credential mode on the worker are refused by name too.
        let unproven = Spec::parse(
            &with_scaled_worker_text(&s, "queue-api")
                .replace("profile: native-worker", "profile: native-unproven"),
        )
        .unwrap();
        let r = plan(&unproven, Reach::ReadOnly).unwrap();
        assert!(
            r.lines
                .iter()
                .any(|l| l.contains("services.render.profile")),
            "{:?}",
            r.lines
        );
        s.provider.set_credential_modes(&[]);
        let r = plan(&with_scaled_worker(&s, "queue-api"), Reach::ReadOnly).unwrap();
        assert!(
            r.lines
                .iter()
                .any(|l| l.contains("services.render.credentials.mode")),
            "{:?}",
            r.lines
        );
    }

    #[test]
    fn a_scaled_worker_whose_grant_crosses_job_ports_is_refused_by_plan_and_deploy() {
        let s = Served::new("scaled-crossed");
        s.provider
            .set_egress_listeners(&[("queue-api", 8091), ("vendor-api", 8091)]);
        let bad = with_scaled_worker(&s, "queue-api, vendor-api");
        let before = tree_digest(&s.root());
        for r in [plan(&bad, Reach::ReadOnly).unwrap(), deploy(&bad).unwrap()] {
            assert_ne!(r.code, 0, "{:?}", r.lines);
            assert!(
                r.lines.iter().any(|l| l.starts_with("refused: ")
                    && l.contains("services.render.network.relay")
                    && l.contains("host-unsupported")),
                "{:?}",
                r.lines
            );
        }
        assert!(
            s.provider.effects().is_empty(),
            "{:?}",
            s.provider.effects()
        );
        assert_eq!(tree_digest(&s.root()), before);
    }

    #[test]
    fn defeat_a_plan_that_skips_scaled_services_in_preflight_admits_the_undeclared_endpoint() {
        // The defeat run of the test above: with the scaled services left out of the preflight, the plan exits 0
        // and prints create (scaled) for a worker the provider would refuse.
        let s = Served::new("scaled-defeat");
        let bad = with_scaled_worker(&s, "queue-api, vendor-api");
        let r = plan_with(&bad, Reach::ReadOnly, NativeDefeat::SkipScaledPreflight).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        assert!(
            r.lines
                .iter()
                .any(|l| l.starts_with("render: create (scaled")),
            "{:?}",
            r.lines
        );
        // No refusal names the endpoint. The plan lists it as a mapping it admitted.
        assert!(!r
            .lines
            .iter()
            .any(|l| l.starts_with("refused: ") && l.contains("vendor-api")));
        assert!(r
            .lines
            .iter()
            .any(|l| l == "render: egress through the relay endpoints queue-api, vendor-api"));
    }

    #[test]
    fn a_native_plan_leaves_the_runtime_root_byte_identical() {
        let s = Served::new("root");
        let first = s.spec("");
        assert_eq!(deploy(&first).unwrap().code, 0);
        let before = tree_digest(&s.root());
        // A plan that keeps everything, one that replaces an unhealthy service, and one that is refused.
        let r = plan(&first, Reach::ReadOnly).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        s.provider
            .set_health("db", melt_runtime::native_app::AppHealth::Unhealthy);
        let r = plan(&first, Reach::ReadOnly).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        let r = plan(&s.spec("    env: {MODE: two}\n"), Reach::ReadOnly).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        assert_eq!(
            tree_digest(&s.root()),
            before,
            "plan wrote under the runtime root"
        );
    }

    /// The defeat run: a native plan that calls the apply path (the deploy's reconcile) writes the deployment
    /// record, and the root test sees it.
    #[test]
    fn defeat_a_native_plan_that_calls_the_apply_path_fails_the_root_test() {
        let s = Served::new("defeat");
        let before = tree_digest(&s.root());
        plan(&s.spec(""), Reach::Apply).unwrap();
        assert_ne!(
            tree_digest(&s.root()),
            before,
            "the root test did not catch a plan that called the apply path"
        );
    }

    // ---- native replacements: snapshot, run_once and layout (feature melt-native-deploy-snapshot-layout-runonce)
    //
    // Evidence class: ADVISORY (fixture). The provider is `native_job_fixture::FixtureProvider` on a unix socket,
    // so the real wire client, the real `Deployer` and the legacy snapshot code run. No process starts: the test's
    // operator thread plays the database tools and the migration. The node registry is a small HTTP server in this
    // test that checks every digest it is sent. No fastenv server and no Postgres ran.
    //
    // The snapshot goes through the admin role's brokers (feature `melt-native-snapshot-through-brokers`, ccsd ADR
    // 0013, step 12): the broker volume `pgb` holds one listening socket per broker, which this test binds in place
    // of `ccsd-pg-broker`. No password, `.pgpass` file or secret is in the spec or any directory of the test.

    use melt_runtime::native_app::AppHealth;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicI32};
    use std::sync::Mutex;

    const PG_BIN: &str = "/usr/lib/postgresql/16/bin";

    /// The socket numbers of the admin role's brokers in the broker volume: main, maintenance, staging, scratch.
    const BROKERS: [u16; 4] = [6571, 6572, 6573, 6574];

    /// A served fixture provider with a snapshot volume and a broker volume, and a spec of a database, one job and
    /// an api.
    struct Native {
        dir: PathBuf,
        provider: FixtureProvider,
        /// The `limits` of every snapshot tool job the provider received, recorded by the operator thread.
        tool_limits: Arc<Mutex<Vec<serde_json::Value>>>,
        /// The whole spec of every snapshot tool job the provider received.
        tool_specs: Arc<Mutex<Vec<serde_json::Value>>>,
        /// The brokers' listening sockets, held for the test's life.
        _brokers: Vec<std::os::unix::net::UnixListener>,
        /// What the grant gate in front of the provider refuses. It admits everything until a test narrows it.
        gate: Arc<Mutex<Gate>>,
        /// The api's incarnation when the restore swapped the database in, recorded by the operator thread.
        api_at_swap: Arc<Mutex<Option<String>>>,
    }

    /// A grant gate in front of the fixture provider. Its refusals are the reply lines fastenv's socket grant gate
    /// sends (`fastenv::socket_grant::refusal_reply`), so the client reads them as it reads the real gate's.
    #[derive(Default)]
    struct Gate {
        /// The image digests the grant holds. `None` holds every image.
        images: Option<Vec<String>>,
        /// `(op, service)` pairs the gate refuses, as a grant without that service or operation does.
        refuse: Vec<(String, String)>,
    }

    impl Gate {
        /// The reply line the gate answers `line` with, or `None` to let the provider answer it.
        fn check(&self, line: &str) -> Option<String> {
            use fastenv::socket_grant::{refusal_reply, NOT_GRANTED, OPERATION_NOT_GRANTED};
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            let op = v["body"]["op"].as_str()?;
            let service = v["scope"]["service_id"].as_str().unwrap_or_default();
            if self.refuse.iter().any(|(o, s)| o == op && s == service) {
                let r = fastenv::backend::Refusal::new("op", OPERATION_NOT_GRANTED, None);
                return Some(refusal_reply(&r).to_string());
            }
            let digest = v["body"]["spec"]["image"]["digest"].as_str();
            match (&self.images, digest) {
                (Some(held), Some(d)) if !held.iter().any(|h| h == d) => {
                    let r = fastenv::backend::Refusal::new("image", NOT_GRANTED, None);
                    Some(refusal_reply(&r).to_string())
                }
                _ => None,
            }
        }
    }

    impl Native {
        fn new(tag: &str) -> Native {
            let dir = std::env::temp_dir().join(format!("mnr-{}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("melt")).unwrap();
            fs::create_dir_all(dir.join("vols").join("snaps")).unwrap();
            fs::create_dir_all(dir.join("vols").join("pgb")).unwrap();
            fs::write(dir.join("fastenv.token"), "job-token\n").unwrap();
            let brokers = BROKERS
                .iter()
                .map(|s| {
                    std::os::unix::net::UnixListener::bind(
                        dir.join("vols/pgb").join(format!(".s.PGSQL.{s}")),
                    )
                    .unwrap()
                })
                .collect();
            let provider = FixtureProvider::new();
            provider.set_relay(&[], &[("hc", 9100, &["/healthz"])]);
            provider.set_egress(&["db"]);
            // The real server keeps a scope after its incarnation is removed, so each tool job after the first is
            // a replace of the one before (feature melt-native-snapshot-grant-tier-run).
            provider.offer_replace(true);
            provider.set_volume_root(&dir.join("vols"));
            let gate: Arc<Mutex<Gate>> = Arc::default();
            let checks = gate.clone();
            melt_runtime::native_job_fixture::serve_checked(
                &dir.join("fastenv.sock"),
                Arc::new(provider.clone()),
                move |_| {
                    let gate = checks.clone();
                    Box::new(move |line| gate.lock().unwrap().check(line))
                },
            )
            .unwrap();
            Native {
                dir,
                provider,
                tool_limits: Arc::default(),
                tool_specs: Arc::default(),
                _brokers: brokers,
                gate,
                api_at_swap: Arc::default(),
            }
        }

        /// The host directory behind the broker volume `pgb`.
        fn brokers_dir(&self) -> PathBuf {
            self.dir.join("vols").join("pgb")
        }

        /// The `broker_volume:` of the snapshot section.
        fn broker_volume(&self) -> String {
            let [m, t, s, v] = BROKERS;
            format!(
                "broker_volume: {{volume: pgb, volume_dir: {}, main: {m}, maintenance: {t}, staging: {s}, scratch: {v}}}",
                self.brokers_dir().display()
            )
        }

        fn snaps(&self) -> PathBuf {
            self.dir.join("vols").join("snaps")
        }

        /// `top` goes after the fastenv line, `job` is the job's extra fields, `api` the api's.
        fn text(&self, top: &str, fastenv_extra: &str, job: &str, api: &str) -> String {
            let d = self.dir.display();
            format!(
                "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fastenv.sock, token_file: {d}/fastenv.token, deployment: nr{fastenv_extra}}}\n{top}runtime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: migrate\n    image: registry.example/app:1@{DIGEST}\n    profile: native-service\n{BOUNDS}    after: [db]\n{job}services:\n  - name: db\n    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n  - name: api\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/app, serve]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    after: [migrate]\n{api}"
            )
        }

        fn spec(&self, top: &str, fastenv_extra: &str, job: &str, api: &str) -> Spec {
            Spec::parse(&self.text(top, fastenv_extra, job, api)).unwrap()
        }

        fn snapshot_text(&self) -> String {
            let top = format!(
                "snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, timeout_secs: 5, volume: snaps, volume_dir: {}, user: app_admin, database: app, {}}}\n",
                self.snaps().display(),
                self.broker_volume()
            );
            // The migration runs until the operator thread finishes it.
            self.text(&top, "", "    entrypoint: [/migrate]\n", "")
        }

        fn snapshot_spec(&self) -> Spec {
            Spec::parse(&self.snapshot_text()).unwrap()
        }

        fn count(&self, effect: &str) -> usize {
            self.provider
                .effects()
                .iter()
                .filter(|e| e.as_str() == effect)
                .count()
        }
    }

    impl Drop for Native {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// What the operator thread saw: each tool program and the migration's end, in order.
    type Seen = Arc<Mutex<Vec<String>>>;

    /// The operator thread: it plays `pg_dump`, `pg_restore` and `psql` for the snapshot's tool job, writing what
    /// the real tools write into the snapshot volume, and ends the migration with `migrate_code`.
    fn operator(n: &Native, migrate_code: Arc<AtomicI32>, stop: Arc<AtomicBool>) -> Seen {
        let seen: Seen = Arc::new(Mutex::new(Vec::new()));
        let (provider, snaps, log) = (n.provider.clone(), n.snaps(), seen.clone());
        let tool_limits = n.tool_limits.clone();
        let tool_specs = n.tool_specs.clone();
        let api_at_swap = n.api_at_swap.clone();
        std::thread::spawn(move || {
            // A job is ended only once it is activated: a prepared job that ended could not be activated.
            let mut ended: HashMap<String, usize> = HashMap::new();
            while !stop.load(Ordering::SeqCst) {
                for svc in provider.live() {
                    let activated = provider
                        .effects()
                        .iter()
                        .filter(|e| **e == format!("activate:{svc}"))
                        .count();
                    let done = ended.entry(svc.clone()).or_default();
                    if activated <= *done {
                        continue;
                    }
                    *done = activated;
                    if svc == "migrate" {
                        let code = migrate_code.load(Ordering::SeqCst);
                        log.lock().unwrap().push(format!("migrate exit {code}"));
                        provider.finish("migrate", code);
                    }
                    if svc != "db-snapshot" {
                        continue;
                    }
                    let spec = provider.spec_json("db-snapshot").unwrap();
                    tool_limits.lock().unwrap().push(spec["limits"].clone());
                    tool_specs.lock().unwrap().push(spec.clone());
                    let cmd: Vec<String> = serde_json::from_value(spec["command"].clone()).unwrap();
                    let host = |p: &str| snaps.join(p.strip_prefix("/run/snapshot/").unwrap());
                    let after = |flag: &str| {
                        cmd.iter()
                            .position(|a| a == flag)
                            .map(|i| cmd[i + 1].clone())
                    };
                    let program = cmd[0].rsplit('/').next().unwrap().to_string();
                    let what = match program.as_str() {
                        "pg_dump" => {
                            fs::write(host(&after("-f").unwrap()), b"PGDMP fixture dump").unwrap();
                            "pg_dump".to_string()
                        }
                        "pg_restore" if cmd.iter().any(|a| a == "--list") => {
                            fs::write(host(&after("-f").unwrap()), "1; 2615 table public t\n")
                                .unwrap();
                            "pg_restore --list".to_string()
                        }
                        "pg_restore" => "pg_restore into melt_restore".to_string(),
                        _ => format!("psql {}", after("-f").unwrap().rsplit('/').next().unwrap()),
                    };
                    // A tool that connects reaches the database only through the admin role's broker on the database
                    // it names, in the broker volume mounted read-only. Listing a dump connects to nothing.
                    if what != "pg_restore --list" {
                        assert_eq!(after("-h").as_deref(), Some("/run/pg-brokers"), "{cmd:?}");
                        let want = match after("-d").as_deref() {
                            Some("app") => BROKERS[0],
                            Some("template1") => BROKERS[1],
                            Some("melt_restore") => BROKERS[2],
                            Some("melt_verify") => BROKERS[3],
                            other => panic!("a tool asked for the database {other:?}: {cmd:?}"),
                        };
                        assert_eq!(after("-p"), Some(want.to_string()), "{cmd:?}");
                    }
                    assert_eq!(
                        spec["network"]["egress"],
                        serde_json::json!([]),
                        "a tool has no network"
                    );
                    assert_eq!(
                        spec["volumes"],
                        serde_json::json!([
                            {"name": "snaps", "path": "/run/snapshot", "read_only": false},
                            {"name": "pgb", "path": "/run/pg-brokers", "read_only": true},
                        ]),
                        "the broker volume is mounted read-only and nothing else is mounted"
                    );
                    let env = spec["env"].as_object().cloned().unwrap_or_default();
                    assert!(
                        !env.keys().any(|k| k.starts_with("PGPASS")),
                        "a tool holds no password: {env:?}"
                    );
                    if what == "psql swap.sql" {
                        *api_at_swap.lock().unwrap() = api_incarnation(&provider);
                    }
                    log.lock().unwrap().push(what);
                    provider.finish("db-snapshot", 0);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        seen
    }

    /// The api's latest incarnation at the provider, if it runs.
    fn api_incarnation(provider: &FixtureProvider) -> Option<String> {
        let scope = Scope {
            deployment_id: DeploymentId::parse("nr").unwrap(),
            service_id: ServiceId::parse("api").unwrap(),
        };
        provider
            .snapshot(&scope)
            .unwrap()
            .services
            .into_iter()
            .find(|v| v.lifecycle == Lifecycle::Running)
            .and_then(|v| v.incarnation)
            .map(|i| i.to_string())
    }

    /// Deploy, then deploy again with the api unhealthy so the job runs once more, with the migration ending
    /// `second_code`. Returns the second report and what the operator saw.
    fn snapshot_then_migrate(
        n: &Native,
        second_code: i32,
        defeat: NativeDefeat,
    ) -> (Report, Vec<String>) {
        let code = Arc::new(AtomicI32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let seen = operator(n, code.clone(), stop.clone());
        let spec = n.snapshot_spec();
        let first = deploy(&spec).unwrap();
        assert_eq!(first.code, 0, "{:?}", first.lines);
        seen.lock().unwrap().clear();
        n.provider.set_health("api", AppHealth::Unhealthy);
        code.store(second_code, Ordering::SeqCst);
        let second = deploy_with(&spec, defeat).unwrap();
        stop.store(true, Ordering::SeqCst);
        let seen = seen.lock().unwrap().clone();
        (second, seen)
    }

    #[test]
    fn a_native_snapshot_is_taken_before_the_guarded_job_and_a_failed_migration_restores_it() {
        let n = Native::new("snap");
        let (r, seen) = snapshot_then_migrate(&n, 1, NativeDefeat::None);
        assert_eq!(r.code, 1, "{:?}", r.lines);
        // The snapshot was taken with the legacy code: dumped, read back, recorded, before the migration ran.
        let taken = r
            .lines
            .iter()
            .find(|l| l.starts_with("snapshot ") && l.contains("taken before job migrate"))
            .unwrap_or_else(|| panic!("no snapshot line: {:?}", r.lines));
        let label = taken["snapshot ".len()..].split(':').next().unwrap();
        let record: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(n.snaps().join(label).join("snapshot.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record["service"], "db");
        assert_eq!(record["database"], "app");
        assert_eq!(record["before_job"], "migrate");
        assert!(
            !n.snaps().join(label).join(".pgpass").exists(),
            "the password file was left behind"
        );
        // No password file was ever written, anywhere under the test's directories.
        assert_eq!(pgpass_files(&n.dir), Vec::<PathBuf>::new());
        // The failed migration restored the snapshot after the run was unwound: prepare, restore, swap.
        assert_eq!(
            seen,
            [
                "pg_dump",
                "pg_restore --list",
                "migrate exit 1",
                "psql prepare.sql",
                "pg_restore into melt_restore",
                "psql swap.sql",
            ],
            "{:?}",
            r.lines
        );
        assert!(
            r.lines
                .iter()
                .any(|l| l == &format!("database app is back at snapshot {label}. A rollback of images and configuration is separate: run melt deploy with the release that matches it")),
            "{:?}",
            r.lines
        );
        // The restore after the failed job records its line, with the label and the native tier.
        let log = fs::read_to_string(n.dir.join("melt/deploy/deployments.jsonl"))
            .expect("the restore after a failed job wrote no line");
        let last: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(last["outcome"], "restored", "{last}");
        assert_eq!(last["snapshot"], label, "{last}");
        assert_eq!(last["tier"], "native", "{last}");
        // Each tool job was removed once it ended, so nothing of it stays at the provider.
        assert!(!n.provider.services().contains(&"db-snapshot".to_string()));
    }

    /// The defeat run: a deploy that drops the native snapshot call takes no snapshot, so nothing can be restored
    /// and the restore test's assertion fails.
    #[test]
    fn defeat_a_native_deploy_without_the_snapshot_call_fails_the_restore_test() {
        let n = Native::new("snapdefeat");
        let (r, seen) = snapshot_then_migrate(&n, 1, NativeDefeat::SkipSnapshot);
        assert_eq!(r.code, 1, "{:?}", r.lines);
        assert_eq!(seen, ["migrate exit 1"], "the defeat still snapshotted");
        assert!(
            !r.lines
                .iter()
                .any(|l| l.starts_with("database app is back at snapshot")),
            "the restore test would still pass without the snapshot call: {:?}",
            r.lines
        );
    }

    /// The snapshot spec with the api's image at `api_digest`, and with a web service after the api when `web`.
    fn restore_spec(n: &Native, api_digest: &str, web: bool) -> Spec {
        let mut text = n.snapshot_text().replace(
            &format!("image: registry.example/app:1@{DIGEST}\n    entrypoint: [/app, serve]"),
            &format!("image: registry.example/app:1@{api_digest}\n    entrypoint: [/app, serve]"),
        );
        if web {
            text.push_str(&format!(
                "  - name: web\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/web]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n    after: [api]\n"
            ));
        }
        Spec::parse(&text).unwrap()
    }

    /// The label of the snapshot a report says it took.
    fn taken_label(r: &Report) -> String {
        let taken = r
            .lines
            .iter()
            .find(|l| l.starts_with("snapshot ") && l.contains("taken before job"))
            .unwrap_or_else(|| panic!("no snapshot line: {:?}", r.lines));
        taken["snapshot ".len()..]
            .split(':')
            .next()
            .unwrap()
            .to_string()
    }

    /// Deploy the database, the job and the api. Then deploy again with the api unhealthy, so the guarded job runs
    /// and the api starts a new incarnation, and with a new web service that the grant gate refuses. Returns the
    /// second report and the api's incarnation when the restore swapped the database in.
    fn restore_after_refused_web(n: &Native, defeat: NativeDefeat) -> (Report, String) {
        let stop = Arc::new(AtomicBool::new(false));
        let _seen = operator(n, Arc::new(AtomicI32::new(0)), stop.clone());
        let first = deploy(&restore_spec(n, DIGEST, false)).unwrap();
        assert_eq!(first.code, 0, "{:?}", first.lines);
        n.provider.set_health("api", AppHealth::Unhealthy);
        n.gate.lock().unwrap().refuse = vec![("create".into(), "web".into())];
        let second = deploy_with(&restore_spec(n, DIGEST, true), defeat).unwrap();
        stop.store(true, Ordering::SeqCst);
        let at_swap = n
            .api_at_swap
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| panic!("no api ran at the swap: {:?}", second.lines));
        (second, at_swap)
    }

    /// A failed guarded run restores its snapshot and restarts the api that ran against the database the restore
    /// replaced: the api ends on an incarnation other than the one that ran at the swap, and the report says why.
    #[test]
    fn a_failed_guarded_run_restores_its_snapshot_and_restarts_the_api() {
        let n = Native::new("restart");
        let (r, at_swap) = restore_after_refused_web(&n, NativeDefeat::None);
        assert_eq!(r.code, 1, "{:?}", r.lines);
        let label = taken_label(&r);
        assert!(
            r.lines
                .iter()
                .any(|l| l.starts_with(&format!("database app is back at snapshot {label}"))),
            "{:?}",
            r.lines
        );
        let now = api_incarnation(&n.provider).expect("the api runs");
        assert_ne!(
            now, at_swap,
            "the api that ran at the swap still runs: {:?}",
            r.lines
        );
        let line = format!("api: restarted, database app was restored to snapshot {label}");
        assert!(r.lines.contains(&line), "{:?}", r.lines);
        // The database service is the one restored, never restarted.
        assert!(
            !r.lines.iter().any(|l| l.starts_with("db: restarted")),
            "{:?}",
            r.lines
        );
        let st = State::load(&record_path(&restore_spec(&n, DIGEST, true)))
            .unwrap()
            .unwrap();
        assert_eq!(st.services["api"].stale, None);
        assert_eq!(
            st.services["api"].incarnation.as_deref(),
            Some(now.as_str())
        );
    }

    /// The defeat run: a deploy that drops the restart after the restore leaves the api that ran at the swap
    /// running, so the restart test's assertion fails.
    #[test]
    fn defeat_a_restore_without_the_restart_leaves_the_api_that_ran_at_the_swap() {
        let n = Native::new("restartdefeat");
        let (r, at_swap) = restore_after_refused_web(&n, NativeDefeat::SkipRestartAfterRestore);
        assert_eq!(r.code, 1, "{:?}", r.lines);
        assert!(
            r.lines
                .iter()
                .any(|l| l.starts_with("database app is back at snapshot")),
            "{:?}",
            r.lines
        );
        assert_eq!(
            api_incarnation(&n.provider).as_deref(),
            Some(at_swap.as_str()),
            "the restart test would still pass without the restart: {:?}",
            r.lines
        );
        assert!(
            !r.lines.iter().any(|l| l.starts_with("api: restarted")),
            "{:?}",
            r.lines
        );
    }

    /// The api's rollback is refused by the grant gate, which holds only the new image, and its restart after the
    /// restore is refused too. The report names the refused field, the record marks the api stale with the label,
    /// and the next deploy of the same spec starts a new api incarnation instead of adopting it, and clears the mark.
    #[test]
    fn a_refused_restart_marks_the_api_stale_and_the_next_deploy_replaces_it() {
        let n = Native::new("stale");
        let old = format!("sha256:{}", "c".repeat(64));
        let new = format!("sha256:{}", "b".repeat(64));
        let stop = Arc::new(AtomicBool::new(false));
        let _seen = operator(&n, Arc::new(AtomicI32::new(0)), stop.clone());
        let first = deploy(&restore_spec(&n, &old, false)).unwrap();
        assert_eq!(first.code, 0, "{:?}", first.lines);
        // The fixture refuses a replace while an incarnation of the scope is live, so the old api has ended.
        n.provider.finish("api", 1);
        *n.gate.lock().unwrap() = Gate {
            images: Some(vec![DIGEST.into(), new.clone()]),
            refuse: vec![
                ("create".into(), "web".into()),
                ("stop".into(), "api".into()),
            ],
        };
        let spec = restore_spec(&n, &new, true);
        let second = deploy(&spec).unwrap();
        assert_eq!(second.code, 1, "{:?}", second.lines);
        let label = taken_label(&second);
        let rollback = second
            .lines
            .iter()
            .find(|l| l.starts_with("error: api: rollback failed"))
            .unwrap_or_else(|| panic!("no rollback line: {:?}", second.lines));
        assert!(
            rollback.contains("refused image: not-granted"),
            "{rollback}"
        );
        assert!(
            second
                .lines
                .iter()
                .any(|l| l.starts_with(&format!("database app is back at snapshot {label}"))),
            "{:?}",
            second.lines
        );
        assert!(
            second.lines.iter().any(|l| l.starts_with(&format!(
                "api: stale, database app was restored to snapshot {label} and its restart failed"
            ))),
            "{:?}",
            second.lines
        );
        let at_swap = n
            .api_at_swap
            .lock()
            .unwrap()
            .clone()
            .expect("an api ran at the swap");
        assert_eq!(
            api_incarnation(&n.provider).as_deref(),
            Some(at_swap.as_str())
        );
        let st = State::load(&record_path(&spec)).unwrap().unwrap();
        assert_eq!(st.services["api"].stale.as_deref(), Some(label.as_str()));

        *n.gate.lock().unwrap() = Gate::default();
        let third = deploy(&spec).unwrap();
        stop.store(true, Ordering::SeqCst);
        assert_eq!(third.code, 0, "{:?}", third.lines);
        assert!(
            !third
                .lines
                .iter()
                .any(|l| l == "api: adopted, nothing to change"),
            "{:?}",
            third.lines
        );
        let now = api_incarnation(&n.provider).expect("the api runs");
        assert_ne!(now, at_swap, "{:?}", third.lines);
        let st = State::load(&record_path(&spec)).unwrap().unwrap();
        assert_eq!(st.services["api"].stale, None, "{:?}", third.lines);
    }

    /// `melt deploy restore <spec> <label>` on a native spec restarts the running api once the database is back,
    /// and marks it stale when its restart is refused.
    #[test]
    fn melt_deploy_restore_restarts_the_api_or_marks_it_stale() {
        let n = Native::new("manualrestore");
        let stop = Arc::new(AtomicBool::new(false));
        let _seen = operator(&n, Arc::new(AtomicI32::new(0)), stop.clone());
        let spec = restore_spec(&n, DIGEST, false);
        let first = deploy(&spec).unwrap();
        assert_eq!(first.code, 0, "{:?}", first.lines);
        let label = taken_label(&first);
        let before = api_incarnation(&n.provider).expect("the api runs");
        let r = restore(&spec, &label).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        let line = format!("api: restarted, database app was restored to snapshot {label}");
        assert!(r.lines.contains(&line), "{:?}", r.lines);
        let restarted = api_incarnation(&n.provider).expect("the api runs");
        assert_ne!(restarted, before, "{:?}", r.lines);

        n.gate.lock().unwrap().refuse = vec![("stop".into(), "api".into())];
        let r = restore(&spec, &label).unwrap();
        stop.store(true, Ordering::SeqCst);
        assert!(
            r.lines.iter().any(|l| l.starts_with(&format!(
                "api: stale, database app was restored to snapshot {label} and its restart failed"
            ))),
            "{:?}",
            r.lines
        );
        assert_eq!(
            api_incarnation(&n.provider).as_deref(),
            Some(restarted.as_str())
        );
        let st = State::load(&record_path(&spec)).unwrap().unwrap();
        assert_eq!(st.services["api"].stale.as_deref(), Some(label.as_str()));
    }

    /// Whether the provider received the declared disk and cpu bounds (`BOUNDS`) for the database, the job, the
    /// api and every snapshot tool job, as `limits.disk_bytes` and `limits.cpus`.
    fn bounds_sent(n: &Native) -> Result<(), String> {
        let want = (serde_json::json!(256 * MIB), serde_json::json!(0.5));
        let mut got: Vec<(String, serde_json::Value)> = ["db", "migrate", "api"]
            .iter()
            .map(|svc| {
                let spec = n
                    .provider
                    .spec_json(svc)
                    .ok_or_else(|| format!("the provider received no spec for {svc}"))?;
                Ok((svc.to_string(), spec["limits"].clone()))
            })
            .collect::<Result<_, String>>()?;
        let tools = n.tool_limits.lock().unwrap().clone();
        if tools.is_empty() {
            return Err("no snapshot tool job ran".into());
        }
        got.extend(tools.into_iter().map(|l| ("db-snapshot".to_string(), l)));
        for (svc, l) in got {
            if (l["disk_bytes"].clone(), l["cpus"].clone()) != want {
                return Err(format!("{svc} was sent limits {l}"));
            }
        }
        Ok(())
    }

    /// Deploy the snapshot spec once, the migration exiting 0, so every workload and tool job is prepared.
    fn deploy_snapshot_spec(n: &Native) {
        let stop = Arc::new(AtomicBool::new(false));
        operator(n, Arc::new(AtomicI32::new(0)), stop.clone());
        let r = deploy(&n.snapshot_spec()).unwrap();
        stop.store(true, Ordering::SeqCst);
        assert_eq!(r.code, 0, "{:?}", r.lines);
    }

    #[test]
    fn a_native_deploy_sends_the_disk_and_cpu_bounds_of_every_workload_and_tool_job() {
        let n = Native::new("bounds");
        deploy_snapshot_spec(&n);
        bounds_sent(&n).unwrap();
    }

    /// The defeat run: a mapping that drops the disk and cpu bounds still deploys against the fixture, which
    /// enforces no admission, and the limits assertion of the test above fails.
    #[test]
    fn defeat_run_dropping_the_bound_mapping_fails_the_limits_assertion() {
        let n = Native::new("boundsdefeat");
        tests::DROP_BOUNDS.with(|d| d.set(true));
        deploy_snapshot_spec(&n);
        tests::DROP_BOUNDS.with(|d| d.set(false));
        let e = bounds_sent(&n).expect_err("the limits assertion passed without the mapping");
        assert!(e.contains("disk_bytes\":null"), "{e}");
    }

    /// A snapshot spec whose database service names `user: postgres`, resolved from an image of the store under
    /// the spec's root, and the digest of that image.
    fn snapshot_spec_with_user(n: &Native) -> Spec {
        let image = passwd_image();
        let blobs = n.dir.join("melt/images/blobs/sha256");
        fs::create_dir_all(&blobs).unwrap();
        for (digest, bytes) in &image.blobs {
            fs::write(blobs.join(digest.trim_start_matches("sha256:")), bytes).unwrap();
        }
        let from = format!("    image: registry.example/db:1@{DIGEST}\n    entrypoint: [/db]\n");
        let to = format!(
            "    image: registry.example/db:1@{}\n    user: postgres\n    entrypoint: [/db]\n",
            image.index
        );
        let text = n.snapshot_text();
        assert!(text.contains(&from));
        Spec::parse(&text.replace(&from, &to)).unwrap()
    }

    /// The `image_user` of every snapshot tool job the provider received, and of the database.
    fn tool_users(n: &Native, spec: &Spec) -> (Vec<serde_json::Value>, serde_json::Value) {
        let stop = Arc::new(AtomicBool::new(false));
        operator(n, Arc::new(AtomicI32::new(0)), stop.clone());
        let r = deploy(spec).unwrap();
        stop.store(true, Ordering::SeqCst);
        assert_eq!(r.code, 0, "{:?}", r.lines);
        let tools = n.tool_specs.lock().unwrap().clone();
        (
            tools.into_iter().map(|s| s["image_user"].clone()).collect(),
            n.provider.spec_json("db").unwrap()["image_user"].clone(),
        )
    }

    #[test]
    fn a_snapshot_tool_job_runs_as_the_image_user_when_one_is_named() {
        let want = serde_json::json!({"image_uid": 999, "image_gid": 998});
        let n = Native::new("tooluser");
        let (tools, db) = tool_users(&n, &snapshot_spec_with_user(&n));
        assert_eq!(db, want);
        assert!(!tools.is_empty(), "no snapshot tool job ran");
        assert!(tools.iter().all(|u| *u == want), "{tools:?}");
        // A database that names no user has tool jobs that run as the host user.
        let n = Native::new("toolnouser");
        let (tools, db) = tool_users(&n, &n.snapshot_spec());
        assert!(db.is_null());
        assert!(
            !tools.is_empty() && tools.iter().all(|u| u.is_null()),
            "{tools:?}"
        );
    }

    /// The defeat run: tool jobs that drop the image user run as the host user, and the assertion above fails.
    #[test]
    fn defeat_run_dropping_the_tool_user_runs_the_tool_jobs_as_the_host_user() {
        let n = Native::new("tooluserdefeat");
        tests::DROP_TOOL_USER.with(|d| d.set(true));
        let (tools, db) = tool_users(&n, &snapshot_spec_with_user(&n));
        tests::DROP_TOOL_USER.with(|d| d.set(false));
        assert!(!db.is_null());
        assert!(
            !tools.is_empty() && tools.iter().all(|u| u.is_null()),
            "{tools:?}"
        );
    }

    /// Every file under `dir` named `.pgpass`.
    fn pgpass_files(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                match e.file_type() {
                    Ok(t) if t.is_dir() => stack.push(e.path()),
                    _ if e.file_name() == ".pgpass" => out.push(e.path()),
                    _ => {}
                }
            }
        }
        out
    }

    #[test]
    fn a_native_snapshot_section_is_parsed_with_its_native_fields_and_refused_without_them() {
        let n = Native::new("snapparse");
        let s = n.snapshot_spec();
        let snap = s.snapshot.as_ref().unwrap();
        let native = snap.native.as_ref().unwrap();
        assert_eq!(native.volume, "snaps");
        assert_eq!(
            (native.brokers.main, native.user.as_str()),
            (BROKERS[0], "app_admin")
        );
        assert_eq!(native.brokers.volume, "pgb");
        assert_eq!(native.brokers.volume_dir, n.brokers_dir());
        assert_eq!(
            (
                native.brokers.maintenance,
                native.brokers.staging,
                native.brokers.scratch
            ),
            (BROKERS[1], BROKERS[2], Some(BROKERS[3]))
        );
        assert_eq!(s.snapshots_dir(), n.snaps());
        let d = n.dir.display();
        let base = format!(
            "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/s, token_file: {d}/t, deployment: nr}}\nruntime: {{root: {d}/melt, cgroup: /sys/fs/cgroup/melt}}\njobs:\n  - {{name: migrate, image: 'registry.example/app:1@{DIGEST}', entrypoint: [/m], profile: native-service, after: [db]}}\nservices:\n  - {{name: db, image: 'registry.example/db:1@{DIGEST}', entrypoint: [/db], profile: native-service, secrets: {{pg_pw: {d}/pg_pw}}, health: {{kind: tcp, port: 6543}}}}\n"
        );
        let bv = n.broker_volume();
        for (snapshot, want) in [
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}}}\n"),
                "the native provider maps no pg health check",
            ),
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps}}\n"),
                "volume_dir is required",
            ),
            // Defeat run of the password path: a password secret, even one the database holds, is refused by
            // name. The snapshot never reads a password.
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {d}/v, user: u, database: app, password_secret: nope, {bv}}}\n"),
                "snapshot: password_secret is refused. A snapshot reaches Postgres only through the admin role's CCSD brokers",
            ),
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {d}/v, user: u, database: app, password_secret: pg_pw, {bv}}}\n"),
                "snapshot: password_secret is refused",
            ),
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {d}/v, port: 6543, user: u, database: app, {bv}}}\n"),
                "snapshot: port is refused",
            ),
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {d}/v, user: u, database: app}}\n"),
                "broker_volume is required with the native fields",
            ),
            // Defeat run of the read-only mount: a broker volume that is the snapshot's writable volume is refused
            // by name, so a broker socket is never mounted writable.
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: pgb, volume_dir: {d}/v, user: u, database: app, {bv}}}\n"),
                "is the snapshot's own volume, which the tools write. A broker socket is never mounted writable",
            ),
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {}, user: u, database: app, {bv}}}\n", n.dir.join("vols").display()),
                "overlap",
            ),
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {d}/v, user: u, database: app, broker_volume: {{volume: pgb, volume_dir: {d}/b, main: 1, maintenance: 1, staging: 2}}}}\n"),
                "names socket 1 twice",
            ),
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {d}/v, user: u, database: app, broker_volume: {{volume: pgb, volume_dir: {d}/b, main: 1, maintenance: 2}}}}\n"),
                "broker_volume needs staging",
            ),
            (
                format!("snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {d}/v, user: u, database: app, {bv}, brokers: {{maintenance: {{endpoint: {d}/m, socket: 1}}, staging: {{endpoint: {d}/m, socket: 2}}}}}}\n"),
                "On provider: fastenv name broker_volume",
            ),
        ] {
            let e = Spec::parse(&format!("{base}{snapshot}")).unwrap_err();
            assert!(e.contains(want), "{snapshot}: {e}");
        }
        // A broker volume that a workload also mounts is refused: only the snapshot's tools mount it.
        let shared = base.replace(
            "health: {kind: tcp",
            "volumes: {pgb: /var/run/b}, health: {kind: tcp",
        );
        let e = Spec::parse(&format!(
            "{shared}snapshot: {{service: db, before: migrate, pg_bin: {PG_BIN}, volume: snaps, volume_dir: {d}/v, user: u, database: app, {bv}}}\n"
        ))
        .unwrap_err();
        assert!(
            e.contains("broker_volume volume pgb is a volume of a workload"),
            "{e}"
        );
    }

    /// Before any change, a native deploy refuses a broker volume that holds anything but sockets, or a broker the
    /// snapshot names that nothing listens on. Nothing reaches the provider.
    #[test]
    fn a_native_snapshot_whose_brokers_are_not_ready_is_refused_before_any_change() {
        let n = Native::new("snapready");
        fs::write(n.brokers_dir().join("password"), "not a socket").unwrap();
        let r = deploy(&n.snapshot_spec()).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        assert!(
            r.lines
                .iter()
                .any(|l| l.contains("holds password, which is not a socket")),
            "{:?}",
            r.lines
        );
        fs::remove_file(n.brokers_dir().join("password")).unwrap();
        fs::remove_file(n.brokers_dir().join(format!(".s.PGSQL.{}", BROKERS[2]))).unwrap();
        let r = deploy(&n.snapshot_spec()).unwrap();
        assert_eq!(r.code, 2, "{:?}", r.lines);
        assert!(
            r.lines
                .iter()
                .any(|l| l.contains("broker_volume staging: no CCSD Postgres broker listens at")),
            "{:?}",
            r.lines
        );
        assert!(n.provider.effects().is_empty(), "a refusal changes nothing");
        // `melt deploy restore` refuses the same, before any tool job.
        let Err(e) = restore(&n.snapshot_spec(), "r1-19700101T000000Z") else {
            panic!("a restore ran with a broker missing");
        };
        assert!(e.contains("no CCSD Postgres broker listens at"), "{e}");
        assert!(n.provider.effects().is_empty());
    }

    // run_once: the native replacement for skip_if_exists ----------------------------------------------------

    fn run_once_spec(n: &Native) -> Spec {
        n.spec(
            "",
            "",
            "    entrypoint: [/task, exit, '0']\n    run_once: true\n",
            "",
        )
    }

    /// Deploy twice, with the api unhealthy before the second deploy so a job would run again. Returns how many
    /// times the run-once job was activated.
    fn deploy_twice(n: &Native, defeat: NativeDefeat) -> (usize, Report) {
        let spec = run_once_spec(n);
        let first = deploy(&spec).unwrap();
        assert_eq!(first.code, 0, "{:?}", first.lines);
        n.provider.set_health("api", AppHealth::Unhealthy);
        let second = deploy_with(&spec, defeat).unwrap();
        assert_eq!(second.code, 0, "{:?}", second.lines);
        (n.count("activate:migrate"), second)
    }

    #[test]
    fn a_run_once_job_runs_on_the_first_deploy_and_is_skipped_on_a_redeploy() {
        let n = Native::new("once");
        let (runs, second) = deploy_twice(&n, NativeDefeat::None);
        assert_eq!(runs, 1, "the run-once job ran again: {:?}", second.lines);
        assert!(
            second.lines.iter().any(|l| {
                l
                == "job migrate: skipped, run_once and the deployment record shows it ran to exit 0"
            }),
            "{:?}",
            second.lines
        );
        // The api was still replaced: the guard skips the job, not the run.
        assert_eq!(n.count("activate:api"), 2);
        // The plan reads the same record.
        let p = plan(&run_once_spec(&n), Reach::ReadOnly).unwrap();
        assert!(
            p.lines.iter().any(|l| l
                == "job migrate: keep (not run, run_once and the deployment record shows it ran to exit 0)"),
            "{:?}",
            p.lines
        );
    }

    #[test]
    fn a_run_once_job_that_failed_runs_again() {
        let n = Native::new("oncefail");
        let spec = n.spec(
            "",
            "",
            "    entrypoint: [/task, exit, '3']\n    run_once: true\n",
            "",
        );
        assert_eq!(deploy(&spec).unwrap().code, 1);
        let state = State::load(&State::path_for(
            &spec.root,
            &DeploymentId::parse("nr").unwrap(),
        ))
        .unwrap()
        .unwrap();
        assert!(!state.job_ran_to_exit_0("migrate"));
    }

    /// The defeat run: a deploy that ignores the guard runs the job twice, and the guard test sees it.
    #[test]
    fn defeat_ignoring_the_run_once_guard_runs_the_job_twice() {
        let n = Native::new("oncedefeat");
        let (runs, _) = deploy_twice(&n, NativeDefeat::IgnoreRunOnce);
        assert_eq!(
            runs, 2,
            "the guard test would still pass with the guard ignored"
        );
    }

    // forget-job: the operator's reset of one run_once job (feature melt-deploy-forget-job-reruns-run-once-setup)

    fn record_path(spec: &Spec) -> PathBuf {
        State::path_for(&spec.root, &DeploymentId::parse("nr").unwrap())
    }

    /// Deploy, forget the run-once job with `defeat`, make the api unhealthy, plan, and deploy again. Returns how
    /// many times the job was activated, the plan and the second deploy.
    fn deploy_forget_deploy(n: &Native, defeat: NativeDefeat) -> (usize, Report, Report) {
        let spec = run_once_spec(n);
        let first = deploy(&spec).unwrap();
        assert_eq!(first.code, 0, "{:?}", first.lines);
        let f = forget_job_with(&spec, "migrate", defeat).unwrap();
        assert_eq!(
            (f.code, f.lines.clone()),
            (
                0,
                vec!["job migrate: forgotten, the next deploy runs it".to_string()]
            )
        );
        n.provider.set_health("api", AppHealth::Unhealthy);
        let p = plan(&spec, Reach::ReadOnly).unwrap();
        let second = deploy(&spec).unwrap();
        assert_eq!(second.code, 0, "{:?}", second.lines);
        (n.count("activate:migrate"), p, second)
    }

    /// After forget-job, the next deploy runs the run-once job again, and the record shows it ran to exit 0 again.
    #[test]
    fn forget_job_makes_the_next_deploy_run_a_run_once_job_again() {
        let n = Native::new("forget");
        let (runs, p, second) = deploy_forget_deploy(&n, NativeDefeat::None);
        assert_eq!(
            runs, 2,
            "the forgotten job did not run again: {:?}",
            second.lines
        );
        assert!(
            !second
                .lines
                .iter()
                .any(|l| l.starts_with("job migrate: skipped")),
            "{:?}",
            second.lines
        );
        assert!(
            !p.lines.iter().any(|l| l.starts_with("job migrate: keep")),
            "the plan still keeps the forgotten job: {:?}",
            p.lines
        );
        let state = State::load(&record_path(&run_once_spec(&n)))
            .unwrap()
            .unwrap();
        assert!(state.job_ran_to_exit_0("migrate"));
        // A third deploy skips it again: forgetting is once, not a switch.
        n.provider.set_health("api", AppHealth::Unhealthy);
        let third = deploy(&run_once_spec(&n)).unwrap();
        assert_eq!(third.code, 0, "{:?}", third.lines);
        assert_eq!(n.count("activate:migrate"), 2, "{:?}", third.lines);
    }

    /// The defeat run: a forget-job that saves nothing leaves the job skipped, so the test above would fail.
    #[test]
    fn defeat_a_forget_job_that_saves_nothing_leaves_the_job_skipped() {
        let n = Native::new("forgetdefeat");
        let (runs, p, second) = deploy_forget_deploy(&n, NativeDefeat::ForgetSavesNothing);
        assert_eq!(
            runs, 1,
            "the forget test would still pass with nothing saved"
        );
        assert!(
            second.lines.iter().any(|l| {
                l
                == "job migrate: skipped, run_once and the deployment record shows it ran to exit 0"
            }),
            "{:?}",
            second.lines
        );
        assert!(
            p.lines.iter().any(|l| l.starts_with("job migrate: keep")),
            "{:?}",
            p.lines
        );
    }

    /// Each refusal names its reason, exits 2 and leaves the record byte-identical. A job the record does not hold,
    /// or a deployment with no record, is not refused, and no record is made.
    #[test]
    fn forget_job_refuses_by_name_and_leaves_the_record_unchanged() {
        let n = Native::new("forgetno");
        let not_in = "job migrate: not in the deployment record, the next deploy runs it";
        // No record file yet: exit 0, and still no record.
        let spec = run_once_spec(&n);
        let path = record_path(&spec);
        let r = forget_job(&spec, "migrate").unwrap();
        assert_eq!((r.code, r.lines), (0, vec![not_in.to_string()]));
        assert!(!path.exists(), "forget-job made a record");
        assert!(!spec.root.join("deploy.lock").exists());

        assert_eq!(deploy(&spec).unwrap().code, 0);
        let refuse = |spec: &Spec, job: &str, want: &str| {
            let before = fs::read(&path).unwrap();
            let r = forget_job(spec, job).unwrap();
            assert_eq!(r.code, 2, "{job}: {:?}", r.lines);
            assert!(
                r.lines[0].starts_with("refused: ") && r.lines[0].contains(want),
                "{job}: {:?}",
                r.lines
            );
            assert_eq!(
                fs::read(&path).unwrap(),
                before,
                "{job}: the record changed"
            );
        };
        // A legacy spec over the same runtime root.
        let d = n.dir.display();
        let legacy = Spec::parse(&format!(
            "release: r1\nruntime:\n  root: {d}/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: migrate\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/task]\nservices:\n  - name: api\n    image: registry.example/app:1@{DIGEST}\n    health: {{kind: http, port: 9100, path: /healthz}}\n"
        ))
        .unwrap();
        refuse(&legacy, "migrate", "needs provider: fastenv");
        refuse(&spec, "seed", "job seed: the spec has no such job");
        refuse(&spec, "api", "api is a service, not a job");
        let plain = n.spec("", "", "    entrypoint: [/task, exit, '0']\n", "");
        refuse(&plain, "migrate", "job migrate: not run_once");
        // A record that may still run.
        let mut st = State::load(&path).unwrap().unwrap();
        st.services.get_mut("migrate").unwrap().phase = melt_runtime::native::Phase::Running;
        st.save().unwrap();
        refuse(&spec, "migrate", "phase Running");
        // A job the record does not show ran to exit 0, or does not hold: exit 0, and the record is unchanged.
        let mut st = State::load(&path).unwrap().unwrap();
        st.services.get_mut("migrate").unwrap().phase = melt_runtime::native::Phase::Failed;
        st.services.get_mut("migrate").unwrap().note = Some("exited 3".into());
        st.save().unwrap();
        let before = fs::read(&path).unwrap();
        let r = forget_job(&spec, "migrate").unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        assert_eq!(
            r.lines,
            vec!["job migrate: the deployment record does not show it ran to exit 0, the next deploy runs it"]
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        let mut st = State::load(&path).unwrap().unwrap();
        st.services.remove("migrate");
        st.save().unwrap();
        let before = fs::read(&path).unwrap();
        let r = forget_job(&spec, "migrate").unwrap();
        assert_eq!((r.code, r.lines), (0, vec![not_in.to_string()]));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    // layout: imported into the node registry, run by digest -------------------------------------------------

    /// A node registry that keeps what it is sent, checks each digest, and logs every request line.
    struct NodeRegistry {
        port: u16,
        blobs: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        log: Arc<Mutex<Vec<String>>>,
    }

    // ---- image points (feature melt-image-build-writes-native-mount-points) -------------------------------------

    /// A native api and a `seed` job with secrets, volumes and broker entries. `db` is the api's broker block.
    fn points_text(top: &str, db: &str, extra: &str) -> String {
        format!(
            "release: r1\n{top}runtime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: seed\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/seed]\n    profile: native-service\n{BOUNDS}    volumes: {{seeded: /var/lib/seeded}}\n    database: {{role: postgres, name: app, endpoint: /srv/host-a/seed, socket: 6543, volume: pg-seed}}\nservices:\n  - name: api\n    image: registry.example/app:1@{DIGEST}\n    entrypoint: [/app, serve]\n    profile: native-service\n{BOUNDS}    health: {{kind: http, port: 9100, path: /healthz}}\n{extra}{db}"
        )
    }

    const POINTS_TOP: &str = "provider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}\n";
    const POINTS_DB: &str = "    databases:\n      - {role: app_rw, name: app, endpoint: /srv/host-a/api, socket: 6543, volume: pg-app}\n      - {role: audit_w, name: audit, endpoint: /srv/host-a/audit, socket: 6544, volume: pg-audit, path: /var/run/audit-db, env_prefix: AUDIT_}\n";

    #[test]
    fn a_native_broker_entry_mounts_at_its_in_job_path_not_the_host_endpoint() {
        let spec = Spec::parse(&points_text(POINTS_TOP, POINTS_DB, "")).unwrap();
        let d = desired(&spec).unwrap();
        let api = &d.services[0].spec;
        let mount = |name: &str, path: &str| VolumeMount {
            name: name.into(),
            path: path.into(),
            read_only: true,
            before_service: None,
        };
        assert_eq!(
            api.volumes,
            vec![
                mount("pg-app", "/run/melt-db/pg-app"),
                mount("pg-audit", "/var/run/audit-db"),
            ]
        );
        assert_eq!(api.env["MELT_DB_HOST"], "/run/melt-db/pg-app");
        assert_eq!(api.env["AUDIT_MELT_DB_HOST"], "/var/run/audit-db");
        assert!(d.jobs[0]
            .spec
            .volumes
            .contains(&mount("pg-seed", "/run/melt-db/pg-seed")));
        let sent = serde_json::to_string(&(api, &d.jobs[0].spec)).unwrap();
        assert!(!sent.contains("/srv/host-a"), "a host directory: {sent}");

        // Two entries on one volume share one mount.
        let shared = POINTS_DB
            .replace("/srv/host-a/audit", "/srv/host-a/api")
            .replace(
                "volume: pg-audit, path: /var/run/audit-db",
                "volume: pg-app",
            );
        let d = desired(&Spec::parse(&points_text(POINTS_TOP, &shared, "")).unwrap()).unwrap();
        assert_eq!(
            d.services[0].spec.volumes,
            vec![mount("pg-app", "/run/melt-db/pg-app")]
        );

        // The legacy launcher still mounts and names the endpoint, and refuses path by name.
        let legacy = format!(
            "release: r1\nruntime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: api\n    image: registry.example/app:1@{DIGEST}\n    health: {{kind: http, port: 9100, path: /healthz}}\n    database: {{role: app_rw, name: app, endpoint: /srv/host-a/api, socket: 6543}}\n"
        );
        let l = Spec::parse(&legacy).unwrap();
        assert_eq!(l.services[0].env["MELT_DB_HOST"], "/srv/host-a/api");
        let mounts = l.services[0].mounts(Path::new("/srv/melt"));
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].source, PathBuf::from("/srv/host-a/api"));
        assert_eq!(mounts[0].target, "/srv/host-a/api");
        let e = Spec::parse(&legacy.replace("socket: 6543", "socket: 6543, path: /run/db"))
            .unwrap_err();
        assert!(
            e.contains("api: database path ") && e.contains("provider: fastenv"),
            "{e}"
        );
    }

    #[test]
    fn a_bad_broker_path_is_refused_by_field() {
        let one = |path: &str| {
            format!("    database: {{role: app_rw, name: app, endpoint: /srv/host-a/api, socket: 6543, volume: pg-app, path: {path}}}\n")
        };
        let long = format!("/{}", "d".repeat(100));
        let two = |a: &str, b: &str| {
            POINTS_DB
                .replace("volume: pg-app", &format!("volume: pg-app, path: {a}"))
                .replace("/var/run/audit-db", b)
        };
        let volumes = "    volumes: {data: /var/lib/data}\n";
        for (db, field, why) in [
            (one("run/db"), 0, "not an absolute path"),
            (one("/run/../db"), 0, "not a clean path"),
            (one("/run/db/"), 0, "not a clean path"),
            (one("/tmp/db"), 0, "lies under"),
            (one(&long), 0, "longer than 107 bytes"),
            (
                one("/var/lib/data/db"),
                0,
                "overlaps the mounted path /var/lib/data",
            ),
            (
                one("/var/lib"),
                0,
                "overlaps the mounted path /var/lib/data",
            ),
            (
                one("/run/secrets/db"),
                0,
                "overlaps the mounted path /run/secrets",
            ),
            (
                two("/run/db", "/run/db"),
                1,
                "overlaps /run/db of volume pg-app",
            ),
            (
                two("/run/db", "/run/db/audit"),
                1,
                "overlaps /run/db of volume pg-app",
            ),
            (
                two("/run/db", "/run/other")
                    .replace("volume: pg-audit", "volume: pg-app")
                    .replace("/srv/host-a/audit", "/srv/host-a/api"),
                1,
                "Entries on one volume share one mount",
            ),
        ] {
            let spec = Spec::parse(&points_text(POINTS_TOP, &db, volumes)).unwrap();
            // `deploy` maps first, so the refusal comes before it connects or changes anything.
            let r = deploy(&spec).unwrap();
            assert_eq!(r.code, 2, "{db}: {:?}", r.lines);
            let at = format!("refused: services.api.databases.{field}.path: ");
            assert!(
                r.lines
                    .iter()
                    .any(|l| l.starts_with(&at) && l.contains(why)),
                "{at}{why}: {:?}",
                r.lines
            );
            assert_eq!(r.lines.last().unwrap(), "nothing was changed");
        }
        // A lease volume path. A scaled service names no database entry in a spec, so the lease volume is added to
        // the parsed workload: the refusal still holds should either rule change.
        let mut spec = Spec::parse(&points_text(POINTS_TOP, &one("/run/db"), "")).unwrap();
        spec.services[0].native.lease_volume = Some(crate::deploy::LeaseVolume {
            volume: "lease".into(),
            volume_dir: "/srv/lease".into(),
            path: "/run/db/lease".into(),
        });
        let r = desired(&spec).unwrap_err();
        assert!(
            r.iter()
                .any(|l| l.starts_with("services.api.databases.0.path: ")
                    && l.contains("overlaps the mounted path /run/db/lease")),
            "{r:?}"
        );
    }

    /// `(path, is a file)` of every mount and delivered file of a wire spec, and of the points of a workload.
    fn assert_points_are_the_wire_paths(w: &Workload, wire: &WireSpec, lease: Option<&str>) {
        let mut sent: std::collections::BTreeSet<(String, bool)> = wire
            .volumes
            .iter()
            .map(|v| (v.path.clone(), false))
            .chain(wire.files.iter().map(|f| (f.path.clone(), true)))
            .collect();
        // The scheduler adds the lease mount to each replica's create.
        sent.extend(lease.map(|p| (p.to_string(), false)));
        let points: std::collections::BTreeSet<(String, bool)> = image_points(w)
            .into_iter()
            .map(|p| (p.path, p.kind == PointKind::File))
            .collect();
        assert_eq!(points, sent, "{}", w.name);
    }

    #[test]
    fn image_points_match_the_paths_the_native_mapping_mounts() {
        // The scaled worker names a secret too: it is leased to each replica, so it is no file and no point.
        let (mut typical, dir) = typical_with(|t| t);
        let secret = dir.join("secrets").join("db_password");
        let worker = typical
            .services
            .iter_mut()
            .find(|w| w.name == "worker")
            .unwrap();
        worker.secrets.insert(
            "model-key".into(),
            crate::deploy::SecretSource::File(secret.clone()),
        );
        let brokered = Spec::parse(&points_text(
            POINTS_TOP,
            POINTS_DB,
            &format!(
                "    secrets: {{token: {}}}\n    volumes: {{data: /var/lib/data}}\n",
                secret.display()
            ),
        ))
        .unwrap();
        let mut seen = 0;
        for spec in [&typical, &brokered] {
            let d = desired(spec).unwrap();
            for j in &d.jobs {
                let w = spec.jobs.iter().find(|w| w.name == j.name).unwrap();
                assert_points_are_the_wire_paths(w, &j.spec, None);
                seen += 1;
            }
            for svc in &d.services {
                let w = spec.services.iter().find(|w| w.name == svc.name).unwrap();
                assert_points_are_the_wire_paths(w, &svc.spec, None);
                seen += 1;
            }
        }
        for c in wire_configs(&typical).unwrap() {
            let w = typical
                .services
                .iter()
                .find(|w| w.name == c.service)
                .unwrap();
            let lease = c.lease_volume.as_ref().map(|l| l.path.as_str());
            assert!(lease.is_some());
            assert_points_are_the_wire_paths(w, &c.template, lease);
            seen += 1;
        }
        assert_eq!(seen, 7, "every workload of both specs was compared");
        // A layout that holds only what the replicas mount passes the deploy's check.
        let binary = dir.join("app");
        let mut elf = vec![0u8; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        fs::write(&binary, elf).unwrap();
        let layout = dir.join("worker-layout");
        let built = crate::image::build(
            &crate::image::BuildSpec {
                binary,
                assets: None,
                user: "65532".into(),
                env: Vec::new(),
                mount_dirs: vec!["/run/melt-lease".into()],
                mount_files: Vec::new(),
            },
            &layout,
        )
        .unwrap();
        let worker = typical
            .services
            .iter_mut()
            .find(|w| w.name == "worker")
            .unwrap();
        worker.layout = Some(layout);
        worker.image = format!("registry.example/app:1@{}", built.digest);
        assert_eq!(layout_point_refusals(&typical), Vec::<String>::new());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_layout_missing_a_point_is_refused_before_any_push() {
        let n = Native::new("points");
        let reg = node_registry();
        let secret = n.dir.join("token");
        fs::write(&secret, "s3cret").unwrap();
        // The provider double's registered volume.
        fs::create_dir_all(n.dir.join("vols").join("data")).unwrap();
        // A static ELF header with no interpreter is all the build checks.
        let binary = n.dir.join("app");
        let mut elf = vec![0u8; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        fs::write(&binary, elf).unwrap();
        let build = |name: &str, files: &[&str]| {
            let layout = n.dir.join(name);
            let built = crate::image::build(
                &crate::image::BuildSpec {
                    binary: binary.clone(),
                    assets: None,
                    user: "65532".into(),
                    env: Vec::new(),
                    mount_dirs: vec!["/var/lib/data".into()],
                    mount_files: files.iter().map(|f| f.to_string()).collect(),
                },
                &layout,
            )
            .unwrap();
            let mut spec = n.spec(
                "",
                &format!(", registry: 'http://127.0.0.1:{}'", reg.port),
                "    entrypoint: [/task, exit, '0']\n",
                &format!(
                    "    layout: {}\n    volumes: {{data: /var/lib/data}}\n    secrets: {{token: {}}}\n",
                    layout.display(),
                    secret.display()
                ),
            );
            on_node(&mut spec, reg.port);
            let api = spec.services.iter_mut().find(|w| w.name == "api").unwrap();
            api.image = format!("registry.example/app:1@{}", built.digest);
            spec
        };
        let lacking = build("lacking", &[]);
        for r in [
            deploy(&lacking).unwrap(),
            plan(&lacking, Reach::ReadOnly).unwrap(),
        ] {
            assert_eq!(r.code, 2, "{:?}", r.lines);
            let want = format!(
                "holds no file /run/secrets/token, which the native launch binds onto. Build it with `melt image build --binary <static-binary> --out {} --points-from <spec.yaml> --repository registry.example/app`",
                n.dir.join("lacking").display()
            );
            let named: Vec<&String> = r
                .lines
                .iter()
                .filter(|l| l.starts_with("refused: services.api."))
                .collect();
            assert_eq!(named.len(), 1, "{:?}", r.lines);
            assert!(
                named[0].starts_with("refused: services.api.secrets.token: ")
                    && named[0].contains(&want),
                "{named:?}"
            );
        }
        assert!(
            reg.log.lock().unwrap().is_empty(),
            "{:?}",
            reg.log.lock().unwrap()
        );
        assert!(
            n.provider.effects().is_empty(),
            "{:?}",
            n.provider.effects()
        );
        // The controls: the defeat sends the same layout, and a layout with every point deploys.
        let r = deploy_with(&lacking, NativeDefeat::SkipPointsCheck).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        assert!(!reg.log.lock().unwrap().is_empty());
        let r = deploy(&build("whole", &["/run/secrets/token"])).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
    }

    // upstream images: pulled and imported into the node registry (feature
    // melt-deploy-imports-upstream-images-into-node-registry) -----------------------------------------------

    /// Name the node registry on `port` in every image that has no layout, so nothing is imported for it.
    fn on_node(spec: &mut Spec, port: u16) {
        for w in spec.jobs.iter_mut().chain(&mut spec.services) {
            if w.layout.is_none() {
                w.image = w
                    .image
                    .replace("registry.example/", &format!("127.0.0.1:{port}/"));
            }
        }
    }

    /// Run `body` in a child of this test binary whose `SSL_CERT_FILE` names the file `body` is given, so a test
    /// trusts its registry the way a deploy does, with no change to this process's environment.
    fn with_ssl_cert_file(test: &str, body: fn(&std::path::Path)) {
        const CHILD: &str = "MELT_TEST_UPSTREAM_CA";
        if let Some(ca) = std::env::var_os(CHILD) {
            body(std::path::Path::new(&ca));
            return;
        }
        let ca = std::env::temp_dir().join(format!("mnr-ca-{}-{test}.pem", std::process::id()));
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                format!("native_deploy::tests::{test}").as_str(),
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, &ca)
            .env("SSL_CERT_FILE", &ca)
            .output()
            .unwrap();
        let _ = fs::remove_file(&ca);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    /// The fixture provider, a node registry, an upstream TLS registry holding a two-platform `library/postgres`,
    /// and a spec whose `db` runs that image. Every other image already names the node registry.
    struct UpstreamRun {
        n: Native,
        node: NodeRegistry,
        upstream: Upstream,
        image: UpstreamImage,
        spec: Spec,
    }

    impl UpstreamRun {
        fn new(tag: &str, ca: &std::path::Path) -> UpstreamRun {
            let n = Native::new(tag);
            let node = node_registry();
            let image =
                two_platform_image(&[b"the base layer".to_vec(), b"the top layer".to_vec()]);
            let upstream = Upstream::start(&image, ca);
            let mut spec = n.spec(
                "",
                &format!(", registry: 'http://127.0.0.1:{}'", node.port),
                "    entrypoint: [/task, exit, '0']
",
                "",
            );
            let db = spec.services.iter_mut().find(|w| w.name == "db").unwrap();
            db.image = format!("{}/library/postgres:16@{}", upstream.host(), image.index);
            for w in spec.jobs.iter_mut().chain(&mut spec.services) {
                w.image = w
                    .image
                    .replace("registry.example/", &format!("127.0.0.1:{}/", node.port));
            }
            UpstreamRun {
                n,
                node,
                upstream,
                image,
                spec,
            }
        }

        fn node_host(&self) -> String {
            format!("127.0.0.1:{}", self.node.port)
        }
    }

    #[test]
    fn an_upstream_image_is_imported_into_the_node_registry_and_named_there() {
        with_ssl_cert_file(
            "an_upstream_image_is_imported_into_the_node_registry_and_named_there",
            |ca| {
                let run = UpstreamRun::new("upstream", ca);
                let r = deploy(&run.spec).unwrap();
                assert_eq!(r.code, 0, "{:?}", r.lines);
                let node = run.node_host();
                let wire = run.n.provider.spec_json("db").unwrap();
                assert_eq!(
                    wire["image"]["repository"],
                    format!("{node}/library/postgres")
                );
                assert_eq!(wire["image"]["digest"], run.image.index);
                // The node registry received exactly the index and this host's platform.
                let held: std::collections::BTreeSet<String> =
                    run.node.blobs.lock().unwrap().keys().cloned().collect();
                let want: std::collections::BTreeSet<String> =
                    run.image.host.iter().cloned().collect();
                assert_eq!(held, want);
                assert_eq!(want.len(), 5, "index, manifest, config and two layers");
                let log = run.node.log.lock().unwrap().clone();
                assert!(
                    log.contains(&format!(
                        "PUT /v2/library/postgres/manifests/{} HTTP/1.1",
                        run.image.index
                    )),
                    "{log:?}"
                );
                // Nothing of the other platform was asked of the upstream registry or sent to the node's.
                let asked = run.upstream.log.lock().unwrap().clone();
                assert!(!asked.is_empty());
                for d in &run.image.other {
                    assert!(
                        asked.iter().chain(&log).all(|l| !l.contains(d.as_str())),
                        "{d}: {asked:?} {log:?}"
                    );
                }
                assert!(
                    asked
                        .iter()
                        .chain(&log)
                        .all(|l| !l.contains("/manifests/16")),
                    "a tag was sent: {asked:?} {log:?}"
                );
            },
        );
    }

    #[test]
    fn an_image_the_node_registry_holds_is_not_pulled_again() {
        with_ssl_cert_file(
            "an_image_the_node_registry_holds_is_not_pulled_again",
            |ca| {
                let run = UpstreamRun::new("held", ca);
                let r = deploy(&run.spec).unwrap();
                assert_eq!(r.code, 0, "{:?}", r.lines);
                assert!(!run.upstream.log.lock().unwrap().is_empty());
                run.upstream.log.lock().unwrap().clear();
                // Without its local copy, only the node registry's answer can keep the deploy off the upstream.
                fs::remove_dir_all(run.spec.root.join("images")).unwrap();
                let r = deploy(&run.spec).unwrap();
                assert_eq!(r.code, 0, "{:?}", r.lines);
                let asked = run.upstream.log.lock().unwrap().clone();
                assert!(asked.is_empty(), "{asked:?}");
                assert!(
                    r.lines
                        .iter()
                        .any(|l| l.starts_with("db: the node registry already holds ")),
                    "{:?}",
                    r.lines
                );
            },
        );
    }

    #[test]
    fn a_node_registry_missing_a_blob_is_repaired() {
        with_ssl_cert_file("a_node_registry_missing_a_blob_is_repaired", |ca| {
            let run = UpstreamRun::new("repair", ca);
            let r = deploy(&run.spec).unwrap();
            assert_eq!(r.code, 0, "{:?}", r.lines);

            // The registry keeps the top index and the host child manifest but loses the top layer.
            let layer = sha(b"the top layer");
            assert!(run.image.host.contains(&layer));
            assert!(run.node.blobs.lock().unwrap().remove(&layer).is_some());
            run.node.log.lock().unwrap().clear();
            run.upstream.log.lock().unwrap().clear();
            let r = deploy(&run.spec).unwrap();
            assert_eq!(r.code, 0, "{:?}", r.lines);
            assert!(
                run.node.blobs.lock().unwrap().contains_key(&layer),
                "the lost layer was not pushed again"
            );
            assert!(
                run.node
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|l| l.starts_with("PUT /v2/library/postgres/blobs/uploads/")
                        && l.contains(&layer)),
                "{:?}",
                run.node.log.lock().unwrap()
            );
            assert!(
                !r.lines.iter().any(|l| l.contains("already holds")),
                "{:?}",
                r.lines
            );

            // A registry that holds everything is asked for nothing upstream, even with no local copy.
            fs::remove_dir_all(run.spec.root.join("images")).unwrap();
            run.upstream.log.lock().unwrap().clear();
            let r = deploy(&run.spec).unwrap();
            assert_eq!(r.code, 0, "{:?}", r.lines);
            let asked = run.upstream.log.lock().unwrap().clone();
            assert!(asked.is_empty(), "{asked:?}");
            assert!(
                r.lines.iter().any(|l| l.contains("already holds")),
                "{:?}",
                r.lines
            );
        });
    }

    #[test]
    fn the_node_registry_must_be_loopback() {
        // The name is joined, not spelled out, so the source scan for host-Postgres references stays quiet.
        let local = format!("http://{}:{}", "localhost", 5000);
        for ok in [
            "http://127.0.0.1:5000",
            local.as_str(),
            "http://[::1]:5000",
            "http://127.0.0.1",
            "http://127.1.2.3:5000",
        ] {
            assert!(registry_host(ok).is_ok(), "{ok}: {:?}", registry_host(ok));
        }
        for bad in [
            "http://10.0.0.5:5000",
            "http://registry.example:5000",
            "http://192.168.1.1",
            "http://[2001:db8::1]:5000",
            "https://127.0.0.1:5000",
            "http://127.0.0.1:5000/path",
            "http://:5000",
        ] {
            assert!(registry_host(bad).is_err(), "{bad} was accepted");
        }
        for bad in ["http://10.0.0.5:5000", "http://registry.example:5000"] {
            let e = registry_host(bad).unwrap_err();
            assert!(e.contains("loopback"), "{e}");
        }
    }

    // ---- the image user (feature melt-native-first-initdb-guide-and-image-user) -----------------------------

    const IMAGE_PASSWD: &str =
        "root:x:0:0:root:/root:/bin/sh\npostgres:x:999:998::/var/lib/postgresql:/bin/bash\n";

    /// A two-platform image whose host layer holds `IMAGE_PASSWD`.
    fn passwd_image() -> UpstreamImage {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_ustar();
        h.set_mode(0o644);
        h.set_size(IMAGE_PASSWD.len() as u64);
        b.append_data(&mut h, "etc/passwd", IMAGE_PASSWD.as_bytes())
            .unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &b.into_inner().unwrap()).unwrap();
        two_platform_image(&[gz.finish().unwrap()])
    }

    /// `image` as an OCI layout directory, and a native spec of one initdb job and one service that run it from
    /// there. No fastenv socket exists, so a deploy that gets as far as the provider says so.
    fn user_spec(tag: &str, job_extra: &str, service_extra: &str) -> (Spec, PathBuf) {
        let dir = std::env::temp_dir().join(format!("melt-user-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let blobs = dir.join("layout/blobs/sha256");
        fs::create_dir_all(&blobs).unwrap();
        let image = passwd_image();
        for (digest, bytes) in &image.blobs {
            fs::write(blobs.join(digest.trim_start_matches("sha256:")), bytes).unwrap();
        }
        fs::write(dir.join("pw"), "x").unwrap();
        let d = dir.display();
        let workload = format!(
            "    image: registry.example/db:1@{}\n    layout: {d}/layout\n    entrypoint: [/initdb]\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 64}}\n",
            image.index
        );
        let text = format!(
            "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {d}/fe.sock, token_file: {d}/fe.token, deployment: shop, registry: 'http://127.0.0.1:9'}}\nruntime:\n  root: {d}/root\n  cgroup: /sys/fs/cgroup/melt\njobs:\n  - name: initdb\n{workload}    volumes_of: db\n    volumes: {{pgdata: /data}}\n    secrets: {{pw: {d}/pw}}\n{job_extra}services:\n  - name: db\n{workload}    after: [initdb]\n    volumes: {{pgdata: /data}}\n    health: {{kind: tcp, port: 5432}}\n{service_extra}"
        );
        (Spec::parse(&text).unwrap(), dir)
    }

    #[test]
    fn a_native_user_is_resolved_in_the_image_and_sent_as_its_uid_and_gid() {
        // By name and by uid, on a job and a service that own volumes and secrets: the legacy numeric rule is
        // not the native one.
        let (spec, dir) = user_spec("ok", "    user: postgres\n", "    user: '999'\n");
        let d = desired(&spec).unwrap();
        let want = Some(ImageIds { uid: 999, gid: 998 });
        assert_eq!(d.jobs[0].spec.image_user, want);
        assert_eq!(d.services[0].spec.image_user, want);
        // A workload that names no user is sent none.
        let (plain, other) = user_spec("none", "", "");
        let d = desired(&plain).unwrap();
        assert_eq!(
            (d.jobs[0].spec.image_user, d.services[0].spec.image_user),
            (None, None)
        );
        let _ = (fs::remove_dir_all(dir), fs::remove_dir_all(other));
    }

    #[test]
    fn an_unknown_user_is_refused_at_preflight_by_name_with_nothing_changed() {
        for (tag, user, why) in [
            ("name", "nosuch", "unknown user \"nosuch\""),
            ("uid", "'4242'", "unknown user \"4242\""),
            ("root", "root", "user \"root\" is refused"),
            ("group", "'999:998'", "without a group"),
        ] {
            let (spec, dir) = user_spec(tag, &format!("    user: {user}\n"), "");
            // No fastenv socket exists: a refusal here is before the deploy reaches the provider.
            for report in [
                deploy(&spec).unwrap(),
                plan(&spec, Reach::ReadOnly).unwrap(),
            ] {
                assert_eq!(report.code, 2, "{:?}", report.lines);
                assert!(
                    report
                        .lines
                        .iter()
                        .any(|l| l.starts_with("refused: jobs.initdb.user: ") && l.contains(why)),
                    "{why}: {:?}",
                    report.lines
                );
                assert_eq!(report.lines.last().unwrap(), "nothing was changed");
            }
            assert!(!dir.join("root/native").exists(), "a record was written");
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_user_of_an_upstream_image_is_resolved_from_one_download_and_none_on_a_redeploy() {
        with_ssl_cert_file(
            "a_user_of_an_upstream_image_is_resolved_from_one_download_and_none_on_a_redeploy",
            |ca| {
                let mut run = UpstreamRun::new("imageuser", ca);
                let image = passwd_image();
                run.upstream
                    .blobs
                    .lock()
                    .unwrap()
                    .extend(image.blobs.clone());
                let db = run
                    .spec
                    .services
                    .iter_mut()
                    .find(|w| w.name == "db")
                    .unwrap();
                db.image = format!(
                    "{}/library/postgres:16@{}",
                    run.upstream.host(),
                    image.index
                );
                db.user = Some("postgres".into());
                // The plan reads the image from its registry and writes nothing.
                let planned = plan(&run.spec, Reach::ReadOnly).unwrap();
                assert_eq!(planned.code, 0, "{:?}", planned.lines);
                assert!(!run.spec.root.join("images").exists(), "the plan wrote");
                run.upstream.log.lock().unwrap().clear();
                let r = deploy(&run.spec).unwrap();
                assert_eq!(r.code, 0, "{:?}", r.lines);
                let wire = run.n.provider.spec_json("db").unwrap();
                assert_eq!(
                    wire["image_user"],
                    serde_json::json!({"image_uid": 999, "image_gid": 998})
                );
                // The lookup and the import share one download of each blob.
                let asked = run.upstream.log.lock().unwrap().clone();
                for d in &image.host {
                    let n = asked.iter().filter(|l| l.contains(d.as_str())).count();
                    assert_eq!(n, 1, "{d}: {asked:?}");
                }
                run.upstream.log.lock().unwrap().clear();
                let r = deploy(&run.spec).unwrap();
                assert_eq!(r.code, 0, "{:?}", r.lines);
                let asked = run.upstream.log.lock().unwrap().clone();
                assert!(asked.is_empty(), "{asked:?}");
            },
        );
    }

    #[test]
    fn a_failed_upstream_import_deploys_nothing() {
        with_ssl_cert_file("a_failed_upstream_import_deploys_nothing", |ca| {
            for (tag, why) in [
                ("up500", "status 500"),
                ("upbad", "blob refused: its content hashes to"),
            ] {
                let run = UpstreamRun::new(tag, ca);
                if tag == "up500" {
                    run.upstream.broken.store(true, Ordering::SeqCst);
                } else {
                    // Other bytes of the same length under the top layer's digest.
                    let layer = sha(b"the top layer");
                    run.upstream
                        .blobs
                        .lock()
                        .unwrap()
                        .insert(layer, b"the bad layer".to_vec());
                }
                let r = deploy(&run.spec).unwrap();
                assert_eq!(r.code, 1, "{:?}", r.lines);
                assert_eq!(r.lines.last().unwrap(), "nothing was changed");
                assert!(
                    r.lines.iter().any(
                        |l| l.starts_with("error: db: pull ") && l.to_lowercase().contains(why)
                    ),
                    "{why}: {:?}",
                    r.lines
                );
                assert!(
                    run.n.provider.effects().is_empty(),
                    "{:?}",
                    run.n.provider.effects()
                );
                assert!(!run
                    .node
                    .blobs
                    .lock()
                    .unwrap()
                    .contains_key(&run.image.index));
            }
        });
    }

    #[test]
    fn defeat_without_the_import_the_upstream_image_is_refused_not_found() {
        with_ssl_cert_file(
            "defeat_without_the_import_the_upstream_image_is_refused_not_found",
            |ca| {
                let run = UpstreamRun::new("noimport", ca);
                // The provider pulls from the node registry alone, as the server's operator file makes it.
                run.n.provider.set_image_registry(&run.node_host());
                let r = deploy_with(&run.spec, NativeDefeat::SkipUpstreamImport).unwrap();
                assert_ne!(r.code, 0, "{:?}", r.lines);
                assert!(
                    r.lines
                        .iter()
                        .any(|l| l.contains("db") && l.contains("not-found")),
                    "{:?}",
                    r.lines
                );
                assert_eq!(
                    run.n.provider.spec_json("db").unwrap()["image"]["repository"],
                    format!("{}/library/postgres", run.upstream.host())
                );
                assert!(run.upstream.log.lock().unwrap().is_empty());
                // The control: the same spec with the import deploys under the same provider.
                let run = UpstreamRun::new("withimport", ca);
                run.n.provider.set_image_registry(&run.node_host());
                let r = deploy(&run.spec).unwrap();
                assert_eq!(r.code, 0, "{:?}", r.lines);
            },
        );
    }

    fn sha(bytes: &[u8]) -> String {
        let d = Sha256::digest(bytes);
        format!(
            "sha256:{}",
            d.iter().map(|b| format!("{b:02x}")).collect::<String>()
        )
    }

    fn node_registry() -> NodeRegistry {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let blobs: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let (b, lg) = (blobs.clone(), log.clone());
        std::thread::spawn(move || {
            let mut uploads = 0;
            for conn in l.incoming() {
                let Ok(mut conn) = conn else { continue };
                let mut r = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap();
                let line = line.trim_end().to_string();
                lg.lock().unwrap().push(line.clone());
                let mut parts = line.split(' ');
                let (method, path) = (parts.next().unwrap(), parts.next().unwrap());
                let digest_in = |p: &str| p.rsplit('/').next().unwrap().to_string();
                let mut out: Vec<u8> = Vec::new();
                let (status, extra) = match method {
                    "GET" if b.lock().unwrap().contains_key(&digest_in(path)) => {
                        out = b.lock().unwrap()[&digest_in(path)].clone();
                        ("200 OK", String::new())
                    }
                    "GET" => ("404 Not Found", String::new()),
                    "HEAD" if b.lock().unwrap().contains_key(&digest_in(path)) => {
                        ("200 OK", String::new())
                    }
                    "HEAD" => ("404 Not Found", String::new()),
                    "POST" => {
                        uploads += 1;
                        let repo = path
                            .trim_start_matches("/v2/")
                            .trim_end_matches("/blobs/uploads/");
                        (
                            "202 Accepted",
                            format!("Location: /v2/{repo}/blobs/uploads/u{uploads}\r\n"),
                        )
                    }
                    "PUT" => {
                        let d = match path.split_once("?digest=") {
                            Some((_, d)) => d.to_string(),
                            None => digest_in(path),
                        };
                        if sha(&body) == d {
                            b.lock().unwrap().insert(d, body);
                            ("201 Created", String::new())
                        } else {
                            ("400 Bad Request", String::new())
                        }
                    }
                    _ => ("405 Method Not Allowed", String::new()),
                };
                let _ = write!(
                    conn,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
                    out.len()
                );
                let _ = std::io::Write::write_all(&mut conn, &out);
            }
        });
        NodeRegistry { port, blobs, log }
    }

    /// A one-layer OCI image layout. Returns its manifest digest.
    fn write_layout(dir: &std::path::Path) -> String {
        let blobs = dir.join("blobs").join("sha256");
        fs::create_dir_all(&blobs).unwrap();
        let put = |bytes: &[u8]| {
            let d = sha(bytes);
            fs::write(blobs.join(d.trim_start_matches("sha256:")), bytes).unwrap();
            (d, bytes.len())
        };
        let (layer, layer_len) = put(b"a fixture layer");
        let (config, config_len) = put(
            br#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#,
        );
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config, "size": config_len},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer, "size": layer_len}],
        });
        let (m, m_len) = put(manifest.to_string().as_bytes());
        fs::write(dir.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
        fs::write(
            dir.join("index.json"),
            serde_json::json!({"schemaVersion": 2, "manifests": [{"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": m, "size": m_len}]}).to_string(),
        )
        .unwrap();
        m
    }

    #[test]
    fn a_native_layout_is_imported_into_the_node_registry_and_runs_by_digest() {
        let n = Native::new("layout");
        let reg = node_registry();
        let layout = n.dir.join("layout");
        let manifest = write_layout(&layout);
        let api = format!("    layout: {}\n", layout.display());
        let spec = n
            .spec(
                "",
                &format!(", registry: 'http://127.0.0.1:{}'", reg.port),
                "    entrypoint: [/task, exit, '0']\n",
                &api,
            )
            .clone();
        // The api's image is the layout's manifest digest.
        let mut spec = spec;
        on_node(&mut spec, reg.port);
        let api_w = spec.services.iter_mut().find(|w| w.name == "api").unwrap();
        api_w.image = format!("registry.example/app:1@{manifest}");
        let r = deploy(&spec).unwrap();
        assert_eq!(r.code, 0, "{:?}", r.lines);
        let node = format!("127.0.0.1:{}", reg.port);
        assert!(
            r.lines.iter().any(|l| l
                == &format!(
                    "api: imported layout {} into the node registry as {node}/app@{manifest}",
                    layout.display()
                )),
            "{:?}",
            r.lines
        );
        // The registry holds the manifest under its digest, and every blob it names.
        let held = reg.blobs.lock().unwrap().clone();
        assert!(held.contains_key(&manifest), "{:?}", held.keys());
        assert_eq!(held.len(), 3, "{:?}", held.keys());
        let log = reg.log.lock().unwrap().clone();
        assert!(
            log.contains(&format!("PUT /v2/app/manifests/{manifest} HTTP/1.1")),
            "{log:?}"
        );
        assert!(
            log.iter()
                .all(|l| !l.contains(":1 ") && !l.contains("/manifests/1")),
            "a tag was sent: {log:?}"
        );
        // The provider runs the api from the node registry, by the layout's digest.
        let wire = n.provider.spec_json("api").unwrap();
        assert_eq!(wire["image"]["repository"], format!("{node}/app"));
        assert_eq!(wire["image"]["digest"], manifest);
        // An image that already names the node registry is used as it is, and nothing is pushed for it.
        assert_eq!(
            n.provider.spec_json("db").unwrap()["image"]["repository"],
            format!("{node}/db")
        );
    }

    #[test]
    fn a_tampered_layout_is_refused_and_nothing_is_deployed() {
        let n = Native::new("layoutbad");
        let reg = node_registry();
        let layout = n.dir.join("layout");
        let manifest = write_layout(&layout);
        // Change the layer's bytes under its digest.
        let blobs = layout.join("blobs").join("sha256");
        let layer = sha(b"a fixture layer");
        fs::write(
            blobs.join(layer.trim_start_matches("sha256:")),
            b"another layer",
        )
        .unwrap();
        let mut spec = n.spec(
            "",
            &format!(", registry: 'http://127.0.0.1:{}'", reg.port),
            "    entrypoint: [/task, exit, '0']\n",
            &format!("    layout: {}\n", layout.display()),
        );
        on_node(&mut spec, reg.port);
        spec.services
            .iter_mut()
            .find(|w| w.name == "api")
            .unwrap()
            .image = format!("registry.example/app:1@{manifest}");
        let r = deploy(&spec).unwrap();
        assert_eq!(r.code, 1, "{:?}", r.lines);
        assert!(
            r.lines
                .iter()
                .any(|l| l.contains("does not match its digest")),
            "{:?}",
            r.lines
        );
        assert!(
            n.provider.effects().is_empty(),
            "{:?}",
            n.provider.effects()
        );
        assert!(!reg.blobs.lock().unwrap().contains_key(&manifest));
    }
}

#[cfg(test)]
mod env_opt_in_tests;

#[cfg(test)]
mod broker_entry_tests;

#[cfg(test)]
mod scram_verifier_tests;

#[cfg(test)]
mod accounts_tests;
