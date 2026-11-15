# CCSD validation and release policy

**Status:** required future checks, written 28 September 2026, status line updated 28 October 2026. Executable tests exist for the socket protocol, key operations, the runtime library and the proxy transport (`ccsd/crates/core/tests/`, `ccsd/crates/core/src/*_tests.rs`, `ccsd/crates/protocol/src/request/tests.rs`). They run in the repository's forgectl CI through `flowd` (`scripts/ci-gates.sh`); no GitHub Actions workflow runs, see `docs/engineering-strategy.md` section 4. The checks below beyond those tests remain a policy and implementation checklist, not a report of passing CI.

## Documentation changes

Documentation-only changes do not require Rust executable tests. Review internal links, schema/example consistency, requirement-to-plan traceability, and whether descriptions distinguish design targets from implemented behavior. Security claim changes must update the PRD, architecture, ADR, and review disposition that own them. External technical claims should cite primary specifications; do not turn product comparison claims into unsupported facts.

## Harness-first execution

Build M0 before daemon features, following [testing-design.md](testing-design.md). Separate harness self-validation from product acceptance: deliberately unsafe synthetic controls must fail exposure/authorization assertions, while missing CCSD capabilities report unsupported. A required unsupported scenario or missing platform capability blocks its support gate. Local fixture success cannot substitute for real-provider, hardware, or independent-host evidence. Suite E HTTP/bash secrecy is part of M2. Paid runs execute only reviewed code in a protected lane with dedicated provider limits; untrusted contributions use synthetic fixtures.

## Source changes

Before M1 is complete, add CI for formatting, compilation/linting, unit and integration tests, and bounded protocol/parser fuzz smoke tests. Pin a supported Rust toolchain and dependency lockfile. Fail when an expected core test suite collects no tests. Core logic tests must execute; only genuine unavailable external hardware/services may be excluded from ordinary CI, and exclusions must name a separate required validation job or release gate.

| Boundary | Required evidence |
|---|---|
| IPC / peer identity | Golden encodings, malformed/oversized/time-limited frames, identity substitution, advisory fallback, concurrency/resource exhaustion |
| Policy / leases | Deny-default matching, tier/scope/lifetime denial, durable budgets, provider/local expiry distinction, revocation races |
| Sealing / journal | Metadata binding, corruption, permission boundary, crash at commit points, backup rollback and recovery |
| Approval | Canonical bytes, distinct approvers, altered payload, expiry/clock rollback, stale epochs, concurrent replay and ambiguous external effects |
| Audit | Signature/chain edits, missing/internal records, tail rollback against an external checkpoint, unavailable sink, durable intent before release/forward |
| Execution | Real provider sandbox flow, no secret in child inputs, direct egress bypass attempts, TLS/redirect constraints, explicit fallback and exit cleanup |
| Monitoring / rotation | Encoded/boundary fixtures, false positives, cursors/rotation/backpressure, secret-free incidents, canary/retirement failures |
| Remote identity | SVID/bundle updates, wrong trust domain, expiry on persistent connections, gateway forgery, trust removal; CI issuer/audience/workflow/run validation when enabled |
| Vault shards | Independent keys/provider identities, cross-shard denial, wrong-host enrollment/unseal, host-compromise negative controls, fencing and restore |
| Agent commands | Useful bash/SDK operation with only opaque handles in sandbox; no true credential in transcripts/model input; no secret delivery fallback; endpoint reflection and egress bypass probes |

Isolation tests run on a Linux environment that actually supports the required UID/namespace/syscall controls. A mock asserting that a syscall would have been called is not containment evidence. Provider/hardware tests use disposable accounts/devices and must never expose production credentials in logs. Public API contract documentation is part of code review and docs linting, not satisfied by module descriptions alone.

## Release gates

Development releases require M0 harness validation and M1+M2 product evidence, an explicit development label, supported-provider limitations, license/notice files, pinned dependencies, SBOM/provenance, and verified artifact hashes/signatures. Workspace metadata declares `MIT OR Apache-2.0` and the license texts sit at the repository root; adding dependency notices is still open release work.

Team Tier 2 additionally requires qualified hardware signing/share protection, recovery drills, and independent review of canonicalization, quorum, and key reconstruction. Unsupported devices or missing evidence disable the feature.

Hardened releases additionally require a tested seal backend, independent immutable audit sink/verifier, signed policy/roster deployment, real isolation tests, two reproducible unsigned payload builds, and independent security review with no unresolved release-blocking findings. Optional remote mode needs the complete SPIFFE lifecycle tests. Operator documentation must identify key custody, retention period, recovery checkpoints, shutdown/failure behavior, and incident response.

Release signing identity/custody, build workflow files, chosen toolchain/dependency versions, and actual CI runs are M1/M5 implementation work. [ADR 0007](adr/0007-rotation-and-releases.md) specifies the release trust approach. Do not publish a hardened support claim on documentation review alone.

## M5 release evidence lane

The M5 suite `ccsd/scripts/m5-suite.sh` and the two-build check `ci/ccsd-repro-check.sh` are hand-run advisory evidence at the tier local two-process. No CI job runs either one. The M5 process tests also run one by one in the ordinary `ccsd-core` and `ccsd-audit` test selection, and none is in `ci/not-run-in-ci.tsv`. A pass is not a hardened release claim. The record is [m5-evidence-record.md](m5-evidence-record.md). A CI lane for both is the plan feature `ccsd-m5-ci-release-evidence-job`.
