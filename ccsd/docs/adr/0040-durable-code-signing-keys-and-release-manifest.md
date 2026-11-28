# ADR 0040: Durable code-signing keys and the release manifest format

**Status:** Proposed. Built and proven on a development host with one UID and the software-sealed development vault. No second UID, no hardware seal, no Tier 2 ceremony and no real deployment.
**Date:** 2026-11-25
**Scope:** [ADR 0018](0018-typed-transaction-signing.md) (typed signing, extended with format 2), [ADR 0036](0036-key-rotation-gaps.md) section 2 (amended for this key class only), [ADR 0001](0001-approval-protocol.md) (the signing profile), [prd.md](../prd.md) tiers, plan feature `ccsd-typed-sign-release-manifest`.
**Reviewers / acceptance evidence:** Pending. Tests named under Validation. Advisory.
**Supersedes / superseded by:** Amends ADR 0036 section 2 for code-signing keys only: they survive a restart. Extends ADR 0018 section 1 with format 2.

## Context

Owner directive of 23 November 2026, verbatim: "we need to use ccsd for the devops keys for signing code". The deploy side pins the public key that signs a web bundle's release manifest (`melt/docs/design/web-bundle.md`). CCSD's keys lived in memory only (ADR 0036 section 2), `KeySign` signs a fixed proof-of-possession domain only, and typed signing accepted one transaction format.

## Decision

### 1. A second key class: the durable code-signing key

A code-signing key is a P-256 (ES256) key that an administrator makes inside core or imports. Only an `--admin` UID creates, imports or deletes one. Anyone else is `Unauthorized`. It has a name, `[a-z0-9-]{1,63}`, unique in the store, and an owner UID, never root, which alone may sign with it. Workload keys are unchanged and stay in memory.

ADR 0036 section 2 kept every key in memory on four facts. For this class each is answered:

| ADR 0036 fact | For a code-signing key |
|---|---|
| A key is a proof of possession, not an identity | It is an identity the deploy side pins. A key lost on restart breaks every pinned verifier. |
| Persisting puts a new class of secret in every vault backup | It is operator-made or operator-imported, a secret the operator chose to put in the vault and its backups. |
| Quota and delete become durable commitments | Create, import and delete are journaled vault commits with a crash rule: the vault's. A delete crypto-erases the entry. |
| No requirement asks for it | The owner directive is the requirement. |

**Storage.** The 32-byte private scalar is a Tier 1 vault entry at `/ccsd/signing-keys/NAME`, provider `ccsd-signing-key`, owned by the owner UID. There is no second secret store. The path is reserved: `VaultImport`, `VaultRetire`, a rotation job and every release path refuse it (`Vault::open_entry` refuses any entry under it), so only the signing key calls write, erase or open it.

