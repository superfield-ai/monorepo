# Melt, flow and anomaly

Scope: `melt/crates/*`, `melt/examples`, `melt/docs`, `melt/README.md`, `crates/flow`, `crates/flow-model`, `anomaly/crates/anomaly`. Revision: `d7a479d2`. Method: source reading only. No build ran. No test ran. Every finding below is a static trace.

## Verdict

1. Goals: Melt is real code with real tests. Platform links twelve Melt crates. Platform does not link `melt-worker`, `melt-flow`, `melt-inference` or `melt-etl`, which is about 30,000 lines with no product consumer.
2. Protocol: the wire frames are small. The layers above them carry duplicates: two permission mechanisms in `melt-http`, 21 queue operations that repeat a scope the certificate already fixes, three traceparent parsers, three HTTP stacks.
3. Security: one P1. The `melt-http` router matches `/v1/tokens/` to the `/v1/tokens` route while Platform's auth layer compares the raw path, so any valid token reaches the token mint (MELT-N-1).
4. Five P2 findings sit on the network edge: no revocation in `bearer_auth`, two unauthenticated stalls, pre-authorization buffering, an unenforced queue tenant.
5. The three 2 November findings in this area are fixed at this revision.

## Strategic goals grading

Grades: **tested** means real code with tests in the tree. **opt-in** means the tests exist and CI never starts them. **no consumer** means no crate outside its own tests depends on it. Line counts include tests. Test counts are `#[test]` and `#[tokio::test]` attributes found by grep.

| Crate                | Lines  | Tests | Grade                    | Dependents outside Melt | Note                                                                                                                                           |
| -------------------- | ------ | ----- | ------------------------ | ----------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `melt-core`          | 548    | 13    | tested                   | through other crates    | Config, redaction, actor.                                                                                                                      |
| `melt-pg`            | 3,133  | 63    | tested                   | platform                | The codec is bought (`postgres-protocol`). The connection state machine is hand-written (`conn.rs`, 1,215 lines). The strategy discloses this. |
| `melt-data`          | 9,189  | 132   | tested                   | platform                | Identifiers go through `quote_ident`. Row values are bound. See MELT-N-8.                                                                      |
| `melt-cred`          | 4,383  | 79    | tested                   | platform                | Shamir arithmetic is bought (`blahaj`). The CCSD client links `ccsd-protocol`.                                                                 |
| `melt-auth`          | 14,586 | 230   | tested                   | platform                | The ES256 verifier is hand-written by rule. It pins the algorithm, refuses unknown header keys, refuses high-S signatures, caps lifetime.      |
| `melt-http`          | 5,952  | 67    | tested                   | platform                | Hyper and rustls below. See MELT-N-1, MELT-N-2, MELT-N-7.                                                                                      |
| `melt-quic`          | 2,854  | 17    | tested, thin             | platform                | Quinn and rustls below. No test covers a stalled handshake or an unenrolled peer's body. See MELT-N-4, MELT-N-5.                               |
| `melt-queue`         | 10,946 | 122   | tested                   | platform                | Authorization by certificate fingerprint on every call. See MELT-N-5, MELT-N-6, MELT-N-9.                                                      |
| `melt-worker`        | 10,656 | 95    | tested                   | none                    | Only `melt-flow`, `melt-runbook` and `melt-cli` link it. Platform reaches its Git worker over `melt-quic` without it.                          |
| `melt-flow`          | 2,933  | 29    | tested, no consumer      | none                    | Built on the shared driver with a model double. The README still calls it a scaffold.                                                          |
| `melt-inference`     | 7,337  | 89    | tested, one consumer     | none                    | Its only dependent is `melt-flow`. `rig-core` is optional and off by default.                                                                  |
| `melt-etl`           | 8,510  | 138   | tested, no consumer      | none                    | Its only dependent is its own `no-store-probe`.                                                                                                |
| `melt-telemetry`     | 6,952  | 103   | tested                   | platform                | Hosts the `anomaly` receiver as the collector. See MELT-N-3.                                                                                   |
| `melt-runbook`       | 7,972  | 112   | tested                   | platform                | Remote commands are quoted word by word for ssh (`engine.rs:991-1029`).                                                                        |
| `melt-runtime`       | 39,220 | 406   | tested, root tier opt-in | platform, ccsd, nexum   | 30 root launcher tests are in `ci/not-run-in-ci.tsv`, including the tampered layer test and the seccomp test.                                  |
| `melt-cli`           | 34,994 | 368   | tested                   | none (binary)           | Links `melt-test` as a normal dependency (`Cargo.toml:42`), so test doubles ship in the binary.                                                |
| `melt-seed-includes` | 115    | 1     | tested, tiny             | none                    | A lookup table for `melt-cli`.                                                                                                                 |
| `melt-test`          | 4,332  | 54    | test support             | platform                | Docs grade it partial.                                                                                                                         |
| `melt-ui`            | 3,722  | 34    | tested                   | platform                | Wire model, validator, HTML renderer. Every text value is escaped (`html.rs:17-25`).                                                           |
| `forge-flow`         | 5,572  | 128   | tested                   | ctl, workctl, flowd     | Driver and three ports.                                                                                                                        |
| `forge-flow-model`   | 7,952  | 139   | tested                   | ctl, flowd              | Events, `reduce`, event log.                                                                                                                   |
| `anomaly`            | 20,454 | 200   | tested                   | fastenv, platform       | OTLP receiver, store, scrubber, queries.                                                                                                       |

