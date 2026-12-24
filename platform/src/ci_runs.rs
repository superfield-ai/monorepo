//! Customer CI runs and the flowd receipts that make them green (`platform/docs/architecture.md`, "CI runs and
//! flowd receipts"; PRD P5).
//!
//! A CI request is green only when its executor's terminal report carries an execution receipt that a trusted,
//! protected flowd signed for exactly this request. Platform verifies that receipt at the product boundary. No
//! caller string, no executor `succeeded` alone, and no developer-profile receipt turns a CI request green.
//!
//! **Rules this module keeps.**
//! - Admission pins the binding. A CI request names a `workflow_digest`, the `sha256:` digest of the flowd execution
//!   manifest the caller expects. Platform pins it, with the commit, the project, the CI policy version, and the
//!   sandbox Platform selects today (`docker`).
//! - The receipt is flowd's `flowd.execution-receipt.v2` (`ctl/docs/technical/daemon.md` section 7.4). Platform
//!   never links ctl's crates (`scripts/product-deps.toml`), so it keeps its own verifier of that wire format, in the
//!   library (`ci_receipt.rs`), where the forge's proof of green is made from it (`forge/ci.rs`, `ProtectedGreen`): the
//!   RFC 8785 canonical bytes of the payload, after the domain prefix, under Ed25519 (`ring`, the library flowd
//!   signs with). The unit tests pin flowd's own golden vector, so a drift in either side fails here.
//! - Checks run in a fixed order. The versions first. Then the key: an unknown key id is refused before its
//!   signature is examined. Then the signature, before any field is believed. Then the install profile: only
//!   `protected` counts, and `protected-closed-account` from the one key `PLATFORM_CI_CLOSED_ACCOUNT_KEY` names. Then
//!   freshness, the project, the commit, the workflow digest, the policy version, and a
//!   whole successful attempt with cleanup confirmed.
//! - One receipt makes one request green. Its attempt ID and digest are unique across every tenant, so a receipt
//!   replayed onto another request is refused, even one for the same commit and workflow.
//! - A reuse receipt (`flowd.reuse-receipt.v1`) counts only for a request admitted with [`REUSE_FIELD`], and only when
//!   the run it names made another request of this project green here. It is stored beside that run's ids, it bills
//!   nothing, and it never lands a candidate (`forge/ci.rs`). No request has the field unless the project's forge
//!   configuration says where the owner decided it.
//! - A refused receipt fails the request with `ci_receipt_refused: <reason>`. Nothing the executor sent is
//!   published, and nothing is billed.
//! - A CI result comes only through the dispatcher. No customer route uploads an artifact or publishes a result.
//!
//! The trusted receipt keys come from `PLATFORM_CI_RECEIPT_KEYS`, a comma-separated list of `<key_id>:<hex public
//! key>`. They name which flowd installations Platform trusts. No setting makes a developer receipt count. One setting,
//! `PLATFORM_CI_CLOSED_ACCOUNT_KEY`, takes flowd's closed-account profile from one of those keys. Unset, that profile is
//! `receipt_profile_not_accepted`.

use melt_pg::Connection;
use serde_json::{json, Value};
pub use superfield_platform::ci_receipt::{
    is_reuse, verify, verify_reuse, Binding, TrustedKeys, Verified, CLOSED_ACCOUNT_KEY_ENV,
    KEYS_ENV,
};

use crate::dave::{self, Answer};
use crate::defeat::{self, Hook};

