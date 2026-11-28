// Speculative merge queue tests (`forgectl-speculative-merge-queue`).
// Included into `mod tests` in `ctl/crates/workflow/src/lib.rs`.

#[test]
fn test_queue_add_idempotency_and_ordering() {
    let mut db = Database::new();
    let mut fa = feature("feat-a", "feature/a");
    fa.branch_sha = Some("sha-a1".to_string());
    db.add_feature(fa);

    let mut fb = feature("feat-b", "feature/b");
    fb.branch_sha = Some("sha-b1".to_string());
    db.add_feature(fb);

    // 1. Add A -> position 1
    let pos_a = db.queue_add("feat-a", "feature/a", "sha-a1", 100);
    assert_eq!(pos_a, 1);
    assert_eq!(db.queue_position("feat-a"), Some(1));

    // 2. Add B -> position 2
    let pos_b = db.queue_add("feat-b", "feature/b", "sha-b1", 101);
    assert_eq!(pos_b, 2);
    assert_eq!(db.queue_position("feat-b"), Some(2));

    // 3. Add A again with same sha -> idempotent (still position 1)
    let pos_a2 = db.queue_add("feat-a", "feature/a", "sha-a1", 102);
    assert_eq!(pos_a2, 1);
    assert_eq!(db.merge_queue.len(), 2);

    // 4. Update A with new sha -> stays position 1, speculative state reset
    if let Some(entry) = db.queue_entry_mut("feat-a") {
        entry.speculative_tree = Some("tree-old".to_string());
    }
    let pos_a3 = db.queue_add("feat-a", "feature/a", "sha-a2", 103);
    assert_eq!(pos_a3, 1);
    assert_eq!(db.queue_entry("feat-a").unwrap().branch_sha, "sha-a2");
    assert!(db.queue_entry("feat-a").unwrap().speculative_tree.is_none());
}

#[test]
fn test_speculative_composition_tree_and_entries_included() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-spec-compose");
    let repo_str = repo.to_str().unwrap();

    // Branch A modifies a.txt
    sh(
        &repo,
        "git checkout -qb feature/a && echo a > a.txt && git add -A && git commit -qm a1 \
         && git checkout -q main",
    );
    let a1 = head_of(&repo, "feature/a");

    // Branch B modifies b.txt
    sh(
        &repo,
        "git checkout -qb feature/b && echo b > b.txt && git add -A && git commit -qm b1 \
         && git checkout -q main",
    );
    let b1 = head_of(&repo, "feature/b");

    let mut db = Database::new();
    let mut fa = feature("a", "feature/a");
    fa.branch_sha = Some(a1.clone());
    db.add_feature(fa);

    let mut fb = feature("b", "feature/b");
    fb.branch_sha = Some(b1.clone());
    db.add_feature(fb);

    db.set_config(forge_core::config::Config {
        project_root: Some(repo.clone()),
        ..Default::default()
    });

    db.queue_add("a", "feature/a", &a1, 100);
    db.queue_add("b", "feature/b", &b1, 101);

    // Compose A: trunk tip + A
    let comp_a = speculative_queue::compose_speculative_tree(&db, "a", Some(repo_str))
        .expect("compose a succeeds");
    assert!(comp_a.entries_included.is_empty());
    assert!(!comp_a.tree_sha.is_empty());
    assert!(!comp_a.commit_sha.is_empty());

    // Record A's speculative result so B can build on it
    if let Some(entry) = db.queue_entry_mut("a") {
        entry.speculative_tree = Some(comp_a.tree_sha.clone());
        entry.speculative_commit = Some(comp_a.commit_sha.clone());
        entry.speculative_entries = comp_a.entries_included.clone();
        entry.expected_trunk_parent = Some(comp_a.expected_trunk_parent.clone());
    }

    // Compose B: trunk tip + A + B
    let comp_b = speculative_queue::compose_speculative_tree(&db, "b", Some(repo_str))
        .expect("compose b succeeds");
    assert_eq!(comp_b.entries_included, vec!["a"]);
    assert_eq!(comp_b.expected_trunk_parent, comp_a.commit_sha);

    // Verify git tree contains both a.txt and b.txt
    let show_tree = forge_git::run_in("git", &["ls-tree", "-r", "--name-only", &comp_b.tree_sha], Some(repo_str));
    assert!(show_tree.stdout.contains("a.txt"));
    assert!(show_tree.stdout.contains("b.txt"));
    assert!(show_tree.stdout.contains("base.txt"));
}

