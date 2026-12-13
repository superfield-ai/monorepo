//! Outside egress: a native workload reaches a host outside its deployment only through the fastenv relay, whose
//! agent listens on one loopback `listen_port` inside the job for each declared outside endpoint
//! (melt/docs/design/deploy.md, "Egress to an outside host"). [`OutsideEgress`] maps each declared `host:port` to
//! its listen port. A [`Client`](crate::Client) with a map connects a request for a declared host over TCP to
//! `127.0.0.1:<listen_port>`, while the TLS server name, the certificate check, the `Host` header and the pool key
//! stay the URL's real host. A loopback host is sent as before. Any other host is refused before any DNS lookup or
//! connect, so nothing goes direct.
//!
//! The text form is one variable, [`OUTSIDE_EGRESS_VAR`], a comma-separated list of `host:port=listen_port`, for
//! example `login.idp.test:443=18443,graph.api.test:443=18444`. Its host follows the relay's outside endpoint rule
//! (`fastenv::relay::outside_endpoint`): a DNS name of two or more labels whose last label starts with a letter,
//! lowercased. The target is always `127.0.0.1`, because the relay agent binds only there, so the map cannot point a
//! name at any other address (melt/docs/decisions.md, 2026-12-12, outside egress in the client's connector).

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use http::Uri;
use hyper_util::client::legacy::connect::HttpConnector;
use tower_service::Service;

use crate::client::is_loopback_host;

/// The environment variable a native workload's spec `env` sets, and `ClientBuilder::build` reads when the builder
/// was given no map.
pub const OUTSIDE_EGRESS_VAR: &str = "MELT_OUTSIDE_EGRESS";

/// A `MELT_OUTSIDE_EGRESS` entry that does not parse. It names the entry, never a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressError {
    /// The entry as written.
    pub entry: String,
    /// Why it is refused.
    pub reason: String,
}

impl fmt::Display for EgressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{OUTSIDE_EGRESS_VAR} entry {:?}: {}; the form is host:port=listen_port with a DNS name",
            self.entry, self.reason
        )
    }
}

impl std::error::Error for EgressError {}

/// Declared outside hosts, each `host:port` mapped to the relay agent's loopback listen port for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutsideEgress {
    map: BTreeMap<(String, u16), u16>,
}

impl OutsideEgress {
    /// Parse the text form: comma-separated `host:port=listen_port` entries, whitespace around an entry ignored. A
    /// wildcard, an IP literal, a one-label host, a missing or zero port or listen port, a duplicate `host:port` and
    /// an empty entry are refused with the entry named. The host is lowercased.
    pub fn parse(text: &str) -> Result<OutsideEgress, EgressError> {
        let mut map = BTreeMap::new();
        for raw in text.split(',') {
            let entry = raw.trim();
            let bad = |reason: &str| EgressError {
                entry: entry.to_owned(),
                reason: reason.to_owned(),
            };
            if entry.is_empty() {
                return Err(bad("an entry is empty"));
            }
            let Some((key, listen)) = entry.rsplit_once('=') else {
                return Err(bad("the listen port is missing"));
            };
            let listen =
                port(listen).ok_or_else(|| bad("the listen port is a number from 1 to 65535"))?;
            let (host, port) = outside_host(key).map_err(&bad)?;
            if map.insert((host, port), listen).is_some() {
                return Err(bad("this host:port is declared twice"));
            }
        }
        Ok(OutsideEgress { map })
    }

    /// From any key lookup, such as a parsed config. `None` when [`OUTSIDE_EGRESS_VAR`] is unset or empty.
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<OutsideEgress>, EgressError> {
        match get(OUTSIDE_EGRESS_VAR).filter(|s| !s.trim().is_empty()) {
            None => Ok(None),
            Some(text) => OutsideEgress::parse(&text).map(Some),
        }
    }

    /// From this process's environment. `None` when [`OUTSIDE_EGRESS_VAR`] is unset or empty.
    pub fn from_env() -> Result<Option<OutsideEgress>, EgressError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// The loopback listen port declared for `host:port`, if any. `host` is compared lowercased.
    pub fn listen_port(&self, host: &str, port: u16) -> Option<u16> {
        self.map.get(&(host.to_ascii_lowercase(), port)).copied()
    }

    /// Every entry as `(host, port, listen_port)`, in order of host and port.
    pub fn entries(&self) -> impl Iterator<Item = (&str, u16, u16)> {
        self.map.iter().map(|((h, p), l)| (h.as_str(), *p, *l))
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

impl fmt::Display for OutsideEgress {
    /// The text form, which [`OutsideEgress::parse`] reads back.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, (host, port, listen)) in self.entries().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            write!(f, "{host}:{port}={listen}")?;
        }
        Ok(())
    }
}

/// A port from 1 to 65535, written plainly: no sign and no leading zero.
fn port(s: &str) -> Option<u16> {
    match s.parse::<u16>() {
        Ok(p) if p != 0 && !s.starts_with('+') && !s.starts_with('0') => Some(p),
        _ => None,
    }
}

