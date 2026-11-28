//! The denial latch of ADR 0010.
//!
//! A fixed-size file, preallocated at bootstrap in a core-owned directory
//! apart from the journal. Each of [`SLOTS`] slots is [`SLOT_LEN`] bytes and is
//! written in place with fsync, so a full journal disk cannot stop a denial
//! from being latched: the space exists before any incident.
//!
//! Slot layout, little endian: magic `LTCH` (4), reserved (4), sequence (8),
//! time (8), store incarnation (8), store ID (16), scope kind (1), block (1),
//! padding (2), denier UID (4), scope ID (16), zero (24), SHA-256 of bytes
//! 0..96 (32). The block byte is 1 for the block of a refused
//! `TooManyIncidents` report, which an administrator may clear, 2 for such a
//! block once cleared, and 0 for every other denial. A clear rewrites its
//! slot in place ([`Latch::mark_cleared`]), so that a restore, which reads the
//! latch alone, does not carry the block. A cleared slot keeps its sequence
//! and is never free again.
//! An all-zero slot is free. A non-zero slot whose checksum, magic, store ID or
//! incarnation does not verify is **torn** and counts as a present denial of
//! unknown scope. It is never read as empty.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use sha2::{Digest, Sha256};

pub const SLOT_LEN: usize = 128;
pub const SLOTS: usize = 256;
pub const FILE_LEN: u64 = (SLOT_LEN * SLOTS) as u64;
const MAGIC: &[u8; 4] = b"LTCH";

/// What a denial covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    /// One lease. Leases and sessions share one ID space in this subset, so a
    /// lease denial and a session denial name the same object.
    Lease([u8; 16]),
    Session([u8; 16]),
    /// Every session of one UID.
    Principal(u32),
    /// The whole store.
    Store,
    /// One monitored log source, by [`source_scope`]'s digest of its ID.
    Source([u8; 16]),
}

/// The scope of the monitored source `id`.
pub fn source_scope(id: &str) -> Scope {
    let mut h = Sha256::new();
    h.update(b"ccsd-source-scope-v1\0");
    h.update(id.as_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize()[..16]);
    Scope::Source(out)
}

impl Scope {
    pub(crate) fn kind(&self) -> u8 {
        match self {
            Scope::Lease(_) => 1,
            Scope::Session(_) => 2,
            Scope::Principal(_) => 3,
            Scope::Store => 4,
            Scope::Source(_) => 5,
        }
    }

    pub(crate) fn id_bytes(&self) -> [u8; 16] {
        match self {
            Scope::Lease(id) | Scope::Session(id) | Scope::Source(id) => *id,
            Scope::Principal(uid) => {
                let mut out = [0u8; 16];
                out[..4].copy_from_slice(&uid.to_le_bytes());
                out
            }
            Scope::Store => [0; 16],
        }
    }

    pub(crate) fn from_parts(kind: u8, id: [u8; 16]) -> Option<Scope> {
        match kind {
            1 => Some(Scope::Lease(id)),
            2 => Some(Scope::Session(id)),
            3 => {
                if id[4..].iter().any(|b| *b != 0) {
                    return None;
                }
                Some(Scope::Principal(u32::from_le_bytes(
                    id[..4].try_into().ok()?,
                )))
            }
            4 => id.iter().all(|b| *b == 0).then_some(Scope::Store),
            5 => Some(Scope::Source(id)),
            _ => None,
        }
    }
}

/// One verified latch record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatchRecord {
    pub seq: u64,
    pub time: u64,
    pub incarnation: u64,
    pub scope: Scope,
    pub denier_uid: u32,
    /// The block of a refused `TooManyIncidents` report. Only such a record
    /// is ever cleared.
    pub block: bool,
    /// A block an administrator cleared. A restore does not carry it.
    pub cleared: bool,
}

/// What reading the latch found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LatchContents {
    pub records: Vec<LatchRecord>,
    /// Count of non-zero slots that failed verification. Each is a present
    /// denial of unknown scope.
    pub torn: usize,
    pub next_free: usize,
}

impl LatchContents {
    pub fn max_seq(&self) -> u64 {
        self.records.iter().map(|r| r.seq).max().unwrap_or(0)
    }
}

