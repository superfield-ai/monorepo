//! Wire protocol types for ccsd-core ↔ guard communication.
//!
//! Length-prefixed frames over a Unix domain socket. No JSON —
//! the protocol is deliberately minimal to keep the core's attack surface small.
//!
//! # Version 1 framing
//!
//! A frame is a 4-byte unsigned big-endian payload length followed by the
//! payload: a deterministic CBOR array `[version, message_type, request_id, body]`
//! (see `ccsd/docs/architecture.md`, section 3). The payload is 1 to
//! [`MAX_PAYLOAD_LEN`] bytes, `version` is [`VERSION`], and `request_id` is a
//! 16-byte string chosen by the client. A decoder rejects unknown versions and
//! message types, trailing bytes, duplicate or unsorted map keys, indefinite
//! lengths, non-minimal encodings, floats, tags, nesting deeper than
//! [`MAX_DEPTH`], and strings longer than [`MAX_STRING_LEN`].
//!
//! # Message registry
//!
//! | Type | Name    | Direction        | Body                                   |
//! |------|---------|------------------|----------------------------------------|
//! | 1    | `Ping`  | client → daemon  | byte string, echoed in the reply       |
//! | 2    | `Pong`  | daemon → client  | the byte string of the matching `Ping` |
//! | 16   | `KeyCreate` | client → daemon | empty byte string                  |
//! | 17   | `KeyInfo`   | daemon → client | array `[key_id, public_key]`; key is a 65-byte SEC1 point |
//! | 18   | `KeyInspect`| client → daemon | `key_id`, 16 bytes                 |
//! | 19   | `KeySign`   | client → daemon | array `[key_id, message]`          |
//! | 20   | `Signature` | daemon → client | 64-byte ECDSA P-256 `r || s`, low S |
//! | 127  | `Error` | daemon → client  | unsigned integer [`ErrorCode`]         |
//!
//! The key messages serve proof of possession. `KeyCreate` makes an ECDSA
//! P-256 key owned by the creating peer's UID and answers `KeyInfo`. `KeyInspect`
//! answers `KeyInfo` for a key the peer owns. `KeySign` signs
//! [`SIGN_DOMAIN`] followed by `message` and answers `Signature`. The
//! private key never leaves the daemon. A key is usable only by its owner:
//! any other peer gets [`ErrorCode::Unauthorized`].
//!
//! Version 1 first shipped Ed25519 keys. It was amended to ECDSA P-256 on
//! 8 October 2026, before any client existed, to match the signing profile in
//! `ccsd/docs/adr/0001-approval-protocol.md`.
//!
//! A reply carries the request ID of the request it answers. An `Error` sent
//! before a request could be decoded carries the all-zero request ID.
//!
//! # Golden encoding
//!
//! `Ping` with request ID `00 01 … 0f` and body `h'01'` encodes as:
//!
//! ```text
//! 00 00 00 16                      payload length 22
//! 84                               array(4)
//!    01                            version 1
//!    01                            message type 1 (Ping)
//!    50 00 01 02 … 0f              request ID, bytes(16)
//!    41 01                         body, bytes(1)
//! ```
//!
//! The `golden_ping_encoding` test pins these bytes.

pub mod request;

use std::fmt;
use std::io::{self, Read, Write};

use ciborium::value::Value;

/// The only protocol version this crate speaks.
pub const VERSION: u64 = 1;
/// Largest accepted payload, in bytes, excluding the 4-byte length prefix.
pub const MAX_PAYLOAD_LEN: usize = 1_048_576;
/// Deepest accepted nesting of arrays and maps. The frame array is depth 1.
pub const MAX_DEPTH: usize = 16;
/// Longest accepted byte or text string, in bytes.
pub const MAX_STRING_LEN: usize = 65_536;
/// Length of a request ID, in bytes.
pub const REQUEST_ID_LEN: usize = 16;
/// Length of the frame length prefix, in bytes.
pub const LENGTH_PREFIX_LEN: usize = 4;

// ciborium's own recursion guard. It only protects the decoder's stack; the
// protocol's depth limit is enforced afterwards by `check_value`.
const DECODER_RECURSION_LIMIT: usize = 64;

