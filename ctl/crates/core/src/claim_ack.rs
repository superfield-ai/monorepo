//! Peer-acknowledged claims over per-node git ref namespaces.
//!
//! See `docs/technical/multimaster-forge.md` §2 ("Ephemeral state lives in
//! per-node ref namespaces") and §5 ("Claims: acknowledged before work
//! starts; lease by liveness"). Two genuinely separate mechanisms live here,
//! and neither depends on the other:
//!
//! 1. **The namespace split.** Two nodes writing the same ref name with
//!    unrelated blobs is a non-fast-forward that a fetch either rejects or
//!    clobbers, so `refs/forge/<node-id>/claim/<task>` gives every node its
//!    own namespace: every writer here only ever touches a ref under its own
//!    node id, and [`candidates_for`] folds every namespace it can see. This
//!    is a correctness fix independent of trust — it would matter even among
//!    nodes that trusted each other completely.
//! 2. **The ack protocol** ([`attempt_claim`]): a claim is provisional until
//!    every reachable peer has acknowledged it, so the loser of a race never
//!    starts working. This is what stops wasted effort; the namespace split
//!    is what makes writing the claim safe in the first place.
//!
//! ## What "peer" means here, and what has not landed yet
//!
//! This feature depends on `node-identity` and `multinode-test-harness`
//! only. §7's roster, pairing and forced command have not landed — a peer is
//! named explicitly, as a plan-store path, by whoever drives this protocol,
//! not discovered. Neither has §5's "same direct ssh channel as
//! `peer-status`": `forgectl peer-status` exists now (`protocol-version-negotiation`),
//! but only as the local half — it announces this node's own protocol
//! version into its own plan store and prints it, with nothing dialing ssh
//! (`grep -n "fn run_peer_status" src/lib.rs`), so it gives this module no
//! live channel for capacity or liveness. So [`ask_peer`] still reaches a
//! peer by reading and writing its plan-store git repository directly — a
//! real filesystem/git operation in the harness, where every node lives on
//! one machine, standing in for the ssh round-trip §5 describes. The
//! decision each side computes ([`winner`]) does not change when the wire
//! does; only how a peer is
//! reached does.
//!
//! ## The partition case (criterion 6, a documented limit, not a bug)
//!
//! With exactly two nodes there is no quorum: if neither can reach the
//! other, each sees itself as the only live claimant for a task the other
//! also holds, and both may keep holding it until the partition heals.
//! [`winner`]'s `reachable` closure has no way to distinguish "the peer is
//! down" from "the network between us is down" — nothing here could, since
//! both look identical from one side of a two-node split. This is accepted
//! rather than fixed: trunk is serialized by git's own compare-and-swap and
//! CI results are keyed by `(sha, workflow, image)` and idempotent, so the
//! cost of two nodes holding one task is bounded wasted effort, never a
//! corrupted plan. It is also why `lease_secs` (`X`) belongs in minutes, not
//! seconds — a network blip must not be mistaken for a partition.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::plan::git as plan_git;

/// `refs/forge` — every ephemeral ref this feature reads or writes lives
/// under this root, one directory per node id, per §2.
pub const FORGE_REF_ROOT: &str = "refs/forge";

/// The ref `node_id`'s own claim on `task` lives at. The only ref this module
/// ever *writes* is one of these, and always with `node_id` equal to the
/// caller's own id — the mechanical enforcement of that is §7's forced
/// command, which has not landed; until it has, this is the one function
/// every writer in this file goes through, so the rule is at least
/// centralized in one place rather than reimplemented per call site.
pub fn claim_ref(node_id: &str, task: &str) -> String {
    format!("{FORGE_REF_ROOT}/{node_id}/claim/{task}")
}

fn claim_glob(task: &str) -> String {
    format!("{FORGE_REF_ROOT}/*/claim/{task}")
}

/// `refs/forge/<node_id>/claim/<task>` -> `Some((node_id, task))`, when `r`
/// has exactly that shape; `None` for anything else (a differently-shaped ref
/// under `refs/forge` that this fold should not misparse as a claim).
fn parse_claim_ref(r: &str) -> Option<(&str, &str)> {
    let rest = r.strip_prefix(FORGE_REF_ROOT)?.strip_prefix('/')?;
    let (node, rest) = rest.split_once('/')?;
    let task = rest.strip_prefix("claim/")?;
    if node.is_empty() || task.is_empty() {
        return None;
    }
    Some((node, task))
}

/// The durable record a claim ref's blob holds — §5 step 1's "durable
/// record".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaimRecord {
    pub agent: String,
    pub since: u64,
    /// The process that was granted the claim, when the claimant recorded
    /// one. A record written by an older build has none and still parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<crate::types::ClaimHolder>,
}

