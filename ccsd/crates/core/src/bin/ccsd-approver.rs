//! `ccsd-approver`: the approver's command (ADR 0001, milestone M3).
//!
//! ```text
//! ccsd-approver keygen --id ID --key FILE
//! ccsd-approver roster --store HEX32 --epoch N --threshold M
//!     --entry ID:PUBKEY_HEX130 [--entry ...] [--revoked ID ...] --out FILE
//! ccsd-approver show --request FILE --payload FILE [--current-payload FILE]
//! ccsd-approver sign --id ID --key FILE --request FILE --payload FILE
//!     [--current-payload FILE] --out FILE [--yes]
//! ccsd-approver bundle --request FILE --payload FILE --sig FILE ... --out FILE
//! ccsd-approver fetch --socket PATH --out-dir DIR
//! ccsd-approver fetch-roster --socket PATH --out FILE
//! ```
//!
//! Every command but `fetch` and `fetch-roster` reads and writes files and
//! never opens core's socket, so an approver key never has to sit on the core
//! host. `fetch` reads the pending requests from core's socket (wire types
//! 119 and 120) and writes `OPID.request` and `OPID.payload` (mode 0600, never
//! overwriting) into `--out-dir`, ready for `show` and `sign`. `fetch-roster`
//! writes the canonical roster. Core takes both only from an `--admin` UID, as
//! the caller's kernel identity. The key is never read or sent by either. `keygen` writes a software key (mode
//! 0600, never overwriting) and prints the public key for the roster. `show`
//! verifies that the payload hashes to the signed digest and prints every
//! security-relevant field, and for a policy payload the canonical rules and
//! a rule-level difference from `--current-payload`. `sign` does the same,
//! refuses a payload that does not match, an expired window and a request
//! whose action it does not know, then asks for `yes` on standard input
//! before it signs (`--yes` skips the question for a scripted test). `bundle`
//! joins the request, the payload and the signature files.
//!
//! This is the SOFTWARE approver. A hardware module is a later adapter behind
//! `ccsd_core::approval::Approver`. Nothing here claims hardware.

use std::io::{BufRead, Write};
use std::process::ExitCode;

use ccsd_core::approval::{
    render_request, ApprovalRequest, ApprovalSig, Approver, ApproverTier, Bundle, Roster,
    RosterEntry, SoftwareApprover,
};
use ccsd_core::policy::{Mode, Policy};

const USAGE: &str = "usage:
  ccsd-approver keygen --id ID --key FILE
  ccsd-approver roster --store HEX32 --epoch N --threshold M --entry ID:PUBKEY_HEX [--entry ...] [--revoked ID ...] --out FILE
  ccsd-approver show --request FILE --payload FILE [--current-payload FILE]
  ccsd-approver sign --id ID --key FILE --request FILE --payload FILE [--current-payload FILE] --out FILE [--yes]
  ccsd-approver bundle --request FILE --payload FILE --sig FILE [--sig FILE ...] --out FILE
  ccsd-approver fetch --socket PATH --out-dir DIR
  ccsd-approver fetch-roster --socket PATH --out FILE";

enum Failure {
    Usage(String),
    Fail(String),
}

use Failure::{Fail, Usage};

struct Args(Vec<String>);

impl Args {
    fn one(&self, flag: &str) -> Result<String, Failure> {
        let all = self.all(flag);
        match all.len() {
            1 => Ok(all[0].clone()),
            0 => Err(Usage(format!("missing {flag}"))),
            _ => Err(Usage(format!("{flag} given more than once"))),
        }
    }

    fn all(&self, flag: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.0.len() {
            if self.0[i] == flag {
                if let Some(v) = self.0.get(i + 1) {
                    out.push(v.clone());
                }
                i += 1;
            }
            i += 1;
        }
        out
    }

    fn has(&self, flag: &str) -> bool {
        self.0.iter().any(|a| a == flag)
    }

    fn opt(&self, flag: &str) -> Option<String> {
        self.all(flag).into_iter().next()
    }
}

fn read(path: &str) -> Result<Vec<u8>, Failure> {
    std::fs::read(path).map_err(|e| Fail(format!("cannot read {path}: {e}")))
}

