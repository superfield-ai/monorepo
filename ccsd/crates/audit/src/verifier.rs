//! The independent verifier of ADR 0011. It reads retained records back from
//! the sink, checks each ES256 signature and the hash chain from the stream's
//! genesis, and signs a receipt with its own Ed25519 key only for a record it
//! confirmed. It trusts nothing the shipper says about retention.
//!
//! A stored object is the record bytes followed by the 64-byte signature
//! ([`object_bytes`]). The receipt is core's own [`Receipt`], signed by core's
//! [`ReceiptIssuer`], so `ReceiptTracker::accept` is the check that matters.

use std::collections::{BTreeMap, HashMap, HashSet};

use ccsd_core::audit::{genesis_hash, verifying_key, AuditRecord, SignedAudit};
use ccsd_core::receipt::{Receipt, ReceiptIssuer, SignedReceipt};

use crate::frozen_store::FrozenStore;
use crate::sink::{AuditSink, SinkError, StreamId};

/// The sink object for one signed record.
pub fn object_bytes(s: &SignedAudit) -> Vec<u8> {
    let mut v = s.bytes.clone();
    v.extend_from_slice(&s.signature);
    v
}

fn split_object(o: &[u8]) -> Option<SignedAudit> {
    let at = o.len().checked_sub(64)?;
    Some(SignedAudit {
        bytes: o[..at].to_vec(),
        signature: o[at..].try_into().ok()?,
    })
}

/// ES256 over core's record domain, through core's own check.
fn verify_es256(public: &[u8; 65], s: &SignedAudit) -> bool {
    verifying_key(public).is_some_and(|k| s.verify(&k))
}

/// Why no receipt was signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The record is not in the sink, and nothing later is either.
    NotRetained {
        sequence: u64,
    },
    /// A record is missing below retained ones.
    Gap {
        sequence: u64,
    },
    /// A record's `prev_hash` is not the hash of its predecessor.
    Fork {
        sequence: u64,
    },
    BadSignature {
        sequence: u64,
    },
    Malformed {
        sequence: u64,
    },
    /// The record is for another store, incarnation, epoch or sequence.
    WrongStream {
        sequence: u64,
    },
    /// The shipper's claimed hash is not the one read back.
    HashMismatch {
        sequence: u64,
    },
    /// A newer incarnation of this store exists.
    OldIncarnation,
    /// Epochs are known, and this stream's epoch is not among them.
    UnknownEpoch {
        epoch: u64,
    },
    /// Core names another key or genesis binding for an epoch than the one
    /// this verifier first took.
    EpochChanged {
        epoch: u64,
    },
    /// An earlier epoch is not fully retained and verified (ADR 0032).
    EarlierEpoch {
        epoch: u64,
        why: Box<Refusal>,
    },
    /// An earlier epoch's head, or an epoch's genesis binding, does not chain.
    EpochChain {
        epoch: u64,
    },
    /// The persisted frozen heights are missing or damaged. The text names
    /// the file. No receipt is signed (ADR 0023).
    FrozenHeights(String),
    Sink(SinkError),
}

/// What core's journal says of one stream epoch (ADR 0032): the key its
/// records are signed under, its genesis binding, and how many records it
/// holds and the hash of the last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpochInfo {
    pub audit_key: [u8; 65],
    pub prev_head: [u8; 32],
    pub records: u64,
    pub head_hash: [u8; 32],
}

/// What the verifier raises to an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alarm {
    /// A stream of an older incarnation retained a record after a newer
    /// incarnation of the same store appeared (ADR 0010).
    OldIncarnationAdvanced { stream: StreamId, sequence: u64 },
    /// A stream names an incarnation newer than the newest one this verifier
    /// authenticated for its store, and its record 1 does not verify under a
    /// key from an authenticated source. It is not counted as newer: it
    /// refuses no receipt and freezes no stream (review finding R1). It is
    /// raised once per stream, not once per record.
    UnverifiedStream { stream: StreamId },
}