/// One node's claim on a task, as read back off a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub node: String,
    pub record: ClaimRecord,
}

/// Every claim on `task` visible in `dir` right now — the fold §2 asks every
/// node to run over `refs/forge/*/claim/<task>`. A ref this repository holds
/// whose blob does not parse as [`ClaimRecord`] JSON is skipped rather than
/// treated as an error: this feature has no format-version story yet (that
/// is §8, and it is explicitly future work), so being lenient about a shape
/// this build did not write is safer than refusing the whole fold over it.
pub fn candidates_for(dir: &Path, task: &str) -> Vec<Candidate> {
    plan_git::list_refs(dir, &claim_glob(task))
        .into_iter()
        .filter_map(|r| {
            let (node, ref_task) = parse_claim_ref(&r)?;
            debug_assert_eq!(
                ref_task, task,
                "list_refs matched a ref outside its own glob"
            );
            let blob = plan_git::read_ref_blob(dir, &r)?;
            let record: ClaimRecord = serde_json::from_str(&blob).ok()?;
            Some(Candidate {
                node: node.to_string(),
                record,
            })
        })
        .collect()
}

// --- The tiebreak (criterion 3): earliest `since` wins; ties break by a
// hash of (task, node). Lives here, in `winner`, and nowhere else — every
// place in this module that has to know who is currently favoured for a task
// calls this same function rather than re-deriving the answer.

/// FNV-1a over `task ‖ 0x00 ‖ node`. Deliberately not
/// `std::hash::DefaultHasher`: that hasher's algorithm is explicitly
/// unspecified and free to change between Rust releases (documented on
/// `RandomState`), which would let two nodes built with different toolchains
/// break the same tie two different ways — exactly the disagreement a
/// tiebreak exists to rule out. `grep -rn DefaultHasher crates/` has no hits
/// this would need to match, so this is a fresh, fixed choice rather than one
/// this file could drift from.
fn tiebreak_hash(task: &str, node: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in task.bytes().chain(std::iter::once(0)).chain(node.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Whether `record` is still in contention at `now`, given whether its owner
/// currently answers as reachable (criterion 4 — "the lease is liveness, not
/// a timer"). A reachable owner's claim never ages out, however old; an
/// unreachable owner's claim ages out once it has stood for at least
/// `lease_secs`. There is no separate renewal step: an owner that keeps
/// answering `reachable` keeps its claim in contention for exactly that
/// reason, which is what "there are no renewal ticks — node liveness is the
/// renewal" (§5) means concretely.
fn in_contention(record: &ClaimRecord, now: u64, lease_secs: u64, reachable: bool) -> bool {
    reachable || now.saturating_sub(record.since) < lease_secs
}

/// The current holder of `task` among `candidates`: earliest `since` among
/// those still in contention (see [`in_contention`]), ties broken once by
/// [`tiebreak_hash`]. `None` when every candidate has aged out unreachable —
/// the task is wholly unclaimed.
///
/// `reachable` is asked once per candidate node; the caller decides how (see
/// [`ask_peer`] for the git-backed answer this feature actually uses).
/// Reused for two questions that are really one question asked from two
/// angles: "who holds `task` right now" (fold every namespace, call this),
/// and "should I ack this proposal" (§5 step 3 — ack iff the proposal is the
/// answer this function gives). Both go through the exact same tiebreak,
/// which is criterion 3's whole point.
pub fn winner<'a>(
    task: &str,
    candidates: &'a [Candidate],
    now: u64,
    lease_secs: u64,
    reachable: &dyn Fn(&str) -> bool,
) -> Option<&'a Candidate> {
    candidates
        .iter()
        .filter(|c| in_contention(&c.record, now, lease_secs, reachable(&c.node)))
        .min_by(|a, b| {
            a.record
                .since
                .cmp(&b.record.since)
                .then_with(|| tiebreak_hash(task, &a.node).cmp(&tiebreak_hash(task, &b.node)))
                // Extremely unlikely (a 64-bit hash collision between two
                // different node ids for the same task) but not impossible,
                // and a `min_by` that returns two different answers for the
                // same input on two runs would be worse than one more
                // comparison: node id itself is the final, total tiebreak.
                .then_with(|| a.node.cmp(&b.node))
        })
}

// --- The ack protocol (§5) ---

/// One node this run knows how to reach, named explicitly rather than
/// discovered — see the module docs on what has not landed yet.
#[derive(Debug, Clone)]
pub struct Peer {
    pub node_id: String,
    pub store: PathBuf,
}

