# FastEnv and CCSD

Reviewed revision: `d7a479d2` (main, 11 November 2026). Scope: `crates/fastenv`, `ccsd/crates/*`, `ccsd/docs`. Nothing was built or run. Every claim comes from reading source. Paths are relative to the repository root. `F/` is `crates/fastenv/src/`. `C/` is `ccsd/crates/core/src/`.

## Verdict

1. The version 1 wire server, the socket grant, the journal, the watchdog and the CCSD frame decoder are careful code. The live callers use them. About a fifth of FastEnv's source is the pre-redesign stack that no live caller reaches.
2. The Stage 4 exit is not met. Every test that runs a real job in real namespaces is listed in `ci/not-run-in-ci.tsv`. The durable `fastenv serve` cannot issue a token to Platform.
3. Three new P1 findings sit on the live version 1 path: the gate authorizes one verb while the server runs another, `stop` frees capacity without confirming cleanup, and every egress slot dies 30 seconds after `prepare`.
4. CCSD's agent keys live in memory only. A daemon restart destroys every claimed identity. The strategy table does not say so.
5. The three findings of 2 November in this area are fixed at the sites that review cited.

## Strategic goals grading

Grades: **proven** means an executing test in the `ci` gate drives the real code. **unproven** means the code exists, with its real-kernel test listed in `ci/not-run-in-ci.tsv` or absent. **stub** means a placeholder or a refusal stands in. **absent** means no code.

Facts that apply to every FastEnv row:

- 44 FastEnv tests are in `ci/not-run-in-ci.tsv`. They are every `grant_host_*` test, the setns joiner test and three seccomp tests (`ci/not-run-in-ci.tsv:38-63`, `:213-216`). These are the only tests that run a job in a real user, mount, PID and network namespace.
- Platform, ctl and CCSD reach FastEnv only through the version 1 socket. Melt also links the library. No caller outside the crate uses the version 0 verbs `fork`, `exec`, `diff`, `du`.
- The crate holds 151,629 lines of Rust: 97,396 in `src` modules, 52,093 in `tests`. The strategy table says "about 125k".

