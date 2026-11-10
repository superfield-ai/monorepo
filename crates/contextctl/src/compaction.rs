//! Bounded compaction of a capture stream (`ctx-bounded-compaction`,
//! `docs/contextctl/architecture.md` §§8.1, 8.2).
//!
//! A compaction fixes a stream prefix `P` and the policy and selector snapshots
//! it runs under ([`freeze`]). Everything it does after that is a function of
//! that frozen input, so later capture cannot change it and a delayed event,
//! which takes a later capture position, cannot hide behind it.
//!
//! **Deterministic extraction first.** Operational facts (goals, constraints,
//! pending and completed effects, identifiers, sources, policy exceptions,
//! failures, negations, uncertainty, claims and their resolutions) are lifted out
//! of the events by line, in capture order, and carried verbatim to the end. A
//! model never gets to rephrase them, so they cannot be softened, merged away or
//! turned into a claim of success.
//!
//! **Then a bounded hierarchical reduction** of what is left (narrative) through
//! immutable chunks: each chunk, then groups of at most `max_fan_in` summaries,
//! up to one root. A [`Reducer`] produces each summary; the engine, not the
//! reducer, computes what a summary covers, and refuses any output that invents
//! an evidence anchor, resolves a contradiction or reports a verified result
//! without evidence. Calls, tokens, time and cost are metered against fixed
//! limits; running out is an explicit overflow, never a quiet truncation. A
//! summary is never described as semantically lossless: loss the engine can see
//! (a negation in the input that the output no longer carries) is flagged.
//!
//! **Coverage is exact.** The manifest partitions every accepted event through
//! `P` into incorporated or explicitly excluded, with the source-sequence gaps and
//! the effects still unresolved. [`compact`] verifies the partition before it
//! returns a [`Checkpoint`].
//!
//! **Checkpoints advance by compare-and-swap** ([`advance_checkpoint`]) and never
//! regress: a later append does not invalidate a completed prefix, a correction
//! to something inside it or a changed policy does ([`validity`]).

use crate::capture::{CaptureStream, StoredEvent};
use crate::sha256_hex;
use crate::store::{CommitRequest, NamespaceStore, ObjectPath, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

// --- exact position sets -----------------------------------------------

/// A set of capture positions as disjoint inclusive ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeSet(BTreeMap<u64, u64>);

impl RangeSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn single(n: u64) -> Self {
        let mut r = Self::new();
        r.insert(n, n);
        r
    }

    pub fn span(from: u64, to: u64) -> Self {
        let mut r = Self::new();
        if from <= to {
            r.insert(from, to);
        }
        r
    }

    pub fn insert(&mut self, from: u64, to: u64) {
        let (mut from, mut to) = (from, to);
        let overlapping: Vec<(u64, u64)> = self
            .0
            .range(..=to.saturating_add(1))
            .filter(|(_, &e)| e.saturating_add(1) >= from)
            .map(|(&s, &e)| (s, e))
            .collect();
        for (s, e) in overlapping {
            self.0.remove(&s);
            from = from.min(s);
            to = to.max(e);
        }
        self.0.insert(from, to);
    }

    pub fn union(&self, other: &RangeSet) -> RangeSet {
        let mut out = self.clone();
        for (&s, &e) in &other.0 {
            out.insert(s, e);
        }
        out
    }

    pub fn contains(&self, n: u64) -> bool {
        self.0.range(..=n).next_back().is_some_and(|(_, &e)| e >= n)
    }

    pub fn count(&self) -> u64 {
        self.0.iter().map(|(&s, &e)| e - s + 1).sum()
    }

    pub fn ranges(&self) -> Vec<(u64, u64)> {
        self.0.iter().map(|(&s, &e)| (s, e)).collect()
    }

    pub fn intersects(&self, other: &RangeSet) -> bool {
        self.0.iter().any(|(&s, &e)| {
            other
                .0
                .range(..=e)
                .next_back()
                .is_some_and(|(_, &oe)| oe >= s)
        })
    }
}

// --- facts -------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactKind {
    Goal,
    Constraint,
    PendingEffect,
    CompletedEffect,
    Id,
    Source,
    PolicyException,
    Failure,
    Negation,
    Uncertain,
    Claim,
    Resolved,
    Corrects,
}

impl FactKind {
    fn from_prefix(prefix: &str) -> Option<Self> {
        Some(match prefix {
            "goal" => FactKind::Goal,
            "constraint" => FactKind::Constraint,
            "pending-effect" => FactKind::PendingEffect,
            "completed-effect" => FactKind::CompletedEffect,
            "id" => FactKind::Id,
            "source" => FactKind::Source,
            "exception" => FactKind::PolicyException,
            "failed" => FactKind::Failure,
            "not" => FactKind::Negation,
            "uncertain" => FactKind::Uncertain,
            "claim" => FactKind::Claim,
            "resolved" => FactKind::Resolved,
            "corrects" | "retracts" => FactKind::Corrects,
            _ => return None,
        })
    }
}

