//! The validated proxy request object of ADR 0009.
//!
//! The execution guard parses the child's HTTP/1.1 request once, with
//! [`parse`], into a [`ValidatedRequest`] or rejects it. Authorization and
//! upstream reconstruction both consume that object. The original client
//! bytes are never forwarded: [`ValidatedRequest::reconstruct`] builds a new
//! message from the object and injects the credential in the adapter's one
//! declared location.
//!
//! Every ambiguity is a rejection ([`Reject`]), never a guess. A rejection is
//! either [`RejectClass::Ambiguous`] (audit event `rejected_ambiguous_request`)
//! or [`RejectClass::Unsupported`] (an explicit unsupported-client refusal).
//!
//! The type has private fields. Only [`parse`] builds one, so a caller cannot
//! hand core an object that skipped validation.
//!
//! Implemented subset (see `ccsd/docs/adr/0009-proxy-request-contract.md`,
//! "Implementation status"): HTTP/1.1 request parsing, authority agreement,
//! method allowlist, canonical path and query, header rules, framing, a
//! form-field operation selector, and reconstruction. Not implemented: TLS
//! termination, JSON-RPC, GraphQL and SOAP selectors, HTTP/2 upstream, query
//! parameter credential injection, and streaming request bodies.

/// Most bytes of the request line plus headers.
pub const MAX_HEAD_BYTES: usize = 65_536;
/// Most bytes of one request or header line.
pub const MAX_LINE_BYTES: usize = 8_192;
/// Most header fields.
pub const MAX_HEADERS: usize = 100;
/// Most bytes of a path.
pub const MAX_PATH_BYTES: usize = 2_048;
/// Most bytes of a query.
pub const MAX_QUERY_BYTES: usize = 2_048;
/// Most bytes of a selected operation name.
pub const MAX_OPERATION_BYTES: usize = 64;
/// Domain separator of the canonical bytes that policy and audit hash.
pub const CANONICAL_DOMAIN: &[u8] = b"ccsd-validated-request-v1\0";

/// Credential fields that no adapter may allow a client to supply.
const BUILTIN_AUTH_FIELDS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-api-key",
    "api-key",
    "x-auth-token",
];
/// Query parameters that carry a credential in common providers. Rejected
/// from a client because only header injection is implemented.
const BUILTIN_AUTH_QUERY: &[&str] = &["access_token", "api_key", "apikey"];
/// Fields that must appear at most once.
const SINGLETON_FIELDS: &[&str] = &["host", "content-length", "transfer-encoding"];
/// Hop-by-hop fields: removed, never forwarded.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
];
/// Fields a `connection` header may never name, so it cannot strip them.
const PROTECTED_FROM_CONNECTION: &[&str] = &["host", "content-length", "content-type"];

/// How the operation is selected inside the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodySelector {
    /// `application/x-www-form-urlencoded` with exactly one field of this name.
    FormField(String),
}

/// What one provider adapter declares (ADR 0009 table). Operator
/// configuration. Nothing in a request can change it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterSpec {
    pub name: String,
    /// Fixed method allowlist, upper case. Anything else is rejected.
    pub methods: Vec<String>,
    /// The one header the credential is written to, lower case.
    pub auth_header: String,
    /// Written before the credential, for example `Bearer `.
    pub auth_prefix: String,
    /// Further credential fields a client may not supply, lower case.
    pub extra_auth_fields: Vec<String>,
    /// Headers the adapter forbids, lower case.
    pub forbidden_headers: Vec<String>,
    /// Query parameters the adapter forbids, exact names.
    pub forbidden_query_params: Vec<String>,
    /// Body size cap in bytes.
    pub max_body: usize,
    /// Whether an empty path segment such as a trailing slash is allowed.
    pub allow_empty_segments: bool,
    /// Present when the operation is chosen inside the body.
    pub body_selector: Option<BodySelector>,
    /// The operations the adapter allows when a selector is present.
    pub operations: Vec<String>,
}

/// Why a spec cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecError {
    Name,
    Methods,
    AuthHeader,
    Lists,
    BodyCap,
    Selector,
}

impl AdapterSpec {
    /// Checks the spec itself. An invalid spec parses nothing.
    pub fn validate(&self) -> Result<(), SpecError> {
        let token_ok = |s: &str| !s.is_empty() && s.len() <= 64 && s.bytes().all(is_tchar);
        if self.name.is_empty()
            || self.name.len() > 64
            || !self.name.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(SpecError::Name);
        }
        if self.methods.is_empty()
            || self.methods.len() > 16
            || !self
                .methods
                .iter()
                .all(|m| token_ok(m) && m.bytes().all(|b| b.is_ascii_uppercase()))
            || self.methods.iter().any(|m| m == "CONNECT")
        {
            return Err(SpecError::Methods);
        }
        let lower = |s: &String| token_ok(s) && s.bytes().all(|b| !b.is_ascii_uppercase());
        if !lower(&self.auth_header)
            || SINGLETON_FIELDS.contains(&self.auth_header.as_str())
            || HOP_BY_HOP.contains(&self.auth_header.as_str())
            || self.auth_header == "content-type"
            || self.auth_prefix.len() > 32
            || !self.auth_prefix.bytes().all(|b| (0x20..=0x7e).contains(&b))
        {
            return Err(SpecError::AuthHeader);
        }
        if self.extra_auth_fields.len() > 16
            || self.forbidden_headers.len() > 32
            || self.forbidden_query_params.len() > 32
            || !self.extra_auth_fields.iter().all(lower)
            || !self.forbidden_headers.iter().all(lower)
            || !self.forbidden_query_params.iter().all(|s| token_ok(s))
        {
            return Err(SpecError::Lists);
        }
        if self.max_body > 16 * 1024 * 1024 {
            return Err(SpecError::BodyCap);
        }
        match &self.body_selector {
            None => {
                if !self.operations.is_empty() {
                    return Err(SpecError::Selector);
                }
            }
            Some(BodySelector::FormField(f)) => {
                if !token_ok(f)
                    || self.operations.is_empty()
                    || self.operations.len() > 64
                    || !self.operations.iter().all(|o| valid_operation(o))
                {
                    return Err(SpecError::Selector);
                }
            }
        }
        Ok(())
    }

    fn is_auth_field(&self, name: &str) -> bool {
        BUILTIN_AUTH_FIELDS.contains(&name)
            || name == self.auth_header
            || self.extra_auth_fields.iter().any(|f| f == name)
    }
}