pub struct Verifier {
    sink: Box<dyn AuditSink>,
    audit_key: [u8; 65],
    /// The head hash of the epoch before the first, per genesis (zeros for the first).
    prev_head: [u8; 32],
    issuer: ReceiptIssuer,
    /// What core said of each epoch, from its authenticated socket. Once any
    /// is known, every stream's key and genesis come from here, and a receipt
    /// needs every earlier epoch retained.
    epochs: HashMap<StreamId, EpochInfo>,
    /// Per stream: the newest sequence checked, and its hash.
    verified: HashMap<StreamId, (u64, [u8; 32])>,
    /// Per old stream: the highest sequence seen when it was first seen old.
    frozen: HashMap<StreamId, u64>,
    /// Where the frozen heights are kept across restarts, when set.
    store: Option<FrozenStore>,
    /// Streams whose record 1 verified under an authenticated key: only
    /// these prove that an incarnation exists (review finding R1).
    authentic: HashSet<StreamId>,
    /// Streams whose record 1 failed under the key and genesis binding named
    /// here. A sink object never changes, so it is read again only once
    /// another key is known for the stream.
    rejected: HashMap<StreamId, ([u8; 65], [u8; 32])>,
    /// Test-only: the directory-name rule of before review finding R1, where
    /// any stream id the sink holds proves its incarnation. The defeat run of
    /// `tests/alarm_process.rs`.
    #[cfg(feature = "test-defeat-incarnation-by-name")]
    pub incarnation_by_name: bool,
    #[cfg(feature = "test-defeat-verifier-readback")]
    pub sign_without_readback: bool,
}

impl Verifier {
    pub fn new(
        sink: Box<dyn AuditSink>,
        audit_key: [u8; 65],
        prev_head: [u8; 32],
        issuer: ReceiptIssuer,
    ) -> Self {
        Self {
            sink,
            audit_key,
            prev_head,
            issuer,
            epochs: HashMap::new(),
            verified: HashMap::new(),
            frozen: HashMap::new(),
            store: None,
            authentic: HashSet::new(),
            rejected: HashMap::new(),
            #[cfg(feature = "test-defeat-incarnation-by-name")]
            incarnation_by_name: false,
            #[cfg(feature = "test-defeat-verifier-readback")]
            sign_without_readback: false,
        }
    }

    /// Keeps the frozen heights in `store`. A receipt is then signed only
    /// after the file reads back whole and holds every old stream's height.
    pub fn with_frozen_store(mut self, store: FrozenStore) -> Self {
        self.store = Some(store);
        self
    }

    /// Pins another audit public key, the way before epochs were read from
    /// core (ADR 0023). A restarted core signs a new stream epoch with a new
    /// key. [`Verifier::set_epochs`] is the authenticated way (ADR 0032).
    pub fn set_audit_key(&mut self, key: [u8; 65]) {
        self.audit_key = key;
    }

    /// Takes what core's journal says of its epochs, read from core's socket
    /// by a caller that checked the peer is core (ADR 0032). An epoch's key
    /// and genesis binding never change once taken. Its record count and head
    /// hash may grow while it is the current epoch.
    pub fn set_epochs(
        &mut self,
        list: impl IntoIterator<Item = (StreamId, EpochInfo)>,
    ) -> Result<(), Refusal> {
        for (s, i) in list {
            match self.epochs.get_mut(&s) {
                Some(known) => {
                    if known.audit_key != i.audit_key || known.prev_head != i.prev_head {
                        return Err(Refusal::EpochChanged { epoch: s.epoch });
                    }
                    *known = i;
                }
                None => {
                    self.epochs.insert(s, i);
                }
            }
        }
        Ok(())
    }

    fn params(&self, stream: StreamId) -> ([u8; 65], [u8; 32]) {
        match self.epochs.get(&stream) {
            Some(i) => (i.audit_key, i.prev_head),
            None => (self.audit_key, self.prev_head),
        }
    }

