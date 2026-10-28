//! Reviewed audit datasets: versioned scenario, source, rule, label, reviewer, and split manifests built from a
//! tenant's own Blueprint audit results (`platform/docs/architecture.md`, "Reviewed audit datasets").
//!
//! **Rules this module keeps:**
//! - A scenario's source is a succeeded Blueprint audit of the caller's tenant. Platform reads the source's
//!   identity (commit, tree, snapshot manifest, release, catalog, evaluation digest) from the published report,
//!   never from the request body. A request ID of another tenant answers `404 not_found`, the same as a missing one.
//! - Every rule a label names must resolve in the report of its source: an evaluated check, a catalog rule the
//!   release reported `not evaluated`, or a finding's rule reference. So a label is reproducible from the pinned
//!   release and snapshot.
//! - Every scenario is reviewed (`review_status` `approved`), and its class agrees with its label: positive,
//!   negative, conflicting, insufficient-context, and deprecated cases are kept apart.
//! - A family, and a source tree, sit in one split only, so template variants never cross train, validation, and
//!   held-out. A held-out scenario has a reviewer other than its labeler.
//! - The manifests hold no time and no dataset ID. The same reviewed input over the same sources, under the same
//!   rights, gives the same digests. They carry no source text: only digests, IDs, and the caller's labels.
//! - Rights are not decided here. `eula::admit_dataset_op` checks each scenario's tenant's live EULA rights and
//!   passes only the admitted scenarios to [`manifests`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use melt_pg::Connection;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::blueprint::{canonical, is_blueprint_policy, REPORT_NAME, REPORT_VERSION};
use crate::dave::{self, Answer};
use crate::registry::uuid_shape;

/// The manifest format a reviewed dataset carries.
pub const FORMAT: &str = "reviewed-dataset/1";
/// The most scenarios one admission takes.
pub const MAX_SCENARIOS: usize = 256;
/// The most rule IDs one list of a scenario takes.
const MAX_RULES: usize = 64;
/// The most missing facts one label takes.
const MAX_FACTS: usize = 32;
/// The longest free text field (a rationale or a missing fact).
const MAX_TEXT: usize = 2000;

/// The `reviewed` object of `POST /v1/datasets/admit`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedInput {
    pub version: String,
    pub scenarios: Vec<Scenario>,
}

/// One reviewed scenario. Its source is named by request ID only; Platform reads the rest from the report.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub scenario_id: String,
    pub family_id: String,
    pub source_request_id: String,
    pub class: Class,
    pub split: Split,
    #[serde(default)]
    pub applicable_rule_ids: BTreeSet<String>,
    #[serde(default)]
    pub inapplicable_rule_ids: BTreeSet<String>,
    pub label: Label,
    pub labeler: String,
    pub reviewer: String,
    pub review_status: String,
}

/// The case a scenario is (Blueprint's `docs/research-program.md`, "Task contracts and data").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Positive,
    Negative,
    Conflicting,
    InsufficientContext,
    Deprecated,
}

impl Class {
    const ALL: [Class; 5] = [
        Class::Positive,
        Class::Negative,
        Class::Conflicting,
        Class::InsufficientContext,
        Class::Deprecated,
    ];
    fn name(self) -> &'static str {
        match self {
            Class::Positive => "positive",
            Class::Negative => "negative",
            Class::Conflicting => "conflicting",
            Class::InsufficientContext => "insufficient_context",
            Class::Deprecated => "deprecated",
        }
    }
}

/// The split a scenario's whole family belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    Train,
    Validation,
    HeldOut,
}

impl Split {
    const ALL: [Split; 3] = [Split::Train, Split::Validation, Split::HeldOut];
    fn name(self) -> &'static str {
        match self {
            Split::Train => "train",
            Split::Validation => "validation",
            Split::HeldOut => "held_out",
        }
    }
}

