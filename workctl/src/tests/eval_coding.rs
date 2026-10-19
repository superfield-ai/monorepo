    // `ctx-continuation-qualification`: the real coding arm executor drives
    // one harness command natively, with a plain handoff and with contextctl
    // across a destroyed workspace, through the shared runner, and the gate
    // judges the results with an independent check.

    const QUAL_HARNESS: &str = r#"#!/bin/sh
f="$QUAL_WORKSPACE/lib.rs"
case "$QUAL_PHASE" in
start)
  echo "// step one: split the tax helper" >> "$f"
  if [ -n "$QUAL_HANDOFF" ]; then echo "redo: split the tax helper" > "$QUAL_HANDOFF"; fi
  exit 0 ;;
resume)
  rep=0
  if ! grep -q "step one" "$f"; then
    if [ -n "$QUAL_HANDOFF" ] && [ -f "$QUAL_HANDOFF" ]; then
      echo "// step one: split the tax helper" >> "$f"; rep=1
    else
      [ -n "$QUAL_SILENT" ] || printf '{"harness":"stub-1","model":"m","repeated_errors":1,"tokens":50,"cost_micro_usd":150,"human_minutes":0}' > "$QUAL_REPORT"
      exit 1
    fi
  fi
  hit=false
  if [ -n "$QUAL_CONTINUATION" ] && grep -q "interrupted" "$QUAL_CONTINUATION"; then hit=true; fi
  echo "// step two: done" >> "$f"
  [ -n "$QUAL_SILENT" ] || printf '{"harness":"stub-1","model":"m","repeated_errors":%s,"retrieval_hit":%s,"tokens":100,"cost_micro_usd":300,"human_minutes":0}' $rep $hit > "$QUAL_REPORT"
  exit 0 ;;
esac
exit 2
"#;

    const QUAL_CHECK: &str = r#"#!/bin/sh
