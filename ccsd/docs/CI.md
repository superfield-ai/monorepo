# CCSD validation and release policy

**Status:** required future checks, written 28 September 2026, status line updated 28 October 2026. Executable tests exist for the socket protocol, key operations, the runtime library and the proxy transport (`ccsd/crates/core/tests/`, `ccsd/crates/core/src/*_tests.rs`, `ccsd/crates/protocol/src/request/tests.rs`). They run in the repository's forgectl CI through `flowd` (`scripts/ci-gates.sh`); no GitHub Actions workflow runs, see `docs/engineering-strategy.md` section 4. The M5 release evidence lane (mode `ccsd-evidence`) is below. The checks below beyond those tests remain a policy and implementation checklist, not a report of passing CI.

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

**Name:** `ccsd-evidence`, a mode of `scripts/ci-gates.sh`. **Tier:** advisory, at the evidence tier local two-process (ccsd/docs/m5-evidence-record.md). Feature `ccsd-m5-ci-release-evidence-job`.

```sh
bash scripts/ci-gates.sh ccsd-evidence      # from the repository root, in the CI image, as a non-root user
CCSD_EVIDENCE_DIR=/path/to/dir bash scripts/ci-gates.sh ccsd-evidence
```

What it runs, after the `fast` file checks every mode runs:

1. `ci/ccsd-repro-check.sh`: two release builds of the nine ccsd binaries and the `melt` program in two directories, a digest comparison, the `melt` SBOM against the package list of `melt-cli`, a signed manifest, and its verification by `ccsd-ctl` and by `melt cred ctl`. The build refuses a cargo feature on `ccsd-core` or `ccsd-audit` first.
2. `ccsd/scripts/m5-suite.sh`: the 29 M5 process-test steps.

Both always run, so one failure never hides the other. The lane exits non-zero if either failed.

**How it is declared.** The repository has no scheduler (owner decision of 25 October 2026: no nightly or scheduled run, `docs/engineering-strategy.md` section 4, "No backstop"), and the forgectl loop is paused. So the lane is an opt-in mode, like `wham`. It is in no forgectl profile and in no merge gate. A person starts it before a hardened release or after a change to a ccsd security path. It is not a pre-merge check.

**Records.** The lane writes them under `CCSD_EVIDENCE_DIR`. The default is `ccsd-evidence` under `CARGO_TARGET_DIR`, else a new temporary directory that the run keeps. The files are `repro-record.txt` (commit, date, PASS or FAIL, seconds), `repro.log`, `m5/record.txt` (one line per step and the final `RESULT` line, which names the tier and what is not proven) and one log per step in `m5/`. The run log prints both records. Publish the directory as the run's artifact: the lane has no upload step of its own, because the CI lane has no egress and the plan holds no artifact store. A host that runs it by hand keeps or copies the directory.

**Cost.** About 13 minutes on a warm build directory on the reference host: the two-build check about 1.5 to 5 minutes before it built `melt` (two release builds, which do not share the build directory), the M5 suite 388 to 457 seconds on two runs, and the `fast` file checks about 5 minutes. A cold build is longer. The suite needs no root and one UID. The two-build check with `melt` took 1090 s from an empty build directory on 23 December 2026, on the developer host with four cargo jobs, and its two build directories held 1.9G.

**Isolated-child cases: which hosts run them.** Five tests in `proxy_transport.rs` need the fastenv host grant, which is the installed `/usr/local/libexec/fastenv/fastenv-ns`. The suite looks for that file (`FASTENV_THROWAWAY_NS` names another path, as it does for the tests).

| Host | Launcher | What happens to the five tests |
| --- | --- | --- |
| This host (developer host, also the CI host), suite or lane run directly | installed | The suite runs them with `FASTENV_HOST_GRANT=1`. A launcher that cannot do the work fails them by name |
| The `monorepo-ci` image, including this lane run in it | not present | The suite prints `SKIPPED BY NAME` for each one |
| The ordinary CI lane in that image | not present | Not run, listed in `ci/not-run-in-ci.tsv` |
| Any other host with no launcher | not present | The suite prints `SKIPPED BY NAME` for each one |

A skip is not a pass. The suite exits 1 when it skipped a test, unless `M5_ADVISORY=1` is set. This lane is advisory evidence, so it sets `M5_ADVISORY=1`: it can pass in the CI image, and the `RESULT` line then counts the skipped tests and says they are not proven.

**What a pass means.** Both records say PASS: every M5 process test the suite did not list as `SKIPPED BY NAME` ran and passed, and two builds of the same tracked tree gave identical binary digests that the verifier accepted. It does not mean hardened release. The tier is local two-process: one host, one UID, software seal, fixtures. Real two-host, hardware, object-lock, SPIFFE and human review evidence are not covered.

**What a fail means.** A red `repro-record.txt` means a ccsd binary or `melt` is not reproducible, `melt.cdx.json` does not hold the closure of `melt-cli`, or a verifier refused the set: do not cut a release. A red suite step names the failing test in `m5/record.txt`. Neither blocks a merge, because the lane is advisory. File a plan feature for the cause. `RETRY=1` labels a pass on rerun FLAKY and still fails the suite.

**Defeat runs.** An `assert!(false)` in one M5 test turns the lane red (the record is in m5-evidence-record.md). The lane's first run on main was also red, with a real defect: `ccsd/scripts/repro-build.sh` listed every `[[bin]]`, including the test-only `ccsd-idgw-fixture` that needs a cargo feature, so the check had never passed since that fixture was added. The script now skips bins with `required-features`.

The M5 process tests also run one by one in the ordinary `ccsd-core` and `ccsd-audit` test selection. The exception is the five isolated-child tests in `proxy_transport.rs`: `ci/not-run-in-ci.tsv` lists all five as not run in CI, because the CI lane has no fastenv host grant (see [isolated-child cases](m5-evidence-record.md#isolated-child-cases)).
