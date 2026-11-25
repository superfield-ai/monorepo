//! `forgectl flake-audit`: open, grade, recheck, renew, retire, show and list
//! flake audits (`ci-flake-audit-and-recheck-log`).
//!
//! The state machine is `forge_core::flake_audit`; this file reads the
//! evidence files, prints, and hooks the merge. forgectl runs no test here:
//! the grading and recheck runs are `ci/flake-grade.py` in the monorepo,
//! which writes the receipt these commands record. That keeps forgectl's
//! boundary ("it does not read your CI command's output for structure"): a
//! receipt is a declared shape, like the CI report.
//!
//! No subcommand is gated: forgectl gates no plan edit (owner decision,
//! 4 November 2026). `renew` and `retire` still change an assurance
//! commitment — a skip kept past its expiry, or an obligation dropped — and
//! the plan's git history is where that change shows.

use crate::{CommandOutcome, Database};
use clap::Subcommand;
use forge_core::flake_audit::{self, FlakeAudit, OpenRequest, Opening, Outcome, Receipt};

#[derive(Subcommand, Debug)]
pub enum FlakeAuditCommands {
    /// Open an audit on a mixed pass/fail outcome. Refused unless the test
    /// passed on trunk's last admission.
    Open {
        id: String,
        /// `<test executable's crate name>::<libtest name>`, as in ci/skips.tsv.
        #[arg(long)]
        test: String,
        /// The cargo package that holds the test.
        #[arg(long)]
        package: String,
        /// The plan feature that owns the repair.
        #[arg(long)]
        feature: String,
        /// The feature whose candidate saw the mixed outcome; it waits for the grade.
        #[arg(long)]
        candidate: Option<String>,
        #[arg(long, default_value = "")]
        candidate_sha: String,
        /// One outcome the candidate saw: pass, fail or infra. Repeat it.
        #[arg(long = "outcome", required = true)]
        outcomes: Vec<String>,
        /// The test's outcome on trunk's last admission: pass, fail or infra.
        #[arg(long)]
        trunk_outcome: String,
        #[arg(long, default_value = "")]
        trunk_sha: String,
        /// YYYY-MM-DD (UTC). Default: two weeks from today.
        #[arg(long)]
        expires: Option<String>,
    },
    /// Record a grading receipt from ci/flake-grade.py: flaky puts the skip in
    /// force, anything else keeps the test required or lifts the skip.
    Grade {
        id: String,
        #[arg(long)]
        receipt: std::path::PathBuf,
    },
    /// Record a recheck receipt: the test rerun on the logged commits after
    /// the skip lifted. A deterministic failure opens the recovery path.
    Recheck {
        id: String,
        #[arg(long)]
        receipt: std::path::PathBuf,
    },
    /// Keep a skip past its expiry, on a fresh flaky receipt.
    Renew {
        id: String,
        #[arg(long)]
        receipt: std::path::PathBuf,
        #[arg(long)]
        expires: String,
    },
    /// Retire the test: the audit closes and the log closes without reruns.
    Retire {
        id: String,
        #[arg(long)]
        reason: String,
    },
    /// One audit: its state, grades, recheck log and next command.
    Show { id: String },
    /// Every audit, open first.
    List,
}

fn read_receipt(path: &std::path::Path) -> Result<Receipt, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the receipt {}: {e}", path.display()))?;
    Receipt::from_json(&text)
}

fn outcome(text: &str) -> Result<Outcome, String> {
    Outcome::parse(text)
}

fn refuse(why: impl std::fmt::Display) -> CommandOutcome {
    eprintln!("{why}");
    CommandOutcome::refused()
}

