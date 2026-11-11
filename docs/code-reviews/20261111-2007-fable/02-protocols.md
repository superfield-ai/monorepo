# Protocols

Question: is the protocol as simple as it could be?

Answer: each core is small. The surface around each core is larger than its callers need. The duplicate mechanisms are where the security findings come from.

The owner's question says "the protocol". The repository has no single protocol. It has eleven. This chapter counts each one and joins the simplicity sections of chapters 3 to 7.

## Inventory

| Protocol                   | Where                                  | Size                                                                   | Live caller today             | Chapter |
| -------------------------- | -------------------------------------- | ---------------------------------------------------------------------- | ----------------------------- | ------- |
| Platform claim and pairing | `platform/src/claims.rs`, `pairing.rs` | Two POSTs and two signatures for a first claim. 12 challenge contexts. | Yes                           | 3       |
| Platform HTTP API          | `platform/src/edge.rs`                 | About 110 routes                                                       | Yes                           | 3       |
| Platform API to worker     | `platform/src/worker.rs`               | About 95 operations, two encodings                                     | Yes                           | 3       |
| Melt QUIC frames           | `melt/crates/melt-quic`                | Two frame types, one state per stream                                  | Yes                           | 4       |
| Melt queue API             | `melt/crates/melt-queue/src/api.rs`    | 21 operations                                                          | Yes                           | 4       |
| Melt flow steps            | `melt/crates/melt-flow`                | `Batch` and `Items` requests, four reply kinds                         | Not from Platform             | 4       |
| flowd v1                   | `ctl/crates/flowd-protocol`, `uds`     | 9 request kinds on a unix socket                                       | One kind, `gate`              | 5       |
| flowd v2                   | `ctl/crates/flowd-proto-grpc`          | 3 services, 24 RPCs, 74 messages                                       | None while the loop is paused | 5       |
| flowd HTTP prototype       | `ctl/crates/flowd-proto-http`          | 469 lines, excluded from the workspace                                 | None                          | 5       |
| FastEnv wire               | `crates/fastenv/src/wire_server.rs`    | Three sockets, two versions, 37 verbs, ten lifecycle states            | Version 1 only                | 6       |
| CCSD                       | `ccsd/crates/protocol`                 | One socket, one framing, 52 message types, one version                 | Key operations                | 6       |
| Chord                      | `chord/`                               | 7 framework frames, 14 studio frames, 5 capabilities, 215-line schema  | The Rust server, in tests     | 7       |

Blueprint's engine also serves the OpenAI and Anthropic request formats. Those are vendor protocols, not Superfield's.

## What is already minimal

- **The claim handshake.** Two requests, two signatures, bindings checked before signatures. Nothing to remove.
- **Melt QUIC frames.** Two frame types. The only redundancy is a version byte that repeats the ALPN version.
- **CCSD.** One wire. The "prototype control wire" is message types 32 to 74 on the same frames, not a second transport.
- **Chord core.** Seven framework frames and one version.
- **The plan store.** One file format, one lock.

## Two readers for one message

This is the main finding of the chapter. A protocol is not simple when two components parse the same message with different rules. Four findings share this cause.

| Message            | Reader one                                                                | Reader two                                       | Result                                 |
| ------------------ | ------------------------------------------------------------------------- | ------------------------------------------------ | -------------------------------------- |
| HTTP path          | The auth layer matches the raw string                                     | The router trims slashes first                   | The token mint finding (MELT-N-1), P1  |
| FastEnv verb       | The grant gate reads `body.op` first                                      | The server reads `query` first                   | The verb finding (FENV-N-1), P1        |
| flowd gate request | The v2 handler holds a session                                            | It rebuilds a v1 request without the session     | The uid 0 audit finding (CTL-N-7), P2  |
| Chord join role    | web-reference knows the role from the session and hands it to the browser | The Rust Chord server binds what the join claims | The browser role finding (SUITE-4), P2 |

The remedy is the same each time: one function turns the message into its canonical form, and every layer calls it.

## Two mechanisms for one job

