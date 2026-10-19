# Fleet scope, grants and secret confinement

## MVP decision

Recommend a single protected Linux executor for the first unattended MVP, with portable clients and interfaces that retain explicit installation/project identities. Qualify multi-node execution as the next delivery milestone. This reduces the number of independent failure modes in the first end-to-end proof; it does not remove peer receipts from the architecture or change the live ledger's priority. The phase-2 proposal's open MVP question receives a concrete answer here, subject to operator adoption.

For the multi-node milestone, use explicitly enrolled peers from the existing git-backed roster. A roster entry supplies endpoint, installation ID, supported protocol/profile and trust-reference IDs. Discovery supplies addresses only; it cannot grant authority. No broadcast discovery or central scheduler is needed. The current path-based peer adapter remains a test/development interface, with a separate remote transport implementation.

Git replication alone cannot enforce an exclusive global claim during a network partition. Choose a designated claim owner for each feature/project epoch if cross-node exclusive assignment is required: acquisition and renewal go to that owner, and disconnected peers stop obtaining new claims. Claims remain forge coordination, outside flowd. Epoch changes require explicit handover; do not auto-elect two owners from disconnected git views. For the initial fleet, a statically configured owner is sufficient. If availability instead requires speculative duplicates, explicitly accept duplicate compute and fence merges at the protected ref; never advertise that as exclusive claims.

## Executor trust and receipts

Pairing a node for plan synchronization does not make its CI authoritative. Merge policy explicitly trusts protected executor receipt keys and profiles per project. Transport receipts through existing git result synchronization. Verify current trust and exact candidate binding on consumption. A worker-controlled host can contribute code and advisory results; it cannot become a protected executor through a self-reported profile.

Maintain an administrative fleet inventory listing enrolled authorities and last acknowledged policy generation. Enrollment of an additional executor must update that inventory before it can receive distributed secrets. Unknown/unreachable nodes appear as incomplete coverage, never as revoked or grant-free.

## Grant inspection and revocation

Keep grants local to each authority. First add an administrative local command returning grant IDs, capability/secret reference names, project scope, expiry and policy generation, never plaintext values. Then add explicit administrative fan-out over the enrolled roster. This extends the old 'no grant query' scope intentionally; ordinary sessions retain access only to their own authorized operation information.

Revoke-everywhere is a tracked fan-out operation, not a fictitious distributed transaction. Persist a revocation ID and target set; each authority durably denies new use, revokes affected sessions/cancels affected runs, and returns its applied generation. Report acknowledged, unreachable and failed targets separately. New nodes must install the latest revocation generation before receiving grant material. Keep tombstones through node reenrollment and secret-version lifetime.

An offline executor cannot learn a new revocation instantly. For higher-risk secrets require short policy freshness leases: when the lease expires, the authority refuses new secret delivery and renewal. Renew through the administrative distribution channel. This trades offline availability for bounded stale authority. Revoking delivery cannot erase a secret already read by a command; rotate/revoke the downstream credential at its issuer as part of incident recovery. Do not let fleet-wide session revocation stand in for that action.

## Network plus secrets

Make their joint use an explicit profile permission checked against the combined request. Permit ordinary dependency fetch with network and no secrets; run tests offline where possible; isolate publishing in a dedicated step with a short-lived, narrowly scoped downstream credential. Unattended approved publishing must not introduce a manual approval pause.

Destination allowlists reduce exposure but do not prevent a secret being sent to an attacker-controlled repository at an allowed service. Highly sensitive credentials belong in typed authority actions with constrained arguments, not a general shell. Redaction protects accidental logs, not arbitrary transformations of a secret.

For the initial protected executor, give each active distinct egress policy a dedicated proxy listener/network binding, keyed by an immutable policy digest. Container network rules allow only its bound proxy and required controlled DNS route; deny direct egress, including IPv6 and alternative transports. Do not take policy identity from a client-supplied HTTP header. Later a shared proxy may map unforgeable runtime network identity to policy; defer that complexity until scale justifies it. Re-resolve/check addresses at connection time and reject private/metadata targets unless explicitly allowed; DNS names alone are not a complete network boundary.

Default proxy logs accept only hostname and decision in their API. A bring-your-own proxy is an explicit deployment profile with operator-owned logging assurance; it cannot silently inherit the protected default's guarantees. TLS termination/content inspection is outside the baseline.

## Secret file identity and caches

The authority selects the container uid/gid from the registered execution profile and creates the private workspace with compatible ownership. Provision secret files for that same identity; validate before starting. Never infer a privileged uid from a caller-selected worktree owner. Developer workspaces with incompatible ownership fail with a diagnostic before secret delivery. Names and mount paths contain only opaque IDs or secret names, never secret values.

Use read-only ephemeral secret delivery, remove it after confirmed runtime termination, and scrub output before spooling across chunk boundaries. A builder receives no authority credentials or Docker socket. Partition mutable caches by project and trust profile; treat them as untrusted acceleration, never as provenance evidence. A privileged publish action must not consume arbitrary worker-writable executable cache entries.

## Acceptance

Test two authorities and a disconnected third; revocation reporting must remain incomplete until the third acknowledges or loses its freshness lease. A newly enrolled node must not resurrect a revoked grant. Verify plan-paired/untrusted executor receipts fail gates. Exercise claim-owner partition and epoch handover. Test two simultaneous egress policies, spoofed proxy identities, direct IP/IPv6 routes, DNS rebinding, allowed-host exfiltration assumptions, mismatched workspace ownership, and cleanup after authority crash. None of these tests may require real production secrets.

Sources: [flowd risks](../../technical/flowd.md#open-questions-and-risks), [peer evidence](../../flowd-transports.md#72-evidence-across-equivalent-nodes), [MVP scope question](../../plan/phase2-ctl-plan.md#phase-4--mvp-gaps-now-settled-by-the-review).
