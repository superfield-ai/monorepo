# Platform, execution and credentials review

Baseline: `e9ff9464`, 2 November 2026. Focused source review with three executed reproduction tests; no deployment acceptance. Locations below are relative to the repository root.

> **First-pass record.** Severities and remedies below are the first pass. The [finding index](findings.md) and the [README](README.md) carry the verified priorities, dispositions and remediation order, graded against the canonical requirements. Where they differ, those win.

## PLAT-01 — P1: CCSD sends credentials without TLS to HTTPS destinations on non-443 ports

**Evidence:** `ccsd/crates/core/src/proxy.rs:480` selects TLS solely with `port == 443`. At lines 510–516 every other port receives the reconstructed request directly through `TcpStream::write_all`. Both CONNECT and direct proxy paths call this function after `vreq.reconstruct(&config.secret)` (lines 295 and 378). No later TLS wrapping occurs in the plain branch.

The canonical parser accepts `https://api.example.test:8443/v1/chat`: `ccsd/crates/protocol/src/request.rs:1201` requires HTTPS absolute-form, while `Authority::parse` at line 1135 accepts explicit nonzero ports. Reconstruction includes the injected authorization header. Neither destination allowlisting nor configured CA roots forces the non-443 branch to encrypt.

**Trigger/impact:** An operator allows a legitimate HTTPS API on port 8443 and authorizes its request. The proxy transmits the credential as plaintext. A TLS upstream rejects the request, but an on-path observer can already read its credential. This requires an allowed destination; it does not grant arbitrary destination access. ADR 0008 step 3 requires upstream TLS validation. The library is not wired into the ordinary CCSD daemon, so exposure is conditional on its use.

**Verification:** An external harness linked the actual `ccsd-protocol` library. `https_8443_is_accepted_and_credential_injected` passed, confirming parsing, port 8443 and synthetic bearer reconstruction. The final plaintext write is source traced, not an executed transport interception.

**Remedy:** Carry the HTTPS requirement through forwarding and verify TLS on every supported HTTPS port; refuse unsupported transports before injecting credentials. Add a port-8443 TLS upstream test and plaintext observer defeat run. Confidence: high.

## PLAT-02 — P1: Snapshot admission buffers the expanded Git tree before checking its limit

**Evidence:** `platform/src/requests.rs:3356` invokes `git cat-file blob` with `output()`, collecting the entire blob. Lines 3368–3375 retain each complete blob in `file_contents`. The default 25 MiB snapshot limit is consulted only after the whole tree was read, at lines 3378–3387. Symlinks use the same retention pattern. `ls-tree` requests sizes but does not use them for an early bound.

**Trigger/impact:** A claimed tenant enables a service, passes payment admission where required, pushes a compressible large tree and submits work. Compressed Git object quotas (`platform/src/quota.rs:17`, default 1 GiB per repository) do not bound expanded content. One blob repeated under many paths is also buffered separately per path. The worker can run out of memory before returning its intended `413`, affecting other tenants. This is authenticated denial of service.

**Reachability:** `submit_op` resolves the agent's tenant and checks repository, service, concurrent requests and payment, then invokes materialization before writing the admitted request. Those gates do not bound the allocation inside materialization.

**Verification:** Source and allocation-order tracing; no large-memory attack executed. The extraction harness exercised this same function for small fixtures, not this attack.

**Remedy:** Preflight entry count and expanded sizes, enforce running bounds while streaming content, and avoid retaining all file bytes. Bound tree metadata and process time too. Test repeated-blob trees over the cap. Confidence: high.

## PLAT-03 — P2: Proxy treats one socket read as a complete HTTP request

**Evidence:** `ccsd/crates/core/src/proxy.rs:158` performs one TCP read and immediately classifies/parses it. After CONNECT, line 240 reads once from TLS and parses only those bytes. `request::parse_inner` requires a complete head/body and offers no incremental parsing contract. No loop finishes fragmented messages.

**Trigger/impact:** A supported client sends headers and body in separate writes/TLS records. The first read ends at the header and is refused as an incomplete request, closing before valid body bytes arrive. A split CONNECT prefix can also be misclassified. Valid traffic fails depending on segmentation.

**Verification:** `complete_request_passes_but_first_transport_fragment_is_rejected` passed against the actual canonical parser. The complete valid request passes; its head-only first fragment fails. The proxy's single-read behavior was source verified; full transport was not executed.

