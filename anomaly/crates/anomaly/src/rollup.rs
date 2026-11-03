//! The error rollup: one row per minute, error fingerprint, and dimension combination.
//!
//! The receiver's store updates the rollup in the same transaction that writes a span or a log, so a question
//! about errors ([`query::RollupQuery::top`](crate::query::RollupQuery::top)) reads rollup rows and never scans raw
//! spans. What is rolled up: a span with error status or an `exception` event, and a log with severity ERROR or
//! above. The fingerprint is [`analysis::fingerprint`](crate::analysis::fingerprint) over the normalized message, so a
//! number or an id in a message does not split one error into many.
//!
//! **Key.** The one-minute UTC bucket, the fingerprint, and the dimensions in [`DIMS`]: service, version,
//! deployment, host, container, tenant, project, route, error type, and the pseudonymous end user. The user is
//! `enduser.pseudo.id`, a salted hash made by the emitter. A value that looks like an email or a name is replaced
//! by `invalid`, so a rollup holds no raw personal data.
//!
//! **Value.** The count, first and last seen, the highest severity, up to [`MAX_EXAMPLES`] example ids, and the
//! distinct users, tenants and hosts as small exact sets. A set keeps at most [`SET_CAP`] + 1 members: the extra
//! member only says "at least [`SET_CAP`]".
//!
//! **Bound.** A bucket and fingerprint keep at most [`MAX_COMBOS`] dimension combinations. A further combination
//! merges into one `overflow` row of that tenant and `merged` counts how many were merged. The sets and the count
//! still absorb the merged row, so no occurrence is lost.
//!
//! **Retention.** Rollup rows are pruned with the raw rows they summarize, never earlier.
//! **Rebuild.** [`crate::store::Store::rebuild_rollups`] recomputes every row from the raw rows.

use crate::analysis::{fingerprint, normalize_message, FindingKind};
use crate::model::{LogRow, SpanRow, TENANT_KEY};
use crate::store::{Session, StoreError};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

/// Nanoseconds in one rollup bucket.
pub const BUCKET_NANOS: i64 = 60_000_000_000;
/// Distinct dimension combinations kept per bucket and fingerprint before the rest merge into one overflow row.
pub const MAX_COMBOS: usize = 64;
/// Members a distinct set reports exactly. A set holds one more, to say "at least".
pub const SET_CAP: usize = 256;
/// Example ids kept per row.
pub const MAX_EXAMPLES: usize = 3;
/// What the dimensions of an overflow row read as.
pub const OTHER: &str = "__other__";
/// The lowest severity number that is rolled up (OTLP ERROR).
pub const ERROR_SEVERITY: i16 = 17;
/// Longest dimension value kept, in characters.
pub const MAX_DIM: usize = 128;
/// Rows per page when a rebuild scans raw rows.
pub const REBUILD_PAGE: usize = 1000;

/// The dimension names, in storage order. `user` is the pseudonymous end user.
pub const DIMS: [&str; 10] = [
    "service",
    "version",
    "deployment",
    "host",
    "container",
    "tenant",
    "project",
    "route",
    "error_type",
    "user",
];
/// Index of `tenant` in [`DIMS`].
pub const TENANT_DIM: usize = 5;
/// Index of `host` in [`DIMS`].
const HOST_DIM: usize = 3;
/// Index of `user` in [`DIMS`].
const USER_DIM: usize = 9;

/// The columns of the dimensions, in [`DIMS`] order.
pub const DIM_COLUMNS: [&str; 10] = [
    "service",
    "version",
    "deployment",
    "host",
    "container",
    "tenant",
    "project",
    "route",
    "error_type",
    "enduser",
];

/// What one error span or log adds to the rollup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contribution {
    pub bucket_min: i64,
    pub fingerprint: String,
    /// The span name or `log`, and the normalized message. Already scrubbed.
    pub label: String,
    pub dims: [String; 10],
    pub count: i64,
    pub first_seen: i64,
    pub last_seen: i64,
    pub severity: i16,
    pub examples: Vec<String>,
    pub users: BTreeSet<String>,
    pub tenants: BTreeSet<String>,
    pub hosts: BTreeSet<String>,
}

