# The Superfield agent runtime architecture

Status: revised design proposal, 23 October 2026, incorporating the [adversarial review](../../code-reviews/2026-10-23-runtime-review-astra.md). The new contracts here are not implementation evidence. Chapter 2 records the existing code. Product direction remains in Melt's decisions, FastEnv's PRD and the engineering strategy; chapter 12 names the canonical updates required when implementation lands.

## What this is

Superfield and Melt target background compute that starts when needed, stays warm when justified, and releases resources when idle. fastenv is the one native container launcher. Melt, ctl and Platform are its clients. A shared service owns authorization, resources and observed process state. Melt adds deployment intent, health policy, scheduling and credential orchestration.

The service is a control plane with durable state. Requests carry immutable identity and replay information; callers can distinguish accepted work from completed work and unknown outcomes. Image integrity, caller authority, container isolation, credential use and business-effect idempotency are separate guarantees with separate tests.

## Coupling and scope

Melt links the independent fastenv, anomaly and CCSD client libraries to compose a complete workload start. The native backend speaks a versioned Unix socket protocol; an optional Docker backend implements only the profiles it can prove. One composed call cannot make those components' stores atomic, so the design specifies preparation, activation, cleanup and reconciliation explicitly.

Native core stays rootless. It refuses unsupported users, storage bounds, protocols and profiles instead of silently weakening them. The initial networking proposal provides explicit TCP relays; broader protocols and the org VM lifecycle require their own evidence. Existing consumers keep their working path until their actual compatibility and failure cases pass.

## Reading order

| Chapter                                                       | Contract                                                                    |
| ------------------------------------------------------------- | --------------------------------------------------------------------------- |
| [01 Premise and requirements](01-premise-and-requirements.md) | Owner requirements, supported profiles and measurable efficiency            |
| [02 What exists today](02-what-exists-today.md)               | Existing launchers, seam, queue worker, CCSD keys and gaps                  |
| [03 Architecture](03-architecture.md)                         | Ownership, rootless scope, trust domains and service lifetime               |
| [04 The fastenv service](04-fastenv-service.md)               | Identity, durable operations, recovery, quotas, volumes and image authority |
| [05 Providers](05-providers.md)                               | Versioned capability profiles, Docker refusals and deployment migration     |
| [06 The scheduler](06-scheduler.md)                           | Controller fencing, capacity, worker activity, drain and task effects       |
| [07 Credentials](07-credentials-ccsd.md)                      | Explicit delivery modes, prepared binding, activation, expiry and denial    |
| [08 Telemetry](08-telemetry-anomaly.md)                       | Verified attribution, bounded export, raw detection and redacted output     |
| [09 Security](09-security.md)                                 | Principal enrollment, grants, transfer semantics and actual network paths   |
| [10 ctl](10-ctl.md)                                           | CI/agent authority and cutover prerequisites                                |
| [11 Testing](11-testing.md)                                   | Profile acceptance, crash/attack matrix and full-path measurements          |
| [12 Roadmap](12-roadmap.md)                                   | Implementation dependencies, canonical destinations and consumer gates      |

## Review disposition

This table records where the design addresses each finding. It is not a claim that the fix is implemented or proven. The original review remains a record of its reviewed snapshot.

| Finding                | Design response                                                                                                 |
| ---------------------- | --------------------------------------------------------------------------------------------------------------- |
| R1 host hooks          | Chapter 4 refuses arbitrary host commands and defines service-owned cleanup                                     |
| R2 lifecycle/retry     | Chapter 4 separates request, service, generation and incarnation identities, with durable uncertain outcomes    |
| R3 recovery/revocation | Chapters 4 and 7 define journaling, adoption, event gaps, independent liveness and finite leases                |
| R4 network paths       | Chapter 9 specifies endpoint relays, queue/database/collector/ingress paths and capability refusals             |
| R5 identities          | Chapters 3 and 9 specify host/image mapping, socket enrollment, grant scope and connection transfer             |
| R6 binding race        | Chapter 7 holds application code behind a trusted barrier until durable binding and receipt validation          |
| R7 repeated effects    | Chapter 6 states at-least-once execution and requires destination-level deduplication/fencing                   |
| R8 scheduler races     | Chapter 6 defines controller epochs, atomic reservations, activity reports and claim/drain ordering             |
| R9 registry/cache      | Chapter 4 applies repository and caller authority to local/HTTP/cache paths and pins verified layers            |
| R10 secrets/logs       | Chapters 7 and 8 separate file/proxy modes and put monitored detection before public redaction                  |
| R11 shared bounds      | Chapter 4 adds aggregate admission, control-plane reserves, storage profiles and volume ownership               |
| R12 provider parity    | Chapter 5 defines required profiles and explicit refusals; chapter 11 distinguishes refusal evidence            |
| R13 performance        | Chapters 1, 6, 8 and 11 distinguish launch, readiness, useful work and shared idle costs                        |
| R14 scope/evidence     | Chapters 2 and 3 correct CCSD status and remove core root mode; chapter 12 gates cutover on applicable evidence |

## Canonical decision resolution

The `trusted` tier is rejected (owner decision of 25 October 2026, `crates/fastenv/docs/prd.md`). Native recursive containment is confirmed (owner decision of 23 October 2026; reconciled 27 October 2026, `crates/fastenv/docs/prd.md`): native nesting requires recursive hierarchical containment, descendant PID namespace, aggregated cgroup bounds, parent-owned lifetime, and independent non-escalation enforcement. Sibling placement (peer containers started beside a parent in the domain service) is explicitly distinct and never counts as native nesting acceptance. Claims that the confirmed containment requirement awaits a new owner answer are retired; engineering mechanism feasibility is left to the bounded prototype without weakening RL-1 through RL-9 or payload I-5. The unmerged branch a9800557/d6c6910c was re-reviewed and rejected: its self-described conservative sibling approval contradicted confirmed native containment and carried zero executed test evidence. The ctl agent sandbox migration is resolved: it is allowed only after CI parity, Docker stays the default, and it needs its own explicit switch (owner decision of 25 October 2026, chapter 10). Collector egress is resolved: it is always explicitly granted and never automatic (owner decision of 25 October 2026, chapter 8). The grant form is resolved: job-scoped signed tokens, never per-connection capabilities (owner decision of 25 October 2026, chapter 9). Until recorded otherwise, native core has no trusted fallback, egress is empty unless explicitly granted, and affected consumer cutovers remain gated. Work on independent contracts and prototypes can proceed.

## Where facts live

The general-container and Melt library-link direction is the confirmed 23 October direction. Stale no-link wording in the FastEnv and Melt canonical documents was reconciled by `fastenv-general-runtime-design`; any remaining instance is a defect, and it does not reopen that decision. The reconciled service identities, operation states, profile schema, responsibility boundaries and owner decision state are published in "Runtime contract, version 1" in `crates/fastenv/docs/service-seam.md`, with the Melt side in `melt/docs/design/runtime.md` and `deploy.md`. They are designs, not implementations. `scripts/check-runtime-contract.sh` compares those documents and fails on a restored root-core claim or a restored no-link sentence. Other product-specific contracts move to their owning documents listed in chapter 12 as features land. This folder then becomes the cross-product explanation and its chapters can shrink to pointers.
