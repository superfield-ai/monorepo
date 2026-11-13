//! The client address behind trusted reverse proxies (`docs/design/http.md`, "Client address").
//!
//! A server behind a load balancer sees the balancer as its TCP peer. The balancer names the real client in a
//! forwarding header. Anyone can send that header, so melt reads it only when the peer is a proxy the deployment
//! named, and walks it from the right: each trusted hop is skipped, and the first untrusted address is the client.
//! An address the client wrote further left is never reached. With no trusted proxy, the client is the peer.

use std::net::{IpAddr, SocketAddr};

use http::HeaderMap;

/// Which forwarding header the trusted proxies write. The deployment names one, so a header the proxy passes through
/// untouched cannot be used to forge an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ForwardHeader {
    /// `X-Forwarded-For: client, proxy1, proxy2`. Each proxy appends the address it received the request from.
    #[default]
    XForwardedFor,
    /// RFC 7239 `Forwarded: for=client, for=proxy1`. Only the `for` parameter is read.
    Forwarded,
}

/// A trusted-proxy entry that is not an address or a network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidProxy(pub String);

impl std::fmt::Display for InvalidProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid trusted proxy {:?}: expected an IP address or a network such as 10.0.0.0/8, never /0",
            self.0
        )
    }
}

impl std::error::Error for InvalidProxy {}

/// The proxies whose forwarding header a server believes. Empty by default: no header is read, and the client
/// address is the TCP peer. There is no "trust all": a network of prefix 0 is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedProxies {
    nets: Vec<(IpAddr, u8)>,
    header: ForwardHeader,
}

impl TrustedProxies {
    /// No trusted proxy. The client address is the peer.
    pub fn none() -> TrustedProxies {
        TrustedProxies::default()
    }

    /// Parse addresses (`10.0.0.7`, `::1`) and networks (`10.0.0.0/8`, `fd00::/8`). The header is
    /// [`ForwardHeader::XForwardedFor`] until [`TrustedProxies::header`] changes it.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<TrustedProxies, InvalidProxy> {
        let mut nets = Vec::with_capacity(entries.len());
        for e in entries {
            let raw = e.as_ref().trim();
            let bad = || InvalidProxy(raw.to_string());
            let (addr, prefix) = match raw.split_once('/') {
                Some((a, p)) => (a, Some(p.parse::<u8>().map_err(|_| bad())?)),
                None => (raw, None),
            };
            let ip = addr.parse::<IpAddr>().map_err(|_| bad())?.to_canonical();
            let max = if ip.is_ipv4() { 32 } else { 128 };
            let prefix = prefix.unwrap_or(max);
            if prefix == 0 || prefix > max {
                return Err(bad());
            }
            nets.push((ip, prefix));
        }
        Ok(TrustedProxies {
            nets,
            header: ForwardHeader::default(),
        })
    }

    /// Read `header` from a trusted peer instead of the default `X-Forwarded-For`.
    pub fn header(mut self, header: ForwardHeader) -> TrustedProxies {
        self.header = header;
        self
    }

    pub fn is_empty(&self) -> bool {
        self.nets.is_empty()
    }

    /// Whether `ip` is one of the trusted proxies.
    pub fn trusts(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.nets
            .iter()
            .any(|&(net, prefix)| in_network(ip, net, prefix))
    }

    /// The client address for a request from `peer` with `headers`. An untrusted peer is the client, whatever it
    /// sent. From a trusted peer, the forwarding header is walked right to left past every trusted hop, and the first
    /// untrusted address is the client. A hop that is not an address (`unknown`, an obfuscated name, garbage) stops
    /// the walk at the last trusted hop, so a forged entry never becomes the key. When every hop is trusted, the
    /// left-most is the client.
    pub fn client_address(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let peer = peer.to_canonical();
        if !self.trusts(peer) {
            return peer;
        }
        let hops = match self.header {
            ForwardHeader::XForwardedFor => header_items(headers, "x-forwarded-for"),
            ForwardHeader::Forwarded => header_items(headers, "forwarded")
                .into_iter()
                .filter_map(|element| forwarded_for(&element))
                .collect(),
        };
        let mut client = peer;
        for hop in hops.iter().rev() {
            let Some(ip) = parse_hop(hop) else {
                return client;
            };
            client = ip;
            if !self.trusts(ip) {
                return ip;
            }
        }
        client
    }
}

