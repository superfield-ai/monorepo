# ADR 0003: Remote identity and single-core ownership

**Status:** Proposed — optional hardened remote profile. The identity gateway is NOT selected (15 November 2026, see "Selection"). Built: the disabled-by-default gate (`ccsd --remote-identity FILE`, `identity_gateway.rs`) and the admission failure cases of "Validation", proven against a fixture SVID source in `tests/identity_gateway_process.rs`. Not built: a gateway process, mTLS, the SPIFFE Workload API client, X.509-SVID validation, and core's accept loop admitting an envelope. Evidence tier: advisory, "local two-process", one UID (a second user was available through `sudo -n` and was not used). Not proven: a real two-host network, separate machines, a real gateway.
**Date:** 2026-09-28
**Scope:** [PRD P1/P8](../prd.md), review finding 3.

## Context

A networkless core cannot itself terminate remote mTLS. A disposable guard asserting a SPIFFE ID would permit impersonation. Sharing encrypted files or KMS does not supply leader election, atomic approval consumption, or audit ordering.

## Decision

One active core owns each store. Reject concurrent writers using an exclusive local lock and filesystem permissions; do not place writable state on a shared multi-host filesystem. Restore/failover is a manual recovery ceremony that fences the old core and establishes a new externally recorded store incarnation; the local lock is a same-host guard only, and the cross-host fencing evidence and state machine are defined in [ADR 0010](0010-denial-durability-and-fencing.md) (adversarial finding AR-06). Active-active replication and cross-zone synchronization need a future consensus/fencing ADR and are not supported.

Remote clients authenticate to a dedicated trusted identity gateway using SPIFFE X.509-SVID mTLS. The core still accepts only local Unix sockets. The gateway sends a connection-bound authenticated identity envelope containing SPIFFE ID, trust domain, certificate fingerprint/expiry, connection ID, and request ID. Core accepts these envelopes only from its configured gateway service identity. A generic guard cannot supply one. Gateway compromise permits principal impersonation within accepted policy and is explicitly a trusted-component failure.

Use the Workload API streaming X.509 identity and bundle updates, rather than polling on a fixed hourly assumption. Configure/pin the local Workload API endpoint and permitted trust domains through signed policy. Atomically replace identity and bundles on valid updates. Stop new remote requests on expired identity, unavailable required trust bundles, or invalid updates; transient disconnection may use still-valid cached material until expiry. Revalidate connection authority on each request and close/drain connections when identity expires or trust is removed. Authorization matches the exact SPIFFE ID after certificate and trust-domain validation.

Candidate Rust integration is `spiffe` with `rustls`/`tokio-rustls`; exact versions and verifier integration are an implementation spike, not selected dependencies already present. Apply X.509-SVID validation, not generic web PKI validation alone. Federation and custom trust domains must be explicitly configured; no trust-on-first-use from remote peers.

## Selection

Not selected, by default, 15 November 2026 (planner scope decision for `ccsd-m5-identity-gateway-failure-tests`). Milestone 5 lists a remote identity gateway "if selected". No owner selection is recorded, and the production SPIFFE infrastructure is an optional adapter that never gates (`docs/engineering-strategy.md` section 4, "Optional external items"). So remote identity is disabled unless a gateway and a trust policy are both configured, and `ccsd` prints which is missing at start. A complete configuration still admits nothing, because no gateway process is shipped. The owner may select a gateway later. That would add the gateway process and wire admission into core. The fixture's admission order is the contract that work must keep: connection binding, then the gateway trust list, then the SVID source (a cached answer only until expiry), then trust domain, bundle, expiry and exact policy match. The trust list is read again on each request, so removing a gateway identity stops its next request, which the fencing machine needs ([ADR 0027](0027-fencing-wired-into-daemon-and-restore.md) removes the gateway identity as item 1 evidence).

## Consequences and alternatives

Local-only operation needs no SPIFFE deployment. Remote identity depends on operator-managed SPIFFE infrastructure and a trusted gateway. Putting mTLS in core conflicts with the chosen boundary; trusting arbitrary guards conflicts with authenticated attribution. Multiple cores against one sealed store would create unsafe replay/ordering behavior and are deferred.

## Validation

Valid/wrong trust domain; mismatched SPIFFE policy; identity expiry on a persistent connection; streamed key/bundle rotation; bundle removal; Workload API disconnect; forged envelope from a guard; gateway restart; writer collision; fenced restore and epoch replay. Hardened remote support stays disabled until these pass.

## Reference

[SPIFFE Workload API specification](https://spiffe.io/docs/latest/spiffe-specs/spiffe_workload_api/)
