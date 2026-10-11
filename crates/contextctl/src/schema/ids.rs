//! Namespace-scoped identifiers. Opaque names, never paths and never proof of
//! authorization (architecture §3).

use super::SchemaError;
use serde::{Deserialize, Serialize};

/// The longest identifier this build accepts, in bytes.
pub const MAX_IDENTIFIER_LEN: usize = 128;

/// Check an identifier the way every newtype below does. Allowed: ASCII
/// letters, digits, `.`, `_`, `-`, at most [`MAX_IDENTIFIER_LEN`] bytes, not
/// starting with `.`. Refused by name: separators (`/`, `\`), `..`, `:` (a
/// drive or scheme), control characters and anything non-ASCII — the set that
/// would let an identifier be read as a path by a store that maps identities
/// to files.
pub fn validate_identifier(kind: &'static str, value: &str) -> Result<(), SchemaError> {
    let refuse = |why: &'static str| SchemaError::InvalidIdentifier {
        kind,
        value: value.to_string(),
        why,
    };
    if value.is_empty() {
        return Err(refuse("empty"));
    }
    if value.len() > MAX_IDENTIFIER_LEN {
        return Err(refuse("longer than 128 bytes"));
    }
    if value.starts_with('.') {
        return Err(refuse("starts with a dot"));
    }
    if value.contains("..") {
        return Err(refuse("contains `..`"));
    }
    if let Some(bad) = value
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
    {
        return Err(refuse(match bad {
            '/' | '\\' => "contains a path separator",
            ':' => "contains a colon",
            c if c.is_ascii_control() => "contains a control character",
            c if !c.is_ascii() => "contains a non-ASCII character",
            _ => "contains a character outside [A-Za-z0-9._-]",
        }));
    }
    Ok(())
}

/// One kind of identifier with its own type, so a channel id cannot be handed
/// where a record id is expected.
pub trait Identifier: Sized + Clone + std::fmt::Debug + PartialEq + Eq + std::hash::Hash {
    /// The name validation errors use for this kind.
    const KIND: &'static str;
    /// Validate and wrap.
    fn new(value: impl Into<String>) -> Result<Self, SchemaError>;
    fn as_str(&self) -> &str;
}

macro_rules! identifier {
    ($name:ident, $kind:literal, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl Identifier for $name {
            const KIND: &'static str = $kind;
            fn new(value: impl Into<String>) -> Result<Self, SchemaError> {
                let value = value.into();
                validate_identifier($kind, &value)?;
                Ok($name(value))
            }
            fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(d)?;
                $name::new(raw).map_err(serde::de::Error::custom)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

identifier!(
    NamespaceId,
    "namespace",
    "The unit of publication order, custody, export and recovery."
);
identifier!(
    StreamId,
    "stream",
    "One capture stream: the accepted-store order of events for a task (§8.1)."
);
identifier!(
    ProducerId,
    "producer",
    "One event producer; with a session incarnation and sequence it names an event."
);
identifier!(
    RecordId,
    "record",
    "A stable record identity; content lives in its revisions."
);
identifier!(
    RevisionId,
    "revision",
    "One immutable published version of a record."
);
identifier!(
    SourceId,
    "source",
    "Captured bytes or a pinned external reference."
);
identifier!(
    PolicyId,
    "policy",
    "Versioned access, transition and evidence rules."
);
identifier!(TemplateId, "template", "A projection template.");
identifier!(
    ProjectionId,
    "projection",
    "A generated artifact's stable identity."
);
identifier!(
    ChannelId,
    "channel",
    "A stable address that resolves to published projections."
);
identifier!(
    ProposalId,
    "proposal",
    "A candidate change awaiting authority."
);
identifier!(DeliveryId, "delivery", "One authorized rendered output.");
identifier!(
    OutcomeId,
    "outcome",
    "A delivery's use, action and observed outcome."
);
identifier!(
    OperationId,
    "operation",
    "A durable context operation, owned by the runtime."
);

/// An identity qualified by the namespace it belongs to. Cross-namespace
/// references always travel in this form, so two namespaces may each hold a
/// `record-7` without the two ever being confused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Scoped<I> {
    pub namespace: NamespaceId,
    pub id: I,
}

impl<I: Identifier> Scoped<I> {
    pub fn new(namespace: NamespaceId, id: I) -> Self {
        Scoped { namespace, id }
    }
}
