//! Pay-as-you-go checkout (`platform/docs/billing.md`, "Collecting the advance", PRD P16 and P19).
//!
//! **Owner decision, 9 October 2026: mock the payment provider.** Every payment goes through the
//! [`PaymentProvider`] interface. [`MockProvider`] is the default and the one tests use, and nothing outside an
//! adapter names a vendor. A configured provider is [`crate::payment_http::HttpProvider`]. The real vendor is an
//! optional adapter the owner chooses at any time (owner decision, 15 November 2026).
//!
//! **Balance.** A principal's balance is its credits minus its usage, both ledger rows that never change:
//! `balance_credits` holds settled payments, and `usage_ledger` holds metered usage. There is no mutable
//! counter. Both are keyed by the tenant, so every agent in a tenant draws on one balance and gets one
//! bill. A row written before the tenant key still counts as its agent's tenant's ([`billing::TENANT_ROWS`]).
//!
//! **Admission** ([`reserve`]) happens before work starts. A request is admitted while the balance plus the
//! advance headroom, less the open admission reservations, is above zero. The headroom is an accepted advance
//! while it is open (`credit.rs`), and zero for everyone else: a principal without one pays before its first
//! billable request. Each admitted request reserves its estimated cost, one unit at the price in force, under a
//! per-tenant lock in the same transaction as the check. So concurrent requests cannot together pass a balance
//! that covers one, and the spend past the balance plus the headroom stays below one request's estimated cost.
//! The request that crosses zero completes and is billed, so the balance may go negative. While it is not above
//! zero, every billable request answers `402 Payment Required` with the amount owed and the billing page URL.
//! A reservation ends once: settled when its usage is recorded, released when its work ends unbilled. After a
//! crash, [`reconcile`] ends the reservations whose work is over. [`billable`] wraps a unit of work in that rule
//! and records its usage on completion. No price version in force refuses every billable request.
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
use crate::wire::{self, BillingPage, MockSession, Settle};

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
    // Admission reservations ([`reserve`]). Each admitted request holds its estimated cost until its work ends. A
    // reservation is either held by a service request (`request_id`) until that request leaves the active states, or
    // by a lease (`expires_at`) for work with no durable record, such as a Dave reply. It ends once: `settled` when
    // its usage is in the ledger, `released` when the work ended unbilled. The trigger refuses any change to an
    // ended reservation, so no path can end one twice.
    "create table if not exists admission_reservations (
        reservation_id uuid primary key,
        tenant_id text not null check (tenant_id ~ '^[A-Za-z0-9_.:-]{1,128}$'),
        usage_identity text not null check (length(usage_identity) between 1 and 256),
        currency text not null check (currency ~ '^[A-Z]{3}$'),
        amount_minor bigint not null check (amount_minor >= 0),
        request_id uuid,
        expires_at timestamptz,
        status text not null default 'pending' check (status in ('pending', 'settled', 'released')),
        created_at timestamptz not null default now(),
        ended_at timestamptz,
        check ((request_id is null) <> (expires_at is null)),
        check ((status = 'pending') = (ended_at is null))
    )",
    "create index if not exists admission_reservations_open on admission_reservations (tenant_id, currency)
        where status = 'pending'",
    "create index if not exists admission_reservations_request on admission_reservations (request_id)
        where status = 'pending'",
    "create or replace function admission_reservations_end_once() returns trigger language plpgsql as $$
    begin
        if tg_op = 'UPDATE' and old.status = 'pending' and new.status in ('settled', 'released')
            and new.reservation_id = old.reservation_id and new.tenant_id = old.tenant_id
            and new.usage_identity = old.usage_identity and new.currency = old.currency
            and new.amount_minor = old.amount_minor and new.request_id is not distinct from old.request_id
            and new.expires_at is not distinct from old.expires_at then
            return new;
        end if;
        raise exception 'an admission reservation ends once and never changes otherwise';
    end $$",
    "create or replace trigger admission_reservations_end_once before update on admission_reservations
        for each row execute function admission_reservations_end_once()",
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
    /// The notice verified but it is older than [`NOTICE_TTL_SECS`]. Nothing was applied.
    Expired,
    /// The notice verified but does not match the payment it names.
    Mismatch(String),
    /// The browser does not hold the billing role for this principal.
    Forbidden,
    /// The payment provider could not be reached or answered badly. Nothing was applied. This is an outage on
    /// Platform's side of the seam, never the caller's fault, so it answers `503` and not a `400` refusal.
    Unavailable(String),
}

impl fmt::Display for PaymentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PaymentError::Billing(e) => write!(f, "{e}"),
            PaymentError::Invalid(m) => write!(f, "invalid: {m}"),
            PaymentError::Unknown => write!(f, "unknown"),
            PaymentError::Forged => write!(f, "the settlement notice does not verify"),
            PaymentError::Expired => write!(f, "the settlement notice has expired"),
            PaymentError::Mismatch(m) => write!(f, "the settlement does not match: {m}"),
            PaymentError::Forbidden => {
                write!(f, "this browser holds no billing role for this page")
            }
            PaymentError::Unavailable(m) => write!(f, "the payment provider is unavailable: {m}"),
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
    /// The provider's ID for this settlement, Platform's idempotency key. A replayed notice carries the same one.
    pub settlement_key: String,
    /// When the provider issued the notice, in seconds since the Unix epoch. Platform refuses a notice older
    /// than [`NOTICE_TTL_SECS`], so a captured notice cannot be held back and replayed later.
    pub issued_at: u64,
}

/// A payment instrument the provider verified: a card or a bank account, as the provider knows it. Platform
/// never sees the instrument itself, only the provider's stable ID for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instrument {
    /// The provider's stable ID for the underlying instrument. The same card gives the same ID, whichever
    /// token presented it. Platform binds a hash of it, with the provider's name, to one tenant.
    pub instrument_id: String,
}

/// How long a settlement notice stays acceptable, in seconds. A provider that retries delivery for longer must
/// re-issue the notice.
pub const NOTICE_TTL_SECS: u64 = 24 * 60 * 60;

/// How far ahead of Platform's clock a notice may be dated, in seconds. A notice dated further ahead is refused.
pub const NOTICE_SKEW_SECS: u64 = 300;

