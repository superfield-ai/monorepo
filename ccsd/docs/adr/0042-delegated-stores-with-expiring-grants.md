# ADR 0042: Delegated stores with expiring grants

**Status:** Proposed. No code, no wire type, no test exists. Written before the code, as [testing design](../testing-design.md) "Before enabling the relevant capability" requires.
**Date:** 2026-12-21
**Scope:** [PRD §3, §4, §5, §7 and P3, P7, P9](../prd.md), [security design](../DESIGN.md) (threat model, "Secret handling and tiers", the attack table, "Isolated agents and independent vault shards"), [architecture §1 to §5](../architecture.md), [testing design §8](../testing-design.md#8-suite-d--vault-shard-creation-deployment-and-access).
**Reviewers / acceptance evidence:** Pending. The owner made seven decisions on 21 December 2026, recorded under "Owner decisions". The dedicated protocol review the security design requires has not happened.
**Supersedes / superseded by:** None. Amends the PRD exclusion of fleet distribution and of a standing subscription between stores, for delegated stores only (owner decision, 21 December 2026). When built it amends the records listed under "Records this one amends when built".

**The design itself is in the [specification](../specs/delegated-stores.md).** This record holds why it is that way: the request, the prior art, the decisions, the alternatives and the history. It repeats no format, check or parameter. Where the two differ, the specification is the design and this record is out of date.

## Context

A new host gets secrets in three ways today. An administrator types them into a fresh store. An operator restores a backup, which moves the whole store and fences the old host ([ADR 0039](0039-ctl-restore-fencing-and-hardened-profile.md)). An operator copies named static secrets by hand ([ADR 0041](0041-operator-run-secret-sync-between-stores.md)). In each case the new host then holds its secrets with no time limit, and no other store can take them back.

The owner asked on 21 December 2026 for a fourth way. One CCSD instance, acting with higher authority, initializes another host peer to peer. It grants time-bound permission to part of its vault. The permission must expire when the dependent instance is not reauthorized.

### Prior art

A review of 21 December 2026 compared the best designs for this problem, not the most used products. It was made from general knowledge and not checked against primary sources on that day. Each row names what this record takes.

| Reference | What it does | What this record takes |
|---|---|---|
| Macaroons, Biscuit | A long-lived token carries a third-party caveat. It works only with a fresh, short-lived discharge from the third party. | The grant and the lease are two objects. The grant is long-lived and useless alone. The lease is the short discharge. |
| Kerberos | A ticket has a short life and a "renewable until" limit. | Two clocks: a short lease and a hard end for the grant. |
| TUF, Uptane | A timestamp role must be signed again often, or clients treat everything as expired. Root keys are threshold-signed and rotate by a signed chain. | A lease that is not renewed is a freeze, and it expires. In the team form the trust root is the approver roster. |
| SPIFFE and SPIRE | An agent renews a short identity or loses it. The agent keeps workload material in memory. | Renewal or expiry. Delegated values live in memory only. |
| Certificate Transparency, Sigstore Rekor, Tailscale tailnet lock | An authorization is valid only with proof that it sits in an append-only log. | A policy or a grant is accepted only with its audit record and the sink's receipt for it. |
| Attested key release (AWS Nitro Enclaves with KMS, Azure Secure Key Release, Keylime) | A key is released only against a hardware quote of the exact measured build. | A reserved field. Not built. It is the hardened answer to the dependent's own timer. |
| Apple iCloud Keychain circle, nShield Security World | An existing trusted member or a card quorum admits a new member. | The quorum decides what may be admitted. By owner decision it signs a policy once, and the authority admits each host inside it. |
| Vault dynamic secrets, cloud STS | The provider expires the credential, not the holder. | A secret that can be issued as a derivative is never copied. See "Why issued derivatives are left out". |

Rejected as models: a seed file that holds keys with no expiry (Conjur followers), and a static credentials file as the first secret (1Password Connect).

### Trust assumptions

* The authority's host is trusted, and in the team form its approver quorum, as for every store ([security design](../DESIGN.md), threat model). A compromised authority core can read the delegation key, as it can read every active key. The delegation policy is the ceiling on what that key can grant.
* The dependent's host is trusted only while its lease is live and its build is honest. A compromised dependent host is not contained for what it already holds.
* The carrier between the two hosts is not trusted. It may drop, delay, replay or reorder frames.
* The two clocks may differ. In the team form each store has a sink with a pinned receipt issuer under separate administration ([ADR 0011](0011-audit-receipts.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md)). The local sink of ADR 0023 gives no guarantee against its own host, and a receipt issuer can sign for a record nobody retained. One sink that both hosts reach is not assumed.

## Decision

Adopt delegated stores as the [specification](../specs/delegated-stores.md) states them. In short: an authority store shares named vaults of Tier 0 static secrets with a dependent store under a grant inside a delegation policy, quorum-signed in the team form, the dependent serves them from memory only while a relay keeps renewing a short lease, and nothing bound to one store is copied to the other.

The decisions that shaped it, each with its reason:

| Decision | Reason |
|---|---|
| A grant and a lease are two objects | Macaroon and Kerberos model: the long-lived object is useless without a fresh short one, so expiry needs no action by anyone. |
| The quorum signs a policy, the authority signs each grant | Owner decision 2. The roster stays the trust root, and the policy is the ceiling on a compromised authority core. |
| Recipients is a required, explicit policy field | ADR 0001 makes an implicit recipient invalid. The open value, any key an administrator names, is what the owner's second decision allows. |
| Only Tier 0 static secrets | PRD §4 forbids exporting a Tier 1 root, and only the dependent's own timer would bound a copy. |
| Values in the dependent's memory only | A stolen disk then holds nothing, a renewal writes nothing (ADR 0010), and seal migration, KEK rotation and backup at the dependent need no new rule. |
| Values cross as sealed plaintext, never as ciphertext | The testing design forbids copying ciphertext between shards and asks that destination keys encrypt anew. ADR 0041 does the same. |
| The policy's approval travels as evidence the dependent checks | An ADR 0001 approval is bound to one store and consumed once there. The dependent must not be able to consume it. |
| A cross-store receipt check, separate from ADR 0021's | ADR 0021 accepts a receipt only for core's own store and record. |
| Both incarnations in every grant and lease | ADR 0010 and ADR 0025 invalidate anything bound to an older incarnation. |
| The ledger in the sealed vault manifest | A restore gives a new journal (ADR 0005). The manifest is what a backup carries and what a checkpoint covers. |
| Revoke is an ADR 0010 denial with its own scope | A denial must stay possible under a journal fault, which only the latch gives. |
| A nonce for each request, no sequence number | A sequence number would have to be journaled at every renewal. The authority's nonce memory and the request's send time bound a replay. |
| `delegate confirm` needs a quorum in the team form | ADR 0004: resuming authority requires quorum. The owner's second decision covered grant and extend only. |
| Two forms: team and development | Owner decision 3. A development administrator is a UID with no key, and a store that trusts its shipper's word has no receipts (ADR 0021, ADR 0024). So the development form pins the delegation key and checks no receipt, and the hardened profile refuses it on both sides. A `Team`-mode store cannot be a development-form authority, and can be a development-form dependent. |
| A vault is a named top-level path of one store | Owner decision 5. Canon has no vault inside a store, and one core owns one store (ADR 0003). A name over a prefix changes no format. |
| An addition is written through to the authority, and nothing is queued | The PRD excludes multi-writer stores. One writer orders every change, so there is no conflict to resolve and no pending value on a dependent's disk. |
| A dependent adds and never replaces or retires | Owner decision 6. A replace erases the old version at the authority (ADR 0012), so one dependent could destroy a credential for every host. |
| Tier 1 entries stay out of shared vaults | PRD §4. The owner's local vault is where they go. |
| The vaults `ccsd` and `melt` are never shared | Core's own entries live under `/ccsd`. Melt writes Tier 1 entries under `/melt/db/` on every host, so a top-level `melt` vault could never be shared or accepted. |
| The dependent records its root's digest | A restart with another root file would otherwise change the authority or the form. |
| An addition names its upload key, and has its own one-time key and nonce | The authority holds several upload keys at once, and one may be lost at a restart. |
| `added_by` is not sync provenance | ADR 0041 refuses a store on a path with sync provenance, and the authority must be able to replace what a dependent added. |
| The authority refuses a store that would pass a grant's caps | A set past its caps would stop every dependent of the vault at its next renewal. |
| An extension must come before the grant ends | An ended grant drops its overlay at the dependent, so nothing could carry a late extension there. |
| The policy has no delivery-mode list | A delegated entry is released only by `SecretRelease`, so `socket-release` is the one mode. |
| The two long-lived keys are vault entries, as ADR 0040's signing keys are | Seal migration, KEK rotation and restore rewrap only what is in the vault (ADR 0026, ADR 0029). |
| Suspension is a ledger state, not a denial | An ADR 0010 denial is never cleared, so a suspended grant could never resume. |
| A revoke's latch slot is released after its vault commit | The latch has 256 slots for the life of a store, and a full latch stops core. |
| Updates ride in the lease, and the lease names the grant digest | It is the only path to a dependent after enrollment, and it keeps an extension from taking effect unlogged. |
| The dependent enforces the lease ceiling from the grant | A compromised authority core could otherwise sign any lease length. |
| The relay runs as the ssh login user | The forwarded socket is 0600 to that user (ADR 0022). A child of core under another UID needs capabilities the hardened check forbids (ADR 0030). |
| `ssh -R` from the authority | It is ADR 0022 item 8's shape. `-L` would give every dependent a login on the authority's host. |
| The grant's cap is an injected ADR 0004 `constrain` rule | One mechanism for one question, in existing terms. |
| No new dependency | "Buy versus build", step 2: a Biscuit or macaroon library would carry CCSD's own authorization model. |
| The offer is the one-use enrollment token | Testing design §8.3, step 4, asks for one, bound to the store, the key and an expiry. It is not journaled at the authority, as ADR 0019's token is not. |
| No key on first contact | ADR 0041 rejected "a standing subscription with an enrolled key" on findings S1 and S2, an unauthenticated key exchange. Here every key is named in a logged grant or a quorum-signed policy before it is used. |

### Why issued derivatives are left out

The prior art says a secret that can be issued as a derivative should never be copied, and the provider should enforce its expiry. The specification leaves issued derivatives out of scope because canon does not give the parts today. A later record must settle them:

  * Core runs no SQL. `PgIssueAdapter` runs in the broker's process family ([ADR 0015](0015-database-issuance-and-session-termination.md)), with the admin credential through a broker session of at most 60 seconds ([ADR 0014](0014-postgres-rotation-model.md)).
  * No adapter method extends an expiry, and no wire path carries an issued secret through core to another store.
  * The issued secret is `<login>:<password>`, and every issuance is labelled `weak_path`.
  * `VALID UNTIL` denies new logins only. Open sessions need termination with an observed status (`provider_confirmed`, `pending`, `residual`, `failed`), and CCSD never reports an invalidation it has not observed.
  * A role renewed without end stays an outstanding derivative, which blocks a rotation job ([ADR 0007](0007-rotation-and-releases.md)).

### Open for the protocol review

1. How a dependent learns that an authority incarnation was superseded, without trusting the old authority. A signed checkpoint-store statement in each lease is one candidate. It would amend ADR 0031.
2. Whether the cross-store receipt check should also require a second signer, since a receipt issuer alone can sign for an unretained record.
3. How large the hardened install check's memory-lock bound should be for a dependent. ADR 0030 passes at 1 MiB, far under a grant's value cap.

### Scope change

The PRD excluded centralized fleet secret distribution, and ADR 0041 says no daemon, schedule, listener or standing subscription copies between stores. Renewal by a relay is a standing subscription. The owner accepted one exception on 21 December 2026, for delegated stores only. Its limits: a delegation policy names every vault that may be shared, in the team form the quorum signs it and every policy and grant is logged, nothing is granted by default, and the subscription can only keep alive what the policy allows. ADR 0041's own copy stays operator-run.

### Owner decisions, 21 December 2026

Given in conversation. Decisions 1 to 4 and 6 were each a choice between two stated consequences. Decision 5 was volunteered.

1. **Renewal runs unattended.** A relay process on each dependent host renews with the authority host. Rejected: a person or a runbook sends each renewal with `ccsd-ctl delegate renew`, which would keep the PRD unchanged and make short leases impractical. That command still exists for a host with no relay.
2. **People do not sign each grant.** The quorum signs a delegation policy once, and the authority host issues and extends grants alone inside it. Rejected: a quorum bundle for each grant and each extension. Accepted with it: a compromised authority host can admit any host the policy allows, and the audit log is the only check.

3. **Delegation works between development stores with one administrator.** The specification gains a development form: the authority's core signs the policy, the dependent pins that key, and no receipt is checked. Accepted with it: a compromised development authority can grant anything it holds. The hardened profile refuses the form. Rejected: requiring a roster and an off-host sink everywhere, which would keep today's development hosts from delegating.
4. **No issued database logins in the first build.** Static secrets only. Database passwords on a new host are set up as before.
5. **Named vaults.** An instance has several named vaults. A shared vault is synced. A second vault on a delegate is not, so that ephemera do not pollute a shared vault. The owner's "parent" or "delegator" is the specification's authority, and "delegate" is its dependent.
6. **A delegate adds, and does not replace or retire.** What a delegate adds to a shared vault reaches the parent. Replacing and retiring happen at the parent. The owner's words: "let's keep it simple".
7. **Melt follows the CCSD vault contract, not the reverse.** A vault stays one top-level name, and the vault `melt` stays local to its host. Melt is pre-alpha and promises no path compatibility. The owner's words: "assume melt is pre-alpha and no compatibility promises exist. Update melt to do the ccsd contract". Rejected: a vault at any path depth, which would let today's `/melt/...` paths be shared in place at the cost of an overlap rule. By a further owner decision of the same day, `melt cred` is a pass-through of CCSD, which is built into the `melt` program, so the delegated store commands are reached through it unchanged. Both are in [Melt's decisions](../../../melt/docs/decisions.md), under 21 December 2026.

Decided from canon, with no owner question:

* Only Tier 0 static secrets (PRD §4).
* No ciphertext, approval or lease copied between stores (testing design §8).
* Both incarnations bound (ADR 0010, ADR 0025).
* `delegate confirm` needs a quorum in the team form (ADR 0004: resuming authority requires quorum). The owner's second decision covered grant and extend, not this.
* The team form needs a pinned receipt issuer on both stores (ADR 0021, ADR 0024).
* An addition is written through to the authority, with no offline queue (PRD §3: no multi-writer stores).
* Tier 1 entries are refused in a shared vault (PRD §4).
* Revoke as an ADR 0010 denial.
* The ledger in the sealed manifest (ADR 0005).
* `ssh -R` from the authority (ADR 0022 item 8).
* No new dependency ("Buy versus build", step 2).

Defaults that are cheap to change: the lease and lifetime numbers, the skew allowance, the caps, and memory-only values.

### Records this one amends when built

[ADR 0001](0001-approval-protocol.md): the actions `Delegate` and `DelegateResume`, and a recipients value an administrator may fill. [ADR 0004](0004-policy.md): an overlay rule outside the signed policy bytes. [ADR 0005](0005-sealing-and-recovery.md): what the sealed manifest holds. [ADR 0006](0006-monitoring.md): an incident reported by a dependent's core. [ADR 0010](0010-denial-durability-and-fencing.md) and [ADR 0025](0025-writer-fencing-state-machine.md): the denial scope `grant`, a latch slot released after its vault commit, the store format, and item 1 for a store with grants. [ADR 0012](0012-released-static-secrets.md): a release from a value held in memory, and a store that arrives as an addition. [ADR 0019](0019-shard-enrollment-and-migration.md): `begin` refused on a store with a grant. [ADR 0021](0021-receipt-verification-in-core.md): a cross-store receipt check beside the own-store one, and item 4's pin by flag in team mode. [ADR 0024](0024-audit-shipper-wire-and-daemon.md): a second pinned issuer, the other store's. [ADR 0022](0022-operator-seal-service.md): a second forwarded socket. [ADR 0027](0027-fencing-wired-into-daemon-and-restore.md) and [ADR 0039](0039-ctl-restore-fencing-and-hardened-profile.md): the fencing config and the evidence owed for a store with grants. [ADR 0030](0030-isolation-install-and-hardened-startup.md): the memory-lock bound for a dependent. [ADR 0032](0032-complete-audit-deadline-gates-and-restart-shipping.md): the gate list. [ADR 0040](0040-durable-code-signing-keys-and-release-manifest.md): two more durable key entries, and the reserved path `/ccsd/delegation/`. [ADR 0041](0041-operator-run-secret-sync-between-stores.md): a sync import refused in a shared vault at a dependent, and the `added_by` field beside the sync provenance.

The adversarial review disposition gains no row: the three attack rows in the security design describe a mechanism that is not built, and close no finding. A row is owed when the first feature builds it ([CI.md](../CI.md), "Documentation changes").

## Consequences and alternatives

A dependent host can be brought up from another store without typing secrets and without a secret on its disk. What it holds stops being served when the authority stops saying yes. The costs are a hard dependency and a narrow first scope: an authority outage longer than one lease stops every dependent, an unclean stop on either side needs a person, a restore needs a confirmation for each grant, and only Tier 0 static secrets qualify.

Residual risks, stated plainly:

* A compromised dependent holds every delegated value in memory while a lease is live. Expiry does not take them back. The answer is rotation upstream.
* The time bound is enforced by the dependent's own build and clock until attested release exists. A snapshot of a running dependent's memory keeps the values.
* A released copy outlives everything here.
* The authority alone can admit any host inside the policy, by owner decision. A policy whose recipients value is `any-key-an-administrator-names` lets a compromised authority core hand the shared vaults to an attacker's host. The log makes it visible. It does not prevent it. A policy that lists keys closes this, at the cost of a quorum act for each new host.
* A partitioned dependent serves to the end of its lease after a revoke.
* A dependent that may add can take a name first, and every other dependent then releases its value. A name once used is used for good.
* In the development form the authority's core is its own root, and one administrator lifts a suspension.
* A partitioned old authority can lease until its forwards are cut.

Rejected:

* **Copying ciphertext with a lease-gated data key on the dependent's disk.** The first draft of 21 December 2026. The testing design forbids copying ciphertext between shards. It also needed a vault commit and a checkpoint for each renewal, and it broke seal migration, KEK rotation and backup at the dependent.
* **Copying Tier 1 entries under a local timer.** PRD §4 forbids exporting a Tier 1 root.
* **Per-grant Postgres roles in the first version.** The first draft specified them without an actor or a path. Core runs no SQL, and the adapter, wire and rotation rules do not exist. See "Why issued derivatives are left out".
* **Serving through a restart inside the lease.** It needs the values or a key on disk, which is the seed-file failure.
* **A bearer join token.** The operator already carries the dependent's public key, and the grant names it.
* **A single pinned authority key as the root, in the team form.** A compromised authority core could then grant anything it holds. The roster is the root there, and the policy it signs is the ceiling. The development form accepts exactly this, by owner decision 3.
* **A quorum signature on every grant.** The owner chose the policy model.
* **`ssh -L` from each dependent.** Every dependent would get a login on the authority's host.
* **A network listener in core, or mTLS in core.** It conflicts with the networkless boundary.
* **Replication of the whole store, or a read replica that outlives its primary.** The PRD excludes replication, and it gives no expiry.
* **Keeping a grant across an authority restore.** Anything bound to an older incarnation is invalid after activation. A confirmation issues a revision for the current incarnation.

Documents this record touches: the [specification](../specs/delegated-stores.md), which it creates, the architecture's documentation-authority section, the security design (three attack rows and the shard section), the PRD (§3 and §7, by the owner decisions above), the README's scope sentence, the architecture's implemented-subset table, the testing design (§8, scenario D-15, and its scope sentence), and this directory's index.

## Validation

Nothing is proven. No evidence exists. The security design makes the shard extensions "subject to dedicated protocol review before implementation support". This record needs that review, of the policy check, the grant, the renewal exchange, the cross-store receipt check and the restore path, before any feature builds it.

The tests and defeat runs are the [specification](../specs/delegated-stores.md)'s "Required evidence". The expected first tier is `two-container-local` over real OpenSSH, one UID, advisory. Until they pass, the capability stays disabled. `--dependent` is an unknown argument to `ccsd` today.

Not covered by any planned test: two real hosts and networks, a second UID for the relay, a hardware seal, attestation, a compromised dependent, a compromised receipt issuer, and clocks that drift past the allowance.

## Revision history

* 21 December 2026, first draft: lease-gated ciphertext on the dependent's disk, per-grant Postgres roles, a quorum signature on each grant.
* 21 December 2026, owner decisions: unattended renewal, and the delegation policy.
* 21 December 2026, cross-check against the security design and ADRs 0001, 0002, 0004 to 0008, 0010 to 0012, 0014, 0015, 0021, 0022, 0025, 0031, 0032 and 0041. Changed: values in memory only and no ciphertext copy; Tier 0 static only; the approval carried as checked evidence; a cross-store receipt check; both incarnations bound; the ledger in the sealed manifest; revoke as an ADR 0010 denial; `reconcile_required` stated; no durable write for an unchanged renewal; a quorum for `confirm`; ADR 0004 terms for the cap; `ssh -R`; the audit gate list; the non-revocable released copy; a delegated store is not an independent shard.
* 21 December 2026, owner direction: the design moved to the specification. This record keeps the reasons and the history.
* 21 December 2026, second cross-check, against ADRs 0003, 0013, 0019, 0023, 0024, 0026, 0027, 0029, 0030, 0033, 0038 and 0039, and for internal consistency. Changed in the specification: preconditions (team mode, pinned issuers, locked memory); the keys as vault entries; state tables; updates carried in the lease, with the grant digest; a signed refusal; the lease ceiling checked by the dependent; a held-set digest in place of a flag; the receipt rule at renewal; suspension as a ledger state; the latch slot released after its commit; responders for revoke and drop; a quorum request for confirm; `reconcile_required` after a restore; fencing evidence for both restores; the release rules of ADR 0012; the overlay rule; the relay's user; the full gate list; eighteen tests each with a defeat run.
* 21 December 2026, owner decisions 3 to 6: the development form, static secrets only, named vaults, and additions written through to the authority.
* 21 December 2026, third cross-check, of the three sections those decisions added. Changed in the specification: each rule tagged by form; the form fixed by policy mode and by the pinned root, with the root's digest recorded; a hardened `Development`-mode store refused as authority; the vaults `ccsd` and `melt` reserved; one role for a vault in a store; the upload key, the addition's own key and nonce, `added_by`, the count of additions, the lost-answer rule and the full-store refusal; `socket-release` as the one delivery mode; an extension only before the grant ends; nonce memory tied to the skew allowance; twenty tests.
* 21 December 2026, owner decision 7: Melt moves to the vault contract. The specification did not change.

## References

[Specification](../specs/delegated-stores.md). [PRD](../prd.md) §3, §4, §5, §7. [Security design](../DESIGN.md). [Architecture](../architecture.md) §1 to §5. [Testing design](../testing-design.md) §8. ADRs [0001](0001-approval-protocol.md), [0002](0002-derivative-credentials.md), [0003](0003-remote-identity.md), [0004](0004-policy.md), [0005](0005-sealing-and-recovery.md), [0006](0006-monitoring.md), [0007](0007-rotation-and-releases.md), [0008](0008-brokered-static-credentials.md), [0010](0010-denial-durability-and-fencing.md), [0011](0011-audit-receipts.md), [0012](0012-released-static-secrets.md), [0014](0014-postgres-rotation-model.md), [0015](0015-database-issuance-and-session-termination.md), [0019](0019-shard-enrollment-and-migration.md), [0021](0021-receipt-verification-in-core.md), [0022](0022-operator-seal-service.md), [0024](0024-audit-shipper-wire-and-daemon.md), [0025](0025-writer-fencing-state-machine.md), [0027](0027-fencing-wired-into-daemon-and-restore.md), [0028](0028-reproducible-artifacts-and-signed-manifest.md), [0031](0031-external-checkpoint-store.md), [0032](0032-complete-audit-deadline-gates-and-restart-shipping.md), [0033](0033-ctl-restore-with-external-freshness.md), [0041](0041-operator-run-secret-sync-between-stores.md), [0023](0023-offhost-audit-sink-and-verifier.md), [0026](0026-seal-migration-and-kek-rotation.md), [0029](0029-seal-migration-wire-and-operator-restore.md), [0030](0030-isolation-install-and-hardened-startup.md), [0039](0039-ctl-restore-fencing-and-hardened-profile.md), [0040](0040-durable-code-signing-keys-and-release-manifest.md). `docs/engineering-strategy.md` section 3, "Buy versus build".

External, from general knowledge and not checked against the sources on 21 December 2026: Birgisson et al., "Macaroons" (NDSS 2014); the Biscuit specification; RFC 4120 (Kerberos); The Update Framework specification; the SPIFFE and SPIRE documentation; RFC 6962 (Certificate Transparency).
