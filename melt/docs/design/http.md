# HTTP: the melt-http server and client

Status: built in four features: `melt-http-hyper`, `melt-http-client-bought`, `melt-http-tls-handshake-timeout`, and `melt-http-multipart`. The send timeout and the copy-free send came with `melt-http-send-timeout-and-zero-copy-body`. Crate: `melt-http`.

This is melt-http's design note. One agent should be able to rewrite the crate from it in one day.

## Rule

Melt writes no HTTP and no TLS. It buys `hyper`, `hyper-util`, `rustls`, `tokio-rustls`, and `hyper-rustls` (`docs/decisions.md`, 2026-10-01). Melt writes only the layers above them: a router, middleware, health endpoints, the accept loop's limits, and a thin client layer. There is no axum and no tower.

## Server

`Server::serve` takes a bound `TcpListener` and a shutdown future. It runs one accept loop. Each accepted socket gets its own task.

- With `Server::tls`, the task runs the rustls handshake first. The protocol list is `h2` then `http/1.1`. Plain text is never a fallback.
- `hyper-util`'s automatic builder then serves HTTP/1.1 or HTTP/2 on the connection.
- `GET /healthz` and `GET /readyz` answer before any middleware, so probes need no credentials.
- An app may register a deep check with `Server::deep_check`. `GET /healthz/deep` then answers 200 when the check resolves to true and 503 when it resolves to false. The check is async, so it can ping a dependency such as Postgres. It also answers before any middleware. Without a registered check, `/healthz/deep` falls through to the router.
- A send that makes no progress is ended ("Stalled sends" below).
- On shutdown the loop stops accepting. Open connections get the drain timeout to finish. Then they are aborted.

## One path reading

Every reader of a request sees one path string: the health endpoints, every middleware, and the router. This closes MELT-N-1, where an auth layer matched `/v1/tokens` exactly while the router trimmed `/v1/tokens/` and `//v1/tokens` down to the same route.

- A path is canonical when it is `/`, or `/` followed by segments joined by single `/`. No segment is empty, so there is no trailing slash and no `//`. No segment is `.` or `..`, raw or percent-encoded (`%2e`). `melt_http::is_canonical_path` is the one test.
- The server answers 404 to any other path, with the JSON refusal body, before the health endpoints, any middleware, or the router read it. It never redirects, so no client follows a rewritten path with its credentials.
- The router matches only a canonical path. It never trims a slash or drops a segment to find a route. A route pattern written as `items/:id/` is still stored as `/items/:id`.
- `Request::path` is that canonical path, so an app's middleware can compare it exactly. `Server::forward_prefix` is the one exception.

`Server::forward_prefix(prefix)` is that exemption, off by default. It is for a server that forwards a prefix such as `/api/` and must pass each path on unchanged.

- A path that starts with the prefix goes to the layers byte for byte, with its empty segments and trailing slash. A prefix with no trailing `/` gets one, so `/api` never admits `/apix/`. The bare `/api` is canonical already.
- A path under the prefix with a `.` or `..` segment, raw or `%2e`-encoded, is still answered 404. So a forwarded path never climbs out of the prefix.
- The router still matches only canonical paths. A path that is not canonical reaches only a layer, never a route.
- A layer that compares `Request::path` exactly, such as `rate_limit_paths`, does not match these other spellings. A layer that serves them must allow for that.

## Headers on the server's own answers

`Server::own_answer_headers(headers)` adds the headers to every answer the server makes itself. Without it, no answer changes. Those answers are the health endpoints, the 404 for a refused path, the router's 404 and 405, and the refusals of `bearer_auth`, `session_auth`, `origin_check` and the rate limits. Each given name replaces any value such an answer already has. A handler's answer, an app layer's answer and an answer of `session_logout` get none of them. The answer hyper writes to a request it cannot parse gets none either.

Tests in `tests/http.rs`: `forward_prefix_lets_only_dot_free_paths_under_the_prefix_through`, `forward_prefix_never_lets_a_non_canonical_path_match_a_route`, and `own_answer_headers_reach_every_answer_the_server_makes`. The defeat run `defeat_prefix_skips_dot_check_lets_a_dot_path_through` builds the server with the debug-only `Defeat::PrefixSkipsDotCheck` and sees `/api/../x` reach the layer.

## Stalled clients

A connection is pending from accept until its first request head arrives. A pending client has done no work for the server yet. So the server bounds how long it waits, and how many it waits for.

| Limit | Builder method | Default | What it bounds |
| --- | --- | --- | --- |
| Handshake timeout | `handshake_timeout` | 10 seconds | The rustls handshake, from accept. |
| Header read timeout | `header_read_timeout` | 10 seconds | The first request head, from the end of the handshake. Each later HTTP/1.1 head too. |
| Pending cap | `max_pending_handshakes` | 256 | Connections still waiting for a handshake or a first request head. |

The defaults are the public constants `DEFAULT_HANDSHAKE_TIMEOUT`, `DEFAULT_HEADER_READ_TIMEOUT`, and `DEFAULT_MAX_PENDING_HANDSHAKES`. Every limit has a default, so existing callers need no change.

How each limit works:

- The handshake runs inside `tokio::time::timeout`. A client that misses it is dropped. Its socket closes and its task ends.
- The first request head has its own deadline in the connection task. It covers HTTP/1.1, HTTP/2, and the protocol sniff before either. hyper's header timer covers only HTTP/1.1, so this deadline is needed.
- hyper's `header_read_timeout` runs on `tokio`'s timer for every HTTP/1.1 head. It also closes a keep-alive connection that sits idle past the timeout.
- When the cap is full, a new connection evicts the oldest pending one. The evicted socket is closed at once.
- A connection leaves the pending set when its first request head arrives. A long upload or a slow handler is not pending, so neither the cap nor the deadlines cut it.

Eviction, not refusal, is the policy at the cap. Refusing new connections would let a flood of stalled clients lock real clients out until the deadlines fire. Eviction drops the clients that have waited longest, and those are the stalled ones. A real client finishes its handshake in milliseconds. So it is evicted only when a full cap of newer connections arrives during its own handshake. The cap also bounds the descriptors and memory that unknown peers can hold. A flood cannot use up the descriptors that working connections need.

## Refusals and the linger

A handler may refuse a request without reading its body, such as a 413 for a body over its limit. Hyper then writes the response and shuts down the write half. If the server dropped the socket at once, the unread data in its receive buffer would make TCP send a reset. The client, still writing, would get a broken pipe and never read the answer.

So after hyper finishes a connection, the server keeps the io and lingers: it reads and discards what the client sends until the client closes, `linger` bytes are discarded, or the linger timeout passes. Then it drops the socket. A connection that ends in an error, such as a header timeout, is dropped at once with no linger. The io is shared between hyper and the connection task, so the linger runs on the same TCP socket or the same TLS session.

| Limit | Builder method | Default | What it bounds |
| --- | --- | --- | --- |
| Linger bytes | `linger(bytes, timeout)` | 16 MiB | Bytes discarded after the last response. |
| Linger timeout | `linger(bytes, timeout)` | 5 seconds | Time spent discarding. Zero for either turns the linger off. |

