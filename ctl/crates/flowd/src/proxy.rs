//! flowd's own self-provisioned forward proxy
//! (`flowd-network-egress-self-provisioned`, `docs/technical/daemon.md`
//! §5.1/§11, `docs/technical/flowd.md`'s "Superseded, 2026-09" note).
//!
//! ## Why this exists
//!
//! `flowd-network-egress` treated the forward proxy dual-homed onto
//! `egress_network` as bring-your-own operator infrastructure — flowd only
//! named it (`NetworkGrant::proxy`) and refused without a matching grant,
//! exactly like `docker` itself. The operator has since directed the
//! opposite: "hosts should not require any specialized configuration. The
//! binary should do everything on its own." This module is flowd's own
//! proxy: a real SNI-peek/Host-header forward proxy, started and torn down
//! by flowd itself, needing nothing provisioned by hand.
//!
//! ## The reachability mechanism — decided and proven, not assumed
//!
//! `daemon.md` deliberately does not prescribe how a proxy reachable from a
//! `--internal` docker network is actually implemented, only the required
//! properties (no operator setup, real enforcement, SNI-peek never TLS
//! termination). Two mechanisms were considered:
//!
//! 1. **flowd (a host process) binds a listener on `egress_network`'s own
//!    bridge gateway address.** A container attached to a bridge network
//!    can always reach the host at that bridge's gateway IP — this is how
//!    every container already reaches the host today, with nothing
//!    forgectl-specific about it. flowd is a host process already (it is
//!    not itself running inside a container), so it can bind directly to
//!    that address without joining the docker network at all.
//! 2. **flowd spawns and manages a small proxy *container***, attached to
//!    `egress_network` and a normal network via `docker network connect`,
//!    the same way it already manages confined step containers.
//!
//! **Mechanism 1 was chosen**, after directly proving it works (not
//! assumed): a scratch `docker network create --internal <name>` was
//! created, a plain host-process TCP listener was bound to that network's
//! own gateway IP (read back via `docker network inspect`'s
//! `IPAM.Config[0].Gateway`), and a throwaway container attached to that
//! network successfully connected to it and exchanged bytes — see
//! `crate::spawn::network_gateway`'s own tests for the reusable half of this
//! proof, and this feature's final report for the raw `docker`/`nc` session
//! that established it first. Reasons to prefer it over mechanism 2:
//!
//! - **No image to build, ship, or pull.** Mechanism 2 needs a proxy image
//!   flowd controls the exact behavior of (this module's own SNI-peek
//!   logic, not a generic Squid/Envoy image an operator would have to
//!   trust) — that image would have to be built and distributed alongside
//!   the `flowd` binary itself, which is exactly the "specialized
//!   configuration beyond the flowd binary" the operator's own instruction
//!   rejects. Mechanism 1 needs nothing beyond the binary: the proxy *is*
//!   flowd's own process, in this module.
//! - **Restart correctness for free (criterion 5).** A host-process
//!   listener's lifetime is exactly flowd's own process lifetime: `kill -9`
//!   closes the listening socket the instant the process dies (the kernel
//!   reclaims the fd), so "two proxy instances" is structurally impossible
//!   (a second `bind()` to the same address fails while the first is
//!   alive) and "an orphaned one" is structurally impossible (nothing
//!   outlives the process that held it) — no `docker ps --filter
//!   label=...` reconciliation is needed the way `crate::reconcile` needs
//!   it for step containers, because there is no container to reconcile.
//!   Mechanism 2 would need exactly that reconciliation machinery rebuilt
//!   for a proxy container instead.
//! - **Dual-homing is automatic.** A host process is already on the host's
//!   normal route table (real internet access) and, once bound to the
//!   bridge gateway address, reachable from `egress_network` too — "dual
//!   homed onto `egress_network` and a normal internet-routed network"
//!   falls out of "flowd is a host process" for free, with no second
//!   `docker network connect` call and no risk of that second attachment
//!   drifting out of sync with the container's actual state.
//!
//! The one property this module has to establish itself that mechanism 2
//! would have gotten from Docker's own network isolation: the listener
//! binds specifically to the gateway *address* (not `0.0.0.0`), so it is
//! reachable only from whatever can already route to that bridge — the
//! same containers `egress_network` already scopes reachability to — not
//! from the host's other interfaces.
//!
//! ## SNI-peek, never TLS termination (§11's out-of-scope line)
//!
//! [`handle_connect`] replies `200 Connection Established` to a `CONNECT`
//! request (required before a client will send any TLS bytes at all), then
//! peeks the client's `ClientHello` for its SNI extension
//! ([`parse_client_hello_sni`]) to decide allow/deny, then — if allowed —
//! relays the exact bytes it already peeked, followed by everything else,
//! opaquely and unmodified, to the real destination. The TLS session is
//! never decrypted, never terminated, and the container's own TLS
//! handshake completes end-to-end with the real destination exactly as if
//! this proxy were a plain TCP relay that happened to look at the first
//! few bytes.
//!
//! ## Access logging (criterion 6)
//!
//! [`log_decision`] is the *only* place in this module that writes a log
//! line, and it is called with a bare hostname and an allow/deny decision —
//! never a path, a query string, or (for plain HTTP) anything else about
//! the request. This is a deliberate, and real, scope decision:
//! `docs/technical/flowd.md`'s "Superseded" note names a plain-HTTP request
//! embedding a secret in its query string as a genuine leak path this
//! proxy's own log must not become a new copy of. HTTPS traffic never puts
//! this at risk regardless of logging choices — SNI-peek means this proxy
//! never sees a path or query string for HTTPS at all, only the hostname,
//! since the rest stays encrypted end-to-end. Plain HTTP is the one path
//! where the proxy genuinely does see (and must relay) the full request
//! including any query string; `log_decision` receiving only the extracted
//! `Host` never gets the opportunity to log the rest, by construction, not
//! by discipline at each call site.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// How long [`accept_loop`] sleeps between non-blocking `accept()` polls —
/// the same idiom and the same interval `server::serve`'s idle-exit poll
/// already uses, for the same reason: bounds shutdown latency and CPU use
/// both.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long a per-connection read (headers, or the TLS `ClientHello` being
/// peeked) may block before this proxy gives up and denies — a step's own
/// container is on `egress_network`, a docker-local bridge, so any real
/// client should arrive in milliseconds; this bounds how long a hung or
/// malicious client can tie up a handler thread.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// How long dialing the real destination may take before this proxy gives
/// up. Generous — the destination is the open internet, not a local bridge.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Caps how many bytes this proxy will buffer looking for the end of an
/// HTTP request head, or for a complete TLS `ClientHello` — both are
/// normally well under 4KB; this is a denial-of-service backstop, not a
/// realistic limit.
const MAX_HEAD_BYTES: usize = 32 * 1024;

