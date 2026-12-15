# CCSD architecture decision records

These records are **proposed implementation decisions**, not evidence of implemented behavior or independent security approval. They supply the missing specifications identified by the September review. Validation gates remain open until recorded with reproducible evidence.

| ADR | Decision | Status | Validation owner milestone |
|---|---|---|---|
| [0001](0001-approval-protocol.md) | Approval bytes, replay, enrollment, and quorum | Proposed | M3 |
| [0002](0002-derivative-credentials.md) | Provider contract, actual expiry, and trusted broker | Proposed | M2 / M3 |
| [0003](0003-remote-identity.md) | SPIFFE gateway and single-core ownership | Proposed | M5 |
| [0004](0004-policy.md) | Typed policy, matching, budgets, and updates | Proposed | M1 / M3 |
| [0005](0005-sealing-and-recovery.md) | Backend contract, shared custody, restore | Proposed | M1 / M3 / M5 |
| [0006](0006-monitoring.md) | Source adapters, cursors, backpressure, response | Proposed | M4 |
| [0007](0007-rotation-and-releases.md) | Rotation states and release verification | Proposed | M4 / M5 / M6 |
| [0008](0008-brokered-static-credentials.md) | Issuance capability and brokered static credentials (AR-02) | Proposed | M0 fixture / M2 |
| [0009](0009-proxy-request-contract.md) | Validated proxy request object and reconstruction (AR-04) | Proposed | M2 / G-02 |
| [0010](0010-denial-durability-and-fencing.md) | Emergency denial, durable revocation, incarnation, writer fencing (AR-05, AR-06) | Proposed | M1 / M4 / M5 |
| [0011](0011-audit-receipts.md) | Verifiable audit shipping receipts (AR-07) | Proposed | M5 |
| [0012](0012-released-static-secrets.md) | Static secrets, such as database passwords, released to the consuming peer by peer credentials and policy | Proposed | M1 / M6 |
| [0013](0013-postgres-static-key-broker.md) | Postgres static-key broker: per-connection authorization, SCRAM upstream, no password in the workload | Proposed | M2 / M6 |
| [0014](0014-postgres-rotation-model.md) | Postgres role password rotation: group role, blue/green login pair, admin credential in the vault, login name carried in the vault entry | Proposed | M4 |
| [0015](0015-database-issuance-and-session-termination.md) | Database issuance and session termination: typed scoped short-lived role, weak path, denial of new authentication split from termination of open sessions | Proposed | M6 |
| [0016](0016-mcp-interface.md) | Optional MCP interface: its own UID, three typed tools over the existing wire, core gates and audits every call, bounded and scanned output | Proposed | M6 |
| [0017](0017-ssh-issuance-and-session-termination.md) | SSH issuance and session termination: ephemeral key and short-lived certificate from a scoped CA, target and principal policy, forwarding off, denial of new authentication split from termination of an owned session, CA blast radius | Proposed | M6 |
| [0018](0018-typed-transaction-signing.md) | Typed transaction signing: one strict EIP-1559 transfer format, approved-digest binding, durable per-key nonce ledger and budget, signature is lasting authority | Proposed | M6 |
| [0020](0020-secp256k1-typed-signing.md) | secp256k1 keys for typed transaction signing: `k256` and `sha3`, keccak digest, recoverable `r \|\| s \|\| v` signature, key kinds never cross operations | Proposed | M6 |
| [0021](0021-receipt-verification-in-core.md) | Receipt verification in core: library, Ed25519 through ring, rejection order, 10 s and 60 s deadlines, development trust declared | Proposed | M5 |
| [0022](0022-operator-seal-service.md) | Operator seal service, local profile: a separate process holds the KEK, core seals over a Unix socket, instance bindings to store and incarnation with revoke and rebind, no fallback, not hardened | Proposed | M5 |
| [0023](0023-offhost-audit-sink-and-verifier.md) | Off-host audit sink and independent verifier: write-once local sink, verifier signs only what it read back, old-incarnation alarm, object-lock store an unbuilt adapter | Proposed | M5 |
| [0024](0024-audit-shipper-wire-and-daemon.md) | Audit shipper wire and daemon: wire types 170 to 175, receipts and gates in the runtime, supervised shipper process, local two-process | Proposed | M5 |
| [0025](0025-writer-fencing-state-machine.md) | Writer fencing state machine: durable log, item 1 through the seal backend, three kinds of item 2 evidence, no timeout, audited unfenced exception refused in hardened, old incarnation rejected after activation | Proposed | M5 |
| [0026](0026-seal-migration-and-kek-rotation.md) | Seal migration and KEK rotation: rewrap every key under a new backend or KEK, one journal record activates it, old material kept until a restore drill, team mode needs a quorum bundle | Proposed | M5 |
| [0027](0027-fencing-wired-into-daemon-and-restore.md) | Writer fencing wired into the daemon and restore: restore starts fenced, the daemon serves nothing until evidence activates it, wire types 176 to 178, ccsd-ctl fence commands, old incarnation rejected after activation | Proposed | M5 |
| [0028](0028-reproducible-artifacts-and-signed-manifest.md) | Reproducible artifacts: two builds in two directories match byte for byte, an Ed25519-signed manifest and a CycloneDX SBOM, `ccsd-ctl verify-artifacts` refuses by name, no real trust root | Proposed | M5 |
| [0029](0029-seal-migration-wire-and-operator-restore.md) | Seal migration wire and ccsd-ctl, erase of the retired seal needs a quorum, restore under the operator seal with a new service instance, migration away from the operator seal refused by name | Proposed | M5 |
| [0030](0030-isolation-install-and-hardened-startup.md) | Isolation install plan and check by control name, hardened startup aborts when one fails and never runs as development. |
| [0031](0031-external-checkpoint-store.md) | External checkpoint store: a verifier-signed checkpoint after every vault commit, a live head that refuses a stale sink, restore reads freshness from the store, no reachable checkpoint refuses, local two-process | Proposed | M5 |

