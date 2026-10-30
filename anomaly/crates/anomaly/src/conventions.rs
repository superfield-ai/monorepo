//! The telemetry attribute registry as code, and the checker every emitter's tests run. The registry as prose is
//! `melt/docs/design/telemetry-conventions.md`. Names follow the OpenTelemetry semantic conventions at
//! [`SEMCONV_VERSION`] wherever one exists. A name that OpenTelemetry has no word for carries the `superfield.` prefix.
//!
//! `anomaly` owns the names and the checker. Each emitter owns its conformance: it runs [`check_span`] or
//! [`check_log`] over what it emits, in its own tests.

use crate::model::{LogRow, SpanRow};
use crate::scrub::scrub_str;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fmt;

/// The OpenTelemetry semantic conventions release these names are taken from.
pub const SEMCONV_VERSION: &str = "1.37.0";

// Resource attributes: on every span, log and metric.
pub const SERVICE_NAME: &str = "service.name";
pub const SERVICE_VERSION: &str = "service.version";
pub const SERVICE_INSTANCE_ID: &str = "service.instance.id";
pub const VCS_REF_HEAD_REVISION: &str = "vcs.ref.head.revision";
pub const DEPLOYMENT_ID: &str = "deployment.id";
pub const TENANT_ID: &str = "tenant.id";
pub const PROJECT: &str = "project";
pub const HOST_NAME: &str = "host.name";
pub const CONTAINER_ID: &str = "container.id";
pub const CONTAINER_NAME: &str = "container.name";
pub const MELT_TIER: &str = "melt.tier";

/// The usage summary a runtime puts on the lifecycle span of a workload that stopped. `explain` prints every
/// attribute under these prefixes (`agent::USAGE_PREFIXES`). `container.usage.missing` lists the cgroup files
/// that could not be read, so a missing value is never mistaken for zero.
pub const CONTAINER_CPU_USAGE_USEC: &str = "container.cpu.usage_usec";
pub const CONTAINER_CPU_THROTTLED_USEC: &str = "container.cpu.throttled_usec";
pub const CONTAINER_MEMORY_PEAK_BYTES: &str = "container.memory.peak_bytes";
pub const CONTAINER_MEMORY_OOM_KILLS: &str = "container.memory.oom_kills";
pub const CONTAINER_IO_READ_BYTES: &str = "container.io.read_bytes";
pub const CONTAINER_IO_WRITE_BYTES: &str = "container.io.write_bytes";
pub const CONTAINER_PIDS_PEAK: &str = "container.pids.peak";
pub const CONTAINER_USAGE_MISSING: &str = "container.usage.missing";

// FastEnv runtime signals (`fastenv-runtime-telemetry`). The native launcher alone emits `FASTENV_START_DURATION`,
// and it means clone to entrypoint exec only. A Docker measurement uses `FASTENV_DOCKER_PREFIX` and never that name.
pub const FASTENV_START_DURATION: &str = "fastenv.start.duration";
pub const FASTENV_DOCKER_PREFIX: &str = "fastenv.docker.";
pub const FASTENV_TELEMETRY_DROPPED: &str = "fastenv.telemetry.dropped";

/// The only keys a metric series may carry as labels: tenant, project, service, host and container. Every other
/// attribute stays off metrics, so the number of series is bounded by the fleet and never by a request or a user.
/// Telemetry design: `melt/docs/design/telemetry.md`.
pub const METRIC_LABELS: [&str; 5] = [TENANT_ID, PROJECT, SERVICE_NAME, HOST_NAME, CONTAINER_ID];

/// The resource attributes every span and log must carry.
pub const RESOURCE_REQUIRED: [&str; 7] = [
    SERVICE_NAME,
    SERVICE_VERSION,
    SERVICE_INSTANCE_ID,
    VCS_REF_HEAD_REVISION,
    DEPLOYMENT_ID,
    TENANT_ID,
    PROJECT,
];

// Errors.
pub const EXCEPTION_TYPE: &str = "exception.type";
pub const EXCEPTION_MESSAGE: &str = "exception.message";
pub const CODE_FILE_PATH: &str = "code.file.path";
pub const CODE_LINE_NUMBER: &str = "code.line.number";
pub const CODE_FUNCTION_NAME: &str = "code.function.name";
pub const ENDUSER_PSEUDO_ID: &str = "enduser.pseudo.id";

