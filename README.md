# Superfield

<!-- SCOUT(docs-reconcile-canonical-documents-with-code) DOC: the paragraph below calls Superfield the on-prem Forge appliance of `docs/prd.md`; the appliance crates were removed on 2 November 2026 and the strategy sells a hosted Platform. Change it with the owner's PRD decision (rewrite, or retire with a pointer to `platform/docs/prd.md`), as must "The sections below describe the Forge" and "The product requirements in `docs/prd.md` still stand" further down. -->

**Superfield is a software-factory appliance — the Forge of [`docs/prd.md`](docs/prd.md): a self-contained system a company installs on infrastructure it controls, where AI agents run a continuous autonomous loop — planning, coding, testing, reviewing, deploying.**

It is built for companies with more than $10M in annual revenue that do not hire full-time engineers — a skeletal technical staff with a technical lead under whatever title (CIO, CTO, COO). The operational bar is IT-admin grade: administrable by the generalist who runs the company firewall and the Microsoft 365 tenant. Humans steer intent and approve **outcomes** — behavior demonstrations of completed changes, never code diffs; agents do the work.

> **Terminology.** Earlier drafts called Superfield an "Agent IDE." That term is retired; this README uses the PRD's vocabulary — **Forge** (the appliance), **Studio** (the control panel). See the [Glossary](#glossary).

---

## Repository layout

This repository is a monorepo with one Cargo workspace. The plan of record is [`docs/engineering-strategy.md`](docs/engineering-strategy.md). Work is tracked in the repository's own forgectl plan. GitHub is a backup mirror.

<!-- SCOUT(orphan-code-keep-or-delete-decisions) DOC: decision pending: the `studio/`, `wham/` and `crates/` (`nexum`, `sharp`) rows in the table below follow the keep, flag or delete decisions recorded in `docs/engineering-strategy.md`. -->

| Directory    | Purpose                                                                      |
| ------------ | ---------------------------------------------------------------------------- |
| `melt/`      | Application framework that owns its stack: HTTP, QUIC, data, auth, jobs      |
| `platform/`  | Hosted Superfield service. Closed source. First customer of Melt             |
| `ccsd/`      | Credential daemon: sealed secret store, execution proxy, approvals           |
| `chord/`     | Normative contract for server-driven UI                                      |
| `studio/`    | Chord server, client, and Vamp harness                                       |
| `wham/`      | GPU-rendered canvas forms UI in Rust and WebAssembly                         |
| `crates/`    | `nexum`, `sharp`, and `fastenv`                                              |
| `ctl/`       | `forgectl`, `workctl`, `flowd`, and `contextctl`: the forge and agent loop   |
| `blueprint/` | Architecture rules, their validator, and audit model research. Closed source |

**Licensing.** `platform/` and `blueprint/` are proprietary and unpublished. Every other product is MIT or Apache-2.0 at the licensee's option. See [`LICENSE.md`](LICENSE.md). No open product may depend on `platform/`, or copy Blueprint rule text.

<!-- SCOUT(docs-reconcile-canonical-documents-with-code) DOC: the sentence below names the on-prem appliance the owner's PRD decision retires; reword or drop it with the PRD decision. -->

The sections below describe the Forge, the on-prem appliance in `crates/`.

---

<!-- SCOUT(docs-reconcile-canonical-documents-with-code) DOC: this section says Superfield ships as a self-contained on-prem appliance, which was removed on 2 November 2026; rewrite or retire it with the owner's PRD decision. -->

## Phase 1 — The Appliance

Superfield ships as a self-contained **appliance**: a system that a company installs on infrastructure it controls — no cloud account and **no GitHub** (see `docs/technical-requirements.md`). The target install experience is an on-prem NAS/firewall appliance: a signed, checksummed release an IT generalist runs and administers through Studio. That installer is a **planned requirement, not yet shipped** — today the binary is built from source via the developer path below. The binary is the Forge described in [`docs/prd.md`](docs/prd.md): the knowledge base, project management, and CI orchestration in one process, backed by one store.

<!-- SCOUT(docs-reconcile-canonical-documents-with-code) DOC: in the table below, the `fastenv` row calls it "the appliance's own execution environment" (`docs/prd.md` §9), and the Company brain row reads pages with the removed `superfield` binary; correct both with the PRD decision. -->

| Layer             | What it does                                                                                                                                                                                                                                                                                    |
| ----------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Company brain** | One PostgreSQL store unifying the knowledge base, embeddings, project graph, and transactional record; its knowledge-graph component is **Nexum** (`crates/nexum`). Knowledge pages (`prd`, `architecture`, `plan`, `strategy`, `technical`, `project`) are read with `superfield page <name>`. |
| **fastenv**       | The appliance's own execution environment (`crates/fastenv`) for isolated workloads — no Kubernetes, Docker daemon, or k3s in the target state (`docs/prd.md` §9).                                                                                                                              |

