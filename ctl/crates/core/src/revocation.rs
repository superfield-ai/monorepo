//! `revoke-everywhere`: one revocation fanned out across every enrolled node,
//! with acknowledged state tracked per node.
//!
//! A revocation is a record in the plan repo at `revocations/<id>.yaml`. It
//! names the revocation id, what is revoked (`kind` and `subject`), a
//! revocation `generation` that rises by one per revocation, and the target
//! set: every roster and fleet-inventory node at issue time plus any node the
//! operator names. Each target carries its own state:
//!
//! - `acknowledged`: the node's authority answered with an [`Ack`] whose
//!   applied generation reached the revocation's and whose denial of new use
//!   took effect. Only a valid ack ever produces this state.
//! - `unreachable`: delivery failed to reach the node. Not revoked.
//! - `failed`: the node answered and refused, or its ack was short of the
//!   generation. Not revoked.
//! - `pending`: nothing heard yet. Not revoked.
//!
//! [`report`] keeps those apart and says [`Report::complete`] only when every
//! target is acknowledged or its freshness lease ran out. A lease is the
//! containment for higher-risk secrets: a node that cannot renew refuses
//! delivery on expiry by itself, so an unreachable node whose lease expired is
//! reported under `lease_expired`, never as acknowledged.
//!
//! Revocation is permanent. [`is_revoked`] reads the records, so a node that
//! re-enrolls cannot bring the revoked subject back ([`material_gate`], and
//! `executor_trust::record_node` for receipt keys). A node must install the
//! latest generation ([`install_latest`]) before [`material_gate`] lets it
//! receive material.
//!
//! Everything here is optional: a plan store with no `revocations/` directory
//! behaves exactly as before.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::plan::yaml;

/// Directory inside the plan store holding revocation records.
pub const REVOCATION_DIR: &str = "revocations";
const INSTALLED_DIR: &str = "installed";

/// Revoked subject kinds the plan store knows how to apply itself.
pub const KIND_EXECUTOR_KEY: &str = "executor-key";
pub const KIND_GRANT: &str = "grant";
pub const KIND_SECRET: &str = "secret";

/// Where one target stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetState {
    #[default]
    Pending,
    Acknowledged,
    Unreachable,
    Failed,
}

/// One node in the target set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub node: String,
    #[serde(default)]
    pub state: TargetState,
    /// The generation the node's authority said it applied.
    #[serde(default)]
    pub applied_generation: Option<u64>,
    #[serde(default)]
    pub sessions_revoked: u32,
    #[serde(default)]
    pub runs_cancelled: u32,
    /// Why the target is unreachable or failed.
    #[serde(default)]
    pub detail: String,
    /// Latest moment the node's freshness lease can still be valid.
    #[serde(default)]
    pub lease_expires_at: Option<u64>,
}

/// The persisted revocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revocation {
    pub id: String,
    pub kind: String,
    pub subject: String,
    #[serde(default)]
    pub reason: String,
    pub issued_at: u64,
    pub generation: u64,
    /// Freshness lease length for higher-risk secrets, if any.
    #[serde(default)]
    pub lease_secs: Option<u64>,
    pub targets: Vec<Target>,
}

/// What a node's authority is told to do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    pub id: String,
    pub kind: String,
    pub subject: String,
    pub generation: u64,
    pub reason: String,
}

/// What a node's authority returns once it has acted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    /// The revocation generation the authority now enforces.
    pub applied_generation: u64,
    /// New use of the subject is denied.
    pub denied_new_use: bool,
    pub sessions_revoked: u32,
    pub runs_cancelled: u32,
}

/// What one delivery attempt produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Acked(Ack),
    Unreachable(String),
    Failed(String),
}

/// Why a [`Transport`] could not return an [`Ack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliverError {
    /// The node could not be reached at all.
    Unreachable(String),
    /// The node answered, and it did not apply the order.
    Failed(String),
}

