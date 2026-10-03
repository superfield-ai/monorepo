//! `revoke-everywhere-wiring`: the network transport for revocation orders.
//!
//! A node serves its authority on an opt-in TCP listener. The coordinator
//! connects, and the two sides prove they share a key before anything is
//! believed:
//!
//! 1. the node sends a fresh random nonce (hex, one line);
//! 2. the coordinator sends one line `{"req": "<json>", "mac": "<hex>"}`
//!    where `mac` is HMAC-SHA256 over `nonce || "\n" || req`;
//! 3. the node verifies the mac, acts, and answers one line
//!    `{"reply": "<json>", "mac": "<hex>"}` with a mac over
//!    `"reply\n" || nonce || "\n" || reply`.
//!
//! The key never crosses the wire and an order names a subject, never its
//! value. A reply whose mac does not verify is never believed: an impostor
//! listener cannot produce an acknowledgement. A peer that cannot
//! authenticate gets a refusal and nothing is applied.
//!
//! [`NetTransport`] maps a refused connection or a timeout to
//! [`DeliverError::Unreachable`] and an answered refusal, a bad mac, or an
//! ack short of the order's generation to [`DeliverError::Failed`]. Neither
//! ever yields an acknowledgement.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ring::{hmac, rand::SecureRandom};
use serde::{Deserialize, Serialize};

use crate::revocation::{Ack, DeliverError, Order, Transport};

/// Shortest shared key accepted.
pub const MIN_KEY_BYTES: usize = 16;
const MAX_LINE: u64 = 64 * 1024;

/// What the coordinator asks of a node's authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Apply a revocation order.
    Revoke { order: Order },
    /// Give `kind`/`subject` a freshness lease of `secs` from the node's now.
    Lease {
        kind: String,
        subject: String,
        secs: u64,
    },
    /// A freshness check-in: renew an existing lease by `secs` from now.
    Checkin {
        kind: String,
        subject: String,
        secs: u64,
    },
}

/// What a node's authority answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Reply {
    Ack { ack: Ack },
    Done,
    Refused { reason: String },
}

/// Load a shared key from `path`, refusing a short one.
pub fn read_key(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let mut b = std::fs::read(path).map_err(|e| format!("key file {}: {e}", path.display()))?;
    while b.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
        b.pop();
    }
    if b.len() < MIN_KEY_BYTES {
        return Err(format!(
            "key file {} holds {} bytes, need at least {MIN_KEY_BYTES}",
            path.display(),
            b.len()
        ));
    }
    Ok(b)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn sign(key: &[u8], parts: &[&str]) -> String {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut ctx = hmac::Context::with_key(&k);
    for p in parts {
        ctx.update(p.as_bytes());
        ctx.update(b"\n");
    }
    hex(ctx.sign().as_ref())
}

fn verify(key: &[u8], parts: &[&str], mac: &str) -> bool {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut data = Vec::new();
    for p in parts {
        data.extend_from_slice(p.as_bytes());
        data.push(b'\n');
    }
    unhex(mac).is_some_and(|m| hmac::verify(&k, &data, &m).is_ok())
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    #[serde(default)]
    req: String,
    #[serde(default)]
    reply: String,
    #[serde(default)]
    mac: String,
    #[serde(default)]
    refused: String,
}

fn read_line(r: &mut impl BufRead) -> Result<String, std::io::Error> {
    let mut s = String::new();
    r.by_ref().take(MAX_LINE).read_line(&mut s)?;
    if s.is_empty() {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(s.trim_end().to_string())
}

/// Serve one connection: authenticate, run `handler`, answer. A peer whose
/// mac does not verify is refused and `handler` is never called.
pub fn serve_connection(
    stream: TcpStream,
    key: &[u8],
    io_timeout: Duration,
    handler: &dyn Fn(Request) -> Reply,
) -> Result<(), String> {
    let e = |e: std::io::Error| e.to_string();
    stream.set_read_timeout(Some(io_timeout)).map_err(e)?;
    stream.set_write_timeout(Some(io_timeout)).map_err(e)?;
    let mut nonce = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "no randomness".to_string())?;
    let nonce = hex(&nonce);
    let mut w = stream.try_clone().map_err(e)?;
    writeln!(w, "{nonce}").map_err(e)?;
    let mut r = BufReader::new(stream);
    let line = read_line(&mut r).map_err(e)?;
    let refuse = |w: &mut TcpStream, why: &str| {
        let env = Envelope {
            req: String::new(),
            reply: String::new(),
            mac: String::new(),
            refused: why.to_string(),
        };
        let _ = writeln!(w, "{}", serde_json::to_string(&env).unwrap_or_default());
    };
    let Ok(env) = serde_json::from_str::<Envelope>(&line) else {
        refuse(&mut w, "unauthenticated");
        return Err("malformed request".to_string());
    };
    if !verify(key, &[&nonce, &env.req], &env.mac) {
        refuse(&mut w, "unauthenticated");
        return Err("peer failed authentication".to_string());
    }
    let reply = match serde_json::from_str::<Request>(&env.req) {
        Ok(req) => handler(req),
        Err(err) => Reply::Refused {
            reason: format!("unreadable request: {err}"),
        },
    };
    let reply = serde_json::to_string(&reply).map_err(|e| e.to_string())?;
    let mac = sign(key, &["reply", &nonce, &reply]);
    let out = Envelope {
        req: String::new(),
        reply,
        mac,
        refused: String::new(),
    };
    writeln!(
        w,
        "{}",
        serde_json::to_string(&out).map_err(|e| e.to_string())?
    )
    .map_err(e)
}

