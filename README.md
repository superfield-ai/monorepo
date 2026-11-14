# Superfield

**Superfield is a hosted software delivery and application runtime service, Platform ([`platform/docs/prd.md`](platform/docs/prd.md)): a customer's agent makes Superfield a Git remote and pushes to it, and AI agents run a continuous autonomous loop — planning, coding, testing, reviewing, deploying.**

It is built for companies with more than $10M in annual revenue that do not hire full-time engineers — a skeletal technical staff with a technical lead under whatever title (CIO, CTO, COO). The operational bar is IT-admin grade: administrable by the generalist who runs the company firewall and the Microsoft 365 tenant. Humans steer intent and approve **outcomes** — behavior demonstrations of completed changes, never code diffs; agents do the work.

> **Terminology.** Earlier drafts called Superfield an "Agent IDE" and later an on-prem "Forge" appliance. Both are retired (the appliance crates were removed on 2 November 2026). See the [Glossary](#glossary).

---

## Repository layout

This repository is a monorepo with one Cargo workspace. The plan of record is [`docs/engineering-strategy.md`](docs/engineering-strategy.md). Work is tracked in the repository's own forgectl plan. GitHub is a backup mirror.

| Directory    | Purpose                                                                      |
| ------------ | ---------------------------------------------------------------------------- |
| `melt/`      | Application framework that owns its stack: HTTP, QUIC, data, auth, jobs      |
| `platform/`  | Hosted Superfield service. Closed source. First customer of Melt             |
| `ccsd/`      | Credential daemon: sealed secret store, execution proxy, approvals           |
| `chord/`     | Normative contract for server-driven UI                                      |
| `studio/`    | Chord server, client, and Vamp harness                                       |
| `wham/`      | Research: GPU-rendered canvas forms UI, kept outside the default gates       |
| `crates/`    | `cdp-runner`, `nexum`, `sharp`, and `fastenv`                                |
| `ctl/`       | `forgectl`, `workctl`, `flowd`, and `contextctl`: the forge and agent loop   |
| `blueprint/` | Architecture rules, their validator, and audit model research. Closed source |

**Licensing.** `platform/` and `blueprint/` are proprietary and unpublished. Every other product is MIT or Apache-2.0 at the licensee's option. See [`LICENSE.md`](LICENSE.md). No open product may depend on `platform/`, or copy Blueprint rule text.

The sections below describe the hosted Platform and the libraries it builds on, following [`docs/engineering-strategy.md`](docs/engineering-strategy.md).

---

## Phase 1 — Hosted Platform

Superfield is delivered as a hosted service at `app.superfield.co`, built on Melt (`platform/`, `melt/`). It is not an on-prem appliance: the on-prem Forge and its `sf-*` crates were removed on 2 November 2026, and the requirements in [`platform/docs/prd.md`](platform/docs/prd.md) replace the old `docs/prd.md`. No production host is chosen yet and no customer can pay, so Platform is not yet released (`docs/engineering-strategy.md` section 5, Stage 3 "Exit not met").

| Layer        | What it does                                                                                                                                                                                      |
| ------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Platform** | The Git remote, onboarding, billing and the agent Dave (`platform/`).                                                                                                                             |
| **Melt**     | The application framework Platform runs on: HTTP, QUIC, data, auth, jobs, deploy (`melt/`).                                                                                                       |
| **fastenv**  | The execution environment for isolated tasks (`crates/fastenv`), with `melt-runtime` calling it as the one container launcher.                                                                    |
| **ccsd**     | The credential daemon for secrets and approvals (`ccsd/`).                                                                                                                                        |
| **Nexum**    | The knowledge-graph library (`crates/nexum`): documents, blocks, embeddings, page revisions. It has no consumer and is excluded from default builds and tests (owner decision, 14 November 2026). |

> **Retired prototype.** An earlier TypeScript/Bun orchestrator drove the loop over GitHub issues/PRs and deployed via k3s. It was scaffolding to prove the loop. Its internals remain only in git history (`docs/architecture.md`).

## Phase 2 — Self-Improving App Platforms _(R&D)_

The retired prototype leaned on Git and GitHub as its delivery plane. Phase 2 is the R&D successor: it replaces that plane with infrastructure purpose-built for agent iteration speed (Platform asks for no GitHub — see Phase 1):

| Component   | Repo                                           | Role                                                                                                  |
| ----------- | ---------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| **Sharp**   | `crates/sharp` (imported into this repository) | Agent-native VCS, backwards-compatible with Git. Branching-free change tracking at sub-second cadence |
| **FastEnv** | _(in active development — `crates/fastenv`)_   | Ultrafast container forking for sub-second CI inner loops — a fresh isolated env per test run         |

> **Nexum** names exactly one thing: the knowledge-graph library in `crates/nexum` (see the [Glossary](#glossary)). An earlier Phase-2 use of the name for an external synthetic-corpus repo is retired (2026-07-02): nothing learned inside a customer's brain crosses into another customer's — there is no cross-customer flywheel. (Sovereignty is directional positioning, not an absolute: data-at-rest stays on-prem, while inference transits the model API via the partner — decided 2026-07-03.)

**The end goal: self-improving app platforms** — applications that continuously audit and improve themselves, with Superfield as the safe, observable, reversible runtime for autonomous self-modification.

## Glossary

| Term                           | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                             |
| ------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Forge / appliance / daemon** | Retired terms for the on-prem system that `docs/prd.md` described. The `superfield` binary and the `sf-*` crates were removed on 2 November 2026. The product is now the hosted Platform (`platform/docs/prd.md`).                                                                                                                                                                                                                  |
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

`docs/prd.md` is retired. The product requirements are in `platform/docs/prd.md`. See `docs/engineering-strategy.md` for the plan of record.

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
  fastenv/       Execution environment (workload isolation, no k3s)
docs/
  prd.md            Retired; points at platform/docs/prd.md
  technical-requirements.md  Required software, derived from the vision
  architecture.md   Technical design of the removed appliance substrate (history)
```
