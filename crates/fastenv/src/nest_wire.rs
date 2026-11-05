// nest_wire.rs — the nesting frames of fastenv's version 1 wire protocol (feature
// `fastenv-wire-nesting-frames`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The nesting frames of the version 1 wire"
//   - docs/technical/fastenv-nesting.md ("Mandatory contract: authority can only narrow")
//   - ctl/docs/technical/ci-sandbox-backends.md, "The nested wire adapter" (the client)
//
// Intent: give a client of the authenticated version 1 channel the seven frames ctl's `NestHost`
//         adapter speaks: `nest_prepare`, `nest_activate`, `nest_cancel`, `nest_stop`, `nest_narrow`
//         (mutations) and `nest_inventory`, `nest_ready` (queries). They drive a `NestRuntime`, which
//         already places a child inside an exact parent, rebuilds its authority from the parent's
//         pinned policy and observes cancellation through the kernel's recursive view.
// Approach: the frames carry names, never authority.
//   - A scope belongs to the principal that registered it (a root) or prepared it (a child). A frame
//     naming a scope or a parent of another principal is answered `wrong-parent` or "no such scope",
//     the same as one that does not exist.
//   - `nest_prepare` takes the controller's approval as a claim. The server checks the claim's parent
//     incarnation and policy version against the policy the runtime holds, then runs layer 1 itself
//     from the request in it, and the parent's own spawner runs layer 2 against what it pinned. The
//     approval's say-so is never used.
//   - A child gets a spawner only when its approved request asks for further depth. No default
//     delegation.
//   - A server with no `NestService` lists none of the nesting operations. A server that cannot narrow
//     in place does not list `nest_narrow`. An operation that is not listed is refused by name before
//     any effect.
//   - Replies are kept in memory by request id, so a retry of a request whose reply was lost gets the
//     same answer. This record is not durable: after a daemon restart the runtime adopts nothing
//     (`NestRuntime::recover`), so there is nothing a replayed request could still refer to.
// Status: advisory. The frames run against the in-process server at fixture tier and, where the
//         installed launcher lists `nest-scope`, with real children on the grant host. See
//         `tests/wire_nesting.rs` and the service-seam section for what ran and what did not.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::backend::{IncarnationId, Refusal, Scope};
use crate::containment::SubtreeState;
use crate::ns::nest::authority::{Access, Approval, Policy};
use crate::ns::nest::runtime::{
    intent_for, ChildLaunch, LaunchRefusal, NarrowError, NestRuntime, PreparedChild,
};
use crate::ns::nest::tree::{Outcome, State};

/// The nesting mutations, in the order of the frames.
pub const NEST_MUTATIONS: [&str; 5] = [
    "nest_prepare",
    "nest_activate",
    "nest_cancel",
    "nest_stop",
    "nest_narrow",
];
/// The nesting queries.
pub const NEST_QUERIES: [&str; 2] = ["nest_inventory", "nest_ready"];
/// Every nesting operation name. A capability report lists the subset a server serves.
pub const NEST_OPERATIONS: [&str; 7] = [
    "nest_prepare",
    "nest_activate",
    "nest_cancel",
    "nest_stop",
    "nest_narrow",
    "nest_inventory",
    "nest_ready",
];

pub fn is_nest_mutation(op: &str) -> bool {
    NEST_MUTATIONS.contains(&op)
}

pub fn is_nest_query(q: &str) -> bool {
    NEST_QUERIES.contains(&q)
}

/// Switches that turn one protection off so a test can show it is load-bearing. Honoured only when
/// debug assertions are on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NestDefeat {
    #[default]
    None,
    /// Trust the controller's approval: no binding check of its parent incarnation and policy
    /// version, and the runtime's layer 1 approves whatever the request says.
    NoParentPolicyCheck,
    /// Every child may create children down to the parent's own maximum depth, whatever its request
    /// asked for.
    DelegateByDefault,
}

/// Why a nesting frame was not served.
#[derive(Debug)]
pub enum NestFail {
    /// A refusal by field, as every other version 1 refusal.
    Refused(Refusal),
    /// The operation was understood and failed.
    Failed(String),
}

fn refuse(field: &str, reason: &str) -> NestFail {
    NestFail::Refused(Refusal::new(field, reason, None))
}

struct Registered {
    /// The id the runtime knows the scope by: a service id on the wire.
    rid: String,
    owner: String,
    parent: Option<String>,
    activated: bool,
}

