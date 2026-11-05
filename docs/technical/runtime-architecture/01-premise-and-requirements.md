# 1. Premise and requirements

## Premise

Agents make software cheap to write. They also change when software runs. Cloud software becomes pervasive background compute: agentic systems that start, stop, and loop on their own, all day. Superfield and Melt rely on that compute starting fast and stopping cleanly. They are designed to spend as little hardware, energy, and storage as the work needs.

Three rules follow.

1. A worker scaled to zero holds no worker process. Shared runtime, API, database and monitoring costs are accounted for separately.
2. A cold start is cheap enough to pay often.
3. Images and workspaces share their layers on disk.

The premise is recorded in `melt/docs/plan.md`.

## The owner's requirements, 23 October 2026

### Scope and ownership

1. fastenv is a general container runtime. It serves any case where one would use a container, not only AI agents.
2. fastenv is the one container launcher. `melt-runtime` stops launching containers itself. Its launcher moves into fastenv.
3. `melt-runtime` calls a provider of container services. fastenv is the default provider.
4. Docker and Compose are a second provider a user may choose.

### Docker's role

5. Docker exists for testing and debugging.
6. Docker is an on-ramp and an off-ramp, so users never feel locked into Superfield or Melt.
7. Production runs on the in-house runtime, because it fuses telemetry, credentials, and other infrastructure into the container itself.

### Isolation layout

8. A Firecracker VM gives org-level isolation. No contamination from other tenants.
9. The VM is an optional tier, keyed per org.
10. A melt container can run inside the VM. That container may run `melt-runtime`.
11. `melt-runtime` can rapidly start sub-containers, with hooks.
12. Sub-containers start through fastenv. Native nesting requires recursive containment and parent-owned lifetime per the confirmed owner requirement (23 October 2026; reconciled 27 October 2026), with independent non-escalation enforcement. Sibling services (peer containers started by the domain service) are explicitly distinct and never count as native nesting acceptance. Engineering mechanism feasibility is left to the bounded prototype without weakening RL-1 through RL-9 or payload I-5.

### Features

13. `melt-runtime` has the favorite and most useful features of Docker and Kubernetes.
14. `melt-runtime` has a scheduler. It listens to an application scheduler, such as a websocket to the app's database or a task scheduler.
15. The scheduler starts specialized containers on demand, on a schedule or on an event.
16. A background job does not need to stay alive forever. Once started, the container and program may stay running and answer later tasks instantly, because they are hot.
17. The first request pays a start penalty. fastenv's fast container start and Rust's fast program start keep it small.
18. The scheduler lives in `melt-runtime`.

### Premise

19. Superfield and Melt are tools for pervasive background compute run by agentic systems. They must rely on those systems to start, stop, and loop when needed.
20. They are designed to be efficient on hardware, energy, and storage.

## What "the most useful features of Docker and Kubernetes" means here

The list is chosen, not inherited. Each item earns its place by one of the twenty requirements. General container scope is a product direction; each provider advertises only the image users, network protocols, credential modes and enforcement mechanisms its tested profile supports. Unsupported fields are refused before side effects.

| Feature                                | Kept because | Chapter |
| -------------------------------------- | ------------ | ------- |
| Image by digest, verified              | 7, 20        | 4       |
| Start, stop, restart with backoff      | 13, 16       | 4, 6    |
| Health probe and rollout with rollback | 13           | 5       |
| Resource limits per container          | 20           | 4       |
| Brokered credentials (CCSD proxy)      | 7            | 7       |
| Logs and exec                          | 5, 13        | 4       |
| Scale from zero on demand              | 14, 15, 16   | 6       |
| One layer store per trust domain       | 20           | 4       |
| Network policy per container           | 8            | 4, 9    |

Left out on purpose: a cluster control plane, a new manifest language, service meshes, and operators. `melt/docs/decisions.md` (9 October 2026) records that Melt targets no cluster.

## Efficiency targets

These are proposed measurement targets, not implementation results. Cached-image launch means clone-to-entrypoint-exec only. The end-to-end worker budgets include queue detection, admission, credential activation, application readiness and task claim. Chapter 11 measures both, including failed attempts.

| Measure                                              | Target                                                |
| ---------------------------------------------------- | ----------------------------------------------------- |
| Cold start of a cached Rust image, `grant` tier, p50 | under 300 ms                                          |
| Same, p99                                            | under 1 s                                             |
| Worker processes after scale-to-zero cleanup         | zero                                                  |
| Copies of one layer in one trust domain              | one                                                   |
| Telemetry cost per running container                 | measure sampler, exporter, relay and monitor overhead |

## Acceptance boundary

The first native profile supports declared TCP endpoints and a restricted, explicit user mapping. It must not claim compatibility with every OCI image or arbitrary network protocol. A profile requiring untrusted storage confinement is unavailable without a proven storage bound. CCSD proxy-only claims require leases, binding and monitoring beyond today's key-operation implementation. Existing deployments stay on their current path until their actual image and useful-work case pass the native migration gate.

One organization per host remains the boundary before the VM lifecycle is proven. Efficiency is evaluated within the admitted security profile; faster execution under a weaker profile cannot establish a production latency claim. Energy savings remain a hypothesis until a documented power measurement supports them.
