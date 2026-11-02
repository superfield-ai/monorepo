//! The proxy's HTTP/1.1 surface: read one request from the job, write one
//! response, and forward to the real daemon either parsed or as raw bytes.
//!
//! One request per connection: every response carries `Connection: close`,
//! and the docker CLI reconnects. A forwarded request is always rebuilt
//! from the parsed form; the job's raw bytes never reach the daemon, except
//! a hijacked attach stream's payload after the upgrade.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// Largest request head the proxy reads.
pub const MAX_HEAD: usize = 16 * 1024;
/// Largest request body the proxy reads.
pub const MAX_BODY: usize = 1024 * 1024;

/// One parsed request.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    /// Percent-decoded path, version prefix included.
    pub path: String,
    /// Percent-decoded query pairs, in order.
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn query(&self, key: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

fn decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).map_err(|e| e.to_string())?;
                out.push(u8::from_str_radix(hex, 16).map_err(|_| format!("bad escape %{hex}"))?);
                i += 3;
            }
            b'%' => return Err("truncated escape".into()),
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|e| e.to_string())
}

/// Largest chunk-size line or chunk terminator line the proxy reads.
pub const MAX_CHUNK_LINE: usize = 1024;
/// How long a job has to send one whole request. Reading stops at this
/// deadline however slowly the bytes arrive.
pub const READ_DEADLINE: Duration = Duration::from_secs(10);
/// Headers a request may carry. A request with more is refused.
const MAX_HEADERS: usize = 64;

/// A reader that gives up at a fixed deadline. Each read sets the socket's
/// timeout to the time left, so a client that trickles bytes cannot hold the
/// handler past the deadline.
struct Deadlined<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl Read for Deadlined<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

fn io_why(e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            "the request did not arrive before the read deadline".to_string()
        }
        _ => e.to_string(),
    }
}

/// Bytes already read from the job and not yet consumed. Never holds more
/// than the caller's limit plus one read, because every read is sized to the
/// room the limit leaves.
struct Pending<R> {
    reader: R,
    buf: Vec<u8>,
    pos: usize,
}

impl<R: Read> Pending<R> {
    fn new(reader: R) -> Self {
        Pending {
            reader,
            buf: Vec::new(),
            pos: 0,
        }
    }

    /// Read at most `max` more bytes (and at most 4 KiB) onto the buffer.
    fn fill(&mut self, max: usize) -> Result<(), String> {
        let mut tmp = [0u8; 4096];
        let want = max.min(tmp.len());
        let n = self.reader.read(&mut tmp[..want]).map_err(io_why)?;
        if n == 0 {
            return Err("connection closed before a full request".into());
        }
        self.buf.extend_from_slice(&tmp[..n]);
        Ok(())
    }

    /// The request head, parsed by `httparse`. Reads stop at `MAX_HEAD`.
    fn head(&mut self) -> Result<Head, String> {
        loop {
            let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut req = httparse::Request::new(&mut headers);
            match req.parse(&self.buf) {
                Ok(httparse::Status::Complete(n)) => {
                    let head = Head::from_parsed(&req)?;
                    self.pos = n;
                    return Ok(head);
                }
                Ok(httparse::Status::Partial) => {}
                Err(e) => return Err(format!("not an HTTP/1.x request: {e}")),
            }
            let room = MAX_HEAD.saturating_sub(self.buf.len());
            if room == 0 {
                return Err("request head is over 16 KiB".into());
            }
            self.fill(room)?;
        }
    }

    /// One line, without its line ending. Refused once `limit` bytes have
    /// arrived with no newline, so nothing past `limit` is buffered.
    fn line(&mut self, limit: usize) -> Result<String, String> {
        loop {
            if let Some(i) = self.buf[self.pos..].iter().position(|b| *b == b'\n') {
                let end = self.pos + i;
                let raw = &self.buf[self.pos..end];
                let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
                let text = std::str::from_utf8(raw)
                    .map_err(|_| "chunk line is not UTF-8".to_string())?
                    .to_string();
                self.pos = end + 1;
                return Ok(text);
            }
            let room = limit.saturating_sub(self.buf.len() - self.pos);
            if room == 0 {
                return Err(format!("chunk line is over {limit} bytes"));
            }
            self.fill(room)?;
        }
    }

    /// Exactly `n` bytes. The caller has already checked `n` against
    /// `MAX_BODY`.
    fn exact(&mut self, n: usize) -> Result<Vec<u8>, String> {
        while self.buf.len() - self.pos < n {
            let room = n - (self.buf.len() - self.pos);
            self.fill(room)?;
        }
        let out = self.buf[self.pos..self.pos + n].to_vec();
        self.pos += n;
        Ok(out)
    }
}