/// Where a statement came from: a capture position and the digest of the event
/// that held it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Anchor {
    pub capture_pos: u64,
    pub event_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    pub kind: FactKind,
    pub text: String,
    pub anchor: Anchor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NarrativeLine {
    pub anchor: Anchor,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extraction {
    pub facts: Vec<Fact>,
    pub narrative: Vec<NarrativeLine>,
    /// Positions of events that held nothing recognisable and nothing to reduce.
    pub empty: Vec<u64>,
}

/// Lift the facts out of `events` and leave the narrative. Deterministic: the
/// same events always give the same extraction in the same order.
pub fn extract(events: &[StoredEvent]) -> Extraction {
    let mut out = Extraction::default();
    for e in events {
        let Some(bytes) = &e.payload else { continue };
        let text = String::from_utf8_lossy(bytes);
        let anchor = Anchor {
            capture_pos: e.positions.capture_pos,
            event_digest: e.payload_digest.clone(),
        };
        let mut produced = false;
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            produced = true;
            match line.split_once(':').and_then(|(p, rest)| {
                FactKind::from_prefix(&p.trim().to_ascii_lowercase()).map(|k| (k, rest.trim()))
            }) {
                Some((kind, rest)) => out.facts.push(Fact {
                    kind,
                    text: rest.to_string(),
                    anchor: anchor.clone(),
                }),
                None => out.narrative.push(NarrativeLine {
                    anchor: anchor.clone(),
                    text: line.to_string(),
                }),
            }
        }
        if !produced {
            out.empty.push(anchor.capture_pos);
        }
    }
    out
}

fn tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4)
}

// --- the frozen input --------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exclusion {
    pub capture_pos: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapView {
    pub producer: String,
    pub incarnation: u64,
    pub after: u64,
    pub before: u64,
}

/// A stream prefix and the snapshots a compaction runs under. Nothing captured
/// after `prefix` is in it.
#[derive(Debug, Clone)]
pub struct FrozenInput {
    pub stream: String,
    pub prefix: u64,
    pub policy_digest: String,
    pub selector_digest: String,
    pub events: Vec<StoredEvent>,
    pub excluded: Vec<Exclusion>,
    pub gaps: Vec<GapView>,
}

/// Freeze `stream` through capture position `prefix`. `select` returns
/// `Some(reason)` for an event the selector or policy excludes; the exclusion is
/// recorded, never silent. An event whose payload cannot be read is excluded as
/// unavailable.
pub fn freeze(
    stream: &CaptureStream<'_>,
    prefix: u64,
    policy_digest: &str,
    selector_digest: &str,
    select: &dyn Fn(&StoredEvent) -> Option<String>,
) -> Result<FrozenInput, CompactionError> {
    let cov = stream.coverage();
    if prefix == 0 || prefix > cov.accepted {
        return Err(CompactionError::PrefixNotAccepted {
            asked: prefix,
            accepted: cov.accepted,
        });
    }
    let all = stream.read_events(1, prefix);
    let mut events = Vec::new();
    let mut excluded = Vec::new();
    for e in all {
        let pos = e.positions.capture_pos;
        if e.payload.is_none() {
            excluded.push(Exclusion {
                capture_pos: pos,
                reason: "payload unavailable".into(),
            });
        } else if let Some(reason) = select(&e) {
            excluded.push(Exclusion {
                capture_pos: pos,
                reason,
            });
        } else {
            events.push(e);
        }
    }
    Ok(FrozenInput {
        stream: cov.stream.to_string(),
        prefix,
        policy_digest: policy_digest.to_string(),
        selector_digest: selector_digest.to_string(),
        events,
        excluded,
        gaps: cov
            .gaps
            .iter()
            .map(|g| GapView {
                producer: g.producer.to_string(),
                incarnation: g.incarnation,
                after: g.after,
                before: g.before,
            })
            .collect(),
    })
}

// --- reduction ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelIdentity {
    pub name: String,
    pub version: String,
}

/// What a reducer is handed: narrative lines (level 0) or the summaries of the
/// level below.
pub enum ReducePart<'a> {
    Narrative(&'a [NarrativeLine]),
    Summary(&'a SummaryNode),
}

pub struct ReduceInput<'a> {
    pub level: u32,
    pub parts: Vec<ReducePart<'a>>,
}

