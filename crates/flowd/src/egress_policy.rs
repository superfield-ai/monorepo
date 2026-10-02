//! `egress-policy-proxy`: one proxy listener per active egress policy.
//!
//! ## Identity comes from the listener, never from the client
//!
//! Each distinct [`EgressPolicy`] gets its own listener, keyed by the
//! policy's digest ([`PolicyProxies::ensure`]). A container is handed the
//! address of exactly one listener (`forge_sandbox::egress`), and the
//! listener applies the policy it was started with. Nothing the client
//! sends (headers, `Proxy-Authorization`, a digest in a custom header)
//! selects or changes the policy.
//!
//! ## Connect-time checks
//!
//! After the hostname passes the allowlist, the name is resolved again for
//! this connection (no cache). Every returned address must be a public one,
//! unless the policy lists the host in `allow_private`. The socket is then
//! opened to one of the addresses that was just checked, so the answer
//! cannot change between the check and the connect. For `CONNECT`, the TLS
//! SNI must equal the `CONNECT` host, so an allowed SNI cannot ride a
//! tunnel to a different host.
//!
//! ## Logging
//!
//! A [`DecisionSink`] receives a hostname and a [`Decision`], nothing else:
//! no address, path, query, header or byte count.

use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::network::NetworkGrant;
use crate::proxy::{
    find_double_crlf, os_spawn, parse_client_hello_sni, parse_http_target, peek_sni, read_head,
    relay_with, split_host_port, Spawner, CONNECT_TIMEOUT, READ_TIMEOUT,
};

const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// What a policy allows. Names are normalised (trimmed, lowercased, sorted,
/// deduplicated) so the digest does not depend on spelling or order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressPolicy {
    allow: Vec<String>,
    allow_private: Vec<String>,
}

fn normalise(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = names
        .iter()
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty() && !n.chars().any(|c| c.is_control()))
        .collect();
    out.sort();
    out.dedup();
    out
}

impl EgressPolicy {
    pub fn new(allow: &[String], allow_private: &[String]) -> Self {
        EgressPolicy {
            allow: normalise(allow),
            allow_private: normalise(allow_private),
        }
    }

    pub fn from_grant(grant: &NetworkGrant) -> Self {
        Self::new(&grant.allow, &grant.allow_private)
    }

    /// `sha256:<hex>` over the canonical form of both lists.
    pub fn digest(&self) -> String {
        let mut canon = String::from("allow\n");
        for n in &self.allow {
            canon.push_str(n);
            canon.push('\n');
        }
        canon.push_str("private\n");
        for n in &self.allow_private {
            canon.push_str(n);
            canon.push('\n');
        }
        let d = ring::digest::digest(&ring::digest::SHA256, canon.as_bytes());
        let hex: String = d.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        format!("sha256:{hex}")
    }

    fn host_allowed(&self, host: &str) -> bool {
        let h = host.to_ascii_lowercase();
        self.allow.contains(&h)
    }

    fn private_allowed(&self, host: &str) -> bool {
        let h = host.to_ascii_lowercase();
        self.allow_private.contains(&h)
    }
}

/// The only facts a proxy log may carry about a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    DenyHost,
    DenyAddress,
    DenyUnresolved,
}

impl Decision {
    pub fn as_str(&self) -> &'static str {
        match self {
            Decision::Allow => "allow",
            Decision::DenyHost => "deny-host",
            Decision::DenyAddress => "deny-address",
            Decision::DenyUnresolved => "deny-unresolved",
        }
    }
}

/// Receives hostname and decision, nothing more.
pub trait DecisionSink: Send + Sync {
    fn record(&self, host: &str, decision: Decision);
}

/// One log line: `flowd: egress-proxy: <decision> <host>`. A hostname with
/// characters outside the DNS alphabet is replaced, so a client cannot
/// inject log lines.
pub fn format_log_line(host: &str, decision: Decision) -> String {
    let clean = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    format!(
        "flowd: egress-proxy: {} {}",
        decision.as_str(),
        if clean { host } else { "<invalid-host>" }
    )
}

pub struct StderrSink;

impl DecisionSink for StderrSink {
    fn record(&self, host: &str, decision: Decision) {
        eprintln!("{}", format_log_line(host, decision));
    }
}

/// Name resolution, called once per connection.
pub trait Resolver: Send + Sync {
    fn resolve(&self, host: &str, port: u16) -> Vec<IpAddr>;
}

pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> Vec<IpAddr> {
        (host, port)
            .to_socket_addrs()
            .map(|it| it.map(|a| a.ip()).collect())
            .unwrap_or_default()
    }
}

/// Opens the upstream socket to an address that already passed the checks.
pub trait Dialer: Send + Sync {
    fn dial(&self, addr: SocketAddr) -> std::io::Result<TcpStream>;
}

pub struct SystemDialer;

impl Dialer for SystemDialer {
    fn dial(&self, addr: SocketAddr) -> std::io::Result<TcpStream> {
        TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
    }
}

/// The collaborators every listener shares.
#[derive(Clone)]
pub struct EgressEnv {
    pub resolver: Arc<dyn Resolver>,
    pub dialer: Arc<dyn Dialer>,
    pub sink: Arc<dyn DecisionSink>,
}

impl EgressEnv {
    pub fn system() -> Self {
        EgressEnv {
            resolver: Arc::new(SystemResolver),
            dialer: Arc::new(SystemDialer),
            sink: Arc::new(StderrSink),
        }
    }
}

/// Why an address must not be dialed unless the policy allows it, if any.
pub fn restricted_address(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => restricted_v4(v4),
        IpAddr::V6(v6) => restricted_v6(v6),
    }
}

fn restricted_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let o = ip.octets();
    if ip.is_loopback() {
        Some("loopback")
    } else if ip.is_unspecified() {
        Some("unspecified")
    } else if ip.is_link_local() {
        Some("link-local or metadata")
    } else if ip.is_private() {
        Some("private")
    } else if o[0] == 100 && (o[1] & 0xc0) == 64 {
        Some("shared address space")
    } else if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        Some("protocol assignments")
    } else if o[0] == 198 && (o[1] & 0xfe) == 18 {
        Some("benchmarking")
    } else if ip.is_documentation() {
        Some("documentation")
    } else if ip.is_multicast() || ip.is_broadcast() || o[0] >= 240 {
        Some("multicast or reserved")
    } else {
        None
    }
}

fn restricted_v6(ip: Ipv6Addr) -> Option<&'static str> {
    let s = ip.segments();
    if let Some(v4) = ip.to_ipv4_mapped() {
        return restricted_v4(v4).or(Some("ipv4-mapped"));
    }
    if ip.is_loopback() {
        Some("loopback")
    } else if ip.is_unspecified() {
        Some("unspecified")
    } else if (s[0] & 0xfe00) == 0xfc00 {
        Some("unique local or metadata")
    } else if (s[0] & 0xffc0) == 0xfe80 {
        Some("link-local")
    } else if ip.is_multicast() {
        Some("multicast")
    } else if s[0] == 0x2001 && s[1] == 0x0db8 {
        Some("documentation")
    } else if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        // NAT64: judge the embedded IPv4 address.
        let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        restricted_v4(v4).map(|_| "nat64 of a restricted address")
    } else if s[0] == 0x2002 {
        let v4 = Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
        restricted_v4(v4).map(|_| "6to4 of a restricted address")
    } else {
        None
    }
}

/// Resolve `host` now and apply the address rules. Returns the addresses
/// that may be dialed, or the denial. Every address must pass: a mixed
/// answer is refused.
fn resolve_checked(
    env: &EgressEnv,
    policy: &EgressPolicy,
    host: &str,
    port: u16,
) -> Result<Vec<IpAddr>, Decision> {
    let ips = env.resolver.resolve(host, port);
    if ips.is_empty() {
        return Err(Decision::DenyUnresolved);
    }
    if !policy.private_allowed(host) && ips.iter().any(|ip| restricted_address(*ip).is_some()) {
        return Err(Decision::DenyAddress);
    }
    Ok(ips)
}

fn dial_checked(env: &EgressEnv, ips: &[IpAddr], port: u16) -> Option<TcpStream> {
    for ip in ips {
        if let Ok(s) = env.dialer.dial(SocketAddr::new(*ip, port)) {
            let _ = s.set_read_timeout(Some(READ_TIMEOUT));
            let _ = s.set_write_timeout(Some(READ_TIMEOUT));
            return Some(s);
        }
    }
    None
}

/// One listener serving exactly one policy.
pub struct PolicyProxy {
    digest: String,
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    /// Set by the accept thread as it exits, so tests can prove retirement
    /// without connecting to a freed (and possibly rebound) port.
    #[cfg(test)]
    exited: Arc<AtomicBool>,
}

