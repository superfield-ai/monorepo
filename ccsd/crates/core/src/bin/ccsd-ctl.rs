//! `ccsd-ctl`: the operator's command for a running `ccsd` (feature
//! `ccsd-operator-cli`).
//!
//! ```text
//! ccsd-ctl policy check FILE
//! ccsd-ctl --socket PATH policy apply FILE
//! ccsd-ctl --socket PATH session bind --workload NAME --uid UID --path VAULT_PATH
//!     --destination HOST:PORT --digest sha256:HEX64
//!     [--scope SCOPE ...] [--tier N] [--lifetime-secs SECS]
//! ccsd-ctl --socket PATH session keep (the flags of session bind, and --run-as UID) -- BROKER_COMMAND [ARG ...]
//! ccsd-ctl --socket PATH vault import --path VAULT_PATH --owner-uid UID
//!     --tier N --provider NAME [--replace]
//! ccsd-ctl --socket PATH secret store --path SECRET_PATH --owner-uid UID
//! ccsd-ctl --socket PATH signing-key create --name NAME --owner-uid UID [--tier 1]
//! ccsd-ctl --socket PATH signing-key import --name NAME --owner-uid UID [--tier 1] < KEY.der
//! ccsd-ctl --socket PATH signing-key public --name NAME --out FILE
//! ccsd-ctl --socket PATH signing-key delete --name NAME
//! ccsd-ctl --socket PATH provider leases
//! ccsd-ctl --socket PATH provider revoke OPERATION_ID_HEX32
//! ccsd-ctl --socket PATH rotation start PATH [--lease HEX32] --deadline-secs N --overlap-secs N
//! ccsd-ctl --socket PATH rotation advance JOB_HEX32 stage|canary|activate|retire
//! ccsd-ctl --socket PATH rotation abort JOB_HEX32
//! ccsd-ctl --socket PATH rotation exhausted
//! ccsd-ctl --socket PATH rotation clear JOB_HEX32
//! ccsd-ctl --socket PATH rotation reconcile JOB_HEX32
//! ccsd-ctl --socket PATH rotation show [JOB_HEX32]
//! ccsd-ctl --socket PATH rotation schedules
//! ccsd-ctl --socket PATH team request policy FILE --out-dir DIR [--validity-secs N]
//! ccsd-ctl --socket PATH team request roster FILE --out-dir DIR [--validity-secs N]
//! ccsd-ctl --socket PATH team pending --out-dir DIR
//! ccsd-ctl --socket PATH team execute BUNDLE_FILE
//! ccsd-ctl --socket PATH team roster [--out FILE]
//! ccsd-ctl --socket PATH incidents request --out-dir DIR [--validity-secs N]
//! ccsd-ctl --socket PATH incidents clear [--bundle FILE]
//! ccsd-ctl --socket PATH fence status
//! ccsd-ctl --socket PATH fence item1|expiry-wait|activate
//! ccsd-ctl --socket PATH fence infrastructure|manual|unfenced EVIDENCE_FILE
//! ccsd-ctl --socket PATH audit rotate-key
//! ccsd-ctl --socket PATH reconcile confirm
//! ccsd-ctl --socket PATH seal migrate SEAL_SOCKET|rotate-kek|erase-retired [--bundle FILE]
//! ccsd-ctl seal-service SERVICE_SOCKET stage|status|promote|erase-retired [--service-uid UID] [--service-key HEX64] [--hardened]
//! ccsd-ctl --socket PATH seal request migrate SEAL_SOCKET|rotate-kek|erase-retired --out-dir DIR
//! ccsd-ctl restore --backup FILE --store DIR --store-id HEX32 [--kek-dir DIR]
//!     [--checkpoint-socket SOCKET --checkpoint-key HEX64] (hardened: from the install config)
//!     [--checkpoint-hardened] [--development-reset] [--profile development|hardened]
//!     [--fencing-config FILE] [--seal-socket SOCKET] [--development-unfenced] (ADR 0039)
//! ccsd-ctl receipt-key create FILE
//! ccsd-ctl verifier-key create FILE
//! ccsd-ctl release-key create FILE
//! ccsd-ctl artifacts sbom --lock Cargo.lock [--packages LIST] --out FILE
//! ccsd-ctl artifacts sign --dir DIR --key KEYFILE
//! ccsd-ctl verify-artifacts --dir DIR --public-key HEX64
//!
//! The last four are the release commands (ADR 0028, `ccsd::artifacts`). They
//! open no socket. `verify-artifacts` exits non-zero and names the wrong signer,
//! the modified or missing file, or the changed manifest.
//! ```
//!
//! Every command that changes core talks to core's own socket and acts with
//! this process's kernel UID, the operator's own identity. Core reads that
//! UID from the socket and decides. Nothing on the command line names the
//! caller. A caller core does not accept is refused by name: its UID and
//! user name, and the `ccsd` flag that would admit it.
//!
//! * `policy check FILE` compiles the policy authoring file and prints its
//!   canonical hash. It opens no socket.
//! * `policy apply FILE` compiles it and sends `PolicyApply`. Core takes it
//!   only from an `--admin` UID. It prints the applied policy epoch.
//! * `session bind` sends `OperatorSessionBind`: core prepares and binds a
//!   broker session (delivery `ccsd-proxy`) whose principal is `--uid`, the
//!   workload's UID, and policy is checked for that UID. Core takes it only
//!   from an `--admin` UID. The incarnation and nonce are fresh from the OS
//!   CSPRNG. The service ID is derived from `--workload`. It prints
//!   `--session-id HEX --incarnation-id HEX`, the two `ccsd-pg-broker` flags
//!   that name the session, on one line. The digest is the administrator's
//!   statement, never checked against a running workload, so this is the
//!   development bind path. Production binds through fastenv: `ccsd
//!   --fastenv FILE` and the workload's `WatcherSessionBind`, where the
//!   daemon reads the prepared record itself and renews the session (feature
//!   `ccsd-daemon-renews-from-fastenv`, `ccsd/docs/architecture.md`). A
//!   session `session bind` binds is never renewed.
//! * `session keep` binds the same session, runs the broker command after
//!   `--` with `--session-id` and `--incarnation-id` added, and renews the
//!   session every 20 seconds for as long as the command runs and core's
//!   journal, which is bounded, has room (ADR 0035). It binds a new
//!   session and starts the broker again when core no longer holds the old
//!   one, as after a restart of core. After a denial it ends the broker, binds
//!   nothing more and waits to be stopped. A `--uid` other than this
//!   process's own is a separate account (item 14): this command, an
//!   administrator, renews with `OperatorSessionRenew` for the owner.
//!   `--run-as UID` runs the broker command as that account, which needs
//!   `CAP_SETUID` and `CAP_SETGID`. `--lifetime-secs` is at least 30. Core audits every bind and renewal. Code:
//!   `ccsd_core::session_keep` (ADR 0035, items 11 and 12).
//! * `vault import` stores one password or key in core's vault for the owner
//!   UID, at the tier, for the provider whose broker reads it (feature
//!   `ccsd-ctl-imports-admin-password`). It is how an administrator puts a
//!   Postgres server's admin password in CCSD before the first deploy: a
//!   Tier 1 entry of provider `melt-pg` at `/melt/db/postgres`, owned by the
//!   UID that runs `melt deploy` and `melt init-host`. The value is read once:
//!   from a prompt with echo off when standard input is a terminal, otherwise
//!   from standard input, one line. It is never an argument, a file or an
//!   environment variable, and an argument that names one (`--password` and
//!   the like) is refused by name. Nothing prints it. The vault is created
//!   first when there is none. Core takes the import only from an `--admin`
//!   UID. Without `--replace` a path that already holds an active version is
//!   refused by name and nothing changes (wire type 70). It prints the path,
//!   the version, the owner, the tier and the provider. Code:
//!   `ccsd_core::operator_import`.
//! * `secret store` sends one `SecretStore` (ADR 0012, "Store", wire type 58,
//!   feature `ccsd-ctl-secret-store-from-stdin`): a static secret held for the
//!   owner UID, which takes it with `SecretRelease`. The value is read once,
//!   to its end of input: standard input to its end from a pipe, or, when
//!   standard input is a terminal, a prompt with echo off up to Ctrl-D. It is
//!   at most 65536 bytes, with interior newlines kept and one trailing `\n`
//!   (or `\r\n`) dropped. An empty value, a longer one and a NUL byte are
//!   refused by name. Nothing is sent before the whole input is read and
//!   checked. While the prompt is open, an interrupt, a signal, a closed
//!   terminal, a control character or input around the value also stores
//!   nothing, and the prompt reads on until the terminal is silent, so that
//!   pasted lines do not reach the shell. What it does not cover is listed in
//!   `ccsd/docs/architecture.md`, "The operator's command" (code:
//!   `ccsd-ctl/secret_prompt.rs`). No argument, file or environment variable
//!   takes the value, and the command never prints it. The vault is created
//!   first when there is none. Core takes the store
//!   only from an `--admin` UID, and refuses a path that holds a broker entry
//!   (`BadName`). A refusal prints core's reason and `nothing changed`, except
//!   `Unavailable` and `JournalFault`, after which the version may or may not
//!   be stored. It prints `stored PATH version N for UID U`. A second store of
//!   the same path makes a new version and core crypto-erases the old one.
//! * `signing-key create|import|public|delete` manages durable code-signing
//!   keys (ADR 0040, wire types 214 to 217, `ccsd_core::signing_key_client`).
//!   `create` makes a P-256 key inside core. `import` reads one PKCS#8 DER
//!   P-256 private key from a pipe on standard input, once. No flag and no
//!   environment variable takes key bytes. `public` writes the public key as a
//!   PEM file that must not exist. `delete` crypto-erases the key. `create` and
//!   `import` make the vault first when there is none. Core takes `create`,
//!   `import` and `delete` only from an `--admin` UID, and `public` from the
//!   owner UID too.
//! * `provider leases` prints the caller's provider leases, the provider's own
//!   expiry beside the local one, and `non_revocable_copy=true` where a copy
//!   outlives revocation (wire types 84 and 85). `provider revoke ID` orders an
//!   individual revocation (type 83). Neither prints a credential or a handle.
//! * `rotation start|advance|abort|reconcile|show` drives the manual rotation job of one
//!   secret (ADR 0007, wire types 102 to 110). Core takes `start`, `advance`
//!   and `abort` only from an `--admin` UID that a typed `Rotate` policy rule
//!   names for that exact path, and refuses a Tier 2 path, a second job for a
//!   path, and a provider not on the daemon's `--rotation-provider` list, each
//!   by name. `advance` with `stage`, `canary` or `retire` journals the
//!   intent: the provider broker polls it, calls the provider and reports.
//!   Run `rotation show JOB` to read the outcome. `activate` is core's own
//!   step. `show` without a job lists every job. Each job prints as `name
//!   value` lines: `state`, `old_version`, `new_version`, `activated`,
//!   `rotated`, `cleanup_unconfirmed` and `provider_status` are separate
//!   fields and are never merged. The candidate is a digest prefix of eight
//!   hex digits. No secret, provider handle or full digest is printed. The
//!   caller is this process's kernel UID. `reconcile JOB` (wire type 112)
//!   clears a job in `outcome_unknown` without a retry: core journals an
//!   inspect, the broker asks the provider what the unknown effect left
//!   (`in_flight inspect` until it answers), and core moves the job to the
//!   state the answer proves or leaves it `outcome_unknown` when the inspect
//!   learned nothing. Run `rotation show JOB` to read the result. A job whose
//!   fifth retire did not finish ends `retire_exhausted`: `rotation exhausted`
//!   lists those jobs and `rotation clear JOB` moves one to `retire_cleared`,
//!   an audited record (the abort call, wire type 104). Code:
//!   `ccsd_core::rotation_client`. `rotation schedules` (wire types 160 and
//!   161) lists each scheduled rotation the daemon runs: `next_due`,
//!   `last_tick`, `last_result`, `last_job` and the `refusal` the last tick
//!   returned. `last_tick 0` means no tick has run since the daemon started.
//! * `team request|pending|execute|roster` drive team authorization (ADR 0001,
//!   wire types 113 to 120, `ccsd_core::team_client`). `team request policy
//!   FILE` compiles a policy authoring file whose `"mode"` is `"team"` and
//!   asks core to put it before the approvers. `team request roster FILE`
//!   sends a canonical roster built by `ccsd-approver roster`. Core replies
//!   with the canonical request, and the command writes `OPID.request` and
//!   `OPID.payload` (mode 0600, never overwriting) into `--out-dir` for the
//!   approvers. The requester is NOT a flag and NOT a field of the message:
//!   core binds `uid:<UID>` from this process's kernel identity (shown as
//!   `requester`), so an approver enrolled under that id cannot approve it.
//!   `team pending` writes every still-valid pending request the same way
//!   (a request rebuilt after a daemon restart has an empty payload file: the
//!   requester supplies it again). `team execute BUNDLE` submits the joined
//!   signatures and prints the outcome lines, or core's refusal by name.
//!   `team roster` prints the enrolled roster, and writes the canonical bytes
//!   to `--out`. Core takes every team call only from an `--admin` UID. The
//!   approvers sign with `ccsd-approver` and never connect to the socket
//!   here. `policy apply` refuses a `"mode": "team"` file by name.
//! * `fence status|item1|expiry-wait|activate|infrastructure|manual|unfenced`
//!   drives the writer fence of a recovered store (ADR 0025, ADR 0027, wire
//!   types 176 to 178, `ccsd_core::fence_client`). A store restored into a new
//!   incarnation serves nothing until `fence activate` succeeds. `status`
//!   prints the state, the missing parts, and the store, instances,
//!   incarnation and nonce a signer's evidence must name. `item1` makes core
//!   perform item 1 (the seal binding revoked, providers disabled, gateway
//!   removed, the new incarnation recorded). `infrastructure`, `manual` and
//!   `unfenced` submit an evidence file the signers made elsewhere. `unfenced`
//!   is the quorum exception: core refuses it in the hardened profile. A
//!   refusal prints core's reason, then the fence status so the missing parts
//!   show. Core takes every fence call only from an `--admin` UID.
//! * `incidents clear` lifts every saved block of a refused `TooManyIncidents`
//!   report, after the operator checked what it named (ADR 0010, wire types 218
//!   and 219). It prints each lease and source it lifted. It lifts no other
//!   denial and revives no session. Core takes it only from an `--admin` UID,
//!   refuses it as `NoIncidentBlock` when no block is saved, and audits it. In
//!   team mode a plain clear is refused `QuorumRequired`: `incidents request`
//!   (wire types 220 and 221) writes the request the approvers sign with
//!   `ccsd-approver`, and `--bundle FILE` runs the clear their bundle names.
//! * `reconcile confirm` ends a pending reconcile: a store left unclean, as by a
//!   power loss, opens in `ReconcileRequired` and grants nothing until a
//!   responder confirms (ADR 0010, wire type 48). Run it after you checked why
//!   the restart was unclean. It revives no session and lifts no denial. Core
//!   takes it only from a `--responder` UID, which need not be an `--admin`.
//!   With no reconcile pending it is refused by name. Core audits the confirm,
//!   and a refusal of a caller it accepted a connection from. This is not
//!   `rotation reconcile`, which resolves one rotation job.
//! * `audit rotate-key` starts a new audit stream epoch under a new signing
//!   key while core runs (ADR 0036, wire type 213). It prints each epoch and
//!   its key. Core takes it only from an `--admin` UID.
//! * `seal migrate SEAL_SOCKET|rotate-kek|erase-retired` runs the seal library
//!   paths of ADR 0026 over the socket (ADR 0029, wire types 180 to 183,
//!   `ccsd_core::seal_client`). `migrate` moves a software-sealed vault to the
//!   operator seal service at SEAL_SOCKET, `rotate-kek` gives the software
//!   seal a new KEK, and `erase-retired` erases the old key material after
//!   core's restore drill. After `migrate` the daemon must restart with
//!   `--seal-service`. In team mode a plain call is refused `QuorumRequired`:
//!   `seal request ... --out-dir DIR` writes the request and payload the
//!   approvers sign with `ccsd-approver`, and `--bundle FILE` runs the step
//!   the joined bundle names. Erase of the retired seal needs a bundle in team
//!   mode too. Core takes every seal call only from an `--admin` UID.
//! * `receipt-key create FILE` makes a new receipt issuer key from the OS
//!   CSPRNG and writes it to FILE, mode 0600, refusing a FILE that exists. It
//!   prints `public_key HEX130`, the uncompressed P-256 point the operator
//!   enrolls in fastenv's domain policy. FILE is the `receipt_key_file` of
//!   `ccsd --fastenv`. It opens no socket.
//! * `verifier-key create FILE` makes the audit verifier's Ed25519 seed from
//!   the OS CSPRNG and writes it to FILE as 64 hex digits, mode 0600,
//!   refusing a FILE that exists. FILE is the `--seed-file` of
//!   `ccsd-audit-verifier`. It prints `KEYID:PUBKEY` on one line: the
//!   verifier's `--key-id` is the part before the colon, and the whole line is
//!   the value of `ccsd --receipt-issuer-key`, which pins this verifier as the
//!   issuer of the receipts that let core compact its journal (ADR 0024). The
//!   key id is derived from the public key
//!   (`ccsd_core::receipt::issuer_key_id`). It opens no socket.
//!
//! The policy authoring file is a JSON document, the flow subset of the YAML
//! that ADR 0004 names. An unknown or repeated field, a repeated set member,
//! a wrong type, or a policy core would refuse is refused here before any
//! socket is opened. Core decodes and validates the canonical bytes again.
//!
//! ```json
//! {
//!   "store_id": "<the 32 hex digits ccsd printed>",
//!   "policy_epoch": 1,
//!   "roster_epoch": 1,
//!   "rules": [
//!     {
//!       "id": "melt-db",
//!       "kind": "allow",
//!       "actions": ["authorize"],
//!       "uids": [65532],
//!       "paths": ["/melt/db/postgres", "/melt/db/app_rw"],
//!       "tiers": [1],
//!       "max_local_lifetime_secs": 60,
//!       "scopes": ["connect"],
//!       "destinations": ["127.0.0.1:5432"],
//!       "delivery_modes": ["ccsd-proxy"]
//!     }
//!   ]
//! }
//! ```
//!
//! `kind` is `allow`, `constrain` or `deny`. `actions` holds `authorize` and
//! `release`. `delivery_modes` holds `file`, `ccsd-proxy`, `socket-release`,
//! `environment`, `scram-verifier` and `argon2id-hash`. A missing constraint field is unbounded. The policy
//! mode is always development: core refuses a team policy until quorum
//! exists. Monitoring sources are not in this file.
//!
//! Exit status: 0 on success, 1 when core refuses or cannot be reached, 2 for
//! a usage error or a file that does not compile.

