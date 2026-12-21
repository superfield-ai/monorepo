# CCSD product requirements

**Status:** proposed implementation baseline, updated 28 September 2026 and 2 October 2026. Since 25 October 2026 a development-only subset exists as a library, listed in the matrix in [architecture.md](architecture.md#implemented-runtime-subset-and-its-refusal-matrix); no capability below is supported for users yet. [Plan](plan.md) milestones determine when a capability can be claimed.

## 1. Problem and audience

Developers, CI operators, and security teams combine credential stores, environment injection, leak scanners, and manual rotation. Compromised tools and AI agents can misuse credentials granted to them. CCSD should reduce exposed root credentials, bound delegated authority, and make authorized operations attributable without a required hosted service.

CCSD is one integrated credential-management product across application, CI, developer, and agent workflows. It supplies its own vault, brokerage, execution integration, approvals, audit, and lifecycle management. Hermes is limited prior art, not the product scope: iron-proxy, Bitwarden, and other external credential-management products are not required components. Protocol/provider adapters extend a common policy and lifecycle model rather than requiring separate user-operated credential stacks.

Developers launch credentialed tools; security engineers define policy and participate in approvals; operators manage sealing, audit retention, incident response, and recovery. Team approval is a product requirement, even though the first development milestone uses one administrator.

## 2. Goals and acceptance criteria

These are release requirements, not current results. Test mappings and stage ownership are in [the plan](plan.md).

| ID | Requirement and observable acceptance criterion |
|---|---|
| P1 | Separate core and execution guard: a guard cannot read store files, obtain the KEK, or invoke root-export/sign-anything operations. Exercise denied requests and filesystem access in isolation tests. |
| P2 | Wire injection: a supported HTTP command succeeds without the provider credential in its arguments, environment, or supplied files. Proxy bypass and unauthorized destinations fail under the Linux isolation profile. |
| P3 | Bounded leases: record both local expiry and provider expiry; deny minting when provider lifetime/scope exceeds policy. Local revocation stops the next proxy authorization; provider revocation status is tracked separately. |
| P4 | Attribution and audit: every brokered authorization has a durable signed event before a credential is released or a request forwarded. Verification detects record edits, internal gaps, and rollback relative to an external checkpoint. |
| P5 | Approval: hardened policy changes, approver changes, re-tiering, recovery unseal, and every Tier 2 operation require distinct enrolled approvers signing the same request. Reject replay, stale policy, duplicate identities, changed payloads, and expired approval. |
| P6 | Leak response: registered file/proxy sources detect the agreed encoded fixtures, revoke attributable local leases, and create a durable incident. An unidentifiable pattern hit never claims that a particular vendor credential was revoked. |
| P7 | Recovery: a crash cannot silently reopen a consumed approval or revive a revoked local lease, including a denial issued while the journal or audit spool was unavailable ([ADR 0010](adr/0010-denial-durability-and-fencing.md), AR-05). A documented backup restore drill verifies policy, audit checkpoint, key recovery, fencing evidence for the old writer (AR-06), and unavailable-quorum behavior. |
| P8 | Operational transparency: report sealing mode, identity assurance, provider expiry, monitoring gaps, audit shipping lag, and fallback credential delivery. Do not label development mode hardened. |
| P9 | Independent vault shards: bind creation/enrollment to a signed manifest, use independent keys and upstream identities, deny cross-shard access, and demonstrate host-bound recovery on separate hosts. Same-host containers do not imply host-compromise containment. |
| P10 | Agent command secrecy: supported HTTP/bash operations succeed with only opaque session handles in the agent sandbox; real keys must not enter agent-visible files/process inputs, transcripts, model requests, or unauthorized remote destinations. Commands requiring a raw secret are unsupported in this strong mode until a typed broker exists. |

Containment applies to the configured permissions and trust boundaries. Neither a compromised core host nor an authorized malicious quorum is contained by ordinary process isolation. A released provider credential may be used directly until provider revocation or expiry; those uses are outside CCSD's complete audit visibility.

## 3. Delivery scope

| Stage | Included | Exit condition |
|---|---|---|
| Development MVP | Linux, local callers, software sealing, local audit, CLI import/exec/inspect/revoke, one real provider, explicit single-admin policy | P1–P4, the HTTP/bash portion of P10, and development portions of P7–P8 demonstrated on sandbox credentials |
| Team workflow | Quorum approval and Tier 2 ceremony, signed policy, second provider, file/proxy monitoring, manual rotation workflow | P5–P6 and quorum recovery tested; hardware compatibility and security review complete |
| Hardened deployment | Operator sealing backend, immutable off-host audit, remote identity if enabled, independently provisioned vault shards, isolated services, release verification | Production gates in CI policy and all applicable P1–P10 checks pass |
| Later extensions | DB/SSH and typed transaction-signing adapters, shard migration, automated provider rotation, additional log adapters, macOS convenience support, MCP guard | Separate adapter-specific acceptance evidence; no implied support from this list |

High availability with shared writable state, cross-zone replication, threshold signing, and arbitrary dynamic plugins require future designs and are excluded from these stages. One authoritative core owns each store. An operator-run copy of named Tier 0 static secrets from one store to another (`ccsd-ctl secret sync`, [ADR 0041](adr/0041-operator-run-secret-sync-between-stores.md)) is in scope: it runs only when an operator runs it, and it is not replication. A delegated store is in scope as a later extension (owner decision, 21 December 2026, [ADR 0042](adr/0042-delegated-stores-with-expiring-grants.md), specified and not built): it serves named vaults of Tier 0 static secrets of another store under a grant inside a delegation policy, and under a short lease that expires unless the granting store renews it. The granting store stays the only writer, so it is not replication either.

## 4. Secret tiers

| Tier | Intended use | Export and authorization |
|---|---|---|
| 0 — Local | Sandbox/static development credentials | Authorized human export is permitted. Agents receive proxy use; explicit process fallback is audited. No automatic expiry is promised for a static credential. |
| 1 — Leased | Roots used through CCSD without export: `derivative` roots that issue constrained expiring provider credentials, or `static` keys whose provider offers none | Root export is forbidden. Clients obtain use of derivatives, or brokered use of a static key through the trusted static-key broker under an explicit `brokered-static` policy rule ([ADR 0008](adr/0008-brokered-static-credentials.md), AR-02). A static key's non-revocable-copy exposure is always reported; it is never relabeled as expiring. |
| 2 — Ceremonial | Sensitive signing, recovery, or explicitly approved secret operations | Each operation requires quorum and the operation-scoped unseal ceremony. Export, if allowed by policy, binds the exact recipient and is inherently outside subsequent lease revocation. |

Tier is custody; **issuance capability** (`derivative` or `static`) is a separate attribute fixed at import from the provider adapter. Re-tiering, capability changes and all policy changes require quorum in team/hardened mode. Development single-admin policy is a visibly weaker bootstrap mode, restricted to Tier 0 and Tier 1 sandbox use; Tier 2 is disabled there. Switching to team mode requires an enrollment ceremony, not a configuration flag alone.

## 5. Workflows

- **Import:** an administrator supplies a local flat key/value file through the CLI's protected local channel. Validate paths and metadata, encrypt before commit, and audit names/versions without values. Do not delete the input implicitly or ingest values through command-line arguments. Synchronization with an external secret store is out of scope. Between two CCSD stores an administrator copies a named set of Tier 0 static secrets with one command run by hand or by a runbook ([ADR 0041](adr/0041-operator-run-secret-sync-between-stores.md)); automatic or daemon-driven sync stays out of scope.
- **Execution:** resolve identity, authorize path/action/scope, mint a provider derivative, persist grant and audit, then hand a lease to the isolated proxy. Inject only toward approved destinations. Unsupported TLS clients fail or use an explicitly authorized process fallback; do not silently downgrade.
- **Approval:** the CLI displays canonical request fields, exact proposed policy and semantic diff, requester identity assurance, and recent audit context. It collects signatures from enrolled independent devices. Notifications carry no approval authority. [ADR 0001](adr/0001-approval-protocol.md) defines expiry, enrollment, and retries.
- **Monitoring:** scan registered plaintext sources asynchronously; persist cursor and incident before acknowledging input. Local denial, remote revocation, and a rotation work item are distinct outcomes. No silent output rewriting or general host traffic interception.
- **Rotation:** an authorized operator stages a candidate, runs a bounded canary, switches new issuance, then retires the old root after the allowed overlap. Failures leave an explicit state; emergency retirement can cause outages. [ADR 0007](adr/0007-rotation-and-releases.md) defines this lifecycle.
- **Bootstrap/recovery:** generate a store identity and sealing material, enroll administrators, verify backups, and pin the initial policy. Team initialization requires the enrolled quorum. Loss of a required quorum or key fails closed; restoring old backups must not silently restore old authorization.

## 6. Deployment constraints

A single installable artifact may run multiple processes with different UIDs. No SaaS, orchestration system, or database server is mandatory for development. Local disk state and cryptographic libraries are required. Provider calls need network access; optional production integrations introduce their own operator dependencies.

Hardened profile requires an operator-managed seal backend, independent immutable audit retention, verified release artifacts, and validated Linux isolation. SPIFFE infrastructure is required only for the optional remote-caller profile. A local-only hardened installation can use local identities with enforceable OS policy. macOS cannot claim Linux isolation parity.

The core is networkless. Trusted provider and identity services have explicitly broader authority than disposable execution guards, described in [architecture](architecture.md). At-rest encryption and hardware sealing do not protect unsealed process memory from a compromised kernel.

## 7. Out of scope and limits

- General agent orchestration, centralized fleet secret distribution, and managed hosting. The operator-run copy of named Tier 0 entries between two stores ([ADR 0041](adr/0041-operator-run-secret-sync-between-stores.md)) is not fleet distribution: no daemon, schedule, listener or standing subscription runs it. One exception, by owner decision of 21 December 2026 ([ADR 0042](adr/0042-delegated-stores-with-expiring-grants.md), specified and not built): a relay renews the lease of a delegated store, and it can only keep alive what a delegation policy allows.
- General-purpose host TLS interception, inline leak scanning, model-vendor payload filtering, spend caps, and silent redaction. The opt-in credential injection proxy is explicitly in scope.
- Guaranteed immediate upstream revocation, universal minute-scale provider TTLs, complete attribution of direct upstream use, or guaranteed detection of paraphrased/unknown secrets.
- Automatic coverage of clipboard, history, editor, container, Kubernetes, and CI logs without an installed and tested source adapter.
- Claims that independent signatures prove different humans or that a self-reported hostname proves a separate device. Enrollment and operations supply those assurances.

## 8. Decisions and remaining validation

Build test harnesses before the daemon, as specified in [testing-design.md](testing-design.md): applications requiring database/API/signing credentials; protected CI jobs using paid services; developer SSH/provisioning; independently keyed host/container vault shards; and isolated agents running bash without receiving keys. The first draft defines scenario contracts and explicit weaker fallback paths. Detailed DB/SSH/signing, CI OIDC and shard-enrollment adapters need protocol review before support. Independent shard provisioning does not introduce automatic fleet secret synchronization. The one copy between stores is the operator-run `ccsd-ctl secret sync` of ADR 0041; automatic sync stays excluded.

The initial approver UI is CLI-based; notification transports are optional later work. The concrete proposed decisions live in the [ADR index](adr/README.md). Hardware suitability, provider integration behavior, crash consistency, and isolation require the evidence in [CI.md](CI.md). Unvalidated stages remain unavailable rather than bypassing a control.

## 9. Glossary

**KEK / DEK:** key-encryption key / per-secret data-encryption key. **AEAD:** authenticated encryption binding ciphertext to metadata. **Lease:** local authorization with an independently recorded upstream credential lifetime. **Quorum:** M distinct enrolled approvers from an N-member set. **SVID:** SPIFFE workload identity credential. **WORM:** retention that prevents overwriting/deleting acknowledged audit data within its configured retention period. **Guard:** disposable consumer of scoped leases. **Trusted service:** component whose compromise can affect authentication or provider issuance. **Wire injection:** adding credentials in the opt-in execution proxy rather than delivering them to the child.
