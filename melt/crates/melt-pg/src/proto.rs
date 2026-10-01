//! Postgres frontend/backend protocol v3 framing. Only the messages melt uses.

use std::io::{self, Read, Write};

pub const PROTOCOL_VERSION: i32 = 196_608;
/// Refuse backend messages larger than this. Guards against a hostile or corrupt length.
pub const MAX_MESSAGE: usize = 256 * 1024 * 1024;

/// One backend message: type byte and payload with the length prefix removed.
#[derive(Debug, PartialEq, Eq)]
pub struct Message {
    pub tag: u8,
    pub body: Vec<u8>,
}

pub fn read_message(r: &mut impl Read) -> io::Result<Message> {
    let mut head = [0u8; 5];
    r.read_exact(&mut head)?;
    let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]);
    if len < 4 || len as usize - 4 > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad message length",
        ));
    }
    let mut body = vec![0u8; len as usize - 4];
    r.read_exact(&mut body)?;
    Ok(Message { tag: head[0], body })
}

/// Builds one frontend message.
pub struct Builder {
    tag: Option<u8>,
    buf: Vec<u8>,
}

impl Builder {
    pub fn new(tag: u8) -> Builder {
        Builder {
            tag: Some(tag),
            buf: Vec::new(),
        }
    }

    /// The startup message has no type byte.
    pub fn untagged() -> Builder {
        Builder {
            tag: None,
            buf: Vec::new(),
        }
    }

    pub fn i16(mut self, v: i16) -> Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn i32(mut self, v: i32) -> Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn byte(mut self, v: u8) -> Self {
        self.buf.push(v);
        self
    }

    pub fn bytes(mut self, v: &[u8]) -> Self {
        self.buf.extend_from_slice(v);
        self
    }

    /// A NUL-terminated string. Panics on an interior NUL, which would corrupt framing.
    pub fn cstr(mut self, s: &str) -> Self {
        assert!(
            !s.as_bytes().contains(&0),
            "interior NUL in protocol string"
        );
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
        self
    }

    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.buf.len() + 5);
        if let Some(t) = self.tag {
            out.push(t);
        }
        out.extend_from_slice(&((self.buf.len() as i32) + 4).to_be_bytes());
        out.extend_from_slice(&self.buf);
        out
    }
}

pub fn write_all(w: &mut impl Write, msg: &[u8]) -> io::Result<()> {
    w.write_all(msg)
}

pub fn startup(user: &str, database: &str) -> Vec<u8> {
    Builder::untagged()
        .i32(PROTOCOL_VERSION)
        .cstr("user")
        .cstr(user)
        .cstr("database")
        .cstr(database)
        .cstr("client_encoding")
        .cstr("UTF8")
        .byte(0)
        .finish()
}

pub fn query(sql: &str) -> Vec<u8> {
    Builder::new(b'Q').cstr(sql).finish()
}

pub fn terminate() -> Vec<u8> {
    Builder::new(b'X').finish()
}

pub fn sasl_initial(mechanism: &str, data: &[u8]) -> Vec<u8> {
    Builder::new(b'p')
        .cstr(mechanism)
        .i32(data.len() as i32)
        .bytes(data)
        .finish()
}

pub fn sasl_response(data: &[u8]) -> Vec<u8> {
    Builder::new(b'p').bytes(data).finish()
}

/// Extended-query batch for one statement: Parse, Bind (all text), Describe portal, Execute, Sync.
pub fn extended(sql: &str, params: &[Option<&str>]) -> Vec<u8> {
    let mut out = Builder::new(b'P').cstr("").cstr(sql).i16(0).finish();
    let mut bind = Builder::new(b'B')
        .cstr("")
        .cstr("")
        .i16(0)
        .i16(params.len() as i16);
    for p in params {
        bind = match p {
            None => bind.i32(-1),
            Some(v) => bind.i32(v.len() as i32).bytes(v.as_bytes()),
        };
    }
    out.extend(bind.i16(0).finish());
    out.extend(Builder::new(b'D').byte(b'P').cstr("").finish());
    out.extend(Builder::new(b'E').cstr("").i32(0).finish());
    out.extend(Builder::new(b'S').finish());
    out
}

/// A cursor over a message body.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Reader { buf, pos: 0 }
    }

    pub fn remaining(&self) -> &'a [u8] {
        &self.buf[self.pos..]
    }

    pub fn u8(&mut self) -> Option<u8> {
        let v = *self.buf.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }

    pub fn i16(&mut self) -> Option<i16> {
        let b = self.take(2)?;
        Some(i16::from_be_bytes([b[0], b[1]]))
    }

    pub fn i32(&mut self) -> Option<i32> {
        let b = self.take(4)?;
        Some(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    pub fn cstr(&mut self) -> Option<&'a str> {
        let rest = self.remaining();
        let end = rest.iter().position(|&b| b == 0)?;
        self.pos += end + 1;
        std::str::from_utf8(&rest[..end]).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_layout() {
        let m = startup("u", "d");
        let len = i32::from_be_bytes([m[0], m[1], m[2], m[3]]) as usize;
        assert_eq!(len, m.len());
        assert_eq!(&m[4..8], &PROTOCOL_VERSION.to_be_bytes());
        assert_eq!(&m[8..], b"user\0u\0database\0d\0client_encoding\0UTF8\0\0");
    }

    #[test]
    fn query_frames_and_reads_back() {
        let m = query("select 1");
        let got = read_message(&mut &m[..]).unwrap();
        assert_eq!(
            got,
            Message {
                tag: b'Q',
                body: b"select 1\0".to_vec()
            }
        );
    }

    #[test]
    fn rejects_short_and_huge_lengths() {
        assert!(read_message(&mut &[b'Z', 0, 0, 0, 3][..]).is_err());
        let mut huge = vec![b'D'];
        huge.extend(i32::MAX.to_be_bytes());
        assert!(read_message(&mut &huge[..]).is_err());
    }

    #[test]
    fn bind_encodes_null_and_values() {
        let m = extended("select $1, $2", &[Some("ab"), None]);
        // Find the Bind message tag 'B' after the Parse message.
        let parse_len = i32::from_be_bytes([m[1], m[2], m[3], m[4]]) as usize + 1;
        let bind = &m[parse_len..];
        assert_eq!(bind[0], b'B');
        let body = &bind[5..];
        let mut r = Reader::new(body);
        assert_eq!(r.cstr(), Some(""));
        assert_eq!(r.cstr(), Some(""));
        assert_eq!(r.i16(), Some(0));
        assert_eq!(r.i16(), Some(2));
        assert_eq!(r.i32(), Some(2));
        assert_eq!(r.take(2), Some(&b"ab"[..]));
        assert_eq!(r.i32(), Some(-1));
        assert_eq!(r.i16(), Some(0));
    }

    #[test]
    fn reader_stops_at_end() {
        let mut r = Reader::new(&[0, 1]);
        assert_eq!(r.i16(), Some(1));
        assert_eq!(r.u8(), None);
        assert_eq!(r.cstr(), None);
    }

    #[test]
    #[should_panic(expected = "interior NUL")]
    fn interior_nul_is_refused() {
        let _ = query("select\0 1");
    }
}