pub(crate) fn execute(db: &mut Database, command: FlakeAuditCommands, now: u64) -> CommandOutcome {
    match command {
        FlakeAuditCommands::Open {
            id,
            test,
            package,
            feature,
            candidate,
            candidate_sha,
            outcomes,
            trunk_outcome,
            trunk_sha,
            expires,
        } => {
            let parsed: Result<Vec<Outcome>, String> =
                outcomes.iter().map(|o| outcome(o)).collect();
            let (outcomes, trunk_outcome) = match (parsed, outcome(&trunk_outcome)) {
                (Ok(o), Ok(t)) => (o, t),
                (Err(e), _) | (_, Err(e)) => return refuse(e),
            };
            if let Some(c) = candidate.as_deref() {
                if !db.features.contains_key(c) {
                    return refuse(format!("candidate feature {c} is not in the plan"));
                }
            }
            let request = OpenRequest {
                id,
                test,
                package,
                repair_feature: feature,
                opening: Opening {
                    candidate,
                    candidate_sha,
                    outcomes,
                    trunk_sha,
                    trunk_outcome,
                },
                expires,
            };
            match flake_audit::open(request, &db.features, &db.flake_audits, now) {
                Ok(audit) => {
                    println!(
                        "Opened flake audit {} on {} (repair feature {}, expires {}). The test \
                         stays required until a flaky grade.",
                        audit.id, audit.test, audit.repair_feature, audit.expires
                    );
                    print_next(&audit);
                    db.flake_audits.insert(audit.id.clone(), audit);
                    CommandOutcome::changed()
                }
                Err(why) => refuse(why),
            }
        }
        FlakeAuditCommands::Grade { id, receipt } => {
            let receipt = match read_receipt(&receipt) {
                Ok(r) => r,
                Err(why) => return refuse(why),
            };
            let Some(audit) = db.flake_audits.get_mut(&id) else {
                return refuse(format!("no flake audit {id}"));
            };
            match audit.record_grade(receipt, now) {
                Ok(said) => {
                    println!("{id}: {said}");
                    print_next(audit);
                    CommandOutcome::changed()
                }
                Err(why) => refuse(why),
            }
        }
        FlakeAuditCommands::Recheck { id, receipt } => {
            let receipt = match read_receipt(&receipt) {
                Ok(r) => r,
                Err(why) => return refuse(why),
            };
            let Some(audit) = db.flake_audits.get_mut(&id) else {
                return refuse(format!("no flake audit {id}"));
            };
            let escaped = match audit.record_recheck(&receipt, now) {
                Ok(e) => e,
                Err(why) => return refuse(why),
            };
            for r in &audit.rechecks {
                println!(
                    "{id}: {} {} ({})",
                    r.commit,
                    r.finding.as_str(),
                    r.tally.describe()
                );
            }
            let owed = audit.recheck_owed();
            if !owed.is_empty() {
                println!("{id}: {} logged commit(s) still owed a recheck", owed.len());
                print_next(audit);
                return CommandOutcome::changed();
            }
            if escaped.is_empty() {
                println!("{id}: every logged commit rechecked; the audit is closed");
                return CommandOutcome::changed();
            }
            let snapshot = audit.clone();
            let recovery = flake_audit::recovery_feature(&snapshot, &escaped);
            let rid = recovery.id.clone();
            if !db.features.contains_key(&rid) {
                db.add_feature(recovery);
            }
            if let Some(a) = db.flake_audits.get_mut(&id) {
                a.recovery_feature = Some(rid.clone());
            }
            println!(
                "{id}: ESCAPED REGRESSION on {}: recovery feature {rid} is in the plan. Hold \
                 promotion in package {} until it lands.",
                escaped.join(", "),
                snapshot.package
            );
            CommandOutcome::changed()
        }
        FlakeAuditCommands::Renew {
            id,
            receipt,
            expires,
        } => {
            let receipt = match read_receipt(&receipt) {
                Ok(r) => r,
                Err(why) => return refuse(why),
            };
            let Some(audit) = db.flake_audits.get_mut(&id) else {
                return refuse(format!("no flake audit {id}"));
            };
            match audit.renew(receipt, &expires, now) {
                Ok(said) => {
                    println!("{id}: {said}");
                    CommandOutcome::changed()
                }
                Err(why) => refuse(why),
            }
        }
        FlakeAuditCommands::Retire { id, reason } => {
            let Some(audit) = db.flake_audits.get_mut(&id) else {
                return refuse(format!("no flake audit {id}"));
            };
            match audit.retire(&reason, now) {
                Ok(said) => {
                    println!("{id}: {said}");
                    CommandOutcome::changed()
                }
                Err(why) => refuse(why),
            }
        }
        FlakeAuditCommands::Show { id } => match db.flake_audits.get(&id) {
            Some(audit) => {
                show(audit, now);
                CommandOutcome::ok()
            }
            None => refuse(format!("no flake audit {id}")),
        },
        FlakeAuditCommands::List => {
            let mut all: Vec<&FlakeAudit> = db.flake_audits.values().collect();
            all.sort_by_key(|a| (!a.is_open(), a.id.clone()));
            if all.is_empty() {
                println!("No flake audits.");
            }
            for a in all {
                if a.is_open() {
                    println!("{}", a.banner_line(now));
                } else {
                    println!(
                        "flake audit {}: {} [closed: {}]",
                        a.id,
                        a.test,
                        a.closed.map(|c| c.as_str()).unwrap_or("?")
                    );
                }
            }
            CommandOutcome::ok()
        }
    }
}

