//! Pay-as-you-go checkout (`platform/docs/billing.md`, "Collecting the advance", PRD P16 and P19).
//!
//! **Owner decision, 9 October 2026: mock the payment provider.** Every payment goes through the
//! [`PaymentProvider`] interface. [`MockProvider`] is the only implementation, and nothing outside it names
//! a vendor. The real provider is still to be chosen.
//!
//! **Balance.** A principal's balance is its credits minus its usage, both ledger rows that never change:
//! `balance_credits` holds settled payments, and `usage_ledger` holds metered usage. There is no mutable
//! counter. Both are keyed by the tenant, so every agent in a tenant draws on one balance and gets one
//! bill. A row written before the tenant key still counts as its agent's tenant's ([`billing::TENANT_ROWS`]).
//!
//! **Admission** ([`admit`]) happens before work starts. A request is admitted while the balance plus the
//! advance headroom is above zero. The headroom is an accepted advance while it is open (`credit.rs`), and
//! zero for everyone else: a principal without one pays before its first billable request. The request that
//! crosses zero completes and is billed, so the balance may go negative. While it is not above zero, every
//! billable request answers `402 Payment Required` with the amount owed and the billing page URL.
//! [`billable`] wraps a unit of work in that rule and records its usage on completion.
//!
//! **Checkout** ([`checkout`]) makes one payment of the amount owed plus any new prepaid amount, for example
//! 10.01 owed plus 5.00 prepaid is one payment of 15.01. **Settlement** ([`apply_settlement`]) verifies the
//! provider's signed notice and credits the payment once: a settlement key and the payment each have a
//! unique index, and the insert does nothing on conflict, so a replayed notice changes nothing.
//!
//! Every payment is one-off. No table or call can hold a period, an interval, or a recurring charge.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_pg::{Connection, Pool};
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use serde_json::Value;

use crate::billing::{self, BillingError, Recorded, UsageEvent};
use crate::wire::{self, Admit, BillingPage, MockSession, Settle};

/// Payments, credits, and the billing page links, part of Platform's master seed (`seed.rs`).
pub const PAYMENTS_DDL: &[&str] = &[
    "create table if not exists payments (
        payment_id uuid primary key,
        tenant_id text not null check (tenant_id ~ '^[A-Za-z0-9_.:-]{1,128}$'),
        currency text not null check (currency ~ '^[A-Z]{3}$'),
        owed_minor bigint not null check (owed_minor >= 0),
        prepaid_minor bigint not null check (prepaid_minor >= 0),
        amount_minor bigint not null check (amount_minor > 0 and amount_minor = owed_minor + prepaid_minor),
        provider text not null,
        provider_session text not null,
        created_at timestamptz not null default now()
    )",
    "create unique index if not exists payments_session on payments (provider, provider_session)",
    "create table if not exists balance_credits (
        credit_id uuid primary key default gen_random_uuid(),
        tenant_id text not null,
        currency text not null,
        amount_minor bigint not null check (amount_minor > 0),
        source text not null check (source in ('payment')),
        payment_id uuid not null references payments (payment_id),
        settlement_key text not null check (length(settlement_key) between 1 and 256),
        created_at timestamptz not null default now()
    )",
    "create unique index if not exists balance_credits_payment on balance_credits (payment_id)",
    "create unique index if not exists balance_credits_settlement on balance_credits (settlement_key)",
    "create index if not exists balance_credits_tenant on balance_credits (tenant_id, currency)",
    // Payments and credits never change, except the data move that re-keys an agent ID to its tenant.
    "create or replace trigger payments_immutable before update or delete on payments
        for each row execute function billing_rows_rekey_only()",
    "create or replace trigger balance_credits_immutable before update or delete on balance_credits
        for each row execute function billing_rows_rekey_only()",
    // SCOUT(platform-billing-fails-closed-with-reserved-admission) ADD: `create table if not exists admission_reservations
    // (usage_identity text primary key, tenant_id text not null, amount_minor bigint not null, status text not null check
    // (status in ('pending','settled','released')), created_at timestamptz not null default now())`; the primary key on
    // the usage identity makes settle and release happen exactly once.
    "create table if not exists billing_links (
        billing_id text primary key check (billing_id ~ '^[A-Za-z0-9_-]{43}$'),
        tenant_id text not null unique,
        created_at timestamptz not null default now()
    )",
];

/// The largest prepaid amount one checkout takes, in minor units.
pub const MAX_PREPAID_MINOR: u64 = 1_000_000;

#[derive(Debug)]
pub enum PaymentError {
    Billing(BillingError),
    Invalid(String),
    /// No billing link, payment, or session has this ID.
    Unknown,
    /// The settlement notice did not verify. Nothing was applied.
    Forged,
    /// The notice verified but does not match the payment it names.
    Mismatch(String),
    /// The browser does not hold the billing role for this principal.
    Forbidden,
}

impl fmt::Display for PaymentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PaymentError::Billing(e) => write!(f, "{e}"),
            PaymentError::Invalid(m) => write!(f, "invalid: {m}"),
            PaymentError::Unknown => write!(f, "unknown"),
            PaymentError::Forged => write!(f, "the settlement notice does not verify"),
            PaymentError::Mismatch(m) => write!(f, "the settlement does not match: {m}"),
            PaymentError::Forbidden => {
                write!(f, "this browser holds no billing role for this page")
            }
        }
    }
}

impl From<BillingError> for PaymentError {
    fn from(e: BillingError) -> Self {
        PaymentError::Billing(e)
    }
}

impl From<melt_pg::PgError> for PaymentError {
    fn from(e: melt_pg::PgError) -> Self {
        PaymentError::Billing(BillingError::Pg(e))
    }
}

type Result<T> = std::result::Result<T, PaymentError>;

// ---- The provider interface ----