No crate is a stub. No crate is empty.

### Melt's own claims against the code

| Claim                                 | Result                                                                                                                                                                                                                                                                               |
| ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Platform is built on Melt             | Holds for HTTP, QUIC, auth, data, credentials, queue, telemetry, runtime, UI. It does not hold for workers or flows. Platform links none of `melt-worker`, `melt-flow`, `melt-inference`.                                                                                            |
| Keeps protocols, drops vendors        | Holds in Melt's dependency lists. `Cargo.lock` holds `axum` and `reqwest`. Their dependents are `chord-server-rs`, `tonic` and `gix-transport`. None is a Melt crate.                                                                                                                |
| HTTP is `melt-http`                   | Partly. The tree runs three HTTP stacks: hyper in `melt-http`, `tiny_http` in the `anomaly` receiver, `ureq` in the `anomaly` exporter and in `melt-runtime/src/registry.rs`. The strategy accepts `tiny_http`. Nothing I found accepts `ureq` in `melt-runtime`.                    |
| No Kubernetes                         | Holds. The only match in Melt's Rust is a comment in `melt-cli/src/deploy.rs:2`.                                                                                                                                                                                                     |
| OCI launcher, images pinned by digest | Holds. A reference without a digest is refused (`reference.rs:1-2`). Each blob is hashed before extraction (`unpack.rs:35`, `:213-240`). `..` is refused (`unpack.rs:292-308`). A symlink parent is refused (`unpack.rs:312-331`). The formats are bought: `oci-spec`, `tar` 0.4.46. |
| `melt deploy` on `melt-runtime`       | Holds. The legacy launcher is still the default. The README says so.                                                                                                                                                                                                                 |
| Scale-to-zero workers                 | The scheduler exists (`melt-runtime/src/scheduler_controller.rs`, `melt-cli/src/scheduler_wiring.rs`). I did not trace it.                                                                                                                                                           |
| `melt-flow` is a scaffold (README)    | False. It is built (`melt-flow/src/lib.rs:37-39`, `melt/docs/architecture.md:51`).                                                                                                                                                                                                   |

### Buy versus build

Bought, as the rule asks: TLS (`rustls`), QUIC (`quinn`), HTTP (`hyper`), JSON (`serde_json`), P-256 (`p256`), passkeys (`webauthn_rp`), Argon2, AES-GCM, HKDF, Shamir (`blahaj`), OCI formats, tar, gzip, YAML (`serde-saphyr`), protobuf (`prost`), PDF (`lopdf`).

