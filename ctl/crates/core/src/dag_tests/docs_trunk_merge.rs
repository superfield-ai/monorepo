    // --- `ci-green-survives-docs-only-trunk-merge` ---
    //
    // The gate half of the owner decision of 24 October 2026: a trunk change
    // that touches no code does not void a green run. Each test takes a full
    // green at `green`, moves the branch to `head` through the span it names,
    // records `ci_code_sha` exactly when `carried_green_profile` accepts that
    // span (what `sync-branch` and `run-ci` do from git), and asks the gate.

    fn docs_profiles() -> Vec<crate::ci_profile::CiProfile> {
        let lane = |name: &str, globs: &[&str]| crate::ci_profile::CiProfile {
            name: name.to_string(),
            when_only: globs.iter().map(|g| g.to_string()).collect(),
            command: format!("bash scripts/ci-gates.sh {name}"),
            schedule: None,
            on_tag: None,
            secrets: vec![],
            capabilities: vec![],
        };
        // The monorepo's order: ctl first, then docs.
        vec![lane("ctl", &["ctl/**"]), lane("docs", &["**/*.md", "docs/**"])]
    }

    fn trunk_merge(sha: &str, first: &str, clean: bool) -> crate::ci_profile::SpanCommit {
        crate::ci_profile::SpanCommit {
            sha: sha.to_string(),
            parents: vec![first.to_string(), "trunk-tip".to_string()],
            merges_trunk: true,
            clean,
        }
    }

    /// A feature green at `green`, whose head moved to `head` by `span`
    /// changing `changed`. `docs_run` says whether the docs run on the merged
    /// head has happened yet, which is what `run-ci` records when it carries.
    fn moved_by(
        span: &[crate::ci_profile::SpanCommit],
        changed: &[&str],
        docs_run: bool,
    ) -> Vec<&'static str> {
        let mut f = make_merge_ready_feature("a");
        f.ci_head_sha = Some("green".to_string());
        f.branch_sha = Some("head".to_string());
        f.review_head_sha = Some("head".to_string());
        let changed: Vec<String> = changed.iter().map(|s| s.to_string()).collect();
        let profiles = docs_profiles();
        let carried =
            crate::ci_profile::carried_green_profile("green", span, &changed, &profiles).is_ok();
        if carried {
            f.ci_code_sha = Some("green".to_string());
            if docs_run {
                f.ci_head_sha = Some("head".to_string());
            }
        }
        let mut features = HashMap::new();
        features.insert("a".to_string(), f);
        check_merge_ready(&features, "a", false, &[], &[])
    }

    #[test]
    fn a_green_full_run_and_a_docs_only_trunk_merge_and_a_green_docs_run_is_ready() {
        let span = [trunk_merge("head", "green", true)];
        let reasons = moved_by(&span, &["docs/plan.md", "melt/README.md"], true);
        assert!(reasons.is_empty(), "{reasons:?}");
    }

    #[test]
    fn a_docs_only_trunk_merge_asks_for_the_docs_run_and_not_a_full_one() {
        let span = [trunk_merge("head", "green", true)];
        let reasons = moved_by(&span, &["docs/plan.md"], false);
        assert_eq!(reasons, vec!["docs-ci-needed"]);
        assert!(!reasons.contains(&"ci-stale"));
    }

    #[test]
    fn a_red_docs_run_on_the_merged_head_is_not_ready() {
        let span = [trunk_merge("head", "green", true)];
        let changed = vec!["docs/plan.md".to_string()];
        let profiles = docs_profiles();
        assert!(crate::ci_profile::carried_green_profile("green", &span, &changed, &profiles).is_ok());
        let mut f = make_merge_ready_feature("a");
        f.branch_sha = Some("head".to_string());
        f.review_head_sha = Some("head".to_string());
        f.ci_code_sha = Some("green".to_string());
        f.ci_head_sha = Some("head".to_string());
        f.ci_checks_green = false;
        let mut features = HashMap::new();
        features.insert("a".to_string(), f);
        let reasons = check_merge_ready(&features, "a", false, &[], &[]);
        assert_eq!(reasons, vec!["checks-not-green"]);
    }

    #[test]
    fn a_code_path_in_the_trunk_delta_is_ci_stale() {
        let span = [trunk_merge("head", "green", true)];
        let reasons = moved_by(&span, &["docs/plan.md", "crates/core/src/lib.rs"], true);
        assert_eq!(reasons, vec!["ci-stale"]);
    }

    #[test]
    fn a_trunk_delta_the_ctl_lane_owns_counts_as_code() {
        let span = [trunk_merge("head", "green", true)];
        let reasons = moved_by(&span, &["ctl/docs/technical/daemon.md"], true);
        assert_eq!(reasons, vec!["ci-stale"]);
    }

    #[test]
    fn a_conflicted_trunk_merge_is_ci_stale() {
        let span = [trunk_merge("head", "green", false)];
        let reasons = moved_by(&span, &["docs/plan.md"], true);
        assert_eq!(reasons, vec!["ci-stale"]);
    }

    #[test]
    fn a_non_merge_commit_after_the_green_is_ci_stale() {
        let own = crate::ci_profile::SpanCommit {
            sha: "head".to_string(),
            parents: vec!["merged".to_string()],
            merges_trunk: false,
            clean: false,
        };
        let span = [own, trunk_merge("merged", "green", true)];
        let reasons = moved_by(&span, &["docs/plan.md"], true);
        assert_eq!(reasons, vec!["ci-stale"]);
    }

    #[test]
    fn a_merge_of_a_branch_that_is_not_trunk_is_ci_stale() {
        let mut side = trunk_merge("head", "green", true);
        side.merges_trunk = false;
        let reasons = moved_by(&[side], &["docs/plan.md"], true);
        assert_eq!(reasons, vec!["ci-stale"]);
    }

    #[test]
    fn two_docs_only_trunk_merges_in_a_row_still_carry() {
        let span = [
            trunk_merge("head", "middle", true),
            trunk_merge("middle", "green", true),
        ];
        let reasons = moved_by(&span, &["docs/a.md", "docs/b.md"], true);
        assert!(reasons.is_empty(), "{reasons:?}");
    }

    #[test]
    fn a_green_that_is_not_on_the_first_parent_line_is_ci_stale() {
        let span = [trunk_merge("head", "elsewhere", true)];
        let reasons = moved_by(&span, &["docs/plan.md"], true);
        assert_eq!(reasons, vec!["ci-stale"]);
    }