impl Contribution {
    fn absorb(&mut self, other: Contribution) {
        self.count += other.count;
        self.first_seen = self.first_seen.min(other.first_seen);
        self.last_seen = self.last_seen.max(other.last_seen);
        self.severity = self.severity.max(other.severity);
        for e in other.examples {
            if self.examples.len() < MAX_EXAMPLES {
                self.examples.push(e);
            }
        }
        for (mine, theirs) in [
            (&mut self.users, other.users),
            (&mut self.tenants, other.tenants),
            (&mut self.hosts, other.hosts),
        ] {
            mine.extend(theirs);
            while mine.len() > SET_CAP + 1 {
                mine.pop_last();
            }
        }
    }
}

fn clean(value: &str) -> String {
    value.chars().filter(|c| *c != '\0').take(MAX_DIM).collect()
}

/// An end user id is a salted hash. Anything that reads like an email or a name is not kept.
fn clean_user(value: &str) -> String {
    if value.chars().any(|c| c == '@' || c.is_whitespace()) {
        return "invalid".into();
    }
    clean(value)
}

fn lookup(attributes: &Value, resource: &Value, key: &str) -> String {
    [attributes, resource]
        .iter()
        .find_map(|v| v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .map(clean)
        .unwrap_or_default()
}

fn tenant_of(resource: &Value) -> String {
    resource
        .get(TENANT_KEY)
        .and_then(Value::as_str)
        .map(clean)
        .unwrap_or_default()
}

fn dims_of(attributes: &Value, resource: &Value, error_type: String) -> [String; 10] {
    let user = lookup(attributes, resource, "enduser.pseudo.id");
    let user = if user == "system" {
        String::new()
    } else {
        clean_user(&user)
    };
    [
        lookup(attributes, resource, "service.name"),
        lookup(attributes, resource, "service.version"),
        lookup(attributes, resource, "deployment.id"),
        lookup(attributes, resource, "host.name"),
        lookup(attributes, resource, "container.id"),
        tenant_of(resource),
        lookup(attributes, resource, "project"),
        lookup(attributes, resource, "http.route"),
        error_type,
        user,
    ]
}

fn example(trace_id: Option<&str>, span_id: Option<&str>) -> Vec<String> {
    match (trace_id, span_id) {
        (Some(t), Some(s)) => vec![format!("{t}:{s}")],
        (Some(t), None) => vec![t.to_string()],
        _ => Vec::new(),
    }
}

fn contribution(
    time: i64,
    detail_name: &str,
    message: &str,
    severity: i16,
    dims: [String; 10],
    examples: Vec<String>,
) -> Contribution {
    let normalized = normalize_message(message);
    let fp = fingerprint(FindingKind::Error, &dims[0], detail_name, &normalized);
    let set = |v: &str| -> BTreeSet<String> {
        if v.is_empty() {
            BTreeSet::new()
        } else {
            BTreeSet::from([v.to_string()])
        }
    };
    Contribution {
        bucket_min: time.div_euclid(BUCKET_NANOS),
        fingerprint: fp,
        label: clean(&format!("{detail_name}: {normalized}")),
        count: 1,
        first_seen: time,
        last_seen: time,
        severity,
        examples,
        users: set(&dims[USER_DIM]),
        tenants: set(&dims[TENANT_DIM]),
        hosts: set(&dims[HOST_DIM]),
        dims,
    }
}

fn exception_event(span: &SpanRow) -> Option<&Value> {
    span.events
        .as_array()?
        .iter()
        .find(|e| e.get("name").and_then(Value::as_str) == Some("exception"))
}

/// A span counts as an error when its status is error or it carries an `exception` event.
pub fn is_error_span(span: &SpanRow) -> bool {
    span.status_code == 2 || exception_event(span).is_some()
}

/// The contribution of one span, or nothing when it is not an error.
pub fn from_span(span: &SpanRow) -> Option<Contribution> {
    if !is_error_span(span) {
        return None;
    }
    let event_attrs = exception_event(span).and_then(|e| e.get("attributes"));
    let from_event = |key: &str| {
        event_attrs
            .and_then(|a| a.get(key))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let message = span
        .status_message
        .as_deref()
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| from_event("exception.message"));
    let error_type = ["exception.type", "error.type"]
        .iter()
        .find_map(|k| {
            span.attributes
                .get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| from_event("exception.type"));
    let dims = dims_of(&span.attributes, &span.resource, clean(error_type));
    Some(contribution(
        span.end_unix_nano,
        &span.name,
        message,
        ERROR_SEVERITY,
        dims,
        example(Some(&span.trace_id), Some(&span.span_id)),
    ))
}

/// The contribution of one log, or nothing below ERROR.
pub fn from_log(log: &LogRow) -> Option<Contribution> {
    if log.severity_number < ERROR_SEVERITY {
        return None;
    }
    let error_type = ["exception.type", "error.type"]
        .iter()
        .find_map(|k| {
            log.attributes
                .get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let dims = dims_of(&log.attributes, &log.resource, clean(error_type));
    Some(contribution(
        log.time_unix_nano,
        "log",
        &log.body,
        log.severity_number,
        dims,
        example(log.trace_id.as_deref(), log.span_id.as_deref()),
    ))
}

/// Contributions of one batch, merged by key before they reach the database.
#[derive(Debug, Default)]
pub struct Pending {
    rows: BTreeMap<(i64, String, [String; 10]), Contribution>,
}

impl Pending {
    pub fn add(&mut self, c: Contribution) {
        match self
            .rows
            .entry((c.bucket_min, c.fingerprint.clone(), c.dims.clone()))
        {
            std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().absorb(c),
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(c);
            }
        }
    }

    pub fn add_span(&mut self, span: &SpanRow) {
        if let Some(c) = from_span(span) {
            self.add(c);
        }
    }

    pub fn add_log(&mut self, log: &LogRow) {
        if let Some(c) = from_log(log) {
            self.add(c);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Write every row. Runs inside the caller's transaction.
    pub fn flush(self, c: &mut dyn Session) -> Result<(), StoreError> {
        for contribution in self.rows.into_values() {
            upsert(c, &contribution)?;
        }
        Ok(())
    }
}

fn json_list<'a>(items: impl IntoIterator<Item = &'a String>) -> String {
    Value::Array(
        items
            .into_iter()
            .map(|s| Value::String(s.clone()))
            .collect(),
    )
    .to_string()
}

fn upsert(c: &mut dyn Session, k: &Contribution) -> Result<(), StoreError> {
    let bucket = k.bucket_min.to_string();
    let count = k.count.to_string();
    let first = k.first_seen.to_string();
    let last = k.last_seen.to_string();
    let severity = k.severity.to_string();
    let examples = json_list(&k.examples);
    let users = json_list(&k.users);
    let tenants = json_list(&k.tenants);
    let hosts = json_list(&k.hosts);
    let run = |c: &mut dyn Session, dims: &[String; 10], overflow: bool| {
        let (flag, merged) = if overflow {
            ("true", "1")
        } else {
            ("false", "0")
        };
        let mut params: Vec<Option<&str>> = vec![Some(&bucket), Some(&k.fingerprint)];
        params.extend(dims.iter().map(|d| Some(d.as_str())));
        params.extend([
            Some(k.label.as_str()),
            Some(&count),
            Some(&first),
            Some(&last),
            Some(&severity),
            Some(&examples),
            Some(&users),
            Some(&tenants),
            Some(&hosts),
            Some(flag),
            Some(merged),
        ]);
        c.execute_params(upsert_sql(), &params)
    };
    if run(c, &k.dims, false)? > 0 {
        return Ok(());
    }
    // The bucket already holds MAX_COMBOS other combinations: merge into the overflow row of this tenant.
    let mut other: [String; 10] = std::array::from_fn(|_| OTHER.to_string());
    other[TENANT_DIM] = k.dims[TENANT_DIM].clone();
    run(c, &other, true)?;
    Ok(())
}

fn set_merge(column: &str) -> String {
    format!(
        "(select coalesce(jsonb_agg(v order by v), '[]'::jsonb) from (select distinct v from jsonb_array_elements_text(r.{column} || excluded.{column}) as t(v) order by v limit {}) as u)",
        SET_CAP + 1
    )
}

/// The upsert of one rollup row. Parameters: `$1` bucket, `$2` fingerprint, `$3..$12` the dimensions in
/// [`DIMS`] order, `$13` label, `$14` count, `$15` first seen, `$16` last seen, `$17` severity, `$18` examples,
/// `$19` users, `$20` tenants, `$21` hosts, `$22` overflow, `$23` merged. It inserts when the key exists, the
/// bucket has fewer than [`MAX_COMBOS`] combinations, or the row is the overflow row. It affects no row when the
/// bucket is full and the key is new: the caller then writes the overflow row.
pub fn upsert_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        let same = DIM_COLUMNS
            .iter()
            .enumerate()
            .map(|(i, col)| format!("x.{col} = ${}", i + 3))
            .collect::<Vec<_>>()
            .join(" and ");
        let key = DIM_COLUMNS.join(", ");
        format!(
            "insert into episodes.error_rollups as r (bucket_min, fingerprint, {key}, label, count, first_seen, last_seen, severity, examples, users, tenants, hosts, overflow, merged) \
select $1::bigint, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14::bigint, $15::bigint, $16::bigint, $17::smallint, $18::jsonb, $19::jsonb, $20::jsonb, $21::jsonb, $22::boolean, $23::bigint \
where $22::boolean \
or exists (select 1 from episodes.error_rollups x where x.bucket_min = $1::bigint and x.fingerprint = $2 and not x.overflow and {same}) \
or (select count(*) from episodes.error_rollups x where x.bucket_min = $1::bigint and x.fingerprint = $2 and not x.overflow) < {MAX_COMBOS} \
on conflict (bucket_min, fingerprint, overflow, {key}) do update set \
count = r.count + excluded.count, \
first_seen = least(r.first_seen, excluded.first_seen), \
last_seen = greatest(r.last_seen, excluded.last_seen), \
severity = greatest(r.severity, excluded.severity), \
merged = r.merged + excluded.merged, \
examples = (select coalesce(jsonb_agg(e order by o), '[]'::jsonb) from (select e, o from jsonb_array_elements(r.examples || excluded.examples) with ordinality as t(e, o) order by o limit {MAX_EXAMPLES}) as u), \
users = {users}, tenants = {tenants}, hosts = {hosts}",
            users = set_merge("users"),
            tenants = set_merge("tenants"),
            hosts = set_merge("hosts"),
        )
    })
}

/// Delete every rollup row. A rebuild starts here.
pub const CLEAR_SQL: &str = "delete from episodes.error_rollups";
/// Delete rollup buckets older than `$1` (a minute number) for every tenant.
pub const PRUNE_SQL: &str = "delete from episodes.error_rollups where bucket_min < $1::bigint";
/// Delete one tenant's rollup buckets older than `$2`. `$1` is the tenant.
pub const PRUNE_TENANT_SQL: &str =
    "delete from episodes.error_rollups where tenant = $1 and bucket_min < $2::bigint";

/// The raw error spans after the key `($1, $2, $3)` in `(tenant, trace_id, span_id)` order, the order of the
/// primary key, `$4` at most. Columns are those of the trace query's span select, then the row's tenant. The
/// tenant is part of the key because two tenants may hold the same trace and span ids.
pub const REBUILD_SPANS_SQL: &str = "select trace_id, span_id, parent_span_id, name, kind::text, start_unix_nano::text, end_unix_nano::text, status_code::text, status_message, attributes::text, resource::text, events::text, tenant from episodes.spans where (tenant, trace_id, span_id) > ($1, $2, $3) and (status_code = 2 or events @> '[{\"name\": \"exception\"}]'::jsonb) order by tenant, trace_id, span_id limit $4::bigint";
/// The raw ERROR or higher logs after id `$1`, `$2` at most. The id comes first, then the trace query's log columns.
pub const REBUILD_LOGS_SQL: &str = "select id::text, time_unix_nano::text, severity_number::text, severity_text, body, trace_id, span_id, attributes::text, resource::text from episodes.logs where id > $1::bigint and severity_number >= 17 order by id limit $2::bigint";

/// Rows a rebuild read and rollup rows it touched.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rebuilt {
    pub spans: usize,
    pub logs: usize,
}

