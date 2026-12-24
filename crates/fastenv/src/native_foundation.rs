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
// Plan: fastenv-native-service-profile-proven
// Status: the profile-evidence gate (`proven_profile`, `accept_profiles`) is implemented and tested,
//         with its defeat runs (`tests/native_service_profile.rs`). A server advertises `native-service`
//         only on a recorded passing run (`throwaway::Integrations::profile_evidence`). The run of
//         6 November 2026 passed every required case at grant tier on a developer host: advisory.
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
use crate::layer_cache::{DescriptorSource, ExpansionLimits, LayerCache, PinnedLayer};
use crate::registry_source::{Preparation, RegistryAuthority, RegistryEnrollment, RegistryGrant};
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

/// Log why image admission refused, with the detail the refusal's stable name drops (which tree entry
/// differs, the I/O error, the bound that was passed), and return the name.
fn refused_image(step: &str, holder: &str, name: &str, detail: &dyn std::fmt::Display) -> String {
    tracing::warn!(step, incarnation = holder, reason = name, detail = %detail, "image admission refused");
    name.to_owned()
}

/// No pin is held for the incarnation: logged like every refusal of admission, and named in full.
fn pin_lost(step: &str, holder: &str) -> String {
    let name = "pin-lost: no image pin is held for this incarnation";
    tracing::warn!(
        step,
        incarnation = holder,
        reason = name,
        "image admission refused"
    );
    name.to_owned()
}

/// Image admission over the authorized layer cache and the live registry source: the one
/// `ImageAdmission` the server uses. A pin is held for the incarnation from `prepare` until it ends.
pub struct LiveImageAdmission<S: DescriptorSource<Grant = RegistryGrant>> {
    pub cache: LayerCache,
    pub source: S,
    pub authority: RegistryAuthority,
    /// The policy revision callers are authorized under. An input, as in `registry_source`.
    pub policy_revision: u64,
    pub limits: ExpansionLimits,
    pins: Mutex<BTreeMap<String, PinnedLayer>>,
}

impl<S: DescriptorSource<Grant = RegistryGrant>> LiveImageAdmission<S> {
    pub fn new(
        cache: LayerCache,
        source: S,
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

impl<S: DescriptorSource<Grant = RegistryGrant> + Send + Sync> ImageAdmission
    for LiveImageAdmission<S>
{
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
            .map_err(|e| refused_image("admit", holder, e.name(), &e))?;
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
            None => Err(pin_lost("recheck", holder)),
            Some(p) => self
                .cache
                .recheck(p)
                .map_err(|e| refused_image("recheck", holder, e.name(), &e)),
        }
    }

