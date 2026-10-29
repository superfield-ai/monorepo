# 5. Providers and capability profiles

## One backend contract

`melt-runtime` calls `fastenv::Backend`, named `Provider` in Melt. `Native` speaks the negotiated socket protocol. The optional `Docker` implementation uses Docker's CLI/API under the controller's authority. During migration `LocalProvider` wraps today's Melt launcher and is removed only after its consumers have supported replacements.

The interface follows chapter 4: commands carry operation identity and expose pending or uncertain outcomes.

```rust
pub trait Backend: Send + Sync {
    fn capabilities(&self) -> Result<Capabilities, BackendError>;
    fn submit(&self, request: &Mutation) -> Result<Operation, BackendError>;
    fn operation(&self, session: &SessionId, request: &RequestId) -> Result<Operation, BackendError>;
    fn snapshot(&self, scope: &Scope) -> Result<Snapshot, BackendError>;
    fn events(&self, scope: &Scope, after: Cursor) -> Result<EventStream, BackendError>;
    fn logs(&self, incarnation: &IncarnationId, from: LogCursor) -> Result<LogStream, BackendError>;
}
```

`Mutation` is a versioned enum for pull/create/prepare/activate/replace/stop/signal/exec/remove and the controller/worker operations of chapter 6. It carries session/request IDs, scope, and expected generations. `Operation` distinguishes accepted/pending, succeeded, failed, and unknown. State-changing calls do not retry an unknown operation automatically. Streams have cancellation, deadlines, bounded buffering, and explicit gaps. Refusals include field, reason, and missing capability.

A release record fixes provider, tier, profile, backend version, deployment generation, and capability set. Restart and rollback use that same provider; changing provider is a new explicit deployment with a migration plan for data and identity. Preflight validates the whole spec before pulls or process changes. Runtime loss of a capability stops dependent work with an explicit degraded state; it never selects a weaker provider.

## Profiles, with required behavior

Profiles are versioned acceptance contracts, not marketing labels. A provider implements a profile only when every required positive and negative test passes. Correctly refusing a required feature means the profile is unsupported.

| Profile              | Required capabilities                                                                                                                                                               | Eligibility                                                                                                                                                                                                      |
| -------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `native-worker`      | Grant isolation, declared queue/collector TCP paths, durable operations/events, controller fencing, reservations, worker drain, applicable storage bound                            | Native target; no credential secrecy claim when `credentials.mode: none`                                                                                                                                         |
| `native-agent-proxy` | `native-worker` foundation plus CCSD activation, proxy-only authorization, monitored logs, delegated-call tests, hostile-writer storage protection                                  | Native target after CCSD and storage proof; never selected early                                                                                                                                                 |
| `native-service`     | Grant isolation, readiness, declared ingress/dependencies, persistent volume fencing, recovery and rollback                                                                         | Native target for compatible users/images/protocols                                                                                                                                                              |
| `native-nested`      | Grant isolation, recursive hierarchical namespace containment, descendant PID namespace, aggregated cgroup v2 bounds, parent-owned lifetime, independent non-escalation enforcement | Native target after recursive containment prototype and independent enforcement proof; sibling services (peer containers with parent labels) are explicitly distinct and never count as native nested acceptance |
| `local-app`          | Explicit local trust, process lifecycle, recovery, health, file delivery if requested, declared limit semantics                                                                     | Docker initially; the `trusted` tier is rejected                                                                                                                                                                 |
| `ci-isolated`        | Untrusted-job confinement, authenticated grants, enforced declared network policy, bounded shared resources, honest exit evidence                                                   | Native only after applicable CI acceptance; existing Docker CI remains its independently tested path                                                                                                             |

The operator can choose a dedicated bounded filesystem or an approved quota extension to satisfy a profile's hostile-writer storage requirement. An `observed` disk limit alone is eligible only for a profile that explicitly accepts that risk, such as `local-app`.

## Capability matrix