Why these defaults: 16 MiB covers the large uploads that melt apps refuse, and 5 seconds is the most one hostile connection holds a task and a descriptor after its answer. Both bounds apply, so a fast sender hits the byte bound and a slow one hits the deadline. A client that closes after reading the answer ends the linger at once, so normal requests are not delayed.

The HTTP/1.1 connection also sets hyper's `half_close(true)`. Without it, hyper reads a client's write-side shutdown after an upload as a closed connection and cancels the handler before it answers. The linger fixes the reset on a client that is still writing. `half_close` fixes the lost answer on a client that finished and half-closed. Each has its own test.

HTTP/2 needs no connection-level linger for a refusal. Hyper answers the stream and resets it with no error, and the connection stays open for other streams. This was reasoned from hyper's behavior and has not been tested. The linger still runs when an HTTP/2 connection ends, and it ends at once on a client that has closed.

Tests in `tests/refusal.rs`: 100 sends of a slow 16 MiB body each get the typed 413, a client that never stops sending is cut off at the byte bound, a client that trickles is cut off at the deadline, normal requests close without delay, and 60 uploads that half-close each get the 413. Defeat runs, 14 October 2026: with the linger removed, the 100-send test fails with 100 broken pipes. With `half_close(true)` removed, the half-close test fails on its first upload. Three TLS tests run the same paths over rustls: 20 uploads that send close_notify each get the 413, a client that keeps sending past the refusal reads the 413 and is cut off at the bound, and ten slow 16 MiB sends get the 413. With the linger removed, the slow TLS test fails with Broken pipe. With `half_close` removed, the TLS half-close test fails on its first upload. HTTP/2 is not covered by a test.

## Stalled sends

A client that stops taking a response would hold the connection, the response body, and whatever the body holds, such as a download slot. So the server bounds how long a send may make no progress.

| Limit | Builder method | Default | What it bounds |
| --- | --- | --- | --- |
| Send timeout | `send_timeout` | 30 seconds | The time a write to the socket makes no progress, on HTTP/1.1 and HTTP/2. |
| HTTP/2 send timeout | `h2_send_timeout` | 180 seconds | The time an HTTP/2 stream waits for the client to make room in its window. |

The defaults are the public constants `DEFAULT_SEND_TIMEOUT` and `DEFAULT_H2_SEND_TIMEOUT`. Zero turns that one timeout off.

Two clocks cover a stall.

- **The socket clock** covers HTTP/1.1 and HTTP/2. It runs while a write on the accepted socket is blocked. It sits under TLS, so it times the bytes the socket really takes. It is the bought `tokio-io-timeout` (`docs/decisions.md`, 2026-11-27, the send timeout). When it fires, the connection is closed. A connection dropped with a blocked write is reset, so the kernel keeps no unsent bytes for it.
- **The stream clock** covers HTTP/2 only. A client can stop taking one stream while it still reads the connection, so no write blocks. The server hands hyper the body in slices of at most 64 KiB. The clock runs from each slice until hyper asks for the next one, which it does only when the client has made room. When it fires, that stream is reset and its body is dropped. The connection and its other streams carry on.

The clocks never run while the handler or the body is producing. A slow query or a quiet event stream is not cut off.

The send timeout is not a minimum rate that the server measures. A client that makes progress within each timeout is never cut off. A send is ended between one and about two timeouts after the client's last progress on the socket, because the kernel may take a few more bytes while the client's receive buffer fills.

### The slowest rate each protocol allows

What the server can see as progress differs by protocol, so the slowest rate does too. These are the rates at the defaults.

| Protocol | Progress the server sees | Slowest rate at the defaults |
| --- | --- | --- |
| HTTP/1.1 | Any byte the kernel takes. | About 20 KiB each second for a client that holds a full 6 MiB receive buffer, the Linux default maximum. About 7 KiB each second for one that has not grown its buffer. |
| HTTP/2 | A window update, after the client has read part of its window. | For a client that sends one after half its window, as browsers do: half the window in 180 seconds. That is 17.1 KiB each second at a 6 MiB window and 5.7 KiB each second at 2 MiB. A client that sends them sooner may be slower. |

- **HTTP/1.1.** The runtime calls a full socket writable again only after about a third of its send buffer has drained, which can be megabytes. So before a write counts as blocked, melt-http offers the bytes to the kernel itself. The limit that is left is the client's own kernel: it makes no room until its application has read a good part of the receive buffer. Measured on Linux over loopback on 28 November 2026, with a 6 MiB buffer: a client that read at least 600 KiB in each timeout stayed connected, and one that read 450 KiB or less was cut off. Another network or another client system can differ.
- **HTTP/2.** A client with a larger window must read faster: a 16 MiB window needs about 46 KiB each second. Raise `h2_send_timeout` for such clients. A client that shares one connection window among many streams must let each stream take a slice within the timeout. The HTTP/1.1 rule holds too for a client that stops reading its socket.

A server that raises `h2_send_timeout` holds a stalled stream's slot that much longer. A server that lowers it cuts off slower clients.

What a stalled client can still hold:

- A body is dropped when hyper has taken its last frame, even if the client has not read it. On HTTP/2 hyper then holds at most the last slice.
- After a stream reset, an HTTP/2 connection with nothing left to write stays open and idle, like any other idle HTTP/2 connection.

## Frames are sent without a copy

A streamed body's frames go to the socket from their own memory. This needs vectored writes on every layer between hyper and the socket. Without them hyper copies each HTTP/1.1 frame into its own buffer, which doubles the memory a streamed file takes. The wrapper that shares the connection between hyper and the linger passes them through.

| Transport | What is copied |
| --- | --- |
| HTTP/1.1 | No body byte. hyper writes the head and the chunk framing from its own buffers. |
| HTTP/2 | The first 247 bytes of each DATA frame, at most 16 KiB unless the client asks for more, so about 1.5 percent. The bought `h2` crate copies them beside the frame header, into a buffer it already has, and offers no setting to stop it. No whole frame is copied, and memory does not double (owner decision, 28 November 2026). |
| TLS | rustls encrypts from the frame's memory into its own bounded record buffer. Encryption always writes new bytes. |

The test `a_streamed_bodys_frames_reach_the_socket_without_a_copy` in `src/server.rs` downloads through the server path over a real socket and checks the address of every byte written. It covers both HTTP/1.1 framings and HTTP/2. TLS is not covered by it.

## Cookies and route permissions

`SetCookie` builds `Set-Cookie` values that are always `Path=/; HttpOnly; Secure; SameSite=Strict`. It refuses a name or value that could split a header or add an attribute. `parse_cookies` and `Request::cookie` read the `Cookie` header. No cookie fills a permission. A cookie is unsigned unless it carries a melt-auth session token, and `session_auth` checks that one.

A route's permission is a scope in a verified token. `bearer_auth(auth, Some(scope))` answers 403 to a token that lacks it, and a handler reads the verified claims in `ctx.claims`. The router grants nothing. Removed 12 November 2026 (MELT-N-7, `melt-http-bearer-auth-checks-revocation`): `cookie_roles`, `Ctx::roles`, and `Router::require`, which read a permission from an unsigned cookie. Test: `a_forged_cookie_roles_cookie_gains_no_role` in `tests/http.rs`.

