//! The operator issues CCSD's lifecycle watcher its socket grant token (feature
//! `fastenv-issues-token-to-ccsd`), and enrolls a host controller by pid (feature
//! `fastenv-operator-enroll-controller-by-pid`, [`enroll_controller`]).
//!
//! Canonical docs:
//!   - docs/technical/runtime-architecture/09-security.md, "Socket access and principal assignment"
//!   - docs/technical/runtime-architecture/07-credentials-ccsd.md, "Activation protocol", steps 5 and 6
//!   - crates/fastenv/docs/service-seam.md, "The watcher token, as implemented"
//!
//! The token authority's key lives only in the running server (`socket_grant::Authority`, one per
//! service generation), so a token can be issued only inside the process that serves the socket. The
//! operator reaches it through the operator socket `fastenv serve` opens beside the version 1 socket
//! when its configuration has a `ccsd` section (`wire_serve::operator_socket`). That socket answers one
//! request, [`IssueRequest`], and `fastenv issue-watcher-token` is its client.
//!
//! Decided from canon, 6 November 2026 (the owner delegates technical calls), each the most
//! conservative option chapter 9 supports:
//!
//!   - The token is issued to one named process, never to a UID. Chapter 9 binds a token to the actual
//!     sending process (uid, pid, start time, cgroup, boot), so a UID-wide token would be wider than the
//!     gate can hold. The request names a pid. The daemon reads that process's uid, start time and
//!     cgroup from `/proc` itself and enrolls it as a host controller (`Enrollment::controller`).
//!   - The scope is [`socket_grant::watcher_grant`]: `attest`, `attest_snapshot` and `present_receipt`
//!     and nothing else. Any other operation, an empty list, or a name given twice is refused as
//!     `watcher-scope-refused`, and no token is issued.
//!   - The principal must be in the operator-owned record (`ccsd.watchers` in the operator file).
//!     Chapter 9: "A host controller is enrolled through an operator-owned principal record."
//!   - A daemon with no enrolled receipt issuer issues nothing: the three frames are not served there.
//!   - The target process must run as the daemon's own uid. Chapter 9 refuses a different host uid
//!     rather than changing uid. A process inside the daemon's own job cgroup root is a workload and is
//!     refused: a sandbox caller never holds a host controller's token.
//!   - Only the daemon's own uid may ask, from outside the job cgroup root (`SO_PEERCRED` and the
//!     peer's cgroup), on a socket that is mode 0600 in a 0700 directory.
//!   - The lifetime is the socket grant's: 15 minutes by default, 60 at most. There is no silent
//!     renewal: the operator issues again. The one exception is asked for by name,
//!     `fastenv run-enrolled --renew` ([`run_enrolled_renewing`]). It issues new tokens to the same
//!     enrolled pid while the command runs, and never extends one. Issuing again to another process replaces the principal's
//!     enrollment, so every token held by the earlier process is refused from then on.
//!   - `enroll-controller {principal, pid}` is the same pattern for a principal the operator recorded in
//!     the `controllers` section of the operator file, with the grant that record names and nothing the
//!     request chooses. The worker starts first: the operator names its pid afterwards. The pid checks
//!     are the watcher's ([`observe_target`]). A refused enrollment leaves any earlier enrollment of
//!     that principal as it was. An enrollment replaces only the principal's own: another principal's
//!     tokens are untouched (`enroll_controller` tests record this).
//!   - The token goes back only on the operator socket. The command writes it to a file it creates
//!     with mode 0600 and prints only the token ID and the expiry.
//!   - `unenroll-controller {principal}` ends a recorded controller's enrollment (feature
//!     `fastenv-operator-native-deploy-token`, [`unenroll_controller`]). Every later call with its tokens
//!     is refused `not-enrolled`. Another principal is untouched. Unenrolling twice is no error.
//!   - `fastenv run-enrolled` ([`run_enrolled`]) holds a command before its first instruction, enrolls
//!     its pid, puts the token in its one [`TokenDestination`], and only then lets it run. A command
//!     such as `melt deploy`, which takes its token at connect, never races its own enrollment. The
//!     destination is a token file, or a CCSD static secret, which writes no file (feature
//!     `fastenv-deploy-token-from-ccsd`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::Refusal;
use crate::socket_grant::{self, Enrollment, Peer, PeerProof, StreamPeer};
use crate::wire_server::Server;

/// The principal is not in the operator's `ccsd.watchers` record.
pub const WATCHER_NOT_RECORDED: &str = "watcher-not-recorded";
/// The daemon has no enrolled CCSD receipt issuer, so it serves no watcher frame.
pub const NO_RECEIPT_ISSUER: &str = "no-receipt-issuer";
/// The process asking on the operator socket is not the daemon's uid, or is a workload.
pub const OPERATOR_PEER_REFUSED: &str = "operator-peer-refused";
/// The named process is gone, runs as another uid, or is a workload of this daemon.
pub const WATCHER_PROCESS_REFUSED: &str = "watcher-process-refused";
/// The principal is not in the operator's `controllers` record.
pub const CONTROLLER_NOT_RECORDED: &str = "controller-not-recorded";
/// The named process is gone, or is a workload of this daemon (`enroll-controller`).
pub const CONTROLLER_PROCESS_REFUSED: &str = "controller-process-refused";
/// The request line is not one [`IssueRequest`].
pub const REQUEST_MALFORMED: &str = "request-malformed";

/// A request line longer than this is refused unread.
const MAX_REQUEST_BYTES: u64 = 4096;
/// A reply longer than this is refused by the client.
const MAX_REPLY_BYTES: u64 = 64 * 1024;
/// How long either side waits on the other.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

/// The one request the operator socket answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueRequest {
    /// The watcher principal, one of the operator's `ccsd.watchers`.
    pub principal: String,
    /// The CCSD daemon process the token is bound to.
    pub pid: u32,
    /// The operations asked for. Each must be one of `socket_grant::WATCHER_OPS`.
    pub ops: Vec<String>,
    /// The lifetime in seconds. `None` is the socket grant's default (15 minutes).
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

/// What the operator gets back. The token is a secret: `Debug` never prints it.
pub struct IssuedToken {
    pub token: socket_grant::Token,
    pub token_id: String,
    pub expires_ms: u64,
}

impl std::fmt::Debug for IssuedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedToken")
            .field("token_id", &self.token_id)
            .field("expires_ms", &self.expires_ms)
            .finish_non_exhaustive()
    }
}

/// A switch that turns one protection off so a test can show it is load-bearing. It exists only when
/// debug assertions are on.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Issue whatever operations the request names, as a plain grant, without `watcher_grant`.
    SkipScopeCheck,
    /// `enroll-controller` enrolls a pid inside the job cgroup root.
    SkipCgroupCheck,
    /// `grant-job` issues the principal's whole recorded `services` list (a pattern of names) instead
    /// of exactly the one job.
    GrantRecordedServices,
    /// `register-volume` writes the record into `volumes.json` and makes the data directory itself,
    /// as a verb that reopened the file would, instead of acting on the server's live registry.
    RegisterThroughTheFile,
    /// `enroll-controller` drops the `tiers` the principal's record names from the token's grant.
    DropRecordedTiers,
    /// `run_enrolled` releases the held command before it puts the token in its destination. The token
    /// goes there only after the command exits, so the command never finds it.
    ReleaseBeforeWrite,
    /// A renewal of `run_enrolled` writes the new token into the live file, in two halves, instead of
    /// replacing the file in one rename.
    WriteInPlace,
}

/// The one other request the operator socket answers: enroll a recorded controller principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollRequest {
    /// Always `enroll-controller`.
    pub verb: String,
    /// The controller principal, one of the operator's `controllers`.
    pub principal: String,
    /// The process the principal is enrolled as. Its uid, start time and cgroup are read from `/proc`.
    pub pid: u32,
    /// The lifetime in seconds. `None` is the socket grant's default (15 minutes).
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// A renewal: issue only if `pid` is the process the principal is enrolled as now. It enrolls
    /// nothing, so it never undoes an `unenroll-controller` or takes the principal back from a later
    /// enrollment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub renew: bool,
}

/// The verb name of [`EnrollRequest`].
pub const ENROLL_CONTROLLER: &str = "enroll-controller";

/// The request that ends a recorded controller's enrollment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnenrollRequest {
    /// Always `unenroll-controller`.
    pub verb: String,
    /// The controller principal, one of the operator's `controllers`.
    pub principal: String,
}

/// The verb name of [`UnenrollRequest`].
pub const UNENROLL_CONTROLLER: &str = "unenroll-controller";

/// The third request the operator socket answers: a token for one job of an enrolled controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantJobRequest {
    /// Always `grant-job`.
    pub verb: String,
    /// The enrolled controller principal.
    pub principal: String,
    /// The one job the token names. Never a pattern: `<prefix><36 chars of [0-9a-f-]>`.
    pub job: String,
    /// The lifetime in seconds, and so the job's deadline. Required, at most the principal's cap.
    pub ttl_secs: u64,
    /// The registered volumes the token may mount, by exact name. Each must be on the server's live
    /// registry and owned by `principal`. The token holds these and the recorded `mounts`, never a pattern.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
}

