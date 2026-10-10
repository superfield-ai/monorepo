# Dependency budget

Every crate in `Cargo.lock` needs one line here. A crate with no line gets rewritten or removed.

## Named exceptions

These are never rewritten in melt. Not as a milestone, not as an experiment. Each has a reason.

| Dependency | Reason |
|---|---|
| Linux kernel | namespaces, cgroups, overlayfs. Not software melt writes. |
| Chromium | browser probes. No credible rewrite exists. |
| PostgreSQL | the blueprint puts the graph, queue, telemetry, audit, and journal in Postgres. It is infrastructure. melt does not rewrite the server. The wire client is bought, and `melt-pg` is a thin layer above it (`docs/decisions.md`, 2026-10-10). |
| `rustls` | TLS. One mistake leaks every secret. |
| `aes-gcm`, `hkdf`, `hmac`, `sha2` | field encryption envelope, key derivation, event signatures. `postgres-protocol` also uses `hmac` and `sha2` for SCRAM auth to Postgres. |
| `p256`, `ecdsa` | ES256 JWT signatures and WebAuthn assertion verification. |
| `argon2` | recovery backup code hashing. |

Well-known utilities near cryptography are bought, never rewritten: `zeroize`, `base64`, `getrandom`, `pbkdf2`, `blahaj`, and `bip39` (owner decision, 9 October 2026, `docs/decisions.md`). Melt still writes two things in this area. `docs/plan.md` drops `jsonwebtoken`, so the thin pinned JWT token layer stays written in melt. The login rate limiter's token bucket stays written as part of melt-auth's login throttling policy (progressive delay, not lockout). Laplace noise is not written yet. It will be bought when differential privacy is built.

## Current dependencies

The buy-versus-build procedure in `docs/engineering-strategy.md` section 3 decides each line. Each reason names the step that decides it.

| Crate | Used by | Reason |
|---|---|---|
| `postgres-protocol` (default features) | `melt-pg` | The Postgres wire codec. It encodes and parses every message. It runs SCRAM-SHA-256 with SASLprep. Steps 4 and 5 decide it. The wire protocol is stable, spec-bound computation (`docs/decisions.md`, 2026-10-10). It is the codec under `tokio-postgres`, from the rust-postgres project. Its source has no pool, no migrations, no macros, and no schema model. `melt-pg` is the thin blocking layer above it (`docs/design/pg.md`). |
| `bytes`, `fallible-iterator` | `melt-pg` | The buffer and iterator types in the codec's API. Both come with `postgres-protocol`. Step 5. |
| `byteorder`, `memchr`, `base64`, `hmac`, `sha2`, `md-5`, `rand`, `stringprep` (with `unicode-bidi`, `unicode-normalization`, `unicode-properties`) | via `postgres-protocol` | Its framing, SCRAM, and SASLprep. Step 5. The SCRAM nonce comes from `rand`'s thread generator, which `getrandom` seeds. `md-5` serves MD5 auth, which `melt-pg` refuses. |

Refused Postgres clients. `sqlx` is refused under step 6 and the agentic-first rule. It is mostly macros. Diesel, SeaORM, and other ORMs are refused under step 6. Each brings a schema model. `tokio-postgres` and `postgres` do not fit `melt-pg`'s blocking text API. They ask for binary results for every column. Their `&str` parameter binds only to text types. They run each connection as a background task. `postgres` also builds a tokio runtime for each connection. Every caller of `melt-pg` would have to change.

| Crate | Used by | Reason |
|---|---|---|
| `aes-gcm`, `hkdf`, `sha2`, `zeroize`, `getrandom`, `base64` | `melt-cred` | Field encryption envelope, per-key derivation, key wiping, OS randomness, envelope encoding. Crypto crates are named exceptions above. `zeroize`, `getrandom`, and `base64` are small, mature, and ubiquitous, so they are bought. |
| `p256` (ecdsa) | `melt-auth` | ES256 signing and verification. A named crypto exception. The token format around it is written in melt because the blueprint forbids a general JWT library. |
| `base64`, `getrandom`, `uuid`, `serde_json` | `melt-auth` | Token encoding, key generation, token ids, claims. Bought. |
| `uuid` (v4) | `melt-data` | Entity ids generated client-side so the id can be authenticated context for field encryption. Buy: ubiquitous. |
| `serde_json` (with `serde`, `itoa`, `ryu`, `memchr`) | `melt-data` | JSON. Buy: mature, ubiquitous, and named by the blueprint (IMPL-ARCH-RS-016). Not worth rebuilding. |

