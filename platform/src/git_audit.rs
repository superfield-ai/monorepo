//! The audit record for every Git push and fetch (`platform/docs/architecture.md`, "Git audit records").
//!
//! Records go through melt-data's audit log. Each push and each fetch writes two rows. The attempt row is
//! written before the backend runs. If it cannot be written, the worker refuses the request and runs
//! nothing. The outcome row is written once the backend is done, before the answer ends. A push's answer
//! is held back whole until its outcome row is written, so a client never hears of a push that left no
//! outcome. A fetch's pack streams, and only its end waits for the outcome row. An attempt row with no
//! outcome row means the outcome was lost. It reads as unknown, never as success. A request the worker
//! refuses writes one denied row. That holds for the ref advertisement too, since the Git client stops
//! there when it is refused.
//!
//! The worker reads ahead in the request to find what it asks for: the ref updates of a push, or the
//! objects a fetch wants. It reads the push's own report to learn which updates the repository took.
//! Git's pkt-line framing is decoded by `gix-packetline`.

use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use gix_packetline::decode::{streaming, Stream};
use gix_packetline::{BandRef, PacketLineRef};
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_data::audit::AuditLog;
use melt_quic::RecvStream;
use serde_json::{json, Value};

/// The `resource_type` of every Git audit row. The `resource_id` is `owner/name`.
pub const RESOURCE_TYPE: &str = "git_repository";

/// How far the worker reads ahead in a request to find its ref updates or wants.
const MAX_PREFIX: usize = 1 << 20;

/// The most of a push's answer the worker holds back while it writes the outcome row.
pub const MAX_PUSH_REPLY: usize = 8 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Push,
    Fetch,
}

/// Which request of an operation this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The ref advertisement, `GET info/refs?service=...`, which every push and fetch sends first. It moves no
    /// objects, so it is recorded only when the worker refuses it.
    Advertisement,
    /// The pack request, `POST git-receive-pack` or `POST git-upload-pack`. It is the operation itself.
    Pack,
}

impl Op {
    /// The operation a Git request belongs to, which step of it the request is, and its `owner/name`.
    fn of(method: &str, path: &str, query: &str) -> Option<(Op, Step, String)> {
        let mut parts = path.strip_prefix('/')?.splitn(3, '/');
        let (owner, repo_git, endpoint) = (parts.next()?, parts.next()?, parts.next()?);
        let service = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("service="))
            .unwrap_or("");
        let (op, step) = match (method, endpoint, service) {
            ("POST", "git-receive-pack", _) => (Op::Push, Step::Pack),
            ("POST", "git-upload-pack", _) => (Op::Fetch, Step::Pack),
            ("GET", "info/refs", "git-receive-pack") => (Op::Push, Step::Advertisement),
            ("GET", "info/refs", "git-upload-pack") => (Op::Fetch, Step::Advertisement),
            _ => return None,
        };
        let name = repo_git.strip_suffix(".git")?;
        let valid = crate::wire::valid_component;
        (valid(owner) && valid(name)).then(|| (op, step, format!("{owner}/{name}")))
    }

    fn name(self) -> &'static str {
        match self {
            Op::Push => "push",
            Op::Fetch => "fetch",
        }
    }

    fn action(self) -> &'static str {
        match self {
            Op::Push => "git.push",
            Op::Fetch => "git.fetch",
        }
    }

    fn attempt_action(self) -> &'static str {
        match self {
            Op::Push => "git.push.attempt",
            Op::Fetch => "git.fetch.attempt",
        }
    }
}

/// One ref update a push asks for. A SHA of all zeros is Git's "no object": a create has a zero `old`, and a
/// delete has a zero `new`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RefUpdate {
    name: String,
    old: String,
    new: String,
}

/// What the worker read from the head of a request.
#[derive(Debug, Default, PartialEq, Eq)]
struct Asked {
    updates: Vec<RefUpdate>,
    wants: Vec<String>,
    /// Whether the push asked for its report inside side-band channel 1.
    sideband: bool,
    /// Set when the list could not be read to its end, so it may be incomplete.
    partial: bool,
    /// A protocol v2 `command=ls-refs` request. It lists refs and moves no objects.
    ls_refs: bool,
}

/// The most an edge refusal waits for its audit row. A slow audit store never holds a refusal longer.
pub const EDGE_WRITE_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The `action` of a row the edge writes for a request it refused.
pub const EDGE_ACTION: &str = "edge.refused";