    /// Every earlier epoch of the stream's incarnation is retained in full,
    /// verified under its own key, and chains to the next (ADR 0032). The
    /// stream's own genesis binds the newest of them.
    fn confirm_earlier(&mut self, stream: StreamId) -> Result<(), Refusal> {
        if self.epochs.is_empty() {
            return Ok(());
        }
        let Some(own) = self.epochs.get(&stream).copied() else {
            return Err(Refusal::UnknownEpoch {
                epoch: stream.epoch,
            });
        };
        let mut earlier: Vec<(StreamId, EpochInfo)> = self
            .epochs
            .iter()
            .filter(|(s, _)| {
                s.store_id == stream.store_id
                    && s.incarnation == stream.incarnation
                    && s.epoch < stream.epoch
            })
            .map(|(s, i)| (*s, *i))
            .collect();
        earlier.sort_by_key(|(s, _)| s.epoch);
        let mut expected = [0u8; 32];
        for (s, i) in earlier {
            if i.prev_head != expected {
                return Err(Refusal::EpochChain { epoch: s.epoch });
            }
            if i.records == 0 {
                continue;
            }
            let hash = self
                .confirm(s, i.records)
                .map_err(|why| Refusal::EarlierEpoch {
                    epoch: s.epoch,
                    why: Box::new(why),
                })?;
            if hash != i.head_hash {
                return Err(Refusal::EpochChain { epoch: s.epoch });
            }
            expected = hash;
        }
        if own.prev_head != expected {
            return Err(Refusal::EpochChain {
                epoch: stream.epoch,
            });
        }
        Ok(())
    }

    /// Reads `stream` back from sequence 1 to `upto` and returns the hash of
    /// the last record. Resumes from what an earlier call already checked.
    fn confirm(&mut self, stream: StreamId, upto: u64) -> Result<[u8; 32], Refusal> {
        let (key, prev_head) = self.params(stream);
        let (mut done, mut prev) = self.verified.get(&stream).copied().unwrap_or((
            0,
            genesis_hash(
                &stream.store_id,
                stream.incarnation,
                stream.epoch,
                &prev_head,
            ),
        ));
        // Objects are read from the sink a batch at a time: one round trip for
        // up to 256 records, not one each.
        let mut ahead: std::collections::VecDeque<Vec<u8>> = std::collections::VecDeque::new();
        while done < upto {
            let n = done + 1;
            if ahead.is_empty() {
                let want = usize::try_from(upto - done).unwrap_or(usize::MAX).min(256);
                ahead = self
                    .sink
                    .read_batch(stream, n, want)
                    .map_err(Refusal::Sink)?
                    .into();
            }
            let obj = match ahead.pop_front().ok_or(SinkError::NotFound) {
                Ok(o) => o,
                Err(SinkError::NotFound) => {
                    let later = self.sink.sequences(stream).map_err(Refusal::Sink)?;
                    return Err(if later.iter().any(|s| *s > n) {
                        Refusal::Gap { sequence: n }
                    } else {
                        Refusal::NotRetained { sequence: n }
                    });
                }
                Err(e) => return Err(Refusal::Sink(e)),
            };
            let signed = split_object(&obj).ok_or(Refusal::Malformed { sequence: n })?;
            if !verify_es256(&key, &signed) {
                return Err(Refusal::BadSignature { sequence: n });
            }
            let rec = AuditRecord::decode(&signed.bytes)
                .map_err(|_| Refusal::Malformed { sequence: n })?;
            if rec.store_id != stream.store_id
                || rec.incarnation != stream.incarnation
                || rec.stream_epoch != stream.epoch
                || rec.sequence != n
            {
                return Err(Refusal::WrongStream { sequence: n });
            }
            if rec.prev_hash != prev {
                return Err(Refusal::Fork { sequence: n });
            }
            prev = signed.hash();
            done = n;
            self.verified.insert(stream, (done, prev));
        }
        if done > upto {
            // Already checked past `upto`: the answer is the hash of the record
            // asked about, not of the newest one checked. The chain below
            // `done` verified, and a record that differs now cannot carry a
            // signature of the audit key. (Review finding.)
            let obj = self.sink.read(stream, upto).map_err(Refusal::Sink)?;
            let signed = split_object(&obj).ok_or(Refusal::Malformed { sequence: upto })?;
            if !verify_es256(&key, &signed) {
                return Err(Refusal::BadSignature { sequence: upto });
            }
            let rec = AuditRecord::decode(&signed.bytes)
                .map_err(|_| Refusal::Malformed { sequence: upto })?;
            if rec.sequence != upto || rec.stream_epoch != stream.epoch {
                return Err(Refusal::WrongStream { sequence: upto });
            }
            return Ok(signed.hash());
        }
        Ok(prev)
    }

