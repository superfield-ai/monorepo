# Dependency budget

Every crate in `Cargo.lock` needs one line here. The buy-versus-build procedure in `docs/engineering-strategy.md` section 3 decides each line. Each reason names the step that decides it. A crate with no line goes through the procedure. It keeps a line here or is removed.

## Named exceptions

These are never rewritten in melt. Not as a milestone, not as an experiment. Each has a reason.

| Dependency | Reason |
|---|---|
| Linux kernel | namespaces, cgroups, overlayfs. Step 1: a substrate the brain stands on. |
| Chromium | browser probes. The strategy lists it under "Not yet settled", so no step decides it yet. It waits for the owner. |
| PostgreSQL | the blueprint puts the graph, queue, telemetry, audit, and journal in Postgres. Step 1: the server is a substrate the brain stands on. melt does not rewrite it. The wire client is bought under steps 4 and 5, and `melt-pg` is a thin layer above it (`docs/decisions.md`, 2026-10-10). |
| `rustls` | TLS. Steps 4 and 5: stable, spec-bound, and one mistake leaks every secret. |
| `aes-gcm`, `hkdf`, `hmac`, `sha2` | field encryption envelope, key derivation, event signatures, SCRAM auth to Postgres. Steps 4 and 5: cryptographic primitives. |
| `p256`, `ecdsa` | ES256 JWT signatures and WebAuthn assertion verification. Steps 4 and 5: cryptographic primitives. |
| `argon2` | recovery backup code hashing. Steps 4 and 5: a cryptographic primitive. |

Well-known utilities near cryptography are bought under step 5, never rewritten: `zeroize`, `base64`, `getrandom`, `blahaj`, and `bip39` (owner decision, 9 October 2026, `docs/decisions.md`). Melt still writes two things in this area. `docs/plan.md` drops `jsonwebtoken`. Step 2 builds the layer that carries the trust model. So the thin pinned JWT token layer stays written in melt, over `p256`. The login rate limiter's token bucket stays written as part of melt-auth's login throttling policy (progressive delay, not lockout). Step 2 decides it too. Laplace noise is not written yet. It will be bought under step 5 when differential privacy is built.

## Current dependencies