/// A payment provider. Every session is for one amount, paid once. There is no recurring call.
///
/// **This is the only seam a vendor touches.** The adapter supplies the authenticity check: it alone knows how its
/// provider signs a notice. It answers a [`Settlement`] only for a notice it has verified, and refuses every
/// other with [`PaymentError::Forged`]. Everything after that is provider-neutral and lives in
/// [`apply_settlement`]: the session and amount match, the notice's age, and the exactly-once credit keyed by
/// [`Settlement::settlement_key`]. The advance needs no field of its own. A tenant has one advance and it closes
/// when a payment that paid an amount owed after acceptance is credited (`credit.rs`, `closing_payment`), so the
/// payment Platform opened with [`PaymentProvider::open_session`] is the reference to it.
pub trait PaymentProvider: Send + Sync {
    /// The provider's name as Platform records it.
    fn name(&self) -> &'static str;
    /// Open a session to collect `amount_minor` of `currency` once, for Platform's `payment_id`.
    fn open_session(&self, payment_id: &str, amount_minor: u64, currency: &str) -> Result<Session>;
    /// Verify a settlement notice and say what it settles. A forged or altered notice is refused with
    /// [`PaymentError::Forged`]. The adapter does not judge age, duplicates, or the amount: Platform does.
    fn verify_settlement(&self, notice: &str) -> Result<Settlement>;
    /// Ask the provider whether `token` stands for a payment instrument it has verified, and which one. A token
    /// the provider does not recognise or has not verified is refused with [`PaymentError::Forged`]. A provider
    /// that cannot be reached is [`PaymentError::Unavailable`]: no advance is offered while the answer is unknown.
    fn verify_instrument(&self, token: &str) -> Result<Instrument>;
}

/// The mock payment provider: local, deterministic, no network. It remembers its sessions in memory. Its
/// confirmation step ([`MockProvider::confirm`]) stands in for a payer paying, and returns the signed notice
/// it would deliver. Its signing key is made at start and its public half is what Platform verifies with.
pub struct MockProvider {
    key: SigningKey,
    sessions: Mutex<HashMap<String, (u64, String)>>,
    /// Instrument tokens the mock has been told are verified, with their instrument IDs. Only code in this
    /// process can add one ([`MockProvider::verify_token`]): no route does. So a deployment on the mock verifies
    /// no instrument and offers no advance, which is the owner decision until a real provider exists.
    instruments: Mutex<HashMap<String, String>>,
}

impl MockProvider {
    pub fn new(key: SigningKey) -> MockProvider {
        MockProvider {
            key,
            sessions: Mutex::new(HashMap::new()),
            instruments: Mutex::new(HashMap::new()),
        }
    }

    /// Stand in for a payer whose instrument the provider verified: `token` now verifies as `instrument_id`.
    /// Only a test or a process that owns the mock can call this.
    #[cfg(test)]
    pub fn verify_token(&self, token: &str, instrument_id: &str) {
        self.instruments
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(token.to_string(), instrument_id.to_string());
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
        self.confirm_at(session_id, unix_now())
    }

    /// [`MockProvider::confirm`] with the notice dated `issued_at`, for tests of an old notice.
    pub fn confirm_at(&self, session_id: &str, issued_at: u64) -> Result<String> {
        let (amount, currency) = self.session(session_id).ok_or(PaymentError::Unknown)?;
        let payload = serde_json::json!({
            "provider": self.name(),
            "session_id": session_id,
            "amount_minor": amount,
            "currency": currency,
            "settlement_id": format!("mock-settlement-{session_id}"),
            "issued_at": issued_at,
        })
        .to_string();
        Ok(self.sign_notice(&payload))
    }

    fn sign_notice(&self, payload: &str) -> String {
        sign_payload(&self.key, payload)
    }
}

/// Sign a notice payload in the low-S form. The verifier refuses the other encoding, as token verification
/// does. A provider's own side (the mock, or a test fixture) uses this to make a notice.
pub(crate) fn sign_payload(key: &SigningKey, payload: &str) -> String {
    let sig: Signature = key.sign(payload.as_bytes());
    let sig = sig.normalize_s();
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(payload),
        URL_SAFE_NO_PAD.encode(sig.to_bytes())
    )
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

    fn verify_instrument(&self, token: &str) -> Result<Instrument> {
        self.instruments
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(token)
            .map(|id| Instrument {
                instrument_id: id.clone(),
            })
            .ok_or(PaymentError::Forged)
    }
}

/// Check a notice's signature with `key`, then read it. The notice is `base64url(payload).base64url(signature)`,
/// the signature is ECDSA P-256 in the low-S form, and the payload is JSON that names the provider.
pub(crate) fn verify_notice(
    key: &VerifyingKey,
    provider: &str,
    notice: &str,
) -> Result<Settlement> {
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
        issued_at: doc["issued_at"].as_u64().ok_or(PaymentError::Forged)?,
    })
}

/// Seconds since the Unix epoch.
pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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

    /// The provider the environment configures, else the mock. A configured provider is the thin HTTP client
    /// of [`crate::payment_http`]: its name, endpoint and notice key are configuration, so it is swappable
    /// at any time. The `mock` handle stays a mock that holds no session, so the mock's pay page finds none.
    pub fn from_env() -> std::result::Result<Payments, String> {
        let mut p = Payments::mock()?;
        if let Some(provider) = crate::payment_http::HttpProvider::from_env()? {
            p.provider = Arc::new(provider);
        }
        Ok(p)
    }
}

// ---- Balance and admission ----

