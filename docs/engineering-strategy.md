# Superfield strategy: Platform as first customer of the suite

**Status:** direction of record, 30 September 2026, updated 2 October 2026. This file lives in `monorepo/docs` because every Superfield product is moving into this repository (owner decision, 22 October 2026). `ctl` moved in on 22 October 2026, at `ctl/` ("The ctl import" in section 3). `blueprint` follows through the `blueprint-import` group. Read it before planning work in any Superfield product. The Platform-level product documents remain under `platform/docs` after import.

## 1. The one idea

Superfield sells infrastructure tools that sit at different levels of the enterprise application stack. Platform (`app.superfield.co`) is the hosted service where a developer's agent uses any of those tools without operating them. Platform is also the first real customer of the suite:

- Platform is built **on** Melt, the Superfield application reference implementation.
- Platform is built **with** `forgectl`, `workctl`, and `flowd` as its development harness.
- Platform **offers** Blueprint audits, FastEnv tasks, `flowd` CI, CCSD credentials, Melt hosting, and generated Chord/Vamp surfaces as products.

We do this because the loop improves the tools, not because the tools are the best choice today. Every Platform milestone is an acceptance test for the suite. Every failure inside the loop is a product finding filed in the owning repository.

## 2. What is actually true today

Evidence gathered on 30 September 2026 from the local repositories. Plan against this, not against the READMEs.

Updated 18 October 2026. The table is the 30 September baseline. What changed since, from the plan:

- `melt-http` and `melt-quic` are built (`melt-http-hyper`, `melt-quic`). Platform runs on them (`platform-on-melt`, 1 October 2026). Stage 1 exited.
- CCSD has code: M0 and M1 shipped on 8 October 2026. Stage 2 exited on 9 October 2026.
- `anomaly` is its own crate (the `anomaly` group, complete on 2 October 2026).
- Stage 3 has 19 of 21 features merged, including `melt-oci-launcher` and `melt-manifests-deploy`. `platform-hosted-ingress-acceptance`, the release barrier, is open.
- `ctl` is used from `PATH` and never pinned (owner decision 14 October 2026).
- The plan worked on CI first from 17 October 2026. The owner replaced that pick order on 20 October 2026 (section 5).

| Product                                     | Real today                                                                                                                                                                                                                                                                                                                                                                                                                                        | Not real yet                                                                                                                                                                                                                                                                                                         |
| ------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `platform`                                  | M0 local Git forge on `melt-http`, with its Git worker reached over `melt-quic` and a registry on `melt-pg`; round trip covered by `tests/git_roundtrip.sh`; static agent discovery document; contracts for onboarding, billing, UI                                                                                                                                                                                                               | Everything hosted. Work is tracked in the monorepo forgectl plan.                                                                                                                                                                                                                                                    |
| `melt`                                      | Postgres client, data registry, credentials core, ES256 auth core, queue, worker, telemetry to Postgres, probe core, ETL, runbooks, CLI with `new`, `check`, `doctor`, `runbook`                                                                                                                                                                                                                                                                  | `melt-http`, `melt-ui`, `melt-flow` are empty. No middleware, cookies, passkeys, OCI launcher, `deploy`, or `migrate`. Around 150 open code-review findings, remediation branch 26 commits ahead of main. Owner decision pending on hand-written HTTP versus `hyper`, and threads versus tokio (`docs/blockers.md`). |
| `ctl`                                       | Code at `ctl/` in this repository since 22 October 2026. `forgectl` is heavily built and dogfooded on ctl itself, with around 190 archived features. `workctl run` is real code. `flowd` v1 daemon serves a unix socket.                                                                                                                                                                                                                          | `flowd` v2 gRPC handlers return canned output. `workctl` has never taken a feature from claim to merge unattended. No vendor failover, no durable parking, no status view. Separate-uid install is aspirational, so local evidence is advisory, not gate grade. Three open durability bugs in `ctl.plan`.            |
| `fastenv`                                   | Two copies. The canonical one is `monorepo/crates/fastenv`, about 21k lines, last commit 6 July 2026. The standalone `superfield-ai/fastenv` repo stopped in June 2026 and is stale. Firecracker per project, `crun` or `youki` per task, copy-on-write workspaces, a deployment tier marked implemented. `docs/migration-note.md` is the source of truth and says the Rust version is canonical.                                                 | Phase 6 cutover remains. eBPF guest program is a placeholder. Open decisions OD-1 to OD-4 on VM keying, workspace transfer, warm reuse, and cache seeding. Seven open questions in the object-capability access design.                                                                                              |
| `ccsd`                                      | Design, ADRs, protocol spec (unix socket, CBOR frames, peer credentials)                                                                                                                                                                                                                                                                                                                                                                          | No code. Milestones M0 to M6 not started. Seven high findings in the adversarial design review. `ccsd` is the stale predecessor.                                                                                                                                                                                     |
| `blueprint` (remote `superfield-blueprint`) | 879 blueprint rules and 493 implementation rules, validator, graph, deterministic export                                                                                                                                                                                                                                                                                                                                                          | No dataset, benchmark, runtime, or model.                                                                                                                                                                                                                                                                            |
| `wham`                                      | Working canvas forms library with a test harness                                                                                                                                                                                                                                                                                                                                                                                                  | iOS textarea, IME cost, and label-hash widget ID collisions are ship stoppers in `critique.md`.                                                                                                                                                                                                                      |
| `studio` (Chord, Vamp)                      | On GitHub as `superfield-ai/studio`, not cloned under `~/superfield`. `chord/runtime-v1.pin.json` pins `runtimeVersion` 1 and `registryVersion` 1. `chord-server-rs` is about 2k lines on Axum and tungstenite. It serves sessions and frames. CI runs its pin check and four verdict vectors. Vamp has four gates: schema valid, bindings resolved, vocabulary known, console clean, then journeys and a ranking judge. Last commit 5 July 2026. | No Rust client. Conformance covers verdicts only, not accessibility, capability intent, or propagation. Docs still name Lit in places. Open product questions on promotion policy and who governs the capability registry.                                                                                           |
| `anomaly`                                   | Nothing as its own product yet. Decided 2 October 2026: it becomes its own crate in this repository. It starts as the extraction of `melt-telemetry` (OTLP-shaped spans and logs in Postgres, scrubber, buffered exporter, tracing bridge) and `melt-probe`.                                                                                                                                                                                      | The extraction, an OTLP wire receiver and exporter, the trace query API, and the analysis cursor. All are features in the `anomaly` plan group.                                                                                                                                                                      |
| `monorepo`                                  | The on-prem Forge appliance, last commit 10 July 2026. Holds the canonical fastenv crate, Sharp (Postgres-native VCS, not a Git server), Nexum knowledge graph, and the `sf-*` crates: `sf-serve` HTTP with auth middleware, `sf-auth` sessions and row-level security, `sf-db` pool and migrations, `sf-deploy` lifecycle and rollback.                                                                                                          | It is explicitly not hosted, has no billing, no tenants beyond isolation, no Git hosting, no agent onboarding. Read `sf-serve`, `sf-auth`, and `sf-deploy` as patterns for the Melt seams Platform needs. Do not build Platform on it.                                                                               |
| `ci-runner`                                 | A Debian image with git, gh, docker CLI, and hadolint, used by org CI.                                                                                                                                                                                                                                                                                                                                                                            | Not a product. It is the seed for the CI runner image Stage 4 offers.                                                                                                                                                                                                                                                |
| `prompts`                                   | Coordinator contract and skills for the agent loop, distributed as `.agents/SUPERFIELD.md` copies.                                                                                                                                                                                                                                                                                                                                                | No local repo carries that copy today, so the prompts contract is not in force here. The `ctl` plugin is the harness of record.                                                                                                                                                                                      |

`studio` and `ci-runner` are in the org but not cloned under `~/superfield`. The rest of the org (`facet`, `opticon`, `inferno`, `nightshift`, `alien-stack`, `semente`, the `-ts` prototypes) is out of scope for Platform.

Two conclusions follow. First, nothing in the suite is ready to host a customer, so Platform's job in the next quarter is to make the loop truthful, not to ship features. Second, the shortest path to a customer runs through four tools only: Melt, `ctl`, CCSD, and FastEnv. Blueprint, Chord, Vamp, Wham, and the expert model come after a customer can push code and pay. The first Dave rents an external model, so he adds no Superfield tool to that path.

## 3. Repository layout, decided 30 September 2026

GitHub is a mirror only. `flowd` pushes trunk after a green ledger entry and pushes feature branches as backups. There are no pull requests and no issues. The forge is `forgectl`: its plan is the tracker, its claims and leases are the review queue, and `merge-feature` is the merge. With one forge and one trunk, a customer finding that changes two products must be one atomic merge, so the products that change together live in one repository. It holds code backups only. No GitHub Actions run. Owner rule 14 October 2026: forgectl CI through flowd is the only CI. `monorepo-remove-gh-actions` deleted every workflow, including the nested `.github` folders under `studio/`, `wham/`, and `crates/fastenv/`. "What the retired GitHub Actions workflows checked" in section 4 lists what each one checked and what covers it now. Nothing is kept in step with GitHub: no required-checks mirror, no parity script, no bypass reporter. Branch protection is a convenience that may drift, and forgectl is the only gate of record. Branch protection on GitHub may still require checks from the deleted workflows, so a push to a protected branch can be refused until a repository admin removes them.

| Repository         | Holds                                                                                                                                                                                                             | Plan                                                                                           |
| ------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `monorepo`         | `melt`, `platform`, `chord` (normative contract), `studio` (Rust Chord server, client, Vamp), `ccsd`, `fastenv`, `anomaly`, `sharp`, `nexum`, `wham`, `ctl` (`forgectl`, `workctl`, `flowd`), one Cargo workspace | One forgectl plan, one group per product. ctl keeps its own plan until `ctl-import-plan-store` |
| `ctl` (standalone) | The pre-import copy of `ctl/`, at `~/superfield/ctl`, until `ctl-import-retire-old-repo`                                                                                                                          | `~/superfield/ctl.plan`, released by tag, used from `PATH`                                     |
| `blueprint`        | Rules, validator, audit model research                                                                                                                                                                            | Own repository until `blueprint-import`.                                                       |

`blueprint` is still cloned beside this checkout, at `~/superfield/blueprint`. Owner decision, 22 October 2026: everything Superfield works on lives in this monorepo, so Blueprint moves to `blueprint/` through the `blueprint-import` group, `blueprint-import-subtree` first. Until that lands this repository's loop does not edit Blueprint's code, and a change there is a feature in Blueprint's own plan. The Forge loop reads rules from a path in `BLUEPRINT_PATH`, and a missing file means empty rules. A future audit service will take Blueprint from a release artifact. Everything Melt compiles against, including `wham`, is inside the workspace.

### The ctl import

Owner decision 22 October 2026: `ctl` moves into this repository. Its code is at `ctl/`, with its history, and it is edited here. Its crates are members of the one Cargo workspace, so the workspace `[profile.dev]` and `.cargo/config.toml` carry ctl's settings ("Workspace build settings from ctl" below). `ctl-import-land-workspace` landed the code. The rules that still hold are the same as before the move. The loop runs `forgectl`, `workctl`, and `flowd` from `PATH`, never from a build of `ctl/` in a checkout. ctl's own install script installs them. A harness defect still goes to ctl's `consumer-findings` group. Five features finish the move. Until each one lands, the state it names holds:

- `ctl-import-ci-lane` gives ctl its own CI lane here. Until then this repository's `ci` gate does not run ctl's tests. `fast` and `full` do, through the whole-workspace clippy and `cargo test`.
- `ctl-import-plan-store` joins ctl's plan to this one. Until then ctl keeps its own forgectl instance and its own plan, `~/superfield/ctl.plan` ("Two forgectl instances" in section 4).
- `ctl-import-release-cycle` makes a ctl release from this repository. Until then ctl's release cycle and its tags stay as they are. ctl's install script, run from the standalone checkout at `~/superfield/ctl`, builds and installs the binaries on `PATH`.
- `ctl-import-agents-docs` rewrites `ctl/AGENTS.md`, ctl's README and docs, and its license entry. Until then they describe a standalone repository with a sibling plan. They are still ctl's rules. Read a path in them as relative to `ctl/`.
- `ctl-import-retire-old-repo` archives the standalone repository and its remote. Until then `~/superfield/ctl` stays the source of ctl's releases and the checkout ctl's own forgectl runs from.

