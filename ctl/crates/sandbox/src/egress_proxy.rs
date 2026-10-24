//! `workctl-agent-egress-proxy`: an egress path a caller provisions for
//! itself, with no daemon and no root.
//!
//! The path is two pieces. A docker network created `--internal`, so a
//! container on it has no route off the network and no DNS for outside
//! names. And a CONNECT proxy listening on that network's gateway address
//! on the host, which tunnels only to the hosts it was started with. A
//! container on the network reaches those hosts through the proxy and
//! nothing else: a direct dial has no route, and a CONNECT to any other
//! name is answered 403.
//!
//! [`provision`] binds the two together and returns the [`EgressPlan`]
//! that [`crate::apply_login_profile_confined`] takes. One proxy serves one
//! host set for the life of the process.
//!
//! What this does not stop: the gateway address is the host, so a
//! container can also reach a host service listening on every interface.
//! Closing that needs a firewall rule, which needs root
//! ([`crate::egress::install_egress_rules`]).

use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::egress::EgressPlan;

/// The only port a tunnel may open: the vendor CLIs speak HTTPS.
pub const TUNNEL_PORT: u16 = 443;

/// Label on every network [`ensure_internal_network`] creates.
pub const NETWORK_LABEL: &str = "forge.egress-network";

const HEAD_LIMIT: usize = 8 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Trimmed, lowercased, trailing-dot-free host names, without blanks.
pub fn normalize_hosts(hosts: &[String]) -> BTreeSet<String> {
    hosts
        .iter()
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

/// A stable digest of a host set: FNV-1a over the normalized names.
pub fn policy_digest(hosts: &[String]) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for host in normalize_hosts(hosts) {
        for byte in host.bytes().chain(*b"\n") {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    format!("fnv1a64:{hash:016x}")
}

/// The internal network one host set's containers run on.
pub fn egress_network_name(hosts: &[String]) -> String {
    let digest = policy_digest(hosts);
    format!("forge-egress-{}", digest.trim_start_matches("fnv1a64:"))
}

/// Whether an address is one a tunnel must never reach: the host itself,
/// a private or link-local network, or nothing routable. An allowed name
/// that resolves to one of these is refused, so DNS cannot turn the proxy
/// into a way into the local network.
pub fn restricted_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => restricted_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => restricted_v4(v4),
            None => {
                let first = v6.segments()[0];
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (first & 0xfe00) == 0xfc00
                    || (first & 0xffc0) == 0xfe80
            }
        },
    }
}

fn restricted_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || o[0] == 0
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
}

/// Resolves an allowed name to the addresses a tunnel may dial.
pub type Resolver = dyn Fn(&str, u16) -> Vec<SocketAddr> + Send + Sync;

/// The system resolver, keeping only addresses [`restricted_address`] allows.
pub fn system_resolve(host: &str, port: u16) -> Vec<SocketAddr> {
    (host, port)
        .to_socket_addrs()
        .map(|addrs| addrs.filter(|a| !restricted_address(a.ip())).collect())
        .unwrap_or_default()
}

/// What the proxy decided about one request head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Tunnel to this host on [`TUNNEL_PORT`].
    Tunnel(String),
    /// Refuse with this status line and reason.
    Refuse(&'static str, String),
}

/// Decide a request head against `allowed`. Only `CONNECT host:443` to an
/// allowed name is tunnelled; a plain request, another port, an address
/// literal or an unlisted name is refused.
pub fn decide(head: &str, allowed: &BTreeSet<String>) -> Decision {
    let line = head.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Decision::Refuse("400 Bad Request", "unreadable request".into());
    };
    if !method.eq_ignore_ascii_case("CONNECT") {
        return Decision::Refuse(
            "403 Forbidden",
            format!("{method} is refused: only CONNECT tunnels leave this network"),
        );
    }
    let Some((host, port)) = target.rsplit_once(':') else {
        return Decision::Refuse("400 Bad Request", format!("{target} names no port"));
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if port.parse::<u16>().ok() != Some(TUNNEL_PORT) {
        return Decision::Refuse("403 Forbidden", format!("{host}:{port} is not port 443"));
    }
    if !allowed.contains(&host) {
        return Decision::Refuse("403 Forbidden", format!("{host} is not an egress host"));
    }
    Decision::Tunnel(host)
}

/// A running CONNECT proxy for one host set. Dropping it stops accepting.
pub struct EgressProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl EgressProxy {
    /// Listen on an ephemeral port of `bind` and tunnel to `hosts` only,
    /// resolved by [`system_resolve`].
    pub fn start(bind: IpAddr, hosts: &[String]) -> Result<Self, String> {
        Self::start_with(bind, hosts, Arc::new(system_resolve))
    }