/// A principal's balance in one currency: credits minus usage, in minor units. It may be negative.
pub fn balance(c: &mut Connection, tenant_id: &str, currency: &str) -> Result<i64> {
    let r = c.query(
        &format!(
            // A pre-alpha grant is fake credit and counts like a prepaid balance (`pre_alpha.rs`). The table is empty
            // unless the operator turned the pre-alpha setting on.
            "select (coalesce((select sum(amount_minor) from balance_credits where {t} and currency = $2), 0)
                   + coalesce((select sum(amount_minor) from pre_alpha_grants where {t} and currency = $2), 0)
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
    #[cfg_attr(not(test), allow(dead_code))]
    Admitted,
    PaymentRequired(PaymentRequired),
}

/// The currency and the unit price the version in force prices this service and unit at.
fn price_in_force(c: &mut Connection, service: &str, unit: &str) -> Result<(String, i64)> {
    let r = c.query(
        "select v.currency, p.unit_price_minor::text from prices p join price_versions v on v.version = p.price_version
         where p.price_version = (select max(version) from price_versions) and p.service = $1 and p.unit = $2",
        &[Some(service), Some(unit)],
    )?;
    r.rows
        .first()
        .and_then(|row| Some((row[0].clone()?, row[1].as_deref()?.parse().ok()?)))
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

/// Decide whether a billable request may run, without holding anything: the balance plus the advance headroom,
/// less what admitted work still holds, must be above zero. Work that will run calls [`reserve`] instead.
// No edge caller is left: the forge's build store asks it before it prepares a build (`forge_store.rs`).
pub fn admit(
    c: &mut Connection,
    origin: &str,
    tenant_id: &str,
    service: &str,
    unit: &str,
) -> Result<Admission> {
    let (currency, _) = price_in_force(c, service, unit)?;
    let available = available(c, tenant_id, &currency)?;
    if available.1 > 0 {
        return Ok(Admission::Admitted);
    }
    payment_required(c, origin, tenant_id, currency, available.0)
}

/// The balance, and the balance plus the advance headroom less the open reservations.
fn available(c: &mut Connection, tenant_id: &str, currency: &str) -> Result<(i64, i64)> {
    let balance = balance(c, tenant_id, currency)?;
    let open = reserved(c, tenant_id, currency)?;
    Ok((
        balance,
        balance + advance_headroom(c, tenant_id, currency)? - open,
    ))
}

fn payment_required(
    c: &mut Connection,
    origin: &str,
    tenant_id: &str,
    currency: String,
    balance: i64,
) -> Result<Admission> {
    let link = billing_link(c, tenant_id)?;
    Ok(Admission::PaymentRequired(PaymentRequired {
        owed_minor: balance.min(0).unsigned_abs(),
        currency,
        billing_url: format!("{origin}/billing/{link}"),
    }))
}

/// What holds an admission reservation open.
#[derive(Debug, Clone, Copy)]
pub enum Hold<'a> {
    /// The service request with this ID, while it is queued, running, or being canceled.
    Request(&'a str),
    /// Work with no durable record, such as a Dave reply, until the lease ends.
    Lease(Duration),
}

/// What [`reserve`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved {
    /// Admitted. The reservation with this ID holds the estimated cost until it is settled or released.
    Held(String),
    PaymentRequired(PaymentRequired),
}

/// The SQL form of the service request states that still hold a reservation. The request quota counts the same.
pub const ACTIVE_REQUEST_STATES: &str =
    "('queued', 'running', 'cancel_pending', 'cleanup_pending')";

/// Admit a billable request and reserve its estimated cost, one unit at the price in force, in the caller's
/// transaction. A per-tenant lock serializes the check and the hold, so concurrent requests cannot together pass a
/// balance that covers one: each admitted request lowers what the next one sees. A request is admitted while the
/// balance plus the advance headroom, less every open reservation, is above zero. So the spend past that sum is
/// less than one admitted request's estimated cost (`billing.md`, "Collecting the advance").
///
/// The caller must hold a transaction open, and commits the reservation with the record of the work it admits.
pub fn reserve(
    c: &mut Connection,
    origin: &str,
    tenant_id: &str,
    service: &str,
    unit: &str,
    usage_identity: &str,
    hold: Hold<'_>,
) -> Result<Reserved> {
    let skip = crate::defeat::on(crate::defeat::Hook::SkipAdmissionReservation);
    if !skip {
        c.query(
            "select pg_advisory_xact_lock(hashtextextended('admission:' || $1, 0))::text",
            &[Some(tenant_id)],
        )?;
    }
    let (currency, unit_price) = price_in_force(c, service, unit)?;
    // Reservations whose work ended are closed first, so a crash never leaves a hold the tenant pays for.
    reconcile(c, Some(tenant_id))?;
    let (balance, available) = available(c, tenant_id, &currency)?;
    if available <= 0 {
        return match payment_required(c, origin, tenant_id, currency, balance)? {
            Admission::PaymentRequired(p) => Ok(Reserved::PaymentRequired(p)),
            Admission::Admitted => unreachable!("payment_required answers 402"),
        };
    }
    let id = uuid::Uuid::new_v4().to_string();
    if skip {
        return Ok(Reserved::Held(id));
    }
    let (request_id, lease) = match hold {
        Hold::Request(r) => (Some(r.to_string()), None),
        Hold::Lease(d) => (None, Some(d.as_secs().max(1).to_string())),
    };
    c.query(
        "insert into admission_reservations (reservation_id, tenant_id, usage_identity, currency, amount_minor,
            request_id, expires_at)
         values ($1::uuid, $2, $3, $4, $5::bigint, $6::uuid, now() + ($7::bigint * interval '1 second'))",
        &[
            Some(&id),
            Some(tenant_id),
            Some(usage_identity),
            Some(&currency),
            Some(&unit_price.to_string()),
            request_id.as_deref(),
            lease.as_deref(),
        ],
    )?;
    Ok(Reserved::Held(id))
}

/// What the tenant's open reservations hold, in minor units.
fn reserved(c: &mut Connection, tenant_id: &str, currency: &str) -> Result<i64> {
    let r = c.query(
        "select coalesce(sum(amount_minor), 0)::text from admission_reservations
         where tenant_id = $1 and currency = $2 and status = 'pending'",
        &[Some(tenant_id), Some(currency)],
    )?;
    r.rows[0][0]
        .as_deref()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| PaymentError::Invalid("the reservations do not fit".into()))
}

/// Settle a reservation: its usage is recorded. Answers whether this call ended it. A reservation that already
/// ended stays as it is, so a reservation is settled or released once.
pub fn settle(c: &mut Connection, reservation_id: &str) -> Result<bool> {
    end(c, reservation_id, "settled")
}

/// Release a reservation: its work ended unbilled. Answers whether this call ended it.
pub fn release(c: &mut Connection, reservation_id: &str) -> Result<bool> {
    end(c, reservation_id, "released")
}

fn end(c: &mut Connection, reservation_id: &str, status: &str) -> Result<bool> {
    if uuid::Uuid::parse_str(reservation_id).is_err() {
        return Ok(false);
    }
    let r = c.query(
        "update admission_reservations set status = $2, ended_at = now()
         where reservation_id = $1::uuid and status = 'pending' returning 1",
        &[Some(reservation_id), Some(status)],
    )?;
    Ok(!r.rows.is_empty())
}