fn show(a: &FlakeAudit, now: u64) {
    println!("{}", a.banner_line(now));
    println!("  package: {}", a.package);
    println!(
        "  opened {} on {} (trunk {}{})",
        flake_audit::date_of(a.opened_at),
        a.opening
            .outcomes
            .iter()
            .map(|o| o.as_str())
            .collect::<Vec<_>>()
            .join(","),
        a.opening.trunk_outcome.as_str(),
        if a.opening.trunk_sha.is_empty() {
            String::new()
        } else {
            format!(" at {}", a.opening.trunk_sha)
        }
    );
    if let Some(c) = &a.opening.candidate {
        println!("  candidate: {c} {}", a.opening.candidate_sha);
    }
    for g in &a.grades {
        println!(
            "  grade {} at {}: candidate {}; trunk {}; {} runs, repeats {}: {}",
            g.verdict.as_str(),
            flake_audit::date_of(g.at),
            g.candidate.describe(),
            g.trunk.describe(),
            g.receipt.runs.len(),
            g.receipt.repeats,
            g.reason
        );
    }
    for e in &a.recheck_log {
        println!(
            "  logged: {} by {}{} ({})",
            e.commit,
            e.feature,
            e.ci_run
                .as_deref()
                .map(|r| format!(" run {r}"))
                .unwrap_or_default(),
            e.selection
        );
    }
    if let Some(l) = &a.lifted {
        println!(
            "  skip lifted at {} by {}",
            flake_audit::date_of(l.at),
            l.by
        );
    }
    for r in &a.rechecks {
        println!(
            "  recheck {}: {} ({})",
            r.commit,
            r.finding.as_str(),
            r.tally.describe()
        );
    }
    if let Some(c) = a.closed {
        println!("  closed: {} ({})", c.as_str(), a.closed_note);
    }
    if let Some(r) = &a.recovery_feature {
        println!("  recovery feature: {r}");
    }
    print_next(a);
}

/// The command that moves the audit on, printed after every change.
fn print_next(a: &FlakeAudit) {
    let grade_cmd = |trees: &str, repeats: u32, out: &str| {
        format!(
            "python3 ci/flake-grade.py --test {} --package {} --repeats {repeats} {trees} --out {out}",
            a.test, a.package
        )
    };
    match a.state {
        flake_audit::State::Grading => {
            let candidate = if a.opening.candidate_sha.is_empty() {
                "<candidate sha>"
            } else {
                &a.opening.candidate_sha
            };
            let trunk = if a.opening.trunk_sha.is_empty() {
                "<trunk sha>"
            } else {
                &a.opening.trunk_sha
            };
            println!("  next: grade it on unchanged code, alone and in its suite, on both trees:");
            println!(
                "    {}",
                grade_cmd(
                    &format!("--tree candidate={candidate} --tree trunk={trunk}"),
                    10,
                    "grade.json"
                )
            );
            println!(
                "    forgectl flake-audit grade {} --receipt grade.json",
                a.id
            );
        }
        flake_audit::State::Skipped => println!(
            "  next: the skip holds until {} merges (or a non-flaky regrade); expires {}",
            a.repair_feature, a.expires
        ),
        flake_audit::State::Rechecking => {
            let trees: Vec<String> = a
                .recheck_owed()
                .iter()
                .map(|c| format!("--tree {c}={c}"))
                .collect();
            println!("  next: rerun the test on every logged commit, with amplified repetition:");
            println!("    {}", grade_cmd(&trees.join(" "), 20, "recheck.json"));
            println!(
                "    forgectl flake-audit recheck {} --receipt recheck.json",
                a.id
            );
        }
        flake_audit::State::Closed => {}
    }
}

