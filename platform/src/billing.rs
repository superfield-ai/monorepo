//! The metered price catalog and the idempotent usage ledger (`platform/docs/billing.md`, PRD P16).
//!
//! **Catalog.** A price version holds a unit price, in integer minor units of one currency, for each
//! `(service, unit)` it names. Versions are inserted whole, in one statement, and never change: the
//! tables refuse `UPDATE` and `DELETE`. The highest version is the one in force. A price is always per
//! unit of metered usage. Nothing in the schema or the API can say "per month" or "per seat": there is no
//! period, interval, or recurring field anywhere, the configuration reader refuses unknown fields, and a
//! database check refuses a unit that names a period or a plan. Prices are an owner decision, so no price
//! is committed in source; operators load them with `superfield-platform prices load <file>`.
//!
//! **Ledger.** Every usage event carries a caller-chosen idempotency key: the request or run ID. The
//! ledger records it once. A unique index and `INSERT ... ON CONFLICT DO NOTHING` enforce that in the
//! database, so concurrent replays still make one entry. A replay returns the original entry. The amount
//! is `quantity x unit price` of the version in force, computed once at recording and stored with that
//! version, so a later price change never touches an earlier entry. Ledger rows never change either.
//!
//! **Queue.** A billable service enqueues its usage event on melt-queue, under the same idempotency key,
//! and the worker drains the queue into the ledger ([`drain`]). melt-queue delivers at least once; the
//! ledger's key makes the effect exactly once.
//!
//! **The forge.** A merge queue's run is an ordinary request ([`audit_queue_filing`]), and the bytes of a tenant's
//! build store are metered in `gb-month` ([`meter_stored_bytes`]). Both are off with the forge.
//!
//! **Tenant.** Usage is keyed by the real tenant ID, and each row also names the agent that caused it, so
//! two agents in one tenant share one balance and one bill. Rows written before that key hold an agent ID
//! in `tenant_id` and no `agent_id`; the data moves in `moves.rs` re-key them, and until they do, every read
//! counts such a row as its agent's tenant's ([`TENANT_ROWS`]). [`tenant_totals`] answers per-tenant totals for the advance and checkout
//! features to build on.

use melt_pg::{Connection, PgError, Pool};
use melt_queue::{NewTask, Queue, QueueError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::time::Duration;
use superfield_platform::forge::build_cache::{
    require_storage_price, STORAGE_SERVICE, STORAGE_UNIT,
};
use superfield_platform::forge::build_store::TenantStore;
use superfield_platform::forge::members::{require_queue_run_billing, QueueFiling};
use superfield_platform::forge::ForgeError;
use uuid::Uuid;

/// melt-queue's agent type for usage events, and the one job type.
pub const QUEUE_AGENT: &str = "usage_ledger";
// No edge caller is left: only the tests call this.
#[cfg_attr(not(test), allow(dead_code))]
pub const QUEUE_JOB: &str = "usage.record";

/// The catalog and ledger tables, part of Platform's master seed (`seed.rs`).
pub const BILLING_DDL: &[&str] = &[
    "create table if not exists price_versions (
        version integer primary key check (version >= 1),
        currency text not null check (currency ~ '^[A-Z]{3}$'),
        created_at timestamptz not null default now()
    )",
    "create table if not exists prices (
        price_version integer not null references price_versions (version),
        service text not null check (service ~ '^[a-z][a-z0-9_-]{0,39}$'),
        unit text not null check (unit ~ '^[a-z][a-z0-9_-]{0,39}$'),
        unit_price_minor bigint not null check (unit_price_minor >= 0),
        primary key (price_version, service, unit)
    )",
    "do $$
    begin
        if not exists (select 1 from pg_constraint where conname = 'prices_unit_is_metered') then
            alter table prices add constraint prices_unit_is_metered check (unit !~ '^(days?|weeks?|months?|quarters?|years?)$|(^|[_-])(subscriptions?|plans?|seats?|memberships?|recurring|daily|weekly|monthly|quarterly|yearly|annual|annually)([_-]|$)');
        end if;
    end $$",
    "create table if not exists usage_ledger (
        entry_id uuid primary key default gen_random_uuid(),
        idempotency_key text not null check (length(idempotency_key) between 1 and 256),
        tenant_id text not null check (tenant_id ~ '^[A-Za-z0-9_.:-]{1,128}$'),
        service text not null,
        unit text not null,
        quantity bigint not null check (quantity > 0),
        price_version integer not null,
        unit_price_minor bigint not null check (unit_price_minor >= 0),
        amount_minor bigint not null check (amount_minor >= 0),
        currency text not null,
        provider text,
        model_id text,
        input_tokens bigint check (input_tokens >= 0),
        output_tokens bigint check (output_tokens >= 0),
        recorded_at timestamptz not null default now(),
        foreign key (price_version, service, unit) references prices (price_version, service, unit)
    )",
    "create unique index if not exists usage_ledger_idempotency on usage_ledger (idempotency_key)",
    "create index if not exists usage_ledger_tenant on usage_ledger (tenant_id, currency)",
    "create or replace function billing_rows_are_immutable() returns trigger as $$
    begin
        raise exception '% rows never change: a price is a new version, and a usage correction is a new entry', TG_TABLE_NAME;
    end $$ language plpgsql",
    "create or replace trigger price_versions_immutable before update or delete on price_versions
        for each row execute function billing_rows_are_immutable()",
    "create or replace trigger prices_immutable before update or delete on prices
        for each row execute function billing_rows_are_immutable()",
    // The agent that caused the usage. Null only on a row written before usage was keyed by tenant.
    "alter table usage_ledger add column if not exists agent_id text",
    // Ledger rows never change, except once: the data move that re-keys a row written under an agent ID to
    // that agent's tenant, recording the agent. Every other column must stay as it was.
    "create or replace function billing_rows_rekey_only() returns trigger as $$
    declare
        o jsonb := to_jsonb(OLD);
        n jsonb := to_jsonb(NEW);
    begin
        if TG_OP = 'UPDATE'
            and (o - 'tenant_id' - 'agent_id') = (n - 'tenant_id' - 'agent_id')
            and exists (select 1 from agents a
                        where a.agent_id::text = o->>'tenant_id' and a.tenant_id::text = n->>'tenant_id')
            and (not (n ? 'agent_id') or (o->>'agent_id' is null and n->>'agent_id' = o->>'tenant_id'))
        then
            return NEW;
        end if;
        raise exception '% rows never change: a usage correction is a new entry', TG_TABLE_NAME;
    end $$ language plpgsql",
    "create or replace trigger usage_ledger_immutable before update or delete on usage_ledger
        for each row execute function billing_rows_rekey_only()",
];

