# Evidence and validation

Review source commit: `772fafd645b4159331624663b1fd301c2dbf979f`. The workflow release binary reports `c62f72c`; this review does not promote or rebuild that binary. Only files under this review directory were added.

## Directly inspected implementation anchors

| Observation | Source | Consequence |
|---|---|---|
| v2 SubmitRun emits five fabricated output events and success | `crates/flowd-proto-grpc/src/lib.rs:516` | Real service/executor integration is a release criterion |
| Admission checks idempotency under a read lock, then later takes its mutation lock | `crates/flowd-proto-grpc/src/durable.rs:1252` and `:1315` | Recheck deduplication, live authority and one-action consumption under the admission mutation lock |
| Operation, idempotency and consumed-session records are separate writes; consumed-session write errors are discarded | `crates/flowd-proto-grpc/src/durable.rs:1421` | Canonical admission record and derived indexes avoid a multi-file partial commit |
| Parent directory open/sync errors are ignored | `crates/flowd-proto-grpc/src/durable/types.rs:280` | Durability acknowledgment must propagate failure and enter recovery when commit outcome is uncertain |
| CI workflow documents shared workspace and one slot for the sequence | `crates/ci/src/workflow.rs:26` | Parallelize jobs without changing legacy step workspace semantics |
| Flow YAML currently rejects unknown fields and has no version envelope | `crates/flow/src/parse.rs:7` | Introduce version-aware readers before committing new executable syntax |

These are code observations, not newly executed exploit reproductions. The admission lock layout motivates a concurrent-same-key test: two callers released from a barrier must receive the same operation ID with one effect, even if both observed the key absent before either acquired the write lock. Repeat for two different keys sharing one-action authority and for revocation racing admission.

The legacy architecture documents contain both historical and adoption-era decisions. This review gives precedence to dated amendments and adoption sections when identifying the desired contract; it does not equate those documents with shipped behavior.

The running suite has also passed `server::tests::a_disconnecting_run_client_is_not_cancelled_the_run_completes`. This supports the corrected disconnect interpretation in artifact 02: completion after disconnection is intentional current behavior. The remaining v2 work concerns durable recovery, explicit cancellation and independently bounded execution.

## Artifact verification

- All relative Markdown file targets resolve. Anchor rendering was not automatically validated.
- `git diff --check` passed; a direct whitespace scan of the added untracked files also passed.
- `env -u FORGECTL_AGENT cargo fmt --all -- --check`: passed.
- `env -u FORGECTL_AGENT cargo clippy --workspace --all-targets -- -D warnings`: passed.
- `env -u FORGECTL_AGENT cargo test --workspace`: passed, exit 0. The seven explicitly ignored real-agent/container tests in `workctl/tests/e2e_opencode.rs` remained ignored; this is not a production-agent qualification run.

The proposed acceptance cases throughout these notes have not been implemented or executed as part of this documentation task. Existing repository gates cannot establish those future guarantees.
