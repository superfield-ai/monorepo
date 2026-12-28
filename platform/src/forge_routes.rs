//! The edge's side of the forge: its API routes and its four pages (`docs/prototypes/forge-prototype-plan.md` §4.8,
//! §4.10).
//!
//! **Off by default.** `routes` adds nothing unless `PLATFORM_FORGE_CONFIG` is set (`superfield_platform::forge::
//! config`). Every path below then answers as it did before the forge existed, at the auth layer and at the router.
//!
//! **Who may call.**
//! - A command takes an agent's session at the auth layer, like every other Platform write. A browser's cookie never
//!   reaches one.
//! - A read takes an agent's session or a paired browser's cookie. The auth layer lets it through and `identify` checks
//!   it, as the catalog's routes do, because a browser holds no bearer.
//! - A page takes a browser's cookie. Without one it answers the page that proves which browser this is.
//!
//! This side reads no repository and no database. It checks the caller and its scope, reads the parameters and asks the
//! worker (`forge_worker.rs`), which decides what the caller may reach.

use std::sync::Arc;

use melt_http::{header, Request, Response, Router, StatusCode};
use serde_json::{json, Map, Value};
use superfield_platform::forge::api::{self, Effect, ForgeOp, Standing};
use superfield_platform::forge::pages;
use superfield_platform::forge::views;

use crate::api_catalog::{identify, Caller};
use crate::dave;
use crate::edge::{record_refusal, Api};
use crate::registry::uuid_shape;

/// The largest command body: a ticket's six fields of 64 KiB, and their JSON escapes. The worker's limit is above it.
const MAX_BODY: usize = 768 * 1024;
/// The longest parameter in a path or a query.
const MAX_PARAM: usize = 512;

// Plan: the platform-forge-* features with a route, platform-forge-pages and platform-forge-project-reader-role
//       (forge plan §4.8, §4.10; owner decisions 5, 6 and 10)
// Intent: agents act by API, and humans read four pages in a paired browser.
// Approach: the routes are the rows of `forge::api::OPERATIONS`, so the table, the routes and the catalog cannot
//           disagree. A page is one worker operation that answers a whole document.
// Status: implemented. `tests/forge_tenants.rs` sends every operation and opens every page, as the owner and as another
//         organization. A new operation needs a row there, an arm in `forge_worker.rs` and a case in that test, and
//         nothing here.
/// Add the forge's routes, when it is on.
pub fn routes(mut router: Router, api: &Arc<Api>) -> Router {
    if !api.forge {
        return router;
    }
    for op in api::OPERATIONS {
        if op.standing == Standing::Exists {
            continue;
        }
        let api = api.clone();
        router = match op.effect {
            Effect::Read => router.get(op.path, move |req| read(api.clone(), op, req)),
            Effect::Command => router.post(op.path, move |req| command(api.clone(), op, req)),
        };
    }
    let api = api.clone();
    let t = api.clone();
    router
        .get("/projects/:id/tickets/:ticket", move |req| {
            page(t.clone(), req)
        })
        .get("/projects/:id/:page", move |req| page(api.clone(), req))
}

/// Whether the auth layer lets a request through because its route checks the caller itself. Only the forge's reads and
/// pages do, and only while the forge is on.
pub fn checks_its_caller(req: &Request) -> bool {
    req.method().as_str() == "GET" && (is_page(req.path()) || is_read(req.path()))
}

fn is_read(path: &str) -> bool {
    api::OPERATIONS.iter().any(|op| {
        op.effect == Effect::Read && op.standing != Standing::Exists && api::covers(op, path)
    })
}

fn is_page(path: &str) -> bool {
    path.strip_prefix("/projects/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(id, page)| {
            uuid_shape(id).is_some()
                && (pages::page(page).is_some() || ticket_of(page).is_some() || is_board(page))
        })
}

/// Whether a path segment after `/projects/<id>/` is the board's page. It is one only while the forge's file has a
/// `pages` block (owner decision 22). Without it the path is an unknown one, as before.
fn is_board(page: &str) -> bool {
    page == views::BOARD_PAGE && crate::next::pages_on()
}

/// The ticket a page path names after `/projects/<id>/`: `tickets/<ticket>`, one segment of plain characters.
fn ticket_of(rest: &str) -> Option<&str> {
    let id = rest.strip_prefix("tickets/")?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_');
    (!id.is_empty() && id.len() <= 128 && id.bytes().all(plain)).then_some(id)
}

