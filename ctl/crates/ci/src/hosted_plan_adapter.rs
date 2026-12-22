//! The hosted plan adapter: the HTTP side of `forge_core::hosted_plan`, for a hosted forge such as Platform
//! (`ctl-hosted-plan-adapter`).
//!
//! It is shaped after [`crate::platform_executor`], the flowd adapter ctl already owns. One route answers one
//! call:
//!
//! - `POST /plan/calls` takes a [`HostedPlanRequest`]. `200` carries the reply. `400` means the body is not a
//!   request. `403` means the caller may not do this at all. `404` means no such project or ticket. `409` means the
//!   plan refused the call: a stale revision, a lost write or a rule. `410` means the ticket is closed. `422` names
//!   the bad field. `501` names what ctl has not built. All of these changed nothing. `500` means the store failed,
//!   so the outcome is unknown and the same call may be sent again.
//!   A call flowd answers gives the same codes: `403` is flowd's policy, and `500` is a flowd that gave no answer.
//!
//! Every error body holds `error`, a stable name, `detail` for a reader, and `retryable`: whether the same call,
//! sent again unchanged, may succeed.
//!
//! **The trust boundary.** The listener must be loopback ([`parse_listen`]). With a [`Credential`], a request must carry
//! the same secret in `Authorization: Bearer`, or it gets `401` before its body is parsed. The hosted service and this
//! program read that secret from a file each is configured with. Without one, every process on the host that can open
//! the port can write the plan, and the program says so when it starts. Whoever holds the secret is the hosted service:
//! the member in a call is a name the service authenticated. A request with an `Origin` header comes from a page in a
//! browser, never from the service, and is refused.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use forge_core::evidence_reuse::digest_lines;
use forge_core::hosted_plan::{
    check, HostedPlanError, HostedPlanReply, HostedPlanRequest, HOSTED_PLAN_SCHEMA,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The largest request body: eight fields of 64 KiB with room for JSON escapes.
const MAX_BODY: usize = 1024 * 1024;
const MAX_HEAD: usize = 64 * 1024;
/// How long one request may take to arrive.
const READ_LIMIT: Duration = Duration::from_secs(30);

// Plan: ctl-hosted-plan-adapter (forge plan §4.4 "Choice, from canon", §5 ctl)
// Intent: Platform reaches a project's plan over HTTP and links no ctl crate.
// Approach: `answer` is the whole routing table as a pure function, and `serve` is its listener. The `PlanService`
//           takes the store's lock and its compare-and-swap. This side holds no policy.
// Status: implemented, compile only, untested. The service is `forge_hosted_plan::StoreService`, and the program is
//         `forgectl-hosted-plan`.
/// Opens a project's plan and serves one checked call.
pub trait PlanService: Send + Sync {
    fn serve(&self, request: &HostedPlanRequest) -> Result<HostedPlanReply, HostedPlanError>;
}

/// The shortest secret a credential file may hold.
const MIN_SECRET: usize = 32;

// Plan: ctl-hosted-plan-adapter (forge plan §4.4); found by reading the built adapter: any local process could write
// Intent: only the hosted service writes the plan, also on a host where other programs run.
// Approach: one shared secret in a file that both sides name. It is read again for each request, so a new one is taken
//           up with no restart. The two values are compared as digests, so the time an answer takes tells nothing.
// Status: implemented, compile only, untested. Off without `forgectl-hosted-plan --credential-file`.
/// The secret the hosted service shows with every call.
#[derive(Debug, Clone)]
pub struct Credential {
    file: PathBuf,
}

impl Credential {
    /// The secret in `file`, which has to hold a usable one now.
    pub fn from_file(file: &str) -> Result<Credential, String> {
        // Before the program moves into the checkout.
        let file = std::path::absolute(file).map_err(|e| format!("{file}: {e}"))?;
        let credential = Credential { file };
        credential.secret()?;
        Ok(credential)
    }

    fn secret(&self) -> Result<String, String> {
        let named = |why: &str| format!("the credential file {}: {why}", self.file.display());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&self.file)
                .map_err(|e| named(&e.to_string()))?
                .permissions()
                .mode();
            if mode & 0o007 != 0 {
                return Err(named("every user of this host can open it"));
            }
        }
        let text = std::fs::read_to_string(&self.file).map_err(|e| named(&e.to_string()))?;
        let secret = text.trim();
        if secret.len() < MIN_SECRET || !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(named(&format!(
                "it must hold one word of at least {MIN_SECRET} printable characters"
            )));
        }
        Ok(secret.to_string())
    }

    /// Refuse a request whose `Authorization` header does not hold the secret.
    fn check(&self, authorization: Option<&str>) -> Result<(), (u16, Value)> {
        let secret = self.secret().map_err(|why| {
            eprintln!("hosted plan adapter: {why}");
            plain(503, "plan_credential_unreadable", "see the adapter's log")
        })?;
        let shown = authorization.and_then(|value| value.strip_prefix("Bearer "));
        let same = |shown: &str| digest_lines([shown]) == digest_lines([secret.as_str()]);
        if shown.is_some_and(same) {
            Ok(())
        } else {
            Err(plain(
                401,
                "plan_credential_refused",
                "the request does not carry this adapter's credential",
            ))
        }
    }
}

/// The one route.
pub const CALLS_PATH: &str = "/plan/calls";