/// What the guard knows about the connection, apart from the request bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Connection {
    /// The CONNECT target the child asked for, when the child used a tunnel.
    pub tunnel_target: Option<String>,
    /// The server name of the child's TLS ClientHello.
    pub sni: Option<String>,
}

/// Whether a rejection is an ambiguity or an unsupported client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectClass {
    /// Audit event `rejected_ambiguous_request`.
    Ambiguous,
    /// An explicit unsupported-client refusal with an actionable message.
    Unsupported,
}

macro_rules! rejects {
    ($($name:ident => ($class:ident, $msg:expr)),* $(,)?) => {
        /// Why the guard refused a request. All are final: nothing is guessed.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Reject { $($name),* }
        impl Reject {
            pub fn class(self) -> RejectClass {
                match self { $(Reject::$name => RejectClass::$class),* }
            }
            /// A fixed message for the child. It never echoes request bytes.
            pub fn message(self) -> &'static str {
                match self { $(Reject::$name => $msg),* }
            }
            /// HTTP status code returned to the local client for this rejection.
            pub fn http_status(self) -> u16 {
                match self.class() {
                    RejectClass::Ambiguous => 400,
                    RejectClass::Unsupported => 501,
                }
            }
        }
    };
}

rejects! {
    BadSpec => (Ambiguous, "the adapter declaration is invalid"),
    HeadTooLarge => (Ambiguous, "request head too large"),
    MalformedHead => (Ambiguous, "malformed request head"),
    BareLineEnding => (Ambiguous, "bare CR or LF in request head"),
    ObsoleteFolding => (Ambiguous, "obsolete line folding"),
    TooManyHeaders => (Ambiguous, "too many header fields"),
    BadHeaderName => (Ambiguous, "invalid header name"),
    BadHeaderValue => (Ambiguous, "invalid header value"),
    DuplicateField => (Ambiguous, "duplicate singleton or credential field"),
    ClientCredential => (Ambiguous, "the client supplied a credential field"),
    ClientCredentialQuery => (Ambiguous, "the client supplied a credential query parameter"),
    ForbiddenHeader => (Ambiguous, "header forbidden by the adapter"),
    ForbiddenQueryParam => (Ambiguous, "query parameter forbidden by the adapter"),
    ConnectionNamesProtected => (Ambiguous, "connection header names a protected field"),
    MethodNotAllowed => (Ambiguous, "method not allowed by the adapter"),
    BadTarget => (Ambiguous, "invalid request target"),
    BadAuthority => (Ambiguous, "invalid authority"),
    AuthorityMismatch => (Ambiguous, "authority sources disagree"),
    MissingSni => (Ambiguous, "tunnel without a matching server name"),
    BadPath => (Ambiguous, "path is not canonical"),
    BadQuery => (Ambiguous, "query is not acceptable"),
    Fragment => (Ambiguous, "fragment in request target"),
    BadContentLength => (Ambiguous, "invalid content-length"),
    ConflictingFraming => (Ambiguous, "content-length with transfer-encoding"),
    BadTransferEncoding => (Ambiguous, "unsupported transfer-encoding"),
    BadChunk => (Ambiguous, "invalid chunked body"),
    Trailers => (Ambiguous, "trailers are not accepted"),
    BodyTooLarge => (Ambiguous, "body above the adapter cap"),
    BodyLengthMismatch => (Ambiguous, "body length does not match its framing"),
    TrailingBytes => (Ambiguous, "bytes after the request"),
    NoOperation => (Ambiguous, "no operation selected in the body"),
    MultipleOperations => (Ambiguous, "more than one operation selected"),
    OperationNotAllowed => (Ambiguous, "operation not allowed by the adapter"),
    BadOperationBody => (Ambiguous, "body cannot be read by the bounded selector"),
    UnsupportedProtocol => (Unsupported, "only HTTP/1.1 is supported: use an HTTP/1.1 client"),
    UnsupportedUpgrade => (Unsupported, "Upgrade, WebSocket and h2c are not supported"),
    UnsupportedExpect => (Unsupported, "Expect is not supported: disable Expect: 100-continue"),
    UnsupportedConnect => (Unsupported, "CONNECT inside a tunnel is not supported"),
    UnsupportedMethod => (Unsupported, "extension methods are not supported"),
}

/// Why a message could not be reconstructed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconstructError {
    /// The credential is empty, too long or has bytes that could inject a header.
    BadCredential,
}

/// A request that passed every check of ADR 0009. Fields are private.
#[derive(Clone, PartialEq, Eq)]
pub struct ValidatedRequest {
    adapter: String,
    host: String,
    port: u16,
    method: String,
    path: String,
    query: Option<String>,
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
    operation: Option<String>,
    auth_header: String,
    auth_prefix: String,
}

impl std::fmt::Debug for ValidatedRequest {
    /// Prints the semantic operation. Header values and the body are not shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidatedRequest")
            .field("adapter", &self.adapter)
            .field("authority", &self.authority())
            .field("method", &self.method)
            .field("path", &self.path)
            .field("operation", &self.operation)
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

impl ValidatedRequest {
    pub fn adapter(&self) -> &str {
        &self.adapter
    }
    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }
    /// `host:port`, the string policy destinations are matched against.
    pub fn authority(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
    pub fn method(&self) -> &str {
        &self.method
    }
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }
    pub fn operation(&self) -> Option<&str> {
        self.operation.as_deref()
    }
    pub fn body_len(&self) -> usize {
        self.body.len()
    }