use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use ccsd_core::bound_timing;
use ccsd_core::operator_import::{parse_import_args, parse_store_args, ImportArgs, StoreArgs};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::provider_client::CTL_CORE_TIMEOUT;
use ccsd_core::runtime::SESSION_MAX_LIFETIME_SECS;
use ccsd_core::session_keep::{Keep, KEEP_MIN_LIFETIME_SECS};
use ccsd_protocol::{read_frame, write_frame, ErrorCode, Frame, Message};
use serde::Deserialize;
use zeroize::Zeroizing;

#[path = "ccsd-ctl/secret_prompt.rs"]
mod secret_prompt;

const USAGE: &str = "usage:
  ccsd-ctl policy check FILE
  ccsd-ctl release-key create FILE
  ccsd-ctl artifacts sbom --lock Cargo.lock [--packages LIST] --out FILE
  ccsd-ctl artifacts sign --dir DIR --key KEYFILE
  ccsd-ctl verify-artifacts --dir DIR --public-key HEX64
  ccsd-ctl install plan --core-user NAME --service-user NAME --store-dir DIR --socket PATH [--ccsd PATH]
  ccsd-ctl install check --service-uid UID --store-dir DIR --socket PATH
  ccsd-ctl journal compact --store DIR
      (offline: the store must be stopped; keeps the vault, roster and policy; keeps the old journal as journal.log.old)
  ccsd-ctl --socket PATH policy apply FILE
  ccsd-ctl --socket PATH session bind --workload NAME --uid UID --path VAULT_PATH \