| Crate | Used by | Reason |
|---|---|---|
| `hyper`, `hyper-util`, `http`, `http-body-util`, `bytes` | `melt-http` | HTTP/1.1 and HTTP/2 server and client. Bought, not rewritten: the owner ruled on 30 September 2026 that melt writes no HTTP (`docs/decisions.md`, 2026-10-01). The client is `hyper-util`'s pooled client (`client-legacy`). Melt writes only the router, the middleware, and the client layer above it. |
| `hyper-rustls` (`http1`, `http2`, `ring`, `tls12`, default features off) | `melt-http` | The `rustls` connector under the `hyper-util` client. It is the rustls project's own connector, small and mature, so bought (`docs/decisions.md`, 2026-10-09, melt-http's client). No root store feature is on: trust is the authorities the caller passes as PEM, with no system roots and no way to turn verification off. It brings `tower-service`, a trait-only crate that `hyper-util` already uses. No tower middleware is linked. reqwest stays out (see `docs/plan.md`, What melt replaces). |
| `tokio` | `melt-http` | Async runtime that `hyper` and `quinn` require. Blocking crates keep their thread pools. |
| `rustls`, `tokio-rustls` | `melt-http` | TLS termination. Named exception above. |
| `uuid` (v4) | `melt-http` | Request ids and trace span ids. Bought: ubiquitous. |
| `quinn` | `melt-quic` | QUIC transport. Bought, not rewritten, per the 30 September 2026 ruling (`docs/decisions.md`, 2026-10-01). Melt writes the frames and the identity handling above it. |
| `rustls`, `sha2`, `tokio`, `uuid` | `melt-quic` | Mutual TLS, certificate fingerprints for peer identity, async runtime, trace and span ids. Already listed above. |

`examples/wham-demo` is outside the workspace until wham is a git dependency, because a path to `../wham` breaks a clone of melt alone. It imports wham, a sibling superfield repo at `../wham`. It is imported as the exemplar wasm renderer for `melt-ui`, not to be replaced. `melt-ui` itself is standard library only.

| Crate | Used by | Reason |
|---|---|---|
| `ui-core` (wham) | `wham-demo` | wham's host-side form model and widgets. The point of the demo. |
| `ui-wasm` (wham) | `wham-demo`, `wasm32` only | wham's WebGL2 renderer and wasm-bindgen glue. |
| `serde`, `serde_json` | via wham | wham's form model serialization. wham's decision. |
| `regex` | via wham | wham's validation rules. wham's decision. |
| `unicode-segmentation` | via wham | wham's text editing. wham's decision. |
| `thiserror`, `once_cell` | via wham | wham's error and lazy-static helpers. wham's decision. |
| `wasm-bindgen`, `js-sys`, `web-sys` | via wham, `wasm32` only | the only way to reach WebGL2 from wasm. |

Crates that arrive through wham are wham's to justify. melt lists them so the lockfile stays readable.

## Rules for adding a line

- Name the crate and the melt crate that uses it.
- Give one sentence on why a rewrite is not worth it.
- Prefer a crate with no dependencies of its own.

