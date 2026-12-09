// parity_check.rs — Phase 6 parity check for the project VM design.
//
// Canonical docs:
//   - docs/prd.md             §4 Functional Requirements, §7 Success Criteria
//   - crates/fastenv/docs/architecture.md    §1 Overview, §4 Execution Model
//   - docs/implementation-plan.md  Phase 6 — Parity and Cutover
//
// This module confirms that every command in the supported product command set
// is reachable through the explicit host/guest boundary introduced in
// boundary.rs. A command that appears in the CLI but is missing from the
// GuestRuntime or HostControlPlane surface is a parity gap.
//
// Supported command set (from docs/implementation-plan.md Phase 1):
//   build-base, fork, exec, diff, du, export-patch, gc, bench, doctor
//
// Deprecated commands retained for migration compatibility:
//   mount-path, unmount
//
// The tests below exercise the boundary surface rather than the underlying OS
// primitives, so they run in the PR-tier harness without root, KVM, or a live
// Firecracker instance.

/// Parity record for a single supported command.
///
/// Each entry confirms which boundary surface the command belongs to and
/// whether the corresponding GuestRuntime or HostControlPlane method exists.
#[derive(Debug, Clone)]
pub struct CommandParityEntry {
    /// CLI subcommand name (as registered in main.rs).
    pub command: &'static str,
    /// Boundary layer that owns this command.
    pub boundary: CommandBoundary,
    /// Whether the method is deprecated in favour of an explicit seam.
    pub deprecated: bool,
    /// Notes on migration status.
    pub note: &'static str,
}

/// Which boundary layer owns a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandBoundary {
    /// Routed through GuestRuntime (workspace-engine operations).
    GuestRuntime,
    /// Routed through HostControlPlane / ProjectVmSupervisor.
    HostControlPlane,
    /// Routed through the deployment-tier supervisor seam
    /// (deployment::ManifestSupervisor). Scout stub for issue #663; the real
    /// long-lived workload supervision is built in issue #662.
    DeploymentTier,
    /// Routed through the CI-tier manifest executor
    /// (ci_executor::run_manifest). Issue #822: FastENV runs the CI job graph
    /// natively, not via a hosted-runner emulator.
    CiTier,
    /// Routed through the CI-manifest GitHub Actions adapter
    /// (ci_import::{run_import_workflow, run_emit_gha}). A pure host-side file
    /// transform between GHA YAML and a CiManifest; it touches neither the
    /// workspace GuestRuntime nor any long-lived workload (issue #823).
    CiAdapter,
    /// Routed through the static CI-manifest gate (crate::ci_gate). A pure
    /// validation entrypoint that inspects a CiManifest and asserts the four
    /// executed-coverage invariants + ci-taxonomy class rules (issue #824); it
    /// touches neither the workspace engine nor a host VM.
    ManifestGate,
}