Hand-written copies of something a mature library covers:

- **Multipart parser.** `melt-http/src/multipart.rs` is 534 lines. `melt/docs/deps.md` and `melt/docs/decisions.md` hold no entry for it. The procedure in "Buy versus build" was not recorded for this choice.
- **Traceparent parser, three times.** `melt-quic/src/frame.rs:43`, `melt-http/src/middleware.rs:101`, `melt-queue/src/lib.rs:244`. They differ. The QUIC one checks the total length. The HTTP one accepts a fifth segment.
- **ES256 token layer.** Hand-written on purpose (`melt-auth/src/token.rs:1-8`). The strategy table records the choice. The tests cover `alg` confusion.
- **Postgres connection.** Disclosed in the strategy as withdrawn. Not a new finding.

## Protocol simplicity

### `melt-quic` frames

Two frame types: a request head and a response head (`melt-quic/src/lib.rs:46-51`). One state per stream. That is close to minimal.

- **Two version markers.** The ALPN is `melt-quic/1` (`lib.rs:73`). Each frame also opens with a version byte (`frame.rs:5`). A peer on another version cannot connect at all. The frame byte can go.
- **Three call shapes, four client methods.** The blocking layer has buffered, request-streamed and reply-streamed calls (`blocking.rs:482-507`). The server picks the shape from the operation name. The client must pick the matching method (`call`, `call_streaming`, `call_reading`, `call_retrying`). A mismatch is not a typed error. One streamed shape with a small-body helper would cover all three.
- **Identity is a fingerprint only.** That is the simplest sound choice (`peer.rs:6-8`). Authorization is left to each handler. See MELT-N-5 for the cost.

### Queue and worker contract

- **21 built-in operations** (`melt-queue/src/api.rs:61-91`), 7 task states, 4 worker states.
- **The scope is sent twice.** Every body carries `tenant`, `agent_type`, `worker_id`, `incarnation` (`api.rs:798-803`). The server then requires each to equal the binding of the caller's certificate (`api.rs:679-708`). The four fields add no information for a worker call. Delete them from worker calls. Derive the scope from the fingerprint. Four error codes go with them (`tenant_mismatch`, `type_mismatch`, `worker_mismatch`, `incarnation_mismatch`).
- **Three in-flight states.** `claimed`, `running`, `submitting` are one set in every ownership query (`registry.rs:35`). Each has its own operation (`worker.claim`, `worker.start`, `worker.submitting`). I did not find a guarantee that needs `claimed` apart from `running`.
- **Two ways to send telemetry.** `worker.telemetry` over QUIC (`api.rs:86`) and OTLP over HTTP (`anomaly/src/receiver.rs`). Each has its own limits and its own tenant stamping.
- **Naming.** Controller reads are `scheduler.*`. Controller writes are `worker.drain`, `worker.finish`, `worker.enroll`, `worker.revoke`. The prefix does not tell the caller class.

### `melt-http` surface

- **Two permission mechanisms.** `Router::require` checks `ctx.roles` (`router.rs:177-185`). `bearer_auth(verifier, Some(scope))` checks `claims.scopes` (`middleware.rs:217-221`). Only the unsigned demo cookie fills `ctx.roles` (`lib.rs:97`). Merge them: `require` reads verified scopes. See MELT-N-7.
- **Two bearer checks.** `melt_http::bearer_auth` takes a bare `Verifier`. `melt_auth::Authenticator` adds revocation, the twin check and single use. See MELT-N-2.
- **Two path readings.** The router ignores empty segments and a trailing slash (`router.rs:63-68`). Every middleware compares `req.path()` exactly (`middleware.rs:320`, `:333`). See MELT-N-1.

### `melt-flow` step and reply protocol