    /// [`EgressProxy::start`] with the resolver injected, so a test can name
    /// a local listener without touching DNS.
    pub fn start_with(
        bind: IpAddr,
        hosts: &[String],
        resolve: Arc<Resolver>,
    ) -> Result<Self, String> {
        let allowed = Arc::new(normalize_hosts(hosts));
        if allowed.is_empty() {
            return Err("an egress proxy needs at least one host".into());
        }
        let listener = TcpListener::bind((bind, 0))
            .map_err(|e| format!("cannot listen for the egress proxy on {bind}: {e}"))?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let accept = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let allowed = Arc::clone(&allowed);
                let resolve = Arc::clone(&resolve);
                std::thread::spawn(move || handle(conn, &allowed, &*resolve));
            }
        });
        Ok(Self {
            addr,
            stop,
            accept: Some(accept),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so it sees the flag.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
    }
}

fn read_head(conn: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            return Some((String::from_utf8_lossy(&buf).into_owned(), rest));
        }
        if buf.len() > HEAD_LIMIT {
            return None;
        }
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn refuse(conn: &mut TcpStream, status: &str, reason: &str) {
    eprintln!("egress-proxy: deny: {reason}");
    let body = format!("{reason}\n");
    let _ = write!(
        conn,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn handle(mut conn: TcpStream, allowed: &BTreeSet<String>, resolve: &Resolver) {
    let _ = conn.set_read_timeout(Some(IO_TIMEOUT));
    let _ = conn.set_write_timeout(Some(IO_TIMEOUT));
    let Some((head, rest)) = read_head(&mut conn) else {
        return;
    };
    let host = match decide(&head, allowed) {
        Decision::Tunnel(host) => host,
        Decision::Refuse(status, reason) => return refuse(&mut conn, status, &reason),
    };
    let upstream = resolve(&host, TUNNEL_PORT)
        .into_iter()
        .find_map(|a| TcpStream::connect_timeout(&a, IO_TIMEOUT).ok());
    let Some(mut upstream) = upstream else {
        return refuse(
            &mut conn,
            "502 Bad Gateway",
            &format!("{host} is unreachable"),
        );
    };
    if conn
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .is_err()
        || (!rest.is_empty() && upstream.write_all(&rest).is_err())
    {
        return;
    }
    let _ = conn.set_read_timeout(None);
    let _ = conn.set_write_timeout(None);
    splice(conn, upstream);
}

fn splice(a: TcpStream, b: TcpStream) {
    let (Ok(mut a2), Ok(mut b2)) = (a.try_clone(), b.try_clone()) else {
        return;
    };
    let (mut a, mut b) = (a, b);
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut a2, &mut b2);
        let _ = b2.shutdown(Shutdown::Write);
    });
    let _ = std::io::copy(&mut b, &mut a);
    let _ = a.shutdown(Shutdown::Write);
    let _ = up.join();
}

/// Read the gateway of an internal network from `docker network inspect`
/// JSON, refusing a network that could route around the proxy.
pub fn internal_gateway(name: &str, inspect_json: &str) -> Result<IpAddr, String> {
    let v: serde_json::Value = serde_json::from_str(inspect_json)
        .map_err(|e| format!("cannot read docker network {name}: {e}"))?;
    let net = v.get(0).unwrap_or(&v);
    if net.get("Internal").and_then(|i| i.as_bool()) != Some(true) {
        return Err(format!(
            "docker network {name} is not internal, so it routes around the egress proxy. \
             Remove it (`docker network rm {name}`) and retry."
        ));
    }
    if net.get("Driver").and_then(|d| d.as_str()) != Some("bridge") {
        return Err(format!("docker network {name} is not a bridge network"));
    }
    net.pointer("/IPAM/Config")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("Gateway").and_then(|g| g.as_str()))
        .filter_map(|g| g.parse::<IpAddr>().ok())
        .find(|g| g.is_ipv4())
        .ok_or_else(|| format!("docker network {name} has no IPv4 gateway"))
}

