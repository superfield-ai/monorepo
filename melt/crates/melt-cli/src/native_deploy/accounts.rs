//! `accounts: separate` with `provider: fastenv`: one fastenv server per workload account ("Separate accounts" in
//! `melt/docs/design/deploy.md`).
//!
//! One fastenv server runs every job as its own host UID (fastenv RL-6), and it serves no controller of another UID.
//! So each workload account runs a server of its own, named in `fastenv.accounts`, and `melt deploy` runs the
//! native client of each account as that account: it starts itself again (`melt deploy account-child`) through
//! [`melt_runtime::as_account`], which drops every supplementary group, sets the real, effective and saved UID and
//! GID to the account's, drops every capability and sets `no_new_privs`. The child reads the spec on its standard
//! input, keeps only its account's workloads ([`Spec::for_account`]) and dials only its account's socket. Its record
//! lives in `<root>/native/accounts/<uid>/`, which the administrator makes and gives to the account.
//!
//! The administrator (the deploying UID, CCSD's administrator) keeps what is its own: the brokers, which stay
//! outside fastenv, the deploy lock, the order across accounts and the joined report. Before any account's client
//! sends anything it refuses an account whose socket or socket directory another UID owns.
//!
//! A deploy runs every account's preflight first, so a refusal of any account changes nothing. It then deploys one
//! account at a time in the run order (`Spec::order`). Each account is a deployment of its own, so the rule that jobs
//! run only when some service changes is applied across all accounts: the administrator reads it from the
//! preflights and tells each job's account ([`melt_runtime::native::Options::run_jobs`]). One account failing fails
//! the run with its account named. The accounts before it keep what they did, as one workload failing does now.
//!
//! The snapshot (feature `melt-separate-accounts-snapshot-restore-backup`). The `snapshot:` section belongs to the
//! account of its database service ([`snapshot_account`]): that account's server holds the snapshot volume and the
//! broker volume, so only its client runs the snapshot's tool jobs. A guarded job of the same account is preceded by
//! the snapshot inside that client's deploy, as on one server. A guarded job of another account is preceded by the
//! snapshot the administrator asks of the database's account right before it deploys the job's account, when that
//! account's preflight says the job runs. When the job's account then fails, the administrator has the database's
//! account restore the snapshot and every other account restart its running services. `melt deploy restore` and
//! `backup` run in the database's account's client the same way.

use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use super::{deploy_one, plan_one, status as status_one, stop as stop_one, NativeDefeat};
use crate::deploy::plan::{refused, Reach};
use crate::deploy::{FastenvAccount, Report, Spec, Step};
use melt_runtime::fastenv_token::TokenSource;

/// The hidden `melt deploy` subcommand of one account's native client.
pub(crate) const CHILD: &str = "account-child";

/// The prefix of the one line of a child's standard output that carries its report.
const RESULT: &str = "melt-account-result ";

/// TEST SEAM (debug builds only): each account's client becomes this process's own UID and GID instead of the
/// account's, and the socket owner check expects that UID. The one-account CI host takes the accounts as UIDs of one
/// process (`melt/docs/decisions.md`, 25 November 2026), so the routing is tested with no second host account.
const AS_SELF: &str = "MELT_TEST_ACCOUNTS_AS_SELF";
/// TEST SEAM (debug builds only): the owner lookup reports this UID for each account's socket file.
const SOCKET_OWNER: &str = "MELT_TEST_SOCKET_OWNER";
/// TEST SEAM (debug builds only): the owner lookup reports this UID for each account's socket directory.
const SOCKET_DIR_OWNER: &str = "MELT_TEST_SOCKET_DIR_OWNER";
/// TEST HOOK (debug builds only): `melt deploy plan` first prints each account's client's own credentials, read from
/// `/proc/self/status` inside it, one `account <uid> credentials: <Name>: <value>` line each.
const CREDENTIALS: &str = "MELT_TEST_ACCOUNT_CREDENTIALS";
/// DEFEAT HOOK (debug builds only, hand run): skip the socket owner check.
const DEFEAT_SKIP_OWNER: &str = "MELT_DEFEAT_SKIP_SOCKET_OWNER";
/// DEFEAT HOOK (debug builds only, hand run): run each account's client as the administrator.
const DEFEAT_CLIENT_IN_ADMIN: &str = "MELT_DEFEAT_ACCOUNT_CLIENT_IN_ADMIN";
/// DEFEAT HOOK (debug builds only): give the snapshot to the first `fastenv.accounts` entry, whatever account owns
/// the database service, so its tool jobs go to that account's server.
const DEFEAT_SNAPSHOT_FIRST_ACCOUNT: &str = "MELT_DEFEAT_SNAPSHOT_FIRST_ACCOUNT";