- **Three request shapes, two reply shapes.** `StepRequest::Call`, `Batch`, `Items` (`prompt_port.rs:67-74`). `Batch` is `Items` with one fixed id and a different reply (`Shape::One`, `prompt_port.rs:79-84`). A refused item ends the flow under `One`. It is one entry in a finished reply under `Many`. Delete `Batch`. A product that wants the old meaning reads the one entry.
- **Spend has two rules.** A many-item reply counts refused and errored items in `Spend` (`prompt_port.rs:424-455`). `PortReply::Refused` and `PortReply::Failed` carry no spend (`crates/flow/src/ports.rs:70-72`). A refused single call or a failed paid item costs the budget nothing (`prompt_port.rs:407-410`, `:474-477`). Give both variants a `spend` field.
- **One handle field, two encodings.** The logged handle is a `BatchRecord` or `{"looking_for": key}`. The port tells them apart by parsing (`prompt_port.rs:126-130`). A tagged enum would say it.
- **The lookup can wait without end.** It answers `Pending` while any batch created since the marker still runs (`prompt_port.rs:262-265`). The list is every batch on the provider account (`melt-inference/src/client.rs:787-815`). An account with steady batch traffic never lets the step resolve. The module docs name the wait. They do not name this limit.
- **The log is read twice on success.** `Driver::run` replays it. `done_payload` replays it again (`host.rs:207`).
- **Money is a float.** Item costs are integer micros. `Spend.usd` is `f64` (`prompt_port.rs:451-454`).

### `melt-ui` action protocol

After the 2 November fix `execute_action` runs two checks. The capability check (`action.rs:80`) asks whether any granted action carries the capability (`authority.rs:115-126`). The named grant check follows (`action.rs:92`). A granted named action always passes the first check. The capability check is now dead. Delete it.

### Credentials

`melt-cred` holds three mechanisms: its own KMS (`kms.rs`, `keyfile.rs`), a lease socket with a line protocol (`socket.rs:8-14`), a CCSD client with CBOR frames (`ccsd.rs`). The strategy already lists "one hard part built twice". Nothing new here.

### Manifest

One YAML file. Unknown fields are refused (`melt-cli/src/deploy.rs:715`). A variable that looks like a secret is refused (`deploy.rs:862`). The format has no version field. A future field rename cannot be told from a typo.

## Security findings

### MELT-N-1 (P1, CONFIRMED by trace, not executed): a trailing slash reaches the Platform token mint with any valid token

- **Evidence.** The router splits the path, trims slashes, drops empty segments (`melt/crates/melt-http/src/router.rs:63-68`, `:84`). `/v1/tokens/` and `//v1/tokens` both match the route `/v1/tokens`. `Request::path` returns the raw path (`melt-http/src/lib.rs:135-137`). Platform's auth layer matches the raw path. Only the exact string `/v1/tokens` takes the bootstrap token branch (`platform/src/edge.rs:145-158`). Every other path takes the bearer branch, which accepts any unexpired ES256 token with no scope (`edge.rs:144`, `:159-165`). The route is `.post("/v1/tokens", mint_token)` (`edge.rs:355`). `mint_token` checks no caller. It issues an `Agent` token for any `sub` with any of `repo:create`, `git:read`, `git:write`, `deploy:operate` (`edge.rs:1588-1623`).
- **Scenario.** An agent holds a token with one narrow scope. It sends `POST /v1/tokens/` with that token and body `{"sub":"victim","scopes":["git:write","deploy:operate"]}`. The layer sees a path that is not `/v1/tokens`. The token verifies. The router matches the mint route. The agent gets a 24 hour token for another subject with every mintable scope. It can repeat the call before expiry, so the credential never ends.
- **Intended rule.** `platform/tests/auth.rs:104-107` asserts that an agent token is refused at `/v1/tokens`. No test sends the slash form.
- **Remedy.** Make the router refuse any path with an empty segment or a trailing slash, so one path string has one meaning for the middleware and the router.
- **Not checked.** I did not run it. I did not check whether a proxy in front of Platform normalizes paths.

### MELT-N-2 (P2, CONFIRMED): `bearer_auth` never checks revocation, the twin environment, or single use

