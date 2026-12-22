//! The queue and batch records as plan files, so every writer of a plan sees the same ones
//! (`ctl-shared-batch-and-queue-records`).
//!
//! They were born node-local, in `local.json`, and a plan that nobody shared stays that way. A plan is shared once,
//! by [`crate::Database::share_records`], which writes the marker `shared-records.yaml`. From then on:
//!
//! - `queue/<ticket>.yaml` is one ticket in the line, `batches/<name>.yaml` one composed batch, and
//!   `queue-conflicts/<ticket>.yaml` the paths that kept a ticket out of the line. Each is an entity like a barrier:
//!   one save, one commit, one conflict check, the compare-and-swap on the plan branch.
//! - A load that finds records of these kinds in `local.json` takes them in, and the next save commits them. The
//!   node-local copy is cleared only after that commit landed, so a crash at any point leaves one copy or both.
//! - The shared record wins over a node-local one of the same name. A node-local batch that differs from the shared
//!   one is kept where it is and named on stderr, never dropped.
//!
//! The order of the line is the order of `(seq, enqueued_at, ticket)`. Two writers that enter at once may pick one
//! `seq`; every reader breaks the tie the same way.
//!
//! Status: implemented, compile only, untested. The move is opt-in (`forgectl-hosted-plan --share-records`).
//!
//! A `forgectl` older than this reads neither the marker nor the three directories, and leaves them alone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::schema::{self, FileRead, PLAN_FORMAT_VERSION};
use super::sidecar::{self, StoreState};
use super::yaml;
use crate::batches::BatchRecord;
use crate::types::{ParkedTicket, QueueEntry, TermAnswer};
use crate::Database;

/// The file whose presence says a plan's queue and batch records are shared.
pub const MARKER: &str = "shared-records.yaml";
pub(super) const QUEUE: &str = "queue";
pub(super) const BATCHES: &str = "batches";
pub(super) const CONFLICTS: &str = "queue-conflicts";
/// Tickets that wait for an answer, and the answers. Born shared: `local.json` never held them.
pub(super) const PARKED: &str = "queue-parked";
pub(super) const ANSWERS: &str = "queue-answers";
/// Every kind this module owns.
pub(super) const KINDS: [&str; 5] = [QUEUE, BATCHES, CONFLICTS, PARKED, ANSWERS];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Marker {
    #[serde(default)]
    format_version: u32,
    /// Prose for whoever opens the file.
    #[serde(default)]
    note: String,
}

/// One record under one key, for the reason [`schema::FlakeAuditFile`] gives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RecordFile<T> {
    #[serde(default)]
    format_version: u32,
    record: T,
}

/// Why a ticket is not in the line: the paths its composition stopped at.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Conflict {
    ticket: String,
    paths: Vec<String>,
}

fn path_of(kind: &str, id: &str) -> PathBuf {
    Path::new(kind).join(format!("{id}.yaml"))
}

/// The `seq` each entry of `line` is written with: its own when that keeps the line in order, else one more than the
/// entry before it. An entry nobody moved keeps its file byte for byte.
fn numbered(line: &[QueueEntry]) -> Vec<QueueEntry> {
    let mut last: Option<(u64, u64, String)> = None;
    line.iter()
        .map(|entry| {
            let mut entry = entry.clone();
            let key = |e: &QueueEntry| (e.seq, e.enqueued_at, e.feature_id.clone());
            let before = last.as_ref().map_or(0, |l| l.0);
            if entry.seq == 0 || last.as_ref().is_some_and(|l| key(&entry) <= *l) {
                entry.seq = before + 1;
            }
            last = Some(key(&entry));
            entry
        })
        .collect()
}

/// Add the shared records of `db` to the projection. Nothing for a plan that is not shared.
pub(super) fn render(db: &Database, out: &mut BTreeMap<PathBuf, String>) -> Result<(), String> {
    if !db.records_shared {
        return Ok(());
    }
    fn put<T>(
        out: &mut BTreeMap<PathBuf, String>,
        kind: &str,
        id: &str,
        record: T,
    ) -> Result<(), String>
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq,
    {
        schema::validate_entity_id(kind, id)?;
        let file = RecordFile {
            format_version: PLAN_FORMAT_VERSION,
            record,
        };
        out.insert(path_of(kind, id), yaml::emit(&file)?);
        Ok(())
    }
    let marker = Marker {
        format_version: PLAN_FORMAT_VERSION,
        note: "The queue and batch records of this plan are plan files, seen by every writer"
            .into(),
    };
    out.insert(PathBuf::from(MARKER), yaml::emit(&marker)?);
    for entry in numbered(&db.merge_queue) {
        let id = entry.feature_id.clone();
        put(out, QUEUE, &id, entry)?;
    }
    for (name, batch) in &db.batches {
        put(out, BATCHES, name, batch.clone())?;
    }
    for (ticket, paths) in &db.composition_conflicts {
        let conflict = Conflict {
            ticket: ticket.clone(),
            paths: paths.clone(),
        };
        put(out, CONFLICTS, ticket, conflict)?;
    }
    for (ticket, parked) in &db.parked {
        put(out, PARKED, ticket, parked.clone())?;
    }
    for (term, answer) in &db.answers {
        put(out, ANSWERS, term, answer.clone())?;
    }
    Ok(())
}

