//! The Git worker. It runs as its own process, holds no API token, and serves only over
//! mutual-TLS QUIC. It creates bare repositories and runs `git-http-backend`.
//!
//! The worker is the authority for tenant isolation (`platform/docs/architecture.md`, "Tenants and Git
//! ingress"). The edge passes the principal it verified with every `repo.create` and `git.backend` call:
//! `agent:<agent_id>` for a claimed agent's session, or `dev:<sub>` for a bootstrap-minted development
//! token. The worker looks up an agent's tenant on every call and refuses an owner path component that is
//! not that tenant's ID. A development token reaches only repositories with no tenant. Every refusal of a
//! repository answers the same 404 as a repository that does not exist.
//!
//! The worker also enforces protected refs (`refs.rs`). Every `git-http-backend` it runs uses the worker's own
//! `pre-receive` hook. Just before a push runs, the worker reads its named protected refs from the registry.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use melt_quic::{Call, Identity, Server, Trust};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::pairing::{self, State};
use crate::registry::{uuid_shape, Protect, Registry};
use crate::wire::{clean_line, read_head, valid_component, MAX_HEAD};

pub struct Config {
    pub root: PathBuf,
    pub git_backend: PathBuf,
    /// When set, repositories are registered in Postgres and unknown ones are refused.
    pub registry: Option<Arc<Registry>>,
    /// How long an unclaimed pairing address lives, in seconds.
    pub pairing_ttl: u64,
    /// One-time claim and session challenges. Present exactly when `registry` is.
    pub challenges: Option<Arc<melt_auth::challenge::ChallengeStore>>,
    /// The usage ledger and its queue. Present exactly when `registry` is.
    pub billing: Option<Arc<crate::billing::Ledger>>,
    /// Admission, checkout, and settlement through the payment provider. Present exactly when `registry` is.
    pub payments: Option<Arc<crate::payments::Payments>>,
}

/// The pieces the API sends over the worker's stdin, split by a line holding `====`.
pub fn parse_bundle(text: &str) -> Option<(String, String, String)> {
    let mut it = text.split("\n====\n");
    Some((
        it.next()?.to_string(),
        it.next()?.to_string(),
        it.next()?.to_string(),
    ))
}

pub async fn run(config: Config, bundle: &str) -> Result<(), Box<dyn std::error::Error>> {
    let (ca, cert, key) = parse_bundle(bundle).ok_or("worker bundle is malformed")?;
    // The hook is in place before the worker serves its first push.
    crate::refs::install_hook(&config.root)?;
    let identity = Identity::from_pem(cert.as_bytes(), key.as_bytes())?;
    let trust = Trust::from_ca_pem(ca.as_bytes())?;
    let server = Server::bind("127.0.0.1:0".parse::<SocketAddr>()?, &identity, &trust)?;
    // The API reads this line to learn where to connect.
    println!("READY {}", server.local_addr());
    let config = Arc::new(config);
    // The API closes our stdin when it exits. Then the worker exits too.
    let parent_gone = async {
        let mut sink = [0u8; 1];
        let mut stdin = tokio::io::stdin();
        while matches!(stdin.read(&mut sink).await, Ok(n) if n > 0) {}
    };
    server
        .serve(
            move |call| {
                let config = config.clone();
                async move { handle(config, call).await }
            },
            parent_gone,
        )
        .await;
    Ok(())
}

async fn handle(config: Arc<Config>, call: Call) {
    match call.head.op.as_str() {
        "repo.create" => repo_create(&config, call).await,
        "git.backend" => git_backend(&config, call).await,
        "refs.list" | "refs.protect" => refs_op(&config, call).await,
        "pairing.register" => pairing_op(&config, call, true).await,
        "pairing.lookup" => pairing_op(&config, call, false).await,
        "usage.enqueue" | "ledger.totals" => billing_op(&config, call).await,
        "billing.admit" | "billing.page" | "billing.checkout" | "payments.settle"
        | "mockpay.show" | "mockpay.confirm" => payments_op(&config, call).await,
        "claim.challenge" | "claim.submit" | "session.challenge" | "session.submit"
        | "agent.get" | "recovery.challenge" | "recovery.submit" | "browser.challenge"
        | "browser.submit" => claims_op(&config, call).await,
        _ => {
            let _ = call.respond(404, b"unknown operation").await;
        }
    }
}

