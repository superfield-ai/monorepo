//! The envelopes (architecture §3, §6, §12.1). Each is versioned data; none
//! carries runtime state or decides anything by itself.

use super::ids::*;
use super::{SchemaError, SCHEMA_VERSION, SUPPORTED_SEMANTICS};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Which schema wrote an envelope and which semantics it requires a reader
/// to implement. `required_semantics` is how a newer writer refuses an older
/// reader by name rather than by silent misreading (architecture §12.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaVersion {
    pub version: u32,
    #[serde(default)]
    pub required_semantics: Vec<String>,
}

impl Default for SchemaVersion {
    fn default() -> Self {
        SchemaVersion {
            version: SCHEMA_VERSION,
            required_semantics: Vec::new(),
        }
    }
}

impl SchemaVersion {
    /// Refuse a version or a required semantic this build cannot honour.
    pub fn check(&self) -> Result<(), SchemaError> {
        if self.version != SCHEMA_VERSION {
            return Err(SchemaError::UnsupportedSchemaVersion {
                version: self.version,
                supported: SCHEMA_VERSION,
            });
        }
        let unknown: Vec<String> = self
            .required_semantics
            .iter()
            .filter(|s| !SUPPORTED_SEMANTICS.contains(&s.as_str()))
            .cloned()
            .collect();
        if unknown.is_empty() {
            Ok(())
        } else {
            Err(SchemaError::UnsupportedRequiredSemantics { required: unknown })
        }
    }
}

/// A SHA-256 digest of exact bytes: 64 lowercase hex characters. Verifies
/// content; never a public name and never proof of authorization.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Digest(String);

impl Digest {
    pub fn new(value: impl Into<String>) -> Result<Self, SchemaError> {
        let value = value.into();
        let ok = value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if ok {
            Ok(Digest(value))
        } else {
            Err(SchemaError::InvalidDigest { value })
        }
    }

    /// The digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        Digest(crate::sha256_hex(bytes))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Digest::new(String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

// --- The five independent dimensions (architecture §3.1) ---

/// Who may do what to a record: a configured class name (`human-controlled`,
/// `reference`, `canonical`, `synthetic`, ...) and the operations it grants.
/// Promotion between classes is a guarded transition, never a side effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityClass {
    pub class: String,
    #[serde(default)]
    pub permitted_operations: BTreeSet<String>,
}

/// Who may see a result: the server-assigned disclosure envelope and the
/// citations that must stay restricted. Independent of authority: canonical
/// content can be secret, synthetic content public.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Disclosure {
    #[serde(default)]
    pub audiences: BTreeSet<String>,
    #[serde(default)]
    pub restricted_citations: Vec<Scoped<RevisionId>>,
}

/// Where a record applies: repository, commit, dependency version, product
/// tier, environment and an effective-time interval. Evaluated at the read
/// snapshot; a newer record cannot override an older release's by age alone.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Applicability {
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub dependency_versions: BTreeMap<String, String>,
    #[serde(default)]
    pub product_tier: Option<String>,
    #[serde(default)]
    pub environment: Option<String>,
    /// Unix seconds; `None` means unbounded on that side.
    #[serde(default)]
    pub effective_from: Option<u64>,
    #[serde(default)]
    pub effective_until: Option<u64>,
}

/// Which domains a record belongs to. Membership grants no access.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Containment {
    #[serde(default)]
    pub domains: BTreeSet<String>,
}

/// What a revision was derived from: its parents within the record and the
/// exact revisions it cites, which may be in other namespaces. Immutable once
/// published; the live dependency map is a different structure.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Derivation {
    #[serde(default)]
    pub parents: Vec<RevisionId>,
    #[serde(default)]
    pub cites: Vec<Scoped<RevisionId>>,
    /// Named transformation, if a generator produced this revision.
    #[serde(default)]
    pub transformation: Option<String>,
}

/// Who produced a revision and when, by the service's reckoning.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Provenance {
    /// Assigned by the service from resolved authority; a request cannot set it.
    #[serde(default)]
    pub principal: Option<String>,
    #[serde(default)]
    pub producer: Option<String>,
    #[serde(default)]
    pub observed_at: Option<u64>,
    #[serde(default)]
    pub recorded_at: Option<u64>,
}

/// Where a revision's bytes are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PayloadRef {
    /// Retained bytes under the namespace, verified by `content_digest`.
    Retained { bytes: u64 },
    /// An external artifact; availability is explicit, not assumed.
    External { uri: String, available: bool },
}

// --- Envelopes ---

/// A record: stable identity, kind, schema and the dimensions that do not
/// change per revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordEnvelope {
    pub schema_version: SchemaVersion,
    pub record_id: RecordId,
    pub kind: String,
    pub record_schema: String,
    pub authority_class: AuthorityClass,
    pub containment: Containment,
    pub disclosure: Disclosure,
    /// The current head, if any revision has been published.
    #[serde(default)]
    pub head: Option<RevisionId>,
}