#[cfg(debug_assertions)]
fn seam(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

#[cfg(not(debug_assertions))]
fn seam(_name: &str) -> Option<String> {
    None
}

/// The commands that are not built for `fastenv.accounts`. Each is refused by name, with nothing changed.
pub(crate) fn not_built(spec: &Spec, sub: &str) -> Option<Report> {
    if spec.fastenv_accounts.is_empty() {
        return None;
    }
    match sub {
        "forget-job" | "backup-worker" => Some(refused(vec![format!(
            "melt deploy {sub} is not built for fastenv.accounts, where each workload account runs a fastenv server of its own"
        )])),
        _ => None,
    }
}

/// The account whose client runs the snapshot's tool jobs: the account of the snapshot's database service. `None`
/// for a spec with no snapshot, or one whose database service names no account, which the parse refuses.
pub(crate) fn snapshot_account(spec: &Spec) -> Option<u32> {
    let snap = spec.snapshot.as_ref()?;
    if seam(DEFEAT_SNAPSHOT_FIRST_ACCOUNT).is_some() {
        return spec.fastenv_accounts.first().map(|a| a.uid);
    }
    spec.services
        .iter()
        .find(|w| w.name == snap.service)?
        .account
}

/// The `fastenv.accounts` entry of the snapshot's account, with its index.
fn snapshot_owner(spec: &Spec) -> Result<(usize, &FastenvAccount), String> {
    let uid = snapshot_account(spec)
        .ok_or("this spec has no snapshot section, so it names no database to snapshot, back up or restore")?;
    spec.fastenv_accounts
        .iter()
        .enumerate()
        .find(|(_, a)| a.uid == uid)
        .ok_or_else(|| format!("the snapshot's account {uid} is no fastenv.accounts entry's uid"))
}

/// The UID and GID an account's client runs as.
fn runs_as(a: &FastenvAccount) -> (u32, u32) {
    if seam(AS_SELF).is_some() {
        // SAFETY: getuid and getgid have no preconditions.
        return unsafe { (libc::getuid(), libc::getgid()) };
    }
    (a.uid, a.gid)
}

/// The owner of `path`, not following a link. The test seam `seam_name` may name another.
fn owner(path: &Path, seam_name: &str) -> std::io::Result<u32> {
    if let Some(uid) = seam(seam_name).and_then(|v| v.parse().ok()) {
        return Ok(uid);
    }
    std::fs::symlink_metadata(path).map(|m| m.uid())
}

/// Each account's socket is a socket, and it and its directory are the account's. Another UID that owns either
/// could answer for the account's server, so the deploy refuses before any request is sent.
pub(crate) fn socket_refusals(spec: &Spec) -> Vec<String> {
    let mut out = Vec::new();
    if seam(DEFEAT_SKIP_OWNER).is_some() {
        return out;
    }
    for (i, a) in spec.fastenv_accounts.iter().enumerate() {
        let (uid, _) = runs_as(a);
        let socket = &a.conn.socket;
        let at = format!("fastenv.accounts[{i}].socket");
        match std::fs::symlink_metadata(socket) {
            Err(e) => {
                out.push(format!(
                    "{at}: no socket at {}: {e}. Start the account's fastenv server first",
                    socket.display()
                ));
                continue;
            }
            Ok(m) if !m.file_type().is_socket() => {
                out.push(format!("{at}: {} is not a socket", socket.display()));
                continue;
            }
            Ok(_) => {}
        }
        match owner(socket, SOCKET_OWNER) {
            Ok(o) if o == uid => {}
            Ok(o) => out.push(format!(
                "{at}: {} is owned by UID {o}, not by UID {uid}, the account's. Only the account's own fastenv server may answer for it",
                socket.display()
            )),
            Err(e) => out.push(format!("{at}: cannot read {}: {e}", socket.display())),
        }
        let dir = socket.parent().unwrap_or(Path::new("/"));
        match owner(dir, SOCKET_DIR_OWNER) {
            Ok(o) if o == uid => {}
            Ok(o) => out.push(format!(
                "{at}: its directory {} is owned by UID {o}, not by UID {uid}, the account's. Another account could put its own server's socket there",
                dir.display()
            )),
            Err(e) => out.push(format!("{at}: cannot read {}: {e}", dir.display())),
        }
    }
    out
}

/// Make each account's record directory, `<root>/native/accounts/<uid>/`, mode 0700 and the account's. The
/// directories above it get the search bit for others, so the account reaches its own directory and no other.
fn record_dirs(spec: &Spec) -> Result<(), String> {
    let native = spec.root.join("native");
    let base = native.join("accounts");
    std::fs::create_dir_all(&base).map_err(|e| format!("cannot create {}: {e}", base.display()))?;
    for d in [&spec.root, &native, &base] {
        let m = std::fs::metadata(d).map_err(|e| format!("cannot read {}: {e}", d.display()))?;
        let mode = m.permissions().mode() & 0o7777;
        if mode & 0o011 != 0o011 {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(mode | 0o011))
                .map_err(|e| format!("cannot let the accounts reach {}: {e}", d.display()))?;
        }
    }
    for a in &spec.fastenv_accounts {
        let (uid, gid) = runs_as(a);
        let dir = base.join(a.uid.to_string());
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot create {}: {e}", dir.display())),
        }
        // The mode first, while the directory is still the administrator's: it holds CAP_CHOWN but not CAP_FOWNER,
        // so once the directory is the account's only the account may change its mode. A directory a run before
        // already gave to the account, mode 0700, is left as it is.
        let m = std::fs::symlink_metadata(&dir)
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        if !m.is_dir() {
            return Err(format!("{} is not a directory", dir.display()));
        }
        if m.permissions().mode() & 0o7777 != 0o700 {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("cannot set the mode of {}: {e}", dir.display()))?;
        }
        if m.uid() != uid || m.gid() != gid {
            std::os::unix::fs::chown(&dir, Some(uid), Some(gid)).map_err(|e| {
                format!(
                    "cannot give {} to UID {uid}, the account's: {e}",
                    dir.display()
                )
            })?;
        }
    }
    Ok(())
}

