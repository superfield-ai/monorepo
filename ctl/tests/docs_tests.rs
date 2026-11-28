//! The forgectl integration tests that read `docs/`: the `docs` CI profile in
//! `.forgectl.yaml` runs exactly this target (`ci-docs-only-profile`). Add a test
//! here when it reads `docs/`.

// `forgectl-tests-fewer-binaries`: each file below is one module of this
// executable rather than its own 200 MB binary. Run one file with
// `cargo test -p forgectl --test docs <file>::`.

#[allow(dead_code)]
#[path = "support/multinode.rs"]
mod multinode;
#[allow(dead_code)]
mod support;

#[path = "ci_isolation_backends_doc.rs"]
mod ci_isolation_backends_doc;
#[path = "consumer_first_gate.rs"]
mod consumer_first_gate;
#[path = "control_flow_docs_match_code.rs"]
mod control_flow_docs_match_code;
#[path = "flow_crates_decision.rs"]
mod flow_crates_decision;
#[path = "flowd_v2_conformance.rs"]
mod flowd_v2_conformance;
#[path = "group_path_ownership.rs"]
mod group_path_ownership;
#[path = "guard_defeat_table_doc.rs"]
mod guard_defeat_table_doc;
#[path = "no_root_doc.rs"]
mod no_root_doc;
#[path = "no_root_paths_doc.rs"]
mod no_root_paths_doc;
#[path = "remove_feature_command.rs"]
mod remove_feature_command;
#[path = "sandboxed_round_record_doc.rs"]
mod sandboxed_round_record_doc;
#[path = "select_batch_touchpoints.rs"]
mod select_batch_touchpoints;
#[path = "shell_commands.rs"]
mod shell_commands;
#[path = "single_binary_name.rs"]
mod single_binary_name;
#[path = "sparse_group_worktrees.rs"]
mod sparse_group_worktrees;
#[path = "test_cwd_hygiene.rs"]
mod test_cwd_hygiene;
#[path = "trunk_arbiter.rs"]
mod trunk_arbiter;
#[path = "waiting_feature_doc.rs"]
mod waiting_feature_doc;