> **Retired prototype.** An earlier TypeScript/Bun orchestrator drove the loop over GitHub issues/PRs and deployed via k3s. It was scaffolding to prove the loop and is **not** part of the appliance; GitHub is never required. Its internals remain only in git history, and are not documented as appliance architecture (`docs/architecture.md`).

## Phase 2 — Self-Improving App Platforms _(R&D)_

The retired prototype leaned on Git and GitHub as its delivery plane. Phase 2 is the R&D successor: it replaces that plane with infrastructure purpose-built for agent iteration speed (the appliance itself already requires no GitHub — see Phase 1):

| Component   | Repo                                           | Role                                                                                                  |
| ----------- | ---------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| **Sharp**   | `crates/sharp` (imported into this repository) | Agent-native VCS, backwards-compatible with Git. Branching-free change tracking at sub-second cadence |
| **FastEnv** | _(in active development — `crates/fastenv`)_   | Ultrafast container forking for sub-second CI inner loops — a fresh isolated env per test run         |

> **Nexum** names exactly one thing: the knowledge-graph component of the company brain inside the appliance (see Phase 1 and the [Glossary](#glossary)). An earlier Phase-2 use of the name for an external synthetic-corpus repo is retired (2026-07-02): nothing learned inside a customer's brain crosses into another customer's — there is no cross-customer flywheel. (Sovereignty is directional positioning, not an absolute: data-at-rest stays on-prem, while inference transits the model API via the partner — decided 2026-07-03.)

**The end goal: self-improving app platforms** — applications that continuously audit and improve themselves, with Superfield as the safe, observable, reversible runtime for autonomous self-modification.

## Glossary

| Term                           | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Forge / appliance / daemon** | One thing: the system the PRD describes, delivered through Melt and Platform (the `superfield` binary was removed on 2 November 2026). "Forge" is the PRD's name for it, "appliance" its delivery form, the daemon its supervised runtime.                                                                                                                                                                                          |
| **Studio / control panel**     | One surface: the control panel. The PRD says "control panel"; the routes say Studio. The `/studio/*` HTTP API of `crates/sf-serve` was removed on 2 November 2026; the browser UI in `packages/control` was retired, and Chord surfaces rendered by Wham replace it (`docs/engineering-strategy.md` section 3). Its primary mode (decided 2026-07-02) is batch review of completed candidate outcomes, not a live steering cockpit. |
| **Nexum**                      | The knowledge-graph component of the company brain (`crates/nexum`): documents, blocks, embeddings, page revisions. The brain is broader than Nexum — source code, change history, and validation results live in the `sharp`/`forge` schemas. Nexum has no other current meaning, and no data crosses between customers' brains.                                                                                                   |
| **Orchestrator**               | In the PRD, the CI job **orchestrator seed app** — the PRD's only bare use of the term; every other use must be qualified. Qualified uses here: the `orchestrator` schema and routes (daemon control); the retired TypeScript orchestrator (the prototype), whose `orchestrator/` directory is deleted.                                                                                                                             |
| **Sharp**                      | The agent-native, Git-backwards-compatible VCS (`crates/sharp`). Continuous export — source as a plain git tree plus a portable brain schema — is a ratified product guarantee (2026-07-02).                                                                                                                                                                                                                                        |

---

## Building from source

The `superfield` binary and the `sf-*` appliance crates behind it were removed on 2 November 2026 (`sf-remove-appliance-crates`). They remain in git history. `docs/engineering-strategy.md` section 3 records the decision. There is no `superfield` binary to build, install or run, and no release installer.

- A Linux host you control.
- A Rust toolchain (see `rust-version` in `Cargo.toml`).
- `cargo build` builds the workspace: `nexum`, `sharp`, `fastenv`, and the imported products (Melt, Platform, Anomaly, CCSD, Wham, ctl).

<!-- SCOUT(docs-reconcile-canonical-documents-with-code) DOC: the sentence below must follow the owner's PRD decision for `docs/prd.md`. -->

The product requirements in `docs/prd.md` still stand. They are delivered through Melt and Platform. See `docs/engineering-strategy.md` for the plan of record.

---

## Development

```bash
cargo build
cargo test
cargo clippy --all-targets
```

Before using `forgectl` or `workctl`, put ctl's `forgectl`, `workctl`, and `flowd` binaries on `PATH`. Their code is at `ctl/`, but the loop never runs a build of it from a checkout. ctl's install script installs them ("Running the loop unattended" in [`docs/engineering-strategy.md`](docs/engineering-strategy.md)). Then source the environment script. It checks the binaries and points `FORGECTL_BIN` at the one on `PATH`.

```bash
source scripts/dev-env.sh
```

## Structure

```
crates/
  nexum/         Knowledge graph — documents, blocks, embeddings, page revisions
  sharp/         Agent-native VCS and semantic-merge gate
  fastenv/       Appliance execution environment (workload isolation, no k3s)
docs/
  prd.md            Canonical product requirements
  technical-requirements.md  Required software, derived from the vision
  architecture.md   Technical design of the appliance substrate
```
