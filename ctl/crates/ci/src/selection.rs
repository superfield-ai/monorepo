//! Selection proposal.

use crate::check_evidence::CheckRecord;
use crate::flake_audit::FlakeAuditIntent;
use forge_core::batches::PendingBatchIntent;
use forge_core::evidence::CandidateBinding;
use forge_core::evidence::CarryForwardIntent;
use forge_core::package_selection::PackageSelection;

// Plan: ci-merge-runs-select-by-symbol-graph
// Intent: symbolic reachability remains shadow evidence until owner-approved activation.
// Approach: preserve package baseline and named unknown-input fallbacks for every comparison.
// Status: no selector or package set is changed; no scheduled full backstop is introduced.
#[derive(Debug, Clone)]
pub enum Unplaceable {
    Macro,
    BuildScript,
    Cfg,
    EmbeddedInput,
    GenericOrTraitSignature,
    PublicApi,
    AnalyzerError,
}
#[derive(Debug, Clone)]
pub struct SymbolSelectionIntent {
    pub candidate: CandidateBinding,
    pub package_baseline: Vec<String>,
    pub proposed_tests: Vec<String>,
    pub unknowns: Vec<Unplaceable>,
    pub same_candidate_comparison: Option<[u8; 32]>,
}
/// Review connection to the separate sandbox proposal; produces no run or verdict.
pub struct CiReviewPlan {
    pub protected_runner: forge_sandbox::protected_runner::ProtectedRunnerIntent,
    pub job: forge_sandbox::native_execution::NativeJobIntent,
    pub selection: SymbolSelectionIntent,
    pub checks: Vec<CheckRecord>,
    pub carry: CarryForwardIntent,
    pub flake_audits: Vec<FlakeAuditIntent>,
    pub pending_batch: PendingBatchIntent,
    /// The selection the run recorded (`forge_core::package_selection`), if any.
    pub package_selection: Option<PackageSelection>,
    /// Test targets the run's report shows executed, copied unverified.
    pub executed_targets: Vec<String>,
    pub executed_test_count: u32,
}

impl CiReviewPlan {
    /// Structural discrepancies only. An empty list grants neither reuse nor merge authority.
    pub fn mismatched_bindings(&self) -> Vec<&'static str> {
        let mut mismatches = Vec::new();
        if self.job.candidate != self.protected_runner.exact_candidate
            || self.job.candidate != self.selection.candidate
            || self.job.candidate != self.carry.to
        {
            mismatches.push("job/selection/carry target candidate");
        }
        if self
            .checks
            .iter()
            .any(|check| check.candidate != self.job.candidate)
        {
            mismatches.push("check evidence exact candidate");
        }
        if self.pending_batch.expected_trunk != self.job.candidate.base
            || !self.pending_batch.candidates.contains(&self.job.candidate)
        {
            mismatches.push("pending batch trunk/candidate membership");
        }
        for audit in &self.flake_audits {
            if audit
                .fixed_tree_attempts
                .iter()
                .any(|attempt| attempt.candidate != self.job.candidate)
            {
                mismatches.push("flake candidate attempts fixed tree");
            }
        }
        mismatches
    }

    /// Review-only: what the recorded run lacks against the FastEnv coverage requirement. An empty list
    /// is not coverage evidence; the feature's own CI run is.
    pub fn fastenv_coverage_shortfalls(&self) -> Vec<CoverageShortfall> {
        FASTENV_COVERAGE.shortfalls(
            self.package_selection.as_ref(),
            &self.executed_targets,
            self.executed_test_count,
        )
    }
}

// Plan: fastenv-ci-regression-coverage (delivered)
// Intent: ordinary forgectl CI runs FastEnv's own unit and contract/integration tests, with a package
//         selection record proving they ran; grant-host cases are separated by named prerequisite and
//         owning protected profile; an empty successful report is refused.
// Delivered: `list_ci_packages` in ci/select-packages.sh now lists fastenv, so a FastEnv change selects it
//            and a full run (mode `all`) selects it too. This requirement reads the `PackageSelection`
//            record that run wrote. A grant-host case skipped for its prerequisite is never isolation
//            proof (fastenv-defeat-run-i5 owns that proof). Review-only: nothing here grants merge.
#[derive(Debug, Clone, Copy)]
pub struct GrantHostCase {
    pub test: &'static str,
    pub prerequisite: &'static str,
    pub owning_protected_profile: &'static str,
}
#[derive(Debug, Clone, Copy)]
pub struct PackageCoverageRequirement {
    pub package: &'static str,
    /// Test targets the selection must execute when the package is selected.
    pub required_targets: &'static [&'static str],
    pub grant_host_cases: &'static [GrantHostCase],
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverageShortfall {
    NoSelectionRecord,
    /// An `all` record that lacks a fastenv entry is not coverage; `list_ci_packages` lists fastenv, so a real full run has one.
    FullModeIsNotCoverage {
        package: &'static str,
    },
    PackageNotSelected {
        package: &'static str,
        skip_reason: Option<String>,
    },
    RequiredTargetNotExecuted {
        target: &'static str,
    },
    EmptySuccessfulReport,
}
const GRANT_HOST: &str = "the fastenv host grant: fastenv-ns installed by root with an AppArmor profile that allows userns";
pub const FASTENV_COVERAGE: PackageCoverageRequirement = PackageCoverageRequirement {
    package: "fastenv",
    required_targets: &[
        "crates/fastenv/tests/runtime_journal.rs",
        "crates/fastenv/tests/socket_grant.rs",
        "crates/fastenv/src/layer_cache/tests.rs",
        "crates/fastenv/tests/runtime_admission.rs",
        "crates/fastenv/tests/conformance.rs",
    ],
    grant_host_cases: &[
        GrantHostCase {
            test: "crates/fastenv/tests/grant_host.rs",
            prerequisite: GRANT_HOST,
            owning_protected_profile: "ci-isolated",
        },
        GrantHostCase {
            test: "crates/fastenv/tests/service_seam.rs::grant_host_*",
            prerequisite: GRANT_HOST,
            owning_protected_profile: "native-worker",
        },
    ],
};
impl PackageCoverageRequirement {
    pub fn shortfalls(
        &self,
        selection: Option<&PackageSelection>,
        executed_targets: &[String],
        executed_tests: u32,
    ) -> Vec<CoverageShortfall> {
        let mut out = Vec::new();
        match selection {
            None => out.push(CoverageShortfall::NoSelectionRecord),
            Some(s) if s.is_all() && !s.selected.contains_key(self.package) => {
                out.push(CoverageShortfall::FullModeIsNotCoverage {
                    package: self.package,
                })
            }
            Some(s) if !s.selected.contains_key(self.package) => {
                out.push(CoverageShortfall::PackageNotSelected {
                    package: self.package,
                    skip_reason: s.skipped.get(self.package).cloned(),
                })
            }
            Some(_) => {}
        }
        for target in self.required_targets {
            if !executed_targets.iter().any(|t| t == target) {
                out.push(CoverageShortfall::RequiredTargetNotExecuted { target });
            }
        }
        if executed_tests == 0 {
            out.push(CoverageShortfall::EmptySuccessfulReport);
        }
        out
    }
}