**Workspace build settings from ctl.** Cargo reads profiles and `.cargo/config.toml` only at the workspace root, so ctl's settings now apply to every product. `[profile.dev]` sets `debug = "line-tables-only"`, and `[profile.dev.package."*"]` drops debug info for dependencies. `ctl/tests/debug_info_budget.rs` guards it. `.cargo/config.toml` sets `RUST_MIN_STACK` to 16 MiB for every test thread, and adds the `release-all` and `release-rustc-cache` aliases. The workspace members list ctl's crates by name rather than by glob: the explicit member `ctl` contains `ctl/crates/flowd-proto-http`, and a glob would pull that excluded prototype into the workspace. The profile also shrinks the other products' builds. Measured on 22 October 2026 with `cargo test --no-run -p melt-http -p superfield-platform -p anomaly -p sharp` from an empty target directory: the 63 test executables total 1,805 MB and the `debug` folder 4.5 GB under ctl's profile, against 7,641 MB and 13 GB with `debug = 2` for every package, the default before the import. A panic backtrace keeps `file:line`. A debugger loses local variables, so set `debug = 2` in a local override to debug one package.

The move into `monorepo` uses `git subtree add`, so each product keeps its history under its own directory. `git-filter-repo` is not installed here and is not needed. Imported on 30 September 2026 on branch `consolidate-superfield`: `melt`, `platform`, `ccsd`, `wham`, and `studio`. Cleanup decision: `sf-connector` and `sf-notify` have no dependents today, but `docs/architecture.md` presents them as the PRD-required connector and notification seams. They stay until the owner decides to drop those seams. `sf-cli` and the `superfield` single-binary crate stay, because the daemon and `superfield migrate` use them. The retired TypeScript layer in `packages/` and `orchestrator/` is deleted. `sharp` now ships its own `ts-bridge/` for TypeScript semantic merge, and `superfield migrate` replaces the TypeScript migrator. The Studio web control panel (`packages/control`) was retired with it and is replaced by Chord surfaces rendered by Wham. The Bun, Vitest, ESLint, and Prettier configuration and the workflows that served only them are gone. Branch protection on GitHub still lists six deleted contexts, so a repository admin must update it.

Inside the workspace a dependency lint reads each product's allowed dependencies and fails CI on any other link. That is how each product's allowed links stay a test instead of a convention. The lint is `scripts/check-product-deps.py`. Its `scripts/product-deps.toml` maps each crate under `crates/` to `fastenv`, `sharp`, `nexum`, or `core` for the other older Forge crates.

### Licensing

Decided 1 October 2026. `platform/` is closed source with no license and is never published. Because `platform/` lives here, this repository is never made public. Every other product is dual licensed, MIT or Apache-2.0 at the licensee's option. `LICENSE.md` states the policy. `scripts/check-licenses.py` enforces it in CI. It requires the dual license on every Cargo package and `package.json` outside `platform/`, and `publish = false` with no license inside it. `scripts/product-deps.toml` lists no allowance for `platform`, so no open product can depend on it. `ctl`, imported on 22 October 2026, is an open product like the others, so it is MIT or Apache-2.0 at the licensee's option. Each of its Cargo packages declares that license. `ctl-import-agents-docs` adds it to `LICENSE.md`. The one external repository, `blueprint`, is closed source with no license. It does not declare that yet, so it needs a proprietary notice through its own plan. Open products in this repository may cite Blueprint rule IDs, as Melt does in about 26 files, but must not copy Blueprint rule text. Review those citations before any open release. Third-party dependency licenses are not audited yet. Add a `cargo deny` check before any open release.

### Cargo workspace

Decided 1 October 2026: one Cargo workspace and one `Cargo.lock` at the repository root hold every product, including `platform`. Each package sets its own license explicitly, so `platform` stays unlicensed and `publish = false` inside the shared workspace while the open products inherit the dual license. Consequences to remember:

- Every product resolves to one version of each shared dependency. Upgrading a library for one product upgrades it for all.
- Cargo honors profiles only at the root. Wham's size-first release profile is applied to its crates alone through per-package settings, so Wham loses its link-time optimization.
- A bare `--workspace` now means the whole repository. Product scripts scope their cargo commands to their own packages, as `melt/scripts/verify.sh` does.
- Wham's nested `.github/workflows` files were inert, because GitHub reads only the root `.github`. They were deleted with every other workflow (`monorepo-remove-gh-actions`).
- Wham is held to the same `-D warnings` clippy gate as every other product. Wham's code was formatted to satisfy the repository-wide format check. Its WebAssembly-exported methods keep long argument lists, because the list is the JavaScript call signature, and carry a targeted `allow` for that reason.
- Wham's `ui-wasm` has three atlas unit tests that fail natively. They failed before the merge too.
- Melt has two tests that failed before the merge: a connection-pool test and a source scan that flags a Postgres port constant in `melt-pg`. File both as Melt features.
- The gardening-cursor migration lives in `crates/sf-loop/migrations`. It used to sit in the deleted `orchestrator/` directory. The migration ID is unchanged.

### Ownership and where a change goes

| Concern                                                                                                          | Home                                                                |
| ---------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- |
| Tenant model, pairing policy, pricing, public API, deployment config, product sequencing                         | `monorepo/platform`                                                 |
| Reusable application behaviour: HTTP, QUIC, auth glue, data, credentials, jobs, telemetry, UI serving, packaging | `monorepo/melt`                                                     |
| Plan of record, protected execution, CI gates, agent harness                                                     | `ctl`                                                               |
| Project and task isolation                                                                                       | `monorepo/fastenv`                                                  |
| Key custody and credential brokerage                                                                             | `monorepo/ccsd`                                                     |
| Agent-native version control and semantic merge                                                                  | `monorepo/sharp`                                                    |
| Standard OpenTelemetry telemetry and probes                                                                      | `monorepo/anomaly`                                                  |
| Retrieval and knowledge graph                                                                                    | `monorepo/nexum`                                                    |
| Architecture rules and audit evidence                                                                            | `blueprint`                                                         |
| Server-driven UI contract and publication checks                                                                 | `monorepo/chord` and `monorepo/studio`, rendered by `monorepo/wham` |

A product is a directory and a plan group. "File the finding in the owning repo" means file it under the owning group, or in the `ctl` or `blueprint` plan for those two.

### Where facts live

Decided by the owner on 9 October 2026. An `AGENTS.md` file is not memory. It holds only how-to-work instructions: what to read first and in what order, the loop commands, how to file a harness defect, and pointers to canonical sections. Every fact, decision, host detail, and rule lives in the canonical document that owns it: this strategy, a product's `docs/` folder, or `LICENSE.md`. Each owner decision is recorded in the canonical document it changes, never in an `AGENTS.md`.

### The contribution rule, reconciled

Melt's documents say the opposite of what Platform's previous strategy said. Melt: never send pull requests to `ccsd`, `anomaly`, `fastenv`, or `ctl`; rewrite the needed slice inside Melt. Previous Platform strategy: every gap goes upstream as a PR. Both are right about different things, so the rule of record is:

1. **Melt links listed Superfield libraries and buys well-known ones.** Decided by the owner on 9 October 2026, recorded in `melt/docs/decisions.md`. This withdraws the earlier rule that Melt links no sibling crate. Melt may depend on Superfield libraries and utilities. Each allowed link is listed in `scripts/product-deps.toml`, and the dependency lint fails CI on any other link. Today Melt links `wham`, `anomaly`, and `ccsd-protocol`. FastEnv links `anomaly` for job spans, the scrub, and trace context (`fastenv-job-telemetry`). `anomaly` itself links no sibling crate. Where no library fits, Melt implements the slice and speaks the sibling's protocol (OCI, OTLP, W3C trace context). Melt buys mature, well-known libraries and utilities and never rewrites them: TLS, crypto, `serde_json`, HTTP, QUIC, and utilities such as `zeroize`, `base64`, `getrandom`, `pbkdf2`, and `blahaj`. The test is the procedure in "Buy versus build" below. Own the products, not the protocol plumbing.
2. **Product findings go to the owner.** When Platform, as customer, finds that a tool cannot do what its README claims, the finding is filed as a feature under that product's plan group, or in the `ctl` or `blueprint` plan, with a reproducible case. A finding that changes Melt and Platform together is one feature and one merge. Platform never copies a stub from a sibling to make a milestone green. Melt never absorbs a sibling's product.
3. **The development harness is not a runtime dependency.** `forgectl`, `workctl`, and `flowd` drive the monorepo's work from outside it. They are not linked into any product binary. Their gaps are `ctl` findings. A change that needs both a `ctl` change and a monorepo change is two features. The monorepo one names the `ctl` release that unblocks it and waits until that release is the build on `PATH`. ctl is never pinned (owner decision 14 October 2026).

Melt's `docs/plan.md`, `README.md`, and `docs/dev-loop.md` need one sentence added to reflect item 2. That is the first change the loop carries.

### Buy versus build

Decided by the owner on 10 October 2026. This procedure decides every buy-versus-build question in every product. An agent applies it without asking. It asks the owner only when two steps give different answers, or when the case is in "Not yet settled" below.

**Where it comes from.**

- **Collapse the stores.** The vision says "the only way to collapse the distance is to collapse the stores": one schema, one clock, one trust model. Every boundary between systems is a place where an agent reads a stale fact with the same confidence as a fresh one.
- **No assumed priors.** Inherited tools are "fragmented systems, each with its own store, clock, and trust model." Superfield declines to inherit them. It distills the thin slice that carries work into primitives native to the store.
- **Self-sufficiency.** The PRD's core loop completes without a runtime dependency on any external forge, CI service, registry, or GitOps tool.
- **The moat is the hard parts.** Isolation that holds under a shared schema, access control that travels with the data, and a baseline trustworthy enough to gate deployment.
- **Code is cheap.** Melt's README: agents make software cheap to write, so a vendor dependency now costs more than it saves.
- **Self-improvement.** The loop can improve code Superfield owns. It can only upgrade code it imports.
- **Agentic first.** Owner ruling, 10 October 2026: tooling whose main value is convenience for a human typing code is not agentic-first. Macros, code generators, and DSLs hide what runs. An agent cannot easily read, reproduce, or verify what they expand to. The owner refuses `sqlx` for this reason: it is mostly macros. Derive macros for one mechanical job are not in this class ("Settled from the canon" below).
- **Rate and source of change.** Owner observation, 10 October 2026: foundational libraries such as cryptography change rarely and are very stable. The application layer changes often, and it changes on the vendor's strategy.

**The deciding property.** A dependency does harm when it brings its own store, schema, clock, identity, or trust model, because that reopens the distance the brain exists to close. It also does harm when it changes on someone else's strategy, because then the loop cannot own its behavior. A dependency is safe when it is inert computation inside our process that changes only when a public spec changes. Codecs, formats, protocol state machines, cryptographic primitives, math, and async runtimes are examples. They hold no state that an agent would have to ask about.

**The procedure.** Ask these in order. The first step that answers decides.

