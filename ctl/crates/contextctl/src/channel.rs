//! Channels, deliveries, replay and change notifications
//! (`ctx-channel-deliveries`, `docs/contextctl/architecture.md` §6).
//!
//! Four identifiers stay apart: the channel's `channel_id`, its
//! `channel_revision`, the `projection_revision` it publishes and the
//! `delivery_id` of one authorized rendered output. The same channel head can
//! produce different deliveries for different audiences, purposes, budgets or
//! contexts, and a variant's parameters are private: a receipt carries a salted
//! reference to them, not a digest anyone could use to probe for them.
//!
//! A delivery is retained: the rendered bytes and the manifest of evidence,
//! coverage and omissions are artifacts of the namespace, and its receipt is an
//! object of kind `deliveries`. [`replay`] returns the retained bytes only after
//! the caller's *current* access passes and only while the bytes are not
//! purged; reading the same recipe again ([`read_channel`]) always creates a new
//! delivery. Freshness, search coverage, capture coverage, delivery and adoption
//! are separate signals ([`Signals`]).

use crate::freshness::{
    pin, validate, DependencyCertificate, ExactRevision, Freshness, HeadDependency,
};
use crate::retrieval::{
    retrieve, Caller, Capabilities, Completeness, ReadContext, ReadLimits, RetrievalError,
    RetrievalRequest, RetrievalResult, RetrievedItem, SearchCoverage, Selector,
};
use crate::schema::{
    ChannelEnvelope, DeliveryEnvelope, DeliveryId, DeliveryVariant, Digest, Disclosure, Identifier,
    SchemaVersion,
};
use crate::sha256_hex;
use crate::store::{CommitRequest, NamespaceStore, ObjectPath, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

/// Version of the baseline renderer; part of every delivery's variant.
pub const ASSEMBLER_VERSION: &str = "baseline/1";

/// The distinct ways a channel operation ends other than in success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelError {
    /// Absent, or not visible to this caller: the same answer for both.
    Missing,
    Forbidden,
    Conflict(String),
    /// Applicability could not be decided from the read's context.
    ApplicabilityUnresolved,
    /// The content a current read needed is known to have changed.
    Stale,
    /// Freshness cannot be told (an expired observation, say).
    UnknownFreshness,
    /// Evidence a delivery depends on is not retained, or was withdrawn.
    UnavailableEvidence,
    Overflow {
        needed: usize,
        budget: usize,
    },
    /// The bound on pending asynchronous reads is reached.
    Overload,
    UnsupportedCapability(String),
    /// The cursor's history is gone: take a snapshot and start again.
    CursorExpired,
    /// A cursor that is not this principal's, this scope's, or valid at all.
    CursorInvalid,
    Invalid(String),
    Store(String),
}

impl std::fmt::Display for ChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChannelError::Missing => write!(f, "missing"),
            ChannelError::Forbidden => write!(f, "forbidden"),
            ChannelError::Conflict(w) => write!(f, "conflict: {w}"),
            ChannelError::ApplicabilityUnresolved => write!(f, "applicability unresolved"),
            ChannelError::Stale => write!(f, "stale"),
            ChannelError::UnknownFreshness => write!(f, "unknown freshness"),
            ChannelError::UnavailableEvidence => write!(f, "evidence unavailable"),
            ChannelError::Overflow { needed, budget } => {
                write!(
                    f,
                    "overflow: {needed} bytes needed against a budget of {budget}"
                )
            }
            ChannelError::Overload => write!(f, "overload"),
            ChannelError::UnsupportedCapability(c) => write!(f, "unsupported capability: {c}"),
            ChannelError::CursorExpired => write!(f, "cursor expired: resnapshot required"),
            ChannelError::CursorInvalid => write!(f, "cursor invalid"),
            ChannelError::Invalid(w) => write!(f, "invalid: {w}"),
            ChannelError::Store(w) => write!(f, "store: {w}"),
        }
    }
}

impl std::error::Error for ChannelError {}

