//! A streaming `multipart/form-data` reader (RFC 7578 over RFC 2046).
//!
//! The parser is `multer`, bought under step 5 of the buy-versus-build procedure
//! (`docs/engineering-strategy.md`, section 3). This module is the thin layer above it
//! (step 2): the `MultipartLimits` caps, the 413 and 400 mapping, the `Content-Type`
//! boundary check, and the `PartHead` a handler reads. A part's data is handed out chunk by
//! chunk and never buffered whole unless the handler asks.
//!
//! Over the body or part limit the error maps to 413. Every other fault maps to 400.

use http_body_util::BodyExt;
use hyper::body::Body as HttpBody;

use crate::{text, BoxError, Bytes, Response, StatusCode};

/// Limits for one multipart body. Every limit has a default.
#[derive(Debug, Clone, Copy)]
pub struct MultipartLimits {
    /// Total bytes read from the request body.
    pub max_body: usize,
    /// Data bytes in any one part.
    pub max_part: usize,
    /// Number of parts.
    pub max_parts: usize,
    /// Bytes in one part's header block.
    pub max_header_block: usize,
}

impl Default for MultipartLimits {
    fn default() -> Self {
        MultipartLimits {
            max_body: 16 * 1024 * 1024,
            max_part: 8 * 1024 * 1024,
            max_parts: 64,
            max_header_block: 8 * 1024,
        }
    }
}

#[derive(Debug)]
pub enum MultipartError {
    /// The `Content-Type` is not `multipart/form-data` or its boundary is missing or invalid.
    BadBoundary(&'static str),
    /// The body breaks the format.
    Malformed(&'static str),
    /// The body ended before the closing delimiter.
    Incomplete,
    /// The body or a part exceeds its limit.
    TooLarge,
    /// More parts than the limit.
    TooManyParts,
    /// The connection failed mid-body.
    Read(BoxError),
}

impl std::fmt::Display for MultipartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MultipartError::BadBoundary(m) => write!(f, "bad multipart boundary: {m}"),
            MultipartError::Malformed(m) => write!(f, "malformed multipart body: {m}"),
            MultipartError::Incomplete => {
                write!(f, "multipart body ended before its closing boundary")
            }
            MultipartError::TooLarge => write!(f, "multipart body or part too large"),
            MultipartError::TooManyParts => write!(f, "too many multipart parts"),
            MultipartError::Read(e) => write!(f, "multipart body read failed: {e}"),
        }
    }
}

impl std::error::Error for MultipartError {}

impl MultipartError {
    pub fn status(&self) -> StatusCode {
        match self {
            MultipartError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            _ => StatusCode::BAD_REQUEST,
        }
    }

    pub fn into_response(self) -> Response {
        text(self.status(), &self.to_string())
    }
}

/// The head of one part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartHead {
    pub name: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
}

/// Read the boundary from a `Content-Type` value.
pub fn boundary_from_content_type(value: &str) -> Result<String, MultipartError> {
    let mut segs = value.split(';');
    let essence = segs.next().unwrap_or("").trim();
    if !essence.eq_ignore_ascii_case("multipart/form-data") {
        return Err(MultipartError::BadBoundary(
            "content type is not multipart/form-data",
        ));
    }
    for seg in segs {
        let Some((k, v)) = seg.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case("boundary") {
            continue;
        }
        let v = v.trim();
        let b = match v.strip_prefix('"') {
            Some(rest) => rest
                .strip_suffix('"')
                .ok_or(MultipartError::BadBoundary("unterminated quoted boundary"))?,
            None => v,
        };
        // RFC 2046: 1 to 70 bchars, not ending in a space.
        let ok = !b.is_empty()
            && b.len() <= 70
            && !b.ends_with(' ')
            && b.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"'()+_,-./:=? ".contains(&c));
        return if ok {
            Ok(b.to_string())
        } else {
            Err(MultipartError::BadBoundary(
                "boundary is empty, too long, or has illegal bytes",
            ))
        };
    }
    Err(MultipartError::BadBoundary("no boundary parameter"))
}

/// A multipart body read from an HTTP body, one part at a time.
pub struct Multipart {
    inner: multer::Multipart<'static>,
    current: Option<multer::Field<'static>>,
    limits: MultipartLimits,
    parts: usize,
}

