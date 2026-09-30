# Delivery plan

Each milestone must be usable by itself. Implementations can advance independently after the shared project and identity model exists.

| Milestone | Deliverable | Exit gate |
|---|---|---|
| M0 — local Git forge | Create a bare repo; authenticated push and fetch on loopback; explicit development limits | End-to-end push and clone of the same commit; unauthorized access rejected |
| M1 — hosted Git ingress | Tenant identity, repo ACLs, TLS edge, streaming Git transport, quotas, durable audit, backup/restore, protected refs | Cross-tenant denial, push/fetch recovery, and abuse/size tests on deployed infrastructure |
| M2 — projects and service requests | Stable IDs, source SHA pinning, idempotent audit/CI/task/deploy requests, status and artifacts | Retries do not duplicate work; every result resolves to exact source and policy versions |
| M3 — Blueprint audit | Deterministic rule evaluation first; evidence viewer; agent-assisted review with grounded rule retrieval | A known fixture produces correct rule IDs and source locations; model findings are labeled and reproducible |
| M4 — CI and forge | `flowd` protected execution, `forgectl` plan/gates, stand-alone CI product path | Green result tied to exact SHA and workflow digest; stale/replayed claims rejected |
| M5 — on-demand tasks | FastEnv start/stop, resource limits, artifacts, CCSD grants | Isolated task completes, expires, and cannot reach another project or unauthorized secret |
| M6 — app hosting | OCI, Postgres, and FastEnv service modes; health, rollback, telemetry; Melt manifest | Deployment survives restart, rolls back, and exposes tenant-scoped telemetry |
| M7 — expert model | Blueprint-derived distillation and evaluations, with explicit training rights | Grounded answers cite versioned rules and pass architecture evaluation; tenant data policy verified |

Current implementation covers M0 only as a local development prototype. M1 is the release barrier before accepting customer code at `superfield.co`.