/// What a reducer returns. Everything beyond `text` is a *claim* the engine
/// checks against the inputs.
#[derive(Debug, Clone, Default)]
pub struct ReduceOutput {
    pub text: String,
    pub anchors: Vec<Anchor>,
    /// Cost the reducer reports, in the operation plan's units.
    pub cost_units: u64,
    /// Contradiction topics the reducer asserts it resolved.
    pub resolved_topics: Vec<String>,
    /// Effect ids the reducer asserts completed and verified.
    pub verified_effects: Vec<String>,
}

pub trait Reducer {
    fn identity(&self) -> ModelIdentity;
    fn reduce(&self, input: &ReduceInput<'_>) -> Result<ReduceOutput, String>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LossFlag {
    /// The input carried a negation or a failure and the summary no longer does.
    NegationNotCarried,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryNode {
    /// The digest of this node's content: its identity and its reuse key.
    pub id: String,
    pub level: u32,
    /// Exactly the capture positions of the narrative this subtree reduced.
    pub covers: RangeSet,
    pub text: String,
    pub anchors: Vec<Anchor>,
    pub transformer: ModelIdentity,
    pub inputs: Vec<String>,
    pub loss: Vec<LossFlag>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resource {
    FanIn,
    Calls,
    InputTokens,
    OutputTokens,
    ElapsedMs,
    CostUnits,
    RequiredFacts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionError {
    PrefixNotAccepted {
        asked: u64,
        accepted: u64,
    },
    /// A configured limit was reached. Nothing was silently truncated.
    Overflow {
        resource: Resource,
        needed: u64,
        limit: u64,
    },
    ReducerFailed(String),
    /// The reducer produced something the inputs do not support.
    InvariantViolated(String),
    /// A coverage partition that does not add up (an engine fault).
    CoverageMismatch(String),
    Regression {
        head_prefix: u64,
        offered: u64,
    },
    Conflict,
    Store(String),
}

impl std::fmt::Display for CompactionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompactionError::PrefixNotAccepted { asked, accepted } => {
                write!(f, "prefix {asked} is beyond the {accepted} events accepted")
            }
            CompactionError::Overflow {
                resource,
                needed,
                limit,
            } => {
                write!(
                    f,
                    "overflow of {resource:?}: {needed} needed against a limit of {limit}"
                )
            }
            CompactionError::ReducerFailed(w) => write!(f, "the reducer failed: {w}"),
            CompactionError::InvariantViolated(w) => {
                write!(f, "the reducer's output was refused: {w}")
            }
            CompactionError::CoverageMismatch(w) => write!(f, "coverage does not add up: {w}"),
            CompactionError::Regression {
                head_prefix,
                offered,
            } => write!(
                f,
                "checkpoint at {offered} would regress the head at {head_prefix}"
            ),
            CompactionError::Conflict => write!(f, "the checkpoint head moved"),
            CompactionError::Store(w) => write!(f, "store: {w}"),
        }
    }
}

impl std::error::Error for CompactionError {}

impl From<StoreError> for CompactionError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::ExpectedHeadMismatch { .. } => CompactionError::Conflict,
            other => CompactionError::Store(other.to_string()),
        }
    }
}

/// Limits fixed by the operation plan. All mandatory.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_fan_in: usize,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub max_calls: u64,
    pub max_elapsed_ms: u64,
    pub max_cost_units: u64,
    /// Tokens the deterministic, never-reduced facts may occupy.
    pub max_required_tokens: u64,
}

/// Budget for the periodic source-based rebuild that checks reuse for drift.
#[derive(Debug, Clone)]
pub struct DriftPolicy {
    /// Re-derive every `every`th reuse from source (0 disables the check).
    pub every: u64,
    pub max_calls: u64,
}

pub struct Config<'a> {
    pub limits: Limits,
    pub drift: DriftPolicy,
    /// Milliseconds on a monotonic clock, injected so the limit is testable.
    pub clock: &'a dyn Fn() -> u64,
    /// When required facts exceed their capacity: split into named linked parts
    /// instead of failing.
    pub split_required: bool,
}

/// Summaries kept for reuse, by the content they were made from and the
/// transformer that made them.
#[derive(Debug, Default)]
pub struct ReuseCache {
    entries: BTreeMap<(String, String), SummaryNode>,
}

