//! Pre-alpha credits: an opening balance of fake credits for every organization (forge prototype plan, owner
//! decision 17).
//!
//! Owner, 23 December 2026: "in this pre alpha mode we should create and give fake credits to users."
//!
//! **Off by default.** `PLATFORM_PRE_ALPHA_CREDIT_MINOR` is the one setting: a whole number of minor units, 1 to
//! [`MAX_GRANT_MINOR`]. Unset, nothing here runs, no grant is made, and the billing path is the one
//! `platform/docs/billing.md` describes. A value that cannot be read stops the worker.
//!
//! **What a grant is.** One row per organization in `pre_alpha_grants`, never two. It is not money: nobody paid it,
//! it is never invoiced, never refunded and never paid out. It is no `balance_credits` row, because that table holds
//! settled payments and nothing else. `payments::balance` counts it, so the `402` gate and the usage ledger work as
//! they do for a prepaid balance, and real usage is still metered and recorded at its price.
//!
//! **Who gets one.** Every organization that exists while the setting is on: the ones registered before, at the
//! worker's start, and each new one within [`EVERY`] of its registration. An organization that was granted keeps its
//! row when the setting is turned off again. No later value changes a grant that was made.

// Plan: forge prototype plan, owner decision 17
// Intent: in pre-alpha, billing never blocks an agent, and nobody mistakes the balance for money.
// Approach: a table of its own and one loop in the worker. The loop inserts a row for each organization that has none,
//           and the primary key makes a second insert do nothing. The ledger view and the billing page name the
//           grant as a pre-alpha grant.
// Status: implemented, compile only, untested. Exercised by hand on the development host's demo.

use std::time::Duration;

use melt_pg::{Connection, Pool};

/// The setting.
pub const ENV: &str = "PLATFORM_PRE_ALPHA_CREDIT_MINOR";
/// The settings the API hands its worker.
pub const WORKER_ENV: &[&str] = &[ENV];
/// The largest grant: 1000.00 of the currency.
pub const MAX_GRANT_MINOR: u64 = 100_000;
/// The time between two looks for an organization with no grant.
const EVERY: Duration = Duration::from_secs(5);

/// What the ledger and the guide say about a grant, word for word.
pub const NOTE: &str =
    "pre-alpha grant: fake credits, not money. Never invoiced, never refundable, never paid out.";

/// Part of Platform's master seed (`seed.rs`).
pub const DDL: &[&str] = &["create table if not exists pre_alpha_grants (
        tenant_id text primary key check (tenant_id ~ '^[A-Za-z0-9_.:-]{1,128}$'),
        currency text not null check (currency ~ '^[A-Z]{3}$'),
        amount_minor bigint not null check (amount_minor > 0),
        created_at timestamptz not null default now()
    )"];

/// The grant's size, or `None` when the setting is absent.
pub fn from_env() -> Result<Option<u64>, String> {
    match std::env::var(ENV) {
        Err(_) => Ok(None),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=MAX_GRANT_MINOR).contains(&n) => Ok(Some(n)),
            _ => Err(format!(
                "{ENV} must be a whole number from 1 to {MAX_GRANT_MINOR}"
            )),
        },
    }
}

/// The currency prices are in now, as the ledger view reads it.
fn currency(c: &mut Connection) -> Result<String, melt_pg::PgError> {
    Ok(c.query(
        "select currency from price_versions order by version desc limit 1",
        &[],
    )?
    .rows
    .first()
    .and_then(|r| r[0].clone())
    .unwrap_or_else(|| crate::credit::ADVANCE_CURRENCY.to_string()))
}

/// Give every organization that has no grant one of `amount_minor`. It answers how many it made.
pub fn grant_all(c: &mut Connection, amount_minor: u64) -> Result<u64, melt_pg::PgError> {
    let currency = currency(c)?;
    let made = c.query(
        "insert into pre_alpha_grants (tenant_id, currency, amount_minor)
         select t.tenant_id::text, $1, $2::bigint from tenants t
         on conflict (tenant_id) do nothing returning 1",
        &[Some(&currency), Some(&amount_minor.to_string())],
    )?;
    Ok(made.rows.len() as u64)
}

/// The grant of one organization: its amount and its currency.
pub fn granted(
    c: &mut Connection,
    tenant: &str,
) -> Result<Option<(u64, String)>, melt_pg::PgError> {
    let found = c.query(
        "select amount_minor::text, currency from pre_alpha_grants where tenant_id = $1",
        &[Some(tenant)],
    )?;
    Ok(found
        .rows
        .first()
        .and_then(|r| Some((r[0].as_deref()?.parse().ok()?, r[1].clone()?))))
}

/// Grant now and after each interval, for as long as the worker lives.
pub fn spawn(pool: Pool, amount_minor: u64) {
    eprintln!(
        "pre-alpha: every organization gets {amount_minor} minor units of fake credit ({ENV}). This is not a product setting"
    );
    std::thread::spawn(move || {
        let mut said = false;
        loop {
            let made = pool
                .get(Duration::from_secs(5))
                .map_err(|e| e.to_string())
                .and_then(|mut c| grant_all(&mut c, amount_minor).map_err(|e| e.to_string()));
            match made {
                Ok(0) => said = false,
                Ok(n) => {
                    said = false;
                    eprintln!("pre-alpha: granted {n} organization(s) their opening credit");
                }
                Err(why) if !said => {
                    said = true;
                    eprintln!("pre-alpha: no grant was made: {why}");
                }
                Err(_) => {}
            }
            std::thread::sleep(EVERY);
        }
    });
}