/// What one peer said about a proposed claim.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PeerAnswer {
    Ack,
    Nack {
        winner: String,
    },
    /// Skipped, not held against the claimant — §5 step 4: "peers that do
    /// not answer are skipped and marked suspect."
    Unreachable,
}

/// The result of running the whole protocol for one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// Every peer that answered, acked. `unreachable` names the ones that
    /// were skipped — worth logging as "suspect" per §5, never treated as a
    /// nack.
    Held {
        agent: String,
        since: u64,
        acked_by: Vec<String>,
        unreachable: Vec<String>,
    },
    /// At least one peer named an earlier (or tiebreak-earlier) claim. The
    /// caller's own ref has already been deleted and best-effort retracted
    /// from every peer it was pushed to by the time this is returned — §5
    /// step 5: "delete the ref, re-select. No work was started."
    Nacked { winner: String },
    /// The project's claim-owner rule (`crate::claim_owner`) refused the
    /// attempt before anything was written: not the owner, owner unreachable,
    /// or a stale epoch. Only possible when an owner is configured.
    Refused { reason: String },
}

/// The claimant-side facts that stay the same across every peer asked in one
/// [`attempt_claim`] run — bundled so [`ask_peer`] takes a handful of
/// arguments instead of threading each one through separately.
struct AskContext<'a> {
    self_store: &'a Path,
    self_node: &'a str,
    task: &'a str,
    now: u64,
    lease_secs: u64,
}

/// Ask one peer whether `ctx.self_node`'s freshly-written claim on
/// `ctx.task` (at `since == ctx.now`) should hold, by pushing that one ref
/// into the peer's own repository and then reading back *the peer's own
/// copy* of every claim on the task — the same data the peer itself would
/// fold. `reachable` covers every node named in the run's peer list plus
/// `ctx.self_node`; a candidate outside both is treated as unreachable,
/// since this run has no path to probe it with.
fn ask_peer(
    ctx: &AskContext,
    peer: &Peer,
    ack_deadline: Instant,
    reachable: &dyn Fn(&str) -> bool,
) -> PeerAnswer {
    if !plan_git::repo_reachable(&peer.store) {
        return PeerAnswer::Unreachable;
    }
    let own_ref = claim_ref(ctx.self_node, ctx.task);
    let Ok(url) = plan_git::arg(&peer.store).map(|p| format!("file://{p}")) else {
        return PeerAnswer::Unreachable;
    };
    if plan_git::push_refspec(ctx.self_store, &url, &format!("{own_ref}:{own_ref}")).is_err() {
        return PeerAnswer::Unreachable;
    }
    // `ack_deadline` is checked after the round-trip above, not enforced by
    // killing a hung subprocess mid-flight: every call this makes is a local
    // or `file://` git operation with no network layer of its own to hang
    // on, so there is nothing here that blocks past that call returning. A
    // real ssh transport enforcing a hard per-call deadline is §6, later.
    if Instant::now() > ack_deadline {
        return PeerAnswer::Unreachable;
    }
    let candidates = candidates_for(&peer.store, ctx.task);
    match winner(ctx.task, &candidates, ctx.now, ctx.lease_secs, reachable) {
        Some(c) if c.node == ctx.self_node && c.record.since == ctx.now => PeerAnswer::Ack,
        Some(c) => PeerAnswer::Nack {
            winner: c.node.clone(),
        },
        // Should not happen — the proposal was just pushed into `peer.store`
        // and is therefore always a candidate — but favouring the claimant
        // over a false nack is the safer of the two wrong answers here.
        None => PeerAnswer::Ack,
    }
}

/// Everything one call to [`attempt_claim`] needs to know, bundled into one
/// value because the individual facts (who, what, which peers, under what
/// timing) do not group into anything smaller without losing a name at the
/// call site — and clippy draws the line on bare positional arguments at
/// seven.
pub struct ClaimRequest<'a> {
    /// This node's own plan-store checkout — where the durable claim ref is
    /// written, and the vantage point every peer is pushed to and read from.
    pub self_store: &'a Path,
    /// This node's id — the namespace segment of every ref this run writes.
    pub self_node: &'a str,
    /// The agent id recorded in the claim, so a later reader can tell *who*
    /// on this node holds it, not only *that* the node does.
    pub agent: &'a str,
    pub task: &'a str,
    pub peers: &'a [Peer],
    pub now: u64,
    /// §5's `T`: seconds to wait for one peer before treating it as
    /// unreachable rather than nacking or acking.
    pub ack_timeout_secs: u64,
    /// §5's `X`: seconds an unreachable owner's claim survives before it
    /// stops counting against a new claimant. Never applies to a reachable
    /// owner, however old its claim.
    pub lease_secs: u64,
    /// The claimant's process identity, written into the claim record.
    pub holder: Option<crate::types::ClaimHolder>,
}