impl ReuseCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub calls: u64,
    pub reused: u64,
    pub rebuild_calls: u64,
    pub drift_checks: u64,
    pub drift_detected: u64,
    pub drift_checks_skipped: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_units: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contradiction {
    pub topic: String,
    pub values: Vec<String>,
    pub anchors: Vec<Anchor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageManifest {
    pub stream: String,
    pub prefix: u64,
    pub incorporated: RangeSet,
    pub excluded: Vec<Exclusion>,
    pub source_gaps: Vec<GapView>,
    /// Pending effects with no completion in the prefix.
    pub unresolved_effects: Vec<String>,
}

impl CoverageManifest {
    /// Every position through the prefix is incorporated or excluded, once.
    pub fn is_partition(&self) -> bool {
        let mut excluded = RangeSet::new();
        for e in &self.excluded {
            if self.incorporated.contains(e.capture_pos) || excluded.contains(e.capture_pos) {
                return false;
            }
            excluded.insert(e.capture_pos, e.capture_pos);
        }
        self.incorporated.union(&excluded) == RangeSet::span(1, self.prefix)
    }
}

/// Facts that exceeded the capacity of one checkpoint, split under a name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedPart {
    pub name: String,
    pub facts: Vec<Fact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub stream: String,
    pub prefix: u64,
    /// Rebuilds at the same prefix (after a correction or a policy change) take
    /// a higher generation.
    pub generation: u64,
    pub policy_digest: String,
    pub selector_digest: String,
    pub coverage: CoverageManifest,
    pub facts: Vec<Fact>,
    pub linked_parts: Vec<LinkedPart>,
    pub contradictions: Vec<Contradiction>,
    pub nodes: Vec<SummaryNode>,
    pub root: Option<String>,
    pub transformers: Vec<ModelIdentity>,
    pub loss: Vec<LossFlag>,
    pub stats: Stats,
}

impl Checkpoint {
    pub fn digest(&self) -> String {
        sha256_hex(&serde_json::to_vec(self).unwrap_or_default())
    }
}

struct Meter<'a> {
    limits: &'a Limits,
    stats: Stats,
    started: u64,
    clock: &'a dyn Fn() -> u64,
}

impl Meter<'_> {
    fn check_time(&self) -> Result<(), CompactionError> {
        let elapsed = (self.clock)().saturating_sub(self.started);
        if elapsed > self.limits.max_elapsed_ms {
            return Err(CompactionError::Overflow {
                resource: Resource::ElapsedMs,
                needed: elapsed,
                limit: self.limits.max_elapsed_ms,
            });
        }
        Ok(())
    }
}

/// A node's identity is everything that makes it this node: what it says, what
/// it covers, what evidence it cites, what it was built from and who built it.
/// Two summaries with the same words over different events are different nodes.
fn node_id(
    level: u32,
    text: &str,
    covers: &RangeSet,
    anchors: &[Anchor],
    inputs: &[String],
    transformer: &ModelIdentity,
) -> String {
    sha256_hex(
        format!(
            "{level}\0{text}\0{:?}\0{}\0{}\0{}:{}",
            covers.ranges(),
            anchors
                .iter()
                .map(|a| format!("{}@{}", a.capture_pos, a.event_digest))
                .collect::<Vec<_>>()
                .join(","),
            inputs.join(","),
            transformer.name,
            transformer.version
        )
        .as_bytes(),
    )
}

fn negation_words(text: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric()).any(|w| {
        matches!(
            w.to_ascii_lowercase().as_str(),
            "not" | "no" | "never" | "cannot" | "failed" | "without"
        )
    })
}