/// What the merge hook needs from the admission, read before the merge
/// lands (the recorded CI result is keyed by the branch head).
pub(crate) struct Admission {
    selection: Option<forge_core::package_selection::PackageSelection>,
    ci_run: Option<String>,
}

impl Admission {
    pub(crate) fn of(db: &Database, id: &str) -> Admission {
        Admission {
            selection: forge_workflow::recorded_package_selection(db, id),
            ci_run: db.features.get(id).and_then(|f| f.ci_run_id.clone()),
        }
    }

    /// The admission `adopt-merged` records. Nothing re-verified the branch
    /// the way `merge-feature` does, so the recorded result counts only when
    /// it is for `tip`, the local branch tip whose tree is the adopted tree.
    /// Otherwise (`None`, or another head) no selection is recorded, which
    /// reads as every package.
    pub(crate) fn adopted(db: &Database, id: &str, tip: Option<&str>) -> Admission {
        let recorded = db.features.get(id).and_then(|f| f.branch_sha.as_deref());
        if tip.is_some() && tip == recorded {
            Admission::of(db, id)
        } else {
            Admission {
                selection: None,
                ci_run: None,
            }
        }
    }
}

/// After `id` merged at `commit`: append the admission to the recheck log of
/// every audit whose skip is in force and whose package the admission's
/// selection reached (step 4), and lift the skip of every audit `id`
/// repairs (step 6). Returns the lines to print.
pub(crate) fn after_merge(
    db: &mut Database,
    id: &str,
    commit: &str,
    admission: &Admission,
    now: u64,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut ids: Vec<String> = db.flake_audits.keys().cloned().collect();
    ids.sort();
    for audit_id in ids {
        let Some(a) = db.flake_audits.get_mut(&audit_id) else {
            continue;
        };
        if a.log_admission(
            id,
            commit,
            admission.ci_run.clone(),
            admission.selection.as_ref(),
            now,
        ) {
            lines.push(format!(
                "flake audit {audit_id}: logged {commit} for a recheck ({} skipped while this \
                 admission's selection reached {}; recheck log {})",
                a.test,
                a.package,
                a.recheck_log.len()
            ));
        }
        if a.repair_feature == id {
            if let Some(said) = a.repair_merged(now) {
                lines.push(format!("flake audit {audit_id}: {said}"));
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    //! The merge hook: the recheck-log predicate applied to a real merge's
    //! admission record, and the repair lifting the skip.
    use super::*;
    use forge_core::flake_audit::{Run, State};
    use forge_core::package_selection::PackageSelection;

    const NOW: u64 = 1_793_145_600;

    fn db_with_skipped_audit() -> Database {
        let mut db = Database::new();
        for id in ["repair", "a", "b", "c"] {
            let mut f = forge_core::Feature::archived_stub(id, 0);
            f.archived_at = None;
            f.status = forge_core::FeatureStatus::InProgress;
            db.add_feature(f);
        }
        let mut audit = flake_audit::open(
            OpenRequest {
                id: "lock".to_string(),
                test: "binary::lock::t".to_string(),
                package: "forgectl".to_string(),
                repair_feature: "repair".to_string(),
                opening: Opening {
                    candidate: None,
                    candidate_sha: String::new(),
                    outcomes: vec![Outcome::Pass, Outcome::Fail],
                    trunk_sha: String::new(),
                    trunk_outcome: Outcome::Pass,
                },
                expires: None,
            },
            &db.features,
            &db.flake_audits,
            NOW,
        )
        .unwrap();
        let run = |outcome| Run {
            tree: "trunk".to_string(),
            sha: String::new(),
            mode: "alone".to_string(),
            iteration: 1,
            outcome,
            duration_ms: 0,
            seed: None,
            resources: Default::default(),
        };
        audit
            .record_grade(
                Receipt {
                    test: "binary::lock::t".to_string(),
                    package: "forgectl".to_string(),
                    repeats: 2,
                    trees: Default::default(),
                    environment: Default::default(),
                    runs: vec![run(Outcome::Pass), run(Outcome::Fail)],
                },
                NOW,
            )
            .unwrap();
        db.flake_audits.insert("lock".to_string(), audit);
        db
    }

    fn admission(selected: Option<&[&str]>) -> Admission {
        Admission {
            selection: selected.map(|s| PackageSelection {
                mode: "scoped".to_string(),
                selected: s
                    .iter()
                    .map(|p| (p.to_string(), "changed".to_string()))
                    .collect(),
                ..PackageSelection::default()
            }),
            ci_run: Some("run-7".to_string()),
        }
    }

    #[test]
    fn an_adoption_reads_the_recorded_selection_only_for_the_adopted_tip() {
        use forge_core::plan::results::{
            write_step_result, StepResultFile, RESULT_FORMAT_VERSION, WORKFLOW_NAME,
        };
        let root =
            std::env::temp_dir().join(format!("forgectl-adopted-admission-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let store = root.join("proj.plan");
        Database::new().save(&store).unwrap();
        let mut db = db_with_skipped_audit();
        let mut config = db.config().clone();
        config.store_path = Some(store.clone());
        db.set_config(config);
        let f = db.features.get_mut("a").unwrap();
        f.branch_sha = Some("tip".to_string());
        f.ci_run_id = Some("run-7".to_string());
        write_step_result(
            &store,
            &StepResultFile {
                format_version: RESULT_FORMAT_VERSION,
                sha: "tip".to_string(),
                workflow: WORKFLOW_NAME.to_string(),
                workflow_hash: db.config().ci_cost_workflow_hash(),
                image: db.effective_ci_image().to_string(),
                step: "ci".to_string(),
                conclusion: forge_core::StepConclusion::Success,
                tests_collected: 1,
                tests_executed: 1,
                tests_skipped: 0,
                recorded_at: NOW,
                receipt: None,
                selection: Vec::new(),
                profile: None,
                job_evidence: None,
                sandbox: None,
                prefetch: None,
                package_selection: admission(Some(&["melt"])).selection,
                trace_id: None,
                speculative_tree: None,
                speculative_entries: Vec::new(),
                per_check: Vec::new(),
                infrastructure_class: None,
                attempts: Vec::new(),
            },
        )
        .unwrap();

        // The recorded run tested the adopted tip and never reached forgectl.
        let same = Admission::adopted(&db, "a", Some("tip"));
        assert_eq!(same.ci_run.as_deref(), Some("run-7"));
        assert!(after_merge(&mut db, "a", "aaa", &same, NOW).is_empty());
        // A moved or deleted branch: that record says nothing about it.
        for (commit, tip) in [("bbb", Some("newer")), ("ccc", None)] {
            let other = Admission::adopted(&db, "a", tip);
            assert_eq!(other.ci_run, None);
            assert_eq!(after_merge(&mut db, "a", commit, &other, NOW).len(), 1);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_merge_whose_selection_reached_the_package_is_logged_and_the_repair_lifts_the_skip() {
        let mut db = db_with_skipped_audit();
        let lines = after_merge(&mut db, "a", "aaa", &admission(Some(&["forgectl"])), NOW);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("logged aaa"), "{lines:?}");
        assert!(after_merge(&mut db, "b", "bbb", &admission(Some(&["melt"])), NOW).is_empty());
        after_merge(&mut db, "c", "ccc", &admission(None), NOW);
        let log: Vec<&str> = db.flake_audits["lock"]
            .recheck_log
            .iter()
            .map(|e| e.commit.as_str())
            .collect();
        assert_eq!(log, ["aaa", "ccc"]);
        assert_eq!(
            db.flake_audits["lock"].recheck_log[0].ci_run.as_deref(),
            Some("run-7")
        );

        let lines = after_merge(
            &mut db,
            "repair",
            "rrr",
            &admission(Some(&["forgectl"])),
            NOW,
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("2 logged commit(s) need a recheck")),
            "{lines:?}"
        );
        assert_eq!(db.flake_audits["lock"].state, State::Rechecking);
        assert_eq!(
            db.flake_audits["lock"].recheck_log.len(),
            2,
            "the repair ran the test"
        );
    }
}
