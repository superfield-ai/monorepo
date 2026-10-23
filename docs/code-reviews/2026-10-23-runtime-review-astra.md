# Adversarial review: Superfield runtime architecture

Date: 2026-10-23. Review target: `container-runtime-unify-docs`, commit `d8b201ed24ae4abe4c4e8f3b077342fab9fd6137`.

Scope: all twelve chapters and the README under [runtime-architecture](../technical/runtime-architecture/README.md), checked against the relevant FastEnv, Melt, CCSD, and ctl contracts and selected implementation paths. This is a design review. Failure scenarios below are reasoned counterexamples, not claims of reproduced exploits. No runtime tests or defeat runs were executed.

## Verdict

Keep the direction of one launcher, explicit providers, and queue-driven workers. Do not treat this draft as an implementation-ready production contract. It moves a launcher into a shared authority service while specifying mostly the successful request path. The missing parts are authorization across that service, durable lifecycle ownership, credential activation and revocation, and the actual network paths an application needs.

There are fourteen findings: one Critical, ten High, and three Medium. Critical means the proposed interface directly exposes authority outside the advertised sandbox; High means a credible path to broken isolation, lost authority tracking, repeated work, or an unusable core workflow; Medium means misleading guarantees, acceptance evidence, or implementation instructions. These severities apply to the proposed design, not to a deployed implementation.

The five owner decisions already listed in the README remain pending. This review does not treat them as approved or count their mere existence as a new defect.

## R1 — Critical: caller-supplied exit hooks execute outside the sandbox

**Evidence:** [chapter 4](../technical/runtime-architecture/04-fastenv-service.md), lines 14 and 88–90, permits arbitrary `post_exit` commands on the host as the caller's uid. [Chapter 9](../technical/runtime-architecture/09-security.md), lines 31–35, scopes digests, mounts, egress, limits, tiers, and container counts, but specifies no separate hook authority. [Chapter 10](../technical/runtime-architecture/10-ctl.md), line 10, deliberately gives a CI job access to this interface.

**Failure:** a job authorized to start one approved image supplies a post-exit command that writes an undeclared host file or reads a host credential. That command runs outside the container's mount, network, and Landlock restrictions. Running it as the caller's uid does not preserve confinement: the same uid can have much more authority on the host than inside the job. On the ordinary rootless path, that is precisely the difference the sandbox is intended to enforce. How a non-root daemon would switch to other callers' host uids is also unspecified.

**Required change:** remove arbitrary host commands from the delegated API. Use declarative cleanup owned by the service, or operator-installed hooks whose immutable identity and bounded arguments are authorized separately. If hooks need execution, specify their filesystem, network, credential, time, and resource boundaries. Include hooks in grant attenuation.

**Acceptance:** give a job permission to start one image; attach an exit hook that attempts to write a harmless marker outside its granted paths. The request must be refused before launch or the write must be denied. Repeat after caller disconnect and service restart.

## R2 — High: lifecycle idempotency has no durable operation or incarnation model

**Evidence:** [chapter 4](../technical/runtime-architecture/04-fastenv-service.md), lines 20–38, calls every operation idempotent on its name. [Chapter 5](../technical/runtime-architecture/05-providers.md), lines 8–19, addresses services by name and adds `adopt`, which has no corresponding wire operation in chapter 4. [Chapter 6](../technical/runtime-architecture/06-scheduler.md), line 44, adopts replicas by name.

**Failure:** `start` succeeds but the reply is lost. A retry after an intervening exit or restart cannot distinguish the original start from a request for a new incarnation. Repeated `signal` and side-effecting `exec` cannot be made idempotent merely by naming a service. Conversely, an immutable `create` body prevents reuse of a replica name after its digest, trace context, or credential lease changes. There is no replace/delete operation to resolve that conflict. Two callers also need a defined namespace for identical service names.

**Required change:** specify caller-scoped service IDs, deployment generations, container incarnations, request IDs, and durable deduplication with an explicit retention period. Define legal state transitions and concurrent-command ordering. Commands with an uncertain result must remain queryable as uncertain; they cannot silently run again. Define adopt/list scope and the wire protocol, including version negotiation.

