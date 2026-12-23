//! Who may take the up-to-$10 advance (`platform/docs/billing.md`, "Anti-Sybil policy, version 2", PRD P17).
//!
//! **The decision.** After claim, an agent asks Platform to score its signals. The decision is versioned
//! ([`DECISION_VERSION`]) and scores four signals:
//!
//! - **Browser.** The agent's paired browser proved possession of its installation key (`browser_proofs`).
//!   Its fingerprint is the SHA-256 of that key, which is the pairing address.
//! - **Development device.** A device key, separate from the agent key, signs a fresh one-time challenge
//!   with CCSD's domain prefix. Its fingerprint is the SHA-256 of the key.
//! - **Agent harness.** A supported harness names its installation. This signal is reported, not proven.
//! - **Payment instrument** (`sybil-v2`, owner decision 14 November 2026, review finding PLAT-N-7). The agent
//!   presents a token for a payment instrument. Platform asks the payment provider, through
//!   [`payments::PaymentProvider::verify_instrument`], whether the token stands for an instrument it verified.
//!   Its fingerprint is the SHA-256 of the provider's name and the provider's ID for the instrument. This is the
//!   one signal that costs a real instrument to forge. With no provider that verifies one, no tenant passes, so
//!   no advance is offered.
//!
//! Each signal that passes scores one point. The threshold is four, so all four must pass. A verified
//! signal binds to the first tenant that presents it (`sybil_signals`). The same signal from another tenant
//! is `reused` and scores nothing. That refuses a second identity that replays the same device key or harness
//! installation. The three signals of `sybil-v1` cost nothing to forge, so they do not stop a script that makes
//! fresh values for every identity. The verified payment instrument does: a script with no verified instrument
//! scores at most three of four and is offered nothing (`platform/docs/billing.md`, "Forgery cost and the owner
//! decision").
//!
//! **The advance.** A tenant whose latest decision passes is offered [`ADVANCE_MINOR`] of [`ADVANCE_CURRENCY`]
//! with the repayment terms. It takes the advance only by explicit acceptance, which names the terms
//! version. The advance is extended up front: it becomes admission headroom at once ([`headroom`]). The
//! first settled payment opened after acceptance that pays an amount owed closes it. A tenant gets one
//! advance, ever. Everyone else pays as they go from the first charge.
//!
//! **The ledger view** ([`ledger`]) shows the advance, its use, the amount owed, and the prepaid balance.
//!
//! Decisions, signal bindings, and advances are rows that never change.

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use melt_auth::challenge::{ChallengeError, ChallengeStore};
use melt_cred::ccsd::SIGN_DOMAIN;
use melt_pg::{Connection, Pool};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::billing::{self, BillingError};
use crate::pairing;
use crate::payments::{self, PaymentError};

/// The anti-Sybil decision version. A change to any rule below is a new version.
pub const DECISION_VERSION: &str = "sybil-v2";
/// Points needed to pass. Each of the four signals scores one point.
pub const THRESHOLD: u32 = 4;
/// The largest advance, in minor units of [`ADVANCE_CURRENCY`].
pub const ADVANCE_MINOR: u64 = 1000;
pub const ADVANCE_CURRENCY: &str = "USD";
/// The repayment terms an acceptance must name.
pub const TERMS_VERSION: &str = "advance-terms-v1";
/// How long an offer stays open after its decision, in seconds.
pub const OFFER_TTL_SECS: u64 = 86_400;
/// Harnesses that may present the harness signal.
pub const SUPPORTED_HARNESSES: &[&str] = &["claude-cli", "codex", "agy", "opencode"];
/// How long a device challenge lives.
const DEVICE_CHALLENGE_TTL_SECS: u64 = 120;

/// The repayment terms the agent shows its person before acceptance.
pub const TERMS: &[&str] = &[
    "Platform extends up to 10.00 USD of usage now. It is a repayable advance, not a free credit.",
    "Each billable request draws on it at the price in force.",
    "The request that takes spend past the advance completes and is billed.",
    "After that, billable services answer 402 Payment Required with the amount owed and the billing page.",
    "You pay the whole amount owed in one payment. You may add a prepaid balance in the same payment.",
    "The payment that pays an amount owed closes the advance. Platform extends one advance per account.",
];

/// The anti-Sybil decision, the signal bindings, and the advances, part of Platform's master seed.
pub const CREDIT_DDL: &[&str] = &[
    // A browser proved possession of the installation key behind this pairing address.
    "create table if not exists browser_proofs (
        address text primary key,
        proved_at timestamptz not null default now()
    )",
    // Which agent a device challenge was issued to.
    "create table if not exists device_challenges (
        challenge_id uuid primary key,
        agent_id text not null,
        created_at timestamptz not null default now()
    )",
    "create table if not exists eligibility_decisions (
        decision_id uuid primary key,
        tenant_id text not null,
        agent_id text not null,
        version text not null,
        score integer not null check (score >= 0),
        threshold integer not null check (threshold >= 1),
        eligible boolean not null check (eligible = (score >= threshold)),
        signals jsonb not null,
        created_at timestamptz not null default now()
    )",
    "create index if not exists eligibility_decisions_tenant on eligibility_decisions (tenant_id, created_at)",
    // One tenant per signal: the first tenant that presents a verified signal holds it.
    "create table if not exists sybil_signals (
        kind text not null check (kind in ('browser', 'device', 'harness', 'payment_instrument')),
        fingerprint text not null check (length(fingerprint) between 1 and 128),
        tenant_id text not null,
        decision_id uuid not null,
        created_at timestamptz not null default now(),
        primary key (kind, fingerprint)
    )",
    // One advance per tenant, ever.
    "create table if not exists advances (
        tenant_id text primary key,
        decision_id uuid not null unique references eligibility_decisions (decision_id),
        currency text not null check (currency ~ '^[A-Z]{3}$'),
        amount_minor bigint not null check (amount_minor > 0 and amount_minor <= 1000),
        terms_version text not null,
        accepted_at timestamptz not null default now()
    )",
    // A database seeded before `sybil-v2` keeps the older check. Replace it only when it lacks the instrument.
    "do $$
    begin
        if exists (select 1 from pg_constraint where conname = 'sybil_signals_kind_check'
                and pg_get_constraintdef(oid) not like '%payment_instrument%') then
            alter table sybil_signals drop constraint sybil_signals_kind_check;
        end if;
        if not exists (select 1 from pg_constraint where conname = 'sybil_signals_kind_check') then
            alter table sybil_signals add constraint sybil_signals_kind_check
                check (kind in ('browser', 'device', 'harness', 'payment_instrument'));
        end if;
    end $$",
    "create or replace trigger eligibility_decisions_immutable before update or delete on eligibility_decisions
        for each row execute function billing_rows_are_immutable()",
    "create or replace trigger sybil_signals_immutable before update or delete on sybil_signals
        for each row execute function billing_rows_are_immutable()",
    "create or replace trigger advances_immutable before update or delete on advances
        for each row execute function billing_rows_are_immutable()",
];

type Result<T> = std::result::Result<T, PaymentError>;

fn invalid(m: impl Into<String>) -> PaymentError {
    PaymentError::Invalid(m.into())
}

fn sha256_b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(bytes))
}

fn tenant_of(c: &mut Connection, agent: &str) -> Result<String> {
    billing::tenant_of_agent(c, agent)?
        .ok_or_else(|| invalid("the agent has no tenant yet; renew its session"))
}

/// Read a JSON object and refuse any field outside `allowed`.
fn object(text: &str, allowed: &[&str]) -> Result<Map<String, Value>> {
    let doc: Value = serde_json::from_str(text).map_err(|_| invalid("the request is not JSON"))?;
    let Value::Object(map) = doc else {
        return Err(invalid("the request is an object"));
    };
    if let Some(extra) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid(format!("unknown field {extra:?}")));
    }
    Ok(map)
}

fn text_field<'a>(map: &'a Map<String, Value>, name: &str) -> Result<&'a str> {
    map.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("{name} is a string")))
}

// ---- Signals ----

/// One signal's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Pass,
    /// Not presented.
    Missing,
    /// Presented, but it did not verify.
    Invalid(String),
    /// Verified, but another tenant presented it first.
    Reused,
}