pub struct Latch {
    file: File,
    store_id: [u8; 16],
    incarnation: u64,
    #[cfg(test)]
    pub(crate) fail_writes: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

fn encode_slot(store_id: &[u8; 16], rec: &LatchRecord) -> [u8; SLOT_LEN] {
    let mut s = [0u8; SLOT_LEN];
    s[0..4].copy_from_slice(MAGIC);
    s[8..16].copy_from_slice(&rec.seq.to_le_bytes());
    s[16..24].copy_from_slice(&rec.time.to_le_bytes());
    s[24..32].copy_from_slice(&rec.incarnation.to_le_bytes());
    s[32..48].copy_from_slice(store_id);
    s[48] = rec.scope.kind();
    s[49] = u8::from(rec.block) + u8::from(rec.block && rec.cleared);
    s[52..56].copy_from_slice(&rec.denier_uid.to_le_bytes());
    s[56..72].copy_from_slice(&rec.scope.id_bytes());
    let sum: [u8; 32] = Sha256::digest(&s[..96]).into();
    s[96..128].copy_from_slice(&sum);
    s
}

fn decode_slot(store_id: &[u8; 16], incarnation: u64, s: &[u8]) -> Option<LatchRecord> {
    if &s[0..4] != MAGIC
        || s[4..8] != [0; 4]
        || s[49] > 2
        || s[50..52] != [0; 2]
        || s[72..96] != [0; 24]
    {
        return None;
    }
    let sum: [u8; 32] = Sha256::digest(&s[..96]).into();
    if sum != s[96..128] || &s[32..48] != store_id {
        return None;
    }
    let rec_inc = u64::from_le_bytes(s[24..32].try_into().ok()?);
    if rec_inc != incarnation {
        return None;
    }
    let seq = u64::from_le_bytes(s[8..16].try_into().ok()?);
    if seq == 0 {
        return None;
    }
    Some(LatchRecord {
        seq,
        time: u64::from_le_bytes(s[16..24].try_into().ok()?),
        incarnation: rec_inc,
        scope: Scope::from_parts(s[48], s[56..72].try_into().ok()?)?,
        denier_uid: u32::from_le_bytes(s[52..56].try_into().ok()?),
        block: s[49] > 0,
        cleared: s[49] == 2,
    })
}

fn sync_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => Ok(()),
    }
}