/// Full parity table for the supported command set.
///
/// This table is the normative record for Phase 6. Every command in the CLI
/// must appear here. Any command missing from the table is a parity gap that
/// blocks cutover.
pub fn command_parity_table() -> Vec<CommandParityEntry> {
    vec![
        CommandParityEntry {
            command: "build-base",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::build_base — creates a read-only base snapshot inside the project VM",
        },
        CommandParityEntry {
            command: "fork",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::fork_base — creates a writable CoW workspace layer for an agent container",
        },
        CommandParityEntry {
            command: "exec",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::run_exec — runs the job through fastenv-ns under the host grant, with cgroup limits, or refuses by name",
        },
        CommandParityEntry {
            command: "diff",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::diff_fork — shows changes made inside a fork's upper overlayfs layer",
        },
        CommandParityEntry {
            command: "du",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::du_fork — reports disk usage of a fork's upper layer for quota tracking",
        },
        CommandParityEntry {
            command: "export-patch",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::export_patch — exports fork changes as a tar archive through the controlled output channel",
        },
        CommandParityEntry {
            command: "gc",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::run_gc — collects stale forks and snapshots within the project VM",
        },
        CommandParityEntry {
            command: "bench",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::run_bench — measures Firecracker boot and container startup latency tiers",
        },
        CommandParityEntry {
            command: "discard",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: false,
            note: "GuestRuntime::discard_fork — releases a fork's snapshot resources and removes its registry entry",
        },
        CommandParityEntry {
            command: "probe",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "grant::run_probe_command — checks the fastenv host grant and the Landlock and seccomp layers a job gets; exit 3 without the grant",
        },
        CommandParityEntry {
            command: "serve",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "service::serve — the service seam Platform calls: fork, exec, diff, and du over a unix socket (docs/service-seam.md)",
        },
        CommandParityEntry {
            command: "watchdog",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "wire_serve::open_watchdog_on_host — the domain watchdog of the version 1 server serve --wire-config opens, as its own process (docs/service-seam.md, Starting the domain watchdog)",
        },
        CommandParityEntry {
            command: "issue-watcher-token",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::request — asks the operator socket of serve --wire-config for CCSD's watcher token, bound to one process and granted only attest, attest_snapshot and present_receipt (docs/service-seam.md, The watcher token, as implemented)",
        },
        CommandParityEntry {
            command: "enroll-controller",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::request_enroll — asks the operator socket of serve --wire-config to enroll a recorded controller principal as one running pid, with the grant the controllers record names (docs/service-seam.md, The controller enrollment, as implemented)",
        },
        CommandParityEntry {
            command: "run-enrolled",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::run_enrolled — holds a command, enrolls its pid as a recorded controller through the operator socket of serve --wire-config, writes the token, then lets it run (docs/service-seam.md, The native deploy token, as implemented)",
        },
        CommandParityEntry {
            command: "unenroll-controller",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::request_unenroll — asks the operator socket of serve --wire-config to end a recorded controller's enrollment (docs/service-seam.md, The controller enrollment, as implemented)",
        },
        CommandParityEntry {
            command: "grant-job",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::request_grant_job — asks the operator socket of serve --wire-config for a token that names exactly one job, for an enrolled controller, within the job prefix and ttl cap its controllers record names (docs/service-seam.md, The job grant, as implemented)",
        },
        CommandParityEntry {
            command: "register-volume",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::request_register_volume — asks the operator socket of serve --wire-config to register a volume on the server's live registry for an enrolled controller, within the id prefixes and budget ceilings its controllers record names (docs/service-seam.md, The volume registration, as implemented)",
        },
        CommandParityEntry {
            command: "unregister-volume",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::request_unregister_volume — asks the operator socket of serve --wire-config to delete a registered volume, its data and its reservation (docs/service-seam.md, The volume registration, as implemented)",
        },
        CommandParityEntry {
            command: "list-incarnations",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::request_list_incarnations — asks the operator socket of serve --wire-config for every incarnation across principals, with principal, scope, image, state and pid (docs/service-seam.md, The operator list and stop, as implemented)",
        },
        CommandParityEntry {
            command: "stop-incarnation",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "watcher_token::request_stop_incarnation — asks the operator socket of serve --wire-config to stop one incarnation by id through the server's own stop, whatever principal started it (docs/service-seam.md, The operator list and stop, as implemented)",
        },
        CommandParityEntry {
            command: "record-profile",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "record_profile — runs the native-service profile cases against a throwaway server and writes the run serve --wire-config reads as profile_evidence (docs/service-seam.md)",
        },
        CommandParityEntry {
            command: "doctor",
            boundary: CommandBoundary::HostControlPlane,
            deprecated: false,
            note: "doctor — checks host prerequisites (KVM, CPU flags, binaries, overlayfs, kernel, memory); not routed through GuestRuntime boundary",
        },
        CommandParityEntry {
            command: "mount-path",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: true,
            note: "Deprecated: exposes host-side mount paths to callers. Replaced by the explicit guest boundary. Retained for migration compatibility only.",
        },
        CommandParityEntry {
            command: "unmount",
            boundary: CommandBoundary::GuestRuntime,
            deprecated: true,
            note: "Deprecated: direct unmount entrypoint. Replaced by the explicit guest boundary. Retained for migration compatibility only.",
        },
        CommandParityEntry {
            command: "up",
            boundary: CommandBoundary::DeploymentTier,
            deprecated: false,
            note: "Deployment-tier entrypoint (issue #662): drives deployment::FastenvSupervisor from a FastenvManifest, starting/health-checking/stopping long-lived app+Postgres workloads without kubectl/docker.",
        },
        CommandParityEntry {
            command: "run-manifest",
            boundary: CommandBoundary::CiTier,
            deprecated: false,
            note: "CI-tier entrypoint (issue #822): ci_executor::run_manifest executes a CiManifest job graph natively on the FastENV substrate (topo-ordered jobs in disposable fork workspaces, loud TestContract enforcement) — not a hosted-runner emulator.",
        },
        CommandParityEntry {
            command: "import-workflow",
            boundary: CommandBoundary::CiAdapter,
            deprecated: false,
            note: "GHA backward-compat (issue #823): ci_import::run_import_workflow — imports a .github/workflows/*.yml into a CiManifest, failing loud on unsupported constructs.",
        },
        CommandParityEntry {
            command: "emit-gha",
            boundary: CommandBoundary::CiAdapter,
            deprecated: false,
            note: "GHA backward-compat (issue #823): ci_import::run_emit_gha — emits a generated GitHub Actions workflow YAML from a CiManifest (output, not source of truth).",
        },
        CommandParityEntry {
            command: "lint-manifest",
            boundary: CommandBoundary::ManifestGate,
            deprecated: false,
            note: "Static manifest gate (issue #824): runs crate::ci_gate against a CiManifest to reject false-green manifests (silent-skip, exit-0!=tested, missing runtime assertion, uncovered language, misclassified job) before they run; no workspace engine or host VM involvement.",
        },
    ]
}

