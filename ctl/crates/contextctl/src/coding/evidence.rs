//! Authoritative command evidence and failed approaches with applicability.
//!
//! Test and build claims carry the command, the environment image, the
//! workspace state, the result identity and the producer that stands behind
//! them. A claim from a producer that is not authoritative, or about another
//! workspace state, is refused rather than stored as if it grounded anything.
//!
//! A failed technique is advice with a scope, never a permanent prohibition.
//! It applies to the dependency versions and branch it was learned under;
//! anywhere else it must be revalidated first.

use super::scope::WorkspaceScope;
use crate::continuation::{ArtifactRequirement, Locator, ResultEvidence, Role};
use crate::retrieval::{applies, publish_revision, Applies, ReadContext, RevisionDoc};
use crate::schema::{
    Applicability, AuthorityClass, Containment, Derivation, Digest, Disclosure, Identifier,
    PayloadRef, Provenance, RecordId, RevisionEnvelope, RevisionId, SchemaVersion,
};
use crate::sha256_hex;
use crate::store::{CommitRequest, NamespaceStore, ObjectPath};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const PROFILE_KEY: &str = "profile";
pub const PROFILE_VALUE: &str = "coding/1";
pub const FAILED_KIND: &str = "failed-approach";

// --- command evidence --------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandEvidence {
    pub command: String,
    /// The environment the command ran in, e.g. an image digest.
    pub image: String,
    /// The workspace state the command ran against.
    pub workspace_digest: String,
    /// The identity of the result: the digest of its output.
    pub result_digest: String,
    pub exit_code: i32,
    pub producer: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceError {
    UnauthoritativeProducer(String),
    WorkspaceMismatch { claimed: String, current: String },
    MissingField(&'static str),
    Store(String),
}

impl std::fmt::Display for EvidenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EvidenceError::UnauthoritativeProducer(p) => {
                write!(
                    f,
                    "{p:?} is not an authoritative producer of command results"
                )
            }
            EvidenceError::WorkspaceMismatch { claimed, current } => write!(
                f,
                "the result is about workspace {claimed}, the current one is {current}"
            ),
            EvidenceError::MissingField(n) => write!(f, "command evidence needs {n}"),
            EvidenceError::Store(e) => write!(f, "{e}"),
        }
    }
}

impl CommandEvidence {
    pub fn as_result_evidence(&self) -> ResultEvidence {
        ResultEvidence {
            tool: self.command.clone(),
            output_digest: self.result_digest.clone(),
            workspace_digest: self.workspace_digest.clone(),
            producer: self.producer.clone(),
        }
    }
}

/// Retain `ev` once it is authoritative and about the current workspace.
/// Returns the requirement that names it, for portable recovery.
pub fn record_command_evidence(
    store: &NamespaceStore,
    ev: &CommandEvidence,
    current: &WorkspaceScope,
    authoritative: &BTreeSet<String>,
    principal: &str,
) -> Result<ArtifactRequirement, EvidenceError> {
    if ev.command.trim().is_empty() {
        return Err(EvidenceError::MissingField("a command"));
    }
    if ev.image.trim().is_empty() {
        return Err(EvidenceError::MissingField("the environment image"));
    }
    if !authoritative.contains(&ev.producer) {
        return Err(EvidenceError::UnauthoritativeProducer(ev.producer.clone()));
    }
    let state = current.state_digest();
    if ev.workspace_digest != state {
        return Err(EvidenceError::WorkspaceMismatch {
            claimed: ev.workspace_digest.clone(),
            current: state,
        });
    }
    // Stored as the continuation's evidence shape so recovery can check it.
    let bytes = serde_json::to_vec(&ev.as_result_evidence())
        .map_err(|e| EvidenceError::Store(e.to_string()))?;
    let digest = retain(store, &bytes, principal).map_err(EvidenceError::Store)?;
    Ok(ArtifactRequirement {
        role: Role::ResultEvidence,
        digest,
        locator: Locator::Retained,
    })
}