fn docker(args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("docker")
        .args(args)
        .output()
        .map_err(|e| format!("cannot run docker: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Create `name` as an internal bridge network if it does not exist, and
/// return its gateway: the host address the proxy listens on.
pub fn ensure_internal_network(name: &str) -> Result<IpAddr, String> {
    let inspect = match docker(&["network", "inspect", name]) {
        Ok(json) => json,
        Err(_) => {
            let label = format!("{NETWORK_LABEL}=1");
            if let Err(e) = docker(&[
                "network",
                "create",
                "--internal",
                "--driver",
                "bridge",
                "--label",
                &label,
                name,
            ]) {
                // A concurrent caller may have created it first.
                if !e.contains("already exists") {
                    return Err(format!("cannot create docker network {name}: {e}"));
                }
            }
            docker(&["network", "inspect", name])
                .map_err(|e| format!("cannot inspect docker network {name}: {e}"))?
        }
    };
    internal_gateway(name, &inspect)
}

/// An egress path ready for a container: the network to put it on and the
/// plan that binds it to the proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedEgress {
    pub network: String,
    pub plan: EgressPlan,
}

type Running = HashMap<String, (ProvisionedEgress, EgressProxy)>;

/// The internal network and running proxy for `hosts`, started once per
/// process and reused. Restarted if the network was recreated with another
/// gateway.
pub fn provision(hosts: &[String]) -> Result<ProvisionedEgress, String> {
    static RUNNING: OnceLock<Mutex<Running>> = OnceLock::new();
    let network = egress_network_name(hosts);
    let gateway = ensure_internal_network(&network)?;
    let mut running = RUNNING
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some((p, _)) = running.get(&network) {
        if p.plan.proxy.ip() == gateway {
            return Ok(p.clone());
        }
    }
    let proxy = EgressProxy::start(gateway, hosts)?;
    let p = ProvisionedEgress {
        network: network.clone(),
        plan: EgressPlan {
            policy_digest: policy_digest(hosts),
            proxy: proxy.addr(),
            // Nothing answers DNS here: an internal network resolves no
            // outside name, and the proxy resolves on the container's behalf.
            dns: gateway,
        },
    };
    running.insert(network, (p.clone(), proxy));
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(h: &[&str]) -> Vec<String> {
        h.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_connect_to_an_allowed_host_on_443_is_tunnelled() {
        let allowed = normalize_hosts(&hosts(&["API.Example.com."]));
        let d = |h: &str| decide(h, &allowed);
        assert_eq!(
            d("CONNECT api.example.com:443 HTTP/1.1\r\n"),
            Decision::Tunnel("api.example.com".into())
        );
        assert!(matches!(
            d("CONNECT evil.example:443 HTTP/1.1"),
            Decision::Refuse("403 Forbidden", _)
        ));
        assert!(matches!(
            d("CONNECT api.example.com:22 HTTP/1.1"),
            Decision::Refuse("403 Forbidden", _)
        ));
        assert!(matches!(
            d("CONNECT 1.1.1.1:443 HTTP/1.1"),
            Decision::Refuse("403 Forbidden", _)
        ));
        assert!(matches!(
            d("GET http://api.example.com/ HTTP/1.1"),
            Decision::Refuse("403 Forbidden", _)
        ));
        assert!(matches!(d(""), Decision::Refuse("400 Bad Request", _)));
    }

    #[test]
    fn local_addresses_are_never_dialled() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "172.17.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(restricted_address(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "160.79.104.10", "2606:4700::1111"] {
            assert!(!restricted_address(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn the_digest_and_network_name_follow_the_host_set_not_its_spelling() {
        let a = hosts(&["b.example", "A.example"]);
        let b = hosts(&["a.example", "b.example."]);
        assert_eq!(policy_digest(&a), policy_digest(&b));
        assert_eq!(egress_network_name(&a), egress_network_name(&b));
        assert_ne!(policy_digest(&a), policy_digest(&hosts(&["a.example"])));
        assert!(egress_network_name(&a).starts_with("forge-egress-"));
    }

    #[test]
    fn only_an_internal_bridge_network_is_accepted() {
        let ok = r#"[{"Driver":"bridge","Internal":true,"IPAM":{"Config":[{"Subnet":"172.25.0.0/16","Gateway":"172.25.0.1"}]}}]"#;
        assert_eq!(
            internal_gateway("n", ok).unwrap(),
            "172.25.0.1".parse::<IpAddr>().unwrap()
        );
        let open = ok.replace("\"Internal\":true", "\"Internal\":false");
        assert!(internal_gateway("n", &open)
            .unwrap_err()
            .contains("not internal"));
        let overlay = ok.replace("bridge", "overlay");
        assert!(internal_gateway("n", &overlay).is_err());
        let no_gw = r#"[{"Driver":"bridge","Internal":true,"IPAM":{"Config":[]}}]"#;
        assert!(internal_gateway("n", no_gw)
            .unwrap_err()
            .contains("gateway"));
    }

    /// A listener that answers `pong` to whoever connects, standing in for
    /// an allowed upstream.
    fn pong_upstream() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let mut c = c;
                let _ = c.write_all(b"pong");
            }
        });
        addr
    }

    fn fake_resolver(upstream: SocketAddr) -> Arc<Resolver> {
        Arc::new(move |host: &str, _| {
            if host == "allowed.test" {
                vec![upstream]
            } else {
                Vec::new()
            }
        })
    }

    fn ask(proxy: SocketAddr, request: &str) -> String {
        let mut s = TcpStream::connect(proxy).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 512];
        while !String::from_utf8_lossy(&out).contains("pong") {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[test]
    fn the_proxy_tunnels_an_allowed_host_and_refuses_the_rest() {
        let proxy = EgressProxy::start_with(
            "127.0.0.1".parse().unwrap(),
            &hosts(&["allowed.test"]),
            fake_resolver(pong_upstream()),
        )
        .unwrap();
        let ok = ask(proxy.addr(), "CONNECT allowed.test:443 HTTP/1.1\r\n\r\n");
        assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
        assert!(ok.ends_with("pong"), "{ok}");
        let denied = ask(proxy.addr(), "CONNECT other.test:443 HTTP/1.1\r\n\r\n");
        assert!(denied.starts_with("HTTP/1.1 403"), "{denied}");
        assert!(
            denied.contains("other.test is not an egress host"),
            "{denied}"
        );
        assert!(EgressProxy::start("127.0.0.1".parse().unwrap(), &[]).is_err());
    }

    /// The test plan, for real: a container on the internal network reaches
    /// an allowed host through the proxy, is refused another, and has no
    /// route for a direct dial. The upstream is a local listener the
    /// injected resolver names, so the test needs no internet.
    #[test]
    fn a_container_on_the_internal_network_leaves_only_through_the_proxy() {
        if !crate::docker_available() {
            forge_test_skip::skipping!("no docker on this host");
            return;
        }
        let name = format!("forge-egress-test-{}", std::process::id());
        let gateway = ensure_internal_network(&name).unwrap();
        struct Rm(String);
        impl Drop for Rm {
            fn drop(&mut self) {
                let _ = docker(&["network", "rm", &self.0]);
            }
        }
        let _rm = Rm(name.clone());
        let proxy = EgressProxy::start_with(
            gateway,
            &hosts(&["allowed.test"]),
            fake_resolver(pong_upstream()),
        )
        .unwrap();
        let p = proxy.addr();
        let script = format!(
            "printf 'CONNECT allowed.test:443 HTTP/1.1\\r\\n\\r\\n' | nc -w 3 {ip} {port}; echo; \
             printf 'CONNECT other.test:443 HTTP/1.1\\r\\n\\r\\n' | nc -w 3 {ip} {port}; echo; \
             if nc -w 2 1.1.1.1 443 </dev/null; then echo direct=open; else echo direct=refused; fi",
            ip = p.ip(),
            port = p.port()
        );
        let out = docker(&[
            "run",
            "--rm",
            "--network",
            &name,
            "busybox:1.36",
            "sh",
            "-c",
            &script,
        ])
        .unwrap();
        assert!(out.contains("200 Connection Established"), "{out}");
        assert!(out.contains("pong"), "{out}");
        assert!(out.contains("other.test is not an egress host"), "{out}");
        assert!(out.contains("direct=refused"), "{out}");
    }

    /// The same check against the real internet with [`provision`]: the
    /// claude agent image reaches `api.anthropic.com` and nothing else.
    /// Run by hand: `cargo test -p forge-sandbox real_egress -- --ignored`.
    #[test]
    #[ignore = "needs internet, docker and the forge-agent-claude image"]
    fn real_egress_reaches_only_the_claude_hosts() {
        let claude = hosts(&[
            "api.anthropic.com",
            "console.anthropic.com",
            "platform.claude.com",
        ]);
        let egress = provision(&claude).unwrap();
        let proxy = format!("http://{}", egress.plan.proxy);
        let script = "curl -sS -m 10 -o /dev/null -w 'allowed=%{http_code}\\n' https://api.anthropic.com/v1/messages; \
                      curl -sS -m 10 -o /dev/null https://example.com 2>&1; echo other=$?; \
                      curl -sS -m 5 --noproxy '*' -o /dev/null https://1.1.1.1 2>&1; echo direct=$?";
        let out = docker(&[
            "run",
            "--rm",
            "--network",
            &egress.network,
            "-e",
            &format!("HTTPS_PROXY={proxy}"),
            "--entrypoint",
            "sh",
            "forge-agent-claude",
            "-c",
            script,
        ])
        .unwrap();
        eprintln!("{out}");
        assert!(out.contains("allowed=4"), "{out}");
        assert!(out.contains("403"), "{out}");
        assert!(!out.contains("other=0"), "{out}");
        assert!(!out.contains("direct=0"), "{out}");
    }
}
