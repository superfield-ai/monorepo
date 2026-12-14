//! Wire protocol types for ccsd-core ↔ guard communication.
//!
//! Length-prefixed frames over a Unix domain socket. No JSON —
//! the protocol is deliberately minimal to keep the core's attack surface small.
//!
//! # Version 1 framing
//!
//! A frame is a 4-byte unsigned big-endian payload length followed by the
//! payload: a deterministic CBOR array `[version, message_type, request_id, body]`
//! (see `ccsd/docs/architecture.md`, section 3). The payload is 1 to
//! [`MAX_PAYLOAD_LEN`] bytes, `version` is [`VERSION`], and `request_id` is a
//! 16-byte string chosen by the client. A decoder rejects unknown versions and
//! message types, trailing bytes, duplicate or unsorted map keys, indefinite
//! lengths, non-minimal encodings, floats, tags, nesting deeper than
//! [`MAX_DEPTH`], and strings longer than [`MAX_STRING_LEN`].
//!
//! # Message registry
//!
//! | Type | Name    | Direction        | Body                                   |
//! |------|---------|------------------|----------------------------------------|
//! | 1    | `Ping`  | client → daemon  | byte string, echoed in the reply       |
//! | 2    | `Pong`  | daemon → client  | the byte string of the matching `Ping` |
//! | 16   | `KeyCreate` | client → daemon | empty byte string                  |
//! | 17   | `KeyInfo`   | daemon → client | array `[key_id, public_key]`; key is a 65-byte SEC1 point |
//! | 18   | `KeyInspect`| client → daemon | `key_id`, 16 bytes                 |
//! | 19   | `KeySign`   | client → daemon | array `[key_id, message]`          |
//! | 20   | `Signature` | daemon → client | 64-byte ECDSA P-256 `r || s`, low S |
//! | 21   | `KeyDelete` | client → daemon | `key_id`, 16 bytes; answered by `ControlOk` |
//! | 127  | `Error` | daemon → client  | unsigned integer [`ErrorCode`]         |
//!
//! Control messages, added 27 October 2026 as a prototype wire for the runtime
//! library (`ccsd-core`). The daemon answers them `Unavailable` unless a
//! runtime is attached. Type numbers are the constants in [`message_type`];
//! bodies are the fields of each [`Message`] variant, encoded as a
//! deterministic CBOR array in field order (see `encode_body`).
//!
//! | Type    | Name | Direction |
//! |---------|------|-----------|
//! | 32, 33  | `PolicyApply`, `PolicyApplied` | client → daemon, daemon → client |
//! | 34, 35  | `VaultInit`, `ControlOk` | client → daemon, daemon → client |
//! | 36, 37  | `VaultImport`, `VaultVersion` | client → daemon, daemon → client |
//! | 38      | `VaultRetire` (answered by `ControlOk`) | client → daemon |
//! | 39, 40  | `SessionPrepare`, `SessionPrepared` | client → daemon, daemon → client |
//! | 41      | `SessionBind` (answered by `ControlOk`) | client → daemon |
//! | 42, 43  | `SessionAuthorizeUse`, `SessionUses` | client → daemon, daemon → client |
//! | 44, 45  | `SessionRenew`, `SessionRenewed` | client → daemon, daemon → client |
//! | 46, 47  | `SessionDeny`, `EmergencyStop` (answered by `ControlOk`) | client → daemon |
//! | 48      | `ConfirmReconcile` (answered by `ControlOk`) | client → daemon |
//! | 49      | `ReportSourceHealth` (answered by `ControlOk`) | client → daemon |
//! | 50, 51  | `CheckSourcesHealthy`, `SourcesHealthStatus` | client → daemon, daemon → client |
//! | 52, 53  | `AuthorizeProxyRequest`, `ProxyRequestAuthorized` | client → daemon, daemon → client |
//! | 54      | `ReauthorizeProxyStream` (answered by `ProxyRequestAuthorized`) | client → daemon |
//! | 55      | `EndProxyRequest` (answered by `ControlOk`) | client → daemon |
//! | 56, 57  | `ReleaseToBroker`, `BrokerRelease` | client → daemon, daemon → client |
//! | 58      | `SecretStore` (answered by `VaultVersion`) | client → daemon |
//! | 59, 60  | `SecretRelease`, `SecretReleased` | client → daemon, daemon → client |
//! | 61, 62  | `AuthorizeDbConnection`, `DbConnectionAuthorized` | broker → daemon, daemon → broker |
//! | 76, 77  | `ProviderMint`, `ProviderMintIntent` | provider broker → daemon, daemon → broker |
//! | 78, 79  | `ProviderMintComplete`, `ProviderMintVerdict` | provider broker → daemon, daemon → broker |
//! | 80, 81  | `ProviderRevokeOrdersRequest`, `ProviderRevokeOrders` | provider broker → daemon, daemon → broker |
//! | 82      | `ProviderRevokeReport` (answered by `ControlOk`) | provider broker → daemon |
//! | 83      | `ProviderRevokeRequest` (answered by `ControlOk`) | principal, broker or responder → daemon |
//! | 84, 85  | `ProviderLeasesRequest`, `ProviderLeases` | client → daemon, daemon → client |
//! | 86, 87  | `IncidentReportRequest`, `IncidentReport` | reader → daemon, daemon → reader |
//! | 88, 89  | `RotationWorkRequest`, `RotationWork` | monitor, responder or administrator → daemon, daemon → reader |
//! | 90, 91  | `FrozenSourcesRequest`, `FrozenSources` | reader → daemon, daemon → reader |
//! | 92, 93  | `MonitorCursorRequest`, `MonitorCursor` | monitor → daemon, daemon → monitor |
//! | 94, 95  | `MonitorRecordIncidents`, `MonitorIncidentsRecorded` | monitor → daemon, daemon → monitor |
//! | 96      | `MonitorRecordGap` (answered by `ControlOk`) | monitor → daemon |
//! | 97      | `MonitorAckCursor` (answered by `ControlOk`) | monitor → daemon |
//! | 98, 99  | `AppJwtSign`, `AppJwtSignature` | provider broker → daemon, daemon → provider broker |
//! | 100, 101 | `ProviderInspectReport`, `ProviderInspectVerdict` | provider broker → daemon, daemon → provider broker |
//! | 102     | `RotationStart` (answered by `RotationJob`) | administrator → daemon |
//! | 103     | `RotationAdvance` (stage, canary, activate or retire; answered by `RotationJob`) | administrator → daemon |
//! | 104     | `RotationAbort` (answered by `RotationJob`) | administrator → daemon |
//! | 105, 106 | `RotationJobsRequest`, `RotationJobs` | administrator, responder or monitor → daemon, daemon → reader |
//! | 107     | `RotationJob` (one job view) | daemon → administrator or broker |
//! | 108, 109 | `RotationOrdersRequest`, `RotationOrders` | provider broker → daemon, daemon → broker |
//! | 110     | `RotationReport` (answered by `RotationJob`) | provider broker → daemon |
//! | 111     | `RotationCandidate` (the stage report with the candidate's bytes; answered by `RotationJob`) | provider broker → daemon |
//! | 112     | `RotationReconcile` (orders the broker to `inspect` an unknown outcome; answered by `RotationJob`) | administrator → daemon |
//! | 63      | `ReauthorizeDbConnection` (answered by `ProxyRequestAuthorized`) | broker → daemon |
//! | 64      | `EndDbConnection` (answered by `ControlOk`) | broker → daemon |
//! | 184, 185 | `SubscribeDbRevokes` (answered by `ControlOk`, then the connection stays open), `DbConnectionRevoked` (pushed, never answered) | broker → daemon, daemon → broker |
//! | 65      | `OperatorSessionBind` (answered by `SessionPrepared`) | administrator → daemon |
//! | 66      | `ActivationReceipt` (carried to fastenv; the daemon's answer to type 67, never a request to it) | CCSD → runtime |
//! | 67      | `WatcherSessionBind` (answered by `ActivationReceipt`) | client → daemon |
//! | 68, 69  | `ScramVerifierRelease`, `ScramVerifierReleased` | client → daemon, daemon → client |
//! | 70      | `VaultImportNew` (answered by `VaultVersion`) | administrator → daemon |
//! | 71      | `ActivationReceiptEnv` (carried to fastenv; never a request to the daemon) | CCSD → runtime |
//! | 72      | `WatcherSessionBindEnv` (answered by `ControlOk`) | client → daemon |
//! | 73, 74  | `PasswordHashRelease`, `PasswordHashReleased` | client → daemon, daemon → client |
//! | 75      | `WatcherSessionBindScramVerifier` (answered by `ControlOk`) | client → daemon |
//! | 113, 114 | `TeamRequest` (no requester field), `TeamRequestReply` | administrator → daemon, daemon → administrator |
//! | 115, 116 | `TeamExecute` (a signed bundle), `TeamOutcome` | administrator → daemon, daemon → administrator |
//! | 117, 118 | `TeamRosterRequest`, `TeamRoster` | administrator or approver → daemon, daemon → reader |
//! | 122 | `KeyCreateSecp256k1` | client → daemon | empty byte string; answered by `KeyInfo` with the 65-byte uncompressed secp256k1 public key (ADR 0020) |
//! | 123 | `SignatureRecoverable` | daemon → client | 65 bytes `r \|\| s \|\| v`, `v` the recovery id 0 or 1, low S (ADR 0020) |
//! | 121 | `KeySignTyped` | client → daemon | array `[key_id, format, nonce, approved_digest, payload]`; answered by `Signature` or `RuntimeRefused` (ADR 0018) |
//! | 119, 120 | `TeamPendingRequest`, `TeamPending` | administrator or approver → daemon, daemon → reader |
//! | 176, 177, 178 | `FenceStatusRequest`, `FenceStatus`, `FenceSubmit` (writer fencing, ADR 0027; 170 to 175 are audit shipping) | administrator → daemon, daemon → administrator |
//! | 180, 181 | `SealRun` (migrate, rotate the KEK or erase the retired seal; ADR 0029), `SealResult` | administrator → daemon, daemon → administrator |
//! | 182, 183 | `SealQuorumRequest`, `SealQuorumReply` (the request the approvers sign; ADR 0029) | administrator → daemon, daemon → administrator |
//! | 160, 161 | `RotationSchedulesRequest`, `RotationSchedules` (the scheduled-rotation view) | administrator, responder or monitor → daemon, daemon → reader |
//! | 170, 171 | `AuditPull`, `AuditBatch` (signed audit records for the shipper) | audit shipper → daemon, daemon → shipper |
//! | 172, 173 | `ReceiptSubmit` (a signed retention receipt), `ShipperAck` (development trust only); both answered by `ControlOk` or `RuntimeRefused` | audit shipper → daemon |
//! | 174, 175 | `AuditStatusRequest`, `AuditStatus` (acknowledged sequence, head, journal fill percent, health, trust) | shipper, administrator or responder → daemon, daemon → reader |
//! | 210, 211, 212 | `AuditEpochsRequest`, `AuditEpochs`, `AuditHistoryPull` (the stream epochs of this incarnation with the key each was signed under; the records of an earlier epoch, answered by `AuditBatch`; ADR 0032; 210 to 221 are taken) | shipper or verifier → daemon, daemon → reader |
//! | 213 | `AuditKeyRotate` (an administrator starts a new audit epoch under a new key while core runs, answered by `AuditEpochs`; ADR 0036) | administrator → daemon |
//! | 214 | `SigningKeyCreate` (a durable code-signing key made inside core; array `[name, owner_uid, tier]`; answered by `KeyInfo` or `RuntimeRefused`; ADR 0040) | administrator → daemon |
//! | 215 | `SigningKeyImport` (array `[name, owner_uid, tier, pkcs8_der]`, the key in a [`SecretBytes`] field; answered by `KeyInfo` or `RuntimeRefused`; ADR 0040) | administrator → daemon |
//! | 216 | `SigningKeyPublic` (array `[name]`; answered by `KeyInfo` or `RuntimeRefused`; ADR 0040) | owner or administrator → daemon |
//! | 217 | `SigningKeyDelete` (array `[name]`; crypto-erases the key; answered by `ControlOk` or `RuntimeRefused`; ADR 0040) | administrator → daemon |
//! | 218, 219 | `IncidentBlocksClear` (an administrator clears the saved blocks of refused `TooManyIncidents` reports; the body is the quorum bundle, empty outside team mode; ADR 0010), `IncidentBlocksCleared` (array `[leases, sources]`: the 16-byte lease IDs and the source IDs lifted; or `RuntimeRefused`) | administrator → daemon, daemon → administrator |
//! | 222 | `OperatorSessionRenew` (an administrator renews a session whose principal is another UID, as `OperatorSessionBind` binds one; body `[owner_uid, session_id, incarnation_id, service_id, digest, observed_at]`; answered by `SessionRenewed`; ADR 0035 item 14) | administrator → daemon |
//! | 220, 221 | `IncidentClearRequest` (array `[validity_secs]`), `IncidentClearReply` (array `[request, payload]`: what the approvers sign for a team-mode clear; ADR 0010) | administrator → daemon, daemon → administrator |
//! | 230 to 240 | `SyncOfferRequest`, `SyncOffer`, `SyncExport`, `SyncExported`, `SyncEntry`, `SyncSourceList`, `SyncImport`, `SyncCommit`, `SyncCommitted`, `SecretRetire`, `SyncApprovalRequest`: the operator-run copy of named static secrets between two stores and the static secret retire (bodies in [`sync_wire`]; ciphertext, paths and versions only; ADR 0041) | administrator → daemon, daemon → administrator |
//! | 126     | `RuntimeRefused` (a runtime refusal with its code and reason) | daemon → client |
//!
//! Rotation messages, added 16 November 2026 for the manual rotation job
//! (`ccsd/docs/adr/0007-rotation-and-release.md`, bodies in [`rotation_wire`]).
//! They are new type numbers in version 1 (types 102 to 125 were free), so the
//! version stays 1. No body except type 111 carries a secret or a provider
//! handle. Type 111 carries the new root's bytes in a [`SecretBytes`] field
//! (redacted `Debug`, zeroized on drop), only from the job's provider broker.
//! Core
//! decides every caller from the connection's kernel peer UID: an
//! administrator under a typed `Rotate` rule for 100 to 102, the job's
//! provider broker UID for 106 to 108. A refusal is `RuntimeRefused` with a
//! code 80 to 98 or the general codes.
//!
//! Static secret messages, added 6 November 2026 for the owner decision
//! "passwords always come from credential managers. ccsd is our inhouse one"
//! (`ccsd/docs/adr/0012-released-static-secrets.md`). `SecretStore` body is
//! `[owner_uid, path, secret]`: an administrator stores a named static secret,
//! such as a database role password, for the workload UID that will consume
//! it. `SecretRelease` body is `[path]`: the connected peer asks for the active
//! version. Core decides from the peer's kernel UID and typed policy, never
//! from a field of the request. `SecretReleased` body is
//! `[path, version, secret]`. A refusal is `RuntimeRefused` whose reason names
//! `unknown secret` or `unauthorized peer`. Both secret fields are
//! [`SecretBytes`], whose `Debug` output never shows the value.
//!
//! Database broker messages, added 6 November 2026 for the Postgres
//! static-key broker process (`ccsd/docs/adr/0013-postgres-static-key-broker.md`).
//! They are new type numbers in version 1: no existing type changed meaning,
//! so the version stays 1. A `ccsd-pg-broker` process asks core once per
//! workload connection. `AuthorizeDbConnection` body is `[session_id, path,
//! destination, database, role, scopes, client_uid, connection_id,
//! incarnation_id, observed_at]`, where `client_uid` is the workload's kernel
//! UID the broker read from its own endpoint. `DbConnectionAuthorized` body is
//! `[session_id, connection_hash, authorized_at, expires_at, policy_epoch,
//! version, secret]`: the role password for this one upstream handshake.
//! Core decides the broker from the connection's kernel peer UID, never from
//! a field: a peer that is not the configured broker UID of a Postgres
//! provider gets `RuntimeRefused` and no password. `ReauthorizeDbConnection`
//! body is `[session_id, connection_hash, incarnation_id, observed_at]`.
//! `EndDbConnection` body is `[session_id, connection_hash]`. The secret field
//! is [`SecretBytes`]. `SubscribeDbRevokes` (184, body `[session_id]`) turns the
//! connection into a push channel (ADR 0013 step 5): core answers `ControlOk`,
//! then writes a `DbConnectionRevoked` (185, body `[session_id,
//! connection_hash, code]`, request ID all zero) for each open connection of
//! that broker and session it would now refuse, and reads nothing more.
//!
//! The activation receipt, added 6 November 2026 (decided from canon: runtime
//! chapter 7 says the receipt "is a new typed credential-protocol message, not
//! general-purpose use of today's `KeySign`"). It takes the next free type
//! number, 66, because 65 is `OperatorSessionBind`. It is a new type in
//! version 1, so the version stays 1. Body is `[issuer_id, key_epoch,
//! audience, domain, deployment, service_id, generation, incarnation_id,
//! digest, nonce, session_id, policy_epoch, issued_at, expires_at,
//! signature]`, the fields of `ccsd_core::binding::ReceiptBody` in their
//! signing order, then the 64-byte ES256 `r || s` signature over
//! `ccsd-activation-receipt-v1\0` and the body's length-prefixed encoding.
//! CCSD's lifecycle watcher issues it. The runtime that releases the
//! workload's barrier verifies it: fastenv carries this frame's payload on its
//! version 1 wire (`present_receipt`, `crates/fastenv/docs/service-seam.md`).
//! The CCSD daemon never accepts it as a request (`UnexpectedMessage`).
//!
//! The watcher bind, added 6 November 2026 (feature
//! `ccsd-daemon-renews-from-fastenv`, decided from canon: chapter 7 step 5
//! says CCSD "obtains that prepared record directly through its authenticated
//! lifecycle-watcher connection" and "a caller-forwarded event alone is not
//! attestation"). It takes the next free type number, 67, in version 1.
//! `WatcherSessionBind` body is `[session_id, domain, deployment, service_id,
//! generation, incarnation_id, digest, nonce]`: the caller's intent for a
//! session its own kernel UID prepared, with no observation time and no
//! evidence. The daemon reads the prepared record from its enrolled fastenv
//! itself, binds only when the record matches, and answers with the type 66
//! `ActivationReceipt`, or `RuntimeRefused` naming the fault. A daemon with
//! no enrolled fastenv answers `Unavailable`.
//!
//! The SCRAM verifier release, added 6 November 2026 (feature
//! `melt-postgres-admin-password-via-ccsd`, decided from canon: ADR 0013,
//! "The server's own bootstrap"). It takes the next free type numbers, 68 and
//! 69, in version 1. `ScramVerifierRelease` body is `[path]`: the connected
//! peer asks for a SCRAM-SHA-256 verifier of the active version of a Postgres
//! broker's role password, so `initdb` can store it as the role's password.
//! Core decides from the peer's kernel UID and typed policy, never from a
//! field of the request. `ScramVerifierReleased` body is `[path, version,
//! verifier]`, where `verifier` is the text
//! `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>` with a fresh
//! salt. The plaintext password never leaves core. The verifier field is
//! [`SecretBytes`]: it is not the password, but it is offline-attackable
//! material, so its `Debug` output never shows it either. A refusal is
//! `RuntimeRefused` whose reason names `unknown secret` or `unauthorized peer`.
//!
//! The first import of a path, added 7 November 2026 (feature
//! `ccsd-ctl-imports-admin-password`, decided from canon: the operator's
//! `ccsd-ctl vault import` refuses a second import of the same path unless
//! the operator names `--replace`, and core makes that check under its own
//! lock, so two administrators cannot both create a path). It takes the next
//! free type number, 70, in version 1. `VaultImportNew` body is `[owner_uid,
//! path, tier, provider, material]`, the fields of `VaultImport` in the same
//! order, and it is answered by `VaultVersion` like `VaultImport`. Core
//! refuses it with `RuntimeRefused` reason `Vault(AlreadyImported)` when the
//! path holds an active version, and stores nothing. `material` is
//! [`SecretBytes`], so its `Debug` output never shows the value.
//!
//! The environment release on the wire, added 7 November 2026 (feature
//! `ccsd-env-release-wire-message`, decided from canon: ADR 0012,
//! "Environment delivery", and runtime chapter 7 step 6). It takes the next
//! free type numbers, 71 and 72, in version 1. `ActivationReceiptEnv` body is
//! `[receipt, incarnation_id, nonce, entries]`: `receipt` is the type 66
//! body as one array, `incarnation_id` and `nonce` name the one prepared
//! incarnation the variables are for, and `entries` is an array of
//! `[name, value]` pairs whose `value` is [`SecretBytes`]. CCSD's daemon
//! sends it to its enrolled fastenv in fastenv's `present_receipt` frame, as
//! it does the type 66 receipt. fastenv refuses it unless the receipt, the
//! release and its own prepared record name the same incarnation and nonce.
//! The daemon never accepts it as a request (`UnexpectedMessage`).
//! `WatcherSessionBindEnv` body is the eight fields of `WatcherSessionBind`
//! followed by `env`, an array of `[name, path]` pairs: the variable and the
//! static secret CCSD sets in it. The daemon binds as for type 67, releases
//! each variable under typed policy, presents the type 71 release to fastenv
//! itself and answers `ControlOk`. The value never goes back to the caller.
//! A refusal is `RuntimeRefused` naming the fault, and nothing is presented.
//!
//! The App JWT signing messages, added 15 November 2026 (feature
//! `ccsd-m2-github-app-rs256-signer`, ADR 0002, "App JWT signer"), take the next
//! free type numbers, 98 and 99, in version 1. `AppJwtSign` body is `[path,
//! signing_input]`: a provider broker asks core to sign a GitHub App JWT signing
//! input (at most [`MAX_APP_JWT_INPUT`] bytes) with the App key held at `path`.
//! Core decides from the peer's kernel UID, never from a field of the request,
//! and signs only a well-formed App JWT. `AppJwtSignature` body is
//! `[signature]`, an RSASSA-PKCS1-v1_5 SHA-256 signature. The key never leaves
//! core. A refusal is `RuntimeRefused` whose reason names the fault.
//!
//! The administrator's hash release, added 7 November 2026 (feature
//! `melt-auth-admin-bootstrap-releases-only-a-hash`, decided from canon: ADR
//! 0012, "The administrator's hash release"). It takes the next free type
//! numbers, 73 and 74, in version 1, the same shape as 68 and 69.
//! `PasswordHashRelease` body is `[path]`: the connected peer asks for an
//! Argon2id PHC string derived from the active version of a stored password,
//! so an app stores it as its first administrator's credential. Core decides
//! from the peer's kernel UID and typed policy, never from a field of the
//! request. `PasswordHashReleased` body is `[path, version, phc]`, where
//! `phc` is the text `$argon2id$v=19$m=<KiB>,t=<passes>,p=<lanes>$<salt>$<hash>`
//! with a fresh salt. The plaintext password never leaves core. The `phc`
//! field is [`SecretBytes`]: it is not the password, but it is
//! offline-attackable material, so its `Debug` output never shows it either.
//! A refusal is `RuntimeRefused` whose reason names `unknown secret` or
//! `unauthorized peer`.
//!
//! The SCRAM verifier at activation, added 12 November 2026 (feature
//! `ccsd-watcher-bind-releases-scram-verifier-at-activation`, ADR 0013 step
//! 10). It takes the next free type number, 75, in version 1.
//! `WatcherSessionBindScramVerifier` body is the eight fields of
//! `WatcherSessionBind` followed by `variable` and `path`, ten items in all:
//! the environment variable the workload reads and the Postgres provider's
//! vault entry whose verifier CCSD computes. The daemon binds as for type 67,
//! core releases a SCRAM-SHA-256 verifier of the entry's active version under
//! typed policy that names the `scram-verifier` delivery mode, and the daemon
//! presents it to its enrolled fastenv itself as the one entry of a type 71
//! `ActivationReceiptEnv`, then answers `ControlOk`. The verifier never goes
//! back to the caller. A refusal is `RuntimeRefused` naming the fault, and
//! nothing is presented. It is a separate type from 72, so the
//! development-only environment opt-in and the verifier never share a rule.
//!
//! The key messages serve proof of possession. `KeyCreate` makes an ECDSA
//! P-256 key owned by the creating peer's UID and answers `KeyInfo`. `KeyInspect`
//! answers `KeyInfo` for a key the peer owns. `KeySign` signs
//! [`SIGN_DOMAIN`] followed by `message` and answers `Signature`. The
//! private key never leaves the daemon. A key is usable only by its owner:
//! any other peer gets [`ErrorCode::Unauthorized`]. `KeyDelete` removes a key
//! its owner UID holds and answers `ControlOk`. `KeyCreate` is refused with
//! [`ErrorCode::Unavailable`] once the peer's UID holds its per-UID quota of keys.
//!
//! Version 1 first shipped Ed25519 keys. It was amended to ECDSA P-256 on
//! 8 October 2026, before any client existed, to match the signing profile in
//! `ccsd/docs/adr/0001-approval-protocol.md`.
//!
//! A reply carries the request ID of the request it answers. An `Error` sent
//! before a request could be decoded carries the all-zero request ID.
//!
//! # Golden encoding
//!
//! `Ping` with request ID `00 01 … 0f` and body `h'01'` encodes as:
//!
//! ```text
//! 00 00 00 16                      payload length 22
//! 84                               array(4)
//!    01                            version 1
//!    01                            message type 1 (Ping)
//!    50 00 01 02 … 0f              request ID, bytes(16)
//!    41 01                         body, bytes(1)
//! ```
//!
//! The `golden_ping_encoding` test pins these bytes.

pub mod renewal;
pub mod request;

use std::fmt;
use std::io::{self, Read, Write};

use ciborium::value::Value;

