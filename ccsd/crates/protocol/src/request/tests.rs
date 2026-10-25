use super::*;

fn spec() -> AdapterSpec {
    AdapterSpec {
        name: "fixture-static".into(),
        methods: vec!["GET".into(), "POST".into()],
        auth_header: "authorization".into(),
        auth_prefix: "Bearer ".into(),
        extra_auth_fields: vec![],
        forbidden_headers: vec!["x-admin".into()],
        forbidden_query_params: vec!["debug".into()],
        max_body: 1024,
        allow_empty_segments: false,
        body_selector: None,
        operations: vec![],
    }
}

fn form_spec() -> AdapterSpec {
    AdapterSpec {
        auth_header: "x-api-key".into(),
        auth_prefix: String::new(),
        body_selector: Some(BodySelector::FormField("action".into())),
        operations: vec!["list".into(), "read".into()],
        ..spec()
    }
}

fn tunnel() -> Connection {
    Connection {
        tunnel_target: Some("api.example:443".into()),
        sni: Some("api.example".into()),
    }
}

fn get(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: api.example\r\nAccept: */*\r\n\r\n").into_bytes()
}

fn ok(raw: &[u8]) -> ValidatedRequest {
    parse(&spec(), &tunnel(), raw).expect("accepted")
}

fn rej(raw: &[u8]) -> Reject {
    parse(&spec(), &tunnel(), raw).expect_err("rejected")
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn permitted_request_is_accepted_and_rebuilt_from_the_object() {
    let v = ok(b"GET /v1/items?limit=5 HTTP/1.1\r\nHOST: API.Example:443\r\nAccept: */*\r\nConnection: keep-alive\r\nKeep-Alive: 5\r\nTE: trailers\r\nProxy-Foo: x\r\n\r\n");
    assert_eq!(v.authority(), "api.example:443");
    assert_eq!(v.path(), "/v1/items");
    assert_eq!(v.query(), Some("limit=5"));
    let m = v.reconstruct(b"sk-test-credential").unwrap();
    let text = String::from_utf8(m).unwrap();
    assert_eq!(
        text,
        "GET /v1/items?limit=5 HTTP/1.1\r\nhost: api.example\r\naccept: */*\r\nauthorization: Bearer sk-test-credential\r\nconnection: close\r\n\r\n"
    );
}

#[test]
fn absolute_form_without_tunnel_is_accepted_when_host_agrees() {
    let raw = b"GET https://api.example/v1 HTTP/1.1\r\nHost: api.example\r\n\r\n";
    let v = parse(&spec(), &Connection::default(), raw).unwrap();
    assert_eq!(v.path(), "/v1");
    let bad = b"GET https://other.example/v1 HTTP/1.1\r\nHost: api.example\r\n\r\n";
    assert_eq!(
        parse(&spec(), &Connection::default(), bad),
        Err(Reject::AuthorityMismatch)
    );
    // Origin-form with no tunnel has only Host: not enough.
    assert_eq!(
        parse(&spec(), &Connection::default(), &get("/v1")),
        Err(Reject::AuthorityMismatch)
    );
    let http = b"GET http://api.example/v1 HTTP/1.1\r\nHost: api.example\r\n\r\n";
    assert_eq!(
        parse(&spec(), &Connection::default(), http),
        Err(Reject::BadTarget)
    );
}