- **Evidence.** `bearer_auth` takes `Arc<Verifier>` and calls `verifier.verify` (`melt-http/src/middleware.rs:206-213`). `Verifier::verify` says it "does not check revocation or scopes" (`melt-auth/src/token.rs:311`). The checks live in `Authenticator`: revocation (`authenticator.rs:301-320`), the production against twin rule (`authenticator.rs:47-62`), one use per delegated token (`authenticator.rs:328-349`). `bearer_auth` also accepts every token class.
- **Scenario.** An operator revokes an agent token. Every route behind `bearer_auth` accepts it until expiry, up to 24 hours (`token.rs:58-65`). A delegated token meant for one submission replays for 15 minutes. A token minted for a twin passes on production when the verifier holds the same key.
- **Live path.** Platform's edge uses it (`platform/src/edge.rs:144`).
- **Remedy.** Change `bearer_auth` to take an `Authenticator`.
- **Not checked.** Whether Platform's handlers add their own revocation lookup.

### MELT-N-3 (P2, CONFIRMED): the OTLP receiver reads the body before it checks the token, on four threads with no read timeout

- **Evidence.** `Receiver::respond` reads up to the cap into memory, then calls `handle` (`anomaly/crates/anomaly/src/receiver.rs:469-478`). `handle` is where the bearer token is checked (`receiver.rs:292-296`). The module doc says a bad token is refused "before the body is looked at" (`receiver.rs:9-10`). The server is `tiny_http` with a fixed pool, default 4 (`receiver.rs:100`, `:451-461`). `tiny_http` 0.12.0 sets no socket read timeout (no `set_read_timeout` in its source). The Melt collector serves it on `0.0.0.0:4318` by default (`melt/crates/melt-telemetry/src/collector.rs:54`, `:303`).
- **Scenario.** A client with no token opens four connections. Each sends headers with `Content-Length: 4000000` and no body. All four workers block in `read_to_end`. No tenant can deliver telemetry until the attacker lets go.
- **Remedy.** Check the `Authorization` header before reading the body. Set a read timeout on the accepted socket.
- **Not checked.** Whether the edge in front of the collector buffers request bodies.

### MELT-N-4 (P2, CONFIRMED): one stalled QUIC handshake blocks every new connection

- **Evidence.** `Server::accept` awaits `endpoint.accept()`, then awaits the handshake of that one connection inline (`melt/crates/melt-quic/src/server.rs:59-73`). The blocking server calls the same function in its loop (`blocking.rs:603`). The idle timeout is 30 seconds (`server.rs:43-45`).
- **Scenario.** A host that can reach the UDP port sends a QUIC Initial with a ClientHello. It never finishes the handshake. It needs no certificate. The accept loop waits on that handshake. A worker that restarts or reconnects in that window cannot connect. The attacker repeats the packet.
- **Remedy.** Spawn a task per `Incoming`. Hand finished connections to the loop through a channel.
- **Not checked.** The exact time quinn holds an unfinished handshake. I read the 30 seconds from the transport config.

### MELT-N-5 (P2, CONFIRMED): the QUIC server buffers 16 MiB per call before any handler authorizes the peer

- **Evidence.** A buffered call reads the body up to `DEFAULT_MAX_BODY` (16 MiB, `melt-quic/src/lib.rs:75`) before the handler runs (`blocking.rs:627`, `:730`). A connection may hold 128 streams (`server.rs:41`). The connection count has no cap. The fingerprint is checked inside the handler (`melt-queue/src/api.rs:666-678`). Revoking a worker removes its binding only (`api.rs:554-559`). Its certificate still passes mutual TLS.
- **Scenario.** A replica is revoked. Its certificate is still signed by the authority. It opens one connection with 128 streams of 16 MiB each. The API server holds 2 GiB for calls it will answer `401`. More connections multiply that.
- **Remedy.** Let `Routes` take a per-operation body cap with a small default. Refuse an unenrolled fingerprint at `accept`.

