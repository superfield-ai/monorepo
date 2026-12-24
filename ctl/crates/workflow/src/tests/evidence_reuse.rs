// `ci-per-check-evidence-carry-forward`: the shadow record against real git, a real (dependency-free) cargo
// workspace and the monorepo's real `ci/affected-packages.py --closure`, read from the fixture's trunk. `include!`d
// into the same `mod tests` as `sync.rs`, sharing its helpers. No Docker: the run's result is written by the test,
// and the record is computed the way `run_ci` computes it after a run.
//
// The workspace: `alpha` depends on `beta`; `gamma` stands alone and embeds `docs/guide.md`.

const SHADOW_MANIFEST: &str = "ci:\n  command: 'true'\n  evidence_reuse:\n    mode: shadow\n  profiles:\n    - name: docs\n      when_only: ['**/*.md', 'docs/**']\n      command: 'true'\n";

fn real_selector() -> String {
    let path = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../../ci/affected-packages.py");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (file, text) in files {
        let p = dir.join(file);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

fn reuse_head(dir: &Path) -> String {
    String::from_utf8(
        std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(dir).output().unwrap().stdout,
    )
    .unwrap()
    .trim()
    .to_string()
}

struct ReuseFixture {
    db: Database,
    repo: PathBuf,
    wt: PathBuf,
    store: PathBuf,
}

impl ReuseFixture {
    /// Trunk holds `manifest`, the real selector and the workspace; the branch merged it and changed
    /// `alpha/src/feature.rs`.
    fn new(name: &str, manifest: &str) -> Self {
        let repo = repo_with_worktree(name);
        let selector = real_selector();
        write_files(
            &repo,
            &[
                (".forgectl.yaml", manifest),
                ("ci/affected-packages.py", &selector),
                ("Cargo.toml", "[workspace]\nmembers = [\"alpha\", \"beta\", \"gamma\"]\nresolver = \"2\"\n"),
                (
                    "alpha/Cargo.toml",
                    "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nbeta = { path = \"../beta\" }\n",
                ),
                ("alpha/src/lib.rs", ""),
                ("beta/Cargo.toml", "[package]\nname = \"beta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
                ("beta/src/lib.rs", ""),
                ("gamma/Cargo.toml", "[package]\nname = \"gamma\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
                ("gamma/src/lib.rs", "pub const GUIDE: &str = include_str!(\"../../docs/guide.md\");\n"),
                ("docs/guide.md", "# Guide\n"),
                ("docs/other.md", "# Other\n"),
            ],
        );
        sh(&repo, "git add -A && git commit -qm trunk-files");
        let wt = repo.join("../wt-x");
        sh(&wt, "git merge -q --no-edit main");
        write_files(&wt, &[("alpha/src/feature.rs", "// the feature\n")]);
        sh(&wt, "git add -A && git commit -qm feature");
        let store = repo.join("../proj.plan");
        let mut db = Database::new();
        let mut f = feature("x", "feature/x");
        f.branch_sha = Some(reuse_head(&wt));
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
            store_path: Some(store.clone()),
            project_root: Some(repo.clone()),
            ..Default::default()
        });
        db.save(&store).expect("bootstrap store");
        ReuseFixture { db, repo, wt, store }
    }

    /// The result of a run on the branch head, with these per-check outcomes (package, failed).
    fn result(&self, checks: &[(&str, u32)], at: u64) -> forge_core::plan::results::StepResultFile {
        let sha = reuse_head(&self.wt);
        forge_core::plan::results::StepResultFile {
            format_version: forge_core::plan::results::RESULT_FORMAT_VERSION,
            sha,
            workflow: forge_core::plan::results::WORKFLOW_NAME.to_string(),
            workflow_hash: self.db.config().ci_cost_workflow_hash(),
            image: self.db.effective_ci_image().to_string(),
            step: "ci".to_string(),
            conclusion: if checks.iter().any(|(_, f)| *f > 0) {
                forge_core::StepConclusion::Failure
            } else {
                forge_core::StepConclusion::Success
            },
            tests_collected: 3,
            tests_executed: 3,
            tests_skipped: 0,
            recorded_at: at,
            receipt: None,
            selection: Vec::new(),
            profile: None,
            job_evidence: None,
            sandbox: None,
            prefetch: None,
            package_selection: None,
            trace_id: None,
            speculative_tree: None,
            speculative_entries: Vec::new(),
            per_check: checks
                .iter()
                .map(|(p, failed)| forge_core::CheckOutcome {
                    package: p.to_string(),
                    test_binary: format!("{} (src/lib.rs)", p),
                    passed: 1,
                    failed: *failed,
                    ignored: 0,
                })
                .collect(),
            infrastructure_class: None,
            attempts: Vec::new(),
        }
    }

    /// Record a run on the branch head the way `run_ci` does: the result, then the shadow record against
    /// `source`. Returns the record.
    fn run(&self, source: Option<&str>, checks: &[(&str, u32)], at: u64) -> forge_core::evidence_reuse::ReuseRecord {
        let result = self.result(checks, at);
        forge_core::plan::results::write_step_result(&self.store, &result).expect("write result");
        let section = evidence_reuse::pinned_section(&self.db, "main").expect("trunk sets the mode");
        let wt = self.wt.display().to_string();
        let record = evidence_reuse::shadow_record(
            &self.db,
            &self.store,
            &section,
            evidence_reuse::ShadowRun {
                source: source.map(str::to_string),
                worktree: Some(&wt),
                trunk: "main",
                result: &result,
                run_id: Some("run"),
                queued: false,
                decided: true,
                commands: &["true".to_string()],
            },
        );
        let key = forge_core::plan::results::ResultKey {
            sha: result.sha.clone(),
            workflow: result.workflow.clone(),
            workflow_hash: result.workflow_hash.clone(),
            image: result.image.clone(),
        };
        forge_core::plan::results::write_beside(&self.store, &key, forge_core::evidence_reuse::RECORD_FILE, &record)
            .expect("write record");
        record
    }

    /// Trunk commits `files`; the branch merges trunk cleanly. Returns the merged head.
    fn trunk_moves(&mut self, files: &[(&str, &str)]) -> String {
        write_files(&self.repo, files);
        sh(&self.repo, "git add -A && git commit -qm trunk-moves");
        sh(&self.wt, "git merge -q --no-edit main");
        let head = reuse_head(&self.wt);
        self.db.features.get_mut("x").unwrap().branch_sha = Some(head.clone());
        head
    }
}

const ALL_PASS: &[(&str, u32)] = &[("alpha", 0), ("beta", 0), ("gamma", 0)];

fn decision_of(r: &forge_core::evidence_reuse::ReuseRecord, package: &str) -> (forge_core::evidence_reuse::Decision, String) {
    let d = r.checks.iter().find(|c| c.package == package).unwrap_or_else(|| panic!("{package}: {r:?}"));
    (d.decision, d.reason.clone())
}

#[test]
fn a_trunk_change_to_one_package_carries_the_checks_it_cannot_reach() {
    use forge_core::evidence_reuse::Decision;
    let mut fx = ReuseFixture::new("forge-workflow-reuse-carry", SHADOW_MANIFEST);
    let first = fx.run(None, ALL_PASS, 1_000);
    assert!(first.precondition.as_deref().unwrap().starts_with("no-source:"), "{first:?}");
    assert_eq!(first.fingerprints.unknown, None, "{first:?}");
    for p in ["alpha", "beta", "gamma"] {
        assert!(first.fingerprints.check(p).is_ok(), "{p}: {first:?}");
    }
    assert_eq!(first.fingerprints.packages["alpha"].closure_size, 2, "alpha's closure holds beta");
    let green = reuse_head(&fx.wt);

    fx.trunk_moves(&[("beta/src/lib.rs", "pub fn b() {}\n")]);
    let r = fx.run(Some(&green), ALL_PASS, 2_000);
    assert_eq!(r.precondition, None, "{r:?}");
    assert_eq!(decision_of(&r, "gamma").0, Decision::Reuse);
    assert_eq!(decision_of(&r, "beta"), (Decision::Rerun, "fingerprint changed: dependency closure".into()));
    assert_eq!(decision_of(&r, "alpha").0, Decision::Rerun, "alpha depends on beta");
    assert!(r.compared && r.misses.is_empty() && !r.gates);
    assert_eq!(r.source_sha.as_deref(), Some(green.as_str()));
    // show-feature reads it back for the head.
    let lines = evidence_reuse_lines(&fx.db, "x");
    assert!(lines[0].contains("would reuse 1 of 3 checks"), "{lines:?}");
}

#[test]
fn an_embedded_document_change_reruns_its_reader_and_carries_the_rest() {
    use forge_core::evidence_reuse::Decision;
    let mut fx = ReuseFixture::new("forge-workflow-reuse-doc", SHADOW_MANIFEST);
    fx.run(None, ALL_PASS, 1_000);
    let green = reuse_head(&fx.wt);
    fx.trunk_moves(&[("docs/guide.md", "# Guide, edited\n"), ("docs/other.md", "# Other, edited\n")]);
    let r = fx.run(Some(&green), ALL_PASS, 2_000);
    assert_eq!(r.precondition, None, "{r:?}");
    assert_eq!(decision_of(&r, "gamma"), (Decision::Rerun, "fingerprint changed: read inputs".into()));
    assert_eq!(decision_of(&r, "alpha").0, Decision::Reuse);
    assert_eq!(decision_of(&r, "beta").0, Decision::Reuse);
}

#[test]
fn a_global_input_or_a_commit_of_the_branchs_own_reruns_the_full_set() {
    let mut fx = ReuseFixture::new("forge-workflow-reuse-global", SHADOW_MANIFEST);
    fx.run(None, ALL_PASS, 1_000);
    let green = reuse_head(&fx.wt);
    fx.trunk_moves(&[("Cargo.toml", "[workspace]\nmembers = [\"alpha\", \"beta\", \"gamma\"]\nresolver = \"2\"\n# edited\n")]);
    let r = fx.run(Some(&green), ALL_PASS, 2_000);
    assert!(r.precondition.as_deref().unwrap().starts_with("global-changed:"), "{r:?}");
    assert!(r.checks.iter().all(|c| c.decision == forge_core::evidence_reuse::Decision::Unknown));

    let fx = ReuseFixture::new("forge-workflow-reuse-own", SHADOW_MANIFEST);
    fx.run(None, ALL_PASS, 1_000);
    let green = reuse_head(&fx.wt);
    write_files(&fx.wt, &[("gamma/src/more.rs", "// own\n")]);
    sh(&fx.wt, "git add -A && git commit -qm own");
    let r = fx.run(Some(&green), ALL_PASS, 2_000);
    assert!(r.precondition.as_deref().unwrap().starts_with("span:"), "{r:?}");
    assert!(r.precondition.as_deref().unwrap().contains("is not a merge of trunk"), "{r:?}");
}

#[test]
fn a_reused_check_that_fails_is_a_miss_and_disables_reuse_for_its_package() {
    use forge_core::evidence_reuse::Decision;
    let mut fx = ReuseFixture::new("forge-workflow-reuse-miss", SHADOW_MANIFEST);
    fx.run(None, ALL_PASS, 1_000);
    let green = reuse_head(&fx.wt);
    fx.trunk_moves(&[("beta/src/lib.rs", "pub fn b() {}\n")]);
    let r = fx.run(Some(&green), &[("alpha", 0), ("beta", 0), ("gamma", 1)], 2_000);
    assert_eq!(r.misses.len(), 1, "{r:?}");
    assert_eq!(r.misses[0].package, "gamma");
    // The miss disables gamma's reuse from the next record on, read from the store: the next trunk move
    // would carry gamma from the same green again, and does not.
    fx.trunk_moves(&[("beta/src/lib.rs", "pub fn b2() {}\n")]);
    let next = fx.run(Some(&green), ALL_PASS, 3_000);
    assert_eq!(next.precondition, None, "{next:?}");
    let (d, why) = decision_of(&next, "gamma");
    assert_eq!(d, Decision::Rerun);
    assert!(why.starts_with("reuse disabled: shadow miss on gamma/"), "{why}");
    let (report, mode) = evidence_reuse_report(&fx.db);
    assert_eq!(mode, forge_core::evidence_reuse::ReuseMode::Shadow);
    assert_eq!(report.misses.len(), 1, "{report:?}");
    assert!(!report.meets_the_bar());
}

#[test]
fn only_trunk_turns_the_mode_on() {
    let off = "ci:\n  command: 'true'\n";
    let fx = ReuseFixture::new("forge-workflow-reuse-trunk-only", off);
    // The branch turns shadow mode on for itself.
    write_files(&fx.wt, &[(".forgectl.yaml", SHADOW_MANIFEST)]);
    sh(&fx.wt, "git add -A && git commit -qm enable-myself");
    assert_eq!(evidence_reuse::pinned_section(&fx.db, "main"), None);
    let result = fx.result(ALL_PASS, 1_000);
    let wt = fx.wt.display().to_string();
    let note = evidence_reuse::record_shadow(
        &fx.db,
        evidence_reuse::ShadowRun {
            source: None,
            worktree: Some(&wt),
            trunk: "main",
            result: &result,
            run_id: None,
            queued: false,
            decided: true,
            commands: &[],
        },
    );
    assert_eq!(note, None, "a branch cannot enable reuse for itself");
    assert!(evidence_reuse_lines(&fx.db, "x").is_empty());
}

/// `ci-flake-audit-and-recheck-log`: the seam `record_shadow` calls returns
/// the package of every open flake audit in the plan store, and nothing for a
/// closed one, so `rule::decide` reruns that package's checks.
#[test]
fn the_open_flake_audit_seam_names_the_package_of_every_open_audit() {
    let mut db = Database::new();
    db.add_feature(feature("repair", "feature/repair"));
    assert!(crate::evidence_reuse::open_flake_audits(&db).is_empty());
    let audit = forge_core::flake_audit::open(
        forge_core::flake_audit::OpenRequest {
            id: "gamma-flake".to_string(),
            test: "gamma::tests::flaky".to_string(),
            package: "gamma".to_string(),
            repair_feature: "repair".to_string(),
            opening: forge_core::flake_audit::Opening {
                candidate: None,
                candidate_sha: String::new(),
                outcomes: vec![
                    forge_core::flake_audit::Outcome::Pass,
                    forge_core::flake_audit::Outcome::Fail,
                ],
                trunk_sha: String::new(),
                trunk_outcome: forge_core::flake_audit::Outcome::Pass,
            },
            expires: None,
        },
        &db.features,
        &db.flake_audits,
        now_secs(),
    )
    .unwrap();
    db.flake_audits.insert(audit.id.clone(), audit);
    let audited = crate::evidence_reuse::open_flake_audits(&db);
    assert_eq!(audited.into_iter().collect::<Vec<_>>(), ["gamma".to_string()]);
    db.flake_audits
        .get_mut("gamma-flake")
        .unwrap()
        .retire("gone", now_secs())
        .unwrap();
    assert!(crate::evidence_reuse::open_flake_audits(&db).is_empty());
}
