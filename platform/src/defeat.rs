//! Defeat hooks: gates broken on purpose, so a test can show that each check it guards is load-bearing.
//!
//! A hook exists only in the defeat build, the `superfield-platform-defeat-hooks` binary that the
//! `defeat-hooks` cargo feature builds for the tests (`platform/tests/common/defeat.rs`). The shipped build has
//! no way to turn one on: there, [`on`] is a constant `false`, and nothing reads a setting, a request header, or a
//! body field to change that. A request or a deployment cannot reach a broken gate in a shipped build.
//!
//! In the defeat build the process-wide setting `PLATFORM_DEFEAT` names the armed hooks, comma separated. A name
//! this module does not know stops the process at start. The setting reaches the worker with the other settings.
//! The rule is in `platform/docs/architecture.md`, "Defeat hooks never ship".

// A release build is a build someone may ship. The hooks must never be in one.
#[cfg(all(feature = "defeat-hooks", not(debug_assertions)))]
compile_error!(
    "the defeat-hooks feature is for test builds only: it never builds with the release profile"
);

/// One gate a defeat run breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hook {
    /// Take the tenant from the request body instead of the authenticated principal.
    TrustBodyTenant,
    /// Admit a billable request without the 402 payment gate.
    SkipPaymentGate,
    /// Admit a request for a service the project has not enabled.
    SkipServiceEnablement,
    /// Admit a billable request on the balance check alone: take no per-tenant lock and hold no reservation, so
    /// concurrent requests all pass a balance that covers one (`payments.rs`).
    SkipAdmissionReservation,
    /// Serve an artifact to anyone who names its digest.
    AuthorizeByDigest,
    /// Admit dataset material on a stale consent snapshot.
    StaleConsent,
    /// Admit dataset material on the permanent recorded-permission boolean.
    UsePermanentBoolean,
    /// On a dispatch retry, submit a fresh operation ID instead of asking about the one held.
    FreshOperationIdOnRetry,
    /// Mark a dispatch submitted before the executor holds its operation ID.
    MarkDispatchedBeforeIdentity,
    /// Admit, read, and train on dataset material of every tenant, not only the caller's.
    DatasetAnyTenant,
    /// End a canceled request while its executor still reports a live child or credential grant.
    AcceptCancelWithSurvivors,
    /// Admit a reviewed dataset whose scenario family or source tree sits in more than one split.
    LeakFamilyAcrossSplits,
    /// Take a CI success claim as green: an executor's success with no verified protected receipt (`ci_runs.rs`).
    TrustCiSuccessClaim,
    /// Take the tenant and project of a telemetry write from the caller's headers, and keep the caller's reserved
    /// attributes, instead of the enrolled record (`telemetry.rs`).
    TrustCallerTelemetryScope,
    /// Answer a telemetry query across every tenant and project, not the caller's own (`telemetry.rs`).
    TelemetryQueryAnyTenant,
    /// Start a task under a weaker profile than the catalog entry names (`task_executor.rs`).
    WeakenTaskProfile,
    /// Believe a caller's SHA and artifact digest pair without a trusted build provenance statement
    /// (`deploy_executor.rs`).
    TrustAssertedProvenance,
    /// Promote a production deployment without a valid operator approval (`deploy_executor.rs`).
    SkipPromotionApproval,
    /// Move the route before the new generation passed its readiness gate (`deploy_executor.rs`).
    PromoteBeforeReadiness,
    /// Attach a volume without asking which project owns it (`deploy_executor.rs`).
    SkipVolumeOwnership,
    /// Accept Platform's own release image as a customer artifact (`deploy_executor.rs`).
    AllowPlatformSelfImage,
    /// Keep serving a promoted version that failed its health checks, and never roll back (`deploy_executor/live.rs`).
    SkipPostPromotionRollback,
    /// Keep an application's domain claim after the application is removed (`deploy_executor/live.rs`).
    KeepDomainClaim,
    /// Collect a task's output files by following symlinks, so a job can publish a file outside its volume
    /// (`task_executor.rs`).
    FollowOutputSymlinks,
    /// Run a credentialed task on an activation that consumed no receipt (`task_executor.rs`, `native_job.rs`).
    SkipCredentialReceiptCheck,
    /// Never dial the native server again after its socket drops (`task_executor.rs`, `native_job.rs`).
    SkipReconnect,
    /// Keep a canceled request's source snapshot and pin ref instead of releasing them (`requests.rs`).
    KeepSnapshotOnCancel,
    /// Run the conversation retention job without deleting anything (`conversation_retention.rs`).
    SkipConversationRetention,
    /// Meter every provider Dave asked, not the one reply, so a failover writes a second usage event (`dave.rs`).
    MeterEveryAttempt,
}

