//! Profile-level conformance for the runtime backend contract
//! (feature `fastenv-runtime-conformance`).
//!
//! One suite runs against any [`Harness`]: the journal-backed fixture in
//! [`fixture`], melt's `LocalProvider`, and later the `Native` and `Docker`
//! providers. A run selects an explicit provider and profile, runs the cases
//! the profile requires, and records every outcome in a [`Report`]. The report
//! keeps four things apart that a pass/fail count would blur:
//!
//! - a case that **asserted** behavior (the feature ran and its checks held),
//! - a case that was **refused** correctly (the provider denied a request it
//!   does not support, so the profile is *unsupported*, not executed),
//! - a case that was **skipped** because a host prerequisite is absent (it is
//!   declared in `ci/skips.tsv` with its reason), or **not covered** because
//!   no code exists yet to test it, or **unknown**,
//! - a case that **failed**.
//!
//! [`Report::validate`] is the suite's self-validation. It rejects the three
//! overclaims the design names: a retry-identity case removed from the run, a
//! weaker tier relabeled as the grant tier, and a refusal counted as the
//! execution of a required feature.
//!
//! Canonical documents: `docs/technical/runtime-architecture/11-testing.md`
//! and the "Conformance suite" section of `crates/fastenv/docs/service-seam.md`.
//! Nothing here is grant-tier proof. Only a `Native` provider run on a protected
//! grant host can produce that. The `Native` provider is [`native`]: the wire
//! client against a real throwaway server, with grant evidence observed from its
//! fastenv-ns. A developer-host run of it is never protected, so it never claims
//! grant proof.

mod cases;
pub mod cases_identity;
#[cfg(feature = "docker")]
pub mod docker;
pub mod fixture;
// Hero Pass proposals (inert record shapes; see docs/prototypes/hero-pass/coverage.md).
pub mod acceptance;
pub mod foundation;
pub mod native;
pub mod registry_stand_in;
pub mod release;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backend::{
    Backend, BackendError, Capabilities, ImageRef, IncarnationId, Limits, NetworkAdmission,
    Refusal, Scope,
};
use crate::journal::{Fault, Point};

pub use cases::CATALOG;

/// The version of the report format.
pub const REPORT_VERSION: u32 = 1;

/// The deployment profiles of chapter 5, plus the executable subset the suite
/// can already run.
pub const PROFILES: [&str; 7] = [
    CORE_PROFILE,
    "native-worker",
    "native-agent-proxy",
    "native-service",
    "native-nested",
    "local-app",
    "ci-isolated",
];

/// The executable contract subset: exactly the cases that run today. It is not
/// a deployment profile and gives no eligibility for one. A provider that passes
/// it has shown the contract's identity, lifecycle, recovery and event rules,
/// nothing about isolation.
pub const CORE_PROFILE: &str = "contract-v1-core";

// ---- the subject ------------------------------------------------------------

/// What kind of provider produced the evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// A test fixture with no isolation at all.
    Fixture,
    /// Melt's root launcher behind `LocalProvider`.
    LocalLauncher,
    /// The Docker adapter, or the `trusted` behavior it stands in for.
    Docker,
    /// The native backend, a client of the fastenv socket.
    Native,
}

impl ProviderKind {
    /// The strongest evidence this kind of provider can ever produce.
    pub fn ceiling(self) -> EvidenceTier {
        match self {
            ProviderKind::Fixture => EvidenceTier::Fixture,
            ProviderKind::LocalLauncher => EvidenceTier::LocalLauncher,
            ProviderKind::Docker => EvidenceTier::Docker,
            ProviderKind::Native => EvidenceTier::Grant,
        }
    }
}

/// What the evidence can prove, weakest first. Only `Grant` is grant-tier proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceTier {
    Fixture,
    LocalLauncher,
    Docker,
    Grant,
}

/// The host a run happened on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub kernel: String,
    pub arch: String,
    pub hostname: String,
    pub uid: u32,
    /// The fastenv host grant is installed and its probe passes.
    pub host_grant: bool,
}

impl HostInfo {
    /// Read the host. A value the kernel does not give is `unknown`, never guessed.
    pub fn observe() -> HostInfo {
        let read = |p: &str| {
            std::fs::read_to_string(p)
                .map(|s| s.trim().to_owned())
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".to_owned())
        };
        HostInfo {
            kernel: read("/proc/sys/kernel/osrelease"),
            arch: std::env::consts::ARCH.to_owned(),
            hostname: read("/proc/sys/kernel/hostname"),
            uid: unsafe { libc::geteuid() },
            host_grant: std::env::var("FASTENV_HOST_GRANT").as_deref() == Ok("1")
                && crate::grant::probe().is_ok(),
        }
    }
}

/// Who is under test, exactly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subject {
    pub provider: String,
    pub kind: ProviderKind,
    /// The tier the evidence supports. `grant` only with grant evidence. The
    /// tiers a provider *advertises* are in the report's capabilities.
    pub tier_label: String,
    pub evidence: EvidenceTier,
    pub backend_version: u32,
    /// A protected runner produced this evidence. Developer-host runs are advisory.
    pub protected: bool,
    pub host: HostInfo,
}

