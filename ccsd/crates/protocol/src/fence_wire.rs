//! Wire shapes of writer fencing (ADR 0025 and ADR 0027, message types 176 to
//! 178). Types 170 to 175 belong to audit shipping (ADR 0024). 179 stays free.
//!
//! An administrator reads the fence (176, answered by 177) and submits one step
//! or one piece of evidence (178, answered by 177 with the new state, or by
//! `RuntimeRefused`). Core decides from the socket's kernel peer UID. No body
//! carries a key or a secret. The evidence bytes are core's canonical CBOR
//! (`ccsd-core::fencing_wire`), checked by core and opaque to this crate.

use ciborium::value::Value;

use crate::{array_n, as_u64, bytes_val, fixed, text_val, u8_val, DecodeError};

/// Most bytes one evidence record may be on the wire.
pub const MAX_FENCE_EVIDENCE: usize = 8 * 1024;
/// `FenceSubmit.kind`.
pub const FENCE_SUBMIT_ITEM1: u8 = 1;
pub const FENCE_SUBMIT_INFRASTRUCTURE: u8 = 2;
pub const FENCE_SUBMIT_MANUAL: u8 = 3;
pub const FENCE_SUBMIT_EXPIRY_WAIT: u8 = 4;
pub const FENCE_SUBMIT_UNFENCED: u8 = 5;
/// Verify and activate. Core refuses with the missing parts when evidence is
/// not complete.
pub const FENCE_SUBMIT_ACTIVATE: u8 = 6;

/// `FenceStatusWire.state`.
pub const FENCE_STATE_REQUESTED: u8 = 1;
pub const FENCE_STATE_FENCED: u8 = 2;
pub const FENCE_STATE_VERIFIED: u8 = 3;
pub const FENCE_STATE_ACTIVATED: u8 = 4;

/// `FenceStatusWire.missing`: 1 to 4 are the parts of item 1 in order (seal
/// revoked, providers disabled, gateway removed, incarnation recorded), 5 is
/// item 2, 6 is "the state is not `fenced`".
pub const FENCE_MISSING_ITEM2: u8 = 5;
pub const FENCE_MISSING_STATE: u8 = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FenceStatusWire {
    pub state: u8,
    pub missing: Vec<u8>,
    /// Item 2 kind recorded (1 infrastructure, 2 manual, 3 expiry), 0 none.
    pub item2: u8,
    pub store_id: [u8; 16],
    pub old_instance: [u8; 16],
    pub new_instance: [u8; 16],
    pub new_incarnation: u64,
    /// What a signer's evidence must name.
    pub nonce: [u8; 16],
    /// Set when activation used the exception: the residual dual-writer window.
    pub unfenced_end_condition: String,
}

fn uint(n: u64) -> Value {
    Value::Integer(n.into())
}

fn id(v: &[u8; 16]) -> Value {
    Value::Bytes(v.to_vec())
}

pub(crate) fn status_value(s: &FenceStatusWire) -> Value {
    Value::Array(vec![
        uint(u64::from(s.state)),
        Value::Array(s.missing.iter().map(|m| uint(u64::from(*m))).collect()),
        uint(u64::from(s.item2)),
        id(&s.store_id),
        id(&s.old_instance),
        id(&s.new_instance),
        uint(s.new_incarnation),
        id(&s.nonce),
        Value::Text(s.unfenced_end_condition.clone()),
    ])
}

pub(crate) fn status_of(body: Value) -> Result<FenceStatusWire, DecodeError> {
    let [st, missing, i2, store, old, new, inc, nonce, end] = array_n(body)?;
    let Value::Array(items) = missing else {
        return Err(DecodeError::Shape("missing is not an array"));
    };
    if items.len() > 8 {
        return Err(DecodeError::Shape("too many missing parts"));
    }
    Ok(FenceStatusWire {
        state: u8_val(&st)?,
        missing: items.iter().map(u8_val).collect::<Result<_, _>>()?,
        item2: u8_val(&i2)?,
        store_id: fixed(store)?,
        old_instance: fixed(old)?,
        new_instance: fixed(new)?,
        new_incarnation: as_u64(&inc).ok_or(DecodeError::Shape("item is not a uint"))?,
        nonce: fixed(nonce)?,
        unfenced_end_condition: text_val(end)?,
    })
}

pub(crate) fn submit_value(kind: u8, evidence: &[u8]) -> Value {
    Value::Array(vec![uint(u64::from(kind)), Value::Bytes(evidence.to_vec())])
}

pub(crate) fn submit_of(body: Value) -> Result<(u8, Vec<u8>), DecodeError> {
    let [k, e] = array_n(body)?;
    let evidence = bytes_val(e)?;
    if evidence.len() > MAX_FENCE_EVIDENCE {
        return Err(DecodeError::Shape("fence evidence is too large"));
    }
    Ok((u8_val(&k)?, evidence))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> FenceStatusWire {
        FenceStatusWire {
            state: FENCE_STATE_FENCED,
            missing: vec![1, 5],
            item2: 0,
            store_id: [1; 16],
            old_instance: [2; 16],
            new_instance: [3; 16],
            new_incarnation: 2,
            nonce: [4; 16],
            unfenced_end_condition: String::new(),
        }
    }

    #[test]
    fn a_status_round_trips() {
        let s = sample();
        assert_eq!(status_of(status_value(&s)).unwrap(), s);
    }

    #[test]
    fn a_submit_round_trips_and_an_oversized_one_is_refused() {
        assert_eq!(
            submit_of(submit_value(2, &[9; 10])).unwrap(),
            (2, vec![9; 10])
        );
        assert!(submit_of(submit_value(2, &vec![0; MAX_FENCE_EVIDENCE + 1])).is_err());
    }

    #[test]
    fn a_status_with_a_short_id_is_refused() {
        let Value::Array(mut v) = status_value(&sample()) else {
            unreachable!()
        };
        v[3] = Value::Bytes(vec![1; 15]);
        assert!(status_of(Value::Array(v)).is_err());
    }
}
