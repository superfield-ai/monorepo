# ADR 0020: secp256k1 keys for typed transaction signing

**Status:** Proposed. Evidence is recovery against a local verifier and known vectors, with no real chain, host or provider (owner direction of 14 November 2026).
**Date:** 2026-11-15
**Scope:** [ADR 0018](0018-typed-transaction-signing.md), plan feature `ccsd-m6-typed-signing-secp256k1`.
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** Extends ADR 0018 section 3 and its first consequence. Supersedes nothing.

## Context

ADR 0018 signs with P-256 keys, which no EVM node accepts. A chain verifies an ECDSA signature over secp256k1 and recovers the signer address from `keccak256` of the transaction bytes. A chain adapter needs that key type.

## Decision

### 1. Dependencies ("Buy versus build")

`k256` 0.14 (RustCrypto, MIT OR Apache-2.0) signs and recovers. `sha3` 0.11 (RustCrypto, MIT OR Apache-2.0) gives Keccak-256. Both come from the maintainers of `p256` and `sha2`, which core already uses. `ring` has no secp256k1, so it cannot serve. Hand-written curve or hash code is refused (step 5). The repository has no cargo-deny file. The licences are on the allow list of `scripts/check-melt-inference-deps.sh` and `cargo audit` covers both. The record is also in `docs/engineering-strategy.md` section 3. Costs: we did not audit `k256`. Version 0.14 shares `ecdsa` 0.17, `elliptic-curve` 0.14 and `crypto-bigint` 0.7 with `p256` 0.14. 0.13 was refused: it pulls `crypto-bigint` 0.5.5, which has RUSTSEC-2026-0387 (variable-time arithmetic on secret data) and the ignore entry in `ci/cargo-audit-ignore.toml` holds only for verify-only use.

### 2. Two key kinds, one store

`KeyStore` holds P-256 or secp256k1 keys. Wire message 122, `KeyCreateSecp256k1` (empty body), answers `KeyInfo` with the 65-byte uncompressed point. The address is the last 20 bytes of Keccak-256 of the 64 coordinate bytes, which a client derives. The key count, owner check and quota are shared. A secp256k1 key never signs `KeySign` (`KeyError::WrongKind`, answered `Unauthorized`), so proof of possession and chain signing never mix. A P-256 key never signs recoverably.

### 3. What a secp256k1 key signs

`KeySignTyped` is unchanged on the wire. The checks and their order are ADR 0018 section 2, the ledger, budget and refusal codes 110 to 122 are unchanged. For a secp256k1 key core signs `keccak256(payload)`, with `payload` being `0x02 || rlp(...)`, the exact bytes the approver saw. No private domain tag goes in front, because the chain recomputes that hash. The reply is wire message 123, `SignatureRecoverable`: 65 bytes `r || s || v`, low S, `v` 0 or 1. The P-256 path still answers `Signature` over `TYPED_SIGN_DOMAIN`, byte for byte as before.

## Consequences

* A cross-protocol risk: the same payload is the only thing a secp256k1 key signs, and only through the strict EIP-1559 transfer parser. There is no tool to sign a hash.
* Keys are in memory and a restart loses them, as in ADR 0018. The ledger is keyed by key ID.
* Not proven: a real chain accepting the transaction, and the EIP-155 or legacy forms (refused). The verifier in tests uses the same curve library's recovery routine, anchored by a published address vector and a Keccak vector, not a second implementation.

## Validation

`src/typed_sign_tests.rs`: recovery to the key address, known Keccak and address vectors, flipped signature bits and a different transaction do not recover, every single-byte alteration refused, nonce, budget, ownership and restart for a secp256k1 key, the two key kinds refuse each other's operation, and the defeat run (digest check off signs other bytes and the verifier, given the approved bytes, does not recover the key). `tests/typed_sign_process.rs`: the real binary over the socket.