    fn job_root(&self, holder: &str, verify: bool) -> Result<Option<std::path::PathBuf>, String> {
        let g = self.pins.lock().unwrap_or_else(|p| p.into_inner());
        let Some(p) = g.get(holder) else {
            return Err(pin_lost("job-root", holder));
        };
        if verify {
            self.cache
                .recheck(p)
                .map_err(|e| refused_image("job-root", holder, e.name(), &e))?;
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

// ---- the profile-evidence gate (feature `fastenv-native-service-profile-proven`) -----------------
//
// A server advertises a downstream profile only on a recorded `Native` run of that profile that passed.
// "Passed" is read from the run itself and from this host now, never from a claim: the report's own
// self-validation holds, its verdict is `supported` with every case the catalog requires executed, and
// its fastenv-ns receipt re-verifies against the launcher it names on this boot. The evidence is
// advisory developer-host evidence: the subject is never `protected`, so it is never grant proof.
// Canonical text: "The native-service profile gate, as implemented" in `docs/service-seam.md`.

/// The profiles a recorded run can make a server advertise. Every other profile the foundation never
/// claims stays refused by name, whatever run is offered for it.
pub const PROVABLE_PROFILES: [&str; 1] = ["native-service"];

/// The profile every version 1 server advertises by default (`wire_server::Config::new`). It needs no
/// recorded run here: the gate covers only what a run adds.
pub const DEFAULT_PROFILE: &str = "native-worker";

/// What stands behind a profile on one live server. Advertised is not proven: the default profile is served with no
/// recorded run, and its catalog still holds cases with no body, so no run of it could pass today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileStanding {
    /// The server does not advertise it. A job that asks for it is refused.
    NotServed,
    /// Advertised by default, with no recorded run. A job runs, and nothing it shows is proof.
    ServedUnproven,
    /// Advertised, and a server advertises it only on a run that passed the gate above.
    ServedOnRecordedRun,
}

/// The standing of `profile` where a server advertises `advertised`.
pub fn profile_standing(advertised: &[String], profile: &str) -> ProfileStanding {
    if !advertised.iter().any(|p| p == profile) {
        ProfileStanding::NotServed
    } else if PROVABLE_PROFILES.contains(&profile) {
        ProfileStanding::ServedOnRecordedRun
    } else {
        ProfileStanding::ServedUnproven
    }
}

/// Why a profile is not advertised, or why an advertised profile is not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileRefusal {
    /// The profile is not one a recorded run can make a server advertise.
    NotProvable { profile: String },
    /// A profile is advertised with no recorded run of it.
    NoRun { profile: String },
    /// The recorded run is not readable as a native run.
    Unreadable { why: String },
    /// The report overclaims: [`crate::conformance::Report::validate`] refused it.
    Overclaim { detail: String },
    /// The report's verdict is not `supported`.
    NotSupported { verdict: String },
    /// A case the catalog requires for the profile is absent or did not execute.
    CaseNotExecuted { id: String, outcome: String },
    /// The native subject or its receipt is refused: [`crate::conformance::native::admit`].
    Receipt { detail: String },
    /// The receipt names another launcher than the server's own.
    LauncherDiffers { receipt: String, server: String },
}

impl ProfileRefusal {
    /// The short name a test prints and asserts on.
    pub fn name(&self) -> &'static str {
        match self {
            ProfileRefusal::NotProvable { .. } => "not-provable",
            ProfileRefusal::NoRun { .. } => "no-run",
            ProfileRefusal::Unreadable { .. } => "unreadable",
            ProfileRefusal::Overclaim { .. } => "overclaim",
            ProfileRefusal::NotSupported { .. } => "not-supported",
            ProfileRefusal::CaseNotExecuted { .. } => "case-not-executed",
            ProfileRefusal::Receipt { .. } => "receipt",
            ProfileRefusal::LauncherDiffers { .. } => "launcher-differs",
        }
    }
}

impl std::fmt::Display for ProfileRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "profile evidence refused ({}): ", self.name())?;
        match self {
            ProfileRefusal::NotProvable { profile } => write!(
                f,
                "{profile} is not a profile a recorded run can make a server advertise (only {})",
                PROVABLE_PROFILES.join(", ")
            ),
            ProfileRefusal::NoRun { profile } => write!(
                f,
                "{profile} is advertised with no recorded passing run of it: completeness it has not shown"
            ),
            ProfileRefusal::Unreadable { why } => f.write_str(why),
            ProfileRefusal::Overclaim { detail } => write!(f, "the report overclaims: {detail}"),
            ProfileRefusal::NotSupported { verdict } => {
                write!(f, "the report's verdict is {verdict}, not supported")
            }
            ProfileRefusal::CaseNotExecuted { id, outcome } => {
                write!(f, "required case {id} did not execute: {outcome}")
            }
            ProfileRefusal::Receipt { detail } => f.write_str(detail),
            ProfileRefusal::LauncherDiffers { receipt, server } => write!(
                f,
                "the receipt names launcher {receipt} but the server launches with {server}"
            ),
        }
    }
}

impl std::error::Error for ProfileRefusal {}