/// How an order reaches a node's authority.
pub trait Transport {
    fn deliver(&self, node: &str, order: &Order) -> Result<Ack, DeliverError>;
}

impl Order {
    pub fn of(r: &Revocation) -> Order {
        Order {
            id: r.id.clone(),
            kind: r.kind.clone(),
            subject: r.subject.clone(),
            generation: r.generation,
            reason: r.reason.clone(),
        }
    }
}

/// The per-target view, kept apart so none can pass for another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub id: String,
    pub generation: u64,
    pub acknowledged: Vec<String>,
    pub unreachable: Vec<String>,
    pub failed: Vec<String>,
    pub pending: Vec<String>,
    /// Not acknowledged, but the freshness lease has expired: the node
    /// refuses delivery on its own.
    pub lease_expired: Vec<String>,
}

impl Report {
    /// True only when no target is pending, unreachable or failed.
    pub fn complete(&self) -> bool {
        self.unreachable.is_empty() && self.failed.is_empty() && self.pending.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Installed {
    generation: u64,
}

fn rel(id: &str) -> String {
    format!("{REVOCATION_DIR}/{id}.yaml")
}

fn installed_rel(node: &str) -> String {
    format!("{REVOCATION_DIR}/{INSTALLED_DIR}/{node}.yaml")
}

fn check_name(what: &str, v: &str) -> Result<(), String> {
    if v.trim().is_empty() || v.contains(['/', '\\']) || v.contains("..") {
        return Err(format!("{what} {v:?} is not usable"));
    }
    Ok(())
}

/// Every revocation in `store`, oldest generation first. A record that exists
/// but cannot be read is an error, not an absence.
pub fn list(store: &Path) -> Result<Vec<Revocation>, String> {
    let dir = store.join(REVOCATION_DIR);
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("could not read {}: {e}", dir.display())),
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("yaml") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("could not read {}: {e}", path.display()))?;
        out.push(
            yaml::parse::<Revocation>(&text)
                .map_err(|e| format!("could not parse {}: {e}", path.display()))?,
        );
    }
    out.sort_by_key(|r| r.generation);
    Ok(out)
}

/// One revocation by id.
pub fn read(store: &Path, id: &str) -> Result<Revocation, String> {
    check_name("revocation id", id)?;
    let path = store.join(rel(id));
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("no revocation {id} ({}): {e}", path.display()))?;
    yaml::parse(&text).map_err(|e| format!("could not parse {}: {e}", path.display()))
}

/// The highest revocation generation issued, 0 when none.
pub fn latest_generation(store: &Path) -> Result<u64, String> {
    Ok(list(store)?.last().map(|r| r.generation).unwrap_or(0))
}

/// Whether `subject` of `kind` was ever revoked. Permanent: nothing here
/// removes a record.
pub fn is_revoked(store: &Path, kind: &str, subject: &str) -> Result<bool, String> {
    Ok(list(store)?
        .iter()
        .any(|r| r.kind == kind && r.subject == subject))
}

/// What is being revoked, and who else must acknowledge.
#[derive(Debug, Clone, Copy)]
pub struct IssueSpec<'a> {
    pub kind: &'a str,
    pub subject: &'a str,
    pub reason: &'a str,
    /// Freshness lease length for a higher-risk secret.
    pub lease_secs: Option<u64>,
    /// Nodes to require beyond the roster and fleet inventory.
    pub extra_targets: &'a [String],
}