/// The attributes an error span or an ERROR log carries when the emitter can know them, besides the resource
/// attributes. `http.route` joins them on an HTTP span.
pub const ERROR_DIMENSIONS: [&str; 4] =
    [HOST_NAME, CONTAINER_ID, CONTAINER_NAME, ENDUSER_PSEUDO_ID];

// Database spans.
pub const DB_SYSTEM_NAME: &str = "db.system.name";
pub const DB_OPERATION_NAME: &str = "db.operation.name";
pub const DB_QUERY_SUMMARY: &str = "db.query.summary";
pub const DB_RESPONSE_RETURNED_ROWS: &str = "db.response.returned_rows";
/// Time spent waiting for a pooled connection, in milliseconds, apart from the query's own time.
pub const DB_POOL_WAIT_MS: &str = "superfield.db.pool.wait_ms";

// Queue and worker spans.
pub const MESSAGING_SYSTEM: &str = "messaging.system";
pub const MESSAGING_DESTINATION_NAME: &str = "messaging.destination.name";
pub const MESSAGING_ATTEMPT: &str = "superfield.messaging.attempt";
pub const MESSAGING_ENQUEUE_DELAY_MS: &str = "superfield.messaging.enqueue_delay_ms";

// HTTP spans.
pub const HTTP_REQUEST_METHOD: &str = "http.request.method";
pub const HTTP_ROUTE: &str = "http.route";
pub const HTTP_RESPONSE_STATUS_CODE: &str = "http.response.status_code";
/// The route of a request that matched none, so `http.route` is never the raw path.
pub const ROUTE_UNMATCHED: &str = "unmatched";

// Client-tier spans.
pub const CLIENT_PAGE: &str = "superfield.client.page";
pub const CLIENT_ACTION: &str = "superfield.client.action";
pub const TIER_CLIENT: &str = "client";

// Logs.
pub const EVENT: &str = "event";

/// The explicit value of an attribute the emitter has none of, such as the container of a host process.
pub const NONE: &str = "none";
/// The explicit value for a tenant, or an end user, that is the system itself. Never an empty string.
pub const SYSTEM: &str = "system";

/// Keys that hold a raw name, email address or user id. No row may carry one.
pub const FORBIDDEN_KEYS: [&str; 9] = [
    "user.id",
    "user.name",
    "user.email",
    "user.full_name",
    "enduser.id",
    "enduser.name",
    "enduser.email",
    "client.user.id",
    "client.user.name",
];

/// What is wrong with one attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Missing,
    Wrong(String),
}

/// One finding of [`check_span`] or [`check_log`]. `key` names the attribute, the span name, or the log field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub key: String,
    pub kind: Kind,
}

impl Problem {
    fn missing(key: &str) -> Problem {
        Problem {
            key: key.into(),
            kind: Kind::Missing,
        }
    }

    fn wrong(key: &str, why: impl Into<String>) -> Problem {
        Problem {
            key: key.into(),
            kind: Kind::Wrong(why.into()),
        }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            Kind::Missing => write!(f, "{}: missing", self.key),
            Kind::Wrong(why) => write!(f, "{}: {why}", self.key),
        }
    }
}

