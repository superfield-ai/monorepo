# CCSD — Credential Daemon

CCSD is a proposed self-hosted credential system for developers, CI, and teams running potentially compromised tools or AI agents. It combines an encrypted store, an execution proxy, out-of-band leak monitoring, and multi-human approval.


**Status, 28 October 2026:** design, the local socket protocol, key operations, and a development-only runtime library. `ccsd` (in `ccsd-core`) serves version 1 CBOR frames on a Unix socket, checks each peer's kernel credentials against an allowed UID list, and answers `Ping`, `KeyCreate`, `KeyInspect`, `KeySign` and `KeyDelete` (ECDSA P-256, owner UID only, 64 keys per UID, held in memory only so a restart destroys them and identity is not CCSD-backed across a restart); `ccsd-protocol` and `ccsd-peercred` implement the framing and peer credentials, with tests in `ccsd/crates/core/tests/socket_protocol.rs` and `key_ops.rs`. `ccsd-core` also holds a library for typed policy, a hash-chained journal, a denial latch, signed audit, sessions, a software-sealed development vault, the provider mint contract and the static-key broker path, proven against in-process fixtures only (the matrix in `docs/architecture.md` lists each capability and its refusals). Since 27 October 2026 the protocol also defines control messages for policy, vault, session and proxy operations (`ccsd-protocol` message types 32 to 57) and the daemon serves them when a `Runtime` is attached with `Daemon::with_runtime`; the shipped `ccsd` binary attaches one when started with `--store` (configuration in `docs/architecture.md`, "The daemon's runtime configuration") and answers them `Unavailable` without it. Since 6 November 2026 types 58 to 60 store a named static secret, such as a database role password, and release it only to the peer its policy authorizes for that exact secret ([ADR 0012](docs/adr/0012-released-static-secrets.md)), because passwords always come from a credential manager. This is a non-deployable prototype (Hero Pass). There is no provider adapter, no approval, no hardened sealing, no supported deployment and no release. The documents below specify intended behavior and release gates; they are not evidence of security guarantees.

## Product and deployment

The first milestone is a Linux development workflow: import a sandbox credential, authorize a command, inject an expiring provider credential through a per-run proxy, record its use, and stop local use on expiry or revocation. Provider expiry and remote revocation remain provider-specific.

One eventual distribution can launch several processes: a privileged core, disposable execution and monitor guards, and narrowly trusted provider/identity services where required. The core has no network listener. An adapter handling provider authentication is a different trust boundary from a disposable guard.

Development mode requires no external storage, key service, or database server: a local file audit sink and software sealing backend suffice. The software seal keeps its KEK beside the vault and is for development only: the owner set the goal of retiring it (ADR 0005, 12 December 2026). A host that is not a development host keeps the KEK in `ccsd-seal-service`, which may run on the operator's control host behind an ssh-forwarded socket (profile `operator-seal-remote-ssh`, ADR 0022). Calling a cloud API still requires that provider. Hardened deployment adds operator-managed sealing, off-host immutable audit retention, and, for remote callers, workload identity infrastructure. Linux is the first isolation target; macOS is a later convenience target with explicitly weaker isolation.

## Documentation

| Document | Purpose |
|---|---|
| [Product requirements](docs/prd.md) | Users, scope, acceptance criteria, and delivery stages |
| [Architecture](docs/architecture.md) | Components, trust boundaries, data ownership, protocol, and invariants |
| [Security design](docs/DESIGN.md) | Threat model, controls, and residual risks |
| [Decision records](docs/adr/README.md) | Concrete proposed protocols and tradeoffs |
| [Harness-first testing design](docs/testing-design.md) | Application, CI, developer, shard, and isolated-agent acceptance scenarios |
| [Engineering plan](docs/plan.md) | Dependency order and evidence required to complete each milestone |
| [Validation and release policy](docs/CI.md) | Required checks and production release gates |
| [Review and disposition](docs/code-reviews/2026-09-18-200107-nemotron-3-ultra.md) | Original review and current status of every finding |
| [Adversarial design review](docs/code-reviews/2026-09-28-adversarial-design-review.md) | Cross-document findings and the disposition of each High finding |

The PRD owns product scope, the architecture owns component boundaries, and ADRs own detailed protocol decisions. Security design explains their consequences. Conflicting changes must update these documents together.

## Positioning

CCSD aims to provide one seamless credential-management product across applications, CI, developer operations and isolated agents. It includes its own vault and credential brokerage; iron-proxy, Bitwarden and other external credential-management products are not required. Protocol/provider adapters extend the same policy, audit and lifecycle model. Hermes is limited prior art for a subset of execution-proxy workflows, not the boundary of CCSD’s intended coverage.

CCSD focuses on the credential boundary around local tools and node workloads. It is not a general agent runtime or a fleet-wide secret distribution service. A delegated store, which serves named vaults of static secrets of another store under an expiring grant, is specified and not built ([specification](docs/specs/delegated-stores.md), [ADR 0042](docs/adr/0042-delegated-stores-with-expiring-grants.md)). Existing credential stores and execution frameworks inform the design; this repository does not yet offer a deployable alternative to them.

## Name and package names

The name comes from the Portuguese interjection “Cruz, credo, sai demônio!” The product is CCSD. Its Rust packages are `ccsd-*` and its daemon binary is `ccsd`. The earlier name `credd` was retired on 8 October 2026, along with the signature domain `credd-proof-of-possession-v1`. Examples in design documents describe future interfaces.

## License

The workspace package metadata declares `MIT OR Apache-2.0`, with the license texts at the repository root (`LICENSE-MIT`, `LICENSE-APACHE`, see `LICENSE.md`). Dependency notices for a release still need to be added before distribution; see the release gate in [CI.md](docs/CI.md).
