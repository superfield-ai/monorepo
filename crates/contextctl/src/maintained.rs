//! Maintained projections (`ctx-maintained-projections`,
//! `docs/contextctl/architecture.md` §§5, 9.2, 13).
//!
//! A maintained projection is a saved head that refresh advances through
//! accepted patches. Refresh is pure: it works out what changed against
//! the cumulative evidence of the head, asks an executor for a typed patch and
//! applies it through [`template::apply`]. It never writes the store, so a
//! pinned revision stays exactly as it was retained.
//!
//! [`retain_maintained`] and [`load_maintained`] are the one place a maintained
//! head touches the store. The whole [`MaintainedState`] (projection, input
//! evidence and `covered_through`) is committed through [`ContextStore`] with an
//! expected head and read back after a restart, so the next refresh diffs
//! against the same evidence it would have had without the restart.
//!
//! Three rules shape every outcome:
//! - A failed retrieval is not an empty input set. It preserves the head and
//!   reports a failed refresh.
//! - A no-op advances coverage only when the prescribed window was examined.
//! - A rejected patch leaves the head and its input evidence untouched, so the
//!   same changes are seen again by the next refresh.
//!
//! Maintained heads are only refreshed with an [`Enabled`] token, which
//! [`Prerequisites::enable`] grants once dependency checking, immediate
//! withdrawal and a real consumer are all present.
//!
//! [`harvest`] is the store-backed retrieval: selector membership at one pinned
//! snapshot, with purged members reported as retracted. [`refresh_at`] runs a
//! refresh against it and re-certifies the head's selector dependencies only
//! when the window was examined, and [`serve`] reads a head with its freshness
//! decided by [`validate`] alone, so an invalidated ancestor is never reported
//! current however far behind the dispatcher is.

use crate::freshness::{
    membership_digest, validate, DependencyCertificate, Freshness, ReadSnapshot,
    Reason as FreshnessReason, SelectorDependency,
};
use crate::schema::ProjectionLifecycle;
use crate::store::{CommitRequest, ContextStore, ObjectPath};
use crate::template::{
    apply, Context, LifecycleError, Patch, Projection, ProjectionState, Rejection, TemplateDef,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Evidence that the §13 prerequisites hold for this deployment.
///
/// Both store prerequisites run on any [`ContextStore`]: a deployment whose
/// store passes the exported contract (`store::contract::conformance`, which
/// checks withdrawal) sets them truthfully, whether that store is the file
/// store or a product's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prerequisites {
    /// Current-read dependency checking ([`validate`] over a snapshot pinned
    /// from the store with [`crate::freshness::pin`]) is wired.
    pub dependency_checking: bool,
    /// Purge and revocation withdraw dependent projections immediately
    /// ([`crate::purge::plan`] and [`crate::purge::withdraw`] on the store).
    pub immediate_withdrawal: bool,
    /// A supported consumer other than workctl receives the projection.
    pub real_consumer: bool,
}

/// A prerequisite that is not present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    DependencyChecking,
    ImmediateWithdrawal,
    RealConsumer,
}

/// Proof that every prerequisite holds. Only [`Prerequisites::enable`] makes one.
#[derive(Debug)]
pub struct Enabled(());

impl Prerequisites {
    /// Enable maintained heads, or name every prerequisite that is missing.
    pub fn enable(self) -> Result<Enabled, Vec<Missing>> {
        let mut missing = Vec::new();
        if !self.dependency_checking {
            missing.push(Missing::DependencyChecking);
        }
        if !self.immediate_withdrawal {
            missing.push(Missing::ImmediateWithdrawal);
        }
        if !self.real_consumer {
            missing.push(Missing::RealConsumer);
        }
        if missing.is_empty() {
            Ok(Enabled(()))
        } else {
            Err(missing)
        }
    }
}

/// What retrieval returned for one refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Harvest {
    /// Retrieval ran. `live` is the current membership as input id to content
    /// digest. `examined` says the prescribed window was read in full, and
    /// `window` is the frontier that read covered. `retracted` lists inputs a
    /// source retraction or purge removed, which win over membership.
    Examined {
        window: u64,
        examined: bool,
        live: BTreeMap<String, String>,
        retracted: BTreeSet<String>,
    },
    /// Retrieval failed. Never treated as an empty membership.
    Failed { reason: String },
}

