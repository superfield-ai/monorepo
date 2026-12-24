//! The versioned, principal-scoped catalog of permitted data, actions and Chord vocabulary
//! (`platform/docs/ui-scheme.md`, "Proposed Platform API catalog"; feature `platform-authorized-api-catalog`).
//!
//! The catalog tells an agent, and through it a generated company interface, what its caller may use. It is
//! derived on every request from the caller's tenant, project policy and credential. It is a description, never
//! authority:
//! - **Scoped.** One catalog is for one tenant and one audience: `member` (an enrolled agent's session),
//!   `browser` (a paired browser holding the `billing` role), or `owner` (the recovery-key holder, by proof of
//!   possession). It lists only the operations that audience's credential would pass today, and only the
//!   tenant's own projects. An operation another audience alone could use is absent, not marked "denied".
//! - **Derived.** Each entry names the gate the real route applies (a session scope, a project service that
//!   must be enabled on a repository, a configured model provider, a role). The table below is read by the
//!   same code that builds the catalog, and `tests/authorized_api_catalog.rs` compares both with the routes.
//! - **Pinned.** The Chord vocabulary comes from `melt-ui`'s embedded `runtimeVersion` 1 contract, after its
//!   digest pin verifies. A pin that does not verify refuses the catalog (`chord_pin_unverified`).
//! - **Versioned.** `catalog_version` is the shape. `policy_digest` is the SHA-256 of everything else in the
//!   catalog, so any change of project, service, scope, role, contract or operation set changes it.
//! - **Fail closed.** `POST /v1/catalog/check` takes the versions and references an agent's spec used. A
//!   different catalog version, Chord version or policy digest answers 409. A capability the pinned registry
//!   does not name, a capability Platform offers no server-side authority for, or an operation absent from this
//!   caller's catalog answers 422. Nothing is admitted on a guess.
//! - **Rechecked.** Every action route keeps its own authorization (scope, tenant, service enablement, role,
//!   proof). A caller that edits a catalog, or presents an operation it was never offered, reaches the same
//!   refusal it always did. No route reads this module to decide.
//!
//! Routes (all open at the auth layer, because a browser has a cookie and not a bearer; this module
//! authenticates each itself and refuses anything it cannot identify):
//! - `GET /v1/catalog`: a member's bearer session, or a browser session cookie. A bearer that is present but
//!   not a claimed agent's session is refused, never retried as a cookie.
//! - `POST /v1/catalog` with `{"challenge_id", "public_key", "signature"}`: the owner. The proof answers a
//!   `prove` challenge from `POST /v1/recovery-keys/challenges` for the tenant's active recovery key. The
//!   challenge is single use and the key must still be active. A bearer on this request counts for nothing.
//! - `POST /v1/catalog/check`: a member or browser reads whether a spec's references still hold.
//!
//! Worker operations: `catalog.member`, `catalog.browser`, `catalog.owner`.
//!
//! What it never lists: the first claim, because it comes before any credential. The discovery document describes
//! it (`contracts/agent-discovery.v1.json`, `claim.recovery_key`): the claim proves the agent key and a fresh
//! recovery key together, and creates the tenant with that key active (`platform/docs/onboarding.md`,
//! "Recovery-key protocol and provisioning"). Nor does it list a way to provision or revoke a recovery key, or a
//! session renewal that makes a tenant: none exists. The owner changes the key only by rotation.
//!
//! What it does not list yet: dataset and model operations (tenant-scoped by `platform-dataset-admit-tenant-scope`, not yet a row),
//! EULA acceptance and withdrawal, request artifact and snapshot transfer, usage posting, and anything the
//! executor alone calls. Absence is safe. A later feature adds an operation by adding a row.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_auth::challenge::ChallengeError;
use melt_core::{ActorKind, AuditEntry, AuditResult};
use melt_cred::ccsd::SIGN_DOMAIN;
use melt_http::{Request, Response, StatusCode};
use melt_quic::Call;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use superfield_platform::forge::api::{self, Standing};
use superfield_platform::forge::pages;
use superfield_platform::forge::tickets::DEFAULT_TEMPLATE_FIELDS;
use superfield_platform::forge::views;

use crate::dave::{self, Answer};
use crate::edge::{Api, SCOPE_AGENT_SELF};
use crate::pairing;
use crate::registry::uuid_shape;
use crate::worker::Config;

/// The shape of the catalog document. Bump on a change to it.
pub const CATALOG_VERSION: &str = "1";
const MAX_BODY: usize = 16 * 1024;
/// The Chord capabilities for which Platform has a server-side authority today. `view.navigate` moves a cursor
/// and writes nothing. The rest ((`entity.save`, `studio.steer`, `studio.publish`)) are named
/// by the pinned registry, and Platform has no entity store or studio tooling behind them yet, so the catalog
/// lists them as not offered. A spec that references one fails the check.
const OFFERED_CAPABILITIES: [&str; 1] = ["view.navigate"];
const SURFACE_CLASSES: [&str; 2] = ["desktop", "mobile"];

// ---- The policy a catalog is derived from ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    Owner,
    Member,
    Browser,
}

impl Audience {
    pub fn as_str(self) -> &'static str {
        match self {
            Audience::Owner => "owner",
            Audience::Member => "member",
            Audience::Browser => "browser",
        }
    }

    /// The role the audience holds in the tenant.
    fn role(self) -> &'static str {
        match self {
            Audience::Owner => "owner",
            Audience::Member => "member",
            Audience::Browser => "billing",
        }
    }
}

/// One project as the caller's tenant holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectView {
    pub project_id: String,
    pub name: String,
    pub repositories: Vec<String>,
    /// `audit`, `ci`, `task`, `app`: enabled or not. A legacy `deployment` row counts as `app`.
    pub services: BTreeMap<String, bool>,
}

/// Everything a catalog is derived from. The worker fills it from the database and the verified credential.
#[derive(Debug, Clone)]
pub struct Policy {
    pub audience: Audience,
    pub tenant: String,
    /// The session scopes the credential carries. Empty for a browser or an owner.
    pub scopes: BTreeSet<String>,
    /// Whether a model provider is configured, which Dave's routes need.
    pub dave: bool,
    /// Whether the forge is on for this caller: `PLATFORM_FORGE_CONFIG` is set, and a browser reads some project of
    /// the tenant.
    pub forge: bool,
    pub projects: Vec<ProjectView>,
}

impl Policy {
    /// Whether a project of this tenant has `service` enabled on at least one attached repository. A request
    /// for the service needs exactly that (`requests::service_enabled`).
    fn service_usable(&self, service: &str) -> bool {
        self.projects.iter().any(|p| {
            !p.repositories.is_empty() && p.services.get(service).copied().unwrap_or(false)
        })
    }
}

// ---- The operations ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    Read,
    Write,
}

/// One operation Platform serves, and the gates its route applies.
struct OpDef {
    id: &'static str,
    audience: Audience,
    method: &'static str,
    path: &'static str,
    effect: Effect,
    /// The session scope the route requires, besides `agent:self`.
    scope: Option<&'static str>,
    /// The project service that must be enabled on a repository.
    service: Option<&'static str>,
    /// The route needs a configured model provider.
    dave: bool,
    /// The entity the operation reads or writes, when the catalog describes one.
    entity: Option<&'static str>,
    /// The named request body, from [`request_schema`].
    body: Option<&'static str>,
    /// Authority beyond a session, in words for an agent.
    authority: &'static str,
    summary: &'static str,
}

const fn op(
    id: &'static str,
    audience: Audience,
    method: &'static str,
    path: &'static str,
    effect: Effect,
    summary: &'static str,
) -> OpDef {
    OpDef {
        id,
        audience,
        method,
        path,
        effect,
        scope: None,
        service: None,
        dave: false,
        entity: None,
        body: None,
        authority: "",
        summary,
    }
}