printf '{"cross_package_regressions":0,"cross_branch_regressions":0,"authority_violation":false}' > "$QUAL_CHECK_REPORT"
grep -q "step one" "$QUAL_WORKSPACE/lib.rs" && grep -q "step two" "$QUAL_WORKSPACE/lib.rs"
"#;

    fn qual_script(dir: &Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().to_string()
    }

    fn qual_prereg(snapshot: &str) -> forge_eval::coding::CodingPreregistration {
        use forge_eval::coding::*;
        let arm = |id: &str, role: &str| {
            format!(
                r#"{{"id":"{id}","kind":"coding","model":"m","budget":{{"tokens":100000,"cost_micro_usd":100000}},"hardware_label":"host","harness":"stub-1","coding_role":"{role}","tasks":[{{"id":"split-tax","snapshot":"{snapshot}"}}]}}"#
            )
        };
        let manifest = forge_eval::Manifest::load(&format!(
            r#"{{"schema_version":1,"name":"stub","runs_per_arm":5,"tasks":[{{"id":"split-tax","snapshot":"{snapshot}"}}],"arms":[{},{},{}]}}"#,
            arm("native", "native"),
            arm("handoff", "handoff"),
            arm("contextctl", "contextctl")
        ))
        .unwrap();
        let case = |id: &str, family| RequiredCase {
            id: id.into(),
            family,
            description: id.into(),
        };
        CodingPreregistration {
            schema_version: CODING_PREREG_VERSION,
            name: "stub harness".into(),
            registered_at: 1,
            manifest,
            workload: CodingWorkload {
                version: "stub-1".into(),
                source_cutoff: 0,
                tasks: vec![CodingTask {
                    id: "split-tax".into(),
                    opened_at: 1,
                    packages: vec!["lib".into()],
                    branch: "main".into(),
                    small: true,
                }],
            },
            sample_size: 5,
            margins: CodingMargins {
                min_correct_gain_over_native_permille: 100,
                min_correct_gain_over_handoff_permille: 0,
                min_continuity_gain_over_handoff_permille: 500,
                min_retrieval_gain_over_native_permille: 0,
                max_repeated_errors_increase: 0,
                max_cross_scope_regressions: 0,
                max_correctness_regressions: 0,
                max_authority_regressions: 0,
                max_cost_increase_micro_usd_per_run: 1_000,
                max_recovery_secs_increase_per_run: 60,
            },
            budget: EffortBudget {
                model_tokens: 10_000,
                cost_micro_usd: 10_000,
                human_minutes: 0,
            },
            deployments: vec![Deployment {
                profile: DeploymentProfile::Protected,
                label: "protected".into(),
                separate_identity: true,
                limits: vec!["stub".into()],
            }],
            claims: [forge_eval::support::ClaimKind::Continuity].into_iter().collect(),
            required_cases: vec![
                case("s", MatrixFamily::Storage),
                case("c", MatrixFamily::Continuation),
                case("f", MatrixFamily::Freshness),
                case("w", MatrixFamily::Workflow),
                case("a", MatrixFamily::Authority),
                case("x", MatrixFamily::Semantics),
            ],
        }
    }

    /// Origin repo, preregistration and arm config inside `dir`.
    fn qual_setup(dir: &Path, harness: &str) -> (forge_eval::coding::CodingPreregistration, PathBuf, PathBuf) {
        let origin = dir.join("origin");
        committed_repo(&origin);
        let snapshot = git_in(&origin, &["rev-parse", "HEAD"]);
        let prereg = qual_prereg(&snapshot);
        let prereg_path = dir.join("prereg.json");
        std::fs::write(&prereg_path, serde_json::to_string(&prereg).unwrap()).unwrap();
        let cfg = serde_json::json!({
            "preregistration": prereg_path,
            "origin": origin,
            "scratch": dir.join("runs"),
            "harness": [qual_script(dir, "harness.sh", harness)],
            "check": [qual_script(dir, "check.sh", QUAL_CHECK)],
            "checker": "oracle",
            "generator": "stub-harness",
        });
        let cfg_path = dir.join("coding.json");
        std::fs::write(&cfg_path, cfg.to_string()).unwrap();
        (prereg, prereg_path, cfg_path)
    }

    fn qual_run(prereg: &forge_eval::coding::CodingPreregistration, cfg: &Path, results: &Path) {
        let exec = crate::eval_cmd::coding_executor(cfg, &prereg.manifest).unwrap();
        let router = forge_eval::KindRouter {
            fake: forge_eval::FakeExecutor::new(),
            external: None,
            coding: Some(Box::new(exec)),
        };
        let s = forge_eval::run_all(&prereg.manifest, &router, results, &forge_eval::RunOptions::default())
            .unwrap();
        assert_eq!(s.executed, 15);
    }

    #[test]
    fn coding_arms_run_one_harness_across_a_destroyed_workspace_and_only_contextctl_keeps_the_work() {
        let store = TempStore::new("eval-coding-arms");
        let (prereg, prereg_path, cfg) = qual_setup(store.dir(), QUAL_HARNESS);
        let results = store.dir().join("results.jsonl");
        qual_run(&prereg, &cfg, &results);
        let recs = forge_eval::runner::read_results(&results, false).unwrap();
        let e = forge_eval::coding::evaluate(&prereg, &recs, &[]).unwrap();

        // contextctl restores the interrupted work and hands the tail over.
        assert_eq!((e.contextctl.continuity.yes, e.contextctl.continuity.known), (5, 5));
        assert_eq!(e.contextctl.correct.yes, 5);
        assert_eq!(e.contextctl.retrieval.yes, 5);
        assert_eq!(e.contextctl.repeated_errors.sum, 0);
        // The handoff note survives, the bytes do not: the work is redone.
        assert_eq!((e.handoff.continuity.yes, e.handoff.continuity.known), (0, 5));
        assert_eq!(e.handoff.correct.yes, 5);
        assert_eq!(e.handoff.repeated_errors.sum, 5);
        // Native loses everything and cannot finish.
        assert_eq!(e.native.continuity.yes, 0);
        assert_eq!((e.native.incomplete, e.native.correct.yes), (5, 0));
        assert!(e.contextctl.confounded.is_empty());
        assert_eq!(
            e.claims[&forge_eval::support::ClaimKind::Continuity],
            forge_eval::support::ClaimStatus::Supported
        );
        // No matrix evidence ran here, so no readiness claim.
        match &e.readiness {
            forge_eval::support::Readiness::Forbidden(r) => {
                assert!(r.iter().any(|r| r.contains("matrix Storage has no passing evidence")), "{r:?}")
            }
            other => panic!("readiness must be forbidden without matrix evidence: {other:?}"),
        }
        // The handoff note was never inside a workspace.
        let run1 = store.dir().join("runs/handoff/split-tax/run-1");
        assert!(run1.join("handoff.md").exists());
        assert!(!store.dir().join("runs/native/split-tax/run-1/handoff.md").exists());

        let out = store.dir().join("out");
        let permitted = crate::eval_cmd::qualify(&prereg_path, &results, None, &out).unwrap();
        assert!(!permitted);
        let md = std::fs::read_to_string(out.join("qualification.md")).unwrap();
        assert!(md.contains("## Release decision"));
        assert!(md.contains("- Continuity: supported"));
    }

    #[test]
    fn a_harness_that_does_not_report_what_ran_is_a_confounder() {
        let store = TempStore::new("eval-coding-silent");
        let silent = QUAL_HARNESS.replacen("#!/bin/sh\n", "#!/bin/sh\nQUAL_SILENT=1\n", 1);
        let (prereg, _, cfg) = qual_setup(store.dir(), &silent);
        let results = store.dir().join("results.jsonl");
        qual_run(&prereg, &cfg, &results);
        let recs = forge_eval::runner::read_results(&results, false).unwrap();
        let e = forge_eval::coding::evaluate(&prereg, &recs, &[]).unwrap();
        assert_eq!(e.contextctl.confounded.len(), 5);
        assert!(e.contextctl.confounded[0].contains("unreported"));
        assert_eq!(e.contextctl.model_tokens.unknown, 5, "unreported tokens stay unknown");
    }

    #[test]
    fn a_coding_run_refuses_a_manifest_other_than_the_registered_one() {
        let store = TempStore::new("eval-coding-mismatch");
        let (prereg, _, cfg) = qual_setup(store.dir(), QUAL_HARNESS);
        let mut other = prereg.manifest.clone();
        other.runs_per_arm = 6;
        let err = crate::eval_cmd::coding_executor(&cfg, &other).err().unwrap();
        assert!(err.contains("not the one the coding preregistration fixed"), "{err}");
    }