impl ChannelError {
    /// The short, stable name a client switches on.
    pub fn code(&self) -> &'static str {
        match self {
            ChannelError::Missing => "missing",
            ChannelError::Forbidden => "forbidden",
            ChannelError::Conflict(_) => "conflict",
            ChannelError::ApplicabilityUnresolved => "applicability_unresolved",
            ChannelError::Stale => "stale",
            ChannelError::UnknownFreshness => "unknown_freshness",
            ChannelError::UnavailableEvidence => "unavailable_evidence",
            ChannelError::Overflow { .. } => "overflow",
            ChannelError::Overload => "overload",
            ChannelError::UnsupportedCapability(_) => "unsupported_capability",
            ChannelError::CursorExpired => "cursor_expired",
            ChannelError::CursorInvalid => "cursor_invalid",
            ChannelError::Invalid(_) => "invalid",
            ChannelError::Store(_) => "store",
        }
    }
}

impl From<StoreError> for ChannelError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::ExpectedHeadMismatch { .. } => {
                ChannelError::Conflict("the head moved".into())
            }
            StoreError::HistoryExpired { .. } => ChannelError::CursorExpired,
            other => ChannelError::Store(other.to_string()),
        }
    }
}

impl From<RetrievalError> for ChannelError {
    fn from(e: RetrievalError) -> Self {
        match e {
            RetrievalError::MissingMandatory => ChannelError::Missing,
            RetrievalError::Overflow { needed, budget } => {
                ChannelError::Overflow { needed, budget }
            }
            RetrievalError::ApplicabilityUnresolved => ChannelError::ApplicabilityUnresolved,
            RetrievalError::NotApplicable => ChannelError::Missing,
            RetrievalError::UnsupportedCapability(c) => ChannelError::UnsupportedCapability(c),
            RetrievalError::Store(w) => ChannelError::Store(w),
        }
    }
}

// --- definitions -------------------------------------------------------

/// Parse a channel's selector text: `;`-separated selectors, each one of
/// `id:a,b`, `meta:key=value`, `text:words`, `rel:from>kind>depth` or
/// `provider:name`.
pub fn parse_selector(text: &str) -> Result<Vec<Selector>, ChannelError> {
    let mut out = Vec::new();
    for part in text.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let (kind, rest) = part
            .split_once(':')
            .ok_or_else(|| ChannelError::Invalid(format!("selector {part:?} has no kind")))?;
        out.push(match kind {
            "id" => Selector::ExactId {
                ids: rest
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
            },
            "meta" => {
                let (k, v) = rest
                    .split_once('=')
                    .ok_or_else(|| ChannelError::Invalid("meta selector is key=value".into()))?;
                Selector::Metadata {
                    key: k.trim().into(),
                    value: v.trim().into(),
                }
            }
            "text" => Selector::Text {
                query: rest.trim().into(),
            },
            "rel" => {
                let mut p = rest.split('>');
                let from = p.next().unwrap_or_default().trim().to_string();
                let kind = p
                    .next()
                    .map(str::trim)
                    .filter(|k| !k.is_empty() && *k != "*")
                    .map(String::from);
                let depth = p.next().and_then(|d| d.trim().parse().ok()).unwrap_or(1);
                if from.is_empty() {
                    return Err(ChannelError::Invalid(
                        "rel selector needs a starting record".into(),
                    ));
                }
                Selector::Relationship { from, kind, depth }
            }
            "provider" => Selector::Provider {
                name: rest.trim().into(),
            },
            other => {
                return Err(ChannelError::Invalid(format!(
                    "unknown selector kind {other:?}"
                )))
            }
        });
    }
    Ok(out)
}

/// Publish a revision of a channel definition. `expected_head` is the revision
/// the caller last saw (`Some(None)`: the channel must be new).
pub fn define_channel(
    store: &NamespaceStore,
    definition: &ChannelEnvelope,
    expected_head: Option<Option<&str>>,
    principal: &str,
) -> Result<u64, ChannelError> {
    definition
        .schema_version
        .check()
        .map_err(|e| ChannelError::Invalid(e.to_string()))?;
    if let Some(selector) = &definition.selector {
        parse_selector(selector)?;
    }
    let path = ObjectPath::revision(
        "channels",
        definition.channel_id.as_str(),
        definition.channel_revision.as_str(),
    )?;
    let key = path.head_key();
    let bytes = serde_json::to_vec(definition).map_err(|e| ChannelError::Store(e.to_string()))?;
    let mut tx = store.begin()?;
    if let Err(e) = store.stage_object(&mut tx, path, &bytes) {
        store.abort(tx);
        return Err(e.into());
    }
    let mut expected = BTreeMap::new();
    if let Some(e) = expected_head {
        expected.insert(key, e.map(String::from));
    }
    Ok(store
        .commit(
            tx,
            CommitRequest {
                principal: principal.to_string(),
                request_digest: sha256_hex(&bytes),
                expected_heads: expected,
                events: vec![serde_json::json!({
                    "kind": "channel-defined",
                    "channel": definition.channel_id.as_str(),
                    "revision": definition.channel_revision.as_str(),
                })],
                ..CommitRequest::default()
            },
        )?
        .commit_seq)
}