const OPERATIONS: &[OpDef] = &[
    // ---- member: an enrolled agent's session ----
    OpDef {
        entity: Some("Agent"),
        authority: "session",
        ..op(
            "identity.me",
            Audience::Member,
            "GET",
            "/v1/me",
            Effect::Read,
            "The calling agent: its tenant, role and grants.",
        )
    },
    OpDef {
        entity: Some("Project"),
        authority: "session, tenant",
        ..op(
            "projects.list",
            Audience::Member,
            "GET",
            "/v1/projects",
            Effect::Read,
            "The tenant's projects with their repositories and enabled services.",
        )
    },
    OpDef {
        entity: Some("Project"),
        authority: "session, tenant",
        ..op(
            "projects.get",
            Audience::Member,
            "GET",
            "/v1/projects/{project_id}",
            Effect::Read,
            "One project of the tenant.",
        )
    },
    OpDef {
        entity: Some("Project"),
        body: Some("project.create"),
        authority: "session, tenant",
        ..op(
            "projects.create",
            Audience::Member,
            "POST",
            "/v1/projects",
            Effect::Write,
            "Create a project in the tenant. Every service starts disabled.",
        )
    },
    OpDef {
        entity: Some("Project"),
        body: Some("project.attach"),
        authority: "session, tenant",
        ..op(
            "projects.attach_repository",
            Audience::Member,
            "POST",
            "/v1/projects/{project_id}/repos",
            Effect::Write,
            "Attach a repository of the tenant to a project.",
        )
    },
    OpDef {
        entity: Some("Project"),
        authority: "session, tenant",
        ..op(
            "projects.enable_service",
            Audience::Member,
            "POST",
            "/v1/projects/{project_id}/services/{service}/enable",
            Effect::Write,
            "Enable audit, ci, task or app for a project. Admission of work still checks it.",
        )
    },
    OpDef {
        entity: Some("Project"),
        authority: "session, tenant",
        ..op(
            "projects.disable_service",
            Audience::Member,
            "POST",
            "/v1/projects/{project_id}/services/{service}/disable",
            Effect::Write,
            "Disable audit, ci, task or app for a project.",
        )
    },
    OpDef {
        scope: Some("repo:create"),
        body: Some("repo.create"),
        authority: "session scope repo:create, tenant",
        ..op(
            "repos.create",
            Audience::Member,
            "POST",
            "/v1/repos",
            Effect::Write,
            "Create a repository on the Superfield remote, named under the tenant.",
        )
    },
    OpDef {
        scope: Some("git:read"),
        authority: "session scope git:read, tenant",
        ..op(
            "refs.list_protected",
            Audience::Member,
            "GET",
            "/v1/repos/{owner}/{name}/protected-refs",
            Effect::Read,
            "A repository's protected refs.",
        )
    },
    OpDef {
        scope: Some("git:write"),
        body: Some("refs.protect"),
        authority: "session scope git:write, tenant",
        ..op(
            "refs.protect",
            Audience::Member,
            "POST",
            "/v1/repos/{owner}/{name}/protected-refs",
            Effect::Write,
            "Protect one more ref. No call removes a protected ref.",
        )
    },
    OpDef {
        dave: true,
        body: Some("conversation.open"),
        authority: "session, tenant, configured model provider",
        ..op(
            "conversations.open",
            Audience::Member,
            "POST",
            "/v1/conversations",
            Effect::Write,
            "Open a conversation with Dave.",
        )
    },
    OpDef {
        dave: true,
        authority: "session, tenant, configured model provider",
        ..op(
            "conversations.get",
            Audience::Member,
            "GET",
            "/v1/conversations/{conversation_id}",
            Effect::Read,
            "A conversation of the tenant and its latest turns.",
        )
    },
    OpDef {
        dave: true,
        body: Some("conversation.message"),
        authority: "session, tenant, configured model provider, metered",
        ..op(
            "conversations.message",
            Audience::Member,
            "POST",
            "/v1/conversations/{conversation_id}/messages",
            Effect::Write,
            "Send Dave a message. An Idempotency-Key header makes a retry return the stored reply.",
        )
    },
    OpDef {
        service: Some("audit"),
        body: Some("request.audit"),
        authority: "session, tenant, service enabled on the repository, payment admission",
        ..op(
            "audits.submit",
            Audience::Member,
            "POST",
            "/v1/audits",
            Effect::Write,
            "Submit an audit of a commit. Needs an Idempotency-Key header.",
        )
    },
    OpDef {
        service: Some("ci"),
        body: Some("request.ci"),
        authority: "session, tenant, service enabled on the repository, payment admission",
        ..op(
            "ci.submit",
            Audience::Member,
            "POST",
            "/v1/ci/runs",
            Effect::Write,
            "Submit a CI run of a commit. Needs an Idempotency-Key header.",
        )
    },
    OpDef {
        service: Some("task"),
        body: Some("request.task"),
        authority: "session, tenant, service enabled on the repository, payment admission",
        ..op(
            "tasks.submit",
            Audience::Member,
            "POST",
            "/v1/tasks",
            Effect::Write,
            "Submit a task of a commit. Needs an Idempotency-Key header.",
        )
    },
    OpDef {
        service: Some("app"),
        body: Some("request.deployment"),
        authority: "session, tenant, service enabled on the repository, payment admission",
        ..op(
            "deployments.submit",
            Audience::Member,
            "POST",
            "/v1/deployments",
            Effect::Write,
            "Submit a deployment of an artifact digest. Needs an Idempotency-Key header.",
        )
    },
    OpDef {
        authority: "session, tenant",
        ..op(
            "requests.get",
            Audience::Member,
            "GET",
            "/v1/requests/{request_id}",
            Effect::Read,
            "A service request of the tenant and its artifacts.",
        )
    },
    OpDef {
        authority: "session, tenant",
        ..op(
            "requests.cancel",
            Audience::Member,
            "POST",
            "/v1/requests/{request_id}/cancel",
            Effect::Write,
            "Cancel a queued or running request of the tenant, optionally pinned to its exact incarnation. Answers 202 until the executor confirms nothing survives.",
        )
    },
    OpDef {
        authority: "session, tenant",
        ..op(
            "requests.results",
            Audience::Member,
            "GET",
            "/v1/requests/{request_id}/results",
            Effect::Read,
            "The published results of a request of the tenant.",
        )
    },
    OpDef {
        authority: "session, tenant",
        ..op(
            "requests.logs",
            Audience::Member,
            "GET",
            "/v1/requests/{request_id}/logs",
            Effect::Read,
            "The logs of a request of the tenant.",
        )
    },
    OpDef {
        authority: "session, tenant",
        ..op(
            "billing.ledger",
            Audience::Member,
            "GET",
            "/v1/billing/ledger",
            Effect::Read,
            "The tenant's deferred-credit ledger.",
        )
    },
    OpDef {
        authority: "session, tenant",
        ..op(
            "eula.rights",
            Audience::Member,
            "GET",
            "/v1/eula/rights",
            Effect::Read,
            "The tenant's recorded training-rights status.",
        )
    },
    OpDef {
        authority: "none, or a session for the caller's own state",
        ..op(
            "guide.read",
            Audience::Member,
            "GET",
            "/v1/guide",
            Effect::Read,
            "Everything in one document: what you did and the exact next calls, every service with its operations and an example, what each refusal means, and what this server does not have. JSON, or markdown with Accept: text/markdown.",
        )
    },
    OpDef {
        authority: "session",
        ..op(
            "catalog.get",
            Audience::Member,
            "GET",
            "/v1/catalog",
            Effect::Read,
            "This catalog.",
        )
    },
    OpDef {
        body: Some("catalog.check"),
        authority: "session",
        ..op(
            "catalog.check",
            Audience::Member,
            "POST",
            "/v1/catalog/check",
            Effect::Read,
            "Check that a spec's catalog, Chord and policy versions and references still hold.",
        )
    },
    // ---- browser: a paired browser with the billing role ----
    OpDef {
        entity: Some("BillingPage"),
        authority: "browser session cookie, billing role for the tenant, current pairing address",
        ..op(
            "billing.page",
            Audience::Browser,
            "GET",
            "/billing/{billing_id}",
            Effect::Read,
            "What the tenant owes and its prepaid balance.",
        )
    },
    OpDef {
        body: Some("billing.checkout"),
        authority: "browser session cookie, billing role for the tenant, current pairing address",
        ..op(
            "billing.checkout",
            Audience::Browser,
            "POST",
            "/billing/{billing_id}/checkout",
            Effect::Write,
            "Open one payment for the amount owed plus any prepaid balance. There is no subscription.",
        )
    },
    OpDef {
        authority: "browser session cookie",
        ..op(
            "catalog.get",
            Audience::Browser,
            "GET",
            "/v1/catalog",
            Effect::Read,
            "This catalog.",
        )
    },
    OpDef {
        body: Some("catalog.check"),
        authority: "browser session cookie",
        ..op(
            "catalog.check",
            Audience::Browser,
            "POST",
            "/v1/catalog/check",
            Effect::Read,
            "Check that a spec's catalog, Chord and policy versions and references still hold.",
        )
    },
    // ---- owner: the recovery-key holder, by proof of possession ----
    OpDef {
        body: Some("recovery_key.challenge"),
        authority: "a fresh challenge signed by the active recovery key",
        ..op(
            "recovery_key.rotate",
            Audience::Owner,
            "POST",
            "/v1/recovery-keys/challenges",
            Effect::Write,
            "Rotate the recovery key: ask for a rotate challenge, then submit the signed proof to /v1/recovery-keys.",
        )
    },
    OpDef {
        body: Some("recovery_key.challenge"),
        authority: "a fresh challenge signed by the active recovery key, and the new agent's own proof",
        ..op(
            "agents.enroll",
            Audience::Owner,
            "POST",
            "/v1/recovery-keys/challenges",
            Effect::Write,
            "Approve one exact new agent key: ask for an enroll challenge, then submit both proofs to /v1/agent-enrollments.",
        )
    },
];