impl Latch {
    /// Creates and preallocates the latch. Fails if the file exists.
    pub fn create(path: &Path, store_id: [u8; 16], incarnation: u64) -> io::Result<Latch> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all_at(&vec![0u8; FILE_LEN as usize], 0)?;
        file.sync_all()?;
        sync_dir(path)?;
        Ok(Self::wrap(file, store_id, incarnation))
    }

    /// Opens an existing latch. A missing file or a wrong size is an error:
    /// the caller must treat it as unreadable, never as empty.
    pub fn open(path: &Path, store_id: [u8; 16], incarnation: u64) -> io::Result<Latch> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        if file.metadata()?.len() != FILE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "latch has the wrong size",
            ));
        }
        Ok(Self::wrap(file, store_id, incarnation))
    }

    fn wrap(file: File, store_id: [u8; 16], incarnation: u64) -> Latch {
        Latch {
            file,
            store_id,
            incarnation,
            #[cfg(test)]
            fail_writes: Default::default(),
        }
    }

    pub fn read(&self) -> io::Result<LatchContents> {
        let mut buf = vec![0u8; FILE_LEN as usize];
        self.file.read_exact_at(&mut buf, 0)?;
        let mut out = LatchContents::default();
        for (i, slot) in buf.chunks(SLOT_LEN).enumerate() {
            if slot.iter().all(|b| *b == 0) {
                continue;
            }
            out.next_free = i + 1;
            match decode_slot(&self.store_id, self.incarnation, slot) {
                Some(rec) => out.records.push(rec),
                None => out.torn += 1,
            }
        }
        Ok(out)
    }

    /// Marks every block whose sequence is in `seqs` cleared, in place, each
    /// with its own fsync. Every other slot is left as it is, an ordinary denial
    /// of the same sequence among them. Writes nothing when every such block is
    /// marked.
    pub fn mark_cleared(&self, seqs: &HashSet<u64>) -> io::Result<()> {
        let mut buf = vec![0u8; FILE_LEN as usize];
        self.file.read_exact_at(&mut buf, 0)?;
        for (i, slot) in buf.chunks(SLOT_LEN).enumerate() {
            let Some(mut rec) = decode_slot(&self.store_id, self.incarnation, slot) else {
                continue;
            };
            if rec.block && !rec.cleared && seqs.contains(&rec.seq) {
                rec.cleared = true;
                self.write(i, &rec)?;
            }
        }
        Ok(())
    }

    /// Writes `rec` into slot `index` in place and fsyncs. The caller picks the
    /// next free index from [`LatchContents::next_free`].
    pub fn write(&self, index: usize, rec: &LatchRecord) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::other("injected latch write failure"));
        }
        if index >= SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "denial latch is full",
            ));
        }
        let slot = encode_slot(&self.store_id, rec);
        self.file.write_all_at(&slot, (index * SLOT_LEN) as u64)?;
        self.file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(seq: u64, scope: Scope) -> LatchRecord {
        LatchRecord {
            seq,
            time: 10,
            incarnation: 1,
            scope,
            denier_uid: 0,
            block: false,
            cleared: false,
        }
    }

    #[test]
    fn roundtrip_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("latch");
        let l = Latch::create(&p, [7; 16], 1).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().len(), FILE_LEN);
        l.write(0, &rec(1, Scope::Session([1; 16]))).unwrap();
        l.write(1, &rec(2, Scope::Principal(1000))).unwrap();
        let mut block = rec(3, source_scope("spool"));
        block.block = true;
        l.write(2, &block).unwrap();
        drop(l);
        let c = Latch::open(&p, [7; 16], 1).unwrap().read().unwrap();
        assert_eq!(c.records.len(), 3);
        assert_eq!(c.records[2], block);
        assert!(!c.records[0].block);
        assert_eq!(c.torn, 0);
        assert_eq!(c.next_free, 3);
        assert_eq!(c.max_seq(), 3);
    }

    #[test]
    fn a_cleared_mark_changes_the_named_block_alone_and_survives_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("latch");
        let l = Latch::create(&p, [7; 16], 1).unwrap();
        let deny = rec(1, Scope::Lease([1; 16]));
        let mut first = rec(2, source_scope("a"));
        first.block = true;
        let mut second = rec(3, source_scope("b"));
        second.block = true;
        for (i, r) in [deny, first, second].iter().enumerate() {
            l.write(i, r).unwrap();
        }
        // Sequence 1 is an ordinary denial: nothing clears it.
        l.mark_cleared(&HashSet::from([1, 2])).unwrap();
        drop(l);
        let c = Latch::open(&p, [7; 16], 1).unwrap().read().unwrap();
        first.cleared = true;
        assert_eq!(c.records, [deny, first, second]);
        assert_eq!((c.torn, c.next_free, c.max_seq()), (0, 3, 3));
    }

    #[test]
    fn create_refuses_existing_and_open_refuses_missing_or_resized() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("latch");
        assert!(Latch::open(&p, [7; 16], 1).is_err());
        Latch::create(&p, [7; 16], 1).unwrap();
        assert!(Latch::create(&p, [7; 16], 1).is_err());
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(10)
            .unwrap();
        assert!(Latch::open(&p, [7; 16], 1).is_err());
    }

    #[test]
    fn torn_corrupt_foreign_and_stale_slots_count_as_present() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("latch");
        let l = Latch::create(&p, [7; 16], 1).unwrap();
        l.write(0, &rec(1, Scope::Store)).unwrap();
        // Half-written slot 1.
        let good = encode_slot(&[7; 16], &rec(2, Scope::Session([2; 16])));
        l.file.write_all_at(&good[..60], SLOT_LEN as u64).unwrap();
        // Slot 2 from another store, slot 3 from an older incarnation.
        let foreign = encode_slot(&[8; 16], &rec(3, Scope::Store));
        l.file.write_all_at(&foreign, 2 * SLOT_LEN as u64).unwrap();
        let mut stale = rec(4, Scope::Store);
        stale.incarnation = 0;
        l.file
            .write_all_at(&encode_slot(&[7; 16], &stale), 3 * SLOT_LEN as u64)
            .unwrap();
        let c = l.read().unwrap();
        assert_eq!(c.records.len(), 1);
        assert_eq!(c.torn, 3);
        assert_eq!(c.next_free, 4);
    }

    #[test]
    fn full_latch_refuses_and_failed_write_reports() {
        let dir = tempfile::tempdir().unwrap();
        let l = Latch::create(&dir.path().join("latch"), [7; 16], 1).unwrap();
        assert!(l.write(SLOTS, &rec(1, Scope::Store)).is_err());
        l.fail_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(l.write(0, &rec(1, Scope::Store)).is_err());
        assert_eq!(l.read().unwrap().records.len(), 0);
    }
}
