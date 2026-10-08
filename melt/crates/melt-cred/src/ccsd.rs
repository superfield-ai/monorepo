//! A client for the CCSD `credd` daemon: key create, inspect, and sign over its local socket.
//!
//! Melt speaks the protocol and links no CCSD crate. The wire format is CCSD's version 1, defined in
//! `ccsd/crates/protocol/src/lib.rs`: a 4-byte big-endian length, then a deterministic CBOR array
//! `[version, message_type, request_id, body]`. The `golden_*` tests pin the bytes, so a drift on either
//! side fails here.
//!
//! Keys are ECDSA P-256. A key belongs to the UID of the process that created it, and only that UID may
//! inspect or sign with it; the daemon decides the UID from the kernel, not from anything sent. A
//! signature covers [`SIGN_DOMAIN`] followed by the message, so a verifier must prepend the same prefix.
//! The daemon closes the connection after any refusal, so this client does too.

use ciborium::value::Value;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// Protocol version this client speaks.
pub const VERSION: u64 = 1;
/// Length of a key ID.
pub const KEY_ID_LEN: usize = 16;
/// Length of a public key: an uncompressed SEC1 P-256 point, `0x04 || x || y`.
pub const PUBLIC_KEY_LEN: usize = 65;
/// Length of a signature: fixed `r || s`, low S.
pub const SIGNATURE_LEN: usize = 64;
/// Prefix the daemon signs before every message. Verifiers check the signature over this prefix
/// followed by the message.
pub const SIGN_DOMAIN: &[u8] = b"credd-proof-of-possession-v1\0";
/// Longest message the daemon will sign.
pub const MAX_MESSAGE_LEN: usize = 65_536;

const MAX_PAYLOAD_LEN: usize = 1_048_576;
const REQUEST_ID_LEN: usize = 16;

mod message_type {
    pub const PING: u64 = 1;
    pub const PONG: u64 = 2;
    pub const KEY_CREATE: u64 = 16;
    pub const KEY_INFO: u64 = 17;
    pub const KEY_INSPECT: u64 = 18;
    pub const KEY_SIGN: u64 = 19;
    pub const SIGNATURE: u64 = 20;
    pub const ERROR: u64 = 127;
}

/// Why the daemon refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Malformed,
    UnsupportedVersion,
    UnknownMessageType,
    /// This process's UID may not use the daemon, or does not own the key.
    Unauthorized,
    Deadline,
    UnexpectedMessage,
    /// No key has the requested ID.
    UnknownKey,
    /// The daemon could not complete the operation, for example without randomness.
    Unavailable,
    /// A code this client does not know.
    Other(u64),
}

impl Refusal {
    fn from_code(code: u64) -> Refusal {
        match code {
            1 => Refusal::Malformed,
            2 => Refusal::UnsupportedVersion,
            3 => Refusal::UnknownMessageType,
            4 => Refusal::Unauthorized,
            5 => Refusal::Deadline,
            6 => Refusal::UnexpectedMessage,
            7 => Refusal::UnknownKey,
            8 => Refusal::Unavailable,
            other => Refusal::Other(other),
        }
    }
}

#[derive(Debug)]
pub enum CcsdError {
    /// The socket failed, or the connection was already closed by an earlier refusal.
    Io(io::Error),
    /// The daemon refused the request and closed the connection.
    Refused(Refusal),
    /// The reply did not match the protocol.
    Protocol(&'static str),
    /// The message is longer than the daemon will sign.
    MessageTooLong,
}

impl fmt::Display for CcsdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CcsdError::Io(e) => write!(f, "credd socket: {e}"),
            CcsdError::Refused(r) => write!(f, "credd refused: {r:?}"),
            CcsdError::Protocol(what) => write!(f, "credd protocol: {what}"),
            CcsdError::MessageTooLong => write!(f, "message longer than {MAX_MESSAGE_LEN} bytes"),
        }
    }
}

impl std::error::Error for CcsdError {}

impl From<io::Error> for CcsdError {
    fn from(e: io::Error) -> Self {
        CcsdError::Io(e)
    }
}

/// A key the daemon holds. The private half never leaves the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    pub key_id: [u8; KEY_ID_LEN],
    pub public_key: [u8; PUBLIC_KEY_LEN],
}