/// The caller as the worker reads it.
fn caller_json(caller: &Caller) -> Value {
    match caller {
        Caller::Member { agent, scopes } => {
            json!({ "kind": "member", "agent": agent, "scopes": scopes })
        }
        Caller::Browser { address, scopes } => {
            json!({ "kind": "browser", "address": address, "scopes": scopes })
        }
    }
}

/// `text` with its percent escapes read. `None` when an escape is broken, when the bytes are not UTF-8, or when the
/// value is too long.
fn decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let digit = |b: Option<u8>| char::from(b?).to_digit(16);
            let (high, low) = (digit(bytes.next())?, digit(bytes.next())?);
            out.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok().filter(|s| s.len() <= MAX_PARAM)
}

/// One query value. The outer `None` is a value that cannot be read.
fn query(req: &Request, name: &str) -> Option<Option<String>> {
    let found = req
        .head
        .uri
        .query()
        .unwrap_or("")
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == name);
    match found {
        None => Some(None),
        Some((_, value)) => decode(value).map(Some),
    }
}

/// The path parameters of `op`, by name. `:id` is the project.
fn path_params(op: &ForgeOp, req: &Request) -> Result<Map<String, Value>, Box<Response>> {
    let mut out = Map::new();
    for name in op.path.split('/').filter_map(|seg| seg.strip_prefix(':')) {
        let value = req.param(name).and_then(decode);
        let Some(value) = value else {
            return Err(Box::new(dave::refuse(
                StatusCode::BAD_REQUEST,
                "invalid_path",
            )));
        };
        if name == "id" {
            if uuid_shape(&value).is_none() {
                return Err(Box::new(dave::refuse(StatusCode::NOT_FOUND, "not_found")));
            }
            out.insert("project".into(), value.to_ascii_lowercase().into());
        } else {
            out.insert(name.into(), value.into());
        }
    }
    Ok(out)
}

/// A read of the forge, for an agent or a project reader.
async fn read(api: Arc<Api>, op: &'static ForgeOp, req: Request) -> Response {
    let caller = match identify(&api, &req).await {
        Ok(c) => c,
        Err(refused) => return *refused,
    };
    // A browser holds no session scope. Its grant is checked where the project is (`forge_worker.rs`).
    if let (Caller::Member { scopes, .. }, Some(scope)) = (&caller, op.scope) {
        if !scopes.iter().any(|s| s == scope) {
            let status = StatusCode::FORBIDDEN;
            let why = format!("missing_scope:{scope}");
            record_refusal(api.audit.as_ref(), &req, status, &why).await;
            return dave::refuse(status, "forbidden");
        }
    }
    let mut input = match path_params(op, &req) {
        Ok(p) => p,
        Err(refused) => return *refused,
    };
    input.insert("caller".into(), caller_json(&caller));
    let bad = |code| dave::refuse(StatusCode::BAD_REQUEST, code);
    match query(&req, "limit") {
        Some(None) => {}
        Some(Some(text)) => match text.parse::<u32>() {
            Ok(n) if n > 0 => {
                input.insert("limit".into(), n.into());
            }
            _ => return bad("invalid_limit"),
        },
        None => return bad("invalid_limit"),
    }
    match query(&req, "after") {
        Some(None) => {}
        Some(Some(cursor)) => {
            input.insert("after".into(), cursor.into());
        }
        None => return bad("invalid_cursor"),
    }
    // The entries of one topic.
    if op.id == "pages.entries" {
        match query(&req, "topic") {
            Some(None) => {}
            Some(Some(topic)) => {
                input.insert("topic".into(), topic.into());
            }
            None => return bad("invalid_topic"),
        }
    }
    // A run's path names no project.
    if op.id == "ci.runs" {
        match query(&req, "project_id").flatten() {
            Some(id) if uuid_shape(&id).is_some() => {
                input.insert("project".into(), id.to_ascii_lowercase().into());
            }
            Some(_) => return dave::refuse(StatusCode::NOT_FOUND, "not_found"),
            None => return bad("project_id_required"),
        }
    }
    let trace = dave::trace_of(&req);
    dave::worker(
        &api,
        &format!("forge.{}", op.id),
        &Value::Object(input),
        &trace,
    )
    .await
}