/// `pairing.register` takes a base64url public key; `pairing.lookup` takes an address. Both answer
/// `address\nexpires_at\nflag`: 201 when newly registered, 200 when live, 410 when expired or revoked (flag
/// `revoked`), 404 when unknown,
/// 400 for a bad key or address, 500 when the store fails.
async fn pairing_op(config: &Config, mut call: Call, register: bool) {
    let Ok(body) = call.read_body(1024).await else {
        return;
    };
    let text = String::from_utf8_lossy(&body).trim().to_string();
    let (address, key) = if register {
        match pairing::parse_public_key(&text) {
            Some(raw) => (pairing::address_of(&raw), Some(text)),
            None => {
                let _ = call.respond(400, b"").await;
                return;
            }
        }
    } else if pairing::is_address(&text) {
        (text, None)
    } else {
        let _ = call.respond(400, b"").await;
        return;
    };
    let (root, registry, ttl) = (
        config.root.clone(),
        config.registry.clone(),
        config.pairing_ttl,
    );
    let a = address.clone();
    let state = tokio::task::spawn_blocking(move || {
        let now = pairing::now();
        match (registry, key) {
            (Some(reg), Some(key)) => reg
                .register_pairing(&a, &key, now + ttl, now)
                .map_err(|e| format!("{e:?}")),
            (Some(reg), None) => reg.lookup_pairing(&a, now).map_err(|e| format!("{e:?}")),
            (None, Some(key)) => {
                let raw = pairing::parse_public_key(&key).unwrap_or_default();
                pairing::register_on_disk(&root, &a, &raw, ttl).map_err(|e| e.to_string())
            }
            (None, None) => pairing::lookup_on_disk(&root, &a).map_err(|e| e.to_string()),
        }
    })
    .await;
    let revoked = matches!(state, Ok(Ok(State::Revoked)));
    let (status, expires_at) = match state {
        Ok(Ok(State::Created(t))) => (201, t),
        Ok(Ok(State::Live(t))) => (200, t),
        Ok(Ok(State::Expired)) => (410, 0),
        Ok(Ok(State::Revoked)) => (410, 0),
        Ok(Ok(State::Unknown)) => (404, 0),
        _ => (500, 0),
    };
    // The third line says whether claims are on, or that a refused address was revoked.
    let claims = if revoked {
        "revoked"
    } else if config.challenges.is_some() {
        "claims"
    } else {
        ""
    };
    let _ = call
        .respond(
            status,
            format!("{address}\n{expires_at}\n{claims}").as_bytes(),
        )
        .await;
}

async fn billing_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(4096).await else {
        return;
    };
    let op = call.head.op.clone();
    let body = String::from_utf8_lossy(&body).into_owned();
    let ledger = config.billing.clone();
    let (status, reply) =
        tokio::task::spawn_blocking(move || crate::billing::handle(&op, &body, ledger.as_deref()))
            .await
            .unwrap_or((500, String::new()));
    let _ = call.respond(status, reply.as_bytes()).await;
}

async fn payments_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(8192).await else {
        return;
    };
    let op = call.head.op.clone();
    let body = String::from_utf8_lossy(&body).into_owned();
    let (ledger, payments) = (config.billing.clone(), config.payments.clone());
    let (status, reply) = tokio::task::spawn_blocking(move || {
        crate::payments::handle(
            &op,
            &body,
            ledger.as_ref().map(|l| &l.pool),
            payments.as_deref(),
        )
    })
    .await
    .unwrap_or((500, String::new()));
    let _ = call.respond(status, reply.as_bytes()).await;
}

async fn claims_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(4096).await else {
        return;
    };
    let op = call.head.op.clone();
    let body = String::from_utf8_lossy(&body).into_owned();
    let (registry, challenges) = (config.registry.clone(), config.challenges.clone());
    let answer = tokio::task::spawn_blocking(move || {
        let store = registry.as_deref().zip(challenges.as_deref());
        crate::claims::handle(&op, &body, store)
    })
    .await
    .unwrap_or(crate::claims::Answer(500, String::new()));
    let _ = call.respond(answer.0, answer.1.as_bytes()).await;
}