/// One connection to `credd`.
pub struct CcsdClient {
    stream: Option<UnixStream>,
}

impl CcsdClient {
    /// Connect to the daemon's socket. Every read and write gives up after `timeout`.
    pub fn connect(socket: &Path, timeout: Duration) -> Result<CcsdClient, CcsdError> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(CcsdClient {
            stream: Some(stream),
        })
    }

    /// Round-trip `data` to check the daemon is alive and accepts this process.
    pub fn ping(&mut self, data: &[u8]) -> Result<(), CcsdError> {
        match self.call(message_type::PING, Value::Bytes(data.to_vec()))? {
            (message_type::PONG, Value::Bytes(echo)) if echo == data => Ok(()),
            _ => Err(CcsdError::Protocol("Ping did not get its Pong")),
        }
    }

    /// Create a key owned by this process's UID.
    pub fn create_key(&mut self) -> Result<KeyInfo, CcsdError> {
        let reply = self.call(message_type::KEY_CREATE, Value::Bytes(Vec::new()))?;
        key_info(reply)
    }

    /// Describe a key this process's UID owns.
    pub fn inspect_key(&mut self, key_id: &[u8; KEY_ID_LEN]) -> Result<KeyInfo, CcsdError> {
        let reply = self.call(message_type::KEY_INSPECT, Value::Bytes(key_id.to_vec()))?;
        key_info(reply)
    }

    /// Sign [`SIGN_DOMAIN`] followed by `message` with a key this process's UID owns.
    pub fn sign(
        &mut self,
        key_id: &[u8; KEY_ID_LEN],
        message: &[u8],
    ) -> Result<[u8; SIGNATURE_LEN], CcsdError> {
        if message.len() > MAX_MESSAGE_LEN {
            return Err(CcsdError::MessageTooLong);
        }
        let body = Value::Array(vec![
            Value::Bytes(key_id.to_vec()),
            Value::Bytes(message.to_vec()),
        ]);
        match self.call(message_type::KEY_SIGN, body)? {
            (message_type::SIGNATURE, Value::Bytes(sig)) => sig
                .try_into()
                .map_err(|_| CcsdError::Protocol("signature has the wrong length")),
            _ => Err(CcsdError::Protocol("KeySign did not get a Signature")),
        }
    }

    fn call(&mut self, kind: u64, body: Value) -> Result<(u64, Value), CcsdError> {
        let result = self.exchange(kind, body);
        if result.is_err() {
            // A refusal or a broken reply leaves the stream unusable: the daemon has closed it, or we no
            // longer know where the next frame starts.
            self.stream = None;
        }
        result
    }

    fn exchange(&mut self, kind: u64, body: Value) -> Result<(u64, Value), CcsdError> {
        let stream = self.stream.as_mut().ok_or_else(|| {
            CcsdError::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                "connection closed after an earlier refusal",
            ))
        })?;
        let mut request_id = [0u8; REQUEST_ID_LEN];
        getrandom::fill(&mut request_id)
            .map_err(|_| CcsdError::Io(io::Error::other("no randomness for a request ID")))?;
        stream.write_all(&encode_frame(kind, &request_id, body))?;

        let mut prefix = [0u8; 4];
        stream.read_exact(&mut prefix)?;
        let len = u32::from_be_bytes(prefix) as usize;
        if len == 0 || len > MAX_PAYLOAD_LEN {
            return Err(CcsdError::Protocol("reply length out of range"));
        }
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload)?;
        let (reply_id, reply_kind, reply_body) = decode_payload(&payload)?;
        if reply_kind == message_type::ERROR {
            let code =
                as_u64(&reply_body).ok_or(CcsdError::Protocol("error body is not a uint"))?;
            return Err(CcsdError::Refused(Refusal::from_code(code)));
        }
        if reply_id != request_id {
            return Err(CcsdError::Protocol("reply answers another request"));
        }
        Ok((reply_kind, reply_body))
    }
}