fn status_of(error: &HostedPlanError) -> u16 {
    match error {
        HostedPlanError::Invalid(_) => 422,
        HostedPlanError::UnknownProject(_) | HostedPlanError::UnknownTicket(_) => 404,
        HostedPlanError::ClosedTicket(_) => 410,
        HostedPlanError::StaleRevision { .. }
        | HostedPlanError::LostWrite(_)
        | HostedPlanError::CallIdReused(_)
        | HostedPlanError::Refused { .. } => 409,
        HostedPlanError::Forbidden { .. } => 403,
        HostedPlanError::Unsupported(_) => 501,
        HostedPlanError::Failed(_) | HostedPlanError::FlowdFailed(_) => 500,
    }
}

fn plain(status: u16, error: &str, detail: &str) -> (u16, Value) {
    (
        status,
        json!({ "error": error, "detail": detail, "retryable": false }),
    )
}

/// Answer one HTTP request: the status and the JSON body.
pub fn answer(service: &dyn PlanService, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
    if path != CALLS_PATH {
        return plain(404, "not_found", "the one route is POST /plan/calls");
    }
    if method != "POST" {
        return plain(
            405,
            "method_not_allowed",
            "the one route is POST /plan/calls",
        );
    }
    let request: HostedPlanRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(e) => return plain(400, "body_not_a_plan_call", &e.to_string()),
    };
    match check(&request).and_then(|()| service.serve(&request)) {
        Ok(reply) => (
            200,
            json!({ "schema": HOSTED_PLAN_SCHEMA, "call_id": request.call_id, "reply": reply }),
        ),
        Err(e) => (
            status_of(&e),
            json!({
                "call_id": request.call_id,
                "error": e.code(),
                "detail": e.to_string(),
                "retryable": e.is_retryable(),
            }),
        ),
    }
}

/// Parse `--listen` into a loopback address. Any other address is refused.
pub fn parse_listen(text: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = text.parse().map_err(|e| format!("--listen {text}: {e}"))?;
    if addr.ip().is_loopback() {
        Ok(addr)
    } else {
        Err(format!(
            "{addr} is not a loopback address: a call goes over plain HTTP, so the plan adapter must listen on loopback"
        ))
    }
}

/// Serve until the process ends. Each request is one call and one connection. A call runs git and waits on the
/// store's lock, so it runs on a blocking thread. Without a `credential` every local process is answered.
pub async fn serve(
    service: Arc<dyn PlanService>,
    credential: Option<Credential>,
    listener: tokio::net::TcpListener,
) {
    let credential = credential.map(Arc::new);
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            // Out of file descriptors, most likely: give the open calls time to end.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let service = Arc::clone(&service);
        let credential = credential.clone();
        tokio::spawn(async move {
            let _ = handle(service, credential, stream).await;
        });
    }
}

struct Incoming {
    method: String,
    path: String,
    from_a_browser: bool,
    authorization: Option<String>,
    body: Vec<u8>,
}

/// One request, or the refusal it already earned, or `None` when the peer hung up before it was whole. A body cut
/// short is never served: half a call is not the call.
async fn receive(
    stream: &mut tokio::net::TcpStream,
) -> std::io::Result<Option<Result<Incoming, (u16, Value)>>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Ok(Some(Err(plain(431, "headers_too_large", ""))));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or("").split(' ');
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let headers: Vec<(&str, &str)> = lines.filter_map(|l| l.split_once(':')).collect();
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    };
    let length = match header("content-length").map(str::parse::<usize>) {
        Some(Ok(length)) => length,
        None if method != "POST" => 0,
        _ => return Ok(Some(Err(plain(411, "length_required", "")))),
    };
    if length > MAX_BODY {
        return Ok(Some(Err(plain(413, "body_too_large", ""))));
    }
    let from_a_browser = header("origin").is_some();
    let authorization = header("authorization").map(str::to_string);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    Ok(Some(Ok(Incoming {
        method,
        path,
        from_a_browser,
        authorization,
        body,
    })))
}

async fn handle(
    service: Arc<dyn PlanService>,
    credential: Option<Arc<Credential>>,
    mut stream: tokio::net::TcpStream,
) -> std::io::Result<()> {
    let Ok(received) = tokio::time::timeout(READ_LIMIT, receive(&mut stream)).await else {
        return Ok(());
    };
    let (status, doc) = match received? {
        None => return Ok(()),
        Some(Err(refusal)) => refusal,
        Some(Ok(incoming)) if incoming.from_a_browser => plain(
            403,
            "origin_refused",
            "a browser sent this; the plan adapter answers the hosted service alone",
        ),
        Some(Ok(incoming)) => tokio::task::spawn_blocking(move || {
            if let Some(Err(refusal)) =
                credential.map(|c| c.check(incoming.authorization.as_deref()))
            {
                return refusal;
            }
            answer(
                service.as_ref(),
                &incoming.method,
                &incoming.path,
                &incoming.body,
            )
        })
        .await
        .unwrap_or_else(|e| {
            (
                500,
                json!({ "error": "plan_store_failed", "detail": e.to_string(), "retryable": true }),
            )
        }),
    };
    let body = doc.to_string();
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        if status == 200 { "OK" } else { "Refused" },
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::parse_listen;

    #[test]
    fn only_a_loopback_listener_is_accepted() {
        for good in ["127.0.0.1:0", "[::1]:7071"] {
            assert!(parse_listen(good).is_ok(), "{good}");
        }
        for bad in [
            "0.0.0.0:0",
            "[::]:0",
            "10.0.0.5:7071",
            "192.0.2.1:80",
            "localhost:1",
        ] {
            assert!(parse_listen(bad).is_err(), "{bad}");
        }
    }
}