/// Length of a key ID.
pub const KEY_ID_LEN: usize = 16;
/// Length of a P-256 public key as an uncompressed SEC1 point: `0x04 || x || y`.
pub const PUBLIC_KEY_LEN: usize = 65;
/// Length of an ECDSA P-256 signature as fixed `r || s`, normalized to low S.
/// It verifies as JOSE `ES256` over [`SIGN_DOMAIN`] followed by the message.
pub const SIGNATURE_LEN: usize = 64;
/// Prefix of every signed byte string. It keeps a proof-of-possession
/// signature from being valid in any other protocol, so `KeySign` is not a
/// generic signing oracle. A verifier checks the signature over this prefix
/// followed by the message.
pub const SIGN_DOMAIN: &[u8] = b"ccsd-proof-of-possession-v1\0";

/// Identifies a key held by the daemon.
pub type KeyId = [u8; KEY_ID_LEN];

/// Correlates a reply with its request. It is not an idempotency key.
pub type RequestId = [u8; REQUEST_ID_LEN];

/// Numeric message types. See the registry in the crate documentation.
pub mod message_type {
    pub const PING: u64 = 1;
    pub const PONG: u64 = 2;
    pub const KEY_CREATE: u64 = 16;
    pub const KEY_INFO: u64 = 17;
    pub const KEY_INSPECT: u64 = 18;
    pub const KEY_SIGN: u64 = 19;
    pub const SIGNATURE: u64 = 20;
    pub const ERROR: u64 = 127;
}

/// Reason the daemon refused a frame or a connection. The daemon closes the
/// connection after sending any error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// The frame length, CBOR encoding, or body schema was invalid.
    Malformed = 1,
    /// The frame named a protocol version other than [`VERSION`].
    UnsupportedVersion = 2,
    /// The frame named a message type outside the registry.
    UnknownMessageType = 3,
    /// The connected peer's kernel credentials are not authorized.
    Unauthorized = 4,
    /// The frame was not fully received within the assembly deadline.
    Deadline = 5,
    /// The message type is valid but not accepted in this direction.
    UnexpectedMessage = 6,
    /// No key has the requested ID.
    UnknownKey = 7,
    /// The daemon could not complete the operation, for example without randomness.
    Unavailable = 8,
}

impl ErrorCode {
    fn from_u64(code: u64) -> Option<Self> {
        Some(match code {
            1 => Self::Malformed,
            2 => Self::UnsupportedVersion,
            3 => Self::UnknownMessageType,
            4 => Self::Unauthorized,
            5 => Self::Deadline,
            6 => Self::UnexpectedMessage,
            7 => Self::UnknownKey,
            8 => Self::Unavailable,
            _ => return None,
        })
    }
}

/// A decoded message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    /// Asks the daemon to create a key owned by the sending peer.
    KeyCreate,
    /// Describes a key.
    KeyInfo {
        key_id: KeyId,
        public_key: [u8; PUBLIC_KEY_LEN],
    },
    KeyInspect(KeyId),
    KeySign {
        key_id: KeyId,
        message: Vec<u8>,
    },
    Signature([u8; SIGNATURE_LEN]),
    Error(ErrorCode),
}

impl Message {
    pub fn message_type(&self) -> u64 {
        match self {
            Self::Ping(_) => message_type::PING,
            Self::Pong(_) => message_type::PONG,
            Self::KeyCreate => message_type::KEY_CREATE,
            Self::KeyInfo { .. } => message_type::KEY_INFO,
            Self::KeyInspect(_) => message_type::KEY_INSPECT,
            Self::KeySign { .. } => message_type::KEY_SIGN,
            Self::Signature(_) => message_type::SIGNATURE,
            Self::Error(_) => message_type::ERROR,
        }
    }
}

/// One protocol frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub request_id: RequestId,
    pub message: Message,
}

/// Why a frame was rejected. [`DecodeError::code`] maps it to the wire error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// Length prefix outside 1..=[`MAX_PAYLOAD_LEN`].
    Length(u32),
    /// The payload is not well-formed CBOR.
    Cbor(String),
    /// Bytes follow the frame array.
    TrailingBytes,
    /// A float appears anywhere in the payload.
    Float,
    /// A tag appears anywhere in the payload.
    Tag,
    /// Arrays or maps nest deeper than [`MAX_DEPTH`].
    TooDeep,
    /// A string is longer than [`MAX_STRING_LEN`].
    StringTooLong,
    /// A map repeats a key.
    DuplicateKey,
    /// The encoding is not the deterministic one: indefinite lengths,
    /// non-minimal heads, or unsorted map keys.
    NonCanonical,
    /// The payload is not `[version, message_type, request_id, body]`, or the
    /// body does not match the message type's schema.
    Shape(&'static str),
    UnsupportedVersion(u64),
    UnknownMessageType(u64),
}

