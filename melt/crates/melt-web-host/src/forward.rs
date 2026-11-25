//! `/api` forwarding on melt-http's client. Bodies stream in both directions.

use std::net::IpAddr;

use melt_http::header::{self, HeaderMap, HeaderName, HeaderValue};
use melt_http::{Client, Method, Request, Response, StatusCode};

/// The 502 body when the upstream gives no answer.
const UNREACHABLE: &str = r#"{"error": "the web host could not reach the API"}"#;
const FORWARDED_FOR: &str = "x-forwarded-for";
/// The headers that belong to one connection and are never passed on.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// The API server.
pub(crate) struct Upstream {
    /// `http://host:port`, with no trailing slash.
    base: String,
    client: Client,
}

impl Upstream {
    /// `None` unless `url` is `http://host:port`, with no user, path or query.
    pub(crate) fn new(url: &str) -> Option<Upstream> {
        let uri: http::Uri = url.parse().ok()?;
        let authority = uri.authority()?.as_str();
        let plain = uri.scheme_str() == Some("http")
            && !authority.contains('@')
            && uri.host().is_some_and(|h| !h.is_empty())
            && uri.port_u16().is_some()
            && matches!(uri.path(), "" | "/")
            && uri.query().is_none()
            && !url.contains('#');
        plain.then(|| Upstream {
            base: format!("http://{authority}"),
            client: Client::builder().build(),
        })
    }

    /// Sends `req` to the upstream with the same method, path, query and body, and answers with what it said. An
    /// answer the host makes itself carries `guards`. The upstream's answer gets none.
    pub(crate) async fn forward(&self, req: Request, guards: &HeaderMap) -> Response {
        let method = req.head.method.clone();
        let allowed = [
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ];
        if !allowed.contains(&method) {
            return guarded(
                melt_http::refusal(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
                guards,
            );
        }
        let target = req.head.uri.path_and_query().map_or("/", |p| p.as_str());
        let url = format!("{}{target}", self.base);
        let mut headers = req.head.headers;
        strip_connection_headers(&mut headers);
        headers.remove(header::HOST);
        if let Some(peer) = req.ctx.peer {
            append_forwarded_for(&mut headers, peer.ip());
        }
        let Ok(mut out) = melt_http::request(method, &url, melt_http::stream(req.body)) else {
            return guarded(unreachable_upstream(), guards);
        };
        *out.headers_mut() = headers;
        match self.client.send(out, Some(&req.ctx)).await {
            Ok(answer) => {
                let (mut head, body) = answer.response.into_parts();
                strip_connection_headers(&mut head.headers);
                let mut res = http::Response::new(melt_http::stream(body));
                *res.status_mut() = head.status;
                *res.headers_mut() = head.headers;
                res
            }
            Err(_) => guarded(unreachable_upstream(), guards),
        }
    }
}

fn guarded(mut res: Response, guards: &HeaderMap) -> Response {
    res.headers_mut().extend(guards.clone());
    res
}

/// Removes the hop-by-hop headers, and the ones `Connection` names as such.
fn strip_connection_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
}

/// Appends the TCP peer to `X-Forwarded-For`, keeping what the caller sent.
fn append_forwarded_for(headers: &mut HeaderMap, peer: IpAddr) {
    let mut list: Vec<u8> = Vec::new();
    for value in headers.get_all(FORWARDED_FOR) {
        list.extend_from_slice(value.as_bytes());
        list.extend_from_slice(b", ");
    }
    list.extend_from_slice(peer.to_string().as_bytes());
    // Every part was a header value or an address, so the join is one too.
    if let Ok(value) = HeaderValue::from_bytes(&list) {
        headers.insert(FORWARDED_FOR, value);
    }
}

fn unreachable_upstream() -> Response {
    let mut res = http::Response::new(melt_http::full(UNREACHABLE));
    *res.status_mut() = StatusCode::BAD_GATEWAY;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    res
}
