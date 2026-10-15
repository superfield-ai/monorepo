//! The proxy's HTTP/1.1 surface: read one request from the job, write one
//! response, and forward to the real daemon either parsed or as raw bytes.
//!
//! One request per connection: every response carries `Connection: close`,
//! and the docker CLI reconnects. A forwarded request is always rebuilt
//! from the parsed form; the job's raw bytes never reach the daemon, except
//! a hijacked attach stream's payload after the upgrade.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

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

/// Read one request. Refuses a head or body over the limits, and a path
/// that decodes to `..`, `//` or a NUL.
pub fn read_request(stream: &mut UnixStream) -> Result<Request, String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("connection closed before a full request".into());
        }
        head.push_str(&line);
        if head.len() > MAX_HEAD {
            return Err("request head is over 16 KiB".into());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut lines = head.lines();
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let version = parts.next().unwrap_or_default();
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(format!("not HTTP/1.x: {first:?}"));
    }
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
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
            let mut line = String::new();
            reader.read_line(&mut line).map_err(|e| e.to_string())?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(|e| format!("bad chunk size: {e}"))?;
            if size == 0 {
                let mut end = String::new();
                let _ = reader.read_line(&mut end);
                break;
            }
            if body.len() + size > MAX_BODY {
                return Err("request body is over 1 MiB".into());
            }
            let mut chunk = vec![0; size];
            reader.read_exact(&mut chunk).map_err(|e| e.to_string())?;
            body.extend_from_slice(&chunk);
            let mut crlf = String::new();
            reader.read_line(&mut crlf).map_err(|e| e.to_string())?;
        }
    } else if let Some(len) = header("content-length") {
        let len: usize = len.parse().map_err(|_| "bad Content-Length".to_string())?;
        if len > MAX_BODY {
            return Err("request body is over 1 MiB".into());
        }
        body.resize(len, 0);
        reader.read_exact(&mut body).map_err(|e| e.to_string())?;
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
    let mut daemon =
        UnixStream::connect(socket).map_err(|e| format!("cannot reach docker: {e}"))?;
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
