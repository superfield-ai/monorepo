//! Purge orchestration across the knowledge store and the operation runtime
//! (`ctx-purge-withdrawal`, `docs/contextctl/architecture.md` §12.2).
//!
//! The order is what makes a purge safe, and each step is durable before the
//! next begins:
//!
//! 1. **The barrier** ([`contextctl::purge::commit_barrier`]): one knowledge
//!    commit that withdraws the source, its revisions and every projection
//!    derived from it. From this commit nothing reads any of it.
//! 2. **Fencing.** Every non-terminal operation that reads the source, or holds a
//!    retained candidate built from withdrawn content, is cancelled through the
//!    runtime's guard: a durable fence, or completion from a receipt if its
//!    publication already committed. A publication racing the purge either lands
//!    before the barrier or is refused.
//! 3. **Staged candidates** built from withdrawn content are discarded.
//! 4. **Acknowledgement.** Only now does the caller hear the purge succeeded.
//! 5. **Physical cleanup** removes bytes, empties directories that carried the
//!    name and finishes the ledger. It can stop at any point and be resumed by
//!    [`resume`]; it never makes anything readable, because visibility is decided
//!    by the barrier, not by whether a file is still on disk.
//!
//! A step that is lost to a crash is found again by [`resume`] from the ledger and
//! the store alone. The ledger holds counts and a salted reference, not names.

use contextctl::purge::{
    commit_barrier, erase, finish_if_clean, plan, BarrierReceipt, CleanupProgress, Ledger,
    LedgerEntry, PurgeError, PurgeSubject,
};
use contextctl::schema::Identifier;
use contextctl::store::NamespaceStore;
use flowd_authority::context_ops::executor::CandidateStore;
use flowd_authority::context_ops::{
    CancelReply, ContextOperationRuntime, OperationRecord, RuntimeError,
};
use forge_flowd_protocol::OperationId;

use crate::context_publication::receipt_for;

#[derive(Debug)]
pub enum PurgeFlowError {
    Purge(PurgeError),
    Runtime(RuntimeError),
    Io(std::io::Error),
    InjectedCrash(&'static str),
}

impl std::fmt::Display for PurgeFlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PurgeFlowError::Purge(e) => write!(f, "{e}"),
            PurgeFlowError::Runtime(e) => write!(f, "{e}"),
            PurgeFlowError::Io(e) => write!(f, "io: {e}"),
            PurgeFlowError::InjectedCrash(at) => write!(f, "injected crash {at}"),
        }
    }
}

impl std::error::Error for PurgeFlowError {}

impl From<PurgeError> for PurgeFlowError {
    fn from(e: PurgeError) -> Self {
        PurgeFlowError::Purge(e)
    }
}
impl From<RuntimeError> for PurgeFlowError {
    fn from(e: RuntimeError) -> Self {
        PurgeFlowError::Runtime(e)
    }
}
impl From<std::io::Error> for PurgeFlowError {
    fn from(e: std::io::Error) -> Self {
        PurgeFlowError::Io(e)
    }
}

pub struct PurgeParts<'a> {
    pub runtime: &'a ContextOperationRuntime,
    pub store: &'a NamespaceStore,
    pub candidates: &'a CandidateStore,
}

/// What the caller is told once the purge is real.
#[derive(Debug)]
pub struct PurgeAck {
    pub barrier: BarrierReceipt,
    /// Operations fenced or completed from a receipt, by what happened to each.
    pub operations: Vec<(OperationId, CancelReply)>,
    pub candidates_discarded: usize,
}

/// Test hooks for the windows between the steps.
#[derive(Debug, Default, Clone, Copy)]
pub struct PurgeFaults {
    pub after_barrier: bool,
    pub after_fencing: bool,
}

/// A step input names a source as `source:<id>`.
pub fn reads_source(record: &OperationRecord, source_id: &str) -> bool {
    let wanted = format!("source:{source_id}");
    record.plan.steps.iter().any(|s| s.inputs.contains(&wanted))
}

fn fence_step(
    parts: &PurgeParts<'_>,
    ledger: &Ledger,
    barrier: &str,
    matches_source: &dyn Fn(&OperationRecord) -> bool,
    now: u64,
) -> Result<Vec<(OperationId, CancelReply)>, PurgeFlowError> {
    let namespace = parts.store.namespace().as_str().to_string();
    let snapshot = parts.store.snapshot();
    // Operations holding a retained candidate built from withdrawn content.
    let tainted: std::collections::HashSet<OperationId> = parts
        .candidates
        .list()
        .into_iter()
        .filter(|c| {
            c.envelope
                .inputs
                .iter()
                .any(|i| snapshot.is_digest_withdrawn(&i.digest))
        })
        .map(|c| c.envelope.operation_id)
        .collect();
    let fenced = parts.runtime.fence_matching(
        &namespace,
        &|r| matches_source(r) || tainted.contains(&r.operation_id),
        &|op| receipt_for(parts.store, op),
        now,
    )?;
    ledger.append(&LedgerEntry::Fenced {
        barrier: barrier.to_string(),
        operations: fenced.len(),
    })?;
    Ok(fenced)
}

