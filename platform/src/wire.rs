//! The API-to-worker protocol, over melt-quic.
//!
//! Both directions carry a text header block, a blank line, then the raw body, so Git packs
//! stream without being held in memory.
//!
//! - `repo.create` request body: `owner\nname`. Status 201, 400, 409, or 500.
//! - `pairing.register` request body: a base64url P-256 public key. `pairing.lookup` request body: an address.
//!   Both answer `address\nexpires_at`: 201 newly registered, 200 live, 410 expired, 404 unknown, 400 bad
//!   input, 500 store failure. A refusal may carry an empty body.
//! - `refs.list` request body: `principal\nowner\nname`. `refs.protect` adds a fourth line, the ref to protect.
//!   Both answer the default branch, then each named protected ref, one per line (`worker.rs`, `refs_op`).
//! - `git.backend` request: `METHOD<tab>PATH<tab>QUERY<tab>CONTENT_TYPE<tab>CONTENT_LENGTH`, a blank
//!   line, then the request body. PATH is `/owner/repo.git/...`. The response status is the Git backend's, then `name: value` header lines,
//!   a blank line, and the response body.

use bytes::{Bytes, BytesMut};
use melt_quic::RecvStream;

pub const MAX_HEAD: usize = 16 * 1024;

/// Read until the blank line that ends a header block. Returns the block (without the blank line)
/// and any body bytes that arrived with it.
pub async fn read_head(recv: &mut RecvStream) -> Result<(String, Bytes), &'static str> {
    let mut buf = BytesMut::new();
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
            let head = std::str::from_utf8(&buf[..pos]).map_err(|_| "header block is not text")?;
            let head = head.to_string();
            let rest = buf.split_off(pos + 2).freeze();
            return Ok((head, rest));
        }
        if buf.len() > MAX_HEAD {
            return Err("header block too large");
        }
        match recv.read_chunk(MAX_HEAD, true).await {
            Ok(Some(chunk)) => buf.extend_from_slice(&chunk.bytes),
            Ok(None) => return Err("stream ended inside the header block"),
            Err(_) => return Err("stream failed inside the header block"),
        }
    }
}

pub fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// A header value or name must not smuggle a line break into the block.
pub fn clean_line(value: &str) -> bool {
    !value.bytes().any(|b| b == b'\n' || b == b'\r' || b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_components_are_one_safe_path_segment() {
        for invalid in ["", ".", "..", ".hidden", "a/b", "a\\b", "a%2fb", "a b"] {
            assert!(!valid_component(invalid), "{invalid}");
        }
        assert!(valid_component("team-1"));
    }

    #[test]
    fn header_lines_cannot_carry_line_breaks() {
        assert!(clean_line("text/plain"));
        assert!(!clean_line("a\nb"));
        assert!(!clean_line("a\rb"));
    }
}