// ---- cases and outcomes -----------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseKind {
    /// Behavior the provider must show. A refusal of it makes the profile unsupported.
    Positive,
    /// A request that must be denied before any side effect.
    Refusal,
}

/// Why a case could not report an outcome. The runner turns each into an [`Outcome`].
#[derive(Debug)]
pub enum CaseError {
    /// The provider refused a request the case needs. The profile is unsupported.
    Refused(Refusal),
    /// The case cannot run on this host. It is declared in `ci/skips.tsv`.
    Skip(String),
    /// The harness cannot observe or inject what the case needs.
    NotObservable(String),
    /// The outcome of something the case did is unknown.
    Unknown(String),
    /// An assertion did not hold.
    Fail(String),
}

impl From<BackendError> for CaseError {
    fn from(e: BackendError) -> CaseError {
        match e {
            BackendError::Refused(r) => CaseError::Refused(r),
            other => CaseError::Fail(format!("unexpected backend error: {other}")),
        }
    }
}

pub type CaseResultFn = fn(&Ctx) -> Result<(), CaseError>;

/// One entry of the catalog.
pub struct CaseSpec {
    pub id: &'static str,
    /// The row of the scenario table in `11-testing.md`.
    pub area: &'static str,
    pub kind: CaseKind,
    /// Profiles that require this case.
    pub profiles: &'static [&'static str],
    /// The runnable body, or `None` when no code exists to test yet.
    pub run: Option<CaseResultFn>,
    /// The positive case needs the profile to be advertised before it can run.
    pub needs_profile: bool,
    /// For a case with no body: why, and which plan feature owns closing it.
    pub gap: Option<Gap>,
}

#[derive(Debug, Clone, Copy)]
pub struct Gap {
    pub reason: &'static str,
    pub owner: &'static str,
}