/// The schema version a serialized [`MaintainedState`] carries in its one
/// top-level `schema_version` field. Reading any other version is refused by name.
pub const MAINTAINED_HEAD_SCHEMA_VERSION: u32 = 1;

/// The maintained head and the cumulative evidence behind it. It serializes as
/// one JSON object that adds a top-level `schema_version`
/// ([`MAINTAINED_HEAD_SCHEMA_VERSION`]) to these fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "MaintainedHeadWire", try_from = "MaintainedHeadWire")]
pub struct MaintainedState {
    pub projection: ProjectionState,
    /// Input id to content digest, as the accepted head incorporated them.
    pub inputs: BTreeMap<String, String>,
    /// The highest window frontier validated by an examined refresh.
    pub covered_through: u64,
}

/// The serialized form of a [`MaintainedState`]: its fields plus the schema version.
#[derive(Serialize, Deserialize)]
struct MaintainedHeadWire {
    schema_version: u32,
    projection: ProjectionState,
    inputs: BTreeMap<String, String>,
    covered_through: u64,
}

impl From<MaintainedState> for MaintainedHeadWire {
    fn from(m: MaintainedState) -> Self {
        MaintainedHeadWire {
            schema_version: MAINTAINED_HEAD_SCHEMA_VERSION,
            projection: m.projection,
            inputs: m.inputs,
            covered_through: m.covered_through,
        }
    }
}

impl TryFrom<MaintainedHeadWire> for MaintainedState {
    type Error = crate::schema::SchemaError;

    fn try_from(w: MaintainedHeadWire) -> Result<Self, Self::Error> {
        if w.schema_version != MAINTAINED_HEAD_SCHEMA_VERSION {
            return Err(crate::schema::SchemaError::UnsupportedSchemaVersion {
                version: w.schema_version,
                supported: MAINTAINED_HEAD_SCHEMA_VERSION,
            });
        }
        Ok(MaintainedState {
            projection: w.projection,
            inputs: w.inputs,
            covered_through: w.covered_through,
        })
    }
}

/// How the live membership differs from the head's evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub added: BTreeSet<String>,
    pub edited: BTreeSet<String>,
    pub removed: BTreeSet<String>,
    pub retracted: BTreeSet<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.edited.is_empty()
            && self.removed.is_empty()
            && self.retracted.is_empty()
    }

    fn all(&self) -> BTreeSet<String> {
        self.added
            .iter()
            .chain(&self.edited)
            .chain(&self.removed)
            .chain(&self.retracted)
            .cloned()
            .collect()
    }
}

/// The delta an executor must reflect in its patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    pub changes: Changes,
    /// The live membership after retraction, input id to content digest.
    pub live: BTreeMap<String, String>,
}

/// The result of one refresh. The input state is never changed in place.
#[derive(Debug)]
pub enum Outcome {
    /// Retrieval failed. The head is unchanged and the refresh is reported failed.
    FailedRefresh { reason: String },
    /// Nothing changed. Coverage moved only if the window was examined.
    NoOp(MaintainedState),
    /// The executor's patch was accepted and the head advanced.
    Advanced {
        state: MaintainedState,
        changes: Changes,
    },
    /// The patch was rejected as a whole. The head and its evidence are unchanged.
    Rejected {
        changes: Changes,
        rejection: Rejection,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotMaintained(pub ProjectionLifecycle);

impl std::fmt::Display for NotMaintained {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "only a maintained projection refreshes, not {:?}",
            self.0
        )
    }
}

impl std::error::Error for NotMaintained {}

/// Work out the membership delta between the head's evidence and retrieval.
pub fn diff(
    previous: &BTreeMap<String, String>,
    harvest_live: &BTreeMap<String, String>,
    retracted: &BTreeSet<String>,
) -> (Delta, Changes) {
    let live: BTreeMap<String, String> = harvest_live
        .iter()
        .filter(|(id, _)| !retracted.contains(*id))
        .map(|(id, d)| (id.clone(), d.clone()))
        .collect();
    let mut changes = Changes::default();
    for (id, digest) in &live {
        match previous.get(id) {
            None => {
                changes.added.insert(id.clone());
            }
            Some(old) if old != digest => {
                changes.edited.insert(id.clone());
            }
            Some(_) => {}
        }
    }
    for id in previous.keys() {
        if retracted.contains(id) {
            changes.retracted.insert(id.clone());
        } else if !live.contains_key(id) {
            changes.removed.insert(id.clone());
        }
    }
    (
        Delta {
            changes: changes.clone(),
            live,
        },
        changes,
    )
}

