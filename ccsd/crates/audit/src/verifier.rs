//! The independent verifier of ADR 0011. It reads retained records back from
//! the sink, checks each ES256 signature and the hash chain from the stream's
//! genesis, and signs a receipt with its own Ed25519 key only for a record it
//! confirmed. It trusts nothing the shipper says about retention.
//!
//! A stored object is the record bytes followed by the 64-byte signature
//! ([`object_bytes`]). The receipt is core's own [`Receipt`], signed by core's
//! [`ReceiptIssuer`], so `ReceiptTracker::accept` is the check that matters.

use std::collections::HashMap;

use ccsd_core::audit::{genesis_hash, verifying_key, AuditRecord, SignedAudit};
use ccsd_core::receipt::{Receipt, ReceiptIssuer, SignedReceipt};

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
    Sink(SinkError),
}

/// What the verifier raises to an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alarm {
    /// A stream of an older incarnation retained a record after a newer
    /// incarnation of the same store appeared (ADR 0010).
    OldIncarnationAdvanced { stream: StreamId, sequence: u64 },
}

pub struct Verifier {
    sink: Box<dyn AuditSink>,
    audit_key: [u8; 65],
    /// The head hash of the epoch before the first, per genesis (zeros for the first).
    prev_head: [u8; 32],
    issuer: ReceiptIssuer,
    /// Per stream: the newest sequence checked, and its hash.
    verified: HashMap<StreamId, (u64, [u8; 32])>,
    /// Per old stream: the highest sequence seen when it was first seen old.
    frozen: HashMap<StreamId, u64>,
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
            verified: HashMap::new(),
            frozen: HashMap::new(),
            #[cfg(feature = "test-defeat-verifier-readback")]
            sign_without_readback: false,
        }
    }

    /// Pins another audit public key. A restarted core signs a new stream
    /// epoch with a new key, and nothing here carries the old one over
    /// (ADR 0023: key continuity across epochs is not built).
    pub fn set_audit_key(&mut self, key: [u8; 65]) {
        self.audit_key = key;
    }

    /// Reads `stream` back from sequence 1 to `upto` and returns the hash of
    /// the last record. Resumes from what an earlier call already checked.
    fn confirm(&mut self, stream: StreamId, upto: u64) -> Result<[u8; 32], Refusal> {
        let (mut done, mut prev) = self.verified.get(&stream).copied().unwrap_or((
            0,
            genesis_hash(
                &stream.store_id,
                stream.incarnation,
                stream.epoch,
                &self.prev_head,
            ),
        ));
        while done < upto {
            let n = done + 1;
            let obj = match self.sink.read(stream, n) {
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
            if !verify_es256(&self.audit_key, &signed) {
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
        Ok(prev)
    }

    /// The newest incarnation of a store the sink holds.
    fn newest_incarnation(&self, store: &[u8; 16]) -> Result<u64, Refusal> {
        Ok(self
            .sink
            .streams()
            .map_err(Refusal::Sink)?
            .iter()
            .filter(|s| &s.store_id == store)
            .map(|s| s.incarnation)
            .max()
            .unwrap_or(0))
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
        if self.newest_incarnation(&stream.store_id)? > stream.incarnation {
            return Err(Refusal::OldIncarnation);
        }
        let hash = self.confirm(stream, sequence)?;
        if hash != claimed {
            return Err(Refusal::HashMismatch { sequence });
        }
        Ok(hash)
    }

    /// Looks at every stream. A stream older than its store's newest
    /// incarnation is frozen at the height first seen. Any record past that
    /// height is an alarm, on this scan and on every later one.
    pub fn scan(&mut self) -> Result<Vec<Alarm>, Refusal> {
        let streams = self.sink.streams().map_err(Refusal::Sink)?;
        let mut alarms = Vec::new();
        for s in &streams {
            let newest = streams
                .iter()
                .filter(|o| o.store_id == s.store_id)
                .map(|o| o.incarnation)
                .max()
                .unwrap_or(0);
            if s.incarnation >= newest {
                continue;
            }
            let high = self
                .sink
                .sequences(*s)
                .map_err(Refusal::Sink)?
                .last()
                .copied()
                .unwrap_or(0);
            let frozen = *self.frozen.entry(*s).or_insert(high);
            if high > frozen {
                alarms.push(Alarm::OldIncarnationAdvanced {
                    stream: *s,
                    sequence: high,
                });
            }
        }
        Ok(alarms)
    }
}