1. **Does it hold state, run as its own system, or define its own schema, clock, identity, or trust model?** Then importing it makes a second source of truth. Build a primitive native to the brain. The only exceptions are the substrates the brain stands on: PostgreSQL (the server) and the Linux kernel.
2. **Does it enforce or carry the brain's trust model or schema?** That means authentication, authorization, credentials, audit, tenancy, data shape, and the shared clock (trace ids and timestamps). Build that layer. Import only the primitives under it. This is how access control travels with the data.
3. **Is it one of the hard parts?** Those are isolation, credential custody, a trustworthy validation baseline, and versioned code and knowledge in the store. Build it in-house. The moat is there, and the loop must be able to improve it.
4. **How fast does it change, and who decides the change?** A foundation that is stable and bound to a public spec is imported: cryptography, codecs, wire protocols, file formats. Software that changes on a vendor's product strategy is not depended on: vendor SDKs, hosted services, and application frameworks. Replace what it does with a built layer over a stable import.
5. **Otherwise it is inert computation.** Import the mature, small, widely used implementation. Never hand-write it. Correctness is the whole risk, and reviewed, fuzzed code beats fresh code. When it is wrong in one place, wrap it or patch it.
6. **Among imports, refuse frameworks that bring their own model of the layers in steps 1 and 2.** Examples are ORMs, web frameworks whose middleware carries auth, orchestrators, container managers, and test-container libraries. They are inherited priors in library form. Buy the smaller primitive beneath them. Also refuse tooling that is not agentic-first: a library whose value is mainly human convenience through macros, code generation, or a DSL, where an agent cannot easily read or reproduce what it expands to. `sqlx` is the example. Plain functions and types that an agent can read are preferred over a macro layer with the same effect.
7. **Place what you build.** A capability that stands alone as a product, or that two Superfield products need, becomes a Superfield library. A capability that only makes sense inside a Melt app becomes a Melt crate. Company-specific policy stays in Platform.
8. **Record it.** Every build that a library could have covered gets an entry in that product's decisions log, naming the step that decided it.

**Worked examples.** These reproduce the owner's choices.

| Choice                                                                                                                                             | Placement                            | Deciding step                                                                                                                                                                                                                         |
| -------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| ccsd, fastenv, anomaly, sharp, nexum, ctl and flowd, chord and wham, blueprint                                                                     | Superfield libraries                 | 3 and 7: each is a hard part used beyond one app                                                                                                                                                                                      |
| `melt-queue` as one Postgres table                                                                                                                 | built in Melt                        | 1: Redis, RabbitMQ, and SQS bring their own store                                                                                                                                                                                     |
| `melt-telemetry` writing straight to Postgres                                                                                                      | built in Melt                        | 1 and 2: Datadog and collectors bring their own store and clock                                                                                                                                                                       |
| `melt-cred` as the KMS                                                                                                                             | built in Melt                        | 1 and 2: Vault brings its own store and trust model                                                                                                                                                                                   |
| `melt-auth` and its pinned JWT layer                                                                                                               | built in Melt                        | 2: one shared authentication layer; `p256` is imported under it (5)                                                                                                                                                                   |
| `melt-http` router and middleware                                                                                                                  | built in Melt                        | 2: auth, tracing, and rate limits live there; `axum` is refused (6); `hyper` is imported (5)                                                                                                                                          |
| `melt-runtime` and its OCI launcher                                                                                                                | built in Melt                        | 1: Docker and Kubernetes are control planes with their own state; OCI formats are imported (5)                                                                                                                                        |
| `melt-data`, `melt-etl`'s journal, `melt-runbook`                                                                                                  | built in Melt                        | 1 and 2: the brain's own schema and history                                                                                                                                                                                           |
| The Postgres wire client                                                                                                                           | imported, with Melt's layer above it | 4 and 5: a stable, spec-bound protocol; roles, the seed's version check, the encryption context, and audit identity stay in Melt's layer (2); `sqlx` is refused as macro-driven, not agentic-first, and ORMs bring a schema model (6) |
| rustls and the crypto crates, `serde_json`, YAML, CBOR, `uuid`, `bip39`, `hyper`, `quinn`, `tokio`, `oci-spec`, `tar`, `seccompiler`, `async-imap` | imported                             | 4 and 5: stable, spec-bound computation                                                                                                                                                                                               |

What the procedure predicted, checked against what happened:

- Kubernetes manifests fail step 1. They were removed.
- The hand-written IMAP client and Platform's hand-written JSON fail step 5. Both were replaced. Platform reads and writes JSON only through `serde_json`.
- `testpg` driving the Docker CLI failed step 1. It now runs on `melt-runtime`'s launcher (`melt-testpg-on-launcher`, 12 October 2026).
- `testcontainers`, which the blueprint names, is refused by step 6.
- `melt-pg` hand-writes the Postgres wire client, which steps 4 and 5 import. The owner withdrew its exception on 10 October 2026 (`melt/docs/decisions.md`). Moving it onto a bought client is in the plan.

**Settled from the canon, 11 October 2026.** The coordinator answered these from the documents named in each item. The owner said "seems like you have all your answers". An agent applies them without asking.

- **JSON Schema validation is a spec format, so it is imported (step 5).** `melt/docs/plan.md` keeps JSON Schema as a protocol, not as a vendor product. The `serde_json` entry in `melt/docs/decisions.md` records the owner's ruling that rewriting a parser crosses the buy-versus-build line. Blueprint rule DATA-D-003 asks only that every write is validated against its type schema. So the validation algorithm is bought. `melt-data` keeps the registry layer (step 2): the type registry, the audit entry before each access, and the call that checks each write. The entry dated 2026-10-11 in `melt/docs/decisions.md` records the choice. It changes no direction.
- **HTTP for a library below Melt stays inside that library.** `docs/loop-collector.md` says the `anomaly` OTLP receiver, its wire decoding, and its store live in `anomaly`. Melt serves the receiver from its Postgres driver. `anomaly` keeps `tiny_http` as its small HTTP server and links no Melt crate. A library below Melt does not borrow `melt-http`.
- **`serde` derive macros are acceptable.** The agentic-first rule targets macros that hide what runs. `sqlx` is the example. A derive generates readable code for one mechanical job: it maps a type to a format. An agent can expand it and read the result. The owner accepted `serde_json`, which these derives serve. `melt-runbook` and `melt-runtime` already use `derive(Deserialize)`. Step 6 still refuses a macro layer that carries a schema, a query language, or a model of the database.

**Not yet settled.** The owner has not ruled on these. File a question for the owner. Do not act on a guess.

- External systems the brain uses that are not on the substrate list: Chromium, Firecracker, the `git` binary, and third-party server images used as test peers.
- Hosted model inference and a future payment processor, which the PRD accepts and step 4 refuses. The first Dave's rented model is decided (Stage 3, item 4). Platform reaches it through its own thin client, with no vendor SDK. Inference for anything else is still open.
- A size floor below which a few lines of hand-written code are acceptable, for example argument parsing.
- One hard part built twice: `melt-cred` and CCSD both hold keys, and `melt-runtime` and fastenv both launch containers.
- Docker in Docker in CI (owner decision, 9 October 2026) against step 6. Retired: CI reaches Docker through forgectl's docker API proxy (`monorepo-ci-docker-proxy`), and the CI image starts no daemon (`ci-entrypoint-never-root`, `ci-no-nested-containers`).

## Database migration policy

Decided 1 October 2026 and written into Blueprint as `DATA-P-012` through `DATA-P-014`, `DATA-D-017`, `DATA-D-018`, `DATA-X-011`, `DATA-X-012`, `DATA-C-037`, `DATA-C-038`, and `DATA-T-012`. Numbered migration chains mix concerns and make environments impossible to reproduce. Every Superfield application, including Platform, therefore follows this policy:

- **One master seed.** The schema is one idempotent, convergent SQL program. It leaves any database in the same schema whenever it runs. A schema change is an edit to the seed, not a new numbered file. A second schema migration needs a written justification.
- **Schema only.** The seed never reads or rewrites row data. It runs as the pre-rollout Job, never at application startup. A column or table is removed only when it is empty. The seed checks first and aborts the rollout if it is not.
- **Version in source.** The source declares one schema version. The seed records it in the same transaction. Every versioned operation refuses to run on a mismatch.
- **Data moves are offline.** A background migration worker moves data in bounded keyset batches. It is versioned, journaled, resumable, throttled, and idempotent per batch. It holds a scoped, short-lived migration role. It is not an AI task worker, which still gets no database credentials.

This repository does not follow the policy yet. The follow-up work, each a feature in the owning plan group:

- `sf-db` applies numbered per-component migrations through `superfield migrate`. It needs a master seed per application and a schema version.
- Melt's data layer has its own layered migrator and a migration ID scheme. Align it with the seed and the worker pattern before Platform builds on it.
- Platform starts on the policy from its first table.
- The Rust implementation rule now forbids a directory of numbered sqlx migrations. The monorepo's Rust crates still ship that shape.

The Blueprint commit is local to the `blueprint` repository. Pushing it notifies a dependent repository in another organization, so it waits for the owner.

## 4. The loop

### Two forgectl instances

`ctl` runs its own forgectl instance and its own plan, `~/superfield/ctl.plan`, to manage ctl's work. That holds until `ctl-import-plan-store` joins the two plans ("The ctl import" in section 3). ctl's code is at `ctl/` in this repository, but its features stay in ctl's plan until then. This repository runs a separate instance with its own plan, `~/superfield/monorepo.plan`. That plan is this repository's only tracker. The two never share state, never import each other's features, and never overlap in scope. A finding about the harness that comes out of this repository's loop is filed directly as a feature in ctl's plan, in its `consumer-findings` group, by running ctl's own forgectl from `~/superfield/ctl`. Decided 8 October 2026. It is never copied between plans. A change that needs work on both sides is two features, one in each plan.

### Agent vendor

`workctl` drives the Claude Code CLI as its vendor, using `--vendor claude`. It does not use Claude API access or an API token. The CLI authenticates with the developer's own login, and no API key is set in the environment or in repository secrets. This applies to the development harness only. The Forge's own Tier-2 evaluation is separate product code that reads `SF_LLM_API_KEY`. That secret is not set. The nightly GitHub Actions workflow that ran the evaluation is retired, and nothing runs it on a schedule.

The ctl binaries on `PATH` are described under "Running the loop unattended" in section 5. The `claude` vendor preset runs `claude -p --output-format json --dangerously-skip-permissions`, so an unattended run has no permission prompts. Every agent runs in the plan's workctl sandbox, which mounts the CLI login read-only (owner decision 22 October 2026: `--no-sandbox` is retired). The sandbox is described under "Running the loop unattended" in section 5.

```text
Platform customer outcome
  -> acceptance case written in Platform (what the agent does, what it observes)
  -> capability gap found in Melt, ctl, CCSD, FastEnv, Blueprint, or Studio
  -> feature filed under the owning plan group, or in the ctl or blueprint plan, with the Platform case as the test
  -> one worktree, one CI run, one merge-feature, one flowd push to the GitHub mirror
  -> Melt exposes the interface if the capability is reusable
  -> Platform runs the acceptance case on trunk
  -> loop failures become ctl features
```

Rules that keep the loop honest:

- A design, a stub, or a canned gRPC reply is not implementation evidence.
- `flowd` runs on demand under the developer's own uid, with no service unit ("Running the loop unattended" in section 5). Evidence it produces is advisory only. Say so in every feature record.
- **No Superfield tooling needs root.** Owner rule 13 October 2026. Melt, the ctl binaries, CI jobs, and their tests run on a stock Linux host as an ordinary user with zero admin setup. Root is only an explicit opt-in. No config, socket, or scratch file lives under a root directory such as `/etc`, `/var`, `/run`, or `/tmp`.
- A lost outcome is `Unknown`, never success.
- Status comes from git and CI. Never set it by hand. `forgectl set-status` accepts only `wontfix`.
- Never skip or `#[ignore]` a failing test unless a feature in the plan tracks it.
- **No test changes the process environment.** `std::env::set_var` and `remove_var` race every other thread of the test binary that reads the environment. That is undefined behaviour, and ctl traced heap corruption in its own test binaries to it. A test passes a variable to a child `Command::env`, a function parameter, or a small injected reader. A test whose code reads the real environment runs in a child test process through `melt_runtime::testchild::in_child`. The workspace `clippy.toml` lists both calls under `disallowed-methods`, so the `fast` gate's clippy step fails if one comes back. Decided by `monorepo-tests-never-mutate-process-env`.
- The loop runs the ctl binaries on `PATH`. A Platform milestone closes only when the ctl changes it needs are promoted by ctl, and every change it needed is on the monorepo trunk.
- Keep `platform/tests/git_roundtrip.sh` green through every change.
- **CI evidence counts only from a run on the branch's own caught-up commit.** A run on an older commit, or on a branch that has not merged trunk, proves nothing about the merge. Evidence from 10 October 2026: run `20261010T021849Z` compiled `melt-runtime-restart-recovery` against main's `melt-runtime` through the shared target cache.
- **A lost run is not a verdict.** If flowd drops the connection, the container exits 137, or no report arrives, the outcome is `Unknown`. Rerun it with `forgectl run-ci <id>`. Never read a lost run as red or green. Evidence from 11 October 2026: flowd exited on its idle timeout at 04:07 with a CI run in flight.
- **A worker's local evidence is advisory.** It runs under the developer's uid with no protected runner. The worker records it in the feature's handoff as an "Execution record": what it ran, the commit, and the result. The gate's CI run decides, not the worker's report.
- **A harness defect goes to ctl's `consumer-findings` group, with evidence.** The evidence is the run id, the log lines, and the root cause in ctl's code under `ctl/`. The fix is a feature in ctl's plan, never a patch made inside another feature of this plan. That holds until `ctl-import-plan-store` joins the two plans.
- **Replace a stale flowd after ctl ships a new binary.** forgectl refuses to work while the running flowd is older than the client. Stop the old daemon with `pkill -f .local/bin/flowd` when no CI run is in flight. The next client spawns the new build.
- **A failed backup never interrupts work.** Pushing trunk and feature branches to GitHub is a backup. A missing push key, a refused push, or a down network must not block a merge, park a feature, or stop `workctl run`. The merge lands on local trunk, the push stays pending, and `forgectl backup` retries it. ctl's spec says the same (`docs/technical/daemon.md` section 9.2). ctl build `018a8f1` contains `merge-lands-without-push-credential`, so `merge-feature` lands the merge even when the push key is unusable and leaves the push pending for `forgectl backup`. flowd's push key does not load on this host. So every merge here uses `merge-feature --no-push`, and trunk is pushed by hand with `git push origin main` when the network allows.

### What CI evidence covers

Decided by the owner on 9 October 2026: CI ran Docker in Docker. Since `monorepo-ci-docker-proxy` and `ci-no-nested-containers` it runs as an unprivileged uid with no privileged or nested container (the Docker bullet below). The forgectl CI command is `bash scripts/ci-gates.sh ci`, set by `ci-switch-to-ci-mode`. It landed in two steps, because forgectl reads the CI definition from trunk ("Config on trunk first" in section 5). `ci-runs-integration-tests` put the `nested_containers` capability, the `ci-images` cache, the Docker-in-Docker image, and the `ci` mode on trunk. `ci-switch-to-ci-mode` then switched the command from `fast` to `ci`.

`scripts/ci-gates.sh fast` runs lints, doc checks, formatting, and clippy. Clippy type-checks every target, so no separate `cargo check` runs. It also runs the self-tests of its own check scripts, `tests/install-selftest.sh` for `install.sh`, the Tier-2 eval gate selftest, and `fastenv lint-manifest` on the committed example CI manifest. It runs no cargo test. It also runs the dependency audit gate, described below. CI passes recorded before `ci-switch-to-ci-mode` ran `fast` only, so they cover no test at all. Integration tests then ran only on the developer's host.

The `ci` command runs everything `fast` runs, then:

- `cargo test` for every package under `platform/`, `melt/`, `ccsd/`, and `anomaly/`. That includes Platform's Postgres-backed tests, the Melt data, auth, credential, queue, and telemetry tests, and the CCSD daemon tests.
- `cargo test -p chord-server-rs`. It checks `chord/` against its `runtimeVersion` 1 pin. It grades the four frozen verdict vectors. It runs the Vamp publication checks on passing and failing fixture surfaces, and checks that a failing one is never published. It needs no database and skips no test.
- `cargo test -p sharp` with its default features. Sharp is git-backed and needs no database. Its scenario and integration tests need `rust-analyzer`, `cargo`, and `bun`, which the CI image installs at build time. They fail by name when a tool is missing. The `postgres` feature's tests are not run (`sharp-retire-postgres-modules`).
- `cargo test` for Wham's host-side crates `ui-core`, `wham-core`, `wham-elements`, and `wham-ui`, and `cargo test -p cdp-runner --lib`. They need no database and no browser. The cdp-runner browser tests stay out until Chromium is wired for them. `ui-wasm` stays out: three of its atlas tests fail natively.
- `platform/tests/git_roundtrip.sh`.
- The `superfield noop` smoke: the single binary starts and exits 0.
- A test report. `ci/write-test-report.py` sums cargo's per-binary summaries and writes `{"collected": N, "executed": M}` to `FORGECTL_CI_REPORT`, so forgectl records test counts on the CI result. An `#[ignore]`d test counts as collected, never as executed.

The dependency audit gate is `scripts/check-cargo-audit.py`, added by `monorepo-cargo-audit-gate`. It runs `cargo audit` on `Cargo.lock` with `--deny warnings`, so an advisory, an unmaintained crate, or an unsound crate fails it. It reads only the lockfile and needs no compile, so it runs in `fast`, and so in `ci` and `docs` too. The lane has no egress, so it never downloads:

- `ci/Dockerfile` installs cargo-audit at the version `ci/cargo-audit.version` pins. It checks out the RustSec advisory database at the commit `ci/advisory-db.rev` pins, into `/opt/rustsec-advisory-db`. Both happen at image build time.
- The gate runs `cargo audit --no-fetch --no-yanked`. It refuses by name a missing cargo-audit, one at another version, a missing database, one at another commit, and one whose pinned commit is more than 30 days old. A stale database is fixed by moving `ci/advisory-db.rev` to a current commit. The yanked check is off, because it needs the live crates.io index.
- `ci/cargo-audit-ignore.toml` lists the accepted advisories. Each entry names the advisory, the crate, a reason, and a `review_by` date at most 180 days away. The gate fails on the day after an entry's review date. It also fails on an entry that matches no finding, so a fixed advisory leaves the list.
- On a developer host the gate reads the database from `CARGO_AUDIT_DB`, or `~/.cache/superfield/rustsec-advisory-db`. The script's header gives the commands that install both pins.