fn write_new(path: &str, bytes: &[u8]) -> Result<(), Failure> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Fail(format!("cannot create {path}: {e}")))?;
    f.write_all(bytes)
        .and_then(|_| f.sync_all())
        .map_err(|e| Fail(format!("cannot write {path}: {e}")))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn fault<T>(r: Result<T, ccsd_core::approval::ApprovalFault>) -> Result<T, Failure> {
    r.map_err(|e| Fail(format!("refused: {e:?}")))
}

fn describe_policy(payload: &[u8], current: Option<&[u8]>) -> String {
    let Ok(p) = Policy::decode(payload) else {
        return "payload: not a canonical policy\n".to_string();
    };
    let mut s = format!(
        "policy: epoch {} roster_epoch {} mode {}\n",
        p.policy_epoch,
        p.roster_epoch,
        if p.mode == Mode::Team {
            "team"
        } else {
            "development"
        }
    );
    for r in &p.rules {
        s.push_str(&format!("  rule {} {:?}\n", r.id, r));
    }
    if let Some(cur) = current.and_then(|c| Policy::decode(c).ok()) {
        for r in &p.rules {
            match cur.rules.iter().find(|c| c.id == r.id) {
                None => s.push_str(&format!("  diff: + rule {}\n", r.id)),
                Some(c) if c != r => s.push_str(&format!("  diff: ~ rule {}\n", r.id)),
                Some(_) => {}
            }
        }
        for c in &cur.rules {
            if !p.rules.iter().any(|r| r.id == c.id) {
                s.push_str(&format!("  diff: - rule {}\n", c.id));
            }
        }
    }
    s
}

fn view(
    request: &ApprovalRequest,
    payload: &[u8],
    current: Option<&[u8]>,
) -> Result<String, Failure> {
    let mut s = fault(render_request(request, payload))?;
    match request.action {
        ccsd_core::approval::ApprovalAction::PolicyApply => {
            s.push_str(&describe_policy(payload, current));
        }
        ccsd_core::approval::ApprovalAction::RosterChange => match Roster::decode(payload) {
            Ok(r) => {
                s.push_str(&format!(
                    "roster: epoch {} threshold {} of {}\n",
                    r.epoch,
                    r.threshold,
                    r.entries.len()
                ));
                for e in &r.entries {
                    s.push_str(&format!(
                        "  approver {} key {} {}\n",
                        e.id,
                        hex::encode(e.public_key),
                        if e.revoked { "REVOKED" } else { "active" }
                    ));
                }
            }
            Err(e) => s.push_str(&format!("roster: refused {e:?}\n")),
        },
        // A sync export (ADR 0041): the target store, its incarnation, the
        // recipient key hash and every path and version it lets leave.
        ccsd_core::approval::ApprovalAction::Export if !payload.is_empty() => {
            match ccsd_core::runtime::decode_sync_approval_payload(payload) {
                Some((store, incarnation, rows)) => {
                    s.push_str(&format!(
                        "sync export: target store {} incarnation {} recipient_key_hash {}\n",
                        hex::encode(store),
                        incarnation,
                        request
                            .recipient_key_hash
                            .map(hex::encode)
                            .unwrap_or_default()
                    ));
                    s.push_str(&format!("sync export: {} paths\n", rows.len()));
                    for (path, version) in &rows {
                        s.push_str(&format!("  path {path} version {version}\n"));
                    }
                }
                None => s.push_str("sync export: refused, the payload does not decode\n"),
            }
        }
        ccsd_core::approval::ApprovalAction::IncidentClear => {
            match ccsd_core::runtime::describe_incident_clear_payload(payload) {
                Ok(text) => s.push_str(&text),
                Err(e) => s.push_str(&format!("incident clear: refused {e:?}\n")),
            }
        }
        ccsd_core::approval::ApprovalAction::SealMigrate
        | ccsd_core::approval::ApprovalAction::SealRetire => {
            match ccsd_core::runtime::describe_seal_payload(payload) {
                Ok(text) => s.push_str(&text),
                Err(e) => s.push_str(&format!("seal step: refused {e:?}\n")),
            }
        }
        _ => {}
    }
    Ok(s)
}