/// The accounts in the run order: the account of each workload in `Spec::order`, once each.
fn in_order(spec: &Spec) -> Result<Vec<(usize, &FastenvAccount)>, String> {
    let mut out: Vec<(usize, &FastenvAccount)> = Vec::new();
    for step in spec.order()? {
        let w = match step {
            Step::Job(i) => &spec.jobs[i],
            Step::Service(i) => &spec.services[i],
        };
        let found = spec
            .fastenv_accounts
            .iter()
            .enumerate()
            .find(|(_, a)| Some(a.uid) == w.account);
        if let Some((i, a)) = found {
            if !out.iter().any(|(j, _)| *j == i) {
                out.push((i, a));
            }
        }
    }
    Ok(out)
}

fn header(i: usize, a: &FastenvAccount) -> String {
    format!(
        "account {} (fastenv.accounts[{i}], deployment {}):",
        a.uid, a.conn.deployment
    )
}

fn has_service(spec: &Spec, a: &FastenvAccount) -> bool {
    spec.services.iter().any(|w| w.account == Some(a.uid))
}

/// What one account's client reported.
struct Out {
    code: i32,
    lines: Vec<String>,
    /// `check` only: a service of the account changes.
    changes: bool,
    /// `snapshot` only: the label of the snapshot taken.
    label: Option<String>,
}

impl Out {
    fn error(line: String) -> Out {
        Out {
            code: 1,
            lines: vec![format!("error: {line}")],
            changes: false,
            label: None,
        }
    }
}

/// The administrator's decision for an account's jobs, as the child reads it.
fn jobs_arg(run_jobs: Option<bool>) -> &'static str {
    match run_jobs {
        None => "auto",
        Some(true) => "yes",
        Some(false) => "no",
    }
}