/// The relay's outside endpoint rule (`fastenv::relay::outside_endpoint`), for `host:port`.
fn outside_host(key: &str) -> Result<(String, u16), &'static str> {
    if key.contains('*') {
        return Err("a wildcard names more than one host, and an outside host is exactly one");
    }
    let ip =
        "an IP literal is refused: the relay resolves a name, so an address is never the entry";
    let bare = key.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<IpAddr>().is_ok() || key.parse::<std::net::SocketAddr>().is_ok() {
        return Err(ip);
    }
    let Some((host, p)) = key.rsplit_once(':') else {
        return Err("the port is missing");
    };
    if host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok()
    {
        return Err(ip);
    }
    let p = port(p).ok_or("the port is a number from 1 to 65535")?;
    let host = host.to_ascii_lowercase();
    let dns = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    if !dns {
        return Err("the host is not a plain DNS name");
    }
    let labels: Vec<&str> = host.split('.').collect();
    if !labels
        .last()
        .is_some_and(|l| l.starts_with(|c: char| c.is_ascii_alphabetic()))
    {
        return Err("a host whose last label is numeric reads as an address and is refused");
    }
    if labels.len() < 2 {
        return Err("a one-label host is a local name, not an outside one");
    }
    Ok((host, p))
}

/// Why the connector refused a request before any DNS lookup or connect. `Client::send` turns it into
/// `ClientError::EgressNotDeclared` or `ClientError::Egress`.
#[derive(Debug, Clone)]
pub(crate) enum Refusal {
    /// A map is set and this non-loopback `host:port` is not in it.
    NotDeclared { host: String, port: u16 },
    /// `MELT_OUTSIDE_EGRESS` did not parse, so nothing is sent.
    Malformed(EgressError),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotDeclared { host, port } => {
                write!(f, "{host}:{port} is not a declared outside egress host")
            }
            Refusal::Malformed(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Refusal {}

/// The map a client was built with: none (today's behaviour), a map, or the parse error of the variable.
pub(crate) type Egress = Option<Arc<Result<OutsideEgress, EgressError>>>;

/// Where one request's TCP connection goes.
#[derive(Debug, PartialEq, Eq)]
enum Route {
    /// The URL's own host, as without a map.
    Direct,
    /// The relay agent's loopback listen port for the URL's declared host.
    Relay(u16),
}

fn route(egress: &Egress, dst: &Uri) -> Result<Route, Refusal> {
    let Some(egress) = egress else {
        return Ok(Route::Direct);
    };
    let map = match egress.as_ref() {
        Ok(map) => map,
        Err(e) => return Err(Refusal::Malformed(e.clone())),
    };
    let host = dst.host().unwrap_or_default();
    if is_loopback_host(host) {
        return Ok(Route::Direct);
    }
    let port = dst.port_u16().unwrap_or(match dst.scheme_str() {
        Some("https") => 443,
        _ => 80,
    });
    match map.listen_port(host, port) {
        Some(listen) => Ok(Route::Relay(listen)),
        None => Err(Refusal::NotDeclared {
            host: host.to_ascii_lowercase(),
            port,
        }),
    }
}

/// The connector under `hyper-rustls`: the plain `HttpConnector`, with only its connect target rewritten for a
/// declared outside host. `hyper-rustls` takes the TLS server name from the URI it is given before it calls this
/// connector, and `hyper-util`'s pool keys on that URI too, so both stay the real host's.
#[derive(Clone)]
pub(crate) struct EgressConnector {
    pub(crate) inner: HttpConnector,
    pub(crate) egress: Egress,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl Service<Uri> for EgressConnector {
    type Response = <HttpConnector as Service<Uri>>::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let target = match route(&self.egress, &dst) {
            Ok(Route::Direct) => dst,
            Ok(Route::Relay(listen)) => match format!("http://127.0.0.1:{listen}").parse::<Uri>() {
                Ok(u) => u,
                Err(e) => return Box::pin(async move { Err(e.into()) }),
            },
            Err(refusal) => return Box::pin(async move { Err(refusal.into()) }),
        };
        let connecting = self.inner.call(target);
        Box::pin(async move { connecting.await.map_err(Into::into) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(text: &str) -> EgressError {
        OutsideEgress::parse(text).expect_err(text)
    }

    #[test]
    fn egress_parse_reads_entries_and_lowercases_the_host() {
        let m = OutsideEgress::parse("Login.IDP.test:443=18443, graph.api.test:8443=18444")
            .expect("two entries");
        assert_eq!(m.listen_port("login.idp.test", 443), Some(18443));
        assert_eq!(m.listen_port("LOGIN.idp.test", 443), Some(18443));
        assert_eq!(m.listen_port("graph.api.test", 8443), Some(18444));
        assert_eq!(m.listen_port("graph.api.test", 443), None);
        assert_eq!(
            m.to_string(),
            "graph.api.test:8443=18444,login.idp.test:443=18443"
        );
        assert_eq!(OutsideEgress::parse(&m.to_string()).unwrap(), m);
    }

    #[test]
    fn egress_parse_refuses_each_bad_entry_by_name() {
        for (text, entry, why) in [
            ("*.api.test:443=1", "*.api.test:443=1", "wildcard"),
            ("a.test:443=1,*:443=2", "*:443=2", "wildcard"),
            ("10.0.0.1:443=1", "10.0.0.1:443=1", "IP literal"),
            ("[2001:db8::1]:443=1", "[2001:db8::1]:443=1", "IP literal"),
            ("[::1]:443=1", "[::1]:443=1", "IP literal"),
            ("api.10:443=1", "api.10:443=1", "numeric"),
            // Upper case: the host is folded to lower case before the label count, so loopback's name is refused too.
            ("LOCALHOST:443=1", "LOCALHOST:443=1", "one-label"),
            ("graph:443=1", "graph:443=1", "one-label"),
            ("graph.api.test=1", "graph.api.test=1", "port is missing"),
            (
                "graph.api.test:0=1",
                "graph.api.test:0=1",
                "port is a number",
            ),
            ("graph.api.test:=1", "graph.api.test:=1", "port is a number"),
            (
                "graph.api.test:443",
                "graph.api.test:443",
                "listen port is missing",
            ),
            (
                "graph.api.test:443=",
                "graph.api.test:443=",
                "listen port is a number",
            ),
            (
                "graph.api.test:443=0",
                "graph.api.test:443=0",
                "listen port is a number",
            ),
            (
                "graph.api.test:443=070",
                "graph.api.test:443=070",
                "listen port is a number",
            ),
            (
                "graph.api.test:443=70000",
                "graph.api.test:443=70000",
                "listen port is a number",
            ),
            (
                "a.test:443=1,A.test:443=2",
                "A.test:443=2",
                "declared twice",
            ),
            ("a.test:443=1,,b.test:443=2", "", "empty"),
            ("a.test:443=1,", "", "empty"),
            ("https://a.test:443=1", "https://a.test:443=1", "DNS name"),
            ("a.test/x:443=1", "a.test/x:443=1", "DNS name"),
        ] {
            let e = refused(text);
            assert_eq!(e.entry, entry, "{text}: {e}");
            assert!(e.reason.contains(why), "{text}: {e}");
            let shown = e.to_string();
            assert!(shown.contains(OUTSIDE_EGRESS_VAR), "{shown}");
            assert!(shown.contains(&format!("{entry:?}")), "{shown}");
        }
    }

    #[test]
    fn egress_from_lookup_is_none_when_unset_or_empty() {
        assert_eq!(OutsideEgress::from_lookup(|_| None), Ok(None));
        assert_eq!(OutsideEgress::from_lookup(|_| Some("  ".into())), Ok(None));
        let m = OutsideEgress::from_lookup(|k| {
            (k == OUTSIDE_EGRESS_VAR).then(|| "a.test:443=9".to_owned())
        })
        .unwrap()
        .unwrap();
        assert_eq!(m.listen_port("a.test", 443), Some(9));
        assert!(OutsideEgress::from_lookup(|_| Some("bad".into())).is_err());
    }

    #[test]
    fn egress_route_maps_declared_passes_loopback_and_refuses_the_rest() {
        let map: Egress = Some(Arc::new(OutsideEgress::parse(
            "graph.api.test:443=18444,plain.api.test:80=18445,odd.api.test:8443=18446",
        )));
        let r = |u: &str| route(&map, &u.parse().unwrap());
        assert_eq!(
            r("https://graph.api.test/v1.0/me").unwrap(),
            Route::Relay(18444)
        );
        assert_eq!(
            r("https://GRAPH.api.test:443/").unwrap(),
            Route::Relay(18444)
        );
        assert_eq!(r("http://plain.api.test/x").unwrap(), Route::Relay(18445));
        assert_eq!(
            r("https://odd.api.test:8443/").unwrap(),
            Route::Relay(18446)
        );
        for u in [
            "http://127.0.0.1:9/x",
            "https://localhost/x",
            "http://[::1]:9/",
        ] {
            assert_eq!(r(u).unwrap(), Route::Direct, "{u}");
        }
        for (u, want) in [
            (
                "https://graph.api.test:8443/x?token=1",
                "graph.api.test:8443",
            ),
            (
                "https://other.api.test/secret/path?q=s",
                "other.api.test:443",
            ),
            ("http://graph.api.test/x", "graph.api.test:80"),
            ("https://10.0.0.1/x", "10.0.0.1:443"),
        ] {
            let e = r(u).unwrap_err().to_string();
            assert!(e.starts_with(want), "{u}: {e}");
            assert!(!e.contains("secret") && !e.contains("token"), "{e}");
        }
        assert_eq!(
            route(&None, &"https://any.test/".parse().unwrap()).unwrap(),
            Route::Direct
        );
        let bad: Egress = Some(Arc::new(OutsideEgress::parse("bad")));
        assert!(matches!(
            route(&bad, &"http://127.0.0.1:9/".parse().unwrap()),
            Err(Refusal::Malformed(_))
        ));
    }
}