| Crate | Used by | Reason |
|---|---|---|
| `postgres-protocol` (default features) | `melt-pg` | The Postgres wire codec. It encodes and parses every message. It runs SCRAM-SHA-256 with SASLprep. Steps 4 and 5 decide it. The wire protocol is stable, spec-bound computation (`docs/decisions.md`, 2026-10-10). It is the codec under `tokio-postgres`, from the rust-postgres project. Its source has no pool, no migrations, no macros, and no schema model. `melt-pg` is the thin blocking layer above it (`docs/design/pg.md`). |
| `bytes`, `fallible-iterator` | `melt-pg` | The buffer and iterator types in the codec's API. Both come with `postgres-protocol`. Step 5. |
| `byteorder`, `memchr`, `base64`, `hmac`, `sha2`, `md-5`, `rand`, `stringprep` (with `unicode-bidi`, `unicode-normalization`, `unicode-properties`) | via `postgres-protocol` | Its framing, SCRAM, and SASLprep. Step 5. The SCRAM nonce comes from `rand`'s thread generator, which `getrandom` seeds. `md-5` serves MD5 auth, which `melt-pg` refuses. |
| `rustls` (`ring` provider, `std`, `tls12`) | `melt-pg` | TLS for the Postgres connection. Steps 4 and 5: a named exception above. The `ring` provider avoids a C toolchain. Trust is an explicit certificate authority given as PEM, with no system roots and no way to turn verification off. |
| `aes-gcm`, `hkdf`, `sha2`, `zeroize`, `getrandom`, `base64` | `melt-cred` | Field encryption envelope, per-key derivation, key wiping, OS randomness, envelope encoding. Steps 4 and 5: the crypto crates are named exceptions above. `zeroize`, `getrandom`, and `base64` are small, mature, and ubiquitous. |
| `blahaj` (with `rand`, `hashbrown`, `zeroize`) | `melt-cred` | Shamir secret sharing over GF(256). Step 5: secret sharing is cryptography-adjacent computation, so melt buys it and does not write the arithmetic. It is the maintained fork of `sharks` that fixed a coefficient bias in the original. Melt wraps it for checksummed shares, a verifier, and safe limits. Its field arithmetic is checked in a test against an independent Python computation. |
| `ccsd-protocol` (ccsd) | `melt-cred` | CCSD's version 1 socket protocol for the CCSD client (`crates/melt-cred/src/ccsd.rs`). It owns the framing, the message types, the error codes, and the codec. Steps 3 and 7: two Superfield products need the protocol, so melt links the Superfield library and keeps no copy. `scripts/product-deps.toml` allows the link (`docs/decisions.md`, 2026-10-10). The `golden_*` tests pin the bytes. |
| `ciborium` | via `ccsd-protocol` | Deterministic CBOR under CCSD's protocol. Steps 4 and 5: a mature codec for a public format, ccsd's decision. melt-cred no longer names it. |
| `libc` | `melt-cred`, `melt-worker`, `melt-cli` (tests) | Linux file descriptor checks and process group signals. Step 5: a binding crate keeps the kernel constants and calls consistent with the target platform. |
| `tempfile` | `melt-cred`, tests only | Temporary directories for the CCSD client's socket tests. A dev-dependency that never ships. Step 5: small, mature, and ubiquitous. |
| `p256` (ecdsa) | `melt-auth` | ES256 signing and verification. Steps 4 and 5: a named crypto exception. The token layer around it is written in melt. `docs/plan.md` drops `jsonwebtoken`, and step 2 builds the layer that carries the trust model. |
| `base64`, `getrandom`, `uuid`, `serde_json` | `melt-auth` | Token encoding, key generation, token ids, claims. Step 5: inert computation. |
| `webauthn_rp` (`=0.3.0`, default features off, `bin`, `serde`, `serializable_server_state`) | `melt-auth` passkeys | The WebAuthn relying-party verifier: attestation and assertion parsing, the relying-party id hash, flags, origin, challenge, ES256 signature, and the signature counter. Step 5: inert cryptographic computation, bought and never hand-written (owner decision, 4 November 2026, `docs/decisions.md`). Melt writes only the storage, configuration, rate limit, audit, and session glue around it (step 2). |
| `rsa`, `num-bigint-dig`, `num-iter`, `spin`, `pkcs1` | via `webauthn_rp` | RS256 credential keys. `webauthn_rp` cannot compile RSA out. Step 5: a cryptographic primitive. Only public-key verification is reachable. RUSTSEC-2023-0071 has a reviewed entry in `ci/cargo-audit-ignore.toml`. |
| `p384`, `ed25519`, `ed25519-dalek`, `curve25519-dalek`, `curve25519-dalek-derive`, `fiat-crypto` | via `webauthn_rp` | ES384 and EdDSA credential keys. Steps 4 and 5: cryptographic primitives. `webauthn_rp` also brings `p256` 0.13 and `ecdsa` 0.16 beside the token layer's own `p256` 0.14. |
| `precis-core`, `precis-profiles`, `precis-tools`, `ucd-parse`, `regex-lite` | via `webauthn_rp` | PRECIS (RFC 8264) for the WebAuthn user name and nickname. `precis-tools`, `ucd-parse`, and `regex-lite` run only in its build script. Step 5: inert computation for a public spec. |
| `argon2` (`alloc`), `zeroize` | `melt-auth` recovery | Argon2id for the recovery shard key. Wiping the phrase and entropy. Steps 4 and 5: crypto exceptions listed above. |
| `bip39` (`zeroize` only, with `bitcoin_hashes`, `hex-conservative`, `arrayvec`) | `melt-auth` recovery | The BIP-39 English word list, checksum, and phrase encoding. Steps 4 and 5: it implements a public spec, and it is the rust-bitcoin implementation (owner decision, 9 October 2026, `docs/decisions.md`). Tests prove it decodes the phrases melt's old encoder made and the official vectors. |
| `p256`, `sha2`, `base64`, `getrandom` | `melt-auth` and `melt-http`, tests only | The software authenticator in `crates/melt-auth/tests/support/soft_authenticator.rs`, shared by both crates' passkey tests: an ES256 key, SHA-256 of the client data, base64url, and a random credential id. Steps 4 and 5: crypto exceptions and bought utilities listed above. |
| `sha2` | `melt-auth`, tests only | Pins the `bip39` word list to the SHA-256 of the standard list. Steps 4 and 5: a named crypto exception above. |
| `uuid` (v4) | `melt-data` | Entity ids generated client-side so the id can be authenticated context for field encryption. Step 5: ubiquitous. |
| `serde_json` (with `serde`, `itoa`, `ryu`, `memchr`) | `melt-data`, `melt-queue`, `melt-worker`, `melt-runbook`, `melt-test`, `melt-cli`, `melt-ui` | JSON. Step 5: mature, ubiquitous, and never hand-written (`docs/decisions.md`, 2026-09-29, buy serde_json). The blueprint also names it (IMPL-ARCH-RS-016). |
| `sha2` | `melt-worker`, `melt-runbook`, `melt-etl`, `melt-ui` | Content hashes: task input and output hashes, runbook record and `MELT_DEPENDS_ON` digests, ETL batch digests, and Chord contract pin verification. Steps 4 and 5: a named crypto exception above. |
| `uuid` (v4) | `melt-etl` | Run ids. Step 5: ubiquitous. |
| `csv` (with `csv-core`, `itoa`, `ryu`, `serde`) | `melt-etl` | The CSV record parser for `melt-etl::csv`. Steps 4 and 5: CSV is a public format (RFC 4180) with quoting, embedded newlines, and encoding edge cases, and `csv` is the mature, ubiquitous parser. Melt writes only the template, the per-cell checks, and the quarantine reasons above it (step 2). `serde` is already linked. |
| `hyper`, `hyper-util`, `http`, `http-body-util`, `bytes` | `melt-http`, `melt-ui` | HTTP/1.1 and HTTP/2 server and client. Steps 4 and 5: a stable protocol stack (`docs/decisions.md`, 2026-10-01). The client is `hyper-util`'s pooled client (`client-legacy`). Melt writes only the router, the middleware, and the client layer above it, under step 2. axum is refused under step 6. |
| `hyper-rustls` (`http1`, `http2`, `ring`, `tls12`, default features off) | `melt-http` | The `rustls` connector under the `hyper-util` client. Step 5: it is the rustls project's own connector, small and mature (`docs/decisions.md`, 2026-10-09, melt-http's client). No root store feature is on: trust is the authorities the caller passes as PEM, with no system roots and no way to turn verification off. It brings `tower-service`, a trait-only crate that `hyper-util` already uses. No tower middleware is linked. reqwest stays out under step 6 (see `docs/plan.md`, What melt replaces). |
| `tokio` | `melt-http` | Async runtime that `hyper` and `quinn` require. Step 5: an async runtime is inert computation. Blocking crates keep their thread pools. |
| `rustls`, `tokio-rustls` | `melt-http` | TLS termination. Steps 4 and 5: a named exception above. |
| `uuid` (v4) | `melt-http` | Request ids and trace span ids. Step 5: ubiquitous. |
| `quinn` | `melt-quic` | QUIC transport. Steps 4 and 5: a stable, spec-bound protocol (`docs/decisions.md`, 2026-10-01). Melt writes the frames and the identity handling above it, under step 2. |
| `rustls`, `sha2`, `tokio`, `uuid` | `melt-quic` | Mutual TLS, certificate fingerprints for peer identity, async runtime, trace and span ids. Already listed above, under the same steps. |
| `anomaly` | `melt-telemetry`, `melt-test`, `melt-runtime`, `melt-http` | The Superfield telemetry library: the OTLP model, the scrubber, the `tracing` bridge, W3C trace context, the `episodes` store, the OTLP/HTTP receiver, and probes. Steps 3 and 7: a hard part used beyond one app, so it is a Superfield library. `scripts/product-deps.toml` allows the link. `melt-http` links it for the span row of a request and the conventions checker its tests run (`docs/design/telemetry-conventions.md`). `melt-runtime` links it for the span row, the W3C trace context, and the scrubber, behind a seam it owns, because `melt-telemetry` links `melt-runtime` and the reverse would be a cycle (`docs/design/telemetry.md`, The runtime). `melt-telemetry` tests add `flate2`, `libc`, and `tar` as dev-dependencies for the image builder it shares with the `melt-runtime` tests. |
| `fastenv` (library, default features; one optional cargo feature in tests only) | `melt-runtime` | The Superfield container launcher library: the `Backend` trait and its types behind `LocalProvider` (`crates/melt-runtime/src/provider.rs`), and reservations. The crate's tests alone enable fastenv's optional second backend and its conformance harness; no melt binary links it. Steps 3 and 7: fastenv is the one launcher in the monorepo and a Superfield library (owner decision, 23 October 2026, `docs/decisions.md`; `scripts/product-deps.toml`). |
| `sha2`, `serde_json` | `anomaly` (`conventions`), `melt-http` (`serde_json` only) | The salted hash behind `enduser.pseudo.id`, and the JSON attributes of a request span. Steps 4 and 5: a cryptographic primitive and an inert codec, both already bought above. |
| `tracing`, `tracing-subscriber` (`registry`, `std` only), `serde_json` | `melt-telemetry`, tests only | The tests drive the bridge to OTLP-shaped rows, which lives in `anomaly`. Step 5: `tracing` is the standard Rust API for spans and events. |
| `tracing`, `tracing-subscriber`, `getrandom`, `serde`, `serde_json`, `flate2`, `base64` (0.22) | via `anomaly` | The span API under the bridge, trace and span ids, the OTLP JSON mapping, and gzip bodies. Step 5: inert computation, each already bought above. |
| `opentelemetry-proto` (messages and `with-serde` only), `prost` | via `anomaly` | The OpenTelemetry project's own OTLP messages and the protobuf codec that decodes them. Steps 4 and 5: codecs for a public spec. Nothing in them is hand-written. |
| `subtle` | via `anomaly` | Constant-time bearer token compare in the OTLP receiver. Steps 4 and 5: a cryptographic primitive. |
| `tiny_http`, `ureq` | via `anomaly` | The OTLP/HTTP receiver's server and the OTLP/HTTP client. No step decides these yet. Where HTTP lives for a Superfield library below Melt is under "Not yet settled" in the strategy. It waits for the owner. |
| `serde-saphyr` (with `serde`) | `melt-runbook`, `melt-cli` | YAML for runbooks and `melt doctor`. Step 5: a general-purpose parser. It is the parser workctl itself uses, so a runbook that parses here parses there. |
| `glob` | `melt-runbook` | `MELT_DEPENDS_ON` patterns that decide when a receipt is stale. Step 5: small, mature, and ubiquitous. |
| `base64`, `hkdf`, `sha2`, `zeroize` | `melt-cli` | `melt init-host` derives each role password and the KMS master key with HKDF-SHA256 from the phrase's entropy, encodes them, and wipes every buffer. Steps 4 and 5: crypto exceptions and bought utilities listed above. |
| `oci-spec` (`image` feature only), `tar`, `flate2` | `melt-runtime`, and `tar` and `flate2` in the tests of `melt-cli` and `platform` | The OCI image formats Melt keeps as protocols: manifest, index, configuration, and descriptor types, and the layer archives (tar, optionally gzip). Steps 4 and 5: each is the well-known Rust implementation of its format. Melt writes the store, the verification, and the whiteout handling above it (`docs/design/runtime.md`). |
| `ureq` (`tls`, through `rustls`) | `melt-runtime` | The registry client for pulls by digest. Steps 4 and 5: a small, mature blocking HTTP client. `anomaly` uses it too. Every body is checked against its digest. |
| `rustls` (`ring` provider, `std`, `tls12`) | `melt-runtime` | TLS for registry pulls through `ureq`. Steps 4 and 5: a named exception above. Trust is one authority given as PEM. |
| `libc`, `sha2`, `serde`, `serde_json` | `melt-runtime` | System calls for namespaces, mounts, cgroups, and capabilities (wrapped once in `sys.rs` and the launch child), blob digests, and the service state file. Step 5: each is already bought above. |
| `seccompiler` (default features off) | `fastenv` (moved from `melt-runtime` with the launcher by `fastenv-launcher-from-melt`; melt-runtime installs the programs through `fastenv::launcher::seccomp`) | Compiles the default seccomp filter to BPF. Steps 4 and 5: it is rust-vmm's seccomp compiler, the one Firecracker uses. It is pure Rust with `libc` as its only dependency, so no C toolchain or `libseccomp` is needed. Melt writes only the allow list, taken from moby's default profile (`docs/design/runtime.md`). That profile is vendored as data at `crates/fastenv/seccomp/moby-default.json` for the generator, beside `syscall-numbers.json`, the syscall numbers taken from seccompiler's own tables (Apache-2.0 or BSD-3-Clause). It is Apache-2.0, which allows it in this repository. It is not a crate and nothing links it. |
| `async-imap` (`runtime-tokio` only, default features off) | `melt-etl` | The IMAP client under the IMAP source adapter. Steps 4 and 5: it is the maintained Rust IMAP client, the one Delta Chat ships. Melt writes only the adapter above it (`docs/decisions.md`, 2026-10-09, melt-etl buys async-imap). melt sends `UID SEARCH` and `UID FETCH` through its `run_command` and reads the tagged status itself, because the crate's own helpers drop it. It brings `imap-proto` (the IMAP parser), `nom`, `async-channel`, `stop-token`, `self_cell`, `pin-project`, `pin-utils`, `futures`, `chrono`, `base64`, `thiserror`, and `log`. `async-compression` and its codecs appear in `Cargo.lock` only through the crate's `compress` feature, which is off, so they are never built. |
| `tokio` (`rt`, `net`, `time`, `io-util`), `tokio-rustls` (`ring`, `tls12`, default features off), `rustls` | `melt-etl` | The socket, a single-threaded runtime each blocking `ImapSource` owns, and implicit TLS for IMAP. Steps 4 and 5: each is already bought above. Trust is one authority given as PEM, with no system roots and no way to turn verification off. |
| `subtle` | `melt-cred` | Constant-time compares of the Shamir verifier and of share data. Step 4 decides it: crypto primitives are imported. A hand-written compare loop can be compiled into an early exit. |