/// Refresh a maintained head against one retrieval.
///
/// `propose` builds the executor's patch from the delta. Its `incorporates`
/// field is replaced with the changed input ids, so a patch cannot claim an
/// input the delta does not contain. The head advances only through
/// [`apply`], which keeps untouched sections byte for byte.
pub fn refresh(
    _enabled: &Enabled,
    template: &TemplateDef,
    state: &MaintainedState,
    harvest: &Harvest,
    ctx: &Context,
    propose: &dyn Fn(&Delta, &MaintainedState) -> Patch,
) -> Result<Outcome, NotMaintained> {
    let lifecycle = state.projection.projection.lifecycle;
    if lifecycle != ProjectionLifecycle::Maintained {
        return Err(NotMaintained(lifecycle));
    }
    let (live, retracted, window, examined) = match harvest {
        Harvest::Failed { reason } => {
            return Ok(Outcome::FailedRefresh {
                reason: reason.clone(),
            })
        }
        Harvest::Examined {
            live,
            retracted,
            window,
            examined,
        } => (live, retracted, *window, *examined),
    };
    let (delta, changes) = diff(&state.inputs, live, retracted);
    if changes.is_empty() {
        let mut next = state.clone();
        if examined {
            next.covered_through = next.covered_through.max(window);
        }
        return Ok(Outcome::NoOp(next));
    }
    let mut patch = propose(&delta, state);
    patch.incorporates = changes.all();
    match apply(template, &state.projection, &patch, ctx) {
        Ok(projection) => {
            let mut covered_through = state.covered_through;
            if examined {
                covered_through = covered_through.max(window);
            }
            Ok(Outcome::Advanced {
                state: MaintainedState {
                    projection,
                    inputs: delta.live,
                    covered_through,
                },
                changes,
            })
        }
        Err(rejection) => Ok(Outcome::Rejected { changes, rejection }),
    }
}

/// A selector a maintained head draws its inputs from: every head
/// `<kind>/<scope_prefix>*`, evaluated under `max_members`. Input ids are the
/// head keys, so members of several selectors never collide.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    pub id: String,
    pub revision: String,
    pub kind: String,
    pub scope_prefix: String,
    pub max_members: u32,
}

impl Selector {
    fn dependency(&self, membership_digest: String) -> SelectorDependency {
        SelectorDependency {
            selector_id: self.id.clone(),
            selector_revision: self.revision.clone(),
            kind: self.kind.clone(),
            scope_prefix: self.scope_prefix.clone(),
            membership_digest,
            max_members: self.max_members,
        }
    }
}

/// Retrieve the membership of `selectors` at `snapshot`. A member whose
/// current revision is purged, or a previous input whose content was
/// withdrawn, is retracted. A selector over its bound or a member whose
/// revision is not retained fails the retrieval: neither is an empty set.
pub fn harvest(
    snapshot: &ReadSnapshot,
    selectors: &[Selector],
    previous: &BTreeMap<String, String>,
) -> Harvest {
    let store = snapshot.store();
    let mut live = BTreeMap::new();
    let mut retracted = BTreeSet::new();
    for sel in selectors {
        if membership_digest(store, &sel.kind, &sel.scope_prefix, sel.max_members).is_none() {
            return Harvest::Failed {
                reason: format!(
                    "selector {} has more than {} members",
                    sel.id, sel.max_members
                ),
            };
        }
        let kind_prefix = format!("{}/", sel.kind);
        let head_prefix = format!("{kind_prefix}{}", sel.scope_prefix);
        for (key, revision) in store.heads() {
            if !key.starts_with(&head_prefix) {
                continue;
            }
            let id = &key[kind_prefix.len()..];
            let Ok(path) = ObjectPath::revision(&sel.kind, id, revision) else {
                return Harvest::Failed {
                    reason: format!("{key} names an invalid revision {revision}"),
                };
            };
            let relative = path.relative();
            if store.is_purged(&relative) {
                retracted.insert(key.clone());
                continue;
            }
            match store.retained_digest(&relative) {
                Some(digest) => {
                    live.insert(key.clone(), digest.to_string());
                }
                None => {
                    return Harvest::Failed {
                        reason: format!("{relative} is not retained"),
                    }
                }
            }
        }
    }
    for (id, digest) in previous {
        if !live.contains_key(id) && store.is_digest_withdrawn(digest) {
            retracted.insert(id.clone());
        }
    }
    Harvest::Examined {
        window: snapshot.current_at(),
        examined: true,
        live,
        retracted,
    }
}

