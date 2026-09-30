# CCSD engineering plan

**Baseline:** 28 September 2026. Documentation and six Rust crate stubs exist; all milestones below are **not started**. This file is the repository's engineering plan. It does not imply GitHub issues, assigned owners, or committed delivery dates. Each milestone needs an implementation owner when scheduled.

| Milestone | Dependencies | Deliverables | Completion evidence |
|---|---|---|---|
| M0 — Test harnesses first | None | Shared runner/observer, synthetic credentials, local API/DB/SSH/chain/identity fixtures, deterministic agent and transcript recorder, two-VM shard topology, A–E scenario contracts and deliberately unsafe controls | Harness self-validation detects known leaks/authorization failures; fixtures start/stop reliably; product cases correctly report unsupported; no claim of passing CCSD behavior; see [testing design](testing-design.md) |
| M1 — Local foundations | M0 harness baseline | Bounded/versioned IPC and message registry; authenticated local sessions; minimal typed development policy; single-writer journal; software sealing; signed local audit; lease/replay state; CLI import/inspect/revoke | P1/P3/P4/P7 development tests; malformed frames, identity fallback, crash recovery, tampered ciphertext/chain, policy/budget denial; storage engine rationale and golden protocol vectors |
| M2 — Working execution path | M1; ADR 0002 broker boundary | GitHub App sandbox issuance, isolated Linux proxy, per-run CA, destination constraints, explicit fallback, local revoke and actual provider expiry display | P2 plus real provider TTL/scope/revocation evidence; direct-egress bypass tests; no credential in child inputs or agent transcript/model traffic (suite E); audit persistence failure and core outage stop new proxy requests |
| M3 — Team authorization | M1; ADRs 0001/0004/0005; M2 before integrated release | Hardware approver CLI, roster enrollment, signed policy updates, Tier 2 ceremony/export binding, restore drills; AWS STS second provider contract spike | P5/P7; replay/concurrency/clock tests, real hardware M-of-N ceremony, missing-share refusal, independent crypto review, both provider contracts proven |
| M4 — Detection and lifecycle | M2; M3 for team policy changes | File/proxy source adapters, durable cursor/incident pipeline, local and remote revocation outcomes, manual rotation/canary workflow | P6/P8; encoding/rotation/backpressure fixtures, secret-free incidents, provider retirement failure and outstanding-lease tests |
| M5 — Hardened deployment | M2–M4 | Qualified operator seal backend, immutable off-host sink/verifier, isolation installation, verified/reproducible artifacts, remote SPIFFE/CI identity gateway if selected; independently provisioned vault shards | All applicable P1–P10 checks; two-host shard access/enrollment/recovery tests; sink/identity/key rotation failures, external freshness restore, independent security review, complete release evidence in CI policy |
| M6 — Extensions | Relevant earlier milestones and adapter design | Scheduled rotation, DB/SSH/typed transaction-signing adapters, shard migration, extra monitor/provider adapters, macOS convenience mode, optional MCP interface | Adapter/platform-specific coverage and explicit limits; no inherited Linux hardened claim |

## Scheduling and release gates

M0 is the first implementation work: build and validate the harnesses in [testing-design.md](testing-design.md), with the API/agent vertical slice first and all five scenario inventories before claiming M0 complete. These harnesses supply the acceptance contracts for the product driver. M1 protocol, peer identity, and audit work then proceeds without waiting for production SPIFFE or hardware decisions. A minimal policy is required before any real credential is released; full team mutation gates arrive in M3. M2 validates the primary user workflow before broad integrations. M3's provider contract spike can run alongside its approval work once M1 exists. M4 source mechanics can be developed independently using fixtures, but end-to-end revocation requires M2.

The development MVP is M1+M2 and must be labeled development-only. Team Tier 2 is unavailable until M3 hardware/security validation succeeds. Hardened deployment requires M5 evidence; incomplete optional remote identity keeps remote access disabled. M6 features ship individually with declared coverage. No milestone is complete because its design document exists.

## Cross-cutting implementation requirements

- Public symbols document preconditions, outputs, error modes, authority, concurrency/lifetime rules, secret ownership/zeroization, and links to PRD/ADR contracts.
- Every semantic change adds meaningful validation at the boundary it affects. Do not satisfy security requirements with implementation-mirroring tests or ignored core tests.
- Each planned service must declare its UID, sockets, filesystem/network access, durable state owner, health/degradation behavior, and shutdown cleanup.
- Attach reproducible evidence and review findings to milestone completion. Update the [review disposition](code-reviews/2026-09-18-200107-nemotron-3-ultra.md#current-disposition--28-september-2026) when implementation closes a gap.

## Explicit deferrals

Active-active/high-availability replication, cross-zone synchronization, arbitrary runtime plugins, automatic TUF updates, threshold operations without key reconstruction, full macOS isolation parity, and universal log-source coverage require separate designs. They are not hidden prerequisites of the Linux development MVP.

## Scenario support tracking

[Testing design](testing-design.md) defines suites A (applications), B (CI), C (developer operations), D (vault shards), and E (isolated agents). M0 builds the fixtures/contracts before implementation; each later capability is supported only when its real-product suite passes. M2 includes the E HTTP/bash no-key path. DB credential delivery, typed signing, CI OIDC, SSH issuance and shard enrollment/migration need their detailed adapter/protocol designs before enablement. An unsupported advanced suite does not fail the narrower development MVP, but blocks claiming that workflow is supported.

The testing design’s G-01–G-04 cases verify an integrated distribution, provider extensibility, cross-protocol coverage and consistent lifecycle operations. M0 defines their harness contracts; M2 proves the supported HTTP slice; the broader product claim requires the DB/SSH/signing and deployment suites. No milestone may require operators to assemble iron-proxy, Bitwarden or another credential-management product around CCSD.