--destination HOST:PORT --digest sha256:HEX64 [--scope SCOPE ...] [--tier N] [--lifetime-secs SECS]
  ccsd-ctl --socket PATH session keep (the flags of session bind, and --run-as UID) -- BROKER_COMMAND [ARG ...]
      (runs the broker on the session and renews it until stopped; --uid is this UID)
  ccsd-ctl --socket PATH vault import --path VAULT_PATH --owner-uid UID --tier N --provider NAME [--replace]
      (the value is read once from standard input or a terminal prompt, never an argument)
  ccsd-ctl --socket PATH secret store --path SECRET_PATH --owner-uid UID
      (the value is read once, up to 65536 bytes: standard input to its end, or at a terminal everything
       typed up to Ctrl-D, never an argument; a second store of the same path makes a new version and core
       crypto-erases the old one)
  ccsd-ctl --socket PATH signing-key create|import --name NAME --owner-uid UID [--tier 1]
      (import reads one PKCS#8 DER P-256 private key from standard input, never an argument)
  ccsd-ctl --socket PATH signing-key public --name NAME --out FILE
  ccsd-ctl --socket PATH signing-key delete --name NAME
  ccsd-ctl --socket PATH provider leases
  ccsd-ctl --socket PATH provider revoke OPERATION_ID_HEX32
  ccsd-ctl --socket PATH rotation start PATH [--lease HEX32] --deadline-secs N --overlap-secs N
  ccsd-ctl --socket PATH rotation advance JOB_HEX32 stage|canary|activate|retire
  ccsd-ctl --socket PATH rotation abort JOB_HEX32
  ccsd-ctl --socket PATH rotation exhausted
  ccsd-ctl --socket PATH rotation clear JOB_HEX32
  ccsd-ctl --socket PATH rotation reconcile JOB_HEX32
  ccsd-ctl --socket PATH rotation show [JOB_HEX32]
  ccsd-ctl --socket PATH rotation schedules
  ccsd-ctl --socket PATH incidents request --out-dir DIR [--validity-secs N]
  ccsd-ctl --socket PATH incidents clear [--bundle FILE]
  ccsd-ctl --socket PATH team request policy|roster FILE --out-dir DIR [--validity-secs N]
  ccsd-ctl --socket PATH team pending --out-dir DIR
  ccsd-ctl --socket PATH team execute BUNDLE_FILE
  ccsd-ctl --socket PATH team roster [--out FILE]
  ccsd-ctl --socket PATH fence status
  ccsd-ctl --socket PATH fence item1|expiry-wait|activate
  ccsd-ctl --socket PATH fence infrastructure|manual|unfenced EVIDENCE_FILE
  ccsd-ctl --socket PATH audit rotate-key
  ccsd-ctl --socket PATH reconcile confirm
      (as a --responder UID, after a power loss or crash left the store ReconcileRequired)
  ccsd-ctl --socket PATH seal migrate SEAL_SOCKET|rotate-kek|erase-retired [--bundle FILE]
  ccsd-ctl seal-service SERVICE_SOCKET stage|status|promote|erase-retired [--service-uid UID] [--service-key HEX64] [--hardened]
  ccsd-ctl --socket PATH seal request migrate SEAL_SOCKET|rotate-kek|erase-retired --out-dir DIR [--validity-secs N]
  ccsd-ctl restore --backup FILE --store DIR --store-id HEX32 [--kek-dir DIR] [--checkpoint-socket SOCKET --checkpoint-key HEX64] [--checkpoint-publisher-seed-file FILE] [--checkpoint-hardened] [--development-reset] [--profile development|hardened] [--fencing-config FILE] [--seal-socket SOCKET] [--prior-seal-instance HEX32] [--development-unfenced]
  ccsd-ctl receipt-key create FILE
  ccsd-ctl verifier-key create FILE";

/// Longest workload name.
const MAX_NAME_LEN: usize = ccsd_core::broker_supervisor::MAX_WORKLOAD_NAME_LEN;

// ---- the policy authoring file ----------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    /// `"development"` (the default) or `"team"`.
    #[serde(default)]
    mode: Option<String>,
    store_id: String,
    policy_epoch: u64,
    roster_epoch: u64,
    rules: Vec<RuleFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFile {
    id: String,
    kind: KindName,
    actions: Vec<ActionName>,
    uids: Vec<u32>,
    paths: Vec<String>,
    tiers: Vec<u8>,
    #[serde(default)]
    max_local_lifetime_secs: Option<u64>,
    #[serde(default)]
    max_upstream_lifetime_secs: Option<u64>,
    #[serde(default)]
    max_rotation_overlap_secs: Option<u64>,
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    destinations: Option<Vec<String>>,
    #[serde(default)]
    delivery_modes: Option<Vec<DeliveryName>>,
    #[serde(default)]
    min_assurance: Option<u8>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum KindName {
    Allow,
    Constrain,
    Deny,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum ActionName {
    Authorize,
    Release,
    Rotate,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum DeliveryName {
    File,
    CcsdProxy,
    SocketRelease,
    Environment,
    ScramVerifier,
    #[serde(rename = "argon2id-hash")]
    Argon2idHash,
}

/// A set from a list, refusing a repeated member by name.
fn set<T: Ord, U>(
    rule: &str,
    field: &str,
    items: Vec<U>,
    f: impl Fn(U) -> T,
) -> Result<BTreeSet<T>, String> {
    let n = items.len();
    let out: BTreeSet<T> = items.into_iter().map(f).collect();
    if out.len() != n {
        return Err(format!("rule {rule:?}: {field} repeats a member"));
    }
    Ok(out)
}

fn hex16(name: &str, v: &str) -> Result<[u8; 16], String> {
    let bad = || format!("{name} must be 32 hex digits");
    if v.len() != 32 || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Compiles the authoring file to the policy core would accept, or says why not.
fn compile(text: &str) -> Result<Policy, String> {
    let file: PolicyFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let store_id = hex16("store_id", &file.store_id)?;
    let mut rules = Vec::with_capacity(file.rules.len());
    for r in file.rules {
        let id = r.id.clone();
        let opt_set =
            |field: &str, v: Option<Vec<String>>| v.map(|v| set(&id, field, v, |s| s)).transpose();
        rules.push(Rule {
            kind: match r.kind {
                KindName::Allow => RuleKind::Allow,
                KindName::Constrain => RuleKind::Constrain,
                KindName::Deny => RuleKind::Deny,
            },
            selectors: Selectors {
                actions: set(&id, "actions", r.actions, |a| match a {
                    ActionName::Authorize => Action::Authorize,
                    ActionName::Release => Action::Release,
                    ActionName::Rotate => Action::Rotate,
                })?,
                uids: set(&id, "uids", r.uids, |u| u)?,
                paths: set(&id, "paths", r.paths, |p| p)?,
                tiers: set(&id, "tiers", r.tiers, |t| t)?,
            },
            constraints: Constraints {
                max_local_lifetime_secs: r.max_local_lifetime_secs,
                max_upstream_lifetime_secs: r.max_upstream_lifetime_secs,
                max_rotation_overlap_secs: r.max_rotation_overlap_secs,
                scopes: opt_set("scopes", r.scopes)?,
                destinations: opt_set("destinations", r.destinations)?,
                delivery_modes: r
                    .delivery_modes
                    .map(|v| {
                        set(&id, "delivery_modes", v, |d| match d {
                            DeliveryName::File => DeliveryMode::File,
                            DeliveryName::CcsdProxy => DeliveryMode::CcsdProxy,
                            DeliveryName::SocketRelease => DeliveryMode::SocketRelease,
                            DeliveryName::Environment => DeliveryMode::Environment,
                            DeliveryName::ScramVerifier => DeliveryMode::ScramVerifier,
                            DeliveryName::Argon2idHash => DeliveryMode::Argon2idHash,
                        })
                    })
                    .transpose()?,
                min_assurance: r.min_assurance,
            },
            id,
        });
    }
    let policy = Policy {
        store_id,
        policy_epoch: file.policy_epoch,
        roster_epoch: file.roster_epoch,
        mode: match file.mode.as_deref() {
            None | Some("development") => Mode::Development,
            Some("team") => Mode::Team,
            Some(other) => return Err(format!("mode must be development or team, got {other:?}")),
        },
        rules,
        sources: Default::default(),
    };
    if policy.policy_epoch == 0 {
        return Err("policy_epoch must be at least 1".into());
    }
    policy.validate().map_err(|e| format!("{e:?}"))?;
    // Core decodes the canonical bytes and validates them again. Do the same
    // here, so a file core would refuse never reaches the socket.
    Policy::decode(&policy.encode()).map_err(|e| format!("{e:?}"))?;
    Ok(policy)
}

fn read_policy(file: &Path) -> Result<Policy, String> {
    let text = std::fs::read_to_string(file)
        .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
    compile(&text).map_err(|e| format!("policy file {}: {e}", file.display()))
}

// ---- the session request ----------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct BindArgs {
    workload: String,
    uid: u32,
    path: String,
    destination: String,
    digest: [u8; 32],
    scopes: Vec<String>,
    tier: u8,
    lifetime_secs: u64,
}

fn valid_name(n: &str) -> bool {
    ccsd_core::broker_supervisor::valid_workload_name(n)
}

fn digest(v: &str) -> Result<[u8; 32], String> {
    let bad = || format!("--digest must be sha256: and 64 hex digits, got {v:?}");
    let h = v.strip_prefix("sha256:").ok_or_else(bad)?;
    if h.len() != 64 || !h.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    if out == [0; 32] {
        return Err(
            "--digest is the 64-zero placeholder: build the image and name its digest".into(),
        );
    }
    Ok(out)
}

fn parse_bind(mut args: impl Iterator<Item = String>) -> Result<BindArgs, String> {
    let (mut workload, mut uid, mut path, mut destination, mut dig) =
        (None, None, None, None, None);
    let mut scopes = Vec::new();
    let mut tier = 1u8;
    let mut lifetime_secs = SESSION_MAX_LIFETIME_SECS;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--workload" => {
                let v = value()?;
                if !valid_name(&v) {
                    return Err(format!(
                        "--workload: invalid name {v:?} (1 to {MAX_NAME_LEN} of A-Z a-z 0-9 - _ .)"
                    ));
                }
                workload = Some(v);
            }
            "--uid" => {
                let v = value()?;
                let u: u32 = v.parse().map_err(|_| format!("--uid: invalid UID {v:?}"))?;
                if u == 0 {
                    return Err("--uid: a workload UID is never root (0)".into());
                }
                uid = Some(u);
            }
            "--path" => path = Some(value()?),
            "--destination" => {
                let v = value()?;
                if v.rsplit_once(':')
                    .is_none_or(|(h, p)| h.is_empty() || p.parse::<u16>().is_err())
                {
                    return Err(format!("--destination must be HOST:PORT, got {v:?}"));
                }
                destination = Some(v);
            }
            "--digest" => dig = Some(digest(&value()?)?),
            "--scope" => scopes.push(value()?),
            "--tier" => {
                let v = value()?;
                tier = v
                    .parse()
                    .map_err(|_| format!("--tier: invalid tier {v:?}"))?;
            }
            "--lifetime-secs" => {
                let v = value()?;
                lifetime_secs = match v.parse::<u64>() {
                    Ok(s) if (1..=SESSION_MAX_LIFETIME_SECS).contains(&s) => s,
                    _ => {
                        return Err(format!(
                            "--lifetime-secs must be 1 to {SESSION_MAX_LIFETIME_SECS}, got {v:?}"
                        ))
                    }
                };
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(BindArgs {
        workload: workload.ok_or("--workload is required")?,
        uid: uid.ok_or("--uid is required")?,
        path: path.ok_or("--path is required")?,
        destination: destination.ok_or("--destination is required")?,
        digest: dig.ok_or("--digest is required")?,
        scopes,
        tier,
        lifetime_secs,
    })
}

/// `session keep`'s arguments: the flags of `session bind`, `--`, and the
/// broker command.
fn parse_keep(
    mut args: impl Iterator<Item = String>,
) -> Result<(BindArgs, Option<u32>, Vec<String>), String> {
    let mut flags: Vec<String> = args.by_ref().take_while(|a| a != "--").collect();
    // `--run-as UID`: the account the broker command runs as (ADR 0035, item 14). Not a flag of `session bind`.
    let mut run_as = None;
    if let Some(at) = flags.iter().position(|a| a == "--run-as") {
        let v = flags.get(at + 1).ok_or("--run-as needs a value")?.clone();
        let u: u32 = v
            .parse()
            .map_err(|_| format!("--run-as: invalid UID {v:?}"))?;
        if u == 0 {
            return Err("--run-as: a broker never runs as root (0)".into());
        }
        flags.drain(at..=at + 1);
        run_as = Some(u);
    }
    let program: Vec<String> = args.collect();
    if program.is_empty() {
        return Err("session keep needs `-- BROKER_COMMAND [ARG ...]` after its flags".into());
    }
    if program
        .iter()
        .any(|a| a == "--session-id" || a == "--incarnation-id")
    {
        return Err("session keep adds --session-id and --incarnation-id itself".into());
    }
    let b = parse_bind(flags.into_iter())?;
    if b.lifetime_secs < KEEP_MIN_LIFETIME_SECS {
        return Err(format!(
            "session keep renews every 20 seconds, so --lifetime-secs must be {KEEP_MIN_LIFETIME_SECS} to {SESSION_MAX_LIFETIME_SECS}"
        ));
    }
    Ok((b, run_as, program))
}

/// The primary group of `uid`, from the account database. `None` when the UID has no account.
fn primary_gid(uid: u32) -> Option<u32> {
    // SAFETY: getpwuid returns null or a pointer into libc's static buffer, read at once on this one thread.
    unsafe {
        let pw = libc::getpwuid(uid);
        (!pw.is_null()).then(|| (*pw).pw_gid)
    }
}

fn session_keep(
    socket: &Path,
    b: BindArgs,
    run_as: Option<u32>,
    program: Vec<String>,
) -> Result<(), Failure> {
    // A `--uid` other than this command's own is a separate account: this command renews for it as an
    // administrator. `--run-as` starts the broker as an account of its own (ADR 0035, item 14).
    if b.uid != me() && run_as.is_none_or(|u| u == b.uid || u == me()) {
        return Err(Failure::Usage(format!(
            "session keep: --uid {} is another account, so the broker needs an account of its own: name it with --run-as. The broker runs as neither the administrator (UID {}) nor the workload",
            b.uid,
            me()
        )));
    }
    let run_as = match run_as.filter(|u| *u != me()) {
        None => None,
        Some(uid) => {
            let gid = primary_gid(uid).ok_or_else(|| {
                Failure::Usage(format!(
                    "session keep: --run-as {uid} has no account on this host, so the broker cannot run as it"
                ))
            })?;
            Some((uid, gid))
        }
    };
    let keep = Keep {
        socket: socket.to_path_buf(),
        owner_uid: b.uid,
        run_as,
        service_id: service_id(&b.workload),
        digest: b.digest,
        path: b.path,
        tier: b.tier,
        lifetime_secs: b.lifetime_secs,
        scopes: b.scopes,
        destination: b.destination,
        program: program.into_iter().map(Into::into).collect(),
    };
    match ccsd_core::session_keep::run(&keep) {
        Ok(never) => match never {},
        Err(e) => Err(Failure::Core(format!("session keep: {e}"))),
    }
}

/// The service ID of a named workload: the same name always gives the same ID.
/// The service ID the supervised broker of the same workload name waits for
/// (`ccsd --pg-workload`).
fn service_id(workload: &str) -> [u8; 16] {
    ccsd_core::broker_supervisor::workload_service_id(workload)
}

fn random16() -> Result<[u8; 16], Failure> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| Failure::Core(format!("no CSPRNG: {e}")))?;
    Ok(b)
}

// ---- talking to core --------------------------------------------------------

enum Failure {
    Usage(String),
    Core(String),
}

/// This process's real UID, which core reads from the socket.
fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// `UID n (name)`, or `UID n` when the account has no name.
fn caller() -> String {
    let uid = me();
    let mut buf = vec![0u8; 4096];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call, and `buf` outlives the
    // read of `pw_name` below.
    let rc =
        unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr().cast(), buf.len(), &mut out) };
    if rc == 0 && !out.is_null() && !pwd.pw_name.is_null() {
        // SAFETY: getpwuid_r succeeded, so `pw_name` is a NUL-terminated
        // string inside `buf`.
        let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) };
        return format!("UID {uid} ({})", name.to_string_lossy());
    }
    format!("UID {uid}")
}