/// Record the selectors' membership at `snapshot` in the head's certificate,
/// keeping every other dependency and every ancestor as they were.
pub fn certify(state: &mut MaintainedState, selectors: &[Selector], snapshot: &ReadSnapshot) {
    let projection = &mut state.projection;
    let cert = projection
        .certificate
        .get_or_insert_with(|| DependencyCertificate {
            subject: projection.projection.id.clone(),
            ..DependencyCertificate::default()
        });
    for sel in selectors {
        let Some(digest) = membership_digest(
            snapshot.store(),
            &sel.kind,
            &sel.scope_prefix,
            sel.max_members,
        ) else {
            continue;
        };
        let dep = sel.dependency(digest);
        match cert.selectors.iter_mut().find(|d| d.selector_id == sel.id) {
            Some(existing) => *existing = dep,
            None => cert.selectors.push(dep),
        }
    }
}

/// Retrieve at `snapshot` (or report the retrieval failure) and refresh. The
/// head is re-certified only when the prescribed window was examined and the
/// outcome is an accepted patch or a no-op, so a rejected or failed refresh
/// leaves the old certificate to say the head is behind.
pub fn refresh_at(
    enabled: &Enabled,
    template: &TemplateDef,
    state: &MaintainedState,
    snapshot: Result<&ReadSnapshot, String>,
    selectors: &[Selector],
    ctx: &Context,
    propose: &dyn Fn(&Delta, &MaintainedState) -> Patch,
) -> Result<Outcome, NotMaintained> {
    let harvested = match &snapshot {
        Ok(snap) => harvest(snap, selectors, &state.inputs),
        Err(reason) => Harvest::Failed {
            reason: reason.clone(),
        },
    };
    let mut outcome = refresh(enabled, template, state, &harvested, ctx, propose)?;
    if let Ok(snap) = snapshot {
        match &mut outcome {
            Outcome::NoOp(next) if next.covered_through >= snap.current_at() => {
                certify(next, selectors, snap)
            }
            Outcome::Advanced { state: next, .. } => certify(next, selectors, snap),
            _ => {}
        }
    }
    Ok(outcome)
}

/// A maintained head as a reader sees it: its exact content and whether its
/// certificate holds at the read snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    pub projection: Projection,
    pub freshness: Freshness,
    pub covered_through: u64,
}

/// Read a maintained head. Freshness comes from its certificate at `snapshot`
/// and nothing else: a head without a certificate is unavailable, never current.
pub fn serve(snapshot: &ReadSnapshot, state: &MaintainedState, now: u64) -> Served {
    let freshness = match &state.projection.certificate {
        Some(cert) => validate(snapshot, cert, now),
        None => Freshness::Unavailable(vec![FreshnessReason::NoEvidence {
            subject: state.projection.projection.id.clone(),
        }]),
    };
    Served {
        projection: state.projection.projection.clone(),
        freshness,
        covered_through: state.covered_through,
    }
}

// --- the maintained head on the store port --------------------------------

/// A maintained head as the store holds it: the head revision to pass as the
/// next `expected_head`, and the state committed at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHead {
    pub revision: String,
    pub state: MaintainedState,
}

/// What [`retain_maintained`] committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retained {
    /// The new head revision. A later retain passes it as `expected_head`.
    pub revision: String,
    pub commit_seq: u64,
}

/// The revision a maintained head is committed at: derived from its exact
/// bytes, so a no-op that only advances `covered_through` is a new immutable
/// revision and an identical state is the same one.
fn head_revision(body: &[u8]) -> String {
    format!("m-{}", crate::sha256_hex(body))
}

