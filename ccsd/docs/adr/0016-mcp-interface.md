# ADR 0016: The optional MCP interface

**Status:** Proposed. Written with the feature, as the handoff of `ccsd-m6-mcp-interface` requires. Evidence is a fixture runtime and no real credential, host or provider (owner direction of 14 November 2026).
**Date:** 2026-11-15
**Scope:** PRD section 3 ("MCP guard", a later extension), [plan.md](../plan.md) M6, [ADR 0004](0004-policy.md) (policy decides), [ADR 0006](0006-monitoring.md) (incident report), [ADR 0010](0010-denial-durability-and-fencing.md) (audit of a refusal), plan feature `ccsd-m6-mcp-interface`.
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None.

## Context

An agent may want to look at a lease, ask for a session and read an incident report through the Model Context Protocol. An MCP server is a new reader of untrusted input and a new writer of text an agent will read. It must not become a way to read a credential or to change policy.

## Decision

### 1. A separate process over the existing wire

`ccsd-mcp` is its own binary and its own UID. It speaks MCP (JSON-RPC 2.0, one message per line on stdio) and talks to core over core's socket with wire messages that already exist. It adds no wire message, no journal record type and no refusal code. It holds no vault, no key and no policy.

It is off by default. Without `--enable-mcp` it exits 2 and reads nothing. It refuses to start as root or as any UID but `--mcp-uid`.

### 2. Three tools, no more

| Tool | Wire message | Result |
|---|---|---|
| `inspect_lease` | `ProviderLeasesRequest` (84) | state, local and provider expiry, granted scopes, non-revocable-copy flag. Never a handle or a credential: the wire has no field for one. |
| `request_session` | `SessionPrepare` (39) | the id of an inactive session that policy allowed. Delivery is always the CCSD proxy. The bridge makes the nonce. |
| `read_incident_report` | `IncidentReportRequest` (86) | incident rows without the keyed fingerprint. |

There is no tool for a secret value, key bytes, a policy change, a revoke, a vault write or a team approval. Tool inputs are typed and bounded, and an argument a tool does not name is refused before any call to core.

### 3. Core decides and audits as that peer

`ccsd --mcp-peer UID` lists the interface's UID (`Config::mcp_peers`). It may not also be an admin, a responder or a broker. For a listed UID core's gate (`Runtime::mcp_admit`, in front of the daemon's dispatch) admits the three messages above and refuses every other message `Unauthorized`. It refuses `SessionPrepare` with file delivery, because the caller is an agent and a file puts a secret on disk. It writes one signed audit record per call, allowed or refused (`McpCall`, audit action 31). The record's principal is the peer's kernel UID and its `detail` is the digest of a fixed domain and the message type, so it holds no argument. When the record cannot be written the call is refused. A session request is also decided by policy and audited as a `SessionPrepare` for that UID.

The bridge's own checks are a first layer. Core's gate is the boundary: a defect in the bridge does not widen what core answers this UID.

### 4. Output is bounded and scanned

Only allow-listed typed fields are rendered. A list carries at most 50 rows and says when it was cut. A result text over 16 KiB is withheld. Every result, and every error text, is scanned with the reviewed vendor patterns and the entropy rule of `ccsd-scanner`. A match or a scan that could not complete replaces the result with a short error that names no content. A request line over 64 KiB ends the session.

## Consequences

* A lease record cannot carry a credential on the wire, so the scan is a second layer. It does not claim to catch a secret of an unknown shape and low entropy that a provider put in a scope name.
* One more UID to provision, and one more audit action to verify.
* No MCP client from a vendor was run. The MCP revision is the 2024-11-05 shape, answered with the client's own `protocolVersion` string.

## Validation

`src/mcp_tests.rs`: allowed tool, refused tool, an oversize result, a UID that core refuses beyond the three calls, a secret planted in a lease record that never appears, and the defeat runs (redaction off shows the planted secret, gate off shows the interface UID reaching key creation). `tests/mcp_process.rs`: off by default, wrong UID refused, stdio served.