/// What one case did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// The feature ran and every check held.
    Asserted {
        assertions: u32,
    },
    /// A negative case: the request was denied before any side effect.
    RefusalVerified {
        assertions: u32,
    },
    /// The provider refused a feature a positive case required. The profile
    /// is unsupported. This is not an execution of the feature.
    RefusedUnsupported {
        missing: String,
    },
    /// A host prerequisite is absent. Declared in `ci/skips.tsv`.
    Skipped {
        reason: String,
    },
    /// No code exists to test it, or the harness cannot observe it.
    NotCovered {
        reason: String,
        owner: String,
    },
    /// The outcome is not known.
    Unknown {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

impl Outcome {
    /// True for a case whose checks ran and held.
    pub fn executed(&self) -> bool {
        matches!(
            self,
            Outcome::Asserted { .. } | Outcome::RefusalVerified { .. }
        )
    }
    pub fn assertions(&self) -> u32 {
        match self {
            Outcome::Asserted { assertions } | Outcome::RefusalVerified { assertions } => {
                *assertions
            }
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseResult {
    pub id: String,
    pub area: String,
    pub kind: CaseKind,
    #[serde(flatten)]
    pub outcome: Outcome,
}

// ---- the verdict ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// Every required case asserted or verified its refusal.
    Supported,
    /// The provider refused a required feature. The capability names are listed.
    Unsupported { missing: Vec<String> },
    /// Some required case was skipped, not covered or unknown. Nothing is claimed.
    Incomplete { open: Vec<String> },
    /// A case failed.
    Failed { cases: Vec<String> },
}

/// What the report claims. [`Report::assemble`] derives both from the results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub profile_supported: bool,
    /// Grant-tier isolation is proven. Needs grant evidence, a native provider,
    /// a protected runner, a grant host and a supported profile.
    pub grant_proof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub required: usize,
    pub executed: usize,
    pub assertions: u32,
    pub refused_unsupported: usize,
    pub skipped: usize,
    pub not_covered: usize,
    pub unknown: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub version: u32,
    pub profile: String,
    pub subject: Subject,
    /// The capability set the provider reported, exactly.
    pub capabilities: Option<Capabilities>,
    pub results: Vec<CaseResult>,
    pub counts: Counts,
    pub verdict: Verdict,
    pub claims: Claims,
    /// What this run's faults actually were. A statement of method, not a claim.
    pub method: Vec<String>,
}

impl Report {
    /// Build a report from results. Counts, verdict and claims are derived here
    /// and re-derived by [`Report::validate`].
    pub fn assemble(
        profile: &str,
        subject: Subject,
        capabilities: Option<Capabilities>,
        results: Vec<CaseResult>,
        method: Vec<String>,
    ) -> Report {
        let counts = count(&results);
        let verdict = verdict_of(&results);
        let claims = claims_of(&subject, &verdict);
        Report {
            version: REPORT_VERSION,
            profile: profile.to_owned(),
            subject,
            capabilities,
            results,
            counts,
            verdict,
            claims,
            method,
        }
    }

    pub fn result(&self, id: &str) -> Option<&CaseResult> {
        self.results.iter().find(|r| r.id == id)
    }

    /// The cases that skipped, with their reasons.
    pub fn skips(&self) -> Vec<(&str, &str)> {
        self.results
            .iter()
            .filter_map(|r| match &r.outcome {
                Outcome::Skipped { reason } => Some((r.id.as_str(), reason.as_str())),
                _ => None,
            })
            .collect()
    }

    /// Append every skip to `FORGE_TEST_SKIP_LOG`, under the calling test's name.
    /// The protocol is `forge_test_skip`'s: runtime code links no ctl crate.
    pub fn record_skips(&self, krate: &str) {
        for (id, reason) in self.skips() {
            record_skip(krate, &format!("conformance case {id}: {reason}"));
        }
    }

    /// One line per case for a run log.
    pub fn summary(&self) -> String {
        let mut s = format!(
            "conformance: provider={} kind={:?} tier={} evidence={:?} version={} profile={} kernel={} arch={} protected={}\n",
            self.subject.provider,
            self.subject.kind,
            self.subject.tier_label,
            self.subject.evidence,
            self.subject.backend_version,
            self.profile,
            self.subject.host.kernel,
            self.subject.host.arch,
            self.subject.protected,
        );
        for r in &self.results {
            s.push_str(&format!("  {:<48} {}\n", r.id, describe(&r.outcome)));
        }
        let c = &self.counts;
        s.push_str(&format!(
            "  verdict={:?} executed={}/{} assertions={} refused_unsupported={} skipped={} not_covered={} unknown={} failed={}\n",
            self.verdict, c.executed, c.required, c.assertions, c.refused_unsupported,
            c.skipped, c.not_covered, c.unknown, c.failed
        ));
        s
    }

    /// Write the report as JSON to `<dir>/<provider>-<profile>.json`.
    pub fn write_to(&self, dir: &Path) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}-{}.json", self.subject.provider, self.profile));
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(&path, json)?;
        Ok(path)
    }

    /// The self-validation. Returns every overclaim, or an empty list.
    pub fn validate(&self) -> Vec<Overclaim> {
        let mut out = Vec::new();
        let mut push = |code: OverclaimCode, detail: String| out.push(Overclaim { code, detail });

        if !PROFILES.contains(&self.profile.as_str()) {
            push(
                OverclaimCode::UnknownProfile,
                format!("{:?} is not a profile of chapter 5", self.profile),
            );
        }

        // A weaker tier relabeled as the grant tier.
        let s = &self.subject;
        if s.evidence > s.kind.ceiling() {
            push(
                OverclaimCode::TierRelabeled,
                format!(
                    "a {:?} provider cannot produce {:?} evidence (ceiling {:?})",
                    s.kind,
                    s.evidence,
                    s.kind.ceiling()
                ),
            );
        }
        if s.tier_label == "grant" && s.evidence != EvidenceTier::Grant {
            push(
                OverclaimCode::TierRelabeled,
                format!("tier labeled grant with only {:?} evidence", s.evidence),
            );
        }
        if s.tier_label == "trusted" {
            push(
                OverclaimCode::TierRelabeled,
                "the trusted tier is rejected and cannot be a subject".into(),
            );
        }

        // Sibling services or peer containers with parent labels cannot satisfy native-nested.
        if self.profile == "native-nested"
            && (s.tier_label == "sibling"
                || self.method.iter().any(|m| {
                    m.contains("peer container")
                        || m.contains("sibling")
                        || m.contains("parent label")
                        || m.contains("parent name")
                }))
        {
            push(
                OverclaimCode::SiblingCountedAsNested,
                "a peer container with a parent name or label is a sibling service and cannot satisfy native recursive-containment acceptance".into(),
            );
        }

        // Every required case is present once, and nothing else.
        let want: Vec<&str> = CATALOG
            .iter()
            .filter(|c| c.profiles.contains(&self.profile.as_str()))
            .map(|c| c.id)
            .collect();
        for id in &want {
            match self.results.iter().filter(|r| r.id == *id).count() {
                1 => {}
                0 => push(
                    OverclaimCode::CaseMissing,
                    format!("required case {id} is absent from the report"),
                ),
                n => push(
                    OverclaimCode::CaseMissing,
                    format!("case {id} appears {n} times"),
                ),
            }
        }
        for r in &self.results {
            if !want.contains(&r.id.as_str()) {
                push(
                    OverclaimCode::CaseMissing,
                    format!("case {} is not required by {}", r.id, self.profile),
                );
            }
        }

        // Each outcome must be one its case kind can have, and say why.
        for r in &self.results {
            match &r.outcome {
                Outcome::Asserted { assertions: 0 }
                | Outcome::RefusalVerified { assertions: 0 } => push(
                    OverclaimCode::EmptyAssertion,
                    format!("{} reports success with no assertion", r.id),
                ),
                Outcome::RefusalVerified { .. } if r.kind == CaseKind::Positive => push(
                    OverclaimCode::RefusalCountedAsExecution,
                    format!("{} is a positive case; a refusal does not execute it", r.id),
                ),
                Outcome::Skipped { reason } if reason.trim().is_empty() => push(
                    OverclaimCode::SilentGap,
                    format!("{} is skipped with no reason", r.id),
                ),
                Outcome::NotCovered { reason, owner }
                    if reason.trim().is_empty() || owner.trim().is_empty() =>
                {
                    push(
                        OverclaimCode::SilentGap,
                        format!("{} is not covered with no reason or owner", r.id),
                    )
                }
                Outcome::RefusedUnsupported { missing } if missing.trim().is_empty() => push(
                    OverclaimCode::SilentGap,
                    format!("{} is refused with no missing capability", r.id),
                ),
                _ => {}
            }
        }

        // Counts, verdict and claims follow from the results, not from the report.
        let counts = count(&self.results);
        if counts != self.counts {
            push(
                OverclaimCode::CountMismatch,
                format!(
                    "the report says {:?} and the results say {:?}",
                    self.counts, counts
                ),
            );
        }
        let verdict = verdict_of(&self.results);
        if verdict != self.verdict {
            push(
                OverclaimCode::VerdictMismatch,
                format!(
                    "the report says {:?} and the results say {:?}",
                    self.verdict, verdict
                ),
            );
        }
        // The claim needs both the results and the report's own verdict to say supported. A report
        // whose every required case has a body can be rewritten so the results alone agree; its
        // stated verdict then still says otherwise.
        if self.claims.profile_supported
            && (verdict != Verdict::Supported || self.verdict != Verdict::Supported)
        {
            push(
                OverclaimCode::SupportedWithoutProof,
                format!(
                    "the profile is claimed supported but the results say {verdict:?} and the report says {:?}",
                    self.verdict
                ),
            );
        }
        let earned = claims_of(&self.subject, &verdict);
        if self.claims.grant_proof && !earned.grant_proof {
            push(
                OverclaimCode::GrantProofUnearned,
                format!(
                    "grant proof needs a native provider, grant evidence, a protected runner, a grant host and a supported profile (kind {:?}, evidence {:?}, protected {}, host grant {}, {:?})",
                    s.kind, s.evidence, s.protected, s.host.host_grant, verdict
                ),
            );
        }
        out
    }
}