fn key_info(reply: (u64, Value)) -> Result<KeyInfo, CcsdError> {
    let (message_type::KEY_INFO, Value::Array(items)) = reply else {
        return Err(CcsdError::Protocol("expected KeyInfo"));
    };
    let [Value::Bytes(key_id), Value::Bytes(public_key)]: [Value; 2] = items
        .try_into()
        .map_err(|_| CcsdError::Protocol("KeyInfo does not have 2 items"))?
    else {
        return Err(CcsdError::Protocol("KeyInfo items are not byte strings"));
    };
    Ok(KeyInfo {
        key_id: key_id
            .try_into()
            .map_err(|_| CcsdError::Protocol("key ID has the wrong length"))?,
        public_key: public_key
            .try_into()
            .map_err(|_| CcsdError::Protocol("public key has the wrong length"))?,
    })
}

fn encode_frame(kind: u64, request_id: &[u8; REQUEST_ID_LEN], body: Value) -> Vec<u8> {
    let value = Value::Array(vec![
        Value::Integer(VERSION.into()),
        Value::Integer(kind.into()),
        Value::Bytes(request_id.to_vec()),
        body,
    ]);
    let mut payload = Vec::new();
    // Writing CBOR into a Vec cannot fail.
    ciborium::ser::into_writer(&value, &mut payload).expect("CBOR into a Vec");
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    out
}

fn decode_payload(payload: &[u8]) -> Result<([u8; REQUEST_ID_LEN], u64, Value), CcsdError> {
    let mut rest = payload;
    let value: Value = ciborium::de::from_reader(&mut rest)
        .map_err(|_| CcsdError::Protocol("reply is not CBOR"))?;
    if !rest.is_empty() {
        return Err(CcsdError::Protocol("trailing bytes after reply"));
    }
    let Value::Array(items) = value else {
        return Err(CcsdError::Protocol("reply is not an array"));
    };
    let [version, kind, request_id, body]: [Value; 4] = items
        .try_into()
        .map_err(|_| CcsdError::Protocol("reply does not have 4 items"))?;
    if as_u64(&version) != Some(VERSION) {
        return Err(CcsdError::Protocol("reply has another protocol version"));
    }
    let kind = as_u64(&kind).ok_or(CcsdError::Protocol("message type is not a uint"))?;
    let Value::Bytes(request_id) = request_id else {
        return Err(CcsdError::Protocol("request ID is not a byte string"));
    };
    let request_id = request_id
        .try_into()
        .map_err(|_| CcsdError::Protocol("request ID has the wrong length"))?;
    Ok((request_id, kind, body))
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(i) => u64::try_from(*i).ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rid() -> [u8; REQUEST_ID_LEN] {
        core::array::from_fn(|i| i as u8)
    }

    /// The `Ping` example pinned in credd's protocol docs, byte for byte.
    #[test]
    fn golden_ping_matches_credd() {
        let mut expected = vec![0x00, 0x00, 0x00, 0x16, 0x84, 0x01, 0x01, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x41, 0x01]);
        assert_eq!(
            encode_frame(message_type::PING, &rid(), Value::Bytes(vec![1])),
            expected
        );
    }

    #[test]
    fn golden_key_sign_is_canonical() {
        let frame = encode_frame(
            message_type::KEY_SIGN,
            &rid(),
            Value::Array(vec![Value::Bytes(vec![9; 16]), Value::Bytes(b"m".to_vec())]),
        );
        // array(4), 1, 19, bytes(16) request ID, array(2) [bytes(16) key ID, bytes(1) "m"]
        let mut expected = vec![0x84, 0x01, 0x13, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x82, 0x50]);
        expected.extend([9u8; 16]);
        expected.extend([0x41, b'm']);
        assert_eq!(&frame[4..], &expected[..]);
        assert_eq!(
            u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize,
            expected.len()
        );
    }

    #[test]
    fn replies_are_checked() {
        let mut ok = Vec::new();
        ciborium::ser::into_writer(
            &Value::Array(vec![
                Value::Integer(1.into()),
                Value::Integer(127.into()),
                Value::Bytes(vec![0; 16]),
                Value::Integer(7.into()),
            ]),
            &mut ok,
        )
        .unwrap();
        let (_, kind, body) = decode_payload(&ok).unwrap();
        assert_eq!(kind, message_type::ERROR);
        assert_eq!(
            Refusal::from_code(as_u64(&body).unwrap()),
            Refusal::UnknownKey
        );
        let mut trailing = ok.clone();
        trailing.push(0);
        assert!(decode_payload(&trailing).is_err());
    }
}
