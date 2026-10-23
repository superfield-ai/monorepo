# 7. Credentials: CCSD issues, fastenv attests, the caller binds

## The rule

fastenv never holds, reads, or fetches a secret. It mounts what its caller names. CCSD is the custody. The caller is the only CCSD client: `melt-runtime` through `melt-cred` for Melt, flowd for ctl. This keeps the launcher out of the secret trust boundary and keeps the seam small.

## Today

CCSD is a design with a scaffold that answers `Ping`. Until it serves leases, `melt-cred` writes the credential files itself and the flow below runs with `melt-cred` in CCSD's place. Each step marked (ccsd) is a feature in CCSD's plan group.

## The flow, per container

1. **Lease.** The caller asks CCSD for a session bound to a workload: tenant, service name, digest, and a lifetime no longer than the container's wall-clock limit or, for a service, its deploy. CCSD answers with an opaque session handle, and, where policy allows a file, a path in a CCSD-owned tmpfs holding each derivative credential (ccsd).
2. **Create.** The caller sends `create` with hooks: the credential file in `files` at `/run/secrets/<name>`, the CCSD proxy socket in `files` at `/run/ccsd/proxy.sock`, the handle in one named env var. `create` replies with the uid the container will run as. The caller tells CCSD that uid, so CCSD owns the file to it with mode 0400 (ccsd).
3. **Start and bind.** fastenv's `started` event names the container id, host pid, uid, cgroup path, and digest. The caller forwards that record to CCSD, which binds the session to it (ccsd). CCSD already checks each peer by kernel credentials on its socket. A handle presented from another uid or another cgroup is denied.
4. **Use.** Inside the container, the program calls providers through the mounted proxy socket with the handle. CCSD's execution guard substitutes the real credential after authorization. No plaintext enters the container. This is CCSD's P10. The network namespace stays loopback plus the collector, because the proxy is a unix socket, not a port.
5. **Exit.** On `exited`, the caller revokes the session. `stop` deletes the tmpfs mounts. A lease never outlives its container.

## What fastenv adds for this

- `create` returns the uid before `start`, so a file can be owned to it.
- `logs` is scrubbed and readable by a CCSD monitor adapter, so leaked credential text in a container's output is caught. CCSD's PRD excludes container logs until such an adapter exists (ccsd).

## Audit

The fastenv run record carries the CCSD session id. CCSD's audit carries the container id. The start span carries both. A deploy id, a container id, or a session id each lead to the same trace.

## Tiers of secrets

CCSD's tiers map onto the flow without change. Tier 0 and tier 1 derivatives arrive as files or through the proxy. Tier 1 static keys arrive only through the proxy. Tier 2 ceremonial operations never enter a container. A workload that asks for a tier its policy forbids is refused by CCSD before `create` runs.

## Rejected

- **fastenv as a CCSD client that fetches secrets.** It would put the launcher in the secret path, and it would be the secret delivery fallback CCSD forbids.
- **Secrets in env or argv.** `melt-worker::secrets` already refuses them.
- **A long-lived lease for a scaled-to-zero worker.** Each start gets its own lease, so a stopped replica holds nothing.

## On the Docker provider

The same bind mounts carry the file and the proxy socket. Peer binding still works, because a Docker container's processes have host uids. What Docker cannot give is the signed run record, so CCSD's binding on that provider is weaker and the record says so.

## Where this chapter's facts will live

`ccsd/docs/architecture.md` section 4 for the lease and binding, `melt/docs/design/runtime.md` for the hooks `melt-cred` fills, `ctl/docs/technical/` for flowd's part.