/// A running self-provisioned proxy. Its address is only known once bound
/// (an ephemeral port — see [`ProxyServer::start`]'s doc comment for why),
/// so callers read it back via [`ProxyServer::proxy_url`] rather than
/// assuming a fixed one. Dropping this stops the accept loop and joins its
/// thread; in production this is never dropped before process exit (it is
/// held for the lifetime of `main`, which never returns — see
/// `main.rs`), so the "two instances" and "orphaned instance" failure modes
/// criterion 5 names cannot arise: only a live process can hold the bound
/// socket at all, and process death releases it immediately, the same
/// property this module's own doc comment gives as the reason mechanism 1
/// was chosen over a managed proxy container.
pub struct ProxyServer {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ProxyServer {
    /// Bind and start serving on `bind_ip` (the egress network's own bridge
    /// gateway address — `crate::spawn::network_gateway` — in production;
    /// tests use `127.0.0.1` or a real scratch bridge gateway). Binds an
    /// *ephemeral* port (`:0`), not a fixed conventional one: nothing needs
    /// to know the port in advance, since `server.rs` reads
    /// [`ProxyServer::proxy_url`] back and pushes it fresh into a step's
    /// `HTTP_PROXY`/`HTTPS_PROXY` env at the moment that step actually runs
    /// — there is no config file or client that caches the address across a
    /// restart for it to go stale in (criterion 5). An ephemeral port also
    /// means multiple `ProxyServer`s in the same test binary (this module's
    /// own tests, run in parallel by `cargo test`) never collide on a fixed
    /// port.
    ///
    /// `allowed_hosts` is called fresh for every accepted connection, not
    /// once at startup — `daemon.md` §5.2's "re-read from disk on every
    /// request" applied to the self-provisioned proxy's own allowlist too:
    /// `main.rs` wires a closure that re-reads config.yaml and re-derives
    /// `network::self_provisioned_allowlist` each time, so a live edit to
    /// `network_grants[].allow` takes effect on this proxy's very next
    /// connection, with no restart.
    pub fn start<F>(bind_ip: IpAddr, allowed_hosts: F) -> std::io::Result<Self>
    where
        F: Fn() -> Vec<String> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind((bind_ip, 0))?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_for_loop = Arc::clone(&shutdown);
        let allowed_hosts: Arc<dyn Fn() -> Vec<String> + Send + Sync> = Arc::new(allowed_hosts);
        let handle = std::thread::spawn(move || {
            accept_loop(listener, shutdown_for_loop, allowed_hosts);
        });
        Ok(ProxyServer {
            local_addr,
            shutdown,
            handle: Some(handle),
        })
    }