| Goal (source)                                                            | Grade                      | Evidence                                                                                                                                                                                                                                                                                                                                   |
| ------------------------------------------------------------------------ | -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| FastEnv is always rootless (strategy section 5, Stage 4)                 | unproven                   | The version 1 path refuses host root and maps one identity (`F/launcher/mapping.rs:6`). The grant-tier tests that show it are not run in CI. The pre-redesign Firecracker, `crun` and BPF code still ships in the same binary (`F/host_control_plane.rs`, `F/container_runtime.rs:144`, `F/host_ebpf.rs`).                                 |
| Host grant, refused by name on a host without it (OD-5)                  | unproven                   | `fastenv probe`, `doctor` and `exec` check a root-owned launcher (`F/grant.rs:123-129`). The version 1 server takes any launcher path the operator file names, with no ownership check (`F/wire_serve.rs:284-288`). The throwaway server builds its own launcher and never consults the granted path (`F/throwaway.rs:424`).               |
| Docker and FastEnv mutually exclusive, run record names the one used     | not graded here            | The selection lives in `ctl/crates/core/src/ci_backend.rs`. It belongs to the ctl chapter.                                                                                                                                                                                                                                                 |
| Expose `fork`, `exec`, `diff`, `du` behind a service seam Platform calls | proven, with no caller     | `F/service.rs` serves the four verbs. Platform does not call them. Platform calls `create`, `prepare`, `activate`, `stop`, `remove` on the version 1 wire through `melt_runtime::native_job` (`platform/src/task_executor.rs:1026`). The goal text is stale.                                                                               |
| Replace the placeholder eBPF program                                     | stub, by decision          | The guest program is still two instructions that return zero (`F/guest_ebpf.rs:144-151`). The only caller is the guest test harness. The plan marks `fastenv-ebpf-program` wontfix. PRD rule N-4 says core FastEnv never loads BPF (`crates/fastenv/docs/prd.md:318`).                                                                     |
| An isolated task completes (Stage 4 exit, M6)                            | unproven                   | Platform's executor says it observed no real container, no real FastEnv server and no real task image (`platform/src/task_executor.rs:35`). A task with egress also hits the 30 second slot finding (FENV-N-3).                                                                                                                            |
| An isolated task expires (Stage 4 exit, M6)                              | proven at the fixture tier | The watchdog is a separate process with durable enrollment (`F/watchdog.rs:895-950`). `tests/runtime_watchdog.rs` and `tests/throwaway_watchdog.rs` run it against a fixture cgroup host.                                                                                                                                                  |
| A task cannot reach another project (Stage 4 exit, M6)                   | unproven                   | Network: loopback-only namespace plus an operator-declared relay. Files: a hash of the principal keys each store (`F/agent_volume_wire.rs:106`). Wire: token, pinned sender, scope. The grant-tier proof is not in CI. Findings FENV-N-1 and FENV-N-6 are holes in it.                                                                     |
| Platform can hold a FastEnv token for a durable server                   | absent                     | The server enrolls nobody (`F/wire_serve.rs:14-15`). Only the throwaway server and the watcher command issue tokens (`F/throwaway.rs:903-907`, `F/watcher_token.rs:245-250`). A token lasts 15 minutes by default and 60 at most (`F/socket_grant.rs:78-80`). No controller renewal exists.                                                |
| Deployment tier "marked implemented" (strategy section 2)                | proven, with no caller     | `F/deployment.rs` and `fastenv up` run. Melt deploys through the version 1 wire instead. `crates/fastenv/docs/migration-note.md` now calls itself a pre-redesign record.                                                                                                                                                                   |
| Firecracker VM per org (optional tier)                                   | stub                       | Platform records that no real org VM was observed (`platform/src/acceptance.rs:339`).                                                                                                                                                                                                                                                      |
| CCSD ships the socket protocol and key create, sign, inspect (Stage 2)   | proven                     | `ccsd/crates/protocol/src/lib.rs:1402-1424`, `C/keys.rs`, `ccsd/crates/core/tests/socket_protocol.rs`.                                                                                                                                                                                                                                     |
| The shipped `ccsd` binary answers control messages `Unavailable`         | no longer true             | Since 6 November the binary attaches a runtime when started with `--store` (`C/bin/ccsd.rs:13-14`). Without `--store` it still answers `Unavailable`. The strategy row is stale.                                                                                                                                                           |
| Leases                                                                   | proven on a developer host | Session and lease state are served by the binary with `--store` (`C/daemon.rs:454-708`, `ccsd/crates/core/tests/daemon_runtime.rs`). The docs call the evidence development-host only.                                                                                                                                                     |
| Execution proxy                                                          | unproven                   | `C/proxy.rs` is a library with transport tests. No binary in `C/bin/` starts it.                                                                                                                                                                                                                                                           |
| Provider adapters                                                        | stub                       | The contract and validator exist. No real provider wire adapter exists (`C/provider.rs:20-24`). The one real broker is the Postgres static-key broker (`C/pg_broker.rs`).                                                                                                                                                                  |
| Leak monitor                                                             | unproven                   | A library. The binary starts no monitor. Finding CCSD-N-2 is a hole in it.                                                                                                                                                                                                                                                                 |
| CCSD-backed identity in Platform (Stage 2 item 4, M1)                    | true only until a restart  | `sf` creates and signs with a CCSD key (`platform/src/bin/sf/main.rs:70`). The release manifest is signed with an operator PEM key (`platform/src/release.rs:16-17`). The CCSD key store is a map in memory (`C/keys.rs:11-13`, `C/daemon.rs:162`). A restart loses every key. `sf` then falls back to the recovery key held outside CCSD. |
| CCSD milestones M0 to M6 (`ccsd/docs/plan.md`)                           | not complete               | The plan's own table still reads "not started" for every milestone. The paragraphs above it describe shipped pieces of M1, M2 and M4.                                                                                                                                                                                                      |

### How much of FastEnv do live callers reach?

Three callers exist: Platform's task and deploy executors, ctl's native sandbox, and Melt's runtime. CCSD is a fourth client for three watcher verbs. All four speak version 1.

Twenty-eight modules are reachable only from the `fastenv` command line or from tests: `fork`, `exec`, `diff`, `du`, `discard`, `gc`, `boundary`, `bench`, `doctor`, `ci_executor`, `ci_import`, `ci_gate`, `manifest`, `deployment`, `container_runtime`, `host_control_plane`, `host_ebpf`, `guest_ebpf`, `guest_harness`, `registry`, `build_base`, `export_patch`, `mount_path`, `parity_check`, `e2e_smoke`, `privileged_harness`, `security_regression`, `efficiency`. They total 20,955 lines, which is 22 percent of `src`. The PRD calls their mechanisms redesign-pending. One of them is used by the loop: the `fast` gate runs `fastenv lint-manifest`. The version 1 server borrows a type or a helper from three of them (`F/quota.rs:44`, `:154`, `F/launcher/health.rs:2`). I counted a module as live only when a live caller runs its logic.