/// The binary that enrolls each account's client: `fastenv`, found on `PATH`.
const FASTENV: &str = "fastenv";

/// The first word of the one line `fastenv run-enrolled` prints on its standard output: the token's ID and expiry,
/// never the token.
const ENROLLED: &str = "token_id ";

/// Start the client of account `a` as that account, with the spec on its standard input.
///
/// A fastenv token is bound to the one process enrolled for it: its pid, start time, UID and cgroup (fastenv
/// `service-seam.md`, "The native deploy token, as implemented"). The client is a new process, so a token enrolled
/// for any other process is refused `token-audience-mismatch`. So the client runs under `fastenv run-enrolled
/// --wire-config <the account's operator file> --principal <principal> --out <token_file> --renew`, itself started
/// as the account: it holds the client before its first instruction, enrolls that pid through the account's own
/// operator socket, writes the token to `token_file`, then lets it run. The operator socket serves only the
/// server's own UID, so only the account can enroll its client.
fn spawn(
    spec: &Spec,
    a: &FastenvAccount,
    op: &str,
    run_jobs: Option<bool>,
    arg: Option<&str>,
    report: bool,
) -> Result<Child, String> {
    let (uid, gid) = runs_as(a);
    let exe = std::env::current_exe().map_err(|e| format!("cannot find the melt binary: {e}"))?;
    let TokenSource::File(token) = &a.conn.token else {
        return Err(format!(
            "account {}: its token source is not token_file, which fastenv run-enrolled writes",
            a.uid
        ));
    };
    let mut cmd = Command::new(FASTENV);
    cmd.arg("run-enrolled")
        .arg("--wire-config")
        .arg(&a.wire_config)
        .args(["--principal", &a.principal])
        .arg("--out")
        .arg(token)
        .args(["--renew", "--"])
        .arg(exe)
        .args(["deploy", CHILD, op, &a.uid.to_string(), jobs_arg(run_jobs)])
        .args(arg)
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(if report {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .stderr(Stdio::inherit());
    if seam(DEFEAT_CLIENT_IN_ADMIN).is_none() {
        melt_runtime::as_account(&mut cmd, uid, gid);
    }
    let mut child = cmd.spawn().map_err(|e| {
        format!(
            "the native client of account {} could not start as UID {uid}, GID {gid} under {FASTENV} run-enrolled: {e}",
            a.uid
        )
    })?;
    let mut stdin = child.stdin.take().expect("piped");
    let text = spec.source.clone();
    // A thread, so a child that writes before it has read all of its input never blocks the write.
    std::thread::spawn(move || {
        let _ = stdin.write_all(text.as_bytes());
    });
    Ok(child)
}

/// Run the client of account `a` for `op` and read its report.
fn run(spec: &Spec, a: &FastenvAccount, op: &str, run_jobs: Option<bool>) -> Out {
    run_arg(spec, a, op, run_jobs, None)
}

/// [`run`] with the op's one argument: a job name or a snapshot label.
fn run_arg(
    spec: &Spec,
    a: &FastenvAccount,
    op: &str,
    run_jobs: Option<bool>,
    arg: Option<&str>,
) -> Out {
    let child = match spawn(spec, a, op, run_jobs, arg, true) {
        Ok(c) => c,
        Err(e) => return Out::error(e),
    };
    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            return Out::error(format!(
                "the native client of account {} was lost: {e}",
                a.uid
            ))
        }
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines: Vec<String> = Vec::new();
    let mut result: Option<serde_json::Value> = None;
    for line in text.lines() {
        match line.strip_prefix(RESULT) {
            Some(json) => result = serde_json::from_str(json).ok(),
            None if line.starts_with(ENROLLED) => {}
            None => lines.push(line.to_string()),
        }
    }
    let Some(r) = result else {
        lines.push(format!(
            "error: the native client of account {} ended ({}) with no report",
            a.uid, output.status
        ));
        return Out {
            code: output.status.code().filter(|c| *c != 0).unwrap_or(1),
            lines,
            changes: false,
            label: None,
        };
    };
    let code = r["code"].as_i64().unwrap_or(1) as i32;
    lines.extend(
        r["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l.as_str().map(str::to_string)),
    );
    Out {
        code,
        lines,
        changes: r["changes"].as_bool().unwrap_or(false),
        label: r["label"].as_str().map(str::to_string),
    }
}

/// Every account's preflight, the service accounts first so the job accounts are told whether jobs run. In the run
/// order. Sends no mutation and writes no file.
fn check_all(spec: &Spec, order: &[(usize, &FastenvAccount)]) -> (Vec<Out>, bool) {
    let mut outs: Vec<Option<Out>> = order.iter().map(|_| None).collect();
    let mut any = false;
    for (k, (_, a)) in order.iter().enumerate() {
        if has_service(spec, a) {
            let out = run(spec, a, "check", None);
            any |= out.changes;
            outs[k] = Some(out);
        }
    }
    for (k, (_, a)) in order.iter().enumerate() {
        if outs[k].is_none() {
            outs[k] = Some(run(spec, a, "check", Some(any)));
        }
    }
    (outs.into_iter().map(|o| o.expect("filled")).collect(), any)
}

/// The jobs decision for account `a`: the default rule for an account with a service, else whether any account's
/// service changes.
fn run_jobs_for(spec: &Spec, a: &FastenvAccount, any: bool) -> Option<bool> {
    (!has_service(spec, a)).then_some(any)
}

/// `melt deploy` under `fastenv.accounts`.
pub(crate) fn deploy(spec: &Spec) -> Result<Report, String> {
    let order = match in_order(spec) {
        Ok(o) => o,
        Err(e) => return Ok(refused(vec![e])),
    };
    let sockets = socket_refusals(spec);
    if !sockets.is_empty() {
        return Ok(refused(sockets));
    }
    record_dirs(spec)?;
    // The brokers are the administrator's. Each workload's broker check, in its account's client, looks for them.
    let mut lines = match crate::deploy::pg_rotation::ensure(spec) {
        Ok(l) => l,
        Err(e) => return Ok(refused(vec![e])),
    };
    match crate::deploy::telemetry_readers::ensure(spec) {
        Ok(l) => lines.extend(l),
        Err(e) => return Ok(refused(vec![e])),
    }
    let (checks, any) = check_all(spec, &order);
    if checks.iter().any(|o| o.code != 0) {
        let code = checks.iter().map(|o| o.code).max().unwrap_or(2);
        for ((i, a), out) in order.iter().zip(&checks) {
            if out.code != 0 {
                lines.push(header(*i, a));
                lines.extend(
                    out.lines
                        .iter()
                        .filter(|l| *l != "nothing was changed")
                        .cloned(),
                );
            }
        }
        lines.push("nothing was changed".into());
        return Ok(Report { code, lines });
    }
    let mut taken: Option<String> = None;
    for ((i, a), check) in order.iter().zip(&checks) {
        if taken.is_none() {
            if let Some(job) = guarded_job_that_runs(spec, a, check) {
                let (k, owner) = snapshot_owner(spec)?;
                let out = run_arg(spec, owner, "snapshot", None, Some(job));
                lines.push(header(k, owner));
                lines.extend(out.lines);
                if out.code != 0 || out.label.is_none() {
                    lines.push(format!(
                        "account {}: the deploy stopped here, before job {job}, because the snapshot before it was not taken. The accounts before it keep what they did, and the accounts from it on were not deployed",
                        a.uid
                    ));
                    return Ok(Report {
                        code: out.code.max(1),
                        lines,
                    });
                }
                taken = out.label;
            }
        }
        let out = run(spec, a, "deploy", run_jobs_for(spec, a, any));
        lines.push(header(*i, a));
        lines.extend(out.lines);
        if out.code != 0 {
            lines.push(format!(
                "account {}: the deploy stopped here. The accounts before it keep what they did, and the accounts after it were not deployed",
                a.uid
            ));
            // A failed run, not a refused one, after the administrator's snapshot: the database comes back to it,
            // as a failed guarded job's run does on one server.
            if let (1, Some(label)) = (out.code, &taken) {
                let (_, restored) = restore_everywhere(spec, label, &order);
                lines.extend(restored);
            }
            return Ok(Report {
                code: out.code,
                lines,
            });
        }
    }
    Ok(Report { code: 0, lines })
}

/// The guarded job of account `a` that runs in this deploy and whose snapshot the administrator takes first: a job
/// the snapshot's `before` names, of an account other than the snapshot's own (whose client takes it itself), that
/// the account's preflight plans to run.
fn guarded_job_that_runs<'s>(spec: &'s Spec, a: &FastenvAccount, check: &Out) -> Option<&'s str> {
    let snap = spec.snapshot.as_ref()?;
    if snapshot_account(spec) == Some(a.uid) {
        return None;
    }
    snap.before
        .iter()
        .filter(|job| {
            spec.jobs
                .iter()
                .any(|w| &w.name == *job && w.account == Some(a.uid))
        })
        .find(|job| {
            check.lines.iter().any(|l| {
                l.starts_with(&format!("job {job}: create "))
                    || l.starts_with(&format!("job {job}: replace "))
            })
        })
        .map(String::as_str)
}