The first run, on 18 October 2026, removed `sqlx-mysql`, `sqlx-sqlite`, and `rsa` from `Cargo.lock`. Nothing here used MySQL, and sqlx's `mysql` feature was never on. sqlx's weak features `uuid`, `chrono`, `json`, `migrate`, and `any` still wrote those crates into the lockfile (rust-lang/cargo#10801). The workspace now turns off sqlx's default features and takes the Postgres column types from `sqlx-postgres`. It also bumped `anyhow` to 1.0.104 and `event-listener` to 5.4.2, the fixed versions. Six entries remain on the ignore list: three `zip` advisories under candle-core, and the unmaintained `bincode`, `paste`, and `ttf-parser`.

How the run gets what the tests need:

- **Docker.** `.forgectl.yaml` sets `ci.sandbox: [docker]` and requests the `docker_api` capability. It does not request `nested_containers`. Decided by `monorepo-ci-docker-proxy`. The step runs as an unprivileged uid. forgectl gives it a per-run, policy-checked socket and sets `DOCKER_HOST` to it, so the job never holds a root-equivalent grant. The proxy refuses privileged containers, host namespaces, binds outside the workspace, and unpinned images. The CI image carries no Docker daemon. `ci/docker-entrypoint.sh` refuses by name to run the CI command as uid 0, so no CI run is root (`ci-entrypoint-never-root`). `ci/docker-entrypoint-selftest.sh` checks it in the `fast` gate. Once this config is on trunk, the node's `nested_containers` grant for the monorepo is deleted. Every test that needed root now runs on the unprivileged runtime, except the tests of the root tier itself. melt-cli's deploy tests (`ci-no-nested-containers`) and Platform's deploy test (`platform-deploy-test-unprivileged`) run `melt deploy` on the unprivileged tier as the job's uid. The 24 tests in melt-runtime's `tests/launcher.rs` and `tests/restart.rs` test the root launcher tier, which stays an explicit opt-in ("No Superfield tooling needs root" in section 4). They need root with `CAP_SYS_ADMIN`, so they cannot run in a job that is never root. The bridge test in melt-runtime's `tests/bridge.rs` is root-only for the same reason, and its root proof is outstanding until a root host runs it. `ci/not-run-in-ci.tsv` names each one with its reason. In the lane `scripts/ci-gates.sh` skips them by exact name, prints them in the run log, and `ci/write-test-report.py` lists them as `not_run` in the CI report. Outside the lane they run, so they fail on a host that has not opted into root.
- **The CI image is pinned by digest.** `ci/Dockerfile` names its base as `rust:1.98@sha256:a8a5f0a1e5fe7dfe1d352591e4a1c7dd2c08fd70475cae872cf3458ba0df0546`. The docker_api sandbox refuses an image that is not pinned (`CI sandbox refuses the image`). To update it, run `docker buildx imagetools inspect rust:<tag>`, copy the top-level `Digest`, and change the file.
- **Images.** The docker_api lane gives the job no egress, so test images come from the node registry that flowd hosts (ctl's `ci-node-oci-registry`; its design is `docs/technical/ci-node-oci-registry.md` in ctl). A docker_api job gets `FORGE_OCI_REGISTRY=http://forge-registry:5000` on its run network. The registry is pull-only and serves by digest only, so a pull by tag gets 404. Images keep their upstream repository paths, and a pinned multi-arch index is served whole with its linux/amd64 child manifest and blobs. Images enter only as pinned digests in the node's flowd config (`oci_registry:`), and a project that lists `ci.oci_registry.images` the node lacks is refused by name; `.forgectl.yaml` lists the two this project needs. testpg and testmail pull from that endpoint over plain HTTP when the variable is set (`melt/crates/melt-runtime/src/testrt.rs`, `ci-local-oci-registry`), and every byte is still checked against its digest. A loopback listener, `127.0.0.1:5005` by default, serves the same store to Docker and FastEnv. Owner decisions, 18 October 2026: test images are not baked into the CI image, prefetched, or cached instead, and ctl owns the registry. Outside the lane the launcher keeps images under `$XDG_CACHE_HOME/melt` or `$HOME/.cache/melt`, unless `MELT_TEST_RUNTIME_ROOT` names a store. The `ci-images` cache in `.forgectl.yaml` is unused.
- **Binaries.** The `ccsd` daemon and the `sf` CLI the Platform tests run are built by cargo inside the CI run, into the CI's own target cache. Nothing is taken from the host.
- **Chromium.** The image carries Debian's `chromium` and sets `CDP_CHROME_BIN`, for Platform's browser script tests.
- **Running the gates in the CI image by hand.** The recipe in `AGENTS.md` runs the image as the developer's own uid, with `--network none` and no `--privileged`. The worktree is mounted at its own path. `HOME` and `CARGO_TARGET_DIR` are directories under `~/tmp/monorepo-ci-user`, and the host's cargo registry and git checkouts are mounted read-only, so cargo needs no network. `fast` passes that way (checked by `ci-entrypoint-never-root` and `ci-no-nested-containers`, 19 October 2026). `docs` needs one more step. melt-cli's Postgres-backed tests need the Postgres image, and `--network none` cannot pull it (see the Images bullet). Mount the host's image store read-only at `images/` of a writable directory under `~/tmp`, and point `MELT_TEST_RUNTIME_ROOT` at that directory: add `-v ~/.cache/melt/images:$d/melt/images:ro -e MELT_TEST_RUNTIME_ROOT=$d/melt` to the recipe. Then `docs` passes through the entrypoint and executes 121 tests (`ci-testpg-nss-wrapper-uid`, 19 October 2026). The job's uid has no passwd entry in the image. testpg supplies the only one, to `initdb` and `postgres` (melt/docs/design/runtime.md, "Test helpers"). The entrypoint once added a second one through nss_wrapper. It hid the uid from testpg's check, so `initdb` failed with "could not look up effective user ID". `ci/docker-entrypoint-selftest.sh` fails if the entrypoint adds one again. `ci` cannot pass by hand: it needs forgectl's docker API proxy and the node registry it starts. Run it with `forgectl run-ci`. The old privileged recipe left `~/tmp/monorepo-ci-target` owned by root, so an ordinary uid cannot write it. That is why the recipe uses a new directory. Delete the old one through a container.

Doc conformance blocks. `scripts/check-doc-conformance.sh` runs through `check` under `set -e` in every mode, so one `FAIL` line exits the gate non-zero and turns the forgectl run red. Its self-test, `tests/doc-conformance-selftest.sh`, regresses a temp copy of the asserted documents and requires the check to fail there. It prints that copy's output with a `[selftest, regressed copy]` label on every line, and it then asserts the real tree passes with no bare `FAIL` line. Decided 20 October 2026, after an agent read the self-test's unlabelled `FAIL` lines in a green `fast` log as a trunk failure.

None of these tests skip, except the named, reported list above for the docker_api lane. A test that cannot reach the launcher, the image registry (on the first run), Docker, Postgres, CCSD, or Chromium fails. The gate also fails before `cargo test` if no Docker daemon answers.

What CI does not cover, and why:

- The older Forge crates under `crates/` (`superfield`, `sf-*`, `fastenv`), Sharp's `postgres` feature, Wham's `ui-wasm`, and the cdp-runner browser tests are not tested in CI. nexum's database tests left the CI gate too (owner decision 18 October 2026, finished by `ci-green-run-and-manual-gate-exit`: the step is gone from `ci`, and `ci/nexum-db-tests.sh` stays for a developer host with Docker). The script starts its database with the Docker CLI on a host port, which the docker_api lane cannot reach. `nexum-architecture-and-test-harness` tracks bringing them back on melt `testpg`. Their database tests return early when `DATABASE_URL`, `initdb`, or a pgvector image is missing, and many are `#[ignore]`d. A green run there would not prove they ran. `scripts/ci-gates.sh full` still runs `cargo test --workspace` on a developer host. Bringing a crate into CI needs a feature that removes its silent skips first.
- `#[ignore]`d tests inside the CI package set are reported as collected, not executed.

The first run of `ci` in the CI image, on 9 October 2026, executed 992 tests across 112 test binaries and found one test red on trunk: melt-runtime's `no_source_points_at_a_host_postgres` matched `5432` inside test data in `melt-telemetry` and `melt-cli`. The test data was changed and the guard was left as it is. Nothing is skipped by name.

How the loop runs CI, decided 10 and 11 October 2026:

- **One CI run per feature, up to three at once.** `.forgectl.yaml` sets `ci.max_concurrent` to 3, decided by the owner on 14 October 2026. Three runs share the host's cpus, memory, and disk. A run counts only if its base is the current trunk at merge time. If trunk moved, rebase and run again. Never merge a stale run. Merges stay serial. If the cache budget refuses a run, stop and tell the owner. A branch that changes only documents runs the docs profile, described below.
- **The target cache is per checkout.** `.forgectl.yaml` keys the `target` cache `per-${{ checkout }}`. Reason: every worktree mounts at `/workspace`, so a shared target let cargo's mtime freshness take another branch's crate for this one. Run `20261010T021849Z` is the evidence. A new worktree's first run is a cold build of its own target. Since `monorepo-ci-under-10-min` set `ci.rustc_cache: true`, forgectl mounts its own `forge-rustc-cache` wrapper and a `rustc-store` cache shared by every checkout, keyed by content, never by modification time (ctl's `docs/technical/universal-isolation.md`, "The content-addressed compile cache"). The cold build restores every library an earlier run compiled from that store and compiles only the test executables, which the store never keeps. Nothing pins or builds ctl for it: the wrapper is installed beside forgectl, and a missing one refuses the run by name. The `rustc_cache` record in the run log names its hits and misses. forgectl reads CI settings from trunk, so the cache change merges first. Branches catch up to trunk afterwards.
- **The CI container gets 4 cpus, 8g, and 4 cargo jobs.** `.forgectl.yaml` sets `--cpus=4`, `--memory=8g`, and `CARGO_BUILD_JOBS=4`. The host has 16 cpus and 62g. Reason: cargo sees every host cpu, and the cold per-checkout builds otherwise pass the run ceiling.

A CI pass now requires executed tests. `.forgectl.yaml` sets `ci.require_test_evidence: true`. It was set by `ci-require-test-evidence` after the first trunk run under `ci` recorded 992 collected and 992 executed. `check-merge-ready` refuses a feature whose CI result has no test report (`ci-report-missing`). It also refuses one whose report collected tests but executed none (`tests-did-not-execute`). A green exit code alone no longer passes the gate. Evidence stays advisory, because flowd runs under the developer's uid.

Decided by the owner on 10 October 2026: each feature gets one CI run. Features merge serially. A branch that changes only documents runs a lighter docs profile. Before this decision, every branch ran the full `ci` command. That took about an hour under load, even for a branch that changed only Markdown. forgectl also runs CI again after every catch-up merge. A document branch cost as much as a code branch.

The docs profile is the `ci.profiles` entry named `docs` in `.forgectl.yaml`. It was set by `ci-docs-only-profile`, on the model of ctl's profile of the same name. forgectl reads the profile list from trunk. A branch cannot lighten its own gate. The profile applies when every path the branch changes against trunk matches one of its `when_only` globs:

- `**/*.md`, which is any Markdown file anywhere.
- `docs/**`, `melt/docs/**`, `platform/docs/**`, `ccsd/docs/**`, `crates/sharp/docs/**`, `studio/docs/**`, and `wham/docs/**`.

`crates/fastenv/docs/**` is left out on purpose. fastenv's tests embed a JSON file from it. Its Markdown is still covered by `**/*.md`. A branch that changes any other path runs the full `ci` command. An empty diff runs the full command too. forgectl records the profile that ran on the CI result.

The docs profile runs `bash scripts/ci-gates.sh docs`:

- Every file check that `fast` runs, each with its selftest. These are product dependency boundaries, licensing, no run-time downloads, the dependency audit, coverage truth, prettier on Markdown at the version `ci/prettier.version` pins, doc conformance, the CCSD design findings, Melt doc authority, the Tier-2 eval gate, and the seccomp profile.
- `melt check`.
- The tests whose code embeds a document with `include_str!`. `cargo test -p melt-cli` covers Melt's conformance ledger and its pull request template. Platform's vendor guard covers `platform/docs/billing.md`. The step fails when the set of Rust files that embed a document changes. A new reader must be added to the docs mode first.
- A test report. `ci/write-test-report.py --checks N` adds the N checks the mode ran to the cargo test counts. Each check counts as collected and as executed. The first local run, on 10 October 2026, counted 18 checks and 70 tests. It reported 88 collected and 88 executed.

The docs profile skips rustfmt, clippy, the fastenv manifest gate, and the integration tests. No Rust source changed on such a branch. Those steps would give the same answer as on trunk. `require_test_evidence` still holds. A docs run that writes no report is refused with `ci-report-missing`, the same as a full run.

A quick local check with `CI_AFFECTED=1 scripts/ci-gates.sh ci` tests the packages its change can reach, not every package, and names the packages it skipped. The forgectl CI command and every run that counts toward a merge test every package. `ci/affected-packages.py` takes the changed packages and everything that depends on them, from `cargo metadata`, with no hand-written list. A test that builds another package itself with `cargo build -p` declares that package under `[package.metadata.ci] builds` in its `Cargo.toml`, and `fast` fails when a test names a package it did not declare. A change that sits in no package selects every package: the lock file, the workspace manifest, `ci/`, `scripts/`, the plan configuration, and any file outside a package that is not a document. A document outside a crate selects the packages that embed documents with `include_str!`. `CI_AFFECTED=1 bash ci/select-packages.sh` prints the choice for the current branch. A run that selects no test package reports its file checks as its evidence, with `write-test-report.py --checks-only`. Every run prints the elapsed seconds of each step and the time of each test binary, so a slow step shows up in the log.

### What the retired GitHub Actions workflows checked

Owner rule 14 October 2026: forgectl CI through flowd is the only CI. `monorepo-remove-gh-actions` deleted the ten root workflows on 19 October 2026. Each check that can run offline moved into `scripts/ci-gates.sh`, which `scripts/check-ci-offline.py` holds to no run-time download. The table names what each workflow checked and what covers it now.

| Workflow                 | What it checked                                                                                                                                                  | Covered by `scripts/ci-gates.sh` now                                                                                                                       | Gap                                                                                                                                                                                                                       |
| ------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `actionlint.yml`         | The workflow YAML itself.                                                                                                                                        | Not needed: no workflow is left to lint.                                                                                                                   | None.                                                                                                                                                                                                                     |
| `build.yml`              | Product dependencies, licensing, coverage truth and its selftest, the Tier-2 eval gate selftest.                                                                 | Yes. `fast` ran the first three already. The eval gate selftest moved into every mode.                                                                     | None.                                                                                                                                                                                                                     |
| `ci-migrate.yml`         | `superfield migrate` on a clean pgvector database, twice. The second run must report "schema: up to date".                                                       | No. Only `ci/nexum-db-tests.sh` applied the master seed, and that step left `ci` (owner decision 18 October 2026).                                         | The `superfield migrate` binary and its idempotence are not run.                                                                                                                                                          |
| `doc-conformance.yml`    | Doc conformance, the CCSD design findings, Melt doc authority, Markdown prettier, each with its selftest, and `scripts/check-sharp-doc-framing.sh`.              | Yes, apart from the Sharp doc framing check. `fast` and `docs` run the rest.                                                                               | `scripts/check-sharp-doc-framing.sh` fails on trunk, so it is not in the gates. `crates/sharp/docs/workspace-backend.md` holds literal DDL.                                                                               |
| `embedder-coverage.yml`  | nexum's integration suite and its `embed.rs` ignored tests, against pgvector with the governed weights.                                                          | No. The suite left `ci` (owner decision 18 October 2026): its script publishes a host port, which the docker_api lane refuses.                             | nexum's integration suite and its `embed.rs` ignored tests do not run in CI until `nexum-architecture-and-test-harness` brings them back on melt `testpg`.                                                                |
| `eval-tier2-nightly.yml` | A nightly live Tier-2 eval on the pinned shipped model, under a turn and wall-clock budget, gated by `scripts/eval-tier2-nightly-gate.sh`.                       | Partly. The gate and aggregate scripts are tested against fixtures in every mode.                                                                          | The live run. forgectl profiles select on changed paths, and workctl has no schedule (forgectl 0.4.2). The lane has no egress and no model key.                                                                           |
| `eval-todo-app.yml`      | A manual live todo-app eval through a keyless OpenCode model, with a browser smoke.                                                                              | No.                                                                                                                                                        | The live run, which needs egress. It runs by hand only (`evals/README.md`, "Running an eval by hand").                                                                                                                    |
| `manifest-lint.yml`      | `fastenv lint-manifest` on the committed example CI manifest.                                                                                                    | Yes. It moved into `fast`.                                                                                                                                 | None.                                                                                                                                                                                                                     |
| `release.yml`            | On a `v*` tag, build `superfield-linux-amd64`, write and check `SHA256SUMS`, and publish both to the GitHub release.                                             | Partly. `tests/install-selftest.sh` checks the checksum format in `fast`. `scripts/release-build.sh` builds and checks the assets by hand.                 | Publishing. No forgectl profile or workctl schedule runs on a tag. A person with push rights uploads the two files.                                                                                                       |
| `rust.yml`               | Build, clippy, rustfmt, the `superfield noop` smoke, `cargo nextest run --workspace`, DB-gated tests, the Sharp merge guarantee, and a per-crate coverage-delta. | Partly. `fast` runs rustfmt, clippy, and `cargo check`. `ci` runs the noop smoke, moved here, and Sharp's tests, which include the merge-guarantee proofs. | The tests of the older Forge crates other than Sharp. The DB-gated tests of `sf-db`, `sf-serve`, `superfield`, and `sf-loop`. The per-crate coverage-delta: forgectl's `require_test_evidence` covers only the whole run. |

The nested workflows under `studio/.github`, `wham/.github`, and `crates/fastenv/.github` never ran, because GitHub reads only the root `.github`. They were deleted too. `ci` already runs `chord-server-rs` and Wham's host crates. Nothing runs Studio's TypeScript and Playwright suites, Wham's wasm32 build and size check, the cdp-runner browser tests, `wham-test`, FastEnv's own tests, or any benchmark.

The feature's second criterion asked for a forgectl profile or a workctl schedule for the nightly evals and the release. Neither exists in ctl today, so both stay gaps until ctl gains one.

Branch protection on GitHub may still require checks from the deleted workflows. Only a repository admin can change that.

### Roles

Decided 2 October 2026. The owner does not review work. The gate is `forgectl`: CI, the forgectl review verdict, and `merge-feature` decide what lands. The coordinator merges any feature that passes them, locally with `--no-push`. The coordinator does not hand-write feature code. It picks a feature, has `workctl work` develop it, reads the agent's reply, then checks merge readiness and merges. The owner's role is limited to three things:

- Decisions only the owner can make, such as OD-1 to OD-4 for FastEnv and the license and pricing choices.
- Capabilities and credentials the loop cannot grant itself, such as the `gate` capability, push keys, and GitHub branch protection.
- Direction, meaning this document.

A feature whose criteria say "owner-approved" is the exception. Write such a criterion only for a real owner decision.

### Capabilities

forgectl gates plan edits by capability. `spec` edits criteria, test plans, and handoffs. `plan` adds features and groups. `replan` changes dependencies and priority ranks, and revives or removes planned work. The owner has granted all three, so plan edits here run with `FORGECTL_CAPS=spec,plan,replan`. `gate` is different. Only flowd's policy file grants it, never `FORGECTL_CAPS`. flowd's policy on this host grants `gate` to the developer. `forgectl show-capabilities` prints what the current caller holds.

## 5. Sequence

The whole sequence below is in this repository's forgectl plan as of 2 October 2026. Stages 2 to 6 each have a group (`stage-2-onboarding` to `stage-6-expert-model`) and every feature has dependency edges. Platform's own work sits in the `platform` group and in those stage groups. Work that belongs to `ctl` or `blueprint` is filed in their plans, not here. The `anomaly` group holds the telemetry work.

Groups outside the stages: `sharp` (three phases), `wham`, `ui-kits`, `studio`, and `blueprint`. None is on the shortest path to a paying customer (section 2). Their pick-order ranks are in "Pick order" below, and their CI coverage is part of "History: CI first". `fastenv-design` is the design phase of Stage 4, item 2.

Each stage names the customer outcome, the owning product for the gap, and the exit evidence. Stages are ordered by what unblocks the next stage, not by product ambition.

### Stage 0, now: consolidate and make the loop truthful

Owner: `platform`, `melt`, and `ctl`.

1. Done: `melt`, `platform`, `studio`, `ccsd`, and `wham` are imported with `git subtree add` and merged to `main`. The Chord contract is a top-level `chord`, with a symlink at `studio/chord`. Melt's remediation branch is merged. The Cargo workspaces are unified. `scripts/check-product-deps.py` and `scripts/check-licenses.py` run in CI. The old repositories are renamed with a `-moved` suffix, made private, and archived.
2. Create the monorepo forgectl plan by running the first `forgectl add-feature` from the monorepo root. There is no `init`. Add a `.forgectl.yaml` naming the workspace test command plus `bash platform/tests/git_roundtrip.sh` as the CI command. Create one group per product. Do not import anything from `ctl.plan`. See the two-instance rule in section 4.
3. Add the dependency lint and make it part of CI.
4. File the first three features: `melt-contribution-rule`, `melt-http-seam`, `loop-acceptance-one`.
5. Done 2 October 2026. `loop-acceptance-one` ran one documentation change through `workctl run --forge forgectl --vendor claude` in a sandbox. Do not use `workctl` here until every feature in ctl's `monorepo-consumer` group is built. Until then all work is tracked and executed through this repository's own forgectl plan, by hand.
6. Every gap hit in step 5 becomes a `ctl` feature. Seven are proposed in ctl's own plan, in the group `monorepo-consumer`, and promoted ahead of other ready work: `workspace-release-build`, `group-path-ownership`, `path-scoped-ci`, `sparse-group-worktrees`, `product-release-tags`, `sandboxed-cli-login`, and `consumer-first-gate`. Three dependency edges are recorded in the plan: `path-scoped-ci` and `sparse-group-worktrees` wait on `group-path-ownership`, and `product-release-tags` waits on `conditional-candidate-push`. Earlier candidates that ctl has since finished, `workctl-status` and `workctl-vendor-failover`, need no new feature. The unfinished flowd work, such as conditional candidate push and signed receipts, is already in ctl's plan.

Exit, revised: the forgectl-only loop is proven. The feature `ci-gates-script` went through claim, worktree, `sync-all`, `check-merge-ready`, and `merge-feature --no-push` on 1 October 2026, and trunk was pushed by hand. Its CI ran the fast gates in the confined CI image under a flowd daemon that runs as the developer's own user, so the evidence is advisory, not protected. The workctl exit test closed when `loop-acceptance-one` merged on 2 October 2026.

What the first run taught, and how to repeat it:

- **Config on trunk first.** The gate is pinned to trunk's CI definition, so `.forgectl.yaml` and `ci/Dockerfile` had to land on trunk in a bootstrap commit before any feature could pass. ctl's `consumer-first-gate` covers this.
- **Run from the main checkout.** `sync-all` run from a feature worktree records its pass under that branch's config, and `merge-feature` then refuses the feature. Run `sync-all` only from the main checkout, once trunk has the config.
- **flowd starts on demand.** CI runs through flowd. No service manager starts it. A client spawns the `flowd` on `PATH` when it needs the daemon, as `lazy-spawn.md` in ctl sections 2 and 3 describes. The daemon exits after 30 minutes idle. Never enable a `flowd.service` unit on this host.
- **Merge without pushing.** flowd's push key is unusable here, so use `merge-feature <id> --no-push` and push trunk with git.
- **Trunk setting.** `set-default-branch` needs a flowd client, so `trunk: 'main'` was written into `.forgectl.yaml` by hand.

### History: CI first, decided 17 October 2026

The pick order was replaced on 20 October 2026 (see "Pick order" below). This section stays as history.

Owner decision 17 October 2026: fix monorepo CI before product expansion, hosted acceptance, Blueprint cleanup, or FastEnv implementation. The `ci-first` group held the work, with negative priority ranks that put it ahead of every other eligible feature.

Done means:

- Postgres tests are isolated and reliable.
- Runtime and deploy tests run unprivileged.
- Container tests go through the Docker API proxy. CI runs with no root and no nested containers.
- A warm full run takes under 10 minutes, with no test weakened.
- Wham and Sharp tests run in CI, and a dependency audit gate runs.

One prerequisite stays. Platform's protected flowd migration waits on its ctl release. Evidence stays advisory until protected execution is proven.

**Full `forgectl run-ci` works again (19 October 2026).** `ci-green-run-and-manual-gate-exit` ended the temporary manual gate that ran from 18 October. Run `20261019T025842Z` was green: the full `ci` command, 24 steps in 591 s, with 1702 tests collected and 1697 executed, 1697 passed, 0 failed, and 5 ignored, across 169 test binaries. Every feature passes `forgectl run-ci` again. The cause of the long red stretch was a chain: an unpinned CI image, a prettier download in a lane with no egress, test images with no registry, and four tests that broke with the job's `TMPDIR` inside the workspace.

**Shared compile cache (`ci.rustc_cache`), proved 19 October 2026.** `.forgectl.yaml` turns on forgectl's content-addressed rustc cache (`monorepo-ci-under-10-min`; ctl's `docs/technical/universal-isolation.md`, "The content-addressed compile cache"). `forge-rustc-cache` sits beside `forgectl` on `PATH`, and every checkout shares one `rustc-store`. Two runs in two fresh worktrees, one after the other, both green with the full test counts: run `20261019T035419Z` took 707 s with 1314 compile hits and 340 misses (79% hits), and run `20261019T040815Z` took 623 s with 1643 hits and 11 misses (99% hits). The compile-bound steps got faster (`superfield smoke` 59 s to 12 s, the Git round trip 29 s to 10 s, clippy 47 s to 40 s). The total moved by about 84 s, because `cargo test` still takes about 520 s of the run, and that time is test execution, not compiling. Further speed needs test-time work, not more compile caching. If a run ever goes red from the cache, remove `rustc_cache: true` from `.forgectl.yaml` (read from trunk) and say why here.

