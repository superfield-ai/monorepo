# Workspace coherence and dependencies

Reviewed: /drive2/home/lucas/superfield/melt at commit 4494cc0 (62 commits, clean tree), 2026-09-29.
Method: read only. Cargo commands ran with `CARGO_TARGET_DIR` in the scratch directory and `--locked`, so nothing was written inside the repo.
Scratch output: /drive2/home/lucas/tmp/review/scratch/coherence/ (tree.txt, dups.txt, lock.txt, usage.txt, gate outputs).

## Gate results (item 10)

| Command | Exit | Output |
|---|---|---|
| `cargo fmt --check` | 0 | no diff |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | 0 | clean |
| `cargo run --locked -q -p melt-cli -- check` | 0 | `1372 rules / framework 253 / scaffold 7 / lint 11 / deviation 2 / n/a 250 / pending 849` |
| `cargo run --locked -q -p melt-cli -- check --strict` | 1 | `error: 849 rules are still pending` |
| `cargo run --locked -q -p melt-cli -- lint-tests .` | 0 | `lint-tests: no doubles` |
| `cargo check --locked --workspace` | 0 | builds `wham-core`, `wham-elements`, `ui-core` from `../wham`. `ui-wasm` is never compiled on the host. |
| `cargo audit --no-fetch` (already installed, 0.22.2) | 0 | 0 vulnerabilities. 1 warning: `ttf-parser 0.20.0` unmaintained (RUSTSEC-2026-0192), reached through wham `ui-wasm` -> `fontdue`. |
| `cargo tree --workspace` | 0 | 177 packages in Cargo.lock, 19 are workspace members, 5 come from wham by path |
| `cargo test` | not run | forbidden by the review rules |

`scripts/verify.sh` and `docs/dev-loop.md` agree on the full chain (fmt, clippy, ledger check, lint-tests, tests). They disagree on the `quick` mode. See coh-9.

## Dependency table (item 8): crate | locked version | pre-release? | used by | in deps.md?

No locked version carries a pre-release or release-candidate tag. The only version string with a suffix in Cargo.lock is `wasi 0.11.1+wasi-snapshot-preview1` (build metadata, transitive). The suspicion that sha2 0.11, hkdf 0.13, aes-gcm 0.11, and p256 0.14 are rc versions is not confirmed: the locked strings are plain releases.

| Crate | Locked | Pre-release? | Declared by (requirement) | In deps.md? |
|---|---|---|---|---|
| rustls | 0.23.45 | no | melt-pg (`0.23`, no default features, `ring`, `std`, `tls12`) | yes, melt-pg |
| p256 | 0.14.0 | no | melt-auth (`0.14.0`, `ecdsa`) | yes, melt-auth |
| argon2 | 0.5.3 | no | melt-auth (`0.5.3`, no default features, `alloc`) | yes, melt-auth |
| aes-gcm | 0.11.1 | no | melt-cred (`0.11.1`) | yes, melt-cred |
| hkdf | 0.13.0 | no | melt-cred, melt-cli (`0.13.0`) | melt-cred only. melt-cli not named |
| hmac | 0.13.0 | no | melt-pg (`0.13.0`) | yes, melt-pg |
| pbkdf2 | 0.13.0 | no | melt-pg (`0.13.0`) | yes, melt-pg |
| sha2 | 0.11.0 | no | melt-auth, melt-cli, melt-cred, melt-etl, melt-pg, melt-runbook, melt-worker (`0.11.0`) | melt-pg, melt-cred, melt-auth only. Four users not named |
| serde-saphyr | 1.3.0 | no | melt-runbook, melt-cli (`1.3.0`) | yes, both |
| blahaj | 0.6.0 | no | melt-cred (`0.6.0`) | yes, melt-cred |
| getrandom | 0.4.3 (direct) and 0.2.17 (transitive) | no | melt-auth, melt-cred, melt-telemetry (`0.4.3`) | yes, all three |
| zeroize | 1.9.0 | no | melt-auth, melt-cred, melt-cli (`1.9.0`) | melt-cred, melt-auth. melt-cli not named |
| base64 | 0.23.1 | no | melt-auth, melt-cred, melt-cli (`0.23.1`) | melt-cred, melt-auth. melt-cli not named |
| uuid | 1.26.1 | no | melt-auth, melt-data (`1.26.1`), melt-etl (`1`) | melt-auth, melt-data. melt-etl not named |
| glob | 0.3.4 | no | melt-runbook (`0.3.4`) | yes |
| tracing | 0.1.44 | no | melt-telemetry (`0.1`) | yes |
| tracing-subscriber | 0.3.23 | no | melt-telemetry (`0.3`, no default features, `registry`, `std`) | yes |
| serde | 1.0.229 | no | melt-runbook (`1.0.229`, `derive`) | yes, as "with serde" |
| serde_json | 1.0.151 | no | melt-auth, melt-cli, melt-data, melt-probe, melt-queue, melt-telemetry, melt-test, melt-worker (`1`), melt-runbook (`1.0.151`) | melt-data, melt-auth only. Seven users not named |
| ui-core (wham, path) | 0.1.0 | no | examples/wham-demo | yes |
| ui-wasm (wham, path, wasm32 only) | 0.1.0 | no | examples/wham-demo | yes |