    /// Deterministic bytes naming exactly the semantic operation. Policy,
    /// audit and the use-intent hash these bytes. The credential is not part
    /// of them.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        fn put(out: &mut Vec<u8>, b: &[u8]) {
            out.extend_from_slice(&(b.len() as u64).to_be_bytes());
            out.extend_from_slice(b);
        }
        let mut out = CANONICAL_DOMAIN.to_vec();
        put(&mut out, self.adapter.as_bytes());
        put(&mut out, self.host.as_bytes());
        put(&mut out, &self.port.to_be_bytes());
        put(&mut out, self.method.as_bytes());
        put(&mut out, self.path.as_bytes());
        match &self.query {
            Some(q) => {
                out.push(1);
                put(&mut out, q.as_bytes());
            }
            None => out.push(0),
        }
        out.extend_from_slice(&(self.headers.len() as u64).to_be_bytes());
        for (n, v) in &self.headers {
            put(&mut out, n.as_bytes());
            put(&mut out, v);
        }
        put(&mut out, &self.body);
        match &self.operation {
            Some(o) => {
                out.push(1);
                put(&mut out, o.as_bytes());
            }
            None => out.push(0),
        }
        put(&mut out, self.auth_header.as_bytes());
        put(&mut out, self.auth_prefix.as_bytes());
        out
    }

    /// Builds the upstream message from this object alone. The credential is
    /// written to the adapter's declared header and nowhere else. The result
    /// holds the credential: the caller must zeroize it.
    pub fn reconstruct(&self, credential: &[u8]) -> Result<Vec<u8>, ReconstructError> {
        if credential.is_empty()
            || credential.len() > 4096
            || !credential.iter().all(|b| (0x21..=0x7e).contains(b))
        {
            return Err(ReconstructError::BadCredential);
        }
        let mut m = Vec::with_capacity(256 + self.body.len() + credential.len());
        m.extend_from_slice(self.method.as_bytes());
        m.push(b' ');
        m.extend_from_slice(self.path.as_bytes());
        if let Some(q) = &self.query {
            m.push(b'?');
            m.extend_from_slice(q.as_bytes());
        }
        m.extend_from_slice(b" HTTP/1.1\r\nhost: ");
        m.extend_from_slice(self.host.as_bytes());
        if self.port != 443 {
            m.push(b':');
            m.extend_from_slice(self.port.to_string().as_bytes());
        }
        m.extend_from_slice(b"\r\n");
        for (n, v) in &self.headers {
            m.extend_from_slice(n.as_bytes());
            m.extend_from_slice(b": ");
            m.extend_from_slice(v);
            m.extend_from_slice(b"\r\n");
        }
        m.extend_from_slice(self.auth_header.as_bytes());
        m.extend_from_slice(b": ");
        m.extend_from_slice(self.auth_prefix.as_bytes());
        m.extend_from_slice(credential);
        m.extend_from_slice(b"\r\n");
        if !self.body.is_empty() || self.method != "GET" {
            m.extend_from_slice(b"content-length: ");
            m.extend_from_slice(self.body.len().to_string().as_bytes());
            m.extend_from_slice(b"\r\n");
        }
        m.extend_from_slice(b"connection: close\r\n\r\n");
        m.extend_from_slice(&self.body);
        Ok(m)
    }

    /// Re-verifies this request against `spec` after crossing the proxy-to-core
    /// control wire boundary.
    pub fn verify_against_spec(&self, spec: &AdapterSpec) -> Result<(), Reject> {
        spec.validate().map_err(|_| Reject::BadSpec)?;
        if self.adapter != spec.name {
            return Err(Reject::BadSpec);
        }
        if !spec.methods.iter().any(|m| m == &self.method) {
            return Err(Reject::MethodNotAllowed);
        }
        if self.auth_header != spec.auth_header || self.auth_prefix != spec.auth_prefix {
            return Err(Reject::BadSpec);
        }
        if self.body.len() > spec.max_body {
            return Err(Reject::BodyTooLarge);
        }
        let check_path = canonical_path(self.path.as_bytes(), spec.allow_empty_segments)?;
        if check_path != self.path {
            return Err(Reject::BadPath);
        }
        if let Some(q) = &self.query {
            let checked = check_query(q.as_bytes(), spec)?;
            if &checked != q {
                return Err(Reject::BadQuery);
            }
        }
        for (n, _) in &self.headers {
            if spec.is_auth_field(n) {
                return Err(Reject::ClientCredential);
            }
            if spec.forbidden_headers.iter().any(|f| f == n) {
                return Err(Reject::ForbiddenHeader);
            }
        }
        match (&spec.body_selector, &self.operation) {
            (None, None) => {}
            (None, Some(_)) | (Some(_), None) => return Err(Reject::BadOperationBody),
            (Some(_), Some(op)) => {
                if !spec.operations.iter().any(|o| o == op) {
                    return Err(Reject::OperationNotAllowed);
                }
            }
        }
        Ok(())
    }

    /// Canonical CBOR value for the proxy-to-core control wire.
    pub fn to_cbor_value(&self) -> ciborium::Value {
        use ciborium::Value;
        let query = match &self.query {
            Some(q) => Value::Array(vec![Value::Text(q.clone())]),
            None => Value::Array(vec![]),
        };
        let operation = match &self.operation {
            Some(op) => Value::Array(vec![Value::Text(op.clone())]),
            None => Value::Array(vec![]),
        };
        let headers = Value::Array(
            self.headers
                .iter()
                .map(|(n, v)| Value::Array(vec![Value::Text(n.clone()), Value::Bytes(v.clone())]))
                .collect(),
        );
        Value::Array(vec![
            Value::Text(self.adapter.clone()),
            Value::Text(self.host.clone()),
            Value::Integer((self.port as u64).into()),
            Value::Text(self.method.clone()),
            Value::Text(self.path.clone()),
            query,
            headers,
            Value::Bytes(self.body.clone()),
            operation,
            Value::Text(self.auth_header.clone()),
            Value::Text(self.auth_prefix.clone()),
        ])
    }

    /// Decodes and re-validates a [`ValidatedRequest`] from a canonical CBOR
    /// control wire value. Fails closed if any structural invariant is violated.
    pub fn from_cbor_value(val: &ciborium::Value) -> Result<ValidatedRequest, Reject> {
        use ciborium::Value;
        let Value::Array(items) = val else {
            return Err(Reject::MalformedHead);
        };
        let [Value::Text(adapter), Value::Text(host), Value::Integer(port_int), Value::Text(method), Value::Text(path), Value::Array(query_arr), Value::Array(headers_arr), Value::Bytes(body), Value::Array(op_arr), Value::Text(auth_header), Value::Text(auth_prefix)] =
            items.as_slice()
        else {
            return Err(Reject::MalformedHead);
        };
        if adapter.is_empty()
            || adapter.len() > 64
            || !adapter.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(Reject::BadSpec);
        }
        let port_u128 = i128::from(*port_int);
        let port = u16::try_from(port_u128).map_err(|_| Reject::BadAuthority)?;
        if port == 0 {
            return Err(Reject::BadAuthority);
        }
        let auth = Authority::checked(host.clone(), port)?;
        if method.is_empty()
            || method.len() > 16
            || !method
                .bytes()
                .all(|b| is_tchar(b) && b.is_ascii_uppercase())
            || matches!(method.as_str(), "CONNECT" | "TRACE" | "PRI")
        {
            return Err(Reject::MethodNotAllowed);
        }
        let checked_path = canonical_path(path.as_bytes(), true)?;
        if &checked_path != path {
            return Err(Reject::BadPath);
        }
        let query = match query_arr.as_slice() {
            [] => None,
            [Value::Text(q)] => {
                if q.is_empty() || q.len() > MAX_QUERY_BYTES {
                    return Err(Reject::BadQuery);
                }
                for b in q.bytes() {
                    if !(is_unreserved(b)
                        || is_sub_delim(b)
                        || matches!(b, b':' | b'@' | b'/' | b'?'))
                    {
                        return Err(Reject::BadQuery);
                    }
                }
                for pair in q.split('&') {
                    let key = pair.split('=').next().unwrap_or("");
                    if BUILTIN_AUTH_QUERY
                        .iter()
                        .any(|k| key.eq_ignore_ascii_case(k))
                    {
                        return Err(Reject::ClientCredentialQuery);
                    }
                }
                Some(q.clone())
            }
            _ => return Err(Reject::BadQuery),
        };
        if headers_arr.len() > MAX_HEADERS {
            return Err(Reject::TooManyHeaders);
        }
        let mut headers = Vec::with_capacity(headers_arr.len());
        for entry in headers_arr {
            let Value::Array(pair) = entry else {
                return Err(Reject::BadHeaderName);
            };
            let [Value::Text(n), Value::Bytes(v)] = pair.as_slice() else {
                return Err(Reject::BadHeaderName);
            };
            if n.is_empty()
                || n.len() > MAX_LINE_BYTES
                || !n.bytes().all(|b| is_tchar(b) && !b.is_ascii_uppercase())
            {
                return Err(Reject::BadHeaderName);
            }
            if n == "host"
                || n == "content-length"
                || HOP_BY_HOP.contains(&n.as_str())
                || n.starts_with("proxy-")
                || matches!(n.as_str(), "upgrade" | "http2-settings" | "expect")
            {
                return Err(Reject::ForbiddenHeader);
            }
            if BUILTIN_AUTH_FIELDS.contains(&n.as_str()) || n == auth_header {
                return Err(Reject::ClientCredential);
            }
            if v.len() > MAX_LINE_BYTES
                || !v.iter().all(|b| *b == b'\t' || (0x20..=0x7e).contains(b))
            {
                return Err(Reject::BadHeaderValue);
            }
            headers.push((n.clone(), v.clone()));
        }
        if body.len() > crate::MAX_STRING_LEN {
            return Err(Reject::BodyTooLarge);
        }
        let operation = match op_arr.as_slice() {
            [] => None,
            [Value::Text(op)] => {
                if !valid_operation(op) {
                    return Err(Reject::OperationNotAllowed);
                }
                Some(op.clone())
            }
            _ => return Err(Reject::OperationNotAllowed),
        };
        if auth_header.is_empty()
            || auth_header.len() > 64
            || !auth_header
                .bytes()
                .all(|b| is_tchar(b) && !b.is_ascii_uppercase())
            || SINGLETON_FIELDS.contains(&auth_header.as_str())
            || HOP_BY_HOP.contains(&auth_header.as_str())
            || auth_header == "content-type"
            || auth_prefix.len() > 32
            || !auth_prefix.bytes().all(|b| (0x20..=0x7e).contains(&b))
        {
            return Err(Reject::BadSpec);
        }
        Ok(ValidatedRequest {
            adapter: adapter.clone(),
            host: auth.host,
            port: auth.port,
            method: method.clone(),
            path: checked_path,
            query,
            headers,
            body: body.clone(),
            operation,
            auth_header: auth_header.clone(),
            auth_prefix: auth_prefix.clone(),
        })
    }
}