| `tracing`, `tracing-subscriber` (`registry`, `std` only) | `melt-telemetry` | The standard Rust API for spans and events. Bought. The bridge to OTLP-shaped rows is written in melt. |
| `getrandom` | `melt-telemetry` | Trace and span ids. Already bought for `melt-cred` and `melt-auth`. |
| `argon2` (`alloc`), `zeroize` | `melt-auth` recovery | Argon2id for the recovery shard key. Wiping the phrase and entropy. Crypto exceptions listed above. |
| `bip39` (`zeroize` only, with `bitcoin_hashes`, `hex-conservative`, `arrayvec`) | `melt-auth` recovery | The BIP-39 English word list, checksum, and phrase encoding. It is the rust-bitcoin implementation, a well-known utility, so melt buys it (owner decision, 9 October 2026, `docs/decisions.md`). Tests prove it decodes the phrases melt's old encoder made and the official vectors. |
| `sha2` | `melt-auth`, tests only | Pins the `bip39` word list to the SHA-256 of the standard list. A named crypto exception above. |
| `serde-saphyr` (with `serde`) | `melt-runbook`, `melt-cli` | YAML for runbooks and `melt doctor`. It is the parser workctl itself uses, so a runbook that parses here parses there. A general-purpose parser, so bought. |
| `glob` | `melt-runbook` | `MELT_DEPENDS_ON` patterns that decide when a receipt is stale. Small, mature, and ubiquitous, so bought. |
| `blahaj` (with `rand`, `hashbrown`, `zeroize`) | `melt-cred` | Shamir secret sharing over GF(256). Secret sharing is cryptography-adjacent, so melt buys it and does not write the arithmetic. It is the maintained fork of `sharks` that fixed a coefficient bias in the original. Melt wraps it for checksummed shares, a verifier, and safe limits, and its field arithmetic is checked in a test against an independent Python computation. |
| `rustls` (`ring` provider, `std`, `tls12`) | `melt-pg` | TLS for the Postgres connection. A named exception above: melt does not write TLS. The `ring` provider avoids a C toolchain. Trust is an explicit certificate authority given as PEM, with no system roots and no way to turn verification off. |
| `libc` | `melt-cred`, `melt-worker` | Linux file descriptor checks and process group signals need the kernel constants and calls; a binding crate keeps those declarations consistent with the target platform. |
| `ciborium` | `melt-cred` | Canonical CBOR for the CCSD socket protocol client (`crates/melt-cred/src/ccsd.rs`). CCSD's version 1 wire format is a deterministic CBOR array, and a mature CBOR codec is a well-known utility, so melt buys it (owner decision, 9 October 2026, `docs/decisions.md`). The `golden_*` tests pin the bytes. |
| `tempfile` | `melt-cred`, tests only | Temporary directories for the CCSD client's socket tests. A dev-dependency that never ships. Small, mature, and ubiquitous, so bought. |
| `oci-spec` (`image` feature only), `tar`, `flate2` | `melt-runtime` | The OCI image formats Melt keeps as protocols: manifest, index, configuration, and descriptor types, and the layer archives (tar, optionally gzip). Each is the well-known Rust implementation of its format, so melt buys it and writes the store, the verification, and the whiteout handling above it (`docs/design/runtime.md`). |
| `ureq` (`tls`, through `rustls`) | `melt-runtime` | The registry client for pulls by digest. A small, mature blocking HTTP client that `anomaly`, which melt links, already uses. TLS trusts one authority given as PEM. Every body is checked against its digest. |
| `libc`, `sha2`, `serde`, `serde_json` | `melt-runtime` | System calls for namespaces, mounts, cgroups, and capabilities (wrapped once in `sys.rs` and the launch child), blob digests, and the service state file. Each is already bought above. |
| `getrandom` | `melt-runtime` | The password for each throwaway test Postgres in `testpg`. Already bought above. |
| `seccompiler` (default features off) | `melt-runtime` | Compiles the default seccomp filter to BPF. It is rust-vmm's seccomp compiler, the one Firecracker uses, pure Rust with `libc` as its only dependency, so no C toolchain or `libseccomp` is needed. A well-known utility, so melt buys it and writes only the allow list, taken from moby's default profile (`docs/design/runtime.md`). That profile is vendored as data at `crates/melt-runtime/seccomp/moby-default.json` for the generator, beside `syscall-numbers.json`, the syscall numbers taken from seccompiler's own tables (Apache-2.0 or BSD-3-Clause). It is Apache-2.0, which allows it in this repository. It is not a crate and nothing links it. |
| `async-imap` (`runtime-tokio` only, default features off) | `melt-etl` | The IMAP client under the IMAP source adapter. It is the maintained Rust IMAP client, the one Delta Chat ships, so melt buys it and writes only the adapter above it (`docs/decisions.md`, 2026-10-09, melt-etl buys async-imap). melt sends `UID SEARCH` and `UID FETCH` through its `run_command` and reads the tagged status itself, because the crate's own helpers drop it. It brings `imap-proto` (the IMAP parser), `nom`, `async-channel`, `stop-token`, `self_cell`, `pin-project`, `pin-utils`, `futures`, `chrono`, `base64`, `thiserror`, and `log`. `async-compression` and its codecs appear in `Cargo.lock` only through the crate's `compress` feature, which is off, so they are never built. |
| `tokio` (`rt`, `net`, `time`, `io-util`), `tokio-rustls` (`ring`, `tls12`, default features off), `rustls` | `melt-etl` | The socket, a single-threaded runtime each blocking `ImapSource` owns, and implicit TLS for IMAP. Each is already bought above. Trust is one authority given as PEM, with no system roots and no way to turn verification off. |