### MELT-N-6 (P2, PLAUSIBLE): the queue's tenant binding scopes nothing in the store

- **Evidence.** `task_queue` and `worker_registry` have no tenant column (`melt-queue/src/lib.rs:40-62`, `registry.rs:17-31`). A controller read checks that the certificate's tenant equals the tenant in the request body, then queries by agent type alone (`api.rs:1106-1149`). `worker.enroll` lets a controller of tenant A bind a new certificate to any agent type under a new worker id (`api.rs:1217-1281`). The claim query is by agent type.
- **Scenario.** One API server enrolls controllers for tenants A and B. A's controller asks `scheduler.pending` with `tenant: A` and B's agent type. It gets B's count and B's worker list. It enrolls its own certificate as a worker of B's agent type. That worker claims B's tasks and reads their payloads.
- **Not checked.** Whether any deployment puts two tenants on one API server. `melt-cli` enrolls one controller per server (`scheduler_wiring.rs:2805`, `:2978`). If one queue per tenant is the rule, the code is safe today.
- **Remedy.** Either add `tenant` to both tables and to every query, or delete the tenant from the bindings and state one queue per tenant in `melt/docs/design/scheduler.md`.

### MELT-N-7 (P3, CONFIRMED): the router's permission gate trusts an unsigned cookie

- **Evidence.** `Router::require` passes when `ctx.roles` holds the permission (`melt-http/src/router.rs:177-185`). `ctx.roles` is "filled by `cookie_roles`, empty otherwise" (`lib.rs:97-99`). `cookie_roles` copies a client cookie into it with no signature (`cookie.rs:94-110`). The function is exported from the crate root with no feature gate (`lib.rs:40`).
- **Scenario.** An app tags `/admin/users` with `.require("admin")` and adds `cookie_roles("role")`. Any browser sends `Cookie: role=admin` and passes.
- **Reach.** No crate in the repository calls `cookie_roles` or `require` outside tests.
- **Remedy.** Move `cookie_roles` behind a `demo` feature. Make `require` read the verified claims.

### MELT-N-8 (P3, CONFIRMED for the statement, PLAUSIBLE for the leak): role passwords travel as clear text in DDL

- **Evidence.** `cluster_sql` builds `CREATE ROLE ... PASSWORD '<password>'` and `ALTER ROLE ... PASSWORD '<password>'` (`melt/crates/melt-data/src/init.rs:139-148`). The caller passes `password.expose()` (`init.rs:366`). `melt_pg::scram_verifier` exists and `melt-cli` already uses it elsewhere (`melt-cli/src/init_host.rs:437`).
- **Scenario.** The server logs DDL, or the statement fails and the server logs the failing statement. The clear password is in the Postgres log.
- **Not checked.** The logging settings of the Postgres that Melt starts.
- **Remedy.** Pass `melt_pg::scram_verifier(password)` as the literal.

### MELT-N-9 (P3, CONFIRMED): defeat switches are public methods on production types

- **Evidence.** `WorkerApiHandler::set_enforce_caller_binding(false)` turns off every certificate check in the queue API (`melt-queue/src/api.rs:582-584`, read at `:663`, `:743`, `:1117`, `:1495`). Its siblings are `set_payload_bound_check`, `set_payload_claim_recheck`, `set_payload_read_claim_check` (`api.rs:427-440`) and `set_wake_outage` (`api.rs:592`). `melt-flow` has `defeat_adopt_for_test` and `defeat_run_check_for_test` (`host.rs:149-159`). The second one hands the driver a run port.
- **Scenario.** A product or a later refactor calls one of them on a live handler. Nothing in the type system or the build stops it. The queue API then trusts the scope in the request body.
- **Reach.** No non-test caller exists today.
- **Remedy.** Put each behind `#[cfg(any(test, feature = "defeat"))]`.

### MELT-N-10 (P3, PLAUSIBLE): a flow log over 16 MiB can never be replayed