`Router::routes()` lists every route the router serves as a `RouteListing`: the method and the path template as written with one leading `/`. The order is the order the routes were added, which is also the order the router tries them, so two calls give the same list. The listing is read-only. An app test walks it to check its route table, with no route table kept beside the router. Tests in `src/router.rs` check the listing against the router's own routes one for one. Defeat run, 5 November 2026: with the first route dropped from the listing, both tests fail.

## Origin check

`origin_check(web_origin)` is required in front of every route a browser session cookie reaches. The session cookie is `SameSite=Strict`, and that treats a sibling subdomain as the same site: a page on `evil.example.test` can post to `app.example.test` and the browser sends the cookie. The layer stops that request before `session_auth` runs. Add it first, so it is the outer layer: `Server::new(router).layer(origin_check("https://app.example.test")?).layer(session_auth(sessions, public))`. The web origin is product configuration. A value that is not one origin (`http://` or `https://`, a host, an optional port, nothing after it) is an `InvalidOrigin` error at startup.

GET, HEAD, and OPTIONS pass untouched: they must change nothing. Every other method is refused with 403 (`{"error":"forbidden"}`) when:

- any `Origin` header is not exactly the configured origin, compared the way a browser serializes it (lowercase, no trailing `/`). `Origin: null` is refused.
- any `Sec-Fetch-Site` header is not `same-origin` or `none`. `same-site`, `cross-site`, and an unknown value are refused. `none` is a request the person started, such as a typed address.

A request with neither header passes. Every browser melt supports sends `Origin` on a request that is not GET or HEAD, and `Sec-Fetch-Site` on every request. So only a non-browser client sends neither, and such a client cannot borrow a person's cookie. It still has to pass the authentication layers behind this one.

Studio's own origin gate is separate (`studio-token-gate-origin-and-baseline`). Tests in `tests/origin_check.rs`: a POST from a sibling subdomain with a valid session gets 403 and the handler never runs, a POST from the configured origin passes, `same-site` and `cross-site` are refused with no `Origin`, GET and a request with neither header pass, and a malformed configured origin is an error. Defeat run, 12 November 2026: with the check disabled in a scratch change, the sibling-subdomain test and the `Sec-Fetch-Site` test fail with 200, not 403. The test `defeat_run_without_the_layer_the_sibling_subdomain_post_passes` keeps that run: without the layer, the same POST reaches the handler.

## Bearer tokens

`bearer_auth(auth, scope)` is melt-http's one bearer check. It takes melt-auth's `Authenticator` and runs `Authenticator::authenticate_claims` on every request, off the async workers. That checks the signature and expiry, revocation, the twin-versus-production rule, and the class: a delegated token is refused, since it is single use and only `Authenticator::authenticate_delegated` takes one. A revoked token gets the same 401 as a forged one (AUTH-C-032). A revocation store it cannot reach answers 503: the request is denied, never allowed (AUTH-D-009). Each refusal carries a `BearerRefusal` response extension (`Missing`, `Invalid`, `MissingScope`, `Unavailable`), so an outer layer can record why without checking the token again. Platform's edge writes its audit row from it.

A process with no database builds its Authenticator on `RevocationStore::without_database()`. Nothing can be revoked there, so nothing is, and no delegated token is ever used. The other checks still run. A process with a database uses `RevocationStore::new(pool)`. Tests: `a_revoked_bearer_token_gets_the_same_401` in `tests/session_cookie.rs` (Postgres), and `without_a_database_nothing_is_revoked_and_no_delegated_token_is_used` in melt-auth. Defeat run, 12 November 2026: with `authenticate_claims` reduced to the bare `Verifier`, the revoked token answered 200 and the test failed.

## Session refusals

Each refusal of `session_auth` and `session_auth_with` carries a `SessionRefusal` response extension, so an outer layer can log why without checking the cookie again. Add that layer first, so it is outside `session_auth`. The status and body do not change with the cause (AUTH-C-032), and the client never sees the extension. No variant holds the token or any secret, and its `Debug` and `Display` texts are fixed. The enum is `non_exhaustive`.

| `SessionRefusal` | Cause | Status |
|---|---|---|
| `Missing` | No session cookie. | 401 |
| `Malformed` | The token is unreadable: size, encoding, header (any `alg` but `ES256` included) or signature length. Also rightly signed claims that break the token rules, such as an issue time further ahead of the server's clock than the allowed skew. | 401 |
| `BadSignature` | The signature does not verify under the named key, or is not in its low `s` form. | 401 |
| `UnknownKey` | The header names a key id the server does not hold. | 401 |
| `Expired` | The token is past its expiry. | 401 |
| `Revoked` | The token was revoked, for example by a sign-out. | 401 |
| `NotASession` | A genuine token that is not a session here: not a `User` token, or for another environment. | 401 |
| `Restricted` | A valid restricted session on a route not named for it ("Password sign-in" below). | 401, or 403 with `forbid_restricted` |
| `Unavailable` | The revocation store cannot be reached, or the check did not finish (AUTH-D-009). | 503 |

The cause comes from the one check each request already makes: `Sessions::check_explained` returns the `Denial` of melt-auth, whose `TokenFault` keeps `Malformed`, `UnknownKey` and `BadSignature` apart. `Sessions::check` and `Verifier::verify` still answer all three alike. `session_logout` attaches nothing. Tests are in `crates/melt-http/tests/session_cookie.rs`, one per variant.

## Rate limits

`rate_limit` takes one token per request from a `melt_auth::ratelimit::RateLimiter`, keyed by the verified subject, or by the client address (`Ctx::client`, below) before authentication. `rate_limit_paths(limiter, paths)` limits only the exact canonical paths it names, keyed by the client address alone, and every other path passes and costs no token. It is for open routes that take no credential and write a row, such as pairing or sign-up: it can sit before any authentication layer, because it never trusts a claimed subject. Both answer a request past the limit 429 with `Retry-After` in whole seconds, and the handler never runs. The limits are the product's. The counters are in memory and per process. Tests: `rate_limit_paths_limits_only_the_named_paths_per_peer` in `tests/http.rs`, and `rate_limit_paths_counts_per_client_behind_a_trusted_proxy` in `tests/trusted_proxy.rs`.

## Client address

Behind a reverse proxy every request's TCP peer (`Ctx::peer`) is the proxy. A limit keyed on it is shared by every client: one attacker in the login guard's failure delay would lock everyone out. So `Ctx` also carries `client`, the address per-client limits key on.

- `Server::trusted_proxies(TrustedProxies)` names the proxies whose forwarding header the server believes. `TrustedProxies::parse(&["10.0.0.7", "10.1.0.0/16"])` takes addresses and networks. A network of prefix 0 is refused: there is no "trust all". The default is none.
- With none configured, `client` is the peer and every forwarding header is ignored. That is the behaviour from before trusted proxies existed.
- A peer that is not trusted is the client, whatever `X-Forwarded-For` or `Forwarded` it sent.
- From a trusted peer the header is read right to left. Each trusted hop is skipped, and the first untrusted address is the client. An address the client wrote further left is never reached. A hop that is not an address (`unknown`, an obfuscated name) stops the walk at the last trusted hop. When every hop is trusted, the left-most is the client.
- The header is `X-Forwarded-For` unless the deployment names RFC 7239 `Forwarded` with `TrustedProxies::header(ForwardHeader::Forwarded)`. Only the named header is read, so a header the proxy passes through untouched cannot forge an address.