/// A projection record as written under `projections/<id>`.
enum Record {
    /// Written by [`retain_maintained`]: it carries `schema_version`.
    Maintained(MaintainedState),
    /// Written by [`crate::template::retain_pinned`]: a bare projection.
    Pinned(ProjectionState),
}

fn decode(bytes: &[u8]) -> Result<Record, LifecycleError> {
    let corrupt = |e: serde_json::Error| LifecycleError::Corrupt(e.to_string());
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(corrupt)?;
    if value.get("schema_version").is_some() {
        serde_json::from_value(value)
            .map(Record::Maintained)
            .map_err(corrupt)
    } else {
        serde_json::from_value(value)
            .map(Record::Pinned)
            .map_err(corrupt)
    }
}

/// Commit `state` as the next revision of its maintained head
/// (`projections/<id>`, the head key a pinned projection uses too, since a
/// projection id has one lifecycle). `expected_head` is the revision the
/// caller last saw (`None`: no head yet). A stale one is refused by the store
/// and nothing is written. Only a maintained projection is retained here.
pub fn retain_maintained<S: ContextStore + ?Sized>(
    store: &S,
    state: &MaintainedState,
    expected_head: Option<&str>,
    principal: &str,
) -> Result<Retained, LifecycleError> {
    let lifecycle = state.projection.projection.lifecycle;
    if lifecycle != ProjectionLifecycle::Maintained {
        return Err(LifecycleError::NotMaintained(lifecycle));
    }
    let body =
        serde_json::to_vec_pretty(state).map_err(|e| LifecycleError::Corrupt(e.to_string()))?;
    let revision = head_revision(&body);
    let id = &state.projection.projection.id;
    let path = ObjectPath::revision("projections", id, &revision)?;
    let key = path.head_key();
    let ack = store.commit_object(
        path,
        &body,
        CommitRequest {
            principal: principal.to_string(),
            request_digest: crate::sha256_hex(&body),
            expected_heads: BTreeMap::from([(key, expected_head.map(String::from))]),
            events: vec![serde_json::json!({
                "kind": "projection-maintained",
                "projection": id,
                "revision": revision,
                "projection_revision": state.projection.projection.revision,
                "covered_through": state.covered_through,
            })],
            ..CommitRequest::default()
        },
    )?;
    Ok(Retained {
        revision,
        commit_seq: ack.commit_seq,
    })
}

/// The bytes at `id`'s current projection head, with the head revision.
fn read_head<S: ContextStore + ?Sized>(
    store: &S,
    id: &str,
) -> Result<Option<(String, Vec<u8>)>, LifecycleError> {
    let Some(revision) = store.head(&format!("projections/{id}"))? else {
        return Ok(None);
    };
    let path = ObjectPath::revision("projections", id, &revision)?;
    Ok(store.read_object(&path)?.map(|bytes| (revision, bytes)))
}

/// The maintained head with id `id`, with its inputs and `covered_through`
/// exactly as retained. `None` when no head is committed or its revision is no
/// longer readable. A record [`crate::template::retain_pinned`] wrote has no
/// input evidence and is refused as [`LifecycleError::NoInputEvidence`], never
/// read as a head with no inputs.
pub fn load_maintained<S: ContextStore + ?Sized>(
    store: &S,
    id: &str,
) -> Result<Option<StoredHead>, LifecycleError> {
    let Some((revision, bytes)) = read_head(store, id)? else {
        return Ok(None);
    };
    match decode(&bytes)? {
        Record::Maintained(state) => Ok(Some(StoredHead { revision, state })),
        Record::Pinned(_) => Err(LifecycleError::NoInputEvidence { id: id.to_string() }),
    }
}

/// The projection state at `id`'s head, whichever lifecycle retained it. Purge
/// planning reads certificates through this, so a retained maintained head is
/// withdrawn like a pinned one.
pub(crate) fn load_any_projection<S: ContextStore + ?Sized>(
    store: &S,
    id: &str,
) -> Result<Option<ProjectionState>, LifecycleError> {
    let Some((_, bytes)) = read_head(store, id)? else {
        return Ok(None);
    };
    Ok(Some(match decode(&bytes)? {
        Record::Maintained(state) => state.projection,
        Record::Pinned(state) => state,
    }))
}
