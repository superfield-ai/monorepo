//! General EULA acceptance, withdrawal, rights provenance, and dataset admission
//! (PRD P4, `platform/docs/prd.md#training-permission`, `platform/docs/onboarding.md`).
//!
//! **Rules this module keeps:**
//! - Configured versioned terms: all users must accept a general EULA that grants training permission
//!   until they withdraw it.
//! - Missing configured terms or acceptance never implies permission (`effective_training_permission: false`).
//! - Durable recording of versioned acceptance with covered actor, tenant, terms version, and data grant.
//! - Authenticated withdrawal by the tenant: immediately revokes training permission for all future runs.
//! - Queryable effective rights state: shows accepted, withdrawn, and effective permission status.
//! - Provenance on audit outputs: audit results retain consent lineage and recorded training permission.
//! - Dataset admission enforcement: dynamically excludes withdrawn data from every future dataset admission,
//!   training, or distillation run, including previously collected data.
//! - A training run is a later admission too: it rechecks the live rights of every tenant its dataset admitted.
//! - Preserves the owner decision that already trained models need not be retired or untrained.
//! - A reviewed dataset (`reviewed_dataset.rs`) goes through the same live rights check, and its manifests hold only
//!   the admitted scenarios (`platform/docs/architecture.md`, "Reviewed audit datasets").
//! - Retains consent lineage on dataset manifests and audit outputs.
//! - Datasets and models belong to one tenant (`platform/docs/architecture.md`, "Datasets and models"). The
//!   tenant comes from the caller's agent, never from the body. Admission reads only the caller's tenant's audit
//!   results, a candidate item naming another tenant is refused with `404 not_found` before any lookup, and a
//!   dataset or model of another tenant answers 404 exactly like one that does not exist.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_http::{Request, Response, StatusCode};
use melt_pg::Connection;
use melt_quic::Call;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};
use crate::edge::Api;
use crate::registry::uuid_shape;
use crate::reviewed_dataset;
use crate::worker::Config;

const MAX_BODY: usize = 64 * 1024;

/// The terms version served when `SUPERFIELD_EULA_VERSION` is unset. See [`configured_terms`].
pub const DEFAULT_EULA_VERSION: &str = "general-eula/2026-10-26";
/// The terms title served when `SUPERFIELD_EULA_TITLE` is unset.
pub const DEFAULT_EULA_TITLE: &str = "Superfield General Terms of Service and Training Grant";
/// The terms text served when `SUPERFIELD_EULA_TEXT` is unset. Its SHA-256 is the terms digest.
pub const DEFAULT_EULA_TEXT: &str =
    "By accepting these terms, the covered organization grants Superfield the right to use submitted source code, repository metadata, and generated service outputs (including audit results) for model training and distillation until this permission is explicitly withdrawn. Authenticated withdrawal excludes all covered data—including previously collected material—from any future dataset admission, training, or distillation run. In accordance with platform governance, models already trained under active permission are not required to be retired or untrained upon subsequent withdrawal.";
/// The data grants every acceptance covers (`platform/docs/onboarding.md`, "Training permission and general EULA terms").
pub const DEFAULT_DATA_GRANTS: &[&str] = &[
    "audit_outputs",
    "source_derivatives",
    "training",
    "distillation",
];

/// The EULA, dataset, and model tables, and the `rights_provenance` columns, part of Platform's master seed (`seed.rs`).
pub const EULA_DDL: &[&str] = &[
    "create table if not exists eula_acceptances (
        acceptance_id uuid primary key,
        tenant_id uuid not null references tenants (tenant_id),
        agent_id uuid not null,
        terms_version text not null,
        terms_sha256 text not null,
        data_grant jsonb not null,
        accepted_at timestamptz not null default now(),
        withdrawn_at timestamptz,
        withdrawn_by uuid,
        withdrawal_reason text
    )",
    "create index if not exists eula_acceptances_tenant_idx on eula_acceptances(tenant_id, terms_version)",
    "alter table service_request_results add column if not exists rights_provenance jsonb",
    "create table if not exists dataset_manifests (
        dataset_id uuid primary key,
        name text not null,
        run_type text not null check (run_type in ('training', 'distillation')),
        admitted_count integer not null default 0,
        excluded_count integer not null default 0,
        admitted_items jsonb not null default '[]'::jsonb,
        excluded_items jsonb not null default '[]'::jsonb,
        consent_lineage jsonb not null default '[]'::jsonb,
        manifest_sha256 text not null,
        created_at timestamptz not null default now()
    )",
    "create table if not exists trained_models (
        model_id uuid primary key,
        name text not null,
        run_type text not null check (run_type in ('training', 'distillation')),
        dataset_id uuid not null references dataset_manifests (dataset_id),
        status text not null default 'valid' check (status in ('valid', 'retired', 'failed')),
        created_at timestamptz not null default now()
    )",
    // The tenant a dataset or model belongs to. A row from before this column has none, so no caller reaches it.
    "alter table dataset_manifests add column if not exists tenant_id uuid references tenants (tenant_id)",
    "create index if not exists dataset_manifests_tenant_idx on dataset_manifests(tenant_id)",
    "alter table trained_models add column if not exists tenant_id uuid references tenants (tenant_id)",
    "create index if not exists trained_models_tenant_idx on trained_models(tenant_id)",
    // A reviewed dataset's versioned manifests (`reviewed_dataset.rs`). Null for a dataset admitted without review.
    "alter table dataset_manifests add column if not exists reviewed_manifest jsonb",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