A product passes `Ctx::client` as the `ip` argument of every melt-auth sign-in call that takes one: `Passwords::sign_in`, `passkey_sign_in`, `step_up`, and `rotate`, `Passkeys::begin_assertion` and `finish_assertion`, and the recovery flow's `recover`. These feed `LoginGuard::check` and `record_failure`. `rate_limit` and `rate_limit_paths` read it themselves. The span keeps `peer`.

Which proxies to trust is deployment policy. List exactly the load balancer or edge addresses in front of the process, never a client network. A process clients reach directly lists none. Platform's edge is the first hop clients reach, so it lists none at that listener and sets `X-Forwarded-For` from the peer. Once `platform-edge-hygiene-and-dead-surface` strips client-sent forwarding headers at the edge, a melt product behind Platform lists the edge's address, or the network the edge reaches it from. If Platform itself runs behind a load balancer, its edge lists that balancer and forwards `Ctx::client`.

Tests in `tests/trusted_proxy.rs`: behind a trusted proxy, an attacker in a failure delay does not delay another client; a direct client sending `X-Forwarded-For` is keyed on its peer, and a fresh forged address on each attempt does not escape the delay; with no trusted proxy the client is the peer; the right-most untrusted hop is the client. Parser tests are in `src/proxy.rs`. Defeat run, 13 November 2026: with `Ctx::client` left as the peer in a scratch change, the proxy lockout test failed with 429 for the victim, as did the right-most hop test and the per-client `rate_limit_paths` test.

## Refusal bodies

Every refusal melt-http answers itself is `application/json` with the body `{"error": "<reason>"}`. A JSON client then parses each one the same way. The refusals and their reasons:

- `bearer_auth` and `session_auth` (and `session_logout` with no session): 401, `unauthorized`. `bearer_auth` also sends `WWW-Authenticate: Bearer`.
- `session_auth_with` with `forbid_restricted`, for a valid restricted session on a route not named for it: 403, `password change required`.
- `bearer_auth` with a scope the token lacks: 403, `forbidden`.
- `origin_check`, for a state-changing request from another origin: 403, `forbidden`.
- The router, for a path no route matches: 404, `not found`.

The reason is fixed per status, so a caller still cannot tell which check failed (AUTH-C-032). `melt_http::refusal(status, reason)` builds this answer for a handler that wants the same shape. Other answers keep their own shape: the 405, the 429 from `rate_limit` and `rate_limit_paths`, the 503s (among them `bearer_auth` and `session_auth` when the revocation store is down), and the typed 400 and 413 for bodies stay `text/plain`. A handler's own answers are the handler's choice.

## Testing passkey sign-in

`melt_test::webauthn::SoftAuthenticator` is the supported passkey test helper for apps. It is a software authenticator and browser in one. It holds a real P-256 key, reads the server's options JSON, and returns the registration or assertion JSON a browser would post. An app adds `melt-test` as a dev-dependency, pinned the way `new.md` (Pinning) pins every melt line, at the same tag as its other melt crates. Its tests then drive the app's own HTTP passkey routes with it, against the real `melt_auth::passkey` verifier and a real Postgres. Nothing on the server side is replaced. The helper exists from `melt/v2026.11.05`. `melt/v2026.11.03` does not hold it.

```toml
[dev-dependencies]
melt-test = { git = "<the melt git source>", tag = "<the app's melt tag>", version = "0.5.0" }
```

```rust
use melt_test::webauthn::SoftAuthenticator;

let mut a = SoftAuthenticator::new("https://app.example.test", "example.test");
let response = a.register(&options_json_from_register_begin);
// POST `response` to the app's register-finish route, then later:
let response = a.assert(&options_json_from_assert_begin);
```

Its public fields play a misbehaving client: another `origin` or `rp_id`, a `counter` that goes back, `flags` without user verification, another attestation `fmt`, or `tamper_signature`. melt-auth's `tests/passkey.rs`, melt-http's `tests/session_cookie.rs`, and melt-test's own `tests/webauthn.rs` all use this one copy. `tests/webauthn.rs` registers and signs in through a melt-http server using only `melt_test::webauthn`, and checks that an assertion signed by another key gets no sign-in.

Defeat run, 4 November 2026: with the helper signing each assertion with a fresh key in place of its own, `an_app_registers_and_signs_in_over_http_with_only_the_public_helper` fails at sign-in (401, not 200).

## First passkey enrollment

A person an operator provisioned has no session and no passkey yet. An open registration route would let anyone enroll a passkey for that subject. So a first enrollment needs a first-enrollment grant from an operator. `melt_auth::passkey` holds the grant. `melt_runbook::auth::issue_enrollment_grant` is the operator path that issues it.

1. The operator proves who they are with the runbook operator proof (`docs/design/runbooks.md`, Attestation): a human `melt-auth` user token and an approval bound to `enrollment_target(subject, env)`. Both must carry the `passkey:enroll` scope. An agent, delegated, or twin token is refused. So is an approval for another subject.
2. `Passkeys::issue_enrollment_grant` stores the grant and returns its text once. The operator hands it to the person out of band.
3. The app's public enroll routes call `Passkeys::begin_enrollment(subject, grant)`, then `Passkeys::finish_enrollment(subject, grant, response)`. Begin checks the grant and does not use it. Finish uses it.
4. The person signs in with the new passkey through the usual assertion routes.

The rules the grant keeps:

- **Single use.** Finish runs in one transaction. It locks the grant row, checks it, locks the subject, takes the ceremony, verifies the response, stores the credential, and marks the grant used. A refusal rolls all of it back. Two racing finishes with one grant serialize on the row lock, so exactly one stores a credential.
- **Short lived.** At most `MAX_ENROLLMENT_GRANT_SECS`, 900 seconds. A longer request is clamped. Zero is refused.
- **Bound to one subject.** A grant presented for another subject is refused and stays usable for its own subject.
- **Stored as a hash.** The grant is `<id>.<secret>`: a random 128-bit row id and a random 256-bit secret. `passkey_enrollment_grants` keeps only the SHA-256 of the secret. The check compares it in constant time with `subtle`.
- **Never logged.** The grant text lives in `Redacted` and never appears in `Debug` output. The issue writes an audit row with the operator, the subject, and the expiry, never the grant. Every enroll outcome writes a `passkey.enroll` audit row with its reason.
- **First passkey only.** A subject that already holds a passkey is refused unless the operator issued the grant with `allow_existing`.

Each refusal has a named reason in `Refusal`. A client sees only 401.

| Grant presented | Refusal |
| --- | --- |
| none, or blank | `GrantMissing` |
| malformed, never issued, or a wrong secret | `GrantUnknown` |
| already used | `GrantUsed` |
| past its expiry | `GrantExpired` |
| issued for another subject | `GrantForAnotherUser` |
| the subject holds a passkey, and `allow_existing` is off | `AlreadyEnrolled` |

`Passkeys::purge_expired_grants(now)` removes expired grant rows. No `melt` command issues a grant yet. An app calls `issue_enrollment_grant` from its own operator route.

