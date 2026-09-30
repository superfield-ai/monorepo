# Platform engineering strategy

**Status:** direction of record, 30 September 2026. Read this before planning or implementing Platform work.

## Platform is the first customer

Platform is the first real application built with **Melt**. It uses the same Superfield tools that it will eventually offer customers. Product needs discovered while building Platform drive the interfaces, tests, and priorities of those tools. A Platform feature is complete only when the required upstream capabilities work through their public contracts in a running Platform slice.

The dependency direction is:

```text
Platform product need
    -> Melt framework capability or integration
        -> upstream Superfield capability, where Melt depends on one
    -> Melt release/integration
    -> Platform application feature
```

This is a development loop, not a license to copy an unfinished capability into Platform and leave the upstream product behind.

## Where changes belong

| Change | Home |
|---|---|
| Customer-specific workflow, product policy, tenant model, pricing, public Platform API, or deployment configuration | `platform` |
| Reusable application concern such as HTTP, data, auth, credentials, jobs, telemetry, UI serving, runtime, or deployment framework | `melt`, through a PR |
| Capability that Melt obtains from or must remain compatible with another Superfield tool | That tool's repository first, through a PR; then a Melt integration PR |
| Forge planning, protected execution, CI gates, agent orchestration, or agent harness behavior | `ctl` (`forgectl`, `flowd`, `workctl`) |
| Project and task isolation | `fastenv` |
| Credential policy, key custody, and brokerage | `ccsd` |
| Architecture rules and audit evidence contracts | `blueprint` |
| Chord protocol or Vamp evaluation semantics | `studio` |
| Wham renderer behavior | `wham` |

Use the actual dependency boundary, not a repository name alone, to decide where a change belongs. For example, Platform's browser pairing policy belongs here; reusable challenge verification belongs in Melt auth; a missing CCSD key operation belongs in CCSD, followed by the Melt adapter and finally the Platform flow. A Platform-specific interface is not automatically a Melt feature.

## Cross-repository change sequence

1. Specify the customer behavior and an end-to-end acceptance case in Platform. Name the Melt and other Superfield contracts the case needs.
2. Open the smallest upstream PR that supplies a missing underlying capability. Include a contract test and an example consumer where useful. Do not make Platform depend on an unmerged branch as its release path.
3. Open the Melt PR that exposes or integrates the capability as a reusable app interface. Pin and test the upstream version or protocol it consumes.
4. Implement the Platform feature against the merged Melt interface. Verify the whole path in an environment representative of the customer path.
5. Feed defects and missing general capabilities back upstream as new PRs. Keep temporary adapters explicit, tracked, and removable.

Changes that are independent may progress in parallel, but a production claim waits for the full chain. Record source revisions and protocol versions so a failed integration can be reproduced. Do not mark a Platform milestone complete because an upstream design or stub exists.

## Dogfood the development loop

`forgectl` is Platform's source of truth for feature work, dependencies, readiness, and gates. `workctl` drives the agentic development flow; `flowd` performs protected execution and records evidence. Run Platform's own work through this stack, including the work that improves the stack. A failure in the dogfood loop is a product finding for `ctl`, with a reproducible case and an upstream fix.

Before claiming this workflow is active, initialize the Platform forgectl plan, configure the protected executor and `workctl` flow, and complete one small Platform change through plan, agent run, CI evidence, and merge. Until that acceptance case passes, describe the workflow as a target. Keep any bootstrap work visible in the plan rather than hiding it in ad hoc shell commands.

For cross-repository work, link Platform's customer feature to each upstream PR and record the version that unblocks it. Upstream repos retain their own tests and release gates; Platform verifies the integrated customer journey. A green test in one repo is not evidence that the whole chain works.

## Current transition

The current local Git server in `src/main.rs` is an M0 prototype built directly on Axum and Tokio. It proves push and clone, but it is not the intended Melt application architecture. Its HTTP serving, auth, durable state, and deployment needs should become Melt requirements, then Platform should migrate to those interfaces. Keep the working Git round-trip as the regression case while this happens.

Melt's existing documents call it a reference implementation rather than a framework and say sibling repos are read as patterns without PRs. This Platform strategy adopts a new customer-driven relationship. Align Melt's own plan and repository instructions, and any affected sibling contribution rules, in their respective repositories before treating the new workflow as established. Do not silently work around contradictory instructions by copying code into Platform or Melt.

## Planning rule for every feature

Every Platform feature spec should answer:

- What customer action and observable outcome does it deliver?
- Which part is Platform policy, which part is reusable Melt behavior, and which lower-level Superfield tool owns any missing capability?
- Which upstream PRs and versions block it?
- What end-to-end test proves the integrated outcome, including authority and failure behavior where relevant?
- How will forgectl and workctl execute and record the work?

The [delivery plan](docs/plan.md) orders customer outcomes. The upstream PR graph is derived from those outcomes; it is not a separate roadmap that Platform waits for passively.