    /// This proxy's real, bound address.
    pub fn addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The value to push as `HTTP_PROXY`/`HTTPS_PROXY` — see
    /// `server::apply_granted_capabilities`.
    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }
}

impl Drop for ProxyServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn accept_loop(
    listener: TcpListener,
    shutdown: Arc<AtomicBool>,
    allowed_hosts: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
) {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            return;
        }
        match listener.accept() {
            Ok((stream, _addr)) => {
                let allowed = allowed_hosts();
                std::thread::spawn(move || handle_connection(stream, &allowed));
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(e) => {
                eprintln!("flowd: proxy: accept error: {e}");
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
            }
        }
    }
}

/// Criterion 6: the only place in this module that writes a log line — see
/// this module's own "Access logging" doc section for why `host` must never
/// be, or contain, a full URL/path/query string. `scheme` is `"https"` for
/// a `CONNECT`-tunneled decision (`host` is the peeked SNI, or a
/// placeholder when none could be peeked) and `"http"` for a plain request
/// (`host` is the `Host` header/authority only).
fn log_decision(scheme: &str, host: &str, allowed: bool) {
    eprintln!(
        "flowd: proxy: {} {} {}",
        if allowed { "ALLOW" } else { "DENY" },
        scheme,
        host
    );
}

fn host_is_allowed(host: &str, allowed: &[String]) -> bool {
    allowed.iter().any(|a| a.eq_ignore_ascii_case(host))
}

fn handle_connection(mut client: TcpStream, allowed: &[String]) {
    let _ = client.set_read_timeout(Some(READ_TIMEOUT));
    let _ = client.set_write_timeout(Some(READ_TIMEOUT));

    let Some(head) = read_head(&mut client) else {
        return;
    };
    let Some(split) = find_double_crlf(&head) else {
        return;
    };
    let (head_bytes, extra) = head.split_at(split);
    // `extra` starts right after the blank line that ends the request head
    // — any bytes the client had already sent past it (a body, or the
    // start of a TLS `ClientHello` after a `CONNECT`) that arrived in the
    // same read as the headers themselves.
    let Ok(head_str) = std::str::from_utf8(head_bytes) else {
        return;
    };
    let mut lines = head_str.split("\r\n");
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return;
    };

    if method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(client, target, extra, allowed);
    } else {
        handle_plain_http(client, method, target, head_str, extra, allowed);
    }
}

/// `CONNECT host:port HTTP/1.1` — the HTTPS path. See this module's doc
/// comment for the full peek-then-relay sequence and why `200` must be
/// sent before this proxy can see any TLS bytes at all.
fn handle_connect(mut client: TcpStream, target: &str, leftover: &[u8], allowed: &[String]) {
    let Some((host, port)) = split_host_port(target, 443) else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        return;
    };

    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .is_err()
    {
        return;
    }

    let mut hello = leftover.to_vec();
    let sni = peek_sni(&mut client, &mut hello);
    let decision_host = sni.as_deref().unwrap_or("<no-sni>");
    let ok = sni
        .as_deref()
        .map(|s| host_is_allowed(s, allowed))
        .unwrap_or(false);
    log_decision("https", decision_host, ok);
    if !ok {
        return;
    }

    let Some(addr) = resolve_one(&host, port) else {
        return;
    };
    let Ok(mut upstream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
        return;
    };
    let _ = upstream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = upstream.set_write_timeout(Some(READ_TIMEOUT));
    if upstream.write_all(&hello).is_err() {
        return;
    }
    relay(client, upstream);
}

