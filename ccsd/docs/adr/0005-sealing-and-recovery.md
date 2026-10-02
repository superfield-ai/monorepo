# ADR 0005: Sealing, shared custody, and recovery

**Status:** Proposed — cryptographic implementation and hardware qualification required.
**Date:** 2026-09-28
**Scope:** [PRD P5/P7](../prd.md), review finding 6.

## Context

Hardware signing does not imply arbitrary share storage or threshold signing support. At-rest protection does not prevent a rooted host from reading keys during a legitimate unseal. A backup can also restore obsolete approvals or policy unless freshness is checked externally.

## Decision

Use the envelope encryption layout in [architecture §2](../architecture.md#2-core-state-and-cryptography). The conceptual `SealBackend` contract provides `capabilities`, `seal(key, binding)`, `unseal(blob, binding, authorization)`, and `health`; binding includes store ID, store incarnation, key ID, epoch, and backend configuration digest. Return explicit unavailable, authorization-denied, invalid-binding, and corrupt-blob errors. No automatic fallback between backends. Buffers are zeroized, never logged, and bounded in lifetime. Backends must state whether key bytes return to process memory.

The first backend is a software KEK protected by core-owned filesystem permissions, for development only. It offers no protection from a user/root able to read both KEK and ciphertext. OS keychain convenience, TPM, Secure Enclave, and cloud KMS are later backend candidates; each requires a separate capability test and supported-platform record. Do not assume a Secure Enclave or token can directly implement every algorithm or arbitrary wrapping operation.

### Bootstrap

1. On a trusted host, generate a store ID, audit key, random KEKs, and initial policy/roster epochs using an OS CSPRNG.
2. In development mode, persist only the software-sealed layout with core-only permissions; disable Tier 2 and mark all audit events as development.
3. For team mode, enroll independent approvers under ADR 0001, sign the initial policy/roster, and provision a separately held Tier 2 wrapping key through the ceremony below.
4. Test decryption of a nonproduction fixture, verify signatures and backup restoration, and retain a signed manifest of store identity, key IDs, roster/policy hashes, and audit checkpoint. Hardened manifests/checkpoints are held off-host.

### Tier 2 shared custody

Generate a random 256-bit Tier 2 wrapping key on the trusted ceremony host and split it M-of-N with a reviewed Shamir implementation. Encrypt each indexed share separately for its custodian device using a qualified hardware-backed encryption/wrapping capability; store encrypted shares on custodian devices, not as a complete decryptable set on core. Signing keys and share-protection keys have distinct roles. If the selected hardware lacks a usable wrapping capability, Tier 2 is unavailable; do not call an ordinary software file a hardware-held share.

For an operation, core creates an ephemeral receiving key. Its public key and operation binding are part of the payload approved under ADR 0001. Custodians independently verify the request, approval bundle, receiving key, and intended core identity, then release encrypted shares only for that operation. Core verifies M distinct indexed shares, reconstructs the wrapping key, decrypts only the approved resource, executes the bound operation, and zeroizes shares/key/plaintext on every exit. Never cache the reconstructed key for later requests. This is a trusted-host ceremony, not threshold computation: root on the receiving host can capture the reconstruction. Hardened Tier 2 requires independent cryptographic review and a tested device/transport profile before release.

Explicit secret export additionally binds an authenticated recipient encryption key in the signed request; encrypt the result directly for that recipient. Ordinary execution guards never receive Tier 2 plaintext. An approver may reject a ceremony if the receiving host is not trusted; signatures do not attest to its integrity.

### Failure, restore, and migration

Loss of a seal backend blocks unseal; loss of enough shares blocks Tier 2 recovery. No emergency M reduction or administrator bypass. Before production, establish separately protected backups and replacement-device procedures under the original quorum. A signing-key recovery path alone cannot recover missing encryption shares.

A restore follows the `requested → fenced → verified → activated` state machine of [ADR 0010](0010-denial-durability-and-fencing.md): it cannot activate without fencing evidence for the old writer (adversarial finding AR-06), verifies backup integrity and externally retained policy/roster/audit checkpoints, refuses unexplained rollback, starts a new store incarnation that invalidates every old pending approval, local lease and share envelope (adversarial finding AR-03), rotates exposed credentials as needed, and links the new incarnation to the retained history under quorum authorization. A lost external checkpoint means freshness cannot be proven; development may explicitly reset as a new store, but hardened recovery cannot silently claim continuity. Previously issued upstream credentials still need provider revocation/expiry.

Migration is quorum-authorized: create the new backend/key, rewrap DEKs without exporting secret plaintext, verify all references using fixtures, atomically activate the new manifest, and retain the old sealed material only for a defined recovery window. Retire it after a restore drill and checkpoint acknowledgement. Tier 2 custodian replacement requires existing quorum, key refresh and rewrapping; old shares must not remain sufficient for newly wrapped data. Old backups retain their old cryptographic exposure and need a retention/destruction policy.

## Consequences and alternatives

Software sealing enables an offline development MVP; it is not hardened storage. Shared custody protects sealed keys before release but adds ceremony availability and hardware complexity. FROST or another threshold operation scheme could avoid reconstruction for particular algorithms, but it does not supply arbitrary secret decryption automatically and needs a separate ADR.

## Validation

Binding/ciphertext tampering, unique nonces, unsupported backend refusal, no silent fallback, M-1 share failure, successful M-share operation, wrong operation/recipient, cleanup on errors, restore rollback, quorum loss, backend failure, migration crashes, and retired-share behavior. Qualify real devices and recovery media before team/hardened Tier 2 support.
