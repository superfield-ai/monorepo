# Architecture and engineering answers — Astra

2026-09-17. Proposed decisions for every topic raised in the conversation, written incrementally. Implementation remains unchanged, and the authoritative plan has not been reordered.

| Topic | Answer | Detailed design |
|---|---|---|
| Component boundaries | Keep forge facts, agent orchestration, privileged execution and context assembly distinct | [01](01-authority-and-production-contract.md), [06](06-harness-context-and-delivery.md) |
| Production v2 transport/libraries | Retain tonic/prost/rustls and one gRPC/TLS carrier; dedicated Ed25519 receipt verification | [01](01-authority-and-production-contract.md) |
| Budgets, limits, rotation, platform support | Proposed bounded profiles, staged trust rotation, portable clients with Linux executor qualification first | [01](01-authority-and-production-contract.md) |
| Durable operation storage | One authoritative admission record; rebuild indexes; propagate durability failures | [02](02-durability-lifecycle-and-evidence.md) |
| Provenance and protected merges | Authority-resolved manifests, whole attempts, exact candidate receipt, conditional ref update | [01](01-authority-and-production-contract.md), [02](02-durability-lifecycle-and-evidence.md) |
| Slot races, disconnects, orphaned runs | Atomic admission, durable disconnect recovery, independent watchdog and confirmed cleanup | [02](02-durability-lifecycle-and-evidence.md) |
| Refusal loops and observability | Durable parking with causal resumption; read-only status with explicit uncertainty | [02](02-durability-lifecycle-and-evidence.md) |
| Multi-node MVP | Single protected executor first; explicit enrolled fleet next; fence claims under partition | [03](03-fleet-grants-and-secrets.md) |
| Grant visibility/revoke-everywhere | Administrative inventory and acknowledged fan-out; freshness leases bound offline authority | [03](03-fleet-grants-and-secrets.md) |
| Secrets, uid, proxies and egress | Combined grant permission, authority-selected uid, distinct egress policy bindings, constrained secret delivery | [03](03-fleet-grants-and-secrets.md) |
| Sequential CI versus DAG | Sequential steps within private job attempts; parallel jobs with explicit artifact/evidence contracts | [04](04-workflow-engine-and-schema.md) |
| Mixed routed/scheduled flows | Keep existing prohibition; compose through nested flows | [04](04-workflow-engine-and-schema.md) |
| Evaluator ownership | Keep current single evaluator now; later extract pure shared flow model during engine consolidation | [04](04-workflow-engine-and-schema.md) |
| Interpolation and schema evolution | Honor adopted `${{ }}` subset; version executable schemas and convert legacy inputs | [04](04-workflow-engine-and-schema.md) |
| Groups and plan priority | Explicit feature rank; semantic groups; reporting rollups; explicit phase barriers and migration preview | [05](05-groups-priority-and-migration.md) |
| Vendor failover, restart, contextctl | Durable harness state and bounded fallback; deterministic context manifests in a later tool | [06](06-harness-context-and-delivery.md) |
| Installation, dogfood and delivery | Real protected installation and end-to-end fault/evaluation evidence before production claims | [06](06-harness-context-and-delivery.md) |

Read [00](00-scope-and-corrections.md) for corrections to the earlier answer: several apparently open choices were already decided, and some older lifecycle advice is superseded by v2. Each design distinguishes proposed behavior from observed code and includes acceptance cases.

[Evidence and validation](07-evidence-and-validation.md) records inspected implementation anchors and verification results.

Priority judgment: establishing trustworthy admission, execution and evidence is the most consequential work. Adding a transport, more parallel workers or another syntax cannot compensate for fabricated evidence or ambiguous recovery.
