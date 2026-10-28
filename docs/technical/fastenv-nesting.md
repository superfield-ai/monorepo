# FastEnv within FastEnv: recursive environments as a product advantage

Date: 23 October 2026. Status: exploratory product and architecture proposal requested by the owner, with a mandatory non-escalation contract confirmed by the owner and recorded in [FastEnv's PRD](../../crates/fastenv/docs/prd.md). This paper describes required future behavior and candidate selling points, not behavior the current runtime provides. It starts from the code on `main` at `4cfa0770` and the [runtime architecture](runtime-architecture/README.md).

## Thesis

A CI environment should be able to construct a complete container cluster inside itself. Each simulated node should be able to construct its own services, test agents, and temporary environments. These environments should compose recursively: a child inherits the boundaries of its parent, consumes the parent's available resources, and dies with its enclosing scope by default.

The selling point for FastEnv nesting is that this hierarchy could remain inexpensive and understandable at every depth. Introducing another environment boundary should not automatically introduce a new Docker daemon, a VM, a separate image download, a copy of a filesystem, or a reservation of CPU and RAM. It should introduce the namespace state, ownership records, and optional isolation actually requested. Scope creation consumes some resources even while idle; it does not imply a new machine allocation.

A concise product promise would be:

> Give every test, agent, and service its own environment. Let it create more environments. Share the backing resources, enforce the enclosing limits, and remove the whole tree when the enclosing job ends.

That is a proposal to prove. Native nesting is attractive only if the resulting cluster actually behaves as the test expects and remains confined to its outer boundary.

## The motivating CI case

Consider a CI job testing a distributed application:

```text
CI job: one admitted environment and one aggregate budget
├── cluster A: candidate release
│   ├── node A1
│   │   ├── application
│   │   └── migration worker
│   ├── node A2
│   │   ├── application
│   │   └── background workers
│   └── database and queue
├── cluster B: previous release
│   ├── application replicas
│   └── database and queue
└── test controller: traffic, partitions, crashes, and assertions
```

The test may run both clusters at once, create another worker from a worker, stop one simulated node, or cancel the entire job. Repeated container ports and service names should be local to the appropriate scope. The cluster creator should operate on handles relative to its own environment rather than invent global host names and cleanup lists.

Stopping node A1 should terminate its application and migration worker while leaving A2 running. Stopping cluster A should terminate all of A without affecting B. Cancelling CI should terminate both clusters and every descendant, including detached processes. Retaining an artifact requires an authorized export into a surviving owner. A service that must outlive CI needs a separately admitted instance under that owner and an explicit state handoff; changing the original process's ownership record cannot free it from its enclosing PID namespace.

The same structure applies to integration tests with databases and mail servers, runtime/CLI development, deployment rehearsals, agent-created test environments, and agent fan-out where each branch runs its own tools and service fixtures.

## What nesting means here

There are several different operations that are often called “containers in containers.” The product contract must distinguish them.

| Operation                                 | Relationship to the enclosing environment                                                                                                |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| Run another process                       | Uses the existing environment and isolation views                                                                                        |
| Start a native nested FastEnv environment | A new runtime-owned child scope with selected namespace boundaries, parent authority, aggregate accounting, and default subtree lifetime |
| Run Docker within a FastEnv environment   | A compatibility workload with its own runtime processes, configuration, storage and network requirements                                 |
| Mount a host runtime socket into a job    | Delegates remote launch authority; it does not by itself put the resulting workloads in the job's containment subtree                    |
| Create a VM                               | Adds a separate kernel boundary and its associated costs                                                                                 |

Native nesting must be real containment, not merely a host-created sibling with a parent label. In the intended isolated-child profile, a child's PID namespace is a descendant of the enclosing PID namespace, its processes stay under the enclosing resource boundary, and its accessible filesystem/network/credential authority cannot exceed that boundary. Other namespace views are inherited or newly constructed according to the request; Linux does not give every namespace type an identical parent–child model.

A process spawned by a container may request this through the runtime. That does not require giving every application permission to execute arbitrary namespace-management syscalls. It does require the trusted runtime to construct descendants in the correct enclosing context, instead of always creating another peer environment from the host context.

## “Zero cost” is an architectural objective

Namespaces define views and isolation. They do not reserve a dedicated machine's CPU and memory. Kernel namespace objects, process tables, cgroups, mounts, filesystem metadata and control messages still have costs. PID namespaces also have finite nesting depth. Cheap recursion cannot mean unlimited depth or literally zero kernel memory. See [Linux namespaces](https://man7.org/linux/man-pages/man7/namespaces.7.html) and [PID namespace semantics](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html).

The useful target is **no redundant infrastructure or eager allocation just because the API gains another parent level**:

- Do not boot a VM for a child that needs namespace isolation.
- Do not start another full runtime service for every nested scope.
- Do not unpack an already admitted immutable image again for every child.
- Do not allocate a complete writable filesystem when a small upper layer suffices.
- Do not reserve each child's maximum memory in addition to the parent's maximum by default.
- Do not create another isolated network stack when the requested semantics permit sharing the parent's network view.
- Do not add a daemon, sampler thread, or exporter per scope unless its behavior requires one.

The runtime still accounts for overhead and applies concurrency, depth, storage and metadata limits. The resource contract must identify charges enforced inside a workload subtree and separately bounded shared infrastructure. Choosing stronger child isolation adds the corresponding setup cost; choosing an explicit reservation adds a reservation. Neither should be confused with the cost of representing ownership.

A populated PID namespace requires its own live PID 1. The application can fill that role when its behavior and lifetime are suitable; an independently durable enclosing scope generally needs an init/reaper. One external supervisor cannot be PID 1 for multiple independent namespaces. Ownership-only scopes may share a PID namespace and avoid an extra init, but must be distinguished from the isolated-child profile. Both PID and user namespaces have finite nesting limits; admission must account for the host's existing namespace depth and limits, rather than promising an arbitrary number of levels.

## Why choose native FastEnv nesting?

### 1. One resource envelope for the whole experiment

A developer should be able to say, “This test cluster can use at most eight CPUs, sixteen GiB, and this disk budget,” without manually apportioning those resources among every possible worker. Children can share the available capacity dynamically, while narrower child limits constrain particular branches.

For example, a database and a compiler may peak at different times. An aggregate ceiling allows the experiment to use the enclosing allocation without reserving every descendant's theoretical maximum. It also prevents an agent from multiplying its allowance by spawning more containers.

The underlying CPU/memory/PID enforcement should use hierarchical cgroup constraints where applicable. Disk, image extraction, log retention and control-plane memory need their own accounting mechanisms; cgroups are not a universal storage quota. Linux's hierarchical controller rules provide a foundation, not the entire product. See [cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html).

Recursive accounting needs an explicit cgroup layout. For domain controllers such as memory, a non-root cgroup distributing resources to children must have no processes directly in it. Represent an enclosing scope with an empty aggregate cgroup, place its own payload and any scope-local helpers in leaves, and place descendant scope groups below that aggregate. A populated run group cannot simply be extended with controlled children. Keep the enforcement service able to operate when a workload exhausts its envelope, and bound or charge work performed outside that envelope on its behalf.

Ancestor limits constrain charges belonging to the subtree; they do not provide perfect attribution of every resource a descendant uses. Shared page-cache memory can be charged to a different cgroup, and moving a process does not move its existing memory charges. Place launch helpers in the intended accounting boundary before substantial workload allocations where possible. Give shared image caches, extraction workers and domain services explicit bounded budgets, with per-scope admission or usage accounting for requests they serve. Reports must distinguish kernel charges from attributed shared costs. See [kernel memory ownership](https://docs.kernel.org/admin-guide/cgroup-v2.html#memory-ownership).

**Selling point:** “Budget the experiment once; every descendant stays within it.”

**Proof needed:** concurrent fan-out must not bypass ancestor limits or exhaust separately budgeted infrastructure through unbounded requests; unrelated jobs and the control plane must remain usable under exhaustion. Exercise cold and shared-cache cases and allocations made during setup. Distinguish a usage ceiling from optional guaranteed capacity reservations and attributed shared costs.

### 2. Cancellation that follows ownership

CI cancellation should mean the experiment is gone. A failing test should not leave a database running because an inner controller crashed before executing its cleanup script. A killed agent should not leave expensive descendants behind.

Native FastEnv must make lifetime ownership a runtime property across all recursion levels. A subtree stop closes admission at a defined point serialized against child activation, then terminates descendants and reports cleanup completion only when the relevant processes and attachments are accounted for. No new container activation may occur after that point. Previously activated workloads can still run, wake or fork during termination; they remain confined and must be included in the observed subtree cleanup.

Nested PID namespaces help: Linux terminates the processes within a namespace when that namespace's init exits. FastEnv must connect the product's parent lifetime to that init and to its resource/authority records. Killing an arbitrary process is not automatically equivalent to closing an environment; durable volume deletion and artifact retention also need explicit rules. See [PID namespace init behavior](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html).

For the resource tree, `cgroup.kill` targets descendant groups as well as immediate members, but requesting a kill is not proof of completion. Observe subtree emptiness through `cgroup.events`'s `populated` field, handle errors, and remove descendant cgroup directories before their ancestors. An empty immediate `cgroup.procs` does not mean the subtree is empty. Tasks that have not completed termination and attachments that remain must keep cleanup pending or failed. Admission closure must also prevent a trusted launcher outside the subtree from injecting new work after cancellation.

**Selling point:** “Cancel the job; reclaim the entire experiment.”

**Proof needed:** repeated fork/setsid/double-fork patterns, descendants still being created during cancellation, runtime crashes and deep nesting cannot strand live work or report unobserved cleanup as success.

### 3. Shared images and workspace forks across depth

The same compiler, language runtime and database image may occur in many branches of a test. Native FastEnv can aim for one admitted immutable backing copy per trust domain, with lightweight per-child writable state and cache access defined by policy.

The product advantage would come from making sharing survive recursion naturally. A child should not need to pull an already available digest into a separate private runtime store merely because it runs one level deeper. Authorization still applies on every reference: physical sharing does not authorize a child to read another workload's image or data.

Writable workspace inheritance must be precise. A child may receive a consistent snapshot or a fresh upper layer over an immutable checkpoint. Treating a live, changing parent upper directory as an immutable lower layer would not establish snapshot semantics. Nested OverlayFS combinations have compatibility limits; the runtime should be free to reference common backing layers directly rather than physically stacking one overlay mount on another at each depth.

**Selling point:** “Fork another environment from the work you already have.”

**Proof needed:** measure physical bytes, layer admission/unpack counts, first-write latency and parent/child mutation visibility across depth. Shared writable caches need explicit cross-child contamination policy.

### 4. Inheritance with understandable authority

A CI cluster should inherit its parent's permitted image catalog, resource ceiling and network boundary, then narrow them where useful. A child should not become a way to regain capabilities, reach a forbidden destination, or recover a credential withheld from its parent.

Inheritance should copy safe configuration and carry bounded authority. It should not blindly copy every environment variable, secret file, writable mount or connected control descriptor. Secret access remains a separately authorized handle or broker operation. A database child may need a narrower mount and different image while having no launch authority of its own.

A native runtime can expose an inspectable effective policy tree and identify which ancestor denied a request. This could be easier to operate than debugging an outer container policy, an inner runtime policy and their independently configured defaults.

**Selling point:** “Child environments inherit your guardrails, not accidental ambient privilege.”

**Proof needed:** child and grandchild requests for wider mounts, credentials, network routes, identities or resource budgets must fail. Ancestor policy changes must follow the revocation transaction below: block affected admission, enforce restrictions or stop affected workloads, and verify completion before publishing the narrower policy as effective. Revocation cannot erase disclosed secret bytes or undo external effects.

Define revocation separately for future broker requests, established connections, credential validity at the destination, and process termination. Closing a connection or stopping a process does not invalidate a credential already disclosed to another party. Applied Landlock and seccomp restrictions are not a general remote policy-editing interface for running workloads. Current FastEnv's [`job_env`](../../crates/fastenv/src/exec.rs) injects active secret values into environment variables; handle-only secret access and its revocation guarantees require additional implementation.

### Mandatory contract: authority can only narrow

For native FastEnv nesting, non-escalation is a requirement, not a prospective selling point. Each live child's effective authority must stay within its parent's committed effective delegation and every ancestor's restrictions. A requested policy change is distinct from a change that has been enforced and committed. A child may retain the same rights or narrow them; it cannot obtain wider rights by nesting again, choosing another image, restarting, retrying a request or calling a more privileged runtime helper.

Here authority includes reachable objects and permitted operations: files and mounts, network destinations and listeners, identities, credential operations, image access, resource budgets and permission to create descendants. Newly created private resources belong within the parent's authorized creation and resource envelope. A new child filesystem need not contain the identical objects as the parent's filesystem, but it must not expose outside data or authority that the parent could not delegate.

Linux capability bits are only one part of this contract and are relative to a user namespace. Compare both the capability and the objects it governs, not just numeric masks. Ordinary native payloads retain FastEnv's empty capability sets, `no_new_privs` and prohibition on namespace-management syscalls. A trusted setup helper's temporary namespace capabilities are runtime implementation authority, never a capability delegated to the child payload. Its API must not let the payload borrow that authority to perform a forbidden operation. A resident broker must not silently turn the current setup-only privilege exception into permanent privilege.

Enforcement must have independent layers:

1. **Authorize at the runtime boundary.** Resolve the caller's parent scope and incarnation from authenticated runtime state, not a caller-supplied path or `parent_id`. Compute the effective policy from the requested rights, the current parent delegation and ancestor restrictions. Reject explicitly requested rights outside that envelope. Bind the prepared launch to a policy version and revalidate it before payload activation, serialized against closure and policy changes.
2. **Confine the actual child.** Install the required namespace placement, safe filesystem view, Landlock rules, seccomp filter, capability drop, descriptor hygiene and ancestor cgroup placement before untrusted code runs. The launcher must independently constrain the approved request against a parent boundary established before that request, using protected parent policy records and pinned authorized resources. It must not derive its entire confinement boundary from the admitted child request. Scope network connectivity and credential brokers to independently validated parent grants. Do not assume `setns()` transfers the parent's seccomp, Landlock, root directory, credentials or cgroup membership. External launchers must reconstruct and verify those restrictions explicitly.
3. **Bound every privileged helper operation.** A broker authorizes the specific resource and operation against the live scope; a successful launch check is not blanket future authorization. Do not expose unrestricted host runtime sockets, namespace descriptors or writable cgroup ancestors to payloads. Pin and validate objects so a path substitution or reused process ID cannot change the authorized target after checking it.
4. **Fail closed and observe enforcement.** If a required restriction cannot be represented or installed, refuse the launch. Process policy tightening through the revocation transaction below. Prevent stale activation and mediated operations; do not report completion until enforcement or termination has been observed. Preserve pending or failed status when it has not.

The layers must overlap on each claimed security boundary. For example, even if admission incorrectly approves an outside host path, the launcher must refuse to resolve it outside its independently established parent resource grants, and the payload must retain filesystem confinement. Generating both mounts and Landlock allow-rules from the same incorrectly approved path does not provide that independence. An oversized child resource request must be rejected while ancestor cgroups independently retain their ceiling. For each boundary, document which authority source and enforcement mechanism survive a fault in the other layer. Two checks in the same policy function do not constitute independent protection. The trusted runtime and kernel remain part of the security assumptions; this contract does not promise survival of arbitrary compromise of all enforcing components.

Acceptance requires child and grandchild attempts to widen mount access, reach forbidden network destinations, gain credentials or Linux capabilities, change identities, move out of ancestor cgroups, steal control descriptors, and invoke namespace setup directly. Include stale grants, cross-scope handle substitution, broker argument/path races, and concurrent spawn versus revocation. Inject incorrectly approved requests as well as disabled checks, and verify that the independent layer still prevents the forbidden effect. Test that a child's request cannot replace the protected parent policy used by the launcher. Record the enforcing layer and actual denial; an unrelated missing host prerequisite is not proof. These tests are requirements, not evidence already obtained.

### Revocation is an observed transaction

A narrower policy takes effect through a versioned transaction across the affected subtree:

1. Record the requested policy and block affected launches and new delegation. Fence mediated operations under the retiring policy version and include every prepared or activated child in the affected inventory.
2. Apply the narrower restrictions to descendants before narrowing the enclosing effective delegation. Where safe in-place enforcement is unavailable, terminate affected workloads and observe their exit. Quiescing can provide an intermediate barrier only if it is verified and cannot be bypassed; frozen workloads must not resume until the new restrictions are installed or they have been terminated.
3. Commit the narrower effective policy and acknowledge completion only after all required enforcement and revocation has been observed. On interruption or restart, recover the pending transaction and retain admission fences. A timeout reports revocation pending or failed, with residual authority identified; it never silently restores admission or reports success.

During the transaction the previous committed policy remains the upper bound on existing authority, while affected new operations are fenced. Requested, effective and pending states must be visible to the caller. The runtime must not advertise that an ancestor has already lost a right while a descendant can still exercise that right. Resource-limit reductions likewise need explicit completion conditions when current usage exceeds the requested ceiling. External credential revocation requires destination-side evidence when included in the promise; copied data and completed external effects cannot be withdrawn.

### 5. Local names and natural recursive APIs

A test developer should be able to create `db`, `api` and `worker` in each simulated cluster without globally unique port numbers and handcrafted prefixes. Handles should identify a descendant within its enclosing scope, while the host can inspect the full path, such as `job/cluster-a/node-2/worker-3`.

A hierarchical name is a runtime address, not a physical resource reservation. Each scope can resolve local handles without exposing global host addresses. Network isolation remains an explicit choice: a shared network view does not magically provide independent TCP port spaces. Where the test needs repeated ports or network partitions, it needs distinct network namespaces and the required connectivity machinery.

**Selling point:** “Build a cluster the same way you build one service, then compose clusters.”

**Proof needed:** two clusters can reuse names and required ports while remaining independent; cross-scope handles cannot be guessed or substituted to gain authority.

### 6. Less control-plane bootstrapping during fan-out

An agent that starts ten experiments, each spawning ten workers, should pay mostly for the useful processes and requested isolation. FastEnv could retain one domain-level control service and use a narrow trusted launch path for descendants, avoiding a full independent runtime service at every enclosing level.

This is a potential benefit relative to running separate Docker-in-Docker instances for each independent cluster scope. It is not a claim that Docker requires one daemon per leaf container; a single Docker daemon already manages many containers. A FastEnv design that adds a broker, reaper, sampler and relay at every level could lose the supposed advantage. Per-scope process and thread counts must therefore be measured, not assumed.

**Selling point:** “Go deeper without booting another container platform at every level.”

**Proof needed:** report runtime startup time, control-process/thread counts, idle memory, connection counts and useful-work latency for equivalent native and Docker nesting topologies.

### 7. A single explanation for failures

Native nesting could connect a failed task to the exact scope, image, configuration, ancestor policy, resource event and trace that caused it. The operator should be able to inspect or terminate a subtree using the same address regardless of depth.

For example, the result should distinguish “node A2 ran out of its own memory” from “the enclosing CI job reached its aggregate memory ceiling,” and “parent cancelled” from “application crashed.” Request identity and incarnation tracking should make retries and recovery explicit. This does not guarantee deterministic execution or exactly-once application effects.

**Selling point:** “One environment tree, one lifecycle history, one path from failure to cause.”

**Proof needed:** inject failures in both leaves and ancestors, lose replies/events, restart the runtime, and recover an accurate tree without inventing exit results or duplicating starts.

### 8. Stronger CI fidelity through controllable subtrees

Cluster simulation needs more than several application processes. Tests may need controlled clock offsets, hostnames, ports, identities, network failures, local volumes and runtime restarts. Native nesting could expose supported properties as explicit capabilities of a simulated-node scope.

Clock support needs a narrow claim. Linux time namespaces provide offsets for monotonic and boot-time clocks; they do not virtualize `CLOCK_REALTIME`, provide independent clock rates, or support arbitrary ongoing offset changes after processes enter. Tests of wall-clock skew or clock drift need a separately specified instrumentation or isolation mechanism. See [Linux time namespaces](https://man7.org/linux/man-pages/man7/time_namespaces.7.html).

That would let a test restart one node's runtime, partition one network segment, or terminate a node and all its services while leaving the outer test controller intact. Recreating the experiment could reuse immutable checkpoints. Tests must state which properties are simulated: multiple namespaces on one kernel do not reproduce independent kernels, physical machines, clocks or hardware failures automatically.

**Selling point:** “Make a whole test node disposable, including everything it starts.”

**Proof needed:** use actual deployment and transport protocols, including required UDP/QUIC and DNS behavior, rather than declaring cluster support from a TCP connectivity demo.

Networking is a substantial subsystem to build. Current [`validate_options`](../../crates/fastenv/src/exec.rs) refuses every network mode except private loopback. New network namespaces provide separate port spaces, but no connection to the enclosing network, DNS, routes or inherited egress policy by themselves. Specify connectivity, discovery, allowed cross-scope traffic, external egress enforcement and fault injection together. Sharing a network namespace can reduce overhead, but sacrifices independent port spaces and some partition semantics; it is valid only where the requested contract permits that sharing.

## Fair comparison: native nesting versus Docker within FastEnv

Docker-in-Docker is a legitimate compatibility path. The [official Docker image](https://hub.docker.com/_/docker) documents dedicated `dind` and rootless variants. Its standard examples require explicit privileges and storage configuration; it should be evaluated using the applicable documented setup, not an artificially disadvantaged one.

Docker containers already share a kernel and can share image layers within a daemon. These are not unique FastEnv benefits. Native FastEnv would need to establish improvements in recursive ownership, sharing across runtime scopes, policy composition and operational cost.

| Question                | Docker within FastEnv                                                                                                       | Proposed native FastEnv within FastEnv                                                         |
| ----------------------- | --------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| Existing tooling        | Strong reason to choose it when the test actually targets Docker APIs, Compose or daemon behavior                           | Needs native tooling or an explicitly supported compatibility interface                        |
| Enclosing services      | Runs the Docker components required by the chosen setup; deeper independent Docker environments may add more instances      | Target: shared domain infrastructure and minimal incremental launch machinery                  |
| Image/workspace sharing | Depends on inner daemon stores, storage configuration and supported backing filesystems                                     | Target: authorized references to shared immutable backing across nesting depth                 |
| Parent cancellation     | Outer containment can kill an inner Docker environment if properly configured; inner cleanup/data semantics remain relevant | Target: native recursive stop, revocation and cleanup as one mandatory runtime contract        |
| Resource use            | Outer cgroups can already bound inner Docker processes; delegation and accounting need configuration                        | Target: one explicit tree of aggregate budgets and attributable child usage                    |
| Network and OCI breadth | Valuable existing capabilities, subject to what the enclosing sandbox allows                                                | Must implement and prove the actual cluster features before claiming parity                    |
| Privilege               | Depends on rootful/rootless mode and outer configuration                                                                    | Target: bounded delegation without broad privileges in ordinary payloads; not yet demonstrated |
| Debugging               | Outer and inner runtime views must be correlated                                                                            | Target: one recursive identity, event and telemetry model                                      |

A proposed positioning is: **use Docker nesting when Docker behavior is what you need to exercise; choose native FastEnv nesting when cheaply composing and reliably owning recursive environments is the goal.** Both paths should fit inside an admitted outer envelope. Neither path is automatically safe just because it is labeled nested.

## What current FastEnv already contributes

The current code has several relevant building blocks:

- [`fork_base`](../../crates/fastenv/src/fork.rs) prepares upper/work/merged directories and records shared base/cache layers without mounting on the host.
- [`fastenv-ns`](../../crates/fastenv/src/ns/mod.rs) performs namespace setup, overlay mounting, privilege reduction, payload execution and namespace-init reaping.
- [`run_exec_outcome`](../../crates/fastenv/src/exec.rs) validates requirements, probes the grant, creates a per-run resource boundary when required, executes through the launcher and records stop causes.
- [`RunCgroup`](../../crates/fastenv/src/run_cgroup.rs) implements delegated limits and cleanup, while the service offers a small workspace/job API.
- Existing [grant-host tests](../../crates/fastenv/tests/grant_host.rs) cover orphan cleanup and explicitly assert that a job cannot create a nested user namespace.

Several implementation boundaries matter before reusing those pieces. `RunCgroup::create` selects the user's delegation root and creates a flat run group; recursive scopes need explicit parent placement and the aggregate/leaf layout described above. `kill_all` currently ignores kill-write errors and polls only the immediate `cgroup.procs`, while `Drop` ignores directory-removal errors. That behavior does not establish recursive cleanup completion. The service currently requires each task's memory, CPU-time, wall-time and disk limits; dynamic inheritance needs defined API semantics rather than omitted limits being assumed safe. The existing launcher also unconditionally creates its PID, network, IPC and UTS namespaces; selecting shared versus isolated views requires a new validated launch specification.

These are useful starting points, not evidence of native recursive support. Today's [`job_filter`](../../crates/fastenv/src/ns/seccomp.rs) denies namespace creation, `setns` and mounts to payloads. An inner launcher inherits that restriction. The existing grant lookup/ownership checks can also refuse before it reaches namespace setup. Starting an inner Docker daemon normally encounters the same outer restrictions; merely installing `docker:dind` does not make it work.

The current deployment supervisor also has a host-process launcher; that is not proof that arbitrary nested container clusters are implemented. Sibling placement (peer containers started beside a parent by the domain service, as described in the [general-runtime design](runtime-architecture/03-architecture.md)) does not establish the namespace hierarchy required here. The owner's confirmed native-containment and non-escalation requirements (23 October 2026, FastEnv PRD) govern the native nested profile; sibling services are explicitly distinct and never count as native nesting acceptance. Mechanism feasibility is left to the bounded prototype without weakening RL-1 through RL-9 or payload I-5.

## Architecture choices to investigate

The goal is recursive containment, inheritance and lifetime, not necessarily an independent daemon in every child. The implementation should choose the least machinery that preserves those semantics.

### Candidate A: supervised launch brokers inside enclosing scopes

Create a trusted launch broker before installing the restrictive filter on ordinary payloads. A child request goes to that broker under an attenuated grant. It creates the child while located in the parent's namespace context, attaches it below the parent's resource boundary, and installs the child's ordinary payload restrictions before entrypoint execution.

The nesting-eligible child needs an equivalent trusted path for its own descendants. That could reuse an existing namespace-init role or a multiplexed supervisor rather than automatically adding another full daemon. The trusted broker must be protected from payload ptrace, signal/control spoofing, descriptor theft and writable executable replacement. Its kernel authority, endpoints and code become part of the trusted computing base.

Specify the capability lifecycle rather than assuming the current reaper is already a broker. Today's `pid_one` drops capabilities after starting the payload and waits for exits. A candidate design could keep an unprivileged broker that creates tightly bounded setup helpers, but must prove their namespace permissions and host grant behavior. Persistent setup capabilities would require an explicit amendment to the setup-only exception in RL-2; they cannot be introduced by merely renaming the reaper. Each helper must drop authority before any payload runs, and every descendant launch must obey the same non-escalation checks.

This candidate fits namespace ancestry naturally but adds resident trusted work. It needs a clear accounting and security design before it can claim lower overhead than Docker nesting.

### Candidate B: a domain launcher entering pinned parent contexts

A trusted domain-level launcher accepts a parent-scoped request and uses pinned namespace descriptors and verified identities to construct the descendant in the proper context. It must arrange PID namespace entry before creating the child and preserve the enclosing filesystem, network and user authority.

This could avoid a dedicated broker process at each depth. It also makes namespace ownership, user-mapping permissions, descriptor lifetime and parent-death races harder. It must demonstrate that the existing narrow host grant suffices; this paper does not assume it can enter arbitrary namespaces or enlarge its authority on the host.

The prototype must specify and verify the order of user-namespace entry, capability checks for each target namespace, PID placement for subsequently created children, filesystem root/cwd setup, and cgroup attachment. For example, mount-namespace entry requires capabilities in the caller's user namespace and the target namespace's owning user namespace. A pinned descriptor establishes an object reference, not permission to enter it. Joining the namespaces also does not inherit the parent's process security state: explicitly reconstruct its effective payload policy as required by the non-escalation contract. See [`setns` permissions and semantics](https://man7.org/linux/man-pages/man2/setns.2.html).

This candidate must also show that a faulty admission result cannot widen the reconstructed boundary. Its trusted parent policy and authorized resource handles must be independently obtained and bound to the parent incarnation and committed policy version. Replaying a caller-supplied policy into fresh kernel rules is insufficient, even when those rules install successfully.

In either candidate, a remote request that creates another host peer and merely records `parent_id` does not satisfy the proposed native containment contract.

### Compatibility path: Docker within an explicit nesting profile

An actual Docker daemon and its descendants require a separately admitted compatibility profile. The profile must enumerate required namespace operations, identity mappings, cgroup delegation, mounts, storage-driver behavior and network setup, and prove that their effects stay within the enclosing boundary. Compatibility remains a target until a declared configuration passes those tests.

Identity mapping is an obstacle independent of seccomp. Current FastEnv maps only the invoking UID and GID, one identity each. A nested user namespace cannot create additional underlying identities that were never mapped into its parent. Docker's [documented rootless setup](https://docs.docker.com/engine/security/rootless/) requires subordinate UID/GID ranges and mapping helpers, which the current FastEnv host grant intentionally does not supply. Permitting namespace syscalls would not solve this. State the supported Docker mode and identity requirements explicitly, and resolve any required change through the canonical rootless design; do not imply ordinary rootless Docker will work unchanged.

The current blanket I-5 payload policy cannot simultaneously permit arbitrary inner runtime setup. A replacement must distinguish approved runtime machinery from ordinary application code, or explicitly accept a broader workload profile with a different threat model. Seccomp restrictions cannot be removed simply by execing another binary. The implementation must not advertise Docker support by silently enabling a privileged outer container or handing over an unrestricted host daemon socket.

A shared outer runtime might eventually expose a Docker-compatible interface scoped to a parent. That would be another product interface, not evidence that an unmodified Docker daemon actually ran within the container.

## Inheritance contract to make explicit

| Property            | Proposed default                                                                                                      |
| ------------------- | --------------------------------------------------------------------------------------------------------------------- |
| Lifetime            | Child is attached to the parent's incarnation and dies when that enclosing scope closes                               |
| Resource ceiling    | Subtree charges obey ancestor limits; shared infrastructure has separately bounded budgets and explicit attribution   |
| CPU/RAM reservation | No new dedicated reservation solely because another scope exists; explicit reservation is a separate request          |
| Images              | Reuse admitted immutable backing when authorized; no cache hit bypasses permission                                    |
| Filesystem          | Explicit immutable inheritance/checkpoint plus private writable state; writable sharing is opt-in                     |
| Network             | Inherit the parent's permitted reach; create a separate view only when requested, without widening external authority |
| Credentials         | Inherit permission to request a bounded operation, not ambient secret bytes or automatic root credential access       |
| Descendant creation | Explicit nesting capability with bounded depth, count, rate and total overhead                                        |
| Identification      | Stable scope IDs and fresh incarnations; local names resolve within their admitted scope                              |
| Retention/promotion | Export artifacts explicitly; admit a new service instance under a surviving owner, with authorized state transfer     |
| Policy tightening   | Fence affected admission, enforce or terminate, then commit the narrower effective policy after verification          |

The close-versus-spawn race needs one contract: no new container activation after subtree admission closes. Activation is the runtime's irreversible release of the prepared payload to execute; its ordering against closure must be enforced by the launch protocol, not just a database flag written before a later release. Reserve/register the child against a live parent generation, then serialize release with the closure barrier. An activation ordered before closure is part of the subtree that must be terminated, even if its first instruction executes later. Ordinary scheduling, wakeups and process forks by already activated workloads remain possible during termination. A stronger quiescence state requires an observed freezing barrier. Reconcile incomplete launches and preserve closure across runtime restart.

Runtime ownership changes cannot reparent a live PID namespace out of its ancestry. A service promoted beyond its enclosing scope must be started as a new instance under an authorized surviving owner, with separately admitted state transfer and cutover. Its original instance remains subject to the original scope's cancellation. Artifact or volume retention transfers data ownership under explicit policy; it does not imply live-process adoption. See [PID namespace membership](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html).

## Claims to avoid

- “Namespaces are free.” They avoid VM-sized allocations but still allocate kernel state and incur setup work.
- “Docker duplicates every image for every container.” Its sharing behavior depends on daemon/store boundaries and configuration.
- “Inheritance automatically preserves security.” Namespace type, cgroup placement, filesystem visibility and credential authority each need explicit enforcement.
- “Kernel process cleanup deletes all data.” Processes, mounts, retained volumes, image pins, logs and artifacts have different lifetimes.
- “Native nesting is already faster.” Current legacy runtime comparisons and workspace-fork timing do not establish this result.
- “More nested containers simulate more machines.” Shared-kernel experiments have limits in failure and isolation fidelity.

## Experiments that would earn the selling points

Compare equivalent configurations: current flat FastEnv jobs, proposed recursive native nesting, Docker inside FastEnv, and repeated independent inner Docker instances where the scenario actually requires them. Record the exact image digests, kernel, runtime versions, grant/profile, storage driver, networking, protections and workload. Do not compare a weaker native profile against a stronger Docker configuration and attribute the difference to nesting.

| Experiment                            | What would count as useful evidence                                                                                               |
| ------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Depth 1/4/8/16 with an idle scope     | Incremental kernel/runtime memory, process/thread count and creation latency; no eager VM/image-copy cost                         |
| Width/fan-out under one envelope      | Ancestor usage stays bounded and child limits do not multiply capacity                                                            |
| Actual multi-node cluster             | Required discovery, ports, protocols, volumes and deployment operations work inside the outer boundary                            |
| Warm image and workspace reuse        | Shared physical bytes and admitted layer reuse across depth, with isolated child writes                                           |
| Time to useful work                   | Include setup, readiness and first successful task; separately report image admission and namespace launch                        |
| Cancellation during recursive spawn   | No activation after admission closure; earlier activations, ordinary forks and partial launches are included in observed teardown |
| Parent/child policy conflict          | Incorrectly approved requests still cannot exceed an independently established parent boundary                                    |
| Revocation during execution           | Pending and effective policies remain distinct; no success before observed enforcement; crash recovery preserves fences           |
| Shared-resource accounting            | Subtree charges and shared-cache/setup costs are reported separately and each budget is bounded                                   |
| Service promotion and artifact export | New instance and state transfer require destination admission; the original process remains tied to its parent                    |
| Runtime failure and recovery          | Correct retained versus terminated inventory, unknown results preserved, no duplicate launch                                      |
| Inner Docker compatibility            | Real daemon/API/Compose workload works under its declared profile, with no host boundary escape                                   |

Start with a three-level native prototype that demonstrates actual PID containment, the aggregate/leaf cgroup layout, independently constrained child-policy installation and cancellation during concurrent spawning. Observe recursive emptiness and cleanup errors, rather than relying on the existing flat-run cleanup result. Test faulty admission results, revocation during execution and crash recovery as well as direct payload escalation attempts. Only then broaden the claim to the motivating cluster's networking and to a declared Docker compatibility configuration; those need separate acceptance evidence.

Use harmless canaries and deliberate removal of individual safeguards to establish that the tests actually detect violations. Publish failures and unavailable prerequisites, not just successful samples. Power/energy claims require a separate documented measurement method.

## Product direction suggested by this exploration

The strongest reason to prefer FastEnv nesting would be **recursive environments that behave like ordinary ownership scopes**: cheap to introduce, explicit about inheritance, bounded by their ancestors, observable as one tree, and reliably terminated with their owner.

Shared Linux primitives alone do not establish that advantage. The advantage would be FastEnv making the desired behavior consistent across CI, agent experiments and service clusters, with less configuration and less redundant runtime machinery than composing multiple independent inner platforms.

The native nested profile is reconciled with the owner's confirmed native-containment and non-escalation requirements (23 October 2026, FastEnv PRD; reconciled 27 October 2026). Sibling services remain explicitly distinct and never count as native nesting acceptance. Engineering mechanism feasibility (supervised launch broker inside enclosing scopes versus domain launcher entering pinned parent contexts) is evaluated via the bounded prototype without weakening RL-1 through RL-9 or payload I-5. The unmerged branch a9800557/d6c6910c was re-reviewed against current trunk canon and rejected: its self-described conservative sibling approval contradicted confirmed native containment and carried zero executed test evidence. Current seccomp restrictions and rootless invariants remain strictly in force.