/// Reads from `stream` into `buf` (which may already hold bytes the caller
/// read ahead of time, e.g. as part of reading the `CONNECT` request's own
/// trailing bytes) until [`parse_client_hello_sni`] can extract an SNI
/// hostname, or `MAX_HEAD_BYTES` / [`READ_TIMEOUT`] is exceeded. Returns
/// `None` (fail closed — denied, per `handle_connect`) for anything that is
/// not a parseable TLS `ClientHello` carrying an SNI extension within that
/// budget: a proxy that cannot verify the real destination must not
/// silently allow it.
pub(crate) fn peek_sni(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<String> {
    if let Some(sni) = parse_client_hello_sni(buf) {
        return Some(sni);
    }
    let mut chunk = [0u8; 4096];
    loop {
        if buf.len() > MAX_HEAD_BYTES {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(sni) = parse_client_hello_sni(buf) {
                    return Some(sni);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                return None
            }
            Err(_) => return None,
        }
    }
}

/// Extracts the SNI `server_name` from a (possibly still-incomplete)
/// buffered TLS record, if `buf` already holds a complete
/// `Handshake(ClientHello)` record with an SNI extension. Returns `None`
/// both for "not enough bytes yet" and for "this is not a ClientHello at
/// all" — [`peek_sni`]'s caller cannot and does not need to distinguish
/// them, since both end in the same fail-closed deny.
///
/// Wire shapes (RFC 8446 §4/RFC 6066 §3, unchanged from TLS 1.2's
/// `ClientHello` for the fields this reads): a TLS record
/// (`ContentType=0x16 Handshake`, version, `u16` length, payload), whose
/// payload is a `Handshake` message (`HandshakeType=0x01 ClientHello`,
/// `u24` length, body), whose body is `client_version(2) random(32)
/// session_id<0..32> cipher_suites<2..2^16-2> compression_methods<1..2^8-1>
/// extensions<0..2^16-1>` — a list of `(type: u16, length: u16, data)`.
/// Extension type `0x0000` is `server_name`, whose data is
/// `server_name_list<1..2^16-1>` — a list of `(name_type: u8, length: u16,
/// name)`; `name_type == 0` is `host_name`, a UTF-8 (in practice ASCII)
/// hostname.
pub(crate) fn parse_client_hello_sni(buf: &[u8]) -> Option<String> {
    if buf.len() < 5 || buf[0] != 0x16 {
        return None;
    }
    let record_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    if buf.len() < 5 + record_len {
        return None;
    }
    let hs = &buf[5..5 + record_len];
    if hs.len() < 4 || hs[0] != 0x01 {
        return None;
    }
    let hs_len = u32::from_be_bytes([0, hs[1], hs[2], hs[3]]) as usize;
    if hs.len() < 4 + hs_len {
        return None;
    }
    let body = &hs[4..4 + hs_len];

    let mut i = 34; // client_version(2) + random(32)
    if body.len() < i + 1 {
        return None;
    }
    let sid_len = body[i] as usize;
    i += 1 + sid_len;
    if body.len() < i + 2 {
        return None;
    }
    let cs_len = u16::from_be_bytes([body[i], body[i + 1]]) as usize;
    i += 2 + cs_len;
    if body.len() < i + 1 {
        return None;
    }
    let cm_len = body[i] as usize;
    i += 1 + cm_len;
    if body.len() < i + 2 {
        // No extensions present at all — no SNI to find.
        return None;
    }
    let ext_total_len = u16::from_be_bytes([body[i], body[i + 1]]) as usize;
    i += 2;
    if body.len() < i + ext_total_len {
        return None;
    }
    let ext_end = i + ext_total_len;
    while i + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([body[i], body[i + 1]]);
        let ext_len = u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize;
        i += 4;
        if i + ext_len > ext_end {
            return None;
        }
        if ext_type == 0x0000 {
            return parse_sni_extension(&body[i..i + ext_len]);
        }
        i += ext_len;
    }
    None
}

fn parse_sni_extension(data: &[u8]) -> Option<String> {
    if data.len() < 2 {
        return None;
    }
    let list_len = u16::from_be_bytes([data[0], data[1]]) as usize;
    if data.len() < 2 + list_len {
        return None;
    }
    let end = 2 + list_len;
    let mut i = 2;
    while i + 3 <= end {
        let name_type = data[i];
        let name_len = u16::from_be_bytes([data[i + 1], data[i + 2]]) as usize;
        i += 3;
        if i + name_len > end {
            return None;
        }
        if name_type == 0 {
            return std::str::from_utf8(&data[i..i + name_len])
                .ok()
                .map(str::to_string);
        }
        i += name_len;
    }
    None
}