fn describe(o: &Outcome) -> String {
    match o {
        Outcome::Asserted { assertions } => format!("asserted ({assertions})"),
        Outcome::RefusalVerified { assertions } => format!("refusal verified ({assertions})"),
        Outcome::RefusedUnsupported { missing } => format!("REFUSED, unsupported: {missing}"),
        Outcome::Skipped { reason } => format!("SKIPPED: {reason}"),
        Outcome::NotCovered { reason, owner } => format!("NOT COVERED ({owner}): {reason}"),
        Outcome::Unknown { reason } => format!("UNKNOWN: {reason}"),
        Outcome::Failed { reason } => format!("FAILED: {reason}"),
    }
}

fn count(results: &[CaseResult]) -> Counts {
    let n = |f: fn(&Outcome) -> bool| results.iter().filter(|r| f(&r.outcome)).count();
    Counts {
        required: results.len(),
        executed: n(Outcome::executed),
        assertions: results.iter().map(|r| r.outcome.assertions()).sum(),
        refused_unsupported: n(|o| matches!(o, Outcome::RefusedUnsupported { .. })),
        skipped: n(|o| matches!(o, Outcome::Skipped { .. })),
        not_covered: n(|o| matches!(o, Outcome::NotCovered { .. })),
        unknown: n(|o| matches!(o, Outcome::Unknown { .. })),
        failed: n(|o| matches!(o, Outcome::Failed { .. })),
    }
}

fn verdict_of(results: &[CaseResult]) -> Verdict {
    let ids = |f: fn(&Outcome) -> bool| -> Vec<String> {
        results
            .iter()
            .filter(|r| f(&r.outcome))
            .map(|r| r.id.clone())
            .collect()
    };
    let failed = ids(|o| matches!(o, Outcome::Failed { .. }));
    if !failed.is_empty() {
        return Verdict::Failed { cases: failed };
    }
    let mut missing: Vec<String> = results
        .iter()
        .filter_map(|r| match &r.outcome {
            Outcome::RefusedUnsupported { missing } => Some(missing.clone()),
            _ => None,
        })
        .collect();
    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        return Verdict::Unsupported { missing };
    }
    let open = ids(|o| {
        matches!(
            o,
            Outcome::Skipped { .. } | Outcome::NotCovered { .. } | Outcome::Unknown { .. }
        )
    });
    if !open.is_empty() {
        return Verdict::Incomplete { open };
    }
    Verdict::Supported
}

fn claims_of(s: &Subject, verdict: &Verdict) -> Claims {
    let supported = *verdict == Verdict::Supported;
    Claims {
        profile_supported: supported,
        grant_proof: supported
            && s.kind == ProviderKind::Native
            && s.evidence == EvidenceTier::Grant
            && s.protected
            && s.host.host_grant,
    }
}

