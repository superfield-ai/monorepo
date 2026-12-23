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

use crate::git_audit::Audit;
use crate::pairing::{self, State};
use crate::registry::{uuid_shape, Protect, Registry};
use crate::wire::{
    self, clean_line, read_head, valid_component, valid_repo_name, GitHeaders, GitRequest,
    PairingAddress, PairingKey, PairingState, RefsAnswer, RefsRequest, RepoCreate, RepoCreated,
    MAX_HEAD,
};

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
    /// Dave's model provider, from `PLATFORM_DAVE_*`. `None` when Dave is not configured.
    pub dave: Option<Arc<crate::dave::Dave>>,
    /// The repository and tenant size caps a push must fit in.
    pub sizes: Arc<crate::quota::SizeCaps>,
    /// melt-data's audit log. Every push and fetch is recorded in it. Present exactly when `registry` is.
    pub audit: Option<Arc<melt_data::audit::AuditLog>>,
    /// The service request dispatcher and its executor (`dispatch.rs`). Present when `registry` is and
    /// `PLATFORM_EXECUTOR_URL` names an executor or a Blueprint release is configured.
    pub dispatcher: Option<Arc<crate::dispatch::Dispatcher>>,
    /// The pinned Blueprint release, from `PLATFORM_BLUEPRINT_RELEASE_DIR` (`blueprint.rs`). Audit admission pins
    /// it for a Blueprint profile.
    pub blueprint: Option<Arc<crate::blueprint::Release>>,
    /// The customer deployment executor, for the application list, health and removal calls (`live_traffic.rs`).
    pub deploys: Option<Arc<crate::deploy_executor::DeployExecutor>>,
    /// The forge's configuration, from `PLATFORM_FORGE_CONFIG`. `None` while the forge is off, and every `forge.*`
    /// operation is then an unknown one (`forge_worker.rs`).
    pub forge: Option<Arc<superfield_platform::forge::config::ForgeConfig>>,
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
        "billing.page" | "billing.checkout" | "payments.settle" | "mockpay.show"
        | "mockpay.confirm" => payments_op(&config, call).await,
        "credit.device_challenge" | "credit.decide" | "credit.accept" | "credit.ledger" => {
            credit_op(&config, call).await
        }
        "claim.challenge"
        | "claim.submit"
        | "session.challenge"
        | "session.submit"
        | "agent.get"
        | "recovery.challenge"
        | "recovery.submit"
        | "browser.challenge"
        | "browser.submit"
        | "recovery_key.challenge"
        | "recovery_key.submit"
        | "agent_enrollment.challenge"
        | "agent_enrollment.submit"
        | "organization_restore.challenge"
        | "organization_restore.submit" => claims_op(&config, call).await,
        "dave.open" | "dave.get" | "dave.message" => crate::dave::worker_op(&config, call).await,
        "dave.retention_get" | "dave.retention_put" | "dave.retention_expire" => {
            crate::conversation_retention::worker_op(&config, call).await
        }
        "request.submit"
        | "request.get"
        | "request.cancel"
        | "request.artifact_download"
        | "request.results_get"
        | "request.logs_get"
        | "request.digest_download"
        | "request.snapshot_get"
        | "request.snapshot_file"
        | "request.retention_cleanup"
        | "request.dispatch"
        | "request.dispatch_get" => crate::requests::worker_op(&config, call).await,
        "project.create" | "project.get" | "project.list" | "project.attach" | "project.enable"
        | "project.disable" => crate::projects::worker_op(&config, call).await,
        "telemetry.enroll"
        | "telemetry.revoke"
        | "telemetry.ingest"
        | "telemetry.trace"
        | "telemetry.logs"
        | "telemetry.metrics"
        | "telemetry.retention_get"
        | "telemetry.retention_put"
        | "telemetry.retention_expire" => crate::telemetry::worker_op(&config, call).await,
        "deploy.list" | "deploy.health" | "deploy.remove" => {
            crate::live_traffic::worker_op(&config, call).await
        }
        "deploy.operator_provenance" | "deploy.operator_approval" => {
            crate::deploy_operator::worker_op(&config, call).await
        }
        "catalog.member" | "catalog.browser" | "catalog.owner" => {
            crate::api_catalog::worker_op(&config, call).await
        }
        "guide.read" => crate::guide::worker_op(&config, call).await,
        "surface.create"
        | "surface.list"
        | "surface.catalog"
        | "surface.get"
        | "surface.preview"
        | "surface.preview_page"
        | "surface.preview_action"
        | "surface.preview_report"
        | "surface.publish"
        | "surface.revoke"
        | "surface.page"
        | "surface.action" => crate::surfaces::worker_op(&config, call).await,
        "eula.terms" | "eula.accept" | "eula.withdraw" | "eula.rights" | "dataset.admit"
        | "dataset.get" | "model.train" | "model.get" => {
            crate::eula::worker_op(&config, call).await
        }
        op => match &config.forge {
            Some(forge) if op.starts_with("forge.") => {
                crate::forge_worker::worker_op(&config, forge, call).await
            }
            _ => {
                let _ = call.respond(404, b"unknown operation").await;
            }
        },
    }
}