Tests: `crates/melt-auth/tests/enrollment.rs` covers the accept path through sign-in, each refusal above with a fixed clock for expiry, the hash at rest, and a race of two finishes with one grant over five rounds. `crates/melt-http/tests/session_cookie.rs` (`an_operator_grant_enrolls_a_first_passkey_over_http_and_it_signs_in`) enrolls over HTTP with `SoftAuthenticator`, then signs in. `crates/melt-runbook/tests/enrollment_grant.rs` covers the operator path and its refusals.

Defeat runs, 4 November 2026: with the step that marks the grant used removed, `a_reused_grant_is_refused` fails because the second enrollment succeeds. With the subject check removed, `a_grant_for_another_subject_is_refused` fails because alice enrolls with bob's grant.

## Password sign-in

Owner decision, 7 November 2026, in the owner's words: "Yes, replace passkeys-first: passwords become the primary credential for every Melt app, and passkeys become optional." Blueprint AUTH-P-001 records it, and `docs/decisions.md` has the entry. `melt_auth::password` holds the store. An app writes the routes over these calls:

1. At startup the app calls `Passwords::bootstrap_admin(subject, ccsd, path)`. The first time, CCSD derives an Argon2id PHC string from the password the operator imported at `path` (`ccsd-ctl vault import --provider ccsd-password-hash`, for the app's UID) and releases only that string to the app's UID over its socket (`CcsdClient::password_hash_release`, wire type 73, ccsd ADR 0012 "The administrator's hash release"). The operator's policy names the `argon2id-hash` delivery mode for that UID and path. The administrator is stored with that hash, flagged must-rotate, once it is Argon2id at or above the cost floor; anything else is refused by name. Later calls ask CCSD nothing. The plaintext never leaves CCSD, so it never reaches the app, a file, an argument, or the environment.
   A deploy seed job, with no session, creates each other first person the same way with `Passwords::create_user_from_released_hash_in(tx, actor, subject, ccsd, path)` on its own transaction. The person is not an administrator, and the released string is stored flagged must-rotate once `password::released_hash_admissible` accepts it; anything else is refused by name and stores nothing. The `password.seed` audit entry is staged on the same transaction, names the caller's system actor (`ActorKind::System`), and holds no hash. A subject with a credential already is kept, and nothing is audited (`docs/decisions.md`, 2026-12-15, seeded people from a hash release).
2. The administrator signs in with `Passwords::sign_in` and gets a restricted session. It rotates with `Passwords::rotate`, which revokes the restricted session and returns a full one.
3. The administrator's route calls `Passwords::create_user(admin_claims, subject, one_time)`. `password::generate_one_time` makes a 24-character random one-time password. Only a full session of an administrator who has rotated may create a subject. Nothing else creates one: there is no self sign-up. An app that writes its own user row and audit entry with the credential calls `Passwords::create_user_in(tx, admin_claims, subject, one_time)` on its open transaction instead, as `Queue::create_schedule_in` does. The credential and its staged audit entry (`AuditLog::stage`) commit or roll back with the app's row, so a failed commit leaves no credential and the retry is not refused as `SubjectExists`.
4. The person signs in with the one-time password and gets a restricted session: the same `__Host-` cookie, carrying the `melt:must-rotate` scope. `Sessions::authenticate`, which `session_auth` runs on every ordinary route, refuses it with 401. The rotate and passkey routes check the cookie with `Sessions::authenticate_for(token, RestrictedAction::RotatePassword)` or `RegisterPasskey`, so they sit in `session_auth`'s public list. A restricted session may also read its own identity (`ReadOwnIdentity`) and sign out (`SignOut`). `session_auth_with(sessions, SessionAuthOptions::new().restricted_route("/me", RestrictedAction::ReadOwnIdentity).restricted_route("/logout", RestrictedAction::SignOut))` lets it reach exactly those paths, with its claims in `ctx.claims`, and `session_logout` signs it out. With `.forbid_restricted()` every other route answers a valid, unrevoked restricted session `403 {"error":"password change required"}` from the same single check (`Sessions::check`), so the app can say "change your password first". A revoked, expired, or forged session still gets 401, and so does a restricted one when the option is off.
5. The person may register a passkey on their own subject. The begin route takes the current password with the request, calls `Passwords::step_up(claims, password, ip)`, and passes the `StepUp` it returns to `Passkeys::begin_own_registration(claims, subject, Some(&step_up))`, which records the step-up time on the ceremony. `finish_own_registration` refuses a ceremony whose step-up is missing or older than the step-up window (`passkey::STEP_UP_WINDOW_SECS`, five minutes, set with `Passkeys::with_step_up_secs`, at most `MAX_STEP_UP_WINDOW_SECS`). A restricted session does the same with its one-time password. A subject with a passkey and no password steps up with a passkey: the begin route calls `Passkeys::begin_step_up(claims, ip)`, the browser answers the assertion, and `Passkeys::finish_step_up(claims, ip, response)` returns the same `StepUp`, bound to the session (an assertion begun in another session is refused, `ChallengeForAnotherSession`) and audited as `passkey.step_up`. Either kind of step-up is accepted from any subject that holds a password or a passkey. Only a subject with no password and no passkey (its first enrolment) needs none. Removing the last passkey of a subject with no password is refused (`LastCredential`) (`docs/decisions.md`, 2026-11-14). Any subject but `claims.sub` is refused (`Refusal::NotOwnSubject`), every refusal is audited, and a session with no fresh step-up is refused (`StepUpRequired`, `StepUpStale`, `StepUpNotThisSession`). A full session lists its own passkeys with `Passkeys::list(claims)` (credential id, created time, last use) and removes one with `Passkeys::remove(claims, credential_id, Some(&step_up))`, under the same step-up rule. Removing another subject's passkey is refused (`CredentialOfAnotherUser`). Every removal and refusal is audited as `passkey.remove`, and a removal that cannot be audited is rolled back (`docs/decisions.md`, 2026-11-12).
6. Passkey sign-in is `Passkeys::begin_assertion(subject, ip)`, then `Passwords::passkey_sign_in(sessions, passkeys, subject, ip, response, scopes)`. It finishes the assertion and issues the session. While the password is must-rotate, that session is restricted, the same as step 4. An app never issues a passkey session itself with `Sessions::issue`.
7. The person rotates, and the next sign-in, by password or by passkey, is a full session. The one-time password stops working at the rotation.

Rules:

- **Stored as a hash.** `password_credentials.phc` is an Argon2id PHC string at no less than the OWASP minimum (19 MiB, 2 passes), with a random 16-byte salt per user. A `CHECK` refuses any other value. A hash below the floor never verifies. The compare is the bought crate's, in constant time, and an unknown subject is checked against a dummy hash of the same cost.
- **Never in plaintext.** A password is taken only inside `Redacted`. No audit row, error text, or `Debug` output holds it.
- **Must-rotate holds on every sign-in path.** A must-rotate subject gets only a restricted session until the password is rotated, by password or by passkey (`docs/decisions.md`, 2026-11-07, passkey sign-in honors must-rotate). The rule lives in melt-auth: `Passwords::sign_in` and `Passwords::passkey_sign_in` both issue through one function that reads the flag. `Passwords::must_rotate(subject)` answers it for any other path an app adds, and a store it cannot reach is an error, never `false`. Without it, a person could sign in with the one-time password, register a passkey in the restricted session, sign in with the passkey, and get a full session while the administrator-known password stays valid.
- **One limiter, one hook.** `Passwords` and `Passkeys` take an `Arc<LoginGuard>`, so both sign-in paths and rotation count against one limit per address and per account. Every session goes through `Sessions`, whose pre-issue hook (`Sessions::with_pre_issue`) runs before any session, full or restricted, is issued. An app answers `PreIssue::Refuse` for a disabled account.
- **More than one administrator.** An administrator makes an existing subject an administrator with `Passwords::grant_admin(admin_claims, subject)` and takes the right back with `Passwords::revoke_admin(admin_claims, subject)`. Both need the same full, rotated administrator session `create_user` needs, and both are audited (`password.grant_admin`, `password.revoke_admin`). A new administrator acts as one only after rotating its own password. melt-auth never demotes the last administrator who has rotated: `revoke_admin` refuses it with `Refusal::LastAdmin`, with every administrator row locked so two demotions at once cannot both pass. melt-auth has no disable call, since an app disables an account in its own table behind the pre-issue hook. Before it does, the app calls `Passwords::refuse_if_last_admin(subject)`, which refuses the last such administrator the same way (`docs/decisions.md`, 2026-11-07, more administrators). A caller with no audit log, audit pool, KMS, or master key, such as an operator command run with only the app role's settings, calls `password::refuse_if_last_admin_in(tx, subject, disabled)` on its own `melt_pg::Transaction` instead, and stages its audit entry with `melt_data::audit::AuditStager`. It runs the same check, from the one copy of its SQL that `refuse_if_last_admin` and `revoke_admin` also run, and writes and audits nothing. It must run on the transaction that disables the account, before the disable: it locks every administrator row `for update` until that transaction ends, so a second disable waits for the first to commit. After the lock it calls `disabled(tx)`, which returns the subjects the app holds disabled in its own table, read on that same transaction. Those do not count as able, since melt-auth reads only `password_credentials`. So of two rotated administrators, disabling the second is refused, one at a time or at once. `Passwords::refuse_if_last_admin` counts no subject disabled and commits its own transaction, so an app that disables accounts uses the keyless call (`docs/decisions.md`, 2026-11-13, the keyless last-administrator check).
- **An administrator removes a person's passkeys.** A person who lost a passkey device gets it removed by an administrator, then enrolls a new one. The administrator's route takes the administrator's current password with the request, calls `Passwords::step_up(admin_claims, password, ip)`, and passes the `StepUp` to `Passwords::remove_passkeys_of(passkeys, admin_claims, subject, credential_id, Some(&step_up))`. `credential_id` names one of the subject's passkeys, or `None` removes all of them. It returns the removed credential ids. It needs the full, rotated administrator session `create_user` needs (`Refusal::NotAdmin` for anyone else, a restricted administrator session included), and a step-up of that same administrator session within the passkey step-up window, checked as `Passkeys::remove` checks one (`StepUpRequired`, `StepUpStale`, `StepUpNotThisSession`). A credential id of another subject than the one named is refused (`CredentialOfAnotherUser`) and left in place. Every outcome is audited as `passkey.admin_remove`, with the administrator as actor and `<subject>/<credential ids>` as resource (`<subject>/*` on a refusal that named no credential). The removal and its audit row commit together, so a removal that cannot be audited is rolled back. Which administrator may do this in a product is that product's policy. `Passkeys::remove` for one's own passkeys is unchanged.
- **The passkey path reveals no username.** `Passkeys::begin_assertion` answers a subject with no passkey, known or not, with decoy options: one credential derived from a decoy key and the subject, the same on every call, with a stored ceremony. Its finish is refused like a wrong passkey. An app with more than one process gives each the same key (`Passkeys::with_decoy_key`).
- **Schema includes.** The tables this path needs reach the schema file by name: `"include": ["melt-auth/authenticator", "melt-auth/password", "melt-auth/passkey"]` in `db/schema.json`, which `melt migrate schema` resolves to each crate's own DDL (`melt_seed_includes::parse_schema`, over `melt_data::converge::parse_with`; `melt-queue` names the queue's). No app copies DDL text.
- **Configuration.** `PasswordPolicy` holds the minimum length (15 by default, never below 8), the maximum (256 by default, never above 1024), an optional breach list the app supplies, and the Argon2id cost. A password equal to the subject is refused. `Passwords::new` refuses a policy below the floors.