/// What `sign` refuses to put a key to: an action core does not execute, a
/// payload that does not decode as that action's schema, and a supplied
/// current policy that is not the state the request is bound to.
fn payload_signable(
    request: &ApprovalRequest,
    payload: &[u8],
    current: Option<&[u8]>,
) -> Result<(), Failure> {
    use ccsd_core::approval::{hash, ApprovalAction as A};
    match request.action {
        A::PolicyApply => {
            fault(
                Policy::decode(payload)
                    .map(|_| ())
                    .map_err(|_| ccsd_core::approval::ApprovalFault::BadPayload),
            )?;
            match current {
                Some(c) if hash(c) != request.expected_base_hash => {
                    return Err(Fail(
                        "refused: --current-payload is not the policy this request is bound to"
                            .into(),
                    ))
                }
                None => eprintln!(
                    "warning: no --current-payload, so no difference from the current policy is shown"
                ),
                _ => {}
            }
            Ok(())
        }
        A::RosterChange => fault(Roster::decode(payload).map(|_| ())),
        // A single-path Export has no payload. A sync export (ADR 0041) has
        // the canonical (target store, incarnation, path and version list).
        A::Export => {
            if payload.is_empty()
                || ccsd_core::runtime::decode_sync_approval_payload(payload).is_some()
            {
                Ok(())
            } else {
                fault(Err(ccsd_core::approval::ApprovalFault::BadPayload))
            }
        }
        // A seal step (ADR 0029): the payload must be core's schema, and the
        // approver reads the step it signs in `show` first.
        A::SealMigrate | A::SealRetire => {
            fault(ccsd_core::runtime::describe_seal_payload(payload).map(|_| ()))
        }
        // A clear of incident blocks (ADR 0010), the same way.
        A::IncidentClear => {
            fault(ccsd_core::runtime::describe_incident_clear_payload(payload).map(|_| ()))
        }
        _ => fault(Err(ccsd_core::approval::ApprovalFault::UnsupportedAction)),
    }
}