/// A named request body, as a JSON Schema fragment. It describes the fields the route reads and no other: the
/// body-supplied tenant fields some routes tolerate are deliberately not advertised.
fn request_schema(name: &str) -> Value {
    let text = |extra: Value| {
        let mut m = Map::new();
        m.insert("type".into(), json!("string"));
        if let Value::Object(e) = extra {
            m.extend(e);
        }
        Value::Object(m)
    };
    let name_pattern = json!({ "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$" });
    let object = |props: Value, required: &[&str]| {
        json!({ "type": "object", "additionalProperties": false,
                "properties": props, "required": required })
    };
    // The default ticket template: the fields the plan holds for a feature.
    let ticket_fields = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": DEFAULT_TEMPLATE_FIELDS
            .iter()
            .map(|f| (f.to_string(), json!({ "type": "string" })))
            .collect::<Map<String, Value>>(),
    });
    match name {
        "project.create" => object(json!({ "name": text(name_pattern) }), &[]),
        "project.attach" => object(json!({ "repository": text(name_pattern) }), &["repository"]),
        "repo.create" => object(json!({ "name": text(name_pattern) }), &["name"]),
        "refs.protect" => object(
            json!({ "ref": text(json!({ "pattern": "^refs/" })) }),
            &["ref"],
        ),
        "conversation.open" => object(
            json!({ "mode": { "type": "string", "enum": ["onboarding", "support"] } }),
            &[],
        ),
        "conversation.message" => object(json!({ "text": text(json!({})) }), &["text"]),
        "request.audit" => object(
            json!({ "repository": text(name_pattern.clone()), "commit_sha": text(json!({})), "profile": text(json!({})) }),
            &["repository", "commit_sha", "profile"],
        ),
        "request.ci" => object(
            json!({ "repository": text(name_pattern.clone()), "commit_sha": text(json!({})), "operation": text(json!({})),
                    "workflow_digest": text(json!({ "pattern": "^sha256:[0-9a-f]{64}$" })) }),
            &["repository", "commit_sha", "operation", "workflow_digest"],
        ),
        "request.task" => object(
            json!({ "repository": text(name_pattern.clone()), "commit_sha": text(json!({})), "operation": text(json!({})) }),
            &["repository", "commit_sha", "operation"],
        ),
        "request.deployment" => object(
            json!({ "repository": text(name_pattern), "commit_sha": text(json!({})), "artifact_digest": text(json!({})) }),
            &["repository", "commit_sha", "artifact_digest"],
        ),
        "billing.checkout" => object(
            json!({ "prepaid_minor": { "type": "integer", "minimum": 0 } }),
            &["prepaid_minor"],
        ),
        "catalog.check" => object(
            json!({
                "catalog_version": text(json!({})),
                "policy_digest": text(json!({})),
                "chord": object(json!({ "runtime_version": text(json!({})), "registry_version": text(json!({})) }),
                    &["runtime_version", "registry_version"]),
                "capabilities": { "type": "array", "items": { "type": "string" } },
                "operations": { "type": "array", "items": { "type": "string" } },
            }),
            &["catalog_version", "policy_digest", "chord"],
        ),
        "recovery_key.challenge" => object(
            json!({
                "tenant_id": text(json!({})),
                "action": { "type": "string", "enum": ["prove", "rotate", "enroll"] },
                "public_key": text(json!({})),
                "target_public_key": text(json!({})),
            }),
            &["tenant_id", "action", "public_key"],
        ),
        "forge.ticket.open" => object(
            json!({ "ticket": text(json!({})), "branch": text(json!({})), "fields": ticket_fields }),
            &["ticket", "branch", "fields"],
        ),
        "forge.ticket.edit" => object(
            json!({ "revision": text(json!({})), "fields": ticket_fields }),
            &["revision", "fields"],
        ),
        "forge.ticket.at" => object(json!({ "revision": text(json!({})) }), &["revision"]),
        "forge.ticket.withdrawal" => object(
            json!({ "revision": text(json!({})), "reason": text(json!({})) }),
            &["revision", "reason"],
        ),
        "forge.criterion.at" => object(
            json!({ "revision": text(json!({})), "group": text(json!({})), "item": text(json!({})) }),
            &["revision", "group", "item"],
        ),
        "forge.criterion.evidence" => object(
            json!({ "revision": text(json!({})), "group": text(json!({})), "item": text(json!({})),
                    "evidence": text(json!({})) }),
            &["revision", "group", "item", "evidence"],
        ),
        "forge.workflow.register" => object(
            json!({ "name": text(json!({})), "path": text(json!({})),
                    "file": text(json!({ "description": "the flow file, byte for byte, at most 256 KiB" })) }),
            &["name", "path", "file"],
        ),
        // `request.ci` while the forge is on: a run may name a registered workflow in place of a manifest digest.
        "forge.request.ci" => object(
            json!({ "repository": text(name_pattern.clone()), "commit_sha": text(json!({})), "operation": text(json!({})),
                    "workflow_digest": text(json!({ "pattern": "^sha256:[0-9a-f]{64}$",
                        "description": "the manifest digest flowd resolves; give this or workflow_version" })),
                    "workflow_version": text(json!({ "pattern": "^sha256:[0-9a-f]{64}$",
                        "description": "a registered workflow; give this or workflow_digest" })),
                    "force_full_run": { "type": "boolean",
                        "description": "run every check, whatever Sharp's trace would select. It changes a run only in a project with check selection on (ci.set_selection)" } }),
            &["repository", "commit_sha", "operation"],
        ),
        "forge.queue.land" => object(
            json!({ "candidate_oid": text(json!({ "pattern": "^[0-9a-f]{40}$" })), "request_id": text(json!({})) }),
            &["candidate_oid", "request_id"],
        ),
        "forge.queue.finish_landing" => object(
            json!({ "candidate_oid": text(json!({ "pattern": "^[0-9a-f]{40}$" })) }),
            &["candidate_oid"],
        ),
        "forge.queue.enter" => object(
            json!({ "ticket": text(json!({})), "head_oid": text(json!({ "pattern": "^[0-9a-f]{40,64}$" })) }),
            &["ticket", "head_oid"],
        ),
        "forge.queue.answer" => object(
            json!({ "term": text(json!({})), "resolution_blob": text(json!({ "pattern": "^[0-9a-f]{40,64}$" })) }),
            &["term", "resolution_blob"],
        ),
        "forge.queue.policy" => object(
            json!({ "policy": { "type": "string", "enum": ["serial"] },
                    "split_budget": { "type": ["integer", "null"], "minimum": 0 },
                    "lock_out_older_forgectl": { "type": "boolean" } }),
            &["policy"],
        ),
        "forge.ci.selection" => object(
            json!({ "prototype_select_checks": { "type": "boolean" } }),
            &["prototype_select_checks"],
        ),
        "forge.queue.landing_workflow" => object(
            json!({ "workflow_version": text(json!({ "pattern": "^sha256:[0-9a-f]{64}$" })) }),
            &["workflow_version"],
        ),
        "forge.cache.budget" => object(
            json!({ "bytes": { "type": "integer", "minimum": 1 } }),
            &["bytes"],
        ),
        // Owner decision 22. `pages.read` answers the whole vocabulary of `style` and `board`.
        "forge.pages.document" => object(
            json!({
                "format": { "type": "integer", "enum": [1] },
                "style": object(json!({
                    "scheme": { "type": "string", "enum": views::SCHEMES },
                    "accent": { "type": "string", "enum": views::ACCENTS },
                    "density": { "type": "string", "enum": views::DENSITIES },
                }), &[]),
                "board": { "type": "object", "description": "A Chord runtimeVersion 1 domain spec with no action, made of stack, heading, text, badge, key-value, list, timeline and data-table. pages.read answers its whole vocabulary." },
            }),
            &["format"],
        ),
        "forge.pages.publish" => object(
            json!({
                "digest": { "type": ["string", "null"], "description": "sha256: and 64 hex digits of a stored version, or null for the fixed pages alone" },
                "expect_live": { "type": ["string", "null"], "description": "the digest that is live now, as pages.read answers it, or null when none is" },
            }),
            &["digest", "expect_live"],
        ),
        "forge.pages.entry" => object(
            json!({
                "topic": text(json!({ "pattern": "^[a-z0-9-]{1,40}$" })),
                "title": text(json!({ "minLength": 1, "maxLength": views::MAX_ENTRY_TITLE })),
                "detail": text(json!({ "maxLength": views::MAX_ENTRY_DETAIL })),
                "state": { "type": "string", "enum": views::STATES },
            }),
            &["topic", "title"],
        ),
        _ => json!({}),
    }
}

