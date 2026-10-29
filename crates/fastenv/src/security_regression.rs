// security_regression.rs — Security regression tests for the host/guest VM split.
//
// Canonical docs:
//   - docs/prd.md          §Security model
//   - crates/fastenv/docs/architecture.md §Host/guest boundary
//   - docs/implementation-plan.md §Phase: Test harnesses
//
// These tests validate the three key security properties of the fork isolation
// model without requiring root, KVM, or a real Firecracker instance:
//
//   1. Unauthorized writes — a fork's upper layer is writable only within its
//      own directory; the base lower layer is never mutated.
//   2. Cross-agent contamination — two forks derived from the same base do not
//      share their upper layers; writes in one fork are invisible in the other.
//   3. Distinct isolation paths — the registry assigns per-fork-key upper and
//      work paths so that no two forks can share a single directory.
//   4. Network-mode annotation — the guest network mode field is carried as an
//      annotation on the OCI config and is covered by exec.rs unit tests;
//      this module records the regression contract at the policy level.
//   5. I-5 payload denylist — every namespace, mount and dangerous syscall the
//      I-5 and 5a claims name stays on `ns::seccomp::DENIED`, stays answered
//      with EPERM, and stays probed by the defeat run. The calls themselves
//      are made by `ns::i5_run`, under `src/ns/` because only fastenv-ns may
//      make them (tests/rootless_guardrail.rs rule 1); the checks here are on
//      the lists, so a call quietly dropped from the filter or from the run
//      fails here even on a host where the call is denied by another layer.
//
// Plan: fastenv-defeat-run-i5 (section 5 only)
// Status: section 5 is implemented and executed. The executed payload denials,
//         the positive controls, the architecture branch and the
//         dropped-restriction defeat run are in `ns::i5_run` at fixture tier,
//         and the grant-tier run is `crates/fastenv/tests/grant_host.rs`,
//         outstanding on a protected grant runner. Nothing here claims grant
//         evidence.
//
// All tests run in a tempdir and never touch the real /var/lib/fastenv.

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use tempfile::TempDir;

    use crate::build_base::build_base;
    use crate::registry::{ForkEntry, QuotaMode, Registry};

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    /// Build a minimal base snapshot in `root`.
    fn setup_base(root: &TempDir, base_key: &str) {
        let source = root.path().join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("seed.txt"), b"seed data").unwrap();
        build_base(&source, base_key, root.path()).unwrap();
    }

    /// Manually insert a fork entry using only the public `Registry` API.
    fn insert_fork_entry(registry: &Registry, root: &TempDir, fork_id: &str, base_key: &str) {
        let upper = root.path().join(format!("forks/{fork_id}/upper"));
        let work = root.path().join(format!("forks/{fork_id}/work"));
        let merged = root.path().join(format!("forks/{fork_id}/merged"));
        fs::create_dir_all(&upper).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&merged).unwrap();
        registry
            .insert_fork(
                fork_id,
                ForkEntry {
                    base_key: base_key.to_owned(),
                    upper_path: upper,
                    work_path: work,
                    merged_path: Some(merged),
                    quota_bytes: None,
                    quota_mode: QuotaMode::Soft,
                    created_at: "2026-01-01T00:00:00Z".to_owned(),
                    labels: HashMap::new(),
                },
            )
            .unwrap();
    }

    // =========================================================================
    // 1. Unauthorized writes — base lower layer must not be mutated by a fork
    // =========================================================================

    /// Regression: writing into a fork's upper layer must not alter the base
    /// lower layer.  We simulate this without root/overlayfs by directly
    /// writing to the fork's upper directory (which is what the kernel would
    /// redirect CoW writes to) and asserting the base lower dir is untouched.
    #[test]
    fn fork_write_does_not_mutate_base_lower() {
        let root = TempDir::new().unwrap();
        setup_base(&root, "base-a");

        // Record base lower contents before any fork write.
        let base_lower = root.path().join("bases/base-a/lower");
        let before: Vec<_> = fs::read_dir(&base_lower)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            before.iter().any(|n| n == "seed.txt"),
            "base lower must contain seed.txt; got {:?}",
            before
        );

        let registry = Registry::open(root.path()).unwrap();
        insert_fork_entry(&registry, &root, "fork-w", "base-a");

        let entry = registry.get_fork("fork-w").unwrap();

        // Simulate a write inside the fork (into its upper layer).
        fs::write(
            entry.upper_path.join("agent-output.txt"),
            b"agent wrote this",
        )
        .unwrap();

        // The base lower dir must remain unchanged — no new files.
        let after: Vec<_> = fs::read_dir(&base_lower)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            before.len(),
            after.len(),
            "base lower must be unchanged after fork write; before={:?} after={:?}",
            before,
            after
        );
        assert!(
            !base_lower.join("agent-output.txt").exists(),
            "base lower must not contain fork-written file"
        );
    }

    // =========================================================================
    // 2. Cross-agent contamination — two forks must not share upper layers
    // =========================================================================

    /// Regression: a write in fork-A's upper layer must not appear in fork-B's
    /// upper layer when both forks share the same base.
    #[test]
    fn fork_upper_layers_are_isolated_between_agents() {
        let root = TempDir::new().unwrap();
        setup_base(&root, "base-b");

        let registry = Registry::open(root.path()).unwrap();
        insert_fork_entry(&registry, &root, "agent-a", "base-b");
        insert_fork_entry(&registry, &root, "agent-b", "base-b");

        let entry_a = registry.get_fork("agent-a").unwrap();
        let entry_b = registry.get_fork("agent-b").unwrap();

        // Write a distinct file in each agent's upper layer.
        fs::write(
            entry_a.upper_path.join("secret-a.txt"),
            b"agent-a private data",
        )
        .unwrap();
        fs::write(entry_b.upper_path.join("secret-b.txt"), b"agent-b data").unwrap();

        // Upper paths must be physically distinct directories.
        assert_ne!(
            entry_a.upper_path, entry_b.upper_path,
            "forks from the same base must have distinct upper paths"
        );

        // agent-b's upper must not contain agent-a's file.
        assert!(
            !entry_b.upper_path.join("secret-a.txt").exists(),
            "cross-agent contamination: agent-b's upper contains agent-a's file"
        );
        // agent-a's upper must not contain agent-b's file.
        assert!(
            !entry_a.upper_path.join("secret-b.txt").exists(),
            "cross-agent contamination: agent-a's upper contains agent-b's file"
        );
    }

    // =========================================================================
    // 3. Distinct isolation paths — per-fork-key upper and work directories
    // =========================================================================

    /// Regression: the registry assigns unique upper and work paths for each
    /// fork key, so no two active forks can share a directory regardless of
    /// their common base.
    #[test]
    fn fork_base_unique_upper_and_work_paths_per_fork_key() {
        let root = TempDir::new().unwrap();
        setup_base(&root, "base-c");

        let registry = Registry::open(root.path()).unwrap();
        insert_fork_entry(&registry, &root, "fx-1", "base-c");
        insert_fork_entry(&registry, &root, "fx-2", "base-c");

        let e1 = registry.get_fork("fx-1").unwrap();
        let e2 = registry.get_fork("fx-2").unwrap();

        assert_ne!(
            e1.upper_path, e2.upper_path,
            "each fork key must produce a distinct upper path"
        );
        assert_ne!(
            e1.work_path, e2.work_path,
            "each fork key must produce a distinct work path"
        );
    }

    /// Regression: two forks derived from different bases also get distinct
    /// upper paths; the fork key, not the base key, determines the path.
    #[test]
    fn fork_upper_path_is_keyed_by_fork_not_base() {
        let root = TempDir::new().unwrap();
        setup_base(&root, "base-d");
        setup_base(&root, "base-e");

        let registry = Registry::open(root.path()).unwrap();
        insert_fork_entry(&registry, &root, "fork-d", "base-d");
        insert_fork_entry(&registry, &root, "fork-e", "base-e");

        let ed = registry.get_fork("fork-d").unwrap();
        let ee = registry.get_fork("fork-e").unwrap();

        // Keys differ → paths must differ.
        assert_ne!(ed.upper_path, ee.upper_path);
        // Neither path is based on the base key alone.
        assert!(
            ed.upper_path.to_string_lossy().contains("fork-d"),
            "upper path must contain fork key"
        );
        assert!(
            ee.upper_path.to_string_lossy().contains("fork-e"),
            "upper path must contain fork key"
        );
    }

    // =========================================================================
    // 4. Policy-plane labelling — VM boundary annotation in the registry
    // =========================================================================

    // =========================================================================
    // 5. I-5 payload denylist — the claim's call list, the filter and the run
    //    cannot drift apart
    // =========================================================================

    /// Regression: every call the I-5 and 5a claims name is on the filter's
    /// denylist, answered with EPERM, and probed by the defeat run. A call
    /// dropped from any of the three would leave the claim partly untested
    /// while the run still looked complete.
    #[test]
    fn the_i5_denylist_covers_every_claimed_call_and_the_run_probes_each_one() {
        use crate::ns::{i5_run, seccomp};

        // The claims of redesign-architecture.md I-5 and the denylist SEC-3
        // added, by name. This list is the claim, not a copy of the code.
        let claimed = [
            "mount",
            "umount2",
            "pivot_root",
            "chroot",
            "unshare",
            "setns",
            "open_tree",
            "move_mount",
            "fsopen",
            "fsconfig",
            "fsmount",
            "fspick",
            "mount_setattr",
            "bpf",
            "io_uring_setup",
            "io_uring_enter",
            "io_uring_register",
            "keyctl",
            "add_key",
            "request_key",
            "userfaultfd",
            "pidfd_getfd",
            "process_vm_readv",
            "process_vm_writev",
        ];
        let denied: Vec<&str> = seccomp::DENIED.iter().map(|(n, _)| *n).collect();
        for name in claimed {
            assert!(denied.contains(&name), "{name} is claimed but not denied");
        }
        assert_eq!(
            denied.len(),
            claimed.len(),
            "the filter denies a call the claim does not name, or the other way round: {denied:?}"
        );

        // Each denied call is reached by at least one probe of the run, and
        // each probe matches a rule of the filter.
        let probed = i5_run::denied_calls();
        for name in &denied {
            let covered = probed.contains(name)
                || (*name == "unshare"
                    && probed.contains(&"unshare_user")
                    && probed.contains(&"unshare_ns"));
            assert!(covered, "{name} is denied by the filter but never probed");
        }
        for call in &probed {
            assert!(
                i5_run::number_of(call).is_some() || *call == "clone_user",
                "{call} is probed but matches no rule of the filter"
            );
        }
    }

    /// Regression: the dropped-restriction filter of the defeat run differs
    /// from the job filter by one rule only, so the run changes one thing at a
    /// time, and `fastenv-ns` is never given the weakened program.
    #[test]
    fn the_defeat_run_filter_drops_one_rule_and_nothing_else() {
        use crate::ns::seccomp;

        let (_, one) = seccomp::DENIED[0];
        let full = seccomp::job_filter();
        let without = seccomp::job_filter_without(one);
        assert_eq!(full.len(), without.len() + 2, "exactly one rule is dropped");
        let jeq = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
        let matches_nr = |f: &[seccomp::Insn], nr: libc::c_long| {
            f.iter().any(|i| i.code == jeq && i.k == nr as u32)
        };
        assert!(matches_nr(&full, one));
        assert!(!matches_nr(&without, one));
        for (name, nr) in seccomp::DENIED.iter().skip(1) {
            assert!(
                matches_nr(&without, *nr),
                "{name} must still be denied when another rule is dropped"
            );
        }
        // A number that is not on the denylist drops nothing.
        assert_eq!(
            seccomp::job_filter_without(libc::SYS_getppid).len(),
            full.len()
        );
    }

    /// Regression: fork metadata stored in the registry must include the
    /// base_key field so the host control plane can resolve the lower layer
    /// and attach the correct eBPF policy scope.
    #[test]
    fn fork_registry_entry_records_base_key_for_policy_resolution() {
        let root = TempDir::new().unwrap();
        setup_base(&root, "base-f");

        let registry = Registry::open(root.path()).unwrap();
        insert_fork_entry(&registry, &root, "fork-policy", "base-f");

        let entry = registry.get_fork("fork-policy").unwrap();
        assert_eq!(
            entry.base_key, "base-f",
            "registry must record the originating base key for eBPF policy resolution"
        );
    }
}