Several versions of one crate locked at once (`cargo tree --workspace -d` plus Cargo.lock):

| Crate | Versions | Who pulls the old one |
|---|---|---|
| digest | 0.10.7, 0.11.3 | argon2 0.5.3 -> blake2 0.10.6 |
| block-buffer | 0.10.4, 0.12.1 | digest 0.10.7 |
| crypto-common | 0.1.7, 0.2.2 | digest 0.10.7 |
| cpufeatures | 0.2.17, 0.3.1 | argon2 0.5.3 |
| getrandom | 0.2.17, 0.4.3 | ring 0.17.14 (rustls), rand_core 0.6.4 (blahaj -> rand 0.8.8, argon2 -> password-hash 0.5.0) |
| rand_core | 0.6.4, 0.10.1 | blahaj -> rand 0.8.8, password-hash 0.5.0 |
| hashbrown | 0.14.5, 0.15.5 | fontdue 0.8.0 (wham ui-wasm). 0.15.5 comes from blahaj |
| syn | 2.0.119, 3.0.6 | proc-macro build dependencies |

## Findings

```
ID: coh-1
File: README.md:5
Severity: high
Kind: coherence
Problem: The README status line describes the repo as it was at the first milestone and is wrong on every count.
Evidence: README.md:5 says "M1 started ... 1122 still pending. Other crates are empty shells." `melt check` prints "pending 849", 12 crates hold 38,003 lines of Rust, and docs/engineering-plan.md section 10 records M1 to M12 slices. docs/dev-loop.md:14 requires "Update the README status line" every iteration.
Suggested fix: Rewrite the status line from `melt check` output and the three real stubs (melt-flow, melt-http, melt-ui), or have `melt check` fail when the README count differs from the ledger.
```

```
ID: coh-2
File: examples/wham-demo/Cargo.toml:16
Severity: high
Kind: correctness
Problem: A fresh clone of melt alone cannot run any cargo command, because a workspace member has a path dependency outside the repository.
Evidence: examples/wham-demo/Cargo.toml:16 `ui-core = { path = "../../../wham/crates/ui-core" }` and :20 for ui-wasm. Cargo.toml:2 `members = ["crates/*", "examples/*"]`. A copy of melt without its sibling gives: "error: failed to load manifest for workspace member .../examples/wham-demo ... failed to read .../wham/crates/ui-core/Cargo.toml ... No such file or directory", exit 101, for `cargo metadata`. Cargo.toml:9 names the repository as github.com/superfield-ai/melt. The demo source (examples/wham-demo/src/main.rs:1-2) is `fn main() {}` and uses nothing from wham.
Suggested fix: Take examples/wham-demo out of the workspace members (or drop the wham dependencies) until the adapter exists, then depend on wham by git revision.
```

```
ID: coh-3
File: docs/architecture.md:15
Severity: medium
Kind: coherence
Problem: The docs state both that no sibling repo is linked and that wham is linked.
Evidence: docs/architecture.md:15 "Sibling repos are read, not linked." README.md:9 "read as patterns and rewritten here, never linked". docs/dev-loop.md:37 lists wham among repos to "Read them as patterns." Against that: docs/engineering-plan.md:92 "wham is imported, not rewritten. It is the only sibling melt links." and docs/architecture.md:62 "melt imports it". Cargo.lock locks ui-core, ui-wasm, wham-core, wham-elements.
Suggested fix: State the wham exception in architecture.md:15, README.md:9, and dev-loop.md:37.
```