/// Retain `bytes` as a namespace artifact and return its digest.
pub fn retain(store: &NamespaceStore, bytes: &[u8], principal: &str) -> Result<String, String> {
    let mut tx = store.begin().map_err(|e| e.to_string())?;
    let d = store
        .stage_artifact(&mut tx, bytes)
        .map_err(|e| e.to_string())?;
    store
        .commit(
            tx,
            CommitRequest {
                principal: principal.to_string(),
                request_digest: sha256_hex(bytes),
                events: vec![],
                ..CommitRequest::default()
            },
        )
        .map_err(|e| e.to_string())?;
    Ok(d.as_str().to_string())
}

// --- failed approaches -------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedApproach {
    pub id: String,
    pub description: String,
    /// The dependencies the failure depended on. Only these are recorded in
    /// the approach's applicability.
    pub relevant_dependencies: Vec<String>,
    /// The result that showed it failed, if one was retained.
    pub evidence: Option<String>,
}

fn record_id(id: &str) -> String {
    format!("failed-{id}")
}

fn publish_failed(
    store: &NamespaceStore,
    fa: &FailedApproach,
    scope: &WorkspaceScope,
    extra: &[(&str, &str)],
    effective_until: Option<u64>,
    principal: &str,
) -> Result<String, String> {
    let deps: BTreeMap<String, String> = fa
        .relevant_dependencies
        .iter()
        .filter_map(|d| scope.dependencies.get(d).map(|v| (d.clone(), v.clone())))
        .collect();
    let mut metadata: BTreeMap<String, String> = BTreeMap::new();
    metadata.insert(PROFILE_KEY.into(), PROFILE_VALUE.into());
    metadata.insert("branch".into(), scope.branch.clone());
    metadata.insert("learned_at_commit".into(), scope.commit.clone());
    metadata.insert(
        "relevant_dependencies".into(),
        fa.relevant_dependencies.join(","),
    );
    if let Some(e) = &fa.evidence {
        metadata.insert("evidence".into(), e.clone());
    }
    for (k, v) in extra {
        metadata.insert((*k).into(), (*v).into());
    }
    let text = fa.description.clone();
    let revision = format!(
        "r{}",
        &sha256_hex(
            format!(
                "{}|{}|{:?}|{:?}|{}",
                fa.id,
                text,
                metadata,
                effective_until,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            )
            .as_bytes()
        )[..24]
    );
    let doc = RevisionDoc {
        envelope: RevisionEnvelope {
            schema_version: SchemaVersion::default(),
            record_id: RecordId::new(record_id(&fa.id)).map_err(|e| e.to_string())?,
            revision_id: RevisionId::new(revision.clone()).map_err(|e| e.to_string())?,
            content_digest: Digest::of(text.as_bytes()),
            payload: PayloadRef::Retained {
                bytes: text.len() as u64,
            },
            authority_class: AuthorityClass {
                class: "learned-advice".into(),
                permitted_operations: BTreeSet::new(),
            },
            policy_refs: vec![],
            applicability: Applicability {
                repository: Some(scope.repository.clone()),
                dependency_versions: deps,
                effective_until,
                ..Applicability::default()
            },
            disclosure: Disclosure::default(),
            containment: Containment::default(),
            derivation: Derivation::default(),
            provenance: Provenance::default(),
            commit_position: 0,
        },
        kind: FAILED_KIND.into(),
        text,
        relationships: vec![],
        metadata,
    };
    publish_revision(store, &doc, None, principal).map_err(|e| e.to_string())?;
    Ok(revision)
}