/// The verb name of [`GrantJobRequest`].
pub const GRANT_JOB: &str = "grant-job";

/// The fourth request the operator socket answers: revoke every token of one job of a controller. The
/// job ended, was cancelled or passed its deadline. Revoking twice is not an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeJobRequest {
    /// Always `revoke-job`.
    pub verb: String,
    /// The controller principal the job's tokens were issued to.
    pub principal: String,
    /// The job, in the shape `grant-job` accepts.
    pub job: String,
}

/// The verb name of [`RevokeJobRequest`].
pub const REVOKE_JOB: &str = "revoke-job";

/// What a principal's job tokens may name, written by the operator (`job_prefix` and `job_max_ttl_secs`
/// of its `controllers` entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobPolicy {
    /// The name prefix every job of this principal starts with, such as `op-`.
    pub prefix: String,
    /// The most seconds one job token may live.
    pub max_ttl_secs: u64,
}

/// The principal has no `job_prefix` in its record.
pub const JOB_POLICY_NOT_RECORDED: &str = "job-policy-not-recorded";
/// The job name does not start with the principal's recorded prefix.
pub const JOB_PREFIX_MISMATCH: &str = "job-prefix-mismatch";
/// The job name is not the prefix and 36 characters of `[0-9a-f-]`: a pattern, a list or anything else.
pub const JOB_NAME_MALFORMED: &str = "job-name-malformed";
/// A token was already issued for this job name.
pub const JOB_ALREADY_GRANTED: &str = "job-already-granted";
/// The lifetime is above the principal's recorded cap.
pub const TTL_ABOVE_CAP: &str = "ttl-above-cap";
/// A volume the token was asked to mount is not on the live registry, or is another principal's.
pub const VOLUME_NOT_GRANTABLE: &str = "volume-not-grantable";

/// The fourth request the operator socket answers: register a volume on the server's live registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterVolumeRequest {
    /// Always `register-volume`.
    pub verb: String,
    /// The enrolled controller principal, which owns the volume.
    pub principal: String,
    /// The volume id: one of the principal's recorded prefixes and then a label.
    pub id: String,
    /// The service scope that may write it, `<deployment>/<service>`.
    pub scope: String,
    /// Whether other scopes of the owner may attach it read-only. Registered once, never twice.
    #[serde(default)]
    pub shared_readonly: bool,
    pub byte_budget: u64,
    pub inode_budget: u64,
}

/// The verb name of [`RegisterVolumeRequest`].
pub const REGISTER_VOLUME: &str = "register-volume";

/// The fifth request: delete a registered volume, its data and its reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnregisterVolumeRequest {
    /// Always `unregister-volume`.
    pub verb: String,
    pub principal: String,
    pub id: String,
}

/// The verb name of [`UnregisterVolumeRequest`].
pub const UNREGISTER_VOLUME: &str = "unregister-volume";

/// The sixth request: list every incarnation the server's journal holds, whatever principal started it
/// (feature `fastenv-operator-lists-and-stops-any-incarnation`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListIncarnationsRequest {
    /// Always `list-incarnations`.
    pub verb: String,
}

/// The verb name of [`ListIncarnationsRequest`].
pub const LIST_INCARNATIONS: &str = "list-incarnations";

/// The seventh request: stop one incarnation by id, whatever principal started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopIncarnationRequest {
    /// Always `stop-incarnation`.
    pub verb: String,
    /// The incarnation id, a UUID.
    pub id: String,
    /// Seconds between SIGTERM and SIGKILL. `None` is [`DEFAULT_OPERATOR_STOP_GRACE_SECS`]. Capped at
    /// the wire stop's cap.
    #[serde(default)]
    pub grace_secs: Option<u64>,
}

/// The verb name of [`StopIncarnationRequest`].
pub const STOP_INCARNATION: &str = "stop-incarnation";
/// The grace an operator stop gives when the request names none.
pub const DEFAULT_OPERATOR_STOP_GRACE_SECS: u64 = 10;
/// The id is not an incarnation id.
pub const INCARNATION_ID_MALFORMED: &str = "incarnation-id-malformed";
/// A reply to `list-incarnations` longer than this is refused by the client.
const MAX_LIST_REPLY_BYTES: u64 = 16 * 1024 * 1024;

/// What a principal's volumes may be, written by the operator (`volume_prefixes`, `volume_max_bytes`
/// and `volume_max_inodes` of its `controllers` entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumePolicy {
    /// Every volume id of this principal starts with one of these, such as `src-` or `out-`.
    pub prefixes: Vec<String>,
    /// The most bytes one volume may be budgeted.
    pub max_bytes: u64,
    /// The most inodes one volume may be budgeted.
    pub max_inodes: u64,
}

/// The principal has no `volume_prefixes` in its record.
pub const VOLUME_POLICY_NOT_RECORDED: &str = "volume-policy-not-recorded";
/// The volume id starts with none of the principal's recorded prefixes.
pub const VOLUME_PREFIX_MISMATCH: &str = "volume-prefix-mismatch";
/// The volume id is not a prefix and a label of letters, digits and `. _ - :`.
pub const VOLUME_ID_MALFORMED: &str = "volume-id-malformed";
/// The byte budget is above the principal's recorded ceiling.
pub const VOLUME_BYTES_ABOVE_CEILING: &str = "volume-bytes-above-ceiling";
/// The inode budget is above the principal's recorded ceiling.
pub const VOLUME_INODES_ABOVE_CEILING: &str = "volume-inodes-above-ceiling";
/// The server was opened with no operator volumes.
pub const VOLUMES_NOT_SERVED: &str = "volumes-not-served";

/// What the operator socket may do, written by the operator: the watcher principals and the controller
/// principals with the grant each one's token carries, the job policy of each controller that may
/// be granted job tokens, and the volume policy of each that may register volumes.
#[derive(Debug, Clone, Default)]
pub struct Record {
    pub watchers: BTreeSet<String>,
    pub controllers: BTreeMap<String, socket_grant::Grant>,
    pub jobs: BTreeMap<String, JobPolicy>,
    pub volumes: BTreeMap<String, VolumePolicy>,
}

fn refuse(field: &str, reason: &str) -> Refusal {
    Refusal::new(field, reason, None)
}

/// A principal the operator may record: the socket grant's label rule, non-empty and short.
pub fn valid_principal(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '/'))
}

/// The real and effective uid of `pid` from `/proc/<pid>/status`, or `None` when it is gone.
fn uids_of(pid: u32) -> io::Result<Option<(u32, u32)>> {
    let text = match std::fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "status has no Uid line"))?;
    let mut it = line.split_whitespace().map(str::parse::<u32>);
    match (it.next(), it.next()) {
        (Some(Ok(real)), Some(Ok(eff))) => Ok(Some((real, eff))),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "status Uid line is not two uids",
        )),
    }
}