struct Recorded {
    principal: String,
    session: String,
    digest: String,
    reply: Value,
}

#[derive(Default)]
struct Book {
    scopes: BTreeMap<String, Registered>,
    prepared: BTreeMap<String, PreparedChild>,
    replies: BTreeMap<String, Recorded>,
    used_rids: BTreeSet<String>,
}

pub struct NestService {
    rt: Arc<NestRuntime>,
    epoch: NonZeroU64,
    narrow: bool,
    book: Mutex<Book>,
    defeat: NestDefeat,
}

fn trust_request(
    parent: &Policy,
    child_incarnation: String,
    request: crate::ns::nest::authority::ChildRequest,
) -> Result<Approval, crate::ns::nest::NestRefusal> {
    Ok(Approval::injected(parent, child_incarnation, request))
}

impl NestService {
    /// Serve the nesting frames over `rt`. `epoch` is the controller epoch the runtime was opened
    /// with. `narrow` is whether the scopes' spawners can narrow in place (launcher feature
    /// `nest-narrow`): only then is `nest_narrow` listed.
    pub fn new(rt: Arc<NestRuntime>, epoch: NonZeroU64, narrow: bool) -> NestService {
        NestService {
            rt,
            epoch,
            narrow,
            book: Mutex::new(Book::default()),
            defeat: NestDefeat::None,
        }
    }

    pub fn with_defeat(mut self, defeat: NestDefeat) -> NestService {
        self.defeat = if cfg!(debug_assertions) {
            defeat
        } else {
            NestDefeat::None
        };
        self
    }

    pub fn runtime(&self) -> &Arc<NestRuntime> {
        &self.rt
    }

    /// The nesting operations this service serves: what a capability report lists.
    pub fn operations(&self) -> Vec<String> {
        NEST_OPERATIONS
            .iter()
            .filter(|o| self.narrow || **o != "nest_narrow")
            .map(|o| o.to_string())
            .collect()
    }

    fn serves(&self, op: &str) -> bool {
        self.operations().iter().any(|o| o == op)
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Name a root scope the runtime already holds live (`NestRuntime::launch_root` or `adopt_root`)
    /// so the principal can order children beneath it. `raw` is the id a client uses on the wire.
    pub fn register_root(&self, raw: &str, rid: &str, owner: &str) {
        let mut b = self.book();
        b.used_rids.insert(rid.to_owned());
        b.scopes.insert(
            raw.to_owned(),
            Registered {
                rid: rid.to_owned(),
                owner: owner.to_owned(),
                parent: None,
                activated: true,
            },
        );
    }

    fn refusal_for_unlisted(op: &str, provider: &str) -> NestFail {
        NestFail::Refused(Refusal::new(
            "op",
            &format!("{provider} does not implement {op}"),
            Some(&format!("op:{op}")),
        ))
    }

    /// Serve one nesting mutation. `digest` is the body digest the caller can check the answer
    /// against. The result is the operation view the adapter reads.
    #[allow(clippy::too_many_arguments)]
    pub fn mutate(
        &self,
        provider: &str,
        principal: &str,
        session: &str,
        request: &str,
        scope: &Scope,
        digest: &str,
        body: &Value,
    ) -> Result<Value, NestFail> {
        let op = body.get("op").and_then(Value::as_str).unwrap_or("");
        if !self.serves(op) {
            return Err(Self::refusal_for_unlisted(op, provider));
        }
        let mut book = self.book();
        if let Some(prev) = book.replies.get(request) {
            if prev.principal != principal || prev.session != session {
                return Err(refuse(
                    "request",
                    "the request id belongs to another session",
                ));
            }
            if prev.digest != digest {
                return Err(refuse(
                    "request",
                    "the request id was used with another body",
                ));
            }
            return Ok(prev.reply.clone());
        }
        let result = match op {
            "nest_prepare" => self.prepare(&mut book, principal, scope, body)?,
            "nest_activate" => self.activate(&mut book, principal, body)?,
            "nest_cancel" => self.cancel(&mut book, principal, body)?,
            "nest_stop" => self.stop(&mut book, principal, body)?,
            "nest_narrow" => self.narrow_frame(&mut book, principal, body)?,
            other => return Err(Self::refusal_for_unlisted(other, provider)),
        };
        let reply = json!({
            "request": request, "digest": digest, "state": "succeeded", "result": result,
        });
        book.replies.insert(
            request.to_owned(),
            Recorded {
                principal: principal.to_owned(),
                session: session.to_owned(),
                digest: digest.to_owned(),
                reply: reply.clone(),
            },
        );
        Ok(reply)
    }

    fn scope_name(body: &Value) -> Result<String, NestFail> {
        body.get("scope")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| refuse("scope", "the frame names no scope"))
    }