/// Record a technique that failed, with the scope it failed under.
pub fn record_failed_approach(
    store: &NamespaceStore,
    fa: &FailedApproach,
    scope: &WorkspaceScope,
    principal: &str,
) -> Result<String, String> {
    publish_failed(store, fa, scope, &[], None, principal)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revalidation {
    /// It still fails here: its scope now includes this workspace.
    StillFails,
    /// It works here: the advice stops applying anywhere from `now` on.
    NowWorks { now: u64 },
}

/// Settle advice that needed revalidation. The record keeps its history.
pub fn revalidate_failed_approach(
    store: &NamespaceStore,
    fa: &FailedApproach,
    scope: &WorkspaceScope,
    outcome: Revalidation,
    principal: &str,
) -> Result<String, String> {
    match outcome {
        Revalidation::StillFails => publish_failed(
            store,
            fa,
            scope,
            &[("revalidated_at_commit", &scope.commit)],
            None,
            principal,
        ),
        Revalidation::NowWorks { now } => publish_failed(
            store,
            fa,
            scope,
            &[("superseded", "worked after revalidation")],
            Some(now.saturating_sub(1)),
            principal,
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum RevalidationReason {
    DependencyChanged {
        name: String,
        recorded: String,
        current: String,
    },
    BranchDiffers {
        recorded: String,
        current: String,
    },
    RepositoryDiffers,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AdviceStatus {
    Applicable,
    /// Not safe to follow or to dismiss: try it again here first.
    RevalidateFirst {
        reasons: Vec<RevalidationReason>,
    },
    /// The record constrains something this workspace does not state.
    Unresolved {
        missing: Vec<String>,
    },
    /// Retired by a revalidation that found it works.
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advice {
    pub record_id: String,
    pub revision: String,
    pub description: String,
    pub status: AdviceStatus,
}

/// Every failed approach on record, judged against the workspace as it is now.
pub fn advice(store: &NamespaceStore, scope: &WorkspaceScope, now: u64) -> Vec<Advice> {
    let ctx = ReadContext {
        repository: Some(scope.repository.clone()),
        dependency_versions: scope.dependencies.clone(),
        at: now,
        ..ReadContext::default()
    };
    let mut out = Vec::new();
    for (key, revision) in store.heads() {
        let Some(id) = key.strip_prefix("records/") else {
            continue;
        };
        let Ok(path) = ObjectPath::revision("records", id, &revision) else {
            continue;
        };
        let Ok(Some(bytes)) = store.read_object(&path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_slice::<RevisionDoc>(&bytes) else {
            continue;
        };
        if doc.kind != FAILED_KIND {
            continue;
        }
        let app = &doc.envelope.applicability;
        let recorded_branch = doc.metadata.get("branch").cloned().unwrap_or_default();
        let status = if doc.metadata.contains_key("superseded") {
            AdviceStatus::Superseded
        } else {
            let mut reasons = Vec::new();
            let mut missing = Vec::new();
            for (name, recorded) in &app.dependency_versions {
                match scope.dependencies.get(name) {
                    Some(current) if current != recorded => {
                        reasons.push(RevalidationReason::DependencyChanged {
                            name: name.clone(),
                            recorded: recorded.clone(),
                            current: current.clone(),
                        })
                    }
                    None => missing.push(name.clone()),
                    _ => {}
                }
            }
            if applies(app, &ctx) == Applies::No && app.repository != Some(scope.repository.clone())
            {
                reasons.push(RevalidationReason::RepositoryDiffers);
            }
            if !recorded_branch.is_empty() && recorded_branch != scope.branch {
                reasons.push(RevalidationReason::BranchDiffers {
                    recorded: recorded_branch,
                    current: scope.branch.clone(),
                });
            }
            if !reasons.is_empty() {
                AdviceStatus::RevalidateFirst { reasons }
            } else if !missing.is_empty() {
                AdviceStatus::Unresolved { missing }
            } else {
                AdviceStatus::Applicable
            }
        };
        out.push(Advice {
            record_id: id.to_string(),
            revision: revision.clone(),
            description: doc.text,
            status,
        });
    }
    out.sort_by(|a, b| a.record_id.cmp(&b.record_id));
    out
}