Refused Postgres clients. `sqlx` is refused under step 6 and the agentic-first rule. It is mostly macros. Diesel, SeaORM, and other ORMs are refused under step 6. Each brings a schema model. `tokio-postgres` and `postgres` do not fit `melt-pg`'s blocking text API. They ask for binary results for every column. Their `&str` parameter binds only to text types. They run each connection as a background task. `postgres` also builds a tokio runtime for each connection. Every caller of `melt-pg` would have to change.
`melt-core`, `melt-flow`, and `examples/agent-graph` have no external dependency.

## Through studio

`examples/web-reference` is a workspace member. Its tests link studio's `chord-server-rs` as a dev-dependency. It is the Chord server the page connects to and the home of Vamp's publication checks, both Superfield libraries in this monorepo. Steps 3 and 7 place them there, and `scripts/product-deps.toml` allows the link. Nothing in the app's normal dependencies reaches studio. The example's web bundle uses one npm package, `@alpinejs/csp`, pinned in `examples/web-reference/web/bun.lock`. Alpine's standard build compiles directive expressions with `new Function`, which the Content-Security-Policy forbids. Its CSP build does not. The bundle check proves the artifact holds no test code.

| Crate | Used by | Reason |
|---|---|---|
| `chord-server-rs` (studio) | `web-reference`, tests only | The Chord server (`/ws`) and Vamp's `run_checks`. Steps 3 and 7: a Superfield library, and the link is allowed in `scripts/product-deps.toml`. Its `axum` and `tokio-tungstenite` are studio's to justify, and they reach melt through tests only. |
| `cdp-runner` (wham) | `web-reference`, tests only | wham's Chromium driver, as for `melt-ui`. It drives any page by accessibility role and name. The app links no wham renderer. |