Each row is a place where one mechanism can go without losing a guarantee.

| Job                           | Mechanisms today                                                                      | Keep                                              |
| ----------------------------- | ------------------------------------------------------------------------------------- | ------------------------------------------------- |
| Gate decision                 | flowd v1 socket, flowd v2 gRPC, HTTP prototype                                        | One. Only v1 `gate` has a caller.                 |
| Ending a request              | The dispatcher, and seven caller-as-executor routes                                   | The dispatcher                                    |
| HTTP permission in Melt       | Roles from an unsigned cookie, and token scopes                                       | Scopes                                            |
| Bearer check in Melt          | A bare `Verifier`, and the `Authenticator` with revocation                            | The `Authenticator`                               |
| Flow request                  | `StepRequest::Batch`, and `Items` with one id                                         | `Items`                                           |
| Worker scope in the queue API | Four scope fields on every call, and the certificate binding                          | The certificate binding                           |
| Chord server                  | Rust, and TypeScript. The contract names TypeScript the reference. CI runs only Rust. | Rust, with the contract updated                   |
| Chord contract                | Four byte-identical copies, three validators, two pin verifiers                       | One copy, one validator                           |
| Vamp                          | Rust, and TypeScript with a ranking judge                                             | Rust, after it validates the schema               |
| FastEnv socket                | Version 0 with no token, and version 1                                                | Version 1                                         |
| HTTP stack                    | hyper, `tiny_http`, `ureq`                                                            | An owner decision. `ureq` has no decision record. |
| Trace context parser          | Three                                                                                 | One                                               |
| Length-prefix reader          | CCSD's, and the FastEnv relay's                                                       | One shared bounded reader                         |
| Peer-credential check         | CCSD's `peercred`, and FastEnv's                                                      | One crate                                         |
| Platform worker encoding      | JSON with base64 artifacts, and streaming for Git on the same link                    | Streaming                                         |

One shared framing crate for the whole suite is not recommended. The transports differ: QUIC streams, unix sockets, WebSocket text. The two merges in the last rows are the real ones.

## Dead surface

These have no caller. Each can be deleted today.

- **Platform:** three worker operations (`usage.enqueue`, `ledger.totals`, `billing.admit`), the `provision` and `revoke` branches, six route aliases, the open recovery-key status route, and body tenant fields that exist only for the defeat build.
- **Melt:** the frame version byte, the capability check in `melt-ui` that the named-grant fix made dead, and the cookie roles path.
- **ctl:** `ctl/crates/flowd-proto-http`, five `unimplemented` RPCs, the dead `SubmitRun` branch, and one of the two `PROTOCOL_VERSION` constants. Four planner commands (`adopt-merged`, `set-ci`, `set-default-branch`, `import`) need not go to flowd at all.
- **FastEnv:** ten gate verb names with no server, `delegate_token`, `revoke_token`, and the four version 0 verbs.
- **Chord:** the ignored `session` field on ops, four operator-console keys in `state`, and `surface.promote`, which has no wire operation and always fails.
- **Blueprint:** the Anthropic adapter (254 lines), unless a named customer needs it.

## Specified but not enforced

A protocol document that says more than the code enforces is a second kind of complexity. The reader must learn which half is real.

- `chord/frames.md` claims byte-compatibility between the two servers. Three behaviours differ. It lists 15 MUST items. None has a pinned vector.
- `platform/docs/onboarding.md` requires rate limits on pairing. None is built.
- `platform/docs/onboarding.md` says rotation is one transaction. It is three statements.
- FastEnv's gate table names `attest` as both a mutation and a read.
- `ccsd` accepts a signature on `PolicyApply` and discards it.
- The Melt manifest has no version field.

## Recommendation

Do the deletions before the next feature in each product. Each deletion removes code and removes a finding. Three of them close a P1 with no new logic: the caller-as-executor routes, the second verb reader, and the second path reader.

In one sentence: the protocol cores are near minimal, and the simplest next step is to delete the second reader and the second mechanism wherever this chapter lists two.
