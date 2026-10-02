# ADR 0004: Policy schema and evaluation

**Status:** Proposed — parser and authorization validation pending. Revised 2026-10-02 to close adversarial finding AR-01.
**Date:** 2026-09-28, revised 2026-10-02
**Scope:** [PRD P3/P5/P8](../prd.md), review finding 5, adversarial findings [AR-01 and AR-08](../code-reviews/2026-09-28-adversarial-design-review.md).

## Context

YAML authoring, binary core messages, path matching, tier gates, rate limits, and quorum updates need one authoritative interpretation.

## Decision

The CLI compiles a restricted YAML authoring document into a typed deterministic CBOR policy. Reject duplicate keys, aliases, custom tags, unknown fields, invalid types, and ambiguous values. Core accepts only the typed binary policy and independently validates its structure and semantics. Approval binds the canonical binary hash, not original YAML formatting. Review displays the exact normalized policy and semantic diff before signing. No YAML parser runs in core.

Policy fields: schema version, store ID, monotonically increasing policy epoch, roster epoch, mode, rules, issuer profiles, audit limits, and monitoring requirements. Each rule has a unique ID, an allow/deny effect, a **selector** block and a **constraint** block. Team mode requires quorum for every policy/roster update; development allows one administrator for sandbox Tier 0/1 and emits its weaker mode in audit.

- **Selectors** decide whether a rule applies to a request: actions, principal selectors, path patterns, and permitted tiers. Nothing the requester chooses in the request body is a selector. A request's requested lifetime, scope, destination, delivery mode, or budget never changes which rules apply.
- **Constraints** decide whether an applicable request is permitted: maximum local lifetime, maximum upstream lifetime, allowed upstream scopes, allowed destinations, allowed delivery modes, minimum identity assurance, and mint/use rate budgets. A constraint can only narrow; it can never make a rule stop applying.

A rule with no constraint on some field imposes no bound on that field. A deny rule carries selectors only.

Paths are case-sensitive absolute logical paths made of ASCII segments `[A-Za-z0-9_-]+`. No empty segments, `.`/`..`, escapes, percent decoding, or filesystem resolution. Patterns allow literal segments, a whole-segment `*`, and terminal `**` for zero or more segments; no regex or partial wildcard. `/team/*` matches one segment only. `/team/**` matches `/team` and its descendants. Root path `/` is not a secret name.

Selectors within a rule are conjunctive; explicit alternatives are separate rules. Supported evidence is authenticated local UID/service identity, optional executable hash/cgroup as attribution constraints, or exact gateway-verified SPIFFE ID. A selector cannot upgrade advisory evidence into strong identity. Unknown or missing required evidence fails closed.

Evaluation order: validate request/schema → authenticate session/assurance → check emergency freeze and restart reconciliation state ([ADR 0010](0010-denial-durability-and-fencing.md)) → select applicable rules by selectors only → deny if any applicable deny rule exists → deny if no applicable allow rule exists → compute the effective constraint set → check the request against the effective constraint set → enforce tier/quorum gate → atomically reserve every charged budget → append authorization intent. On execution recheck policy epoch and deadline; no cached old-policy grant for new operations.

### Constraint combination (AR-01)

Allow rules are **grant-and-constrain**, not additive. The effective constraint set of a request is the intersection of the constraints of **every applicable allow rule**, computed before the request's values are consulted:

| Constraint | Combination over all applicable allow rules |
|---|---|
| Maximum local lifetime, maximum upstream lifetime | Minimum of the stated maxima |
| Allowed upstream scopes, allowed destinations, allowed delivery modes | Set intersection |
| Minimum identity assurance | Maximum of the stated minima |
| Rate budgets | Every applicable allow rule's bucket is charged, plus the principal-wide aggregate |

The request is permitted only if every requested value fits the effective constraint set. Requesting a larger lifetime, a wider scope, or a different delivery mode can therefore only move a request from permitted to denied, never the reverse: the applicable rule set is a function of selectors alone, and the effective set is monotone in the applicable rules. The earlier text "apply the most restrictive matching allowed limits where several complete rules match" is withdrawn, because it let the requested value decide which rules counted.

A policy whose applicable allow rules can intersect to an empty set for a reachable selector combination (for example, two rules on the same principal/path/action with disjoint scope lists or disjoint delivery modes) is **incompatible** and is rejected at compile time by the CLI and again at apply time by core. Operators express alternatives as rules with disjoint selectors, not as overlapping rules with different constraints. A rule whose only purpose is to narrow an existing grant is written as a `constrain` rule: an allow rule with selectors and constraints that is explicitly marked as granting nothing on its own. It participates in the intersection but does not satisfy the "at least one applicable allow" step.

Budget charging is all-or-nothing. Core reserves the required amount in every charged bucket in one journal transaction; if any bucket lacks capacity, nothing is charged and the request is denied with the exhausted bucket named in audit. Two concurrent reservations serialize through the single writer, so the ordering permutation cannot overdraw a bucket. Failed provider mints keep their charge.

Use explicit fixed-window or token-bucket budgets keyed by principal + rule and a principal-wide aggregate cap. Initial proposal is a token bucket with configured capacity/refill; persist budget state, never refill beyond capacity after downtime, and handle wall-clock rollback conservatively. Charge failed mint attempts too; no retry resets. Baseline-derived anomaly detection is later work and not a current control. Automatic emergency freeze can only restrict permissions; unfreeze in team mode requires quorum. Run-wide CI budgets (AR-08) need an authenticated budget scope supplied by the identity gateway, not the caller; that schema is still open and is tracked in the review disposition.

## Consequences and alternatives

A minimal grammar avoids general expression evaluation in core. Rejected alternatives: unrestricted YAML in core, regex path rules, permissive defaults, merging partial allows, additive allows with a separate mandatory-constraint layer (two mechanisms for one question, and the additive reading is exactly the AR-01 escape), constraint satisfaction as a matching criterion, and a policy signature over a rendering different from executed bytes. Global freezes may be issued by a preauthorized incident responder without quorum because denial is safe; widening/resuming authority still requires quorum.

## Validation

Canonical roundtrips; duplicate/unknown fields; glob boundaries; missing identity; contradictory rules; scope escalation; policy downgrade; concurrent rate reservation; restart/clock rollback; stale-policy approvals; unfreeze without quorum; and test vectors shared by approver display and core evaluation.

AR-01 golden counterexamples, owned by M0 and required before any M1 grant: two allow rules on one principal/path/action with upstream lifetime maxima of 3,600 and 300 seconds must deny a 3,600-second request and permit a 300-second one, in both rule orders; the same for overlapping scope lists, delivery modes, destinations, and assurance minima; an incompatible pair must be rejected at compile and apply time; a `constrain` rule alone must not grant; a property test must show that raising any requested value never turns a denial into a permit; and two concurrent reservations against one nearly exhausted bucket must leave exactly one charged. These cases are listed as policy counterexamples in the [testing design](../testing-design.md#m0--build-the-harnesses-first).
