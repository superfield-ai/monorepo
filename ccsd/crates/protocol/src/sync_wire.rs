//! Wire shapes of the operator-run copy of named static secrets between two
//! stores (ADR 0041, message types 230 to 240). Types 140 to 150 stay reserved
//! for shard migration (ADR 0019) and unserved.
//!
//! `ccsd-ctl secret sync` asks the target for an offer (230, answered by 231),
//! asks the source for an export sealed to the offer's one-time key (232,
//! answered by 233 and then `count` frames of 234 on the same request ID, or by
//! 235 or 240), and hands the frames to the target (236, then each 234, each
//! answered by `ControlOk`, then 237, answered by 238). `secret retire` is 239.
//! Core decides every caller from the socket's kernel peer UID. No body
//! carries a value in the clear: a sealed entry is ciphertext only, so no
//! field here is `SecretBytes`. The bundle, the approval request and its
//! payload are core's canonical CBOR, opaque to this crate.

use ciborium::value::Value;

use crate::{array_n, as_u64, bytes_val, fixed, text_val, u8_val, DecodeError};

/// `SyncOfferRequestWire.mode`: a new offer with a one-time key.
pub const SYNC_OFFER_NEW: u8 = 0;
/// The rows only, no key and no offer kept (`--check`).
pub const SYNC_OFFER_CHECK: u8 = 1;
/// The live offer named by `key_hash` (the second invocation of a team run).
pub const SYNC_OFFER_LOOKUP: u8 = 2;

/// `SyncRowWire.state`: a local static entry with no provenance.
pub const SYNC_ROW_LOCAL: u8 = 0;
/// A synced path whose value is active.
pub const SYNC_ROW_ACTIVE: u8 = 1;
/// A synced path that is retired.
pub const SYNC_ROW_RETIRED: u8 = 2;
/// A synced path held after a restore until one sync succeeds.
pub const SYNC_ROW_HELD: u8 = 3;

/// `SyncExportWire.mode`: export the sealed entries.
pub const SYNC_EXPORT_RUN: u8 = 1;
/// Answer the team-mode Export approval request for this offer.
pub const SYNC_EXPORT_REQUEST: u8 = 2;
/// Answer the names and versions under the prefix, no value (`--check`).
pub const SYNC_EXPORT_LIST: u8 = 3;

/// `SyncEntryWire.kind`: a sealed value.
pub const SYNC_ENTRY_VALUE: u8 = 1;
/// A retire row: no ciphertext but its authenticated tag.
pub const SYNC_ENTRY_RETIRE: u8 = 2;
/// A sealed value of a Tier 1 `ccsd-password-hash` entry, whose only release
/// is its Argon2id hash (ADR 0012). The target installs it at Tier 1 under
/// that provider. The kind is bound into the entry's additional data, so a
/// relay cannot turn it into a static value.
pub const SYNC_ENTRY_HASH_VALUE: u8 = 3;

/// `SyncSourceRowWire.state`: active at the source.
pub const SYNC_SOURCE_ACTIVE: u8 = 1;
/// Retired at the source.
pub const SYNC_SOURCE_RETIRED: u8 = 2;

/// Most rows in an offer or a source list: the vault's entry cap.
pub const MAX_SYNC_ROWS: usize = 4096;
/// Most paths named by `--revive`.
pub const MAX_SYNC_REVIVE: usize = 1024;
/// Longest path or prefix.
pub const MAX_SYNC_PATH: usize = 2200;
/// Length of a one-time X25519 public key.
pub const SYNC_PUBLIC_KEY_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOfferRequestWire {
    pub prefix: String,
    pub mode: u8,
    /// The recipient key hash of the offer to look up; zeros otherwise.
    pub key_hash: [u8; 32],
}