/// Sends one request on a new connection and returns core's reply.
fn call(socket: &Path, message: Message) -> Result<Message, Failure> {
    let unreachable = |e: std::io::Error| {
        Failure::Core(format!(
            "cannot reach the ccsd at {}: {e}",
            socket.display()
        ))
    };
    let (op, started) = (message.message_type(), Instant::now());
    let mut stream = UnixStream::connect(socket).map_err(unreachable)?;
    stream
        .set_read_timeout(Some(CTL_CORE_TIMEOUT))
        .map_err(unreachable)?;
    stream
        .set_write_timeout(Some(CTL_CORE_TIMEOUT))
        .map_err(unreachable)?;
    let request_id = random16()?;
    write_frame(
        &mut stream,
        &Frame {
            request_id,
            message,
        },
    )
    .map_err(unreachable)?;
    let reply = read_frame(&mut stream);
    bound_timing::record("core-client", op, started, reply.is_ok());
    let frame = reply.map_err(|e| {
        Failure::Core(format!(
            "the ccsd at {} sent no reply: {e:?}",
            socket.display()
        ))
    })?;
    // A connection refused before core read the request (a peer that is not
    // an --allow-uid) carries an error frame with no request ID of ours.
    if frame.request_id != request_id && !matches!(frame.message, Message::Error(_)) {
        return Err(Failure::Core(format!(
            "the ccsd at {} answered another request",
            socket.display()
        )));
    }
    Ok(frame.message)
}

/// Turns a refusal into the sentence the operator reads.
fn refused(socket: &Path, reply: Message) -> Failure {
    let at = socket.display();
    let who = caller();
    Failure::Core(match reply {
        Message::Error(ErrorCode::Unauthorized) => format!(
            "refused: {who} is not an --allow-uid of the ccsd at {at}; \
             only an --allow-uid that is also an --admin may do this"
        ),
        Message::Error(ErrorCode::Unavailable) => {
            format!("refused: the ccsd at {at} has no store; start it with --store")
        }
        Message::Error(code) => format!("refused by the ccsd at {at}: {code:?}"),
        Message::RuntimeRefused { reason, .. } if reason == "Unauthorized" => format!(
            "refused: {who} is not an administrator of the ccsd at {at}; \
             start it with --admin {}",
            me()
        ),
        Message::RuntimeRefused { reason, .. } => {
            format!("refused by the ccsd at {at}: {reason}")
        }
        other => format!(
            "the ccsd at {at} sent an unexpected reply, message type {}",
            other.message_type()
        ),
    })
}

fn policy_apply(socket: &Path, file: &Path) -> Result<(), Failure> {
    let policy = read_policy(file).map_err(Failure::Usage)?;
    if policy.mode == Mode::Team {
        return Err(Failure::Usage(
            "policy apply takes a development policy: a \"team\" policy goes through \
             `team request policy` and a quorum bundle"
                .into(),
        ));
    }
    let reply = call(
        socket,
        Message::PolicyApply {
            policy: policy.encode(),
        },
    )?;
    match reply {
        Message::PolicyApplied { policy_epoch } => {
            println!(
                "applied policy epoch {policy_epoch}, sha256 {}",
                hex(&policy.hash())
            );
            Ok(())
        }
        other => Err(refused(socket, other)),
    }
}

fn session_bind(socket: &Path, b: BindArgs) -> Result<(), Failure> {
    let incarnation_id = random16()?;
    let nonce = random16()?;
    let reply = call(
        socket,
        Message::OperatorSessionBind {
            owner_uid: b.uid,
            service_id: service_id(&b.workload),
            incarnation_id,
            nonce,
            digest: b.digest,
            path: b.path.clone(),
            tier: b.tier,
            local_lifetime_secs: b.lifetime_secs,
            scopes: b.scopes,
            destination: b.destination,
        },
    )?;
    match reply {
        Message::SessionPrepared { session_id } => {
            eprintln!(
                "ccsd-ctl: bound a {}-second session for workload {} (UID {}) on {}",
                b.lifetime_secs, b.workload, b.uid, b.path
            );
            println!(
                "--session-id {} --incarnation-id {}",
                hex(&session_id),
                hex(&incarnation_id)
            );
            Ok(())
        }
        other => Err(refused(socket, other)),
    }
}

/// Reads the value once: from a prompt with echo off when standard input is
/// a terminal, otherwise standard input to its end. Never shown.
fn read_value(path: &str) -> Result<Zeroizing<Vec<u8>>, Failure> {
    use ccsd_core::operator_import::{one_line, read_once, MAX_SECRET_LEN};
    // SAFETY: isatty has no preconditions.
    if unsafe { libc::isatty(0) } != 1 {
        return read_once(&mut std::io::stdin().lock()).map_err(Failure::Usage);
    }
    // SAFETY: a zeroed termios is a valid out-parameter for tcgetattr.
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: fd 0 is a terminal and `saved` is valid for writing.
    if unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
        return Err(Failure::Core(
            "cannot read the terminal settings of standard input".into(),
        ));
    }
    let mut quiet = saved;
    quiet.c_lflag &= !libc::ECHO;
    // SAFETY: fd 0 is a terminal and `quiet` is a valid termios.
    if unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &quiet) } != 0 {
        return Err(Failure::Core(
            "cannot turn off echo on the terminal; nothing was read".into(),
        ));
    }
    eprint!("ccsd-ctl: value for {path} (not echoed): ");
    let _ = std::io::stderr().flush();
    // One line, byte by byte, into a buffer that never grows.
    let mut raw = Zeroizing::new(Vec::with_capacity(MAX_SECRET_LEN + 4));
    let mut byte = [0u8; 1];
    let read = loop {
        // SAFETY: `byte` is valid for one byte.
        let n = unsafe { libc::read(0, byte.as_mut_ptr().cast(), 1) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break Err("cannot read the terminal".to_string());
        }
        if n == 0 || byte[0] == b'\n' {
            break Ok(());
        }
        if raw.len() > MAX_SECRET_LEN {
            break Err(format!(
                "the value is longer than {MAX_SECRET_LEN} bytes (not shown)"
            ));
        }
        raw.push(byte[0]);
    };
    zeroize::Zeroize::zeroize(&mut byte);
    // SAFETY: restores the settings read above on the same terminal.
    unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
    eprintln!();
    read.map_err(Failure::Usage)?;
    one_line(raw).map_err(Failure::Usage)
}

