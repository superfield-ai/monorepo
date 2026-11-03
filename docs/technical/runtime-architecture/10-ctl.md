# 10. ctl as a client

## Current baseline

ctl already selects exactly one CI isolation backend, Docker or fastenv, and refuses fallback. Its fastenv arm is not a usable general CI implementation. Fastenv has a smaller implemented service seam, but it lacks the extended operations, grants, networking, recovery and profile evidence required here. Adding a socket listener alone does not make `confine_ci` safe.

Docker remains the current CI and workctl agent mechanism. This chapter defines a gated migration, not a change to the running loop or permission to use an unconfined agent. Root `AGENTS.md` and the engineering strategy continue to govern execution.

## CI integration

flowd enrolls as a controller and reserves a CI deployment with an epoch and job ID. The job spec preserves the unprivileged mapped user, read-only root, bounded scratch, approved worktree mounts, named environment and trace context. It selects the `ci-isolated` profile and refuses before running when its image/user mapping, storage limits, protocols, or network grants are unsupported. A warm workspace is an optimization after admission, not a substitute for checking the toolchain image and mounts.

Job worktree and toolchain access use registered mount capabilities. Within a job, an optional sibling-launch grant lists permitted repositories/digests, service operations, mounts, endpoints, deadlines and aggregate budgets. flowd reserves those children against the same job budget. The grant cannot authorize host hooks, general registry reads, arbitrary volumes, or further delegation by default. Job cancellation revokes the grant and reconciles all child incarnations and retained artifacts before reporting cleanup complete.

Sibling launches provide peer service execution within an attenuated grant, but they are explicitly distinct from native recursive containment (confirmed owner requirement of 23 October 2026, FastEnv PRD) and cannot satisfy native nesting acceptance. Native nesting requires recursive containment and independent multi-layer enforcement. A checked fastenv socket is still valuable authority. It is never described as harmless merely because it is not a Docker socket. A connection carries no authority (owner decision of 25 October 2026, chapter 9), so an inherited or forwarded connection transfers nothing without a valid token bound to the enrolled peer; flowd must test them with hostile CI input.

CI outcomes distinguish successful exit, failed exit, timeout, interrupted, refused, and unknown. A lost exit while the service is down cannot become a green result. Event gaps trigger scoped snapshot reconciliation, and receipt records bind the actual SHA, container incarnation, provider/profile, tier, exit observation and execution evidence. Current advisories stay advisory; this design does not promote them to protected evidence.

## Registry ownership

`ctl/crates/oci` remains the node's compressed blob store and repository reachability authority. flowd's CI digest grants and registry policy both apply. The local descriptor API must run the same reachability checks as the HTTP path before handing any content to fastenv. The fastenv service owns unpacked layers and pins, not a bypass around registry rules. Offline reuse requires the explicit authorization in chapter 4.

## Agent sandbox

Moving workctl's agent sandbox requires a separate acceptance feature after CI parity. The owner confirmation is recorded in "Agent runtime decision" below. The profile must demonstrate outbound model-service access, protected credential handling, worktree isolation, cancellation, and children cleanup on the actual vendor CLI image. Native's initial TCP endpoint profile cannot claim compatibility with arbitrary tools or protocols.

Until CCSD's proxy, binding and monitoring features land, the runtime cannot advertise the P10 agent-secret guarantee. Any existing credential delivery stays labeled with its actual exposure model under the current approved sandbox. A future `native-agent-proxy` switch refuses unsupported raw-key clients instead of silently copying credentials into the new container.

## Agent runtime decision

Owner decision of 25 October 2026, delegated to the coordinator, most conservative option: workctl agent sandboxes may migrate from Docker to the proven fastenv profile, but only after CI parity is demonstrated. Docker stays the default and the supported path until then. This resolves the open decision and the plan feature `ctl-agent-runtime-decision`.

- Conditions: `ctl-ci-fastenv-backend` and `ctl-nested-containers-via-fastenv` are merged and green on their protected profile. The separate acceptance feature `ctl-agent-sandbox-on-fastenv` then proves the actual vendor CLI image, outbound model-service access, credential handling, worktree isolation, cancellation and child cleanup.
- Default: no migration happens by default. The migration needs its own explicit switch that an operator sets. Without the switch the agent sandbox is Docker. Merging the conditions does not flip the default.
- Rejected path: migrating the agent sandbox without CI parity, or migrating it implicitly when fastenv becomes available. A request for the fastenv agent sandbox before the conditions hold is refused by name and never falls back silently to either backend.
- Authority implications: the answer permits a gated migration. It does not approve the fastenv agent profile, the sibling-launch grant, the `trusted` tier or any credential mode. Agents still run in the plan's workctl sandbox and never unconfined. The P10 agent-secret guarantee stays unadvertised until the CCSD features land.
- Owner confirmation, 1 November 2026: the owner confirmed this decision directly. workctl uses Docker by default, and fastenv is the optional agent sandbox until fastenv works well. Development on the fastenv agent sandbox continues until it is good enough to replace the Docker implementation, and replacing Docker is the goal. This matches Melt's decision of the same day (`melt/docs/decisions.md`, 2026-11-01). Because replacing Docker needs parity, a native agent job may reach exactly the hosts the Docker sandbox's egress proxy allows (`crates/fastenv/docs/service-seam.md`, "Vendor-CLI endpoints, settled 1 November 2026"). `ctl-agent-sandbox-on-fastenv` depends on `fastenv-vendor-egress`, which adds that path.
- Implemented outcome, 1 November 2026 (`ctl-agent-sandbox-on-fastenv`): the explicit operator switch is `workctl sandbox set --agent-backend fastenv`, and Docker stays the default without it. ctl's native agent profile, its acceptance and its capability and refusal matrix are in `ctl/docs/architecture.md`, "The native agent sandbox". A selected native sandbox is refused by name, never by fallback, because no wire adapter serves the native agent host yet. A real workctl turn with a live claude login through the relay is a supervised step that has not run, so the profile is not observed and stays unapproved.
- Owner decision, 3 November 2026: `ctl-agent-sandbox-on-fastenv` closes without the live vendor login turn. The live Claude login step is removed from its acceptance criteria and test plan. The proof of vendor CLI use in the native sandbox moves to a separate feature, `native-agent-vendor-cli-conformance`, which tests the common AI CLI vendors (claude, opencode, codex, agy and others) reproducibly and with no human in the loop. Until that feature reports, the capability matrix row for a real vendor turn stays "Not observed", Docker stays the default, and no test is reported as a live vendor run.
- Affected features: `ctl-agent-sandbox-on-fastenv` (owner confirmation is now recorded, with the conditions above as its dependencies), `ctl-ci-fastenv-backend` and `ctl-nested-containers-via-fastenv` (the parity gate; requires recursive containment and independent non-escalation proof).

## Canonical destination

The CI backend contract belongs in `ctl/docs/technical/ci-sandbox-backends.md`; agent sandbox and nested-container changes belong in `ctl/docs/architecture.md`. Their changes follow the migration dependencies in chapter 12. This document neither changes the plan ledger nor claims those features are filed or implemented.