/// `pairing.register` takes a [`PairingKey`]; `pairing.lookup` takes a [`PairingAddress`]. Both answer a
/// [`PairingState`]: 201 when newly registered, 200 when live, 410 when expired or revoked (`revoked` set),
/// 404 when unknown, 400 for a bad key or address, 500 when the store fails.
async fn pairing_op(config: &Config, mut call: Call, register: bool) {
    let Ok(body) = call.read_body(1024).await else {
        return;
    };
    let (address, key) = if register {
        match wire::parse::<PairingKey>(&body)
            .and_then(|r| Some((pairing::parse_public_key(&r.public_key)?, r.public_key)))
        {
            Some((raw, key)) => (pairing::address_of(&raw), Some(key)),
            None => {
                let _ = call.respond(400, b"").await;
                return;
            }
        }
    } else {
        match wire::parse::<PairingAddress>(&body).filter(|r| pairing::is_address(&r.address)) {
            Some(r) => (r.address, None),
            None => {
                let _ = call.respond(400, b"").await;
                return;
            }
        }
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
    let claimed = matches!(state, Ok(Ok(State::Claimed(_))));
    let (status, expires_at) = match state {
        Ok(Ok(State::Created(t))) => (201, t),
        Ok(Ok(State::Live(t) | State::Claimed(t))) => (200, t),
        Ok(Ok(State::Expired)) => (410, 0),
        Ok(Ok(State::Revoked)) => (410, 0),
        Ok(Ok(State::Unknown)) => (404, 0),
        _ => (500, 0),
    };
    // The answer says whether claims are on, or that a refused address was revoked.
    let answer = PairingState {
        address,
        expires_at,
        claims: !revoked && config.challenges.is_some(),
        revoked,
        claimed,
    };
    let _ = call
        .respond(status, wire::to_body(&answer).as_bytes())
        .await;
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

async fn credit_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(8192).await else {
        return;
    };
    let op = call.head.op.clone();
    let body = String::from_utf8_lossy(&body).into_owned();
    let (ledger, challenges, payments) = (
        config.billing.clone(),
        config.challenges.clone(),
        config.payments.clone(),
    );
    let (status, reply) = tokio::task::spawn_blocking(move || {
        let pool = ledger.as_ref().map(|l| &l.pool);
        crate::credit::handle(&op, &body, pool, challenges.as_deref(), payments.as_deref())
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
    let (registry, challenges, audit) = (
        config.registry.clone(),
        config.challenges.clone(),
        config.audit.clone(),
    );
    let answer = tokio::task::spawn_blocking(move || {
        let store = registry.as_deref().zip(challenges.as_deref());
        crate::claims::handle(&op, &body, store, audit.as_deref())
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

/// `refs.list`: a [`RefsRequest`] with no `ref_name`. `refs.protect`: one with the ref to protect. Both
/// answer a [`RefsAnswer`]: the default branch, then each named protected ref. `refs.protect`
/// answers 201 when it added the ref and 200 when it was protected already. 400 for a bad ref name, 404 for a
/// repository outside the principal's space, 409 when the repository holds as many named refs as it may, 501
/// without a registry, and 500 when the store fails.
async fn refs_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(1024).await else {
        return;
    };
    let protect = call.head.op == "refs.protect";
    let Some(RefsRequest {
        principal,
        owner,
        name,
        ref_name: wanted,
    }) = wire::parse(&body)
    else {
        let _ = call.respond(400, b"").await;
        return;
    };
    if protect != wanted.is_some() || !valid_component(&owner) || !valid_component(&name) {
        let _ = call.respond(400, b"").await;
        return;
    }
    let (principal, owner, name) = (principal.as_str(), owner.as_str(), name.as_str());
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
        let answer = RefsAnswer {
            default_ref: default,
            named_refs: named,
        };
        Ok((status, wire::to_body(&answer)))
    })
    .await;
    let (status, reply) = match answer {
        Ok(Ok(answer)) => answer,
        _ => (500, String::new()),
    };
    let _ = call.respond(status, reply.as_bytes()).await;
}

/// `repo.create`: a [`RepoCreate`] -> 201 [`RepoCreated`]; 404 when the owner is outside the principal's
/// space; 409 when the name is taken in it; 400 bad input. An agent may leave the owner empty, and gets its
/// tenant ID.
async fn repo_create(config: &Config, mut call: Call) {
    let body = match call.read_body(1024).await {
        Ok(b) => b,
        Err(_) => return,
    };
    let Some(RepoCreate {
        principal,
        owner,
        name,
    }) = wire::parse(&body)
    else {
        let _ = call.respond(400, b"").await;
        return;
    };
    let (status, owner) = create_as(config, &principal, &owner, &name).await;
    let _ = call
        .respond(status, wire::to_body(&RepoCreated { owner }).as_bytes())
        .await;
}

/// Create a repository for `principal`, under the same rules as `repo.create`. Returns the status and, on
/// 201, the owner. Dave files his repository requests through this, under the customer's own principal.
pub(crate) async fn create_as(
    config: &Config,
    principal: &str,
    owner: &str,
    name: &str,
) -> (u16, String) {
    // A name ending in ".git" is refused: it would be read as the repository without the suffix.
    if !valid_repo_name(name) || !(owner.is_empty() || valid_component(owner)) {
        return (400, String::new());
    }
    let space = match space_of(config, principal).await {
        Ok(Some(space)) => space,
        Ok(None) => return (404, String::new()),
        Err(()) => return (500, String::new()),
    };
    let owner = match (&space, owner.is_empty()) {
        (Space::Tenant(t), true) => t.clone(),
        (Space::Development, true) => return (400, String::new()),
        (_, false) => owner.to_string(),
    };
    // Another tenant's ID, or any owner outside this space: refused before any lookup, so the answer says
    // nothing about what exists there.
    if !space.owns(&owner) {
        return (404, String::new());
    }
    let status = create(config, &owner, name, space.tenant()).await;
    (status, owner)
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
        Ok(Err(e)) => {
            eprintln!("repo.create {owner}/{name}: registry: {e}");
            return 500;
        }
        Err(e) => {
            eprintln!("repo.create {owner}/{name}: registry task: {e}");
            return 500;
        }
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
    if let Some(why) = failed(init) {
        eprintln!("repo.create {owner}/{name}: git init: {why}");
        return 500;
    }
    // git-http-backend otherwise disables receive-pack for unauthenticated CGI.
    let cfg = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["config", "http.receivepack", "true"])
        .output()
        .await;
    if let Some(why) = failed(cfg) {
        eprintln!("repo.create {owner}/{name}: git config: {why}");
        return 500;
    }
    if config.forge.is_some() {
        return close_to_sharp_refs(repo, owner, name).await;
    }
    201
}

// Plan: platform-forge-serial-queue (docs/prototypes/forge-prototype-plan.md §4.5); the verb is Sharp's
//       (sharp-forge-plain-push-merge)
// Intent: the merge engine trusts its own refs, so no push may ever have written them.
// Approach: a repository is closed to such a push before its first one. A new repository belongs to no project yet, so
//           this runs for each one while the forge is on. A repository made earlier is closed when a ticket of it
//           first enters the queue (`forge_worker.rs`), or refused there by name.
// Status: implemented, compile only, untested. It does nothing while the forge is off.
/// Close a repository this request just made to pushes of Sharp's own refs. One that cannot be closed is taken away
/// again, so its name is free and nobody uses it unguarded.
async fn close_to_sharp_refs(repo: std::path::PathBuf, owner: &str, name: &str) -> u16 {
    let dir = repo.clone();
    let closed = tokio::task::spawn_blocking(move || sharp::forge::prepare_plain_push(&dir)).await;
    let why = match closed {
        Ok(Ok(())) => return 201,
        Ok(Err(e)) => e.to_string(),
        Err(e) => e.to_string(),
    };
    eprintln!("repo.create {owner}/{name}: prepare_plain_push: {why}");
    if let Err(e) = tokio::fs::remove_dir_all(&repo).await {
        eprintln!("repo.create {owner}/{name}: the unguarded repository stays on disk: {e}");
    }
    500
}

/// Why a Git command failed, with its own words, or `None` when it succeeded.
fn failed(out: std::io::Result<std::process::Output>) -> Option<String> {
    match out {
        Ok(o) if o.status.success() => None,
        Ok(o) => Some(format!(
            "{}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Some(e.to_string()),
    }
}

/// An error answer in the `git.backend` shape: an empty header record, then the message.
async fn reject(responder: melt_quic::Responder, status: u16, msg: &[u8]) {
    let mut body = wire::to_body(&GitHeaders::default()).into_bytes();
    body.extend_from_slice(b"\n\n");
    body.extend_from_slice(msg);
    let _ = responder.respond(status, &body).await;
}

async fn git_backend(config: &Config, call: Call) {
    let (mut recv, responder) = call.split();
    let Some((head, rest)) = read_head(&mut recv)
        .await
        .ok()
        .and_then(|(head, rest)| Some((wire::parse::<GitRequest>(head.as_bytes())?, rest)))
    else {
        reject(responder, 400, b"bad request header").await;
        return;
    };
    let (method, path, query, content_type, length, principal) = (
        head.method.as_str(),
        head.path.as_str(),
        head.query.as_str(),
        head.content_type.as_str(),
        head.content_length.as_str(),
        head.principal.as_str(),
    );
    let (content_encoding, git_protocol) =
        (head.content_encoding.as_str(), head.git_protocol.as_str());
    let mut audit = Audit::new(config.audit.as_ref(), method, path, query, principal);
    if !matches!(method, "GET" | "POST") || !valid_repo_path(&config.root, path) {
        audit.refused(404).await;
        reject(responder, 404, b"not found").await;
        return;
    }
    let mut parts = path.trim_start_matches('/').splitn(3, '/');
    let owner = parts.next().unwrap_or("").to_string();
    let repo = parts
        .next()
        .unwrap_or("")
        .strip_suffix(".git")
        .unwrap_or("")
        .to_string();
    // The tenant comes from the principal, never from the path. A repository outside the principal's space
    // answers exactly as one that does not exist.
    let space = match space_of(config, principal).await {
        Ok(Some(space)) if space.owns(&owner) => space,
        Ok(space) => {
            audit.set_tenant(space.as_ref().and_then(Space::tenant));
            audit.refused(404).await;
            reject(responder, 404, b"not found").await;
            return;
        }
        Err(()) => {
            audit.refused(500).await;
            reject(responder, 500, b"registry unavailable").await;
            return;
        }
    };
    audit.set_tenant(space.tenant());
    if let Some(registry) = config.registry.clone() {
        let tenant = space.tenant().map(str::to_string);
        let (o, n) = (owner.clone(), repo.clone());
        let known =
            tokio::task::spawn_blocking(move || registry.exists(&o, &n, tenant.as_deref())).await;
        if !matches!(known, Ok(Ok(true))) {
            audit.refused(404).await;
            reject(responder, 404, b"not found").await;
            return;
        }
    }
    // A push runs the protected-ref hook. Git skips a missing hook without a word, so a missing one refuses.
    let mut named = Vec::new();
    let mut forge_on = false;
    if path.ends_with("/git-receive-pack") {
        if !crate::refs::hook_installed(&config.root) {
            audit.refused(500).await;
            reject(responder, 500, b"protected-ref hook unavailable").await;
            return;
        }
        if let Some(registry) = config.registry.clone() {
            let (o, n) = (owner.clone(), repo.clone());
            let forge = config.forge.clone();
            let found = tokio::task::spawn_blocking(move || {
                let named = registry.protected_refs(&o, &n)?;
                // Asked only while the forge is on for the host. A failed lookup refuses the push.
                let governed = match forge {
                    Some(forge) => registry
                        .projects_beside(&o, &n)?
                        .iter()
                        .any(|project| forge.guards_trunk(project, &n)),
                    None => false,
                };
                Ok::<_, melt_pg::PgError>((named, governed))
            })
            .await;
            match found {
                Ok(Ok(found)) => (named, forge_on) = found,
                _ => {
                    audit.refused(500).await;
                    reject(responder, 500, b"registry unavailable").await;
                    return;
                }
            }
        }
    }
    let Ok(hook_env) = crate::refs::hook_env(&config.root, &named, forge_on) else {
        audit.refused(500).await;
        reject(responder, 500, b"protected-ref hook unavailable").await;
        return;
    };
    let push = match size_gate(config, method, path, query).await {
        Ok(push) => push,
        Err(message) => {
            audit.refused(413).await;
            reject_text(responder, 413, &message).await;
            return;
        }
    };
    // A push or fetch is recorded before the backend runs. If it cannot be, nothing runs.
    let input = match audit.begin(&mut recv, rest).await {
        Ok(input) => input,
        Err(e) => {
            eprintln!("git audit: refused a request that could not be recorded: {e}");
            reject(responder, 503, b"audit unavailable").await;
            return;
        }
    };
    let cgi = Cgi {
        method,
        path,
        query,
        content_type,
        length,
        content_encoding,
        git_protocol,
        principal,
        room: push.as_ref().map(|(_, room)| *room),
        hook_env: &hook_env,
    };
    match run_backend(config, &cgi, input, recv, responder, audit.holds_reply()).await {
        Ran::Streamed { status, ok, out } => {
            // The outcome row is written before the answer ends, so the client finishes after it.
            audit.fetched(status, ok).await;
            if let Some(out) = out {
                let _ = out.finish().await;
            }
        }
        Ran::Failed(responder, status, msg) => {
            audit.failed(status).await;
            reject(responder, status, msg).await;
        }
        Ran::Held {
            responder,
            status,
            headers,
            body,
        } => {
            // A push answers only once its outcome is recorded. A lost outcome is never reported as success.
            if !audit.pushed(status, &body).await {
                reject(responder, 500, b"the push outcome could not be recorded").await;
                return;
            }
            let Ok(mut out) = responder.start(status).await else {
                return;
            };
            let mut block = wire::to_body(&GitHeaders { headers });
            block.push_str("\n\n");
            if out.write_all(block.as_bytes()).await.is_ok() && out.write_all(&body).await.is_ok() {
                let _ = out.finish().await;
            }
        }
    }
}

/// The CGI request `git-http-backend` gets.
struct Cgi<'a> {
    method: &'a str,
    path: &'a str,
    query: &'a str,
    content_type: &'a str,
    length: &'a str,
    content_encoding: &'a str,
    git_protocol: &'a str,
    principal: &'a str,
    /// The room left under the size caps for a push. Git stops a bigger pack in flight.
    room: Option<u64>,
    /// The environment of the protected-ref hook (`refs.rs`).
    hook_env: &'a [(&'static str, std::ffi::OsString)],
}

/// How a backend run ended.
enum Ran {
    /// The answer was streamed to the API, all but its end. `ok` says whether the stream and the backend both
    /// ended cleanly. `out` is still open when the stream did not fail.
    Streamed {
        status: u16,
        ok: bool,
        out: Option<melt_quic::ResponseWriter>,
    },
    /// The backend failed before it answered. Nothing was sent yet.
    Failed(melt_quic::Responder, u16, &'static [u8]),
    /// The whole answer is held, unsent: the status, the allowed headers, and the body.
    Held {
        responder: melt_quic::Responder,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
}

/// Run `git-http-backend` for one request. `input` is what was read of the request body so far, and `recv`
/// carries the rest. With `hold`, the whole answer is read and returned unsent.
async fn run_backend(
    config: &Config,
    cgi: &Cgi<'_>,
    input: bytes::Bytes,
    mut recv: melt_quic::RecvStream,
    responder: melt_quic::Responder,
    hold: bool,
) -> Ran {
    let Cgi {
        method,
        path,
        query,
        content_type,
        length,
        content_encoding,
        git_protocol,
        principal,
        room,
        hook_env,
    } = *cgi;
    let mut cmd = Command::new(&config.git_backend);
    cmd.env_clear()
        .envs(hook_env.iter().map(|(k, v)| (*k, v)))
        // The hook runs `git`. PATH carries no secret.
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_PROJECT_ROOT", config.root.join("repos"))
        .env("GIT_HTTP_EXPORT_ALL", "1")
        // No system Git configuration, as for every Git the worker runs (`run_api` in main.rs).
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH_INFO", path)
        .env("REQUEST_METHOD", method)
        .env("QUERY_STRING", query)
        .env("CONTENT_TYPE", content_type)
        .env("REMOTE_USER", principal);
    if !length.is_empty() {
        cmd.env("CONTENT_LENGTH", length);
    }
    if let Some(room) = room {
        receive_limit(&mut cmd, room);
    }
    // git-http-backend inflates a gzip request itself, and reads the protocol version from `GIT_PROTOCOL`.
    if !content_encoding.is_empty() {
        cmd.env("HTTP_CONTENT_ENCODING", content_encoding);
    }
    if !git_protocol.is_empty() {
        cmd.env("GIT_PROTOCOL", git_protocol);
    }
    die_with_worker(&mut cmd);
    let mut child = match cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            eprintln!("git backend {}: {e}", config.git_backend.display());
            return Ran::Failed(responder, 502, b"backend failed to start");
        }
    };
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Ran::Failed(responder, 502, b"backend pipes unavailable");
    };

    // The backend runs under a reaper task so a broken request can stop it from the feeder.
    let (kill, killed) = tokio::sync::oneshot::channel::<()>();
    let reaper = tokio::spawn(async move {
        tokio::select! {
            status = child.wait() => status,
            Ok(()) = killed => {
                let _ = child.kill().await;
                child.wait().await
            }
        }
    });

    // Request body into the backend, as it arrives. A stream that fails, or ends short of the
    // CONTENT_LENGTH it promised, stops the backend at once. Git then never waits on a body that will not
    // come. Git applies refs only after the whole pack has arrived, so nothing was being applied.
    let expected: Option<u64> = length.parse().ok();
    let feeder = tokio::spawn(async move {
        let mut got = input.len() as u64;
        let mut whole = stdin.write_all(&input).await.is_ok();
        while whole {
            match recv.read_chunk(64 * 1024, true).await {
                Ok(Some(chunk)) => {
                    got += chunk.bytes.len() as u64;
                    // The backend stopped reading. Its own answer decides the outcome.
                    if stdin.write_all(&chunk.bytes).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    whole = expected.is_none_or(|len| got >= len);
                    break;
                }
                Err(_) => {
                    whole = false;
                }
            }
        }
        if whole {
            let _ = stdin.shutdown().await;
        } else {
            let _ = kill.send(());
        }
    });

    // The backend's CGI header block, then its body, back to the API.
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let boundary = loop {
        if let Some(found) = cgi_boundary(&buf) {
            break found;
        }
        if buf.len() > MAX_HEAD {
            return Ran::Failed(responder, 502, b"backend header too large");
        }
        match stdout.read(&mut chunk).await {
            Ok(0) | Err(_) => return Ran::Failed(responder, 502, b"backend ended early"),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let Some((status, headers)) = parse_cgi_head(&buf[..boundary.0]) else {
        return Ran::Failed(responder, 502, b"backend header malformed");
    };
    let mut body = buf.split_off(boundary.0 + boundary.1);
    if hold {
        // A push's answer is small: its report, and any progress lines. Read it whole.
        loop {
            if body.len() > crate::git_audit::MAX_PUSH_REPLY {
                return Ran::Failed(responder, 502, b"backend answer too large");
            }
            match stdout.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
                Err(_) => return Ran::Failed(responder, 502, b"backend ended early"),
            }
        }
        let _ = feeder.await;
        let _ = reaper.await;
        return Ran::Held {
            responder,
            status,
            headers,
            body,
        };
    }
    let failed = Ran::Streamed {
        status,
        ok: false,
        out: None,
    };
    let Ok(mut out) = responder.start(status).await else {
        drain_and_reap(stdout, feeder, reaper).await;
        return failed;
    };
    let mut block = wire::to_body(&GitHeaders { headers });
    block.push_str("\n\n");
    if out.write_all(block.as_bytes()).await.is_err() || out.write_all(&body).await.is_err() {
        drain_and_reap(stdout, feeder, reaper).await;
        return failed;
    }
    let copied = tokio::io::copy(&mut stdout, &mut out).await.is_ok();
    if !copied {
        // The API stopped listening. Git still runs to its own end and is never cut off in the middle of a
        // ref update. Without this read, a fetch whose client left kept `pack-objects` blocked forever.
        drain_and_reap(stdout, feeder, reaper).await;
        return failed;
    }
    let _ = feeder.await;
    let exited = matches!(reaper.await, Ok(Ok(s)) if s.success());
    Ran::Streamed {
        status,
        ok: exited,
        out: Some(out),
    }
}

/// Read and drop the rest of the backend's output, then wait for it to exit.
async fn drain_and_reap(
    mut stdout: tokio::process::ChildStdout,
    feeder: tokio::task::JoinHandle<()>,
    reaper: tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>,
) {
    let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
    let _ = feeder.await;
    let _ = reaper.await;
}

/// The kernel kills `git-http-backend` when the worker dies, however it dies.
///
/// The feeder stops a backend whose request breaks, and `kill_on_drop` stops it when the worker shuts down.
/// Neither runs when the worker is killed outright. The backend's stdin then ends. With a `CONTENT_LENGTH`,
/// Git 2.43's `git-http-backend` never checks for that end: it loops on empty reads at full CPU, forever,
/// under init. `PR_SET_PDEATHSIG` closes that gap. It fires when the thread that spawned the backend exits.
/// That is a runtime thread, which lives as long as the worker. Git's own children, such as `receive-pack`,
/// do not inherit it. A push whose request is whole still finishes its ref update.
#[cfg(target_os = "linux")]
fn die_with_worker(cmd: &mut Command) {
    let worker = std::process::id();
    // SAFETY: the hook makes only async-signal-safe system calls, prctl and getppid, and allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The worker may have died before the signal was armed. Then the backend must not run.
            if libc::getppid() as u32 != worker {
                return Err(std::io::Error::other("the worker is gone"));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_worker(_cmd: &mut Command) {}

/// A push holds its owner's lock while it runs, with the room left under the size caps. `Ok(None)` for a
/// request that is not a push. A push, or the advertisement that starts one, is refused once no room is
/// left. Git shows the message of a refused advertisement to the person pushing.
async fn size_gate(
    config: &Config,
    method: &str,
    path: &str,
    query: &str,
) -> Result<Option<(tokio::sync::OwnedMutexGuard<()>, u64)>, String> {
    let push = method == "POST" && path.ends_with("/git-receive-pack");
    let advert = method == "GET"
        && path.ends_with("/info/refs")
        && query.split('&').any(|kv| kv == "service=git-receive-pack");
    if !push && !advert {
        return Ok(None);
    }
    let mut parts = path.trim_start_matches('/').splitn(3, '/');
    let owner = parts.next().unwrap_or("").to_string();
    let name = parts
        .next()
        .unwrap_or("")
        .strip_suffix(".git")
        .unwrap_or("")
        .to_string();
    let guard = if push {
        Some(config.sizes.lock(&owner).await)
    } else {
        None
    };
    let (sizes, repos) = (config.sizes.clone(), config.root.join("repos"));
    let room = tokio::task::spawn_blocking(move || sizes.room(&repos, &owner, &name))
        .await
        .map_err(|_| "push refused: the size check failed.\n".to_string())?;
    match (room, guard) {
        (crate::quota::Room::Full(message), _) => Err(message),
        (crate::quota::Room::Bytes(room), Some(guard)) => Ok(Some((guard, room))),
        (crate::quota::Room::Bytes(_), None) => Ok(None),
    }
}

/// Git refuses an incoming pack larger than `room` as it arrives, and deletes its quarantine. The hook's
/// `core.hooksPath` (`refs::hook_env`) holds entry 0 of Git's config environment, so this one is entry 1.
fn receive_limit(cmd: &mut Command, room: u64) {
    cmd.env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_1", "receive.maxInputSize")
        .env("GIT_CONFIG_VALUE_1", room.to_string());
}

/// A refusal Git shows to the person: a plain text body.
async fn reject_text(responder: melt_quic::Responder, status: u16, message: &str) {
    let headers = vec![(
        "content-type".to_string(),
        "text/plain; charset=utf-8".to_string(),
    )];
    let mut body = wire::to_body(&GitHeaders { headers }).into_bytes();
    body.extend_from_slice(b"\n\n");
    body.extend_from_slice(message.as_bytes());
    let _ = responder.respond(status, &body).await;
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

/// The status and the allowed headers, as name and value pairs.
fn parse_cgi_head(head: &[u8]) -> Option<(u16, Vec<(String, String)>)> {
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
            out.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Some((status, out))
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
        assert_eq!(
            headers,
            [("content-type".to_string(), "text/plain".to_string())]
        );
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
