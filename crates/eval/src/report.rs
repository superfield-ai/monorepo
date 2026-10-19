//! The report: distributions, failures and cost per arm, as markdown, plus a
//! canonical copy of the raw data.
//!
//! Deterministic by construction. Arms, tasks, runs and causes are sorted. All
//! numbers are integers, so no float formatting varies. There are no
//! timestamps and no hash-map iteration. The same input yields the same bytes.

use crate::manifest::Manifest;
use crate::metrics::{extract, Distribution, Measured};
use crate::record::{Outcome, RawRecord};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

/// The raw data, sorted by (arm, task, run), one canonical JSON line each.
pub fn raw_copy(records: &[RawRecord]) -> String {
    let mut sorted: Vec<&RawRecord> = records.iter().collect();
    sorted.sort_by_key(|r| r.key());
    let mut out = String::new();
    for r in sorted {
        out.push_str(&r.to_line());
        out.push('\n');
    }
    out
}

fn show(v: Option<u64>) -> String {
    v.map_or_else(|| "unknown".to_string(), |v| v.to_string())
}

/// Micro-USD as dollars with six decimals, integer arithmetic only.
fn usd(micro: u64) -> String {
    format!("{}.{:06}", micro / 1_000_000, micro % 1_000_000)
}

fn dist_row(out: &mut String, name: &str, d: &Distribution) {
    let _ = writeln!(
        out,
        "| {name} | {} | {} | {} | {} | {} | {} |",
        d.count,
        d.unknown,
        show(d.min),
        show(d.median),
        show(d.p90),
        show(d.max)
    );
}