/// The CI sandbox admission pins on every CI operation, and the one the executor's contract names. It is what
/// Platform asks for. It is not a record of what ran: an operator may point flowd at another step runtime
/// (`step_runtime` in flowd's config), and the run's view then says what flowd reported (`facts_of`, `doc`).
pub const SANDBOX: &str = "docker";
/// The body field that pins the workflow.
pub const WORKFLOW_FIELD: &str = "workflow_digest";
/// The body field that names a registered workflow in place of a digest. Known only while the forge is on.
pub const WORKFLOW_VERSION_FIELD: &str = "workflow_version";
/// The pinned parameter that takes a reuse receipt in place of a run. ctl's flowd adapter reads it from the operation, and
/// the dispatcher reads it back when the report comes.
pub const REUSE_FIELD: &str = "accept_reuse_receipt";
/// The settings the API hands its worker for CI.
pub const WORKER_ENV: &[&str] = &[KEYS_ENV, CLOSED_ACCOUNT_KEY_ENV];
/// One verified receipt per green CI request. The attempt ID and the receipt digest are unique, so a receipt never
/// makes two requests green.
pub const DDL: &[&str] = &["create table if not exists ci_receipts (
        request_id uuid primary key references service_requests (request_id),
        tenant_id uuid not null references tenants (tenant_id),
        receipt_digest text not null unique check (receipt_digest ~ '^sha256:[0-9a-f]{64}$'),
        attempt_id text not null unique,
        execution_id text not null,
        key_id text not null,
        issuer text not null,
        install_profile text not null,
        project_id text not null,
        source_oid text not null check (source_oid ~ '^[0-9a-f]{40}$'),
        manifest_digest text not null,
        policy_version text not null,
        execution_profile text not null,
        receipt_created_at bigint not null,
        receipt jsonb not null,
        verified_at timestamptz not null default now()
    )",
    // A database seeded before version 38 holds a check that knows `protected` alone.
    "do $$
    begin
        if exists (select 1 from pg_constraint where conname = 'ci_receipts_install_profile_check'
                and conrelid = 'ci_receipts'::regclass
                and pg_get_constraintdef(oid) not like '%closed-account%') then
            alter table ci_receipts drop constraint ci_receipts_install_profile_check;
        end if;
        if not exists (select 1 from pg_constraint where conname = 'ci_receipts_install_profile_check'
                and conrelid = 'ci_receipts'::regclass) then
            alter table ci_receipts add constraint ci_receipts_install_profile_check
                check (install_profile in ('protected', 'protected-closed-account'));
        end if;
    end $$",
    // PROTOTYPE ONLY (forge prototype plan, owner decisions 12 and 14): a project with the forge setting
    // `prototype_only_accept_unprotected_flowd_receipt` stores a `developer` receipt, so the row says what it is.
    "do $$
    begin
        if exists (select 1 from pg_constraint where conname = 'ci_receipts_install_profile_check'
                and conrelid = 'ci_receipts'::regclass
                and pg_get_constraintdef(oid) not like '%developer%') then
            alter table ci_receipts drop constraint ci_receipts_install_profile_check;
            alter table ci_receipts add constraint ci_receipts_install_profile_check
                check (install_profile in ('protected', 'protected-closed-account', 'developer'));
        end if;
    end $$",
    // The run a reuse receipt stands on. Both are null for a request that ran. A reuse names no execution profile.
    "alter table ci_receipts alter column execution_profile drop not null",
    "alter table ci_receipts add column if not exists reused_receipt_digest text",
    "alter table ci_receipts add column if not exists reused_execution_id text",
    "do $$
    begin
        if not exists (select 1 from pg_constraint where conname = 'ci_receipts_ran_or_reused'
                and conrelid = 'ci_receipts'::regclass) then
            alter table ci_receipts add constraint ci_receipts_ran_or_reused
                check ((reused_receipt_digest is null) = (reused_execution_id is null)
                    and (execution_profile is null) = (reused_receipt_digest is not null));
        end if;
    end $$",
    // What the executor said really ran each CI request's steps, and what each step used (`facts_of`). One row per
    // request that reported it. It is an account for a reader. No decision reads it.
    "create table if not exists ci_run_facts (
        request_id uuid primary key references service_requests (request_id),
        tenant_id uuid not null references tenants (tenant_id),
        facts jsonb not null,
        recorded_at timestamptz not null default now()
    )",
    // Sharp's trace of a CI request that asked for a selection (`trace_of`). One row per request. `summary` is the
    // part a list shows. `digest` is the SHA-256 of the stored trace's text, the name a landing record points to.
    "create table if not exists ci_run_traces (
        request_id uuid primary key references service_requests (request_id),
        tenant_id uuid not null references tenants (tenant_id),
        trace jsonb not null,
        summary jsonb not null,
        digest text not null,
        recorded_at timestamptz not null default now()
    )"];

// Plan: forge prototype plan §12 and owner decision 4 (docs/prototypes/forge-prototype-plan.md); checklist "Next, in
//       order" item 4 (docs/prototypes/forge-build-checklist.md).
// Intent: a CI run's record says what really ran its steps, under which bounds, and what each step used. Before
//         this the record said `"sandbox":"docker"` for every run, also when flowd ran the steps another way.
// Approach: the executor's terminal report may carry `run`. `facts_of` keeps only the names and number shapes it
//           knows, so no host path and no free text of the executor reaches a reader. The dispatcher stores it in
//           the result transaction. `doc` shows it, and shows the admission pin apart as `sandbox_asked`.
//           Nothing here is billed: `billing.md` has one CI meter, the run.
// Status: prototype. Ran on the forge demo, no test.
/// The step runtimes a report may name. `not_reached` is a step that Sharp's trace left out: nothing ran it.
const RUNTIMES: [&str; 3] = ["docker", "fastenv_exec", "not_reached"];
/// The most steps one run's facts hold.
const MAX_FACT_STEPS: usize = 64;

fn short_name(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    })
}

/// The members of `from` named in `numbers` that are whole numbers, and those in `names` that are short names.
fn picked(from: &Value, numbers: &[&str], names: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    for key in numbers {
        if let Some(n) = from.get(key).and_then(Value::as_u64) {
            out.insert((*key).to_string(), n.into());
        }
    }
    for key in names {
        if let Some(s) = from.get(key).and_then(short_name) {
            out.insert((*key).to_string(), s.into());
        }
    }
    Value::Object(out)
}