/// A reviewed label (Blueprint's `docs/task-contracts.md`, task B outcomes).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Label {
    pub outcome: Outcome,
    pub rationale: String,
    #[serde(default)]
    pub missing_facts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Allow,
    Block,
    Review,
    InsufficientContext,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Outcome::Allow => "allow",
            Outcome::Block => "block",
            Outcome::Review => "review",
            Outcome::InsufficientContext => "insufficient_context",
        }
    }
}

/// What Platform read about one source audit, from its stored request, result, and published report.
#[derive(Debug, Clone)]
pub struct Source {
    pub request_id: String,
    pub tenant_id: String,
    pub repository: String,
    pub commit_sha: String,
    pub tree_sha: String,
    pub snapshot_manifest_digest: String,
    pub report_sha256: String,
    pub evaluation_digest: String,
    pub release_digest: String,
    /// The release's rule catalog version, as the report states it.
    pub catalog_version: Value,
    pub profile_version: String,
    /// Each rule ID the report names, and how: `check`, `rule`, or `rule_ref`.
    pub rules: BTreeMap<String, &'static str>,
    /// The `rights_provenance` stored with the result: a snapshot, never the decision.
    pub rights_snapshot: Value,
}

fn refuse(status: u16, code: &str, detail: Value) -> Answer {
    let mut doc = json!({ "error": code });
    if let (Some(d), Some(extra)) = (doc.as_object_mut(), detail.as_object()) {
        for (k, v) in extra {
            d.insert(k.clone(), v.clone());
        }
    }
    (status, doc)
}

fn ident(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

fn plain_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn digest(v: &Value) -> String {
    sha256_hex(canonical(v).as_bytes())
}

/// Parse the `reviewed` object. A malformed one answers `400 invalid_reviewed_dataset`.
pub fn parse(v: Value) -> Result<ReviewedInput, Answer> {
    serde_json::from_value(v).map_err(|e| {
        refuse(
            400,
            "invalid_reviewed_dataset",
            json!({ "detail": e.to_string() }),
        )
    })
}

/// Check what the input says about itself, before any lookup: the version, identifiers, review status, labels, and
/// that each class agrees with its label.
pub fn check_shape(input: &ReviewedInput) -> Result<(), Answer> {
    if !ident(&input.version, 64) || input.version.contains(':') {
        return Err(refuse(422, "invalid_dataset_version", json!({})));
    }
    if input.scenarios.is_empty() || input.scenarios.len() > MAX_SCENARIOS {
        return Err(refuse(
            422,
            "scenario_count",
            json!({ "max": MAX_SCENARIOS }),
        ));
    }
    let mut ids = BTreeSet::new();
    for s in &input.scenarios {
        let at = json!({ "scenario_id": s.scenario_id });
        if !ident(&s.scenario_id, 128) || !ident(&s.family_id, 128) {
            return Err(refuse(422, "invalid_identifier", at));
        }
        if !ids.insert(s.scenario_id.as_str()) {
            return Err(refuse(422, "duplicate_scenario", at));
        }
        if s.review_status != "approved" {
            return Err(refuse(422, "scenario_not_reviewed", at));
        }
        if !plain_text(&s.labeler, 128) || !plain_text(&s.reviewer, 128) {
            return Err(refuse(422, "invalid_reviewer", at));
        }
        if !plain_text(&s.label.rationale, MAX_TEXT)
            || s.label.missing_facts.len() > MAX_FACTS
            || s.label
                .missing_facts
                .iter()
                .any(|f| !plain_text(f, MAX_TEXT))
        {
            return Err(refuse(422, "invalid_label", at));
        }
        let rules = s.applicable_rule_ids.iter().chain(&s.inapplicable_rule_ids);
        if s.applicable_rule_ids.len() > MAX_RULES
            || s.inapplicable_rule_ids.len() > MAX_RULES
            || rules.clone().any(|r| !plain_text(r, 200))
        {
            return Err(refuse(422, "invalid_rule_id", at));
        }
        if let Some(r) = s
            .applicable_rule_ids
            .intersection(&s.inapplicable_rule_ids)
            .next()
        {
            return Err(refuse(
                422,
                "rule_both_applicable_and_inapplicable",
                json!({ "scenario_id": s.scenario_id, "rule_id": r }),
            ));
        }
        if let Some(why) = class_mismatch(s) {
            return Err(refuse(
                422,
                "class_label_mismatch",
                json!({ "scenario_id": s.scenario_id, "class": s.class.name(), "reason": why }),
            ));
        }
    }
    Ok(())
}

/// Why a scenario's class disagrees with its label, if it does.
fn class_mismatch(s: &Scenario) -> Option<&'static str> {
    let applicable = s.applicable_rule_ids.len();
    let insufficient = s.label.outcome == Outcome::InsufficientContext;
    match s.class {
        Class::Positive if applicable == 0 => Some("a positive case names an applicable rule"),
        Class::Negative if applicable > 0 || s.inapplicable_rule_ids.is_empty() => {
            Some("a negative case names no applicable rule and at least one inapplicable rule")
        }
        Class::Conflicting if applicable < 2 => {
            Some("a conflicting case names at least two applicable rules")
        }
        Class::InsufficientContext if !insufficient || s.label.missing_facts.is_empty() => {
            Some("an insufficient-context case has outcome insufficient_context and names the missing facts")
        }
        Class::Deprecated if applicable == 0 => {
            Some("a deprecated case names the deprecated rule as applicable")
        }
        c if c != Class::InsufficientContext && insufficient => {
            Some("only an insufficient-context case has outcome insufficient_context")
        }
        _ => None,
    }
}