/// A command of the forge, for an agent only.
async fn command(api: Arc<Api>, op: &'static ForgeOp, req: Request) -> Response {
    let (agent, scopes) = match dave::caller(&req) {
        Ok(c) => c,
        Err((status, code)) => return dave::refuse(status, code),
    };
    if let Some(scope) = op.scope {
        if let Some(refused) = crate::edge::require_scope(&api, &req, scope).await {
            return refused;
        }
    }
    let Some(key) = req.header("idempotency-key").map(str::to_string) else {
        return dave::refuse(StatusCode::BAD_REQUEST, "idempotency_key_required");
    };
    let mut input = match path_params(op, &req) {
        Ok(p) => p,
        Err(refused) => return *refused,
    };
    let trace = dave::trace_of(&req);
    let Some(body) = dave::body_json(req, MAX_BODY).await else {
        return dave::refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    input.insert(
        "caller".into(),
        caller_json(&Caller::Member { agent, scopes }),
    );
    input.insert("key".into(), key.into());
    input.insert("body".into(), body);
    dave::worker(
        &api,
        &format!("forge.{}", op.id),
        &Value::Object(input),
        &trace,
    )
    .await
}

/// `GET /projects/<id>/<code|ci|tickets|queue>`, and `board` with the `pages` block: one page for a paired browser
/// that is a reader of the project.
async fn page(api: Arc<Api>, req: Request) -> Response {
    let missing = || melt_http::text(StatusCode::NOT_FOUND, "not found");
    // A path the auth layer did not let through as a page needed a session, and it is no page.
    if !is_page(req.path()) {
        return missing();
    }
    let Some((address, scopes)) = crate::edge::browser_of(&api, &req).await else {
        return crate::edge::forge_proof_page(StatusCode::UNAUTHORIZED);
    };
    let mut asked = Map::new();
    for name in [
        "repository",
        "branch",
        "after",
        "commits_after",
        "questions_after",
        // A stored version of the board that is not live, for a preview.
        "version",
    ] {
        match query(&req, name) {
            Some(None) => {}
            Some(Some(value)) => {
                asked.insert(name.into(), value.into());
            }
            None => return melt_http::text(StatusCode::BAD_REQUEST, "bad request"),
        }
    }
    let input = json!({
        "caller": caller_json(&Caller::Browser { address, scopes }),
        "project": req.param("id").unwrap_or("").to_ascii_lowercase(),
        // A ticket's page is the fifth model. The path names the ticket where the others name the page.
        "page": if req.param("ticket").is_some() { Some(pages::TICKET.id) } else { req.param("page") },
        "ticket": req.param("ticket"),
        "query": asked,
    });
    let trace = dave::trace_of(&req);
    match dave::worker_doc(&api, "forge.page", &input, &trace).await {
        Some((200, doc)) => match doc["html"].as_str() {
            Some(html) => document(html.to_string(), doc["sheet"] == true),
            None => melt_http::text(StatusCode::BAD_GATEWAY, "unavailable"),
        },
        // This browser is no longer the one an agent is paired with.
        Some((403, _)) => crate::edge::forge_proof_page(StatusCode::FORBIDDEN),
        Some((404, _)) => missing(),
        Some((409, _)) => {
            melt_http::text(StatusCode::CONFLICT, "open the page again from its start")
        }
        _ => melt_http::text(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

/// A page's response. The policy allows its own style and nothing else: no script, no form, no request and no frame.
/// `sheet` says the worker drew the page with Platform's one style sheet (owner decision 22, the `pages` block). The
/// policy then names that sheet by its hash in place of `'unsafe-inline'`, so no other style and no `style`
/// attribute applies. Without the block the header is the one it was.
fn document(body: String, sheet: bool) -> Response {
    static HASHED: std::sync::OnceLock<Option<header::HeaderValue>> = std::sync::OnceLock::new();
    let hashed = HASHED
        .get_or_init(|| header::HeaderValue::from_str(&views::content_security_policy()).ok())
        .clone();
    let policy = match (sheet, hashed) {
        (false, _) => header::HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'",
        ),
        (true, Some(policy)) => policy,
        // No policy that names the sheet could be made, so no style is allowed at all.
        (true, None) => header::HeaderValue::from_static(
            "default-src 'none'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'",
        ),
    };
    let mut res = http::Response::new(melt_http::full(body));
    let h = res.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        h.insert(name, header::HeaderValue::from_static(value));
    }
    h.insert(header::CONTENT_SECURITY_POLICY, policy);
    res
}