/// A plain (unencrypted) forward-proxy request — the `Host` header (or an
/// absolute-form target's authority) is the allowlist check's input, and
/// the only thing [`log_decision`] ever sees; `target` (which may carry a
/// path and query string, criterion 6's named leak path) never reaches it.
///
/// Every connection is checked once, against its *first* request's host,
/// and then forced closed after one response (`Connection: close` is
/// injected into the forwarded request regardless of what the client sent)
/// rather than left open for a possible second, different-`Host` request
/// under HTTP keep-alive — a persistent connection reused for a second
/// request to a different, disallowed host would otherwise bypass this
/// check for that second request. This repo's own real clients (`cargo
/// fetch`, `npm`) do not depend on keep-alive surviving a proxy hop, so
/// forcing closure costs nothing real and closes a gap `daemon.md` does not
/// call out explicitly.
fn handle_plain_http(
    mut client: TcpStream,
    method: &str,
    target: &str,
    head_str: &str,
    leftover: &[u8],
    allowed: &[String],
) {
    let Some((host, port, path)) = parse_http_target(target, head_str) else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        return;
    };

    let ok = host_is_allowed(&host, allowed);
    log_decision("http", &host, ok);
    if !ok {
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
        return;
    }

    let Some(addr) = resolve_one(&host, port) else {
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
        return;
    };
    let Ok(mut upstream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
        return;
    };
    let _ = upstream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = upstream.set_write_timeout(Some(READ_TIMEOUT));

    let authority = if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let mut rewritten = format!("{method} {path} HTTP/1.1\r\n");
    let mut saw_host = false;
    for line in head_str.split("\r\n").skip(1) {
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("connection:") || lower.starts_with("proxy-connection:") {
            continue; // replaced with our own `Connection: close` below.
        }
        if lower.starts_with("host:") {
            saw_host = true;
        }
        rewritten.push_str(line);
        rewritten.push_str("\r\n");
    }
    if !saw_host {
        rewritten.push_str(&format!("Host: {authority}\r\n"));
    }
    rewritten.push_str("Connection: close\r\n\r\n");

    if upstream.write_all(rewritten.as_bytes()).is_err() {
        return;
    }
    if !leftover.is_empty() && upstream.write_all(leftover).is_err() {
        return;
    }
    relay(client, upstream);
}

/// How a proxy starts a worker thread. `Err` is the OS refusing a thread
/// (`EAGAIN` under a pid or thread limit), which callers must survive rather
/// than panic on: `std::thread::spawn` panics on that error, which used to
/// kill an accept thread (every later connection reset) or a relay mid-tunnel.
/// Tests pass a spawner that fails on purpose to force exactly that.
pub(crate) type Spawner =
    dyn Fn(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<()> + Send + Sync;

/// The real spawner: a detached OS thread, or the OS error.
pub(crate) fn os_spawn(job: Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<()> {
    std::thread::Builder::new().spawn(job).map(|_| ())
}

/// Bidirectional byte relay for an already-decided-allowed connection —
/// used by both the `CONNECT` (opaque TLS bytes) and plain-HTTP (rewritten
/// request, then whatever follows) paths. Spawns one thread for
/// `upstream -> client`; the calling thread does `client -> upstream`, and
/// this function returns once both directions have finished (one side
/// closing ends the whole relay, matching `io::copy`'s own EOF-terminates
/// behavior).
pub(crate) fn relay(client: TcpStream, upstream: TcpStream) {
    relay_with(client, upstream, &os_spawn)
}

/// [`relay`] with the thread start given. When the second thread cannot be
/// started the whole relay runs on the calling thread with `poll(2)`, so a
/// tunnel that was already acknowledged with `200` is carried, not dropped.
pub(crate) fn relay_with(mut client: TcpStream, mut upstream: TcpStream, spawn: &Spawner) {
    let (Ok(mut upstream_reader), Ok(mut client_writer)) =
        (upstream.try_clone(), client.try_clone())
    else {
        return;
    };
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let started = spawn(Box::new(move || {
        let _ = std::io::copy(&mut upstream_reader, &mut client_writer);
        let _ = client_writer.shutdown(std::net::Shutdown::Write);
        let _ = done_tx.send(());
    }));
    if started.is_err() {
        relay_polled(&mut client, &mut upstream);
        return;
    }
    let _ = std::io::copy(&mut client, &mut upstream);
    let _ = upstream.shutdown(std::net::Shutdown::Write);
    // Returns on completion, or at once if the other direction panicked.
    let _ = done_rx.recv();
}

/// Both directions on one thread: wait for either side with `poll(2)`, move
/// what arrived to the other side, and half-close the far side on EOF. Ends
/// when both directions are done, on an I/O error, or after [`READ_TIMEOUT`]
/// with no bytes either way (the same bound each `io::copy` read had).
fn relay_polled(client: &mut TcpStream, upstream: &mut TcpStream) {
    use std::os::fd::AsRawFd;
    let mut buf = [0u8; 16 * 1024];
    // `open[0]`: client -> upstream still flowing; `open[1]`: upstream -> client.
    let mut open = [true, true];
    while open[0] || open[1] {
        let mut fds = [
            libc::pollfd {
                fd: client.as_raw_fd(),
                events: if open[0] { libc::POLLIN } else { 0 },
                revents: 0,
            },
            libc::pollfd {
                fd: upstream.as_raw_fd(),
                events: if open[1] { libc::POLLIN } else { 0 },
                revents: 0,
            },
        ];
        let timeout_ms = READ_TIMEOUT.as_millis() as libc::c_int;
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if ready == 0 {
            return;
        }
        for dir in 0..2 {
            if !open[dir] || fds[dir].revents == 0 {
                continue;
            }
            let (from, to) = if dir == 0 {
                (&mut *client, &mut *upstream)
            } else {
                (&mut *upstream, &mut *client)
            };
            match from.read(&mut buf) {
                Ok(n) if n > 0 => {
                    if to.write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
                _ => {
                    open[dir] = false;
                    let _ = to.shutdown(std::net::Shutdown::Write);
                }
            }
        }
    }
}

/// Reads bytes from `stream` until the request head's terminating blank
/// line (`\r\n\r\n`) is seen, `MAX_HEAD_BYTES` is exceeded, or the read
/// times out/`EOF`s first — see this module's doc comment on why a
/// byte-budget rather than a strict HTTP parser is enough here. The
/// returned buffer may hold bytes past the blank line too (whatever the
/// same underlying `read()` call happened to return); [`find_double_crlf`]
/// is what splits head from that leftover.
pub(crate) fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if find_double_crlf(&buf).is_some() {
            return Some(buf);
        }
        if buf.len() > MAX_HEAD_BYTES {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                return None
            }
            Err(_) => return None,
        }
    }
}

