//! The run plan of `melt dev`: everything a dev run derives from a native deploy spec and a relay file.
//!
//! Canonical docs: "Dev runs: `melt dev`" in `melt/docs/design/deploy.md`.
//!
//! The deploy grant, the volume registrations, the two recorded controllers, the repositories each may pull and the
//! replica ceilings, and the spec of a run's first phase ([`database_phase`]). It reads no file and no host: the same
//! spec and relay table give the same plan.
//!
//! This file imports nothing from the rest of the crate and uses only `std`, `serde_json` and `fastenv`, so the tests
//! include it by `#[path]`. The crate stays binary only.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use fastenv::relay::Declared;
use fastenv::socket_grant::Grant;
use fastenv::wire_serve::ControllerGrant;
use serde_json::{json, Value};

/// The principal of `melt deploy`. One principal deploys and stops, because the deployer reuses its persisted session
/// and the server refuses a session another principal opened.
pub const DEPLOY_PRINCIPAL: &str = "melt-deploy";
/// The principal of `melt deploy scheduler`, which runs beside the deploy commands and so is a principal of its own.
pub const SCHEDULER_PRINCIPAL: &str = "melt-scheduler";
/// The byte budget of each volume a run registers.
pub const VOLUME_BYTES: u64 = 4 << 30;
/// The inode budget of each volume a run registers.
pub const VOLUME_INODES: u64 = 200_000;
/// The provider op that reads a prepared job's record. The scheduler binds no CCSD session and never holds it.
pub const ATTEST: &str = "attest";

fn set(v: impl IntoIterator<Item = String>) -> BTreeSet<String> {
    v.into_iter().collect()
}

/// The deploy token's grant, derived from the spec: its deployment, every service and job (and the replica
/// names of a scaled service), every image digest, endpoint and volume it names, the broker volumes of its `database`
/// entries included. A spec with a `scram_verifier` job adds [`ATTEST`]: `melt deploy` reads the job's prepared record before it binds the job's CCSD session.
pub fn grant_for_spec(spec: &Value) -> Grant {
    let mut services = BTreeSet::new();
    let (mut images, mut endpoints, mut mounts) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    for section in ["services", "jobs"] {
        for w in spec[section].as_array().into_iter().flatten() {
            let name = w["name"].as_str().unwrap_or_default().to_owned();
            if let Some(max) = w["scale"]["max"].as_u64() {
                for i in 1..=max.max(1) * 32 {
                    services.insert(format!("{name}-r{i}"));
                }
            }
            services.insert(name);
            if let Some((_, d)) = w["image"].as_str().and_then(|i| i.split_once('@')) {
                images.insert(d.to_owned());
            }
            for k in ["egress", "ingress"] {
                for e in w[k].as_array().into_iter().flatten() {
                    endpoints.insert(e.as_str().unwrap_or_default().to_owned());
                }
            }
            if let Some(v) = w["volumes"].as_object() {
                mounts.extend(v.keys().cloned());
            }
            // Each replica's create mounts the scaled service's lease volume read-only.
            if let Some(v) = w["lease_volume"]["volume"].as_str() {
                mounts.insert(v.to_owned());
            }
            // A broker `database` entry's volume is mounted read-only into its workload.
            let one = w.get("database").into_iter();
            for entry in one.chain(w["databases"].as_array().into_iter().flatten()) {
                if let Some(v) = entry["volume"].as_str() {
                    mounts.insert(v.to_owned());
                }
            }
        }
    }
    if spec.get("queue_api").is_some() {
        endpoints.insert("queue-api".into());
    }
    let attests = section(spec, "jobs").any(|w| !w["scram_verifier"].is_null());
    let ops = [
        "capabilities",
        "status",
        "operation",
        "pull",
        "create",
        "prepare",
        "activate",
        "replace",
        "stop",
        "signal",
        "exec",
        "remove",
        "acquire_controller",
        "renew_controller",
        "reserve_replica",
        "release_replica",
    ];
    Grant {
        ops: set(ops
            .iter()
            .chain(attests.then_some(&ATTEST))
            .map(|s| s.to_string())),
        deployments: set(spec["fastenv"]["deployment"].as_str().map(str::to_owned)),
        services,
        replica_families: Default::default(),
        images,
        endpoints,
        mounts,
        tiers: set(["grant".to_string()]),
        profiles: set(["native-service".to_string(), "native-worker".to_string()]),
        ceilings: [
            ("memory_bytes", 1u64 << 40),
            ("cpus", 64_000),
            ("pids", 65_536),
            ("disk_bytes", 1 << 40),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        mutation_budget: None,
    }
}

/// One volume a run registers on its server before the deploy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevVolume {
    pub name: String,
    /// The principal that owns it. Only a volume's owner may attach it.
    pub owner: &'static str,
    /// Registered shared read-only: other workloads of the owner may mount it read-only.
    pub shared: bool,
    /// The workload whose service scope may write it, `<deployment>/<workload>`.
    pub workload: String,
}

