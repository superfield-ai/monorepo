// `executor-trust-receipts-producer` on the local path: the `ci` step result
// `run_ci` records carries a receipt when the project has a trust policy and
// this node holds a key. `include!`d into `mod tests` like its siblings.

mod producer {
    use crate::ci_step_record;
    use forge_core::executor_trust::{merge_blockers_at, trust_executor};
    use forge_core::plan::results::{write_step_result, ResultKey, WORKFLOW_NAME};
    use forge_flowd::receipt::ReceiptKey;
    use forge_flowd_protocol::TrustedExecutor;
    use std::path::{Path, PathBuf};

    const SHA: &str = "c0ffee0000000000000000000000000000000001";
    const NOW: u64 = 1_000;

    fn store(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "forge-wf-rp-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("proj.plan");
        forge_core::plan::bootstrap(&store).unwrap();
        (root, store)
    }

    fn key() -> ResultKey {
        ResultKey {
            sha: SHA.to_string(),
            workflow: WORKFLOW_NAME.to_string(),
            workflow_hash: "wh".to_string(),
            image: "img".to_string(),
        }
    }

    fn ci(green: bool) -> forge_ci::CiResult {
        forge_ci::CiResult {
            green,
            stdout: String::new(),
            stderr: String::new(),
            tests_collected: 3,
            tests_executed: 3,
            skipped: Vec::new(),
            package_selection: None,
            per_check: Vec::new(),
            cost: Default::default(),
            exit_code: None,
            interrupted: false,
            infrastructure_class: None,
        }
    }

    fn node_key() -> ReceiptKey {
        ReceiptKey::generate("rk-test", "node-test").unwrap()
    }

    fn trust(store: &Path, key: &ReceiptKey) {
        trust_executor(
            store,
            "proj",
            TrustedExecutor {
                key_id: key.key_id().to_string(),
                public_key: key.public_key_hex(),
                allowed_profiles: Vec::new(),
            },
            &forge_core::node::Signer::default(),
        )
        .unwrap();
    }

    fn blockers(store: &Path) -> Vec<&'static str> {
        merge_blockers_at(store, &key(), &["ci".to_string()], NOW)
    }

    #[test]
    fn a_local_ci_result_carries_a_receipt_the_gate_accepts() {
        let (root, store) = store("ok");
        let k = node_key();
        trust(&store, &k);
        let rec = ci_step_record(&store, &key(), &ci(true), NOW, NOW - 5, &[], None, (Some(&k), Path::new("/nonexistent-repo"), "main"));
        let receipt = rec.receipt.clone().expect("receipt");
        assert_eq!(receipt.payload.source_oid, SHA);
        write_step_result(&store, &rec).unwrap();
        assert_eq!(blockers(&store), Vec::<&str>::new());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_red_run_or_a_node_without_a_key_leaves_the_gate_blocked() {
        let (root, store) = store("neg");
        let k = node_key();
        trust(&store, &k);
        for (label, green, key_opt) in [("red", false, Some(&k)), ("no key", true, None)] {
            let rec = ci_step_record(&store, &key(), &ci(green), NOW, NOW - 5, &[], None, (key_opt, Path::new("/nonexistent-repo"), "main"));
            assert!(rec.receipt.is_none(), "{label}");
            write_step_result(&store, &rec).unwrap();
            assert_eq!(blockers(&store), vec!["executor-receipt-missing"], "{label}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn without_a_policy_the_record_is_unchanged_and_no_key_is_needed() {
        let (root, store) = store("nopolicy");
        let k = node_key();
        let with = ci_step_record(&store, &key(), &ci(true), NOW, NOW - 5, &[], None, (Some(&k), Path::new("/nonexistent-repo"), "main"));
        let without = ci_step_record(&store, &key(), &ci(true), NOW, NOW - 5, &[], None, (None, Path::new("/nonexistent-repo"), "main"));
        assert!(with.receipt.is_none());
        assert_eq!(
            serde_json::to_string(&with).unwrap(),
            serde_json::to_string(&without).unwrap()
        );
        write_step_result(&store, &with).unwrap();
        assert_eq!(blockers(&store), Vec::<&str>::new());
        assert!(!store.join("executor-trust").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// `executor-trust-receipts-manifest-digest` on the local writer: a
    /// pinned digest is matched by the trunk-built manifest, and a wrong one
    /// leaves the result without a receipt.
    #[test]
    fn a_local_ci_result_under_a_pinned_digest_signs_it_or_fails_closed() {
        let (root, store) = store("pinned");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(".forgectl.yaml"), "ci:\n  workflow: gate.yaml\n").unwrap();
        std::fs::write(
            repo.join("gate.yaml"),
            "name: gate\nsteps:\n  - id: ci\n    run: cargo test\n",
        )
        .unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "trunk"]);
        let sha = git(&repo, &["rev-parse", "HEAD"]);
        let k = node_key();
        trust(&store, &k);
        let repo_str = repo.to_str().unwrap();
        let spec = forge_ci::manifest::PinSpec {
            object_format: "sha1".to_string(),
            execution_profile: "local".to_string(),
            policy_version: "v1".to_string(),
            secret_versions: Default::default(),
        };
        let policy = forge_ci::manifest::pin_policy_from_trunk(repo_str, "main", &spec).unwrap();
        let digest = forge_ci::manifest::build_manifest_for_commit(
            repo_str, &policy, "proj", repo_str, &sha,
        )
        .unwrap()
        .manifest
        .digest()
        .unwrap();
        let mut rk = key();
        rk.sha = sha.clone();
        let signer = forge_core::node::Signer::default();
        forge_core::executor_trust::set_bindings(&store, "v1", &digest, 0, &signer).unwrap();
        let rec = ci_step_record(&store, &rk, &ci(true), NOW, NOW - 5, &[], None, (Some(&k), &repo, "main"));
        assert_eq!(rec.receipt.as_ref().unwrap().payload.manifest_digest, digest);
        write_step_result(&store, &rec).unwrap();
        assert_eq!(
            merge_blockers_at(&store, &rk, &["ci".to_string()], NOW),
            Vec::<&str>::new()
        );
        forge_core::executor_trust::set_bindings(&store, "v1", "sha256:wrong", 0, &signer).unwrap();
        let rec = ci_step_record(&store, &rk, &ci(true), NOW, NOW - 5, &[], None, (Some(&k), &repo, "main"));
        assert!(rec.receipt.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