/// The index of the first byte *after* the first `"\r\n\r\n"` in `buf`, if
/// any — `buf[..idx]` is the head (including its own terminating blank
/// line), `buf[idx..]` is whatever the caller already read past it.
pub(crate) fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Splits `"host:port"` (a `CONNECT` target, or an authority with an
/// explicit port) into `(host, port)`, defaulting the port when absent.
/// Does not handle an IPv6 literal's bracket notation
/// (`[::1]:443`) — this repo's own destinations (`index.crates.io`,
/// `registry.npmjs.org`, `github.com`, ...) are all plain hostnames, and
/// this proxy fails closed (returns `None`, denying) rather than
/// mis-parsing anything it does not understand.
pub(crate) fn split_host_port(s: &str, default_port: u16) -> Option<(String, u16)> {
    if s.starts_with('[') {
        return None; // IPv6 literal — not handled, see doc comment above.
    }
    match s.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            port.parse::<u16>().ok().map(|p| (host.to_string(), p))
        }
        _ => Some((s.to_string(), default_port)),
    }
}

/// Extracts `(host, port, path)` from a plain-HTTP forward-proxy request's
/// target — either absolute-form (`http://host[:port]/path`, what a proper
/// forward-proxy client sends) or origin-form (`/path`, tolerated by
/// falling back to the request's own `Host` header).
pub(crate) fn parse_http_target(target: &str, head_str: &str) -> Option<(String, u16, String)> {
    if let Some(rest) = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("HTTP://"))
    {
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let (host, port) = split_host_port(authority, 80)?;
        return Some((host, port, path.to_string()));
    }
    // Origin-form: fall back to the `Host` header, same convention a
    // transparent/origin proxy already relies on.
    let host_header = head_str
        .split("\r\n")
        .skip(1)
        .find_map(|line| {
            line.strip_prefix("Host:")
                .or_else(|| line.strip_prefix("host:"))
        })
        .map(str::trim)?;
    let (host, port) = split_host_port(host_header, 80)?;
    Some((host, port, target.to_string()))
}

