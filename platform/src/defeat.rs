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
    // SCOUT(platform-remove-caller-as-executor-routes) REMOVE: this hook's only gate is `defeat::on(Hook::ChangeUsageIdentity)`
    // in `requests::usage_op`, which is deleted with the caller usage route; retire the hook (its NAMES row below, the
    // defeat run `defeat_runs_skip_payment_gate_and_change_usage_identity` in tests/billable_service_admission.rs,
    // tests/common/defeat.rs, tests/defeat_hooks.rs, architecture.md's hook list) or move the gate to
    // `record_completion_usage`.
    /// Post a request's usage under a new identity, so a retry bills again.
    ChangeUsageIdentity,
    // SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: add Hook::SkipAdmissionReservation here (doc comment and
    // variant): payments::admit skips the reservation insert when armed, so the parallel Dave test over-admits on the
    // defeat build.
    // SCOUT(platform-remove-caller-as-executor-routes) REMOVE: this hook's only gate is
    // `defeat::on(Hook::PublishMetadataBeforeBytes)` in `publish_locked`, which is deleted; retire the hook, its NAMES row
    // below, `defeat_run_publish_metadata_before_bytes` in tests/service_requests.rs, tests/common/defeat.rs,
    // tests/defeat_hooks.rs and architecture.md's hook list.
    /// Publish artifact metadata before the bytes are stored.
    PublishMetadataBeforeBytes,
    /// Serve an artifact to anyone who names its digest.
    AuthorizeByDigest,
    /// Execute from the branch's current commit instead of the retained snapshot.
    LookupCurrentRef,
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
    // SCOUT(platform-remove-caller-as-executor-routes) EDIT: keep this hook; ci_runs.rs (the receipt check) and
    // dispatch.rs (executor success with no receipt) still read it, and the tests/ci_runs.rs defeat run needs it. Only
    // the 'a caller's result' half of the doc comment below goes with the caller /results route (and architecture.md CI
    // rule 11 loses the same words).
    /// Take a CI success claim as green: a caller's result, or an executor's success with no verified protected
    /// receipt (`ci_runs.rs`).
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

    const NAMES: [(&str, Hook); 28] = [
        ("trust-body-tenant", Hook::TrustBodyTenant),
        ("skip-payment-gate", Hook::SkipPaymentGate),
        ("skip-service-enablement", Hook::SkipServiceEnablement),
        // SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: add the ("skip-admission-reservation",
        // Hook::SkipAdmissionReservation) row; the array length 28 grows by one (and tests/defeat_hooks.rs and
        // architecture.md's hook list name it).
        // SCOUT(platform-remove-caller-as-executor-routes) REMOVE: retire this row with Hook::ChangeUsageIdentity (its
        // gate in `requests::usage_op` is deleted); the array length shrinks by one.
        ("change-usage-identity", Hook::ChangeUsageIdentity),
        // SCOUT(platform-remove-caller-as-executor-routes) REMOVE: retire this row with Hook::PublishMetadataBeforeBytes
        // (its gate in `publish_locked` is deleted); the array length shrinks by one.
        (
            "publish-metadata-before-bytes",
            Hook::PublishMetadataBeforeBytes,
        ),
        ("authorize-by-digest", Hook::AuthorizeByDigest),
        ("lookup-current-ref", Hook::LookupCurrentRef),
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
