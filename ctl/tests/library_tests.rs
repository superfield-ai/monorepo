//! The forgectl integration tests that call into the `forgectl` library: one
//! executable linking it once, instead of one copy per file.

// `forgectl-tests-fewer-binaries`: each file below is one module of this
// executable rather than its own 200 MB binary. Run one file with
// `cargo test -p forgectl --test library <file>::`.

#[allow(dead_code)]
#[path = "support/multinode.rs"]
mod multinode;
#[allow(dead_code)]
mod support;

#[path = "add_feature_prose.rs"]
mod add_feature_prose;
#[path = "checklist_commands.rs"]
mod checklist_commands;
#[path = "debug_info_budget.rs"]
mod debug_info_budget;
#[path = "flowd_same_user_install.rs"]
mod flowd_same_user_install;
#[path = "flowd_v2_migration.rs"]
mod flowd_v2_migration;
#[path = "plugin_command_surface.rs"]
mod plugin_command_surface;
#[path = "release_cadence.rs"]
mod release_cadence;
#[path = "release_tag_sender.rs"]
mod release_tag_sender;
#[path = "repository_flows_parse.rs"]
mod repository_flows_parse;