/// Restore snapshot `label` in the client of the snapshot's account, which restarts that account's other services,
/// then have every other account's client restart its running services. The highest exit code and the lines.
fn restore_everywhere(
    spec: &Spec,
    label: &str,
    order: &[(usize, &FastenvAccount)],
) -> (i32, Vec<String>) {
    let (k, owner) = match snapshot_owner(spec) {
        Ok(o) => o,
        Err(e) => {
            return (
                2,
                vec![format!("refused: {e}"), "nothing was changed".into()],
            )
        }
    };
    let out = run_arg(spec, owner, "restore", None, Some(label));
    let mut code = out.code;
    let mut lines = vec![header(k, owner)];
    lines.extend(out.lines);
    if code != 0 {
        return (code, lines);
    }
    for (i, a) in order.iter().filter(|(_, a)| a.uid != owner.uid) {
        let out = run_arg(spec, a, "restarted", None, Some(label));
        code = code.max(out.code);
        if !out.lines.is_empty() {
            lines.push(header(*i, a));
            lines.extend(out.lines);
        }
    }
    (code, lines)
}

/// `melt deploy restore <spec> <label>` under `fastenv.accounts`: the restore runs in the client of the account that
/// owns the database service, and every other account's client restarts its running services. The caller holds the
/// deploy lock, shared.
pub(crate) fn restore(spec: &Spec, label: &str) -> Result<Report, String> {
    let order = match in_order(spec) {
        Ok(o) => o,
        Err(e) => return Ok(refused(vec![e])),
    };
    snapshot_owner(spec)?;
    let sockets = socket_refusals(spec);
    if !sockets.is_empty() {
        return Ok(refused(sockets));
    }
    record_dirs(spec)?;
    let (code, lines) = restore_everywhere(spec, label, &order);
    Ok(Report { code, lines })
}