A further 12,197 lines are the conformance harness and the optional Docker backend (`F/conformance`, `F/docker`). They are test support compiled into the library.

The version 1 core that callers use is roughly 60,000 lines of `src`. That size is explained by what it holds: a journal, an admission ledger, a relay, a watchdog, a log pipeline, nesting and a layer cache. I found no dead verb inside it except the two token verbs named below.

## Protocol simplicity

### FastEnv

Counts on the version 1 socket:

- Versions: two. Version 0 is ungated JSON lines on its own socket. Version 1 is negotiated by `hello`.
- Sockets opened by one `fastenv serve`: three. The version 0 socket is always bound (`F/main.rs:420-425`). The version 1 socket and the operator socket are bound when the operator file is given (`F/main.rs:439-445`).
- Served verbs: 37. Seven mutations (`F/wire_server.rs:149-151`). Five controller verbs (`F/reservations.rs:74-80`). Five nesting mutations. Seventeen queries. `hello`. Two token verbs handled by the gate (`F/socket_grant.rs:1797-1798`).
- Verb names in the gate's tables: 47 (`F/socket_grant.rs:1015-1075`). Ten of them have no server on this socket: `fork`, `pull`, `bind_resource`, `register_mount`, `signal`, `gc`, `list`, `adopt`, `diff`, `du`.
- Dispatch keys: five. The server picks a handler from `hello`, then `query`, then `body.op` for controllers, then `body.op` for nesting, then the typed envelope (`F/wire_server.rs:1337-1397`). The gate reads `op`, then `body.op`, then `query` (`F/socket_grant.rs:1497-1498`, `:1286-1312`). The two orders differ. That difference is finding FENV-N-1.
- Lifecycle states: ten (`F/backend.rs:560-571`).
- Frame types: five inside FastEnv alone. Version 0 JSON lines with no bound. Version 1 JSON lines with per-line kernel credentials and a 1 MiB bound. Relay frames with a 4-byte length and a 4 KiB bound (`F/relay.rs:111`, `:1172`). The operator socket with one 4 KiB line (`F/watcher_token.rs:66`). The org VM channel with counted HMAC frames (`F/org_vm_guest.rs:20`).

Verbs with no caller outside the crate: `delegate_token`, `revoke_token`, and the four version 0 verbs. The typed `Mutation` enum also defines `pull` and `signal`, which the server refuses (`F/backend.rs:310-325`).

What can go without losing a guarantee:

1. Delete the version 0 socket from `fastenv serve`. It has no caller, no token, and no line bound (`F/service.rs:407-409`). This removes one socket and the ungated path.
2. Make the gate and the server share one function that names the verb of a line. Refuse a line that carries more than one of `op`, `body`, `query`, `hello`. This closes FENV-N-1 and removes four of the five dispatch keys from the reader's head.
3. Drop the ten unserved names from the gate tables. A name that no server serves can only be granted by mistake.
4. Remove `delegate_token` and `revoke_token` until a caller exists, with the `delegate` flag and the ancestry chain they need. This is about 150 lines of the most delicate code in the gate.
5. Move the 28 command-line-only modules behind a cargo feature or out of the crate. The live server then compiles without Firecracker, `crun` and BPF loading code.

### CCSD

One socket, one framing, 52 message types (`ccsd/crates/protocol/src/lib.rs:261-316`), one version. The "prototype control wire" is not a second wire. It is types 32 to 74 on the same frames, dispatched by the same loop (`C/daemon.rs:288`). Authority is the kernel UID of the connection for every type.

The cost is breadth, not layering. Fifty-two types serve seven concerns: keys, policy, vault, sessions, proxy, database broker, watcher. Request and reply pairs are implied by a table in a doc comment. Nothing in the type system ties a reply type to its request.

What can go: `PolicyApply` carries a signature field that the daemon drops (finding CCSD-N-5). Either verify it or remove the field. `Message::ActivationReceipt` and `ActivationReceiptEnv` are never requests to the daemon. They are carried to FastEnv inside a JSON line as hex. They could be a separate small codec, which would let FastEnv stop linking the whole 52-type registry to decode two shapes.

### Four framings across the suite