**Acceptance:** drop each mutation's reply after execution, reconnect, and retry across daemon crashes. A side-effecting `exec` must not repeat. An old `stop` must never stop a replacement incarnation. Redeploy a changed digest under the same logical service name without an ambiguous create refusal.

## R3 — High: daemon death breaks both event delivery and credential revocation

**Evidence:** [chapter 4](../technical/runtime-architecture/04-fastenv-service.md), lines 31–36, supplies live events; [chapter 7](../technical/runtime-architecture/07-credentials-ccsd.md), lines 13–17, binds on `started` and revokes on `exited`. [Chapter 6](../technical/runtime-architecture/06-scheduler.md), line 44, describes the Melt process restarting, but not the fastenv service failing. Existing [Melt restart recovery](../../melt/docs/design/runtime.md), lines 159–187, explicitly preserves process identity and permits `Exit::Unobserved` after adoption.

**Failure:** the caller disconnects while a container exits. The exit notification is lost, so its session is never revoked by the specified flow. A long-lived service has no concrete finite lease bound beyond “its deploy.” If fastenv dies after creating a process but before persisting its identity, the service can leave an untracked workload. If it dies before delivering an exit status, clients cannot safely infer success or failure from the absence of a process.

**Required change:** assign durable ownership of desired state, observed process state, lifecycle events, and credential cleanup. Carry forward Melt's boot ID, start-time, pidfd, and exclusive-owner rules. Add event sequence numbers, replay cursors, bounded retention with explicit gaps, and reconciliation after gaps. Bound leases independently of an exit event; distinguish local denial from confirmed provider revocation. Define the service's own startup and supervision path.

**Acceptance:** kill both daemon and caller at every create/start/bind/exit boundary. After recovery, account for every process, mount, lease, and event. Preserve an unknown exit result when it cannot be recovered. Replaying events must not repeat hooks or revive authority.

## R4 — High: network policy is named, but the connectivity required to run Melt is missing

**Evidence:** [chapter 4](../technical/runtime-architecture/04-fastenv-service.md), lines 55 and 86, defines symbolic egress; [chapter 7](../technical/runtime-architecture/07-credentials-ccsd.md), line 16, keeps workers at loopback plus collector; [chapter 6](../technical/runtime-architecture/06-scheduler.md), line 31, requires workers to claim through the queue API. [Chapter 8](../technical/runtime-architecture/08-telemetry-anomaly.md), lines 25–27, accepts an OTLP endpoint from the caller. Existing [runtime limitations](../../melt/docs/design/runtime.md), line 301, say rootless private networking is not implemented and rootless services use the host network.

**Failure:** a worker boots but cannot reach the API it must use to claim or heartbeat a task. An app cannot reach its sibling database, and ingress and external health probes have no specified route. A symbolic name does not supply a network device, transport, DNS, or enforcement mechanism. Moving today's launcher cannot supply these missing paths. Separately, accepting an arbitrary telemetry endpoint can make the host service send traffic to a destination the workload's grant would forbid.

**Required change:** specify a rootless data path for workload-to-API, workload-to-database, collector, health, and inbound service traffic. State who resolves names, binds ports, authorizes each connection, and handles DNS/address changes. Map `collector` to an operator-controlled endpoint; validate caller telemetry fields against that mapping. Add network implementation work and its dependencies to the roadmap.

**Acceptance:** run a worker, API, database, and collector in separate grant-tier containers. Complete and heartbeat a task, serve an inbound request, and run health checks. Deny all undeclared destinations, including a caller-supplied OTLP URL and a changed DNS address.

## R5 — High: the identity contract does not join socket callers, image users, and host authority

**Evidence:** [chapter 4](../technical/runtime-architecture/04-fastenv-service.md), lines 13 and 29, specifies a mode-0600 socket and returns “the uid.” [Chapter 5](../technical/runtime-architecture/05-providers.md), line 62, preserves the image user; [chapter 9](../technical/runtime-architecture/09-security.md), lines 9 and 31–34, requires a non-zero uid and identifies callers through uid and cgroup. [Chapter 7](../technical/runtime-architecture/07-credentials-ccsd.md), lines 14–15, uses that identity to chown files and bind sessions.