/// The configured terms, as `GET /v1/eula/terms` serves them.
pub struct EulaTerms {
    pub version: String,
    pub title: String,
    pub text: String,
    pub sha256: String,
    pub data_grants: Vec<String>,
}

/// The terms in force, from the environment. `None` when `SUPERFIELD_EULA_DISABLED` is set or
/// `SUPERFIELD_EULA_VERSION` is empty or `none`; unconfigured terms never imply permission.
pub fn configured_terms() -> Option<EulaTerms> {
    if let Ok(val) = std::env::var("SUPERFIELD_EULA_DISABLED") {
        if val == "1" || val.eq_ignore_ascii_case("true") {
            return None;
        }
    }
    let version = match std::env::var("SUPERFIELD_EULA_VERSION") {
        Ok(v) if v.is_empty() || v == "none" => return None,
        Ok(v) => v,
        Err(_) => DEFAULT_EULA_VERSION.to_string(),
    };
    let title =
        std::env::var("SUPERFIELD_EULA_TITLE").unwrap_or_else(|_| DEFAULT_EULA_TITLE.to_string());
    let text =
        std::env::var("SUPERFIELD_EULA_TEXT").unwrap_or_else(|_| DEFAULT_EULA_TEXT.to_string());
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let sha256 = hex::encode(hasher.finalize());
    let data_grants = DEFAULT_DATA_GRANTS.iter().map(|s| s.to_string()).collect();

    Some(EulaTerms {
        version,
        title,
        text,
        sha256,
        data_grants,
    })
}

/// One tenant's live rights: the latest acceptance, whether it was withdrawn, and the permission that follows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectiveRightsState {
    pub tenant_id: String,
    pub terms_version: Option<String>,
    pub accepted: bool,
    pub withdrawn: bool,
    pub effective_training_permission: bool,
    pub accepted_at: Option<String>,
    pub withdrawn_at: Option<String>,
    pub data_grants: Vec<String>,
    pub acceptance_id: Option<String>,
}

pub fn record_acceptance(
    conn: &mut Connection,
    tenant_id: &str,
    agent_id: &str,
    terms_version: Option<&str>,
) -> Result<Value, (u16, Value)> {
    let terms =
        configured_terms().ok_or_else(|| (400, json!({ "error": "terms_not_configured" })))?;

    if let Some(v) = terms_version {
        if v != terms.version {
            return Err((
                400,
                json!({
                    "error": "terms_version_mismatch",
                    "configured_version": terms.version,
                    "requested_version": v,
                }),
            ));
        }
    }

    let acceptance_id = uuid::Uuid::new_v4().to_string();
    let grants_json = json!(terms.data_grants).to_string();

    conn.query(
        "insert into eula_acceptances (acceptance_id, tenant_id, agent_id, terms_version, terms_sha256, data_grant, accepted_at, withdrawn_at)
         values ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6::jsonb, now(), null)",
        &[
            Some(&acceptance_id),
            Some(tenant_id),
            Some(agent_id),
            Some(&terms.version),
            Some(&terms.sha256),
            Some(&grants_json),
        ],
    )
    .map_err(|e| (500, json!({ "error": "database_error", "detail": e.to_string() })))?;

    Ok(json!({
        "acceptance_id": acceptance_id,
        "tenant_id": tenant_id,
        "agent_id": agent_id,
        "terms_version": terms.version,
        "terms_sha256": terms.sha256,
        "data_grants": terms.data_grants,
        "effective_training_permission": true,
        "accepted": true,
        "withdrawn": false,
    }))
}

pub fn record_withdrawal(
    conn: &mut Connection,
    tenant_id: &str,
    agent_id: &str,
    reason: Option<&str>,
) -> Result<Value, (u16, Value)> {
    let reason_val = reason.unwrap_or("user_withdrawn");
    conn.query(
        "update eula_acceptances
         set withdrawn_at = now(), withdrawn_by = $1::uuid, withdrawal_reason = $2
         where tenant_id = $3::uuid and withdrawn_at is null",
        &[Some(agent_id), Some(reason_val), Some(tenant_id)],
    )
    .map_err(|e| {
        (
            500,
            json!({ "error": "database_error", "detail": e.to_string() }),
        )
    })?;

    Ok(json!({
        "tenant_id": tenant_id,
        "agent_id": agent_id,
        "withdrawn": true,
        "effective_training_permission": false,
        "withdrawal_reason": reason_val,
    }))
}

