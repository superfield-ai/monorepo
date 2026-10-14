//! `ci-run-records-empty-sha`: flowd refuses a project run without a real sha.

use super::tests::{base_request, node_grants, scratch_roots};
use super::*;

/// `ci-run-records-empty-sha`: a project run whose sha is empty or not a
/// 40-hex commit is refused by name and writes no run-ledger line. The
/// refusal precedes any execution, so no docker is needed; a valid sha with
/// the same roots gets past the check (it is refused later, for its sandbox).
#[test]
fn a_project_run_with_an_empty_or_malformed_sha_is_refused_and_writes_no_ledger_line() {
    let roots = scratch_roots("empty-sha");
    let ledger_path = roots.log_root.join("runs.jsonl");
    for (sha, expect) in [
        ("", "empty sha"),
        ("deadbeef", "not a 40-hex"),
        ("main", "not a 40-hex"),
    ] {
        let mut request = base_request("ci", vec![], None);
        request.project = "ctl".to_string();
        request.sha = sha.to_string();
        let response = resolve_run_step(request, &node_grants(vec![]), &roots, 1000);
        match &response {
            RunStepResponse::Refused { reason, .. } => {
                assert!(reason.contains(expect), "sha {sha:?}: {reason}")
            }
            other => panic!("sha {sha:?} must be refused, got {other:?}"),
        }
        assert!(!ledger_path.exists(), "sha {sha:?} wrote a ledger line");
    }
    let mut request = base_request("ci", vec![], None);
    request.project = "ctl".to_string();
    let response = resolve_run_step(request, &node_grants(vec![]), &roots, 1000);
    if let RunStepResponse::Refused { reason, .. } = &response {
        assert!(!reason.contains("sha"), "a valid sha must pass: {reason}");
    }
}