/// A running listener. Dropping it stops it.
pub struct Listener {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Listener {
    /// Serve `listener` on a background thread until stopped. The caller
    /// chose the address (opt-in); tests pass a loopback listener on port 0.
    pub fn spawn(
        listener: TcpListener,
        key: Vec<u8>,
        handler: Arc<dyn Fn(Request) -> Reply + Send + Sync>,
    ) -> Result<Listener, String> {
        if key.len() < MIN_KEY_BYTES {
            return Err(format!("key shorter than {MIN_KEY_BYTES} bytes"));
        }
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let key = key.clone();
                        let h = handler.clone();
                        std::thread::spawn(move || {
                            let _ = serve_connection(s, &key, Duration::from_secs(5), &*h);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Ok(Listener {
            addr,
            stop,
            thread: Some(thread),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop accepting and release the port.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Send one request to `addr` and return the authenticated reply.
pub fn send(
    addr: &str,
    key: &[u8],
    req: &Request,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<Reply, DeliverError> {
    let unreachable = |w: String| DeliverError::Unreachable(w);
    let sock = addr
        .to_socket_addrs()
        .map_err(|e| unreachable(format!("{addr}: {e}")))?
        .next()
        .ok_or_else(|| unreachable(format!("{addr}: no address")))?;
    let stream = TcpStream::connect_timeout(&sock, connect_timeout)
        .map_err(|e| unreachable(format!("{addr}: {e}")))?;
    let io = |e: std::io::Error| unreachable(format!("{addr}: {e}"));
    stream.set_read_timeout(Some(io_timeout)).map_err(io)?;
    stream.set_write_timeout(Some(io_timeout)).map_err(io)?;
    let mut w = stream.try_clone().map_err(io)?;
    let mut r = BufReader::new(stream);
    let nonce = read_line(&mut r).map_err(io)?;
    let req_json = serde_json::to_string(req).map_err(|e| DeliverError::Failed(e.to_string()))?;
    let env = Envelope {
        mac: sign(key, &[&nonce, &req_json]),
        req: req_json,
        reply: String::new(),
        refused: String::new(),
    };
    writeln!(
        w,
        "{}",
        serde_json::to_string(&env).map_err(|e| DeliverError::Failed(e.to_string()))?
    )
    .map_err(io)?;
    let line = read_line(&mut r).map_err(io)?;
    let env: Envelope = serde_json::from_str(&line)
        .map_err(|e| DeliverError::Failed(format!("{addr}: unreadable answer: {e}")))?;
    if !env.refused.is_empty() {
        return Err(DeliverError::Failed(format!(
            "{addr} refused: {}",
            env.refused
        )));
    }
    if !verify(key, &["reply", &nonce, &env.reply], &env.mac) {
        return Err(DeliverError::Failed(format!(
            "{addr}: answer failed authentication, not believed"
        )));
    }
    serde_json::from_str(&env.reply)
        .map_err(|e| DeliverError::Failed(format!("{addr}: unreadable reply: {e}")))
}

/// Delivers orders over the authenticated listener. `addr_of` maps a node
/// name to `host:port`; a node with no address is unreachable.
pub struct NetTransport {
    pub addrs: std::collections::BTreeMap<String, String>,
    pub key: Vec<u8>,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
}

impl NetTransport {
    pub fn new(addrs: std::collections::BTreeMap<String, String>, key: Vec<u8>) -> Self {
        NetTransport {
            addrs,
            key,
            connect_timeout: Duration::from_secs(3),
            io_timeout: Duration::from_secs(10),
        }
    }

    /// Send any request to `node`.
    pub fn request(&self, node: &str, req: &Request) -> Result<Reply, DeliverError> {
        let addr = self
            .addrs
            .get(node)
            .ok_or_else(|| DeliverError::Unreachable(format!("no address given for {node}")))?;
        send(addr, &self.key, req, self.connect_timeout, self.io_timeout)
    }
}

impl Transport for NetTransport {
    fn deliver(&self, node: &str, order: &Order) -> Result<Ack, DeliverError> {
        match self.request(
            node,
            &Request::Revoke {
                order: order.clone(),
            },
        )? {
            Reply::Ack { ack }
                if ack.applied_generation >= order.generation && ack.denied_new_use =>
            {
                Ok(ack)
            }
            Reply::Ack { ack } => Err(DeliverError::Failed(format!(
                "short ack from {node}: generation {} (need {}), denied new use {}",
                ack.applied_generation, order.generation, ack.denied_new_use
            ))),
            Reply::Refused { reason } => Err(DeliverError::Failed(reason)),
            Reply::Done => Err(DeliverError::Failed(format!(
                "{node} answered without an ack"
            ))),
        }
    }
}

#[cfg(test)]
#[path = "revocation_net_tests.rs"]
mod revocation_net_tests;
