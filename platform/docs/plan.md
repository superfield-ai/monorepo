# Delivery plan

Each milestone must be usable by itself. Implementations can advance independently after the shared project and identity model exists.

| Milestone | Deliverable | Exit gate |
|---|---|---|
| M0 — local Git forge | Create a bare repo; authenticated push and fetch on loopback; explicit development limits | End-to-end push and clone of the same commit; unauthorized access rejected |
| M0B — engineering bootstrap | Align Melt's framework role and upstream contribution rules; create Platform's forgectl plan; configure workctl and flowd; identify Melt migrations for the M0 Git prototype | One small Platform change runs through plan, agent execution, CI evidence, and merge; its upstream and Platform revisions are recorded |
| M1 — agent onboarding | Browser installation key and deterministic pairing URL; agent discovery document; signed CLI release; CCSD key integration; one-time challenge claim; principal and recovery | Claimed agent can authenticate with proof of possession; replay, conflicting key, expired address, and lost-browser recovery are exercised |
| M1B — usage billing | Metered price catalog and idempotent ledger; pay-as-you-go checkout; optional $10 repayable advance eligibility and acceptance | Replayed work bills once, no subscription charges exist, ineligible accounts can pay as they go, and accepted advances show amount owed |
| M2 — hosted Git ingress | Tenant identity, repo ACLs, TLS edge, streaming Git transport, quotas, durable audit, backup/restore, protected refs | Cross-tenant denial, push/fetch recovery, and abuse/size tests on deployed infrastructure |
| M3 — projects and service requests | Stable IDs, source SHA pinning, idempotent audit/CI/task/deploy requests, status and artifacts | Retries do not duplicate work; every result resolves to exact source and policy versions |
| M4 — Blueprint audit | Deterministic rule evaluation first; evidence viewer; agent-assisted review with grounded rule retrieval | A known fixture produces correct rule IDs and source locations; model findings are labeled and reproducible |
| M5 — CI and forge | `flowd` protected execution, `forgectl` plan/gates, stand-alone CI product path | Green result tied to exact SHA and workflow digest; stale/replayed claims rejected |
| M6 — on-demand tasks | FastEnv start/stop, resource limits, artifacts, CCSD grants, supported agent CLI images | Isolated task completes, expires, and cannot reach another project or unauthorized secret |
| M7 — app hosting | OCI, Postgres, and FastEnv service modes; health, rollback, telemetry; Melt manifest | Deployment survives restart, rolls back, and exposes tenant-scoped telemetry |
| M8 — generative company UI | Versioned API and Chord catalogs, agent-authored specs, Vamp publication gate, role-scoped rendering | A company-specific surface passes schema, action, cross-actor, accessibility, and mobile/desktop checks; unprivileged actions fail |
| M9 — expert model | Blueprint-derived distillation and evaluations, with explicit training rights | Grounded answers cite versioned rules and pass architecture evaluation; tenant data policy verified |

Current implementation covers M0 only as a local development prototype. M0B establishes the [engineering strategy](../docs/engineering-strategy.md); M1, M1B, and M2 are release barriers before accepting customer code at `superfield.co`. The M1 design cannot be claimed CCSD-backed until CCSD provides the key operation and a verified CLI release exists.
