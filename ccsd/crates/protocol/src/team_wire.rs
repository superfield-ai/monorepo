//! Wire shapes of team authorization (ADR 0001, ADR 0004; message types 113 to
//! 120).
//!
//! An administrator asks for a request to be put in front of the approvers
//! (113, answered by 114), reads the pending requests (119, answered by 120),
//! reads the roster (117, answered by 118) and executes a signed bundle (115,
//! answered by 116).
//!
//! No body names the caller. Core derives the requester of a request from the
//! connection's kernel peer UID, so [`TeamRequestWire`] has no requester
//! field: a body that tried to carry one would not decode. The request and
//! bundle bytes are core's canonical CBOR (`ccsd-core::approval`), carried as
//! opaque byte strings and checked by core, never by this crate. No body
//! carries a private key. An approver signs elsewhere and only the bundle of
//! signatures comes back.

use ciborium::value::Value;

use crate::{array_n, as_u64, bytes_val, fixed, text_val, u8_val, DecodeError};

/// Most bytes a request, a payload, a bundle or a roster may be on the wire.
/// Core's own limits are tighter (64 KiB payload).
pub const MAX_TEAM_BLOB: usize = 128 * 1024;
/// Most pending requests one reply carries.
pub const MAX_TEAM_PENDING: usize = 256;

/// What an administrator asks core to put before the approvers. The
/// requester is not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamRequestWire {
    /// `ApprovalAction` as core numbers it.
    pub action: u8,
    pub target: String,
    pub payload: Vec<u8>,
    /// Mandatory for an export, none otherwise.
    pub recipient_key_hash: Option<[u8; 32]>,
    pub validity_secs: u64,
}

/// An authorized export's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamExportWire {
    pub path: String,
    pub version: u64,
    pub recipient_key_hash: [u8; 32],
}

/// The result of an executed bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamOutcomeWire {
    pub operation_id: [u8; 16],
    pub action: u8,
    pub policy_epoch: u64,
    pub roster_epoch: u64,
    /// `ApproverTier` as core numbers it.
    pub tier: u8,
    pub signers: Vec<String>,
    pub signer_count: u64,
    pub export: Option<TeamExportWire>,
    /// The recorded outcome of a bundle executed earlier. Nothing was applied.
    pub recorded: bool,
}

/// One pending request: its canonical bytes and the payload it was made with
/// (empty after a restart).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamPendingWire {
    pub request: Vec<u8>,
    pub payload: Vec<u8>,
}

fn uint(n: u64) -> Value {
    Value::Integer(n.into())
}

fn num(v: &Value) -> Result<u64, DecodeError> {
    as_u64(v).ok_or(DecodeError::Shape("item is not a uint"))
}

fn blob(v: Value) -> Result<Vec<u8>, DecodeError> {
    let b = bytes_val(v)?;
    if b.len() > MAX_TEAM_BLOB {
        return Err(DecodeError::Shape("byte string is too long"));
    }
    Ok(b)
}

pub(crate) fn request_value(r: &TeamRequestWire) -> Value {
    Value::Array(vec![
        uint(u64::from(r.action)),
        Value::Text(r.target.clone()),
        Value::Bytes(r.payload.clone()),
        Value::Bytes(r.recipient_key_hash.map(|h| h.to_vec()).unwrap_or_default()),
        uint(r.validity_secs),
    ])
}

pub(crate) fn request_of(body: Value) -> Result<TeamRequestWire, DecodeError> {
    let [action, target, payload, recipient, validity] = array_n(body)?;
    let recipient_key_hash = match recipient {
        Value::Bytes(b) if b.is_empty() => None,
        other => Some(fixed(other)?),
    };
    Ok(TeamRequestWire {
        action: u8_val(&action)?,
        target: text_val(target)?,
        payload: blob(payload)?,
        recipient_key_hash,
        validity_secs: num(&validity)?,
    })
}

/// A body that is one byte string: a request, a bundle or a roster.
pub(crate) fn blob_value(b: &[u8]) -> Value {
    Value::Array(vec![Value::Bytes(b.to_vec())])
}

pub(crate) fn blob_of(body: Value) -> Result<Vec<u8>, DecodeError> {
    let [b] = array_n(body)?;
    blob(b)
}

pub(crate) fn outcome_value(o: &TeamOutcomeWire) -> Value {
    Value::Array(vec![
        Value::Bytes(o.operation_id.to_vec()),
        uint(u64::from(o.action)),
        uint(o.policy_epoch),
        uint(o.roster_epoch),
        uint(u64::from(o.tier)),
        Value::Array(o.signers.iter().cloned().map(Value::Text).collect()),
        uint(o.signer_count),
        match &o.export {
            None => Value::Array(Vec::new()),
            Some(e) => Value::Array(vec![
                Value::Text(e.path.clone()),
                uint(e.version),
                Value::Bytes(e.recipient_key_hash.to_vec()),
            ]),
        },
        Value::Bool(o.recorded),
    ])
}

