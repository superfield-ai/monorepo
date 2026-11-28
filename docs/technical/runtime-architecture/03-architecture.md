# 3. Architecture

## Three layers and their authority

| Layer                          | Owns                                                                                                                      | Calls                                                                   |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- |
| fastenv service                | Authorization, image admission, unpacked layers, process lifecycle, resource reservations, network relays, durable events | The node registry; the host's permitted namespace and cgroup mechanisms |
| `melt-runtime`                 | Deployment intent, health policy, rollout and rollback, worker scheduling, credential orchestration                       | `fastenv::Backend`, anomaly, and the CCSD client                        |
| Applications and `melt deploy` | Application configuration, task effects, deployment requests                                                              | Melt APIs; workers claim through the application queue API              |

ctl is a peer of `melt-runtime`: flowd owns CI intent and credentials and uses the same fastenv service contract. Melt links fastenv's library under the owner's confirmed 23 October direction; the library's `Native` backend is a protocol client. The optional `Docker` backend is implemented in that library, outside the fastenv service. Applications do not select a different provider midway through a deployment.

fastenv owns observed container state. Melt owns desired deployments. CCSD owns credential authorization. Their records refer to the same immutable workload and incarnation IDs; none substitutes its own observation for another component's acknowledged state. A successful start does not mean healthy, a missing process does not establish a successful exit, and an exit notification does not establish provider credential revocation.

## Trust domains, sibling services, and recursive nesting

One trust domain holds one organization. Before a Firecracker lifecycle exists, one host is one organization. Namespaces isolate workloads within that domain; they do not establish a VM boundary between organizations. A deployment requiring multiple organizations on one host is refused until the VM profile is implemented and proven.

The domain service can start peer workloads beside an existing container as sibling services. This topology provides peer execution within a trust domain:

```text
organization domain: host now, one Firecracker VM later
  fastenv service: state, grants, layers, process supervision
    <- authenticated Melt controller connection
    <- authenticated flowd connection
    -> Melt application container
    -> worker containers
    -> CI job containers
```

In sibling service execution, a container with an attenuated grant asks the domain's service to start a peer container beside itself. The service owns the peer record. Sibling services are explicitly distinct from native nesting and never count as native nesting acceptance.

Native nesting requires real hierarchical containment (confirmed owner requirement of 23 October 2026, FastEnv PRD): a child's PID namespace is a descendant of the enclosing PID namespace, aggregate accounting follows the enclosing cgroup envelope, lifetime is parent-owned, and non-escalation is independently enforced across kernel confinement and scoped brokers. Bounded prototypes evaluate launch broker versus domain launcher mechanisms without weakening RL-1 through RL-9 or payload I-5. Sibling placement with parent labels cannot satisfy native nesting.

A future org VM runs its own service and authority records. Host-side VM placement, boot, shutdown, and resource limits belong to the optional `fastenv-ext-vm` lifecycle. No host socket or cross-org volume is passed through that boundary. The present design does not claim that lifecycle exists.

## Tiers and supported images

| Tier/provider    | Status in this design                                  | Admission rule                                                                                             |
| ---------------- | ------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------- |
| Native `grant`   | Production target; applicable isolation proof required | Host grant and delegated controllers available; every requested capability supported                       |
| Native `trusted` | Rejected by owner decision of 25 October 2026 (prd.md) | Not permitted and never implemented. A host without the grant gets a named refusal; use the docker backend |
| Docker           | Optional test, debug, and migration provider           | Explicit provider selection and capability profile from chapter 5                                          |

There is no root tier in the native core. The service and its helpers obey FastEnv's RL-1 through RL-9. In particular the core never runs as host root or installs bridges, routes, or firewall rules. Existing Melt root-mode code is not moved into core as an active fallback. Any future privileged extension needs a separate design and approval under the existing `fastenv-ext-*` rule.

The baseline grant implementation maps only the invoking host identity, without subordinate UID ranges or setuid helpers. An image is eligible only if its configured runtime user and filesystem ownership work with that mapping. `create` resolves and records image UID/GID, host UID/GID, and the mapping before launch. The application runs as a non-zero image user with capabilities dropped. Images needing initial root, multiple mapped users, ownership changes unavailable to the caller, or privileged ports are refused by field. As built, the version 1 server does not yet apply these image conditions or record the mapping at `create`: a spec names the non-zero image identity, and the server maps it to its own host identity (`crates/fastenv/docs/service-seam.md`, "An image identity"). An image can become eligible through a separately reviewed image configuration; the service never silently rewrites its user or grants capabilities.

This narrows initial compatibility, not the intended general-container product scope. In particular today's Postgres test image requires startup behavior that must be addressed before `testpg` migrates. Its current working launcher stays available until a supported image/profile passes the migration tests. The rejected `trusted` proposal would not have solved an image-compatibility gap, and no tier is silently weakened.

## Loose libraries, explicit trusted components

fastenv, anomaly, and CCSD keep independent APIs. Melt composes them into a start transaction: admit, reserve, prepare credentials, prepare process, bind, activate, check readiness, record deployment. Each step has compensation and recovery rules in chapters 4 and 7. The composition cannot make several independent durable stores atomic.

The daemon, namespace launcher, network relay, image unpacker, and privileged log monitor are trusted components. Mounting a credential file or allowing `exec` into its container gives the runtime authority over that credential. Chapter 7 therefore states secret exposure by delivery mode instead of claiming the launcher is outside every secret boundary.

## Service lifetime

An explicit user invocation starts `fastenv serve` under the invoking user's XDG directories. It acquires an exclusive process-owned lock on its state root before accepting connections. A second daemon on that root refuses. The socket is published only after recovery and authorization state are ready. A configured user supervisor may restart the daemon; requiring an administrator-installed service is outside the base contract.

Melt and flowd reconnect to that configured service; they do not spawn competing services on transient connection failures. Daemon death can leave application processes running. Recovery verifies boot ID, process start time, cgroup membership, and pidfds before adoption. The daemon reports `Unavailable` while reconciliation is incomplete, and `Unknown` for outcomes it cannot establish. Chapter 4 defines durable recovery; clients must not convert either state to success.

Timed jobs additionally require one watchdog process per domain, independent of the request-serving process and charged to control-plane reserves. It receives only admitted deadline/cgroup records, pins process identity, and can terminate timed jobs if the serving process dies or misses renewal. It accepts no arbitrary commands and is not a per-container shim. Loss of the watchdog closes timed-job admission; recovery checks every previously admitted deadline. Long-lived services may survive daemon death for adoption, while job policy can require termination. Simultaneous loss of all host supervision is an explicit availability failure, not evidence that a deadline was met. The release profile must demonstrate the stated supervision-failure behavior before advertising deadline enforcement.
