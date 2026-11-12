//! How a feature's recorded CI test counts read in `show-feature` and
//! `check-merge-ready` (`ci-shell-gate-writes-no-test-report-reads-as-executed-zero`).
//!
//! The counts come only from the JSON report a `ci_command` writes to the
//! path named in [`CI_REPORT_ENV`] (`forge_ci::run_ci_script_in`). A command
//! that writes none leaves both at `0`, and `0` collected already means
//! *unknown* everywhere else (`check_merge_ready`'s `tests-did-not-execute`
//! and `ci-report-missing`). Printing that `0` as a number made a run that
//! reported nothing read like a run that ran nothing, so the label says
//! *unknown* and names the report instead. Nothing stored changes, and no
//! command output is parsed to get here.

/// The environment variable naming where a `ci_command` may write its test
/// report. `forge_ci::CI_REPORT_ENV` re-exports this one name.
pub const CI_REPORT_ENV: &str = "FORGECTL_CI_REPORT";

/// The `collected=… executed=…` part of a CI line. `collected == 0` is the
/// existing *unknown* rule: no report was written (or none could be read),
/// so neither count is known.
pub fn ci_counts_label(collected: u32, executed: u32) -> String {
    if collected == 0 {
        format!("collected=unknown executed=unknown (no {CI_REPORT_ENV} report)")
    } else {
        format!("collected={collected} executed={executed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_with_no_report_reads_unknown_and_names_the_report() {
        let label = ci_counts_label(0, 0);
        assert_eq!(
            label,
            "collected=unknown executed=unknown (no FORGECTL_CI_REPORT report)"
        );
        assert!(!label.contains("collected=0"), "{label}");
        assert!(!label.contains("executed=0"), "{label}");
    }

    #[test]
    fn a_run_whose_report_has_counts_prints_the_numbers() {
        assert_eq!(ci_counts_label(12, 11), "collected=12 executed=11");
    }

    #[test]
    fn a_report_that_collected_tests_and_ran_none_still_prints_zero_executed() {
        // `tests-did-not-execute` is a real count, not unknown.
        assert_eq!(ci_counts_label(4, 0), "collected=4 executed=0");
    }
}
