use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{Error, Result};

// SCOUT(melt-protocol-dead-surface-removal) REMOVE: the frame version byte repeats the ALPN `melt-quic/1`; a peer
// on another version cannot connect at all. Delete it from the four head functions below, or record why it stays.
const VERSION: u8 = 1;
const TRACEPARENT_LEN: usize = 55;
pub const MAX_OP_LEN: usize = 256;

/// W3C Trace Context carried on every stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    pub span_id: String,
    pub sampled: bool,
}

fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn all_zero(s: &str) -> bool {
    s.bytes().all(|b| b == b'0')
}

impl TraceContext {
    /// A new trace with a fresh trace id and span id.
    pub fn new_root() -> TraceContext {
        TraceContext {
            trace_id: uuid::Uuid::new_v4().simple().to_string(),
            span_id: new_span_id(),
            sampled: true,
        }
    }

    /// The same trace with a fresh span id, for a call made while handling this one.
    pub fn child(&self) -> TraceContext {
        TraceContext {
            span_id: new_span_id(),
            ..self.clone()
        }
    }

    // SCOUT(melt-protocol-dead-surface-removal) EDIT: melt-http's `parse_traceparent` (middleware.rs) is a second,
    // looser parser, and melt-inference's `parent_from_traceparent` (span.rs) is a third; melt-queue's
    // `valid_traceparent` already calls this one. Make this the one parser, or record why each copy stays.
    pub fn parse(s: &str) -> Option<TraceContext> {
        if s.len() != TRACEPARENT_LEN {
            return None;
        }
        let mut it = s.split('-');
        let (ver, trace, span, flags) = (it.next()?, it.next()?, it.next()?, it.next()?);
        if it.next().is_some()
            || ver != "00"
            || trace.len() != 32
            || span.len() != 16
            || flags.len() != 2
            || !is_hex(trace)
            || !is_hex(span)
            || !is_hex(flags)
            || all_zero(trace)
            || all_zero(span)
        {
            return None;
        }
        Some(TraceContext {
            trace_id: trace.to_string(),
            span_id: span.to_string(),
            sampled: u8::from_str_radix(flags, 16).ok()? & 1 == 1,
        })
    }

    pub fn traceparent(&self) -> String {
        format!(
            "00-{}-{}-{}",
            self.trace_id,
            self.span_id,
            if self.sampled { "01" } else { "00" }
        )
    }
}

fn new_span_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// The first frame of a request stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
    pub trace: TraceContext,
    /// What the caller wants done, such as `git.upload-pack`. Printable ASCII, no spaces.
    pub op: String,
}

fn valid_op(op: &str) -> bool {
    !op.is_empty() && op.len() <= MAX_OP_LEN && op.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) async fn write_request_head<W: AsyncWrite + Unpin>(
    w: &mut W,
    head: &RequestHead,
) -> Result<()> {
    if !valid_op(&head.op) {
        return Err(Error::Protocol("invalid operation name"));
    }
    // SCOUT(melt-protocol-dead-surface-removal) REMOVE: the leading version byte (and the `1 +` in the capacity) if
    // the frame version byte is deleted.
    let mut buf = Vec::with_capacity(1 + TRACEPARENT_LEN + 2 + head.op.len());
    buf.push(VERSION);
    buf.extend_from_slice(head.trace.traceparent().as_bytes());
    buf.extend_from_slice(&(head.op.len() as u16).to_be_bytes());
    buf.extend_from_slice(head.op.as_bytes());
    w.write_all(&buf)
        .await
        .map_err(|e| Error::Closed(e.to_string()))
}

pub(crate) async fn read_request_head<R: AsyncRead + Unpin>(r: &mut R) -> Result<RequestHead> {
    let mut fixed = [0u8; 1 + TRACEPARENT_LEN + 2];
    r.read_exact(&mut fixed)
        .await
        .map_err(|_| Error::Protocol("short request header"))?;
    // SCOUT(melt-protocol-dead-surface-removal) REMOVE: this version check (and the `1 +` offsets in `fixed`) if the
    // frame version byte is deleted.
    if fixed[0] != VERSION {
        return Err(Error::Protocol("unknown frame version"));
    }
    let tp = std::str::from_utf8(&fixed[1..1 + TRACEPARENT_LEN])
        .map_err(|_| Error::Protocol("trace context is not text"))?;
    let trace = TraceContext::parse(tp).ok_or(Error::Protocol("invalid trace context"))?;
    let op_len =
        u16::from_be_bytes([fixed[1 + TRACEPARENT_LEN], fixed[2 + TRACEPARENT_LEN]]) as usize;
    if op_len == 0 || op_len > MAX_OP_LEN {
        return Err(Error::Protocol("invalid operation length"));
    }
    let mut op = vec![0u8; op_len];
    r.read_exact(&mut op)
        .await
        .map_err(|_| Error::Protocol("short operation name"))?;
    let op = String::from_utf8(op).map_err(|_| Error::Protocol("operation is not text"))?;
    if !valid_op(&op) {
        return Err(Error::Protocol("invalid operation name"));
    }
    Ok(RequestHead { trace, op })
}