#[test]
fn conflicting_authority_sources_are_rejected() {
    let raw = get("/v1");
    let mut c = tunnel();
    c.sni = Some("evil.example".into());
    assert_eq!(parse(&spec(), &c, &raw), Err(Reject::AuthorityMismatch));
    let mut c = tunnel();
    c.tunnel_target = Some("evil.example:443".into());
    assert_eq!(parse(&spec(), &c, &raw), Err(Reject::AuthorityMismatch));
    let mut c = tunnel();
    c.tunnel_target = Some("api.example:8443".into());
    assert_eq!(parse(&spec(), &c, &raw), Err(Reject::AuthorityMismatch));
    let mut c = tunnel();
    c.sni = None;
    assert_eq!(parse(&spec(), &c, &raw), Err(Reject::MissingSni));
    // Host disagrees with the tunnel.
    assert_eq!(
        rej(b"GET /v1 HTTP/1.1\r\nHost: evil.example\r\n\r\n"),
        Reject::AuthorityMismatch
    );
    // Absolute-form disagrees with the tunnel.
    assert_eq!(
        rej(b"GET https://evil.example/v1 HTTP/1.1\r\nHost: api.example\r\n\r\n"),
        Reject::AuthorityMismatch
    );
    // No Host, two Hosts, userinfo, brackets, bad ports.
    assert_eq!(rej(b"GET /v1 HTTP/1.1\r\n\r\n"), Reject::BadAuthority);
    assert_eq!(
        rej(b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nHost: api.example\r\n\r\n"),
        Reject::DuplicateField
    );
    for h in [
        "u@api.example",
        "[::1]",
        "api.example:0",
        "api.example:99999",
        "api.example:",
        "api..example",
        "api.example.",
        "-a.example",
        "api.example:0443",
    ] {
        let raw = format!("GET /v1 HTTP/1.1\r\nHost: {h}\r\n\r\n");
        assert!(parse(&spec(), &tunnel(), raw.as_bytes()).is_err(), "{h}");
    }
}

#[test]
fn method_allowlist_and_unsupported_methods() {
    assert_eq!(
        rej(b"DELETE /v1 HTTP/1.1\r\nHost: api.example\r\n\r\n"),
        Reject::MethodNotAllowed
    );
    assert_eq!(
        rej(b"get /v1 HTTP/1.1\r\nHost: api.example\r\n\r\n"),
        Reject::MethodNotAllowed
    );
    let r = rej(b"CONNECT api.example:443 HTTP/1.1\r\nHost: api.example\r\n\r\n");
    assert_eq!(
        (r, r.class()),
        (Reject::UnsupportedConnect, RejectClass::Unsupported)
    );
    assert_eq!(
        rej(b"TRACE /v1 HTTP/1.1\r\nHost: api.example\r\n\r\n"),
        Reject::UnsupportedMethod
    );
}

#[test]
fn unsupported_clients_get_actionable_refusals() {
    for (raw, want) in [
        (&b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"[..], Reject::UnsupportedProtocol),
        (b"GET /v1 HTTP/1.0\r\nHost: api.example\r\n\r\n", Reject::UnsupportedProtocol),
        (b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nUpgrade: websocket\r\n\r\n", Reject::UnsupportedUpgrade),
        (b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nConnection: Upgrade\r\n\r\n", Reject::UnsupportedUpgrade),
        (b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nHTTP2-Settings: AAMAAABk\r\n\r\n", Reject::UnsupportedUpgrade),
        (b"POST /v1 HTTP/1.1\r\nHost: api.example\r\nExpect: 100-continue\r\nContent-Length: 0\r\n\r\n", Reject::UnsupportedExpect),
    ] {
        let r = rej(raw);
        assert_eq!(r, want);
        assert_eq!(r.class(), RejectClass::Unsupported);
        assert!(!r.message().is_empty());
    }
}

#[test]
fn client_supplied_credentials_are_rejected_not_overwritten() {
    for h in [
        "Authorization: Bearer attacker",
        "authorization: x\r\nAuthorization: y",
        "Proxy-Authorization: x",
        "Cookie: s=1",
        "X-Api-Key: k",
        "Api-Key: k",
        "X-Auth-Token: k",
    ] {
        let raw = format!("GET /v1 HTTP/1.1\r\nHost: api.example\r\n{h}\r\n\r\n");
        assert_eq!(rej(raw.as_bytes()), Reject::ClientCredential, "{h}");
    }
    // A declared extra field is also a credential field.
    let mut s = spec();
    s.extra_auth_fields = vec!["x-vendor-secret".into()];
    let raw = b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nX-Vendor-Secret: z\r\n\r\n";
    assert_eq!(parse(&s, &tunnel(), raw), Err(Reject::ClientCredential));
    // Credential query parameters.
    for q in ["access_token=a", "API_KEY=a", "apikey=a"] {
        let raw = format!("GET /v1?{q} HTTP/1.1\r\nHost: api.example\r\n\r\n");
        assert_eq!(rej(raw.as_bytes()), Reject::ClientCredentialQuery, "{q}");
    }
    assert_eq!(
        rej(b"GET /v1?debug=1 HTTP/1.1\r\nHost: api.example\r\n\r\n"),
        Reject::ForbiddenQueryParam
    );
    assert_eq!(
        rej(b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nX-Admin: 1\r\n\r\n"),
        Reject::ForbiddenHeader
    );
}

#[test]
fn a_connection_header_cannot_strip_protected_fields() {
    for c in ["host", "content-length", "authorization", "Content-Type"] {
        let raw =
            format!("GET /v1 HTTP/1.1\r\nHost: api.example\r\nConnection: close, {c}\r\n\r\n");
        let r = parse(&spec(), &tunnel(), raw.as_bytes());
        assert!(
            matches!(
                r,
                Err(Reject::ConnectionNamesProtected | Reject::ClientCredential)
            ),
            "{c}: {r:?}"
        );
    }
    // A named ordinary field is dropped as hop-by-hop.
    let v = ok(b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nConnection: close, x-hop\r\nX-Hop: 1\r\nX-Keep: 2\r\n\r\n");
    let m = v.reconstruct(b"k").unwrap();
    assert!(!has(&m, b"x-hop"));
    assert!(has(&m, b"x-keep: 2"));
}

#[test]
fn path_ambiguity_is_rejected_and_canonical_form_is_what_is_sent() {
    for p in [
        "/a%2Fb",
        "/a%2fb",
        "/a%5Cb",
        "/a%5cb",
        "/a%3Fb",
        "/a%23b",
        "/a%00b",
        "/a%0Ab",
        "/a%7Fb",
        "/%2e%2e/admin",
        "/a/%2E%2E/b",
        "/a/../b",
        "/a/./b",
        "/a//b",
        "/a/",
        "/a%C0%AFb",
        "/a%c3%a9",
        "/a%25",
        "/a%252e%252e",
        "/a\\b",
        "/a b",
        "/a%zz",
        "/a%4",
        "/\u{e9}",
        "/a\"b",
        "/a{b}",
        "/a|b",
    ] {
        let raw = format!("GET {p} HTTP/1.1\r\nHost: api.example\r\n\r\n");
        let r = parse(&spec(), &tunnel(), raw.as_bytes());
        assert!(r.is_err(), "{p:?} was accepted as {r:?}");
    }
    assert_eq!(
        rej(b"GET /a#frag HTTP/1.1\r\nHost: api.example\r\n\r\n"),
        Reject::Fragment
    );
    // Unreserved escapes are decoded. Other escapes need upper-case hex.
    assert_eq!(ok(&get("/%7Euser/%61bc")).path(), "/~user/abc");
    assert_eq!(ok(&get("/caf%C3%A9")).path(), "/caf%C3%A9");
    assert_eq!(ok(&get("/")).path(), "/");
    // An adapter can allow empty segments.
    let mut s = spec();
    s.allow_empty_segments = true;
    let raw = get("/a/");
    assert_eq!(parse(&s, &tunnel(), &raw).unwrap().path(), "/a/");
}

#[test]
fn query_is_preserved_byte_for_byte_after_validation() {
    assert_eq!(
        ok(&get("/v1?a=1&b=%20x&c=%e2%82%ac")).query(),
        Some("a=1&b=%20x&c=%e2%82%ac")
    );
    assert!(parse(
        &spec(),
        &tunnel(),
        b"GET /v1?a=b c HTTP/1.1\r\nHost: api.example\r\n\r\n"
    )
    .is_err());
    for q in ["a=%zz", "a=%00", "a=\\", "a=\u{e9}", "a=[1]"] {
        let raw = format!("GET /v1?{q} HTTP/1.1\r\nHost: api.example\r\n\r\n");
        assert_eq!(rej(raw.as_bytes()), Reject::BadQuery, "{q}");
    }
    let long = format!("a={}", "x".repeat(MAX_QUERY_BYTES));
    let raw = format!("GET /v1?{long} HTTP/1.1\r\nHost: api.example\r\n\r\n");
    assert_eq!(rej(raw.as_bytes()), Reject::BadQuery);
}

#[test]
fn head_syntax_ambiguity_is_rejected() {
    let cases: Vec<(&[u8], Reject)> = vec![
        (
            b"GET /v1 HTTP/1.1\nHost: api.example\n\n",
            Reject::MalformedHead,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost: api.example\nX: 1\r\n\r\n",
            Reject::BareLineEnding,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost: api.example\rX: 1\r\n\r\n",
            Reject::BareLineEnding,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nX: 1\r\n  folded\r\n\r\n",
            Reject::ObsoleteFolding,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost : api.example\r\n\r\n",
            Reject::BadHeaderName,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nX\x00: 1\r\n\r\n",
            Reject::MalformedHead,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nX: a\x01b\r\n\r\n",
            Reject::BadHeaderValue,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nX: a\xffb\r\n\r\n",
            Reject::BadHeaderValue,
        ),
        (
            b"GET  /v1 HTTP/1.1\r\nHost: api.example\r\n\r\n",
            Reject::MalformedHead,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nnocolon\r\n\r\n",
            Reject::MalformedHead,
        ),
        (
            b"GET /v1 HTTP/1.1\r\nHost: api.example\r\n",
            Reject::MalformedHead,
        ),
        (b"", Reject::MalformedHead),
    ];
    for (raw, want) in cases {
        assert_eq!(
            parse(&spec(), &tunnel(), raw),
            Err(want),
            "{:?}",
            String::from_utf8_lossy(raw)
        );
    }
    let mut big = b"GET /v1 HTTP/1.1\r\nHost: api.example\r\n".to_vec();
    for i in 0..=MAX_HEADERS {
        big.extend_from_slice(format!("X-{i}: 1\r\n").as_bytes());
    }
    big.extend_from_slice(b"\r\n");
    assert_eq!(rej(&big), Reject::TooManyHeaders);
    let mut big = b"GET /v1 HTTP/1.1\r\nHost: api.example\r\nX: ".to_vec();
    big.extend(std::iter::repeat_n(b'a', MAX_LINE_BYTES));
    big.extend_from_slice(b"\r\n\r\n");
    assert_eq!(rej(&big), Reject::HeadTooLarge);
}

#[test]
fn framing_ambiguity_is_rejected() {
    let post = |h: &str, body: &[u8]| {
        let mut v = format!("POST /v1 HTTP/1.1\r\nHost: api.example\r\n{h}\r\n\r\n").into_bytes();
        v.extend_from_slice(body);
        v
    };
    let cases: Vec<(Vec<u8>, Reject)> = vec![
        (
            post("Content-Length: 1\r\nContent-Length: 1", b"a"),
            Reject::DuplicateField,
        ),
        (post("Content-Length: 1, 1", b"a"), Reject::BadContentLength),
        (post("Content-Length: +1", b"a"), Reject::BadContentLength),
        (post("Content-Length: -1", b"a"), Reject::BadContentLength),
        (post("Content-Length: 0x1", b"a"), Reject::BadContentLength),
        (
            post("Content-Length: 99999999999", b"a"),
            Reject::BadContentLength,
        ),
        (
            post("Content-Length: 1025", &vec![b'a'; 1025]),
            Reject::BodyTooLarge,
        ),
        (
            post("Content-Length: 5", b"abc"),
            Reject::BodyLengthMismatch,
        ),
        (post("Content-Length: 1", b"abc"), Reject::TrailingBytes),
        (
            post(
                "Content-Length: 1\r\nTransfer-Encoding: chunked",
                b"1\r\na\r\n0\r\n\r\n",
            ),
            Reject::ConflictingFraming,
        ),
        (
            post("Transfer-Encoding: gzip, chunked", b"0\r\n\r\n"),
            Reject::BadTransferEncoding,
        ),
        (
            post("Transfer-Encoding: identity", b""),
            Reject::BadTransferEncoding,
        ),
        (
            post(
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked",
                b"0\r\n\r\n",
            ),
            Reject::DuplicateField,
        ),
        (
            post("Transfer-Encoding: chunked", b"1;ext=1\r\na\r\n0\r\n\r\n"),
            Reject::BadChunk,
        ),
        (
            post("Transfer-Encoding: chunked", b"1\r\nab\r\n0\r\n\r\n"),
            Reject::BadChunk,
        ),
        (
            post("Transfer-Encoding: chunked", b"zz\r\n"),
            Reject::BadChunk,
        ),
        (
            post(
                "Transfer-Encoding: chunked",
                b"1\r\na\r\n0\r\nX-Trailer: 1\r\n\r\n",
            ),
            Reject::Trailers,
        ),
        (
            post(
                "Transfer-Encoding: chunked",
                b"1\r\na\r\n0\r\n\r\nGET / HTTP/1.1\r\n\r\n",
            ),
            Reject::TrailingBytes,
        ),
        (
            post("Transfer-Encoding: chunked", b"1\r\na\r\n0\r\n"),
            Reject::BadChunk,
        ),
        (
            post("Transfer-Encoding: chunked", b"FFFFFFF\r\n"),
            Reject::BodyTooLarge,
        ),
        (post("", b"stray"), Reject::TrailingBytes),
    ];
    for (raw, want) in cases {
        assert_eq!(
            parse(&spec(), &tunnel(), &raw),
            Err(want),
            "{:?}",
            String::from_utf8_lossy(&raw)
        );
    }
}

#[test]
fn bodies_are_framed_with_an_explicit_content_length() {
    let v = ok(b"POST /v1 HTTP/1.1\r\nHost: api.example\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n");
    let m = String::from_utf8(v.reconstruct(b"k").unwrap()).unwrap();
    assert!(m.contains("content-length: 5\r\n"));
    assert!(!m.contains("transfer-encoding"));
    assert!(m.ends_with("\r\n\r\nabcde"));
    let v = ok(b"POST /v1 HTTP/1.1\r\nHost: api.example\r\nContent-Length: 2\r\n\r\nhi");
    assert_eq!(v.body_len(), 2);
}

#[test]
fn body_selected_operations_are_bound_and_checked() {
    let post = |ct: &str, body: &str| {
        format!(
            "POST /v1 HTTP/1.1\r\nHost: api.example\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    };
    let f = "application/x-www-form-urlencoded";
    let p = |raw: Vec<u8>| parse(&form_spec(), &tunnel(), &raw);
    assert_eq!(
        p(post(f, "action=list&x=1")).unwrap().operation(),
        Some("list")
    );
    assert_eq!(
        p(post(f, "x=1&%61ction=read")).unwrap().operation(),
        Some("read")
    );
    assert_eq!(
        p(post(f, "action=delete")),
        Err(Reject::OperationNotAllowed)
    );
    assert_eq!(
        p(post(f, "action=list&action=read")),
        Err(Reject::MultipleOperations)
    );
    assert_eq!(
        p(post(f, "action=list&action=delete")),
        Err(Reject::MultipleOperations)
    );
    assert_eq!(p(post(f, "x=1")), Err(Reject::NoOperation));
    assert_eq!(p(post(f, "")), Err(Reject::NoOperation));
    assert_eq!(p(post(f, "action=li%zzst")), Err(Reject::BadOperationBody));
    assert_eq!(
        p(post(f, "action=list%0d%0a")),
        Err(Reject::BadOperationBody)
    );
    assert_eq!(
        p(post("application/json", "{\"action\":\"list\"}")),
        Err(Reject::BadOperationBody)
    );
    assert_eq!(
        p(post("text/plain", "action=list")),
        Err(Reject::BadOperationBody)
    );
    // The credential goes in the declared header only.
    let m = String::from_utf8(
        p(post(f, "action=list"))
            .unwrap()
            .reconstruct(b"k1")
            .unwrap(),
    )
    .unwrap();
    assert!(m.contains("x-api-key: k1\r\n"));
    assert!(!m.to_ascii_lowercase().contains("authorization"));
}

#[test]
fn the_operation_is_part_of_the_hashed_bytes() {
    let post = |op: &str| {
        let body = format!("action={op}");
        format!(
            "POST /v1 HTTP/1.1\r\nHost: api.example\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    };
    let a = parse(&form_spec(), &tunnel(), &post("list"))
        .unwrap()
        .canonical_bytes();
    let b = parse(&form_spec(), &tunnel(), &post("read"))
        .unwrap()
        .canonical_bytes();
    assert_ne!(a, b);
    // Same request, same bytes. A different path, query or method changes them.
    let x = ok(&get("/v1?a=1")).canonical_bytes();
    let cred = ok(&get("/v1?a=1")).reconstruct(b"CRED").unwrap();
    assert!(has(&cred, b"CRED"));
    assert_eq!(x, ok(&get("/v1?a=1")).canonical_bytes());
    assert_ne!(x, ok(&get("/v1?a=2")).canonical_bytes());
    assert_ne!(x, ok(&get("/v2?a=1")).canonical_bytes());
    // The credential is never part of them.
    assert!(!has(&x, b"CRED"));
}

#[test]
fn reconstruction_refuses_credentials_that_could_inject_headers() {
    let v = ok(&get("/v1"));
    for bad in [
        &b""[..],
        b"a\r\nx-evil: 1",
        b"a b",
        b"a\nb",
        b"a\0b",
        b"\xff",
        &[b'a'; 5000],
    ] {
        assert_eq!(v.reconstruct(bad), Err(ReconstructError::BadCredential));
    }
}

#[test]
fn a_reconstructed_message_has_exactly_one_credential_and_one_host() {
    let mut c = tunnel();
    c.tunnel_target = Some("api.example:8443".into());
    let v2 = parse(&spec(), &c, b"POST /v1?x=1 HTTP/1.1\r\nHost: api.example:8443\r\nContent-Length: 3\r\nX-Note: n\r\n\r\nabc");
    let m = v2.unwrap().reconstruct(b"tok").unwrap();
    let t = String::from_utf8(m).unwrap();
    assert_eq!(t.matches("authorization:").count(), 1);
    assert_eq!(t.matches("host:").count(), 1);
    assert!(t.contains("host: api.example:8443\r\n"));
}

#[test]
fn debug_output_shows_no_header_values_or_body() {
    let v = ok(b"POST /v1 HTTP/1.1\r\nHost: api.example\r\nX-Note: sensitive-header\r\nContent-Length: 14\r\n\r\nsensitive-body");
    let d = format!("{v:?}");
    assert!(!d.contains("sensitive"));
}

#[test]
fn invalid_specs_parse_nothing() {
    let mut s = spec();
    s.auth_header = "host".into();
    assert_eq!(parse(&s, &tunnel(), &get("/v1")), Err(Reject::BadSpec));
    let mut s = spec();
    s.methods = vec!["CONNECT".into()];
    assert_eq!(parse(&s, &tunnel(), &get("/v1")), Err(Reject::BadSpec));
    let mut s = spec();
    s.auth_header = "Authorization".into();
    assert_eq!(parse(&s, &tunnel(), &get("/v1")), Err(Reject::BadSpec));
    let mut s = spec();
    s.operations = vec!["list".into()];
    assert_eq!(parse(&s, &tunnel(), &get("/v1")), Err(Reject::BadSpec));
    let mut s = spec();
    s.methods = vec![];
    assert_eq!(s.validate(), Err(SpecError::Methods));
}

#[test]
fn rejection_messages_never_echo_request_bytes() {
    // Messages are fixed strings. Nothing from the request can appear in one.
    for r in [
        Reject::ClientCredential,
        Reject::BadPath,
        Reject::UnsupportedProtocol,
    ] {
        assert!(r.message().is_ascii());
    }
}

/// Deterministic mutation fuzz. No input may panic. Whatever is accepted must
/// rebuild to a message with one host, one credential and no extra framing.
#[test]
fn fuzz_smoke_never_panics_and_accepted_requests_rebuild_safely() {
    let seeds: Vec<Vec<u8>> = vec![
        get("/v1/items?limit=5"),
        b"POST /v1 HTTP/1.1\r\nHost: api.example\r\nContent-Length: 3\r\n\r\nabc".to_vec(),
        b"POST /v1 HTTP/1.1\r\nHost: api.example\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n".to_vec(),
        b"GET https://api.example/a/b HTTP/1.1\r\nHost: api.example\r\nConnection: close\r\n\r\n".to_vec(),
    ];
    let alphabet: &[u8] = b"\r\n :/?#%.\\0aAfF;,\t\x00\x7f\xff-_~@[]";
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut accepted = 0u32;
    for round in 0..20_000u32 {
        let mut raw = seeds[(round as usize) % seeds.len()].clone();
        for _ in 0..(1 + next() % 4) {
            let at = (next() as usize) % (raw.len() + 1);
            match next() % 4 {
                0 if at < raw.len() => raw[at] = alphabet[(next() as usize) % alphabet.len()],
                1 => raw.insert(at, alphabet[(next() as usize) % alphabet.len()]),
                2 if at < raw.len() => {
                    raw.remove(at);
                }
                _ => raw.truncate(at),
            }
        }
        for conn in [tunnel(), Connection::default()] {
            if let Ok(v) = parse(&spec(), &conn, &raw) {
                accepted += 1;
                let m = v.reconstruct(b"CRED").unwrap();
                let head_end = m.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let head = String::from_utf8(m[..head_end].to_vec()).unwrap();
                assert_eq!(head.matches("\r\nhost: ").count(), 1, "{head:?}");
                assert_eq!(head.matches("authorization: ").count(), 1, "{head:?}");
                assert!(!head.contains("transfer-encoding"), "{head:?}");
                assert!(
                    head.matches("\r\ncontent-length: ").count() <= 1,
                    "{head:?}"
                );
                assert!(!v.path().contains(".."), "{head:?}");
                assert!(!v.path().contains("//"), "{head:?}");
                assert!(!v.path().contains('\\'), "{head:?}");
            }
        }
    }
    assert!(accepted > 0, "the fuzz never produced a permitted request");
}

// ---- defeat runs ---------------------------------------------------------

/// Without path validation, `%2e%2e` reaches the upstream path. With it, the
/// request is refused. Only the unsafe variant sends the traversal.
#[test]
fn defeat_run_without_path_validation_a_traversal_is_forwarded() {
    let raw = get("/v1/../admin");
    let weak = Weaken {
        path_checks: true,
        ..Weaken::default()
    };
    let v = parse_inner(&spec(), &tunnel(), &raw, weak).expect("unsafe variant accepts");
    assert!(String::from_utf8(v.reconstruct(b"k").unwrap())
        .unwrap()
        .contains("/v1/../admin"));
    assert_eq!(parse(&spec(), &tunnel(), &raw), Err(Reject::BadPath));
}

#[test]
fn defeat_run_without_authority_checks_a_conflicting_host_is_forwarded() {
    let raw = b"GET /v1 HTTP/1.1\r\nHost: evil.example\r\n\r\n";
    let weak = Weaken {
        authority_checks: true,
        ..Weaken::default()
    };
    let v = parse_inner(&spec(), &tunnel(), raw, weak).expect("unsafe variant accepts");
    assert_eq!(v.host(), "evil.example");
    assert_eq!(
        parse(&spec(), &tunnel(), raw),
        Err(Reject::AuthorityMismatch)
    );
}

#[test]
fn defeat_run_without_framing_checks_a_smuggling_request_is_accepted() {
    let raw = b"POST /v1 HTTP/1.1\r\nHost: api.example\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n\r\n";
    let weak = Weaken {
        framing_checks: true,
        ..Weaken::default()
    };
    assert!(parse_inner(&spec(), &tunnel(), raw, weak).is_ok());
    assert_eq!(
        parse(&spec(), &tunnel(), raw),
        Err(Reject::ConflictingFraming)
    );
}
