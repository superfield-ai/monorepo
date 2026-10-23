# 9. Security

Safe in layers, with each layer written as a claim that a defeat run must break before it is believed. This chapter states the model, its limits, and the one new surface the design adds.

## What stands between a workload and the host, on the `grant` tier

1. **Image trust.** Only digests. Every blob is hashed on read. A wrong byte stops the launch before any file lands.
2. **Namespaces.** Mount with `pivot_root`, so the job sees no host path except what was declared. PID, so it signals only itself. Network with loopback and the collector only, unless more egress is granted. IPC and UTS.
3. **Dropped privilege.** The job runs as a non-zero uid with every capability dropped and `no_new_privs` set. Setup holds capabilities only inside its own user namespace, and only until `execve`.
4. **seccomp denylist (fastenv I-5).** No `mount`, `unshare`, `setns`, `bpf`, `CLONE_NEW*`, `io_uring`, `keyctl`, `userfaultfd`, `pidfd_getfd`, or `process_vm_*`. A job cannot make a namespace, so it cannot start a container or reach the overlay code paths.
5. **Landlock and cgroups.** A second fence on files, plus memory, pid, and CPU caps with swap at zero. These are hygiene inside the namespaces, never a tier on their own.
6. **No root daemon.** The one host privilege is a static, root-owned `fastenv-ns` under an AppArmor profile matched by exact path. No setuid, no `docker` group, no loader injection, no `ptrace` while it holds capabilities.
7. **Secrets as files, never env.** Plaintext stays with CCSD, `melt-cred`, or flowd. The container gets a read-only file or a proxy socket.
8. **Honest records.** Every run names its tier. A host that cannot give the claimed tier refuses by name. There is never a silent fallback.

## What it does not claim

- **Shared kernel.** One kernel bug in a syscall the job may use is an escape. Only the Firecracker tier is a VM boundary. So one host holds one org until that tier exists, and the deploy check refuses otherwise.
- **The `trusted` tier is not isolation.** It is Landlock, seccomp, a cgroup, and the path supervisor, with no namespaces. It exists for your own code on your own machine and for CI. Mixing tenants on it is refused.
- **Docker is weaker.** The Docker provider keeps the contract fields it can and refuses the rest by name. It is for tests, debugging, and the ramp, never for a shared host.
- **Two claims are unproven.** I-5 waits on defeat runs 5 and 5a. The grant widens kernel surface during setup, through overlayfs in a user namespace, which has a CVE history.

## The one new surface: the socket is a privilege

A process holding the fastenv socket can start containers in its domain. Mounting it into a melt container or a ctl job is the point of the sibling design. Without a check, it is the Docker socket mistake over again.

So the seam authenticates every connection and checks every request against a grant.

| Part       | Rule                                                                                                                                                                            |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Identity   | kernel peer credentials on the socket (`SO_PEERCRED`, and a peer pidfd where the kernel gives one), the same evidence CCSD uses. The uid and cgroup of the peer name the caller |
| Grant      | a record the operator or the parent caller writes: which digests the caller may start, which mounts, which egress names, which limits, which tier, how many containers at once  |
| Scope      | a container the caller started may be stopped, signalled, inspected, and exec'd only by that caller or the operator                                                             |
| Delegation | a caller may give a child a grant no wider than its own. `melt-runtime` gives a worker none. flowd gives a CI step the digests its `nested_containers` request named            |
| Refusal    | a request outside the grant is refused by name, logged, and counted. Three refusals in a row close the connection                                                               |

Open decision for the owner: whether the grant is checked per connection by peer identity, as above, or carried as a signed token flowd issues per job. Per connection needs no new key material. A token survives a socket proxy. The recommendation is per connection, with the token as a later addition if a proxy ever appears.

## Scheduler safety

The scheduler never hands a task to a container. Claim tokens, heartbeats, and the sweep stay the only guard against double runs, so a scheduler crash cannot duplicate work. A scaled-to-zero worker holds no lease and no process.

## Supply chain

Every image is pinned by digest in the deploy spec. The node registry is pull-only and digest-only. fastenv's own binaries are built by the monorepo's CI from a pinned toolchain. `fastenv-ns` is static.

## Defeat runs this chapter requires

Each is in chapter 11. With the seccomp filter dropped, a job must create a namespace. With peer identity dropped, a worker must start a container through a stolen socket. With the digest check dropped, a tampered layer must launch. With the `trusted` tier mislabelled as `grant`, the conformance suite must fail.