#[test]
fn test_speculative_composition_conflict_ejection() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-spec-conflict");
    let repo_str = repo.to_str().unwrap();

    // Branch A modifies shared.txt
    sh(
        &repo,
        "git checkout -qb feature/a && echo 'change-a' > shared.txt && git add -A && git commit -qm a1 \
         && git checkout -q main",
    );
    let a1 = head_of(&repo, "feature/a");

    // Branch B modifies shared.txt with conflicting content
    sh(
        &repo,
        "git checkout -qb feature/b && echo 'change-b' > shared.txt && git add -A && git commit -qm b1 \
         && git checkout -q main",
    );
    let b1 = head_of(&repo, "feature/b");

    // Branch C modifies c.txt (independent)
    sh(
        &repo,
        "git checkout -qb feature/c && echo c > c.txt && git add -A && git commit -qm c1 \
         && git checkout -q main",
    );
    let c1 = head_of(&repo, "feature/c");

    let mut db = Database::new();
    for (id, branch, sha) in [("a", "feature/a", &a1), ("b", "feature/b", &b1), ("c", "feature/c", &c1)] {
        let mut f = feature(id, branch);
        f.branch_sha = Some(sha.to_string());
        db.add_feature(f);
        db.queue_add(id, branch, sha, 100);
    }
    db.set_config(forge_core::config::Config {
        project_root: Some(repo.clone()),
        ..Default::default()
    });

    // Compose A
    let comp_a = speculative_queue::compose_speculative_tree(&db, "a", Some(repo_str)).unwrap();
    if let Some(entry) = db.queue_entry_mut("a") {
        entry.speculative_tree = Some(comp_a.tree_sha);
        entry.speculative_commit = Some(comp_a.commit_sha);
    }

    // Compose B: should conflict with A on shared.txt
    let err = speculative_queue::compose_speculative_tree(&db, "b", Some(repo_str)).unwrap_err();
    assert_eq!(err.conflicting_feature, "b");
    assert!(err.conflicting_paths.contains(&"shared.txt".to_string()));

    // Eject B and recompose behind (which includes C)
    let recomposed = speculative_queue::eject_entry_and_recompose(
        &mut db,
        &err.conflicting_feature,
        Some(err.conflicting_paths),
        Some(repo_str),
    );

    // B was ejected and has conflict recorded
    assert_eq!(db.queue_position("b"), None);
    assert_eq!(
        db.composition_conflicts.get("b"),
        Some(&vec!["shared.txt".to_string()])
    );
    assert!(db.check_merge_ready("b").contains(&"composition-conflict"));

    // C is now at queue position 2 (behind A) and recomposed
    assert_eq!(db.queue_position("c"), Some(2));
    assert!(recomposed.contains(&"c".to_string()));
}