/// The space a principal may reach.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Space {
    /// One tenant's repositories, named by the tenant ID.
    Tenant(String),
    /// Repositories with no tenant. Only bootstrap-minted development tokens reach them.
    Development,
}

impl Space {
    /// Whether `owner` names a repository in this space. UUID-shaped owners are reserved for tenants, so a
    /// development token can never name a tenant's repository, even one it guessed.
    fn owns(&self, owner: &str) -> bool {
        match self {
            Space::Tenant(t) => owner == t,
            Space::Development => uuid_shape(owner).is_none(),
        }
    }

    fn tenant(&self) -> Option<&str> {
        match self {
            Space::Tenant(t) => Some(t),
            Space::Development => None,
        }
    }
}

/// Resolve the principal the edge sent to the space it may reach, reading an agent's tenant from the
/// database now. `Ok(None)` when it may reach nothing: an unknown agent, an agent with no tenant yet, an agent
/// on a server without a database, or a malformed principal. `Err` when the store fails.
async fn space_of(config: &Config, principal: &str) -> Result<Option<Space>, ()> {
    if let Some(sub) = principal.strip_prefix("dev:") {
        return Ok(valid_component(sub).then_some(Space::Development));
    }
    let Some(agent) = principal.strip_prefix("agent:") else {
        return Ok(None);
    };
    let (Some(registry), Some(())) = (config.registry.clone(), uuid_shape(agent)) else {
        return Ok(None);
    };
    let agent = agent.to_string();
    match tokio::task::spawn_blocking(move || registry.agent_tenant(&agent)).await {
        Ok(Ok(tenant)) => Ok(tenant.map(Space::Tenant)),
        _ => Err(()),
    }
}

/// The space through which `principal` reaches the repository `owner/name`. `Err(404)` when the repository is
/// outside that space or does not exist, both with the same answer. `Err(500)` when the store fails.
async fn reach(config: &Config, principal: &str, owner: &str, name: &str) -> Result<Space, u16> {
    let space = match space_of(config, principal).await {
        Ok(Some(space)) if space.owns(owner) => space,
        Ok(_) => return Err(404),
        Err(()) => return Err(500),
    };
    if let Some(registry) = config.registry.clone() {
        let (o, n, tenant) = (
            owner.to_string(),
            name.to_string(),
            space.tenant().map(str::to_string),
        );
        let known =
            tokio::task::spawn_blocking(move || registry.exists(&o, &n, tenant.as_deref())).await;
        match known {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return Err(404),
            _ => return Err(500),
        }
    }
    Ok(space)
}

/// `refs.list`: `principal\nowner\nname`. `refs.protect`: the same and a fourth line, the ref to protect. Both
/// answer the default branch on the first line, then each named protected ref on its own line. `refs.protect`
/// answers 201 when it added the ref and 200 when it was protected already. 400 for a bad ref name, 404 for a
/// repository outside the principal's space, 409 when the repository holds as many named refs as it may, 501
/// without a registry, and 500 when the store fails.
async fn refs_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(1024).await else {
        return;
    };
    let protect = call.head.op == "refs.protect";
    let text = String::from_utf8_lossy(&body).into_owned();
    let lines: Vec<&str> = text.split('\n').collect();
    let (principal, owner, name, wanted) = match (protect, lines.as_slice()) {
        (false, [p, o, n]) => (*p, *o, *n, None),
        (true, [p, o, n, r]) => (*p, *o, *n, Some(r.to_string())),
        _ => {
            let _ = call.respond(400, b"").await;
            return;
        }
    };
    if !valid_component(owner) || !valid_component(name) {
        let _ = call.respond(400, b"").await;
        return;
    }
    let repo = config
        .root
        .join("repos")
        .join(owner)
        .join(format!("{name}.git"));
    let status = match reach(config, principal, owner, name).await {
        Ok(_) if repo.join("HEAD").is_file() => None,
        Ok(_) => Some(404),
        Err(status) => Some(status),
    };
    if let Some(status) = status {
        let _ = call.respond(status, b"").await;
        return;
    }
    let (registry, o, n) = (config.registry.clone(), owner.to_string(), name.to_string());
    let answer = tokio::task::spawn_blocking(move || {
        let mut status = 200;
        if let Some(r) = &wanted {
            if !crate::refs::valid_ref_name(r) {
                return Ok((400, String::new()));
            }
            let Some(registry) = &registry else {
                return Ok((501, String::new()));
            };
            match registry.protect_ref(&o, &n, r, crate::refs::MAX_NAMED) {
                Ok(Protect::Added) => status = 201,
                Ok(Protect::Held) => {}
                Ok(Protect::Full) => return Ok((409, String::new())),
                Err(_) => return Err(()),
            }
        }
        let default = crate::refs::default_ref(&repo).ok_or(())?;
        let named = match &registry {
            Some(registry) => registry.protected_refs(&o, &n).map_err(|_| ())?,
            None => Vec::new(),
        };
        let mut out = vec![default];
        out.extend(named);
        Ok((status, out.join("\n")))
    })
    .await;
    let (status, reply) = match answer {
        Ok(Ok(answer)) => answer,
        _ => (500, String::new()),
    };
    let _ = call.respond(status, reply.as_bytes()).await;
}