/// A one-off payment session the provider opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub session_id: String,
    /// Where the payer goes to pay, as a path on Platform's origin or a full URL.
    pub pay_url: String,
}

/// What a verified settlement notice says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    pub session_id: String,
    pub amount_minor: u64,
    pub currency: String,
    /// The provider's ID for this settlement. A replayed notice carries the same one.
    pub settlement_key: String,
}

/// A payment provider. Every session is for one amount, paid once. There is no recurring call.
pub trait PaymentProvider: Send + Sync {
    /// The provider's name as Platform records it.
    fn name(&self) -> &'static str;
    /// Open a session to collect `amount_minor` of `currency` once, for Platform's `payment_id`.
    fn open_session(&self, payment_id: &str, amount_minor: u64, currency: &str) -> Result<Session>;
    /// Verify a settlement notice and say what it settles. A forged or altered notice is refused.
    fn verify_settlement(&self, notice: &str) -> Result<Settlement>;
}

/// The mock payment provider: local, deterministic, no network. It remembers its sessions in memory. Its
/// confirmation step ([`MockProvider::confirm`]) stands in for a payer paying, and returns the signed notice
/// it would deliver. Its signing key is made at start and its public half is what Platform verifies with.
pub struct MockProvider {
    key: SigningKey,
    sessions: Mutex<HashMap<String, (u64, String)>>,
}

impl MockProvider {
    pub fn new(key: SigningKey) -> MockProvider {
        MockProvider {
            key,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// The amount and currency of an open session.
    pub fn session(&self, session_id: &str) -> Option<(u64, String)> {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(session_id)
            .cloned()
    }

    /// The payer paid. Returns the settlement notice. Confirming again returns the same notice, as a
    /// provider that delivers a notice twice would.
    pub fn confirm(&self, session_id: &str) -> Result<String> {
        let (amount, currency) = self.session(session_id).ok_or(PaymentError::Unknown)?;
        let payload = serde_json::json!({
            "provider": self.name(),
            "session_id": session_id,
            "amount_minor": amount,
            "currency": currency,
            "settlement_id": format!("mock-settlement-{session_id}"),
        })
        .to_string();
        Ok(self.sign_notice(&payload))
    }

    fn sign_notice(&self, payload: &str) -> String {
        // Sign in the low-S form. The verifier refuses the other encoding, as token verification does.
        let sig: Signature = self.key.sign(payload.as_bytes());
        let sig = sig.normalize_s();
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(payload),
            URL_SAFE_NO_PAD.encode(sig.to_bytes())
        )
    }
}

impl PaymentProvider for MockProvider {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn open_session(&self, payment_id: &str, amount_minor: u64, currency: &str) -> Result<Session> {
        let session_id = format!("mock-session-{payment_id}");
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(session_id.clone(), (amount_minor, currency.to_string()));
        Ok(Session {
            pay_url: format!("/mock-pay/{session_id}"),
            session_id,
        })
    }

    fn verify_settlement(&self, notice: &str) -> Result<Settlement> {
        verify_notice(self.key.verifying_key(), self.name(), notice)
    }
}

/// Check a notice's signature with `key`, then read it.
fn verify_notice(key: &VerifyingKey, provider: &str, notice: &str) -> Result<Settlement> {
    let (payload, sig) = notice.trim().split_once('.').ok_or(PaymentError::Forged)?;
    let payload = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| PaymentError::Forged)?;
    let sig = URL_SAFE_NO_PAD
        .decode(sig)
        .ok()
        .and_then(|s| Signature::from_slice(&s).ok())
        .ok_or(PaymentError::Forged)?;
    // A signature has two valid encodings, `s` and `n - s`. Accept only the low one, so a notice has one string.
    if sig.normalize_s() != sig {
        return Err(PaymentError::Forged);
    }
    key.verify(&payload, &sig)
        .map_err(|_| PaymentError::Forged)?;
    let doc: Value = serde_json::from_slice(&payload).map_err(|_| PaymentError::Forged)?;
    if doc["provider"] != provider {
        return Err(PaymentError::Forged);
    }
    let text = |k: &str| {
        doc[k]
            .as_str()
            .map(str::to_string)
            .ok_or(PaymentError::Forged)
    };
    Ok(Settlement {
        session_id: text("session_id")?,
        amount_minor: doc["amount_minor"].as_u64().ok_or(PaymentError::Forged)?,
        currency: text("currency")?,
        settlement_key: text("settlement_id")?,
    })
}

/// The provider Platform uses, and the mock's own handle for its confirmation step.
pub struct Payments {
    pub provider: Arc<dyn PaymentProvider>,
    pub mock: Arc<MockProvider>,
}

impl Payments {
    /// The mock, with a fresh signing key. Its sessions and key last as long as this process.
    pub fn mock() -> std::result::Result<Payments, String> {
        let key =
            melt_auth::token::generate_signing_key().map_err(|e| format!("no randomness: {e}"))?;
        let mock = Arc::new(MockProvider::new(key));
        Ok(Payments {
            provider: mock.clone(),
            mock,
        })
    }
}

// ---- Balance and admission ----

/// A principal's balance in one currency: credits minus usage, in minor units. It may be negative.
pub fn balance(c: &mut Connection, tenant_id: &str, currency: &str) -> Result<i64> {
    let r = c.query(
        &format!(
            "select (coalesce((select sum(amount_minor) from balance_credits where {t} and currency = $2), 0)
                   - coalesce((select sum(amount_minor) from usage_ledger where {t} and currency = $2), 0))::text",
            t = billing::TENANT_ROWS
        ),
        &[Some(tenant_id), Some(currency)],
    )?;
    r.rows[0][0]
        .as_deref()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| PaymentError::Invalid("the balance does not fit".into()))
}

