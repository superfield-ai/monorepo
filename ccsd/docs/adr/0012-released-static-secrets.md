# ADR 0012: Static secrets released to the consuming peer

**Status:** Proposed. Records an owner decision of 6 November 2026. Library and prototype-wire evidence only.
**Date:** 2026-11-06
**Scope:** [PRD §4](../prd.md#4-secret-tiers), [architecture §3, §4 and §8](../architecture.md), [ADR 0004](0004-policy.md), [ADR 0005](0005-sealing-and-recovery.md), [ADR 0008](0008-brokered-static-credentials.md), [testing design A-DB](../testing-design.md), runtime chapter 7 (`docs/technical/runtime-architecture/07-credentials-ccsd.md`).
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None. Uses the Tier 0 weak path that ADR 0008 keeps for guard-side delivery of a static secret.

## Context

Owner decision, 6 November 2026, in the owner's words: "passwords always come from credential managers. ccsd is our inhouse one." A password never comes from a file, a mount or the environment.

Melt apps need a database role password. Before this record the only path was a file: `melt init-host` wrote the password to a file, `melt deploy` mounted it, and the app read it. CCSD could hold such a password in its vault (`VaultImport`), but it released a vault value only to a configured static-key broker inside a bound session (ADR 0008). A database client is not an HTTP request a broker can inject into. Architecture §8 says a typed database broker that keeps the password out of the client is a separate future adapter, and that delivery to the consuming application "remains a weaker application mode". The testing design says the same: moving a password out of the environment does not hide it from the process that consumes it.

## Decision

CCSD stores named static secrets and releases each one, over its local socket, to the peer that consumes it. Message types 58 to 60 carry it (`ccsd/crates/protocol/src/lib.rs`).

| Type | Name | Body | Reply |
|---|---|---|---|
| 58 | `SecretStore` | `[owner_uid, path, secret]` | `VaultVersion` (37) |
| 59 | `SecretRelease` | `[path]` | `SecretReleased` |
| 60 | `SecretReleased` | `[path, version, secret]` | none |

Refusals are `RuntimeRefused` (126). Bodies are deterministic CBOR arrays in field order, like the other control messages. Both `secret` fields are `SecretBytes`, whose `Debug` output is `<redacted>`.

**Store.** Only a configured administrator stores a secret. It is held for one owner UID, the workload that will consume it, at Tier 0, under the reserved provider identity `ccsd-static-release`. The generic `VaultImport` refuses that identity, so a secret becomes releasable only through `SecretStore`. A path that already holds a broker's root keeps that meaning and `SecretStore` refuses it. The value is encrypted at rest in the existing vault: a random DEK per version, XChaCha20-Poly1305, and context-bound key wrapping under the software-sealed development KEK of ADR 0005. A new version crypto-erases the previous one. The commit is journaled with its signed audit record (action `SecretStore`) before the vault file is installed.

**Release.** The body names only a path. The peer is the kernel UID of the connected socket. No field of the request can name another principal. Core releases the active version only when all of these hold, checked before decryption:

1. The store is in its normal state and the vault is ready.
2. No denial covers the peer's principal or the store (ADR 0010).
3. The entry exists, is a `ccsd-static-release` entry at Tier 0, and its owner is the peer.
4. Typed policy (ADR 0004) has an applicable `Allow` rule and no applicable `Deny` rule for action `Release`, the peer's UID, that exact path and Tier 0, and the effective constraints admit the `socket-release` delivery mode. `Release` is a separate selector value, so an `Authorize` rule for a proxy session never grants a release. A rule that bounds the upstream lifetime denies, because a static secret has no upstream lifetime to state (ADR 0008).

The release is journaled and audited (action `SecretRelease`, outcome `allowed_weak_path`) before the value is opened. If that record cannot be made durable, nothing is released. A refusal is audited too. Every store and release record carries in `detail` the SHA-256 of `ccsd-secret-name-v1\0` followed by the path, never the value.

**Refusal names.** A missing path, a broker's root and another owner's secret all answer `unknown secret`, as for every other vault call (architecture default 10). A policy refusal answers `unauthorized peer` followed by the policy denial. A standing denial answers `denied`.

**No other place.** Core never writes the value to a file, the environment or a log line. The vault and journal hold ciphertext and names. The daemon logs the refusal reason and never a frame body. Delivery is the reply frame only.

**Tier and exposure.** ADR 0008 keeps guard-side delivery of a static secret (`fd`, `memfd`, environment) as the development-only Tier 0 weak path with `weak_path=true`. A socket release puts the same plaintext in the consuming process, so it is that path: Tier 0 only, `weak_path` in the audit outcome. The consuming peer holds a copy that local denial cannot recall. Rotation under ADR 0007 is the remedy, as for every static key.

## Consequences and alternatives

Melt apps can take a database password from CCSD instead of a file or the environment, which the owner decision requires. The password still sits in the app's memory. That is unavoidable for a client that authenticates with it. A compromised app can copy it, and a compromised peer UID can ask for any secret policy grants it.

Alternatives rejected:

- A file or a mount written by CCSD: the owner decision excludes it.
- Release by name to any allowed socket peer: a name is not authority. Peer credentials and policy decide.
- Reusing `ReleaseToBroker`: it requires a configured broker UID and a bound proxy session, and a database client is neither.
- A typed database broker (architecture §8): it keeps the password out of the client and is the stronger design, but it is a larger trusted parsing surface. It stays a future adapter.

**Open owner question.** This record does not make a production claim. A Tier 1 database password delivered to the consuming process would contradict ADR 0008, which forbids guard-side delivery of a static secret in production. The owner must choose between a typed database broker and an amendment to ADR 0008 before any production profile releases a password.

The shipped `ccsd` binary attaches no runtime, so it answers these messages `Unavailable`, like every other control message. A deployment that serves them needs a binary that attaches a runtime. Affected documents: architecture §3 and the refusal matrix, the protocol registry, runtime chapter 7.

## Validation

In `ccsd/crates/core/src/static_secret_tests.rs`: store then release to the authorized peer, across a restart; release to an unauthorized peer refused as `unauthorized peer`; the defeat run, which turns off the policy check and shows the same peer then receives the password; another owner's secret, a missing name, an `Authorize` rule, a proxy-only rule and an explicit deny all refuse; only an administrator stores, and the generic import and broker release cannot cross the two kinds; a principal denial stops release; every store and release is audited with the name digest; the password is absent from every file, every audit record, every refusal reason, every `Debug` output and the environment.

In `ccsd/crates/core/tests/static_secret_socket.rs`: the same store, release and refusals over the real Unix socket, with the peer identified by kernel credentials, and the password absent from every captured log line and store file.

Missing before support: a binary that attaches a runtime, a Melt client, the A-DB suite of the testing design, and the owner's production choice above.

## References

[ADR 0004](0004-policy.md), [ADR 0005](0005-sealing-and-recovery.md), [ADR 0007](0007-rotation-and-releases.md), [ADR 0008](0008-brokered-static-credentials.md), [ADR 0010](0010-denial-durability-and-fencing.md), [architecture §8](../architecture.md#8-harness-driven-deployment-and-agent-extensions), [testing design](../testing-design.md).