/// Persist a revocation of `subject` and its target set.
///
/// Targets are every roster and fleet-inventory node plus `extra_targets`.
/// An empty target set is refused: a revocation nobody must acknowledge would
/// read as done. If `subject` of `kind` already has a record, that record is
/// returned unchanged, so a retried command never forks the tracking. For
/// `executor-key` the trust policy revocation is applied here too (the
/// existing `executor_trust::revoke_executor`).
pub fn issue(
    store: &Path,
    spec: &IssueSpec<'_>,
    now: u64,
    signer: &crate::node::Signer,
) -> Result<Revocation, String> {
    let IssueSpec {
        kind,
        subject,
        reason,
        lease_secs,
        extra_targets,
    } = *spec;
    check_name("kind", kind)?;
    check_name("subject", subject)?;
    let mut nodes: Vec<String> = crate::executor_trust::coverage(store)?
        .nodes
        .into_iter()
        .map(|n| n.0)
        .collect();
    for t in extra_targets {
        check_name("target node", t)?;
        nodes.push(t.clone());
    }
    nodes.sort();
    nodes.dedup();
    if nodes.is_empty() {
        return Err(
            "no enrolled nodes and no --target given: nobody could acknowledge".to_string(),
        );
    }
    if kind == KIND_EXECUTOR_KEY {
        let policy = crate::executor_trust::read_policy(store)?
            .ok_or_else(|| "no executor trust policy is configured".to_string())?;
        if !policy.revoked.iter().any(|r| r.key_id == subject) {
            crate::executor_trust::revoke_executor(store, subject, reason, now, signer)?;
        }
    }
    let _guard = crate::roster::hold_write_lock(store)?;
    let existing = list(store)?;
    if let Some(r) = existing
        .iter()
        .find(|r| r.kind == kind && r.subject == subject)
    {
        return Ok(r.clone());
    }
    let generation = existing.last().map(|r| r.generation).unwrap_or(0) + 1;
    let lease_at = lease_secs.map(|s| now.saturating_add(s));
    let rec = Revocation {
        id: format!("rev-{generation}"),
        kind: kind.to_string(),
        subject: subject.to_string(),
        reason: reason.to_string(),
        issued_at: now,
        generation,
        lease_secs,
        targets: nodes
            .into_iter()
            .map(|node| Target {
                node,
                state: TargetState::Pending,
                applied_generation: None,
                sessions_revoked: 0,
                runs_cancelled: 0,
                detail: String::new(),
                lease_expires_at: lease_at,
            })
            .collect(),
    };
    let subject_line = format!("revocation: issue {} for {kind} {subject}", rec.id);
    crate::executor_trust::write_file_locked(store, &rel(&rec.id), &rec, signer, &subject_line)?;
    Ok(rec)
}

/// Record what happened for `node`. An acknowledged target stays
/// acknowledged. An ack short of the revocation generation, or one that did
/// not deny new use, is stored as failed: it never counts.
pub fn record_outcome(
    store: &Path,
    id: &str,
    node: &str,
    outcome: Outcome,
    signer: &crate::node::Signer,
) -> Result<TargetState, String> {
    let _guard = crate::roster::hold_write_lock(store)?;
    let mut rec = read(store, id)?;
    let generation = rec.generation;
    let t = rec
        .targets
        .iter_mut()
        .find(|t| t.node == node)
        .ok_or_else(|| format!("{node} is not a target of {id}"))?;
    if t.state == TargetState::Acknowledged {
        return Ok(t.state);
    }
    match outcome {
        Outcome::Acked(a) if a.applied_generation >= generation && a.denied_new_use => {
            t.state = TargetState::Acknowledged;
            t.applied_generation = Some(a.applied_generation);
            t.sessions_revoked = a.sessions_revoked;
            t.runs_cancelled = a.runs_cancelled;
            t.detail.clear();
        }
        Outcome::Acked(a) => {
            t.state = TargetState::Failed;
            t.applied_generation = Some(a.applied_generation);
            t.detail = format!(
                "ack not accepted: applied generation {} (need {generation}), denied new use {}",
                a.applied_generation, a.denied_new_use
            );
        }
        Outcome::Unreachable(why) => {
            t.state = TargetState::Unreachable;
            t.detail = why;
        }
        Outcome::Failed(why) => {
            t.state = TargetState::Failed;
            t.detail = why;
        }
    }
    let state = t.state;
    let subject = format!("revocation: {id} {node} {state:?}");
    crate::executor_trust::write_file_locked(store, &rel(id), &rec, signer, &subject)?;
    if state == TargetState::Acknowledged {
        record_installed(store, node, generation, signer)?;
    }
    Ok(state)
}