/// Rows that belong to tenant `$1`: keyed by it, or written before the tenant key under one of its
/// agents' IDs and not yet moved.
pub const TENANT_ROWS: &str =
    "(tenant_id = $1 or tenant_id in (select agent_id::text from agents where tenant_id::text = $1))";

#[derive(Debug)]
pub enum BillingError {
    Pg(PgError),
    Queue(QueueError),
    /// The input is wrong. Nothing was written.
    Invalid(String),
    /// No price for this service and unit in the version in force, or no version at all.
    NotPriced {
        service: String,
        unit: String,
    },
    /// The idempotency key was used before for a different event. The original entry stands.
    KeyReused(String),
}

impl fmt::Display for BillingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BillingError::Pg(e) => write!(f, "{e}"),
            BillingError::Queue(e) => write!(f, "{e}"),
            BillingError::Invalid(m) => write!(f, "invalid: {m}"),
            BillingError::NotPriced { service, unit } => {
                write!(f, "no price for {service}/{unit} in the version in force")
            }
            BillingError::KeyReused(k) => {
                write!(
                    f,
                    "idempotency key {k} was already used for a different event"
                )
            }
        }
    }
}

impl std::error::Error for BillingError {}

impl From<PgError> for BillingError {
    fn from(e: PgError) -> Self {
        BillingError::Pg(e)
    }
}

impl From<QueueError> for BillingError {
    fn from(e: QueueError) -> Self {
        BillingError::Queue(e)
    }
}

fn invalid<T>(m: impl Into<String>) -> Result<T, BillingError> {
    Err(BillingError::Invalid(m.into()))
}

fn name_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 40
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// True when `unit` names a period or a plan, which a metered catalog never prices. The database check
/// `prices_unit_is_metered` holds the same rule and is the guarantee; this copy gives a clearer error
/// first. A unit such as `gb-month` stays allowed: it measures usage, not a flat periodic fee.
pub fn is_periodic_unit(unit: &str) -> bool {
    let parts: Vec<&str> = unit.split(['_', '-']).collect();
    let period = ["day", "week", "month", "quarter", "year"];
    let plan = [
        "subscription",
        "plan",
        "seat",
        "membership",
        "recurring",
        "daily",
        "weekly",
        "monthly",
        "quarterly",
        "yearly",
        "annual",
        "annually",
    ];
    let singular = |p: &str| p.strip_suffix('s').unwrap_or(p).to_string();
    (parts.len() == 1 && period.contains(&singular(unit).as_str()))
        || parts
            .iter()
            .any(|p| plan.contains(p) || plan.contains(&singular(p).as_str()))
}

// ---- The catalog ----

/// One price: so many minor units for each unit of a service's metered usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Price {
    pub service: String,
    pub unit: String,
    pub unit_price_minor: u64,
}

/// A price version: a currency and its prices. There is no period field, by design.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceVersion {
    pub version: u32,
    pub currency: String,
    pub prices: Vec<Price>,
}

impl PriceVersion {
    pub fn validate(&self) -> Result<(), BillingError> {
        if self.version == 0 || self.version > i32::MAX as u32 {
            return invalid("the version starts at 1");
        }
        if self.currency.len() != 3 || !self.currency.bytes().all(|b| b.is_ascii_uppercase()) {
            return invalid("the currency is a three-letter code such as USD");
        }
        if self.prices.is_empty() {
            return invalid("a price version needs at least one price");
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.prices {
            if !name_ok(&p.service) || !name_ok(&p.unit) {
                return invalid(format!(
                    "service and unit are 1 to 40 characters of a-z, 0-9, _ and -, starting with a letter: {}/{}",
                    p.service, p.unit
                ));
            }
            if is_periodic_unit(&p.unit) {
                return invalid(format!(
                    "{} is a period or a plan, not metered usage. Prices are per unit of usage only; there are no subscriptions",
                    p.unit
                ));
            }
            if p.unit_price_minor > i64::MAX as u64 {
                return invalid("the unit price is too large");
            }
            if !seen.insert((&p.service, &p.unit)) {
                return invalid(format!("{}/{} is priced twice", p.service, p.unit));
            }
        }
        Ok(())
    }
}

/// Read a price version from configuration:
///
/// ```json
/// {"version": 1, "currency": "USD",
///  "prices": [{"service": "dave", "unit": "reply", "unit_price_minor": 2}]}
/// ```
///
/// Every field is required and no other field is allowed, so a `period`, `interval`, or `recurring`
/// field is refused rather than ignored.
pub fn parse_price_version(text: &str) -> Result<PriceVersion, BillingError> {
    let doc: Value =
        serde_json::from_str(text).map_err(|e| BillingError::Invalid(format!("not JSON: {e}")))?;
    let only = |v: &Value, keys: &[&str], what: &str| -> Result<(), BillingError> {
        let Some(map) = v.as_object() else {
            return invalid(format!("{what} must be an object"));
        };
        if let Some(extra) = map.keys().find(|k| !keys.contains(&k.as_str())) {
            return invalid(format!(
                "{what} has an unknown field {extra:?}. A price is per unit of metered usage; there is no period, interval, or recurring charge"
            ));
        }
        for k in keys {
            if !map.contains_key(*k) {
                return invalid(format!("{what} needs {k:?}"));
            }
        }
        Ok(())
    };
    only(
        &doc,
        &["version", "currency", "prices"],
        "the price version",
    )?;
    let version = doc["version"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| BillingError::Invalid("version must be a whole number".into()))?;
    let currency = doc["currency"]
        .as_str()
        .ok_or_else(|| BillingError::Invalid("currency must be text".into()))?
        .to_string();
    let mut prices = Vec::new();
    for p in doc["prices"]
        .as_array()
        .ok_or_else(|| BillingError::Invalid("prices must be a list".into()))?
    {
        only(p, &["service", "unit", "unit_price_minor"], "a price")?;
        let (Some(service), Some(unit), Some(minor)) = (
            p["service"].as_str(),
            p["unit"].as_str(),
            p["unit_price_minor"].as_u64(),
        ) else {
            return invalid("a price has text service and unit, and a whole-number unit_price_minor (no decimals)");
        };
        prices.push(Price {
            service: service.into(),
            unit: unit.into(),
            unit_price_minor: minor,
        });
    }
    let v = PriceVersion {
        version,
        currency,
        prices,
    };
    v.validate()?;
    Ok(v)
}

/// Insert a price version and all its prices in one statement. It must be newer than every version
/// already stored. It is in force from then on, for new usage only.
pub fn insert_price_version(c: &mut Connection, v: &PriceVersion) -> Result<(), BillingError> {
    v.validate()?;
    let rows: Vec<Value> = v
        .prices
        .iter()
        .map(|p| serde_json::json!({ "service": p.service, "unit": p.unit, "price": p.unit_price_minor }))
        .collect();
    let rows = Value::Array(rows).to_string();
    let version = v.version.to_string();
    let r = c.query(
        "with v as (
            insert into price_versions (version, currency)
            select $1::int, $2 where $1::int > (select coalesce(max(version), 0) from price_versions)
            returning version
        )
        insert into prices (price_version, service, unit, unit_price_minor)
        select v.version, x.service, x.unit, x.price
        from v, jsonb_to_recordset($3::jsonb) as x(service text, unit text, price bigint)
        returning price_version",
        &[Some(&version), Some(&v.currency), Some(&rows)],
    )?;
    if r.rows.is_empty() {
        return invalid(format!(
            "price version {} is not newer than the version in force",
            v.version
        ));
    }
    Ok(())
}