/// One immutable published version of a record (architecture §3's envelope
/// fields, by name). `commit_position` is assigned by the service and never
/// chosen by a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionEnvelope {
    pub schema_version: SchemaVersion,
    pub record_id: RecordId,
    pub revision_id: RevisionId,
    pub content_digest: Digest,
    pub payload: PayloadRef,
    pub authority_class: AuthorityClass,
    #[serde(default)]
    pub policy_refs: Vec<PolicyId>,
    pub applicability: Applicability,
    pub disclosure: Disclosure,
    pub containment: Containment,
    pub derivation: Derivation,
    pub provenance: Provenance,
    pub commit_position: u64,
}

/// Captured bytes or a pinned external reference. An upstream change is a new
/// source revision, never an edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceEnvelope {
    pub schema_version: SchemaVersion,
    pub source_id: SourceId,
    pub record_id: RecordId,
    pub content_digest: Digest,
    pub payload: PayloadRef,
    #[serde(default)]
    pub observed_at: Option<u64>,
    #[serde(default)]
    pub observation_evidence: Option<String>,
}

/// Versioned rules. The predicate language is restricted and typed
/// (architecture §3.1); here it is opaque data the validator interprets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEnvelope {
    pub schema_version: SchemaVersion,
    pub policy_id: PolicyId,
    pub policy_revision: RevisionId,
    pub administrator_scope: String,
    pub rules: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SectionKind {
    Literal,
    Reference,
    Curated,
    Generated,
}

/// One section of a template: a stable id, its kind and who may edit it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateSection {
    pub section_id: String,
    pub kind: SectionKind,
    pub required: bool,
    #[serde(default)]
    pub editors: BTreeSet<String>,
    #[serde(default)]
    pub input_selector: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateEnvelope {
    pub schema_version: SchemaVersion,
    pub template_id: TemplateId,
    pub template_revision: RevisionId,
    pub sections: Vec<TemplateSection>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionLifecycle {
    Ephemeral,
    Pinned,
    Maintained,
}

/// A generated artifact: which template revision rendered it, the section
/// values' digests, and the dependency certificate it was validated against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionEnvelope {
    pub schema_version: SchemaVersion,
    pub projection_id: ProjectionId,
    pub projection_revision: RevisionId,
    pub lifecycle: ProjectionLifecycle,
    #[serde(default)]
    pub template: Option<Scoped<TemplateId>>,
    #[serde(default)]
    pub template_revision: Option<RevisionId>,
    /// Section id to the digest of its value.
    #[serde(default)]
    pub sections: BTreeMap<String, Digest>,
    /// The exact heads and selector memberships this projection is current for.
    #[serde(default)]
    pub dependency_certificate: Vec<Scoped<RevisionId>>,
    pub output_digest: Digest,
    pub disclosure: Disclosure,
    pub derivation: Derivation,
}

/// A stable address whose definition is versioned; request variants never
/// mutate it (architecture §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelEnvelope {
    pub schema_version: SchemaVersion,
    pub channel_id: ChannelId,
    pub channel_revision: RevisionId,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub template: Option<Scoped<TemplateId>>,
    #[serde(default)]
    pub required_content: Vec<Scoped<RecordId>>,
    pub delivery_policy: String,
    /// The projection revisions this channel revision has published.
    #[serde(default)]
    pub publications: Vec<RevisionId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Accepted,
    Rejected,
    Superseded,
    Withdrawn,
}

/// A candidate change against a named base, with the evidence and approvals
/// its target's authority requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalEnvelope {
    pub schema_version: SchemaVersion,
    pub proposal_id: ProposalId,
    pub target: Scoped<RecordId>,
    #[serde(default)]
    pub base_revisions: Vec<RevisionId>,
    pub candidate_digest: Digest,
    #[serde(default)]
    pub evidence: Vec<Scoped<RevisionId>>,
    #[serde(default)]
    pub required_approvals: BTreeSet<String>,
    #[serde(default)]
    pub approvals: BTreeSet<String>,
    pub status: ProposalStatus,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
}

/// What made one delivery different from another at the same channel head.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeliveryVariant {
    #[serde(default)]
    pub audience: BTreeSet<String>,
    #[serde(default)]
    pub purpose: Option<String>,
    pub applicability: Applicability,
    #[serde(default)]
    pub budget_tokens: Option<u64>,
    #[serde(default)]
    pub tokenizer: Option<String>,
    #[serde(default)]
    pub assembler_version: Option<String>,
}