/// Whether `hook` is armed. Always `false` in the shipped build.
#[cfg(not(feature = "defeat-hooks"))]
#[inline(always)]
pub fn on(_hook: Hook) -> bool {
    false
}

/// Check the defeat setting at start. The shipped build reads nothing and always answers `Ok`.
#[cfg(not(feature = "defeat-hooks"))]
pub fn check() -> Result<(), String> {
    Ok(())
}

/// The settings the API hands its worker for the hooks. None in the shipped build.
#[cfg(not(feature = "defeat-hooks"))]
pub const WORKER_ENV: &[&str] = &[];

#[cfg(feature = "defeat-hooks")]
pub use armed::{check, on, WORKER_ENV};

#[cfg(feature = "defeat-hooks")]
mod armed {
    use super::Hook;
    use std::sync::OnceLock;

    const ENV: &str = "PLATFORM_DEFEAT";

    pub const WORKER_ENV: &[&str] = &[ENV];

    const NAMES: [(&str, Hook); 29] = [
        ("trust-body-tenant", Hook::TrustBodyTenant),
        ("skip-payment-gate", Hook::SkipPaymentGate),
        ("skip-service-enablement", Hook::SkipServiceEnablement),
        ("skip-admission-reservation", Hook::SkipAdmissionReservation),
        ("authorize-by-digest", Hook::AuthorizeByDigest),
        ("stale-consent", Hook::StaleConsent),
        ("use-permanent-boolean", Hook::UsePermanentBoolean),
        ("fresh-operation-id-on-retry", Hook::FreshOperationIdOnRetry),
        (
            "mark-dispatched-before-identity",
            Hook::MarkDispatchedBeforeIdentity,
        ),
        ("dataset-any-tenant", Hook::DatasetAnyTenant),
        (
            "accept-cancel-with-survivors",
            Hook::AcceptCancelWithSurvivors,
        ),
        ("leak-family-across-splits", Hook::LeakFamilyAcrossSplits),
        ("trust-ci-success-claim", Hook::TrustCiSuccessClaim),
        (
            "trust-caller-telemetry-scope",
            Hook::TrustCallerTelemetryScope,
        ),
        ("telemetry-query-any-tenant", Hook::TelemetryQueryAnyTenant),
        ("weaken-task-profile", Hook::WeakenTaskProfile),
        ("trust-asserted-provenance", Hook::TrustAssertedProvenance),
        ("skip-promotion-approval", Hook::SkipPromotionApproval),
        ("promote-before-readiness", Hook::PromoteBeforeReadiness),
        ("skip-volume-ownership", Hook::SkipVolumeOwnership),
        ("allow-platform-self-image", Hook::AllowPlatformSelfImage),
        (
            "skip-post-promotion-rollback",
            Hook::SkipPostPromotionRollback,
        ),
        ("keep-domain-claim", Hook::KeepDomainClaim),
        ("follow-output-symlinks", Hook::FollowOutputSymlinks),
        (
            "skip-credential-receipt-check",
            Hook::SkipCredentialReceiptCheck,
        ),
        ("skip-reconnect", Hook::SkipReconnect),
        ("keep-snapshot-on-cancel", Hook::KeepSnapshotOnCancel),
        (
            "skip-conversation-retention",
            Hook::SkipConversationRetention,
        ),
        ("meter-every-attempt", Hook::MeterEveryAttempt),
    ];

    fn parse(value: &str) -> Result<Vec<Hook>, String> {
        value
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(|n| {
                NAMES
                    .iter()
                    .find(|(name, _)| *name == n)
                    .map(|(_, h)| *h)
                    .ok_or_else(|| format!("{ENV} names no known defeat hook: {n}"))
            })
            .collect()
    }

    fn armed() -> &'static Result<Vec<Hook>, String> {
        static ARMED: OnceLock<Result<Vec<Hook>, String>> = OnceLock::new();
        ARMED.get_or_init(|| parse(&std::env::var(ENV).unwrap_or_default()))
    }

    pub fn on(hook: Hook) -> bool {
        armed().as_ref().is_ok_and(|hooks| hooks.contains(&hook))
    }

    pub fn check() -> Result<(), String> {
        let hooks = armed().as_ref().map_err(String::clone)?;
        if !hooks.is_empty() {
            eprintln!("DEFEAT BUILD: hooks {hooks:?} are armed. Gates are broken on purpose.");
        }
        Ok(())
    }
}
