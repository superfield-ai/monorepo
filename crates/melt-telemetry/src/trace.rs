//! W3C trace context (`traceparent`) and the database query tag. One trace id follows a request from the browser
//! header, through the API span, into the SQL text (blueprint OBS-C-003, DEPLOY-C-021).
//!
//! Only lowercase hex, non-zero ids, and a version other than `ff` are accepted. Ids that pass are safe to put in a
//! SQL comment, because they can hold nothing but hex digits.

const TRACE_LEN: usize = 32;
const SPAN_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: String,
    pub span_id: String,
    pub sampled: bool,
}

fn hex_ok(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

fn lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Random lowercase hex of `bytes` bytes, never all zero. `None` if the operating system has no randomness.
pub fn random_hex(bytes: usize) -> Option<String> {
    let mut buf = [0u8; 16];
    let buf = &mut buf[..bytes.min(16)];
    for _ in 0..4 {
        getrandom::fill(buf).ok()?;
        if buf.iter().any(|b| *b != 0) {
            return Some(buf.iter().map(|b| format!("{b:02x}")).collect());
        }
    }
    None
}

impl TraceContext {
    /// A new trace with a new root span id.
    pub fn fresh() -> Option<TraceContext> {
        Some(TraceContext {
            trace_id: random_hex(TRACE_LEN / 2)?,
            span_id: random_hex(SPAN_LEN / 2)?,
            sampled: true,
        })
    }

    /// The same trace with a new span id, for the next hop.
    pub fn child(&self) -> Option<TraceContext> {
        Some(TraceContext {
            trace_id: self.trace_id.clone(),
            span_id: random_hex(SPAN_LEN / 2)?,
            sampled: self.sampled,
        })
    }

    /// Parse a `traceparent` header value. Anything malformed is `None`, so the caller starts a new trace.
    pub fn parse(header: &str) -> Option<TraceContext> {
        let b = header.as_bytes();
        if b.len() < 55 || b[2] != b'-' || b[35] != b'-' || b[52] != b'-' {
            return None;
        }
        let (version, trace_id, span_id, flags) = (
            std::str::from_utf8(&b[0..2]).ok()?,
            std::str::from_utf8(&b[3..35]).ok()?,
            std::str::from_utf8(&b[36..52]).ok()?,
            std::str::from_utf8(&b[53..55]).ok()?,
        );
        if !lower_hex(version) || version == "ff" || !lower_hex(flags) {
            return None;
        }
        // Version 00 is exactly 55 bytes. A later version may add fields after another dash.
        if version == "00" && b.len() != 55 || b.len() > 55 && b[55] != b'-' {
            return None;
        }
        if !hex_ok(trace_id, TRACE_LEN) || !hex_ok(span_id, SPAN_LEN) {
            return None;
        }
        let flags = u8::from_str_radix(flags, 16).ok()?;
        Some(TraceContext {
            trace_id: trace_id.into(),
            span_id: span_id.into(),
            sampled: flags & 1 == 1,
        })
    }

    /// The header value to send onward or to put on a response. Always version 00.
    pub fn to_header(&self) -> String {
        format!(
            "00-{}-{}-{}",
            self.trace_id,
            self.span_id,
            if self.sampled { "01" } else { "00" }
        )
    }

    /// `sql` with a leading comment carrying this context, so a slow or failing query in the database logs can be
    /// joined to its trace. The ids are hex only, so the comment cannot be closed early.
    pub fn tag_query(&self, sql: &str) -> String {
        format!("/*traceparent='{}'*/ {sql}", self.to_header())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn a_valid_header_round_trips() {
        let c = TraceContext::parse(GOOD).unwrap();
        assert_eq!(c.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(c.span_id, "00f067aa0ba902b7");
        assert!(c.sampled);
        assert_eq!(c.to_header(), GOOD);
        let off = TraceContext::parse(&GOOD.replace("-01", "-00")).unwrap();
        assert!(!off.sampled);
        assert!(off.to_header().ends_with("-00"));
    }

    #[test]
    fn malformed_headers_are_refused() {
        let zero_trace = "00-00000000000000000000000000000000-00f067aa0ba902b7-01";
        let zero_span = "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01";
        let upper = "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01";
        let version_ff = "ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let extra_v0 = format!("{GOOD}-extra");
        let short = &GOOD[..54];
        let bad_flags = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0g";
        let injected = "00-4bf92f3577b34da6a3ce929d0e0e47');DROP-00f067aa0ba902b7-01";
        let glued = "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01x";
        let upper_version = GOOD.replacen("00-", "0A-", 1);
        let odd_version = GOOD.replacen("00-", "zz-", 1);
        let split_multibyte = format!("{}aé", &GOOD[..53]);
        for bad in [
            &split_multibyte,
            &upper_version,
            &odd_version,
            zero_trace,
            zero_span,
            upper,
            version_ff,
            &extra_v0,
            short,
            bad_flags,
            injected,
            glued,
            "",
            "garbage",
        ] {
            assert_eq!(TraceContext::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_later_version_may_carry_extra_fields_after_a_dash() {
        let v = GOOD.replacen("00-", "01-", 1);
        assert!(TraceContext::parse(&v).is_some(), "the exact 55 byte form");
        assert!(TraceContext::parse(&format!("{v}-future")).is_some());
    }

    #[test]
    fn fresh_and_child_contexts_are_valid_and_keep_the_trace() {
        let a = TraceContext::fresh().unwrap();
        assert!(TraceContext::parse(&a.to_header()).is_some());
        let b = a.child().unwrap();
        assert_eq!(a.trace_id, b.trace_id);
        assert_ne!(a.span_id, b.span_id);
        assert_ne!(a.trace_id, TraceContext::fresh().unwrap().trace_id);
    }

    #[test]
    fn the_query_tag_is_a_closed_comment_before_the_sql() {
        let c = TraceContext::parse(GOOD).unwrap();
        let q = c.tag_query("SELECT 1");
        assert_eq!(
            q,
            "/*traceparent='00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01'*/ SELECT 1"
        );
        assert_eq!(q.matches("*/").count(), 1);
    }
}