/// `melt deploy backup <spec>` under `fastenv.accounts`: one backup now, in the client of the account that owns the
/// database service, whose server runs its tool jobs.
pub(crate) fn backup(spec: &Spec) -> Result<Report, String> {
    let (k, owner) = snapshot_owner(spec)?;
    let sockets = socket_refusals(spec);
    if !sockets.is_empty() {
        return Ok(refused(sockets));
    }
    record_dirs(spec)?;
    let out = run(spec, owner, "backup", None);
    let mut lines = vec![header(k, owner)];
    lines.extend(out.lines);
    Ok(Report {
        code: out.code,
        lines,
    })
}

/// `melt deploy plan` under `fastenv.accounts`: every account's preflight, one block per account. It sends no
/// mutation and writes no file.
pub(crate) fn plan(spec: &Spec, reach: Reach) -> Result<Report, String> {
    if reach == Reach::Apply {
        return deploy(spec);
    }
    let order = match in_order(spec) {
        Ok(o) => o,
        Err(e) => return Ok(refused(vec![e])),
    };
    let sockets = socket_refusals(spec);
    if !sockets.is_empty() {
        return Ok(refused(sockets));
    }
    let mut creds = Vec::new();
    if seam(CREDENTIALS).is_some() {
        for (_, a) in &order {
            let out = run(spec, a, "credentials", None);
            creds.extend(
                out.lines
                    .iter()
                    .map(|l| format!("account {} credentials: {l}", a.uid)),
            );
        }
    }
    let (checks, _) = check_all(spec, &order);
    let code = checks.iter().map(|o| o.code).max().unwrap_or(0);
    let mut lines = vec![format!(
        "plan for release {} on the native provider fastenv, one fastenv server per workload account. Nothing was changed.",
        spec.release
    )];
    lines.append(&mut creds);
    for ((i, a), out) in order.iter().zip(checks) {
        lines.push(header(*i, a));
        let skip = usize::from(out.code == 0 && !out.lines.is_empty());
        lines.extend(out.lines.into_iter().skip(skip));
    }
    Ok(Report { code, lines })
}