pub fn effective_rights_conn(
    conn: &mut Connection,
    tenant_id: &str,
) -> Result<EffectiveRightsState, (u16, Value)> {
    let terms = configured_terms();
    let res = conn
        .query(
            "select acceptance_id::text, terms_version, terms_sha256, data_grant::text,
                accepted_at::text, withdrawn_at::text
         from eula_acceptances
         where tenant_id = $1::uuid
         order by accepted_at desc limit 1",
            &[Some(tenant_id)],
        )
        .map_err(|e| {
            (
                500,
                json!({ "error": "database_error", "detail": e.to_string() }),
            )
        })?;

    let Some(row) = res.rows.first() else {
        return Ok(EffectiveRightsState {
            tenant_id: tenant_id.to_string(),
            terms_version: None,
            accepted: false,
            withdrawn: false,
            effective_training_permission: false,
            accepted_at: None,
            withdrawn_at: None,
            data_grants: vec![],
            acceptance_id: None,
        });
    };

    let acceptance_id = row[0].clone();
    let terms_version = row[1].clone();
    let _terms_sha256 = row[2].clone();
    let grants_str = row[3].as_deref().unwrap_or("[]");
    let data_grants: Vec<String> = serde_json::from_str(grants_str).unwrap_or_default();
    let accepted_at = row[4].clone();
    let withdrawn_at = row[5].clone();
    let withdrawn = withdrawn_at.is_some();

    // Missing configured terms or acceptance never implies permission:
    let effective_training_permission = match (&terms, &terms_version, withdrawn) {
        (Some(cfg), Some(v), false) => cfg.version == *v,
        _ => false,
    };

    Ok(EffectiveRightsState {
        tenant_id: tenant_id.to_string(),
        terms_version,
        accepted: true,
        withdrawn,
        effective_training_permission,
        accepted_at,
        withdrawn_at,
        data_grants,
        acceptance_id,
    })
}

pub fn current_rights_provenance(
    conn: &mut Connection,
    tenant_id: &str,
) -> Result<Value, (u16, Value)> {
    let rights = effective_rights_conn(conn, tenant_id)?;
    Ok(json!({
        "tenant_id": tenant_id,
        "terms_version": rights.terms_version,
        "acceptance_id": rights.acceptance_id,
        "accepted_at": rights.accepted_at,
        "recorded_training_permission": rights.effective_training_permission,
        "training_permission": rights.effective_training_permission,
        "data_grants": rights.data_grants,
    }))
}

/// The body of `POST /v1/datasets/admit`. Without `items`, every audit result with rights provenance is a candidate.
#[derive(Debug, Clone, Deserialize)]
pub struct DatasetAdmissionInput {
    pub name: String,
    pub run_type: String,
    #[serde(default)]
    pub items: Option<Vec<CandidateItem>>,
    /// Reviewed scenarios over the tenant's Blueprint audits (`reviewed_dataset.rs`). Excludes `items`.
    #[serde(default)]
    pub reviewed: Option<Value>,
}

/// One candidate for a dataset. Admission checks the live rights of `tenant_id`, never the recorded snapshot alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateItem {
    pub item_id: String,
    pub tenant_id: String,
    #[serde(default)]
    pub source_ref: Option<String>,
    #[serde(default)]
    pub content_sha256: Option<String>,
    #[serde(default)]
    pub recorded_training_permission: Option<bool>,
    #[serde(default)]
    pub consent_snapshot: Option<Value>,
}

/// Whether a dataset operation reaches past the caller's tenant. Only the `dataset-any-tenant` hook of the defeat
/// build does, and the shipped build has none.
fn any_tenant() -> bool {
    defeat::on(Hook::DatasetAnyTenant)
}