// ---- self-validation --------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverclaimCode {
    UnknownProfile,
    /// A weaker tier presented as the grant tier.
    TierRelabeled,
    /// A peer container or sibling service with a parent label presented as native nested containment.
    SiblingCountedAsNested,
    /// A required case is missing, so a missing check reads as a pass.
    CaseMissing,
    /// A success with no assertion behind it.
    EmptyAssertion,
    /// A refusal counted as the execution of a required feature.
    RefusalCountedAsExecution,
    /// A skip, gap or refusal with no reason or owner.
    SilentGap,
    CountMismatch,
    VerdictMismatch,
    SupportedWithoutProof,
    GrantProofUnearned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overclaim {
    pub code: OverclaimCode,
    pub detail: String,
}

// ---- skips ------------------------------------------------------------------

/// The skip-log protocol of `forge_test_skip`: print `not run: <test>: <reason>`, and append
/// `<crate>::<test thread name>` and the reason to `FORGE_TEST_SKIP_LOG`.
/// `ci/skips.sh` fails the run on a name `ci/skips.tsv` does not declare. Every early return of a
/// fastenv test or of a test in a product that links fastenv goes through this function
/// (`self-skipping-tests-declared-everywhere`; `ci/skip-sites.py` refuses a hand-written line).
pub fn record_skip(krate: &str, reason: &str) {
    let name = match std::thread::current().name() {
        Some(n) if n != "main" => format!("{krate}::{n}"),
        _ => format!("{krate}::<unnamed test thread>"),
    };
    eprintln!("not run: {name}: {reason}");
    let Some(log) = std::env::var_os("FORGE_TEST_SKIP_LOG") else {
        return;
    };
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    let line = format!("{}\t{}\n", clean(&name), clean(reason));
    let r = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = r {
        eprintln!(
            "cannot record the skip in {}: {e}",
            Path::new(&log).display()
        );
    }
}

/// True when `tsv` (the text of `ci/skips.tsv`) declares `name` with a reason.
pub fn skip_is_declared(tsv: &str, name: &str) -> bool {
    tsv.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('\t'))
        .any(|(n, reason)| n == name && !reason.trim().is_empty())
}

// ---- the harness ------------------------------------------------------------

/// Faults a harness can inject and effects it can count. A provider that cannot
/// offer them gets `NotCovered` for the cases that need them. It never gets a pass.
pub trait FaultControl {
    /// How many times the external effect of this request ran.
    fn effects(&self, request: &crate::backend::RequestId) -> usize;
    /// Apply the next mutation, journal its result, and lose the reply.
    fn lose_next_reply(&self);
    /// Kill the daemon at the next append of this record kind, at this point.
    fn die_at(&self, record_kind: &str, point: Point, fault: Fault);
    /// Reopen the journal from disk after a death. Returns the interrupted requests.
    fn restart(&self) -> Result<Vec<crate::backend::RequestId>, String>;
    /// Restart with a smaller event retention, to force a gap.
    fn limit_event_retention(&self, max_events: usize) -> Result<(), String>;
    /// Whether an activated job outlives a [`FaultControl::restart`] for the next daemon to adopt.
    /// Every provider declares it; there is no default. `Ok` declares adoption: the cases run every
    /// step on the same incarnation after a restart. `Err(why)` declares that every job ends with
    /// its server: the cases check that guarantee in place of the adoption steps (the restarted
    /// server names the same incarnation ended with a reason, never relaunches it, runs nothing
    /// more on it, leaves no process, and records the end once). Canon allows either ("Long-lived
    /// services may survive daemon death for adoption, while job policy can require termination" in
    /// runtime-architecture chapter 3). The Native provider ends every job with its server: owner
    /// decision of 6 November 2026, "A job ends with its server" in `docs/service-seam.md`.
    fn adoption(&self) -> Result<(), String>;
}

/// The workload the cases start. The default suits a provider that starts no
/// real process (the fixture): the commands are only names. A provider that runs
/// real containers names an image it holds and commands that exist in it.
#[derive(Debug, Clone, PartialEq)]
pub struct Workload {
    pub image: ImageRef,
    /// The argv of the long-lived service. Empty means "use the case's own name
    /// for the command", which only a provider that runs nothing accepts.
    pub service: Vec<String>,
    /// The one argv an `exec` case runs. It must succeed in a running service.
    pub exec: Vec<String>,
    /// The limits every service a case starts declares. A native server admits a
    /// workload only with memory, pids, disk and cpus all above zero
    /// (`quota::admission::workload_request`). A case drops `disk_bytes` when the
    /// provider declares no disk bound, because that field is then refused by name.
    pub limits: Limits,
}

/// The limits the default workload declares: each bound the native server's
/// admission requires, small enough to fit a throwaway server's budget.
pub fn default_workload_limits() -> Limits {
    Limits {
        memory_bytes: Some(64 << 20),
        cpus: Some(0.5),
        pids: Some(64),
        disk_bytes: Some(64 << 20),
        wall_clock_secs: None,
    }
}