/// How far below zero a principal may go before it must pay: its accepted advance while it is open, and
/// zero for everyone else (`credit.rs`).
pub fn advance_headroom(c: &mut Connection, tenant_id: &str, currency: &str) -> Result<i64> {
    crate::credit::headroom(c, tenant_id, currency)
}

/// The `402 Payment Required` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentRequired {
    pub owed_minor: u64,
    pub currency: String,
    pub billing_url: String,
}

impl PaymentRequired {
    /// The machine-readable body: the amount owed and the billing page URL.
    pub fn body(&self) -> Value {
        serde_json::json!({
            "error": "payment_required",
            "amount_owed": { "minor": self.owed_minor, "currency": self.currency },
            "billing_url": self.billing_url,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Admitted,
    PaymentRequired(PaymentRequired),
}

/// The currency the version in force prices this service and unit in.
fn priced_currency(c: &mut Connection, service: &str, unit: &str) -> Result<String> {
    let r = c.query(
        "select v.currency from prices p join price_versions v on v.version = p.price_version
         where p.price_version = (select max(version) from price_versions) and p.service = $1 and p.unit = $2",
        &[Some(service), Some(unit)],
    )?;
    r.rows
        .first()
        .and_then(|row| row[0].clone())
        .ok_or_else(|| {
            PaymentError::Billing(BillingError::NotPriced {
                service: service.into(),
                unit: unit.into(),
            })
        })
}

/// The billing page link for a principal, made on first use. Its ID is random and carries no credential.
pub fn billing_link(c: &mut Connection, tenant_id: &str) -> Result<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| PaymentError::Invalid(format!("no randomness: {e}")))?;
    let fresh = URL_SAFE_NO_PAD.encode(raw);
    c.query(
        "insert into billing_links (billing_id, tenant_id) values ($1, $2) on conflict (tenant_id) do nothing",
        &[Some(&fresh), Some(tenant_id)],
    )?;
    let r = c.query(
        "select billing_id from billing_links where tenant_id = $1",
        &[Some(tenant_id)],
    )?;
    r.rows
        .first()
        .and_then(|row| row[0].clone())
        .ok_or(PaymentError::Unknown)
}

// SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: admission is a read with no lock or hold. Make
// it a reservation: take a per-tenant lock, count balance + headroom minus open reservations, and insert a pending
// reservation keyed by the usage identity, all in the caller's transaction; add `settle_reservation` and
// `release_reservation` (each exactly once) and a sweep that releases reservations orphaned by a crash.
/// Decide, before work starts, whether a billable request may run. `origin` builds the billing page URL.
pub fn admit(
    c: &mut Connection,
    origin: &str,
    tenant_id: &str,
    service: &str,
    unit: &str,
) -> Result<Admission> {
    let currency = priced_currency(c, service, unit)?;
    let balance = balance(c, tenant_id, &currency)?;
    if balance + advance_headroom(c, tenant_id, &currency)? > 0 {
        return Ok(Admission::Admitted);
    }
    let link = billing_link(c, tenant_id)?;
    Ok(Admission::PaymentRequired(PaymentRequired {
        owed_minor: balance.min(0).unsigned_abs(),
        currency,
        billing_url: format!("{origin}/billing/{link}"),
    }))
}

// SCOUT(platform-edge-hygiene-and-dead-surface) REMOVE: `Billed` and `billable` below are `#[allow(dead_code)]` with
// no shipped caller (only tests, e.g. `credit.rs` tests); delete them or move them to the test module.
/// What [`billable`] did.
// Dave and tasks call the gate when they ship; until then only the tests do.
#[allow(dead_code)]
#[derive(Debug)]
pub enum Billed<T> {
    /// The work ran and its usage was recorded.
    Done(T, Box<Recorded>),
    /// The work did not run.
    PaymentRequired(PaymentRequired),
}

/// The gate every billable service puts around its work: admit before the work starts, then record the
/// usage once the work completes. A request admitted before the balance crossed zero completes and is
/// billed, even when that takes the balance below zero.
#[allow(dead_code)]
pub fn billable<T>(
    c: &mut Connection,
    origin: &str,
    usage: &UsageEvent,
    work: impl FnOnce() -> T,
) -> Result<Billed<T>> {
    // SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: admit takes a reservation key (the usage identity)
    // here; then `billing::record` must settle that reservation, not post beside it. Its test callers (credit.rs tests,
    // and this file's billable tests) change with the new signature, unless the other feature deletes `billable`.
    match admit(c, origin, &usage.tenant_id, &usage.service, &usage.unit)? {
        Admission::PaymentRequired(p) => Ok(Billed::PaymentRequired(p)),
        Admission::Admitted => {
            let out = work();
            let recorded = billing::record(c, usage)?;
            Ok(Billed::Done(out, Box::new(recorded)))
        }
    }
}

// ---- Checkout and settlement ----

/// A checkout: one payment of what is owed plus a new prepaid amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    pub payment_id: String,
    pub currency: String,
    pub owed_minor: u64,
    pub prepaid_minor: u64,
    pub amount_minor: u64,
    pub session: Session,
}

impl Checkout {
    pub fn body(&self, origin: &str) -> Value {
        let pay_url = if self.session.pay_url.starts_with('/') {
            format!("{origin}{}", self.session.pay_url)
        } else {
            self.session.pay_url.clone()
        };
        serde_json::json!({
            "payment_id": self.payment_id,
            "currency": self.currency,
            "owed_minor": self.owed_minor,
            "prepaid_minor": self.prepaid_minor,
            "amount_minor": self.amount_minor,
            "pay_url": pay_url,
        })
    }
}

/// The principal and the amount owed behind a billing page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub tenant_id: String,
    pub currency: String,
    pub owed_minor: u64,
    pub balance_minor: i64,
}