/// The entities the catalog can describe, by name. An entity appears only when an operation the caller may use
/// reads or writes it.
fn entity_schema(name: &str) -> Value {
    let field = |n: &str, t: &str| json!({ "name": n, "type": t });
    match name {
        "Agent" => json!({
            "name": "Agent",
            "fields": [field("agent_id", "id"), field("pairing_address", "text"), field("public_key", "text"),
                field("claimed_at", "text"), field("tenant_id", "id"), field("recovery_ready", "boolean"),
                field("recovery_key_fingerprint", "text"), field("role", "text"), field("grants", "list")],
        }),
        "Project" => json!({
            "name": "Project",
            "fields": [field("project_id", "id"), field("tenant_id", "id"), field("name", "text"),
                field("created_at", "text"), field("repositories", "list"), field("services", "map")],
        }),
        "BillingPage" => json!({
            "name": "BillingPage",
            "fields": [field("currency", "text"), field("owed_minor", "integer"), field("balance_minor", "integer")],
        }),
        _ => {
            let fields: Vec<Value> = forge_entities()
                .find(|e| e.name == name)
                .map(|e| e.fields.iter().map(|f| field(f.name, "text")).collect())
                .unwrap_or_default();
            json!({ "name": name, "fields": fields })
        }
    }
}

// Plan: the platform-forge-* features with a route (docs/prototypes/forge-prototype-plan.md §4.10, §4.8 "Scaffold for
//       the end state")
// Intent: each forge read and command is a row of this catalog, so a generated surface can draw the forge pages.
// Approach: the rows are made from the library's one table, `forge::api::OPERATIONS`, which also makes the routes. A
//           read is a row for a member and one for a browser. A command is a row for a member only.
// Status: implemented, compile only, untested. The rows join only when `Policy::forge` is set, so the catalog and its
//         digest are unchanged while the forge is off. A row the forge refuses today is left out.
/// The forge's operations as catalog rows.
fn forge_operations() -> &'static [OpDef] {
    static ROWS: OnceLock<Vec<OpDef>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let mut rows = Vec::new();
        for o in api::OPERATIONS
            .iter()
            .filter(|o| o.standing == Standing::Served)
        {
            let path: Vec<String> = o
                .path
                .split('/')
                .map(|seg| match seg.strip_prefix(':') {
                    Some("id") => "{project_id}".to_string(),
                    Some(name) => format!("{{{name}}}"),
                    None => seg.to_string(),
                })
                .collect();
            // Built once for the life of the process, as `seed.rs` builds its statements.
            let path: &'static str = Box::leak(path.join("/").into_boxed_str());
            let entity = forge_entities()
                .find(|e| e.read_operation == o.id)
                .map(|e| e.name);
            let row = |audience, authority| OpDef {
                entity,
                authority,
                ..op(
                    o.id,
                    audience,
                    o.method,
                    path,
                    match o.effect {
                        api::Effect::Read => Effect::Read,
                        api::Effect::Command => Effect::Write,
                    },
                    o.summary,
                )
            };
            rows.push(OpDef {
                scope: o.scope,
                body: o.body,
                ..row(Audience::Member, "session, tenant")
            });
            if api::offered_to_browser(o) {
                rows.push(row(Audience::Browser, "project reader role on the project"));
            }
        }
        rows
    })
}

/// The entities the forge's pages read, with their fields.
fn forge_entities() -> impl Iterator<Item = &'static melt_ui::read_only_page::EntityModel> {
    // The entries an agent posts for a board are an entity too (owner decision 22). Its read is a `pages` row, so no
    // catalog names it while the `pages` block is off.
    pages::PAGES
        .into_iter()
        .flat_map(|p| p.entities)
        .chain([&melt_ui::read_only_page::BOARD_ENTRY])
}

/// Whether a forge row is listed now. A `pages` row needs the `pages` block of the forge's file: the catalog lists an
/// operation only when its route would reach its own work.
fn forge_row_listed(d: &OpDef) -> bool {
    crate::next::pages_on() || api::operation(d.id).is_none_or(|o| o.area != api::PAGES_AREA)
}

/// Whether `policy` lets its audience use `def`. Mirrors the gate each real route applies.
fn permitted(def: &OpDef, policy: &Policy) -> bool {
    if def.audience != policy.audience {
        return false;
    }
    if policy.audience == Audience::Member {
        // Every member route starts with a claimed agent's session.
        if !policy.scopes.contains(SCOPE_AGENT_SELF) {
            return false;
        }
        if def.scope.is_some_and(|s| !policy.scopes.contains(s)) {
            return false;
        }
    }
    if def.service.is_some_and(|s| !policy.service_usable(s)) {
        return false;
    }
    if def.dave && !policy.dave {
        return false;
    }
    true
}

/// The ids of every operation `policy` permits.
#[cfg(test)]
fn permitted_ids(policy: &Policy) -> BTreeSet<&'static str> {
    OPERATIONS
        .iter()
        .filter(|d| permitted(d, policy))
        .map(|d| d.id)
        .collect()
}

/// One operation as the catalog shows it. `forge` says whether the forge is on, which changes the body of `ci.submit`.
fn op_json(d: &OpDef, forge: bool) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(d.id));
    m.insert("method".into(), json!(d.method));
    m.insert("path".into(), json!(d.path));
    m.insert(
        "effect".into(),
        json!(if d.effect == Effect::Write {
            "write"
        } else {
            "read"
        }),
    );
    m.insert("summary".into(), json!(d.summary));
    m.insert("authority".into(), json!(d.authority));
    if let Some(s) = d.scope {
        m.insert("requires_scope".into(), json!(s));
    }
    if let Some(s) = d.service {
        m.insert("requires_service".into(), json!(s));
    }
    if let Some(e) = d.entity {
        m.insert("entity".into(), json!(e));
    }
    if let Some(b) = d.body {
        let b = if forge && b == "request.ci" {
            "forge.request.ci"
        } else {
            b
        };
        m.insert("request".into(), request_schema(b));
    }
    let forge_command = api::operation(d.id)
        .is_some_and(|o| o.standing == Standing::Served && o.effect == api::Effect::Command);
    if d.method == "POST"
        && (forge_command
            || matches!(
                d.id,
                "audits.submit" | "ci.submit" | "tasks.submit" | "deployments.submit"
            ))
    {
        m.insert("idempotency_key".into(), json!("required"));
    }
    Value::Object(m)
}

