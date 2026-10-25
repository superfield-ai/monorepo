# ADR 0009: Validated proxy request contract

**Status:** Proposed — parser and observer validation pending.
**Date:** 2026-10-02
**Scope:** [PRD P2/P10](../prd.md), [architecture §4](../architecture.md), [testing design A2 and E](../testing-design.md), adversarial finding [AR-04](../code-reviews/2026-09-28-adversarial-design-review.md).
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None

## Context

The proxy constrained destination, method and resource and replaced declared authentication fields, but no document said which bytes those decisions were made on or how the upstream message was produced. A hostile client could supply conflicting authority, duplicate authentication fields, conflicting framing, or encoded path separators so that policy approved one operation while the upstream saw another. Request smuggling from differing message interpretation is described in [RFC 9112 §11.2](https://www.rfc-editor.org/rfc/rfc9112.html#section-11.2); authority handling is specified in [RFC 9110 §7.2](https://www.rfc-editor.org/rfc/rfc9110.html#section-7.2).

## Decision

Authorization and upstream reconstruction both consume one **validated request object**. The original client bytes are never forwarded. The guard parses the child request once, into the object below, or rejects it. Any ambiguity is a rejection with a client-visible error and an audit event `rejected_ambiguous_request`; it is never resolved by guessing.

| Field | Source and validation |
|---|---|
| `authority` | Exactly one authority: for a CONNECT tunnel the tunnel target, which must equal the TLS SNI and the `Host` header; for absolute-form requests the request-target authority, which must equal `Host`. Any disagreement is rejected. Lowercased host, explicit port, no userinfo. Must be in the policy destination set after DNS resolution and address validation per architecture §4. |
| `method` | From a fixed per-adapter allowlist; unknown or extension methods are rejected. |
| `path` | Origin-form path only. Percent-decode unreserved characters only; reject encoded `/`, `\`, `?`, `#`, NUL, control characters, dot segments, empty segments where the adapter forbids them, and any remaining noncanonical encoding. Reject fragments. The decoded canonical path is what policy sees and what is sent. |
| `query` | Preserved byte-for-byte after validation of character set and length; policy may match whole parameters only if the adapter declares a query schema. |
| `headers` | Lowercased names, canonical whitespace. Reject any duplicate of `host`, `content-length`, `transfer-encoding`, `authorization`, `proxy-authorization`, `cookie`, and every adapter-declared authentication field. Reject obsolete line folding and any header the adapter marks forbidden. Hop-by-hop fields (`connection` and everything it names, `keep-alive`, `proxy-*`, `te`, `trailer`, `transfer-encoding`, `upgrade`) are removed, never forwarded. |
| `authentication` | Every client-supplied authentication field is stripped. The adapter declares exactly one injection location (header name, or a query parameter for providers that require it); the broker or guard writes the credential there and nowhere else. Any client-supplied value in a declared or undeclared authentication field is rejected, not overwritten, so a reflection of the child's own data cannot be mistaken for success. |
| `body` | Framing is `content-length` or chunked `transfer-encoding`, never both; both present is rejected. Chunked bodies are de-chunked and fully buffered; bodies above the adapter's size cap are rejected before any upstream connection. Trailers are rejected. The body is sent upstream with an explicit `content-length`. |
| `operation` | For adapters whose operation is selected inside the body (JSON-RPC method, GraphQL operation, SOAP action, form-encoded `action`), the adapter declares a bounded body selector. The guard parses only that selector with a bounded parser, binds the selected operation into the object, and policy authorizes that operation. Multiple or missing selected operations, batch arrays, and bodies the bounded parser cannot read are rejected. |
| `protocol` | The child speaks HTTP/1.1 to the guard. Upstream uses HTTP/1.1, or HTTP/2 only when the adapter declares it, reconstructing the message from the object in either case. `Upgrade`, `h2c`, WebSocket and CONNECT-within-tunnel are rejected unless an adapter declares streaming support with its own contract. |
| `redirects` | Never followed. A `3xx` from upstream is returned to the child without the credential; the child may issue a new request that is authorized on its own. |
| `response` | Upstream response headers are passed through after removing hop-by-hop fields; the credential never appears in guard diagnostics. Response-body reflection is a provider property that the adapter contract excludes per testing design §9.3. |

The object, its canonical hash, the policy decision, and the use-intent are journaled together, so the audit record names exactly the semantic operation that was sent. Core authorizes the object; the guard or static-key broker reconstructs from the same object instance after authorization. A difference between the authorized object and the sent message is a bug class the observer tests detect directly.

Streaming request bodies, request pipelining and persistent upstream connections across lease deadlines are deferred until an adapter needs them; each requires its own addition to this contract. Bounded request duration and stream termination at lease deadline remain as in architecture §4.

## Consequences and alternatives

The proxy becomes a full parser with a small, explicit grammar instead of a header rewriter. That costs compatibility with clients that depend on unusual framing, which fail with an actionable error. Rejected alternatives: forwarding original bytes after inspecting parsed fields; tolerant parsing with normalization; relying on an upstream library's own parser to agree with the policy parser; and following redirects with the credential attached.

## Validation

Owned by M2 for the proxy and by G-02 for each adapter. Raw-wire clients send: conflicting `Host`/SNI/tunnel authority; duplicate `content-length`; `content-length` with `transfer-encoding`; duplicate and client-supplied authentication fields; `%2F`, `%2e%2e`, `%00` and overlong encodings in the path; obsolete line folding; `Upgrade` and `Expect`; an oversized body; a JSON-RPC batch; and a forbidden body-selected operation. The independent upstream observer must see exactly the authorized semantic operation or no request. Keep a permitted success path in every run so that denying everything cannot pass. Fuzz the parser with bounded inputs as part of the M1 protocol fuzz smoke tests.

## Implementation status (25 October 2026)

This ADR stays Proposed. Implemented as libraries (`ccsd/crates/protocol/src/request.rs`, `ccsd/crates/core/src/proxy_ops.rs`, `ccsd/crates/core/src/broker.rs`) and proven only against scripted fixtures with a fake upstream and an in-process observer. Developer-host evidence, advisory. No real provider, no real credential and no TLS were used.

Covered: the validated request object with private fields, authority agreement (tunnel target, SNI, `Host`, absolute-form target), the method allowlist, canonical path and query rules, duplicate and client-supplied credential rejection, framing rules (both framings, trailers, size cap, pipelined bytes), the form-field operation selector (missing, multiple and forbidden operations), hop-by-hop removal, reconstruction from the object with one credential header, redirects returned unfollowed, and the object hash journaled inside the signed audit record before forwarding. The listed raw-wire cases run as `request::tests` in the protocol crate, and the observer cases as `proxy_tests` in the core crate. A permitted success path runs in every group so denying everything cannot pass. The defeat runs remove path validation, authority validation, framing validation, the policy destination check and the session checks, and each shows the unsafe variant forwarding to the planted target.

Not covered: TLS termination and the per-run CA, upstream certificate and server name validation, HTTP/2 upstream, JSON-RPC, GraphQL and SOAP selectors (a batch array is therefore not yet a test case), query-parameter injection, the object's wire encoding, an unbounded fuzz run (a 20,000-input deterministic mutation smoke test exists), and the live independent observer of an isolated sandbox. The "Disallowed encoded `\`" and overlong cases are covered by the path rules and a UTF-8 check. Two choices go beyond the table: `%25` is refused, and a missing port means 443.

## References

[ADR 0008](0008-brokered-static-credentials.md), [architecture §4](../architecture.md#4-credential-issuance-and-execution), [testing design §9](../testing-design.md#9-suite-e--isolated-agent-commands-without-key-disclosure), [RFC 9110](https://www.rfc-editor.org/rfc/rfc9110.html), [RFC 9112](https://www.rfc-editor.org/rfc/rfc9112.html), [review disposition](../code-reviews/2026-09-28-adversarial-design-review.md#current-disposition--2-october-2026).