fn tenant_of_link(c: &mut Connection, billing_id: &str) -> Result<String> {
    // A link made before the tenant key names an agent; it is that agent's tenant's page.
    let r = c.query(
        "select coalesce(a.tenant_id::text, l.tenant_id) from billing_links l
         left join agents a on a.agent_id::text = l.tenant_id where l.billing_id = $1",
        &[Some(billing_id)],
    )?;
    r.rows
        .first()
        .and_then(|row| row[0].clone())
        .ok_or(PaymentError::Unknown)
}

/// The currency payments are taken in: the one the version in force uses.
fn checkout_currency(c: &mut Connection) -> Result<String> {
    let r = c.query(
        "select currency from price_versions order by version desc limit 1",
        &[],
    )?;
    r.rows
        .first()
        .and_then(|row| row[0].clone())
        .ok_or_else(|| PaymentError::Invalid("no price version is in force".into()))
}

/// The tenant behind a billing link, when the browser may bill for it: its session names the role
/// `billing:<tenant>`, and its address is still the current, unrevoked pairing address of an agent in that
/// tenant.
/// The second check runs on every request, so a recovery takes the role away at once.
pub fn authorize(
    c: &mut Connection,
    billing_id: &str,
    address: &str,
    scopes: &[&str],
) -> Result<String> {
    let tenant = tenant_of_link(c, billing_id)?;
    if !scopes.contains(&format!("billing:{tenant}").as_str()) {
        return Err(PaymentError::Forbidden);
    }
    let r = c.query(
        "select 1 from agents a join pairings p on p.address = a.pairing_address
         where a.tenant_id::text = $1 and a.pairing_address = $2 and p.revoked_at is null
         and a.retired_at is null",
        &[Some(&tenant), Some(address)],
    )?;
    if r.rows.is_empty() {
        return Err(PaymentError::Forbidden);
    }
    Ok(tenant)
}

/// What the billing page shows.
pub fn page(c: &mut Connection, billing_id: &str) -> Result<Page> {
    let tenant_id = tenant_of_link(c, billing_id)?;
    let currency = checkout_currency(c)?;
    let balance = balance(c, &tenant_id, &currency)?;
    Ok(Page {
        tenant_id,
        currency,
        owed_minor: balance.min(0).unsigned_abs(),
        balance_minor: balance,
    })
}

/// Read a checkout request: `{"prepaid_minor": n}` and nothing else, so no period or interval can ride
/// along.
pub fn parse_checkout_request(text: &str) -> Result<u64> {
    let doc: Value = serde_json::from_str(text)
        .map_err(|_| PaymentError::Invalid("the request is not JSON".into()))?;
    let map = doc
        .as_object()
        .ok_or_else(|| PaymentError::Invalid("the request is an object".into()))?;
    if let Some(extra) = map.keys().find(|k| *k != "prepaid_minor") {
        return Err(PaymentError::Invalid(format!(
            "unknown field {extra:?}. A payment is one amount, paid once; there is no subscription"
        )));
    }
    map.get("prepaid_minor")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            PaymentError::Invalid("prepaid_minor is a whole number of minor units".into())
        })
}

/// Open one payment for a principal: what it owes now, plus `prepaid_minor` of new balance.
pub fn checkout(
    c: &mut Connection,
    provider: &dyn PaymentProvider,
    tenant_id: &str,
    prepaid_minor: u64,
) -> Result<Checkout> {
    if prepaid_minor > MAX_PREPAID_MINOR {
        return Err(PaymentError::Invalid(format!(
            "a checkout takes at most {MAX_PREPAID_MINOR} minor units of new balance"
        )));
    }
    let currency = checkout_currency(c)?;
    let owed_minor = balance(c, tenant_id, &currency)?.min(0).unsigned_abs();
    let amount_minor = owed_minor + prepaid_minor;
    if amount_minor == 0 {
        return Err(PaymentError::Invalid(
            "nothing is owed, so choose a prepaid amount".into(),
        ));
    }
    let payment_id = uuid::Uuid::new_v4().to_string();
    let session = provider.open_session(&payment_id, amount_minor, &currency)?;
    let (owed, prepaid, amount) = (
        owed_minor.to_string(),
        prepaid_minor.to_string(),
        amount_minor.to_string(),
    );
    c.query(
        "insert into payments (payment_id, tenant_id, currency, owed_minor, prepaid_minor, amount_minor, provider, provider_session)
         values ($1::uuid, $2, $3, $4::bigint, $5::bigint, $6::bigint, $7, $8)",
        &[Some(&payment_id), Some(tenant_id), Some(&currency), Some(&owed), Some(&prepaid), Some(&amount), Some(provider.name()), Some(&session.session_id)],
    )?;
    Ok(Checkout {
        payment_id,
        currency,
        owed_minor,
        prepaid_minor,
        amount_minor,
        session,
    })
}

/// A settlement Platform applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credit {
    pub credit_id: String,
    pub tenant_id: String,
    pub payment_id: String,
    pub amount_minor: u64,
    pub currency: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    New(Credit),
    /// The payment was settled before. This is the original credit, unchanged.
    Replayed(Credit),
}

fn credit_of(row: &[Option<String>]) -> Credit {
    let s = |i: usize| row[i].clone().unwrap_or_default();
    Credit {
        credit_id: s(0),
        tenant_id: s(1),
        payment_id: s(2),
        amount_minor: s(3).parse().unwrap_or(0),
        currency: s(4),
    }
}