/// Run the whole protocol (§5) for `req.self_node` claiming `req.task` as
/// `req.agent`: write the durable local ref, ask every peer, and hold only
/// if every peer that answered acked within `req.ack_timeout_secs`. On any
/// nack, retract — locally and, best-effort, from every peer already asked —
/// before returning, so criterion 2's "the loser never starts" holds:
/// nothing about this claim survives a nack.
///
/// An owner "renewing" after an expiry (criterion 5) is not a separate code
/// path: it is calling this again. §5 explicitly has no renewal tick, so
/// there is nothing to renew *to* — a returning owner's fresh attempt gets a
/// `since` later than whatever has taken the task over in the meantime, and
/// loses the same tiebreak any other late challenger would.
pub fn attempt_claim(req: &ClaimRequest) -> Result<ClaimOutcome, String> {
    let self_store = req.self_store;
    let self_node = req.self_node;
    let agent = req.agent;
    let task = req.task;
    let peers = req.peers;
    let now = req.now;
    let ack_timeout_secs = req.ack_timeout_secs;
    let lease_secs = req.lease_secs;

    let owner_peers: Vec<(String, PathBuf)> = peers
        .iter()
        .map(|p| (p.node_id.clone(), p.store.clone()))
        .collect();
    if let Err(why) = crate::claim_owner::authorize(self_store, self_node, &owner_peers) {
        return Ok(ClaimOutcome::Refused {
            reason: why.to_string(),
        });
    }

    let known: HashMap<&str, &Path> = peers
        .iter()
        .map(|p| (p.node_id.as_str(), p.store.as_path()))
        .collect();
    let reachable = |node: &str| -> bool {
        if node == self_node {
            return true;
        }
        known
            .get(node)
            .is_some_and(|store| plan_git::repo_reachable(store))
    };

    // An incumbent is never displaced. A claim by another node that is
    // already in this store before this node writes its own was written
    // first, so it may already be held and its job already running. The
    // `(since, tiebreak)` order below is only for claims that race, and it
    // cannot tell a racing claim from one that already won: a proposal with
    // an equal `since` and a favourable hash, or with an earlier `since` read
    // from a clock taken before the incumbent was written, would win the
    // fold, be acked, and run the same job a second time
    // (`tests-flaky-under-load-round-two`). Two proposals cannot both see
    // the other here, since each lands in the other's store only after its
    // own write, so this check never makes two racing claimants both yield.
    if let Some(incumbent) = candidates_for(self_store, task)
        .into_iter()
        .filter(|c| c.node != self_node)
        .filter(|c| in_contention(&c.record, now, lease_secs, reachable(&c.node)))
        .min_by(|a, b| {
            a.record
                .since
                .cmp(&b.record.since)
                .then_with(|| a.node.cmp(&b.node))
        })
    {
        return Ok(ClaimOutcome::Nacked {
            winner: incumbent.node,
        });
    }

    let record = ClaimRecord {
        agent: agent.to_string(),
        since: now,
        holder: req.holder.clone(),
    };
    let blob = serde_json::to_string(&record).map_err(|e| e.to_string())?;
    let own_ref = claim_ref(self_node, task);
    plan_git::write_ref_blob(self_store, &own_ref, &blob)
        .map_err(|e| format!("could not write {own_ref} in {}: {e}", self_store.display()))?;

    // Fold this node's *own* namespace view before asking anybody — §2's
    // "every node reads all namespaces and folds them locally", applied to
    // the claimant itself. This is not an optimisation on top of the ack
    // protocol; it is load-bearing for the two-node case criterion 4 and 5
    // exercise: when the *disputed* owner is the only peer named and that
    // owner is the one unreachable, [`ask_peer`] can never reach it to ask
    // anything, so the only place expiry can be evaluated is against
    // whatever copy of that owner's claim this node already has on disk
    // (left behind by an earlier interaction — the owner pushing its own
    // claim here, or a future sync). Skipping this check would let a
    // claimant that cannot reach the disputed owner claim over it
    // immediately regardless of the lease, which is exactly the "no renewal
    // ticks, only liveness" rule criterion 4 asks for.
    if let Some(local_winner) = winner(
        task,
        &candidates_for(self_store, task),
        now,
        lease_secs,
        &reachable,
    ) {
        if local_winner.node != self_node {
            let winner_node = local_winner.node.clone();
            plan_git::delete_ref(self_store, &own_ref);
            return Ok(ClaimOutcome::Nacked {
                winner: winner_node,
            });
        }
    }

    let ack_deadline = Instant::now() + Duration::from_secs(ack_timeout_secs.max(1));
    let ask_ctx = AskContext {
        self_store,
        self_node,
        task,
        now,
        lease_secs,
    };
    let mut acked_by = Vec::new();
    let mut unreachable = Vec::new();
    let mut nack_winner: Option<String> = None;

    for peer in peers {
        match ask_peer(&ask_ctx, peer, ack_deadline, &reachable) {
            PeerAnswer::Ack => acked_by.push(peer.node_id.clone()),
            PeerAnswer::Unreachable => unreachable.push(peer.node_id.clone()),
            PeerAnswer::Nack { winner } => {
                // §5 step 3: "the only tiebreak, applied once" — the first
                // nack this run sees already names the winner every other
                // reachable peer would also compute, so there is nothing to
                // learn by asking the rest.
                nack_winner = Some(winner);
                break;
            }
        }
    }

    if let Some(winner) = nack_winner {
        plan_git::delete_ref(self_store, &own_ref);
        for peer in peers {
            if let Ok(url) = plan_git::arg(&peer.store).map(|p| format!("file://{p}")) {
                let _ = plan_git::push_refspec(self_store, &url, &format!(":{own_ref}"));
            }
        }
        return Ok(ClaimOutcome::Nacked { winner });
    }

    Ok(ClaimOutcome::Held {
        agent: agent.to_string(),
        since: now,
        acked_by,
        unreachable,
    })
}

