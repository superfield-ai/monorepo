//! The integrated native foundation service (feature `fastenv-seam-services`).
//!
//! One place that says which foundation mechanisms the real version 1 server has wired, derived from the
//! server it observes and never from a claim. It publishes exact supported and refused capabilities, and it
//! decides whether a recorded run can count as a native foundation pass.
//!
//! What is real: [`observe`] reads a live [`Server`] (its capabilities, its configuration and its restart
//! recovery). What is not: it runs no case and starts no process. A wired integration observed here is
//! advisory wiring evidence. Only a run on a protected grant host, recorded as a
//! [`FoundationRun`](crate::conformance::foundation::FoundationRun), can count for acceptance, and
//! [`accept`] refuses every run and every observation that omits an integration or claims completeness it
//! does not have.
//!
//! Image admission, fenced volumes and telemetry are wired in `wire_server` and are supported only
//! when the operator configures them (`Config::images`, `Config::volumes`, `Config::telemetry`).
//! Wired today: the authenticated client gate, the lifecycle on the durable journal, the event stream,
//! controller reservations (when a replica ceiling is configured), the declared network and health relay
//! (when a relay table is configured), and restart cleanup. An integration whose configuration is absent
//! is refused as unsupported, never defaulted on. The
//! `native-worker`, `native-agent-proxy`, `native-service` and `ci-isolated` profiles stay gated by their
//! own features: a foundation pass never publishes them.

// Plan: fastenv-seam-services
// Intent: honest integrated foundation: observe the real server, publish exact supported and refused
//         capabilities, refuse an omitted integration or forged profile completeness.
//         Image admission (`LiveImageAdmission`), operator volumes (`Config::volumes`) and a collector
//         (`Config::telemetry`) are wired into `wire_server`'s `prepare`, `activate`, `stop` and `remove`.
// Status: observation, publication and acceptance are implemented and tested, including the defeat run.
//         An integration is published as supported only when its configuration is present on the server.
//         No Native provider run on a grant host exists, so no foundation pass is claimed.
// Plan: fastenv-launcher-job-root-and-volume-mounts
// Status: the pinned tree is chosen as the job's root (`ImageAdmission::job_root`) and `authorized-images`
//         and `fenced-volumes` are published only when the launcher mounts. The kernel mount is advisory
//         until a grant-host run.

use crate::conformance::foundation::{
    FoundationContract, FoundationRefusal, FoundationRun, NATIVE_FOUNDATION,
};
use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::backend::ImageRef;
use crate::layer_cache::{ExpansionLimits, LayerCache, PinnedLayer};
use crate::registry_source::{
    DescriptorTransport, LiveRegistrySource, Preparation, RegistryAuthority, RegistryEnrollment,
};
use crate::socket_grant::AdmittedAuthority;
use crate::wire_server::{ImageAdmission, Server, SERVED_CONTROLLER_OPERATIONS, SERVED_MUTATIONS};

/// The integrations the foundation requires, in the order of the acceptance criterion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Integration {
    AuthenticatedClient,
    AuthorizedImages,
    LifecycleJournal,
    Streams,
    ControllerReservations,
    NetworkAndHealth,
    FencedVolumes,
    Telemetry,
    Cleanup,
}

impl Integration {
    pub const ALL: [Integration; 9] = [
        Integration::AuthenticatedClient,
        Integration::AuthorizedImages,
        Integration::LifecycleJournal,
        Integration::Streams,
        Integration::ControllerReservations,
        Integration::NetworkAndHealth,
        Integration::FencedVolumes,
        Integration::Telemetry,
        Integration::Cleanup,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Integration::AuthenticatedClient => "authenticated-client",
            Integration::AuthorizedImages => "authorized-images",
            Integration::LifecycleJournal => "lifecycle-journal",
            Integration::Streams => "streams",
            Integration::ControllerReservations => "controller-reservations",
            Integration::NetworkAndHealth => "network-and-health",
            Integration::FencedVolumes => "fenced-volumes",
            Integration::Telemetry => "telemetry",
            Integration::Cleanup => "cleanup",
        }
    }
}

/// What observing the server found for one integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wiring {
    /// The server serves it. The label says what the observation can prove: it is always `advisory`
    /// from [`observe`], because reading a configuration is not a protected run.
    Wired { evidence: &'static str },
    /// Not served. Refused as unsupported, with the reason.
    Unwired { reason: String },
}

impl Wiring {
    pub fn is_wired(&self) -> bool {
        matches!(self, Wiring::Wired { .. })
    }
}