**Load and identity.** `ccsd` unseals every code-signing key at start, before it serves, and loads it into the key store. A key that cannot be opened stops the start, and the start error names its vault path (`/ccsd/signing-keys/<name>`). The key ID is the first 16 bytes of `SHA-256("ccsd-signing-key-id-v1\0" || public key)`, so it is the same after every restart. The same private key deleted and imported again keeps its ID, so the ledger still holds every version it signed. One private key is held under one name only: a create or import is checked against every active signing key entry of the vault. A loaded key is compared by its ID in memory and is never unsealed. Only an entry that is not loaded is unsealed. An entry that cannot be opened is skipped and does not block the create or import: core logs one line naming its vault path, and writes one action 115 record with outcome 228 (100 plus code 128, `signing-key-unreadable`) whose `detail` is the SHA-256 of the path, at most once per path per process. A delete whose commit journals nothing loads the key again. A migration erase unloads every code-signing key from memory. A name keeps its owner UID after a delete (the vault's rule for a path). A key received by a shard migration into a running daemon signs after the next start.

**Class separation.** A code-signing key never answers `KeySign`, never signs format 1 and is never deleted by `KeyDelete`. A workload key never signs format 2. Each is refused with code 125, `WrongClass`. `KeyStore::sign_with_domain` itself refuses a code-signing key. `KeyInspect` answers the owner. A code-signing key does not count against the per-UID workload quota.

**Tier.** Tier 1 only. A `--tier 2` create or import is refused, `SigningKey(Tier2SigningCeremonyMissing)`: CCSD has no Tier 2 signing ceremony.

### 2. Wire and operator commands

| Type | Message | Body | Caller | Answer |
|---|---|---|---|---|
| 214 | `SigningKeyCreate` | `[name, owner_uid, tier]` | administrator | `KeyInfo` |
| 215 | `SigningKeyImport` | `[name, owner_uid, tier, pkcs8_der]` | administrator | `KeyInfo` |
| 216 | `SigningKeyPublic` | `[name]` | owner or administrator | `KeyInfo` |
| 217 | `SigningKeyDelete` | `[name]` | administrator | `ControlOk` |

All four need a runtime. A refusal is `RuntimeRefused`. Every signing key fault has code 126 and the reason names it: `BadName`, `RootOwner`, `Tier2SigningCeremonyMissing`, `UnsupportedTier`, `NameTaken`, `KeyAlreadyHeld`, `NoSuchKey`, `Secp256k1KeyRefused`, `Ed25519KeyRefused`, `NotAP256Key`, `MalformedPkcs8Der`. A peer that is neither the owner nor an administrator gets `Unauthorized` from 216 whether or not the name exists. A change needs the `Normal` state and no store-wide denial. Create and import also refuse a denied owner.

`ccsd-ctl signing-key create|import|public|delete`. `import` reads one PKCS#8 DER P-256 private key from a pipe on standard input, once. No flag and no environment variable takes key bytes, and a terminal is refused. `public` writes a PEM SubjectPublicKeyInfo file and refuses a path that exists. `create` and `import` make the vault first when there is none, as `vault import` does.

### 3. Format 2: the Melt release manifest

`FORMAT_MELT_RELEASE_MANIFEST = 2`. The payload is the exact bytes of a bundle's `manifest.json`: one JSON object, UTF-8, no whitespace, keys in the order `schema` (the number 1), `environment`, `name`, `version`, `buildId`, `gitSha`, `files`. `environment` and `name` are `[a-z0-9-]{1,63}`. `version` is 1 to 2^53-1. `buildId` is `[A-Za-z0-9._-]{1,128}`. `gitSha` is 40 lower-case hex digits. `files` holds 1 to 1024 entries `{"path":P,"sha256":H,"size":N}`, sorted by `path` as bytes with no repeat. `P` is `[A-Za-z0-9._-]{1,100}`, never `.`, `..`, `manifest.json` or `manifest.sig`. `H` is 64 lower-case hex digits. `N` is a non-negative integer. No string needs an escape, so none is accepted. The parser decodes, encodes again and refuses any byte difference. The limit is 61440 bytes. The golden vector is `crates/core/tests/data/release_manifest_v1.json`, byte for byte the file `melt-web-bundle` pins.

The signed bytes are `TYPED_SIGN_DOMAIN || 0x02 || manifest`, signed ES256, 64-byte low-S `r || s`.

**Policy.** The `--typed-sign` file gains an optional object, `release_manifest`: `{"environments": [...], "names": [...], "budget_per_key": N}`. An empty list allows nothing. Without the object format 2 is an unknown format. The format 1 fields are unchanged and still required.

**Check order**, as ADR 0018 section 2: format, size, digest, parse, policy, request nonce equals `version`, key ownership and class, ledger, audit record, signature. Between class and ledger the runtime is asked whether it may sign now (`Normal` state, serving, no store-wide or principal denial, the audit receipt deadline of ADR 0032, a usable vault), so a store that may not sign does not spend a version. It is asked again under the lock that writes the record, and the signature is made under that same lock, so no denial or emergency stop returns between the record and the signature. Such a refusal carries the runtime's own code (for example 2, 13 or 22).

**Version as nonce.** The ledger refuses a version equal to or below any the key has signed, so a replay or a rollback to an older release is refused. The per-key budget of `release_manifest` applies.

Codes 127 (`refusals-suppressed`) and 128 (`signing-key-unreadable`) appear only as audit outcomes 227 and 228, never as a reply. Refusal codes: format 110, digest 111, size or parse 112, nonce 118, version used 119, budget 120, ledger or audit record not written 121, key 122, and new, environment not allowed 123, name not allowed 124, wrong key class 125.

**Audit.** Action 114 `ReleaseManifestSign`. An accepted signature writes one record, outcome 0, after the ledger write and before the signature is made, so no signature exists without its record. A record that cannot be written refuses the request, code 121. Each format 2 refusal writes the same action with outcome 100 plus its code, where the journal can still be written. `detail` is the SHA-256 of the payload. A format 2 request never writes action 111. **Bounded refusals.** Refusal records of action 114 are limited per UID: at most 32 per UID and 256 across all UIDs in each 60-second window. The window is counted on core's clock. A refusal past either limit is still refused to the caller with its own code. It is counted in memory and not written. The first format 2 request of that UID after its window ends writes one action 114 record with outcome 227: `detail` holds the count of unwritten refusals, big-endian, in the first 8 bytes, and the window start in the next 8. A clean stop writes the same summary for every UID with a pending count. A crash loses the pending count. A refused clean stop keeps it (added 27 November 2026, `ccsd-incident-block-followups`): the counts are written to `signing.pending` in the store directory, which needs neither the journal nor the random source. The next start writes their summary records and then removes the file. A summary it cannot write stays in the file for a later try, and a summary a later audit epoch already holds is not written twice. A file that does not parse refuses the start. A disk that takes neither the journal nor the file loses the count, and `ccsd` logs that. Accepted signatures and their records are never limited: each spends a version and the per-key budget bounds them. A clean stop writes every pending summary first. While one cannot be written the stop is refused ([ADR 0010](0010-denial-durability-and-fencing.md#journal-faults), added 27 November 2026, `ccsd-incident-block-clear-and-remaining-owed-records`).

**Key ID in the record.** Action 114 and action 115 records carry the 16-byte key ID in the record's 16-byte id slot (zeros before). That covers an accepted signature, a refusal when the request names a code-signing key its UID owns, and the create, import and delete of a key. A refusal made before a key is resolved (a format refusal from a UID that owns no code-signing key, or a request that names another UID's key) and a refused change keep zeros. `ccsd-ctl` has no command that lists audit records, so there is nothing for it to print: the key ID is in the signed record. Action 115 records a create, import and delete with `detail` the SHA-256 of the 65-byte public key, and a refused change with zeros. Format 1 signatures keep today's behaviour.