```
ID: coh-4
File: docs/architecture.md:34-50
Severity: high
Kind: coherence
Problem: The crate list and the Cargo descriptions present unbuilt features as present, including three crates that contain no code.
Evidence (each checked by grep over the crate's src):
- melt-http (3 lines, "Scaffold only"): architecture.md:39 "HTTP/1.1 server and client, middleware, health endpoints, SSE".
- melt-ui (4 lines): architecture.md:45 "server-driven UI, HTML renderer, UX governance gates"; :55 "HTML renderer, in melt-ui"; :66 "melt-ui serves wham's host page and wasm file"; :58 "Both renderers emit client-tier spans". docs/deps.md:35 "melt-ui itself is standard library only".
- melt-flow (3 lines): architecture.md:48 "graph runner speaking the flowd wire protocol"; :71 "graphs run through melt-flow and driven by workctl".
- examples/wham-demo (2 lines): architecture.md:64-65 "The demo uses ui-core on the host", "The demo holds the adapter"; :72 "A Chromium probe drives it".
- examples/agent-graph (2 lines): architecture.md:71.
- melt-cli: architecture.md:49 lists `migrate`, `deploy`, `conformance`; crates/melt-cli/Cargo.toml:3 lists `conformance`. crates/melt-cli/src/main.rs:49-194 has no such commands. engineering-plan.md:71 also lists `melt runbook preview` and `run`; main.rs:200 usage has neither.
- melt-runtime: Cargo.toml:3 and architecture.md:46 "OCI launcher ... distroless image assembly". src has only testpg and testmail, which call the docker CLI.
- melt-telemetry: Cargo.toml:3 "OTLP receiver, on-disk store, cross-tier trace query". The code is a Postgres exporter; lib.rs:9 says the trace query is not built.
- melt-cred: Cargo.toml:3 "with leases and audit"; architecture.md:37 "leases ... local socket. Imports Vault and Bitwarden exports". lib.rs:6 "Not built yet: leases, revocation, audit log, the local socket, Vault and Bitwarden import."
- melt-auth: Cargo.toml:3 "Passkeys"; architecture.md:38 "passkeys ... cookies". lib.rs:11 "Not built yet: passkeys and cookies."
- melt-data: Cargo.toml:3 "journal"; architecture.md:36 "journal, pseudonyms, differential privacy, retention". No match for journal, pseudonym, laplace, or retention in crates/melt-data/src.
- melt-pg: engineering-plan.md:56 "COPY for bulk". No CopyIn or CopyData handling in crates/melt-pg/src.
- melt-probe: Cargo.toml:3 "External probe executables ... Chromium journey". No binary and no transport exist.
Suggested fix: Add a status column (built, partial, stub) to the crate list and bring each Cargo description in line with the crate's own lib.rs "Built so far" text.
```

```
ID: coh-5
File: docs/blueprint/conformance.yaml:4
Severity: medium
Kind: coherence
Problem: The gate that the docs say fails on pending rules passes with 849 pending rules.
Evidence: conformance.yaml:4 "`melt check` fails on pending once M0 closes." engineering-plan.md:110 says the same. README.md:5 "M0 done". scripts/verify.sh:15 runs `melt-cli -- check` without `--strict`, which exits 0 with "pending 849". `check --strict` exits 1.
Suggested fix: Change the three statements to say that only `--strict` fails on pending, until M11.
```

```
ID: coh-6
File: docs/engineering-plan.md:49
Severity: medium
Kind: coherence
Problem: The plan says every crate has a design doc, and only one exists.
Evidence: engineering-plan.md:49 "Each crate has a docs/design/<name>.md". docs/dev-loop.md:9 "Write the design note first if the crate has none". docs/plan.md "The design doc is the product." `ls docs/design` shows only runbooks.md. The docs reference cred.md, flow.md, queue.md, runtime.md, telemetry.md, ui.md, none of which exist.
Suggested fix: Write the missing design notes for the 12 built crates, or change the rule and remove the dead references.
```

```
ID: coh-7
File: docs/blueprint/triage.md:32-35
Severity: low
Kind: coherence
Problem: The triage file lists four finished slices as still to do, and its counts are stale.
Evidence: triage.md:32-35 lists "CronJobs in melt manifests emit", "Unused-dependency detection", "melt prune report as a command", "M-of-N support recovery in melt-auth". engineering-plan.md section 10 records all four as built (M9 part five, M0 part three, M9 part six, M4 part eight), and crates/melt-auth/src/support_recovery.rs and crates/melt-cli/src/prune_cmd.rs exist. triage.md:15 says ARCH done 6; the ledger has 7. triage.md says AUTH 29 done, 43 pending; the ledger has 31 and 41. docs/blockers.md:25 repeats "TLS, IDLE, CronJobs, lints" as leftovers.
Suggested fix: Generate the triage table from `melt check` and delete the four finished slices.
```

```
ID: coh-8
File: docs/engineering-plan.md:277
Severity: medium
Kind: coherence
Problem: The plan chose four flag states and the code has three.
Evidence: engineering-plan.md:277 "Four states: enabled, deprecated_notice, disabled, archived." crates/melt-data/src/flags.rs:25 `CHECK (state IN ('enabled', 'disabled', 'archived'))`. No `deprecated_notice` exists in crates/melt-data/src.
Suggested fix: Add the state, or change the plan row and record the choice in docs/decisions.md.
```

