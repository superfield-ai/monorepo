//! A streaming `multipart/form-data` parser (RFC 7578 over RFC 2046).
//!
//! `Parser` is a push state machine over bytes with no I/O. `Multipart` drives it from a
//! request body, so a part's data is handed out chunk by chunk and never buffered whole.
//! The caller sets the limits that matter to its trust model: total body bytes, bytes per
//! part, part count, and header block size. Over the body or part limit the error maps to
//! 413. Every other fault maps to 400.
//!
//! Buy versus build (`docs/engineering-strategy.md`, section 3): `multer` is the mature
//! option. It pulls `futures-util`, `encoding_rs`, `spin` and its own stream model, and it
//! leaves part and header limits to its own config surface. This parser is about 250 lines
//! with no new dependency and it enforces the limits here, so it is built and tested here.

use std::collections::VecDeque;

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

#[derive(Debug, PartialEq, Eq)]
enum State {
    Preamble,
    AfterDelim,
    Headers,
    Body,
    BodyEnd,
    Done,
}

/// One step of parser output.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Part(PartHead),
    Data(Bytes),
    PartEnd,
    End,
}

/// The push state machine. Feed bytes, then pull events until `None`.
pub struct Parser {
    delim: Vec<u8>,
    buf: Vec<u8>,
    state: State,
    eof: bool,
    max_header_block: usize,
    queue: VecDeque<Event>,
}