/// Recompute every rollup row from the raw rows, inside the caller's transaction.
pub fn rebuild(c: &mut dyn Session) -> Result<Rebuilt, StoreError> {
    use crate::query::{parse_log_at, parse_span};
    c.execute_params(CLEAR_SQL, &[])?;
    let mut out = Rebuilt::default();
    let limit = REBUILD_PAGE.to_string();
    let (mut tenant, mut trace, mut span) = (String::new(), String::new(), String::new());
    loop {
        let rows = c.query(
            REBUILD_SPANS_SQL,
            &[Some(&tenant), Some(&trace), Some(&span), Some(&limit)],
        )?;
        let got = rows.len();
        let mut pending = Pending::default();
        for mut row in rows {
            let row_tenant = row
                .pop()
                .flatten()
                .ok_or_else(|| StoreError::new(None, "span row without tenant"))?;
            let s = parse_span(&row).map_err(|e| StoreError::new(None, e.to_string()))?;
            tenant = row_tenant;
            trace = s.trace_id.clone();
            span = s.span_id.clone();
            pending.add_span(&s);
            out.spans += 1;
        }
        pending.flush(c)?;
        if got < REBUILD_PAGE {
            break;
        }
    }
    let mut after = "0".to_string();
    loop {
        let rows = c.query(REBUILD_LOGS_SQL, &[Some(&after), Some(&limit)])?;
        let got = rows.len();
        let mut pending = Pending::default();
        for row in rows {
            let id = row
                .first()
                .and_then(|v| v.clone())
                .ok_or_else(|| StoreError::new(None, "log row without id"))?;
            let l = parse_log_at(&row, 1).map_err(|e| StoreError::new(None, e.to_string()))?;
            after = id;
            pending.add_log(&l);
            out.logs += 1;
        }
        pending.flush(c)?;
        if got < REBUILD_PAGE {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn span(status: i16, message: &str, user: &str) -> SpanRow {
        SpanRow {
            trace_id: "a".repeat(32),
            span_id: "b".repeat(16),
            parent_span_id: None,
            name: "GET /x".into(),
            kind: 2,
            start_unix_nano: 1,
            end_unix_nano: 61 * 1_000_000_000,
            status_code: status,
            status_message: Some(message.into()),
            attributes: json!({"enduser.pseudo.id": user, "http.route": "/x"}),
            resource: json!({"service.name": "api", "tenant.id": "acme", "host.name": "h1"}),
            events: json!([]),
        }
    }

    #[test]
    fn only_errors_roll_up_and_ids_do_not_split_a_fingerprint() {
        assert!(from_span(&span(0, "x", "u")).is_none());
        let a = from_span(&span(2, "timeout after 30s for user 17", "u1")).unwrap();
        let b = from_span(&span(2, "timeout after 45s for user 99", "u2")).unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.bucket_min, 1);
        assert_eq!(a.dims[TENANT_DIM], "acme");
    }

    #[test]
    fn an_exception_event_makes_an_ok_span_an_error() {
        let mut s = span(0, "", "u");
        s.status_message = None;
        s.events = json!([{"name": "exception", "attributes": {"exception.type": "Boom", "exception.message": "bad 7"}}]);
        let c = from_span(&s).unwrap();
        assert_eq!(c.dims[8], "Boom");
        assert!(c.label.ends_with("bad #"));
    }

    #[test]
    fn logs_below_error_are_ignored() {
        let mut l = LogRow {
            time_unix_nano: 5,
            severity_number: 13,
            severity_text: "WARN".into(),
            body: "w".into(),
            trace_id: None,
            span_id: None,
            attributes: json!({}),
            resource: json!({}),
        };
        assert!(from_log(&l).is_none());
        l.severity_number = 17;
        assert!(from_log(&l).is_some());
    }

    #[test]
    fn an_email_is_never_kept_as_a_user() {
        let c = from_span(&span(2, "x", "ada@example.com")).unwrap();
        assert_eq!(c.dims[USER_DIM], "invalid");
        let c = from_span(&span(2, "x", "system")).unwrap();
        assert_eq!(c.dims[USER_DIM], "");
        assert!(c.users.is_empty());
    }

    #[test]
    fn a_batch_merges_by_key_and_caps_the_sets() {
        let mut p = Pending::default();
        for i in 0..400 {
            let mut c = from_span(&span(2, "same", "u")).unwrap();
            c.users = BTreeSet::from([format!("user-{i:04}")]);
            p.add(c);
        }
        assert_eq!(p.rows.len(), 1);
        let row = p.rows.into_values().next().unwrap();
        assert_eq!(row.count, 400);
        assert_eq!(row.users.len(), SET_CAP + 1);
        assert_eq!(row.examples.len(), MAX_EXAMPLES);
    }

    #[test]
    fn the_upsert_names_every_parameter() {
        let sql = upsert_sql();
        for n in 1..=23 {
            assert!(sql.contains(&format!("${n}")), "${n}");
        }
        assert!(!sql.contains("$24"));
    }
}