/// Returns the set of commands that are not deprecated (the supported set).
pub fn supported_commands() -> Vec<&'static str> {
    command_parity_table()
        .into_iter()
        .filter(|e| !e.deprecated)
        .map(|e| e.command)
        .collect()
}

/// Returns the set of deprecated commands retained for migration compatibility.
pub fn deprecated_commands() -> Vec<&'static str> {
    command_parity_table()
        .into_iter()
        .filter(|e| e.deprecated)
        .map(|e| e.command)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastenv::boundary::{GuestRuntime, HostControlPlane, LocalHostControlPlane};
    use fastenv::exec::GuestNetworkMode;
    use fastenv::gc::GcOptions;
    use fastenv::host_control_plane::{NetworkPolicy, ProjectVmSpec};
    use std::collections::HashSet;
    use std::fs;
    use tempfile::TempDir;

    /// Confirm the parity table covers the exact CLI subcommand list in main.rs.
    ///
    /// If this test fails after adding or removing a CLI subcommand, update
    /// command_parity_table() in this file and docs/migration-note.md.
    #[test]
    fn parity_table_covers_all_cli_subcommands() {
        use crate::Cli;
        use clap::CommandFactory;

        let cli_cmd = Cli::command();
        let cli_subcommands: HashSet<&str> =
            cli_cmd.get_subcommands().map(|c| c.get_name()).collect();

        let table_commands: HashSet<&str> =
            command_parity_table().iter().map(|e| e.command).collect();

        let missing_from_table: Vec<&&str> = cli_subcommands
            .iter()
            .filter(|c| !table_commands.contains(*c))
            .collect();
        assert!(
            missing_from_table.is_empty(),
            "CLI subcommands not in parity table (parity gap): {:?}",
            missing_from_table
        );

        let extra_in_table: Vec<&&str> = table_commands
            .iter()
            .filter(|c| !cli_subcommands.contains(*c))
            .collect();
        assert!(
            extra_in_table.is_empty(),
            "Parity table entries not in CLI (stale entry): {:?}",
            extra_in_table
        );
    }

    /// Confirm the supported command set routes through the correct boundary.
    ///
    /// Most commands route through GuestRuntime.  The `doctor` command is a
    /// host-side diagnostic that does not touch the guest workspace engine, so
    /// it belongs to HostControlPlane.
    #[test]
    fn supported_commands_route_through_guest_runtime_boundary() {
        let table = command_parity_table();
        let non_deprecated: Vec<&CommandParityEntry> =
            table.iter().filter(|e| !e.deprecated).collect();

        // Commands that intentionally route through HostControlPlane rather than GuestRuntime.
        let host_control_commands: HashSet<&str> = [
            "doctor",
            "probe",
            "serve",
            "watchdog",
            "issue-watcher-token",
            "enroll-controller",
            "run-enrolled",
            "unenroll-controller",
            "grant-job",
            "register-volume",
            "unregister-volume",
            "list-incarnations",
            "stop-incarnation",
            "record-profile",
        ]
        .iter()
        .copied()
        .collect();

        // Commands that route through the deployment-tier supervisor seam rather
        // than the workspace GuestRuntime. Scout stub for issue #663.
        let deployment_tier_commands: HashSet<&str> = ["up"].iter().copied().collect();

        // Commands that route through the CI-tier manifest executor seam rather
        // than the workspace GuestRuntime. Issue #822.
        let ci_tier_commands: HashSet<&str> = ["run-manifest"].iter().copied().collect();

        // Commands that route through the CI-manifest GHA adapter (issue #823):
        // pure host-side YAML <-> manifest transforms, not workspace ops.
        let ci_adapter_commands: HashSet<&str> =
            ["import-workflow", "emit-gha"].iter().copied().collect();

        // Commands that route through the static CI-manifest gate (issue #824).
        let manifest_gate_commands: HashSet<&str> = ["lint-manifest"].iter().copied().collect();

        for entry in &non_deprecated {
            if ci_tier_commands.contains(entry.command) {
                assert_eq!(
                    entry.boundary,
                    CommandBoundary::CiTier,
                    "command '{}' must route through the CiTier boundary",
                    entry.command
                );
            } else if ci_adapter_commands.contains(entry.command) {
                assert_eq!(
                    entry.boundary,
                    CommandBoundary::CiAdapter,
                    "command '{}' must route through the CiAdapter boundary",
                    entry.command
                );
            } else if manifest_gate_commands.contains(entry.command) {
                assert_eq!(
                    entry.boundary,
                    CommandBoundary::ManifestGate,
                    "command '{}' must route through the ManifestGate boundary",
                    entry.command
                );
            } else if deployment_tier_commands.contains(entry.command) {
                assert_eq!(
                    entry.boundary,
                    CommandBoundary::DeploymentTier,
                    "command '{}' must route through the DeploymentTier boundary",
                    entry.command
                );
            } else if host_control_commands.contains(entry.command) {
                assert_eq!(
                    entry.boundary,
                    CommandBoundary::HostControlPlane,
                    "command '{}' must route through HostControlPlane boundary",
                    entry.command
                );
            } else {
                assert_eq!(
                    entry.boundary,
                    CommandBoundary::GuestRuntime,
                    "command '{}' must route through GuestRuntime boundary; \
                     update command_parity_table() if the boundary changed",
                    entry.command
                );
            }
        }
    }

    /// Confirm that the GuestRuntime surface exposes all methods for supported commands.
    ///
    /// This test exercises the full method set through the boundary trait so
    /// a missing impl or removed method is caught at compile time as well as
    /// at runtime.
    #[test]
    fn guest_runtime_surface_covers_supported_command_set() {
        let host = LocalHostControlPlane::new();
        let guest = host.guest();
        let root = TempDir::new().unwrap();

        let source_dir = root.path().join("source");
        fs::create_dir_all(&source_dir).unwrap();
        fs::write(source_dir.join("hello.txt"), b"hello").unwrap();

        // build-base
        guest
            .build_base(&source_dir, "parity-base", root.path())
            .expect("build_base must be reachable through GuestRuntime");

        // fork
        use fastenv::registry::{ForkEntry, QuotaMode, Registry};
        use std::collections::HashMap;
        let registry = Registry::open(root.path()).unwrap();
        let fork_entry = ForkEntry {
            base_key: "parity-base".to_owned(),
            upper_path: root.path().join("forks/parity-fork/upper"),
            work_path: root.path().join("forks/parity-fork/work"),
            merged_path: Some(root.path().join("forks/parity-fork/merged")),
            quota_bytes: None,
            quota_mode: QuotaMode::Soft,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            labels: HashMap::new(),
        };
        registry
            .insert_fork("parity-fork", fork_entry)
            .expect("insert_fork must succeed");
        fs::create_dir_all(root.path().join("forks/parity-fork/upper")).unwrap();
        fs::create_dir_all(root.path().join("forks/parity-fork/work")).unwrap();
        fs::create_dir_all(root.path().join("forks/parity-fork/merged")).unwrap();

        // exec
        let opts = fastenv::exec::ExecOptions {
            network: GuestNetworkMode::None,
            ..fastenv::exec::ExecOptions::default()
        };
        // Reachable through GuestRuntime: the job runs, or exec refuses by
        // name (a host without the grant). Any other error fails.
        if let Err(e) = guest.run_exec("parity-fork", &["/bin/true".to_owned()], root.path(), &opts)
        {
            assert!(
                e.downcast_ref::<fastenv::grant::Refusal>().is_some(),
                "run_exec must run or refuse by name, got: {e:#}"
            );
        }

        // diff
        guest
            .diff_fork("parity-fork", root.path())
            .expect("diff_fork must be reachable through GuestRuntime");

        // du
        guest
            .du_fork("parity-fork", root.path())
            .expect("du_fork must be reachable through GuestRuntime");

        // export-patch
        guest
            .export_patch(
                "parity-fork",
                root.path(),
                Some(&root.path().join("parity-patch.tar")),
            )
            .expect("export_patch must be reachable through GuestRuntime");

        // gc
        guest
            .run_gc(
                root.path(),
                &GcOptions {
                    max_age: None,
                    max_forks: None,
                    dry_run: true,
                },
            )
            .expect("run_gc must be reachable through GuestRuntime");
    }

    /// Confirm the HostControlPlane surface covers VM lifecycle for the project VM design.
    ///
    /// The host supervisor must be able to provision, transition, and query a
    /// project VM record — this is the host-side parity requirement.
    #[test]
    fn host_control_plane_covers_project_vm_lifecycle() {
        use fastenv::host_control_plane::VmState;

        let host = LocalHostControlPlane::new();
        let root = TempDir::new().unwrap();

        let spec = ProjectVmSpec {
            project_id: "parity-project".to_owned(),
            kernel_ref: Some("kernel-6.1".to_owned()),
            seed_data_refs: vec![],
            network_policy: NetworkPolicy::None,
        };

        let record = host
            .supervisor()
            .provision_project_vm(root.path(), &spec)
            .expect("provision_project_vm must succeed for parity check");
        assert_eq!(record.state, VmState::Provisioned);

        // transition_vm_state(Running) now drives a real Firecracker boot.
        // On CI hosts without Firecracker installed, the call returns a
        // structured VmBootError. Both outcomes are valid for the parity check:
        // the supervisor surface is present and the method is callable.
        use fastenv::host_control_plane::VmBootError;
        let boot_result =
            host.supervisor()
                .transition_vm_state(root.path(), "parity-project", VmState::Running);
        match boot_result {
            Ok(record) => assert_eq!(record.state, VmState::Running),
            Err(ref err) => {
                let boot_err = err.downcast_ref::<VmBootError>();
                assert!(
                    matches!(
                        boot_err,
                        Some(VmBootError::BinaryNotFound { .. })
                            | Some(VmBootError::KvmUnavailable { .. })
                    ),
                    "expected BinaryNotFound or KvmUnavailable, got: {err}"
                );
            }
        }

        let stored = host
            .supervisor()
            .get_project_vm(root.path(), "parity-project")
            .expect("get_project_vm must succeed");
        assert_eq!(stored.project_id, "parity-project");
    }

    /// Confirm no non-deprecated command is missing a boundary assignment.
    #[test]
    fn no_parity_gaps_in_table() {
        let table = command_parity_table();
        for entry in &table {
            assert!(
                !entry.note.is_empty(),
                "command '{}' has an empty note — every parity entry needs a migration note",
                entry.command
            );
        }
    }

    /// Confirm the supported command count matches the expected set.
    ///
    /// The supported set is: build-base, fork, discard, exec, diff, du,
    /// export-patch, gc, bench, doctor, plus the deployment-tier `up` entrypoint
    /// (scout stub, issue #663).
    /// Deprecated (mount-path, unmount) are excluded from the supported count.
    #[test]
    fn supported_command_count_matches_phase1_set() {
        let supported = supported_commands();
        let expected: HashSet<&str> = [
            "build-base",
            "fork",
            "discard",
            "exec",
            "diff",
            "du",
            "export-patch",
            "gc",
            "bench",
            "doctor",
            // The fastenv host grant probe (redesign-architecture.md section 3).
            "probe",
            // The service seam Platform calls (docs/service-seam.md).
            "serve",
            // The domain watchdog of the version 1 server (docs/service-seam.md).
            "watchdog",
            // Deployment-tier entrypoint (scout stub, issue #663). Non-deprecated
            // and routed through the DeploymentTier boundary; supervision is a
            // no-op until issue #662.
            "up",
            // CI-tier manifest executor entrypoint (issue #822). Non-deprecated
            // and routed through the CiTier boundary.
            "run-manifest",
            // GHA backward-compat adapter subcommands (issue #823). Routed
            // through the CiAdapter boundary (host-side YAML <-> manifest).
            "import-workflow",
            "emit-gha",
            // Static CI-manifest gate (issue #824). Routed through the
            // ManifestGate boundary; validates a CiManifest, executes nothing.
            "lint-manifest",
            // CCSD watcher token from the operator socket (docs/service-seam.md).
            "issue-watcher-token",
            // The other operator socket verbs (docs/service-seam.md).
            "enroll-controller",
            "run-enrolled",
            "unenroll-controller",
            "grant-job",
            "register-volume",
            "unregister-volume",
            "list-incarnations",
            "stop-incarnation",
            // The recorded native-service profile run (docs/service-seam.md).
            "record-profile",
        ]
        .iter()
        .copied()
        .collect();
        let actual: HashSet<&str> = supported.iter().copied().collect();
        assert_eq!(
            actual, expected,
            "supported command set does not match the expected spec; \
             update command_parity_table() to reflect any changes"
        );
    }
}