**Cargo cache priming until ctl ships `docker-api-job-keeps-granted-egress`.** A docker_api job that holds the `network` grant should keep its egress network, but flowd drops it (ctl `crates/flowd/src/docker_api/wiring.rs:175-178` against `crates/sandbox/src/lib.rs:531`), so the job cannot reach crates.io. A crate that is not in the CI cargo cache fails the run with "Failed to connect to static.crates.io". After any `Cargo.lock` change, prime each cache slot (`p0` to `p2`) from the host with the CI image, as the developer's own uid:

```sh
cache=~/.local/state/forgectl/monorepo/cache/monorepo/unprofiled-nosecrets/ci
image=$(docker image ls --format '{{.Repository}}:{{.Tag}}' | grep -m1 '^forge-sandbox/')
for p in p0 p1 p2; do
  docker run --rm --user "$(id -u):$(id -g)" -e CARGO_HOME=/usr/local/cargo \
    -v "$cache/cargo-registry/_/$p:/usr/local/cargo/registry" \
    -v "$cache/cargo-git/_/$p:/usr/local/cargo/git" \
    -v "$PWD:/w:ro" -w /w --entrypoint cargo "$image" fetch --locked
done
```

Remove this section when a ctl build with that feature is the one on `PATH`.

Pick order, replanned 18 October 2026 and replaced 20 October 2026. The owner decision of 20 October 2026 replaces the 17 October 2026 order in which CI came first. One rank list holds the order, from first to last:

1. Melt, at rank 100.
2. Platform, at rank 200.
3. FastEnv, at rank 300.
4. CI, at rank 400.
5. Blueprint, at rank 500.
6. Chord, at rank 600.
7. Sharp, at rank 700.
8. `nexum-architecture-and-test-harness`, at rank 100000, between Sharp and Wham.
9. Wham, at rank 200000. Every unfinished Wham feature sits here, behind everything else in the plan.

A lower rank is picked first. The CI band still holds `wham-data-table`, which the Wham gate needs, and two fixes for flaky test hosts. They keep the CI rank.

Priority inheritance rule: a feature that blocks a higher-priority feature takes the blocked feature's rank. FastEnv gates Platform's Stage 4 acceptance. So `fastenv-open-decisions` sits at rank 198, and `fastenv-service-seam` and `fastenv-ebpf-program` sit at rank 199. All three run ahead of the rest of Platform. In the same way `melt-wham-demo-adapter` sits at rank 100 and `blueprint-deterministic-evaluator` sits at rank 190.

Owner decision 20 October 2026, recorded here. The order above is the only pick order. Three blockers were settled from canon:

- FastEnv OD-1 to OD-4 are decided in `crates/fastenv/docs/migration-note.md`.
- The Chord-to-Wham renderer is Melt's adapter in `melt/examples/wham-demo`. The feature is `melt-wham-demo-adapter`, at rank 100. `platform-app-hosting-acceptance` depends on it, and `platform-expert-model` follows.
- `platform-blueprint-audit` depends on `blueprint-deterministic-evaluator` (rank 190). Blueprint has no evaluator and no release tag, so the audit cannot pin a release yet.

Still waiting on others, re-checked 22 October 2026:

- `platform-ci-on-flowd`, then `platform-tasks-ci-acceptance`, wait for an operator to install protected flowd on this host. ctl shipped flowd v2 in v0.10.1: signed receipts, protected push, runtime supervision, and the protected install with its clean-VM test. The protected profile is a separate-uid system install, `scripts/install-flowd.sh --system --reason "<why>"` in ctl, and it needs root. A same-user flowd yields only developer receipts, which never satisfy a protected gate.
- `monorepo-nightly-evals-and-release-publish` waits for two secrets in flowd's secrets directory: the eval model API key and the release upload credential. ctl's `ci-scheduled-and-tag-triggered-runs` shipped in v0.10.1.
- `platform-blueprint-audit`, then `platform-expert-model`, wait for Blueprint's deterministic evaluator and a Blueprint release tag. That work is in Blueprint's own plan.
- `fastenv-ebpf-program` waits for the owner to decide whether the optional `fastenv-ext-ebpf` tier is kept. Core FastEnv never loads BPF (`crates/fastenv/docs/prd.md` N-4), so `platform-tasks-ci-acceptance` no longer depends on it.