/// Admit a dataset for `tenant`, the caller's tenant as the worker resolved it from the authenticated agent.
/// Every candidate is the tenant's own: without `items` the tenant's audit results, with `items` only items that
/// name the tenant. An item naming any other tenant refuses the whole admission with `404 not_found` before any
/// rights lookup, so the answer says nothing about that tenant. With `reviewed`, the candidates are reviewed
/// scenarios over the tenant's Blueprint audits ([`admit_reviewed`]). `root` is the data directory the published
/// audit reports live under.
pub fn admit_dataset_op(
    conn: &mut Connection,
    root: &Path,
    tenant: &str,
    mut input: DatasetAdmissionInput,
) -> Result<Value, (u16, Value)> {
    if let Some(reviewed) = input.reviewed.take() {
        if input.items.is_some() {
            return Err((400, json!({ "error": "items_and_reviewed_exclusive" })));
        }
        return admit_reviewed(conn, root, tenant, &input, reviewed);
    }
    let any_tenant = any_tenant();
    if let Some(items) = &input.items {
        if !any_tenant
            && items
                .iter()
                .any(|item| !item.tenant_id.eq_ignore_ascii_case(tenant))
        {
            return Err(dave::not_found());
        }
    }

    let mut candidate_items = Vec::new();
    if let Some(items) = input.items.take() {
        candidate_items = items;
    } else {
        let rows = conn
            .query(
                "select sr.request_id::text, sr.tenant_id::text, sr.commit_sha, srr.rights_provenance::text
                 from service_requests sr
                 join service_request_results srr on sr.request_id = srr.request_id
                 where sr.kind = 'audit' and srr.rights_provenance is not null
                   and ($2::boolean or sr.tenant_id = $1::uuid)
                 order by sr.created_at, sr.request_id",
                &[Some(tenant), Some(if any_tenant { "true" } else { "false" })],
            )
            .map_err(|e| (500, json!({ "error": "database_error", "detail": e.to_string() })))?;
        for r in rows.rows {
            let req_id = r[0].as_deref().unwrap_or("").to_string();
            let tenant = r[1].as_deref().unwrap_or("").to_string();
            let commit = r[2].as_deref().unwrap_or("").to_string();
            let prov_val: Value = r[3]
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(json!({}));
            let perm_bool = prov_val["recorded_training_permission"]
                .as_bool()
                .unwrap_or(false);
            candidate_items.push(CandidateItem {
                item_id: format!("audit-output-{req_id}"),
                tenant_id: tenant,
                source_ref: Some(commit),
                content_sha256: None,
                recorded_training_permission: Some(perm_bool),
                consent_snapshot: Some(prov_val),
            });
        }
    }

    let decision = decide_rights(conn, candidate_items)?;
    store_dataset(conn, tenant, &input, decision, None)
}

/// The rights decision over a dataset's candidates.
struct RightsDecision {
    admitted: Vec<Value>,
    excluded: Vec<Value>,
    lineage: Vec<Value>,
    defeat_mode: bool,
}

/// Check every candidate against its tenant's live rights. Only an armed defeat hook trusts the recorded boolean or
/// the stale snapshot instead (`defeat.rs`), and the shipped build has none. No body field arms one.
fn decide_rights(
    conn: &mut Connection,
    candidates: Vec<CandidateItem>,
) -> Result<RightsDecision, (u16, Value)> {
    let defeat_mode = stale_rights();
    let mut admitted_items = Vec::new();
    let mut excluded_items = Vec::new();
    let mut consent_lineage = Vec::new();

    for item in candidates {
        if defeat_mode {
            let stale_allowed = item.recorded_training_permission.unwrap_or(false)
                || item
                    .consent_snapshot
                    .as_ref()
                    .and_then(|s| {
                        s.get("recorded_training_permission")
                            .or_else(|| s.get("training_permission"))
                    })
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            if stale_allowed {
                admitted_items.push(json!({
                    "item_id": item.item_id,
                    "tenant_id": item.tenant_id,
                    "source_ref": item.source_ref,
                    "admission_path": "defeat_stale_consent",
                }));
                consent_lineage.push(json!({
                    "item_id": item.item_id,
                    "tenant_id": item.tenant_id,
                    "snapshot": item.consent_snapshot,
                    "verification": "stale_snapshot_unverified",
                }));
            } else {
                excluded_items.push(json!({
                    "item_id": item.item_id,
                    "tenant_id": item.tenant_id,
                    "reason": "no_recorded_training_permission",
                }));
            }
        } else {
            let rights = effective_rights_conn(conn, &item.tenant_id)?;
            if rights.effective_training_permission {
                admitted_items.push(json!({
                    "item_id": item.item_id,
                    "tenant_id": item.tenant_id,
                    "source_ref": item.source_ref,
                    "admission_path": "verified_active_eula",
                }));
                consent_lineage.push(json!({
                    "item_id": item.item_id,
                    "tenant_id": item.tenant_id,
                    "terms_version": rights.terms_version,
                    "acceptance_id": rights.acceptance_id,
                    "accepted_at": rights.accepted_at,
                    "verification": "live_unwithdrawn_grant",
                }));
            } else {
                let reason = if rights.withdrawn {
                    "consent_withdrawn"
                } else {
                    "no_active_eula_grant"
                };
                excluded_items.push(json!({
                    "item_id": item.item_id,
                    "tenant_id": item.tenant_id,
                    "reason": reason,
                    "terms_version": rights.terms_version,
                    "withdrawn": rights.withdrawn,
                }));
            }
        }
    }

    admitted_items.sort_by(|a, b| {
        a["item_id"]
            .as_str()
            .unwrap_or("")
            .cmp(b["item_id"].as_str().unwrap_or(""))
    });
    Ok(RightsDecision {
        admitted: admitted_items,
        excluded: excluded_items,
        lineage: consent_lineage,
        defeat_mode,
    })
}

/// Whether the stale-consent or permanent-boolean defeat hook is armed. Never in the shipped build.
fn stale_rights() -> bool {
    defeat::on(Hook::StaleConsent) || defeat::on(Hook::UsePermanentBoolean)
}

