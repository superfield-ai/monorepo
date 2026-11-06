# 7. Credentials: prepare, bind, activate, and revoke

## What exists and what is planned

CCSD already implements `Ping`, `KeyCreate`, `KeyInspect`, and `KeySign` in `ccsd/crates/protocol` and `ccsd/crates/core/src/keys.rs`. Those key operations do not implement workload leases, provider proxies, activation binding, or container-log monitoring. These remain separate CCSD features with their own acceptance evidence. Since 25 October 2026 `ccsd-core` also has a library for typed policy, a hash-chained journal, a denial latch, session state with the ADR 0010 restart rule, and signed audit. It has no wire message, no lifecycle watcher, no activation receipt, no real provider adapter and no proxy, so no `ccsd-proxy` claim follows. It also holds the provider mint and revoke contract of ADR 0002 as a library (`ccsd-runtime-provider-adapter`), proven only against a local fake provider, with no GitHub or AWS wire adapter and no live provider evidence. The same library holds a software-sealed development vault with broker release bounded by that policy and those sessions, and a backup and restore path that starts a new store incarnation (`ccsd-runtime-secret-custody`). It is development-host evidence, labeled `software-sealed-development`, with no hardened, Tier 2 or operator-seal claim. The capability and refusal matrix is in `ccsd/docs/architecture.md`. Sessions are inactive until bound to principal, service, workload digest and activation nonce, and a bound session renews its 60-second local window under fresh liveness, the job deadline and a 20-second spacing rule (`ccsd-lease-for-workload`). That is also a library proven only against fixtures, with no lifecycle watcher, no activation receipt and no wire message. The request parser, per-request authorization, static-key broker path and five-second stream reauthorization of `ccsd-runtime-execution-proxy` are also libraries proven only against scripted fixtures and a fake upstream. They have no TLS, no socket, no network isolation and no real provider, so `ccsd-proxy` is still not offered.

Until those features exist, an application may explicitly select today's `melt-cred` file-delivery mode for credentials other than passwords. That record says `file`, names its exposure and expiry limitations, and makes no CCSD/P10 claim. A password never uses file mode: see "Passwords come from CCSD" below. An agent profile requiring proxy-only secrecy refuses rather than falling back to files. `credentials.mode: none` needs no credential service at all.

## Delivery modes and trust

| Mode         | Workload receives                                                                                      | Required guarantee                                                                                                                                 |
| ------------ | ------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| `none`       | No credential handles or files                                                                         | No implied credential access                                                                                                                       |
| `file`       | Authorized derivative/static bytes in a read-only mount, never a password                              | Explicit app policy and exposure record; copied bytes cannot be recalled by unmounting                                                             |
| `ccsd-proxy` | Opaque session handle and a scoped Unix proxy endpoint (for Postgres, a local socket with no password) | No real key in agent-visible files, env, argv, transcripts, or requests; typed broker support required                                             |
| `ccsd-env`   | A named static secret as an environment variable, set by CCSD at activation                            | Lower security. Explicit per-rule policy opt-in and exposure record; only the bound incarnation receives it; never set before the barrier releases |

A read-only file still exposes plaintext to its reader. File mode is unsuitable for CCSD P10 agent secrecy. Unsupported tools needing raw keys are refused in proxy mode. Tier 1 static keys stay inside the trusted broker; ceremonial operations follow CCSD's own policy and are not generic container mounts.

The runtime is trusted with any file it mounts and any workload it can inspect or exec. It does not become a credential issuer, and it never fetches provider roots on a caller's behalf. CCSD remains the authorization authority; Melt/flowd orchestrate sessions. A dedicated CCSD lifecycle watcher may query fastenv's scoped attestation/snapshot interface without acquiring launch or exec authority.

## Passwords come from CCSD