    /// Record 1 of `s` verifies under the key and genesis binding this
    /// verifier holds for it: core's word from its checked socket once any
    /// epoch is known, otherwise the pinned key. A sink directory alone
    /// proves nothing, because the sink makes one for any stream id a peer
    /// names (review finding R1).
    fn authentic(&mut self, s: StreamId) -> Result<bool, Refusal> {
        #[cfg(feature = "test-defeat-incarnation-by-name")]
        if self.incarnation_by_name {
            return Ok(true);
        }
        if self.authentic.contains(&s) {
            return Ok(true);
        }
        if !self.epochs.is_empty() && !self.epochs.contains_key(&s) {
            return Ok(false);
        }
        let named = self.params(s);
        if self.rejected.get(&s) == Some(&named) {
            return Ok(false);
        }
        let obj = match self.sink.read(s, 1) {
            Ok(o) => o,
            Err(SinkError::NotFound) => return Ok(false),
            Err(e) => return Err(Refusal::Sink(e)),
        };
        let (key, prev_head) = named;
        let ok = split_object(&obj).is_some_and(|signed| {
            verify_es256(&key, &signed)
                && AuditRecord::decode(&signed.bytes).is_ok_and(|r| {
                    r.store_id == s.store_id
                        && r.incarnation == s.incarnation
                        && r.stream_epoch == s.epoch
                        && r.sequence == 1
                        && r.prev_hash
                            == genesis_hash(&s.store_id, s.incarnation, s.epoch, &prev_head)
                })
        });
        if ok {
            self.authentic.insert(s);
        } else {
            self.rejected.insert(s, named);
        }
        Ok(ok)
    }

    /// The newest incarnation of each store that has an authentic stream in
    /// the sink, with every stream the sink holds, by store.
    #[allow(clippy::type_complexity)]
    fn by_store(&mut self) -> Result<BTreeMap<[u8; 16], (Option<u64>, Vec<StreamId>)>, Refusal> {
        let mut by: BTreeMap<[u8; 16], (Option<u64>, Vec<StreamId>)> = BTreeMap::new();
        for s in self.sink.streams().map_err(Refusal::Sink)? {
            by.entry(s.store_id).or_default().1.push(s);
        }
        for (newest, streams) in by.values_mut() {
            streams.sort_by_key(|s| std::cmp::Reverse((s.incarnation, s.epoch)));
            for s in streams.iter() {
                if newest.is_some_and(|n| n >= s.incarnation) {
                    break;
                }
                if self.authentic(*s)? {
                    *newest = Some(s.incarnation);
                }
            }
        }
        Ok(by)
    }