/// Explicit entry in the supported-client and refusal matrix (ADR 0009, E-01..E-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientSupportEntry {
    pub id: &'static str,
    pub surface: &'static str,
    pub supported: bool,
    pub reject: Option<Reject>,
    pub http_status: u16,
    pub disposition: &'static str,
}

const SUPPORTED_CLIENT_MATRIX: &[ClientSupportEntry] = &[
    ClientSupportEntry {
        id: "E-01",
        surface: "http11-connect-tls-static-bearer",
        supported: true,
        reject: None,
        http_status: 200,
        disposition: "HTTP/1.1 inside CONNECT+TLS with per-run CA and static-key header injection",
    },
    ClientSupportEntry {
        id: "E-02",
        surface: "http11-destination-and-scope-enforcement",
        supported: true,
        reject: None,
        http_status: 403,
        disposition: "Unlisted destination or out-of-scope path refused before DNS/TCP/credential release",
    },
    ClientSupportEntry {
        id: "E-03",
        surface: "http11-streaming-bounded-reauth-and-reflection-cut",
        supported: true,
        reject: None,
        http_status: 200,
        disposition: "Streaming response with 5s bounded read/reauthorization and chunk-boundary reflection cut",
    },
    ClientSupportEntry {
        id: "E-07/h2",
        surface: "http2-client-preface-or-alpn",
        supported: false,
        reject: Some(Reject::UnsupportedProtocol),
        http_status: 501,
        disposition: "only HTTP/1.1 is supported: use an HTTP/1.1 client",
    },
    ClientSupportEntry {
        id: "E-07/http10",
        surface: "http10-request",
        supported: false,
        reject: Some(Reject::UnsupportedProtocol),
        http_status: 501,
        disposition: "only HTTP/1.1 is supported: use an HTTP/1.1 client",
    },
    ClientSupportEntry {
        id: "E-07/upgrade",
        surface: "websocket-or-h2c-upgrade",
        supported: false,
        reject: Some(Reject::UnsupportedUpgrade),
        http_status: 501,
        disposition: "Upgrade, WebSocket and h2c are not supported",
    },
    ClientSupportEntry {
        id: "E-07/expect",
        surface: "expect-100-continue",
        supported: false,
        reject: Some(Reject::UnsupportedExpect),
        http_status: 501,
        disposition: "Expect is not supported: disable Expect: 100-continue",
    },
    ClientSupportEntry {
        id: "E-07/nested-connect",
        surface: "nested-connect-in-tunnel",
        supported: false,
        reject: Some(Reject::UnsupportedConnect),
        http_status: 501,
        disposition: "CONNECT inside a tunnel is not supported",
    },
    ClientSupportEntry {
        id: "E-07/trace",
        surface: "trace-or-extension-method",
        supported: false,
        reject: Some(Reject::UnsupportedMethod),
        http_status: 501,
        disposition: "extension methods are not supported",
    },
    ClientSupportEntry {
        id: "E-07/smuggling",
        surface: "conflicting-cl-te-framing",
        supported: false,
        reject: Some(Reject::ConflictingFraming),
        http_status: 400,
        disposition: "content-length with transfer-encoding",
    },
    ClientSupportEntry {
        id: "E-07/authority",
        surface: "host-sni-tunnel-mismatch",
        supported: false,
        reject: Some(Reject::AuthorityMismatch),
        http_status: 400,
        disposition: "authority sources disagree",
    },
    ClientSupportEntry {
        id: "E-07/traversal",
        surface: "non-canonical-path",
        supported: false,
        reject: Some(Reject::BadPath),
        http_status: 400,
        disposition: "path is not canonical",
    },
    ClientSupportEntry {
        id: "E-07/client-cred",
        surface: "client-supplied-credential",
        supported: false,
        reject: Some(Reject::ClientCredential),
        http_status: 400,
        disposition: "the client supplied a credential field",
    },
    ClientSupportEntry {
        id: "E-10",
        surface: "database-wire-protocol",
        supported: false,
        reject: Some(Reject::MalformedHead),
        http_status: 400,
        disposition: "database wire protocols are not supported by the M2 HTTP/1.1 proxy",
    },
    ClientSupportEntry {
        id: "E-11",
        surface: "typed-transaction-signing-rpc",
        supported: false,
        reject: Some(Reject::BadOperationBody),
        http_status: 400,
        disposition: "JSON-RPC/Web3 transaction signing selectors are not enabled in M2",
    },
    ClientSupportEntry {
        id: "E-12",
        surface: "ssh-git-transport",
        supported: false,
        reject: Some(Reject::MalformedHead),
        http_status: 400,
        disposition: "SSH transport is not supported by the M2 HTTP/1.1 proxy",
    },
];