/// Render the report. Refuses records that repeat a key or fall outside the
/// manifest, because a report over them would be wrong.
pub fn render(manifest: &Manifest, records: &[RawRecord]) -> Result<String, String> {
    let planned: BTreeSet<_> = manifest.plan().into_iter().collect();
    let mut seen = BTreeSet::new();
    for r in records {
        if !planned.contains(&r.key()) {
            return Err(format!(
                "record for arm {:?} task {:?} run {} is not in the manifest",
                r.arm, r.task, r.run
            ));
        }
        if !seen.insert(r.key()) {
            return Err(format!(
                "arm {:?} task {:?} run {} appears twice",
                r.arm, r.task, r.run
            ));
        }
    }
    let mut out = String::new();
    let _ = writeln!(out, "# Matched corpus evaluation: {}", manifest.name);
    let _ = writeln!(out);
    let _ = writeln!(out, "- manifest schema: {}", manifest.schema_version);
    let _ = writeln!(out, "- runs per arm per task: {}", manifest.runs_per_arm);
    let _ = writeln!(out, "- tasks: {}", manifest.tasks.len());
    let mut tasks: Vec<_> = manifest.tasks.iter().collect();
    tasks.sort_by(|a, b| a.id.cmp(&b.id));
    for t in tasks {
        let _ = writeln!(out, "  - {} at {}", t.id, t.snapshot);
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Distributions use the known values only. Unknown means not measured and is never counted as zero."
    );

    let mut arms: Vec<_> = manifest.arms.iter().collect();
    arms.sort_by(|a, b| a.id.cmp(&b.id));
    for arm in arms {
        let mut recs: Vec<&RawRecord> = records.iter().filter(|r| r.arm == arm.id).collect();
        recs.sort_by_key(|r| r.key());
        let expected = manifest.tasks.len() * manifest.runs_per_arm as usize;
        let _ = writeln!(out);
        let _ = writeln!(out, "## Arm {}", arm.id);
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "- model: {}\n- budget: {} tokens, {} USD\n- hardware: {}",
            arm.model,
            arm.budget.tokens,
            usd(arm.budget.cost_micro_usd),
            arm.hardware_label
        );
        let _ = writeln!(out, "- runs recorded: {} of {}", recs.len(), expected);
        let count = |o: Outcome| recs.iter().filter(|r| r.observation.outcome == o).count();
        let _ = writeln!(
            out,
            "- outcomes: merged {}, failed {}, parked {}",
            count(Outcome::Merged),
            count(Outcome::Failed),
            count(Outcome::Parked)
        );

        let metrics: Vec<_> = recs.iter().map(|r| extract(r)).collect();
        let col = |f: fn(&crate::metrics::Metrics) -> &Measured<u64>| -> Distribution {
            let v: Vec<Measured<u64>> = metrics.iter().map(|m| f(m).clone()).collect();
            Distribution::of(&v)
        };
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| metric | known | unknown | min | median | p90 | max |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|");
        dist_row(
            &mut out,
            "coordination calls",
            &col(|m| &m.coordination_calls),
        );
        dist_row(&mut out, "tokens", &col(|m| &m.tokens));
        dist_row(
            &mut out,
            "duplicate work (attempts)",
            &col(|m| &m.duplicate_work),
        );
        dist_row(&mut out, "spin (secs)", &col(|m| &m.spin_secs));
        dist_row(
            &mut out,
            "time to merge (secs)",
            &col(|m| &m.time_to_merge_secs),
        );

        // Cost: the sum of known costs, with the unknown count beside it.
        let costs: Vec<u64> = metrics
            .iter()
            .filter_map(|m| m.cost_micro_usd.known().copied())
            .collect();
        let cost_unknown = metrics.len() - costs.len();
        let _ = writeln!(out);
        if costs.is_empty() {
            let _ = writeln!(
                out,
                "- cost: unknown ({cost_unknown} runs without a reported cost)"
            );
        } else {
            let total: u64 = costs.iter().sum();
            let _ = writeln!(
                out,
                "- cost: {} USD over {} runs with a reported cost, {} runs unknown",
                usd(total),
                costs.len(),
                cost_unknown
            );
        }

        // Correctness.
        let known: Vec<bool> = metrics
            .iter()
            .filter_map(|m| m.correct.known().copied())
            .collect();
        let right = known.iter().filter(|c| **c).count();
        let _ = writeln!(
            out,
            "- correct: {} of {} verified, {} unknown",
            right,
            known.len(),
            metrics.len() - known.len()
        );

        if arm.kind == crate::manifest::ArmKind::Coding {
            coding_lines(&mut out, &recs);
        }

        // Parked causes.
        let mut causes: BTreeMap<String, usize> = BTreeMap::new();
        let mut cause_unknown = 0usize;
        for m in &metrics {
            match &m.parked_causes {
                Measured::Known(c) => {
                    for cause in c {
                        *causes.entry(cause.clone()).or_default() += 1;
                    }
                }
                Measured::Unknown => cause_unknown += 1,
            }
        }
        let list = if causes.is_empty() {
            "none".to_string()
        } else {
            causes
                .iter()
                .map(|(k, v)| format!("{k} {v}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            out,
            "- parked causes: {list} ({cause_unknown} runs unknown)"
        );

        // Failures.
        let _ = writeln!(out);
        let _ = writeln!(out, "### Failures");
        let _ = writeln!(out);
        let failures: Vec<&&RawRecord> = recs
            .iter()
            .filter(|r| r.observation.outcome != Outcome::Merged)
            .collect();
        if failures.is_empty() {
            let _ = writeln!(out, "none");
        }
        for r in failures {
            let note = r.observation.note.as_deref().unwrap_or("");
            let _ = writeln!(
                out,
                "- {} run {}: {}{}",
                r.task,
                r.run,
                r.observation.outcome.as_str(),
                if note.is_empty() {
                    String::new()
                } else {
                    format!(" ({note})")
                }
            );
        }
    }
    Ok(out)
}

/// The coding measurements of one arm, unknowns counted beside each. The
/// release decision over them is `forge_eval::coding`'s, not this report's.
fn coding_lines(out: &mut String, recs: &[&RawRecord]) {
    let obs: Vec<Option<&crate::record::CodingObservation>> =
        recs.iter().map(|r| r.observation.coding.as_ref()).collect();
    let yes = |f: fn(&crate::record::CodingObservation) -> Option<bool>| {
        let known: Vec<bool> = obs.iter().filter_map(|o| o.and_then(f)).collect();
        format!(
            "{} of {} known, {} unknown",
            known.iter().filter(|v| **v).count(),
            known.len(),
            obs.len() - known.len()
        )
    };
    let dist = |f: fn(&crate::record::CodingObservation) -> Option<u64>| {
        let v: Vec<Measured<u64>> = obs
            .iter()
            .map(|o| Measured::from_option(o.and_then(f)))
            .collect();
        Distribution::of(&v)
    };
    let _ = writeln!(
        out,
        "- coding: independently checked correct {}",
        yes(crate::coding::verified_correct)
    );
    let _ = writeln!(out, "- coding: continuity {}", yes(|o| o.continuity_ok));
    let _ = writeln!(out, "- coding: retrieval {}", yes(|o| o.retrieval_hit));
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| coding metric | known | unknown | min | median | p90 | max |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|---|---|");
    dist_row(out, "repeated errors", &dist(|o| o.repeated_errors));
    dist_row(
        out,
        "cross-package regressions",
        &dist(|o| o.cross_package_regressions),
    );
    dist_row(
        out,
        "cross-branch regressions",
        &dist(|o| o.cross_branch_regressions),
    );
    dist_row(out, "recovery (secs)", &dist(|o| o.recovery_secs));
    dist_row(out, "human minutes", &dist(|o| o.human_minutes));
    let _ = writeln!(out);
}

/// Write `report.md` and `raw.jsonl` into `out_dir`.
pub fn write_report(
    manifest: &Manifest,
    records: &[RawRecord],
    out_dir: &Path,
) -> Result<(), String> {
    let md = render(manifest, records)?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    std::fs::write(out_dir.join("report.md"), md).map_err(|e| e.to_string())?;
    std::fs::write(out_dir.join("raw.jsonl"), raw_copy(records)).map_err(|e| e.to_string())?;
    Ok(())
}