/// The only protocol version this crate speaks.
pub const VERSION: u64 = 1;
/// Largest accepted payload, in bytes, excluding the 4-byte length prefix.
pub const MAX_PAYLOAD_LEN: usize = 1_048_576;
/// Deepest accepted nesting of arrays and maps. The frame array is depth 1.
pub const MAX_DEPTH: usize = 16;
/// Longest accepted byte or text string, in bytes.
pub const MAX_STRING_LEN: usize = 65_536;
/// Length of a request ID, in bytes.
pub const REQUEST_ID_LEN: usize = 16;
/// Length of the frame length prefix, in bytes.
pub const LENGTH_PREFIX_LEN: usize = 4;

// ciborium's own recursion guard. It only protects the decoder's stack; the
// protocol's depth limit is enforced afterwards by `check_value`.
const DECODER_RECURSION_LIMIT: usize = 64;

/// Length of a key ID.
pub const KEY_ID_LEN: usize = 16;
/// Length of a P-256 public key as an uncompressed SEC1 point: `0x04 || x || y`.
pub const PUBLIC_KEY_LEN: usize = 65;
/// Length of an ECDSA P-256 signature as fixed `r || s`, normalized to low S.
/// It verifies as JOSE `ES256` over [`SIGN_DOMAIN`] followed by the message.
pub const SIGNATURE_LEN: usize = 64;

/// Bytes in a recoverable secp256k1 signature: `r || s || v`.
pub const RECOVERABLE_SIGNATURE_LEN: usize = 65;
/// Prefix of every signed byte string. It keeps a proof-of-possession
/// signature from being valid in any other protocol, so `KeySign` is not a
/// generic signing oracle. A verifier checks the signature over this prefix
/// followed by the message.
pub const SIGN_DOMAIN: &[u8] = b"ccsd-proof-of-possession-v1\0";
/// Prefix of every typed-transaction signature (ADR 0018). It differs from
/// [`SIGN_DOMAIN`], so a proof-of-possession signature is never a transaction
/// signature and the reverse. A verifier checks the signature over this
/// prefix, the format byte, then the exact payload bytes.
pub const TYPED_SIGN_DOMAIN: &[u8] = b"ccsd-typed-sign-v1\0";

/// Identifies a key held by the daemon.
pub type KeyId = [u8; KEY_ID_LEN];

/// Correlates a reply with its request. It is not an idempotency key.
pub type RequestId = [u8; REQUEST_ID_LEN];

/// Numeric message types. See the registry in the crate documentation.
pub mod message_type {
    pub const PING: u64 = 1;
    pub const PONG: u64 = 2;
    pub const KEY_CREATE: u64 = 16;
    pub const KEY_INFO: u64 = 17;
    pub const KEY_INSPECT: u64 = 18;
    pub const KEY_SIGN: u64 = 19;
    pub const SIGNATURE: u64 = 20;
    pub const KEY_DELETE: u64 = 21;
    pub const POLICY_APPLY: u64 = 32;
    pub const POLICY_APPLIED: u64 = 33;
    pub const VAULT_INIT: u64 = 34;
    pub const CONTROL_OK: u64 = 35;
    pub const VAULT_IMPORT: u64 = 36;
    pub const VAULT_VERSION: u64 = 37;
    pub const VAULT_RETIRE: u64 = 38;
    pub const SESSION_PREPARE: u64 = 39;
    pub const SESSION_PREPARED: u64 = 40;
    pub const SESSION_BIND: u64 = 41;
    pub const SESSION_AUTHORIZE_USE: u64 = 42;
    pub const SESSION_USES: u64 = 43;
    pub const SESSION_RENEW: u64 = 44;
    pub const SESSION_RENEWED: u64 = 45;
    pub const SESSION_DENY: u64 = 46;
    pub const EMERGENCY_STOP: u64 = 47;
    pub const CONFIRM_RECONCILE: u64 = 48;
    pub const REPORT_SOURCE_HEALTH: u64 = 49;
    pub const CHECK_SOURCES_HEALTHY: u64 = 50;
    pub const SOURCES_HEALTH_STATUS: u64 = 51;
    pub const AUTHORIZE_PROXY_REQUEST: u64 = 52;
    pub const PROXY_REQUEST_AUTHORIZED: u64 = 53;
    pub const REAUTHORIZE_PROXY_STREAM: u64 = 54;
    pub const END_PROXY_REQUEST: u64 = 55;
    pub const RELEASE_TO_BROKER: u64 = 56;
    pub const BROKER_RELEASE: u64 = 57;
    pub const SECRET_STORE: u64 = 58;
    pub const SECRET_RELEASE: u64 = 59;
    pub const SECRET_RELEASED: u64 = 60;
    pub const AUTHORIZE_DB_CONNECTION: u64 = 61;
    pub const DB_CONNECTION_AUTHORIZED: u64 = 62;
    pub const REAUTHORIZE_DB_CONNECTION: u64 = 63;
    pub const END_DB_CONNECTION: u64 = 64;
    pub const SUBSCRIBE_DB_REVOKES: u64 = 184;
    pub const DB_CONNECTION_REVOKED: u64 = 185;
    pub const OPERATOR_SESSION_BIND: u64 = 65;
    pub const ACTIVATION_RECEIPT: u64 = 66;
    pub const WATCHER_SESSION_BIND: u64 = 67;
    pub const SCRAM_VERIFIER_RELEASE: u64 = 68;
    pub const SCRAM_VERIFIER_RELEASED: u64 = 69;
    pub const VAULT_IMPORT_NEW: u64 = 70;
    pub const ACTIVATION_RECEIPT_ENV: u64 = 71;
    pub const WATCHER_SESSION_BIND_ENV: u64 = 72;
    pub const PASSWORD_HASH_RELEASE: u64 = 73;
    pub const PASSWORD_HASH_RELEASED: u64 = 74;
    pub const WATCHER_SESSION_BIND_SCRAM_VERIFIER: u64 = 75;
    pub const PROVIDER_MINT: u64 = 76;
    pub const PROVIDER_MINT_INTENT: u64 = 77;
    pub const PROVIDER_MINT_COMPLETE: u64 = 78;
    pub const PROVIDER_MINT_VERDICT: u64 = 79;
    pub const PROVIDER_REVOKE_ORDERS_REQUEST: u64 = 80;
    pub const PROVIDER_REVOKE_ORDERS: u64 = 81;
    pub const PROVIDER_REVOKE_REPORT: u64 = 82;
    pub const PROVIDER_REVOKE_REQUEST: u64 = 83;
    pub const PROVIDER_LEASES_REQUEST: u64 = 84;
    pub const PROVIDER_LEASES: u64 = 85;
    pub const INCIDENT_REPORT_REQUEST: u64 = 86;
    pub const INCIDENT_REPORT: u64 = 87;
    pub const ROTATION_WORK_REQUEST: u64 = 88;
    pub const ROTATION_WORK: u64 = 89;
    pub const FROZEN_SOURCES_REQUEST: u64 = 90;
    pub const FROZEN_SOURCES: u64 = 91;
    pub const MONITOR_CURSOR_REQUEST: u64 = 92;
    pub const MONITOR_CURSOR: u64 = 93;
    pub const MONITOR_RECORD_INCIDENTS: u64 = 94;
    pub const MONITOR_INCIDENTS_RECORDED: u64 = 95;
    pub const MONITOR_RECORD_GAP: u64 = 96;
    pub const MONITOR_ACK_CURSOR: u64 = 97;
    pub const APP_JWT_SIGN: u64 = 98;
    pub const APP_JWT_SIGNATURE: u64 = 99;
    pub const PROVIDER_INSPECT_REPORT: u64 = 100;
    pub const PROVIDER_INSPECT_VERDICT: u64 = 101;
    pub const ROTATION_START: u64 = 102;
    pub const ROTATION_ADVANCE: u64 = 103;
    pub const ROTATION_ABORT: u64 = 104;
    pub const ROTATION_JOBS_REQUEST: u64 = 105;
    pub const ROTATION_JOBS: u64 = 106;
    pub const ROTATION_JOB: u64 = 107;
    pub const ROTATION_ORDERS_REQUEST: u64 = 108;
    pub const ROTATION_ORDERS: u64 = 109;
    pub const ROTATION_REPORT: u64 = 110;
    pub const ROTATION_CANDIDATE: u64 = 111;
    pub const ROTATION_RECONCILE: u64 = 112;
    pub const TEAM_REQUEST: u64 = 113;
    pub const TEAM_REQUEST_REPLY: u64 = 114;
    pub const TEAM_EXECUTE: u64 = 115;
    pub const TEAM_OUTCOME: u64 = 116;
    pub const TEAM_ROSTER_REQUEST: u64 = 117;
    pub const TEAM_ROSTER: u64 = 118;
    pub const TEAM_PENDING_REQUEST: u64 = 119;
    pub const TEAM_PENDING: u64 = 120;
    pub const KEY_SIGN_TYPED: u64 = 121;
    pub const KEY_CREATE_SECP256K1: u64 = 122;
    pub const SIGNATURE_RECOVERABLE: u64 = 123;
    // 140 to 150 are reserved for shard enrollment and migration (ADR 0019).
    // The numbers 124 to 139 belong to other features. No `Message` variant
    // carries them yet, so the daemon refuses them as outside the registry.
    pub const MIGRATION_BEGIN: u64 = 140;
    pub const MIGRATION_BEGUN: u64 = 141;
    pub const MIGRATION_EXPORT: u64 = 142;
    pub const MIGRATION_BUNDLE: u64 = 143;
    pub const MIGRATION_RECEIVE: u64 = 144;
    pub const MIGRATION_RECEIVED: u64 = 145;
    pub const MIGRATION_ERASE: u64 = 146;
    pub const MIGRATION_ERASED: u64 = 147;
    pub const MIGRATION_ACTIVATE: u64 = 148;
    pub const MIGRATION_ABORT: u64 = 149;
    pub const MIGRATION_STANDING: u64 = 150;
    // 160 and 161: the scheduled-rotation view (`rotation_wire`).
    pub const ROTATION_SCHEDULES_REQUEST: u64 = 160;
    pub const ROTATION_SCHEDULES: u64 = 161;
    // 170 to 175: audit shipping (`audit_wire`, ADR 0024).
    pub const AUDIT_PULL: u64 = 170;
    pub const AUDIT_BATCH: u64 = 171;
    pub const RECEIPT_SUBMIT: u64 = 172;
    pub const SHIPPER_ACK: u64 = 173;
    pub const AUDIT_STATUS_REQUEST: u64 = 174;
    pub const AUDIT_STATUS: u64 = 175;
    // 210 to 212: audit epochs and history (`audit_wire`, ADR 0032).
    pub const AUDIT_EPOCHS_REQUEST: u64 = 210;
    pub const AUDIT_EPOCHS: u64 = 211;
    pub const AUDIT_HISTORY_PULL: u64 = 212;
    // 213: the administrator rotates the audit signing key while core runs (ADR 0036).
    pub const AUDIT_KEY_ROTATE: u64 = 213;
    // 214 to 217: durable code-signing keys (ADR 0040).
    pub const SIGNING_KEY_CREATE: u64 = 214;
    pub const SIGNING_KEY_IMPORT: u64 = 215;
    pub const SIGNING_KEY_PUBLIC: u64 = 216;
    pub const SIGNING_KEY_DELETE: u64 = 217;
    // 218 and 219: the clear of `TooManyIncidents` blocks (ADR 0010).
    pub const INCIDENT_BLOCKS_CLEAR: u64 = 218;
    pub const INCIDENT_BLOCKS_CLEARED: u64 = 219;
    // 220 and 221: the request approvers sign for a team-mode clear (ADR 0010).
    pub const INCIDENT_CLEAR_REQUEST: u64 = 220;
    pub const INCIDENT_CLEAR_REPLY: u64 = 221;
    // 222: an administrator renews another UID's session (ADR 0035 item 14).
    pub const OPERATOR_SESSION_RENEW: u64 = 222;
    // 176 to 178: writer fencing (`fence_wire`). 170 to 175 are audit shipping.
    pub const FENCE_STATUS_REQUEST: u64 = 176;
    pub const FENCE_STATUS: u64 = 177;
    pub const FENCE_SUBMIT: u64 = 178;
    // 180 to 183: seal migration, KEK rotation and the retired-seal erase
    // (`seal_wire`). 179 and 186 to 189 stay free (184 and 185: the broker's
    // revoke push, ADR 0013 step 5).
    pub const SEAL_RUN: u64 = 180;
    pub const SEAL_RESULT: u64 = 181;
    pub const SEAL_QUORUM_REQUEST: u64 = 182;
    pub const SEAL_QUORUM_REPLY: u64 = 183;
    // 230 to 240: the operator-run copy of named static secrets between two
    // stores and the static secret retire (`sync_wire`, ADR 0041). 223 to 229
    // stay free.
    pub const SYNC_OFFER_REQUEST: u64 = 230;
    pub const SYNC_OFFER: u64 = 231;
    pub const SYNC_EXPORT: u64 = 232;
    pub const SYNC_EXPORTED: u64 = 233;
    pub const SYNC_ENTRY: u64 = 234;
    pub const SYNC_SOURCE_LIST: u64 = 235;
    pub const SYNC_IMPORT: u64 = 236;
    pub const SYNC_COMMIT: u64 = 237;
    pub const SYNC_COMMITTED: u64 = 238;
    pub const SECRET_RETIRE: u64 = 239;
    pub const SYNC_APPROVAL_REQUEST: u64 = 240;
    pub const RUNTIME_REFUSED: u64 = 126;
    pub const ERROR: u64 = 127;
}

/// Reason the daemon refused a frame or a connection. The daemon closes the
/// connection after sending any error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// The frame length, CBOR encoding, or body schema was invalid.
    Malformed = 1,
    /// The frame named a protocol version other than [`VERSION`].
    UnsupportedVersion = 2,
    /// The frame named a message type outside the registry.
    UnknownMessageType = 3,
    /// The connected peer's kernel credentials are not authorized.
    Unauthorized = 4,
    /// The frame was not fully received within the assembly deadline.
    Deadline = 5,
    /// The message type is valid but not accepted in this direction.
    UnexpectedMessage = 6,
    /// No key has the requested ID.
    UnknownKey = 7,
    /// The daemon could not complete the operation, for example without randomness.
    Unavailable = 8,
}

impl ErrorCode {
    fn from_u64(code: u64) -> Option<Self> {
        Some(match code {
            1 => Self::Malformed,
            2 => Self::UnsupportedVersion,
            3 => Self::UnknownMessageType,
            4 => Self::Unauthorized,
            5 => Self::Deadline,
            6 => Self::UnexpectedMessage,
            7 => Self::UnknownKey,
            8 => Self::Unavailable,
            _ => return None,
        })
    }
}

/// Secret bytes carried by a frame. `Debug` prints `<redacted>` and never the
/// value, so a logged message cannot show it. The buffer is overwritten when
/// dropped. Encoding a frame still copies the value into the frame bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub fn new(value: Vec<u8>) -> Self {
        Self(value)
    }

    /// The value. Callers must not log, persist or place it in the environment.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretBytes(<redacted>)")
    }
}