| Capability                           | Native target                                      | Docker adapter target                                                                                                                                    |
| ------------------------------------ | -------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Image admission                      | Repository/digest authorization even on cache hits | Same admission before Docker pull or reuse                                                                                                               |
| Lifecycle identity                   | Durable service generations and incarnations       | Persistent adapter journal plus immutable Docker container IDs and controlled labels                                                                     |
| Prepare/activate                     | Trusted barrier before application code            | Prepare creates a stopped Docker container and activate starts it; pre-exec workload binding is unsupported until a trusted entry barrier is implemented |
| Authentication for delegated clients | Enrolled principal and job-scoped signed token     | Refused; the adapter is a trusted controller client, not a sandbox socket                                                                                |
| Networking                           | Explicit TCP relay endpoints, no ambient route     | `none` or explicit local-app networking; collector-only policy refused until equivalent restrictions are proven                                          |
| Memory / CPU / pids                  | Group OOM / throttle / creation refusal            | Equivalent declared semantics, checked against engine/controller support                                                                                 |
| Disk                                 | Explicit hard or observed accounting capability    | Hard quota refused initially; observed usage only where profile permits                                                                                  |
| Deadline                             | Durable service-owned enforcement                  | Refused initially if controller death can defeat it; add a durable watchdog before advertising support                                                   |
| Workspace fork                       | Verified shared base and copy-on-write             | Refused initially                                                                                                                                        |
| File credentials                     | Explicit file mode; runtime trusted with bytes     | Same exposure classification, approved bind mounts                                                                                                       |
| CCSD proxy-only mode                 | After activation, identity, and monitoring proof   | Refused initially; a host uid alone does not prove workload binding                                                                                      |
| Health                               | Scoped service probe through admitted endpoint     | Controller probe at an explicitly reserved address; no automatic public port                                                                             |
| Telemetry                            | Generic Melt spans plus native launcher spans      | Generic Melt spans and Docker stats; no fabricated native span                                                                                           |

Unsupported user mappings, host hooks, arbitrary OTLP URLs, unimplemented hard disk bounds, and unsupported protocols are refused by name on every provider. Normal Docker bridge membership does not restrict traffic to a collector. The adapter must either demonstrate the requested endpoint policy or refuse it. A local-app user can explicitly request broader networking; that record cannot claim native endpoint confinement.

The Docker adapter journals request intent before CLI/API calls and locates created containers using an operation UUID label it controls. When an API outcome is uncertain it reconciles by immutable ID and authenticated scope before considering any retry. If it cannot establish whether an exec ran, the result is unknown. Other Docker users with daemon authority are outside this adapter's security boundary. Adapter restart must not adopt arbitrary containers with a matching human-readable name. Implemented state, the refusal matrix and the evidence are in `crates/fastenv/docs/service-seam.md`, "Docker backend, as implemented". The adapter implements the `local-app` subset it can prove and refuses the rest by name. It reports `local-app` as `incomplete` until the uncovered cases have code.

## Deployments and volumes

`melt deploy` retains ordered jobs, health-gated services, and audited rollback. It gains explicit provider/profile selection and chapter 6's worker policies. Rolling replacement reserves capacity for both generations. An exclusive-write volume requires stopping and detaching the old writer before activating the new one; the deployment records the resulting outage instead of claiming zero downtime. A failed migration does not roll back application data automatically.

Service health gates use application readiness, not only `execve`. Admission checks that the intended readiness probe and its route are supported. An unhealthy replacement is stopped, its credentials denied, and the previous digest is reactivated only with a fresh incarnation and credential binding. Desired-state records are reconciled with the provider snapshot after either process restarts.

## Compose migration

The first import/export subset covers digest-pinned images, argv commands, approved named environment, read-only files, retained single-writer volumes, supported health checks, and explicitly supported local-app networking. It excludes privileged mode, devices, host namespaces, build directives, mutable tags, arbitrary hooks, and unsupported secrets/extension fields.

Import/export first produces a deterministic mapping report. Unsupported fields make it fail without publishing a runnable result. A separately requested conversion can generate a candidate spec that lists each proposed loss or replacement, which must then pass ordinary admission; conversion never silently drops policy. Round-trip tests compare normalized behavior for the supported subset. Leaving Melt through Compose does not preserve native isolation or CCSD guarantees unless the destination profile actually implements them.

## Canonical destination

The provider contract belongs in `melt/docs/design/runtime.md` and the deploy schema in `melt/docs/design/deploy.md`. Their implementation features update those documents and `scripts/product-deps.toml` together. The owner's confirmed 23 October crate-link direction supersedes the older no-link direction; this chapter specifies the library client without reviving that old restriction.