/// Check a reducer's output against its inputs and build the node. The node's
/// coverage and evidence are decided here, not by the reducer.
fn build_node(
    level: u32,
    parts: &[ReducePart<'_>],
    out: ReduceOutput,
    transformer: &ModelIdentity,
    facts: &[Fact],
    known_topics: &BTreeSet<String>,
    limits: &Limits,
) -> Result<SummaryNode, CompactionError> {
    if tokens(&out.text) > limits.max_output_tokens {
        return Err(CompactionError::Overflow {
            resource: Resource::OutputTokens,
            needed: tokens(&out.text),
            limit: limits.max_output_tokens,
        });
    }
    let mut covers = RangeSet::new();
    let mut allowed: BTreeSet<Anchor> = BTreeSet::new();
    let mut inputs = Vec::new();
    let mut input_negation = false;
    for p in parts {
        match p {
            ReducePart::Narrative(lines) => {
                for l in *lines {
                    covers.insert(l.anchor.capture_pos, l.anchor.capture_pos);
                    allowed.insert(l.anchor.clone());
                    input_negation |= negation_words(&l.text);
                }
            }
            ReducePart::Summary(n) => {
                covers = covers.union(&n.covers);
                allowed.extend(n.anchors.iter().cloned());
                inputs.push(n.id.clone());
                input_negation |=
                    n.loss.contains(&LossFlag::NegationNotCarried) || negation_words(&n.text);
            }
        }
    }
    if let Some(bad) = out.anchors.iter().find(|a| !allowed.contains(a)) {
        return Err(CompactionError::InvariantViolated(format!(
            "an evidence anchor at capture position {} is not in the inputs",
            bad.capture_pos
        )));
    }
    for topic in &out.resolved_topics {
        let resolved = facts.iter().any(|f| {
            f.kind == FactKind::Resolved
                && f.text.split('=').next().map(str::trim) == Some(topic.as_str())
        });
        if !resolved || !known_topics.contains(topic) {
            return Err(CompactionError::InvariantViolated(format!(
                "contradiction {topic:?} was resolved without evidence"
            )));
        }
    }
    for effect in &out.verified_effects {
        let done = facts.iter().any(|f| {
            f.kind == FactKind::CompletedEffect
                && f.text.split_whitespace().next() == Some(effect.as_str())
        });
        if !done {
            return Err(CompactionError::InvariantViolated(format!(
                "effect {effect:?} was reported verified with no completion in the evidence"
            )));
        }
    }
    let mut loss = Vec::new();
    if input_negation && !negation_words(&out.text) {
        loss.push(LossFlag::NegationNotCarried);
    }
    let mut anchors = out.anchors;
    anchors.sort();
    anchors.dedup();
    Ok(SummaryNode {
        id: node_id(level, &out.text, &covers, &anchors, &inputs, transformer),
        level,
        covers,
        text: out.text,
        anchors,
        transformer: transformer.clone(),
        inputs,
        loss,
    })
}

fn contradictions_of(facts: &[Fact]) -> (Vec<Contradiction>, BTreeSet<String>) {
    let mut by_topic: BTreeMap<String, BTreeMap<String, Vec<Anchor>>> = BTreeMap::new();
    let mut resolved: BTreeSet<String> = BTreeSet::new();
    for f in facts {
        match f.kind {
            FactKind::Claim => {
                if let Some((topic, value)) = f.text.split_once('=') {
                    by_topic
                        .entry(topic.trim().to_string())
                        .or_default()
                        .entry(value.trim().to_string())
                        .or_default()
                        .push(f.anchor.clone());
                }
            }
            FactKind::Resolved => {
                if let Some((topic, _)) = f.text.split_once('=') {
                    resolved.insert(topic.trim().to_string());
                }
            }
            _ => {}
        }
    }
    let topics: BTreeSet<String> = by_topic
        .iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|(t, _)| t.clone())
        .collect();
    let open = by_topic
        .into_iter()
        .filter(|(t, v)| v.len() > 1 && !resolved.contains(t))
        .map(|(topic, values)| Contradiction {
            topic,
            anchors: values.values().flatten().cloned().collect(),
            values: values.into_keys().collect(),
        })
        .collect();
    (open, topics)
}