| [0032](0032-complete-audit-deadline-gates-and-restart-shipping.md) | Complete audit deadline gates and restart shipping: renewal, secret release, provider mint, key and typed signing refused with code 22 after 60 s, an enumeration test, earlier epochs shipped from the sink's retained head, the verifier asks core for each epoch's key, wire types 210 to 212, audit actions 110 and 111 | Proposed | M5 |
| [0033](0033-ctl-restore-with-external-freshness.md) | `ccsd-ctl restore` with external freshness: an offline command, freshness from the checkpoint store, old backup and stale sink snapshot refused, lost sink refused hardened and unproven in development, local two-process | Proposed | M5 |
| [0036](0036-key-rotation-gaps.md) | Key rotation gaps: the audit signing key rotates while core runs (wire 213, audit action 112, `ccsd-ctl audit rotate-key`), a workload key does not survive a restart (by name, with the reasons), the seal service's own KEK designed and not built | Proposed | M5 |
| [0037](0037-seal-service-kek-rotation.md) | Seal service own-KEK rotation: stage a next KEK the service opens beside the current one, each core rewraps by the ADR 0026 path and is marked in the registry, promote waits for every unrevoked instance, the retired KEK is erased by an explicit step, SIGKILL at each service and core step, local two-process | Proposed | M5 |
| [0038](0038-seal-client-authenticates-service.md) | The seal client authenticates the service: peer UID before any byte, a pinned Ed25519 key proved by a nonce hello, required by the hardened profile; refusal code 24, audit action 113, socket group mode | Proposed | M5 |
| [0039](0039-ctl-restore-fencing-and-hardened-profile.md) | `ccsd-ctl restore` fences the old writer (fencing config, operator seal socket, fence state and evidence owed printed), refuses without one unless `--development-unfenced`, and `--profile hardened` has no freshness or fencing opt-out | Proposed | M5 |
| [0040](0040-durable-code-signing-keys-and-release-manifest.md) | Durable code-signing keys and the release manifest format: an administrator's P-256 key in a Tier 1 vault entry that survives a restart (amends ADR 0036 section 2 for this class), typed signing format 2 for the Melt release manifest with the version as nonce, wire types 214 to 217, refusal codes 123 to 126, audit actions 114 and 115 | Proposed | M6 |
| [0041](0041-operator-run-secret-sync-between-stores.md) | Operator-run copy of named Tier 0 static secrets, and since 15 December 2026 Tier 1 `ccsd-password-hash` entries, between two stores: `ccsd-ctl secret sync` (offer, sealed export, journaled import), provenance in the vault manifest, version floor, retire rows, restore hold, team-mode Export binding, `ccsd-ctl secret retire`, wire types 230 to 240, refusal codes 150 to 169, audit actions 120 to 122; automatic sync stays excluded | Proposed | M6 |

Records 0001–0007 are dated 2026-09-28; 0001 and 0004 were revised and 0008–0011 added on 2026-10-02 to close the High findings of the [adversarial design review](../code-reviews/2026-09-28-adversarial-design-review.md#current-disposition--2-october-2026). 0012 was added on 2026-11-06 for the owner decision that passwords always come from a credential manager, and 0013 the same day for the decision that brokers are the default. Milestones are defined in [plan.md](../plan.md). Cross-platform limitations are owned by [DESIGN.md](../DESIGN.md), not a second conflicting ADR 0004. Monitoring is ADR 0006; references to ADR 0011 written before 2026-10-02 meant monitoring, while ADR 0011 now names the audit receipt record.

## Process

Use the [template](template.md) for cross-component protocols, schemas, dependency choices, trust boundaries, and operational ceremonies. Record alternatives, consequences, and executable validation. Proposed decisions guide implementation but cannot be described as validated security controls. Move to Accepted only after maintainer review and recorded disposition of required design validation; list remaining implementation/release gates explicitly. A superseding decision links both records and updates PRD/architecture/security design as needed.

Local implementation choices belong in code contracts with links to the owning requirement. ADR acceptance does not imply milestone completion, and milestone completion requires executable evidence.