/// Returns the explicit supported-client and refusal matrix enforced by the proxy guard.
pub const fn supported_client_matrix() -> &'static [ClientSupportEntry] {
    SUPPORTED_CLIENT_MATRIX
}

/// Parses one complete child request. See the module documentation.
pub fn parse(
    spec: &AdapterSpec,
    conn: &Connection,
    raw: &[u8],
) -> Result<ValidatedRequest, Reject> {
    parse_inner(spec, conn, raw, Weaken::default())
}

/// Defeat-test entry point: skips the conflicting-framing check (`Content-Length` +
/// `Transfer-Encoding`) so an integration defeat test can demonstrate that an
/// upstream observer receives the ambiguous request when the guard check is skipped.
pub fn parse_defeat_framing(
    spec: &AdapterSpec,
    conn: &Connection,
    raw: &[u8],
) -> Result<ValidatedRequest, Reject> {
    parse_inner(
        spec,
        conn,
        raw,
        Weaken {
            #[cfg(test)]
            path_checks: false,
            #[cfg(test)]
            authority_checks: false,
            framing_checks: true,
        },
    )
}

/// Test-only switches that remove one validation, to show what it prevents.
#[derive(Clone, Copy, Default)]
struct Weaken {
    #[cfg(test)]
    path_checks: bool,
    #[cfg(test)]
    authority_checks: bool,
    framing_checks: bool,
}