/// The known part of an executor's `run`: the runtime, and for each step the profile, its limits, what it used and
/// the bound that ended it. `None` when the report names no runtime Platform knows.
pub fn facts_of(run: &Value) -> Option<Value> {
    let runtime = run
        .get("runtime")
        .and_then(short_name)
        .filter(|r| RUNTIMES.contains(r))?;
    let mut steps = Vec::new();
    for step in run
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_FACT_STEPS)
    {
        let Some(id) = step.get("step").and_then(short_name) else {
            continue;
        };
        let account = step.get("account").unwrap_or(&Value::Null);
        let mut out = json!({
            "step": id,
            "runtime": step.get("runtime").and_then(short_name).filter(|r| RUNTIMES.contains(r)),
            "output_bytes": step.get("output_bytes").and_then(Value::as_u64),
        });
        if account.is_object() {
            out["profile"] = account.get("profile").and_then(short_name).into();
            out["network"] = account.get("network").and_then(short_name).into();
            // How many secrets the runtime handed the step.
            out["secrets"] = account.get("secrets").and_then(Value::as_u64).into();
            out["disk_bound"] = account.get("disk_bound").and_then(short_name).into();
            out["exit_code"] = account.get("exit_code").and_then(Value::as_i64).into();
            out["wall_millis"] = account.get("wall_millis").and_then(Value::as_u64).into();
            out["exit_was_late"] = account.get("exit_was_late").and_then(Value::as_bool).into();
            out["limits"] = picked(
                &account["limits"],
                &[
                    "memory_bytes",
                    "pids",
                    "wall_clock_secs",
                    "cpu_seconds",
                    "disk_bytes",
                ],
                &[],
            );
            if let Some(cpus) = account["limits"].get("cpus").and_then(Value::as_f64) {
                out["limits"]["cpus"] = cpus.into();
            }
            out["usage"] = picked(
                &account["usage"],
                &[
                    "cpu_usec",
                    "memory_peak_bytes",
                    "oom_kills",
                    "io_read_bytes",
                    "io_write_bytes",
                    "pids_peak",
                ],
                &[],
            );
            out["usage"]["not_measured"] = account["usage"]["missing"]
                .as_array()
                .map(|m| m.iter().filter_map(short_name).take(8).collect::<Vec<_>>())
                .unwrap_or_default()
                .into();
            out["disk"] = picked(
                &account["disk"],
                &["bytes_before", "bytes_after", "bytes_written"],
                &[],
            );
            out["stopped"] = match &account["stopped"] {
                s if s.is_object() => picked(
                    s,
                    &["limit_bytes", "used_bytes", "limit_secs", "used_secs"],
                    &["limit"],
                ),
                _ => Value::Null,
            };
        }
        steps.push(out);
    }
    Some(json!({ "runtime": runtime, "steps": steps }))
}

/// Keep `facts` for `request_id`. Runs inside the dispatcher's result transaction. The first record stands.
pub fn record_facts(
    c: &mut Connection,
    tenant: &str,
    request_id: &str,
    facts: &Value,
) -> Result<(), Answer> {
    c.query(
        "insert into ci_run_facts (request_id, tenant_id, facts) values ($1::uuid, $2::uuid, $3::jsonb)
         on conflict do nothing",
        &[Some(request_id), Some(tenant), Some(&facts.to_string())],
    )
    .map_err(dave::pg)?;
    Ok(())
}

// Plan: forge prototype plan section 4.6 and owner decision 24 (docs/prototypes/forge-prototype-plan.md); checklist
//       "Next, in order" item 2 (docs/prototypes/forge-build-checklist.md).
// Intent: a CI run's record says which checks ran, which were not reached, and why, by Sharp's trace of the change.
//         Nothing of an earlier run is in it.
// Approach: admission pins `params.selection` with the project's trunk, when the project turned selection on
//           (`requests.rs`). The executor's terminal report then carries `selection`: what was asked, and Sharp's
//           trace as flowd kept it. `trace_of` keeps a trace only when it names the pinned trunk commit and the
//           request's own commit. It keeps the members it knows, scrubs every text, and bounds every list. A run
//           that asked and reported no such trace gets a record that says so. The dispatcher stores it in the
//           result transaction. `doc` shows the whole trace, and a list shows `summary`.
// Status: prototype, off unless the project turns it on. Ran on the forge demo, no test. The receipt does not hold
//         the trace. The trace is an account by flowd and Sharp: Platform checks its two commits and nothing else.
/// The field of `params` that asks for a selection: `{ "base_oid", "force_full" }`.
pub const SELECTION_FIELD: &str = "selection";
/// The most bytes of one stored trace.
const MAX_TRACE_BYTES: usize = 512 * 1024;
/// The most items of one list of a trace.
const MAX_TRACE_ITEMS: usize = 2000;
/// The members of a trace Platform keeps.
const TRACE_MEMBERS: [&str; 16] = [
    "schema",
    "written_by",
    "mode",
    "everything_because",
    "map",
    "changed",
    "changed_left_out",
    "boundaries_fired",
    "reach",
    "tests",
    "checks",
    "graph_walked",
    "items_visited",
    "elapsed_ms",
    "base_oid",
    "head_oid",
];

/// `v` with every text scrubbed and cut, and every list cut. `cut` is set when anything was cut.
fn bounded(v: &Value, depth: usize, cut: &mut bool) -> Value {
    match v {
        Value::String(s) => {
            let clean = crate::requests::scrub_secrets_and_paths(s);
            if clean.chars().count() > 600 {
                *cut = true;
                clean.chars().take(600).collect::<String>().into()
            } else {
                clean.into()
            }
        }
        Value::Array(items) if depth > 0 => {
            if items.len() > MAX_TRACE_ITEMS {
                *cut = true;
            }
            items
                .iter()
                .take(MAX_TRACE_ITEMS)
                .map(|i| bounded(i, depth - 1, cut))
                .collect::<Vec<_>>()
                .into()
        }
        Value::Object(members) if depth > 0 => Value::Object(
            members
                .iter()
                .filter(|(k, _)| k.len() <= 64)
                .map(|(k, v)| (k.clone(), bounded(v, depth - 1, cut)))
                .collect(),
        ),
        Value::Array(_) | Value::Object(_) => {
            *cut = true;
            Value::Null
        }
        other => other.clone(),
    }
}