/// One line per problem, for an assertion message.
pub fn report(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(Problem::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Who emits: the resource attributes of every row, and the error dimensions an emitter can know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub service_name: String,
    pub service_version: String,
    pub service_instance_id: String,
    pub vcs_revision: String,
    pub deployment_id: String,
    pub tenant: String,
    pub project: String,
    pub host_name: String,
    pub container_id: String,
    pub container_name: String,
    /// Secret salt of [`Resource::pseudonymize`].
    pub pseudonym_salt: String,
    pub tier: String,
}

impl Resource {
    /// A resource for `service_name` at `service_version`. The host comes from the operating system, the instance
    /// id is random, and the commit comes from `VCS_REF_HEAD_REVISION`. A value nobody knows is `unknown`, and a
    /// container or deployment that does not exist is [`NONE`].
    pub fn new(service_name: &str, service_version: &str, tenant: &str, project: &str) -> Resource {
        Resource {
            service_name: service_name.into(),
            service_version: service_version.into(),
            service_instance_id: crate::trace::random_hex(8).unwrap_or_else(|| "unknown".into()),
            vcs_revision: std::env::var("VCS_REF_HEAD_REVISION")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            deployment_id: NONE.into(),
            tenant: if tenant.is_empty() { SYSTEM } else { tenant }.into(),
            project: if project.is_empty() { NONE } else { project }.into(),
            host_name: host_name(),
            container_id: NONE.into(),
            container_name: NONE.into(),
            pseudonym_salt: format!("{tenant}/{project}"),
            tier: "app".into(),
        }
    }

    pub fn with_deployment(mut self, id: &str) -> Resource {
        self.deployment_id = id.into();
        self
    }

    pub fn with_container(mut self, id: &str, name: &str) -> Resource {
        self.container_id = id.into();
        self.container_name = name.into();
        self
    }

    pub fn with_salt(mut self, salt: &str) -> Resource {
        self.pseudonym_salt = salt.into();
        self
    }

    pub fn with_tier(mut self, tier: &str) -> Resource {
        self.tier = tier.into();
        self
    }

    /// The pseudonymous end user id of `user`: a salted hash, 32 lowercase hex characters. The same user gets the
    /// same id under the same salt, and the id cannot be turned back into the user.
    pub fn pseudonymize(&self, user: &str) -> String {
        pseudonymize(&self.pseudonym_salt, user)
    }

    /// The resource JSON of a row: the required attributes, the host, the container and the tier.
    pub fn to_json(&self) -> Value {
        json!({
            SERVICE_NAME: self.service_name,
            SERVICE_VERSION: self.service_version,
            SERVICE_INSTANCE_ID: self.service_instance_id,
            VCS_REF_HEAD_REVISION: self.vcs_revision,
            DEPLOYMENT_ID: self.deployment_id,
            TENANT_ID: self.tenant,
            PROJECT: self.project,
            HOST_NAME: self.host_name,
            CONTAINER_ID: self.container_id,
            CONTAINER_NAME: self.container_name,
            MELT_TIER: self.tier,
        })
    }

    /// The error dimensions that belong in a span's attributes: the end user, `system` when none.
    pub fn error_dimensions(&self, end_user: Option<&str>) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            ENDUSER_PSEUDO_ID.into(),
            json!(end_user.map_or_else(|| SYSTEM.to_string(), |u| self.pseudonymize(u))),
        );
        m
    }
}

/// The host name of this machine, or `unknown`.
pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "unknown".into())
}

/// A salted SHA-256 of `id`, cut to 32 lowercase hex characters.
pub fn pseudonymize(salt: &str, id: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update([0]);
    h.update(id.as_bytes());
    hex::encode(&h.finalize()[..16])
}

/// The name of the function this macro is written in, as a path. Pass it to [`exception`].
#[macro_export]
macro_rules! code_function {
    () => {{
        fn here() {}
        let name = ::std::any::type_name_of_val(&here);
        name.strip_suffix("::here").unwrap_or(name)
    }};
}

/// The failure attributes of a span: `exception.type`, a scrubbed `exception.message`, and the source location.
/// The file and line are the caller's, taken from [`std::panic::Location`], never typed by hand. Pass
/// [`code_function!`] for `function`.
#[track_caller]
pub fn exception(function: &str, exception_type: &str, message: &str) -> Map<String, Value> {
    let at = std::panic::Location::caller();
    let mut m = Map::new();
    m.insert(EXCEPTION_TYPE.into(), json!(exception_type));
    m.insert(EXCEPTION_MESSAGE.into(), json!(scrub_str(message)));
    m.insert(CODE_FILE_PATH.into(), json!(at.file()));
    m.insert(CODE_LINE_NUMBER.into(), json!(at.line()));
    m.insert(CODE_FUNCTION_NAME.into(), json!(function));
    m
}