Testing: `melt_test::password` makes random passwords and request bodies, `store_rotated_admin` (test-only feature `password-admin`) stores an administrator who has rotated in a given pool with no CCSD and no SQL in the app's test, and `scan` and `assert_absent` look for a password's plaintext, hex, and base64 forms in a store dump, a log, or an error. Tests: `crates/melt-auth/tests/password.rs` runs the whole flow against real Postgres and a real CCSD core behind its daemon socket, the refusals, the shared limiter, the pre-issue hook on the password, passkey, and rotation paths, and the no-plaintext scan of the store, the audit log, and every error. Defeat runs: a restricted session reaching an ordinary route is refused (`defeat_run_a_restricted_session_reaching_any_other_route_is_refused`), a must-rotate subject's passkey session reaching an ordinary route is refused (`defeat_run_passkey_sign_in_of_a_must_rotate_subject_reaching_an_ordinary_route_is_refused`, beside `passkey_sign_in_is_restricted_while_the_password_is_must_rotate_and_full_after_rotation`), registering a passkey on another subject is refused (`defeat_run_registering_a_passkey_on_another_subject_is_refused`), a passkey registration with no fresh password step-up is refused (`begin_own_registration_without_a_fresh_step_up_is_refused`), listing and removing reach only the subject's own passkeys (`list_shows_only_the_subjects_passkeys_and_remove_of_another_subjects_is_refused_and_audited`), a plaintext stored beside the hash fails the scan (`defeat_run_a_stored_plaintext_password_fails_the_scan`), a non-administrator granting administrator rights is refused (`defeat_run_a_non_admin_creating_an_admin_is_refused`), and demoting the last administrator is refused (`defeat_run_demoting_the_last_admin_is_refused`). A second administrator who rotates and creates a subject is `an_admin_creates_a_second_admin_who_after_rotating_can_create_a_user`, and the caller's transaction is `create_user_in_commits_or_rolls_back_with_the_callers_transaction`. On 7 November 2026, with the restricted-scope refusal removed from `Sessions::authenticate`, the first fails because the restricted session authenticates. With the subject check removed from `Passkeys::begin_own_registration`, the registration defeat run fails because alice starts a registration on bob. On 12 November 2026, with the step-up check dropped from `Passkeys::begin_own_registration` and the own-registration finish, the step-up test fails at its first refusal because a session with no step-up starts a registration. An administrator's removal of a person's passkeys is `an_administrator_with_a_fresh_step_up_removes_a_persons_passkeys`, its refusals `defeat_run_an_administrator_removal_needs_a_rotated_admin_and_its_own_fresh_step_up`, a credential of another subject `a_credential_of_another_subject_named_under_the_subject_is_refused_and_stays`, and the audit store down `if_the_audit_store_is_down_an_administrator_removes_no_passkey`. With the administrator check dropped from `Passwords::remove_passkeys_of`, the defeat run fails because alice, no administrator, removes bob's passkey. With the step-up check dropped, it fails because the administrator removes bob's passkey with no step-up. With `Passwords::passkey_sign_in` issuing a full session regardless of must-rotate, the passkey defeat run fails because the passkey session authenticates. With the administrator check removed from `grant_admin` and `revoke_admin`, `defeat_run_a_non_admin_creating_an_admin_is_refused` fails because alice grants mallory administrator rights. With the last-administrator check removed from `revoke_admin`, `defeat_run_demoting_the_last_admin_is_refused` fails because the lone administrator demotes itself. The keyless check, with no `AuditLog` or KMS built and administrators stored by `melt_test::password::store_rotated_admin`, is `the_keyless_check_needs_no_audit_log_and_refuses_only_the_last_rotated_admin`. Two disables at once of the only two rotated administrators are `two_concurrent_keyless_disables_of_the_only_two_rotated_admins_cannot_both_pass`, a `revoke_admin` and a keyless disable queued on the held administrator rows are `a_revoke_admin_and_a_keyless_disable_at_once_cannot_both_pass`, and two disables one after the other are `disabling_the_second_of_two_rotated_admins_one_at_a_time_is_refused`. Defeat runs, 13 November 2026: with `for update` dropped from the shared check in a scratch change, the two-disables test fails because both disables commit, and the `revoke_admin` race fails because the keyless check never waits for the rows. With the disabled set ignored, the one-at-a-time test fails because bob's disable passes, and the two-disables test fails because both commit.

