//! Stored company surfaces, executed preview evidence, and authorized publication and revocation
//! (`platform/docs/ui-scheme.md`, "The implemented surfaces"; feature `platform-surface-publication`).
//!
//! An agent proposes a Chord domain spec as data. Platform stores it as an immutable, tenant-scoped version,
//! executes the checks itself, and serves it only after the tenant's owner publishes it. Nothing in the spec is
//! code: Platform renders a fixed set of components, escapes every string, and serves its own two scripts.
//!
//! - **Versions are immutable and tenant-scoped.** A version is keyed by the tenant and the SHA-256 of the
//!   canonical spec plus the catalog operations it binds. A second tenant holding the same bytes holds its own
//!   row. The tenant always comes from the credential, never from a path, query, header or body.
//! - **Catalog-bound.** Creating a version runs the member's current catalog check (`api_catalog::check`) over
//!   the capabilities the spec actually names, so an unknown capability, a capability Platform does not offer, a
//!   stale policy digest and an operation the caller was never offered are refused. Every spec entity and field
//!   must exist in the catalog. Executable content (markup, script schemes, template expressions) and any
//!   component Platform cannot render are refused.
//! - **Executed evidence, never asserted.** A preview runs the Vamp gate order here (schema, vocabulary,
//!   bindings), runs every role against every declared action through the server's own action authority,
//!   renders every role and surface class and checks the rendered model for accessible names, and then issues a
//!   single-use browser proof per role and class. A real browser opens the preview page, clicks each control
//!   (each click is a server round trip that re-authorizes), tries every action the role lacks, measures
//!   its controls, and reports. Platform compares the report with what it rendered and with the action calls
//!   it served for that token. A digest or a report that does not match is recorded as a failure, never taken as
//!   proof. The report comes from the authorized publisher's browser and is not a protected-runner attestation:
//!   the evidence is advisory.
//! - **Authorized publication.** Only the tenant's owner publishes or revokes, by proof of possession of the
//!   active recovery key, as the owner catalog read does. The gate re-executes the server checks, requires a
//!   passing browser proof for each bound role and class whose rendered model still matches, and rechecks each
//!   bound audience's current catalog. A failed gate publishes nothing.
//! - **Rechecked on every serve and every action.** A page or an action is served only while the version is
//!   published, only to an audience the owner bound to a role, only against that audience's current catalog,
//!   and only for a render the browser proof still covers. The role comes from the binding, never from the
//!   request. An action runs through the server's authority again, by name and by capability.
//!
//! Routes (all open at the auth layer, because a browser holds a cookie and not a bearer; each authenticates
//! itself and refuses anything it cannot identify):
//! - `POST /v1/surfaces`, `GET /v1/surfaces`, `GET /v1/surfaces/:digest`, `GET /v1/surfaces/catalogs/browser`:
//!   a member's bearer.
//! - `POST /v1/surfaces/:digest/preview`: a member's bearer. Runs the checks and issues the browser proofs.
//! - `GET /v1/surfaces/:digest/preview?token=`, `POST .../preview/action`, `POST .../preview/report`: the
//!   single-use proof token for one role and class. It is a capability, bound to the tenant, digest, role and
//!   class, and it expires.
//! - `POST /v1/surfaces/:digest/publish`, `POST /v1/surfaces/:digest/revoke`: the owner's proof.
//! - `GET /v1/surfaces/:digest/page?class=`, `POST /v1/surfaces/:digest/actions/:name`: a member's bearer or a
//!   browser's session cookie.
//!
//! Worker operations: `surface.create`, `surface.list`, `surface.catalog`, `surface.get`, `surface.preview`,
//! `surface.preview_page`, `surface.preview_action`, `surface.preview_report`, `surface.publish`,
//! `surface.revoke`, `surface.page`, `surface.action`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_http::{header, Request, Response, StatusCode};
use melt_pg::Connection;
use melt_quic::Call;
use melt_ui::{
    ActionError, ActionResult, RoleScopedSurface, SurfaceClass, UiService, Validator, Verdict,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::api_catalog::{self, Audience, CheckRequest, ChordRef, Policy};
use crate::dave::{self, Answer};
use crate::edge::{Api, SCOPE_AGENT_SELF, SCOPE_GIT_READ, SCOPE_GIT_WRITE, SCOPE_REPO_CREATE};
use crate::registry::uuid_shape;
use crate::worker::Config;

// ---- Limits and constants ----

const MAX_BODY: usize = 96 * 1024;
const MAX_SPEC_BYTES: usize = 64 * 1024;
const MAX_NODES: usize = 400;
const MAX_DEPTH: usize = 12;
const MAX_ROLES: usize = 12;
const MAX_ACTIONS: usize = 50;
const MAX_VERSIONS_PER_TENANT: i64 = 200;
const MAX_LIVE_PROOFS: i64 = 200;
const PROOF_TTL_SECS: i64 = 600;
/// WCAG 2.2, target size (minimum), in CSS pixels.
const MIN_TARGET: f64 = 24.0;
/// Bump when the rendered model changes, so every browser proof of the old render stops counting.
const RENDERER_VERSION: &str = "1";
const NO_CONTENT_LABEL: &str = "No accessible content";
/// A phone is no wider than this when it proves a mobile surface. A desktop is no narrower than the second.
const MOBILE_MAX_WIDTH: f64 = 600.0;
const DESKTOP_MIN_WIDTH: f64 = 900.0;

/// The components Platform renders. Any other component the pinned contract names is refused when a version is
/// created, because Platform could not preview it.
const RENDERABLE: [&str; 9] = [
    "container",
    "stack",
    "grid",
    "heading",
    "text",
    "badge",
    "data-table",
    "action",
    "placeholder",
];

const CLASSES: [SurfaceClass; 2] = [SurfaceClass::Desktop, SurfaceClass::Mobile];

/// The tables. Versions and evidence are append-only: a trigger refuses every update and delete. A
/// publication moves from `published` to `revoked` once and records who and when. A proof token is a hash,
/// used once.
pub const DDL: &[&str] = &[
    "create table if not exists surface_versions (
        tenant_id uuid not null references tenants (tenant_id),
        spec_digest text not null check (spec_digest ~ '^[0-9a-f]{64}$'),
        audience text not null check (audience in ('member', 'browser')),
        name text not null,
        version integer not null check (version >= 1),
        spec jsonb not null,
        operations jsonb not null,
        catalog_policy_digest text not null,
        created_by uuid not null,
        created_at timestamptz not null default now(),
        primary key (tenant_id, spec_digest),
        unique (tenant_id, name, version)
    )",
    "create table if not exists surface_evidence (
        evidence_id bigserial primary key,
        tenant_id uuid not null,
        spec_digest text not null,
        kind text not null check (kind in ('vamp', 'role_journey', 'accessibility', 'responsive', 'browser')),
        subject text not null,
        passed boolean not null,
        render_digest text,
        evidence_digest text not null,
        detail jsonb not null,
        recorded_at timestamptz not null default now(),
        foreign key (tenant_id, spec_digest) references surface_versions (tenant_id, spec_digest)
    )",
    "create index if not exists surface_evidence_lookup
        on surface_evidence (tenant_id, spec_digest, kind, subject, evidence_id desc)",
    "create table if not exists surface_publications (
        tenant_id uuid not null,
        spec_digest text not null,
        state text not null check (state in ('published', 'revoked')),
        bindings jsonb not null,
        gate jsonb not null,
        published_by text not null,
        published_at timestamptz not null default now(),
        revoked_by text,
        revoked_at timestamptz,
        primary key (tenant_id, spec_digest),
        foreign key (tenant_id, spec_digest) references surface_versions (tenant_id, spec_digest),
        check ((state = 'revoked') = (revoked_at is not null))
    )",
    "create table if not exists surface_proofs (
        token_hash text primary key check (token_hash ~ '^[0-9a-f]{64}$'),
        tenant_id uuid not null,
        spec_digest text not null,
        role text not null,
        class text not null check (class in ('desktop', 'mobile')),
        render_digest text not null,
        actions jsonb not null default '[]',
        expires_at timestamptz not null,
        used_at timestamptz,
        created_at timestamptz not null default now(),
        foreign key (tenant_id, spec_digest) references surface_versions (tenant_id, spec_digest)
    )",
    "create or replace function surface_records_append_only() returns trigger language plpgsql as $$
    begin
        raise exception 'surface records are append-only: % is refused', tg_op using errcode = 'insufficient_privilege';
    end $$",
    "do $$
    begin
        if not exists (select 1 from pg_trigger where tgname = 'surface_versions_no_change'
                and tgrelid = 'surface_versions'::regclass) then
            create trigger surface_versions_no_change before update or delete on surface_versions
                for each row execute function surface_records_append_only();
        end if;
        if not exists (select 1 from pg_trigger where tgname = 'surface_evidence_no_change'
                and tgrelid = 'surface_evidence'::regclass) then
            create trigger surface_evidence_no_change before update or delete on surface_evidence
                for each row execute function surface_records_append_only();
        end if;
    end $$",
];

// ---- Canonical bytes and digests ----