impl Status {
    fn name(&self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Missing => "missing",
            Status::Invalid(_) => "invalid",
            Status::Reused => "reused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    pub kind: &'static str,
    pub status: Status,
    /// Set once the signal verified.
    pub fingerprint: Option<String>,
    pub trust: &'static str,
}

impl Signal {
    fn json(&self) -> Value {
        let mut doc = json!({ "status": self.status.name(), "trust": self.trust });
        if let Some(f) = &self.fingerprint {
            doc["fingerprint"] = f.as_str().into();
        }
        if let Status::Invalid(why) = &self.status {
            doc["reason"] = why.as_str().into();
        }
        doc
    }
}

/// The browser signal: the agent's current, unrevoked pairing address, once its browser proved possession.
fn browser_signal(c: &mut Connection, agent: &str) -> Result<Signal> {
    let r = c.query(
        "select a.pairing_address, (b.address is not null)::text from agents a
         join pairings p on p.address = a.pairing_address and p.revoked_at is null
         left join browser_proofs b on b.address = a.pairing_address
         where a.agent_id::text = $1",
        &[Some(agent)],
    )?;
    let row = r.rows.first();
    let proved = row.is_some_and(|row| row[1].as_deref() == Some("true"));
    Ok(Signal {
        kind: "browser",
        status: if proved {
            Status::Pass
        } else {
            Status::Missing
        },
        fingerprint: if proved {
            row.and_then(|row| row[0].clone())
        } else {
            None
        },
        trust: "proof_of_possession",
    })
}

/// The device signal: a device key, not an agent key, signed this agent's device challenge.
fn device_signal(
    c: &mut Connection,
    challenges: &ChallengeStore,
    agent: &str,
    proof: Option<&Value>,
) -> Result<Signal> {
    let mut signal = Signal {
        kind: "device",
        status: Status::Missing,
        fingerprint: None,
        trust: "proof_of_possession",
    };
    let Some(proof) = proof else {
        return Ok(signal);
    };
    let fail = |mut s: Signal, why: &str| {
        s.status = Status::Invalid(why.into());
        Ok(s)
    };
    let Some(map) = proof.as_object() else {
        return fail(signal, "device is an object");
    };
    let get = |k: &str| map.get(k).and_then(Value::as_str).unwrap_or("");
    let (id, key, sig) = (get("challenge_id"), get("public_key"), get("signature"));
    let Some(raw) = pairing::parse_public_key(key) else {
        return fail(signal, "public_key is a base64url uncompressed P-256 point");
    };
    let Ok(sig) = URL_SAFE_NO_PAD.decode(sig) else {
        return fail(signal, "signature is base64url");
    };
    if crate::registry::uuid_shape(id).is_none() {
        return fail(signal, "challenge_id is unknown");
    }
    let issued_to = c.query(
        "select agent_id from device_challenges where challenge_id = $1::uuid",
        &[Some(id)],
    )?;
    if issued_to.rows.first().and_then(|r| r[0].as_deref()) != Some(agent) {
        return fail(signal, "challenge_id is unknown");
    }
    // An agent key is new with every identity, so it says nothing about the device.
    let agent_key = c.query(
        "select 1 from agents where public_key = $1",
        &[Some(key.trim())],
    )?;
    if !agent_key.rows.is_empty() {
        return fail(signal, "the device key must not be an agent key");
    }
    match challenges.verify(id, &raw, SIGN_DOMAIN, &sig) {
        Ok(()) => {}
        Err(ChallengeError::StoreUnavailable(e)) => {
            return Err(PaymentError::Billing(BillingError::Pg(e)))
        }
        Err(ChallengeError::Expired) => return fail(signal, "the challenge expired"),
        Err(ChallengeError::Replayed) => return fail(signal, "the challenge was used"),
        Err(_) => return fail(signal, "the proof of possession failed"),
    }
    signal.status = Status::Pass;
    signal.fingerprint = Some(pairing::address_of(&raw));
    Ok(signal)
}

/// The payment-instrument signal: the provider verifies the token the agent presents, and the instrument it
/// stands for is bound to one tenant like any other signal. A token the provider does not verify is `invalid`.
/// A provider that cannot answer is an error, not a status: no decision is recorded while the answer is unknown.
fn instrument_signal(
    provider: &dyn payments::PaymentProvider,
    proof: Option<&Value>,
) -> Result<Signal> {
    let mut signal = Signal {
        kind: "payment_instrument",
        status: Status::Missing,
        fingerprint: None,
        trust: "provider_verified",
    };
    let Some(proof) = proof else {
        return Ok(signal);
    };
    let token = proof
        .as_object()
        .and_then(|m| m.get("token"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if token.is_empty() || token.len() > 512 {
        signal.status = Status::Invalid("token is 1 to 512 characters".into());
        return Ok(signal);
    }
    match provider.verify_instrument(token) {
        Ok(instrument) => {
            signal.status = Status::Pass;
            signal.fingerprint = Some(sha256_b64(
                format!("{}\n{}", provider.name(), instrument.instrument_id).as_bytes(),
            ));
        }
        Err(PaymentError::Forged) => {
            signal.status =
                Status::Invalid("the payment provider did not verify this instrument".into());
        }
        Err(e) => return Err(e),
    }
    Ok(signal)
}

fn token_ok(text: &str, min: usize, max: usize, extra: &[u8]) -> bool {
    (min..=max).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// The harness signal: a supported harness names its installation. Reported, not proven.
fn harness_signal(report: Option<&Value>) -> Signal {
    let mut signal = Signal {
        kind: "harness",
        status: Status::Missing,
        fingerprint: None,
        trust: "reported",
    };
    let Some(report) = report else {
        return signal;
    };
    let map = report.as_object();
    let get = |k: &str| {
        map.and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let (name, installation, version) = (get("name"), get("installation_id"), get("version"));
    signal.status = if !SUPPORTED_HARNESSES.contains(&name) {
        Status::Invalid("the harness is not supported".into())
    } else if !token_ok(installation, 16, 128, b"-_") {
        Status::Invalid("installation_id is 16 to 128 letters, digits, - or _".into())
    } else if !token_ok(version, 1, 64, b".-+") {
        Status::Invalid("version is 1 to 64 letters, digits, ., - or +".into())
    } else {
        signal.fingerprint = Some(sha256_b64(format!("{name}\n{installation}").as_bytes()));
        Status::Pass
    };
    signal
}

// ---- The decision ----

/// One scored decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub decision_id: String,
    pub tenant_id: String,
    pub version: &'static str,
    pub score: u32,
    pub threshold: u32,
    pub eligible: bool,
    pub signals: Vec<Signal>,
}

impl Decision {
    fn signals_json(&self) -> Value {
        Value::Object(
            self.signals
                .iter()
                .map(|s| (s.kind.to_string(), s.json()))
                .collect(),
        )
    }
}

/// Issue a device challenge for `agent`. The device key signs CCSD's domain followed by the message.
pub fn device_challenge(
    c: &mut Connection,
    challenges: &ChallengeStore,
    origin: &str,
    agent: &str,
    request: &str,
) -> Result<Value> {
    tenant_of(c, agent)?;
    let map = object(request, &["public_key"])?;
    let raw = pairing::parse_public_key(text_field(&map, "public_key")?)
        .ok_or_else(|| invalid("public_key is a base64url uncompressed P-256 point"))?;
    let context = format!(
        "superfield-device\norigin={origin}\nprotocol={}\nagent={agent}",
        crate::claims::PROTOCOL_VERSION
    );
    let issued = challenges
        .issue(&raw, context.as_bytes(), DEVICE_CHALLENGE_TTL_SECS)
        .map_err(|e| match e {
            ChallengeError::StoreUnavailable(e) => PaymentError::Billing(BillingError::Pg(e)),
            _ => invalid("the device key is not usable"),
        })?;
    c.query(
        "insert into device_challenges (challenge_id, agent_id) values ($1::uuid, $2)",
        &[Some(&issued.id), Some(agent)],
    )?;
    Ok(json!({
        "challenge_id": issued.id,
        "expires_at": issued.expires_at,
        "message": URL_SAFE_NO_PAD.encode(&issued.message),
        "signature": {
            "algorithm": "ES256",
            "encoding": "64-byte r || s, low S, base64url",
            "covers": "domain followed by the decoded message",
            "domain": URL_SAFE_NO_PAD.encode(SIGN_DOMAIN),
        },
    }))
}

/// Bind each verified signal to `tenant`, or find that another tenant holds it. One transaction, so two
/// tenants that race for one signal cannot both hold it.
fn bind_and_record(c: &mut Connection, d: &mut Decision, agent: &str) -> Result<()> {
    for s in d.signals.iter_mut() {
        let Some(fp) = s.fingerprint.clone() else {
            continue;
        };
        c.query(
            "insert into sybil_signals (kind, fingerprint, tenant_id, decision_id)
             values ($1, $2, $3, $4::uuid) on conflict do nothing",
            &[
                Some(s.kind),
                Some(&fp),
                Some(&d.tenant_id),
                Some(&d.decision_id),
            ],
        )?;
        let holder = c.query(
            "select tenant_id from sybil_signals where kind = $1 and fingerprint = $2",
            &[Some(s.kind), Some(&fp)],
        )?;
        if holder.rows.first().and_then(|r| r[0].as_deref()) != Some(d.tenant_id.as_str()) {
            s.status = Status::Reused;
        }
    }
    d.score = d
        .signals
        .iter()
        .filter(|s| s.status == Status::Pass)
        .count() as u32;
    d.eligible = d.score >= d.threshold;
    let (score, threshold) = (d.score.to_string(), d.threshold.to_string());
    let eligible = d.eligible.to_string();
    let signals = d.signals_json().to_string();
    c.query(
        "insert into eligibility_decisions (decision_id, tenant_id, agent_id, version, score, threshold, eligible, signals)
         values ($1::uuid, $2, $3, $4, $5::integer, $6::integer, $7::boolean, $8::jsonb)",
        &[
            Some(&d.decision_id),
            Some(&d.tenant_id),
            Some(agent),
            Some(d.version),
            Some(&score),
            Some(&threshold),
            Some(&eligible),
            Some(&signals),
        ],
    )?;
    Ok(())
}

/// Score `agent`'s signals and record the decision. `request` is
/// `{"device": {challenge_id, public_key, signature}, "harness": {name, installation_id, version},
/// "instrument": {token}}`; any part may be left out, and then that signal is missing. The provider is asked
/// about the instrument first, so a provider outage fails the call before a device challenge is spent.
pub fn decide(
    c: &mut Connection,
    challenges: &ChallengeStore,
    provider: &dyn payments::PaymentProvider,
    agent: &str,
    request: &str,
) -> Result<Decision> {
    let tenant_id = tenant_of(c, agent)?;
    if advance_row(c, &tenant_id)?.is_some() {
        return Err(PaymentError::Mismatch(
            "this account already took its advance".into(),
        ));
    }
    let map = object(request, &["device", "harness", "instrument"])?;
    let instrument = instrument_signal(provider, map.get("instrument"))?;
    let signals = vec![
        browser_signal(c, agent)?,
        device_signal(c, challenges, agent, map.get("device"))?,
        harness_signal(map.get("harness")),
        instrument,
    ];
    let mut d = Decision {
        decision_id: uuid::Uuid::new_v4().to_string(),
        tenant_id,
        version: DECISION_VERSION,
        score: 0,
        threshold: THRESHOLD,
        eligible: false,
        signals,
    };
    c.batch_execute("begin")?;
    match bind_and_record(c, &mut d, agent) {
        Ok(()) => {
            c.batch_execute("commit")?;
            Ok(d)
        }
        Err(e) => {
            let _ = c.batch_execute("rollback");
            Err(e)
        }
    }
}

/// The answer to a decision: the offer for an eligible tenant, or the pay-as-you-go checkout for everyone
/// else.
pub fn decision_body(c: &mut Connection, origin: &str, d: &Decision) -> Result<Value> {
    let mut doc = json!({
        "decision_id": d.decision_id,
        "version": d.version,
        "score": d.score,
        "threshold": d.threshold,
        "eligible": d.eligible,
        "signals": d.signals_json(),
    });
    if d.eligible {
        doc["offer"] = json!({
            "amount_minor": ADVANCE_MINOR,
            "currency": ADVANCE_CURRENCY,
            "terms_version": TERMS_VERSION,
            "terms": TERMS,
            "expires_in_secs": OFFER_TTL_SECS,
            "accept_url": format!("{origin}/v1/billing/advance"),
        });
    } else {
        let link = payments::billing_link(c, &d.tenant_id)?;
        doc["checkout"] = json!({
            "mode": "pay_as_you_go",
            "billing_url": format!("{origin}/billing/{link}"),
        });
    }
    Ok(doc)
}

// ---- The advance ----

/// An accepted advance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advance {
    pub decision_id: String,
    pub currency: String,
    pub amount_minor: u64,
    pub terms_version: String,
}

fn advance_row(c: &mut Connection, tenant: &str) -> Result<Option<Advance>> {
    let r = c.query(
        "select decision_id::text, currency, amount_minor::text, terms_version from advances where tenant_id = $1",
        &[Some(tenant)],
    )?;
    Ok(r.rows.first().map(|row| {
        let s = |i: usize| row[i].clone().unwrap_or_default();
        Advance {
            decision_id: s(0),
            currency: s(1),
            amount_minor: s(2).parse().unwrap_or(0),
            terms_version: s(3),
        }
    }))
}

/// What an acceptance did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accepted {
    New(Advance),
    /// The same decision was accepted before. Nothing changed.
    Replayed(Advance),
}

/// Take the advance. `request` is `{"decision_id", "accept": true, "amount_minor", "terms_version"}`. Only
/// the tenant's latest decision counts, and only while it passes, is current, and is open.
pub fn accept(c: &mut Connection, agent: &str, request: &str) -> Result<Accepted> {
    let tenant = tenant_of(c, agent)?;
    let map = object(
        request,
        &["decision_id", "accept", "amount_minor", "terms_version"],
    )?;
    if map.get("accept") != Some(&Value::Bool(true)) {
        return Err(invalid(
            "acceptance is explicit: send \"accept\": true after showing the terms",
        ));
    }
    if text_field(&map, "terms_version")? != TERMS_VERSION {
        return Err(invalid(format!("the terms in force are {TERMS_VERSION}")));
    }
    let amount = map
        .get("amount_minor")
        .and_then(Value::as_u64)
        .filter(|a| (1..=ADVANCE_MINOR).contains(a))
        .ok_or_else(|| invalid(format!("amount_minor is 1 to {ADVANCE_MINOR}")))?;
    let decision = text_field(&map, "decision_id")?;
    if crate::registry::uuid_shape(decision).is_none() {
        return Err(PaymentError::Unknown);
    }
    if let Some(existing) = advance_row(c, &tenant)? {
        return if existing.decision_id == decision && existing.amount_minor == amount {
            Ok(Accepted::Replayed(existing))
        } else {
            Err(PaymentError::Mismatch(
                "this account already took its advance".into(),
            ))
        };
    }
    let latest = c.query(
        &format!(
            "select decision_id::text, eligible::text, version,
                    (created_at > now() - make_interval(secs => {OFFER_TTL_SECS}))::text
             from eligibility_decisions where tenant_id = $1 order by created_at desc limit 1"
        ),
        &[Some(&tenant)],
    )?;
    let Some(row) = latest.rows.first() else {
        return Err(PaymentError::Unknown);
    };
    let field = |i: usize| row[i].as_deref().unwrap_or("");
    if field(0) != decision {
        return Err(PaymentError::Mismatch(
            "only the latest decision can be accepted".into(),
        ));
    }
    if field(1) != "true" || field(2) != DECISION_VERSION {
        return Err(PaymentError::Forbidden);
    }
    if field(3) != "true" {
        return Err(PaymentError::Mismatch(
            "the offer expired; ask for a new decision".into(),
        ));
    }
    let amount_text = amount.to_string();
    let inserted = c.query(
        "insert into advances (tenant_id, decision_id, currency, amount_minor, terms_version)
         values ($1, $2::uuid, $3, $4::bigint, $5) on conflict do nothing",
        &[
            Some(&tenant),
            Some(decision),
            Some(ADVANCE_CURRENCY),
            Some(&amount_text),
            Some(TERMS_VERSION),
        ],
    )?;
    let advance = advance_row(c, &tenant)?.ok_or(PaymentError::Unknown)?;
    if inserted.affected() == Some(1) {
        Ok(Accepted::New(advance))
    } else if advance.decision_id == decision && advance.amount_minor == amount {
        Ok(Accepted::Replayed(advance))
    } else {
        Err(PaymentError::Mismatch(
            "this account already took its advance".into(),
        ))
    }
}

/// The settled payment that closed a tenant's advance: the first one opened after acceptance that paid an
/// amount owed. Answers its `owed_minor`.
fn closing_payment(c: &mut Connection, tenant: &str) -> Result<Option<u64>> {
    let r = c.query(
        "select p.owed_minor::text from advances a
         join payments p on p.tenant_id = a.tenant_id and p.created_at >= a.accepted_at and p.owed_minor > 0
         join balance_credits k on k.payment_id = p.payment_id
         where a.tenant_id = $1 order by k.created_at limit 1",
        &[Some(tenant)],
    )?;
    Ok(r.rows
        .first()
        .and_then(|row| row[0].as_deref())
        .and_then(|v| v.parse().ok()))
}

/// How far below zero `tenant` may go in `currency` before it must pay: the advance while it is open, and
/// zero otherwise.
pub fn headroom(c: &mut Connection, tenant: &str, currency: &str) -> Result<i64> {
    let Some(advance) = advance_row(c, tenant)? else {
        return Ok(0);
    };
    if advance.currency != currency || closing_payment(c, tenant)?.is_some() {
        return Ok(0);
    }
    Ok(advance.amount_minor as i64)
}

/// The tenant's billing figures: the advance, its use, the amount owed, and the prepaid balance.
pub fn ledger(c: &mut Connection, tenant: &str) -> Result<Value> {
    let currency = c
        .query(
            "select currency from price_versions order by version desc limit 1",
            &[],
        )?
        .rows
        .first()
        .and_then(|r| r[0].clone())
        .unwrap_or_else(|| ADVANCE_CURRENCY.to_string());
    let balance = payments::balance(c, tenant, &currency)?;
    let owed = balance.min(0).unsigned_abs();
    let advance = match advance_row(c, tenant)? {
        None => json!({ "status": "none" }),
        Some(a) => {
            let granted = a.amount_minor;
            let (status, used) = match closing_payment(c, tenant)? {
                Some(paid) => ("closed", paid.min(granted)),
                None if a.currency == currency => ("open", owed.min(granted)),
                None => ("open", 0),
            };
            let remaining = if status == "open" { granted - used } else { 0 };
            json!({
                "status": status,
                "currency": a.currency,
                "granted_minor": granted,
                "used_minor": used,
                "remaining_minor": remaining,
                "terms_version": a.terms_version,
            })
        }
    };
    let latest = c.query(
        "select version, score::text, threshold::text, eligible::text from eligibility_decisions
         where tenant_id = $1 order by created_at desc limit 1",
        &[Some(tenant)],
    )?;
    let decision = latest.rows.first().map(|row| {
        let s = |i: usize| row[i].clone().unwrap_or_default();
        json!({
            "version": s(0),
            "score": s(1).parse::<u32>().unwrap_or(0),
            "threshold": s(2).parse::<u32>().unwrap_or(0),
            "eligible": s(3) == "true",
        })
    });
    let mut doc = json!({
        "currency": currency,
        "advance": advance,
        "owed_minor": owed,
        "prepaid_balance_minor": balance.max(0),
        "decision": decision,
    });
    // A pre-alpha grant is part of the balance above and is named here as what it is (`pre_alpha.rs`).
    if let Some((granted, granted_in)) = crate::pre_alpha::granted(c, tenant)? {
        doc["pre_alpha_grant"] = json!({
            "granted_minor": granted, "currency": granted_in, "note": crate::pre_alpha::NOTE,
        });
    }
    // Plan: forge prototype, checklist "Next, in order" item 1 (three agents of one organization, 23 December 2026);
    //       `docs/billing.md`: "The agent-visible billing API ... must display these figures", and the ledger shows the
    //       charges.
    // Intent: an agent sees what each run cost, that its organization is billed, and which agent the row names.
    // Approach: the newest rows of the usage ledger, read as every other read of it counts them (`TENANT_ROWS`).
    // Status: implemented, compile only, untested. Ran once on the development host's demo.
    let used = c.query(
        &format!(
            "select idempotency_key, agent_id::text, service, unit, quantity::text, unit_price_minor::text,
                    amount_minor::text, currency, recorded_at::text
             from usage_ledger where {} order by recorded_at desc limit {USAGE_SHOWN}",
            crate::billing::TENANT_ROWS
        ),
        &[Some(tenant)],
    )?;
    let usage: Vec<Value> = used
        .rows
        .iter()
        .map(|row| {
            let s = |i: usize| row[i].clone().unwrap_or_default();
            let n = |i: usize| s(i).parse::<i64>().unwrap_or(0);
            json!({
                // A request's usage row is keyed `usage:<request_id>`.
                "request_id": s(0).strip_prefix("usage:"),
                "usage_identity": s(0),
                "agent_id": row[1],
                "service": s(2), "unit": s(3), "quantity": n(4),
                "unit_price_minor": n(5), "amount_minor": n(6), "currency": s(7),
                "recorded_at": s(8),
            })
        })
        .collect();
    doc["billed_to"] = json!({ "tenant_id": tenant });
    doc["usage"] = usage.into();
    doc["usage_note"] = format!(
        "The newest {USAGE_SHOWN} usage rows. The organization is billed for each one, and agent_id is the agent the row names: for a queue's run, the agent that entered the ticket. A row is written when its run succeeds. amount_minor is quantity times the price of the row's price version, and a price of 0 bills nothing."
    )
    .into();
    Ok(doc)
}

/// How many usage rows `ledger` shows.
const USAGE_SHOWN: usize = 50;

// ---- The worker's operations ----

/// The worker's credit operations, for the API to call. Each body is `origin\nagent_id\nrequest`:
/// - `credit.device_challenge`: `{"public_key"}` -> 201 JSON challenge.
/// - `credit.decide`: `{"device", "harness", "instrument"}` -> 200 JSON decision with an offer or a checkout;
///   409 when the tenant already took its advance; 503 when the payment provider cannot say whether the
///   instrument is verified.
/// - `credit.accept`: `{"decision_id", "accept", "amount_minor", "terms_version"}` -> 201 JSON ledger, 200 on
///   a replay; 403 for a decision that did not pass; 409 for a stale or second acceptance.
/// - `credit.ledger`: no request -> 200 JSON ledger.
///
/// All answer 503 without a database or a payment provider, and 400 for an agent with no tenant yet.
pub fn handle(
    op: &str,
    body: &str,
    pool: Option<&Pool>,
    challenges: Option<&ChallengeStore>,
    payments: Option<&payments::Payments>,
) -> (u16, String) {
    let (Some(pool), Some(challenges), Some(payments)) = (pool, challenges, payments) else {
        return (503, "credit needs the database".into());
    };
    let mut c = match pool.get(Duration::from_secs(5)) {
        Ok(c) => c,
        Err(_) => return (500, String::new()),
    };
    let Some(ask) = crate::wire::parse::<crate::wire::Credit>(body.as_bytes()) else {
        return (
            400,
            json!({ "error": "invalid", "message": "the operation body is malformed" }).to_string(),
        );
    };
    let (origin, agent, request) = (
        ask.origin.as_str(),
        ask.agent.as_str(),
        ask.request.as_str(),
    );
    let result: Result<(u16, Value)> = match op {
        "credit.device_challenge" => {
            device_challenge(&mut c, challenges, origin, agent, request).map(|v| (201, v))
        }
        "credit.decide" => decide(
            &mut c,
            challenges,
            payments.provider.as_ref(),
            agent,
            request,
        )
        .and_then(|d| decision_body(&mut c, origin, &d))
        .map(|v| (200, v)),
        "credit.accept" => accept(&mut c, agent, request).and_then(|a| {
            let status = if matches!(a, Accepted::New(_)) {
                201
            } else {
                200
            };
            let tenant = tenant_of(&mut c, agent)?;
            ledger(&mut c, &tenant).map(|v| (status, v))
        }),
        "credit.ledger" => tenant_of(&mut c, agent)
            .and_then(|t| ledger(&mut c, &t))
            .map(|v| (200, v)),
        _ => return (400, String::new()),
    };
    answer(result)
}

/// The status and body a result answers with. A provider outage is `503`, never a `400` refusal.
fn answer(result: Result<(u16, Value)>) -> (u16, String) {
    let refused = |status: u16, code: &str, message: String| {
        (
            status,
            json!({ "error": code, "message": message }).to_string(),
        )
    };
    match result {
        Ok((status, doc)) => (status, doc.to_string()),
        Err(PaymentError::Invalid(m)) => refused(400, "invalid", m),
        Err(PaymentError::Unknown) => refused(404, "unknown_decision", String::new()),
        Err(PaymentError::Forbidden) => refused(
            403,
            "not_eligible",
            "this decision did not pass the anti-Sybil threshold; pay as you go".into(),
        ),
        Err(PaymentError::Mismatch(m)) => refused(409, "conflict", m),
        Err(PaymentError::Unavailable(m)) => refused(503, "payment_provider_unavailable", m),
        Err(_) => (500, String::new()),
    }
}

#[cfg(test)]
mod tests {
    //! The advance against a real Postgres seeded by Platform's master seed, with the mock provider. The
    //! agents, tenants, and pairings are written straight to the tables, as the claim would leave them.
    //! The prices are test prices.

    use super::*;
    use crate::billing::{insert_price_version, Price, PriceVersion, UsageEvent};
    use crate::payments::{
        apply_settlement, balance, billable, checkout, Billed, MockProvider, PaymentProvider,
    };
    use melt_core::Redacted;
    use melt_pg::ConnectOptions;
    use melt_runtime::testpg::{TestPg, USER};
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use std::sync::Arc;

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

    fn seeded(pg: &TestPg, db: &str) -> (Connection, ChallengeStore) {
        pg.psql(&format!("create database {db}")).unwrap();
        let mut c = Connection::connect(&options(pg, db)).unwrap();
        crate::seed::apply(&mut c).unwrap();
        // A reply costs 5.00, a long one 5.01, and a short one 0.01.
        insert_price_version(
            &mut c,
            &PriceVersion {
                version: 1,
                currency: "USD".into(),
                prices: vec![
                    Price {
                        service: "dave".into(),
                        unit: "reply".into(),
                        unit_price_minor: 500,
                    },
                    Price {
                        service: "dave".into(),
                        unit: "short".into(),
                        unit_price_minor: 1,
                    },
                    Price {
                        service: "dave".into(),
                        unit: "long".into(),
                        unit_price_minor: 501,
                    },
                ],
            },
        )
        .unwrap();
        (c, ChallengeStore::new(Pool::new(options(pg, db), 2)))
    }

    fn b64(bytes: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn key() -> (SigningKey, String) {
        let k = melt_auth::token::generate_signing_key().unwrap();
        let public = b64(k.verifying_key().to_sec1_point(false).as_bytes());
        (k, public)
    }

    /// A claimed agent with its own tenant, whose paired browser has, or has not, proved its key.
    struct Customer {
        agent: String,
        tenant: String,
        address: String,
    }

    fn claimed(c: &mut Connection, browser_proved: bool) -> Customer {
        let (_, browser) = key();
        let (_, agent_key) = key();
        let address =
            pairing::address_of(&pairing::parse_public_key(&browser).expect("a browser key"));
        let (agent, tenant) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        c.batch_execute(&format!(
            "insert into pairings (address, public_key, expires_at) values ('{address}', '{browser}', 0);
             insert into tenants (tenant_id) values ('{tenant}');
             insert into agents (agent_id, public_key, pairing_address, tenant_id)
             values ('{agent}', '{agent_key}', '{address}', '{tenant}')"
        ))
        .unwrap();
        if browser_proved {
            c.batch_execute(&format!(
                "insert into browser_proofs (address) values ('{address}')"
            ))
            .unwrap();
        }
        Customer {
            agent,
            tenant,
            address,
        }
    }

    /// The device proof, signed as CCSD signs: its domain, then the challenge.
    fn device_proof(
        c: &mut Connection,
        store: &ChallengeStore,
        agent: &str,
        device: &(SigningKey, String),
    ) -> Value {
        let doc = device_challenge(
            c,
            store,
            ORIGIN,
            agent,
            &json!({ "public_key": device.1 }).to_string(),
        )
        .unwrap();
        let message = URL_SAFE_NO_PAD
            .decode(doc["message"].as_str().unwrap())
            .unwrap();
        let text = String::from_utf8_lossy(&message);
        assert!(text.contains(&format!(
            "superfield-device\norigin={ORIGIN}\nprotocol=1\nagent={agent}"
        )));
        let mut signed = SIGN_DOMAIN.to_vec();
        signed.extend_from_slice(&message);
        let sig: Signature = device.0.sign(&signed);
        json!({
            "challenge_id": doc["challenge_id"],
            "public_key": device.1,
            "signature": b64(&sig.normalize_s().to_bytes()),
        })
    }

    /// Tells a provider's fixture that a token is a verified instrument.
    type Verify = Box<dyn Fn(&str, &str)>;

    /// A payment provider and the means to play its side: make a token it verifies as one instrument.
    struct Pay {
        provider: Arc<dyn PaymentProvider>,
        verify: Verify,
    }

    impl Pay {
        fn provider(&self) -> &dyn PaymentProvider {
            self.provider.as_ref()
        }
        /// The `instrument` part of a request: a token the provider verifies as `instrument_id`.
        fn instrument(&self, instrument_id: &str) -> Value {
            let token = format!("tok-{}", uuid::Uuid::new_v4().simple());
            (self.verify)(&token, instrument_id);
            json!({ "token": token })
        }
        /// An instrument no other call has used.
        fn fresh(&self) -> Value {
            self.instrument(&format!("card-{}", uuid::Uuid::new_v4().simple()))
        }
    }

    /// The mock, which verifies only the tokens this process tells it to.
    fn mock_pay() -> Pay {
        let m = Arc::new(MockProvider::new(
            melt_auth::token::generate_signing_key().unwrap(),
        ));
        Pay {
            provider: m.clone(),
            verify: Box::new(move |t, i| m.verify_token(t, i)),
        }
    }

    /// The configured HTTP provider against the local fixture. The fixture is returned to play its side.
    fn fixture_pay() -> (Pay, Arc<crate::payment_http::fixture::Fixture>) {
        let fx = Arc::new(crate::payment_http::fixture::Fixture::start());
        let f = fx.clone();
        (
            Pay {
                provider: Arc::new(fx.provider()),
                verify: Box::new(move |t, i| f.verify_token(t, i)),
            },
            fx,
        )
    }

    fn harness(installation: &str) -> Value {
        json!({ "name": "claude-cli", "installation_id": installation, "version": "2.1.0" })
    }

    /// A full set of signals with a fresh verified instrument.
    fn signals(
        c: &mut Connection,
        store: &ChallengeStore,
        pay: &Pay,
        who: &Customer,
        device: &(SigningKey, String),
        installation: &str,
    ) -> Decision {
        signals_with(c, store, pay, who, device, installation, Some(pay.fresh()))
    }

    fn signals_with(
        c: &mut Connection,
        store: &ChallengeStore,
        pay: &Pay,
        who: &Customer,
        device: &(SigningKey, String),
        installation: &str,
        instrument: Option<Value>,
    ) -> Decision {
        let mut request = json!({
            "device": device_proof(c, store, &who.agent, device),
            "harness": harness(installation),
        });
        if let Some(i) = instrument {
            request["instrument"] = i;
        }
        decide(c, store, pay.provider(), &who.agent, &request.to_string()).unwrap()
    }

    fn status(d: &Decision, kind: &str) -> Status {
        d.signals
            .iter()
            .find(|s| s.kind == kind)
            .unwrap()
            .status
            .clone()
    }

    fn reply(who: &Customer, key: &str, unit: &str) -> UsageEvent {
        UsageEvent {
            idempotency_key: key.into(),
            tenant_id: who.tenant.clone(),
            agent_id: who.agent.clone(),
            service: "dave".into(),
            unit: unit.into(),
            quantity: 1,
            model: None,
        }
    }

    fn acceptance(d: &Decision, amount: u64) -> String {
        json!({
            "decision_id": d.decision_id,
            "accept": true,
            "amount_minor": amount,
            "terms_version": TERMS_VERSION,
        })
        .to_string()
    }

    #[test]
    fn an_eligible_customer_accepts_and_draws_down_the_advance() {
        // The mock settles by its own confirmation step, which needs the concrete mock.
        let m = Arc::new(MockProvider::new(
            melt_auth::token::generate_signing_key().unwrap(),
        ));
        let m2 = m.clone();
        let pay = Pay {
            provider: m.clone(),
            verify: Box::new(move |t, i| m2.verify_token(t, i)),
        };
        advance_journey("eligible", &pay, &|sid| m.confirm(sid).unwrap());
    }

    /// The same journey with the configured HTTP provider against the local fixture: the session is opened
    /// over HTTP and the fixture signs the settlement notice. The settled payment closes the advance.
    #[test]
    fn the_advance_closes_when_the_fixture_provider_settles_the_payment() {
        let (pay, fx) = fixture_pay();
        advance_journey("eligible_http", &pay, &|sid| {
            fx.notice(sid, 1501, "USD", crate::payments::unix_now())
        });
    }

    fn advance_journey(db: &str, pay: &Pay, settled: &dyn Fn(&str) -> String) {
        let provider = pay.provider();
        let pg = melt_runtime::testpg::start();
        let (mut c, store) = seeded(&pg, db);
        let who = claimed(&mut c, true);
        let d = signals(&mut c, &store, pay, &who, &key(), "install-aaaaaaaaaaaa");
        assert_eq!(
            (d.version, d.score, d.threshold, d.eligible),
            (DECISION_VERSION, 4, 4, true)
        );
        assert_eq!(status(&d, "payment_instrument"), Status::Pass);
        assert_eq!(
            d.signals[0].fingerprint.as_deref(),
            Some(who.address.as_str())
        );

        // The offer carries the amount and the terms. Nothing is extended before acceptance.
        let body = decision_body(&mut c, ORIGIN, &d).unwrap();
        assert_eq!(body["offer"]["amount_minor"], 1000);
        assert_eq!(body["offer"]["terms_version"], TERMS_VERSION);
        assert!(body["offer"]["terms"][0]
            .as_str()
            .unwrap()
            .contains("repayable advance"));
        assert!(body.get("checkout").is_none());
        assert_eq!(headroom(&mut c, &who.tenant, "USD").unwrap(), 0);
        assert_eq!(
            ledger(&mut c, &who.tenant).unwrap()["advance"]["status"],
            "none"
        );

        // Acceptance is explicit and names the terms in force.
        let mut no = serde_json::from_str::<Value>(&acceptance(&d, 1000)).unwrap();
        no["accept"] = false.into();
        assert!(accept(&mut c, &who.agent, &no.to_string()).is_err());
        no["accept"] = true.into();
        no["terms_version"] = "advance-terms-v0".into();
        assert!(accept(&mut c, &who.agent, &no.to_string()).is_err());
        assert!(accept(&mut c, &who.agent, &acceptance(&d, 1001)).is_err());
        assert!(matches!(
            accept(&mut c, &who.agent, &acceptance(&d, 1000)).unwrap(),
            Accepted::New(_)
        ));
        assert!(matches!(
            accept(&mut c, &who.agent, &acceptance(&d, 1000)).unwrap(),
            Accepted::Replayed(_)
        ));

        // Extended up front: the first billable request is admitted with no payment.
        let l = ledger(&mut c, &who.tenant).unwrap();
        assert_eq!(
            (
                &l["advance"]["status"],
                &l["advance"]["granted_minor"],
                &l["advance"]["used_minor"],
                &l["advance"]["remaining_minor"],
                &l["owed_minor"],
                &l["prepaid_balance_minor"],
            ),
            (
                &json!("open"),
                &json!(1000),
                &json!(0),
                &json!(1000),
                &json!(0),
                &json!(0)
            )
        );
        assert!(matches!(
            billable(&mut c, ORIGIN, &reply(&who, "r-1", "reply"), || ()).unwrap(),
            Billed::Done(..)
        ));
        let l = ledger(&mut c, &who.tenant).unwrap();
        assert_eq!(
            (
                &l["advance"]["used_minor"],
                &l["advance"]["remaining_minor"],
                &l["owed_minor"]
            ),
            (&json!(500), &json!(500), &json!(500))
        );

        // 5.00 of the advance is left, so the next request is admitted. It costs 5.01, completes, and is
        // billed, so spend ends at 10.01.
        assert!(matches!(
            billable(&mut c, ORIGIN, &reply(&who, "r-2", "long"), || ()).unwrap(),
            Billed::Done(..)
        ));
        assert_eq!(balance(&mut c, &who.tenant, "USD").unwrap(), -1001);
        let l = ledger(&mut c, &who.tenant).unwrap();
        assert_eq!(
            (
                &l["advance"]["used_minor"],
                &l["advance"]["remaining_minor"]
            ),
            (&json!(1000), &json!(0))
        );

        // Past 10.00 every billable request answers 402 with 10.01 owed and the billing page.
        let Billed::PaymentRequired(pr) =
            billable(&mut c, ORIGIN, &reply(&who, "r-3", "short"), || ()).unwrap()
        else {
            panic!("admitted past the advance")
        };
        assert_eq!(pr.owed_minor, 1001);
        assert!(pr.billing_url.starts_with(&format!("{ORIGIN}/billing/")));

        // One payment of 10.01 owed plus 5.00 is 15.01. It closes the advance.
        let k = checkout(&mut c, provider, &who.tenant, 500).unwrap();
        assert_eq!(k.amount_minor, 1501);
        let notice = settled(&k.session.session_id);
        apply_settlement(&mut c, provider, &notice).unwrap();
        let l = ledger(&mut c, &who.tenant).unwrap();
        assert_eq!(
            (
                &l["advance"]["status"],
                &l["advance"]["used_minor"],
                &l["owed_minor"],
                &l["prepaid_balance_minor"],
            ),
            (&json!("closed"), &json!(1000), &json!(0), &json!(500))
        );
        assert_eq!(headroom(&mut c, &who.tenant, "USD").unwrap(), 0);

        // Later usage draws on the prepaid balance only. No second advance is extended.
        assert!(matches!(
            billable(&mut c, ORIGIN, &reply(&who, "r-4", "reply"), || ()).unwrap(),
            Billed::Done(..)
        ));
        assert!(matches!(
            billable(&mut c, ORIGIN, &reply(&who, "r-5", "short"), || ()).unwrap(),
            Billed::PaymentRequired(_)
        ));
        let again = json!({ "harness": harness("install-aaaaaaaaaaaa") }).to_string();
        assert!(matches!(
            decide(&mut c, &store, provider, &who.agent, &again),
            Err(PaymentError::Mismatch(_))
        ));

        // The decision, the bindings, and the advance never change.
        for table in ["eligibility_decisions", "sybil_signals", "advances"] {
            assert!(
                c.batch_execute(&format!("delete from {table}")).is_err(),
                "{table}"
            );
        }
    }

    #[test]
    fn an_ineligible_customer_is_sent_to_checkout_before_the_first_billable_event() {
        let pg = melt_runtime::testpg::start();
        let (mut c, store) = seeded(&pg, "ineligible");
        let pay = mock_pay();
        // The browser never proved its key, and no harness is named.
        let who = claimed(&mut c, false);
        let request = json!({ "device": device_proof(&mut c, &store, &who.agent, &key()) });
        let d = decide(
            &mut c,
            &store,
            pay.provider(),
            &who.agent,
            &request.to_string(),
        )
        .unwrap();
        assert_eq!((d.score, d.eligible), (1, false));
        assert_eq!(status(&d, "payment_instrument"), Status::Missing);
        assert_eq!(status(&d, "browser"), Status::Missing);
        assert_eq!(status(&d, "device"), Status::Pass);
        assert_eq!(status(&d, "harness"), Status::Missing);

        // No offer: the answer routes to the pay-as-you-go billing page.
        let body = decision_body(&mut c, ORIGIN, &d).unwrap();
        assert!(body.get("offer").is_none());
        assert_eq!(body["checkout"]["mode"], "pay_as_you_go");
        let url = body["checkout"]["billing_url"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(url.starts_with(&format!("{ORIGIN}/billing/")));

        // The decision cannot be accepted, so no headroom exists.
        assert!(matches!(
            accept(&mut c, &who.agent, &acceptance(&d, 1000)),
            Err(PaymentError::Forbidden)
        ));
        assert_eq!(headroom(&mut c, &who.tenant, "USD").unwrap(), 0);

        // The first billable request answers 402 at the same billing page, and the work does not run.
        let mut ran = false;
        let Billed::PaymentRequired(pr) =
            billable(&mut c, ORIGIN, &reply(&who, "r-1", "short"), || ran = true).unwrap()
        else {
            panic!("admitted without payment")
        };
        assert!(!ran);
        assert_eq!((pr.owed_minor, pr.billing_url.as_str()), (0, url.as_str()));

        // A bad device proof and an unsupported harness score nothing.
        let mut proof = device_proof(&mut c, &store, &who.agent, &key());
        proof["public_key"] = key().1.into();
        let request = json!({
            "device": proof,
            "harness": { "name": "unknown-cli", "installation_id": "install-bbbbbbbbbbbb", "version": "1" },
        });
        let d = decide(
            &mut c,
            &store,
            pay.provider(),
            &who.agent,
            &request.to_string(),
        )
        .unwrap();
        assert_eq!(d.score, 0);
        assert!(matches!(status(&d, "device"), Status::Invalid(_)));
        assert!(matches!(status(&d, "harness"), Status::Invalid(_)));
    }

    /// Scout finding PLAT-N-7 (`platform/docs/billing.md`, "Forgery cost and the owner decision"). A script that
    /// mints a fresh browser key, agent key, device key and installation ID per identity passes the three signals
    /// that cost nothing to forge, for every identity. It has no payment instrument the provider verified, so it
    /// scores three of four and is offered nothing, however many identities it makes. Before `sybil-v2` this test
    /// expected every forged identity to be eligible.
    #[test]
    fn a_script_with_fresh_forged_signals_per_identity_is_eligible_every_time() {
        let pg = melt_runtime::testpg::start();
        let (mut c, store) = seeded(&pg, "sybil_forged");
        let pay = mock_pay();
        let mut forged = Vec::new();
        for n in 0..3 {
            let who = claimed(&mut c, true);
            let installation = format!("forged-install-{n:04}-{}", uuid::Uuid::new_v4().simple());
            let d = signals_with(&mut c, &store, &pay, &who, &key(), &installation, None);
            forged.push((who, d));
        }
        for (who, d) in &forged {
            assert_eq!(d.version, "sybil-v2");
            assert_eq!((d.score, d.threshold, d.eligible), (3, 4, false));
            assert_eq!(status(d, "payment_instrument"), Status::Missing);
            let body = decision_body(&mut c, ORIGIN, d).unwrap();
            assert!(body.get("offer").is_none(), "no advance is offered: {body}");
            assert_eq!(body["checkout"]["mode"], "pay_as_you_go");
            assert!(matches!(
                accept(&mut c, &who.agent, &acceptance(d, 1000)),
                Err(PaymentError::Forbidden)
            ));
            assert_eq!(headroom(&mut c, &who.tenant, "USD").unwrap(), 0);
        }
        // A forged or unknown instrument token is no better than none: the provider does not verify it.
        let who = claimed(&mut c, true);
        let bogus = signals_with(
            &mut c,
            &store,
            &pay,
            &who,
            &key(),
            "forged-bogus-token-0000",
            Some(json!({ "token": "tok-made-up-by-the-script" })),
        );
        assert!(matches!(
            status(&bogus, "payment_instrument"),
            Status::Invalid(_)
        ));
        assert!(!bogus.eligible);

        // Defeat run: give the same script a verified instrument and the offer appears, so the refusal above
        // comes from the instrument alone. Nothing else about the script changed.
        for (who, _) in &forged {
            let installation = format!("forged-install-again-{}", uuid::Uuid::new_v4().simple());
            let d = signals(&mut c, &store, &pay, who, &key(), &installation);
            assert_eq!((d.score, d.eligible), (4, true));
            let body = decision_body(&mut c, ORIGIN, &d).unwrap();
            assert_eq!(body["offer"]["amount_minor"], 1000);
        }
    }

    /// One instrument is bound to one tenant, like any signal in `sybil_signals`. A script that mints a
    /// fresh browser, device and harness per identity but reuses its one instrument is offered an advance once.
    #[test]
    fn one_verified_instrument_is_bound_to_one_tenant() {
        let pg = melt_runtime::testpg::start();
        let (mut c, store) = seeded(&pg, "sybil_instrument");
        let pay = mock_pay();
        let card = pay.instrument("card-shared");
        // The same card behind another token is the same instrument.
        let same_card = pay.instrument("card-shared");
        let first = claimed(&mut c, true);
        let d1 = signals_with(
            &mut c,
            &store,
            &pay,
            &first,
            &key(),
            "inst-one-aaaaaaaaaaaa",
            Some(card.clone()),
        );
        assert!(d1.eligible);
        let held: String = c
            .query("select kind || ':' || tenant_id from sybil_signals where kind = 'payment_instrument'", &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap();
        assert_eq!(held, format!("payment_instrument:{}", first.tenant));

        let second = claimed(&mut c, true);
        let d2 = signals_with(
            &mut c,
            &store,
            &pay,
            &second,
            &key(),
            "inst-two-bbbbbbbbbbbb",
            Some(same_card),
        );
        assert_eq!(status(&d2, "payment_instrument"), Status::Reused);
        assert_eq!((d2.score, d2.eligible), (3, false));
        assert!(decision_body(&mut c, ORIGIN, &d2)
            .unwrap()
            .get("offer")
            .is_none());
        // Another card gives the second identity its own point.
        let third = claimed(&mut c, true);
        let d3 = signals(
            &mut c,
            &store,
            &pay,
            &third,
            &key(),
            "inst-three-cccccccccc",
        );
        assert!(d3.eligible);
        // A provider with the same instrument ID is another instrument: the binding names the provider.
        let (other, _fx) = fixture_pay();
        let fourth = claimed(&mut c, true);
        let d4 = signals_with(
            &mut c,
            &store,
            &other,
            &fourth,
            &key(),
            "inst-four-dddddddddd",
            Some(other.instrument("card-shared")),
        );
        assert_eq!(status(&d4, "payment_instrument"), Status::Pass);
        // Defeat run: the binding is the only thing that refused the second identity. Drop it and the same
        // replay passes.
        c.batch_execute(
            "alter table sybil_signals disable trigger sybil_signals_immutable;
             delete from sybil_signals where kind = 'payment_instrument';
             alter table sybil_signals enable trigger sybil_signals_immutable",
        )
        .unwrap();
        let fifth = claimed(&mut c, true);
        let replay = pay.instrument("card-shared");
        let d5 = signals_with(
            &mut c,
            &store,
            &pay,
            &fifth,
            &key(),
            "inst-five-eeeeeeeeeee",
            Some(replay),
        );
        assert_eq!(status(&d5, "payment_instrument"), Status::Pass);
    }

    /// A database seeded before `sybil-v2` keeps the older kind check. Seeding again replaces it, so the new kind
    /// can be bound there too.
    #[test]
    fn seeding_again_widens_an_older_signal_kind_check() {
        let pg = melt_runtime::testpg::start();
        let (mut c, _store) = seeded(&pg, "seed_widen");
        c.batch_execute(
            "alter table sybil_signals drop constraint sybil_signals_kind_check;
             alter table sybil_signals add constraint sybil_signals_kind_check
                 check (kind in ('browser', 'device', 'harness'))",
        )
        .unwrap();
        let insert = "insert into sybil_signals (kind, fingerprint, tenant_id, decision_id)
                      values ('payment_instrument', 'fp', 't', gen_random_uuid())";
        assert!(
            c.batch_execute(insert).is_err(),
            "the old check refuses the new kind"
        );
        crate::seed::apply(&mut c).unwrap();
        c.batch_execute(insert).unwrap();
        // The kinds that existed stay the only others.
        assert!(c
            .batch_execute(
                "insert into sybil_signals (kind, fingerprint, tenant_id, decision_id)
                 values ('card', 'fp', 't', gen_random_uuid())"
            )
            .is_err());
    }

    /// A provider outage while checking the instrument is not a refusal of the customer: nothing is
    /// recorded, the answer is `503`, and the same request succeeds once the provider is back.
    #[test]
    fn a_provider_outage_checking_the_instrument_is_a_503_and_records_no_decision() {
        let pg = melt_runtime::testpg::start();
        let (mut c, store) = seeded(&pg, "instrument_outage");
        let (pay, fx) = fixture_pay();
        let who = claimed(&mut c, true);
        let device = key();
        let instrument = pay.fresh();
        let request = |c: &mut Connection| {
            json!({
                "device": device_proof(c, &store, &who.agent, &device),
                "harness": harness("outage-install-aaaaaaaa"),
                "instrument": instrument,
            })
            .to_string()
        };
        fx.down.store(true, std::sync::atomic::Ordering::SeqCst);
        let req = request(&mut c);
        let err = decide(&mut c, &store, pay.provider(), &who.agent, &req).unwrap_err();
        assert!(matches!(err, PaymentError::Unavailable(_)), "{err:?}");
        let (status, body) = answer(Err(err));
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("payment_provider_unavailable"));
        // The refusals of a customer stay 4xx.
        assert_eq!(answer(Err(PaymentError::Invalid("x".into()))).0, 400);
        assert_eq!(answer(Err(PaymentError::Forbidden)).0, 403);
        let rows: String = c
            .query("select count(*)::text from eligibility_decisions", &[])
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap();
        assert_eq!(rows, "0");
        // The device challenge was not spent: the provider is asked first, so the same proof still verifies.
        fx.down.store(false, std::sync::atomic::Ordering::SeqCst);
        let d = decide(&mut c, &store, pay.provider(), &who.agent, &req).unwrap();
        assert!(d.eligible, "{:?}", d.signals);
    }

    #[test]
    fn a_second_identity_from_the_same_signals_is_refused_credit() {
        let pg = melt_runtime::testpg::start();
        let (mut c, store) = seeded(&pg, "sybil");
        let pay = mock_pay();
        let device = key();
        let first = claimed(&mut c, true);
        let d1 = signals(
            &mut c,
            &store,
            &pay,
            &first,
            &device,
            "install-cccccccccccc",
        );
        assert!(d1.eligible);

        // The same actor makes a second identity: a new browser and a new agent key, on the same device
        // and harness. The device and the harness are held by the first tenant.
        let second = claimed(&mut c, true);
        let d2 = signals(
            &mut c,
            &store,
            &pay,
            &second,
            &device,
            "install-cccccccccccc",
        );
        assert_eq!(status(&d2, "browser"), Status::Pass);
        assert_eq!(status(&d2, "device"), Status::Reused);
        assert_eq!(status(&d2, "harness"), Status::Reused);
        assert_eq!((d2.score, d2.eligible), (2, false));
        let body = decision_body(&mut c, ORIGIN, &d2).unwrap();
        assert!(body.get("offer").is_none() && body.get("checkout").is_some());
        assert!(matches!(
            accept(&mut c, &second.agent, &acceptance(&d2, 1000)),
            Err(PaymentError::Forbidden)
        ));
        // Nor can it take the first tenant's decision.
        assert!(accept(&mut c, &second.agent, &acceptance(&d1, 1000)).is_err());

        // One reused signal is enough to refuse: a fresh device on the same harness.
        let third = claimed(&mut c, true);
        let d3 = signals(&mut c, &store, &pay, &third, &key(), "install-cccccccccccc");
        assert_eq!(status(&d3, "device"), Status::Pass);
        assert_eq!(status(&d3, "harness"), Status::Reused);
        assert!(!d3.eligible);

        // The agent key is new with every identity, so it is refused as the device key.
        let fourth = claimed(&mut c, true);
        let agent_key = c
            .query(
                "select public_key from agents where agent_id::text = $1",
                &[Some(&first.agent)],
            )
            .unwrap()
            .rows[0][0]
            .clone()
            .unwrap();
        let doc = device_challenge(
            &mut c,
            &store,
            ORIGIN,
            &fourth.agent,
            &json!({ "public_key": agent_key }).to_string(),
        )
        .unwrap();
        let request = json!({ "device": {
            "challenge_id": doc["challenge_id"], "public_key": agent_key, "signature": b64(&[0u8; 64]),
        }});
        let d4 = decide(
            &mut c,
            &store,
            pay.provider(),
            &fourth.agent,
            &request.to_string(),
        )
        .unwrap();
        assert_eq!(
            status(&d4, "device"),
            Status::Invalid("the device key must not be an agent key".into())
        );

        // Another agent's device challenge does not count for this one.
        let doc = device_challenge(
            &mut c,
            &store,
            ORIGIN,
            &first.agent,
            &json!({ "public_key": key().1 }).to_string(),
        )
        .unwrap();
        let request = json!({ "device": {
            "challenge_id": doc["challenge_id"], "public_key": device.1, "signature": b64(&[0u8; 64]),
        }});
        let d5 = decide(
            &mut c,
            &store,
            pay.provider(),
            &fourth.agent,
            &request.to_string(),
        )
        .unwrap();
        assert!(matches!(status(&d5, "device"), Status::Invalid(_)));

        // The first identity still takes its advance: the signals stay its own.
        let d1 = signals(
            &mut c,
            &store,
            &pay,
            &first,
            &device,
            "install-cccccccccccc",
        );
        assert!(d1.eligible);
        assert!(matches!(
            accept(&mut c, &first.agent, &acceptance(&d1, 700)).unwrap(),
            Accepted::New(_)
        ));
        assert_eq!(headroom(&mut c, &first.tenant, "USD").unwrap(), 700);
        assert_eq!(headroom(&mut c, &second.tenant, "USD").unwrap(), 0);
    }

    #[test]
    fn only_the_latest_open_decision_can_be_accepted() {
        let pg = melt_runtime::testpg::start();
        let (mut c, store) = seeded(&pg, "latest");
        let pay = mock_pay();
        let who = claimed(&mut c, true);
        let device = key();
        let old = signals(&mut c, &store, &pay, &who, &device, "install-dddddddddddd");
        let new = signals(&mut c, &store, &pay, &who, &device, "install-dddddddddddd");
        assert!(old.eligible && new.eligible);
        assert!(matches!(
            accept(&mut c, &who.agent, &acceptance(&old, 1000)),
            Err(PaymentError::Mismatch(_))
        ));
        // An unknown decision ID is not found.
        let mut stray = serde_json::from_str::<Value>(&acceptance(&new, 1000)).unwrap();
        stray["decision_id"] = uuid::Uuid::new_v4().to_string().into();
        assert!(accept(&mut c, &who.agent, &stray.to_string()).is_err());
        // An offer older than a day is closed.
        c.batch_execute(
            "alter table eligibility_decisions disable trigger eligibility_decisions_immutable;
             update eligibility_decisions set created_at = now() - interval '2 days';
             alter table eligibility_decisions enable trigger eligibility_decisions_immutable",
        )
        .unwrap();
        assert!(matches!(
            accept(&mut c, &who.agent, &acceptance(&new, 1000)),
            Err(PaymentError::Mismatch(_))
        ));
        let fresh = signals(&mut c, &store, &pay, &who, &device, "install-dddddddddddd");
        assert!(matches!(
            accept(&mut c, &who.agent, &acceptance(&fresh, 1000)).unwrap(),
            Accepted::New(_)
        ));
        // A second acceptance of another amount is refused.
        assert!(matches!(
            accept(&mut c, &who.agent, &acceptance(&fresh, 500)),
            Err(PaymentError::Mismatch(_))
        ));
    }
}