fn records<T>(
    store: &Path,
    kind: &str,
    state: &mut StoreState,
    name_of: fn(&T) -> &str,
) -> Result<Vec<T>, String>
where
    T: serde::de::DeserializeOwned,
{
    let mut found = Vec::new();
    for slot in sidecar::index_active(store, kind)? {
        let Some(text) = sidecar::read_into_baseline(store, &slot.relative, state)? else {
            continue;
        };
        let read: FileRead<RecordFile<T>> =
            schema::read_versioned::<RecordFile<T>, RecordFile<T>>(&text)
                .map_err(|d| sidecar::corruption(&slot.relative, d))?;
        let Some(file) = sidecar::accept(read, &slot.relative, state) else {
            continue;
        };
        if name_of(&file.record) != slot.id {
            return Err(format!(
                "{} holds the record of {:?}; a plan file's name and its record must agree. Fix whichever is wrong.",
                slot.relative.display(),
                name_of(&file.record)
            ));
        }
        found.push(file.record);
    }
    Ok(found)
}

/// Read the shared records into `db`, over the node-local ones the sidecar just gave it.
///
/// What is only node-local joins the plan at the next save: a ticket goes to the end of the line.
pub(super) fn load(store: &Path, db: &mut Database, state: &mut StoreState) -> Result<(), String> {
    let marker = PathBuf::from(MARKER);
    let Some(text) = sidecar::read_into_baseline(store, &marker, state)? else {
        return Ok(());
    };
    let read = schema::read_versioned::<Marker, Marker>(&text)
        .map_err(|d| sidecar::corruption(&marker, d))?;
    sidecar::accept(read, &marker, state);
    db.records_shared = true;

    let local_line = std::mem::take(&mut db.merge_queue);
    let local_batches = std::mem::take(&mut db.batches);
    let local_conflicts = std::mem::take(&mut db.composition_conflicts);

    let mut line = records::<QueueEntry>(store, QUEUE, state, |e| &e.feature_id)?;
    line.sort_by(|a, b| {
        (a.seq, a.enqueued_at, &a.feature_id).cmp(&(b.seq, b.enqueued_at, &b.feature_id))
    });
    for batch in records::<BatchRecord>(store, BATCHES, state, |b| &b.name)? {
        db.batches.insert(batch.name.clone(), batch);
    }
    for conflict in records::<Conflict>(store, CONFLICTS, state, |c| &c.ticket)? {
        db.composition_conflicts
            .insert(conflict.ticket, conflict.paths);
    }

    for parked in records::<ParkedTicket>(store, PARKED, state, |p| &p.ticket)? {
        db.parked.insert(parked.ticket.clone(), parked);
    }
    for answer in records::<TermAnswer>(store, ANSWERS, state, |a| &a.term)? {
        db.answers.insert(answer.term.clone(), answer);
    }

    let moving = !(local_line.is_empty() && local_batches.is_empty() && local_conflicts.is_empty());
    for entry in local_line {
        if !line.iter().any(|e| e.feature_id == entry.feature_id) {
            line.push(entry);
        }
    }
    db.merge_queue = line;
    for (ticket, paths) in local_conflicts {
        db.composition_conflicts.entry(ticket).or_insert(paths);
    }
    for (name, batch) in local_batches {
        let why = match db.batches.get(&name) {
            Some(shared) if *shared == batch => continue,
            Some(_) => "the plan holds another record of that name",
            None if schema::validate_entity_id("batch", &name).is_err() => {
                "its name cannot be a plan file"
            }
            None => {
                db.batches.insert(name, batch);
                continue;
            }
        };
        eprintln!(
            "forgectl: batch {name} in {} stays there and is not used: {why}.",
            sidecar::local_path(store).display()
        );
        state.sidecars.kept.insert(name, batch);
    }
    state.sidecars.moving = moving;
    Ok(())
}