/// Whether `cgroup` (as `/proc/<pid>/cgroup` reports it) is the job root `root` or under it.
fn under(cgroup: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    !root.is_empty()
        && (cgroup == root
            || cgroup
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/')))
}

fn daemon_uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// Issue a watcher token for `req` on `server`, whose operator record is `watchers`. Every check of
/// the module header, in order; the first that fails is the refusal and nothing is issued.
pub fn issue(
    server: &Server,
    watchers: &BTreeSet<String>,
    req: &IssueRequest,
) -> Result<IssuedToken, Refusal> {
    #[cfg(debug_assertions)]
    {
        issue_with_defeat(server, watchers, req, Defeat::None)
    }
    #[cfg(not(debug_assertions))]
    {
        issue_impl(server, watchers, req)
    }
}

/// [`issue`] with one protection turned off. Debug builds only.
#[cfg(debug_assertions)]
pub fn issue_with_defeat(
    server: &Server,
    watchers: &BTreeSet<String>,
    req: &IssueRequest,
    defeat: Defeat,
) -> Result<IssuedToken, Refusal> {
    issue_impl(server, watchers, req, defeat)
}

fn issue_impl(
    server: &Server,
    watchers: &BTreeSet<String>,
    req: &IssueRequest,
    #[cfg(debug_assertions)] defeat: Defeat,
) -> Result<IssuedToken, Refusal> {
    if server.activation().is_none() {
        return Err(refuse("ccsd", NO_RECEIPT_ISSUER));
    }
    if !valid_principal(&req.principal) || !watchers.contains(&req.principal) {
        return Err(refuse("principal", WATCHER_NOT_RECORDED));
    }
    #[cfg(debug_assertions)]
    let grant = if defeat == Defeat::SkipScopeCheck {
        socket_grant::Grant {
            ops: req.ops.iter().cloned().collect(),
            ..socket_grant::Grant::default()
        }
    } else {
        socket_grant::watcher_grant(&req.ops)?
    };
    #[cfg(not(debug_assertions))]
    let grant = socket_grant::watcher_grant(&req.ops)?;
    let ttl_ms = match req.ttl_secs {
        None => None,
        Some(s) => Some(
            s.checked_mul(1000)
                .ok_or_else(|| refuse("ttl", socket_grant::TTL_INVALID))?,
        ),
    };

    // The named process, read by the daemon itself, never taken from the request.
    let peer = observe_target(
        server,
        req.pid,
        WATCHER_PROCESS_REFUSED,
        #[cfg(debug_assertions)]
        Defeat::None,
    )?;
    let pid = req.pid;
    let auth = server.authority();
    // A new enrollment replaces the principal's old one, so its earlier tokens stop working.
    auth.unenroll(&req.principal);
    auth.enroll(Enrollment::controller(
        &req.principal,
        &peer,
        &server.config().boot_id,
    ))?;
    let issued = auth.issue_root(&req.principal, &req.principal, grant, ttl_ms, None)?;
    tracing::info!(
        principal = %req.principal,
        pid,
        token_id = %issued.token_id,
        "issued a watcher token"
    );
    Ok(IssuedToken {
        token: issued.token,
        token_id: issued.token_id,
        expires_ms: issued.expires_ms,
    })
}

/// The process `pid` as the daemon reads it from `/proc`: its uid must be the daemon's own and it must
/// be outside the job cgroup root. A gone pid or a workload is refused `gone_reason`; another uid is
/// `host-account-unauthorized`. The checks the watcher token and `enroll-controller` share.
fn observe_target(
    server: &Server,
    pid: u32,
    gone_reason: &'static str,
    #[cfg(debug_assertions)] defeat: Defeat,
) -> Result<Peer, Refusal> {
    let me = daemon_uid();
    let gone = || refuse("pid", gone_reason);
    #[cfg(debug_assertions)]
    let skip_cgroup = defeat == Defeat::SkipCgroupCheck;
    #[cfg(not(debug_assertions))]
    let skip_cgroup = false;
    match uids_of(pid).map_err(|_| gone())? {
        Some((real, eff)) if real == me && eff == me => {}
        Some(_) => return Err(refuse("pid", socket_grant::HOST_ACCOUNT_UNAUTHORIZED)),
        None => return Err(gone()),
    }
    let seen = crate::recovery::observe_proc(Path::new("/proc"), pid)
        .map_err(|_| gone())?
        .ok_or_else(gone)?;
    if !skip_cgroup && under(&seen.cgroup, &server.config().reported_cgroup_root) {
        return Err(gone());
    }
    Ok(Peer {
        uid: me,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    })
}

/// Enroll the recorded controller `req.principal` as the process `req.pid` and issue its token, with
/// the grant `controllers` records for it. Each check in order, the first that fails is the refusal and
/// nothing is enrolled or issued. A refusal leaves the principal's earlier enrollment as it was.
pub fn enroll_controller(
    server: &Server,
    controllers: &BTreeMap<String, socket_grant::Grant>,
    req: &EnrollRequest,
) -> Result<IssuedToken, Refusal> {
    #[cfg(debug_assertions)]
    {
        enroll_controller_with_defeat(server, controllers, req, Defeat::None)
    }
    #[cfg(not(debug_assertions))]
    {
        enroll_controller_impl(server, controllers, req)
    }
}

/// [`enroll_controller`] with one protection turned off. Debug builds only.
#[cfg(debug_assertions)]
pub fn enroll_controller_with_defeat(
    server: &Server,
    controllers: &BTreeMap<String, socket_grant::Grant>,
    req: &EnrollRequest,
    defeat: Defeat,
) -> Result<IssuedToken, Refusal> {
    enroll_controller_impl(server, controllers, req, defeat)
}

fn enroll_controller_impl(
    server: &Server,
    controllers: &BTreeMap<String, socket_grant::Grant>,
    req: &EnrollRequest,
    #[cfg(debug_assertions)] defeat: Defeat,
) -> Result<IssuedToken, Refusal> {
    if req.verb != ENROLL_CONTROLLER {
        return Err(refuse("request", REQUEST_MALFORMED));
    }
    let grant = match controllers.get(&req.principal) {
        Some(g) if valid_principal(&req.principal) => g.clone(),
        _ => return Err(refuse("principal", CONTROLLER_NOT_RECORDED)),
    };
    let ttl_ms = match req.ttl_secs {
        None => None,
        Some(s) => Some(
            s.checked_mul(1000)
                .ok_or_else(|| refuse("ttl", socket_grant::TTL_INVALID))?,
        ),
    };
    let peer = observe_target(
        server,
        req.pid,
        CONTROLLER_PROCESS_REFUSED,
        #[cfg(debug_assertions)]
        defeat,
    )?;
    #[cfg(debug_assertions)]
    let mut grant = grant;
    #[cfg(debug_assertions)]
    if defeat == Defeat::DropRecordedTiers {
        grant.tiers.clear();
    }
    let auth = server.authority();
    // A grant whose token cannot fit is refused before the enrollment changes.
    auth.controller_token_fits(&req.principal, &grant)?;
    // No unenroll first: `enroll` replaces this principal's own enrollment only when it succeeds, so a
    // refused re-enrollment never leaves a live principal with none. Another principal is untouched.
    if !req.renew {
        auth.enroll(Enrollment::controller(
            &req.principal,
            &peer,
            &server.config().boot_id,
        ))?;
    } else if !auth.is_enrolled_as(&req.principal, &peer) {
        return Err(refuse("principal", socket_grant::NOT_ENROLLED));
    }
    let issued = auth.issue_root(&req.principal, &req.principal, grant, ttl_ms, None)?;
    tracing::info!(
        principal = %req.principal,
        pid = req.pid,
        token_id = %issued.token_id,
        renew = req.renew,
        "issued a controller token"
    );
    Ok(IssuedToken {
        token: issued.token,
        token_id: issued.token_id,
        expires_ms: issued.expires_ms,
    })
}

/// End the enrollment of the recorded controller `req.principal`. Returns whether it was enrolled. Every
/// token of the principal is refused `not-enrolled` from then on, until it is enrolled again. Another
/// principal's enrollment and tokens are untouched.
pub fn unenroll_controller(
    server: &Server,
    record: &Record,
    req: &UnenrollRequest,
) -> Result<bool, Refusal> {
    if req.verb != UNENROLL_CONTROLLER {
        return Err(refuse("request", REQUEST_MALFORMED));
    }
    if !(valid_principal(&req.principal) && record.controllers.contains_key(&req.principal)) {
        return Err(refuse("principal", CONTROLLER_NOT_RECORDED));
    }
    let auth = server.authority();
    let was = auth.is_enrolled(&req.principal);
    auth.unenroll(&req.principal);
    tracing::info!(principal = %req.principal, was_enrolled = was, "unenrolled a controller");
    Ok(was)
}

/// Issue a token for exactly one job to the enrolled controller `req.principal`. Each check in order,
/// the first that fails is the refusal and nothing is issued. The principal's enrollment is not touched,
/// so every other job's token stays as it was. The grant is the principal's recorded grant with
/// `services` replaced by `[job]` and no `replica_families`.
pub fn grant_job(
    server: &Server,
    record: &Record,
    req: &GrantJobRequest,
) -> Result<IssuedToken, Refusal> {
    #[cfg(debug_assertions)]
    {
        grant_job_with_defeat(server, record, req, Defeat::None)
    }
    #[cfg(not(debug_assertions))]
    {
        grant_job_impl(server, record, req)
    }
}

/// [`grant_job`] with one protection turned off. Debug builds only.
#[cfg(debug_assertions)]
pub fn grant_job_with_defeat(
    server: &Server,
    record: &Record,
    req: &GrantJobRequest,
    defeat: Defeat,
) -> Result<IssuedToken, Refusal> {
    grant_job_impl(server, record, req, defeat)
}

/// Serializes the duplicate check with the issue, so two requests for one name cannot both pass.
static GRANT_JOB_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Whether `job` is `prefix` and then 36 characters of `[0-9a-f-]`, the shape Platform mints.
fn job_shape_ok(job: &str, prefix: &str) -> bool {
    job.strip_prefix(prefix).is_some_and(|rest| {
        rest.len() == 36
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
    })
}

fn grant_job_impl(
    server: &Server,
    record: &Record,
    req: &GrantJobRequest,
    #[cfg(debug_assertions)] defeat: Defeat,
) -> Result<IssuedToken, Refusal> {
    if req.verb != GRANT_JOB {
        return Err(refuse("request", REQUEST_MALFORMED));
    }
    let mut grant = match record.controllers.get(&req.principal) {
        Some(g) if valid_principal(&req.principal) => g.clone(),
        _ => return Err(refuse("principal", CONTROLLER_NOT_RECORDED)),
    };
    let auth = server.authority();
    if !auth.is_enrolled(&req.principal) {
        return Err(refuse("principal", socket_grant::NOT_ENROLLED));
    }
    let policy = record
        .jobs
        .get(&req.principal)
        .ok_or_else(|| refuse("principal", JOB_POLICY_NOT_RECORDED))?;
    if !req.job.starts_with(&policy.prefix) {
        return Err(refuse("job", JOB_PREFIX_MISMATCH));
    }
    if !job_shape_ok(&req.job, &policy.prefix) {
        return Err(refuse("job", JOB_NAME_MALFORMED));
    }
    if req.ttl_secs == 0 {
        return Err(refuse("ttl", socket_grant::TTL_INVALID));
    }
    if req.ttl_secs > policy.max_ttl_secs {
        return Err(refuse("ttl", TTL_ABOVE_CAP));
    }
    let ttl_ms = req
        .ttl_secs
        .checked_mul(1000)
        .ok_or_else(|| refuse("ttl", socket_grant::TTL_INVALID))?;
    // The one native tier. A job's spec names its tier and the gate refuses a tier the grant lacks, so a
    // token that starts a job must hold it. `trusted` is never granted.
    grant.tiers = BTreeSet::from(["grant".to_owned()]);
    // The volumes the job may mount, each registered and owned by the principal, by exact name.
    if !req.volumes.is_empty() {
        let Some(volumes) = &server.config().volumes else {
            return Err(refuse("volumes", VOLUMES_NOT_SERVED));
        };
        for v in &req.volumes {
            match volumes.get(v) {
                Some(rec) if rec.owner == req.principal => {
                    grant.mounts.insert(v.clone());
                }
                _ => return Err(refuse("volumes", VOLUME_NOT_GRANTABLE)),
            }
        }
    }
    #[cfg(debug_assertions)]
    let keep_recorded = defeat == Defeat::GrantRecordedServices;
    #[cfg(not(debug_assertions))]
    let keep_recorded = false;
    if keep_recorded {
        grant.services.insert(req.job.clone());
    } else {
        grant.services = BTreeSet::from([req.job.clone()]);
        // A family names services other than the job.
        grant.replica_families.clear();
    }
    let _one = GRANT_JOB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if auth.job_has_tokens(&req.job) {
        return Err(refuse("job", JOB_ALREADY_GRANTED));
    }
    // The token expires at the job's deadline: the lifetime is the deadline, and nothing renews it.
    let issued = auth.issue_root(&req.principal, &req.job, grant, Some(ttl_ms), None)?;
    tracing::info!(
        principal = %req.principal,
        job = %req.job,
        token_id = %issued.token_id,
        "granted a job token"
    );
    Ok(IssuedToken {
        token: issued.token,
        token_id: issued.token_id,
        expires_ms: issued.expires_ms,
    })
}

/// The shared checks of both volume verbs: the principal is recorded and enrolled, has a volume policy,
/// and `id` is one of its prefixes and a label. Returns the policy.
fn volume_policy_for<'a>(
    server: &Server,
    record: &'a Record,
    principal: &str,
    id: &str,
) -> Result<&'a VolumePolicy, Refusal> {
    if !valid_principal(principal) || !record.controllers.contains_key(principal) {
        return Err(refuse("principal", CONTROLLER_NOT_RECORDED));
    }
    if !server.authority().is_enrolled(principal) {
        return Err(refuse("principal", socket_grant::NOT_ENROLLED));
    }
    let policy = record
        .volumes
        .get(principal)
        .ok_or_else(|| refuse("principal", VOLUME_POLICY_NOT_RECORDED))?;
    if !policy.prefixes.iter().any(|p| id.starts_with(p.as_str())) {
        return Err(refuse("volume", VOLUME_PREFIX_MISMATCH));
    }
    let label = id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
        && id != "."
        && id != "..";
    if !label {
        return Err(refuse("volume", VOLUME_ID_MALFORMED));
    }
    Ok(policy)
}