/// What a list shows of a trace: the mode, the causes, each check, and the counts.
fn trace_summary(trace: &Value, digest: &str) -> Value {
    let count = |v: &Value| v.as_array().map(Vec::len);
    json!({
        "mode": trace["mode"],
        "everything_because": trace["everything_because"].as_array().map(|causes| {
            causes.iter().map(|c| c["cause"].clone()).collect::<Vec<_>>()
        }),
        "checks": trace["checks"].as_array().map(|checks| {
            checks.iter().take(MAX_FACT_STEPS).map(|c| json!({ "id": c["id"], "run": c["run"] })).collect::<Vec<_>>()
        }),
        "tests_selected": count(&trace["tests"]["selected"]),
        "tests_in_tree_by_text_scan": trace["tests"]["in_tree_by_text_scan"],
        "boundaries_fired": trace["boundaries_fired"].as_array().map(|fired| {
            fired.iter().map(|b| b["name"].clone()).collect::<Vec<_>>()
        }),
        "trace_millis": trace["trace_millis"],
        "trace_digest": digest,
    })
}

/// The trace to keep for a CI request whose `params` asked for a selection, with its summary and digest. `None`
/// when the request asked for none. `selection` is the executor's report of it, if it reported one.
pub fn trace_of(
    params: &Value,
    commit_sha: &str,
    selection: Option<&Value>,
) -> Option<(Value, Value, String)> {
    let asked = params.get(SELECTION_FIELD).filter(|a| a.is_object())?;
    let base = asked["base_oid"].as_str().unwrap_or_default();
    let not_reported = |why: &str| {
        json!({
            "schema": "platform.ci-trace-missing.v1",
            "written_by": "platform",
            "mode": "not_reported",
            "base_oid": base,
            "head_oid": commit_sha,
            "not_reported_because": why,
        })
    };
    let reported = selection.map(|s| &s["trace"]).filter(|t| t.is_object());
    let mut trace = match reported {
        None => not_reported("the runner reported no trace for this run, so nothing says which checks it left out"),
        Some(t) if t["base_oid"] != base || t["head_oid"] != commit_sha => not_reported(
            "the runner's trace names another trunk commit or another commit than this run's, so it is not kept",
        ),
        Some(t) if !matches!(t["mode"].as_str(), Some("selected" | "everything")) => {
            not_reported("the runner's trace has a mode this server does not know, so it is not kept")
        }
        Some(t) => {
            let mut cut = false;
            let mut kept = serde_json::Map::new();
            for name in TRACE_MEMBERS {
                if let Some(member) = t.get(name) {
                    kept.insert(name.to_string(), bounded(member, 8, &mut cut));
                }
            }
            let mut kept = Value::Object(kept);
            kept["cut"] = cut.into();
            kept["trace_millis"] = selection.and_then(|s| s["millis"].as_u64()).into();
            kept
        }
    };
    trace["force_full_run"] = asked["force_full"]
        .as_str()
        .is_some_and(|w| !w.is_empty())
        .into();
    if trace.to_string().len() > MAX_TRACE_BYTES {
        // Too long to keep whole. What ran is kept, and what it reached is not.
        for name in ["changed", "reach", "tests", "changed_left_out"] {
            trace[name] = Value::Null;
        }
        trace["cut"] = true.into();
        trace["too_long"] = true.into();
    }
    let digest = format!(
        "sha256:{}",
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            trace.to_string().as_bytes()
        ))
    );
    let summary = trace_summary(&trace, &digest);
    Some((trace, summary, digest))
}

/// Keep the trace of `request_id`. Runs inside the dispatcher's result transaction. The first record stands.
pub fn record_trace(
    c: &mut Connection,
    tenant: &str,
    request_id: &str,
    trace: &(Value, Value, String),
) -> Result<(), Answer> {
    c.query(
        "insert into ci_run_traces (request_id, tenant_id, trace, summary, digest)
         values ($1::uuid, $2::uuid, $3::jsonb, $4::jsonb, $5) on conflict do nothing",
        &[
            Some(request_id),
            Some(tenant),
            Some(&trace.0.to_string()),
            Some(&trace.1.to_string()),
            Some(trace.2.as_str()),
        ],
    )
    .map_err(dave::pg)?;
    Ok(())
}

/// A workflow digest: `sha256:` and 64 lowercase hex digits.
pub fn valid_workflow_digest(text: &str) -> bool {
    text.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The binding of one CI request, from its stored record, or `None` when the record lacks a part of it.
pub fn binding<'a>(
    project_id: Option<&'a str>,
    commit_sha: &'a str,
    params: &'a Value,
    policy_version: &'a str,
    prototype_unprotected_ok: bool,
) -> Option<Binding<'a>> {
    Some(Binding {
        project_id: project_id?,
        commit_sha,
        workflow_digest: params[WORKFLOW_FIELD].as_str()?,
        policy_version,
        prototype_unprotected_ok,
    })
}

/// The seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---- Storage and the public view ----