## Through wham

`examples/wham-demo` is a workspace member. It imports wham, a Superfield library in this monorepo at `wham/`. Steps 3 and 7 place wham as a Superfield library, and `scripts/product-deps.toml` allows the link. It is imported as the exemplar wasm renderer for `melt-ui`, not to be replaced. `wham-demo` links `melt-ui` with default features off, so `melt-http` does not enter it. `melt-ui` itself links no sibling crate and buys `serde_json` and `sha2` under steps 4 and 5.

| Crate | Used by | Reason |
|---|---|---|
| `ui-core` (wham) | `wham-demo` | wham's host-side form model and widgets. The point of the demo. |
| `wham-test` (wham) | `wham-demo`, tests only | wham's headless `Session`. It builds the wham scene from the adapter with no browser, so the proof runs in CI. Steps 3 and 7: scene inspection is wham's, and the link is allowed in `scripts/product-deps.toml`. Its `png` is wham's to justify. |
| `ui-wasm` (wham) | `wham-demo`, `wasm32` only | wham's WebGL2 renderer and wasm-bindgen glue. |
| `serde`, `serde_json` | via wham | wham's form model serialization. wham's decision. |
| `regex` | via wham | wham's validation rules. wham's decision. |
| `unicode-segmentation` | via wham | wham's text editing. wham's decision. |
| `thiserror`, `once_cell` | via wham | wham's error and lazy-static helpers. wham's decision. |
| `cdp-runner` (wham) | `melt-ui`, tests only | wham's Chromium driver. `tests/browser_steps.rs` drives a melt-http page by accessibility role and name through it. Steps 3 and 7: browser test driving is wham's, and the link is allowed in `scripts/product-deps.toml`. Its `tungstenite`, `ureq`, `tiny_http`, `image`, and `base64` are wham's to justify. |
| `wasm-bindgen`, `js-sys`, `web-sys` | via wham, `wasm32` only | the only way to reach WebGL2 from wasm. |