/// Verify a provider's settlement notice and credit its payment, once.
pub fn apply_settlement(
    c: &mut Connection,
    provider: &dyn PaymentProvider,
    notice: &str,
) -> Result<Applied> {
    let s = provider.verify_settlement(notice)?;
    let r = c.query(
        "select payment_id::text, amount_minor::text, currency from payments where provider = $1 and provider_session = $2",
        &[Some(provider.name()), Some(&s.session_id)],
    )?;
    let Some(row) = r.rows.first() else {
        return Err(PaymentError::Unknown);
    };
    let payment_id = row[0].clone().unwrap_or_default();
    if row[1].as_deref() != Some(&s.amount_minor.to_string())
        || row[2].as_deref() != Some(&s.currency)
    {
        return Err(PaymentError::Mismatch(format!(
            "the notice settles {} {} for a payment of {} {}",
            s.amount_minor,
            s.currency,
            row[1].as_deref().unwrap_or(""),
            row[2].as_deref().unwrap_or("")
        )));
    }
    const COLUMNS: &str =
        "credit_id::text, tenant_id, payment_id::text, amount_minor::text, currency";
    let inserted = c.query(
        &format!(
            "insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
             select tenant_id, currency, amount_minor, 'payment', payment_id, $2 from payments where payment_id = $1::uuid
             on conflict do nothing
             returning {COLUMNS}"
        ),
        &[Some(&payment_id), Some(&s.settlement_key)],
    )?;
    if let Some(row) = inserted.rows.first() {
        return Ok(Applied::New(credit_of(row)));
    }
    let existing = c.query(
        &format!("select {COLUMNS} from balance_credits where payment_id = $1::uuid"),
        &[Some(&payment_id)],
    )?;
    match existing.rows.first() {
        Some(row) => Ok(Applied::Replayed(credit_of(row))),
        None => Err(PaymentError::Mismatch(
            "this settlement key already settled another payment".into(),
        )),
    }
}

// ---- The worker's operations ----

fn applied_body(a: &Applied, notice: Option<&str>) -> Value {
    let (how, credit) = match a {
        Applied::New(c) => ("new", c),
        Applied::Replayed(c) => ("replayed", c),
    };
    let mut doc = serde_json::json!({
        "applied": how,
        "payment_id": credit.payment_id,
        "amount_minor": credit.amount_minor,
        "currency": credit.currency,
    });
    if let Some(n) = notice {
        doc["notice"] = n.into();
    }
    doc
}

/// The worker's payment operations, for the API to call. Each body is a JSON record from `wire.rs`:
/// - `billing.admit`: [`Admit`] -> 200 `{"admitted": true}`, or 402 with the JSON body. The agent's tenant
///   is looked up; an agent with no tenant yet is refused with 400.
/// - `billing.page`: [`BillingPage`] -> 200 JSON `{owed_minor, balance_minor, currency}`; 403 when the
///   browser at `address` holds no billing role for the page's principal; 404.
/// - `billing.checkout`: [`wire::Checkout`], whose `request` is `{"prepaid_minor": n}` -> 201 JSON checkout; 403;
///   400; 404.
/// - `payments.settle`: [`Settle`] -> 200 JSON `{applied: new|replayed, ...}`; 401 forged; 404; 409.
/// - `mockpay.show`: [`MockSession`] -> 200 JSON `{amount_minor, currency}`; 404.
/// - `mockpay.confirm`: [`MockSession`] -> the mock's payer pays, and its notice is applied as
///   `payments.settle` would; the answer carries the notice.
///
/// A refusal is `{"error", "message"}`. A body that does not parse answers 400. All answer 503 without a
/// database.
pub fn handle(
    op: &str,
    body: &str,
    pool: Option<&Pool>,
    payments: Option<&Payments>,
) -> (u16, String) {
    let refused = |status: u16, error: &str, message: &str| {
        let doc = serde_json::json!({ "error": error, "message": message });
        (status, doc.to_string())
    };
    let (Some(pool), Some(payments)) = (pool, payments) else {
        return refused(503, "payments_unavailable", "payments need the database");
    };
    let mut c = match pool.get(Duration::from_secs(5)) {
        Ok(c) => c,
        Err(_) => return refused(500, "refused", ""),
    };
    let provider = payments.provider.as_ref();
    let result: Result<(u16, String)> = match op {
        // SCOUT(platform-edge-hygiene-and-dead-surface) REMOVE: `billing.admit` has no edge caller; delete this arm,
        // its doc bullet above, `wire::Admit`, and its name in `worker.rs` handle.
        "billing.admit" => request::<Admit>(body).and_then(|r| {
            billing::tenant_of_agent(&mut c, &r.agent)
                .map_err(PaymentError::from)
                .and_then(|t| {
                    t.ok_or_else(|| PaymentError::Invalid("the agent has no tenant yet".into()))
                })
                // SCOUT(platform-billing-fails-closed-with-reserved-admission) EDIT: this call changes with the new admit signature (a
                // reservation key), unless the `billing.admit` arm is deleted first.
                .and_then(|tenant| admit(&mut c, &r.origin, &tenant, &r.service, &r.unit))
                .map(|a| match a {
                    Admission::Admitted => (200, serde_json::json!({ "admitted": true }).to_string()),
                    Admission::PaymentRequired(p) => (402, p.body().to_string()),
                })
        }),
        "billing.page" => request::<BillingPage>(body).and_then(|r| {
            let list: Vec<&str> = r.scopes.iter().map(String::as_str).collect();
            authorize(&mut c, &r.billing_id, &r.address, &list)
                .and_then(|_| page(&mut c, &r.billing_id))
                .map(|p| {
                    let doc = serde_json::json!({ "owed_minor": p.owed_minor, "balance_minor": p.balance_minor, "currency": p.currency });
                    (200, doc.to_string())
                })
        }),
        "billing.checkout" => request::<wire::Checkout>(body).and_then(|r| {
            let list: Vec<&str> = r.scopes.iter().map(String::as_str).collect();
            authorize(&mut c, &r.billing_id, &r.address, &list).and_then(|tenant| {
                let prepaid = parse_checkout_request(&r.request)?;
                checkout(&mut c, provider, &tenant, prepaid)
                    .map(|k| (201, k.body(&r.origin).to_string()))
            })
        }),
        "payments.settle" => request::<Settle>(body).and_then(|r| {
            apply_settlement(&mut c, provider, &r.notice)
                .map(|a| (200, applied_body(&a, None).to_string()))
        }),
        "mockpay.show" => request::<MockSession>(body).and_then(|r| {
            payments
                .mock
                .session(r.session_id.trim())
                .map(|(amount, currency)| {
                    (
                        200,
                        serde_json::json!({ "amount_minor": amount, "currency": currency })
                            .to_string(),
                    )
                })
                .ok_or(PaymentError::Unknown)
        }),
        "mockpay.confirm" => request::<MockSession>(body).and_then(|r| {
            payments
                .mock
                .confirm(r.session_id.trim())
                .and_then(|notice| {
                    apply_settlement(&mut c, provider, &notice)
                        .map(|a| (200, applied_body(&a, Some(&notice)).to_string()))
                })
        }),
        _ => Err(PaymentError::Invalid("unknown operation".into())),
    };
    match result {
        Ok(answer) => answer,
        Err(PaymentError::Invalid(m)) => refused(400, "refused", &m),
        Err(PaymentError::Unknown) => refused(404, "unknown", ""),
        Err(PaymentError::Forbidden) => refused(403, "refused", "forbidden"),
        Err(PaymentError::Forged) => {
            refused(401, "refused", "the settlement notice does not verify")
        }
        Err(PaymentError::Mismatch(m)) => refused(409, "refused", &m),
        Err(PaymentError::Billing(BillingError::NotPriced { service, unit })) => {
            refused(400, "refused", &format!("no price for {service}/{unit}"))
        }
        Err(PaymentError::Billing(_)) => refused(500, "refused", ""),
    }
}