// ---- The ledger ----

/// What a Dave reply adds to its usage event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub provider: String,
    pub model_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// One billable operation's usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageEvent {
    /// The request or run ID. The ledger records each key once.
    pub idempotency_key: String,
    /// The tenant the usage is billed to.
    pub tenant_id: String,
    /// The agent that caused it.
    pub agent_id: String,
    pub service: String,
    pub unit: String,
    pub quantity: u64,
    pub model: Option<ModelUsage>,
}

impl UsageEvent {
    pub fn validate(&self) -> Result<(), BillingError> {
        let k = &self.idempotency_key;
        if k.is_empty() || k.len() > 256 || k.contains('\0') {
            return invalid("the idempotency key is 1 to 256 characters");
        }
        for t in [&self.tenant_id, &self.agent_id] {
            if t.is_empty()
                || t.len() > 128
                || !t
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
            {
                return invalid(
                    "the tenant and agent IDs are 1 to 128 characters of A-Z, a-z, 0-9, _ . : -",
                );
            }
        }
        if !name_ok(&self.service) || !name_ok(&self.unit) {
            return invalid("service and unit are catalog names");
        }
        if self.quantity == 0 || self.quantity > i64::MAX as u64 {
            return invalid("the quantity is a whole number from 1");
        }
        if let Some(m) = &self.model {
            if m.provider.is_empty()
                || m.provider.len() > 64
                || m.model_id.is_empty()
                || m.model_id.len() > 128
            {
                return invalid("a model usage names its provider and model ID");
            }
            if m.input_tokens > i64::MAX as u64 || m.output_tokens > i64::MAX as u64 {
                return invalid("token counts are too large");
            }
        }
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn to_payload(&self) -> Value {
        let mut p = serde_json::json!({
            "request_id": self.idempotency_key,
            "tenant": self.tenant_id,
            "agent": self.agent_id,
            "service": self.service,
            "unit": self.unit,
            "quantity": self.quantity,
        });
        if let Some(m) = &self.model {
            p["provider"] = m.provider.clone().into();
            p["model_id"] = m.model_id.clone().into();
            p["input_tokens"] = m.input_tokens.into();
            p["output_tokens"] = m.output_tokens.into();
        }
        p
    }

    /// Read an event from its queue payload, which is also its JSON form on the worker link.
    pub fn from_payload(p: &Value) -> Result<UsageEvent, BillingError> {
        let s = |k: &str| {
            p[k].as_str()
                .map(str::to_string)
                .ok_or_else(|| BillingError::Invalid(format!("usage payload needs {k}")))
        };
        let n = |k: &str| {
            p[k].as_u64()
                .ok_or_else(|| BillingError::Invalid(format!("usage payload needs {k}")))
        };
        let model = if p.get("provider").is_some() {
            Some(ModelUsage {
                provider: s("provider")?,
                model_id: s("model_id")?,
                input_tokens: n("input_tokens")?,
                output_tokens: n("output_tokens")?,
            })
        } else {
            None
        };
        let tenant = s("tenant")?;
        let ev = UsageEvent {
            idempotency_key: s("request_id")?,
            // A payload queued before the tenant key names only the agent, in `tenant`. [`drain`] then
            // looks up the agent's tenant.
            agent_id: p["agent"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| tenant.clone()),
            tenant_id: tenant,
            service: s("service")?,
            unit: s("unit")?,
            quantity: n("quantity")?,
            model,
        };
        ev.validate()?;
        Ok(ev)
    }
}

/// A recorded ledger entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    pub entry_id: String,
    pub event: UsageEvent,
    pub price_version: u32,
    pub unit_price_minor: u64,
    pub amount_minor: u64,
    pub currency: String,
}

/// What [`record`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// A new entry.
    New(LedgerEntry),
    /// The key was recorded before. This is the original entry, unchanged.
    Replayed(LedgerEntry),
}

const ENTRY_COLUMNS: &str = "entry_id::text, idempotency_key, tenant_id, service, unit, quantity::text, price_version::text, unit_price_minor::text, amount_minor::text, currency, provider, model_id, input_tokens::text, output_tokens::text, agent_id";

fn entry_of(row: &[Option<String>]) -> Result<LedgerEntry, BillingError> {
    let s = |i: usize| {
        row[i]
            .clone()
            .ok_or_else(|| BillingError::Invalid("a ledger column is null".into()))
    };
    let n = |i: usize| -> Result<u64, BillingError> {
        s(i)?
            .parse()
            .map_err(|_| BillingError::Invalid("a ledger number does not parse".into()))
    };
    let model = match (&row[10], &row[11]) {
        (Some(provider), Some(model_id)) => Some(ModelUsage {
            provider: provider.clone(),
            model_id: model_id.clone(),
            input_tokens: n(12)?,
            output_tokens: n(13)?,
        }),
        _ => None,
    };
    Ok(LedgerEntry {
        entry_id: s(0)?,
        event: UsageEvent {
            idempotency_key: s(1)?,
            tenant_id: s(2)?,
            // A row written before the tenant key holds the agent in `tenant_id`.
            agent_id: row[14].clone().map_or_else(|| s(2), Ok)?,
            service: s(3)?,
            unit: s(4)?,
            quantity: n(5)?,
            model,
        },
        price_version: n(6)? as u32,
        unit_price_minor: n(7)?,
        amount_minor: n(8)?,
        currency: s(9)?,
    })
}