impl Drop for SecretBytes {
    fn drop(&mut self) {
        for b in self.0.iter_mut() {
            // SAFETY: `b` is a valid, aligned, exclusive reference. A volatile
            // write is one the optimizer may not remove.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// A decoded message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// A liveness probe; the body is echoed back in `Pong`.
    Ping(Vec<u8>),
    /// The reply to `Ping`, carrying the same body.
    Pong(Vec<u8>),
    /// Asks the daemon to create a key owned by the sending peer.
    KeyCreate,
    /// Asks for a secp256k1 key owned by the sending peer (ADR 0020); answered by `KeyInfo`.
    KeyCreateSecp256k1,
    /// A 65-byte secp256k1 `r || s || v` signature, low S, `v` 0 or 1 (ADR 0020).
    SignatureRecoverable([u8; RECOVERABLE_SIGNATURE_LEN]),
    /// Describes a key.
    KeyInfo {
        key_id: KeyId,
        public_key: [u8; PUBLIC_KEY_LEN],
    },
    /// Asks for the public key of a key the sending peer owns; answered by `KeyInfo`.
    KeyInspect(KeyId),
    /// Asks the daemon to sign `SIGN_DOMAIN || message` with the named key; answered by `Signature`.
    KeySign {
        key_id: KeyId,
        message: Vec<u8>,
    },
    /// Deletes a key the sending peer owns; answered by `ControlOk`.
    KeyDelete(KeyId),
    /// A 64-byte ECDSA P-256 `r || s` signature, low S.
    Signature([u8; SIGNATURE_LEN]),
    /// Apply a canonical policy. The daemon authorizes the caller by peer UID, so the wire carries no signature.
    PolicyApply {
        policy: Vec<u8>,
    },
    /// Confirms a `PolicyApply` and names the new policy epoch.
    PolicyApplied {
        policy_epoch: u64,
    },
    /// Creates the software-sealed development vault; answered by `ControlOk`.
    VaultInit,
    /// The empty success reply to a control request that returns nothing.
    ControlOk,
    /// Imports one secret version into the vault under an owner, path, tier and provider; answered by `VaultVersion`.
    VaultImport {
        owner_uid: u32,
        path: String,
        tier: u8,
        provider: String,
        material: Vec<u8>,
    },
    /// Imports the first version of a path, as `VaultImport` does, and is
    /// refused when the path already holds an active version; answered by
    /// `VaultVersion`. The material never shows in `Debug` output.
    VaultImportNew {
        owner_uid: u32,
        path: String,
        tier: u8,
        provider: String,
        material: SecretBytes,
    },
    /// The version number an imported secret received.
    VaultVersion {
        version: u64,
    },
    /// Retires one secret version; answered by `ControlOk`.
    VaultRetire {
        path: String,
        version: u64,
    },
    /// Reserves a session for a workload incarnation under typed policy; answered by `SessionPrepared`.
    SessionPrepare {
        service_id: [u8; 16],
        incarnation_id: [u8; 16],
        nonce: [u8; 16],
        digest: [u8; 32],
        job_deadline: Option<u64>,
        path: String,
        tier: u8,
        assurance: u8,
        local_lifetime_secs: u64,
        upstream_lifetime_secs: Option<u64>,
        scopes: Vec<String>,
        destination: Option<String>,
        delivery_mode: u8,
    },
    /// The id of a prepared session.
    SessionPrepared {
        session_id: [u8; 16],
    },
    /// Binds a prepared session to the observed workload identity and digest; answered by `ControlOk`.
    SessionBind {
        session_id: [u8; 16],
        service_id: [u8; 16],
        incarnation_id: [u8; 16],
        nonce: [u8; 16],
        digest: [u8; 32],
        observed_at: u64,
    },
    /// Asks whether a bound session may be used now; answered by `SessionUses`.
    SessionAuthorizeUse {
        session_id: [u8; 16],
        incarnation_id: [u8; 16],
        observed_at: u64,
    },
    /// Confirms a use, with the session's expiry and the policy epoch that allowed it.
    SessionUses {
        session_id: [u8; 16],
        expires_at: u64,
        policy_epoch: u64,
    },
    /// An administrator prepares and binds a broker session (delivery
    /// `ccsd-proxy`) for the workload UID `owner_uid`, which is the session's
    /// principal; answered by `SessionPrepared`. Core refuses any peer that is
    /// not an administrator (`ccsd-ctl session bind`, feature
    /// `ccsd-operator-cli`).
    OperatorSessionBind {
        owner_uid: u32,
        service_id: [u8; 16],
        incarnation_id: [u8; 16],
        nonce: [u8; 16],
        digest: [u8; 32],
        path: String,
        tier: u8,
        local_lifetime_secs: u64,
        scopes: Vec<String>,
        destination: String,
    },
    /// Binds a session the caller's kernel UID prepared to the exact prepared
    /// fastenv incarnation, through the daemon's enrolled lifecycle watcher
    /// (runtime chapter 7 step 5); answered by `ActivationReceipt`. Every
    /// field is an intent the watcher checks against the record it reads
    /// from fastenv itself. Nothing here is evidence.
    WatcherSessionBind {
        session_id: [u8; 16],
        domain: String,
        deployment: String,
        service_id: [u8; 16],
        generation: u64,
        incarnation_id: [u8; 16],
        digest: [u8; 32],
        nonce: [u8; 16],
    },
    /// As `WatcherSessionBind`, then sets each `(name, path)` static secret
    /// as an environment variable at the bound incarnation's activation: the
    /// lower-security opt-in of ADR 0012. The daemon presents the type 71
    /// release to its enrolled fastenv itself; answered by `ControlOk`.
    WatcherSessionBindEnv {
        session_id: [u8; 16],
        domain: String,
        deployment: String,
        service_id: [u8; 16],
        generation: u64,
        incarnation_id: [u8; 16],
        digest: [u8; 32],
        nonce: [u8; 16],
        env: Vec<EnvBinding>,
    },
    /// As `WatcherSessionBind`, then sets `variable` at the bound
    /// incarnation's activation to a SCRAM-SHA-256 verifier of the Postgres
    /// provider's vault entry `path` (ADR 0013 step 10). The daemon presents
    /// the type 71 release to its enrolled fastenv itself; answered by
    /// `ControlOk`. Only names travel here, never a value.
    WatcherSessionBindScramVerifier {
        session_id: [u8; 16],
        domain: String,
        deployment: String,
        service_id: [u8; 16],
        generation: u64,
        incarnation_id: [u8; 16],
        digest: [u8; 32],
        nonce: [u8; 16],
        variable: String,
        path: String,
    },
    /// Extends a bound session within its policy-approved window; answered by `SessionRenewed`.
    SessionRenew {
        session_id: [u8; 16],
        incarnation_id: [u8; 16],
        service_id: [u8; 16],
        digest: [u8; 32],
        observed_at: u64,
    },
    /// An administrator extends a bound session whose principal is `owner_uid`,
    /// with the observation the administrator states, as `OperatorSessionBind`
    /// bound it; answered by `SessionRenewed`. Core refuses any peer that is
    /// not an administrator. It serves a broker or workload under another UID
    /// that has no renewer of its own (ADR 0035 item 14).
    OperatorSessionRenew {
        owner_uid: u32,
        session_id: [u8; 16],
        incarnation_id: [u8; 16],
        service_id: [u8; 16],
        digest: [u8; 32],
        observed_at: u64,
    },
    /// The new expiry of a renewed session.
    SessionRenewed {
        session_id: [u8; 16],
        expires_at: u64,
    },
    /// Denies a session, principal or service scope durably (ADR 0010); answered by `ControlOk`.
    SessionDeny {
        scope_kind: u8,
        scope_id: Vec<u8>,
    },
    /// An in-memory denial that takes effect at once and is then made durable; answered by `ControlOk`.
    EmergencyStop {
        scope_kind: u8,
        scope_id: Vec<u8>,
    },
    /// A preauthorized responder confirms a `ReconcileRequired` restart; answered by `ControlOk`.
    ConfirmReconcile,
    /// A monitored source reports healthy or unhealthy (ADR 0006); answered by `ControlOk`.
    ReportSourceHealth {
        source: String,
        healthy: bool,
    },
    /// Asks whether every mandatory monitored source is healthy; answered by `SourcesHealthStatus`.
    CheckSourcesHealthy,
    /// Whether proxy authorizations may proceed, and which optional sources are degraded.
    SourcesHealthStatus {
        healthy: bool,
        degraded_optional: Vec<String>,
    },
    /// Asks core to authorize one validated proxy request (ADR 0009); answered by `ProxyRequestAuthorized`.
    AuthorizeProxyRequest {
        session_id: [u8; 16],
        path: String,
        scopes: Vec<String>,
        request: request::ValidatedRequest,
        incarnation_id: [u8; 16],
        observed_at: u64,
    },
    /// An authorization for one request hash, valid until `expires_at`.
    ProxyRequestAuthorized {
        session_id: [u8; 16],
        request_hash: [u8; 32],
        authorized_at: u64,
        expires_at: u64,
        policy_epoch: u64,
    },
    /// Reauthorizes an active response stream before its window ends; answered by `ProxyRequestAuthorized`.
    ReauthorizeProxyStream {
        session_id: [u8; 16],
        request_hash: [u8; 32],
        incarnation_id: [u8; 16],
        observed_at: u64,
    },
    /// Tells core a proxied request ended; answered by `ControlOk`.
    EndProxyRequest {
        session_id: [u8; 16],
        request_hash: [u8; 32],
    },
    /// A configured broker asks for a secret under a bound session (ADR 0008); answered by `BrokerRelease`.
    ReleaseToBroker {
        session_id: [u8; 16],
        path: String,
        scopes: Vec<String>,
        destination: Option<String>,
        incarnation_id: [u8; 16],
        observed_at: u64,
    },
    /// The released secret, its version and the expiry of the release.
    BrokerRelease {
        session_id: [u8; 16],
        path: String,
        version: u64,
        expires_at: u64,
        secret: Vec<u8>,
    },
    /// An administrator stores a named static secret, such as a database role
    /// password, for the workload UID that consumes it; answered by `VaultVersion`.
    SecretStore {
        owner_uid: u32,
        path: String,
        secret: SecretBytes,
    },
    /// The connected peer asks for the active version of a static secret; answered
    /// by `SecretReleased`. The peer's kernel UID and policy decide, not this body.
    SecretRelease {
        path: String,
    },
    /// The released static secret and its version.
    SecretReleased {
        path: String,
        version: u64,
        secret: SecretBytes,
    },
    /// The connected peer asks for a SCRAM-SHA-256 verifier of the active
    /// version of a Postgres broker's role password; answered by
    /// `ScramVerifierReleased`. The peer's kernel UID and policy decide, not
    /// this body.
    ScramVerifierRelease {
        path: String,
    },
    /// The verifier, `SCRAM-SHA-256$<iterations>:<salt>$<StoredKey>:<ServerKey>`,
    /// and the version of the password it was computed from. Never the password.
    ScramVerifierReleased {
        path: String,
        version: u64,
        verifier: SecretBytes,
    },
    /// The connected peer asks for an Argon2id PHC string derived from the
    /// active version of a stored password; answered by
    /// `PasswordHashReleased`. The peer's kernel UID and policy decide, not
    /// this body.
    PasswordHashRelease {
        path: String,
    },
    /// The PHC string, `$argon2id$v=19$m=..,t=..,p=..$<salt>$<hash>`, and the
    /// version of the password it was derived from. Never the password.
    PasswordHashReleased {
        path: String,
        version: u64,
        phc: SecretBytes,
    },
    /// A Postgres broker asks core to authorize one workload connection
    /// (ADR 0013); answered by `DbConnectionAuthorized`. The broker is the
    /// connection's kernel peer UID, not a field of this body.
    AuthorizeDbConnection {
        session_id: [u8; 16],
        path: String,
        /// The upstream `host:port`. Policy must name it.
        destination: String,
        database: String,
        role: String,
        scopes: Vec<String>,
        /// The workload's kernel UID, read by the broker from its endpoint.
        client_uid: u32,
        connection_id: [u8; 16],
        incarnation_id: [u8; 16],
        observed_at: u64,
    },
    /// A granted database connection and the role password for its one
    /// upstream handshake.
    DbConnectionAuthorized {
        session_id: [u8; 16],
        connection_hash: [u8; 32],
        authorized_at: u64,
        expires_at: u64,
        policy_epoch: u64,
        version: u64,
        secret: SecretBytes,
    },
    /// Reauthorizes an open database connection before its window ends;
    /// answered by `ProxyRequestAuthorized`.
    ReauthorizeDbConnection {
        session_id: [u8; 16],
        connection_hash: [u8; 32],
        incarnation_id: [u8; 16],
        observed_at: u64,
    },
    /// Tells core a database connection ended; answered by `ControlOk`.
    EndDbConnection {
        session_id: [u8; 16],
        connection_hash: [u8; 32],
    },
    /// A Postgres broker asks core to push the end of its open connections
    /// of one session on this connection (ADR 0013 step 5); answered by
    /// `ControlOk`. The broker is the connection's kernel peer UID.
    SubscribeDbRevokes {
        session_id: [u8; 16],
    },
    /// Pushed by core on a subscribed connection: the broker must close this
    /// open connection now. `code` is the refusal core would give.
    DbConnectionRevoked {
        session_id: [u8; 16],
        connection_hash: [u8; 32],
        code: u16,
    },
    /// A provider broker asks core to reserve one mint (ADR 0002); answered by
    /// `ProviderMintIntent`. The broker is the connection's kernel peer UID.
    ProviderMint {
        session_id: [u8; 16],
        path: String,
        scopes: Vec<String>,
        /// The upstream `host:port`, or empty for none.
        destination: String,
        upstream_lifetime_secs: u64,
        incarnation_id: [u8; 16],
        observed_at: u64,
    },
    /// What core reserved: the broker mints exactly this and no more.
    ProviderMintIntent {
        operation_id: [u8; 16],
        session_id: [u8; 16],
        identity: String,
        path: String,
        scopes: Vec<String>,
        requested_upstream_secs: u64,
        issued_at: u64,
        deadline: u64,
    },
    /// The broker's secret-free account of a mint (`PROVIDER_OUTCOME_*`,
    /// `PROVIDER_ASSURANCE_*`); answered by `ProviderMintVerdict`. It carries a
    /// digest of the provider handle and never the credential.
    ProviderMintComplete {
        operation_id: [u8; 16],
        outcome: u8,
        granted_scopes: Vec<String>,
        provider_expires_at: u64,
        handle_digest: [u8; 32],
        scope_assurance: u8,
    },
    /// Core's verdict on a completed mint (`PROVIDER_VERDICT_*`). `violation`
    /// is 0 unless rejected. `exposure_until` is 0 unless the outcome is unknown.
    ProviderMintVerdict {
        kind: u8,
        local_expires_at: u64,
        provider_expires_at: u64,
        violation: u8,
        revoke_required: bool,
        exposure_until: u64,
    },
    /// A broker asks which revocations it must carry out; answered by `ProviderRevokeOrders`.
    ProviderRevokeOrdersRequest,
    /// Revocations ordered for the asking broker. Digests only, never a handle.
    ProviderRevokeOrders {
        orders: Vec<ProviderOrderWire>,
    },
    /// A broker reports one revocation attempt (`PROVIDER_REVOKE_*`); answered by `ControlOk`.
    ProviderRevokeReport {
        operation_id: [u8; 16],
        outcome: u8,
    },
    /// The session's principal, the lease's broker or a responder asks for an
    /// individual revocation; answered by `ControlOk`.
    ProviderRevokeRequest {
        operation_id: [u8; 16],
    },
    /// Asks for the caller's provider leases; answered by `ProviderLeases`.
    ProviderLeasesRequest,
    /// The caller's provider leases, at most `MAX_PROVIDER_LEASES`, with the
    /// provider's own expiry beside the local one.
    ProviderLeases {
        leases: Vec<ProviderLeaseWire>,
    },
    /// Asks for the incident report; answered by `IncidentReport`. The
    /// fingerprint field is present only for a monitor or a listed responder.
    IncidentReportRequest,
    IncidentReport {
        incidents: Vec<monitor_wire::IncidentViewWire>,
    },
    /// Asks for the rotation work; answered by `RotationWork`. Refused to
    /// anyone but a monitor, a responder or an administrator.
    RotationWorkRequest,
    RotationWork {
        items: Vec<monitor_wire::RotationItemWire>,
    },
    /// An administrator starts the rotation job of the secret at `path`
    /// (`lease` is the incident lease it answers); answered by `RotationJob`.
    /// `overlap_secs` is the overlap cap of ADR 0007: how long the old
    /// version's derivatives may outlive the activation. Zero is refused.
    RotationStart {
        path: String,
        lease: Option<[u8; 16]>,
        deadline_secs: u64,
        overlap_secs: u64,
    },
    /// An administrator asks for the next step (`ROTATION_STEP_*`); answered
    /// by `RotationJob`.
    RotationAdvance {
        job_id: [u8; 16],
        step: u8,
    },
    /// An administrator aborts a job that has not activated; answered by `RotationJob`.
    RotationAbort {
        job_id: [u8; 16],
    },
    /// Asks for one job or, with none, every job; answered by `RotationJobs`.
    RotationJobsRequest {
        job: Option<[u8; 16]>,
    },
    RotationJobs {
        jobs: Vec<rotation_wire::RotationJobWire>,
    },
    RotationJob {
        job: rotation_wire::RotationJobWire,
    },
    /// A provider broker asks which rotation effects it must carry out;
    /// answered by `RotationOrders`.
    RotationOrdersRequest,
    /// Asks for each scheduled rotation, with its next due time and last tick
    /// result; answered by `RotationSchedules`.
    RotationSchedulesRequest,
    RotationSchedules {
        schedules: Vec<rotation_wire::RotationScheduleWire>,
    },
    /// The audit shipper asks for signed audit records above `after`, at most
    /// `max`; answered by `AuditBatch` (ADR 0024).
    AuditPull {
        after: u64,
        max: u32,
    },
    AuditBatch {
        batch: audit_wire::AuditBatchWire,
    },
    /// The shipper hands core a signed retention receipt; answered by
    /// `ControlOk` or `RuntimeRefused`.
    ReceiptSubmit {
        receipt: Vec<u8>,
        signature: [u8; 64],
    },
    /// The shipper's own acknowledgement. Only the development trust accepts it.
    ShipperAck {
        sequence: u64,
    },
    AuditStatusRequest,
    AuditStatus {
        status: audit_wire::AuditStatusWire,
    },
    /// The shipper or the verifier asks for the stream epochs of this
    /// incarnation; answered by `AuditEpochs` (ADR 0032).
    AuditEpochsRequest,
    /// An administrator starts a new audit stream epoch under a new key while
    /// core runs; answered by `AuditEpochs` (ADR 0036).
    AuditKeyRotate,
    /// An administrator makes a durable P-256 code-signing key inside core
    /// (ADR 0040); answered by `KeyInfo`.
    SigningKeyCreate {
        name: String,
        owner_uid: u32,
        tier: u8,
    },
    /// An administrator imports one PKCS#8 DER P-256 private key as a durable
    /// code-signing key (ADR 0040); answered by `KeyInfo`. The key never shows
    /// in `Debug` output.
    SigningKeyImport {
        name: String,
        owner_uid: u32,
        tier: u8,
        key: SecretBytes,
    },
    /// The owner or an administrator asks for a code-signing key by name;
    /// answered by `KeyInfo`.
    SigningKeyPublic {
        name: String,
    },
    /// An administrator clears the saved blocks of refused `TooManyIncidents`
    /// reports; answered by `IncidentBlocksCleared` or `RuntimeRefused`.
    /// `bundle` is the approvers' quorum bundle in team mode, else empty.
    IncidentBlocksClear {
        bundle: Vec<u8>,
    },
    /// An administrator asks for the request the approvers sign to clear the
    /// blocks; answered by `IncidentClearReply` or `RuntimeRefused`.
    IncidentClearRequest {
        validity_secs: u64,
    },
    IncidentClearReply {
        request: Vec<u8>,
        payload: Vec<u8>,
    },
    IncidentBlocksCleared {
        leases: Vec<[u8; 16]>,
        sources: Vec<String>,
    },
    /// An administrator crypto-erases a code-signing key; answered by
    /// `ControlOk`.
    SigningKeyDelete {
        name: String,
    },
    AuditEpochs {
        epochs: Vec<audit_wire::AuditEpochWire>,
    },
    /// The shipper asks for the records of one epoch above `after`; answered
    /// by `AuditBatch` (ADR 0032).
    AuditHistoryPull {
        epoch: u64,
        after: u64,
        max: u32,
    },
    /// An administrator asks for the writer fence; answered by `FenceStatus`.
    FenceStatusRequest,
    FenceStatus {
        status: fence_wire::FenceStatusWire,
    },
    /// An administrator submits one fencing step or piece of evidence
    /// (`FENCE_SUBMIT_*`); answered by `FenceStatus` or `RuntimeRefused`.
    FenceSubmit {
        kind: u8,
        evidence: Vec<u8>,
    },
    /// An administrator runs a seal migration, a KEK rotation or the erase of
    /// the retired seal (ADR 0029); answered by `SealResult` or
    /// `RuntimeRefused`.
    SealRun {
        run: seal_wire::SealRunWire,
    },
    SealResult {
        result: seal_wire::SealResultWire,
    },
    /// An administrator asks for the request the approvers sign (team mode);
    /// answered by `SealQuorumReply`.
    SealQuorumRequest {
        request: seal_wire::SealQuorumRequestWire,
    },
    SealQuorumReply {
        request: Vec<u8>,
        payload: Vec<u8>,
    },
    RotationOrders {
        orders: Vec<rotation_wire::RotationOrderWire>,
    },
    /// The broker's secret-free account of one effect (`ROTATION_REPORT_*`).
    /// `candidate` is the digest of the staged handle, zeros otherwise.
    /// `outcome` is a `PROVIDER_REVOKE_*` code for a retirement or cleanup.
    /// Answered by `RotationJob`.
    RotationReport {
        job_id: [u8; 16],
        kind: u8,
        candidate: [u8; 32],
        outcome: u8,
    },
    /// The broker's stage report with the candidate's bytes (ADR 0007).
    /// `handle` is the digest of the provider's handle. `secret` is the new
    /// root, which core seals in its vault as a non-issuing candidate. Accepted
    /// only from the job's provider broker while its stage effect is in
    /// flight. Answered by `RotationJob`.
    RotationCandidate {
        job_id: [u8; 16],
        handle: [u8; 32],
        secret: SecretBytes,
    },
    /// An administrator orders the broker to `inspect` the provider for the
    /// effect that left a job `outcome_unknown`; answered by `RotationJob`
    /// (still `outcome_unknown` with the inspect in flight). The broker's
    /// report moves the job (ADR 0007).
    RotationReconcile {
        job_id: [u8; 16],
    },
    /// An administrator asks core to put an operation before the approvers
    /// (ADR 0001); answered by `TeamRequestReply`. There is no requester
    /// field: core takes it from the connection's kernel peer UID.
    TeamRequest {
        request: team_wire::TeamRequestWire,
    },
    /// The canonical request bytes the approvers sign.
    TeamRequestReply {
        request: Vec<u8>,
    },
    /// An administrator submits a signed bundle; answered by `TeamOutcome`.
    TeamExecute {
        bundle: Vec<u8>,
    },
    TeamOutcome {
        outcome: team_wire::TeamOutcomeWire,
    },
    /// Asks for the enrolled roster; answered by `TeamRoster` (empty bytes
    /// when none is enrolled).
    TeamRosterRequest,
    TeamRoster {
        roster: Vec<u8>,
    },
    /// Asks for the pending requests; answered by `TeamPending`.
    TeamPendingRequest,
    /// Asks the daemon to sign the exact `payload` bytes of a typed
    /// transaction under the typed signing policy (ADR 0018); answered by
    /// `Signature`. `approved_digest` is the SHA-256 of the bytes the
    /// approver saw. `nonce` is the request's nonce for the key.
    KeySignTyped {
        key_id: KeyId,
        format: u8,
        nonce: u64,
        approved_digest: [u8; 32],
        payload: Vec<u8>,
    },
    TeamPending {
        items: Vec<team_wire::TeamPendingWire>,
    },
    /// Asks for the sources an unattributed incident froze; answered by `FrozenSources`.
    FrozenSourcesRequest,
    FrozenSources {
        sources: Vec<String>,
    },
    /// The monitor asks for its durable cursor in one source; answered by `MonitorCursor`.
    MonitorCursorRequest {
        source: String,
    },
    MonitorCursor {
        cursor: Option<monitor_wire::MonitorCursorWire>,
    },
    /// The monitor asks core to store incidents durably; answered by `MonitorIncidentsRecorded`.
    MonitorRecordIncidents {
        incidents: Vec<monitor_wire::MonitorIncidentWire>,
    },
    MonitorIncidentsRecorded {
        outcome: monitor_wire::MonitorOutcomeWire,
    },
    /// The monitor records a loss in its source; answered by `ControlOk`.
    MonitorRecordGap {
        gap: monitor_wire::MonitorGapWire,
    },
    /// The monitor moves its cursor past a range whose incidents it names;
    /// answered by `ControlOk`.
    MonitorAckCursor {
        cursor: monitor_wire::MonitorCursorWire,
        incidents: Vec<monitor_wire::MonitorIncidentWire>,
    },
    /// A provider broker asks core to sign one GitHub App JWT signing input
    /// with the App key core holds for the broker's provider identity (ADR
    /// 0002); answered by `AppJwtSignature`. The broker is the connection's
    /// kernel peer UID, not a field of this body. Core signs only a
    /// well-formed App JWT signing input and never returns the key.
    AppJwtSign {
        /// The vault path of the App key entry.
        path: String,
        /// `base64url(header) "." base64url(payload)`, ASCII.
        signing_input: Vec<u8>,
    },
    /// The RSASSA-PKCS1-v1_5 SHA-256 signature over the signing input, one
    /// RSA modulus long. It is a public value once the JWT is sent.
    AppJwtSignature {
        signature: Vec<u8>,
    },
    /// A provider broker reports what `inspect` found for an operation whose
    /// mint was ambiguous (ADR 0002); answered by `ProviderInspectVerdict`.
    /// `handle_digest` and `provider_expires_at` are zero unless the outcome
    /// is `PROVIDER_INSPECT_ISSUED`. Never a handle or a secret.
    ProviderInspectReport {
        operation_id: [u8; 16],
        outcome: u8,
        handle_digest: [u8; 32],
        provider_expires_at: u64,
    },
    /// Core's decision on an inspect report (`PROVIDER_INSPECT_*`).
    /// `exposure_until` is the latest the credential could stay valid.
    ProviderInspectVerdict {
        kind: u8,
        exposure_until: u64,
    },
    /// A CCSD activation receipt (runtime chapter 7, step 5): CCSD bound a
    /// session to this exact prepared incarnation. The runtime verifies and
    /// consumes it before it releases the workload's barrier. Never a request
    /// to the daemon.
    ActivationReceipt(ActivationReceipt),
    /// A CCSD activation receipt with the environment CCSD released for the
    /// same exact prepared incarnation and nonce (ADR 0012, "Environment
    /// delivery"). The runtime sets the variables only in that incarnation's
    /// barrier release, after it consumed the receipt. Never a request to the
    /// daemon.
    ActivationReceiptEnv(ActivationReceiptEnv),
    /// An administrator asks a target store for a sync offer (ADR 0041);
    /// answered by `SyncOffer`.
    SyncOfferRequest {
        request: sync_wire::SyncOfferRequestWire,
    },
    SyncOffer {
        offer: sync_wire::SyncOfferWire,
    },
    /// An administrator asks a source store for the export sealed to an offer;
    /// answered by `SyncExported` and its entries, `SyncSourceList` or
    /// `SyncApprovalRequest`.
    SyncExport {
        export: sync_wire::SyncExportWire,
    },
    SyncExported {
        exported: sync_wire::SyncExportedWire,
    },
    /// One sealed value or retire row: ciphertext, path and version only.
    SyncEntry {
        entry: sync_wire::SyncEntryWire,
    },
    SyncSourceList {
        list: sync_wire::SyncSourceListWire,
    },
    /// Starts an import at the target; answered by `ControlOk`.
    SyncImport {
        import: sync_wire::SyncImportWire,
    },
    /// Commits the staged import; answered by `SyncCommitted`.
    SyncCommit {
        key_hash: [u8; 32],
    },
    SyncCommitted {
        committed: sync_wire::SyncCommittedWire,
    },
    /// An administrator retires the active version of a static secret;
    /// answered by `VaultVersion`.
    SecretRetire {
        path: String,
    },
    SyncApprovalRequest {
        approval: sync_wire::SyncApprovalRequestWire,
    },
    /// The runtime refused a control request; carries its refusal code and reason.
    RuntimeRefused {
        code: u16,
        reason: String,
    },
    /// A protocol-level error.
    Error(ErrorCode),
}

impl Message {
    pub fn message_type(&self) -> u64 {
        match self {
            Self::Ping(_) => message_type::PING,
            Self::Pong(_) => message_type::PONG,
            Self::KeyCreate => message_type::KEY_CREATE,
            Self::KeyCreateSecp256k1 => message_type::KEY_CREATE_SECP256K1,
            Self::SignatureRecoverable(_) => message_type::SIGNATURE_RECOVERABLE,
            Self::KeyInfo { .. } => message_type::KEY_INFO,
            Self::KeyInspect(_) => message_type::KEY_INSPECT,
            Self::KeySign { .. } => message_type::KEY_SIGN,
            Self::KeyDelete(_) => message_type::KEY_DELETE,
            Self::Signature(_) => message_type::SIGNATURE,
            Self::PolicyApply { .. } => message_type::POLICY_APPLY,
            Self::PolicyApplied { .. } => message_type::POLICY_APPLIED,
            Self::VaultInit => message_type::VAULT_INIT,
            Self::ControlOk => message_type::CONTROL_OK,
            Self::VaultImport { .. } => message_type::VAULT_IMPORT,
            Self::VaultImportNew { .. } => message_type::VAULT_IMPORT_NEW,
            Self::VaultVersion { .. } => message_type::VAULT_VERSION,
            Self::VaultRetire { .. } => message_type::VAULT_RETIRE,
            Self::SessionPrepare { .. } => message_type::SESSION_PREPARE,
            Self::SessionPrepared { .. } => message_type::SESSION_PREPARED,
            Self::SessionBind { .. } => message_type::SESSION_BIND,
            Self::SessionAuthorizeUse { .. } => message_type::SESSION_AUTHORIZE_USE,
            Self::SessionUses { .. } => message_type::SESSION_USES,
            Self::OperatorSessionBind { .. } => message_type::OPERATOR_SESSION_BIND,
            Self::SessionRenew { .. } => message_type::SESSION_RENEW,
            Self::OperatorSessionRenew { .. } => message_type::OPERATOR_SESSION_RENEW,
            Self::SessionRenewed { .. } => message_type::SESSION_RENEWED,
            Self::SessionDeny { .. } => message_type::SESSION_DENY,
            Self::EmergencyStop { .. } => message_type::EMERGENCY_STOP,
            Self::ConfirmReconcile => message_type::CONFIRM_RECONCILE,
            Self::ReportSourceHealth { .. } => message_type::REPORT_SOURCE_HEALTH,
            Self::CheckSourcesHealthy => message_type::CHECK_SOURCES_HEALTHY,
            Self::SourcesHealthStatus { .. } => message_type::SOURCES_HEALTH_STATUS,
            Self::AuthorizeProxyRequest { .. } => message_type::AUTHORIZE_PROXY_REQUEST,
            Self::ProxyRequestAuthorized { .. } => message_type::PROXY_REQUEST_AUTHORIZED,
            Self::ReauthorizeProxyStream { .. } => message_type::REAUTHORIZE_PROXY_STREAM,
            Self::EndProxyRequest { .. } => message_type::END_PROXY_REQUEST,
            Self::ReleaseToBroker { .. } => message_type::RELEASE_TO_BROKER,
            Self::BrokerRelease { .. } => message_type::BROKER_RELEASE,
            Self::SecretStore { .. } => message_type::SECRET_STORE,
            Self::SecretRelease { .. } => message_type::SECRET_RELEASE,
            Self::SecretReleased { .. } => message_type::SECRET_RELEASED,
            Self::ScramVerifierRelease { .. } => message_type::SCRAM_VERIFIER_RELEASE,
            Self::ScramVerifierReleased { .. } => message_type::SCRAM_VERIFIER_RELEASED,
            Self::PasswordHashRelease { .. } => message_type::PASSWORD_HASH_RELEASE,
            Self::PasswordHashReleased { .. } => message_type::PASSWORD_HASH_RELEASED,
            Self::AuthorizeDbConnection { .. } => message_type::AUTHORIZE_DB_CONNECTION,
            Self::DbConnectionAuthorized { .. } => message_type::DB_CONNECTION_AUTHORIZED,
            Self::ProviderMint { .. } => message_type::PROVIDER_MINT,
            Self::ProviderMintIntent { .. } => message_type::PROVIDER_MINT_INTENT,
            Self::ProviderMintComplete { .. } => message_type::PROVIDER_MINT_COMPLETE,
            Self::ProviderMintVerdict { .. } => message_type::PROVIDER_MINT_VERDICT,
            Self::ProviderRevokeOrdersRequest => message_type::PROVIDER_REVOKE_ORDERS_REQUEST,
            Self::ProviderRevokeOrders { .. } => message_type::PROVIDER_REVOKE_ORDERS,
            Self::ProviderRevokeReport { .. } => message_type::PROVIDER_REVOKE_REPORT,
            Self::ProviderRevokeRequest { .. } => message_type::PROVIDER_REVOKE_REQUEST,
            Self::ProviderLeasesRequest => message_type::PROVIDER_LEASES_REQUEST,
            Self::ProviderLeases { .. } => message_type::PROVIDER_LEASES,
            Self::IncidentReportRequest => message_type::INCIDENT_REPORT_REQUEST,
            Self::IncidentReport { .. } => message_type::INCIDENT_REPORT,
            Self::RotationWorkRequest => message_type::ROTATION_WORK_REQUEST,
            Self::RotationWork { .. } => message_type::ROTATION_WORK,
            Self::FrozenSourcesRequest => message_type::FROZEN_SOURCES_REQUEST,
            Self::FrozenSources { .. } => message_type::FROZEN_SOURCES,
            Self::MonitorCursorRequest { .. } => message_type::MONITOR_CURSOR_REQUEST,
            Self::MonitorCursor { .. } => message_type::MONITOR_CURSOR,
            Self::MonitorRecordIncidents { .. } => message_type::MONITOR_RECORD_INCIDENTS,
            Self::MonitorIncidentsRecorded { .. } => message_type::MONITOR_INCIDENTS_RECORDED,
            Self::MonitorRecordGap { .. } => message_type::MONITOR_RECORD_GAP,
            Self::MonitorAckCursor { .. } => message_type::MONITOR_ACK_CURSOR,
            Self::AppJwtSign { .. } => message_type::APP_JWT_SIGN,
            Self::AppJwtSignature { .. } => message_type::APP_JWT_SIGNATURE,
            Self::ProviderInspectReport { .. } => message_type::PROVIDER_INSPECT_REPORT,
            Self::ProviderInspectVerdict { .. } => message_type::PROVIDER_INSPECT_VERDICT,
            Self::RotationStart { .. } => message_type::ROTATION_START,
            Self::RotationAdvance { .. } => message_type::ROTATION_ADVANCE,
            Self::RotationAbort { .. } => message_type::ROTATION_ABORT,
            Self::RotationJobsRequest { .. } => message_type::ROTATION_JOBS_REQUEST,
            Self::RotationJobs { .. } => message_type::ROTATION_JOBS,
            Self::RotationJob { .. } => message_type::ROTATION_JOB,
            Self::RotationOrdersRequest => message_type::ROTATION_ORDERS_REQUEST,
            Self::RotationSchedulesRequest => message_type::ROTATION_SCHEDULES_REQUEST,
            Self::RotationSchedules { .. } => message_type::ROTATION_SCHEDULES,
            Self::AuditPull { .. } => message_type::AUDIT_PULL,
            Self::AuditBatch { .. } => message_type::AUDIT_BATCH,
            Self::ReceiptSubmit { .. } => message_type::RECEIPT_SUBMIT,
            Self::ShipperAck { .. } => message_type::SHIPPER_ACK,
            Self::AuditStatusRequest => message_type::AUDIT_STATUS_REQUEST,
            Self::AuditStatus { .. } => message_type::AUDIT_STATUS,
            Self::AuditEpochsRequest => message_type::AUDIT_EPOCHS_REQUEST,
            Self::AuditKeyRotate => message_type::AUDIT_KEY_ROTATE,
            Self::SigningKeyCreate { .. } => message_type::SIGNING_KEY_CREATE,
            Self::SigningKeyImport { .. } => message_type::SIGNING_KEY_IMPORT,
            Self::SigningKeyPublic { .. } => message_type::SIGNING_KEY_PUBLIC,
            Self::SigningKeyDelete { .. } => message_type::SIGNING_KEY_DELETE,
            Self::IncidentBlocksClear { .. } => message_type::INCIDENT_BLOCKS_CLEAR,
            Self::IncidentClearRequest { .. } => message_type::INCIDENT_CLEAR_REQUEST,
            Self::IncidentClearReply { .. } => message_type::INCIDENT_CLEAR_REPLY,
            Self::IncidentBlocksCleared { .. } => message_type::INCIDENT_BLOCKS_CLEARED,
            Self::AuditEpochs { .. } => message_type::AUDIT_EPOCHS,
            Self::AuditHistoryPull { .. } => message_type::AUDIT_HISTORY_PULL,
            Self::FenceStatusRequest => message_type::FENCE_STATUS_REQUEST,
            Self::FenceStatus { .. } => message_type::FENCE_STATUS,
            Self::FenceSubmit { .. } => message_type::FENCE_SUBMIT,
            Self::SealRun { .. } => message_type::SEAL_RUN,
            Self::SealResult { .. } => message_type::SEAL_RESULT,
            Self::SealQuorumRequest { .. } => message_type::SEAL_QUORUM_REQUEST,
            Self::SealQuorumReply { .. } => message_type::SEAL_QUORUM_REPLY,
            Self::RotationOrders { .. } => message_type::ROTATION_ORDERS,
            Self::RotationReport { .. } => message_type::ROTATION_REPORT,
            Self::RotationCandidate { .. } => message_type::ROTATION_CANDIDATE,
            Self::RotationReconcile { .. } => message_type::ROTATION_RECONCILE,
            Self::TeamRequest { .. } => message_type::TEAM_REQUEST,
            Self::TeamRequestReply { .. } => message_type::TEAM_REQUEST_REPLY,
            Self::TeamExecute { .. } => message_type::TEAM_EXECUTE,
            Self::TeamOutcome { .. } => message_type::TEAM_OUTCOME,
            Self::TeamRosterRequest => message_type::TEAM_ROSTER_REQUEST,
            Self::TeamRoster { .. } => message_type::TEAM_ROSTER,
            Self::TeamPendingRequest => message_type::TEAM_PENDING_REQUEST,
            Self::KeySignTyped { .. } => message_type::KEY_SIGN_TYPED,
            Self::TeamPending { .. } => message_type::TEAM_PENDING,
            Self::SyncOfferRequest { .. } => message_type::SYNC_OFFER_REQUEST,
            Self::SyncOffer { .. } => message_type::SYNC_OFFER,
            Self::SyncExport { .. } => message_type::SYNC_EXPORT,
            Self::SyncExported { .. } => message_type::SYNC_EXPORTED,
            Self::SyncEntry { .. } => message_type::SYNC_ENTRY,
            Self::SyncSourceList { .. } => message_type::SYNC_SOURCE_LIST,
            Self::SyncImport { .. } => message_type::SYNC_IMPORT,
            Self::SyncCommit { .. } => message_type::SYNC_COMMIT,
            Self::SyncCommitted { .. } => message_type::SYNC_COMMITTED,
            Self::SecretRetire { .. } => message_type::SECRET_RETIRE,
            Self::SyncApprovalRequest { .. } => message_type::SYNC_APPROVAL_REQUEST,
            Self::ReauthorizeDbConnection { .. } => message_type::REAUTHORIZE_DB_CONNECTION,
            Self::EndDbConnection { .. } => message_type::END_DB_CONNECTION,
            Self::SubscribeDbRevokes { .. } => message_type::SUBSCRIBE_DB_REVOKES,
            Self::DbConnectionRevoked { .. } => message_type::DB_CONNECTION_REVOKED,
            Self::ActivationReceipt(_) => message_type::ACTIVATION_RECEIPT,
            Self::WatcherSessionBind { .. } => message_type::WATCHER_SESSION_BIND,
            Self::ActivationReceiptEnv(_) => message_type::ACTIVATION_RECEIPT_ENV,
            Self::WatcherSessionBindEnv { .. } => message_type::WATCHER_SESSION_BIND_ENV,
            Self::WatcherSessionBindScramVerifier { .. } => {
                message_type::WATCHER_SESSION_BIND_SCRAM_VERIFIER
            }
            Self::RuntimeRefused { .. } => message_type::RUNTIME_REFUSED,
            Self::Error(_) => message_type::ERROR,
        }
    }
}

/// The typed activation receipt (message type 66). The fields are the signed
/// body, in signing order, and the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationReceipt {
    pub issuer_id: [u8; 16],
    pub key_epoch: u64,
    pub audience: String,
    pub domain: String,
    pub deployment: String,
    pub service_id: [u8; 16],
    pub generation: u64,
    pub incarnation_id: [u8; 16],
    pub digest: [u8; 32],
    pub nonce: [u8; 16],
    pub session_id: [u8; 16],
    pub policy_epoch: u64,
    pub issued_at: u64,
    pub expires_at: u64,
    /// ES256 `r || s`, low S.
    pub signature: [u8; SIGNATURE_LEN],
}

/// One `(variable, static secret path)` a `WatcherSessionBindEnv` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvBinding {
    pub name: String,
    pub path: String,
}