/// One path the target holds under the prefix. Names and versions only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRowWire {
    pub path: String,
    /// The target's active version, 0 when none is active.
    pub version: u64,
    pub owner_uid: u32,
    /// Zeros for a local row.
    pub source_store_id: [u8; 16],
    pub source_incarnation: u64,
    pub source_version: u64,
    /// `SYNC_ROW_*`.
    pub state: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOfferWire {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    /// The one-time X25519 public key, empty for a check.
    pub public_key: Vec<u8>,
    pub expires_at: u64,
    pub rows: Vec<SyncRowWire>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncExportWire {
    pub offer: SyncOfferWire,
    pub prefix: String,
    pub revive: Vec<String>,
    /// `SYNC_EXPORT_*`.
    pub mode: u8,
    /// The team-mode Export bundle, empty otherwise.
    pub bundle: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncExportedWire {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    pub sender_public: Vec<u8>,
    /// The `SyncEntry` frames that follow on the same request ID.
    pub count: u64,
}

/// One sealed value or retire row. A sealed value longer than one byte string
/// continues in `sealed_b`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncEntryWire {
    pub path: String,
    pub source_version: u64,
    /// `SYNC_ENTRY_*`.
    pub kind: u8,
    pub sealed_a: Vec<u8>,
    pub sealed_b: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSourceRowWire {
    pub path: String,
    pub version: u64,
    /// `SYNC_SOURCE_*`.
    pub state: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSourceListWire {
    pub store_id: [u8; 16],
    pub incarnation: u64,
    /// The source is in team mode: its export needs an Export bundle.
    pub team: bool,
    pub rows: Vec<SyncSourceRowWire>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncImportWire {
    pub key_hash: [u8; 32],
    pub source_store_id: [u8; 16],
    pub source_incarnation: u64,
    pub sender_public: Vec<u8>,
    pub owner_uid: u32,
    pub adopt: bool,
    /// The source incarnation the operator accepts, 0 for none.
    pub accept_source_incarnation: u64,
    pub revive: Vec<String>,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncCommittedWire {
    pub installed: u64,
    pub retired: u64,
    pub vault_counter: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncApprovalRequestWire {
    pub request: Vec<u8>,
    pub payload: Vec<u8>,
    pub key_hash: [u8; 32],
}

fn uint(n: u64) -> Value {
    Value::Integer(n.into())
}

fn u64_of(v: &Value) -> Result<u64, DecodeError> {
    as_u64(v).ok_or(DecodeError::Shape("item is not a uint"))
}

fn u32_of(v: &Value) -> Result<u32, DecodeError> {
    u32::try_from(u64_of(v)?).map_err(|_| DecodeError::Shape("uint overflows u32"))
}

fn path_of(v: Value) -> Result<String, DecodeError> {
    let s = text_val(v)?;
    if s.len() > MAX_SYNC_PATH {
        return Err(DecodeError::Shape("sync path is too long"));
    }
    Ok(s)
}

fn items(v: Value, max: usize, what: &'static str) -> Result<Vec<Value>, DecodeError> {
    let Value::Array(items) = v else {
        return Err(DecodeError::Shape(what));
    };
    if items.len() > max {
        return Err(DecodeError::Shape(what));
    }
    Ok(items)
}

fn key_of(v: Value) -> Result<Vec<u8>, DecodeError> {
    let k = bytes_val(v)?;
    if !k.is_empty() && k.len() != SYNC_PUBLIC_KEY_LEN {
        return Err(DecodeError::Shape("transport key has the wrong length"));
    }
    Ok(k)
}

fn paths_value(paths: &[String]) -> Value {
    Value::Array(paths.iter().cloned().map(Value::Text).collect())
}

fn paths_of(v: Value) -> Result<Vec<String>, DecodeError> {
    items(v, MAX_SYNC_REVIVE, "revive is not a short array")?
        .into_iter()
        .map(path_of)
        .collect()
}

pub(crate) fn offer_request_value(r: &SyncOfferRequestWire) -> Value {
    Value::Array(vec![
        Value::Text(r.prefix.clone()),
        uint(u64::from(r.mode)),
        Value::Bytes(r.key_hash.to_vec()),
    ])
}

pub(crate) fn offer_request_of(body: Value) -> Result<SyncOfferRequestWire, DecodeError> {
    let [p, m, k] = array_n(body)?;
    Ok(SyncOfferRequestWire {
        prefix: path_of(p)?,
        mode: u8_val(&m)?,
        key_hash: fixed(k)?,
    })
}

fn row_value(r: &SyncRowWire) -> Value {
    Value::Array(vec![
        Value::Text(r.path.clone()),
        uint(r.version),
        uint(u64::from(r.owner_uid)),
        Value::Bytes(r.source_store_id.to_vec()),
        uint(r.source_incarnation),
        uint(r.source_version),
        uint(u64::from(r.state)),
    ])
}

fn row_of(v: Value) -> Result<SyncRowWire, DecodeError> {
    let [p, v_, o, s, si, sv, st] = array_n(v)?;
    Ok(SyncRowWire {
        path: path_of(p)?,
        version: u64_of(&v_)?,
        owner_uid: u32_of(&o)?,
        source_store_id: fixed(s)?,
        source_incarnation: u64_of(&si)?,
        source_version: u64_of(&sv)?,
        state: u8_val(&st)?,
    })
}

pub(crate) fn offer_value(o: &SyncOfferWire) -> Value {
    Value::Array(vec![
        Value::Bytes(o.store_id.to_vec()),
        uint(o.incarnation),
        Value::Bytes(o.public_key.clone()),
        uint(o.expires_at),
        Value::Array(o.rows.iter().map(row_value).collect()),
    ])
}

pub(crate) fn offer_of(body: Value) -> Result<SyncOfferWire, DecodeError> {
    let [s, i, k, e, rows] = array_n(body)?;
    Ok(SyncOfferWire {
        store_id: fixed(s)?,
        incarnation: u64_of(&i)?,
        public_key: key_of(k)?,
        expires_at: u64_of(&e)?,
        rows: items(rows, MAX_SYNC_ROWS, "rows is not a short array")?
            .into_iter()
            .map(row_of)
            .collect::<Result<_, _>>()?,
    })
}

pub(crate) fn export_value(x: &SyncExportWire) -> Value {
    Value::Array(vec![
        offer_value(&x.offer),
        Value::Text(x.prefix.clone()),
        paths_value(&x.revive),
        uint(u64::from(x.mode)),
        Value::Bytes(x.bundle.clone()),
    ])
}

pub(crate) fn export_of(body: Value) -> Result<SyncExportWire, DecodeError> {
    let [o, p, r, m, b] = array_n(body)?;
    Ok(SyncExportWire {
        offer: offer_of(o)?,
        prefix: path_of(p)?,
        revive: paths_of(r)?,
        mode: u8_val(&m)?,
        bundle: bytes_val(b)?,
    })
}

pub(crate) fn exported_value(x: &SyncExportedWire) -> Value {
    Value::Array(vec![
        Value::Bytes(x.store_id.to_vec()),
        uint(x.incarnation),
        Value::Bytes(x.sender_public.clone()),
        uint(x.count),
    ])
}

pub(crate) fn exported_of(body: Value) -> Result<SyncExportedWire, DecodeError> {
    let [s, i, k, c] = array_n(body)?;
    Ok(SyncExportedWire {
        store_id: fixed(s)?,
        incarnation: u64_of(&i)?,
        sender_public: key_of(k)?,
        count: u64_of(&c)?,
    })
}

pub(crate) fn entry_value(e: &SyncEntryWire) -> Value {
    Value::Array(vec![
        Value::Text(e.path.clone()),
        uint(e.source_version),
        uint(u64::from(e.kind)),
        Value::Bytes(e.sealed_a.clone()),
        Value::Bytes(e.sealed_b.clone()),
    ])
}

pub(crate) fn entry_of(body: Value) -> Result<SyncEntryWire, DecodeError> {
    let [p, v, k, a, b] = array_n(body)?;
    Ok(SyncEntryWire {
        path: path_of(p)?,
        source_version: u64_of(&v)?,
        kind: u8_val(&k)?,
        sealed_a: bytes_val(a)?,
        sealed_b: bytes_val(b)?,
    })
}

pub(crate) fn source_list_value(l: &SyncSourceListWire) -> Value {
    Value::Array(vec![
        Value::Bytes(l.store_id.to_vec()),
        uint(l.incarnation),
        uint(u64::from(l.team)),
        Value::Array(
            l.rows
                .iter()
                .map(|r| {
                    Value::Array(vec![
                        Value::Text(r.path.clone()),
                        uint(r.version),
                        uint(u64::from(r.state)),
                    ])
                })
                .collect(),
        ),
    ])
}

pub(crate) fn source_list_of(body: Value) -> Result<SyncSourceListWire, DecodeError> {
    let [s, i, t, rows] = array_n(body)?;
    let team = match u8_val(&t)? {
        0 => false,
        1 => true,
        _ => return Err(DecodeError::Shape("team is not 0 or 1")),
    };
    let rows = items(rows, MAX_SYNC_ROWS, "rows is not a short array")?
        .into_iter()
        .map(|r| {
            let [p, v, st] = array_n(r)?;
            Ok(SyncSourceRowWire {
                path: path_of(p)?,
                version: u64_of(&v)?,
                state: u8_val(&st)?,
            })
        })
        .collect::<Result<_, DecodeError>>()?;
    Ok(SyncSourceListWire {
        store_id: fixed(s)?,
        incarnation: u64_of(&i)?,
        team,
        rows,
    })
}

pub(crate) fn import_value(x: &SyncImportWire) -> Value {
    Value::Array(vec![
        Value::Bytes(x.key_hash.to_vec()),
        Value::Bytes(x.source_store_id.to_vec()),
        uint(x.source_incarnation),
        Value::Bytes(x.sender_public.clone()),
        uint(u64::from(x.owner_uid)),
        uint(u64::from(x.adopt)),
        uint(x.accept_source_incarnation),
        paths_value(&x.revive),
        uint(x.count),
    ])
}

pub(crate) fn import_of(body: Value) -> Result<SyncImportWire, DecodeError> {
    let [k, s, i, p, o, a, acc, r, c] = array_n(body)?;
    Ok(SyncImportWire {
        key_hash: fixed(k)?,
        source_store_id: fixed(s)?,
        source_incarnation: u64_of(&i)?,
        sender_public: key_of(p)?,
        owner_uid: u32_of(&o)?,
        adopt: match u8_val(&a)? {
            0 => false,
            1 => true,
            _ => return Err(DecodeError::Shape("adopt is not 0 or 1")),
        },
        accept_source_incarnation: u64_of(&acc)?,
        revive: paths_of(r)?,
        count: u64_of(&c)?,
    })
}

pub(crate) fn key_hash_value(k: &[u8; 32]) -> Value {
    Value::Array(vec![Value::Bytes(k.to_vec())])
}

pub(crate) fn key_hash_of(body: Value) -> Result<[u8; 32], DecodeError> {
    let [k] = array_n(body)?;
    fixed(k)
}

pub(crate) fn committed_value(c: &SyncCommittedWire) -> Value {
    Value::Array(vec![
        uint(c.installed),
        uint(c.retired),
        uint(c.vault_counter),
    ])
}

pub(crate) fn committed_of(body: Value) -> Result<SyncCommittedWire, DecodeError> {
    let [i, r, v] = array_n(body)?;
    Ok(SyncCommittedWire {
        installed: u64_of(&i)?,
        retired: u64_of(&r)?,
        vault_counter: u64_of(&v)?,
    })
}

pub(crate) fn path_value(p: &str) -> Value {
    Value::Array(vec![Value::Text(p.to_string())])
}

pub(crate) fn path_body_of(body: Value) -> Result<String, DecodeError> {
    let [p] = array_n(body)?;
    path_of(p)
}

pub(crate) fn approval_request_value(a: &SyncApprovalRequestWire) -> Value {
    Value::Array(vec![
        Value::Bytes(a.request.clone()),
        Value::Bytes(a.payload.clone()),
        Value::Bytes(a.key_hash.to_vec()),
    ])
}

pub(crate) fn approval_request_of(body: Value) -> Result<SyncApprovalRequestWire, DecodeError> {
    let [r, p, k] = array_n(body)?;
    Ok(SyncApprovalRequestWire {
        request: bytes_val(r)?,
        payload: bytes_val(p)?,
        key_hash: fixed(k)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encode_value, Frame, Message};

    fn rid() -> [u8; 16] {
        [0; 16]
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn offer() -> SyncOfferWire {
        SyncOfferWire {
            store_id: [1; 16],
            incarnation: 2,
            public_key: vec![3; SYNC_PUBLIC_KEY_LEN],
            expires_at: 600,
            rows: vec![SyncRowWire {
                path: "/x/k".into(),
                version: 1,
                owner_uid: 7,
                source_store_id: [4; 16],
                source_incarnation: 1,
                source_version: 5,
                state: SYNC_ROW_ACTIVE,
            }],
        }
    }

    /// One message of each new type, with the hex of its whole payload.
    fn golden() -> Vec<(u64, Message, &'static str)> {
        vec![
            (
                230,
                Message::SyncOfferRequest {
                    request: SyncOfferRequestWire {
                        prefix: "/x".into(),
                        mode: SYNC_OFFER_NEW,
                        key_hash: [9; 32],
                    },
                },
                GOLDEN[0],
            ),
            (231, Message::SyncOffer { offer: offer() }, GOLDEN[1]),
            (
                232,
                Message::SyncExport {
                    export: SyncExportWire {
                        offer: offer(),
                        prefix: "/x".into(),
                        revive: vec!["/x/r".into()],
                        mode: SYNC_EXPORT_RUN,
                        bundle: vec![],
                    },
                },
                GOLDEN[2],
            ),
            (
                233,
                Message::SyncExported {
                    exported: SyncExportedWire {
                        store_id: [1; 16],
                        incarnation: 1,
                        sender_public: vec![2; SYNC_PUBLIC_KEY_LEN],
                        count: 3,
                    },
                },
                GOLDEN[3],
            ),
            (
                234,
                Message::SyncEntry {
                    entry: SyncEntryWire {
                        path: "/x/k".into(),
                        source_version: 4,
                        kind: SYNC_ENTRY_VALUE,
                        sealed_a: vec![5; 4],
                        sealed_b: vec![],
                    },
                },
                GOLDEN[4],
            ),
            (
                235,
                Message::SyncSourceList {
                    list: SyncSourceListWire {
                        store_id: [1; 16],
                        incarnation: 1,
                        team: false,
                        rows: vec![SyncSourceRowWire {
                            path: "/x/k".into(),
                            version: 2,
                            state: SYNC_SOURCE_RETIRED,
                        }],
                    },
                },
                GOLDEN[5],
            ),
            (
                236,
                Message::SyncImport {
                    import: SyncImportWire {
                        key_hash: [9; 32],
                        source_store_id: [1; 16],
                        source_incarnation: 1,
                        sender_public: vec![2; SYNC_PUBLIC_KEY_LEN],
                        owner_uid: 1000,
                        adopt: true,
                        accept_source_incarnation: 0,
                        revive: vec![],
                        count: 1,
                    },
                },
                GOLDEN[6],
            ),
            (237, Message::SyncCommit { key_hash: [9; 32] }, GOLDEN[7]),
            (
                238,
                Message::SyncCommitted {
                    committed: SyncCommittedWire {
                        installed: 2,
                        retired: 1,
                        vault_counter: 9,
                    },
                },
                GOLDEN[8],
            ),
            (
                239,
                Message::SecretRetire {
                    path: "/x/k".into(),
                },
                GOLDEN[9],
            ),
            (
                240,
                Message::SyncApprovalRequest {
                    approval: SyncApprovalRequestWire {
                        request: vec![1],
                        payload: vec![2],
                        key_hash: [9; 32],
                    },
                },
                GOLDEN[10],
            ),
        ]
    }

    const GOLDEN: [&str; 11] = [
        "840118e6500000000000000000000000000000000083622f780058200909090909090909090909090909090909090909090909090909090909090909",
        "840118e7500000000000000000000000000000000085500101010101010101010101010101010102582003030303030303030303030303030303030303030303030303030303030303031902588187642f782f6b01075004040404040404040404040404040404010501",
        "840118e850000000000000000000000000000000008585500101010101010101010101010101010102582003030303030303030303030303030303030303030303030303030303030303031902588187642f782f6b01075004040404040404040404040404040404010501622f7881642f782f720140",
        "840118e95000000000000000000000000000000000845001010101010101010101010101010101015820020202020202020202020202020202020202020202020202020202020202020203",
        "840118ea500000000000000000000000000000000085642f782f6b0401440505050540",
        "840118eb500000000000000000000000000000000084500101010101010101010101010101010101008183642f782f6b0202",
        "840118ec50000000000000000000000000000000008958200909090909090909090909090909090909090909090909090909090909090909500101010101010101010101010101010101582002020202020202020202020202020202020202020202020202020202020202021903e801008001",
        "840118ed50000000000000000000000000000000008158200909090909090909090909090909090909090909090909090909090909090909",
        "840118ee500000000000000000000000000000000083020109",
        "840118ef500000000000000000000000000000000081642f782f6b",
        "840118f05000000000000000000000000000000000834101410258200909090909090909090909090909090909090909090909090909090909090909",
    ];

    #[test]
    fn each_sync_message_has_a_golden_encoding_and_round_trips() {
        for (n, message, hex_want) in golden() {
            assert_eq!(message.message_type(), n);
            let frame = Frame {
                request_id: rid(),
                message,
            };
            let payload = frame.encode_payload();
            assert_eq!(hex(&payload), hex_want, "type {n}");
            assert_eq!(Frame::decode_payload(&payload).unwrap(), frame, "type {n}");
        }
    }

    /// The body of `message`, its payload rebuilt with `edit` applied to the
    /// body array.
    fn edited(n: u64, message: &Message, edit: impl FnOnce(&mut Vec<Value>)) -> Vec<u8> {
        let payload = Frame {
            request_id: rid(),
            message: message.clone(),
        }
        .encode_payload();
        let Value::Array(mut outer) = ciborium::de::from_reader(&payload[..]).unwrap() else {
            unreachable!()
        };
        let Value::Array(mut body) = outer.pop().unwrap() else {
            panic!("type {n}: the body is not an array")
        };
        edit(&mut body);
        outer.push(Value::Array(body));
        encode_value(&Value::Array(outer))
    }

    #[test]
    fn each_sync_message_refuses_an_unknown_field_trailing_bytes_and_a_missing_field() {
        for (n, message, _) in golden() {
            let extra = edited(n, &message, |b| b.push(Value::Integer(0.into())));
            assert!(
                Frame::decode_payload(&extra).is_err(),
                "type {n} took a field"
            );
            let short = edited(n, &message, |b| {
                b.pop();
            });
            assert!(
                Frame::decode_payload(&short).is_err(),
                "type {n} lost a field"
            );
            let mut trailing = Frame {
                request_id: rid(),
                message: message.clone(),
            }
            .encode_payload();
            trailing.push(0);
            assert!(
                Frame::decode_payload(&trailing).is_err(),
                "type {n} trailing"
            );
        }
    }

    #[test]
    fn a_transport_key_of_the_wrong_length_is_refused() {
        let mut o = offer();
        o.public_key = vec![3; 31];
        let payload = Frame {
            request_id: rid(),
            message: Message::SyncOffer { offer: o },
        }
        .encode_payload();
        assert!(Frame::decode_payload(&payload).is_err());
    }

    #[test]
    fn types_140_to_150_stay_unserved() {
        for t in 140u64..=150 {
            let v = Value::Array(vec![
                Value::Integer(1.into()),
                Value::Integer(t.into()),
                Value::Bytes(vec![0; 16]),
                Value::Bytes(vec![]),
            ]);
            assert_eq!(
                Frame::decode_payload(&encode_value(&v)),
                Err(DecodeError::UnknownMessageType(t))
            );
        }
    }
}