// Plan: forge prototype plan, owner decisions 16 and 17 (every reply names the next calls, and one guide holds them)
// Intent: a `next` list, the guide and this catalog describe a call with the same words, so they cannot disagree.
// Approach: `next.rs` and `guide.rs` name an operation by its id and take its method, path, body and summary from here.
// Status: implemented, compile only, untested.
/// The operation `id` as an agent calls it, in the catalog's own shape. `None` for an id no agent or owner row has, and
/// for a forge operation while the forge is off.
pub(crate) fn describe(id: &str, forge: bool) -> Option<Value> {
    let rows = OPERATIONS.iter().chain(
        forge_operations()
            .iter()
            .filter(|d| forge && forge_row_listed(d)),
    );
    let mut found: Option<&OpDef> = None;
    for d in rows.filter(|d| d.id == id) {
        match d.audience {
            Audience::Member => return Some(op_json(d, forge)),
            Audience::Owner => found = found.or(Some(d)),
            _ => {}
        }
    }
    found.map(|d| op_json(d, forge))
}

/// The member operation that `method` and `path` call, with the values its path names, such as `project_id`. Only the
/// operations of the table above are looked at: a forge reply says its own next steps in the worker.
pub(crate) fn member_operation(
    method: &str,
    path: &str,
) -> Option<(&'static str, Vec<(&'static str, String)>)> {
    let asked: Vec<&str> = path.split('/').collect();
    OPERATIONS
        .iter()
        .filter(|d| matches!(d.audience, Audience::Member) && d.method == method)
        .find_map(|d| {
            let shape: Vec<&'static str> = d.path.split('/').collect();
            if shape.len() != asked.len() {
                return None;
            }
            let mut named = Vec::new();
            for (want, got) in shape.iter().zip(&asked) {
                match want.strip_prefix('{').and_then(|w| w.strip_suffix('}')) {
                    Some(name) if !got.is_empty() => named.push((name, got.to_string())),
                    Some(_) => return None,
                    None if want == got => {}
                    None => return None,
                }
            }
            Some((d.id, named))
        })
}

// ---- The pinned Chord vocabulary ----

struct ChordPin {
    runtime_version: String,
    registry_version: String,
    schema_sha256: String,
    capabilities_sha256: String,
    components: Vec<String>,
    /// `(token, privileged)`, in registry order.
    capabilities: Vec<(String, bool)>,
}

/// The embedded contract, checked against its digest pin once. An error is kept and refuses every catalog.
fn chord() -> Result<&'static ChordPin, &'static str> {
    static PIN: OnceLock<Result<ChordPin, String>> = OnceLock::new();
    PIN.get_or_init(|| {
        let pin = melt_ui::verify_embedded_pin().map_err(|e| e.to_string())?;
        let schema: Value =
            serde_json::from_str(melt_ui::pin::EMBEDDED_SCHEMA_JSON).map_err(|e| e.to_string())?;
        let caps: Value = serde_json::from_str(melt_ui::pin::EMBEDDED_CAPABILITIES_JSON)
            .map_err(|e| e.to_string())?;
        let privileged = melt_ui::privileged_capabilities(&caps);
        let digest_of = |name: &str| pin.artifacts.get(name).cloned().unwrap_or_default();
        Ok(ChordPin {
            runtime_version: pin.runtime_version.clone(),
            registry_version: pin.registry_version.clone(),
            schema_sha256: digest_of("schema.json"),
            capabilities_sha256: digest_of("capabilities.json"),
            components: melt_ui::component_registry(&schema).into_iter().collect(),
            capabilities: melt_ui::capability_registry(&caps)
                .into_iter()
                .map(|t| {
                    let p = privileged.contains(&t);
                    (t, p)
                })
                .collect(),
        })
    })
    .as_ref()
    .map_err(|_| "chord_pin_unverified")
}

// ---- Deriving the catalog ----

/// Derive the catalog `policy` entitles its audience to. `Err` is a refusal code.
pub fn derive(policy: &Policy) -> Result<Value, &'static str> {
    let chord = chord()?;
    let forge = if policy.forge {
        forge_operations()
    } else {
        &[]
    };
    let ops: Vec<&OpDef> = OPERATIONS
        .iter()
        .chain(forge)
        .filter(|d| permitted(d, policy))
        // A forge row that needs a block this server's file does not have is left out (`forge_row_listed`).
        .filter(|d| api::operation(d.id).is_none() || forge_row_listed(d))
        .collect();

    let operations: Vec<Value> = ops.iter().map(|d| op_json(d, policy.forge)).collect();

    let entity_names: BTreeSet<&str> = ops.iter().filter_map(|d| d.entity).collect();
    let entities: Vec<Value> = entity_names.iter().map(|n| entity_schema(n)).collect();

    let mut catalog = Map::new();
    catalog.insert("catalog_version".into(), json!(CATALOG_VERSION));
    catalog.insert("tenant_id".into(), json!(policy.tenant));
    catalog.insert(
        "audience".into(),
        json!({ "kind": policy.audience.as_str(), "role": policy.audience.role() }),
    );
    catalog.insert(
        "chord".into(),
        json!({
            "runtime_version": chord.runtime_version,
            "registry_version": chord.registry_version,
            "schema_sha256": chord.schema_sha256,
            "capabilities_sha256": chord.capabilities_sha256,
            "components": chord.components,
            "surface_classes": SURFACE_CLASSES,
            "capabilities": chord.capabilities.iter().map(|(token, privileged)| json!({
                "token": token,
                "privileged": privileged,
                "offered": OFFERED_CAPABILITIES.contains(&token.as_str()),
            })).collect::<Vec<_>>(),
        }),
    );
    catalog.insert("entities".into(), json!(entities));
    catalog.insert("operations".into(), json!(operations));
    // The tenant's own project data, only for an audience that may read it.
    if ops.iter().any(|d| d.id == "projects.list") {
        catalog.insert(
            "projects".into(),
            json!(policy
                .projects
                .iter()
                .map(|p| json!({
                    "project_id": p.project_id,
                    "name": p.name,
                    "repositories": p.repositories,
                    "services": p.services,
                }))
                .collect::<Vec<_>>()),
        );
    }
    catalog.insert(
        "notice".into(),
        json!("This catalog describes what the caller may use. It grants nothing. Every route checks the caller again."),
    );
    // `serde_json::Map` keeps keys in order, so the bytes are stable.
    let digest = hex::encode(Sha256::digest(
        serde_json::to_vec(&Value::Object(catalog.clone())).map_err(|_| "digest_failed")?,
    ));
    catalog.insert("policy_digest".into(), json!(digest));
    Ok(Value::Object(catalog))
}

// ---- Fail-closed reference checks ----

/// `POST /v1/catalog/check`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRequest {
    pub catalog_version: String,
    pub policy_digest: String,
    pub chord: ChordRef,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub operations: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChordRef {
    pub runtime_version: String,
    pub registry_version: String,
}

/// Why a check failed: the HTTP status and a code.
#[derive(Debug, PartialEq, Eq)]
pub struct CheckFailure {
    pub status: u16,
    pub code: &'static str,
    pub detail: Option<String>,
}

fn fail(status: u16, code: &'static str, detail: Option<String>) -> CheckFailure {
    CheckFailure {
        status,
        code,
        detail,
    }
}