/// The edge refused a request with `status` before the worker saw it. Write one denied row naming the
/// presented principal (`None` when no valid credential came with the request), the route, and the reason.
/// The answer is a refusal either way. The write is bounded by [`EDGE_WRITE_LIMIT`], and a failed or late
/// write is logged and changes nothing.
pub async fn edge_refused(
    log: &Arc<AuditLog>,
    method: &str,
    path: &str,
    query: &str,
    principal: Option<&str>,
    status: u16,
    reason: &str,
) {
    let git = path
        .strip_prefix("/git")
        .and_then(|p| Op::of(method, p, query));
    let (resource_type, resource_id) = match &git {
        Some((_, _, repository)) => (RESOURCE_TYPE, repository.clone()),
        None => ("api_route", path.to_string()),
    };
    let actor_id = principal.unwrap_or("anonymous").to_string();
    let entry = AuditEntry {
        action: EDGE_ACTION.to_string(),
        actor_kind: if actor_id.starts_with("agent:") {
            ActorKind::Agent
        } else {
            ActorKind::User
        },
        actor_id,
        resource_type: resource_type.to_string(),
        resource_id,
        result: AuditResult::Denied,
        justification: None,
        on_behalf_of: None,
    };
    let detail = json!({
        "operation": git.as_ref().map_or("api", |(op, _, _)| op.name()),
        "method": method,
        "route": path,
        "reason": reason,
        "principal": principal,
        "outcome": "refused",
        "http_status": status,
    });
    let log = log.clone();
    let write = tokio::task::spawn_blocking(move || log.record_with_detail(&entry, Some(&detail)));
    match tokio::time::timeout(EDGE_WRITE_LIMIT, write).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => eprintln!("git audit: an edge refusal of {method} {path} was not recorded: {e}"),
        Ok(Err(e)) => eprintln!("git audit: an edge refusal of {method} {path} was not recorded: {e}"),
        Err(_) => eprintln!(
            "git audit: an edge refusal of {method} {path} was not recorded within {EDGE_WRITE_LIMIT:?}"
        ),
    }
}

/// The audit of one Git request. It does nothing when the server has no audit log, or when the request is
/// not a push or a fetch.
pub struct Audit {
    inner: Option<Inner>,
}

struct Inner {
    log: Arc<AuditLog>,
    op: Op,
    step: Step,
    principal: String,
    repository: String,
    tenant: Option<String>,
    asked: Asked,
}

impl Audit {
    pub fn new(
        log: Option<&Arc<AuditLog>>,
        method: &str,
        path: &str,
        query: &str,
        principal: &str,
    ) -> Audit {
        let op = Op::of(method, path, query);
        let inner = log.zip(op).map(|(log, (op, step, repository))| Inner {
            log: log.clone(),
            op,
            step,
            principal: principal.to_string(),
            repository,
            tenant: None,
            asked: Asked::default(),
        });
        Audit { inner }
    }

    /// The tenant the worker resolved for the principal. `None` for a development token.
    pub fn set_tenant(&mut self, tenant: Option<&str>) {
        if let Some(i) = &mut self.inner {
            i.tenant = tenant.map(str::to_string);
        }
    }

    /// Whether the worker must hold the backend's answer until [`Audit::pushed`] has written the outcome.
    pub fn holds_reply(&self) -> bool {
        matches!(&self.inner, Some(i) if i.op == Op::Push && i.step == Step::Pack)
    }

    /// Past the worker's checks, only a pack request is recorded. An allowed advertisement is not.
    fn allowed(self) -> Option<Inner> {
        self.inner.filter(|i| i.step == Step::Pack)
    }

    /// The worker refused the request with `status`. Write one denied row. The answer is a refusal either way,
    /// so a failed write is logged and changes nothing.
    pub async fn refused(self, status: u16) {
        let Some(i) = self.inner else { return };
        let outcome = if status == 404 { "refused" } else { "failed" };
        let mut detail = i.detail(outcome);
        detail["http_status"] = status.into();
        // The request was not read, so the refs or wants it asked for are not known.
        detail["partial"] = true.into();
        if let Err(e) = i.write(i.op.action(), AuditResult::Denied, detail).await {
            eprintln!(
                "git audit: a refused {} of {} was not recorded: {e}",
                i.op.name(),
                i.repository
            );
        }
    }