    /// A stream of the same store and a newer incarnation is authentic.
    fn newer_exists(&mut self, stream: StreamId) -> Result<bool, Refusal> {
        let mut newer: Vec<StreamId> = self
            .sink
            .streams()
            .map_err(Refusal::Sink)?
            .into_iter()
            .filter(|s| s.store_id == stream.store_id && s.incarnation > stream.incarnation)
            .collect();
        newer.sort_by_key(|s| std::cmp::Reverse((s.incarnation, s.epoch)));
        for s in newer {
            if self.authentic(s)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A receipt for `sequence` of `stream`, signed only if the verifier read
    /// the record back and the chain below it is unbroken. `claimed` is the
    /// shipper's word for the record's hash: it must equal the one read back.
    pub fn request_receipt(
        &mut self,
        stream: StreamId,
        sequence: u64,
        claimed: [u8; 32],
        now: u64,
    ) -> Result<SignedReceipt, Refusal> {
        let hash = self.hash_to_sign(stream, sequence, claimed)?;
        Ok(self.issuer.sign(Receipt {
            store_id: stream.store_id,
            store_incarnation: stream.incarnation,
            stream_epoch: stream.epoch,
            sequence,
            record_hash: hash,
            retained_at: now,
            receipt_key_id: self.issuer.key_id(),
        }))
    }

    fn hash_to_sign(
        &mut self,
        stream: StreamId,
        sequence: u64,
        claimed: [u8; 32],
    ) -> Result<[u8; 32], Refusal> {
        #[cfg(feature = "test-defeat-verifier-readback")]
        if self.sign_without_readback {
            return Ok(claimed);
        }
        if self.newer_exists(stream)? {
            return Err(Refusal::OldIncarnation);
        }
        if self.store.is_some() {
            self.freeze_pass()?;
        }
        self.confirm_earlier(stream)?;
        let hash = self.confirm(stream, sequence)?;
        if hash != claimed {
            return Err(Refusal::HashMismatch { sequence });
        }
        Ok(hash)
    }

    /// Every old stream with the highest sequence it holds now, and the
    /// height it is frozen at, and every stream that claims a newer
    /// incarnation than the newest authentic one of its store. A stream is
    /// old only below an authentic newer incarnation. With a store the
    /// heights are persisted before this returns, and a missing or damaged
    /// file is a refusal.
    #[allow(clippy::type_complexity)]
    fn freeze_pass(&mut self) -> Result<(Vec<(StreamId, u64, u64)>, Vec<StreamId>), Refusal> {
        let mut seen = Vec::new();
        let mut unverified = Vec::new();
        for (newest, streams) in self.by_store()?.into_values() {
            let Some(newest) = newest else { continue };
            for s in streams {
                if s.incarnation > newest {
                    unverified.push(s);
                    continue;
                }
                if s.incarnation == newest {
                    continue;
                }
                let high = self
                    .sink
                    .sequences(s)
                    .map_err(Refusal::Sink)?
                    .last()
                    .copied()
                    .unwrap_or(0);
                seen.push((s, high));
            }
        }
        let frozen = match &self.store {
            Some(store) => store.freeze(&seen).map_err(Refusal::FrozenHeights)?,
            None => {
                for (s, h) in &seen {
                    self.frozen.entry(*s).or_insert(*h);
                }
                self.frozen.clone()
            }
        };
        Ok((
            seen.into_iter()
                .map(|(s, high)| (s, high, frozen[&s]))
                .collect(),
            unverified,
        ))
    }

    /// Looks at every stream. A stream older than its store's newest
    /// authentic incarnation is frozen at the height first seen, kept on
    /// disk when a store is set. Any record past that height is an alarm, on
    /// this scan and on every later one. A stream that claims a newer
    /// incarnation and does not verify is an [`Alarm::UnverifiedStream`] on
    /// every scan: the caller raises it once.
    pub fn scan(&mut self) -> Result<Vec<Alarm>, Refusal> {
        let (old, unverified) = self.freeze_pass()?;
        Ok(old
            .into_iter()
            .filter(|(_, high, frozen)| high > frozen)
            .map(|(stream, high, _)| Alarm::OldIncarnationAdvanced {
                stream,
                sequence: high,
            })
            .chain(
                unverified
                    .into_iter()
                    .map(|stream| Alarm::UnverifiedStream { stream }),
            )
            .collect())
    }
}