**Remedy:** Collect a bounded complete head and exact validated body framing with a deadline before canonical parsing. Preserve ambiguous-framing rejection. Test split CONNECT, headers and TLS body records. Confidence: high.

## PLAT-04 — P2: Accepted snapshots discard executable and symlink semantics

**Evidence:** `platform/src/requests.rs:152` records only path, size and digest. The materializer reads Git modes, accepts safe relative symlinks at lines 3305–3352, then writes every entry using `fs::write` at line 3428. No executable permissions or symlinks are restored. `platform/src/task_executor.rs:560` copies the changed representation into the source volume.

**Trigger/impact:** A repository contains executable `run.sh` and accepted symlink `alias -> run.sh`. A task receives a non-executable script and a regular file containing `run.sh`. Direct execution fails and code expecting the link reads incorrect contents. The documented regular-file-only restriction concerns task output collection; source admission explicitly accepts these Git entries.

**Verification:** `actual_snapshot_function_loses_executable_and_symlink_modes` passed, executing the extracted unchanged materializer against a real bare Git repository. It asserted loss of execute bits and conversion of the symlink to a regular file containing its target. Extraction used default quota/error shims; HTTP/database admission was not executed.

**Remedy:** Encode supported Git entry types/modes and restore them safely during staging, or explicitly refuse unsupported entries and document that boundary. Add an end-to-end task executing a script and reading an allowed link. Confidence: high.

## Verification record

Harness source is retained at `$HOME/tmp/platform-review-evidence/{Cargo.toml,src/lib.rs,src/snapshot.rs}`. The snapshot source copies production `SnapshotFile`, `SnapshotManifest` and `pin_and_materialize_snapshot`, adding imports; a quota shim supplies documented defaults and an error shim supplies status/error values. No repository implementation/test file changed.

Executed from the worktree root:

```sh
CARGO_TARGET_DIR="$HOME/tmp/platform-review-evidence/target" TMPDIR="$HOME/tmp" \
  cargo test --offline --manifest-path "$HOME/tmp/platform-review-evidence/Cargo.toml"
```

Result: **3 tests passed, 0 failed, 0 ignored**, plus an empty doc-test phase. An initial harness build missed the `dave` import; it was corrected before the passing run. Evidence is advisory developer-host execution, not full CI or product acceptance.

## Coverage, coherence and limitations

Read engineering strategy and Platform PRD, architecture, onboarding, billing and UI contracts. Focused tracing covered edge authentication/principal forwarding; worker Git handling; request admission/pinning; task source staging; backup placement; CCSD canonical request parsing, authorization and upstream forwarding, including ADRs 0008/0009 and core status.

Sampled FastEnv CI execution contracts, controller reservation/fencing interfaces and sender enforcement references; sampled Anomaly receiver credential/tenant stamping, exemplar filtering, PII scrubber and store validation/transactions. These samples do not establish absence of defects.

Useful boundaries exist: bootstrap credentials cannot mint agent authority, workers resolve tenants, Platform reaches FastEnv through Melt, CCSD describes unwired seams, and Anomaly stamps the credential's tenant. Snapshot semantics/resource accounting still fail across those boundaries. No blanket leanness finding is justified by the sample, and future/paused capabilities were not reported as broken implemented promises.

Not executed: Platform/Postgres integration, git_roundtrip, native provider jobs, privileged FastEnv/kernel/VM tests, full proxy transport, payment acceptance, hosted ingress, browser journeys, deployment/recovery or real credentials. Cryptographic internals, all migrations/endpoints, provider adapters, host policy and FastEnv containment primitives were not comprehensively audited.

## Follow-up: deeper authority, lifecycle, telemetry and billing review

The following adds focused tracing and executed evidence at the same baseline. The earlier limitations concerning whole-product and hosted acceptance still apply.

### PLAT-05 — P1: Restart can free FastEnv capacity before the old processes are confirmed dead

`crates/fastenv/src/recovery.rs:261` sends a cgroup kill and immediately transitions an incarnation to Exited/Failed. A kill request is asynchronous, as this module itself states at line 97. `crates/fastenv/src/reservations.rs:194` treats these terminal journal states as proof of `Liveness::Gone`. During server open, `wire_server.rs:783` releases their replica reservations and line 795 releases admission reservations; the later cgroup removal at line 808 ignores failure. The old cgroup can therefore still contain members when its capacity is available to a new job.