/// Load one source audit of `tenant`. A malformed, missing, non-audit, or other tenant's request answers
/// `404 not_found`, all alike. `any_tenant` is the `dataset-any-tenant` defeat hook only.
pub fn source_owned(
    c: &mut Connection,
    tenant: &str,
    request_id: &str,
    any_tenant: bool,
) -> Result<(), Answer> {
    if uuid_shape(request_id).is_none() {
        return Err(dave::not_found());
    }
    let r = c
        .query(
            "select 1 from service_requests
             where request_id = $1::uuid and kind = 'audit' and ($3::boolean or tenant_id = $2::uuid)",
            &[
                Some(request_id),
                Some(tenant),
                Some(if any_tenant { "true" } else { "false" }),
            ],
        )
        .map_err(dave::pg)?;
    if r.rows.is_empty() {
        return Err(dave::not_found());
    }
    Ok(())
}

/// Read a source the caller owns ([`source_owned`] first): its request, its succeeded result's rights snapshot, and
/// its published `blueprint-audit.json`, whose bytes must match their recorded digest. Anything else answers
/// `422 source_not_reviewable` with the reason.
pub fn load_source(c: &mut Connection, root: &Path, request_id: &str) -> Result<Source, Answer> {
    let unreviewable = |reason: &str| {
        refuse(
            422,
            "source_not_reviewable",
            json!({ "source_request_id": request_id, "reason": reason }),
        )
    };
    let r = c
        .query(
            "select sr.tenant_id::text, sr.policy_version, sr.repository, sr.commit_sha,
                    srr.status, srr.rights_provenance::text
             from service_requests sr
             left join service_request_results srr on srr.request_id = sr.request_id
             where sr.request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Err(dave::not_found());
    };
    let col = |i: usize| row[i].clone().unwrap_or_default();
    let (tenant, policy, repository, commit) = (col(0), col(1), col(2), col(3));
    if !is_blueprint_policy(&policy) {
        return Err(unreviewable("not_a_blueprint_audit"));
    }
    if row[4].as_deref() != Some("succeeded") {
        return Err(unreviewable("no_succeeded_result"));
    }
    let rights_snapshot: Value = match row[5].as_deref().map(serde_json::from_str) {
        Some(Ok(v)) => v,
        _ => return Err(unreviewable("no_rights_provenance")),
    };

    let a = c
        .query(
            "select sha256, coalesce(incarnation, '1') from service_request_artifacts
             where request_id = $1::uuid and name = $2 and deleted_at is null
               and (expires_at is null or expires_at > now())",
            &[Some(request_id), Some(REPORT_NAME)],
        )
        .map_err(dave::pg)?;
    let Some(art) = a.rows.first() else {
        return Err(unreviewable("no_report"));
    };
    let (recorded, incarnation) = (
        art[0].clone().unwrap_or_default(),
        art[1].clone().unwrap_or_default(),
    );
    let path = root
        .join("artifacts")
        .join(&tenant)
        .join(request_id)
        .join(&incarnation)
        .join(REPORT_NAME);
    let bytes = fs::read(&path).map_err(|_| unreviewable("no_report"))?;
    let report_sha256 = sha256_hex(&bytes);
    if !report_sha256.eq_ignore_ascii_case(&recorded) {
        return Err(unreviewable("report_digest_mismatch"));
    }
    let report: Value =
        serde_json::from_slice(&bytes).map_err(|_| unreviewable("report_unreadable"))?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    if report["report_version"] != REPORT_VERSION
        || report["request_id"].as_str() != Some(request_id)
        || report["tenant_id"].as_str() != Some(tenant.as_str())
        || report["source"]["commit_sha"].as_str() != Some(commit.as_str())
        || report["profile"]["version"].as_str() != Some(policy.as_str())
    {
        return Err(unreviewable("report_mismatch"));
    }

    let mut rules = BTreeMap::new();
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    for c in list(&report["rules"]["evaluated"]) {
        rules.insert(text(&c["check"]), "check");
    }
    for r in list(&report["rules"]["not_evaluated"]) {
        rules.insert(text(&r["rule"]), "rule");
    }
    for f in list(&report["findings"]) {
        rules.entry(text(&f["rule_ref"])).or_insert("rule_ref");
    }
    rules.remove("");

    Ok(Source {
        request_id: request_id.to_string(),
        tenant_id: tenant,
        repository,
        commit_sha: commit,
        tree_sha: text(&report["source"]["tree_sha"]),
        snapshot_manifest_digest: text(&report["source"]["manifest_digest"]),
        report_sha256,
        evaluation_digest: text(&report["evaluation_digest"]),
        release_digest: text(&report["blueprint"]["release_digest"]),
        catalog_version: report["blueprint"]["catalog_version"].clone(),
        profile_version: policy,
        rules,
        rights_snapshot,
    })
}