/// `repo.create`: `principal\nowner\nname` -> 201 `owner`; 404 when the owner is outside the principal's
/// space; 409 when the name is taken in it; 400 bad input. An agent may leave the owner empty, and gets its
/// tenant ID.
async fn repo_create(config: &Config, mut call: Call) {
    let body = match call.read_body(1024).await {
        Ok(b) => b,
        Err(_) => return,
    };
    let text = String::from_utf8_lossy(&body).into_owned();
    let lines: Vec<&str> = text.split('\n').collect();
    let [principal, owner, name] = lines.as_slice() else {
        let _ = call.respond(400, b"").await;
        return;
    };
    if !valid_component(name) || !(owner.is_empty() || valid_component(owner)) {
        let _ = call.respond(400, b"").await;
        return;
    }
    let space = match space_of(config, principal).await {
        Ok(Some(space)) => space,
        Ok(None) => {
            let _ = call.respond(404, b"").await;
            return;
        }
        Err(()) => {
            let _ = call.respond(500, b"").await;
            return;
        }
    };
    let owner = match (&space, owner.is_empty()) {
        (Space::Tenant(t), true) => t.clone(),
        (Space::Development, true) => {
            let _ = call.respond(400, b"").await;
            return;
        }
        (_, false) => owner.to_string(),
    };
    // Another tenant's ID, or any owner outside this space: refused before any lookup, so the answer says
    // nothing about what exists there.
    if !space.owns(&owner) {
        let _ = call.respond(404, b"").await;
        return;
    }
    let status = create(config, &owner, name, space.tenant()).await;
    let _ = call.respond(status, owner.as_bytes()).await;
}

async fn create(config: &Config, owner: &str, name: &str, tenant: Option<&str>) -> u16 {
    let Some(registry) = config.registry.clone() else {
        return create_on_disk(config, owner, name).await;
    };
    let (o, n, t) = (
        owner.to_string(),
        name.to_string(),
        tenant.map(str::to_string),
    );
    let reg = registry.clone();
    match tokio::task::spawn_blocking(move || reg.register(&o, &n, t.as_deref())).await {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => return 409,
        _ => return 500,
    }
    let status = create_on_disk(config, owner, name).await;
    if status != 201 {
        let (o, n) = (owner.to_string(), name.to_string());
        let _ = tokio::task::spawn_blocking(move || registry.unregister(&o, &n)).await;
    }
    status
}

async fn create_on_disk(config: &Config, owner: &str, name: &str) -> u16 {
    let owner_dir = config.root.join("repos").join(owner);
    if tokio::fs::create_dir_all(&owner_dir).await.is_err() {
        return 500;
    }
    let repo = owner_dir.join(format!("{name}.git"));
    if repo.exists() {
        return 409;
    }
    let init = Command::new("git")
        .args(["init", "--bare", "--initial-branch=main", "--"])
        .arg(&repo)
        .output()
        .await;
    if !matches!(init, Ok(o) if o.status.success()) {
        return 500;
    }
    // git-http-backend otherwise disables receive-pack for unauthenticated CGI.
    let cfg = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["config", "http.receivepack", "true"])
        .output()
        .await;
    if matches!(cfg, Ok(o) if o.status.success()) {
        201
    } else {
        500
    }
}