/// Record one usage event, once. The amount is computed now from the version in force and stored with
/// it. A replay of the same key returns the original entry; a different event under a used key is refused.
pub fn record(c: &mut Connection, ev: &UsageEvent) -> Result<Recorded, BillingError> {
    ev.validate()?;
    let quantity = ev.quantity.to_string();
    let (provider, model_id, input, output) = match &ev.model {
        Some(m) => (
            Some(m.provider.clone()),
            Some(m.model_id.clone()),
            Some(m.input_tokens.to_string()),
            Some(m.output_tokens.to_string()),
        ),
        None => (None, None, None, None),
    };
    let inserted = c.query(
        &format!(
            "with p as (
                select p.price_version, p.unit_price_minor, v.currency
                from prices p join price_versions v on v.version = p.price_version
                where p.price_version = (select max(version) from price_versions)
                  and p.service = $3 and p.unit = $4
            )
            insert into usage_ledger (idempotency_key, tenant_id, service, unit, quantity, price_version,
                unit_price_minor, amount_minor, currency, provider, model_id, input_tokens, output_tokens,
                agent_id)
            select $1, $2, $3, $4, $5::bigint, p.price_version, p.unit_price_minor,
                p.unit_price_minor * $5::bigint, p.currency, $6, $7, $8::bigint, $9::bigint, $10
            from p
            on conflict (idempotency_key) do nothing
            returning {ENTRY_COLUMNS}"
        ),
        &[
            Some(&ev.idempotency_key),
            Some(&ev.tenant_id),
            Some(&ev.service),
            Some(&ev.unit),
            Some(&quantity),
            provider.as_deref(),
            model_id.as_deref(),
            input.as_deref(),
            output.as_deref(),
            Some(&ev.agent_id),
        ],
    )?;
    if let Some(row) = inserted.rows.first() {
        return Ok(Recorded::New(entry_of(row)?));
    }
    let existing = c.query(
        &format!("select {ENTRY_COLUMNS} from usage_ledger where idempotency_key = $1"),
        &[Some(&ev.idempotency_key)],
    )?;
    match existing.rows.first() {
        Some(row) => {
            let entry = entry_of(row)?;
            // A row not yet re-keyed holds the agent where the tenant now goes; it is the same event.
            let stored = &entry.event;
            let same_tenant = stored.tenant_id == ev.tenant_id || stored.tenant_id == ev.agent_id;
            let rest_same = UsageEvent {
                tenant_id: ev.tenant_id.clone(),
                ..stored.clone()
            } == *ev;
            if !(same_tenant && rest_same) {
                return Err(BillingError::KeyReused(ev.idempotency_key.clone()));
            }
            Ok(Recorded::Replayed(entry))
        }
        None => Err(BillingError::NotPriced {
            service: ev.service.clone(),
            unit: ev.unit.clone(),
        }),
    }
}

/// The tenant a live agent acts for, or `None` for an agent with no tenant, which no route makes, or one a
/// restoration retired (`platform/docs/onboarding.md`, "Recovery after losing every agent key"). Every request an
/// agent session makes reads its tenant here, so a retired agent's session reaches nothing.
pub fn tenant_of_agent(c: &mut Connection, agent_id: &str) -> Result<Option<String>, BillingError> {
    let r = c.query(
        "select tenant_id::text from agents where agent_id::text = $1 and retired_at is null",
        &[Some(agent_id)],
    )?;
    Ok(r.rows.first().and_then(|row| row[0].clone()))
}

/// The tenant an agent was recorded in, retired or not. Only the ledger reads it, to bill usage an agent caused
/// before it was retired to the tenant it worked for. It authorizes nothing.
fn recorded_tenant_of_agent(
    c: &mut Connection,
    agent_id: &str,
) -> Result<Option<String>, BillingError> {
    let r = c.query(
        "select tenant_id::text from agents where agent_id::text = $1",
        &[Some(agent_id)],
    )?;
    Ok(r.rows.first().and_then(|row| row[0].clone()))
}

/// One currency's total for a tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Total {
    pub currency: String,
    pub amount_minor: u64,
    pub entries: u64,
}

/// What a tenant has consumed, per currency. The advance and checkout features build on this.
pub fn tenant_totals(c: &mut Connection, tenant_id: &str) -> Result<Vec<Total>, BillingError> {
    let r = c.query(
        &format!(
            "select currency, sum(amount_minor)::text, count(*)::text from usage_ledger
             where {TENANT_ROWS} group by currency order by currency"
        ),
        &[Some(tenant_id)],
    )?;
    r.rows
        .iter()
        .map(|row| {
            let n = |i: usize| -> Result<u64, BillingError> {
                row[i]
                    .as_deref()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| BillingError::Invalid("a total does not parse".into()))
            };
            Ok(Total {
                currency: row[0].clone().unwrap_or_default(),
                amount_minor: n(1)?,
                entries: n(2)?,
            })
        })
        .collect()
}

// ---- What the forge meters ----