    /// The registered scope of this principal, else the same answer as for one that does not exist.
    fn owned<'a>(book: &'a Book, principal: &str, raw: &str) -> Result<&'a Registered, NestFail> {
        book.scopes
            .get(raw)
            .filter(|r| r.owner == principal)
            .ok_or_else(|| refuse("scope", "no such scope"))
    }

    fn prepare(
        &self,
        book: &mut Book,
        principal: &str,
        wire_scope: &Scope,
        body: &Value,
    ) -> Result<Value, NestFail> {
        let raw = Self::scope_name(body)?;
        let parent_raw = body
            .get("parent")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("parent", "the frame names no parent"))?;
        let parent = book
            .scopes
            .get(parent_raw)
            .filter(|r| r.owner == principal && r.activated)
            .ok_or_else(|| {
                refuse(
                    "wrong-parent",
                    "the parent is not a live scope of this caller",
                )
            })?;
        let parent_rid = parent.rid.clone();
        let rid = wire_scope.service_id.as_str().to_owned();
        if book.scopes.contains_key(&raw) || book.used_rids.contains(&rid) {
            return Err(refuse(
                "duplicate-scope",
                "a scope is prepared once; its id is never reused",
            ));
        }
        let approval: Approval =
            serde_json::from_value(body.get("approval").cloned().unwrap_or(Value::Null))
                .map_err(|e| refuse("approval", &format!("the approval does not parse: {e}")))?;
        let command: Vec<String> = body
            .get("command")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if command.is_empty() {
            return Err(refuse("command", "no command"));
        }
        let cwd = body.get("cwd").and_then(Value::as_str).unwrap_or("/");
        let pinned = self
            .rt
            .policy_of(&parent_rid)
            .ok_or_else(|| refuse("wrong-parent", "the parent is not live"))?;
        // The binding of the claim to the parent the runtime holds. The runtime checks the rest.
        let trusting = self.defeat == NestDefeat::NoParentPolicyCheck;
        if !trusting {
            if approval.parent_incarnation != pinned.incarnation {
                return Err(refuse(
                    "wrong-parent",
                    "the approval was made for another parent",
                ));
            }
            if approval.policy_version != pinned.version {
                return Err(refuse(
                    "stale-policy",
                    &format!("pinned={}", pinned.version),
                ));
            }
        }
        let verified = self.rt.verify_parent(&parent_rid).map_err(launch_refusal)?;
        let inc = IncarnationId::parse(&pinned.incarnation).map_err(|_| {
            refuse(
                "wrong-parent",
                "the parent's incarnation is not an incarnation id",
            )
        })?;
        let intent = intent_for(inc, self.epoch, pinned.max_depth);
        // `mut` is used only by the debug-build defeat hook below; a release build would warn.
        #[cfg_attr(not(debug_assertions), allow(unused_mut))]
        let mut request = approval.request.clone();
        #[cfg(debug_assertions)]
        if self.defeat == NestDefeat::DelegateByDefault {
            request.nest_depth = request
                .nest_depth
                .max(pinned.max_depth.saturating_sub(pinned.depth + 1));
        }
        // No default further delegation: a spawner exists only for a child asked to delegate.
        let own_spawner = request.nest_depth > 0;
        let launch = ChildLaunch {
            id: rid.clone(),
            incarnation: approval.child_incarnation.clone(),
            request,
            command,
            cwd: cwd.into(),
            own_spawner,
        };
        let prepared = if trusting {
            self.rt
                .prepare_child_with(&verified, &intent, launch, trust_request)
        } else {
            self.rt.prepare_child(&verified, &intent, launch)
        }
        .map_err(launch_refusal)?;
        book.used_rids.insert(rid.clone());
        book.prepared.insert(raw.clone(), prepared);
        book.scopes.insert(
            raw.clone(),
            Registered {
                rid,
                owner: principal.to_owned(),
                parent: Some(parent_raw.to_owned()),
                activated: false,
            },
        );
        Ok(json!({"scope": raw, "held": true}))
    }

    fn activate(&self, book: &mut Book, principal: &str, body: &Value) -> Result<Value, NestFail> {
        let raw = Self::scope_name(body)?;
        Self::owned(book, principal, &raw)?;
        let prepared = book
            .prepared
            .remove(&raw)
            .ok_or_else(|| refuse("scope", "the scope is not prepared"))?;
        match self.rt.activate_child(prepared) {
            Ok(_) => {
                if let Some(r) = book.scopes.get_mut(&raw) {
                    r.activated = true;
                }
                Ok(json!({"scope": raw}))
            }
            Err(e) => {
                // The claim is spent: the runtime cancelled the reservation. The scope is gone.
                book.scopes.remove(&raw);
                Err(launch_refusal(e))
            }
        }
    }

    fn cancel(&self, book: &mut Book, principal: &str, body: &Value) -> Result<Value, NestFail> {
        let raw = Self::scope_name(body)?;
        Self::owned(book, principal, &raw)?;
        if let Some(prepared) = book.prepared.remove(&raw) {
            self.rt
                .cancel_child(prepared)
                .map_err(|e| NestFail::Failed(format!("cancel: {e}")))?;
            return Ok(json!({"scope": raw}));
        }
        self.end(book, &raw)
    }

    fn stop(&self, book: &mut Book, principal: &str, body: &Value) -> Result<Value, NestFail> {
        let raw = Self::scope_name(body)?;
        Self::owned(book, principal, &raw)?;
        if let Some(prepared) = book.prepared.remove(&raw) {
            self.rt
                .cancel_child(prepared)
                .map_err(|e| NestFail::Failed(format!("stop: {e}")))?;
            return Ok(json!({"scope": raw}));
        }
        self.end(book, &raw)
    }

    /// End a scope with everything below it, and answer success only when the kernel's recursive
    /// view shows every scope empty. A scope already closed is a success (stop is idempotent).
    fn end(&self, book: &mut Book, raw: &str) -> Result<Value, NestFail> {
        let rid = book.scopes[raw].rid.clone();
        if matches!(
            self.rt.tree().state(&rid),
            Some(State::Closed | State::Cancelled)
        ) {
            return Ok(json!({"scope": raw}));
        }
        let report = self
            .rt
            .cancel(&rid)
            .map_err(|e| NestFail::Failed(format!("stop: {e}")))?;
        if !report.complete() {
            let open: Vec<String> = report
                .outcomes
                .iter()
                .filter(|(_, o)| *o != Outcome::Closed)
                .map(|(id, o)| format!("{id}: {o:?}"))
                .collect();
            return Err(NestFail::Failed(format!(
                "the subtree was not observed empty: {}",
                open.join(", ")
            )));
        }
        Ok(json!({"scope": raw}))
    }

    fn narrow_frame(
        &self,
        book: &mut Book,
        principal: &str,
        body: &Value,
    ) -> Result<Value, NestFail> {
        let raw = Self::scope_name(body)?;
        let rid = Self::owned(book, principal, &raw)?.rid.clone();
        let next: Policy =
            serde_json::from_value(body.get("policy").cloned().unwrap_or(Value::Null))
                .map_err(|e| refuse("policy", &format!("the policy does not parse: {e}")))?;
        let cur = self
            .rt
            .policy_of(&rid)
            .ok_or_else(|| refuse("scope", "the scope is not live"))?;
        // The host's own check, before the spawner's: a policy that is not strictly narrower is
        // refused here and changes nothing.
        policy_is_narrower(&cur, &next).map_err(|what| refuse("narrow-widens", &what))?;
        self.rt
            .narrow_scope(&rid, next.clone())
            .map_err(|e| match e {
                NarrowError::SpawnerCannotNarrow(_) => refuse(
                    "nest-narrow",
                    "the scope's spawner cannot narrow in place (launcher feature `nest-narrow`)",
                ),
                other => NestFail::Failed(format!("narrow: {other}")),
            })?;
        Ok(json!({"scope": raw, "version": next.version}))
    }

    /// Serve one nesting query. A scope that is not this principal's is "not found".
    pub fn query(&self, principal: &str, query: &str, name: &str) -> Result<Value, NestFail> {
        if !self.serves(query) {
            return Err(NestFail::Refused(Refusal::new(
                "query",
                &format!("{query:?} is not a query this server serves"),
                Some(&format!("query:{query}")),
            )));
        }
        let book = self.book();
        let reg = book
            .scopes
            .get(name)
            .filter(|r| r.owner == principal)
            .ok_or_else(|| NestFail::Failed("no such scope".into()))?;
        let Some(procs) = self.rt.scope_processes(&reg.rid) else {
            // The runtime no longer holds the scope: it ended. It is not ready, and has nothing to list.
            return if query == "nest_ready" {
                Ok(json!({"scope": name, "ready": false}))
            } else {
                Err(NestFail::Failed("no such scope".into()))
            };
        };
        let procs = procs
            .map_err(|e| NestFail::Failed(format!("the scope's cgroup was not readable: {e}")))?;
        match query {
            "nest_inventory" => Ok(json!({
                "scope": name, "immediate": procs.0, "descendants": procs.1,
                "state": self.rt.tree().state(&reg.rid).map(|s| format!("{s:?}")),
                "parent": reg.parent,
            })),
            _ => {
                let active = self.rt.tree().state(&reg.rid) == Some(State::Active);
                let observed = self.rt.observe_subtree(&reg.rid);
                let live = matches!(observed, Ok(SubtreeState::Live { .. }));
                Ok(json!({
                    "scope": name,
                    "ready": reg.activated && active && live && !procs.0.is_empty(),
                }))
            }
        }
    }
}