| Wire              | Framing                                                 | Bound         | Peer identity                         |
| ----------------- | ------------------------------------------------------- | ------------- | ------------------------------------- |
| CCSD              | 4-byte length, deterministic CBOR array                 | 1 MiB         | `SO_PEERCRED` UID at connect          |
| FastEnv version 1 | JSON line                                               | 1 MiB         | Token plus per-line `SCM_CREDENTIALS` |
| FastEnv relay     | 4-byte length, JSON                                     | 4 KiB         | Inherited descriptor                  |
| melt-quic         | Binary head with a 2-byte operation length, then a body | 16 MiB        | Mutual TLS                            |
| flowd             | gRPC and HTTP over a unix socket                        | Per transport | Not reviewed here                     |

One shared crate would not serve all of them. The transports differ for a reason: QUIC streams, a unix socket with ancillary credentials, and inherited socket pairs. Two merges are real:

- CCSD and the FastEnv relay both hand-write "4-byte length, bounded body, deadline" readers (`C/daemon.rs:1263-1293`, `F/relay.rs:1172-1191`, `ccsd/crates/protocol/src/lib.rs:2135-2142`). One bounded length-prefix reader would replace three.
- CCSD and FastEnv both hand-write the `SO_PEERCRED` call (`ccsd/crates/peercred/src/lib.rs:34-62`, `F/socket_grant.rs:326-345`). FastEnv could use `ccsd-peercred`. CCSD could then adopt FastEnv's pidfd pinning, which its own docs name as missing.

FastEnv's choice of JSON for a security gate has a price. The gate must scan every key at every depth for host words (`F/socket_grant.rs:1147-1175`). A typed frame with unknown fields refused would need no scan. The typed `Envelope` already refuses unknown fields (`F/backend.rs:377`). The queries do not.

## Security findings

Each finding is labelled CONFIRMED when I traced the whole path by reading, or PLAUSIBLE when a guard elsewhere could not be ruled out. Nothing was executed.

### FastEnv

#### FENV-N-1 (P1, CONFIRMED): the gate authorizes one verb and the server runs another

- Evidence: the gate takes the verb from `body.op` whenever `body` is present (`F/socket_grant.rs:1285-1291`), or from a top-level `op` (`F/socket_grant.rs:1497-1503`). It checks that verb against the grant (`F/socket_grant.rs:1811-1817`). The server dispatches on `query` before it looks at `body` (`F/wire_server.rs:1340-1352`). The client's own `hello` line already mixes two keys (`F/backend.rs:1824`).
- Scenario: a caller holds a token that grants only `capabilities`. It sends `{"token":T,"body":{"op":"capabilities"},"query":"attest_snapshot"}`. The gate admits `capabilities`, which needs no scope. The server runs `attest_query`, which takes no principal (`F/wire_server.rs:1832`). The caller reads every credentialed incarnation of every principal. With `"query":"attest"` it reads another principal's activation nonce, process identity and cgroup (`F/attest_wire.rs:108-122`). With `"query":"present_receipt"` it replaces the receipt another principal's `activate` will verify (`F/activation.rs:675-677`).
- The same line shape runs `agent_volume_put` and `agent_volume_remove` for a token that holds only a read verb. Those stay inside the caller's own principal.
- Limits: the caller needs a valid token and a pinned process. The cross-principal reach needs a daemon with a CCSD issuer enrolled. Streams are safe, because the stream recheck parses the verb again (`F/socket_grant.rs:968-971`).
- Remedy: the server asks the gate which verb it admitted and dispatches on that value only.

#### FENV-N-2 (P1, CONFIRMED): `stop`, natural exit and `remove` free capacity without confirming cleanup

- Evidence: the cleanup fix of 2 November added `confirm_cleanup` with the comment "The one cleanup every release goes through" (`F/recovery.rs:137-141`). Three live paths do not go through it. `do_stop` drops the results of the kill and the directory removal, then releases the ledger and detaches volumes as `Proven` (`F/wire_server.rs:3140-3149`). `record_own_exit` sends the kill and releases at once with no wait (`F/wire_server.rs:3080-3084`). `do_remove` does the same (`F/wire_server.rs:3414-3418`).
- Scenario: a job's entrypoint exits while a child is still alive in the cgroup. `record_own_exit` writes `cgroup.kill`, which is asynchronous, then frees the memory, CPU and slot charge. The volumes detach as proven-over while the child may still write. A second job is admitted into capacity the first still holds. If the write to `cgroup.kill` fails, the state is permanent, with the journal saying `Exited`.
- This is the same root cause as the cleanup finding (PLAT-05), on the path every job takes.
- Remedy: call `confirm_cleanup` at these three sites and keep the charge on `Pending`, as `abandon_prepared` already does (`F/wire_server.rs:2415`).