// Plan: platform-forge-queue-actor-and-billing (forge plan §4.3 "Choice, from canon"; working default 3)
// Intent: a queue run bills its tenant, its usage row names the agent that entered the ticket, and the record says
//         the queue filed it.
// Approach: the queue files an ordinary service request whose agent is the entering agent. So admission, the 402 gate
//           and `requests::record_completion_usage` are the ones every request has, and one filed run is one unit.
//           The system actor is on the audit row, written in the transaction that admits the request.
// Status: implemented, compile only, untested. `requests::admit` calls it for the queue's thread (`forge_queue.rs`), and
//         for no one else.
/// Record that the queue filed `request_id`, on the caller's open transaction. An error means the caller must roll
/// back. It refuses a request that would bill another tenant or name another agent, one that pins no price, and one
/// whose agent is retired.
pub fn audit_queue_filing(
    c: &mut Connection,
    filing: &QueueFiling,
    request_id: &Uuid,
    ticket: &str,
    candidate_oid: &str,
) -> Result<(), BillingError> {
    require_queue_run_billing(filing).map_err(|e| BillingError::Invalid(e.to_string()))?;
    let detail = serde_json::json!({
        "tenant_id": filing.tenant.to_string(),
        "entered_by": filing.entered_by.to_string(),
        "ticket": ticket,
        "candidate": candidate_oid,
    })
    .to_string();
    let written = c.query(
        "insert into audit_log (action, actor_id, actor_kind, resource_type, resource_id, result, detail)
         select 'forge.queue.file_run', $4, $5, 'service_request', r.request_id::text, 'allowed', $6::jsonb
         from service_requests r join agents a on a.agent_id = r.agent_id and a.tenant_id = r.tenant_id
         where r.request_id = $1::uuid and r.tenant_id = $2::uuid and r.agent_id = $3::uuid
           and r.price_version is not null and r.usage_identity is not null and a.retired_at is null
         returning resource_id",
        &[
            Some(&request_id.to_string()),
            Some(&filing.tenant.to_string()),
            Some(&filing.entered_by.to_string()),
            Some(filing.filed_by()),
            Some(melt_core::ActorKind::System.as_str()),
            Some(&detail),
        ],
    )?;
    if written.rows.len() == 1 {
        Ok(())
    } else {
        invalid(
            "the filed request does not bill the filing's tenant and name its live entering agent",
        )
    }
}

/// The price version in force, when it prices this service and unit.
pub fn version_pricing(
    c: &mut Connection,
    service: &str,
    unit: &str,
) -> Result<Option<u32>, BillingError> {
    let r = c.query(
        "select price_version::text from prices
         where price_version = (select max(version) from price_versions) and service = $1 and unit = $2",
        &[Some(service), Some(unit)],
    )?;
    Ok(r.rows
        .first()
        .and_then(|row| row[0].as_deref()?.parse().ok()))
}

/// The byte-hours of one `gb-month`: 10^9 bytes for 730 hours, a twelfth of a 365-day year.
const BYTE_HOURS_PER_UNIT: u64 = 1_000_000_000 * 730;

// Plan: platform-forge-build-store (forge plan §4.7 item 9)
// Intent: a tenant's stored bytes are usage like any other: priced by the catalog, in one ledger, once.
// Approach: the bytes are counted before the transaction, because the program that counts them can take minutes and the
//           transaction keeps every new price version out. One sample an hour adds them to a running sum, and each
//           whole unit of the sum becomes one ledger quantity. What was billed is read back from the ledger, so a
//           crash between the two bills nothing twice. A price version bills only the hours counted under it. Every
//           loss is the operator's: a missed hour, a part of a unit when the price changes, and a lost state file are
//           never billed.
// Status: implemented, compile only, untested. `src/forge_store.rs` calls it when `build_store` is configured. No
//         price for it exists in source, and with none loaded it refuses and samples nothing.
/// The meter's state between two samples.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageMeter {
    price_version: u32,
    /// The units the ledger already held under this version when this state began.
    units_before: u64,
    byte_hours: u64,
    /// The hour of the last sample, counted from the Unix epoch.
    last_hour: u64,
}

impl StorageMeter {
    /// Every unit used under this price version.
    fn units(&self) -> u64 {
        self.units_before
            .saturating_add(self.byte_hours / BYTE_HOURS_PER_UNIT)
    }
}

/// Why stored bytes were not metered.
#[derive(Debug)]
pub enum StorageMeterError {
    Forge(ForgeError),
    Billing(BillingError),
}

impl fmt::Display for StorageMeterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageMeterError::Forge(e) => write!(f, "{e}"),
            StorageMeterError::Billing(e) => write!(f, "{e}"),
        }
    }
}

impl From<ForgeError> for StorageMeterError {
    fn from(e: ForgeError) -> Self {
        StorageMeterError::Forge(e)
    }
}

impl From<BillingError> for StorageMeterError {
    fn from(e: BillingError) -> Self {
        StorageMeterError::Billing(e)
    }
}

impl From<PgError> for StorageMeterError {
    fn from(e: PgError) -> Self {
        StorageMeterError::Billing(BillingError::Pg(e))
    }
}

/// What a store held at one moment, and the agent whose build last warmed it.
#[derive(Debug, Clone, Copy)]
pub struct StorageSample {
    bytes: u64,
    agent: Option<Uuid>,
}

impl StorageSample {
    /// Ask ctl's program. It can take minutes, so the caller holds no connection and no transaction.
    pub fn take(store: &TenantStore<'_>) -> Result<StorageSample, ForgeError> {
        Ok(StorageSample {
            bytes: store.stats()?.bytes,
            agent: store.last_warmed_by()?,
        })
    }
}

/// Meter `sample`, the tenant's store in the hour `hour`, counted from the Unix epoch, and record every whole unit not
/// yet in the ledger. With no price in force it refuses with `forge_storage_not_priced` and counts nothing. The usage
/// row names the agent whose build last warmed the store.
pub fn meter_stored_bytes(
    c: &mut Connection,
    store: &TenantStore<'_>,
    tenant: Uuid,
    hour: u64,
    sample: StorageSample,
) -> Result<Option<LedgerEntry>, StorageMeterError> {
    c.batch_execute("begin")?;
    let metered = metered_in_transaction(c, store, tenant, hour, sample);
    match metered {
        Ok(entry) => {
            c.batch_execute("commit")?;
            Ok(entry)
        }
        Err(e) => {
            let _ = c.batch_execute("rollback");
            Err(e)
        }
    }
}