fn unresolved_effects(facts: &[Fact]) -> Vec<String> {
    let done: BTreeSet<&str> = facts
        .iter()
        .filter(|f| f.kind == FactKind::CompletedEffect)
        .filter_map(|f| f.text.split_whitespace().next())
        .collect();
    let mut out: Vec<String> = facts
        .iter()
        .filter(|f| f.kind == FactKind::PendingEffect)
        .filter_map(|f| f.text.split_whitespace().next())
        .filter(|id| !done.contains(id))
        .map(String::from)
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Run the compaction of `input` and return a checkpoint, or say which limit
/// stopped it. `generation` is 1 for a first checkpoint at a prefix.
pub fn compact(
    input: &FrozenInput,
    reducer: &dyn Reducer,
    config: &Config<'_>,
    cache: &mut ReuseCache,
    generation: u64,
) -> Result<Checkpoint, CompactionError> {
    let limits = &config.limits;
    let extraction = extract(&input.events);
    let identity = reducer.identity();
    let (contradictions, topics) = contradictions_of(&extraction.facts);

    // Required facts are never reduced; if they alone are over capacity that is
    // an overflow or an explicit split, never a truncation.
    let required_tokens: u64 = extraction.facts.iter().map(|f| tokens(&f.text) + 2).sum();
    let (facts, linked_parts) = if required_tokens <= limits.max_required_tokens {
        (extraction.facts.clone(), Vec::new())
    } else if config.split_required {
        let mut parts: Vec<LinkedPart> = Vec::new();
        let mut current: Vec<Fact> = Vec::new();
        let mut used = 0;
        for f in &extraction.facts {
            let cost = tokens(&f.text) + 2;
            if cost > limits.max_required_tokens {
                return Err(CompactionError::Overflow {
                    resource: Resource::RequiredFacts,
                    needed: cost,
                    limit: limits.max_required_tokens,
                });
            }
            if used + cost > limits.max_required_tokens {
                parts.push(LinkedPart {
                    name: format!("part-{}", parts.len() + 1),
                    facts: std::mem::take(&mut current),
                });
                used = 0;
            }
            used += cost;
            current.push(f.clone());
        }
        if !current.is_empty() {
            parts.push(LinkedPart {
                name: format!("part-{}", parts.len() + 1),
                facts: current,
            });
        }
        (Vec::new(), parts)
    } else {
        return Err(CompactionError::Overflow {
            resource: Resource::RequiredFacts,
            needed: required_tokens,
            limit: limits.max_required_tokens,
        });
    };

    let mut meter = Meter {
        limits,
        stats: Stats::default(),
        started: (config.clock)(),
        clock: config.clock,
    };
    let mut rebuild_budget = config.drift.max_calls;
    let mut reuse_count = 0u64;

    // Level 0: chunks of narrative that fit one call's input.
    let mut chunks: Vec<Vec<NarrativeLine>> = Vec::new();
    let mut current: Vec<NarrativeLine> = Vec::new();
    let mut used = 0;
    for line in &extraction.narrative {
        let t = tokens(&line.text);
        if t > limits.max_input_tokens {
            return Err(CompactionError::Overflow {
                resource: Resource::InputTokens,
                needed: t,
                limit: limits.max_input_tokens,
            });
        }
        if used + t > limits.max_input_tokens && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            used = 0;
        }
        used += t;
        current.push(line.clone());
    }
    if !current.is_empty() {
        chunks.push(current);
    }

    let mut all_nodes: Vec<SummaryNode> = Vec::new();
    let mut run_reduction = |level: u32,
                             parts: Vec<ReducePart<'_>>,
                             key_text: String,
                             meter: &mut Meter<'_>,
                             rebuild_budget: &mut u64,
                             reuse_count: &mut u64|
     -> Result<SummaryNode, CompactionError> {
        meter.check_time()?;
        let key = (
            sha256_hex(key_text.as_bytes()),
            format!("{}:{}", identity.name, identity.version),
        );
        let in_tokens: u64 = parts
            .iter()
            .map(|p| match p {
                ReducePart::Narrative(l) => l.iter().map(|x| tokens(&x.text)).sum(),
                ReducePart::Summary(n) => tokens(&n.text),
            })
            .sum();
        if in_tokens > limits.max_input_tokens {
            return Err(CompactionError::Overflow {
                resource: Resource::InputTokens,
                needed: in_tokens,
                limit: limits.max_input_tokens,
            });
        }
        let call = |meter: &mut Meter<'_>, rebuild: bool| -> Result<SummaryNode, CompactionError> {
            let out = reducer
                .reduce(&ReduceInput {
                    level,
                    parts: clone_parts(&parts),
                })
                .map_err(CompactionError::ReducerFailed)?;
            meter.stats.input_tokens += in_tokens;
            meter.stats.output_tokens += tokens(&out.text);
            meter.stats.cost_units += out.cost_units;
            if meter.stats.cost_units > limits.max_cost_units {
                return Err(CompactionError::Overflow {
                    resource: Resource::CostUnits,
                    needed: meter.stats.cost_units,
                    limit: limits.max_cost_units,
                });
            }
            if rebuild {
                meter.stats.rebuild_calls += 1;
            }
            build_node(
                level,
                &parts,
                out,
                &identity,
                &extraction.facts,
                &topics,
                limits,
            )
        };
        if let Some(hit) = cache.entries.get(&key).cloned() {
            *reuse_count += 1;
            meter.stats.reused += 1;
            if config.drift.every > 0 && (*reuse_count).is_multiple_of(config.drift.every) {
                if *rebuild_budget == 0 {
                    meter.stats.drift_checks_skipped += 1;
                } else {
                    *rebuild_budget -= 1;
                    meter.stats.drift_checks += 1;
                    let fresh = call(meter, true)?;
                    if fresh.id != hit.id {
                        meter.stats.drift_detected += 1;
                        cache.entries.insert(key, fresh.clone());
                        return Ok(fresh);
                    }
                }
            }
            return Ok(hit);
        }
        if meter.stats.calls >= limits.max_calls {
            return Err(CompactionError::Overflow {
                resource: Resource::Calls,
                needed: meter.stats.calls + 1,
                limit: limits.max_calls,
            });
        }
        meter.stats.calls += 1;
        let node = call(meter, false)?;
        cache.entries.insert(key, node.clone());
        Ok(node)
    };

    let mut level_nodes: Vec<SummaryNode> = Vec::new();
    for chunk in &chunks {
        let key_text = format!(
            "0\0{}",
            chunk
                .iter()
                .map(|l| format!("{}:{}", l.anchor.capture_pos, l.text))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let node = run_reduction(
            0,
            vec![ReducePart::Narrative(chunk)],
            key_text,
            &mut meter,
            &mut rebuild_budget,
            &mut reuse_count,
        )?;
        level_nodes.push(node);
    }
    all_nodes.extend(level_nodes.iter().cloned());
    let mut level = 0u32;
    while level_nodes.len() > 1 {
        level += 1;
        if limits.max_fan_in < 2 {
            return Err(CompactionError::Overflow {
                resource: Resource::FanIn,
                needed: 2,
                limit: limits.max_fan_in as u64,
            });
        }
        let mut next = Vec::new();
        for group in level_nodes.chunks(limits.max_fan_in) {
            let key_text = format!(
                "{level}\0{}",
                group
                    .iter()
                    .map(|n| n.id.clone())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let parts: Vec<ReducePart<'_>> = group.iter().map(ReducePart::Summary).collect();
            let node = run_reduction(
                level,
                parts,
                key_text,
                &mut meter,
                &mut rebuild_budget,
                &mut reuse_count,
            )?;
            next.push(node);
        }
        all_nodes.extend(next.iter().cloned());
        level_nodes = next;
    }
    meter.check_time()?;

    // The coverage manifest, verified before it is returned.
    let mut incorporated = RangeSet::new();
    for n in &level_nodes {
        incorporated = incorporated.union(&n.covers);
    }
    for f in &extraction.facts {
        incorporated.insert(f.anchor.capture_pos, f.anchor.capture_pos);
    }
    for p in &extraction.empty {
        incorporated.insert(*p, *p);
    }
    let coverage = CoverageManifest {
        stream: input.stream.clone(),
        prefix: input.prefix,
        incorporated,
        excluded: input.excluded.clone(),
        source_gaps: input.gaps.clone(),
        unresolved_effects: unresolved_effects(&extraction.facts),
    };
    if !coverage.is_partition() {
        return Err(CompactionError::CoverageMismatch(format!(
            "incorporated {:?} and excluded {:?} do not partition 1..={}",
            coverage.incorporated.ranges(),
            coverage
                .excluded
                .iter()
                .map(|e| e.capture_pos)
                .collect::<Vec<_>>(),
            coverage.prefix
        )));
    }
    let mut transformers = vec![identity.clone()];
    transformers.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    let mut loss: Vec<LossFlag> = all_nodes.iter().flat_map(|n| n.loss.clone()).collect();
    loss.dedup();
    Ok(Checkpoint {
        stream: input.stream.clone(),
        prefix: input.prefix,
        generation,
        policy_digest: input.policy_digest.clone(),
        selector_digest: input.selector_digest.clone(),
        coverage,
        facts,
        linked_parts,
        contradictions,
        root: level_nodes.first().map(|n| n.id.clone()),
        nodes: all_nodes,
        transformers,
        loss,
        stats: meter.stats,
    })
}

fn clone_parts<'a>(parts: &[ReducePart<'a>]) -> Vec<ReducePart<'a>> {
    parts
        .iter()
        .map(|p| match p {
            ReducePart::Narrative(l) => ReducePart::Narrative(l),
            ReducePart::Summary(n) => ReducePart::Summary(n),
        })
        .collect()
}