/// Every rule a scenario names must resolve in its source's report.
pub fn check_rules(s: &Scenario, source: &Source) -> Result<(), Answer> {
    for r in s.applicable_rule_ids.iter().chain(&s.inapplicable_rule_ids) {
        if !source.rules.contains_key(r) {
            return Err(refuse(
                422,
                "rule_not_in_source",
                json!({ "scenario_id": s.scenario_id, "rule_id": r,
                        "release_digest": source.release_digest }),
            ));
        }
    }
    Ok(())
}

/// The split checks. `leak_families` is the `leak-family-across-splits` defeat hook only: it skips the family and
/// source checks, so template variants may cross splits.
pub fn check_splits(
    scenarios: &[Scenario],
    sources: &BTreeMap<String, Source>,
    leak_families: bool,
) -> Result<(), Answer> {
    let mut family: BTreeMap<&str, (Split, &str)> = BTreeMap::new();
    let mut tree: BTreeMap<&str, (Split, &str)> = BTreeMap::new();
    for s in scenarios {
        if s.split == Split::HeldOut && s.reviewer.trim().eq_ignore_ascii_case(s.labeler.trim()) {
            return Err(refuse(
                422,
                "held_out_review_not_independent",
                json!({ "scenario_id": s.scenario_id }),
            ));
        }
        if leak_families {
            continue;
        }
        let (prev, _) = *family
            .entry(&s.family_id)
            .or_insert((s.split, &s.scenario_id));
        if prev != s.split {
            return Err(refuse(
                422,
                "family_split_leakage",
                json!({ "family_id": s.family_id, "splits": [prev.name(), s.split.name()] }),
            ));
        }
        let t = sources
            .get(&s.source_request_id)
            .map(|src| src.tree_sha.as_str())
            .unwrap_or_default();
        let (prev, other) = *tree.entry(t).or_insert((s.split, &s.scenario_id));
        if prev != s.split {
            return Err(refuse(
                422,
                "source_split_leakage",
                json!({ "scenario_ids": [other, s.scenario_id],
                        "splits": [prev.name(), s.split.name()] }),
            ));
        }
    }
    Ok(())
}