impl Parser {
    pub fn new(boundary: &str, max_header_block: usize) -> Result<Parser, MultipartError> {
        // Validates the boundary the same way a Content-Type would.
        boundary_from_content_type(&format!("multipart/form-data; boundary=\"{boundary}\""))?;
        let mut delim = b"\r\n--".to_vec();
        delim.extend_from_slice(boundary.as_bytes());
        // A virtual CRLF lets the first delimiter match like every later one.
        Ok(Parser {
            delim,
            buf: b"\r\n".to_vec(),
            state: State::Preamble,
            eof: false,
            max_header_block,
            queue: VecDeque::new(),
        })
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Mark the end of input.
    pub fn finish(&mut self) {
        self.eof = true;
    }

    pub fn is_done(&self) -> bool {
        self.state == State::Done && self.queue.is_empty()
    }

    fn find_delim(&self) -> Option<usize> {
        let d = &self.delim;
        if self.buf.len() < d.len() {
            return None;
        }
        let last = self.buf.len() - d.len();
        let mut i = 0;
        while i <= last {
            i += self.buf[i..=last].iter().position(|&b| b == b'\r')?;
            if self.buf[i..i + d.len()] == d[..] {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Pull the next event. `Ok(None)` means more input is needed.
    pub fn next_event(&mut self) -> Result<Option<Event>, MultipartError> {
        loop {
            if let Some(e) = self.queue.pop_front() {
                return Ok(Some(e));
            }
            match self.state {
                State::Done => return Ok(None),
                State::Preamble => match self.find_delim() {
                    Some(i) => {
                        self.buf.drain(..i + self.delim.len());
                        self.state = State::AfterDelim;
                    }
                    None => {
                        // Drop the preamble but keep a possible partial delimiter.
                        let keep = self.delim.len() - 1;
                        if self.buf.len() > keep {
                            let cut = self.buf.len() - keep;
                            self.buf.drain(..cut);
                        }
                        return self.need_more();
                    }
                },
                State::AfterDelim => {
                    if self.buf.len() < 2 {
                        return self.need_more();
                    }
                    if self.buf.starts_with(b"--") {
                        self.buf.clear();
                        self.state = State::Done;
                        return Ok(Some(Event::End));
                    }
                    // Optional transport padding (spaces, tabs) then CRLF.
                    match self.buf.windows(2).position(|w| w == b"\r\n") {
                        Some(i) if self.buf[..i].iter().all(|&b| b == b' ' || b == b'\t') => {
                            self.buf.drain(..i + 2);
                            self.state = State::Headers;
                        }
                        Some(_) => return Err(MultipartError::Malformed("bytes after boundary")),
                        None if self.buf.len() > 64 => {
                            return Err(MultipartError::Malformed("bytes after boundary"))
                        }
                        None => return self.need_more(),
                    }
                }
                State::Headers => {
                    let end = if self.buf.starts_with(b"\r\n") {
                        Some(0)
                    } else {
                        self.buf.windows(4).position(|w| w == b"\r\n\r\n")
                    };
                    match end {
                        Some(i) => {
                            if i > self.max_header_block {
                                return Err(MultipartError::TooLarge);
                            }
                            let block: Vec<u8> = self.buf.drain(..i).collect();
                            self.buf.drain(..if i == 0 { 2 } else { 4 });
                            let head = parse_head(&block)?;
                            self.state = State::Body;
                            return Ok(Some(Event::Part(head)));
                        }
                        None if self.buf.len() > self.max_header_block => {
                            return Err(MultipartError::TooLarge)
                        }
                        None => return self.need_more(),
                    }
                }
                State::Body => match self.find_delim() {
                    Some(i) => {
                        if i > 0 {
                            let data: Vec<u8> = self.buf.drain(..i).collect();
                            self.queue.push_back(Event::Data(Bytes::from(data)));
                        }
                        self.state = State::BodyEnd;
                    }
                    None => {
                        let keep = self.delim.len() - 1;
                        if self.buf.len() > keep {
                            let n = self.buf.len() - keep;
                            let data: Vec<u8> = self.buf.drain(..n).collect();
                            return Ok(Some(Event::Data(Bytes::from(data))));
                        }
                        return self.need_more();
                    }
                },
                State::BodyEnd => {
                    self.buf.drain(..self.delim.len());
                    self.state = State::AfterDelim;
                    return Ok(Some(Event::PartEnd));
                }
            }
        }
    }

    fn need_more(&self) -> Result<Option<Event>, MultipartError> {
        if self.eof {
            Err(MultipartError::Incomplete)
        } else {
            Ok(None)
        }
    }
}

fn parse_head(block: &[u8]) -> Result<PartHead, MultipartError> {
    let text = std::str::from_utf8(block)
        .map_err(|_| MultipartError::Malformed("part headers are not UTF-8"))?;
    let mut name = None;
    let mut filename = None;
    let mut content_type = None;
    let mut saw_disposition = false;
    for line in text.split("\r\n").filter(|l| !l.is_empty()) {
        let (k, v) = line
            .split_once(':')
            .ok_or(MultipartError::Malformed("part header without a colon"))?;
        let v = v.trim();
        if k.eq_ignore_ascii_case("content-disposition") {
            saw_disposition = true;
            let mut segs = split_params(v).into_iter();
            if !segs
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("form-data")
            {
                return Err(MultipartError::Malformed("part is not form-data"));
            }
            for seg in segs {
                let Some((pk, pv)) = seg.split_once('=') else {
                    continue;
                };
                let pv = unquote(pv.trim());
                match pk.trim().to_ascii_lowercase().as_str() {
                    "name" => name = Some(pv),
                    "filename" => filename = Some(pv),
                    _ => {}
                }
            }
        } else if k.eq_ignore_ascii_case("content-type") {
            content_type = Some(v.to_string());
        }
    }
    if !saw_disposition {
        return Err(MultipartError::Malformed("part has no content-disposition"));
    }
    Ok(PartHead {
        name: name.ok_or(MultipartError::Malformed("part has no name"))?,
        filename,
        content_type,
    })
}

/// Split on `;` outside double quotes.
fn split_params(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut esc) = (Vec::new(), String::new(), false, false);
    for c in s.chars() {
        match c {
            _ if esc => {
                esc = false;
                cur.push(c);
            }
            '\\' if quoted => {
                esc = true;
                cur.push(c);
            }
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            ';' if !quoted => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn unquote(v: &str) -> String {
    match v.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) => {
            let (mut out, mut esc) = (String::new(), false);
            for c in inner.chars() {
                if esc || c != '\\' {
                    out.push(c);
                    esc = false;
                } else {
                    esc = true;
                }
            }
            out
        }
        None => v.to_string(),
    }
}

/// A multipart body read from an HTTP body, one part at a time.
pub struct Multipart<B> {
    body: B,
    parser: Parser,
    limits: MultipartLimits,
    read: usize,
    parts: usize,
    part_bytes: usize,
    in_part: bool,
}

impl<B> Multipart<B>
where
    B: HttpBody<Data = Bytes> + Unpin,
    B::Error: Into<BoxError>,
{
    pub fn new(body: B, boundary: &str, limits: MultipartLimits) -> Result<Self, MultipartError> {
        Ok(Multipart {
            body,
            parser: Parser::new(boundary, limits.max_header_block)?,
            limits,
            read: 0,
            parts: 0,
            part_bytes: 0,
            in_part: false,
        })
    }

    /// Build from a `Content-Type` header value.
    pub fn from_content_type(
        body: B,
        content_type: Option<&str>,
        limits: MultipartLimits,
    ) -> Result<Self, MultipartError> {
        let ct = content_type.ok_or(MultipartError::BadBoundary("no content type"))?;
        Self::new(body, &boundary_from_content_type(ct)?, limits)
    }

    async fn pull(&mut self) -> Result<(), MultipartError> {
        loop {
            match self.body.frame().await {
                None => {
                    self.parser.finish();
                    return Ok(());
                }
                Some(Err(e)) => return Err(MultipartError::Read(e.into())),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        if data.len() > self.limits.max_body - self.read {
                            return Err(MultipartError::TooLarge);
                        }
                        self.read += data.len();
                        self.parser.feed(&data);
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn event(&mut self) -> Result<Event, MultipartError> {
        loop {
            if let Some(e) = self.parser.next_event()? {
                return Ok(e);
            }
            self.pull().await?;
        }
    }

    /// Advance to the next part, skipping what is left of the current one.
    /// `Ok(None)` after the closing boundary.
    pub async fn next_part(&mut self) -> Result<Option<PartHead>, MultipartError> {
        while self.in_part {
            self.chunk().await?;
        }
        if self.parser.is_done() {
            return Ok(None);
        }
        loop {
            match self.event().await? {
                Event::Part(head) => {
                    self.parts += 1;
                    if self.parts > self.limits.max_parts {
                        return Err(MultipartError::TooManyParts);
                    }
                    self.part_bytes = 0;
                    self.in_part = true;
                    return Ok(Some(head));
                }
                Event::End => return Ok(None),
                Event::Data(_) | Event::PartEnd => {}
            }
        }
    }

    /// The next slice of the current part's data. `Ok(None)` at the end of the part.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, MultipartError> {
        if !self.in_part {
            return Ok(None);
        }
        match self.event().await? {
            Event::Data(d) => {
                self.part_bytes += d.len();
                if self.part_bytes > self.limits.max_part {
                    return Err(MultipartError::TooLarge);
                }
                Ok(Some(d))
            }
            Event::PartEnd => {
                self.in_part = false;
                Ok(None)
            }
            _ => Err(MultipartError::Malformed("unexpected parser event")),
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