/// An error answer in the `git.backend` shape: an empty header block, then the message.
async fn reject(responder: melt_quic::Responder, status: u16, msg: &[u8]) {
    let mut body = b"\n\n".to_vec();
    body.extend_from_slice(msg);
    let _ = responder.respond(status, &body).await;
}

async fn git_backend(config: &Config, call: Call) {
    let (mut recv, responder) = call.split();
    let Ok((head, rest)) = read_head(&mut recv).await else {
        reject(responder, 400, b"bad request header").await;
        return;
    };
    let mut fields = head.split('\t');
    let (method, path, query, content_type, length, principal) = (
        fields.next().unwrap_or(""),
        fields.next().unwrap_or(""),
        fields.next().unwrap_or(""),
        fields.next().unwrap_or(""),
        fields.next().unwrap_or(""),
        fields.next().unwrap_or(""),
    );
    if !matches!(method, "GET" | "POST") || !valid_repo_path(&config.root, path) {
        reject(responder, 404, b"not found").await;
        return;
    }
    let mut parts = path.trim_start_matches('/').splitn(3, '/');
    let owner = parts.next().unwrap_or("").to_string();
    let repo = parts
        .next()
        .unwrap_or("")
        .trim_end_matches(".git")
        .to_string();
    // The tenant comes from the principal, never from the path. A repository outside the principal's space
    // answers exactly as one that does not exist.
    match reach(config, principal, &owner, &repo).await {
        Ok(_) => {}
        Err(404) => {
            reject(responder, 404, b"not found").await;
            return;
        }
        Err(_) => {
            reject(responder, 500, b"registry unavailable").await;
            return;
        }
    }
    // A push runs the protected-ref hook. Git skips a missing hook without a word, so a missing one refuses.
    let mut named = Vec::new();
    if path.ends_with("/git-receive-pack") {
        if !crate::refs::hook_installed(&config.root) {
            reject(responder, 500, b"protected-ref hook unavailable").await;
            return;
        }
        if let Some(registry) = config.registry.clone() {
            let (o, n) = (owner.clone(), repo.clone());
            match tokio::task::spawn_blocking(move || registry.protected_refs(&o, &n)).await {
                Ok(Ok(refs)) => named = refs,
                _ => {
                    reject(responder, 500, b"registry unavailable").await;
                    return;
                }
            }
        }
    }
    let Ok(hook_env) = crate::refs::hook_env(&config.root, &named) else {
        reject(responder, 500, b"protected-ref hook unavailable").await;
        return;
    };
    let mut cmd = Command::new(&config.git_backend);
    cmd.env_clear()
        .envs(hook_env)
        // The hook runs `git`. PATH carries no secret.
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_PROJECT_ROOT", config.root.join("repos"))
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", path)
        .env("REQUEST_METHOD", method)
        .env("QUERY_STRING", query)
        .env("CONTENT_TYPE", content_type)
        .env("REMOTE_USER", principal);
    if !length.is_empty() {
        cmd.env("CONTENT_LENGTH", length);
    }
    let Ok(mut child) = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        reject(responder, 502, b"backend failed to start").await;
        return;
    };
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        reject(responder, 502, b"backend pipes unavailable").await;
        return;
    };

    // Request body into the backend, as it arrives.
    let feeder = tokio::spawn(async move {
        if stdin.write_all(&rest).await.is_err() {
            return;
        }
        let _ = tokio::io::copy(&mut recv, &mut stdin).await;
        let _ = stdin.shutdown().await;
    });

    // The backend's CGI header block, then its body, back to the API.
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let boundary = loop {
        if let Some(found) = cgi_boundary(&buf) {
            break found;
        }
        if buf.len() > MAX_HEAD {
            reject(responder, 502, b"backend header too large").await;
            return;
        }
        match stdout.read(&mut chunk).await {
            Ok(0) | Err(_) => {
                reject(responder, 502, b"backend ended early").await;
                return;
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let Some((status, headers)) = parse_cgi_head(&buf[..boundary.0]) else {
        reject(responder, 502, b"backend header malformed").await;
        return;
    };
    let Ok(mut out) = responder.start(status).await else {
        return;
    };
    let mut block = headers;
    block.push_str("\n\n");
    if out.write_all(block.as_bytes()).await.is_err()
        || out
            .write_all(&buf[boundary.0 + boundary.1..])
            .await
            .is_err()
    {
        return;
    }
    let _ = tokio::io::copy(&mut stdout, &mut out).await;
    let _ = out.finish().await;
    let _ = feeder.await;
    let _ = child.wait().await;
}

/// A path names one repository and one smart-HTTP endpoint inside it, and nothing else: no dot segments, no
/// dumb-protocol file paths, so no input can reach past the repository the owner check approved.
fn valid_repo_path(root: &std::path::Path, path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    let mut parts = rest.splitn(3, '/');
    let (Some(owner), Some(repo_git), Some(endpoint)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if !matches!(
        endpoint,
        "info/refs" | "git-upload-pack" | "git-receive-pack"
    ) {
        return false;
    }
    let Some(repo) = repo_git.strip_suffix(".git") else {
        return false;
    };
    valid_component(owner)
        && valid_component(repo)
        && clean_line(path)
        && root
            .join("repos")
            .join(owner)
            .join(repo_git)
            .join("HEAD")
            .is_file()
}

fn cgi_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| (p, 4))
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2)))
}