/// Read one operation body, or refuse it with 400.
fn request<T: serde::de::DeserializeOwned>(body: &str) -> Result<T> {
    wire::parse(body.as_bytes())
        .ok_or_else(|| PaymentError::Invalid("the operation body is malformed".into()))
}

#[cfg(test)]
mod tests {
    //! Pay as you go against a real Postgres seeded by Platform's master seed, with the mock provider.
    //! The prices are test prices.

    use super::*;
    use crate::billing::{insert_price_version, Price, PriceVersion};
    use melt_core::Redacted;
    use melt_pg::ConnectOptions;
    use melt_runtime::testpg::{TestPg, USER};

    const ORIGIN: &str = "https://app.superfield.test";

    fn seeded(pg: &TestPg, db: &str) -> Connection {
        pg.psql(&format!("create database {db}")).unwrap();
        let mut c = Connection::connect(&ConnectOptions {
            host: pg.host.into(),
            port: pg.port,
            user: USER.into(),
            password: Redacted::new(pg.password.clone()),
            database: db.into(),
            timeout: Some(Duration::from_secs(30)),
            statement_timeout: None,
        })
        .unwrap();
        crate::seed::apply(&mut c).unwrap();
        // One reply costs 15.01, so a 5.00 balance ends 10.01 short after one reply.
        insert_price_version(
            &mut c,
            &PriceVersion {
                version: 1,
                currency: "USD".into(),
                prices: vec![Price {
                    service: "dave".into(),
                    unit: "reply".into(),
                    unit_price_minor: 1501,
                }],
            },
        )
        .unwrap();
        c
    }

    fn reply(key: &str) -> UsageEvent {
        UsageEvent {
            idempotency_key: key.into(),
            tenant_id: "agent-a".into(),
            agent_id: "agent-a.agent".into(),
            service: "dave".into(),
            unit: "reply".into(),
            quantity: 1,
            model: None,
        }
    }

    /// Pay through the provider interface: open the checkout, let the mock's payer confirm, apply the notice.
    fn pay(c: &mut Connection, p: &Payments, prepaid: u64) -> (Checkout, String, Applied) {
        let k = checkout(c, p.provider.as_ref(), "agent-a", prepaid).unwrap();
        let notice = p.mock.confirm(&k.session.session_id).unwrap();
        let applied = apply_settlement(c, p.provider.as_ref(), &notice).unwrap();
        (k, notice, applied)
    }

    fn required(c: &mut Connection, key: &str) -> PaymentRequired {
        match billable(c, ORIGIN, &reply(key), || ()).unwrap() {
            Billed::PaymentRequired(p) => p,
            Billed::Done(..) => panic!("{key} was admitted"),
        }
    }

