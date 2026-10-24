//! The bought CDP transport. `tungstenite` speaks WebSocket, `ureq` speaks HTTP
//! to Chromium's /json endpoints. This file only writes CDP JSON messages.

use serde_json::Value;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// How long one HTTP call, one WebSocket handshake, or one write may take.
/// A loaded host can stall these as long as a CDP reply, so the limit is the
/// same as [`DEFAULT_CALL_TIMEOUT`].
pub(crate) const IO_TIMEOUT: Duration = DEFAULT_CALL_TIMEOUT;

/// How long one CDP command may wait for its reply unless the caller sets
/// another limit with [`crate::BrowserSession::set_call_timeout`]. A freshly
/// launched Chromium on a loaded CI host can answer many seconds late, so the
/// default is generous. A reply that arrives sooner returns at once.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// GET a text body from one of Chromium's /json endpoints through `ureq`.
pub(crate) fn http_get_text(url: &str) -> Result<String, String> {
    ureq::AgentBuilder::new()
        .timeout(IO_TIMEOUT)
        .build()
        .get(url)
        .call()
        .map_err(|e| format!("http get {}: {}", url, e))?
        .into_string()
        .map_err(|e| format!("http read {}: {}", url, e))
}

pub(crate) fn extract_ws_from_target(entry: &Value) -> Option<String> {
    if let Some(ws) = entry.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) {
        return Some(ws.to_string());
    }
    let devtools = entry.get("devtoolsFrontendUrl").and_then(|v| v.as_str())?;
    let ws_idx = devtools.find("ws=")? + 3;
    let ws_rest = &devtools[ws_idx..];
    let ws_end = ws_rest.find('&').unwrap_or(ws_rest.len());
    Some(format!("ws://{}", &ws_rest[..ws_end]))
}

/// The CDP connection. `tungstenite` does the handshake and the framing.
/// It sends a random Sec-WebSocket-Key on each connection. It refuses a server
/// whose Sec-WebSocket-Accept does not match that key. It masks each frame
/// with a fresh random mask.
pub(crate) struct WebSocket {
    socket: tungstenite::WebSocket<TcpStream>,
    /// How long each CDP command waits for its reply.
    pub(crate) call_timeout: Duration,
}

impl WebSocket {
    pub(crate) fn connect(ws_url: &str) -> Result<Self, String> {
        let uri: tungstenite::http::Uri = ws_url
            .parse()
            .map_err(|e| format!("ws url {}: {}", ws_url, e))?;
        if uri.scheme_str() != Some("ws") {
            return Err("only ws:// supported".to_string());
        }
        let host = uri
            .host()
            .ok_or_else(|| format!("ws url has no host: {}", ws_url))?
            .trim_start_matches('[')
            .trim_end_matches(']');
        let port = uri.port_u16().unwrap_or(80);
        let stream = TcpStream::connect((host, port)).map_err(|e| format!("ws connect: {}", e))?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|e| format!("ws timeout: {}", e))?;
        stream
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|e| format!("ws timeout: {}", e))?;
        let (socket, _response) = tungstenite::client(ws_url, stream).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(e) => format!("ws handshake: {}", e),
            tungstenite::HandshakeError::Interrupted(_) => {
                format!("ws handshake timed out after the {:?} limit", IO_TIMEOUT)
            }
        })?;
        Ok(Self {
            socket,
            call_timeout: DEFAULT_CALL_TIMEOUT,
        })
    }

    pub(crate) fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.socket
            .send(tungstenite::Message::text(text))
            .map_err(|e| format!("ws send: {}", e))
    }

    /// Wait up to `timeout` for one message. Returns `None` when none arrives,
    /// or when the message is not text.
    pub(crate) fn read_text(&mut self, timeout: Duration) -> Result<Option<String>, String> {
        self.socket
            .get_mut()
            .set_read_timeout(Some(timeout))
            .map_err(|e| format!("ws timeout: {}", e))?;
        match self.socket.read() {
            Ok(tungstenite::Message::Text(text)) => Ok(Some(text.as_str().to_string())),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                Ok(None)
            }
            Err(e) => Err(format!("ws read: {}", e)),
        }
    }
}

