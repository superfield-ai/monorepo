use crate::*;
use serde_json::{json, Map, Value};
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum DashboardView {
    Overview,
    History,
    Ci,
    Feature,
}

const DAY: u64 = 24 * 60 * 60;

fn preview(text: &str) -> String {
    let mut chars = text.lines().next().unwrap_or_default().chars();
    let head: String = chars.by_ref().take(240).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn ci_fields(f: &Feature) -> Value {
    json!({
        "branch_name": f.branch_name,
        "branch_sha": f.branch_sha,
        "branch_behind": f.branch_behind,
        "ci_checks_green": f.ci_checks_green,
        "ci_head_sha": f.ci_head_sha,
        "draft": f.draft,
        "mergeable": f.mergeable,
    })
}

fn feature_row(db: &Database, f: &Feature, now: u64) -> Value {
    let mut row = ci_fields(f);
    let fields = row.as_object_mut().expect("CI fields form an object");
    let state = claim_state(f, now);
    let mut detail_revision = DefaultHasher::new();
    f.problem.hash(&mut detail_revision);
    f.acceptance_criteria.hash(&mut detail_revision);
    f.test_plan.hash(&mut detail_revision);
    f.agent_handoff.hash(&mut detail_revision);
    f.expected_touchpoints.hash(&mut detail_revision);
    fields.extend(
        json!({
            "status": f.status,
            "risk": f.risk,
            "kind": f.kind,
            "problem": preview(&f.problem),
            "dependencies": f.dependencies,
            "has_criteria": !f.acceptance_criteria.is_empty(),
            "specced": !f.acceptance_criteria.is_empty() && !f.test_plan.is_empty(),
            "detail_revision": format!("{:016x}", detail_revision.finish()),
            "claimed_by": f.claimed_by,
            "claimed_at": f.claimed_at,
            "claim_state": claim_state_label(&state),
            "claim_reclaimable": state.is_reclaimable(),
            "active": !db.feature_archived(&f.id),
            "archived_at": f.archived_at,
            "merge_commit": f.merge_commit,
            "bumped_now": f.bumped_now,
        })
        .as_object()
        .expect("feature fields form an object")
        .clone(),
    );
    if let Some(completion) = db.completion_fact(&f.id) {
        fields.insert("completed_at".into(), json!(completion.completed_at));
        fields.insert("completion_outcome".into(), json!(f.completion_outcome()));
        fields.insert(
            "completion_source".into(),
            json!(completion.source.as_str()),
        );
        fields.insert(
            "completion_resolution".into(),
            json!(completion.resolution.as_str()),
        );
    }
    row
}

fn project(
    db: &mut Database,
    view: DashboardView,
    id: Option<String>,
    now: u64,
) -> Result<Value, String> {
    if let DashboardView::Feature = view {
        let id = id.ok_or("feature view requires a feature id")?;
        db.thaw_feature(&id)?;
        let f = db
            .features
            .get(&id)
            .ok_or_else(|| format!("unknown feature: {id}"))?;
        let mut row = feature_row(db, f, now);
        row["problem"] = json!(f.problem);
        row["acceptance_criteria"] = json!(f.acceptance_criteria);
        row["test_plan"] = json!(f.test_plan);
        row["agent_handoff"] = json!(f.agent_handoff);
        row["expected_touchpoints"] = json!(f.expected_touchpoints);
        row["ci_output"] = json!(f.ci_output);
        return Ok(row);
    }
    if id.is_some() && !matches!(view, DashboardView::History) {
        return Err("only the feature and history views accept a selector".into());
    }

    let cutoff = now.saturating_sub(DAY);
    let archive = db.archive_index();
    let archived_features: usize = archive.values().map(|month| month.features.len()).sum();
    let archived_groups: usize = archive.values().map(|month| month.groups.len()).sum();

    let mut month_features = HashSet::new();
    let mut month_groups = HashSet::new();
    match view {
        DashboardView::Overview => {
            // A 24-hour window can overlap two archive months. The month is
            // a cheap index; only its candidates need exact completion facts.
            let first = schema::utc_year_month(cutoff);
            let last = schema::utc_year_month(now);
            for (_, month) in archive.range(first..=last) {
                for id in &month.features {
                    db.thaw_feature(id)?;
                }
            }
        }
        DashboardView::History => {
            let Some(selector) = id else {
                let months: Vec<_> = archive
                    .keys()
                    .rev()
                    .map(|(year, month)| format!("{year:04}-{month:02}"))
                    .collect();
                return Ok(json!({"months": months}));
            };
            let month = archive
                .iter()
                .find_map(|((year, month), entry)| {
                    (selector == format!("{year:04}-{month:02}")).then_some(entry)
                })
                .ok_or_else(|| format!("unknown archive month: {selector}"))?;
            for id in &month.features {
                db.thaw_feature(id)?;
                month_features.insert(id.clone());
            }
            for id in &month.groups {
                db.thaw_group(id)?;
                month_groups.insert(id.clone());
            }
        }
        DashboardView::Ci => {
            for month in archive.values() {
                for id in &month.features {
                    db.thaw_feature(id)?;
                }
            }
            let features: Map<String, Value> = db
                .features
                .iter()
                .filter(|(_, f)| f.ci_head_sha.is_some() || f.ci_output.is_some())
                .map(|(id, f)| {
                    let mut row = ci_fields(f);
                    row["ci_output"] = json!(f.ci_output);
                    (id.clone(), row)
                })
                .collect();
            return Ok(
                json!({"ci_command": db.ci_command, "branches": db.features.len(), "features": features}),
            );
        }
        DashboardView::Feature => unreachable!("handled above"),
    }

    let history = matches!(view, DashboardView::History);
    let features: Map<String, Value> = db
        .features
        .iter()
        .filter(|(id, _)| {
            if history {
                return month_features.contains(*id);
            }
            !db.feature_archived(id)
                || db.completion_fact(id).is_some_and(|fact| {
                    fact.resolution == schema::CompletionResolution::Exact
                        && fact.completed_at >= cutoff
                })
        })
        .map(|(id, feature)| (id.clone(), feature_row(db, feature, now)))
        .collect();
    let groups: Map<String, Value> = db
        .groups
        .iter()
        .filter(|(id, g)| {
            if history {
                return month_groups.contains(*id) || (!db.group_archived(id)
                    && g.children.iter().any(|child| matches!(child, GroupChild::Feature(id) if month_features.contains(id))));
            }
            !db.group_archived(id)
        })
        .map(|(id, g)| {
            let completed_children = g
                .children
                .iter()
                .filter(|child| match child {
                    GroupChild::Feature(id) => {
                        db.features.get(id).is_some_and(|f| f.status.is_done())
                    }
                    GroupChild::Group(_) => false,
                })
                .count();
            let children: Vec<&GroupChild> = g
                .children
                .iter()
                .filter(|child| match child {
                    GroupChild::Feature(id) => features.contains_key(id),
                    GroupChild::Group(id) => history || !db.group_archived(id),
                })
                .collect();
            let feature_count = g
                .children
                .iter()
                .filter(|child| matches!(child, GroupChild::Feature(_)))
                .count();
            (
                id.clone(),
                json!({
                    "name": g.name,
                    "goal": g.goal,
                    "children": children,
                    "completed_children": completed_children,
                    "feature_count": feature_count,
                    "depends_on": g.depends_on,
                    "active": !db.group_archived(id),
                    "archived_at": g.archived_at,
                }),
            )
        })
        .collect();
    Ok(json!({
        "ci_command": db.ci_command,
        "lease_length": ClaimState::lease_secs(),
        "archived_features": archived_features,
        "archived_groups": archived_groups,
        "features": features,
        "groups": groups,
    }))
}

pub(super) fn run(
    db: &mut Database,
    view: DashboardView,
    id: Option<String>,
    now: u64,
) -> CommandOutcome {
    match project(db, view, id, now) {
        Ok(payload) => {
            println!("{payload}");
            CommandOutcome::ok()
        }
        Err(error) => {
            eprintln!("dashboard-view: {error}");
            CommandOutcome::failed()
        }
    }
}