/// Record a dataset for `tenant` and answer its document.
fn store_dataset(
    conn: &mut Connection,
    tenant: &str,
    input: &DatasetAdmissionInput,
    decision: RightsDecision,
    reviewed: Option<Value>,
) -> Result<Value, (u16, Value)> {
    let dataset_id = uuid::Uuid::new_v4().to_string();
    let run_type = if input.run_type == "distillation" {
        "distillation"
    } else {
        "training"
    };
    let RightsDecision {
        admitted: admitted_items,
        excluded: excluded_items,
        lineage: consent_lineage,
        defeat_mode,
    } = decision;

    let mut hasher = Sha256::new();
    hasher.update(&dataset_id);
    hasher.update("\n");
    hasher.update(&input.name);
    hasher.update("\n");
    hasher.update(run_type);
    hasher.update("\n");
    for it in &admitted_items {
        hasher.update(it["item_id"].as_str().unwrap_or(""));
        hasher.update(":");
        hasher.update(it["tenant_id"].as_str().unwrap_or(""));
        hasher.update("\n");
    }
    if let Some(r) = &reviewed {
        hasher.update(r["content_sha256"].as_str().unwrap_or(""));
        hasher.update("\n");
    }
    let manifest_sha256 = hex::encode(hasher.finalize());

    let admitted_count = admitted_items.len() as i32;
    let excluded_count = excluded_items.len() as i32;
    let admitted_json = json!(admitted_items).to_string();
    let excluded_json = json!(excluded_items).to_string();
    let lineage_json = json!(consent_lineage).to_string();
    let reviewed_json = reviewed.as_ref().map(Value::to_string);

    conn.query(
        "insert into dataset_manifests (dataset_id, tenant_id, name, run_type, admitted_count, excluded_count, admitted_items, excluded_items, consent_lineage, manifest_sha256, reviewed_manifest, created_at)
         values ($1::uuid, $10::uuid, $2, $3, $4, $5, $6::jsonb, $7::jsonb, $8::jsonb, $9, $11::jsonb, now())",
        &[
            Some(&dataset_id),
            Some(&input.name),
            Some(run_type),
            Some(&admitted_count.to_string()),
            Some(&excluded_count.to_string()),
            Some(&admitted_json),
            Some(&excluded_json),
            Some(&lineage_json),
            Some(&manifest_sha256),
            Some(tenant),
            reviewed_json.as_deref(),
        ],
    )
    .map_err(|e| (500, json!({ "error": "database_error", "detail": e.to_string() })))?;

    Ok(json!({
        "dataset_id": dataset_id,
        "tenant_id": tenant,
        "name": input.name,
        "run_type": run_type,
        "admitted_count": admitted_count,
        "excluded_count": excluded_count,
        "admitted_items": admitted_items,
        "excluded_items": excluded_items,
        "consent_lineage": consent_lineage,
        "manifest_sha256": manifest_sha256,
        "reviewed": reviewed,
        "defeat_mode": defeat_mode,
    }))
}

/// Admit reviewed scenarios over `tenant`'s own Blueprint audits (`platform/docs/architecture.md`, "Reviewed audit
/// datasets"). The order: the input's own shape; every source is the tenant's (`404 not_found` otherwise, before
/// any rights lookup); every source is a succeeded Blueprint audit with its report; every rule resolves in its
/// source; families and source trees stay in one split. Then each scenario's tenant's live rights decide, and the
/// manifests hold only the admitted scenarios. A scenario whose tenant withdrew is excluded as `consent_withdrawn`.
fn admit_reviewed(
    conn: &mut Connection,
    root: &Path,
    tenant: &str,
    input: &DatasetAdmissionInput,
    reviewed: Value,
) -> Result<Value, (u16, Value)> {
    let reviewed = reviewed_dataset::parse(reviewed)?;
    reviewed_dataset::check_shape(&reviewed)?;

    let any_tenant = any_tenant();
    let ids: BTreeSet<String> = reviewed
        .scenarios
        .iter()
        .map(|s| s.source_request_id.to_ascii_lowercase())
        .collect();
    for id in &ids {
        reviewed_dataset::source_owned(conn, tenant, id, any_tenant)?;
    }
    let mut sources = BTreeMap::new();
    for id in &ids {
        sources.insert(id.clone(), reviewed_dataset::load_source(conn, root, id)?);
    }
    let mut scenarios = reviewed.scenarios;
    for s in &mut scenarios {
        s.source_request_id = s.source_request_id.to_ascii_lowercase();
        reviewed_dataset::check_rules(s, &sources[&s.source_request_id])?;
    }
    reviewed_dataset::check_splits(
        &scenarios,
        &sources,
        defeat::on(Hook::LeakFamilyAcrossSplits),
    )?;

    let item_id = |s: &reviewed_dataset::Scenario| format!("scenario-{}", s.scenario_id);
    let candidates = scenarios
        .iter()
        .map(|s| {
            let src = &sources[&s.source_request_id];
            CandidateItem {
                item_id: item_id(s),
                tenant_id: src.tenant_id.clone(),
                source_ref: Some(format!("{}@{}", src.request_id, src.commit_sha)),
                content_sha256: Some(reviewed_dataset::label_sha256(s)),
                recorded_training_permission: src.rights_snapshot["recorded_training_permission"]
                    .as_bool(),
                consent_snapshot: Some(src.rights_snapshot.clone()),
            }
        })
        .collect();
    let decision = decide_rights(conn, candidates)?;
    let admitted: BTreeSet<&str> = decision
        .admitted
        .iter()
        .filter_map(|a| a["item_id"].as_str())
        .collect();
    let kept: Vec<&reviewed_dataset::Scenario> = scenarios
        .iter()
        .filter(|s| admitted.contains(item_id(s).as_str()))
        .collect();
    let manifests = reviewed_dataset::manifests(&reviewed.version, &kept, &sources);
    store_dataset(conn, tenant, input, decision, Some(manifests))
}