    /// Read the head of the request, then write the attempt row. Returns every byte read, which the backend
    /// must get first. `Err` when the attempt row could not be written: the request must then be refused.
    pub async fn begin(&mut self, recv: &mut RecvStream, rest: Bytes) -> Result<Bytes, String> {
        let Some(i) = self.inner.as_mut().filter(|i| i.step == Step::Pack) else {
            return Ok(rest);
        };
        let (bytes, lines, complete) = read_prefix(recv, rest).await;
        i.asked = parse_request(i.op, &lines, complete);
        // A protocol v2 ls-refs request is a ref advertisement in a POST. It moves no objects, so like the
        // advertisement it is recorded only when refused.
        if i.op == Op::Fetch && i.asked.ls_refs {
            i.step = Step::Advertisement;
            return Ok(bytes);
        }
        let detail = i.detail("");
        i.write(i.op.attempt_action(), AuditResult::Allowed, detail)
            .await?;
        Ok(bytes)
    }

    /// The backend failed before it answered, with `status`. Write the outcome row as failed.
    pub async fn failed(self, status: u16) {
        let Some(i) = self.allowed() else { return };
        let mut detail = i.detail("failed");
        detail["http_status"] = status.into();
        if let Some(refs) = detail.get_mut("refs").and_then(Value::as_array_mut) {
            for r in refs {
                r["status"] = "unknown".into();
            }
        }
        i.write_outcome(detail).await;
    }

    /// A fetch's pack was streamed, all but its end. `ok` says whether the backend and the stream both ended
    /// cleanly. The worker ends the answer after this returns.
    pub async fn fetched(self, status: u16, ok: bool) {
        let Some(i) = self.allowed() else { return };
        let mut detail = i.detail(if ok && status == 200 {
            "succeeded"
        } else {
            "failed"
        });
        detail["http_status"] = status.into();
        i.write_outcome(detail).await;
    }

    /// A push ran and its whole answer is held: `status` and the body after the CGI headers. Write the outcome
    /// row from the push's own report. Returns `false` when the row could not be written. The worker must
    /// then not pass the answer on.
    pub async fn pushed(self, status: u16, body: &[u8]) -> bool {
        let Some(i) = self.allowed() else { return true };
        let report = (status == 200)
            .then(|| read_report(body, i.asked.sideband))
            .flatten();
        let detail = i.push_outcome(status, report.as_ref());
        match i.write(i.op.action(), AuditResult::Allowed, detail).await {
            Ok(()) => true,
            Err(e) => {
                eprintln!(
                    "git audit: the outcome of a push to {} was not recorded, so the push answers 500: {e}",
                    i.repository
                );
                false
            }
        }
    }
}

impl Inner {
    /// The detail every row carries. `outcome` is left out when it is empty, as on an attempt row.
    fn detail(&self, outcome: &str) -> Value {
        let mut d = json!({
            "operation": self.op.name(),
            "tenant": self.tenant,
            "repository": self.repository,
        });
        if !outcome.is_empty() {
            d["outcome"] = outcome.into();
        }
        match self.op {
            Op::Push => {
                d["refs"] = self
                    .asked
                    .updates
                    .iter()
                    .map(|u| json!({ "ref": u.name, "old": u.old, "new": u.new }))
                    .collect();
            }
            Op::Fetch => d["wants"] = json!(self.asked.wants),
        }
        d["partial"] = self.asked.partial.into();
        d
    }

    /// The outcome detail of a push. It succeeded only when the report says the pack unpacked and every
    /// update was taken. With no readable report the outcome is unknown.
    fn push_outcome(&self, status: u16, report: Option<&Report>) -> Value {
        let outcome = match report {
            _ if status != 200 => "failed",
            None => "unknown",
            Some(r) if r.succeeded(&self.asked.updates) => "succeeded",
            Some(_) => "failed",
        };
        let mut d = self.detail(outcome);
        d["http_status"] = status.into();
        if let Some(r) = report {
            d["unpack"] = r.unpack.clone().into();
            if let Some(e) = &r.error {
                d["error"] = e.clone().into();
            }
        }
        if let Some(refs) = d.get_mut("refs").and_then(Value::as_array_mut) {
            for (r, u) in refs.iter_mut().zip(&self.asked.updates) {
                let status = report.and_then(|rep| rep.refs.iter().find(|(n, _)| *n == u.name));
                match status {
                    Some((_, Ok(()))) => r["status"] = "ok".into(),
                    Some((_, Err(reason))) => {
                        r["status"] = "rejected".into();
                        r["reason"] = reason.clone().into();
                    }
                    None => r["status"] = "unknown".into(),
                }
            }
        }
        d
    }

