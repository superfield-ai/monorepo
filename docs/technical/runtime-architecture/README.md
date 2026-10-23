# The Superfield agent runtime architecture

Status: draft for owner review, 23 October 2026. Nothing in these chapters is built. Each chapter names what exists today and what it changes. Owner decisions are recorded where they belong: `melt/docs/decisions.md` (23 October 2026), `crates/fastenv/docs/prd.md` section 0, and `docs/engineering-strategy.md` section 3. This folder explains how those decisions become a system. It changes no direction on its own.

## What this is

Superfield and Melt are tools for a new kind of cloud software: pervasive background compute, run by agentic systems that start, stop, and loop on their own all day. The runtime is the part that starts, confines, measures, and stops that compute. It is one container runtime, fastenv, with Melt, ctl, and Platform as its clients.

## The coupling rule

Libraries are loose. Melt is fused. fastenv, anomaly, and CCSD each work alone, speak a protocol, and keep optional parts optional, such as fastenv's Docker backend. `melt-runtime` imports those libraries and couples them tightly on purpose: one start call pulls the image, mounts the credential, sets the trace, and records the tier. That fusion is the product. The looseness below it is what keeps each library honest and usable by ctl, Platform, and anyone else.

## Reading order

| Chapter                                                       | Question it answers                                                        |
| ------------------------------------------------------------- | -------------------------------------------------------------------------- |
| [01 Premise and requirements](01-premise-and-requirements.md) | What the owner asked for, and why                                          |
| [02 What exists today](02-what-exists-today.md)               | The engineering reality the design starts from                             |
| [03 Architecture](03-architecture.md)                         | The three layers, trust domains, sibling containers, tiers                 |
| [04 The fastenv service](04-fastenv-service.md)               | Core features and the seam contract                                        |
| [05 Providers](05-providers.md)                               | How Melt calls fastenv or Docker, and the fused contract                   |
| [06 The scheduler](06-scheduler.md)                           | On-demand workers from the task queue                                      |
| [07 Credentials](07-credentials-ccsd.md)                      | How CCSD, fastenv, and the caller share a secret without fastenv seeing it |
| [08 Telemetry](08-telemetry-anomaly.md)                       | Who emits what, through anomaly                                            |
| [09 Security](09-security.md)                                 | What is claimed, what is not, and the one new surface                      |
| [10 ctl](10-ctl.md)                                           | CI jobs, agent sandboxes, and the node registry                            |
| [11 Testing](11-testing.md)                                   | Conformance, tiers, defeat runs, and the efficiency bench                  |
| [12 Roadmap](12-roadmap.md)                                   | Order of work and the features to file                                     |

## Decisions still open

Each is also listed in the chapter that needs it.

1. The `trusted` tier inside fastenv for hosts without the grant (chapter 3).
2. Sibling containers instead of nesting (chapter 3). Recorded as owner confirmation pending.
3. ctl's agent sandbox moving from Docker to fastenv after CI does (chapter 10).
4. The socket grant: per connection by caller identity, or a signed token flowd issues per job (chapter 9).
5. The one-destination default egress rule for the collector (chapter 8).

## Where facts live

A fact stated here that belongs to one product is also in that product's canonical document, and that document wins. fastenv's seam belongs in `crates/fastenv/docs/service-seam.md`. Melt's provider and scheduler belong in `melt/docs/design/`. ctl's backends belong in `ctl/docs/technical/`. When a feature in chapter 12 lands, its chapter here shrinks to a pointer.