pub(crate) async fn write_response_head<W: AsyncWrite + Unpin>(
    w: &mut W,
    status: u16,
) -> Result<()> {
    // SCOUT(melt-protocol-dead-surface-removal) REMOVE: the leading `VERSION` byte if the frame version byte is
    // deleted; the response head is then the two status bytes.
    let mut buf = [VERSION, 0, 0];
    buf[1..].copy_from_slice(&status.to_be_bytes());
    w.write_all(&buf)
        .await
        .map_err(|e| Error::Closed(e.to_string()))
}

pub(crate) async fn read_response_head<R: AsyncRead + Unpin>(r: &mut R) -> Result<u16> {
    // SCOUT(melt-protocol-dead-surface-removal) EDIT: if the frame version byte is deleted, this buffer is two bytes and the
    // `u16::from_be_bytes([buf[1], buf[2]])` indexes below become `[buf[0], buf[1]]`.
    let mut buf = [0u8; 3];
    r.read_exact(&mut buf)
        .await
        .map_err(|e| Error::Closed(e.to_string()))?;
    // SCOUT(melt-protocol-dead-surface-removal) REMOVE: this version check if the frame version byte is deleted.
    if buf[0] != VERSION {
        return Err(Error::Protocol("unknown frame version"));
    }
    Ok(u16::from_be_bytes([buf[1], buf[2]]))
}

/// Read to the end of the stream, refusing more than `max` bytes.
pub(crate) async fn read_limited<R: AsyncRead + Unpin>(r: &mut R, max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut limited = r.take(max as u64 + 1);
    limited
        .read_to_end(&mut out)
        .await
        .map_err(|e| Error::Closed(e.to_string()))?;
    if out.len() > max {
        return Err(Error::BodyTooLarge);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TP: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn traceparent_round_trips() {
        let t = TraceContext::parse(TP).unwrap();
        assert_eq!(t.traceparent(), TP);
        assert!(t.sampled);
        let child = t.child();
        assert_eq!(child.trace_id, t.trace_id);
        assert_ne!(child.span_id, t.span_id);
        assert!(TraceContext::parse(&TraceContext::new_root().traceparent()).is_some());
    }

    #[test]
    fn invalid_traceparents_are_refused() {
        for bad in [
            "",
            "garbage",
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0z",
        ] {
            assert!(TraceContext::parse(bad).is_none(), "{bad}");
        }
    }

    async fn read(bytes: Vec<u8>) -> Result<RequestHead> {
        let mut cursor = std::io::Cursor::new(bytes);
        read_request_head(&mut cursor).await
    }

    // SCOUT(melt-protocol-dead-surface-removal) TEST: drop the `version` argument and the leading `vec![version]`
    // byte from this helper if the frame version byte is deleted, and update every `head(1, ..)` call.
    fn head(version: u8, tp: &str, op: &[u8]) -> Vec<u8> {
        let mut v = vec![version];
        v.extend_from_slice(tp.as_bytes());
        v.extend_from_slice(&(op.len() as u16).to_be_bytes());
        v.extend_from_slice(op);
        v
    }

    // SCOUT(melt-protocol-dead-surface-removal) TEST: the `head(2, ..)` "unknown version" assertion below goes with
    // the frame version byte; drop it if the byte is deleted.
    #[tokio::test]
    async fn request_head_parses_and_rejects_malformed_input() {
        let ok = read(head(1, TP, b"git.upload-pack")).await.unwrap();
        assert_eq!(ok.op, "git.upload-pack");
        assert_eq!(ok.trace.traceparent(), TP);
        assert!(read(head(2, TP, b"x")).await.is_err(), "unknown version");
        assert!(read(head(1, "00-short", b"x")).await.is_err());
        let no_trace = head(1, &"0".repeat(55), b"x");
        assert!(read(no_trace).await.is_err(), "no trace context");
        assert!(read(head(1, TP, b"")).await.is_err(), "empty op");
        assert!(
            read(head(1, TP, b"has space")).await.is_err(),
            "op with a space"
        );
        assert!(read(head(1, TP, &vec![b'a'; MAX_OP_LEN + 1]))
            .await
            .is_err());
        assert!(read(vec![1, 2, 3]).await.is_err(), "short header");
    }

    #[tokio::test]
    async fn written_head_reads_back() {
        let h = RequestHead {
            trace: TraceContext::new_root(),
            op: "ping".into(),
        };
        let mut buf = Vec::new();
        write_request_head(&mut buf, &h).await.unwrap();
        assert_eq!(read(buf).await.unwrap(), h);
        let bad = RequestHead {
            op: "no good".into(),
            ..h
        };
        assert!(write_request_head(&mut Vec::new(), &bad).await.is_err());
    }

    #[tokio::test]
    async fn bodies_over_the_limit_are_refused() {
        let mut ok = std::io::Cursor::new(vec![0u8; 10]);
        assert_eq!(read_limited(&mut ok, 10).await.unwrap().len(), 10);
        let mut over = std::io::Cursor::new(vec![0u8; 11]);
        assert!(matches!(
            read_limited(&mut over, 10).await,
            Err(Error::BodyTooLarge)
        ));
    }
}