`melt-runtime-rootless` merged on 21 October 2026. Its rootless launcher tests are opt-in, listed in `ci/not-run-in-ci.tsv`.

The `blueprint-*` features had touchpoints in the Blueprint repository. All 22 are filed under the same ids in Blueprint's plan, and the copies here are closed as wontfix. `blueprint-deterministic-evaluator` stays open here as a tracker, because `platform-blueprint-audit` depends on it.

The node's flowd config pins `pgvector/pgvector:pg16` in `oci_registry.images` since 22 October 2026, so `nexum-architecture-and-test-harness` can run its database tests in CI.

### Running the loop unattended

Updated 2 October 2026. The `monorepo-consumer` features in ctl's plan are all built, so `workctl` may now drive this repository. One feature, `platform-discovery-document`, went from claim to a local merge through `workctl work` with CI and review passing. Evidence is advisory, because flowd runs under the developer's uid. At the time CI reported no test counts. It does since `ci-switch-to-ci-mode`, as section 4 describes under "What CI evidence covers". How to run it:

- **Binaries.** The loop runs `forgectl`, `workctl`, and `flowd` from `PATH`. Never run them from `~/superfield/ctl/target/release`, or from a build of `ctl/` in a checkout of this repository. A loop rebuilds those folders at will. In one session the binaries there moved from `018a8f1` to `d435a20`. Put the ctl binary folder and `~/.bun/bin` on the `PATH`. `source scripts/dev-env.sh` checks the binaries and sets `FORGECTL_BIN`.
- **flowd.** It runs only on demand, under the developer's own uid. It is the `flowd` on `PATH`, never ctl's own target folder. This host has no systemd unit for it and no linger. Its push key does not load, so it cannot push to GitHub. ctl ships two unit files, and this repository uses neither. The user unit is ctl's `scripts/flowd.service`. ctl's `scripts/install-flowd.sh` writes it to `~/.config/systemd/user/flowd.service`, with `ExecStart=%h/.local/bin/flowd`, and never enables it. The system unit is ctl's `scripts/flowd-system.service`. It runs `/usr/local/bin/flowd` as a `flowd` system user with `/etc/flowd/config.yaml`, and only `install-flowd.sh --profile protected` installs it, as root. Here a client spawns `~/.local/bin/flowd` itself ("flowd starts on demand" in Stage 0). Only an install changes the daemon. ctl's `scripts/install-release.sh` replaces `~/.local/bin/flowd`. A rebuild of ctl's target folder changes nothing here. A running daemon keeps its old build until it exits. `install-release.sh` then prints `systemctl --user restart flowd`, which does not apply on this host. Stop the old daemon instead ("Replace a stale flowd" in section 4).
- **flowd config is in the home directory, never in a root path.** This host runs flowd with `--config ~/.config/flowd/config.yaml`. Its policy, receipt key, push key, and secrets sit beside it. Its socket is `~/.local/state/flowd/run/flowd.sock`, and `~/.config/forgectl/config.yaml` points forgectl at it. Neither file lives under `/etc` or `/tmp`. Find the real path with `flowd --help`, never from an error message. ctl's docs and messages still name `/etc/flowd` for the system service, and that name is wrong on this host. The ctl feature `flowd-messages-name-loaded-config` fixes the messages. A grant needs `project: monorepo` as well as `step`, or flowd refuses to load the file. Reason: on 18 October 2026 forgectl's `docker_api` refusal named `/etc/flowd/config.yaml`, and the wrong path was repeated as fact.
- **Worktrees.** Every worktree lives under `~/tmp/superfield-worktrees/monorepo/`. `workctl work` creates `wt-<id>` there. Never create a worktree inside or beside the repository.
- **Login.** `workctl` reads `~/.claude/.credentials.json`. It is a symlink to the login under `~/.claude-lg`.
- **Flow.** `develop-feature` is a registered workctl flow that implements one feature to its acceptance criteria, runs `scripts/ci-gates.sh fast`, and commits. Its definition is `ci/workctl-flows/develop-feature.yaml`. Register it with `workctl flow register develop-feature --file ci/workctl-flows/develop-feature.yaml`.
- **Agents always run in a sandbox.** Owner decision 22 October 2026: `--no-sandbox` is retired, so no agent runs on the host unconfined. The plan's sandbox is set once from the main checkout, and `workctl sandbox show` prints it:

  ```sh
  image=$(bash ci/agent-sandbox/build.sh)
  workctl sandbox set --image "$image" --cargo-registry \
    --egress-host index.crates.io --egress-host static.crates.io \
    --egress-host registry.npmjs.org --egress-host github.com \
    --egress-host objects.githubusercontent.com --egress-host release-assets.githubusercontent.com \
    --egress-host api.anthropic.com --cpus 8 --memory 16g
  ```

  - **Image.** `ci/agent-sandbox/build.sh` builds ctl's `docker/claude-agent.Dockerfile` as `forge-agent-claude`: Claude Code 2.1.237, cargo, clippy, rustfmt, node, npm, and git. It then builds `ci/agent-sandbox/Dockerfile` on top as `monorepo-agent:bun-<version>`. That layer adds bun from its release zip, checked against the release's sha256, plus `rust-analyzer`. It also adds the pins the `fast` gate checks: python3-yaml, prettier, cargo-audit, and the advisory database. The script prints the image ID, and the sandbox is set to that ID, so a later build never changes it silently. On 22 October 2026 the ID is `sha256:453818db7b26f90f63e41933d07c152bd41f956653a8fede820c0e8adfcf4691`. The host toolchain is never mounted. Rebuild and set the sandbox again when `ci/bun.version`, `ci/prettier.version`, `ci/cargo-audit.version`, or `ci/advisory-db.rev` changes.
  - **Egress.** The container sits on an internal docker network. Its only way out is workctl's egress proxy, which allows the claude login's own hosts plus the list above: the crates.io index and downloads, the npm registry, GitHub and its release download hosts for bun, and the model API. Any other host gets a 403 from the proxy.
  - **Cargo.** `--cargo-registry` mounts the host's `~/.cargo/registry` read-only. A crate the host lacks is fetched through the crates.io hosts.
  - **Limits.** 8 cpus and 16g memory, above workctl's 2 cpu and 4g defaults, which cannot build the workspace. The pids limit stays at its default of 4096.
  - **Evidence, 22 October 2026 (`monorepo-agent-sandbox`).** One supervised `workctl work --feature strategy-record-blockers-22-oct` ran with no `--no-sandbox`. The agent ran as uid 1003 in the image above, on the internal network `forge-egress-531092b54df3a634`. Its reply was `DONE` after 486 s. workctl logged `sandbox import: strategy-record-blockers-22-oct -> e211f85`, then `ci=PASS` and `review=pass` for `e211f85e`. From inside that container, `https://index.crates.io/config.json` answered 200. `https://example.com` failed with `CONNECT tunnel failed, response 403`. With the proxy bypassed, `example.com` did not resolve, and `https://1.1.1.1` could not connect. The proxy also refused `mcp-proxy.anthropic.com` by name, and the agent ran on regardless. Evidence is advisory.

- **One feature.** `workctl work --feature <id> --vendor claude --flow develop-feature --sync --timeout 3600` claims the feature and creates its worktree. It drives the agent through `develop-feature` and commits on the feature branch. `--sync` then runs the CI gates in the CI image through flowd and records the result on the feature. The coordinator reads the agent's reply, runs `forgectl check-merge-ready <id>`, then `forgectl merge-feature <id> --no-push`.
- **Unattended run.** `workctl run --vendor claude --flow develop-feature --merge` run under a supervisor. workctl refuses `workctl run --no-sandbox` by name. The `gate` capability it needs comes from flowd's policy, not from `FORGECTL_CAPS` ("Capabilities" in section 4). Use `--limit N` for a bounded trial.
- **No host cargo test of the ctl workspace or forge-ci while a CI run is live.** Reason: a second flowd started by a ctl host test removed live CI containers on 10 October 2026. The stale-daemon refusal in the last item below closes that hole.
- **Keep disk above 40 GB.** Nothing collects cache partitions yet. When a branch merges, delete its cache partition and its worktree `target/` at once, through a container. Reason: the disk reached 100% on 11 October 2026 from 30 GB per-checkout partitions.
- **A parallel worker uses a private `CARGO_TARGET_DIR` and deletes it when done.** Reason: a shared target directory is the cause of the cross-branch artifact bug above, and a private one that is not deleted fills the disk.
- **Release tags: one per completed plan group.** The tag is `<group>/vYYYY.MM.DD`, cut with `forgectl release-tag` at the group's last green commit. flowd's policy must grant `release-tag`, and the gate refuses without that entry. The by-hand fallback is "Cutting a release tag" in ctl's `AGENTS.md`. Reason: a group's release is named by its tag, and the plan shows seven completed groups with no tag.
- **What ctl has fixed, promoted at v0.2.1.** forgectl refuses a stale daemon. An interrupted run is recorded as interrupted. flowd's idle-exit bug is fixed. The CI cache default is per checkout. A cache prune exists. ctl is not pinned (owner decision 14 October 2026). The loop uses the build on `PATH`, which on 18 October 2026 is forgectl 0.4.0 at `ecf6d47`, later than v0.2.1. So these workarounds can come out: the ban on a host ctl test during a live run, the manual deletion of cache partitions, and the rule to keep flowd's idle exit off. The rules on caught-up evidence and on lost runs stay.
- **Disk bounds.** `.forgectl.yaml` sets `ci.cache_budget_bytes` to 128 GiB and `ci.min_free_disk_bytes` to 4 GiB. The owner set 64 GiB on 12 October 2026 and raised it to 128 GiB on 14 October 2026 as a stopgap, because the cache held 62 GB and refused every CI run. The lasting fix is the ctl features superfield-build-cleanup and superfield-shared-compile-cache. The budget must cover one 7 GiB build directory per parallel checkout, so 12 GiB refused a fourth parallel run. They were unset, so ctl's 20 GiB defaults refused CI on a disk with 12 GiB free. One CI run wrote about 17 GiB when it ran nested Docker (a 7 GiB target plus the inner daemon's data), so keep at least that free before a run. Scratch and worktrees live under `~/tmp`, never under `/tmp` or another root directory.
- **Known gaps.** CI containers keep only stdout in forgectl's CI log. Trunk is pushed by hand because flowd's push key is unusable. Features that need an owner decision, such as `fastenv-open-decisions`, park as needs-operator.

### Stage 1: Platform becomes a Melt application

Owner: `melt`, then `platform`. Both are groups in the monorepo plan, so each item below is one feature that may touch both directories.

1. Decided 30 September 2026: Melt does not rewrite HTTP. Melt buys small transport libraries and owns the layers above them. This closes the first two owner decisions in Melt `docs/blockers.md` and unblocks the pending UX and DEPLOY rules. The concrete picks are:
   - External edge, HTTP/1.1 and HTTP/2: `hyper` with `rustls`. No Axum, no Tower. Melt writes its own thin router and middleware on top of `hyper`, because those layers are where Melt's auth, trace, and rate-limit rules live.
   - Internal service-to-service transport: QUIC over `quinn` with `rustls`. Every call between Platform, its workers, `flowd`, FastEnv, and CCSD-protocol adapters goes over QUIC streams with mutual TLS. HTTP stays at the customer edge and for `git-http-backend`.
   - Async runtime: `tokio`, because `hyper` and `quinn` require it and three Superfield servers already run on it. Melt's blocking crates keep their thread pools behind a small bridge until each is moved.
     Platform's Git ingress is the first consumer. It needs streaming bodies through `hyper` and a QUIC stream to the worker that runs `git-http-backend`.
