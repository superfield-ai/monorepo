# ADR 0010: Emergency denial, durable revocation, store incarnation, and writer fencing

**Status:** Proposed — the denial latch and journal are proven as library tests with injected disk failures. The fencing state machine is proven at the local two-process tier (advisory, one UID): two live daemons, the real seal service, sink and shipper, the partitioned old writer, and a running verifier that alarms on the old incarnation ([record](../m5-evidence-record.md), `ccsd/scripts/m5-suite.sh`). Not proven: a real two-host network, a real hardware seal, separate machines, a cut network, a real provider or gateway, a real full-disk or power-cut run.
**Date:** 2026-10-02
**Scope:** [PRD P7/P9](../prd.md), [architecture §2 and §5](../architecture.md), [ADR 0001](0001-approval-protocol.md), [ADR 0003](0003-remote-identity.md), [ADR 0005](0005-sealing-and-recovery.md), [ADR 0006](0006-monitoring.md), [testing design D](../testing-design.md), adversarial findings [AR-05 and AR-06](../code-reviews/2026-09-28-adversarial-design-review.md).
**Reviewers / acceptance evidence:** AR-06 partition cases: `ccsd/crates/core/tests/fencing_partition_process.rs` (advisory, local two-process, one UID, 15 November 2026). The rest pending.
**Supersedes / superseded by:** None. Makes the fencing sentence of ADR 0003 and the restore paragraph of ADR 0005 concrete.

## Context

Two recovery paths were promised without a mechanism. First, an emergency denial issued while the journal or audit spool was unavailable could be lost on restart, reviving a lease that an operator believed revoked (AR-05). Second, restoring a shard on a new host relied on a local exclusive lock that cannot fence an old host that is partitioned rather than stopped (AR-06). Both need explicit states, explicit evidence, and a fail-closed rule when evidence is missing.

## Decision

### Two denial outcomes

| Outcome | Effect | Durability | Reported as |
|---|---|---|---|
| `emergency_stop` | Core stops honoring the named leases, sessions, principal, source or the whole store immediately, in memory | None promised | "stopped, not yet durable" |
| `durable_revocation` | The same denial written to the journal and the denial latch, fsynced, with its audit intent | Survives crash and restart | "revoked locally"; provider status separately |

Every denial begins as an `emergency_stop` and is acknowledged as `durable_revocation` only after the fsync returns. A CLI, monitor or responder that receives only the first acknowledgement is told so. Core never reports durable revocation it did not persist.

### Denial latch

At bootstrap core preallocates a fixed-size **denial latch** file in a core-owned directory, separate from the journal and the audit spool, sized for a bounded number of denial records and written in place with fsync. Because the space exists before any incident, a full journal disk or audit spool cannot prevent a denial from being latched. A latch record holds store ID, store incarnation, the denied scope (lease, session, principal, source, store), the time, and the denying identity. The latch is append-ordered and checksummed; a torn record is treated as present.

If the latch itself cannot be written, core enters `stopped` state: it refuses every grant and proxy authorization, keeps the in-memory denial, reports `denied_not_durable`, and stays stopped until an operator intervenes. It does not acknowledge durable revocation and does not exit on its own, so the in-memory denial is not lost by a voluntary restart.

### Restart rule

On startup core compares the journal's last clean-shutdown marker, the latch, and the lease table. If the shutdown was unclean, or the latch holds any record newer than the journal's last durable denial, or the latch is unreadable, core starts in `reconcile_required` state: every lease that the durable state shows as active is marked `invalidated`, every pending approval is stale, no new grant or proxy use is issued, and provider revocation is queued for every invalidated lease. Leaving `reconcile_required` is an explicit operation by a preauthorized responder in development or team mode, and it can only confirm denials; resuming authority follows ADR 0004 unfreeze rules. A conservative restart therefore cannot revive authority: the old lease is gone even if the denial that killed it never reached the journal. Leases are short by default, so the cost is a bounded re-authorization, not a lost store.

Provider revocation status survives the same failure by being derived, not stored first: every invalidated lease with revocation capability is re-queued on reconciliation, and the report distinguishes `local_denied` from `provider_confirmed`, `provider_pending`, `provider_unsupported` and `provider_failed`. CCSD never reports provider invalidation it has not observed. Monitor-triggered denials from [ADR 0006](0006-monitoring.md) use the same two outcomes; the resumable health pause for degraded sources is a separate state named `source_paused` that lifts automatically, while incident freezes never do.

### Journal faults

Added 26 November 2026 (`ccsd-audit-durability-after-journal-fault`). Core never answers with a grant, or an audited refusal, receipt event or session close, whose record it could not write. After any journal write or fsync failure it fails closed:

