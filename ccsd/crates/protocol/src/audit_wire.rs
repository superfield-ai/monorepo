//! Wire shapes of audit shipping (ADR 0024, message types 170 to 175; ADR 0032, 210 to 212).
//!
//! The audit shipper runs under its own UID and reaches core only over core's
//! socket. It reads signed audit records of the current stream epoch with
//! `AuditPull` (170, answered by `AuditBatch` 171), and returns what proves
//! retention: a signed receipt with `ReceiptSubmit` (172), or in the
//! development profile its own acknowledgement with `ShipperAck` (173). Both
//! are answered by `ControlOk` or `RuntimeRefused`. `AuditStatusRequest` (174,
//! answered by `AuditStatus` 175) reports the acknowledged sequence, core's
//! head and the retention health.
//!
//! Core decides every caller from the connection's kernel peer UID. No body
//! here holds a key. A record is the signed audit record's bytes and its
//! signature, exactly as core signed them.

use ciborium::value::Value;

use crate::{array_n, as_u64, bytes_val, fixed, DecodeError};

/// Most records one batch carries.
pub const MAX_AUDIT_BATCH: usize = 256;
/// Longest signed audit record's bytes (core's own bound).
pub const MAX_AUDIT_RECORD_BYTES: usize = 1024;
/// Longest receipt's bytes (core's own bound).
pub const MAX_RECEIPT_BYTES: usize = 256;

/// `AuditStatusWire.health`.
pub const HEALTH_OK: u8 = 0;
pub const HEALTH_ALERT: u8 = 1;
pub const HEALTH_DENY: u8 = 2;

/// `AuditStatusWire.trust`: only verified receipts advance the sequence.
pub const TRUST_RECEIPTS: u8 = 0;
/// Development only: the shipper's own acknowledgement advances it.
pub const TRUST_DEVELOPMENT_SHIPPER_ACK: u8 = 1;

/// One signed audit record as core signed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecordWire {
    pub bytes: Vec<u8>,
    pub signature: [u8; 64],
}

/// Records from `first` on, with the stream they belong to. `head` is the
/// newest sequence core has signed in this epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditBatchWire {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub epoch: u64,
    pub head: u64,
    pub acknowledged: u64,
    pub records: Vec<AuditRecordWire>,
}

/// Core's account of retention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditStatusWire {
    pub acknowledged: u64,
    pub head: u64,
    /// How full core's journal is, in whole percent of the larger of its two
    /// bounds. Core warns at 75 and compacts once the sink holds the records
    /// (ADR 0024, "Journal compaction and sizing").
    pub journal_percent: u64,
    pub health: u8,
    pub trust: u8,
}

/// Most epochs one reply carries.
pub const MAX_AUDIT_EPOCHS: usize = 2048;

/// One stream epoch of this incarnation, as core's journal holds it
/// (ADR 0032). `audit_key` is the uncompressed P-256 key the epoch's records
/// are signed under. `prev_head` is the genesis binding: the hash of the newest
/// record of any earlier epoch, zeros before the first. `records` is the
/// epoch's record count and `head_hash` the hash of its last record (zeros when
/// it has none). For the current epoch both are what the journal held at the
/// call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEpochWire {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub epoch: u64,
    pub audit_key: [u8; 65],
    pub prev_head: [u8; 32],
    pub records: u64,
    pub head_hash: [u8; 32],
}

pub(crate) fn history_pull_value(epoch: u64, after: u64, max: u32) -> Value {
    Value::Array(vec![uint(epoch), uint(after), uint(u64::from(max))])
}

pub(crate) fn history_pull_of(body: Value) -> Result<(u64, u64, u32), DecodeError> {
    let [e, a, m] = array_n(body)?;
    let max = u32::try_from(num(&m)?).map_err(|_| DecodeError::Shape("uint overflows u32"))?;
    Ok((num(&e)?, num(&a)?, max))
}

pub(crate) fn epochs_value(epochs: &[AuditEpochWire]) -> Value {
    Value::Array(
        epochs
            .iter()
            .map(|e| {
                Value::Array(vec![
                    Value::Bytes(e.store_id.to_vec()),
                    uint(e.incarnation),
                    uint(e.epoch),
                    Value::Bytes(e.audit_key.to_vec()),
                    Value::Bytes(e.prev_head.to_vec()),
                    uint(e.records),
                    Value::Bytes(e.head_hash.to_vec()),
                ])
            })
            .collect(),
    )
}

pub(crate) fn epochs_of(body: Value) -> Result<Vec<AuditEpochWire>, DecodeError> {
    let Value::Array(items) = body else {
        return Err(DecodeError::Shape("epochs is not an array"));
    };
    if items.len() > MAX_AUDIT_EPOCHS {
        return Err(DecodeError::Shape("too many epochs"));
    }
    items
        .into_iter()
        .map(|v| {
            let [store, inc, epoch, key, prev, records, head] = array_n(v)?;
            Ok(AuditEpochWire {
                store_id: fixed(store)?,
                incarnation: num(&inc)?,
                epoch: num(&epoch)?,
                audit_key: fixed(key)?,
                prev_head: fixed(prev)?,
                records: num(&records)?,
                head_hash: fixed(head)?,
            })
        })
        .collect()
}

fn uint(n: u64) -> Value {
    Value::Integer(n.into())
}

fn num(v: &Value) -> Result<u64, DecodeError> {
    as_u64(v).ok_or(DecodeError::Shape("item is not a uint"))
}

pub(crate) fn pull_value(after: u64, max: u32) -> Value {
    Value::Array(vec![uint(after), uint(u64::from(max))])
}