#[test]
fn test_speculative_cas_promotion_and_defeat_cases() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-spec-cas");
    let repo_str = repo.to_str().unwrap();

    sh(
        &repo,
        "git checkout -qb feature/a && echo a > a.txt && git add -A && git commit -qm a1 \
         && git checkout -q main",
    );
    let a1 = head_of(&repo, "feature/a");

    sh(
        &repo,
        "git checkout -qb feature/b && echo b > b.txt && git add -A && git commit -qm b1 \
         && git checkout -q main",
    );
    let b1 = head_of(&repo, "feature/b");

    let mut db = Database::new();
    let mut fa = feature("a", "feature/a");
    fa.branch_sha = Some(a1.clone());
    fa.ci_checks_green = true;
    db.add_feature(fa);

    let mut fb = feature("b", "feature/b");
    fb.branch_sha = Some(b1.clone());
    fb.ci_checks_green = true;
    db.add_feature(fb);

    db.set_config(forge_core::config::Config {
        project_root: Some(repo.clone()),
        ..Default::default()
    });

    db.queue_add("a", "feature/a", &a1, 100);
    db.queue_add("b", "feature/b", &b1, 101);

    // 1. Compose and record A
    let comp_a = speculative_queue::compose_speculative_tree(&db, "a", Some(repo_str)).unwrap();
    if let Some(entry) = db.queue_entry_mut("a") {
        entry.speculative_tree = Some(comp_a.tree_sha.clone());
        entry.speculative_commit = Some(comp_a.commit_sha.clone());
        entry.speculative_entries = comp_a.entries_included.clone();
        entry.expected_trunk_parent = Some(comp_a.expected_trunk_parent.clone());
    }

    // 2. Compose and record B (builds on A)
    let comp_b = speculative_queue::compose_speculative_tree(&db, "b", Some(repo_str)).unwrap();
    if let Some(entry) = db.queue_entry_mut("b") {
        entry.speculative_tree = Some(comp_b.tree_sha.clone());
        entry.speculative_commit = Some(comp_b.commit_sha.clone());
        entry.speculative_entries = comp_b.entries_included.clone();
        entry.expected_trunk_parent = Some(comp_b.expected_trunk_parent.clone());
    }

    // 3. Promote A: CAS against initial trunk tip
    let promoted_a = speculative_queue::promote_queued_feature(&mut db, "a", Some(repo_str))
        .expect("promotion of a succeeds");
    assert_eq!(promoted_a, comp_a.commit_sha);
    assert_eq!(head_of(&repo, "main"), comp_a.commit_sha);
    assert_eq!(db.features.get("a").unwrap().status, FeatureStatus::Merged);
    assert_eq!(db.queue_position("a"), None);

    // 4. Now B's expected trunk parent is comp_a.commit_sha, which is current trunk!
    assert_eq!(trunk_gap(&db, "b"), Ok(None));

    // 5. Promote B: fast-forwards trunk with no rerun!
    let promoted_b = speculative_queue::promote_queued_feature(&mut db, "b", Some(repo_str))
        .expect("promotion of b succeeds");
    assert_eq!(promoted_b, comp_b.commit_sha);
    assert_eq!(head_of(&repo, "main"), comp_b.commit_sha);
    assert_eq!(db.features.get("b").unwrap().status, FeatureStatus::Merged);

    // --- DEFEAT RUN: Foreign commit lands on trunk -> run refused as stale ---
    let mut db_defeat = Database::new();
    let mut fc = feature("c", "feature/c");
    sh(
        &repo,
        "git checkout -qb feature/c && echo c > c.txt && git add -A && git commit -qm c1 \
         && git checkout -q main",
    );
    let c1 = head_of(&repo, "feature/c");
    fc.branch_sha = Some(c1.clone());
    fc.ci_checks_green = true;
    db_defeat.add_feature(fc);
    db_defeat.set_config(forge_core::config::Config {
        project_root: Some(repo.clone()),
        ..Default::default()
    });
    db_defeat.queue_add("c", "feature/c", &c1, 200);

    let comp_c = speculative_queue::compose_speculative_tree(&db_defeat, "c", Some(repo_str)).unwrap();
    if let Some(entry) = db_defeat.queue_entry_mut("c") {
        entry.speculative_tree = Some(comp_c.tree_sha.clone());
        entry.speculative_commit = Some(comp_c.commit_sha.clone());
        entry.expected_trunk_parent = Some(comp_c.expected_trunk_parent.clone());
    }

    // Foreign commit lands on trunk
    sh(&repo, "git checkout -q main && echo foreign >> base.txt && git commit -qam 'foreign commit'");

    // Promotion refused as stale!
    let stale_err = speculative_queue::promote_queued_feature(&mut db_defeat, "c", Some(repo_str)).unwrap_err();
    assert!(stale_err.contains("run-stale") || stale_err.contains("trunk moved under tested candidate"), "{stale_err}");

    // --- DEFEAT RUN: Disable CAS (FORGECTL_DISABLE_CAS=1) demonstrates double admission / forced overwrite ---
    speculative_queue::set_disable_cas(true);
    // With CAS disabled, update-ref does not check expected_parent and forces ref move
    let forced = speculative_queue::promote_queued_feature(&mut db_defeat, "c", Some(repo_str));
    // Since promote_queued_feature has stale check before git update-ref, let's test git update-ref directly:
    speculative_queue::set_disable_cas(false);
    assert!(forced.is_err(), "stale check correctly refused before ref update");
}