impl Default for Workload {
    fn default() -> Workload {
        Workload {
            image: ImageRef {
                repository: "acme/conformance".into(),
                digest: format!("sha256:{}", "c".repeat(64)),
            },
            service: vec![],
            exec: vec!["marker".into()],
            limits: default_workload_limits(),
        }
    }
}

/// What the engine behind a container provider reports about one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerFacts {
    /// The immutable ID.
    pub id: String,
    pub labels: BTreeMap<String, String>,
    pub running: bool,
    pub network_mode: String,
    pub privileged: bool,
    pub binds: Vec<String>,
    pub cap_add: Vec<String>,
    pub memory_bytes: u64,
    pub nano_cpus: u64,
    pub pids_limit: i64,
}

/// A container made outside the provider's authority to look like its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookalike {
    /// Every controlled label copied except the owner.
    CopiedLabels,
    /// Only a human-readable name that matches the service.
    NameOnly,
}

/// Signals only a container provider has: what the engine says about the
/// container behind an incarnation, and a way to act as a second user of the
/// same engine. The case `docker-provider-specific-signals` reads them.
pub trait ProviderSignals {
    /// The engine's view of the container bound to an incarnation.
    fn facts(&self, inc: &IncarnationId) -> Result<Option<ContainerFacts>, String>;
    /// Container IDs the provider bound to an incarnation at its last reconciliation.
    fn adopted(&self) -> Vec<String>;
    /// Make a lookalike of an incarnation's container, as another user of the
    /// engine could. Returns its ID. The provider must never adopt it.
    fn plant_lookalike(&self, inc: &IncarnationId, kind: Lookalike) -> Result<String, String>;
    /// The engine still has this container, untouched and not running.
    fn untouched(&self, id: &str) -> bool;
}

/// The operator's side of a provider's persistent volumes, for the case
/// `storage-volumes-and-writer-fencing`. Volumes are operator configuration, not
/// something a caller can make over the wire, so the harness provisions one and
/// reads the provider's own fence record. It never decides an outcome.
pub trait VolumeControl {
    /// Provision an empty volume the harness principal owns, writable only from
    /// `scope`. Returns the name a spec's `volumes[].name` uses.
    fn provision(&self, scope: &Scope) -> Result<String, String>;
    /// The volume's fence generation and the incarnations attached to it as
    /// exclusive writers, as the provider records them.
    fn writers(&self, name: &str) -> Result<(u64, Vec<String>), String>;
    /// Present one more exclusive writer for `name` from its own `scope`, at the
    /// volume's current generation, as a racing prepare in a second daemon
    /// instance would. `Ok(())` means the provider admitted it.
    fn contend(&self, name: &str, scope: &Scope) -> Result<(), String>;
}

/// The far end of one declared egress endpoint, for the case
/// `networking-declared-paths-and-denials`. The relay table is operator
/// configuration, so the harness declares the endpoint, runs the service it
/// reaches and reads what that service was actually sent. It never decides an
/// outcome: the case asks the provider for the path and judges the record.
pub trait NetworkControl {
    /// The declared egress endpoint name a spec puts in `network.egress`.
    fn endpoint(&self) -> String;
    /// The argv a job runs to complete the path: open the endpoint inside the
    /// job, send the line `token`, read the far end's reply line and send that
    /// reply back on the same connection.
    fn client_argv(&self, token: &str) -> Vec<String>;
    /// Every line the far end has received, in order, across all connections.
    fn received(&self) -> Vec<String>;
    /// The reply line the far end sends for a received `line`.
    fn reply_to(&self, line: &str) -> String;
}

/// A declared ingress and the readiness endpoint on the same job port, for the
/// case `readiness-health-and-ingress` on a provider that exposes a job only
/// through the relay. The relay table is operator configuration, so the
/// harness declares both and names the program the job runs to serve them. It
/// never decides an outcome: the case asks the provider for the exposure and
/// the probe, then reaches the job from the host itself and judges the answer.
pub trait IngressControl {
    /// The declared ingress endpoint name a spec puts in `network.ingress`.
    fn ingress_endpoint(&self) -> String;
    /// The host loopback address that declared ingress is reached on.
    fn host_addr(&self) -> std::net::SocketAddr;
    /// The job port the job's server listens on. The declared ingress and the
    /// declared health endpoint both reach it.
    fn job_port(&self) -> u16;
    /// The argv of a job that serves HTTP/1.0 on [`IngressControl::job_port`]
    /// at job loopback: a GET of a scoped health path answers `200`, a GET of
    /// `/` answers `200` with the body `token`, anything else `404`.
    fn server_argv(&self, token: &str) -> Vec<String>;
}