/// What a dev run derives from its spec before it starts anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevPlan {
    /// The deploy token's grant ([`grant_for_spec`]).
    pub grant: Grant,
    pub volumes: Vec<DevVolume>,
    /// The controllers the run's server records, each with its token's grant and the volumes it may register.
    pub controllers: BTreeMap<String, ControllerGrant>,
    /// The repositories of the run's node registry each principal may pull, each without the registry host, which
    /// the run knows only once its registry listens.
    pub image_principals: BTreeMap<String, Vec<String>>,
    /// The replica ceiling of each scaled service.
    pub worker_max: BTreeMap<String, u64>,
}

/// Why a spec and a relay file make no plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanRefusal {
    /// A job or service names an endpoint the relay file does not declare.
    UndeclaredEndpoint(String),
}

impl fmt::Display for PlanRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanRefusal::UndeclaredEndpoint(name) => {
                write!(f, "relay: undeclared endpoint {name}")
            }
        }
    }
}

/// The plan of `spec`, or why `relay` does not carry it.
pub fn plan(spec: &Value, relay: &[Declared]) -> Result<DevPlan, PlanRefusal> {
    for w in section(spec, "jobs").chain(section(spec, "services")) {
        for k in ["egress", "ingress"] {
            for e in w[k].as_array().into_iter().flatten() {
                let entry = e.as_str().unwrap_or_default();
                // An outside endpoint is declared under the name the deploy sends: its host lowercased.
                let name = fastenv::relay::outside_endpoint(entry)
                    .map(|(host, port)| format!("{host}:{port}"))
                    .unwrap_or_else(|_| entry.to_owned());
                if !relay.iter().any(|d| d.name == name) {
                    return Err(PlanRefusal::UndeclaredEndpoint(name));
                }
            }
        }
    }
    let grant = grant_for_spec(spec);
    let volumes = volumes_of(spec);
    let controllers = [DEPLOY_PRINCIPAL, SCHEDULER_PRINCIPAL]
        .into_iter()
        .map(|p| (p.to_owned(), controller(&grant, &volumes, p)))
        .collect();
    let repositories: Vec<String> = set(section(spec, "jobs")
        .chain(section(spec, "services"))
        .filter_map(|w| w["image"].as_str())
        .map(repository))
    .into_iter()
    .collect();
    let image_principals = [DEPLOY_PRINCIPAL, SCHEDULER_PRINCIPAL]
        .into_iter()
        .map(|p| (p.to_owned(), repositories.clone()))
        .collect();
    let worker_max = section(spec, "services")
        .filter_map(|w| Some((w["name"].as_str()?.to_owned(), w["scale"]["max"].as_u64()?)))
        .collect();
    Ok(DevPlan {
        grant,
        volumes,
        controllers,
        image_principals,
        worker_max,
    })
}

/// The spec of a run's first phase, the database alone: each `scram_verifier` job and each service that mounts a
/// volume such a job mounts writable, with no `queue_api`, no `pg_rotation` and no `telemetry_readers`. All else is `spec`'s. `None` when no
/// service mounts such a volume, as for a spec with no `scram_verifier`: it then has no database of its own.
pub fn database_phase(spec: &Value) -> Option<Value> {
    let jobs: Vec<&Value> = section(spec, "jobs")
        .filter(|w| !w["scram_verifier"].is_null())
        .collect();
    let written: BTreeSet<&String> = jobs
        .iter()
        .flat_map(|w| mounts(w))
        .filter(|(_, at)| at["read_only"].as_bool() != Some(true))
        .map(|(volume, _)| volume)
        .collect();
    let services: Vec<&Value> = section(spec, "services")
        .filter(|w| mounts(w).any(|(volume, _)| written.contains(volume)))
        .collect();
    if services.is_empty() {
        return None;
    }
    let mut cut = spec.clone();
    let fields = cut.as_object_mut()?;
    fields.insert("jobs".into(), json!(jobs));
    fields.insert("services".into(), json!(services));
    fields.remove("queue_api");
    fields.remove("pg_rotation");
    fields.remove("telemetry_readers");
    Some(cut)
}

/// The entries of a workload's `volumes` map.
fn mounts(w: &Value) -> impl Iterator<Item = (&String, &Value)> {
    w["volumes"].as_object().into_iter().flatten()
}

/// The entries of the spec's `jobs` or `services`.
fn section<'a>(spec: &'a Value, name: &str) -> impl Iterator<Item = &'a Value> {
    spec[name].as_array().into_iter().flatten()
}

/// The repository path of an image reference: no digest, no tag and no registry host.
fn repository(image: &str) -> String {
    let name = image.split_once('@').map_or(image, |(n, _)| n);
    let last = name.rfind('/').map_or(0, |i| i + 1);
    let name = name[last..].rfind(':').map_or(name, |i| &name[..last + i]);
    match name.split_once('/') {
        Some((host, path)) if host.contains(['.', ':']) || host == "localhost" => path.to_owned(),
        _ => name.to_owned(),
    }
}

