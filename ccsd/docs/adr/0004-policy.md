# ADR 0004: Policy schema and evaluation

**Status:** Proposed — parser and authorization validation pending.
**Date:** 2026-09-28
**Scope:** [PRD P3/P5/P8](../prd.md), review finding 5.

## Context

YAML authoring, binary core messages, path matching, tier gates, rate limits, and quorum updates need one authoritative interpretation.

## Decision

The CLI compiles a restricted YAML authoring document into a typed deterministic CBOR policy. Reject duplicate keys, aliases, custom tags, unknown fields, invalid types, and ambiguous values. Core accepts only the typed binary policy and independently validates its structure and semantics. Approval binds the canonical binary hash, not original YAML formatting. Review displays the exact normalized policy and semantic diff before signing. No YAML parser runs in core.

Policy fields: schema version, store ID, monotonically increasing policy epoch, roster epoch, mode, rules, issuer profiles, audit limits, and monitoring requirements. Each rule has a unique ID, allow/deny effect, actions, principal selectors, path patterns, permitted tiers, maximum local/upstream lifetime, scope/destination constraints, allowed delivery modes, minimum identity assurance, and mint/use rate budgets. Team mode requires quorum for every policy/roster update; development allows one administrator for sandbox Tier 0/1 and emits its weaker mode in audit.

Paths are case-sensitive absolute logical paths made of ASCII segments `[A-Za-z0-9_-]+`. No empty segments, `.`/`..`, escapes, percent decoding, or filesystem resolution. Patterns allow literal segments, a whole-segment `*`, and terminal `**` for zero or more segments; no regex or partial wildcard. `/team/*` matches one segment only. `/team/**` matches `/team` and its descendants. Root path `/` is not a secret name.

Selectors within a rule are conjunctive; explicit alternatives are separate rules. Supported evidence is authenticated local UID/service identity, optional executable hash/cgroup as attribution constraints, or exact gateway-verified SPIFFE ID. A selector cannot upgrade advisory evidence into strong identity. Unknown or missing required evidence fails closed.

Evaluation order: validate request/schema → authenticate session/assurance → check emergency freeze → match action/path/tier/principal → apply any matching deny → require at least one fully satisfying allow → enforce tier/quorum gate → atomically reserve rate budget → append authorization intent. Request scope, destination, and delivery must fit one complete allow rule, never a union assembled from partial allows. Apply the most restrictive matching allowed limits where several complete rules match. On execution recheck policy epoch and deadline; no cached old-policy grant for new operations.

Use explicit fixed-window or token-bucket budgets keyed by principal + rule and a principal-wide aggregate cap. Initial proposal is a token bucket with configured capacity/refill; persist budget state, never refill beyond capacity after downtime, and handle wall-clock rollback conservatively. Charge failed mint attempts too; no retry resets. Baseline-derived anomaly detection is later work and not a current control. Automatic emergency freeze can only restrict permissions; unfreeze in team mode requires quorum.

## Consequences and alternatives

A minimal grammar avoids general expression evaluation in core. Rejected alternatives: unrestricted YAML in core, regex path rules, permissive defaults, merging partial allows, and a policy signature over a rendering different from executed bytes. Global freezes may be issued by a preauthorized incident responder without quorum because denial is safe; widening/resuming authority still requires quorum.

## Validation

Canonical roundtrips; duplicate/unknown fields; glob boundaries; missing identity; contradictory rules; scope escalation; policy downgrade; concurrent rate reservation; restart/clock rollback; stale-policy approvals; unfreeze without quorum; and test vectors shared by approver display and core evaluation.
