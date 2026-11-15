//! Wire shapes of seal migration, KEK rotation and the erase of the retired
//! seal (ADR 0029, message types 180 to 183). ADR 0026 built the library.
//!
//! An administrator runs one step (`SealRun`, 180, answered by `SealResult`,
//! 181) or asks for the request the approvers sign (`SealQuorumRequest`, 182,
//! answered by `SealQuorumReply`, 183). In team mode a `SealRun` carries the
//! quorum bundle. Core decides from the socket's kernel peer UID. No body
//! carries a key. The request, the payload and the bundle are core's canonical
//! CBOR, opaque to this crate.

use ciborium::value::Value;

use crate::{array_n, as_u64, bytes_val, fixed, text_val, u8_val, DecodeError};

/// `SealRun.op` and `SealQuorumRequest.op`.
pub const SEAL_OP_MIGRATE: u8 = 1;
pub const SEAL_OP_ERASE_RETIRED: u8 = 2;

/// `target`: a new KEK for the software seal.
pub const SEAL_TARGET_ROTATE_KEK: u8 = 1;
/// `target`: the operator seal service at `socket`.
pub const SEAL_TARGET_OPERATOR: u8 = 2;

/// Longest socket path and profile name.
pub const MAX_SEAL_TEXT: usize = 4096;
/// Most bytes a bundle, a request or a payload may be.
pub const MAX_SEAL_BLOB: usize = 128 * 1024;

/// One step to run. `bundle` is empty for an administrator's plain call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealRunWire {
    pub op: u8,
    /// `SEAL_TARGET_*`, 0 for an erase.
    pub target: u8,
    pub socket: String,
    pub bundle: Vec<u8>,
}

/// What a finished step did. No key or secret. An erase answers zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealResultWire {
    pub op: u8,
    pub entries_rewrapped: u64,
    pub from_profile: String,
    pub to_profile: String,
    pub from_epoch: u64,
    pub to_epoch: u64,
    pub vault_counter: u64,
    pub manifest_hash: [u8; 32],
}

/// A request for the approvers to sign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealQuorumRequestWire {
    pub op: u8,
    pub target: u8,
    pub socket: String,
    pub validity_secs: u64,
}

fn uint(n: u64) -> Value {
    Value::Integer(n.into())
}

fn num(v: &Value) -> Result<u64, DecodeError> {
    as_u64(v).ok_or(DecodeError::Shape("item is not a uint"))
}

fn short_text(v: Value) -> Result<String, DecodeError> {
    let t = text_val(v)?;
    if t.len() > MAX_SEAL_TEXT {
        return Err(DecodeError::Shape("seal text is too long"));
    }
    Ok(t)
}

fn blob(v: Value) -> Result<Vec<u8>, DecodeError> {
    let b = bytes_val(v)?;
    if b.len() > MAX_SEAL_BLOB {
        return Err(DecodeError::Shape("seal blob is too large"));
    }
    Ok(b)
}

pub(crate) fn run_value(r: &SealRunWire) -> Value {
    Value::Array(vec![
        uint(u64::from(r.op)),
        uint(u64::from(r.target)),
        Value::Text(r.socket.clone()),
        Value::Bytes(r.bundle.clone()),
    ])
}

pub(crate) fn run_of(body: Value) -> Result<SealRunWire, DecodeError> {
    let [op, target, socket, bundle] = array_n(body)?;
    Ok(SealRunWire {
        op: u8_val(&op)?,
        target: u8_val(&target)?,
        socket: short_text(socket)?,
        bundle: blob(bundle)?,
    })
}

pub(crate) fn result_value(r: &SealResultWire) -> Value {
    Value::Array(vec![
        uint(u64::from(r.op)),
        uint(r.entries_rewrapped),
        Value::Text(r.from_profile.clone()),
        Value::Text(r.to_profile.clone()),
        uint(r.from_epoch),
        uint(r.to_epoch),
        uint(r.vault_counter),
        Value::Bytes(r.manifest_hash.to_vec()),
    ])
}

pub(crate) fn result_of(body: Value) -> Result<SealResultWire, DecodeError> {
    let [op, n, from, to, fe, te, counter, hash] = array_n(body)?;
    Ok(SealResultWire {
        op: u8_val(&op)?,
        entries_rewrapped: num(&n)?,
        from_profile: short_text(from)?,
        to_profile: short_text(to)?,
        from_epoch: num(&fe)?,
        to_epoch: num(&te)?,
        vault_counter: num(&counter)?,
        manifest_hash: fixed(hash)?,
    })
}

pub(crate) fn quorum_request_value(r: &SealQuorumRequestWire) -> Value {
    Value::Array(vec![
        uint(u64::from(r.op)),
        uint(u64::from(r.target)),
        Value::Text(r.socket.clone()),
        uint(r.validity_secs),
    ])
}

pub(crate) fn quorum_request_of(body: Value) -> Result<SealQuorumRequestWire, DecodeError> {
    let [op, target, socket, validity] = array_n(body)?;
    Ok(SealQuorumRequestWire {
        op: u8_val(&op)?,
        target: u8_val(&target)?,
        socket: short_text(socket)?,
        validity_secs: num(&validity)?,
    })
}

pub(crate) fn quorum_reply_value(request: &[u8], payload: &[u8]) -> Value {
    Value::Array(vec![
        Value::Bytes(request.to_vec()),
        Value::Bytes(payload.to_vec()),
    ])
}

pub(crate) fn quorum_reply_of(body: Value) -> Result<(Vec<u8>, Vec<u8>), DecodeError> {
    let [request, payload] = array_n(body)?;
    Ok((blob(request)?, blob(payload)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_round_trips_and_an_oversized_bundle_is_refused() {
        let r = SealRunWire {
            op: SEAL_OP_MIGRATE,
            target: SEAL_TARGET_OPERATOR,
            socket: "seal.sock".into(),
            bundle: vec![1, 2, 3],
        };
        assert_eq!(run_of(run_value(&r)).unwrap(), r);
        let big = SealRunWire {
            bundle: vec![0; MAX_SEAL_BLOB + 1],
            ..r
        };
        assert!(run_of(run_value(&big)).is_err());
    }

    #[test]
    fn a_result_round_trips_and_a_short_hash_is_refused() {
        let r = SealResultWire {
            op: SEAL_OP_MIGRATE,
            entries_rewrapped: 3,
            from_profile: "software".into(),
            to_profile: "operator-seal-local".into(),
            from_epoch: 1,
            to_epoch: 2,
            vault_counter: 9,
            manifest_hash: [5; 32],
        };
        assert_eq!(result_of(result_value(&r)).unwrap(), r);
        let Value::Array(mut v) = result_value(&r) else {
            unreachable!()
        };
        v[7] = Value::Bytes(vec![1; 31]);
        assert!(result_of(Value::Array(v)).is_err());
    }

    #[test]
    fn a_quorum_request_and_reply_round_trip() {
        let q = SealQuorumRequestWire {
            op: SEAL_OP_ERASE_RETIRED,
            target: 0,
            socket: String::new(),
            validity_secs: 300,
        };
        assert_eq!(quorum_request_of(quorum_request_value(&q)).unwrap(), q);
        assert_eq!(
            quorum_reply_of(quorum_reply_value(b"req", b"pay")).unwrap(),
            (b"req".to_vec(), b"pay".to_vec())
        );
    }
}