// --- checkpoints in the store ------------------------------------------

fn checkpoint_id(stream: &str) -> String {
    format!("checkpoint-{stream}")
}

/// The stored checkpoint head of `stream`, if any.
pub fn load_checkpoint(
    store: &NamespaceStore,
    stream: &str,
) -> Result<Option<Checkpoint>, CompactionError> {
    let id = checkpoint_id(stream);
    let Some(revision) = store.head(&format!("projections/{id}")) else {
        return Ok(None);
    };
    let path = ObjectPath::revision("projections", &id, &revision)?;
    match store.read_object(&path)? {
        Some(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| CompactionError::Store(e.to_string())),
        None => Ok(None),
    }
}

/// Advance the checkpoint head to `cp`, comparing against `expected_head`
/// (`None`: no checkpoint yet). A checkpoint that would not move coverage
/// forward is refused even if the head matches: coverage never regresses.
pub fn advance_checkpoint(
    store: &NamespaceStore,
    cp: &Checkpoint,
    expected_head: Option<&str>,
    principal: &str,
) -> Result<String, CompactionError> {
    if let Some(head) = load_checkpoint(store, &cp.stream)? {
        if (cp.prefix, cp.generation) <= (head.prefix, head.generation) {
            return Err(CompactionError::Regression {
                head_prefix: head.prefix,
                offered: cp.prefix,
            });
        }
    }
    let id = checkpoint_id(&cp.stream);
    let revision: String = cp.digest().chars().take(32).collect();
    let path = ObjectPath::revision("projections", &id, &revision)?;
    let key = path.head_key();
    let bytes = serde_json::to_vec(cp).map_err(|e| CompactionError::Store(e.to_string()))?;
    let mut tx = store.begin()?;
    if let Err(e) = store.stage_object(&mut tx, path, &bytes) {
        store.abort(tx);
        return Err(e.into());
    }
    store.commit(
        tx,
        CommitRequest {
            principal: principal.to_string(),
            request_digest: sha256_hex(&bytes),
            expected_heads: BTreeMap::from([(key, expected_head.map(String::from))]),
            events: vec![serde_json::json!({
                "kind": "checkpoint-advanced",
                "stream": cp.stream,
                "prefix": cp.prefix,
                "generation": cp.generation,
            })],
            ..CommitRequest::default()
        },
    )?;
    Ok(revision)
}