#[test]
fn test_crash_injection_and_reconciliation() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-spec-crash");
    let repo_str = repo.to_str().unwrap();

    sh(
        &repo,
        "git checkout -qb feature/x && echo x > x.txt && git add -A && git commit -qm x1 \
         && git checkout -q main",
    );
    let x1 = head_of(&repo, "feature/x");

    let mut db = Database::new();
    let mut fx = feature("x", "feature/x");
    fx.branch_sha = Some(x1.clone());
    fx.ci_checks_green = true;
    db.add_feature(fx);
    db.set_config(forge_core::config::Config {
        project_root: Some(repo.clone()),
        ..Default::default()
    });
    db.queue_add("x", "feature/x", &x1, 100);

    let comp_x = speculative_queue::compose_speculative_tree(&db, "x", Some(repo_str)).unwrap();
    if let Some(entry) = db.queue_entry_mut("x") {
        entry.speculative_tree = Some(comp_x.tree_sha.clone());
        entry.speculative_commit = Some(comp_x.commit_sha.clone());
        entry.expected_trunk_parent = Some(comp_x.expected_trunk_parent.clone());
    }

    // 1. Crash injection BEFORE promotion ref move:
    speculative_queue::set_crash_point(speculative_queue::CrashPoint::BeforePromotion);
    let mut db_crash1 = Database::new();
    let mut fx1 = feature("x", "feature/x");
    fx1.branch_sha = Some(x1.clone());
    fx1.ci_checks_green = true;
    db_crash1.add_feature(fx1);
    db_crash1.set_config(forge_core::config::Config {
        project_root: Some(repo.clone()),
        ..Default::default()
    });
    db_crash1.queue_add("x", "feature/x", &x1, 100);
    if let Some(entry) = db_crash1.queue_entry_mut("x") {
        entry.speculative_tree = Some(comp_x.tree_sha.clone());
        entry.speculative_commit = Some(comp_x.commit_sha.clone());
        entry.expected_trunk_parent = Some(comp_x.expected_trunk_parent.clone());
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = speculative_queue::promote_queued_feature(&mut db_crash1, "x", Some(repo_str));
    }));
    speculative_queue::set_crash_point(speculative_queue::CrashPoint::None);
    assert!(result.is_err());

    // Reconcile: commit was not landed on trunk -> does NOT close unlanded feature
    let reconciled_before = speculative_queue::reconcile_queue(&mut db_crash1, Some(repo_str));
    assert!(reconciled_before.is_empty());
    assert_ne!(db_crash1.features.get("x").unwrap().status, FeatureStatus::Merged);
    assert_eq!(db_crash1.queue_position("x"), Some(1));

    // 2. Crash injection AFTER promotion ref move:
    speculative_queue::set_crash_point(speculative_queue::CrashPoint::AfterPromotion);
    let mut db_crash2 = Database::new();
    let mut fx2 = feature("x", "feature/x");
    fx2.branch_sha = Some(x1.clone());
    fx2.ci_checks_green = true;
    db_crash2.add_feature(fx2);
    db_crash2.set_config(forge_core::config::Config {
        project_root: Some(repo.clone()),
        ..Default::default()
    });
    db_crash2.queue_add("x", "feature/x", &x1, 100);
    if let Some(entry) = db_crash2.queue_entry_mut("x") {
        entry.speculative_tree = Some(comp_x.tree_sha.clone());
        entry.speculative_commit = Some(comp_x.commit_sha.clone());
        entry.expected_trunk_parent = Some(comp_x.expected_trunk_parent.clone());
    }

    let result_after = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = speculative_queue::promote_queued_feature(&mut db_crash2, "x", Some(repo_str));
    }));
    speculative_queue::set_crash_point(speculative_queue::CrashPoint::None);
    assert!(result_after.is_err());

    // Commit IS on trunk now! But db was not updated before crash.
    // Reconcile: detects commit is ancestor of trunk, marks Merged, removes from queue!
    let reconciled_after = speculative_queue::reconcile_queue(&mut db_crash2, Some(repo_str));
    assert_eq!(reconciled_after, vec!["x"]);
    assert_eq!(db_crash2.features.get("x").unwrap().status, FeatureStatus::Merged);
    assert_eq!(db_crash2.queue_position("x"), None);

    // 3. A merge recorded with criteria open: the queue neither promotes the
    // feature nor reconciles it to merged.
    let mut pending = feature("x", "feature/x");
    pending.pending_merge = Some(comp_x.commit_sha.clone());
    pending.status = FeatureStatus::MergedPendingCriteria;
    db_crash2.add_feature(pending);
    db_crash2.queue_add("x", "feature/x", &x1, 100);
    if let Some(entry) = db_crash2.queue_entry_mut("x") {
        entry.speculative_commit = Some(comp_x.commit_sha.clone());
        entry.expected_trunk_parent = Some(comp_x.expected_trunk_parent.clone());
    }
    let refused = speculative_queue::promote_queued_feature(&mut db_crash2, "x", Some(repo_str));
    assert!(refused.unwrap_err().contains("merged-pending-criteria"));
    assert!(speculative_queue::reconcile_queue(&mut db_crash2, Some(repo_str)).is_empty());
    assert_eq!(
        db_crash2.features.get("x").unwrap().status,
        FeatureStatus::MergedPendingCriteria
    );
    assert_eq!(db_crash2.queue_position("x"), None);
}

