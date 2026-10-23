# 3. Architecture

## Three layers

Each layer is a client of the one below it. No layer reaches past the one below it.

| Layer                  | Owner         | Job                                                                                                                                                                                                                                                                |
| ---------------------- | ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| fastenv service        | fastenv       | One per trust domain. Pulls and verifies images by digest, keeps the one layer store, launches containers, enforces limits, reports state. Reached over a unix socket.                                                                                             |
| `melt-runtime`         | melt          | An import of the libraries, fused. It links `fastenv` and calls `fastenv::Backend`: `Native` speaks the seam, and the optional `Docker` backend drives the Docker CLI and API. Above both: the fused contract, deploys, health gates, rollback, and the scheduler. |
| `melt deploy` and apps | melt, the app | A deploy spec names the provider once. Workers run `melt-worker` inside a container and never know which provider started them.                                                                                                                                    |

ctl is a client at the second layer too, beside `melt-runtime`. Chapter 10 covers it.

```
+------------------------------------------------------------------+
| trust domain: one org (a host today, a Firecracker VM later)      |
|                                                                   |
|  +-------------------+     socket     +------------------------+  |
|  | melt container    | -------------> | fastenv service        |  |
|  |  melt-runtime     |                |  layer store           |  |
|  |  scheduler        |                |  launcher (tiers)      |  |
|  +-------------------+                |  limits, events, logs  |  |
|                                       +-----------+------------+  |
|  +-------------------+                            |               |
|  | ctl: flowd        | -------------> starts siblings             |
|  +-------------------+                            v               |
|                           +----------+ +----------+ +----------+  |
|                           | worker A | | worker B | | CI job   |  |
|                           +----------+ +----------+ +----------+  |
+------------------------------------------------------------------+
```

## Containers are siblings, never nested

A `melt-runtime` process never starts a container itself. It sends a request to the fastenv service of its trust domain over a socket mounted into its container. The service starts the worker as a sibling of the melt container, in the same domain.

- On a bare host, the domain is the host. The host service starts every container.
- Inside a Firecracker VM, the domain is the VM. The VM runs its own fastenv service. The melt container inside the VM talks to that one.

This gives the layout the owner described, a melt container that starts sub-containers fast, without any process creating namespaces inside a job. fastenv's claim I-5 stays true. Nothing waits on defeat run 5. The owner's entry of 23 October 2026 in `melt/docs/decisions.md` records this as owner confirmation pending.

## Trust domains and tenants

One trust domain holds one org. Until the Firecracker tier exists, one host is one org. A host with the grant tier isolates workloads of one org from each other. It does not isolate two orgs, because they share a kernel. Multi-tenant hosting without the VM tier is refused by name in the deploy spec check.

When the Firecracker tier lands, the VM is keyed per org. fastenv's migration note keyed it per (tenant, repository). That key is widened to the tenant for this tier. Platform's documents say "project VM" and change to "org VM".

## The tiers of the fastenv service

| Tier      | Mechanism                                                                                                                                    | Who may use it                                                                                      |
| --------- | -------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| `grant`   | `fastenv-ns` with the host grant: user, mount, PID, UTS, IPC, network, and cgroup namespaces, overlay root, seccomp, Landlock, cgroup limits | any workload in the domain                                                                          |
| `trusted` | melt's unprivileged tier moved as is: Landlock, seccomp, delegated cgroup, path supervisor, no namespaces                                    | only workloads of the invoking user, on a domain the operator declared single-tenant, or a test run |
| `root`    | the grant tier's steps with real root, which also allows a private bridge network                                                            | an operator who runs the service as root                                                            |

`trusted` answers the question of what happens on a host without the grant. A developer's laptop and CI run. A multi-tenant host refuses. Every service record names the tier that ran it, as fastenv's run records do today.

The owner must confirm this tier. It is the one place fastenv's 19 October decision (OD-5) is widened, and fastenv's own document says Landlock, seccomp, and a cgroup are never an isolation tier on their own. The `trusted` tier agrees. It is not isolation. It is for your own code on your own machine.

Docker is not a tier of the service. It never runs inside the fastenv service. It is an optional backend of the fastenv library, off by default, in chapter 5.

## Coupling: fused above, loose below

`melt-runtime` is an import of Superfield's libraries, fused. It links `fastenv` for the backend and its types, `anomaly` for conventions, scrub, and export, and `ccsd-protocol` for leases. One call on `melt-runtime` does the whole fused start: pull, lease, mount, trace, start, bind, record. The coupling is tight on purpose, and `scripts/product-deps.toml` lists each link.

The libraries stay loose. fastenv works alone from its socket in any language. anomaly links no sibling. CCSD's core has no network listener. Optional parts are cargo features, off by default: fastenv's Docker backend, and later its Firecracker tier. ctl speaks fastenv's socket today and may link the library later.

## What each client keeps

| Client         | Keeps                                                                               | Gives up                                                                           |
| -------------- | ----------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| `melt-runtime` | deploys, health gates, rollback, service records, the scheduler, the fused contract | its launcher, image store, layer unpack, and cgroup sampler, which move to fastenv |
| ctl            | the backend selection seam, flowd's secret custody, the node registry               | the `--privileged` path for nested containers                                      |
| fastenv        | workspace forks, `diff`, `du`, the host grant                                       | the rule that it serves only agent CLI images                                      |

## Why not the alternatives

- **Two launchers.** One hard part built twice. The owner ruled it out.
- **Nesting with the grant inside a container.** fastenv's I-5 forbids it, and relaxing I-5 would reopen the overlayfs-in-user-namespace surface for every job.
- **Docker inside fastenv as a tier.** It would put a root daemon back under the one runtime that exists to remove it.
- **Requiring Firecracker.** There is no VM lifecycle today, and a VM per org does not help a developer's laptop.