/// What a successful `register-volume` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    pub id: String,
    /// The directory a job mounts and a controller populates.
    pub data_dir: PathBuf,
    /// False when an identical shared read-only record was already registered: nothing was reserved.
    pub created: bool,
}

/// Register a volume on the server's live registry (`Config::volumes`, the one `Arc<Volumes>` the
/// server attaches from): the record, the ledger reservation and the data directory, all through
/// `Volumes::create`. Each check in order, the first that fails is the refusal and nothing is made.
pub fn register_volume(
    server: &Server,
    record: &Record,
    req: &RegisterVolumeRequest,
) -> Result<Registered, Refusal> {
    #[cfg(debug_assertions)]
    {
        register_volume_with_defeat(server, record, req, Defeat::None)
    }
    #[cfg(not(debug_assertions))]
    {
        register_volume_impl(server, record, req)
    }
}

/// [`register_volume`] with one protection turned off. Debug builds only.
#[cfg(debug_assertions)]
pub fn register_volume_with_defeat(
    server: &Server,
    record: &Record,
    req: &RegisterVolumeRequest,
    defeat: Defeat,
) -> Result<Registered, Refusal> {
    register_volume_impl(server, record, req, defeat)
}

fn register_volume_impl(
    server: &Server,
    record: &Record,
    req: &RegisterVolumeRequest,
    #[cfg(debug_assertions)] defeat: Defeat,
) -> Result<Registered, Refusal> {
    use crate::quota::admission::{DiskGuarantee, StorageCapability};
    use crate::quota::volume::{NewVolume, Retain, VolumeError};
    if req.verb != REGISTER_VOLUME {
        return Err(refuse("request", REQUEST_MALFORMED));
    }
    let policy = volume_policy_for(server, record, &req.principal, &req.id)?;
    let Some(volumes) = &server.config().volumes else {
        return Err(refuse("volumes", VOLUMES_NOT_SERVED));
    };
    if req.byte_budget > policy.max_bytes {
        return Err(refuse("byte_budget", VOLUME_BYTES_ABOVE_CEILING));
    }
    if req.inode_budget > policy.max_inodes {
        return Err(refuse("inode_budget", VOLUME_INODES_ABOVE_CEILING));
    }
    // Deleted on the owner's request, so `unregister-volume` can remove it. Observed: the registration
    // itself never fails for a missing project, and only a write is refused (`give_project`).
    let new = NewVolume {
        id: req.id.clone(),
        owner: req.principal.clone(),
        scope: req.scope.clone(),
        byte_budget: req.byte_budget,
        inode_budget: req.inode_budget,
        retain: Retain::DeleteOnRequest,
        shared_readonly: req.shared_readonly,
        guarantee: DiskGuarantee::Observed,
    };
    #[cfg(debug_assertions)]
    if defeat == Defeat::RegisterThroughTheFile {
        register_through_the_file(volumes, &new).map_err(|e| e.refusal())?;
        return Ok(Registered {
            id: new.id.clone(),
            data_dir: volumes.data_dir(&new.id),
            created: true,
        });
    }
    let existing = |v: &crate::quota::volume::VolumeRecord| {
        v.owner == new.owner
            && v.scope == new.scope
            && v.byte_budget == new.byte_budget
            && v.inode_budget == new.inode_budget
            && v.retain == new.retain
            && v.shared_readonly
            && new.shared_readonly
    };
    // With hard disk classes, a volume that gets no project keeps its registration and is never written by a job:
    // the prepare refuses it by name (`wire_server::admit_hard_disk`). A repeated registration tries again.
    let give_project = |id: &str| {
        let Some(pool) = &server.config().project_pool else {
            return;
        };
        let dir = volumes.data_dir(id);
        if pool.bound_of(&dir).is_ok() {
            return;
        }
        if let Err(why) = pool.assign(&dir, req.byte_budget, req.inode_budget) {
            tracing::warn!(volume = %id, %why, "the volume has no hard disk bound, so no job may write it");
        }
    };
    match volumes.create(
        new.clone(),
        server.ledger(),
        &server.config().grant_node,
        StorageCapability::PROVEN_TODAY,
    ) {
        Ok(rec) => {
            tracing::info!(principal = %req.principal, volume = %rec.id, "registered a volume");
            give_project(&rec.id);
            Ok(Registered {
                id: rec.id.clone(),
                data_dir: volumes.data_dir(&rec.id),
                created: true,
            })
        }
        // An identical shared read-only record is the same registration again: accepted, and nothing
        // is reserved a second time. Anything else under the id is `already-exists`.
        Err(VolumeError::Exists(id)) => match volumes.get(&id) {
            Some(v) if existing(&v) => {
                give_project(&id);
                Ok(Registered {
                    id: id.clone(),
                    data_dir: volumes.data_dir(&id),
                    created: false,
                })
            }
            _ => Err(VolumeError::Exists(id).refusal()),
        },
        Err(e) => Err(e.refusal()),
    }
}