/// The channel definition at `revision`, or at its head.
pub fn load_channel(
    store: &NamespaceStore,
    snapshot_head: impl Fn(&str) -> Option<String>,
    channel_id: &str,
    revision: Option<&str>,
) -> Result<ChannelEnvelope, ChannelError> {
    let revision = match revision {
        Some(r) => r.to_string(),
        None => snapshot_head(&format!("channels/{channel_id}")).ok_or(ChannelError::Missing)?,
    };
    let path = ObjectPath::revision("channels", channel_id, &revision)
        .map_err(|_| ChannelError::Missing)?;
    let bytes = store.read_object(&path)?.ok_or(ChannelError::Missing)?;
    serde_json::from_slice(&bytes).map_err(|e| ChannelError::Store(e.to_string()))
}

// --- signals -----------------------------------------------------------

/// What a reader can inspect, each on its own. None of them stands in for
/// another: a delivery is not an adoption, a valid checkpoint is not complete
/// capture, an index that covers everything it scanned is not a confident
/// answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Signals {
    /// The highest capture position durably acknowledged.
    pub capture_ack: Option<u64>,
    /// The capture position through which a compression covers the stream.
    pub compression_frontier: Option<u64>,
    pub validity: Option<&'static str>,
    pub observation_age_secs: Option<u64>,
    pub index_coverage: Option<SearchCoverage>,
    pub operation_state: Option<String>,
    pub delivery: Option<String>,
    /// Only a recorded adoption sets this; a delivery never does.
    pub adoption: Option<String>,
}

// --- deliveries --------------------------------------------------------

/// What a delivery's manifest keeps: evidence, coverage, omissions, and the
/// certificate that lets its validity be checked later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryManifest {
    pub items: Vec<ManifestItem>,
    pub search: SearchCoverage,
    pub completeness: Completeness,
    pub omissions: Vec<crate::retrieval::Omission>,
    pub certificate: DependencyCertificate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestItem {
    pub record_id: String,
    pub revision_id: String,
    pub content_digest: String,
    pub reason: crate::retrieval::Reason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshnessPolicy {
    /// A result that is not current at the delivery snapshot is an error.
    RequireCurrent,
    /// A result is delivered with its freshness stated.
    AllowStale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    Sync,
    /// Return a bounded operation id instead of waiting.
    Async,
}

#[derive(Debug, Clone)]
pub struct ReadRequest {
    pub channel_id: String,
    /// Read exactly this channel revision instead of the head.
    pub pinned_channel_revision: Option<String>,
    pub caller: Caller,
    pub purpose: String,
    pub tokenizer: String,
    pub context: ReadContext,
    pub budget_bytes: usize,
    pub freshness: FreshnessPolicy,
    /// The greatest commit the caller was told was durable.
    pub acknowledged: Option<u64>,
    pub mode: ReadMode,
    pub limits: ReadLimits,
    /// Unix seconds, for observation leases.
    pub now: u64,
}

/// A pending asynchronous read. The sink bounds how many may exist.
pub trait OperationSink {
    /// Request an operation for `channel_id`; `Err(Overload)` when the bound is
    /// reached. The returned id is opaque to the caller.
    fn request(&self, channel_id: &str, principal: &str) -> Result<String, ChannelError>;
}

/// The sink of a deployment with no operation runtime.
pub struct NoOperations;

impl OperationSink for NoOperations {
    fn request(&self, _: &str, _: &str) -> Result<String, ChannelError> {
        Err(ChannelError::UnsupportedCapability(
            "asynchronous reads".into(),
        ))
    }
}

/// Everything a reader is told about one delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub delivery: DeliveryEnvelope,
    /// A salted reference to the variant's private parameters.
    pub variant_ref: String,
    pub freshness: Freshness,
    pub signals: Signals,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    Delivered(Box<Receipt>),
    Operation { operation_id: String },
}