```
ID: coh-9
File: scripts/verify.sh:4
Severity: medium
Kind: coherence
Problem: The quick mode contradicts the dev loop and skips more than its comment says.
Evidence: docs/dev-loop.md:12 "There is no skip switch." scripts/verify.sh:4 and :18-20 offer `quick`, which runs `cargo test --workspace --lib`. melt-cli has only a `[[bin]]` target (crates/melt-cli/Cargo.toml:9-11), so `--lib` runs none of its unit tests, including the ones that need no Docker (ledger.rs, arch.rs, manifests.rs, doctor.rs, new.rs). verify.sh also runs cargo without `--locked` and never runs `cargo audit`.
Suggested fix: Remove `quick`, or make it `--lib --bins` with a Docker-free filter, and document it in dev-loop.md.
```

```
ID: coh-10
File: crates/melt-core/src/error.rs:4
Severity: medium
Kind: coherence
Problem: There is no error convention: the shared error type is used by no crate.
Evidence: error.rs:4 "The error type every melt crate converts into at its public boundary." `grep -rn 'melt_core::(Error|Result)' crates` finds nothing outside melt-core. The same is true of `Service`, `Lifecycle`, `State`, `Capability`, and `ActorType`. Per-crate table:

| Crate | Own error types | Uses melt_core::Error | `Result<_, String>` in src |
|---|---|---|---|
| melt-core | ConfigError, Error | n/a | 0 |
| melt-pg | PgError, PoolSetError, ScramError, TlsError | 0 | 0 |
| melt-cred | AssemblyError, KeyFileError, KmsError, ShamirError | 0 | 2 |
| melt-data | AuditError, DataError, FlagError, InitError, MigrateError, SchemaError | 0 | 2 |
| melt-auth | AgentError, AuthError, FlowError, MnemonicError, RecoveryError, TokenError, TwinError | 0 | 3 |
| melt-queue | QueueError | 0 | 0 |
| melt-worker | ApiError, SpawnError | 0 | 0 |
| melt-etl | EtlError, SourceError (ImapError private) | 0 | 3 |
| melt-telemetry | none (returns PgError) | 0 | 0 |
| melt-probe | none | 0 | 4 |
| melt-test | none (Problem struct) | 0 | 7 |
| melt-runbook | DependsError, ParseError, SplitError, StoreError | 0 | 9 |
| melt-runtime | StartError | 0 | 8 |
| melt-cli | InitHostError, ParseError | 0 | 17 |
| melt-flow, melt-http, melt-ui | none | 0 | 0 |

35 public error types exist. Six of them have no `impl std::error::Error` (grep for `impl std::error::Error for` and `impl Error for`): PoolSetError (melt-pg pool.rs:148), ScramError (melt-pg scram.rs:11), SchemaError (melt-data jsonschema.rs:30), SplitError (melt-runbook cmd.rs:8), ApiError (melt-worker worker.rs:32), ParseError (melt-cli ledger.rs:54).
Suggested fix: Pick one rule (each crate owns a typed error plus `From<X> for melt_core::Error`, no `String` errors in library crates) and correct the comment at error.rs:4 until it holds.
```

```
ID: coh-11
File: crates/melt-probe/Cargo.toml:10
Severity: medium
Kind: coherence
Problem: The external probe crate and the test-lint crate link the Postgres client and TLS through melt-telemetry.
Evidence: `cargo tree -p melt-probe -e normal` shows melt-probe -> melt-telemetry -> melt-pg -> rustls -> ring. melt-test has the same edge (crates/melt-test/Cargo.toml:10), and it uses only `melt_telemetry::scrub::scrub_value` (fixtures.rs:9). engineering-plan.md:41 says "Probes stay external and write to the same schema over the API." melt-probe uses only `bridge::RowSink`, `model`, and `trace` (run.rs:4-6), none of which need a database.
Suggested fix: Split the model, scrub, and trace modules of melt-telemetry from the Postgres store, by a feature or a small crate, so probe and test depend on no database.
```

```
ID: coh-12
File: crates/melt-runbook/Cargo.toml:12
Severity: low
Kind: coherence
Problem: The runbook crate depends on the worker crate only to borrow its process spawner.
Evidence: crates/melt-runbook/src/engine.rs:16 `use melt_worker::spawn::{self, Limits};` is the only use. crates/melt-cli/src/runbook_run.rs:9 imports `melt_worker::spawn::Limits` for the same reason. architecture.md:41 describes melt-worker as the "API-only worker loop". The claim "melt-worker has no database dependency" holds for the normal build: `cargo tree -p melt-worker -e normal` shows melt-core, serde_json, sha2 only. Its dev-dependencies do include melt-pg, melt-data, melt-queue, and melt-cred (crates/melt-worker/Cargo.toml:15-20).
Suggested fix: Move `spawn` to melt-core or a small melt-spawn crate that both depend on.
```