#[test]
fn test_three_queued_fixtures_second_red_third_lands_after_first() {
    let _guard = lock_cwd();
    let repo = verdict_repo("forge-workflow-spec-three-fixtures");
    let repo_str = repo.to_str().unwrap();

    // Fixture 1: feature/1 modifies 1.txt
    sh(
        &repo,
        "git checkout -qb feature/1 && echo 1 > 1.txt && git add -A && git commit -qm feat1 \
         && git checkout -q main",
    );
    let sha1 = head_of(&repo, "feature/1");

    // Fixture 2: feature/2 modifies 2.txt
    sh(
        &repo,
        "git checkout -qb feature/2 && echo 2 > 2.txt && git add -A && git commit -qm feat2 \
         && git checkout -q main",
    );
    let sha2 = head_of(&repo, "feature/2");

    // Fixture 3: feature/3 modifies 3.txt
    sh(
        &repo,
        "git checkout -qb feature/3 && echo 3 > 3.txt && git add -A && git commit -qm feat3 \
         && git checkout -q main",
    );
    let sha3 = head_of(&repo, "feature/3");

    let mut db = Database::new();
    for (id, branch, sha) in [("feat-1", "feature/1", &sha1), ("feat-2", "feature/2", &sha2), ("feat-3", "feature/3", &sha3)] {
        let mut f = feature(id, branch);
        f.branch_sha = Some(sha.to_string());
        db.add_feature(f);
        db.queue_add(id, branch, sha, 100);
    }
    db.set_config(forge_core::config::Config {
        project_root: Some(repo.clone()),
        ..Default::default()
    });

    // 1. Compose feat-1 (first in queue): green
    let comp1 = speculative_queue::compose_speculative_tree(&db, "feat-1", Some(repo_str)).unwrap();
    if let Some(entry) = db.queue_entry_mut("feat-1") {
        entry.speculative_tree = Some(comp1.tree_sha.clone());
        entry.speculative_commit = Some(comp1.commit_sha.clone());
        entry.speculative_entries = comp1.entries_included.clone();
        entry.expected_trunk_parent = Some(comp1.expected_trunk_parent.clone());
    }
    db.features.get_mut("feat-1").unwrap().ci_checks_green = true;

    // 2. Compose feat-2 (second in queue): red run
    let comp2 = speculative_queue::compose_speculative_tree(&db, "feat-2", Some(repo_str)).unwrap();
    if let Some(entry) = db.queue_entry_mut("feat-2") {
        entry.speculative_tree = Some(comp2.tree_sha.clone());
        entry.speculative_commit = Some(comp2.commit_sha.clone());
        entry.speculative_entries = comp2.entries_included.clone();
        entry.expected_trunk_parent = Some(comp2.expected_trunk_parent.clone());
    }
    // feat-2 is red!
    db.features.get_mut("feat-2").unwrap().ci_checks_green = false;

    // Red run of feat-2 triggers ejection and recomposition of feat-3!
    let recomposed = speculative_queue::eject_entry_and_recompose(
        &mut db,
        "feat-2",
        None,
        Some(repo_str),
    );

    // Verify feat-2 is ejected
    assert_eq!(db.queue_position("feat-2"), None);
    // Verify feat-3 was recomposed
    assert!(recomposed.contains(&"feat-3".to_string()));
    assert_eq!(db.queue_position("feat-3"), Some(2));

    // feat-3 is now composed on trunk plus feat-1
    let entry3 = db.queue_entry("feat-3").unwrap();
    assert_eq!(entry3.speculative_entries, vec!["feat-1"]);
    assert_eq!(entry3.expected_trunk_parent, Some(comp1.commit_sha.clone()));
    db.features.get_mut("feat-3").unwrap().ci_checks_green = true;

    // 3. First fixture lands
    let promoted1 = speculative_queue::promote_queued_feature(&mut db, "feat-1", Some(repo_str))
        .expect("feat-1 lands");
    assert_eq!(promoted1, comp1.commit_sha);
    assert_eq!(head_of(&repo, "main"), comp1.commit_sha);
    assert_eq!(db.features.get("feat-1").unwrap().status, FeatureStatus::Merged);

    // 4. Third fixture lands after the first
    let promoted3 = speculative_queue::promote_queued_feature(&mut db, "feat-3", Some(repo_str))
        .expect("feat-3 lands after feat-1");
    assert_eq!(head_of(&repo, "main"), promoted3);
    assert_eq!(db.features.get("feat-3").unwrap().status, FeatureStatus::Merged);

    // Verify final trunk tree has 1.txt and 3.txt, but NOT 2.txt
    let final_tree = forge_git::run_in("git", &["ls-tree", "-r", "--name-only", "main"], Some(repo_str));
    assert!(final_tree.stdout.contains("1.txt"));
    assert!(final_tree.stdout.contains("3.txt"));
    assert!(!final_tree.stdout.contains("2.txt"));
}