/// The parts of a request head the proxy keeps.
struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn from_parsed(req: &httparse::Request) -> Result<Head, String> {
        let method = req.method.unwrap_or_default().to_string();
        let target = req.path.unwrap_or_default().to_string();
        if !matches!(req.version, Some(0) | Some(1)) {
            return Err(format!("not HTTP/1.x: {method} {target}"));
        }
        let mut headers = Vec::with_capacity(req.headers.len());
        for h in req.headers.iter() {
            let v = std::str::from_utf8(h.value)
                .map_err(|_| format!("header {} is not UTF-8", h.name))?;
            headers.push((h.name.to_string(), v.trim().to_string()));
        }
        Ok(Head {
            method,
            target,
            headers,
        })
    }
}

/// Read one request within [`READ_DEADLINE`]. Refuses a head or body over
/// the limits, and a path that decodes to `..`, `//` or a NUL.
pub fn read_request(stream: &mut UnixStream) -> Result<Request, String> {
    read_request_within(stream, READ_DEADLINE)
}

/// [`read_request`] with an explicit deadline.
pub fn read_request_within(
    stream: &mut UnixStream,
    deadline: Duration,
) -> Result<Request, String> {
    let reader = Deadlined {
        stream,
        deadline: Instant::now() + deadline,
    };
    read_request_from(reader)
}

pub(super) fn read_request_from<R: Read>(reader: R) -> Result<Request, String> {
    let mut pending = Pending::new(reader);
    let Head {
        method,
        target,
        headers,
    } = pending.head()?;
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((&target, ""));
    let path = decode(raw_path)?;
    if path.contains("..") || path.contains("//") || path.contains('\0') || !path.starts_with('/') {
        return Err(format!("path {path:?} is not a plain absolute path"));
    }
    let mut query = Vec::new();
    for pair in raw_query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.push((decode(k)?, decode(v)?));
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let mut body = Vec::new();
    if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        loop {
            let line = pending.line(MAX_CHUNK_LINE)?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(|e| format!("bad chunk size: {e}"))?;
            if size == 0 {
                let _ = pending.line(MAX_CHUNK_LINE);
                break;
            }
            match body.len().checked_add(size) {
                Some(total) if total <= MAX_BODY => {}
                _ => return Err("request body is over 1 MiB".into()),
            }
            body.extend_from_slice(&pending.exact(size)?);
            let end = pending.line(MAX_CHUNK_LINE)?;
            if !end.is_empty() {
                return Err("chunk is not followed by a line break".into());
            }
        }
    } else if let Some(len) = header("content-length") {
        let len: usize = len.parse().map_err(|_| "bad Content-Length".to_string())?;
        if len > MAX_BODY {
            return Err("request body is over 1 MiB".into());
        }
        body = pending.exact(len)?;
    }
    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

/// Write a JSON response and close.
pub fn respond(stream: &mut UnixStream, status: u16, body: &serde_json::Value) {
    let text = body.to_string();
    let reason = match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{text}",
        text.len()
    );
}

/// The `?k=v&...` of a forwarded request, rebuilt and encoded.
pub fn encode_query(pairs: &[(String, String)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", super::engine::encode(k), super::engine::encode(v)))
        .collect();
    format!("?{}", parts.join("&"))
}

/// Forward a rebuilt request and copy the daemon's whole response to the
/// job byte for byte. With `hijack`, the job's further bytes are copied to
/// the daemon too (attach).
pub fn forward_raw(
    socket: &Path,
    client: &mut UnixStream,
    method: &str,
    path_and_query: &str,
    body: Option<&[u8]>,
    hijack: bool,
) -> Result<(), String> {
    let mut daemon = forge_uds::connect(socket).map_err(|e| format!("cannot reach docker: {e}"))?;
    let body = body.unwrap_or_default();
    let mut head = format!("{method} {path_and_query} HTTP/1.1\r\nHost: docker\r\n");
    if hijack {
        head.push_str("Connection: Upgrade\r\nUpgrade: tcp\r\n");
    } else {
        head.push_str("Connection: close\r\n");
    }
    if !body.is_empty() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    daemon
        .write_all(head.as_bytes())
        .and_then(|_| daemon.write_all(body))
        .map_err(|e| format!("cannot write to docker: {e}"))?;
    if hijack {
        let mut from_client = client.try_clone().map_err(|e| e.to_string())?;
        let mut to_daemon = daemon.try_clone().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut from_client, &mut to_daemon);
            let _ = to_daemon.shutdown(std::net::Shutdown::Write);
        });
    }
    let _ = std::io::copy(&mut daemon, client);
    let _ = client.shutdown(std::net::Shutdown::Both);
    Ok(())
}