#### FENV-N-3 (P1, CONFIRMED): every egress slot dies 30 seconds after `prepare`

- Evidence: `Relay::start` spawns one thread per egress slot during `prepare` (`F/relay.rs:2170-2178`, `F/wire_server.rs:2756-2757`). Each thread marks its slot used, then waits for the job's open frame with `FRAME_TIMEOUT`, which is 30 seconds (`F/relay.rs:118`, `:2448-2451`). A timeout returns for good (`F/relay.rs:2459-2462`). `read_exact_by` returns `TimedOut` when the deadline passes with no byte (`F/relay.rs:1117-1121`).
- Scenario: a task is prepared, then activated, then makes its first outbound connection 31 seconds after `prepare`. The agent writes an open frame that no thread reads. The connection fails after another 30 seconds. Every unopened slot is dead for the life of the job. A deployed service loses its database on the first reconnect.
- The agent side waits 86,400 seconds for the mirror case (`F/relay.rs:3407`), so the intent was a long wait.
- `tests/network_relay.rs` opens every connection at once, so no test crosses 30 seconds.
- This fails closed. It is a P1 because it breaks "an isolated task that completes" for any task with egress.
- Remedy: wait for the open with no deadline, bounded only by revocation and `close`.

#### FENV-N-4 (P2, PLAUSIBLE): a reset destination makes the relay pump spin a host core

- Evidence: when a read from the destination fails, the pump sets `b_open = false` and does not shut the job side (`F/relay.rs:1339`). The destination descriptor stays in the poll set with no events requested (`F/relay.rs:1260-1281`). No branch handles `POLLHUP` alone (`F/relay.rs:1372-1377`). The loop continues while the job side is open (`F/relay.rs:1243`).
- Scenario: a job connects to a declared endpoint that answers with a TCP reset, then keeps its own end open. `poll` returns at once on every turn. One daemon thread burns a core, outside the job's cgroup. The job can do this on all 64 slots.
- Not checked: I did not run it. The claim rests on Linux reporting `POLLHUP` for a closed TCP socket when no events are requested.
- Remedy: on a read error, shut the other side's write half and drop the descriptor from the poll set.

#### FENV-N-5 (P2, CONFIRMED): a relay revoke misses a connection that is being opened

- Evidence: `revoke` shuts only slots marked live (`F/relay.rs:3032-3040`, `:3118-3120`). A slot becomes live after the connect, which may take 5 seconds (`F/relay.rs:2699-2715`). The plain pump never reads the revoked flag (`F/relay.rs:1205-1207`). The policy-tightening plane calls `revoke` alone, then reports no residue if the flag is set (`F/tighten_planes.rs:97-106`).
- Scenario: an open is admitted. A tightening transaction revokes the relay during the connect. The slot is skipped. The connection then goes live and carries bytes until the job is stopped. The transaction reports the scope clean.
- Remedy: read the revoked flag again after `mark_live` and shut the pair if it is set.

#### FENV-N-6 (P2, PLAUSIBLE): agent volume read and append follow a symlink the job swaps in

- Evidence: the walk refuses symlinks with `symlink_metadata` (`F/agent_volume_wire.rs:734-741`). The read then opens by path, which follows links in every component (`F/agent_volume_wire.rs:600-601`, `:680-681`). An append at a non-zero offset opens by path after an lstat check (`F/agent_volume_wire.rs:496-499`). No frame checks that no incarnation holds the volume.
- Scenario: a job with the volume mounted renames a regular file and a symlink to a host file back and forth. A read lands between the walk and the open. The daemon returns the host file's bytes to the caller as `data_hex`. The file can be another tenant's volume or the daemon's state.
- Not checked: ctl reads only after the job ends (`ctl/crates/sandbox/src/native_agent_turn.rs`). The race needs a live writer. Finding FENV-N-2 can leave one.
- Remedy: open with `O_NOFOLLOW` through a descriptor walk from the volume root, and refuse the read frames while an incarnation holds the volume.

#### FENV-N-7 (P2, CONFIRMED): the version 0 disk limit fails open on any walk error