static NONCE: AtomicU64 = AtomicU64::new(1);

fn render(items: &[RetrievedItem]) -> String {
    let mut out = String::new();
    for i in items {
        out.push_str(&format!(
            "## {}@{}\n{}\n\n",
            i.record_id, i.revision_id, i.text
        ));
    }
    out
}

fn certificate_for(
    result: &RetrievalResult,
    channel: &ChannelEnvelope,
    snapshot: &crate::freshness::ReadSnapshot,
    pinned: bool,
) -> DependencyCertificate {
    let mut cert = DependencyCertificate {
        subject: format!("delivery:{}", channel.channel_id.as_str()),
        ..DependencyCertificate::default()
    };
    if pinned {
        // A read pinned to a channel revision depends on that revision, not on
        // it still being the head.
        cert.exact.push(ExactRevision {
            kind: "channels".into(),
            id: channel.channel_id.as_str().to_string(),
            revision: channel.channel_revision.as_str().to_string(),
            digest: snapshot
                .store()
                .retained_digest(&format!(
                    "channels/{}/revisions/{}.jsonl",
                    channel.channel_id.as_str(),
                    channel.channel_revision.as_str()
                ))
                .unwrap_or_default()
                .to_string(),
        });
    } else {
        cert.live_heads.push(HeadDependency {
            key: format!("channels/{}", channel.channel_id.as_str()),
            revision: Some(channel.channel_revision.as_str().to_string()),
        });
    }
    for i in result.mandatory.iter().chain(&result.optional) {
        cert.exact.push(ExactRevision {
            kind: "records".into(),
            id: i.record_id.clone(),
            revision: i.revision_id.clone(),
            digest: snapshot
                .store()
                .retained_digest(&format!(
                    "records/{}/revisions/{}.jsonl",
                    i.record_id, i.revision_id
                ))
                .unwrap_or_default()
                .to_string(),
        });
        cert.live_heads.push(HeadDependency {
            key: format!("records/{}", i.record_id),
            revision: Some(i.revision_id.clone()),
        });
    }
    cert
}