    fn entry(&self, action: &str, result: AuditResult) -> AuditEntry {
        AuditEntry {
            action: action.to_string(),
            actor_id: self.principal.clone(),
            actor_kind: if self.principal.starts_with("agent:") {
                ActorKind::Agent
            } else {
                ActorKind::User
            },
            resource_type: RESOURCE_TYPE.to_string(),
            resource_id: self.repository.clone(),
            result,
            justification: None,
            on_behalf_of: None,
        }
    }

    async fn write(&self, action: &str, result: AuditResult, detail: Value) -> Result<(), String> {
        let (log, entry) = (self.log.clone(), self.entry(action, result));
        tokio::task::spawn_blocking(move || log.record_with_detail(&entry, Some(&detail)))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    /// Write the outcome row of a fetch or a failed run. The attempt row already stands, so a lost outcome
    /// reads as unknown. It is logged.
    async fn write_outcome(&self, detail: Value) {
        if let Err(e) = self
            .write(self.op.action(), AuditResult::Allowed, detail)
            .await
        {
            eprintln!(
                "git audit: the outcome of a {} of {} was not recorded: {e}",
                self.op.name(),
                self.repository
            );
        }
    }
}

/// Read pkt-lines from the head of a request, up to the first flush. Returns every byte read, the data lines,
/// and whether the flush was reached. It stops early at [`MAX_PREFIX`], at bytes that are not pkt-lines, or
/// when the stream ends. The bytes are passed on whole either way.
async fn read_prefix(recv: &mut RecvStream, rest: Bytes) -> (Bytes, Vec<Vec<u8>>, bool) {
    let mut buf = BytesMut::from(&rest[..]);
    let mut lines = Vec::new();
    let mut at = 0;
    loop {
        match streaming(&buf[at..]) {
            Ok(Stream::Complete {
                line,
                bytes_consumed,
            }) => {
                at += bytes_consumed;
                match line {
                    PacketLineRef::Data(d) => lines.push(d.to_vec()),
                    // Protocol v2 puts a delimiter between the command's capabilities and its arguments.
                    PacketLineRef::Delimiter => {}
                    _ => return (buf.freeze(), lines, true),
                }
            }
            Ok(Stream::Incomplete { .. }) if buf.len() < MAX_PREFIX => {
                match recv.read_chunk(64 * 1024, true).await {
                    Ok(Some(chunk)) => buf.extend_from_slice(&chunk.bytes),
                    _ => return (buf.freeze(), lines, false),
                }
            }
            _ => return (buf.freeze(), lines, false),
        }
    }
}

fn text(line: &[u8]) -> String {
    String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(line)).into_owned()
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The ref updates of a push (`old new ref`, the first with its capabilities after a NUL), or the wants of a
/// fetch (`want sha`, the first with its capabilities after a space).
fn parse_request(op: Op, lines: &[Vec<u8>], complete: bool) -> Asked {
    let mut asked = Asked {
        partial: !complete,
        ..Asked::default()
    };
    for line in lines {
        let (main, caps) = match line.iter().position(|&b| b == 0) {
            Some(nul) => (&line[..nul], Some(text(&line[nul + 1..]))),
            None => (&line[..], None),
        };
        let main = text(main);
        if let Some(caps) = caps {
            asked.sideband |= caps
                .split(' ')
                .any(|c| c == "side-band-64k" || c == "side-band");
        }
        if op == Op::Fetch && main == "command=ls-refs" {
            asked.ls_refs = true;
        }
        let words: Vec<&str> = main.split(' ').collect();
        match (op, words.as_slice()) {
            (Op::Push, [old, new, name]) if is_sha(old) && is_sha(new) => {
                asked.updates.push(RefUpdate {
                    name: name.to_string(),
                    old: old.to_string(),
                    new: new.to_string(),
                })
            }
            (Op::Push, ["shallow", _]) => {}
            (Op::Fetch, ["want", sha, ..]) if is_sha(sha) => {
                // A v2 client sends one want per ref, so two refs at one commit repeat it.
                if !asked.wants.iter().any(|w| w == sha) {
                    asked.wants.push(sha.to_string());
                }
            }
            (Op::Fetch, [first, ..]) if *first != "want" => {}
            _ => asked.partial = true,
        }
    }
    asked
}

/// A push's report, as `git receive-pack` sends it.
#[derive(Debug, PartialEq, Eq)]
struct Report {
    /// `ok`, or why the pack did not unpack.
    unpack: String,
    /// Each ref the report names: `Ok` when taken, or the reason it was not.
    refs: Vec<(String, Result<(), String>)>,
    /// A fatal error the backend sent on side-band channel 3.
    error: Option<String>,
}

impl Report {
    fn succeeded(&self, asked: &[RefUpdate]) -> bool {
        self.unpack == "ok"
            && self.error.is_none()
            && self.refs.iter().all(|(_, r)| r.is_ok())
            && asked
                .iter()
                .all(|u| self.refs.iter().any(|(n, r)| *n == u.name && r.is_ok()))
    }
}

/// Split pkt-lines from `data` up to the first flush. `None` when the bytes are not pkt-lines.
fn pkt_lines(data: &[u8]) -> Option<Vec<&[u8]>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        match streaming(&data[at..]).ok()? {
            Stream::Complete {
                line,
                bytes_consumed,
            } => {
                at += bytes_consumed;
                match line {
                    PacketLineRef::Data(d) => out.push(d),
                    _ => return Some(out),
                }
            }
            Stream::Incomplete { .. } => return None,
        }
    }
    Some(out)
}

