# ADR 0008: Brokered static credentials in production

**Status:** Proposed — product and custody decision for adversarial finding AR-02; fixture and broker validation pending.
**Date:** 2026-10-02
**Scope:** [PRD P1–P3/P10 and §4](../prd.md), [architecture §4 and guardrail 1](../architecture.md), [ADR 0002](0002-derivative-credentials.md), [testing design A2/G-02](../testing-design.md), adversarial finding [AR-02](../code-reviews/2026-09-28-adversarial-design-review.md).
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None. Narrows the ADR 0002 consequence that non-derivable providers are Tier 0 candidates only.

## Context

Many paid services issue one long-lived API key and offer no derivative-token API. The tier model gave such a key no routine production path: Tier 0 was development-only, Tier 1 required an expiring derivative, and Tier 2 required quorum for every operation. Teams would mislabel the key as Tier 1, invent an undocumented Tier 0 production mode, or decline the workflow. Any of those breaks the "no root key in disposable guards" guardrail or the honesty of the tier labels. The review required a decision on how production use of a non-derivable credential is represented, which process sees it, and how its non-revocable-copy risk is stated.

## Decision

Custody tier and issuance capability are separate attributes of every secret version.

- **Tier** keeps its meaning from [PRD §4](../prd.md#4-secret-tiers): who may export, what approval is needed, and how the value is sealed.
- **Issuance capability** is one of `derivative` (the provider mints a bounded expiring credential from this root, as in ADR 0002) or `static` (the stored value is itself the upstream credential and the provider offers no bounded derivative). It is set at import from the provider adapter's `capabilities()` and cannot be changed without re-tiering authority.

A Tier 1 secret may be `static`. Its production use is the **brokered-static** delivery mode, which policy must allow explicitly per rule under [ADR 0004](0004-policy.md); the default delivery mode remains `derivative`. Brokered-static works as follows:

1. The **static-key broker** is an instance of the trusted provider broker role, isolated per provider identity and UID. It is the only process other than core that sees a static key. Core releases the key to the broker for one session, bound to a session ID, store incarnation, policy epoch, destination set and deadline, and the broker zeroizes it at session end.
2. The disposable execution guard terminates the child's TLS with the per-run CA, builds the validated request object of [ADR 0009](0009-proxy-request-contract.md), and forwards that object with the opaque session handle to the broker over a local socket. The guard never holds the static key and no field of the child request can address it.
3. For every request the broker asks core for a per-request authorization and use-intent, exactly as the derivative path does. Core evaluates policy, charges budgets, and journals the intent before replying. The broker then reconstructs the upstream message from the validated object, injects the key in the adapter's declared authentication field, validates upstream TLS, and sends.
4. Local revoke, lease expiry, session end and emergency denial stop new brokered uses at step 3. A key copied out of the broker or stolen from the provider's own systems remains valid until upstream rotation; CCSD states this as a **non-revocable copy exposure** in `inspect`, in every grant audit record, and in the operator report, with rotation under [ADR 0007](0007-rotation-and-releases.md) as the only remedy.

Guardrail 1 is unchanged: the guard receives no root key. The broker is a trusted service with an explicit compromise consequence, as ADR 0002 already states for derivative brokers. The blast radius of a compromised static-key broker is every static key released to it during its sessions, usable until each is rotated, plus any further brokered requests within its sessions' budgets.

Production policy may not select a guard-side delivery (`fd`, `memfd`, environment) for a `static` secret; those remain the development-only Tier 0 fallback with `weak_path=true`.

Owner decision, 6 November 2026, in the owner's words: "ideally we always use brokers. CCSD users have the option of having an environment variable be set up in the container, but that is a lower security option." Brokers stay the default. The environment option is the `Environment` delivery mode of [ADR 0012](0012-released-static-secrets.md), "Environment delivery": CCSD sets the variable at the authorized workload's activation, only under a policy rule that names the mode, at Tier 0 with `weak_path`. It does not change the production rule above. For a database password the broker is the Postgres static-key broker of [ADR 0013](0013-postgres-static-key-broker.md): core authorizes and journals each workload connection, the broker authenticates upstream with SCRAM-SHA-256, and the workload connects to a local socket with no password. Core refuses to shorten or relabel the provider's lifetime for a `static` secret: `provider_expires_at` is recorded as `none` and displayed as such.

## Consequences and alternatives

Broad provider support no longer depends on every provider offering derivatives, and the tier labels stay honest. The cost is a second trusted injection path and a broker that holds a root during a session. Alternatives rejected: an external vault or key-holding product, which the product goal excludes; injection from the disposable guard, which places a root in a guard; a fake short upstream lifetime, which misreports exposure; and Tier 2 per-operation quorum for every static use, which is unusable for unattended CI and agents. Affected documents: PRD §4, architecture §4 and the component table, ADR 0002 consequences, testing design A2/G-02.

## Validation

M0 includes a synthetic paid provider that supports only a static key. Required cases, with the derivative path kept as the control: the key works under a documented production policy and the agent sandbox, transcript and model traffic contain no key (A-API-06); a local revoke stops the next brokered use; a copied key remains usable at the fixture until the fixture's rotation, and the report says so; a `static` secret requested with a guard-side delivery is denied in production mode; compromising the broker in the harness reveals exactly the sessions' keys and nothing sealed in core. G-02 adds this provider as its second fixture. Support is claimed only when M2 proves the HTTP slice with this fixture.

## References

[ADR 0002](0002-derivative-credentials.md), [ADR 0004](0004-policy.md), [ADR 0009](0009-proxy-request-contract.md), [PRD §4](../prd.md#4-secret-tiers), [architecture §4](../architecture.md#4-credential-issuance-and-execution), [review disposition](../code-reviews/2026-09-28-adversarial-design-review.md#current-disposition--2-october-2026).