/// Every comma-separated item of every `name` header line, in order. Header lines repeat in the order sent, and a
/// list across lines reads as one list (RFC 9110, 5.3).
fn header_items(headers: &HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .flat_map(|v| {
            String::from_utf8_lossy(v.as_bytes())
                .split(',')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The `for` value of one RFC 7239 element, unquoted. An element with no `for` names no hop.
fn forwarded_for(element: &str) -> Option<String> {
    element.split(';').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("for")
            .then(|| v.trim().trim_matches('"').to_string())
    })
}

/// One hop as an address: `1.2.3.4`, `1.2.3.4:5678`, `::1`, `[::1]`, or `[::1]:80`.
fn parse_hop(hop: &str) -> Option<IpAddr> {
    let hop = hop.trim();
    if let Ok(ip) = hop.parse::<IpAddr>() {
        return Some(ip.to_canonical());
    }
    if let Ok(sa) = hop.parse::<SocketAddr>() {
        return Some(sa.ip().to_canonical());
    }
    hop.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .and_then(|h| h.parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
}

fn in_network(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let mask = u32::MAX << (32 - u32::from(prefix));
            u32::from(a) & mask == u32::from(n) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let mask = u128::MAX << (128 - u32::from(prefix));
            u128::from(a) & mask == u128::from(n) & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(name: &'static str, values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append(name, v.parse().unwrap());
        }
        h
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn with_no_trusted_proxy_the_header_is_ignored() {
        let t = TrustedProxies::none();
        let h = headers("x-forwarded-for", &["203.0.113.7"]);
        assert_eq!(t.client_address(ip("10.0.0.1"), &h), ip("10.0.0.1"));
    }

    #[test]
    fn an_untrusted_peer_header_is_ignored() {
        let t = TrustedProxies::parse(&["10.0.0.1"]).unwrap();
        let h = headers("x-forwarded-for", &["203.0.113.7"]);
        assert_eq!(t.client_address(ip("198.51.100.4"), &h), ip("198.51.100.4"));
    }

    #[test]
    fn the_right_most_untrusted_hop_is_the_client() {
        let t = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
        // The client forged the left entry; the trusted proxies appended the real one and their own.
        let h = headers("x-forwarded-for", &["1.1.1.1, 203.0.113.7", "10.0.0.2"]);
        assert_eq!(t.client_address(ip("10.0.0.1"), &h), ip("203.0.113.7"));
    }

    #[test]
    fn a_trusted_peer_with_no_header_is_the_client() {
        let t = TrustedProxies::parse(&["10.0.0.1"]).unwrap();
        assert_eq!(
            t.client_address(ip("10.0.0.1"), &HeaderMap::new()),
            ip("10.0.0.1")
        );
    }

    #[test]
    fn garbage_stops_at_the_last_trusted_hop() {
        let t = TrustedProxies::parse(&["10.0.0.0/8"]).unwrap();
        let h = headers("x-forwarded-for", &["203.0.113.7, unknown, 10.0.0.2"]);
        assert_eq!(t.client_address(ip("10.0.0.1"), &h), ip("10.0.0.2"));
    }

    #[test]
    fn forwarded_is_read_only_when_named() {
        let h = {
            let mut h = headers(
                "forwarded",
                &["for=1.1.1.1, for=\"[2001:db8::7]:4711\";proto=https"],
            );
            h.append("x-forwarded-for", "9.9.9.9".parse().unwrap());
            h
        };
        let xff = TrustedProxies::parse(&["127.0.0.1"]).unwrap();
        assert_eq!(xff.client_address(ip("127.0.0.1"), &h), ip("9.9.9.9"));
        let fwd = xff.header(ForwardHeader::Forwarded);
        assert_eq!(fwd.client_address(ip("127.0.0.1"), &h), ip("2001:db8::7"));
    }

    #[test]
    fn ports_brackets_and_mapped_addresses_are_read() {
        let t = TrustedProxies::parse(&["10.0.0.1"]).unwrap();
        let h = headers("x-forwarded-for", &["[2001:db8::1]:80"]);
        assert_eq!(
            t.client_address(ip("::ffff:10.0.0.1"), &h),
            ip("2001:db8::1")
        );
        let h = headers("x-forwarded-for", &["203.0.113.7:5555"]);
        assert_eq!(t.client_address(ip("10.0.0.1"), &h), ip("203.0.113.7"));
    }

    #[test]
    fn trust_all_and_malformed_entries_are_refused() {
        for bad in [
            "0.0.0.0/0",
            "::/0",
            "10.0.0.0/33",
            "proxy.local",
            "10.0.0.0/x",
            "",
        ] {
            assert!(TrustedProxies::parse(&[bad]).is_err(), "{bad}");
        }
        let t = TrustedProxies::parse(&["10.1.0.0/16", "fd00::/8"]).unwrap();
        assert!(t.trusts(ip("10.1.200.3")));
        assert!(!t.trusts(ip("10.2.0.1")));
        assert!(t.trusts(ip("fd12::1")));
        assert!(!TrustedProxies::none().trusts(ip("127.0.0.1")));
    }
}