/// Read the report from the body of a push's answer. With side-band, the report travels inside channel 1, and
/// channel 3 carries a fatal error. `None` when no report can be read.
fn read_report(body: &[u8], sideband: bool) -> Option<Report> {
    let mut error = None;
    let inner;
    let report = if sideband {
        let mut data = Vec::new();
        for line in pkt_lines(body)? {
            match PacketLineRef::Data(line).decode_band().ok()? {
                BandRef::Data(d) => data.extend_from_slice(d),
                BandRef::Progress(_) => {}
                BandRef::Error(e) => error = Some(text(e)),
            }
        }
        inner = data;
        &inner[..]
    } else {
        body
    };
    let lines = match pkt_lines(report) {
        Some(lines) if !lines.is_empty() => lines,
        _ => {
            return error.map(|e| Report {
                unpack: String::new(),
                refs: Vec::new(),
                error: Some(e),
            })
        }
    };
    let mut lines = lines.into_iter().map(text);
    let unpack = lines.next()?.strip_prefix("unpack ")?.to_string();
    let mut refs = Vec::new();
    for line in lines {
        if let Some(name) = line.strip_prefix("ok ") {
            refs.push((name.to_string(), Ok(())));
        } else if let Some(rest) = line.strip_prefix("ng ") {
            let (name, reason) = rest.split_once(' ').unwrap_or((rest, ""));
            refs.push((name.to_string(), Err(reason.to_string())));
        }
        // `option` lines of report-status-v2 name what a hook rewrote. They change no outcome.
    }
    Some(Report {
        unpack,
        refs,
        error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix_packetline::blocking_io::encode;
    use gix_packetline::Channel;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const ZERO: &str = "0000000000000000000000000000000000000000";

    fn pkts(lines: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for l in lines {
            encode::data_to_write(l, &mut out).unwrap();
        }
        encode::flush_to_write(&mut out).unwrap();
        out
    }

    fn split(data: &[u8]) -> Vec<Vec<u8>> {
        pkt_lines(data)
            .unwrap()
            .into_iter()
            .map(<[u8]>::to_vec)
            .collect()
    }

    #[test]
    fn a_request_names_its_operation_and_step() {
        let app = || "acme/app".to_string();
        assert_eq!(
            Op::of("POST", "/acme/app.git/git-receive-pack", ""),
            Some((Op::Push, Step::Pack, app()))
        );
        assert_eq!(
            Op::of("POST", "/acme/app.git/git-upload-pack", ""),
            Some((Op::Fetch, Step::Pack, app()))
        );
        assert_eq!(
            Op::of("GET", "/acme/app.git/info/refs", "service=git-receive-pack"),
            Some((Op::Push, Step::Advertisement, app()))
        );
        assert_eq!(
            Op::of(
                "GET",
                "/acme/app.git/info/refs",
                "x=1&service=git-upload-pack"
            ),
            Some((Op::Fetch, Step::Advertisement, app()))
        );
        assert_eq!(Op::of("GET", "/acme/app.git/info/refs", ""), None);
        assert_eq!(Op::of("GET", "/acme/app.git/git-upload-pack", ""), None);
        assert_eq!(Op::of("POST", "/acme/app/git-upload-pack", ""), None);
        assert_eq!(Op::of("POST", "/../app.git/git-upload-pack", ""), None);
    }

    #[test]
    fn a_push_request_names_its_updates_and_side_band() {
        let first =
            format!("{ZERO} {A} refs/heads/main\0report-status side-band-64k agent=git/2\n");
        let second = format!("{A} {ZERO} refs/heads/old\n");
        let body = pkts(&[first.as_bytes(), second.as_bytes()]);
        let asked = parse_request(Op::Push, &split(&body), true);
        assert!(asked.sideband);
        assert!(!asked.partial);
        assert_eq!(
            asked.updates,
            [
                RefUpdate {
                    name: "refs/heads/main".into(),
                    old: ZERO.into(),
                    new: A.into()
                },
                RefUpdate {
                    name: "refs/heads/old".into(),
                    old: A.into(),
                    new: ZERO.into()
                },
            ]
        );
        let garbled = parse_request(Op::Push, &[b"not a command".to_vec()], true);
        assert!(garbled.partial && garbled.updates.is_empty());
        assert!(parse_request(Op::Push, &[], false).partial);
    }

    #[test]
    fn a_fetch_request_names_its_wants() {
        let first = format!("want {A} multi_ack_detailed side-band-64k\n");
        let second = format!("want {B}\n");
        let body = pkts(&[first.as_bytes(), second.as_bytes(), b"deepen 1\n"]);
        let asked = parse_request(Op::Fetch, &split(&body), true);
        assert_eq!(asked.wants, [A, B]);
        assert!(!asked.partial);
    }

    #[test]
    fn a_v2_fetch_names_its_wants_past_the_delimiter_and_ls_refs_is_told_apart() {
        let lines = [
            b"command=fetch\n".to_vec(),
            b"object-format=sha1\n".to_vec(),
            format!("want {A}\n").into_bytes(),
            format!("want {A}\n").into_bytes(),
            b"done\n".to_vec(),
        ];
        let asked = parse_request(Op::Fetch, &lines, true);
        assert_eq!(asked.wants, [A]);
        assert!(!asked.ls_refs);
        let ls = parse_request(Op::Fetch, &[b"command=ls-refs\n".to_vec()], true);
        assert!(ls.ls_refs);
    }

    fn sideband(inner: &[u8], progress: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encode::band_to_write(Channel::Progress, progress, &mut out).unwrap();
        encode::band_to_write(Channel::Data, inner, &mut out).unwrap();
        encode::flush_to_write(&mut out).unwrap();
        out
    }

    #[test]
    fn a_report_is_read_with_and_without_side_band() {
        let inner = pkts(&[
            b"unpack ok\n",
            b"ok refs/heads/main\n",
            b"option refname refs/heads/main\n",
            b"ng refs/heads/old pre-receive hook declined\n",
        ]);
        let want = Report {
            unpack: "ok".into(),
            refs: vec![
                ("refs/heads/main".into(), Ok(())),
                (
                    "refs/heads/old".into(),
                    Err("pre-receive hook declined".into()),
                ),
            ],
            error: None,
        };
        assert_eq!(read_report(&inner, false).as_ref(), Some(&want));
        let banded = sideband(&inner, b"remote: working\n");
        assert_eq!(read_report(&banded, true).as_ref(), Some(&want));
        assert_eq!(read_report(b"", false), None);
        assert_eq!(read_report(b"garbage!", false), None);
    }

    #[test]
    fn a_push_succeeds_only_when_every_update_was_taken() {
        let main = RefUpdate {
            name: "refs/heads/main".into(),
            old: ZERO.into(),
            new: A.into(),
        };
        let report = |unpack: &str, refs: Vec<(String, Result<(), String>)>| Report {
            unpack: unpack.into(),
            refs,
            error: None,
        };
        let ok = report("ok", vec![(main.name.clone(), Ok(()))]);
        assert!(ok.succeeded(std::slice::from_ref(&main)));
        assert!(!report(
            "index-pack abnormal exit",
            vec![(main.name.clone(), Ok(()))]
        )
        .succeeded(std::slice::from_ref(&main)));
        assert!(!report("ok", vec![(main.name.clone(), Err("no".into()))])
            .succeeded(std::slice::from_ref(&main)));
        assert!(
            !report("ok", vec![]).succeeded(std::slice::from_ref(&main)),
            "an update the report does not name was not taken"
        );
    }
}