/// `melt deploy status` under `fastenv.accounts`: each account's services, as its own server observes them.
pub(crate) fn status(spec: &Spec) -> Result<Vec<String>, String> {
    let order = in_order(spec)?;
    let sockets = socket_refusals(spec);
    if !sockets.is_empty() {
        return Err(sockets.join("; "));
    }
    let mut lines = Vec::new();
    for (i, a) in &order {
        let out = run(spec, a, "status", None);
        lines.push(header(*i, a));
        lines.extend(out.lines);
    }
    Ok(lines)
}

/// `melt deploy stop` under `fastenv.accounts`: each account's client stops its account's workloads, in the reverse
/// run order. Then the administrator stops the brokers. The caller holds the deploy lock.
pub(crate) fn stop(spec: &Spec) -> Result<Report, String> {
    let order = match in_order(spec) {
        Ok(o) => o,
        Err(e) => return Ok(refused(vec![e])),
    };
    let sockets = socket_refusals(spec);
    if !sockets.is_empty() {
        return Ok(refused(sockets));
    }
    record_dirs(spec)?;
    let mut code = 0;
    let mut lines = Vec::new();
    for (i, a) in order.iter().rev() {
        let out = run(spec, a, "stop", None);
        code = code.max(out.code);
        lines.push(header(*i, a));
        lines.extend(out.lines);
    }
    match crate::deploy::pg_rotation::stop(spec) {
        Ok(l) => lines.extend(l),
        Err(e) => {
            code = code.max(1);
            lines.push(format!("could not stop: {e}"));
        }
    }
    Ok(Report { code, lines })
}

/// `melt deploy scheduler` under `fastenv.accounts`: the scheduler loop of each account's scaled services runs in
/// that account's client, so the scheduler and the server it drives share one UID per account. It returns when every
/// account's loop has returned.
pub(crate) fn scheduler(spec: &Spec) -> Result<Report, String> {
    let order = match in_order(spec) {
        Ok(o) => o,
        Err(e) => return Ok(refused(vec![e])),
    };
    let scaled: Vec<&(usize, &FastenvAccount)> = order
        .iter()
        .filter(|(_, a)| {
            spec.services
                .iter()
                .any(|w| w.account == Some(a.uid) && w.native.scale.is_some())
        })
        .collect();
    if scaled.is_empty() {
        return Ok(Report {
            code: 2,
            lines: vec![
                "refused: this spec has no service that sets scale, so there is no scheduler loop to run".into(),
                "no scheduler loop was started".into(),
            ],
        });
    }
    let sockets = socket_refusals(spec);
    if !sockets.is_empty() {
        return Ok(refused(sockets));
    }
    record_dirs(spec)?;
    let mut running = Vec::new();
    let mut lines = Vec::new();
    let mut code = 0;
    for (i, a) in scaled {
        match spawn(spec, a, "scheduler", None, None, false) {
            Ok(c) => running.push((*i, *a, c)),
            Err(e) => {
                code = 1;
                lines.push(header(*i, a));
                lines.push(format!("error: {e}"));
            }
        }
    }
    for (i, a, mut c) in running {
        let status = c.wait().map_err(|e| e.to_string());
        let exit = status.as_ref().ok().and_then(|s| s.code()).unwrap_or(1);
        if exit != 0 && code == 0 {
            code = exit;
        }
        lines.push(header(i, a));
        lines.push(format!("the scheduler loop ended with exit {exit}"));
    }
    Ok(Report { code, lines })
}