/// The observation of one server: every integration, and the profiles it advertises.
#[derive(Debug, Clone)]
pub struct Observation {
    pub integrations: Vec<(Integration, Wiring)>,
    /// Profiles the server's capabilities advertise as passed.
    pub advertised_profiles: Vec<String>,
}

const ADVISORY: &str = "advisory";

fn wired() -> Wiring {
    Wiring::Wired { evidence: ADVISORY }
}

fn unwired(reason: &str) -> Wiring {
    Wiring::Unwired {
        reason: reason.to_owned(),
    }
}

/// Read what a real server has wired. A capability the server does not advertise is unwired.
pub fn observe(server: &Server) -> Observation {
    let caps = server.capabilities();
    let cfg = server.config();
    let integrations = Integration::ALL
        .iter()
        .map(|&i| {
            let w = match i {
                // `Server::open` always builds the socket grant authority, and `answer` refuses a
                // principal it does not enroll.
                Integration::AuthenticatedClient => wired(),
                Integration::AuthorizedImages => {
                    if cfg.images.is_some() && !server.launcher_mounts() {
                        unwired("the launcher mounts no job root, so every admitted image is refused at prepare")
                    } else if cfg.images.is_some() {
                        wired()
                    } else {
                        unwired("no image admission is configured, so prepare admits an image by form only")
                    }
                }
                Integration::LifecycleJournal => {
                    if caps.durable_operations
                        && caps.generations
                        && SERVED_MUTATIONS
                            .iter()
                            .all(|m| caps.operations.iter().any(|o| o == m))
                    {
                        wired()
                    } else {
                        unwired("the server does not advertise every lifecycle mutation on a durable journal with generations")
                    }
                }
                Integration::Streams => {
                    if caps.events {
                        wired()
                    } else {
                        unwired("the event stream is not advertised")
                    }
                }
                Integration::ControllerReservations => {
                    if !SERVED_CONTROLLER_OPERATIONS.is_empty() && !cfg.worker_max.is_empty() {
                        wired()
                    } else {
                        unwired("no worker type has an operator replica ceiling, so no reservation can be admitted")
                    }
                }
                Integration::NetworkAndHealth => {
                    if cfg.relay.is_some()
                        && (!caps.ingress_endpoints.is_empty() || !caps.health_endpoints.is_empty())
                    {
                        wired()
                    } else {
                        unwired("no relay table declares an ingress or health endpoint, so a job has loopback only")
                    }
                }
                Integration::FencedVolumes => {
                    if cfg.volumes.is_some() && !server.launcher_mounts() {
                        unwired("the launcher mounts no volume, so a spec that names one is refused at prepare")
                    } else if cfg.volumes.is_some() {
                        wired()
                    } else {
                        unwired("no operator volumes are configured, so a spec that names one is refused")
                    }
                }
                Integration::Telemetry => {
                    if cfg.telemetry.is_some() {
                        wired()
                    } else {
                        unwired("no collector is configured, so no signal is exported")
                    }
                }
                // `Server::open` runs `recovery::reconcile` and enrolls deadlines before it serves.
                Integration::Cleanup => wired(),
            };
            (i, w)
        })
        .collect();
    Observation {
        integrations,
        advertised_profiles: caps.profiles.clone(),
    }
}

/// The exact capabilities a foundation observation publishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// Integrations observed wired, each with its evidence label.
    pub supported: Vec<(&'static str, &'static str)>,
    /// Everything refused as unsupported, with the reason: unwired integrations first, then the four
    /// profiles a foundation never publishes.
    pub refused: Vec<(String, String)>,
}