The deadline reconciliation path is stronger evidence of the same root cause: `wire_server.rs:3568` ignores both `Err` and `Ok(false)` from `kill_and_remove`, then unconditionally releases the ledger reservation and records Exited/Failed. `Ok(false)` explicitly means members outlived the cleanup grace. A failing kill has the same accounting outcome. This can overcommit the grant and falsely report a timed job terminated, even while an old process still holds resources. Trigger: restart with a dead leader and surviving descendants, or an unsupervised deadline whose cgroup cannot be emptied. This is a failure-path defect, not a claim every restart leaks processes.

Remedy: retain the charge and an Uncertain/cleanup-pending state until the cgroup is verified empty; treat failed/expired cleanup as unresolved. Make the inventory used to release reservations include unresolved cgroups. Add recovery tests with a probe whose kill succeeds but members remain, and whose cleanup returns false/error. Existing reservation tests prove the reservation library's supplied-record behavior; they do not validate that recovery supplied a truthful Gone record. Confidence: high from source tracing; no stuck-kernel-process reproduction was executed.

### PLAT-06 — P2: Span deduplication allows one tenant to suppress another tenant's span

`anomaly/crates/anomaly/src/store.rs:107` makes `(trace_id, span_id)` globally unique. Line 586 inserts with `on conflict (trace_id, span_id) do nothing`. Both IDs arrive in OTLP input, while authenticated tenant stamping affects only a separate column/resource field. If tenant A submits the same pair before B, B's valid insert is discarded although its token and attribution are correct. B's tenant-filtered read then cannot see that span. No cross-tenant read is needed for this integrity failure.

This affects shared tracing propagation/replay or an attacker who knows or controls IDs used by another tenant; it does not require guessing unrelated random IDs. `platform/src/telemetry.rs:25` already acknowledges the preemption caveat. This is a confirmed existing limitation, not a newly discovered undocumented promise. Tenant-safe query SQL does not fix tenant-unsafe write uniqueness.

Remedy: include tenant in the span primary key and conflict target, migrate existing databases deliberately, and update analysis/order keys as needed. Verify two authenticated tenants can retain the same trace/span IDs independently and retries remain idempotent within each tenant. Confidence: high from schema/write/query tracing; no actual Postgres collision reproduction was run. The recording-driver store tests do not enforce this database uniqueness constraint.

### PLAT-07 — P2: The log scrubber omits caller-controlled severity text

`anomaly/crates/anomaly/src/scrub.rs:567` scrubs a log's body, attributes and resource, then clones the remaining fields. `severity_text` is left untouched. `receiver.rs:926` accepts a supplied OTLP severity string and `model.rs:246` only checks it for NUL. `store.rs:597` persists that string verbatim, and trace/log reads return it. An email or credential accidentally placed in this field bypasses the stated rule that every text field is scrubbed before persistence.

A focused test linked the actual compiled Anomaly library and passed: a valid LogRow containing `ada@example.test` in both body and severity produced a redacted body and unchanged severity after `scrub_row`. No database was required to demonstrate the omission; persistence is source traced. Source: `$HOME/tmp/platform-review-evidence/anomaly_followup.rs`.

Remedy: scrub severity text too, or restrict it to a normalized severity vocabulary with an explicit fallback. Add an OTLP-to-store regression case that checks every textual field. Confidence: high, runtime reproduced at the scrubber boundary.

### Expanded inspected paths and contracts