Crates that arrive through wham are wham's to justify. melt lists them so the lockfile stays readable.

`anomaly` is a Superfield library. `melt-telemetry` links it. Its crates reach every Melt app. Each row names the step of the buy-versus-build procedure that decides it.

| Crate | Used by | Reason |
|---|---|---|
| `tonic`, `prost`, `tokio` (`rt-multi-thread`, `net`, `time`), `tokio-stream` (tests only) | `melt-flow` | The gRPC carrier for flowd's execution-attempt protocol and the protobuf codec for its messages. Steps 4 and 5: a wire protocol bound to a public spec, inert plumbing (`docs/decisions.md`, 2026-10-30). The stubs are generated outside the build and committed. `tonic-build` runs only in a throwaway generator and never ships. `tokio-stream` turns a listener into the incoming stream of the in-process test peer. |
| `prost` | `anomaly`, through `melt-telemetry` | The protobuf codec for OTLP. It is a stable codec bound to a public spec. Step 4 buys it. prost-build generates the OTLP messages from the OpenTelemetry project's .proto files. The protos are vendored and pinned. The generated code is committed and checked against its pins in CI. The metrics protos (`metrics.proto`, `metrics_service.proto`, same pinned commit) are generated the same way and add no crate. prost-build runs only in anomaly's own generator workspace, `anomaly/tools/gen-otlp-proto`. It never ships. |
| `serde` (`derive`), `serde_json`, `hex`, `base64` | `anomaly` | The OTLP JSON mapping of those messages: camelCase keys, hex ids, and base64 bytes. It is inert computation. Step 5 buys it. No OTLP JSON is built by hand. |
| `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-proto` | none, refused | Step 4 refuses them. The SDK is application-layer software that changes on the vendor's strategy. `opentelemetry-proto` always links the SDK, even with only its message features on. anomaly generates the same messages from the protos instead. |
| `ureq` (`tls`), `tiny_http`, `flate2`, `subtle` | `anomaly` | The OTLP/HTTP client and the receiver's small server, gzip bodies, and constant-time token checks. Each is a small, mature library. Step 5 buys it. Where HTTP lives for a library below Melt is an open owner question in `docs/engineering-strategy.md`. `tiny_http` stays as it is until the owner rules. |

## Rules for adding a line

- Name the crate and the melt crate that uses it.
- Name the step of the buy-versus-build procedure that decides it. Say in one sentence why that step answers.
- Prefer a crate with no dependencies of its own.