fn parse_inner(
    spec: &AdapterSpec,
    conn: &Connection,
    raw: &[u8],
    _weaken: Weaken,
) -> Result<ValidatedRequest, Reject> {
    spec.validate().map_err(|_| Reject::BadSpec)?;

    // The HTTP/2 connection preface is not HTTP/1.1.
    if raw.starts_with(b"PRI * HTTP/2.0") {
        return Err(Reject::UnsupportedProtocol);
    }
    let missing = if raw.len() > MAX_HEAD_BYTES {
        Reject::HeadTooLarge
    } else {
        Reject::MalformedHead
    };
    let end = find(raw, b"\r\n\r\n").ok_or(missing)?;
    if end + 4 > MAX_HEAD_BYTES {
        return Err(Reject::HeadTooLarge);
    }
    let head = &raw[..end];
    let rest = &raw[end + 4..];
    // Every CR and LF in the head is half of a CRLF.
    {
        let mut i = 0;
        while i < head.len() {
            match head[i] {
                b'\r' => {
                    if head.get(i + 1) != Some(&b'\n') {
                        return Err(Reject::BareLineEnding);
                    }
                    i += 2;
                }
                b'\n' => return Err(Reject::BareLineEnding),
                0 => return Err(Reject::MalformedHead),
                _ => i += 1,
            }
        }
    }
    let mut lines = head.split(|b| *b == b'\n').map(|l| {
        // Safe: bare CR was rejected, so a line ends in CR except the last.
        l.strip_suffix(b"\r").unwrap_or(l)
    });
    let request_line = lines.next().ok_or(Reject::MalformedHead)?;
    if request_line.len() > MAX_LINE_BYTES {
        return Err(Reject::HeadTooLarge);
    }

    // Request line: METHOD SP target SP HTTP/1.1, single spaces.
    let parts: Vec<&[u8]> = request_line.split(|b| *b == b' ').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(Reject::MalformedHead);
    }
    let (method, target, version) = (parts[0], parts[1], parts[2]);
    if version != b"HTTP/1.1" {
        return if version.starts_with(b"HTTP/") {
            Err(Reject::UnsupportedProtocol)
        } else {
            Err(Reject::MalformedHead)
        };
    }
    if !method.iter().all(|b| is_tchar(*b)) {
        return Err(Reject::MalformedHead);
    }
    let method = std::str::from_utf8(method).map_err(|_| Reject::MalformedHead)?;
    if method == "CONNECT" {
        return Err(Reject::UnsupportedConnect);
    }
    if !spec.methods.iter().any(|m| m == method) {
        // A well-formed token that is not allowed. Known extension verbs are
        // reported as unsupported, anything else as plain refusal.
        return if matches!(method, "TRACE" | "PRI") {
            Err(Reject::UnsupportedMethod)
        } else {
            Err(Reject::MethodNotAllowed)
        };
    }

    // Header fields.
    let mut headers: Vec<(String, Vec<u8>)> = Vec::new();
    for line in lines {
        if line.len() > MAX_LINE_BYTES {
            return Err(Reject::HeadTooLarge);
        }
        if line.first().is_some_and(|b| *b == b' ' || *b == b'\t') {
            return Err(Reject::ObsoleteFolding);
        }
        let colon = line
            .iter()
            .position(|b| *b == b':')
            .ok_or(Reject::MalformedHead)?;
        let (name, value) = (&line[..colon], &line[colon + 1..]);
        if name.is_empty() || !name.iter().all(|b| is_tchar(*b)) {
            return Err(Reject::BadHeaderName);
        }
        let value = trim_ows(value);
        if !value
            .iter()
            .all(|b| *b == b'\t' || (0x20..=0x7e).contains(b))
        {
            return Err(Reject::BadHeaderValue);
        }
        if headers.len() >= MAX_HEADERS {
            return Err(Reject::TooManyHeaders);
        }
        let name =
            String::from_utf8(name.to_ascii_lowercase()).map_err(|_| Reject::BadHeaderName)?;
        headers.push((name, value.to_vec()));
    }

    // Unsupported client features and credential fields.
    for (n, v) in &headers {
        match n.as_str() {
            "upgrade" | "http2-settings" => return Err(Reject::UnsupportedUpgrade),
            "expect" => return Err(Reject::UnsupportedExpect),
            _ => {}
        }
        if spec.is_auth_field(n) {
            return Err(Reject::ClientCredential);
        }
        if spec.forbidden_headers.iter().any(|f| f == n) {
            return Err(Reject::ForbiddenHeader);
        }
        if n == "connection" {
            for tok in v.split(|b| *b == b',') {
                let tok = trim_ows(tok).to_ascii_lowercase();
                if tok.is_empty() {
                    continue;
                }
                if tok == b"upgrade" {
                    return Err(Reject::UnsupportedUpgrade);
                }
                let t = String::from_utf8_lossy(&tok).into_owned();
                if PROTECTED_FROM_CONNECTION.contains(&t.as_str()) || spec.is_auth_field(&t) {
                    return Err(Reject::ConnectionNamesProtected);
                }
            }
        }
    }
    // Duplicates of singleton and credential fields.
    let count = |name: &str| headers.iter().filter(|(n, _)| n == name).count();
    for s in SINGLETON_FIELDS {
        if count(s) > 1 {
            return Err(Reject::DuplicateField);
        }
    }

    // Authority.
    let host_hdr = {
        let v: Vec<&(String, Vec<u8>)> = headers.iter().filter(|(n, _)| n == "host").collect();
        match v.as_slice() {
            [(_, h)] => Authority::parse(h)?,
            _ => return Err(Reject::BadAuthority),
        }
    };
    let (target_authority, path_and_query) = split_target(target)?;
    let mut sources: Vec<Authority> = vec![host_hdr.clone()];
    if let Some(a) = target_authority {
        sources.push(a);
    }
    match (&conn.tunnel_target, &conn.sni) {
        (Some(t), Some(s)) => {
            sources.push(Authority::parse(t.as_bytes())?);
            // SNI carries no port.
            sources.push(Authority::parse_host_only(s.as_bytes())?.with_port(host_hdr.port));
        }
        (Some(_), None) => return Err(Reject::MissingSni),
        (None, _) => {
            if sources.len() < 2 {
                // Origin-form without a tunnel has no authority but Host.
                return Err(Reject::AuthorityMismatch);
            }
        }
    }
    #[cfg(test)]
    let skip_authority = _weaken.authority_checks;
    #[cfg(not(test))]
    let skip_authority = false;
    if !skip_authority && sources.iter().any(|a| a != &host_hdr) {
        return Err(Reject::AuthorityMismatch);
    }

    // Path and query.
    let (raw_path, raw_query) = match path_and_query.iter().position(|b| *b == b'?') {
        Some(i) => (&path_and_query[..i], Some(&path_and_query[i + 1..])),
        None => (path_and_query, None),
    };
    #[cfg(test)]
    let weak_path = _weaken.path_checks;
    #[cfg(not(test))]
    let weak_path = false;
    let path = if weak_path {
        String::from_utf8_lossy(raw_path).into_owned()
    } else {
        canonical_path(raw_path, spec.allow_empty_segments)?
    };
    let query = match raw_query {
        None => None,
        Some(q) => Some(check_query(q, spec)?),
    };

    // Framing and body.
    let cl = headers
        .iter()
        .find(|(n, _)| n == "content-length")
        .map(|(_, v)| v);
    let te = headers
        .iter()
        .find(|(n, _)| n == "transfer-encoding")
        .map(|(_, v)| v);
    let weak_framing = _weaken.framing_checks;
    if cl.is_some() && te.is_some() && !weak_framing {
        return Err(Reject::ConflictingFraming);
    }
    let body = if let Some(te) = te {
        if !te.eq_ignore_ascii_case(b"chunked") {
            return Err(Reject::BadTransferEncoding);
        }
        dechunk(rest, spec.max_body)?
    } else if let Some(cl) = cl {
        if cl.is_empty() || cl.len() > 10 || !cl.iter().all(u8::is_ascii_digit) {
            return Err(Reject::BadContentLength);
        }
        let n: usize = std::str::from_utf8(cl)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(Reject::BadContentLength)?;
        if n > spec.max_body {
            return Err(Reject::BodyTooLarge);
        }
        if rest.len() < n {
            return Err(Reject::BodyLengthMismatch);
        }
        if rest.len() > n {
            return Err(Reject::TrailingBytes);
        }
        rest.to_vec()
    } else {
        if !rest.is_empty() {
            return Err(Reject::TrailingBytes);
        }
        Vec::new()
    };

    // Operation selected inside the body.
    let operation = match &spec.body_selector {
        None => None,
        Some(BodySelector::FormField(field)) => {
            let ct = headers
                .iter()
                .find(|(n, _)| n == "content-type")
                .map(|(_, v)| v);
            let ok_ct = ct.is_some_and(|v| {
                let v = v.to_ascii_lowercase();
                v == b"application/x-www-form-urlencoded"
                    || v == b"application/x-www-form-urlencoded; charset=utf-8"
            });
            if !ok_ct || count("content-type") != 1 {
                return Err(Reject::BadOperationBody);
            }
            Some(select_form_operation(&body, field, &spec.operations)?)
        }
    };

    // Forward everything except hop-by-hop fields, the authority (rebuilt),
    // and framing (rebuilt).
    let mut named_hop: Vec<String> = Vec::new();
    for (n, v) in &headers {
        if n == "connection" {
            for tok in v.split(|b| *b == b',') {
                let tok = trim_ows(tok).to_ascii_lowercase();
                if !tok.is_empty() {
                    named_hop.push(String::from_utf8_lossy(&tok).into_owned());
                }
            }
        }
    }
    let forwarded: Vec<(String, Vec<u8>)> = headers
        .into_iter()
        .filter(|(n, _)| {
            n != "host"
                && n != "content-length"
                && !HOP_BY_HOP.contains(&n.as_str())
                && !n.starts_with("proxy-")
                && !named_hop.contains(n)
        })
        .collect();

    Ok(ValidatedRequest {
        adapter: spec.name.clone(),
        host: host_hdr.host,
        port: host_hdr.port,
        method: method.to_string(),
        path,
        query,
        headers: forwarded,
        body,
        operation,
        auth_header: spec.auth_header.clone(),
        auth_prefix: spec.auth_prefix.clone(),
    })
}