Owner decisions, 6 November 2026, in the owner's words: "passwords always come from credential managers. ccsd is our inhouse one." and "ideally we always use brokers. CCSD users have the option of having an environment variable be set up in the container, but that is a lower security option." A password, such as a database role password, never comes from a file or a mount. It never comes from an environment variable that the app or a deploy spec value sets. A broker is the default: the Postgres static-key broker of CCSD ADR 0013, below. The workload may instead ask CCSD for the password over CCSD's local socket, the Tier 0 weak path. The one environment path is the `ccsd-env` opt-in below, set by CCSD itself. CCSD records the decision in `ccsd/docs/architecture.md` and specifies the messages in `ccsd/docs/adr/0012-released-static-secrets.md`.

| Type | Message          | Sent by                | Body                                                    |
| ---- | ---------------- | ---------------------- | ------------------------------------------------------- |
| 58   | `SecretStore`    | an administrator       | `[owner_uid, path, secret]`; answered by `VaultVersion` |
| 59   | `SecretRelease`  | the consuming workload | `[path]`                                                |
| 60   | `SecretReleased` | CCSD                   | `[path, version, secret]`                               |

CCSD stores the password encrypted in its vault for one owner UID. It releases it only to the connected peer whose kernel UID owns the entry and whom typed policy allows action `Release` for that exact path. A name in the request is never authority. Every store and release is audited by the digest of the name, never the value. A refusal names `unknown secret` or `unauthorized peer`. CCSD never writes the password to a file, the environment or a log.

On that socket-release path the workload still holds the password in memory, because a database client authenticates with it. That is the Tier 0 weak path of CCSD ADR 0008, not a `ccsd-proxy` claim. The broker below keeps the password out of the client. Melt's client side is the work of `melt-pg-from-config-file-only-password` and `melt-deploy-db-password-via-lease`.

## The Postgres broker, the default

The owner's second decision makes a broker the default. CCSD specifies it in `ccsd/docs/adr/0013-postgres-static-key-broker.md`. Code: `ccsd/crates/core/src/pg_broker.rs`, the `ccsd-pg-broker` binary (`ccsd/crates/core/src/bin/ccsd-pg-broker.rs`) and `ccsd/crates/core/src/db_ops.rs`.

- **What the workload gets.** A local Unix socket, `<dir>/.s.PGSQL.<n>`, in a directory mounted only into its container. A libpq client connects with `host=<dir> port=<n>`, the role and the database, and no password. The workload receives no password in a file, the environment, argv or any message.
- **Who sees the password.** Core and the broker only. The broker is its own process, `ccsd-pg-broker`, under the configured broker UID. It asks core over core's socket (wire types 61 to 64), and core refuses the password to any peer whose kernel UID is not that broker UID. One broker UID serves one provider identity. One broker instance serves one session, role, database and upstream.
- **Each connection.** The broker reads the workload's kernel UID and its startup packet, then asks core. Core checks the session (bound, live, undenied, unexpired, current policy epoch), that the workload's UID is the session's principal, and typed policy (`Authorize`, `ccsd-proxy`, the path, the upstream `host:port`). Core journals the connection, then opens the password. The broker authenticates with SCRAM-SHA-256, requires the server's proof and refuses every weaker method, then relays.
- **Remote upstream.** A non-loopback Postgres needs verified TLS. The broker trusts only the configured roots and checks the configured server name. It never falls back to plaintext. It uses SCRAM-SHA-256-PLUS channel binding whenever the server offers it, and `--channel-binding require` refuses a server that does not.
- **Revoke and expiry.** A revoke, a lease expiry or a session end refuses every new connection. The broker reauthorizes each open connection every half of the 5-second window and closes it at the first refusal.
- **Query cancel.** The broker records each connection's cancel key and hands the workload a secret it minted instead of the server's. It forwards a cancel with the server's key only when the key names a live connection that the same broker instance opened for a workload of the same kernel UID. A key alone never cancels anything.
- **Not yet.** A CI test with core, broker and workload as three accounts (a second UID was observed only by hand), a broker the daemon starts and supervises, a remote TLS upstream in CI, and Melt's deploy side (`melt-deploy-db-password-via-lease`). Until those exist this is not a `ccsd-proxy` claim. Melt's client side exists: `melt-pg` connects through the broker's socket by default with no password, reads the CCSD-set variable only under `MELT_DB_CREDENTIALS=ccsd-env-lower-security`, and refuses `MELT_DB_PASSWORD_FILE` by name (`melt/docs/design/pg.md`, "Connection settings").