/// Record `v` as the receipt that makes `request_id` green. Runs inside the dispatcher's result transaction.
/// Answers the refusal when it cannot: the receipt already made another request green (a replay), or it reuses a run
/// that made no request of this project green here.
pub fn record(
    c: &mut Connection,
    tenant: &str,
    request_id: &str,
    v: &Verified,
) -> Result<Option<&'static str>, Answer> {
    if let Some(from) = &v.reused {
        // flowd says which run it reuses. Platform holds that run's own verified receipt, or the reuse does not count. The
        // row must be a run's and not another reuse's, so a result is always one step from a real run.
        let source = c
            .query(
                "select 1 from ci_receipts
                 where receipt_digest = $1 and tenant_id = $2::uuid and project_id = $3 and key_id = $4
                   and execution_id = $5 and attempt_id = $6 and source_oid = $7 and manifest_digest = $8
                   and install_profile = 'protected' and reused_receipt_digest is null",
                &[
                    Some(&from.receipt_digest),
                    Some(tenant),
                    Some(&v.project_id),
                    Some(&from.key_id),
                    Some(&from.execution_id),
                    Some(&from.attempt_id),
                    Some(&from.source_oid),
                    Some(&from.manifest_digest),
                ],
            )
            .map_err(dave::pg)?;
        if source.rows.is_empty() {
            return Ok(Some("receipt_reuse_source_unknown"));
        }
    }
    let reused = v.reused.as_ref();
    let created = v.created_at.to_string();
    let receipt = v.receipt.to_string();
    let r = c
        .query(
            "insert into ci_receipts (request_id, tenant_id, receipt_digest, attempt_id, execution_id, key_id, issuer,
                install_profile, project_id, source_oid, manifest_digest, policy_version, execution_profile,
                receipt_created_at, receipt, reused_receipt_digest, reused_execution_id)
             values ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14::bigint, $15::jsonb,
                $16, $17)
             on conflict do nothing
             returning 1",
            &[
                Some(request_id),
                Some(tenant),
                Some(&v.digest),
                Some(&v.attempt_id),
                Some(&v.execution_id),
                Some(&v.key_id),
                Some(&v.issuer),
                Some(&v.install_profile),
                Some(&v.project_id),
                Some(&v.source_oid),
                Some(&v.manifest_digest),
                Some(&v.policy_version),
                reused.is_none().then_some(v.execution_profile.as_str()),
                Some(&created),
                Some(&receipt),
                reused.map(|r| r.receipt_digest.as_str()),
                reused.map(|r| r.execution_id.as_str()),
            ],
        )
        .map_err(dave::pg)?;
    Ok(r.rows.is_empty().then_some("receipt_replayed"))
}