```
ID: coh-13
File: docs/architecture.md:9
Severity: medium
Kind: coherence
Problem: Principle 5 says every tier emits the same telemetry, and no crate except melt-telemetry itself emits any.
Evidence: architecture.md:9 "Infra, app, client, and probes emit the same OpenTelemetry shape into one store." docs/plan.md M3 "the thin client layer every melt crate uses to emit" and M4 "one span per task". `grep -rln 'tracing::' crates` finds files only in melt-telemetry. Only melt-probe and melt-test depend on melt-telemetry. melt-pg, melt-queue, melt-worker, melt-auth, melt-etl, and melt-runbook create no span.
Suggested fix: Record this as not built in section 10 of the plan, then add `tracing` spans to the queue, worker, and pg paths.
```

```
ID: coh-14
File: docs/blueprint/conformance.yaml (253 framework entries)
Severity: medium
Kind: coherence
Problem: The ledger defines `framework` as "with a named test", and almost no entry names one.
Evidence: engineering-plan.md:22 "`framework` | a melt crate provides it, with a named test". Of 253 framework entries, 13 cite a test file, 0 cite a test function, 184 say only "tested" or similar, and 70 do not mention a test at all (for example AUTH-P-004 "TokenKind has four distinct classes...", OBS-P-002 "telemetry lives in the app Postgres episodes schema"). `melt check` cannot verify evidence it cannot parse.
Sample of 32 entries checked against the code. 29 match: ARCH-C-005, ARCH-C-017, ARCH-C-018 (gate passes), TEST-C-018 (lint.rs:12 list is exactly the five words), TEST-C-025, DATA-C-012 and DATA-C-034 (pii_adversarial.rs has exactly 20 tests), DATA-C-009, DATA-D-010, DATA-P-008 (tests/audit.rs:95,198,250), DATA-C-022 (tests/init.rs:105), DATA-X-010 (schema.rs:63-79), DATA-X-007 (kms.rs:305), DATA-P-007 (kms.rs:30,158,428), TEST-C-004 and TEST-P-003 (containers_only.rs:34,84,105), WORKER-C-002 and IMPL-WORKER-RS-011 (config.rs:131), WORKER-C-005 (tests/authenticator.rs:274, 16 threads), WORKER-C-013 (tests/authenticator.rs:247), WORKER-C-008 (tests/worker.rs:285), IMPL-TQ-RS-003 (tests/worker.rs:317), IMPL-TQ-RS-008 (tests/worker.rs:403), IMAP-C-010 (tests/imap_fake.rs:357), OBS-C-002 (store.rs:45), OBS-C-005 (tests/episodes.rs:309), OBS-T-007 (store.rs:208), PRUNE-C-004 (flags.rs:33), PRUNE-C-006 (flags.rs:45-47), DEPLOY-C-045 (catalog.rs:88,136), TQ-D-005 (lib.rs:54), ENV-D-003 (testpg.rs:95), PROCESS-C-020 (doctor.rs:180).
3 do not match: see coh-15, coh-16, and the caveat on IMPL-TQ-RS-010 in coh-12 (the guard reads only `[dependencies]`, already reported as worker-11).
All 1372 ids and hashes in the ledger match ../blueprint/rules/graph.yaml at 2bca19f, with no duplicate ids.
Suggested fix: Add a `test:` field holding `crate::path::test_name` to each framework entry and have `melt check` fail when the named test does not exist.
```

```
ID: coh-15
File: docs/blueprint/conformance.yaml:216
Severity: medium
Kind: coherence
Problem: DEPLOY-C-003 is marked satisfied with evidence that names a command that does not exist.
Evidence: conformance.yaml:216 note "...manifest level, and the live cluster is checked again by deploy". crates/melt-cli/src/main.rs has no `deploy` command (usage at :200). engineering-plan.md section 10 (M9 part four) says "Not built: ... the deploy step that checks a live cluster."
Suggested fix: Reword the note to "manifest level only" or set the entry back to pending.
```

```
ID: coh-16
File: docs/blueprint/conformance.yaml:1107
Severity: low
Kind: coherence
Problem: TQ-D-002 lists six queue states and the table allows seven.
Evidence: conformance.yaml:1107 "status machine pending, claimed, running, submitting, completed, dead". crates/melt-queue/src/lib.rs:34 `CHECK (status IN ('pending', 'claimed', 'running', 'submitting', 'completed', 'failed', 'dead'))`. No code path sets `'failed'`: line 34 is its only occurrence in crates/melt-queue/src.
Suggested fix: Drop `'failed'` from the CHECK, or document it in the note.
```