/// The lines of this process's `/proc/self/status` that say what it may do: its ids, groups, capabilities and
/// `no_new_privs`.
fn credentials() -> Report {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let keys = [
        "Uid",
        "Gid",
        "Groups",
        "CapEff",
        "CapPrm",
        "CapAmb",
        "NoNewPrivs",
    ];
    let lines = status
        .lines()
        .filter(|l| keys.iter().any(|k| l.split(':').next() == Some(*k)))
        .map(|l| l.replace('\t', " "))
        .collect();
    Report { code: 0, lines }
}

/// `melt deploy account-child <op> <uid> <auto|yes|no>`: the native client of one workload account, run as that
/// account by [`spawn`]. It reads the spec on its standard input and prints its report as one line.
pub(crate) fn child(args: &[String]) -> Result<(i32, String), String> {
    let usage = || {
        format!("usage: melt deploy {CHILD} <check|deploy|status|stop|scheduler|credentials|backup> <uid> <auto|yes|no>, or <snapshot <job>|restore <label>|restarted <label>> <uid> <auto|yes|no> <arg>, with the spec on standard input. melt deploy starts it for each fastenv.accounts entry")
    };
    let (op, uid, jobs, arg) = match args {
        [op, uid, jobs] => (op, uid, jobs, None),
        [op, uid, jobs, arg] => (op, uid, jobs, Some(arg.as_str())),
        _ => return Err(usage()),
    };
    let uid: u32 = uid.parse().map_err(|_| usage())?;
    let run_jobs = match jobs.as_str() {
        "auto" => None,
        "yes" => Some(true),
        "no" => Some(false),
        _ => return Err(usage()),
    };
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| format!("cannot read the spec on standard input: {e}"))?;
    let spec = Spec::parse(&text)?;
    let sub = spec
        .for_account(uid)
        .ok_or_else(|| format!("fastenv.accounts names no account {uid}"))?;
    // A refusal before anything is touched is an `Err` of a restore or a backup, which the command reports as exit 2.
    let refusal = |e: String| {
        Ok((
            Report {
                code: 2,
                lines: vec![format!("refused: {e}"), "nothing was changed".into()],
            },
            false,
        ))
    };
    let mut label: Option<String> = None;
    let result: Result<(Report, bool), String> = match (op.as_str(), arg) {
        ("snapshot", Some(job)) => match super::snapshot_before(&sub, job) {
            Ok((r, l)) => {
                label = Some(l);
                Ok((r, false))
            }
            Err(e) => Err(format!("the snapshot before job {job} was not taken: {e}")),
        },
        ("restore", Some(l)) => super::restore(&sub, l).map(|r| (r, false)).or_else(refusal),
        ("restarted", Some(l)) => {
            super::restart_after_restore_elsewhere(&sub, &spec, l).map(|r| (r, false))
        }
        ("backup", None) => super::backup(&sub).map(|r| (r, false)).or_else(refusal),
        (_, Some(_)) => return Err(usage()),
        (op, None) => match op {
            "check" => plan_one(&sub, Reach::ReadOnly, NativeDefeat::None, run_jobs),
            "deploy" => deploy_one(&sub, run_jobs).map(|r| (r, false)),
            "status" => status_one(&sub).map(|lines| (Report { code: 0, lines }, false)),
            // The account's spec names one server, so this is the one-server stop.
            "stop" => stop_one(&sub).map(|r| (r, false)),
            "credentials" => Ok((credentials(), false)),
            "scheduler" => {
                // Its loop events go to the standard output the administrator's process shares.
                let r = crate::scheduler_wiring::scheduler(&sub)?;
                return Ok((r.code, r.lines.join("\n") + "\n"));
            }
            _ => return Err(usage()),
        },
    };
    let (report, changes) = result.unwrap_or_else(|e| {
        (
            Report {
                code: 1,
                lines: vec![format!("error: {e}")],
            },
            false,
        )
    });
    let json = serde_json::json!({
        "code": report.code,
        "lines": report.lines,
        "changes": changes,
        "label": label,
    });
    Ok((report.code, format!("{RESULT}{json}\n")))
}