/// One authorized rendered output: an immutable receipt (architecture §6's
/// four distinct identifiers are all present).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryEnvelope {
    pub schema_version: SchemaVersion,
    pub delivery_id: DeliveryId,
    pub channel_id: ChannelId,
    pub channel_revision: RevisionId,
    pub projection_revision: RevisionId,
    pub variant: DeliveryVariant,
    /// The namespace commit the read linearized at (architecture §5).
    pub snapshot_position: u64,
    /// The digest of the rendered output.
    pub content_digest: Digest,
    /// The digest of the manifest of evidence, coverage and omissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<Digest>,
    pub disclosure: Disclosure,
}

/// A delivery's use and what came of it (architecture §11.4): separate from
/// the delivery itself so use, action, outcome and evaluation stay distinct
/// records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeReference {
    pub schema_version: SchemaVersion,
    pub outcome_id: OutcomeId,
    pub delivery_id: DeliveryId,
    #[serde(default)]
    pub external_action: Option<String>,
    #[serde(default)]
    pub observed_outcome: Option<String>,
    #[serde(default)]
    pub proposed_change: Option<Scoped<ProposalId>>,
    #[serde(default)]
    pub evaluation: Option<String>,
}

/// Everything one namespace holds, as a validatable document. The store is
/// not this struct; this is the shape a store's contents are checked and
/// exported as.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NamespaceDocument {
    pub schema_version: SchemaVersion,
    pub namespace: Option<NamespaceId>,
    #[serde(default)]
    pub records: Vec<RecordEnvelope>,
    #[serde(default)]
    pub revisions: Vec<RevisionEnvelope>,
    #[serde(default)]
    pub sources: Vec<SourceEnvelope>,
    #[serde(default)]
    pub policies: Vec<PolicyEnvelope>,
    #[serde(default)]
    pub templates: Vec<TemplateEnvelope>,
    #[serde(default)]
    pub projections: Vec<ProjectionEnvelope>,
    #[serde(default)]
    pub channels: Vec<ChannelEnvelope>,
    #[serde(default)]
    pub proposals: Vec<ProposalEnvelope>,
    #[serde(default)]
    pub deliveries: Vec<DeliveryEnvelope>,
    #[serde(default)]
    pub outcomes: Vec<OutcomeReference>,
}

impl NamespaceDocument {
    /// Refuse the document by name for the first of: an unsupported schema
    /// version or required semantic; two entities of one kind sharing an
    /// identity with different content; a revision whose record is absent;
    /// an evidence graph with a missing parent, a forward reference or a
    /// cycle. Identifiers were validated when they were deserialized.
    pub fn validate(&self) -> Result<(), SchemaError> {
        self.schema_version.check()?;
        for r in &self.revisions {
            r.schema_version.check()?;
        }
        unique(
            "record",
            self.records.iter().map(|r| (r.record_id.as_str(), r)),
        )?;
        unique(
            "revision",
            self.revisions.iter().map(|r| (r.revision_id.as_str(), r)),
        )?;
        unique(
            "source",
            self.sources.iter().map(|s| (s.source_id.as_str(), s)),
        )?;
        unique(
            "policy",
            self.policies.iter().map(|p| (p.policy_id.as_str(), p)),
        )?;
        unique(
            "template",
            self.templates.iter().map(|t| (t.template_id.as_str(), t)),
        )?;
        unique(
            "projection",
            self.projections
                .iter()
                .map(|p| (p.projection_revision.as_str(), p)),
        )?;
        unique(
            "channel",
            self.channels
                .iter()
                .map(|c| (c.channel_revision.as_str(), c)),
        )?;
        unique(
            "proposal",
            self.proposals.iter().map(|p| (p.proposal_id.as_str(), p)),
        )?;
        unique(
            "delivery",
            self.deliveries.iter().map(|d| (d.delivery_id.as_str(), d)),
        )?;
        unique(
            "outcome",
            self.outcomes.iter().map(|o| (o.outcome_id.as_str(), o)),
        )?;

        let records: BTreeSet<&str> = self.records.iter().map(|r| r.record_id.as_str()).collect();
        for r in &self.revisions {
            if !records.contains(r.record_id.as_str()) {
                return Err(SchemaError::MissingRecord {
                    revision: r.revision_id.to_string(),
                    record: r.record_id.to_string(),
                });
            }
        }
        super::graphs::EvidenceDag::from_revisions(&self.revisions).validate()
    }
}

/// Two entities with one identity are fine only when they are the same
/// entity; equal identity with different content is a conflict, named.
fn unique<'a, T: PartialEq + 'a>(
    kind: &'static str,
    items: impl Iterator<Item = (&'a str, &'a T)>,
) -> Result<(), SchemaError> {
    let mut seen: BTreeMap<&str, &T> = BTreeMap::new();
    for (id, item) in items {
        match seen.get(id) {
            Some(prior) if *prior != item => {
                return Err(SchemaError::DuplicateIdentity {
                    kind,
                    id: id.to_string(),
                })
            }
            Some(_) => {}
            None => {
                seen.insert(id, item);
            }
        }
    }
    Ok(())
}