/// End the open reservation of one service request, if the request no longer holds it: settled when its usage is
/// in the ledger, released when it ended unbilled. Every path that ends a request calls this in its transaction.
pub fn reconcile_request(c: &mut Connection, request_id: &str) -> Result<()> {
    reconcile_where(c, "r.request_id = $1::uuid", &[Some(request_id)])
}

/// End every open reservation whose work is over: settled when the ledger holds its usage, released when its
/// request left the active states or its lease ran out. It is the crash recovery: a reservation whose holder died
/// ends here, once. `None` visits every tenant.
pub fn reconcile(c: &mut Connection, tenant_id: Option<&str>) -> Result<()> {
    match tenant_id {
        Some(t) => reconcile_where(c, "r.tenant_id = $1", &[Some(t)]),
        None => reconcile_where(c, "true", &[]),
    }
}

fn reconcile_where(c: &mut Connection, scope: &str, params: &[Option<&str>]) -> Result<()> {
    c.query(
        &format!(
            "update admission_reservations r set status = 'settled', ended_at = now()
             where r.status = 'pending' and {scope}
               and exists (select 1 from usage_ledger u where u.idempotency_key = r.usage_identity)"
        ),
        params,
    )?;
    c.query(
        &format!(
            "update admission_reservations r set status = 'released', ended_at = now()
             where r.status = 'pending' and {scope}
               and ((r.expires_at is not null and r.expires_at <= now())
                 or (r.request_id is not null and not exists (
                     select 1 from service_requests s
                     where s.request_id = r.request_id and s.status in {ACTIVE_REQUEST_STATES})))"
        ),
        params,
    )?;
    Ok(())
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

/// The gate every billable service puts around its work: admit and reserve before the work starts, then record
/// the usage and settle the reservation once the work completes. A request admitted before the balance crossed
/// zero completes and is billed, even when that takes the balance below zero.
#[allow(dead_code)]
pub fn billable<T>(
    c: &mut Connection,
    origin: &str,
    usage: &UsageEvent,
    work: impl FnOnce() -> T,
) -> Result<Billed<T>> {
    c.batch_execute("begin")?;
    let reserved = reserve(
        c,
        origin,
        &usage.tenant_id,
        &usage.service,
        &usage.unit,
        &usage.idempotency_key,
        Hold::Lease(BILLABLE_LEASE),
    )
    .and_then(|r| Ok(c.batch_execute("commit").map(|_| r)?));
    let reservation = match reserved {
        Ok(Reserved::Held(id)) => id,
        Ok(Reserved::PaymentRequired(p)) => return Ok(Billed::PaymentRequired(p)),
        Err(e) => {
            let _ = c.batch_execute("rollback");
            return Err(e);
        }
    };
    let out = work();
    // The usage and the end of its reservation commit together.
    c.batch_execute("begin")?;
    let recorded = billing::record(c, usage)
        .map_err(PaymentError::from)
        .and_then(|r| settle(c, &reservation).map(|_| r));
    match recorded {
        Ok(r) => {
            c.batch_execute("commit")?;
            Ok(Billed::Done(out, Box::new(r)))
        }
        Err(e) => {
            let _ = c.batch_execute("rollback");
            let _ = release(c, &reservation);
            Err(e)
        }
    }
}

/// How long [`billable`] holds its reservation if the process dies before the work ends.
#[allow(dead_code)]
const BILLABLE_LEASE: Duration = Duration::from_secs(900);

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
    /// The organization's pre-alpha grant of fake credit, when it has one (`pre_alpha.rs`).
    pub pre_alpha: Option<(u64, String)>,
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
    let pre_alpha = crate::pre_alpha::granted(c, &tenant_id)?;
    Ok(Page {
        tenant_id,
        currency,
        owed_minor: balance.min(0).unsigned_abs(),
        balance_minor: balance,
        pre_alpha,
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
    apply_settlement_at(c, provider, notice, unix_now())
}

/// [`apply_settlement`] with Platform's clock given, in seconds since the Unix epoch. Every provider's notice
/// takes this one path: the adapter proves authenticity, and the rest is the same for all of them.
pub fn apply_settlement_at(
    c: &mut Connection,
    provider: &dyn PaymentProvider,
    notice: &str,
    now: u64,
) -> Result<Applied> {
    let s = provider.verify_settlement(notice)?;
    if s.issued_at.saturating_add(NOTICE_TTL_SECS) < now {
        return Err(PaymentError::Expired);
    }
    // A notice dated ahead of Platform's clock cannot be genuine.
    if s.issued_at > now.saturating_add(NOTICE_SKEW_SECS) {
        return Err(PaymentError::Forged);
    }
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
/// - `billing.page`: [`BillingPage`] -> 200 JSON `{owed_minor, balance_minor, currency}`; 403 when the
///   browser at `address` holds no billing role for the page's principal; 404.
/// - `billing.checkout`: [`wire::Checkout`], whose `request` is `{"prepaid_minor": n}` -> 201 JSON checkout; 403;
///   400; 404.
/// - `payments.settle`: [`Settle`] -> 200 JSON `{applied: new|replayed, ...}`; 401 forged or expired; 404; 409.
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
        "billing.page" => request::<BillingPage>(body).and_then(|r| {
            let list: Vec<&str> = r.scopes.iter().map(String::as_str).collect();
            authorize(&mut c, &r.billing_id, &r.address, &list)
                .and_then(|_| page(&mut c, &r.billing_id))
                .map(|p| {
                    let mut doc = serde_json::json!({ "owed_minor": p.owed_minor, "balance_minor": p.balance_minor, "currency": p.currency });
                    // A pre-alpha grant is shown as what it is (`pre_alpha.rs`).
                    if let Some((granted, currency)) = p.pre_alpha {
                        doc["pre_alpha_grant"] = serde_json::json!({ "granted_minor": granted, "currency": currency, "note": crate::pre_alpha::NOTE });
                    }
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
    answer(result)
}

/// The status and body a result answers with. A refusal is `{"error", "message"}`. A provider outage is `503`,
/// never a `400` refusal: the caller did nothing wrong.
fn answer(result: Result<(u16, String)>) -> (u16, String) {
    let refused = |status: u16, error: &str, message: &str| {
        let doc = serde_json::json!({ "error": error, "message": message });
        (status, doc.to_string())
    };
    match result {
        Ok(answer) => answer,
        Err(PaymentError::Invalid(m)) => refused(400, "refused", &m),
        Err(PaymentError::Unknown) => refused(404, "unknown", ""),
        Err(PaymentError::Forbidden) => refused(403, "refused", "forbidden"),
        Err(PaymentError::Forged) => {
            refused(401, "refused", "the settlement notice does not verify")
        }
        Err(PaymentError::Expired) => refused(401, "refused", "the settlement notice has expired"),
        Err(PaymentError::Unavailable(m)) => refused(503, "payment_provider_unavailable", &m),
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
pub(crate) mod tests {
    //! Pay as you go against a real Postgres seeded by Platform's master seed, with the mock provider.
    //! The prices are test prices.

    use super::*;
    use crate::billing::{insert_price_version, Price, PriceVersion};
    use melt_core::Redacted;
    use melt_pg::ConnectOptions;
    use melt_runtime::testpg::{TestPg, USER};

    const ORIGIN: &str = "https://app.superfield.test";

    fn options(pg: &TestPg, db: &str) -> ConnectOptions {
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

    pub(crate) fn seeded(pg: &TestPg, db: &str) -> Connection {
        pg.psql(&format!("create database {db}")).unwrap();
        let mut c = Connection::connect(&options(pg, db)).unwrap();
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

    /// Reserve under a transaction, as a service does, and commit.
    fn hold(c: &mut Connection, identity: &str, lease: Duration) -> Reserved {
        c.batch_execute("begin").unwrap();
        let r = reserve(
            c,
            ORIGIN,
            "agent-a",
            "dave",
            "reply",
            identity,
            Hold::Lease(lease),
        )
        .unwrap();
        c.batch_execute("commit").unwrap();
        r
    }

    fn reservation_status(c: &mut Connection, id: &str) -> String {
        c.query(
            "select status from admission_reservations where reservation_id = $1::uuid",
            &[Some(id)],
        )
        .unwrap()
        .rows[0][0]
            .clone()
            .unwrap()
    }

    /// Criteria legacy-2 and legacy-3: a reservation lowers what the next admission sees, so a one-cent balance
    /// admits one 15.01 reply, in sequence and in parallel. A reservation ends once, by settle, release, or the
    /// crash sweep, and the database refuses to reopen one.
    #[test]
    fn a_reservation_admits_one_request_on_a_cent_and_ends_once() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "reserve");
        let p = Payments::mock().unwrap();
        pay(&mut c, &p, 1);
        let lease = Duration::from_secs(600);

        let Reserved::Held(first) = hold(&mut c, "dave:c:1", lease) else {
            panic!("the first request is admitted on one cent")
        };
        assert!(matches!(
            hold(&mut c, "dave:c:2", lease),
            Reserved::PaymentRequired(_)
        ));
        assert!(matches!(
            admit(&mut c, ORIGIN, "agent-a", "dave", "reply").unwrap(),
            Admission::PaymentRequired(_)
        ));

        // Released once. A second end of either kind changes nothing, and the row cannot be reopened.
        assert!(release(&mut c, &first).unwrap());
        assert!(!release(&mut c, &first).unwrap());
        assert!(!settle(&mut c, &first).unwrap());
        assert_eq!(reservation_status(&mut c, &first), "released");
        assert!(c
            .batch_execute(&format!(
                "update admission_reservations set status = 'pending', ended_at = null where reservation_id = '{first}'"
            ))
            .is_err());

        // A holder that dies leaves its reservation open until the lease ends. The next admission ends it.
        let Reserved::Held(crashed) = hold(&mut c, "dave:c:3", Duration::from_secs(1)) else {
            panic!("admitted again once the first was released")
        };
        assert!(matches!(
            hold(&mut c, "dave:c:4", lease),
            Reserved::PaymentRequired(_)
        ));
        std::thread::sleep(Duration::from_millis(1500));
        let Reserved::Held(settled) = hold(&mut c, "dave:c:5", lease) else {
            panic!("the lease ended, so the crashed reservation no longer holds the cent")
        };
        assert_eq!(reservation_status(&mut c, &crashed), "released");

        // Usage recorded under the identity settles it, through the sweep when no settle call came.
        billing::record(&mut c, &reply("dave:c:5")).unwrap();
        reconcile(&mut c, None).unwrap();
        assert_eq!(reservation_status(&mut c, &settled), "settled");
        assert!(!release(&mut c, &settled).unwrap());

        // In parallel: a fresh tenant with one cent, eight admissions at once, one admitted.
        let p2 = Payments::mock().unwrap();
        let k = checkout(&mut c, p2.provider.as_ref(), "agent-b", 1).unwrap();
        let notice = p2.mock.confirm(&k.session.session_id).unwrap();
        apply_settlement(&mut c, p2.provider.as_ref(), &notice).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let (opts, barrier) = (
                    ConnectOptions {
                        host: pg.host.into(),
                        port: pg.port,
                        user: USER.into(),
                        password: Redacted::new(pg.password.clone()),
                        database: "reserve".into(),
                        timeout: Some(Duration::from_secs(30)),
                        statement_timeout: None,
                    },
                    barrier.clone(),
                );
                std::thread::spawn(move || {
                    let mut c = Connection::connect(&opts).unwrap();
                    barrier.wait();
                    c.batch_execute("begin").unwrap();
                    let r = reserve(
                        &mut c,
                        ORIGIN,
                        "agent-b",
                        "dave",
                        "reply",
                        &format!("dave:p:{i}"),
                        Hold::Lease(Duration::from_secs(600)),
                    )
                    .unwrap();
                    c.batch_execute("commit").unwrap();
                    matches!(r, Reserved::Held(_))
                })
            })
            .collect();
        let admitted = threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(|held| *held)
            .count();
        assert_eq!(admitted, 1);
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

    // ---- Provider-neutral settlement ----
    //
    // The settlement suite is written once, over `&dyn Rig`. A rig is a provider plus the means to play the
    // provider's side: deliver a genuine notice, a forged one, and a tampered one. It runs against the mock and
    // against `TagProvider`, a second provider with another notice format and another authenticity check.

    /// A provider and its test counterpart. The suite knows nothing else about either.
    pub(crate) trait Rig: Sync {
        fn provider(&self) -> &dyn PaymentProvider;
        /// The genuine notice for `session_id`, settling `amount_minor` of `currency`, dated `issued_at`.
        fn notice(
            &self,
            session_id: &str,
            amount_minor: u64,
            currency: &str,
            issued_at: u64,
        ) -> String;
        /// A notice that claims to settle the session but was not made with the provider's key or secret.
        fn forged(&self, session_id: &str, amount_minor: u64, currency: &str) -> String;
        /// A genuine notice with its settled amount changed afterwards, the authenticity proof untouched.
        fn tampered(&self, genuine: &str, amount_minor: u64) -> String;
    }

    struct MockRig(Payments);

    /// A notice the mock signs for any session, amount, and date, as the provider's side of a test may.
    fn mock_notice(
        m: &MockProvider,
        session: &str,
        amount: u64,
        currency: &str,
        issued: u64,
    ) -> String {
        m.sign_notice(
            &serde_json::json!({
                "provider": m.name(),
                "session_id": session,
                "amount_minor": amount,
                "currency": currency,
                "settlement_id": format!("mock-settlement-{session}"),
                "issued_at": issued,
            })
            .to_string(),
        )
    }

    impl Rig for MockRig {
        fn provider(&self) -> &dyn PaymentProvider {
            self.0.provider.as_ref()
        }
        fn notice(&self, session_id: &str, amount: u64, currency: &str, issued_at: u64) -> String {
            mock_notice(&self.0.mock, session_id, amount, currency, issued_at)
        }
        fn forged(&self, session_id: &str, amount: u64, currency: &str) -> String {
            let other = MockProvider::new(melt_auth::token::generate_signing_key().unwrap());
            mock_notice(&other, session_id, amount, currency, unix_now())
        }
        fn tampered(&self, genuine: &str, amount: u64) -> String {
            let (payload, sig) = genuine.split_once('.').unwrap();
            let mut doc: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
            doc["amount_minor"] = amount.into();
            format!("{}.{sig}", URL_SAFE_NO_PAD.encode(doc.to_string()))
        }
    }

    /// A second provider, nothing like the mock: a text notice, authenticated by a SHA-256 tag over a shared
    /// secret. It names no vendor. It exists to show settlement does not depend on how a provider proves a notice.
    struct TagProvider {
        secret: String,
    }

    impl TagProvider {
        fn tag(secret: &str, body: &str) -> String {
            use sha2::{Digest, Sha256};
            hex::encode(Sha256::digest(format!("{secret}|{body}").as_bytes()))
        }
        fn make(secret: &str, session: &str, amount: u64, currency: &str, issued: u64) -> String {
            let body =
                format!("tag-v1|{session}|{amount}|{currency}|tag-settle-{session}|{issued}");
            format!("{body}|{}", Self::tag(secret, &body))
        }
    }

    impl PaymentProvider for TagProvider {
        fn name(&self) -> &'static str {
            "tag-test"
        }
        fn open_session(&self, payment_id: &str, _amount: u64, _currency: &str) -> Result<Session> {
            Ok(Session {
                session_id: format!("tag-{payment_id}"),
                pay_url: format!("https://pay.invalid/{payment_id}"),
            })
        }
        fn verify_instrument(&self, _token: &str) -> Result<Instrument> {
            Err(PaymentError::Forged)
        }
        fn verify_settlement(&self, notice: &str) -> Result<Settlement> {
            let (body, tag) = notice.rsplit_once('|').ok_or(PaymentError::Forged)?;
            if Self::tag(&self.secret, body) != tag {
                return Err(PaymentError::Forged);
            }
            let f: Vec<&str> = body.split('|').collect();
            let [version, session, amount, currency, key, issued] = f[..] else {
                return Err(PaymentError::Forged);
            };
            if version != "tag-v1" {
                return Err(PaymentError::Forged);
            }
            Ok(Settlement {
                session_id: session.into(),
                amount_minor: amount.parse().map_err(|_| PaymentError::Forged)?,
                currency: currency.into(),
                settlement_key: key.into(),
                issued_at: issued.parse().map_err(|_| PaymentError::Forged)?,
            })
        }
    }

    struct TagRig(TagProvider);

    impl Rig for TagRig {
        fn provider(&self) -> &dyn PaymentProvider {
            &self.0
        }
        fn notice(&self, session_id: &str, amount: u64, currency: &str, issued_at: u64) -> String {
            TagProvider::make(&self.0.secret, session_id, amount, currency, issued_at)
        }
        fn forged(&self, session_id: &str, amount: u64, currency: &str) -> String {
            TagProvider::make("not-the-secret", session_id, amount, currency, unix_now())
        }
        fn tampered(&self, genuine: &str, amount: u64) -> String {
            let (body, tag) = genuine.rsplit_once('|').unwrap();
            let mut f: Vec<String> = body.split('|').map(String::from).collect();
            f[2] = amount.to_string();
            format!("{}|{tag}", f.join("|"))
        }
    }

    /// The configured HTTP provider against the local fixture, which signs its own notices.
    struct HttpRig {
        provider: crate::payment_http::HttpProvider,
        fixture: crate::payment_http::fixture::Fixture,
    }

    impl HttpRig {
        fn new() -> HttpRig {
            let fixture = crate::payment_http::fixture::Fixture::start();
            HttpRig {
                provider: fixture.provider(),
                fixture,
            }
        }
    }

    impl Rig for HttpRig {
        fn provider(&self) -> &dyn PaymentProvider {
            &self.provider
        }
        fn notice(&self, session_id: &str, amount: u64, currency: &str, issued_at: u64) -> String {
            self.fixture.notice(session_id, amount, currency, issued_at)
        }
        fn forged(&self, session_id: &str, amount: u64, currency: &str) -> String {
            // Signed by a key the provider never configured.
            let other = crate::payment_http::fixture::Fixture::start();
            other.notice(session_id, amount, currency, unix_now())
        }
        fn tampered(&self, genuine: &str, amount: u64) -> String {
            let (payload, sig) = genuine.split_once('.').unwrap();
            let mut doc: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
            doc["amount_minor"] = amount.into();
            format!("{}.{sig}", URL_SAFE_NO_PAD.encode(doc.to_string()))
        }
    }

    pub(crate) fn credits(c: &mut Connection) -> String {
        c.query("select count(*)::text from balance_credits", &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap()
    }

    /// Criteria legacy-2 and legacy-3 for any provider. Each refusal is a named error and credits nothing. A
    /// settled payment credits once, whether the notice comes again later or at the same moment.
    pub(crate) fn settlement_suite(pg: &TestPg, db: &str, rig: &dyn Rig) {
        let mut c = seeded(pg, db);
        let p = rig.provider();
        let now = unix_now();
        // The tenant owes 15.01 and pays it with 5.00 more: one payment of 20.02.
        billing::record(&mut c, &reply("owed")).unwrap();
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), -1501);
        let k = checkout(&mut c, p, "agent-a", 500).unwrap();
        assert_eq!(k.amount_minor, 2001);
        let sid = k.session.session_id.clone();
        let refused = |c: &mut Connection, notice: &str| apply_settlement_at(c, p, notice, now);

        // Forged: the proof is not the provider's.
        assert!(matches!(
            refused(&mut c, &rig.forged(&sid, 2001, "USD")),
            Err(PaymentError::Forged)
        ));
        // Tampered: a genuine proof over a changed amount.
        let genuine = rig.notice(&sid, 2001, "USD", now);
        assert!(matches!(
            refused(&mut c, &rig.tampered(&genuine, 50_000)),
            Err(PaymentError::Forged)
        ));
        for junk in ["", "no-delimiter", "a.b", "a|b|c"] {
            assert!(
                matches!(refused(&mut c, junk), Err(PaymentError::Forged)),
                "{junk:?}"
            );
        }
        // Expired: genuine, but older than the window. Dated ahead of the clock: not genuine.
        let old = rig.notice(&sid, 2001, "USD", now - NOTICE_TTL_SECS - 1);
        assert!(matches!(refused(&mut c, &old), Err(PaymentError::Expired)));
        let ahead = rig.notice(&sid, 2001, "USD", now + NOTICE_SKEW_SECS + 60);
        assert!(matches!(refused(&mut c, &ahead), Err(PaymentError::Forged)));
        // Genuine for a session Platform never opened, and genuine for the wrong amount.
        assert!(matches!(
            refused(&mut c, &rig.notice("tag-stray", 2001, "USD", now)),
            Err(PaymentError::Unknown)
        ));
        assert!(matches!(
            refused(&mut c, &rig.notice(&sid, 1, "USD", now)),
            Err(PaymentError::Mismatch(_))
        ));
        // A notice for this session from another provider's name never reaches this payment.
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), -1501);
        assert_eq!(credits(&mut c), "0");

        // The genuine notice settles once: the amount owed is cleared and 5.00 is prepaid.
        let Applied::New(first) = refused(&mut c, &genuine).unwrap() else {
            panic!("the first notice was not new")
        };
        assert_eq!(first.amount_minor, 2001);
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 500);
        // A replay, and a re-issued notice with the same key, credit nothing.
        assert_eq!(
            refused(&mut c, &genuine).unwrap(),
            Applied::Replayed(first.clone())
        );
        let reissued = rig.notice(&sid, 2001, "USD", now + 1);
        assert_eq!(
            refused(&mut c, &reissued).unwrap(),
            Applied::Replayed(first)
        );
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 500);
        assert_eq!(credits(&mut c), "1");

        // The same notice delivered at the same moment on several connections credits once.
        let k2 = checkout(&mut c, p, "agent-a", 300).unwrap();
        let notice = rig.notice(&k2.session.session_id, 300, "USD", now);
        let outcomes: Vec<Applied> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let mut own = Connection::connect(&options(pg, db)).unwrap();
                        apply_settlement_at(&mut own, p, &notice, now).unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let new = outcomes
            .iter()
            .filter(|a| matches!(a, Applied::New(_)))
            .count();
        assert_eq!(new, 1, "{outcomes:?}");
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 800);
        assert_eq!(credits(&mut c), "2");
    }

    #[test]
    fn settlement_is_exactly_once_and_refuses_bad_notices_for_the_mock() {
        let pg = melt_runtime::testpg::start();
        settlement_suite(&pg, "suite_mock", &MockRig(Payments::mock().unwrap()));
    }

    #[test]
    fn settlement_is_exactly_once_and_refuses_bad_notices_for_a_second_provider() {
        let pg = melt_runtime::testpg::start();
        let rig = TagRig(TagProvider {
            secret: "tag-test-secret".into(),
        });
        settlement_suite(&pg, "suite_tag", &rig);
    }

    /// Criterion legacy-3: the configured HTTP provider, against a fixture that signs its notices, passes the
    /// same suite as the mock. The session is opened over a real HTTP call to the fixture.
    #[test]
    fn settlement_is_exactly_once_and_refuses_bad_notices_for_the_http_provider() {
        let pg = melt_runtime::testpg::start();
        let rig = HttpRig::new();
        settlement_suite(&pg, "suite_http", &rig);
        // The fixture was asked for each session Platform opened: two checkouts, one amount each.
        let asked = rig.fixture.requests.lock().unwrap().clone();
        let amounts: Vec<u64> = asked
            .iter()
            .map(|r| r["amount_minor"].as_u64().unwrap())
            .collect();
        assert_eq!(amounts, [2001, 300]);
    }

    /// Defeat run for the signature check: the same genuine-looking notice, with the fixture's key swapped for
    /// another, is refused and credits nothing. Then the replay credits once.
    #[test]
    fn defeat_run_a_notice_signed_by_another_key_credits_nothing_and_a_replay_credits_once() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "http_defeat");
        let rig = HttpRig::new();
        let p = rig.provider();
        let k = checkout(&mut c, p, "agent-a", 500).unwrap();
        let sid = k.session.session_id.clone();
        assert_eq!(sid, format!("fx-{}", k.payment_id));
        let bad = rig.forged(&sid, 500, "USD");
        assert!(matches!(
            apply_settlement(&mut c, p, &bad),
            Err(PaymentError::Forged)
        ));
        assert_eq!(credits(&mut c), "0");
        let good = rig.notice(&sid, 500, "USD", unix_now());
        assert!(matches!(
            apply_settlement(&mut c, p, &good).unwrap(),
            Applied::New(_)
        ));
        assert!(matches!(
            apply_settlement(&mut c, p, &good).unwrap(),
            Applied::Replayed(_)
        ));
        assert_eq!(credits(&mut c), "1");
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 500);
    }

    /// A provider that is down opens no session and Platform records no payment for it.
    #[test]
    fn a_checkout_while_the_provider_is_down_opens_no_session() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "http_down");
        let rig = HttpRig::new();
        rig.fixture
            .down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = checkout(&mut c, rig.provider(), "agent-a", 500).unwrap_err();
        // An outage is not the customer's fault: it is `Unavailable` and answers 503, not a 400 refusal.
        assert!(matches!(err, PaymentError::Unavailable(_)), "{err:?}");
        let (status, body) = answer(Err(err));
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("payment_provider_unavailable"), "{body}");
        assert_eq!(answer(Err(PaymentError::Invalid("x".into()))).0, 400);
        assert_eq!(credits(&mut c), "0");
    }

    /// A notice from one provider cannot settle a session another provider opened, so swapping providers
    /// leaves earlier payments safe.
    #[test]
    fn a_notice_is_applied_only_through_the_provider_that_opened_the_session() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "crossed");
        let mock = Payments::mock().unwrap();
        let tag = TagProvider {
            secret: "tag-test-secret".into(),
        };
        let k = checkout(&mut c, mock.provider.as_ref(), "agent-a", 500).unwrap();
        // The second provider vouches for the mock's session ID. It is refused: no payment of its own has it.
        let notice = TagProvider::make(&tag.secret, &k.session.session_id, 500, "USD", unix_now());
        assert!(matches!(
            apply_settlement(&mut c, &tag, &notice),
            Err(PaymentError::Unknown)
        ));
        assert_eq!(credits(&mut c), "0");
    }

    /// The defeat run for criterion legacy-2: take the idempotency check away and the replay credits twice.
    /// The check is the two unique indexes on `balance_credits`. The same replay on the intact tables
    /// (`a_replayed_settlement_is_applied_once`) credits once.
    #[test]
    fn defeat_run_without_the_idempotency_check_a_replay_credits_twice() {
        let pg = melt_runtime::testpg::start();
        let mut c = seeded(&pg, "defeat");
        let p = Payments::mock().unwrap();
        c.batch_execute(
            "drop index balance_credits_payment;
             drop index balance_credits_settlement",
        )
        .unwrap();
        let k = checkout(&mut c, p.provider.as_ref(), "agent-a", 500).unwrap();
        let notice = p.mock.confirm(&k.session.session_id).unwrap();
        apply_settlement(&mut c, p.provider.as_ref(), &notice).unwrap();
        apply_settlement(&mut c, p.provider.as_ref(), &notice).unwrap();
        assert_eq!(balance(&mut c, "agent-a", "USD").unwrap(), 1000);
        assert_eq!(credits(&mut c), "2");
    }

    /// The heading of the one part of `billing.md` that may name a vendor: the dated record of the pick.
    const VENDOR_RECORD: &str = "## Vendor adapter record, ";

    /// The vendor `text` names outside the places a vendor may be named, if any. An adapter
    /// (`payment_adapter_<name>.rs`) may name its vendor anywhere. Any file may name an adapter module
    /// (`payment_adapter_<name>`), because that names the adapter, not the vendor. `billing.md` may name a vendor
    /// only under [`VENDOR_RECORD`], up to the next heading.
    fn vendor_named(file_name: &str, text: &str, vendors: &[String]) -> Option<String> {
        if file_name.starts_with("payment_adapter_") && file_name.ends_with(".rs") {
            return None;
        }
        let mut scanned = String::new();
        let mut in_record = false;
        for line in text.lines() {
            if file_name == "billing.md" && line.starts_with('#') {
                in_record = line.starts_with(VENDOR_RECORD);
            }
            if in_record {
                continue;
            }
            let mut rest = line.to_ascii_lowercase();
            // Drop each adapter module name, `payment_adapter_` and the identifier after it.
            while let Some(at) = rest.find("payment_adapter_") {
                let tail = &rest[at + "payment_adapter_".len()..];
                let len = tail
                    .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                    .unwrap_or(tail.len());
                rest = format!("{}{}", &rest[..at], &tail[len..]);
            }
            scanned.push_str(&rest);
            scanned.push('\n');
        }
        vendors
            .iter()
            .find(|v| scanned.contains(v.as_str()))
            .cloned()
    }

    /// Criterion legacy-2 of `platform-payment-vendor-adapter-optional`: no source file and no part of
    /// `billing.md` names a vendor, except an adapter and the dated record of the pick.
    #[test]
    fn no_vendor_is_named_outside_an_adapter() {
        // Built from parts, so this test does not name them either.
        let vendors = [
            ["str", "ipe"].concat(),
            ["pay", "pal"].concat(),
            ["ad", "yen"].concat(),
            ["brain", "tree"].concat(),
            ["pad", "dle"].concat(),
            ["lemon", "squeezy"].concat(),
        ];
        let root = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
        let mut files: Vec<std::path::PathBuf> = vec![root.join("docs/billing.md")];
        let mut dirs = vec![root.join("src")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    files.push(path);
                }
            }
        }
        let mut scanned = 0;
        for path in &files {
            let name = path.file_name().unwrap().to_str().unwrap();
            let text = std::fs::read_to_string(path).unwrap();
            scanned += 1;
            if let Some(v) = vendor_named(name, &text, &vendors) {
                panic!("{} names {v}", path.display());
            }
        }
        assert!(scanned > 10, "the scan found only {scanned} files");
        // The record exists, so the exemption for billing.md is in use and bounded.
        let billing = std::fs::read_to_string(root.join("docs/billing.md")).unwrap();
        assert!(billing.lines().any(|l| l.starts_with(VENDOR_RECORD)));

        // The check bites. `v` is a vendor name made at run time.
        let v = &vendors[0];
        let named = |file: &str, text: &str| vendor_named(file, text, &vendors).is_some();
        assert!(!named("payment_adapter_x.rs", &format!("// {v}")));
        assert!(named("payments.rs", &format!("// {v}")));
        assert!(named(
            "main.rs",
            &format!("let k = \"{}\";", v.to_uppercase())
        ));
        assert!(!named("main.rs", &format!("mod payment_adapter_{v};")));
        assert!(named(
            "main.rs",
            &format!("mod payment_adapter_{v}; // {v}")
        ));
        assert!(!named(
            "billing.md",
            &format!("# Billing\n\n{VENDOR_RECORD}today\n\n{v} was picked.")
        ));
        assert!(named(
            "billing.md",
            &format!("# Billing\n\n{v} was picked.\n\n{VENDOR_RECORD}today")
        ));
        assert!(named(
            "billing.md",
            &format!("{VENDOR_RECORD}today\n\n## Next\n\n{v}")
        ));
        // The record's exemption is billing.md's alone.
        assert!(named("payments.rs", &format!("{VENDOR_RECORD}today\n{v}")));
    }
}