pub(crate) fn pull_of(body: Value) -> Result<(u64, u32), DecodeError> {
    let [a, m] = array_n(body)?;
    let max = u32::try_from(num(&m)?).map_err(|_| DecodeError::Shape("uint overflows u32"))?;
    Ok((num(&a)?, max))
}

pub(crate) fn batch_value(b: &AuditBatchWire) -> Value {
    Value::Array(vec![
        Value::Bytes(b.store_id.to_vec()),
        uint(b.incarnation),
        uint(b.epoch),
        uint(b.head),
        uint(b.acknowledged),
        Value::Array(
            b.records
                .iter()
                .map(|r| {
                    Value::Array(vec![
                        Value::Bytes(r.bytes.clone()),
                        Value::Bytes(r.signature.to_vec()),
                    ])
                })
                .collect(),
        ),
    ])
}

pub(crate) fn batch_of(body: Value) -> Result<AuditBatchWire, DecodeError> {
    let [store, inc, epoch, head, ack, records] = array_n(body)?;
    let Value::Array(items) = records else {
        return Err(DecodeError::Shape("records is not an array"));
    };
    if items.len() > MAX_AUDIT_BATCH {
        return Err(DecodeError::Shape("too many records"));
    }
    let records = items
        .into_iter()
        .map(|v| {
            let [b, s] = array_n(v)?;
            let bytes = bytes_val(b)?;
            if bytes.len() > MAX_AUDIT_RECORD_BYTES {
                return Err(DecodeError::Shape("audit record too long"));
            }
            Ok(AuditRecordWire {
                bytes,
                signature: fixed(s)?,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(AuditBatchWire {
        store_id: fixed(store)?,
        incarnation: num(&inc)?,
        epoch: num(&epoch)?,
        head: num(&head)?,
        acknowledged: num(&ack)?,
        records,
    })
}

pub(crate) fn receipt_value(receipt: &[u8], signature: &[u8; 64]) -> Value {
    Value::Array(vec![
        Value::Bytes(receipt.to_vec()),
        Value::Bytes(signature.to_vec()),
    ])
}

pub(crate) fn receipt_of(body: Value) -> Result<(Vec<u8>, [u8; 64]), DecodeError> {
    let [r, s] = array_n(body)?;
    let receipt = bytes_val(r)?;
    if receipt.len() > MAX_RECEIPT_BYTES {
        return Err(DecodeError::Shape("receipt too long"));
    }
    Ok((receipt, fixed(s)?))
}

pub(crate) fn status_value(s: &AuditStatusWire) -> Value {
    Value::Array(vec![
        uint(s.acknowledged),
        uint(s.head),
        uint(s.journal_percent),
        uint(u64::from(s.health)),
        uint(u64::from(s.trust)),
    ])
}

pub(crate) fn status_of(body: Value) -> Result<AuditStatusWire, DecodeError> {
    let [a, h, journal, health, trust] = array_n(body)?;
    let byte =
        |v: &Value| u8::try_from(num(v)?).map_err(|_| DecodeError::Shape("uint overflows u8"));
    Ok(AuditStatusWire {
        acknowledged: num(&a)?,
        head: num(&h)?,
        journal_percent: num(&journal)?,
        health: byte(&health)?,
        trust: byte(&trust)?,
    })
}

#[cfg(test)]
mod tests {
    use crate::{Frame, Message};

    use super::*;

    fn round(m: Message) {
        let f = Frame {
            request_id: [7; 16],
            message: m,
        };
        let back = Frame::decode_payload(&f.encode_payload()).expect("decodes");
        assert_eq!(back, f);
    }

    #[test]
    fn every_audit_message_round_trips() {
        round(Message::AuditPull { after: 4, max: 64 });
        round(Message::AuditBatch {
            batch: AuditBatchWire {
                store_id: [1; 16],
                incarnation: 2,
                epoch: 3,
                head: 9,
                acknowledged: 4,
                records: vec![AuditRecordWire {
                    bytes: vec![1, 2, 3],
                    signature: [5; 64],
                }],
            },
        });
        round(Message::ReceiptSubmit {
            receipt: vec![9; 40],
            signature: [6; 64],
        });
        round(Message::ShipperAck { sequence: 12 });
        round(Message::AuditStatusRequest);
        round(Message::AuditEpochsRequest);
        round(Message::AuditKeyRotate);
        round(Message::AuditHistoryPull {
            epoch: 2,
            after: 5,
            max: 64,
        });
        round(Message::AuditEpochs {
            epochs: vec![AuditEpochWire {
                store_id: [1; 16],
                incarnation: 2,
                epoch: 3,
                audit_key: [4; 65],
                prev_head: [5; 32],
                records: 7,
                head_hash: [6; 32],
            }],
        });
        round(Message::AuditStatus {
            status: AuditStatusWire {
                acknowledged: 3,
                head: 8,
                journal_percent: 77,
                health: HEALTH_ALERT,
                trust: TRUST_RECEIPTS,
            },
        });
    }

    #[test]
    fn an_oversized_batch_or_receipt_is_refused_on_decode() {
        let too_many = Message::AuditBatch {
            batch: AuditBatchWire {
                store_id: [0; 16],
                incarnation: 1,
                epoch: 1,
                head: 0,
                acknowledged: 0,
                records: (0..=MAX_AUDIT_BATCH)
                    .map(|_| AuditRecordWire {
                        bytes: vec![],
                        signature: [0; 64],
                    })
                    .collect(),
            },
        };
        let long = Message::ReceiptSubmit {
            receipt: vec![0; MAX_RECEIPT_BYTES + 1],
            signature: [0; 64],
        };
        for m in [too_many, long] {
            let f = Frame {
                request_id: [0; 16],
                message: m,
            };
            assert!(Frame::decode_payload(&f.encode_payload()).is_err());
        }
    }
}