- Evidence: the limit check sums `walk_upper_bytes(p).unwrap_or(0)` (`F/exec.rs:572-575`). The walk returns an error on the first unreadable directory (`F/du.rs:270-271`).
- Scenario: a task fills `/workspace/d`, then runs `chmod 000 d`. The daemon has the same UID with no override capability. The walk fails. Usage reads zero. The disk limit never fires.
- The walk also counts only regular files (`F/du.rs:280-288`). A million empty directories count as zero bytes and zero inodes.
- Limits: this is the version 0 path, reached by `fastenv exec`, the version 0 socket and `ci_executor`. No caller outside the crate uses it.
- Remedy: treat a walk error as over the limit.

#### FENV-N-8 (P3, CONFIRMED): `fastenv serve` always opens an ungated, unbounded version 0 socket

- Evidence: `serve` binds the version 0 socket before it looks at the version 1 flags (`F/main.rs:420-425`) and serves it on the main thread (`F/main.rs:462`). The connection loop reads with `BufReader::lines` and checks no token and no peer (`F/service.rs:407-420`). The socket mode is set to 0600 after the bind (`F/service.rs:431-434`).
- Scenario: any process of the daemon's UID runs `exec` in any fork by name, with no grant and no journal. One long line with no newline grows the daemon's memory without limit.
- The service-seam document says the socket grant is "not wired to `fastenv serve`" for this socket (`crates/fastenv/docs/service-seam.md:314`). The absence of a line bound is not disclosed.
- Remedy: delete the socket, or serve it only behind `serve_gated`.

#### FENV-N-9 (P3, CONFIRMED): `kill_relay_agent` signals a raw PID

- Evidence: `libc::kill(pid, SIGKILL)` then `waitpid` with `WNOHANG` (`F/wire_server.rs:4599-4611`). The file's own rule says a process is signalled only through a pidfd (`F/wire_server.rs:61-63`).
- Scenario: latent. No launcher in the tree reports an agent PID today. The day one does, a reused PID receives `SIGKILL`.
- Remedy: pin the agent with the probe, as `signal_proven` does.

#### FENV-N-10 (P3, CONFIRMED): the gate's verb tables disagree with what the verbs do

- `attest` is listed as a mutation and as a read (`F/socket_grant.rs:1031`, `:1071`). The mutation test runs first, so a documented read is charged to the mutation budget.
- `agent_volume_create`, `agent_volume_put` and `agent_volume_remove` are listed as reads (`F/socket_grant.rs:1065-1067`). They change state and are never charged.
- A grant holds deployments and services as two sets (`F/socket_grant.rs:1416`). A token for the pairs (A, x) and (B, y) also passes for (A, y) and (B, x).
- Remedy: one table of verb, kind and scope rule. Store scope as pairs.

#### FENV-N-11 (P3, CONFIRMED): the token MAC is a hand-written HMAC

- Evidence: `F/socket_grant.rs:97-118` builds HMAC-SHA256 from `sha2` by hand. The same crate already uses the `hmac` crate for the org VM channel (`F/org_vm_guest.rs:40`).
- I read the code against the construction and found no error. It is a buy-versus-build breach on the one primitive that guards every request.
- Remedy: use `hmac::Hmac<Sha256>` and its constant-time verify.

### CCSD

#### CCSD-N-1 (P2, CONFIRMED): one allowed UID can exhaust the key store for every UID

- Evidence: the store holds at most 4,096 keys in total (`C/keys.rs:24`, `:56-58`). No message deletes a key. `KeyCreate` has no per-UID quota and no rate limit (`C/daemon.rs:290-293`). The daemon's header lists per-peer limits as not implemented (`C/daemon.rs:76`).
- Scenario: one allowed UID sends 4,096 `KeyCreate` frames. Every other UID's `KeyCreate` now answers `Unavailable`. The only cure is a restart, which destroys every key of every UID, because keys live in memory only (`C/keys.rs:11-13`). On the onboarding path each lost agent key needs the recovery flow.
- Remedy: a per-UID key quota, plus a `KeyDelete` message.

#### CCSD-N-2 (P2, CONFIRMED): the leak monitor never scans the last 4 KiB of a full batch

- Evidence: the source returns up to 4,096 overlap bytes plus a full 1 MiB range (`C/log_source.rs:854-865`). The scanner cuts its input to 1 MiB (`ccsd/crates/scanner/src/lib.rs:445-450`). The monitor acknowledges the cursor through the whole range (`C/monitor.rs:231-237`). The next pass sees those bytes only as overlap and drops any hit that lies wholly inside the overlap (`C/monitor.rs:331-336`).
- Scenario: a workload writes more than 1 MiB of log. A leased secret lands in the last 4 KiB of a 1 MiB window. No incident is stored. No lease is revoked. The truncation note reaches only the in-memory pass report (`C/monitor.rs:279`).
- Limits: the monitor is a library. The shipped binary starts none.
- Remedy: read a range of 1 MiB minus the overlap, or scan the whole buffer in two calls.