fn vault_import(socket: &Path, a: ImportArgs) -> Result<(), Failure> {
    use ccsd_core::operator_import::{import, ImportFailure};
    let value = read_value(&a.path)?;
    match import(socket, &a, value, CTL_CORE_TIMEOUT) {
        Ok(done) => {
            if done.created_vault {
                eprintln!(
                    "ccsd-ctl: created the vault of the ccsd at {}",
                    socket.display()
                );
            }
            println!(
                "imported {} version {} for UID {}, tier {}, provider {}",
                a.path, done.version, a.owner_uid, a.tier, a.provider
            );
            Ok(())
        }
        Err(ImportFailure::Unreachable(e)) => Err(Failure::Core(e)),
        Err(ImportFailure::Refused(reply)) => match *reply {
            Message::RuntimeRefused { reason, .. } if reason == "Vault(AlreadyImported)" => {
                Err(Failure::Core(format!(
                    "refused: {} already holds an active version in the ccsd at {}; \
                     nothing changed. Name --replace to replace it",
                    a.path,
                    socket.display()
                )))
            }
            other => Err(refused(socket, other)),
        },
    }
}

/// Reads the value of `secret store` once, to its end of input: standard input
/// from a pipe, or what is typed up to Ctrl-D at a terminal. Never shown.
fn read_secret(path: &str) -> Result<Zeroizing<Vec<u8>>, Failure> {
    use ccsd_core::operator_import::{read_all, MAX_STATIC_SECRET_LEN};
    // SAFETY: isatty has no preconditions.
    if unsafe { libc::isatty(0) } == 1 {
        return secret_prompt::read(path);
    }
    // File descriptor 0 itself: std's buffered standard input would keep a
    // copy of the value that nothing zeroizes.
    let fd = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| Failure::Core(format!("cannot read standard input: {e}")))?;
    let mut input = std::fs::File::from(fd);
    read_all(&mut input, MAX_STATIC_SECRET_LEN).map_err(Failure::Usage)
}

fn secret_store(socket: &Path, a: StoreArgs) -> Result<(), Failure> {
    use ccsd_core::operator_import::{store, ImportFailure};
    let value = read_secret(&a.path)?;
    match store(socket, &a, value, CTL_CORE_TIMEOUT) {
        Ok(done) => {
            if done.created_vault {
                eprintln!(
                    "ccsd-ctl: created the vault of the ccsd at {}",
                    socket.display()
                );
            }
            println!(
                "stored {} version {} for UID {}",
                a.path, done.version, a.owner_uid
            );
            Ok(())
        }
        Err(ImportFailure::Unreachable(e)) => Err(Failure::Core(e)),
        Err(ImportFailure::Refused(reply)) => Err(store_refused(socket, *reply)),
    }
}

/// The refusal of a store, and whether anything changed.
fn store_refused(socket: &Path, reply: Message) -> Failure {
    let after = match &reply {
        // Core can answer these two after it journaled the new version.
        Message::RuntimeRefused { reason, .. }
            if reason == "Unavailable" || reason == "JournalFault" =>
        {
            "the new version may or may not be stored"
        }
        Message::RuntimeRefused { .. } | Message::Error(_) => "nothing changed",
        _ => "the new version may or may not be stored",
    };
    match refused(socket, reply) {
        Failure::Core(m) | Failure::Usage(m) => Failure::Core(format!("{m}; {after}")),
    }
}

/// Writes a new receipt issuer key to `file`, which must not exist, with
/// mode 0600, and returns its public key.
fn receipt_key_create(file: &Path) -> Result<[u8; 65], Failure> {
    use std::os::unix::fs::OpenOptionsExt;
    let signer = ccsd_core::binding::ReceiptSigner::generate()
        .map_err(|_| Failure::Core("no CSPRNG for a receipt key".into()))?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)
        .map_err(|e| Failure::Usage(format!("receipt-key create {}: {e}", file.display())))?;
    f.write_all(signer.to_key_text().as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| Failure::Core(format!("receipt-key create {}: {e}", file.display())))?;
    Ok(signer.public_key())
}

/// Writes a new audit verifier seed to `file`, which must not exist, with mode
/// 0600, as the 64 hex digits `ccsd-audit-verifier --seed-file` reads. Returns
/// the key id and the public key.
fn verifier_key_create(file: &Path) -> Result<([u8; 16], [u8; 32]), Failure> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut seed = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut seed[..])
        .map_err(|e| Failure::Core(format!("no CSPRNG for a verifier key: {e}")))?;
    let issuer = ccsd_core::receipt::ReceiptIssuer::from_seed(&seed, [0; 16])
        .map_err(|_| Failure::Core("the new verifier seed makes no key".into()))?;
    let public = issuer.public_key();
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)
        .map_err(|e| Failure::Usage(format!("verifier-key create {}: {e}", file.display())))?;
    let text = zeroize::Zeroizing::new(format!("{}\n", hex(&seed[..])));
    f.write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| Failure::Core(format!("verifier-key create {}: {e}", file.display())))?;
    Ok((ccsd_core::receipt::issuer_key_id(&public), public))
}

/// One `rotation` command. Core reads the caller from the socket.
fn rotation(
    socket: &Path,
    verb: &str,
    mut it: std::iter::Peekable<std::vec::IntoIter<String>>,
) -> Result<(), Failure> {
    use ccsd_core::rotation_client::{display_job, step_code};
    let client = ccsd_core::provider_client::ProviderClient::operator(socket);
    let core = |what: &str, e: ccsd_core::provider_client::WireError| {
        Failure::Core(match e {
            ccsd_core::provider_client::WireError::Refused(reason) => {
                format!("rotation {what}: refused: {reason}; nothing changed")
            }
            other => format!("rotation {what}: {other:?}"),
        })
    };
    let usage = Failure::Usage;
    let no_more = |it: &mut std::iter::Peekable<std::vec::IntoIter<String>>| match it.next() {
        Some(extra) => Err(usage(format!("unexpected argument {extra:?}"))),
        None => Ok(()),
    };
    let job_arg = |it: &mut std::iter::Peekable<std::vec::IntoIter<String>>| {
        let v = it
            .next()
            .ok_or_else(|| usage("a JOB_HEX32 is required".into()))?;
        hex16("job id", &v).map_err(usage)
    };
    match verb {
        "start" => {
            let path = it
                .next()
                .ok_or_else(|| usage("a secret PATH is required".into()))?;
            let (mut lease, mut deadline, mut overlap) = (None, None, None);
            while let Some(flag) = it.next() {
                let mut value = || {
                    it.next()
                        .ok_or_else(|| usage(format!("{flag} needs a value")))
                };
                match flag.as_str() {
                    "--lease" => lease = Some(hex16("--lease", &value()?).map_err(usage)?),
                    "--deadline-secs" => {
                        let v = value()?;
                        deadline = Some(v.parse::<u64>().map_err(|_| {
                            usage(format!("--deadline-secs must be a number, got {v:?}"))
                        })?);
                    }
                    "--overlap-secs" => {
                        let v = value()?;
                        overlap = Some(v.parse::<u64>().map_err(|_| {
                            usage(format!("--overlap-secs must be a number, got {v:?}"))
                        })?);
                    }
                    other => return Err(usage(format!("unexpected argument {other:?}"))),
                }
            }
            let deadline = deadline.ok_or_else(|| usage("--deadline-secs is required".into()))?;
            let overlap = overlap.ok_or_else(|| usage("--overlap-secs is required".into()))?;
            let job = client
                .rotation_start(&path, lease, deadline, overlap)
                .map_err(|e| core("start", e))?;
            println!("{}", display_job(&job));
        }
        "advance" => {
            let id = job_arg(&mut it)?;
            let word = it.next().ok_or_else(|| {
                usage("a step is required: stage, canary, activate or retire".into())
            })?;
            let step = step_code(&word).ok_or_else(|| usage(format!("unknown step {word:?}")))?;
            no_more(&mut it)?;
            let job = client
                .rotation_advance(id, step)
                .map_err(|e| core("advance", e))?;
            println!("{}", display_job(&job));
        }
        "abort" => {
            let id = job_arg(&mut it)?;
            no_more(&mut it)?;
            let job = client.rotation_abort(id).map_err(|e| core("abort", e))?;
            println!("{}", display_job(&job));
        }
        // An operator clears a job whose retire attempts ran out. It is the
        // abort call: core moves `retire_exhausted` to `retire_cleared`.
        "clear" => {
            let id = job_arg(&mut it)?;
            no_more(&mut it)?;
            let job = client.rotation_abort(id).map_err(|e| core("clear", e))?;
            println!("{}", display_job(&job));
        }
        "exhausted" => {
            no_more(&mut it)?;
            let jobs = client
                .rotation_jobs(None)
                .map_err(|e| core("exhausted", e))?;
            let stuck: Vec<_> = jobs
                .iter()
                .filter(|j| ccsd_core::rotation_client::state_name(j.state) == "retire_exhausted")
                .collect();
            if stuck.is_empty() {
                println!("no job has an exhausted retire");
            }
            for (i, j) in stuck.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                println!("{}", display_job(j));
            }
        }
        "reconcile" => {
            let id = job_arg(&mut it)?;
            no_more(&mut it)?;
            let job = client
                .rotation_reconcile(id)
                .map_err(|e| core("reconcile", e))?;
            println!("{}", display_job(&job));
        }
        "show" => {
            let id = match it.next() {
                Some(v) => Some(hex16("job id", &v).map_err(usage)?),
                None => None,
            };
            no_more(&mut it)?;
            let jobs = client.rotation_jobs(id).map_err(|e| core("show", e))?;
            for (i, j) in jobs.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                println!("{}", display_job(j));
            }
        }
        "schedules" => {
            no_more(&mut it)?;
            let all = client
                .rotation_schedules()
                .map_err(|e| core("schedules", e))?;
            if all.is_empty() {
                println!("no schedule is configured");
            }
            for (i, r) in all.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                println!("{}", ccsd_core::rotation_client::display_schedule(r));
            }
        }
        other => return Err(usage(format!("unknown rotation command {other:?}"))),
    }
    Ok(())
}