```
ID: dep-1
File: docs/deps.md:3
Severity: medium
Kind: coherence
Problem: The budget rule says every crate in Cargo.lock has a line, and 116 of 150 distinct third-party package names have none.
Evidence: deps.md:3 "Every crate in `Cargo.lock` needs one line here." docs/plan.md rule 3 says the same. docs/decisions.md:229 says "Only direct dependencies are required to have a line". Cargo.lock has 177 packages, 19 of them workspace members. Packages with no mention in deps.md include: aead, aes, blake2, cipher, ctr, der, digest, elliptic-curve, ff, ghash, group, password-hash, pkcs8, polyval, primeorder, rfc6979, sec1, signature, spki, subtle, rustls-webpki, rustls-pki-types, untrusted, rand_core, rand_chacha, granit-parser, serde_core, serde_derive, syn, quote, proc-macro2, zmij, tracing-core, sharded-slab, and from wham: wham-core, wham-elements, fontdue, ttf-parser, serde-wasm-bindgen. The full list is in the scratch directory.
Suggested fix: Change deps.md:3 and plan.md rule 3 to "every direct dependency", and add the five wham packages to the wham table.
```

```
ID: dep-2
File: docs/deps.md:33
Severity: low
Kind: coherence
Problem: deps.md names packages that are not in Cargo.lock or names the wrong source for them.
Evidence: deps.md:33 "`serde_json` (with `serde`, `itoa`, `ryu`, `memchr`)": `ryu` is not in Cargo.lock (serde_json 1.0.151 pulls `zmij`). deps.md:44 "`thiserror`, `once_cell` | via wham": `cargo tree -i once_cell` shows it comes from rustls and tracing-core; in wham it is only a dev-dependency of ui-core. deps.md:12 lists `ecdsa` as a named exception; it is locked only as a transitive of p256.
Suggested fix: Replace `ryu` with `zmij` and move `once_cell` to the rustls and tracing lines.
```

```
ID: dep-3
File: docs/deps.md:26-34
Severity: medium
Kind: coherence
Problem: The "Used by" column omits 16 real crate-to-dependency edges, and the gate cannot see that.
Evidence: Declared in Cargo.toml but not listed for that crate in deps.md: melt-cli (base64, hkdf, sha2, zeroize, serde_json), melt-etl (sha2, uuid), melt-runbook (sha2, serde_json), melt-worker (sha2, serde_json), melt-probe (serde_json), melt-queue (serde_json), melt-telemetry (serde_json), melt-test (serde_json), plus serde direct in melt-runbook. deps.md:51 "Name the crate and the melt crate that uses it." `melt check` passes because it matches the dependency name anywhere in the file (the matching weakness is prior finding cli-20).
Suggested fix: Make the lint match the pair (dependency, using crate) and fill in the missing users.
```

```
ID: dep-4
File: docs/deps.md:55-61
Severity: low
Kind: coherence
Problem: Seven dependency rows sit after the "Rules for adding a line" section with no table header, so they render as plain text.
Evidence: deps.md:49-53 is the rules list. deps.md:55-61 are rows for tracing, getrandom, argon2, serde-saphyr, glob, blahaj, and rustls, with no `| Crate | Used by | Reason |` header above them.
Suggested fix: Move the seven rows into the table under "Current dependencies".
```

```
ID: dep-5
File: docs/deps.md:20
Severity: medium
Kind: coherence
Problem: The docs say zeroize and base64url are written in melt, and both are bought.
Evidence: deps.md:20 "written in melt, not imported: zeroize-on-drop, base64url, ... Laplace noise". engineering-plan.md:45 "`zeroize`, base64url ... are small and are written in melt." Against that: deps.md:29 "`zeroize`, `getrandom`, and `base64` are small, mature, and ubiquitous, so they are bought", and Cargo.lock has zeroize 1.9.0 and base64 0.23.1. Laplace noise does not exist in the code. The named exception list (deps.md:10-16, engineering-plan.md:45 "Nothing else in that area") omits blahaj, getrandom, zeroize, and ring.
Suggested fix: Rewrite deps.md:20 and engineering-plan.md:45 to match the bought list.
```