impl Multipart {
    pub fn new<B>(body: B, boundary: &str, limits: MultipartLimits) -> Result<Self, MultipartError>
    where
        B: HttpBody<Data = Bytes> + Send + Unpin + 'static,
        B::Error: Into<BoxError> + Send + 'static,
    {
        // Validates the boundary the same way a Content-Type would.
        boundary_from_content_type(&format!("multipart/form-data; boundary=\"{boundary}\""))?;
        let scan = HeaderScan::new(boundary, limits.max_header_block);
        let stream =
            futures_util::stream::unfold((body, scan), |(mut body, mut scan)| async move {
                loop {
                    match body.frame().await {
                        None => return None,
                        Some(Err(e)) => return Some((Err(e.into()), (body, scan))),
                        Some(Ok(frame)) => {
                            if let Ok(data) = frame.into_data() {
                                // Cap a part's header block before `multer` buffers it past the cap.
                                if scan.feed(&data).is_err() {
                                    let e: BoxError = Box::new(HeaderBlockTooLarge);
                                    return Some((Err(e), (body, scan)));
                                }
                                return Some((Ok::<Bytes, BoxError>(data), (body, scan)));
                            }
                        }
                    }
                }
            });
        let size = multer::SizeLimit::new()
            .whole_stream(limits.max_body as u64)
            .per_field(limits.max_part as u64);
        let inner = multer::Multipart::with_constraints(
            stream,
            boundary,
            multer::Constraints::new().size_limit(size),
        );
        Ok(Multipart {
            inner,
            current: None,
            limits,
            parts: 0,
        })
    }

    /// Build from a `Content-Type` header value.
    pub fn from_content_type<B>(
        body: B,
        content_type: Option<&str>,
        limits: MultipartLimits,
    ) -> Result<Self, MultipartError>
    where
        B: HttpBody<Data = Bytes> + Send + Unpin + 'static,
        B::Error: Into<BoxError> + Send + 'static,
    {
        let ct = content_type.ok_or(MultipartError::BadBoundary("no content type"))?;
        Self::new(body, &boundary_from_content_type(ct)?, limits)
    }

    /// Advance to the next part, skipping what is left of the current one.
    /// `Ok(None)` after the closing boundary.
    pub async fn next_part(&mut self) -> Result<Option<PartHead>, MultipartError> {
        self.current = None;
        let Some(field) = self.inner.next_field().await? else {
            return Ok(None);
        };
        self.parts += 1;
        if self.parts > self.limits.max_parts {
            return Err(MultipartError::TooManyParts);
        }
        let head = part_head(&field)?;
        self.current = Some(field);
        Ok(Some(head))
    }

    /// The next slice of the current part's data. `Ok(None)` at the end of the part.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, MultipartError> {
        let Some(field) = self.current.as_mut() else {
            return Ok(None);
        };
        match field.chunk().await? {
            Some(d) => Ok(Some(d)),
            None => {
                self.current = None;
                Ok(None)
            }
        }
    }

    /// Collect the rest of the current part. The part limit still applies.
    pub async fn bytes(&mut self) -> Result<Bytes, MultipartError> {
        let mut out = Vec::new();
        while let Some(c) = self.chunk().await? {
            out.extend_from_slice(&c);
        }
        Ok(Bytes::from(out))
    }
}

/// The part's head. A part needs a `form-data` disposition and a name, as RFC 7578 says.
fn part_head(field: &multer::Field<'_>) -> Result<PartHead, MultipartError> {
    let headers = field.headers();
    let disposition = headers
        .get(http::header::CONTENT_DISPOSITION)
        .ok_or(MultipartError::Malformed("part has no content-disposition"))?;
    let is_form_data = disposition
        .to_str()
        .ok()
        .and_then(|v| v.split(';').next())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("form-data"));
    if !is_form_data {
        return Err(MultipartError::Malformed("part is not form-data"));
    }
    Ok(PartHead {
        name: field
            .name()
            .ok_or(MultipartError::Malformed("part has no name"))?
            .to_string(),
        filename: field.file_name().map(str::to_string),
        content_type: headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_string()),
    })
}

