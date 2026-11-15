//! The bytes of fencing evidence on the wire and in a file (ADR 0027).
//!
//! Each piece is a canonical CBOR array `[record, signature or signatures]`.
//! `record` is the byte string the signers signed (`Termination::encode`,
//! `Attestation::encode`, `Exception::encode`), so a decoder re-reads exactly
//! what was signed. A signature is 64 bytes. Signatures of a quorum are
//! `[key id, signature]` pairs. Nothing here holds a key. The signer is
//! [`crate::fencing::FenceSigner`], used by the operator's tooling.

use ciborium::Value;

use crate::codec::{self, Fields};
use crate::fencing::{
    Attestation, Exception, SignedAttestation, SignedException, SignedTermination, Subject,
    Termination,
};

/// Most bytes one piece of evidence may be.
pub const MAX_EVIDENCE: usize = 8 * 1024;
const MAX_SIGNERS: usize = 32;
const MAX_END: usize = 200;

type Sigs = Vec<([u8; 16], [u8; 64])>;

fn subject(f: &mut Fields<'_>) -> Result<Subject, codec::CodecError> {
    Ok(Subject {
        store_id: f.fixed::<16>()?,
        old_instance: f.fixed::<16>()?,
        new_incarnation: f.u64()?,
        nonce: f.fixed::<16>()?,
    })
}

fn open(bytes: &[u8]) -> Result<Value, codec::CodecError> {
    codec::decode_canonical(bytes, MAX_EVIDENCE)
}

fn record_of(bytes: &[u8]) -> Result<Value, codec::CodecError> {
    open(bytes)
}

fn pair(v: &Value) -> Result<(Vec<u8>, &Value), codec::CodecError> {
    let mut f = Fields::new(v)?;
    let rec = f.blob(MAX_EVIDENCE)?.to_vec();
    let second = f.next_value()?;
    f.finish()?;
    Ok((rec, second))
}

fn sigs_of(v: &Value) -> Result<Sigs, codec::CodecError> {
    let mut f = Fields::new(v)?;
    let mut out = Vec::new();
    while f.remaining() > 0 {
        if out.len() >= MAX_SIGNERS {
            return Err(codec::CodecError::TooLarge);
        }
        let item = f.next_value()?;
        let mut g = Fields::new(item)?;
        let id = g.fixed::<16>()?;
        let sig = g.fixed::<64>()?;
        g.finish()?;
        out.push((id, sig));
    }
    Ok(out)
}

fn sigs_value(s: &Sigs) -> Value {
    codec::array(
        s.iter()
            .map(|(id, sig)| codec::array(vec![codec::bytes(id), codec::bytes(sig)]))
            .collect(),
    )
}

pub fn encode_termination(t: &SignedTermination) -> Vec<u8> {
    codec::encode(&codec::array(vec![
        codec::bytes(&t.record.encode()),
        codec::bytes(&t.signature),
    ]))
}

pub fn decode_termination(bytes: &[u8]) -> Result<SignedTermination, codec::CodecError> {
    let v = open(bytes)?;
    let (rec, sig) = pair(&v)?;
    let Value::Bytes(sig) = sig else {
        return Err(codec::CodecError::Shape);
    };
    let signature: [u8; 64] = sig
        .as_slice()
        .try_into()
        .map_err(|_| codec::CodecError::Shape)?;
    let rv = record_of(&rec)?;
    let mut f = Fields::new(&rv)?;
    if f.u64()? != 1 {
        return Err(codec::CodecError::Shape);
    }
    let record = Termination {
        subject: subject(&mut f)?,
        terminated_at: f.u64()?,
        not_after: f.u64()?,
        key_id: f.fixed::<16>()?,
    };
    f.finish()?;
    Ok(SignedTermination { record, signature })
}

pub fn encode_attestation(a: &SignedAttestation) -> Vec<u8> {
    codec::encode(&codec::array(vec![
        codec::bytes(&a.record.encode()),
        sigs_value(&a.signatures),
    ]))
}

pub fn decode_attestation(bytes: &[u8]) -> Result<SignedAttestation, codec::CodecError> {
    let v = open(bytes)?;
    let (rec, sigs) = pair(&v)?;
    let signatures = sigs_of(sigs)?;
    let rv = record_of(&rec)?;
    let mut f = Fields::new(&rv)?;
    if f.u64()? != 1 {
        return Err(codec::CodecError::Shape);
    }
    let record = Attestation {
        subject: subject(&mut f)?,
        attested_at: f.u64()?,
        not_after: f.u64()?,
    };
    f.finish()?;
    Ok(SignedAttestation { record, signatures })
}

pub fn encode_exception(e: &SignedException) -> Vec<u8> {
    codec::encode(&codec::array(vec![
        codec::bytes(&e.record.encode()),
        sigs_value(&e.signatures),
    ]))
}

pub fn decode_exception(bytes: &[u8]) -> Result<SignedException, codec::CodecError> {
    let v = open(bytes)?;
    let (rec, sigs) = pair(&v)?;
    let signatures = sigs_of(sigs)?;
    let rv = record_of(&rec)?;
    let mut f = Fields::new(&rv)?;
    if f.u64()? != 1 {
        return Err(codec::CodecError::Shape);
    }
    let record = Exception {
        subject: subject(&mut f)?,
        signed_at: f.u64()?,
        not_after: f.u64()?,
        end_condition: f.text(MAX_END)?.to_string(),
    };
    f.finish()?;
    Ok(SignedException { record, signatures })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fencing::FenceSigner;

    fn subj() -> Subject {
        Subject {
            store_id: [1; 16],
            old_instance: [2; 16],
            new_incarnation: 2,
            nonce: [3; 16],
        }
    }

    #[test]
    fn each_kind_round_trips() {
        let s = FenceSigner::from_seed(&[7; 32], [7; 16]).unwrap();
        let t = s.sign_termination(Termination {
            subject: subj(),
            terminated_at: 10,
            not_after: 20,
            key_id: [0; 16],
        });
        assert_eq!(decode_termination(&encode_termination(&t)).unwrap(), t);
        let a = Attestation {
            subject: subj(),
            attested_at: 10,
            not_after: 20,
        };
        let sa = SignedAttestation {
            signatures: vec![s.sign_attestation(&a)],
            record: a,
        };
        assert_eq!(decode_attestation(&encode_attestation(&sa)).unwrap(), sa);
        let e = Exception {
            subject: subj(),
            signed_at: 10,
            not_after: 20,
            end_condition: "until host A is rebuilt".into(),
        };
        let se = SignedException {
            signatures: vec![s.sign_exception(&e)],
            record: e,
        };
        assert_eq!(decode_exception(&encode_exception(&se)).unwrap(), se);
    }

    #[test]
    fn garbage_and_the_wrong_shape_are_refused() {
        assert!(decode_termination(&[0xff, 0x00]).is_err());
        assert!(decode_termination(&[]).is_err());
        let s = FenceSigner::from_seed(&[7; 32], [7; 16]).unwrap();
        let a = Attestation {
            subject: subj(),
            attested_at: 1,
            not_after: 2,
        };
        let sa = SignedAttestation {
            signatures: vec![s.sign_attestation(&a)],
            record: a,
        };
        // An attestation is not a termination.
        assert!(decode_termination(&encode_attestation(&sa)).is_err());
        assert!(decode_exception(&encode_attestation(&sa)).is_err());
    }
}