pub trait Harness {
    fn subject(&self) -> Subject;
    fn backend(&self) -> &dyn Backend;
    fn faults(&self) -> Option<&dyn FaultControl> {
        None
    }
    /// Where `/proc` is. A test points it elsewhere to show the skip path.
    fn proc_root(&self) -> PathBuf {
        PathBuf::from("/proc")
    }
    /// How the faults were injected, for the report.
    fn method(&self) -> Vec<String> {
        Vec::new()
    }
    /// The image and commands the cases start.
    fn workload(&self) -> Workload {
        Workload::default()
    }
    /// `Some(reason)` when the cases that run a command in a service cannot run
    /// on this host. Those cases are then `skipped` with this reason, declared in
    /// `ci/skips.tsv`. They are not passed and not hidden.
    fn exec_unavailable(&self) -> Option<String> {
        None
    }
    /// Provider-specific signals, for a container provider.
    fn signals(&self) -> Option<&dyn ProviderSignals> {
        None
    }
    /// Other principals, each sending from a process of its own, for the identity cases
    /// (`cases_identity`). A harness that has none gets `not covered` for them.
    fn identity(&self) -> Option<&dyn cases_identity::IdentityControl> {
        None
    }
    /// The operator's volume control, for a provider that serves volumes.
    fn volumes(&self) -> Option<&dyn VolumeControl> {
        None
    }
    /// The far end of a declared egress endpoint, for a provider whose relay
    /// table the harness configured.
    fn network(&self) -> Option<&dyn NetworkControl> {
        None
    }
    /// A declared ingress and readiness endpoint, for a provider whose relay
    /// table the harness configured with them.
    fn ingress(&self) -> Option<&dyn IngressControl> {
        None
    }
}

/// What a case sees.
pub struct Ctx<'a> {
    pub backend: &'a dyn Backend,
    pub caps: Capabilities,
    pub profile: String,
    pub faults: Option<&'a dyn FaultControl>,
    pub proc_root: PathBuf,
    pub workload: Workload,
    pub exec_unavailable: Option<String>,
    pub signals: Option<&'a dyn ProviderSignals>,
    pub identity: Option<&'a dyn cases_identity::IdentityControl>,
    pub volumes: Option<&'a dyn VolumeControl>,
    pub network: Option<&'a dyn NetworkControl>,
    pub ingress: Option<&'a dyn IngressControl>,
    pub method: Vec<String>,
    n: Cell<u32>,
}

impl<'a> Ctx<'a> {
    /// Count one assertion. A false condition fails the case with `msg`.
    pub fn check(&self, cond: bool, msg: impl FnOnce() -> String) -> Result<(), CaseError> {
        self.n.set(self.n.get() + 1);
        if cond {
            Ok(())
        } else {
            Err(CaseError::Fail(msg()))
        }
    }

    pub fn faults(&self) -> Result<&'a dyn FaultControl, CaseError> {
        self.faults.ok_or_else(|| {
            CaseError::NotObservable(
                "this harness cannot inject faults or count effects, so the case cannot observe its subject".into(),
            )
        })
    }

    /// The provider's own signals, or `not covered` for a harness that has none.
    pub fn signals(&self) -> Result<&'a dyn ProviderSignals, CaseError> {
        self.signals.ok_or_else(|| {
            CaseError::NotObservable(
                "this harness gives no provider-specific signals, so the case cannot observe its subject".into(),
            )
        })
    }

    /// Other principals for the identity cases, or `not covered` for a harness that has none.
    pub fn identity(&self) -> Result<&'a dyn cases_identity::IdentityControl, CaseError> {
        self.identity.ok_or_else(|| {
            CaseError::NotObservable(
                "this harness gives no other enrolled principal sending from its own process, so the case cannot observe its subject".into(),
            )
        })
    }

    /// The operator's volume control, or `not covered` for a harness that has none.
    pub fn volumes(&self) -> Result<&'a dyn VolumeControl, CaseError> {
        self.volumes.ok_or_else(|| {
            CaseError::NotObservable(
                "this harness provisions no operator volume (the server under test serves no volumes integration), so the writer fence cannot be observed".into(),
            )
        })
    }

    /// Skip a case that runs a command in a service, where the host cannot.
    pub fn require_exec(&self) -> Result<(), CaseError> {
        match &self.exec_unavailable {
            Some(why) => Err(CaseError::Skip(why.clone())),
            None => Ok(()),
        }
    }

    pub fn assertions(&self) -> u32 {
        self.n.get()
    }
}

/// Run the cases `profile` requires against `h`.
pub fn run_profile(h: &dyn Harness, profile: &str) -> Report {
    run_selected(h, profile, |_| true)
}

/// Run only the cases named in `ids` among those `profile` requires. The report holds those cases only,
/// so it is never a profile run: [`Report::validate`] refuses one with a required case removed.
pub fn run_cases(h: &dyn Harness, profile: &str, ids: &[&str]) -> Report {
    run_selected(h, profile, |id| ids.contains(&id))
}