**Failure:** a mode-0600 socket owned by the daemon is inaccessible to a distinct host uid, even when mounted into its container. Sharing the daemon uid solves access but cannot itself distinguish services or protect secret files between them. The document never distinguishes image uid from host uid or explains their mapping. It also leaves images requiring an initial uid 0 ambiguous: the existing Postgres test image is explicitly documented as needing that startup behavior in [Melt decisions](../../melt/docs/decisions.md), “2026-10-12: testpg and testmail.” Namespace root and host root need separate rules.

Connection identity also needs a delegation policy: `SO_PEERCRED` reports credentials captured when the socket was connected, and Unix sockets can transfer descriptors. That is not automatically the identity of every later process using an already-open connection. See the [Linux Unix socket manual](https://man7.org/linux/man-pages/man7/unix.7.html).

**Required change:** define image/host UID and GID mappings, socket access, stable workload identity, and cgroup identity across restart. Authenticate grant creation and modification. Decide whether a connection is a transferable capability, and enforce that decision. Scope `events`, `logs`, `adopt`, volumes, and telemetry attribution to the authenticated principal as well as lifecycle mutations.

**Acceptance:** run two workloads with the same image uid and different grants. Exchange handles, inherited connections, names, and file paths. Neither may access the other's resources. Exercise distinct host uids, namespace root, and PID/cgroup reuse explicitly.

## R6 — High: CCSD binding happens after untrusted code starts

**Evidence:** [chapter 7](../technical/runtime-architecture/07-credentials-ccsd.md), lines 13–17, issues a session and mounts files before launch, then forwards `started` to CCSD to bind the session. [Chapter 4](../technical/runtime-architecture/04-fastenv-service.md), line 30, acknowledges start only after `execve`.

**Failure:** the program reaches the proxy before binding completes. If the session is usable, it has a window without the intended workload binding. If it is unusable, ordinary credential-dependent startup can fail nondeterministically. File credentials are already readable before the proxy binding exists. Killing the caller between launch and binding leaves both session disposition and workload disposition unspecified. A caller-forwarded record is also described as an attestation without defining the signing key, verifier, freshness, or replay rules.

**Required change:** introduce an explicit prepared-but-inactive session and an activation barrier before the entrypoint can use credentials. Bind an immutable container incarnation to verified launcher evidence, then release execution; or define a bounded fail-closed startup handshake inside the workload. Specify rollback for every partial step. Explain which components are trusted with credential bytes: a service that mounts credential files and can execute commands in their container has authority over those bytes even if it never proactively fetches them.

**Acceptance:** delay or drop the binding message while the entrypoint immediately requests credentials. No unauthorized request may succeed, and normal startup must converge or fail explicitly. Kill the caller between every step and replay an old start record against a replacement container.

## R7 — High: claim tokens do not guarantee that a task's effects happen once

**Evidence:** [chapter 6](../technical/runtime-architecture/06-scheduler.md), line 38, and [chapter 9](../technical/runtime-architecture/09-security.md), line 41, claim protection against double execution. [Chapter 11](../technical/runtime-architecture/11-testing.md), line 28, expects a task to complete once. Existing [worker processing](../../melt/crates/melt-worker/src/worker.rs), lines 280–341, calls the handler before completion is recorded; claim loss drops its result. [Queue sweep](../../melt/crates/melt-queue/src/lib.rs), lines 518–548, makes expired work eligible again.

**Failure:** a worker performs an external effect, then loses connectivity before recording completion. Its lease expires and another worker repeats the task. The original handler can also continue after the heartbeat thread detects claim loss; the shown handler call has no cancellation argument. A token protects transitions in the queue row. It cannot undo a payment, message, or remote write already performed by a handler.

**Required change:** document at-least-once execution and require application idempotency keys or transactional effects where needed. For resources that support it, propagate a monotonic fencing generation and have the resource reject stale writers. Specify cancellation behavior and its limits. Keep queue-state safety separate from external-effect safety.

**Acceptance:** perform a durable test effect, lose completion acknowledgment, expire the claim, and retry. Demonstrate deduplication at the effect destination. In a separate case, pause an old worker beyond lease expiry and resume it after its successor starts; stale effects must be rejected where fencing is promised.

## R8 — High: the scheduler has no capacity ownership or reliable idle protocol

**Evidence:** [chapter 6](../technical/runtime-architecture/06-scheduler.md), lines 30–44, reads pending work, starts replicas below `max`, and stops idle replicas. It supplies neither the replica-to-task activity signal nor an exclusive scheduler rule. Its line 48 says workers do not poll, while [the actual worker](../../melt/crates/melt-worker/src/worker.rs), lines 212–255, polls the claim API. `melt_queue::listen` is documented for the API server in [queue code](../../melt/crates/melt-queue/src/lib.rs), lines 229–233.

**Failure:** two deploy processes each observe capacity and each start replicas up to `max`. A slow start receives repeated scale-up decisions because “starting” capacity is not defined. Queue depth can be zero while all tasks are claimed and still running, so it cannot establish replica idleness. A newly enqueued task can race a scale-down decision. Graceful drain bounds the damage but does not make the activity observation correct. When notifications are lost, the sample `idle_after: 120s` permits a 30-second fallback delay, much longer than the advertised start budget.

**Required change:** define one fenced scheduler owner per deployment, or atomic capacity reservations in the shared service. Include pending starts in capacity. Give workers an authenticated identity, active-claim count, and drain handshake that stops new claims before idle termination. Separate queue recovery polling from idle timeout and define notification delivery through the worker API. Update the zero-poll claim or implement it.

**Acceptance:** run overlapping schedulers, slow down start, lose notifications, and enqueue during drain. Capacity must remain bounded; active work must be accounted for; wake-up latency must have an independent bound. Measure current idle API traffic as the baseline.

## R9 — High: direct registry reads bypass the access contract the design says it preserves

**Evidence:** [chapter 4](../technical/runtime-architecture/04-fastenv-service.md), lines 28, 40, and 94, pulls by digest, accepts cached images, and reads registry blob paths directly. [Chapter 10](../technical/runtime-architecture/10-ctl.md), line 16, says repository access rules remain authoritative. Those rules explicitly require repository-and-digest reachability in [ctl's access implementation](../../ctl/crates/oci/src/access.rs), lines 1–5 and 85–99. The proposed provider `pull` takes only a digest.

**Failure:** a locally present digest is loaded by path without applying the repository reachability decision that the HTTP serving path applies. A digest proves content identity; it does not identify which repository authorization permitted its use. A caller's digest allowlist could become the replacement authority, but the draft never defines that relationship, its issuer, or revocation. This is an authorization-contract gap, not evidence that ctl's current registry already leaks data between tenants.

**Required change:** use the registry's authorization logic for both local and HTTP reads. Carry repository identity and caller scope, or explicitly define signed/validated digest grants as the replacement policy. Recheck authority when using cached content; possession of bytes must not silently confer permission. Separately define immutable unpacked-layer verification and pinning against concurrent GC, since the long-lived cache contains expanded files rather than only the hashed blobs.

**Acceptance:** place a digest in the registry that is not reachable through the caller's permitted repository. Local reads, HTTP pulls, and warm-cache launches must agree on denial. Revoke the grant and retry from cache. Race a launch against GC and tamper with an unpacked layer.

## R10 — High: secret delivery and leak detection contradict the promised secrecy mode

**Evidence:** [chapter 7](../technical/runtime-architecture/07-credentials-ccsd.md), lines 13–16 and 30, combines credential files with “No plaintext enters the container” and invokes P10. [Chapter 8](../technical/runtime-architecture/08-telemetry-anomaly.md), line 28, feeds CCSD the scrubbed log stream. [CCSD's PRD](../../ccsd/docs/prd.md), P10 and the Monitoring workflow, requires opaque handles in agent sandboxes and monitoring of registered plaintext sources.

**Failure:** a program reading a derivative credential file has plaintext, even when the mount is read-only. That may be allowed for an ordinary application, but it does not meet the agent secrecy contract. A leaking program can also print a recognizable key which anomaly removes before CCSD sees it. Display redaction succeeds while the intended incident and attributable revocation never occur.

**Required change:** make proxy-only agent mode and explicit file-delivery mode different capabilities with different claims. Record unsupported clients and delivery fallbacks. Perform privileged leak detection before public scrubbing, or emit a durable attributable detection record during scrubbing. Define cursor ownership, retention, chunk-boundary handling, and behavior when monitoring is unavailable. Do not expose raw logs to ordinary readers to solve this.

**Acceptance:** reject raw-secret delivery in P10 mode. Print an attributable fixture across log chunks; public readers must receive redacted output and CCSD must still persist the incident and deny the relevant session. Restart the monitor between detection and acknowledgment.

## R11 — High: limits do not bound the shared service or persistent storage

**Evidence:** [chapter 4](../technical/runtime-architecture/04-fastenv-service.md), lines 12, 28–38, and 54–61, promises per-container limits, pulls, streams, GC, and named volumes. [Chapter 9](../technical/runtime-architecture/09-security.md), line 32, bounds concurrent containers but not accumulated control-plane resources. The existing [FastEnv seam](../../crates/fastenv/docs/service-seam.md), “Limits,” explicitly acknowledges disk polling overshoot.

**Failure:** an authorized caller exhausts the host through image expansion, retained stopped services, volume writes, logs, event readers, oversized JSON requests, or prepared containers without starting enough processes to exceed its concurrency limit. One layer copy does not bound total layers. Every other client shares the affected service and disk. Volume ownership, deletion, exclusive attachment, and behavior during overlapping rollout replicas are undefined; a name such as `data` is insufficient for safe stateful deployment.

**Required change:** define aggregate reservations per caller/domain, shared-service headroom, image expansion bounds, request/stream limits, log retention, volume quotas and ownership, and bounded reclamation. Distinguish throttling, allocation refusal, and whole-container termination. Cgroup CPU bandwidth limits throttle; the PID controller refuses excess process creation rather than automatically killing the workload. Memory OOM grouping also needs an explicit policy. See [Linux cgroup v2 documentation](https://docs.kernel.org/admin-guide/cgroup-v2.html).

**Acceptance:** exhaust each resource through one authorized caller while another completes a small task. Exercise full disk during event persistence and cleanup, concurrent volume attachment, and each distinct limit action. The control plane must remain able to deny, inspect, and stop workloads.

## R12 — Medium: Docker parity and the conformance suite disagree

**Evidence:** [chapter 5](../technical/runtime-architecture/05-providers.md), lines 51–65, promises a shared fused contract and a collector network. [Chapter 8](../technical/runtime-architecture/08-telemetry-anomaly.md), line 38, says Docker emits Melt spans only, while [chapter 11](../technical/runtime-architecture/11-testing.md), line 10, requires the fastenv start span. The refusal list omits disk and wall-clock limits even though the Docker mapping lists only memory, pids, and CPUs. The limit-kill scenario also assumes that exceeding `pids` kills a container.

**Failure:** an ordinary Docker bridge containing the collector permits more than collector-only egress unless additional controls are installed; it allows traffic among attached containers and external masqueraded traffic by default. See [Docker's bridge documentation](https://docs.docker.com/engine/network/drivers/bridge/). A suite checking only that the collector is reachable can pass a weaker policy. A refusal-as-success rule can also make a provider green without proving the workload profile that users need.

**Required change:** publish a capability matrix per provider and tier with mandatory profiles for specific use cases. Define every refusal, network restriction, limit action, and emitted signal. Require both positive behavior and negative policy assertions. Compose export/import needs an explicit supported subset and deterministic treatment of unsupported fields, rather than a general promise of reproduction.

**Acceptance:** attempt forbidden egress and peer access as well as allowed collector access. Test every declared limit and span on both providers. Report profile coverage separately from correct refusals. Round-trip a supported Compose fixture and explicitly reject an unsupported one.

## R13 — Medium: the bench measures process launch, not the cold start the product promises

**Evidence:** [chapter 1](../technical/runtime-architecture/01-premise-and-requirements.md), lines 70–80, sets cached-image latency targets. [Chapter 8](../technical/runtime-architecture/08-telemetry-anomaly.md), line 15, places `fastenv.start.duration` around `clone` and `execve`. [Chapter 6](../technical/runtime-architecture/06-scheduler.md), lines 34 and 48, uses that duration as the worker start budget and first-task penalty. [Chapter 11](../technical/runtime-architecture/11-testing.md), lines 48–54, measures 100 starts and disk sharing.

**Failure:** launch time stays below 300 ms while queue detection, credential acquisition, pre-start work, application initialization, readiness, and the first claim add seconds. A cached-image benchmark can be useful, but it cannot substantiate the broader response-time claim. Seven file reads also do not account for exporter buffering, serialization, threads, database connections, or the existing worker poll loop. No energy measurement supports the energy-efficiency premise.

**Required change:** retain launcher timing as one component. Add enqueue-to-first-useful-work and create-to-ready distributions with separate warm-layer, cold-cache, cold-program, and unavailable-dependency cases. Measure steady idle CPU, memory, requests, and collector overhead. Use enough samples and load conditions to make tail estimates useful; label unmeasured energy claims as hypotheses.

**Acceptance:** delay readiness and credential acquisition while keeping `execve` fast. The end-to-end budget must fail. Run concurrent starts and collector failure cases; report omitted and dropped timing samples explicitly.

## R14 — Medium: canonical contradictions and evidence gaps are hidden inside the migration plan

**Evidence:** [chapter 3](../technical/runtime-architecture/03-architecture.md), line 55, introduces a root service. FastEnv's RL-1 requires every FastEnv process to have a non-zero effective uid; chapter 9 promises no root daemon. The draft marks `trusted` as pending, but not this root-service conflict. [Chapter 2](../technical/runtime-architecture/02-what-exists-today.md), line 34, and chapter 7, line 9, understate CCSD as Ping-only. [CCSD protocol code](../../ccsd/crates/protocol/src/lib.rs), lines 23–33, already defines `KeyCreate`, `KeyInspect`, and `KeySign`, with backing implementation in [core key operations](../../ccsd/crates/core/src/keys.rs). These implemented key operations do not imply that workload leases or execution proxies exist.

**Clarification after owner feedback:** the crate-link objection is withdrawn. The owner's confirmed 23 October direction supersedes the 9 October decision that Melt links no FastEnv code. The original review's quotation was present in the reviewed snapshot, but it must not be treated as a continuing architectural objection against that confirmed direction. R14 retains the root-tier contradiction, the inaccurate CCSD status in chapters 2 and 7, and the assurance gaps below.

**Failure:** implementers following the root-tier proposal and the rootless invariant can produce incompatible privilege models. An understated CCSD baseline can also cause planning to duplicate key operations that already exist. “Move the launcher and tests” can preserve behavior that conflicts with the grant-tier contract. Passing the trusted/Docker CI suite does not prove grant-tier security or the proposed network/identity mechanisms. Advisory host evidence is correctly labeled in chapter 11, but the roadmap does not make the corresponding assurance prerequisites explicit before switching consumers to the new default.

**Required change:** reconcile root-tier packaging with RL-1 and the no-root-daemon claim in the owning documents before implementation. Correct chapters 2 and 7 to name the implemented CCSD key operations and distinguish them from planned leases and proxies. Make recovery, networking, grant authorization, and applicable tier evidence explicit dependencies of the native cutover. Keep the five already-pending owner decisions visibly separate from engineering work that can proceed.

**Acceptance:** a capability/status table links every production claim to an implemented mechanism and applicable evidence. Migration criteria must refuse unsupported workloads before the old launcher is removed. A green conformance run must state which provider/tier/profile it exercised and what remains unproven.

## Recommended revision order

1. Close the authority model first: host hooks, socket grants, identity mapping, registry authorization, telemetry destinations, and raw-secret modes.
2. Specify the durable state machines: create/start/replace, adoption, event replay, credential activation/revocation, scheduler ownership, and volume lifetime.
3. Prove one complete path: authenticated client → granted sibling worker → queue API → useful effect → acknowledged completion → credential denial and cleanup. Include caller and daemon crashes.
4. Publish the provider/tier capability matrix and production acceptance profiles. Only then finalize the launcher move and default-provider cutover.
5. Measure queue-to-work latency and idle resource cost before claiming the efficiency premise is achieved.

This does not require a cluster control plane. It requires a precise single-host control plane: who may act, which incarnation an action concerns, what survives a crash, and how uncertainty is reported. Those responsibilities already arise from making one daemon serve several clients.
