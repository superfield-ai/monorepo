# Design documentation index

This index is the single entry point to the design documents. It assigns
exactly **one canonical owner** to every design topic, so a reader who wants
the contract for a topic opens that owner and not a search. Every document in
`docs/` is classified here, including the historical documents and why each
is kept. The order of work toward the goal is [`engineering-plan.md`](engineering-plan.md).

A document's status is a property of the document itself: each file carries a
`Status:` line near the top (an adoption date, or "proposal", or "definitive
specification") and documents that are superseded-for-behaviour say so and
name the winner. This index agrees with those lines and does not override
them; where the two disagree, the document's own status line wins.

## Status legend

| Status | Meaning |
|---|---|
| **Definitive / canonical** | The current contract for the behaviour it owns. Read this, and its amendments, before touching that behaviour. |
| **Adopted** | The decision was taken on the dated line; later documents may refine or implement it. |
| **Proposal** | Nothing is decided. The document describes options or a target, not current behaviour. |
| **Decision record** | A choice was made and recorded, including the alternatives rejected. Keep it: the record is the reason that later changes stay honest. |
| **Rationale** | Explains *why* a decision now located elsewhere was taken. The behaviour lives in the doc it points at, not here. |
| **Superseded** | A newer document wins for behaviour. This one is kept for its reasoning or its history, with a replacement link. |
| **Review record** | A dated, point-in-time audit. It describes the code at one commit, not a contract. |

## Canonical documents — one owner per topic

Each row is the **single canonical owner** of its design topic.

| Topic | Canonical owner | Status |
|---|---|---|
| Product requirements for ctl as a whole: goal, users, product-wide and per-tool requirements, success measures | [`prd.md`](prd.md) | proposal (2026-10-22) |
| Engineering plan: the goal and the ordered milestones that reach it, each with its features and exit test (live status is `forgectl show-plan`) | [`engineering-plan.md`](engineering-plan.md) | canonical |
| System architecture as built (components, data model, DAG, lifecycle, CLI, sandboxing) | [`architecture.md`](architecture.md) | canonical |
| Implementation evidence, proven gaps, production delivery order | [`architecture-status.md`](architecture-status.md) | canonical |
| The committed workctl development flow for this repo: registration, dry run, bounded work, host gates, promotion | [`workctl-development-flow.md`](workctl-development-flow.md) | adopted |
| Vendor credential sources: config file, file/vault/ccsd kinds, per-run fetched logins | [`technical/credential-sources.md`](technical/credential-sources.md) | decision record |
| flowd v2 transport, authority, durability and protected push (target contract) | [`flowd-transports.md`](flowd-transports.md) | revised proposal — target behaviour, not current daemon; amended 2026-10-09 to permit bounded namespaced context operations |
| flowd v2 single production carrier (gRPC over TLS) | [`flowd-transports-comparison.md`](flowd-transports-comparison.md) | decision record on top of `flowd-transports.md` |
| flowd daemon specification (protocol, gate authority, secrets, egress, install) | [`technical/daemon.md`](technical/daemon.md) | definitive |
| flowd daemon lifecycle (lazy spawn; amends `daemon.md` §9) | [`technical/lazy-spawn.md`](technical/lazy-spawn.md) | definitive |
| Universal isolation: one confinement policy for agents and CI | [`technical/universal-isolation.md`](technical/universal-isolation.md) | adopted |
| Flow DSL: one state machine for agent flows and CI workflows | [`technical/statemachine-dsl-unification.md`](technical/statemachine-dsl-unification.md) | adopted |
| Control flow for CI, agent graphs and runbooks: problem definition, past failures, requirements | [`technical/control-flow-problem-definition.md`](technical/control-flow-problem-definition.md) | proposal — problem statement and requirements; the design is [`technical/control-flow-design.md`](technical/control-flow-design.md) |
| Control flow design: one reducer, thin drivers, flowd as authority, and what was built | [`technical/control-flow-design.md`](technical/control-flow-design.md) | adopted, built 2026-11-10 |
| Plan store: the plan as a git repo, nodes as peers | [`technical/multimaster-forge.md`](technical/multimaster-forge.md) | adopted |
| Store formats: which format for which kind of state | [`technical/store-formats.md`](technical/store-formats.md) | decision record |
| CI cost accounting for the distributed fleet | [`technical/ci-cost-accounting.md`](technical/ci-cost-accounting.md) | canonical contract |
| Node OCI registry, optionally hosted by flowd, for CI jobs with no egress, docker and FastEnv | [`technical/ci-node-oci-registry.md`](technical/ci-node-oci-registry.md) | built 2026-10-18; follow-ups tracked in the plan |
| CI docker API proxy: docker-gated tests inside the sandboxed job | [`technical/ci-docker-proxy.md`](technical/ci-docker-proxy.md) | accepted design 2026-10-15, implemented by `ci-docker-test-lane` |
| Trace context through a run: the caller's `traceparent` into the job, the trace id into the run record | [`technical/trace-context.md`](technical/trace-context.md) | implemented by `docker-api-job-carries-trace-context` (2026-10-20); ctl is the carrier only, it links no OpenTelemetry crate |
| CI sandbox: unprivileged docker job first, fastenv later, never root | [`technical/ci-sandbox-backends.md`](technical/ci-sandbox-backends.md) | design |
| CI prefetch: fetch with the network, run the job without it | [`technical/ci-prefetch.md`](technical/ci-prefetch.md) | implemented |
| The sandboxed end-to-end release gate: what it proves, which lanes run it, and how a ctl release tag is refused without it | [`technical/sandboxed-run-gate.md`](technical/sandboxed-run-gate.md) | canonical contract (`ctl-sandboxed-run-e2e-gate`, 2026-10-22) |
| The context service hosted by flowd | [`technical/context-service.md`](technical/context-service.md) | implemented (`ctx-flowd-service`) |
| Control-plane budgets: enforced limits and measured numbers | [`technical/control-plane-budgets.md`](technical/control-plane-budgets.md) | implemented |
| One compile store for every host build | [`technical/rustc-cache.md`](technical/rustc-cache.md) | implemented |
| External dependencies outside Cargo (pinned versions) | [`dependencies.md`](dependencies.md) | canonical |
| Grouping vs. scheduling (post-MVP: separated labels from the merge queue) | [`technical/grouping-vs-scheduling.md`](technical/grouping-vs-scheduling.md) | proposal, nothing implemented |
| contextctl product scope (durable context, channels, knowledge governance, flowd-managed workflows) | [`technical/contextctl-requirements.md`](technical/contextctl-requirements.md) | proposal — broader target than the implemented assembler; peer of workctl; §17 maps R1–R10/O1–O9 to plan features (amended 2026-10-09) |
| contextctl target architecture (JSONL authority, channels, projections, durable operations and application profiles) | [`contextctl/architecture.md`](contextctl/architecture.md) | proposal — implementation design and explicit flowd extensions, not current behavior; §15 module boundaries (amended 2026-10-09) |
| The coding continuation evaluation, run on a real harness, model and repository workload | [`contextctl/continuation-coding-evaluation-real-run.md`](contextctl/continuation-coding-evaluation-real-run.md) | measured record (`ctx-continuation-evaluation-real-run`, 2026-10-21) — the two baselines only; the candidate arm was not run, so the release decision is `hold`. Rendered from the committed captures and checked byte for byte by `cargo test -p contextctl --test coding_profile_real_run` |

Where a canonical document points to a precise section for a subtopic, that
anchor is part of the contract. Code and ledger handoffs reference
`docs/technical/daemon.md`, `docs/technical/universal-isolation.md`,
`docs/technical/multimaster-forge.md`, `docs/technical/flowd.md` sections and
`docs/flowd-transports.md` sections; those paths and `#anchors` are stable and
must not be renamed or deleted.

## Historical documents — source-to-destination map

These documents are kept, but their **behavioural** authority has moved. Each
carries a banner pointing at its replacement and is listed here so no reader
mistakes it for the current contract.

| Source (kept) | Status | Destination (canonical) |
|---|---|---|
| [`technical/flowd.md`](technical/flowd.md) — original module-shaped design rationale | superseded for behaviour | [`technical/daemon.md`](technical/daemon.md) (its "Revision: flowd is a daemon" section) |
| [`technical/capability-grants.md`](technical/capability-grants.md) — why the self-settable capability variable was replaced | superseded for behaviour | [`technical/daemon.md`](technical/daemon.md) §2, §5.2, §7, §10 |
| [`technical/unix-data-store.md`](technical/unix-data-store.md) — why the store is the filesystem | rationale for a decision already taken | [`technical/multimaster-forge.md`](technical/multimaster-forge.md) §1, [`technical/store-formats.md`](technical/store-formats.md) |
| [`plan/phase2-ctl-plan.md`](plan/phase2-ctl-plan.md) — the 2026-09-16 delivery roadmap, its code review findings and evaluation design | rationale; its work list is superseded by the plan | [`engineering-plan.md`](engineering-plan.md) and `forgectl show-plan` |

## Research notes — evidence, not product contracts

| Research note | Date | Purpose |
|---|---|---|
| [`technical/ci-isolation-backends.md`](technical/ci-isolation-backends.md) | 2026-10-13 | Survey of docker versus fastenv as CI isolation backends; no adapter exists |
| [`technical/rust-footprint.md`](technical/rust-footprint.md) | 2026-10-11 | Measured cost of a Rust build on a machine, and how it is kept small |
| [`contextctl/algorithm-prior-art.md`](contextctl/algorithm-prior-art.md) | 2026-10-06 | Compares Hindsight, Mem0, Graphiti, OpenViking, GraphRAG, LightRAG and Hermes algorithms; identifies contextctl design and evaluation implications |

The following are **review records**, not contracts: dated point-in-time
audits whose findings feed `architecture-status.md` and the ledger but whose
text describes one commit, not the current system.

| Review record | Date | Purpose |
|---|---|---|
| [`code-reivew/20260917-134455-astra/`](code-reivew/20260917-134455-astra/README.md) | 2026-09-17 | Architecture and engineering design answers (the directory spelling `code-reivew` is intentional) |
| [`code-reviews/20260821-031024-code-review-codex.md`](code-reviews/20260821-031024-code-review-codex.md) | 2026-08-21 | Engineering implementation review of the pre-dogfooding codebase |
| [`code-reviews/20261006-contextctl-prd-adversarial-review.md`](code-reviews/20261006-contextctl-prd-adversarial-review.md) | 2026-10-06 | Adversarial review of contextctl product requirements at `957fdfc`; continuation, authority, freshness, and delivery gaps |
| [`code-reviews/20261007-contextctl-outcomes-adversarial-review.md`](code-reviews/20261007-contextctl-outcomes-adversarial-review.md) | 2026-10-07 | Adversarial review at `2f69299` of company knowledge improvement, large-product coding, and two-way customer support; missing feedback, applicability, adoption, and outcome gates |

## Reading the design

- Start at `ctl/README.md` (a tools overview), then this
  index, then [`engineering-plan.md`](engineering-plan.md) for the milestones,
  then [`architecture.md`](architecture.md) for the system as built.
- For one component's contract, open the canonical owner above and follow its
  own links. `architecture-status.md` is the evidence overlay: it records
  which boundaries are proven in code and which remain migration work, and it
  must accompany any production claim.
- A historical document is read for *why*; the link in its banner says where
  the behaviour lives.
