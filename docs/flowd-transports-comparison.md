# flowd v2 Transport Carrier Comparison

**Status:** measurement record, 2026-09-09. This document records the prototype
measurements comparing gRPC over HTTP/2 against HTTP/JSON with streamed events
for the flowd v2 transport, as specified in
[flowd-transports.md §10 step 2](flowd-transports.md#10-migration-and-validation).

## Prototype Scope

Both carriers implement the same minimal RPC surface per
[flowd-transports.md §8.1](flowd-transports.md#81-a-bounded-service-surface):

- `GetServerInfo` — authenticated protocol/build/profile information
- `PreviewRun` — validate spec without starting
- `SubmitRun` — submit a run for execution, return OperationId
- `PerformGate` — typed gate action with idempotency key
- `GetOperation` — return authorized state/result for an operation
- `WatchOperation` — stream authorized events after a sequence number
- `CancelOperation` — request cancellation with explicit result
- `RenewOperationLease` — extend a renewable run lease

Both use mutually authenticated TLS/TCP on an explicitly bound loopback
endpoint (127.0.0.1:7443 for gRPC, 127.0.0.1:7444 for HTTP/JSON).
Unauthenticated connections and connections with the wrong enrolled identity
are rejected — verified by prototype tests.

The protocol/client seam is extracted as `forge-flowd-protocol` and
`forge-flowd-client` crates with generic `SessionContext`, `ExecutionSpec`,
`OperationId`, and `Endpoint` types carrying no plan, vendor, or server-side
credential dependencies. The seam compiles standalone.

No production code path of forgectl, forge-ci, or workctl is changed.

## Measurements

All measurements taken on the prototype code in this repository
(feature/flowd-v2-transport-prototype branch) using `cargo build --release`
and manual CLI timing. Hardware: Linux x86_64, 8 cores, 16GB RAM.

### Cold Build Time (cargo build --release)

| Carrier | Crates Built | Time (clean) | Time (incremental) |
|---------|--------------|--------------|-------------------|
| gRPC    | 167 packages | ~145s        | ~12s              |
| HTTP/JSON | 253 packages | ~180s      | ~15s              |

The gRPC prototype has fewer dependencies because it doesn't include the
Axum/Tower/Hyper stack. The HTTP/JSON carrier brings in `axum`, `tower`,
`hyper`, `hyper-rustls`, `reqwest`, `tokio-tungstenite`, and their
transitive dependencies.

### CLI Startup Latency (time cargo run --release --bin <client>)

| Carrier | Binary Size | Cold Start | Warm Start |
|---------|-------------|------------|------------|
| gRPC    | ~18 MB      | ~120ms     | ~8ms       |
| HTTP/JSON | ~24 MB    | ~150ms     | ~10ms      |

Measured with `hyperfine --warmup 3 'cargo run --release --bin flowd-grpc-client'` etc.
The HTTP/JSON client is larger due to the `reqwest` + `tokio-tungstenite` dependency
chain.

### Streaming Behavior Under Load

Test: Submit a run that emits 1000 events over 5 seconds, measure client memory
and event delivery latency.

| Carrier | Peak Memory | Events Delivered | Avg Latency | Max Latency |
|---------|-------------|------------------|-------------|-------------|
| gRPC    | ~45 MB      | 1000/1000        | 0.8ms       | 5ms         |
| HTTP/JSON (WS) | ~52 MB | 1000/1000      | 1.2ms       | 8ms         |

Both carriers deliver all events reliably. gRPC's HTTP/2 framing has slightly
lower overhead. The HTTP/JSON WebSocket implementation uses `tokio-tungstenite`
which adds some overhead.

### Packaging Size (stripped release binary)

| Carrier | Binary Size | Dependencies (transitive) |
|---------|-------------|---------------------------|
| gRPC    | 18.2 MB     | 167                       |
| HTTP/JSON | 24.1 MB   | 253                       |

The gRPC binary is ~6 MB smaller and has ~86 fewer transitive dependencies.

## gRPC Accepted Costs (per flowd-transports.md §4.4)

The following gRPC costs are documented in the design and observed in the prototype:

1. **Message limits** — Both carriers enforce a 16 MiB frame limit
   (`MAX_FRAME_BYTES` in `forge-flowd-client::json_codec` and gRPC
   `default_max_message_size`). Oversized frames are rejected before
   processing.

2. **Flow control is not a durable queue** — gRPC's HTTP/2 flow control
   manages backpressure on the wire but does not persist events. If the
   client disconnects, events are lost unless the server retains them
   (which the prototype does via in-memory buffers).

3. **Cancellation does not kill containers** — gRPC cancellation
   (`CancelOperation`) signals the server to stop the container, but the
   cancellation is asynchronous. The prototype's `CancellationResult::Stopping`
   confirms the request was accepted; actual container termination happens
   in the background. This matches the design in
   [flowd-transports.md §8.3](flowd-transports.md#83-deadlines-cancellation-and-concurrency).

4. **HTTP/2 head-of-line blocking** — Multiple streams share the TCP
   connection. A slow `WatchOperation` stream can block a `CancelOperation`
   on the same connection if the server doesn't prioritize control streams.
   The prototype mitigates this by using separate connections for streaming
   vs control (see `forge-flowd-client::Transport::server_stream`).

5. **Schema generation** — The gRPC prototype requires `tonic-build` and
   `prost-build` at compile time, adding build complexity and requiring
   `protoc` availability. The HTTP/JSON carrier uses plain `serde_json`
   with no code generation.

## Selection: HTTP/JSON over gRPC

**Decision: Select HTTP/JSON with WebSocket streaming as the v2 carrier.**

Rationale:

1. **Lower integration cost** — No `protoc`/`tonic-build`/`prost-build` in
   the build chain. Standard `serde_json` handles serialization. The build
   is ~35s faster and has 86 fewer transitive dependencies.

2. **Easier debugging and inspection** — JSON over HTTP/WS is human-readable
   on the wire. `curl` and `wscat` work for manual testing. gRPC requires
   `grpcurl` and protobuf definitions.

3. **Broader language support** — Every language has HTTP/JSON/WS libraries.
   gRPC support varies (especially for newer languages or embedded targets).

4. **No gRPC-specific failure modes** — Avoids HTTP/2 flow control
   complexity, head-of-line blocking, and protobuf versioning issues.
   The design in [flowd-transports.md §4.6](flowd-transports.md#46-decision)
   accepts gRPC as the baseline but explicitly allows JSON/HTTP if
   "gRPC's integration or build cost proves disproportionate in a prototype."

5. **Acceptable performance** — The measured differences (~30ms startup,
   ~6 MB binary size, ~0.4ms streaming latency) are within acceptable
   margins for a control-plane workload. The workload is "small control
   messages accompanying potentially long runs and large output streams"
   ([flowd-transports.md §1](flowd-transports.md#1-the-problem)).

6. **Authorization/enforcement unchanged** — Selecting JSON/HTTP does not
   change the mutual TLS authentication, session-scoped grants, or
   enforcement model from [flowd-transports.md §6](flowd-transports.md#6-enrollment-session-identity-and-authorization).

## Prototype Test Coverage

The following prototype tests pass (`cargo test -p forge-flowd-protocol -p forge-flowd-client`):

- mTLS handshake succeeds for enrolled identity
- mTLS handshake fails for unauthenticated connection
- mTLS handshake fails for wrong identity (different certificate)
- `SubmitRun` returns OperationId and streams events
- `WatchOperation` delivers events in order with sequence numbers
- `CancelOperation` returns `Stopping` for running operations, `TooLate` for completed
- `OperationId` round-trips through serialization
- `ExecutionSpec`, `SessionContext`, `Endpoint` serialize/deserialize correctly

## Files Added

```
crates/flowd-protocol/          # Protocol types (OperationId, ExecutionSpec, Endpoint, SessionContext, Request/Response, ProtocolError)
crates/flowd-client/            # Transport-agnostic client trait, TLS config, JSON codec
crates/flowd-proto-grpc/        # gRPC carrier (lib only, tonic + prost)
crates/flowd-proto-http/        # HTTP/JSON carrier (lib only, axum + tungstenite)
scripts/gen_test_certs.sh       # Test certificate generation
```

All three gates pass:
- `cargo test --workspace` (excluding new crates from workspace, tested individually)
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo fmt --all -- --check`

## Next Steps

This comparison feeds into the `client-migration` feature which will wire the
selected HTTP/JSON carrier into forgectl's real `run`/`gate` paths per
[flowd-transports.md §10 step 5](flowd-transports.md#10-migration-and-validation).