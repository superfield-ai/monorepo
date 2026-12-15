# ADR 0012: Static secrets released to the consuming peer

**Status:** Proposed. Records an owner decision of 6 November 2026. Library and prototype-wire evidence only.
**Date:** 2026-11-06
**Scope:** [PRD §4](../prd.md#4-secret-tiers), [architecture §3, §4 and §8](../architecture.md), [ADR 0004](0004-policy.md), [ADR 0005](0005-sealing-and-recovery.md), [ADR 0008](0008-brokered-static-credentials.md), [testing design A-DB](../testing-design.md), runtime chapter 7 (`docs/technical/runtime-architecture/07-credentials-ccsd.md`).
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None. Uses the Tier 0 weak path that ADR 0008 keeps for guard-side delivery of a static secret.

## Context

Owner decisions, 6 November 2026, in the owner's words: "passwords always come from credential managers. ccsd is our inhouse one." and "ideally we always use brokers. CCSD users have the option of having an environment variable be set up in the container, but that is a lower security option." A password never comes from a file or a mount, and never from an environment variable the app or a deploy spec sets. A broker is the default. The one environment path is the lower-security opt-in in "Environment delivery" below, which CCSD sets itself.

Melt apps need a database role password. Before this record the only path was a file: `melt init-host` wrote the password to a file, `melt deploy` mounted it, and the app read it. CCSD could hold such a password in its vault (`VaultImport`), but it released a vault value only to a configured static-key broker inside a bound session (ADR 0008). A database client is not an HTTP request a broker can inject into. Architecture §8 says a typed database broker that keeps the password out of the client is a separate future adapter, and that delivery to the consuming application "remains a weaker application mode". The testing design says the same: moving a password out of the environment does not hide it from the process that consumes it.

## Decision

CCSD stores named static secrets and releases each one, over its local socket, to the peer that consumes it. Message types 58 to 60 carry it (`ccsd/crates/protocol/src/lib.rs`).

| Type | Name | Body | Reply |
|---|---|---|---|
| 58 | `SecretStore` | `[owner_uid, path, secret]` | `VaultVersion` (37) |
| 59 | `SecretRelease` | `[path]` | `SecretReleased` |
| 60 | `SecretReleased` | `[path, version, secret]` | none |

Refusals are `RuntimeRefused` (126). Bodies are deterministic CBOR arrays in field order, like the other control messages. Both `secret` fields are `SecretBytes`, whose `Debug` output is `<redacted>`.

**Store.** Only a configured administrator stores a secret. It is held for one owner UID, the workload that will consume it, at Tier 0, under the reserved provider identity `ccsd-static-release`. The generic `VaultImport` refuses that identity, so a secret becomes releasable only through `SecretStore`. A path that already holds a broker's root keeps that meaning and `SecretStore` refuses it. The value is encrypted at rest in the existing vault: a random DEK per version, XChaCha20-Poly1305, and context-bound key wrapping under the software-sealed development KEK of ADR 0005. A new version crypto-erases the previous one. The commit is journaled with its signed audit record (action `SecretStore`) before the vault file is installed. The shipped command is `ccsd-ctl secret store --path PATH --owner-uid UID`, which reads the value once to its end of input, standard input from a pipe or what is typed up to Ctrl-D at a terminal, never from an argument, a file or the environment, and sends nothing before the whole input is read and checked ([architecture, "The operator's command"](../architecture.md#the-operators-command)). Since 14 December 2026 a second path makes an entry releasable: a sync import from another store ([ADR 0041](0041-operator-run-secret-sync-between-stores.md)), which an administrator runs, writes a `ccsd-static-release` Tier 0 entry for the owner UID the target administrator names, with the source's provenance in the sealed vault manifest. `SecretStore` refuses a path that has such provenance (`synced path refused for local store`), and a release of a synced path answers `unknown secret` after a restore until one sync succeeds at the new incarnation. Every refusal name above stays. `ccsd-ctl secret retire --path PATH` retires the active version of a static secret on any store.

**Release.** The body names only a path. The peer is the kernel UID of the connected socket. No field of the request can name another principal. Core releases the active version only when all of these hold, checked before decryption:

1. The store is in its normal state and the vault is ready.
2. No denial covers the peer's principal or the store (ADR 0010).
3. The entry exists, is a `ccsd-static-release` entry at Tier 0, and its owner is the peer.
4. Typed policy (ADR 0004) has an applicable `Allow` rule and no applicable `Deny` rule for action `Release`, the peer's UID, that exact path and Tier 0, and the effective constraints admit the `socket-release` delivery mode. Under a `Team` policy an applicable `Allow` rule must itself name it ("Tier and exposure"). `Release` is a separate selector value, so an `Authorize` rule for a proxy session never grants a release. A rule that bounds the upstream lifetime denies, because a static secret has no upstream lifetime to state (ADR 0008).

The release is journaled and audited (action `SecretRelease`, outcome `allowed_weak_path`) before the value is opened. If that record cannot be made durable, nothing is released. A refusal is audited too. Every store and release record carries in `detail` the SHA-256 of `ccsd-secret-name-v1\0` followed by the path, never the value.

**Refusal names.** A missing path, a broker's root and another owner's secret all answer `unknown secret`, as for every other vault call (architecture default 10). A policy refusal answers `unauthorized peer` followed by the policy denial. A standing denial answers `denied`.

**No other place.** Core never writes the value to a file, the environment or a log line. The vault and journal hold ciphertext and names. The daemon logs the refusal reason and never a frame body. Delivery is the reply frame only.

**Tier and exposure.** ADR 0008 keeps guard-side delivery of a static secret (`fd`, `memfd`, environment) as the development-only Tier 0 weak path with `weak_path=true`. A socket release puts the same plaintext in the consuming process, so it carries that path's label: Tier 0 only, `weak_path` in the audit outcome. The consuming peer holds a copy that local denial cannot recall. Rotation under ADR 0007 is the remedy, as for every static key. From 7 November 2026 (feature `melt-auth-admin-bootstrap-releases-only-a-hash`) until 30 November 2026 core also refused a socket release `DevelopmentOnly` unless the applied policy's mode was `Development`.

**Team policies, since 30 November 2026** (feature `ccsd-socket-release-in-team-mode`). The reason is carbonext's staging rule S-4 (carbonext-legal `docs/infra/staging.md`, rule 4): every application credential lives in CCSD, such as the Claude API key, the SharePoint credential, the queue API keys and the KMS master keys. None of these is a Postgres password, so no broker can keep it out of the workload, and staging must not run on a `Development` policy. The 7 November rule was decided from canon, not by the owner. Its reason was that the administrator's hash release gave the first-admin password a production route. No such route exists for an API key. Core decides by the policy's mode, before the value is opened:

- `Development`: effective constraints that admit `socket-release` grant it, an unbounded `delivery_modes` included.
- `Team`: only an applicable `Allow` rule whose own `delivery_modes` names `socket-release` grants it, and the effective constraints must still admit it. An `Allow` rule with unbounded `delivery_modes` grants nothing. A `constrain` rule that names the mode grants nothing, because such a rule never grants ([ADR 0004](0004-policy.md)). The refusal is `unauthorized peer: policy DeliveryMode`, audited by the name digest. A `Team` policy, and so that rule, takes an approval bundle of the roster's quorum ([ADR 0001](0001-approval-protocol.md)).

Core cannot tell secret kinds apart, so the paths of the rule that names `socket-release` bound what it releases.

A release under either mode keeps ADR 0008's Tier 0 weak-path label: Tier 0 only, journaled and audited `allowed_weak_path` before the value is opened. The environment opt-in below stays development-only.

### The administrator's hash release

Decided from canon, 7 November 2026 (feature `melt-auth-admin-bootstrap-releases-only-a-hash`; the owner delegates technical calls). A Melt app's first administrator needs a first password from CCSD (the owner decision above; `melt/docs/decisions.md`, 2026-11-07). The socket release gave it the plaintext, the Tier 0 weak path, so that bootstrap had no production route. The app stores only an Argon2id PHC string. So core derives that string and sends only it, the same shape as the SCRAM verifier release of [ADR 0013](0013-postgres-static-key-broker.md) step 10, and the plaintext never leaves core. `ccsd/crates/core/src/password_hash.rs` holds it.

**Store.** An administrator imports the password with `ccsd-ctl vault import --provider ccsd-password-hash`, for the app's UID, at the tier policy names (Tier 1 in production). `ccsd-password-hash` is a reserved provider identity: no broker is served such an entry, and the static release, the environment release and the SCRAM verifier release refuse it as `unknown secret`, whatever the configuration names. Its hash is the only form in which it leaves core. Since 15 December 2026 `ccsd-ctl secret sync` also copies a Tier 1 `ccsd-password-hash` entry to another store ([ADR 0041](0041-operator-run-secret-sync-between-stores.md), amendment of that date). The password travels sealed from core to core, never through `ccsd-ctl` in the clear, and the target holds it at Tier 1 under the same provider, so its hash stays its only release there too.

**Release.** `PasswordHashRelease` (wire type 73, answered by `PasswordHashReleased`, type 74) names only a path. Core releases only when the store is normal and the vault ready, no denial covers the peer or the store, the entry is a `ccsd-password-hash` entry owned by the peer's kernel UID, and typed policy has an applicable `Allow` rule and no applicable `Deny` rule for action `Release`, that UID, that exact path and the entry's tier, whose effective constraints name the new delivery mode `Argon2idHash` (policy tag 6, `argon2id-hash` in `ccsd-ctl`) explicitly. An unbounded rule, a `socket-release` rule and an `environment` rule grant nothing.

**Hash.** Argon2id version 19 at 64 MiB, 3 passes and 1 lane, Melt's default cost and above the OWASP floor Melt refuses to store below, with a fresh 16-byte salt per release, from the bought `argon2` crate Melt already links ("Buy versus build", step 1). The opened password is zeroized as soon as the hash exists, and the hash runs after the runtime's lock is released.

**Audit and exposure.** Each release and refusal is audited as `PasswordHashRelease` (audit action 27), with the name digest in `detail`, never the password or the hash, and the release record is durable before the password is opened. A release is `allowed`, not `allowed_weak_path`: no plaintext reaches the peer, so it is not development-only. A holder of the hash can guess offline at Argon2id's cost per guess, which a long random password defeats, and cannot sign in without a guess. The app flags the password must-rotate, so the copy in CCSD stops working at the first sign-in.

### Environment delivery, the lower-security opt-in

The owner's second decision lets a CCSD user have the secret set as an environment variable in the workload's container. It is lower security than a broker and than a socket release, and it is never the default. `ccsd/crates/core/src/env_release.rs` holds it.

**Opt-in per rule.** A new delivery mode, `Environment` (policy tag 4), is the opt-in. Core releases for the environment only when typed policy has an applicable `Allow` rule and no applicable `Deny` rule for action `Release`, the UID, that exact path and Tier 0, and the effective constraints name `Environment`. Unlike every other mode, an unbounded `delivery_modes` does not admit it, and a `SocketRelease` rule does not either. A `Constrain` rule that drops the mode takes the opt-in away. Without it the refusal is `unauthorized peer: policy DeliveryMode`.

**One workload, at activation.** `Runtime::release_static_secret_env(uid, session, name, path)` serves only a session of that UID that the lifecycle watcher bound to the exact prepared incarnation, live, undenied and at the current policy epoch. An unbound session answers `Replay`. `Watcher::bind_with_env` binds, then releases each variable, and returns the receipt with an `EnvRelease` naming the receipt's incarnation and activation nonce. Any refusal returns no receipt, so the workload never activates. The runtime sets the variables in that incarnation's barrier release, after it consumed the receipt, and refuses them for any other incarnation (runtime chapter 7, "Environment delivery, the lower-security opt-in").

**On the wire** (7 November 2026, feature `ccsd-env-release-wire-message`). A caller asks with `WatcherSessionBindEnv` (wire type 72), naming variables and secret paths, never values. The daemon's watcher binds, core releases each variable as above, and the daemon presents the receipt and the variables to its enrolled fastenv as one `ActivationReceiptEnv` (type 71) in fastenv's `present_receipt` frame. The caller gets `ControlOk`. The value goes from core to the runtime that sets it, and nowhere else.

**Development only.** ADR 0008 keeps environment delivery of a static secret a development-only Tier 0 weak path. Core refuses the release `DevelopmentOnly` unless the applied policy's mode is `Development`, and audits the refusal by name digest.

**Names.** A variable name is `[A-Z_][A-Z0-9_]*`, at most 128 bytes, and never `LD_*`, `PATH` or `HOME`, so a secret cannot redirect what the workload executes. A value with a NUL byte is refused. One name appears once per bind.

**Audit and exposure.** Each release and refusal is audited as `SecretRelease`, with the session id and in `detail` the same name digest, never the value. A release is `allowed_weak_path`, journaled before the value is opened. The exposure record is `ENV_EXPOSURE`: the value is in the process environment from activation to exit, readable by the workload, its children and anyone who can read its `/proc` environ or inspect the container. No denial recalls a copy; rotation is the remedy. This is the environment form of the Tier 0 weak path of ADR 0008, so it is Tier 0 only.

## Consequences and alternatives

Melt apps can take a database password from CCSD instead of a file or the environment, which the owner decision requires. The password still sits in the app's memory. That is unavoidable for a client that authenticates with it. A compromised app can copy it, and a compromised peer UID can ask for any secret policy grants it.

Alternatives rejected:

- A file or a mount written by CCSD: the owner decision excludes it.
- Release by name to any allowed socket peer: a name is not authority. Peer credentials and policy decide.
- Reusing `ReleaseToBroker`: it requires a configured broker UID and a bound proxy session, and a database client is neither.
- A typed database broker in place of this record: it keeps the password out of the client and is the stronger design, so it is the default ([ADR 0013](0013-postgres-static-key-broker.md)). This record stays the Tier 0 weak path beside it.

**Production path.** This record makes no production claim, for the socket release or for the environment opt-in. A Tier 1 database password delivered to the consuming process would contradict ADR 0008. The owner's decision "ideally we always use brokers" answers the question this record left open: the production path is the typed Postgres broker of [ADR 0013](0013-postgres-static-key-broker.md), and ADR 0008 is not amended.

Since 30 November 2026, for carbonext's staging rule S-4, an `Allow` rule of a quorum-approved `Team` policy may name `socket-release` for an application credential that no broker can keep out of the workload ("Tier and exposure"). This adds no production support claim and no stronger delivery. The workload holds the plaintext, the release keeps ADR 0008's Tier 0 weak-path label, a Tier 1 entry is still never released this way, and a database password's production path stays the broker. ADR 0008 is not amended.

Since 6 November 2026 the shipped `ccsd` binary serves these messages when started with `--store` (architecture, "The daemon's runtime configuration"; `ccsd/crates/core/tests/daemon_runtime.rs`). Without `--store` it answers them `Unavailable`, like every other control message. Affected documents: architecture §3 and the refusal matrix, the protocol registry, runtime chapter 7.

## Validation

In `ccsd/crates/core/src/static_secret_tests.rs`: store then release to the authorized peer, across a restart; release to an unauthorized peer refused as `unauthorized peer`; the defeat run, which turns off the policy check and shows the same peer then receives the password; another owner's secret, a missing name, an `Authorize` rule, a proxy-only rule and an explicit deny all refuse; only an administrator stores, and the generic import and broker release cannot cross the two kinds; a principal denial stops release; every store and release is audited with the name digest; the password is absent from every file, every audit record, every refusal reason, every `Debug` output and the environment.

In `ccsd/crates/core/tests/static_secret_socket.rs`: the same store, release and refusals over the real Unix socket, with the peer identified by kernel credentials, and the password absent from every captured log line and store file.

For `Team` policies, in `static_secret_tests.rs`: an `Allow` rule that names `socket-release` releases, audited `allowed_weak_path`; a rule that leaves `delivery_modes` unbounded is refused `Policy(DeliveryMode)`, audited, with no release journaled, and so is such a rule beside a `constrain` rule that names the mode; for each of the two refusals a defeat run turns off only the explicit-mode check and the plaintext then leaves; a `Development` policy still releases on an unbounded rule. `ccsd/crates/core/tests/team_process.rs` runs the grant and the refusal with the shipped `ccsd`, `ccsd-ctl` and `ccsd-approver`, after a 2 of 3 approval of the policy.

In `ccsd/crates/core/src/env_release_tests.rs`, the environment opt-in: an opted-in workload gets its variable bound to its own incarnation and nonce, audited by name digest; no release rule, a `socket-release` rule, an unbounded rule and a narrowing `Constrain` rule each refuse with no receipt; the defeat run turns off the policy check and the unbounded rule then yields the variable; an unbound, foreign or expired session refuses; loader-owned names, a missing secret and a repeated name refuse; no audit record, store file, `Debug` output or environment holds the value. The fastenv half is in `crates/fastenv/tests/credential_activation.rs`.

In `ccsd/crates/core/src/password_hash_tests.rs`, the administrator's hash release: the released string is Argon2id at the release cost, verifies the stored password with the `argon2` crate's own verifier and nothing else, and has a fresh salt per release; another owner, a missing path and every rule that does not name `argon2id-hash` refuse; the defeat run turns off the policy check and the unbounded rule then yields a hash; a `ccsd-password-hash` entry never leaves by the static or SCRAM verifier release, even when the configuration names its provider a Postgres one; a principal denial stops it; every release and refusal is audited by name digest, and no file or audit record holds the password or the hash. Melt's half, against this core behind its real socket, is in `melt/crates/melt-auth/tests/password.rs`.

Missing before support: the A-DB suite of the testing design.

## References

[ADR 0004](0004-policy.md), [ADR 0005](0005-sealing-and-recovery.md), [ADR 0007](0007-rotation-and-releases.md), [ADR 0008](0008-brokered-static-credentials.md), [ADR 0010](0010-denial-durability-and-fencing.md), [architecture §8](../architecture.md#8-harness-driven-deployment-and-agent-extensions), [testing design](../testing-design.md).