/// The status and the allowed headers, one `name: value` per line.
fn parse_cgi_head(head: &[u8]) -> Option<(u16, String)> {
    let text = std::str::from_utf8(head).ok()?;
    let mut status = 200;
    let mut out = Vec::new();
    for line in text.lines() {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("Status") {
            status = value.split_whitespace().next()?.parse().ok()?;
        } else if matches!(
            name.to_ascii_lowercase().as_str(),
            "content-type" | "cache-control" | "expires" | "pragma"
        ) && clean_line(value)
        {
            out.push(format!(
                "{}: {}",
                name.trim().to_ascii_lowercase(),
                value.trim()
            ));
        }
    }
    Some((status, out.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgi_headers_are_filtered_and_status_is_read() {
        let (status, headers) =
            parse_cgi_head(b"Status: 404 Not Found\r\nContent-Type: text/plain\r\nX-Evil: 1")
                .unwrap();
        assert_eq!(status, 404);
        assert_eq!(headers, "content-type: text/plain");
        assert_eq!(parse_cgi_head(b"Content-Type: a").unwrap().0, 200);
        assert!(parse_cgi_head(b"no colon here").is_none());
    }

    #[test]
    fn boundary_finds_either_line_ending() {
        assert_eq!(cgi_boundary(b"a: b\r\n\r\nbody"), Some((4, 4)));
        assert_eq!(cgi_boundary(b"a: b\n\nbody"), Some((4, 2)));
        assert_eq!(cgi_boundary(b"a: b\n"), None);
    }

    #[test]
    fn a_repository_path_names_one_smart_http_endpoint() {
        let root =
            std::env::temp_dir().join(format!("platform-worker-path-{}", std::process::id()));
        let repo = root.join("repos/acme/app.git");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        for ok in [
            "/acme/app.git/info/refs",
            "/acme/app.git/git-upload-pack",
            "/acme/app.git/git-receive-pack",
        ] {
            assert!(valid_repo_path(&root, ok), "{ok}");
        }
        for bad in [
            "/acme/app.git/../../other/app.git/info/refs",
            "/acme/app.git/HEAD",
            "/acme/app.git/objects/info/packs",
            "/acme/app.git/info/refs/",
            "/acme/app.git",
            "/acme/missing.git/info/refs",
            "acme/app.git/info/refs",
        ] {
            assert!(!valid_repo_path(&root, bad), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_space_owns_only_its_own_names() {
        let t = "6f1c2e7a-0000-4000-8000-000000000001";
        let tenant = Space::Tenant(t.to_string());
        assert!(tenant.owns(t));
        assert!(!tenant.owns(&t.to_ascii_uppercase()));
        assert!(!tenant.owns("6f1c2e7a-0000-4000-8000-000000000002"));
        assert!(!tenant.owns("acme"));
        assert!(Space::Development.owns("acme"));
        assert!(!Space::Development.owns(t));
        assert!(!Space::Development.owns(&t.to_ascii_uppercase()));
    }

    #[test]
    fn bundle_needs_three_parts() {
        assert!(parse_bundle("a\n====\nb\n====\nc").is_some());
        assert!(parse_bundle("a\n====\nb").is_none());
    }
}
