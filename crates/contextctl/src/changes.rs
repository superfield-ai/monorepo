//! Change notifications (`ctx-channel-deliveries`,
//! `docs/contextctl/architecture.md` §6): authorized, at-least-once, resumable.
//!
//! A consumer takes a snapshot ([`snapshot_cursor`]) and gets a cursor at that
//! position. [`watch_changes`] returns what changed after the cursor that this
//! consumer may be told about, and a new cursor. A cursor is opaque and bound to
//! one principal and one scope: another principal's, another scope's or a
//! tampered one is `CursorInvalid`, and a position the journal no longer holds is
//! `CursorExpired`, which requires a new snapshot, never a silent skip.
//!
//! Delivery is at least once: a consumer that reconnects with its last cursor
//! sees the events after it again if it did not advance, and deduplicates by the
//! event identity, which is stable for a given principal, scope and commit
//! across reconnects and across journal rotation (positions are the logical
//! commit sequence, which rotation never renumbers).
//!
//! What a consumer is told is only what it may see. A change to something it may
//! not read produces no event, and nothing reveals that one was left out: events
//! carry opaque identities, not sequence numbers, and a batch states no counts
//! beyond its own events. A notification says a head moved. It never says a
//! consumer adopted the new revision; [`ChangeNotice::adopted`] is always false.

use crate::channel::ChannelError;
use crate::retrieval::{Caller, RevisionDoc};
use crate::store::{NamespaceStore, ObjectPath};

/// Which changes a consumer asked to hear about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub name: String,
    /// Only records of this kind, if set.
    pub kind: Option<String>,
}

impl Scope {
    fn label(&self) -> String {
        format!("{}|{}", self.name, self.kind.as_deref().unwrap_or("*"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Moved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeNotice {
    /// Stable for this principal and scope and commit, whatever the connection.
    pub event_id: String,
    pub kind: ChangeKind,
    pub record: String,
    pub revision: String,
    /// A notification never implies adoption by a consumer.
    pub adopted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub events: Vec<ChangeNotice>,
    pub next_cursor: String,
}

fn key_stream(store: &NamespaceStore, principal: &str, scope: &Scope) -> [u8; 8] {
    let h = store.salted_ref("k", &format!("{principal}|{}", scope.label()));
    let bytes =
        crate::schema::Digest::new(h.trim_start_matches("k:")).map(|d| d.as_str().to_string());
    let hex = bytes.unwrap_or_default();
    let mut out = [0u8; 8];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(hex.get(i * 2..i * 2 + 2).unwrap_or("00"), 16).unwrap_or(0);
    }
    out
}

fn encode(store: &NamespaceStore, principal: &str, scope: &Scope, position: u64) -> String {
    let mask = u64::from_be_bytes(key_stream(store, principal, scope));
    let mac = store.salted_ref("c", &format!("{principal}|{}|{position}", scope.label()));
    format!("c1.{:016x}.{}", position ^ mask, &mac[2..18])
}

fn decode(
    store: &NamespaceStore,
    principal: &str,
    scope: &Scope,
    cursor: &str,
) -> Result<u64, ChannelError> {
    let mut parts = cursor.split('.');
    let (Some("c1"), Some(masked), Some(mac), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ChannelError::CursorInvalid);
    };
    let masked = u64::from_str_radix(masked, 16).map_err(|_| ChannelError::CursorInvalid)?;
    let position = masked ^ u64::from_be_bytes(key_stream(store, principal, scope));
    let expected = store.salted_ref("c", &format!("{principal}|{}|{position}", scope.label()));
    if expected[2..18] != *mac {
        return Err(ChannelError::CursorInvalid);
    }
    Ok(position)
}

/// A cursor at the store's current position, for a consumer that has just read
/// the state it will follow from. Returns the position it stands for.
pub fn snapshot_cursor(store: &NamespaceStore, caller: &Caller, scope: &Scope) -> (u64, String) {
    let position = store.head_commit_seq();
    (position, encode(store, &caller.principal, scope, position))
}

fn visible_doc(
    store: &NamespaceStore,
    record: &str,
    revision: &str,
    caller: &Caller,
) -> Option<RevisionDoc> {
    let path = ObjectPath::revision("records", record, revision).ok()?;
    let bytes = store.read_object(&path).ok().flatten()?;
    let doc: RevisionDoc = serde_json::from_slice(&bytes).ok()?;
    caller.may_see(&doc.envelope.disclosure).then_some(doc)
}

/// What changed after `cursor` that `caller` may be told about, at most `limit`
/// events (a commit's events are never split across batches).
pub fn watch_changes(
    store: &NamespaceStore,
    caller: &Caller,
    scope: &Scope,
    cursor: &str,
    limit: usize,
) -> Result<Batch, ChannelError> {
    let after = decode(store, &caller.principal, scope, cursor)?;
    let commits = store.changes_since(after)?;
    let mut events = Vec::new();
    let mut position = after;
    for commit in commits {
        let mut mine = Vec::new();
        for (index, (key, revision)) in commit.heads.iter().enumerate() {
            let Some(record) = key.strip_prefix("records/") else {
                continue;
            };
            let Some(doc) = visible_doc(store, record, revision, caller) else {
                continue;
            };
            if scope.kind.as_ref().is_some_and(|k| *k != doc.kind) {
                continue;
            }
            let created = commit
                .objects
                .iter()
                .any(|o| o == &format!("records/{record}/revisions/{revision}.jsonl"))
                && doc.envelope.derivation.parents.is_empty();
            mine.push(ChangeNotice {
                event_id: store.salted_ref(
                    "e",
                    &format!(
                        "{}|{}|{}|{index}",
                        caller.principal,
                        scope.label(),
                        commit.commit_seq
                    ),
                ),
                kind: if created {
                    ChangeKind::Created
                } else {
                    ChangeKind::Moved
                },
                record: record.to_string(),
                revision: revision.clone(),
                adopted: false,
            });
        }
        if !events.is_empty() && events.len() + mine.len() > limit {
            break;
        }
        events.extend(mine);
        position = commit.commit_seq;
    }
    Ok(Batch {
        events,
        next_cursor: encode(store, &caller.principal, scope, position),
    })
}
