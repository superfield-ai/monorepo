# CCSD security design

**Status:** proposed design, revised 28 September 2026 and 2 October 2026. Since 25 October 2026 a development-only subset of the controls exists as a library, proven against in-process fixtures only, see the matrix in [architecture.md](architecture.md#implemented-runtime-subset-and-its-refusal-matrix); nothing is a hardened claim. [Architecture](architecture.md) owns component boundaries; [PRD](prd.md) owns scope. This document replaces the original proposal's absolute containment claims with explicit assumptions and residual risks.

## Threat model

Assume a caller or AI agent can execute arbitrary code as the developer, supply malicious requests, leak any credential it receives, and attack parsers. A disposable guard can also be compromised. Separate core/service UIDs and Linux isolation can contain those compromises only while the kernel, core, trusted provider broker, and identity gateway remain trustworthy.

A compromised core host can access active plaintext keys, alter authorization, impersonate services, and forge future audit events. Hardware sealing protects stored material under its backend policy; it does not make an unsealed core safe from root. Quorum and separately held shares protect a sealed Tier 2 key before a ceremony, but a compromised destination can steal material released during that ceremony. No ordinary process architecture satisfies the earlier claim that a rooted core can only spend previously leased credentials.

Enrolled approvers are assumed independent, their clients display the bytes actually signed, and enough approvers remain available. Distinct keys do not cryptographically prove distinct humans. A malicious quorum can approve malicious policy. Off-host audit retention and its verifier must have independent administration.

## Secret handling and tiers

[PRD §4](prd.md#4-secret-tiers) defines Local, Leased, and Ceremonial tiers. Tier 0 static credentials have no implied remote expiration. Tier 1 roots are encrypted at rest and may be decrypted inside core for typed provider authentication; they are not absent from core memory. Tier 2 requires per-operation approval and operation-scoped unsealing. Explicit approved export reveals the secret to its recipient and cannot be undone by revoking a lease.

[ADR 0005](adr/0005-sealing-and-recovery.md) specifies per-version encryption, the software backend, hardware/backend qualification, shared custody, migration, and recovery. Independent approval signatures and Shamir key shares serve different purposes. Commodity signing tokens are not assumed to store arbitrary Shamir shares or support threshold signing. Hardware compatibility is a release gate.

## Attacks, controls, and limits

| Attack | Proposed control | Remaining exposure |
|---|---|---|
| Same-UID agent compromise | Core on another UID, narrow policy, expiring derivatives, rate limits, session attribution | Attacker can exercise legitimately granted permissions; process identity alone cannot establish honest behavior |
| PID reuse / caller impersonation | Kernel peer identity, supported peer pidfd, bound sessions, enforced service identities | Fallback identity is advisory; pinning does not prevent exec, injection, or descriptor delegation |
| Stolen disk / backups | Envelope AEAD, backend sealing, separately held Tier 2 shares | Software development KEK is weaker; rollback and recovery need external checkpoints |
| Compromised core/kernel | Separate custody before Tier 2 unseal, immutable off-host history | Active keys, issued approvals, future decisions and audit signing are exposed |
| Execution guard exploit | Dedicated UID, restricted filesystem/syscalls/network, scoped derivatives | Held credentials plus additional requests within the guard's authorized session budget |
| Provider broker exploit | Narrow provider identities, typed core authentication, fixed endpoints, bounded issuer policies | Provider authentication can be broader than a single local lease; broker is trusted |
| Static-key broker exploit ([ADR 0008](adr/0008-brokered-static-credentials.md), AR-02) | Per-provider UID, session-bound release, per-request core authorization, non-revocable-copy exposure stated in audit and reports | Every static key released during its sessions is usable until upstream rotation; broker is trusted |
| Credential in child memory | Wire injection for supported HTTP clients; explicit fd-based fallback | Fallback credentials can be copied; guard can also copy injected credentials |
| Secret emitted in logs | Asynchronous fingerprints/pattern/entropy detection and attributable revocation | Delay, dropped/unsupported sources, false positives, and semantic paraphrases |
| Audit editing or truncation | Signed chain, independent checkpoints, immutable retained sink, verified receipts ([ADR 0011](adr/0011-audit-receipts.md), AR-07) | Unshipped tail and future forged events after core compromise; a compromised receipt issuer can falsely satisfy the retention deadline |
| Policy/approver tampering | Quorum over exact canonical bytes, exact target version and expected-state hash ([ADR 0001](adr/0001-approval-protocol.md), AR-03), durable epochs, incarnation and nonce state | Compromised core or quorum; restore without external freshness cannot prove latest state |
| Policy escape by over-asking | Rules apply by selectors only and combine by intersection ([ADR 0004](adr/0004-policy.md), AR-01) | A quorum can still approve a permissive policy |
| SSRF / upstream impersonation | Proxy destination/address constraints, TLS validation, redirect policy, isolated egress | Trusted roots/upstreams can be compromised; unrestricted protocols cannot be assumed safe |
| Request smuggling / parser disagreement | One validated request object drives authorization and reconstruction; ambiguity is rejected ([ADR 0009](adr/0009-proxy-request-contract.md), AR-04) | Adapters that declare streaming or body-selected operations extend the contract and must be reviewed |
| Insider abuse | Independent approver enrollment and exact operation display | Collusion, coerced approvals, and approved exports |
| Compromised dependent host of a delegated store ([ADR 0042](adr/0042-delegated-stores-with-expiring-grants.md), specified and not built) | Tier 0 static secrets only, values held in memory and never on disk, a short lease that must be renewed, revoke as a durable denial at the authority, rotation upstream | Every delegated secret while a lease is live, every copy it already released, and new entries added to a shared vault up to the policy's cap; the time bound rests on the dependent's own build and clock until attested release exists |
| Compromised authority core granting to an attacker's host (ADR 0042) | A quorum-signed delegation policy as the ceiling, a required recipients value that may list the allowed dependent keys, a sink receipt required for every policy and grant | By owner decision of 21 December 2026 no person signs each grant: the core can admit any host the policy allows, and the audit log only makes it visible. In the development form the core signs its own policy and nothing is logged for the dependent to check |
| Carrier or relay between two stores (ADR 0042) | Every frame signed, every value sealed to a one-time key the dependent signed, a nonce for each request, both incarnations checked | Dropped or delayed frames expire the dependent; grant IDs, store IDs and nonces are visible; a partitioned old authority can lease until its forwards are cut |
| Supply-chain compromise | Verified artifacts, provenance, SBOM, pinned dependencies, reproducibility gate | Compromised release trust roots/build dependencies; runtime verification does not defeat root. Built locally by [ADR 0028](adr/0028-reproducible-artifacts-and-signed-manifest.md); no real trust root or CI job yet |

## Local process isolation

Linux is the first hardened target. The installer must establish core and service UIDs, core-owned socket/store directories, no capabilities for guards, restricted mounts, no writable executable locations, and allowlisted network paths. Syscall profiles are derived from tested behavior. Failing to establish a required control aborts hardened startup; the program must not silently continue in development mode. Do not silently change global host sysctls; report and document prerequisites. [ADR 0030](adr/0030-isolation-install-and-hardened-startup.md) implements the check, the plan and the hardened start gate, with its limits.

Executable hashing must read the pinned executable object through a readable descriptor, not hash a pathname or attempt to read an O_PATH descriptor. Even a correct hash is only attribution evidence absent enforced anti-injection controls. Linux-specific mechanisms require runtime capability checks, not assumptions based only on a kernel version string.

| Control | Linux design target | macOS target |
|---|---|---|
| Dedicated core/service users | Required | Possible, separately validated |
| Syscall isolation | Tested seccomp allowlist | No seccomp parity; future sandbox design required |
| Network isolation | Namespaces and enforced egress rules | No namespace parity; convenience mode only until equivalent enforcement is demonstrated |
| Process identity | Kernel peer credentials; peer pidfd where supported | Platform peer credentials and optional code-signature evidence; no Linux pidfd claim |
| Restricted `/proc` and PID/mount namespaces | Required for process fallback | No direct parity |
| Memory locking, zeroization, no dumps | Required and checked | Platform-specific validation required |

This is a capability/design matrix, not an implementation checklist marked complete. macOS hardened support is not in the initial release scope. The macOS convenience mode (plan M6) is the daemon's development profile with `LOCAL_PEERCRED` peer identity and the software seal. It prints that it is development convenience, and `--profile hardened` and the flags that need Linux isolation are refused by name there (`architecture.md`, "macOS convenience mode").

## Approvals and recovery

[ADR 0001](adr/0001-approval-protocol.md) specifies deterministic request bytes, independent hardware-backed signatures, identity deduplication, expiry, policy/roster binding, and durable consumption before execution. CLI review is authoritative; notifications are untrusted hints. Separate-device enrollment is an operational control, not a hostname comparison.

A missing quorum denies the operation. A bounded local emergency freeze may deny access immediately as an `emergency_stop`; it becomes a `durable_revocation` only once written to the preallocated denial latch, and an unclean restart invalidates every active lease until a responder reconciles ([ADR 0010](adr/0010-denial-durability-and-fencing.md), AR-05). Resuming frozen access requires the normal authorization, and team/global resume requires quorum. Denying access must remain possible during audit/storage degradation, which is why the latch has its own preallocated space. Recovery onto another host cannot activate without fencing evidence for the old writer (AR-06). A successful ceremony does not authorize later requests or allow cached Tier 2 plaintext between operations.

## Execution, scanning, and revocation

The execution proxy is an opt-in credential injection path and is in scope. The leak monitor does not intercept general host traffic or scan inline. No component silently rewrites leaked output. [ADR 0006](adr/0006-monitoring.md) defines source cursors, bounded normalization, coverage gaps, incident handling, and backpressure.

Local expiry/revocation blocks the next managed authorization, not a token already copied to another process. Provider credentials may live longer than the local lease. [ADR 0002](adr/0002-derivative-credentials.md) records real provider TTL limits and requires explicit acceptance of that exposure. Audit covers brokered operations and detected incidents, not all direct upstream uses.

## Audit, outages, and incidents

Development audit is local and can be removed with the host. Hardened audit uses an immutable off-host sink with separately held verification checkpoints. Signatures detect modification; an independently known head detects tail rollback. Retention only protects acknowledged records for its configured lifetime. Shipping lag and capacity have finite fail-closed bounds in [architecture §5](architecture.md#5-audit-and-availability), measured against receipts core verifies itself rather than the shipper's word ([ADR 0011](adr/0011-audit-receipts.md)).

During core outage new proxy authorizations stop. Already forwarded requests may finish, and exported derivatives remain subject to provider expiry. During monitor outage coverage is degraded; mandatory-source policy can pause new work after its configured lag limit. During suspected core compromise, freeze external provider identities, isolate the host, retain the external audit history, and restore onto a trusted host with a new store incarnation and credentials, following the fencing state machine of ADR 0010. Reusing the old host without re-establishing trust does not restore containment.

## Validation obligations

Claims require executable evidence, provider sandbox tests, hardware qualification, and independent review before hardened release. [CI.md](CI.md) and [plan.md](plan.md) define gates. The [review disposition](code-reviews/2026-09-18-200107-nemotron-3-ultra.md#current-disposition--28-september-2026) and the [adversarial review disposition](code-reviews/2026-09-28-adversarial-design-review.md#current-disposition--2-october-2026) distinguish specification responses from open implementation work.


## Isolated agents and independent vault shards

[Testing design](testing-design.md) specifies strong-mode agent tests where arbitrary sandbox bash sees only opaque run handles. The proxy and its private material must be outside that privilege domain; supported upstream operations must not reflect injected credentials. Agent-controlled code that receives a password through a file descriptor can still reveal it, so that fallback does not meet the no-key agent contract. A copied handle is still bounded proxy authority; test session binding, egress and misuse rather than calling it harmless.

Shard isolation is the union of cryptographic, host, custody and upstream permission boundaries. Independent KEKs on the same compromised host do not contain host root. Separate host/backend/provider identities are required for that claim. Suite D tests creation, enrollment, cross-shard access, replay, restore and a same-host negative control; suite E tests credential absence in commands, outputs, agent transcripts and model traffic. These proposed extensions remain subject to dedicated protocol review before implementation support.

A delegated store ([ADR 0042](adr/0042-delegated-stores-with-expiring-grants.md), specified and not built) is not an independent shard. It shares custody of its shared vaults with the store that granted them, so the two blast radii join there. A delegated static secret is one upstream credential on two hosts, an explicit weakening. Only Tier 0 static secrets may be delegated, and a copy already released outlives the lease. Nothing bound to one store is copied to the other. Suite D's independence claims do not cover a shared vault, and the same protocol review applies before any of it is built.
