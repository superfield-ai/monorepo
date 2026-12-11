# ADR 0005: Sealing, shared custody, and recovery

**Status:** Proposed — cryptographic implementation and hardware qualification required. Update 15 November 2026: the external checkpoint that restore needs is built as a local two-process store ([ADR 0031](0031-external-checkpoint-store.md), advisory). `ccsd-ctl restore` runs it against real processes ([ADR 0033](0033-ctl-restore-with-external-freshness.md), advisory, local two-process, one UID). A real off-host object-lock store, hardware seal and two-host network are not built or proven.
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

## Implementation status (25 October 2026)

Implemented as a library in `ccsd/crates/core/src/` (`seal.rs`, `vault.rs`, `custody.rs`, with the journal and audit events in `journal.rs` and `audit.rs`); no wire message reaches it. This ADR stays Proposed. Developer-host unit evidence only, with synthetic provider roots. Nothing here is a hardened, operator-seal or Tier 2 claim.

Covered: the `SealBackend` contract with `capabilities`, `seal`, `unseal` and `health`, and the software KEK backend, which labels itself `software-sealed-development` and states that key bytes return to process memory and that it does not resist host root. Binding is store ID, store incarnation, key ID, key epoch and backend configuration digest, and every field is authenticated. The AEAD is XChaCha20-Poly1305 from the RustCrypto `chacha20poly1305` crate with a fresh 192-bit nonce per blob. Unseal returns explicit `Unavailable`, `AuthorizationDenied`, `InvalidBinding` and `CorruptBlob` errors, and there is no fallback backend. Each secret version has its own random DEK, and its data context binds store, schema, path, version, tier, owner, provider and entry ID. The manifest has one sealed tag, so a removed, added or reordered entry fails. Replacing or retiring a version crypto-erases the old wrapped key and ciphertext. The KEK lives in a 0700 core-owned directory with a 0600 file, and a looser mode is refused. Keys and values sit in zeroizing buffers.

Restore follows `requested`, `fenced`, `verified`, `activated` for one writer: the administrator and an empty target (requested), fencing evidence (fenced), the KEK opening the backup, the store ID matching and freshness against an external checkpoint (verified), then a new incarnation with a rewrapped vault, a new journal and latch, the old latch's denials carried, and a start in `reconcile_required` (activated). A stale or foreign backup, an old incarnation's wrapped key and a bit flip anywhere in the vault or the backup are refused. The restore drill is the test `restore_drill_new_incarnation_carried_denials_and_reconcile`.

Not covered: Tier 2 shared custody, any hardware or operator seal backend, `SealBackend` migration and KEK rotation, retention of retired backups, an external checkpoint store (the caller supplies the checkpoint), quorum authorization, and the fencing evidence kinds of ADR 0010 beyond the explicit development exception. The development exception means a restore activates without proof that the old writer stopped, and it records that residual window in the audit chain. Hardened mode must not offer it. A lost checkpoint is handled by the explicit `DevelopmentReset`, reported as unproven freshness. A development policy is not in the vault backup, so a restored store has no policy until an administrator applies one. A team roster and a governing team policy are: they ride in the sealed manifest and a restore keeps team mode, so a plain policy apply after a restore is `QuorumRequired` (`ccsd-m3-restore-keeps-team-mode`). Open defaults awaiting owner confirmation are listed in `architecture.md` under "Secret-custody implementation defaults".

## Operator seal backend, local profile (15 November 2026)

[ADR 0022](0022-operator-seal-service.md) adds `OperatorSeal` behind the same `SealBackend` trait: a separate `ccsd-seal-service` process holds the KEK, core seals and unseals over a Unix socket, bindings are registered per store and incarnation with revoke and rebind, and a service that is down fails closed with no local key. Profile `operator-seal-local`, key bytes return to core memory, `hardened` is false. Proven on a local two-process deployment on one UID, advisory. A real host seal or a hardware module is an adapter behind the trait and is not built. Still not covered: restore and migration import under the service, KEK rotation, and any qualification of a backend as hardened. This ADR stays Proposed.

Update 15 November 2026: seal migration (software to the operator seal) and KEK rotation of the software seal are built as a library in [ADR 0026](0026-seal-migration-and-kek-rotation.md) (`seal_migration.rs`, `vault_reseal.rs`). Advisory, local two-process, one UID. The quorum applies through one approval bundle in team mode. Not built: Tier 2 custodian replacement and rewrapping, migration away from the operator seal, rotation of the operator service's own KEK, an off-host checkpoint acknowledgement before the old material is erased, restore under the operator seal, a wire message and a `ccsd-ctl` command.

## PKCS#11 seal backend at the software token tier (11 December 2026)

`Pkcs11Seal` (`crates/core/src/pkcs11_seal.rs`, feature `ccsd-m5-two-host-evidence-optional`) is the hardware seal adapter that [ADR 0022](0022-operator-seal-service.md) item 8 names, behind the same `SealBackend` trait. An AES-256 key is generated inside a PKCS#11 token, sensitive and never extractable. It wraps a random KEK with AES-GCM, and only that ciphertext is on disk. Every seal, unseal and health check asks the token to unwrap the KEK again, so a token that is gone fails the next call closed (`Unavailable`), with no fallback. Blobs and bindings are the software seal's. Profile `pkcs11-software-token`. Key bytes return to process memory: yes. Resists host root: no. `hardened`: false. The validation list above is now a suite, `crates/core/src/seal_qualification.rs`: honest capabilities, round trip, every binding field, every bit flip and truncation, unique nonces, seals outside the binding, and another instance. The software seal passes it in every `cargo test`, and a defeat run with the binding check off fails it. `Pkcs11Seal` passes it against SoftHSM2 2.7.0 in the hand run `tests/pkcs11_seal_qualification.rs` (log `ccsd/docs/hand-runs/pkcs11-seal-2026-12-11.log`). Not proven: a hardware token, and the seal inside the running daemon, whose seal choices stay the software KEK and the operator seal service. This ADR stays Proposed.
