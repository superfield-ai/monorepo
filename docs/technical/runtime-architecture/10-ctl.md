# 10. ctl: a third client of the same service

## What ctl already has

ctl has the provider shape. `forge_sandbox::backend` picks one declared CI backend from `.forgectl.yaml`, `docker` or `fastenv`, and refuses with no fallback. Its `fastenv` arm fails today for one reason: no fastenv host service exists. Chapter 12 step 2 creates that service. So ctl's fastenv backend becomes real with no new ctl concept. ctl speaks the seam over the socket today. It may link `fastenv::Backend` later and drop its own Docker argv code, since the library's optional Docker backend is the same selection ctl makes now.

## What changes in ctl, in order

1. **CI jobs.** `confine_ci` for the `fastenv` backend sends `create` and `start` with the job contract fastenv's redesign already wrote: an unprivileged uid, a read-only root, the scratch tmpfs, only the worktree mounted, only `ci.env` forwarded, `TRACEPARENT` set. The refusal text in `ctl/crates/sandbox/src/backend.rs` stops naming `CAP_SYS_ADMIN` and names the host grant. A CI job gets a warm-tree fork of its toolchain image, which is where the loop spends most of its starts.
2. **Nested containers.** ctl's `nested_containers` capability turns a Docker sandbox `--privileged`. Under the sibling design it instead mounts the fastenv socket into the job, with a grant that names which digests the job may start. The service enforces the grant (chapter 9). `--privileged` is never needed. ctl's guarantee that no docker socket is ever mounted stays true, because the fastenv socket is a checked, scoped grant, not a root daemon.
3. **The agent sandbox.** ctl chose Docker as its only agent mechanism ("Why Docker only"). The owner's rule of 23 October 2026 makes fastenv the production runtime and Docker the test, debug, and ramp path. The agent sandbox moves to the same seam after CI does, as a separate ctl feature. Until then workctl stays on Docker. This needs the owner's confirmation, because fastenv's redesign said it does not replace the agent sandbox.
4. **Secrets and telemetry.** flowd holds secret plaintext and fills containers today. With fastenv it fills the same `create` hooks `melt-runtime` fills: secret files, named env, the OTLP endpoint. When CCSD serves leases, flowd becomes a CCSD client and the agent sandbox gets only handles and a proxy socket, which is CCSD's P10. One fused contract, three clients.

## The node registry

ctl's `crates/oci` stays the blob store of record, with its access rules deciding which repository may serve which digest. The fastenv service holds only unpacked layers. On one node, `pull` reads the registry's blob directory by path. Chapter 4 has the detail.

## What ctl's rule "Why Docker only" becomes

The rule was: one mechanism that is exercised beats several that are not. That stays true. The mechanism changes from Docker to the fastenv seam, and Docker becomes the exercised test path through the same seam-shaped backend selection. Both callers, agent and CI, still share one mechanism.

## Where this chapter's facts will live

`ctl/docs/technical/ci-sandbox-backends.md` for the backend, `ctl/docs/architecture.md` "Sandboxing" and "Nested containers" for the agent sandbox and the grant.