fn metered_in_transaction(
    c: &mut Connection,
    store: &TenantStore<'_>,
    tenant: Uuid,
    hour: u64,
    StorageSample { bytes, agent }: StorageSample,
) -> Result<Option<LedgerEntry>, StorageMeterError> {
    // No price version is loaded until this ends, so `record` uses the version read here.
    c.batch_execute("lock table price_versions in share mode")?;
    let version =
        require_storage_price(version_pricing(c, STORAGE_SERVICE, STORAGE_UNIT)?)?.version();
    let tenant_id = tenant.to_string();
    let billed: u64 = c
        .query(
            "select coalesce(sum(quantity), 0)::text from usage_ledger
             where tenant_id = $1 and service = $2 and unit = $3 and price_version = $4::int",
            &[
                Some(&tenant_id),
                Some(STORAGE_SERVICE),
                Some(STORAGE_UNIT),
                Some(&version.to_string()),
            ],
        )?
        .rows
        .first()
        .and_then(|row| row[0].as_deref()?.parse().ok())
        .ok_or_else(|| BillingError::Invalid("the billed storage does not parse".into()))?;
    if bytes > 0 && agent.is_none() {
        return Err(ForgeError::failed(
            "forge_store_usage_names_no_agent",
            "the store holds bytes no recorded build added",
        )
        .into());
    }
    let mut meter = store
        .read_meter::<StorageMeter>()?
        .filter(|m| m.price_version == version)
        .unwrap_or(StorageMeter {
            price_version: version,
            units_before: billed,
            byte_hours: 0,
            last_hour: 0,
        });
    if hour > meter.last_hour {
        meter.byte_hours = meter
            .byte_hours
            .checked_add(bytes)
            .ok_or_else(|| BillingError::Invalid("the stored byte-hours overflow".into()))?;
        meter.last_hour = hour;
        store.write_meter(&meter)?;
    }
    let units = meter.units();
    let (Some(quantity), Some(agent)) = (units.checked_sub(billed).filter(|q| *q > 0), agent)
    else {
        return Ok(None);
    };
    let recorded = record(
        c,
        &UsageEvent {
            idempotency_key: format!("{STORAGE_SERVICE}:{tenant_id}:v{version}:{units}"),
            tenant_id,
            agent_id: agent.to_string(),
            service: STORAGE_SERVICE.to_string(),
            unit: STORAGE_UNIT.to_string(),
            quantity,
            model: None,
        },
    )?;
    Ok(match recorded {
        Recorded::New(entry) => Some(entry),
        Recorded::Replayed(_) => None,
    })
}

// ---- The queue ----

/// The ledger's handles in the worker: a pool for the ledger and melt-queue's queue for usage events.
pub struct Ledger {
    pub pool: Pool,
    pub queue: Queue,
}

impl Ledger {
    pub fn new(pool: Pool) -> Ledger {
        Ledger {
            queue: Queue::new(pool.clone()),
            pool,
        }
    }
}

/// Put a usage event on melt-queue under its idempotency key. A second enqueue of the key returns the
/// existing task.
// No edge caller is left: only the tests call this.
#[cfg_attr(not(test), allow(dead_code))]
pub fn enqueue(queue: &Queue, ev: &UsageEvent) -> Result<melt_queue::Enqueued, BillingError> {
    ev.validate()?;
    let payload = ev.to_payload();
    Ok(queue.enqueue(&NewTask::new(
        QUEUE_AGENT,
        QUEUE_JOB,
        &payload,
        &ev.idempotency_key,
    ))?)
}

/// What one [`drain`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Drained {
    pub recorded: usize,
    pub replayed: usize,
    pub failed: usize,
    /// Idempotency keys whose task this drain dead-lettered.
    pub dead: Vec<String>,
}

/// A usage task melt-queue gave up on. It stays in `task_queue` with status `dead`, unbilled, for an
/// operator to fix and requeue. It is never dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadUsage {
    pub task_id: String,
    pub idempotency_key: String,
    pub attempts: u32,
    pub last_error: String,
}

/// Every dead-lettered usage task, oldest first.
pub fn dead_letters(pool: &Pool) -> Result<Vec<DeadUsage>, BillingError> {
    let mut c = pool.get(Duration::from_secs(5))?;
    let r = c.query(
        "select id::text, idempotency_key, attempts::text, coalesce(last_error, '')
         from task_queue where agent_type = $1 and status = 'dead' order by updated_at",
        &[Some(QUEUE_AGENT)],
    )?;
    Ok(r.rows
        .iter()
        .map(|row| DeadUsage {
            task_id: row[0].clone().unwrap_or_default(),
            idempotency_key: row[1].clone().unwrap_or_default(),
            attempts: row[2].as_deref().and_then(|a| a.parse().ok()).unwrap_or(0),
            last_error: row[3].clone().unwrap_or_default(),
        })
        .collect())
}

/// Record queued usage events into the ledger, up to `max` of them. A task whose event was recorded
/// before, for example after a crash between recording and completing, is a replay and changes nothing.
pub fn drain(
    queue: &Queue,
    pool: &Pool,
    worker_id: &str,
    max: usize,
) -> Result<Drained, BillingError> {
    let mut done = Drained::default();
    for _ in 0..max {
        let Some(task) = queue.claim(QUEUE_AGENT, worker_id, 60)? else {
            break;
        };
        queue.start(&task.id, &task.token)?;
        let outcome = UsageEvent::from_payload(&task.payload).and_then(|mut ev| {
            let mut c = pool.get(Duration::from_secs(5))?;
            // A payload queued before the tenant key names its agent in both places: bill its tenant.
            if ev.agent_id == ev.tenant_id {
                if let Some(t) = recorded_tenant_of_agent(&mut c, &ev.agent_id)? {
                    ev.tenant_id = t;
                }
            }
            record(&mut c, &ev)
        });
        match outcome {
            Ok(r) => {
                queue.submitting(&task.id, &task.token)?;
                queue.complete(&task.id, &task.token)?;
                match r {
                    Recorded::New(_) => done.recorded += 1,
                    Recorded::Replayed(_) => done.replayed += 1,
                }
            }
            Err(e) => {
                // A bad payload or a reused key never succeeds; a missing price or a store error may.
                let terminal = matches!(e, BillingError::Invalid(_) | BillingError::KeyReused(_));
                if queue.fail(&task.id, &task.token, &e.to_string(), terminal)? {
                    let key = task.payload["request_id"].as_str().unwrap_or(&task.id);
                    done.dead.push(key.to_string());
                }
                done.failed += 1;
            }
        }
    }
    Ok(done)
}

