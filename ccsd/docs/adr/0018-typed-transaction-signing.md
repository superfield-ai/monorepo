# ADR 0018: Typed transaction signing and nonce management

**Status:** Proposed. Written first, as the handoff of `ccsd-m6-typed-transaction-signing` requires. Evidence is a fixture chain and no real key, host or provider (owner direction of 14 November 2026).
**Date:** 2026-11-15
**Scope:** [testing-design.md](../testing-design.md) A3 and E-10, [plan.md](../plan.md) M6, [ADR 0001](0001-approval-protocol.md) (the signing profile), [ADR 0004](0004-policy.md) (budgets), plan feature `ccsd-m6-typed-transaction-signing`.
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** Section 1 is extended with format 2, the Melt release manifest, by [ADR 0040](0040-durable-code-signing-keys-and-release-manifest.md). Format 1 and its rules are unchanged.

## Context

`KeySign` proves possession of a key over a fixed domain. It is not a transaction signer and must not become a generic signing oracle. A3 needs a narrow second operation that signs one typed transaction, never exports the key, and never signs the same nonce twice.

## Decision

### 1. One accepted format

Format byte 1 is an EIP-1559 (type 2) native-value transfer: `0x02 || rlp([chain_id, nonce, max_priority_fee, max_fee, gas_limit, to, value, data, access_list])`. The parser is strict. The RLP must be canonical and span the payload exactly. `to` is 20 bytes, `data` is empty and `access_list` is empty. Contract creation, calldata, every other transaction type and every other format byte are refused. There is no tool to sign a hash or arbitrary bytes. A broader format needs its own reviewed ADR. Format 2 has one: [ADR 0040](0040-durable-code-signing-keys-and-release-manifest.md).

### 2. The request and the typed policy

Wire message 121, `KeySignTyped`, carries `[key_id, format, nonce, approved_digest, payload]` and is answered by `Signature` or by `RuntimeRefused`. `approved_digest` is the SHA-256 of the bytes the approver saw. Core refuses any payload whose digest differs, so one altered bit is refused before the key is touched. The typed policy lists allowed chain IDs, allowed destinations, a fee cap, a value cap and a per-key signature budget. An empty list allows nothing and a budget of zero allows nothing. The policy is read from the `--typed-sign` file at start. Without that flag the message is answered `Unavailable`.

Checks run in this order: format, size, digest, parse, policy, request nonce equals the transaction nonce, key ownership, then the ledger, then the signature. Ownership comes before the ledger so a peer cannot burn another peer's nonces.

### 3. The signature builds on `KeySign`

The same `KeyStore` signs, through `sign_with_domain`, the one private-key operation. The domain is `ccsd-typed-sign-v1\0`, then the format byte, then the exact payload. It differs from the proof-of-possession domain, so neither signature verifies as the other. The private key stays in `keys.rs`. No reply, ledger record, log line or refusal carries key bytes.

### 4. Durable nonces and budgets

The ledger is one append-only file of 32-byte records: key ID, nonce, and an 8-byte SHA-256 tag. A request writes its record and fsyncs before the key signs. The nonce must be above every nonce the key has used, so a replay, a reuse and a lower nonce are refused. The signature count of a key is its record count, and the budget refuses at the cap. A restart reads the file back. A torn last record is dropped, any other damage refuses the file. A write that fails refuses the request. A crash after the write and before the reply burns the nonce and loses the signature, which is safe. One mutex orders concurrent requests, so one nonce makes one signature.

Refusal codes 110 to 122 (`RuntimeRefused`): unknown format 110, bytes altered 111, malformed 112, not a transfer 113, chain 114, destination 115, fee 116, value 117, nonce mismatch 118, nonce reused 119, budget exhausted 120, ledger unavailable 121, key error 122.

### 5. A signature is lasting authority

A signed transaction stays valid on chain after a lease ends, an approval expires or a key is deleted. Nothing in core can withdraw it. It is not a revocable lease. Treat every signature as sensitive executable authority. The budget and the nonce bound how many exist. Approval expiry constrains when core signs, not when the chain accepts.

## Consequences

* Keys are P-256 (ES256), the ADR 0001 profile. No secp256k1 or keccak dependency was added. A signature from this operation therefore verifies under the fixture and under the public key, and it is not a signature a real EVM node accepts. [ADR 0020](0020-secp256k1-typed-signing.md) adds secp256k1 keys and a recoverable signature a real chain recovers. The P-256 path stays as written here.
* Keys are in memory and a restart loses them (see `keys.rs`). The ledger is keyed by key ID, so it stays correct when the sealed key store arrives.
* The ledger has no compaction or file lock. One daemon owns it.
* Tier 2 quorum approval, broadcast reconciliation (A-SIGN-05) and the other shard check (A-SIGN-04) are not built.

## Validation

`src/typed_sign_tests.rs`: accepted transfer verified by an independent fixture chain, every single-byte alteration refused, unknown format, each policy refusal, malformed RLP, nonce mismatch, replay, lower nonce, concurrent same nonce, restart with nonce and budget intact, torn tail, and the two defeat runs (digest check off signs altered bytes, ledger write off reuses a nonce after a restart). `tests/typed_sign_process.rs`: the real binary over the socket, with a restart.