- **FastEnv sender and tenant authority:** traced `service.rs:535` through bounded framed reading, kernel per-line credentials, pidfd sender pinning and `Conn::admit_sender`; `socket_grant.rs:799` verifies HMAC, service generation, enrolled principal/incarnation/cgroup/boot, revocation ancestry, policy fences and expiry on every request. `check_scope` at line 1331 resolves an incarnation's recorded principal/scope, while `authorize` checks images, endpoints, ingress, mounts, tiers and resource ceilings. Mutation charging runs atomically across the token ancestry. This is substantive source review backed by the 34 executed socket-grant tests, including actual process/socket descriptor transfer, changed/expired peers, sender changes mid-frame, revocation, and same-uid isolation. It does not prove all kernel containment layers.
- **FastEnv capacity and recovery:** traced reservation create/replay, epoch/generation fencing, operator ceilings, ancestry budget, persist-before-release and cleanup liveness (`reservations.rs:997`, `1174`, `1272`); followed journal process proof, cgroup reconciliation and server-open ledger reconciliation. Sixteen reservation tests passed, including restart fencing, stale controllers, persistence refusal, held phases and defeat tests. PLAT-05 records the integration gap between those libraries.
- **Anomaly ingestion/privacy:** traced receiver authentication before decode, compressed/decompressed limits, token-owned tenant stamping and store validation/scrubbing/transactions. Checked per-row savepoint fallback and metric label/exemplar filtering. Eight receiver tests passed over real local HTTP with a recording database driver, including token spoofing, malformed/gzip/media failures, protobuf/JSON, PII and store outage. Nine store-contract tests passed against a fake driver; they do not substitute for PostgreSQL constraints.
- **Anomaly reads:** traced tenant parameters on span/log queries, metrics series, error rollups, first-seen/daily/deployment queries and tenant prune SQL; role checks precede database access, and tenant callers cannot group by other tenants. Eight trace-query and fourteen metric tests passed against in-memory drivers. Platform resolves the live agent's tenant, checks project ownership, stamps collector scope, filters traces to project and includes tenant/project in log SQL (`platform/src/telemetry.rs:776`, `940`). The cross-tenant span uniqueness issue remains despite those read filters.
- **Platform identity/billing through Melt:** traced ES256 verification at the edge to live database tenant resolution (`edge.rs:principal_of`, `billing.rs:620`), retirement-aware sessions, browser cookie verification and the per-request billing-role plus unrevoked pairing check (`payments.rs:491`). The browser cookie has HttpOnly, SameSite=Strict and conditional Secure (`edge.rs:2258`). Usage admission resolves tenant from the agent, and queue drain records idempotently with a pinned price/version (`billing.rs:690`, `811`). Settlement verifies the provider signature, exact amount/currency and unique credit identity (`payments.rs:619`); the configured provider is the documented mock. These paths consume Melt token, challenge, queue and Postgres seams. Full browser, challenge races, payment-provider and transaction integration were source reviewed only; no claim of live payment adequacy is made.

### Additional executed checks

From the worktree root, with `TMPDIR=$HOME/tmp` and a private `CARGO_TARGET_DIR` for each group:

```sh
cargo test --offline -p anomaly --test otlp_receiver --test trace_query --test metrics --test store_contract
cargo test --offline -p fastenv --lib reservations::tests
cargo test --offline -p fastenv --test socket_grant
```

Results: **39 Anomaly tests passed; 16 FastEnv reservation tests passed; 34 socket-grant tests passed; one additional Anomaly scrubber reproduction passed.** Zero failed/ignored tests in those runs. Together with the earlier three harness tests this report has 93 executed passing tests. FastEnv's unit filter excluded 549 other tests. These are selected developer-host checks, with real sockets/processes where stated and recording/in-memory databases where stated; they are not the protected CI image or a whole-component audit.

This focused review now confirms seven findings, including a documented existing telemetry limitation, while leaving deployment readiness and unexamined surfaces unestablished.

## Independent verification and delivery qualification

Rechecked at full revision `e9ff94649812c1006965bc31faf8910bc24915da` on 2 November 2026. All seven findings remain supported; none is discarded. The following qualifications supersede any interpretation of their severity as proof of exposure in a deployed Platform installation.

| Finding | Verification verdict                                                                                                                                                                                   | Delivery consequence                                                                                                                                                                                                           |
| ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| PLAT-01 | Confirmed port-based plaintext branch in `proxy.rs:480–516`; canonical request contract permits explicit HTTPS ports. Repository references to `ProxyServer` are its library and transport tests.      | Block enabling this proxy with real credentials until fixed; do not claim the presently admitted native Platform path leaks credentials.                                                                                       |
| PLAT-02 | Confirmed: `submit_op` invokes materialization at `requests.rs:1507`; all expanded bytes are retained before the quota check at `:3378`. Payment/tenant checks precede it but do not bound memory.     | Direct Platform task/CI/deployment source-admission blocker. Enforce bounds before subprocess output and allocation, not just before writing.                                                                                  |
| PLAT-03 | Confirmed two single-read parsing entry points at `proxy.rs:158` and `:240`; canonical parser requires complete framing.                                                                               | Fix alongside PLAT-01 before proxy activation. Parser harness proves fragmentation sensitivity, not an end-to-end network failure.                                                                                             |
| PLAT-04 | Confirmed accepted Git modes collapse to regular files at `requests.rs:3428`; source task staging then propagates the changed representation.                                                          | Direct executable-source correctness blocker. Preserve semantics safely or reject unsupported source modes at admission.                                                                                                       |
| PLAT-05 | Confirmed independently in both recovery and deadline reconciliation. `kill_and_remove` result is ignored before release at `wire_server.rs:3568`; terminal journal liveness is used as proof of Gone. | Gate real FastEnv-backed execution on truthful cleanup/accounting; library reservation tests do not cover this producer-consumer failure.                                                                                      |
| PLAT-06 | Confirmed global database uniqueness and conflict target, already documented by Platform telemetry.                                                                                                    | Repair before a shared collector serves multiple mutually untrusted tenants. Current admitted Platform topology is one organization per host/domain; actual cross-organization exposure depends on collector/database sharing. |
| PLAT-07 | Confirmed unmodified `severity_text` through scrub, validation and store.                                                                                                                              | Fix before customer telemetry retention; test ingestion through persistence, not only the helper.                                                                                                                              |