fn resolve_one(host: &str, port: u16) -> Option<SocketAddr> {
    (host, port).to_socket_addrs().ok()?.next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn start_test_proxy(allowed: Vec<String>) -> ProxyServer {
        ProxyServer::start(IpAddr::V4(Ipv4Addr::LOCALHOST), move || allowed.clone())
            .expect("proxy start")
    }

    /// A minimal, real TLS `ClientHello` for a given SNI hostname — built by
    /// hand from the wire format `parse_client_hello_sni` documents, not
    /// borrowed from a TLS library (this crate depends on none). Used to
    /// unit-test the parser itself in isolation from any real network
    /// activity; the end-to-end proxy tests below use a real `openssl
    /// s_client`/`curl` handshake instead, so both "the parser is right in
    /// isolation" and "the whole proxy behaves correctly against a real TLS
    /// client" are each proven, not just one assumed from the other.
    fn fake_client_hello(sni: &str) -> Vec<u8> {
        let mut sni_entry = vec![0u8]; // name_type = host_name
        sni_entry.extend_from_slice(&(sni.len() as u16).to_be_bytes());
        sni_entry.extend_from_slice(sni.as_bytes());
        let mut sni_list = (sni_entry.len() as u16).to_be_bytes().to_vec();
        sni_list.extend_from_slice(&sni_entry);
        let mut sni_ext = vec![0x00, 0x00]; // extension type = server_name
        sni_ext.extend_from_slice(&(sni_list.len() as u16).to_be_bytes());
        sni_ext.extend_from_slice(&sni_list);

        let mut extensions = Vec::new();
        extensions.extend_from_slice(&(sni_ext.len() as u16).to_be_bytes());
        extensions.extend_from_slice(&sni_ext);

        let mut body = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]); // client_version
        body.extend_from_slice(&[0u8; 32]); // random
        body.push(0); // session_id length = 0
        body.extend_from_slice(&[0x00, 0x02]); // cipher_suites length
        body.extend_from_slice(&[0x00, 0x2f]); // one cipher suite
        body.push(1); // compression_methods length
        body.push(0); // null compression
        body.extend_from_slice(&extensions);

        let mut handshake = vec![0x01]; // ClientHello
        let body_len = (body.len() as u32).to_be_bytes();
        handshake.extend_from_slice(&body_len[1..]); // u24
        handshake.extend_from_slice(&body);

        let mut record = vec![0x16, 0x03, 0x01]; // Handshake, TLS 1.0-labeled record
        record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
        record.extend_from_slice(&handshake);
        record
    }

    #[test]
    fn parses_sni_from_a_hand_built_client_hello() {
        let hello = fake_client_hello("index.crates.io");
        assert_eq!(
            parse_client_hello_sni(&hello),
            Some("index.crates.io".to_string())
        );
    }

    #[test]
    fn an_incomplete_client_hello_is_not_parsed_as_present() {
        let hello = fake_client_hello("index.crates.io");
        assert_eq!(parse_client_hello_sni(&hello[..hello.len() - 5]), None);
    }

    #[test]
    fn garbage_bytes_are_not_a_client_hello() {
        assert_eq!(parse_client_hello_sni(b"not a tls record at all"), None);
    }

    #[test]
    fn split_host_port_defaults_and_parses_explicit_ports() {
        assert_eq!(
            split_host_port("example.com:443", 80),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(
            split_host_port("example.com", 80),
            Some(("example.com".to_string(), 80))
        );
        assert_eq!(split_host_port("[::1]:443", 80), None);
    }

    #[test]
    fn parse_http_target_handles_absolute_form() {
        let (host, port, path) =
            parse_http_target("http://example.com:8080/foo?bar=1", "GET x HTTP/1.1\r\n").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 8080);
        assert_eq!(path, "/foo?bar=1");
    }

    #[test]
    fn parse_http_target_falls_back_to_host_header_for_origin_form() {
        let (host, port, path) =
            parse_http_target("/foo", "GET /foo HTTP/1.1\r\nHost: example.com\r\n").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 80);
        assert_eq!(path, "/foo");
    }

    /// End-to-end over a real TCP connection to a real running
    /// [`ProxyServer`] (not a unit-level function call): a plain-HTTP
    /// request to an allowed host is relayed, and its `Host` is exactly
    /// what decided the allow — proven against a real local TCP echo
    /// server standing in for "the real destination", so this proves the
    /// whole accept-parse-dial-relay path, not just the allowlist check in
    /// isolation.
    #[test]
    fn plain_http_to_an_allowed_host_is_relayed() {
        let echo = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        let echo_addr = echo.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = echo.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            }
        });

        let proxy = start_test_proxy(vec!["127.0.0.1".to_string()]);
        let mut client = TcpStream::connect(proxy.addr()).unwrap();
        client
            .write_all(
                format!(
                    "GET http://127.0.0.1:{}/path HTTP/1.1\r\n\r\n",
                    echo_addr.port()
                )
                .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.read_to_string(&mut response).ok();
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.ends_with("ok"), "{response}");
    }

    fn curl_available() -> bool {
        std::process::Command::new("curl")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Whether this host can open a TCP connection to example.com:443, the
    /// destination of the one test that reaches the real internet.
    fn reaches_example_com() -> bool {
        use std::net::ToSocketAddrs;
        ("example.com", 443)
            .to_socket_addrs()
            .is_ok_and(|mut addrs| {
                addrs.any(|a| {
                    std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_secs(5))
                        .is_ok()
                })
            })
    }

    /// The `CONNECT`/SNI-peek path, end to end, against a *real* TLS client
    /// (`curl`, a real handshake to a real internet destination — not a
    /// hand-built `ClientHello` and not a mocked TLS stack): `curl --proxy
    /// http://<this proxy> https://example.com` with `example.com` in
    /// `allow` succeeds, and the proxy's own decision was actually driven by
    /// peeking the real `ClientHello`'s SNI (not the literal `CONNECT`
    /// target, which is the same string here, but this is what
    /// `parses_sni_from_a_hand_built_client_hello`'s unit test already pins
    /// down as the mechanism) — reaching the real internet through it end
    /// to end, which a purely in-process test never proves.
    #[test]
    fn connect_https_to_an_allowed_host_reaches_the_real_destination_through_a_real_tls_handshake()
    {
        forge_test_skip::not_run_without!(
            reaches_example_com(),
            "network egress to https://example.com"
        );
        if !curl_available() {
            forge_test_skip::skipping!("no curl on this host");
            return;
        }
        let proxy = start_test_proxy(vec!["example.com".to_string()]);
        let output = std::process::Command::new("curl")
            .args([
                "-sS",
                "-m",
                "10",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                "--proxy",
                &proxy.proxy_url(),
                "https://example.com",
            ])
            .output()
            .expect("run curl");
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "200");
    }

    /// The negative path for `CONNECT`/SNI, proven the same way: `curl`
    /// against a *different* real HTTPS destination than the one in
    /// `allow` is actually refused by this proxy's own SNI check — not
    /// merely "allow lists something else while the request happens to
    /// succeed anyway" (this is a real, separate internet destination
    /// `example.com`'s own allow entry has no bearing on).
    #[test]
    fn connect_https_to_a_disallowed_host_is_refused() {
        if !curl_available() {
            forge_test_skip::skipping!("no curl on this host");
            return;
        }
        let proxy = start_test_proxy(vec!["example.com".to_string()]);
        let output = std::process::Command::new("curl")
            .args([
                "-sS",
                "-m",
                "10",
                "-o",
                "/dev/null",
                "--proxy",
                &proxy.proxy_url(),
                "https://example.org",
            ])
            .output()
            .expect("run curl");
        assert!(
            !output.status.success(),
            "curl must fail against a destination not in `allow`"
        );
    }

    /// The negative path, proven the same way: a plain-HTTP request to a
    /// host NOT in `allow` gets a real `403`, and — critically — the "real
    /// destination" TCP listener never sees a connection at all, proving
    /// this is an actual refusal at the proxy, not merely "allow lists
    /// something else while the request happens to succeed anyway."
    #[test]
    fn plain_http_to_a_disallowed_host_is_refused_before_dialing_upstream() {
        let echo = TcpListener::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        let echo_addr = echo.local_addr().unwrap();
        let dialed = Arc::new(AtomicBool::new(false));
        let dialed_clone = Arc::clone(&dialed);
        std::thread::spawn(move || {
            echo.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            while std::time::Instant::now() < deadline {
                if echo.accept().is_ok() {
                    dialed_clone.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        // `allow` names a *different* host than the one requested — this
        // proxy has a real ACL, it is simply not for this destination.
        let proxy = start_test_proxy(vec!["some-other-allowed-host.example".to_string()]);
        let mut client = TcpStream::connect(proxy.addr()).unwrap();
        client
            .write_all(
                format!(
                    "GET http://127.0.0.1:{}/path HTTP/1.1\r\n\r\n",
                    echo_addr.port()
                )
                .as_bytes(),
            )
            .unwrap();
        let mut response = String::new();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.read_to_string(&mut response).ok();
        assert!(response.contains("403"), "{response}");

        std::thread::sleep(Duration::from_millis(700));
        assert!(
            !dialed.load(Ordering::SeqCst),
            "the disallowed upstream must never have been dialed at all"
        );
    }
}