fn record_installed(
    store: &Path,
    node: &str,
    generation: u64,
    signer: &crate::node::Signer,
) -> Result<(), String> {
    check_name("node", node)?;
    if installed_generation(store, node) >= generation {
        return Ok(());
    }
    let subject = format!("revocation: {node} installed generation {generation}");
    crate::executor_trust::write_file_locked(
        store,
        &installed_rel(node),
        &Installed { generation },
        signer,
        &subject,
    )
}

/// The revocation generation `node` has installed, 0 if none.
pub fn installed_generation(store: &Path, node: &str) -> u64 {
    std::fs::read_to_string(store.join(installed_rel(node)))
        .ok()
        .and_then(|t| yaml::parse::<Installed>(&t).ok())
        .map(|i| i.generation)
        .unwrap_or(0)
}

/// A node installs the latest generation (a new node does this before it is
/// sent anything). Returns the generation installed.
pub fn install_latest(
    store: &Path,
    node: &str,
    signer: &crate::node::Signer,
) -> Result<u64, String> {
    let _guard = crate::roster::hold_write_lock(store)?;
    let latest = latest_generation(store)?;
    if latest > 0 {
        record_installed(store, node, latest, signer)?;
    }
    Ok(latest)
}

/// May `node` be sent material for `subject` of `kind`? Not when the subject
/// is revoked, and not when the node has not installed the latest generation.
pub fn material_gate(store: &Path, node: &str, kind: &str, subject: &str) -> Result<(), String> {
    if is_revoked(store, kind, subject)? {
        return Err(format!("{kind} {subject} is revoked"));
    }
    let latest = latest_generation(store)?;
    let have = installed_generation(store, node);
    if have < latest {
        return Err(format!(
            "node {node} has installed revocation generation {have}, latest is {latest}: \
             install the latest generation first"
        ));
    }
    Ok(())
}

/// Send the order to every target that has not acknowledged and record each
/// outcome. A target the transport cannot reach is `unreachable`.
pub fn fan_out(
    store: &Path,
    id: &str,
    transport: &dyn Transport,
    now: u64,
    signer: &crate::node::Signer,
) -> Result<Report, String> {
    let rec = read(store, id)?;
    let order = Order::of(&rec);
    for t in rec
        .targets
        .iter()
        .filter(|t| t.state != TargetState::Acknowledged)
    {
        let outcome = match transport.deliver(&t.node, &order) {
            Ok(a) => Outcome::Acked(a),
            Err(DeliverError::Unreachable(w)) => Outcome::Unreachable(w),
            Err(DeliverError::Failed(w)) => Outcome::Failed(w),
        };
        record_outcome(store, id, &t.node, outcome, signer)?;
    }
    report(store, id, now)
}

/// The report for `id` at time `now`.
pub fn report(store: &Path, id: &str, now: u64) -> Result<Report, String> {
    let rec = read(store, id)?;
    let mut r = Report {
        id: rec.id.clone(),
        generation: rec.generation,
        acknowledged: Vec::new(),
        unreachable: Vec::new(),
        failed: Vec::new(),
        pending: Vec::new(),
        lease_expired: Vec::new(),
    };
    for t in &rec.targets {
        let bucket = if t.state == TargetState::Acknowledged {
            &mut r.acknowledged
        } else if t.lease_expires_at.is_some_and(|e| e <= now) {
            &mut r.lease_expired
        } else {
            match t.state {
                TargetState::Unreachable => &mut r.unreachable,
                TargetState::Failed => &mut r.failed,
                _ => &mut r.pending,
            }
        };
        bucket.push(t.node.clone());
    }
    Ok(r)
}

#[cfg(test)]
#[path = "revocation_tests.rs"]
mod revocation_tests;