## Environment delivery, the lower-security opt-in

The owner's second decision above allows one more path, at lower security: CCSD sets a named static secret as an environment variable in the authorized workload's container. CCSD specifies it in `ccsd/docs/adr/0012-released-static-secrets.md`, "Environment delivery". Code: `ccsd/crates/core/src/env_release.rs` and `Watcher::bind_with_env` in CCSD, and `ReleaseEnv`, `Server::present_receipt_with_env` and the barrier release in fastenv.

- **Opt-in per rule.** Typed policy must allow action `Release` for the workload's UID, the exact secret path and Tier 0 with the `environment` delivery mode, and the effective constraints must name that mode. A rule that leaves delivery modes unbounded does not opt in. A `socket-release` rule does not either. Without the opt-in CCSD refuses, and no receipt is issued for that bind.
- **One workload.** CCSD releases the value only for a session it has just bound to the exact prepared incarnation (step 5). The release names that incarnation and its activation nonce. fastenv refuses it for any other incarnation, and sets it only in that incarnation's barrier release.
- **At activation, never before.** fastenv verifies and consumes the receipt, then writes the variables in the same pipe write that releases the barrier (step 6). The held process does not have them earlier. A launcher that cannot set them at the release is refused when they are presented, so a variable is never dropped silently.
- **Never set by the app or a deploy spec.** The spec's `env` field is the app's own configuration. A secret in it is not this path.
- **Audit.** CCSD audits every release and refusal as `SecretRelease`, with the session id and the digest of the secret's name, never the value. The release is `allowed_weak_path`. fastenv's activate result records the variable names, `security: lower` and the exposure record, never the value. Neither side writes the value to a file or a log.

Exposure record, as for file mode: the value sits in the workload's process environment from activation until the process exits. The workload, every child that inherits its environment, and any process that can read its `/proc` environ or inspect its container can copy it. Denial, session expiry and unmounting cannot recall a copy. Rotation under CCSD ADR 0007 is the only remedy. It is the Tier 0 weak path of CCSD ADR 0008, and it makes no `ccsd-proxy` or P10 claim.

## Activation protocol

The prepare/activate split is mandatory for `ccsd-proxy`. All IDs below include principal, deployment generation, service ID, incarnation, and a fresh activation nonce.

1. **Admit:** the caller creates a service spec with a declared credential mode and named credential slots. Policy authorizes the intended digest and scope before any credential is issued.
2. **Prepare session:** CCSD durably creates an inactive session with an explicit finite expiry. Default local lifetime is 60 seconds, capped further by provider policy and job deadline. It denies every proxy use until binding is complete. The application does not receive usable credentials merely because a session exists.
3. **Bind resources:** the caller registers the permitted proxy mount or approved file object and attaches it to the service's declared slot through a `bind_resource` mutation. Attachments are scoped capabilities, not arbitrary source paths. They may be completed only while created and become immutable before `prepare`. File ownership uses the resolved host mapping from chapter 3; no arbitrary caller uid is accepted as a chown instruction.
4. **Prepare process:** fastenv launches a trusted static entry barrier with sandbox, mounts, and identity installed. It has not loaded the image's application or pre-start code. The barrier keeps a stable PID across entrypoint exec. The daemon journals a prepared record including boot ID, process start time, cgroup identity, digest, activation nonce, and expiry.
5. **Bind session:** CCSD obtains that prepared record directly through its authenticated lifecycle-watcher connection and verifies it against its session and current fastenv snapshot. A caller-forwarded event alone is not attestation. CCSD durably binds the session to the exact incarnation, records its audit, and issues a short-lived activation receipt.
6. **Activate:** the caller presents the receipt. fastenv verifies its issuer, audience/domain, incarnation, nonce, policy epoch, and expiry, persists consumption, and releases the barrier. Under the `ccsd-env` opt-in the same release carries the CCSD-set variables. Only now may pre-start/application code run. The receipt is single-use for this incarnation; retrying its operation returns the recorded outcome.