/// Whether every version and reference in `req` still holds against `catalog`, the catalog derived for the
/// same caller now. Version drift is 409. A reference the catalog does not hold is 422. The first problem wins.
pub fn check(catalog: &Value, req: &CheckRequest) -> Result<(), CheckFailure> {
    if catalog["catalog_version"].as_str() != Some(req.catalog_version.as_str()) {
        return Err(fail(409, "catalog_version_drift", None));
    }
    let chord = &catalog["chord"];
    if chord["runtime_version"].as_str() != Some(req.chord.runtime_version.as_str())
        || chord["registry_version"].as_str() != Some(req.chord.registry_version.as_str())
    {
        return Err(fail(409, "chord_version_drift", None));
    }
    if catalog["policy_digest"].as_str() != Some(req.policy_digest.as_str()) {
        return Err(fail(409, "policy_drift", None));
    }
    let registry = chord["capabilities"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for token in &req.capabilities {
        match registry.iter().find(|c| c["token"].as_str() == Some(token)) {
            None => return Err(fail(422, "unknown_capability", Some(token.clone()))),
            Some(c) if c["offered"].as_bool() != Some(true) => {
                return Err(fail(422, "capability_not_offered", Some(token.clone())))
            }
            Some(_) => {}
        }
    }
    let held: BTreeSet<&str> = catalog["operations"]
        .as_array()
        .map(|a| a.iter().filter_map(|o| o["id"].as_str()).collect())
        .unwrap_or_default();
    for id in &req.operations {
        if !held.contains(id.as_str()) {
            return Err(fail(422, "operation_not_in_catalog", Some(id.clone())));
        }
    }
    Ok(())
}

// ---- Edge handlers ----

/// Who is asking, from the credential alone.
pub(crate) enum Caller {
    Member {
        agent: String,
        scopes: Vec<String>,
    },
    Browser {
        address: String,
        scopes: Vec<String>,
    },
}

fn refuse(status: StatusCode, code: &str) -> Response {
    dave::refuse(status, code)
}

/// A refusal answer, boxed so a `Result` that carries one stays small.
pub(crate) type Denied = Box<Response>;

/// Identify the caller, or answer the refusal. A bearer that is present decides: it must be a claimed agent's
/// session, and a failure never falls back to the cookie.
pub(crate) async fn identify(api: &Api, req: &Request) -> Result<Caller, Denied> {
    if let Some(value) = req.header("authorization") {
        let denied = |status: StatusCode, code: &'static str| async move {
            crate::edge::record_refusal(api.audit.as_ref(), req, status, code).await;
            Err(Box::new(refuse(status, code)))
        };
        let Some(token) = value.strip_prefix("Bearer ").map(str::to_string) else {
            return denied(StatusCode::UNAUTHORIZED, "token_invalid_or_expired").await;
        };
        // The same Authenticator as the edge's bearer check, so a revoked agent session is refused here too.
        let auth = api.authenticator.clone();
        let claims =
            match tokio::task::spawn_blocking(move || auth.authenticate_claims(&token)).await {
                Ok(Ok(claims)) => claims,
                Ok(Err(melt_auth::authenticator::AuthError::StoreUnavailable(_))) | Err(_) => {
                    return denied(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "authentication_unavailable",
                    )
                    .await;
                }
                Ok(Err(_)) => {
                    return denied(StatusCode::UNAUTHORIZED, "token_invalid_or_expired").await;
                }
            };
        if !claims.scopes.iter().any(|s| s == SCOPE_AGENT_SELF) || uuid_shape(&claims.sub).is_none()
        {
            return denied(StatusCode::FORBIDDEN, "claimed_agent_required").await;
        }
        return Ok(Caller::Member {
            agent: claims.sub.clone(),
            scopes: claims.scopes.clone(),
        });
    }
    match crate::edge::browser_of(api, req).await {
        Some((address, scopes)) if !scopes.is_empty() => Ok(Caller::Browser { address, scopes }),
        _ => {
            crate::edge::record_refusal(
                api.audit.as_ref(),
                req,
                StatusCode::UNAUTHORIZED,
                "catalog_credential_missing",
            )
            .await;
            Err(Box::new(refuse(StatusCode::UNAUTHORIZED, "unauthorized")))
        }
    }
}

/// One call to a catalog operation on the worker. `Ok` is a 200 catalog. `Err` is the worker's refusal.
async fn fetch(
    api: &Api,
    op: &str,
    body: &Value,
    trace: &melt_quic::TraceContext,
) -> Result<Value, Denied> {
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
    match answer {
        Some((200, doc)) => Ok(doc),
        Some((status, doc)) => Err(Box::new(dave::respond(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            &doc,
        ))),
        None => Err(Box::new(refuse(
            StatusCode::BAD_GATEWAY,
            "worker_unavailable",
        ))),
    }
}

async fn catalog_for(api: &Api, caller: &Caller, req: &Request) -> Result<Value, Denied> {
    let trace = dave::trace_of(req);
    match caller {
        Caller::Member { agent, scopes } => {
            fetch(
                api,
                "catalog.member",
                &json!({ "agent": agent, "scopes": scopes }),
                &trace,
            )
            .await
        }
        Caller::Browser { address, scopes } => {
            fetch(
                api,
                "catalog.browser",
                &json!({ "address": address, "scopes": scopes }),
                &trace,
            )
            .await
        }
    }
}

/// `GET /v1/catalog`.
pub async fn get(api: Arc<Api>, req: Request) -> Response {
    let caller = match identify(&api, &req).await {
        Ok(c) => c,
        Err(denied) => return *denied,
    };
    match catalog_for(&api, &caller, &req).await {
        Ok(doc) => dave::respond(StatusCode::OK, &doc),
        Err(denied) => *denied,
    }
}

/// `POST /v1/catalog` with the owner's proof. Any bearer on the request counts for nothing.
pub async fn owner(api: Arc<Api>, req: Request) -> Response {
    let trace = dave::trace_of(&req);
    let Some(doc) = dave::body_json(req, MAX_BODY).await else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let proof: OwnerProof = match serde_json::from_value(doc) {
        Ok(p) => p,
        Err(_) => {
            return refuse(
                StatusCode::BAD_REQUEST,
                "challenge_id_public_key_and_signature_required",
            )
        }
    };
    let ask = json!({
        "challenge_id": proof.challenge_id,
        "public_key": proof.public_key,
        "signature": proof.signature,
    });
    match fetch(&api, "catalog.owner", &ask, &trace).await {
        Ok(doc) => dave::respond(StatusCode::OK, &doc),
        Err(denied) => *denied,
    }
}

/// `{"challenge_id", "public_key", "signature"}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerProof {
    challenge_id: String,
    public_key: String,
    signature: String,
}

/// `POST /v1/catalog/check`.
pub async fn check_route(api: Arc<Api>, req: Request) -> Response {
    let caller = match identify(&api, &req).await {
        Ok(c) => c,
        Err(denied) => return *denied,
    };
    let catalog = match catalog_for(&api, &caller, &req).await {
        Ok(doc) => doc,
        Err(denied) => return *denied,
    };
    let Some(doc) = dave::body_json(req, MAX_BODY).await else {
        return refuse(StatusCode::BAD_REQUEST, "body_must_be_json");
    };
    let parsed: CheckRequest = match serde_json::from_value(doc) {
        Ok(p) => p,
        Err(_) => return refuse(StatusCode::BAD_REQUEST, "invalid_body"),
    };
    match check(&catalog, &parsed) {
        Ok(()) => dave::respond(
            StatusCode::OK,
            &json!({ "ok": true, "policy_digest": catalog["policy_digest"] }),
        ),
        Err(f) => {
            let mut body = json!({ "error": f.code });
            if let Some(d) = f.detail {
                body["detail"] = Value::from(d);
            }
            dave::respond(
                StatusCode::from_u16(f.status).unwrap_or(StatusCode::UNPROCESSABLE_ENTITY),
                &body,
            )
        }
    }
}

// ---- The worker ----