/// `Ok` when `next` is strictly narrower than `cur`: the next version of the same scope at the same
/// depth, no deeper a maximum, no larger a ceiling, and only grants already held, with no wider
/// access and no new delegation.
pub fn policy_is_narrower(cur: &Policy, next: &Policy) -> Result<(), String> {
    if next.incarnation != cur.incarnation {
        return Err("a narrowing is for the same scope".into());
    }
    if next.version != cur.version + 1 {
        return Err(format!(
            "a narrowing is version {} and this is {}",
            cur.version + 1,
            next.version
        ));
    }
    if next.depth != cur.depth {
        return Err("a narrowing keeps the scope's depth".into());
    }
    if next.max_depth > cur.max_depth {
        return Err("a narrowing cannot deepen the maximum".into());
    }
    if next.bounds.memory_bytes > cur.bounds.memory_bytes || next.bounds.pids > cur.bounds.pids {
        return Err("a narrowing cannot raise a ceiling".into());
    }
    for g in &next.grants {
        let Some(held) = cur.grants.iter().find(|h| h.name == g.name) else {
            return Err(format!("grant {} is not held", g.name));
        };
        if held.path != g.path {
            return Err(format!("grant {} changes its path", g.name));
        }
        if !held.access.allows(g.access) {
            return Err(format!("grant {} widens its access", g.name));
        }
        if g.delegable && !held.delegable {
            return Err(format!("grant {} gains delegation", g.name));
        }
    }
    let _ = Access::ReadOnly;
    Ok(())
}