- **Refused by name.** Every operation, a refusal included, is `JournalFault` (`RuntimeRefused.code` 25) and grants nothing. The call that hit the failure gets the same answer, whether the record was a grant, a refusal, a receipt event or a session close. Release manifest signing keeps its code 121 (its own name for a record it could not make) for the request whose record failed.
- **Until it is recorded.** A journal that writes again first appends and fsyncs one audit record of the failure (action 116, principal 0, outcome 125), then serves. The next call tries this, so the daemon's one-second tick ends the state without a client.
- **A failed fsync lasts.** A retried fsync cannot prove lost pages durable, so the process never leaves the state and the runtime is `Stopped`. The next start is unclean, reconciles (below) and writes the record before it answers. Core finds that start's duty by a best-effort marker, `journal.fault` in the store directory. If a second disk failure keeps the marker from being written, the start still reconciles, but writes no action 116 record.
- **Denials stay possible.** `emergency_stop`, `deny`, a monitor's leak denial and an unhealthy source report still take effect. `deny` is acknowledged from the latch with `journal_recorded: false`. The authority state can still be read, and ending a proxy request or database connection, which writes nothing, still works.
- **A clean stop is refused** while a failure is not recorded, so the restart reconciles.
- **One writeback error, one fsync.** The fsync that cuts a failed write back never runs beside a group's fsync, so it cannot take the error that fsync must report.

Evidence: `ccsd/crates/core/src/journal_fault_tests.rs`, with injected write and fsync failures and their defeat runs. Developer-host unit evidence only, with no real disk failure.

### Store incarnation

`store_incarnation` is an unsigned integer starting at 1 at bootstrap and incremented on every restore or recovery activation. It is recorded in the manifest, the external registry/checkpoint, every seal binding, every lease, every approval request and share envelope ([ADR 0001](0001-approval-protocol.md)), and as the start of a new audit stream epoch. Anything bound to an older incarnation is invalid, which is the restoration half of adversarial finding AR-03. This is the single vocabulary for "which life of the store"; policy epoch, roster epoch and audit stream epoch keep their narrower meanings.

### Writer fencing state machine

Recovery onto host B proceeds `requested → fenced → verified → activated`. B cannot leave `fenced` without **fencing evidence** that host A can no longer issue authority. Two things must be true, and they are recorded separately:

1. **Future unseal of A is prevented.** The seal backend binding for A's instance identity is revoked or rebound, A's provider broker identities and credentials are disabled at the providers, A's gateway identity is removed from the trust list, and the new incarnation is recorded in the external registry. These are quorum-authorized operations in team mode. They stop A after A's next restart or key rotation, and stop any A that must re-authenticate.
2. **Already unsealed authority on A is terminated or expired.** Acceptable evidence is one of: a signed termination record from trusted infrastructure (hypervisor, cloud instance API, or a hardware power controller) naming A's instance; a quorum-signed operator attestation of physical fencing when the manifest declares `fencing: manual`, which records that the product is relying on the operator; or the expiry of every provider credential and local lease A could hold, waited out in full with A's provider identities already disabled under item 1.

If neither form of evidence under item 2 can be produced, B stays `fenced` and reports why. There is no default timeout and no implicit activation. A quorum may sign an explicit `unfenced_activation` exception; the exception is recorded in the audit stream and the operator report as a residual dual-writer window with its end condition, and it is not available in hardened mode. Once `activated`, B rejects any connection, approval, share envelope, lease or audit record carrying the old incarnation, and the external verifier alarms if the old audit stream advances.

This mechanism is for manual disaster recovery of one writer. It is not consensus or active-active operation, which remain deferred per [ADR 0003](0003-remote-identity.md).

## Consequences and alternatives

Unclean restarts invalidate every active lease, which is deliberate: short leases make re-authorization cheap and revival impossible. The latch adds a small preallocated file and one more fsync on the denial path. Fencing adds an explicit dependency on infrastructure or operator attestation, stated instead of assumed. Rejected alternatives: ordering "revoke, then audit" without durable state; a lock file on shared storage as a fence; a timed lease on the writer role, which a partitioned host cannot be trusted to observe; and silent activation after a timeout.

## Validation

AR-05 cases, owned by M1 with M4 incident integration: fill the journal disk, freeze and revoke a lease, crash before the journal write, free space, restart, replay the old handle; the handle must be denied and the report must say `local_denied` with provider status unconfirmed. Repeat with a monitor-triggered denial and with the provider unavailable. Make the latch unwritable and show core enters `stopped` and never reports durable revocation. Verify clean shutdown does not trigger reconciliation and that unclean shutdown invalidates every active lease.

AR-06 cases, owned by M5 before D-05/D-07 can pass: partition host A instead of stopping it, request restore on B, and let A reconnect with cached authority. B must refuse activation without fencing evidence; with evidence, A's subsequent issuance must fail at the providers and the gateway, and the verifier must alarm on A's stream. Test the manual-fencing attestation path, the expiry path, the `unfenced_activation` exception record, and restore into a new incarnation followed by replay of old approvals, leases and share envelopes.

## Implementation status (25 October 2026)

Implemented as a library in `ccsd/crates/core/src/` (`latch.rs`, `journal.rs`, `runtime.rs`); no wire message reaches it. This ADR stays Proposed. Developer-host unit evidence only, with synthetic sessions and injected disk failures (no real full-disk or power-cut run).