/// One released variable. `Debug` never shows the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub name: String,
    pub value: SecretBytes,
}

/// The typed environment release (message type 71).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationReceiptEnv {
    pub receipt: ActivationReceipt,
    /// The prepared incarnation the variables are for.
    pub incarnation_id: [u8; 16],
    /// That incarnation's activation nonce.
    pub nonce: [u8; 16],
    pub entries: Vec<EnvVar>,
}

fn receipt_value(r: &ActivationReceipt) -> Value {
    Value::Array(vec![
        Value::Bytes(r.issuer_id.to_vec()),
        Value::Integer(r.key_epoch.into()),
        Value::Text(r.audience.clone()),
        Value::Text(r.domain.clone()),
        Value::Text(r.deployment.clone()),
        Value::Bytes(r.service_id.to_vec()),
        Value::Integer(r.generation.into()),
        Value::Bytes(r.incarnation_id.to_vec()),
        Value::Bytes(r.digest.to_vec()),
        Value::Bytes(r.nonce.to_vec()),
        Value::Bytes(r.session_id.to_vec()),
        Value::Integer(r.policy_epoch.into()),
        Value::Integer(r.issued_at.into()),
        Value::Integer(r.expires_at.into()),
        Value::Bytes(r.signature.to_vec()),
    ])
}

fn receipt_of(body: Value) -> Result<ActivationReceipt, DecodeError> {
    let [iss, kep, aud, dom, dep, srv, gen, inc, dig, non, sid, pep, iat, exp, sig] =
        array_n(body)?;
    let uint = |v: &Value, what: &'static str| as_u64(v).ok_or(DecodeError::Shape(what));
    Ok(ActivationReceipt {
        issuer_id: fixed(iss)?,
        key_epoch: uint(&kep, "key_epoch is not a uint")?,
        audience: text_val(aud)?,
        domain: text_val(dom)?,
        deployment: text_val(dep)?,
        service_id: fixed(srv)?,
        generation: uint(&gen, "generation is not a uint")?,
        incarnation_id: fixed(inc)?,
        digest: fixed(dig)?,
        nonce: fixed(non)?,
        session_id: fixed(sid)?,
        policy_epoch: uint(&pep, "policy_epoch is not a uint")?,
        issued_at: uint(&iat, "issued_at is not a uint")?,
        expires_at: uint(&exp, "expires_at is not a uint")?,
        signature: fixed(sig)?,
    })
}

fn pairs_of(value: Value) -> Result<Vec<[Value; 2]>, DecodeError> {
    let Value::Array(items) = value else {
        return Err(DecodeError::Shape("entries is not an array"));
    };
    items.into_iter().map(pair).collect()
}

/// Longest App JWT signing input one `AppJwtSign` carries. A header and the
/// three claims are about 120 bytes encoded, so this leaves room and no more.
pub const MAX_APP_JWT_INPUT: usize = 1024;
/// Longest signature one `AppJwtSignature` carries: an RSA modulus of 8192 bits.
pub const MAX_APP_JWT_SIGNATURE: usize = 1024;

/// Most provider leases or revocation orders one reply carries.
pub const MAX_PROVIDER_LEASES: usize = 256;
/// Most blocks one clear answers: the denial latch holds no more.
pub const MAX_CLEARED_BLOCKS: usize = 256;

/// `ProviderMintComplete.outcome`.
pub const PROVIDER_OUTCOME_MINTED: u8 = 0;
pub const PROVIDER_OUTCOME_NOT_ISSUED: u8 = 1;
pub const PROVIDER_OUTCOME_AMBIGUOUS: u8 = 2;
/// `ProviderMintComplete.scope_assurance`.
pub const PROVIDER_ASSURANCE_VERIFIED: u8 = 0;
pub const PROVIDER_ASSURANCE_UNVERIFIED: u8 = 1;
/// `ProviderInspectReport.outcome`.
pub const PROVIDER_INSPECT_ISSUED: u8 = 0;
pub const PROVIDER_INSPECT_NOT_ISSUED: u8 = 1;
pub const PROVIDER_INSPECT_UNKNOWN: u8 = 2;
/// `ProviderInspectVerdict.kind`: a credential was found and must be revoked,
/// the exposure is closed, or it stays unknown until its deadline.
pub const PROVIDER_INSPECT_VERDICT_REVOKE: u8 = 0;
pub const PROVIDER_INSPECT_VERDICT_CLOSED: u8 = 1;
pub const PROVIDER_INSPECT_VERDICT_UNKNOWN: u8 = 2;
/// `ProviderMintVerdict.kind`.
pub const PROVIDER_VERDICT_ACCEPTED: u8 = 0;
pub const PROVIDER_VERDICT_REJECTED: u8 = 1;
pub const PROVIDER_VERDICT_NOT_ISSUED: u8 = 2;
pub const PROVIDER_VERDICT_UNKNOWN: u8 = 3;
/// `ProviderRevokeReport.outcome` and `ProviderLeaseWire.revoke` (0 is none or ordered by state).
pub const PROVIDER_REVOKE_CONFIRMED: u8 = 0;
pub const PROVIDER_REVOKE_PENDING: u8 = 1;
pub const PROVIDER_REVOKE_UNSUPPORTED: u8 = 2;
pub const PROVIDER_REVOKE_FAILED: u8 = 3;
/// A rotation retire denied the old credential and sessions remain open.
pub const PROVIDER_REVOKE_RESIDUAL: u8 = 4;
/// `ProviderLeaseWire.state`.
pub const PROVIDER_LEASE_MINTING: u8 = 0;
pub const PROVIDER_LEASE_ACCEPTED: u8 = 1;
pub const PROVIDER_LEASE_REJECTED: u8 = 2;
pub const PROVIDER_LEASE_NOT_ISSUED: u8 = 3;
pub const PROVIDER_LEASE_UNKNOWN: u8 = 4;
/// `ProviderLeaseWire.revoke`.
pub const PROVIDER_LEASE_REVOKE_NONE: u8 = 0;
pub const PROVIDER_LEASE_REVOKE_ORDERED: u8 = 1;
pub const PROVIDER_LEASE_REVOKE_CONFIRMED: u8 = 2;
pub const PROVIDER_LEASE_REVOKE_PENDING: u8 = 3;
pub const PROVIDER_LEASE_REVOKE_UNSUPPORTED: u8 = 4;
pub const PROVIDER_LEASE_REVOKE_FAILED: u8 = 5;

/// One revocation a broker must carry out. A digest, never a handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderOrderWire {
    pub operation_id: [u8; 16],
    pub handle_digest: [u8; 32],
}

/// One provider lease as the wire shows it. `provider_expires_at` is 0 when no
/// credential is known. No handle and no secret are ever in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderLeaseWire {
    pub operation_id: [u8; 16],
    pub session_id: [u8; 16],
    pub state: u8,
    pub violation: u8,
    pub revoke: u8,
    pub local_expires_at: u64,
    pub provider_expires_at: u64,
    pub granted_scopes: Vec<String>,
    pub non_revocable_copy: bool,
}

/// One protocol frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub request_id: RequestId,
    pub message: Message,
}

/// Why a frame was rejected. [`DecodeError::code`] maps it to the wire error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// Length prefix outside 1..=[`MAX_PAYLOAD_LEN`].
    Length(u32),
    /// The payload is not well-formed CBOR.
    Cbor(String),
    /// Bytes follow the frame array.
    TrailingBytes,
    /// A float appears anywhere in the payload.
    Float,
    /// A tag appears anywhere in the payload.
    Tag,
    /// Arrays or maps nest deeper than [`MAX_DEPTH`].
    TooDeep,
    /// A string is longer than [`MAX_STRING_LEN`].
    StringTooLong,
    /// A map repeats a key.
    DuplicateKey,
    /// The encoding is not the deterministic one: indefinite lengths,
    /// non-minimal heads, or unsorted map keys.
    NonCanonical,
    /// The payload is not `[version, message_type, request_id, body]`, or the
    /// body does not match the message type's schema.
    Shape(&'static str),
    UnsupportedVersion(u64),
    UnknownMessageType(u64),
}