/// A launch refusal as the wire names it. The field is the stable code ctl's adapter maps back to
/// its typed refusal; the reason carries what the code's variant holds.
pub fn launch_refusal(e: LaunchRefusal) -> NestFail {
    use crate::ns::nest::NestRefusal as R;
    let (field, reason): (String, String) = match &e {
        LaunchRefusal::Admission(r) => match r {
            R::StalePolicy { pinned, .. } => ("stale-policy".into(), format!("pinned={pinned}")),
            R::WrongParent { .. } => ("wrong-parent".into(), r.to_string()),
            R::DepthExceeded { .. } => ("depth-exceeded".into(), r.to_string()),
            R::OutsideGrant { path } => ("outside-grant".into(), path.display().to_string()),
            R::NotDelegable { grant } => ("not-delegable".into(), grant.clone()),
            R::AccessWidening { grant } => ("access-widening".into(), grant.clone()),
            other => ("widens".into(), format!("{}: {other}", other.code())),
        },
        LaunchRefusal::Spawner { code, detail } => match code.as_str() {
            "stale-policy" | "wrong-parent" | "depth-exceeded" | "outside-grant"
            | "not-delegable" | "access-widening" => (code.clone(), detail.clone()),
            other => ("widens".into(), format!("{other}: {detail}")),
        },
        LaunchRefusal::ParentHasNoSpawner(p) => (
            "depth-exceeded".into(),
            format!("{p} was not given the right to create children"),
        ),
        LaunchRefusal::DepthRefused { .. } | LaunchRefusal::BeyondIntent { .. } => {
            ("depth-exceeded".into(), e.to_string())
        }
        LaunchRefusal::UnknownParent(_) => ("wrong-parent".into(), e.to_string()),
        other => (other.code(), other.to_string()),
    };
    NestFail::Refused(Refusal::new(&field, &reason, None))
}
