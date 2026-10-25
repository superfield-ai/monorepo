# 9. Security and network authority

## Threat and tier boundary

The native `grant` profile confines untrusted application code within one organization's host or VM. The daemon, operator identity, kernel, namespace helper, admission store, and approved relay/monitor binaries are trusted. Compromise of the operator's host uid can compromise same-uid service state. Separate workload namespaces do not turn that uid into an independent trusted administrator. Cross-organization isolation needs the future VM profile.

The sandbox combines mount/PID/network/IPC/UTS/user namespaces, a read-only root, Landlock, cgroup limits, dropped capabilities, and `no_new_privs`. The I-5 seccomp policy denies namespace creation and the other named dangerous operations after setup. The runtime migration must preserve or strengthen the existing syscall policy, including architecture handling; moving a launcher cannot silently widen it. Defeat runs 5 and 5a remain necessary evidence, not an assumption established by this document.

Native core has no host-root mode. The host grant allows the fixed `fastenv-ns` binary to perform setup inside its own user namespace. It grants no host capabilities or general-purpose host hooks. The pending `trusted` profile is local confinement only and cannot satisfy a native isolation profile. Missing capabilities cause named refusals.

## Socket access and principal assignment

The base service socket and its containing directory are mode 0600 and 0700 under the invoking user's XDG runtime/state directories. The initial service supports clients mapped to that host uid. A different host uid is refused rather than asking the daemon to chown credentials or change uid. Supporting distinct host accounts requires explicit operator provisioning of separate endpoints and identity policy; it is not supplied by mounting a 0600 socket.

A host controller is enrolled through an operator-owned principal record. A sandbox caller is enrolled when its parent reserves the workload: the daemon records its immutable incarnation, host identity mapping, boot ID, pinned process identity, and daemon-owned cgroup. The cgroup delegation files are not exposed to the workload. `SO_PEERCRED` and a peer pidfd, where supported, establish connection identity; cgroup membership is verified against the enrollment. Unsupported kernels or unverifiable identities refuse the delegated profile. An arbitrary same-uid host process is not assumed to be an enrolled sandbox workload.

The proposed per-connection model treats an accepted connection as a capability for that principal. Passing or inheriting a connected descriptor delegates that same bounded authority; it never upgrades the recipient to a different principal. Grants are checked on every request against current policy, so revocation closes existing connections and denies future operations. Authority cannot be laundered by reopening a connection. Workload exec closes inherited controller descriptors. Whether to adopt this connection model or a job-token protocol remains the previously recorded owner decision. The token alternative must bind audience, incarnation, expiry and revocation and prove the same acceptance cases before use.

## Grants and enforcement

Only the operator or an explicitly delegated parent may create a grant. The daemon stores and verifies grant creation, attenuation, expiry, and revocation. A child grant has the intersection of its parent's authority and the requested subset, a no-later expiry, and a shared ancestry budget. A worker gets no launch or delegation grant by default.

A grant names principal, deployment scope, repositories/digests, mount and volume IDs, endpoint IDs, service operations, tier/profile, maximum resources, and expiry. No field carries an arbitrary host command or URL. Pre-start commands require an authorized image/command policy and run in the sandbox. Mutation admission reserves resources atomically; three refusals may close a connection, but rate and resource limits also apply across all connections for the principal.

`status`, `list`, `adopt`, `events`, `logs`, `diff`, and `du` use the same scope checks as mutations. A service name or known digest is not authority. Tenant/project attributes are derived from enrollment; caller-supplied reserved attributes are refused. Mount traversal pins approved objects. Health probes and collector exporters use approved endpoint records, never request-provided host URLs. Revocation prevents new mutations and starts, terminates disallowed relays, and applies the grant's recorded policy for running descendants. Cleanup and read-only reconciliation remain available to the controller/operator.

## Concrete network path for native grant

The first profile supports TCP endpoints. The workload network namespace has loopback only: no host interface, default route, TAP device, bridge, or host firewall change. A trusted relay launched during namespace setup listens on reserved loopback addresses/ports inside that namespace. A host-side connector reaches only an operator-registered endpoint. An inherited socketpair between the two relays carries framed byte streams with bounded buffers and connection counts; that descriptor is never inherited by application processes. Relay helpers drop setup capabilities before serving traffic and cannot execute caller commands.

This is a userspace transport for declared connections, not general routing. Endpoint configuration gives applications explicit URLs/addresses, such as the queue API's namespace-local TCP address. Unsupported transparent networking, UDP/QUIC, arbitrary DNS, or host networking is refused by profile. An application needing those facilities stays on its existing deployment path until a separately specified capability is proven. One relay pair may multiplex permitted destinations, but each connection binds a fixed admitted endpoint ID and policy generation; payload bytes cannot select a host destination.

| Path                    | Admission and transport                                                                                                |
| ----------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| Worker to queue API     | Explicit `queue-api` grant; local relay to the enrolled API endpoint; API authentication still required                |
| App to database         | Explicit database endpoint grant; relay preserves the application's protocol/TLS; secret access is separate            |
| Program to collector    | Explicit `collector` grant, never automatic; endpoint from operator config, not a caller URL                           |
| Host ingress to service | Operator-reserved nonprivileged bind address/port; host listener relays only to that incarnation's declared local port |
| Health check            | Bounded service-owned probe through the same admitted relay into the declared service port                             |
| Credential proxy        | Registered Unix proxy mount plus CCSD authorization; no broad network access added                                     |

When a destination is another container, the daemon resolves the endpoint to a healthy admitted incarnation and forwards through its inbound relay. A stopped/replaced endpoint has a generation change; connections to the old incarnation close, and new connections resolve the new generation. There is no raw forwarding to the host loopback namespace. External endpoint DNS is resolved by the trusted connector against policy: addresses and ports are checked on every connection, prohibited address classes are rejected unless explicitly authorized, and redirects do not authorize a new destination.

Relays and buffers are counted in workload/parent budgets. Socketpair loss closes connections. After service failure, relays stop accepting new connections until reauthorized; existing sessions have a bounded authorization lifetime and close on expiry. Recovery recreates relays using persisted endpoint reservations and current policy. No change to a grant can be hidden by keeping an old socket open indefinitely.

This mechanism is new work with a prototype and defeat tests required before native networking is advertised. It must demonstrate loopback setup under the host grant without widening RL-3/RL-4 or adding host privilege. If that cannot be done on a supported host, the capability refuses and the migration gate stays closed. The egress default is empty. Collector egress is never automatic (owner decision of 25 October 2026, chapter 8). A telemetry-enabled deployment must explicitly request and receive the collector grant.

## Required adversarial evidence

Tests attempt a host exit hook, symlink-swapped mount, stolen session handle, transferred controller connection, stale incarnation, cgroup/PID reuse, caller-chosen telemetry destination, and cache-based authorization bypass. Tests also exhaust aggregate resources and exercise endpoint revocation with an existing connection. A denial needs an attributable record, without logging credential contents. Chapter 11 lists the proof obligations and which tier can supply evidence.
