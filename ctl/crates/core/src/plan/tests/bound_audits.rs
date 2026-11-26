    /// `forgectl-plan-save-sidecars-recoverable`: a bound save rechecks every
    /// audit it read against the disk, the ones it did not change included.
    #[test]
    fn an_unchanged_audit_edited_meanwhile_refuses_the_save() {
        use crate::flake_audit::{self, Opening, OpenRequest, Outcome};
        let _guard = lock_process_env();
        let root = save_scratch("unchanged-audit");
        let store = root.join("proj.plan");
        let mut db = Database::new();
        db.default_branch = NO_TRUNK.to_string();
        db.add_feature(feature("repair"));
        db.add_feature(feature("other"));
        let now = 1_793_145_600;
        let audit = flake_audit::open(
            OpenRequest {
                id: "store-lock".to_string(),
                test: "binary::store_lock::two_writers".to_string(),
                package: "forgectl".to_string(),
                repair_feature: "repair".to_string(),
                opening: Opening {
                    candidate: None,
                    candidate_sha: "c".to_string(),
                    outcomes: vec![Outcome::Pass, Outcome::Fail],
                    trunk_sha: "t".to_string(),
                    trunk_outcome: Outcome::Pass,
                },
                expires: None,
            },
            &db.features,
            &db.flake_audits,
            now,
        )
        .unwrap();
        db.flake_audits.insert(audit.id.clone(), audit);
        db.save(&store).expect("the first save writes the audit");

        // The session loads, changes a feature, and binds it to the audits.
        let mut mine = Database::load(&store).unwrap();
        mine.features.get_mut("other").unwrap().problem = "changed by this save".to_string();
        mine.save_feature_with_flake_audits("other");

        // Another process edits the audit this save never changed.
        let path = store.join("flake-audits/store-lock.yaml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}# edited meanwhile\n")).unwrap();
        let edited = std::fs::read_to_string(&path).unwrap();

        let refused = mine.save(&store).expect_err("the contested audit refuses the save");
        assert!(refused.contains("flake-audits/store-lock.yaml"), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        let reloaded = Database::load(&store).unwrap();
        assert_ne!(reloaded.features["other"].problem, "changed by this save");
        let _ = std::fs::remove_dir_all(&root);
    }