- **Evidence.** `flow.log.replay` returns every record of the execution in one buffered reply (`melt/crates/melt-flow/src/log_ops.rs:192-208`). The event stores each reply whole (`host.rs:244-246`). The client reads a reply up to 16 MiB (`melt-quic/src/blocking.rs:188`). An append body has the same cap on the server (`blocking.rs:627`). An oversize body is dropped with no response (`blocking.rs:627-629`).
- **Scenario.** A many-item batch step returns 20 MiB of text. The provider is paid. The append is dropped. The task retries, adopts the batch, fails the same way, then goes dead.
- **Not checked.** Whether the worker's payload handoff is meant to carry such replies. Whether `call_retrying` gives up on this error.
- **Remedy.** Page `flow.log.replay` by `seq`. Answer an oversize append with a typed `413`.

### Checked and found sound

- ES256 verification: fixed algorithm, unknown header keys refused, key chosen by `kid` only, `iat` skew 30 seconds, `exp` enforced, lifetime capped per class at verify time (`melt-auth/src/token.rs:312-366`).
- Session cookie: `HttpOnly; Secure; SameSite=Strict; Path=/`, revocation on every request with a zero cache, store outage answers 503 (`session.rs:176`, `:310-315`, `middleware.rs:342-347`).
- HTTP bodies: every read names a cap (`melt-http/src/body.rs:48-66`).
- QUIC request head: fixed size, operation name capped at 256 bytes, no length prefix above `u16` (`frame.rs:112-136`).
- SQL: no row value is formatted into a statement in `melt-queue`, `melt-data` or `melt-flow`. Identifiers and DDL literals use libpq's escaping (`melt-pg/src/escape.rs`).
- Postgres authentication: clear text and MD5 are refused (`melt-pg/src/conn.rs:432-433`, `:489-490`).
- No `dangerous()` rustls verifier anywhere in scope.
- OCI unpack: see the claims table.
- Flow log: the execution id and the tenant come from the proven claim, never from the body (`log_ops.rs:118-119`).

## Status of the 2 November findings

- **The melt-ui named action finding (PROD-01).** Fixed. `execute_action` now requires the named grant (`melt/crates/melt-ui/src/action.rs:92-99`). A regression test exists (`melt-ui/tests/named_action_authorization.rs`).
- **The telemetry tenant key finding (PLAT-06).** Fixed. The span primary key is `(tenant, trace_id, span_id)` (`anomaly/crates/anomaly/src/store.rs:111`). A guarded block swaps the old key (`store.rs:117`). The insert conflicts on the new key (`store.rs:597`).
- **The severity scrub finding (PLAT-07).** Fixed. The scrubber now scrubs `severity_text` (`anomaly/crates/anomaly/src/scrub.rs:603`).

## What I did not check

- I ran no build and no test. MELT-N-1 is a trace through three files. It needs one HTTP request to confirm.
- `melt-runtime` launch code: namespaces, seccomp, cgroups, mounts, `unsafe` blocks in `sys.rs` (24), `translate.rs` (11), `rootless.rs` (10), `plain.rs` (9), `launch.rs` (7). I read `unpack.rs`, `reference.rs` and the outline of `registry.rs` only.
- The scheduler and scale to zero. The Docker and Compose provider path.
- `melt-auth` passkeys, passwords, recovery, rate limiter memory bounds.
- `melt-cred` KMS, key file, lease policy.
- `melt-etl`, `melt-runbook` beyond command execution, `melt-inference` beyond batch listing, `melt-telemetry` beyond the collector start.
- `melt-cli` deploy beyond the spec header and the unknown field rule. Snapshot, backup and restore.
- `forge-flow` and `forge-flow-model` internals: `reduce`, expression evaluation, the YAML parser front end.
- `anomaly` queries, rollups, analysis, the exporter.
- `melt/examples/web-reference` and `melt/examples/wham-demo`.
- HTTP/2 limits in hyper as `melt-http` configures it. Keep-alive behavior after the first request.
- Platform's own guards. Where a finding names Platform, I read only the lines cited.