/// One `team` command. Core reads the caller from the socket, and the
/// message has no requester field.
/// `fence status` and the steps that change the fence (ADR 0027).
fn fence(
    socket: &Path,
    verb: &str,
    mut it: std::iter::Peekable<std::vec::IntoIter<String>>,
) -> Result<(), Failure> {
    use ccsd_core::fence_client::{display_status, submit_kind, takes_evidence};
    let client = ccsd_core::provider_client::ProviderClient::operator(socket);
    if verb == "status" {
        if let Some(extra) = it.next() {
            return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
        }
        let s = client
            .fence_status()
            .map_err(|e| Failure::Core(ccsd_core::team_client::wire_text("fence status", e)))?;
        println!("{}", display_status(&s));
        return Ok(());
    }
    let kind = submit_kind(verb)
        .ok_or_else(|| Failure::Usage(format!("unknown fence command {verb:?}")))?;
    let evidence = if takes_evidence(kind) {
        let file = it
            .next()
            .ok_or_else(|| Failure::Usage("an EVIDENCE_FILE is required".into()))?;
        let bytes =
            std::fs::read(&file).map_err(|e| Failure::Usage(format!("cannot read {file}: {e}")))?;
        if bytes.len() > ccsd_protocol::fence_wire::MAX_FENCE_EVIDENCE {
            return Err(Failure::Usage(format!("{file} is too large")));
        }
        bytes
    } else {
        Vec::new()
    };
    if let Some(extra) = it.next() {
        return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
    }
    match client.fence_submit(kind, evidence) {
        Ok(s) => {
            println!("{}", display_status(&s));
            Ok(())
        }
        Err(e) => {
            // A refusal shows the fence too, so the missing parts are in view.
            let mut text = ccsd_core::team_client::wire_text(&format!("fence {verb}"), e);
            if let Ok(s) = client.fence_status() {
                text.push('\n');
                text.push_str(&display_status(&s));
            }
            Err(Failure::Core(text))
        }
    }
}

fn team(
    socket: &Path,
    verb: &str,
    mut it: std::iter::Peekable<std::vec::IntoIter<String>>,
) -> Result<(), Failure> {
    use ccsd_core::team_client::{
        display_outcome, display_roster, wire_text, write_new, write_request_files,
    };
    use ccsd_protocol::team_wire::TeamRequestWire;
    let client = ccsd_core::provider_client::ProviderClient::operator(socket);
    let usage = Failure::Usage;
    let core = |what: &str, e| Failure::Core(wire_text(what, e));
    // `--flag value` pairs after the positional arguments.
    let flags = |it: &mut std::iter::Peekable<std::vec::IntoIter<String>>,
                 known: &[&str]|
     -> Result<Vec<(String, String)>, Failure> {
        let mut out: Vec<(String, String)> = Vec::new();
        while let Some(flag) = it.next() {
            if !known.contains(&flag.as_str()) || out.iter().any(|(f, _)| *f == flag) {
                return Err(usage(format!("unexpected argument {flag:?}")));
            }
            let v = it
                .next()
                .ok_or_else(|| usage(format!("{flag} needs a value")))?;
            out.push((flag, v));
        }
        Ok(out)
    };
    let get = |f: &[(String, String)], name: &str| {
        f.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    };
    match verb {
        "request" => {
            let kind = it
                .next()
                .ok_or_else(|| usage("policy or roster is required".into()))?;
            let file = it
                .next()
                .ok_or_else(|| usage("a FILE is required".into()))?;
            let f = flags(&mut it, &["--out-dir", "--validity-secs"])?;
            let dir = get(&f, "--out-dir").ok_or_else(|| usage("--out-dir is required".into()))?;
            let validity_secs = match get(&f, "--validity-secs") {
                Some(v) => v
                    .parse::<u64>()
                    .map_err(|_| usage(format!("--validity-secs must be a number, got {v:?}")))?,
                None => 300,
            };
            let (action, payload) = match kind.as_str() {
                "policy" => {
                    let p = read_policy(Path::new(&file)).map_err(usage)?;
                    if p.mode != Mode::Team {
                        return Err(usage("a team policy file needs \"mode\": \"team\"".into()));
                    }
                    (ccsd_core::approval::ApprovalAction::PolicyApply, p.encode())
                }
                "roster" => {
                    let bytes = std::fs::read(&file)
                        .map_err(|e| usage(format!("cannot read {file}: {e}")))?;
                    ccsd_core::approval::Roster::decode(&bytes)
                        .map_err(|e| usage(format!("{file} is not a canonical roster: {e:?}")))?;
                    (ccsd_core::approval::ApprovalAction::RosterChange, bytes)
                }
                other => return Err(usage(format!("unknown request kind {other:?}"))),
            };
            let request = client
                .team_request(TeamRequestWire {
                    action: action as u8,
                    target: String::new(),
                    payload: payload.clone(),
                    recipient_key_hash: None,
                    validity_secs,
                })
                .map_err(|e| core("team request", e))?;
            for line in
                write_request_files(Path::new(&dir), &request, &payload).map_err(Failure::Core)?
            {
                println!("{line}");
            }
        }
        "pending" => {
            let f = flags(&mut it, &["--out-dir"])?;
            let dir = get(&f, "--out-dir").ok_or_else(|| usage("--out-dir is required".into()))?;
            let items = client.team_pending().map_err(|e| core("team pending", e))?;
            for (i, p) in items.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                for line in write_request_files(Path::new(&dir), &p.request, &p.payload)
                    .map_err(Failure::Core)?
                {
                    println!("{line}");
                }
            }
            println!("pending {}", items.len());
        }
        "execute" => {
            let file = it
                .next()
                .ok_or_else(|| usage("a BUNDLE_FILE is required".into()))?;
            if let Some(extra) = it.next() {
                return Err(usage(format!("unexpected argument {extra:?}")));
            }
            let bundle =
                std::fs::read(&file).map_err(|e| usage(format!("cannot read {file}: {e}")))?;
            let o = client
                .team_execute(bundle)
                .map_err(|e| core("team execute", e))?;
            print!("{}", display_outcome(&o));
        }
        "roster" => {
            let f = flags(&mut it, &["--out"])?;
            match client.team_roster().map_err(|e| core("team roster", e))? {
                None => println!("no roster is enrolled"),
                Some(bytes) => {
                    let r = ccsd_core::approval::Roster::decode(&bytes).map_err(|e| {
                        Failure::Core(format!("team roster: core sent a bad roster: {e:?}"))
                    })?;
                    print!("{}", display_roster(&r));
                    if let Some(out) = get(&f, "--out") {
                        write_new(Path::new(&out), &bytes).map_err(Failure::Core)?;
                    }
                }
            }
        }
        other => return Err(usage(format!("unknown team command {other:?}"))),
    }
    Ok(())
}

/// `incidents request` and `incidents clear [--bundle FILE]` (ADR 0010).
fn incidents(socket: &Path, verb: &str, args: Vec<String>) -> Result<(), Failure> {
    let usage = |m: &str| Failure::Usage(m.to_string());
    let mut flags = std::collections::BTreeMap::new();
    let mut it = args.into_iter();
    while let Some(flag) = it.next() {
        let known = match verb {
            "request" => flag == "--out-dir" || flag == "--validity-secs",
            "clear" => flag == "--bundle",
            _ => return Err(usage("incidents takes request or clear")),
        };
        if !known {
            return Err(Failure::Usage(format!("unexpected argument {flag:?}")));
        }
        let v = it
            .next()
            .ok_or_else(|| Failure::Usage(format!("{flag} needs a value")))?;
        if flags.insert(flag.clone(), v).is_some() {
            return Err(Failure::Usage(format!("{flag} is given twice")));
        }
    }
    match verb {
        "request" => {
            let dir = flags
                .get("--out-dir")
                .ok_or_else(|| usage("--out-dir is required"))?;
            let validity_secs = match flags.get("--validity-secs") {
                Some(v) => v
                    .parse::<u64>()
                    .map_err(|_| usage("--validity-secs must be a number"))?,
                None => 300,
            };
            match call(socket, Message::IncidentClearRequest { validity_secs })? {
                Message::IncidentClearReply { request, payload } => {
                    for line in ccsd_core::team_client::write_request_files(
                        Path::new(dir),
                        &request,
                        &payload,
                    )
                    .map_err(Failure::Core)?
                    {
                        println!("{line}");
                    }
                    Ok(())
                }
                other => Err(refused(socket, other)),
            }
        }
        "clear" => {
            let bundle = match flags.get("--bundle") {
                Some(file) => {
                    let b = std::fs::read(file)
                        .map_err(|e| Failure::Usage(format!("cannot read {file}: {e}")))?;
                    if b.is_empty() || b.len() > ccsd_protocol::seal_wire::MAX_SEAL_BLOB {
                        return Err(Failure::Usage(format!("{file} is not a bundle")));
                    }
                    b
                }
                None => Vec::new(),
            };
            match call(socket, Message::IncidentBlocksClear { bundle })? {
                Message::IncidentBlocksCleared { leases, sources } => {
                    println!("cleared {}", leases.len() + sources.len());
                    for l in &leases {
                        println!("lease {}", hex(l));
                    }
                    for s in &sources {
                        println!("source {s}");
                    }
                    Ok(())
                }
                other => Err(refused(socket, other)),
            }
        }
        _ => Err(usage("incidents takes request or clear")),
    }
}

/// `reconcile confirm` (ADR 0010, wire type 48).
fn reconcile_confirm(socket: &Path) -> Result<(), Failure> {
    let reply = call(socket, Message::ConfirmReconcile)?;
    let at = socket.display();
    let who = caller();
    Err(Failure::Core(match reply {
        Message::ControlOk => {
            println!("reconcile confirmed. No session was revived and no denial was lifted.");
            return Ok(());
        }
        Message::Error(ErrorCode::Unauthorized) => format!(
            "refused: {who} is not an --allow-uid of the ccsd at {at}; \
             only an --allow-uid that is also a --responder may confirm a reconcile"
        ),
        Message::RuntimeRefused { reason, .. } if reason == "Unauthorized" => format!(
            "refused: {who} is not a responder of the ccsd at {at}; \
             start it with --responder {}",
            me()
        ),
        Message::RuntimeRefused { reason, .. } if reason == "State(Normal)" => format!(
            "refused by the ccsd at {at}: State(Normal): no reconcile is pending, \
             so nothing was confirmed"
        ),
        other => return Err(refused(socket, other)),
    }))
}