2. Fill `melt-http` to the level Platform needs: router, bearer and ES256 auth middleware, streaming bodies, TLS termination, health endpoints. Add `melt-quic` for the internal transport: typed request and response frames, mutual TLS identity, and trace context on every stream. Lift the shape of `sf-serve` and `sf-auth` from the monorepo as the pattern.
3. Move Platform's repo registry and token check from `src/main.rs` onto `melt-pg`, `melt-data`, and `melt-auth`. Remove Axum from `Cargo.toml` only when the round trip passes on `melt-http`.
4. Land the Melt code-review remediation branch before the import in Stage 0, or import it as a feature branch and merge it through forgectl. Stop adding to that branch once the high findings and the manifest-cannot-start findings are closed. The remaining medium items become features in Melt's plan.

Exit: `bash platform/tests/git_roundtrip.sh` passes against a Platform binary that depends on Melt crates and not on Axum, with the API process reaching its Git worker over QUIC.

Exit met 1 October 2026 by `platform-on-melt` (merge `82ff9a0`). Its criteria are this exit. The evidence is advisory.

### Stage 2: agent onboarding and identity, M1

Owner: `ccsd`, then `melt`, then `platform`.

1. Done 8 October 2026: CCSD ships M0 and M1, the socket protocol and key create, sign, and inspect, with tests.
2. Melt adds a CCSD-protocol client inside `melt-cred` and challenge verification inside `melt-auth`.
3. Platform implements the pairing page, discovery document, claim challenge, and principal record. The signed CLI release is a Platform deliverable.
4. CCSD's key operations have shipped, so Platform builds no local key store. A claim may be called CCSD-backed only once it uses a CCSD-held key and the signed Superfield CLI release verifies.

Exit: a claimed agent authenticates with proof of possession. Replay, conflicting key, expired address, and lost-browser recovery are exercised.

Exit met 9 October 2026 by `platform-onboarding-acceptance`. The `stage-2-onboarding` group is complete. The evidence is advisory.

### Stage 3: billing and hosted ingress, M1B and M2

Owner: `platform`, with `melt` for the ledger and queue.

1. Price catalog and idempotent usage ledger on `melt-data` and `melt-queue`.
2. Pay-as-you-go checkout. Billing starts with a new user's first billable event. Only a customer who passes the anti-Sybil threshold may get the $10 advance. Everyone else always pays as they go. Collection, decided 8 October 2026: once spend passes $10, billable services answer `402 Payment Required` and route the human to the billing page, which collects the amount owed plus any new prepaid balance in one payment.
3. Tenant-scoped Git ingress on TLS with quotas, protected refs, audit, and backup. Deploy with `melt deploy` on `melt-runtime`. Melt does not target Kubernetes (owner decision, 9 October 2026). `melt deploy` waits on `melt-oci-launcher`, then `melt-manifests-deploy`.
4. Dave, the Superfield agent, decided 8 October 2026. The first Dave is a small set of skills over a cheap open-weights model from an external provider, such as DigitalOcean, OpenCode, or OpenRouter, behind an OpenAI-compatible API. He runs in onboarding and support modes. His first step with every customer is the Superfield Git remote, because Platform cannot inspect code it does not hold. Every reply is metered. His prompts carry no repository content and no secret.

Exit: a new user goes from claim to a billing decision, a Dave conversation, and a first push, with every step on the ledger. Cross-tenant denial, replayed billing that charges once, and restore from backup pass on deployed infrastructure. This is the release barrier for accepting customer code.

### Stage 4: CI and tasks as products, M3, M5, M6

Owner: `ctl` and `fastenv`.

1. `flowd` v2 served for real: signed receipts, protected conditional push, separate uid install. Platform's own CI moves onto it first.
2. FastEnv resumes from the monorepo crate, which is now the only copy. Settle OD-1 to OD-4, replace the placeholder eBPF program, and expose `fork`, `exec`, `diff`, `du` behind a service seam Platform can call.
   Owner decision 14 October 2026: FastEnv is always rootless. Docker and FastEnv are mutually exclusive CI isolation backends. A project uses exactly one, naming both is a config error, and the run record names the one used. Docker is the CI focus now. FastEnv is redesigned, not patched, so the `fastenv-design` group comes before any implementation. Owner decision 19 October 2026 (OD-5): the isolation strength is an admin grant given once by an operator per host, the fastenv host grant. Confinement alone was rejected. It is the fastenv backend's one admin dependency, as the docker daemon is docker's, under blueprint ARCH-P-006. A host without the grant is refused by name. `crates/fastenv/docs/prd.md` section 0 records it.
3. Platform service requests with stable IDs, SHA pinning, and idempotent retries.

Exit: a green result bound to SHA and workflow digest. An isolated task that completes, expires, and cannot reach another project.

### Stage 5: audit, hosting, and generated UI, M4, M7, M8

Owner: `blueprint`, `melt`, `studio`, `wham`.

1. Blueprint deterministic rule evaluation on a snapshot, with the pilot scenario set and lexical baseline from the Blueprint todo as the evidence source. The model tracks stay research until the false-allow gate passes.
2. Melt OCI launcher and Postgres provisioning for app hosting.
3. Pin `runtimeVersion` 1 of the Chord contract now inside the monorepo, and consume `chord-server-rs` as the validator pattern for Melt's UI crate. Run Vamp checks. Render with Wham after fixing its three ship stoppers.

### Stage 6: expert model, M9

Only after Stage 5 produces labelled audit data with training rights. Dave's engine moves from the external model onto the Blueprint agent runtime here.

## 6. Work in progress, folded in

The three continuation prompts in `~/superfield/.agents/` map onto the sequence as follows.

- **Platform todo (M0B bootstrap).** This is Stage 0 plus the start of Stage 1. Its step 3, initializing a Platform forgectl plan, becomes the monorepo plan instead. Its step 2, resolving the contribution-policy mismatch, is settled by section 3 above. Carry the sentence into Melt's docs as the first loop feature.
- **Melt code-review remediation.** This is Stage 1, item 4. Continue the batches, but set a stopping rule: close the high findings, the manifest findings, and `worker-3` as a real design fix. File the rest as plan features and merge. Do not let the branch grow past the point where Platform can pin it.
- **Blueprint vertical slice.** This is Stage 5, item 1. It can proceed in parallel because it has no dependency on Melt or ctl. Keep its runtime adapters out of Platform until a customer audit request exists.

Parallel work is allowed where the arrows in section 4 do not cross. Stage 0 and the Melt remediation may run together. CCSD M0 and the Blueprint slice may run together. Nothing in Stage 3 or later starts before Stage 1 exits.

## 7. Planning rule for every feature

The plan is the handoff between agents. What the next agent needs goes into feature criteria, test plans, handoffs, and dependency edges. Nobody writes todo or continuation files.

Every feature in the monorepo, `ctl`, or `blueprint` plan that Platform depends on answers five questions in its forgectl record, in the handoff:

1. Which Platform customer action and observable outcome does it serve?
2. Which part is Platform policy, which is reusable Melt behaviour, and which lower tool owns the missing capability?
3. Which other features, and which `ctl` tag, block it?
4. What end-to-end test proves it, including authority and failure behaviour?
5. Was the work executed through `workctl` and `flowd`, and was the evidence advisory or protected?

A feature that cannot answer question 5 with "protected" is not a release feature. It may still merge as advisory work, and its record says so.

## 8. What we refuse to do

- Claim the dogfood loop is active before Stage 0 exits.
- Claim CCSD-backed identity before CCSD has code and a verified CLI release.
- Depend on an unmerged branch as a release path. An untagged `ctl` build on `PATH` is allowed for a release, the same as for the loop (owner decision 18 October 2026).
- Open pull requests or issues on GitHub. The forge is `forgectl`; GitHub is a mirror.
- Add or extend GitHub Actions workflows. Owner rule 14 October 2026: forgectl CI through flowd is the only CI. `monorepo-remove-gh-actions` retired every one of them.
- Copy a sibling's stub into Platform or Melt to close a milestone.
- Rewrite TLS, cryptography, JSON, HTTP, QUIC, model inference, or another mature ubiquitous library. Buy small, own the layers above. "Buy versus build" in section 3 gives the reasons and the procedure.
- Frame JavaScript UI frameworks as the alternative to Wham. Wham is the starting point.
- Extend a review remediation branch indefinitely instead of merging and filing the remainder.

## Appendix: customer milestones

Platform's customer-facing milestones, merged here from the former `platform/docs/plan.md`. Each must be usable by itself. The stages in section 5 say in what order the upstream work unblocks them. M0B is Stage 0 and the start of Stage 1. M1 is Stage 2. M1B and M2 are Stage 3. M3, M5, and M6 are Stage 4. M4, M7, and M8 are Stage 5. M9 is Stage 6.

| Milestone                          | Deliverable                                                                                                                                                                              | Exit gate                                                                                                                                  |
| ---------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| M0 — local Git forge               | Create a bare repo; authenticated push and fetch on loopback; explicit development limits                                                                                                | End-to-end push and clone of the same commit; unauthorized access rejected                                                                 |
| M0B — engineering bootstrap        | Align Melt's framework role and upstream contribution rules; create Platform's forgectl plan; configure workctl and flowd; identify Melt migrations for the M0 Git prototype             | One small Platform change runs through plan, agent execution, CI evidence, and merge; its upstream and Platform revisions are recorded     |
| M1 — agent onboarding              | Browser installation key and deterministic pairing URL; agent discovery document; signed CLI release; CCSD key integration; one-time challenge claim; principal and recovery             | Claimed agent can authenticate with proof of possession; replay, conflicting key, expired address, and lost-browser recovery are exercised |
| M1B — usage billing                | Metered price catalog and idempotent ledger; pay-as-you-go checkout; anti-Sybil eligibility for a repayable advance of up to $10, and its acceptance; Dave, metered from the first reply | Replayed work bills once, no subscription charges exist, ineligible accounts can pay as they go, and accepted advances show amount owed    |
| M2 — hosted Git ingress            | Tenant identity, repo ACLs, TLS edge, streaming Git transport, quotas, durable audit, backup/restore, protected refs                                                                     | Cross-tenant denial, push/fetch recovery, and abuse/size tests on deployed infrastructure                                                  |
| M3 — projects and service requests | Stable IDs, source SHA pinning, idempotent audit/CI/task/deploy requests, status and artifacts                                                                                           | Retries do not duplicate work; every result resolves to exact source and policy versions                                                   |
| M4 — Blueprint audit               | Deterministic rule evaluation first; evidence viewer; agent-assisted review with grounded rule retrieval                                                                                 | A known fixture produces correct rule IDs and source locations; model findings are labeled and reproducible                                |
| M5 — CI and forge                  | `flowd` protected execution, `forgectl` plan/gates, stand-alone CI product path                                                                                                          | Green result tied to exact SHA and workflow digest; stale/replayed claims rejected                                                         |
| M6 — on-demand tasks               | FastEnv start/stop, resource limits, artifacts, CCSD grants, supported agent CLI images                                                                                                  | Isolated task completes, expires, and cannot reach another project or unauthorized secret                                                  |
| M7 — app hosting                   | OCI, Postgres, and FastEnv service modes; health, rollback, telemetry; Melt manifest                                                                                                     | Deployment survives restart, rolls back, and exposes tenant-scoped telemetry                                                               |
| M8 — generative company UI         | Versioned API and Chord catalogs, agent-authored specs, Vamp publication gate, role-scoped rendering                                                                                     | A company-specific surface passes schema, action, cross-actor, accessibility, and mobile/desktop checks; unprivileged actions fail         |
| M9 — expert model                  | Blueprint-derived distillation and evaluations, with explicit training rights                                                                                                            | Grounded answers cite versioned rules and pass architecture evaluation; tenant data policy verified                                        |

M0 is implemented only as a local development prototype. M1, M1B, and M2 are release barriers before accepting customer code at `superfield.co`. The M1 design cannot be claimed CCSD-backed until CCSD provides the key operation and a verified CLI release exists.