impl DecodeError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::UnsupportedVersion(_) => ErrorCode::UnsupportedVersion,
            Self::UnknownMessageType(_) => ErrorCode::UnknownMessageType,
            _ => ErrorCode::Malformed,
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length(n) => write!(f, "payload length {n} outside 1..={MAX_PAYLOAD_LEN}"),
            Self::Cbor(e) => write!(f, "invalid CBOR: {e}"),
            Self::TrailingBytes => f.write_str("trailing bytes after frame"),
            Self::Float => f.write_str("float not allowed"),
            Self::Tag => f.write_str("tag not allowed"),
            Self::TooDeep => write!(f, "nesting deeper than {MAX_DEPTH}"),
            Self::StringTooLong => write!(f, "string longer than {MAX_STRING_LEN} bytes"),
            Self::DuplicateKey => f.write_str("duplicate map key"),
            Self::NonCanonical => f.write_str("non-deterministic CBOR encoding"),
            Self::Shape(what) => write!(f, "bad frame shape: {what}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported version {v}"),
            Self::UnknownMessageType(t) => write!(f, "unknown message type {t}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Validates a length prefix and returns the payload length.
pub fn check_length(prefix: [u8; LENGTH_PREFIX_LEN]) -> Result<usize, DecodeError> {
    let len = u32::from_be_bytes(prefix);
    match usize::try_from(len) {
        Ok(n) if (1..=MAX_PAYLOAD_LEN).contains(&n) => Ok(n),
        _ => Err(DecodeError::Length(len)),
    }
}

impl Frame {
    /// Encodes the payload, without the length prefix, as deterministic CBOR.
    pub fn encode_payload(&self) -> Vec<u8> {
        let body = match &self.message {
            Message::Ping(b) | Message::Pong(b) => Value::Bytes(b.clone()),
            Message::KeyCreate => Value::Bytes(Vec::new()),
            Message::KeyInfo { key_id, public_key } => Value::Array(vec![
                Value::Bytes(key_id.to_vec()),
                Value::Bytes(public_key.to_vec()),
            ]),
            Message::KeyInspect(key_id) => Value::Bytes(key_id.to_vec()),
            Message::KeySign { key_id, message } => Value::Array(vec![
                Value::Bytes(key_id.to_vec()),
                Value::Bytes(message.clone()),
            ]),
            Message::Signature(sig) => Value::Bytes(sig.to_vec()),
            Message::Error(code) => Value::Integer((*code as u64).into()),
        };
        let value = Value::Array(vec![
            Value::Integer(VERSION.into()),
            Value::Integer(self.message.message_type().into()),
            Value::Bytes(self.request_id.to_vec()),
            body,
        ]);
        encode_value(&value)
    }

    /// Encodes the full frame: length prefix followed by payload.
    ///
    /// Panics if the payload exceeds [`MAX_PAYLOAD_LEN`]; callers bound bodies
    /// by [`MAX_STRING_LEN`], which keeps every registered message far below it.
    pub fn encode(&self) -> Vec<u8> {
        let payload = self.encode_payload();
        assert!(payload.len() <= MAX_PAYLOAD_LEN, "frame payload too large");
        let mut out = Vec::with_capacity(LENGTH_PREFIX_LEN + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// Decodes and validates one payload (the bytes after the length prefix).
    pub fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        if payload.is_empty() || payload.len() > MAX_PAYLOAD_LEN {
            return Err(DecodeError::Length(payload.len() as u32));
        }
        let mut rest = payload;
        let value: Value =
            ciborium::de::from_reader_with_recursion_limit(&mut rest, DECODER_RECURSION_LIMIT)
                .map_err(|e| match e {
                    ciborium::de::Error::RecursionLimitExceeded => DecodeError::TooDeep,
                    other => DecodeError::Cbor(format!("{other:?}")),
                })?;
        if !rest.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        check_value(&value, 1)?;
        // ciborium always emits definite lengths and minimal heads, so any
        // difference between the input and its re-encoding is a
        // non-deterministic encoding.
        if encode_value(&value) != payload {
            return Err(DecodeError::NonCanonical);
        }
        Self::from_value(value)
    }

    fn from_value(value: Value) -> Result<Self, DecodeError> {
        let Value::Array(items) = value else {
            return Err(DecodeError::Shape("frame is not an array"));
        };
        let [version, message_type, request_id, body]: [Value; 4] = items
            .try_into()
            .map_err(|_| DecodeError::Shape("frame array does not have 4 items"))?;
        let version = as_u64(&version).ok_or(DecodeError::Shape("version is not a uint"))?;
        if version != VERSION {
            return Err(DecodeError::UnsupportedVersion(version));
        }
        let message_type =
            as_u64(&message_type).ok_or(DecodeError::Shape("message type is not a uint"))?;
        let request_id: RequestId = match request_id {
            Value::Bytes(b) => b
                .try_into()
                .map_err(|_| DecodeError::Shape("request ID is not 16 bytes"))?,
            _ => return Err(DecodeError::Shape("request ID is not a byte string")),
        };
        let message = match message_type {
            message_type::PING | message_type::PONG => {
                let Value::Bytes(b) = body else {
                    return Err(DecodeError::Shape("body is not a byte string"));
                };
                if message_type == message_type::PING {
                    Message::Ping(b)
                } else {
                    Message::Pong(b)
                }
            }
            message_type::KEY_CREATE => match body {
                Value::Bytes(b) if b.is_empty() => Message::KeyCreate,
                _ => return Err(DecodeError::Shape("body is not an empty byte string")),
            },
            message_type::KEY_INFO => {
                let [key_id, public_key] = pair(body)?;
                Message::KeyInfo {
                    key_id: fixed(key_id)?,
                    public_key: fixed(public_key)?,
                }
            }
            message_type::KEY_INSPECT => Message::KeyInspect(fixed(body)?),
            message_type::KEY_SIGN => {
                let [key_id, message] = pair(body)?;
                let Value::Bytes(message) = message else {
                    return Err(DecodeError::Shape("message is not a byte string"));
                };
                Message::KeySign {
                    key_id: fixed(key_id)?,
                    message,
                }
            }
            message_type::SIGNATURE => Message::Signature(fixed(body)?),
            message_type::ERROR => {
                let code = as_u64(&body)
                    .and_then(ErrorCode::from_u64)
                    .ok_or(DecodeError::Shape("body is not a known error code"))?;
                Message::Error(code)
            }
            other => return Err(DecodeError::UnknownMessageType(other)),
        };
        Ok(Frame {
            request_id,
            message,
        })
    }
}

fn pair(value: Value) -> Result<[Value; 2], DecodeError> {
    let Value::Array(items) = value else {
        return Err(DecodeError::Shape("body is not an array"));
    };
    items
        .try_into()
        .map_err(|_| DecodeError::Shape("body array does not have 2 items"))
}

fn fixed<const N: usize>(value: Value) -> Result<[u8; N], DecodeError> {
    match value {
        Value::Bytes(b) => b
            .try_into()
            .map_err(|_| DecodeError::Shape("byte string has the wrong length")),
        _ => Err(DecodeError::Shape("item is not a byte string")),
    }
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(i) => u64::try_from(*i).ok(),
        _ => None,
    }
}

fn encode_value(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::ser::into_writer(value, &mut out).expect("writing CBOR to a Vec cannot fail");
    out
}

/// Enforces the protocol's limits on a decoded value. `depth` is the nesting
/// level of `value`, counting the outermost array as 1.
fn check_value(value: &Value, depth: usize) -> Result<(), DecodeError> {
    match value {
        Value::Integer(_) | Value::Bool(_) | Value::Null => Ok(()),
        Value::Bytes(b) if b.len() > MAX_STRING_LEN => Err(DecodeError::StringTooLong),
        Value::Text(s) if s.len() > MAX_STRING_LEN => Err(DecodeError::StringTooLong),
        Value::Bytes(_) | Value::Text(_) => Ok(()),
        Value::Float(_) => Err(DecodeError::Float),
        Value::Tag(..) => Err(DecodeError::Tag),
        Value::Array(items) => {
            if depth > MAX_DEPTH {
                return Err(DecodeError::TooDeep);
            }
            items.iter().try_for_each(|v| check_value(v, depth + 1))
        }
        Value::Map(entries) => {
            if depth > MAX_DEPTH {
                return Err(DecodeError::TooDeep);
            }
            // Deterministic CBOR orders keys by their encoded bytes.
            let mut previous: Option<Vec<u8>> = None;
            for (k, v) in entries {
                check_value(k, depth + 1)?;
                check_value(v, depth + 1)?;
                let key = encode_value(k);
                if let Some(prev) = &previous {
                    match prev.cmp(&key) {
                        std::cmp::Ordering::Equal => return Err(DecodeError::DuplicateKey),
                        std::cmp::Ordering::Greater => return Err(DecodeError::NonCanonical),
                        std::cmp::Ordering::Less => {}
                    }
                }
                previous = Some(key);
            }
            Ok(())
        }
        // `Value` is non-exhaustive. Anything new is outside the protocol.
        _ => Err(DecodeError::Shape("unsupported CBOR item")),
    }
}

/// Error from the blocking frame reader.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    Decode(DecodeError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Decode(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Writes one frame to a blocking stream.
pub fn write_frame<W: Write>(writer: &mut W, frame: &Frame) -> io::Result<()> {
    writer.write_all(&frame.encode())?;
    writer.flush()
}

/// Reads one frame from a blocking stream. The caller sets any read timeout.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Frame, ReadError> {
    let mut prefix = [0u8; LENGTH_PREFIX_LEN];
    reader.read_exact(&mut prefix).map_err(ReadError::Io)?;
    let len = check_length(prefix).map_err(ReadError::Decode)?;
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).map_err(ReadError::Io)?;
    Frame::decode_payload(&payload).map_err(ReadError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rid() -> RequestId {
        std::array::from_fn(|i| i as u8)
    }

    fn payload(value: &Value) -> Vec<u8> {
        encode_value(value)
    }

    fn frame_value(version: u64, ty: u64, body: Value) -> Value {
        Value::Array(vec![
            Value::Integer(version.into()),
            Value::Integer(ty.into()),
            Value::Bytes(rid().to_vec()),
            body,
        ])
    }

    #[test]
    fn key_messages_round_trip_and_reject_wrong_lengths() {
        let messages = [
            Message::KeyCreate,
            Message::KeyInfo {
                key_id: [1; KEY_ID_LEN],
                public_key: [2; PUBLIC_KEY_LEN],
            },
            Message::KeyInspect([3; KEY_ID_LEN]),
            Message::KeySign {
                key_id: [4; KEY_ID_LEN],
                message: b"challenge".to_vec(),
            },
            Message::Signature([5; SIGNATURE_LEN]),
            Message::Error(ErrorCode::UnknownKey),
        ];
        for message in messages {
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        let short_id = frame_value(1, message_type::KEY_INSPECT, Value::Bytes(vec![0; 15]));
        assert!(matches!(
            Frame::decode_payload(&payload(&short_id)),
            Err(DecodeError::Shape(_))
        ));
        let full_create = frame_value(1, message_type::KEY_CREATE, Value::Bytes(vec![0]));
        assert!(matches!(
            Frame::decode_payload(&payload(&full_create)),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn golden_ping_encoding() {
        let frame = Frame {
            request_id: rid(),
            message: Message::Ping(vec![0x01]),
        };
        let mut expected = vec![0x00, 0x00, 0x00, 0x16, 0x84, 0x01, 0x01, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x41, 0x01]);
        assert_eq!(frame.encode(), expected);
        assert_eq!(Frame::decode_payload(&expected[4..]), Ok(frame));
    }

    #[test]
    fn every_message_round_trips() {
        for message in [
            Message::Ping(b"hello".to_vec()),
            Message::Pong(vec![]),
            Message::Error(ErrorCode::Unauthorized),
            Message::Error(ErrorCode::Deadline),
        ] {
            let frame = Frame {
                request_id: rid(),
                message,
            };
            let bytes = frame.encode();
            let mut reader = &bytes[..];
            assert_eq!(read_frame(&mut reader).unwrap(), frame);
            assert!(reader.is_empty());
        }
    }

    #[test]
    fn length_bounds() {
        assert_eq!(check_length([0, 0, 0, 0]), Err(DecodeError::Length(0)));
        assert_eq!(check_length([0, 0, 0, 1]), Ok(1));
        assert_eq!(
            check_length((MAX_PAYLOAD_LEN as u32).to_be_bytes()),
            Ok(MAX_PAYLOAD_LEN)
        );
        let over = MAX_PAYLOAD_LEN as u32 + 1;
        assert_eq!(
            check_length(over.to_be_bytes()),
            Err(DecodeError::Length(over))
        );
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut p = payload(&frame_value(1, 1, Value::Bytes(vec![])));
        p.push(0x00);
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::TrailingBytes));
    }

    #[test]
    fn rejects_non_minimal_integer() {
        let mut p = payload(&frame_value(1, 1, Value::Bytes(vec![])));
        // Version 1 as a one-byte-argument head (0x18 0x01) instead of 0x01.
        p.splice(1..2, [0x18, 0x01]);
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::NonCanonical));
    }

    #[test]
    fn rejects_indefinite_length() {
        let mut p = payload(&frame_value(1, 1, Value::Bytes(vec![])));
        // Replace array(4) with an indefinite array and add the break byte.
        p[0] = 0x9f;
        p.push(0xff);
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::NonCanonical));
    }

    #[test]
    fn rejects_float_and_tag() {
        let p = payload(&frame_value(1, 1, Value::Float(1.5)));
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::Float));
        let p = payload(&frame_value(
            1,
            1,
            Value::Tag(24, Box::new(Value::Bytes(vec![]))),
        ));
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::Tag));
    }

    #[test]
    fn depth_limit_is_exact() {
        // The frame array is depth 1, so a body nested `n` arrays deep reaches
        // depth n + 1.
        let nest =
            |n: usize| (0..n).fold(Value::Bytes(vec![]), |inner, _| Value::Array(vec![inner]));
        let at_limit = payload(&frame_value(1, 1, nest(MAX_DEPTH - 1)));
        assert_eq!(
            Frame::decode_payload(&at_limit),
            Err(DecodeError::Shape("body is not a byte string"))
        );
        let over = payload(&frame_value(1, 1, nest(MAX_DEPTH)));
        assert_eq!(Frame::decode_payload(&over), Err(DecodeError::TooDeep));
        // Far deeper than the decoder's own guard still fails cleanly.
        let mut deep = vec![0x81; 100_000];
        deep.push(0x00);
        assert_eq!(Frame::decode_payload(&deep), Err(DecodeError::TooDeep));
    }

    #[test]
    fn string_limit_is_exact() {
        let at_limit = payload(&frame_value(1, 1, Value::Bytes(vec![7; MAX_STRING_LEN])));
        assert!(matches!(
            Frame::decode_payload(&at_limit),
            Ok(Frame {
                message: Message::Ping(_),
                ..
            })
        ));
        let over = payload(&frame_value(
            1,
            1,
            Value::Text("a".repeat(MAX_STRING_LEN + 1)),
        ));
        assert_eq!(
            Frame::decode_payload(&over),
            Err(DecodeError::StringTooLong)
        );
    }

    #[test]
    fn rejects_duplicate_and_unsorted_map_keys() {
        let map = |keys: &[u64]| {
            Value::Map(
                keys.iter()
                    .map(|k| (Value::Integer((*k).into()), Value::Null))
                    .collect(),
            )
        };
        let dup = payload(&frame_value(1, 1, map(&[1, 1])));
        assert_eq!(Frame::decode_payload(&dup), Err(DecodeError::DuplicateKey));
        let unsorted = payload(&frame_value(1, 1, map(&[2, 1])));
        assert_eq!(
            Frame::decode_payload(&unsorted),
            Err(DecodeError::NonCanonical)
        );
    }

    #[test]
    fn rejects_unknown_version_and_type() {
        let p = payload(&frame_value(2, 1, Value::Bytes(vec![])));
        let err = Frame::decode_payload(&p).unwrap_err();
        assert_eq!(err, DecodeError::UnsupportedVersion(2));
        assert_eq!(err.code(), ErrorCode::UnsupportedVersion);
        let p = payload(&frame_value(1, 99, Value::Bytes(vec![])));
        let err = Frame::decode_payload(&p).unwrap_err();
        assert_eq!(err, DecodeError::UnknownMessageType(99));
        assert_eq!(err.code(), ErrorCode::UnknownMessageType);
    }

    #[test]
    fn rejects_bad_shapes() {
        let short = Value::Array(vec![Value::Integer(1.into()), Value::Integer(1.into())]);
        assert!(matches!(
            Frame::decode_payload(&payload(&short)),
            Err(DecodeError::Shape(_))
        ));
        let mut bad_rid = frame_value(1, 1, Value::Bytes(vec![]));
        if let Value::Array(items) = &mut bad_rid {
            items[2] = Value::Bytes(vec![0; 15]);
        }
        assert!(matches!(
            Frame::decode_payload(&payload(&bad_rid)),
            Err(DecodeError::Shape(_))
        ));
        let bad_error = payload(&frame_value(
            1,
            message_type::ERROR,
            Value::Integer(999.into()),
        ));
        assert!(matches!(
            Frame::decode_payload(&bad_error),
            Err(DecodeError::Shape(_))
        ));
        assert!(matches!(
            Frame::decode_payload(&[0xff]),
            Err(DecodeError::Cbor(_))
        ));
    }
}