/// The CI view of a request: whether it is green, what it is bound to, and the receipt that made it green.
pub fn doc(
    c: &mut Connection,
    request_id: &str,
    status: &str,
    params: &Value,
) -> Result<Value, Answer> {
    let r = c
        .query(
            "select receipt_digest, key_id, issuer, install_profile, execution_id, attempt_id, project_id, source_oid,
                    manifest_digest, policy_version, execution_profile, receipt_created_at::text, verified_at::text,
                    reused_receipt_digest, reused_execution_id
             from ci_receipts where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let receipt = r.rows.first().map(|row| {
        let mut doc = json!({
            "digest": row[0],
            "key_id": row[1],
            "issuer": row[2],
            "install_profile": row[3],
            "execution_id": row[4],
            "attempt_id": row[5],
            "project_id": row[6],
            "source_oid": row[7],
            "manifest_digest": row[8],
            "policy_version": row[9],
            "execution_profile": row[10],
            "created_at": row[11].as_deref().and_then(|s| s.parse::<u64>().ok()),
            "verified_at": row[12],
        });
        // The checks did not run for this request. flowd let an earlier run's result stand.
        if row[13].is_some() {
            doc["reused"] = json!({ "receipt_digest": row[13], "execution_id": row[14] });
        }
        doc
    });
    // Green needs a succeeded request and its verified receipt. Only the defeat hook takes a success claim alone.
    let green =
        status == "succeeded" && (receipt.is_some() || defeat::on(Hook::TrustCiSuccessClaim));
    // What flowd reported really ran the steps. A run recorded before the report carried it has none.
    let r = c
        .query(
            "select facts::text from ci_run_facts where request_id = $1::uuid",
            &[Some(request_id)],
        )
        .map_err(dave::pg)?;
    let ran: Option<Value> = r
        .rows
        .first()
        .and_then(|row| row[0].as_deref())
        .and_then(|text| serde_json::from_str(text).ok());
    let mut doc = json!({
        "green": green,
        "workflow_digest": params[WORKFLOW_FIELD],
        // What ran the steps, as flowd reported it: `docker` or `fastenv_exec`. Null when nothing was reported:
        // the run has not ended, never started a step, or ended before Platform recorded this.
        "sandbox": ran.as_ref().map(|f| f["runtime"].clone()),
        // What admission pinned on the operation. It is the ask, not what ran.
        "sandbox_asked": params["sandbox"],
        // Each step that ran: its profile, limits, what it used, and the bound that ended it. An account by the
        // runtime. It is not in the receipt and it is not billed.
        "steps": ran.as_ref().map(|f| f["steps"].clone()),
        "receipt": receipt,
    });
    // Only a run filed for a registered workflow has one.
    if let Some(version) = params.get(WORKFLOW_VERSION_FIELD) {
        doc[WORKFLOW_VERSION_FIELD] = version.clone();
    }
    // Only a run of a project that turned check selection on has one (`trace_of`). `asked` is what admission
    // pinned. `trace` is Sharp's account of what changed, what it reached and which checks ran. It is null until
    // the run ends.
    if let Some(asked) = params.get(SELECTION_FIELD) {
        let r = c
            .query(
                "select trace::text, digest from ci_run_traces where request_id = $1::uuid",
                &[Some(request_id)],
            )
            .map_err(dave::pg)?;
        let row = r.rows.first();
        doc["selection"] = json!({
            "asked": asked,
            "trace": row.and_then(|row| row[0].as_deref()).and_then(|t| serde_json::from_str::<Value>(t).ok()),
            "trace_digest": row.and_then(|row| row[1].clone()),
            "nothing_reused": "no result of an earlier run is in this run. A check listed as not_reached did not run, because the trace found nothing of this change that it reaches",
        });
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use superfield_platform::ci_receipt::{
        canonical, FRESHNESS_SECS, FUTURE_SKEW_SECS, RECEIPT_DOMAIN_PREFIX,
    };

    /// flowd's golden payload (`forge_flowd_protocol::receipt_canon::vectors::GOLDEN_CANONICAL`).
    const GOLDEN_CANONICAL: &str = concat!(
        r#"{"algorithm":"ed25519","attempt_id":"0f6a4b4e-3c2d-4e1f-8a9b-1c2d3e4f5a6b","#,
        r#""build":{"base_image":"rust:1.80","context":".","entrypoint":[],"platform":"linux/amd64","#,
        r#""recipe_digest":"sha256:ab","result_digest":null,"result_image":"flowd-build:1"},"#,
        r#""canon_version":1,"cleanup_confirmed":true,"created_at":210,"#,
        r#""execution_id":"0f6a4b4e-3c2d-4e1f-8a9b-1c2d3e4f5a6b","execution_profile":"ci-small","#,
        r#""expected_trunk_oid":"67a3e0b2e2d6b0a68da561a34d5cfad5f9215014","finished_at":205,"#,
        r#""install_profile":"protected","issuer":"installation-42","key_id":"rk-0123456789abcdef","#,
        r#""manifest_digest":"sha256:0000000000000000000000000000000000000000000000000000000000000001","#,
        r#""manifest_format":1,"manifest_schema":"flowd.execution-manifest.v1","object_format":"sha1","#,
        r#""outcome":"succeeded","platform":"linux/amd64","policy_version":"v1","project_id":"ctl","#,
        r#""required_step_results":[{"exit_code":0,"finished_at":150,"started_at":100,"status":"succeeded","step_id":"build"},"#,
        r#"{"exit_code":0,"finished_at":200,"started_at":151,"status":"succeeded","step_id":"test"}],"#,
        r#""schema":"flowd.execution-receipt.v2","source_oid":"4b825dc642cb6eb9a060e54bf8d69288fbee4904","#,
        r#""started_at":90}"#,
    );
    /// flowd's golden digest (`receipt_canon::vectors::GOLDEN_DIGEST`).
    const GOLDEN_DIGEST: &str =
        "sha256:7f66a9c1b90ff7847823cce9ee2297bfce55980c97db4b6092510737eeb970ff";
    /// flowd's golden signature (`crates/flowd/src/receipt_tests.rs`), under the RFC 8032 test 1 key.
    const GOLDEN_SIGNATURE: &str = "da59bbb5f7fca9b8e39e0ef8dff94988e04ef0f0393c8df0f9f2710c825e0822b133db92d1fdecce5c61a1db80a6ec843c6894e67eff1ff838178b8608ac5906";
    const TEST_PUBLIC_KEY: &str =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const TEST_SEED: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];
    const KEY_ID: &str = "rk-0123456789abcdef";
    const NOW: u64 = 215;

    fn keys() -> TrustedKeys {
        TrustedKeys::parse(&format!("{KEY_ID}:{TEST_PUBLIC_KEY}")).unwrap()
    }

    fn golden_binding() -> Binding<'static> {
        Binding {
            project_id: "ctl",
            commit_sha: "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
            workflow_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000001",
            policy_version: "v1",
            prototype_unprotected_ok: false,
        }
    }

    fn golden_receipt() -> Value {
        json!({
            "payload": serde_json::from_str::<Value>(GOLDEN_CANONICAL).unwrap(),
            "signature": GOLDEN_SIGNATURE,
            "manifest": null,
        })
    }

    /// Sign `payload` with the test key, the way flowd does.
    fn sign(payload: &Value, seed: &[u8; 32]) -> Value {
        let pair = Ed25519KeyPair::from_seed_unchecked(seed).unwrap();
        let mut text = String::new();
        canonical(payload, &mut text).unwrap();
        let mut msg = RECEIPT_DOMAIN_PREFIX.to_vec();
        msg.extend_from_slice(text.as_bytes());
        json!({ "payload": payload, "signature": hex::encode(pair.sign(&msg).as_ref()) })
    }

    fn resigned(edit: impl Fn(&mut Value)) -> Value {
        let mut payload: Value = serde_json::from_str(GOLDEN_CANONICAL).unwrap();
        edit(&mut payload);
        sign(&payload, &TEST_SEED)
    }

    #[test]
    fn flowds_golden_vector_canonicalizes_and_verifies_here() {
        let payload: Value = serde_json::from_str(GOLDEN_CANONICAL).unwrap();
        let mut text = String::new();
        canonical(&payload, &mut text).unwrap();
        assert_eq!(
            text, GOLDEN_CANONICAL,
            "canonical bytes drifted from flowd's"
        );
        let pair = Ed25519KeyPair::from_seed_unchecked(&TEST_SEED).unwrap();
        assert_eq!(hex::encode(pair.public_key().as_ref()), TEST_PUBLIC_KEY);
        let v = verify(Some(&golden_receipt()), &golden_binding(), &keys(), NOW).unwrap();
        assert_eq!(v.digest, GOLDEN_DIGEST, "digest drifted from flowd's");
        assert_eq!(v.install_profile, "protected");
        // A non-canonical spelling of the same payload verifies too: the signature covers the canonical bytes.
        let pretty: Value =
            serde_json::from_str(&serde_json::to_string_pretty(&payload).unwrap()).unwrap();
        let r = json!({ "payload": pretty, "signature": GOLDEN_SIGNATURE });
        assert!(verify(Some(&r), &golden_binding(), &keys(), NOW).is_ok());
    }

    /// Receipts the real flowd v2 attempt engine signed through the flowd adapter
    /// (`ctl/crates/ci/tests/platform_executor.rs`, `platform-ci-protected-flowd-dispatch`), one under the protected
    /// profile and one under the developer profile. Nothing in them is made by this crate.
    fn real_flowd(kind: &str) -> (Value, TrustedKeys, Binding<'static>, u64) {
        let doc: Value = serde_json::from_str(match kind {
            "protected" => include_str!("ci_runs_fixtures/real_flowd_protected.json"),
            _ => include_str!("ci_runs_fixtures/real_flowd_developer.json"),
        })
        .unwrap();
        let receipt = doc["receipt"].clone();
        let key_id = receipt["payload"]["key_id"].as_str().unwrap().to_string();
        let keys = TrustedKeys::parse(&format!("{key_id}:{}", doc["public_key"].as_str().unwrap()))
            .unwrap();
        let p = &receipt["payload"];
        let binding = Binding {
            project_id: Box::leak(
                p["project_id"]
                    .as_str()
                    .unwrap()
                    .to_string()
                    .into_boxed_str(),
            ),
            commit_sha: Box::leak(
                p["source_oid"]
                    .as_str()
                    .unwrap()
                    .to_string()
                    .into_boxed_str(),
            ),
            workflow_digest: Box::leak(
                doc["workflow_digest"]
                    .as_str()
                    .unwrap()
                    .to_string()
                    .into_boxed_str(),
            ),
            policy_version: "ci-policy/1",
            prototype_unprotected_ok: false,
        };
        let now = p["created_at"].as_u64().unwrap() + 1;
        (receipt, keys, binding, now)
    }

    #[test]
    fn a_receipt_the_real_flowd_signed_verifies_and_every_replay_of_it_is_refused() {
        let (receipt, keys, b, now) = real_flowd("protected");
        let v = verify(Some(&receipt), &b, &keys, now).expect("a real protected receipt verifies");
        assert_eq!(v.install_profile, "protected");
        assert_eq!(v.project_id, b.project_id);
        // The same receipt replayed against another commit, another workflow, another project, and another policy.
        let other = "1".repeat(40);
        let wrong_commit = Binding {
            commit_sha: &other,
            ..b.clone()
        };
        assert_eq!(
            verify(Some(&receipt), &wrong_commit, &keys, now).unwrap_err(),
            "receipt_wrong_commit"
        );
        let wrong_workflow = Binding {
            workflow_digest: &format!("sha256:{}", "0".repeat(64)),
            ..b.clone()
        };
        assert_eq!(
            verify(Some(&receipt), &wrong_workflow, &keys, now).unwrap_err(),
            "receipt_wrong_workflow"
        );
        let wrong_project = Binding {
            project_id: "another-project",
            ..b.clone()
        };
        assert_eq!(
            verify(Some(&receipt), &wrong_project, &keys, now).unwrap_err(),
            "receipt_wrong_project"
        );
        let wrong_policy = Binding {
            policy_version: "ci-policy/2",
            ..b.clone()
        };
        assert_eq!(
            verify(Some(&receipt), &wrong_policy, &keys, now).unwrap_err(),
            "receipt_wrong_policy"
        );
        // A flowd key Platform was not told to trust.
        assert_eq!(
            verify(Some(&receipt), &b, &TrustedKeys::default(), now).unwrap_err(),
            "receipt_untrusted_key"
        );
        // A receipt edited after signing.
        let mut forged = receipt.clone();
        forged["payload"]["source_oid"] = other.clone().into();
        assert_eq!(
            verify(
                Some(&forged),
                &Binding {
                    commit_sha: &other,
                    ..b.clone()
                },
                &keys,
                now
            )
            .unwrap_err(),
            "receipt_bad_signature"
        );
    }

    /// The defeat run of `platform-ci-protected-flowd-dispatch`: a same-uid developer flowd signs a valid receipt
    /// under its own key, and Platform still refuses it, even when the operator trusts that key.
    #[test]
    fn a_developer_flowd_receipt_is_refused_never_green() {
        let (receipt, keys, b, now) = real_flowd("developer");
        assert_eq!(receipt["payload"]["install_profile"], "developer");
        assert_eq!(
            verify(Some(&receipt), &b, &keys, now).unwrap_err(),
            "receipt_developer_profile"
        );
    }

    #[test]
    fn every_refusal_names_its_reason() {
        let b = golden_binding();
        let k = keys();
        let check = |r: &Value| verify(Some(r), &b, &k, NOW).unwrap_err();

        assert_eq!(verify(None, &b, &k, NOW).unwrap_err(), "receipt_missing");
        assert_eq!(
            verify(Some(&Value::Null), &b, &k, NOW).unwrap_err(),
            "receipt_missing"
        );
        // A caller's success string is not a receipt.
        assert_eq!(check(&json!("succeeded")), "receipt_malformed");
        assert_eq!(
            check(&json!({ "status": "succeeded" })),
            "receipt_malformed"
        );

        // Unknown, missing, and smuggled fields.
        let mut unknown = golden_receipt();
        unknown["payload"]["admin"] = true.into();
        assert_eq!(check(&unknown), "receipt_malformed");
        let mut missing = golden_receipt();
        missing["payload"]
            .as_object_mut()
            .unwrap()
            .remove("install_profile");
        assert_eq!(check(&missing), "receipt_malformed");

        assert_eq!(
            check(&resigned(
                |p| p["schema"] = "flowd.execution-receipt.v1".into()
            )),
            "receipt_unsupported_version"
        );
        assert_eq!(
            check(&resigned(|p| p["key_id"] = "rk-ffff".into())),
            "receipt_untrusted_key"
        );
        // An edited field under the old signature.
        let mut tampered = golden_receipt();
        tampered["payload"]["source_oid"] = "1111111111111111111111111111111111111111".into();
        assert_eq!(check(&tampered), "receipt_bad_signature");
        // Signed by a key that is not the trusted one, under the trusted key's ID.
        let mut other = golden_receipt();
        other["signature"] = sign(&golden_receipt()["payload"], &[7u8; 32])["signature"].clone();
        assert_eq!(check(&other), "receipt_bad_signature");

        assert_eq!(
            check(&resigned(|p| p["install_profile"] = "developer".into())),
            "receipt_developer_profile"
        );
        assert_eq!(
            verify(Some(&golden_receipt()), &b, &k, 210 + FRESHNESS_SECS + 1).unwrap_err(),
            "receipt_stale"
        );
        assert_eq!(
            check(&resigned(
                |p| p["created_at"] = (NOW + FUTURE_SKEW_SECS + 1).into()
            )),
            "receipt_from_the_future"
        );
        assert_eq!(
            check(&resigned(|p| p["project_id"] = "other".into())),
            "receipt_wrong_project"
        );
        assert_eq!(
            check(&resigned(
                |p| p["source_oid"] = "1111111111111111111111111111111111111111".into()
            )),
            "receipt_wrong_commit"
        );
        assert_eq!(
            check(&resigned(|p| p["object_format"] = "sha256".into())),
            "receipt_wrong_commit"
        );
        assert_eq!(
            check(&resigned(|p| p["manifest_digest"] = "sha256:00".into())),
            "receipt_wrong_workflow"
        );
        assert_eq!(
            check(&resigned(|p| p["policy_version"] = "v2".into())),
            "receipt_wrong_policy"
        );
        assert_eq!(
            check(&resigned(|p| p["outcome"] = "failed".into())),
            "receipt_not_succeeded"
        );
        assert_eq!(
            check(&resigned(|p| p["cleanup_confirmed"] = false.into())),
            "receipt_not_succeeded"
        );
        assert_eq!(
            check(&resigned(
                |p| p["required_step_results"][1]["status"] = "skipped".into()
            )),
            "receipt_not_succeeded"
        );
        assert_eq!(
            check(&resigned(|p| p["required_step_results"] = json!([]))),
            "receipt_not_succeeded"
        );
    }

    #[test]
    fn canonical_form_refuses_what_a_receipt_never_holds() {
        let mut out = String::new();
        assert_eq!(canonical(&json!(1.5), &mut out), Err("non_integer_number"));
        assert_eq!(
            canonical(&json!(9_007_199_254_740_992u64), &mut out),
            Err("integer_out_of_range")
        );
        assert_eq!(
            canonical(&json!({ "é": 1 }), &mut out),
            Err("non_ascii_key")
        );
        let mut s = String::new();
        canonical(&json!({ "b": "\u{1}\n\"", "a": [true, null, -3] }), &mut s).unwrap();
        assert_eq!(s, r#"{"a":[true,null,-3],"b":"\u0001\n\""}"#);
    }

    #[test]
    fn trusted_keys_are_parsed_strictly() {
        assert!(TrustedKeys::parse("").unwrap().is_empty());
        assert!(TrustedKeys::parse(&format!("{KEY_ID}:{TEST_PUBLIC_KEY}")).is_ok());
        assert!(TrustedKeys::parse(&format!(
            "{KEY_ID}:{TEST_PUBLIC_KEY},{KEY_ID}:{TEST_PUBLIC_KEY}"
        ))
        .is_err());
        assert!(TrustedKeys::parse(&format!("key:{TEST_PUBLIC_KEY}")).is_err());
        assert!(TrustedKeys::parse(&format!("{KEY_ID}:abcd")).is_err());
        assert!(TrustedKeys::parse(TEST_PUBLIC_KEY).is_err());
    }

    #[test]
    fn a_workflow_digest_is_sha256_and_64_lowercase_hex() {
        assert!(valid_workflow_digest(&format!("sha256:{}", "a".repeat(64))));
        assert!(!valid_workflow_digest(&"a".repeat(64)));
        assert!(!valid_workflow_digest(&format!(
            "sha256:{}",
            "A".repeat(64)
        )));
        assert!(!valid_workflow_digest(&format!(
            "sha256:{}",
            "a".repeat(63)
        )));
    }
}