Covered: the two denial outcomes, the preallocated latch (in-place fsync, torn slot treated as present), `stopped` and `denied_not_durable` on an unwritable, missing or full latch, `reconcile_required` on unclean shutdown, newer latch, regressed latch, torn slot or unreadable latch, invalidation of every open session, responder-only confirmation that revives nothing, and refusal of the clean-shutdown marker while a reconcile or stop is pending. The AR-05 case "journal full, deny, crash, replay the handle" runs as `full_journal_disk_cannot_prevent_a_durable_denial_and_restart_keeps_it`. The defeat run removes the latch comparison and reconciliation and shows the old handle authorizing again (`defeat_run_removing_latch_and_reconciliation_replays_authority`, and a source-level removal that fails 13 tests).

The monitor-triggered AR-05 variant is covered since 29 October 2026 (`ccsd-container-log-adapter`): a leak the monitor attributes to a known lease stops that lease in memory, latches the denial and journals it before the monitor's cursor may advance, and a worker killed with `_exit` between the incident record and the cursor record keeps both the incident and the denial across the restart (`a_crash_after_incident_persistence_and_before_the_cursor_keeps_the_incident`, `ccsd/crates/core/tests/container_log_monitor.rs`). The denial goes through this ADR's latch and the same two outcomes, and [ADR 0006](0006-monitoring.md) records the one implementation default it needed: a configured monitor UID may deny exactly the lease its own attributable incident names, and nothing else.

Not covered: the provider-unavailable AR-05 variant, provider revocation status beyond `Unsupported`, and the AR-06 fencing state machine beyond what ADR 0005's status records. The store incarnation now increments on restore (`ccsd-runtime-secret-custody`): the new store's seal bindings, journal, latch and audit stream carry incarnation + 1, the restore carries the old latch's standing denials, and the restored store starts in `reconcile_required`. A vault or wrapped key of another incarnation is refused, and `store_incarnation` stays 1 on any other path. The partitioned-host cases (A reconnects with cached authority), the provider and gateway disabling, and the external verifier alarm are not implemented. A torn latch slot has unknown scope, so it is kept as a standing store-wide denial. No procedure to lift it exists until ADR 0004 unfreeze is implemented. Only listed responder UIDs may deny, and the canon does not say whether a session owner may deny its own session.

The fencing state machine is built as a library since 15 November 2026 (`ccsd-m5-writer-fencing-state-machine`, [ADR 0025](0025-writer-fencing-state-machine.md), `fencing.rs`): `requested`, `fenced`, `verified`, `activated`, a durable hash-chained log, item 1 through the operator seal service, item 2 by infrastructure record, quorum attestation or full expiry wait, no timeout, an audited `unfenced_activation` refused in the hardened profile, and old-incarnation rejection after activation. Evidence: advisory, local two-process, one UID. Wired into restore, the daemon and `ccsd-ctl` by [ADR 0027](0027-fencing-wired-into-daemon-and-restore.md) (`ccsd-m5-fencing-wired-into-daemon-and-restore`, wire types 176 to 178): a restore with fencing configured starts fenced and the daemon serves nothing until evidence activates it. Provider and gateway disabling are file fixtures. The verifier alarm on A's stream is built since 15 November 2026 (`ccsd-m5-verifier-alarm-process`, `ccsd/crates/audit/tests/alarm_process.rs`). Not proven: a real two-host network, a real hardware seal, separate machines.

A planned shard move (16 November 2026, `ccsd-m6-shard-migration`) uses a cooperative fence journaled by the live source, not the fencing state machine above, and is specified in [ADR 0019](0019-shard-enrollment-and-migration.md). The partitioned-host case is proven at the local two-process tier since 15 November 2026 (`ccsd-m5-fencing-partition-two-process`, `ccsd/crates/core/tests/fencing_partition_process.rs`, ONE UID). Two live `ccsd` daemons, the real seal service, sink and shipper. A is stopped with SIGSTOP, never killed. B is restored in its own directory and A resumes with cached authority, so both serve until evidence exists. B refuses activation and refuses to serve without evidence. With each of infrastructure record, manual attestation, expiry wait and the `unfenced_activation` exception B activates. A's issuance then fails at the seal service and at a provider fixture (a marker file item 1 writes), and the library verifier's `scan` over the real sink raises `OldIncarnationAdvanced` on A's stream. An old approval is refused over the wire. An old lease and share envelope are refused through `Runtime::admit_incarnation` on B's reopened store, since no wire message carries them. Defeat run: `--test-defeat-fence-gate` makes B serve with no evidence and the test's dual-writer detector fires. Not proven: a real two-host network, a real hardware seal, separate machines, a second user, a cut network instead of SIGSTOP, a real provider or gateway, an alarm raised to an operator by a running verifier process (no binary calls `scan`), the hardened profile in a running daemon. Status stays Proposed.

## References

[ADR 0001](0001-approval-protocol.md), [ADR 0003](0003-remote-identity.md), [ADR 0005](0005-sealing-and-recovery.md), [ADR 0006](0006-monitoring.md), [ADR 0011](0011-audit-receipts.md), [architecture §5](../architecture.md#5-audit-and-availability), [testing design §8.4](../testing-design.md#84-topologies-and-failure-cases), [review disposition](../code-reviews/2026-09-28-adversarial-design-review.md#current-disposition--2-october-2026).