/// Publish what was observed. A profile is never in `supported`: the downstream profiles are refused
/// here by name with the reason that their own features gate them.
pub fn publish(obs: &Observation) -> Published {
    let mut supported = vec![];
    let mut refused = vec![];
    for (i, w) in &obs.integrations {
        match w {
            Wiring::Wired { evidence } => supported.push((i.name(), *evidence)),
            Wiring::Unwired { reason } => refused.push((i.name().to_owned(), reason.clone())),
        }
    }
    for p in NATIVE_FOUNDATION.never_claimed_profiles {
        refused.push((
            format!("profile:{p}"),
            "gated by its own feature: a foundation pass never publishes it".to_owned(),
        ));
    }
    Published { supported, refused }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptanceRefusal {
    /// A required integration is absent from the observation (omitted) or observed unwired.
    IntegrationMissing { integration: Integration },
    IntegrationUnwired {
        integration: Integration,
        reason: String,
    },
    /// The server advertises a profile the foundation never claims: completeness it has not shown.
    ProfileAdvertised { profile: String },
    /// The recorded run is refused by the foundation contract.
    Run(FoundationRefusal),
}

/// Every reason the foundation cannot be accepted. It never returns an accepted state: an empty list
/// means only that no reason to refuse was found. The observation must have every integration and the
/// run must satisfy the contract. A fixture, a library or a refused feature never produces an empty list.
pub fn accept(
    contract: &FoundationContract,
    obs: &Observation,
    run: &FoundationRun,
) -> Vec<AcceptanceRefusal> {
    let mut out = vec![];
    for i in Integration::ALL {
        match obs.integrations.iter().find(|(x, _)| *x == i) {
            None => out.push(AcceptanceRefusal::IntegrationMissing { integration: i }),
            Some((_, Wiring::Unwired { reason })) => {
                out.push(AcceptanceRefusal::IntegrationUnwired {
                    integration: i,
                    reason: reason.clone(),
                })
            }
            Some((_, Wiring::Wired { .. })) => {}
        }
    }
    for p in &obs.advertised_profiles {
        if contract.never_claimed_profiles.contains(&p.as_str()) {
            out.push(AcceptanceRefusal::ProfileAdvertised { profile: p.clone() });
        }
    }
    out.extend(
        contract
            .refusals(run)
            .into_iter()
            .map(AcceptanceRefusal::Run),
    );
    out
}

/// Image admission over the authorized layer cache and the live registry source: the one
/// `ImageAdmission` the server uses. A pin is held for the incarnation from `prepare` until it ends.
pub struct LiveImageAdmission<T: DescriptorTransport> {
    pub cache: LayerCache,
    pub source: LiveRegistrySource<T>,
    pub authority: RegistryAuthority,
    /// The policy revision callers are authorized under. An input, as in `registry_source`.
    pub policy_revision: u64,
    pub limits: ExpansionLimits,
    pins: Mutex<BTreeMap<String, PinnedLayer>>,
}

impl<T: DescriptorTransport> LiveImageAdmission<T> {
    pub fn new(
        cache: LayerCache,
        source: LiveRegistrySource<T>,
        authority: RegistryAuthority,
        policy_revision: u64,
        limits: ExpansionLimits,
    ) -> Self {
        LiveImageAdmission {
            cache,
            source,
            authority,
            policy_revision,
            limits,
            pins: Mutex::new(BTreeMap::new()),
        }
    }

    /// The incarnations that hold a pin now.
    pub fn holders(&self) -> Vec<String> {
        self.pins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect()
    }
}

impl<T: DescriptorTransport + Send + Sync> ImageAdmission for LiveImageAdmission<T> {
    fn admit(
        &self,
        who: &AdmittedAuthority,
        image: &ImageRef,
        holder: &str,
        now_secs: u64,
    ) -> Result<(), String> {
        let prep = Preparation::new(&self.cache, &self.source, &self.authority);
        let pin = prep
            .prepare(
                who,
                image,
                holder,
                self.policy_revision,
                self.limits,
                now_secs,
            )
            .map_err(|e| e.name().to_owned())?;
        self.pins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(holder.to_owned(), pin);
        Ok(())
    }

    fn recheck(&self, holder: &str) -> Result<(), String> {
        let g = self.pins.lock().unwrap_or_else(|p| p.into_inner());
        match g.get(holder) {
            // An incarnation prepared by an earlier daemon has no pin here: it was never admitted by
            // this one, and nothing is assumed.
            None => Err("pin-lost: no image pin is held for this incarnation".to_owned()),
            Some(p) => self.cache.recheck(p).map_err(|e| e.name().to_owned()),
        }
    }

    fn job_root(&self, holder: &str, verify: bool) -> Result<Option<std::path::PathBuf>, String> {
        let g = self.pins.lock().unwrap_or_else(|p| p.into_inner());
        let Some(p) = g.get(holder) else {
            return Err("pin-lost: no image pin is held for this incarnation".to_owned());
        };
        if verify {
            self.cache.recheck(p).map_err(|e| e.name().to_owned())?;
        }
        Ok(Some(p.tree().to_path_buf()))
    }

    fn enroll_controller(&self, principal: &str, repositories: &[&str]) -> Result<(), String> {
        self.authority
            .enroll(RegistryEnrollment::controller(principal, repositories))
            .map_err(|e| e.name().to_owned())
    }

    fn release(&self, holder: &str) {
        let pin = self
            .pins
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(holder);
        if let Some(p) = pin {
            let _ = self.cache.release(&p);
        }
    }
}