fn run(args: Vec<String>) -> Result<(), Failure> {
    let Some(cmd) = args.first().cloned() else {
        return Err(Usage("no command".into()));
    };
    let a = Args(args[1..].to_vec());
    match cmd.as_str() {
        "keygen" => {
            let id = a.one("--id")?;
            let key = a.one("--key")?;
            let me = fault(SoftwareApprover::generate(&id))?;
            me.save(std::path::Path::new(&key))
                .map_err(|e| Fail(format!("cannot create {key}: {e}")))?;
            println!("{id}:{}", hex::encode(me.public_key()));
            println!("tier=software");
            Ok(())
        }
        "roster" => {
            let store = hex::decode(a.one("--store")?)
                .ok()
                .and_then(|b| <[u8; 16]>::try_from(b).ok())
                .ok_or(Usage("--store must be 32 hex characters".into()))?;
            let epoch: u64 = a
                .one("--epoch")?
                .parse()
                .map_err(|_| Usage("--epoch must be a number".into()))?;
            let threshold: u8 = a
                .one("--threshold")?
                .parse()
                .map_err(|_| Usage("--threshold must be a number".into()))?;
            let revoked = a.all("--revoked");
            let mut entries = Vec::new();
            for e in a.all("--entry") {
                // The key is hex and has no colon, so the LAST colon splits:
                // an id may hold one (`uid:1000`, the id core binds for a requester).
                let (id, pk) = e
                    .rsplit_once(':')
                    .ok_or(Usage("--entry is ID:PUBKEY_HEX".into()))?;
                let public_key = hex::decode(pk)
                    .ok()
                    .and_then(|b| <[u8; 65]>::try_from(b).ok())
                    .ok_or(Usage("a public key is 130 hex characters".into()))?;
                entries.push(RosterEntry {
                    id: id.to_string(),
                    public_key,
                    tier: ApproverTier::Software,
                    revoked: revoked.iter().any(|r| r == id),
                });
            }
            entries.sort_by(|x, y| x.id.cmp(&y.id));
            let roster = Roster {
                store_id: store,
                epoch,
                threshold,
                entries,
            };
            fault(roster.validate())?;
            write_new(&a.one("--out")?, &roster.encode())?;
            println!("roster epoch {epoch} threshold {threshold}");
            println!("hash={}", hex::encode(roster.hash()));
            Ok(())
        }
        "show" => {
            let req = fault(ApprovalRequest::decode(&read(&a.one("--request")?)?))?;
            let payload = read(&a.one("--payload")?)?;
            let current = a.opt("--current-payload").map(|p| read(&p)).transpose()?;
            print!("{}", view(&req, &payload, current.as_deref())?);
            Ok(())
        }
        "sign" => {
            let id = a.one("--id")?;
            let me = fault(SoftwareApprover::load(
                &id,
                std::path::Path::new(&a.one("--key")?),
            ))?;
            let req_bytes = read(&a.one("--request")?)?;
            let req = fault(ApprovalRequest::decode(&req_bytes))?;
            let payload = read(&a.one("--payload")?)?;
            // The payload must hash to the signed digest before anything is
            // shown as signable. The window is checked against this clock.
            let current = a.opt("--current-payload").map(|p| read(&p)).transpose()?;
            let shown = view(&req, &payload, current.as_deref())?;
            fault(ccsd_core::approval::check_window(&req, now()))?;
            payload_signable(&req, &payload, current.as_deref())?;
            print!("{shown}");
            if !a.has("--yes") {
                eprint!("sign this request as {id}? type yes: ");
                let mut line = String::new();
                std::io::stdin()
                    .lock()
                    .read_line(&mut line)
                    .map_err(|e| Fail(format!("cannot read the answer: {e}")))?;
                if line.trim() != "yes" {
                    return Err(Fail("not signed".into()));
                }
            }
            let sig = fault(me.approve(&req))?;
            write_new(&a.one("--out")?, &sig.encode())?;
            println!("signed as {id} tier=software");
            Ok(())
        }
        "fetch" => {
            let client = ccsd_core::provider_client::ProviderClient::new(a.one("--socket")?);
            let dir = a.one("--out-dir")?;
            let items = client
                .team_pending()
                .map_err(|e| Fail(ccsd_core::team_client::wire_text("fetch", e)))?;
            for (i, p) in items.iter().enumerate() {
                if i > 0 {
                    println!();
                }
                for line in ccsd_core::team_client::write_request_files(
                    std::path::Path::new(&dir),
                    &p.request,
                    &p.payload,
                )
                .map_err(Fail)?
                {
                    println!("{line}");
                }
            }
            println!("pending {}", items.len());
            Ok(())
        }
        "fetch-roster" => {
            let client = ccsd_core::provider_client::ProviderClient::new(a.one("--socket")?);
            let out = a.one("--out")?;
            match client
                .team_roster()
                .map_err(|e| Fail(ccsd_core::team_client::wire_text("fetch-roster", e)))?
            {
                None => Err(Fail("no roster is enrolled".into())),
                Some(bytes) => {
                    let r = fault(Roster::decode(&bytes))?;
                    write_new(&out, &bytes)?;
                    print!("{}", ccsd_core::team_client::display_roster(&r));
                    Ok(())
                }
            }
        }
        "bundle" => {
            let request = read(&a.one("--request")?)?;
            fault(ApprovalRequest::decode(&request))?;
            let payload = read(&a.one("--payload")?)?;
            let mut sigs = Vec::new();
            for f in a.all("--sig") {
                sigs.push(fault(ApprovalSig::decode(&read(&f)?))?);
            }
            let bundle = Bundle {
                request,
                payload,
                sigs,
            };
            write_new(&a.one("--out")?, &bundle.encode())?;
            println!("bundle of {} signatures", bundle.sigs.len());
            Ok(())
        }
        other => Err(Usage(format!("unknown command {other}"))),
    }
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Usage(e)) => {
            eprintln!("ccsd-approver: {e}\n{USAGE}");
            ExitCode::from(2)
        }
        Err(Fail(e)) => {
            eprintln!("ccsd-approver: {e}");
            ExitCode::FAILURE
        }
    }
}
