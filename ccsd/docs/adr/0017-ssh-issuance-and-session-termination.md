# ADR 0017: SSH issuance and session termination

**Status:** Proposed. Written before any adapter code, as testing-design.md "Before enabling the relevant capability" requires. Evidence is two local OpenSSH servers and a fixture CA, and no real credential, host or provider (owner direction of 14 November 2026).
**Date:** 2026-11-15
**Scope:** [ADR 0002](0002-derivative-credentials.md) (provider adapter), [ADR 0008](0008-brokered-static-credentials.md) (weak path), [ADR 0015](0015-database-issuance-and-session-termination.md) (the same split of denial and termination), [testing design C-SSH-01 to C-SSH-05 and E-10](../testing-design.md), plan feature `ccsd-m6-ssh-adapter`.
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None.

## Context

An SSH consumer proves who it is with a key. Handing it a long-lived key gives it standing access. This ADR issues instead a per-run ephemeral key and a short-lived OpenSSH user certificate signed by a CA that CCSD holds. The consuming process receives the private key, so it can copy it. That is the Tier 0 weak path of ADR 0008, and every issuance says `weak_path=true`.

Two controls are easy to confuse, as in ADR 0015. A certificate can be made unacceptable for new authentication. An established session is a separate thing, and OpenSSH does not end it when the certificate expires or is revoked. A claim that a session ended needs its own evidence.

## Decision

### 1. Issuance

`SshIssueAdapter` (`ssh_issue.rs`) implements `ProviderAdapter::mint`. It never relays a command and it signs nothing but the certificate of its own template.

* The operator configures one **target** per scope: host, port, login account, the one allowed certificate **principal**, the pinned host public key, an optional `source-address` and whether `permit-pty` is granted. A scope not in the map is refused. A request names exactly one scope, so a certificate is valid for one target and one principal.
* The adapter generates an Ed25519 key per issuance. It builds an `ssh-ed25519-cert-v01@openssh.com` certificate for that public key: type user, serial from the operation id, key id `ccsd-<operation id hex>`, exactly the one principal, `valid after = issued_at`, `valid before = issued_at + lifetime` (bounded by the configured minimum and maximum, a few minutes by default policy), critical option `source-address` when configured, and extensions limited to `permit-pty` when configured. **`permit-agent-forwarding`, `permit-port-forwarding`, `permit-X11-forwarding` and `permit-user-rc` are never set**, so a server that honours the certificate refuses agent forwarding to the session.
* The adapter signs with a `CaSigner`. The CA private key is behind that seam, in the vault the operator assigns, and never in the grant, a log or argv. The fixture signer holds a `ring` Ed25519 key. Real vault custody of the CA key is not wired here.
* A request for any principal but the target's is refused (`issue_as`), so a wrong account is stopped before signing. The server's `AuthorizedPrincipalsFile` is the second check.
* The grant secret is the OpenSSH private key file and the certificate line. The issuance also returns a one-line `known_hosts` entry with the pinned host key. A client must use `StrictHostKeyChecking=yes` with that file and no other, so an unknown or changed host key is refused by the client. The adapter does not itself connect to the host.
* Scope assurance is `Verified` only after the adapter re-parses its own certificate and finds the principal, validity, serial, key id, extensions and CA key it intended. Delivery is `weak_path=true` always, with audit outcome `OUTCOME_ALLOWED_WEAK_PATH`.
* Signing is local, so an issuance is never `Ambiguous`. `inspect` answers `Unknown`: no server-side object exists to find.

### 2. Revoke is denial of new authentication only

`deny_new_auth` (also the trait's `revoke`) adds the certificate's key id to a Key Revocation List signed by nobody and bound to the CA key, publishes it through a `KrlSink`, and reads the published bytes back. `Confirmed` means only that the KRL a server reads names the certificate. It never means a session ended. It also assumes the server is configured with `RevokedKeys` on that file. A server that is not has no revocation, and only the certificate expiry then bounds new authentication.

The KRL state is in the adapter's memory. After a restart the set is empty until rebuilt from the journal, which is not built here. That is an explicit limit.

Expiry denies new authentication after `valid before` and terminates nothing. An established connection stays open past expiry and past revocation. The server evaluates the certificate once, at authentication.

### 3. Session termination only for a session CCSD owns

`SshSession` (`ssh_session.rs`) starts the `ssh` client process itself with fixed hardening options (`ForwardAgent=no`, `ClearAllForwardings=yes`, `IdentitiesOnly=yes`, `StrictHostKeyChecking=yes`, a private known_hosts, no config file, no password or keyboard-interactive). Because CCSD owns that child, `close()` kills and reaps it. The report then says `ClosedLocally`, never `RemoteTerminated`. Remote termination is proven only by a tested server-side control, and none is built. A session CCSD did not start is `NotOwned`: the report says new authentication is denied and the session is not terminated.

`SshRevokeReport` carries both facts, so a caller cannot read the first as the second.

### 4. Blast radius and CA separation (C-SSH-05)

Every server that trusts a CA via `TrustedUserCAKeys` accepts any certificate that CA signs for a principal the server lists. A stolen CA key therefore reaches every such server, within the principals those servers allow, until each trust list drops the CA. Staging and production must use different CAs and different trust lists, and one adapter instance holds one CA and one environment. The test fixture shows a staging-CA certificate refused by the production server. The CA key's custody, rotation and its trust-list rollout are outside this ADR.

### 5. Not logged, not stored

No private key, certificate secret part or CA seed is in a log line, argv or the environment. The client key file is written 0600 in a 0700 directory the caller names, and is removed on close.

## Consequences and alternatives

* A consumer that copies the key keeps access until `valid before`, or until a KRL-aware server learns of the revocation. An open session lasts until closed. That is the weak path.
* Rejected: signing agent only. The agent socket is authority itself (C-SSH-03). It is not built here. Rejected: claiming revoke from a KRL write alone. Rejected: `ssh-keygen` as the signer. A typed signer builds only its own template.
* Residual risk: the granted account's own permissions after login. An arbitrary remote shell has them (testing design section on SSH command).

## Validation

`ccsd/crates/core/tests/ssh_adapter.rs` (advisory, development host): two local `sshd` fixtures (staging, production) with separate CAs. Allowed command observed on staging. Refused: production target, wrong account, wrong principal, altered certificate, expired certificate, unknown host key, agent forwarding (no agent in the session), staging-CA certificate on production. Revoke with an open session (new login refused, open session still answers, report says not terminated). Local close of an owned session. Defeat runs for the principal check, the revoke claim and the KRL publish.

Not proven: a real vault-held CA key, a real remote host, a second `sshd` version, key enumeration (C-SSH-02 part), a same-UID agent or copied-key attack (C-SSH-03), remote termination of any session, restart recovery of the KRL.

## References

[ADR 0002](0002-derivative-credentials.md), [ADR 0008](0008-brokered-static-credentials.md), [ADR 0015](0015-database-issuance-and-session-termination.md), `ccsd/crates/core/src/ssh_cert.rs`, `ssh_issue.rs`, `ssh_session.rs`, [PROTOCOL.certkeys](https://cvsweb.openbsd.org/src/usr.bin/ssh/PROTOCOL.certkeys), [PROTOCOL.krl](https://cvsweb.openbsd.org/src/usr.bin/ssh/PROTOCOL.krl).