The activation receipt uses a CCSD-controlled signing identity enrolled by the operator in fastenv's domain policy. It is a new typed credential-protocol message, not general-purpose use of today's `KeySign`. Rotation, accepted key epochs, and expiry are explicit. The protocol does not require a newly invented signed fastenv run-record format: CCSD verifies prepared state directly against an enrolled local service and pinned peer identity. A remote/VM attestor needs a separately specified authenticated transport before this profile can cross that boundary.

Failure at any step leaves an inactive/denied session and a cleanup obligation. Preparation timeout kills the barrier and releases resources only after cleanup. A caller crash does not release an application prematurely. If activation succeeded but its reply was lost, recovery queries the operation and exact incarnation; it does not issue a fresh session or activate a second process speculatively.

## Liveness, expiry, and denial

CCSD's watcher reconciles fastenv snapshots at startup, after every event gap, and at least every 5 seconds while sessions exist. Proxy authorization requires a liveness observation no older than 5 seconds and the same incarnation and policy epoch. A stale/unavailable service denies new proxy authorizations. Existing long-lived proxy streams are reauthorized at least every 5 seconds and closed on denial. Thus lost exit events have a stated maximum local authority window; the design does not promise instantaneous revocation from an unobserved crash.

Normal stop denies the session before graceful shutdown. Each profile must say whether graceful drain needs credential use; if so, a narrowly scoped drain authorization has its own deadline and cannot create new tasks. A successful deny acknowledgment means durable local denial according to CCSD ADR 0010, not confirmed provider revocation. The cleanup record tracks `local_denied`, `provider_pending`, `provider_confirmed`, or `provider_unsupported` separately.

Long-running services renew their 60-second local session before expiry, normally every 20 seconds, only with fresh incarnation liveness and current policy. Failure to renew closes local authority at expiry; it never extends to the lifetime of an entire deployment. A CCSD restart follows its existing conservative reconciliation policy and invalidates active leases as required. Reauthorization requires fresh binding evidence; it cannot revive the old session from a runtime event.

A file-mode credential may remain usable outside the runtime after it is copied. The record includes provider expiry, revocation capability, and whether invalidation was confirmed. Unmounting destroys access through that mount, not every existing copy. Revocation guarantees must use the provider's actual capabilities.

## Audit and log monitoring

Run records carry session ID and credential mode, never credential bytes. CCSD audit records carry incarnation ID and activation nonce. The start trace links them. The monitor consumes the privileged raw-log path before public redaction, as specified in chapter 8. Durable incident detection and local denial are separate from formatting a redacted public log.

## Provider admission

The initial Docker adapter refuses `ccsd-proxy`: host UID metadata alone cannot establish its activation and liveness contract. It may support file mode for explicit local-app workloads. A future Docker binding implementation must prove the same barrier, identity, denial, replay, and monitor cases before advertising P10. It cannot report a weaker binding as a successful strong-mode run.

## Canonical destination

CCSD owns session/activation messages, policy, expiry and denial in `ccsd/docs/architecture.md` and its ADRs. Melt owns orchestration in `melt/docs/design/runtime.md`; flowd owns the corresponding controller integration. The existing key-operation implementation is reused where applicable, never described as absent or as proof of leases.