/// The digest of a scenario's label: what a reviewer approved.
pub fn label_sha256(s: &Scenario) -> String {
    digest(&label_doc(s))
}

fn label_doc(s: &Scenario) -> Value {
    json!({
        "scenario_id": s.scenario_id,
        "outcome": s.label.outcome.name(),
        "rationale": s.label.rationale,
        "missing_facts": s.label.missing_facts,
        "applicable_rule_ids": s.applicable_rule_ids,
        "inapplicable_rule_ids": s.inapplicable_rule_ids,
    })
}

/// The versioned manifests of the admitted scenarios. Deterministic: sorted, with no time and no dataset ID.
pub fn manifests(
    version: &str,
    admitted: &[&Scenario],
    sources: &BTreeMap<String, Source>,
) -> Value {
    let mut admitted: Vec<&Scenario> = admitted.to_vec();
    admitted.sort_by(|a, b| a.scenario_id.cmp(&b.scenario_id));

    let scenarios: Vec<Value> = admitted
        .iter()
        .map(|s| {
            json!({
                "scenario_id": s.scenario_id,
                "family_id": s.family_id,
                "class": s.class.name(),
                "split": s.split.name(),
                "source_request_id": s.source_request_id,
                "label_sha256": label_sha256(s),
            })
        })
        .collect();

    let used: BTreeSet<&str> = admitted
        .iter()
        .map(|s| s.source_request_id.as_str())
        .collect();
    let source_list: Vec<Value> = used
        .iter()
        .filter_map(|id| sources.get(*id))
        .map(|src| {
            json!({
                "request_id": src.request_id,
                "tenant_id": src.tenant_id,
                "repository": src.repository,
                "commit_sha": src.commit_sha,
                "tree_sha": src.tree_sha,
                "snapshot_manifest_digest": src.snapshot_manifest_digest,
                "report_sha256": src.report_sha256,
                "evaluation_digest": src.evaluation_digest,
                "release_digest": src.release_digest,
                "catalog_version": src.catalog_version,
                "profile_version": src.profile_version,
            })
        })
        .collect();

    let mut rules = Vec::new();
    for s in &admitted {
        let src = sources.get(&s.source_request_id);
        for (ids, applies) in [
            (&s.applicable_rule_ids, true),
            (&s.inapplicable_rule_ids, false),
        ] {
            for r in ids {
                rules.push(json!({
                    "scenario_id": s.scenario_id,
                    "rule_id": r,
                    "applies": applies,
                    "resolved_as": src.and_then(|x| x.rules.get(r)).copied(),
                    "release_digest": src.map(|x| x.release_digest.as_str()),
                    "catalog_version": src.map(|x| x.catalog_version.clone()),
                }));
            }
        }
    }

    let labels: Vec<Value> = admitted
        .iter()
        .map(|s| {
            let mut doc = label_doc(s);
            doc["label_sha256"] = label_sha256(s).into();
            doc
        })
        .collect();

    let reviewers: Vec<Value> = admitted
        .iter()
        .map(|s| {
            json!({
                "scenario_id": s.scenario_id,
                "labeler": s.labeler,
                "reviewer": s.reviewer,
                "review_status": s.review_status,
                "independent": !s.reviewer.trim().eq_ignore_ascii_case(s.labeler.trim()),
            })
        })
        .collect();

    let mut splits = serde_json::Map::new();
    for split in Split::ALL {
        let members: Vec<&&Scenario> = admitted.iter().filter(|s| s.split == split).collect();
        let families: BTreeSet<&str> = members.iter().map(|s| s.family_id.as_str()).collect();
        let mut classes = serde_json::Map::new();
        for class in Class::ALL {
            let ids: Vec<&str> = members
                .iter()
                .filter(|s| s.class == class)
                .map(|s| s.scenario_id.as_str())
                .collect();
            classes.insert(class.name().into(), json!(ids));
        }
        splits.insert(
            split.name().into(),
            json!({
                "families": families,
                "scenarios": members.iter().map(|s| s.scenario_id.as_str()).collect::<Vec<_>>(),
                "classes": classes,
            }),
        );
    }

    let parts = json!({
        "scenarios": scenarios,
        "sources": source_list,
        "rules": rules,
        "labels": labels,
        "reviewers": reviewers,
        "splits": splits,
    });
    let digests: serde_json::Map<String, Value> = parts
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), digest(v).into()))
        .collect();
    let content_sha256 =
        digest(&json!({ "format": FORMAT, "version": version, "digests": digests }));
    let mut doc = parts;
    doc["format"] = FORMAT.into();
    doc["version"] = version.into();
    doc["digests"] = Value::Object(digests);
    doc["content_sha256"] = content_sha256.into();
    doc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario(id: &str, family: &str, split: &str, class: &str, source: &str) -> Value {
        let (app, inapp, outcome, facts): (Vec<&str>, Vec<&str>, &str, Vec<&str>) = match class {
            "negative" => (vec![], vec!["retired-terms"], "allow", vec![]),
            "conflicting" => (vec!["CI-T-010", "CI-TS-010"], vec![], "review", vec![]),
            "insufficient_context" => (
                vec!["CI-T-001"],
                vec![],
                "insufficient_context",
                vec!["provider"],
            ),
            _ => (vec!["retired-terms"], vec![], "block", vec![]),
        };
        json!({
            "scenario_id": id, "family_id": family, "source_request_id": source, "class": class, "split": split,
            "applicable_rule_ids": app, "inapplicable_rule_ids": inapp,
            "label": { "outcome": outcome, "rationale": "because", "missing_facts": facts },
            "labeler": "l", "reviewer": "r", "review_status": "approved",
        })
    }

    fn input(scenarios: Vec<Value>) -> ReviewedInput {
        parse(json!({ "version": "pilot-1", "scenarios": scenarios })).unwrap()
    }

    fn source(id: &str, tree: &str) -> Source {
        Source {
            request_id: id.into(),
            tenant_id: "t".into(),
            repository: "rules".into(),
            commit_sha: "c".repeat(40),
            tree_sha: tree.into(),
            snapshot_manifest_digest: "m".into(),
            report_sha256: "r".into(),
            evaluation_digest: "e".into(),
            release_digest: "d".into(),
            catalog_version: json!(1),
            profile_version: "blueprint-deterministic/1".into(),
            rules: [("retired-terms", "check"), ("CI-T-010", "rule")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            rights_snapshot: json!({}),
        }
    }

    #[test]
    fn unknown_fields_and_unreviewed_or_mismatched_cases_are_refused() {
        let mut bad = scenario("s", "f", "train", "positive", "x");
        bad["extra"] = true.into();
        assert_eq!(
            parse(json!({ "version": "v", "scenarios": [bad] }))
                .unwrap_err()
                .0,
            400
        );

        let mut draft = scenario("s", "f", "train", "positive", "x");
        draft["review_status"] = "draft".into();
        let err = check_shape(&input(vec![draft])).unwrap_err();
        assert_eq!(err.1["error"], "scenario_not_reviewed");

        let mut neg = scenario("s", "f", "train", "negative", "x");
        neg["applicable_rule_ids"] = json!(["retired-terms-2"]);
        let err = check_shape(&input(vec![neg])).unwrap_err();
        assert_eq!(err.1["error"], "class_label_mismatch");

        let mut conflict = scenario("s", "f", "train", "conflicting", "x");
        conflict["applicable_rule_ids"] = json!(["CI-T-010"]);
        assert_eq!(
            check_shape(&input(vec![conflict])).unwrap_err().1["error"],
            "class_label_mismatch"
        );

        let mut insufficient = scenario("s", "f", "train", "insufficient_context", "x");
        insufficient["label"]["missing_facts"] = json!([]);
        assert_eq!(
            check_shape(&input(vec![insufficient])).unwrap_err().1["error"],
            "class_label_mismatch"
        );

        let twice = vec![
            scenario("s", "f", "train", "positive", "x"),
            scenario("s", "f", "train", "positive", "x"),
        ];
        assert_eq!(
            check_shape(&input(twice)).unwrap_err().1["error"],
            "duplicate_scenario"
        );
    }

    #[test]
    fn a_family_or_a_source_tree_in_two_splits_is_leakage_unless_the_hook_is_armed() {
        let sources: BTreeMap<String, Source> = [source("a", "tree-1"), source("b", "tree-2")]
            .into_iter()
            .map(|s| (s.request_id.clone(), s))
            .collect();
        let family = input(vec![
            scenario("s1", "f", "train", "positive", "a"),
            scenario("s2", "f", "held_out", "positive", "b"),
        ]);
        assert_eq!(
            check_splits(&family.scenarios, &sources, false)
                .unwrap_err()
                .1["error"],
            "family_split_leakage"
        );
        assert!(check_splits(&family.scenarios, &sources, true).is_ok());

        let template = input(vec![
            scenario("s1", "f1", "train", "positive", "a"),
            scenario("s2", "f2", "validation", "positive", "a"),
        ]);
        assert_eq!(
            check_splits(&template.scenarios, &sources, false)
                .unwrap_err()
                .1["error"],
            "source_split_leakage"
        );

        let mut selfreview = scenario("s1", "f", "held_out", "positive", "a");
        selfreview["reviewer"] = "L".into();
        assert_eq!(
            check_splits(&input(vec![selfreview]).scenarios, &sources, true)
                .unwrap_err()
                .1["error"],
            "held_out_review_not_independent"
        );
    }

    #[test]
    fn rules_resolve_in_the_source_and_manifests_are_deterministic() {
        let sources: BTreeMap<String, Source> = [source("a", "tree-1"), source("b", "tree-2")]
            .into_iter()
            .map(|s| (s.request_id.clone(), s))
            .collect();
        let mut unknown = scenario("s1", "f", "train", "positive", "a");
        unknown["applicable_rule_ids"] = json!(["NOPE-001"]);
        let unknown = input(vec![unknown]);
        assert_eq!(
            check_rules(&unknown.scenarios[0], &sources["a"])
                .unwrap_err()
                .1["error"],
            "rule_not_in_source"
        );

        let one = input(vec![
            scenario("s2", "f2", "held_out", "negative", "b"),
            scenario("s1", "f1", "train", "positive", "a"),
        ]);
        let refs: Vec<&Scenario> = one.scenarios.iter().collect();
        let reversed: Vec<&Scenario> = one.scenarios.iter().rev().collect();
        let m = manifests("pilot-1", &refs, &sources);
        assert_eq!(m, manifests("pilot-1", &reversed, &sources));
        assert_eq!(m["format"], FORMAT);
        assert_eq!(m["splits"]["train"]["families"], json!(["f1"]));
        assert_eq!(
            m["splits"]["held_out"]["classes"]["negative"],
            json!(["s2"])
        );
        assert_eq!(m["rules"][0]["resolved_as"], "check");
        assert_ne!(
            m["content_sha256"],
            manifests("pilot-2", &refs, &sources)["content_sha256"]
        );
        assert!(!m.to_string().contains("rights"), "rights are not content");
    }
}
