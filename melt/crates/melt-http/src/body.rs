//! A bounded body reader. A handler that must hold a request body in memory names a cap.
//! Anything over the cap becomes `413 Payload Too Large` and the rest is never read.

use http_body_util::BodyExt;
use hyper::body::Body as HttpBody;

use crate::{text, BoxError, Bytes, Response, StatusCode};

/// Why a bounded read stopped.
#[derive(Debug)]
pub enum BodyLimitError {
    /// The body is, or declared itself, larger than the cap.
    TooLarge { cap: usize },
    /// The connection failed mid-body.
    Read(BoxError),
}

impl std::fmt::Display for BodyLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyLimitError::TooLarge { cap } => write!(f, "request body exceeds {cap} bytes"),
            BodyLimitError::Read(e) => write!(f, "request body read failed: {e}"),
        }
    }
}

impl std::error::Error for BodyLimitError {}

impl BodyLimitError {
    pub fn status(&self) -> StatusCode {
        match self {
            BodyLimitError::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            BodyLimitError::Read(_) => StatusCode::BAD_REQUEST,
        }
    }

    /// The response a handler returns for this error: 413 over the cap, 400 otherwise.
    pub fn into_response(self) -> Response {
        text(self.status(), &self.to_string())
    }
}

/// Read a whole body into memory, refusing more than `cap` bytes.
///
/// A declared length over the cap is refused before any byte is read. An undeclared or
/// understated length (chunked bodies) is caught as the bytes arrive, so memory never
/// exceeds `cap` plus one frame.
pub async fn read_limited<B>(mut body: B, cap: usize) -> Result<Bytes, BodyLimitError>
where
    B: HttpBody<Data = Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    if body.size_hint().lower() > cap as u64 {
        return Err(BodyLimitError::TooLarge { cap });
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| BodyLimitError::Read(e.into()))?;
        if let Ok(data) = frame.into_data() {
            if data.len() > cap - buf.len() {
                return Err(BodyLimitError::TooLarge { cap });
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(Bytes::from(buf))
}