// --- validity ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    /// An event inside the prefix was corrected or retracted after it.
    Corrected {
        capture_pos: u64,
        by_pos: u64,
    },
    PolicyChanged,
    SelectorChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Validity {
    /// The prefix still holds. `newer_events` are captured after it and are not
    /// in the checkpoint: coverage, not freshness.
    Valid {
        newer_events: u64,
    },
    Invalid(Vec<Invalid>),
}

/// Judge a checkpoint against the stream as it is now.
pub fn validity(
    cp: &Checkpoint,
    stream: &CaptureStream<'_>,
    current_policy_digest: &str,
    current_selector_digest: &str,
) -> Validity {
    let mut reasons = Vec::new();
    if cp.policy_digest != current_policy_digest {
        reasons.push(Invalid::PolicyChanged);
    }
    if cp.selector_digest != current_selector_digest {
        reasons.push(Invalid::SelectorChanged);
    }
    let accepted = stream.coverage().accepted;
    for e in stream.read_events(cp.prefix + 1, accepted) {
        let Some(bytes) = &e.payload else { continue };
        for line in String::from_utf8_lossy(bytes).lines() {
            let Some((prefix, rest)) = line.split_once(':') else {
                continue;
            };
            if FactKind::from_prefix(&prefix.trim().to_ascii_lowercase())
                == Some(FactKind::Corrects)
            {
                if let Ok(target) = rest.trim().parse::<u64>() {
                    if target >= 1 && target <= cp.prefix {
                        reasons.push(Invalid::Corrected {
                            capture_pos: target,
                            by_pos: e.positions.capture_pos,
                        });
                    }
                }
            }
        }
    }
    if reasons.is_empty() {
        Validity::Valid {
            newer_events: accepted.saturating_sub(cp.prefix),
        }
    } else {
        Validity::Invalid(reasons)
    }
}

// --- intake and destructive compaction ---------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionResponse {
    /// Refuse the excess; the producer retries.
    Reject,
    /// Hold the excess in the producer's own buffer.
    Defer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overload {
    pub response: AdmissionResponse,
    pub capacity: u64,
    pub backlog: u64,
}

/// Finite intake: how much uncompacted backlog the stream may hold.
#[derive(Debug)]
pub struct Intake {
    capacity: u64,
    response: AdmissionResponse,
    backlog: std::sync::atomic::AtomicU64,
}

impl Intake {
    pub fn new(capacity: u64, response: AdmissionResponse) -> Self {
        Intake {
            capacity,
            response,
            backlog: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Admit `n` more events, or report overload visibly.
    pub fn admit(&self, n: u64) -> Result<(), Overload> {
        use std::sync::atomic::Ordering;
        let mut seen = self.backlog.load(Ordering::SeqCst);
        loop {
            if seen + n > self.capacity {
                return Err(Overload {
                    response: self.response,
                    capacity: self.capacity,
                    backlog: seen,
                });
            }
            match self
                .backlog
                .compare_exchange(seen, seen + n, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Ok(()),
                Err(now) => seen = now,
            }
        }
    }

    /// A checkpoint covered `n` events: that much backlog is released.
    pub fn compacted(&self, n: u64) {
        use std::sync::atomic::Ordering;
        let mut seen = self.backlog.load(Ordering::SeqCst);
        loop {
            let next = seen.saturating_sub(n);
            match self
                .backlog
                .compare_exchange(seen, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(now) => seen = now,
            }
        }
    }

    pub fn backlog(&self) -> u64 {
        self.backlog.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A client may discard its own copy of events through `cp.prefix` only once
/// they are durably captured and an accepted checkpoint covers them.
pub fn may_discard_original(
    cp: &Checkpoint,
    durable_capture_through: u64,
    checkpoint_accepted: bool,
) -> bool {
    checkpoint_accepted && durable_capture_through >= cp.prefix
}