/// Every volume the spec names, once. The first rule that names a volume gives its owner and its workload, in this
/// order: a writable mount of an unscaled workload, a read-only mount of one, a mount of a scaled service, a database
/// broker volume, a lease volume. Services come before jobs, so a volume a service and a job both write belongs to the
/// service's scope. A scaled service's volumes and lease volume belong to the scheduler, which creates its replicas.
/// A volume any rule shares (read-only, broker, lease or a scaled service's) is shared.
fn volumes_of(spec: &Value) -> Vec<DevVolume> {
    let all = || section(spec, "services").chain(section(spec, "jobs"));
    let scaled = |w: &Value| !matches!(w["scale"], Value::Null | Value::Bool(false));
    let mut named: Vec<DevVolume> = Vec::new();
    let mut name = |volume: &str, w: &Value, shared: bool, owner: &'static str| match named
        .iter_mut()
        .find(|v| v.name == volume)
    {
        Some(v) => v.shared |= shared,
        None => named.push(DevVolume {
            name: volume.to_owned(),
            owner,
            shared,
            workload: w["name"].as_str().unwrap_or_default().to_owned(),
        }),
    };
    for read_only in [false, true] {
        for w in all().filter(|w| !scaled(w)) {
            for (volume, at) in w["volumes"].as_object().into_iter().flatten() {
                if (at["read_only"].as_bool() == Some(true)) == read_only {
                    name(volume, w, read_only, DEPLOY_PRINCIPAL);
                }
            }
        }
    }
    for w in section(spec, "services").filter(|w| scaled(w)) {
        for volume in w["volumes"].as_object().into_iter().flatten().map(|v| v.0) {
            name(volume, w, true, SCHEDULER_PRINCIPAL);
        }
    }
    for w in all() {
        let one = w.get("database").into_iter();
        for entry in one.chain(w["databases"].as_array().into_iter().flatten()) {
            if let Some(volume) = entry["volume"].as_str() {
                name(volume, w, true, DEPLOY_PRINCIPAL);
            }
        }
    }
    for w in section(spec, "services") {
        if let Some(volume) = w["lease_volume"]["volume"].as_str() {
            name(volume, w, true, SCHEDULER_PRINCIPAL);
        }
    }
    named
}

/// The server's record of `principal`: its token carries `grant`, and it may register the volumes it owns.
fn controller(grant: &Grant, volumes: &[DevVolume], principal: &str) -> ControllerGrant {
    let owned: Vec<String> = volumes
        .iter()
        .filter(|v| v.owner == principal)
        .map(|v| v.name.clone())
        .collect();
    let ceiling = |n: u64| (!owned.is_empty()).then_some(n);
    let mut ops = grant.ops.clone();
    if principal != DEPLOY_PRINCIPAL {
        ops.remove(ATTEST);
    }
    ControllerGrant {
        ops,
        deployments: grant.deployments.clone(),
        services: grant.services.clone(),
        replica_families: grant.replica_families.clone(),
        images: grant.images.clone(),
        endpoints: grant.endpoints.clone(),
        mounts: grant.mounts.clone(),
        profiles: grant.profiles.clone(),
        tiers: grant.tiers.clone(),
        ceilings: grant.ceilings.clone(),
        mutation_budget: grant.mutation_budget,
        job_prefix: None,
        job_max_ttl_secs: None,
        volume_max_bytes: ceiling(VOLUME_BYTES),
        volume_max_inodes: ceiling(VOLUME_INODES),
        volume_prefixes: owned,
    }
}

impl DevPlan {
    /// The plan as JSON, for a reader and for the committed fixture.
    // The tests that include this file read it. The binary does not.
    #[allow(dead_code)]
    pub fn to_json(&self) -> Value {
        let grant = |g: &Grant| serde_json::to_value(g).expect("a grant is plain data");
        let volumes: Vec<Value> = self
            .volumes
            .iter()
            .map(|v| {
                json!({"name": v.name, "owner": v.owner, "shared": v.shared, "workload": v.workload})
            })
            .collect();
        let controllers: serde_json::Map<String, Value> = self
            .controllers
            .iter()
            .map(|(p, c)| {
                let record = json!({
                    "grant": grant(&c.grant()),
                    "volume_prefixes": c.volume_prefixes,
                    "volume_max_bytes": c.volume_max_bytes,
                    "volume_max_inodes": c.volume_max_inodes,
                });
                (p.clone(), record)
            })
            .collect();
        json!({
            "grant": grant(&self.grant),
            "volumes": volumes,
            "controllers": controllers,
            "image_principals": self.image_principals,
            "worker_max": self.worker_max,
        })
    }
}