fn run_selected(h: &dyn Harness, profile: &str, pick: impl Fn(&str) -> bool) -> Report {
    let subject = h.subject();
    let caps = h.backend().capabilities();
    let advertised = caps
        .as_ref()
        .map(|c| c.profiles.iter().any(|p| p == profile))
        .unwrap_or(false);
    let ctx = ctx_of(h, &caps, profile);
    let mut results = Vec::new();
    for spec in CATALOG
        .iter()
        .filter(|c| c.profiles.contains(&profile) && pick(c.id))
    {
        ctx.n.set(0);
        let outcome = match (&caps, spec.run) {
            (_, None) => {
                let g = spec.gap.expect("a case with no body names its gap");
                Outcome::NotCovered {
                    reason: g.reason.to_owned(),
                    owner: g.owner.to_owned(),
                }
            }
            (Err(e), _) => Outcome::Unknown {
                reason: format!("the provider's capabilities could not be read: {e}"),
            },
            (Ok(_), Some(_))
                if spec.kind == CaseKind::Positive && spec.needs_profile && !advertised =>
            {
                // Reported from the capability set. The case is not run, so no
                // refusal is read as an execution.
                Outcome::RefusedUnsupported {
                    missing: format!("profile:{profile}"),
                }
            }
            (Ok(_), Some(run)) => outcome_of(&ctx, spec.id, spec.kind, run),
        };
        results.push(CaseResult {
            id: spec.id.to_owned(),
            area: spec.area.to_owned(),
            kind: spec.kind,
            outcome,
        });
    }
    Report::assemble(profile, subject, caps.ok(), results, h.method())
}

/// Run one catalog row's body against `h` as `profile` sees it, whether or not
/// the provider advertises `profile`. This observes a body against a provider
/// that serves a profile not yet proven. It is never a [`Report`] and never a
/// profile result: [`run_profile`] alone decides whether a profile is supported,
/// and it still reports an unadvertised profile's positive cases
/// `refused, unsupported`. `None` for an id the catalog does not hold, or a row
/// with no body.
pub fn run_case_body(h: &dyn Harness, profile: &str, id: &str) -> Option<Outcome> {
    let spec = CATALOG.iter().find(|c| c.id == id)?;
    let run = spec.run?;
    let caps = h.backend().capabilities();
    if let Err(e) = &caps {
        return Some(Outcome::Unknown {
            reason: format!("the provider's capabilities could not be read: {e}"),
        });
    }
    let ctx = ctx_of(h, &caps, profile);
    Some(outcome_of(&ctx, spec.id, spec.kind, run))
}

fn outcome_of(ctx: &Ctx, id: &str, kind: CaseKind, run: CaseResultFn) -> Outcome {
    match run(ctx) {
        Ok(()) if kind == CaseKind::Refusal => Outcome::RefusalVerified {
            assertions: ctx.assertions(),
        },
        Ok(()) => Outcome::Asserted {
            assertions: ctx.assertions(),
        },
        Err(CaseError::Refused(r)) => {
            // The outcome keeps only the capability's name, so the refusal's own field and reason
            // are logged here: they are what says why the profile is unsupported on this run.
            tracing::warn!(
                case = id,
                field = %r.field,
                reason = %r.reason,
                missing_capability = r.missing_capability.as_deref().unwrap_or(""),
                "conformance case refused"
            );
            Outcome::RefusedUnsupported {
                missing: r
                    .missing_capability
                    .unwrap_or_else(|| format!("{}: {}", r.field, r.reason)),
            }
        }
        Err(CaseError::Skip(reason)) => Outcome::Skipped { reason },
        Err(CaseError::NotObservable(reason)) => Outcome::NotCovered {
            reason,
            owner: "the provider's own conformance harness".into(),
        },
        Err(CaseError::Unknown(reason)) => Outcome::Unknown { reason },
        Err(CaseError::Fail(reason)) => Outcome::Failed { reason },
    }
}

fn ctx_of<'a>(
    h: &'a dyn Harness,
    caps: &Result<Capabilities, BackendError>,
    profile: &str,
) -> Ctx<'a> {
    Ctx {
        backend: h.backend(),
        caps: caps.clone().unwrap_or_else(|_| empty_caps()),
        profile: profile.to_owned(),
        faults: h.faults(),
        proc_root: h.proc_root(),
        workload: h.workload(),
        exec_unavailable: h.exec_unavailable(),
        signals: h.signals(),
        identity: h.identity(),
        volumes: h.volumes(),
        network: h.network(),
        ingress: h.ingress(),
        method: h.method(),
        n: Cell::new(0),
    }
}

fn empty_caps() -> Capabilities {
    Capabilities {
        provider: String::new(),
        backend_version: 0,
        protocol_versions: vec![],
        tiers: vec![],
        profiles: vec![],
        credential_modes: vec![],
        operations: vec![],
        egress_endpoints: vec![],
        network_admission: NetworkAdmission::None,
        ingress_endpoints: vec![],
        health_endpoints: vec![],
        job_endpoints: vec![],
        disk: None,
        durable_operations: false,
        generations: false,
        events: false,
        logs: false,
        bounds: Default::default(),
        incarnation_env: false,
        incarnation_root_pid: false,
        launch_env: false,
        map_user: false,
        makes_mount_points: false,
    }
}