pub(crate) fn outcome_of(body: Value) -> Result<TeamOutcomeWire, DecodeError> {
    let [op, action, pe, re, tier, signers, count, export, recorded] = array_n(body)?;
    let Value::Array(names) = signers else {
        return Err(DecodeError::Shape("signers is not an array"));
    };
    if names.len() > 64 {
        return Err(DecodeError::Shape("too many signers"));
    }
    let Value::Array(ex) = export else {
        return Err(DecodeError::Shape("export is not an array"));
    };
    let export = if ex.is_empty() {
        None
    } else {
        let [path, version, recipient]: [Value; 3] = ex
            .try_into()
            .map_err(|_| DecodeError::Shape("export has the wrong length"))?;
        Some(TeamExportWire {
            path: text_val(path)?,
            version: num(&version)?,
            recipient_key_hash: fixed(recipient)?,
        })
    };
    let Value::Bool(recorded) = recorded else {
        return Err(DecodeError::Shape("item is not a bool"));
    };
    Ok(TeamOutcomeWire {
        operation_id: fixed(op)?,
        action: u8_val(&action)?,
        policy_epoch: num(&pe)?,
        roster_epoch: num(&re)?,
        tier: u8_val(&tier)?,
        signers: names.into_iter().map(text_val).collect::<Result<_, _>>()?,
        signer_count: num(&count)?,
        export,
        recorded,
    })
}

pub(crate) fn pending_value(items: &[TeamPendingWire]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|p| {
                Value::Array(vec![
                    Value::Bytes(p.request.clone()),
                    Value::Bytes(p.payload.clone()),
                ])
            })
            .collect(),
    )
}

pub(crate) fn pending_of(body: Value) -> Result<Vec<TeamPendingWire>, DecodeError> {
    let Value::Array(items) = body else {
        return Err(DecodeError::Shape("pending is not an array"));
    };
    if items.len() > MAX_TEAM_PENDING {
        return Err(DecodeError::Shape("too many pending requests"));
    }
    items
        .into_iter()
        .map(|item| {
            let [request, payload] = array_n(item)?;
            Ok(TeamPendingWire {
                request: blob(request)?,
                payload: blob(payload)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Frame, Message};

    fn round(m: Message) -> Message {
        let f = Frame {
            request_id: [5; 16],
            message: m,
        };
        Frame::decode_payload(&f.encode()[4..]).unwrap().message
    }

    fn outcome() -> TeamOutcomeWire {
        TeamOutcomeWire {
            operation_id: [1; 16],
            action: 1,
            policy_epoch: 3,
            roster_epoch: 2,
            tier: 0,
            signers: vec!["alice".into(), "bob".into()],
            signer_count: 2,
            export: None,
            recorded: false,
        }
    }

    #[test]
    fn the_team_messages_are_113_to_120_and_round_trip() {
        let msgs = vec![
            (
                113,
                Message::TeamRequest {
                    request: TeamRequestWire {
                        action: 1,
                        target: String::new(),
                        payload: vec![1, 2, 3],
                        recipient_key_hash: None,
                        validity_secs: 300,
                    },
                },
            ),
            (
                113,
                Message::TeamRequest {
                    request: TeamRequestWire {
                        action: 3,
                        target: "/team/key".into(),
                        payload: Vec::new(),
                        recipient_key_hash: Some([9; 32]),
                        validity_secs: 60,
                    },
                },
            ),
            (
                114,
                Message::TeamRequestReply {
                    request: vec![7; 40],
                },
            ),
            (
                115,
                Message::TeamExecute {
                    bundle: vec![8; 50],
                },
            ),
            (116, Message::TeamOutcome { outcome: outcome() }),
            (
                116,
                Message::TeamOutcome {
                    outcome: TeamOutcomeWire {
                        export: Some(TeamExportWire {
                            path: "/team/key".into(),
                            version: 4,
                            recipient_key_hash: [2; 32],
                        }),
                        recorded: true,
                        ..outcome()
                    },
                },
            ),
            (117, Message::TeamRosterRequest),
            (118, Message::TeamRoster { roster: Vec::new() }),
            (
                118,
                Message::TeamRoster {
                    roster: vec![1; 30],
                },
            ),
            (119, Message::TeamPendingRequest),
            (
                120,
                Message::TeamPending {
                    items: vec![TeamPendingWire {
                        request: vec![1; 10],
                        payload: vec![2; 10],
                    }],
                },
            ),
        ];
        for (ty, m) in msgs {
            assert_eq!(m.message_type(), ty);
            assert_eq!(round(m.clone()), m);
        }
    }

    #[test]
    fn a_request_body_with_a_requester_field_does_not_decode() {
        // The wire has no requester: a sixth item is a shape error, so a
        // caller cannot even attempt to name one.
        let body = Value::Array(vec![
            uint(1),
            Value::Text(String::new()),
            Value::Bytes(vec![1]),
            Value::Bytes(Vec::new()),
            uint(300),
            Value::Text("somebody-else".into()),
        ]);
        assert!(request_of(body).is_err());
    }

    #[test]
    fn an_oversized_blob_is_refused() {
        let body = Value::Array(vec![Value::Bytes(vec![0; MAX_TEAM_BLOB + 1])]);
        assert!(blob_of(body).is_err());
    }
}