fn discard_step(parts: &PurgeParts<'_>, ledger: &Ledger, barrier: &str) -> std::io::Result<usize> {
    let snapshot = parts.store.snapshot();
    let mut discarded = 0;
    for c in parts.candidates.list() {
        let withdrawn = c
            .envelope
            .inputs
            .iter()
            .any(|i| snapshot.is_digest_withdrawn(&i.digest));
        // A candidate of an operation that was fenced is not publishable
        // either; its bytes may carry what was withdrawn.
        let fenced = parts
            .runtime
            .get(c.envelope.operation_id)
            .is_some_and(|r| r.cancellation_fence.is_some());
        if withdrawn || fenced {
            parts.candidates.discard(&c);
            discarded += 1;
        }
    }
    ledger.append(&LedgerEntry::Discarded {
        barrier: barrier.to_string(),
        candidates: discarded,
    })?;
    Ok(discarded)
}

/// Purge `subject`. Returns only after the barrier is committed, source-backed
/// operations are fenced and staged candidates are discarded; physical cleanup
/// is then owed and visible in the ledger ([`pending`]).
pub fn purge_source(
    parts: &PurgeParts<'_>,
    subject: &PurgeSubject,
    barrier_id: &str,
    principal: &str,
    faults: PurgeFaults,
    now: u64,
) -> Result<PurgeAck, PurgeFlowError> {
    let ledger = Ledger::open(parts.store.root())?;
    let purge_plan = plan(parts.store, subject)?;
    // The barrier takes the operation guard like any publication, cancellation
    // or revocation: a publication either committed before it, or sees it.
    let barrier = parts
        .runtime
        .serialize(|| commit_barrier(parts.store, &ledger, &purge_plan, barrier_id, principal))?;
    if faults.after_barrier {
        return Err(PurgeFlowError::InjectedCrash("after the barrier"));
    }
    let source_id = subject.source_id.clone();
    let fenced = fence_step(
        parts,
        &ledger,
        barrier_id,
        &move |r| reads_source(r, &source_id),
        now,
    )?;
    if faults.after_fencing {
        return Err(PurgeFlowError::InjectedCrash("after fencing"));
    }
    let candidates_discarded = discard_step(parts, &ledger, barrier_id)?;
    Ok(PurgeAck {
        barrier,
        operations: fenced,
        candidates_discarded,
    })
}

/// Cleanup that is still owed, for an operator: counts and states, no names.
pub fn pending(store: &NamespaceStore) -> std::io::Result<Vec<CleanupProgress>> {
    Ok(Ledger::open(store.root())?.pending())
}

/// Finish whatever a crash left undone, using only the ledger and the store:
/// fence and discard (for barriers that committed), then erase and close.
pub fn resume(parts: &PurgeParts<'_>, now: u64) -> Result<Vec<String>, PurgeFlowError> {
    let ledger = Ledger::open(parts.store.root())?;
    let mut finished = Vec::new();
    for progress in ledger.pending() {
        if progress.barrier_commit.is_none() {
            // The purge never became real; nothing was withdrawn. The caller
            // can request it again.
            continue;
        }
        if progress.operations_fenced.is_none() {
            let source_ref = progress.source_ref.clone();
            let store = parts.store;
            fence_step(
                parts,
                &ledger,
                &progress.barrier,
                &move |r| {
                    source_ref.as_deref().is_some_and(|wanted| {
                        r.plan
                            .steps
                            .iter()
                            .any(|s| s.inputs.iter().any(|i| store.salted_ref("s", i) == wanted))
                    })
                },
                now,
            )?;
        }
        if progress.candidates_discarded.is_none() {
            discard_step(parts, &ledger, &progress.barrier)?;
        }
        erase(parts.store, &ledger, &progress.barrier)?;
        if finish_if_clean(parts.store, &ledger, &progress.barrier)? {
            finished.push(progress.barrier);
        }
    }
    Ok(finished)
}

/// Run the physical cleanup of one barrier now.
pub fn run_cleanup(
    parts: &PurgeParts<'_>,
    barrier_id: &str,
) -> Result<contextctl::store::EraseReport, PurgeFlowError> {
    let ledger = Ledger::open(parts.store.root())?;
    let report = erase(parts.store, &ledger, barrier_id)?;
    finish_if_clean(parts.store, &ledger, barrier_id)?;
    Ok(report)
}