```
ID: dep-6
File: crates/melt-pg/src/base64.rs:1
Severity: low
Kind: correctness
Problem: melt-pg keeps a hand-written base64 while three other crates buy the base64 crate, and the hand-written decoder is looser.
Evidence: base64.rs:1 "Not cryptography, so it is written here." melt-auth, melt-cred, and melt-cli declare `base64 = "0.23.1"` and use `URL_SAFE_NO_PAD`. melt-pg uses the standard padded alphabet (scram.rs:69,100,110; conn.rs:124), so the copies are not interchangeable. base64.rs:42-57 discards the unused low bits of the last symbol without checking that they are zero, so `QR==` and `QQ==` decode to the same byte. The base64 crate refuses that input by default. The only callers decode SCRAM server messages.
Suggested fix: Use `base64::engine::general_purpose::STANDARD` in melt-pg and delete base64.rs.
```

```
ID: dep-7
File: crates/melt-runbook/Cargo.toml:15
Severity: low
Kind: coherence
Problem: The same dependency is declared with different requirements across crates, and there is no `[workspace.dependencies]` table.
Evidence: serde_json is `"1"` in eight crates and `"1.0.151"` in melt-runbook. uuid is `"1.26.1"` in melt-auth and melt-data and `"1"` in melt-etl (crates/melt-etl/Cargo.toml:14). rustls `"0.23"`, tracing `"0.1"`, and tracing-subscriber `"0.3"` are loose while every other third-party requirement is a full x.y.z. Path dependencies carry `version = "0.1.0"` in melt-cred (Cargo.toml:14) and melt-runbook (Cargo.toml:11-12) and no version in the other eleven crates. Cargo.toml has no `[workspace.dependencies]`. docs/decisions.md:229 notes that the manifest lint "does not resolve `workspace = true` inheritance", so moving to a workspace table needs a lint change first.
Suggested fix: Teach the arch lint to read `workspace = true`, then move every third-party requirement to `[workspace.dependencies]`.
```

```
ID: dep-8
File: crates/melt-auth/Cargo.toml:10
Severity: low
Kind: coherence
Problem: Two generations of the RustCrypto stack and two generations of rand and getrandom are locked together.
Evidence: argon2 0.5.3 pulls digest 0.10.7, blake2 0.10.6, block-buffer 0.10.4, crypto-common 0.1.7, cpufeatures 0.2.17, and password-hash 0.5.0, while sha2 0.11.0, hmac 0.13.0, and p256 0.14.0 use digest 0.11.3. blahaj 0.6.0 pulls rand 0.8.8 and getrandom 0.2.17 while melt uses getrandom 0.4.3 directly. See the table above.
Suggested fix: Move argon2 to a release built on digest 0.11 when one exists, and record the duplicate set in deps.md until then.
```

```
ID: dep-9
File: examples/wham-demo/Cargo.toml:20
Severity: low
Kind: coherence
Problem: The only advisory in the lockfile arrives through an unused wham dependency that the gate never compiles.
Evidence: `cargo audit --no-fetch`: "ttf-parser 0.20.0 ... unmaintained ... RUSTSEC-2026-0192". `cargo tree -i ttf-parser --target all`: ttf-parser -> fontdue 0.8.0 -> ui-wasm -> melt-example-wham-demo. ui-wasm is a `cfg(target_arch = "wasm32")` dependency and scripts/verify.sh never builds for wasm32, so the comment at examples/wham-demo/Cargo.toml:11 "the build proves they resolve" holds for resolution only. wham has its own Cargo.lock (1286 lines), which melt's lock does not follow.
Suggested fix: Drop ui-wasm from the demo until the adapter exists (see coh-2).
```

```
ID: dep-10
File: crates/melt-auth/src/agents.rs:114
Severity: low
Kind: coherence
Problem: Small helpers are copied across crates with no shared home, so a fix in one copy will not reach the others.
Evidence:
- Clock: nine identical copies of `SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)`: melt-auth agents.rs:114, twins.rs:76, recovery_flow.rs:137, support_recovery.rs:83, authenticator.rs:225; melt-data flags.rs:130; melt-runbook engine.rs:107; melt-cli main.rs:95 and :141. All return 0 on a clock error, which reads as 1970 to every expiry check.
- Hex encoding: eleven inline copies of `format!("{b:02x}")` (melt-worker worker.rs:173 `hash_hex`, melt-etl runner.rs:182, melt-runbook depends.rs:97, melt-cred shamir.rs:65 and :107, keyfile.rs:113, melt-cli init_host.rs:165 and :406, melt-auth mnemonic.rs:123, melt-telemetry trace.rs:36, melt-runtime testpg.rs:64). melt-runbook depends on melt-worker and still does not call `hash_hex`.
- URL redaction: `safe_url` in melt-probe run.rs:39 and melt-test fixtures.rs:58 are the same code. Both carry the defect already reported as telemetry-9.
- Constant-time compare: hand-written in melt-pg scram.rs:112-116 while `subtle 2.6.1` is already in Cargo.lock.
No behavior difference was found between the copies, except base64 (dep-6).
Suggested fix: Put `now_secs`, `hex`, and `safe_url` in melt-core and call them from every crate.
```