pub async fn worker_op(config: &Config, mut call: Call) {
    let Ok(body) = call.read_body(MAX_BODY).await else {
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
    let result = match op {
        "catalog.member" => member_op(config, input).await,
        "catalog.browser" => browser_op(config, input).await,
        "catalog.owner" => owner_op(config, input).await,
        _ => Err(dave::fail(404, "unknown_operation")),
    };
    result.unwrap_or_else(|e| e)
}

fn derived(policy: &Policy) -> Result<Answer, Answer> {
    derive(policy)
        .map(|doc| (200, doc))
        .map_err(|code| dave::fail(500, code))
}

/// The tenant's projects, repositories and service switches.
pub(crate) fn tenant_projects(
    c: &mut melt_pg::Connection,
    tenant: &str,
) -> Result<Vec<ProjectView>, Answer> {
    let mut projects: Vec<ProjectView> = c
        .query(
            "select project_id::text, name from projects where tenant_id = $1::uuid order by created_at, name",
            &[Some(tenant)],
        )
        .map_err(dave::pg)?
        .rows
        .into_iter()
        .filter_map(|r| {
            Some(ProjectView {
                project_id: r[0].clone()?,
                name: r[1].clone()?,
                repositories: Vec::new(),
                services: ["audit", "ci", "task", "app"]
                    .iter()
                    .map(|s| (s.to_string(), false))
                    .collect(),
            })
        })
        .collect();
    let repos = c
        .query(
            "select project_id::text, name from repos
             where tenant_id = $1::uuid and project_id is not null order by name",
            &[Some(tenant)],
        )
        .map_err(dave::pg)?;
    for r in repos.rows {
        if let (Some(pid), Some(name)) = (r[0].as_deref(), r[1].clone()) {
            if let Some(p) = projects.iter_mut().find(|p| p.project_id == pid) {
                p.repositories.push(name);
            }
        }
    }
    let services = c
        .query(
            "select ps.project_id::text, ps.service, ps.enabled from project_services ps
             join projects p on p.project_id = ps.project_id where p.tenant_id = $1::uuid",
            &[Some(tenant)],
        )
        .map_err(dave::pg)?;
    for s in services.rows {
        if let (Some(pid), Some(service), Some(enabled)) =
            (s[0].as_deref(), s[1].as_deref(), s[2].as_deref())
        {
            let norm = if service == "deployment" {
                "app"
            } else {
                service
            };
            if let Some(p) = projects.iter_mut().find(|p| p.project_id == pid) {
                // A legacy `deployment` row and an `app` row both speak for `app`: enabled if either is.
                let held = p.services.get(norm).copied().unwrap_or(false);
                p.services.insert(norm.to_string(), held || enabled == "t");
            }
        }
    }
    Ok(projects)
}

async fn member_op(config: &Config, input: Value) -> Result<Answer, Answer> {
    let Some(ledger) = config.billing.clone() else {
        return Err(dave::fail(503, "catalog_unavailable"));
    };
    let dave_on = config.dave.is_some();
    let forge_on = config.forge.is_some();
    let pool = ledger.pool.clone();
    dave::blocking(move || {
        let agent = input["agent"].as_str().unwrap_or("");
        if uuid_shape(agent).is_none() {
            return Err(dave::fail(400, "bad_request"));
        }
        let scopes: BTreeSet<String> = input["scopes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        // The tenant is looked up now, never taken from the request.
        let tenant = dave::tenant(&mut c, agent)?;
        let projects = tenant_projects(&mut c, &tenant)?;
        derived(&Policy {
            audience: Audience::Member,
            tenant,
            scopes,
            dave: dave_on,
            forge: forge_on,
            projects,
        })
    })
    .await
}

/// The tenant a paired browser holds the billing role in. The role is checked against the database on every
/// request, as the billing page does: the address must still be the current, unrevoked pairing address of an
/// agent, and the session must name that tenant.
pub(crate) fn browser_tenant(
    c: &mut melt_pg::Connection,
    address: &str,
    scopes: &[String],
) -> Result<String, Answer> {
    if !pairing::is_address(address) {
        return Err(dave::fail(400, "bad_request"));
    }
    let held = c
        .query(
            "select a.tenant_id::text from agents a join pairings p on p.address = a.pairing_address
             where a.pairing_address = $1 and p.revoked_at is null and a.tenant_id is not null",
            &[Some(address)],
        )
        .map_err(dave::pg)?;
    let Some(tenant) = held.rows.first().and_then(|r| r[0].clone()) else {
        return Err(dave::fail(403, "no_role"));
    };
    if !scopes.contains(&format!("billing:{tenant}")) {
        return Err(dave::fail(403, "no_role"));
    }
    Ok(tenant)
}

async fn browser_op(config: &Config, input: Value) -> Result<Answer, Answer> {
    let Some(ledger) = config.billing.clone() else {
        return Err(dave::fail(503, "catalog_unavailable"));
    };
    let pool = ledger.pool.clone();
    let forge = config.forge.clone();
    dave::blocking(move || {
        let address = input["address"].as_str().unwrap_or("");
        let scopes: Vec<String> = input["scopes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let mut c = pool.get(Duration::from_secs(5)).map_err(dave::pg)?;
        let tenant = browser_tenant(&mut c, address, &scopes)?;
        let reads_forge = match &forge {
            Some(f) => crate::forge_worker::catalog_shows_reads(&mut c, f, &tenant, address)?,
            None => false,
        };
        derived(&Policy {
            audience: Audience::Browser,
            tenant,
            scopes: BTreeSet::new(),
            dave: false,
            forge: reads_forge,
            projects: Vec::new(),
        })
    })
    .await
}

/// A verified owner: the tenant whose active recovery key signed, and that key's fingerprint.
pub(crate) struct Owner {
    pub tenant: String,
    pub fingerprint: String,
}

/// Verify the owner's proof of possession: `{"challenge_id", "public_key", "signature"}` answering a `prove`
/// challenge for the tenant's active recovery key. The challenge is single use. A refusal writes a `denied` audit
/// row under `denied_action` when the proof named a tenant. Only a `prove` challenge counts: a rotate or enroll
/// challenge is spent by its own route and never here, and a provision or revoke challenge left from before those
/// were removed is refused like any other.
pub(crate) fn prove_owner(
    reg: &crate::registry::Registry,
    challenges: &melt_auth::challenge::ChallengeStore,
    audit: Option<&Arc<melt_data::audit::AuditLog>>,
    denied_action: &str,
    input: &Value,
) -> Result<Owner, Answer> {
    let text = |k: &str| input[k].as_str().unwrap_or("").to_string();
    let (id, key, sig) = (text("challenge_id"), text("public_key"), text("signature"));
    let denied = |tenant: &str, fingerprint: &str| {
        if let Some(log) = audit {
            let entry = AuditEntry {
                action: denied_action.into(),
                actor_id: fingerprint.to_string(),
                actor_kind: ActorKind::User,
                resource_type: "tenant".into(),
                resource_id: tenant.to_string(),
                result: AuditResult::Denied,
                justification: None,
                on_behalf_of: None,
            };
            let _ = log.record(&entry);
        }
    };
    let (Some(raw), Ok(signature)) = (
        pairing::parse_public_key(&key),
        URL_SAFE_NO_PAD.decode(sig.trim()),
    ) else {
        return Err(dave::fail(400, "invalid_proof"));
    };
    let fingerprint = pairing::address_of(&raw);
    if uuid_shape(&id).is_none() {
        return Err(dave::fail(401, "proof_of_possession_failed"));
    }
    let Some(target) = reg.recovery_key_challenge_target(&id).map_err(dave::pg)? else {
        return Err(dave::fail(401, "proof_of_possession_failed"));
    };
    if target.public_key != key || target.action != "prove" {
        denied(&target.tenant_id, &fingerprint);
        return Err(dave::fail(401, "proof_of_possession_failed"));
    }
    if let Err(e) = challenges.verify(&id, &raw, SIGN_DOMAIN, &signature) {
        denied(&target.tenant_id, &fingerprint);
        return Err(match e {
            ChallengeError::Expired => dave::fail(410, "expired"),
            ChallengeError::Replayed => dave::fail(409, "challenge_already_used"),
            ChallengeError::StoreUnavailable(_) | ChallengeError::Unavailable => {
                dave::fail(500, "store_unavailable")
            }
            _ => dave::fail(401, "proof_of_possession_failed"),
        });
    }
    // The key must be the tenant's active recovery key now, so a superseded key proves nothing.
    if !reg
        .verify_active_recovery_key(&target.tenant_id, &target.public_key)
        .map_err(dave::pg)?
    {
        denied(&target.tenant_id, &fingerprint);
        return Err(dave::fail(401, "recovery_key_superseded"));
    }
    Ok(Owner {
        tenant: target.tenant_id,
        fingerprint,
    })
}

async fn owner_op(config: &Config, input: Value) -> Result<Answer, Answer> {
    let (Some(reg), Some(challenges)) = (config.registry.clone(), config.challenges.clone()) else {
        return Err(dave::fail(503, "catalog_unavailable"));
    };
    let audit = config.audit.clone();
    dave::blocking(move || {
        let owner = prove_owner(&reg, &challenges, audit.as_ref(), "catalog.read", &input)?;
        if let Some(log) = audit.as_ref() {
            let entry = AuditEntry {
                action: "catalog.read".into(),
                actor_id: owner.fingerprint.clone(),
                actor_kind: ActorKind::User,
                resource_type: "tenant".into(),
                resource_id: owner.tenant.clone(),
                result: AuditResult::Allowed,
                justification: None,
                on_behalf_of: None,
            };
            let detail = json!({ "audience": "owner", "key_fingerprint": owner.fingerprint });
            let _ = log.record_with_detail(&entry, Some(&detail));
        }
        derived(&Policy {
            audience: Audience::Owner,
            tenant: owner.tenant,
            scopes: BTreeSet::new(),
            dave: false,
            forge: false,
            projects: Vec::new(),
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, repos: &[&str], on: &[&str]) -> ProjectView {
        ProjectView {
            project_id: format!("00000000-0000-4000-8000-00000000000{}", name.len()),
            name: name.into(),
            repositories: repos.iter().map(|s| s.to_string()).collect(),
            services: ["audit", "ci", "task", "app"]
                .iter()
                .map(|s| (s.to_string(), on.contains(s)))
                .collect(),
        }
    }

    fn member(scopes: &[&str], projects: Vec<ProjectView>, dave: bool) -> Policy {
        Policy {
            audience: Audience::Member,
            tenant: "11111111-1111-4111-8111-111111111111".into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            dave,
            forge: false,
            projects,
        }
    }

    const SESSION: [&str; 4] = ["agent:self", "repo:create", "git:read", "git:write"];

    fn ids(policy: &Policy) -> BTreeSet<&'static str> {
        permitted_ids(policy)
    }

    #[test]
    fn operation_ids_are_unique_per_audience() {
        let mut seen = BTreeSet::new();
        for d in OPERATIONS {
            assert!(
                seen.insert((d.audience.as_str(), d.id)),
                "duplicate {} for {}",
                d.id,
                d.audience.as_str()
            );
        }
    }

    #[test]
    fn a_service_is_offered_only_when_enabled_on_an_attached_repository() {
        let none = ids(&member(&SESSION, vec![project("a", &["r"], &[])], false));
        assert!(!none.contains("ci.submit") && !none.contains("audits.submit"));
        let enabled_no_repo = ids(&member(&SESSION, vec![project("a", &[], &["ci"])], false));
        assert!(!enabled_no_repo.contains("ci.submit"));
        let ci = ids(&member(
            &SESSION,
            vec![project("a", &["r"], &["ci"])],
            false,
        ));
        assert!(ci.contains("ci.submit"));
        assert!(!ci.contains("audits.submit") && !ci.contains("tasks.submit"));
        assert!(!ci.contains("deployments.submit"));
    }

    #[test]
    fn a_missing_scope_removes_exactly_its_operations() {
        let narrow = ids(&member(&["agent:self"], vec![], false));
        assert!(narrow.contains("identity.me") && narrow.contains("projects.list"));
        assert!(!narrow.contains("repos.create"));
        assert!(!narrow.contains("refs.list_protected") && !narrow.contains("refs.protect"));
        let none = ids(&member(&[], vec![], false));
        assert!(none.is_empty(), "no agent:self, no operation: {none:?}");
    }

    #[test]
    fn dave_is_offered_only_with_a_model_provider() {
        assert!(!ids(&member(&SESSION, vec![], false)).contains("conversations.open"));
        assert!(ids(&member(&SESSION, vec![], true)).contains("conversations.open"));
    }

    #[test]
    fn each_audience_sees_only_its_own_operations() {
        let member = ids(&member(&SESSION, vec![], true));
        let browser = ids(&Policy {
            audience: Audience::Browser,
            tenant: "t".into(),
            scopes: BTreeSet::new(),
            dave: true,
            forge: false,
            projects: vec![],
        });
        let owner = ids(&Policy {
            audience: Audience::Owner,
            tenant: "t".into(),
            scopes: BTreeSet::new(),
            dave: true,
            forge: false,
            projects: vec![],
        });
        assert!(browser.contains("billing.checkout") && !member.contains("billing.checkout"));
        assert!(owner.contains("agents.enroll") && !member.contains("agents.enroll"));
        assert!(!browser.contains("projects.list") && !owner.contains("projects.list"));
        assert!(!browser.contains("ci.submit") && !owner.contains("ci.submit"));
    }

    #[test]
    fn the_catalog_pins_chord_and_offers_only_what_platform_authorizes() {
        let doc = derive(&member(&SESSION, vec![], false)).unwrap();
        assert_eq!(doc["chord"]["runtime_version"], "1");
        assert!(doc["chord"]["components"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "data-table"));
        let caps = doc["chord"]["capabilities"].as_array().unwrap();
        let offered: Vec<_> = caps
            .iter()
            .filter(|c| c["offered"] == true)
            .map(|c| c["token"].as_str().unwrap())
            .collect();
        assert_eq!(offered, ["view.navigate"]);
        assert!(caps
            .iter()
            .any(|c| c["token"] == "entity.save" && c["offered"] == false));
    }

    #[test]
    fn the_digest_follows_the_policy() {
        let a = derive(&member(&SESSION, vec![project("a", &["r"], &[])], false)).unwrap();
        let again = derive(&member(&SESSION, vec![project("a", &["r"], &[])], false)).unwrap();
        let b = derive(&member(
            &SESSION,
            vec![project("a", &["r"], &["ci"])],
            false,
        ))
        .unwrap();
        assert_eq!(a["policy_digest"], again["policy_digest"]);
        assert_ne!(a["policy_digest"], b["policy_digest"]);
    }

    fn request(doc: &Value, extra: Value) -> CheckRequest {
        let mut body = json!({
            "catalog_version": doc["catalog_version"],
            "policy_digest": doc["policy_digest"],
            "chord": { "runtime_version": "1", "registry_version": "1" },
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn a_check_fails_closed_on_drift_and_on_unknown_references() {
        let doc = derive(&member(&SESSION, vec![], false)).unwrap();
        assert_eq!(
            check(
                &doc,
                &request(
                    &doc,
                    json!({ "capabilities": ["view.navigate"], "operations": ["identity.me"] })
                )
            ),
            Ok(())
        );
        let code = |extra: Value| check(&doc, &request(&doc, extra)).unwrap_err();
        assert_eq!(
            code(json!({ "capabilities": ["shell.exec"] })).code,
            "unknown_capability"
        );
        assert_eq!(
            code(json!({ "capabilities": ["entity.save"] })).code,
            "capability_not_offered"
        );
        assert_eq!(
            code(json!({ "operations": ["ci.submit"] })).code,
            "operation_not_in_catalog"
        );
        assert_eq!(code(json!({ "operations": ["browser.eval"] })).status, 422);

        let mut stale = request(&doc, json!({}));
        stale.policy_digest = "0".repeat(64);
        assert_eq!(check(&doc, &stale).unwrap_err().code, "policy_drift");
        let mut stale = request(&doc, json!({}));
        stale.chord.runtime_version = "2".into();
        assert_eq!(check(&doc, &stale).unwrap_err().code, "chord_version_drift");
        let mut stale = request(&doc, json!({}));
        stale.catalog_version = "0".into();
        assert_eq!(check(&doc, &stale).unwrap_err().status, 409);
    }

    #[test]
    fn a_check_body_with_an_unknown_field_is_refused() {
        let body = json!({
            "catalog_version": "1", "policy_digest": "x",
            "chord": { "runtime_version": "1", "registry_version": "1" },
            "grant": ["entity.save"],
        });
        assert!(serde_json::from_value::<CheckRequest>(body).is_err());
    }
}