/// The defeat: what a verb that reopened the registry file would do. The record goes into
/// `volumes.json` and the data directory is made, and the server's in-memory registry never hears of it.
#[cfg(debug_assertions)]
fn register_through_the_file(
    volumes: &crate::quota::volume::Volumes,
    new: &crate::quota::volume::NewVolume,
) -> Result<(), crate::quota::volume::VolumeError> {
    use crate::quota::volume::VolumeError;
    let io = |e: &dyn std::fmt::Display| VolumeError::PersistenceFailed(e.to_string());
    let data = volumes.data_dir(&new.id);
    let dir = data
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| VolumeError::Invalid("no registry dir".to_owned()))?
        .to_path_buf();
    let file = dir.join("volumes.json");
    let mut state: Value =
        serde_json::from_slice(&std::fs::read(&file).map_err(|e| io(&e))?).map_err(|e| io(&e))?;
    state["volumes"][&new.id] = json!({
        "id": new.id, "owner": new.owner, "scope": new.scope,
        "byte_budget": new.byte_budget, "inode_budget": new.inode_budget,
        "retain": "delete-on-request", "shared_readonly": new.shared_readonly,
        "generation": 0, "attachments": [],
    });
    std::fs::write(&file, state.to_string()).map_err(|e| io(&e))?;
    std::fs::create_dir(&data).map_err(|e| io(&e))?;
    Ok(())
}

/// Delete a registered volume through `Volumes::delete`: the record, the data and the reservation.
/// A volume that is attached, owned by another principal or not delete-on-request is refused by name
/// and nothing is removed.
pub fn unregister_volume(
    server: &Server,
    record: &Record,
    req: &UnregisterVolumeRequest,
) -> Result<String, Refusal> {
    if req.verb != UNREGISTER_VOLUME {
        return Err(refuse("request", REQUEST_MALFORMED));
    }
    volume_policy_for(server, record, &req.principal, &req.id)?;
    let Some(volumes) = &server.config().volumes else {
        return Err(refuse("volumes", VOLUMES_NOT_SERVED));
    };
    volumes
        .delete(&req.principal, &req.id, server.ledger())
        .map_err(|e| e.refusal())?;
    tracing::info!(principal = %req.principal, volume = %req.id, "unregistered a volume");
    Ok(req.id.clone())
}

/// Every incarnation of the server, across principals. The operator socket's peer check already held:
/// the daemon's own uid, outside the job cgroup root. No principal's job token reaches this socket.
pub fn list_incarnations(
    server: &Server,
    req: &ListIncarnationsRequest,
) -> Result<Vec<crate::wire_server::OperatorIncarnation>, Refusal> {
    if req.verb != LIST_INCARNATIONS {
        return Err(refuse("request", REQUEST_MALFORMED));
    }
    Ok(server.operator_incarnations())
}

/// Stop one incarnation through the wire stop (`Server::operator_stop`), naming the operator process in
/// the record of its end. The reply is the stop's own reply: the wire `stop` result, or its refusal.
pub fn stop_incarnation(
    server: &Server,
    peer: &Peer,
    req: &StopIncarnationRequest,
) -> Result<Value, Refusal> {
    if req.verb != STOP_INCARNATION {
        return Err(refuse("request", REQUEST_MALFORMED));
    }
    let id = crate::backend::IncarnationId::parse(&req.id)
        .map_err(|_| refuse("id", INCARNATION_ID_MALFORMED))?;
    let actor = format!("uid {} pid {}", peer.uid, peer.pid);
    let grace = req.grace_secs.unwrap_or(DEFAULT_OPERATOR_STOP_GRACE_SECS);
    Ok(server.operator_stop(&id, grace, &actor))
}

/// The wire stop's reply in the operator socket's shape: a refusal carries `field` and `reason` where
/// every other operator refusal does, so one client reads them all.
fn stop_reply(reply: Value) -> Value {
    if reply["ok"] == json!(true) {
        return reply;
    }
    let error = &reply["error"];
    let (field, reason) = match error.get("refusal") {
        Some(r) => (
            r["field"].as_str().unwrap_or("?").to_owned(),
            r["reason"].as_str().unwrap_or("refused").to_owned(),
        ),
        None => (
            "stop".to_owned(),
            error["message"].as_str().unwrap_or("failed").to_owned(),
        ),
    };
    json!({"ok": false, "error": {"kind": "refused", "field": field, "reason": reason}})
}

/// Revoke every token of exactly `req.job` issued to the recorded controller `req.principal`, and return
/// how many were revoked. The name is held to the shape `grant-job` accepts, so a pattern never reaches
/// another job. The principal need not be enrolled now: a worker that restarted still ends its jobs.
pub fn revoke_job(
    server: &Server,
    record: &Record,
    req: &RevokeJobRequest,
) -> Result<usize, Refusal> {
    if req.verb != REVOKE_JOB {
        return Err(refuse("request", REQUEST_MALFORMED));
    }
    if !(valid_principal(&req.principal) && record.controllers.contains_key(&req.principal)) {
        return Err(refuse("principal", CONTROLLER_NOT_RECORDED));
    }
    let policy = record
        .jobs
        .get(&req.principal)
        .ok_or_else(|| refuse("principal", JOB_POLICY_NOT_RECORDED))?;
    if !req.job.starts_with(&policy.prefix) {
        return Err(refuse("job", JOB_PREFIX_MISMATCH));
    }
    if !job_shape_ok(&req.job, &policy.prefix) {
        return Err(refuse("job", JOB_NAME_MALFORMED));
    }
    let n = server
        .authority()
        .end_job_of(&req.principal, &req.job, "job ended")?;
    tracing::info!(principal = %req.principal, job = %req.job, revoked = n, "revoked a job's tokens");
    Ok(n)
}

fn refusal_value(r: &Refusal) -> Value {
    let mut v =
        json!({"ok": false, "error": {"kind": "refused", "field": r.field, "reason": r.reason}});
    if let Some(d) = &r.detail {
        v["error"]["detail"] = json!(d.as_str());
    }
    v
}

/// Answer one connection on the operator socket for a watchers-only record.
pub fn answer(server: &Server, watchers: &BTreeSet<String>, stream: UnixStream) -> io::Result<()> {
    answer_record(
        server,
        &Record {
            watchers: watchers.clone(),
            controllers: BTreeMap::new(),
            jobs: BTreeMap::new(),
            volumes: BTreeMap::new(),
        },
        stream,
    )
}

fn token_reply(t: IssuedToken) -> Value {
    json!({
        "ok": true,
        "token": t.token.expose(),
        "token_id": t.token_id,
        "expires_ms": t.expires_ms,
    })
}

/// Answer one connection on the operator socket: one request line, one reply, then close. A line with
/// a `verb` is an [`EnrollRequest`]. A line without one is an [`IssueRequest`].
pub fn answer_record(server: &Server, record: &Record, stream: UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut writer = stream.try_clone()?;
    let reply = match check_operator(server, &stream) {
        Err(r) => refusal_value(&r),
        Ok(peer) => {
            let mut line = String::new();
            let read = BufReader::new((&stream).take(MAX_REQUEST_BYTES)).read_line(&mut line);
            match read {
                Ok(_) if line.ends_with('\n') => {
                    let malformed = || refusal_value(&refuse("request", REQUEST_MALFORMED));
                    match serde_json::from_str::<Value>(line.trim_end()) {
                        Err(_) => malformed(),
                        Ok(v) if v.get("verb").and_then(Value::as_str) == Some(REVOKE_JOB) => {
                            match serde_json::from_value::<RevokeJobRequest>(v) {
                                Err(_) => malformed(),
                                Ok(req) => match revoke_job(server, record, &req) {
                                    Err(r) => refusal_value(&r),
                                    Ok(n) => json!({"ok": true, "revoked": n}),
                                },
                            }
                        }
                        Ok(v) if v.get("verb").and_then(Value::as_str) == Some(GRANT_JOB) => {
                            match serde_json::from_value::<GrantJobRequest>(v) {
                                Err(_) => malformed(),
                                Ok(req) => match grant_job(server, record, &req) {
                                    Err(r) => refusal_value(&r),
                                    Ok(t) => token_reply(t),
                                },
                            }
                        }
                        Ok(v) if v.get("verb").and_then(Value::as_str) == Some(REGISTER_VOLUME) => {
                            match serde_json::from_value::<RegisterVolumeRequest>(v) {
                                Err(_) => malformed(),
                                Ok(req) => match register_volume(server, record, &req) {
                                    Err(r) => refusal_value(&r),
                                    Ok(g) => json!({
                                        "ok": true, "volume": g.id,
                                        "data_dir": g.data_dir, "created": g.created,
                                    }),
                                },
                            }
                        }
                        Ok(v)
                            if v.get("verb").and_then(Value::as_str) == Some(UNREGISTER_VOLUME) =>
                        {
                            match serde_json::from_value::<UnregisterVolumeRequest>(v) {
                                Err(_) => malformed(),
                                Ok(req) => match unregister_volume(server, record, &req) {
                                    Err(r) => refusal_value(&r),
                                    Ok(id) => json!({"ok": true, "unregistered": id}),
                                },
                            }
                        }
                        Ok(v)
                            if v.get("verb").and_then(Value::as_str) == Some(LIST_INCARNATIONS) =>
                        {
                            match serde_json::from_value::<ListIncarnationsRequest>(v) {
                                Err(_) => malformed(),
                                Ok(req) => match list_incarnations(server, &req) {
                                    Err(r) => refusal_value(&r),
                                    Ok(rows) => json!({"ok": true, "incarnations": rows}),
                                },
                            }
                        }
                        Ok(v)
                            if v.get("verb").and_then(Value::as_str) == Some(STOP_INCARNATION) =>
                        {
                            match serde_json::from_value::<StopIncarnationRequest>(v) {
                                Err(_) => malformed(),
                                Ok(req) => match stop_incarnation(server, &peer, &req) {
                                    Err(r) => refusal_value(&r),
                                    Ok(reply) => stop_reply(reply),
                                },
                            }
                        }
                        Ok(v)
                            if v.get("verb").and_then(Value::as_str)
                                == Some(UNENROLL_CONTROLLER) =>
                        {
                            match serde_json::from_value::<UnenrollRequest>(v) {
                                Err(_) => malformed(),
                                Ok(req) => match unenroll_controller(server, record, &req) {
                                    Err(r) => refusal_value(&r),
                                    Ok(was) => json!({
                                        "ok": true, "unenrolled": req.principal, "was_enrolled": was,
                                    }),
                                },
                            }
                        }
                        Ok(v) if v.get("verb").is_some() => {
                            match serde_json::from_value::<EnrollRequest>(v) {
                                Err(_) => malformed(),
                                Ok(req) => {
                                    match enroll_controller(server, &record.controllers, &req) {
                                        Err(r) => refusal_value(&r),
                                        Ok(t) => token_reply(t),
                                    }
                                }
                            }
                        }
                        Ok(v) => match serde_json::from_value::<IssueRequest>(v) {
                            Err(_) => malformed(),
                            Ok(req) => match issue(server, &record.watchers, &req) {
                                Err(r) => refusal_value(&r),
                                Ok(t) => token_reply(t),
                            },
                        },
                    }
                }
                _ => refusal_value(&refuse("request", REQUEST_MALFORMED)),
            }
        }
    };
    let mut out = reply.to_string();
    out.push('\n');
    writer.write_all(out.as_bytes())
}