/// The release commands. They open no socket and read no daemon state.
fn artifacts_command(args: Vec<String>) -> Result<(), Failure> {
    use ccsd_core::artifacts as art;
    let u = |m: &str| Failure::Usage(m.to_string());
    let c = |e: String| Failure::Core(e);
    let mut flags = std::collections::BTreeMap::new();
    let mut words = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a.starts_with("--") {
            let v = it
                .next()
                .ok_or_else(|| Failure::Usage(format!("{a} needs a value")))?;
            flags.insert(a, v);
        } else {
            words.push(a);
        }
    }
    let flag = |k: &str| {
        flags
            .get(k)
            .cloned()
            .ok_or_else(|| Failure::Usage(format!("{k} is required")))
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["release-key", "create", file] => {
            use std::os::unix::fs::OpenOptionsExt;
            let (text, public) = art::generate_key().map_err(c)?;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(file)
                .map_err(|e| Failure::Usage(format!("release-key create {file}: {e}")))?;
            f.write_all(text.as_bytes())
                .and_then(|()| f.sync_all())
                .map_err(|e| Failure::Core(format!("release-key create {file}: {e}")))?;
            println!("public_key {}", hex(&public));
            Ok(())
        }
        ["artifacts", "sbom"] => {
            let lock = std::fs::read_to_string(flag("--lock")?).map_err(|e| c(e.to_string()))?;
            let only = match flags.get("--packages") {
                Some(f) => Some(std::fs::read_to_string(f).map_err(|e| c(e.to_string()))?),
                None => None,
            };
            let out = art::sbom(&lock, only.as_deref()).map_err(c)?;
            std::fs::write(flag("--out")?, out).map_err(|e| c(e.to_string()))
        }
        ["artifacts", "sign"] => {
            let key = art::read_secret_file(Path::new(&flag("--key")?)).map_err(c)?;
            let n = art::sign(Path::new(&flag("--dir")?), &key).map_err(c)?;
            println!("signed {n} files");
            Ok(())
        }
        ["verify-artifacts"] => {
            let n = art::verify(Path::new(&flag("--dir")?), &flag("--public-key")?)
                .map_err(|e| Failure::Core(format!("verify-artifacts: refused: {e}")))?;
            println!("verified {n} files");
            Ok(())
        }
        _ => Err(u("unknown release command")),
    }
}

/// `journal compact --store DIR` (ADR 0024, "Journal compaction and sizing"):
/// the operator's way back from a full journal. Offline: the store must be
/// stopped. The vault, roster, policy and first-admin hash stay.
fn journal_command(args: Vec<String>) -> Result<(), Failure> {
    let usage = || Failure::Usage("journal compact --store DIR".into());
    let [verb, flag, dir] = <[String; 3]>::try_from(args).map_err(|_| usage())?;
    if verb != "compact" || flag != "--store" {
        return Err(usage());
    }
    let r = ccsd_core::runtime::compact_store(Path::new(&dir)).map_err(Failure::Core)?;
    println!(
        "journal compacted from {} to {} bytes. The old journal is {}: ship its audit records to the \
         sink, then remove it",
        r.old_bytes,
        r.new_bytes,
        r.old_journal.display()
    );
    Ok(())
}

fn run(args: Vec<String>) -> Result<(), Failure> {
    let mut it = args.into_iter().peekable();
    let mut socket: Option<PathBuf> = None;
    if it.peek().map(String::as_str) == Some("--socket") {
        it.next();
        let v = it
            .next()
            .ok_or_else(|| Failure::Usage("--socket needs a value".into()))?;
        socket = Some(PathBuf::from(v));
    }
    let need_socket =
        |s: Option<PathBuf>| s.ok_or_else(|| Failure::Usage("--socket is required".into()));
    let one_file = |mut it: std::iter::Peekable<std::vec::IntoIter<String>>| {
        let f = it
            .next()
            .ok_or_else(|| Failure::Usage("a policy FILE is required".into()))?;
        if let Some(extra) = it.next() {
            return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
        }
        Ok(PathBuf::from(f))
    };
    if it.peek().map(String::as_str) == Some("install") {
        it.next();
        return ccsd_core::install_cli::run(&it.collect::<Vec<_>>()).map_err(|e| match e {
            ccsd_core::install_cli::Failure::Usage(m) => Failure::Usage(m),
            ccsd_core::install_cli::Failure::Controls(m) => Failure::Core(m),
        });
    }
    if it.peek().map(String::as_str) == Some("restore") {
        it.next();
        return match ccsd_core::restore_cli::run(&it.collect::<Vec<_>>()) {
            Ok(text) => {
                print!("{text}");
                Ok(())
            }
            Err(ccsd_core::restore_cli::Failure::Usage(m)) => Err(Failure::Usage(m)),
            Err(ccsd_core::restore_cli::Failure::Refused(m)) => Err(Failure::Core(m)),
        };
    }
    if it.peek().map(String::as_str) == Some("journal") {
        it.next();
        return journal_command(it.collect());
    }
    if matches!(
        it.peek().map(String::as_str),
        Some("verify-artifacts" | "release-key" | "artifacts")
    ) {
        return artifacts_command(it.collect());
    }
    let (group, verb) = (it.next(), it.next());
    match (group.as_deref(), verb.as_deref()) {
        (Some("policy"), Some("check")) => {
            let file = one_file(it)?;
            let policy = read_policy(&file).map_err(Failure::Usage)?;
            println!(
                "policy epoch {} compiles, sha256 {}",
                policy.policy_epoch,
                hex(&policy.hash())
            );
            Ok(())
        }
        (Some("policy"), Some("apply")) => {
            let socket = need_socket(socket)?;
            let file = one_file(it)?;
            policy_apply(&socket, &file)
        }
        (Some("receipt-key"), Some("create")) => {
            let f = it
                .next()
                .ok_or_else(|| Failure::Usage("a key FILE is required".into()))?;
            if let Some(extra) = it.next() {
                return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
            }
            let public = receipt_key_create(Path::new(&f))?;
            println!("public_key {}", hex(&public));
            Ok(())
        }
        (Some("verifier-key"), Some("create")) => {
            let f = it
                .next()
                .ok_or_else(|| Failure::Usage("a seed FILE is required".into()))?;
            if let Some(extra) = it.next() {
                return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
            }
            let (id, public) = verifier_key_create(Path::new(&f))?;
            println!("{}:{}", hex(&id), hex(&public));
            Ok(())
        }
        (Some("vault"), Some("import")) => {
            let socket = need_socket(socket)?;
            let a = parse_import_args(it).map_err(Failure::Usage)?;
            vault_import(&socket, a)
        }
        (Some("secret"), Some("store")) => {
            let socket = need_socket(socket)?;
            let a = parse_store_args(it).map_err(Failure::Usage)?;
            secret_store(&socket, a)
        }
        (Some("signing-key"), Some(verb)) => {
            use ccsd_core::signing_key_client::{command, CommandError};
            let socket = need_socket(socket)?;
            // SAFETY: isatty has no preconditions.
            let terminal = unsafe { libc::isatty(0) } == 1;
            let mut stdin = std::io::stdin().lock();
            match command(&socket, verb, it, &mut stdin, terminal, CTL_CORE_TIMEOUT) {
                Ok(text) => {
                    print!("{text}");
                    Ok(())
                }
                Err(CommandError::Usage(e)) => Err(Failure::Usage(e)),
                Err(CommandError::Core(e)) => Err(Failure::Core(e)),
            }
        }
        (Some("provider"), Some("leases")) => {
            let socket = need_socket(socket)?;
            if let Some(extra) = it.next() {
                return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
            }
            let client = ccsd_core::provider_client::ProviderClient::operator(&socket);
            let leases = client
                .leases()
                .map_err(|e| Failure::Core(format!("provider leases: {e:?}")))?;
            for l in &leases {
                println!("{}", ccsd_core::provider_client::display_lease(l));
            }
            Ok(())
        }
        (Some("provider"), Some("revoke")) => {
            let socket = need_socket(socket)?;
            let id = it
                .next()
                .ok_or_else(|| Failure::Usage("an OPERATION_ID is required".into()))?;
            if let Some(extra) = it.next() {
                return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
            }
            let op = hex16("operation id", &id).map_err(Failure::Usage)?;
            ccsd_core::provider_client::ProviderClient::operator(&socket)
                .request_revoke(op)
                .map_err(|e| Failure::Core(format!("provider revoke: {e:?}")))?;
            println!("revocation ordered");
            Ok(())
        }
        (Some("rotation"), Some(verb)) => {
            let socket = need_socket(socket)?;
            rotation(&socket, verb, it)
        }
        (Some("incidents"), Some(verb)) => {
            let socket = need_socket(socket)?;
            incidents(&socket, verb, it.collect())
        }
        (Some("fence"), Some(verb)) => {
            let socket = need_socket(socket)?;
            fence(&socket, verb, it)
        }
        (Some("audit"), Some("rotate-key")) => {
            let socket = need_socket(socket)?;
            if let Some(extra) = it.next() {
                return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
            }
            let reply = ccsd_core::provider_client::ProviderClient::operator(&socket)
                .call(ccsd_protocol::Message::AuditKeyRotate)
                .map_err(|e| Failure::Core(format!("audit rotate-key: {e:?}")))?;
            let ccsd_protocol::Message::AuditEpochs { epochs } = reply else {
                return Err(Failure::Core("audit rotate-key: unexpected reply".into()));
            };
            for e in &epochs {
                println!(
                    "epoch {} records {} key {}",
                    e.epoch,
                    e.records,
                    hex(&e.audit_key)
                );
            }
            Ok(())
        }
        (Some("reconcile"), Some("confirm")) => {
            let socket = need_socket(socket)?;
            if let Some(extra) = it.next() {
                return Err(Failure::Usage(format!("unexpected argument {extra:?}")));
            }
            reconcile_confirm(&socket)
        }
        (Some("seal"), Some(verb)) => {
            let socket = need_socket(socket)?;
            let args = std::iter::once(verb.to_string()).chain(it).collect();
            match ccsd_core::seal_client::command(&socket, args) {
                Ok(text) => {
                    print!("{text}");
                    Ok(())
                }
                Err(ccsd_core::seal_client::CommandError::Usage(e)) => Err(Failure::Usage(e)),
                Err(ccsd_core::seal_client::CommandError::Core(e)) => Err(Failure::Core(e)),
            }
        }
        (Some("seal-service"), Some(service)) => {
            let verb = it.next().ok_or_else(|| {
                Failure::Usage("stage, status, promote or erase-retired is required".into())
            })?;
            let flag_args: Vec<String> = it.collect();
            match ccsd_core::seal_client::service_command_with(
                std::path::Path::new(&service),
                &verb,
                flag_args,
            ) {
                Ok(text) => {
                    print!("{text}");
                    Ok(())
                }
                Err(ccsd_core::seal_client::CommandError::Usage(e)) => Err(Failure::Usage(e)),
                Err(ccsd_core::seal_client::CommandError::Core(e)) => Err(Failure::Core(e)),
            }
        }
        (Some("team"), Some(verb)) => {
            let socket = need_socket(socket)?;
            team(&socket, verb, it)
        }
        (Some("session"), Some("bind")) => {
            let socket = need_socket(socket)?;
            let b = parse_bind(it).map_err(Failure::Usage)?;
            session_bind(&socket, b)
        }
        (Some("session"), Some("keep")) => {
            let socket = need_socket(socket)?;
            let (b, run_as, program) = parse_keep(it).map_err(Failure::Usage)?;
            session_keep(&socket, b, run_as, program)
        }
        _ => Err(Failure::Usage("unknown command".into())),
    }
}

