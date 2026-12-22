//! The forgectl integration tests that drive the real binary (`CARGO_BIN_EXE_forgectl`)
//! and never link the library: one small executable for all of them.

// `forgectl-tests-fewer-binaries`: each file below is one module of this
// executable rather than its own 200 MB binary. Run one file with
// `cargo test -p forgectl --test binary <file>::`.

#[allow(dead_code)]
#[path = "support/multinode.rs"]
mod multinode;
#[allow(dead_code)]
mod support;

#[path = "auto_loop.rs"]
mod auto_loop;
#[path = "backup.rs"]
mod backup;
#[path = "backup_command.rs"]
mod backup_command;
#[path = "batch_merge.rs"]
mod batch_merge;
#[path = "binary_version_stamp.rs"]
mod binary_version_stamp;
#[path = "bootstrap_ci.rs"]
mod bootstrap_ci;
#[path = "capability_removed.rs"]
mod capability_removed;
#[path = "ci_caller_cutoff.rs"]
mod ci_caller_cutoff;
#[path = "ci_cancel_command.rs"]
mod ci_cancel_command;
#[path = "ci_capacity_reservations.rs"]
mod ci_capacity_reservations;
#[path = "ci_counts_unknown.rs"]
mod ci_counts_unknown;
#[path = "ci_e2e_case_record.rs"]
mod ci_e2e_case_record;
#[path = "ci_exec_command.rs"]
mod ci_exec_command;
#[path = "ci_grep.rs"]
mod ci_grep;
#[path = "ci_log_commands.rs"]
mod ci_log_commands;
#[path = "ci_worker_pull_loop.rs"]
mod ci_worker_pull_loop;
#[path = "claim_lease.rs"]
mod claim_lease;
#[path = "claim_release_commands.rs"]
mod claim_release_commands;
#[path = "cli_dispatch.rs"]
mod cli_dispatch;
#[path = "config_db.rs"]
mod config_db;
#[path = "config_layering.rs"]
mod config_layering;
#[path = "dirty_worktree_kept.rs"]
mod dirty_worktree_kept;
#[path = "evidence_reuse_cli.rs"]
mod evidence_reuse_cli;
#[path = "external_dependency_merge_gate.rs"]
mod external_dependency_merge_gate;
#[path = "flake_audit_command.rs"]
mod flake_audit_command;
#[path = "flow_engine_names.rs"]
mod flow_engine_names;
#[path = "flowd_v2_platform_qualification.rs"]
mod flowd_v2_platform_qualification;
#[path = "flowd_v2_retire_uid_authority.rs"]
mod flowd_v2_retire_uid_authority;
#[path = "force_close_command.rs"]
mod force_close_command;
#[path = "gate_authority.rs"]
mod gate_authority;
#[path = "gh_compat.rs"]
mod gh_compat;
#[path = "git_serve_forced_command.rs"]
mod git_serve_forced_command;
#[path = "import_export.rs"]
mod import_export;
#[path = "integration_batch_script.rs"]
mod integration_batch_script;
#[path = "job_evidence_policy_command.rs"]
mod job_evidence_policy_command;
#[path = "lease_batch.rs"]
mod lease_batch;
#[path = "ledger_adoption.rs"]
mod ledger_adoption;
#[path = "link_boundary.rs"]
mod link_boundary;
#[path = "merge_feature.rs"]
mod merge_feature;
#[path = "merge_pending_push.rs"]
mod merge_pending_push;
#[path = "migrate_groups_preview.rs"]
mod migrate_groups_preview;
#[path = "multinode_harness.rs"]
mod multinode_harness;
#[path = "multinode_pairing.rs"]
mod multinode_pairing;
#[path = "no_root.rs"]
mod no_root;
#[path = "node_identity_commands.rs"]
mod node_identity_commands;
#[path = "operation_exit_codes.rs"]
mod operation_exit_codes;
#[path = "per_node_claims.rs"]
mod per_node_claims;
#[path = "pin_policy_command.rs"]
mod pin_policy_command;
#[path = "plan_archive.rs"]
mod plan_archive;
#[path = "plan_merge_driver.rs"]
mod plan_merge_driver;
#[path = "plan_view.rs"]
mod plan_view;
#[path = "plugin_packaging.rs"]
mod plugin_packaging;
#[path = "plugin_version_check.rs"]
mod plugin_version_check;
#[path = "protocol_version_negotiation.rs"]
mod protocol_version_negotiation;
#[path = "registry_sync_command.rs"]
mod registry_sync_command;
#[path = "relative_store_path.rs"]
mod relative_store_path;
#[path = "release_due.rs"]
mod release_due;
#[path = "release_hygiene_gate.rs"]
mod release_hygiene_gate;
#[path = "release_set.rs"]
mod release_set;
#[path = "removed_adopt_merged.rs"]
mod removed_adopt_merged;
#[path = "removed_parallel_flags.rs"]
mod removed_parallel_flags;
#[path = "revoke_everywhere_wiring.rs"]
mod revoke_everywhere_wiring;
#[path = "sandbox_gate_release.rs"]
mod sandbox_gate_release;
#[path = "save_exit_codes.rs"]
mod save_exit_codes;
#[path = "scheduled_mode_dag_labels.rs"]
mod scheduled_mode_dag_labels;
#[path = "scores_command.rs"]
mod scores_command;
#[path = "scratch_home_guard.rs"]
mod scratch_home_guard;
#[path = "set_criteria_checklist.rs"]
mod set_criteria_checklist;
#[path = "set_group_field_commands.rs"]
mod set_group_field_commands;
#[path = "set_problem_command.rs"]
mod set_problem_command;
#[path = "shared_records.rs"]
mod shared_records;
#[path = "show_feature_sandbox.rs"]
mod show_feature_sandbox;
#[path = "show_next.rs"]
mod show_next;
#[path = "source_layout.rs"]
mod source_layout;
#[path = "sync_branch_batch_subject.rs"]
mod sync_branch_batch_subject;
#[path = "unclaimed_worktree_hook.rs"]
mod unclaimed_worktree_hook;
#[path = "unprivileged_strace.rs"]
mod unprivileged_strace;
#[path = "wave_width_explain.rs"]
mod wave_width_explain;
#[path = "workflow_convert_command.rs"]
mod workflow_convert_command;
#[path = "worktree_status.rs"]
mod worktree_status;

#[path = "rust_footprint_budget.rs"]
mod rust_footprint_budget;
#[path = "rustc_cache_host.rs"]
mod rustc_cache_host;
#[path = "speculative_merge_queue.rs"]
mod speculative_merge_queue;