/// Read a channel: pin a snapshot at `R >= S`, select content, render it,
/// retain the delivery and return its receipt. Always a new delivery.
pub fn read_channel(
    store: &NamespaceStore,
    capabilities: &Capabilities,
    sink: &dyn OperationSink,
    req: &ReadRequest,
) -> Result<ReadOutcome, ChannelError> {
    if req.mode == ReadMode::Async {
        return sink
            .request(&req.channel_id, &req.caller.principal)
            .map(|operation_id| ReadOutcome::Operation { operation_id });
    }
    let snapshot =
        pin(store, req.acknowledged).map_err(|e| ChannelError::Conflict(e.to_string()))?;
    let channel = load_channel(
        store,
        |k| snapshot.head(k).map(String::from),
        &req.channel_id,
        req.pinned_channel_revision.as_deref(),
    )?;
    let selectors = match &channel.selector {
        Some(s) => parse_selector(s)?,
        None => Vec::new(),
    };
    let result = retrieve(
        store,
        &snapshot,
        capabilities,
        &RetrievalRequest {
            caller: req.caller.clone(),
            context: req.context.clone(),
            mandatory: channel
                .required_content
                .iter()
                .map(|r| r.id.as_str().to_string())
                .collect(),
            selectors,
            budget_bytes: req.budget_bytes,
            limits: req.limits.clone(),
        },
    )?;
    let certificate = certificate_for(
        &result,
        &channel,
        &snapshot,
        req.pinned_channel_revision.is_some(),
    );
    let freshness = validate(&snapshot, &certificate, req.now);
    match (&freshness, req.freshness) {
        (Freshness::Current, _) | (_, FreshnessPolicy::AllowStale) => {}
        (Freshness::Stale(_), FreshnessPolicy::RequireCurrent) => return Err(ChannelError::Stale),
        (Freshness::Unknown(_), FreshnessPolicy::RequireCurrent) => {
            return Err(ChannelError::UnknownFreshness)
        }
        (Freshness::Unavailable(_), FreshnessPolicy::RequireCurrent) => {
            return Err(ChannelError::UnavailableEvidence)
        }
    }
    let items: Vec<RetrievedItem> = result
        .mandatory
        .iter()
        .chain(&result.optional)
        .cloned()
        .collect();
    let rendered = render(&items);
    let manifest = DeliveryManifest {
        items: items
            .iter()
            .map(|i| ManifestItem {
                record_id: i.record_id.clone(),
                revision_id: i.revision_id.clone(),
                content_digest: i.content_digest.clone(),
                reason: i.reason.clone(),
            })
            .collect(),
        search: result.search.clone(),
        completeness: result.completeness.clone(),
        omissions: result.omissions.clone(),
        certificate,
    };
    let manifest_bytes =
        serde_json::to_vec(&manifest).map_err(|e| ChannelError::Store(e.to_string()))?;
    let variant = DeliveryVariant {
        audience: req.caller.audiences.clone(),
        purpose: Some(req.purpose.clone()),
        applicability: crate::schema::Applicability {
            repository: req.context.repository.clone(),
            commit: req.context.commit.clone(),
            product_tier: req.context.product_tier.clone(),
            environment: req.context.environment.clone(),
            dependency_versions: req.context.dependency_versions.clone(),
            effective_from: None,
            effective_until: None,
        },
        budget_tokens: Some(req.budget_bytes as u64),
        tokenizer: Some(req.tokenizer.clone()),
        assembler_version: Some(ASSEMBLER_VERSION.to_string()),
    };
    let variant_ref = store.salted_ref("v", &serde_json::to_string(&variant).unwrap_or_default());
    let delivery_id = DeliveryId::new(format!(
        "d-{}",
        &sha256_hex(
            format!(
                "{variant_ref}|{}|{}|{}",
                snapshot.current_at(),
                NONCE.fetch_add(1, Ordering::SeqCst),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            )
            .as_bytes()
        )[..24]
    ))
    .map_err(|e| ChannelError::Store(e.to_string()))?;
    let disclosure = Disclosure {
        audiences: req.caller.audiences.clone(),
        restricted_citations: Vec::new(),
    };
    let envelope = DeliveryEnvelope {
        schema_version: SchemaVersion::default(),
        delivery_id: delivery_id.clone(),
        channel_id: channel.channel_id.clone(),
        channel_revision: channel.channel_revision.clone(),
        projection_revision: crate::schema::RevisionId::new(
            sha256_hex(rendered.as_bytes())
                .chars()
                .take(32)
                .collect::<String>(),
        )
        .map_err(|e| ChannelError::Store(e.to_string()))?,
        variant,
        snapshot_position: snapshot.current_at(),
        content_digest: Digest::of(rendered.as_bytes()),
        manifest_digest: Some(Digest::of(&manifest_bytes)),
        disclosure,
    };
    // Rendered bytes and manifest are artifacts; the receipt is an object.
    let receipt_bytes =
        serde_json::to_vec(&envelope).map_err(|e| ChannelError::Store(e.to_string()))?;
    let path = ObjectPath::revision("deliveries", delivery_id.as_str(), "d1")?;
    let mut tx = store.begin()?;
    for result in [
        store
            .stage_object(&mut tx, path, &receipt_bytes)
            .map(|_| ()),
        store
            .stage_artifact(&mut tx, rendered.as_bytes())
            .map(|_| ()),
        store.stage_artifact(&mut tx, &manifest_bytes).map(|_| ()),
    ] {
        if let Err(e) = result {
            store.abort(tx);
            return Err(e.into());
        }
    }
    store.commit(
        tx,
        CommitRequest {
            principal: req.caller.principal.clone(),
            request_digest: sha256_hex(&receipt_bytes),
            events: vec![serde_json::json!({
                "kind": "delivery-recorded",
                "delivery": delivery_id.as_str(),
            })],
            ..CommitRequest::default()
        },
    )?;
    Ok(ReadOutcome::Delivered(Box::new(Receipt {
        delivery: envelope,
        variant_ref,
        freshness: freshness.clone(),
        signals: Signals {
            validity: Some(freshness.name()),
            index_coverage: Some(result.search.clone()),
            delivery: Some(delivery_id.as_str().to_string()),
            ..Signals::default()
        },
    })))
}

