//! The durable domain model (`ctx-domain-model`): versioned, namespace-scoped
//! identities and envelopes for everything the contextctl architecture
//! (`docs/contextctl/architecture.md` §3, §6, §12.1) publishes, and nothing
//! that executes.
//!
//! This is the `contextctl-schema` module of architecture §15: pure data and
//! pure validation. It depends on `serde`, `serde_json` and `sha2` only —
//! never on workctl, forgectl, a vendor SDK or the flowd executable — and it
//! holds no store, no network and no execution state. The durable operation
//! runtime shares three small envelopes with it ([`runtime`]) and keeps its
//! own progress records on its own side of that line.
//!
//! Five dimensions stay independent on every record: authority
//! ([`AuthorityClass`]), confidentiality ([`Disclosure`]), applicability
//! ([`Applicability`]), containment ([`Containment`]) and derivation
//! ([`Derivation`]). Three relationship structures stay separate
//! ([`graphs`]): the immutable evidence DAG, the live dependency map and the
//! trigger graph, so a `C1 → S1 → proposal → C2` history is finite evidence
//! and never mistaken for a refresh loop.
//!
//! Validation refuses, by name: unsupported required semantics, duplicate
//! identities that disagree, identifiers that could traverse a path, and
//! revision graphs with cycles or references to the future. Canonical
//! serialization ([`canonical`]) is deterministic — sorted keys, integers
//! only, one byte sequence per value — so digests are comparable across
//! builds and hosts.

pub mod authority;
mod canonical;
mod envelope;
mod graphs;
mod ids;
mod runtime;

pub use canonical::{canonical_digest, canonical_json};
pub use envelope::{
    Applicability, AuthorityClass, ChannelEnvelope, Containment, DeliveryEnvelope, DeliveryVariant,
    Derivation, Digest, Disclosure, NamespaceDocument, OutcomeReference, PayloadRef,
    PolicyEnvelope, ProjectionEnvelope, ProjectionLifecycle, ProposalEnvelope, ProposalStatus,
    Provenance, RecordEnvelope, RevisionEnvelope, SchemaVersion, SectionKind, SourceEnvelope,
    TemplateEnvelope, TemplateSection,
};
pub use graphs::{
    Dependency, DependencyTarget, EvidenceDag, LiveDependencyMap, RevisionNode, TriggerGraph,
    TriggerLimits, TriggerRule,
};
pub use ids::{
    validate_identifier, ChannelId, DeliveryId, Identifier, NamespaceId, OperationId, OutcomeId,
    PolicyId, ProducerId, ProjectionId, ProposalId, RecordId, RevisionId, Scoped, SourceId,
    StreamId, TemplateId,
};
pub use runtime::{NamespaceRef, OperationRef, PinnedSnapshot};

/// The schema version every envelope in this build writes and reads.
pub const SCHEMA_VERSION: u32 = 1;

/// Required semantics this build implements. An envelope that *requires* a
/// semantic outside this list is refused before anything reads it: a reader
/// that silently accepted a guarantee it does not implement would publish
/// under rules it never applied (architecture §12.1).
pub const SUPPORTED_SEMANTICS: &[&str] = &[
    "namespace-scoped-identity",
    "immutable-revisions",
    "evidence-dag",
    "independent-dimensions",
    "canonical-json-v1",
];

/// Why a value was refused. Every variant names the thing, not just the kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaError {
    /// An identifier that is empty, too long, carries characters outside the
    /// allowed set, or could be read as a path (`..`, separators, a leading
    /// dot or a drive/scheme colon).
    InvalidIdentifier {
        kind: &'static str,
        value: String,
        why: &'static str,
    },
    /// The envelope requires a semantic this build does not implement.
    UnsupportedRequiredSemantics { required: Vec<String> },
    /// The schema version is one this build cannot read.
    UnsupportedSchemaVersion { version: u32, supported: u32 },
    /// Two entities carry one identity with different content.
    DuplicateIdentity { kind: &'static str, id: String },
    /// A revision references a parent that is not in the document.
    MissingParent { revision: String, parent: String },
    /// A revision references a parent published at or after itself.
    ForwardReference { revision: String, parent: String },
    /// The evidence DAG is not a DAG.
    RevisionCycle { through: Vec<String> },
    /// A revision names a record the document does not define.
    MissingRecord { revision: String, record: String },
    /// A digest is not 64 lowercase hex characters.
    InvalidDigest { value: String },
    /// A number that is not an integer; canonical JSON has no floats.
    NonIntegerNumber { at: String },
    /// A trigger-graph cycle with no bound on it.
    UnboundedTriggerCycle { through: Vec<String> },
    /// Serialization itself failed; carries serde's message.
    Serialization(String),
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SchemaError::InvalidIdentifier { kind, value, why } => {
                write!(f, "invalid {kind} identifier {value:?}: {why}")
            }
            SchemaError::UnsupportedRequiredSemantics { required } => write!(
                f,
                "required semantics not implemented by this build: {}",
                required.join(", ")
            ),
            SchemaError::UnsupportedSchemaVersion { version, supported } => {
                write!(
                    f,
                    "schema version {version} is not readable by this build (supports {supported})"
                )
            }
            SchemaError::DuplicateIdentity { kind, id } => {
                write!(
                    f,
                    "two {kind} entities carry identity {id:?} with different content"
                )
            }
            SchemaError::MissingParent { revision, parent } => {
                write!(
                    f,
                    "revision {revision} cites parent {parent}, which is not in the document"
                )
            }
            SchemaError::ForwardReference { revision, parent } => write!(
                f,
                "revision {revision} cites parent {parent}, which was published at or after it"
            ),
            SchemaError::RevisionCycle { through } => {
                write!(
                    f,
                    "the evidence graph has a cycle through {}",
                    through.join(" -> ")
                )
            }
            SchemaError::MissingRecord { revision, record } => {
                write!(
                    f,
                    "revision {revision} belongs to record {record}, which is not in the document"
                )
            }
            SchemaError::InvalidDigest { value } => {
                write!(f, "digest {value:?} is not 64 lowercase hex characters")
            }
            SchemaError::NonIntegerNumber { at } => {
                write!(f, "canonical JSON admits integers only; {at} is not one")
            }
            SchemaError::UnboundedTriggerCycle { through } => write!(
                f,
                "the trigger graph cycles through {} with no depth, work or retry limit",
                through.join(" -> ")
            ),
            SchemaError::Serialization(why) => write!(f, "serialization failed: {why}"),
        }
    }
}

impl std::error::Error for SchemaError {}
