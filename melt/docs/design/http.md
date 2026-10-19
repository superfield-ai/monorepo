# HTTP: the melt-http server and client

Status: built in four features: `melt-http-hyper`, `melt-http-client-bought`, `melt-http-tls-handshake-timeout`, and `melt-http-multipart`. Crate: `melt-http`.

This is melt-http's design note. One agent should be able to rewrite the crate from it in one day.

## Rule

Melt writes no HTTP and no TLS. It buys `hyper`, `hyper-util`, `rustls`, `tokio-rustls`, and `hyper-rustls` (`docs/decisions.md`, 2026-10-01). Melt writes only the layers above them: a router, middleware, health endpoints, the accept loop's limits, and a thin client layer. There is no axum and no tower.

## Server

`Server::serve` takes a bound `TcpListener` and a shutdown future. It runs one accept loop. Each accepted socket gets its own task.

- With `Server::tls`, the task runs the rustls handshake first. The protocol list is `h2` then `http/1.1`. Plain text is never a fallback.
- `hyper-util`'s automatic builder then serves HTTP/1.1 or HTTP/2 on the connection.
- `GET /healthz` and `GET /readyz` answer before any middleware, so probes need no credentials.
- An app may register a deep check with `Server::deep_check`. `GET /healthz/deep` then answers 200 when the check resolves to true and 503 when it resolves to false. The check is async, so it can ping a dependency such as Postgres. It also answers before any middleware. Without a registered check, `/healthz/deep` falls through to the router.
- On shutdown the loop stops accepting. Open connections get the drain timeout to finish. Then they are aborted.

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

## Cookies and route permissions

`SetCookie` builds `Set-Cookie` values that are always `Path=/; HttpOnly; Secure; SameSite=Strict`. It refuses a name or value that could split a header or add an attribute. `parse_cookies` and `Request::cookie` read the `Cookie` header. The `cookie_roles` middleware fills `ctx.roles` from a comma-separated cookie. That cookie is not signed, so it simulates role switching for demos and is not authentication.

`Router::require(permission)` tags the route added last. When `ctx.roles` lacks the permission, the router answers 403 before the handler runs. A route with no tag is open. The match is exact, with no wildcard.

## Client

`melt_http::Client` is `hyper-util`'s pooled client over `hyper-rustls`. Melt's layer sets `traceparent`, `x-request-id`, and the bearer token. One deadline covers the whole call. Trust is the authorities the caller passes as PEM, with no system roots. The detail is in `docs/decisions.md`, 2026-10-09, melt-http's client.

## Bodies and multipart

Bodies stream by default. A handler that must hold one in memory names a cap.

- `Request::read_body(cap)` (or `read_limited(body, cap)`) refuses a declared length over the cap before it reads a byte. It also counts bytes as they arrive, so a chunked body cannot pass. The error's `into_response()` is `413` over the cap and `400` if the connection fails.
- `Request::multipart(MultipartLimits)` opens `multipart/form-data` using the request's boundary. `Multipart::next_part` gives each part's `name`, `filename`, and `content_type`. `chunk` streams that part's data, and `bytes` collects it. A part is never buffered whole unless the handler asks.
- `MultipartLimits` has four caps with defaults: total body, bytes per part, part count, and header block size. A body or part over its cap is `MultipartError::TooLarge` (413). Every other fault is 400: bad boundary, malformed part, truncated body.
- `Parser` is the push state machine under `Multipart`. It does no I/O, and it gives the same output at any chunk size.
- Built, not bought: `multer` would add `futures-util`, `encoding_rs`, and `spin`. The parser is small, and the limits above are the trust boundary, so they live here (`docs/engineering-strategy.md`, "Buy versus build").

## Tests

The tests live in `crates/melt-http/tests`. They run on real loopback sockets with a test authority made by `openssl`.

- `http.rs`: routing, auth, rate limiting, request ids and trace context, streaming bodies, TLS, and HTTP/2 over ALPN.
- `http.rs` also covers cookies and the 403 guard. Defeat run, 14 October 2026: with the guard disabled, `wrong_role_gets_403_and_the_handler_never_runs` fails.
- `client.rs`: the client against melt-http's own server.
- `multipart.rs`: a two-part fixture at chunk sizes 1 to 1000, the streaming reader, boundary parsing, malformed and truncated bodies, and the body, part, and count limits. `http.rs` also holds the `413` tests for `read_body` and for a multipart upload.
- `timeouts.rs`: stalled clients. A raw socket that sends nothing is closed after the handshake timeout, while a real TLS client is served. A half-sent hello is closed. A TLS client that sends no request is closed after the header read timeout. A plain client that sends nothing, or half a head, is closed. A flood of 32 stalled sockets against a cap of 8 evicts the oldest 25, and a real client behind the flood is still served.

Defeat runs, 10 October 2026:

- With the handshake timeout removed, the two handshake tests fail.
- With eviction removed, the flood test fails.
- With the first head deadline and hyper's header timer removed, the two header tests fail.

Defeat run, 13 October 2026: with both cap checks removed from `read_limited`, `bounded_body_reader_answers_413_over_the_cap` fails (200, not 413).