`crates/melt-http/tests/session_restricted.rs` drives the restricted routes and the 403 option over HTTP. Its defeat run, `defeat_run_a_restricted_session_reaching_an_ordinary_route_is_refused`, fails when `session_auth_with` accepts a restricted session on a path it does not name. `crates/melt-auth/tests/passkey.rs`'s `defeat_run_a_subject_with_no_passkey_is_indistinguishable_from_one_with_a_passkey` fails when a subject with no passkey is refused or offered a fresh id per call.

Not built: HTTP routes for the password path in melt-http, a `melt` command that stores the first administrator's password in CCSD (a CCSD administrator's `SecretStore` does it, as the tests do), and a shared limiter across processes.

## Features

melt-http has two features. `oauth`, off by default, is the client-credentials token provider ("Token providers" below). `auth` is on by default (`origin_check` builds without it). `auth` brings melt-auth: `bearer_auth` (which takes an `Authenticator`, "Bearer tokens" above), `BearerRefusal`, `rate_limit`, `rate_limit_paths`, `session_auth`, `session_auth_with`, `SessionRefusal`, `session_logout`, `set_session_cookie`, `clear_session_cookie`, and the `Ctx::claims` field. melt-auth keeps revocation and sessions in Postgres, so it brings melt-pg and melt-data.

With `default-features = false`, the client, the server, the router, request ids, spans, the cookie helpers, and multipart build with no database crate in the tree. A caller that only makes outbound requests, such as melt-etl's HTTP source in a database-free worker, takes melt-http that way (`docs/design/etl.md`). The tests that drive the bearer or session middleware need `auth`. A caller that builds a `Ctx` for an outgoing request uses `Ctx::new`, which leaves out the `auth`-only `claims` field, so it compiles either way. `melt-inference` links melt-http this way too (`docs/design/inference.md`).

## Client

`melt_http::Client` is `hyper-util`'s pooled client over `hyper-rustls`. Melt's layer sets `traceparent`, `x-request-id`, and the bearer token. One deadline covers the whole call. Trust is the authorities the caller passes as PEM, with no operating system roots. The one exception is opt-in: `ClientBuilder::trust_public_roots()` trusts the Mozilla root set compiled in from `webpki-roots` for a public endpoint, exclusive with caller PEM, and the `trust_public_roots` field of the oauth, HTTP API and Graph configs sets it. The detail is in `docs/decisions.md`, 2026-10-09, melt-http's client, and its 2026-11-13 amendment.

Outside egress (feature `melt-http-outside-egress-connects-through-relay-port`, `docs/decisions.md`, 2026-12-12). A native workload reaches an outside host only through the fastenv relay's loopback listen port for it ([deploy.md](deploy.md), "Egress to an outside host"). `ClientBuilder::outside_egress(OutsideEgress)` gives a client the map from each declared `host:port` to that port. Without the call, `build()` reads `MELT_OUTSIDE_EGRESS` (`host:port=listen_port`, comma-separated) from the environment, so clients melt builds inside other crates pick it up. With a map, a request for a declared host connects to `127.0.0.1:<listen_port>`, and the TLS server name, the certificate check against the client's trust, the `Host` header and the pool key stay the URL's host. A loopback host is sent as before. Any other host is refused with `ClientError::EgressNotDeclared { host, port }` before any DNS lookup or connect, and the error holds no path or query. A variable that does not parse makes every `send` fail with `ClientError::Egress`, naming the variable and the entry, and `build()` stays infallible. With no call and no variable nothing changes. The map lives in the connector under `hyper-rustls`, so a redirect a caller follows, such as melt-etl's one hop, is routed the same way. The client still follows no redirect itself.

`melt_http::check_url` is the outbound trust rule for a URL that a token or credential goes to: `https` with the caller's PEM authority, or plain `http` to a loopback host only. `melt_http::retry_delay` is the one retry wait: a backoff doubling up to a cap, or the server's `Retry-After` in seconds, never above the same cap. melt-etl's HTTP source and the token provider below both use them.

## Token providers

Status: built in feature `melt-http-client-credentials-token` (`docs/decisions.md`, 2026-11-13).

An outbound caller gets its bearer token from a `melt_http::TokenProvider`: `token()` gives the token to send now, and `invalidate()` drops it after a 401, so the next `token()` fetches a fresh one. `refreshes()` says whether that can help. A caller retries a 401 once only when it is true.

| Provider | Use |
| --- | --- |
| `StaticToken` | One fixed token, as `ClientBuilder::bearer` sends. `invalidate()` does nothing, and `refreshes()` is false. |
| `RefreshingToken` | A token that expires. It calls a fetch function, caches the token until `expires_in` minus the skew (5 minutes by default, never below 30 seconds), and runs at most one fetch at a time: a caller that arrives during a fetch waits and takes its token. |
| `oauth::ClientCredentials` (feature `oauth`) | An OAuth 2.0 client-credentials grant over a `RefreshingToken`. |

`AccessToken` has no `Display`, and its `Debug` shows only the length. `TokenError` carries no credential or token.

### The client-credentials grant

The `oauth` feature is off by default. It adds melt-lease (the lease client, never melt-cred), ring, sha2, base64 and zeroize.

