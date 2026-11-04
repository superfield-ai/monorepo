# Decisions

This is the only place Melt's direction changes. `README.md` and `docs/plan.md` set the direction. An entry that changes direction names the owner's decision and its date. An entry marked "owner confirmation pending" records a past choice the owner has not confirmed. It agrees with the README and `docs/plan.md`, and it changes nothing until the owner confirms it. No other document, the engineering plan included, can change direction.

Every other entry records one non-obvious engineering choice inside that direction: date, choice, alternatives, reason.

## 2026-11-04: Melt's docs say what melt-auth provides, which launcher is the default, and how apps build on melt

Status: engineering reconciliation inside the existing direction, for feature `melt-docs-reconcile-auth-runtime-framework` (downstream consumer finding 13). It changes no direction. It rewords three statements that contradicted the code or a later owner decision, and it keeps what each meant. The owner may change any of them here.
Choice, auth: the README, `docs/architecture.md` and the `web-reference` package description no longer say the example uses "melt-auth sessions" as if the example built them. Since `melt-auth-browser-session-login`, `melt_auth::session` provides the browser session cookie (a signed user token in an HttpOnly, Secure, SameSite=Strict cookie, revocation checked on every request), and the example uses it and builds no token or cookie of its own.
Choice, runtime: the `melt-runtime` row in `docs/architecture.md`, the opening of `docs/design/runtime.md` and the crate's own doc comment follow the 2026-11-01 owner decision. They no longer call the launcher Melt's only runtime. They no longer say the native and Docker providers, the scheduler and the deploy integration are designs with no code. The legacy launcher is the default. The native provider is opt-in and experimental. The native deployment client, `NativeLauncher` and the scheduler controller are built with advisory evidence.
Choice, framework: `docs/plan.md` said melt is a reference implementation and not a framework. Consumers build on melt through `melt new`, which writes an app that links melt's crates at a pinned tag (`docs/design/new.md`), and the conformance ledger counts rules as `framework` when a melt crate provides them (`docs/engineering-plan.md`, ledger statuses). The sentence meant that a melt app owns its whole stack and is not bound to a vendor's framework. plan.md now says melt is a reference implementation that apps build on, and that the app keeps its own code. The ledger status name `framework` is unchanged.
Alternatives: keep "not a framework" and rename the ledger status (a change to `melt check` and the ledger format, out of this feature's scope); call melt a framework (that would change direction, which needs an owner decision).
Reason: the docs must match the code on the trunk, and plan.md, the README and `docs/design/new.md` must not contradict each other. Each rewording keeps the earlier meaning, so no owner decision is needed.
Tests: `bash scripts/check-melt-doc-reconcile.sh` fails when a stale phrase returns, or when the `melt-runtime` row loses the 2026-11-01 statement. `bash tests/melt-doc-reconcile-selftest.sh` proves each case.

## 2026-11-04: melt-inference keeps a provider-neutral seam and imports rig-core provisionally (plan rule 2)

Status: owner decision, 4 November 2026 (the decision session of feature `melt-inference-client`). It changes direction under plan rule 2, "Keep protocols, drop vendors": the Claude Messages and Message Batches APIs are a vendor API, so where vendor wire code lives is an explicit ruling.
Options: (A) the vendor adapter lives in the consuming app; (B) a recorded Claude exception inside Melt, with a thin wire of Melt's own on melt-http; (C) an OpenAI-compatible adapter; (D) a provisional import of an open-source multi-vendor inference crate behind the Provider trait, which the owner chose on 4 November 2026 as a way to proceed until the problem space is better understood.
Chosen: option D. The crate is `rig-core`, pinned exactly at `=0.46.0` with `default-features = false`, with `rig-http` 0.46.0 beside it. It is an owner-directed provisional exception to the vendor-SDK refusal in the buy-versus-build procedure (step 4 of `docs/engineering-strategy.md` section 3). Step 6, the framework refusal, is waived for it too: rig-core compiles its agent, vector-store, tool and loader modules in, and Melt never calls them.
Review trigger: a second consumer adopts melt-inference, or the crate fails the Provider conformance suite, whichever comes first. A rig-core minor release that Melt must take for a fix also reopens this entry, because rig ships breaking changes as minor bumps.
How it is kept swappable: `crates/melt-inference/src/bought.rs` is the only module that names the crate, and it compiles only with the optional cargo feature `bought-adapter`, which is off by default. rig-core is used as a codec: `Wire::encode` builds the request and `decode_reply` reads the reply from bytes already received. rig never sends anything. The transport is always melt-http, and the key never reaches rig. The Provider conformance suite (`crates/melt-inference/tests/conformance.rs`) runs for the reference adapter always and for the rig-core adapter with the feature on.
Evaluation order (owner direction, 4 November 2026): rig-core and similar multi-vendor Rust libraries were investigated first, before building a thin layer or choosing an Anthropic-specific crate. Then other multi-vendor libraries, then Anthropic-specific unofficial crates, then a thin layer of Melt's own as the fallback. Each candidate was judged against the transport filter (the Melt HTTP stack is hyper with hyper-rustls on ring, and plan.md drops reqwest) and then run through the same conformance suite.
rig-core: version tried: 0.46.0 (released 31 October 2026); reqwest off and melt-http transport: yes, `default-features = false` leaves no reqwest, TLS, tokio or hyper in its tree, and Melt's client sends what rig's codec encodes over melt-http; Anthropic coverage: Messages yes, Message Batches no, document blocks yes, structured output yes; outcome: adopted, as a codec only behind `bought-adapter`, because it is the one multi-vendor crate that passes the transport filter (procedure step 5 for the codec, with the owner's exception to steps 4 and 6). Batches, the ledger, the citations refusal and the credential handoff stay Melt code on melt-http.
Other candidates: genai, llm, swiftide, langchain-rust, ollama-rs and the Anthropic-specific crates (misanthropic, claudius, crimson-crab, adk-anthropic, anthropic-ai-sdk) each need reqwest, which plan.md drops, so each fails the transport filter. siumai-protocol-anthropic is a codec with no HTTP and no batches, a beta release, and stays the fallback codec-only candidate. If rig-core fails the conformance suite, the fallback is option B without a new ruling.
Tests: `cargo test -p melt-inference --features bought-adapter --test conformance`; `crates/melt-inference/tests/structure.rs` holds the seam; `bash scripts/check-melt-inference-deps.sh` holds the pins, licences, `docs/deps.md` lines and the dependency tree.
Consequence: Melt carries an Anthropic-shaped wire in two places, the bought codec and the reference adapter the test double speaks. Neither owns a transport. A second vendor is a second codec behind the same trait.

## 2026-11-04: melt-inference grounding and spend

Status: engineering choices inside the owner decision above, for feature `melt-inference-client`. The open questions in the feature's handoff were settled from canon: each takes the default the handoff proposed, because the feature's scope excludes a durable ledger and any migration, and nothing in `docs/plan.md` or the design rules asks for more. The owner may change any of them here.

### Quote grounding

`grounding::check_quotes` applies one normalization to the source and to each quote: every run of Unicode whitespace becomes one space, and leading and trailing whitespace is trimmed. Case, punctuation, curly versus straight quotes and Unicode composition stay significant, so no unicode-normalization crate is added. The caller names quote fields as an explicit list of JSON pointers. A schema annotation is a later convenience. An ungrounded quote is returned in the report, never dropped, rewritten or retried, and usage is settled either way.

### Citations and structured output are separate modes

The request has one `mode` field. `RequestSpec::build` refuses citations with a structured output as `InferenceError::CitationsWithStructuredOutput`, before any reservation, credential load or traffic. There is no combined mode. A provider without a mode returns `UnsupportedMode` instead.

### Spend reservation lifecycle

Reserve all items in one critical section, settle each at its reported usage, release the rest, flag an overrun with `OverCap` and refuse later work only by the normal cap rule. Cancel releases after the provider confirms. A dropped handle keeps its hold. The ledger is in process memory only. Without a durable ledger, a process that restarts and does not adopt its batch handles can pass the cap. The durable-ledger question takes option (a): the app stores each serialized `BatchHandle` record and calls `adopt_batch` after a restart, which refuses when adoption would pass the cap. Options (b), a durable reservation store in melt-inference with a migration, and (c), refusing batches unless the app supplies a persistence callback, wait for the owner.
Tests: `crates/melt-inference/tests/grounding.rs`, `citations.rs` and `batch_spend.rs`. `cargo test -p melt-test --test docs_structure` fails if this section or its design-doc twin loses a heading or the restart-gap sentence.

## 2026-11-04: melt-auth buys its passkey verifier, webauthn_rp, and writes only the glue

Status: owner decision, 4 November 2026. Passkey support is required, and it ships in `melt-auth-browser-session-login` beside the browser session cookie. The same day the owner corrected an earlier note: passkeys are delicate cryptography, so the WebAuthn protocol is bought and never hand-written. This agrees with "Buy versus build" in `docs/engineering-strategy.md` section 3. A WebAuthn verifier is inert computation (step 5), and section 8 lists rewriting cryptography as a non-goal.
Choice: `melt-auth` links `webauthn_rp` at exactly `=0.3.0`, with default features off and the features `bin`, `serde`, and `serializable_server_state`. The library parses the attestation object and the client data, checks the relying-party id hash, the user-present and user-verified flags, the origin, the challenge, the ES256 signature over the authenticator data and the client data hash, and the signature counter. Melt writes no CBOR, COSE, attestation, or signature-verification code. Melt writes the glue that step 2 assigns to it (`crates/melt-auth/src/passkey.rs`): ceremony, credential, and counter rows in Postgres through `melt-pg`, the relying-party id and the allowed origin from the deploy configuration (never from the request `Host` header), a single-use challenge bound to one user that lives at most 300 seconds, the owner check on a credential id, the existing `LoginGuard` rate limiter, an audit row for every success and failure, and the hand-off to the session cookie.
Filters it passed (checked with `cargo tree -p melt-auth` on 4 November 2026): no OpenSSL, no `native-tls`, no `aws-lc-sys`, and no HTTP client in its tree. It is MIT OR Apache-2.0. It uses no `serde` derive, no `thiserror`, and no `tracing`. It accepts attestation `none` and self-attested `packed` only, and refuses every other format. Its ceremony state encodes to bytes, so it lives in a Postgres row and survives a restart. `scripts/check-melt-auth-deps.sh` fails if `openssl` or `native-tls` ever enters `cargo tree -p melt-auth`.
Costs, stated plainly: its last crates.io release is April 2025, it has one maintainer and no external audit, and it brings a second generation of `p256`, `ecdsa`, and `crypto-bigint` beside the one the token layer uses. It cannot compile RSA out, so it brings `rsa`, which carries RUSTSEC-2023-0071 with no fixed version. The advisory is the Marvin timing side channel on private-key operations. `webauthn_rp` only verifies RS256 signatures with public keys, and Melt holds no RSA private key, so `ci/cargo-audit-ignore.toml` carries a reviewed entry for it. RUSTSEC-2026-0387 (`crypto-bigint` 0.5.5) is not in the pinned advisory database (`ci/advisory-db.rev`), so `cargo audit` does not report it and it has no entry yet.
Alternatives: `webauthn-rs` `=0.6.2` is the fallback. It is the most used and most reviewed verifier and shares the token layer's `p256` generation, but it is MPL-2.0, not permissive, and macro heavy, so it needs an explicit owner exception before use. No exception is granted. `passkey-auth` 0.1.3 is six months old with one maintainer and accepts formats Melt would have to refuse. `passkey-rs` has no relying-party verifier. Writing the protocol in Melt is refused by the owner direction above.
Reason: step 5 of the buy-versus-build procedure. Blueprint rule IMPL-AUTH-RS-002 (`blueprint/rules/implementations/rs/auth-rs.yaml`) names `webauthn-rs`. Melt chose `webauthn_rp` because it is the only candidate that passes every filter without a licence exception. The rule wording follow-up belongs in the blueprint plan.
Counter policy (the owner may change it): a credential whose stored counter is above zero must report a strictly greater counter, or the assertion is refused. A counter of zero reported again is accepted, because synced passkeys always send zero. This is the library's `SignatureCounterEnforcement::Fail`.

## 2026-11-04: melt-etl reads HTTP APIs through melt-http, with a position cursor and a retry bound inside the adapter

Status: engineering choice inside the owner's direction (the melt-etl framework). Feature `melt-etl-http-api-source`. It changes no direction.
Choice: `melt_etl::http::HttpApiSource` implements the existing `Source` trait over `melt_http::Client`, the pooled hyper client melt already has. The cursor is the element's integer sort position, plus an optional numeric tie field, sent back as the `after` query parameter. Identity is a response header, a field of an identity endpoint, or a fixed label, and it is checked again on every list response, so a change mid-run is a contract error. Item ids are `<identity>:<api id>`. Transport errors, timeouts, 429 and 5xx are retried inside one call with doubling backoff to a cap, honouring `Retry-After` under the same cap, at most `max_attempts` tries. Any other status, an oversize body, or a body that is not a JSON array fails at once. `HttpApiConfig::max_overlap` bounds `Config.overlap` through `check_runner_config`. An element with no usable position is a bad item placed just after the element before it, at that position with the tie raised by one.
Alternatives: a second HTTP client such as `reqwest` (a second stack with its own TLS and trust model); a retry loop in the shared runner (it would change IMAP and the run ledger, and is its own feature); opaque page tokens or offsets (ETL-X-006 forbids page numbers as cursors, and a token cannot be compared); a `Config.overlap` ceiling in the runner (it also bounds IMAP, so it is its own feature); a contract error for an element with no position (it would stop the stream on one malformed element).
Reason: step 1 of the buy-versus-build procedure finds melt-http in the tree, with PEM-only trust, a redacted bearer token, and a call deadline. The runner already owns durability, epochs, quarantine and the ledger, so the adapter adds only what the trait leaves to a source. Retry inside the adapter keeps one run as one ledger row.
Tests: `crates/melt-etl/tests/http_api.rs` runs the adapter through `Runner::run` into real Postgres against a local paged HTTP double. `cargo test -p melt-etl --lib http` covers config checks, key escaping, classification, the backoff schedule, the `Retry-After` cap and the overlap bound. Defeat runs are recorded in the feature handoff.
Consequence: no change to the `Source` trait, the runner, or the ETL DDL, so no migration. Retry counts are not in `etl_runs`. A fixed identity label cannot detect a reset of the API.

## 2026-10-23: melt-runtime calls a container provider, fastenv by default, and schedules workers on demand

Choice: owner decision of 23 October 2026. It changes direction. fastenv is the one container launcher in the monorepo. `melt-runtime`'s own launcher (namespaces, cgroups, overlay, seccomp, rootless and unprivileged tiers) moves into fastenv, with the OCI image store and layer unpack, so one store holds each layer once. `melt-runtime` keeps deploys, health checks, rollback, and service records. It starts containers through a provider. fastenv is the default provider. `melt-runtime` links fastenv's library crate, and the library's `Native` backend is a client of the fastenv service seam (`crates/fastenv/docs/service-seam.md`). Docker and Compose form a second provider an operator may choose. Its roles are testing, debugging, and an on-ramp and off-ramp: a user can move an app onto Melt from Docker, or off Melt to Docker, so Superfield and Melt carry no lock-in. It is not the production path. The in-house runtime is the production path, because it fuses telemetry, credentials, and other infrastructure into the container itself. The provider spec must name each fused service the Docker provider keeps, and each one it drops. `melt-runtime` also gains a scheduler. It listens to an app's task source, such as `melt-queue` or a websocket from the app's database. It starts a worker container when work arrives. The container stays warm for later tasks and stops after an idle period. The first task pays a cold start. fastenv's fast start and Rust's fast program start keep that small. The aim is efficiency on hardware, energy, and storage for background compute that agents start, stop, and loop all day. The plan's premise records it. A typical layout: a Firecracker VM per org (fastenv's optional tier), a melt container inside it running `melt-runtime`, and nested worker containers that `melt-runtime` starts through fastenv. Confirmed by the owner on 23 October 2026 and reconciled on 27 October 2026: native nesting requires recursive containment and parent-owned lifetime with independent non-escalation enforcement (`crates/fastenv/docs/prd.md`, `docs/technical/fastenv-nesting.md`). Sibling services (peer containers started beside the melt container by the trust domain service) are explicitly distinct and never count as native nesting acceptance. Engineering mechanism feasibility belongs to the bounded prototype without weakening RL-1 through RL-9 or payload I-5. `melt-runtime` asks the fastenv service of its trust domain over a mounted socket, and that service starts the worker beside the melt container. fastenv's claim I-5 forbids a job from creating any namespace, so a container cannot start a container. The design is `docs/technical/runtime-architecture/README.md` at the repository root.
Alternatives: keep two launchers, with `melt-runtime` launching nested containers inside the VM; put the scheduler in `melt-worker` or a new crate; require the Firecracker VM.
Reason: the owner ruled that fastenv's documents were too narrow. fastenv serves any container use, not only agents. Two launchers are one hard part built twice (`docs/engineering-strategy.md`). A provider lets a user keep Docker or Compose without Melt requiring it. The scheduler belongs with the code that starts containers, so `melt-worker` stays the loop inside one container.
Consequence: this supersedes the launcher half of the 2026-10-09 entry below. Melt links fastenv's library crate, under the 9 October 2026 entry, and `scripts/product-deps.toml` gains the melt to fastenv link. `melt-runtime` is the fused composition of Superfield libraries: fastenv, anomaly, and ccsd, tightly coupled on purpose. Each library stays loosely coupled and usable alone. Docker is an optional backend of the fastenv library, off by default. Plan rule 2 and M1 in `docs/plan.md` are amended. `docs/design/runtime.md` and `docs/design/runtime-unprivileged.md` describe the launcher until it moves. The reconciled runtime contract is published in `crates/fastenv/docs/service-seam.md` ("Runtime contract, version 1"), `docs/design/runtime.md` ("Provider contract") and `docs/design/deploy.md` ("Provider and profile selection"). Those sections are designs, and no code implements them yet. The native core has no root tier. Melt's existing root tier is not moved into the fastenv core.

## 2026-10-13: melt-runtime starts containers as an ordinary user, and root is an explicit opt-in

Choice: owner decision of 13 October 2026. `Runtime::open` works as an ordinary user: the rootless tier of `docs/design/runtime-unprivileged.md`, tried after root and before the unprivileged tier, used when the host meets its prerequisites. A launch adds a user namespace to the same steps: the parent maps container id 0 to the host user and ids 1 to 65535 to the user's subordinate range with `newuidmap` and `newgidmap`, puts the container in a cgroup below the user's systemd-delegated subtree, and the child mounts overlayfs (`userxattr`) inside the user namespace. Layers are unpacked, and trees are deleted, by a helper process that holds the user namespace, because the host user does not own files with subordinate ids. Rootless services run on the host network only. `testpg` and `testmail` run rootless with Postgres told a free 127.0.0.1 port. Root mode is chosen by running the process as root and keeps working unchanged. `Runtime::open` names each missing host prerequisite. The AppArmor profile names one stable directory for test binaries, `MELT_TEST_RUNTIME_BIN`.
Alternatives: keep root as the only mode (the owner refused it); a container runtime binary such as `crun` or `podman` (plan M1: no other runtime binary); `fuse-overlayfs` or `unshare` binaries (more host software for what the kernel does since 5.11); a private network through `passt` or `slirp4netns` (not installed, documented as optional, a later feature); one AppArmor profile per cargo test binary (the path changes with every build).
Reason: the owner's decision that melt must not need root to start containers. The open question "Does `melt-runtime` need rootless mode on day one?" is closed.
Consequence: `docs/design/runtime.md` "Host requirements" lists what the host needs for each mode. A rootless service cannot use a private network, so `publish_loopback` and the in-namespace probe need root. A rootless test run needs the `uidmap` package, a subordinate range, the AppArmor profile, and the cgroup delegation, none of which the runtime can install.

## 2026-10-19: the bridge network drives `ip`, `nsenter`, and `nft`, and imports no netlink library

Status: engineering choice inside the owner's direction (the melt-runtime launcher, `docs/design/runtime.md`). Feature `melt-runtime-private-network`. It changes no direction.
Choice: a bridged container's veth, bridge, and policy are set up by the host's `ip`, `nsenter`, and `nft` programs, called with fixed arguments. Melt keeps one lease file per container and no other state.
Alternatives: `rtnetlink` or `netlink-packet-route` (already in the lock file as transitive crates), which would give typed netlink messages in the launcher's own process; a shell script; a new bridge device per container.
Reason: step 3 of the buy-versus-build procedure decides the build, because isolation is one of the hard parts. Step 5 would import a netlink codec, but its async runtime and its message layers would add a second model of the network to the launcher. The kernel tools are the substrate, and they are on every host that the launcher already needs. The cost is three host programs on the `PATH`, and a failure names the program and its stderr.
Tests: `crates/melt-runtime/tests/bridge.rs`, `an_app_reaches_postgres_by_name_and_the_host_cannot`, as root (`sudo -E cargo test -p melt-runtime --test bridge`). Defeat run: with the database on `Network::Host`, the test fails at its bridge-address check. The unit tests in `net.rs` cover the policy text, the address allocation, and the hosts file.

## 2026-10-13: melt-ui validates Chord specs against runtimeVersion 1 and serves role-scoped surfaces

Choice: `melt-ui` validates Chord domain specs against `runtimeVersion` 1 using vendored, hash-pinned copies of `chord/schema.json` and `chord/capabilities.json` checked against `chord/runtime-v1.pin.json`. It derives a frozen `Authority` from the baseline spec, serves role-scoped surfaces where ungranted affordances are excluded, and enforces authority so unprivileged actions fail with the normative Chord reason string (`role '<role>' lacks capability '<cap>'`).
Alternatives: link `studio/chord-server-rs` as a path dependency (rejected: `scripts/product-deps.toml` allows no link from `melt` to `studio` or `chord`, and the strategy section 3 forbids unlisted cross-product crate links); parse the wire contract dynamically from the network (rejected: self-contained execution and hermetic CI); allow clients to evaluate action expressions locally (rejected: the authoritative server is the sole action boundary, constraint C6).
Reason: the acceptance criteria of `melt-ui-chord-validator` (M8 generative company UI, customer outcome 1 in strategy section 7: a company sees a surface scoped to each person's role). Steps 4 and 5 of the buy-versus-build procedure buy `serde_json` and `sha2` for parsing and pin hashing; the domain validation, authority gating, and role scoping are written in Melt as reusable framework behavior.
Consequence: `melt-ui` links no sibling crate, upholding `scripts/product-deps.toml`. The contract pin ensures compatibility with `chord/runtime-v1.pin.json`.

## 2026-10-13: `melt deploy` runs on the host network, mounts secrets as files, and rolls back from a record

Choice: `melt deploy` (`docs/design/deploy.md`) takes one YAML spec of jobs and services. Services that must reach each other run on the host network, with the database on 127.0.0.1. The launcher gained bind mounts, and a secret is a host file that `melt deploy` copies to `<root>/secrets/<service>/` (0400, owned by the service's numeric user) and mounts read-only at `/run/secrets`. A spec refuses an environment variable named like a secret. A host-network service stops before its replacement starts. Each run compares fingerprints (configuration and the hash of each secret) with `<root>/deploy/current.json`, so an unchanged release does nothing. A failed health check rolls back by deploying the recorded configuration of every replaced service again. Platform's secrets use `PLATFORM_TOKEN_FILE` and `PLATFORM_DB_PASSWORD_FILE`.
Alternatives: a veth, a bridge, and nftables per container (the real network policy, a large change to the host's network state, left as the next step); pass secrets through the environment (visible in `/proc/<pid>/environ` and recorded in the state file); `Runtime::rollback` for the rollback (it deploys the old digest with the new spec, so a configuration change would not be undone, and it needs a changed digest); copy secrets into the container's overlay at launch (they would sit on the overlay's disk and a read-only mount would not be possible); mount with `mount(2)` before the pivot (a link in the image could send the mount to the host, which the post-pivot `move_mount` rules out).
Reason: the acceptance criteria of `melt-manifests-deploy` ask for a deploy that runs Platform's edge, Git worker, and database as digest-pinned images, rolls back a bad release by health check, and does nothing on a repeat. The host network is the smallest model that lets the edge reach Postgres on a test host, and the cost is that a replacement cannot start beside its predecessor, so those services stop first and have a short outage. The network policy rules (DEPLOY-C-030, ENV-C-007, ENV-C-021, WORKER-C-006) stay pending for that reason.
Consequence: the production host is not chosen, and this proves the deploy on a test host only. A rollback restores images and configuration, not data. The edge and its Git worker are one workload because Platform's edge starts the worker as a child.

## 2026-10-30: testpg and testmail may be asked for the native provider, and it is refused today

Choice: feature `melt-runtime-testhelpers-native` adds explicit backend selection (`MELT_TEST_BACKEND`, `TestPg::start_on`, `TestMail::start_on`). The legacy launcher stays the default and no consumer moves. A native request is judged field by field against the recorded observation of the native client (`testrt::NATIVE_OBSERVED`, every capability false) and refused as unsupported before any pull or start, with no fallback.

Reason: the native client's recorded limits (`docs/design/deploy.md`, "Native deployment client, as implemented") are that the image tree and volume data are fenced but not mounted into the job, the spec mapping has no `user`, no ports and only tcp and http health, and no run used the real server. Postgres's entrypoint must start as root (2026-10-12 above), so a trivial or placeholder image would pass while the real helper would not (`docs/technical/runtime-architecture/12-roadmap.md`, step 5).

Consequence: no helper acceptance case ran on the native provider. The existing TLS, auth, seed, role and readiness cases still run on the legacy launcher only. Open owner decisions, left open: the image-user and mount profile the native tier supports for Postgres, and any default switch. A flag in `NATIVE_OBSERVED` may become true only with an observed run on the real server that names its evidence.

## 2026-10-12: testpg and testmail run on melt-runtime's launcher

Choice: `melt_runtime::testpg` and `melt_runtime::testmail` start their servers through `melt_runtime::Runtime::run`, with no Docker CLI. The launcher gained `Container::publish_loopback` (a random 127.0.0.1 port, copied into the container's network namespace by a thread that `setns`es there), `ServiceSpec::user` (a named user that replaces the image's, which `testpg` does not use: the postgres entrypoint must start as root), and `Container::put_file` and `read_file` (through `/proc/<pid>/root`). The images are pinned by digest (`postgres:16`, `greenmail/standalone:2.1.3`) and pulled once into a persistent store under the build's `target`. The registry client still has no system roots: the helper passes the host's CA bundle as its explicit authority. `psql` and readiness use `melt-pg`, which `melt-runtime` now depends on (`melt-pg` dev-depends on `melt-runtime`, which cargo allows). `TestPg::enable_tls` uses the host's `openssl` and `put_file`. The guards changed with the backend: `no_docker.rs` became `no_launcher.rs`, and `containers_only.rs` checks the pinned image, a loopback-only listener, and that no source runs the Docker CLI.
Alternatives: publish through a veth, a bridge, and nftables (the `melt deploy` network, far more than tests need, and it changes host network state); run on the host network and pick a port with `-c port` (a port clash between parallel tests, and every test sees the host's loopback); an `exec` into the container (a second clone path in the multi-threaded child, which the design warns about) for `psql`, `pg_isready`, and `openssl`; export `docker save` tarballs in CI (keeps Docker in the loop); give the registry client system roots (breaks the TLS rule that trust is an explicit authority).
Reason: the owner's 2026-10-09 decision that melt drops Docker, and the acceptance criteria of `melt-testpg-on-launcher`. This supersedes "testpg uses the docker CLI for now" (2026-09-29) and the part of "Postgres tests run only in containers" that names the DIY docker-CLI pattern. The rest of that entry stands: no host Postgres, no fallback, no skip, loopback only, one container initialising at a time, a random password.
Consequence: every Postgres-backed test now needs root with cgroup v2, as the launcher tests do. As an ordinary user such a test fails loudly with a message that says so. CI still needs Docker in Docker, for other crates (see `docs/engineering-strategy.md`, section 4), not for `testpg` or `testmail`.

## 2026-09-29: testpg uses the docker CLI for now (SUPERSEDED, see 2026-10-12)

Choice: `melt-runtime::testpg` shells out to `docker` until the native OCI launcher exists (M9).
Alternatives: build the native launcher first; use a locally installed Postgres server (none is installed here).
Reason: every later milestone needs real-Postgres tests today. The `TestPg` API does not expose Docker, so the backend swaps without touching callers.

## 2026-09-29: admin owns all tables; layer two runs in the db-init job

Choice: the admin role owns every database and table. Runtime roles get grants only. Layer two (idempotent DDL and seeds) runs in the same admin job as layer one, not at app startup.
Alternatives: run layer two at startup as the app role (DATA-D-013 wording); make each role own its database.
Reason: `audit_w` can only be insert-only if it owns nothing. ENV-D-008 also says the admin credential lives only in the db-init job, so an app-startup DDL step would need that credential in the app. Deviation from the DATA-D-013 wording is recorded here and in the ledger note for DATA-D-013.

## 2026-09-29: relations cascade on entity delete

Choice: `relations.source_id` and `target_id` reference `entities(id) ON DELETE CASCADE`.
Alternatives: RESTRICT, or no foreign key.
Reason: the blueprint is silent. A dangling relation is worse than a removed one, and the business journal (a later slice) records consequential deletes.

## 2026-09-29: runbooks use flowd for execution and melt-runbook for orchestration (SUPERSEDED, see next entry)

Choice: flowd runs each step confined. `melt-runbook` owns the DAG, `check`/`receipt` idempotency, operator gates, attestation, and the ci to stage to prod promotion rule.
Alternatives: run runbooks through `workctl flow` (robotmoney found it lacks check, receipt, actor, and stable execution logs); fork the shape and skip flowd entirely (loses confined execution and its audit line).
Reason: matches the owner's request to use flowd, and follows robotmoney's finding about what flowd is. Runbooks are not valid `workctl flow register` input, on purpose.

## 2026-09-29: runbooks are YAML, parsed by a restricted subset parser in melt-runbook

Choice: YAML for compatibility with robotmoney and flowd tooling, parsed by a small in-house parser that refuses anchors, tags, merge keys, and flow style.
Alternatives: a `serde_yaml` dependency; a line format like the conformance ledger.
Reason: keeps the dependency list empty and the accepted grammar small enough to review.

## 2026-09-29: melt-json replaces serde and serde_json (SUPERSEDED, see next entry)

Choice: a std-only strict JSON crate, added to the plan as `melt-json`. Objects are `BTreeMap`, so output is canonical. Duplicate keys are an error.
Alternatives: depend on `serde` and `serde_json` (the rs blueprint files and wham use them).
Reason: JSON arrives from clients, workers, and probes, so the accepted grammar must be small and strict. Canonical output helps hashing and signing. There is no derive macro, so types convert by hand. That cost is accepted for an empty dependency list. wham still brings serde into the demo only.

## 2026-09-29: runbooks run inside workctl as valid flows (supersedes the flowd-only entry)

Choice: a melt runbook is a valid workctl flow with no extra keys. workctl schedules it and routes steps by `env:` labels. flowd confines each step. Check, receipt, gate, and promotion semantics live in `melt runbook step` and `gate`, configured through `env`.
Alternatives: my earlier reading, where `melt-runbook` was its own DAG interpreter and only borrowed flowd; forking the schema as robotmoney did; changing workctl (rejected: no changes to sibling repos).
Reason: the owner said runbooks run inside workctl. The schema's `env`, `runs-on`, `needs`, `secrets`, and `capabilities` fields are enough to carry everything, so no ctl change is needed. Cost: metadata rides in `env` strings, and the run-time promotion check is repeated in the step command because workctl does not know about it.

## 2026-09-29: buy serde_json, remove melt-json (supersedes the melt-json entry)

Choice: JSON uses `serde_json`. The `melt-json` crate is deleted. melt-data was ported and all tests pass.
Alternatives: keep the hand-written parser.
Reason: the owner said rewriting a JSON parser crossed the buy-versus-build line. serde_json is mature, ubiquitous, and named by the blueprint (IMPL-ARCH-RS-016). ARCH-D-002 says build only when a rewrite is feasible AND the library is not mature. What was lost: strict duplicate-key refusal (serde_json keeps the last key) and my canonical output guarantee beyond serde_json's sorted-map default. Both are minor and noted in `jsonschema.rs`.
Rule going forward: own-the-stack targets vendor products, services, and sibling patterns. It does not target general-purpose libraries such as JSON, HTTP protocol stacks, async runtimes, or TLS, where a mature crate exists. Apply the ARCH-D-002 test and record the answer before writing any crate that reimplements one.
2026-10-10: the deciding step under the buy-versus-build procedure is 5. JSON is inert computation. Melt imports `serde_json` and never hand-writes it. ARCH-D-002 is no longer the test. The procedure in `docs/engineering-strategy.md` section 3 replaces it.

## 2026-09-29: Postgres tests run only in containers, following the superfield house pattern

Choice: `melt_runtime::testpg` is the only way tests get Postgres. It is the same DIY docker-CLI pattern as `monorepo/packages/db/pg-container.ts` (`docker run -d --rm`, random published port, readiness poll, removal). Differences from the house helper, all deliberate: it publishes on 127.0.0.1 only (the TypeScript helper publishes on every interface), it runs `pg_isready` inside the container so the host needs no Postgres client, it labels containers for an orphan sweep, and it uses a random password. There is no connection-string override and no host-Postgres fallback (the sharp harness's `SHARP_TEST_PG_DSN` override is not copied).
Missing Docker fails the test run loudly, with a message that names the cause and the fix. There is no environment variable, flag, or fallback that skips these tests (an earlier draft had `MELT_ALLOW_NO_DOCKER`. The owner removed it). `crates/melt-runtime/tests/no_docker.rs` empties PATH and asserts the failure and its message.
Guards in `crates/melt-runtime/tests/containers_only.rs`: no source file may hard-code a Postgres port, URL, or libpq variable. Every test that opens a connection must use `testpg`. The server must be a labelled `postgres:16` container published on loopback only.
Alternatives: the `testcontainers` crate, which the blueprint names (IMPL-TEST-RS-013). Adding it as an optional dependency failed to resolve against the workspace and would add a large async tree. The superfield repos use the DIY helper, so melt follows them. This supersedes the earlier "testpg uses the docker CLI for now" entry: the native launcher replaces the backend in M9, but the docker helper is now the house way, not a stopgap.

## 2026-09-29: there is no unaudited registry

Choice: `Registry::new` takes an `AuditLog`, and `get`, `create`, `update`, and `reencrypt_stale` all take an `Accessor`. Each writes its audit entry before it fetches any property, and refuses the access if the entry cannot be written. The audit entry names the entity type, so the registry first reads the entity's type and tenant (one narrow lookup, no properties) and then audits. A test limits the app role to those columns to prove the properties are fetched only after the audit. A lookup for a missing id is audited as denied, so id probing leaves a trace.
Alternatives: optional audit; audit only reads of sensitive types.
Reason: DATA-P-008 says audit failure denies the read, and DATA-C-008 says all entity reads. Making audit optional would let a caller skip it by omission. Writes are audited too, which goes beyond the blueprint's minimum and costs one insert per write.
Open: `melt-data` builds the `audit_w` pool from caller-supplied options, so IMPL-DATA-RS-024 (only the audit writer sees `audit_w` credentials) is not enforced by visibility yet.

## 2026-09-29: test containers start one at a time per test binary, with a 240 second readiness limit

Choice: `testpg` takes a process-wide lock while a container initialises, and waits up to 240 seconds.
Reason: on a shared, loaded host (load average above 30 today) eight tests starting Postgres at once starved each other and hit the old 60 second limit. Serialising startup keeps the load flat. Tests still run their bodies in parallel.

## 2026-09-29: each migration runs in one transaction by default (SUPERSEDED, see 2026-10-01 master seed)

Choice: `melt_data::migrate` wraps a migration's `up` statements, post-check, and record in one transaction. `transactional: false` opts out for statements like `CREATE INDEX CONCURRENTLY`.
Alternatives: the blueprint's plain sequence (pre-check, up, post-check, record) with no transaction.
Reason: a failed post-check then leaves nothing behind instead of a half-applied migration that must be retried by idempotence alone. The blueprint's outcome (not recorded, retry after fix) still holds. Also: the runner refuses a database that has applied a migration it does not know, so an older migrator cannot run against a newer schema. It takes a session advisory lock so two migrators cannot race.

## 2026-09-29: a test helper bug hid false passes, and the fix added a positive control

While writing the migrator tests, `table_exists` compared Postgres's boolean text (`t` or `f`) to `"true"`. Every negative assertion (`!table_exists(...)`) passed for free. Three positive assertions caught it. The helper now casts to text properly and a test proves it can answer both yes and no. Rule for the loop: any helper behind a negative assertion needs a test showing it can also return the positive answer.

## 2026-09-29: telemetry is built in two stages, storage first, then the tracing and OpenTelemetry bridge (superseded)

Choice: this stage builds the OTLP-shaped rows, scrubber, `episodes` store, and exporter. The bridge from `tracing` and the `opentelemetry` crates into the exporter comes next. The blueprint's OBS-P-001 names `opentelemetry`, `tracing-opentelemetry`, and `opentelemetry-sdk`. Under the buy-first rule those are bought for the bridge, not rewritten. OBS-D-001 stays pending until the bridge exists.
Alternatives: build the bridge first.
Reason: storage, scrubbing, and back-pressure need no SDK and are the parts most likely to be wrong. The tracing bridge is thin once they exist.
Superseded by the implemented direct `tracing` layer in `melt-telemetry::bridge`. It emits OTLP-shaped rows to the exporter without the OpenTelemetry crates. The store uses PostgreSQL; this crate has no OTLP receiver or on-disk store.

## 2026-09-29: card detection needs a network prefix and a Luhn checksum

The first scrubber redacted every 13 to 19 digit run, which turned millisecond timestamps into `[redacted]`. Telemetry is full of timestamps. Detection now needs a first digit of 3 to 6 and a valid Luhn checksum. Known gaps, stated in the module docs: non-ASCII email addresses and Luhn-invalid card typos are not matched.

## 2026-09-29: the token module is hand-written, the one JWT-shaped thing melt writes

Choice: `melt-auth::token` is about 200 lines on `p256`. It is not a general JWT library.
Why this is not the JSON mistake again: the blueprint forbids a general JWT library by name (IMPL-AUTH-RS-005, AUTH-X-002) because such libraries read the algorithm from the token and have shipped `alg: none` and key-confusion bugs. The buy-versus-build test (ARCH-D-002) is about maturity, and the blueprint's own answer here is to build the thin, pinned layer over the reviewed primitive.
Hardening beyond the blueprint: unknown header fields (`jku`, `jwk`, `x5u`, `crit`) and unknown claims are refused, and the verifier re-checks the per-class lifetime cap so a compromised issuer cannot mint a long-lived agent token that verifies.
Verification of the tests: every security check was mutated (removed or inverted) and the suite failed for each one, apart from a signature-length check that `Signature::from_slice` already duplicates.
2026-10-10: the deciding step under the buy-versus-build procedure is 2. The token layer carries the brain's trust model. Melt builds it. `p256` is imported under it by step 5. `docs/plan.md` drops `jsonwebtoken`. ARCH-D-002 is no longer the test.

## 2026-09-29: scripts/verify.sh is the only gate before a commit

Two commits went out past a failing clippy run because the check was piped through `grep` and `tail`, whose exit status is what the shell saw. The second time it also hid a workspace test failure (the container guard flagged the word `localhost` in a scrubber test) because only per-crate tests had been run.
Choice: `scripts/verify.sh` runs format check, clippy, the ledger check, and the full workspace suite under `set -euo pipefail`. The dev loop commits only after it prints `verify: OK`. `cargo fmt` runs without `--all`, because `--all` also reformats path dependencies, including the sibling wham repo.
Also: `melt-auth::token::Issuer::issue` now takes an `IssueRequest` struct. Clippy flagged eight positional arguments. Two adjacent `Option<&str>` arguments (task id and principal) are exactly what gets swapped by mistake in security code, so the struct is better than an allow attribute.

## 2026-09-29: only user tokens are cached, and delegated tokens are consumed by an insert

Choice: the authenticator caches "not revoked" for user tokens only, for at most 60 seconds. Agent, worker, and delegated tokens ask the store on every request. A delegated token is used once: the first use inserts its jti into the revocation table with `ON CONFLICT DO NOTHING` and only the caller whose insert affected a row succeeds.
Alternatives: the blueprint's 60 second cache for every token class with an explicit bypass for critical revocations.
Reason: a bypass list needs every process to learn which tokens are critical, which is the same distribution problem revocation is meant to solve. Restricting the cache by class makes the rule local and testable: AUTH-C-026 (revocation is immediate) holds for every credential that can act without a human watching.
Cost: one indexed primary-key lookup per agent or worker request.

## 2026-09-29: test timeouts are 30 seconds

An auth test failed once on a 5 second query timeout while the shared host had a load average above 30. All integration test connection timeouts are now 30 seconds. Two consecutive runs of the auth suite passed. TEST-C-021 says zero flaky tests, so a failure that does not reproduce is treated as a flake to fix, not to rerun past.

## 2026-09-29: progressive delay with a cap, not lockout, and per-process limits

Choice: after three free failures the wait doubles from one second up to a five minute cap, per client address and per account. Success clears it. Ten idle minutes forgive it.
Reason: a hard lockout lets anyone lock a victim out by failing on purpose (AUTH-T-006 is about stuffing, but lockout is its own denial of service). A capped, growing delay slows a guesser to about 12 tries an hour and costs a victim at most five minutes.
Known limit: counters live in each process. Behind N servers the effective ceiling is N times higher until a shared limiter exists. The blueprint's version has the same limit. Listed in the plan as open work.
Test method: the limiter was mutation-tested. Twelve of fourteen mutants died on the first pass. The two survivors exposed real gaps (the reset window at check time and which of two waits the guard reports), so two tests were added and every mutant now dies.

## 2026-09-29: agents are managed by humans only, and never gain scopes their manager lacks

Choice: `AgentRegistry` requires a `User` principal with `agent-registry:write` to register, rescope, or disable an agent and `agent-registry:issue` to mint a token. It also refuses any scope the human does not hold, at registration, at rescoping, and again at issue. A disabled agent stays disabled: a new registration is the only way back.
Alternatives: let a scope holder of any class manage agents; allow re-enabling.
Reason: AUTH-D-003 says only humans register agents and no self-escalation. Without the subset rule, registering an agent would be a way around any permission the registering human lacks. Without a human-only rule, a compromised agent holding the registry scope could spawn more.
Not built: how an agent proves who it is to ask for a token. Today a human mints it. Daily re-authentication (AUTH-C-027) waits on a credential for agents from `melt-cred` leases.
Mutation testing: six authorization mutants (skip the human check, skip the scope check, skip the subset check, skip the disabled check, skip revoke on rescope, skip revoke on disable), all killed.

## 2026-09-29: twin isolation is a property of the process environment, not of a scope

Choice: a twin credential carries a `twin` claim. Each process runs in an `Environment`: production refuses any token with a twin claim, and a twin process accepts only tokens for exactly that twin and refuses production tokens. The check runs in `verify`, before any store lookup, so a token in the wrong environment is neither consumed nor cached.
Alternatives: mark twin access with a scope such as `twin:t1` and let handlers check it. Earlier planning said "twin is a scope on any class".
Reason: a scope has to be checked by every handler, and one forgotten check reaches production. An environment check at the authentication boundary is a single place. So the plan's earlier wording is superseded: twin is a claim enforced at the boundary, on any credential class.
Also: twin credentials are capped at one hour, cannot be delegated tokens, cannot mint further twin credentials, and cannot mint scopes the requester lacks.
Seven isolation mutants (production accepts twin tokens, twin accepts other twins, twin accepts production tokens, check after the store, no one-hour cap, twin mints twins, no subset rule) all killed.

## 2026-09-29: dual attribution added to the audit record

`AuditEntry` gained `on_behalf_of`, `ActorKind` gained `Worker`, and the audit table has an `on_behalf_of` column and a `worker` actor kind. `Accessor::worker(worker, person, justification)` builds the pair. Nothing was deployed yet, so the table definition was changed in place. Once any environment exists, changes like this go through layer three.

## 2026-09-29: the queue's claim token changes on every claim, and every in-flight step checks it and the expiry

Choice: `claim_token` is a new UUID on each claim. `start`, `submitting`, `complete`, `heartbeat`, and `fail` all require the token and a claim that has not expired. Finishing clears the token, so it is single use.
Reason: TQ-T-001 asks that a worker crash after claiming neither strand the task nor let it run twice. The sweep handles the first half. The token handles the second: a worker that was swept and wakes later holds a dead token and cannot report on a task someone else now owns.
Test method: mutation testing found a real gap. The expiry check inside `complete` and `fail` was untested, because the first expiry test only exercised `start`. A test now walks a task into each in-flight state, expires the claim, and tries every transition. All expiry mutants die.
Also: the notify trigger uses `CREATE OR REPLACE TRIGGER` (Postgres 14 and later), so layer two needs no `DROP`.
Not built yet: per-agent-type read views (TQ-D-004), the SSE fan-out and the create-task endpoint (need the HTTP decision), cron and webhook dispatch (TQ-D-007, TQ-D-008), and the startup refusal of database settings in workers (TQ-C-008, which belongs in `melt-worker`).

## 2026-09-29: the worker talks to an `Api` trait, and no runtime signal handling is in the crate

Choice: `melt-worker` defines an `Api` trait (claim, start, heartbeat, submitting, complete, fail, audit) and a blocking loop with threads and a permit count. It has no HTTP client and no signal handler yet. The API server side and the HTTP client wait on the buy-versus-build decision listed in `docs/blockers.md`. `Shutdown::trigger` is what a signal handler will call.
Tests use a thin adapter from `Api` to the real queue on real Postgres, standing in for the API server. That is the boundary where the real system splits, so the adapter is not a mock of anything the worker depends on internally.
Guard: a test reads `Cargo.toml` and the source and fails if the worker gains a database crate or names one, which is WORKER-X-001 as a lint.

## 2026-09-29: mutation testing of the worker found three test defects, all fixed

1. Two tests watched for a condition in a loop with no deadline. A regression turned a failure into an endless hang, and one did. Every watcher now uses `stop_when`, which triggers shutdown after 90 seconds and reports what it was waiting for.
2. The environment test dumped the whole environment through a 1 KiB output cap. On a host with a large environment a leak fell past the cap and went unseen, so removing `env_clear` survived. The test now asks for single variables with `printenv NAME`, whose exit status cannot be truncated.
3. Nothing showed that a worker which lost its claim avoids submitting at all, because the queue's token check rejected the stale submit and hid the difference. A counting API now proves zero submit calls.
   Rule for the loop: a test that waits must have a deadline, and a test that inspects captured output must not depend on a cap it can exceed.

## 2026-09-29: melt-etl persists and commits in one transaction because the sink is Postgres

Choice: the runner writes a batch's rows, its manifest, and the new committed cursor in one transaction. The blueprint's "commit is the last write" (ETL-D-010) holds trivially for a same-database sink. A `Hooks::before_commit` extension point runs after the writes and before the cursor update, and refusing there rolls everything back. That is how the crash test reproduces "killed after persist, before commit".
Not built: a sink in another store. That needs a two-phase order (persist to the other store idempotently, then commit the journal last) and a test where the crash lands between the two. ETL-C-008 (cross-store crash recovery) stays pending for that reason.
`VecSource` ships in the crate as a reference adapter and the test source. It implements the same `Source` trait a real adapter does.

## 2026-09-29: ETL mutation testing found two gaps in cursor tests, both closed

1. The SQL guard that stops the committed cursor moving backward was redundant with a check in Rust, so removing it changed nothing any test saw. It exists for the case the Rust check cannot see: another writer moving the cursor between a batch's writes and its cursor update. A test now makes exactly that happen from a second connection and requires the runner to fail and roll back rather than rewind.
2. No test ever produced a batch wholly behind the committed cursor, so skipping the update for such batches was untested. A test now uses an overlap larger than the batch size.
   Two other mutants first reported "pattern not found" because rustfmt had reflowed the source. A mutation script that reports "not found" is a script bug, not a pass, so all four were re-run against the reformatted text and killed.

## 2026-09-29: melt-runbook parses YAML with serde-saphyr, superseding the in-house parser decision

Choice: `serde` and `serde-saphyr`. serde-saphyr is the parser workctl itself uses, so a file that parses here parses there.
Supersedes the 2026-09-29 entry that planned a restricted-subset YAML parser inside melt. That plan predates the buy-versus-build ruling. A YAML parser is a general-purpose library with a mature crate, so it is bought.
Step ids are now `<env>:<name>`, so the two steps that appear in both stage and prod (baseline and preflight) have distinct ids, and the id itself carries the environment the validator checks against `runs-on`.
Mutation testing: 19 of 20 rule mutants died on the first pass. The survivor was a redundant condition in the code (two checks that caught the same cases), so the code was simplified and the mutant then died.

## 2026-09-29: the runbook engine checks promotion twice, on purpose

The parse-time validator proves a runbook is shaped correctly. It cannot prove a migration is authorized for this digest. The engine therefore checks the chain again at run time from sealed records, because a scheduler can skip a step and a file can be edited.
Records are sealed with the KMS and bound to kind, runbook, digest, and step, so moving or editing one makes it refuse to open. The body is also checked against its filed name. A test now forges a body under the right key and context to prove that check.
Mutation testing: 3 of 16 mutants survived the first pass. One test could not tell the promotion check from the needs check, so it now asserts the message names the stage step. One condition was dead code (a step is not in its own closure), so it was removed. One check had no test, so a forgery test was added.

## 2026-09-29: the runbook CLI treats "human" as "has a terminal"

`melt runbook attest` only counts as a human when stdin is a terminal. An agent or a script has no terminal, so it cannot attest a gate. The operator name and scopes come from `MELT_OPERATOR` and `MELT_OPERATOR_SCOPES`, which anyone with shell access can set. That is a known gap, not a security claim. The fix is to verify a user token through melt-auth, which waits for the HTTP layer.
Mutation testing: 2 of 4 mutants survived first. The empty-setting rule and the scope pass-through had no test, so an empty-setting case and a full walk to the production cutover gate were added. Both mutants now die.

## 2026-09-29: telemetry uses the tracing crate and no OpenTelemetry crate

App code emits spans and events through `tracing`, which is the ubiquitous Rust API. It is bought, with `tracing-subscriber` limited to its `registry` feature. The bridge to `episodes` rows is written in melt, about 300 lines, because melt's rows are already the OTLP data model. The `opentelemetry` crates would add a large tree for no gain.
W3C `traceparent` parsing is written in melt. It is 60 lines, strict about lowercase hex and non-zero ids, and its output is safe inside a SQL comment.
Mutation testing: 11 of 13 mutants died first. The survivors were the version-character check and the clock-step guard on span end. The guard became a small function with its own test.

## 2026-09-29: the probe core is built before its HTTP transport

The `melt-http` decision is open, so the probe core takes a `Transport` trait and tests against a fake. The core holds everything that matters for safety: input validation, trace start, judging, and what may reach telemetry. The HTTP transport becomes one small implementation of the trait later.
A probe holds real credentials, so its rows carry only the method, the URL without credentials, query, or fragment, the status, and the timing. Failure messages never echo a body.
Mutation testing: 17 of 19 mutants died first. One survivor was a backward clock step, which now has a test. The other was an equivalent mutant (`threshold.max(1)`), so the redundant code was removed.

## 2026-09-29: recovery uses Argon2id over phrase and second factor, sealed by the melt-cred envelope (BIP-39 part SUPERSEDED, see 2026-10-09 Melt buys well-known utilities)

Superseded in part: the choice to write BIP-39 in melt gave way to the 9 October 2026 owner decision that melt buys well-known utilities. melt-auth now uses the `bip39` crate (the 2026-10-09 melt-auth buys the bip39 crate entry). The Argon2id shard and the envelope seal below still hold.
The blueprint says to buy the `bip39` crate. The phrase format is 60 lines plus the word list, and the deps budget already listed the BIP-39 wordlist and checksum as written in melt. The word list is data taken from the `@scure/bip39` package on this machine, and a test pins its SHA-256 to the standard list. Official test vectors pass.
The sibling smart-crm code derives its key with PBKDF2 over an Argon2 string with the entropy as salt. Melt uses one Argon2id call with a random stored salt instead, because a salt derived from the secret gives every user with the same inputs the same key. Argon2 is a named exception crate, so it is bought. The seal reuses the melt-cred envelope, so melt-auth adds no direct use of AES.
The refusal is one opaque error for every failure, so the response cannot tell an attacker which input was wrong.
Mutation testing: 5 of 22 mutants survived first. Three were redundant code (a lanes check that Argon2 repeats, a length guard with no cost effect) and were removed or tested through a new path. The rest needed a weak-cost shard built with the correct key, a forged sealed value, and a seven-character second factor.

## 2026-09-29: recovery is one transaction with the audit written first

The order is rate limit, audit the attempt, verify, audit the success, then a transaction. The audit writes come before the change, so a change never happens without a record. The transaction holds the spend, the device revoke, and the grant, so a device store that fails leaves the person able to try again with the same phrase.
Devices are notified inside the transaction, before the commit. A commit failure after notification is possible and tells a person about a recovery that did not complete. That is the safer error than the reverse. A device that cannot be reached is audited and does not block recovery, because a lost phone is the reason people recover.
A phrase is single-use: success deletes the shard, and the person enrolls a new one after re-enrolling a passkey.
Mutation testing found three weak spots the first tests missed: the audit-first order for a wrong attempt, a failing success audit, and a shard replaced between verification and spending. The last two are tested with triggers in the audit database that refuse or stall one action. An unknown user's cost is tested by comparing timings with a factor of two, which passes with the decoy and fails without it.

## 2026-09-29: per-type views are read paths, and a missing view means an unregistered type

The API reads status and pending counts through `task_queue_view_<type>`. Claiming still updates the base table, because a view cannot carry the claim's row lock and token. The blueprint asks that workers never see sensitive columns, and the view is one of two layers: the API decides what a response holds, and the view keeps sensitive columns out of the query results that feed it.
A type with no view is refused rather than falling back to the table. Adding a type is then a deliberate step, as the blueprint intends.
Mutation testing: 9 of 10 died first. The survivor was the `GRANT`, because default privileges already give the app role access. A test now uses a fresh role that has only the view grant, and proves it reads the view and is denied the base table.

## 2026-09-29: flags keep times as unix seconds and enforce the 30 day rules twice

The blueprint asks for a scheduled disable date as a database field. Times are stored as unix seconds, so tests inject a clock and hit the exact boundary second. Both 30 day rules are checked in the code, for a useful message, and by table constraints, so a direct insert cannot break them.
Archiving, re-enabling, and the scheduler flip each run as one update whose WHERE clause names the state it expects, inside a transaction with its event. Two schedulers or two archivers cannot both win.
Mutation testing: 4 of 23 mutants survived first. Two were hidden by the table constraint returning the same error class, so tests now assert the message from the code check. One was the boundary second of a complaint. One was a race that needed a slow update trigger to open the window.

## 2026-09-29: "untracked" is never "unused" in the prune report

A surface that has never emitted an event blocks its feature. A feature seen on only one kind of surface blocks too, and so does one with a surface declared inside the lookback window. Each gives a reason in the report. This turns the blueprint's analytics blind spot (PRUNE-T-004) into a stop rather than a guess.
Events carry only feature, surface, time, and a synthetic flag. There is no user column, so usage data cannot become personal data. A test pins the column list.
The recorder role is insert-only from `init`, but default privileges let it insert into every table. A trigger on `usage_surfaces` refuses it there, since a re-run of `init` would undo a REVOKE and a trigger survives.
Mutation testing killed all 25 mutants on the first pass. The tests were written with the mutation targets in mind: each window edge, each annotation age, and each block reason has its own case.

## 2026-09-29: the blueprint's example workflows would hang the merge queue, and the ruleset names differ

`melt doctor` was written to require `merge_group` triggers on every required check. Run against the blueprint's own example workflows, it found three that lack one (checklist, depends-on, conflicts). A required check that never runs in the merge queue holds the queue forever. The melt templates add the trigger and skip the pull-request-only logic in that context. The blueprint should get the same fix, but melt does not send changes to sibling repos, so this is recorded here only.
The blueprint's ruleset example requires `clippy`, while its rule PROCESS-C-020 names `lint`, and the example leaves out `depends-on`, which PROCESS-C-023 requires. Melt follows the rules: twelve checks named build, lint, format, unit, integration, e2e, coverage, checklist, depends-on, issue-checklist, conflicts, and single-issue.
The blueprint's Rust workflow examples are placeholders whose job is named `noop`, so no check would ever report `build`. Melt writes real commands for build, lint, format, unit, and integration, using the same cargo commands as `scripts/verify.sh`. E2e and coverage stay placeholders, and doctor warns about them each time.
Mutation testing: 3 of 26 mutants survived first (the queue rule missing, the merge-queue workflow trigger, and one that needed a differently formatted pattern). Tests were added for each and all die.

## 2026-09-29: the IMAP client is written in melt, plain-only for now, and a test found a real stall (client part SUPERSEDED, see 2026-10-09 melt-etl buys async-imap for its IMAP client)

Superseded in part: the choice to write the IMAP client in melt, and to build it plain-only, gave way to the 1 October 2026 rule (the owner's ruling of 30 September 2026, in the 2026-10-01 entry): melt buys mature protocol libraries and owns the products, not the protocol plumbing. It also gave way to the 9 October 2026 owner decision that melt buys well-known utilities. Only the Postgres client was kept as a written exception. melt-etl now uses `async-imap` with TLS through `rustls` (the 2026-10-09 melt-etl buys async-imap entry). The sparse-mailbox fix and the Greenmail notes below still hold.
IMAP is a protocol client for one vendor-neutral protocol, in the same class as `melt-pg`, so it is written in melt. TLS is a named exception (`rustls`) and is not built. Until it is, a host that is not loopback is refused, so a password never crosses a network in the clear. This is the same rule the Postgres tests follow.
The first sparse-mailbox test found a real defect: windows as wide as the batch and a cap on windows meant a mailbox with a long run of expunged UIDs returned an empty batch, and the runner would read that as "done" and stop for good. Windows now double when empty, and the loop cannot end at a gap. UIDNEXT above the 32 bit range is refused, which keeps that loop short.
The sibling smart-crm Greenmail helper starts the server with `-Dgreenmail.auth.disabled=false`. In Greenmail the property's presence disables authentication, so every password was accepted. That test setup never tested a login failure. The melt helper leaves the property out and a test proves a wrong password is refused. This should be fixed in that repo, and melt does not send changes to siblings, so it is recorded here only.
The helper also waits for a working login and not only for the banner, because the account appears a moment after the port opens.
Mutation testing: 9 of 31 mutants survived the first pass, and 2 patterns did not match after formatting. Tests were added for stray FETCH responses, unsorted and repeated SEARCH results, a non-OK greeting, a flood of untagged lines, a missing or impossible UIDNEXT, a window that grows past the batch, a failed batch dropping the connection, and identity opening a fresh connection. One guard was unreachable once UIDNEXT was bounded, so it was replaced by the bound.

## 2026-09-29: fixtures are recorded from live traffic with an allowlist, and the shape is taken before scrubbing

A recorded response is only useful if it is safe to commit. Headers pass an allowlist (content-type, date, etag, cache-control, retry-after, link) instead of a denylist, so a credential header nobody thought of never reaches disk. The body goes through the same scrubber as telemetry. The shape is computed from the raw body before scrubbing, because a scrubbed number becomes text and would look like drift on every refresh.
`melt lint-tests` is a text search like the blueprint's own grep, and it also fails on the banned word in a comment. Melt's own fake IMAP server is not a double in this sense: it is a server that speaks the protocol on a real socket, and the tests are named for that. The banned words are built from parts in the lint's own tests so the lint passes on itself, and the lint now runs in `scripts/verify.sh` so it holds for melt too.
A test found a real defect: a fixture dated inside the clock-skew allowance made the age subtraction overflow. It now saturates.
Mutation testing: 8 of 63 mutants survived or did not match after formatting. Tests were added for a body one byte over the limit, a status of 600, and the faux dev-dependency, and the rest were re-run against the formatted text.

## 2026-09-29: the scrubber is judged by an adversarial suite, and over-redaction counts as a failure too

The old scrubber matched four patterns and a key list. Writing hostile cases before touching it showed real gaps: a full stop after an address left the address in place (the domain "example.com." ended with a dot, so the match was refused), every encoded form of `@` passed through, a letter that lowercases to two characters made the name pass skip itself, a card stored as a JSON number was untouched, and an address used as a JSON key was kept. Two more defects were speed: repeated `@` and dashes made the pattern pass quadratic, so a 50 KB log line could hold a logging thread for half a minute. It is linear now, with a 40 character cap on a digit run.
Header names such as Authorization and Cookie take the whole line as their value, because a scheme and token, or many cookies, follow. Other names take one value. Short names (`sid`, `pin`, `otp`, `pwd`, `ssn`, `dob`) match only as a whole name, so `sidebar=open` and `pinned=true` survive. A table of ordinary text must come through unchanged, so a change that redacts too much fails as surely as one that leaks.
Embedded JSON is parsed and re-serialised, so its spacing may change. That is the price of judging keys as keys.
Known survivors, all equivalent: trimming only some trailing punctuation from an address still redacts everything that matters, and the JSON guard that skips strings over 64 KiB or not starting with a bracket falls back to the name-value pass with the same result.

## 2026-09-29: the dependency and architecture documents are enforced by `melt check`

A document that no tool reads drifts. The lints read each workspace manifest line by line, and they fail the gate when a direct dependency has no line in the dependency document or a crate is missing from the architecture document. On its first run against melt itself it found four gaps: `glob`, `serde-saphyr` (in two crates), and `melt-runbook`. Those had been added over many iterations without a matching line.
Only direct dependencies are required to have a line, since transitive ones are covered by the crate that pulls them in. Names match as whole words, so `serde` is not satisfied by `serde_json`. The manifest reader does not resolve `workspace = true` inheritance. Melt uses none, and an app that does would still be held to naming each dependency.
Mutation testing: 8 of 23 mutants survived the first round. They were the `path=` spelling, examples needing no architecture entry, the suffix and exact names on both sides of the web and server split, and a no-op mutant of my own. Tests were added for each and all die.

## 2026-09-29: init-host derives everything from the phrase and never leaves it anywhere

The blueprint's init-host is a shell script in the sibling repos, and the requirement is that the mnemonic reaches no child process and is unset afterwards. Written as one Rust process that starts no children, the requirement holds by construction, and a guard test reads the module source to keep it so. The phrase comes from standard input, because argv shows in process listings and the environment is inherited.
Secrets are derived, not stored in a database: the only root is the phrase. HKDF binds each output to a purpose and an epoch, so a role password can never equal the master key or another role's password. The salt is a fixed label, since the entropy is already 256 bits of secret. A new epoch rotates the passwords in the database and the files in one run.
The run proves each derived password by logging in before it writes a file, so a host is never left holding secret files that do not work. A write failure removes the files already written.
Mutation testing: 6 of 21 mutants survived first. Tests were added for refusing to overwrite a secret, a role that cannot log in (made real with `connection limit 0`), cleanup after a write fails at each file, the key file's version equalling the epoch, and the master key being the derived one.

## 2026-09-29: manifests are generated and also checked by rules that any manifest must meet (SUPERSEDED, see 2026-10-09 melt does not target Kubernetes)

A generator alone proves nothing about what a team later edits. The checker takes any manifest set, generated or not, and reports each rule it breaks by resource, and `emit` runs it on its own output as a self-test. Each rule has a test that breaks exactly that one thing and expects exactly one finding.
Two choices came from the tests. A name such as `MELT_SECRETS_DIR` or `DB_PASSWORD_FILE` is a pointer to a mounted secret, which is the safe way to pass one, so names ending in `_DIR`, `_FILE`, or `_PATH` are exempt from the plain-secret rule. And a NetworkPolicy that lists no ports allows every port, so it counts as opening the database port.
The rules are about what a manifest says. Whether a cluster enforces them is checked again against the live cluster by the deploy step. The ledger notes say "manifest level" so nobody reads them as live proof.
A plain NetworkPolicy cannot limit egress to named hosts, so WORKER-C-024 needs a CNI with FQDN policy and stays pending.
Mutation testing: 9 of 42 mutants survived or did not match first. Tests were added for two equal probe paths that hold no banned word, a default-deny that carries an egress rule, a frontend selector qualified by a namespace or an IP block, and the exact digest and image-name shapes.

## 2026-09-29: jobs are their own component, not a kind of frontend (SUPERSEDED, see 2026-10-09 melt does not target Kubernetes)

The scheduler and the queue sweep need the database, and the worker may not have it. Labelling job pods as the frontend would have given them database access, but it would also have put them behind the frontend Service, so a request could land on a job. Jobs are a third component with their own label. The database policy admits the frontend and jobs by name, and the checker accepts exactly those two selectors, so a worker added later is still refused.
Each job has its own service account and Secret, like every other workload, and the checker holds it to the same rules. Probes do not apply to a run-to-completion pod, and `concurrencyPolicy: Forbid` stops a slow sweep from overlapping the next one.
Mutation testing: 16 of 18 job mutants died at once, and the two that the formatter hid were run again and died.

## 2026-09-29: unused dependencies are found by name in the crate's own source, with a written exemption

A real unused-dependency tool needs a compiler pass. The lint asks a simpler question: does the crate's own source ever name the dependency? Run on melt, it found only the wham demo shell, which is wired for its future adapter. That low noise is why a text search is enough for now. The cost is a false negative when a dependency is named only in a comment, and a false positive when a dependency is used only through a macro that hides its name. Both are rare, and an exemption with a reason handles the second.
The exemption lives in the manifest, next to the dependency, so a reader sees why it stays.
Mutation testing: 2 of 10 mutants survived first: an empty exemption list and the lint being left out of `check_all`. Tests were added for both.

## 2026-09-29: the prune report command stops on a malformed annotation

The report exists to protect features from wrongful removal. An annotation that the scanner cannot read is the exact case that would let a protected feature appear as a candidate, so the command fails with the file and line instead of skipping it. The password comes from standard input like every other melt secret input.
Mutation testing: 5 of 15 mutants survived first, one of them equivalent (`Vec::new()` against `vec![]`). Tests were added for the file limit at its boundary, the trimming of comma lists, and the word "never" for a surface with no real use.

## 2026-09-29: support recovery is approval plus a wait, and the person can always say no

The blueprint's rule is that support-assisted recovery needs M-of-N operator approval. The flow enforces the two-person rule structurally: M is at least two, an operator approves once, the requester and the target cannot approve, and only a human with the scope counts. A waiting period follows the last approval, because the real owner is the only one who can tell a legitimate request from a takeover, and the wait is what gives their devices time to show the notice. Any enrolled person or any approver can cancel during it.
Completion is the same transaction as self-recovery: claim the request, revoke every device, file one grant. It is audited first, and a device store that fails leaves the request open for a retry. A request lapses after its window so an old approval cannot be used months later.
This is the approval form of M-of-N. AUTH-D-006 asks for the key itself to be split with a secret sharing scheme, which needs the KMS work and is a separate slice. AUTH-C-019 asks only for a tested M-of-N approval flow for one privileged operation, so it is marked, with the note.
Mutation testing: 5 of 30 mutants survived first. Two were early exits whose only visible effect is an extra audit entry, so tests now count audit entries. One was a race guard, which needed a slow update trigger to open the window. One was a second cancel, which now checks that it says nothing. The rest did not match after formatting and were re-run.

## 2026-09-29: Shamir sharing is bought and wrapped, and the wrapper adds what the crate leaves out

The user's rule is that melt does not write cryptography. Secret sharing is a construction over a finite field, and the mature crate is `blahaj`, the maintained fork of `sharks` that fixed a bias in how the random polynomial was made. Melt buys it and wraps it. The crate rebuilds from whatever shares it is handed and returns garbage without complaint when one is wrong, so the wrapper adds a checksum to each share, the set and the parameters in each share's header, a verifier appended to the secret, and safe limits (M of at least 2, N of at least 3, per the blueprint's 2-of-3 minimum).
The crate's field arithmetic is trusted only after a test that recovers a secret from shares computed independently in Python over the 0x11d field. It passed, so the crate does what it says.
`use_once` takes the key by value, so a second use is a compile error rather than a rule someone must remember. The session is in one process. It cannot tell whether two holders sit on separate devices, and the module says so.
Mutation testing: 13 of 55 mutants survived first. Tests were added for a threshold above the share count, shares that share a set but disagree on M, N, or length, the data length bounds, forged headers, and the index order of extra shares. Two dead guards were removed. Wiping the shares after a rebuild has no black-box effect, and one duplicate early exit has none either.

## 2026-09-29: TLS trust is one explicit authority, and plain text is never the fallback

`melt-pg` gained TLS through `rustls`, the named exception for TLS. The design removes the ways TLS usually goes wrong. Trust is one authority the caller passes as PEM, so there are no system roots to widen it and no `danger` switch. A server that answers `N` to the TLS request is an error, so an attacker who strips the answer cannot force a downgrade. A certificate for the wrong name, or from another authority, fails the handshake before the password is sent, because the startup message comes after the handshake.
The plain `connect` stays for a trusted network and for the many existing call sites, and TLS is a separate constructor rather than a field on `ConnectOptions`, which avoids editing every struct literal in the workspace. The cost is that a caller has to choose it. A later slice can make the app's config always pick TLS.
The `ring` provider is used because `aws-lc-rs` needs a C toolchain and cmake at build time.
Testing first failed because `openssl req -x509` makes a leaf certificate that is also marked as a CA. rustls refuses that as its own trust anchor, which is correct. The test helper now builds a real authority and signs a server certificate with it, the shape a cluster's private CA has.
Mutation testing: all 8 mutants died, and the one that looked like a survivor was a no-op mutation of my own.

## 2026-10-01: melt buys hyper, quinn, rustls, and tokio, and writes no HTTP, QUIC, or TLS

The owner ruled on 30 September 2026 that melt does not rewrite HTTP, the same test that removed the hand-written JSON parser. Melt buys small, mature transport libraries and owns the layers above them.

- Edge, HTTP/1.1 and HTTP/2: `hyper` with `rustls`. No axum and no tower. Melt writes a thin router and middleware on `hyper`, because auth, trace, and rate-limit rules live in those layers.
- Internal transport: QUIC over `quinn` with `rustls`, with mutual TLS on every call between services. HTTP stays at the customer edge.
- Runtime: `tokio`, because `hyper` and `quinn` require it. The blocking crates keep their thread pools behind a small bridge until each is moved.
  The hand-written HTTP/1.1 server and client in the `melt-http` plan are dropped. Blueprint rule ARCH-D-002 is the test: own the products, not the protocol plumbing. The decision is recorded in `docs/engineering-strategy.md`, Stage 1. The code lands in the `melt-http-hyper` and `melt-quic` features.
  2026-10-10: the deciding steps under the buy-versus-build procedure are 4 and 5 for `hyper`, `quinn`, `rustls`, and `tokio`. Step 2 builds the router and middleware above them. Step 6 refuses axum and tower. ARCH-D-002 is no longer the test.

## 2026-10-01: the layer-three migrator is replaced by one master seed and background data moves

Choice: `melt_data::migrate` and its numbered `NNN_description` chain are removed. `melt_data::seed` takes one idempotent program and one version declared in source. It runs the framework tables and the application's statements in one transaction under an advisory lock, and it records the version in `schema_meta` before it commits. A database recorded at a newer version is refused before any statement runs. The seed is validated before it touches the database: no data statements, no `CREATE` or `ADD COLUMN` without `IF NOT EXISTS`, no `CONCURRENTLY`, and no raw drop. A drop goes through `Stmt::DropTableIfEmpty` or `Stmt::DropColumnIfEmpty`, which check first and abort the whole seed if the table has a row or the column has a value. `melt_data::moves` runs data moves as a versioned, journaled, resumable, batched, throttled background job. Each batch is found by keyset, advances the `data_moves` journal in the same transaction, and is idempotent. The job runs as a short-lived role from `migration_role_sql`.
Alternatives: keep the numbered chain with its compatibility checklist (DATA-D-014 as it was written).
Reason: the owner ruled on 1 October 2026 (Blueprint DATA-P-012 to DATA-P-014, DATA-D-017, DATA-D-018) that numbered chains mix concerns and make environments impossible to reproduce. The seed converges any starting point to one schema, so an environment is reproducible from source alone. A test diffs schema dumps from an empty database, a seeded one, a database from the earlier release, and a database at an older seed version. The earlier release's `schema_migrations` table is left alone and left out of the diff. Nothing else in the repository called the old runner. Exception: none. No numbered chain remains.
Mutation testing: not run on the new code yet.

## 2026-10-02: recovery writes its success entry after it wins the claim and before it touches anything else

Choice: `RecoveryService::recover` writes `recovery.verified` once the proof checks out. The `recovery.succeeded` entry is written inside the completion transaction, after the shard has been spent (so the caller won the race) and before any device is revoked or notified and before the commit. A caller that loses the race writes `recovery.failed`. Support recovery does the same with `recovery.support.completing` first and `recovery.support.completed` after the claim, and a lost claim is recorded as a denied `completed`.
Alternatives: write `succeeded` before the claim, as before. Write it after the commit.
Reason: before the claim, six racing recoveries wrote six "succeeded" rows for one grant. After the commit, an unwritable audit store would leave a completed recovery with no entry, against the audit-first rule. In the transaction after the claim, an unwritable entry rolls everything back, and one grant has exactly one entry. Support recovery also deletes the old recovery shard in the same transaction, so a lost phrase cannot be used later.
Mutation testing: not run on the new code yet.

## 2026-10-02: `melt migrate` reads the seed from a JSON file, and data moves stay in code

Choice: `melt migrate seed|check|status [--file db/seed.json]` loads the application's seed from a JSON file (`melt_data::seed::parse_seed`): a version and a list of statements, where a drop is an object that goes through the same empty-check as in code. `seed` applies it, `check` exits 1 unless the database is seeded at the file's version, and `status` prints the recorded version and the data-move journal. Connection settings come from `MELT_DB_*` environment variables, never from arguments. Data moves are code (`melt_data::moves`), so the application runs them from its own job. `status` shows how far they have got.
Alternatives: link the application's compiled seed into the `melt` binary, which a generic CLI cannot do. Run the application's own migrator binary through cargo, which makes the command depend on the build.
Reason: a file gives one command that works for any application and the same validation as the compiled seed, so the pre-rollout Job can be `melt migrate seed`. The strings are leaked so the seed is `'static`, which is fine for a program that exits when it is done.

## 2026-10-02: the key file loader follows symlinks, and a sealed audit justification is bound to its row

Choice: `keyfile::load` resolves the path, opens the resolved file with `O_NOFOLLOW`, and runs every check (regular file, mode, owner) on the opened descriptor. A symlink to a good file loads, which a Kubernetes Secret volume needs. A link to a loose file is still refused. `AuditLog::record` seals a justification with a context made from the row's action, actor, resource type, and resource id, each with its length. `open_justification` takes those four fields.
Alternatives: keep refusing symlinks and require `subPath` mounts. Keep one constant context for every justification.
Reason: the documented deployment is a Secret volume, and refusing every link made startup fail there. The checks that matter run on the final file. A justification sealed under one constant context could be copied onto another audit row and still open, which would let someone move a reason to a different entry. Rows written before this change do not open under the new context. The audit database holds no production rows yet.
Mutation testing: not run on the new code yet.

## 2026-10-02: runbook secrets arrive by name, and every refusal is an event

Choice: a step's `secrets` list names secrets in lowercase with dashes. The engine passes each to the command as an environment variable in upper case with dashes as underscores (`cutover-token` becomes `CUTOVER_TOKEN`), read from the engine's own environment, where the node's secret store puts it. A secret that is not set fails the step before the command starts. Every event carries the operator. Events that end something carry an outcome (`passed`, `skipped`, `failed`, `attested`, `restored`, `refused`). A refusal from `step`, `gate`, or `attest` writes a `refused` event on a best-effort basis, because the refusal is already the answer. A receipt for a catalog step cannot outlive the design's cap (2 or 48 hours).
Alternatives: pass the whole parent environment. Leave refusals out of the log.
Reason: the child process runs with a cleared environment so nothing leaks to it, which also meant a declared secret could never arrive. Naming each one keeps the allowlist. Without refusals in the log, a blocked or probing attempt left no trace. Whether workctl delivers secrets as environment variables was not checked. This is the engine's side only.
Mutation testing: not run on the new code yet.

## 2026-10-09: melt does not target Kubernetes

Choice: owner decision, 9 October 2026. Melt does not target Kubernetes. `melt-runtime` is the runtime and `melt deploy` is the deploy step. `melt manifests emit` and `melt manifests check` are removed with their 22 tests. Nothing in the workspace read their output. The six ledger rules they marked at manifest level (DEPLOY-C-003, C-016, C-030, WORKER-C-006, ENV-C-007, ENV-C-021) go back to pending. Each note names the melt-runtime equivalent that will satisfy it: a secret mount per workload, a digest check at launch, health gates, a network policy per container, and frontend instances on separate hosts. The key file loader keeps following links. Its reason is now melt-runtime's secret mount, which rotates a key by swapping one link.
Alternatives: keep the manifests as an optional export with no place in the deploy path. Keep the ledger marks because the rules still hold for the YAML.
Reason: the README and `docs/plan.md` already said melt drops Docker and Kubernetes and launches OCI images itself. The engineering plan and the M9 work drifted from that. An export nobody deploys from is code to maintain with no user, and a ledger mark for a file nobody runs is not evidence. The next features are `melt-oci-launcher`, melt-runtime's own OCI launcher, and `melt-manifests-deploy`, re-scoped to `melt deploy` on melt-runtime. Those rules are marked again when `melt deploy` checks them on a running host.

## 2026-10-09: Melt buys well-known utilities

Choice: owner decision, 9 October 2026: "we don't need to rewrite well known utilities." `docs/deps.md` wins. Melt buys well-known utilities, such as `zeroize`, `base64`, `getrandom`, `pbkdf2`, and `blahaj`, and never rewrites them. `docs/deps.md` lists each one with its reason. `docs/plan.md` rule 6 still holds: melt never rewrites TLS or cryptographic primitives.
Alternatives: the closed list in section 2 of `docs/engineering-plan.md` (29 September 2026, commit b16fe06). It named `aes-gcm`, `hkdf`, `hmac`, `sha2`, `p256`, `ecdsa`, `argon2`, and `rustls`, with nothing else in that area. It also said melt writes `zeroize`, base64url, BIP-39 wordlists, Laplace noise, token buckets, and JWT encoding.
Reason: it extends the 1 October 2026 ruling that melt buys small, mature libraries and owns the layers above them (the 2026-10-01 entry, melt buys hyper, quinn, rustls, and tokio). It also follows the 29 September 2026 serde_json entry: own-the-stack targets vendor products, not general-purpose libraries. This resolves the deviation the engineering plan recorded on the cryptography exception list.

## 2026-10-09: melt may depend on Superfield libraries and utilities

Choice: owner decision, 9 October 2026: "that's not a good rule, melt will import a number of superfield utilities/libs." The rule "Melt links no sibling crate" is withdrawn. Melt may depend on Superfield libraries and utilities. Each allowed link is listed in `scripts/product-deps.toml`, and `scripts/check-product-deps.py` fails CI on any other link. Today the list is `wham` and `anomaly`. This decision adds no link.
Kept: melt never absorbs a sibling's whole product and never copies a sibling's stub. A gap in a sibling is still filed as a feature in that sibling's plan group.
Alternatives: keep "Melt links no sibling crate" with named exceptions, as `docs/plan.md` rule 1 and the monorepo strategy said, with `wham` and `anomaly` as the exceptions from 2 October 2026.
Reason: Superfield libraries are not vendors, so the keep-protocols-drop-vendors rule does not reach them. The `anomaly` link already existed in the code and the allow list. This resolves the deviation the engineering plan recorded on that link.

## 2026-10-09: PostgreSQL is a named exception

Status: owner decision, 9 October 2026, after review of the evidence below. Origin: section 2 of `docs/engineering-plan.md`, 29 September 2026, commit b16fe06, which called it a decision forced by the blueprint. It moved here on 9 October 2026, because the engineering plan does not change direction.
Choice: PostgreSQL is infrastructure, like the Linux kernel. melt does not rewrite the server. melt rewrites the client: `melt-pg` speaks the Postgres wire protocol. sqlx, tokio-postgres, and every ORM stay out.
Alternatives: an on-disk store inside each crate, as the original M3 and M4 text in `docs/plan.md` describes.
Reason: the blueprint puts the property graph (DATA-P-004), the task queue (TQ-A-001), telemetry (OBS-P-002), audit, the journal, flags, and the ETL journal in Postgres.
Evidence it agrees: `docs/deps.md` lists PostgreSQL as a named exception. `docs/plan.md` rule 6 says each named exception is listed there. The `docs/plan.md` table drops sqlx, tokio-postgres, Diesel, and SeaORM for `melt-pg` on the Postgres wire protocol. PostgreSQL is in no Vendor dropped column. No entry here says otherwise.
Noted at review: commit b16fe06 wrote the deps.md row and the plan.md table row in the same change as the engineering plan. Rule 6 itself names only the kernel, Chromium, TLS, and cryptographic primitives.

## 2026-10-09: melt-cred is the KMS

Status: owner decision, 9 October 2026, after review of the evidence below. Origin: section 2 of `docs/engineering-plan.md`, 29 September 2026, commit b16fe06. It moved here on 9 October 2026.
Choice: `melt-cred` is the KMS. It does envelope encryption, key versions, rotation, leases, and audit, served over a local socket. Apps never see a key.
Alternatives: a hosted KMS SDK. Keys in env vars, as the blueprint's `rs` files do.
Reason: DATA-P-007 makes a KMS a hard dependency. DATA-C-007 forbids keys in env vars.
Evidence it agrees: the `docs/plan.md` table drops hosted KMS SDKs for `melt-data` and `melt-cred` with an AES-GCM envelope. `docs/plan.md` M2 gives `melt-cred` an encrypted store, leases, a local socket, and an audit log, and keeps every secret out of argv and the environment. The README maps secrets to `melt-cred`. `docs/deps.md` lists the envelope crates for `melt-cred`.
Noted at review: commit b16fe06 added the Data layer row. Before it, `docs/plan.md` called `melt-cred` a secret store, not a KMS.

## 2026-10-09: melt-telemetry is the direct-to-Postgres exporter

Status: owner decision, 9 October 2026, after review of the evidence below. Origin: section 2 of `docs/engineering-plan.md`, 29 September 2026, commit b16fe06. It moved here on 9 October 2026.
Choice: spans and logs go into the `episodes` schema over the app's own pool, with no collector between an app and Postgres and no hosted ingest. Probes stay external and write to the same schema over the API.
Alternatives: an OTLP receiver with an on-disk trace and metric store, as the original M3 text in `docs/plan.md` describes.
Reason: OBS-P-003 forbids collectors and hosted ingest. OBS-P-002 puts telemetry in Postgres.
Evidence it agrees: the `docs/plan.md` table drops Datadog, Grafana, and the OTel Collector, and keeps OTLP. The PostgreSQL row in `docs/deps.md` names telemetry. The earlier entries, "telemetry uses the tracing crate and no OpenTelemetry crate" and the superseded two-stage telemetry entry, both store into Postgres.
The owner chose: Postgres is the telemetry store. There is no on-disk store.
Fact, not an owner choice: the dev loop collector, `melt-collector`, is the `anomaly` OTLP/HTTP receiver for `workctl`, `flowd`, and CI containers. It writes what they send into the same `episodes` schema. It is not between an app and Postgres. A melt app exports straight to Postgres over its own pool. `docs/architecture.md` says so.
Noted at review: the M3 text in `docs/plan.md` still says on-disk store. `docs/plan.md` marks that text superseded.

## 2026-10-09: melt-queue is the single-table Postgres queue

Status: owner decision, 9 October 2026, after review of the evidence below. Origin: section 2 of `docs/engineering-plan.md`, 29 September 2026, commit b16fe06. It moved here on 9 October 2026.
Choice: one `task_queue` table, not an on-disk log. Atomic claim, bounded retries, dead rows kept, LISTEN/NOTIFY only in the API, fan-out over SSE, and polling as the source of truth.
Alternatives: a durable append-only log on disk, as the original M4 text in `docs/plan.md` describes.
Reason: TQ-A-001 puts the task queue in Postgres.
Evidence it agrees: the `docs/plan.md` table drops Redis, RabbitMQ, and SQS for `melt-queue`, with "one Postgres table" as the protocol kept. The README maps the task queue to `melt-queue` and `melt-worker`. The PostgreSQL row in `docs/deps.md` names the queue. The earlier entries on the claim token and on per-type views build on that table.
Noted at review: commit b16fe06 wrote "one Postgres table" into the `docs/plan.md` table. The M4 text still says a log on disk, and `docs/plan.md` marks it superseded.

## 2026-10-09: melt-runtime writes its launcher on libc and links no fastenv code

Choice: `melt-runtime` launches containers itself. The child is a raw `clone(2)` into new namespaces that makes only system calls on memory prepared before the clone, then `execve`s. Images come from an OCI layout or a registry by digest, and every blob is verified before it is named. Melt buys `oci-spec`, `tar`, `flate2`, and `ureq`, and uses `libc` for the system calls. No fastenv crate is linked, so `scripts/product-deps.toml` is unchanged. Superseded on 2026-10-23: the launcher moves into fastenv and `melt-runtime` links fastenv's library (the 2026-10-23 entry above).
Alternatives: link fastenv, whose launcher runs the `crun` binary and whose optional backend is youki's `libcontainer`; buy `libcontainer` directly; use `nix` or `rustix` for the system calls.
Reason: plan M1 says no crun. `libcontainer` is a whole runtime with optional C `libseccomp` and systemd support, which fails plan rule 5. fastenv has no OCI manifest, index, or registry code, and its overlay mount is tied to its fork registry. Linking fastenv for two health enums would add `core` to Melt's allow list and pull fastenv's whole tree. `libc` is already bought. `nix` and `rustix` do not cover `clone` with namespace flags, so `libc` would still be needed. The comparison is in `docs/design/runtime.md`.
2026-10-10: plan rule 5 is a design-size rule now, not a reason to refuse a library. The deciding step for refusing `libcontainer` under the buy-versus-build procedure is 1. It is a whole runtime that keeps its own container state. Step 3 agrees, because isolation is a hard part.

## 2026-10-09: melt-auth buys the bip39 crate for recovery phrases

Choice: `melt-auth::mnemonic` uses `bip39` 3.0.0 for the English word list, the checksum, and the phrase encoding. The hand-written encoder and `bip39-english.txt` are removed. Default features are off. Only `zeroize` is on, so the crate wipes a parsed phrase's word indices on drop. The public API, the 24 word rule, and the refusal reasons are unchanged.
Alternatives: keep the 60 line encoder. Use `tiny-bip39`, which is a fork with fewer users.
Reason: the 9 October 2026 owner decision says melt buys well-known utilities. `bip39` is the rust-bitcoin implementation, so it is the well-known one. Before the old code was removed, it made 32 phrases from random entropy. They are kept in `crates/melt-auth/tests/fixtures/old-melt-phrases.txt`, with the 24 official English vectors from `trezor/python-mnemonic`. A test proves both decode to the same entropy and encode back to the same phrase. A test also pins the crate's word list to the SHA-256 of the standard list.
Known limit: the crate's parser keeps its bit and entropy scratch arrays on the stack and does not wipe them. melt wipes every buffer it owns: the typed phrase, the entropy, and the 33 byte array it reads back.

## 2026-10-09: melt-http's client is hyper-util's client with a thin layer above it

Choice: `melt_http::Client` is `hyper-util`'s pooled client (`client-legacy`, HTTP/1.1 and HTTP/2) over `hyper-rustls` with the `ring` provider. Melt writes only the layer above it, in `crates/melt-http/src/client.rs`. A call made with the server request's `Ctx` joins that trace as a child span and carries the same `x-request-id`. A call without one starts a new trace. The layer sets `traceparent`, `x-request-id`, and the bearer token, replacing any the caller set, and marks the token header sensitive. One deadline covers connect, request, response head, and a body read through `ClientResponse::bytes`, which also caps the body size. Trust is the authorities the caller passes as PEM. There are no system roots and no switch that turns verification off. A client built without trust refuses `https` URLs before it connects. This is not a new owner decision and changes no direction. It follows the owner's ruling of 30 September 2026 that melt writes no HTTP (the 2026-10-01 entry, melt buys hyper, quinn, rustls, and tokio) and the owner decision of 9 October 2026 that melt buys well-known utilities (the 2026-10-09 entry above).
Alternatives: `ureq`, which `melt-runtime` and `anomaly` already use. reqwest. A hand-written connector on `tokio-rustls` in place of `hyper-rustls`.
Reason: melt-http's server already runs `hyper` on `tokio`, so its own client is the same library on the same runtime, with HTTP/2 over ALPN. `ureq` blocks a thread per call, has no HTTP/2, and would need a blocking bridge inside every async handler. It stays the right client for blocking callers such as `melt-runtime`. reqwest is dropped by `docs/plan.md`: it is a large client framework with its own redirect, cookie, proxy, and root store policy, and it adds nothing melt-http needs above `hyper-util`. `hyper-rustls` is the rustls project's connector for `hyper-util`, so writing one would copy it. Its root store features stay off.
Tests: `crates/melt-http/tests/client.rs` runs the client against melt-http's own server over plain HTTP and TLS with a test authority. It checks trace and request id propagation through two servers, a bearer token, HTTP/2 over TLS, refusal by another authority, the deadline on the head and on the body, and the body cap. Defeat run: with the `traceparent` header removed, the trace test and the TLS test fail.

## 2026-10-09: melt-etl buys async-imap for its IMAP client

Choice: `melt-etl::imap` uses `async-imap` 0.11.3 (the `runtime-tokio` feature, default features off) with `imap-proto` for framing and parsing. The hand-written client is removed: the line reader, the literal reader, the quoting, and the response parsers. TLS is implicit TLS through `tokio-rustls` with the `ring` provider. Trust is the authority the caller passes as PEM to `ImapTls::from_ca_pem`, with no system roots and no switch that turns verification off. There is no STARTTLS, so nothing can strip TLS and fall back to plain text. `ImapSource::new` and `ImapConfig` are unchanged: a plain connection still refuses any host, or any resolved address, that is not loopback. `ImapSource::with_tls` is the new constructor, and it accepts any host because the handshake finishes before the password is sent. This is the same split `melt-pg` made between `connect` and `connect_tls`. The `Source` trait, the stream key, the UID cursor, and the UIDVALIDITY epoch are unchanged. This is not a new owner decision and changes no direction. It follows the 1 October 2026 rule, from the owner's ruling of 30 September 2026, that melt buys mature protocol libraries and owns the products, not the protocol plumbing (the 2026-10-01 entry, melt buys hyper, quinn, rustls, and tokio) and the owner decision of 9 October 2026 that melt buys well-known utilities (the 2026-10-09 entry above). The 2026-10-09 PostgreSQL entry names only the Postgres client as a protocol client melt writes.
Alternatives: the `imap` crate, whose last stable release is 2.4.1 from January 2021, with 3.0 still in alpha. `async-imap` 0.12.0, released 30 September 2026, which needs Rust 1.88 against the workspace's declared 1.82, and adds `nom` 8 and `base64` 0.23 where 0.11.3 reuses `nom` 7 and `base64` 0.22 already in the lockfile. `imap-next` and `imap-client`, which are younger and much less used. Keeping the written client.
Reason: `async-imap` is the maintained Rust IMAP client. Delta Chat ships it, and it had releases in February, July, and September 2026. melt-etl stays blocking like `melt-pg`, so each `ImapSource` owns a single-threaded tokio runtime and blocks on it, the bridge the 2026-10-01 entry allows. It must be called from a blocking thread.
What melt still writes, and why: the crate's `uid_search` and `uid_fetch` drop the tagged status, so a `NO` comes back as an empty answer. For this adapter an empty window means the loop moves on, and a missing message means "expunged", so either would move the cursor past mail that was never read. melt sends those two commands with the crate's `run_command`, reads the crate's parsed responses with `read_response`, and fails the batch on any status but `OK`. Tests prove a `NO` to either command fails the batch. melt also wraps the socket in a read budget of the largest message plus 256 KiB per command, sets a deadline per command, and sets `TCP_NODELAY`, because the crate writes a command's tag and text as separate writes and Nagle's algorithm held each command for about 40 ms. Sizes are asked for before bodies (`UID FETCH <uids> (UID RFC822.SIZE)`), so a message over the limit is a bad item and its body is never fetched. A partial fetch (`BODY.PEEK[]<0.n>`) was tried first and dropped: Greenmail 2.1.3 answers `BODY[]<0>{n}` with no space before the literal, and `imap-proto` rightly refuses it. Greenmail also reports RFC822.SIZE as the body without the header, so the read budget is the backstop when a server's size is wrong.
The sparse-mailbox logic is unchanged and still melt's: a window starts as wide as the batch, doubles each time one comes back empty, and the loop cannot end at a gap. A refused login is still a clean failure, on Greenmail and on the fake server, plain and over TLS.
Known limits: the crate grows its buffer to a literal's announced size before reading it, up to its own cap of 512 MiB, so a hostile server can make the client hold that much once before the read budget stops it. `imap-proto` keeps the backslash escapes of a quoted string, so a body sent quoted keeps them. A quoted string cannot hold CR or LF, so no real message (header, blank line, body) can arrive that way. LOGINDISABLED is refused before the password is sent only when the server lists it in its greeting. A server that lists it only in a later CAPABILITY answer refuses the LOGIN itself, and the adapter reports that refusal. The pre-login CAPABILITY round trip is gone because the crate exposes no way to read its answer before login.
Tests: `crates/melt-etl/tests/imap_fake.rs` has 39 tests on the fake server, now also behind TLS with a test authority: login and fetch over TLS, a wrong password over TLS, a server from another authority or for another name refused before any command, and a TLS client that never falls back to plain text. `crates/melt-etl/tests/imap_greenmail.rs` keeps its 2 tests on Greenmail, including the wrong password and the run through the runner into Postgres. Defeat run: with the empty-window doubling removed, the sparse-mailbox test fails with "3000 searches, so the window did not grow".

## 2026-10-09: melt-runtime's default seccomp filter is an allow list from moby's profile, compiled by seccompiler

Choice: every container runs under moby's default seccomp profile as it applies to a container without `CAP_SYS_ADMIN`: an allow list with `EPERM` for everything else, conditions on `socket`, `personality`, and `clone`, and `ENOSYS` for `clone3`. The list is generated once from a pinned commit of the profile into `seccomp_profile.rs`. `seccompiler` compiles it. Named users resolve from the image's own `/etc/passwd` and `/etc/group` by runc's rules, so a numeric uid that the file lacks now gets gid 0, not a gid equal to the uid.
Alternatives: a deny list of the calls the profile refuses; `libseccomp` through the `libseccomp` crate, which is already in `Cargo.lock`; a BPF program written by hand.
Reason: a deny list lets through any call it does not name, including later kernel calls and x32 call numbers. `libseccomp` needs the C library and its headers at build time. melt does not write BPF when a pure Rust compiler exists. The gid rule matches what the same image does under Docker. The detail is in `docs/design/runtime.md`.

## 2026-10-10: melt-runtime adopts containers after a restart by pidfd, cgroup, and start time, with no shim

Choice: each service's state file keeps the last spec and its container's id, PID 1, start time, and boot id. A restarted runtime adopts a container only when the PID is in the container's cgroup with the recorded start time, checked again after a pidfd pins it, and then drives it only through the pidfd. A dead container is noted and restarted on request. A record naming a reused or foreign PID is refused, and that process is never signalled. One runtime holds a root at a time, by a POSIX record lock on `<root>/lock`, not `flock`. A `flock` belongs to the open file, so a child forked by any thread of the host kept it until that child exec'd. CI run 20261010T051016Z failed that way under load: a dropped runtime still held its root.
Alternatives: a per-container shim process, as containerd uses, that stays the container's parent and keeps its exit status; adopting by cgroup membership alone; signalling by bare PID.
Reason: a shim is a second long-lived executable per container, which the launcher was built to avoid. Its only gain is the exit code of a container that ends while the runtime is down, which is reported as `Exit::Unobserved` instead. Cgroup membership alone cannot tell PID 1 from another process in the cgroup, and a bare PID can be reused. The detail is in `docs/design/runtime.md`, section Restart recovery.

## 2026-10-10: melt-pg's exception is withdrawn; melt buys its Postgres wire client

Status: owner decision, 10 October 2026. It changes the client half of "2026-10-09: PostgreSQL is a named exception". The server half stands: PostgreSQL is a substrate, and melt does not rewrite it.
Choice: melt stops hand-writing the Postgres wire protocol. `melt-pg` becomes a thin layer over a bought wire client. The layer keeps what step 2 of the buy-versus-build procedure assigns to Melt: roles, the seed's version check, the field-encryption context, audit identity, and the blocking API its callers use. `sqlx`, Diesel, SeaORM, and every other ORM stay out, under step 6. The owner refuses `sqlx` because it is not agentic-first: it is mostly macros, a convenience for humans that agents cannot easily read or reproduce. The client is chosen by the plan feature that moves `melt-pg`, from protocol clients without a migration or schema model, such as `postgres-protocol`, `tokio-postgres`, or `postgres`.
Alternatives: keep the hand-written client as an owner-confirmed exception, as the 9 October 2026 entry did.
Reason: the buy-versus-build procedure in `docs/engineering-strategy.md` section 3 imports stable, spec-bound computation (steps 4 and 5). The Postgres wire protocol is that. The owner ruled that `melt-pg` does not comply and gets no exception. The audit of 10 October 2026 also found hand-written base64, direct `/dev/urandom` reads, a hand-written constant-time compare, and no SASLprep inside it.

## 2026-10-11: melt-data validates with a bought JSON Schema validator, and keeps the registry

Status: no change of direction. It replaces a build. `docs/plan.md` already keeps JSON Schema as a protocol. The 2026-10-10 entry above applies the buy-versus-build procedure.
Choice: the JSON Schema validation algorithm is imported. `melt-data` keeps the registry layer: the type registry, the audit entry before each access, and the call that validates each write against its type schema. The hand-written validator in `crates/melt-data/src/jsonschema.rs` is the build this choice replaces. The plan feature that moves it chooses the validator crate.
Alternatives: keep `jsonschema.rs`. Treat the schema as Melt's own data shape and write the algorithm in house.
Reason: step 5 of the buy-versus-build procedure decides. JSON Schema is a public spec, so a validator is inert computation that changes only when the spec changes. The 2026-09-29 `serde_json` entry reasons the same way about the parser. Step 2 keeps the layer above it. DATA-D-003 requires that every write is validated against its type schema, and the registry is what calls the validator.

## 2026-10-10: the buy-versus-build procedure decides every melt dependency

Status: owner decision, 10 October 2026, recorded as "Buy versus build" in `docs/engineering-strategy.md` section 3. It changes `docs/plan.md` rules 3 and 5.
Choice: each line in `docs/deps.md` names the step of the procedure that decides it. Rule 3 no longer says a crate with no reason gets rewritten. A crate with no reason goes through the procedure. It keeps a line or is removed. Rule 5 stays as a design-size rule for what melt builds. It is never a reason to refuse a library. Blueprint rule ARCH-D-002 is no longer the test. Older entries that cited ARCH-D-002 or rule 5 keep their history. Each carries a dated note that names the deciding step.
Alternatives: keep rule 3's default of a rewrite. Keep the ARCH-D-002 maturity test.
Reason: rule 3's default named a rewrite as the answer. Step 5 refuses a rewrite of inert computation, as it refused the hand-written JSON parser. Rule 5 was used to refuse `libcontainer`. Rule 5 measures the size of what melt builds. It does not say whether to build.

## 2026-10-10: the audit record gains a structured detail column

Choice: `audit_log` has a nullable `detail` column of type JSONB. `AuditLog::record_with_detail` writes it. `AuditLog::record` writes null. The column holds facts that are not secret, in the clear. Secret text still goes in the sealed justification. `AUDIT_DDL` adds the column with `ADD COLUMN IF NOT EXISTS`, so a seed that carries it converges.
Reason: Platform's Git audit must name the refs a push changed, with their old and new SHAs. No column could hold them. Packed into `resource_id`, they would be hard to query. Sealed in the justification, they would be hidden from an auditor without the key. Step 2 of the buy-versus-build procedure makes audit a layer Melt builds. Step 7 places a field that any app can use in melt-data.

## 2026-10-10: melt-cred links ccsd-protocol for its CCSD client

Choice: `melt-cred::ccsd` links `ccsd-protocol` for the framing, the message types, the error codes, and the codec. Its own copy of the wire format is deleted. melt-cred keeps only the connection: timeouts, request IDs, and closing the client after a refusal. `Refusal` is now CCSD's `ErrorCode`. An error code outside CCSD's registry is a protocol error, not a refusal. `scripts/product-deps.toml` allows the melt to ccsd link. The `golden_*` tests still pin the bytes melt-cred sends. This is not a new owner decision. It changes no direction. It follows the 9 October 2026 entry above, which lets melt depend on Superfield libraries.
Alternatives: keep the copy, as the first client did when melt linked no sibling crate.
Reason: step 7 of the buy-versus-build procedure in `docs/engineering-strategy.md` section 3 decides it. Two Superfield products need the protocol, so it is a Superfield library. A second copy can drift from the daemon. The golden tests catch a drift only in the bytes they pin.

## 2026-10-10: runbook records and events live in Postgres, in the master seed

Choice: `melt-runbook::pg` keeps sealed receipts and attestations in `runbook_records` and the audit record in `runbook_events`, through `melt-pg`. It also writes every event to `episodes.logs` through `melt-telemetry`. Both tables are framework tables in `melt_data::schema::APP_DDL`, so every seeded database has them. `melt runbook` uses Postgres when `MELT_RUNBOOK_DB_HOST` is set, and needs `MELT_RUNBOOK_DB_CA` for a database on another host. The file store stays for offline use. This is not a new owner decision and changes no direction. It applies step 1 of the buy-versus-build procedure in `docs/engineering-strategy.md` section 3: state lives in the brain.
Alternatives: keep the shared directory as the only store. Give `melt-runbook` its own layer-two `apply`, as `melt-queue` has. Export the statements for each app to copy into its own seed. Write events only to `episodes`. Reuse the `MELT_DB_*` settings of `melt migrate`.
Reason: every melt app upgrades through a runbook, so the tables belong to the framework part of the seed, and `melt migrate seed` makes them with no work in the app. A layer-two `apply` is a second path for schema, which the migration policy forbids. `episodes` rows are scrubbed and age out with retention, so they cannot be the audit record. `runbook_events` keeps the exact event. The sealed column keeps the tamper check the file store had. A runbook database is shared by every node of ci, stage, and prod, which may not be the app database `MELT_DB_*` names, so it has its own settings.
Tests: `crates/melt-runbook/tests/pg.rs` runs ci and stage steps and a gate on real Postgres, then reads back the receipts, the audit rows, and the episodes rows. It also covers a moved sealed row, an unseeded database, and a missing episodes schema. `crates/melt-cli/src/runbook_run.rs` runs `melt runbook step` and `status` against a seeded database. Defeat run: with the episodes write dropped, the run test fails with 0 episodes rows against 27 audit rows.

## 2026-10-18: the unprivileged tier rewrites each program's loader and library path, in a copy in the tree

Status: applies the owner decisions of 18 October 2026 in `docs/design/runtime-unprivileged.md`. Feature `melt-runtime-unprivileged-exec`.
Choice: after the layers are merged, `melt-runtime`'s `retarget` module copies each dynamic program of the tree with a new `PT_INTERP` (the image's loader in the tree) and one `DT_RPATH` (the image's library directories in the tree), held in one new `PT_LOAD` segment. Libraries with a library path of their own and `#!` scripts are rewritten the same way. The copy is renamed over the tree's hard link, so the layer cache is never written. The entry is started directly. `testpg` uses the same pass and its `postgres` wrapper script is gone. An image user other than root is no longer refused.
Alternatives: static shims that run each program through `ld.so`; `LD_LIBRARY_PATH`; the host loader (ruled out by the owner); `patchelf` as a tool; the `arwen` crate (a port of `patchelf`); `goblin` or `object` to parse.
Reason: a shim leaves `/proc/self/exe` naming the loader, which breaks Platform's worker start, and needs a static binary per CPU. `LD_LIBRARY_PATH` reaches host programs that image programs start, such as the `sh` that `initdb` runs. Step 3 of the buy-versus-build procedure decides the build: this is the isolation of the tier, one of the hard parts. The code reads and writes four ELF64 structures and changes nothing in the original layout. `patchelf` is a host tool the tier cannot assume. `arwen` is young and edits more than this needs. A read-only parser would not remove the writing half. The detail is in `docs/design/runtime-unprivileged.md`.

## 2026-10-18: the unprivileged tier translates absolute image paths with a ptrace supervisor of its own

Status: applies the owner decisions of 13 and 18 October 2026 in `docs/design/runtime-unprivileged.md`. Feature `melt-runtime-unprivileged-absolute-paths`. It changes no direction.
Choice: each service on the unprivileged tier gets one supervisor process, forked by the launcher between `fork` and `exec`, inside the service's Landlock domain and cgroup. It attaches with `PTRACE_SEIZE` after the service names it with `PR_SET_PTRACER`. One more seccomp program stops each system call that takes a path (`SECCOMP_RET_TRACE`). The supervisor moves an absolute image path into the tree, a mount's target to its source, and the image's tmp directory to the service's own. It leaves relative paths, the host paths the tier gave the service, and their ancestors alone. At an exec of a script whose `#!` line names an absolute image path, it starts the tree's interpreter with the script, as the kernel would. `unpriv::merge` makes each link of the image with an absolute target relative, so the kernel follows it inside the tree. Where the CPU is not x86_64, or Yama forbids an ordinary user to trace its own service, `Runtime::open` says so in its notes and services start without the supervisor. The code is `crates/melt-runtime/src/translate.rs`.
Alternatives: PRoot as a bought tool; seccomp user notification with a supervisor; an `LD_PRELOAD` shim; a rewrite of known paths, such as `GIT_EXEC_PATH` set by Platform.
Reason: step 3 of the buy-versus-build procedure decides the build: this is the isolation of the tier, one of the hard parts. PRoot is a second program with its own model of the file system, in GPL-2.0 C, which melt would ship for each CPU. User notification cannot change a call's arguments, so it cannot make a process start a program of the tree. A shim misses static programs, raw system calls, and glibc's own start of `/bin/sh` in `system()` and `popen()`, and it would be a shared library to ship for each CPU and C library. A rewrite of known paths fixes one program at a time, and the owner's rule is general. No crate is added: the calls go through `libc`, and `seccompiler` compiles the filter. The cost, what still escapes, and the TOCTOU risk are in the design document.
Tests: `crates/melt-runtime/tests/unprivileged.rs`, `a_service_reaches_its_images_files_by_absolute_path_and_never_the_hosts`, as uid 1003. Defeat run: with the supervisor and the link rewrite dropped, `exec /usr/bin/env`, `exec` through an absolute link, `system()`, `popen()`, a read of `/etc/os-release`, and a read through an absolute link each fail with `EACCES` (os error 13). With only the link rewrite dropped, the two link cases fail with `EACCES` and the rest pass. With only the script step dropped, a `#!/bin/sh` script the service writes at run time fails with `EACCES`, by its absolute path and by a relative one. Platform's deploy test (`platform-deploy-test-unprivileged`, applied as a patch and not merged) passes with this mechanism. Before the ancestor rule, it failed at Platform's start with `ENOENT` from `canonicalize`. Before the script step, its push failed at the `pre-receive` hook.

## 2026-11-01: both launchers stay, and native is the non-default experimental provider

Choice: owner decision of 1 November 2026. It changes direction. Melt keeps both launchers. The legacy launcher (`LocalProvider` and its launch, image, rootless, unprivileged, cgroup and network code) stays the default. The native fastenv provider stays opt-in and experimental, chosen only by `provider: fastenv` in a spec. Feature `melt-runtime-delete-launcher` is closed as wontfix.
Alternatives: move the default to native and delete the legacy launcher (refused: no consumer has a real native run, and `melt-cli` deploy, `testpg`, `testmail`, `testrt` and the `melt-data` tests all depend on the legacy launcher); narrow the deletion to unused code (not chosen: the owner kept both paths whole).
Reason: native has no real-run evidence, and deleting the working path would break every current consumer with no fallback.
Consequence: this closes the open owner decision in the 2026-10-31 entry below: the production default does not move to native. It amends the 2026-10-23 entry: fastenv is not the default provider, and the in-house launcher is not retired. The native default gate stays as a report. A future move to native as the default needs a new owner decision.

## 2026-10-31: a gate refuses the native default change, and the default stays the legacy launcher

Choice: feature `melt-runtime-native-default` builds the gate in front of the default switch and does not make the switch. `melt_runtime::native_default_gate` holds a matrix of every existing Melt consumer and refuses unless each has no unsupported profile field and a native proof of each required kind at the minimum tier (a real process on the real provider, advisory) on the cutover base. `melt native-default-gate` prints it. Evidence stays advisory under the owner decision of 31 October 2026 that protected proof is not required.
Alternatives: switch the default now (refused: no consumer has a real native run); count fixture or legacy-launcher proofs (refused: a double is not the real provider and the legacy launcher is the baseline); fall back on refusal (refused by the contract).
Reason: the criterion says to change the default only after the matrix passes, and today it does not.
Consequence: the gate refuses on today's evidence. Open owner decision, left open: whether the production default ever moves to the native provider. The gate also reports that as a refusal. `docs/design/deploy.md` ("Native default gate") holds the matrix, the result and what was not observed.

## 2026-10-30: the native deployment client is opt-in, refuses rather than falls back, and rolls code back only

Choice: feature `melt-runtime-fastenv-provider`. `melt deploy` gains `provider: fastenv` with `tier: grant`. The client in `melt_runtime::native` runs a preflight of the whole spec against the provider's capabilities, persists desired state and the observed incarnation before each mutation, gates a new incarnation on health, stops only an exact incarnation, and stops an exclusive volume's old writer first. A spec without `provider` keeps the legacy launcher and Docker defaults. A refused native request never falls back.
Alternatives: switch the default to native (refused: the consumer cutover evidence does not exist); fall back to the legacy launcher on refusal (refused by the contract: no provider falls back to a weaker one); stop by service name (refused: wrong-incarnation termination); claim a data rollback (refused: no provider proves it).
Reason: the contract in `crates/fastenv/docs/service-seam.md` says Melt owns desired deployments and fastenv owns observed state, joined by the immutable incarnation id.
Consequence: the changed-spec path needs a provider that serves `replace`, which the version 1 server does not yet, so it is refused by name there. Evidence is a stateful test double and `LocalProvider`, advisory only. `docs/design/deploy.md` ("Native deployment client, as implemented") holds the matrix and the runs not made.

## 2026-10-30: credential orchestration is a fixture-proven library, not wired into deploy

Choice: feature `melt-runtime-credential-orchestration`. `melt_runtime::credential_orchestration` composes prepare, bind and activate over two seams (a session authority and a process host), with a durable intent journal, bounded deny, drain and cleanup compensation, per-incarnation sessions, and renewal that needs fresh liveness. It is not called by `melt deploy`.
Alternatives: wire it into `melt deploy` now (refused: `melt-cred` has no session client and fastenv's version 1 server serves no `attest`, so the wired path could only run against doubles and would suggest `ccsd-proxy` works); fall back to `file` when proxy is unsupported (refused by chapter 7 and the P10 rule); continue a half-started operation after an unknown outcome (refused: it could activate speculatively).
Reason: an unobserved capability is unsupported, and fixture evidence is advisory. Intent is journaled before each step because the composition cannot make independent stores atomic.
Consequence: `credentials.mode: ccsd-proxy` stays refused in `melt deploy`. The contract, the matrix and the open items are in `docs/design/runtime.md` ("Credential orchestration, as implemented"). Open for the owner: the receipt wire message number, a real session client in `melt-cred`, and the lifecycle watcher.


## 2026-10-30: event sources enqueue through the application API and the controller never sees them

Choice: schedule, webhook and database-event adapters (`melt-runtime/src/event_sources.rs`) enqueue one task per durable source key through an `EnqueueApi` and start nothing. The queue's `(agent_type, idempotency_key)` uniqueness is the dedupe authority. Cursors only bound work. Timezones are `UTC` and fixed offsets: a named zone is unsupported. Missed runs are `Skip` (latest only) or `CatchUp` of the most recent `max`, hard cap 1000. Webhooks are authenticated by HMAC-SHA256 with a timestamp tolerance and a burst bound. Database-event feeds are authenticated by peer identity and read from a durable cursor.
Alternatives: a chrono-tz style timezone database (a new dependency for a case no consumer needs yet); the controller consuming events directly (a second trigger path next to the queue).
Reason: one path to a worker keeps the claim, drain and epoch contracts unchanged. The legacy launcher default and the controller's refusal of `TriggerConfig::Event` are unchanged. Evidence is advisory. See `docs/design/scheduler.md`, "Event sources", for what is not built.

## 2026-10-30: melt-flow buys tonic and prost for the flowd carrier, and sends a pin, never a scope

Choice: `melt-flow` speaks flowd's execution-attempt protocol (`BeginExecution`, per-step `SubmitRun`, `CancelExecution`, `GetExecution`) over gRPC with `tonic` 0.12 (transport, codegen, prost, tls) and `prost` 0.13, plus `tokio`. Messages and the client and server stubs are generated from `crates/melt-flow/proto/flowd.proto` by `tonic-build` outside the build and committed in `src/pb/flowd.v2.rs`, the way `anomaly` handles OTLP. There is no build script and no `protoc` at build time. The proto is an excerpt of ctl's `flowd.proto`: the message and enum definitions are copied verbatim with the same field numbers, and only the five calls melt-flow makes are kept. A test pins its hash. No ctl crate is linked, and a test reads the `Cargo.toml` dependency names. Regenerate by running `tonic-build` 0.12 with `build_client` and `build_server` on the excerpt, then update the pin.
Alternatives: write HTTP/2 framing and protobuf by hand (rejected, step 5: correctness is the whole risk); link ctl's `forge-flowd-proto-grpc` (rejected: no application binary links a ctl implementation crate); HTTP and JSON (rejected by `ctl/docs/flowd-transports.md` 4.6, which chose gRPC).
Reason: the procedure in `docs/engineering-strategy.md` ("Buy versus build"). Step 1: tonic holds no store, schema, clock, identity or trust model of its own. Step 2: authentication stays Melt's and flowd's, since the bearer token is opaque and tonic only carries it as metadata. Step 3: not a hard part. Step 4: gRPC over HTTP/2 and TLS is a stable wire protocol bound to a public spec. Step 5 decides: it is inert protocol plumbing, so Melt imports the mature widely used implementation. Step 6 does not refuse it: tonic's value is the transport, not a macro layer, and the generated code is committed and readable. Strategy section 3 says Melt buys protocol plumbing and owns the products.
Manifest mapping, decided from `ctl/docs/flowd-transports.md` 7.1 and 11.6 ("Zero Caller-Asserted Scope"): the client sends a step reference and a digest pin (`project_id`, expected `workflow_digest`, `source_oid`, `execution_profile`, `step_id`) and an idempotency key. It sends no commands, environment, secrets, capabilities, mounts, limits or workspace. It compares the resolved manifest digest and the required step ids with the pin and cancels the attempt on any difference. A lost reply to `SubmitRun` is an unknown outcome and is never retried.
Consequence: evidence is advisory (an in-process tonic peer on loopback, no real flowd, no TLS exchange, no enrolled session). `melt/docs/architecture.md` ("melt-flow") records what was not observed and the ctl-side gap.

## 2026-11-04: recurring schedules are rows a person writes, fired by the API server sweep; the schedule event source is retired

Choice: owner direction of 4 November 2026 (revised finding 6 of the carbonext-infra upstream findings). It changes direction. A recurring schedule is a `cron_schedules` row written through the melt-queue schedule API with the `created_by` of the person's user session. The sweep in the API server fires it by blueprint TQ-D-010: one transaction a tick locks each due row, inserts one task with `created_by` copied from the row and the key `cron:<schedule_id>:<due instant>` (TQ-D-011), and advances `next_fire_at` past now. A stopped API fires once on return. `melt deploy` creates no schedule and has no schedule syntax. The schedule path of `melt-runtime/src/event_sources.rs` (`ScheduleSource`, its cursor, `MissedPolicy` and catch-up) is removed, and the schedule kind is refused before publication with a message that names the queue schedule API. The `every`/`daily` grammar and fixed-offset timezones move into `melt-queue` as the one library for `next_fire_at`. Webhook and database-event adapters are unchanged.
Alternatives: schedules in the deploy spec (withdrawn by the owner); keep both schedulers (two triggers for one job, one of them with no accountable person); a database-side scheduler, a CronJob, OS cron or a timer in every replica (TQ-X-007); keep `CatchUp` for missed windows (TQ-D-010 fires once).
Reason: blueprint TQ-P-006 makes the configuring human the authority of every scheduled task, and TQ-X-007 forbids a trigger with its own identity. The cursor-per-source, deploy-configured schedule carried no `created_by` and fired from outside the API.
Consequence: this supersedes the schedule half of the 2026-10-30 event-source entry, and the plan feature `melt-deploy-scheduled-tasks`. Evidence is advisory: real Postgres on a developer host. See `docs/design/scheduler.md`, "Recurring schedules".

## 2026-11-04: `melt new --ci forgectl` writes a forgectl gate in place of `.github/`, and doctor checks it

Choice: feature `melt-new-forgectl-ci-mode`. `melt new` takes `--ci github|forgectl`, default `github`, which writes the same tree as before. `--ci forgectl` writes `.forgectl.yaml` (`ci.command: bash scripts/ci-gates.sh`) and an executable `scripts/ci-gates.sh` that runs the cargo commands of the rust-build, rust-lint, rust-format, rust-unit and rust-integration workflows with `--offline`, and writes no `.github/` path. `melt new --adopt <dir> --ci forgectl` writes the same two files where they are missing, and the gate script is written executable either way. `melt doctor` takes the presence of `.forgectl.yaml` as forgectl mode. There it checks that the config parses and its `ci.command` names `scripts/ci-gates.sh`, that the script exists, is executable and runs each of the five commands, and that `.github/workflows` holds no file. The tool, hook and `next-prompt.md` checks are unchanged in both modes.
Alternatives: a backend-only template that also drops the web crate (out of scope, `melt-new-backend-only-and-adopt`); porting the e2e, coverage and pull-request process checks to forgectl (refused: forgectl has no pull requests, and the e2e and coverage workflows are placeholders today); a mode flag stored in a Melt file (refused: `.forgectl.yaml` already marks the mode, and a second marker could disagree with it).
Reason: a consumer that uses forgectl for CI and merge and forbids GitHub workflow files always failed doctor, and `melt new` had no way to opt out. The monorepo itself runs CI this way (`.forgectl.yaml` and `scripts/ci-gates.sh`).
Consequence: doctor in forgectl mode prints no GitHub reminder, because there is no ruleset to apply. Converting an existing app between modes is not supported.

## 2026-11-04: `melt new` writes a two-stage deploy spec, and `melt migrate` reads `MELT_DB_PASSWORD_FILE`

Choice: feature `melt-new-deploy-spec-scaffold`, decided from canon. `melt new` writes `deploy/database.yaml` (initdb and postgres), `deploy/deploy.yaml` (initdb, postgres, seed, server, worker) and `docs/deploy.md`. The full spec orders its workloads by `after` edges alone: postgres after initdb, seed after postgres, server after seed, worker after server. Two specs, because "Operator order for a new host" in `docs/design/deploy.md` deploys the database alone before `melt init-host`, and the server's secret files do not exist until `init-host` writes them. `init-host` stays a host command, a step of the guide. The seed job runs `melt migrate seed` from an image built from the `melt` binary with `db/` as its assets. `melt migrate` gains `MELT_DB_PASSWORD_FILE`, which wins over `MELT_DB_PASSWORD`, because the deploy spec refuses a password in `env` and canon names the `_FILE` form as the way a secret reaches a program. The deploy validator grammar is unchanged. "One host" means every address the spec names is 127.0.0.1, which the Limits of `deploy.md` state. The app images carry a 64-zero placeholder digest that the operator replaces with the digest `melt image build` prints. The Postgres image is the one `testpg` pins, and a test keeps them equal.
Alternatives: one spec for the first deploy (refused: its secret copy fails before `init-host` has written the role password); a seed subcommand in the app's server binary (refused: the scaffold crates are libraries, and `melt migrate seed` already applies the master seed); a new secret field in the validator for the seed password (refused: the `_FILE` convention already covers it).
Reason: `docs/design/deploy.md` ("The spec", "Ordering", "Operator order for a new host", "Limits") and the handoff of the feature.
Consequence: evidence is unit-level. The spec parses with the real validator and its order is derived by the real `Spec::order`. No `melt deploy` ran against a host. A worker credential is a file the app issues, and the guide says so.