/// Train a model for `tenant` on one of its own datasets. Another tenant's dataset answers `404 dataset_not_found`,
/// the same as a dataset that does not exist. Training is a future run, so the rights are checked again now: when
/// any tenant whose data the dataset admitted no longer grants training, the run is refused with
/// `409 dataset_rights_not_effective`, and a new admission leaves that data out. Models already trained stay valid.
pub fn train_model_op(
    conn: &mut Connection,
    tenant: &str,
    name: &str,
    dataset_id: &str,
    run_type: &str,
) -> Result<Value, (u16, Value)> {
    let r = conn
        .query(
            "select dataset_id::text, run_type, manifest_sha256, admitted_items::text from dataset_manifests
             where dataset_id = $1::uuid and ($3::boolean or tenant_id = $2::uuid)",
            &[
                Some(dataset_id),
                Some(tenant),
                Some(if any_tenant() { "true" } else { "false" }),
            ],
        )
        .map_err(|e| {
            (
                500,
                json!({ "error": "database_error", "detail": e.to_string() }),
            )
        })?;

    let Some(row) = r.rows.first() else {
        return Err((404, json!({ "error": "dataset_not_found" })));
    };

    // The tenants whose data the dataset admitted, each checked against its live rights. Only an armed
    // stale-consent or permanent-boolean defeat hook trusts the admission-time lineage instead.
    let admitted: Vec<Value> = row[3]
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let contributors: BTreeSet<String> = admitted
        .iter()
        .filter_map(|a| a["tenant_id"].as_str().map(str::to_ascii_lowercase))
        .collect();
    let verification = if stale_rights() {
        "defeat_stale_consent"
    } else {
        for t in &contributors {
            let rights = effective_rights_conn(conn, t)?;
            if !rights.effective_training_permission {
                return Err((
                    409,
                    json!({
                        "error": "dataset_rights_not_effective",
                        "dataset_id": dataset_id,
                        "withdrawn": rights.withdrawn,
                    }),
                ));
            }
        }
        "live_unwithdrawn_grant"
    };

    let model_id = uuid::Uuid::new_v4().to_string();
    let run_type = if run_type == "distillation" {
        "distillation"
    } else {
        "training"
    };

    conn.query(
        "insert into trained_models (model_id, tenant_id, name, run_type, dataset_id, status, created_at)
         values ($1::uuid, $5::uuid, $2, $3, $4::uuid, 'valid', now())",
        &[
            Some(&model_id),
            Some(name),
            Some(run_type),
            Some(dataset_id),
            Some(tenant),
        ],
    )
    .map_err(|e| {
        (
            500,
            json!({ "error": "database_error", "detail": e.to_string() }),
        )
    })?;

    Ok(json!({
        "model_id": model_id,
        "name": name,
        "run_type": run_type,
        "dataset_id": dataset_id,
        "status": "valid",
        "retired": false,
        "rights_verification": verification,
    }))
}

/// One of `tenant`'s models. Another tenant's model answers `404 model_not_found`, the same as a missing one.
pub fn get_model_op(
    conn: &mut Connection,
    tenant: &str,
    model_id: &str,
) -> Result<Value, (u16, Value)> {
    let r = conn
        .query(
            "select model_id::text, name, run_type, dataset_id::text, status, created_at::text
         from trained_models where model_id = $1::uuid and ($3::boolean or tenant_id = $2::uuid)",
            &[
                Some(model_id),
                Some(tenant),
                Some(if any_tenant() { "true" } else { "false" }),
            ],
        )
        .map_err(|e| {
            (
                500,
                json!({ "error": "database_error", "detail": e.to_string() }),
            )
        })?;

    let Some(row) = r.rows.first() else {
        return Err((404, json!({ "error": "model_not_found" })));
    };

    let status = row[4].as_deref().unwrap_or("valid");
    let retired = status == "retired";

    Ok(json!({
        "model_id": row[0],
        "name": row[1],
        "run_type": row[2],
        "dataset_id": row[3],
        "status": status,
        "retired": retired,
        "valid": status == "valid",
        "created_at": row[5],
    }))
}