impl From<multer::Error> for MultipartError {
    fn from(e: multer::Error) -> Self {
        use multer::Error as E;
        match e {
            E::StreamSizeExceeded { .. } | E::FieldSizeExceeded { .. } => MultipartError::TooLarge,
            E::IncompleteStream | E::IncompleteFieldData { .. } | E::IncompleteHeaders => {
                MultipartError::Incomplete
            }
            E::StreamReadFailed(e) if e.is::<HeaderBlockTooLarge>() => MultipartError::TooLarge,
            E::StreamReadFailed(e) => MultipartError::Read(e),
            E::ReadHeaderFailed(_) | E::DecodeHeaderName { .. } | E::DecodeHeaderValue { .. } => {
                MultipartError::Malformed("part headers are malformed")
            }
            _ => MultipartError::Malformed("the body breaks the multipart format"),
        }
    }
}

/// The request stream carried a part header block over `max_header_block`.
#[derive(Debug)]
struct HeaderBlockTooLarge;

impl std::fmt::Display for HeaderBlockTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "multipart part header block too large")
    }
}

impl std::error::Error for HeaderBlockTooLarge {}

/// `multer` has no byte cap on a part's header block, so this scanner caps it in the stream
/// before the bytes reach `multer`. It follows the delimiters only: after each
/// `CRLF--boundary` it counts bytes until the blank line that ends the block. A block longer
/// than `max` is refused as soon as more than `max` bytes have arrived without that blank
/// line, at any chunk size. Where the scanner is unsure, it counts nothing, so it never
/// refuses a body `multer` would read as data.
struct HeaderScan {
    delim: Vec<u8>,
    max: usize,
    state: ScanState,
}

enum ScanState {
    /// Looking for a delimiter. `carry` is the tail that may start one.
    Data { carry: Vec<u8> },
    /// After a delimiter: the bytes of the line and header block so far.
    Head { buf: Vec<u8> },
    /// After the closing delimiter.
    Done,
}

impl HeaderScan {
    fn new(boundary: &str, max: usize) -> Self {
        let mut delim = b"\r\n--".to_vec();
        delim.extend_from_slice(boundary.as_bytes());
        // The body may open on the first delimiter with no CRLF before it.
        HeaderScan {
            state: ScanState::Data {
                carry: b"\r\n".to_vec(),
            },
            delim,
            max,
        }
    }

    /// Take the next bytes of the body. `Err` means a header block is over the cap.
    fn feed(&mut self, chunk: &[u8]) -> Result<(), ()> {
        let mut input = chunk.to_vec();
        loop {
            match &mut self.state {
                ScanState::Done => return Ok(()),
                ScanState::Data { carry } => {
                    let mut hay = std::mem::take(carry);
                    hay.extend_from_slice(&input);
                    match find(&hay, &self.delim) {
                        Some(i) => {
                            let rest = hay[i + self.delim.len()..].to_vec();
                            self.state = ScanState::Head { buf: Vec::new() };
                            input = rest;
                        }
                        None => {
                            let keep = hay.len().min(self.delim.len() - 1);
                            *carry = hay[hay.len() - keep..].to_vec();
                            return Ok(());
                        }
                    }
                }
                ScanState::Head { buf } => {
                    buf.extend_from_slice(&input);
                    if buf.len() >= 2 {
                        if buf.starts_with(b"--") {
                            self.state = ScanState::Done;
                            return Ok(());
                        }
                        if !(buf.starts_with(b"\r\n") || matches!(buf[0], b' ' | b'\t')) {
                            // Not a delimiter line (`--BOUNDARY` for boundary `BOUND`).
                            let rest = std::mem::take(buf);
                            self.state = ScanState::Data { carry: Vec::new() };
                            input = rest;
                            continue;
                        }
                    }
                    if let Some(i) = find(buf, b"\r\n\r\n") {
                        // `i` is the size of the header lines, each with its CRLF.
                        if i > self.max {
                            return Err(());
                        }
                        let rest = buf[i + 4..].to_vec();
                        self.state = ScanState::Data { carry: Vec::new() };
                        input = rest;
                    } else if buf.len() > self.max + 3 {
                        return Err(());
                    } else {
                        return Ok(());
                    }
                }
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}