/// `superfield-platform prices load <file>`: insert one price version from a configuration file.
pub fn run_prices(args: &[String]) -> Result<(), String> {
    let [cmd, file] = args else {
        return Err("usage: superfield-platform prices load <price-version.json>".into());
    };
    if cmd != "load" {
        return Err("usage: superfield-platform prices load <price-version.json>".into());
    }
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
    let v = parse_price_version(&text).map_err(|e| e.to_string())?;
    let opts = crate::registry::options_from_env().ok_or("MELT_DB_* settings are required")?;
    let mut c = Connection::connect(&opts).map_err(|e| format!("connect: {e}"))?;
    crate::seed::check(&mut c)?;
    insert_price_version(&mut c, &v).map_err(|e| e.to_string())?;
    println!(
        "price version {} ({}, {} prices) is in force for new usage",
        v.version,
        v.currency,
        v.prices.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The catalog and ledger against a real Postgres, seeded by Platform's master seed.

    use super::*;
    use melt_core::Redacted;
    use melt_pg::ConnectOptions;
    use melt_runtime::testpg::{TestPg, USER};

    fn opts(pg: &TestPg, db: &str) -> ConnectOptions {
        ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: USER.into(),
            password: Redacted::new(pg.password.clone()),
            database: db.into(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        }
    }

    /// A fresh, seeded database, and a connection to it.
    fn seeded(pg: &TestPg, db: &str) -> Connection {
        pg.psql(&format!("create database {db}")).unwrap();
        let mut c = Connection::connect(&opts(pg, db)).unwrap();
        crate::seed::apply(&mut c).unwrap();
        c
    }

    /// Test prices only. Production prices are an owner decision and are never in source.
    fn version(n: u32, reply: u64, minute: u64) -> PriceVersion {
        PriceVersion {
            version: n,
            currency: "USD".into(),
            prices: vec![
                Price {
                    service: "dave".into(),
                    unit: "reply".into(),
                    unit_price_minor: reply,
                },
                Price {
                    service: "ci".into(),
                    unit: "runner-minute".into(),
                    unit_price_minor: minute,
                },
            ],
        }
    }

    fn reply(key: &str, tenant: &str, quantity: u64) -> UsageEvent {
        UsageEvent {
            idempotency_key: key.into(),
            tenant_id: tenant.into(),
            agent_id: format!("{tenant}.agent"),
            service: "dave".into(),
            unit: "reply".into(),
            quantity,
            model: Some(ModelUsage {
                provider: "test-provider".into(),
                model_id: "test-model-1".into(),
                input_tokens: 1200,
                output_tokens: 340,
            }),
        }
    }

    fn entry(r: &Recorded) -> &LedgerEntry {
        match r {
            Recorded::New(e) | Recorded::Replayed(e) => e,
        }
    }

    fn count(c: &mut Connection, key: &str) -> u64 {
        c.query(
            "select count(*)::text from usage_ledger where idempotency_key = $1",
            &[Some(key)],
        )
        .unwrap()
        .rows[0][0]
            .as_deref()
            .unwrap()
            .parse()
            .unwrap()
    }

    #[test]
    fn a_replayed_event_is_counted_once_and_returns_the_original_entry() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "replay");
        // Nothing is priced yet, so nothing is recorded.
        assert!(matches!(
            record(&mut c, &reply("run-0", "agent-a", 1)),
            Err(BillingError::NotPriced { .. })
        ));
        insert_price_version(&mut c, &version(1, 3, 7)).unwrap();

        let first = record(&mut c, &reply("run-1", "agent-a", 5)).unwrap();
        let Recorded::New(e) = &first else {
            panic!("{first:?}")
        };
        assert_eq!(
            (e.amount_minor, e.price_version, e.currency.as_str()),
            (15, 1, "USD")
        );
        assert_eq!(e.event.model.as_ref().unwrap().output_tokens, 340);
        let again = record(&mut c, &reply("run-1", "agent-a", 5)).unwrap();
        assert!(matches!(again, Recorded::Replayed(_)), "{again:?}");
        assert_eq!(
            entry(&again),
            entry(&first),
            "the original entry, unchanged"
        );
        assert_eq!(count(&mut c, "run-1"), 1);

        // A different event under a used key is refused, and the original stands.
        let reused = record(&mut c, &reply("run-1", "agent-a", 9));
        assert!(
            matches!(reused, Err(BillingError::KeyReused(_))),
            "{reused:?}"
        );
        assert_eq!(count(&mut c, "run-1"), 1);

        // Ledger rows never change.
        assert!(c
            .batch_execute("update usage_ledger set quantity = 1")
            .is_err());
        assert!(c.batch_execute("delete from usage_ledger").is_err());
    }

    #[test]
    fn concurrent_replays_make_one_entry() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "race");
        insert_price_version(&mut c, &version(1, 4, 1)).unwrap();
        let o = std::sync::Arc::new(opts(&pg, "race"));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (pg_opts, barrier) = (o.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let mut c = Connection::connect(&pg_opts).unwrap();
                    barrier.wait();
                    record(&mut c, &reply("run-race", "agent-a", 2)).unwrap()
                })
            })
            .collect();
        let results: Vec<Recorded> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let new = results
            .iter()
            .filter(|r| matches!(r, Recorded::New(_)))
            .count();
        assert_eq!(new, 1, "{results:?}");
        assert!(results.iter().all(|r| entry(r) == entry(&results[0])));
        assert_eq!(entry(&results[0]).amount_minor, 8);
        assert_eq!(count(&mut c, "run-race"), 1);
    }

    #[test]
    fn a_new_price_version_applies_to_new_events_only() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "versions");
        insert_price_version(&mut c, &version(1, 3, 7)).unwrap();
        let old = record(&mut c, &reply("run-a", "agent-a", 10)).unwrap();
        insert_price_version(&mut c, &version(2, 5, 7)).unwrap();
        let new = record(&mut c, &reply("run-b", "agent-a", 10)).unwrap();
        assert_eq!(
            (entry(&old).price_version, entry(&old).amount_minor),
            (1, 30)
        );
        assert_eq!(
            (entry(&new).price_version, entry(&new).amount_minor),
            (2, 50)
        );
        // A replay of the old event keeps its old price.
        let replay = record(&mut c, &reply("run-a", "agent-a", 10)).unwrap();
        assert_eq!(entry(&replay).amount_minor, 30);
        // An older or equal version cannot be put in force, and prices never change in place.
        assert!(insert_price_version(&mut c, &version(2, 1, 1)).is_err());
        assert!(insert_price_version(&mut c, &version(1, 1, 1)).is_err());
        assert!(c
            .batch_execute("update prices set unit_price_minor = 0")
            .is_err());
        // A unit the version in force does not price is refused.
        let mut gpu = reply("run-c", "agent-a", 1);
        gpu.service = "tasks".into();
        assert!(matches!(
            record(&mut c, &gpu),
            Err(BillingError::NotPriced { .. })
        ));
    }

    #[test]
    fn totals_are_per_tenant() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "totals");
        insert_price_version(&mut c, &version(1, 3, 7)).unwrap();
        record(&mut c, &reply("a-1", "agent-a", 2)).unwrap(); // 6
        record(&mut c, &reply("a-1", "agent-a", 2)).unwrap(); // replay, not counted
        let mut ci = reply("a-2", "agent-a", 4); // 28
        ci.service = "ci".into();
        ci.unit = "runner-minute".into();
        ci.model = None;
        record(&mut c, &ci).unwrap();
        insert_price_version(&mut c, &version(2, 10, 7)).unwrap();
        record(&mut c, &reply("a-3", "agent-a", 1)).unwrap(); // 10
        record(&mut c, &reply("b-1", "agent-b", 1)).unwrap(); // 10
        let a = tenant_totals(&mut c, "agent-a").unwrap();
        assert_eq!(
            a,
            vec![Total {
                currency: "USD".into(),
                amount_minor: 44,
                entries: 3
            }]
        );
        let b = tenant_totals(&mut c, "agent-b").unwrap();
        assert_eq!((b[0].amount_minor, b[0].entries), (10, 1));
        assert!(tenant_totals(&mut c, "agent-none").unwrap().is_empty());
    }

    #[test]
    fn a_recurring_price_cannot_be_expressed() {
        // The configuration reader refuses any field it does not know, so a period is never ignored.
        for text in [
            r#"{"version":1,"currency":"USD","interval":"month","prices":[{"service":"dave","unit":"reply","unit_price_minor":2}]}"#,
            r#"{"version":1,"currency":"USD","prices":[{"service":"hosting","unit":"app","unit_price_minor":900,"period":"monthly"}]}"#,
            r#"{"version":1,"currency":"USD","prices":[{"service":"hosting","unit":"app","unit_price_minor":900,"recurring":true}]}"#,
            r#"{"version":1,"currency":"USD","prices":[{"service":"pro","unit":"monthly","unit_price_minor":2000}]}"#,
            r#"{"version":1,"currency":"USD","prices":[{"service":"pro","unit":"seat-month","unit_price_minor":2000}]}"#,
            r#"{"version":1,"currency":"USD","prices":[{"service":"pro","unit":"month","unit_price_minor":2000}]}"#,
            r#"{"version":1,"currency":"USD","prices":[{"service":"dave","unit":"reply","unit_price_minor":2.5}]}"#,
        ] {
            assert!(parse_price_version(text).is_err(), "{text}");
        }
        let ok = parse_price_version(
            r#"{"version":1,"currency":"USD","prices":[{"service":"storage","unit":"gb-month","unit_price_minor":2}]}"#,
        );
        assert!(ok.is_ok(), "{ok:?}");

        // The database is the guarantee: no column can hold a period, and the unit check refuses one.
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "recurring");
        c.batch_execute("insert into price_versions (version, currency) values (1, 'USD')")
            .unwrap();
        let err = c
            .batch_execute("insert into prices (price_version, service, unit, unit_price_minor) values (1, 'pro', 'monthly', 2000)")
            .unwrap_err();
        assert!(
            format!("{err:?}").contains("prices_unit_is_metered"),
            "{err:?}"
        );
        assert!(c
            .batch_execute("insert into prices (price_version, service, unit, unit_price_minor, period) values (1, 'pro', 'app', 2000, 'month')")
            .is_err());
        let periodic = c
            .query(
                "select count(*)::text from information_schema.columns
                 where table_name in ('price_versions', 'prices', 'usage_ledger')
                   and column_name ~ '(period|interval|recurr|renew|billing_cycle|frequency)'",
                &[],
            )
            .unwrap();
        assert_eq!(periodic.rows[0][0].as_deref(), Some("0"));
        // The database check and the Rust check agree on every name tried.
        for unit in [
            "reply",
            "token",
            "gb-month",
            "runner-minute",
            "month",
            "months",
            "day",
            "monthly",
            "seat",
            "seats",
            "per-seat",
            "plan",
            "subscription",
            "annual",
            "pro-plan",
            "request",
        ] {
            let db = c
                .query(
                    "select ($1 !~ '^(days?|weeks?|months?|quarters?|years?)$|(^|[_-])(subscriptions?|plans?|seats?|memberships?|recurring|daily|weekly|monthly|quarterly|yearly|annual|annually)([_-]|$)')::text",
                    &[Some(unit)],
                )
                .unwrap();
            let db_periodic = db.rows[0][0].as_deref() == Some("false");
            assert_eq!(db_periodic, is_periodic_unit(unit), "{unit}");
        }
    }

    #[test]
    fn queued_usage_reaches_the_ledger_once() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "queued");
        insert_price_version(&mut c, &version(1, 3, 7)).unwrap();
        let pool = Pool::new(opts(&pg, "queued"), 4);
        let ledger = Ledger::new(pool.clone());
        // One tenant with one agent.
        let (t, a) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        c.batch_execute(&format!(
            "insert into tenants (tenant_id) values ('{t}');
             insert into agents (agent_id, public_key, pairing_address, tenant_id)
             values ('{a}', 'k', 'addr', '{t}')"
        ))
        .unwrap();
        let by = |key: &str, q: u64| UsageEvent {
            agent_id: a.clone(),
            ..reply(key, &t, q)
        };

        // A retried producer enqueues the same request twice: one task.
        let ev = by("req-1", 2);
        let first = enqueue(&ledger.queue, &ev).unwrap();
        let second = enqueue(&ledger.queue, &ev).unwrap();
        assert!(first.created && !second.created);
        assert_eq!(first.id, second.id);
        let d = drain(&ledger.queue, &ledger.pool, "test-worker", 10).unwrap();
        assert_eq!(
            d,
            Drained {
                recorded: 1,
                ..Drained::default()
            }
        );
        assert_eq!(count(&mut c, "req-1"), 1);

        // At-least-once delivery: the same event delivered under a new task (as after a crash between
        // recording and completing) is a replay and adds nothing.
        let payload = ev.to_payload();
        ledger
            .queue
            .enqueue(&NewTask::new(
                QUEUE_AGENT,
                QUEUE_JOB,
                &payload,
                "req-1-redelivered",
            ))
            .unwrap();
        let d = drain(&ledger.queue, &ledger.pool, "test-worker", 10).unwrap();
        assert_eq!(d.replayed, 1);
        assert_eq!(count(&mut c, "req-1"), 1);

        // A usage event enqueued directly is recorded once, and the tenant's totals add up.
        enqueue(&ledger.queue, &by("req-2", 1)).unwrap();
        drain(&ledger.queue, &ledger.pool, "test-worker", 10).unwrap();
        let totals = tenant_totals(&mut c, &t).unwrap();
        assert_eq!(totals[0].amount_minor, 9);
        assert_eq!(totals[0].entries, 2);
    }
}