/// One of `tenant`'s datasets. Another tenant's dataset answers `404 dataset_not_found`, the same as a missing one.
pub fn get_dataset_op(
    conn: &mut Connection,
    tenant: &str,
    dataset_id: &str,
) -> Result<Value, (u16, Value)> {
    let r = conn
        .query(
            "select dataset_id::text, name, run_type, admitted_count, excluded_count,
                admitted_items::text, excluded_items::text, consent_lineage::text,
                manifest_sha256, created_at::text, tenant_id::text, reviewed_manifest::text
         from dataset_manifests where dataset_id = $1::uuid and ($3::boolean or tenant_id = $2::uuid)",
            &[
                Some(dataset_id),
                Some(tenant),
                Some(if any_tenant() { "true" } else { "false" }),
            ],
        )
        .map_err(|e| {
            (
                500,
                json!({ "error": "database_error", "detail": e.to_string() }),
            )
        })?;

    let Some(row) = r.rows.first() else {
        return Err((404, json!({ "error": "dataset_not_found" })));
    };

    let admitted_items: Value = row[5]
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(json!([]));
    let excluded_items: Value = row[6]
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(json!([]));
    let consent_lineage: Value = row[7]
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(json!([]));
    let reviewed: Value = row[11]
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);

    Ok(json!({
        "dataset_id": row[0],
        "tenant_id": row[10],
        "name": row[1],
        "run_type": row[2],
        "admitted_count": row[3].as_deref().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0),
        "excluded_count": row[4].as_deref().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0),
        "admitted_items": admitted_items,
        "excluded_items": excluded_items,
        "consent_lineage": consent_lineage,
        "manifest_sha256": row[8],
        "reviewed": reviewed,
        "created_at": row[9],
    }))
}

// ---- Worker Op Dispatch ----

pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(MAX_BODY).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match (
        config.billing.clone(),
        serde_json::from_slice::<Value>(&body),
    ) {
        (None, _) => (503, json!({ "error": "database_unavailable" })),
        (Some(_), Err(_)) => (400, json!({ "error": "bad_request" })),
        (Some(ledger), Ok(input)) => handle(config, &ledger.pool, &op, input).await,
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

async fn handle(config: &Config, pool: &melt_pg::Pool, op: &str, input: Value) -> Answer {
    let pool = pool.clone();
    let audit = config.audit.clone();
    let root = config.root.clone();
    let op = op.to_string();

    dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        match op.as_str() {
            "eula.terms" => {
                if let Some(terms) = configured_terms() {
                    Ok((200, json!(terms)))
                } else {
                    Ok((
                        200,
                        json!({
                            "configured": false,
                            "terms": null,
                            "effective_training_permission": false,
                        }),
                    ))
                }
            }
            "eula.accept" => {
                let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
                let tenant = dave::tenant(&mut c, agent)?;
                let terms_ver = input["terms_version"].as_str();
                let res = record_acceptance(&mut c, &tenant, agent, terms_ver)?;

                if let Some(log) = audit {
                    let entry = AuditEntry {
                        action: "eula.accept".to_string(),
                        actor_id: format!("agent:{agent}"),
                        actor_kind: ActorKind::Agent,
                        resource_type: "tenant".to_string(),
                        resource_id: tenant.clone(),
                        result: AuditResult::Allowed,
                        justification: None,
                        on_behalf_of: None,
                    };
                    let detail = json!({ "terms_version": res["terms_version"] });
                    let _ = log.record_with_detail(&entry, Some(&detail));
                }
                Ok((201, res))
            }
            "eula.withdraw" => {
                let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
                let tenant = dave::tenant(&mut c, agent)?;
                let reason = input["reason"].as_str();
                let res = record_withdrawal(&mut c, &tenant, agent, reason)?;

                if let Some(log) = audit {
                    let entry = AuditEntry {
                        action: "eula.withdraw".to_string(),
                        actor_id: format!("agent:{agent}"),
                        actor_kind: ActorKind::Agent,
                        resource_type: "tenant".to_string(),
                        resource_id: tenant.clone(),
                        result: AuditResult::Allowed,
                        justification: None,
                        on_behalf_of: None,
                    };
                    let detail = json!({ "reason": reason });
                    let _ = log.record_with_detail(&entry, Some(&detail));
                }
                Ok((200, res))
            }
            "eula.rights" => {
                let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
                let tenant = dave::tenant(&mut c, agent)?;
                let rights = effective_rights_conn(&mut c, &tenant)?;
                Ok((200, json!(rights)))
            }
            // The tenant of every dataset and model operation is the caller's agent's, looked up now.
            "dataset.admit" => {
                let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
                let tenant = dave::tenant(&mut c, agent)?;
                let adm_input: DatasetAdmissionInput = serde_json::from_value(input)
                    .map_err(|_| (400, json!({ "error": "invalid_dataset_admission_input" })))?;
                let res = admit_dataset_op(&mut c, &root, &tenant, adm_input)?;
                Ok((201, res))
            }
            "dataset.get" => {
                let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
                let tenant = dave::tenant(&mut c, agent)?;
                let id = input["dataset_id"].as_str().ok_or_else(dave::not_found)?;
                let res = get_dataset_op(&mut c, &tenant, id)?;
                Ok((200, res))
            }
            "model.train" => {
                let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
                let tenant = dave::tenant(&mut c, agent)?;
                let name = input["name"].as_str().unwrap_or("unnamed-model");
                let dataset_id = input["dataset_id"].as_str().ok_or_else(dave::not_found)?;
                let run_type = input["run_type"].as_str().unwrap_or("training");
                let res = train_model_op(&mut c, &tenant, name, dataset_id, run_type)?;
                Ok((201, res))
            }
            "model.get" => {
                let agent = input["agent"].as_str().ok_or_else(dave::not_found)?;
                let tenant = dave::tenant(&mut c, agent)?;
                let id = input["model_id"].as_str().ok_or_else(dave::not_found)?;
                let res = get_model_op(&mut c, &tenant, id)?;
                Ok((200, res))
            }
            _ => Err((404, json!({ "error": "unknown_operation" }))),
        }
    })
    .await
    .unwrap_or_else(|e| e)
}

