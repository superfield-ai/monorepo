# Delegated stores

This is the specification of delegated stores. It states the design as it is. The decisions behind it, the alternatives and their history are in [ADR 0042](../adr/0042-delegated-stores-with-expiring-grants.md). What is built and proven is in the [architecture](../architecture.md#implemented-runtime-subset-and-its-refusal-matrix) table and nowhere in this document.

An authority store shares named vaults of static secrets with a dependent store for a bounded time. The dependent serves them only while the authority keeps renewing a short lease. The dependent never holds them on disk.

## Properties

1. A dependent releases a delegated secret only while it holds a live lease for a valid grant.
2. In the team form, a grant is valid only inside a delegation policy the authority's approver quorum signed, and only with a receipt for its audit record from the authority's pinned receipt issuer. In the development form it is valid only inside a policy signed by the one delegation key the dependent pins.
3. No delegated value is ever on the dependent's disk.
4. Nothing bound to one store is accepted by the other as its own: no ciphertext, approval, ADR 0010 lease or receipt.
5. A renewal that changes nothing and carries no addition writes nothing durable on either store.
6. A responder can always stop a grant with a denial, within the latch's capacity.
7. A restore of either store never revives a grant by itself.
8. The authority is the only writer of a shared vault. A dependent can add a new name through the authority, and can never replace or retire one.

## Limits

* A compromised dependent holds every delegated value in memory while a lease is live. The time bound rests on the dependent's own build and clock.
* A snapshot of a running dependent's memory keeps the values.
* A secret the dependent already released stays with its consumer until it is rotated upstream.
* The authority alone can admit any host the delegation policy allows. In the team form the audit log makes it visible and does not prevent it.
* In the development form nothing stands above the authority's core. It signs its own policy, no receipt is checked, no audit condition applies at renewal, and one administrator alone lifts a suspension. A compromised development authority can grant anything it holds.
* Where additions are allowed, a compromised dependent can add entries to a shared vault up to its additions cap. It can take a name before the authority does, and every other dependent then releases the value it put there. A name once used is used for good. It cannot change or remove what is there.
* A receipt shows that the pinned issuer signed for a record. It does not show that anyone read it. An issuer on the authority's own host, or under the authority's administration, proves nothing against that host.
* A dependent that cannot be reached serves to the end of its lease after a revoke.
* An old authority that still runs after a restore can issue leases until its forwards are cut at each dependent.
* A copy of a dependent's store that can also use the dependent's seal instance holds its identity key and can renew as the dependent.
* A dependent that enrolls for the first time has no memory of policy serials. It accepts a replaced policy that is still inside its own `not_after`.
* An authority outage longer than one lease stops every dependent. An unclean stop or a restore on either side needs a responder.
* The authority's host holds an ssh key for a forward on every dependent's host.

## Terms

* **Authority** is a store that grants. **Dependent** is a store that serves under a grant. They have different store IDs. Each has its own seal instance ([ADR 0022](../adr/0022-operator-seal-service.md)), audit chain, policy and incarnation. "One active core owns each store" ([ADR 0003](../adr/0003-remote-identity.md)) holds for both.
* **Vault** is a named top-level path of a store, see "Vaults".
* **Delegation policy** says what the authority may grant alone. The quorum signs it in the team form. The authority's core signs it in the development form.
* **Grant** is the long-lived permission for one dependent. It is a durable authorization record, as a policy is. It is not a lease in the sense of [ADR 0010](../adr/0010-denial-durability-and-fencing.md), and an unclean start does not invalidate it.
* **Lease**, in this document, is the delegation lease: the short-lived token that makes a grant usable. It lives in memory only. Every restart, clean or not, ends it. The lease of ADR 0010 is always written "ADR 0010 lease".
* **Delegated entry** is an entry of a shared vault that the dependent serves under a grant. The authority's store is its only durable home. Its path at the dependent is its path at the authority.
* **Delegation root** is what the dependent pins: the authority's store ID with its approver roster and threshold in the team form, or with its delegation public key in the development form.
* **Delegation key** is an Ed25519 key of the authority. It signs offers, grants, leases and refusals. The delegation policy names it.
* **Identity key** is an Ed25519 key of the dependent. It signs acceptances and renewal requests. The grant names it.

Both long-lived keys are Tier 1 entries of provider `ccsd-delegation` under `/ccsd/delegation/`, held as the durable code-signing keys of [ADR 0040](../adr/0040-durable-code-signing-keys-and-release-manifest.md) are. Core creates them. Import, store, retire, rotation, sync and every release refuse a path under `/ccsd/delegation/`. Seal migration, KEK rotation, backup and restore treat them as any entry.

## The two forms

Delegation has two forms. An authority's form follows its policy mode ([ADR 0004](../adr/0004-policy.md)). A dependent's form, for each authority, follows the delegation root it pins for that authority.

| | Team form | Development form |
|---|---|---|
| Authority | A store whose policy mode is `Team`, in either profile | A store whose policy mode is `Development`, in the development profile |
| Who signs the delegation policy | The approver quorum | The authority's core, with the delegation key, on an administrator's call |
| What the dependent pins | The authority's roster and threshold, and its receipt issuer key | The authority's delegation public key |
| Receipts | Required on both stores | Not used |
| `delegate confirm` | A quorum bundle | An administrator's call |

* A store whose policy mode is `Development` in the hardened profile cannot be an authority. It is refused by name.
* A dependent in the hardened profile refuses a development-form root.
* A dependent refuses an offer whose form is not its pinned root's.
* The dependent records the digest of its root in its manifest at its first `accept` for that authority. A start with a different root for that authority is refused by name while a grant from it is not ended.

Each rule below applies to both forms unless it says otherwise. In the development form: the policy carries the delegation key's signature in place of an approval bundle, its `roster epoch` is 0, every receipt and carried audit record is an empty value, and each store still writes its own audit records.

## Preconditions

Delegation is refused by name on a store that does not meet these.

* **Team form: receipts on both sides.** Each store ships its audit to a sink whose receipt issuer key is pinned in that store by flag (`KEYID:PUBKEY`, [ADR 0024](../adr/0024-audit-shipper-wire-and-daemon.md)) and is under separate administration ([ADR 0011](../adr/0011-audit-receipts.md)). The dependent pins the authority's issuer key at start. The grant names the dependent's.
* **Both forms: locked memory.** A dependent locks its delegated values in memory. In the hardened profile its install check ([ADR 0030](../adr/0030-isolation-install-and-hardened-startup.md)) requires a lock limit that covers the value cap of the grants it accepts.

## Vaults

A **vault** is a named top-level path of a store. The vault `NAME` is the entry at `/NAME` and every entry under `/NAME/`. A name is one path segment. A store may hold many vaults.

* A **shared vault** is a vault a delegation policy names. The authority holds it durably. Each dependent with a grant for it serves it from memory. Every change to it reaches every such dependent at its next renewal.
* A **local vault** is any other vault of a store. It is never sent anywhere. A dependent keeps what should not be shared there, on its own disk, under the ordinary rules of a store.

The vaults `ccsd` and `melt` are never shared. `ccsd` holds core's own entries. `melt` holds the paths Melt writes on each host, among them the Tier 1 entries under `/melt/db/`. Secrets meant for sharing live under a top-level name of their own.

A store can be the authority for some vaults, a dependent for others, and hold local vaults beside both. One vault has one role in a store:

* `delegate accept` refuses a grant for a vault in which the store holds an entry, or which the store shares as an authority.
* `delegate policy apply` refuses a vault the store holds as a dependent.
* A store or import into a vault the store holds as a dependent is an addition or is refused, see "Adding to a shared vault".

## What a delegated store is not

A delegated store is not an independent vault shard. P9, the [security design](../DESIGN.md) ("Isolated agents and independent vault shards") and [testing design §8](../testing-design.md) define shard isolation as the union of cryptographic, host, custody and upstream permission boundaries. A dependent shares custody of its shared vaults with its authority.

* The authority's blast radius includes every shared vault on every dependent. Each dependent's blast radius includes the shared vaults it holds.
* A delegated static secret is the same upstream credential on both hosts. That is the "explicit weakening" the testing design names for a shared credential, and the grant's audit record says so.
* No key unlocks every dependent. Each lease is sealed to one dependent's one-time key.
* Nothing bound to one store is copied to the other. Values cross as plaintext sealed for transport, as in [ADR 0041](../adr/0041-operator-run-secret-sync-between-stores.md). In the team form the policy's approval crosses as evidence the dependent checks against its pinned roster, never as an approval the dependent could consume.
* Suite D's independence claims do not cover a shared vault. A dependent's local vaults keep them.

## What a shared vault may hold

Only Tier 0 static secrets of provider `ccsd-static-release` ([ADR 0012](../adr/0012-released-static-secrets.md)): the entries `ccsd-ctl secret store` writes and `SecretRelease` hands to their owner. A grant covers every active version of every entry in its vaults.

`delegate policy apply` refuses by name a vault that holds any other kind of entry: a Tier 1 or Tier 2 entry, an entry a Postgres provider's broker reads ([ADR 0013](../adr/0013-postgres-static-key-broker.md)), a `ccsd-password-hash` entry, a signing key, or a secret whose issuance capability is `derivative` ([ADR 0002](../adr/0002-derivative-credentials.md)). PRD §4 forbids exporting a Tier 1 root. Once a vault is shared, the authority refuses by name every store or import of such an entry into it. That entry belongs in a local vault.

`delegate grant` refuses a vault the policy does not name.

The policy sets an entry cap and a value cap for each grant. The authority refuses by name a store into a shared vault that would take any grant's set past its caps. An entry ADR 0041 holds after a restore of the authority is treated as absent until its sync.

## Delegated values live in memory only

* The authority's core opens each delegated value, as a release or a sync does, and seals it to the dependent for transport.
* The dependent's core holds the values in locked, zeroized memory for the life of the lease. A set it cannot lock is refused by name. Its vault manifest holds the delegation root's digest, the delegation policy, the grant, the grant's state and the owner UID.
* A dependent that restarts holds nothing. Its next renewal brings the values again.

A stolen disk, a cloned volume or a backup of the dependent holds no delegated value. Seal migration, KEK rotation, backup and restore at the dependent touch no delegated value.

**The transport sealing** is its own construction in the pattern of [ADR 0019](../adr/0019-shard-enrollment-and-migration.md). It shares no derivation with migration or sync. The dependent makes a fresh X25519 key pair in memory for each renewal request and signs the public key inside the request. The authority makes a one-time key pair for each lease. An all-zero shared secret is refused. HKDF-SHA256 over the shared secret, salted with the request nonce, with an info string that holds its own domain label and both one-time public keys, gives an XChaCha20-Poly1305 key. The additional data of each value names both store IDs, both incarnations, the grant digest, the request nonce, the path and the version. X25519 and HKDF come from `ring`, and the AEAD from `chacha20poly1305`, as elsewhere in core. No private transport key touches a disk, so captured frames and a stolen disk together open nothing.

## The delegation policy

The delegation policy is signed once for many grants. The authority host grants and extends alone inside it.

Canonical CBOR: `[1, policy_id, serial, authority store ID, roster epoch, authority delegation public key, [vault names], longest lease_ttl, longest grant lifetime, entry cap, value cap, additions, recipients, not_after?]`.

* **Recipients** is required, and is explicit: a list of dependent identity keys, or the one value `any-key-an-administrator-names`. A policy with no recipients value is invalid.
* The caps are at most 1,024 entries and 32 MiB for each grant.
* **Additions** is `none`, or `[owner UID at the authority, additions cap]`. It says whether a dependent may add new names, see "Adding to a shared vault".
* `not_after` is optional.
* A policy with a higher `serial` replaces the one before it. A grant under a replaced policy is renewed only while the new policy still allows it. A dependent remembers the highest serial it has accepted for a `policy_id` and refuses a lower one.

**In the team form it is an approved operation of [ADR 0001](../adr/0001-approval-protocol.md)** with the action `Delegate`. The signed request's fields:

| Field | Value |
|---|---|
| `target` | `policy_id`, as text |
| `target_version` | the serial this policy replaces, 0 for none |
| `expected_base_hash` | SHA-256 of the current policy record, 32 zero bytes for none |
| `payload_hash` | SHA-256 of the policy bytes |
| `recipient_key_hash` | null. The recipients are in the payload. |

`ccsd-approver show` renders every policy field in words, the recipients value first. The authority consumes the approval once, as for every approved operation.

**In the development form** `delegate policy apply FILE` makes the authority's core sign the policy bytes with the delegation key.

## The grant

Canonical CBOR, signed by the delegation key:

`[1, grant_id (16 random bytes), revision, policy_id, policy serial, authority store ID, authority incarnation, dependent store ID, dependent incarnation, dependent identity key, dependent receipt issuer (KEYID:PUBKEY), [vault names], lease_ttl, not_before, not_after, depth]`

* `revision` starts at 1 and rises by one with each `extend` and each `confirm`. The **grant digest** is SHA-256 of the grant bytes.
* `lease_ttl` is 60 seconds to 24 hours, and at most the policy's. The default is 900 seconds.
* `not_after` is at most 30 days after `not_before`, at most the policy's longest lifetime after it, and at most the policy's `not_after`. The default is 7 days.
* `depth` is 0. Any other value is refused.
* Both incarnations are bound. A grant is valid for exactly those two incarnations.

**Who signs.** The authority's core signs the grant on an administrator's call, with no approver.

**How the dependent checks a policy and a grant**, in order, at `accept` and for every update:

1. The policy's signature. In the team form: its approval, verified as an ADR 0001 bundle against the pinned roster and threshold, with these differences: the request's action is `Delegate`, its `payload_hash` is the policy's hash, and its store ID and roster epoch are the policy's; the request's own expiry, incarnation and policy epoch are not checked, because they bounded the authority's one consumption; nothing is consumed. In the development form: the pinned delegation key's signature over the policy bytes, and the policy names that same key.
2. The policy's serial is not lower than the highest accepted, and the time is before its `not_after`.
3. In the team form, the cross-store receipt check, below, for the policy and for the grant.
4. The grant's signature, against the key the policy names.
5. That the grant is inside the policy: vaults, `lease_ttl`, lifetime, recipients and `not_after`.
6. That the grant names the dependent's own store ID, incarnation, identity key and, in the team form, receipt issuer, and that its `revision` is higher than the one held.

So a compromised authority core can admit any host the policy allows, and nothing the policy does not allow.

**The cross-store receipt check**, in the team form. The authority writes and ships the audit record of each policy and each grant revision. The record's detail holds the digest of the policy or grant. The record and the issuer's receipt for it travel with the policy or grant. The receiving core checks:

* the receipt's signature, against the pinned issuer key of the other store;
* that the receipt's store and incarnation are the other store's;
* that the receipt's record hash is the hash of the carried record;
* for a policy or grant, that the record's digest is the policy's or grant's.

This check is separate from the own-store check of [ADR 0021](../adr/0021-receipt-verification-in-core.md), which accepts a receipt only for core's own store and record. It applies no `retained_at` age rule to a policy or a grant: those are valid until their own `not_after`.

**Where the ledger lives.** Policies, grants, their states, each grant's count of additions and each grant's open incident record ride in the authority's sealed vault manifest, as the roster and the sync provenance do. Each state change is a vault commit. The manifest hash and counter cover it, each published checkpoint ([ADR 0031](../adr/0031-external-checkpoint-store.md)) includes it, and a backup carries it. A renewal that carries no addition is not a state change and commits nothing. The manifest of a store with no delegation has no delegation field.

## States

At the authority:

| State | Entered by | Renewals |
|---|---|---|
| `Granted` | `delegate grant` | refused |
| `Active` | `delegate activate`, `delegate confirm` | answered |
| `Suspended` | an incident digest from the dependent, a restore of the authority | refused with a signed refusal |
| `Revoked` | `delegate revoke` | refused with a signed refusal |
| `Expired` | the grant's `not_after` | refused with a signed refusal |

`delegate extend` changes no state. It is allowed while a grant is `Active` or `Suspended`. A `Revoked` or `Expired` grant is final: service resumes only with a new grant and a new enrollment.

At the dependent:

| State | Entered by | Releases |
|---|---|---|
| `Accepted` | `delegate accept`, a restart, a lease that ran out, a signed refusal naming `Suspended` | refused |
| `Serving` | a lease applied | answered while the lease is live |
| `Ended` | a signed refusal naming `Revoked` or `Expired`, the grant's `not_after`, `delegate drop` | refused, and the overlay is dropped |

`Serving` is in memory only. The dependent's manifest records `Accepted` and `Ended`.

## How a dependent's policy is capped

A grant adds an overlay to the dependent's policy evaluation. It is outside the dependent's signed policy bytes and does not move its policy epoch. It holds one ADR 0004 `constrain` rule, with each granted vault as a path selector and `socket-release` as the one allowed delivery mode, and one `deny` rule for every action other than `Release` in those vaults. It grants nothing and can only narrow.

The `allow` rules for local UIDs are the dependent's own policy, applied as that store applies any policy: by its administrator in `Development` mode, by its quorum in `Team` mode. Each names `socket-release` (ADR 0012). An intersection that would be empty makes the grant, or a local policy, refused as incompatible at apply, as ADR 0004 does.

The dependent's administrator names the owner UID of the delegated entries at `accept`. The authority cannot set it, as in ADR 0041.

**Release.** A delegated value is released only by `SecretRelease`, under the checks of ADR 0012 with the recorded owner UID as the entry's owner. A peer that is not the owner gets `unknown secret`. The owner gets the value while a lease is live, and `Delegation(NoLease)` otherwise. Every release is audited with the grant ID and the exposure of a copy that cannot be revoked.

## Enrollment

Each side commits before it acts. The operator carries a public key, as in ADR 0019.

| # | Where | Step | Durable record |
|---|---|---|---|
| 1 | dependent | Start `ccsd` in dependent mode (see "Commands"). `delegate enroll` creates the identity key and prints its public key, a SHA-256 fingerprint, the store ID, the incarnation and, in the team form, the pinned receipt issuer of the dependent's own stream. | The identity key's entry |
| 2 | authority | Team form: `delegate policy request FILE --out-dir DIR`, then `delegate policy apply --bundle FILE` with the quorum bundle. Development form: `delegate policy apply FILE`. Done for each policy serial, not for each host. | Vault commit, audit |
| 3 | authority | `delegate grant` builds the grant for step 1's values. Core checks it against the policy, signs it and writes its audit record. In the team form it ships the record and waits for the receipt. | Vault commit `Granted`, audit before the grant leaves |
| 4 | authority | `delegate offer GRANT` returns the offer. | None |
| 5 | dependent | `delegate accept FILE --owner-uid UID` runs the checks above, the vault checks and the policy cap, and returns the acceptance. It holds no value yet. | Vault commit `Accepted` |
| 6 | authority | `delegate activate FILE` takes the acceptance. The dependent's first renewal then brings the values. | Vault commit `Active` |

The operator compares the fingerprint of step 1 with what step 3 shows.

**The offer**, signed by the delegation key: `[1, policy, policy signature or approval bundle, policy audit record, policy receipt, grant, grant audit record, grant receipt, expires_at]`. `expires_at` is `ENROLLMENT_TOKEN_TTL_SECS` (3600) after issue. It is the one-use enrollment token of testing design §8.3, step 4: short-lived, bound to both store IDs, the grant digest, the dependent's identity key and the expiry. The dependent consumes it durably before `accept` returns. A second `accept` of the same offer changes nothing and returns the first result. An offer for a grant the dependent already holds, at the same or a lower revision, is refused. `delegate offer` may be run again while the grant is `Granted`.

**The acceptance**, signed by the identity key: `[1, grant digest, dependent store ID, dependent incarnation, owner UID]`.

## Renewal

The dependent asks every `lease_ttl / 3`. It has at most one request open for a grant. The request is signed by its identity key:

`[1, grant digest, nonce (16 random bytes), sent_at, one-time transport public key, audit head sequence, audit record, sink receipt, held digest, [incident digests], [additions], attestation]`

* `held digest` is SHA-256 over the sorted paths and versions the dependent holds, or 32 zero bytes when it holds none.
* `audit record` and `sink receipt` are the dependent's newest receipted record and its receipt.
* `additions` holds at most 16 entries, see "Adding to a shared vault".
* `attestation` is reserved and empty.

The authority answers with a lease only when all of these hold. Otherwise it answers with a signed refusal.

* The request's signature is the grant's identity key. Its `sent_at` is inside the skew allowance. Its nonce was not seen before: the authority remembers nonces in memory for the longer of one `lease_ttl` and twice the skew allowance.
* The grant is `Active`, the request names its current digest or the digest of the revision before it, and the grant is inside the current delegation policy.
* The time is inside the grant's `not_before` and `not_after`, and before the policy's `not_after`.
* No denial stands on the grant or on the authority's store.
* The authority's store is `Normal`: not fenced, not `reconcile_required`, not migrating.
* Team form only: the dependent's receipt passes the cross-store check, and either it covers the audit head the request names, or its `retained_at` is inside the 60 second lag deadline of ADR 0011.
* The request carries no incident digest. A request that carries one suspends the grant, and its additions are refused.

**A lease**, signed by the delegation key:

`[1, grant digest, nonce, ttl_secs, not_after, one-time transport public key, upload public key, set digest, [sealed values], [addition results], [updates]]`

* The nonce is the request's. A lease answers one request and no other.
* `ttl_secs` is the grant's `lease_ttl`, cut to what is left of the grant. `not_after` is the authority's wall-clock time of issue plus `ttl_secs`.
* `set digest` is the digest of the current paths and versions. `sealed values` holds every value when the request's `held digest` differs from it, and is empty otherwise. A set over the 1 MiB frame bound travels in numbered parts under one lease.
* An **update** is a policy with its signature or approval bundle, a grant revision, or, in the team form, a roster change. In the team form each carries its audit record and receipt. The dependent applies each update, with the full checks of "The grant", before it reads the rest of the lease. `grant digest` names the grant after the updates.

**A refusal**, signed by the delegation key: `[1, grant digest, nonce, reason, grant state, [denial records], [addition results]]`. A refusal that names `Suspended`, `Revoked` or `Expired` makes the dependent zeroize its values at once. `denial records` are the authority's ADR 0010 records for the grant, for the dependent's audit.

**The dependent refuses a lease** when any of these fails, and then keeps its previous lease to its own end:

* the signature is the delegation key of the policy it held before the updates;
* the nonce is its open request's;
* `grant digest` is the grant it holds after the updates;
* `ttl_secs` is at most the grant's `lease_ttl`, and `not_after` is at most the grant's;
* the time is at or after the grant's `not_before`;
* every sealed value opens, and the opened set matches `set digest` and locks in memory.

When values arrive the dependent replaces its whole set and zeroizes the old one. Each refusal is named and audited.

**Time.** The dependent counts `ttl_secs` on `CLOCK_BOOTTIME` from the moment it sent the request, so a suspended host gains no time. It also stops at the lease's absolute `not_after`, read from the wall clock with the skew allowance. Either check ends the lease.

**What is written.** A first lease and every state change are journaled and audited. A renewal that changes nothing and carries no addition writes no journal record, by ADR 0010. Such renewals are counted and written as one summary audit record at the next state change or clean stop. A refused renewal is audited.

**The audit gate.** Every delegation operation is on one side of the gate of [ADR 0032](../adr/0032-complete-audit-deadline-gates-and-restart-shipping.md).

| Side | Operations |
|---|---|
| Gated, refused with code 22 after the deadline | At the authority: policy request and apply, grant, offer, activate, extend, confirm request and confirm, lease issue, the commit of an addition. At the dependent: enroll, accept, the intake of a lease and of each update, the release of a delegated value, an addition. |
| Exempt | Revoke, drop, suspension, expiry, a refusal answer, the intake of a refusal, standing. |

After any restart a store is at the deny age until its new audit epoch is covered: by a receipt where the store pins an issuer, by the shipper's acknowledgement where it does not (ADR 0021). Until then the dependent's releases, and the authority's lease issue, answer code 22.

**What flows up.** An attributed leak incident on a delegated entry makes the dependent take the response of [ADR 0006](../adr/0006-monitoring.md) for the ADR 0010 lease or session it is attributed to. Its next request carries the incident's digest, at most 16 in one request. The authority moves the grant to `Suspended` and keeps one open incident record for the grant. `Suspended` is a ledger state, not an ADR 0010 denial, so it can be lifted. This report comes from the dependent's core. It is not an ADR 0006 monitor report.

## Adding to a shared vault

A dependent can add a new name to a shared vault when the policy's `additions` allows it. It cannot replace or retire. The authority stays the only writer: an addition is a request the authority commits, never a write at the dependent.

**The upload key.** The authority makes one X25519 key pair for each lease it issues, sends the public key as the lease's `upload public key`, and keeps the private key in memory for one `lease_ttl`. A restart of the authority loses every upload key.

**An addition**: `[path, upload key hash, addition nonce (16 random bytes), one-time public key, sealed value]`. The dependent makes a fresh X25519 key pair for each addition. The sealing is the transport sealing above, between that key and the named upload key, salted with the addition nonce, under its own domain label, with additional data that names both store IDs, both incarnations, the grant digest, the addition nonce and the path. Several additions may name one upload key.

1. An administrator at the dependent runs `ccsd-ctl secret store --path /VAULT/PATH`, as for any static secret. `--owner-uid` may be left out. When given it must equal the grant's owner UID.
2. The dependent's core checks that it holds a live lease for the vault, that `additions` allows it, and that it holds no entry at that path. It seals the value to the upload key of its current lease and holds the addition in memory.
3. The addition rides in the dependent's next renewal request. The dependent sends that request as soon as it has none open.
4. The authority runs every renewal check first. It then checks, for each addition:
   * the upload key is one it still holds, else `UploadKeyUnknown`;
   * the path is in a vault of the grant;
   * no version of the path exists or ever existed in the authority's store, active or retired, else `PathExists`;
   * the value opens and is a valid static secret of ADR 0012;
   * the grant's count of additions is under the policy's additions cap, the set stays inside the policy's caps, and the store has room for the entry, else `CapExceeded` or `VaultFull`.
5. The authority stores version 1 for the policy's owner UID, records `added_by: [grant_id, dependent store ID]` on the entry, and raises the grant's count, in one vault commit.
6. The lease, or the refusal, carries an `addition result` for each path: `stored` or the named refusal.
7. `secret store` at the dependent returns `stored` only on that result. On a named refusal it returns the refusal. When no answer comes it returns `unknown outcome`. In every case the dependent zeroizes the value and keeps nothing pending.

After `unknown outcome` the entry may exist at the authority. The dependent's next renewal then brings it, and running the command again answers `PathExists`.

Rules that follow:

* `added_by` is its own manifest field. It is not the sync provenance of ADR 0041 and does not make the authority refuse a later `secret store` on the path.
* The count of additions belongs to a `grant_id`. It carries over each `extend` and `confirm`. A new grant starts at zero.
* The store never prunes a retired entry (ADR 0041), so a path once used cannot be added again.
* Every other dependent of the vault receives the new entry at its next renewal.
* An addition is audited at both stores, with the grant ID.
* Replacing or retiring an entry of a shared vault happens at the authority, with `secret store` and `secret retire` there. Each dependent then receives the new set.

## Expiry, revocation, extension and confirmation

* **Lease over.** The dependent zeroizes every delegated value and records the expiry as a revoke, which ADR 0010 journals. Its local vaults are not affected. A later lease resumes service.
* **Grant over.** At the grant's `not_after` each side marks it ended.
* **Revoke.** `delegate revoke GRANT` at the authority is a denial under ADR 0010, issued by a responder, with the denial scope `grant`. It is an `emergency_stop` at once and a `durable_revocation` once it is in the preallocated latch. Under a journal fault it still succeeds through the latch, and its acknowledgement carries `journal_recorded: false`. The `Revoked` vault commit is then owed, and the latch decides at restart. Once the `Revoked` commit is durable the manifest is the durable denial and the latch slot is released, so revokes do not use up the latch. Nothing is pushed. A dependent that can be reached learns it from the refusal to its next request. One that cannot be reached stops at the end of its lease.
* **Drop.** `delegate drop GRANT` at the dependent, by a responder, zeroizes the values and ends the grant there, by the same latch rule.
* **Extend.** `delegate extend GRANT` signs a revision with a later `not_after`, before the current one passes. The authority signs it alone, on an administrator's call, inside the policy. Renewal never moves the hard limit. The policy's own `not_after` is the limit no host can move.
* **Confirm.** `delegate confirm` moves a `Suspended` grant to `Active` with a revision that names the authority's current incarnation and clears the grant's incident record. It resumes authority. In the team form it needs a quorum (ADR 0004): `delegate confirm request GRANT --out-dir DIR` writes an ADR 0001 request with the action `DelegateResume`, whose `target` is the `grant_id`, `target_version` the current revision, `expected_base_hash` the current grant digest, and `payload_hash` the digest of the revision, and `delegate confirm --bundle FILE` consumes it. In the development form `delegate confirm GRANT` is an administrator's call.

A revision reaches the dependent as an update in its next lease.

**What expiry does not take back.** A Tier 0 static credential has no implied remote expiration, and local expiry blocks the next managed authorization, not a copy already made ([security design](../DESIGN.md)). A delegated secret the dependent released stays with its owner after the lease, the grant or a revoke. Only rotation at the upstream ends it. Expiry bounds what the dependent's core will release next. It bounds nothing a workload holds.

**The bound an operator can state.** After a revoke, or after the authority stops, the dependent releases a delegated secret for at most `lease_ttl` plus the skew allowance.

## The dependent's local authority

In a shared vault the dependent's side may apply local `allow` rules under the overlay, add a new name where the policy allows it, and read the standing. Refused by name in a shared vault at the dependent: a `secret store` on a path it holds, `vault import`, a sync import, retire, rotation, and `secret sync` out of it. A dependent's local vaults are its own.

A shard migration ([ADR 0019](../adr/0019-shard-enrollment-and-migration.md)) is refused at `begin` on a store that holds a grant that is not ended, as authority or as dependent.

## Transport

Core stays networkless. It serves the delegation messages on its Unix socket.

The authority's host runs a supervised `ssh -N -R` to each dependent's sshd. It puts the authority core's socket on the dependent's host, in the way [ADR 0022](../adr/0022-operator-seal-service.md) item 8 puts the seal socket on the CCSD host, with the same sshd settings. The authority's key at each dependent is restricted to that one forward and gives no shell. No dependent gets a login on the authority's host.

`ccsd-delegate-relay` runs on the dependent's host as the ssh login user that owns the forwarded socket. A supervisor starts it, not core. It asks its core for a signed request, writes it to the forwarded socket and hands the answer back. It holds no key. The dependent's core admits it by `--delegate-relay-uid`, for those two messages only. `ccsd-ctl delegate renew` does one such exchange by hand.

The authority's core sees its own host's ssh client as the peer. It admits that UID, named by `--delegate-forward-uid`, for the renewal message only, and decides from the request's signature, never from the peer. Every frame is signed by its sender, and every value is sealed. So the relay, the forward and the ssh accounts see IDs, nonces and ciphertext only. A carrier that drops or delays frames can only cause an expiry.

No key is taken on first contact. The dependent's identity key is named in a grant after an operator compared its fingerprint. The delegation key is named in a policy the pinned root verifies. Each one-time key is inside a frame one of those two signed. There is no interactive handshake.

## Failures

* **Authority down.** Dependents stop within one lease. It is the availability cost of the time bound.
* **Authority stopped uncleanly.** It starts in `reconcile_required` (ADR 0010) and answers no renewal until a responder runs `ccsd-ctl reconcile confirm`. Its grants keep their states.
* **Dependent stopped uncleanly.** It starts in `reconcile_required`. A responder confirms, and then one renewal brings the values. A clean restart needs the renewal and the cover of its new audit epoch.
* **Authority restored** ([ADR 0027](../adr/0027-fencing-wired-into-daemon-and-restore.md), [ADR 0039](../adr/0039-ctl-restore-fencing-and-hardened-profile.md)). The new incarnation is fenced, then `reconcile_required`, and answers no renewal in either. Every grant in the restored manifest that was `Active` is `Suspended`, and names the old incarnation. Each needs `delegate confirm`. A restore from a manifest older than the last published checkpoint is refused ([ADR 0033](../adr/0033-ctl-restore-with-external-freshness.md)). A revoke whose commit was never published, or a restore under `--development-reset`, is not caught by that check. The suspension and the confirm are the guard then.
* **Old authority still running after a restore.** It holds the delegation key in memory. For a store with grants that are not ended, item 1 of the fencing evidence (ADR 0010, [ADR 0025](../adr/0025-writer-fencing-state-machine.md)) includes proof that the old authority's forward is closed at each dependent's sshd, and expiry-wait evidence covers the longest `lease_ttl` in the manifest plus the skew allowance. A dependent that has applied a grant revision for the new incarnation refuses every lease that names an older digest.
* **Dependent restored.** The restored dependent is fenced, then `reconcile_required`. Item 1 of its fencing evidence includes the authority's `delegate revoke` of the old grant. The authority then issues a grant for the new incarnation with `delegate grant`, and enrollment runs again from step 3.
* **Authority suspected compromised.** The old delegation key is treated as exposed. A policy that names another key is signed, no grant is confirmed under the old one, and every delegated secret is rotated upstream.
* **Dependent suspected compromised.** Revoke its grants, rotate every secret they covered, and review every entry it added.
* **Delegation key replaced, team form.** The key is named in the policy. Another key needs a policy serial from the quorum, then `delegate extend` for each grant. Both reach each dependent as updates in a lease the old key signed.
* **Delegation key replaced, development form.** The key is the pinned root, so it is never taken as an update. Each dependent drops its grants from that authority, starts with the new root and enrolls again.
* **Policy replaced.** The policy reaches each dependent as an update. A grant outside it is refused renewal with a signed refusal.
* **Roster changed, team form.** ADR 0001 makes what was signed under an older roster epoch stale. The authority answers no renewal under the old policy until the quorum signs a serial under the changed roster. The dependent takes a changed roster only as an ADR 0001 roster change that its pinned roster signed, carried as an update with the full request and signatures. It records the changed root's digest in its manifest, then takes the policy.

## Crash behavior

Each step commits before it acts and is safe to repeat. A dependent that crashes holds no value and no pending addition. A renewal whose answer was lost is asked again with a fresh nonce. An addition is not sent again. A crash between the authority's commit and its answer leaves a state the next call reports.

## Parameters

| Parameter | Default | Bounds |
|---|---|---|
| `lease_ttl` | 900 s | 60 s to 24 h, and at most the policy's |
| Grant lifetime (`not_after` minus `not_before`) | 7 days | at most 30 days, and at most the policy's |
| Renewal interval | `lease_ttl / 3` | fixed |
| Offer life | 3,600 s (`ENROLLMENT_TOKEN_TTL_SECS`) | fixed |
| Clock skew allowance (`--delegation-skew-secs`) | 60 s | 0 to 300 s |
| Audit lag at renewal, team form | 60 s | ADR 0011 |
| Nonce memory at the authority | the longer of one `lease_ttl` and twice the skew allowance | fixed |
| Upload key life | one `lease_ttl` | fixed |
| Entries in one grant | the policy's cap | at most 1,024 |
| Value bytes in one grant | the policy's cap | at most 32 MiB |
| Additions by one grant | the policy's additions cap | at most the entry cap |
| Additions in one request | | at most 16 |
| Incident digests in one request | | at most 16 |
| `depth` | 0 | 0 only |

## Commands

| Where | Command | Caller |
|---|---|---|
| dependent | `ccsd ... --dependent --delegation-root FILE [--delegation-receipt-issuer KEYID:PUBKEY] --delegate-relay-uid UID [--delegation-skew-secs N]`, with the store, seal and audit flags every core takes | start |
| dependent | `ccsd-ctl delegate enroll` | administrator |
| dependent | `ccsd-ctl delegate accept FILE --owner-uid UID` | administrator |
| dependent | `ccsd-ctl delegate renew GRANT` | administrator |
| dependent | `ccsd-ctl secret store --path /VAULT/PATH` in a shared vault: an addition | administrator |
| dependent | `ccsd-ctl delegate drop GRANT` | responder |
| dependent | `ccsd-delegate-relay --core-socket PATH --authority-socket PATH` | the ssh login user |
| authority | `ccsd ... --delegate-forward-uid UID [--delegation-skew-secs N]` | start |
| authority, team form | `ccsd-ctl delegate policy request FILE --out-dir DIR`, `delegate policy apply --bundle FILE` | administrator, with the quorum bundle |
| authority, development form | `ccsd-ctl delegate policy apply FILE` | administrator |
| authority | `ccsd-ctl delegate grant --policy ID --to-key HEX64 --to-store HEX32 --to-incarnation N [--to-receipt-issuer KEYID:PUBKEY] --vault NAME ... [--lease-secs N] [--lifetime-secs N]` | administrator |
| authority | `ccsd-ctl delegate offer GRANT --out FILE`, `delegate activate FILE`, `delegate extend GRANT --lifetime-secs N` | administrator |
| authority, team form | `ccsd-ctl delegate confirm request GRANT --out-dir DIR`, `delegate confirm --bundle FILE` | administrator, with the quorum bundle |
| authority, development form | `ccsd-ctl delegate confirm GRANT` | administrator |
| authority | `ccsd-ctl delegate revoke GRANT` | responder |
| both | `ccsd-ctl delegate standing [GRANT]`: policies, grants, states, lease end and additions. No value. | administrator |

`--delegation-root FILE` holds one delegation root. `--delegation-receipt-issuer` and `--to-receipt-issuer` are required in the team form and refused in the development form.

## Numbers

Delegation has its own wire types (enroll, policy request and apply, grant, offer, accept, activate, the relay's request fetch and answer hand-back, renew with its lease and refusal answers, revoke, extend, confirm request and confirm, drop, standing), journal record types, audit actions, the refusal family `Delegation(f)`, the approval actions `Delegate` and `DelegateResume`, and the denial scope `grant`. The manifest fields, the journal types and the denial scope raise `store.format`. This document fixes no numbers.

## Out of scope

* Issued derivatives, every Tier 1 entry and every Tier 2 entry.
* A dependent that grants onward.
* Attested release.
* Push revocation.
* More than one authority for one grant.
* A dependent that replaces or retires an entry of a shared vault.
* An addition made while the authority cannot be reached.

## Required evidence

Library tests, then process tests with the real `ccsd`, `ccsd-ctl`, `ccsd-approver`, `ccsd-delegate-relay`, `ccsd-seal-service`, the audit sink with a pinned issuer, and the checkpoint store, over real OpenSSH. Tests 1 and 4 to 20 run in both forms unless they name one.

| # | Test | Passes when | Defeat run |
|---|---|---|---|
| 1 | Enrollment | The dependent releases a delegated static secret byte for byte to its owner UID, and `unknown secret` to any other. No value and no private key is in any file, frame, log or output on either host (planted-value scan with a positive control). | Write the values to disk |
| 2 | Forms and preconditions | Team form: a store with no pinned issuer is refused by name. Development form: it enrolls, serves, renews and expires with no roster and no receipt. Refused by name: a `Development`-mode authority in the hardened profile, a development-form root at a hardened dependent, an offer in the other form, a start with a different root while a grant is live, and in the hardened profile a dependent whose lock limit is under the cap. | Skip the issuer precondition; accept an offer in the other form; ignore the recorded root |
| 3 | Bad policy or grant | Each is refused by name with nothing changed. Both forms: a wrong signing key, a lower serial, a missing recipients value, a policy past its `not_after`, a grant outside its policy in vault, lease, lifetime, recipients or `not_after`, another dependent's key or incarnation, a lower revision, an expired offer, an offer for a grant already held, `depth` not 0, a vault holding a Tier 1 entry or a `derivative` secret, the vaults `ccsd` and `melt`, a vault the dependent holds locally or shares itself, an empty policy intersection. Team form: a policy below quorum, a wrong roster, a stale roster epoch, a missing or mismatched audit record or receipt, a receipt from another issuer. A second `accept` of one offer changes nothing. | Skip the policy check; skip the receipt check |
| 4 | Nothing bound is copied | An authority ciphertext, approval or ADR 0010 lease presented to the dependent as its own fails its binding checks. A sealed value relabelled with another path, version or grant does not open. | Drop the additional data |
| 5 | Lease limits | A lease with a `ttl_secs` or `not_after` beyond the grant's, or before `not_before`, is refused. Releases stop at the expiry second on a suspended and resumed host, and at the wall-clock limit with the skew allowance. Local vaults still release. | Skip the expiry check; skip the ceiling check |
| 6 | Restart and disk | A restarted dependent releases nothing before a renewal and before its new audit epoch is covered. A second core opened on a copy of every file the dependent ever wrote, with every frame the carrier ever saw and no seal instance, releases nothing. | Persist a transport key |
| 7 | Renewal refusals | A replayed request inside and outside the skew allowance, a replayed lease, another request's nonce, a stale `sent_at`, a wrong grant digest, a standing denial, and a fenced, migrating or `reconcile_required` authority each refuse, and the previous lease runs out. Team form: an audit receipt that neither covers the head nor is inside the lag deadline refuses, and a quiet dependent with no new audit record still renews. | Accept any nonce |
| 8 | Renewal writes | A day of unchanged renewals adds no journal record, no vault commit and no checkpoint on either side, and one summary audit record. | Journal each renewal |
| 9 | Updates and authority changes | An extended grant and a replaced policy each reach the dependent in a lease and take effect. A replace and a retire at the authority reach the dependent as a new set. An update that fails its checks leaves the old state. A grant outside a replaced policy stops. A policy's own `not_after` stops its grants. Team form: a replaced delegation key and a roster change arrive as updates. Development form: a policy naming another key is refused as an update. | Skip the update's checks |
| 10 | Revoke and drop | After `delegate revoke` a reachable dependent zeroizes at its next request, and a partitioned one within `lease_ttl` plus the allowance. A revoke by a non-responder is refused. A revoke under a journal fault succeeds through the latch, survives a restart, and its slot is free after the owed commit. More than 256 revokes succeed. `delegate drop` ends the grant at the dependent. | Ignore the latch at restart |
| 11 | Hard limit | Renewal past the grant's `not_after` is refused, and the grant is final on both sides. An `extend` before it moves the limit inside the policy. An `extend` past the policy's limits, or of an `Expired` or `Revoked` grant, is refused. | Let renewal move `not_after` |
| 12 | Authority restore | A restored authority answers no renewal while fenced or `reconcile_required`. Every grant is `Suspended` until `delegate confirm`, which in the team form needs a quorum bundle. A grant revoked before the last checkpoint stays revoked. A stale manifest is refused. Without proof that each forward is closed, fencing does not activate. A lease from the old incarnation is refused once the confirmed revision is applied. | Skip the suspension; skip the incarnation check |
| 13 | Dependent restore | A restored dependent serves nothing. Its fencing does not activate without the authority's revoke of the old grant. The old incarnation's request is refused. A new grant and enrollment resume service. | Accept any incarnation |
| 14 | Unclean stop | Each side answers or serves nothing in `reconcile_required` until a responder confirms. Grants keep their states. | Serve in `reconcile_required` |
| 15 | Upward incidents | An attributed incident at the dependent takes the ADR 0006 response there and suspends the grant at the authority. A request with an incident and an addition suspends and stores nothing. A flood of digests, and a replayed request after a confirm, add no second incident record. Only `delegate confirm` resumes, and in the team form only with a quorum bundle. | Resume with no confirm |
| 16 | Local authority, release and audit | In a shared vault at the dependent, a `secret store` on a held path, `vault import`, a sync import, retire and sync out are refused by name. At the authority, a store of a Tier 1 entry into a shared vault, and a store past a grant's caps, are refused by name. A local rule wider than the overlay grants nothing more. Every release is audited with the grant ID and the exposure. Each gated operation is refused with code 22 after the deadline, and each exempt one is not. A shard migration is refused at `begin`. A path under `/ccsd/delegation/` is refused by import, store, retire, sync and release. | Drop the overlay |
| 17 | Transport peer | A renewal from a peer UID other than the forward's is refused. The forward's UID is refused every other message. The relay's UID at the dependent is refused every message but the two it carries. | Admit any peer |
| 18 | Adding to a shared vault | A dependent adds a new name: the authority holds version 1 with `added_by`, the adding dependent and a second dependent of the vault both release it, and no value is on either dependent's disk. The authority then replaces and retires that entry. Refused by name with nothing stored: a path that exists, a path that was retired, a path outside the grant's vaults, a value that is not a valid static secret, a policy with `additions` `none`, an addition past the additions cap or the entry cap, an unknown upload key after an authority restart, a wrong `--owner-uid`, no live lease, and a suspended grant. With the authority unreachable the command returns `unknown outcome` and keeps nothing. With the answer dropped after the commit, the next renewal brings the entry and a rerun answers `PathExists`. A replace and a retire at the dependent are refused. | Let a dependent replace an entry; keep a pending addition on disk; skip the additions cap |
| 19 | Vaults | A local vault on a dependent is never sent, survives a lease expiry, and is unaffected by a revoke. A grant for a vault the dependent holds locally is refused, and so is a policy for a vault the store holds as a dependent. One store is authority for one vault and dependent for another. An entry at `/NAME` travels with the vault `NAME`. | Send every vault |
| 20 | Crash | A kill at each committed step on each side, and between an addition's commit and its answer, leaves no delegated value released without a live lease and no pending addition. | Act before the commit |

In the hardened profile a dependent also passes the isolation and verified-artifact gates every core passes ([ADR 0028](../adr/0028-reproducible-artifacts-and-signed-manifest.md), ADR 0030), with memory locking and no core dumps checked.

## References

[ADR 0042](../adr/0042-delegated-stores-with-expiring-grants.md) for the decisions. [PRD](../prd.md) §3, §4, §7. [Security design](../DESIGN.md). [Testing design](../testing-design.md) §8, scenario D-15.