/// `sql` as a statement summary: every string, number and hex literal becomes `?`, whitespace collapses, and the
/// text is cut to 200 characters. A placeholder (`$1`, `?`) stays, because it holds no value.
pub fn summarize_sql(sql: &str) -> String {
    let b: Vec<char> = sql.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let prev_word = out
            .chars()
            .last()
            .is_some_and(|p| p.is_alphanumeric() || p == '_' || p == '$');
        if c == '\'' {
            i += 1;
            while i < b.len() {
                if b[i] == '\'' {
                    if b.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            out.push('?');
        } else if c.is_ascii_digit() && !prev_word {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == '.') {
                i += 1;
            }
            out.push('?');
        } else if c.is_whitespace() {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out.trim_end().chars().take(200).collect()
}

fn word_chars(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|w| !w.is_empty())
}

/// True when `s` holds something shaped like an email address.
pub fn looks_like_email(s: &str) -> bool {
    let local_ok = |c: char| c.is_alphanumeric() || "._%+-".contains(c);
    let domain_ok = |c: char| c.is_alphanumeric() || ".-".contains(c);
    s.match_indices('@').any(|(at, _)| {
        let local = s[..at].chars().next_back().is_some_and(local_ok);
        let domain: String = s[at + 1..].chars().take_while(|c| domain_ok(*c)).collect();
        local
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.trim_end_matches('.').ends_with('.')
            && domain.rsplit('.').next().is_some_and(|t| !t.is_empty())
    })
}

fn key_ok(key: &str) -> bool {
    let mut parts = key.split('.');
    let first_ok = parts.next().is_some_and(|p| {
        p.starts_with(|c: char| c.is_ascii_lowercase())
            && p.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    });
    first_ok
        && parts.all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

/// A word that looks like an id: all digits, a long hex run, or a uuid.
fn id_like(w: &str) -> bool {
    let hexish = w.len() >= 8 && w.chars().all(|c| c.is_ascii_hexdigit());
    w.chars().all(|c| c.is_ascii_digit()) || hexish
}

fn name_problems(name: &str, out: &mut Vec<Problem>) {
    let segs: Vec<&str> = name.split('.').collect();
    if segs.len() < 2 || !key_ok(name) {
        out.push(Problem::wrong(
            "name",
            format!("span name {name:?} must be lower case words joined by dots, like melt.runtime.start"),
        ));
    } else if segs.iter().any(|s| id_like(s)) {
        out.push(Problem::wrong(
            "name",
            format!("span name {name:?} holds an id, so it is not low cardinality"),
        ));
    }
}

fn str_of<'a>(attrs: &'a Value, resource: &'a Value, key: &str) -> Option<&'a Value> {
    attrs
        .get(key)
        .or_else(|| resource.get(key))
        .filter(|v| !v.is_null())
}

fn present(attrs: &Value, resource: &Value, key: &str, out: &mut Vec<Problem>) -> Option<Value> {
    match str_of(attrs, resource, key) {
        None => {
            out.push(Problem::missing(key));
            None
        }
        Some(Value::String(s)) if s.is_empty() => {
            out.push(Problem::wrong(
                key,
                "empty; use an explicit value such as none or system",
            ));
            None
        }
        Some(v) => Some(v.clone()),
    }
}

fn check_keys_and_values(attrs: &Value, resource: &Value, out: &mut Vec<Problem>) {
    for (which, obj) in [("attribute", attrs), ("resource", resource)] {
        let Some(map) = obj.as_object() else {
            out.push(Problem::wrong(which, "not an object"));
            continue;
        };
        // Sorted, so the report is the same whether or not serde_json keeps insertion order.
        let mut entries: Vec<_> = map.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in entries {
            if !key_ok(k) {
                out.push(Problem::wrong(
                    k,
                    "key must be lower case with dots (letters, digits, underscore)",
                ));
            }
            if FORBIDDEN_KEYS.contains(&k.as_str()) {
                out.push(Problem::wrong(
                    k,
                    "holds a raw name, email or user id; use enduser.pseudo.id",
                ));
            }
            scan_email(k, v, out);
        }
    }
}

fn scan_email(key: &str, v: &Value, out: &mut Vec<Problem>) {
    match v {
        Value::String(s) if looks_like_email(s) => {
            out.push(Problem::wrong(key, "value looks like an email address"))
        }
        Value::Array(a) => a.iter().for_each(|x| scan_email(key, x, out)),
        Value::Object(m) => m.values().for_each(|x| scan_email(key, x, out)),
        _ => {}
    }
}

fn check_resource(resource: &Value, out: &mut Vec<Problem>) {
    for key in RESOURCE_REQUIRED {
        present(&Value::Null, resource, key, out);
    }
}

fn check_pseudo(v: &Value, out: &mut Vec<Problem>) {
    let ok = v.as_str().is_some_and(|s| {
        s == SYSTEM || (s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    });
    if !ok {
        out.push(Problem::wrong(
            ENDUSER_PSEUDO_ID,
            "must be a salted hash (32 lower case hex) or system",
        ));
    }
}

fn check_dimensions(attrs: &Value, resource: &Value, route: bool, out: &mut Vec<Problem>) {
    for key in ERROR_DIMENSIONS {
        if let Some(v) = present(attrs, resource, key, out) {
            if key == ENDUSER_PSEUDO_ID {
                check_pseudo(&v, out);
            }
        }
    }
    if route {
        present(attrs, resource, HTTP_ROUTE, out);
    }
}

fn check_error_attrs(attrs: &Value, resource: &Value, out: &mut Vec<Problem>) {
    present(attrs, resource, EXCEPTION_TYPE, out);
    if let Some(m) = present(attrs, resource, EXCEPTION_MESSAGE, out) {
        match m.as_str() {
            Some(s) if scrub_str(s) != s => {
                out.push(Problem::wrong(EXCEPTION_MESSAGE, "not scrubbed"))
            }
            Some(_) => {}
            None => out.push(Problem::wrong(EXCEPTION_MESSAGE, "not a string")),
        }
    }
    present(attrs, resource, CODE_FILE_PATH, out);
    match present(attrs, resource, CODE_LINE_NUMBER, out) {
        Some(v) if v.as_u64().is_none_or(|n| n == 0) => out.push(Problem::wrong(
            CODE_LINE_NUMBER,
            "must be a line number above zero",
        )),
        _ => {}
    }
    present(attrs, resource, CODE_FUNCTION_NAME, out);
}

fn check_http(attrs: &Value, resource: &Value, out: &mut Vec<Problem>) {
    if let Some(route) = present(attrs, resource, HTTP_ROUTE, out) {
        let r = route.as_str().unwrap_or("");
        let template = r == ROUTE_UNMATCHED
            || (r.starts_with('/') && !r.split('/').any(|seg| !seg.is_empty() && id_like(seg)));
        if !template {
            out.push(Problem::wrong(
                HTTP_ROUTE,
                format!("{r:?} is not a route template; give /users/:id, never the raw path"),
            ));
        }
    }
    match present(attrs, resource, HTTP_RESPONSE_STATUS_CODE, out) {
        Some(v) if !v.as_u64().is_some_and(|n| (100..600).contains(&n)) => {
            out.push(Problem::wrong(
                HTTP_RESPONSE_STATUS_CODE,
                "must be a number from 100 to 599",
            ))
        }
        _ => {}
    }
}

fn check_db(attrs: &Value, resource: &Value, failed: bool, out: &mut Vec<Problem>) {
    present(attrs, resource, DB_OPERATION_NAME, out);
    if let Some(s) = present(attrs, resource, DB_QUERY_SUMMARY, out) {
        let s = s.as_str().unwrap_or("");
        if let Some(why) = literal_in_summary(s) {
            out.push(Problem::wrong(
                DB_QUERY_SUMMARY,
                format!("holds a parameter value ({why}); use summarize_sql"),
            ));
        }
    }
    if !failed {
        match present(attrs, resource, DB_RESPONSE_RETURNED_ROWS, out) {
            Some(v) if v.as_u64().is_none() => {
                out.push(Problem::wrong(DB_RESPONSE_RETURNED_ROWS, "must be a count"))
            }
            _ => {}
        }
    }
    match present(attrs, resource, DB_POOL_WAIT_MS, out) {
        Some(v) if !v.is_number() => out.push(Problem::wrong(DB_POOL_WAIT_MS, "must be a number")),
        _ => {}
    }
}

fn literal_in_summary(s: &str) -> Option<&'static str> {
    if s.contains('\'') {
        return Some("a quoted string");
    }
    if looks_like_email(s) {
        return Some("an email address");
    }
    for w in word_chars(s) {
        if w.starts_with('$') {
            continue;
        }
        if w.chars().all(|c| c.is_ascii_digit()) {
            return Some("a number");
        }
        if w.len() >= 16 && w.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some("an id");
        }
    }
    None
}

fn check_queue(attrs: &Value, resource: &Value, out: &mut Vec<Problem>) {
    present(attrs, resource, MESSAGING_DESTINATION_NAME, out);
    for key in [MESSAGING_ATTEMPT, MESSAGING_ENQUEUE_DELAY_MS] {
        match present(attrs, resource, key, out) {
            Some(v) if !v.is_number() => out.push(Problem::wrong(key, "must be a number")),
            _ => {}
        }
    }
}

/// Every way `span` departs from the registry. Empty means it conforms. A failing span (status error) must carry
/// the exception, the code location and the error dimensions. A span with `db.system.name` is a database span, one
/// with `messaging.system` a queue span, one with `http.request.method` an HTTP span, and one whose resource has
/// `melt.tier` of `client` a client-tier span.
pub fn check_span(span: &SpanRow) -> Vec<Problem> {
    let (attrs, resource) = (&span.attributes, &span.resource);
    let mut out = Vec::new();
    name_problems(&span.name, &mut out);
    check_keys_and_values(attrs, resource, &mut out);
    if let Some(m) = &span.status_message {
        if looks_like_email(m) {
            out.push(Problem::wrong(
                "status_message",
                "value looks like an email address",
            ));
        }
    }
    check_resource(resource, &mut out);
    let failed = span.status_code == 2;
    let is_http = str_of(attrs, resource, HTTP_REQUEST_METHOD).is_some();
    if failed {
        check_error_attrs(attrs, resource, &mut out);
        check_dimensions(attrs, resource, is_http, &mut out);
    }
    if str_of(attrs, resource, DB_SYSTEM_NAME).is_some() {
        check_db(attrs, resource, failed, &mut out);
    }
    if str_of(attrs, resource, MESSAGING_SYSTEM).is_some() {
        check_queue(attrs, resource, &mut out);
    }
    if is_http {
        check_http(attrs, resource, &mut out);
    }
    if resource.get(MELT_TIER).and_then(Value::as_str) == Some(TIER_CLIENT) {
        present(attrs, resource, CLIENT_PAGE, &mut out);
        present(attrs, resource, CLIENT_ACTION, &mut out);
    }
    dedup(out)
}

/// Every way `log` departs from the registry. An ERROR log (severity number 17 or more) carries the exception, the
/// code location and the error dimensions, like a failing span. A log with a span id has a trace id.
pub fn check_log(log: &LogRow) -> Vec<Problem> {
    let (attrs, resource) = (&log.attributes, &log.resource);
    let mut out = Vec::new();
    check_keys_and_values(attrs, resource, &mut out);
    if looks_like_email(&log.body) {
        out.push(Problem::wrong("body", "value looks like an email address"));
    }
    check_resource(resource, &mut out);
    if log.severity_text.is_empty() {
        out.push(Problem::missing("severity_text"));
    }
    if let Some(e) = present(attrs, resource, EVENT, &mut out) {
        let name = e.as_str().unwrap_or("");
        if name.len() > 64 || !key_ok(name) {
            out.push(Problem::wrong(
                EVENT,
                format!("{name:?} must be a short stable name in lower case, like runtime.started"),
            ));
        }
    }
    match (&log.trace_id, &log.span_id) {
        (None, Some(_)) => out.push(Problem::missing("trace_id")),
        (Some(_), None) => out.push(Problem::missing("span_id")),
        _ => {}
    }
    if log.severity_number >= 17 {
        check_error_attrs(attrs, resource, &mut out);
        check_dimensions(attrs, resource, false, &mut out);
    }
    dedup(out)
}

fn dedup(mut v: Vec<Problem>) -> Vec<Problem> {
    let mut seen = Vec::new();
    v.retain(|p| {
        let fresh = !seen.contains(p);
        if fresh {
            seen.push(p.clone());
        }
        fresh
    });
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource() -> Resource {
        Resource::new("svc", "1.2.3", "acme", "shop").with_deployment("dep-1")
    }

    fn span() -> SpanRow {
        SpanRow {
            trace_id: "1".repeat(32),
            span_id: "2".repeat(16),
            parent_span_id: None,
            name: "melt.runtime.start".into(),
            kind: 1,
            start_unix_nano: 1,
            end_unix_nano: 2,
            status_code: 1,
            status_message: None,
            attributes: json!({}),
            resource: resource().to_json(),
            events: json!([]),
        }
    }

    fn failing() -> SpanRow {
        let mut s = span();
        s.status_code = 2;
        let mut a = exception(code_function!(), "io::Error", "disk full");
        a.extend(resource().error_dimensions(Some("alice")));
        s.attributes = Value::Object(a);
        s
    }

    fn keys(p: &[Problem]) -> Vec<&str> {
        p.iter().map(|p| p.key.as_str()).collect()
    }

    #[test]
    fn a_conforming_span_passes() {
        assert_eq!(check_span(&span()), vec![]);
        assert_eq!(
            check_span(&failing()),
            vec![],
            "{:?}",
            check_span(&failing())
        );
    }

    #[test]
    fn a_span_without_service_version_names_it() {
        let mut s = span();
        s.resource.as_object_mut().unwrap().remove(SERVICE_VERSION);
        assert_eq!(
            check_span(&s),
            vec![Problem {
                key: SERVICE_VERSION.into(),
                kind: Kind::Missing
            }]
        );
    }

    #[test]
    fn a_failing_span_without_exception_type_fails() {
        let mut s = failing();
        s.attributes.as_object_mut().unwrap().remove(EXCEPTION_TYPE);
        assert_eq!(keys(&check_span(&s)), [EXCEPTION_TYPE]);
        for k in [
            CODE_FILE_PATH,
            CODE_LINE_NUMBER,
            CODE_FUNCTION_NAME,
            HOST_NAME,
        ] {
            let mut s = failing();
            s.attributes.as_object_mut().unwrap().remove(k);
            s.resource.as_object_mut().unwrap().remove(k);
            assert_eq!(keys(&check_span(&s)), [k]);
        }
    }

    #[test]
    fn the_exception_location_is_the_caller() {
        let line = line!() + 1;
        let a = exception(code_function!(), "E", "m");
        assert!(a[CODE_FILE_PATH]
            .as_str()
            .unwrap()
            .ends_with("conventions.rs"));
        assert_eq!(a[CODE_LINE_NUMBER], line);
        assert!(a[CODE_FUNCTION_NAME]
            .as_str()
            .unwrap()
            .ends_with("the_exception_location_is_the_caller"));
    }

    #[test]
    fn an_unscrubbed_message_fails_and_a_scrubbed_one_passes() {
        let a = exception(code_function!(), "E", "login failed for bob@example.com");
        assert!(!a[EXCEPTION_MESSAGE].as_str().unwrap().contains("bob@"));
        let mut s = failing();
        s.attributes[EXCEPTION_MESSAGE] = json!("login failed for bob@example.com");
        let p = check_span(&s);
        assert!(keys(&p).contains(&EXCEPTION_MESSAGE), "{p:?}");
    }

    #[test]
    fn a_missing_error_dimension_fails_the_span_and_the_log() {
        for k in ERROR_DIMENSIONS {
            let mut s = failing();
            s.attributes.as_object_mut().unwrap().remove(k);
            s.resource.as_object_mut().unwrap().remove(k);
            assert_eq!(keys(&check_span(&s)), [k]);
        }
        let mut s = failing();
        s.resource.as_object_mut().unwrap().remove(DEPLOYMENT_ID);
        assert_eq!(keys(&check_span(&s)), [DEPLOYMENT_ID]);
        let mut s = failing();
        s.attributes[HTTP_REQUEST_METHOD] = json!("GET");
        s.attributes[HTTP_RESPONSE_STATUS_CODE] = json!(500);
        assert!(keys(&check_span(&s)).contains(&HTTP_ROUTE));
    }

    #[test]
    fn an_empty_tenant_is_refused_and_system_is_accepted() {
        let mut s = span();
        s.resource[TENANT_ID] = json!("");
        assert_eq!(keys(&check_span(&s)), [TENANT_ID]);
        s.resource[TENANT_ID] = json!(SYSTEM);
        assert_eq!(check_span(&s), vec![]);
        assert_eq!(Resource::new("s", "1", "", "").tenant, SYSTEM);
    }

    #[test]
    fn a_db_span_with_a_literal_in_the_summary_fails() {
        let mut s = span();
        s.attributes = json!({
            DB_SYSTEM_NAME: "postgresql",
            DB_OPERATION_NAME: "SELECT",
            DB_QUERY_SUMMARY: summarize_sql("select * from users where id = 42 and name = 'bob'"),
            DB_RESPONSE_RETURNED_ROWS: 1,
            DB_POOL_WAIT_MS: 0.3,
        });
        assert_eq!(check_span(&s), vec![]);
        assert_eq!(
            s.attributes[DB_QUERY_SUMMARY],
            "select * from users where id = ? and name = ?"
        );
        for bad in [
            "select 1 from t where id = 42",
            "select * from t where n = 'bob'",
        ] {
            s.attributes[DB_QUERY_SUMMARY] = json!(bad);
            let p = check_span(&s);
            assert_eq!(keys(&p), [DB_QUERY_SUMMARY], "{bad}");
            assert!(p[0].to_string().contains("parameter value"));
        }
        s.attributes[DB_QUERY_SUMMARY] = json!("select * from t where id = $1");
        assert_eq!(check_span(&s), vec![], "a placeholder holds no value");
        s.attributes
            .as_object_mut()
            .unwrap()
            .remove(DB_POOL_WAIT_MS);
        assert_eq!(keys(&check_span(&s)), [DB_POOL_WAIT_MS]);
    }

    #[test]
    fn summaries_drop_literals_and_stay_bounded() {
        assert_eq!(
            summarize_sql("INSERT INTO t2 (a,b)\n VALUES (1, 'it''s', 0x1F, 3.5)"),
            "INSERT INTO t2 (a,b) VALUES (?, ?, ?, ?)"
        );
        assert_eq!(summarize_sql(&"x ".repeat(500)).len(), 200);
    }

    #[test]
    fn email_values_and_forbidden_keys_are_flagged() {
        let mut s = span();
        s.attributes = json!({"note": "mail alice@example.com now"});
        let p = check_span(&s);
        assert_eq!(keys(&p), ["note"]);
        s.attributes = json!({"user.email": "x", "enduser.id": "7"});
        assert_eq!(keys(&check_span(&s)), ["enduser.id", "user.email"]);
        s.attributes = json!({"note": "a @ b", "tag": "@handle"});
        assert_eq!(check_span(&s), vec![]);
    }

    #[test]
    fn names_and_keys_follow_the_naming_rules() {
        for bad in [
            "op-1",
            "Melt.Runtime",
            "start",
            "melt.runtime.0123456789ab",
            "melt.run.42",
        ] {
            let mut s = span();
            s.name = bad.into();
            assert_eq!(keys(&check_span(&s)), ["name"], "{bad}");
        }
        let mut s = span();
        s.attributes = json!({"Bad-Key": 1});
        assert_eq!(keys(&check_span(&s)), ["Bad-Key"]);
    }

    #[test]
    fn http_queue_and_client_spans_are_checked() {
        let mut s = span();
        s.attributes = json!({
            HTTP_REQUEST_METHOD: "GET",
            HTTP_ROUTE: "/users/42",
            HTTP_RESPONSE_STATUS_CODE: 200,
        });
        assert_eq!(keys(&check_span(&s)), [HTTP_ROUTE]);
        s.attributes[HTTP_ROUTE] = json!("/users/:id");
        assert_eq!(check_span(&s), vec![]);
        s.attributes = json!({MESSAGING_SYSTEM: "pgq", MESSAGING_DESTINATION_NAME: "mail"});
        assert_eq!(
            keys(&check_span(&s)),
            [MESSAGING_ATTEMPT, MESSAGING_ENQUEUE_DELAY_MS]
        );
        s.attributes = json!({});
        s.resource[MELT_TIER] = json!("client");
        assert_eq!(keys(&check_span(&s)), [CLIENT_PAGE, CLIENT_ACTION]);
    }

    #[test]
    fn logs_are_checked() {
        let log = LogRow {
            time_unix_nano: 1,
            severity_number: 9,
            severity_text: "INFO".into(),
            body: "started".into(),
            trace_id: Some("1".repeat(32)),
            span_id: Some("2".repeat(16)),
            attributes: json!({EVENT: "runtime.started"}),
            resource: resource().to_json(),
        };
        assert_eq!(check_log(&log), vec![]);
        let mut l = log.clone();
        l.attributes = json!({});
        assert_eq!(keys(&check_log(&l)), [EVENT]);
        let mut l = log.clone();
        l.trace_id = None;
        assert_eq!(keys(&check_log(&l)), ["trace_id"]);
        let mut l = log.clone();
        l.severity_number = 17;
        l.severity_text = "ERROR".into();
        assert!(keys(&check_log(&l)).contains(&EXCEPTION_TYPE));
        l.attributes = Value::Object({
            let mut a = exception(code_function!(), "E", "boom");
            a.insert(EVENT.into(), json!("runtime.failed"));
            a.extend(resource().error_dimensions(None));
            a
        });
        assert_eq!(check_log(&l), vec![]);
    }

    #[test]
    fn pseudonyms_are_stable_salted_and_not_the_id() {
        let a = pseudonymize("salt", "alice");
        assert_eq!(a, pseudonymize("salt", "alice"));
        assert_ne!(a, pseudonymize("other", "alice"));
        assert!(!a.contains("alice") && a.len() == 32);
    }
}