/// The operator is this daemon's uid, outside its job cgroup root.
fn check_operator(server: &Server, stream: &UnixStream) -> Result<Peer, Refusal> {
    let peer = StreamPeer::of(stream)
        .ok()
        .and_then(|p| p.now().ok().flatten())
        .ok_or_else(|| refuse("peer", OPERATOR_PEER_REFUSED))?;
    check_operator_peer(server, peer.uid, &peer.cgroup)?;
    Ok(peer)
}

/// The rule every operator verb applies to the peer the kernel reports (`SO_PEERCRED` and its cgroup):
/// the daemon's own uid, outside the job cgroup root. Public so a test can show the other-uid refusal on a
/// host where it cannot connect as another uid.
pub fn check_operator_peer(server: &Server, uid: u32, cgroup: &str) -> Result<(), Refusal> {
    if uid != daemon_uid() || under(cgroup, &server.config().reported_cgroup_root) {
        return Err(refuse("peer", OPERATOR_PEER_REFUSED));
    }
    Ok(())
}

/// Bind the operator socket at `path`: its directory is made mode 0700 and the socket mode 0600.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        match std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
        {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let m = std::fs::symlink_metadata(dir)?;
        if !m.is_dir() || m.uid() != daemon_uid() || m.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} must be a directory of this uid with no group or other access",
                    dir.display()
                ),
            ));
        }
    }
    crate::service::bind(path).map_err(|e| io::Error::other(format!("{e:#}")))
}

/// Serve the operator socket until the listener fails. One thread per connection.
pub fn serve(
    listener: UnixListener,
    server: Arc<Server>,
    watchers: BTreeSet<String>,
) -> io::Result<()> {
    serve_record(
        listener,
        server,
        Record {
            watchers,
            controllers: BTreeMap::new(),
            jobs: BTreeMap::new(),
            volumes: BTreeMap::new(),
        },
    )
}

/// [`serve`] for a record with controllers as well as watchers.
pub fn serve_record(listener: UnixListener, server: Arc<Server>, record: Record) -> io::Result<()> {
    let record = Arc::new(record);
    for stream in listener.incoming() {
        let stream = stream?;
        let (server, record) = (Arc::clone(&server), Arc::clone(&record));
        std::thread::spawn(move || {
            if let Err(e) = answer_record(&server, &record, stream) {
                tracing::warn!(error = %e, "operator connection ended");
            }
        });
    }
    Ok(())
}

// ---- the client ----------------------------------------------------------------

/// Ask the operator socket at `socket` for a watcher token. A refusal comes back as its reason.
pub fn request(socket: &Path, req: &IssueRequest) -> Result<IssuedToken, String> {
    send(
        socket,
        &serde_json::to_string(req).map_err(|e| e.to_string())?,
    )
}

/// Ask the operator socket at `socket` to enroll the recorded controller `principal` as `pid`. The
/// reply is its token. A refusal comes back as its reason.
pub fn request_enroll(
    socket: &Path,
    principal: &str,
    pid: u32,
    ttl_secs: Option<u64>,
) -> Result<IssuedToken, String> {
    send_enroll(socket, principal, pid, ttl_secs, false)
}

/// Ask the operator socket at `socket` for a new token of the controller `principal`, which must still
/// be enrolled as `pid`. Earlier tokens stay good until their own expiry.
pub fn request_renew(
    socket: &Path,
    principal: &str,
    pid: u32,
    ttl_secs: Option<u64>,
) -> Result<IssuedToken, String> {
    send_enroll(socket, principal, pid, ttl_secs, true)
}

fn send_enroll(
    socket: &Path,
    principal: &str,
    pid: u32,
    ttl_secs: Option<u64>,
    renew: bool,
) -> Result<IssuedToken, String> {
    let req = EnrollRequest {
        verb: ENROLL_CONTROLLER.to_owned(),
        principal: principal.to_owned(),
        pid,
        ttl_secs,
        renew,
    };
    send(
        socket,
        &serde_json::to_string(&req).map_err(|e| e.to_string())?,
    )
}

/// Ask the operator socket at `socket` to end the enrollment of the recorded controller `principal`. The
/// reply is whether it was enrolled. A refusal comes back as its reason.
pub fn request_unenroll(socket: &Path, principal: &str) -> Result<bool, String> {
    let req = UnenrollRequest {
        verb: UNENROLL_CONTROLLER.to_owned(),
        principal: principal.to_owned(),
    };
    let v = send_raw(
        socket,
        &serde_json::to_string(&req).map_err(|e| e.to_string())?,
    )?;
    v["was_enrolled"]
        .as_bool()
        .ok_or_else(|| "the operator socket's reply is incomplete".to_owned())
}

/// Ask the operator socket at `socket` for a token naming exactly `job`, for the enrolled `principal`.
pub fn request_grant_job(
    socket: &Path,
    principal: &str,
    job: &str,
    ttl_secs: u64,
) -> Result<IssuedToken, String> {
    request_grant_job_with_volumes(socket, principal, job, ttl_secs, &[])
}

/// [`request_grant_job`] for a token that may also mount the named registered `volumes`.
pub fn request_grant_job_with_volumes(
    socket: &Path,
    principal: &str,
    job: &str,
    ttl_secs: u64,
    volumes: &[String],
) -> Result<IssuedToken, String> {
    let req = GrantJobRequest {
        verb: GRANT_JOB.to_owned(),
        principal: principal.to_owned(),
        job: job.to_owned(),
        ttl_secs,
        volumes: volumes.to_vec(),
    };
    send(
        socket,
        &serde_json::to_string(&req).map_err(|e| e.to_string())?,
    )
}

/// What the operator socket says of a registered volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredVolume {
    pub id: String,
    pub data_dir: PathBuf,
    pub created: bool,
}

/// Ask the operator socket at `socket` to register a volume for the enrolled `principal`.
pub fn request_register_volume(
    socket: &Path,
    principal: &str,
    id: &str,
    scope: &str,
    shared_readonly: bool,
    byte_budget: u64,
    inode_budget: u64,
) -> Result<RegisteredVolume, String> {
    let req = RegisterVolumeRequest {
        verb: REGISTER_VOLUME.to_owned(),
        principal: principal.to_owned(),
        id: id.to_owned(),
        scope: scope.to_owned(),
        shared_readonly,
        byte_budget,
        inode_budget,
    };
    let v = send_raw(
        socket,
        &serde_json::to_string(&req).map_err(|e| e.to_string())?,
    )?;
    match (
        v["volume"].as_str(),
        v["data_dir"].as_str(),
        v["created"].as_bool(),
    ) {
        (Some(id), Some(dir), Some(created)) => Ok(RegisteredVolume {
            id: id.to_owned(),
            data_dir: PathBuf::from(dir),
            created,
        }),
        _ => Err("the operator socket's reply is incomplete".to_owned()),
    }
}