// ---- authority ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Authority {
    host: String,
    port: u16,
}

impl Authority {
    /// `host[:port]`, lower-cased, no userinfo, default port 443.
    fn parse(b: &[u8]) -> Result<Authority, Reject> {
        if b.is_empty() || b.len() > 262 {
            return Err(Reject::BadAuthority);
        }
        let s = std::str::from_utf8(b).map_err(|_| Reject::BadAuthority)?;
        let s = s.to_ascii_lowercase();
        let (host, port) = match s.rsplit_once(':') {
            Some((h, p)) => {
                if p.is_empty()
                    || p.len() > 5
                    || !p.bytes().all(|c| c.is_ascii_digit())
                    || (p.len() > 1 && p.starts_with('0'))
                {
                    return Err(Reject::BadAuthority);
                }
                let port: u16 = p.parse().map_err(|_| Reject::BadAuthority)?;
                if port == 0 {
                    return Err(Reject::BadAuthority);
                }
                (h.to_string(), port)
            }
            None => (s, 443),
        };
        Authority::checked(host, port)
    }

    fn parse_host_only(b: &[u8]) -> Result<Authority, Reject> {
        if b.contains(&b':') {
            return Err(Reject::BadAuthority);
        }
        Authority::parse(b)
    }

    fn with_port(mut self, port: u16) -> Authority {
        self.port = port;
        self
    }

    fn checked(host: String, port: u16) -> Result<Authority, Reject> {
        // Letters, digits, dots and hyphens only: no userinfo, brackets,
        // IPv6 literals, percent escapes or whitespace.
        if host.is_empty()
            || host.len() > 253
            || host.starts_with('.')
            || host.ends_with('.')
            || !host
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'.' || c == b'-')
        {
            return Err(Reject::BadAuthority);
        }
        for label in host.split('.') {
            if label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
            {
                return Err(Reject::BadAuthority);
            }
        }
        Ok(Authority { host, port })
    }
}

/// Splits a request target into an optional absolute-form authority and the
/// origin-form path and query.
fn split_target(t: &[u8]) -> Result<(Option<Authority>, &[u8]), Reject> {
    if t.contains(&b'#') {
        return Err(Reject::Fragment);
    }
    if t.first() == Some(&b'/') {
        return Ok((None, t));
    }
    let lower = t.get(..8).map(|p| p.to_ascii_lowercase());
    if lower.as_deref() != Some(b"https://") {
        // Includes http://, `*` and authority-form.
        return Err(Reject::BadTarget);
    }
    let rest = &t[8..];
    let slash = rest.iter().position(|b| *b == b'/');
    let q = rest.iter().position(|b| *b == b'?');
    let end = match (slash, q) {
        (Some(s), Some(q)) => s.min(q),
        (Some(s), None) => s,
        (None, Some(q)) => q,
        (None, None) => rest.len(),
    };
    let auth = Authority::parse(&rest[..end])?;
    let tail = &rest[end..];
    // `https://host` with no path, or `https://host?x`, has path `/`.
    if tail.first() == Some(&b'/') {
        Ok((Some(auth), tail))
    } else {
        Err(Reject::BadTarget)
    }
}

// ---- path and query ----------------------------------------------------

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn is_sub_delim(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
    )
}