pub(crate) struct CdpClient<'a> {
    pub(crate) ws: &'a mut WebSocket,
    pub(crate) next_id: u64,
    /// The per-command reply limit, copied from the connection.
    timeout: Duration,
}

impl<'a> CdpClient<'a> {
    pub(crate) fn new(ws: &'a mut WebSocket) -> Self {
        let timeout = ws.call_timeout;
        Self {
            ws,
            next_id: 1,
            timeout,
        }
    }

    pub(crate) fn send(&mut self, method: &str, params: &str) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = format!(
            "{{\"id\":{},\"method\":\"{}\",\"params\":{}}}",
            id, method, params
        );
        self.ws.send_text(&msg)?;
        let _ = self.wait_for_id(id, method)?;
        Ok(id)
    }

    /// Send a CDP command and return its full response.
    pub(crate) fn call(&mut self, method: &str, params: &str) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = format!(
            "{{\"id\":{},\"method\":\"{}\",\"params\":{}}}",
            id, method, params
        );
        self.ws.send_text(&msg)?;
        let resp = self.wait_for_id(id, method)?;
        if let Some(err) = resp.get("error") {
            return Err(format!("{} failed: {}", method, err));
        }
        Ok(resp)
    }

    pub(crate) fn eval_str(&mut self, expr: &str) -> Result<String, String> {
        self.eval_str_timeout(expr, self.timeout)
    }

    pub(crate) fn eval_str_timeout(
        &mut self,
        expr: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        let id = self.next_id;
        self.next_id += 1;
        let params = format!(
            "{{\"expression\":\"{}\",\"returnByValue\":true}}",
            expr.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let msg = format!(
            "{{\"id\":{},\"method\":\"Runtime.evaluate\",\"params\":{}}}",
            id, params
        );
        self.ws.send_text(&msg)?;
        let saved = std::mem::replace(&mut self.timeout, timeout);
        let resp = self.wait_for_id(id, "Runtime.evaluate");
        self.timeout = saved;
        let resp = resp?;
        extract_eval_value(&resp)
    }

    pub(crate) fn eval_void(&mut self, expr: &str) -> Result<(), String> {
        let id = self.next_id;
        self.next_id += 1;
        let params = format!(
            "{{\"expression\":\"{}\",\"returnByValue\":false}}",
            expr.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let msg = format!(
            "{{\"id\":{},\"method\":\"Runtime.evaluate\",\"params\":{}}}",
            id, params
        );
        self.ws.send_text(&msg)?;
        let resp = self.wait_for_id(id, "Runtime.evaluate")?;
        if let Some(err) = resp.get("error") {
            return Err(format!("eval error: {}", err));
        }
        if let Some(err) = resp.pointer("/result/exceptionDetails") {
            return Err(format!("eval exception: {}", err));
        }
        Ok(())
    }

    /// Wait for the reply to command `id`. On timeout the error names the
    /// method, the time waited, and the configured limit.
    pub(crate) fn wait_for_id(&mut self, id: u64, method: &str) -> Result<Value, String> {
        let timeout = self.timeout;
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let Some(msg) = self.ws.read_text(Duration::from_millis(100))? {
                if let Ok(val) = serde_json::from_str::<Value>(&msg) {
                    if val.get("id").and_then(|v| v.as_u64()) == Some(id) {
                        return Ok(val);
                    }
                }
            }
        }
        Err(format!(
            "cdp response timeout for {} (id {}): no reply after {:.1?}, limit {:.1?}",
            method,
            id,
            start.elapsed(),
            timeout
        ))
    }
}

fn extract_eval_value(resp: &Value) -> Result<String, String> {
    if let Some(value) = resp.pointer("/result/result/value") {
        if let Some(text) = value.as_str() {
            return Ok(text.to_string());
        }
        return Ok(value.to_string());
    }
    if let Some(desc) = resp.pointer("/result/result/description") {
        if let Some(text) = desc.as_str() {
            return Ok(text.to_string());
        }
        return Ok(desc.to_string());
    }
    if let Some(err) = resp.get("error") {
        return Err(format!("eval error: {}", err));
    }
    if let Some(err) = resp.pointer("/result/exceptionDetails") {
        return Err(format!("eval exception: {}", err));
    }
    Err("eval value missing".to_string())
}