/// Ask the operator socket at `socket` to unregister the volume `id` of the enrolled `principal`.
pub fn request_unregister_volume(socket: &Path, principal: &str, id: &str) -> Result<(), String> {
    let req = UnregisterVolumeRequest {
        verb: UNREGISTER_VOLUME.to_owned(),
        principal: principal.to_owned(),
        id: id.to_owned(),
    };
    send_raw(
        socket,
        &serde_json::to_string(&req).map_err(|e| e.to_string())?,
    )
    .map(|_| ())
}

/// Ask the operator socket at `socket` for every incarnation of the running server, across principals.
pub fn request_list_incarnations(
    socket: &Path,
) -> Result<Vec<crate::wire_server::OperatorIncarnation>, String> {
    let req = ListIncarnationsRequest {
        verb: LIST_INCARNATIONS.to_owned(),
    };
    let v = send_raw_limited(
        socket,
        &serde_json::to_string(&req).map_err(|e| e.to_string())?,
        MAX_LIST_REPLY_BYTES,
        IO_TIMEOUT,
    )?;
    serde_json::from_value(v["incarnations"].clone())
        .map_err(|_| "the operator socket's reply is incomplete".to_owned())
}

/// What an operator stop reports: the incarnation, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorStopped {
    pub incarnation: String,
    /// The recorded exit, as the wire stop reports it (`{"signal":15}`, `{"code":0}`, `"unobserved"`).
    pub exit: Value,
}

/// Ask the operator socket at `socket` to stop the incarnation `id`, whatever principal started it. The
/// wait covers the grace the stop gives the job before SIGKILL.
pub fn request_stop_incarnation(
    socket: &Path,
    id: &str,
    grace_secs: Option<u64>,
) -> Result<OperatorStopped, String> {
    let req = StopIncarnationRequest {
        verb: STOP_INCARNATION.to_owned(),
        id: id.to_owned(),
        grace_secs,
    };
    let wait = Duration::from_secs(
        grace_secs
            .unwrap_or(DEFAULT_OPERATOR_STOP_GRACE_SECS)
            .min(crate::backend::MAX_STOP_GRACE_SECS)
            + 60,
    );
    let v = send_raw_limited(
        socket,
        &serde_json::to_string(&req).map_err(|e| e.to_string())?,
        MAX_REPLY_BYTES,
        wait,
    )?;
    let result = &v["result"];
    if result["state"] != json!("succeeded") {
        return Err(format!("the stop did not succeed: {result}"));
    }
    Ok(OperatorStopped {
        incarnation: id.to_owned(),
        exit: result["result"]["exit"].clone(),
    })
}

/// Ask the operator socket at `socket` to revoke every token of `job` issued to `principal`. The reply
/// is how many were revoked. A refusal comes back as its reason.
pub fn request_revoke_job(socket: &Path, principal: &str, job: &str) -> Result<usize, String> {
    let req = RevokeJobRequest {
        verb: REVOKE_JOB.to_owned(),
        principal: principal.to_owned(),
        job: job.to_owned(),
    };
    let v = send_raw(
        socket,
        &serde_json::to_string(&req).map_err(|e| e.to_string())?,
    )?;
    v["revoked"]
        .as_u64()
        .map(|n| n as usize)
        .ok_or_else(|| "the operator socket's reply is incomplete".to_owned())
}

fn send(socket: &Path, line: &str) -> Result<IssuedToken, String> {
    let v = send_raw(socket, line)?;
    match (
        v["token"].as_str(),
        v["token_id"].as_str(),
        v["expires_ms"].as_u64(),
    ) {
        (Some(t), Some(id), Some(exp)) => Ok(IssuedToken {
            token: socket_grant::Token::from_wire(t),
            token_id: id.to_owned(),
            expires_ms: exp,
        }),
        _ => Err("the operator socket's reply is incomplete".to_owned()),
    }
}

fn send_raw(socket: &Path, line: &str) -> Result<Value, String> {
    send_raw_limited(socket, line, MAX_REPLY_BYTES, IO_TIMEOUT)
}

fn send_raw_limited(
    socket: &Path,
    line: &str,
    max_reply: u64,
    wait: Duration,
) -> Result<Value, String> {
    let s = UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    s.set_read_timeout(Some(wait))
        .and_then(|()| s.set_write_timeout(Some(IO_TIMEOUT)))
        .map_err(|e| format!("{}: {e}", socket.display()))?;
    let mut line = line.to_owned();
    line.push('\n');
    (&s).write_all(line.as_bytes())
        .map_err(|e| format!("{}: {e}", socket.display()))?;
    let mut out = String::new();
    BufReader::new((&s).take(max_reply))
        .read_line(&mut out)
        .map_err(|e| format!("{}: {e}", socket.display()))?;
    let v: Value = serde_json::from_str(&out)
        .map_err(|_| "the operator socket's reply is not JSON".to_owned())?;
    if v["ok"] != json!(true) {
        let detail = v["error"]["detail"]
            .as_str()
            .map(|d| format!(": {d}"))
            .unwrap_or_default();
        return Err(format!(
            "refused {}: {}{detail}",
            v["error"]["field"].as_str().unwrap_or("?"),
            v["error"]["reason"].as_str().unwrap_or("refused")
        ));
    }
    Ok(v)
}

/// The byte that lets a command [`run_enrolled`] holds run. Anything else, or the end of the pipe, ends
/// it before its first instruction.
const RUN_RELEASE: u8 = 1;
/// The exit status of a held command that was never released.
const NEVER_RAN: i32 = 126;
/// How often [`run_enrolled_renewing`] looks for the command's exit and a due renewal.
const RENEW_POLL: Duration = Duration::from_millis(50);

/// The program `name` names: itself when it holds a `/`, else the first executable file of that name on
/// `PATH`. Resolved before the fork, so the held child allocates nothing.
fn resolve_program(name: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if runnable(&p) {
            Ok(p)
        } else {
            Err(format!("{name}: not an executable file"))
        };
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| runnable(p))
        .ok_or_else(|| format!("{name}: not found on PATH"))
}

/// Where `run-enrolled` puts the token it is issued, the first one and each renewal. Exactly one.
#[derive(Debug, Clone, Copy)]
pub enum TokenDestination<'a> {
    /// `--out FILE`: a file of this uid with mode 0600 ([`write_token_file`]).
    File(&'a Path),
    /// `--out-ccsd PATH --ccsd-socket SOCKET`: the CCSD static secret `path`, stored through the daemon
    /// at `socket` for the uid that runs the command (`SecretStore`, ccsd ADR 0012). No file is written.
    /// Each token is a new version of the same path.
    Ccsd { socket: &'a Path, path: &'a str },
}

impl TokenDestination<'_> {
    /// Put `token` there. The error names the destination and never the token.
    fn put(&self, token: &socket_grant::Token) -> Result<(), String> {
        match self {
            TokenDestination::File(file) => {
                write_token_file(file, token).map_err(|e| format!("{}: {e}", file.display()))
            }
            TokenDestination::Ccsd { socket, path } => crate::ccsd_store::secret_store(
                socket,
                daemon_uid(),
                path,
                token.expose().as_bytes(),
            )
            .map(|_| ()),
        }
    }
}

/// Run `argv` as the recorded controller `principal` (feature `fastenv-operator-native-deploy-token`).
/// The command is forked and held before its first instruction. Its pid is enrolled through the operator
/// socket at `socket`, the token is put in `to`, `announce` is told the token ID and expiry, and only
/// then is the command released. A refused enrollment, a token file that cannot be written, or a store
/// CCSD refuses, ends the command before it runs and comes back as the reason. Otherwise the command's
/// exit code comes back. The token is never put in the command's arguments or environment.
pub fn run_enrolled(
    socket: &Path,
    principal: &str,
    ttl_secs: Option<u64>,
    to: &TokenDestination<'_>,
    argv: &[String],
    announce: impl FnOnce(&IssuedToken),
) -> Result<i32, String> {
    #[cfg(debug_assertions)]
    {
        run_enrolled_with_defeat(
            socket,
            principal,
            ttl_secs,
            to,
            argv,
            announce,
            Defeat::None,
        )
    }
    #[cfg(not(debug_assertions))]
    {
        run_enrolled_impl(socket, principal, ttl_secs, to, argv, announce, None)
    }
}

/// Told of each renewal of [`run_enrolled_renewing`]: the new token, or why none was written.
pub type Renewed<'a> = &'a mut dyn FnMut(Result<&IssuedToken, &str>);