- **The request.** `ClientCredentials` posts `grant_type=client_credentials`, `client_id` and `scope`, form-encoded, to the token URL through `melt_http::Client`. `oauth::entra_token_url(tenant)` gives Entra ID's v2.0 endpoint, `https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token`. With `CredentialKind::Secret` it adds `client_secret`. With `CredentialKind::Certificate` it adds an RFC 7523 `client_assertion`: an RS256 JWT with `aud` the token URL, `iss` and `sub` the client id, a fresh `jti`, `nbf` and `iat` now, `exp` five minutes later, and an `x5t#S256` header, the base64url SHA-256 of the certificate. ring's `RsaKeyPair` signs it.
- **Custody.** The lease scope holds the client secret, or one PEM bundle with the certificate and its RSA key (PKCS#8 or PKCS#1). Each fetch takes one lease, reads it once and revokes it, on a blocking thread, and nothing is written to disk. The provider takes no lease before the first `token()` call. The secret is held as `melt_lease::Secret` and dropped, zeroed, once the form body is built. The body sits in a zeroed buffer sized once, so it never reallocates. The config names only the lease socket and scope, the client id, the OAuth scope and the token URL.
- **Trust and retries.** The token URL must pass `check_url` with the provider's own `trust_pem`. Transport errors, timeouts, 429 and 5xx are retried with `retry_delay`, up to `max_attempts` tries. One lease serves every try of one fetch. A 400 or 401 fails at once as `TokenError::Refused`, with the OAuth `error` code (only from the RFC 6749 set, else `other_error`) and the endpoint's correlation and trace ids (hex and dashes only). The endpoint's `error_description` is never kept, since an endpoint can echo the secret in it.
- **Runtimes.** Each fetch builds its own `Client`. A provider shared by sources that each own a runtime then never reuses a pooled connection that belongs to another runtime.
- **What it emits.** No tracing field and no telemetry attribute. Its errors are the only text it produces.

Tests: unit tests in `src/token.rs` and `src/oauth.rs`, and `tests/oauth.rs` against a fake token endpoint on 127.0.0.1 and a real melt-cred lease socket. No Microsoft endpoint is ever called. The canary test runs every path with unique secret, key, assertion and token strings and checks that none shows in any `Debug`, error, or lease server log line.

## Bodies and multipart

Bodies stream by default. A handler that must hold one in memory names a cap.

- `Request::read_body(cap)` (or `read_limited(body, cap)`) refuses a declared length over the cap before it reads a byte. It also counts bytes as they arrive, so a chunked body cannot pass. The error's `into_response()` is `413` over the cap and `400` if the connection fails.
- `Request::multipart(MultipartLimits)` opens `multipart/form-data` using the request's boundary. `Multipart::next_part` gives each part's `name`, `filename`, and `content_type`. `chunk` streams that part's data, and `bytes` collects it. A part is never buffered whole unless the handler asks.
- `MultipartLimits` has four caps with defaults: total body, bytes per part, part count, and header block size. A body or part over its cap is `MultipartError::TooLarge` (413). Every other fault is 400: bad boundary, malformed part, truncated body.
- The parser is `multer`, bought under step 5 of "Buy versus build" (`docs/decisions.md`, 2026-11-14). `Multipart` is the thin layer above it: the four caps, the 413 and 400 mapping, the boundary check, and the part-head rules (a `form-data` disposition and a name). `multer` gives the same output at any chunk size. It does not cap a header block in bytes, so a scanner in the body stream in front of it (`HeaderScan`) counts each block from its delimiter line to the blank line and refuses one over `max_header_block` as 413 as soon as the cap is passed, at any chunk size.

## Tests

The tests live in `crates/melt-http/tests`. They run on real loopback sockets with a test authority made by `openssl`.

- `http.rs`: routing, auth, rate limiting, request ids and trace context, streaming bodies, TLS, and HTTP/2 over ALPN.
- `http.rs` also covers cookies and the 403 guard. Defeat run, 14 October 2026: with the guard disabled, `wrong_role_gets_403_and_the_handler_never_runs` fails.
- `refusal_bodies.rs`: each refusal above answers `application/json` with the parsed `error` field: the router 404 and 403, and the bearer 401 and 403. The session 401 needs a revocation store, so `session_cookie.rs` checks its content type and body, with no cookie and with forged cookies, against the testpg Postgres. Defeat run, 4 November 2026: with `text()` on both 403 paths, `the_router_403_is_json` and `the_bearer_401_and_the_middleware_403_are_json` fail on content type (`text/plain; charset=utf-8`, not `application/json`).
- `origin_check.rs`: the origin check in front of a session, "Origin check" above.
- `client.rs`: the client against melt-http's own server.
- `multipart.rs`: a two-part fixture at chunk sizes 1 to 1000, the streaming reader, boundary parsing, malformed and truncated bodies, a delimiter line longer than the boundary, and the body, part, header block (8 KiB read, 9 KiB refused at chunk sizes 1 to 100000, an endless block, a second part), and count limits. Defeat run, 14 November 2026 (header block cap): with the scanner disabled, the 9 KiB case is read and `a_header_block_over_the_cap_is_refused_at_every_chunk_size` fails. Defeat run, 14 November 2026 (parser): with the hand-written parser restored, `a_delimiter_line_longer_than_the_boundary_is_refused_as_incomplete` fails. `http.rs` also holds the `413` tests for `read_body` and for a multipart upload.
- `timeouts.rs`: stalled clients. A raw socket that sends nothing is closed after the handshake timeout, while a real TLS client is served. A half-sent hello is closed. A TLS client that sends no request is closed after the header read timeout. A plain client that sends nothing, or half a head, is closed. A flood of 32 stalled sockets against a cap of 8 evicts the oldest 25, and a real client behind the flood is still served.

- `send.rs`: stalled sends, "Stalled sends" above. A client that stops reading is cut off and the slot its body holds is freed: HTTP/1.1 plain and over TLS, one HTTP/2 stream plain and over TLS, and an HTTP/2 client that stops reading its socket. A slow HTTP/1.1 client and a slow HTTP/2 client that keep reading get the whole file. A body slower than the timeout is not cut off. A zero timeout leaves a stalled client alone, and so does the longest one. Two tests in `src/server.rs` run the default settings on an in-memory connection with tokio's paused clock: an HTTP/2 client with a 6 MiB window that reads 100 MiB at 25 KiB each second, and grants room only once half the window is read, gets it all, and a stalled HTTP/2 stream is cut off after 180 seconds.

Defeat runs, 27 November 2026, each by one change to the source:

- With the shared connection wrapper reporting no vectored writes, the copy test fails: 0 body bytes come from the frames' own memory on HTTP/1.1.
- With both clocks off, the five stalled-client tests fail.
- With the stream clock off, the two stalled HTTP/2 stream tests fail.
- With the socket clock off, the plain and TLS HTTP/1.1 tests fail.
- With the kernel offer removed, the slow HTTP/1.1 client is reset.
- With the slices removed, the slow HTTP/2 client's stream is reset.
- With the stream clock left running while the body is producing, the slow body test fails.

Defeat runs, 28 November 2026: with `DEFAULT_H2_SEND_TIMEOUT` at 30 or at 120 seconds, the 25 KiB each second HTTP/2 download is reset.

Defeat runs, 10 October 2026:

- With the handshake timeout removed, the two handshake tests fail.
- With eviction removed, the flood test fails.
- With the first head deadline and hyper's header timer removed, the two header tests fail.

Defeat run, 13 October 2026: with both cap checks removed from `read_limited`, `bounded_body_reader_answers_413_over_the_cap` fails (200, not 413).