The delivery qualifications follow `platform/docs/architecture.md:372–387`: the native v1 credential wire cannot carry the activation receipt, so a real credentialed job is prepared but never activated; fixture receipt evidence is explicitly distinguished. The hosting restriction is stated at `:522–550`. These restrictions lower current reachability, not confidence in the library defects or the need to fix them before expanding the advertised product.

### Suggested owning features and order

First-pass proposal. The [README](README.md) remediation table supersedes this order: it runs in the strategy's pick order, fixes PLAT-02 and PLAT-04 as one single-copy feature, refuses symlinks instead of restoring them, and replaces item 6 with the plain-HTML reference app.

1. **Bound immutable source admission** (Platform, PLAT-02). Touch `platform/src/requests.rs` and snapshot tests. Reject oversized expanded trees and metadata before allocation, including repeated-blob paths; prove bounded process/memory behavior and unchanged valid source admission.
2. **Preserve source execution semantics** (Platform, PLAT-04). Extend the snapshot representation and `platform/src/task_executor.rs` staging consistently. Depends on the source-admission contract in step 1; test execution of tracked executable scripts and reading accepted relative links, with escape rejection defeat cases. These can be one feature if changing the manifest once is simpler.
3. **Retain runtime charges until verified cleanup** (FastEnv, PLAT-05). Touch recovery, wire-server reconciliation and reservation integration tests. Can proceed independently of steps 1–2. Inject both cleanup errors and nonempty-after-kill states; assert capacity remains unavailable and status remains unresolved until verified empty. Required before native execution acceptance.
4. **Make retained customer telemetry tenant-safe and scrubbed** (Anomaly/Platform, PLAT-06/07). Two independently deliverable changes: normalize/scrub severity and test HTTP-to-store; then migrate span uniqueness to tenant scope and test real Postgres conflict behavior. Preserve legacy data and per-tenant retry idempotency. Tenant-key migration precedes shared-collector rollout.
5. **Secure and frame credential proxy transport** (CCSD, PLAT-01/03). Fix TLS independently of port and bounded incremental framing/deadlines, then execute a real local TLS upstream test on a non-443 port, plaintext capture refusal and fragmented CONNECT/body tests. This must precede delivery of the missing native receipt activation path; ordinary Platform delivery that continues refusing credentialed jobs need not wait on proxy enablement.
6. **Execute the admitted Melt/Platform customer journey** (integration evidence). After the applicable fixes, run source admission → task/deployment → termination → telemetry and billing on real database/native prerequisites, with supported credentials only. Keep fixture evidence explicitly separate. Existing deferred hosted/VM/provider capabilities require their own acceptance features; fixing these findings alone does not establish delivery readiness.

These are proposed development scopes and dependency advice, not newly created planner features or issue numbers. Melt should own reusable runtime/client contract changes; Platform should own its admission and orchestration adapters, rather than duplicating lower-level implementations.

Verification execution: reran the retained external harness using `CARGO_TARGET_DIR="$HOME/tmp/platform-review-reverify-target" TMPDIR="$HOME/tmp" cargo test --offline --manifest-path "$HOME/tmp/platform-review-evidence/Cargo.toml"`: **3 passed, 0 failed**, with the empty doc-test phase excluded. Re-executed the previously compiled actual-library Anomaly scrubber probe at `$HOME/tmp/platform-review-evidence/anomaly_followup`: **1 passed** (not rebuilt in this pass). These four reruns are additional executions of existing probes, not four new regressions or independent end-to-end acceptance cases. No additional finding established in this verification pass.