impl DecodeError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::UnsupportedVersion(_) => ErrorCode::UnsupportedVersion,
            Self::UnknownMessageType(_) => ErrorCode::UnknownMessageType,
            _ => ErrorCode::Malformed,
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length(n) => write!(f, "payload length {n} outside 1..={MAX_PAYLOAD_LEN}"),
            Self::Cbor(e) => write!(f, "invalid CBOR: {e}"),
            Self::TrailingBytes => f.write_str("trailing bytes after frame"),
            Self::Float => f.write_str("float not allowed"),
            Self::Tag => f.write_str("tag not allowed"),
            Self::TooDeep => write!(f, "nesting deeper than {MAX_DEPTH}"),
            Self::StringTooLong => write!(f, "string longer than {MAX_STRING_LEN} bytes"),
            Self::DuplicateKey => f.write_str("duplicate map key"),
            Self::NonCanonical => f.write_str("non-deterministic CBOR encoding"),
            Self::Shape(what) => write!(f, "bad frame shape: {what}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported version {v}"),
            Self::UnknownMessageType(t) => write!(f, "unknown message type {t}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Validates a length prefix and returns the payload length.
pub fn check_length(prefix: [u8; LENGTH_PREFIX_LEN]) -> Result<usize, DecodeError> {
    let len = u32::from_be_bytes(prefix);
    match usize::try_from(len) {
        Ok(n) if (1..=MAX_PAYLOAD_LEN).contains(&n) => Ok(n),
        _ => Err(DecodeError::Length(len)),
    }
}

impl Frame {
    /// Encodes the payload, without the length prefix, as deterministic CBOR.
    pub fn encode_payload(&self) -> Vec<u8> {
        let body = match &self.message {
            Message::Ping(b) | Message::Pong(b) => Value::Bytes(b.clone()),
            Message::KeyCreate | Message::KeyCreateSecp256k1 => Value::Bytes(Vec::new()),
            Message::SignatureRecoverable(sig) => Value::Bytes(sig.to_vec()),
            Message::KeyInfo { key_id, public_key } => Value::Array(vec![
                Value::Bytes(key_id.to_vec()),
                Value::Bytes(public_key.to_vec()),
            ]),
            Message::KeyInspect(key_id) => Value::Bytes(key_id.to_vec()),
            Message::KeySign { key_id, message } => Value::Array(vec![
                Value::Bytes(key_id.to_vec()),
                Value::Bytes(message.clone()),
            ]),
            Message::KeySignTyped {
                key_id,
                format,
                nonce,
                approved_digest,
                payload,
            } => Value::Array(vec![
                Value::Bytes(key_id.to_vec()),
                Value::Integer((*format as u64).into()),
                Value::Integer((*nonce).into()),
                Value::Bytes(approved_digest.to_vec()),
                Value::Bytes(payload.clone()),
            ]),
            Message::KeyDelete(key_id) => Value::Bytes(key_id.to_vec()),
            Message::Signature(sig) => Value::Bytes(sig.to_vec()),
            Message::PolicyApply { policy } => Value::Bytes(policy.clone()),
            Message::PolicyApplied { policy_epoch } => Value::Integer((*policy_epoch).into()),
            Message::VaultInit
            | Message::ControlOk
            | Message::ConfirmReconcile
            | Message::CheckSourcesHealthy => Value::Bytes(Vec::new()),
            Message::VaultImport {
                owner_uid,
                path,
                tier,
                provider,
                material,
            } => Value::Array(vec![
                Value::Integer((*owner_uid as u64).into()),
                Value::Text(path.clone()),
                Value::Integer((*tier as u64).into()),
                Value::Text(provider.clone()),
                Value::Bytes(material.clone()),
            ]),
            Message::VaultImportNew {
                owner_uid,
                path,
                tier,
                provider,
                material,
            } => Value::Array(vec![
                Value::Integer((*owner_uid as u64).into()),
                Value::Text(path.clone()),
                Value::Integer((*tier as u64).into()),
                Value::Text(provider.clone()),
                Value::Bytes(material.expose().to_vec()),
            ]),
            Message::VaultVersion { version } => Value::Integer((*version).into()),
            Message::VaultRetire { path, version } => Value::Array(vec![
                Value::Text(path.clone()),
                Value::Integer((*version).into()),
            ]),
            Message::SessionPrepare {
                service_id,
                incarnation_id,
                nonce,
                digest,
                job_deadline,
                path,
                tier,
                assurance,
                local_lifetime_secs,
                upstream_lifetime_secs,
                scopes,
                destination,
                delivery_mode,
            } => Value::Array(vec![
                Value::Bytes(service_id.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Bytes(nonce.to_vec()),
                Value::Bytes(digest.to_vec()),
                match job_deadline {
                    Some(d) => Value::Array(vec![Value::Integer((*d).into())]),
                    None => Value::Array(vec![]),
                },
                Value::Text(path.clone()),
                Value::Integer((*tier as u64).into()),
                Value::Integer((*assurance as u64).into()),
                Value::Integer((*local_lifetime_secs).into()),
                match upstream_lifetime_secs {
                    Some(u) => Value::Array(vec![Value::Integer((*u).into())]),
                    None => Value::Array(vec![]),
                },
                Value::Array(scopes.iter().cloned().map(Value::Text).collect()),
                match destination {
                    Some(d) => Value::Array(vec![Value::Text(d.clone())]),
                    None => Value::Array(vec![]),
                },
                Value::Integer((*delivery_mode as u64).into()),
            ]),
            Message::SessionPrepared { session_id } => Value::Bytes(session_id.to_vec()),
            Message::OperatorSessionBind {
                owner_uid,
                service_id,
                incarnation_id,
                nonce,
                digest,
                path,
                tier,
                local_lifetime_secs,
                scopes,
                destination,
            } => Value::Array(vec![
                Value::Integer((*owner_uid).into()),
                Value::Bytes(service_id.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Bytes(nonce.to_vec()),
                Value::Bytes(digest.to_vec()),
                Value::Text(path.clone()),
                Value::Integer((*tier as u64).into()),
                Value::Integer((*local_lifetime_secs).into()),
                Value::Array(scopes.iter().cloned().map(Value::Text).collect()),
                Value::Text(destination.clone()),
            ]),
            Message::WatcherSessionBind {
                session_id,
                domain,
                deployment,
                service_id,
                generation,
                incarnation_id,
                digest,
                nonce,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Text(domain.clone()),
                Value::Text(deployment.clone()),
                Value::Bytes(service_id.to_vec()),
                Value::Integer((*generation).into()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Bytes(digest.to_vec()),
                Value::Bytes(nonce.to_vec()),
            ]),
            Message::SessionBind {
                session_id,
                service_id,
                incarnation_id,
                nonce,
                digest,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(service_id.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Bytes(nonce.to_vec()),
                Value::Bytes(digest.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::SessionAuthorizeUse {
                session_id,
                incarnation_id,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::SessionUses {
                session_id,
                expires_at,
                policy_epoch,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Integer((*expires_at).into()),
                Value::Integer((*policy_epoch).into()),
            ]),
            Message::SessionRenew {
                session_id,
                incarnation_id,
                service_id,
                digest,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Bytes(service_id.to_vec()),
                Value::Bytes(digest.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::OperatorSessionRenew {
                owner_uid,
                session_id,
                incarnation_id,
                service_id,
                digest,
                observed_at,
            } => Value::Array(vec![
                Value::Integer((*owner_uid).into()),
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Bytes(service_id.to_vec()),
                Value::Bytes(digest.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::SessionRenewed {
                session_id,
                expires_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Integer((*expires_at).into()),
            ]),
            Message::SessionDeny {
                scope_kind,
                scope_id,
            } => Value::Array(vec![
                Value::Integer((*scope_kind as u64).into()),
                Value::Bytes(scope_id.clone()),
            ]),
            Message::EmergencyStop {
                scope_kind,
                scope_id,
            } => Value::Array(vec![
                Value::Integer((*scope_kind as u64).into()),
                Value::Bytes(scope_id.clone()),
            ]),
            Message::ReportSourceHealth { source, healthy } => {
                Value::Array(vec![Value::Text(source.clone()), Value::Bool(*healthy)])
            }
            Message::SourcesHealthStatus {
                healthy,
                degraded_optional,
            } => Value::Array(vec![
                Value::Bool(*healthy),
                Value::Array(degraded_optional.iter().cloned().map(Value::Text).collect()),
            ]),
            Message::AuthorizeProxyRequest {
                session_id,
                path,
                scopes,
                request,
                incarnation_id,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Text(path.clone()),
                Value::Array(scopes.iter().cloned().map(Value::Text).collect()),
                request.to_cbor_value(),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::ProxyRequestAuthorized {
                session_id,
                request_hash,
                authorized_at,
                expires_at,
                policy_epoch,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(request_hash.to_vec()),
                Value::Integer((*authorized_at).into()),
                Value::Integer((*expires_at).into()),
                Value::Integer((*policy_epoch).into()),
            ]),
            Message::ReauthorizeProxyStream {
                session_id,
                request_hash,
                incarnation_id,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(request_hash.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::EndProxyRequest {
                session_id,
                request_hash,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(request_hash.to_vec()),
            ]),
            Message::ReleaseToBroker {
                session_id,
                path,
                scopes,
                destination,
                incarnation_id,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Text(path.clone()),
                Value::Array(scopes.iter().cloned().map(Value::Text).collect()),
                match destination {
                    Some(d) => Value::Array(vec![Value::Text(d.clone())]),
                    None => Value::Array(vec![]),
                },
                Value::Bytes(incarnation_id.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::BrokerRelease {
                session_id,
                path,
                version,
                expires_at,
                secret,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Text(path.clone()),
                Value::Integer((*version).into()),
                Value::Integer((*expires_at).into()),
                Value::Bytes(secret.clone()),
            ]),
            Message::SecretStore {
                owner_uid,
                path,
                secret,
            } => Value::Array(vec![
                Value::Integer((*owner_uid as u64).into()),
                Value::Text(path.clone()),
                Value::Bytes(secret.expose().to_vec()),
            ]),
            Message::SecretRelease { path } => Value::Array(vec![Value::Text(path.clone())]),
            Message::SecretReleased {
                path,
                version,
                secret,
            } => Value::Array(vec![
                Value::Text(path.clone()),
                Value::Integer((*version).into()),
                Value::Bytes(secret.expose().to_vec()),
            ]),
            Message::ScramVerifierRelease { path } => Value::Array(vec![Value::Text(path.clone())]),
            Message::ScramVerifierReleased {
                path,
                version,
                verifier,
            } => Value::Array(vec![
                Value::Text(path.clone()),
                Value::Integer((*version).into()),
                Value::Bytes(verifier.expose().to_vec()),
            ]),
            Message::PasswordHashRelease { path } => Value::Array(vec![Value::Text(path.clone())]),
            Message::PasswordHashReleased { path, version, phc } => Value::Array(vec![
                Value::Text(path.clone()),
                Value::Integer((*version).into()),
                Value::Bytes(phc.expose().to_vec()),
            ]),
            Message::ProviderMint {
                session_id,
                path,
                scopes,
                destination,
                upstream_lifetime_secs,
                incarnation_id,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Text(path.clone()),
                text_array(scopes),
                Value::Text(destination.clone()),
                Value::Integer((*upstream_lifetime_secs).into()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::ProviderMintIntent {
                operation_id,
                session_id,
                identity,
                path,
                scopes,
                requested_upstream_secs,
                issued_at,
                deadline,
            } => Value::Array(vec![
                Value::Bytes(operation_id.to_vec()),
                Value::Bytes(session_id.to_vec()),
                Value::Text(identity.clone()),
                Value::Text(path.clone()),
                text_array(scopes),
                Value::Integer((*requested_upstream_secs).into()),
                Value::Integer((*issued_at).into()),
                Value::Integer((*deadline).into()),
            ]),
            Message::ProviderMintComplete {
                operation_id,
                outcome,
                granted_scopes,
                provider_expires_at,
                handle_digest,
                scope_assurance,
            } => Value::Array(vec![
                Value::Bytes(operation_id.to_vec()),
                Value::Integer((*outcome as u64).into()),
                text_array(granted_scopes),
                Value::Integer((*provider_expires_at).into()),
                Value::Bytes(handle_digest.to_vec()),
                Value::Integer((*scope_assurance as u64).into()),
            ]),
            Message::ProviderMintVerdict {
                kind,
                local_expires_at,
                provider_expires_at,
                violation,
                revoke_required,
                exposure_until,
            } => Value::Array(vec![
                Value::Integer((*kind as u64).into()),
                Value::Integer((*local_expires_at).into()),
                Value::Integer((*provider_expires_at).into()),
                Value::Integer((*violation as u64).into()),
                Value::Bool(*revoke_required),
                Value::Integer((*exposure_until).into()),
            ]),
            Message::RotationStart {
                path,
                lease,
                deadline_secs,
                overlap_secs,
            } => Value::Array(vec![
                Value::Text(path.clone()),
                rotation_wire::opt_id_value(lease),
                Value::Integer((*deadline_secs).into()),
                Value::Integer((*overlap_secs).into()),
            ]),
            Message::RotationAdvance { job_id, step } => Value::Array(vec![
                Value::Bytes(job_id.to_vec()),
                Value::Integer((*step as u64).into()),
            ]),
            Message::RotationAbort { job_id } | Message::RotationReconcile { job_id } => {
                Value::Array(vec![Value::Bytes(job_id.to_vec())])
            }
            Message::RotationJobsRequest { job } => {
                Value::Array(vec![rotation_wire::opt_id_value(job)])
            }
            Message::RotationJobs { jobs } => rotation_wire::jobs_value(jobs),
            Message::RotationSchedules { schedules } => rotation_wire::schedules_value(schedules),
            Message::AuditPull { after, max } => audit_wire::pull_value(*after, *max),
            Message::AuditBatch { batch } => audit_wire::batch_value(batch),
            Message::ReceiptSubmit { receipt, signature } => {
                audit_wire::receipt_value(receipt, signature)
            }
            Message::ShipperAck { sequence } => {
                Value::Array(vec![Value::Integer((*sequence).into())])
            }
            Message::AuditStatus { status } => audit_wire::status_value(status),
            Message::AuditEpochs { epochs } => audit_wire::epochs_value(epochs),
            Message::AuditHistoryPull { epoch, after, max } => {
                audit_wire::history_pull_value(*epoch, *after, *max)
            }
            Message::FenceStatus { status } => fence_wire::status_value(status),
            Message::FenceSubmit { kind, evidence } => fence_wire::submit_value(*kind, evidence),
            Message::SealRun { run } => seal_wire::run_value(run),
            Message::SealResult { result } => seal_wire::result_value(result),
            Message::SealQuorumRequest { request } => seal_wire::quorum_request_value(request),
            Message::SealQuorumReply { request, payload } => {
                seal_wire::quorum_reply_value(request, payload)
            }
            Message::RotationJob { job } => rotation_wire::job_body(job),
            Message::RotationOrders { orders } => rotation_wire::orders_value(orders),
            Message::RotationReport {
                job_id,
                kind,
                candidate,
                outcome,
            } => Value::Array(vec![
                Value::Bytes(job_id.to_vec()),
                Value::Integer((*kind as u64).into()),
                Value::Bytes(candidate.to_vec()),
                Value::Integer((*outcome as u64).into()),
            ]),
            Message::RotationCandidate {
                job_id,
                handle,
                secret,
            } => Value::Array(vec![
                Value::Bytes(job_id.to_vec()),
                Value::Bytes(handle.to_vec()),
                Value::Bytes(secret.expose().to_vec()),
            ]),
            Message::TeamRequest { request } => team_wire::request_value(request),
            Message::TeamRequestReply { request } => team_wire::blob_value(request),
            Message::TeamExecute { bundle } => team_wire::blob_value(bundle),
            Message::TeamOutcome { outcome } => team_wire::outcome_value(outcome),
            Message::TeamRoster { roster } => team_wire::blob_value(roster),
            Message::TeamPending { items } => team_wire::pending_value(items),
            Message::TeamRosterRequest | Message::TeamPendingRequest => Value::Bytes(Vec::new()),
            Message::SigningKeyCreate {
                name,
                owner_uid,
                tier,
            } => Value::Array(vec![
                Value::Text(name.clone()),
                Value::Integer((*owner_uid as u64).into()),
                Value::Integer((*tier as u64).into()),
            ]),
            Message::SigningKeyImport {
                name,
                owner_uid,
                tier,
                key,
            } => Value::Array(vec![
                Value::Text(name.clone()),
                Value::Integer((*owner_uid as u64).into()),
                Value::Integer((*tier as u64).into()),
                Value::Bytes(key.expose().to_vec()),
            ]),
            Message::SigningKeyPublic { name } | Message::SigningKeyDelete { name } => {
                Value::Array(vec![Value::Text(name.clone())])
            }
            Message::RotationOrdersRequest
            | Message::RotationSchedulesRequest
            | Message::AuditStatusRequest
            | Message::AuditEpochsRequest
            | Message::AuditKeyRotate
            | Message::FenceStatusRequest
            | Message::ProviderRevokeOrdersRequest
            | Message::ProviderLeasesRequest
            | Message::IncidentReportRequest
            | Message::RotationWorkRequest
            | Message::FrozenSourcesRequest => Value::Bytes(Vec::new()),
            Message::IncidentBlocksClear { bundle } => Value::Bytes(bundle.clone()),
            Message::IncidentClearRequest { validity_secs } => {
                Value::Array(vec![Value::Integer((*validity_secs).into())])
            }
            Message::IncidentClearReply { request, payload } => {
                seal_wire::quorum_reply_value(request, payload)
            }
            Message::SyncOfferRequest { request } => sync_wire::offer_request_value(request),
            Message::SyncOffer { offer } => sync_wire::offer_value(offer),
            Message::SyncExport { export } => sync_wire::export_value(export),
            Message::SyncExported { exported } => sync_wire::exported_value(exported),
            Message::SyncEntry { entry } => sync_wire::entry_value(entry),
            Message::SyncSourceList { list } => sync_wire::source_list_value(list),
            Message::SyncImport { import } => sync_wire::import_value(import),
            Message::SyncCommit { key_hash } => sync_wire::key_hash_value(key_hash),
            Message::SyncCommitted { committed } => sync_wire::committed_value(committed),
            Message::SecretRetire { path } => sync_wire::path_value(path),
            Message::SyncApprovalRequest { approval } => {
                sync_wire::approval_request_value(approval)
            }
            Message::IncidentBlocksCleared { leases, sources } => Value::Array(vec![
                Value::Array(leases.iter().map(|l| Value::Bytes(l.to_vec())).collect()),
                text_array(sources),
            ]),
            Message::IncidentReport { incidents } => monitor_wire::incident_views_value(incidents),
            Message::RotationWork { items } => monitor_wire::rotation_value(items),
            Message::FrozenSources { sources } => text_array(sources),
            Message::MonitorCursorRequest { source } => {
                Value::Array(vec![Value::Text(source.clone())])
            }
            Message::MonitorCursor { cursor } => monitor_wire::opt_cursor_value(cursor),
            Message::MonitorRecordIncidents { incidents } => {
                monitor_wire::monitor_incidents_value(incidents)
            }
            Message::MonitorIncidentsRecorded { outcome } => monitor_wire::outcome_value(outcome),
            Message::MonitorRecordGap { gap } => monitor_wire::gap_value(gap),
            Message::MonitorAckCursor { cursor, incidents } => {
                monitor_wire::ack_value(cursor, incidents)
            }
            Message::AppJwtSign {
                path,
                signing_input,
            } => Value::Array(vec![
                Value::Text(path.clone()),
                Value::Bytes(signing_input.clone()),
            ]),
            Message::AppJwtSignature { signature } => {
                Value::Array(vec![Value::Bytes(signature.clone())])
            }
            Message::ProviderInspectReport {
                operation_id,
                outcome,
                handle_digest,
                provider_expires_at,
            } => Value::Array(vec![
                Value::Bytes(operation_id.to_vec()),
                Value::Integer((*outcome as u64).into()),
                Value::Bytes(handle_digest.to_vec()),
                Value::Integer((*provider_expires_at).into()),
            ]),
            Message::ProviderInspectVerdict {
                kind,
                exposure_until,
            } => Value::Array(vec![
                Value::Integer((*kind as u64).into()),
                Value::Integer((*exposure_until).into()),
            ]),
            Message::ProviderRevokeOrders { orders } => Value::Array(
                orders
                    .iter()
                    .map(|o| {
                        Value::Array(vec![
                            Value::Bytes(o.operation_id.to_vec()),
                            Value::Bytes(o.handle_digest.to_vec()),
                        ])
                    })
                    .collect(),
            ),
            Message::ProviderRevokeReport {
                operation_id,
                outcome,
            } => Value::Array(vec![
                Value::Bytes(operation_id.to_vec()),
                Value::Integer((*outcome as u64).into()),
            ]),
            Message::ProviderRevokeRequest { operation_id } => {
                Value::Array(vec![Value::Bytes(operation_id.to_vec())])
            }
            Message::ProviderLeases { leases } => Value::Array(
                leases
                    .iter()
                    .map(|l| {
                        Value::Array(vec![
                            Value::Bytes(l.operation_id.to_vec()),
                            Value::Bytes(l.session_id.to_vec()),
                            Value::Integer((l.state as u64).into()),
                            Value::Integer((l.violation as u64).into()),
                            Value::Integer((l.revoke as u64).into()),
                            Value::Integer(l.local_expires_at.into()),
                            Value::Integer(l.provider_expires_at.into()),
                            text_array(&l.granted_scopes),
                            Value::Bool(l.non_revocable_copy),
                        ])
                    })
                    .collect(),
            ),
            Message::AuthorizeDbConnection {
                session_id,
                path,
                destination,
                database,
                role,
                scopes,
                client_uid,
                connection_id,
                incarnation_id,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Text(path.clone()),
                Value::Text(destination.clone()),
                Value::Text(database.clone()),
                Value::Text(role.clone()),
                Value::Array(scopes.iter().cloned().map(Value::Text).collect()),
                Value::Integer((*client_uid as u64).into()),
                Value::Bytes(connection_id.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::DbConnectionAuthorized {
                session_id,
                connection_hash,
                authorized_at,
                expires_at,
                policy_epoch,
                version,
                secret,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(connection_hash.to_vec()),
                Value::Integer((*authorized_at).into()),
                Value::Integer((*expires_at).into()),
                Value::Integer((*policy_epoch).into()),
                Value::Integer((*version).into()),
                Value::Bytes(secret.expose().to_vec()),
            ]),
            Message::ReauthorizeDbConnection {
                session_id,
                connection_hash,
                incarnation_id,
                observed_at,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(connection_hash.to_vec()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Integer((*observed_at).into()),
            ]),
            Message::EndDbConnection {
                session_id,
                connection_hash,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(connection_hash.to_vec()),
            ]),
            Message::SubscribeDbRevokes { session_id } => {
                Value::Array(vec![Value::Bytes(session_id.to_vec())])
            }
            Message::DbConnectionRevoked {
                session_id,
                connection_hash,
                code,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Bytes(connection_hash.to_vec()),
                Value::Integer((*code).into()),
            ]),
            Message::ActivationReceipt(r) => receipt_value(r),
            Message::ActivationReceiptEnv(e) => Value::Array(vec![
                receipt_value(&e.receipt),
                Value::Bytes(e.incarnation_id.to_vec()),
                Value::Bytes(e.nonce.to_vec()),
                Value::Array(
                    e.entries
                        .iter()
                        .map(|v| {
                            Value::Array(vec![
                                Value::Text(v.name.clone()),
                                Value::Bytes(v.value.expose().to_vec()),
                            ])
                        })
                        .collect(),
                ),
            ]),
            Message::WatcherSessionBindScramVerifier {
                session_id,
                domain,
                deployment,
                service_id,
                generation,
                incarnation_id,
                digest,
                nonce,
                variable,
                path,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Text(domain.clone()),
                Value::Text(deployment.clone()),
                Value::Bytes(service_id.to_vec()),
                Value::Integer((*generation).into()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Bytes(digest.to_vec()),
                Value::Bytes(nonce.to_vec()),
                Value::Text(variable.clone()),
                Value::Text(path.clone()),
            ]),
            Message::WatcherSessionBindEnv {
                session_id,
                domain,
                deployment,
                service_id,
                generation,
                incarnation_id,
                digest,
                nonce,
                env,
            } => Value::Array(vec![
                Value::Bytes(session_id.to_vec()),
                Value::Text(domain.clone()),
                Value::Text(deployment.clone()),
                Value::Bytes(service_id.to_vec()),
                Value::Integer((*generation).into()),
                Value::Bytes(incarnation_id.to_vec()),
                Value::Bytes(digest.to_vec()),
                Value::Bytes(nonce.to_vec()),
                Value::Array(
                    env.iter()
                        .map(|b| {
                            Value::Array(vec![
                                Value::Text(b.name.clone()),
                                Value::Text(b.path.clone()),
                            ])
                        })
                        .collect(),
                ),
            ]),
            Message::RuntimeRefused { code, reason } => Value::Array(vec![
                Value::Integer((*code as u64).into()),
                Value::Text(reason.clone()),
            ]),
            Message::Error(code) => Value::Integer((*code as u64).into()),
        };
        let value = Value::Array(vec![
            Value::Integer(VERSION.into()),
            Value::Integer(self.message.message_type().into()),
            Value::Bytes(self.request_id.to_vec()),
            body,
        ]);
        encode_value(&value)
    }

    /// Encodes the full frame: length prefix followed by payload.
    ///
    /// Panics if the payload exceeds [`MAX_PAYLOAD_LEN`]; callers bound bodies
    /// by [`MAX_STRING_LEN`], which keeps every registered message far below it.
    pub fn encode(&self) -> Vec<u8> {
        let payload = self.encode_payload();
        assert!(payload.len() <= MAX_PAYLOAD_LEN, "frame payload too large");
        let mut out = Vec::with_capacity(LENGTH_PREFIX_LEN + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&payload);
        out
    }

    /// Decodes and validates one payload (the bytes after the length prefix).
    pub fn decode_payload(payload: &[u8]) -> Result<Self, DecodeError> {
        if payload.is_empty() || payload.len() > MAX_PAYLOAD_LEN {
            return Err(DecodeError::Length(payload.len() as u32));
        }
        let mut rest = payload;
        let value: Value =
            ciborium::de::from_reader_with_recursion_limit(&mut rest, DECODER_RECURSION_LIMIT)
                .map_err(|e| match e {
                    ciborium::de::Error::RecursionLimitExceeded => DecodeError::TooDeep,
                    other => DecodeError::Cbor(format!("{other:?}")),
                })?;
        if !rest.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        check_value(&value, 1)?;
        // ciborium always emits definite lengths and minimal heads, so any
        // difference between the input and its re-encoding is a
        // non-deterministic encoding.
        let reencoded = zeroize::Zeroizing::new(encode_value(&value));
        if reencoded.as_slice() != payload {
            return Err(DecodeError::NonCanonical);
        }
        Self::from_value(value)
    }

    fn from_value(value: Value) -> Result<Self, DecodeError> {
        let Value::Array(items) = value else {
            return Err(DecodeError::Shape("frame is not an array"));
        };
        let [version, message_type, request_id, body]: [Value; 4] = items
            .try_into()
            .map_err(|_| DecodeError::Shape("frame array does not have 4 items"))?;
        let version = as_u64(&version).ok_or(DecodeError::Shape("version is not a uint"))?;
        if version != VERSION {
            return Err(DecodeError::UnsupportedVersion(version));
        }
        let message_type =
            as_u64(&message_type).ok_or(DecodeError::Shape("message type is not a uint"))?;
        let request_id: RequestId = match request_id {
            Value::Bytes(b) => b
                .try_into()
                .map_err(|_| DecodeError::Shape("request ID is not 16 bytes"))?,
            _ => return Err(DecodeError::Shape("request ID is not a byte string")),
        };
        let message = match message_type {
            message_type::PING | message_type::PONG => {
                let Value::Bytes(b) = body else {
                    return Err(DecodeError::Shape("body is not a byte string"));
                };
                if message_type == message_type::PING {
                    Message::Ping(b)
                } else {
                    Message::Pong(b)
                }
            }
            message_type::KEY_CREATE => match body {
                Value::Bytes(b) if b.is_empty() => Message::KeyCreate,
                _ => return Err(DecodeError::Shape("body is not an empty byte string")),
            },
            message_type::KEY_INFO => {
                let [key_id, public_key] = pair(body)?;
                Message::KeyInfo {
                    key_id: fixed(key_id)?,
                    public_key: fixed(public_key)?,
                }
            }
            message_type::KEY_INSPECT => Message::KeyInspect(fixed(body)?),
            message_type::KEY_DELETE => Message::KeyDelete(fixed(body)?),
            message_type::KEY_SIGN => {
                let [key_id, message] = pair(body)?;
                let Value::Bytes(message) = message else {
                    return Err(DecodeError::Shape("message is not a byte string"));
                };
                Message::KeySign {
                    key_id: fixed(key_id)?,
                    message,
                }
            }
            message_type::KEY_SIGN_TYPED => {
                let [key_id, format, nonce, digest, payload] = array_n(body)?;
                let (Some(format), Some(nonce)) = (as_u64(&format), as_u64(&nonce)) else {
                    return Err(DecodeError::Shape("format or nonce is not an integer"));
                };
                let Value::Bytes(payload) = payload else {
                    return Err(DecodeError::Shape("payload is not a byte string"));
                };
                Message::KeySignTyped {
                    key_id: fixed(key_id)?,
                    format: u8::try_from(format)
                        .map_err(|_| DecodeError::Shape("format does not fit a byte"))?,
                    nonce,
                    approved_digest: fixed(digest)?,
                    payload,
                }
            }
            message_type::SIGNATURE => Message::Signature(fixed(body)?),
            message_type::SIGNATURE_RECOVERABLE => Message::SignatureRecoverable(fixed(body)?),
            message_type::KEY_CREATE_SECP256K1 => match body {
                Value::Bytes(b) if b.is_empty() => Message::KeyCreateSecp256k1,
                _ => return Err(DecodeError::Shape("KeyCreateSecp256k1 body must be empty")),
            },
            message_type::POLICY_APPLY => {
                let Value::Bytes(policy) = body else {
                    return Err(DecodeError::Shape("policy is not a byte string"));
                };
                Message::PolicyApply { policy }
            }
            message_type::POLICY_APPLIED => {
                let policy_epoch =
                    as_u64(&body).ok_or(DecodeError::Shape("policy_epoch is not a uint"))?;
                Message::PolicyApplied { policy_epoch }
            }
            message_type::VAULT_INIT => match body {
                Value::Bytes(b) if b.is_empty() => Message::VaultInit,
                _ => return Err(DecodeError::Shape("body is not an empty byte string")),
            },
            message_type::CONTROL_OK => match body {
                Value::Bytes(b) if b.is_empty() => Message::ControlOk,
                _ => return Err(DecodeError::Shape("body is not an empty byte string")),
            },
            message_type::VAULT_IMPORT => {
                let [uid_v, path_v, tier_v, prov_v, mat_v] = array_n(body)?;
                Message::VaultImport {
                    owner_uid: u32_val(&uid_v)?,
                    path: text_val(path_v)?,
                    tier: u8_val(&tier_v)?,
                    provider: text_val(prov_v)?,
                    material: bytes_val(mat_v)?,
                }
            }
            message_type::VAULT_IMPORT_NEW => {
                let [uid_v, path_v, tier_v, prov_v, mat_v] = array_n(body)?;
                Message::VaultImportNew {
                    owner_uid: u32_val(&uid_v)?,
                    path: text_val(path_v)?,
                    tier: u8_val(&tier_v)?,
                    provider: text_val(prov_v)?,
                    material: SecretBytes::new(bytes_val(mat_v)?),
                }
            }
            message_type::VAULT_VERSION => {
                let version = as_u64(&body).ok_or(DecodeError::Shape("version is not a uint"))?;
                Message::VaultVersion { version }
            }
            message_type::VAULT_RETIRE => {
                let [path_v, ver_v] = pair(body)?;
                Message::VaultRetire {
                    path: text_val(path_v)?,
                    version: as_u64(&ver_v).ok_or(DecodeError::Shape("version is not a uint"))?,
                }
            }
            message_type::SESSION_PREPARE => {
                let [sid_v, inc_v, nonce_v, dig_v, dead_v, path_v, tier_v, assur_v, local_v, upstream_v, scopes_v, dest_v, dm_v] =
                    array_n(body)?;
                let service_id = fixed(sid_v)?;
                let incarnation_id = fixed(inc_v)?;
                let nonce = fixed(nonce_v)?;
                let digest = fixed(dig_v)?;
                let Value::Array(dead_arr) = dead_v else {
                    return Err(DecodeError::Shape("job_deadline is not an array"));
                };
                let job_deadline = match dead_arr.as_slice() {
                    [] => None,
                    [v] => Some(as_u64(v).ok_or(DecodeError::Shape("job_deadline is not a uint"))?),
                    _ => return Err(DecodeError::Shape("job_deadline has >1 item")),
                };
                let path = text_val(path_v)?;
                let tier = u8_val(&tier_v)?;
                let assurance = u8_val(&assur_v)?;
                let local_lifetime_secs =
                    as_u64(&local_v).ok_or(DecodeError::Shape("local_lifetime is not a uint"))?;
                let Value::Array(up_arr) = upstream_v else {
                    return Err(DecodeError::Shape("upstream_lifetime is not an array"));
                };
                let upstream_lifetime_secs = match up_arr.as_slice() {
                    [] => None,
                    [v] => Some(
                        as_u64(v).ok_or(DecodeError::Shape("upstream_lifetime is not a uint"))?,
                    ),
                    _ => return Err(DecodeError::Shape("upstream_lifetime has >1 item")),
                };
                let Value::Array(sc_arr) = scopes_v else {
                    return Err(DecodeError::Shape("scopes is not an array"));
                };
                let mut scopes = Vec::with_capacity(sc_arr.len());
                for s in sc_arr {
                    scopes.push(text_val(s)?);
                }
                let Value::Array(d_arr) = dest_v else {
                    return Err(DecodeError::Shape("destination is not an array"));
                };
                let destination = match d_arr.as_slice() {
                    [] => None,
                    [v] => Some(text_val(v.clone())?),
                    _ => return Err(DecodeError::Shape("destination has >1 item")),
                };
                let delivery_mode = u8_val(&dm_v)?;
                Message::SessionPrepare {
                    service_id,
                    incarnation_id,
                    nonce,
                    digest,
                    job_deadline,
                    path,
                    tier,
                    assurance,
                    local_lifetime_secs,
                    upstream_lifetime_secs,
                    scopes,
                    destination,
                    delivery_mode,
                }
            }
            message_type::SESSION_PREPARED => Message::SessionPrepared {
                session_id: fixed(body)?,
            },
            message_type::OPERATOR_SESSION_BIND => {
                let [uid_v, srv_v, inc_v, nonce_v, dig_v, path_v, tier_v, local_v, scopes_v, dest_v] =
                    array_n(body)?;
                let Value::Array(sc_arr) = scopes_v else {
                    return Err(DecodeError::Shape("scopes is not an array"));
                };
                let mut scopes = Vec::with_capacity(sc_arr.len());
                for s in sc_arr {
                    scopes.push(text_val(s)?);
                }
                Message::OperatorSessionBind {
                    owner_uid: u32_val(&uid_v)?,
                    service_id: fixed(srv_v)?,
                    incarnation_id: fixed(inc_v)?,
                    nonce: fixed(nonce_v)?,
                    digest: fixed(dig_v)?,
                    path: text_val(path_v)?,
                    tier: u8_val(&tier_v)?,
                    local_lifetime_secs: as_u64(&local_v)
                        .ok_or(DecodeError::Shape("local_lifetime is not a uint"))?,
                    scopes,
                    destination: text_val(dest_v)?,
                }
            }
            message_type::WATCHER_SESSION_BIND => {
                let [sid_v, dom_v, dep_v, srv_v, gen_v, inc_v, dig_v, nonce_v] = array_n(body)?;
                Message::WatcherSessionBind {
                    session_id: fixed(sid_v)?,
                    domain: text_val(dom_v)?,
                    deployment: text_val(dep_v)?,
                    service_id: fixed(srv_v)?,
                    generation: as_u64(&gen_v)
                        .ok_or(DecodeError::Shape("generation is not a uint"))?,
                    incarnation_id: fixed(inc_v)?,
                    digest: fixed(dig_v)?,
                    nonce: fixed(nonce_v)?,
                }
            }
            message_type::SESSION_BIND => {
                let [sid_v, srv_v, inc_v, nonce_v, dig_v, obs_v] = array_n(body)?;
                Message::SessionBind {
                    session_id: fixed(sid_v)?,
                    service_id: fixed(srv_v)?,
                    incarnation_id: fixed(inc_v)?,
                    nonce: fixed(nonce_v)?,
                    digest: fixed(dig_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::SESSION_AUTHORIZE_USE => {
                let [sid_v, inc_v, obs_v] = array_n(body)?;
                Message::SessionAuthorizeUse {
                    session_id: fixed(sid_v)?,
                    incarnation_id: fixed(inc_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::SESSION_USES => {
                let [sid_v, exp_v, ep_v] = array_n(body)?;
                Message::SessionUses {
                    session_id: fixed(sid_v)?,
                    expires_at: as_u64(&exp_v)
                        .ok_or(DecodeError::Shape("expires_at is not a uint"))?,
                    policy_epoch: as_u64(&ep_v)
                        .ok_or(DecodeError::Shape("policy_epoch is not a uint"))?,
                }
            }
            message_type::SESSION_RENEW => {
                let [sid_v, inc_v, srv_v, dig_v, obs_v] = array_n(body)?;
                Message::SessionRenew {
                    session_id: fixed(sid_v)?,
                    incarnation_id: fixed(inc_v)?,
                    service_id: fixed(srv_v)?,
                    digest: fixed(dig_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::OPERATOR_SESSION_RENEW => {
                let [uid_v, sid_v, inc_v, srv_v, dig_v, obs_v] = array_n(body)?;
                Message::OperatorSessionRenew {
                    owner_uid: u32_val(&uid_v)?,
                    session_id: fixed(sid_v)?,
                    incarnation_id: fixed(inc_v)?,
                    service_id: fixed(srv_v)?,
                    digest: fixed(dig_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::SESSION_RENEWED => {
                let [sid_v, exp_v] = pair(body)?;
                Message::SessionRenewed {
                    session_id: fixed(sid_v)?,
                    expires_at: as_u64(&exp_v)
                        .ok_or(DecodeError::Shape("expires_at is not a uint"))?,
                }
            }
            message_type::SESSION_DENY => {
                let [sk_v, id_v] = pair(body)?;
                Message::SessionDeny {
                    scope_kind: u8_val(&sk_v)?,
                    scope_id: bytes_val(id_v)?,
                }
            }
            message_type::EMERGENCY_STOP => {
                let [sk_v, id_v] = pair(body)?;
                Message::EmergencyStop {
                    scope_kind: u8_val(&sk_v)?,
                    scope_id: bytes_val(id_v)?,
                }
            }
            message_type::CONFIRM_RECONCILE => match body {
                Value::Bytes(b) if b.is_empty() => Message::ConfirmReconcile,
                _ => return Err(DecodeError::Shape("body is not an empty byte string")),
            },
            message_type::REPORT_SOURCE_HEALTH => {
                let [src_v, h_v] = pair(body)?;
                let Value::Bool(healthy) = h_v else {
                    return Err(DecodeError::Shape("healthy is not a bool"));
                };
                Message::ReportSourceHealth {
                    source: text_val(src_v)?,
                    healthy,
                }
            }
            message_type::CHECK_SOURCES_HEALTHY => match body {
                Value::Bytes(b) if b.is_empty() => Message::CheckSourcesHealthy,
                _ => return Err(DecodeError::Shape("body is not an empty byte string")),
            },
            message_type::SOURCES_HEALTH_STATUS => {
                let [h_v, deg_v] = pair(body)?;
                let Value::Bool(healthy) = h_v else {
                    return Err(DecodeError::Shape("healthy is not a bool"));
                };
                let Value::Array(deg_arr) = deg_v else {
                    return Err(DecodeError::Shape("degraded_optional is not an array"));
                };
                let mut degraded_optional = Vec::with_capacity(deg_arr.len());
                for item in deg_arr {
                    degraded_optional.push(text_val(item)?);
                }
                Message::SourcesHealthStatus {
                    healthy,
                    degraded_optional,
                }
            }
            message_type::AUTHORIZE_PROXY_REQUEST => {
                let [sid_v, path_v, sc_v, req_v, inc_v, obs_v] = array_n(body)?;
                let Value::Array(sc_arr) = sc_v else {
                    return Err(DecodeError::Shape("scopes is not an array"));
                };
                let mut scopes = Vec::with_capacity(sc_arr.len());
                for s in sc_arr {
                    scopes.push(text_val(s)?);
                }
                let request = request::ValidatedRequest::from_cbor_value(&req_v)
                    .map_err(|_| DecodeError::Shape("invalid ValidatedRequest in frame"))?;
                Message::AuthorizeProxyRequest {
                    session_id: fixed(sid_v)?,
                    path: text_val(path_v)?,
                    scopes,
                    request,
                    incarnation_id: fixed(inc_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::PROXY_REQUEST_AUTHORIZED => {
                let [sid_v, rhash_v, auth_v, exp_v, ep_v] = array_n(body)?;
                Message::ProxyRequestAuthorized {
                    session_id: fixed(sid_v)?,
                    request_hash: fixed(rhash_v)?,
                    authorized_at: as_u64(&auth_v)
                        .ok_or(DecodeError::Shape("authorized_at is not a uint"))?,
                    expires_at: as_u64(&exp_v)
                        .ok_or(DecodeError::Shape("expires_at is not a uint"))?,
                    policy_epoch: as_u64(&ep_v)
                        .ok_or(DecodeError::Shape("policy_epoch is not a uint"))?,
                }
            }
            message_type::REAUTHORIZE_PROXY_STREAM => {
                let [sid_v, rhash_v, inc_v, obs_v] = array_n(body)?;
                Message::ReauthorizeProxyStream {
                    session_id: fixed(sid_v)?,
                    request_hash: fixed(rhash_v)?,
                    incarnation_id: fixed(inc_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::END_PROXY_REQUEST => {
                let [sid_v, rhash_v] = pair(body)?;
                Message::EndProxyRequest {
                    session_id: fixed(sid_v)?,
                    request_hash: fixed(rhash_v)?,
                }
            }
            message_type::RELEASE_TO_BROKER => {
                let [sid_v, path_v, sc_v, dest_v, inc_v, obs_v] = array_n(body)?;
                let Value::Array(sc_arr) = sc_v else {
                    return Err(DecodeError::Shape("scopes is not an array"));
                };
                let mut scopes = Vec::with_capacity(sc_arr.len());
                for s in sc_arr {
                    scopes.push(text_val(s)?);
                }
                let Value::Array(d_arr) = dest_v else {
                    return Err(DecodeError::Shape("destination is not an array"));
                };
                let destination = match d_arr.as_slice() {
                    [] => None,
                    [v] => Some(text_val(v.clone())?),
                    _ => return Err(DecodeError::Shape("destination has >1 item")),
                };
                Message::ReleaseToBroker {
                    session_id: fixed(sid_v)?,
                    path: text_val(path_v)?,
                    scopes,
                    destination,
                    incarnation_id: fixed(inc_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::BROKER_RELEASE => {
                let [sid_v, path_v, ver_v, exp_v, sec_v] = array_n(body)?;
                Message::BrokerRelease {
                    session_id: fixed(sid_v)?,
                    path: text_val(path_v)?,
                    version: as_u64(&ver_v).ok_or(DecodeError::Shape("version is not a uint"))?,
                    expires_at: as_u64(&exp_v)
                        .ok_or(DecodeError::Shape("expires_at is not a uint"))?,
                    secret: bytes_val(sec_v)?,
                }
            }
            message_type::SECRET_STORE => {
                let [uid_v, path_v, sec_v] = array_n(body)?;
                Message::SecretStore {
                    owner_uid: u32_val(&uid_v)?,
                    path: text_val(path_v)?,
                    secret: SecretBytes::new(bytes_val(sec_v)?),
                }
            }
            message_type::SECRET_RELEASE => {
                let [path_v] = array_n(body)?;
                Message::SecretRelease {
                    path: text_val(path_v)?,
                }
            }
            message_type::SECRET_RELEASED => {
                let [path_v, ver_v, sec_v] = array_n(body)?;
                Message::SecretReleased {
                    path: text_val(path_v)?,
                    version: as_u64(&ver_v).ok_or(DecodeError::Shape("version is not a uint"))?,
                    secret: SecretBytes::new(bytes_val(sec_v)?),
                }
            }
            message_type::SCRAM_VERIFIER_RELEASE => {
                let [path_v] = array_n(body)?;
                Message::ScramVerifierRelease {
                    path: text_val(path_v)?,
                }
            }
            message_type::SCRAM_VERIFIER_RELEASED => {
                let [path_v, ver_v, ver_bytes] = array_n(body)?;
                Message::ScramVerifierReleased {
                    path: text_val(path_v)?,
                    version: as_u64(&ver_v).ok_or(DecodeError::Shape("version is not a uint"))?,
                    verifier: SecretBytes::new(bytes_val(ver_bytes)?),
                }
            }
            message_type::PASSWORD_HASH_RELEASE => {
                let [path_v] = array_n(body)?;
                Message::PasswordHashRelease {
                    path: text_val(path_v)?,
                }
            }
            message_type::PASSWORD_HASH_RELEASED => {
                let [path_v, ver_v, phc_v] = array_n(body)?;
                Message::PasswordHashReleased {
                    path: text_val(path_v)?,
                    version: as_u64(&ver_v).ok_or(DecodeError::Shape("version is not a uint"))?,
                    phc: SecretBytes::new(bytes_val(phc_v)?),
                }
            }
            message_type::PROVIDER_MINT => {
                let [sid_v, path_v, sc_v, dest_v, life_v, inc_v, obs_v] = array_n(body)?;
                Message::ProviderMint {
                    session_id: fixed(sid_v)?,
                    path: text_val(path_v)?,
                    scopes: text_vec(sc_v)?,
                    destination: text_val(dest_v)?,
                    upstream_lifetime_secs: as_u64(&life_v)
                        .ok_or(DecodeError::Shape("lifetime is not a uint"))?,
                    incarnation_id: fixed(inc_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::PROVIDER_MINT_INTENT => {
                let [op_v, sid_v, id_v, path_v, sc_v, req_v, iss_v, dl_v] = array_n(body)?;
                let uint = |v: &Value| as_u64(v).ok_or(DecodeError::Shape("item is not a uint"));
                Message::ProviderMintIntent {
                    operation_id: fixed(op_v)?,
                    session_id: fixed(sid_v)?,
                    identity: text_val(id_v)?,
                    path: text_val(path_v)?,
                    scopes: text_vec(sc_v)?,
                    requested_upstream_secs: uint(&req_v)?,
                    issued_at: uint(&iss_v)?,
                    deadline: uint(&dl_v)?,
                }
            }
            message_type::PROVIDER_MINT_COMPLETE => {
                let [op_v, out_v, sc_v, exp_v, dig_v, ass_v] = array_n(body)?;
                Message::ProviderMintComplete {
                    operation_id: fixed(op_v)?,
                    outcome: u8_val(&out_v)?,
                    granted_scopes: text_vec(sc_v)?,
                    provider_expires_at: as_u64(&exp_v)
                        .ok_or(DecodeError::Shape("expiry is not a uint"))?,
                    handle_digest: fixed(dig_v)?,
                    scope_assurance: u8_val(&ass_v)?,
                }
            }
            message_type::PROVIDER_MINT_VERDICT => {
                let [kind_v, loc_v, prov_v, vio_v, rev_v, exp_v] = array_n(body)?;
                let Value::Bool(revoke_required) = rev_v else {
                    return Err(DecodeError::Shape("revoke_required is not a bool"));
                };
                let uint = |v: &Value| as_u64(v).ok_or(DecodeError::Shape("item is not a uint"));
                Message::ProviderMintVerdict {
                    kind: u8_val(&kind_v)?,
                    local_expires_at: uint(&loc_v)?,
                    provider_expires_at: uint(&prov_v)?,
                    violation: u8_val(&vio_v)?,
                    revoke_required,
                    exposure_until: uint(&exp_v)?,
                }
            }
            message_type::ROTATION_START => {
                let [path_v, lease_v, dl_v, ov_v] = array_n(body)?;
                Message::RotationStart {
                    path: text_val(path_v)?,
                    lease: rotation_wire::opt_id_of(lease_v)?,
                    deadline_secs: as_u64(&dl_v)
                        .ok_or(DecodeError::Shape("deadline is not a uint"))?,
                    overlap_secs: as_u64(&ov_v)
                        .ok_or(DecodeError::Shape("overlap is not a uint"))?,
                }
            }
            message_type::ROTATION_ADVANCE => {
                let [job_v, step_v] = array_n(body)?;
                Message::RotationAdvance {
                    job_id: fixed(job_v)?,
                    step: u8_val(&step_v)?,
                }
            }
            message_type::ROTATION_ABORT => {
                let [job_v] = array_n(body)?;
                Message::RotationAbort {
                    job_id: fixed(job_v)?,
                }
            }
            message_type::TEAM_REQUEST => Message::TeamRequest {
                request: team_wire::request_of(body)?,
            },
            message_type::TEAM_REQUEST_REPLY => Message::TeamRequestReply {
                request: team_wire::blob_of(body)?,
            },
            message_type::TEAM_EXECUTE => Message::TeamExecute {
                bundle: team_wire::blob_of(body)?,
            },
            message_type::TEAM_OUTCOME => Message::TeamOutcome {
                outcome: team_wire::outcome_of(body)?,
            },
            message_type::TEAM_ROSTER => Message::TeamRoster {
                roster: team_wire::blob_of(body)?,
            },
            message_type::TEAM_PENDING => Message::TeamPending {
                items: team_wire::pending_of(body)?,
            },
            message_type::TEAM_ROSTER_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::TeamRosterRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::TEAM_PENDING_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::TeamPendingRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::ROTATION_RECONCILE => {
                let [job_v] = array_n(body)?;
                Message::RotationReconcile {
                    job_id: fixed(job_v)?,
                }
            }
            message_type::ROTATION_JOBS_REQUEST => {
                let [job_v] = array_n(body)?;
                Message::RotationJobsRequest {
                    job: rotation_wire::opt_id_of(job_v)?,
                }
            }
            message_type::ROTATION_JOBS => Message::RotationJobs {
                jobs: rotation_wire::jobs_of(body)?,
            },
            message_type::ROTATION_JOB => Message::RotationJob {
                job: rotation_wire::job_body_of(body)?,
            },
            message_type::ROTATION_ORDERS_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::RotationOrdersRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::ROTATION_SCHEDULES_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::RotationSchedulesRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::AUDIT_PULL => {
                let (after, max) = audit_wire::pull_of(body)?;
                Message::AuditPull { after, max }
            }
            message_type::AUDIT_BATCH => Message::AuditBatch {
                batch: audit_wire::batch_of(body)?,
            },
            message_type::RECEIPT_SUBMIT => {
                let (receipt, signature) = audit_wire::receipt_of(body)?;
                Message::ReceiptSubmit { receipt, signature }
            }
            message_type::SHIPPER_ACK => {
                let [s] = array_n(body)?;
                Message::ShipperAck {
                    sequence: as_u64(&s).ok_or(DecodeError::Shape("item is not a uint"))?,
                }
            }
            message_type::AUDIT_STATUS_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::AuditStatusRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::AUDIT_STATUS => Message::AuditStatus {
                status: audit_wire::status_of(body)?,
            },
            message_type::AUDIT_EPOCHS_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::AuditEpochsRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::AUDIT_KEY_ROTATE => match body {
                Value::Bytes(b) if b.is_empty() => Message::AuditKeyRotate,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::SIGNING_KEY_CREATE => {
                let [name, owner, tier] = array_n(body)?;
                Message::SigningKeyCreate {
                    name: text_val(name)?,
                    owner_uid: u32_val(&owner)?,
                    tier: u8_val(&tier)?,
                }
            }
            message_type::SIGNING_KEY_IMPORT => {
                let [name, owner, tier, key] = array_n(body)?;
                Message::SigningKeyImport {
                    name: text_val(name)?,
                    owner_uid: u32_val(&owner)?,
                    tier: u8_val(&tier)?,
                    key: SecretBytes::new(bytes_val(key)?),
                }
            }
            message_type::SIGNING_KEY_PUBLIC => {
                let [name] = array_n(body)?;
                Message::SigningKeyPublic {
                    name: text_val(name)?,
                }
            }
            message_type::SIGNING_KEY_DELETE => {
                let [name] = array_n(body)?;
                Message::SigningKeyDelete {
                    name: text_val(name)?,
                }
            }
            message_type::AUDIT_EPOCHS => Message::AuditEpochs {
                epochs: audit_wire::epochs_of(body)?,
            },
            message_type::AUDIT_HISTORY_PULL => {
                let (epoch, after, max) = audit_wire::history_pull_of(body)?;
                Message::AuditHistoryPull { epoch, after, max }
            }
            message_type::FENCE_STATUS_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::FenceStatusRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::FENCE_STATUS => Message::FenceStatus {
                status: fence_wire::status_of(body)?,
            },
            message_type::FENCE_SUBMIT => {
                let (kind, evidence) = fence_wire::submit_of(body)?;
                Message::FenceSubmit { kind, evidence }
            }
            message_type::SEAL_RUN => Message::SealRun {
                run: seal_wire::run_of(body)?,
            },
            message_type::SEAL_RESULT => Message::SealResult {
                result: seal_wire::result_of(body)?,
            },
            message_type::SEAL_QUORUM_REQUEST => Message::SealQuorumRequest {
                request: seal_wire::quorum_request_of(body)?,
            },
            message_type::SEAL_QUORUM_REPLY => {
                let (request, payload) = seal_wire::quorum_reply_of(body)?;
                Message::SealQuorumReply { request, payload }
            }
            message_type::ROTATION_SCHEDULES => Message::RotationSchedules {
                schedules: rotation_wire::schedules_of(body)?,
            },
            message_type::ROTATION_ORDERS => Message::RotationOrders {
                orders: rotation_wire::orders_of(body)?,
            },
            message_type::ROTATION_REPORT => {
                let [job_v, kind_v, cand_v, out_v] = array_n(body)?;
                Message::RotationReport {
                    job_id: fixed(job_v)?,
                    kind: u8_val(&kind_v)?,
                    candidate: fixed(cand_v)?,
                    outcome: u8_val(&out_v)?,
                }
            }
            message_type::ROTATION_CANDIDATE => {
                let [job_v, handle_v, secret_v] = array_n(body)?;
                Message::RotationCandidate {
                    job_id: fixed(job_v)?,
                    handle: fixed(handle_v)?,
                    secret: SecretBytes::new(bytes_val(secret_v)?),
                }
            }
            message_type::PROVIDER_REVOKE_ORDERS_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::ProviderRevokeOrdersRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::PROVIDER_LEASES_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::ProviderLeasesRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::INCIDENT_REPORT_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::IncidentReportRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::ROTATION_WORK_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::RotationWorkRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::FROZEN_SOURCES_REQUEST => match body {
                Value::Bytes(b) if b.is_empty() => Message::FrozenSourcesRequest,
                _ => return Err(DecodeError::Shape("request body must be empty")),
            },
            message_type::INCIDENT_REPORT => Message::IncidentReport {
                incidents: monitor_wire::incident_views_of(body)?,
            },
            message_type::ROTATION_WORK => Message::RotationWork {
                items: monitor_wire::rotation_of(body)?,
            },
            message_type::FROZEN_SOURCES => Message::FrozenSources {
                sources: monitor_wire::sources_of(body)?,
            },
            message_type::INCIDENT_BLOCKS_CLEAR => match body {
                Value::Bytes(bundle) if bundle.len() <= seal_wire::MAX_SEAL_BLOB => {
                    Message::IncidentBlocksClear { bundle }
                }
                _ => return Err(DecodeError::Shape("a bundle is a bounded byte string")),
            },
            message_type::INCIDENT_CLEAR_REQUEST => {
                let [secs] = array_n(body)?;
                let Value::Integer(secs) = secs else {
                    return Err(DecodeError::Shape("validity must be an integer"));
                };
                Message::IncidentClearRequest {
                    validity_secs: u64::try_from(secs)
                        .map_err(|_| DecodeError::Shape("validity must be unsigned"))?,
                }
            }
            message_type::INCIDENT_CLEAR_REPLY => {
                let (request, payload) = seal_wire::quorum_reply_of(body)?;
                Message::IncidentClearReply { request, payload }
            }
            message_type::SYNC_OFFER_REQUEST => Message::SyncOfferRequest {
                request: sync_wire::offer_request_of(body)?,
            },
            message_type::SYNC_OFFER => Message::SyncOffer {
                offer: sync_wire::offer_of(body)?,
            },
            message_type::SYNC_EXPORT => Message::SyncExport {
                export: sync_wire::export_of(body)?,
            },
            message_type::SYNC_EXPORTED => Message::SyncExported {
                exported: sync_wire::exported_of(body)?,
            },
            message_type::SYNC_ENTRY => Message::SyncEntry {
                entry: sync_wire::entry_of(body)?,
            },
            message_type::SYNC_SOURCE_LIST => Message::SyncSourceList {
                list: sync_wire::source_list_of(body)?,
            },
            message_type::SYNC_IMPORT => Message::SyncImport {
                import: sync_wire::import_of(body)?,
            },
            message_type::SYNC_COMMIT => Message::SyncCommit {
                key_hash: sync_wire::key_hash_of(body)?,
            },
            message_type::SYNC_COMMITTED => Message::SyncCommitted {
                committed: sync_wire::committed_of(body)?,
            },
            message_type::SECRET_RETIRE => Message::SecretRetire {
                path: sync_wire::path_body_of(body)?,
            },
            message_type::SYNC_APPROVAL_REQUEST => Message::SyncApprovalRequest {
                approval: sync_wire::approval_request_of(body)?,
            },
            message_type::INCIDENT_BLOCKS_CLEARED => {
                let [leases, sources] = array_n(body)?;
                let Value::Array(leases) = leases else {
                    return Err(DecodeError::Shape("leases must be an array"));
                };
                if leases.len() > MAX_CLEARED_BLOCKS {
                    return Err(DecodeError::Shape("too many cleared blocks"));
                }
                Message::IncidentBlocksCleared {
                    leases: leases
                        .into_iter()
                        .map(|l| match l {
                            Value::Bytes(b) => b
                                .try_into()
                                .map_err(|_| DecodeError::Shape("a lease ID is 16 bytes")),
                            _ => Err(DecodeError::Shape("a lease ID is a byte string")),
                        })
                        .collect::<Result<_, _>>()?,
                    sources: monitor_wire::sources_of(sources)?,
                }
            }
            message_type::MONITOR_CURSOR_REQUEST => {
                let [s] = array_n(body)?;
                Message::MonitorCursorRequest {
                    source: text_val(s)?,
                }
            }
            message_type::MONITOR_CURSOR => Message::MonitorCursor {
                cursor: monitor_wire::opt_cursor_of(body)?,
            },
            message_type::MONITOR_RECORD_INCIDENTS => Message::MonitorRecordIncidents {
                incidents: monitor_wire::monitor_incidents_of(body)?,
            },
            message_type::MONITOR_INCIDENTS_RECORDED => Message::MonitorIncidentsRecorded {
                outcome: monitor_wire::outcome_of(body)?,
            },
            message_type::MONITOR_RECORD_GAP => Message::MonitorRecordGap {
                gap: monitor_wire::gap_of(body)?,
            },
            message_type::MONITOR_ACK_CURSOR => {
                let (cursor, incidents) = monitor_wire::ack_of(body)?;
                Message::MonitorAckCursor { cursor, incidents }
            }
            message_type::APP_JWT_SIGN => {
                let [path_v, input_v] = array_n(body)?;
                let signing_input = bytes_val(input_v)?;
                if signing_input.len() > MAX_APP_JWT_INPUT {
                    return Err(DecodeError::Shape("signing input is too long"));
                }
                Message::AppJwtSign {
                    path: text_val(path_v)?,
                    signing_input,
                }
            }
            message_type::APP_JWT_SIGNATURE => {
                let [sig_v] = array_n(body)?;
                let signature = bytes_val(sig_v)?;
                if signature.len() > MAX_APP_JWT_SIGNATURE {
                    return Err(DecodeError::Shape("signature is too long"));
                }
                Message::AppJwtSignature { signature }
            }
            message_type::PROVIDER_INSPECT_REPORT => {
                let [op_v, out_v, dig_v, exp_v] = array_n(body)?;
                Message::ProviderInspectReport {
                    operation_id: fixed(op_v)?,
                    outcome: u8_val(&out_v)?,
                    handle_digest: fixed(dig_v)?,
                    provider_expires_at: as_u64(&exp_v)
                        .ok_or(DecodeError::Shape("expiry is not a uint"))?,
                }
            }
            message_type::PROVIDER_INSPECT_VERDICT => {
                let [kind_v, exp_v] = array_n(body)?;
                Message::ProviderInspectVerdict {
                    kind: u8_val(&kind_v)?,
                    exposure_until: as_u64(&exp_v)
                        .ok_or(DecodeError::Shape("exposure is not a uint"))?,
                }
            }
            message_type::PROVIDER_REVOKE_ORDERS => {
                let Value::Array(items) = body else {
                    return Err(DecodeError::Shape("orders is not an array"));
                };
                if items.len() > MAX_PROVIDER_LEASES {
                    return Err(DecodeError::Shape("too many orders"));
                }
                let mut orders = Vec::with_capacity(items.len());
                for item in items {
                    let [op_v, dig_v] = pair(item)?;
                    orders.push(ProviderOrderWire {
                        operation_id: fixed(op_v)?,
                        handle_digest: fixed(dig_v)?,
                    });
                }
                Message::ProviderRevokeOrders { orders }
            }
            message_type::PROVIDER_REVOKE_REPORT => {
                let [op_v, out_v] = pair(body)?;
                Message::ProviderRevokeReport {
                    operation_id: fixed(op_v)?,
                    outcome: u8_val(&out_v)?,
                }
            }
            message_type::PROVIDER_REVOKE_REQUEST => {
                let [op_v] = array_n(body)?;
                Message::ProviderRevokeRequest {
                    operation_id: fixed(op_v)?,
                }
            }
            message_type::PROVIDER_LEASES => {
                let Value::Array(items) = body else {
                    return Err(DecodeError::Shape("leases is not an array"));
                };
                if items.len() > MAX_PROVIDER_LEASES {
                    return Err(DecodeError::Shape("too many leases"));
                }
                let mut leases = Vec::with_capacity(items.len());
                for item in items {
                    let [op_v, sid_v, st_v, vio_v, rev_v, loc_v, prov_v, sc_v, nr_v] =
                        array_n(item)?;
                    let Value::Bool(non_revocable_copy) = nr_v else {
                        return Err(DecodeError::Shape("non_revocable_copy is not a bool"));
                    };
                    leases.push(ProviderLeaseWire {
                        operation_id: fixed(op_v)?,
                        session_id: fixed(sid_v)?,
                        state: u8_val(&st_v)?,
                        violation: u8_val(&vio_v)?,
                        revoke: u8_val(&rev_v)?,
                        local_expires_at: as_u64(&loc_v)
                            .ok_or(DecodeError::Shape("expiry is not a uint"))?,
                        provider_expires_at: as_u64(&prov_v)
                            .ok_or(DecodeError::Shape("expiry is not a uint"))?,
                        granted_scopes: text_vec(sc_v)?,
                        non_revocable_copy,
                    });
                }
                Message::ProviderLeases { leases }
            }
            message_type::AUTHORIZE_DB_CONNECTION => {
                let [sid_v, path_v, dest_v, db_v, role_v, sc_v, uid_v, cid_v, inc_v, obs_v] =
                    array_n(body)?;
                let Value::Array(sc_arr) = sc_v else {
                    return Err(DecodeError::Shape("scopes is not an array"));
                };
                let mut scopes = Vec::with_capacity(sc_arr.len());
                for s in sc_arr {
                    scopes.push(text_val(s)?);
                }
                Message::AuthorizeDbConnection {
                    session_id: fixed(sid_v)?,
                    path: text_val(path_v)?,
                    destination: text_val(dest_v)?,
                    database: text_val(db_v)?,
                    role: text_val(role_v)?,
                    scopes,
                    client_uid: u32_val(&uid_v)?,
                    connection_id: fixed(cid_v)?,
                    incarnation_id: fixed(inc_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::DB_CONNECTION_AUTHORIZED => {
                let [sid_v, hash_v, auth_v, exp_v, ep_v, ver_v, sec_v] = array_n(body)?;
                Message::DbConnectionAuthorized {
                    session_id: fixed(sid_v)?,
                    connection_hash: fixed(hash_v)?,
                    authorized_at: as_u64(&auth_v)
                        .ok_or(DecodeError::Shape("authorized_at is not a uint"))?,
                    expires_at: as_u64(&exp_v)
                        .ok_or(DecodeError::Shape("expires_at is not a uint"))?,
                    policy_epoch: as_u64(&ep_v)
                        .ok_or(DecodeError::Shape("policy_epoch is not a uint"))?,
                    version: as_u64(&ver_v).ok_or(DecodeError::Shape("version is not a uint"))?,
                    secret: SecretBytes::new(bytes_val(sec_v)?),
                }
            }
            message_type::REAUTHORIZE_DB_CONNECTION => {
                let [sid_v, hash_v, inc_v, obs_v] = array_n(body)?;
                Message::ReauthorizeDbConnection {
                    session_id: fixed(sid_v)?,
                    connection_hash: fixed(hash_v)?,
                    incarnation_id: fixed(inc_v)?,
                    observed_at: as_u64(&obs_v)
                        .ok_or(DecodeError::Shape("observed_at is not a uint"))?,
                }
            }
            message_type::END_DB_CONNECTION => {
                let [sid_v, hash_v] = pair(body)?;
                Message::EndDbConnection {
                    session_id: fixed(sid_v)?,
                    connection_hash: fixed(hash_v)?,
                }
            }
            message_type::SUBSCRIBE_DB_REVOKES => {
                let [sid_v] = array_n(body)?;
                Message::SubscribeDbRevokes {
                    session_id: fixed(sid_v)?,
                }
            }
            message_type::DB_CONNECTION_REVOKED => {
                let [sid_v, hash_v, code_v] = array_n(body)?;
                Message::DbConnectionRevoked {
                    session_id: fixed(sid_v)?,
                    connection_hash: fixed(hash_v)?,
                    code: as_u64(&code_v)
                        .and_then(|c| u16::try_from(c).ok())
                        .ok_or(DecodeError::Shape("code is not a u16"))?,
                }
            }
            message_type::ACTIVATION_RECEIPT => Message::ActivationReceipt(receipt_of(body)?),
            message_type::ACTIVATION_RECEIPT_ENV => {
                let [rec_v, inc_v, nonce_v, ent_v] = array_n(body)?;
                let entries = pairs_of(ent_v)?
                    .into_iter()
                    .map(|[n, v]| {
                        Ok(EnvVar {
                            name: text_val(n)?,
                            value: SecretBytes::new(bytes_val(v)?),
                        })
                    })
                    .collect::<Result<Vec<_>, DecodeError>>()?;
                Message::ActivationReceiptEnv(ActivationReceiptEnv {
                    receipt: receipt_of(rec_v)?,
                    incarnation_id: fixed(inc_v)?,
                    nonce: fixed(nonce_v)?,
                    entries,
                })
            }
            message_type::WATCHER_SESSION_BIND_ENV => {
                let [sid_v, dom_v, dep_v, srv_v, gen_v, inc_v, dig_v, nonce_v, env_v] =
                    array_n(body)?;
                let env = pairs_of(env_v)?
                    .into_iter()
                    .map(|[n, p]| {
                        Ok(EnvBinding {
                            name: text_val(n)?,
                            path: text_val(p)?,
                        })
                    })
                    .collect::<Result<Vec<_>, DecodeError>>()?;
                Message::WatcherSessionBindEnv {
                    session_id: fixed(sid_v)?,
                    domain: text_val(dom_v)?,
                    deployment: text_val(dep_v)?,
                    service_id: fixed(srv_v)?,
                    generation: as_u64(&gen_v)
                        .ok_or(DecodeError::Shape("generation is not a uint"))?,
                    incarnation_id: fixed(inc_v)?,
                    digest: fixed(dig_v)?,
                    nonce: fixed(nonce_v)?,
                    env,
                }
            }
            message_type::WATCHER_SESSION_BIND_SCRAM_VERIFIER => {
                let [sid_v, dom_v, dep_v, srv_v, gen_v, inc_v, dig_v, nonce_v, var_v, path_v] =
                    array_n(body)?;
                Message::WatcherSessionBindScramVerifier {
                    session_id: fixed(sid_v)?,
                    domain: text_val(dom_v)?,
                    deployment: text_val(dep_v)?,
                    service_id: fixed(srv_v)?,
                    generation: as_u64(&gen_v)
                        .ok_or(DecodeError::Shape("generation is not a uint"))?,
                    incarnation_id: fixed(inc_v)?,
                    digest: fixed(dig_v)?,
                    nonce: fixed(nonce_v)?,
                    variable: text_val(var_v)?,
                    path: text_val(path_v)?,
                }
            }
            message_type::RUNTIME_REFUSED => {
                let [code_v, reason_v] = pair(body)?;
                let code_u64 = as_u64(&code_v).ok_or(DecodeError::Shape("code is not a uint"))?;
                let code = u16::try_from(code_u64)
                    .map_err(|_| DecodeError::Shape("code overflows u16"))?;
                Message::RuntimeRefused {
                    code,
                    reason: text_val(reason_v)?,
                }
            }
            message_type::ERROR => {
                let code = as_u64(&body)
                    .and_then(ErrorCode::from_u64)
                    .ok_or(DecodeError::Shape("body is not a known error code"))?;
                Message::Error(code)
            }
            other => return Err(DecodeError::UnknownMessageType(other)),
        };
        Ok(Frame {
            request_id,
            message,
        })
    }
}

fn text_array(items: &[String]) -> Value {
    Value::Array(items.iter().cloned().map(Value::Text).collect())
}

fn text_vec(value: Value) -> Result<Vec<String>, DecodeError> {
    let Value::Array(items) = value else {
        return Err(DecodeError::Shape("scopes is not an array"));
    };
    items.into_iter().map(text_val).collect()
}

fn array_n<const N: usize>(value: Value) -> Result<[Value; N], DecodeError> {
    let Value::Array(items) = value else {
        return Err(DecodeError::Shape("body is not an array"));
    };
    items
        .try_into()
        .map_err(|_| DecodeError::Shape("body array has the wrong length"))
}

fn text_val(value: Value) -> Result<String, DecodeError> {
    match value {
        Value::Text(s) => Ok(s),
        _ => Err(DecodeError::Shape("item is not a text string")),
    }
}

fn u8_val(value: &Value) -> Result<u8, DecodeError> {
    let n = as_u64(value).ok_or(DecodeError::Shape("item is not a uint"))?;
    u8::try_from(n).map_err(|_| DecodeError::Shape("uint overflows u8"))
}

fn u32_val(value: &Value) -> Result<u32, DecodeError> {
    let n = as_u64(value).ok_or(DecodeError::Shape("item is not a uint"))?;
    u32::try_from(n).map_err(|_| DecodeError::Shape("uint overflows u32"))
}

fn bytes_val(value: Value) -> Result<Vec<u8>, DecodeError> {
    match value {
        Value::Bytes(b) => Ok(b),
        _ => Err(DecodeError::Shape("item is not a byte string")),
    }
}

fn pair(value: Value) -> Result<[Value; 2], DecodeError> {
    let Value::Array(items) = value else {
        return Err(DecodeError::Shape("body is not an array"));
    };
    items
        .try_into()
        .map_err(|_| DecodeError::Shape("body array does not have 2 items"))
}

fn fixed<const N: usize>(value: Value) -> Result<[u8; N], DecodeError> {
    match value {
        Value::Bytes(b) => b
            .try_into()
            .map_err(|_| DecodeError::Shape("byte string has the wrong length")),
        _ => Err(DecodeError::Shape("item is not a byte string")),
    }
}

fn as_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(i) => u64::try_from(*i).ok(),
        _ => None,
    }
}

fn encode_value(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    ciborium::ser::into_writer(value, &mut out).expect("writing CBOR to a Vec cannot fail");
    out
}

/// Enforces the protocol's limits on a decoded value. `depth` is the nesting
/// level of `value`, counting the outermost array as 1.
fn check_value(value: &Value, depth: usize) -> Result<(), DecodeError> {
    match value {
        Value::Integer(_) | Value::Bool(_) | Value::Null => Ok(()),
        Value::Bytes(b) if b.len() > MAX_STRING_LEN => Err(DecodeError::StringTooLong),
        Value::Text(s) if s.len() > MAX_STRING_LEN => Err(DecodeError::StringTooLong),
        Value::Bytes(_) | Value::Text(_) => Ok(()),
        Value::Float(_) => Err(DecodeError::Float),
        Value::Tag(..) => Err(DecodeError::Tag),
        Value::Array(items) => {
            if depth > MAX_DEPTH {
                return Err(DecodeError::TooDeep);
            }
            items.iter().try_for_each(|v| check_value(v, depth + 1))
        }
        Value::Map(entries) => {
            if depth > MAX_DEPTH {
                return Err(DecodeError::TooDeep);
            }
            // Deterministic CBOR orders keys by their encoded bytes.
            let mut previous: Option<Vec<u8>> = None;
            for (k, v) in entries {
                check_value(k, depth + 1)?;
                check_value(v, depth + 1)?;
                let key = encode_value(k);
                if let Some(prev) = &previous {
                    match prev.cmp(&key) {
                        std::cmp::Ordering::Equal => return Err(DecodeError::DuplicateKey),
                        std::cmp::Ordering::Greater => return Err(DecodeError::NonCanonical),
                        std::cmp::Ordering::Less => {}
                    }
                }
                previous = Some(key);
            }
            Ok(())
        }
        // `Value` is non-exhaustive. Anything new is outside the protocol.
        _ => Err(DecodeError::Shape("unsupported CBOR item")),
    }
}

/// Error from the blocking frame reader.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    Decode(DecodeError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Decode(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Writes one frame to a blocking stream.
pub fn write_frame<W: Write>(writer: &mut W, frame: &Frame) -> io::Result<()> {
    writer.write_all(&frame.encode())?;
    writer.flush()
}

/// Reads one frame from a blocking stream. The caller sets any read timeout.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Frame, ReadError> {
    let mut prefix = [0u8; LENGTH_PREFIX_LEN];
    reader.read_exact(&mut prefix).map_err(ReadError::Io)?;
    let len = check_length(prefix).map_err(ReadError::Decode)?;
    let mut payload = zeroize::Zeroizing::new(vec![0u8; len]);
    reader.read_exact(&mut payload).map_err(ReadError::Io)?;
    Frame::decode_payload(&payload).map_err(ReadError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_apply_body_that_still_carries_a_signature_option_is_refused() {
        let body = Value::Array(vec![Value::Bytes(vec![1, 2, 3]), Value::Array(vec![])]);
        let value = Value::Array(vec![
            Value::Integer(VERSION.into()),
            Value::Integer(message_type::POLICY_APPLY.into()),
            Value::Bytes(rid().to_vec()),
            body,
        ]);
        let payload = encode_value(&value);
        assert!(matches!(
            Frame::decode_payload(&payload),
            Err(DecodeError::Shape(_))
        ));
    }

    fn rid() -> RequestId {
        std::array::from_fn(|i| i as u8)
    }

    fn payload(value: &Value) -> Vec<u8> {
        encode_value(value)
    }

    fn frame_value(version: u64, ty: u64, body: Value) -> Value {
        Value::Array(vec![
            Value::Integer(version.into()),
            Value::Integer(ty.into()),
            Value::Bytes(rid().to_vec()),
            body,
        ])
    }

    #[test]
    fn key_messages_round_trip_and_reject_wrong_lengths() {
        let messages = [
            Message::KeyCreate,
            Message::KeyCreateSecp256k1,
            Message::SignatureRecoverable([7; RECOVERABLE_SIGNATURE_LEN]),
            Message::KeyInfo {
                key_id: [1; KEY_ID_LEN],
                public_key: [2; PUBLIC_KEY_LEN],
            },
            Message::KeyInspect([3; KEY_ID_LEN]),
            Message::KeySign {
                key_id: [4; KEY_ID_LEN],
                message: b"challenge".to_vec(),
            },
            Message::KeySignTyped {
                key_id: [4; KEY_ID_LEN],
                format: 1,
                nonce: u64::MAX,
                approved_digest: [9; 32],
                payload: vec![2, 1, 2, 3],
            },
            Message::Signature([5; SIGNATURE_LEN]),
            Message::KeyDelete([6; KEY_ID_LEN]),
            Message::Error(ErrorCode::UnknownKey),
        ];
        for message in messages {
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        let short_id = frame_value(1, message_type::KEY_INSPECT, Value::Bytes(vec![0; 15]));
        assert!(matches!(
            Frame::decode_payload(&payload(&short_id)),
            Err(DecodeError::Shape(_))
        ));
        let full_create = frame_value(1, message_type::KEY_CREATE, Value::Bytes(vec![0]));
        assert!(matches!(
            Frame::decode_payload(&payload(&full_create)),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn signing_key_messages_round_trip_and_hide_the_key() {
        let name = String::from("web-dev");
        let import = Message::SigningKeyImport {
            name: name.clone(),
            owner_uid: 1000,
            tier: 1,
            key: SecretBytes::new(vec![0xaa; 8]),
        };
        assert!(!format!("{import:?}").contains("170"));
        assert!(format!("{import:?}").contains("<redacted>"));
        let messages = [
            Message::SigningKeyCreate {
                name: name.clone(),
                owner_uid: 1000,
                tier: 2,
            },
            import,
            Message::SigningKeyPublic { name: name.clone() },
            Message::SigningKeyDelete { name },
        ];
        for (number, message) in (214u64..).zip(messages) {
            assert_eq!(message.message_type(), number);
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        let short = frame_value(1, message_type::SIGNING_KEY_CREATE, Value::Array(vec![]));
        assert!(matches!(
            Frame::decode_payload(&payload(&short)),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn golden_ping_encoding() {
        let frame = Frame {
            request_id: rid(),
            message: Message::Ping(vec![0x01]),
        };
        let mut expected = vec![0x00, 0x00, 0x00, 0x16, 0x84, 0x01, 0x01, 0x50];
        expected.extend(0u8..16);
        expected.extend([0x41, 0x01]);
        assert_eq!(frame.encode(), expected);
        assert_eq!(Frame::decode_payload(&expected[4..]), Ok(frame));
    }

    #[test]
    fn every_message_round_trips() {
        for message in [
            Message::Ping(b"hello".to_vec()),
            Message::Pong(vec![]),
            Message::Error(ErrorCode::Unauthorized),
            Message::Error(ErrorCode::Deadline),
        ] {
            let frame = Frame {
                request_id: rid(),
                message,
            };
            let bytes = frame.encode();
            let mut reader = &bytes[..];
            assert_eq!(read_frame(&mut reader).unwrap(), frame);
            assert!(reader.is_empty());
        }
    }

    #[test]
    fn seal_messages_round_trip_at_their_numbers() {
        use seal_wire::*;
        let all = [
            (
                180,
                Message::SealRun {
                    run: SealRunWire {
                        op: SEAL_OP_MIGRATE,
                        target: SEAL_TARGET_OPERATOR,
                        socket: "seal.sock".into(),
                        bundle: vec![1, 2],
                    },
                },
            ),
            (
                181,
                Message::SealResult {
                    result: SealResultWire {
                        op: SEAL_OP_MIGRATE,
                        entries_rewrapped: 2,
                        from_profile: "a".into(),
                        to_profile: "b".into(),
                        from_epoch: 1,
                        to_epoch: 2,
                        vault_counter: 3,
                        manifest_hash: [4; 32],
                    },
                },
            ),
            (
                182,
                Message::SealQuorumRequest {
                    request: SealQuorumRequestWire {
                        op: SEAL_OP_ERASE_RETIRED,
                        target: 0,
                        socket: String::new(),
                        validity_secs: 60,
                    },
                },
            ),
            (
                183,
                Message::SealQuorumReply {
                    request: vec![7],
                    payload: vec![8],
                },
            ),
        ];
        for (n, message) in all {
            assert_eq!(message.message_type(), n);
            let frame = Frame {
                request_id: rid(),
                message,
            };
            let bytes = frame.encode();
            let mut reader = &bytes[..];
            assert_eq!(read_frame(&mut reader).unwrap(), frame);
        }
    }

    #[test]
    fn length_bounds() {
        assert_eq!(check_length([0, 0, 0, 0]), Err(DecodeError::Length(0)));
        assert_eq!(check_length([0, 0, 0, 1]), Ok(1));
        assert_eq!(
            check_length((MAX_PAYLOAD_LEN as u32).to_be_bytes()),
            Ok(MAX_PAYLOAD_LEN)
        );
        let over = MAX_PAYLOAD_LEN as u32 + 1;
        assert_eq!(
            check_length(over.to_be_bytes()),
            Err(DecodeError::Length(over))
        );
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut p = payload(&frame_value(1, 1, Value::Bytes(vec![])));
        p.push(0x00);
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::TrailingBytes));
    }

    #[test]
    fn rejects_non_minimal_integer() {
        let mut p = payload(&frame_value(1, 1, Value::Bytes(vec![])));
        // Version 1 as a one-byte-argument head (0x18 0x01) instead of 0x01.
        p.splice(1..2, [0x18, 0x01]);
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::NonCanonical));
    }

    #[test]
    fn rejects_indefinite_length() {
        let mut p = payload(&frame_value(1, 1, Value::Bytes(vec![])));
        // Replace array(4) with an indefinite array and add the break byte.
        p[0] = 0x9f;
        p.push(0xff);
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::NonCanonical));
    }

    #[test]
    fn rejects_float_and_tag() {
        let p = payload(&frame_value(1, 1, Value::Float(1.5)));
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::Float));
        let p = payload(&frame_value(
            1,
            1,
            Value::Tag(24, Box::new(Value::Bytes(vec![]))),
        ));
        assert_eq!(Frame::decode_payload(&p), Err(DecodeError::Tag));
    }

    #[test]
    fn depth_limit_is_exact() {
        // The frame array is depth 1, so a body nested `n` arrays deep reaches
        // depth n + 1.
        let nest =
            |n: usize| (0..n).fold(Value::Bytes(vec![]), |inner, _| Value::Array(vec![inner]));
        let at_limit = payload(&frame_value(1, 1, nest(MAX_DEPTH - 1)));
        assert_eq!(
            Frame::decode_payload(&at_limit),
            Err(DecodeError::Shape("body is not a byte string"))
        );
        let over = payload(&frame_value(1, 1, nest(MAX_DEPTH)));
        assert_eq!(Frame::decode_payload(&over), Err(DecodeError::TooDeep));
        // Far deeper than the decoder's own guard still fails cleanly.
        let mut deep = vec![0x81; 100_000];
        deep.push(0x00);
        assert_eq!(Frame::decode_payload(&deep), Err(DecodeError::TooDeep));
    }

    #[test]
    fn string_limit_is_exact() {
        let at_limit = payload(&frame_value(1, 1, Value::Bytes(vec![7; MAX_STRING_LEN])));
        assert!(matches!(
            Frame::decode_payload(&at_limit),
            Ok(Frame {
                message: Message::Ping(_),
                ..
            })
        ));
        let over = payload(&frame_value(
            1,
            1,
            Value::Text("a".repeat(MAX_STRING_LEN + 1)),
        ));
        assert_eq!(
            Frame::decode_payload(&over),
            Err(DecodeError::StringTooLong)
        );
    }

    #[test]
    fn rejects_duplicate_and_unsorted_map_keys() {
        let map = |keys: &[u64]| {
            Value::Map(
                keys.iter()
                    .map(|k| (Value::Integer((*k).into()), Value::Null))
                    .collect(),
            )
        };
        let dup = payload(&frame_value(1, 1, map(&[1, 1])));
        assert_eq!(Frame::decode_payload(&dup), Err(DecodeError::DuplicateKey));
        let unsorted = payload(&frame_value(1, 1, map(&[2, 1])));
        assert_eq!(
            Frame::decode_payload(&unsorted),
            Err(DecodeError::NonCanonical)
        );
    }

    #[test]
    fn rejects_unknown_version_and_type() {
        let p = payload(&frame_value(2, 1, Value::Bytes(vec![])));
        let err = Frame::decode_payload(&p).unwrap_err();
        assert_eq!(err, DecodeError::UnsupportedVersion(2));
        assert_eq!(err.code(), ErrorCode::UnsupportedVersion);
        let p = payload(&frame_value(1, 125, Value::Bytes(vec![])));
        let err = Frame::decode_payload(&p).unwrap_err();
        assert_eq!(err, DecodeError::UnknownMessageType(125));
        assert_eq!(err.code(), ErrorCode::UnknownMessageType);
    }

    #[test]
    fn rejects_bad_shapes() {
        let short = Value::Array(vec![Value::Integer(1.into()), Value::Integer(1.into())]);
        assert!(matches!(
            Frame::decode_payload(&payload(&short)),
            Err(DecodeError::Shape(_))
        ));
        let mut bad_rid = frame_value(1, 1, Value::Bytes(vec![]));
        if let Value::Array(items) = &mut bad_rid {
            items[2] = Value::Bytes(vec![0; 15]);
        }
        assert!(matches!(
            Frame::decode_payload(&payload(&bad_rid)),
            Err(DecodeError::Shape(_))
        ));
        let bad_error = payload(&frame_value(
            1,
            message_type::ERROR,
            Value::Integer(999.into()),
        ));
        assert!(matches!(
            Frame::decode_payload(&bad_error),
            Err(DecodeError::Shape(_))
        ));
        assert!(matches!(
            Frame::decode_payload(&[0xff]),
            Err(DecodeError::Cbor(_))
        ));
    }

    #[test]
    fn control_and_proxy_messages_round_trip_and_validate_request() {
        let spec = request::AdapterSpec {
            name: "bearer".into(),
            methods: vec!["GET".into(), "POST".into()],
            auth_header: "authorization".into(),
            auth_prefix: "Bearer ".into(),
            extra_auth_fields: vec![],
            forbidden_headers: vec![],
            forbidden_query_params: vec![],
            max_body: 4096,
            allow_empty_segments: false,
            body_selector: None,
            operations: vec![],
        };
        let conn = request::Connection {
            tunnel_target: Some("api.example.test:443".into()),
            sni: Some("api.example.test".into()),
        };
        let vreq = request::parse(
            &spec,
            &conn,
            b"POST /v1/chat?mode=fast HTTP/1.1\r\nHost: api.example.test\r\nContent-Length: 2\r\n\r\nhi",
        )
        .unwrap();
        assert!(vreq.verify_against_spec(&spec).is_ok());

        let messages = [
            Message::PolicyApply {
                policy: vec![1, 2, 3],
            },
            Message::PolicyApplied { policy_epoch: 7 },
            Message::VaultInit,
            Message::ControlOk,
            Message::VaultImport {
                owner_uid: 1000,
                path: "/app/token".into(),
                tier: 1,
                provider: "example".into(),
                material: b"synthetic-secret".to_vec(),
            },
            Message::VaultVersion { version: 3 },
            Message::VaultRetire {
                path: "/app/token".into(),
                version: 3,
            },
            Message::SessionPrepare {
                service_id: [1; 16],
                incarnation_id: [2; 16],
                nonce: [3; 16],
                digest: [4; 32],
                job_deadline: Some(9999),
                path: "/app/token".into(),
                tier: 1,
                assurance: 1,
                local_lifetime_secs: 60,
                upstream_lifetime_secs: Some(300),
                scopes: vec!["chat".into()],
                destination: Some("api.example.test:443".into()),
                delivery_mode: 2,
            },
            Message::SessionPrepared {
                session_id: [1; 16],
            },
            Message::SessionBind {
                session_id: [1; 16],
                service_id: [1; 16],
                incarnation_id: [2; 16],
                nonce: [3; 16],
                digest: [4; 32],
                observed_at: 100,
            },
            Message::OperatorSessionBind {
                owner_uid: 65532,
                service_id: [1; 16],
                incarnation_id: [2; 16],
                nonce: [3; 16],
                digest: [4; 32],
                path: "/melt/db/app_rw".into(),
                tier: 1,
                local_lifetime_secs: 60,
                scopes: vec!["connect".into()],
                destination: "127.0.0.1:5432".into(),
            },
            Message::SessionAuthorizeUse {
                session_id: [1; 16],
                incarnation_id: [2; 16],
                observed_at: 105,
            },
            Message::SessionUses {
                session_id: [1; 16],
                expires_at: 160,
                policy_epoch: 1,
            },
            Message::SessionRenew {
                session_id: [1; 16],
                incarnation_id: [2; 16],
                service_id: [1; 16],
                digest: [4; 32],
                observed_at: 110,
            },
            Message::OperatorSessionRenew {
                owner_uid: 65532,
                session_id: [1; 16],
                incarnation_id: [2; 16],
                service_id: [1; 16],
                digest: [4; 32],
                observed_at: 110,
            },
            Message::SessionRenewed {
                session_id: [1; 16],
                expires_at: 1090,
            },
            Message::SessionDeny {
                scope_kind: 1,
                scope_id: vec![1, 2, 3],
            },
            Message::EmergencyStop {
                scope_kind: 2,
                scope_id: vec![4, 5, 6],
            },
            Message::ConfirmReconcile,
            Message::ReportSourceHealth {
                source: "proxy-audit".into(),
                healthy: true,
            },
            Message::CheckSourcesHealthy,
            Message::SourcesHealthStatus {
                healthy: true,
                degraded_optional: vec!["opt-log".into()],
            },
            Message::AuthorizeProxyRequest {
                session_id: [1; 16],
                path: "/app/token".into(),
                scopes: vec!["chat".into()],
                request: vreq,
                incarnation_id: [2; 16],
                observed_at: 100,
            },
            Message::ProxyRequestAuthorized {
                session_id: [1; 16],
                request_hash: [7; 32],
                authorized_at: 100,
                expires_at: 105,
                policy_epoch: 1,
            },
            Message::ReauthorizeProxyStream {
                session_id: [1; 16],
                request_hash: [7; 32],
                incarnation_id: [2; 16],
                observed_at: 104,
            },
            Message::EndProxyRequest {
                session_id: [1; 16],
                request_hash: [7; 32],
            },
            Message::ReleaseToBroker {
                session_id: [1; 16],
                path: "/app/token".into(),
                scopes: vec!["chat".into()],
                destination: Some("api.example.test:443".into()),
                incarnation_id: [2; 16],
                observed_at: 100,
            },
            Message::BrokerRelease {
                session_id: [1; 16],
                path: "/app/token".into(),
                version: 1,
                expires_at: 1060,
                secret: b"SYNTH_TOKEN".to_vec(),
            },
            Message::RuntimeRefused {
                code: 55,
                reason: "SourcePaused".into(),
            },
        ];

        for message in messages {
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        assert!(!request::supported_client_matrix().is_empty());
    }

    #[test]
    fn static_secret_messages_round_trip_and_never_debug_the_value() {
        const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-4e1c";
        let messages = vec![
            Message::SecretStore {
                owner_uid: 1000,
                path: "/db/app/role".into(),
                secret: SecretBytes::new(PW.to_vec()),
            },
            Message::SecretRelease {
                path: "/db/app/role".into(),
            },
            Message::SecretReleased {
                path: "/db/app/role".into(),
                version: 3,
                secret: SecretBytes::new(PW.to_vec()),
            },
        ];
        let types = [
            message_type::SECRET_STORE,
            message_type::SECRET_RELEASE,
            message_type::SECRET_RELEASED,
        ];
        for (message, ty) in messages.into_iter().zip(types) {
            assert_eq!(message.message_type(), ty);
            assert!(!format!("{message:?}").contains("SYNTHETIC"));
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert!(!format!("{frame:?}").contains("SYNTHETIC"));
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        // The body schemas are fixed: a release carrying anything beyond the
        // path, such as a claimed UID, is malformed.
        let extra = payload(&frame_value(
            1,
            message_type::SECRET_RELEASE,
            Value::Array(vec![
                Value::Text("/db/app/role".into()),
                Value::Integer(1000.into()),
            ]),
        ));
        assert!(matches!(
            Frame::decode_payload(&extra),
            Err(DecodeError::Shape(_))
        ));
        let bad_secret = payload(&frame_value(
            1,
            message_type::SECRET_STORE,
            Value::Array(vec![
                Value::Integer(1000.into()),
                Value::Text("/db/app/role".into()),
                Value::Text("not bytes".into()),
            ]),
        ));
        assert!(matches!(
            Frame::decode_payload(&bad_secret),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn provider_messages_round_trip_keep_their_numbers_and_hold_no_secret_field() {
        let lease = ProviderLeaseWire {
            operation_id: [1; 16],
            session_id: [2; 16],
            state: PROVIDER_LEASE_ACCEPTED,
            violation: 0,
            revoke: PROVIDER_LEASE_REVOKE_NONE,
            local_expires_at: 100,
            provider_expires_at: 400,
            granted_scopes: vec!["contents:read".into()],
            non_revocable_copy: true,
        };
        let messages = vec![
            Message::ProviderMint {
                session_id: [2; 16],
                path: "/app/key".into(),
                scopes: vec!["contents:read".into()],
                destination: String::new(),
                upstream_lifetime_secs: 300,
                incarnation_id: [3; 16],
                observed_at: 10,
            },
            Message::ProviderMintIntent {
                operation_id: [1; 16],
                session_id: [2; 16],
                identity: "prov-a".into(),
                path: "/app/key".into(),
                scopes: vec!["contents:read".into()],
                requested_upstream_secs: 300,
                issued_at: 10,
                deadline: 20,
            },
            Message::ProviderMintComplete {
                operation_id: [1; 16],
                outcome: PROVIDER_OUTCOME_MINTED,
                granted_scopes: vec!["contents:read".into()],
                provider_expires_at: 310,
                handle_digest: [5; 32],
                scope_assurance: PROVIDER_ASSURANCE_VERIFIED,
            },
            Message::ProviderMintVerdict {
                kind: PROVIDER_VERDICT_REJECTED,
                local_expires_at: 0,
                provider_expires_at: 0,
                violation: 3,
                revoke_required: true,
                exposure_until: 0,
            },
            Message::ProviderRevokeOrdersRequest,
            Message::ProviderRevokeOrders {
                orders: vec![ProviderOrderWire {
                    operation_id: [1; 16],
                    handle_digest: [5; 32],
                }],
            },
            Message::ProviderRevokeReport {
                operation_id: [1; 16],
                outcome: PROVIDER_REVOKE_PENDING,
            },
            Message::ProviderRevokeRequest {
                operation_id: [1; 16],
            },
            Message::ProviderLeasesRequest,
            Message::ProviderLeases {
                leases: vec![lease.clone()],
            },
        ];
        for (message, ty) in messages.into_iter().zip(76..=85) {
            assert_eq!(message.message_type(), ty);
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        // More leases than one reply may carry are malformed, not truncated.
        let many = Message::ProviderLeases {
            leases: vec![lease; MAX_PROVIDER_LEASES + 1],
        };
        let frame = Frame {
            request_id: rid(),
            message: many,
        };
        assert!(matches!(
            Frame::decode_payload(&frame.encode_payload()),
            Err(DecodeError::Shape(_))
        ));
        // A request with a body is malformed.
        let bad = payload(&frame_value(
            1,
            message_type::PROVIDER_LEASES_REQUEST,
            Value::Array(vec![]),
        ));
        assert!(matches!(
            Frame::decode_payload(&bad),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn the_provider_inspect_messages_are_100_and_101_and_round_trip() {
        let report = Message::ProviderInspectReport {
            operation_id: [1; 16],
            outcome: PROVIDER_INSPECT_ISSUED,
            handle_digest: [9; 32],
            provider_expires_at: 4600,
        };
        let verdict = Message::ProviderInspectVerdict {
            kind: PROVIDER_INSPECT_VERDICT_REVOKE,
            exposure_until: 4600,
        };
        for (message, ty) in [(report, 100), (verdict, 101)] {
            assert_eq!(message.message_type(), ty);
            let frame = Frame {
                request_id: [1; 16],
                message: message.clone(),
            };
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        let short = payload(&frame_value(
            1,
            message_type::PROVIDER_INSPECT_REPORT,
            Value::Array(vec![Value::Bytes(vec![1; 16])]),
        ));
        assert!(matches!(
            Frame::decode_payload(&short),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn the_app_jwt_messages_are_98_and_99_round_trip_and_are_bounded() {
        let sign = Message::AppJwtSign {
            path: "/app/github/key".into(),
            signing_input: b"eyJhbGciOiJSUzI1NiJ9.eyJpc3MiOjF9".to_vec(),
        };
        let sig = Message::AppJwtSignature {
            signature: vec![7; 256],
        };
        for (message, ty) in [(sign, 98), (sig, 99)] {
            assert_eq!(message.message_type(), ty);
            let frame = Frame {
                request_id: [1; 16],
                message: message.clone(),
            };
            let back = Frame::decode_payload(&frame.encode_payload()).unwrap();
            assert_eq!(back.message, message);
        }
        let too_long = Frame {
            request_id: [1; 16],
            message: Message::AppJwtSign {
                path: "/a".into(),
                signing_input: vec![b'a'; MAX_APP_JWT_INPUT + 1],
            },
        };
        assert!(matches!(
            Frame::decode_payload(&too_long.encode_payload()),
            Err(DecodeError::Shape(_))
        ));
        let long_sig = Frame {
            request_id: [1; 16],
            message: Message::AppJwtSignature {
                signature: vec![0; MAX_APP_JWT_SIGNATURE + 1],
            },
        };
        assert!(matches!(
            Frame::decode_payload(&long_sig.encode_payload()),
            Err(DecodeError::Shape(_))
        ));
        // A body of the wrong shape is malformed.
        let bad = payload(&frame_value(
            1,
            message_type::APP_JWT_SIGN,
            Value::Array(vec![Value::Text("/a".into())]),
        ));
        assert!(matches!(
            Frame::decode_payload(&bad),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn db_broker_messages_round_trip_keep_their_numbers_and_never_debug_the_password() {
        const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-broker-9a2f";
        let messages = vec![
            Message::AuthorizeDbConnection {
                session_id: [1; 16],
                path: "/app/db".into(),
                destination: "127.0.0.1:6000".into(),
                database: "appdb".into(),
                role: "app".into(),
                scopes: vec!["connect".into()],
                client_uid: 1000,
                connection_id: [4; 16],
                incarnation_id: [2; 16],
                observed_at: 100,
            },
            Message::DbConnectionAuthorized {
                session_id: [1; 16],
                connection_hash: [7; 32],
                authorized_at: 100,
                expires_at: 105,
                policy_epoch: 1,
                version: 1,
                secret: SecretBytes::new(PW.to_vec()),
            },
            Message::ReauthorizeDbConnection {
                session_id: [1; 16],
                connection_hash: [7; 32],
                incarnation_id: [2; 16],
                observed_at: 104,
            },
            Message::EndDbConnection {
                session_id: [1; 16],
                connection_hash: [7; 32],
            },
            Message::SubscribeDbRevokes {
                session_id: [1; 16],
            },
            Message::DbConnectionRevoked {
                session_id: [1; 16],
                connection_hash: [7; 32],
                code: 9,
            },
        ];
        // Appended numbers: no existing type was renumbered.
        let types = [61, 62, 63, 64, 184, 185];
        for (message, ty) in messages.into_iter().zip(types) {
            assert_eq!(message.message_type(), ty);
            assert!(!format!("{message:?}").contains("SYNTHETIC"));
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert!(!format!("{frame:?}").contains("SYNTHETIC"));
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        assert_eq!(message_type::SECRET_RELEASED, 60);
        assert_eq!(VERSION, 1);
        // The broker is never a field: an authorization that names one more
        // value, such as a claimed broker UID, is malformed.
        let mut fields = vec![
            Value::Bytes(vec![1; 16]),
            Value::Text("/app/db".into()),
            Value::Text("127.0.0.1:6000".into()),
            Value::Text("appdb".into()),
            Value::Text("app".into()),
            Value::Array(vec![]),
            Value::Integer(1000.into()),
            Value::Bytes(vec![4; 16]),
            Value::Bytes(vec![2; 16]),
            Value::Integer(100.into()),
        ];
        fields.push(Value::Integer(3000.into()));
        let extra = payload(&frame_value(
            1,
            message_type::AUTHORIZE_DB_CONNECTION,
            Value::Array(fields),
        ));
        assert!(matches!(
            Frame::decode_payload(&extra),
            Err(DecodeError::Shape(_))
        ));
        // A client UID that does not fit 32 bits is malformed.
        let wide = payload(&frame_value(
            1,
            message_type::AUTHORIZE_DB_CONNECTION,
            Value::Array(vec![
                Value::Bytes(vec![1; 16]),
                Value::Text("/app/db".into()),
                Value::Text("127.0.0.1:6000".into()),
                Value::Text("appdb".into()),
                Value::Text("app".into()),
                Value::Array(vec![]),
                Value::Integer((u64::from(u32::MAX) + 1).into()),
                Value::Bytes(vec![4; 16]),
                Value::Bytes(vec![2; 16]),
                Value::Integer(100.into()),
            ]),
        ));
        assert!(matches!(
            Frame::decode_payload(&wide),
            Err(DecodeError::Shape(_))
        ));
    }

    fn receipt() -> ActivationReceipt {
        ActivationReceipt {
            issuer_id: [7; 16],
            key_epoch: 3,
            audience: "fastenv-native@host-1".into(),
            domain: "domain-a".into(),
            deployment: "shop".into(),
            service_id: [1; 16],
            generation: 1,
            incarnation_id: [2; 16],
            digest: [4; 32],
            nonce: [3; 16],
            session_id: [5; 16],
            policy_epoch: 9,
            issued_at: 100,
            expires_at: 115,
            signature: [6; SIGNATURE_LEN],
        }
    }

    #[test]
    fn the_activation_receipt_is_typed_message_66_and_round_trips() {
        let message = Message::ActivationReceipt(receipt());
        // 65 is `OperatorSessionBind`. The receipt takes the next free number.
        assert_eq!(message.message_type(), 66);
        assert_eq!(message_type::ACTIVATION_RECEIPT, 66);
        let frame = Frame {
            request_id: rid(),
            message,
        };
        assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        assert_eq!(VERSION, 1);
    }

    #[test]
    fn the_password_hash_messages_are_73_and_74_round_trip_and_never_debug_the_hash() {
        const PHC: &[u8] = b"$argon2id$v=19$m=65536,t=3,p=1$SYNTHETICsalt$SYNTHETIChash";
        let messages = vec![
            Message::PasswordHashRelease {
                path: "/melt/app/first-admin".into(),
            },
            Message::PasswordHashReleased {
                path: "/melt/app/first-admin".into(),
                version: 2,
                phc: SecretBytes::new(PHC.to_vec()),
            },
        ];
        // 68 to 72 are taken: appended numbers, no existing type renumbered.
        for (message, ty) in messages.into_iter().zip([73, 74]) {
            assert_eq!(message.message_type(), ty);
            assert!(!format!("{message:?}").contains("SYNTHETIC"));
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert!(!format!("{frame:?}").contains("SYNTHETIC"));
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        assert_eq!(message_type::PASSWORD_HASH_RELEASE, 73);
        assert_eq!(message_type::PASSWORD_HASH_RELEASED, 74);
        assert_eq!(VERSION, 1);
        // The peer is never a field: a request that names a UID too is malformed.
        let extra = payload(&frame_value(
            1,
            message_type::PASSWORD_HASH_RELEASE,
            Value::Array(vec![
                Value::Text("/melt/app/first-admin".into()),
                Value::Integer(1000.into()),
            ]),
        ));
        assert!(matches!(
            Frame::decode_payload(&extra),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn the_scram_verifier_messages_are_68_and_69_round_trip_and_never_debug_the_verifier() {
        const VERIFIER: &[u8] = b"SCRAM-SHA-256$4096:SYNTHETICsalt$SYNTHETICstored:SYNTHETICserver";
        let messages = vec![
            Message::ScramVerifierRelease {
                path: "/melt/db/postgres".into(),
            },
            Message::ScramVerifierReleased {
                path: "/melt/db/postgres".into(),
                version: 2,
                verifier: SecretBytes::new(VERIFIER.to_vec()),
            },
        ];
        // 65 to 67 are taken: appended numbers, no existing type renumbered.
        for (message, ty) in messages.into_iter().zip([68, 69]) {
            assert_eq!(message.message_type(), ty);
            assert!(!format!("{message:?}").contains("SYNTHETIC"));
            let frame = Frame {
                request_id: rid(),
                message,
            };
            assert!(!format!("{frame:?}").contains("SYNTHETIC"));
            assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        }
        assert_eq!(message_type::SCRAM_VERIFIER_RELEASE, 68);
        assert_eq!(message_type::SCRAM_VERIFIER_RELEASED, 69);
        assert_eq!(VERSION, 1);
        // The peer is never a field: a request that names a UID too is malformed.
        let extra = payload(&frame_value(
            1,
            message_type::SCRAM_VERIFIER_RELEASE,
            Value::Array(vec![
                Value::Text("/melt/db/postgres".into()),
                Value::Integer(1000.into()),
            ]),
        ));
        assert!(matches!(
            Frame::decode_payload(&extra),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn the_first_import_is_message_70_round_trips_and_never_debugs_the_material() {
        let message = Message::VaultImportNew {
            owner_uid: 1000,
            path: "/melt/db/postgres".into(),
            tier: 1,
            provider: "melt-pg".into(),
            material: SecretBytes::new(b"SYNTHETIC-admin-password".to_vec()),
        };
        // 68 and 69 are taken: an appended number, no existing type renumbered.
        assert_eq!(message.message_type(), 70);
        assert_eq!(message_type::VAULT_IMPORT_NEW, 70);
        assert!(!format!("{message:?}").contains("SYNTHETIC"));
        let frame = Frame {
            request_id: rid(),
            message,
        };
        assert!(!format!("{frame:?}").contains("SYNTHETIC"));
        assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        // The body is `VaultImport`'s, field for field: the same array decodes
        // under either type.
        let body = || {
            Value::Array(vec![
                Value::Integer(7.into()),
                Value::Text("/p".into()),
                Value::Integer(1.into()),
                Value::Text("x".into()),
                Value::Bytes(b"v".to_vec()),
            ])
        };
        let new = Frame::decode_payload(&payload(&frame_value(
            1,
            message_type::VAULT_IMPORT_NEW,
            body(),
        )))
        .unwrap();
        let old = Frame::decode_payload(&payload(&frame_value(
            1,
            message_type::VAULT_IMPORT,
            body(),
        )))
        .unwrap();
        match (new.message, old.message) {
            (
                Message::VaultImportNew {
                    owner_uid,
                    path,
                    tier,
                    provider,
                    material,
                },
                Message::VaultImport {
                    owner_uid: o2,
                    path: p2,
                    tier: t2,
                    provider: v2,
                    material: m2,
                },
            ) => {
                assert_eq!((owner_uid, path, tier, provider), (o2, p2, t2, v2));
                assert_eq!(material.expose(), m2.as_slice());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(VERSION, 1);
    }

    #[test]
    fn the_watcher_bind_is_typed_message_67_carries_no_evidence_and_round_trips() {
        let message = Message::WatcherSessionBind {
            session_id: [5; 16],
            domain: "dom".into(),
            deployment: "dep".into(),
            service_id: [1; 16],
            generation: 2,
            incarnation_id: [2; 16],
            digest: [4; 32],
            nonce: [3; 16],
        };
        // 65 is `OperatorSessionBind` and 66 is `ActivationReceipt`.
        assert_eq!(message.message_type(), 67);
        assert_eq!(message_type::WATCHER_SESSION_BIND, 67);
        let frame = Frame {
            request_id: rid(),
            message,
        };
        assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        // An observation time appended as a ninth field is not this message.
        let nine = payload(&frame_value(
            1,
            message_type::WATCHER_SESSION_BIND,
            Value::Array(vec![
                Value::Bytes(vec![5; 16]),
                Value::Text("dom".into()),
                Value::Text("dep".into()),
                Value::Bytes(vec![1; 16]),
                Value::Integer(2.into()),
                Value::Bytes(vec![2; 16]),
                Value::Bytes(vec![4; 32]),
                Value::Bytes(vec![3; 16]),
                Value::Integer(100.into()),
            ]),
        ));
        assert!(matches!(
            Frame::decode_payload(&nine),
            Err(DecodeError::Shape(_))
        ));
    }

    #[test]
    fn the_environment_release_is_typed_message_71_round_trips_and_never_debugs_a_value() {
        const VALUE: &[u8] = b"SYNTHETIC-env-value-71";
        let message = Message::ActivationReceiptEnv(ActivationReceiptEnv {
            receipt: receipt(),
            incarnation_id: [2; 16],
            nonce: [3; 16],
            entries: vec![EnvVar {
                name: "MELT_DB_PASSWORD".into(),
                value: SecretBytes::new(VALUE.to_vec()),
            }],
        });
        // 70 is `VaultImportNew`. The release takes the next free number.
        assert_eq!(message.message_type(), 71);
        assert_eq!(message_type::ACTIVATION_RECEIPT_ENV, 71);
        assert!(!format!("{message:?}").contains("SYNTHETIC"));
        let frame = Frame {
            request_id: rid(),
            message,
        };
        assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
        // An entry that is not a pair is malformed.
        let bad = payload(&frame_value(
            1,
            message_type::ACTIVATION_RECEIPT_ENV,
            Value::Array(vec![
                receipt_value(&receipt()),
                Value::Bytes(vec![2; 16]),
                Value::Bytes(vec![3; 16]),
                Value::Array(vec![Value::Array(vec![Value::Text("A".into())])]),
            ]),
        ));
        assert!(matches!(
            Frame::decode_payload(&bad),
            Err(DecodeError::Shape(_))
        ));
        assert_eq!(VERSION, 1);
    }

    #[test]
    fn the_watcher_bind_with_environment_is_typed_message_72_and_round_trips() {
        let message = Message::WatcherSessionBindEnv {
            session_id: [5; 16],
            domain: "dom".into(),
            deployment: "dep".into(),
            service_id: [1; 16],
            generation: 2,
            incarnation_id: [2; 16],
            digest: [4; 32],
            nonce: [3; 16],
            env: vec![EnvBinding {
                name: "MELT_DB_PASSWORD".into(),
                path: "/melt/db-env/app_rw".into(),
            }],
        };
        assert_eq!(message.message_type(), 72);
        assert_eq!(message_type::WATCHER_SESSION_BIND_ENV, 72);
        let frame = Frame {
            request_id: rid(),
            message,
        };
        assert_eq!(Frame::decode_payload(&frame.encode_payload()), Ok(frame));
    }

    #[test]
    fn the_watcher_bind_with_a_scram_verifier_is_typed_message_75_with_golden_bytes() {
        let message = Message::WatcherSessionBindScramVerifier {
            session_id: [5; 16],
            domain: "d".into(),
            deployment: "e".into(),
            service_id: [1; 16],
            generation: 2,
            incarnation_id: [2; 16],
            digest: [4; 32],
            nonce: [3; 16],
            variable: "V".into(),
            path: "/p".into(),
        };
        assert_eq!(message.message_type(), 75);
        assert_eq!(message_type::WATCHER_SESSION_BIND_SCRAM_VERIFIER, 75);
        // 72 to 74 are taken: an appended number, no existing type renumbered.
        assert_eq!(message_type::PASSWORD_HASH_RELEASED, 74);
        let frame = Frame {
            request_id: rid(),
            message,
        };
        // array(4), 1, uint 75, bytes(16) request ID, then array(10): the
        // eight fields of type 67, text(1) "V", text(2) "/p". Only names.
        let mut expected = vec![0x84, 0x01, 0x18, 0x4b, 0x50];
        expected.extend(0u8..16);
        expected.push(0x8a);
        expected.push(0x50);
        expected.extend([5u8; 16]);
        expected.extend([0x61, b'd', 0x61, b'e', 0x50]);
        expected.extend([1u8; 16]);
        expected.extend([0x02, 0x50]);
        expected.extend([2u8; 16]);
        expected.extend([0x58, 0x20]);
        expected.extend([4u8; 32]);
        expected.push(0x50);
        expected.extend([3u8; 16]);
        expected.extend([0x61, b'V', 0x62, b'/', b'p']);
        let bytes = frame.encode();
        assert_eq!(&bytes[4..], &expected[..]);
        assert_eq!(Frame::decode_payload(&expected), Ok(frame));
        // The peer is never a field: a body that names a UID too is malformed.
        let mut items = vec![
            Value::Bytes(vec![5; 16]),
            Value::Text("d".into()),
            Value::Text("e".into()),
            Value::Bytes(vec![1; 16]),
            Value::Integer(2.into()),
            Value::Bytes(vec![2; 16]),
            Value::Bytes(vec![4; 32]),
            Value::Bytes(vec![3; 16]),
            Value::Text("V".into()),
            Value::Text("/p".into()),
        ];
        let ok = payload(&frame_value(
            1,
            message_type::WATCHER_SESSION_BIND_SCRAM_VERIFIER,
            Value::Array(items.clone()),
        ));
        assert_eq!(ok, expected);
        items.push(Value::Integer(1000.into()));
        let extra = payload(&frame_value(
            1,
            message_type::WATCHER_SESSION_BIND_SCRAM_VERIFIER,
            Value::Array(items),
        ));
        assert!(matches!(
            Frame::decode_payload(&extra),
            Err(DecodeError::Shape(_))
        ));
        assert_eq!(VERSION, 1);
    }

    #[test]
    fn a_receipt_with_a_missing_field_or_a_short_signature_is_malformed() {
        let full = |sig: Vec<u8>| {
            vec![
                Value::Bytes(vec![7; 16]),
                Value::Integer(3.into()),
                Value::Text("aud".into()),
                Value::Text("dom".into()),
                Value::Text("dep".into()),
                Value::Bytes(vec![1; 16]),
                Value::Integer(1.into()),
                Value::Bytes(vec![2; 16]),
                Value::Bytes(vec![4; 32]),
                Value::Bytes(vec![3; 16]),
                Value::Bytes(vec![5; 16]),
                Value::Integer(9.into()),
                Value::Integer(100.into()),
                Value::Integer(115.into()),
                Value::Bytes(sig),
            ]
        };
        let ok = payload(&frame_value(
            1,
            message_type::ACTIVATION_RECEIPT,
            Value::Array(full(vec![6; SIGNATURE_LEN])),
        ));
        assert!(Frame::decode_payload(&ok).is_ok());
        let short = payload(&frame_value(
            1,
            message_type::ACTIVATION_RECEIPT,
            Value::Array(full(vec![6; SIGNATURE_LEN - 1])),
        ));
        assert!(matches!(
            Frame::decode_payload(&short),
            Err(DecodeError::Shape(_))
        ));
        let mut fewer = full(vec![6; SIGNATURE_LEN]);
        fewer.remove(10);
        let missing = payload(&frame_value(
            1,
            message_type::ACTIVATION_RECEIPT,
            Value::Array(fewer),
        ));
        assert!(matches!(
            Frame::decode_payload(&missing),
            Err(DecodeError::Shape(_))
        ));
    }
}

// Proposal modules are inert; no production registration.
pub mod audit_wire;
pub mod binding;
pub mod fence_wire;
pub mod log_monitor;
pub mod monitor_wire;
pub mod rotation_wire;
pub mod seal_wire;
pub mod sync_wire;
pub mod team_wire;
