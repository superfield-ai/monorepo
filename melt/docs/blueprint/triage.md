# What is left in the conformance ledger, and what it waits for

Counts are from `docs/blueprint/conformance.yaml` on 2026-09-29. `melt check` prints the live totals. This file says why the pending rules are pending, so the next person can pick a slice instead of rediscovering it.

| Domain | Done (framework, scaffold, lint) | Pending | What most of the pending ones wait for |
|---|---|---|---|
| UX | 0 | 118 | `melt-ui` and `melt-http`. Nothing renders yet. |
| DEPLOY | 8 | 93 | `melt-runtime`'s OCI launcher and `melt deploy` on it. Melt does not target Kubernetes (`docs/decisions.md`, 2026-10-09), so the manifest-level checks were removed and their rules went back to pending. Signing, short-lived rollout credentials, and human-only production rollout need the orchestration service. |
| PROCESS | 9 | 74 | GitHub itself (check names registered, ruleset applied, first PR, admin bypass tested), and human process evidence (PRD approval, plan audits, a session that resumed from `next-prompt.md`). None of it can be shown from inside the repo. |
| TEST | 5 | 63 | `melt-http` for interception and live recording, the scheduled fixture refresh, and the browser suites (Playwright and Chromium). |
| ENV | 10 | 59 | `melt-runtime` hosts to provision, break, and recover: provisioning, failover, monitoring, recovery drills, firewall checks. |
| DATA | 28 | 58 | Pseudonyms, differential privacy, retention, the journal, and the per-tenant rules. Most need the HTTP layer or a reference app. Some need an owner decision on whether the JSON Schema subset validator stays. |
| AUTH | 29 | 43 | Passkeys (WebAuthn), cookies, and the HTTP middleware. Support recovery with M-of-N approval. |
| WORKER | 20 | 42 | The API side of the worker protocol (needs `melt-http`), per-type SSE, and live network probing. |
| ARCH | 6 | 39 | Mostly rules about the blueprint's own stack shape (npm, workspaces, TypeScript). Many are `n/a` for Rust and need a note. Unused-dependency detection, a transitive audit, build time, and contract versioning are buildable. |
| IMAP | 20 | 21 | Threats and audit layers that need the reference app. TLS (`rustls`), IDLE, and per-mailbox concurrency are buildable. |
| OBS | 8 | 17 | A collector-free trace query API and the browser error endpoint (needs `melt-http`). |
| PRUNE | 14 | 12 | The CLI report, the annotation scan in CI, and the notice component (needs `melt-ui`). |
| ETL | 41 | 6 | Cross-store sinks. |
| TQ | 25 | 9 | The dispatch endpoint and SSE (need `melt-http`). |

## The owner decisions that unblock the most

1. **`melt-http`: hand-written or `hyper`.** It gates UX (118), most of TEST, the worker API, cookies and passkeys, the trace query API, and the dispatch endpoint. See `docs/blockers.md`.
2. **Async runtime: keep threads or adopt tokio.** It changes how the server and probes are written.
3. **Whether the blueprint's Node and TypeScript rules in ARCH, TEST, and UX are `n/a` for a Rust framework.** Marking them `n/a` needs a note per rule, and only the owner should decide which.

## Slices that need no decision

- TLS for the IMAP adapter (`melt-pg` already has it).
- IDLE for the IMAP adapter.
- `melt-oci-launcher`: `melt-runtime`'s own OCI launcher, with secret mounts, network policy, and health gates.
- Unused-dependency detection and a transitive dependency audit in `melt check`.
- `melt prune report` as a command, and the CI annotation scan.
- M-of-N support recovery in `melt-auth`.
- `melt-flow`: the flowd wire protocol is large (JCS canonical JSON, receipts, signed sessions), so it wants a design note before code.
