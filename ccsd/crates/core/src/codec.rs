//! Deterministic CBOR helpers for policy, journal and audit bytes.
//!
//! Every structure is a definite-length CBOR array of integers, byte strings
//! and text strings, with no maps, tags or floats. Decoding re-encodes the
//! parsed value and requires byte equality with the input, so non-minimal
//! integers, indefinite lengths, trailing bytes and any other alternate
//! encoding of the same value are refused. Every input is size-bounded before
//! it is parsed.

use ciborium::Value;

/// Why bytes were refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecError {
    /// Longer than the caller's bound.
    TooLarge,
    /// Not well-formed CBOR.
    Malformed,
    /// Well-formed, but not the single canonical encoding of its value.
    NonCanonical,
    /// The value does not have the expected shape.
    Shape,
}

pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::into_writer(value, &mut out).expect("writing to a Vec cannot fail");
    out
}

/// Parses `bytes` as one canonical CBOR value of at most `max` bytes.
pub fn decode_canonical(bytes: &[u8], max: usize) -> Result<Value, CodecError> {
    if bytes.len() > max {
        return Err(CodecError::TooLarge);
    }
    let value: Value = ciborium::from_reader(bytes).map_err(|_| CodecError::Malformed)?;
    if encode(&value) != bytes {
        return Err(CodecError::NonCanonical);
    }
    Ok(value)
}

pub fn uint(v: u64) -> Value {
    Value::Integer(v.into())
}

pub fn bytes(v: &[u8]) -> Value {
    Value::Bytes(v.to_vec())
}

pub fn text(v: &str) -> Value {
    Value::Text(v.to_string())
}

pub fn array(v: Vec<Value>) -> Value {
    Value::Array(v)
}

/// A cursor over the elements of one array value.
pub struct Fields<'a> {
    items: std::slice::Iter<'a, Value>,
}

impl<'a> Fields<'a> {
    pub fn new(value: &'a Value) -> Result<Self, CodecError> {
        match value {
            Value::Array(items) => Ok(Self {
                items: items.iter(),
            }),
            _ => Err(CodecError::Shape),
        }
    }

    fn next(&mut self) -> Result<&'a Value, CodecError> {
        self.items.next().ok_or(CodecError::Shape)
    }

    /// The next element without consuming it.
    pub fn peek(&self) -> Option<&'a Value> {
        self.items.clone().next()
    }

    /// Consumes and returns the next element.
    pub fn next_value(&mut self) -> Result<&'a Value, CodecError> {
        self.next()
    }

    pub fn u64(&mut self) -> Result<u64, CodecError> {
        match self.next()? {
            Value::Integer(i) => u64::try_from(*i).map_err(|_| CodecError::Shape),
            _ => Err(CodecError::Shape),
        }
    }

    pub fn u32(&mut self) -> Result<u32, CodecError> {
        u32::try_from(self.u64()?).map_err(|_| CodecError::Shape)
    }

    pub fn u8(&mut self) -> Result<u8, CodecError> {
        u8::try_from(self.u64()?).map_err(|_| CodecError::Shape)
    }

    pub fn fixed<const N: usize>(&mut self) -> Result<[u8; N], CodecError> {
        match self.next()? {
            Value::Bytes(b) if b.len() == N => {
                let mut out = [0u8; N];
                out.copy_from_slice(b);
                Ok(out)
            }
            _ => Err(CodecError::Shape),
        }
    }

    pub fn blob(&mut self, max: usize) -> Result<&'a [u8], CodecError> {
        match self.next()? {
            Value::Bytes(b) if b.len() <= max => Ok(b),
            _ => Err(CodecError::Shape),
        }
    }

    pub fn text(&mut self, max: usize) -> Result<&'a str, CodecError> {
        match self.next()? {
            Value::Text(t) if t.len() <= max => Ok(t),
            _ => Err(CodecError::Shape),
        }
    }

    pub fn array(&mut self, max_len: usize) -> Result<Fields<'a>, CodecError> {
        match self.next()? {
            Value::Array(items) if items.len() <= max_len => Ok(Fields {
                items: items.iter(),
            }),
            _ => Err(CodecError::Shape),
        }
    }

    /// The next element, or `None` when it is CBOR null. Anything else is
    /// handed to `read`.
    pub fn optional<T>(
        &mut self,
        read: impl FnOnce(&'a Value) -> Result<T, CodecError>,
    ) -> Result<Option<T>, CodecError> {
        match self.next()? {
            Value::Null => Ok(None),
            other => read(other).map(Some),
        }
    }

    /// The remaining elements, unread.
    pub fn into_values(self) -> Vec<&'a Value> {
        self.items.collect()
    }

    pub fn remaining(&self) -> usize {
        self.items.len()
    }

    /// Fails unless every element was consumed.
    pub fn finish(self) -> Result<(), CodecError> {
        if self.items.len() == 0 {
            Ok(())
        } else {
            Err(CodecError::Shape)
        }
    }
}

pub fn value_u64(v: &Value) -> Result<u64, CodecError> {
    match v {
        Value::Integer(i) => u64::try_from(*i).map_err(|_| CodecError::Shape),
        _ => Err(CodecError::Shape),
    }
}

pub fn value_text(v: &Value, max: usize) -> Result<&str, CodecError> {
    match v {
        Value::Text(t) if t.len() <= max => Ok(t),
        _ => Err(CodecError::Shape),
    }
}
