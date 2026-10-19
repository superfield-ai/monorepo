# The context service in flowd (`ctx-flowd-service`)

The durable context domain of
[`docs/contextctl/architecture.md`](../contextctl/architecture.md) (§§2, 6, 7.1)
has an authenticated host. It lives in flowd, beside the execution service, on
the same TLS carrier and the same session store. It does not depend on workctl,
and `contextctl`'s schema and engine modules depend on neither flowd nor workctl.

Two files hold it:

- [`crates/flowd/src/context_host.rs`](../../crates/flowd/src/context_host.rs):
  the domain, with no wire types. Limits, reservations, metrics and the store.
- [`crates/flowd/src/context_service.rs`](../../crates/flowd/src/context_service.rs):
  the `ContextService` of
  [`flowd.proto`](../../crates/flowd-proto-grpc/proto/flowd.proto). It
  resolves the caller and calls the host.

## What a caller may do

Authority is a session, resolved on the server from the bearer credential in
transport metadata. A request body is never authority.

| RPC | action the session must hold | notes |
|---|---|---|
| `Handshake` | `server.info` | capability negotiation, guarantees, limits and measured targets |
| `PublishSource` | `context.publish` | an immutable revision of a source; optimistic concurrency and idempotency |
| `Capture` | `context.capture` | events into a capture stream (`ctx-capture-streams`) |
| `ReadEvidence` | `context.read` | exact read by `digest:<hex>` or `source:<id>` |
| `StageArtifact` | `context.stage` | client-streaming upload |
| `ReadArtifact` | `context.read` | server-streaming read by digest |
| `Status` | `context.status` | redacted counts, pools, latency, cost, log |

A session must also be **scoped to the namespace** the request names (its
`project_id` is that namespace). A session with no scope reaches no namespace,
even one that holds every action. Content a caller supplies, shell access to the
machine, and a socket that is reachable never grant publication: only a session
holding `context.publish` for that namespace can publish.

## Limits, and who owns them

Every limit is a `context_*` key in the existing `control_plane:` block
([`control-plane-budgets.md`](control-plane-budgets.md) has the table), so one
enforced limit has one config owner. Each is checked at admission, before
anything is made durable or acknowledged, and its refusal names the key:
`control_plane.context_max_record_bytes exceeded: ...`.

Capture and publication, reads, and maintenance each have their own in-flight
reservation (`context_capture_concurrency`, `context_read_concurrency`,
`context_maintenance_concurrency`). A full reservation refuses the next request
of its kind; it does not queue it, and it does not affect the other two. The
same keys size the context-operation runtime's per-namespace pool reservations.
A message larger than twice `max_request_body_bytes` is refused by the carrier's
decoder before any handler runs.

## Artifacts

`StageArtifact` takes a header message (namespace, declared digest, declared
size) and then data chunks. Nothing is kept until the stream ends. The bytes must
match the declared size and digest, fit `context_max_artifact_bytes` and the
per-namespace artifact count, and the namespace store must commit them. Only then
is the upload acknowledged. An upload that ends early, errors, is abandoned, or
does not match stores nothing.

A staged artifact is **pinned**: the commit records a pin event and a marker is
written after it, so retention can see which artifacts something depends on. A
crash between the commit and the marker is repaired by staging the same bytes
again. The consumer that honours pins when pruning is part of
`ctx-retention-export` and is not shipped.

`ReadArtifact` and a `digest:` evidence read answer only from the caller's own
namespace. A digest that exists only in another namespace gets exactly the
answer a digest that exists nowhere gets (`NOT_FOUND`, the same message), so
probing learns nothing. Asking for another namespace outright is refused on scope
before any lookup.

## Status, logs and what they hold

`Status` reports, for the caller's namespace only: the commit position, record,
artifact and pin counts, the three reservations (limit, in flight, refused),
per-operation count, errors, p50 and p95 latency and bytes in and out, the
visible operations with their public reason, and a short log. Each log line has
exactly the fields `t`, `op`, `outcome`, `ms`, `in` and `out`. No request body,
bearer credential, source, stream or producer name, or any other namespace's
name appears in status or in a log line. Blocked and stale reasons are the public
register of the operation record, scrubbed of anything shaped like a credential.

## What the deployment advertises

`Handshake` states the install profile and what follows from it, and names what
is not guaranteed.

- **protected**: authenticated carrier, an exclusive writer per namespace, and
  store custody (the stores belong to the flowd service account and session users
  have no path to them). Not guaranteed: protection from the service account.
- **developer**: authenticated carrier and an exclusive writer. Not guaranteed:
  store custody. A same-user process can read or change the stores directly.

Latency targets are declared per operation under a version
(`context-targets/1`). A target is reported **met** only when at least 20
samples exist and their p95 is inside it. Until then it is listed as declared
with zero or too few samples, and not met.

| operation | declared p95 (ms) |
|---|---|
| `publish_source` | 500 |
| `capture` | 500 |
| `read_evidence` | 250 |
| `stage_artifact` | 2000 |
| `read_artifact` | 2000 |
| `status` | 250 |

## Where the store lives

`context_root` in flowd's `config.yaml` (default `~/.local/state/flowd/context`) holds
`namespaces/<ns>` (each a `contextctl` namespace store with its exclusive
writer lock) and `operations`. A root that cannot be opened turns the context
service off and prints why; the execution service is unaffected.

## Not shipped here

- Egress grants for the confined executor, and the model-call adapter
  (`ctx-executor-budgets` ships the boundary).
- Acceptance of a candidate under the publication transaction
  (`ctx-operation-publication`).
- Pruning that honours pins, export and retention (`ctx-retention-export`).
- Checkpoint completeness and runner restore (`ctx-continuation`).
- Service RPCs for proposal submit/accept/reject/withdraw/supersede and for
  outcome feedback and interventions. The governed-proposal contract exists as
  the `contextctl` library (`ctx-governed-proposals`) and is proposed, not served,
  here.
- A flowd-client wrapper type: callers use the generated client with the
  bearer credential in metadata, as the tests do.