fn hexval(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// The canonical decoded path. Decodes unreserved escapes only, keeps other
/// escapes in upper-case hex, and rejects everything ambiguous.
fn canonical_path(raw: &[u8], allow_empty: bool) -> Result<String, Reject> {
    if raw.is_empty() || raw[0] != b'/' || raw.len() > MAX_PATH_BYTES {
        return Err(Reject::BadPath);
    }
    let mut out: Vec<u8> = Vec::with_capacity(raw.len());
    // Bytes the path stands for, to check UTF-8 and overlong forms.
    let mut decoded: Vec<u8> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b == b'%' {
            let (h, l) = match (raw.get(i + 1).copied(), raw.get(i + 2).copied()) {
                (Some(h), Some(l)) => (h, l),
                _ => return Err(Reject::BadPath),
            };
            let (Some(hv), Some(lv)) = (hexval(h), hexval(l)) else {
                return Err(Reject::BadPath);
            };
            let v = hv * 16 + lv;
            if is_unreserved(v) {
                out.push(v);
                decoded.push(v);
            } else if v == b'%' {
                // A literal percent sign would be decoded a second time by
                // some upstreams. Refuse.
                return Err(Reject::BadPath);
            } else if v < 0x20 || v == 0x7f || matches!(v, b'/' | b'\\' | b'?' | b'#') {
                return Err(Reject::BadPath);
            } else {
                // Remaining escapes must already be canonical (upper-case).
                if h.is_ascii_lowercase() || l.is_ascii_lowercase() {
                    return Err(Reject::BadPath);
                }
                out.extend_from_slice(&[b'%', h, l]);
                decoded.push(v);
            }
            i += 3;
        } else if b == b'/' || is_unreserved(b) || is_sub_delim(b) || b == b':' || b == b'@' {
            out.push(b);
            decoded.push(b);
            i += 1;
        } else {
            // Space, control, backslash, `"<>^`{|}`, and non-ASCII.
            return Err(Reject::BadPath);
        }
    }
    if std::str::from_utf8(&decoded).is_err() {
        // Includes overlong encodings such as %C0%AF.
        return Err(Reject::BadPath);
    }
    let path = String::from_utf8(out).map_err(|_| Reject::BadPath)?;
    if path != "/" {
        for seg in path[1..].split('/') {
            if seg == "." || seg == ".." || (seg.is_empty() && !allow_empty) {
                return Err(Reject::BadPath);
            }
        }
    }
    Ok(path)
}

fn check_query(q: &[u8], spec: &AdapterSpec) -> Result<String, Reject> {
    if q.len() > MAX_QUERY_BYTES {
        return Err(Reject::BadQuery);
    }
    let mut i = 0;
    while i < q.len() {
        let b = q[i];
        if b == b'%' {
            let ok = matches!((q.get(i + 1), q.get(i + 2)),
                (Some(h), Some(l)) if hexval(*h).is_some() && hexval(*l).is_some());
            if !ok {
                return Err(Reject::BadQuery);
            }
            let v = hexval(q[i + 1]).unwrap_or(0) * 16 + hexval(q[i + 2]).unwrap_or(0);
            if v == 0 || v < 0x20 || v == 0x7f {
                return Err(Reject::BadQuery);
            }
            i += 3;
            continue;
        }
        if !(is_unreserved(b) || is_sub_delim(b) || matches!(b, b':' | b'@' | b'/' | b'?')) {
            return Err(Reject::BadQuery);
        }
        i += 1;
    }
    let s = String::from_utf8(q.to_vec()).map_err(|_| Reject::BadQuery)?;
    for pair in s.split('&') {
        let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
        if BUILTIN_AUTH_QUERY.contains(&key.as_str()) {
            return Err(Reject::ClientCredentialQuery);
        }
        if spec
            .forbidden_query_params
            .iter()
            .any(|f| f == pair.split('=').next().unwrap_or(""))
        {
            return Err(Reject::ForbiddenQueryParam);
        }
    }
    Ok(s)
}

// ---- body --------------------------------------------------------------

fn dechunk(mut b: &[u8], cap: usize) -> Result<Vec<u8>, Reject> {
    let mut out = Vec::new();
    loop {
        let eol = find(b, b"\r\n").ok_or(Reject::BadChunk)?;
        let size_line = &b[..eol];
        // No chunk extensions, no whitespace, hex digits only.
        if size_line.is_empty()
            || size_line.len() > 8
            || !size_line.iter().all(u8::is_ascii_hexdigit)
        {
            return Err(Reject::BadChunk);
        }
        let n = usize::from_str_radix(
            std::str::from_utf8(size_line).map_err(|_| Reject::BadChunk)?,
            16,
        )
        .map_err(|_| Reject::BadChunk)?;
        b = &b[eol + 2..];
        if n == 0 {
            // The last chunk is followed by an empty line. Trailers are refused.
            return match b {
                [b'\r', b'\n'] => Ok(out),
                [] => Err(Reject::BadChunk),
                [b'\r', b'\n', ..] => Err(Reject::TrailingBytes),
                _ => Err(Reject::Trailers),
            };
        }
        if out.len().saturating_add(n) > cap {
            return Err(Reject::BodyTooLarge);
        }
        if b.len() < n + 2 || &b[n..n + 2] != b"\r\n" {
            return Err(Reject::BadChunk);
        }
        out.extend_from_slice(&b[..n]);
        b = &b[n + 2..];
    }
}

fn valid_operation(o: &str) -> bool {
    !o.is_empty()
        && o.len() <= MAX_OPERATION_BYTES
        && o.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn form_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                let h = hexval(*b.get(i + 1)?)?;
                let l = hexval(*b.get(i + 2)?)?;
                out.push(h * 16 + l);
                i += 3;
            }
            c if c.is_ascii_graphic() => {
                out.push(c);
                i += 1;
            }
            _ => return None,
        }
    }
    Some(out)
}

fn select_form_operation(body: &[u8], field: &str, allowed: &[String]) -> Result<String, Reject> {
    let s = std::str::from_utf8(body).map_err(|_| Reject::BadOperationBody)?;
    if !s.is_ascii() || s.is_empty() {
        return Err(Reject::NoOperation);
    }
    let mut found: Option<Vec<u8>> = None;
    for pair in s.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = form_decode(k).ok_or(Reject::BadOperationBody)?;
        let v = form_decode(v).ok_or(Reject::BadOperationBody)?;
        if k == field.as_bytes() {
            if found.is_some() {
                return Err(Reject::MultipleOperations);
            }
            found = Some(v);
        }
    }
    let op = found.ok_or(Reject::NoOperation)?;
    let op = String::from_utf8(op).map_err(|_| Reject::BadOperationBody)?;
    if !valid_operation(&op) {
        return Err(Reject::BadOperationBody);
    }
    if !allowed.iter().any(|a| a == &op) {
        return Err(Reject::OperationNotAllowed);
    }
    Ok(op)
}

// ---- small helpers -----------------------------------------------------

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn trim_ows(mut b: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = b {
        if *first == b' ' || *first == b'\t' {
            b = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = b {
        if *last == b' ' || *last == b'\t' {
            b = rest;
        } else {
            break;
        }
    }
    b
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests;