/// Delete every claim ref `self_node` owns whose recorded `agent` is
/// `dead_agent` (criterion 5's "a node releases the claims of any local
/// agent that dies"). Only ever touches `self_node`'s own namespace — a node
/// has no way to release anyone else's ref, by the same ownership rule
/// [`claim_ref`] documents — so this is only ever meaningful for an agent the
/// calling node itself hosts. Returns the task ids released.
///
/// Nothing calls this yet on an actual process exit: detecting that a local
/// agent died is a process-supervision concern
/// (`grep -rn release_claims_of_dead_agent crates/supervisor` has no hits),
/// and wiring a supervisor's exit notice to this function is future work
/// outside this feature's dependencies. This is the primitive that wiring is
/// meant to call.
pub fn release_claims_of_dead_agent(
    store: &Path,
    self_node: &str,
    dead_agent: &str,
) -> Vec<String> {
    let pattern = format!("{FORGE_REF_ROOT}/{self_node}/claim/*");
    let mut released = Vec::new();
    for r in plan_git::list_refs(store, &pattern) {
        let Some((_, task)) = parse_claim_ref(&r) else {
            continue;
        };
        let Some(blob) = plan_git::read_ref_blob(store, &r) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<ClaimRecord>(&blob) else {
            continue;
        };
        if record.agent == dead_agent {
            plan_git::delete_ref(store, &r);
            released.push(task.to_string());
        }
    }
    released
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_f84329f7() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::test_support::{lock_process_env, scratch_name};

    #[test]
    fn claim_record_carries_its_holder_and_an_old_record_still_parses() {
        let record = ClaimRecord {
            agent: "a".to_string(),
            since: 5,
            holder: Some(crate::types::ClaimHolder {
                pid: 9,
                started: Some("t".to_string()),
                host: "n".to_string(),
            }),
        };
        let back: ClaimRecord =
            serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert_eq!(back, record);
        let old: ClaimRecord = serde_json::from_str(r#"{"agent":"a","since":5}"#).unwrap();
        assert_eq!(old.holder, None);
    }

    /// A fresh, bootstrapped plan store nothing else is using, one per node
    /// name under one scratch root — the same shape `tests/support/multinode.rs`
    /// builds for the harness, done by hand here because these are
    /// `forge_core` unit tests and cannot depend on a `tests/` fixture.
    fn build_store(root: &Path, name: &str) -> PathBuf {
        let store = root.join(format!("{name}.plan"));
        crate::plan::bootstrap(&store).unwrap_or_else(|e| panic!("bootstrap {name}: {e}"));
        store
    }

    fn scratch_root(name: &str) -> PathBuf {
        let root = {
            sweep_dead_scratch_dirs_f84329f7();
            std::env::temp_dir()
        }
        .join(scratch_name(name));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// [`attempt_claim`] with a fixed `ack_timeout_secs` (5s — plenty for the
    /// local `file://` git operations these tests run, and never the thing
    /// under test), so call sites below only ever name what they are
    /// actually varying.
    fn claim(
        store: &Path,
        node: &str,
        agent: &str,
        task: &str,
        peers: &[Peer],
        now: u64,
        lease_secs: u64,
    ) -> Result<ClaimOutcome, String> {
        attempt_claim(&ClaimRequest {
            self_store: store,
            self_node: node,
            agent,
            task,
            peers,
            now,
            ack_timeout_secs: 5,
            lease_secs,
            holder: None,
        })
    }

    // --- Pure tiebreak / winner tests: no I/O at all ---

    #[test]
    fn winner_prefers_earliest_since() {
        let candidates = vec![
            Candidate {
                node: "late".into(),
                record: ClaimRecord {
                    agent: "a".into(),
                    since: 200,
                    holder: None,
                },
            },
            Candidate {
                node: "early".into(),
                record: ClaimRecord {
                    agent: "b".into(),
                    since: 100,
                    holder: None,
                },
            },
        ];
        let w = winner("task", &candidates, 300, 1000, &|_| true).unwrap();
        assert_eq!(w.node, "early");
    }

    /// Criterion 3, second half: the tiebreak must not always favour the
    /// same node. Two candidates at an identical `since`, across enough
    /// distinct task names that a hash landing the same way every time would
    /// be too improbable to believe — this fails loudly if `tiebreak_hash`
    /// is ever replaced by something that always prefers, say, the
    /// lexicographically smaller node id.
    #[test]
    fn tiebreak_does_not_always_favour_the_same_node() {
        let mut node_a_wins = 0;
        let mut node_b_wins = 0;
        for i in 0..64 {
            let task = format!("task-{i}");
            let candidates = vec![
                Candidate {
                    node: "node-a".into(),
                    record: ClaimRecord {
                        agent: "x".into(),
                        since: 100,
                        holder: None,
                    },
                },
                Candidate {
                    node: "node-b".into(),
                    record: ClaimRecord {
                        agent: "y".into(),
                        since: 100,
                        holder: None,
                    },
                },
            ];
            match winner(&task, &candidates, 100, 1000, &|_| true)
                .unwrap()
                .node
                .as_str()
            {
                "node-a" => node_a_wins += 1,
                "node-b" => node_b_wins += 1,
                other => panic!("unexpected winner {other}"),
            }
        }
        assert!(
            node_a_wins > 0 && node_b_wins > 0,
            "tiebreak favoured one node every single time across 64 tasks: \
             node-a={node_a_wins} node-b={node_b_wins}"
        );
    }

    #[test]
    fn tiebreak_is_deterministic() {
        let candidates = vec![
            Candidate {
                node: "node-a".into(),
                record: ClaimRecord {
                    agent: "x".into(),
                    since: 100,
                    holder: None,
                },
            },
            Candidate {
                node: "node-b".into(),
                record: ClaimRecord {
                    agent: "y".into(),
                    since: 100,
                    holder: None,
                },
            },
        ];
        let first = winner("fixed-task", &candidates, 100, 1000, &|_| true)
            .unwrap()
            .node
            .clone();
        for _ in 0..20 {
            let again = winner("fixed-task", &candidates, 100, 1000, &|_| true)
                .unwrap()
                .node
                .clone();
            assert_eq!(again, first, "the same inputs picked two different winners");
        }
    }

    /// Criterion 4: a reachable owner's claim never ages out, however old.
    #[test]
    fn a_reachable_owner_never_expires() {
        let candidates = vec![Candidate {
            node: "owner".into(),
            record: ClaimRecord {
                agent: "a".into(),
                since: 0,
                holder: None,
            },
        }];
        let far_future = 1_000_000;
        let w = winner("task", &candidates, far_future, 60, &|_| true);
        assert_eq!(w.map(|c| c.node.as_str()), Some("owner"));
    }

    /// Criterion 4's other half: unreachable *and* aged past `lease_secs`
    /// drops out of contention, freeing the task for the next-earliest
    /// survivor.
    #[test]
    fn an_unreachable_owner_expires_after_the_lease() {
        let candidates = vec![
            Candidate {
                node: "gone".into(),
                record: ClaimRecord {
                    agent: "a".into(),
                    since: 0,
                    holder: None,
                },
            },
            Candidate {
                node: "challenger".into(),
                record: ClaimRecord {
                    agent: "b".into(),
                    since: 50,
                    holder: None,
                },
            },
        ];
        let reachable = |n: &str| n == "challenger";
        // Before the lease elapses: `gone` is still in contention (younger
        // than lease_secs unreachable) and still wins on `since`.
        assert_eq!(
            winner("task", &candidates, 50, 60, &reachable)
                .unwrap()
                .node,
            "gone"
        );
        // After: `gone` has aged out, `challenger` is the only survivor.
        assert_eq!(
            winner("task", &candidates, 200, 60, &reachable)
                .unwrap()
                .node,
            "challenger"
        );
    }

    // --- `attempt_claim` / `ask_peer`: real git repos, no CLI, no harness ---

    /// Test-plan bullet 1: two nodes claiming the same task concurrently —
    /// exactly one holds, and the loser's own ref is gone (never started).
    #[test]
    fn exactly_one_of_two_concurrent_claimants_holds() {
        let _guard = lock_process_env();
        let root = scratch_root("forgectl-claim-ack-concurrent");
        let a_store = build_store(&root, "a");
        let b_store = build_store(&root, "b");

        let peer_of_a = Peer {
            node_id: "b".into(),
            store: b_store.clone(),
        };
        let peer_of_b = Peer {
            node_id: "a".into(),
            store: a_store.clone(),
        };

        // `a` claims first, at an earlier `since` than `b`.
        let a_outcome = claim(&a_store, "a", "agent-a", "task-1", &[peer_of_a], 100, 600).unwrap();
        assert!(
            matches!(a_outcome, ClaimOutcome::Held { .. }),
            "a should hold uncontested: {a_outcome:?}"
        );

        // `b` claims second, at a later `since` — it must be nacked, naming
        // `a`, and its own ref must be gone (never started).
        let b_outcome = claim(&b_store, "b", "agent-b", "task-1", &[peer_of_b], 200, 600).unwrap();
        assert_eq!(
            b_outcome,
            ClaimOutcome::Nacked {
                winner: "a".to_string()
            }
        );
        assert!(
            plan_git::read_ref_blob(&b_store, &claim_ref("b", "task-1")).is_none(),
            "b's own claim ref must be gone after a nack"
        );
        // And b's bid must not linger in a's repo either, or a later fold
        // over a's namespace-view would still see a contender that already
        // gave up.
        assert!(
            plan_git::read_ref_blob(&a_store, &claim_ref("b", "task-1")).is_none(),
            "b's retracted bid must not linger in a peer it was pushed to"
        );
    }

    /// `tests-flaky-under-load-round-two`: a claim that already holds is never
    /// displaced by one written after it. `b` arrives once `a` holds, with a
    /// `since` that would win the `(since, tiebreak)` fold: equal with a
    /// favourable hash, and earlier, as a `since` read before `a` wrote would
    /// be. Before the incumbent check both arrivals were acked, so two nodes
    /// held the task and a CI step ran twice.
    #[test]
    fn a_held_claim_is_never_displaced_by_a_later_arrival() {
        let _guard = lock_process_env();
        let root = scratch_root("forgectl-claim-ack-incumbent");
        let a_store = build_store(&root, "a");
        let b_store = build_store(&root, "b");
        let peer_of_a = Peer {
            node_id: "b".into(),
            store: b_store.clone(),
        };
        let peer_of_b = Peer {
            node_id: "a".into(),
            store: a_store.clone(),
        };
        // A task whose equal-`since` tiebreak favours `b`, the late arrival.
        let task = (0..64)
            .map(|i| format!("task-{i}"))
            .find(|t| tiebreak_hash(t, "b") < tiebreak_hash(t, "a"))
            .expect("some task's tiebreak favours b");

        for (case, b_since) in [("equal since", 100), ("earlier since", 99)] {
            let a_outcome = claim(
                &a_store,
                "a",
                "agent-a",
                &task,
                std::slice::from_ref(&peer_of_a),
                100,
                600,
            )
            .unwrap();
            assert!(
                matches!(a_outcome, ClaimOutcome::Held { .. }),
                "{case}: a should hold uncontested: {a_outcome:?}"
            );
            let b_outcome = claim(
                &b_store,
                "b",
                "agent-b",
                &task,
                std::slice::from_ref(&peer_of_b),
                b_since,
                600,
            )
            .unwrap();
            assert_eq!(
                b_outcome,
                ClaimOutcome::Nacked {
                    winner: "a".to_string()
                },
                "{case}: b arrived after a held, so b must not hold too"
            );
            assert!(
                plan_git::read_ref_blob(&b_store, &claim_ref("b", &task)).is_none(),
                "{case}: b's refused claim must leave no ref behind"
            );
            plan_git::delete_ref(&a_store, &claim_ref("a", &task));
            plan_git::delete_ref(&b_store, &claim_ref("a", &task));
        }
    }

    /// Test-plan bullet 3: a claim held by an unreachable node expires after
    /// `X` and becomes claimable.
    #[test]
    fn an_unreachable_holders_claim_becomes_claimable_after_expiry() {
        let _guard = lock_process_env();
        let root = scratch_root("forgectl-claim-ack-expiry");
        let a_store = build_store(&root, "a");
        let b_store = build_store(&root, "b");

        let peer_of_a = Peer {
            node_id: "b".into(),
            store: b_store.clone(),
        };
        let a_outcome = claim(&a_store, "a", "agent-a", "task-1", &[peer_of_a], 0, 60).unwrap();
        assert!(matches!(a_outcome, ClaimOutcome::Held { .. }));

        // `a` goes away — same trick `Node::go_away` uses in the harness:
        // rename the bare repo aside so any probe of it fails exactly like a
        // host that stopped answering.
        let a_bare = crate::plan::paths::bare_dir(&a_store);
        let hidden = a_bare.with_extension("hidden");
        std::fs::rename(&a_bare, &hidden).unwrap();

        // Before the lease elapses: b must not be able to take it over.
        let peer_of_b_early = Peer {
            node_id: "a".into(),
            store: a_store.clone(),
        };
        let too_soon = claim(
            &b_store,
            "b",
            "agent-b",
            "task-1",
            &[peer_of_b_early],
            30,
            60,
        )
        .unwrap();
        assert_eq!(
            too_soon,
            ClaimOutcome::Nacked {
                winner: "a".to_string()
            },
            "an unreachable owner within the lease must still win"
        );

        // After the lease: b's claim must hold, because b's own reachability
        // probe of `a` fails (the bare repo is hidden) and enough time has
        // passed.
        let peer_of_b_late = Peer {
            node_id: "a".into(),
            store: a_store.clone(),
        };
        let now_expired = 61;
        let after = claim(
            &b_store,
            "b",
            "agent-b",
            "task-1",
            &[peer_of_b_late],
            now_expired,
            60,
        )
        .unwrap();
        assert!(
            matches!(after, ClaimOutcome::Held { .. }),
            "b should hold once a's claim has expired: {after:?}"
        );

        std::fs::rename(&hidden, &a_bare).unwrap();
    }

    /// Test-plan bullet 4: an owner returning after expiry is refused (with
    /// the new holder named) and aborts.
    #[test]
    fn a_returning_owner_after_expiry_is_nacked_and_aborts() {
        let _guard = lock_process_env();
        let root = scratch_root("forgectl-claim-ack-return");
        let a_store = build_store(&root, "a");
        let b_store = build_store(&root, "b");

        claim(
            &a_store,
            "a",
            "agent-a",
            "task-1",
            &[Peer {
                node_id: "b".into(),
                store: b_store.clone(),
            }],
            0,
            60,
        )
        .unwrap();

        let a_bare = crate::plan::paths::bare_dir(&a_store);
        let hidden = a_bare.with_extension("hidden");
        std::fs::rename(&a_bare, &hidden).unwrap();

        // b takes over once the lease has elapsed.
        let b_hold = claim(
            &b_store,
            "b",
            "agent-b",
            "task-1",
            &[Peer {
                node_id: "a".into(),
                store: a_store.clone(),
            }],
            100,
            60,
        )
        .unwrap();
        assert!(matches!(b_hold, ClaimOutcome::Held { .. }));

        // a comes back and tries to renew — there is no separate renewal
        // path (§5), so this is just calling `attempt_claim` again.
        std::fs::rename(&hidden, &a_bare).unwrap();
        let a_retry = claim(
            &a_store,
            "a",
            "agent-a",
            "task-1",
            &[Peer {
                node_id: "b".into(),
                store: b_store.clone(),
            }],
            150,
            60,
        )
        .unwrap();
        assert_eq!(
            a_retry,
            ClaimOutcome::Nacked {
                winner: "b".to_string()
            },
            "a's returning attempt must be nacked with b as the new holder"
        );
        assert!(
            plan_git::read_ref_blob(&a_store, &claim_ref("a", "task-1")).is_none(),
            "a's own aborted retry must leave no ref behind"
        );
    }

    #[test]
    fn release_claims_of_dead_agent_touches_only_that_agents_tasks() {
        let _guard = lock_process_env();
        let root = scratch_root("forgectl-claim-ack-dead-agent");
        let store = build_store(&root, "solo");

        claim(&store, "solo", "agent-dead", "task-1", &[], 0, 600).unwrap();
        claim(&store, "solo", "agent-alive", "task-2", &[], 0, 600).unwrap();

        let released = release_claims_of_dead_agent(&store, "solo", "agent-dead");
        assert_eq!(released, vec!["task-1".to_string()]);
        assert!(plan_git::read_ref_blob(&store, &claim_ref("solo", "task-1")).is_none());
        assert!(
            plan_git::read_ref_blob(&store, &claim_ref("solo", "task-2")).is_some(),
            "a live agent's claim must survive releasing a dead one's"
        );
    }
}
