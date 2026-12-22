# What is left in the conformance ledger, and what it waits for

Counts are from `docs/blueprint/conformance.yaml` on 2026-09-29. `melt check` prints the live totals. This file says why the pending rules are pending, and maps them to the post-replan plan. Authoritative review and conformance disposition is documented in [../code-review/2026-10-27-requirements-review-disposition.md](../code-review/2026-10-27-requirements-review-disposition.md).

| Domain | Done (framework, scaffold, lint) | Pending | What most of the pending ones wait for / Post-replan ownership |
|---|---|---|---|
| UX | 0 | 118 | Platform and Studio Vamp frontend surfaces (`platform-authorized-api-catalog`, `platform-surface-publication`). Melt provides headless validation and APIs. |
| DEPLOY | 8 | 93 | FastEnv native provider (`fastenv-seam-services`, `melt-runtime-fastenv-provider`) and Platform customer deploy executor (`platform-customer-deploy-executor`). Kubernetes manifests dropped per `docs/decisions.md` (2026-10-09). |
| PROCESS | 9 | 74 | GitHub repo governance, branch rulesets, and CI gates (`scripts/ci-gates.sh`). Retained as process inventory. |
| TEST | 5 | 63 | CI regression suites (`fastenv-ci-regression-coverage`, `runtime-grant-profile-release-evidence`) and browser/recording harnesses in `melt-test`. |
| ENV | 10 | 59 | FastEnv native container runtime (`fastenv-seam-services`, `fastenv-socket-sender-binding`). FastEnv is the monorepo container launcher per `docs/decisions.md` (2026-10-23). |
| DATA | 28 | 58 | Platform project enablement (`platform-projects-service-enablement`), customer telemetry retention, and sf-db migrations. |
| AUTH | 29 | 43 | Browser session cookies and passkeys closed in `melt-auth-browser-session-login` (2026-11-04). Support recovery recipient binding closed in `melt-support-recovery-recipient-binding` (2026-10-27). Platform owner/agent enrollment (`platform-owner-agent-enrollment`). |
| WORKER | 20 | 42 | Worker API transport closed in `melt-worker-api-transport`. Task scaling, capacity drain, and effect idempotency owned by `melt-scheduler` and `melt-task-effect-idempotency`. |
| ARCH | 6 | 39 | Enforced by `melt check` lints and product dependency boundaries (`scripts/check-product-deps.py`). |
| IMAP | 20 | 21 | IMAP is downstream of melt (`docs/decisions.md`, 2026-12-22). The 20 rules once met by the adapter are `n/a`. A downstream product that ingests mail owns the pending rules. |
| OBS | 8 | 17 | Direct-to-Postgres telemetry exporter in `melt-telemetry` per `docs/decisions.md` (2026-10-09). Customer telemetry queries mapped to `platform-customer-telemetry`. |
| PRUNE | 14 | 12 | Candidate reporting and CI annotation scans in `melt prune report` and `melt-data::prune`. |
| ETL | 41 | 6 | Stream ingestion and cross-store sinks in `melt-etl`. |
| TQ | 25 | 9 | Single-table Postgres task queue per `docs/decisions.md` (2026-10-09). Dispatch endpoints and SSE mapped to `melt-scheduler`. |

## Decided architectural choices

1. **`melt-http`: bought `hyper` and `tokio`.** Owner decision of 1 October 2026 in `docs/decisions.md`. Melt buys `hyper`, `quinn`, `rustls`, and `tokio`. Hand-written HTTP and TLS servers dropped.
2. **Container launcher: FastEnv is the monorepo launcher.** Owner decision of 23 October 2026 in `docs/decisions.md`. `melt-runtime` links FastEnv library and calls native service seam.
3. **M-of-N support recovery recipient binding.** Completed and verified in feature `melt-support-recovery-recipient-binding` (commit `dc6ed148`).
4. **Runbook operator authentication.** Completed and verified in feature `melt-runbook-operator-authentication` (commit `8db89997`). Cryptographic ES256 operator identity and envelope verification required.