    #[test]
    fn spend_past_the_balance_then_pay_what_is_owed_plus_a_new_balance() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "payg");
        let p = Payments::mock().unwrap();

        // Pay as you go: a new principal pays before its first billable request.
        let first = required(&mut c, "r-0");
        assert_eq!((first.owed_minor, first.currency.as_str()), (0, "USD"));
        assert!(first.billing_url.starts_with(&format!("{ORIGIN}/billing/")));

        // Buy a 5.00 prepaid balance.
        let (k, _, applied) = pay(&mut c, &p, 500);
        assert_eq!((k.owed_minor, k.amount_minor), (0, 500));
        assert!(matches!(applied, Applied::New(_)));
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 500);

        // The request that crosses the balance completes and is billed.
        let mut ran = false;
        let done = billable(&mut c, ORIGIN, &reply("r-1"), || ran = true).unwrap();
        assert!(ran && matches!(done, Billed::Done(..)));
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), -1001);

        // Every later billable request answers 402 with the amount owed and the billing page, and the work
        // does not run.
        for key in ["r-2", "r-3"] {
            let mut ran = false;
            let r = billable(&mut c, ORIGIN, &reply(key), || ran = true).unwrap();
            let Billed::PaymentRequired(pr) = r else {
                panic!("{key} was admitted")
            };
            assert!(!ran);
            assert_eq!(pr.owed_minor, 1001);
            assert_eq!(
                pr.billing_url, first.billing_url,
                "one billing page per principal"
            );
            let body = pr.body();
            assert_eq!(body["amount_owed"]["minor"], 1001);
            assert_eq!(body["amount_owed"]["currency"], "USD");
            assert_eq!(body["billing_url"], first.billing_url.as_str());
        }
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), -1001);

        // The billing page shows what is owed. One payment of 10.01 owed plus 5.00 is 15.01.
        let link = first.billing_url.rsplit('/').next().unwrap();
        assert_eq!(page(&mut c, link).unwrap().owed_minor, 1001);
        let (k, _, _) = pay(&mut c, &p, 500);
        assert_eq!(
            (k.owed_minor, k.prepaid_minor, k.amount_minor),
            (1001, 500, 1501)
        );
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 500);

        // Admission resumes.
        assert!(matches!(
            billable(&mut c, ORIGIN, &reply("r-4"), || ()).unwrap(),
            Billed::Done(..)
        ));
    }

    #[test]
    fn two_agents_in_one_tenant_share_one_balance_and_one_bill() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "shared");
        let (t, a1, a2) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        // A second agent in a tenant has no product path yet, so the test places it there directly.
        c.batch_execute(&format!(
            "insert into tenants (tenant_id) values ('{t}');
             insert into agents (agent_id, public_key, pairing_address, tenant_id)
             values ('{a1}', 'k1', 'addr-1', '{t}'), ('{a2}', 'k2', 'addr-2', '{t}')"
        ))
        .unwrap();
        let by = |agent: &str, key: &str| UsageEvent {
            idempotency_key: key.into(),
            tenant_id: t.clone(),
            agent_id: agent.into(),
            service: "dave".into(),
            unit: "reply".into(),
            quantity: 1,
            model: None,
        };
        let p = Payments::mock().unwrap();
        let k = checkout(&mut c, p.provider.as_ref(), &t, 2000).unwrap();
        let notice = p.mock.confirm(&k.session.session_id).unwrap();
        apply_settlement(&mut c, p.provider.as_ref(), &notice).unwrap();

        // Both agents draw on the one balance: 20.00, then 4.99 left, then 10.02 below zero.
        assert!(matches!(
            billable(&mut c, ORIGIN, &by(&a1, "a1-1"), || ()).unwrap(),
            Billed::Done(..)
        ));
        assert_eq!(balance(&mut c, &t, "USD").unwrap(), 499);
        assert!(matches!(
            billable(&mut c, ORIGIN, &by(&a2, "a2-1"), || ()).unwrap(),
            Billed::Done(..)
        ));
        assert_eq!(balance(&mut c, &t, "USD").unwrap(), -1002);

        // One 402 for the tenant: both agents see the same amount and the same billing page.
        let one = |agent: &str, key: &str, c: &mut Connection| match billable(
            c,
            ORIGIN,
            &by(agent, key),
            || (),
        )
        .unwrap()
        {
            Billed::PaymentRequired(p) => p,
            Billed::Done(..) => panic!("{key} was admitted"),
        };
        let (r1, r2) = (one(&a1, "a1-2", &mut c), one(&a2, "a2-2", &mut c));
        assert_eq!(r1, r2);
        assert_eq!(r1.owed_minor, 1002);
        let link = r1.billing_url.rsplit('/').next().unwrap().to_string();
        assert_eq!(page(&mut c, &link).unwrap().tenant_id, t);

        // Each usage row names the tenant it bills and the agent that caused it.
        let rows = c
            .query(
                "select agent_id from usage_ledger where tenant_id = $1 order by idempotency_key",
                &[Some(&t)],
            )
            .unwrap()
            .rows;
        assert_eq!(rows, vec![vec![Some(a1.clone())], vec![Some(a2.clone())]]);

        // One payment clears the tenant's bill, and both agents are admitted again.
        let k = checkout(&mut c, p.provider.as_ref(), &t, 500).unwrap();
        assert_eq!(k.amount_minor, 1502);
        let notice = p.mock.confirm(&k.session.session_id).unwrap();
        apply_settlement(&mut c, p.provider.as_ref(), &notice).unwrap();
        assert_eq!(balance(&mut c, &t, "USD").unwrap(), 500);
        // SCOUT(platform-billing-fails-closed-with-reserved-admission) TEST: pass a reservation key with the new admit signature,
        // and release it so the test leaves no open reservation.
        assert_eq!(
            admit(&mut c, ORIGIN, &t, "dave", "reply").unwrap(),
            Admission::Admitted
        );
    }

    #[test]
    fn a_replayed_settlement_is_applied_once() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "replay");
        let p = Payments::mock().unwrap();
        let (k, notice, first) = pay(&mut c, &p, 700);
        let again = apply_settlement(&mut c, p.provider.as_ref(), &notice).unwrap();
        let Applied::Replayed(credit) = &again else {
            panic!("{again:?}")
        };
        let Applied::New(original) = &first else {
            panic!("{first:?}")
        };
        assert_eq!(credit, original);
        // The mock delivers the same notice when it confirms twice.
        assert_eq!(p.mock.confirm(&k.session.session_id).unwrap(), notice);
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 700);
        let rows = c
            .query("select count(*)::text from balance_credits", &[])
            .unwrap();
        assert_eq!(rows.rows[0][0].as_deref(), Some("1"));
        // Credits never change in place.
        assert!(c
            .batch_execute("update balance_credits set amount_minor = 1")
            .is_err());
    }

    #[test]
    fn a_high_s_notice_is_refused_so_a_notice_has_one_string() {
        let p = MockProvider::new(melt_auth::token::generate_signing_key().unwrap());
        let s = p.open_session("pay-1", 500, "USD").unwrap();
        let notice = p.confirm(&s.session_id).unwrap();
        let (payload, sig) = notice.split_once('.').unwrap();
        let sig = Signature::from_slice(&URL_SAFE_NO_PAD.decode(sig).unwrap()).unwrap();
        assert_eq!(sig.normalize_s(), sig, "the mock signs the low-S form");
        // The same signature with `s` replaced by `n - s` verifies mathematically, and must still be refused.
        let (r, s) = sig.split_scalars();
        let high = Signature::from_scalars(r.to_bytes(), (-*s).to_bytes()).unwrap();
        assert_ne!(high, sig);
        let twin = format!("{payload}.{}", URL_SAFE_NO_PAD.encode(high.to_bytes()));
        assert!(matches!(
            p.verify_settlement(&twin),
            Err(PaymentError::Forged)
        ));
        assert!(p.verify_settlement(&notice).is_ok());
    }

    #[test]
    fn forged_and_tampered_settlements_are_refused() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "forged");
        let p = Payments::mock().unwrap();
        let k = checkout(&mut c, p.provider.as_ref(), "agent-a", 500).unwrap();
        let notice = p.mock.confirm(&k.session.session_id).unwrap();

        // Signed by another key.
        let other = MockProvider::new(melt_auth::token::generate_signing_key().unwrap());
        other.open_session(&k.payment_id, 500, "USD").unwrap();
        let forged = other.confirm(&k.session.session_id).unwrap();
        assert!(matches!(
            apply_settlement(&mut c, p.provider.as_ref(), &forged),
            Err(PaymentError::Forged)
        ));

        // A genuine signature over a payload someone changed: a larger amount.
        let (payload, sig) = notice.split_once('.').unwrap();
        let mut doc: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        doc["amount_minor"] = 50_000.into();
        let tampered = format!("{}.{sig}", URL_SAFE_NO_PAD.encode(doc.to_string()));
        assert!(matches!(
            apply_settlement(&mut c, p.provider.as_ref(), &tampered),
            Err(PaymentError::Forged)
        ));
        for junk in ["", "no-dot", "a.b", &format!("{payload}.")] {
            assert!(
                apply_settlement(&mut c, p.provider.as_ref(), junk).is_err(),
                "{junk:?}"
            );
        }
        // A genuine notice for a session Platform never opened.
        let stray = p.mock.open_session("not-a-payment", 500, "USD").unwrap();
        let unknown = p.mock.confirm(&stray.session_id).unwrap();
        assert!(matches!(
            apply_settlement(&mut c, p.provider.as_ref(), &unknown),
            Err(PaymentError::Unknown)
        ));
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 0);
        // The genuine notice still works.
        assert!(matches!(
            apply_settlement(&mut c, p.provider.as_ref(), &notice).unwrap(),
            Applied::New(_)
        ));
    }

    #[test]
    fn no_subscription_charge_can_be_created() {
        // A checkout request carries one amount and nothing else.
        for text in [
            r#"{"prepaid_minor": 500, "interval": "month"}"#,
            r#"{"prepaid_minor": 500, "recurring": true}"#,
            r#"{"prepaid_minor": 500, "period": "monthly"}"#,
            r#"{"prepaid_minor": 5.5}"#,
        ] {
            assert!(parse_checkout_request(text).is_err(), "{text}");
        }
        assert_eq!(
            parse_checkout_request(r#"{"prepaid_minor": 500}"#).unwrap(),
            500
        );

        // The tables have no place for a period, and nothing can be paid when nothing is chosen.
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "nosub");
        let r = c
            .query(
                "select count(*)::text from information_schema.columns
                 where table_name in ('payments', 'balance_credits', 'billing_links')
                   and column_name ~ '(period|interval|recurr|renew|billing_cycle|frequency|plan|subscription)'",
                &[],
            )
            .unwrap();
        assert_eq!(r.rows[0][0].as_deref(), Some("0"));
        let p = Payments::mock().unwrap();
        assert!(checkout(&mut c, p.provider.as_ref(), "agent-a", 0).is_err());
        assert!(checkout(
            &mut c,
            p.provider.as_ref(),
            "agent-a",
            MAX_PREPAID_MINOR + 1
        )
        .is_err());
        assert!(c
            .batch_execute(
                "insert into balance_credits (tenant_id, currency, amount_minor, source, payment_id, settlement_key)
                 values ('agent-a', 'USD', 100, 'subscription', gen_random_uuid(), 'x')"
            )
            .is_err());
    }

    // SCOUT(plan-refile-untracked-strategy-items) TEST: this guard reads platform/docs/billing.md; the refiled
    // payment-provider outcome recorded there must name no vendor, or the vendor list here changes with the chosen
    // provider.
    #[test]
    fn no_vendor_is_named_outside_the_mock() {
        // Built from parts, so this test does not name them either.
        let vendors = [
            ["str", "ipe"].concat(),
            ["pay", "pal"].concat(),
            ["ad", "yen"].concat(),
            ["brain", "tree"].concat(),
            ["pad", "dle"].concat(),
            ["lemon", "squeezy"].concat(),
        ];
        for (name, source) in [
            ("payments.rs", include_str!("payments.rs")),
            ("billing.rs", include_str!("billing.rs")),
            ("edge.rs", include_str!("edge.rs")),
            ("worker.rs", include_str!("worker.rs")),
            ("main.rs", include_str!("main.rs")),
            ("billing.md", include_str!("../docs/billing.md")),
        ] {
            let lower = source.to_ascii_lowercase();
            for v in &vendors {
                assert!(!lower.contains(v.as_str()), "{name} names {v}");
            }
        }
    }
}
