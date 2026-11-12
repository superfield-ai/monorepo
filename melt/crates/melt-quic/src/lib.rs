//! Internal transport between Superfield services: QUIC over `quinn` with `rustls`.
//!
//! Melt writes no QUIC and no TLS. This crate configures them and adds the frames:
//!
//! - Every connection uses mutual TLS. Both sides present a certificate, and each trusts only
//!   the one authority it was given. A peer without a certificate from that authority is refused.
//! - Every call is one bidirectional stream. The request opens with a header frame that carries
//!   a W3C trace context and an operation name, then the request body until the stream ends.
//!   The response opens with a status frame, then the response body. Bodies stream, so a large
//!   payload such as a Git pack never has to fit in memory.
//! - A stream without a valid trace context is reset.
//! - A blocking server holds an ordinary call's body in memory up to [`DEFAULT_MAX_BODY`]. An operation the
//!   server names as streamed is never buffered: its handler reads the body in chunks of at most
//!   [`STREAM_CHUNK`] bytes through [`BodyStream`], and a blocking client sends one with
//!   [`BlockingClient::call_streaming`]. An operation the server names as reply-streamed is the reverse: its
//!   handler writes the response through [`ReplyStream`], and a blocking client reads it with
//!   [`BlockingClient::call_reading`]. A response abandoned midway is reset, never ended as if whole.
//! - Each handshake runs in a task of its own and must finish within [`HANDSHAKE_TIMEOUT`], so a peer that
//!   stalls its handshake delays no other connection.
//! - A blocking server checks each call's peer with [`Routes::admit`] before it reads any of the call's body.
//!   A refused call gets the check's reply, and its body is never read. What a peer the check refuses can hold
//!   in the server is bounded per connection: at most [`CONNECTION_RECEIVE_WINDOW`] bytes of unread stream data,
//!   which QUIC flow control enforces, plus one request head (at most `58 +` [`MAX_OP_LEN`] bytes) on each of
//!   at most [`MAX_STREAMS`] open streams.
//!
//! Frame layout (all integers big-endian):
//!
//! ```text
//! request  = version:u8 (1) | traceparent:55 bytes ASCII | op_len:u16 | op | body...
//! response = version:u8 (1) | status:u16 | body...
//! ```

pub mod blocking;
mod client;
mod frame;
mod identity;
mod peer;
mod server;

use std::fmt;

pub use blocking::{
    BlockingClient, BlockingReply, BlockingServer, BodyStream, ReplyReader, ReplyStream, Routes,
};
pub use client::{read_status, Client, Connection, OutCall, Reply};
pub use frame::{RequestHead, TraceContext, MAX_OP_LEN};
pub use identity::{Identity, Trust};
pub use peer::Peer;
pub use quinn::{RecvStream, SendStream};
pub use server::{
    Call, Responder, ResponseWriter, Server, ServerConnection, CONNECTION_RECEIVE_WINDOW,
    HANDSHAKE_TIMEOUT, MAX_STREAMS,
};

// SCOUT(melt-protocol-dead-surface-removal) DOC: the ALPN already fixes the protocol version, so the frame version
// byte in frame.rs repeats it. If the byte goes, change the "Frame layout" block in the module doc above to drop
// `version:u8 (1)` from both frames; keep the ALPN as the one version marker.
/// The ALPN protocol id. A peer that does not offer it cannot connect.
pub const ALPN: &[u8] = b"melt-quic/1";
/// Largest body `read_body` and `Connection::call` accept unless the caller gives another limit.
pub const DEFAULT_MAX_BODY: usize = 16 * 1024 * 1024;
/// Largest piece of a streamed body a handler or a client holds at once.
pub const STREAM_CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub enum Error {
    /// A certificate, key, or authority could not be used.
    Config(String),
    Connect(String),
    /// The peer or the network closed the connection or stream.
    Closed(String),
    /// The peer sent a frame that breaks the layout above.
    Protocol(&'static str),
    BodyTooLarge,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(m) => write!(f, "quic config error: {m}"),
            Error::Connect(m) => write!(f, "quic connect error: {m}"),
            Error::Closed(m) => write!(f, "quic stream closed: {m}"),
            Error::Protocol(m) => write!(f, "quic protocol error: {m}"),
            Error::BodyTooLarge => write!(f, "quic body exceeds the limit"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