impl PolicyProxy {
    pub fn start(bind_ip: IpAddr, policy: EgressPolicy, env: EgressEnv) -> std::io::Result<Self> {
        Self::start_with_spawner(bind_ip, policy, env, Arc::new(os_spawn))
    }

    /// [`PolicyProxy::start`] with the worker-thread start given, so a test
    /// can make the OS refuse a thread at a chosen moment.
    fn start_with_spawner(
        bind_ip: IpAddr,
        policy: EgressPolicy,
        env: EgressEnv,
        spawn: Arc<Spawner>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind((bind_ip, 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let digest = policy.digest();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&shutdown);
        let policy = Arc::new(policy);
        #[cfg(test)]
        let exited = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let exited_flag = Arc::clone(&exited);
        let handle = std::thread::Builder::new().spawn(move || loop {
            if flag.load(Ordering::SeqCst) {
                #[cfg(test)]
                exited_flag.store(true, Ordering::SeqCst);
                return;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    // The OS can refuse a thread (`EAGAIN` under a pid or
                    // thread limit). `std::thread::spawn` panics on that,
                    // which killed this accept thread and reset every later
                    // connection: the empty CONNECT reply of
                    // `connect_requires_the_sni_to_match_the_connect_host`.
                    // Refuse this one connection by name and keep accepting.
                    let mut refusal = stream.try_clone().ok();
                    let (policy, env, worker_spawn) =
                        (Arc::clone(&policy), env.clone(), Arc::clone(&spawn));
                    let started = spawn(Box::new(move || {
                        handle_connection(stream, &policy, &env, &*worker_spawn)
                    }));
                    if started.is_err() {
                        if let Some(c) = refusal.as_mut() {
                            let _ = c.write_all(
                                b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n",
                            );
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(ACCEPT_POLL_INTERVAL)
                }
                Err(_) => std::thread::sleep(ACCEPT_POLL_INTERVAL),
            }
        })?;
        Ok(PolicyProxy {
            digest,
            addr,
            shutdown,
            handle: Some(handle),
            #[cfg(test)]
            exited,
        })
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn proxy_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for PolicyProxy {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// The set of running listeners, one per active policy digest.
pub struct PolicyProxies {
    bind_ip: IpAddr,
    env: EgressEnv,
    proxies: Mutex<HashMap<String, PolicyProxy>>,
}

impl PolicyProxies {
    pub fn new(bind_ip: IpAddr, env: EgressEnv) -> Self {
        PolicyProxies {
            bind_ip,
            env,
            proxies: Mutex::new(HashMap::new()),
        }
    }

    /// The listener for `policy`, started if it is not running yet. Equal
    /// policies share one listener.
    pub fn ensure(&self, policy: &EgressPolicy) -> std::io::Result<SocketAddr> {
        let digest = policy.digest();
        let mut map = self.proxies.lock().unwrap();
        if let Some(p) = map.get(&digest) {
            return Ok(p.addr());
        }
        let p = PolicyProxy::start(self.bind_ip, policy.clone(), self.env.clone())?;
        let addr = p.addr();
        map.insert(digest, p);
        Ok(addr)
    }

    pub fn addr_of(&self, digest: &str) -> Option<SocketAddr> {
        self.proxies.lock().unwrap().get(digest).map(|p| p.addr())
    }

    /// Test-only: the exit flag of the listener for `digest`, to be read
    /// after the policy is retired.
    #[cfg(test)]
    fn exit_flag(&self, digest: &str) -> Option<Arc<AtomicBool>> {
        self.proxies
            .lock()
            .unwrap()
            .get(digest)
            .map(|p| Arc::clone(&p.exited))
    }

    pub fn active_digests(&self) -> Vec<String> {
        let mut v: Vec<String> = self.proxies.lock().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    /// Make the running set equal to the policies of the self-provisioned
    /// grants (`proxy: None`): start missing listeners, stop the rest.
    /// Returns the digests now active.
    pub fn sync_from_grants(&self, grants: &[NetworkGrant]) -> std::io::Result<Vec<String>> {
        let wanted: Vec<EgressPolicy> = grants
            .iter()
            .filter(|g| g.proxy.is_none())
            .map(EgressPolicy::from_grant)
            .collect();
        let digests: Vec<String> = wanted.iter().map(|p| p.digest()).collect();
        for p in &wanted {
            self.ensure(p)?;
        }
        let mut map = self.proxies.lock().unwrap();
        map.retain(|d, _| digests.contains(d));
        drop(map);
        let mut out = digests;
        out.sort();
        out.dedup();
        Ok(out)
    }
}

fn handle_connection(
    mut client: TcpStream,
    policy: &EgressPolicy,
    env: &EgressEnv,
    spawn: &Spawner,
) {
    let _ = client.set_read_timeout(Some(READ_TIMEOUT));
    let _ = client.set_write_timeout(Some(READ_TIMEOUT));
    let Some(head) = read_head(&mut client) else {
        return;
    };
    let Some(split) = find_double_crlf(&head) else {
        return;
    };
    let (head_bytes, extra) = head.split_at(split);
    let Ok(head_str) = std::str::from_utf8(head_bytes) else {
        return;
    };
    let mut parts = head_str
        .split("\r\n")
        .next()
        .unwrap_or("")
        .split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return;
    };
    if method.eq_ignore_ascii_case("CONNECT") {
        handle_connect(client, target, extra, policy, env, spawn);
    } else {
        handle_plain(
            client,
            method,
            target,
            head_str,
            extra,
            &Shared { policy, env, spawn },
        );
    }
}

fn handle_connect(
    mut client: TcpStream,
    target: &str,
    leftover: &[u8],
    policy: &EgressPolicy,
    env: &EgressEnv,
    spawn: &Spawner,
) {
    let Some((host, port)) = split_host_port(target, 443) else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        return;
    };
    if !policy.host_allowed(&host) {
        env.sink.record(&host, Decision::DenyHost);
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
        return;
    }
    let ips = match resolve_checked(env, policy, &host, port) {
        Ok(ips) => ips,
        Err(d) => {
            env.sink.record(&host, d);
            let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
            return;
        }
    };
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .is_err()
    {
        return;
    }
    let mut hello = leftover.to_vec();
    let sni = peek_sni(&mut client, &mut hello).or_else(|| parse_client_hello_sni(&hello));
    if sni.as_deref().map(str::to_ascii_lowercase) != Some(host.to_ascii_lowercase()) {
        // Missing SNI, or an SNI that names a different host than CONNECT.
        env.sink
            .record(sni.as_deref().unwrap_or(&host), Decision::DenyHost);
        return;
    }
    let Some(mut upstream) = dial_checked(env, &ips, port) else {
        return;
    };
    env.sink.record(&host, Decision::Allow);
    if upstream.write_all(&hello).is_err() {
        return;
    }
    relay_with(client, upstream, spawn);
}

/// What every connection handler shares: the policy it enforces, the
/// resolver/dialer/sink, and how it may start threads.
struct Shared<'a> {
    policy: &'a EgressPolicy,
    env: &'a EgressEnv,
    spawn: &'a Spawner,
}

fn handle_plain(
    mut client: TcpStream,
    method: &str,
    target: &str,
    head_str: &str,
    leftover: &[u8],
    shared: &Shared<'_>,
) {
    let Shared { policy, env, spawn } = *shared;
    let Some((host, port, path)) = parse_http_target(target, head_str) else {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        return;
    };
    let forbidden = b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n";
    if !policy.host_allowed(&host) {
        env.sink.record(&host, Decision::DenyHost);
        let _ = client.write_all(forbidden);
        return;
    }
    let ips = match resolve_checked(env, policy, &host, port) {
        Ok(ips) => ips,
        Err(d) => {
            env.sink.record(&host, d);
            let _ = client.write_all(forbidden);
            return;
        }
    };
    let Some(mut upstream) = dial_checked(env, &ips, port) else {
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n");
        return;
    };
    env.sink.record(&host, Decision::Allow);
    let mut rewritten = format!("{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    for line in head_str.split("\r\n").skip(1) {
        let lower = line.to_ascii_lowercase();
        if line.is_empty()
            || lower.starts_with("host:")
            || lower.starts_with("connection:")
            || lower.starts_with("proxy-")
        {
            continue;
        }
        rewritten.push_str(line);
        rewritten.push_str("\r\n");
    }
    rewritten.push_str("Connection: close\r\n\r\n");
    if upstream.write_all(rewritten.as_bytes()).is_err() {
        return;
    }
    if !leftover.is_empty() && upstream.write_all(leftover).is_err() {
        return;
    }
    relay_with(client, upstream, spawn);
}

#[cfg(test)]
#[path = "egress_policy_tests.rs"]
mod tests;