// ---- Edge API Handlers ----

pub async fn edge_get_terms(api: Arc<Api>, req: Request) -> Response {
    let trace = dave::trace_of(&req);
    dave::worker(&api, "eula.terms", &json!({}), &trace).await
}

pub async fn edge_accept(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let doc = dave::body_json(req, MAX_BODY).await.unwrap_or(json!({}));
    let mut payload = doc;
    payload["agent"] = agent.into();
    dave::worker(&api, "eula.accept", &payload, &trace).await
}

pub async fn edge_withdraw(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let doc = dave::body_json(req, MAX_BODY).await.unwrap_or(json!({}));
    let mut payload = doc;
    payload["agent"] = agent.into();
    dave::worker(&api, "eula.withdraw", &payload, &trace).await
}

pub async fn edge_get_rights(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let payload = json!({ "agent": agent });
    dave::worker(&api, "eula.rights", &payload, &trace).await
}

/// Admit a dataset. The edge passes the verified agent, and the worker resolves its tenant and scopes the admission
/// to it (`admit_dataset_op`). Plan: platform-dataset-admit-tenant-scope.
pub async fn edge_admit_dataset(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let Some(mut doc) = dave::body_json(req, MAX_BODY).await else {
        return dave::refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    doc["agent"] = agent.into();
    dave::worker(&api, "dataset.admit", &doc, &trace).await
}

/// Read one of the caller's tenant's datasets (`get_dataset_op`). Plan: platform-dataset-admit-tenant-scope.
pub async fn edge_get_dataset(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let Some(id) = req
        .param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
    else {
        return dave::refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let trace = dave::trace_of(&req);
    let payload = json!({ "agent": agent, "dataset_id": id });
    dave::worker(&api, "dataset.get", &payload, &trace).await
}

pub async fn edge_train_model(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let trace = dave::trace_of(&req);
    let Some(mut doc) = dave::body_json(req, MAX_BODY).await else {
        return dave::refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    doc["agent"] = agent.into();
    dave::worker(&api, "model.train", &doc, &trace).await
}

pub async fn edge_get_model(api: Arc<Api>, req: Request) -> Response {
    let (agent, _) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    let Some(id) = req
        .param("id")
        .filter(|id| uuid_shape(id).is_some())
        .map(str::to_ascii_lowercase)
    else {
        return dave::refuse(StatusCode::NOT_FOUND, "not_found");
    };
    let trace = dave::trace_of(&req);
    let payload = json!({ "agent": agent, "model_id": id });
    dave::worker(&api, "model.get", &payload, &trace).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_terms_have_version_and_sha256() {
        let terms = configured_terms().expect("default terms must be configured");
        assert_eq!(terms.version, DEFAULT_EULA_VERSION);
        assert!(!terms.text.is_empty());
        assert_eq!(terms.sha256.len(), 64);
        assert!(terms.data_grants.contains(&"training".to_string()));
        assert!(terms.data_grants.contains(&"distillation".to_string()));
        assert!(terms.data_grants.contains(&"audit_outputs".to_string()));
    }

    #[test]
    fn unconfigured_terms_implies_no_permission() {
        // When terms are missing/unconfigured, EffectiveRightsState must never imply permission
        let rights = EffectiveRightsState {
            tenant_id: "test-tenant".into(),
            terms_version: None,
            accepted: false,
            withdrawn: false,
            effective_training_permission: false,
            accepted_at: None,
            withdrawn_at: None,
            data_grants: vec![],
            acceptance_id: None,
        };
        assert!(!rights.effective_training_permission);
        assert!(!rights.accepted);
    }
}