/// The arguments after the program's name. `std::env::args` panics on one that
/// is not UTF-8 and shows its bytes, which may be a value typed by mistake.
fn arguments() -> Result<Vec<String>, Failure> {
    std::env::args_os()
        .skip(1)
        .enumerate()
        .map(|(i, a)| {
            a.into_string()
                .map_err(|_| Failure::Usage(format!("argument {} is not UTF-8 (not shown)", i + 1)))
        })
        .collect()
}

fn main() -> ExitCode {
    let code = match arguments().and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        // `eprintln!` would panic on a terminal that closed at a prompt.
        Err(Failure::Usage(e)) => {
            let _ = writeln!(std::io::stderr(), "ccsd-ctl: {e}\n{USAGE}");
            ExitCode::from(2)
        }
        Err(Failure::Core(e)) => {
            let _ = writeln!(std::io::stderr(), "ccsd-ctl: {e}");
            ExitCode::FAILURE
        }
    };
    let _ = std::io::stdout().flush();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "000102030405060708090a0b0c0d0e0f";

    fn file(rule_extra: &str) -> String {
        format!(
            r#"{{"store_id":"{ID}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"r","kind":"allow","actions":["authorize"],"uids":[65532],"paths":["/melt/db/app_rw"],"tiers":[1]{rule_extra}}}]}}"#
        )
    }

    #[test]
    fn a_file_compiles_to_the_typed_policy() {
        let p = compile(&file(
            r#","max_local_lifetime_secs":60,"scopes":["connect"],"destinations":["127.0.0.1:5432"],"delivery_modes":["ccsd-proxy"]"#,
        ))
        .unwrap();
        assert_eq!(p.store_id, hex16("x", ID).unwrap());
        assert_eq!(p.mode, Mode::Development);
        let r = &p.rules[0];
        assert_eq!(r.kind, RuleKind::Allow);
        assert_eq!(r.selectors.uids, BTreeSet::from([65532]));
        assert_eq!(
            r.constraints.delivery_modes,
            Some(BTreeSet::from([DeliveryMode::CcsdProxy]))
        );
        assert_eq!(Policy::decode(&p.encode()).unwrap(), p);
    }

    #[test]
    fn the_argon2id_hash_delivery_mode_compiles_by_its_name() {
        let p = compile(&file(r#","delivery_modes":["argon2id-hash"]"#)).unwrap();
        assert_eq!(
            p.rules[0].constraints.delivery_modes,
            Some(BTreeSet::from([DeliveryMode::Argon2idHash]))
        );
        assert_eq!(Policy::decode(&p.encode()).unwrap(), p);
    }

    #[test]
    fn the_scram_verifier_delivery_mode_compiles_by_its_name() {
        let p = compile(&file(r#","delivery_modes":["scram-verifier"]"#)).unwrap();
        assert_eq!(
            p.rules[0].constraints.delivery_modes,
            Some(BTreeSet::from([DeliveryMode::ScramVerifier]))
        );
        assert_eq!(Policy::decode(&p.encode()).unwrap(), p);
    }

    #[test]
    fn a_bad_file_is_refused_by_name() {
        let err = |extra: &str| compile(&file(extra)).unwrap_err();
        assert!(err(r#","colour":"red""#).contains("unknown field"));
        assert!(err(r#","tiers":[2]"#).contains("duplicate field"));
        assert!(err(r#","scopes":["a","a"]"#).contains("scopes repeats"));
        assert!(err(r#","delivery_modes":["carrier-pigeon"]"#).contains("unknown variant"));
        assert!(
            compile(&file("").replace(r#""uids":[65532]"#, r#""uids":[]"#))
                .unwrap_err()
                .contains("EmptySelector")
        );
        assert!(compile(&file("").replace(ID, "zz"))
            .unwrap_err()
            .contains("store_id"));
        assert!(
            compile(&file("").replace(r#""policy_epoch":1"#, r#""policy_epoch":0"#))
                .unwrap_err()
                .contains("policy_epoch")
        );
    }

    fn bind(a: &[&str]) -> Result<BindArgs, String> {
        parse_bind(a.iter().map(|s| s.to_string()))
    }

    const DIGEST: &str = "sha256:0101010101010101010101010101010101010101010101010101010101010101";

    #[test]
    fn a_bind_names_its_workload_uid_path_destination_and_digest() {
        let base = [
            "--workload",
            "server",
            "--uid",
            "65532",
            "--path",
            "/melt/db/app_rw",
            "--destination",
            "127.0.0.1:5432",
            "--digest",
            DIGEST,
        ];
        let b = bind(&base).unwrap();
        assert_eq!((b.uid, b.tier, b.lifetime_secs), (65532, 1, 60));
        assert_eq!(service_id("server"), service_id("server"));
        assert_ne!(service_id("server"), service_id("seed"));
        for (i, flag) in ["--workload", "--uid", "--path", "--destination", "--digest"]
            .iter()
            .enumerate()
        {
            let mut v = base.to_vec();
            v.drain(2 * i..2 * i + 2);
            assert!(bind(&v).unwrap_err().contains(flag), "{flag}");
        }
        let with = |flag: &str, val: &str| {
            let mut v = base.to_vec();
            v.extend([flag, val]);
            bind(&v)
        };
        assert!(with("--uid", "0").unwrap_err().contains("root"));
        assert!(with("--digest", &format!("sha256:{}", "0".repeat(64)))
            .unwrap_err()
            .contains("placeholder"));
        assert!(with("--lifetime-secs", "61")
            .unwrap_err()
            .contains("1 to 60"));
        assert!(with("--destination", "nowhere")
            .unwrap_err()
            .contains("HOST:PORT"));
        assert!(with("--workload", "a b")
            .unwrap_err()
            .contains("invalid name"));
    }

    #[test]
    fn a_created_receipt_key_is_private_reads_back_and_is_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("receipt.key");
        let public = match receipt_key_create(&f) {
            Ok(p) => p,
            Err(_) => panic!("created"),
        };
        let m = std::fs::metadata(&f).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        let text = std::fs::read_to_string(&f).unwrap();
        let signer = ccsd_core::binding::ReceiptSigner::from_key_text(&text).unwrap();
        assert_eq!(signer.public_key(), public);
        assert!(matches!(receipt_key_create(&f), Err(Failure::Usage(_))));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), text);
    }

    /// Criterion 1: `verifier-key create` writes a 0600 seed, never over a
    /// file that exists, and its `KEYID:PUBKEY` is taken by `ccsd
    /// --receipt-issuer-key` and verifies a receipt the verifier signs with
    /// that seed, read as `ccsd-audit-verifier --seed-file` reads it.
    #[test]
    fn a_created_verifier_key_is_private_never_overwritten_and_pins_the_verifiers_receipts() {
        use ccsd_core::receipt::{
            Receipt, ReceiptConfig, ReceiptIssuer, ReceiptTracker, RecordLog,
        };
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("verifier.seed");
        let (id, public) = match verifier_key_create(&f) {
            Ok(p) => p,
            Err(_) => panic!("created"),
        };
        let m = std::fs::metadata(&f).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        let text = std::fs::read_to_string(&f).unwrap();
        assert!(matches!(verifier_key_create(&f), Err(Failure::Usage(_))));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), text);
        let printed = format!("{}:{}", hex(&id), hex(&public));

        // `ccsd` takes the printed value.
        let spec = d.path().join("shipper.json");
        let sink = d.path().join("sink.sock");
        std::fs::write(
            &spec,
            serde_json::json!({"uid": 1000, "sink_socket": sink}).to_string(),
        )
        .unwrap();
        let mut args = ccsd_core::shipper::AuditShipArgs::default();
        for (flag, v) in [
            ("--audit-shipper", spec.display().to_string()),
            ("--receipt-issuer-key", printed.clone()),
        ] {
            let mut v = Some(v);
            args.take(flag, &mut || Ok(v.take().unwrap())).unwrap();
        }
        let setup = args.receipt_setup().unwrap();
        assert_eq!(setup.trust, ccsd_core::receipt::Trust::Receipts);
        assert_eq!(setup.pinned.len(), 1);

        // The verifier reads the seed file and signs with the key id before
        // the colon, as `ccsd-audit-verifier --seed-file F --key-id ID` does.
        let seed_text = ccsd_core::artifacts::read_secret_file(&f).unwrap();
        let seed: [u8; 32] = ccsd_audit::sink::unhex(seed_text.trim())
            .unwrap()
            .try_into()
            .unwrap();
        let key_id: [u8; 16] = ccsd_audit::sink::unhex(printed.split(':').next().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let verifier = ReceiptIssuer::from_seed(&seed, key_id).unwrap();
        struct Log;
        impl RecordLog for Log {
            fn record_hash(&self, _: u64) -> Option<[u8; 32]> {
                Some([7; 32])
            }
        }
        let receipt = |issuer: &ReceiptIssuer| {
            issuer.sign(Receipt {
                store_id: [9; 16],
                store_incarnation: 1,
                stream_epoch: 1,
                sequence: 5,
                record_hash: [7; 32],
                retained_at: 1_000,
                receipt_key_id: [0; 16],
            })
        };
        let tracker = || {
            let cfg = ReceiptConfig::new(
                [9; 16],
                1,
                1,
                setup.pinned.clone(),
                ccsd_core::platform::Profile::Development,
            );
            ReceiptTracker::new(cfg, 1_000).unwrap()
        };
        assert_eq!(tracker().accept(&receipt(&verifier), &Log, 1_000), Ok(5));
        // Another seed under the same key id is refused.
        let other = ReceiptIssuer::from_seed(&[3; 32], key_id).unwrap();
        assert!(tracker().accept(&receipt(&other), &Log, 1_000).is_err());
    }
}
