// `ci-selection-verified-and-shown-by-forgectl`: the gate's recomputation of the package selection against
// real git and a real (dependency-free) cargo workspace. Trunk's selector is a stub that selects the package
// whose directory a changed path is under, and every package for a path it cannot place. `include!`d into the
// same `mod tests` as `scope.rs`, sharing its helpers.

const STUB_SELECTOR: &str = r#"import sys
a = sys.argv
changed = [l.strip() for l in open(a[a.index("--changed") + 1]) if l.strip()]
names = []
for c in changed:
    top = c.split("/")[0]
    if top in ("alpha", "beta"):
        if top not in names:
            names.append(top)
    else:
        print("ALL")
        sys.exit(0)
print("\n".join(names))
"#;

const STUB_LISTER: &str = "list_ci_packages() { printf 'alpha\\nbeta\\n'; }\n";

/// A repository whose trunk carries the stub selector and a two-package workspace, with `feature/x` in a
/// worktree and one commit on it that changes `paths`.
fn package_scope_db(name: &str, paths: &[&str]) -> (Database, PathBuf, PathBuf) {
    let repo = repo_with_worktree(name);
    for (file, text) in [
        ("ci/affected-packages.py", STUB_SELECTOR),
        ("ci/select-packages.sh", STUB_LISTER),
        (".forgectl.yaml", "ci:\n  command: true\n"),
        ("Cargo.toml", "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"2\"\n"),
        ("alpha/Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        ("alpha/src/lib.rs", ""),
        ("beta/Cargo.toml", "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        ("beta/src/lib.rs", ""),
    ] {
        let p = repo.join(file);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    sh(&repo, "git add -A && git commit -qm trunk-files");
    let wt = repo.join("../wt-x");
    sh(&wt, "git merge -q main");
    for path in paths {
        let p = wt.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("// {path}\n")).unwrap();
    }
    sh(&wt, "git add -A && git commit -qm change");
    let sha = String::from_utf8(
        std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&wt).output().unwrap().stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let store = repo.join("../proj.plan");
    let mut db = Database::new();
    let mut f = feature("x", "feature/x");
    f.branch_sha = Some(sha);
    db.add_feature(f);
    db.set_config(forge_core::config::Config {
        sandbox_image: forge_core::config::Resolved {
            value: TEST_CI_IMAGE.to_string(),
            layer: forge_core::config::Layer::Project,
        },
        ci_command: forge_core::config::Resolved {
            value: "true".to_string(),
            layer: forge_core::config::Layer::Project,
        },
        flowd_socket: forge_core::config::Resolved {
            value: test_flowd_no_grants(),
            layer: forge_core::config::Layer::Global,
        },
        store_path: Some(store.clone()),
        project_root: Some(repo.clone()),
        ..Default::default()
    });
    db.save(&store).expect("bootstrap store");
    (db, repo, store)
}

fn record_packages(db: &Database, store: &Path, selection: Option<forge_core::package_selection::PackageSelection>) {
    let sha = db.features["x"].branch_sha.clone().unwrap();
    let record = forge_core::plan::results::StepResultFile {
        format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
        sha,
        workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
        workflow_hash: db.config().ci_cost_workflow_hash(),
        image: db.effective_ci_image().to_string(),
        step: "ci".to_string(),
        conclusion: forge_core::StepConclusion::Success,
        tests_collected: 1,
        tests_executed: 1,
        tests_skipped: 0,
        recorded_at: 1,
        receipt: None,
        selection: Vec::new(),
        profile: None,
        job_evidence: None,
        sandbox: None,
        prefetch: None,
        package_selection: selection,
        trace_id: None,
        speculative_tree: None,
        speculative_entries: Vec::new(),
        per_check: Vec::new(),
        infrastructure_class: None,
        attempts: Vec::new(),
    };
    forge_core::plan::results::write_step_result(store, &record).expect("write result");
}

fn packages(mode: &str, names: &[&str]) -> Option<forge_core::package_selection::PackageSelection> {
    Some(forge_core::package_selection::PackageSelection {
        mode: mode.to_string(),
        reason: String::new(),
        selected: names.iter().map(|n| (n.to_string(), "changed".to_string())).collect(),
        skipped: ["alpha", "beta"]
            .iter()
            .filter(|n| !names.contains(n))
            .map(|n| (n.to_string(), "nothing reached it".to_string()))
            .collect(),
        symbol_selection: None,
    })
}

#[test]
fn gate_refuses_a_recorded_run_that_selected_fewer_packages_than_trunk_would() {
    let _guard = lock_cwd();
    let (db, repo, store) = package_scope_db("forge-workflow-pkg-omit", &["alpha/src/a.rs", "beta/src/b.rs"]);
    let _stand_in = StandIn::in_repo(&repo);
    record_packages(&db, &store, packages("scoped", &["alpha"]));
    let err = verify_recorded_package_selection(&db, "x").unwrap_err();
    assert!(err.contains("omits 1 package(s)") && err.ends_with(": beta"), "{err}");
    record_packages(&db, &store, packages("scoped", &["alpha", "beta"]));
    verify_recorded_package_selection(&db, "x").expect("the selection trunk makes is accepted");
}

#[test]
fn gate_refuses_a_branch_that_skips_select_packages_and_records_nothing() {
    let _guard = lock_cwd();
    // Defeat run: the branch edits scripts/ci-gates.sh and records an empty scoped selection. Trunk's rule says
    // a change to scripts/ selects every package, so the empty record omits both.
    let (db, repo, store) = package_scope_db("forge-workflow-pkg-defeat", &["alpha/src/a.rs", "scripts/ci-gates.sh"]);
    let _stand_in = StandIn::in_repo(&repo);
    record_packages(&db, &store, packages("scoped", &[]));
    let err = verify_recorded_package_selection(&db, "x").unwrap_err();
    assert!(err.contains("alpha, beta"), "{err}");
    record_packages(&db, &store, packages("all", &["alpha", "beta"]));
    verify_recorded_package_selection(&db, "x").expect("a full record covers the gate edit");
    record_packages(&db, &store, packages("all", &["alpha"]));
    assert!(verify_recorded_package_selection(&db, "x").is_err(), "a full record that lists fewer is a lie");
}

#[test]
fn a_run_recorded_without_a_selection_reads_as_a_full_run() {
    let _guard = lock_cwd();
    let (db, repo, store) = package_scope_db("forge-workflow-pkg-legacy", &["alpha/src/a.rs"]);
    let _stand_in = StandIn::in_repo(&repo);
    record_packages(&db, &store, None);
    verify_recorded_package_selection(&db, "x").expect("no selection key is accepted");
    let lines = package_selection_lines(&db, "x");
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("none recorded (every package assumed"), "{lines:?}");
}

#[test]
fn show_feature_lines_name_selected_and_skipped_packages_with_reasons() {
    let _guard = lock_cwd();
    let (db, repo, store) = package_scope_db("forge-workflow-pkg-lines", &["alpha/src/a.rs"]);
    let _stand_in = StandIn::in_repo(&repo);
    record_packages(&db, &store, packages("scoped", &["alpha"]));
    let lines = package_selection_lines(&db, "x");
    assert_eq!(
        lines,
        vec![
            "package selection: scoped (1 selected, 1 skipped)",
            "selected alpha: changed",
            "skipped beta: nothing reached it",
        ]
    );
    verify_recorded_package_selection(&db, "x").expect("alpha is all trunk chose");
}

#[test]
fn doubt_requires_a_full_record() {
    let _guard = lock_cwd();
    let (mut db, repo, store) = package_scope_db("forge-workflow-pkg-doubt", &["alpha/src/a.rs"]);
    let _stand_in = StandIn::in_repo(&repo);
    // The recorded sha is not what the checkout holds, so nothing can be recomputed.
    db.features.get_mut("x").unwrap().branch_sha = Some("0".repeat(40));
    record_packages(&db, &store, packages("scoped", &["alpha"]));
    let err = verify_recorded_package_selection(&db, "x").unwrap_err();
    assert!(err.contains("only a run that recorded a full selection counts"), "{err}");
    record_packages(&db, &store, packages("all", &["alpha", "beta"]));
    verify_recorded_package_selection(&db, "x").expect("a full record needs no recomputation");
}

#[test]
fn no_package_selector_on_trunk_means_no_package_scoping() {
    let _guard = lock_cwd();
    let (db, repo, store) = package_scope_db("forge-workflow-pkg-none", &["alpha/src/a.rs"]);
    sh(&repo, "git rm -q ci/affected-packages.py && git commit -qm drop");
    let _stand_in = StandIn::in_repo(&repo);
    record_packages(&db, &store, packages("scoped", &[]));
    verify_recorded_package_selection(&db, "x").expect("trunk without a selector has nothing to compare with");
}

#[test]
fn symbol_selection_is_recorded_and_shown_beside_the_package_selection() {
    // `ci-merge-runs-select-by-symbol-graph`: the gate's record carries level three's shadow selection. forgectl
    // stores it and prints it with the package selection. It is a report, never a gate.
    let _guard = lock_cwd();
    let (db, repo, store) = package_scope_db("forge-workflow-sym-shadow", &["alpha/src/a.rs"]);
    let _stand_in = StandIn::in_repo(&repo);

    let mut sel = packages("scoped", &["alpha"]).unwrap();
    sel.symbol_selection = Some(forge_core::package_selection::SymbolSelectionRecord {
        mode: "shadow".to_string(),
        fallback: false,
        fallback_reason: None,
        selected_tests: vec!["alpha/src/lib.rs::tests::a".to_string()],
        selected_packages: vec!["alpha".to_string()],
        shadow_diff: Some(forge_core::package_selection::ShadowDiffRecord {
            package_test_count: 5,
            symbol_test_count: 1,
            misses: Vec::new(),
        }),
    });
    record_packages(&db, &store, Some(sel.clone()));
    verify_recorded_package_selection(&db, "x").expect("the package selection still decides");
    let lines = package_selection_lines(&db, "x");
    assert!(lines.iter().any(|l| l.contains("symbol selection: shadow (1 tests across 1 packages)")), "{lines:?}");

    // A miss is shown by name, and the package-selection verdict is unchanged: shadow mode never gates.
    sel.symbol_selection.as_mut().unwrap().shadow_diff.as_mut().unwrap().misses =
        vec!["beta/src/lib.rs::tests::b".to_string()];
    record_packages(&db, &store, Some(sel));
    verify_recorded_package_selection(&db, "x").expect("a shadow miss does not gate");
    let lines = package_selection_lines(&db, "x");
    assert!(lines.iter().any(|l| l == "shadow report miss: beta/src/lib.rs::tests::b"), "{lines:?}");
}