#### CCSD-N-3 (P2, CONFIRMED): a failed upstream attempt leaks an authorization slot for good

- Evidence: `forward_to_upstream` returns early on a connect error, a bad server name, a TLS error and a write error (`C/proxy.rs:828-839`, `:846-852`, `:857-869`). Only the fall-through path calls `end_with_core` (`C/proxy.rs:883`). Core removes a slot only on an end call or a failed reauthorization (`C/proxy_ops.rs:274`, `:313`, `:320`). Core refuses new work at 4,096 slots (`C/proxy_ops.rs:231`). The database broker shares the same map (`C/db_ops.rs:155`).
- Scenario: an upstream is down. 4,096 distinct requests fail to connect. Every later HTTP authorization and every new Postgres connection is refused `TooManyOpen` until the daemon restarts.
- Limits: the HTTP proxy is a library today. The Postgres broker it would starve is live.
- Remedy: end the request with core on every exit path, and prune slots when their session ends.

#### CCSD-N-4 (P2, PLAUSIBLE): the proxy sends the credential however long the upstream takes

- Evidence: the proxy keeps only the request hash from core's answer and drops the expiry (`C/proxy.rs:725-727`). The upstream connect and the TLS handshake have no timeout (`C/proxy.rs:828`, `:856`). The credential is written right after (`C/proxy.rs:867`). The reauthorization clock starts when copying starts (`C/proxy.rs:897`).
- Scenario: core authorizes a request for a short window. The upstream accepts slowly. A denial lands in core meanwhile. The proxy still writes the credential.
- Not checked: whether core's answer carries an expiry the proxy could use. I read only that the proxy keeps none.
- Remedy: bound connect and handshake by the authorization window, then reauthorize before the write.

#### CCSD-N-5 (P3, CONFIRMED): `PolicyApply` accepts a signature and never checks it

- Evidence: the daemon binds the field as `signature: _` (`C/daemon.rs:302-305`). `Runtime::apply_policy` takes no signature (`C/runtime.rs:1226`). `Policy::verify_signature` has no caller outside its own tests (`C/policy.rs:456`).
- Scenario: an administrator UID sends a policy with a wrong signature. The policy is applied. A client that signs believes the daemon verified.
- The architecture says signed policy bundles are not built (`ccsd/docs/architecture.md:159`). The accepted field is the defect.
- Remedy: refuse a frame that carries a signature until verification exists.

#### CCSD-N-6 (P3, CONFIRMED): inbound secrets are not wiped

- Evidence: the daemon wipes the encoding of every reply (`C/daemon.rs:1297`). It does not wipe the inbound payload buffer (`C/daemon.rs:1279-1283`). The decoder also re-encodes the whole payload to check canonical form and drops that copy unwiped (`ccsd/crates/protocol/src/lib.rs:1419-1421`, `:2062-2066`).
- Scenario: an administrator sends `SecretStore` or `VaultImport`. Two heap copies of the secret outlive the request.
- Remedy: hold the payload and the re-encoding in `Zeroizing`.

#### CCSD-N-7 (P3, PLAUSIBLE): `init_vault` can delete the KEK after the journal committed

- Evidence: a failed install after the journal commit returns `Unavailable` with no vault set (`C/custody.rs:294-299`). The caller then removes the KEK, with the comment "Nothing was committed" (`C/custody.rs:330-334`).
- Scenario: the rename of the vault file fails once. The journal says a vault exists. The KEK is gone. The roll-forward on the next start has no key.
- Not checked: whether the roll-forward can recover without the KEK.
- Remedy: remove the KEK only when the journal commit itself failed.

#### CCSD-N-8 (P3, PLAUSIBLE): an escaped secret that contains a space loses its attribution

- Evidence: a candidate run stops at a space, a quote or a colon (`ccsd/crates/scanner/src/normalize.rs:116-118`). Decoding runs on one candidate at a time (`ccsd/crates/scanner/src/normalize.rs:209-210`). The JSON arm for an escaped quote can therefore never see a quote inside a run (`ccsd/crates/scanner/src/normalize.rs:376`).
- Scenario: a registered PEM key is logged as a JSON string. The spaces in its header split the run. No decoded piece equals the secret. The lease is not revoked.
- Not checked: whether the vendor-pattern layer still raises an unattributed incident for the PEM header. That would freeze the source and revoke nothing.
- Remedy: apply JSON unescaping to the whole record before splitting into candidates.