/// Load a delivery's receipt.
pub fn load_receipt(
    store: &NamespaceStore,
    delivery_id: &str,
) -> Result<DeliveryEnvelope, ChannelError> {
    let path =
        ObjectPath::revision("deliveries", delivery_id, "d1").map_err(|_| ChannelError::Missing)?;
    let bytes = store.read_object(&path)?.ok_or(ChannelError::Missing)?;
    serde_json::from_slice(&bytes).map_err(|e| ChannelError::Store(e.to_string()))
}

/// The retained bytes of a delivery, returned only if `caller` may still see
/// it under current policy and the bytes have not been withdrawn.
pub fn replay(
    store: &NamespaceStore,
    delivery_id: &str,
    caller: &Caller,
    current_policy: &dyn Fn(&DeliveryEnvelope) -> bool,
) -> Result<(DeliveryEnvelope, Vec<u8>), ChannelError> {
    let receipt = load_receipt(store, delivery_id)?;
    if !caller.may_see(&receipt.disclosure) {
        // Not told apart from a delivery that does not exist.
        return Err(ChannelError::Missing);
    }
    if !current_policy(&receipt) {
        return Err(ChannelError::Forbidden);
    }
    let bytes = store
        .read_artifact(&receipt.content_digest)?
        .ok_or(ChannelError::UnavailableEvidence)?;
    Ok((receipt, bytes))
}

/// Whether a delivery's manifest still holds at a fresh snapshot.
pub fn delivery_validity(
    store: &NamespaceStore,
    receipt: &DeliveryEnvelope,
    now: u64,
) -> Result<Freshness, ChannelError> {
    let digest = receipt
        .manifest_digest
        .as_ref()
        .ok_or(ChannelError::UnavailableEvidence)?;
    let bytes = store
        .read_artifact(digest)?
        .ok_or(ChannelError::UnavailableEvidence)?;
    let manifest: DeliveryManifest =
        serde_json::from_slice(&bytes).map_err(|e| ChannelError::Store(e.to_string()))?;
    let snapshot = pin(store, None).map_err(|e| ChannelError::Conflict(e.to_string()))?;
    Ok(validate(&snapshot, &manifest.certificate, now))
}

/// Capabilities, as a client would list them.
pub fn describe(capabilities: &Capabilities, providers: &[&str]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for b in crate::retrieval::BASELINE {
        out.insert((*b).to_string(), "available".to_string());
    }
    for p in providers {
        let status = match capabilities.provider(p) {
            Some(crate::retrieval::ProviderStatus::Available) => "available".to_string(),
            Some(crate::retrieval::ProviderStatus::Unavailable { failing }) => {
                format!("unavailable: failed conformance ({})", failing.join(", "))
            }
            None => "unavailable: not registered".to_string(),
        };
        out.insert(format!("provider:{p}"), status);
    }
    out
}

/// Distinct audience sets seen across deliveries are not counted for outsiders;
/// this exists so callers can build their own scope sets.
pub fn audiences(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

// --- pagination --------------------------------------------------------

/// One page of a list that is already filtered to what the caller may see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// `None` on the last page. No total is ever given.
    pub next_cursor: Option<String>,
}

fn page_cursor(store: &NamespaceStore, principal: &str, scope: &str, index: usize) -> String {
    let mask = u64::from_be_bytes({
        let h = store.salted_ref("pk", &format!("{principal}|{scope}"));
        let hex = h.trim_start_matches("pk:");
        let mut out = [0u8; 8];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u8::from_str_radix(hex.get(i * 2..i * 2 + 2).unwrap_or("00"), 16).unwrap_or(0);
        }
        out
    });
    let mac = store.salted_ref("pc", &format!("{principal}|{scope}|{index}"));
    format!("p1.{:016x}.{}", (index as u64) ^ mask, &mac[3..19])
}

fn page_index(
    store: &NamespaceStore,
    principal: &str,
    scope: &str,
    cursor: &str,
) -> Result<usize, ChannelError> {
    let mut parts = cursor.split('.');
    let (Some("p1"), Some(masked), Some(mac), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ChannelError::CursorInvalid);
    };
    let masked = u64::from_str_radix(masked, 16).map_err(|_| ChannelError::CursorInvalid)?;
    let mask = u64::from_str_radix(
        &store
            .salted_ref("pk", &format!("{principal}|{scope}"))
            .trim_start_matches("pk:")[..16],
        16,
    )
    .map_err(|_| ChannelError::CursorInvalid)?;
    let index = (masked ^ mask) as usize;
    let expected = store.salted_ref("pc", &format!("{principal}|{scope}|{index}"));
    if expected[3..19] != *mac {
        return Err(ChannelError::CursorInvalid);
    }
    Ok(index)
}