/// [`run_enrolled`] that keeps the command's token fresh while it runs (`--renew`). When two thirds of
/// the lifetime has passed, it asks the operator socket for a new token for the same principal and pid
/// ([`request_renew`]) and puts it in `to`: a token file is replaced in one rename, and a CCSD path gets
/// a new version. A renewal that fails, a refused store included, is told to `renewed`, tried again one
/// interval later, and leaves the command running. Renewal ends when the command exits.
pub fn run_enrolled_renewing(
    socket: &Path,
    principal: &str,
    ttl_secs: Option<u64>,
    to: &TokenDestination<'_>,
    argv: &[String],
    announce: impl FnOnce(&IssuedToken),
    renewed: Renewed<'_>,
) -> Result<i32, String> {
    run_enrolled_impl(
        socket,
        principal,
        ttl_secs,
        to,
        argv,
        announce,
        Some(renewed),
        #[cfg(debug_assertions)]
        Defeat::None,
    )
}

/// [`run_enrolled_renewing`] with one protection turned off. Debug builds only.
#[cfg(debug_assertions)]
#[allow(clippy::too_many_arguments)]
pub fn run_enrolled_renewing_with_defeat(
    socket: &Path,
    principal: &str,
    ttl_secs: Option<u64>,
    to: &TokenDestination<'_>,
    argv: &[String],
    announce: impl FnOnce(&IssuedToken),
    renewed: Renewed<'_>,
    defeat: Defeat,
) -> Result<i32, String> {
    run_enrolled_impl(
        socket,
        principal,
        ttl_secs,
        to,
        argv,
        announce,
        Some(renewed),
        defeat,
    )
}

/// [`run_enrolled`] with one protection turned off. Debug builds only.
#[cfg(debug_assertions)]
pub fn run_enrolled_with_defeat(
    socket: &Path,
    principal: &str,
    ttl_secs: Option<u64>,
    to: &TokenDestination<'_>,
    argv: &[String],
    announce: impl FnOnce(&IssuedToken),
    defeat: Defeat,
) -> Result<i32, String> {
    run_enrolled_impl(
        socket, principal, ttl_secs, to, argv, announce, None, defeat,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_enrolled_impl(
    socket: &Path,
    principal: &str,
    ttl_secs: Option<u64>,
    to: &TokenDestination<'_>,
    argv: &[String],
    announce: impl FnOnce(&IssuedToken),
    renewed: Option<Renewed<'_>>,
    #[cfg(debug_assertions)] defeat: Defeat,
) -> Result<i32, String> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let first = argv.first().ok_or("no command to run")?;
    let program = CString::new(resolve_program(first)?.as_os_str().as_bytes())
        .map_err(|_| format!("{first}: holds a NUL byte"))?;
    let args: Vec<CString> = argv
        .iter()
        .map(|a| CString::new(a.as_bytes()))
        .collect::<Result<_, _>>()
        .map_err(|_| "an argument holds a NUL byte".to_owned())?;
    let mut ptrs: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    ptrs.push(std::ptr::null());

    let mut fds = [0i32; 2];
    // SAFETY: fds is a valid two-int buffer.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(format!("pipe: {}", io::Error::last_os_error()));
    }
    // SAFETY: pipe2 returned two new descriptors this process owns.
    let (hold_r, hold_w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let (r, w) = (hold_r.as_raw_fd(), hold_w.as_raw_fd());
    // SAFETY: the child makes only async-signal-safe calls on memory prepared above, then execs or exits.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", io::Error::last_os_error()));
    }
    if pid == 0 {
        unsafe {
            // Only the parent may hold the write end, so its death is the end of the pipe here.
            libc::close(w);
            let mut byte = 0u8;
            let n = loop {
                let n = libc::read(r, (&mut byte as *mut u8).cast(), 1);
                if n < 0 && crate::ns::errno() == libc::EINTR {
                    continue;
                }
                break n;
            };
            if n == 1 && byte == RUN_RELEASE {
                libc::execv(program.as_ptr(), ptrs.as_ptr());
                libc::_exit(127);
            }
            libc::_exit(NEVER_RAN);
        }
    }
    drop(hold_r);
    let end_unrun = |w: OwnedFd| {
        drop(w);
        crate::ns::wait_for(pid);
    };
    let release = |w: OwnedFd| -> Result<(), String> {
        let byte = [RUN_RELEASE];
        // SAFETY: writing one byte from a valid buffer to a descriptor this process owns.
        let n = unsafe { libc::write(w.as_raw_fd(), byte.as_ptr().cast(), 1) };
        drop(w);
        if n == 1 {
            Ok(())
        } else {
            crate::ns::wait_for(pid);
            Err("the held command could not be released".to_owned())
        }
    };
    let wait = || crate::ns::exit_code(crate::ns::wait_for(pid));
    let t = match request_enroll(socket, principal, pid as u32, ttl_secs) {
        Ok(t) => t,
        Err(why) => {
            end_unrun(hold_w);
            return Err(why);
        }
    };
    #[cfg(debug_assertions)]
    if defeat == Defeat::ReleaseBeforeWrite {
        release(hold_w)?;
        let code = wait();
        to.put(&t.token)?;
        announce(&t);
        return Ok(code);
    }
    if let Err(why) = to.put(&t.token) {
        end_unrun(hold_w);
        return Err(why);
    }
    announce(&t);
    release(hold_w)?;
    let Some(renewed) = renewed else {
        return Ok(wait());
    };
    let ttl_ms = ttl_secs.map_or(socket_grant::DEFAULT_TTL_MS, |s| s.saturating_mul(1000));
    let interval_ms = ttl_ms.saturating_mul(2) / 3;
    // Due when two thirds of the lifetime has passed: one third before the expiry.
    let due_before = |expires_ms: u64| expires_ms.saturating_sub(ttl_ms - interval_ms);
    let mut due_ms = due_before(t.expires_ms);
    loop {
        let mut status = 0;
        // SAFETY: status is a valid int. WNOHANG never blocks.
        let done = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if done == pid {
            return Ok(crate::ns::exit_code(status));
        }
        if done < 0 && crate::ns::errno() != libc::EINTR {
            return Err(format!("wait: {}", io::Error::last_os_error()));
        }
        // The command is not reaped here, so its pid names no other process.
        if unix_ms() >= due_ms {
            let fresh = request_renew(socket, principal, pid as u32, ttl_secs).and_then(|t| {
                #[cfg(debug_assertions)]
                let put = match to {
                    TokenDestination::File(file) if defeat == Defeat::WriteInPlace => {
                        write_token_in_place(file, &t.token)
                            .map_err(|e| format!("{}: {e}", file.display()))
                    }
                    _ => to.put(&t.token),
                };
                #[cfg(not(debug_assertions))]
                let put = to.put(&t.token);
                put.map(|()| t)
            });
            match &fresh {
                Ok(t) => {
                    due_ms = due_before(t.expires_ms);
                    renewed(Ok(t));
                }
                Err(why) => {
                    due_ms = unix_ms().saturating_add(interval_ms);
                    renewed(Err(why));
                }
            }
        }
        std::thread::sleep(RENEW_POLL);
    }
}

/// The wall clock the token authority stamps an expiry with, in epoch milliseconds.
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The defeat: the new token goes into the live file, and a reader between the two writes holds half.
#[cfg(debug_assertions)]
fn write_token_in_place(path: &Path, token: &socket_grant::Token) -> io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    let (a, b) = token.expose().as_bytes().split_at(token.expose().len() / 2);
    f.write_all(a)?;
    std::thread::sleep(Duration::from_millis(300));
    f.write_all(b)?;
    f.write_all(b"\n")
}

/// Write `token` to `path` as a file of this uid with mode 0600, replacing an earlier token file in
/// one rename. The token goes nowhere else.
pub fn write_token_file(path: &Path, token: &socket_grant::Token) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(token.expose().as_bytes())?;
    f.write_all(b"\n")?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cgroup_is_under_the_job_root_only_at_a_path_boundary() {
        assert!(under("/u/fastenv-wire", "/u/fastenv-wire"));
        assert!(under("/u/fastenv-wire/inc-1", "/u/fastenv-wire/"));
        assert!(!under("/u/fastenv-wire-other", "/u/fastenv-wire"));
        assert!(!under("/u/app.scope", "/u/fastenv-wire"));
        assert!(!under("/u/anything", ""));
    }

    #[test]
    fn a_principal_is_a_short_label() {
        assert!(valid_principal("ccsd-watcher"));
        assert!(!valid_principal(""));
        assert!(!valid_principal("has space"));
        assert!(!valid_principal(&"a".repeat(129)));
    }

    #[test]
    fn a_request_with_an_unknown_field_does_not_parse() {
        let line = r#"{"principal":"w","pid":1,"ops":["attest"],"uid":0}"#;
        assert!(serde_json::from_str::<IssueRequest>(line).is_err());
    }

    #[test]
    fn this_process_reads_as_its_own_uid() {
        let (real, eff) = uids_of(std::process::id()).unwrap().unwrap();
        assert_eq!((real, eff), (daemon_uid(), daemon_uid()));
    }
}