fn write_canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                write_canonical(&m[k], out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(x, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// The spec's bytes with every object's keys sorted, so equal specs have equal digests.
pub fn canonical(v: &Value) -> String {
    let mut out = String::new();
    write_canonical(v, &mut out);
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The version's identity: the canonical spec, the catalog operations it binds, and the audience it is for.
pub fn spec_digest(spec: &Value, operations: &BTreeSet<String>, audience: Audience) -> String {
    let doc = json!({ "spec": spec, "operations": operations, "audience": audience.as_str() });
    sha256_hex(canonical(&doc).as_bytes())
}

fn digest_shape(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ---- Vetting a spec ----

fn refuse_with(status: u16, code: &str, detail: impl Into<String>) -> Answer {
    (status, json!({ "error": code, "detail": detail.into() }))
}

/// The JSON path of the first string that could carry executable or injected content, if any. Platform escapes
/// every string it renders, so this is the second layer: such a spec is refused before it is stored.
fn executable_content(v: &Value, path: &str) -> Option<String> {
    match v {
        Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            let bad = s.contains('<')
                || s.contains('>')
                || s.contains("{{")
                || s.contains("${")
                || s.contains('`')
                || s.chars().any(|c| c.is_control())
                || ["javascript:", "vbscript:", "data:", "file:"]
                    .iter()
                    .any(|scheme| lower.contains(scheme));
            bad.then(|| path.to_string())
        }
        Value::Array(a) => a
            .iter()
            .enumerate()
            .find_map(|(i, x)| executable_content(x, &format!("{path}/{i}"))),
        Value::Object(m) => m.iter().find_map(|(k, x)| {
            // A key is a name in the contract. It carries no markup either.
            executable_content(&Value::String(k.clone()), &format!("{path}/{k}"))
                .or_else(|| executable_content(x, &format!("{path}/{k}")))
        }),
        _ => None,
    }
}

fn walk_nodes<'a>(node: &'a Value, depth: usize, out: &mut Vec<(&'a Value, usize)>) {
    out.push((node, depth));
    if let Some(children) = node["children"].as_array() {
        for c in children {
            walk_nodes(c, depth + 1, out);
        }
    }
}

fn surface_nodes(spec: &Value) -> Vec<(&str, &Value, usize)> {
    let mut all = Vec::new();
    for class in CLASSES {
        if let Some(root) = spec.pointer(&format!("/surfaces/{}", class.as_str())) {
            let mut nodes = Vec::new();
            walk_nodes(root, 1, &mut nodes);
            all.extend(nodes.into_iter().map(|(n, d)| (class.as_str(), n, d)));
        }
    }
    all
}

/// Size and shape limits that bound what is stored and rendered.
fn shape(spec: &Value) -> Result<(), Answer> {
    if canonical(spec).len() > MAX_SPEC_BYTES {
        return Err(refuse_with(
            413,
            "spec_too_large",
            format!("at most {MAX_SPEC_BYTES} bytes"),
        ));
    }
    let nodes = surface_nodes(spec);
    if nodes.len() > MAX_NODES {
        return Err(refuse_with(
            422,
            "spec_too_complex",
            format!("at most {MAX_NODES} nodes"),
        ));
    }
    if nodes.iter().any(|(_, _, d)| *d > MAX_DEPTH) {
        return Err(refuse_with(
            422,
            "spec_too_complex",
            format!("at most {MAX_DEPTH} levels"),
        ));
    }
    let roles = spec["roles"].as_object().map_or(0, |m| m.len());
    let actions = spec["actions"].as_array().map_or(0, |a| a.len());
    if roles > MAX_ROLES || actions > MAX_ACTIONS {
        return Err(refuse_with(
            422,
            "spec_too_complex",
            format!("at most {MAX_ROLES} roles and {MAX_ACTIONS} actions"),
        ));
    }
    if spec["name"].as_str().is_none_or(|n| n.len() > 128) {
        return Err(refuse_with(
            422,
            "spec_invalid",
            "name must be 1 to 128 characters",
        ));
    }
    Ok(())
}

fn role_name_ok(role: &str) -> bool {
    !role.is_empty()
        && role.len() <= 64
        && role
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn text_prop<'a>(node: &'a Value, key: &str) -> &'a str {
    node["props"][key].as_str().unwrap_or("").trim()
}

/// Vamp's gate order, run over the spec alone: schema valid, then the vocabulary, then bindings. A problem is a
/// plain sentence, and the first of each kind is enough.
struct Gates {
    schema: Vec<String>,
    vocabulary: Vec<String>,
    bindings: Vec<String>,
}

impl Gates {
    fn passed(&self) -> bool {
        self.schema.is_empty() && self.vocabulary.is_empty() && self.bindings.is_empty()
    }

    fn detail(&self) -> Value {
        json!({
            "schema": self.schema.is_empty(),
            "vocabulary": self.vocabulary.is_empty(),
            "bindings": self.bindings.is_empty(),
            "problems": self.schema.iter().chain(&self.vocabulary).chain(&self.bindings).collect::<Vec<_>>(),
        })
    }
}

fn run_gates(spec: &Value) -> Gates {
    let mut g = Gates {
        schema: Vec::new(),
        vocabulary: Vec::new(),
        bindings: Vec::new(),
    };
    match Validator::load_embedded() {
        Err(e) => g
            .schema
            .push(format!("the pinned contract does not verify: {e}")),
        Ok(v) => {
            let obs = v.validate(spec);
            if obs.verdict != Verdict::Accept {
                g.schema.push(format!(
                    "the pinned validator rejects the spec: {:?}",
                    obs.diagnostic_kinds
                ));
            }
        }
    }
    if !g.schema.is_empty() {
        return g;
    }
    let entities: BTreeMap<&str, BTreeSet<&str>> = spec["entities"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    Some((
                        e["name"].as_str()?,
                        e["fields"]
                            .as_array()?
                            .iter()
                            .filter_map(|f| f["name"].as_str())
                            .collect(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let actions: BTreeSet<&str> = spec["actions"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x["name"].as_str()).collect())
        .unwrap_or_default();
    let views: BTreeSet<&str> = spec["views"]
        .as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();

    for a in spec["actions"].as_array().into_iter().flatten() {
        if let Some(entity) = a["entity"].as_str() {
            if !entities.contains_key(entity) {
                g.bindings.push(format!(
                    "action {} names the unknown entity {entity}",
                    a["name"].as_str().unwrap_or("")
                ));
            }
        }
    }
    for (role, granted) in spec["roles"].as_object().into_iter().flatten() {
        if !role_name_ok(role) {
            g.bindings.push(format!(
                "role {role:?} must be 1 to 64 letters, digits, underscores or hyphens"
            ));
        }
        for name in granted.as_array().into_iter().flatten() {
            let name = name.as_str().unwrap_or("");
            if !actions.contains(name) && !views.contains(name) {
                g.bindings
                    .push(format!("role {role} is granted the unknown action {name}"));
            }
        }
    }
    for (class, node, _) in surface_nodes(spec) {
        let component = node["component"].as_str().unwrap_or("");
        if !RENDERABLE.contains(&component) {
            g.vocabulary.push(format!(
                "{class}: Platform renders no {component} component"
            ));
            continue;
        }
        match component {
            "heading" | "text" | "badge" if text_prop(node, "text").is_empty() => g
                .bindings
                .push(format!("{class}: a {component} node has no text")),
            "placeholder" if text_prop(node, "label").is_empty() => g
                .bindings
                .push(format!("{class}: a placeholder node has no label")),
            "action" => {
                let name = node["action"].as_str().unwrap_or("");
                if !actions.contains(name) {
                    g.bindings.push(format!(
                        "{class}: an action node names the unknown action {name:?}"
                    ));
                }
                if text_prop(node, "label").is_empty() {
                    g.bindings.push(format!(
                        "{class}: the action {name} has no accessible label"
                    ));
                }
            }
            "data-table" => {
                let bind = node["bind"].as_str().unwrap_or("");
                match entities.get(bind) {
                    None => g.bindings.push(format!(
                        "{class}: a data-table binds the unknown entity {bind:?}"
                    )),
                    Some(fields) => {
                        for c in node["props"]["columns"].as_array().into_iter().flatten() {
                            let c = c.as_str().unwrap_or("");
                            if !fields.contains(c) {
                                g.bindings.push(format!(
                                    "{class}: a data-table column {c:?} is not a field of {bind}"
                                ));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if let Some(act) = node["action"].as_str() {
            if component != "action" && !actions.contains(act) {
                g.bindings
                    .push(format!("{class}: a node names the unknown action {act:?}"));
            }
        }
    }
    g
}

/// The capability tokens the spec's actions name.
fn capabilities_of(spec: &Value) -> BTreeSet<String> {
    spec["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["capability"].as_str().map(String::from))
        .collect()
}

/// Whether a catalog field type can carry a spec field type. The spec contract names `id`, `text`, `markdown`,
/// `number`, `date`, `enum`, `list`. The catalog names what the routes return.
fn type_fits(catalog: &str, spec: &str) -> bool {
    match catalog {
        "id" => matches!(spec, "id" | "text"),
        "text" => matches!(spec, "text" | "markdown" | "date" | "enum"),
        "integer" => spec == "number",
        "list" => spec == "list",
        _ => false,
    }
}

/// Every spec entity and field must be one the catalog describes.
fn entities_in_catalog(spec: &Value, catalog: &Value) -> Result<(), Answer> {
    let held = catalog["entities"].as_array().cloned().unwrap_or_default();
    for e in spec["entities"].as_array().into_iter().flatten() {
        let name = e["name"].as_str().unwrap_or("");
        let Some(entry) = held.iter().find(|h| h["name"].as_str() == Some(name)) else {
            return Err(refuse_with(422, "entity_not_in_catalog", name));
        };
        let fields = entry["fields"].as_array().cloned().unwrap_or_default();
        for f in e["fields"].as_array().into_iter().flatten() {
            let (fname, ftype) = (
                f["name"].as_str().unwrap_or(""),
                f["type"].as_str().unwrap_or(""),
            );
            let ok = fields.iter().any(|c| {
                c["name"].as_str() == Some(fname)
                    && type_fits(c["type"].as_str().unwrap_or(""), ftype)
            });
            if !ok {
                return Err(refuse_with(
                    422,
                    "field_not_in_catalog",
                    format!("{name}.{fname}"),
                ));
            }
        }
    }
    Ok(())
}

/// Whether the references a version holds still hold against `catalog`, the catalog derived now for the audience
/// that asks. The versions and digest are the catalog's own, so only the references can fail.
fn references_hold(
    catalog: &Value,
    spec: &Value,
    operations: &BTreeSet<String>,
) -> Result<(), Answer> {
    let req = CheckRequest {
        catalog_version: catalog["catalog_version"].as_str().unwrap_or("").into(),
        policy_digest: catalog["policy_digest"].as_str().unwrap_or("").into(),
        chord: ChordRef {
            runtime_version: catalog["chord"]["runtime_version"]
                .as_str()
                .unwrap_or("")
                .into(),
            registry_version: catalog["chord"]["registry_version"]
                .as_str()
                .unwrap_or("")
                .into(),
        },
        capabilities: capabilities_of(spec).into_iter().collect(),
        operations: operations.iter().cloned().collect(),
    };
    api_catalog::check(catalog, &req)
        .map_err(|f| refuse_with(f.status, f.code, f.detail.unwrap_or_default()))?;
    entities_in_catalog(spec, catalog)
}

/// Everything a new version must pass before it is stored.
fn vet(spec: &Value, claimed: &CheckRequest, catalog: &Value) -> Result<BTreeSet<String>, Answer> {
    if !spec.is_object() {
        return Err(refuse_with(422, "spec_invalid", "a spec is a JSON object"));
    }
    shape(spec)?;
    if let Some(path) = executable_content(spec, "") {
        return Err(refuse_with(422, "executable_content", path));
    }
    let gates = run_gates(spec);
    if !gates.schema.is_empty() {
        return Err(refuse_with(422, "spec_invalid", gates.schema.join("; ")));
    }
    if !gates.vocabulary.is_empty() {
        return Err(refuse_with(
            422,
            "component_not_supported",
            gates.vocabulary.join("; "),
        ));
    }
    if !gates.bindings.is_empty() {
        return Err(refuse_with(
            422,
            "binding_unresolved",
            gates.bindings.join("; "),
        ));
    }
    UiService::new(spec.clone()).map_err(|e| refuse_with(422, "spec_invalid", e.to_string()))?;
    // The catalog check runs over the capabilities the spec really names, plus whatever the caller declared, so
    // a declaration can add a reference and never hide one.
    let mut capabilities = capabilities_of(spec);
    capabilities.extend(claimed.capabilities.iter().cloned());
    let operations: BTreeSet<String> = claimed.operations.iter().cloned().collect();
    let req = CheckRequest {
        catalog_version: claimed.catalog_version.clone(),
        policy_digest: claimed.policy_digest.clone(),
        chord: ChordRef {
            runtime_version: claimed.chord.runtime_version.clone(),
            registry_version: claimed.chord.registry_version.clone(),
        },
        capabilities: capabilities.into_iter().collect(),
        operations: operations.iter().cloned().collect(),
    };
    api_catalog::check(catalog, &req)
        .map_err(|f| refuse_with(f.status, f.code, f.detail.unwrap_or_default()))?;
    entities_in_catalog(spec, catalog)?;
    Ok(operations)
}

// ---- Authority ----

/// The server's decision to run an action for a role. The role must hold the action by name, and the authority
/// must allow its capability. The pinned library checks the capability only, so a role that holds a sibling
/// action with the same capability would pass it. Platform requires both.
fn authorize_action(
    svc: &UiService,
    role: &str,
    action: &str,
) -> Result<ActionResult, ActionError> {
    let result = svc.execute_action(role, action, None)?;
    if !svc.authority().is_action_granted(role, action) {
        return Err(ActionError::Denied {
            role: role.to_string(),
            capability: result.capability,
            reason: format!("role '{role}' is not granted action '{action}'"),
        });
    }
    Ok(result)
}

type Authorize<'a> = &'a dyn Fn(&UiService, &str, &str) -> Result<ActionResult, ActionError>;

// ---- The rendered model ----

/// Rows a table can show, by entity. Platform reads only the entities it holds data for.
type Data = BTreeMap<String, Vec<BTreeMap<String, String>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Button {
    action: String,
    label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Table {
    entity: String,
    columns: Vec<String>,
}

struct Rendered {
    html: String,
    buttons: Vec<Button>,
    tables: Vec<Table>,
    empty: bool,
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

fn render_node(spec: &Value, node: &Value, data: &Data, out: &mut Rendered) -> Result<(), String> {
    let component = node["component"].as_str().unwrap_or("");
    let children = |out: &mut Rendered| -> Result<(), String> {
        for c in node["children"].as_array().into_iter().flatten() {
            render_node(spec, c, data, out)?;
        }
        Ok(())
    };
    match component {
        "container" | "stack" | "grid" => {
            let row = node["props"]["direction"].as_str() == Some("row");
            let class = match (component, row) {
                ("grid", _) => "grid",
                ("stack", true) => "stack row",
                _ => "stack",
            };
            out.html.push_str(&format!("<div class=\"{class}\">"));
            children(out)?;
            out.html.push_str("</div>");
        }
        "heading" => out
            .html
            .push_str(&format!("<h2>{}</h2>", esc(text_prop(node, "text")))),
        "text" => out
            .html
            .push_str(&format!("<p>{}</p>", esc(text_prop(node, "text")))),
        "badge" => out.html.push_str(&format!(
            "<span class=\"badge\">{}</span>",
            esc(text_prop(node, "text"))
        )),
        "placeholder" => out.html.push_str(&format!(
            "<p class=\"placeholder\">{}</p>",
            esc(text_prop(node, "label"))
        )),
        "action" => {
            let action = node["action"].as_str().unwrap_or("").to_string();
            let label = text_prop(node, "label").to_string();
            let primary = if node["props"]["variant"].as_str() == Some("primary") {
                " class=\"primary\""
            } else {
                ""
            };
            out.html.push_str(&format!(
                "<button type=\"button\" data-action=\"{}\"{primary}>{}</button>",
                esc(&action),
                esc(&label)
            ));
            out.buttons.push(Button { action, label });
        }
        "data-table" => {
            let entity = node["bind"].as_str().unwrap_or("").to_string();
            let all: Vec<String> = spec["entities"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|e| e["name"].as_str() == Some(entity.as_str()))
                .map(|e| {
                    e["fields"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|f| f["name"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let columns: Vec<String> = match node["props"]["columns"].as_array() {
                Some(c) => c
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                None => all,
            };
            out.html.push_str(&format!(
                "<div class=\"table-wrap\"><table data-entity=\"{}\"><caption>{}</caption><thead><tr>",
                esc(&entity),
                esc(&entity)
            ));
            for c in &columns {
                out.html
                    .push_str(&format!("<th scope=\"col\">{}</th>", esc(c)));
            }
            out.html.push_str("</tr></thead><tbody>");
            let rows = data.get(&entity).map(Vec::as_slice).unwrap_or(&[]);
            if rows.is_empty() {
                out.html.push_str(&format!(
                    "<tr><td colspan=\"{}\">No rows</td></tr>",
                    columns.len().max(1)
                ));
            }
            for r in rows {
                out.html.push_str("<tr>");
                for c in &columns {
                    out.html.push_str(&format!(
                        "<td>{}</td>",
                        esc(r.get(c).map(String::as_str).unwrap_or(""))
                    ));
                }
                out.html.push_str("</tr>");
            }
            out.html.push_str("</tbody></table></div>");
            out.tables.push(Table { entity, columns });
        }
        other => return Err(format!("Platform renders no {other} component")),
    }
    Ok(())
}

fn render(spec: &Value, scoped: &RoleScopedSurface, data: &Data) -> Result<Rendered, String> {
    let mut out = Rendered {
        html: String::new(),
        buttons: Vec::new(),
        tables: Vec::new(),
        empty: scoped.surface["props"]["label"].as_str() == Some(NO_CONTENT_LABEL),
    };
    render_node(spec, &scoped.surface, data, &mut out)?;
    Ok(out)
}

/// Identifies one render of one role and class. It covers the role-scoped tree and the renderer, never the rows,
/// so a browser proof stays valid while data changes and stops counting when the page's structure changes.
fn render_digest(scoped: &RoleScopedSurface) -> String {
    let doc = json!({
        "renderer": RENDERER_VERSION,
        "class": scoped.surface_class.as_str(),
        "role": scoped.role,
        "surface": scoped.surface,
    });
    sha256_hex(canonical(&doc).as_bytes())
}

// ---- The page ----

/// The preview probe. It is Platform's script. It clicks each control, tries each action the role lacks,
/// measures the page and reports. The server compares the report with what it rendered and served.
const PREVIEW_JS: &str = r#"(function () {
  var errors = 0;
  window.addEventListener('error', function () { errors++; });
  window.addEventListener('unhandledrejection', function () { errors++; });
  var ce = console.error;
  console.error = function () { errors++; return ce.apply(console, arguments); };
  var meta = function (n) { return document.querySelector('meta[name="' + n + '"]').content; };
  var digest = meta('sf-surface');
  var token = meta('sf-token');
  var post = function (path, body) {
    return fetch('/v1/surfaces/' + digest + path, {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body)
    });
  };
  var pending = [];
  document.addEventListener('click', function (e) {
    var b = e.target.closest('button[data-action]');
    if (!b) { return; }
    var action = b.getAttribute('data-action');
    pending.push(post('/preview/action', { token: token, action: action }).then(function (r) {
      return { action: action, status: r.status };
    }));
  });
  function nameOf(el) { return (el.getAttribute('aria-label') || el.textContent || '').trim(); }
  async function run() {
    var rendered = [].slice.call(document.querySelectorAll('button[data-action]'));
    rendered.forEach(function (b) { b.click(); });
    var journey = await Promise.all(pending);
    var shown = rendered.map(function (b) { return b.getAttribute('data-action'); });
    var declared = JSON.parse(document.body.getAttribute('data-all-actions'));
    for (var i = 0; i < declared.length; i++) {
      if (shown.indexOf(declared[i]) === -1) {
        var r = await post('/preview/action', { token: token, action: declared[i] });
        journey.push({ action: declared[i], status: r.status });
      }
    }
    var controls = [].map.call(document.querySelectorAll('button,a[href],input,select,textarea,[role=button],[tabindex]'), function (el) {
      var r = el.getBoundingClientRect();
      return { tag: el.tagName.toLowerCase(), action: el.getAttribute('data-action'), name: nameOf(el),
               w: r.width, h: r.height, left: r.left, right: r.right };
    });
    var tables = [].map.call(document.querySelectorAll('table'), function (t) {
      return { entity: t.getAttribute('data-entity'),
               headers: [].map.call(t.querySelectorAll('thead th'), function (h) { return h.textContent.trim(); }) };
    });
    var report = {
      viewport: { w: window.innerWidth, h: window.innerHeight },
      scroll_w: document.documentElement.scrollWidth,
      lang: document.documentElement.lang, title: document.title,
      h1: (document.querySelector('h1') || { textContent: '' }).textContent.trim(),
      controls: controls, tables: tables, journey: journey,
      console_errors: errors, user_agent: navigator.userAgent
    };
    var res = await post('/preview/report', { token: token, report: report });
    document.body.setAttribute('data-proof', String(res.status));
  }
  window.addEventListener('load', function () {
    run().catch(function () { document.body.setAttribute('data-proof', 'error'); });
  });
})();"#;

/// The live page's script: a click runs the action on the server, which decides again.
const LIVE_JS: &str = r#"(function () {
  var digest = document.querySelector('meta[name="sf-surface"]').content;
  var out = document.getElementById('sf-result');
  document.addEventListener('click', function (e) {
    var b = e.target.closest('button[data-action]');
    if (!b) { return; }
    var name = b.getAttribute('data-action');
    fetch('/v1/surfaces/' + digest + '/actions/' + encodeURIComponent(name), {
      method: 'POST', credentials: 'same-origin', headers: { 'Content-Type': 'application/json' }, body: '{}'
    }).then(function (r) {
      return r.json().then(function (j) {
        out.textContent = r.ok ? 'Done: ' + name : 'Refused: ' + (j.reason || j.error);
      });
    }).catch(function () { out.textContent = 'The request failed'; });
  });
})();"#;

const CSS: &str = "*{box-sizing:border-box}body{font:16px/1.5 system-ui,sans-serif;margin:0;padding:16px;max-width:100%}\
main{max-width:72rem;margin:0 auto}h1{font-size:1.5rem;margin:0 0 1rem}h2{font-size:1.2rem;margin:0}\
.stack{display:flex;flex-direction:column;gap:12px}.stack.row{flex-direction:row;flex-wrap:wrap}\
.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,16rem),1fr));gap:12px}\
.table-wrap{overflow-x:auto;max-width:100%}table{border-collapse:collapse;width:100%}\
caption{text-align:left;font-weight:600;padding:4px 0}th,td{text-align:left;padding:8px;border-bottom:1px solid #8884;overflow-wrap:anywhere}\
button{min-height:44px;min-width:44px;padding:8px 16px;font:inherit;cursor:pointer}button.primary{font-weight:600}\
.badge{display:inline-block;padding:2px 8px;border:1px solid #8886;border-radius:8px}";

enum Mode<'a> {
    Preview { token: &'a str },
    Live,
}

impl Mode<'_> {
    fn script(&self) -> &'static str {
        match self {
            Mode::Preview { .. } => PREVIEW_JS,
            Mode::Live => LIVE_JS,
        }
    }
}

fn script_hash(script: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(Sha256::digest(script.as_bytes()))
}

/// The CSP for a page: only Platform's own script, by hash, and only requests to the same origin.
fn csp(script: &str) -> String {
    format!(
        "default-src 'none'; script-src 'sha256-{}'; style-src 'unsafe-inline'; connect-src 'self'; \
         form-action 'none'; base-uri 'none'; frame-ancestors 'none'",
        script_hash(script)
    )
}

fn page(
    spec: &Value,
    scoped: &RoleScopedSurface,
    rendered: &Rendered,
    digest: &str,
    mode: &Mode,
) -> String {
    let name = spec["name"].as_str().unwrap_or("Surface");
    let declared: Vec<&str> = spec["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["name"].as_str())
        .collect();
    let token_meta = match mode {
        Mode::Preview { token } => format!("<meta name=\"sf-token\" content=\"{}\">", esc(token)),
        Mode::Live => String::new(),
    };
    let (mode_name, status) = match mode {
        Mode::Preview { .. } => ("preview", ""),
        Mode::Live => ("live", "<p id=\"sf-result\" role=\"status\"></p>"),
    };
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"robots\" content=\"noindex\">\n<meta name=\"sf-surface\" content=\"{digest}\">\n{token_meta}\n\
         <title>{title}</title>\n<style>{CSS}</style>\n</head>\n\
         <body data-mode=\"{mode_name}\" data-class=\"{class}\" data-role=\"{role}\" data-all-actions=\"{all}\">\n\
         <main><h1>{title}</h1>\n{body}\n{status}</main>\n<script>{script}</script>\n</body>\n</html>\n",
        title = esc(name),
        class = scoped.surface_class.as_str(),
        role = esc(&scoped.role),
        all = esc(&serde_json::to_string(&declared).unwrap_or_default()),
        body = rendered.html,
        script = mode.script(),
    )
}

// ---- Executed checks ----

#[derive(Debug, Clone)]
struct Outcome {
    kind: &'static str,
    subject: String,
    passed: bool,
    render_digest: Option<String>,
    detail: Value,
}

impl Outcome {
    fn evidence_digest(&self) -> String {
        let doc = json!({
            "kind": self.kind, "subject": self.subject, "passed": self.passed,
            "render_digest": self.render_digest, "detail": self.detail,
        });
        sha256_hex(canonical(&doc).as_bytes())
    }
}

fn roles_of(spec: &Value) -> Vec<String> {
    spec["roles"]
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

fn declared_actions(spec: &Value) -> Vec<String> {
    spec["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["name"].as_str().map(String::from))
        .collect()
}

/// What `role` is granted by name, read from the spec's `roles` and not from the library.
fn granted(spec: &Value, role: &str) -> BTreeSet<String> {
    spec["roles"][role]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(String::from))
        .collect()
}

/// Run every check the server can execute without a browser, for `roles`: the Vamp gate order, every role
/// against every declared action, the rendered model's accessibility, and the responsive surfaces.
fn server_checks(spec: &Value, roles: &[String], authorize: Authorize) -> Vec<Outcome> {
    let mut out = Vec::new();
    let gates = run_gates(spec);
    out.push(Outcome {
        kind: "vamp",
        subject: "spec".into(),
        passed: gates.passed(),
        render_digest: None,
        detail: gates.detail(),
    });
    let svc = match UiService::new(spec.clone()) {
        Ok(s) if gates.passed() => s,
        _ => return out,
    };
    let actions = declared_actions(spec);
    for role in roles {
        let want = granted(spec, role);
        let mut problems = Vec::new();
        for a in &actions {
            let expected = want.contains(a);
            let got = authorize(&svc, role, a).is_ok();
            if expected != got {
                problems.push(format!(
                    "{role} / {a}: the spec {} it, the server {} it",
                    if expected { "grants" } else { "withholds" },
                    if got { "allowed" } else { "refused" }
                ));
            }
        }
        // An action the spec never declared, and a role it never declared, are refused.
        if authorize(&svc, role, "no_such_action").is_ok() {
            problems.push(format!("{role}: an undeclared action was allowed"));
        }
        if authorize(
            &svc,
            "no_such_role",
            actions.first().map_or("", String::as_str),
        )
        .is_ok()
        {
            problems.push("an undeclared role was allowed".to_string());
        }
        for class in CLASSES {
            if let Ok(s) = svc.serve_surface(role, class) {
                let offered: BTreeSet<String> =
                    s.offered_actions.iter().map(|a| a.name.clone()).collect();
                if offered != want {
                    problems.push(format!(
                        "{role}: the {} surface offers {offered:?}, the spec grants {want:?}",
                        class.as_str()
                    ));
                }
            }
        }
        out.push(Outcome {
            kind: "role_journey",
            subject: role.clone(),
            passed: problems.is_empty(),
            render_digest: None,
            detail: json!({ "actions_tried": actions.len(), "problems": problems }),
        });
    }
    for role in roles {
        for class in CLASSES {
            let subject = format!("{role}/{}", class.as_str());
            let scoped = match svc.serve_surface(role, class) {
                Ok(s) => s,
                Err(e) => {
                    let detail = json!({ "problems": [e.to_string()] });
                    for kind in ["accessibility", "responsive"] {
                        out.push(Outcome {
                            kind,
                            subject: subject.clone(),
                            passed: false,
                            render_digest: None,
                            detail: detail.clone(),
                        });
                    }
                    continue;
                }
            };
            let digest = render_digest(&scoped);
            match render(spec, &scoped, &Data::new()) {
                Err(e) => {
                    let detail = json!({ "problems": [e] });
                    for kind in ["accessibility", "responsive"] {
                        out.push(Outcome {
                            kind,
                            subject: subject.clone(),
                            passed: false,
                            render_digest: Some(digest.clone()),
                            detail: detail.clone(),
                        });
                    }
                }
                Ok(r) => {
                    let mut access = Vec::new();
                    let mut seen = BTreeSet::new();
                    for b in &r.buttons {
                        if b.label.trim().is_empty() {
                            access.push(format!("the control {} has no accessible name", b.action));
                        }
                        if !seen.insert(b.label.to_lowercase()) {
                            access.push(format!("two controls are named {:?}", b.label));
                        }
                    }
                    for t in &r.tables {
                        if t.columns.is_empty() {
                            access.push(format!("the table {} has no column header", t.entity));
                        }
                    }
                    out.push(Outcome {
                        kind: "accessibility",
                        subject: subject.clone(),
                        passed: access.is_empty(),
                        render_digest: Some(digest.clone()),
                        detail: json!({ "controls": r.buttons.len(), "tables": r.tables.len(), "problems": access }),
                    });
                    let mut responsive = Vec::new();
                    if r.empty {
                        responsive.push(format!(
                            "the {} surface holds nothing the {role} role may see",
                            class.as_str()
                        ));
                    }
                    out.push(Outcome {
                        kind: "responsive",
                        subject,
                        passed: responsive.is_empty(),
                        render_digest: Some(digest),
                        detail: json!({ "problems": responsive }),
                    });
                }
            }
        }
    }
    out
}

/// What the server rendered for one role and class, which a browser's report must match.
struct Expect {
    class: SurfaceClass,
    buttons: Vec<Button>,
    tables: Vec<Table>,
    /// The status the preview action route must answer for each declared action: 200 or 403.
    journey: BTreeMap<String, u16>,
}

/// The problems in a browser's report. An empty list is a pass. `observed` is the list of action calls this
/// server answered for the token, which the report must agree with.
fn verify_report(expect: &Expect, report: &Value, observed: &[(String, u16)]) -> Vec<String> {
    let mut bad = Vec::new();
    let vw = report["viewport"]["w"].as_f64().unwrap_or(0.0);
    match expect.class {
        SurfaceClass::Mobile if !(vw > 0.0 && vw <= MOBILE_MAX_WIDTH) => bad.push(format!(
            "a mobile proof needs a viewport of at most {MOBILE_MAX_WIDTH}px, the browser reported {vw}px"
        )),
        SurfaceClass::Desktop if vw < DESKTOP_MIN_WIDTH => bad.push(format!(
            "a desktop proof needs a viewport of at least {DESKTOP_MIN_WIDTH}px, the browser reported {vw}px"
        )),
        _ => {}
    }
    if report["scroll_w"].as_f64().unwrap_or(f64::MAX) > vw + 1.0 {
        bad.push("the page scrolls sideways".into());
    }
    if report["lang"].as_str().unwrap_or("").is_empty() {
        bad.push("the page declares no language".into());
    }
    if report["title"].as_str().unwrap_or("").is_empty()
        || report["h1"].as_str().unwrap_or("").is_empty()
    {
        bad.push("the page has no title or no top-level heading".into());
    }
    if report["console_errors"].as_u64() != Some(0) {
        bad.push(format!(
            "the page raised {} console errors",
            report["console_errors"]
        ));
    }
    // Controls: only buttons Platform rendered, each named as rendered, large enough, and inside the viewport.
    let mut names: Vec<(String, String)> = Vec::new();
    for c in report["controls"].as_array().into_iter().flatten() {
        let tag = c["tag"].as_str().unwrap_or("");
        let action = c["action"].as_str().unwrap_or("");
        let name = c["name"].as_str().unwrap_or("");
        if tag != "button" || action.is_empty() {
            bad.push(format!(
                "the page holds a control Platform did not render: {tag}"
            ));
            continue;
        }
        if name.is_empty() {
            bad.push(format!(
                "the control {action} has no accessible name in the browser"
            ));
        }
        let (w, h) = (
            c["w"].as_f64().unwrap_or(0.0),
            c["h"].as_f64().unwrap_or(0.0),
        );
        if w < MIN_TARGET || h < MIN_TARGET {
            bad.push(format!(
                "the control {action} is {w}x{h}, under the {MIN_TARGET}px target"
            ));
        }
        if c["left"].as_f64().unwrap_or(-1.0) < -0.5
            || c["right"].as_f64().unwrap_or(f64::MAX) > vw + 0.5
        {
            bad.push(format!("the control {action} leaves the {vw}px viewport"));
        }
        names.push((action.to_string(), name.to_string()));
    }
    let mut want: Vec<(String, String)> = expect
        .buttons
        .iter()
        .map(|b| (b.action.clone(), b.label.clone()))
        .collect();
    want.sort();
    names.sort();
    if names != want {
        bad.push(format!(
            "the browser holds the controls {names:?}, Platform rendered {want:?}"
        ));
    }
    let tables: Vec<(String, Vec<String>)> = report["tables"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            (
                t["entity"].as_str().unwrap_or("").to_string(),
                t["headers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|h| h.as_str().unwrap_or("").to_string())
                    .collect(),
            )
        })
        .collect();
    let want_tables: Vec<(String, Vec<String>)> = expect
        .tables
        .iter()
        .map(|t| (t.entity.clone(), t.columns.clone()))
        .collect();
    if tables != want_tables {
        bad.push(format!(
            "the browser drew the tables {tables:?}, Platform rendered {want_tables:?}"
        ));
    }
    // The journey: what the browser says it did must be what the server served, and each answer must be the
    // one the role's grants call for.
    let mut reported: BTreeMap<String, u16> = BTreeMap::new();
    for j in report["journey"].as_array().into_iter().flatten() {
        if let (Some(a), Some(s)) = (j["action"].as_str(), j["status"].as_u64()) {
            reported.insert(a.to_string(), s as u16);
        }
    }
    let mut served: BTreeMap<String, u16> = BTreeMap::new();
    for (a, s) in observed {
        served.insert(a.clone(), *s);
    }
    for (action, status) in &expect.journey {
        match (reported.get(action), served.get(action)) {
            (Some(r), Some(s)) if r == s && s == status => {}
            (r, s) => bad.push(format!(
                "the action {action}: expected {status}, the browser reported {r:?}, the server served {s:?}"
            )),
        }
    }
    bad
}

// ---- The database ----

struct Version {
    audience: Audience,
    name: String,
    version: i32,
    spec: Value,
    operations: BTreeSet<String>,
    created_at: String,
}

fn load_version(c: &mut Connection, tenant: &str, digest: &str) -> Result<Option<Version>, Answer> {
    let r = c
        .query(
            "select name, version::text, spec::text, operations::text, created_at::text, audience
             from surface_versions where tenant_id = $1::uuid and spec_digest = $2",
            &[Some(tenant), Some(digest)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Ok(None);
    };
    let text = |i: usize| row[i].clone().unwrap_or_default();
    let spec: Value =
        serde_json::from_str(&text(2)).map_err(|_| dave::fail(500, "stored_version_corrupt"))?;
    let operations: BTreeSet<String> =
        serde_json::from_str(&text(3)).map_err(|_| dave::fail(500, "stored_version_corrupt"))?;
    let audience = match text(5).as_str() {
        "member" => Audience::Member,
        "browser" => Audience::Browser,
        _ => return Err(dave::fail(500, "stored_version_corrupt")),
    };
    // The row is addressed by its digest. A row that no longer hashes to it was altered, and it is not served.
    if spec_digest(&spec, &operations, audience) != digest {
        return Err(dave::fail(500, "stored_version_corrupt"));
    }
    Ok(Some(Version {
        audience,
        name: text(0),
        version: text(1).parse().unwrap_or(0),
        spec,
        operations,
        created_at: text(4),
    }))
}

struct Publication {
    state: String,
    bindings: BTreeMap<String, String>,
    published_at: String,
    revoked_at: Option<String>,
}

fn load_publication(
    c: &mut Connection,
    tenant: &str,
    digest: &str,
) -> Result<Option<Publication>, Answer> {
    let r = c
        .query(
            "select state, bindings::text, published_at::text, revoked_at::text from surface_publications
             where tenant_id = $1::uuid and spec_digest = $2",
            &[Some(tenant), Some(digest)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Ok(None);
    };
    Ok(Some(Publication {
        state: row[0].clone().unwrap_or_default(),
        bindings: serde_json::from_str(row[1].as_deref().unwrap_or("{}")).unwrap_or_default(),
        published_at: row[2].clone().unwrap_or_default(),
        revoked_at: row[3].clone(),
    }))
}

fn record_evidence(
    c: &mut Connection,
    tenant: &str,
    digest: &str,
    o: &Outcome,
) -> Result<(), Answer> {
    c.query(
        "insert into surface_evidence (tenant_id, spec_digest, kind, subject, passed, render_digest, evidence_digest, detail)
         values ($1::uuid, $2, $3, $4, $5::boolean, $6, $7, $8::jsonb)",
        &[
            Some(tenant),
            Some(digest),
            Some(o.kind),
            Some(&o.subject),
            Some(if o.passed { "true" } else { "false" }),
            o.render_digest.as_deref(),
            Some(&o.evidence_digest()),
            Some(&o.detail.to_string()),
        ],
    )
    .map_err(dave::pg)?;
    Ok(())
}

/// The latest recorded evidence of each kind and subject.
fn latest_evidence(c: &mut Connection, tenant: &str, digest: &str) -> Result<Vec<Value>, Answer> {
    let r = c
        .query(
            "select distinct on (kind, subject) kind, subject, passed::text, render_digest, evidence_digest,
                    recorded_at::text, detail::text
             from surface_evidence where tenant_id = $1::uuid and spec_digest = $2
             order by kind, subject, evidence_id desc",
            &[Some(tenant), Some(digest)],
        )
        .map_err(dave::pg)?;
    Ok(r.rows
        .iter()
        .map(|row| {
            json!({
                "kind": row[0], "subject": row[1], "passed": row[2].as_deref() == Some("true"),
                "render_digest": row[3], "evidence_digest": row[4], "recorded_at": row[5],
                "detail": serde_json::from_str::<Value>(row[6].as_deref().unwrap_or("null")).unwrap_or(Value::Null),
            })
        })
        .collect())
}

/// Rows a table may show. Platform holds rows for the tenant's projects only.
fn tenant_data(c: &mut Connection, tenant: &str) -> Result<Data, Answer> {
    let r = c
        .query(
            "select project_id::text, name, created_at::text from projects where tenant_id = $1::uuid
             order by created_at, name limit 200",
            &[Some(tenant)],
        )
        .map_err(dave::pg)?;
    let rows = r
        .rows
        .iter()
        .map(|row| {
            [
                ("project_id", row[0].clone()),
                ("name", row[1].clone()),
                ("created_at", row[2].clone()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.unwrap_or_default()))
            .collect()
        })
        .collect();
    Ok(BTreeMap::from([("Project".to_string(), rows)]))
}

// ---- The callers ----

struct Who {
    tenant: String,
    audience: Audience,
    catalog: Value,
    /// The agent ID or browser address, for the audit row.
    actor: String,
}

fn session_scopes() -> std::collections::BTreeSet<String> {
    [
        SCOPE_AGENT_SELF,
        SCOPE_REPO_CREATE,
        SCOPE_GIT_READ,
        SCOPE_GIT_WRITE,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn derive_catalog(policy: &Policy) -> Result<Value, Answer> {
    api_catalog::derive(policy).map_err(|code| dave::fail(500, code))
}

/// Identify the caller from the edge's description of its credential, and derive its catalog now.
fn who(config: &Handles, c: &mut Connection, caller: &Value) -> Result<Who, Answer> {
    let scopes: std::collections::BTreeSet<String> = caller["scopes"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    match caller["kind"].as_str() {
        Some("member") => {
            let agent = caller["agent"].as_str().unwrap_or("");
            if uuid_shape(agent).is_none() {
                return Err(dave::fail(400, "bad_request"));
            }
            // The tenant is looked up now, never taken from the request.
            let tenant = dave::tenant(c, agent)?;
            let projects = api_catalog::tenant_projects(c, &tenant)?;
            let catalog = derive_catalog(&Policy {
                audience: Audience::Member,
                tenant: tenant.clone(),
                scopes,
                dave: config.dave,
                projects,
            })?;
            Ok(Who {
                tenant,
                audience: Audience::Member,
                catalog,
                actor: agent.to_string(),
            })
        }
        Some("browser") => {
            let address = caller["address"].as_str().unwrap_or("");
            let scopes: Vec<String> = scopes.into_iter().collect();
            let tenant = api_catalog::browser_tenant(c, address, &scopes)?;
            let catalog = derive_catalog(&Policy {
                audience: Audience::Browser,
                tenant: tenant.clone(),
                scopes: Default::default(),
                dave: false,
                projects: Vec::new(),
            })?;
            Ok(Who {
                tenant,
                audience: Audience::Browser,
                catalog,
                actor: address.to_string(),
            })
        }
        _ => Err(dave::fail(401, "unauthorized")),
    }
}

fn member(config: &Handles, c: &mut Connection, caller: &Value) -> Result<Who, Answer> {
    let w = who(config, c, caller)?;
    if w.audience != Audience::Member {
        return Err(dave::fail(403, "member_required"));
    }
    Ok(w)
}

fn audit(
    config: &Handles,
    action: &str,
    actor: (&str, ActorKind),
    tenant: &str,
    digest: &str,
    allowed: bool,
    detail: Value,
) {
    let Some(log) = config.audit.as_ref() else {
        return;
    };
    let entry = AuditEntry {
        action: action.into(),
        actor_id: actor.0.to_string(),
        actor_kind: actor.1,
        resource_type: "surface".into(),
        resource_id: digest.to_string(),
        result: if allowed {
            AuditResult::Allowed
        } else {
            AuditResult::Denied
        },
        justification: None,
        on_behalf_of: None,
    };
    let mut detail = detail;
    detail["tenant_id"] = json!(tenant);
    let _ = log.record_with_detail(&entry, Some(&detail));
}

fn class_of(text: &str) -> Option<SurfaceClass> {
    match text {
        "desktop" => Some(SurfaceClass::Desktop),
        "mobile" => Some(SurfaceClass::Mobile),
        _ => None,
    }
}

fn digest_of(input: &Value) -> Result<String, Answer> {
    let d = input["digest"].as_str().unwrap_or("");
    if digest_shape(d) {
        Ok(d.to_string())
    } else {
        Err(dave::not_found())
    }
}

fn not_found_surface() -> Answer {
    dave::fail(404, "surface_not_found")
}

fn token_hash(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

fn new_token() -> Result<String, Answer> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|_| dave::fail(500, "no_randomness"))?;
    Ok(hex::encode(raw))
}

// ---- Worker operations ----

pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(MAX_BODY + 4096).await else {
        return;
    };
    let op = call.head.op.clone();
    let (status, doc) = match serde_json::from_slice::<Value>(&body) {
        Ok(input) => handle(config, &op, input).await,
        Err(_) => dave::fail(400, "bad_request"),
    };
    let _ = call.respond(status, doc.to_string().as_bytes()).await;
}

async fn handle(config: &Config, op: &str, input: Value) -> Answer {
    let Some(ledger) = config.billing.clone() else {
        return dave::fail(503, "surfaces_unavailable");
    };
    let config = Handles {
        dave: config.dave.is_some(),
        registry: config.registry.clone(),
        challenges: config.challenges.clone(),
        audit: config.audit.clone(),
    };
    let pool = ledger.pool.clone();
    let op = op.to_string();
    let result = dave::blocking(move || {
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        match op.as_str() {
            "surface.create" => create_op(&config, &mut c, &input),
            "surface.list" => list_op(&config, &mut c, &input),
            "surface.catalog" => catalog_op(&config, &mut c, &input),
            "surface.get" => get_op(&config, &mut c, &input),
            "surface.preview" => preview_op(&config, &mut c, &input),
            "surface.preview_page" => preview_page_op(&mut c, &input),
            "surface.preview_action" => preview_action_op(&mut c, &input),
            "surface.preview_report" => preview_report_op(&config, &mut c, &input),
            "surface.publish" => publish_op(&config, &mut c, &input),
            "surface.revoke" => revoke_op(&config, &mut c, &input),
            "surface.page" => page_op(&config, &mut c, &input),
            "surface.action" => action_op(&config, &mut c, &input),
            _ => Err(dave::fail(404, "unknown_operation")),
        }
    })
    .await;
    result.unwrap_or_else(|e| e)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    spec: Value,
    catalog: CheckRequest,
    /// Who the surface is for: `member` (default) or `browser`. The references are checked against that
    /// audience's catalog.
    #[serde(default)]
    audience: Option<String>,
}

fn create_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let w = member(config, c, &input["caller"])?;
    let body: CreateBody = serde_json::from_value(input["body"].clone())
        .map_err(|_| dave::fail(400, "invalid_body"))?;
    let audience = match body.audience.as_deref() {
        None | Some("member") => Audience::Member,
        Some("browser") => Audience::Browser,
        Some(other) => return Err(refuse_with(422, "audience_not_servable", other)),
    };
    let catalog = if audience == Audience::Member {
        w.catalog.clone()
    } else {
        audience_catalog(config, c, &w.tenant, "browser")?
    };
    let operations = vet(&body.spec, &body.catalog, &catalog)?;
    let digest = spec_digest(&body.spec, &operations, audience);
    if let Some(existing) = load_version(c, &w.tenant, &digest)? {
        return Ok((
            200,
            json!({ "spec_digest": digest, "name": existing.name, "version": existing.version, "audience": audience.as_str(), "created": false }),
        ));
    }
    let held = c
        .query(
            "select count(*)::text from surface_versions where tenant_id = $1::uuid",
            &[Some(&w.tenant)],
        )
        .map_err(dave::pg)?;
    if held.rows[0][0]
        .as_deref()
        .and_then(|n| n.parse::<i64>().ok())
        .unwrap_or(0)
        >= MAX_VERSIONS_PER_TENANT
    {
        return Err(refuse_with(
            429,
            "too_many_versions",
            format!("at most {MAX_VERSIONS_PER_TENANT}"),
        ));
    }
    let name = body.spec["name"].as_str().unwrap_or("").to_string();
    let ops_json = serde_json::to_string(&operations).unwrap_or_default();
    let inserted = c
        .query(
            "insert into surface_versions (tenant_id, spec_digest, name, version, spec, operations, catalog_policy_digest, created_by, audience)
             select $1::uuid, $2, $3, coalesce(max(version), 0) + 1, $4::jsonb, $5::jsonb, $6, $7::uuid, $8
             from surface_versions where tenant_id = $1::uuid and name = $3
             on conflict do nothing returning version::text",
            &[
                Some(&w.tenant),
                Some(&digest),
                Some(&name),
                Some(&body.spec.to_string()),
                Some(&ops_json),
                body.catalog.policy_digest.as_str().into(),
                Some(&w.actor),
                Some(audience.as_str()),
            ],
        )
        .map_err(dave::pg)?;
    let Some(version) = inserted.rows.first().and_then(|r| r[0].clone()) else {
        return Err(dave::fail(409, "version_conflict"));
    };
    audit(
        config,
        "surface.create",
        (&w.actor, ActorKind::Agent),
        &w.tenant,
        &digest,
        true,
        json!({ "name": name, "version": version, "audience": audience.as_str() }),
    );
    Ok((
        201,
        json!({ "spec_digest": digest, "name": name, "version": version.parse::<i32>().unwrap_or(0), "audience": audience.as_str(), "created": true }),
    ))
}

fn list_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let w = member(config, c, &input["caller"])?;
    let r = c
        .query(
            "select v.spec_digest, v.name, v.version::text, v.created_at::text, p.state, v.audience
             from surface_versions v
             left join surface_publications p on p.tenant_id = v.tenant_id and p.spec_digest = v.spec_digest
             where v.tenant_id = $1::uuid order by v.created_at, v.name, v.version",
            &[Some(&w.tenant)],
        )
        .map_err(dave::pg)?;
    let items: Vec<Value> = r
        .rows
        .iter()
        .map(|row| {
            json!({
                "spec_digest": row[0], "name": row[1],
                "version": row[2].as_deref().and_then(|v| v.parse::<i32>().ok()),
                "created_at": row[3], "state": row[4].clone().unwrap_or_else(|| "draft".into()),
                "audience": row[5],
            })
        })
        .collect();
    Ok((200, json!({ "surfaces": items })))
}

/// The catalog a surface for the tenant's browsers is written against. A member reads it to author one: the
/// browser catalog holds the billing page and checkout, never the tenant's projects.
fn catalog_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let w = member(config, c, &input["caller"])?;
    match input["audience"].as_str() {
        Some("browser") => Ok((200, audience_catalog(config, c, &w.tenant, "browser")?)),
        _ => Err(dave::not_found()),
    }
}

fn get_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let w = member(config, c, &input["caller"])?;
    let digest = digest_of(input)?;
    let Some(v) = load_version(c, &w.tenant, &digest)? else {
        return Err(not_found_surface());
    };
    let publication = load_publication(c, &w.tenant, &digest)?;
    let evidence = latest_evidence(c, &w.tenant, &digest)?;
    Ok((
        200,
        json!({
            "spec_digest": digest, "name": v.name, "version": v.version, "created_at": v.created_at,
            "audience": v.audience.as_str(),
            "operations": v.operations, "spec": v.spec,
            "state": publication.as_ref().map_or("draft", |p| p.state.as_str()),
            "publication": publication.as_ref().map(|p| json!({
                "state": p.state, "bindings": p.bindings, "published_at": p.published_at, "revoked_at": p.revoked_at,
            })),
            "evidence": evidence,
        }),
    ))
}

fn preview_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let w = member(config, c, &input["caller"])?;
    let digest = digest_of(input)?;
    let Some(v) = load_version(c, &w.tenant, &digest)? else {
        return Err(not_found_surface());
    };
    // The catalog the version was written against must still hold for its audience, or the preview proves a
    // surface that would not serve.
    let catalog = if v.audience == Audience::Member {
        w.catalog.clone()
    } else {
        audience_catalog(config, c, &w.tenant, v.audience.as_str())?
    };
    references_hold(&catalog, &v.spec, &v.operations)?;
    let roles = roles_of(&v.spec);
    let outcomes = server_checks(&v.spec, &roles, &authorize_action);
    for o in &outcomes {
        record_evidence(c, &w.tenant, &digest, o)?;
    }
    let server_ok = outcomes.iter().all(|o| o.passed);
    let mut proofs = Vec::new();
    if server_ok {
        let live = c
            .query(
                "select count(*)::text from surface_proofs
                 where tenant_id = $1::uuid and spec_digest = $2 and used_at is null and expires_at > now()",
                &[Some(&w.tenant), Some(&digest)],
            )
            .map_err(dave::pg)?;
        let live = live.rows[0][0]
            .as_deref()
            .and_then(|n| n.parse::<i64>().ok())
            .unwrap_or(0);
        if live + (roles.len() * CLASSES.len()) as i64 > MAX_LIVE_PROOFS {
            return Err(refuse_with(
                429,
                "too_many_previews",
                "wait for the open proofs to expire",
            ));
        }
        let svc = UiService::new(v.spec.clone())
            .map_err(|e| refuse_with(422, "spec_invalid", e.to_string()))?;
        for role in &roles {
            for class in CLASSES {
                let scoped = svc
                    .serve_surface(role, class)
                    .map_err(|e| refuse_with(422, "surface_unavailable", e.to_string()))?;
                let token = new_token()?;
                let ttl = PROOF_TTL_SECS.to_string();
                let expires = c
                    .query(
                        "insert into surface_proofs (token_hash, tenant_id, spec_digest, role, class, render_digest, expires_at)
                         values ($1, $2::uuid, $3, $4, $5, $6, now() + ($7 || ' seconds')::interval)
                         returning expires_at::text",
                        &[
                            Some(&token_hash(&token)),
                            Some(&w.tenant),
                            Some(&digest),
                            Some(role),
                            Some(class.as_str()),
                            Some(&render_digest(&scoped)),
                            Some(&ttl),
                        ],
                    )
                    .map_err(dave::pg)?;
                proofs.push(json!({
                    "role": role, "class": class.as_str(),
                    "url": format!("/v1/surfaces/{digest}/preview?token={token}"),
                    "expires_at": expires.rows.first().and_then(|r| r[0].clone()),
                }));
            }
        }
    }
    audit(
        config,
        "surface.preview",
        (&w.actor, ActorKind::Agent),
        &w.tenant,
        &digest,
        server_ok,
        json!({ "checks": outcomes.len(), "failed": outcomes.iter().filter(|o| !o.passed).count() }),
    );
    Ok((
        200,
        json!({
            "spec_digest": digest,
            "server_checks_passed": server_ok,
            "checks": outcomes.iter().map(|o| json!({
                "kind": o.kind, "subject": o.subject, "passed": o.passed,
                "evidence_digest": o.evidence_digest(), "detail": o.detail,
            })).collect::<Vec<_>>(),
            "browser_proofs": proofs,
        }),
    ))
}

/// A proof token's row, when it is unexpired and unused. The token alone binds the tenant, digest, role and class.
struct Proof {
    tenant: String,
    role: String,
    class: SurfaceClass,
    render_digest: String,
    actions: Vec<(String, u16)>,
}

fn load_proof(c: &mut Connection, digest: &str, token: &str) -> Result<Proof, Answer> {
    if !digest_shape(token) {
        return Err(dave::fail(404, "proof_not_found"));
    }
    let r = c
        .query(
            "select tenant_id::text, role, class, render_digest, actions::text from surface_proofs
             where token_hash = $1 and spec_digest = $2 and used_at is null and expires_at > now()",
            &[Some(&token_hash(token)), Some(digest)],
        )
        .map_err(dave::pg)?;
    let Some(row) = r.rows.first() else {
        return Err(dave::fail(404, "proof_not_found"));
    };
    let calls: Vec<Value> =
        serde_json::from_str(row[4].as_deref().unwrap_or("[]")).unwrap_or_default();
    Ok(Proof {
        tenant: row[0].clone().unwrap_or_default(),
        role: row[1].clone().unwrap_or_default(),
        class: class_of(row[2].as_deref().unwrap_or(""))
            .ok_or_else(|| dave::fail(500, "stored_proof_corrupt"))?,
        render_digest: row[3].clone().unwrap_or_default(),
        actions: calls
            .iter()
            .filter_map(|j| {
                Some((
                    j["action"].as_str()?.to_string(),
                    j["status"].as_u64()? as u16,
                ))
            })
            .collect(),
    })
}

fn preview_page_op(c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let digest = digest_of(input)?;
    let token = input["token"].as_str().unwrap_or("");
    let proof = load_proof(c, &digest, token)?;
    let Some(v) = load_version(c, &proof.tenant, &digest)? else {
        return Err(not_found_surface());
    };
    let svc = UiService::new(v.spec.clone())
        .map_err(|e| refuse_with(422, "spec_invalid", e.to_string()))?;
    let scoped = svc
        .serve_surface(&proof.role, proof.class)
        .map_err(|e| refuse_with(422, "surface_unavailable", e.to_string()))?;
    // The proof covers the render it was issued for. A changed renderer or tree needs a new preview.
    if render_digest(&scoped) != proof.render_digest {
        return Err(dave::fail(409, "render_changed"));
    }
    let data = tenant_data(c, &proof.tenant)?;
    let rendered = render(&v.spec, &scoped, &data)
        .map_err(|e| refuse_with(422, "component_not_supported", e))?;
    let html = page(
        &v.spec,
        &scoped,
        &rendered,
        &digest,
        &Mode::Preview { token },
    );
    Ok((200, json!({ "html": html, "script": "preview" })))
}

fn preview_action_op(c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let digest = digest_of(input)?;
    let token = input["body"]["token"].as_str().unwrap_or("");
    let action = input["body"]["action"].as_str().unwrap_or("");
    if action.len() > 64 {
        return Err(dave::fail(400, "invalid_action"));
    }
    let proof = load_proof(c, &digest, token)?;
    let Some(v) = load_version(c, &proof.tenant, &digest)? else {
        return Err(not_found_surface());
    };
    let svc = UiService::new(v.spec.clone())
        .map_err(|e| refuse_with(422, "spec_invalid", e.to_string()))?;
    // The role is the token's. A body that names another role is not read.
    let (status, doc) = match authorize_action(&svc, &proof.role, action) {
        Ok(done) => (
            200,
            json!({ "applied": done.applied, "capability": done.capability }),
        ),
        Err(ActionError::Denied {
            reason, capability, ..
        }) => (
            403,
            json!({ "error": "action_denied", "capability": capability, "reason": reason }),
        ),
        Err(ActionError::UnknownAction { .. }) => (404, json!({ "error": "unknown_action" })),
        Err(ActionError::UnknownRole { .. }) => (403, json!({ "error": "unknown_role" })),
    };
    let recorded = c
        .query(
            "update surface_proofs set actions = actions || jsonb_build_array(jsonb_build_object('action', $2::text, 'status', $3::int))
             where token_hash = $1 and jsonb_array_length(actions) < 200 returning 1",
            &[Some(&token_hash(token)), Some(action), Some(&status.to_string())],
        )
        .map_err(dave::pg)?;
    if recorded.rows.is_empty() {
        return Err(refuse_with(
            429,
            "too_many_actions",
            "a proof records at most 200 action calls",
        ));
    }
    Ok((status, doc))
}

fn preview_report_op(
    config: &Handles,
    c: &mut Connection,
    input: &Value,
) -> Result<Answer, Answer> {
    let digest = digest_of(input)?;
    let token = input["body"]["token"].as_str().unwrap_or("");
    let report = &input["body"]["report"];
    if !report.is_object() || report.to_string().len() > 32 * 1024 {
        return Err(dave::fail(400, "invalid_report"));
    }
    let proof = load_proof(c, &digest, token)?;
    // Single use: the first report spends the token, whatever it says.
    let spent = c
        .query(
            "update surface_proofs set used_at = now() where token_hash = $1 and used_at is null returning 1",
            &[Some(&token_hash(token))],
        )
        .map_err(dave::pg)?;
    if spent.rows.is_empty() {
        return Err(dave::fail(404, "proof_not_found"));
    }
    let Some(v) = load_version(c, &proof.tenant, &digest)? else {
        return Err(not_found_surface());
    };
    let svc = UiService::new(v.spec.clone())
        .map_err(|e| refuse_with(422, "spec_invalid", e.to_string()))?;
    let scoped = svc
        .serve_surface(&proof.role, proof.class)
        .map_err(|e| refuse_with(422, "surface_unavailable", e.to_string()))?;
    let digest_now = render_digest(&scoped);
    let rendered = render(&v.spec, &scoped, &Data::new())
        .map_err(|e| refuse_with(422, "component_not_supported", e))?;
    let want = granted(&v.spec, &proof.role);
    let expect = Expect {
        class: proof.class,
        buttons: rendered.buttons,
        tables: rendered.tables,
        journey: declared_actions(&v.spec)
            .into_iter()
            .map(|a| {
                let status = if want.contains(&a) { 200 } else { 403 };
                (a, status)
            })
            .collect(),
    };
    let mut problems = verify_report(&expect, report, &proof.actions);
    if digest_now != proof.render_digest {
        problems.push("the render changed after the proof was issued".into());
    }
    let outcome = Outcome {
        kind: "browser",
        subject: format!("{}/{}", proof.role, proof.class.as_str()),
        passed: problems.is_empty(),
        render_digest: Some(proof.render_digest.clone()),
        detail: json!({
            "problems": problems,
            "viewport": report["viewport"],
            "user_agent": report["user_agent"],
            "controls": report["controls"].as_array().map_or(0, Vec::len),
            "journey": report["journey"],
            "report_digest": sha256_hex(canonical(report).as_bytes()),
        }),
    };
    record_evidence(c, &proof.tenant, &digest, &outcome)?;
    audit(
        config,
        "surface.browser_proof",
        (&proof.role, ActorKind::User),
        &proof.tenant,
        &digest,
        outcome.passed,
        json!({ "subject": outcome.subject, "problems": outcome.detail["problems"] }),
    );
    let status = if outcome.passed { 200 } else { 422 };
    Ok((
        status,
        json!({
            "passed": outcome.passed, "subject": outcome.subject,
            "evidence_digest": outcome.evidence_digest(), "problems": outcome.detail["problems"],
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishBody {
    proof: Value,
    /// The spec role the owner binds the version's audience to.
    role: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeBody {
    proof: Value,
}

/// The catalog an audience gets, derived now for `tenant`. A member is judged by a full claimed-agent session.
fn audience_catalog(
    config: &Handles,
    c: &mut Connection,
    tenant: &str,
    audience: &str,
) -> Result<Value, Answer> {
    match audience {
        "member" => derive_catalog(&Policy {
            audience: Audience::Member,
            tenant: tenant.to_string(),
            scopes: session_scopes(),
            dave: config.dave,
            projects: api_catalog::tenant_projects(c, tenant)?,
        }),
        "browser" => derive_catalog(&Policy {
            audience: Audience::Browser,
            tenant: tenant.to_string(),
            scopes: Default::default(),
            dave: false,
            projects: Vec::new(),
        }),
        _ => Err(refuse_with(422, "audience_not_servable", audience)),
    }
}

/// One thing the publication gate found wrong.
fn failure(check: &str, subject: &str, reason: impl Into<String>) -> Value {
    json!({ "check": check, "subject": subject, "reason": reason.into() })
}

/// The publication gate. It executes the server checks again, requires a current passing browser proof for each
/// bound role and class, and rechecks each bound audience's catalog. `Ok` carries the evidence it accepted.
fn gate(
    config: &Handles,
    c: &mut Connection,
    tenant: &str,
    digest: &str,
    v: &Version,
    role: &str,
    authorize: Authorize,
) -> Result<Result<Value, Vec<Value>>, Answer> {
    let mut failures = Vec::new();
    let roles = vec![role.to_string()];
    if !v.spec["roles"]
        .as_object()
        .is_some_and(|m| m.contains_key(role))
    {
        failures.push(failure(
            "binding",
            v.audience.as_str(),
            format!("the spec declares no role {role}"),
        ));
        return Ok(Err(failures));
    }
    let mut accepted = Vec::new();
    for o in server_checks(&v.spec, &roles, authorize) {
        if o.passed {
            accepted.push(json!({ "kind": o.kind, "subject": o.subject, "evidence_digest": o.evidence_digest() }));
        } else {
            failures.push(failure(
                o.kind,
                &o.subject,
                o.detail["problems"].to_string(),
            ));
        }
    }
    let catalog = audience_catalog(config, c, tenant, v.audience.as_str())?;
    if let Err((_, doc)) = references_hold(&catalog, &v.spec, &v.operations) {
        failures.push(failure("catalog", v.audience.as_str(), doc.to_string()));
    }
    // Browser proof: the latest report for each bound role and class must have passed against the render the
    // server would serve now.
    let svc = UiService::new(v.spec.clone())
        .map_err(|e| refuse_with(422, "spec_invalid", e.to_string()))?;
    let held = latest_evidence(c, tenant, digest)?;
    for role in &roles {
        for class in CLASSES {
            let subject = format!("{role}/{}", class.as_str());
            let Ok(scoped) = svc.serve_surface(role, class) else {
                failures.push(failure("browser", &subject, "the surface does not exist"));
                continue;
            };
            let now = render_digest(&scoped);
            let proof = held
                .iter()
                .find(|e| e["kind"] == "browser" && e["subject"] == json!(subject));
            match proof {
                None => failures.push(failure(
                    "browser",
                    &subject,
                    "no browser proof was recorded",
                )),
                Some(e) if e["passed"] != json!(true) => failures.push(failure(
                    "browser",
                    &subject,
                    "the latest browser proof failed",
                )),
                Some(e) if e["render_digest"] != json!(now) => failures.push(failure(
                    "browser",
                    &subject,
                    "the browser proof covers an older render",
                )),
                Some(e) => accepted.push(json!({
                    "kind": "browser", "subject": subject, "evidence_digest": e["evidence_digest"],
                })),
            }
        }
    }
    Ok(if failures.is_empty() {
        Ok(json!(accepted))
    } else {
        Err(failures)
    })
}

fn owner_of(config: &Handles, proof: &Value) -> Result<api_catalog::Owner, Answer> {
    let (Some(reg), Some(challenges)) = (config.registry.clone(), config.challenges.clone()) else {
        return Err(dave::fail(503, "surfaces_unavailable"));
    };
    if !proof.is_object() {
        return Err(dave::fail(400, "invalid_proof"));
    }
    api_catalog::prove_owner(
        &reg,
        &challenges,
        config.audit.as_ref(),
        "surface.owner_proof",
        proof,
    )
}

fn publish_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let digest = digest_of(input)?;
    let body: PublishBody = serde_json::from_value(input["body"].clone())
        .map_err(|_| dave::fail(400, "invalid_body"))?;
    // The owner first. The tenant is the key's tenant, and a digest that tenant does not hold does not exist.
    let owner = owner_of(config, &body.proof)?;
    let Some(v) = load_version(c, &owner.tenant, &digest)? else {
        return Err(not_found_surface());
    };
    let bindings = BTreeMap::from([(v.audience.as_str().to_string(), body.role.clone())]);
    if let Some(p) = load_publication(c, &owner.tenant, &digest)? {
        return Err(refuse_with(409, "already_decided", p.state));
    }
    let outcome = gate(
        config,
        c,
        &owner.tenant,
        &digest,
        &v,
        &body.role,
        &authorize_action,
    )?;
    let accepted = match outcome {
        Ok(a) => a,
        Err(failures) => {
            audit(
                config,
                "surface.publish",
                (&owner.fingerprint, ActorKind::User),
                &owner.tenant,
                &digest,
                false,
                json!({ "failures": failures }),
            );
            return Err((
                422,
                json!({ "error": "publication_gate_failed", "failures": failures }),
            ));
        }
    };
    let inserted = c
        .query(
            "insert into surface_publications (tenant_id, spec_digest, state, bindings, gate, published_by)
             values ($1::uuid, $2, 'published', $3::jsonb, $4::jsonb, $5) on conflict do nothing returning 1",
            &[
                Some(&owner.tenant),
                Some(&digest),
                Some(&json!(bindings).to_string()),
                Some(&accepted.to_string()),
                Some(&owner.fingerprint),
            ],
        )
        .map_err(dave::pg)?;
    if inserted.rows.is_empty() {
        return Err(refuse_with(409, "already_decided", "published"));
    }
    audit(
        config,
        "surface.publish",
        (&owner.fingerprint, ActorKind::User),
        &owner.tenant,
        &digest,
        true,
        json!({ "bindings": bindings, "gate": accepted }),
    );
    Ok((
        201,
        json!({ "spec_digest": digest, "state": "published", "bindings": bindings, "gate": accepted }),
    ))
}

fn revoke_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let digest = digest_of(input)?;
    let body: RevokeBody = serde_json::from_value(input["body"].clone())
        .map_err(|_| dave::fail(400, "invalid_body"))?;
    let owner = owner_of(config, &body.proof)?;
    if load_version(c, &owner.tenant, &digest)?.is_none() {
        return Err(not_found_surface());
    }
    let revoked = c
        .query(
            "update surface_publications set state = 'revoked', revoked_by = $3, revoked_at = now()
             where tenant_id = $1::uuid and spec_digest = $2 and state = 'published' returning 1",
            &[Some(&owner.tenant), Some(&digest), Some(&owner.fingerprint)],
        )
        .map_err(dave::pg)?;
    let allowed = !revoked.rows.is_empty();
    audit(
        config,
        "surface.revoke",
        (&owner.fingerprint, ActorKind::User),
        &owner.tenant,
        &digest,
        allowed,
        json!({}),
    );
    if !allowed {
        return Err(refuse_with(
            409,
            "not_published",
            "only a published surface can be revoked",
        ));
    }
    Ok((200, json!({ "spec_digest": digest, "state": "revoked" })))
}

/// Everything a serve or an action needs, or the refusal.
struct Serving {
    who: Who,
    version: Version,
    role: String,
    scoped_service: UiService,
}

fn serving(
    config: &Handles,
    c: &mut Connection,
    input: &Value,
    digest: &str,
) -> Result<Serving, Answer> {
    let w = who(config, c, &input["caller"])?;
    // A digest the caller's tenant does not hold is not found, whichever tenant holds it.
    let Some(v) = load_version(c, &w.tenant, digest)? else {
        return Err(not_found_surface());
    };
    let Some(p) = load_publication(c, &w.tenant, digest)? else {
        return Err(dave::fail(404, "not_published"));
    };
    if p.state != "published" {
        return Err(dave::fail(410, "surface_revoked"));
    }
    let bound = if v.audience == w.audience {
        p.bindings.get(w.audience.as_str()).cloned()
    } else {
        None
    };
    let Some(role) = bound else {
        audit(
            config,
            "surface.serve",
            (&w.actor, ActorKind::User),
            &w.tenant,
            digest,
            false,
            json!({ "reason": "audience_not_bound", "audience": w.audience.as_str() }),
        );
        return Err(dave::fail(403, "audience_not_bound"));
    };
    // The caller's own catalog, now. A grant the catalog no longer holds stops the surface at once.
    if let Err((status, doc)) = references_hold(&w.catalog, &v.spec, &v.operations) {
        audit(
            config,
            "surface.serve",
            (&w.actor, ActorKind::User),
            &w.tenant,
            digest,
            false,
            json!({ "reason": "catalog_grant_stale", "detail": doc }),
        );
        let _ = status;
        return Err((
            409,
            json!({ "error": "catalog_grant_stale", "detail": doc["error"], "reference": doc["detail"] }),
        ));
    }
    let svc = UiService::new(v.spec.clone())
        .map_err(|e| refuse_with(422, "spec_invalid", e.to_string()))?;
    Ok(Serving {
        who: w,
        version: v,
        role,
        scoped_service: svc,
    })
}

fn page_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let digest = digest_of(input)?;
    let class = class_of(input["class"].as_str().unwrap_or("desktop"))
        .ok_or_else(|| dave::fail(400, "unknown_class"))?;
    let s = serving(config, c, input, &digest)?;
    let scoped = s
        .scoped_service
        .serve_surface(&s.role, class)
        .map_err(|_| dave::fail(404, "class_not_available"))?;
    // Browser proof: the latest report for this role and class passed against the render served now.
    let subject = format!("{}/{}", s.role, class.as_str());
    let held = latest_evidence(c, &s.who.tenant, &digest)?;
    let covered = held.iter().any(|e| {
        e["kind"] == "browser"
            && e["subject"] == json!(subject)
            && e["passed"] == json!(true)
            && e["render_digest"] == json!(render_digest(&scoped))
    });
    if !covered {
        return Err(dave::fail(409, "browser_proof_missing"));
    }
    let data = tenant_data(c, &s.who.tenant)?;
    let rendered = render(&s.version.spec, &scoped, &data)
        .map_err(|e| refuse_with(422, "component_not_supported", e))?;
    let html = page(&s.version.spec, &scoped, &rendered, &digest, &Mode::Live);
    Ok((200, json!({ "html": html, "script": "live" })))
}

fn action_op(config: &Handles, c: &mut Connection, input: &Value) -> Result<Answer, Answer> {
    let digest = digest_of(input)?;
    let name = input["name"].as_str().unwrap_or("").to_string();
    let s = serving(config, c, input, &digest)?;
    // Authorized again, here, by the role the owner bound. Nothing the page showed is trusted.
    let (status, doc, allowed) = match authorize_action(&s.scoped_service, &s.role, &name) {
        Ok(done) => (
            200,
            json!({ "applied": done.applied, "action": done.action, "capability": done.capability }),
            true,
        ),
        Err(ActionError::Denied {
            reason, capability, ..
        }) => (
            403,
            json!({ "error": "action_denied", "capability": capability, "reason": reason }),
            false,
        ),
        Err(ActionError::UnknownAction { .. }) => {
            (404, json!({ "error": "unknown_action" }), false)
        }
        Err(ActionError::UnknownRole { .. }) => (403, json!({ "error": "unknown_role" }), false),
    };
    audit(
        config,
        "surface.action",
        (&s.who.actor, ActorKind::User),
        &s.who.tenant,
        &digest,
        allowed,
        json!({ "action": name, "role": s.role, "audience": s.who.audience.as_str() }),
    );
    Ok((status, doc))
}

/// The worker's handles a blocking step needs, cloned out of [`Config`] so the step owns them.
struct Handles {
    dave: bool,
    registry: Option<Arc<crate::registry::Registry>>,
    challenges: Option<Arc<melt_auth::challenge::ChallengeStore>>,
    audit: Option<Arc<melt_data::audit::AuditLog>>,
}

// ---- The edge ----

fn digest_param(req: &Request) -> Option<String> {
    req.param("digest")
        .filter(|d| digest_shape(d))
        .map(str::to_string)
}

fn query_param(req: &Request, key: &str) -> Option<String> {
    req.head
        .uri
        .query()?
        .split('&')
        .find_map(|kv| kv.strip_prefix(&format!("{key}=")))
        .map(str::to_string)
}

fn caller_json(caller: &api_catalog::Caller) -> Value {
    match caller {
        api_catalog::Caller::Member { agent, scopes } => {
            json!({ "kind": "member", "agent": agent, "scopes": scopes })
        }
        api_catalog::Caller::Browser { address, scopes } => {
            json!({ "kind": "browser", "address": address, "scopes": scopes })
        }
    }
}

async fn call_worker(
    api: &Api,
    op: &str,
    body: &Value,
    trace: &melt_quic::TraceContext,
) -> Result<(u16, Value), Box<Response>> {
    let answer = async {
        let mut call = api.link.start(op, trace).await.ok()?;
        call.request()
            .write_all(body.to_string().as_bytes())
            .await
            .ok()?;
        call.finish_request().ok()?;
        let status = call.status().await.ok()?;
        let reply = call.response().read_to_end(1 << 20).await.ok()?;
        Some((status, serde_json::from_slice::<Value>(&reply).ok()?))
    }
    .await;
    answer.ok_or_else(|| Box::new(dave::refuse(StatusCode::BAD_GATEWAY, "worker_unavailable")))
}

fn json_response(status: u16, doc: &Value) -> Response {
    dave::respond(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        doc,
    )
}

/// A page, with the content security policy that admits only Platform's script for its mode.
fn html_response(doc: &Value) -> Response {
    let script = if doc["script"] == "preview" {
        PREVIEW_JS
    } else {
        LIVE_JS
    };
    let mut res = http::Response::new(melt_http::full(
        doc["html"].as_str().unwrap_or("").to_string(),
    ));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    if let Ok(v) = header::HeaderValue::from_str(&csp(script)) {
        h.insert(
            header::HeaderName::from_static("content-security-policy"),
            v,
        );
    }
    h.insert(
        header::HeaderName::from_static("referrer-policy"),
        header::HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::HeaderName::from_static("x-content-type-options"),
        header::HeaderValue::from_static("nosniff"),
    );
    res
}

/// Identify a member or a browser, send `op` to the worker with the request's own parts, and answer JSON.
async fn forward(api: Arc<Api>, req: Request, op: &str, with_body: bool, extra: Value) -> Response {
    let caller = match api_catalog::identify(&api, &req).await {
        Ok(c) => caller_json(&c),
        Err(denied) => return *denied,
    };
    let trace = dave::trace_of(&req);
    let digest = digest_param(&req);
    if req.param("digest").is_some() && digest.is_none() {
        return dave::refuse(StatusCode::NOT_FOUND, "surface_not_found");
    }
    let mut input = json!({ "caller": caller, "digest": digest });
    if let Value::Object(m) = extra {
        for (k, v) in m {
            input[k] = v;
        }
    }
    if with_body {
        let Some(body) = dave::body_json(req, MAX_BODY).await else {
            return dave::refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
        };
        input["body"] = body;
    }
    match call_worker(&api, op, &input, &trace).await {
        Ok((200, doc)) if op == "surface.page" => html_response(&doc),
        Ok((status, doc)) => json_response(status, &doc),
        Err(r) => *r,
    }
}

/// `POST /v1/surfaces`.
pub async fn create(api: Arc<Api>, req: Request) -> Response {
    forward(api, req, "surface.create", true, json!({})).await
}

/// `GET /v1/surfaces`.
pub async fn list(api: Arc<Api>, req: Request) -> Response {
    forward(api, req, "surface.list", false, json!({})).await
}

/// `GET /v1/surfaces/catalogs/:audience`.
pub async fn catalog(api: Arc<Api>, req: Request) -> Response {
    let audience = req.param("audience").unwrap_or("").to_string();
    forward(
        api,
        req,
        "surface.catalog",
        false,
        json!({ "audience": audience }),
    )
    .await
}

/// `GET /v1/surfaces/:digest`.
pub async fn get(api: Arc<Api>, req: Request) -> Response {
    forward(api, req, "surface.get", false, json!({})).await
}

/// `POST /v1/surfaces/:digest/preview`.
pub async fn preview(api: Arc<Api>, req: Request) -> Response {
    forward(api, req, "surface.preview", false, json!({})).await
}

/// `GET /v1/surfaces/:digest/page?class=`.
pub async fn serve(api: Arc<Api>, req: Request) -> Response {
    let class = query_param(&req, "class").unwrap_or_else(|| "desktop".into());
    forward(api, req, "surface.page", false, json!({ "class": class })).await
}

/// `POST /v1/surfaces/:digest/actions/:name`.
pub async fn action(api: Arc<Api>, req: Request) -> Response {
    let name = req.param("name").unwrap_or("").to_string();
    forward(api, req, "surface.action", false, json!({ "name": name })).await
}

/// A route the owner's proof or a proof token authorizes. The worker authenticates it.
async fn open_route(
    api: Arc<Api>,
    req: Request,
    op: &str,
    with_body: bool,
    extra: Value,
) -> Response {
    let trace = dave::trace_of(&req);
    let Some(digest) = digest_param(&req) else {
        return dave::refuse(StatusCode::NOT_FOUND, "surface_not_found");
    };
    let mut input = json!({ "digest": digest });
    if let Value::Object(m) = extra {
        for (k, v) in m {
            input[k] = v;
        }
    }
    if with_body {
        let Some(body) = dave::body_json(req, MAX_BODY).await else {
            return dave::refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
        };
        input["body"] = body;
    }
    match call_worker(&api, op, &input, &trace).await {
        Ok((200, doc)) if op == "surface.preview_page" => html_response(&doc),
        Ok((status, doc)) => json_response(status, &doc),
        Err(r) => *r,
    }
}

/// `GET /v1/surfaces/:digest/preview?token=`.
pub async fn preview_page(api: Arc<Api>, req: Request) -> Response {
    let token = query_param(&req, "token").unwrap_or_default();
    open_route(
        api,
        req,
        "surface.preview_page",
        false,
        json!({ "token": token }),
    )
    .await
}

/// `POST /v1/surfaces/:digest/preview/action`.
pub async fn preview_action(api: Arc<Api>, req: Request) -> Response {
    open_route(api, req, "surface.preview_action", true, json!({})).await
}

/// `POST /v1/surfaces/:digest/preview/report`.
pub async fn preview_report(api: Arc<Api>, req: Request) -> Response {
    open_route(api, req, "surface.preview_report", true, json!({})).await
}

/// `POST /v1/surfaces/:digest/publish`.
pub async fn publish(api: Arc<Api>, req: Request) -> Response {
    open_route(api, req, "surface.publish", true, json!({})).await
}

/// `POST /v1/surfaces/:digest/revoke`.
pub async fn revoke(api: Arc<Api>, req: Request) -> Response {
    open_route(api, req, "surface.revoke", true, json!({})).await
}

/// Whether the auth layer leaves `path` open. Each handler above authenticates itself.
pub fn is_open_path(path: &str) -> bool {
    path == "/v1/surfaces" || path.starts_with("/v1/surfaces/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Value {
        json!({
            "name": "projects",
            "runtimeVersion": "1",
            "entities": [{ "name": "Project", "fields": [
                { "name": "project_id", "type": "id" }, { "name": "name", "type": "text" }] }],
            "surfaces": {
                "desktop": { "component": "stack", "props": { "direction": "column" }, "children": [
                    { "component": "heading", "props": { "text": "Projects" } },
                    { "component": "data-table", "bind": "Project", "props": { "columns": ["project_id", "name"] } },
                    { "component": "action", "action": "open", "props": { "label": "Open project" } },
                    { "component": "action", "action": "save", "props": { "label": "Save project" } }
                ] },
                "mobile": { "component": "stack", "children": [
                    { "component": "data-table", "bind": "Project", "props": { "columns": ["name"] } },
                    { "component": "action", "action": "open", "props": { "label": "Open project" } }
                ] }
            },
            "actions": [
                { "name": "open", "capability": "view.navigate" },
                { "name": "save", "capability": "entity.save", "entity": "Project" }
            ],
            "roles": { "editor": ["open", "save"], "viewer": ["open"] }
        })
    }

    #[test]
    fn canonical_bytes_ignore_key_order() {
        let a: Value = serde_json::from_str(r#"{"b":1,"a":{"d":[1,2],"c":"x"}}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":{"c":"x","d":[1,2]},"b":1}"#).unwrap();
        assert_eq!(canonical(&a), canonical(&b));
        let ops: BTreeSet<String> = BTreeSet::new();
        assert_eq!(
            spec_digest(&a, &ops, Audience::Member),
            spec_digest(&b, &ops, Audience::Member)
        );
        let mut other = BTreeSet::new();
        other.insert("projects.list".to_string());
        assert_ne!(
            spec_digest(&a, &ops, Audience::Member),
            spec_digest(&a, &other, Audience::Member)
        );
        assert_ne!(
            spec_digest(&a, &ops, Audience::Member),
            spec_digest(&a, &ops, Audience::Browser)
        );
    }

    #[test]
    fn executable_content_is_found_in_a_value_or_a_key() {
        let mut s = spec();
        assert_eq!(executable_content(&s, ""), None);
        for bad in [
            "<script>x</script>",
            "javascript:alert(1)",
            "{{ eval }}",
            "${x}",
            "a\u{0}b",
            "DATA:text/html,x",
        ] {
            s["surfaces"]["desktop"]["children"][0]["props"]["text"] = json!(bad);
            assert!(executable_content(&s, "").is_some(), "{bad}");
        }
    }

    #[test]
    fn the_gates_pass_a_good_spec_and_name_what_is_wrong_with_a_bad_one() {
        assert!(run_gates(&spec()).passed());
        let mut s = spec();
        s["surfaces"]["desktop"]["children"][1]["bind"] = json!("Missing");
        assert!(run_gates(&s).bindings.iter().any(|p| p.contains("Missing")));
        let mut s = spec();
        s["roles"]["viewer"] = json!(["open", "ghost"]);
        assert!(run_gates(&s).bindings.iter().any(|p| p.contains("ghost")));
        let mut s = spec();
        s["surfaces"]["desktop"]["children"][0]["component"] = json!("chart");
        assert!(!run_gates(&s).vocabulary.is_empty());
        let mut s = spec();
        s["surfaces"]["desktop"]["children"][2]["props"] = json!({});
        assert!(run_gates(&s)
            .bindings
            .iter()
            .any(|p| p.contains("accessible label")));
        let mut s = spec();
        s["surfaces"]["desktop"]["children"][0]["component"] = json!("holo-deck");
        assert!(!run_gates(&s).schema.is_empty());
    }

    #[test]
    fn a_role_is_judged_by_name_and_by_capability() {
        // `a` and `b` share a capability. A role that holds only `a` must not run `b`, though the pinned
        // library checks the capability alone.
        let mut s = spec();
        s["actions"] = json!([
            { "name": "open", "capability": "view.navigate" },
            { "name": "open_other", "capability": "view.navigate" }
        ]);
        s["roles"] = json!({ "viewer": ["open"] });
        s["surfaces"]["desktop"]["children"] = json!([
            { "component": "action", "action": "open", "props": { "label": "Open" } }
        ]);
        s["surfaces"]["mobile"]["children"] = json!([
            { "component": "action", "action": "open", "props": { "label": "Open" } }
        ]);
        let svc = UiService::new(s).unwrap();
        assert!(
            svc.execute_action("viewer", "open_other", None).is_ok(),
            "the library alone allows it"
        );
        assert!(authorize_action(&svc, "viewer", "open").is_ok());
        assert!(authorize_action(&svc, "viewer", "open_other").is_err());
    }

    #[test]
    fn the_executed_role_gate_rejects_a_server_that_skips_reauthorization() {
        let s = spec();
        let roles = roles_of(&s);
        let honest = server_checks(&s, &roles, &authorize_action);
        assert!(honest.iter().all(|o| o.passed), "{honest:?}");
        // Defeat: an executor that allows every action. The viewer must not be able to save.
        let permissive: &dyn Fn(&UiService, &str, &str) -> Result<ActionResult, ActionError> =
            &|_svc, _role, action| {
                Ok(ActionResult {
                    action: action.to_string(),
                    capability: "view.navigate".into(),
                    privileged: false,
                    applied: true,
                    payload: None,
                })
            };
        let broken = server_checks(&s, &roles, permissive);
        let viewer = broken
            .iter()
            .find(|o| o.kind == "role_journey" && o.subject == "viewer")
            .unwrap();
        assert!(!viewer.passed, "{viewer:?}");
        // An executor that denies everything fails the editor, whose grants the spec lists.
        let deny: &dyn Fn(&UiService, &str, &str) -> Result<ActionResult, ActionError> =
            &|_svc, role, _action| {
                Err(ActionError::Denied {
                    role: role.into(),
                    capability: "x".into(),
                    reason: "no".into(),
                })
            };
        let denied = server_checks(&s, &roles, deny);
        assert!(denied
            .iter()
            .any(|o| o.kind == "role_journey" && o.subject == "editor" && !o.passed));
    }

    #[test]
    fn server_checks_run_for_every_role_and_class() {
        let outcomes = server_checks(&spec(), &roles_of(&spec()), &authorize_action);
        let kinds = |k: &str| outcomes.iter().filter(|o| o.kind == k).count();
        assert_eq!(kinds("vamp"), 1);
        assert_eq!(kinds("role_journey"), 2);
        assert_eq!(kinds("accessibility"), 4);
        assert_eq!(kinds("responsive"), 4);
        // A mobile surface that is missing fails the responsive check for that class.
        let mut s = spec();
        s["surfaces"].as_object_mut().unwrap().remove("mobile");
        let outcomes = server_checks(&s, &roles_of(&s), &authorize_action);
        assert!(outcomes
            .iter()
            .any(|o| o.kind == "responsive" && o.subject.ends_with("/mobile") && !o.passed));
    }

    #[test]
    fn rendering_escapes_text_and_prunes_what_the_role_lacks() {
        let s = spec();
        let svc = UiService::new(s.clone()).unwrap();
        let viewer = svc.serve_surface("viewer", SurfaceClass::Desktop).unwrap();
        let editor = svc.serve_surface("editor", SurfaceClass::Desktop).unwrap();
        let mut data = Data::new();
        data.insert(
            "Project".into(),
            vec![BTreeMap::from([
                ("project_id".to_string(), "p1".to_string()),
                ("name".to_string(), "<b>&\"x\"</b>".to_string()),
            ])],
        );
        let v = render(&s, &viewer, &data).unwrap();
        let e = render(&s, &editor, &data).unwrap();
        assert_eq!(v.buttons.len(), 1);
        assert_eq!(e.buttons.len(), 2);
        assert!(!v.html.contains("Save project"));
        assert!(!e.html.contains("<b>"), "{}", e.html);
        assert!(e.html.contains("&lt;b&gt;&amp;&quot;x&quot;&lt;/b&gt;"));
        assert_ne!(render_digest(&viewer), render_digest(&editor));
    }

    fn expect() -> Expect {
        Expect {
            class: SurfaceClass::Desktop,
            buttons: vec![
                Button {
                    action: "open".into(),
                    label: "Open project".into(),
                },
                Button {
                    action: "save".into(),
                    label: "Save project".into(),
                },
            ],
            tables: vec![Table {
                entity: "Project".into(),
                columns: vec!["project_id".into(), "name".into()],
            }],
            journey: BTreeMap::from([
                ("open".to_string(), 200),
                ("save".to_string(), 200),
                ("purge".to_string(), 403),
            ]),
        }
    }

    fn report() -> Value {
        json!({
            "viewport": { "w": 1280, "h": 900 }, "scroll_w": 1280, "lang": "en", "title": "projects", "h1": "projects",
            "controls": [
                { "tag": "button", "action": "open", "name": "Open project", "w": 140, "h": 44, "left": 16, "right": 156 },
                { "tag": "button", "action": "save", "name": "Save project", "w": 140, "h": 44, "left": 16, "right": 156 }
            ],
            "tables": [{ "entity": "Project", "headers": ["project_id", "name"] }],
            "journey": [{ "action": "open", "status": 200 }, { "action": "save", "status": 200 }, { "action": "purge", "status": 403 }],
            "console_errors": 0, "user_agent": "test"
        })
    }

    fn served() -> Vec<(String, u16)> {
        vec![
            ("open".into(), 200),
            ("save".into(), 200),
            ("purge".into(), 403),
        ]
    }

    #[test]
    fn a_report_that_matches_what_was_rendered_and_served_passes() {
        assert_eq!(
            verify_report(&expect(), &report(), &served()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_report_that_departs_from_the_render_or_the_server_is_a_failure() {
        let e = expect();
        let mut r = report();
        r["viewport"]["w"] = json!(400);
        assert!(
            !verify_report(&e, &r, &served()).is_empty(),
            "a phone is not a desktop"
        );
        let mut r = report();
        r["scroll_w"] = json!(2000);
        assert!(!verify_report(&e, &r, &served()).is_empty());
        let mut r = report();
        r["console_errors"] = json!(1);
        assert!(!verify_report(&e, &r, &served()).is_empty());
        let mut r = report();
        r["controls"][0]["name"] = json!("Delete everything");
        assert!(!verify_report(&e, &r, &served()).is_empty());
        let mut r = report();
        r["controls"][0]["h"] = json!(10);
        assert!(!verify_report(&e, &r, &served()).is_empty());
        let mut r = report();
        r["controls"].as_array_mut().unwrap().push(json!({ "tag": "a", "action": null, "name": "x", "w": 50, "h": 50, "left": 0, "right": 50 }));
        assert!(!verify_report(&e, &r, &served()).is_empty());
        let mut r = report();
        r["journey"][2]["status"] = json!(200);
        assert!(
            !verify_report(&e, &r, &served()).is_empty(),
            "the hostile action must be refused"
        );
        // The report says the server refused. The server never answered that call.
        let unserved = vec![("open".to_string(), 200), ("save".to_string(), 200)];
        assert!(!verify_report(&e, &report(), &unserved).is_empty());
        // The server served an allow where the role holds nothing.
        let allowed = vec![
            ("open".to_string(), 200),
            ("save".to_string(), 200),
            ("purge".to_string(), 200),
        ];
        assert!(!verify_report(&e, &report(), &allowed).is_empty());
        let mut r = report();
        r["lang"] = json!("");
        assert!(!verify_report(&e, &r, &served()).is_empty());
    }

    #[test]
    fn a_mobile_proof_needs_a_phone_sized_viewport() {
        let mut e = expect();
        e.class = SurfaceClass::Mobile;
        let mut r = report();
        assert!(
            !verify_report(&e, &r, &served()).is_empty(),
            "1280px is not a phone"
        );
        r["viewport"]["w"] = json!(390);
        r["scroll_w"] = json!(390);
        r["controls"][0]["right"] = json!(156);
        assert_eq!(verify_report(&e, &r, &served()), Vec::<String>::new());
    }

    #[test]
    fn the_page_carries_only_platforms_script_under_its_hash() {
        let s = spec();
        let svc = UiService::new(s.clone()).unwrap();
        let scoped = svc.serve_surface("editor", SurfaceClass::Desktop).unwrap();
        let r = render(&s, &scoped, &Data::new()).unwrap();
        let live = page(&s, &scoped, &r, &"a".repeat(64), &Mode::Live);
        assert!(live.contains(&format!("<script>{LIVE_JS}</script>")));
        assert_eq!(live.matches("<script").count(), 1);
        let preview = page(
            &s,
            &scoped,
            &r,
            &"a".repeat(64),
            &Mode::Preview {
                token: &"b".repeat(64),
            },
        );
        assert!(preview.contains(&"b".repeat(64)));
        assert!(csp(PREVIEW_JS).contains(&script_hash(PREVIEW_JS)));
        assert_ne!(csp(PREVIEW_JS), csp(LIVE_JS));
    }

    #[test]
    fn a_digest_is_sixty_four_lowercase_hex_digits() {
        assert!(digest_shape(&"0".repeat(64)));
        assert!(!digest_shape(&"A".repeat(64)));
        assert!(!digest_shape("abc"));
        assert!(!digest_shape(&format!("../{}", "a".repeat(61))));
    }

    #[test]
    fn open_paths_are_the_surface_routes_only() {
        assert!(is_open_path("/v1/surfaces"));
        assert!(is_open_path(&format!(
            "/v1/surfaces/{}/page",
            "a".repeat(64)
        )));
        assert!(!is_open_path("/v1/surfacesx"));
        assert!(!is_open_path("/v1/catalog"));
    }
}