/// Page through `items`, which the caller has already filtered to what this
/// principal may see. The cursor is an index into that visible list, bound to
/// the principal and `scope`; it is not a store sequence, so what was left out
/// for others leaves no gap and no count.
pub fn paginate<T: Clone>(
    store: &NamespaceStore,
    principal: &str,
    scope: &str,
    items: &[T],
    cursor: Option<&str>,
    page_size: usize,
) -> Result<Page<T>, ChannelError> {
    let start = match cursor {
        Some(c) => page_index(store, principal, scope, c)?,
        None => 0,
    };
    let end = (start + page_size.max(1)).min(items.len());
    let slice = items.get(start..end).unwrap_or_default().to_vec();
    Ok(Page {
        items: slice,
        next_cursor: (end < items.len()).then(|| page_cursor(store, principal, scope, end)),
    })
}

/// The deliveries of `channel_id` this caller may see, oldest first, one page.
pub fn list_deliveries(
    store: &NamespaceStore,
    caller: &Caller,
    channel_id: &str,
    cursor: Option<&str>,
    page_size: usize,
) -> Result<Page<DeliveryEnvelope>, ChannelError> {
    let snapshot = store.snapshot();
    let mut visible: Vec<DeliveryEnvelope> = snapshot
        .heads()
        .keys()
        .filter_map(|k| k.strip_prefix("deliveries/"))
        .filter_map(|id| load_receipt(store, id).ok())
        .filter(|d| d.channel_id.as_str() == channel_id && caller.may_see(&d.disclosure))
        .collect();
    visible.sort_by(|a, b| {
        (a.snapshot_position, a.delivery_id.as_str())
            .cmp(&(b.snapshot_position, b.delivery_id.as_str()))
    });
    paginate(
        store,
        &caller.principal,
        &format!("deliveries:{channel_id}"),
        &visible,
        cursor,
        page_size,
    )
}

// --- evidence ----------------------------------------------------------

/// A byte range of one exact revision's retained text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRead {
    pub record_id: String,
    pub revision_id: String,
    pub content_digest: String,
    pub from: usize,
    pub to: usize,
    /// The whole payload's length, so a reader knows what the range is part of.
    pub total: usize,
    pub bytes: Vec<u8>,
}

/// Read an exact authorized revision, or a range of it. A revision that is
/// absent, withdrawn or not visible to the caller is `Missing`, all alike. A
/// visible revision whose payload is not retained is `UnavailableEvidence`. A
/// range larger than `max_bytes` is `Overflow`, never truncated.
pub fn read_evidence(
    store: &NamespaceStore,
    caller: &Caller,
    record_id: &str,
    revision_id: &str,
    range: Option<(usize, usize)>,
    max_bytes: usize,
) -> Result<EvidenceRead, ChannelError> {
    let path = ObjectPath::revision("records", record_id, revision_id)
        .map_err(|_| ChannelError::Missing)?;
    let bytes = store.read_object(&path)?.ok_or(ChannelError::Missing)?;
    let doc: crate::retrieval::RevisionDoc =
        serde_json::from_slice(&bytes).map_err(|e| ChannelError::Store(e.to_string()))?;
    if !caller.may_see(&doc.envelope.disclosure) {
        return Err(ChannelError::Missing);
    }
    if let crate::schema::PayloadRef::External {
        available: false, ..
    } = doc.envelope.payload
    {
        return Err(ChannelError::UnavailableEvidence);
    }
    let data = doc.text.as_bytes();
    let (from, to) = range.unwrap_or((0, data.len()));
    if from > to || to > data.len() {
        return Err(ChannelError::Invalid(
            "the range lies outside the payload".into(),
        ));
    }
    if to - from > max_bytes {
        return Err(ChannelError::Overflow {
            needed: to - from,
            budget: max_bytes,
        });
    }
    Ok(EvidenceRead {
        record_id: record_id.to_string(),
        revision_id: revision_id.to_string(),
        content_digest: doc.envelope.content_digest.as_str().to_string(),
        from,
        to,
        total: data.len(),
        bytes: data[from..to].to_vec(),
    })
}