### Attacks I tried that held

- **Peer identity on the FastEnv wire.** Each line carries kernel credentials. The sender is pinned by pidfd, then compared with the start time and cgroup the journal recorded (`F/socket_grant.rs:293-306`, `:867-883`). A passed descriptor delegates nothing.
- **PID reuse in kill paths.** `stop` and the watchdog signal only through a pidfd whose start time and cgroup match (`F/wire_server.rs:3191-3228`, `F/watchdog.rs:897-913`). The one exception is FENV-N-9.
- **Relay destination.** The job cannot name a host, port or address (`F/relay.rs:2513-2519`). The CONNECT head is bounded at 4 KiB with a deadline.
- **Layer extraction.** `..`, absolute paths, link escapes, whiteouts, devices and size bombs are refused (`F/layer_cache.rs:986-1186`). A second reader checked this file. I did not re-read it.
- **Cross-principal paths.** Stores are keyed by a hash of the principal (`F/agent_volume_wire.rs:106`).
- **CBOR decoding.** Length, depth, string size, duplicate keys, floats, tags and non-canonical encodings are refused (`ccsd/crates/protocol/src/lib.rs:1403-1421`, `:2070-2105`).
- **Sign-anything oracle.** `KeySign` prefixes `ccsd-proof-of-possession-v1\0` (`ccsd/crates/protocol/src/lib.rs:252`, `C/keys.rs:79-81`). The receipt uses a different prefix. Neither is a prefix of the other.
- **Journal.** The chain is verified on open. The file is held by an exclusive lock. A failed fsync poisons the journal (`C/journal.rs:787-836`, `:959-1027`). A second reader checked this file.
- **CCSD peer credentials.** UID and GID come from `SO_PEERCRED`. The PID is documented as advisory and is never used for a decision (`ccsd/crates/peercred/src/lib.rs:5-8`).

One design tension remains, with no finding. CCSD decides by kernel UID. Rootless FastEnv runs every job under one host UID (`F/launcher/mapping.rs:6`). UID cannot tell two FastEnv jobs apart. The activation receipt path does not depend on UID, which is the right answer. The static secret release path does (`ccsd/docs/plan.md`, 6 November note). It must never be offered to a FastEnv job.

## Status of the 2 November findings

- **The TLS-by-port finding (PLAT-01): fixed.** `plan_upstream` returns TLS on every port. Plaintext exists only behind a test feature toward loopback (`C/proxy.rs:801-811`).
- **The one-read-is-one-request finding (PLAT-03): fixed.** `read_head` loops to the blank line under a size cap and a deadline (`C/proxy.rs:237-262`).
- **The cleanup finding (PLAT-05): fixed at the four cited sites, not fixed elsewhere.** Recovery, deadline reconciliation, `abandon_prepared` and the watchdog now call `confirm_cleanup` (`F/recovery.rs:317`, `:457`, `F/wire_server.rs:4667`, `:2415`, `F/watchdog.rs:937-938`). `stop`, natural exit and `remove` do not. See FENV-N-2.

## What I did not check

- I ran nothing. Every CONFIRMED label means traced by reading.
- I did not read `F/ns/` (the launcher, 10,000 lines), the seccomp profile, Landlock rules or cgroup limit writes. Mount propagation and limit enforcement order rest on a second reader's summary of `F/ns/mod.rs:1082-1145`.
- I did not read `F/journal.rs`, `F/reservations.rs`, `F/quota/`, `F/log_pipeline.rs` or the nesting runtime.
- I did not read `C/runtime.rs` past `apply_policy`, `C/binding.rs`, `C/fastenv_watch.rs`, `C/broker_supervisor.rs` or `C/bin/ccsd-ctl.rs`.
- Vault file modes, AEAD nonces and binding were read by a second reader, who reported them sound (`C/seal.rs:201-250`, `C/vault.rs:165-177`). I did not re-read them.
- I did not check `ctl`'s backend selection, which holds the Docker and FastEnv exclusivity rule.
- I did not check DNS rebinding beyond a second reader's report that the relay connects to the address it checked (`F/relay.rs:2382-2402`). The relay does not filter loopback or metadata addresses for an `outside` endpoint. The service-seam document states that on purpose.