/// The profile `run` proves, or every reason it does not. `launcher` is the fastenv-ns the server that
/// would advertise the profile launches with; `None` checks the run alone. Nothing here runs a case:
/// the run was recorded by the catalog runner against a real server.
pub fn proven_profile(
    run: &crate::conformance::native::NativeRun,
    launcher: Option<&std::path::Path>,
) -> Result<String, Vec<ProfileRefusal>> {
    use crate::conformance::{Verdict, CATALOG};
    let report = &run.report;
    let profile = report.profile.clone();
    let mut out = vec![];
    if !PROVABLE_PROFILES.contains(&profile.as_str()) {
        out.push(ProfileRefusal::NotProvable {
            profile: profile.clone(),
        });
    }
    out.extend(
        report
            .validate()
            .into_iter()
            .map(|o| ProfileRefusal::Overclaim {
                detail: format!("{:?}: {}", o.code, o.detail),
            }),
    );
    if report.verdict != Verdict::Supported || !report.claims.profile_supported {
        out.push(ProfileRefusal::NotSupported {
            verdict: format!("{:?}", report.verdict),
        });
    }
    for spec in CATALOG
        .iter()
        .filter(|c| c.profiles.contains(&profile.as_str()))
    {
        match report.result(spec.id) {
            Some(r) if r.outcome.executed() => {}
            Some(r) => out.push(ProfileRefusal::CaseNotExecuted {
                id: spec.id.to_owned(),
                outcome: format!("{:?}", r.outcome),
            }),
            None => out.push(ProfileRefusal::CaseNotExecuted {
                id: spec.id.to_owned(),
                outcome: "absent from the run".to_owned(),
            }),
        }
    }
    out.extend(run.refusals().into_iter().map(|r| ProfileRefusal::Receipt {
        detail: r.to_string(),
    }));
    if let Some(l) = launcher {
        if run.evidence.launcher != l {
            out.push(ProfileRefusal::LauncherDiffers {
                receipt: run.evidence.launcher.display().to_string(),
                server: l.display().to_string(),
            });
        }
    }
    if out.is_empty() {
        Ok(profile)
    } else {
        Err(out)
    }
}

/// Read a recorded run (`NativeRun::write_to`) from `path` and gate it ([`proven_profile`]).
pub fn proven_profile_from(
    path: &std::path::Path,
    launcher: Option<&std::path::Path>,
) -> Result<String, Vec<ProfileRefusal>> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        vec![ProfileRefusal::Unreadable {
            why: format!("{}: {e}", path.display()),
        }]
    })?;
    let run: crate::conformance::native::NativeRun = serde_json::from_str(&text).map_err(|e| {
        vec![ProfileRefusal::Unreadable {
            why: format!("{}: {e}", path.display()),
        }]
    })?;
    proven_profile(&run, launcher)
}

/// Every reason the profiles a server advertises are not accepted. Each advertised profile other than
/// [`DEFAULT_PROFILE`] needs a recorded run in `runs` that [`proven_profile`] passes. A profile forged
/// into a server's capabilities with no run, or with a run that does not pass, is refused by name. An
/// empty list means only that no reason to refuse was found; it is never grant proof.
pub fn accept_profiles(
    advertised: &[String],
    runs: &[crate::conformance::native::NativeRun],
    launcher: Option<&std::path::Path>,
) -> Vec<ProfileRefusal> {
    let mut out = vec![];
    for p in advertised {
        if p == DEFAULT_PROFILE {
            continue;
        }
        if !PROVABLE_PROFILES.contains(&p.as_str()) {
            out.push(ProfileRefusal::NotProvable { profile: p.clone() });
            continue;
        }
        let mine: Vec<_> = runs.iter().filter(|r| &r.report.profile == p).collect();
        if mine.is_empty() {
            out.push(ProfileRefusal::NoRun { profile: p.clone() });
            continue;
        }
        if !mine.iter().any(|r| proven_profile(r, launcher).is_ok()) {
            for r in mine {
                if let Err(e) = proven_profile(r, launcher) {
                    out.extend(e);
                }
            }
        }
    }
    out
}