## Consequences and alternatives

* Every vault backup now holds these private keys, sealed under the KEK. A backup is a copy of the exposure (ADR 0005).
* **Ledger and restore.** The ledger path is in the `--typed-sign` file, outside the store. A store restored on a new host gets the vault and may not get the ledger. Such a core would sign a version it had signed before. The operator must carry the ledger. The deploy side's check that a version is above the one it serves is the second guard.
* The nonce is per key, so one key that signs for two environments or names shares one counter. Use one key per environment and name.
* After an unclean shutdown the key is loaded and `signing-key public` answers, but nothing is signed until a responder reconciles (ADR 0010).
* Core now parses peer-supplied JSON: any allowed UID reaches the manifest parser while a `release_manifest` policy is configured. The input is bounded at 61440 bytes and has one fixed shape with unknown fields refused. It is an attack surface to fuzz, and no fuzz test exists.
* A signature is lasting authority (ADR 0018 section 5). Deleting the key withdraws nothing already signed.
* **Production tier is open.** The PRD places sensitive signing in Tier 2. This is a Tier 1 key for development. A Tier 2 key with a quorum ceremony per signature is later work, and core does not today restrict this class to a development policy.
* Rotation is a new name and a delete of the old one. A verifier may pin more than one key so the change can overlap.

Alternatives rejected. A key file next to the vault: a second secret store. Persisting workload keys: ADR 0036's facts still hold for them. A random key ID kept in the entry: a delete and import of the same key would reset its versions. Signing a caller-chosen digest or arbitrary bytes: a generic signing oracle (ADR 0018). CBOR for the payload: with canonical JSON, `manifest.json` is the signed bytes and a person can read it. Linking `melt-web-bundle` into core: no ccsd library links melt, and core must parse what it signs itself.

## Validation

`crates/core/src/typed_sign_tests.rs` (module `release`): the golden manifest signs and verifies with an independent key check, every single-byte change is refused with 111 before a version is spent, each refusal with its code and its audit record, class separation over the socket, the audit write failing refuses with 121, denial, delete and re-import, the reserved vault path, reload. `crates/core/tests/signing_key_process.rs` (real `ccsd` and `ccsd-ctl`): administrator and non-administrator, SIGKILL and clean restart with the same key ID and public key, import and the refused encodings, Tier 2, delete, and a scan of every store file, the daemon log and the processes' argv and environ for the private key. `crates/core/tests/typed_sign_process.rs`: format 2 over the socket beside format 1. `melt/crates/melt-cred/tests/ccsd.rs`: the client signs through a real `ccsd` and verifies, and its request bytes are pinned.

Not proven: two UIDs on the real binaries, a restore of a store holding a code-signing key followed by signing, a shard migration of one, a crash at an exact step of a create or delete, a hardware seal. Evidence tier: advisory.

## References

[ADR 0005](0005-sealing-and-recovery.md), [ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0018](0018-typed-transaction-signing.md), [ADR 0032](0032-complete-audit-deadline-gates-and-restart-shipping.md), [ADR 0036](0036-key-rotation-gaps.md), `melt/docs/design/web-bundle.md`.