```
ID: coh-17
File: /drive2/home/lucas/superfield/wham/crates/wham-elements/src/form.rs:180
Severity: medium
Kind: coherence
Problem: wham's form model cannot express most of the melt UI model that the adapter is meant to map.
Evidence: docs/plan.md M7 "A UI model in Rust: page, form, field, table, action. Built on the server per request." wham `FieldType` (form.rs:180-192) has Text, Number, Checkbox, Select, Group only. `A11yRole` (wham-elements/src/accessibility.rs:13) has Form, Group, Label, TextBox, CheckBox, RadioButton, Button, ComboBox, with no table, link, or heading. `FormApp::schema` (ui-core/src/app.rs:30) is "Called once to define the form schema", so a schema that changes per request needs a rebuilt app. What helps: `FormSchema`, `FieldSchema`, and `FieldType` derive `Serialize` and `Deserialize` (form.rs:179,195,232), and ui-core has no browser dependency. The paths `../wham/crates/ui-core` and `ui-wasm` exist, and wham's cdp-runner has three dependencies as architecture.md:67 says. melt-ui has no model yet, so the adapter has nothing to adapt from.
Suggested fix: Write docs/design/ui.md first and list there which melt UI shapes fall back to the HTML renderer.
```

```
ID: coh-18
File: docs/engineering-plan.md:96-101
Severity: low
Kind: coherence
Problem: Milestone exit criteria depend on examples that do not exist.
Evidence: engineering-plan.md:98 `examples/enterprise-app` and :101 `examples/imap-etl`. Exit lines at :120, :159, :184-185, and :199 say rules "pass in examples/enterprise-app". `ls examples` shows agent-graph and wham-demo only. docs/dev-loop.md:43 stops the loop at "M0 to M11" while the plan has M12.
Suggested fix: Mark the two examples as not started and restate dev-loop.md:43 as M0 to M12.
```

## Prior review reliability

Both prior reviews were read. None of their findings is repeated above.

The full review's line numbers are wrong for a subset of files. Of 130 distinct `file:line` citations, 18 point past the end of the file. The described code does exist in each case, at a different line. The error is an offset equal to the length of another file, which suggests the reviewer read files joined together:

| Citation | File length | Where the code really is | Offset |
|---|---|---|---|
| keyfile.rs:564, :568 (symlink and mode check) | 246 | keyfile.rs:94, :98 | +470, the length of kms.rs |
| conn.rs:434 (TcpStream::connect) | 514 | conn.rs:171 | +263, the length of proto.rs |
| conn.rs:641 (wait_notification) | 514 | conn.rs:378 | +263 |
| conn.rs:602 (batch_execute) | 514 | conn.rs:340 | +262 |
| pool.rs:599 (return of a connection) | 240 | pool.rs:134 | +465 |
| depends.rs:524 (root.display in glob) | 233 | depends.rs:47 | +477 |
| validate.rs:616 (ordering check) | 488 | validate.rs:444 | +172 |
| containers_only.rs:511 ("forbid" skip) | 128 | containers_only.rs:68 | +443 |
| new.rs:611 (architecture.md) | 240 | new.rs:164 | +447 |
| main.rs:255 (MELT_OPERATOR_SCOPES) | 241 | main.rs:226 | +29 |
| main.rs:110 ("no doubles") | 241 | main.rs:87 | +23 |
| store.rs:364 (runbook record path) | 209 | store.rs:109-137 | about +230 |
| tests/tls.rs:396 | 176 | tests/tls.rs:66 | +330 |
| testpg.rs:26 (`let _ = sweep_orphans`) | 243 | tests/testpg.rs:27, a different file | n/a |

Citations that are exact: scrub.rs:135, trace.rs:67-72, spawn.rs:74 and :141, imap.rs:25, :153, and :350, engine.rs:176, kms.rs:158, registry.rs:196, lint.rs:12, run.rs:39, fixtures.rs:58, ratelimit.rs:279 (function starts at 278).

Conclusion: the substance of every sampled finding could be located, so the findings are usable. The line numbers are not, for melt-cred keyfile, melt-pg conn and pool, melt-runbook depends, validate, and store, melt-cli main and new, and the melt-runtime and melt-pg test files. Anyone acting on those findings should search by the quoted code, not by line. The review also says "Not found: defects in examples/* or scripts/verify.sh", which missed coh-2 and coh-9. The sampled review's citations that were checked (ratelimit.rs:81, :97, spawn.rs:82, queue lib.rs:32) are in range.
